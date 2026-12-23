//! A reader's child process: started with typed arguments and a cleared
//! environment, never through a shell, its standard output read line by
//! line within a bound, the end of its standard error kept for the log, and
//! its whole process tree killed on a stop, when it exits and when the run
//! is dropped. While it runs it is recorded in
//! its run folder ([`super::leftover`]), so a worker started again after
//! this one was killed can end it.

use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use scryer_transcode_run::child::{Tree, own_tree, tree};
use scryer_transcode_run::process::{READER_ENV, command, start};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio_util::sync::CancellationToken;

/// The longest output line a reader may write. A longer one ends the read.
pub(crate) const MAX_LINE: usize = scryer_optical_freemkv::wire::MAX_LINE;

/// The most of a reader's standard error kept: its last bytes.
pub(crate) const MAX_SAID: usize = 4096;

/// How long, once a reader's tree is gone, its standard error may take to
/// close. Only a process that left the tree holds it longer; what was read
/// by then is dropped rather than wait on it.
const SAID_CLOSES: Duration = Duration::from_secs(5);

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
/// `env`. Standard error is kept only for people to read: outcomes come
/// from standard output and the exit only. With `parent_pipe`, its standard input is a pipe
/// this process holds until the child is reaped, for a reader that ends
/// itself when the pipe closes because this process is gone.
pub(crate) fn reader_command(program: &Path, args: &[std::ffi::OsString], env: &[(&str, PathBuf)], parent_pipe: bool) -> tokio::process::Command {
    let mut c = command(program, READER_ENV);
    c.args(args);
    for (k, v) in env {
        c.env(k, v);
    }
    c.stdout(Stdio::piped()).stderr(Stdio::piped());
    if parent_pipe {
        c.stdin(Stdio::piped());
    }
    // Its own tree, so a stop reaches anything it starts.
    own_tree(&mut c);
    c
}

/// Where a run is recorded while its child runs, and the drive it reads.
pub(crate) struct Recording {
    pub(crate) record: PathBuf,
    pub(crate) drive: String,
}

impl Recording {
    /// The record for a reader writing its tree into `into`, of `drive`.
    pub(crate) fn of(into: &Path, drive: &str) -> Option<Self> {
        super::leftover::record_for(into).map(|record| Self { record, drive: drive.to_owned() })
    }
}

/// The record of a running child, removed when the child is reaped.
struct Recorded(Option<PathBuf>);

