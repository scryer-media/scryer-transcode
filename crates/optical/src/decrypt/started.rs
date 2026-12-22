//! The processes MakeMKV's library starts for itself. Its `makemkvcon`
//! lives on when the program that loaded the library is killed, and keeps
//! the drive, so the process that loads the library owns whatever that
//! starts: it is watched while units are decrypted and ended, by the ids of
//! this process's own children, before this process ends for any reason it
//! can act on.
//!
//! The process holds nothing else: every child it has is the library's.

/// One process, as the system's list has it.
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

#[cfg(target_os = "linux")]
pub(crate) use linux::*;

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
