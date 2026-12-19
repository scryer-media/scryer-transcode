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
//!
//! MakeMKV's `makemkvcon`, when `--makemkv` does not name it
//! ([`makemkv`]): the first file of its name in a `PATH` folder, then in
//! the platform's install folder. Only file metadata is read; makemkvcon is
//! never run to find it. With none found, the `PATH` name stands, and the
//! check-in reports MakeMKV's executable missing.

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

/// makemkvcon's file names on this platform, preferred first.
pub fn makemkv_names() -> &'static [&'static str] {
    if cfg!(windows) { &["makemkvcon64.exe", "makemkvcon.exe"] } else { &["makemkvcon"] }
}

/// The folders MakeMKV's installer puts makemkvcon in, after `PATH`.
pub fn makemkv_install_dirs() -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    return vec![PathBuf::from("/Applications/MakeMKV.app/Contents/MacOS")];
    #[cfg(windows)]
    return ["ProgramFiles(x86)", "ProgramFiles"].iter().filter_map(std::env::var_os).map(|d| PathBuf::from(d).join("MakeMKV")).collect();
    #[cfg(not(any(target_os = "macos", windows)))]
    vec![PathBuf::from("/usr/bin"), PathBuf::from("/usr/local/bin")]
}

/// The first `names` file in the folders of `path` (a `PATH` value), then
/// in `install`; `is_file` is the only look at each.
pub fn find_makemkv(path: Option<&std::ffi::OsStr>, install: &[PathBuf], names: &[&str], is_file: impl Fn(&std::path::Path) -> bool) -> Option<PathBuf> {
    let dirs = path.map(|p| std::env::split_paths(p).filter(|d| d.is_absolute()).collect::<Vec<_>>()).unwrap_or_default();
    dirs.iter().chain(install).flat_map(|d| names.iter().map(move |n| d.join(n))).find(|c| is_file(c))
}

/// makemkvcon by the search above, or its `PATH` name when none is found.
pub fn makemkv() -> PathBuf {
    let is_file = |p: &std::path::Path| std::fs::metadata(p).is_ok_and(|m| m.is_file());
    find_makemkv(std::env::var_os("PATH").as_deref(), &makemkv_install_dirs(), makemkv_names(), is_file).unwrap_or_else(|| PathBuf::from(makemkv_names()[0]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn makemkvcon_is_found_on_path_first_then_in_the_install_folder() {
        let dir = crate::testutil::temp("makemkv-search");
        let (a, b, install) = (dir.join("a"), dir.join("b"), dir.join("install"));
        for d in [&a, &b, &install] {
            std::fs::create_dir_all(d).unwrap();
        }
        let path = std::env::join_paths([&a, std::path::Path::new("relative"), &b]).unwrap();
        let is_file = |p: &std::path::Path| std::fs::metadata(p).is_ok_and(|m| m.is_file());
        let find = || find_makemkv(Some(&path), std::slice::from_ref(&install), &["makemkvcon"], is_file);
        assert_eq!(find(), None);
        std::fs::write(install.join("makemkvcon"), b"").unwrap();
        assert_eq!(find(), Some(install.join("makemkvcon")), "the install folder after PATH");
        std::fs::write(b.join("makemkvcon"), b"").unwrap();
        assert_eq!(find(), Some(b.join("makemkvcon")), "PATH first");
        std::fs::create_dir(a.join("makemkvcon")).unwrap();
        assert_eq!(find(), Some(b.join("makemkvcon")), "a folder of that name is not it");
        assert_eq!(find_makemkv(None, &[], &["makemkvcon"], is_file), None, "no PATH, no install folder");
        // Windows' 64-bit build is preferred in the same folder.
        std::fs::write(install.join("makemkvcon64.exe"), b"").unwrap();
        std::fs::write(install.join("makemkvcon.exe"), b"").unwrap();
        assert_eq!(
            find_makemkv(None, std::slice::from_ref(&install), &["makemkvcon64.exe", "makemkvcon.exe"], is_file),
            Some(install.join("makemkvcon64.exe"))
        );
        let _ = std::fs::remove_dir_all(dir);
    }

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
