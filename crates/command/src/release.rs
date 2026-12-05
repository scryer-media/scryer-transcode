//! Which ffmpeg, on which OS: what a [`crate::Dialect`] is chosen by.

use std::fmt;

use serde::{Deserialize, Serialize};

/// An ffmpeg release, `major.minor`, read from ffmpeg's version line.
/// Ordered, so the core can compare it with [`FFMPEG_FLOOR`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FfmpegRelease {
    pub major: u32,
    pub minor: u32,
}

/// The oldest ffmpeg a worker may run passes with. Below it, or when the
/// release is unknown, the worker reports `FFMPEG_TOO_OLD` and has no
/// dialect.
pub const FFMPEG_FLOOR: FfmpegRelease = FfmpegRelease { major: 8, minor: 1 };

impl FfmpegRelease {
    /// The release in the first line of `ffmpeg -version`: `ffmpeg version
    /// 8.1.1`, `n9.1-10-g…` (BtbN), `8.0.1-3ubuntu2` (a distribution) or
    /// `7.1.2-Jellyfin`. `None` for a build from git (`N-120000-g…`) or a
    /// line that is not ffmpeg's.
    pub fn from_version_line(line: &str) -> Option<Self> {
        let v = line.strip_prefix("ffmpeg version ")?;
        let v = v.strip_prefix('n').unwrap_or(v);
        let mut parts = v.split(|c: char| !c.is_ascii_digit());
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        Some(Self { major, minor })
    }

    /// At or above [`FFMPEG_FLOOR`].
    pub fn meets_floor(self) -> bool {
        self >= FFMPEG_FLOOR
    }
}

impl fmt::Display for FfmpegRelease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Os {
    Linux,
    Macos,
    Windows,
    #[serde(other)]
    Unknown,
}

impl Os {
    /// The OS this build was compiled for.
    pub fn this_build() -> Self {
        match std::env::consts::OS {
            "linux" => Os::Linux,
            "macos" => Os::Macos,
            "windows" => Os::Windows,
            _ => Os::Unknown,
        }
    }
}
