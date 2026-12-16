//! Exit codes of `scryer-transcode-worker`.
//!
//! A core that starts the worker itself (over SSH, with the link on the
//! worker's standard streams) learns why a worker never linked from these,
//! never from its standard error. `0` is a worker that ended normally, and
//! [`FAILURE`] any failure without a code of its own. The codes stay below
//! 126, which shells use for a program they could not run (126) or find
//! (127), and below 128, which marks a process ended by a signal.
//!
//! A released code is never renumbered or reused.

use std::time::Duration;

/// The longest a worker waits for its passes to end once its link has
/// closed or it was told to stop, before it exits. Each pass stops its
/// ffmpeg within `scryer_transcode_run::supervise::STOP_WAIT` of that, so a
/// core that starts the worker itself gives it at least this plus that
/// before ending it, or a stop it asked for is counted as a crash.
pub const STOP_BOUND: Duration = Duration::from_secs(60);

/// Any failure without a code of its own.
pub const FAILURE: u8 = 1;
/// The command line was refused.
pub const USAGE: u8 = 2;
/// The state folder (the worker's key and enrolment) cannot be used: it
/// cannot be created or written, or it is open to other users.
pub const STATE_UNUSABLE: u8 = 3;
/// The scratch folder cannot be used: it cannot be created or written, is
/// not a folder, or is open to every user without the sticky bit.
pub const SCRATCH_UNUSABLE: u8 = 4;
/// Another worker process holds the scratch folder.
pub const SCRATCH_LOCKED: u8 = 5;

/// Every code above.
pub const ALL: &[u8] = &[FAILURE, USAGE, STATE_UNUSABLE, SCRATCH_UNUSABLE, SCRATCH_LOCKED];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_distinct_and_clear_of_shell_and_signal_codes() {
        let mut seen = std::collections::HashSet::new();
        for &code in ALL {
            assert!(seen.insert(code), "{code} twice");
            assert!((1..126).contains(&code), "{code}");
        }
    }
}
