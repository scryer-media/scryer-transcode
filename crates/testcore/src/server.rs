//! A reference accepting side: what a core does on the link, kept small
//! enough to read. Tests drive a real worker against it.
//!
//! It is built on the link crate's accepting-side API
//! ([`scryer_transcode_link::accept`]): the accept loop and h2 limits come
//! from [`serve_through`], every route is resolved through the worker's lease
//! ([`Leases::authorize`]), uploads are assembled through the lease's block
//! window and committed under it, and logs go through a per-worker
//! [`LogIntake`]. It serves sources from memory with a CRC64-NVMe on every
//! read, remembers the CRC of every whole unit it served (that is what
//! vouches for a worker's spill after a restart), keeps the disc files a
//! worker sends in chunks in a [`ChunkStore`], and hands everything the
//! worker sends to the test as [`Event`]s.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::chunk_store::{self, ChunkStore, Stored};
use bytes::Bytes;
use h2::server::SendResponse;
use scryer_transcode_link::accept::{
    Authorized, BoxFuture, Closer, Commit, Door, Handler, JobGrant, Leases, ServeLimits, UploadLimits, serve_one, serve_through, take_worker_report,
};
use scryer_transcode_link::api::{
    CRC_HEADER, KEEP_FROM_HEADER, MAX_JSON_BODY, MAX_UPLOAD_BLOCK, REASON_HEADER, RECEIVED_HEADER, Route, Target, UNIT, crc_header_value, parse_crc_header,
};
use scryer_transcode_link::body::{read_body, send_all};
use scryer_transcode_link::carrier::{self, Carrier, SUBPROTOCOL};
use scryer_transcode_link::checkin::{CheckIn, Heartbeat, JobState, MAX_CHECKIN, MAX_HEARTBEAT, ProblemCode, Status};
use scryer_transcode_link::chunks::{AcceptedFile, CHUNK_HASH_HEADER, ReadId, parse_hash_header};
use scryer_transcode_link::enrol::{CoreAddress, Enrolment, WebAddress};
use scryer_transcode_link::handshake::{Accepted, ServerPolicy, WorkerRecord};
use scryer_transcode_link::log::{LogIntake, MAX_BATCH_BYTES, Received};
use scryer_transcode_link::mapped::{MappedSource, read_sample};
use scryer_transcode_link::messages::{
    CrcAnswer, CrcQuery, MAX_REPORT, MAX_UPLOAD_FINISH, Notice, NoticeReader, PassEnd, PassReport, Push, UploadFinish, encode_push,
};
use scryer_transcode_link::metrics::MetricsSnapshot;
use scryer_transcode_link::park::ParkReport;
use scryer_transcode_link::{ErrorKind, Identity, crc64, worker_id};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc};

/// Largest output a job may upload, all targets together; the reference
/// core assembles them in memory.
pub const MAX_ASSEMBLED: u64 = 1 << 30;
/// Bytes of log records the reference core keeps per worker; the oldest go
/// first.
pub const LOG_KEEP_BYTES: u64 = 4 << 20;
/// Events waiting for the test, and pushes waiting for the worker.
const EVENTS: usize = 4096;
const PUSHES: usize = 64;

/// What the worker sent, in the order it arrived.
#[derive(Debug)]
pub enum Event {
    Connected(Accepted),
    CheckIn(Box<CheckIn>),
    Heartbeat(Box<Heartbeat>),
    /// Records as received; `time_ms` and `source` in each are the worker's
    /// claims, `received_ms` is this core's clock.
    Log {
        records: Vec<Received>,
        dropped: u64,
    },
    /// A whole output file, checked against its finish.
    Uploaded {
        job: String,
        target: Target,
        data: Vec<u8>,
    },
    Report {
        job: String,
        run: u32,
        report: Box<PassReport>,
    },
    /// A CRC exchange: how many units the worker asked about.
    Crcs {
        handle: String,
        asked: u64,
        known: bool,
    },
    /// A notice the worker sent up the control stream.
    Notice(Notice),
    /// The worker parked a job.
    Parked {
        worker: String,
        report: ParkReport,
    },
    /// A metrics snapshot from the worker.
    Metrics {
        worker: String,
        snapshot: Box<MetricsSnapshot>,
    },
    /// An upload block arrived while blocks are held
    /// ([`TestCore::hold_blocks`]); it is answered once they are released.
    BlockHeld {
        job: String,
        target: Target,
        offset: u64,
    },
    /// A chunk arrived while chunks are held ([`TestCore::hold_chunks`]); it
    /// is taken once they are released.
    ChunkHeld {
        job: String,
        target: Target,
        index: u32,
    },
    /// An upload's finish is being checked while finishes are held
    /// ([`TestCore::hold_finishes`]).
    FinishHeld {
        job: String,
        target: Target,
    },
    /// An upload's finish was refused with this kind.
    FinishRefused {
        job: String,
        target: Target,
        kind: ErrorKind,
    },
    /// A connection ended. No check-in or heartbeat of it comes after this.
    Closed,
}

/// A chunk that reached this core whole, and what it did with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkSeen {
    pub target: Target,
    pub index: u32,
    pub bytes: u64,
    /// `None` when it was refused.
    pub stored: Option<Stored>,
}

/// The mapped source of the file at `path` as a core sends it: the path,
/// and the quick identity proof the worker checks, computed with the link
/// crate's function.
pub fn mapped_source(path: &std::path::Path) -> std::io::Result<MappedSource> {
    let mut f = std::fs::File::open(path)?;
    let size = f.metadata()?.len();
    let (sample_bytes, sample_blake3) = read_sample(&mut f, size, &mut vec![0u8; 256 * 1024])?;
    let path = path.to_str().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "a path that is not UTF-8"))?.to_string();
    Ok(MappedSource { path, size_bytes: size, sample_bytes, sample_blake3 })
}

#[derive(Default)]
struct Policy {
    token: String,
    worker: Mutex<Option<(Vec<u8>, String)>>,
}

impl ServerPolicy for Policy {
    fn lookup(&self, id: &str) -> WorkerRecord {
        match &*self.worker.lock().unwrap() {
            Some((p, n)) if worker_id(p) == id => WorkerRecord::Enrolled { public: p.clone(), name: n.clone() },
            _ => WorkerRecord::Unknown,
        }
    }

    fn enrol(&self, token: &str, public: &[u8], name: &str) -> Result<(), ErrorKind> {
        let good = scryer_transcode_link::crypto::secret_eq(token.as_bytes(), self.token.as_bytes());
        let mut w = self.worker.lock().unwrap();
        match &*w {
            // The same key again: its Welcome was lost.
            Some((p, _)) if p == public && good => Ok(()),
            Some(_) => Err(ErrorKind::TokenUsed),
            None if good => {
                *w = Some((public.to_vec(), name.to_string()));
                Ok(())
            }
            None => Err(ErrorKind::TokenUnknown),
        }
    }
}

/// The policy for a worker this side started itself, on a stream it holds:
/// there is no token to check. The first key presented is kept, and only
/// that key is taken afterwards.
struct Started(Arc<Policy>);

impl ServerPolicy for Started {
    fn lookup(&self, id: &str) -> WorkerRecord {
        self.0.lookup(id)
    }

