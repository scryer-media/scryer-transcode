//! Linux's list of processes.
use crate::decrypt::started::{Process, below, parse};

pub(crate) fn process(pid: u32) -> Option<Process> {
    parse(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// Those the library started that run now.
pub(crate) fn started() -> Vec<Process> {
    let all: Vec<Process> =
        std::fs::read_dir("/proc").into_iter().flatten().filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok()).filter_map(process).collect();
    below(std::process::id(), &all)
}

/// A process whose own parent ended becomes this one's child.
pub(crate) fn adopt() -> bool {
    // SAFETY: prctl with these options takes and changes only this
    // process's own attributes.
    unsafe {
        // The worker's end is told by the pipe instead: killed outright
        // this process could end nothing.
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) == 0 && libc::prctl(libc::PR_SET_PDEATHSIG, 0, 0, 0, 0) == 0
    }
}
