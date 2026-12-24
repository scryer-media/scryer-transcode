//! Which ffmpeg the worker uses when it is not told.
//!
//! The order:
//!
//! 1. A path given with `--ffmpeg` (by the operator, or by the image's
//!    entry point) always wins; nothing is searched.
//! 2. Scryer's ffmpeg as the release archive ships it, `ffmpeg/ffmpeg`
//!    (`ffmpeg\ffmpeg.exe`) beside the worker's own executable, links to
//!    which are followed. A file there that leads out of the worker's
//!    folder is not run.
//! 3. On Linux, Scryer's ffmpeg at the image's install location,
//!    `/opt/scryer/bin/ffmpeg`.
//!
//! Of the last two, the first whose release meets the floor is used, else
//! the first that runs at all, so the check-in names the release found and
//! reports `WORKER_FFMPEG_TOO_OLD`. When neither runs (none is there, or the
//! host lacks what the shipped one needs) the worker has no ffmpeg: it says
//! so once in its log with each path it looked at, and the check-in reports
//! it missing.
//!
//! `PATH` is not searched: an ffmpeg that is not Scryer's is used only when
//! `--ffmpeg` names it. The path stays in the worker's own log.
//!
//! MakeMKV's `makemkvcon`, when `--makemkv` does not name it
//! ([`makemkv`]): the first file of its name in a `PATH` folder, then in
//! the platform's install folder. Only file metadata is read; makemkvcon is
//! never run to find it. With none found, the `PATH` name stands, and the
//! check-in reports MakeMKV's executable missing.

use std::fmt;
use std::path::{Path, PathBuf};

use scryer_transcode_link::checkin::FfmpegRelease;

use crate::probe::{self, LIST_TIMEOUT};

/// The folder beside the worker's executable that holds the shipped ffmpeg
/// and its licences.
pub const SHIPPED_DIR: &str = "ffmpeg";

/// The ffmpeg program in [`SHIPPED_DIR`].
pub const SHIPPED_NAME: &str = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };

/// Where the all-in-one image installs Scryer's ffmpeg.
pub const IMAGE_FFMPEG: &str = "/opt/scryer/bin/ffmpeg";

/// What was seen at one of the places searched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    /// No file is there.
    Absent,
    /// The file leads out of the worker's folder; it was not run.
    LeadsOutside,
    /// It did not start, or its `-version` failed.
    DoesNotRun,
    /// It runs; the release is unknown for a build from git.
    Runs(Option<FfmpegRelease>),
}

impl fmt::Display for Seen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Seen::Absent => f.write_str("is not there"),
            Seen::LeadsOutside => f.write_str("leads out of the worker's folder"),
            Seen::DoesNotRun if cfg!(target_os = "linux") => {
                f.write_str("does not run on this host (Scryer's ffmpeg needs glibc 2.28 or later, libva.so.2 and libva-drm.so.2)")
            }
            Seen::DoesNotRun => f.write_str("does not run on this host"),
            Seen::Runs(_) => f.write_str("runs"),
        }
    }
}

/// The places looked at, in order: at most two.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Search {
    pub looked: Vec<(PathBuf, Seen)>,
}

impl Search {
    /// The ffmpeg to use, by the order above; `None` when none runs.
    pub fn found(&self) -> Option<&Path> {
        let meets_floor = |s: &Seen| matches!(s, Seen::Runs(Some(release)) if release.meets_floor());
        let first = |wanted: &dyn Fn(&Seen) -> bool| self.looked.iter().find(|(_, s)| wanted(s)).map(|(p, _)| p.as_path());
        first(&meets_floor).or_else(|| first(&|s| matches!(s, Seen::Runs(_))))
    }

    /// The path the worker's probes run: [`Search::found`], else the first
    /// place looked at, which a later probe tries again. One that leads out
    /// of the worker's folder is never given; with nothing else, the path is
    /// empty, which names no program.
    pub fn path(&self) -> PathBuf {
        let place = || self.looked.iter().find(|(_, s)| *s != Seen::LeadsOutside).map(|(p, _)| p.as_path());
        self.found().or_else(place).map(Path::to_path_buf).unwrap_or_default()
    }

