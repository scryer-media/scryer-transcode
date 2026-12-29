//! Requests to the core over the one h2 connection.

use crate::LockExt;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::bail;
use bytes::{Bytes, BytesMut};
use scryer_transcode_link::api::{
    CRC_HEADER, KEEP_FROM_HEADER, MAX_JSON_BODY, MAX_READ, REASON_HEADER, RECEIVED_HEADER, Route, Target, UPLOAD_BLOCK, crc_header_value, parse_crc_header,
    parse_keep_from_header, parse_reason_header, parse_received_header,
};
use scryer_transcode_link::chunks::{CHUNK, CHUNK_HASH_HEADER, ChunkMap, FileSize, Hash, MAX_WINDOW, MAX_WINDOW_BYTES, hash_header_value};
use scryer_transcode_link::crc64;
use scryer_transcode_link::error::{ErrorKind, LinkError};
use scryer_transcode_link::messages::UploadFinish;
use scryer_transcode_link::read_cause::{UploadFault, UploadFaultKind, UploadStage};
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::cache::{BoxFuture, SourceRead};
use crate::fsx::read_exact_at;
use crate::metrics::{self, Registry};
use crate::state::JobLedger;
use tokio_util::sync::CancellationToken;

/// Upload blocks in flight per file.
pub const UPLOADS_IN_FLIGHT: usize = 4;
/// Largest answer to a request that carries no data back.
const SMALL_ANSWER: usize = 4096;

/// How often a file's upload asks what the core holds before it gives up.
const ASKS: u32 = 4;
/// How often a chunk is sent that the core finds changed each time.
const SPOILT_SENDS: u32 = 5;

/// What chunked uploads sent and did not have to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tally {
    /// Chunks sent, each time one was.
    pub sent: u64,
    /// Chunks the core already held.
    pub held: u64,
}

/// One upload block: where it starts in its target, its bytes and their
/// CRC64-NVMe.
pub struct Block {
    pub offset: u64,
    pub data: Bytes,
    pub crc: u64,
}

/// The request bound a [`Link`] made with [`Link::new`] uses: the default
/// of the worker's `request` timeout.
pub const DEFAULT_REQUEST: Duration = Duration::from_secs(60);

/// The slowest a core is taken to read an upload back, hash it and sync it
/// before it answers the finish, in bytes a second. A core on a slow disk or
/// without optimized hashes is well above it.
const FINISH_RATE: u64 = 8 << 20;

/// How much longer than any other request the finish of `size` bytes may
/// take. A core that is gone is noticed by the connection's pings, long
/// before this runs out.
fn finish_allowance(size: u64) -> Duration {
    Duration::from_secs(size.div_ceil(FINISH_RATE))
}

/// Every request is bounded by `request`. A request that carries no source
/// or output data must finish within it. A `READ` or an upload block may
/// take longer as a whole, but every step of it (a slot on the connection,
/// room to send more, the answer's head, each piece of the answer's body)
/// must make progress within `request`, so a slow link is not cut off and
/// a stalled one is. A request that runs out of time fails with
/// [`ErrorKind::Timeout`]. An upload's finish gets longer, by its file's
/// size.
#[derive(Clone)]
pub struct Link {
    send: h2::client::SendRequest<Bytes>,
    request: Duration,
    /// Cancelled when the connection under this link ended.
    down: CancellationToken,
}

pub struct Answer {
    pub status: u16,
    /// `x-keep-from` on a segment finish.
    pub keep_from: Option<u64>,
    /// `x-reason`, when it is a well-formed code.
    pub reason: Option<String>,
    pub crc: Option<u64>,
    /// `x-received` beside a refused upload block.
    pub received: Option<u64>,
    pub body: Bytes,
}

impl Answer {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    fn fail(&self, what: &str) -> anyhow::Error {
        anyhow::anyhow!("{what}: {} {}", self.status, self.reason.as_deref().unwrap_or("no reason"))
    }

    /// The core could not take the request now: the same request may be
    /// sent again.
    pub fn busy(&self) -> bool {
        self.status >= 500 || self.status == 429 || self.status == 408
    }

    fn reason_is(&self, kind: ErrorKind) -> bool {
        self.reason.as_deref() == Some(kind.code())
    }

    fn refusal(&self) -> Refusal {
        Refusal { status: self.status, reason: self.reason.as_deref().and_then(ErrorKind::from_code) }
    }
}

/// What the core answered instead of taking a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refusal {
    pub status: u16,
    /// Its `x-reason`, when it is a code this build knows.
    pub reason: Option<ErrorKind>,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.reason {
            Some(kind) => write!(f, "{} {}", self.status, kind.code()),
            None => write!(f, "{} without a reason this worker knows", self.status),
        }
    }
}

/// Why a request that is sent again until it settles did not go through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// The core refused it for good.
    Refused(Refusal),
    /// The core still could not take it when patience ran out.
    Busy(Refusal),
    /// The last send had no answer in time.
    TimedOut,
    /// The connection failed.
    Connection(ErrorKind),
    /// What was to be sent could not be read.
    Source(std::io::ErrorKind),
    /// What was to be sent is not what was kept.
    Damaged,
    Stopped,
    /// A fault of the worker's own.
    Internal,
}

impl SendError {
    /// Whether the same send may go through later: the connection was lost,
    /// or the core gave no answer or a busy one.
    pub fn may_pass(&self) -> bool {
        match self {
            Self::Busy(_) | Self::TimedOut | Self::Connection(_) => true,
            Self::Refused(_) | Self::Source(_) | Self::Damaged | Self::Stopped | Self::Internal => false,
        }
    }

    /// Whether a disc's reader goes on after this, so that its read is kept
    /// whole for the next run: a send that may go through later, and a file
    /// the core has no room for, cannot store or could not verify. The core
    /// refused that file, not the read. A lease that ended, a request the core
    /// does not take, an answer this build does not know and a fault on this
    /// worker stop the reader.
    pub fn spares_the_read(&self) -> bool {
        use ErrorKind::{ChunkMismatch, StoreFailed, StoreFull, UploadIncomplete, UploadMismatch};
        match self {
            Self::Refused(answer) => {
                matches!(answer.reason, Some(StoreFull | StoreFailed | ChunkMismatch | UploadMismatch | UploadIncomplete))
            }
            Self::Busy(_) | Self::TimedOut | Self::Connection(_) | Self::Source(_) | Self::Damaged | Self::Stopped | Self::Internal => self.may_pass(),
        }
    }

    /// How one send failed: the link's kind of it.
    fn of(e: &anyhow::Error) -> Self {
        match e.downcast_ref::<LinkError>().map(LinkError::kind) {
            Some(ErrorKind::Timeout) => Self::TimedOut,
            Some(kind) => Self::Connection(kind),
            None => Self::Internal,
        }
    }
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(answer) => write!(f, "the core refused it with {answer}"),
            Self::Busy(answer) => write!(f, "the core kept answering {answer}"),
            Self::TimedOut => f.write_str("the core did not answer in time"),
            Self::Connection(kind) => write!(f, "the connection failed ({})", kind.code()),
            Self::Source(kind) => write!(f, "it could not be read ({kind})"),
            Self::Damaged => f.write_str("the kept copy is damaged"),
            Self::Stopped => f.write_str("the worker stopped sending"),
            Self::Internal => f.write_str("the worker failed while sending it"),
        }
    }
}

impl std::error::Error for SendError {}

/// The request of an upload that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sending {
    /// The block or chunk at this offset.
    Block(u64),
    /// The question which chunks from this one on the core holds.
    Ask(u32),
    /// The finish, of this many bytes.
    Finish(u64),
}

/// Why an upload did not complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadError {
    pub sending: Sending,
    pub error: SendError,
}

impl UploadError {
    pub(crate) fn block(offset: u64, error: SendError) -> Self {
        Self { sending: Sending::Block(offset), error }
    }

    /// The failure as it travels.
    pub fn fault(&self) -> UploadFault {
        let stage = match self.sending {
            Sending::Block(_) => UploadStage::Block,
            Sending::Ask(_) => UploadStage::Ask,
            Sending::Finish(_) => UploadStage::Finish,
        };
        let of = |kind| UploadFault { stage, kind, status: None, reason: None };
        let answered = |kind, a: Refusal| UploadFault { status: Some(a.status), reason: a.reason, ..of(kind) };
        match self.error {
            SendError::Refused(a) => answered(UploadFaultKind::Refused, a),
            SendError::Busy(a) => answered(UploadFaultKind::Busy, a),
            SendError::TimedOut => of(UploadFaultKind::TimedOut),
            SendError::Connection(kind) => UploadFault { reason: Some(kind), ..of(UploadFaultKind::ConnectionFailed) },
            SendError::Source(_) => of(UploadFaultKind::SourceUnreadable),
            SendError::Damaged => of(UploadFaultKind::SourceDamaged),
            SendError::Stopped => of(UploadFaultKind::Stopped),
            SendError::Internal => of(UploadFaultKind::WorkerFailed),
        }
    }
}

