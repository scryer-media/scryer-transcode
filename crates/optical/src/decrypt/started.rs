//! The processes MakeMKV's library starts for itself. Its `makemkvcon`
//! lives on when the program that loaded the library is killed, and keeps
//! the drive, so the process that loads the library owns whatever that
//! starts: it is watched while units are decrypted and ended before this
//! process ends for any reason it can act on. On Linux they are known by the
//! ids of this process's own children, and so they are on macOS, where the
//! library puts its `makemkvcon` in a process group of its own: what ends
//! this process's group does not reach it. On Windows this process puts itself
//! in a job object, which whatever it starts is in too and which the system
//! ends with the last of its processes' handles: this one's.
//!
//! The process holds nothing else: every child it has is the library's. How
//! processes are listed, asked and killed is the system's own ([`system`]);
//! what is done with them is the same on all.
use std::io::Read;
use std::time::{Duration, Instant};

/// One process, as the system has it.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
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

/// The running processes `root` started, or that they did, and those of
/// `seen` that still run, with what they started: one whose parent has ended
/// is no longer found below `root`. At most [`MOST`].
#[cfg(any(target_os = "macos", test))]
fn followed(root: u32, seen: &[Process], children: impl Fn(u32) -> Vec<u32>, process: impl Fn(u32) -> Option<Process>) -> Vec<Process> {
    let mut found: Vec<Process> = seen.iter().filter(|p| process(p.pid).is_some_and(|now| now.start == p.start && !now.ended)).copied().collect();
    let mut known: std::collections::HashSet<u32> = found.iter().map(|p| p.pid).chain([root]).collect();
    let mut parents: Vec<u32> = known.iter().copied().collect();
    while let Some(parent) = parents.pop() {
        for pid in children(parent) {
            // Looked at once more: still that parent's.
            let Some(child) = process(pid).filter(|p| p.parent == parent && !p.ended) else { continue };
            if found.len() < MOST && known.insert(pid) {
                found.push(child);
                parents.push(pid);
            }
        }
    }
    found
}

/// The most processes that are followed. The library starts one or two.
#[cfg(any(target_os = "macos", test))]
const MOST: usize = 1024;

#[cfg_attr(any(target_os = "linux", target_os = "macos"), path = "started/unix.rs")]
#[cfg_attr(all(windows, target_pointer_width = "64"), path = "started/windows.rs")]
#[cfg_attr(not(any(target_os = "linux", target_os = "macos", all(windows, target_pointer_width = "64"))), path = "started/other.rs")]
mod system;

/// How long the library's processes may take to go once killed.
const END_WAIT: Duration = Duration::from_secs(5);

/// Take responsibility for what the library will start, before it is loaded:
/// this process ends it all once its standard input closes, which the worker
/// holds and which closes with it.
pub(crate) fn own() -> bool {
    if !system::adopt() {
        return false;
    }
    let Some(mut input) = system::input() else { return false };
    let wait = move || {
        let mut nothing = [0; 64];
        loop {
            match input.read(&mut nothing) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        end();
        // The library may be in a call that never returns.
        system::leave();
    };
    std::thread::Builder::new().name("worker-gone".into()).spawn(wait).is_ok()
}

/// Kill everything the library started and wait until it is gone, for at most
/// [`END_WAIT`].
pub(crate) fn end() {
    let deadline = Instant::now() + END_WAIT;
    loop {
        let left = system::started();
        if left.is_empty() || Instant::now() >= deadline {
            return;
        }
        left.iter().for_each(system::kill);
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// What the library had started once it was open.
pub(crate) struct Watch(Vec<system::Held>);

impl Watch {
    pub(crate) fn begin() -> Self {
        Self(system::started())
    }

    /// Whether all of it still runs. False when there was nothing: then its
    /// end could not be seen.
    pub(crate) fn alive(&self) -> bool {
        !self.0.is_empty() && self.0.iter().all(system::runs)
    }
}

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

    #[test]
    fn what_was_seen_is_followed_after_its_parent_ended() {
        let p = |pid, parent, start| Process { pid, parent, start, ended: false };
        let look = |seen: &[Process], all: &[Process]| {
            let children = |parent| all.iter().filter(|p| p.parent == parent).map(|p| p.pid).collect();
            let mut found = followed(10, seen, children, |pid| all.iter().find(|p| p.pid == pid).copied());
            found.sort_by_key(|p| p.pid);
            found
        };
        let (reader, its) = (p(11, 10, 1), p(12, 11, 2));
        let first = look(&[], &[p(1, 0, 0), p(10, 1, 0), reader, its, p(20, 1, 0)]);
        assert_eq!(first, [reader, its]);
        // The reader is gone, and what it started was handed on and started
        // another. Its old id is another's, which is none of ours.
        let (orphan, later) = (p(12, 1, 2), p(13, 12, 3));
        let second = look(&first, &[p(1, 0, 0), p(10, 1, 0), p(11, 1, 9), orphan, later]);
        assert_eq!(second.iter().map(|p| p.pid).collect::<Vec<_>>(), [12, 13]);
        assert_eq!(look(&second, &[p(1, 0, 0), p(10, 1, 0)]), []);
        // One that ended and is not reaped runs no more.
        assert_eq!(look(&[reader], &[Process { ended: true, ..reader }]), []);
    }

    /// The library starts its program in a process group of its own.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_child_in_a_group_of_its_own_is_seen_until_it_ends() {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        // It runs until its standard input closes.
        let mut child = Command::new("/bin/cat").stdin(Stdio::piped()).stdout(Stdio::null()).process_group(0).spawn().unwrap();
        let seen = system::started().into_iter().find(|p| p.pid == child.id()).expect("the child is seen");
        assert_eq!((seen.parent, seen.ended), (std::process::id(), false));
        assert_eq!(system::process(child.id()), Some(seen));
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        assert_ne!(system::process(child.id()), Some(seen));
        assert!(!system::started().contains(&seen));
    }
}
