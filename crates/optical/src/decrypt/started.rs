//! The processes MakeMKV's library starts for itself. Its `makemkvcon`
//! lives on when the program that loaded the library is killed, and keeps
//! the drive, so the process that loads the library owns whatever that
//! starts: it is watched while units are decrypted and ended before this
//! process ends for any reason it can act on. On Linux they are known by the
//! ids of this process's own children. On Windows this process puts itself
//! in a job object, which whatever it starts is in too and which the system
//! ends with the last of its processes' handles: this one's.
//!
//! The process holds nothing else: every child it has is the library's.

/// One process, as Linux's list has it.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Process {
    pid: u32,
    parent: u32,
    /// Its start time, which tells it from a later one with its id.
    start: u64,
    /// Exited and not yet reaped.
    ended: bool,
}

/// A process from its `/proc/<pid>/stat`.
#[cfg(any(target_os = "linux", test))]
fn parse(stat: &str) -> Option<Process> {
    let (pid, rest) = stat.split_once(" (")?;
    // The name ends at the last ')': the state is the 3rd field, the parent
    // the 4th and the start time the 22nd.
    let fields: Vec<&str> = rest.rsplit_once(')')?.1.split_ascii_whitespace().collect();
    Some(Process {
        pid: pid.parse().ok()?,
        parent: fields.get(1)?.parse().ok()?,
        start: fields.get(19)?.parse().ok()?,
        ended: matches!(*fields.first()?, "Z" | "X"),
    })
}

/// The running processes among `all` that `root` started, or that they did.
#[cfg(any(target_os = "linux", test))]
fn below(root: u32, all: &[Process]) -> Vec<Process> {
    let mut family = std::collections::HashSet::from([root]);
    loop {
        let before = family.len();
        family.extend(all.iter().filter(|p| family.contains(&p.parent)).map(|p| p.pid).collect::<Vec<_>>());
        if family.len() == before {
            break;
        }
    }
    all.iter().filter(|p| p.pid != root && !p.ended && family.contains(&p.pid)).copied().collect()
}

#[cfg(target_os = "linux")]
mod linux {
    use std::io::Read;
    use std::time::{Duration, Instant};

    use super::*;

    /// How long the library's processes may take to go once killed.
    const END_WAIT: Duration = Duration::from_secs(5);

    fn process(pid: u32) -> Option<Process> {
        parse(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
    }

    /// Those the library started that run now.
    fn started() -> Vec<Process> {
        let all: Vec<Process> =
            std::fs::read_dir("/proc").into_iter().flatten().filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok()).filter_map(process).collect();
        below(std::process::id(), &all)
    }

    /// Take responsibility for what the library will start, before it is
    /// loaded: a process whose own parent ended becomes this one's child,
    /// and this process ends them all once its standard input closes, which
    /// the worker holds and which closes with it.
    pub(crate) fn own() -> bool {
        // SAFETY: prctl with these options takes and changes only this
        // process's own attributes.
        let set = unsafe {
            // The worker's end is told by the pipe instead: killed outright
            // this process could end nothing.
            libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) == 0 && libc::prctl(libc::PR_SET_PDEATHSIG, 0, 0, 0, 0) == 0
        };
        set && std::thread::Builder::new()
            .name("worker-gone".into())
            .spawn(|| {
                let mut nothing = [0; 64];
                let mut input = std::io::stdin().lock();
                loop {
                    match input.read(&mut nothing) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
                end();
                // The library may be in a call that never returns, so this
                // process ends without running anything of the library's.
                // SAFETY: _exit has no preconditions and does not return.
                unsafe { libc::_exit(1) }
            })
            .is_ok()
    }

