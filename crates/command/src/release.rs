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

/// The fix level of Scryer's own ffmpeg build: the number after `-scryer.`
/// in its version (`n9.1-scryer.2-scryer`, or `n9.1-scryer.1-3-g…` for a
/// build after a tag). Each level holds every fix of the levels below it.
/// A stock build has none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ForkLevel(pub u32);

impl ForkLevel {
    /// A stream-copied cover picture (PNG, JPEG, GIF or TIFF) goes to a
    /// Matroska output as an attachment, not as a one-frame video track.
    pub const COVER_ATTACHMENTS: ForkLevel = ForkLevel(2);
    /// `hevc_videotoolbox` writes the HDR10 static metadata (mastering
    /// display and content light level) its frames carry.
    pub const VIDEOTOOLBOX_HDR: ForkLevel = ForkLevel(2);
    /// Re-encoding a dual-layer (profile 7) Dolby Vision source writes RPUs
    /// that signal no enhancement layer.
    pub const DOLBY_VISION_SINGLE_LAYER: ForkLevel = ForkLevel(4);
    /// A disc copy converts Blu-ray LPCM to FLAC: the build has the FLAC
    /// encoder.
    pub const LPCM_TO_FLAC: ForkLevel = ForkLevel(4);
    /// The build has the `setparams` filter, which sets the plan's colour
    /// on the frames, and `crop`, which makes an odd 4:2:0 picture even for
    /// libx265. Earlier levels have neither; other ffmpeg builds have both.
    pub const CROP_AND_SETPARAMS: ForkLevel = ForkLevel(4);
    /// Disc and menu work: reading discs, drawing menus, extracting their
    /// frames, reading their text and making previews. The `ocr` filter with
    /// its language data arrived at this level, the last of what that work
    /// needs, so one level answers for all of it.
    pub const DISC_AND_MENU_WORK: ForkLevel = ForkLevel(7);

    /// The fix level in the first line of `ffmpeg -version`; `None` for a
    /// build that is not Scryer's.
    pub fn from_version_line(line: &str) -> Option<Self> {
        let version = line.strip_prefix("ffmpeg version ")?.split_whitespace().next()?;
        let (_, rest) = version.split_once("-scryer.")?;
        let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
        if end == 0 || !(rest[end..].is_empty() || rest[end..].starts_with('-')) {
            return None;
        }
        rest[..end].parse().ok().map(ForkLevel)
    }

    /// Whether a build at `level` (None: a stock build) is at this level or
    /// above.
    pub fn reached_by(self, level: Option<ForkLevel>) -> bool {
        level.is_some_and(|l| l >= self)
    }
}

impl fmt::Display for ForkLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STOCK: &str = "ffmpeg version 8.1.1 Copyright (c) 2000-2026 the FFmpeg developers";
    const BTBN: &str = "ffmpeg version n9.1-10-g918444b930-20261204 Copyright (c) 2000-2026 the FFmpeg developers";
    const JELLYFIN: &str = "ffmpeg version 7.1.2-Jellyfin Copyright (c) 2000-2026 the FFmpeg developers";
    const FORK_TAG: &str = "ffmpeg version n9.1-scryer.2-scryer Copyright (c) 2000-2026 the FFmpeg developers";
    const FORK_AFTER_TAG: &str = "ffmpeg version n9.1-scryer.1-3-ge4b23a7974 Copyright (c) 2000-2026 the FFmpeg developers";

    #[test]
    fn the_fork_level_is_the_number_after_scryer_and_a_stock_build_has_none() {
        assert_eq!(ForkLevel::from_version_line(STOCK), None);
        assert_eq!(ForkLevel::from_version_line(BTBN), None);
        assert_eq!(ForkLevel::from_version_line(JELLYFIN), None);
        assert_eq!(ForkLevel::from_version_line(FORK_TAG), Some(ForkLevel(2)));
        assert_eq!(ForkLevel::from_version_line(FORK_AFTER_TAG), Some(ForkLevel(1)));
        assert_eq!(ForkLevel::from_version_line("ffmpeg version n9.1-scryer.12"), Some(ForkLevel(12)));
        for odd in [
            "",
            "n9.1-scryer.2-scryer",
            "ffmpeg version n9.1-scryer.",
            "ffmpeg version n9.1-scryer.x",
            "ffmpeg version n9.1-scryer.2x",
            "ffmpeg version n9.1-scryer.99999999999",
            "ffmpeg version 9.1 built with -scryer.2",
        ] {
            assert_eq!(ForkLevel::from_version_line(odd), None, "{odd:?}");
        }
    }

    #[test]
    fn a_fork_line_still_reads_as_its_release() {
        let nine_one = Some(FfmpegRelease { major: 9, minor: 1 });
        assert_eq!(FfmpegRelease::from_version_line(FORK_TAG), nine_one);
        assert_eq!(FfmpegRelease::from_version_line(FORK_AFTER_TAG), nine_one);
        assert_eq!(FfmpegRelease::from_version_line(BTBN), nine_one);
        assert_eq!(FfmpegRelease::from_version_line(STOCK), Some(FfmpegRelease { major: 8, minor: 1 }));
        assert_eq!(FfmpegRelease::from_version_line(JELLYFIN), Some(FfmpegRelease { major: 7, minor: 1 }));
    }

    #[test]
    fn covers_and_videotoolbox_hdr_need_level_two() {
        for f in [ForkLevel::COVER_ATTACHMENTS, ForkLevel::VIDEOTOOLBOX_HDR] {
            assert!(!f.reached_by(None));
            assert!(!f.reached_by(Some(ForkLevel(1))));
            assert!(f.reached_by(Some(ForkLevel(2))));
            assert!(f.reached_by(Some(ForkLevel(3))));
        }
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
