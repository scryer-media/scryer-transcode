//! ffmpeg does not outlive the process that started it.
//!
//! A parent that stops normally kills its children (`kill_on_drop`). One that
//! is killed outright (SIGKILL, a crash, Task Manager) runs no code, so the
//! OS has to do it:
//!
//! - Linux: the child asks for SIGKILL when its parent goes
//!   (`PR_SET_PDEATHSIG`), set between fork and exec. The signal follows the
//!   *thread* that forked, so children are spawned from long-lived runtime
//!   threads (an async task), never from a blocking-pool thread that can be
//!   retired while the child runs.
//! - Windows: every child is put in one job object the parent holds open,
//!   with kill-on-close. The kernel closes the handle when the parent dies,
//!   ending every process in the job.
//! - macOS has neither, and each caller says what bounds an ffmpeg left
//!   behind there (the worker: its source goes with the worker's loopback
//!   listener, and a run folder is never reused).
//!
//! A child that starts children of its own (a disc reader) is also stopped
//! as a whole tree ([`Tree`]): its process group on unix, a job object of
//! its own on Windows.

/// Set up `cmd` so the child dies with this process where the OS allows it
/// before the child runs (Linux). Call [`after_spawn`] on the child too.
pub fn tie_to_parent(cmd: &mut tokio::process::Command) {
    #[cfg(target_os = "linux")]
    {
        let parent = std::process::id() as libc::pid_t;
        // SAFETY: prctl and getppid are async-signal-safe and touch only the
        // child.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // The parent may have died before the prctl took effect.
                if libc::getppid() != parent {
                    return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = cmd;
}

/// Tie a started child to this process where that happens after the start
/// (Windows: the kill-on-close job object). An error means the child is not
/// tied; the caller decides whether to go on.
pub fn after_spawn(child: &tokio::process::Child) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        let Some(h) = child.raw_handle() else { return Ok(()) };
        windows_job::assign(h)
    }
    #[cfg(not(windows))]
    {
        let _ = child;
        Ok(())
    }
}

/// Start `cmd`'s child as the root of its own process tree, so
/// [`Tree::kill`] reaches everything it starts (unix: a new process group).
/// Call [`tree`] on the started child.
pub fn own_tree(cmd: &mut tokio::process::Command) {
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(not(unix))]
    let _ = cmd;
}

/// A started child's whole process tree, stopped as one. Dropping it ends
/// whatever of the tree is left.
///
/// - unix: the child's process group, from [`own_tree`], killed on drop
///   until [`Tree::reaped`]: the group's id is the child's pid, which the
///   system may give another process once the child is reaped.
/// - Windows: a job object of its own with kill-on-close, nested in the one
///   that ties every child to this process. Dropping it closes the job.
#[derive(Debug)]
pub struct Tree {
    #[cfg(unix)]
    group: Option<u32>,
    #[cfg(windows)]
    job: windows_job::Job,
}

/// The tree of `child`, started from a command given [`own_tree`]. An error
/// means the tree could not be held; the caller stops the child.
pub fn tree(child: &tokio::process::Child) -> std::io::Result<Tree> {
    #[cfg(unix)]
    {
        Ok(Tree { group: child.id() })
    }
    #[cfg(windows)]
    {
        let job = windows_job::Job::new()?;
        if let Some(h) = child.raw_handle() {
            job.assign(h)?;
        }
        Ok(Tree { job })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = child;
        Ok(Tree {})
    }
}

impl Tree {
    /// Kill every process of the tree. The caller still waits for its child.
    pub fn kill(&self) {
        #[cfg(unix)]
        if let Some(group) = self.group {
            // SAFETY: killpg only sends a signal. The group is the child's
            // own: it was started as the leader of a new one, and is not
            // reaped yet (see [`Tree::reaped`]).
            unsafe {
                libc::killpg(group as libc::pid_t, libc::SIGKILL);
            }
        }
        #[cfg(windows)]
        self.job.terminate();
    }

    /// Wait until the child has exited, without reaping it, so the rest of
    /// its tree can still be killed by the group's id (unix: `waitid` with
    /// `WNOWAIT`). Returns at once elsewhere, where the tree is a job.
    pub async fn exited(&self) {
        #[cfg(unix)]
        if let Some(group) = self.group {
            let _ = tokio::task::spawn_blocking(move || {
                // SAFETY: waitid writes only the zeroed siginfo it is
                // given; WNOWAIT leaves the child to be reaped by its
                // owner.
                unsafe {
                    let mut info: libc::siginfo_t = std::mem::zeroed();
                    while libc::waitid(libc::P_PID, group as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT) != 0 {
                        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                            break;
                        }
                    }
                }
            })
            .await;
        }
    }

    /// The child has been reaped: its pid, and with it the group's id, may
    /// now belong to another process, so nothing is killed by it again.
    pub fn reaped(&mut self) {
        #[cfg(unix)]
        {
            self.group = None;
        }
    }
}

