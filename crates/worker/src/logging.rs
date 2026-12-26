//! The worker's log: every record is cleaned at the source, written to the
//! worker's own local log (standard error, or a file of the worker's own:
//! [`crate::log_file`]), and kept in a bounded ring for
//! the core. Logging never blocks: a full ring drops its oldest records and
//! counts them, and the local log is written by one thread of its own from
//! a bounded queue, which drops (and counts) the newest lines while it is
//! full, so a slow log reader never holds up the worker.

use crate::{LockExt, RwLockExt};
use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use scryer_transcode_link::log::{Batch, Level, Record, Redactor, Ring, Source};
use tokio::sync::Notify;

/// Most bytes of one ffmpeg standard-error line kept in a record.
pub const FFMPEG_LINE: usize = 1024;

/// Most local log lines waiting for the writer thread.
pub const LOCAL_QUEUE: usize = 4096;
/// How long the last handle to the logger waits for the local lines still
/// queued to be written.
pub const LOCAL_DRAIN: Duration = Duration::from_secs(2);

type Sink = Box<dyn Write + Send>;

#[derive(Default)]
struct LocalQueue {
    lines: VecDeque<String>,
    /// Lines refused while the queue was full, not yet reported.
    dropped: u64,
    /// Lines accepted, and lines written, since the start.
    queued: u64,
    written: u64,
    closed: bool,
}

/// The local log: a bounded queue and the one thread that writes it out.
struct Local {
    queue: Mutex<LocalQueue>,
    /// Lines are waiting, or the logger is gone.
    work: Condvar,
    /// The writer finished a batch.
    done: Condvar,
}

impl Local {
    fn start(mut sink: Sink) -> Arc<Self> {
        let me = Arc::new(Self { queue: Mutex::new(LocalQueue::default()), work: Condvar::new(), done: Condvar::new() });
        let w = me.clone();
        let spawned = std::thread::Builder::new().name("local-log".into()).spawn(move || w.write_out(&mut sink));
        if spawned.is_err() {
            // No thread: nothing is ever written, and lines are dropped once
            // the queue is full.
            me.queue.locked().closed = true;
        }
        me
    }

    /// Never waits: a full queue drops the line and counts it.
    fn push(&self, line: String) {
        let mut q = self.queue.locked();
        if q.closed || q.lines.len() >= LOCAL_QUEUE {
            q.dropped += 1;
            return;
        }
        q.lines.push_back(line);
        q.queued += 1;
        drop(q);
        self.work.notify_one();
    }

    fn write_out(&self, sink: &mut Sink) {
        loop {
            let (lines, dropped) = {
                let mut q = self.queue.locked();
                while q.lines.is_empty() && q.dropped == 0 && !q.closed {
                    q = self.work.wait(q).unwrap_or_else(PoisonError::into_inner);
                }
                if q.lines.is_empty() && q.dropped == 0 && q.closed {
                    return;
                }
                (std::mem::take(&mut q.lines), std::mem::take(&mut q.dropped))
            };
            if dropped > 0 {
                crate::metrics::m::local_log_dropped().add(dropped);
                let line = format!("{} Warn worker::logging: {dropped} local log lines dropped: the log output was full\n", now_ms());
                let _ = sink.write_all(line.as_bytes());
            }
            for l in &lines {
                let _ = sink.write_all(l.as_bytes());
            }
            let _ = sink.flush();
            self.queue.locked().written += lines.len() as u64;
            self.done.notify_all();
        }
    }

    /// Wait, at most `limit`, until every line queued so far is written.
    fn flush(&self, limit: Duration) -> bool {
        let q = self.queue.locked();
        let target = q.queued;
        let (q, _) = self.done.wait_timeout_while(q, limit, |q| q.written < target && !q.closed).unwrap_or_else(PoisonError::into_inner);
        q.written >= target
    }

    fn close(&self) {
        self.queue.locked().closed = true;
        self.work.notify_one();
    }
}

