//! Processes by their ids, as Linux and macOS have them. Only how they are
//! listed is each one's own.
#[cfg_attr(target_os = "linux", path = "linux.rs")]
#[cfg_attr(target_os = "macos", path = "macos.rs")]
mod list;

pub(super) use list::{adopt, process, started};

pub(super) use super::Process as Held;

/// Whether `p` still runs, and no later process with its id.
pub(super) fn runs(p: &Held) -> bool {
    process(p.pid).is_some_and(|now| now.start == p.start && !now.ended)
}

pub(super) fn kill(p: &Held) {
    // Checked again just before: still that process.
    if runs(p)
        && let Ok(pid) = libc::pid_t::try_from(p.pid)
    {
        // SAFETY: only sends a signal, to a process this one or its children
        // started and that ran just above.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
}

/// What closes with the worker.
pub(super) fn input() -> Option<std::io::Stdin> {
    Some(std::io::stdin())
}

/// End this process without running anything of the library's.
pub(super) fn leave() {
    // SAFETY: _exit has no preconditions and does not return.
    unsafe { libc::_exit(1) }
}
