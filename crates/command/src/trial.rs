//! A trial of an Expert profile's arguments: a short encode of generated
//! pictures, and a tone when there are audio arguments, into one Matroska
//! file in scratch that the runner discards.
//!
//! The command carries the operator's arguments as a pass's command does
//! (the same guard, the same video and audio pieces, the same upload to a
//! hardware encoder's device), with Scryer's bounds after them: at most
//! [`TRIAL_FRAMES`] video frames and [`TRIAL_SECONDS`] of output. A runner
//! adds its own wall-clock bound ([`TRIAL_WALL_SECONDS`]).

use serde::{Deserialize, Serialize};

/// The generated input's length, and the most output the trial writes.
pub const TRIAL_SECONDS: u32 = 2;
/// The generated pictures' rate.
pub const TRIAL_RATE: u32 = 24;
/// The most video frames the trial encodes.
pub const TRIAL_FRAMES: u32 = TRIAL_SECONDS * TRIAL_RATE;
/// The generated pictures' size.
pub const TRIAL_SIZE: &str = "1280x720";
/// The longest a runner lets a trial's ffmpeg run before stopping it.
pub const TRIAL_WALL_SECONDS: u64 = 120;
/// The most bytes of ffmpeg's standard error a failed trial returns.
pub const TRIAL_LOG_KEEP: usize = 4 * 1024;

/// What a trial encodes: an Expert profile's arguments, one list per side.
/// An empty side is left out of the trial; both empty is refused.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrialSpec {
    #[serde(default)]
    pub video_arguments: Vec<String>,
    #[serde(default)]
    pub audio_arguments: Vec<String>,
}

/// How a trial ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum TrialEnd {
    /// ffmpeg exited 0. `frames` and `out_time_us` are from its last
    /// progress report.
    Passed {
        #[serde(default)]
        frames: Option<u64>,
        #[serde(default)]
        out_time_us: Option<i64>,
    },
    /// ffmpeg failed, with the end of its log.
    Failed {
        #[serde(default)]
        exit_code: Option<i32>,
        #[serde(default)]
        log_tail: String,
    },
    /// Stopped at [`TRIAL_WALL_SECONDS`].
    TimedOut {
        #[serde(default)]
        log_tail: String,
    },
    /// Not run: a guard code from [`crate::codes`] (or a runner's own) and a
    /// sentence for people.
    Refused {
        code: String,
        #[serde(default)]
        detail: String,
        #[serde(default)]
        argument: Option<String>,
        #[serde(default)]
        accepted: Option<String>,
    },
    /// A trial result this build does not know.
    #[serde(other)]
    Unknown,
}

impl TrialEnd {
    pub fn refused(refused: &crate::Refusal) -> Self {
        Self::Refused {
            code: refused.code.to_string(),
            detail: refused.detail.clone(),
            argument: refused.argument.clone(),
            accepted: refused.accepted.map(str::to_string),
        }
    }
}
