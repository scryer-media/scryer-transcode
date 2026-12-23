//! How a running pass is watched and how its end is named, for every side
//! that runs a pass's ffmpeg: the worker, and the core running one on a
//! host of its own.
//!
//! [`PassWatch`] holds what the pass has done so far. [`Stall`] stops a
//! pass that does no work for the stall limit: only counters that rise
//! count as work. A log line does not (ffmpeg can repeat a warning
//! forever without reading or writing a byte), and neither does the
//! scratch shrinking after an upload. [`end_of`] turns how ffmpeg stopped,
//! and what the uploads and the source did meanwhile, into a [`PassEnd`]
//! and a sentence for the report.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use scryer_transcode_command::progress::Progress;
use tokio::sync::Notify;

use crate::messages::PassEnd;

/// How ffmpeg stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// It exited by itself. `code` is None when a signal ended it.
    Exited { success: bool, code: Option<i32> },
    /// Waiting for it failed: the runner cannot tell how it ended.
    WaitFailed(std::io::ErrorKind),
    /// The job was cancelled or the runner is shutting down; it was stopped.
    Cancelled,
    /// An upload failed; it was stopped.
    Aborted,
    /// It did no work for the stall limit; it was stopped.
    Stalled,
}

impl Ended {
    /// From what waiting for a local child returned.
    pub fn from_wait(r: &std::io::Result<std::process::ExitStatus>) -> Self {
        match r {
            Ok(s) => Ended::Exited { success: s.success(), code: s.code() },
            Err(e) => Ended::WaitFailed(e.kind()),
        }
    }

    /// The exit code, when ffmpeg exited with one.
    pub fn exit_code(&self) -> Option<i32> {
        match self {
            Ended::Exited { code, .. } => *code,
            Ended::WaitFailed(_) | Ended::Cancelled | Ended::Aborted | Ended::Stalled => None,
        }
    }
}

/// What happened around the pass besides how ffmpeg stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Around {
    /// The scratch's free space fell below its floor and the pass stopped.
    pub scratch_low: bool,
    /// An upload (side stream or segments) failed.
    pub upload_failed: bool,
    /// A source read ffmpeg asked for failed, or a mapped source failed or
    /// changed during the pass.
    pub source_failed: bool,
    /// ffmpeg could not seek its input to where the pass starts
    /// ([`scryer_transcode_command::faults::INPUT_SEEK_FAILED`]), so what it
    /// wrote starts somewhere else.
    pub seek_failed: bool,
}

/// The pass's end and the note that goes after ffmpeg's tail in the
/// report (empty, or one line ending in `\n`). Checked in this order: a
/// cancel or a stall decides first, then low scratch, then a failed upload,
/// then a wait that failed, then a failed source (ffmpeg was given less
/// than it asked for, so whatever it made is not the whole pass), then a
/// failed seek (whatever it made starts in the wrong place), then ffmpeg's
/// own exit.
pub fn end_of(ended: Ended, around: Around, stall_limit: Duration) -> (PassEnd, String) {
    let end = match ended {
        Ended::Cancelled => PassEnd::PassCancelled,
        Ended::Stalled => PassEnd::PassStalled,
        _ if around.scratch_low => PassEnd::PassScratchLow,
        Ended::Aborted => PassEnd::PassUploadFailed,
        _ if around.upload_failed => PassEnd::PassUploadFailed,
        Ended::WaitFailed(_) => PassEnd::PassWorkerError,
        Ended::Exited { .. } if around.source_failed => PassEnd::PassSourceFailed,
        Ended::Exited { .. } if around.seek_failed => PassEnd::PassFfmpegFailed,
        Ended::Exited { success: false, .. } => PassEnd::PassFfmpegFailed,
        Ended::Exited { success: true, .. } => PassEnd::PassDone,
    };
    let note = match (ended, end) {
        (Ended::Stalled, _) => format!("no source read, output or progress for {}s; ffmpeg stopped\n", stall_limit.as_secs()),
        (_, PassEnd::PassScratchLow) => "the scratch's free space fell below its floor; ffmpeg stopped\n".into(),
        (Ended::Aborted, _) => "an upload failed; ffmpeg stopped\n".into(),
        (Ended::Cancelled, _) => "cancelled\n".into(),
        (Ended::WaitFailed(k), _) => format!("could not wait for ffmpeg: {k:?}\n"),
        (_, PassEnd::PassSourceFailed) => "a source read failed; the output is not complete\n".into(),
        (Ended::Exited { success: true, .. }, PassEnd::PassFfmpegFailed) => {
            "ffmpeg could not seek its input to where the pass starts; the output would start elsewhere\n".into()
        }
        (Ended::Exited { .. }, _) => String::new(),
    };
    (end, note)
}

