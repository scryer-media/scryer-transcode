//! Waiting for a pass's ffmpeg to end, and stopping it when it should.

use std::io;
use std::process::ExitStatus;
use std::sync::atomic::Ordering;
use std::time::Duration;

use scryer_transcode_link::pass::{Activity, Ended, PassWatch, Stall};
use tokio_util::sync::CancellationToken;

/// How often a running pass is looked at for a stall.
pub const TICK: Duration = Duration::from_secs(1);

/// How long [`supervise`] waits for a stopped ffmpeg to end. An ffmpeg
/// blocked in the kernel (a read from a share that went away) does not end
/// on a kill; the pass ends anyway and the caller holds the process.
pub const STOP_WAIT: Duration = Duration::from_secs(30);

/// A running ffmpeg, wherever it runs.
pub trait PassProcess {
    /// Wait for it to exit. Cancel-safe: dropping the future and calling
    /// again waits for the same exit.
    fn wait(&mut self) -> impl Future<Output = io::Result<ExitStatus>> + Send;
    /// Stop it, and return once it is gone. Cancel-safe: the supervisor
    /// stops waiting after its stop bound and drops this future.
    fn stop(&mut self) -> impl Future<Output = ()> + Send;
}

impl PassProcess for tokio::process::Child {
    fn wait(&mut self) -> impl Future<Output = io::Result<ExitStatus>> + Send {
        tokio::process::Child::wait(self)
    }
    async fn stop(&mut self) {
        let _ = self.start_kill();
        let _ = tokio::process::Child::wait(self).await;
    }
}

/// Work of a pass that is not a child process: a read on a blocking thread
/// (a drive's navigation files) or a task (a disc reader that runs its own
/// child), supervised like a child. Its stop cancels the token the work
/// was given and waits for it to end; work blocked in the kernel does not
/// see that, so a stop that times out leaves it [`Supervised::lingering`],
/// and the caller holds it ([`Work::into_ended`]) until it ends.
pub struct Work<T> {
    task: tokio::task::JoinHandle<T>,
    stop: CancellationToken,
    output: Option<Result<T, tokio::task::JoinError>>,
}

impl<T: Send + 'static> Work<T> {
    /// Run `work` on a blocking thread. It looks at the token between steps.
    pub fn blocking(work: impl FnOnce(&CancellationToken) -> T + Send + 'static) -> Self {
        let stop = CancellationToken::new();
        let token = stop.clone();
        Self { task: tokio::task::spawn_blocking(move || work(&token)), stop, output: None }
    }

    /// Run `work` as a task. It ends soon after the token is cancelled.
    pub fn task<F: Future<Output = T> + Send + 'static>(work: impl FnOnce(CancellationToken) -> F) -> Self {
        let stop = CancellationToken::new();
        Self { task: tokio::spawn(work(stop.clone())), stop, output: None }
    }

    /// What the work returned, once a wait has seen it end. None before
    /// that, or when it panicked.
    pub fn output(&mut self) -> Option<T> {
        match self.output.take()? {
            Ok(t) => Some(t),
            Err(e) => {
                self.output = Some(Err(e));
                None
            }
        }
    }

    /// The end of work that did not stop in time, for the caller to hold
    /// its resource until then.
    pub fn into_ended(self) -> impl Future<Output = ()> + Send + 'static {
        let Self { task, output, .. } = self;
        async move {
            if output.is_none() {
                let _ = task.await;
            }
        }
    }
}

impl<T: Send + 'static> PassProcess for Work<T> {
    /// Ends like a child that exited 0 when the work returned, whatever it
    /// returned ([`Work::output`]), and as a failed wait when it panicked.
    async fn wait(&mut self) -> io::Result<ExitStatus> {
        if self.output.is_none() {
            self.output = Some((&mut self.task).await);
        }
        match &self.output {
            Some(Ok(_)) => Ok(ExitStatus::default()),
            _ => Err(io::Error::other("the work panicked")),
        }
    }

    async fn stop(&mut self) {
        self.stop.cancel();
        let _ = self.wait().await;
    }
}

/// How a supervised pass ended, and whether its ffmpeg is still there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Supervised {
    pub ended: Ended,
    /// It was stopped and did not end within the stop bound. The caller
    /// holds the process, and runs nothing else in its place, until it
    /// ends.
    pub lingering: bool,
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
    /// The bound in place of `stall` until the first counter first rises
    /// ([`Stall::warming_up`]).
    pub warmup: Option<Duration>,
}