    /// For the log when nothing was found: each place and what was there.
    pub fn nothing_found(&self) -> String {
        let places: Vec<String> = self.looked.iter().map(|(p, s)| format!("{} {s}", p.display())).collect();
        let places = if places.is_empty() { "the worker's own folder is unknown".to_string() } else { places.join("; ") };
        format!("no ffmpeg: {places}. Install the worker with the {SHIPPED_DIR} folder of its release archive beside it, or name an ffmpeg with --ffmpeg")
    }
}

/// The folder the worker `exe` is installed in: its links are followed, so
/// a link to the worker leads to the folder the archive was unpacked to.
/// Gives the folder as it is spelled in `exe` where that is the same one,
/// and its canonical path.
fn install_folder(exe: &Path) -> Option<(PathBuf, PathBuf)> {
    let real = std::fs::canonicalize(exe).ok()?.parent()?.to_path_buf();
    let named = exe.parent().filter(|d| std::fs::canonicalize(d).is_ok_and(|d| d == real));
    Some((named.unwrap_or(&real).to_path_buf(), real))
}

/// The shipped ffmpeg's path for the worker `exe`, and why it is not to be
/// run, if it is not.
fn shipped(exe: &Path) -> Option<(PathBuf, Option<Seen>)> {
    let (folder, real) = install_folder(exe)?;
    let path = folder.join(SHIPPED_DIR).join(SHIPPED_NAME);
    let not = match std::fs::canonicalize(&path) {
        Err(_) => Some(Seen::Absent),
        Ok(file) if !file.starts_with(&real) => Some(Seen::LeadsOutside),
        Ok(file) => (!is_file(&file)).then_some(Seen::Absent),
    };
    Some((path, not))
}

fn is_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file())
}

/// Run a place's ffmpeg `-version`.
async fn look(path: &Path) -> Seen {
    let args = ["-hide_banner".to_string(), "-version".to_string()];
    match probe::run(path, &args, LIST_TIMEOUT).await {
        Ok(ran) if ran.success => Seen::Runs(String::from_utf8_lossy(&ran.stdout).lines().next().and_then(FfmpegRelease::from_version_line)),
        Ok(_) | Err(_) => Seen::DoesNotRun,
    }
}

