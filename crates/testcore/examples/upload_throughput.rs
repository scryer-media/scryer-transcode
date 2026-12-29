//! How fast a disc read's files go up the link: the worker's own upload code
//! over the real handshake, record layer and HTTP/2 on loopback TCP, against
//! a small core that puts the bytes on the disk as Scryer does.
//!
//! ```text
//! cargo run --release --config 'profile.release.debug-assertions=true' \
//!     -p scryer-transcode-testcore --example upload_throughput -- [options]
//! ```
//!
//! The debug assertions let this package's test features into an optimized
//! build. Options:
//!
//! - `--files 2x1024M` files of one size, `64K`, `4M` and so on (repeatable)
//! - `--runs 3` times each way is measured
//! - `--delay-us 400` one-way delay put on both directions, as a network has
//! - `--no-store` the core checks and drops the bytes: the link alone
//! - `--reader` a second worker reads a source from the core meanwhile
//! - `--way chunks|whole` one way only: files in chunks, or the older blocks
//! - `--core` / `--worker ADDRESS,FINGERPRINT` one end only, with the same
//!   other options, so the two ends can be built differently
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use bytes::Bytes;
use h2::server::SendResponse;
use scryer_transcode_command::ForkLevel;
use scryer_transcode_link::accept::{Authorized, BoxFuture, ChunkLease, Closer, Handler, HeldFile, JobGrant, Leases, ServeLimits, UploadLimits, serve};
use scryer_transcode_link::api::{CRC_HEADER, MAX_UPLOAD_BLOCK, REASON_HEADER, Route, Target, crc_header_value};
use scryer_transcode_link::body::{read_body, send_all};
use scryer_transcode_link::checkin::{Ffmpeg, FfmpegSource, OPTICAL_CONTRACT, Optical};
use scryer_transcode_link::chunks::{CHUNK_HASH_HEADER, ChunkMap, FileSize, Hash, chunk_hash, chunk_span, parse_hash_header};
use scryer_transcode_link::handshake::{Accepted, ClientHello, CorePin, ServerPolicy, WorkerRecord, client_handshake};
use scryer_transcode_link::messages::{MAX_UPLOAD_FINISH, PassSpec, UploadFinish};
use scryer_transcode_link::version::{Distribution, HelloFacts, Platform, Semver};
use scryer_transcode_link::{ErrorKind, Identity, LinkError, blake3_digest, crc64};
use scryer_transcode_testcore::fixture::temp;
use scryer_transcode_worker::client::{Link, Links, Tally};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const LIMIT: Duration = Duration::from_secs(600);
/// The handle of the source a second worker reads, its size, and one read.
const SOURCE: &str = "source";
const SOURCE_BYTES: u64 = 1 << 30;
const READ: u64 = 1 << 20;
/// File work the core does at once, as Scryer bounds it.
const IO_PERMITS: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Way {
    Chunks,
    Whole,
}

#[derive(Clone)]
struct Options {
    files: Vec<u64>,
    runs: u32,
    delay: Duration,
    store: bool,
    reader: bool,
    ways: Vec<Way>,
    core: bool,
    worker: Option<(SocketAddr, String)>,
}

fn size(s: &str) -> Result<u64> {
    let (n, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let shift = match unit {
        "" => 0,
        "K" => 10,
        "M" => 20,
        "G" => 30,
        _ => bail!("a size like 64K, 4M or 1G"),
    };
    Ok(n.parse::<u64>()? << shift)
}

impl Options {
    fn parse() -> Result<Self> {
        let mut o =
            Self { files: vec![], runs: 3, delay: Duration::ZERO, store: true, reader: false, ways: vec![Way::Whole, Way::Chunks], core: false, worker: None };
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            let mut value = || args.next().with_context(|| format!("{arg} needs a value"));
            match arg.as_str() {
                "--files" => {
                    let v = value()?;
                    let (n, s) = v.split_once('x').context("--files 2x1024M")?;
                    o.files.extend(std::iter::repeat_n(size(s)?, n.parse()?));
                }
                "--runs" => o.runs = value()?.parse()?,
                "--delay-us" => o.delay = Duration::from_micros(value()?.parse()?),
                "--no-store" => o.store = false,
                "--reader" => o.reader = true,
                "--way" => {
                    o.ways = match value()?.as_str() {
                        "chunks" => vec![Way::Chunks],
                        "whole" => vec![Way::Whole],
                        _ => bail!("--way chunks|whole"),
                    }
                }
                "--core" => o.core = true,
                "--worker" => {
                    let v = value()?;
                    let (address, fingerprint) = v.split_once(',').context("--worker ADDRESS,FINGERPRINT")?;
                    o.worker = Some((address.parse()?, fingerprint.into()));
                }
                _ => bail!("unknown option {arg}"),
            }
        }
        if o.files.is_empty() {
            o.files = vec![1 << 30; 2];
        }
        Ok(o)
    }

    fn jobs(&self) -> impl Iterator<Item = (Way, String)> + '_ {
        self.ways.iter().flat_map(|&way| (0..self.runs).map(move |run| (way, format!("{way:?}-{run}"))))
    }
}