    fn enrol(&self, _token: &str, public: &[u8], name: &str) -> Result<(), ErrorKind> {
        let mut w = self.0.worker.lock().unwrap();
        match &*w {
            Some((p, _)) if p == public => Ok(()),
            Some(_) => Err(ErrorKind::WorkerUnknown),
            None => {
                *w = Some((public.to_vec(), name.to_string()));
                Ok(())
            }
        }
    }
}

/// Records kept for one worker, oldest first by receive time.
#[derive(Default)]
struct LogStore {
    records: VecDeque<(u64, Received)>,
    bytes: u64,
    /// Records the worker said it dropped, summed.
    dropped: u64,
}

/// When to lose the link among the chunks of an upload.
#[derive(Default)]
enum Fuse {
    #[default]
    None,
    /// After this many more, the last of them stored and not answered.
    After(u64),
    /// This connection was lost so: it takes no chunk any more.
    Lost(Arc<Accepted>),
}

struct Shared {
    identity: Identity,
    events: mpsc::Sender<Event>,
    leases: Leases,
    checkin: Mutex<Option<CheckIn>>,
    logs_in: LogIntake,
    logs: Mutex<HashMap<String, LogStore>>,
    sources: Mutex<HashMap<String, Bytes>>,
    /// Per source handle: the CRC of each whole unit served. Pruned once no
    /// lease names the handle.
    served: Mutex<HashMap<String, HashMap<u64, u64>>>,
    /// Uploads being assembled, by job and target. Pruned at a finish and
    /// when the job's lease ends.
    uploads: Mutex<HashMap<(String, Target), Vec<u8>>>,
    retain: Mutex<Vec<String>>,
    /// `x-keep-from` answers for segment finishes.
    keep_from: Mutex<HashMap<Target, u64>>,
    /// The connected worker, its push channel and its closer.
    worker: Mutex<Option<String>>,
    control: Mutex<Option<(usize, mpsc::Sender<Bytes>)>>,
    control_ready: Notify,
    closer: Mutex<Option<(usize, Closer)>>,
    /// The connections that are up, each by its [`conn_id`].
    open: Mutex<HashSet<usize>>,
    reads: AtomicU64,
    /// Answer pass reports with 503, so the worker keeps holding the job.
    refuse_reports: AtomicBool,
    /// Answer park reports with 503, so the worker sends them again.
    refuse_parks: AtomicBool,
    /// Drop the connection after this many more upload blocks are written
    /// and before they are answered, as a link lost mid-upload would.
    drop_after_blocks: Mutex<Option<u64>>,
    corrupt_digest: AtomicBool,
    /// Hold one job's uploads, or all of them for an empty id.
    hold_blocks: tokio::sync::watch::Sender<Option<String>>,
    hold_finishes: tokio::sync::watch::Sender<bool>,
    hold_chunks: tokio::sync::watch::Sender<bool>,
    /// Requests that send a chunk and are not done with, whether or not the
    /// worker still waits for them.
    chunks_open: tokio::sync::watch::Sender<usize>,
    /// Announced key files by id, and whether to serve their first byte
    /// changed.
    key_files: Mutex<HashMap<String, Bytes>>,
    corrupt_key_files: AtomicBool,
    /// Disc files received in chunks. No run or job ends them.
    chunks: Mutex<Arc<ChunkStore>>,
    /// Every chunk fails to be stored with this.
    store_fault: Mutex<Option<std::io::ErrorKind>>,
    /// Every chunk is refused with this and not stored.
    refuse_chunks: Mutex<Option<ErrorKind>>,
    /// The disc of each drive job, and the read each run of one is for.
    discs: Mutex<HashMap<String, [u8; 32]>>,
    disc_reads: Mutex<HashMap<(String, u32), ReadId>>,
    chunks_seen: Mutex<Vec<ChunkSeen>>,
    /// Chunks are taken one at a time, so a test counts them exactly.
    chunk_fuse: tokio::sync::Mutex<Fuse>,
    corrupt_chunk: Mutex<Option<u32>>,
    /// Files from this index on have their chunked finish refused.
    refuse_chunked: Mutex<Option<u32>>,
    /// Files from this index on are told to come back later with theirs.
    busy_chunked: Mutex<Option<u32>>,
}

pub struct TestCore {
    pub addr: SocketAddr,
    shared: Arc<Shared>,
    policy: Arc<Policy>,
    events: tokio::sync::Mutex<mpsc::Receiver<Event>>,
    door: Arc<Door>,
    /// Links that came in at a web address ([`TestCore::web`]).
    web_links: Arc<AtomicU64>,
}

impl Drop for TestCore {
    fn drop(&mut self) {
        // The folder this core made for itself at its start.
        let _ = std::fs::remove_dir_all(self.shared.chunks().root());
    }
}