/// [`supervise_within`] with the [`STOP_WAIT`] bound, for a caller whose
/// [`PassProcess::stop`] bounds itself.
pub async fn supervise<P, F>(process: &mut P, s: Supervision<'_>, activity: impl Fn() -> Activity, on_tick: impl FnMut() -> F) -> Ended
where
    P: PassProcess,
    F: Future<Output = ()>,
{
    supervise_within(process, s, STOP_WAIT, activity, on_tick).await.ended
}

/// Wait for `process` to end. Every [`TICK`] the pass's activity (from
/// `activity`) is checked for a stall, and `on_tick` runs. A stop waits at
/// most `stop_wait` for the process to end; one that does not is
/// [`Supervised::lingering`]. When the pass has ended, `quit` is cancelled
/// unless ffmpeg exited by itself, and `watch.exited` is set and
/// `watch.exit` woken, so the segment watch looks once more.
pub async fn supervise_within<P, F>(
    process: &mut P,
    s: Supervision<'_>,
    stop_wait: Duration,
    activity: impl Fn() -> Activity,
    mut on_tick: impl FnMut() -> F,
) -> Supervised
where
    P: PassProcess,
    F: Future<Output = ()>,
{
    let mut tick = tokio::time::interval(TICK);
    let mut stalls = Stall::new(activity(), now(), s.stall).warming_up(s.warmup);
    let (ended, stopped) = loop {
        tokio::select! {
            r = process.wait() => break (Ended::from_wait(&r), true),
            _ = s.cancel.cancelled() => break (Ended::Cancelled, stop(process, stop_wait).await),
            _ = s.abort.cancelled() => break (Ended::Aborted, stop(process, stop_wait).await),
            _ = tick.tick() => {
                if stalls.stalled(activity(), now()) {
                    break (Ended::Stalled, stop(process, stop_wait).await);
                }
                on_tick().await;
            }
        }
    };
    if !matches!(ended, Ended::Exited { .. }) {
        s.quit.cancel();
    }
    s.watch.exited.store(true, Ordering::SeqCst);
    s.watch.exit.notify_one();
    Supervised { ended, lingering: !stopped }
}

/// Stop `process`; true when it ended within `wait`.
async fn stop<P: PassProcess>(process: &mut P, wait: Duration) -> bool {
    tokio::time::timeout(wait, process.stop()).await.is_ok()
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
        /// A kill that does not end it: `stop` never returns.
        unkillable: bool,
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
            if self.unkillable {
                std::future::pending::<()>().await;
            }
        }
    }

    fn fake() -> (Fake, oneshot::Sender<i32>) {
        let (tx, rx) = oneshot::channel();
        (Fake { exit: Some(rx), stopped: false, unkillable: false }, tx)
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
            Supervision { cancel: &self.cancel, abort: &self.abort, quit: &self.quit, watch: &self.watch, stall, warmup: None }
        }
    }

    /// Work that returns ends like an exit, with its output; work that does
    /// not look at its stop lingers and is held until it ends.
    #[tokio::test]
    async fn work_is_supervised_like_a_child() {
        let t = Tokens::new();
        let mut done = Work::blocking(|_| 7);
        let end = supervise(&mut done, t.supervision(Duration::from_secs(60)), || t.watch.activity(0), || async {}).await;
        assert_eq!(end, Ended::Exited { success: true, code: Some(0) });
        assert_eq!(done.output(), Some(7));

        let t = Tokens::new();
        let mut stops = Work::task(|stop| async move {
            stop.cancelled().await;
            "stopped"
        });
        t.cancel.cancel();
        let s = supervise_within(&mut stops, t.supervision(Duration::from_secs(60)), Duration::from_secs(60), || t.watch.activity(0), || async {}).await;
        assert_eq!(s, Supervised { ended: Ended::Cancelled, lingering: false });
        assert_eq!(stops.output(), Some("stopped"));

        let t = Tokens::new();
        let (release, held) = oneshot::channel::<()>();
        let mut stuck = Work::task(|_| async move {
            let _ = held.await;
        });
        t.cancel.cancel();
        let s = supervise_within(&mut stuck, t.supervision(Duration::from_secs(60)), Duration::ZERO, || t.watch.activity(0), || async {}).await;
        assert!(s.lingering);
        let ended = stuck.into_ended();
        release.send(()).unwrap();
        ended.await;

        let t = Tokens::new();
        let mut panics = Work::blocking(|_| -> u8 { panic!("work") });
        let end = supervise(&mut panics, t.supervision(Duration::from_secs(60)), || t.watch.activity(0), || async {}).await;
        assert_eq!(end, Ended::WaitFailed(io::ErrorKind::Other));
        assert_eq!(panics.output(), None);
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

    /// A stop that does not end ffmpeg ends the pass after the stop bound,
    /// as it would have ended, and says ffmpeg is still there. Paused
    /// clock: the bound passes virtually.
    #[tokio::test(start_paused = true)]
    async fn a_stop_that_does_not_end_ffmpeg_ends_the_pass_after_the_bound() {
        for (cancelled, stall) in [(true, Duration::from_secs(60)), (false, Duration::from_secs(5))] {
            let t = Tokens::new();
            let (mut p, _exit) = fake();
            p.unkillable = true;
            if cancelled {
                t.cancel.cancel();
            }
            let out = supervise_within(&mut p, t.supervision(stall), Duration::from_secs(30), || t.watch.activity(0), || async {}).await;
            let ended = if cancelled { Ended::Cancelled } else { Ended::Stalled };
            assert_eq!(out, Supervised { ended, lingering: true });
            assert!(p.stopped && t.quit.is_cancelled());
            assert!(t.watch.exited.load(Ordering::SeqCst));
        }
    }

    /// A stop that ends ffmpeg in time is not lingering.
    #[tokio::test]
    async fn a_stop_that_ends_ffmpeg_is_not_lingering() {
        let t = Tokens::new();
        let (mut p, _exit) = fake();
        t.abort.cancel();
        let out = supervise_within(&mut p, t.supervision(Duration::from_secs(60)), Duration::from_secs(30), || t.watch.activity(0), || async {}).await;
        assert_eq!(out, Supervised { ended: Ended::Aborted, lingering: false });
    }

    /// A real child that is stopped ends within the bound.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stopped_child_ends() {
        let t = Tokens::new();
        let mut child = tokio::process::Command::new("sleep").arg("600").kill_on_drop(true).spawn().unwrap();
        t.cancel.cancel();
        let out = supervise_within(&mut child, t.supervision(Duration::from_secs(60)), STOP_WAIT, || t.watch.activity(0), || async {}).await;
        assert_eq!(out, Supervised { ended: Ended::Cancelled, lingering: false });
        assert!(child.try_wait().unwrap().is_some());
    }
}