fn main() -> Result<()> {
    let o = Options::parse()?;
    let runtime = || tokio::runtime::Builder::new_multi_thread().enable_all().build();
    if o.core {
        let core = runtime()?;
        let (address, fingerprint) = core.block_on(Core::start(&o))?;
        println!("{address},{fingerprint}");
        std::io::stdout().flush()?;
        // Until the other end is done with it and stops it.
        let _ = std::io::stdin().read(&mut [0])?;
        return Ok(());
    }
    if let Some((address, fingerprint)) = &o.worker {
        return runtime()?.block_on(send(&o, *address, fingerprint));
    }
    let core = runtime()?;
    let (address, fingerprint) = core.block_on(Core::start(&o))?;
    runtime()?.block_on(send(&o, address, &fingerprint))
}

// ------------------------------------------------------------- the worker

/// Counts what the record layer asks of the socket.
struct Watched<S> {
    io: S,
    counts: Arc<Counts>,
}

#[derive(Default)]
struct Counts {
    writes: AtomicU64,
    written: AtomicU64,
    full: AtomicU64,
}

impl<S: AsyncRead + Unpin> AsyncRead for Watched<S> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Watched<S> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let me = self.get_mut();
        let r = Pin::new(&mut me.io).poll_write(cx, buf);
        match &r {
            Poll::Ready(Ok(n)) => {
                me.counts.writes.fetch_add(1, Relaxed);
                me.counts.written.fetch_add(*n as u64, Relaxed);
            }
            Poll::Pending => drop(me.counts.full.fetch_add(1, Relaxed)),
            Poll::Ready(Err(_)) => {}
        }
        r
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}

/// A file that does not compress, and its chunks' hashes.
fn synthesize(path: &Path, length: u64, mut seed: u64) -> Result<ChunkMap> {
    let mut file = File::create(path)?;
    let mut map = ChunkMap::new(length).context("a file too large for chunks")?;
    for index in 0..map.chunks() {
        let (_, len) = chunk_span(length, index).context("a chunk of the file")?;
        let mut data = Vec::with_capacity(len as usize + 8);
        while (data.len() as u64) < len {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            data.extend_from_slice(&seed.wrapping_mul(0x2545_f491_4f6c_dd1d).to_le_bytes());
        }
        data.truncate(len as usize);
        map.set(index, chunk_hash(length, index, &data));
        file.write_all(&data)?;
    }
    Ok(map)
}

async fn send(o: &Options, core: SocketAddr, fingerprint: &str) -> Result<()> {
    let dir = temp("throughput-worker");
    let r = send_from(o, &dir, core, fingerprint).await;
    std::fs::remove_dir_all(&dir)?;
    r
}

/// A worker's link to the core.
async fn dial(address: SocketAddr, fingerprint: &str, name: &str, counts: Arc<Counts>) -> Result<(Link, JoinHandle<()>)> {
    let tcp = tokio::net::TcpStream::connect(address).await?;
    tcp.set_nodelay(true)?;
    let facts = HelloFacts { worker_version: Semver::this_build(), platform: Platform::this_build(), distribution: Distribution::Standalone };
    let hello = ClientHello { token: Some("bench"), name, facts: &facts };
    let link = client_handshake(Watched { io: tcp, counts }, &Identity::generate(), &CorePin::Fingerprint(fingerprint.into()), hello, LIMIT).await?;
    let (h2, connection) = scryer_transcode_link::accept::h2_client_builder().handshake::<_, Bytes>(link.stream).await?;
    let connection = tokio::spawn(async move { drop(connection.await) });
    Ok((Link::with_request_timeout(h2, LIMIT), connection))
}