impl TestCore {
    pub async fn start() -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (tx, rx) = mpsc::channel(EVENTS);
        let token = scryer_transcode_link::crypto::hex(&scryer_transcode_link::crypto::random::<16>());
        let policy = Arc::new(Policy { token, ..Default::default() });
        let shared = Arc::new(Shared {
            identity: Identity::generate(),
            events: tx,
            leases: Leases::new(UploadLimits::default()),
            checkin: Mutex::default(),
            logs_in: LogIntake::default(),
            logs: Default::default(),
            sources: Default::default(),
            served: Default::default(),
            uploads: Default::default(),
            retain: Default::default(),
            keep_from: Default::default(),
            worker: Default::default(),
            control: Default::default(),
            control_ready: Notify::new(),
            closer: Default::default(),
            open: Default::default(),
            reads: Default::default(),
            refuse_reports: Default::default(),
            refuse_parks: Default::default(),
            drop_after_blocks: Default::default(),
            corrupt_digest: Default::default(),
            hold_blocks: tokio::sync::watch::channel(None).0,
            hold_finishes: tokio::sync::watch::channel(false).0,
            hold_chunks: tokio::sync::watch::channel(false).0,
            chunks_open: tokio::sync::watch::channel(0).0,
            key_files: Default::default(),
            corrupt_key_files: Default::default(),
            chunks: Mutex::new(Arc::new(ChunkStore::open(crate::fixture::temp("core-chunks"))?)),
            store_fault: Mutex::default(),
            refuse_chunks: Mutex::default(),
            discs: Default::default(),
            disc_reads: Default::default(),
            chunks_seen: Default::default(),
            chunk_fuse: Default::default(),
            corrupt_chunk: Default::default(),
            refuse_chunked: Default::default(),
            busy_chunked: Default::default(),
        });
        let me = Arc::new(Identity::from_seed(*shared.identity.seed()));
        let door = Arc::new(Door::new(ServeLimits::default()));
        tokio::spawn(serve_through(listener, door.clone(), me, policy.clone(), shared.clone()));
        Ok(Self { addr, shared, policy, events: tokio::sync::Mutex::new(rx), door, web_links: Default::default() })
    }

    /// Take links at a web address too, under the path `base` (empty, or
    /// `/` and more): a WebSocket at the link's path with its subprotocol,
    /// and 404 for anything else. Served as those of [`TestCore::addr`] are.
    pub async fn web(&self, base: &str) -> std::io::Result<WebAddress> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let at: WebAddress =
            format!("http://{}{base}", listener.local_addr()?).parse().map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let path = at.link_path();
        let (door, policy, shared, links) = (self.door.clone(), self.policy.clone(), self.shared.clone(), self.web_links.clone());
        tokio::spawn(async move {
            while let Ok((tcp, peer)) = listener.accept().await {
                let _ = tcp.set_nodelay(true);
                let (path, policy, shared, links) = (path.clone(), policy.clone(), shared.clone(), links.clone());
                let Some(admitted) = door.admit() else { continue };
                tokio::spawn(async move {
                    let Ok(socket) = accept_link(tcp, &path).await else { return };
                    links.fetch_add(1, Ordering::Relaxed);
                    let me = Identity::from_seed(*shared.identity.seed());
                    let _ = admitted.serve(Carrier::new(socket), &peer.to_string(), &me, &*policy, shared).await;
                });
            }
        });
        Ok(at)
    }

    /// How many links came in at a web address so far.
    pub fn web_links(&self) -> u64 {
        self.web_links.load(Ordering::Relaxed)
    }

    /// The fingerprint of this core's key.
    pub fn fingerprint(&self) -> String {
        self.shared.identity.fingerprint()
    }

    /// Serve one worker on a stream that is already open, as a core does
    /// for a worker it started itself with the link on the worker's
    /// standard input and output. No token is checked; the first key is
    /// kept and only it is taken again. Returns when the connection ends.
    pub async fn serve_stream<S>(&self, io: S) -> Result<(), scryer_transcode_link::LinkError>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let me = Identity::from_seed(*self.shared.identity.seed());
        serve_one(io, "a started worker", &me, &Started(self.policy.clone()), ServeLimits::default(), self.shared.clone()).await
    }

    /// The enrolment string a worker takes once.
    pub fn enrolment(&self) -> String {
        self.enrolment_at(self.addr.into())
    }

    /// The same, leading to `address`.
    pub fn enrolment_at(&self, address: CoreAddress) -> String {
        Enrolment { address, fingerprint: self.shared.identity.fingerprint(), token: self.policy.token.clone() }.encode()
    }

    pub fn add_source(&self, handle: &str, data: Bytes) {
        self.shared.sources.lock().unwrap().insert(handle.into(), data);
    }

    /// The jobs listed in the first push of each session.
    pub fn set_retain(&self, jobs: Vec<String>) {
        *self.shared.retain.lock().unwrap() = jobs;
    }

    /// Answer the finish of `target` with this `x-keep-from`.
    pub fn set_keep_from(&self, target: Target, byte: u64) {
        self.shared.keep_from.lock().unwrap().insert(target, byte);
    }

    /// Answer pass reports with 503 (the report is still an event): the
    /// worker then keeps the job, its cache and its spill.
    pub fn refuse_reports(&self, on: bool) {
        self.shared.refuse_reports.store(on, Ordering::Relaxed);
    }

    /// Answer park reports with 503 (the report is still an event).
    pub fn refuse_parks(&self, on: bool) {
        self.shared.refuse_parks.store(on, Ordering::Relaxed);
    }

    /// After `n` more upload blocks are written, drop the connection before
    /// answering the last one: the core keeps the block, the worker never
    /// hears it was taken.
    pub fn drop_link_after_blocks(&self, n: u64) {
        *self.shared.drop_after_blocks.lock().unwrap() = Some(n);
    }

    /// Take `n` more chunks, then drop the connection before answering the
    /// last one. No other chunk of that connection is taken.
    pub async fn drop_link_after_chunks(&self, n: u64) {
        *self.shared.chunk_fuse.lock().await = Fuse::After(n);
    }

    /// Change a byte of the next chunk of this index before looking at it, as
    /// a fault on its way would.
    pub fn corrupt_next_chunk(&self, index: u32) {
        *self.shared.corrupt_chunk.lock().unwrap() = Some(index);
    }

    /// Refuse the finish of every file sent in chunks from this index on, with
    /// a reason no worker knows; `None` takes them all again.
    pub fn refuse_chunked_finishes(&self, from: Option<u32>) {
        *self.shared.refuse_chunked.lock().unwrap() = from;
    }

    /// Answer the finish of every file sent in chunks from this index on as a
    /// busy core does; `None` takes them all again.
    pub fn busy_chunked_finishes(&self, from: Option<u32>) {
        *self.shared.busy_chunked.lock().unwrap() = from;
    }

    /// The chunks that arrived since this was last asked, in order.
    pub fn take_chunks_seen(&self) -> Vec<ChunkSeen> {
        std::mem::take(&mut *self.shared.chunks_seen.lock().unwrap())
    }

    /// Until this core is done with every chunk that was sent to it. A worker
    /// that gives an upload up cancels the chunks it has on their way, and one
    /// that arrived whole is still taken after that: the report of the pass can
    /// come first. Requests are taken in the order they came, so whoever has
    /// seen a later check-in of the same connection waits for all of them.
    pub async fn chunks_settled(&self) {
        // `self` holds the sender, so the wait cannot fail.
        let _ = self.shared.chunks_open.subscribe().wait_for(|open| *open == 0).await;
    }

    /// Lose everything held of `read`, as a core without its store.
    pub fn forget_read(&self, read: ReadId) -> std::io::Result<()> {
        self.shared.chunks().forget(read)
    }

    /// Whether file `index` of `read` is accepted.
    pub fn has_accepted(&self, read: ReadId, index: u32) -> bool {
        self.shared.chunks().accepted(read, index).is_ok()
    }

    /// How well accepted file `index` of `read` was read, as reports said.
    pub fn said(&self, read: ReadId, index: u32) -> std::io::Result<Option<AcceptedFile>> {
        self.shared.chunks().said(read, index)
    }

    /// Open the store of received chunks anew from its folder, as a core
    /// started again does.
    pub fn reopen_store(&self) -> std::io::Result<()> {
        let root = self.shared.chunks().root().to_path_buf();
        *self.shared.chunks.lock().unwrap() = Arc::new(ChunkStore::open(root)?);
        Ok(())
    }

    /// Fail to store every chunk with `kind` from now on, or none.
    pub fn fail_store(&self, kind: Option<std::io::ErrorKind>) {
        *self.shared.store_fault.lock().unwrap() = kind;
    }

    /// Refuse every chunk with `kind` from now on, or none, as for a job the
    /// core has let go. Reports are still taken.
    pub fn refuse_chunks(&self, kind: Option<ErrorKind>) {
        *self.shared.refuse_chunks.lock().unwrap() = kind;
    }

    /// The import `read` was for is over: drop it here and on the worker.
    pub async fn release_read(&self, read: ReadId) -> anyhow::Result<()> {
        self.forget_read(read)?;
        self.push(&Push::ReleaseReads { reads: vec![read] }, &[]).await
    }

    /// Refuse the next finished upload as a whole-file mismatch, after its
    /// block CRCs passed and whether or not it names a digest.
    pub fn corrupt_next_digest(&self) {
        self.shared.corrupt_digest.store(true, Ordering::SeqCst);
    }

    /// Hold every upload block unanswered from now on (each is announced
    /// as an [`Event::BlockHeld`]), or release them.
    pub fn hold_blocks(&self, on: bool) {
        self.shared.hold_blocks.send_replace(on.then(String::new));
    }

    /// Hold just this job's uploads until released by hold_blocks(false).
    pub fn hold_job(&self, job: &str) {
        self.shared.hold_blocks.send_replace(Some(job.into()));
    }

    /// Keep checking every finish that arrives from now on, as a core slow
    /// to read the file back does (each is announced as an
    /// [`Event::FinishHeld`]), or let them go on.
    pub fn hold_finishes(&self, on: bool) {
        self.shared.hold_finishes.send_replace(on);
    }

    /// Hold every chunk that arrives from now on before it is taken (each is
    /// announced as an [`Event::ChunkHeld`]), or let them go on.
    pub fn hold_chunks(&self, on: bool) {
        self.shared.hold_chunks.send_replace(on);
    }

    /// Source reads served so far.
    pub fn reads(&self) -> u64 {
        self.shared.reads.load(Ordering::Relaxed)
    }

    /// The connected worker's log as kept, by receive time, and the drops it
    /// reported.
    pub fn logs(&self) -> (Vec<Received>, u64) {
        let w = self.shared.worker.lock().unwrap().clone().unwrap_or_default();
        let logs = self.shared.logs.lock().unwrap();
        logs.get(&w).map(|s| (s.records.iter().map(|(_, r)| r.clone()).collect(), s.dropped)).unwrap_or_default()
    }

    /// Push down the control stream, once the worker has opened it. A job or
    /// pass push is granted to the worker first: its reads and uploads are
    /// accepted only under that lease.
    pub async fn push(&self, p: &Push, attachment: &[u8]) -> anyhow::Result<()> {
        let frame = encode_push(p, attachment)?;
        let tx = loop {
            let ready = self.shared.control_ready.notified();
            if let Some((_, tx)) = self.shared.control.lock().unwrap().clone() {
                break tx;
            }
            tokio::time::timeout(Duration::from_secs(60), ready).await.map_err(|_| anyhow::anyhow!("no control stream"))?;
        };
        let worker = self.shared.worker.lock().unwrap().clone().unwrap_or_default();
        match p {
            Push::Job { job, drive: Some(drive), .. } => {
                if let Some(fingerprint) = drive.fingerprint {
                    self.shared.discs.lock().unwrap().insert(job.clone(), fingerprint);
                }
                self.shared.leases.grant(
                    &worker,
                    JobGrant { job: job.clone(), handle: String::new(), size: 0, output_budget: scryer_transcode_link::api::MAX_NAVIGATION_BYTES },
                );
            }
            Push::Job { job, handle, size, prefetch, resource, .. } => {
                // A preview job's budget is the previews' bound.
                let output_budget = if resource.as_deref() == Some("preview") { scryer_transcode_link::api::MAX_PREVIEW_BYTES } else { MAX_ASSEMBLED };
                self.shared.leases.grant(&worker, JobGrant { job: job.clone(), handle: handle.clone(), size: *size, output_budget });
                // Pre-fetched units are served too: their CRCs vouch for them.
                let mut served = self.shared.served.lock().unwrap();
                let m = served.entry(handle.clone()).or_default();
                for u in prefetch {
                    m.insert(u.index, u.crc);
                }
            }
            Push::Pass { job, run, spec, resume, .. } if spec.kind.is_drive() => {
                // What the pages of the disc's menu may add to the job.
                let pages = {
                    let checkin = self.shared.checkin.lock().unwrap();
                    checkin.as_ref().and_then(|c| c.optical.as_ref()).map_or(0, scryer_transcode_link::accept::menu_pages_room)
                };
                if let Some(read) = &spec.disc_read {
                    let output_budget = read.files.iter().map(|f| f.length).sum::<u64>() + pages;
                    self.shared.end_job(&worker, job);
                    self.shared.leases.grant(&worker, JobGrant { job: job.clone(), handle: String::new(), size: 0, output_budget });
                }
                // A title scan sends nothing but its report.
                if spec.kind == scryer_transcode_command::PassKind::DiscTitleScan {
                    self.shared.end_job(&worker, job);
                    self.shared.leases.grant(&worker, JobGrant { job: job.clone(), handle: String::new(), size: 0, output_budget: 0 });
                }
                if let Some(read) = &spec.title_read {
                    let output_budget = read.titles.iter().map(|t| t.max_bytes).sum::<u64>() + pages;
                    self.shared.end_job(&worker, job);
                    self.shared.leases.grant(&worker, JobGrant { job: job.clone(), handle: String::new(), size: 0, output_budget });
                }
                if let Some(read) = &spec.range_read {
                    let output_budget = read.merged().unwrap_or_default().iter().map(|f| f.length).sum();
                    self.shared.end_job(&worker, job);
                    self.shared.leases.grant(&worker, JobGrant { job: job.clone(), handle: String::new(), size: 0, output_budget });
                }
                if spec.kind == scryer_transcode_command::PassKind::DiscMenuClips {
                    let output_budget = {
                        let checkin = self.shared.checkin.lock().unwrap();
                        checkin.as_ref().and_then(|c| c.optical.as_ref()).map_or(0, scryer_transcode_link::accept::output_budget)
                    };
                    self.shared.end_job(&worker, job);
                    self.shared.leases.grant(&worker, JobGrant { job: job.clone(), handle: String::new(), size: 0, output_budget });
                }
                let c = self.shared.checkin.lock().unwrap();
                // A read that stays with the worker sends nothing but its report.
                if let Some(resume) = resume.filter(|r| !r.hold) {
                    let fingerprint = self.shared.discs.lock().unwrap().get(job).copied();
                    let read = fingerprint.and_then(|f| ReadId::of(&f, spec)).ok_or_else(|| anyhow::anyhow!("no disc to resume"))?;
                    let offered = c.as_ref().and_then(|c| Some((c.optical.as_ref()?, &c.ffmpeg)));
                    let leases = &self.shared.leases;
                    let granted = offered.is_some_and(|(o, ffmpeg)| match resume.menu_first {
                        true => leases.allow_menu_first_read(&worker, job, *run, spec, o, ffmpeg),
                        false => leases.allow_resumed_read(&worker, job, *run, spec, o, ffmpeg),
                    });
                    anyhow::ensure!(granted, "resumed read was not granted");
                    self.shared.disc_reads.lock().unwrap().insert((job.clone(), *run), read);
                } else {
                    anyhow::ensure!(c.as_ref().is_some_and(|c| self.shared.leases.allow_pass(&worker, job, *run, spec, c)), "drive pass was not granted");
                }
            }
            Push::Pass { job, run, spec, .. }
                if matches!(
                    spec.kind,
                    scryer_transcode_command::PassKind::Stills | scryer_transcode_command::PassKind::PreviewClip | scryer_transcode_command::PassKind::MenuText
                ) =>
            {
                let c = self.shared.checkin.lock().unwrap();
                anyhow::ensure!(c.as_ref().is_some_and(|c| self.shared.leases.allow_pass(&worker, job, *run, spec, c)), "preview pass was not granted");
            }
            Push::Pass { job, run, spec, .. } => {
                match spec.kind {
                    scryer_transcode_command::PassKind::TitleBuild => {
                        let c = self.shared.checkin.lock().unwrap();
                        c.as_ref().is_some_and(|c| self.shared.leases.allow_title_build(&worker, job, *run, &c.ffmpeg))
                    }
                    _ => self.shared.leases.allow_run(&worker, job, *run),
                };
            }
            Push::Cancel { job } => self.shared.end_job(&worker, job),
            _ => {}
        }
        tx.send(frame).await.map_err(|_| anyhow::anyhow!("the control stream closed"))
    }

    /// Announce `files` as the whole set of key files for the connected
    /// worker, and serve them.
    pub async fn announce_key_files(&self, files: &[(&str, Bytes)]) -> anyhow::Result<()> {
        let worker = self.shared.worker.lock().unwrap().clone().unwrap_or_default();
        let announced = files.iter().map(|(id, data)| scryer_transcode_link::keys::KeyFile::new(*id, data)).collect();
        let push = self.shared.leases.announce_key_files(&worker, announced).ok_or_else(|| anyhow::anyhow!("key file set out of bounds"))?;
        *self.shared.key_files.lock().unwrap() = files.iter().map(|(id, data)| (id.to_string(), data.clone())).collect();
        self.push(&push, &[]).await
    }

    /// Serve every key file with its first byte changed.
    pub fn corrupt_key_files(&self, on: bool) {
        self.shared.corrupt_key_files.store(on, Ordering::SeqCst);
    }

    /// Drop the current connection, as a network failure would.
    pub fn drop_link(&self) {
        self.shared.close_link();
    }

    /// The next event, or `None` after `limit`.
    pub async fn next(&self, limit: Duration) -> Option<Event> {
        tokio::time::timeout(limit, self.events.lock().await.recv()).await.ok().flatten()
    }

    /// Events until one `pick` takes, within `limit`; the others are dropped.
    pub async fn wait_for<T>(&self, limit: Duration, mut pick: impl FnMut(Event) -> Option<T>) -> Option<T> {
        let until = tokio::time::Instant::now() + limit;
        loop {
            let left = until.checked_duration_since(tokio::time::Instant::now())?;
            if let Some(t) = pick(self.next(left).await?) {
                return Some(t);
            }
        }
    }

    /// The first check-in whose worker has ended its first probes, so
    /// that it takes passes and trials, within `limit`. Events before it
    /// are dropped.
    pub async fn wait_ready(&self, limit: Duration) -> Option<Box<CheckIn>> {
        self.wait_for(limit, |e| match e {
            Event::CheckIn(c) if !c.status.health.iter().any(|p| p.code == ProblemCode::Probing) => Some(c),
            _ => None,
        })
        .await
    }

    /// The worker says it holds `job`, within `limit`. Push the job's pass
    /// only after this: until then the worker goes on saying so, and what it
    /// says of the job later ([`Self::wait_released`]) cannot have been said
    /// before it took it. Events before it are dropped.
    pub async fn wait_taken(&self, limit: Duration, job: &str) -> Option<()> {
        self.wait_for(limit, |e| lists_job(&e, job)?.then_some(())).await
    }

    /// The worker says it no longer holds `job`, within `limit`: the job's
    /// resource takes the next one. A worker frees a done job's resource only
    /// once the core has accepted the job's report, so the report alone does
    /// not say so. Call it after [`Self::wait_taken`] for the same job.
    /// Events before it are dropped.
    pub async fn wait_released(&self, limit: Duration, job: &str) -> Option<()> {
        self.wait_for(limit, |e| (!lists_job(&e, job)?).then_some(())).await
    }
}