    /// Kill everything the library started and wait until it is gone, for
    /// at most [`END_WAIT`].
    pub(crate) fn end() {
        let deadline = Instant::now() + END_WAIT;
        loop {
            let left = started();
            if left.is_empty() || Instant::now() >= deadline {
                return;
            }
            for p in left {
                // Checked again just before: still that process.
                if process(p.pid).is_some_and(|now| now.start == p.start && !now.ended) {
                    // SAFETY: only sends a signal, to a process this one or
                    // its children started and that ran just above.
                    unsafe { libc::kill(p.pid as libc::pid_t, libc::SIGKILL) };
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// What the library had started once it was open.
    pub(crate) struct Watch(Vec<Process>);

    impl Watch {
        pub(crate) fn begin() -> Self {
            Self(started())
        }

        /// Whether all of it still runs. False when there was nothing: then
        /// its end could not be seen.
        pub(crate) fn alive(&self) -> bool {
            !self.0.is_empty() && self.0.iter().all(|p| process(p.pid).is_some_and(|now| now.start == p.start && !now.ended))
        }
    }
}

#[cfg(all(windows, target_pointer_width = "64"))]
mod windows {
    use std::io::Read;
    use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle};
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
    use windows_sys::Win32::System::Console::{STD_INPUT_HANDLE, SetStdHandle};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
    };

    /// How long the library's processes may take to go once killed.
    const END_WAIT: Duration = Duration::from_secs(5);

    /// The most processes of the job that are listed. The library starts
    /// one or two; with more than these none is seen, and nothing it
    /// decrypts is taken.
    const MOST: usize = 1023;

    /// The job this process and all it starts are in. Never closed: that
    /// would end this process. The system closes it when the process ends.
    static JOB: OnceLock<OwnedHandle> = OnceLock::new();

    /// A new job whose processes end when its handle is closed.
    fn kill_on_close() -> Option<OwnedHandle> {
        // SAFETY: no security attributes, so the handle is not inherited,
        // and no name.
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return None;
        }
        // SAFETY: a handle just made, checked and owned by nothing else.
        let job = unsafe { OwnedHandle::from_raw_handle(job) };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: a live job handle, and the structure this class takes with
        // its size.
        let set = unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        (set != 0).then_some(job)
    }

    /// The process `pid` when it is one of `job`'s and runs. While the
    /// handle is open its id is not given to another.
    fn process(job: &OwnedHandle, pid: u32) -> Option<OwnedHandle> {
        // SAFETY: plain values; the handle is checked and owned.
        let process = unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return None;
        }
        // SAFETY: a handle just opened, checked and owned by nothing else.
        let process = unsafe { OwnedHandle::from_raw_handle(process) };
        let mut inside = 0;
        // SAFETY: two live handles and a place for the answer.
        let asked = unsafe { IsProcessInJob(process.as_raw_handle(), job.as_raw_handle(), &mut inside) };
        (asked != 0 && inside != 0 && runs(&process)).then_some(process)
    }

    fn runs(process: &OwnedHandle) -> bool {
        // SAFETY: a live handle opened to be waited for; it is only asked.
        unsafe { WaitForSingleObject(process.as_raw_handle(), 0) == WAIT_TIMEOUT }
    }

    /// Those the library started that run now.
    fn started() -> Vec<OwnedHandle> {
        let Some(job) = JOB.get() else { return Vec::new() };
        // A JOBOBJECT_BASIC_PROCESS_ID_LIST: two 32-bit counts, of which the
        // second is of the ids listed, and the ids, each as wide as a
        // pointer.
        let mut list = [0u64; MOST + 1];
        // SAFETY: a live job handle and a buffer of the stated size, aligned
        // as the structure is; the length returned is not asked for.
        let asked = unsafe {
            QueryInformationJobObject(
                job.as_raw_handle(),
                JobObjectBasicProcessIdList,
                list.as_mut_ptr().cast(),
                std::mem::size_of_val(&list) as u32,
                std::ptr::null_mut(),
            )
        };
        if asked == 0 {
            return Vec::new();
        }
        let [counts, ids @ ..] = &list;
        // Windows is little-endian: the second count is the high half.
        let listed = usize::try_from(counts >> 32).unwrap_or(usize::MAX);
        let ids = ids.iter().take(listed).filter_map(|&id| u32::try_from(id).ok());
        ids.filter(|&id| id != std::process::id()).filter_map(|id| process(job, id)).collect()
    }

