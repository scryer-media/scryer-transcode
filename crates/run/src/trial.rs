//! Running a trial of Expert arguments ([`scryer_transcode_command::trial`]):
//! one short ffmpeg, bounded by a wall-clock limit, whose end is a
//! [`TrialEnd`]. Where the command runs and what happens to its output file
//! is the caller's.

use std::process::Stdio;
use std::time::Duration;

use scryer_transcode_command::TrialEnd;
use scryer_transcode_command::trial::TRIAL_LOG_KEEP;
use scryer_transcode_link::pass::PassWatch;

use crate::process::{self, StartError};
use crate::stderr::{LineCut, read_log, tail_from_line};

/// The longest a log line of a trial is kept.
const TRIAL_LINE: usize = 1024;
/// How long the log is read after ffmpeg has gone.
const LOG_AFTER_EXIT: Duration = Duration::from_secs(5);

/// Run `cmd` (from [`process::ffmpeg_command`], with the trial's argv and
/// folder set) to its end or until `wall` has passed. Standard output is
/// dropped and standard error read for the progress report and the log's
/// tail.
pub async fn run_trial(cmd: &mut tokio::process::Command, wall: Duration) -> TrialEnd {
    run_trial_until(cmd, wall, std::future::pending()).await.expect("only `stop` ends a trial without an end")
}

/// [`run_trial`], also ended when `stop` completes: its ffmpeg is then
/// stopped and waited for, and the result is `None`.
pub async fn run_trial_until(cmd: &mut tokio::process::Command, wall: Duration, stop: impl Future<Output = ()>) -> Option<TrialEnd> {
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = match process::start(cmd) {
        Ok(child) => child,
        Err(StartError::Spawn(e)) | Err(StartError::Tie(e)) => {
            return Some(TrialEnd::Failed { exit_code: None, log_tail: format!("could not start ffmpeg: {:?}", e.kind()) });
        }
    };
    let watch = PassWatch::default();
    let stderr = child.stderr.take();
    let reader = async {
        match stderr {
            Some(s) => read_log(s, LineCut::Split(TRIAL_LINE), &watch, |_| {}).await.1,
            None => String::new(),
        }
    };
    tokio::pin!(reader);
    let deadline = tokio::time::sleep(wall);
    tokio::pin!(deadline);
    tokio::pin!(stop);
    let mut tail: Option<String> = None;
    let mut stopped = false;
    let status = loop {
        tokio::select! {
            t = &mut reader, if tail.is_none() => tail = Some(t),
            s = child.wait() => break Some(s),
            _ = &mut deadline => break None,
            _ = &mut stop => {
                stopped = true;
                break None;
            }
        }
    };
    if status.is_none() {
        let _ = child.start_kill();
        let _ = child.wait().await;
    }
    if stopped {
        return None;
    }
    let tail = match tail {
        Some(t) => t,
        None => tokio::time::timeout(LOG_AFTER_EXIT, reader).await.unwrap_or_default(),
    };
    let tail = tail_from_line(tail.as_bytes(), TRIAL_LOG_KEEP);
    Some(match status {
        None => TrialEnd::TimedOut { log_tail: tail },
        Some(Ok(s)) if s.success() => {
            let p = watch.furthest();
            TrialEnd::Passed { frames: p.frame, out_time_us: p.out_time_us }
        }
        Some(Ok(s)) => TrialEnd::Failed { exit_code: s.code(), log_tail: tail },
        Some(Err(e)) => TrialEnd::Failed { exit_code: None, log_tail: format!("could not wait for ffmpeg: {:?}", e.kind()) },
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn shell(script: &str) -> tokio::process::Command {
        let mut c = tokio::process::Command::new("/bin/sh");
        c.args(["-c", script]);
        c
    }

    #[tokio::test]
    async fn a_trial_that_exits_zero_passes_with_its_last_report() {
        let end = run_trial(
            &mut shell("printf 'frame=12\\nout_time_us=500000\\nprogress=continue\\nframe=48\\nout_time_us=2000000\\nprogress=end\\n' >&2"),
            Duration::from_secs(60),
        )
        .await;
        assert_eq!(end, TrialEnd::Passed { frames: Some(48), out_time_us: Some(2_000_000) });
    }

    #[tokio::test]
    async fn a_failed_trial_returns_its_exit_code_and_the_end_of_its_log() {
        let end = run_trial(&mut shell("echo '[error] Unrecognized option x265-param.' >&2; exit 8"), Duration::from_secs(60)).await;
        assert_eq!(end, TrialEnd::Failed { exit_code: Some(8), log_tail: "[error] Unrecognized option x265-param.\n".into() });
    }

    #[tokio::test]
    async fn a_trial_past_its_wall_clock_limit_is_stopped() {
        // It sleeps far past any run of the test: only the limit ends it.
        let end = run_trial(&mut shell("echo '[info] started' >&2; exec sleep 600"), Duration::from_millis(1)).await;
        assert!(matches!(end, TrialEnd::TimedOut { .. }), "{end:?}");
    }

    #[tokio::test]
    async fn a_stopped_trial_is_ended_and_its_ffmpeg_waited_for() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        // The script writes its pid and then sleeps far past any run of the
        // test: only the stop ends it.
        let dir = std::env::temp_dir().join(format!("trial-stop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("pid");
        let script = format!("echo $$ > '{}'; exec sleep 600", pid_file.display());
        let run = tokio::spawn(async move {
            run_trial_until(&mut shell(&script), Duration::from_secs(600), async {
                let _ = rx.await;
            })
            .await
        });
        let pid = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                if let Ok(p) = std::fs::read_to_string(&pid_file)
                    && let Ok(p) = p.trim().parse::<i32>()
                {
                    return p;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the trial started");
        tx.send(()).unwrap();
        let end = tokio::time::timeout(Duration::from_secs(60), run).await.expect("the stop ended the trial").unwrap();
        assert_eq!(end, None);
        // Waited for: the process is gone, not left to run.
        // SAFETY: kill with signal 0 only checks that the pid exists.
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "ffmpeg still runs");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