/// Whether the status in `e` lists `job` as held; `None` for an event that
/// carries no status. A worker sends its check-ins and heartbeats one after
/// another, so they arrive in the order they were made.
fn lists_job(e: &Event, job: &str) -> Option<bool> {
    let status: &Status = match e {
        Event::CheckIn(c) => &c.status,
        Event::Heartbeat(h) => &h.status,
        _ => return None,
    };
    Some(status.jobs.iter().any(|j| matches!(j, JobState::Running { job: held, .. } if held == job)))
}

impl Shared {
    fn chunks(&self) -> Arc<ChunkStore> {
        self.chunks.lock().unwrap().clone()
    }

    /// The job is over: its lease, its partial uploads, and the CRCs of a
    /// source no other lease names.
    fn end_job(&self, worker: &str, job: &str) {
        let handles: Vec<String> = self.served.lock().unwrap().keys().cloned().collect();
        self.leases.end(worker, job);
        self.uploads.lock().unwrap().retain(|(j, _), _| j != job);
        let mut served = self.served.lock().unwrap();
        for h in handles {
            if !self.leases.handle_in_use(&h) {
                served.remove(&h);
            }
        }
    }

    /// The read a chunked target belongs to, and its file there.
    fn read_of(&self, job: &str, target: Target) -> Option<(ReadId, u32)> {
        let (Target::Disc { run, index } | Target::Title { run, index }) = target else { return None };
        self.disc_reads.lock().unwrap().get(&(job.to_string(), run)).map(|read| (*read, index))
    }

