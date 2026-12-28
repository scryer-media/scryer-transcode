//! ffmpeg's only way to the source: plain HTTP on 127.0.0.1, one route per
//! pass (`/s/<route id>`), open-ended `Range: bytes=N-` (ffmpeg seeks by
//! reconnecting). The route id is not a secret: a connection is served
//! only when the operating system says its socket belongs to the ffmpeg
//! started for that pass (see [`crate::peer`]). Every unproven case is
//! refused.
//!
//! The owner is checked before anything is read from the connection and
//! before it takes one of the [`MAX_CONNECTIONS`] slots ffmpeg's reads use:
//! a connection from any other process is closed at once. The checks
//! themselves are bounded ([`MAX_PENDING`] connections waiting,
//! [`MAX_CHECKS`] lookups at once), and the request head has one deadline
//! for the whole of it ([`HEAD_DEADLINE`]).

use crate::LockExt;
use std::collections::HashMap;
use std::net::SocketAddrV4;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use scryer_transcode_link::api::UNIT;
use scryer_transcode_link::crypto::{hex, random};
use scryer_transcode_link::log::Level;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, watch};
use tokio_util::sync::CancellationToken;

use crate::cache::JobCache;
use crate::logging::Logger;
use crate::panicguard::Outcome;
use crate::peer;

/// Largest request head.
pub const MAX_HEAD: usize = 16 * 1024;
/// The whole request head must arrive within this, counted from the owner
/// check. ffmpeg writes its head at once.
pub const HEAD_DEADLINE: Duration = Duration::from_secs(5);
/// How long a connection waits for a pass's ffmpeg pid to be known, when a
/// pass is starting its ffmpeg as it connects.
pub const PID_WAIT: Duration = Duration::from_secs(5);
/// Most connections served at once (ffmpeg opens one or two per pass).
pub const MAX_CONNECTIONS: usize = 64;
/// Most accepted connections waiting for their owner check, and most owner
/// lookups running at once (each one is a blocking system query).
pub const MAX_PENDING: usize = 256;
pub const MAX_CHECKS: usize = 4;
/// Most connections waiting at once for a starting pass's ffmpeg pid to be
/// known. Past it a connection that no known ffmpeg owns is closed at once,
/// so waiting connections cannot use up the [`MAX_PENDING`] slots.
pub const MAX_PID_WAITERS: usize = 64;
const _: () = assert!(MAX_PID_WAITERS + MAX_CHECKS < MAX_PENDING);
/// How long a connection waits for a lookup slot.
pub const CHECK_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq, Eq)]
pub enum ByteRange {
    Whole,
    /// `[start, end)`.
    Part(u64, u64),
    Unsatisfiable,
}

/// The `Range` header value (if any) against a source of `size` bytes. A
/// value that is not a single `bytes=a-[b]` range is served whole.
pub fn byte_range(header: Option<&str>, size: u64) -> ByteRange {
    let mut range: Option<(u64, Option<u64>)> = None;
    if let Some(v) = header {
        let v = v.trim().strip_prefix("bytes=").unwrap_or("");
        if let Some((a, b)) = v.split_once('-') {
            range = a.trim().parse().ok().map(|a| (a, b.trim().parse().ok()));
        }
    }
    match range {
        None => ByteRange::Whole,
        Some((a, _)) if a >= size => ByteRange::Unsatisfiable,
        // `bytes=a-b` is inclusive; `b < a` is unsatisfiable, and `b + 1`
        // saturates instead of overflowing.
        Some((a, Some(b))) if b < a => ByteRange::Unsatisfiable,
        Some((a, b)) => ByteRange::Part(a, b.map(|b| b.saturating_add(1).min(size)).unwrap_or(size)),
    }
}

