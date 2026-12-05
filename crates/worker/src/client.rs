//! Requests to the core over the one h2 connection.

use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::bail;
use bytes::{Bytes, BytesMut};
use scryer_transcode_link::api::{
    CRC_HEADER, KEEP_FROM_HEADER, MAX_JSON_BODY, MAX_READ, REASON_HEADER, Route, Target, UPLOAD_BLOCK, crc_header_value, parse_crc_header,
    parse_keep_from_header, parse_reason_header,
};
use scryer_transcode_link::crc64;
use scryer_transcode_link::error::{ErrorKind, LinkError};
use scryer_transcode_link::messages::UploadFinish;
use tokio::task::JoinSet;

use crate::cache::{BoxFuture, SourceRead};
use crate::fsx::read_exact_at;

/// Upload blocks in flight per file.
pub const UPLOADS_IN_FLIGHT: usize = 4;
/// Largest answer to a request that carries no data back.
const SMALL_ANSWER: usize = 4096;

/// The request bound a [`Link`] made with [`Link::new`] uses: the default
/// of the worker's `request` timeout.
pub const DEFAULT_REQUEST: Duration = Duration::from_secs(60);

/// Every request is bounded by `request`. A request that carries no source
/// or output data must finish within it. A `READ` or an upload block may
/// take longer as a whole, but every step of it (a slot on the connection,
/// room to send more, the answer's head, each piece of the answer's body)
/// must make progress within `request`, so a slow link is not cut off and
/// a stalled one is. A request that runs out of time fails with
/// [`ErrorKind::Timeout`].
#[derive(Clone)]
pub struct Link {
    send: h2::client::SendRequest<Bytes>,
    request: Duration,
}

pub struct Answer {
    pub status: u16,
    /// `x-keep-from` on a segment finish.
    pub keep_from: Option<u64>,
    /// `x-reason`, when it is a well-formed code.
    pub reason: Option<String>,
    pub crc: Option<u64>,
    pub body: Bytes,
}

impl Answer {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    fn fail(&self, what: &str) -> anyhow::Error {
        anyhow::anyhow!("{what}: {} {}", self.status, self.reason.as_deref().unwrap_or("no reason"))
    }
}

impl Link {
    pub fn new(send: h2::client::SendRequest<Bytes>) -> Self {
        Self::with_request_timeout(send, DEFAULT_REQUEST)
    }

    /// A link whose requests are bounded by `request` (see [`Link`]).
    pub fn with_request_timeout(send: h2::client::SendRequest<Bytes>, request: Duration) -> Self {
        Self { send, request: request.max(Duration::from_millis(1)) }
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
        if matches!(route, Route::Read { .. } | Route::UploadBlock { .. }) {
            return Ok(self.exchange(route, headers, body, max).await?);
        }
        match tokio::time::timeout(self.request, self.exchange(route, headers, body, max)).await {
            Ok(r) => Ok(r?),
            Err(_) => Err(LinkError::new(ErrorKind::Timeout, format!("{} {}: no answer within {:?}", route.method(), route_name(route), self.request)).into()),
        }
    }