#[cfg(unix)]
impl Drop for Tree {
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(windows)]
mod windows_job {
    use std::io;
    use std::sync::OnceLock;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
    };

    /// The job handle, as an integer so it can live in a static. Never
    /// closed: the kernel closes it when this process ends.
    static JOB: OnceLock<Result<usize, i32>> = OnceLock::new();

    fn job() -> io::Result<HANDLE> {
        let r = JOB.get_or_init(|| kill_on_close().map(|h| h as usize).map_err(|e| e.raw_os_error().unwrap_or(0)));
        match r {
            Ok(h) => Ok(*h as HANDLE),
            Err(code) => Err(io::Error::from_raw_os_error(*code)),
        }
    }

    pub fn assign(child: std::os::windows::io::RawHandle) -> io::Result<()> {
        let job = job()?;
        // SAFETY: `job` is a live job handle and `child` a live process
        // handle owned by the caller's Child.
        if unsafe { AssignProcessToJobObject(job, child as HANDLE) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// A new kill-on-close job.
    fn kill_on_close() -> io::Result<HANDLE> {
        // SAFETY: plain Win32 calls with valid pointers; the limit structure
        // is zeroed and sized as the API requires. A handle is closed on
        // failure.
        unsafe {
            let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if h.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                h,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                let e = io::Error::last_os_error();
                CloseHandle(h);
                return Err(e);
            }
            Ok(h)
        }
    }

    /// One child's tree: a kill-on-close job of its own, closed on drop.
    #[derive(Debug)]
    pub struct Job(usize);

    impl Job {
        pub fn new() -> io::Result<Self> {
            kill_on_close().map(|h| Job(h as usize))
        }

        /// Put `child` in this job, nested in the one shared by every child
        /// ([`assign`] runs first, at the start).
        pub fn assign(&self, child: std::os::windows::io::RawHandle) -> io::Result<()> {
            // SAFETY: the job handle is live until drop; `child` is a live
            // process handle owned by the caller's Child.
            if unsafe { AssignProcessToJobObject(self.0 as HANDLE, child as HANDLE) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub fn terminate(&self) {
            // SAFETY: the job handle is live until drop.
            unsafe {
                TerminateJobObject(self.0 as HANDLE, 1);
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle is owned and closed once.
            unsafe {
                CloseHandle(self.0 as HANDLE);
            }
        }
    }
}

#[cfg(all(test, any(target_os = "linux", windows)))]
mod tests {
    use std::io::BufRead;
    use std::time::{Duration, Instant};

    const HELPER_ENV: &str = "SCRYER_TX_TIE_HELPER";

    /// Run only as the helper process of the test below: start a tied
    /// long-running child, print its pid, then wait to be killed.
    #[test]
    #[ignore = "the helper process of a_killed_parent_takes_its_children_with_it, which runs it"]
    fn tie_helper() {
        assert!(std::env::var_os(HELPER_ENV).is_some(), "run only by a_killed_parent_takes_its_children_with_it");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let mut cmd = if cfg!(windows) {
                let mut c = tokio::process::Command::new("cmd");
                c.args(["/C", "ping -n 120 127.0.0.1 >NUL"]);
                c
            } else {
                let mut c = tokio::process::Command::new("sleep");
                c.arg("120");
                c
            };
            cmd.stdout(std::process::Stdio::null());
            super::tie_to_parent(&mut cmd);
            let child = cmd.spawn().unwrap();
            super::after_spawn(&child).unwrap();
            println!("CHILD {}", child.id().unwrap());
            std::future::pending::<()>().await;
        });
    }

    /// Kill the helper outright; its tied child goes with it.
    #[test]
    fn a_killed_parent_takes_its_children_with_it() {
        let mut helper = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "child::tests::tie_helper", "--ignored", "--nocapture", "--test-threads", "1"])
            .env(HELPER_ENV, "1")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let out = std::io::BufReader::new(helper.stdout.take().unwrap());
        // libtest may print "test <name> ... " on the same line first.
        let pid: u32 = out.lines().map_while(Result::ok).find_map(|l| l.split_once("CHILD ").map(|(_, p)| p.trim().parse().unwrap())).unwrap();
        assert!(alive(pid));
        helper.kill().unwrap(); // SIGKILL / TerminateProcess: no cleanup runs
        helper.wait().unwrap();
        // Failure bound only; the condition is the child being gone.
        let deadline = Instant::now() + Duration::from_secs(60);
        while alive(pid) {
            assert!(Instant::now() < deadline, "child {pid} outlived the killed parent");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(target_os = "linux")]
    fn alive(pid: u32) -> bool {
        // An orphan is reaped by init; a zombie still answers kill(0), so
        // read its state.
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(s) => !s.rsplit(')').next().is_some_and(|r| r.trim_start().starts_with('Z')),
            Err(_) => false,
        }
    }

    #[cfg(windows)]
    fn alive(pid: u32) -> bool {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
        // SAFETY: plain Win32 calls; the handle is closed before returning.
        unsafe {
            let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if h.is_null() {
                return false;
            }
            let r = WaitForSingleObject(h, 0);
            CloseHandle(h);
            r == WAIT_TIMEOUT
        }
    }
}