/// The request line's method and route id, and the `Range` value.
pub fn parse_head(head: &[u8]) -> Option<(&str, &str, Option<&str>)> {
    let text = std::str::from_utf8(head).ok()?;
    let mut lines = text.split("\r\n");
    let mut req = lines.next()?.split(' ');
    let (method, path, version) = (req.next()?, req.next()?, req.next()?);
    if !version.starts_with("HTTP/1.") || req.next().is_some() {
        return None;
    }
    let id = path.strip_prefix("/s/")?;
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let range = lines.filter_map(|l| l.split_once(':')).find(|(k, _)| k.trim().eq_ignore_ascii_case("range")).map(|(_, v)| v);
    Some((method, id, range))
}

struct Route {
    cache: Arc<JobCache>,
    pid: watch::Receiver<Option<u32>>,
    source_failed: Arc<AtomicBool>,
}

pub struct Loopback {
    port: u16,
    routes: Mutex<HashMap<String, Route>>,
    /// The peer check passed its self-test.
    guard_ok: bool,
    log: Logger,
    open: Arc<Semaphore>,
    pending: Arc<Semaphore>,
    checks: Semaphore,
    pid_waiters: Semaphore,
    /// Bumped whenever a pass's ffmpeg pid becomes known.
    pids: watch::Sender<u64>,
    /// Connections closed because no pass's ffmpeg owned them.
    refused: std::sync::atomic::AtomicU64,
}

/// Each route's ffmpeg by one reading of its pid, and whether any route's
/// was not known at that reading. A pid may be published at any moment, so a
/// route is read once: read twice, one published in between would be neither
/// known nor starting, and its ffmpeg's connection refused.
fn pids_now(routes: impl Iterator<Item = (String, Option<u32>)>) -> (Vec<(String, u32)>, bool) {
    let (mut known, mut starting) = (Vec::new(), false);
    for (id, pid) in routes {
        match pid {
            Some(pid) => known.push((id, pid)),
            None => starting = true,
        }
    }
    (known, starting)
}

/// A pass's route; dropping it removes the route.
pub struct RouteHandle {
    lb: Arc<Loopback>,
    id: String,
    pid: watch::Sender<Option<u32>>,
    source_failed: Arc<AtomicBool>,
}

impl RouteHandle {
    /// The URL given to ffmpeg. It carries no secret.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/s/{}", self.lb.port, self.id)
    }

    /// Whether an answer to the pass's ffmpeg stopped short of what it
    /// promised because the source could not be read: ffmpeg then saw the
    /// source end early, and its output must not be taken as complete.
    pub fn source_failed(&self) -> bool {
        self.source_failed.load(Ordering::Acquire)
    }

    /// The route's next ffmpeg is about to start: the one before it is
    /// served no more, and a connection made before [`Self::set_pid`] names
    /// the new one waits for it instead of being refused.
    pub fn starting(&self) {
        let _ = self.pid.send(None);
        self.lb.pids.send_modify(|g| *g += 1);
    }

    /// The pass's ffmpeg started: only it is served.
    pub fn set_pid(&self, pid: u32) {
        let _ = self.pid.send(Some(pid));
        self.lb.pids.send_modify(|g| *g += 1);
    }
}

impl Drop for RouteHandle {
    fn drop(&mut self) {
        self.lb.routes.locked().remove(&self.id);
    }
}