impl std::fmt::Display for UploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.sending {
            Sending::Block(offset) => write!(f, "the block at byte {offset}: {}", self.error),
            Sending::Ask(chunk) => write!(f, "asking what the core holds from chunk {chunk}: {}", self.error),
            Sending::Finish(size) => write!(f, "the finish of {size} bytes: {}", self.error),
        }
    }
}

impl std::error::Error for UploadError {}

/// A failed request that may succeed when sent again, on this connection
/// or the next one: the connection failed or ran out of time.
pub fn worth_resending(e: &anyhow::Error) -> bool {
    e.downcast_ref::<LinkError>().is_some_and(|l| matches!(l.kind(), ErrorKind::Io | ErrorKind::Stream | ErrorKind::Timeout))
}

impl Link {
    pub fn new(send: h2::client::SendRequest<Bytes>) -> Self {
        Self::with_request_timeout(send, DEFAULT_REQUEST)
    }

    /// A link whose requests are bounded by `request` (see [`Link`]).
    pub fn with_request_timeout(send: h2::client::SendRequest<Bytes>, request: Duration) -> Self {
        Self { send, request: request.max(Duration::from_millis(1)), down: CancellationToken::new() }
    }

    /// The link is down once `down` is cancelled (its connection ended), and
    /// [`Links`] no longer hands it out.
    pub fn ending_with(mut self, down: CancellationToken) -> Self {
        self.down = down;
        self
    }

    pub fn is_up(&self) -> bool {
        !self.down.is_cancelled()
    }

    /// This link with `more` time for each request.
    fn allowing(mut self, more: Duration) -> Self {
        self.request = self.request.saturating_add(more);
        self
    }

    pub fn request_timeout(&self) -> Duration {
        self.request
    }

    /// `f`, failed with [`ErrorKind::Timeout`] when it takes longer than the
    /// request bound.
    async fn step<T>(&self, what: &str, f: impl Future<Output = T>) -> Result<T, LinkError> {
        tokio::time::timeout(self.request, f).await.map_err(|_| LinkError::new(ErrorKind::Timeout, format!("{what}: no progress within {:?}", self.request)))
    }

    /// The h2 handle, for the long-lived control stream.
    pub fn sender(&self) -> h2::client::SendRequest<Bytes> {
        self.send.clone()
    }

    pub async fn call(&self, route: &Route, headers: &[(&str, String)], body: Bytes, max: usize) -> anyhow::Result<Answer> {
        // Source and output data are bounded by progress only; everything
        // else by the request bound as a whole too.
        if matches!(route, Route::Read { .. } | Route::UploadBlock { .. } | Route::UploadChunk { .. }) {
            return Ok(self.exchange(route.method(), &route.path(), headers, body, max).await?);
        }
        self.bounded(route.method(), &route.path(), route_name(route), headers, body, max).await
    }

    async fn bounded(&self, method: &str, path: &str, name: &str, headers: &[(&str, String)], body: Bytes, max: usize) -> anyhow::Result<Answer> {
        match tokio::time::timeout(self.request, self.exchange(method, path, headers, body, max)).await {
            Ok(r) => Ok(r?),
            Err(_) => Err(LinkError::new(ErrorKind::Timeout, format!("{method} {name}: no answer within {:?}", self.request)).into()),
        }
    }

    async fn exchange(&self, method: &str, path: &str, headers: &[(&str, String)], body: Bytes, max: usize) -> Result<Answer, LinkError> {
        let mut b = http::Request::builder().method(method).uri(format!("https://core{path}"));
        for (k, v) in headers {
            b = b.header(*k, v);
        }
        let req = b.body(()).map_err(|e| LinkError::new(ErrorKind::Protocol, e.to_string()))?;
        let mut send = self.step("waiting for a stream", self.send.clone().ready()).await??;
        let (resp, mut tx) = send.send_request(req, body.is_empty())?;
        if !body.is_empty() {
            self.send_body(&mut tx, body).await?;
        }
        let resp = self.step("waiting for the answer", resp).await??;
        let status = resp.status().as_u16();
        let h = resp.headers();
        let reason = h.get(REASON_HEADER).and_then(|v| parse_reason_header(v.as_bytes())).map(str::to_string);
        let crc = h.get(CRC_HEADER).and_then(|v| parse_crc_header(v.as_bytes()));
        let keep_from = h.get(KEEP_FROM_HEADER).and_then(|v| parse_keep_from_header(v.as_bytes()));
        let received = h.get(RECEIVED_HEADER).and_then(|v| parse_received_header(v.as_bytes()));
        let mut body = resp.into_body();
        let body = self.read_body(&mut body, max).await?;
        Ok(Answer { status, keep_from, reason, crc, received, body })
    }

    /// Send `data` and end the stream; each wait for room to send must end
    /// within the request bound.
    async fn send_body(&self, tx: &mut h2::SendStream<Bytes>, mut data: Bytes) -> Result<(), LinkError> {
        while !data.is_empty() {
            tx.reserve_capacity(data.len());
            let cap = match self.step("sending", std::future::poll_fn(|cx| tx.poll_capacity(cx))).await? {
                Some(c) => c?,
                None => return Err(LinkError::new(ErrorKind::Stream, "h2 stream closed")),
            };
            if cap == 0 {
                continue;
            }
            let chunk = data.split_to(cap.min(data.len()));
            tx.send_data(chunk, data.is_empty())?;
        }
        Ok(())
    }

    /// The whole answer body, at most `max` bytes; each piece must arrive
    /// within the request bound.
    async fn read_body(&self, body: &mut h2::RecvStream, max: usize) -> Result<Bytes, LinkError> {
        let mut out = BytesMut::new();
        while let Some(chunk) = self.step("reading the answer", body.data()).await? {
            let chunk = chunk?;
            let _ = body.flow_control().release_capacity(chunk.len());
            if out.len() + chunk.len() > max {
                return Err(LinkError::new(ErrorKind::BodyTooLarge, format!("body larger than {max} bytes")));
            }
            out.extend_from_slice(&chunk);
        }
        Ok(out.freeze())
    }

    /// POST raw bytes, expecting no data back.
    pub async fn post(&self, route: &Route, body: Vec<u8>) -> anyhow::Result<Answer> {
        self.call(route, &[], Bytes::from(body), SMALL_ANSWER).await
    }

    pub async fn post_json(&self, route: &Route, v: &impl serde::Serialize, max: usize) -> anyhow::Result<Answer> {
        self.call(route, &[], Bytes::from(serde_json::to_vec(v)?), max.min(MAX_JSON_BODY)).await
    }

    /// `READ(handle, offset, length)`, CRC64-NVMe checked.
    pub async fn read(&self, handle: &str, offset: u64, length: u64) -> anyhow::Result<Bytes> {
        let route = Route::Read { handle: handle.into(), offset, length };
        let a = self.call(&route, &[], Bytes::new(), MAX_READ as usize).await?;
        if a.status != 200 {
            return Err(a.fail(&format!("READ {offset}+{length}")));
        }
        if a.body.len() as u64 != length {
            bail!("READ {offset}+{length}: {} bytes came back", a.body.len());
        }
        if a.crc != Some(crc64(&a.body)) {
            bail!("READ {offset}+{length}: CRC64-NVMe mismatch");
        }
        Ok(a.body)
    }

    /// Part of an announced key file; the caller verifies the whole file.
    pub async fn key_file(&self, id: &str, offset: u64, length: u64) -> anyhow::Result<Bytes> {
        let route = Route::KeyFile { id: id.into(), offset, length };
        let a = self.call(&route, &[], Bytes::new(), scryer_transcode_link::keys::KEY_FILE_CHUNK as usize).await?;
        if a.status != 200 {
            return Err(a.fail(&format!("key file {offset}+{length}")));
        }
        if a.body.len() as u64 != length {
            bail!("key file {offset}+{length}: {} bytes came back", a.body.len());
        }
        Ok(a.body)
    }