/// What a running pass has done so far. Shared by the tasks that read
/// ffmpeg's output, upload what it writes and watch for a stall.
#[derive(Debug, Default)]
pub struct PassWatch {
    /// Side stream bytes read from ffmpeg.
    pub side_bytes: AtomicU64,
    /// Bytes of ffmpeg's log past the per-pass bound, not forwarded.
    pub stderr_unsent: AtomicU64,
    /// Bytes of segments uploaded.
    pub segments_up: AtomicU64,
    /// Bytes in the run folder at the last look, and the most seen.
    pub scratch_now: AtomicU64,
    pub peak_scratch: AtomicU64,
    /// ffmpeg exited; rung through `exit` for the last look at its segments.
    pub exited: AtomicBool,
    pub exit: Notify,
    /// The scratch's free space fell below its floor and the pass stopped.
    pub scratch_low: AtomicBool,
    /// ffmpeg logged that a read of its input failed.
    pub input_read_failed: AtomicBool,
    /// The first [`scryer_transcode_command::faults`] code ffmpeg's log
    /// named.
    pub fault: std::sync::OnceLock<&'static str>,
    /// Report blocks that showed more work than every block before them.
    pub progress_advances: AtomicU64,
    /// The furthest report so far.
    best: Mutex<Progress>,
}

/// The rising counters a stall is judged by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Activity(pub [u64; 5]);

impl PassWatch {
    /// The counters that show work, with `source_bytes` (the source bytes
    /// served to ffmpeg, from whatever serves them; 0 when ffmpeg reads a
    /// file itself).
    pub fn activity(&self, source_bytes: u64) -> Activity {
        Activity([
            source_bytes,
            self.side_bytes.load(Ordering::Relaxed),
            self.segments_up.load(Ordering::Relaxed),
            self.peak_scratch.load(Ordering::Relaxed),
            self.progress_advances.load(Ordering::Relaxed),
        ])
    }

    /// Takes one `-progress` block; counts it when it shows more work than
    /// the furthest block before it.
    pub fn progress(&self, p: &Progress) {
        let mut best = self.best.lock().unwrap_or_else(|e| e.into_inner());
        if p.advanced_from(&best) {
            self.progress_advances.fetch_add(1, Ordering::Relaxed);
            best.frame = best.frame.max(p.frame);
            best.total_size = best.total_size.max(p.total_size);
            best.out_time_us = best.out_time_us.max(p.out_time_us);
        }
    }