    fn close_link(&self) {
        *self.control.lock().unwrap() = None;
        if let Some((_, c)) = self.closer.lock().unwrap().take() {
            c.close();
        }
    }

    /// Tell the test what `who` says of itself, unless its connection has
    /// ended: a request runs in its own task, which can outlive that, and a
    /// test would take what it says for the next worker's.
    async fn tell(&self, who: &Accepted, event: impl FnOnce() -> Event) {
        let Ok(room) = self.events.reserve().await else { return };
        // Held over the send: `closed` takes it too.
        let open = self.open.lock().unwrap();
        if open.contains(&conn_id(who)) {
            room.send(event());
        }
    }

    fn keep_logs(&self, worker: &str, records: Vec<Received>, bytes: u64, dropped: u64) {
        let mut logs = self.logs.lock().unwrap();
        let s = logs.entry(worker.to_string()).or_default();
        s.dropped = s.dropped.saturating_add(dropped);
        let each = bytes / records.len().max(1) as u64;
        for r in records {
            s.records.push_back((each, r));
            s.bytes += each;
        }
        let mut freed = 0;
        while s.bytes > LOG_KEEP_BYTES {
            let Some((b, _)) = s.records.pop_front() else { break };
            s.bytes -= b;
            freed += b;
        }
        drop(logs);
        self.logs_in.released(worker, freed);
    }
}

/// A chunk's request, open until this is dropped.
struct OpenChunk(Arc<Shared>);

impl OpenChunk {
    fn new(core: Arc<Shared>) -> Self {
        core.chunks_open.send_modify(|open| *open += 1);
        Self(core)
    }
}

impl Drop for OpenChunk {
    fn drop(&mut self) {
        self.0.chunks_open.send_modify(|open| *open -= 1);
    }
}

impl Handler for Shared {
    fn opened(&self, accepted: &Accepted, _peer: &str, closer: Closer) {
        *self.worker.lock().unwrap() = Some(accepted.worker_id.clone());
        *self.closer.lock().unwrap() = Some((conn_id(accepted), closer));
        self.open.lock().unwrap().insert(conn_id(accepted));
        let _ = self.events.try_send(Event::Connected(accepted.clone()));
    }

    fn request(self: Arc<Self>, who: Arc<Accepted>, req: http::Request<h2::RecvStream>, respond: SendResponse<Bytes>) -> BoxFuture {
        // Counted here, in the order the requests came, and not in the task.
        let path = req.uri().path_and_query().map_or("", |p| p.as_str());
        let chunk = matches!(Route::parse(req.method().as_str(), path), Ok(Route::UploadChunk { .. })).then(|| OpenChunk::new(self.clone()));
        Box::pin(async move {
            let _chunk = chunk;
            let _ = request(self, who, req, respond).await;
        })
    }

