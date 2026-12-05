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

use std::collections::HashMap;
use std::net::SocketAddrV4;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use scryer_transcode_link::api::UNIT;
use scryer_transcode_link::crypto::{hex, random};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, watch};
use tokio_util::sync::CancellationToken;

use crate::cache::JobCache;
use crate::logging::Logger;
use crate::peer::{self, Verdict};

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
    /// Bumped whenever a pass's ffmpeg pid becomes known.
    pids: watch::Sender<u64>,
    /// Connections closed because no pass's ffmpeg owned them.
    refused: std::sync::atomic::AtomicU64,
}

/// A pass's route; dropping it removes the route.
pub struct RouteHandle {
    lb: Arc<Loopback>,
    id: String,
    pid: watch::Sender<Option<u32>>,
}

impl RouteHandle {
    /// The URL given to ffmpeg. It carries no secret.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/s/{}", self.lb.port, self.id)
    }

    /// The pass's ffmpeg started: only it is served.
    pub fn set_pid(&self, pid: u32) {
        let _ = self.pid.send(Some(pid));
        self.lb.pids.send_modify(|g| *g += 1);
    }
}

impl Drop for RouteHandle {
    fn drop(&mut self) {
        self.lb.routes.lock().unwrap().remove(&self.id);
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
                            let Some((id, cache)) = owner else { return };
                            let Ok(open) = m.open.clone().try_acquire_owned() else { return };
                            let _ = m.serve(s, &id, cache).await;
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
        self.routes.lock().unwrap().insert(id.clone(), Route { cache, pid: rx });
        RouteHandle { lb: self.clone(), id, pid: tx }
    }

    async fn refuse(s: &mut TcpStream, status: &str) -> std::io::Result<()> {
        s.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await
    }

    /// The route whose ffmpeg owns the connection from `peer`, or None. Waits
    /// for a pid only while a pass is starting its ffmpeg, and never longer
    /// than [`PID_WAIT`].
    async fn owner(&self, peer: SocketAddrV4) -> Option<(String, Arc<JobCache>)> {
        if !self.guard_ok {
            return None;
        }
        let deadline = tokio::time::Instant::now() + PID_WAIT;
        let mut pids = self.pids.subscribe();
        loop {
            pids.mark_unchanged();
            let (known, starting) = {
                let routes = self.routes.lock().unwrap();
                let known: Vec<(String, u32)> = routes.iter().filter_map(|(id, r)| r.pid.borrow().map(|p| (id.clone(), p))).collect();
                (known, routes.values().any(|r| r.pid.borrow().is_none()))
            };
            if !known.is_empty() {
                let _slot = tokio::time::timeout_at(deadline.max(tokio::time::Instant::now() + CHECK_WAIT), self.checks.acquire()).await.ok()?.ok()?;
                let port = self.port;
                let found = tokio::task::spawn_blocking(move || known.into_iter().find(|(_, pid)| peer::check(port, peer, *pid) == Verdict::Owner))
                    .await
                    .ok()
                    .flatten();
                if let Some((id, _)) = found {
                    return self.routes.lock().unwrap().get(&id).map(|r| (id, r.cache.clone()));
                }
            }
            if !starting || tokio::time::timeout_at(deadline, pids.changed()).await.is_err() {
                // Logged at 1, 2, 4, 8, ... refusals: a flood cannot flood the log.
                let n = self.refused.fetch_add(1, Ordering::Relaxed) + 1;
                if n.is_power_of_two() {
                    self.log.warn("loopback", format!("closed a connection from {peer}: not a pass's ffmpeg ({n} so far)"));
                }
                return None;
            }
        }
    }

    /// Serves the route `id` to its own ffmpeg's connection.
    async fn serve(&self, mut s: TcpStream, id: &str, cache: Arc<JobCache>) -> anyhow::Result<()> {
        let Ok(head) = tokio::time::timeout(HEAD_DEADLINE, read_head(&mut s)).await else { return Ok(()) };
        let Some(head) = head? else { return Ok(()) };
        let Some((method, asked, range)) = parse_head(&head) else { return Ok(Self::refuse(&mut s, "400 Bad Request").await?) };
        if asked != id || !(method == "GET" || method == "HEAD") {
            return Ok(Self::refuse(&mut s, "404 Not Found").await?);
        }
        let size = cache.size();
        let (start, end, status) = match byte_range(range, size) {
            ByteRange::Whole => (0, size, "200 OK"),
            ByteRange::Unsatisfiable => {
                let h = format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{size}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                s.write_all(h.as_bytes()).await?;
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
        s.write_all(h.as_bytes()).await?;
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
    use crate::testutil::temp;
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
        let bounds = CacheBounds { cap_units: 16, slice_units: 16, data_wait: Duration::from_secs(30) };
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
        assert!(get(lb.port, "/s/00").await.starts_with("HTTP/1.1 404"));
        drop(route);
        assert_eq!(get(lb.port, &path).await, "", "a dropped route serves no one");
        assert_eq!(lb.open.available_permits(), MAX_CONNECTIONS);
        cache.close(true);
        shutdown.cancel();
        let _ = std::fs::remove_dir_all(&d);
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
        let mut child = std::process::Command::new(if cfg!(windows) { "cmd" } else { "sleep" })
            .args(if cfg!(windows) { &["/C", "timeout", "/T", "30"][..] } else { &["30"][..] })
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        route.set_pid(child.id());
        let mut s = TcpStream::connect(("127.0.0.1", lb.port)).await.unwrap();
        let mut out = Vec::new();
        // Closed without a byte sent or read, and no slot taken.
        tokio::time::timeout(Duration::from_secs(60), s.read_to_end(&mut out)).await.expect("closed").unwrap();
        assert!(out.is_empty());
        assert_eq!(lb.open.available_permits(), MAX_CONNECTIONS);
        let _ = child.kill();
        let _ = child.wait();

        // The owner, one byte per half deadline: closed at the deadline.
        route.set_pid(std::process::id());
        let mut s = TcpStream::connect(("127.0.0.1", lb.port)).await.unwrap();
        let start = tokio::time::Instant::now();
        let mut closed = false;
        for _ in 0..8 {
            if s.write_all(b"G").await.is_err() {
                closed = true;
                break;
            }
            let mut b = [0u8; 1];
            match tokio::time::timeout(HEAD_DEADLINE / 2, s.read(&mut b)).await {
                Ok(Ok(0)) | Ok(Err(_)) => {
                    closed = true;
                    break;
                }
                Ok(Ok(_)) => panic!("an answer to an unfinished head"),
                Err(_) => {}
            }
        }
        let held = start.elapsed();
        assert!(closed, "a trickled head kept its slot past {held:?}");
        assert!(held <= HEAD_DEADLINE + HEAD_DEADLINE / 2 + Duration::from_secs(1), "held {held:?}");
        // The slot comes back once the connection task ends.
        tokio::time::timeout(Duration::from_secs(60), async {
            while lb.open.available_permits() != MAX_CONNECTIONS {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the slot is released");
        drop(route);
        cache.close(true);
        shutdown.cancel();
        let _ = std::fs::remove_dir_all(&d);
    }
}