    async fn exchange(&self, route: &Route, headers: &[(&str, String)], body: Bytes, max: usize) -> Result<Answer, LinkError> {
        let mut b = http::Request::builder().method(route.method()).uri(format!("https://core{}", route.path()));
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
        let mut body = resp.into_body();
        let body = self.read_body(&mut body, max).await?;
        Ok(Answer { status, keep_from, reason, crc, body })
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

    /// Upload a scratch file in blocks (each with its CRC64-NVMe, several in
    /// flight), then finish with its size and whole-file CRC64-NVMe. Returns
    /// the core's `x-keep-from`. Each block is read once: the whole-file CRC
    /// is combined from the block CRCs in file order, and a block's buffer
    /// is used again once its request is done.
    pub async fn upload(&self, job: &str, target: Target, path: &Path) -> anyhow::Result<Option<u64>> {
        let file = Arc::new(std::fs::File::open(path)?);
        let size = file.metadata()?.len();
        let mut crc = crc64(&[]);
        let mut spare: Vec<Vec<u8>> = Vec::new();
        let mut offset = 0u64;
        let mut puts = JoinSet::new();
        loop {
            while puts.len() < UPLOADS_IN_FLIGHT && offset < size {
                let len = (UPLOAD_BLOCK as u64).min(size - offset) as usize;
                let (f, mut buf, at) = (file.clone(), spare.pop().unwrap_or_default(), offset);
                let buf = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
                    buf.resize(len, 0);
                    read_exact_at(&f, &mut buf, at)?;
                    Ok(buf)
                })
                .await??;
                let c = crc64(&buf);
                crc = crc_turbo::checksum_combine(crc_turbo::CrcAlgorithm::Crc64Nvme, crc, c, len as u64);
                offset += len as u64;
                let (me, job) = (self.clone(), job.to_string());
                puts.spawn(async move {
                    let data = Bytes::from(buf);
                    let route = Route::UploadBlock { job, target, offset: at };
                    let a = me.call(&route, &[(CRC_HEADER, crc_header_value(c))], data.clone(), SMALL_ANSWER).await?;
                    if a.status != 204 {
                        return Err(a.fail(&format!("upload {}@{at}", target.name())));
                    }
                    // The buffer comes back when the connection let go of it.
                    anyhow::Ok(data.try_into_mut().ok().map(Vec::from))
                });
            }
            match puts.join_next().await {
                None => break,
                Some(r) => spare.extend(r??),
            }
        }
        let route = Route::UploadFinish { job: job.into(), target };
        let a = self.post_json(&route, &UploadFinish { size, crc }, SMALL_ANSWER).await?;
        if a.status != 204 {
            return Err(a.fail(&format!("finish {}", target.name())));
        }
        Ok(a.keep_from)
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
        Route::UploadFinish { .. } => "upload finish",
        Route::Crcs { .. } => "crcs",
        Route::Report { .. } => "report",
    }
}

impl SourceRead for Link {
    fn read<'a>(&'a self, handle: &'a str, offset: u64, length: u64) -> BoxFuture<'a, anyhow::Result<Bytes>> {
        Box::pin(Link::read(self, handle, offset, length))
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

    async fn serve_uploads(mut rx: mpsc::UnboundedReceiver<Incoming>, got: Arc<std::sync::Mutex<Received>>) {
        while let Some((req, mut r)) = rx.recv().await {
            let route = Route::parse(req.method().as_str(), req.uri().path_and_query().unwrap().as_str()).unwrap();
            let crc = req.headers().get(CRC_HEADER).and_then(|v| parse_crc_header(v.as_bytes()));
            let body = body_of(req.into_body()).await;
            match route {
                Route::UploadBlock { offset, .. } => got.lock().unwrap().blocks.push((offset, crc.expect("block crc"), body)),
                Route::UploadFinish { .. } => got.lock().unwrap().finish = Some(serde_json::from_slice(&body).unwrap()),
                other => panic!("unexpected {other:?}"),
            }
            r.send_response(http::Response::builder().status(204).body(()).unwrap(), true).unwrap();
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
            link.upload("job_1", Target::Video { run: 1, index: 0 }, &path).await.unwrap();
            server.abort();
            let mut got = std::mem::take(&mut *got.lock().unwrap());
            got.blocks.sort_by_key(|b| b.0);
            let expected: Vec<u64> = (0..size).step_by(UPLOAD_BLOCK).collect();
            assert_eq!(got.blocks.iter().map(|b| b.0).collect::<Vec<_>>(), expected, "size {size}");
            for (offset, crc, body) in &got.blocks {
                let end = (offset + block).min(size) as usize;
                assert!(body.len() <= MAX_UPLOAD_BLOCK as usize);
                assert_eq!(body.as_slice(), &data[*offset as usize..end], "size {size} block {offset}");
                assert_eq!(*crc, crc64(body), "size {size} block {offset}");
            }
            let (old_size, old_crc) = file_crc(&path).unwrap();
            assert_eq!(got.finish, Some(UploadFinish { size: old_size, crc: old_crc }), "size {size}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
