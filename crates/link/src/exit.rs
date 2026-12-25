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

/// The worker has no enrolment and was given none: it waits for an operator,
/// and starting it again changes nothing.
pub const NOT_ENROLLED: u8 = 6;
/// The core refused the worker with a decision that dialling again does not
/// change (its enrolment string is used or expired, its record is revoked or
/// unknown): it needs a new enrolment string.
pub const REFUSED: u8 = 7;
/// The core that answered is not the one the worker is enrolled with, so the
/// worker did not go on: its address or its enrolment is wrong.
pub const CORE_NOT_TRUSTED: u8 = 8;

/// Every code above.
pub const ALL: &[u8] = &[FAILURE, USAGE, STATE_UNUSABLE, SCRATCH_UNUSABLE, SCRATCH_LOCKED, NOT_ENROLLED, REFUSED, CORE_NOT_TRUSTED];

/// Why a worker ended, for the program that started it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExitReason {
    /// It ended normally.
    Ended,
    /// See [`FAILURE`].
    Failure,
    /// See [`USAGE`].
    Usage,
    /// See [`STATE_UNUSABLE`].
    StateUnusable,
    /// See [`SCRATCH_UNUSABLE`].
    ScratchUnusable,
    /// See [`SCRATCH_LOCKED`].
    ScratchLocked,
    /// See [`NOT_ENROLLED`].
    NotEnrolled,
    /// See [`REFUSED`].
    Refused,
    /// See [`CORE_NOT_TRUSTED`].
    CoreNotTrusted,
}

impl ExitReason {
    pub const ALL: &[Self] = &[
        Self::Ended,
        Self::Failure,
        Self::Usage,
        Self::StateUnusable,
        Self::ScratchUnusable,
        Self::ScratchLocked,
        Self::NotEnrolled,
        Self::Refused,
        Self::CoreNotTrusted,
    ];

    pub fn code(self) -> u8 {
        match self {
            Self::Ended => 0,
            Self::Failure => FAILURE,
            Self::Usage => USAGE,
            Self::StateUnusable => STATE_UNUSABLE,
            Self::ScratchUnusable => SCRATCH_UNUSABLE,
            Self::ScratchLocked => SCRATCH_LOCKED,
            Self::NotEnrolled => NOT_ENROLLED,
            Self::Refused => REFUSED,
            Self::CoreNotTrusted => CORE_NOT_TRUSTED,
        }
    }

    /// The reason a process's exit code names; `None` for a code this build
    /// does not know: a newer worker's, or not the worker's at all.
    pub fn from_code(code: i32) -> Option<Self> {
        Self::ALL.iter().copied().find(|r| i32::from(r.code()) == code)
    }
}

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

    #[test]
    fn every_code_names_its_reason_and_an_unknown_one_names_none() {
        for reason in ExitReason::ALL {
            assert_eq!(ExitReason::from_code(reason.code().into()), Some(*reason));
        }
        // The ordinary end is the one reason with no code in `ALL`.
        assert_eq!(ExitReason::ALL.iter().map(|r| r.code()).filter(|c| *c != 0).collect::<Vec<_>>(), ALL);
        for unknown in [ALL.len() as i32 + 1, 127, 137, 256 + i32::from(REFUSED), -1] {
            assert_eq!(ExitReason::from_code(unknown), None, "{unknown}");
        }
    }
}
