//! 64-bit Windows: a job object, and handles to the processes in it.
use std::fs::File;
use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
use windows_sys::Win32::System::Console::{STD_INPUT_HANDLE, SetStdHandle};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};

/// A process, whose id is not given to another while this is open.
pub(super) type Held = OwnedHandle;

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

pub(super) fn runs(process: &OwnedHandle) -> bool {
    // SAFETY: a live handle opened to be waited for; it is only asked.
    unsafe { WaitForSingleObject(process.as_raw_handle(), 0) == WAIT_TIMEOUT }
}

/// Those the library started that run now.
pub(super) fn started() -> Vec<OwnedHandle> {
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

/// Put this process in a job, which all it starts is in too.
pub(super) fn adopt() -> bool {
    let Some(job) = kill_on_close() else { return false };
    // Kept before this process is in it, so it is never closed after.
    let job = JOB.get_or_init(|| job);
    // SAFETY: a live job handle and this process's own.
    unsafe { AssignProcessToJobObject(job.as_raw_handle(), GetCurrentProcess()) != 0 }
}

/// What closes with the worker. The pipe is read for as long as this process
/// runs, and until that read ends any other question about it waits too. So
/// neither the library nor what it starts may find it as its standard input.
pub(super) fn input() -> Option<File> {
    let input = std::io::stdin().as_handle().try_clone_to_owned().ok()?;
    // SAFETY: only takes this process's standard input away; nothing here
    // reads it by that name after.
    let taken = unsafe { SetStdHandle(STD_INPUT_HANDLE, std::ptr::null_mut()) } != 0;
    taken.then(|| File::from(input))
}

pub(super) fn kill(process: &Held) {
    // SAFETY: a live handle, opened to be ended, of a process in this one's
    // job, which only what it started is in.
    unsafe { TerminateProcess(process.as_raw_handle(), 1) };
}

/// End this process without running anything of the library's.
pub(super) fn leave() {
    // SAFETY: ends only this process.
    unsafe { TerminateProcess(GetCurrentProcess(), 1) };
}