    /// One request on whichever link is up, sent again after a growing pause
    /// while the connection fails or the core is busy, until `stop` or until
    /// `patience` has passed without an answer that settles it. `settled`
    /// reads an answer: `Settled::Done` ends with that value,
    /// `Settled::Refused` is a refusal that sending again will not change,
    /// `Settled::Again` sends again.
    ///
    /// Once `stop` is set nothing more is sent, whether or not a link is up.
    /// What becomes of a send under way is `under_way`'s to say.
    async fn resend<T, F: Future<Output = anyhow::Result<Answer>>>(
        links: &Links,
        stop: &CancellationToken,
        patience: &mut Patience,
        under_way: UnderWay,
        mut send: impl FnMut(Link) -> F,
        mut settled: impl FnMut(&Answer) -> Settled<T>,
    ) -> Result<T, SendError> {
        loop {
            if stop.is_cancelled() {
                return Err(SendError::Stopped);
            }
            let Some(link) = links.up(stop).await else { return Err(SendError::Stopped) };
            let sent = match under_way {
                UnderWay::Dropped => tokio::select! {
                    biased;
                    _ = stop.cancelled() => return Err(SendError::Stopped),
                    sent = send(link) => sent,
                },
                UnderWay::Finished => send(link).await,
            };
            let last = match sent {
                Ok(a) => match settled(&a) {
                    Settled::Done(value) => return Ok(value),
                    Settled::Refused => return Err(SendError::Refused(a.refusal())),
                    Settled::Again => SendError::Busy(a.refusal()),
                },
                Err(e) if worth_resending(&e) => SendError::of(&e),
                Err(e) => return Err(SendError::of(&e)),
            };
            patience.wait(stop, last).await?;
            metrics::m::resends().inc();
        }
    }
}

/// What a stop does to a send that is under way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnderWay {
    /// It is dropped, which resets its stream. The core may have taken it all
    /// the same, as it may when a connection ends before the answer. That
    /// loses nothing: the core settles blocks by their offset, chunks by
    /// their hash and a finish by what it has committed, so a later send of
    /// the same thing is answered.
    Dropped,
    /// It is seen through to its answer or its own time limit. For a request
    /// whose answer is itself what the sender needs to know, and which the
    /// core's taking it may be what set the stop.
    Finished,
}

/// What an answer means for a request that may be sent again.
enum Settled<T> {
    Done(T),
    Refused,
    Again,
}

/// First pause before a request is sent again, doubling up to
/// [`RESEND_PAUSE_MAX`].
pub const RESEND_PAUSE: Duration = Duration::from_millis(250);
pub const RESEND_PAUSE_MAX: Duration = Duration::from_secs(10);

/// How long a request is sent again without settling: the pauses between
/// sends grow, and once `limit` has passed since the last progress the
/// last failure is the result.
pub struct Patience {
    limit: Duration,
    since: tokio::time::Instant,
    pause: Duration,
}

impl Patience {
    pub fn new(limit: Duration) -> Self {
        Self { limit, since: tokio::time::Instant::now(), pause: RESEND_PAUSE }
    }

    /// Something went through: the full limit again, from the first pause.
    pub fn progressed(&mut self) {
        self.since = tokio::time::Instant::now();
        self.pause = RESEND_PAUSE;
    }

    /// Pause before sending again; `last` once out of patience or stopped.
    async fn wait(&mut self, stop: &CancellationToken, last: SendError) -> Result<(), SendError> {
        if self.since.elapsed() >= self.limit {
            return Err(last);
        }
        let pause = self.pause.min(self.limit.saturating_sub(self.since.elapsed())).max(Duration::from_millis(1));
        tokio::select! {
            _ = stop.cancelled() => return Err(SendError::Stopped),
            _ = tokio::time::sleep(pause) => {}
        }
        self.pause = (self.pause * 2).min(RESEND_PAUSE_MAX);
        Ok(())
    }
}

/// The link the worker has now, if any. A pass outlives the connection it
/// started on: what it sends goes on the link that is up when it sends, and
/// waits while none is.
#[derive(Default)]
pub struct Links {
    now: watch::Sender<Option<Link>>,
}

impl Links {
    pub fn set(&self, link: Option<Link>) {
        self.now.send_replace(link);
    }

    /// The link, while its connection is up.
    pub fn current(&self) -> Option<Link> {
        self.now.borrow().clone().filter(Link::is_up)
    }

    /// The link once one is up; `None` when `stop` comes first.
    pub async fn up(&self, stop: &CancellationToken) -> Option<Link> {
        let mut rx = self.now.subscribe();
        loop {
            if let Some(l) = rx.borrow_and_update().clone().filter(Link::is_up) {
                return Some(l);
            }
            // A link whose connection ended is replaced (or cleared) by the
            // session that owned it.
            tokio::select! {
                _ = stop.cancelled() => return None,
                r = rx.changed() => if r.is_err() { return None },
            }
        }
    }

    /// One upload block, sent again until the core holds it: answered 204,
    /// or refused as below the bytes it already holds in order (the answer
    /// to an earlier send was lost with its connection).
    pub async fn put_block(&self, job: &str, target: Target, block: Block, stop: &CancellationToken, limit: Duration) -> Result<(), UploadError> {
        let Block { offset, data, crc } = block;
        let end = offset + data.len() as u64;
        let route = Route::UploadBlock { job: job.into(), target, offset };
        let mut patience = Patience::new(limit);
        let sent = Link::resend(
            self,
            stop,
            &mut patience,
            UnderWay::Dropped,
            |link: Link| {
                let (route, data) = (route.clone(), data.clone());
                async move { link.call(&route, &[(CRC_HEADER, crc_header_value(crc))], data, SMALL_ANSWER).await }
            },
            |a: &Answer| {
                if a.status == 204 || (a.status == 409 && a.reason_is(ErrorKind::UploadOffset) && a.received.is_some_and(|r| r >= end)) {
                    Settled::Done(())
                } else if a.busy() || (a.status == 409 && a.reason_is(ErrorKind::UploadOffset)) {
                    // Held but not yet in order, or still being written from
                    // an earlier send: settles once the blocks before it are in.
                    Settled::Again
                } else {
                    Settled::Refused
                }
            },
        )
        .await;
        if sent.is_ok() {
            metrics::m::upload_blocks().inc();
            metrics::m::upload_bytes().add(data.len() as u64);
        }
        sent.map_err(|error| UploadError::block(offset, error))
    }

    /// Finish an upload of `size` bytes with CRC `crc`, sent again until the
    /// core answers. A finish the core already committed at this size (its
    /// answer was lost) counts as accepted, without an `x-keep-from`. The
    /// core checks the whole file before it answers, so both one answer and
    /// `limit` are given longer the larger the file is.
    pub async fn finish(&self, job: &str, target: Target, size: u64, crc: u64, stop: &CancellationToken, limit: Duration) -> Result<Option<u64>, UploadError> {
        self.finish_with(job, target, UploadFinish { size, crc, blake3: None }, stop, limit).await
    }

    async fn finish_with(
        &self,
        job: &str,
        target: Target,
        finish: UploadFinish,
        stop: &CancellationToken,
        limit: Duration,
    ) -> Result<Option<u64>, UploadError> {
        let route = Route::UploadFinish { job: job.into(), target };
        let failed = |error| UploadError { sending: Sending::Finish(finish.size), error };
        let body = Bytes::from(serde_json::to_vec(&finish).map_err(|_| failed(SendError::Internal))?);
        let allowance = finish_allowance(finish.size);
        let mut patience = Patience::new(limit.saturating_add(allowance));
        Link::resend(
            self,
            stop,
            &mut patience,
            UnderWay::Dropped,
            |link: Link| {
                let (route, body) = (route.clone(), body.clone());
                async move { link.allowing(allowance).call(&route, &[], body, SMALL_ANSWER).await }
            },
            |a: &Answer| match a.status {
                204 => Settled::Done(a.keep_from),
                409 if a.reason_is(ErrorKind::UploadCommitted) => Settled::Done(None),
                _ if a.busy() => Settled::Again,
                _ => Settled::Refused,
            },
        )
        .await
        .map_err(failed)
    }

    /// Upload a scratch file in blocks (each with its CRC64-NVMe, several in
    /// flight), then finish with its size and whole-file CRC64-NVMe. Returns
    /// the core's `x-keep-from`. Each block is read once: the whole-file CRC
    /// is combined from the block CRCs in file order, and a block's buffer
    /// is used again once its request is done. A block or finish whose
    /// connection fails is sent again on the next link (see
    /// [`put_block`](Self::put_block)); the upload fails when `limit` passes
    /// without progress, or at `stop`.
    pub async fn upload(
        self: &Arc<Self>,
        job: &str,
        target: Target,
        path: &Path,
        stop: &CancellationToken,
        limit: Duration,
    ) -> Result<Option<u64>, UploadError> {
        let r = self.upload_file(job, target, path, stop, limit).await;
        if r.is_err() {
            metrics::m::upload_failures().inc();
        }
        r
    }

    /// [`upload`](Self::upload) of a file already open, `size` bytes long.
    pub async fn upload_open(
        self: &Arc<Self>,
        job: &str,
        target: Target,
        file: std::fs::File,
        size: u64,
        stop: &CancellationToken,
        limit: Duration,
    ) -> Result<Option<u64>, UploadError> {
        let r = self.upload_from(job, target, Arc::new(file), size, stop, limit).await;
        if r.is_err() {
            metrics::m::upload_failures().inc();
        }
        r
    }