/// Read a source as a pass does, [`READ`] bytes at a time and three at once,
/// until `enough` says so with the reads done. Prints how it went.
async fn read_source(link: &Link, when: &str, enough: impl Fn(u32) -> bool) -> Result<()> {
    let (began, mut done, mut slowest, mut offset) = (Instant::now(), 0, Duration::ZERO, 0);
    let mut reads = tokio::task::JoinSet::new();
    loop {
        while reads.len() < 3 && !enough(done) {
            let (link, at) = (link.clone(), offset);
            reads.spawn(async move {
                let asked = Instant::now();
                link.read(SOURCE, at, READ).await.map(|_| asked.elapsed())
            });
            offset = (offset + READ) % SOURCE_BYTES;
        }
        let Some(took) = reads.join_next().await else { break };
        slowest = slowest.max(took??);
        done += 1;
    }
    let rate = f64::from(done) * READ as f64 / 1e6 / began.elapsed().as_secs_f64();
    println!("source {when}: {rate:.1} MB/s, slowest of {done} reads {:.0} ms", slowest.as_secs_f64() * 1e3);
    Ok(())
}

async fn send_from(o: &Options, dir: &Path, core: SocketAddr, fingerprint: &str) -> Result<()> {
    let mut files = Vec::new();
    for (i, &length) in o.files.iter().enumerate() {
        let path = dir.join(i.to_string());
        let map = synthesize(&path, length, 0x9e37_79b9_7f4a_7c15 ^ i as u64)?;
        files.push((path, Arc::new(map)));
    }
    let address = if o.delay.is_zero() { core } else { delayed(core, o.delay)? };
    let counts = Arc::new(Counts::default());
    let (link, connection) = dial(address, fingerprint, "sender", counts.clone()).await?;
    let links = Arc::new(Links::default());
    links.set(Some(link));
    let uploading = Arc::new(AtomicBool::new(true));
    let mut reader = None;
    if o.reader {
        let (link, connection) = dial(core, fingerprint, "reader", Arc::default()).await?;
        read_source(&link, "alone", |done| done >= 48).await?;
        let uploading = uploading.clone();
        reader = Some(tokio::spawn(async move {
            let read = read_source(&link, "beside the uploads", |_| !uploading.load(Relaxed)).await;
            connection.abort();
            read
        }));
    }

    let bytes: u64 = o.files.iter().sum();
    let stop = CancellationToken::new();
    println!("{} files, {} MiB, one-way delay {:?}, store {}", files.len(), bytes >> 20, o.delay, o.store);
    let mut rates: HashMap<&str, Vec<f64>> = HashMap::new();
    for (way, job) in o.jobs() {
        let before = (counts.writes.load(Relaxed), counts.written.load(Relaxed), counts.full.load(Relaxed));
        let began = Instant::now();
        for (index, (path, map)) in files.iter().enumerate() {
            let target = Target::Disc { run: 0, index: index as u32 };
            let file = File::open(path)?;
            match way {
                Way::Chunks => {
                    let mut tally = Tally::default();
                    links.upload_chunks(&job, target, Some(Arc::new(file)), map.clone(), 0, &mut tally, &stop, LIMIT).await?;
                    ensure!(tally.sent == u64::from(map.chunks()), "{} chunks sent of {}", tally.sent, map.chunks());
                }
                Way::Whole => {
                    let size = file.metadata()?.len();
                    links.upload_open(&job, target, file, size, &stop, LIMIT).await?;
                }
            }
        }
        let took = began.elapsed().as_secs_f64();
        let rate = bytes as f64 / 1e6 / took;
        let (writes, written) = (counts.writes.load(Relaxed) - before.0, counts.written.load(Relaxed) - before.1);
        println!(
            "{job:10} {rate:8.1} MB/s  {took:7.2} s  {writes} socket writes of {} bytes, {} waited",
            written / writes.max(1),
            counts.full.load(Relaxed) - before.2
        );
        rates.entry(if way == Way::Chunks { "chunks" } else { "whole" }).or_default().push(rate);
    }
    uploading.store(false, Relaxed);
    if let Some(reader) = reader {
        reader.await??;
    }
    for (way, mut r) in rates {
        r.sort_by(f64::total_cmp);
        println!("{way}: median {:.1} MB/s, {:.1} to {:.1}", r[r.len() / 2], r[0], r[r.len() - 1]);
    }
    connection.abort();
    Ok(())
}

