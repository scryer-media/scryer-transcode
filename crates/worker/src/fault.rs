//! Faults a test can make a pass hit, as a bug in the worker would (built
//! only with the `fault-injection` feature, which the end-to-end tests
//! turn on, and in the worker's own tests). Nothing here is reachable from
//! the link.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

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