    async fn upload_file(
        self: &Arc<Self>,
        job: &str,
        target: Target,
        path: &Path,
        stop: &CancellationToken,
        limit: Duration,
    ) -> Result<Option<u64>, UploadError> {
        let path = path.to_owned();
        let (file, size) = tokio::task::spawn_blocking(move || {
            let file = Arc::new(std::fs::File::open(path)?);
            let size = file.metadata()?.len();
            std::io::Result::Ok((file, size))
        })
        .await
        .map_err(|_| UploadError::block(0, SendError::Internal))?
        .map_err(|e| UploadError::block(0, SendError::Source(e.kind())))?;
        self.upload_from(job, target, file, size, stop, limit).await
    }

    async fn upload_from(
        self: &Arc<Self>,
        job: &str,
        target: Target,
        file: Arc<std::fs::File>,
        size: u64,
        stop: &CancellationToken,
        limit: Duration,
    ) -> Result<Option<u64>, UploadError> {
        let mut crc = crc64(&[]);
        // Feed the digest in file order, before concurrent sends or retries.
        let mut digest = matches!(target, Target::Disc { .. } | Target::Title { .. }).then(|| Box::new(blake3::Hasher::new()));
        let mut spare: Vec<Vec<u8>> = Vec::new();
        let mut offset = 0u64;
        let mut puts = JoinSet::new();
        loop {
            while puts.len() < UPLOADS_IN_FLIGHT && offset < size {
                if stop.is_cancelled() {
                    return Err(UploadError::block(offset, SendError::Stopped));
                }
                let len = (UPLOAD_BLOCK as u64).min(size - offset) as usize;
                let (f, mut buf, at) = (file.clone(), spare.pop().unwrap_or_default(), offset);
                let (buf, next_digest) = tokio::task::spawn_blocking(move || {
                    buf.resize(len, 0);
                    read_exact_at(&f, &mut buf, at)?;
                    if let Some(hash) = &mut digest {
                        hash.update(&buf);
                    }
                    std::io::Result::Ok((buf, digest))
                })
                .await
                .map_err(|_| UploadError::block(at, SendError::Internal))?
                .map_err(|e| UploadError::block(at, SendError::Source(e.kind())))?;
                digest = next_digest;
                let c = crc64(&buf);
                crc = crc_turbo::checksum_combine(crc_turbo::CrcAlgorithm::Crc64Nvme, crc, c, len as u64);
                offset += len as u64;
                let (me, job, stop) = (self.clone(), job.to_string(), stop.clone());
                puts.spawn(async move {
                    let data = Bytes::from(buf);
                    me.put_block(&job, target, Block { offset: at, data: data.clone(), crc: c }, &stop, limit).await?;
                    // The buffer comes back when the connection let go of it.
                    Ok::<_, UploadError>(data.try_into_mut().ok().map(Vec::from))
                });
            }
            match puts.join_next().await {
                None => break,
                Some(r) => spare.extend(r.map_err(|_| UploadError::block(offset, SendError::Internal))??),
            }
        }
        if stop.is_cancelled() {
            return Err(UploadError { sending: Sending::Finish(size), error: SendError::Stopped });
        }
        let blake3 = digest.map(|hash| *hash.finalize().as_bytes());
        self.finish_with(job, target, UploadFinish { size, crc, blake3 }, stop, limit).await
    }

    /// Send the chunks of a kept file that the core does not hold verified
    /// with the same hash, several in flight, then its finish. What the core
    /// holds is asked first, and again when it says at the finish that chunks
    /// are missing (a core that restarted may have forgotten its latest).
    /// Each chunk is checked against its hash in `kept` before it leaves: one
    /// that is not what was read from the disc ends the upload
    /// [`SendError::Damaged`]. So does a chunk to send without `file`, which is
    /// `None` when the core accepted the file earlier and its data is gone
    /// from here. `tally` counts as it goes.
    #[allow(clippy::too_many_arguments)]
    pub async fn upload_chunks(
        self: &Arc<Self>,
        job: &str,
        target: Target,
        file: Option<Arc<std::fs::File>>,
        kept: Arc<ChunkMap>,
        crc: u64,
        tally: &mut Tally,
        stop: &CancellationToken,
        limit: Duration,
    ) -> Result<(), UploadError> {
        let r = self.send_kept(job, target, file, kept, crc, tally, stop, limit).await;
        if r.is_err() {
            metrics::m::upload_failures().inc();
        }
        r
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_kept(
        self: &Arc<Self>,
        job: &str,
        target: Target,
        file: Option<Arc<std::fs::File>>,
        kept: Arc<ChunkMap>,
        crc: u64,
        tally: &mut Tally,
        stop: &CancellationToken,
        limit: Duration,
    ) -> Result<(), UploadError> {
        // What is kept is a whole file, whose size is known.
        let FileSize::Known(size) = kept.size() else { return Err(UploadError { sending: Sending::Ask(0), error: SendError::Internal }) };
        let failed = |error| UploadError { sending: Sending::Finish(size), error };
        let blake3 = Some(kept.root().ok_or(failed(SendError::Damaged))?);
        for round in 0..ASKS {
            let missing = kept.missing_from(&self.held_chunks(job, target, kept.size(), kept.chunks(), stop, limit).await?);
            if round == 0 {
                tally.held += u64::from(kept.chunks()) - missing.len() as u64;
            }
            let none_missing = missing.is_empty();
            if file.is_none() && !none_missing {
                return Err(failed(SendError::Damaged));
            }
            let mut missing = missing.into_iter();
            let mut puts = JoinSet::new();
            loop {
                while puts.len() < UPLOADS_IN_FLIGHT
                    && let Some(index) = missing.next()
                {
                    let Some(file) = file.clone() else { break };
                    let (me, job, stop, kept) = (self.clone(), job.to_string(), stop.clone(), kept.clone());
                    puts.spawn(async move { me.send_chunk(&job, target, file, &kept, index, &stop, limit).await });
                }
                match puts.join_next().await {
                    None => break,
                    Some(sent) => tally.sent += sent.map_err(|_| failed(SendError::Internal))??,
                }
            }
            match self.finish_with(job, target, UploadFinish { size, crc, blake3 }, stop, limit).await {
                Ok(_) => return Ok(()),
                // Chunks went missing, or others took their place.
                Err(UploadError { error: SendError::Refused(a), .. })
                    if matches!(a.reason, Some(ErrorKind::UploadIncomplete | ErrorKind::UploadMismatch)) && !(none_missing && round > 0) => {}
                Err(e) => return Err(e),
            }
        }
        Err(failed(SendError::Refused(Refusal { status: 409, reason: Some(ErrorKind::UploadIncomplete) })))
    }

    /// Which of the first `chunks` chunks of `target` the core holds verified,
    /// and their hashes.
    pub(crate) async fn held_chunks(
        &self,
        job: &str,
        target: Target,
        size: FileSize,
        chunks: u32,
        stop: &CancellationToken,
        limit: Duration,
    ) -> Result<ChunkMap, UploadError> {
        let mut held = ChunkMap::of(size).ok_or(UploadError { sending: Sending::Ask(0), error: SendError::Internal })?;
        let mut from = 0;
        while from < chunks {
            let count = MAX_WINDOW.min(chunks - from);
            let route = Route::HeldChunks { job: job.into(), target, size, from, count };
            let failed = |error| UploadError { sending: Sending::Ask(from), error };
            let body = Link::resend(
                self,
                stop,
                &mut Patience::new(limit),
                UnderWay::Dropped,
                |link: Link| {
                    let route = route.clone();
                    async move { link.call(&route, &[], Bytes::new(), MAX_WINDOW_BYTES).await }
                },
                |a: &Answer| match a.status {
                    200 => Settled::Done(a.body.clone()),
                    _ if a.busy() => Settled::Again,
                    _ => Settled::Refused,
                },
            )
            .await
            .map_err(failed)?;
            held.take_window(from, count, &body).map_err(|e| failed(SendError::Connection(e.kind())))?;
            from += count;
        }
        Ok(held)
    }

    /// Read, check and send one chunk until the core holds it. Returns how
    /// many times it was sent.
    #[allow(clippy::too_many_arguments)]
    async fn send_chunk(
        &self,
        job: &str,
        target: Target,
        file: Arc<std::fs::File>,
        kept: &ChunkMap,
        index: u32,
        stop: &CancellationToken,
        limit: Duration,
    ) -> Result<u64, UploadError> {
        let size = kept.size();
        let failed = |error| UploadError::block(u64::from(index) * CHUNK, error);
        let ((offset, len), hash) = size.span(index).zip(kept.get(index)).ok_or(failed(SendError::Internal))?;
        let data = tokio::task::spawn_blocking(move || {
            let mut buf = vec![0; len as usize];
            read_exact_at(&file, &mut buf, offset)?;
            std::io::Result::Ok((size.hash(index, &buf) == Some(hash)).then_some(buf))
        })
        .await
        .map_err(|_| failed(SendError::Internal))?
        .map_err(|e| failed(SendError::Source(e.kind())))?
        .ok_or(failed(SendError::Damaged))?;
        self.put_chunk(Route::UploadChunk { job: job.into(), target, size, index }, hash, Bytes::from(data), stop, limit).await.map_err(failed)
    }

    /// Send chunk `index`, `data` with its `hash`, of a file whose finish
    /// comes later, or never. Returns how many times it was sent.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn upload_chunk(
        &self,
        job: &str,
        target: Target,
        size: FileSize,
        index: u32,
        hash: Hash,
        data: Bytes,
        stop: &CancellationToken,
        limit: Duration,
    ) -> Result<u64, UploadError> {
        let sent = self.put_chunk(Route::UploadChunk { job: job.into(), target, size, index }, hash, data, stop, limit).await;
        sent.map_err(|error| UploadError::block(u64::from(index) * CHUNK, error))
    }