/// The address of a relay to `core` that hands every byte on `delay` after it
/// took it. Threads, since the runtime's timer counts whole milliseconds.
fn delayed(core: SocketAddr, delay: Duration) -> Result<SocketAddr> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    std::thread::spawn(move || -> Result<()> {
        let (near, _) = listener.accept()?;
        let far = TcpStream::connect(core)?;
        for (mut from, mut to) in [(near.try_clone()?, far.try_clone()?), (far, near)] {
            to.set_nodelay(true)?;
            // More than any window under way: only the delay holds bytes.
            let (tx, rx) = std::sync::mpsc::sync_channel::<(Instant, Vec<u8>)>(4096);
            std::thread::spawn(move || {
                for (due, data) in rx {
                    std::thread::sleep(due.saturating_duration_since(Instant::now()));
                    if to.write_all(&data).is_err() {
                        return;
                    }
                }
            });
            std::thread::spawn(move || {
                let mut buf = vec![0; 256 << 10];
                while let Ok(n @ 1..) = from.read(&mut buf) {
                    if tx.send((Instant::now() + delay, buf[..n].to_vec())).is_err() {
                        return;
                    }
                }
            });
        }
        Ok(())
    });
    Ok(address)
}

// --------------------------------------------------------------- the core

/// Takes any worker: the benchmark's own.
struct Anyone;

impl ServerPolicy for Anyone {
    fn lookup(&self, _: &str) -> WorkerRecord {
        WorkerRecord::Unknown
    }
    fn enrol(&self, _: &str, _: &[u8], _: &str) -> Result<(), ErrorKind> {
        Ok(())
    }
}

/// Where a chunk's time went, summed over chunks.
#[derive(Default)]
struct Spent {
    chunks: AtomicU64,
    receive: AtomicU64,
    wait: AtomicU64,
    store: AtomicU64,
}

fn add(to: &AtomicU64, since: Instant) {
    to.fetch_add(since.elapsed().as_nanos() as u64, Relaxed);
}

type Held = Arc<tokio::sync::Mutex<Option<ChunkMap>>>;

struct Core {
    dir: PathBuf,
    options: Options,
    leases: Leases,
    /// What is held of each file, locked while one is written as Scryer does.
    held: Mutex<HashMap<(String, Target), Held>>,
    io: Arc<Semaphore>,
    spent: Spent,
}

impl Drop for Core {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn io(e: std::io::Error) -> LinkError {
    LinkError::new(ErrorKind::StoreFailed, e.to_string())
}

struct Finished(Option<ChunkMap>);

impl HeldFile for Finished {
    fn map(&self) -> Result<Option<ChunkMap>, LinkError> {
        Ok(self.0.clone())
    }
    fn accept(self, _whole: &ChunkMap) -> Result<(), LinkError> {
        Ok(())
    }
}

impl Core {
    async fn start(o: &Options) -> Result<(SocketAddr, String)> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let (address, me) = (listener.local_addr()?, Arc::new(Identity::generate()));
        let core = Self {
            dir: temp("throughput-core"),
            options: o.clone(),
            leases: Leases::new(UploadLimits::default()),
            held: Mutex::default(),
            io: Arc::new(Semaphore::new(IO_PERMITS)),
            spent: Spent::default(),
        };
        let fingerprint = me.fingerprint();
        tokio::spawn(serve(listener, me, Arc::new(Anyone), ServeLimits::default(), Arc::new(core)));
        Ok((address, fingerprint))
    }

    fn path(&self, job: &str, target: Target) -> Result<PathBuf, LinkError> {
        let Target::Disc { index, .. } = target else { return Err(LinkError::new(ErrorKind::Protocol, "not a disc file")) };
        Ok(self.dir.join(format!("{job}-{index}")))
    }

    fn held(&self, file: (String, Target)) -> Held {
        self.held.lock().unwrap().entry(file).or_default().clone()
    }