    /// Take responsibility for what the library will start, before it is
    /// loaded: it is in this process's job, and this process ends it all
    /// once its standard input closes, which the worker holds and which
    /// closes with it.
    pub(crate) fn own() -> bool {
        let Some(job) = kill_on_close() else { return false };
        // Kept before this process is in it, so it is never closed after.
        let job = JOB.get_or_init(|| job);
        // SAFETY: a live job handle and this process's own.
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), GetCurrentProcess()) } == 0 {
            return false;
        }
        // The pipe is read for as long as this process runs, and until that
        // read ends any other question about it waits too. So neither the
        // library nor what it starts may find it as its standard input.
        let Ok(input) = std::io::stdin().as_handle().try_clone_to_owned() else { return false };
        // SAFETY: only takes this process's standard input away; nothing
        // here reads it by that name after.
        if unsafe { SetStdHandle(STD_INPUT_HANDLE, std::ptr::null_mut()) } == 0 {
            return false;
        }
        std::thread::Builder::new()
            .name("worker-gone".into())
            .spawn(move || {
                let mut nothing = [0; 64];
                let mut input = std::fs::File::from(input);
                loop {
                    match input.read(&mut nothing) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
                end();
                // The library may be in a call that never returns, so this
                // process ends without running anything of the library's.
                // SAFETY: ends only this process.
                unsafe { TerminateProcess(GetCurrentProcess(), 1) };
            })
            .is_ok()
    }

    /// Kill everything the library started and wait until it is gone, for
    /// at most [`END_WAIT`]. What is left then ends with this process.
    pub(crate) fn end() {
        let deadline = Instant::now() + END_WAIT;
        loop {
            let left = started();
            if left.is_empty() || Instant::now() >= deadline {
                return;
            }
            for process in left {
                // SAFETY: a live handle, opened to be ended, of a process in
                // this one's job, which only what it started is in.
                unsafe { TerminateProcess(process.as_raw_handle(), 1) };
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// What the library had started once it was open.
    pub(crate) struct Watch(Vec<OwnedHandle>);

    impl Watch {
        pub(crate) fn begin() -> Self {
            Self(started())
        }

        /// Whether all of it still runs. False when there was nothing: then
        /// its end could not be seen.
        pub(crate) fn alive(&self) -> bool {
            !self.0.is_empty() && self.0.iter().all(runs)
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) use linux::*;
#[cfg(all(windows, target_pointer_width = "64"))]
pub(crate) use windows::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_is_read_from_its_stat_whatever_its_name_is() {
        let between = "0 ".repeat(17);
        let stat = |name: &str, state: &str| format!("42 ({name}) {state} 7 {between}991 4096");
        let expected = Process { pid: 42, parent: 7, start: 991, ended: false };
        assert_eq!(parse(&stat("reader", "S")), Some(expected));
        assert_eq!(parse(&stat("a) Z 1 (b", "R")), Some(expected));
        assert_eq!(parse(&stat("reader", "Z")), Some(Process { ended: true, ..expected }));
        for bad in ["", "42 (reader", "42 (reader) S", "x (reader) S 7"] {
            assert_eq!(parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn only_the_running_processes_below_the_root_are_its_own() {
        let p = |pid, parent, ended| Process { pid, parent, start: 1, ended };
        // 12 was started by 11, which has ended and is not reaped.
        let all = [p(1, 0, false), p(12, 11, false), p(10, 1, false), p(11, 10, true), p(20, 1, false), p(21, 20, false), p(13, 10, false)];
        assert_eq!(below(10, &all).iter().map(|p| p.pid).collect::<Vec<_>>(), [12, 13]);
        assert_eq!(below(13, &all), []);
    }
}
