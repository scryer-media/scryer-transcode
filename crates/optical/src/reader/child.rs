//! A reader's child process: started with typed arguments and a cleared
//! environment, never through a shell, its standard output read line by
//! line within a bound, and its whole process group killed on a stop.

use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};

use scryer_transcode_run::process::{READER_ENV, command, start};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio_util::sync::CancellationToken;

/// The longest output line a reader may write. A longer one ends the read.
pub(crate) const MAX_LINE: usize = scryer_optical_freemkv::wire::MAX_LINE;

/// How a child ended.
#[derive(Debug)]
pub(crate) enum Ran {
    /// It exited; None when its status could not be read.
    Exited(Option<ExitStatus>),
    /// It was stopped for the cancel.
    Cancelled,
    /// It did not start.
    NotStarted,
    /// It wrote a line past [`MAX_LINE`] and was stopped.
    Overlong,
}

/// A command for `program` with only the variables a reader keeps, plus
/// `env`. Standard error is discarded: outcomes come from standard output
/// and the exit only.
pub(crate) fn reader_command(program: &Path, args: &[std::ffi::OsString], env: &[(&str, PathBuf)]) -> tokio::process::Command {
    let mut c = command(program, READER_ENV);
    c.args(args);
    for (k, v) in env {
        c.env(k, v);
    }
    c.stdout(Stdio::piped()).stderr(Stdio::null());
    // Its own group, so a stop reaches anything it starts.
    #[cfg(unix)]
    c.process_group(0);
    c
}

/// Run `cmd`, handing each line of its standard output to `on_line`, until
/// it exits or `cancel` is cancelled.
pub(crate) async fn run(mut cmd: tokio::process::Command, cancel: &CancellationToken, mut on_line: impl FnMut(&str)) -> Ran {
    if cancel.is_cancelled() {
        return Ran::Cancelled;
    }
    let Ok(mut child) = start(&mut cmd) else { return Ran::NotStarted };
    let Some(stdout) = child.stdout.take() else {
        stop(&mut child).await;
        return Ran::NotStarted;
    };
    let mut out = BufReader::new(stdout);
    let mut line = Vec::new();
    loop {
        line.clear();
        let mut bounded = (&mut out).take(MAX_LINE as u64 + 1);
        let read = tokio::select! {
            _ = cancel.cancelled() => {
                stop(&mut child).await;
                return Ran::Cancelled;
            }
            read = bounded.read_until(b'\n', &mut line) => read,
        };
        match read {
            Ok(0) | Err(_) => break,
            Ok(_) if !line.ends_with(b"\n") && line.len() > MAX_LINE => {
                stop(&mut child).await;
                return Ran::Overlong;
            }
            Ok(_) => on_line(&String::from_utf8_lossy(&line)),
        }
    }
    tokio::select! {
        _ = cancel.cancelled() => {
            stop(&mut child).await;
            Ran::Cancelled
        }
        status = child.wait() => Ran::Exited(status.ok()),
    }
}

/// Kill the child's process group (the child alone where there is none)
/// and wait for it.
async fn stop(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: killpg only sends a signal. The group is the child's own:
        // it was started as the leader of a new one.
        unsafe {
            libc::killpg(pid as libc::pid_t, libc::SIGKILL);
        }
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
}
