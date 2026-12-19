//! Drives whose disc the system mounts itself (macOS and Windows). The
//! platform reports its optical drives and what each holds; this backend
//! gives each an opaque id and a generation per insertion, and reads
//! navigation through the mounted volume. It never mounts or unmounts.
//!
//! A poll asks the platform only for drive and media identity, which does
//! not spin the disc. The volume itself is looked at once per insertion,
//! for its access, label and format, and again only when a pass reads it.
use std::collections::HashMap;
use std::fs;
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use scryer_transcode_command::{DiscFile, MAX_DISC_FILES};
use scryer_transcode_link::checkin::{DiscFormat, Drive, DriveState, MAX_DEVICES};
use scryer_transcode_link::messages::PassEnd::{self, PassDiscUnreadable as Invalid};
use tokio::sync::watch;

use crate::reader::DriveTarget;
use crate::{DiscFolder, DriveBackend, navigation::contents_required, opaque_id};

/// A disc's file tree under a directory, for navigation. Links, odd names
/// and anything but regular files are refused; only the navigation files'
/// contents are ever opened.
pub(crate) struct Tree {
    pub(crate) root: PathBuf,
}

fn selected_directory(path: &str) -> bool {
    let p = path.to_ascii_uppercase();
    matches!(p.as_str(), "BDMV" | "VIDEO_TS" | "BDMV/PLAYLIST" | "BDMV/CLIPINF" | "BDMV/META" | "BDMV/STREAM" | "BDMV/BDJO") || p.starts_with("BDMV/META/")
}

impl DiscFolder for Tree {
    fn list(&self, cancelled: &dyn Fn() -> bool) -> Result<Vec<DiscFile>, PassEnd> {
        let mut pending = vec![String::new()];
        let mut files = Vec::new();
        let mut directories = 0;
        while let Some(prefix) = pending.pop() {
            for file in fs::read_dir(self.root.join(&prefix)).map_err(|_| Invalid)? {
                if cancelled() {
                    return Err(PassEnd::PassCancelled);
                }
                let file = file.map_err(|_| Invalid)?;
                let name = file.file_name().into_string().map_err(|_| Invalid)?;
                let path = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
                let kind = file.file_type().map_err(|_| Invalid)?;
                if kind.is_symlink() || !crate::navigation::valid_path(&path) {
                    return Err(Invalid);
                }
                if kind.is_dir() && selected_directory(&path) {
                    directories += 1;
                    if directories > MAX_DISC_FILES {
                        return Err(PassEnd::PassDiscTooLarge);
                    }
                    pending.push(path);
                } else if !kind.is_dir() && contents_required(&path).is_some() {
                    if !kind.is_file() {
                        return Err(Invalid);
                    }
                    if files.len() == MAX_DISC_FILES {
                        return Err(PassEnd::PassDiscTooLarge);
                    }
                    files.push(DiscFile { path, length: file.metadata().map_err(|_| Invalid)?.len() });
                }
            }
        }
        Ok(files)
    }

    fn read(&self, path: &str) -> Result<Box<dyn Read>, PassEnd> {
        if contents_required(path) != Some(true) {
            return Err(Invalid);
        }
        Ok(Box::new(fs::File::open(self.root.join(path)).map_err(|_| Invalid)?))
    }
}

/// What a platform reports for one optical drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Seen {
    /// The platform's identity for the drive, stable while it stays
    /// attached. Hashed into the drive id; never sent.
    pub key: String,
    /// The name an operator gives `--optical-drive` for it, when the
    /// platform has a stable one (a drive letter).
    pub name: Option<String>,
    pub medium: Medium,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code, reason = "macOS reports neither a faulted drive nor a refused one"))]
pub(crate) enum Medium {
    Empty,
    /// A disc is in and not mounted yet.
    Loading,
    Faulted,
    PermissionDenied,
    Unavailable,
    Mounted {
        /// Changes with every insertion; the platform's own media serial.
        insertion: u64,
        /// The mounted volume's root.
        root: PathBuf,
        /// The device a reader is given for this disc.
        device: PathBuf,
        /// The platform's own media facts, when it has them.
        formats: Option<Vec<DiscFormat>>,
        label: Option<String>,
    },
}

