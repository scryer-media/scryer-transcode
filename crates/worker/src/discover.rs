//! Which ffmpeg the worker uses when it is not told.
//!
//! The order:
//!
//! 1. A path given with `--ffmpeg` (by the operator, or by the image's
//!    entry point) always wins; nothing is searched.
//! 2. Scryer's ffmpeg at the image's install location,
//!    `/opt/scryer/bin/ffmpeg`, on Linux, when its release meets the floor.
//! 3. `ffmpeg` on the worker's `PATH`, when its release meets the floor.
//! 4. Otherwise the first of those that runs at all, so the check-in names
//!    the release found and reports `WORKER_FFMPEG_TOO_OLD`; when none runs,
//!    the `PATH` name, which the check-in reports as missing.
//!
//! The image installs Scryer's ffmpeg only on Linux, so nothing but `PATH`
//! is searched on Windows or macOS. No other distribution's install location
//! is searched; an operator who wants a different ffmpeg names it with
//! `--ffmpeg`.
//!
//! The check-in reports which one was chosen through `ffmpeg.source`; the
//! path stays in the worker's own log.

use std::path::PathBuf;

use scryer_transcode_link::checkin::{FfmpegRelease, FfmpegSource};

use crate::probe::{self, LIST_TIMEOUT};

/// The `PATH` name of ffmpeg on this platform.
pub fn path_name() -> PathBuf {
    PathBuf::from(if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" })
}

/// Where the all-in-one image installs Scryer's ffmpeg.
pub const IMAGE_FFMPEG: &str = "/opt/scryer/bin/ffmpeg";

/// The places searched, in order.
pub fn candidates() -> Vec<(PathBuf, FfmpegSource)> {
    let mut c = Vec::with_capacity(2);
    #[cfg(target_os = "linux")]
    c.push((PathBuf::from(IMAGE_FFMPEG), FfmpegSource::Bundled));
    c.push((path_name(), FfmpegSource::Path));
    c
}

/// What running a candidate's `-version` showed: `None` when it did not
/// run, `Some(release)` when it did (the release itself unknown for a git
/// build).
pub type Seen = Option<Option<FfmpegRelease>>;

/// The index of the candidate to use, by the order above. When none runs,
/// every candidate was looked at, and the last is the `PATH` name.
pub fn choose(seen: &[Seen]) -> usize {
    seen.iter()
        .position(|s| s.flatten().is_some_and(FfmpegRelease::meets_floor))
        .or_else(|| seen.iter().position(Option::is_some))
        .unwrap_or(seen.len().saturating_sub(1))
}

async fn look(path: &std::path::Path) -> Seen {
    let args = ["-hide_banner".to_string(), "-version".to_string()];
    let ran = probe::run(path, &args, LIST_TIMEOUT).await.ok().filter(|r| r.success)?;
    Some(String::from_utf8_lossy(&ran.stdout).lines().next().and_then(FfmpegRelease::from_version_line))
}

/// Search the candidates and return the chosen path and its source.
pub async fn discover() -> (PathBuf, FfmpegSource) {
    let mut c = candidates();
    let mut seen = Vec::with_capacity(c.len());
    for (path, _) in &c {
        let s = look(path).await;
        let good = s.flatten().is_some_and(FfmpegRelease::meets_floor);
        seen.push(s);
        // Later candidates are only looked at when this one falls short.
        if good {
            break;
        }
    }
    let i = choose(&seen);
    c.swap_remove(i)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: FfmpegRelease = FfmpegRelease { major: 7, minor: 1 };
    const NEW: FfmpegRelease = FfmpegRelease { major: 8, minor: 1 };

    #[test]
    fn the_first_at_the_floor_wins_else_the_first_that_runs() {
        assert_eq!(choose(&[Some(Some(NEW)), Some(Some(NEW))]), 0, "the image's ffmpeg first");
        assert_eq!(choose(&[Some(Some(OLD)), Some(Some(NEW))]), 1, "PATH when the image's is too old");
        assert_eq!(choose(&[None, Some(Some(NEW))]), 1, "PATH when the image's is absent");
        assert_eq!(choose(&[Some(None), Some(Some(NEW))]), 1, "a release that cannot be read does not meet the floor");
        assert_eq!(choose(&[Some(Some(OLD)), Some(Some(OLD))]), 0, "none at the floor: the first that runs, reported too old");
        assert_eq!(choose(&[None, Some(Some(OLD))]), 1);
        assert_eq!(choose(&[None, None]), 1, "none runs: the PATH name, last, reported missing");
        assert_eq!(choose(&[None]), 0, "PATH alone (not Linux), none runs");
        assert_eq!(choose(&[]), 0);
    }

    #[test]
    fn the_image_path_then_path_and_nothing_else() {
        let expected = if cfg!(target_os = "linux") {
            vec![(PathBuf::from("/opt/scryer/bin/ffmpeg"), FfmpegSource::Bundled), (path_name(), FfmpegSource::Path)]
        } else {
            vec![(path_name(), FfmpegSource::Path)]
        };
        assert_eq!(candidates(), expected);
        // When nothing runs, the fallback is the PATH name.
        let none: Vec<Seen> = vec![None; expected.len()];
        assert_eq!(candidates()[choose(&none)], (path_name(), FfmpegSource::Path));
    }

    #[test]
    fn no_jellyfin_ffmpeg_is_searched() {
        for (path, source) in candidates() {
            assert_ne!(source, FfmpegSource::Jellyfin);
            assert!(!path.to_string_lossy().to_ascii_lowercase().contains("jellyfin"), "{}", path.display());
        }
    }
}