    /// Check, write, sync, read back and check again.
    fn put(&self, path: &Path, size: FileSize, index: u32, hash: Hash, data: &[u8]) -> Result<(), LinkError> {
        let changed = || LinkError::new(ErrorKind::ChunkMismatch, "not what its hash says");
        if size.hash(index, data) != Some(hash) {
            return Err(changed());
        }
        if !self.options.store {
            return Ok(());
        }
        let (offset, _) = size.span(index).ok_or_else(changed)?;
        let mut file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path).map_err(io)?;
        file.seek(SeekFrom::Start(offset)).and_then(|_| file.write_all(data)).and_then(|()| file.sync_all()).map_err(io)?;
        let mut back = vec![0; data.len()];
        file.seek(SeekFrom::Start(offset)).and_then(|_| file.read_exact(&mut back)).map_err(io)?;
        if size.hash(index, &back) == Some(hash) { Ok(()) } else { Err(changed()) }
    }

    async fn chunk(self: Arc<Self>, file: ChunkLease, index: u32, hash: Hash, data: Bytes) -> Result<(), LinkError> {
        let admitted = self.leases.admit_chunk(&file, index, data.len() as u64)?;
        let key = (file.upload().job().to_string(), file.upload().target());
        let (path, size) = (self.path(&key.0, key.1)?, file.size());
        let began = Instant::now();
        let mut map = self.held(key).lock_owned().await;
        add(&self.spent.wait, began);
        blocking(&self.clone().io, move || {
            let began = Instant::now();
            admitted.stands()?;
            self.put(&path, size, index, hash, &data)?;
            if map.is_none() {
                *map = ChunkMap::of(size);
            }
            if let Some(map) = &mut *map {
                map.set(index, Some(hash));
            }
            add(&self.spent.store, began);
            self.spent.chunks.fetch_add(1, Relaxed);
            Ok(())
        })
        .await
    }

    async fn answer(self: &Arc<Self>, who: &Accepted, req: http::Request<h2::RecvStream>) -> Result<(Bytes, Option<u64>), LinkError> {
        let path = req.uri().path_and_query().map(|p| p.as_str()).unwrap_or("");
        let authorized = self.leases.authorize(&who.worker_id, Route::parse(req.method().as_str(), path)?)?;
        let hash = req.headers().get(CHUNK_HASH_HEADER).and_then(|v| parse_hash_header(v.as_bytes()));
        let mut body = req.into_body();
        let me = self.clone();
        match authorized {
            Authorized::Read { offset, length, .. } => {
                let read = move || {
                    let data = vec![offset as u8; length as usize];
                    let crc = crc64(&data);
                    Ok((data.into(), Some(crc)))
                };
                return blocking(&self.io, read).await;
            }
            Authorized::HeldChunks { file, from, count } => {
                let held = me.held((file.upload().job().to_string(), file.upload().target())).lock().await.clone();
                let window = held.or_else(|| ChunkMap::of(file.size())).and_then(|m| m.window(from, count));
                return window.map(|w| (w.into(), None)).ok_or(LinkError::new(ErrorKind::Protocol, "no such chunks"));
            }
            Authorized::UploadChunk { file, index } => {
                let began = Instant::now();
                let data = read_body(&mut body, MAX_UPLOAD_BLOCK).await?;
                add(&self.spent.receive, began);
                me.chunk(file, index, hash.ok_or(LinkError::new(ErrorKind::Protocol, "no hash"))?, data).await?;
            }
            Authorized::FinishChunks { upload } => {
                let finish = UploadFinish::decode(&read_body(&mut body, MAX_UPLOAD_FINISH).await?)?;
                let held = me.held((upload.job().to_string(), upload.target())).lock().await.clone();
                self.leases.accept_chunks(&upload, &finish, || Ok(Finished(held)))?;
            }
            Authorized::UploadBlock { upload, offset } => {
                let data = read_body(&mut body, MAX_UPLOAD_BLOCK).await?;
                let block = self.leases.admit(&upload, offset, data.len() as u64)?;
                let path = self.path(upload.job(), upload.target())?;
                blocking(&self.io, move || {
                    if me.options.store {
                        let mut file = OpenOptions::new().write(true).create(true).truncate(false).open(path).map_err(io)?;
                        file.seek(SeekFrom::Start(offset)).and_then(|_| file.write_all(&data)).map_err(io)?;
                    }
                    block.written();
                    Ok(())
                })
                .await?;
            }
            Authorized::UploadFinish { upload } => {
                let finish = UploadFinish::decode(&read_body(&mut body, MAX_UPLOAD_FINISH).await?)?;
                let sealed = self.leases.seal(&upload, &finish)?;
                let path = self.path(upload.job(), upload.target())?;
                blocking(&self.io, move || {
                    if me.options.store {
                        let file = OpenOptions::new().read(true).write(true).open(&path).map_err(io)?;
                        file.sync_all().map_err(io)?;
                        if Some(blake3_digest(&std::fs::read(&path).map_err(io)?)) != finish.blake3 {
                            return Err(LinkError::new(ErrorKind::UploadMismatch, "not what the finish says"));
                        }
                    }
                    me.leases.commit(sealed, || Ok(()))
                })
                .await?;
            }
            other => return Err(LinkError::new(ErrorKind::Protocol, format!("{other:?} is not part of this"))),
        }
        Ok((Bytes::new(), None))
    }
}