/// The platform side, behind a seam so the logic here is tested without a
/// drive.
pub(crate) trait Platform: Send + Sync + 'static {
    /// The optical drives present, at most a few. Must not spin a disc.
    fn drives(&self) -> Vec<Seen>;
    /// The volume label, when the platform did not give one with the
    /// medium. Called once per insertion.
    fn label(&self, _root: &Path) -> Option<String> {
        None
    }
    fn eject(&self, key: &str) -> io::Result<()>;
}

/// What is kept per drive between polls: in memory only.
#[derive(Default)]
struct Track {
    insertion: Option<u64>,
    generation: u64,
    access: Option<DriveState>,
    formats: Vec<DiscFormat>,
    label: Option<String>,
}

pub(crate) struct Volumes<P> {
    platform: P,
    allowed: Vec<String>,
    /// macOS: one drive only, as no reader can be told which of several.
    single: bool,
    tracks: Mutex<HashMap<String, Track>>,
    changes: watch::Sender<u64>,
}

/// The current state of one drive, with what a pass needs from it.
struct Current {
    drive: Drive,
    key: String,
    mounted: Option<(PathBuf, PathBuf)>,
}

/// The volume's access, from opening its root once. A volume the worker's
/// user may not read is `PermissionDenied`.
fn access(root: &Path) -> DriveState {
    match fs::read_dir(root) {
        Ok(_) => DriveState::Ready,
        Err(e) if e.kind() == ErrorKind::PermissionDenied => DriveState::PermissionDenied,
        Err(e) if e.kind() == ErrorKind::NotFound => DriveState::Loading,
        Err(_) => DriveState::Faulted,
    }
}

/// The disc's format from its top-level folders, when the platform has no
/// media facts: one look per insertion.
fn formats_of(root: &Path) -> Vec<DiscFormat> {
    let is_dir = |name: &str| fs::symlink_metadata(root.join(name)).is_ok_and(|m| m.is_dir());
    let mut formats = Vec::new();
    if is_dir("BDMV") {
        formats.push(DiscFormat::BluRay);
    }
    if is_dir("VIDEO_TS") {
        formats.push(DiscFormat::Dvd);
    }
    formats
}

fn same_name(allowed: &str, name: &str) -> bool {
    let trim = |s: &str| s.trim_end_matches(['\\', '/']).to_ascii_uppercase();
    trim(allowed) == trim(name)
}