    fn parked(&self, who: &Accepted, report: ParkReport) -> Result<(), scryer_transcode_link::LinkError> {
        // Decided before the event goes out: a test that turns refusals off
        // once it sees the event does not change this answer.
        let refuse = self.refuse_parks.load(Ordering::Relaxed);
        let _ = self.events.try_send(Event::Parked { worker: who.worker_id.clone(), report });
        if refuse {
            return Err(scryer_transcode_link::LinkError::new(ErrorKind::Busy, "park reports refused"));
        }
        Ok(())
    }

    fn metrics(&self, who: &Accepted, snapshot: MetricsSnapshot) -> Result<(), scryer_transcode_link::LinkError> {
        let _ = self.events.try_send(Event::Metrics { worker: who.worker_id.clone(), snapshot: Box::new(snapshot) });
        Ok(())
    }

    fn closed(&self, accepted: &Accepted) {
        // Only this connection's: a new one may already have opened.
        let id = conn_id(accepted);
        {
            let mut c = self.control.lock().unwrap();
            if c.as_ref().is_some_and(|(i, _)| *i == id) {
                *c = None;
            }
        }
        {
            let mut c = self.closer.lock().unwrap();
            if c.as_ref().is_some_and(|(i, _)| *i == id) {
                *c = None;
            }
        }
        let mut open = self.open.lock().unwrap();
        open.remove(&id);
        let _ = self.events.try_send(Event::Closed);
    }
}

/// One connection: its handshake result stays at one address for the
/// connection's life.
fn conn_id(a: &Accepted) -> usize {
    std::ptr::from_ref(a) as usize
}

fn status(respond: &mut SendResponse<Bytes>, code: u16, reason: Option<&str>) -> anyhow::Result<()> {
    let mut b = http::Response::builder().status(code);
    if let Some(r) = reason {
        b = b.header(REASON_HEADER, r);
    }
    respond.send_response(b.body(())?, true)?;
    Ok(())
}

/// A refusal with the error's reason code: 4xx, so the worker does not
/// retry the same request.
fn refuse(respond: &mut SendResponse<Bytes>, e: &scryer_transcode_link::LinkError) -> anyhow::Result<()> {
    let code = match e.kind() {
        ErrorKind::LeaseUnknown => 404,
        ErrorKind::BodyTooLarge | ErrorKind::UploadQuota | ErrorKind::LogQuota => 413,
        ErrorKind::UploadOffset
        | ErrorKind::UploadMismatch
        | ErrorKind::UploadCommitted
        | ErrorKind::ChunkMismatch
        | ErrorKind::UploadIncomplete
        | ErrorKind::StoreFull
        | ErrorKind::StoreFailed => 409,
        ErrorKind::LogRate | ErrorKind::Busy => 429,
        _ => 400,
    };
    status(respond, code, Some(e.code()))
}

