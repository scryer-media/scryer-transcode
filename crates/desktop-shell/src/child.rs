//! One child process, spoken to over its standard input and output.
//!
//! The child is never left behind: on Windows it is in a job that ends it
//! with this program, elsewhere it learns of this program's end from its
//! closed standard input. [`Child::end`] waits, then kills, and always reaps.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::{ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Bytes kept of the end of the child's standard error.
pub const KEPT_STDERR: usize = 8 << 10;
/// How often an end that was announced is looked for.
const END_POLL: Duration = Duration::from_millis(50);

/// What to run.
#[derive(Debug, Clone)]
pub struct Program {
    pub exe: PathBuf,
    pub args: Vec<OsString>,
    /// The folder it is started in.
    pub dir: PathBuf,
}

/// Why a child was not started.
#[derive(Debug)]
pub enum StartError {
    /// There is no program at that path.
    Missing,
    /// The system does not let this program run it.
    Denied,
    Os(io::Error),
}

impl From<io::Error> for StartError {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::NotFound => Self::Missing,
            io::ErrorKind::PermissionDenied => Self::Denied,
            _ => Self::Os(e),
        }
    }
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => f.write_str("the program is missing"),
            Self::Denied => f.write_str("the program may not be run"),
            Self::Os(e) => write!(f, "the program did not start: {e}"),
        }
    }
}

impl std::error::Error for StartError {}

/// How a child ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Code(i32),
    /// Ended from outside, or crashed: it has no code of its own.
    Signal,
    /// It did not end in the time it was given and was killed.
    Killed,
}

/// A running child, without its pipes.
#[derive(Debug)]
pub struct Child {
    process: std::process::Child,
    stderr: Option<Stderr>,
    #[cfg(windows)]
    _job: Option<job::KillOnClose>,
}

/// The child's two pipes. Closing `input` tells it that this program is done
/// with it.
#[derive(Debug)]
pub struct Pipes {
    pub input: ChildStdin,
    pub output: ChildStdout,
}

impl Child {
    pub fn start(program: &Program) -> Result<(Self, Pipes), StartError> {
        let mut command = Command::new(&program.exe);
        command.args(&program.args).current_dir(&program.dir);
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        }
        let mut process = command.spawn()?;
        // A child outside the job still runs and is still ended by `end`;
        // only one that outlives a crash of this program is then possible.
        #[cfg(windows)]
        let job = job::KillOnClose::holding(&process).ok();
        let (input, output, stderr) = (process.stdin.take(), process.stdout.take(), process.stderr.take());
        let mut child = Self {
            process,
            stderr: stderr.and_then(Stderr::keep),
            #[cfg(windows)]
            _job: job,
        };
        match (input, output) {
            (Some(input), Some(output)) => Ok((child, Pipes { input, output })),
            _ => {
                child.end(Duration::ZERO);
                Err(StartError::Os(io::Error::from(io::ErrorKind::BrokenPipe)))
            }
        }
    }

    /// Wait up to `wait` for the child to end by itself, kill it after that,
    /// and reap it. Blocks for that long.
    pub fn end(&mut self, wait: Duration) -> End {
        let until = Instant::now().checked_add(wait);
        loop {
            match self.process.try_wait() {
                Ok(Some(status)) => return status.code().map_or(End::Signal, End::Code),
                Ok(None) if until.is_none_or(|t| Instant::now() < t) => std::thread::sleep(END_POLL),
                Ok(None) | Err(_) => break,
            }
        }
        let _ = self.process.kill();
        let _ = self.process.wait();
        End::Killed
    }

    /// The last of what the child wrote to its standard error; call it after
    /// [`Self::end`].
    pub fn last_words(&mut self) -> String {
        self.stderr.take().map(Stderr::text).unwrap_or_default()
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        self.end(Duration::ZERO);
    }
}

/// Reads the child's standard error, so that it never blocks on it, and
/// keeps its end.
#[derive(Debug)]
struct Stderr {
    kept: Arc<Mutex<VecDeque<u8>>>,
    reader: JoinHandle<()>,
}

impl Stderr {
    fn keep(mut pipe: ChildStderr) -> Option<Self> {
        let kept = Arc::new(Mutex::new(VecDeque::new()));
        let to = kept.clone();
        let reader = std::thread::Builder::new().name("child-stderr".into()).spawn(move || {
            let mut buf = [0u8; 1024];
            while let Ok(n @ 1..) = pipe.read(&mut buf) {
                let mut to = to.lock().unwrap_or_else(PoisonError::into_inner);
                to.extend(buf.iter().take(n));
                let over = to.len().saturating_sub(KEPT_STDERR);
                to.drain(..over);
            }
        });
        Some(Self { kept, reader: reader.ok()? })
    }

    /// What was kept. The reader ends with the pipe; one a grandchild still
    /// holds is not waited for.
    fn text(self) -> String {
        let until = Instant::now() + Duration::from_secs(1);
        while !self.reader.is_finished() && Instant::now() < until {
            std::thread::sleep(END_POLL);
        }
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(kept.make_contiguous()).trim().to_string()
    }
}

