//! macOS's list of processes.
use std::sync::Mutex;

use crate::decrypt::started::{MOST, Process, followed};

/// Those found so far that still ran when last looked for.
static SEEN: Mutex<Vec<Process>> = Mutex::new(Vec::new());

pub(crate) fn process(pid: u32) -> Option<Process> {
    // SAFETY: a structure of integers and arrays of them, for which all
    // zeros is a value.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
    // SAFETY: at most `size` bytes are written into `info`, which has
    // that many and outlives the call.
    let got = unsafe { libc::proc_pidinfo(libc::c_int::try_from(pid).ok()?, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    (got == size && info.pbi_pid == pid).then(|| Process {
        pid,
        parent: info.pbi_ppid,
        start: info.pbi_start_tvsec.saturating_mul(1_000_000).saturating_add(info.pbi_start_tvusec),
        ended: info.pbi_status == libc::SZOMB,
    })
}

/// The first of the processes `parent` started, at most [`MOST`].
fn children(parent: u32) -> Vec<u32> {
    let mut pids = [0u32; MOST];
    let (Ok(parent), Ok(size)) = (libc::pid_t::try_from(parent), libc::c_int::try_from(std::mem::size_of_val(&pids))) else { return Vec::new() };
    // SAFETY: at most `size` bytes of process ids, each as wide as an
    // element, are written into `pids`, which has that many.
    let listed = unsafe { libc::proc_listchildpids(parent, pids.as_mut_ptr().cast(), size) };
    pids.iter().take(usize::try_from(listed).unwrap_or(0)).copied().filter(|&pid| pid != 0).collect()
}

/// Those the library started that run now.
pub(crate) fn started() -> Vec<Process> {
    let mut seen = SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    *seen = followed(std::process::id(), &seen, children, process);
    seen.clone()
}

/// The system hands a process whose parent ended to its first one, and
/// cannot be told otherwise: those once seen are remembered instead.
pub(crate) fn adopt() -> bool {
    true
}
