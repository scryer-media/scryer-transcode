//! The worker's log: every record is cleaned at the source, written to the
//! worker's own local log (standard error), and kept in a bounded ring for
//! the core. Logging never blocks: a full ring drops its oldest records and
//! counts them.

use std::io::Write;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use scryer_transcode_link::log::{Batch, Level, Record, Redactor, Ring, Source};
use tokio::sync::Notify;

/// Most bytes of one ffmpeg standard-error line kept in a record.
pub const FFMPEG_LINE: usize = 1024;

type Sink = Box<dyn Write + Send>;

struct Inner {
    ring: Mutex<Ring>,
    redactor: RwLock<Redactor>,
    /// Records waiting: wakes the sender.
    ready: Notify,
    /// Level of the local log.
    local_level: Level,
    /// The core's level, mirrored for a lock-free `enabled`.
    core_level: AtomicU8,
    local: Mutex<Option<Sink>>,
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
            local: Mutex::new(sink),
        }))
    }

    /// Local log on standard error.
    pub fn stderr(local_level: Level) -> Self {
        Self::new(local_level, Some(Box::new(std::io::stderr())))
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
        self.0.ring.lock().unwrap().set_level(level);
        self.0.core_level.store(level_code(level), Ordering::Relaxed);
    }

    pub fn add_secret(&self, s: &str) {
        self.0.redactor.write().unwrap().add_secret(s);
    }

    pub fn forget_secret(&self, s: &str) {
        self.0.redactor.write().unwrap().forget_secret(s);
    }

    pub fn set_scratch_root(&self, root: &str) {
        self.0.redactor.write().unwrap().set_scratch_root(root);
    }

    /// Another spelling of the scratch folder (its canonical path).
    pub fn add_scratch_root(&self, root: &str) {
        self.0.redactor.write().unwrap().add_scratch_root(root);
    }

    /// Clean `text` as a record would be.
    pub fn clean(&self, text: &str) -> String {
        self.0.redactor.read().unwrap().clean(text)
    }

    pub fn record(&self, r: Record) {
        if !self.enabled(r.level) {
            return;
        }
        let r = self.0.redactor.read().unwrap().record(r);
        if r.level.passes(self.0.local_level)
            && let Some(sink) = self.0.local.lock().unwrap().as_mut()
        {
            let job = r.job.as_deref().map(|j| format!(" job={j}")).unwrap_or_default();
            let run = r.run.map(|n| format!(" run={n}")).unwrap_or_default();
            let fields: String = r.fields.iter().map(|(k, v)| format!(" {k}={v}")).collect();
            let _ = writeln!(sink, "{} {:?} {}{job}{run}: {}{fields}", r.time_ms, r.level, r.target, r.message);
        }
        self.0.ring.lock().unwrap().push(r);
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
    /// cut, so a secret across the cut is still replaced whole.
    pub fn ffmpeg(&self, level: Level, job: &str, run: u32, line: &str) {
        if self.enabled(level) {
            let mut m = self.clean(line);
            scryer_transcode_link::text::cut(&mut m, FFMPEG_LINE);
            self.record(rec(level, Source::Ffmpeg, "ffmpeg", Some(job), Some(run), m, vec![]));
        }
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
        self.0.ring.lock().unwrap().peek_batch()
    }

    pub fn sent(&self, b: &Batch) {
        self.0.ring.lock().unwrap().sent(b);
    }

    pub fn shed(&self, b: &Batch) {
        self.0.ring.lock().unwrap().shed(b);
    }

    pub fn pending(&self) -> usize {
        self.0.ring.lock().unwrap().len()
    }
}

fn rec(level: Level, source: Source, target: &str, job: Option<&str>, run: Option<u32>, message: String, fields: Vec<(String, String)>) -> Record {
    Record { time_ms: now_ms(), level, source, target: target.to_string(), message, job: job.map(str::to_string), run, fields }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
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
        log.ffmpeg(Level::Info, "job-1", 0, &format!("Opening 'http://127.0.0.1:9/s/{secret}' for reading"));
        let local = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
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
        let local = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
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
        log.ffmpeg(Level::Info, "job-1", 0, &"x".repeat(FFMPEG_LINE * 3));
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
        log.ffmpeg(Level::Info, "job-1", 0, &line);
        let m = &log.peek_batch().records[0].message;
        assert!(!m.contains(&secret[..10]), "{m}");
        let line = "open /private/var/scratch/w/j/v.csv failed";
        log.ffmpeg(Level::Info, "job-1", 0, line);
        assert_eq!(log.peek_batch().records[1].message, "open <scratch>/j/v.csv failed");
    }
}
