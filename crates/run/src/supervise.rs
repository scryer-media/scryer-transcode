//! Waiting for a pass's ffmpeg to end, and stopping it when it should.

use std::io;
use std::process::ExitStatus;
use std::sync::atomic::Ordering;
use std::time::Duration;

use scryer_transcode_link::pass::{Activity, Ended, PassWatch, Stall};
use tokio_util::sync::CancellationToken;

/// How often a running pass is looked at for a stall.
pub const TICK: Duration = Duration::from_secs(1);

/// A running ffmpeg, wherever it runs.
pub trait PassProcess {
    /// Wait for it to exit. Cancel-safe: dropping the future and calling
    /// again waits for the same exit.
    fn wait(&mut self) -> impl Future<Output = io::Result<ExitStatus>> + Send;
    /// Stop it, and return once it is gone.
    fn stop(&mut self) -> impl Future<Output = ()> + Send;
}

impl PassProcess for tokio::process::Child {
    fn wait(&mut self) -> impl Future<Output = io::Result<ExitStatus>> + Send {
        tokio::process::Child::wait(self)
    }
    async fn stop(&mut self) {
        let _ = self.kill().await;
    }
}

/// What ends a pass besides ffmpeg's own exit.
#[derive(Clone, Copy, Debug)]
pub struct Supervision<'a> {
    /// The pass is cancelled: stop ffmpeg, end as [`Ended::Cancelled`].
    pub cancel: &'a CancellationToken,
    /// Something beside ffmpeg failed: stop it, end as [`Ended::Aborted`].
    pub abort: &'a CancellationToken,
    /// Cancelled when the pass ended other than by ffmpeg's own exit: what
    /// is left of the run is not wanted.
    pub quit: &'a CancellationToken,
    pub watch: &'a PassWatch,
    /// No [`Activity`] change for this long stops the pass as
    /// [`Ended::Stalled`].
    pub stall: Duration,
}