struct Inner {
    ring: Mutex<Ring>,
    redactor: RwLock<Redactor>,
    /// Records waiting: wakes the sender.
    ready: Notify,
    /// Level of the local log.
    local_level: Level,
    /// The core's level, mirrored for a lock-free `enabled`.
    core_level: AtomicU8,
    local: Option<Arc<Local>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(l) = &self.local {
            l.flush(LOCAL_DRAIN);
            l.close();
        }
    }
}

#[derive(Clone)]
pub struct Logger(Arc<Inner>);

fn level_code(l: Level) -> u8 {
    match l {
        Level::Error => 0,
        Level::Warn => 1,
        Level::Info => 2,
        Level::Debug => 3,
        Level::Trace | Level::Unknown => 4,
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

impl Logger {
    /// A logger whose local log goes to `sink` at `local_level`.
    pub fn new(local_level: Level, sink: Option<Sink>) -> Self {
        Self(Arc::new(Inner {
            ring: Mutex::new(Ring::new()),
            redactor: RwLock::new(Redactor::default()),
            ready: Notify::new(),
            local_level,
            core_level: AtomicU8::new(level_code(Level::Info)),
            local: sink.map(Local::start),
        }))
    }

    /// Local log on standard error.
    pub fn stderr(local_level: Level) -> Self {
        Self::new(local_level, Some(Box::new(std::io::stderr())))
    }

    /// Local log in a file.
    pub fn file(local_level: Level, file: crate::log_file::LogFile) -> Self {
        Self::new(local_level, Some(Box::new(file)))
    }

    /// No local log (tests).
    pub fn quiet() -> Self {
        Self::new(Level::Error, None)
    }

    /// Whether a record at `level` goes anywhere.
    pub fn enabled(&self, level: Level) -> bool {
        level_code(level) <= self.0.core_level.load(Ordering::Relaxed) || level.passes(self.0.local_level)
    }

    /// The level the core asked for (`Push::LogLevel`).
    pub fn set_core_level(&self, level: Level) {
        self.0.ring.locked().set_level(level);
        self.0.core_level.store(level_code(level), Ordering::Relaxed);
    }

    pub fn add_secret(&self, s: &str) {
        self.0.redactor.write_locked().add_secret(s);
    }

    pub fn forget_secret(&self, s: &str) {
        self.0.redactor.write_locked().forget_secret(s);
    }

    pub fn set_scratch_root(&self, root: &str) {
        self.0.redactor.write_locked().set_scratch_root(root);
    }

    /// Another spelling of the scratch folder (its canonical path).
    pub fn add_scratch_root(&self, root: &str) {
        self.0.redactor.write_locked().add_scratch_root(root);
    }

    /// Clean `text` as a record would be.
    pub fn clean(&self, text: &str) -> String {
        self.0.redactor.read_locked().clean(text)
    }

    pub fn record(&self, r: Record) {
        if !self.enabled(r.level) {
            return;
        }
        let r = self.0.redactor.read_locked().record(r);
        if r.level.passes(self.0.local_level)
            && let Some(local) = &self.0.local
        {
            let job = r.job.as_deref().map(|j| format!(" job={j}")).unwrap_or_default();
            let run = r.run.map(|n| format!(" run={n}")).unwrap_or_default();
            let fields: String = r.fields.iter().map(|(k, v)| format!(" {k}={v}")).collect();
            local.push(format!("{} {:?} {}{job}{run}: {}{fields}\n", r.time_ms, r.level, r.target, r.message));
        }
        self.0.ring.locked().push(r);
        self.0.ready.notify_one();
    }

    pub fn log(&self, level: Level, target: &str, message: impl Into<String>) {
        if self.enabled(level) {
            self.record(rec(level, Source::Worker, target, None, None, message.into(), vec![]));
        }
    }

    pub fn with(&self, level: Level, target: &str, message: impl Into<String>, fields: Vec<(String, String)>) {
        if self.enabled(level) {
            self.record(rec(level, Source::Worker, target, None, None, message.into(), fields));
        }
    }

    pub fn job(&self, level: Level, target: &str, job: &str, run: Option<u32>, message: impl Into<String>) {
        if self.enabled(level) {
            self.record(rec(level, Source::Worker, target, Some(job), run, message.into(), vec![]));
        }
    }

    /// One line of a pass's ffmpeg standard error. Redacted before it is
    /// cut, so a secret across the cut is still replaced whole. `repeats`
    /// above zero says the line came that many more times in a row after
    /// it was first sent.
    pub fn ffmpeg(&self, level: Level, job: &str, run: u32, line: &str, repeats: u64) {
        if self.enabled(level) {
            let mut m = self.clean(line);
            scryer_transcode_link::text::cut(&mut m, FFMPEG_LINE);
            let fields = if repeats > 0 { vec![("repeated".to_string(), repeats.to_string())] } else { vec![] };
            self.record(rec(level, Source::Ffmpeg, "ffmpeg", Some(job), Some(run), m, fields));
        }
    }

    /// Wait, at most `limit`, for the local lines logged so far to be
    /// written; whether they were. Blocking: for the end of the process and
    /// for tests.
    pub fn flush_local(&self, limit: Duration) -> bool {
        self.0.local.as_ref().is_none_or(|l| l.flush(limit))
    }

    pub fn info(&self, target: &str, message: impl Into<String>) {
        self.log(Level::Info, target, message);
    }

    pub fn warn(&self, target: &str, message: impl Into<String>) {
        self.log(Level::Warn, target, message);
    }

    pub fn error(&self, target: &str, message: impl Into<String>) {
        self.log(Level::Error, target, message);
    }

    pub fn debug(&self, target: &str, message: impl Into<String>) {
        self.log(Level::Debug, target, message);
    }

    /// The sender: wait for records.
    pub async fn ready(&self) {
        self.0.ready.notified().await;
    }

    pub fn peek_batch(&self) -> Batch {
        self.0.ring.locked().peek_batch()
    }

    pub fn sent(&self, b: &Batch) {
        self.0.ring.locked().sent(b);
        crate::metrics::m::log_records("sent").add(b.records.len() as u64);
    }

    pub fn shed(&self, b: &Batch) {
        self.0.ring.locked().shed(b);
        crate::metrics::m::log_records("dropped").add(b.records.len() as u64);
    }

    pub fn pending(&self) -> usize {
        self.0.ring.locked().len()
    }
}

fn rec(level: Level, source: Source, target: &str, job: Option<&str>, run: Option<u32>, message: String, fields: Vec<(String, String)>) -> Record {
    Record { time_ms: now_ms(), level, source, target: target.to_string(), message, job: job.map(str::to_string), run, fields }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A failure bound only: a correct run never comes near it.
    const WAIT: Duration = Duration::from_secs(30);

    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    /// A sink whose writes wait until the test opens it, and that says when
    /// a write has begun.
    struct Gated {
        out: Shared,
        began: std::sync::mpsc::Sender<()>,
        open: Arc<(Mutex<bool>, Condvar)>,
    }

    impl Write for Gated {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            let _ = self.began.send(());
            let (m, c) = &*self.open;
            let (_open, timeout) = c.wait_timeout_while(m.locked(), WAIT, |open| !*open).unwrap();
            assert!(!timeout.timed_out(), "the test never opened the sink");
            self.out.write(b)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// While the local log output does not drain, logging returns at once:
    /// lines past the queue's bound are dropped and counted, and the rest
    /// come out in order, after a line that says how many were dropped.
    #[test]
    fn a_stalled_local_log_drops_and_counts_instead_of_blocking() {
        let out = Shared::default();
        let (began, writing) = std::sync::mpsc::channel();
        let open = Arc::new((Mutex::new(false), Condvar::new()));
        let log = Logger::new(Level::Info, Some(Box::new(Gated { out: out.clone(), began, open: open.clone() })));
        log.info("w", "first");
        // The writer holds "first" and waits on the sink: the queue is empty.
        writing.recv_timeout(WAIT).expect("the writer started");
        for i in 0..LOCAL_QUEUE + 5 {
            log.info("w", format!("line {i}"));
        }
        assert_eq!(log.pending(), LOCAL_QUEUE + 6, "the ring for the core keeps every record");
        *open.0.locked() = true;
        open.1.notify_all();
        assert!(log.flush_local(WAIT));
        let local = String::from_utf8(out.0.locked().clone()).unwrap();
        let lines: Vec<&str> = local.lines().collect();
        assert_eq!(lines.len(), LOCAL_QUEUE + 2, "first, the drop count, and the queued lines");
        assert!(lines[0].ends_with("w: first"), "{}", lines[0]);
        assert!(lines[1].contains("5 local log lines dropped"), "{}", lines[1]);
        for (i, l) in lines[2..].iter().enumerate() {
            assert!(l.ends_with(&format!("w: line {i}")), "{l}");
        }
    }

    impl Write for Shared {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.locked().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A registered secret reaches neither the ring nor the local log; the
    /// scratch root is shown relative.
    #[test]
    fn a_secret_never_appears_in_either_log() {
        let out = Shared::default();
        let log = Logger::new(Level::Debug, Some(Box::new(out.clone())));
        let secret = "test-token-route-0123456789";
        log.add_secret(secret);
        log.set_scratch_root("/var/lib/worker/scratch");
        log.with(
            Level::Info,
            "worker",
            format!("ffmpeg -i http://127.0.0.1:9/s/{secret} /var/lib/worker/scratch/j/v.csv"),
            vec![("route".into(), secret.into())],
        );
        log.ffmpeg(Level::Info, "job-1", 0, &format!("Opening 'http://127.0.0.1:9/s/{secret}' for reading"), 0);
        assert!(log.flush_local(WAIT));
        let local = String::from_utf8(out.0.locked().clone()).unwrap();
        let ring = serde_json::to_string(&log.peek_batch()).unwrap();
        for text in [&local, &ring] {
            assert!(!text.contains(secret), "{text}");
            assert!(!text.contains("/var/lib/worker"), "{text}");
        }
        assert!(ring.contains("<scratch>/j/v.csv"));
        assert!(ring.contains(r#""source":"ffmpeg""#));
    }

    /// A job id with a line break or control characters writes one local
    /// line, not a forged second one.
    #[test]
    fn a_job_id_cannot_forge_a_local_line() {
        let out = Shared::default();
        let log = Logger::new(Level::Info, Some(Box::new(out.clone())));
        log.job(Level::Info, "worker::job", "job-1\n1700000000000 Error worker: forged\x1b[2J", None, "taken");
        assert!(log.flush_local(WAIT));
        let local = String::from_utf8(out.0.locked().clone()).unwrap();
        assert_eq!(local.lines().count(), 1, "{local:?}");
        assert!(scryer_transcode_link::text::is_clean(local.trim_end()), "{local:?}");
    }

    #[test]
    fn the_core_level_gates_the_ring_and_trace() {
        let log = Logger::quiet();
        assert!(!log.enabled(Level::Trace));
        log.debug("w", "skipped");
        assert_eq!(log.pending(), 0);
        log.set_core_level(Level::Trace);
        assert!(log.enabled(Level::Trace));
        log.debug("w", "kept");
        assert_eq!(log.pending(), 1);
        log.ffmpeg(Level::Info, "job-1", 0, &"x".repeat(FFMPEG_LINE * 3), 0);
        assert_eq!(log.peek_batch().records[1].message.len(), FFMPEG_LINE);
    }

    /// A secret that straddles the line cut is replaced, not left half
    /// shown; a canonical spelling of the scratch folder is shortened too.
    #[test]
    fn ffmpeg_lines_are_redacted_before_the_cut() {
        let log = Logger::quiet();
        log.set_core_level(Level::Debug);
        let secret = "test-token-0123456789abcdef0123456789abcdef";
        log.add_secret(secret);
        log.set_scratch_root("/var/scratch/w");
        log.add_scratch_root("/private/var/scratch/w");
        let line = format!("{}{secret} /private/var/scratch/w/j", "x".repeat(FFMPEG_LINE - 10));
        log.ffmpeg(Level::Info, "job-1", 0, &line, 0);
        let m = &log.peek_batch().records[0].message;
        assert!(!m.contains(&secret[..10]), "{m}");
        let line = "open /private/var/scratch/w/j/v.csv failed";
        log.ffmpeg(Level::Info, "job-1", 0, line, 0);
        assert_eq!(log.peek_batch().records[1].message, "open <scratch>/j/v.csv failed");
    }
}