    /// Send one chunk until the core holds it. A send that got no answer, or
    /// a busy one, may have been taken: before the chunk goes again the core
    /// is asked whether it holds it.
    async fn put_chunk(&self, route: Route, hash: Hash, data: Bytes, stop: &CancellationToken, limit: Duration) -> Result<u64, SendError> {
        let Route::UploadChunk { job, target, size, index } = &route else { return Err(SendError::Internal) };
        let ask = Route::HeldChunks { job: job.clone(), target: *target, size: *size, from: *index, count: 1 };
        // What a window of this one chunk is when the core holds it.
        let held: Bytes = [&[1][..], &hash[..]].concat().into();
        let (sent, perhaps_taken) = (AtomicU64::new(0), AtomicBool::new(false));
        let mut spoilt = 0;
        let len = data.len() as u64;
        Link::resend(
            self,
            stop,
            &mut Patience::new(limit),
            UnderWay::Dropped,
            |link: Link| {
                let (route, ask, data, held) = (route.clone(), ask.clone(), data.clone(), held.clone());
                let (sent, perhaps_taken) = (&sent, &perhaps_taken);
                async move {
                    if perhaps_taken.load(Ordering::Relaxed) {
                        let a = link.call(&ask, &[], Bytes::new(), SMALL_ANSWER).await?;
                        if !a.ok() {
                            return Ok(a);
                        }
                        if a.body == held {
                            return Ok(Answer { status: 204, body: Bytes::new(), ..a });
                        }
                    }
                    perhaps_taken.store(true, Ordering::Relaxed);
                    sent.fetch_add(1, Ordering::Relaxed);
                    link.call(&route, &[(CHUNK_HASH_HEADER, hash_header_value(&hash))], data, SMALL_ANSWER).await
                }
            },
            |a: &Answer| {
                if a.status == 204 {
                    return Settled::Done(());
                }
                // Changed on its way or on the core's disk: this chunk alone
                // again, a few times.
                if a.reason_is(ErrorKind::ChunkMismatch) {
                    perhaps_taken.store(false, Ordering::Relaxed);
                    spoilt += 1;
                    return if spoilt < SPOILT_SENDS { Settled::Again } else { Settled::Refused };
                }
                if a.busy() { Settled::Again } else { Settled::Refused }
            },
        )
        .await?;
        metrics::m::upload_blocks().inc();
        metrics::m::upload_bytes().add(len);
        Ok(sent.into_inner())
    }

    /// Post a pass report, sent again until the core answers it, or `stop`.
    /// Returns whether the core accepted it.
    pub async fn report(&self, job: &str, run: u32, body: Bytes, stop: &CancellationToken) -> anyhow::Result<bool> {
        let route = Route::Report { job: job.into(), run };
        // A pass that ended as the worker stops: one try, on the link that is up.
        if stop.is_cancelled() {
            return Ok(match self.current() {
                Some(link) => link.call(&route, &[], body, SMALL_ANSWER).await.is_ok_and(|a| a.ok()),
                None => false,
            });
        }
        // Patience without end: only the answer or `stop` ends it.
        let mut patience = Patience::new(Duration::MAX);
        let send = |link: Link| {
            let (route, body) = (route.clone(), body.clone());
            async move { link.call(&route, &[], body, SMALL_ANSWER).await }
        };
        // The core may end the job on taking the report, which sets `stop`:
        // its answer is still the word that it has it.
        Link::resend(self, stop, &mut patience, UnderWay::Finished, send, |a: &Answer| {
            if a.ok() {
                Settled::Done(true)
            } else if a.busy() {
                Settled::Again
            } else {
                Settled::Done(false)
            }
        })
        .await
        .map_err(Into::into)
    }
}

/// First pause before a park report is sent again; it doubles up to
/// [`PARK_RETRY_MAX`].
pub const PARK_RETRY: Duration = Duration::from_secs(1);
pub const PARK_RETRY_MAX: Duration = Duration::from_secs(60);
/// How often a metrics snapshot is sent while connected.
pub const METRICS_EVERY: Duration = Duration::from_secs(15);

impl Link {
    /// Send every park report the core has not acknowledged, again after a
    /// growing pause until each one is, or until `stop`. An acknowledged
    /// report is saved as such in `state`; one that is not stays in the
    /// ledger and is sent on the next connection.
    pub async fn send_parks(&self, ledger: &std::sync::Mutex<JobLedger>, state: &Path, stop: &CancellationToken) -> anyhow::Result<()> {
        let mut pause = PARK_RETRY;
        loop {
            let todo = ledger.locked().unreported();
            if todo.is_empty() {
                return Ok(());
            }
            let mut failed = None;
            for r in todo {
                let route = Route::Park { job: r.job.clone() };
                match self.call(&route, &[], r.encode()?, SMALL_ANSWER).await {
                    Ok(a) if a.ok() => ledger.locked().acknowledged(state, &r.job, r.at_ms)?,
                    Ok(a) => failed = Some(a.fail("park report")),
                    Err(e) => failed = Some(e),
                }
            }
            if failed.is_none() {
                continue;
            }
            tokio::select! {
                _ = stop.cancelled() => return Err(failed.unwrap_or_else(|| anyhow::anyhow!("stopped"))),
                _ = tokio::time::sleep(pause) => {}
            }
            pause = (pause * 2).min(PARK_RETRY_MAX);
        }
    }

    /// Send a snapshot of `registry` now and then every `every` until
    /// `stop`. A snapshot that fails is not sent again: the next one carries
    /// the counts.
    pub async fn send_metrics(&self, registry: &Registry, every: Duration, stop: &CancellationToken) {
        let mut tick = tokio::time::interval(every.max(Duration::from_millis(1)));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = tick.tick() => {}
            }
            let Ok(body) = registry.snapshot().encode() else { continue };
            if self.call(&Route::Metrics, &[], body, SMALL_ANSWER).await.is_ok_and(|a| a.ok()) {
                metrics::m::metrics_sent().inc();
            }
        }
    }
}

/// A route's kind for an error message: no handle or job id.
fn route_name(route: &Route) -> &'static str {
    match route {
        Route::CheckIn => "check-in",
        Route::Heartbeat => "heartbeat",
        Route::Log => "log",
        Route::Control => "control",
        Route::Read { .. } => "read",
        Route::UploadBlock { .. } => "upload block",
        Route::HeldChunks { .. } => "held chunks",
        Route::UploadChunk { .. } => "upload chunk",
        Route::UploadFinish { .. } => "upload finish",
        Route::Crcs { .. } => "crcs",
        Route::Report { .. } => "report",
        Route::Park { .. } => "park",
        Route::Metrics => "metrics",
        Route::KeyFile { .. } => "key file",
    }
}

impl SourceRead for Link {
    fn read<'a>(&'a self, handle: &'a str, offset: u64, length: u64) -> BoxFuture<'a, anyhow::Result<Bytes>> {
        Box::pin(Link::read(self, handle, offset, length))
    }
}

/// Reads go on the link that is up, waiting while none is; the cache bounds
/// each read by its own wait.
impl SourceRead for Links {
    fn read<'a>(&'a self, handle: &'a str, offset: u64, length: u64) -> BoxFuture<'a, anyhow::Result<Bytes>> {
        Box::pin(async move {
            let link = self.up(&CancellationToken::new()).await.ok_or_else(|| anyhow::anyhow!("no link"))?;
            link.read(handle, offset, length).await
        })
    }
}