/// Wait for `process` to end. Every [`TICK`] the pass's activity (from
/// `activity`) is checked for a stall, and `on_tick` runs. When it has
/// ended, `quit` is cancelled unless ffmpeg exited by itself, and
/// `watch.exited` is set and `watch.exit` woken, so the segment watch looks
/// once more.
pub async fn supervise<P, F>(process: &mut P, s: Supervision<'_>, activity: impl Fn() -> Activity, mut on_tick: impl FnMut() -> F) -> Ended
where
    P: PassProcess,
    F: Future<Output = ()>,
{
    let mut tick = tokio::time::interval(TICK);
    let mut stalls = Stall::new(activity(), now(), s.stall);
    let out = loop {
        tokio::select! {
            r = process.wait() => break Ended::from_wait(&r),
            _ = s.cancel.cancelled() => {
                process.stop().await;
                break Ended::Cancelled;
            }
            _ = s.abort.cancelled() => {
                process.stop().await;
                break Ended::Aborted;
            }
            _ = tick.tick() => {
                if stalls.stalled(activity(), now()) {
                    process.stop().await;
                    break Ended::Stalled;
                }
                on_tick().await;
            }
        }
    };
    if !matches!(out, Ended::Exited { .. }) {
        s.quit.cancel();
    }
    s.watch.exited.store(true, Ordering::SeqCst);
    s.watch.exit.notify_one();
    out
}

/// The runtime's clock, which a test can pause and advance.
fn now() -> std::time::Instant {
    tokio::time::Instant::now().into_std()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use tokio::sync::oneshot;

    /// A process that exits when told to, or when stopped.
    struct Fake {
        exit: Option<oneshot::Receiver<i32>>,
        stopped: bool,
    }

    #[cfg(unix)]
    fn status(code: i32) -> ExitStatus {
        use std::os::unix::process::ExitStatusExt;
        ExitStatus::from_raw(code << 8)
    }

    #[cfg(windows)]
    fn status(code: i32) -> ExitStatus {
        use std::os::windows::process::ExitStatusExt;
        ExitStatus::from_raw(code as u32)
    }

    impl PassProcess for Fake {
        async fn wait(&mut self) -> io::Result<ExitStatus> {
            if self.stopped {
                return Ok(status(9));
            }
            match self.exit.as_mut() {
                Some(rx) => match rx.await {
                    Ok(code) => Ok(status(code)),
                    Err(_) => std::future::pending().await,
                },
                None => std::future::pending().await,
            }
        }
        async fn stop(&mut self) {
            self.stopped = true;
        }
    }

    fn fake() -> (Fake, oneshot::Sender<i32>) {
        let (tx, rx) = oneshot::channel();
        (Fake { exit: Some(rx), stopped: false }, tx)
    }

    struct Tokens {
        cancel: CancellationToken,
        abort: CancellationToken,
        quit: CancellationToken,
        watch: PassWatch,
    }

    impl Tokens {
        fn new() -> Self {
            Self { cancel: CancellationToken::new(), abort: CancellationToken::new(), quit: CancellationToken::new(), watch: PassWatch::default() }
        }
        fn supervision(&self, stall: Duration) -> Supervision<'_> {
            Supervision { cancel: &self.cancel, abort: &self.abort, quit: &self.quit, watch: &self.watch, stall }
        }
    }

    /// ffmpeg's own exit ends the pass; `quit` stays, the watch is marked.
    #[tokio::test]
    async fn an_exit_ends_the_pass_and_keeps_the_run() {
        let t = Tokens::new();
        let (mut p, exit) = fake();
        exit.send(0).unwrap();
        let end = supervise(&mut p, t.supervision(Duration::from_secs(60)), || t.watch.activity(0), || async {}).await;
        assert_eq!(end, Ended::Exited { success: true, code: Some(0) });
        assert!(!p.stopped && !t.quit.is_cancelled());
        assert!(t.watch.exited.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_cancel_or_an_abort_stops_ffmpeg_and_quits_the_run() {
        for aborted in [false, true] {
            let t = Tokens::new();
            let (mut p, _exit) = fake();
            if aborted {
                t.abort.cancel()
            } else {
                t.cancel.cancel()
            }
            let end = supervise(&mut p, t.supervision(Duration::from_secs(60)), || t.watch.activity(0), || async {}).await;
            assert_eq!(end, if aborted { Ended::Aborted } else { Ended::Cancelled });
            assert!(p.stopped && t.quit.is_cancelled());
            assert!(t.watch.exited.load(Ordering::SeqCst));
        }
    }

    /// No activity for the stall limit stops the pass; each tick before it
    /// runs `on_tick`. Paused clock: the ticks are virtual.
    #[tokio::test(start_paused = true)]
    async fn no_activity_for_the_stall_limit_stops_the_pass() {
        let t = Tokens::new();
        let (mut p, _exit) = fake();
        let ticks = AtomicU64::new(0);
        let end = supervise(
            &mut p,
            t.supervision(Duration::from_secs(5)),
            || t.watch.activity(0),
            || {
                ticks.fetch_add(1, Ordering::Relaxed);
                async {}
            },
        )
        .await;
        assert_eq!(end, Ended::Stalled);
        assert!(p.stopped && t.quit.is_cancelled());
        assert!(ticks.load(Ordering::Relaxed) >= 1);
    }

    /// Activity keeps a pass going past the stall limit.
    #[tokio::test(start_paused = true)]
    async fn activity_keeps_the_pass_going() {
        let t = Tokens::new();
        let (mut p, exit) = fake();
        let served = AtomicU64::new(0);
        let mut exit = Some(exit);
        let end = supervise(
            &mut p,
            t.supervision(Duration::from_secs(5)),
            || t.watch.activity(served.fetch_add(1, Ordering::Relaxed)),
            || {
                // Exit after more ticks than the stall limit has seconds.
                if served.load(Ordering::Relaxed) > 20
                    && let Some(e) = exit.take()
                {
                    let _ = e.send(0);
                }
                async {}
            },
        )
        .await;
        assert_eq!(end, Ended::Exited { success: true, code: Some(0) });
        assert!(!p.stopped);
    }
}
