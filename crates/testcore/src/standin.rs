//! The ffmpeg of a worker under test that does disc and menu work, which is
//! taken only with Scryer's own build at the level it needs. A test that
//! runs no picture through ffmpeg gives the worker one that only says it is
//! that build; a test that does gives it the ffmpeg under test, which is
//! made to say so when it is another build.

use std::path::{Path, PathBuf};

use scryer_transcode_command::{FFMPEG_FLOOR, FfmpegRelease, ForkLevel};
use scryer_transcode_link::listings::{Query, read_version};

/// The version line of Scryer's build of `release` at `level`.
fn fork_version(release: FfmpegRelease, level: ForkLevel) -> String {
    format!("ffmpeg version n{release}-scryer.{}-scryer Copyright (c) 2000-2026 the FFmpeg developers", level.0)
}

/// A program in `dir` that answers the version question with `version`, and
/// has `real` do everything else asked of it; without one it fails that.
fn stand_in(dir: &Path, version: &str, real: Option<&Path>) -> PathBuf {
    let path = dir.join(if cfg!(windows) { "ffmpeg-stand-in.cmd" } else { "ffmpeg-stand-in" });
    let script = if cfg!(windows) {
        let rest = real.map_or("exit /b 1".to_owned(), |real| format!("\"{}\" %*\r\nexit /b", real.display()));
        format!("@echo off\r\nif \"%~2\"==\"-version\" goto version\r\n{rest}\r\n:version\r\necho {version}\r\nexit /b 0\r\n")
    } else {
        let rest = real.map_or("exit 1".to_owned(), |real| format!("exec '{}' \"$@\"", real.display()));
        format!("#!/bin/sh\n[ \"$2\" = -version ] || {rest}\necho '{version}'\n")
    };
    std::fs::write(&path, script).expect("the stand-in ffmpeg is written");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("the stand-in ffmpeg can run");
    }
    path
}

/// Scryer's build at the level disc and menu work needs, as far as its
/// version line goes: it fails all work.
pub fn disc_ffmpeg(dir: &Path) -> PathBuf {
    stand_in(dir, &fork_version(FFMPEG_FLOOR, ForkLevel::DISC_AND_MENU_WORK), None)
}

/// The ffmpeg `real`, which a worker takes for Scryer's build at that level:
/// itself when it is one, and else a program in `dir` that says so and has
/// `real` do the work.
pub fn disc_ffmpeg_of(dir: &Path, real: &Path) -> PathBuf {
    let version = crate::caps::listed(real, Query::Version, read_version).ok();
    if ForkLevel::DISC_AND_MENU_WORK.reached_by(version.as_ref().and_then(|v| v.fork())) {
        return real.to_path_buf();
    }
    let release = version.and_then(|v| v.release()).unwrap_or(FFMPEG_FLOOR);
    stand_in(dir, &fork_version(release, ForkLevel::DISC_AND_MENU_WORK), Some(real))
}