impl Loopback {
    pub async fn start(shutdown: CancellationToken, log: Logger) -> anyhow::Result<Arc<Self>> {
        let guard_ok = tokio::task::spawn_blocking(peer::self_test).await.unwrap_or(false);
        if !guard_ok {
            log.error("loopback", format!("the loopback peer check failed its self-test on {}; no source will be served", std::env::consts::OS));
        }
        let l = TcpListener::bind(("127.0.0.1", 0)).await?;
        let me = Arc::new(Self {
            port: l.local_addr()?.port(),
            routes: Mutex::new(HashMap::new()),
            guard_ok,
            log,
            open: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            pending: Arc::new(Semaphore::new(MAX_PENDING)),
            checks: Semaphore::new(MAX_CHECKS),
            pid_waiters: Semaphore::new(MAX_PID_WAITERS),
            pids: watch::channel(0).0,
            refused: Default::default(),
        });
        let m = me.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    r = l.accept() => {
                        let Ok((s, peer)) = r else { return };
                        let std::net::SocketAddr::V4(peer) = peer else { continue };
                        // Over the bound, the connection is dropped unread.
                        let Ok(pending) = m.pending.clone().try_acquire_owned() else { continue };
                        let m = m.clone();
                        tokio::spawn(async move {
                            let owner = m.owner(peer).await;
                            drop(pending);
                            // Not a pass's ffmpeg: closed at once, nothing read.
                            let Some((id, cache, failed)) = owner else { return };
                            let Ok(open) = m.open.clone().try_acquire_owned() else { return };
                            // A panic while serving is a source answer cut short too.
                            let (mm, c) = (m.clone(), cache.clone());
                            let short = match crate::panicguard::run(async move { mm.serve(s, &id, &c).await }).await {
                                Outcome::Done(Ok(())) => None,
                                Outcome::Done(Err(e)) => Some(format!("{e:#}")),
                                Outcome::Panicked(p) => Some(p.describe()),
                                Outcome::Cancelled => Some("stopped".to_string()),
                            };
                            if let Some(why) = short {
                                failed.store(true, Ordering::Release);
                                crate::metrics::m::source_short_answers().inc();
                                m.log.job(Level::Warn, "loopback", cache.job(), None, format!("a source answer to ffmpeg stopped short: {why}"));
                            }
                            drop(open);
                        });
                    }
                    _ = shutdown.cancelled() => return,
                }
            }
        });
        Ok(me)
    }

    pub fn guard_ok(&self) -> bool {
        self.guard_ok
    }

    pub fn register(self: &Arc<Self>, cache: Arc<JobCache>) -> RouteHandle {
        let id = hex(&random::<16>());
        let (tx, rx) = watch::channel(None);
        let source_failed = Arc::new(AtomicBool::new(false));
        self.routes.locked().insert(id.clone(), Route { cache, pid: rx, source_failed: source_failed.clone() });
        RouteHandle { lb: self.clone(), id, pid: tx, source_failed }
    }

    async fn refuse(s: &mut TcpStream, status: &str) -> std::io::Result<()> {
        s.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await
    }

    /// The route whose ffmpeg owns the connection from `peer`, or None. The
    /// known pids are checked first, all in one lookup, without waiting. Only
    /// while a pass is starting its ffmpeg does the connection wait for a
    /// pid, never longer than [`PID_WAIT`] and only while fewer than
    /// [`MAX_PID_WAITERS`] connections wait.
    async fn owner(&self, peer: SocketAddrV4) -> Option<(String, Arc<JobCache>, Arc<AtomicBool>)> {
        if !self.guard_ok {
            return None;
        }
        let deadline = tokio::time::Instant::now() + PID_WAIT;
        let mut pids = self.pids.subscribe();
        let mut waiter = None;
        loop {
            pids.mark_unchanged();
            let (known, starting) = pids_now(self.routes.locked().iter().map(|(id, r)| (id.clone(), *r.pid.borrow())));
            if !known.is_empty() {
                let _slot = tokio::time::timeout_at(deadline.max(tokio::time::Instant::now() + CHECK_WAIT), self.checks.acquire()).await.ok()?.ok()?;
                let port = self.port;
                let found = tokio::task::spawn_blocking(move || {
                    let list: Vec<u32> = known.iter().map(|(_, pid)| *pid).collect();
                    peer::find_owner(port, peer, &list).map(|i| known[i].0.clone())
                })
                .await
                .ok()
                .flatten();
                if let Some(id) = found {
                    return self.routes.locked().get(&id).map(|r| (id, r.cache.clone(), r.source_failed.clone()));
                }
            }
            if starting && waiter.is_none() {
                waiter = self.pid_waiters.try_acquire().ok();
            }
            if !starting || waiter.is_none() || tokio::time::timeout_at(deadline, pids.changed()).await.is_err() {
                // Logged at 1, 2, 4, 8, ... refusals: a flood cannot flood the log.
                let n = self.refused.fetch_add(1, Ordering::Relaxed) + 1;
                crate::metrics::m::loopback_refused().inc();
                if n.is_power_of_two() {
                    self.log.warn("loopback", format!("closed a connection from {peer}: not a pass's ffmpeg ({n} so far)"));
                }
                return None;
            }
        }
    }

    /// Serves the route `id` to its own ffmpeg's connection. An error means
    /// the source could not be read for an answer under way; a connection
    /// that fails or closes on ffmpeg's side is not one.
    async fn serve(&self, mut s: TcpStream, id: &str, cache: &Arc<JobCache>) -> anyhow::Result<()> {
        let Ok(head) = tokio::time::timeout(HEAD_DEADLINE, read_head(&mut s)).await else { return Ok(()) };
        let Ok(Some(head)) = head else { return Ok(()) };
        let Some((method, asked, range)) = parse_head(&head) else {
            let _ = Self::refuse(&mut s, "400 Bad Request").await;
            return Ok(());
        };
        if asked != id || !(method == "GET" || method == "HEAD") {
            let _ = Self::refuse(&mut s, "404 Not Found").await;
            return Ok(());
        }
        let size = cache.size();
        let (start, end, status) = match byte_range(range, size) {
            ByteRange::Whole => (0, size, "200 OK"),
            ByteRange::Unsatisfiable => {
                let h = format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{size}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = s.write_all(h.as_bytes()).await;
                return Ok(());
            }
            ByteRange::Part(a, b) => (a, b, "206 Partial Content"),
        };
        let mut h = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n",
            end - start
        );
        if status.starts_with("206") {
            h.push_str(&format!("Content-Range: bytes {start}-{}/{size}\r\n", end - 1));
        }
        h.push_str("\r\n");
        if s.write_all(h.as_bytes()).await.is_err() {
            return Ok(());
        }
        if method == "HEAD" {
            return Ok(());
        }
        cache.served_requests.fetch_add(1, Ordering::Relaxed);
        let mut pos = start;
        while pos < end {
            let u = pos / UNIT;
            // ffmpeg closes a connection once its seek has opened the next
            // one. Stop waiting for (and fetching) units for a connection
            // nobody reads any more; a write to it can still succeed.
            let data = tokio::select! {
                biased;
                _ = peer_closed(&s) => return Ok(()),
                r = cache.get(u) => r?,
            };
            let lo = (pos - u * UNIT) as usize;
            let hi = ((end - u * UNIT) as usize).min(data.len());
            if s.write_all(&data[lo..hi]).await.is_err() {
                return Ok(());
            }
            cache.served_bytes.fetch_add((hi - lo) as u64, Ordering::Relaxed);
            pos = u * UNIT + hi as u64;
        }
        let _ = s.shutdown().await;
        Ok(())
    }
}

