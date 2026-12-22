//! A reader left running by a worker that was killed.
//!
//! Linux and Windows end a killed worker's children with it
//! ([`scryer_transcode_run::child`]); macOS does not, and a reader that
//! starts processes of its own can leave them on any system. So each reader
//! is recorded in its run folder while it runs ([`RECORD`]): its pid, the
//! time the system says it started, and the drive. A worker that starts
//! again reads every record its previous process left
//! ([`end_left_reader`]) before it removes the run folders. A process is
//! taken to be that reader only while it has the recorded pid, the
//! recorded start time and, on unix, belongs to this user and leads its
//! own process group; a pid the system has given another process since is
//! never touched. That reader's tree is then ended, and the drive is
//! refused while it cannot be.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The record's name inside the run folder.
pub const RECORD: &str = "reader.pid";

/// The largest record read.
const MAX_RECORD: u64 = 512;

/// How long a reader that was told to end is waited for.
const END_WAIT: Duration = Duration::from_secs(10);

/// One recorded reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub pid: u32,
    /// The system's start time of the process, in its own units.
    pub start: u64,
    pub drive: String,
}

impl Recorded {
    fn line(&self) -> String {
        format!("{} {} {}\n", self.pid, self.start, self.drive)
    }

    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split_ascii_whitespace();
        let pid = parts.next()?.parse().ok().filter(|&p| p > 1)?;
        let start = parts.next()?.parse().ok()?;
        let drive = parts.next().filter(|d| scryer_transcode_link::api::valid_id(d))?.to_owned();
        parts.next().is_none().then_some(Self { pid, start, drive })
    }

    /// Whether the recorded reader is still running.
    pub fn alive(&self) -> bool {
        started_at(self.pid) == Some(self.start)
    }
}

/// The record of a reader whose tree is written into `into`: in the run
/// folder that holds it.
pub(crate) fn record_for(into: &Path) -> Option<PathBuf> {
    into.parent().map(|run| run.join(RECORD))
}

/// Record the reader `pid` reading `drive`, at `path`. Nothing is written
/// when the system does not tell its start time: such a process could not
/// be told apart from another later.
pub fn record(path: &Path, pid: u32, drive: &str) -> io::Result<bool> {
    let Some(start) = started_at(pid) else { return Ok(false) };
    if !scryer_transcode_link::api::valid_id(drive) {
        return Ok(false);
    }
    std::fs::write(path, Recorded { pid, start, drive: drive.to_owned() }.line())?;
    Ok(true)
}

/// The record at `path`, when it is there and well formed.
pub fn read_record(path: &Path) -> Option<Recorded> {
    let mut text = String::new();
    let f = std::fs::File::open(path).ok()?;
    io::Read::read_to_string(&mut io::Read::take(f, MAX_RECORD), &mut text).ok()?;
    Recorded::parse(&text)
}

/// What a record left by an earlier process came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Left {
    /// No record, or one that is not well formed.
    None,
    /// Its reader is no longer running.
    Gone,
    /// Its reader was running and has been ended.
    Ended(Recorded),
    /// Its reader is still running: the drive is refused while it is.
    Running(Recorded),
}

/// Read the record in run folder `run` left by an earlier process of this
/// worker and end its reader if it still runs. Blocks for at most
/// [`END_WAIT`].
pub fn end_left_reader(run: &Path) -> Left {
    let Some(recorded) = read_record(&run.join(RECORD)) else { return Left::None };
    if !recorded.alive() {
        return Left::Gone;
    }
    if end(&recorded) { Left::Ended(recorded) } else { Left::Running(recorded) }
}