impl<P: Platform> Volumes<P> {
    /// No I/O here: the platform is first asked on the first poll. The
    /// platform rings `changes` for its own change events.
    pub(crate) fn new(platform: P, allowed: Vec<String>, single: bool, changes: watch::Sender<u64>) -> Self {
        Self { platform, allowed, single, tracks: Mutex::default(), changes }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Track>> {
        self.tracks.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn current(&self) -> Vec<Current> {
        let mut seen: Vec<Seen> = self.platform.drives();
        if !self.allowed.is_empty() {
            seen.retain(|s| s.name.as_deref().is_some_and(|n| self.allowed.iter().any(|a| same_name(a, n))));
        }
        seen.truncate(MAX_DEVICES);
        let several = self.single && seen.len() > 1;
        let mut tracks = self.lock();
        let before = tracks.values().map(|t| t.generation).sum::<u64>();
        let out = seen.into_iter().map(|s| self.describe(&mut tracks, s, several)).collect();
        if tracks.values().map(|t| t.generation).sum::<u64>() != before {
            self.changes.send_modify(|rev| *rev = rev.wrapping_add(1));
        }
        out
    }

    fn describe(&self, tracks: &mut HashMap<String, Track>, seen: Seen, several: bool) -> Current {
        let id = opaque_id(seen.key.as_bytes());
        let track = tracks.entry(seen.key.clone()).or_default();
        let mut drive = Drive { id, state: DriveState::Unavailable, generation: track.generation, formats: Vec::new(), label: None };
        let mut mounted = None;
        let insertion = match &seen.medium {
            Medium::Mounted { insertion, .. } => Some(*insertion),
            _ => None,
        };
        if insertion.is_some() && insertion != track.insertion {
            track.generation += 1;
            track.access = None;
        }
        track.insertion = insertion;
        drive.generation = track.generation;
        drive.state = match seen.medium {
            Medium::Empty => DriveState::Empty,
            Medium::Loading => DriveState::Loading,
            Medium::Faulted => DriveState::Faulted,
            Medium::PermissionDenied => DriveState::PermissionDenied,
            Medium::Unavailable => DriveState::Unavailable,
            Medium::Mounted { root, device, formats, label, .. } => {
                // Only a readable volume is remembered: one not there yet,
                // or not readable yet, is looked at again next time.
                if track.access != Some(DriveState::Ready) {
                    let state = access(&root);
                    if state == DriveState::Ready {
                        track.formats = formats.unwrap_or_else(|| formats_of(&root));
                        track.label =
                            label.or_else(|| self.platform.label(&root)).filter(|l| !l.is_empty() && l.len() <= 256 && !l.chars().any(char::is_control));
                    }
                    track.access = Some(state);
                }
                match track.access {
                    Some(DriveState::Ready) => {
                        drive.formats = track.formats.clone();
                        drive.label = track.label.clone();
                        mounted = Some((root, device));
                        DriveState::Ready
                    }
                    Some(state) => state,
                    None => DriveState::Loading,
                }
            }
        };
        if several {
            drive.state = DriveState::Unavailable;
            mounted = None;
        }
        Current { drive, key: seen.key, mounted }
    }

    fn find(&self, drive: &str) -> Option<Current> {
        self.current().into_iter().find(|c| c.drive.id == drive)
    }

    fn mounted(&self, drive: &str, generation: u64) -> Result<(PathBuf, PathBuf), PassEnd> {
        let current = self.find(drive).ok_or(PassEnd::PassDiscRemoved)?;
        crate::disc_end(&current.drive, generation)?;
        current.mounted.ok_or(PassEnd::PassDiscUnreadable)
    }
}

impl<P: Platform> DriveBackend for Volumes<P> {
    fn list(&self) -> Vec<Drive> {
        self.current().into_iter().map(|c| c.drive).collect()
    }

    fn state(&self, drive: &str) -> Option<Drive> {
        self.find(drive).map(|c| c.drive)
    }

    fn watch(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    fn open(&self, drive: &str, generation: u64) -> Result<Box<dyn DiscFolder>, PassEnd> {
        let (root, _) = self.mounted(drive, generation)?;
        Ok(Box::new(Tree { root }))
    }

    fn target(&self, drive: &str, generation: u64) -> Result<DriveTarget, PassEnd> {
        let (_, device) = self.mounted(drive, generation)?;
        Ok(DriveTarget { drive: drive.to_owned(), generation, device, generic: None, listed_bytes: 0 })
    }

    fn eject(&self, drive: &str, generation: u64) -> Result<(), &'static str> {
        let current = self.find(drive).ok_or("OPTICAL_DRIVE_NOT_FOUND")?;
        crate::eject_checked(&current.drive, generation, || self.platform.eject(&current.key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[derive(Default)]
    struct Synthetic {
        drives: Mutex<Vec<Seen>>,
        labels: Mutex<u32>,
        ejected: Mutex<Vec<String>>,
        eject_error: Mutex<Option<ErrorKind>>,
    }

    impl Platform for Arc<Synthetic> {
        fn drives(&self) -> Vec<Seen> {
            self.drives.lock().unwrap().clone()
        }
        fn label(&self, _root: &Path) -> Option<String> {
            *self.labels.lock().unwrap() += 1;
            Some("SYNTHETIC_LABEL".into())
        }
        fn eject(&self, key: &str) -> io::Result<()> {
            if let Some(kind) = *self.eject_error.lock().unwrap() {
                return Err(kind.into());
            }
            self.ejected.lock().unwrap().push(key.to_owned());
            Ok(())
        }
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("scryer-txc-volume-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn mounted(insertion: u64, root: &Path) -> Medium {
        Medium::Mounted { insertion, root: root.to_owned(), device: PathBuf::from("SYNTHETIC-DEVICE"), formats: None, label: None }
    }

    fn seen(key: &str, name: Option<&str>, medium: Medium) -> Seen {
        Seen { key: key.into(), name: name.map(Into::into), medium }
    }

    #[test]
    fn each_insertion_is_a_new_generation_and_the_volume_is_looked_at_once() {
        let dir = temp("generations");
        let disc = dir.join("volume");
        fs::create_dir_all(disc.join("BDMV/STREAM")).unwrap();
        fs::write(disc.join("BDMV/index.bdmv"), b"INDX0200").unwrap();
        fs::write(disc.join("BDMV/STREAM/00001.m2ts"), vec![0; 64]).unwrap();
        let platform = Arc::new(Synthetic::default());
        *platform.drives.lock().unwrap() = vec![seen("synthetic-drive-key", Some("E:"), Medium::Empty)];
        let volumes = Volumes::new(platform.clone(), Vec::new(), false, watch::Sender::default());
        let mut changes = volumes.watch();

        let empty = volumes.list();
        assert_eq!(empty.len(), 1);
        assert_eq!((empty[0].state, empty[0].generation), (DriveState::Empty, 0));
        let id = empty[0].id.clone();
        assert_eq!(id, opaque_id(b"synthetic-drive-key"));
        assert!(!id.contains("E:") && !id.contains("synthetic"), "the id carries no device name");

        platform.drives.lock().unwrap()[0].medium = mounted(7, &disc);
        let ready = volumes.state(&id).unwrap();
        assert_eq!((ready.state, ready.generation), (DriveState::Ready, 1));
        assert_eq!(ready.formats, [DiscFormat::BluRay]);
        assert_eq!(ready.label.as_deref(), Some("SYNTHETIC_LABEL"));
        assert!(changes.has_changed().unwrap(), "a new disc rings the inventory");
        changes.mark_unchanged();
        for _ in 0..3 {
            assert_eq!(volumes.state(&id).unwrap().generation, 1);
        }
        assert_eq!(*platform.labels.lock().unwrap(), 1, "the volume is looked at once per insertion");
        assert!(!changes.has_changed().unwrap(), "an unchanged poll rings nothing");

        let folder = volumes.open(&id, 1).unwrap();
        let files = folder.list(&|| false).unwrap();
        assert_eq!(files.len(), 2);
        assert!(matches!(folder.read("BDMV/STREAM/00001.m2ts"), Err(Invalid)), "streams are never opened");
        assert!(matches!(volumes.open(&id, 0), Err(PassEnd::PassDiscChanged)));
        let target = volumes.target(&id, 1).unwrap();
        assert_eq!((target.device, target.generic), (PathBuf::from("SYNTHETIC-DEVICE"), None));

        // The same disc taken out and put back is a new insertion, even
        // where the platform's serial would repeat.
        platform.drives.lock().unwrap()[0].medium = Medium::Empty;
        assert_eq!(volumes.state(&id).unwrap().state, DriveState::Empty);
        assert!(matches!(volumes.open(&id, 1), Err(PassEnd::PassDiscRemoved)));
        platform.drives.lock().unwrap()[0].medium = mounted(7, &disc);
        assert_eq!(volumes.state(&id).unwrap().generation, 2);
        // A swap between two polls changes the serial.
        platform.drives.lock().unwrap()[0].medium = mounted(8, &disc);
        assert_eq!(volumes.state(&id).unwrap().generation, 3);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn permission_unavailable_and_faulted_stay_distinct() {
        let dir = temp("states");
        let platform = Arc::new(Synthetic::default());
        *platform.drives.lock().unwrap() = vec![
            seen("a", None, Medium::PermissionDenied),
            seen("b", None, Medium::Unavailable),
            seen("c", None, Medium::Faulted),
            seen("d", None, Medium::Loading),
            // Mounted where nothing is yet: still loading, looked at again.
            seen("e", None, mounted(1, &dir.join("not-there-yet"))),
        ];
        let volumes = Volumes::new(platform.clone(), Vec::new(), false, watch::Sender::default());
        let states: Vec<_> = volumes.list().into_iter().map(|d| d.state).collect();
        assert_eq!(states, [DriveState::PermissionDenied, DriveState::Unavailable, DriveState::Faulted, DriveState::Loading, DriveState::Loading]);
        fs::create_dir_all(dir.join("not-there-yet/VIDEO_TS")).unwrap();
        let now = volumes.list().pop().unwrap();
        assert_eq!((now.state, now.generation, now.formats), (DriveState::Ready, 1, vec![DiscFormat::Dvd]));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = dir.join("locked");
            fs::create_dir(&locked).unwrap();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
            // Root can read anything; the check is only meaningful otherwise.
            if fs::read_dir(&locked).is_err() {
                platform.drives.lock().unwrap()[0].medium = mounted(1, &locked);
                assert_eq!(volumes.list()[0].state, DriveState::PermissionDenied);
            }
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_single_drive_platform_refuses_several_and_the_allow_list_uses_names() {
        let dir = temp("single");
        let platform = Arc::new(Synthetic::default());
        *platform.drives.lock().unwrap() = vec![seen("a", None, mounted(1, &dir)), seen("b", None, Medium::Empty)];
        let single = Volumes::new(platform.clone(), Vec::new(), true, watch::Sender::default());
        assert!(single.list().iter().all(|d| d.state == DriveState::Unavailable));
        assert!(single.open(&opaque_id(b"a"), 1).is_err());
        platform.drives.lock().unwrap().pop();
        assert_eq!(single.list()[0].state, DriveState::Ready);

        *platform.drives.lock().unwrap() = vec![seen("a", Some("D:"), Medium::Empty), seen("b", Some("E:"), Medium::Empty), seen("c", None, Medium::Empty)];
        let listed =
            |allowed: &[&str]| Volumes::new(platform.clone(), allowed.iter().map(|s| s.to_string()).collect(), false, watch::Sender::default()).list().len();
        assert_eq!(listed(&[]), 3);
        assert_eq!(listed(&["e:\\"]), 1);
        assert_eq!(listed(&["D:", "E:"]), 2);
        assert_eq!(listed(&["F:"]), 0, "a drive with no name is never allowed by one");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_tray_opens_only_for_the_ready_disc_the_caller_saw() {
        let dir = temp("eject");
        let platform = Arc::new(Synthetic::default());
        *platform.drives.lock().unwrap() = vec![seen("synthetic-key", None, mounted(1, &dir))];
        let volumes = Volumes::new(platform.clone(), Vec::new(), false, watch::Sender::default());
        let id = volumes.list()[0].id.clone();
        assert_eq!(volumes.eject(&id, 0), Err("OPTICAL_DISC_CHANGED"));
        assert_eq!(volumes.eject("other", 1), Err("OPTICAL_DRIVE_NOT_FOUND"));
        assert!(platform.ejected.lock().unwrap().is_empty());
        *platform.eject_error.lock().unwrap() = Some(ErrorKind::ResourceBusy);
        assert_eq!(volumes.eject(&id, 1), Err("OPTICAL_DRIVE_BUSY"));
        *platform.eject_error.lock().unwrap() = None;
        assert_eq!(volumes.eject(&id, 1), Ok(()));
        assert_eq!(*platform.ejected.lock().unwrap(), ["synthetic-key"]);
        fs::remove_dir_all(dir).unwrap();
    }
}