/// The request head, up to its blank line; None when the peer closes first
/// or sends more than [`MAX_HEAD`].
async fn read_head(s: &mut TcpStream) -> std::io::Result<Option<Vec<u8>>> {
    let mut head = Vec::with_capacity(1024);
    let mut buf = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = s.read(&mut buf).await?;
        if n == 0 || head.len() + n > MAX_HEAD {
            return Ok(None);
        }
        head.extend_from_slice(&buf[..n]);
    }
    Ok(Some(head))
}

/// Resolves when the peer has closed (or reset) the connection. ffmpeg sends
/// nothing after its request, so any read returning end of stream is a close.
async fn peer_closed(s: &TcpStream) {
    let mut b = [0u8; 256];
    loop {
        if s.readable().await.is_err() {
            return;
        }
        match s.try_read(&mut b) {
            Ok(0) => return,
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::{BoxFuture, CacheBounds, SourceRead};
    use crate::testutil::{Reaped, temp};
    use bytes::Bytes;

    #[test]
    fn ranges_parse_without_overflow() {
        assert_eq!(byte_range(None, 10), ByteRange::Whole);
        assert_eq!(byte_range(Some("bytes=2-"), 10), ByteRange::Part(2, 10));
        assert_eq!(byte_range(Some("bytes=2-4"), 10), ByteRange::Part(2, 5));
        assert_eq!(byte_range(Some(&format!("bytes=0-{}", u64::MAX)), 10), ByteRange::Part(0, 10));
        assert_eq!(byte_range(Some("bytes=10-"), 10), ByteRange::Unsatisfiable);
        assert_eq!(byte_range(Some("bytes=5-4"), 10), ByteRange::Unsatisfiable);
        assert_eq!(byte_range(Some("items=1-"), 10), ByteRange::Whole);
    }

    #[test]
    fn heads_parse_strictly() {
        assert_eq!(parse_head(b"GET /s/ab12 HTTP/1.1\r\nRange: bytes=1-\r\n\r\n"), Some(("GET", "ab12", Some(" bytes=1-"))));
        for bad in
            [&b"GET /s/../x HTTP/1.1\r\n\r\n"[..], b"GET /s/ab HTTP/2\r\n\r\n", b"GET /x/ab HTTP/1.1\r\n\r\n", b"GET /s/ HTTP/1.1\r\n\r\n", b"\xff\r\n\r\n"]
        {
            assert_eq!(parse_head(bad), None);
        }
    }

    /// A pid published while the routes are being read is either known or
    /// still starting, never neither.
    #[test]
    fn a_pid_published_between_two_routes_still_counts_as_starting() {
        let (first, second) = (watch::channel(None), watch::channel(Some(7)));
        let read = [("a", &first.1), ("b", &second.1)].into_iter().map(|(id, pid)| {
            if id == "b" {
                first.0.send_replace(Some(5));
            }
            (id.to_string(), *pid.borrow())
        });
        assert_eq!(pids_now(read), (vec![("b".to_string(), 7)], true));
        let after = [("a", &first.1), ("b", &second.1)].into_iter().map(|(id, pid)| (id.to_string(), *pid.borrow()));
        assert_eq!(pids_now(after), (vec![("a".to_string(), 5), ("b".to_string(), 7)], false));
        assert_eq!(pids_now(std::iter::empty()), (vec![], false));
    }

    struct Zeros;
    impl SourceRead for Zeros {
        fn read<'a>(&'a self, _h: &'a str, _o: u64, l: u64) -> BoxFuture<'a, anyhow::Result<Bytes>> {
            Box::pin(async move { Ok(Bytes::from(vec![7u8; l as usize])) })
        }
    }

    async fn get(port: u16, path: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        // A connection closed unread may refuse the write; the answer is
        // then empty.
        let _ = s.write_all(format!("GET {path} HTTP/1.1\r\nRange: bytes=0-3\r\n\r\n").as_bytes()).await;
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(30), s.read_to_end(&mut out)).await;
        String::from_utf8_lossy(&out).into_owned()
    }

    fn cache(d: &std::path::Path) -> Arc<JobCache> {
        let bounds = CacheBounds { cap_units: 16, slice_units: 16, data_wait: Duration::from_secs(30), local: false, floor_bytes: 0 };
        JobCache::new("job-1", "h", 4 * UNIT, bounds, d.join("s"), Arc::new(Zeros), Logger::quiet())
    }

    /// The route's URL alone opens nothing: a connection from a process that
    /// is not the pass's ffmpeg is closed unread, the right pid is served,
    /// and its request for another route is not found.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_the_registered_pid_is_served() {
        let shutdown = CancellationToken::new();
        let lb = Loopback::start(shutdown.clone(), Logger::quiet()).await.unwrap();
        assert!(lb.guard_ok());
        let d = temp("loopback");
        let cache = cache(&d);
        let route = lb.register(cache.clone());
        let path = route.url().split_once(&format!(":{}", lb.port)).unwrap().1.to_string();
        // Some other process's pid: closed with no answer.
        route.set_pid(1);
        assert_eq!(get(lb.port, &path).await, "");
        // This process stands in for ffmpeg here.
        route.set_pid(std::process::id());
        let got = get(lb.port, &path).await;
        assert!(got.starts_with("HTTP/1.1 206"), "{got}");
        assert!(got.ends_with("\x07\x07\x07\x07"));
        assert!(!route.source_failed());
        assert!(get(lb.port, "/s/00").await.starts_with("HTTP/1.1 404"));
        drop(route);
        assert_eq!(get(lb.port, &path).await, "", "a dropped route serves no one");
        // A slot comes back when its connection task ends, which can be
        // after the client has read the close: wait for every slot.
        let all = tokio::time::timeout(Duration::from_secs(60), lb.open.acquire_many(MAX_CONNECTIONS as u32)).await;
        drop(all.expect("every slot is released").unwrap());
        cache.close(true);
        shutdown.cancel();
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A pass's next ffmpeg can connect before its pid is known: it waits
    /// for it, and is not refused because the route named the one before.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_next_ffmpeg_on_a_route_waits_for_its_pid() {
        let shutdown = CancellationToken::new();
        let lb = Loopback::start(shutdown.clone(), Logger::quiet()).await.unwrap();
        let d = temp("loopback-next");
        let cache = cache(&d);
        let route = lb.register(cache.clone());
        let path = route.url().split_once(&format!(":{}", lb.port)).unwrap().1.to_string();
        // The ffmpeg before: another process.
        route.set_pid(1);
        route.starting();
        let port = lb.port;
        let early = tokio::spawn(async move { get(port, &path).await });
        until("the early connection waits", || early.is_finished() || lb.pid_waiters.available_permits() < MAX_PID_WAITERS).await;
        route.set_pid(std::process::id());
        let got = early.await.unwrap();
        assert!(got.starts_with("HTTP/1.1 206"), "{got}");
        assert_eq!(lb.refused.load(Ordering::Relaxed), 0);
        drop(route);
        cache.close(true);
        shutdown.cancel();
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Real time a paused-clock test waits on the kernel, or on the server's
    /// tasks, before it fails.
    const BOUND: Duration = Duration::from_secs(60);
    /// tokio's timer resolution.
    const TICK: Duration = Duration::from_millis(1);

    /// Holds tokio's paused clock still while a test waits on the kernel (a
    /// loopback connection, its bytes, its close). Left alone, the paused
    /// clock jumps to the next timer whenever the runtime has nothing to
    /// run, and a packet still crossing the loopback is nothing to run: a
    /// head deadline or a test's own bound then fires before the packet
    /// lands. A running `spawn_blocking` task keeps the clock still (see
    /// `tokio::time::pause`). It lets go after [`BOUND`] of real time, so a
    /// wait that never ends still fails.
    struct Held {
        release: std::sync::mpsc::Sender<()>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Held {
        fn new() -> Self {
            let (release, wait) = std::sync::mpsc::channel();
            let task = tokio::task::spawn_blocking(move || {
                let _ = wait.recv_timeout(BOUND);
            });
            Self { release, task }
        }

        async fn release(self) {
            drop(self.release);
            self.task.await.unwrap();
        }
    }

    /// `io`, a wait on the kernel, with the clock held still.
    async fn on_kernel<T>(io: impl std::future::Future<Output = T>) -> T {
        let held = Held::new();
        let out = tokio::time::timeout(BOUND, io).await.expect("the kernel delivered");
        held.release().await;
        out
    }

    /// Yields until `done`, a state of the server's tasks, holds. Yielding
    /// keeps the paused clock still; the bound is real time.
    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        let give_up = std::time::Instant::now() + BOUND;
        while !done() {
            assert!(std::time::Instant::now() < give_up, "{what}");
            tokio::task::yield_now().await;
        }
    }

    /// A connection that is not the pass's ffmpeg is closed before anything
    /// is read and never takes a serving slot; the pass's own connection
    /// sending its head a byte at a time is closed at one deadline for the
    /// whole head. The clock is tokio's paused clock: no real waiting.
    #[tokio::test(start_paused = true)]
    async fn slow_or_foreign_connections_hold_nothing() {
        let shutdown = CancellationToken::new();
        let lb = Loopback::start(shutdown.clone(), Logger::quiet()).await.unwrap();
        let d = temp("loopback-slow");
        let cache = cache(&d);
        let route = lb.register(cache.clone());
        let child = Reaped(
            std::process::Command::new(if cfg!(windows) { "cmd" } else { "sleep" })
                .args(if cfg!(windows) { &["/C", "timeout", "/T", "30"][..] } else { &["30"][..] })
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        );
        route.set_pid(child.0.id());
        // Closed without a byte sent or read, and no slot taken.
        let out = on_kernel(async {
            let mut s = TcpStream::connect(("127.0.0.1", lb.port)).await.unwrap();
            let mut out = Vec::new();
            s.read_to_end(&mut out).await.map(|_| out)
        })
        .await;
        assert!(out.unwrap().is_empty());
        assert_eq!(lb.open.available_permits(), MAX_CONNECTIONS);
        drop(child);

        // The owner, one byte per half deadline. Time moves here only when
        // the test moves it.
        route.set_pid(std::process::id());
        let held = Held::new();
        let mut s = on_kernel(TcpStream::connect(("127.0.0.1", lb.port))).await.unwrap();
        // The deadline starts when the owner check lets the connection take
        // a slot. One more yield lets the serving task, queued by then, arm
        // the deadline before the clock moves.
        until("the owner's connection is served", || lb.open.available_permits() == MAX_CONNECTIONS - 1).await;
        tokio::task::yield_now().await;
        on_kernel(s.write_all(b"G")).await.unwrap();
        tokio::time::advance(HEAD_DEADLINE / 2).await;
        on_kernel(s.write_all(b"G")).await.unwrap();
        // The bytes did not move the deadline: served just before it,
        // closed and its slot back just after it.
        tokio::time::advance(HEAD_DEADLINE - HEAD_DEADLINE / 2 - TICK).await;
        assert_eq!(lb.open.available_permits(), MAX_CONNECTIONS - 1, "closed before its deadline");
        tokio::time::advance(2 * TICK).await;
        until("a trickled head is closed at its deadline", || lb.open.available_permits() == MAX_CONNECTIONS).await;
        // Ended by a close, or by a reset when a byte was still unread.
        let mut out = Vec::new();
        let _ = on_kernel(s.read_to_end(&mut out)).await;
        assert!(out.is_empty(), "an answer to an unfinished head");
        held.release().await;
        drop(route);
        cache.close(true);
        shutdown.cancel();
        let _ = std::fs::remove_dir_all(&d);
    }

    struct Failing;
    impl SourceRead for Failing {
        fn read<'a>(&'a self, _h: &'a str, _o: u64, _l: u64) -> BoxFuture<'a, anyhow::Result<Bytes>> {
            Box::pin(async move { anyhow::bail!("the core could not read the source") })
        }
    }

    /// An answer cut short because the source could not be read is marked on
    /// the pass's route; an answer ffmpeg reads whole is not.
    #[tokio::test(start_paused = true)]
    async fn an_answer_cut_short_by_the_source_marks_the_route() {
        let shutdown = CancellationToken::new();
        let lb = Loopback::start(shutdown.clone(), Logger::quiet()).await.unwrap();
        let d = temp("loopback-short");
        let bounds = CacheBounds { cap_units: 16, slice_units: 16, data_wait: Duration::from_secs(30), local: false, floor_bytes: 0 };
        let cache = JobCache::new("job-1", "h", 4 * UNIT, bounds, d.join("s"), Arc::new(Failing), Logger::quiet());
        let route = lb.register(cache.clone());
        route.set_pid(std::process::id());
        let path = route.url().split_once(&format!(":{}", lb.port)).unwrap().1.to_string();
        // The request and the answer's headers cross the loopback with the
        // clock held still.
        let (mut s, head) = on_kernel(async {
            let mut s = TcpStream::connect(("127.0.0.1", lb.port)).await.unwrap();
            s.write_all(format!("GET {path} HTTP/1.1\r\nRange: bytes=0-3\r\n\r\n").as_bytes()).await.unwrap();
            let mut head = Vec::new();
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let mut b = [0u8; 1024];
                let n = s.read(&mut b).await.unwrap();
                assert!(n > 0, "closed before the headers: {}", String::from_utf8_lossy(&head));
                head.extend_from_slice(&b[..n]);
            }
            (s, String::from_utf8_lossy(&head).into_owned())
        })
        .await;
        assert!(head.starts_with("HTTP/1.1 206") && head.ends_with("\r\n\r\n"), "{head}");
        // The source's failures and their pauses are the server's own timers,
        // which the clock runs through. The connection task marks the route
        // before it gives its slot back.
        let all = tokio::time::timeout(Duration::from_secs(600), lb.open.acquire_many(MAX_CONNECTIONS as u32)).await;
        drop(all.expect("every slot is released").unwrap());
        assert!(route.source_failed(), "marked");
        // Nothing follows the headers.
        let mut rest = Vec::new();
        let _ = on_kernel(s.read_to_end(&mut rest)).await;
        assert!(rest.is_empty(), "headers only, then: {}", String::from_utf8_lossy(&rest));
        drop(route);
        cache.close(true);
        shutdown.cancel();
        let _ = std::fs::remove_dir_all(&d);
    }

    /// While a pass is starting, at most `MAX_PID_WAITERS` connections wait
    /// for its pid; one more that no known ffmpeg owns is refused at once
    /// instead of holding a pending slot, and every waiter lets go of its
    /// place when its wait ends.
    #[tokio::test(start_paused = true)]
    async fn waiting_for_a_starting_pass_is_bounded() {
        let shutdown = CancellationToken::new();
        let lb = Loopback::start(shutdown.clone(), Logger::quiet()).await.unwrap();
        let d = temp("loopback-waiters");
        let cache = cache(&d);
        let route = lb.register(cache.clone());
        let start = tokio::time::Instant::now();
        let mut set = tokio::task::JoinSet::new();
        for i in 0..=MAX_PID_WAITERS {
            let lb = lb.clone();
            set.spawn(
                async move { (lb.owner(SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 40_000 + i as u16)).await.is_some(), tokio::time::Instant::now()) },
            );
        }
        let (served, at) = tokio::time::timeout(Duration::from_secs(60), set.join_next()).await.expect("one ended").unwrap().unwrap();
        assert!(!served);
        assert_eq!(at, start, "refused without waiting");
        assert_eq!(lb.pid_waiters.available_permits(), 0);
        let mut rest = 0;
        while let Some(r) = tokio::time::timeout(Duration::from_secs(60), set.join_next()).await.expect("waits end") {
            let (served, at) = r.unwrap();
            assert!(!served && at - start >= PID_WAIT);
            rest += 1;
        }
        assert_eq!(rest, MAX_PID_WAITERS);
        assert_eq!(lb.pid_waiters.available_permits(), MAX_PID_WAITERS);
        drop(route);
        cache.close(true);
        shutdown.cancel();
        let _ = std::fs::remove_dir_all(&d);
    }
}