/// How long to wait before a child that ended is started again: twice as
/// long each time, up to a bound, and from the start again after a child
/// that ran for a while.
#[derive(Debug, Clone)]
pub struct Backoff {
    first: Duration,
    most: Duration,
    steady: Duration,
    starts: u32,
}

impl Backoff {
    /// `steady` is the run after which an end counts as the first again.
    pub fn new(first: Duration, most: Duration, steady: Duration) -> Self {
        Self { first, most, steady, starts: 0 }
    }

    /// The wait after a child that ran for `ran`.
    pub fn after(&mut self, ran: Duration) -> Duration {
        if ran >= self.steady {
            self.starts = 0;
        }
        let wait = 1u32.checked_shl(self.starts).and_then(|n| self.first.checked_mul(n)).map_or(self.most, |w| w.min(self.most));
        self.starts = self.starts.saturating_add(1);
        wait
    }

    /// Ends in a row, the last included.
    pub fn count(&self) -> u32 {
        self.starts
    }

    pub fn clear(&mut self) {
        self.starts = 0;
    }
}

#[cfg(windows)]
mod job {
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::ptr;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };

    /// A job that ends the processes in it when its handle closes, which
    /// also happens when this program is killed.
    #[derive(Debug)]
    pub(super) struct KillOnClose(HANDLE);

    // SAFETY: a job handle is a number the kernel looks up; it may be used
    // and closed on any thread.
    unsafe impl Send for KillOnClose {}

    impl KillOnClose {
        pub(super) fn holding(child: &std::process::Child) -> io::Result<Self> {
            // SAFETY: both arguments may be null: no name, default security.
            let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Self(handle);
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: the class asked for takes this struct, whose size is
            // given, and `limits` outlives the call.
            let set = unsafe { SetInformationJobObject(job.0, JobObjectExtendedLimitInformation, (&raw const limits).cast(), size_of_val(&limits) as u32) };
            if set == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: both handles are open: the job by `job`, the process by
            // `child`.
            if unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle()) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }
    }

    impl Drop for KillOnClose {
        fn drop(&mut self) {
            // SAFETY: the handle is this value's own and closed once.
            unsafe { CloseHandle(self.0) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wait_doubles_to_its_bound_and_starts_again_after_a_steady_run() {
        let s = Duration::from_secs;
        let mut b = Backoff::new(s(1), s(60), s(300));
        assert_eq!([(); 8].map(|()| b.after(s(0))), [1, 2, 4, 8, 16, 32, 60, 60].map(s));
        for _ in 0..100 {
            assert_eq!(b.after(s(299)), s(60));
        }
        assert_eq!((b.after(s(300)), b.count()), (s(1), 1));
        b.clear();
        assert_eq!(b.count(), 0);
    }

    #[test]
    fn a_program_that_is_not_there_is_missing() {
        let program = Program { exe: "/nonexistent/program".into(), args: Vec::new(), dir: std::env::temp_dir() };
        assert!(matches!(Child::start(&program), Err(StartError::Missing)));
    }

    #[cfg(unix)]
    #[test]
    fn a_child_ends_by_its_code_by_its_closed_input_or_is_killed() {
        use std::io::Write;
        let sh = |script: &str| Program { exe: "/bin/sh".into(), args: vec!["-c".into(), script.into()], dir: "/".into() };
        let limit = Duration::from_secs(60);

        let (mut child, mut pipes) = Child::start(&sh("read x; echo \"$x\"; echo why >&2; exit 7")).unwrap();
        pipes.input.write_all(b"hello\n").unwrap();
        let mut said = String::new();
        pipes.output.read_to_string(&mut said).unwrap();
        assert_eq!((said.as_str(), child.end(limit), child.last_words().as_str()), ("hello\n", End::Code(7), "why"));

        let (mut child, pipes) = Child::start(&sh("cat; exit 3")).unwrap();
        drop(pipes.input);
        assert_eq!(child.end(limit), End::Code(3));

        let (mut child, _pipes) = Child::start(&sh("kill -9 $$")).unwrap();
        assert_eq!(child.end(limit), End::Signal);

        let (mut child, _pipes) = Child::start(&sh("exec cat")).unwrap();
        assert_eq!(child.end(Duration::ZERO), End::Killed);
    }

    #[cfg(unix)]
    #[test]
    fn only_the_end_of_a_long_standard_error_is_kept() {
        let script = "i=0; while [ $i -lt 2000 ]; do echo 0123456789 >&2; i=$((i+1)); done; echo last >&2";
        let program = Program { exe: "/bin/sh".into(), args: vec!["-c".into(), script.into()], dir: "/".into() };
        let (mut child, _pipes) = Child::start(&program).unwrap();
        assert_eq!(child.end(Duration::from_secs(60)), End::Code(0));
        let words = child.last_words();
        assert!(words.ends_with("last") && words.len() <= KEPT_STDERR, "{}", words.len());
    }
}