impl Drop for Recorded {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Run `cmd`, handing each line of its standard output to `on_line`, until
/// it exits or `cancel` is cancelled; how it ended, and the last
/// [`MAX_SAID`] bytes of its standard error. A child that cannot be
/// recorded in `recording` is not run.
pub(crate) async fn run(cmd: tokio::process::Command, recording: Option<Recording>, cancel: &CancellationToken, on_line: impl FnMut(&str)) -> (Ran, String) {
    run_asked_to_end(cmd, recording, None, cancel, on_line).await
}

/// [`run`] for a child that ends itself, and what may have left its tree,
/// when its standard input closes: on a stop that is closed first, and the
/// tree is killed once the child has exited or `within` has passed.
pub(crate) async fn run_asked_to_end(
    cmd: tokio::process::Command,
    recording: Option<Recording>,
    within: Option<Duration>,
    cancel: &CancellationToken,
    on_line: impl FnMut(&str),
) -> (Ran, String) {
    let mut said = None;
    let ran = supervise(cmd, recording, within, cancel, on_line, &mut said).await;
    let said = match said {
        // Its tree is gone, so the pipe has closed or soon will.
        Some(mut task) => match tokio::time::timeout(SAID_CLOSES, &mut task).await {
            Ok(said) => said.unwrap_or_default(),
            Err(_) => {
                task.abort();
                String::new()
            }
        },
        None => String::new(),
    };
    (ran, said)
}

async fn supervise(
    mut cmd: tokio::process::Command,
    recording: Option<Recording>,
    within: Option<Duration>,
    cancel: &CancellationToken,
    mut on_line: impl FnMut(&str),
    said: &mut Option<tokio::task::JoinHandle<String>>,
) -> Ran {
    if cancel.is_cancelled() {
        return Ran::Cancelled;
    }
    let Ok(mut child) = start(&mut cmd) else { return Ran::NotStarted };
    // Declared after the child, so dropped first: the tree is killed while
    // the child is not yet reaped.
    let Ok(mut tree) = tree(&child) else {
        let _ = child.start_kill();
        let _ = child.wait().await;
        return Ran::NotStarted;
    };
    // Dropped after the child is reaped: the record outlives the process.
    let mut recorded = Recorded(None);
    if let (Some(r), Some(pid)) = (recording, child.id()) {
        match super::leftover::record(&r.record, pid, &r.drive) {
            Ok(true) => recorded.0 = Some(r.record),
            Ok(false) => {}
            Err(_) => {
                stop(&mut child, &mut tree).await;
                return Ran::NotStarted;
            }
        }
    }
    // Held until the child is reaped; it closes when this process goes.
    let mut parent_pipe = child.stdin.take();
    if let Some(stderr) = child.stderr.take() {
        *said = Some(tokio::spawn(tail(stderr)));
    }
    let Some(stdout) = child.stdout.take() else {
        stop(&mut child, &mut tree).await;
        return Ran::NotStarted;
    };
    let mut out = BufReader::new(stdout);
    let mut line = Vec::new();
    loop {
        line.clear();
        let mut bounded = (&mut out).take(MAX_LINE as u64 + 1);
        let read = tokio::select! {
            _ = cancel.cancelled() => {
                ask_to_end(&mut parent_pipe, &tree, within).await;
                stop(&mut child, &mut tree).await;
                return Ran::Cancelled;
            }
            read = bounded.read_until(b'\n', &mut line) => read,
        };
        match read {
            Ok(0) | Err(_) => break,
            Ok(_) if !line.ends_with(b"\n") && line.len() > MAX_LINE => {
                stop(&mut child, &mut tree).await;
                return Ran::Overlong;
            }
            Ok(_) => on_line(&String::from_utf8_lossy(&line)),
        }
    }
    // Once the child has exited, whatever it started is ended with its
    // tree before the child is reaped.
    tokio::select! {
        _ = cancel.cancelled() => {
            ask_to_end(&mut parent_pipe, &tree, within).await;
            stop(&mut child, &mut tree).await;
            return Ran::Cancelled;
        }
        () = tree.exited() => {}
    }
    tree.kill();
    let status = child.wait().await;
    tree.reaped();
    Ran::Exited(status.ok())
}

/// The last [`MAX_SAID`] bytes of `input`, read to its end so a reader
/// never blocks on its standard error.
async fn tail(mut input: impl tokio::io::AsyncRead + Unpin) -> String {
    let (mut kept, mut buffer) = (Vec::new(), [0u8; 4096]);
    loop {
        match input.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                kept.extend_from_slice(&buffer[..n]);
                if kept.len() > 2 * MAX_SAID {
                    kept.drain(..kept.len() - MAX_SAID);
                }
            }
        }
    }
    if kept.len() > MAX_SAID {
        kept.drain(..kept.len() - MAX_SAID);
    }
    String::from_utf8_lossy(&kept).into_owned()
}

/// Close the child's standard input and wait up to `within` for it to exit.
async fn ask_to_end(parent_pipe: &mut Option<tokio::process::ChildStdin>, tree: &Tree, within: Option<Duration>) {
    if let Some(within) = within {
        drop(parent_pipe.take());
        let _ = tokio::time::timeout(within, tree.exited()).await;
    }
}

/// Kill the child's whole tree and wait for the child.
async fn stop(child: &mut tokio::process::Child, tree: &mut Tree) {
    tree.kill();
    let _ = child.start_kill();
    let _ = child.wait().await;
    tree.reaped();
}