async fn blocking<T: Send + 'static>(permits: &Arc<Semaphore>, f: impl FnOnce() -> Result<T, LinkError> + Send + 'static) -> Result<T, LinkError> {
    let permit = permits.clone().acquire_owned().await.map_err(|_| LinkError::new(ErrorKind::Busy, "stopping"))?;
    let work = move || {
        let _permit = permit;
        f()
    };
    tokio::task::spawn_blocking(work).await.map_err(|_| LinkError::new(ErrorKind::Io, "a task failed"))?
}

fn reply(respond: &mut SendResponse<Bytes>, status: u16, header: Option<(&str, &str)>, end: bool) -> Result<h2::SendStream<Bytes>> {
    let mut b = http::Response::builder().status(status);
    if let Some((name, value)) = header {
        b = b.header(name, value);
    }
    respond.send_response(b.body(())?, end).map_err(|e| anyhow!(e))
}

impl Handler for Core {
    fn opened(&self, who: &Accepted, _: &str, _: Closer) {
        let listed: Vec<_> =
            self.options.files.iter().enumerate().map(|(i, n)| serde_json::json!({"path": format!("BDMV/STREAM/{i:05}.m2ts"), "length": n})).collect();
        let spec = serde_json::json!({"kind": "disc_read", "disc_read": {"readers": ["free_mkv"], "files": listed}});
        let spec: PassSpec = serde_json::from_value(spec).expect("a disc read");
        let optical = Optical {
            resume_reads: true,
            contract: OPTICAL_CONTRACT,
            readers: vec![],
            drives: vec![],
            menu_clips: false,
            menu_pages: false,
            early_previews: false,
            hold_reads: false,
            clip_ranges: false,
            title_builds: None,
        };
        let ffmpeg = Ffmpeg { found: true, fork: Some(ForkLevel::DISC_AND_MENU_WORK), ..Ffmpeg::missing(FfmpegSource::Bundled) };
        self.leases.grant(&who.worker_id, JobGrant { job: SOURCE.into(), handle: SOURCE.into(), size: SOURCE_BYTES, output_budget: 0 });
        for (way, job) in self.options.jobs() {
            self.leases.grant(&who.worker_id, JobGrant { job: job.clone(), handle: String::new(), size: 0, output_budget: self.options.files.iter().sum() });
            let granted = match way {
                Way::Chunks => self.leases.allow_resumed_read(&who.worker_id, &job, 0, &spec, &optical, &ffmpeg),
                Way::Whole => self.leases.allow_disc_read(&who.worker_id, &job, 0, &spec, &optical, &ffmpeg),
            };
            assert!(granted, "the files make a valid disc read");
        }
    }

    fn request(self: Arc<Self>, who: Arc<Accepted>, req: http::Request<h2::RecvStream>, mut respond: SendResponse<Bytes>) -> BoxFuture {
        Box::pin(async move {
            let sent = match self.answer(&who, req).await {
                Ok((body, _)) if body.is_empty() => reply(&mut respond, 204, None, true).map(drop),
                Ok((body, crc)) => match reply(&mut respond, 200, crc.map(crc_header_value).as_deref().map(|v| (CRC_HEADER, v)), false) {
                    Ok(mut tx) => send_all(&mut tx, body, true).await.map_err(|e| anyhow!(e)),
                    Err(e) => Err(e),
                },
                Err(e) => {
                    eprintln!("refused: {e}");
                    reply(&mut respond, if e.kind() == ErrorKind::Busy { 503 } else { 409 }, Some((REASON_HEADER, e.code())), true).map(drop)
                }
            };
            if let Err(e) = sent {
                eprintln!("not answered: {e}");
            }
        })
    }

    fn closed(&self, _: &Accepted) {
        if self.spent.chunks.load(Relaxed) == 0 {
            return;
        }
        let (s, n) = (&self.spent, self.spent.chunks.load(Relaxed));
        let each = |t: &AtomicU64| t.load(Relaxed) as f64 / n as f64 / 1e6;
        eprintln!(
            "the core, per chunk of {}: body in {:.2} ms, the file's lock {:.2} ms, store {:.2} ms",
            s.chunks.load(Relaxed),
            each(&s.receive),
            each(&s.wait),
            each(&s.store)
        );
    }
}