/// End the recorded reader's tree and wait for its first process to go.
fn end(r: &Recorded) -> bool {
    if !kill_tree(r) {
        return !r.alive();
    }
    // Not a child of this process: the system reaps it, and only its going
    // can be watched. The bound keeps a start-up from waiting without end.
    let deadline = Instant::now() + END_WAIT;
    while r.alive() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

/// The start time of process `pid`, when it runs, is this user's and leads
/// its own process group: the reader's tree is that group.
#[cfg(target_os = "macos")]
fn started_at(pid: u32) -> Option<u64> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: proc_pidinfo writes at most `size` bytes into `info`.
    let got = unsafe { libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDTBSDINFO, 0, (&mut info as *mut libc::proc_bsdinfo).cast(), size) };
    // SAFETY: getuid has no preconditions.
    let mine = info.pbi_uid == unsafe { libc::getuid() };
    (got == size && info.pbi_pid == pid && info.pbi_pgid == pid && mine && info.pbi_status != libc::SZOMB)
        .then(|| info.pbi_start_tvsec.saturating_mul(1_000_000).saturating_add(info.pbi_start_tvusec))
}

/// The start time of process `pid` in clock ticks after boot, when it
/// runs, is this user's and leads its own process group.
#[cfg(target_os = "linux")]
fn started_at(pid: u32) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    let dir = PathBuf::from(format!("/proc/{pid}"));
    // SAFETY: getuid has no preconditions.
    if std::fs::metadata(&dir).ok()?.uid() != unsafe { libc::getuid() } {
        return None;
    }
    let stat = std::fs::read_to_string(dir.join("stat")).ok()?;
    // The fields after the name, which ends at the last ')': state is the
    // 3rd field, the process group the 5th, the start time the 22nd.
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_ascii_whitespace().collect();
    let (state, group, start) = (fields.first()?, fields.get(2)?, fields.get(19)?);
    (*state != "Z" && group.parse::<u32>().ok()? == pid).then(|| start.parse().ok()).flatten()
}

