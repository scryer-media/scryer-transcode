//! Faults a test can make a pass hit, as a bug in the worker would (built
//! only with the `fault-injection` feature, which the end-to-end tests
//! turn on, and in the worker's own tests). Nothing here is reachable from
//! the link.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::LockExt;

#[derive(Debug, Clone)]
pub enum Fault {
    /// The pass panics as it starts.
    Panic,
    /// The pass panics while it holds the worker's job table, cache table
    /// and ledger locks, so they are poisoned.
    PanicHoldingLocks,
    /// The pass wakes the notify as it starts, runs nothing, and ends
    /// `PASS_CANCELLED` when its job is cancelled.
    HoldUntilCancelled(std::sync::Arc<tokio::sync::Notify>),
}

/// Free bytes of a scratch folder, as a test says.
type Free = std::sync::Arc<dyn Fn() -> u64 + Send + Sync>;

fn volumes() -> &'static Mutex<HashMap<PathBuf, Free>> {
    static T: OnceLock<Mutex<HashMap<PathBuf, Free>>> = OnceLock::new();
    T.get_or_init(Default::default)
}

/// From now on the volume of `scratch`, spelled as in the worker's settings,
/// has as many bytes free as `free` says when it is asked.
pub fn set_free(scratch: &Path, free: impl Fn() -> u64 + Send + Sync + 'static) {
    volumes().locked().insert(scratch.to_path_buf(), std::sync::Arc::new(free));
}

pub(crate) fn free(scratch: &Path) -> Option<u64> {
    let free = volumes().locked().get(scratch).cloned()?;
    Some(free())
}

fn impatient() -> &'static Mutex<HashMap<String, Duration>> {
    static T: OnceLock<Mutex<HashMap<String, Duration>>> = OnceLock::new();
    T.get_or_init(Default::default)
}

/// The passes of `job` try to send a kept file again only for `limit`.
pub fn set_patience(job: &str, limit: Duration) {
    impatient().locked().insert(job.to_string(), limit);
}

pub(crate) fn patience(job: &str) -> Option<Duration> {
    impatient().locked().get(job).copied()
}

fn held_menus() -> &'static Mutex<HashMap<String, std::sync::Arc<tokio::sync::Notify>>> {
    static T: OnceLock<Mutex<HashMap<String, std::sync::Arc<tokio::sync::Notify>>>> = OnceLock::new();
    T.get_or_init(Default::default)
}

/// The next work of `job` on a disc's menu wakes `started` once it has the
/// menu's files, and goes on when the job is cancelled.
pub fn hold_menu(job: &str, started: std::sync::Arc<tokio::sync::Notify>) {
    held_menus().locked().insert(job.to_string(), started);
}

pub(crate) fn held_menu(job: &str) -> Option<std::sync::Arc<tokio::sync::Notify>> {
    held_menus().locked().remove(job)
}

fn table() -> &'static Mutex<HashMap<String, (Fault, u32)>> {
    static T: OnceLock<Mutex<HashMap<String, (Fault, u32)>>> = OnceLock::new();
    T.get_or_init(Default::default)
}

/// The next `times` passes of `job` hit `fault`.
pub fn inject(job: &str, fault: Fault, times: u32) {
    table().locked().insert(job.to_string(), (fault, times));
}

/// The fault the pass of `job` starting now hits, if any.
pub(crate) fn take(job: &str) -> Option<Fault> {
    let mut t = table().locked();
    let (fault, left) = t.get_mut(job)?;
    let f = fault.clone();
    *left -= 1;
    if *left == 0 {
        t.remove(job);
    }
    Some(f)
}