async fn with_body(respond: &mut SendResponse<Bytes>, headers: &[(&str, String)], body: Bytes) -> anyhow::Result<()> {
    let mut b = http::Response::builder().status(200);
    for (k, v) in headers {
        b = b.header(*k, v);
    }
    let mut tx = respond.send_response(b.body(())?, body.is_empty())?;
    if !body.is_empty() {
        send_all(&mut tx, body, true).await?;
    }
    Ok(())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

async fn request(s: Arc<Shared>, who: Arc<Accepted>, req: http::Request<h2::RecvStream>, mut respond: SendResponse<Bytes>) -> anyhow::Result<()> {
    let path = req.uri().path_and_query().map(|p| p.as_str()).unwrap_or("");
    let route = match Route::parse(req.method().as_str(), path) {
        Ok(r) => r,
        Err(e) => return refuse(&mut respond, &e),
    };
    // Nothing below reaches a job except through the worker's lease.
    let authorized = match s.leases.authorize(&who.worker_id, route) {
        Ok(a) => a,
        Err(e) => return refuse(&mut respond, &e),
    };
    let crc = req.headers().get(CRC_HEADER).and_then(|v| parse_crc_header(v.as_bytes()));
    let chunk_hash = req.headers().get(CHUNK_HASH_HEADER).and_then(|v| parse_hash_header(v.as_bytes()));
    let mut body = req.into_body();
    if let Some(r) = take_worker_report(&*s, &who, &authorized, &mut body).await {
        return match r {
            Ok(()) => status(&mut respond, 204, None),
            Err(e) => refuse(&mut respond, &e),
        };
    }
    match authorized {
        Authorized::CheckIn => match CheckIn::decode_for(&read_body(&mut body, MAX_CHECKIN).await?, &who) {
            Ok(c) => {
                s.tell(&who, || {
                    *s.checkin.lock().unwrap() = Some(c.clone());
                    Event::CheckIn(Box::new(c))
                })
                .await;
                status(&mut respond, 204, None)
            }
            Err(e) => refuse(&mut respond, &e),
        },
        Authorized::Heartbeat => match Heartbeat::decode(&read_body(&mut body, MAX_HEARTBEAT).await?) {
            Ok(h) => {
                s.tell(&who, || Event::Heartbeat(Box::new(h))).await;
                status(&mut respond, 204, None)
            }
            Err(e) => refuse(&mut respond, &e),
        },
        Authorized::Log => {
            let raw = read_body(&mut body, MAX_BATCH_BYTES).await?;
            match s.logs_in.accept(&who.worker_id, &raw, std::time::Instant::now(), now_ms()) {
                Ok(a) => {
                    s.keep_logs(&who.worker_id, a.records.clone(), a.bytes, a.dropped);
                    let _ = s.events.send(Event::Log { records: a.records, dropped: a.dropped }).await;
                    status(&mut respond, 204, None)
                }
                Err(e) => refuse(&mut respond, &e),
            }
        }
        Authorized::Control => {
            let mut tx = respond.send_response(http::Response::builder().status(200).body(())?, false)?;
            let (ptx, mut prx) = mpsc::channel::<Bytes>(PUSHES);
            let jobs = s.retain.lock().unwrap().clone();
            ptx.send(encode_push(&Push::Retain { jobs }, &[])?).await?;
            *s.control.lock().unwrap() = Some((conn_id(&who), ptx));
            s.control_ready.notify_waiters();
            // Pushes go down; notices come up the request body. A notice
            // that breaks its bounds ends the stream.
            let mut notices = NoticeReader::default();
            let mut up = true;
            loop {
                tokio::select! {
                    frame = prx.recv() => match frame {
                        Some(frame) => send_all(&mut tx, frame, false).await?,
                        None => return Ok(()),
                    },
                    chunk = body.data(), if up => match chunk {
                        Some(chunk) => {
                            let chunk = chunk?;
                            let _ = body.flow_control().release_capacity(chunk.len());
                            notices.feed(&chunk);
                            while let Some(n) = notices.next_notice()? {
                                let _ = s.events.send(Event::Notice(n)).await;
                            }
                        }
                        None => up = false,
                    },
                }
            }
        }
        Authorized::Read { source, offset, length } => {
            let src = s.sources.lock().unwrap().get(source.handle()).cloned();
            let Some(src) = src.filter(|b| b.len() as u64 == source.size()) else { return status(&mut respond, 404, Some("TESTCORE_NO_SOURCE")) };
            // The lease bounded the range by the source's size.
            let data = src.slice(offset as usize..(offset + length) as usize);
            if offset.is_multiple_of(UNIT) {
                let mut served = s.served.lock().unwrap();
                let m = served.entry(source.handle().to_string()).or_default();
                for (i, chunk) in data.chunks(UNIT as usize).enumerate() {
                    // A whole unit, or the source's last one.
                    let at = offset + i as u64 * UNIT;
                    if chunk.len() as u64 == UNIT || at + chunk.len() as u64 == src.len() as u64 {
                        m.insert(at / UNIT, crc64(chunk));
                    }
                }
            }
            s.reads.fetch_add(1, Ordering::Relaxed);
            let c = crc64(&data);
            with_body(&mut respond, &[(CRC_HEADER, crc_header_value(c))], data).await
        }
        Authorized::KeyFile { id, offset, length } => {
            let file = s.key_files.lock().unwrap().get(&id).cloned();
            let Some(file) = file else { return status(&mut respond, 404, Some("TESTCORE_NO_KEY_FILE")) };
            // The lease bounded the range by the announced length.
            let mut data = file.slice(offset as usize..(offset + length) as usize).to_vec();
            if offset == 0 && s.corrupt_key_files.load(Ordering::SeqCst) {
                data[0] ^= 1;
            }
            with_body(&mut respond, &[], Bytes::from(data)).await
        }
        Authorized::Crcs { source } => {
            let q: CrcQuery = match serde_json::from_slice(&read_body(&mut body, MAX_JSON_BODY).await?) {
                Ok(q) => q,
                Err(_) => return status(&mut respond, 400, Some("TESTCORE_MALFORMED")),
            };
            let Some(asked) = q.count(source.size().div_ceil(UNIT)) else { return status(&mut respond, 400, Some("TESTCORE_MALFORMED")) };
            let served = s.served.lock().unwrap().get(source.handle()).cloned();
            let answer = match &served {
                None => CrcAnswer { known: false, crcs: vec![] },
                Some(m) => CrcAnswer { known: true, crcs: q.runs.iter().flat_map(|&(a, b)| a..b).map(|u| m.get(&u).copied()).collect() },
            };
            let _ = s.events.send(Event::Crcs { handle: source.handle().to_string(), asked, known: answer.known }).await;
            let body = Bytes::from(serde_json::to_vec(&answer)?);
            let c = crc64(&body);
            with_body(&mut respond, &[(CRC_HEADER, crc_header_value(c))], body).await
        }
        Authorized::UploadBlock { upload, offset } => {
            let data = read_body(&mut body, MAX_UPLOAD_BLOCK).await?;
            if crc != Some(crc64(&data)) {
                return status(&mut respond, 400, Some("TESTCORE_BLOCK_CRC"));
            }
            let held = |id: &Option<String>| id.as_ref().is_some_and(|id| id.is_empty() || id == upload.job());
            if held(&s.hold_blocks.borrow()) {
                let _ = s.events.send(Event::BlockHeld { job: upload.job().to_string(), target: upload.target(), offset }).await;
                let _ = s.hold_blocks.subscribe().wait_for(|id| !held(id)).await;
            }
            let block = match s.leases.admit(&upload, offset, data.len() as u64) {
                Ok(b) => b,
                // The bytes held in order go back beside the refusal, so a
                // worker resending after a lost answer goes on from there.
                Err(e) if e.kind() == ErrorKind::UploadOffset && s.leases.received(&upload).is_some() => {
                    let r = s.leases.received(&upload).unwrap_or(0);
                    let b = http::Response::builder().status(409).header(REASON_HEADER, e.code()).header(RECEIVED_HEADER, r.to_string());
                    respond.send_response(b.body(())?, true)?;
                    return Ok(());
                }
                Err(e) => return refuse(&mut respond, &e),
            };
            {
                let mut ups = s.uploads.lock().unwrap();
                let buf = ups.entry((upload.job().to_string(), upload.target())).or_default();
                // The block window bounds `end`; bytes not yet written are
                // never accepted, because a finish seals only a target with
                // every byte below its size written.
                let end = offset as usize + data.len();
                if buf.len() < end {
                    buf.resize(end, 0);
                }
                buf[offset as usize..end].copy_from_slice(&data);
            }
            block.written();
            let drop_now = {
                let mut d = s.drop_after_blocks.lock().unwrap();
                match d.as_mut() {
                    Some(0) | None => false,
                    Some(n) => {
                        *n -= 1;
                        if *n == 0 {
                            *d = None;
                            true
                        } else {
                            false
                        }
                    }
                }
            };
            if drop_now {
                s.close_link();
                return Ok(());
            }
            status(&mut respond, 204, None)
        }
        Authorized::UploadFinish { upload } => {
            let f = match UploadFinish::decode(&read_body(&mut body, MAX_UPLOAD_FINISH).await?) {
                Ok(f) => f,
                Err(e) => return refuse(&mut respond, &e),
            };
            let sealed = match s.leases.seal(&upload, &f) {
                Ok(x) => x,
                Err(e) => {
                    refuse(&mut respond, &e)?;
                    let _ = s.events.send(Event::FinishRefused { job: upload.job().to_string(), target: upload.target(), kind: e.kind() }).await;
                    return Ok(());
                }
            };
            if *s.hold_finishes.borrow() {
                let _ = s.events.send(Event::FinishHeld { job: upload.job().to_string(), target: upload.target() }).await;
                let _ = s.hold_finishes.subscribe().wait_for(|held| !held).await;
            }
            let key = (upload.job().to_string(), upload.target());
            let data = s.uploads.lock().unwrap().remove(&key).unwrap_or_default();
            if data.len() as u64 != f.size || crc64(&data) != f.crc {
                // Dropping the seal fails the target.
                return status(&mut respond, 409, Some("TESTCORE_FILE_CRC"));
            }
            let corrupt = s.corrupt_digest.swap(false, Ordering::SeqCst);
            if corrupt || f.blake3.is_some_and(|digest| digest != scryer_transcode_link::blake3_digest(&data)) {
                return status(&mut respond, 409, Some("TESTCORE_FILE_DIGEST"));
            }
            // The "rename": the file becomes the job's output only while the
            // lease stands.
            if let Err(e) = s.leases.commit(sealed, || Ok(())).and_then(Commit::standing) {
                return refuse(&mut respond, &e);
            }
            let keep = s.keep_from.lock().unwrap().get(&upload.target()).copied();
            let _ = s.events.send(Event::Uploaded { job: key.0, target: key.1, data }).await;
            let mut b = http::Response::builder().status(204);
            if let Some(k) = keep {
                b = b.header(KEEP_FROM_HEADER, k.to_string());
            }
            respond.send_response(b.body(())?, true)?;
            Ok(())
        }
        Authorized::HeldChunks { file, from, count } => {
            let Some((read, index)) = s.read_of(file.upload().job(), file.upload().target()) else { return status(&mut respond, 404, None) };
            let (store, size) = (s.chunks(), file.size());
            let window = tokio::task::spawn_blocking(move || {
                // Nothing held, or a file of another size: no chunk is.
                Ok(store.held(read, index, size)?.or_else(|| scryer_transcode_link::chunks::ChunkMap::of(size)).and_then(|m| m.window(from, count)))
            });
            match window.await? {
                Ok(Some(window)) => with_body(&mut respond, &[], Bytes::from(window)).await,
                Ok(None) => status(&mut respond, 400, Some("TESTCORE_MALFORMED")),
                Err(e) => refuse(&mut respond, &e),
            }
        }
        Authorized::UploadChunk { file, index: chunk } => {
            let mut data = read_body(&mut body, MAX_UPLOAD_BLOCK).await?.to_vec();
            let (Some(hash), Some((read, index))) = (chunk_hash, s.read_of(file.upload().job(), file.upload().target())) else {
                return status(&mut respond, 400, Some("TESTCORE_MALFORMED"));
            };
            if *s.hold_chunks.borrow() {
                let _ = s.events.send(Event::ChunkHeld { job: file.upload().job().to_string(), target: file.upload().target(), index: chunk }).await;
                let _ = s.hold_chunks.subscribe().wait_for(|held| !held).await;
            }
            let mut fuse = s.chunk_fuse.lock().await;
            if matches!(&*fuse, Fuse::Lost(lost) if Arc::ptr_eq(lost, &who)) {
                return Ok(());
            }
            let admitted = match s.leases.admit_chunk(&file, chunk, data.len() as u64) {
                Ok(admitted) => admitted,
                Err(e) => return refuse(&mut respond, &e),
            };
            if let Some(kind) = *s.refuse_chunks.lock().unwrap() {
                return refuse(&mut respond, &scryer_transcode_link::LinkError::new(kind, "refused by the test"));
            }
            if s.corrupt_chunk.lock().unwrap().take_if(|c| *c == chunk).is_some() {
                data[0] ^= 1;
            }
            let (store, size, bytes) = (s.chunks(), file.size(), data.len() as u64);
            let full = *s.store_fault.lock().unwrap();
            // The chunk stays admitted until the store is done with it.
            let stored = tokio::task::spawn_blocking(move || match full {
                Some(kind) => Err(chunk_store::failed(kind.into())),
                None => store.store(&admitted, read, index, size, chunk, hash, &data),
            })
            .await?;
            s.chunks_seen.lock().unwrap().push(ChunkSeen { target: file.upload().target(), index: chunk, bytes, stored: stored.as_ref().ok().copied() });
            if let Fuse::After(left) = &mut *fuse {
                *left -= 1;
                if *left == 0 {
                    *fuse = Fuse::Lost(who.clone());
                    s.close_link();
                    return Ok(());
                }
            }
            drop(fuse);
            match stored {
                Ok(_) => status(&mut respond, 204, None),
                Err(e) => refuse(&mut respond, &e),
            }
        }
        Authorized::FinishChunks { upload } => {
            let f = match UploadFinish::decode(&read_body(&mut body, MAX_UPLOAD_FINISH).await?) {
                Ok(f) => f,
                Err(e) => return refuse(&mut respond, &e),
            };
            let Some((read, index)) = s.read_of(upload.job(), upload.target()) else { return status(&mut respond, 404, None) };
            if s.busy_chunked.lock().unwrap().is_some_and(|from| index >= from) {
                return status(&mut respond, 503, Some(ErrorKind::Busy.code()));
            }
            if s.refuse_chunked.lock().unwrap().is_some_and(|from| index >= from) || s.corrupt_digest.swap(false, Ordering::SeqCst) {
                return status(&mut respond, 409, Some("TESTCORE_FILE_DIGEST"));
            }
            let (shared, target, job) = (s.clone(), upload.target(), upload.job().to_string());
            let accepted = tokio::task::spawn_blocking(move || {
                let store = shared.chunks();
                shared.leases.accept_chunks(&upload, &f, || Ok(store.lock(read, index)))?;
                store.accepted(read, index).map_err(chunk_store::failed)
            });
            match accepted.await? {
                Ok(data) => {
                    let _ = s.events.send(Event::Uploaded { job, target, data }).await;
                    status(&mut respond, 204, None)
                }
                Err(e) => {
                    refuse(&mut respond, &e)?;
                    let _ = s.events.send(Event::FinishRefused { job, target, kind: e.kind() }).await;
                    Ok(())
                }
            }
        }
        Authorized::Park { .. } | Authorized::Metrics => unreachable!("taken above"),
        Authorized::Report { pass } => match PassReport::decode(&read_body(&mut body, MAX_REPORT).await?) {
            Ok(r) => {
                // The encodes of a title the worker made come after.
                let ends = matches!(r.end, PassEnd::PassDone | PassEnd::PassNotHeld) && r.title.is_none();
                // Decided before the event goes out: a test that turns
                // refusals off once it sees the event does not change this
                // answer, nor end the job behind its back.
                let refused = s.refuse_reports.load(Ordering::Relaxed);
                // An answered report is one whose word on its files is stored.
                let read = s.disc_reads.lock().unwrap().get(&(pass.job().to_string(), pass.run())).copied();
                if let Some(read) = read.filter(|_| !refused) {
                    let (store, said) = (s.chunks(), r.accepted.clone());
                    if let Err(e) = tokio::task::spawn_blocking(move || store.note(read, &said)).await? {
                        return refuse(&mut respond, &e);
                    }
                }
                let _ = s.events.send(Event::Report { job: pass.job().to_string(), run: pass.run(), report: Box::new(r) }).await;
                if refused {
                    return status(&mut respond, 503, Some("TESTCORE_REPORT_REFUSED"));
                }
                // A done pass ends the job here (this core runs one pass per
                // job); a job the worker did not take ends too.
                if ends {
                    s.end_job(&who.worker_id, pass.job());
                }
                status(&mut respond, 204, None)
            }
            Err(e) => refuse(&mut respond, &e),
        },
    }
}

/// The core's side of the upgrade.
async fn accept_link(
    tcp: tokio::net::TcpStream,
    path: &str,
) -> Result<tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>, tokio_tungstenite::tungstenite::Error> {
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
    let offered = http::header::SEC_WEBSOCKET_PROTOCOL;
    #[allow(clippy::result_large_err)]
    let judge = |asked: &Request, mut answer: Response| {
        if asked.uri().path() != path || asked.headers().get(&offered).is_none_or(|p| p != SUBPROTOCOL) {
            let mut no = ErrorResponse::new(None);
            *no.status_mut() = http::StatusCode::NOT_FOUND;
            return Err(no);
        }
        answer.headers_mut().insert(&offered, http::HeaderValue::from_static(SUBPROTOCOL));
        Ok(answer)
    };
    tokio_tungstenite::accept_hdr_async_with_config(tcp, judge, Some(carrier::config())).await
}

#[cfg(test)]
mod tests {
    use scryer_transcode_link::version::{Distribution, HelloFacts, Platform, ProtocolRange, Semver};

    use super::*;

    #[tokio::test]
    async fn a_connection_says_nothing_of_itself_after_it_closed() {
        let core = TestCore::start().await.unwrap();
        let who = Accepted {
            worker_id: "w".into(),
            name: "w".into(),
            enrolled_now: false,
            protocol: 1,
            worker_range: ProtocolRange { current: 1, min: 1 },
            facts: HelloFacts { worker_version: Semver::this_build(), platform: Platform::this_build(), distribution: Distribution::Unknown },
        };
        let said = || Event::Log { records: vec![], dropped: 0 };
        core.shared.opened(&who, "test", Closer::default());
        core.shared.tell(&who, said).await;
        core.shared.closed(&who);
        core.shared.tell(&who, said).await;
        let mut events = core.events.lock().await;
        assert!(matches!(events.try_recv(), Ok(Event::Connected(_))));
        assert!(matches!(events.try_recv(), Ok(Event::Log { .. })));
        assert!(matches!(events.try_recv(), Ok(Event::Closed)));
        assert!(events.try_recv().is_err(), "nothing after the end");
    }
}