/// The creation time of process `pid`, as a FILETIME, while it runs.
#[cfg(windows)]
fn started_at(pid: u32) -> Option<u64> {
    let process = windows::Process::open(pid, false)?;
    process.alive().then(|| process.created()).flatten()
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn started_at(_pid: u32) -> Option<u64> {
    None
}

/// Kill the recorded reader's process group, checked again just before.
#[cfg(unix)]
fn kill_tree(r: &Recorded) -> bool {
    if started_at(r.pid) != Some(r.start) {
        return false;
    }
    // SAFETY: killpg only sends a signal, to the group the recorded reader
    // leads, as checked just above.
    unsafe { libc::killpg(r.pid as libc::pid_t, libc::SIGKILL) == 0 }
}

/// End the recorded reader through a handle that holds the process, so a
/// pid given to another process is never what is ended.
#[cfg(windows)]
fn kill_tree(r: &Recorded) -> bool {
    let Some(process) = windows::Process::open(r.pid, true) else { return false };
    process.alive() && process.created() == Some(r.start) && process.terminate()
}

#[cfg(not(any(unix, windows)))]
fn kill_tree(_r: &Recorded) -> bool {
    false
}

#[cfg(windows)]
mod windows {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
    };

    /// A process handle, closed on drop.
    pub(super) struct Process(HANDLE);

    impl Process {
        pub(super) fn open(pid: u32, terminate: bool) -> Option<Self> {
            let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | if terminate { PROCESS_TERMINATE } else { 0 };
            // SAFETY: a plain call; the handle is checked and owned.
            let h = unsafe { OpenProcess(access, 0, pid) };
            (!h.is_null()).then_some(Self(h))
        }

        pub(super) fn alive(&self) -> bool {
            // SAFETY: a live handle opened with SYNCHRONIZE.
            unsafe { WaitForSingleObject(self.0, 0) == WAIT_TIMEOUT }
        }

        pub(super) fn created(&self) -> Option<u64> {
            let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
            let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
            // SAFETY: a live handle and four FILETIMEs to write.
            let ok = unsafe { GetProcessTimes(self.0, &mut created, &mut exited, &mut kernel, &mut user) };
            (ok != 0).then(|| (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
        }

        pub(super) fn terminate(&self) -> bool {
            // SAFETY: a live handle opened with PROCESS_TERMINATE.
            unsafe { TerminateProcess(self.0, 1) != 0 }
        }
    }

    impl Drop for Process {
        fn drop(&mut self) {
            // SAFETY: the handle is owned and closed once.
            unsafe { CloseHandle(self.0) };
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_record_reads_back_and_a_malformed_one_is_nothing() {
        let r = Recorded { pid: 4242, start: 99, drive: "sr0".into() };
        assert_eq!(Recorded::parse(&r.line()), Some(r));
        for bad in ["", "4242 99", "4242 99 sr0 extra", "x 99 sr0", "1 99 sr0", "4242 99 bad/id"] {
            assert_eq!(Recorded::parse(bad), None, "{bad:?}");
        }
    }

    /// A process group a test starts, killed whole and its leader reaped when
    /// dropped, a failing test included.
    struct Group(std::process::Child);

    impl Drop for Group {
        fn drop(&mut self) {
            // SAFETY: only signals the group this test started; its leader is
            // reaped nowhere else, so the id still names it.
            unsafe { libc::killpg(self.0.id() as libc::pid_t, libc::SIGKILL) };
            let _ = self.0.wait();
        }
    }

    /// A group leader this test starts, its record, and a pipe whose end
    /// closes when the last process of the group is gone.
    fn left_reader(tag: &str) -> (PathBuf, Group, std::fs::File) {
        use std::os::unix::process::CommandExt;
        let run = std::env::temp_dir().join(format!("scryer-txc-left-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&run);
        std::fs::create_dir_all(&run).unwrap();
        // The leader and a process it starts both hold the pipe's write end.
        let mut c = std::process::Command::new("sh");
        c.args(["-c", "sleep 600 & wait"]).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).process_group(0);
        let mut group = Group(c.spawn().unwrap());
        let out = group.0.stdout.take().unwrap();
        assert!(record(&run.join(RECORD), group.0.id(), "sr0").unwrap(), "the system tells the start time");
        (run, group, std::fs::File::from(std::os::fd::OwnedFd::from(out)))
    }

    #[test]
    fn a_reader_left_running_is_ended_with_its_tree() {
        let (run, group, mut out) = left_reader("running");
        let pid = group.0.id();
        match end_left_reader(&run) {
            Left::Ended(r) => assert_eq!((r.pid, r.drive.as_str()), (pid, "sr0")),
            other => panic!("{other:?}"),
        }
        // Every process of the group is gone: the pipe reads its end. The
        // bound is for a process left running, whose end is minutes away.
        let (ended, end) = std::sync::mpsc::channel();
        let reading = std::thread::spawn(move || ended.send(io::Read::read_to_end(&mut out, &mut Vec::new())));
        end.recv_timeout(Duration::from_secs(60)).expect("the whole group was ended").unwrap();
        reading.join().unwrap().unwrap();
        drop(group);
        let _ = std::fs::remove_dir_all(run);
    }

    #[test]
    fn a_record_whose_process_is_gone_or_another_touches_nothing() {
        let (run, group, _out) = left_reader("other");
        let recorded = read_record(&run.join(RECORD)).unwrap();
        // The same pid with another start time: a different process.
        std::fs::write(run.join(RECORD), Recorded { start: recorded.start + 1, ..recorded.clone() }.line()).unwrap();
        assert_eq!(end_left_reader(&run), Left::Gone);
        assert!(recorded.alive(), "a process the record does not name is never ended");
        // A live process of this user under another start time.
        std::fs::write(run.join(RECORD), Recorded { pid: std::process::id(), start: 1, drive: "sr0".into() }.line()).unwrap();
        assert_eq!(end_left_reader(&run), Left::Gone);
        std::fs::remove_file(run.join(RECORD)).unwrap();
        assert_eq!(end_left_reader(&run), Left::None);
        drop(group);
        let _ = std::fs::remove_dir_all(run);
    }
}