/// Search beside the worker `exe`, then at `image`.
async fn search(exe: Option<PathBuf>, image: Option<PathBuf>) -> Search {
    let places = tokio::task::spawn_blocking(move || {
        let image = image.map(|path| {
            let not = (!is_file(&path)).then_some(Seen::Absent);
            (path, not)
        });
        exe.as_deref().and_then(shipped).into_iter().chain(image).collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();
    let mut looked = Vec::with_capacity(places.len());
    for (path, not) in places {
        let seen = match not {
            Some(not) => not,
            None => look(&path).await,
        };
        looked.push((path, seen));
        // The next is only looked at when this one falls short.
        if matches!(seen, Seen::Runs(Some(release)) if release.meets_floor()) {
            break;
        }
    }
    Search { looked }
}

/// Search for Scryer's ffmpeg by the order above.
pub async fn discover() -> Search {
    let image = cfg!(target_os = "linux").then(|| PathBuf::from(IMAGE_FFMPEG));
    search(std::env::current_exe().ok(), image).await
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
    fn the_first_at_the_floor_wins_else_the_first_that_runs_else_none() {
        let (one, two) = (Path::new("one"), Path::new("two"));
        let of = |a, b| Search { looked: vec![(one.into(), a), (two.into(), b)] };
        let (old, new) = (Seen::Runs(Some(OLD)), Seen::Runs(Some(NEW)));
        for (a, b, found) in [
            (new, new, Some(one)),
            (old, new, Some(two)),
            (Seen::Absent, new, Some(two)),
            (Seen::DoesNotRun, new, Some(two)),
            (Seen::LeadsOutside, new, Some(two)),
            // A release that cannot be read does not meet the floor.
            (Seen::Runs(None), new, Some(two)),
            // None at the floor: the first that runs, reported too old.
            (old, old, Some(one)),
            (Seen::Absent, old, Some(two)),
            (Seen::Absent, Seen::DoesNotRun, None),
        ] {
            let search = of(a, b);
            assert_eq!(search.found(), found, "{a:?} {b:?}");
            assert_eq!(search.path(), found.unwrap_or(one), "{a:?} {b:?}");
        }
        // What leads out of the worker's folder is never given to a probe.
        assert_eq!(of(Seen::LeadsOutside, Seen::Absent).path(), two);
        assert_eq!(Search { looked: vec![(one.into(), Seen::LeadsOutside)] }.path(), PathBuf::new());
        assert_eq!(Search { looked: vec![] }.path(), PathBuf::new());
    }

    #[test]
    fn what_was_looked_at_is_said_when_nothing_is_found() {
        let said = Search { looked: vec![("/synthetic/ffmpeg/ffmpeg".into(), Seen::DoesNotRun), (IMAGE_FFMPEG.into(), Seen::Absent)] }.nothing_found();
        assert!(said.contains("/synthetic/ffmpeg/ffmpeg does not run on this host"), "{said}");
        assert!(said.contains("/opt/scryer/bin/ffmpeg is not there") && said.contains("--ffmpeg"), "{said}");
    }

    /// An install folder with a worker in it, and a stand-in ffmpeg at a
    /// path that says it is `version`, or fails when that is `None`.
    #[cfg(unix)]
    fn put(path: &Path, version: Option<&str>) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let does = version.map_or("exit 127".to_string(), |v| format!("echo 'ffmpeg version {v} Copyright (c) 2000-2026 the FFmpeg developers'"));
        std::fs::write(path, format!("#!/bin/sh\n{does}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_shipped_ffmpeg_comes_first_then_the_image_s_and_nothing_else() {
        let dir = std::fs::canonicalize(crate::testutil::temp("ffmpeg-search")).unwrap();
        let (exe, image) = (dir.join("install/worker"), dir.join("image/ffmpeg"));
        std::fs::create_dir_all(dir.join("install")).unwrap();
        std::fs::write(&exe, b"").unwrap();
        let beside = dir.join("install/ffmpeg/ffmpeg");
        let run = || search(Some(exe.clone()), Some(image.clone()));
        let fork = Seen::Runs(Some(FfmpegRelease { major: 9, minor: 1 }));

        // Neither: nothing runs, and the place the shipped one belongs is
        // what a later probe tries.
        let none = run().await;
        assert_eq!(none.looked, [(beside.clone(), Seen::Absent), (image.clone(), Seen::Absent)]);
        assert_eq!((none.found(), none.path()), (None, beside.clone()));

        put(&image, Some("n9.1-scryer.7-scryer"));
        assert_eq!(run().await.found(), Some(image.as_path()));

        // Shipped, but the host cannot run it.
        put(&beside, None);
        let broken = run().await;
        assert_eq!(broken.looked, [(beside.clone(), Seen::DoesNotRun), (image.clone(), fork)]);
        assert_eq!(broken.found(), Some(image.as_path()));

        put(&beside, Some("n9.1-scryer.7-scryer"));
        assert_eq!(run().await.looked, [(beside.clone(), fork)], "the image's is not looked at");

        // The worker started through a link elsewhere: its own folder counts.
        let link = dir.join("bin-worker");
        std::os::unix::fs::symlink(&exe, &link).unwrap();
        assert_eq!(search(Some(link), None).await.found(), Some(beside.as_path()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_shipped_path_that_leads_out_of_the_install_folder_is_not_run() {
        let dir = std::fs::canonicalize(crate::testutil::temp("ffmpeg-outside")).unwrap();
        let (exe, outside) = (dir.join("install/worker"), dir.join("elsewhere/ffmpeg"));
        std::fs::create_dir_all(dir.join("install/ffmpeg")).unwrap();
        std::fs::write(&exe, b"").unwrap();
        put(&outside, Some("n9.1-scryer.7-scryer"));
        let beside = dir.join("install/ffmpeg/ffmpeg");
        std::os::unix::fs::symlink(&outside, &beside).unwrap();
        let s = search(Some(exe.clone()), None).await;
        assert_eq!(s.looked, [(beside.clone(), Seen::LeadsOutside)]);
        assert_eq!((s.found(), s.path()), (None, PathBuf::new()));
        // The folder itself being the link is the same.
        std::fs::remove_file(&beside).unwrap();
        std::fs::remove_dir(dir.join("install/ffmpeg")).unwrap();
        std::os::unix::fs::symlink(dir.join("elsewhere"), dir.join("install/ffmpeg")).unwrap();
        assert_eq!(search(Some(exe), None).await.looked, [(beside, Seen::LeadsOutside)]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