/// Size and CRC64-NVMe of a file.
pub fn file_crc(path: &Path) -> std::io::Result<(u64, u64)> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut d = crc_turbo::Digest::new(crc_turbo::CrcAlgorithm::Crc64Nvme);
    let mut buf = vec![0u8; 1 << 20];
    let mut n = 0u64;
    loop {
        let r = f.read(&mut buf)?;
        if r == 0 {
            break;
        }
        d.update(&buf[..r]);
        n += r as u64;
    }
    Ok((n, d.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use scryer_transcode_link::api::MAX_UPLOAD_BLOCK;
    use tokio::sync::mpsc;

    type Incoming = (http::Request<h2::RecvStream>, h2::server::SendResponse<Bytes>);

    const REQUEST: Duration = Duration::from_secs(10);

    /// A link to an in-memory h2 server; its requests arrive on the channel.
    async fn pair(request: Duration) -> (Link, mpsc::UnboundedReceiver<Incoming>) {
        let (a, b) = tokio::io::duplex(1 << 20);
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut conn = h2::server::handshake(b).await.unwrap();
            while let Some(Ok(r)) = conn.accept().await {
                if tx.send(r).is_err() {
                    break;
                }
            }
        });
        let (send, conn) = h2::client::handshake(a).await.unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        (Link::with_request_timeout(send, request), rx)
    }

    fn read_route() -> Route {
        Route::Read { handle: "h-1".into(), offset: 0, length: MAX_READ }
    }

    fn kind(e: &anyhow::Error) -> Option<ErrorKind> {
        e.downcast_ref::<LinkError>().map(LinkError::kind)
    }

    /// Answer 200 and send `chunks` pieces of `piece` bytes, `gap` apart,
    /// then end the body unless `hold` (then keep the stream open).
    async fn trickle(mut r: h2::server::SendResponse<Bytes>, chunks: usize, piece: usize, gap: Duration, hold: bool) {
        let mut tx = r.send_response(http::Response::builder().status(200).body(()).unwrap(), false).unwrap();
        for i in 0..chunks {
            if i > 0 {
                tokio::time::sleep(gap).await;
            }
            tx.send_data(Bytes::from(vec![i as u8; piece]), false).unwrap();
        }
        if hold {
            std::future::pending::<()>().await;
        }
        tx.send_data(Bytes::new(), true).unwrap();
    }

    /// A request the core never answers fails with a timeout, not a hang.
    #[tokio::test(start_paused = true)]
    async fn an_unanswered_request_times_out() {
        let (link, mut rx) = pair(REQUEST).await;
        let held = tokio::spawn(async move {
            let r = rx.recv().await;
            std::future::pending::<()>().await;
            drop(r);
        });
        for route in [Route::Heartbeat, read_route()] {
            let e = link.call(&route, &[], Bytes::new(), MAX_JSON_BODY).await.err().expect("timed out");
            assert_eq!(kind(&e), Some(ErrorKind::Timeout), "{route:?}: {e:#}");
        }
        held.abort();
    }

    /// A READ body that keeps arriving is never cut off, however long it
    /// takes as a whole; one that stops arriving times out.
    #[tokio::test(start_paused = true)]
    async fn a_read_is_bounded_by_progress_not_by_its_total() {
        let (link, mut rx) = pair(REQUEST).await;
        let server = tokio::spawn(async move {
            let (_, r) = rx.recv().await.unwrap();
            trickle(r, 6, 1000, REQUEST - Duration::from_secs(1), false).await;
            let (_, r) = rx.recv().await.unwrap();
            trickle(r, 2, 1000, Duration::from_secs(1), true).await;
        });
        let start = tokio::time::Instant::now();
        let a = link.call(&read_route(), &[], Bytes::new(), MAX_READ as usize).await.unwrap();
        assert_eq!(a.body.len(), 6000);
        assert!(start.elapsed() > REQUEST * 4, "took longer than the request bound as a whole");
        let e = link.call(&read_route(), &[], Bytes::new(), MAX_READ as usize).await.err().expect("stalled body");
        assert_eq!(kind(&e), Some(ErrorKind::Timeout), "{e:#}");
        server.abort();
    }

    /// A request carrying no source or output data must be done within the
    /// bound, even while its answer keeps trickling in.
    #[tokio::test(start_paused = true)]
    async fn a_small_request_is_bounded_as_a_whole() {
        let (link, mut rx) = pair(REQUEST).await;
        let server = tokio::spawn(async move {
            let (_, r) = rx.recv().await.unwrap();
            trickle(r, 4, 10, REQUEST / 2, false).await;
        });
        let e = link.call(&Route::Heartbeat, &[], Bytes::new(), MAX_JSON_BODY).await.err().expect("timed out");
        assert_eq!(kind(&e), Some(ErrorKind::Timeout), "{e:#}");
        server.abort();
    }

    /// Everything the core received for one upload.
    #[derive(Default)]
    struct Received {
        blocks: Vec<(u64, u64, Vec<u8>)>,
        finish: Option<UploadFinish>,
    }

    async fn body_of(mut b: h2::RecvStream) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(c) = b.data().await {
            let c = c.unwrap();
            let _ = b.flow_control().release_capacity(c.len());
            out.extend_from_slice(&c);
        }
        out
    }

    /// Each request is read in its own task, as the core reads them: blocks
    /// in flight share the connection's window, so reading one body at a
    /// time can leave the window held by a body nobody is reading yet.
    async fn serve_uploads(mut rx: mpsc::UnboundedReceiver<Incoming>, got: Arc<std::sync::Mutex<Received>>) {
        let mut serving = JoinSet::new();
        loop {
            tokio::select! {
                next = rx.recv() => {
                    let Some((req, mut r)) = next else { break };
                    let got = got.clone();
                    serving.spawn(async move {
                        let route = Route::parse(req.method().as_str(), req.uri().path_and_query().unwrap().as_str()).unwrap();
                        let crc = req.headers().get(CRC_HEADER).and_then(|v| parse_crc_header(v.as_bytes()));
                        let body = body_of(req.into_body()).await;
                        match route {
                            Route::UploadBlock { offset, .. } => got.locked().blocks.push((offset, crc.expect("block crc"), body)),
                            Route::UploadFinish { .. } => got.locked().finish = Some(serde_json::from_slice(&body).unwrap()),
                            other => panic!("unexpected {other:?}"),
                        }
                        r.send_response(http::Response::builder().status(204).body(()).unwrap(), true).unwrap();
                    });
                }
                Some(done) = serving.join_next() => done.unwrap(),
            }
        }
    }

    /// The upload reads each block once and still sends exactly what reading
    /// the file twice sent: blocks of `UPLOAD_BLOCK` at their offsets, each
    /// with its own CRC, and a finish carrying the size and the whole-file
    /// CRC that `file_crc` computes.
    #[tokio::test]
    async fn an_upload_sends_the_same_blocks_and_file_crc_as_reading_twice() {
        let dir = crate::testutil::temp("client-upload");
        let block = UPLOAD_BLOCK as u64;
        for size in [0, 1, block - 1, block, block + 1, 3 * block + 12_345] {
            let path = dir.join(format!("f-{size}"));
            let data: Vec<u8> = (0..size).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
            std::fs::write(&path, &data).unwrap();
            let (link, rx) = pair(DEFAULT_REQUEST).await;
            let got = Arc::new(std::sync::Mutex::new(Received::default()));
            let server = tokio::spawn(serve_uploads(rx, got.clone()));
            let links = Arc::new(Links::default());
            links.set(Some(link));
            links.upload("job_1", Target::Video { run: 1, index: 0 }, &path, &CancellationToken::new(), DEFAULT_REQUEST).await.unwrap();
            server.abort();
            let mut got = std::mem::take(&mut *got.locked());
            got.blocks.sort_by_key(|b| b.0);
            let expected: Vec<u64> = (0..size).step_by(UPLOAD_BLOCK).collect();
            assert_eq!(got.blocks.iter().map(|b| b.0).collect::<Vec<_>>(), expected, "size {size}");
            for (offset, crc, body) in &got.blocks {
                let end = (offset + block).min(size) as usize;
                assert!(body.len() <= MAX_UPLOAD_BLOCK);
                assert_eq!(body.as_slice(), &data[*offset as usize..end], "size {size} block {offset}");
                assert_eq!(*crc, crc64(body), "size {size} block {offset}");
            }
            let (old_size, old_crc) = file_crc(&path).unwrap();
            assert_eq!(got.finish, Some(UploadFinish { size: old_size, crc: old_crc, blake3: None }), "size {size}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn refusal(status: u16, kind: ErrorKind, received: Option<u64>) -> http::Response<()> {
        let mut b = http::Response::builder().status(status).header(REASON_HEADER, kind.code());
        if let Some(r) = received {
            b = b.header(RECEIVED_HEADER, r.to_string());
        }
        b.body(()).unwrap()
    }

    /// The connection drops after the core took the only block and before
    /// it answered. On the next link the block is refused as below what the
    /// core holds, which settles it, and a finish the core already committed
    /// settles the upload: nothing is sent twice past what the core asks.
    #[tokio::test(start_paused = true)]
    async fn an_upload_resumes_on_the_next_link_from_what_the_core_holds() {
        let dir = crate::testutil::temp("client-resume");
        let path = dir.join("seg");
        let data = vec![7u8; 1000];
        std::fs::write(&path, &data).unwrap();
        let links = Arc::new(Links::default());
        let (a, b) = tokio::io::duplex(1 << 20);
        let (tx, mut first_rx) = mpsc::unbounded_channel();
        let first_conn = tokio::spawn(async move {
            let mut conn = h2::server::handshake(b).await.unwrap();
            while let Some(Ok(r)) = conn.accept().await {
                if tx.send(r).is_err() {
                    break;
                }
            }
        });
        let (send, conn) = h2::client::handshake(a).await.unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let down = CancellationToken::new();
        links.set(Some(Link::with_request_timeout(send, REQUEST).ending_with(down.clone())));
        let (l, p) = (links.clone(), path.clone());
        let upload =
            tokio::spawn(async move { l.upload("job_1", Target::Video { run: 1, index: 0 }, &p, &CancellationToken::new(), Duration::from_secs(600)).await });

        // The core takes the whole block; its answer never goes out.
        let (req, unanswered) = first_rx.recv().await.unwrap();
        assert_eq!(body_of(req.into_body()).await.len(), 1000);
        let (second, mut rx) = pair(REQUEST).await;
        down.cancel();
        links.set(Some(second));
        first_conn.abort();
        let _ = first_conn.await;
        drop(unanswered);
        let mut seen = vec![];
        while let Some((req, mut r)) = rx.recv().await {
            let route = Route::parse(req.method().as_str(), req.uri().path_and_query().unwrap().as_str()).unwrap();
            let _ = body_of(req.into_body()).await;
            match route {
                Route::UploadBlock { offset: 0, .. } => r.send_response(refusal(409, ErrorKind::UploadOffset, Some(1000)), true).unwrap(),
                Route::UploadFinish { .. } => {
                    r.send_response(refusal(409, ErrorKind::UploadCommitted, None), true).unwrap();
                    seen.push(route);
                    break;
                }
                other => panic!("unexpected {other:?}"),
            };
            seen.push(route);
        }
        assert_eq!(upload.await.unwrap().unwrap(), None, "committed before: no keep-from");
        assert!(matches!(seen.as_slice(), [Route::UploadBlock { .. }, Route::UploadFinish { .. }]), "{seen:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A core that takes minutes to read a large file back is given them:
    /// one finish, sent once, however long past the request bound and the
    /// patience of any other request its answer comes.
    #[tokio::test(start_paused = true)]
    async fn a_finish_waits_for_a_core_that_checks_a_large_file() {
        let (link, mut rx) = pair(REQUEST).await;
        let links = Links::default();
        links.set(Some(link));
        let size = 50u64 << 30;
        let server = tokio::spawn(async move {
            let (req, mut r) = rx.recv().await.unwrap();
            let _ = body_of(req.into_body()).await;
            tokio::time::sleep(finish_allowance(size)).await;
            r.send_response(http::Response::builder().status(204).body(()).unwrap(), true).unwrap();
            assert!(rx.try_recv().is_err(), "sent once");
            rx
        });
        let start = tokio::time::Instant::now();
        links.finish("job_1", Target::Disc { run: 1, index: 0 }, size, 0, &CancellationToken::new(), REQUEST).await.unwrap();
        assert!(start.elapsed() >= Duration::from_secs(6400));
        server.await.unwrap();
    }

    /// Each way a request fails is told with the request it was, and a core
    /// that never answers a small finish is still given up.
    #[tokio::test(start_paused = true)]
    async fn a_failed_upload_says_which_request_failed_and_how() {
        let (link, mut rx) = pair(REQUEST).await;
        let links = Links::default();
        links.set(Some(link));
        let server = tokio::spawn(async move {
            let mut silent = Vec::new();
            while let Some((req, mut r)) = rx.recv().await {
                let job = req.uri().path().split('/').nth(3).unwrap().to_owned();
                let _ = body_of(req.into_body()).await;
                match job.as_str() {
                    "refused" => drop(r.send_response(refusal(413, ErrorKind::UploadQuota, None), true).unwrap()),
                    "busy" => drop(r.send_response(refusal(503, ErrorKind::Busy, None), true).unwrap()),
                    _ => silent.push(r),
                }
            }
        });
        let (stop, target) = (CancellationToken::new(), Target::Disc { run: 1, index: 0 });
        let refused = Refusal { status: 413, reason: Some(ErrorKind::UploadQuota) };
        let data = Bytes::from_static(b"data");
        let block = Block { offset: 8, crc: crc64(&data), data };
        let e = links.put_block("refused", target, block, &stop, REQUEST).await.unwrap_err();
        assert_eq!(e, UploadError { sending: Sending::Block(8), error: SendError::Refused(refused) });
        assert_eq!(e.to_string(), "the block at byte 8: the core refused it with 413 LINK_UPLOAD_QUOTA");
        for (job, error, line) in [
            ("refused", SendError::Refused(refused), "the finish of 4 bytes: the core refused it with 413 LINK_UPLOAD_QUOTA"),
            ("busy", SendError::Busy(Refusal { status: 503, reason: Some(ErrorKind::Busy) }), "the finish of 4 bytes: the core kept answering 503 LINK_BUSY"),
            ("silent", SendError::TimedOut, "the finish of 4 bytes: the core did not answer in time"),
        ] {
            let e = links.finish(job, target, 4, 0, &stop, REQUEST).await.unwrap_err();
            assert_eq!((e, e.to_string().as_str()), (UploadError { sending: Sending::Finish(4), error }, line));
        }
        links.set(None);
        stop.cancel();
        let e = links.finish("silent", target, 4, 0, &stop, REQUEST).await.unwrap_err();
        assert_eq!(e.error, SendError::Stopped);
        server.abort();
    }

    /// With the link up and `stop` already set nothing leaves the worker: no
    /// block, no finish (an empty file has only that) and no report. The
    /// first request the core sees is the one sent afterwards.
    #[tokio::test(start_paused = true)]
    async fn nothing_is_sent_once_stopped_even_with_a_link_up() {
        let dir = crate::testutil::temp("client-stopped");
        let (full, empty) = (dir.join("full"), dir.join("empty"));
        std::fs::write(&full, vec![7u8; 1000]).unwrap();
        std::fs::write(&empty, b"").unwrap();
        let (link, mut rx) = pair(REQUEST).await;
        let links = Arc::new(Links::default());
        links.set(Some(link));
        let (stop, target) = (CancellationToken::new(), Target::Video { run: 1, index: 0 });
        stop.cancel();
        let stopped = |sending| UploadError { sending, error: SendError::Stopped };
        let data = Bytes::from_static(b"data");
        let block = Block { offset: 0, crc: crc64(&data), data };
        assert_eq!(links.put_block("job_1", target, block, &stop, REQUEST).await.unwrap_err(), stopped(Sending::Block(0)));
        assert_eq!(links.finish("job_1", target, 4, 0, &stop, REQUEST).await.unwrap_err(), stopped(Sending::Finish(4)));
        assert_eq!(links.upload("job_1", target, &full, &stop, REQUEST).await.unwrap_err(), stopped(Sending::Block(0)));
        assert_eq!(links.upload("job_1", target, &empty, &stop, REQUEST).await.unwrap_err(), stopped(Sending::Finish(0)));

        let server = tokio::spawn(async move {
            let (req, mut r) = rx.recv().await.unwrap();
            let path = req.uri().path().to_string();
            let _ = body_of(req.into_body()).await;
            r.send_response(http::Response::builder().status(204).body(()).unwrap(), true).unwrap();
            // Its connection is served until the answer is out.
            (path, rx)
        });
        links.finish("after", target, 4, 0, &CancellationToken::new(), REQUEST).await.unwrap();
        let (first, _rx) = server.await.unwrap();
        assert!(first.contains("/after/"), "{first}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A block the core has taken and not answered ends as stopped when
    /// `stop` comes, not at the request's own bound, and no finish follows.
    #[tokio::test(start_paused = true)]
    async fn a_report_is_tried_once_when_already_stopped() {
        let links = Arc::new(Links::default());
        let stop = CancellationToken::new();
        stop.cancel();
        assert!(!links.report("job_1", 1, Bytes::from_static(b"{}"), &stop).await.unwrap());
        let (link, mut rx) = pair(REQUEST).await;
        links.set(Some(link));
        let server = tokio::spawn(async move {
            let (req, mut r) = rx.recv().await.unwrap();
            let path = req.uri().path().to_string();
            let _ = body_of(req.into_body()).await;
            r.send_response(http::Response::builder().status(204).body(()).unwrap(), true).unwrap();
            (path, rx)
        });
        assert!(links.report("job_1", 1, Bytes::from_static(b"{}"), &stop).await.unwrap());
        let (path, _rx) = server.await.unwrap();
        assert!(path.contains("/job_1/"), "{path}");
    }

    /// The core ends the job when it takes the report, before it answers.
    #[tokio::test(start_paused = true)]
    async fn a_report_under_way_when_stopped_is_still_heard() {
        let (link, mut rx) = pair(REQUEST).await;
        let links = Arc::new(Links::default());
        links.set(Some(link));
        let stop = CancellationToken::new();
        let (l, s) = (links.clone(), stop.clone());
        let report = tokio::spawn(async move { l.report("job_1", 1, Bytes::from_static(b"{}"), &s).await });
        let (req, mut r) = rx.recv().await.unwrap();
        let _ = body_of(req.into_body()).await;
        stop.cancel();
        tokio::task::yield_now().await;
        assert!(!report.is_finished());
        r.send_response(http::Response::builder().status(204).body(()).unwrap(), true).unwrap();
        assert!(report.await.unwrap().unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_ends_a_block_under_way_and_sends_no_finish() {
        let dir = crate::testutil::temp("client-stop-block");
        let path = dir.join("seg");
        std::fs::write(&path, vec![7u8; 1000]).unwrap();
        let (link, mut rx) = pair(REQUEST).await;
        let links = Arc::new(Links::default());
        links.set(Some(link));
        let stop = CancellationToken::new();
        let start = tokio::time::Instant::now();
        let (l, p, s) = (links.clone(), path.clone(), stop.clone());
        let upload = tokio::spawn(async move { l.upload("job_1", Target::Video { run: 1, index: 0 }, &p, &s, REQUEST).await });
        let (req, _unanswered) = rx.recv().await.unwrap();
        assert_eq!(body_of(req.into_body()).await.len(), 1000);
        stop.cancel();
        assert_eq!(upload.await.unwrap().unwrap_err(), UploadError { sending: Sending::Block(0), error: SendError::Stopped });
        assert!(start.elapsed() < REQUEST);

        let l = links.clone();
        let after = tokio::spawn(async move { l.finish("after", Target::Video { run: 1, index: 0 }, 4, 0, &CancellationToken::new(), REQUEST).await });
        let (req, mut r) = rx.recv().await.unwrap();
        assert!(req.uri().path().contains("/after/"), "{}", req.uri().path());
        r.send_response(http::Response::builder().status(204).body(()).unwrap(), true).unwrap();
        after.await.unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A pass report the core answers as busy is sent again until it is
    /// accepted; a refusal that is not busy ends it as not accepted.
    #[tokio::test(start_paused = true)]
    async fn a_report_is_sent_again_until_the_core_answers() {
        let (link, mut rx) = pair(REQUEST).await;
        let links = Links::default();
        links.set(Some(link));
        let server = tokio::spawn(async move {
            let mut n = 0;
            while let Some((req, mut r)) = rx.recv().await {
                let _ = body_of(req.into_body()).await;
                n += 1;
                let status = match n {
                    1 | 2 => 503,
                    3 => 204,
                    _ => 400,
                };
                r.send_response(http::Response::builder().status(status).body(()).unwrap(), true).unwrap();
            }
        });
        let stop = CancellationToken::new();
        let resent = metrics::m::resends().get();
        assert!(links.report("job_1", 3, Bytes::from_static(b"{}"), &stop).await.unwrap());
        assert!(metrics::m::resends().get() >= resent + 2);
        assert!(!links.report("job_1", 4, Bytes::from_static(b"{}"), &stop).await.unwrap(), "refused, not resent");
        // Stopped and with no link up, it is not sent and not accepted.
        links.set(None);
        stop.cancel();
        assert!(!links.report("job_1", 5, Bytes::from_static(b"{}"), &stop).await.unwrap());
        server.abort();
    }

    /// Patience runs out only after its limit passes without progress.
    #[tokio::test(start_paused = true)]
    async fn patience_ends_after_its_limit_without_progress() {
        let stop = CancellationToken::new();
        let mut p = Patience::new(Duration::from_secs(5));
        let start = tokio::time::Instant::now();
        let mut waits = 0;
        while p.wait(&stop, SendError::TimedOut).await.is_ok() {
            waits += 1;
            if waits == 3 {
                p.progressed();
            }
        }
        assert!(start.elapsed() >= Duration::from_secs(5));
        assert!(waits > 3);
    }

    /// Answer every request 204, passing on its path and body.
    async fn answer_all(mut rx: mpsc::UnboundedReceiver<Incoming>, got: mpsc::UnboundedSender<(String, Vec<u8>)>) {
        while let Some((req, mut r)) = rx.recv().await {
            let path = req.uri().path().to_string();
            let body = body_of(req.into_body()).await;
            r.send_response(http::Response::builder().status(204).body(()).unwrap(), true).unwrap();
            let _ = got.send((path, body));
        }
    }

    /// A park report whose connection drops stays unacknowledged in the
    /// ledger and goes out on the next connection, which acknowledges it.
    #[tokio::test(start_paused = true)]
    async fn a_park_report_survives_a_dropped_connection() {
        use crate::state::{JobLedger, PARK_STRIKES};
        use scryer_transcode_link::park::{ParkReason, ParkReport};
        let dir = crate::testutil::temp("client-park").join("state");
        crate::fsx::private_dir(&dir).unwrap();
        let mut l = JobLedger::default();
        let mut report = None;
        for _ in 0..PARK_STRIKES {
            report = l.strike(&dir, "job_1", 2, ParkReason::PanicLoop, "boom", 5).unwrap();
        }
        let report = report.expect("parked");
        let ledger = std::sync::Mutex::new(l);

        // A connection that drops at the first request.
        let (a, b) = tokio::io::duplex(1 << 16);
        let server = tokio::spawn(async move {
            let mut conn = h2::server::handshake(b).await.unwrap();
            let first = conn.accept().await;
            drop(first);
            drop(conn);
        });
        let (send, conn) = h2::client::handshake(a).await.unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let first = Link::with_request_timeout(send, REQUEST);
        let stop = CancellationToken::new();
        let sending = first.send_parks(&ledger, &dir, &stop);
        let cancel = async {
            server.await.unwrap();
            stop.cancel();
        };
        let (r, ()) = tokio::time::timeout(Duration::from_secs(600), async { tokio::join!(sending, cancel) }).await.expect("bounded");
        assert!(r.is_err());
        assert_eq!(JobLedger::load(&dir).unwrap().unreported(), vec![report.clone()], "still owed");

        // The next connection.
        let (second, rx) = pair(REQUEST).await;
        let (tx, mut got) = mpsc::unbounded_channel();
        let server = tokio::spawn(answer_all(rx, tx));
        let fresh = std::sync::Mutex::new(JobLedger::load(&dir).unwrap());
        tokio::time::timeout(Duration::from_secs(600), second.send_parks(&fresh, &dir, &CancellationToken::new())).await.expect("bounded").unwrap();
        let (path, body) = got.recv().await.unwrap();
        assert_eq!(path, "/v1/park/job_1");
        assert_eq!(ParkReport::decode(&body).unwrap(), report);
        let saved = JobLedger::load(&dir).unwrap();
        assert!(saved.unreported().is_empty() && saved.is_parked("job_1"));
        server.abort();
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    /// An idle connected worker sends a snapshot at once and then on every
    /// interval, numbered in order under one boot id.
    #[tokio::test(start_paused = true)]
    async fn metrics_go_out_on_the_interval_while_connected() {
        let (link, rx) = pair(REQUEST).await;
        let (tx, mut got) = mpsc::unbounded_channel();
        let server = tokio::spawn(answer_all(rx, tx));
        let registry = Registry::new();
        registry.counter("t_things_total", "Things.", &[]).add(2);
        let stop = CancellationToken::new();
        let start = tokio::time::Instant::now();
        let collect = async {
            let mut snaps = Vec::new();
            while snaps.len() < 3 {
                let (path, body) = got.recv().await.unwrap();
                assert_eq!(path, "/v1/metrics");
                snaps.push((scryer_transcode_link::metrics::MetricsSnapshot::decode(&body).unwrap(), tokio::time::Instant::now()));
            }
            stop.cancel();
            snaps
        };
        let ((), snaps) = tokio::time::timeout(Duration::from_secs(600), async { tokio::join!(link.send_metrics(&registry, METRICS_EVERY, &stop), collect) })
            .await
            .expect("bounded");
        assert_eq!(snaps.iter().map(|(s, _)| s.seq).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert!(snaps.iter().all(|(s, _)| s.boot_id == registry.boot_id()));
        assert!(snaps[0].0.samples.iter().any(|x| x.name == "t_things_total" && x.value == 2.0));
        assert_eq!(snaps[0].1, start, "the first at once");
        assert!(snaps[2].1 - start >= METRICS_EVERY * 2);
        server.abort();
    }
}