    /// The furthest report so far.
    pub fn furthest(&self) -> Progress {
        self.best.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// The stall rule: a pass whose [`Activity`] has not risen anywhere for the
/// limit is stalled. A counter that falls or repeats is not work.
///
/// With a warm-up, the limit is the warm-up's until the first counter first
/// rises: work that spends a long, quiet while before it starts (a disc
/// reader opening and scanning a disc) gets its own bound for that while.
#[derive(Debug, Clone)]
pub struct Stall {
    best: Activity,
    quiet_since: Instant,
    limit: Duration,
    warmup: Option<Duration>,
}

impl Stall {
    pub fn new(start: Activity, now: Instant, limit: Duration) -> Self {
        Stall { best: start, quiet_since: now, limit, warmup: None }
    }

    /// `limit` applies until the first counter first rises.
    pub fn warming_up(self, limit: Option<Duration>) -> Self {
        Stall { warmup: limit, ..self }
    }

    /// Looks at the counters at `now`; true when the pass is stalled.
    pub fn stalled(&mut self, a: Activity, now: Instant) -> bool {
        if a.0[0] > self.best.0[0] {
            self.warmup = None;
        }
        let rose = a.0.iter().zip(self.best.0.iter()).any(|(n, b)| n > b);
        for (b, n) in self.best.0.iter_mut().zip(a.0) {
            *b = (*b).max(n);
        }
        if rose {
            self.quiet_since = now;
            return false;
        }
        now.saturating_duration_since(self.quiet_since) >= self.warmup.unwrap_or(self.limit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: Duration = Duration::from_secs(120);

    #[test]
    fn a_warm_up_bounds_the_quiet_start_until_the_first_counter_rises() {
        const WARMUP: Duration = Duration::from_secs(1_800);
        let t0 = Instant::now();
        let at = |c: [u64; 2]| Activity([c[0], c[1], 0, 0, 0]);
        let mut s = Stall::new(at([0, 0]), t0, LIMIT).warming_up(Some(WARMUP));
        // A quiet start is not stalled within the warm-up, and any counter's
        // rise holds it off.
        assert!(!s.stalled(at([0, 0]), t0 + LIMIT * 2));
        assert!(!s.stalled(at([0, 1]), t0 + WARMUP - LIMIT));
        assert!(!s.stalled(at([0, 1]), t0 + WARMUP));
        assert!(s.stalled(at([0, 1]), t0 + WARMUP * 2 - LIMIT));
        // Once the first counter rises the ordinary limit applies.
        let mut s = Stall::new(at([0, 0]), t0, LIMIT).warming_up(Some(WARMUP));
        assert!(!s.stalled(at([5, 0]), t0 + LIMIT));
        assert!(!s.stalled(at([5, 0]), t0 + LIMIT * 2 - Duration::from_secs(1)));
        assert!(s.stalled(at([5, 0]), t0 + LIMIT * 2));
    }

    #[test]
    fn only_rising_counters_hold_off_a_stall() {
        let t0 = Instant::now();
        let w = PassWatch::default();
        let mut s = Stall::new(w.activity(0), t0, LIMIT);
        w.side_bytes.store(10, Ordering::Relaxed);
        assert!(!s.stalled(w.activity(0), t0 + LIMIT));
        // The scratch shrinking and the side counter repeating are not work.
        w.scratch_now.store(0, Ordering::Relaxed);
        assert!(!s.stalled(w.activity(0), t0 + LIMIT + Duration::from_secs(60)));
        assert!(s.stalled(w.activity(0), t0 + LIMIT * 2));
        // A served source byte counts; a source counter that went back does not.
        let mut s = Stall::new(w.activity(500), t0, LIMIT);
        assert!(s.stalled(w.activity(400), t0 + LIMIT));
    }

    #[test]
    fn a_report_counts_only_when_it_goes_further() {
        let w = PassWatch::default();
        let p = Progress { frame: Some(10), out_time_us: Some(1000), ..Default::default() };
        w.progress(&p);
        w.progress(&p);
        w.progress(&Progress { frame: Some(5), ..Default::default() });
        assert_eq!(w.progress_advances.load(Ordering::Relaxed), 1);
        w.progress(&Progress { out_time_us: Some(2000), ..p.clone() });
        assert_eq!(w.progress_advances.load(Ordering::Relaxed), 2);
        assert_eq!(w.furthest().out_time_us, Some(2000));
    }

    #[test]
    fn ends_are_named_in_order() {
        let ok = Ended::Exited { success: true, code: Some(0) };
        let failed = Ended::Exited { success: false, code: Some(1) };
        let none = Around::default();
        assert_eq!(end_of(ok, none, LIMIT), (PassEnd::PassDone, String::new()));
        assert_eq!(end_of(failed, none, LIMIT).0, PassEnd::PassFfmpegFailed);
        assert_eq!(end_of(ok, Around { source_failed: true, ..none }, LIMIT).0, PassEnd::PassSourceFailed);
        // A seek ffmpeg could not make fails a pass it otherwise finished.
        let (end, note) = end_of(ok, Around { seek_failed: true, ..none }, LIMIT);
        assert_eq!(end, PassEnd::PassFfmpegFailed);
        assert!(note.contains("could not seek"), "{note}");
        assert_eq!(end_of(ok, Around { source_failed: true, seek_failed: true, ..none }, LIMIT).0, PassEnd::PassSourceFailed);
        assert_eq!(end_of(failed, Around { upload_failed: true, source_failed: true, ..none }, LIMIT).0, PassEnd::PassUploadFailed);
        assert_eq!(end_of(Ended::Aborted, Around { scratch_low: true, ..none }, LIMIT).0, PassEnd::PassScratchLow);
        assert_eq!(end_of(Ended::Stalled, Around { scratch_low: true, ..none }, LIMIT).0, PassEnd::PassStalled);
        assert_eq!(end_of(Ended::Cancelled, Around { upload_failed: true, ..none }, LIMIT), (PassEnd::PassCancelled, "cancelled\n".into()));
        assert_eq!(end_of(Ended::WaitFailed(std::io::ErrorKind::Other), none, LIMIT).0, PassEnd::PassWorkerError);
        assert!(end_of(Ended::Stalled, none, LIMIT).1.contains("120s"));
    }
}
