//! Drives whose disc the system mounts itself (macOS and Windows). The
//! platform reports its optical drives and what each holds; this backend
//! gives each an opaque id and a generation per insertion, and reads
//! navigation through the mounted volume. It never mounts or unmounts.
//!
//! A poll asks the platform only for drive and media identity, which does
//! not spin the disc. The volume itself is looked at once per insertion,
//! for its access, label, format and kind ([`crate::disc_kind`]), and again only when a pass reads it.
use std::collections::HashMap;
use std::fs;
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use scryer_transcode_command::{DiscFile, MAX_DISC_FILES};
use scryer_transcode_link::checkin::{DiscFormat, DiscKind, Drive, DriveState, MAX_DEVICES};
use scryer_transcode_link::messages::EjectRefusal;
use scryer_transcode_link::messages::PassEnd::{self, PassDiscUnreadable as Invalid};
use scryer_transcode_link::navigation_fault::{IoFault, NavigationFault, NavigationFaultKind as Fault};
use tokio::sync::watch;

use crate::reader::DriveTarget;
use crate::unread::io_fault;
use crate::{DiscFolder, DriveBackend, Unread, navigation::contents_required, opaque_id};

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
    fn list(&self, cancelled: &dyn Fn() -> bool) -> Result<Vec<DiscFile>, Unread> {
        let refused = |kind, path: &str| Unread::new(Invalid, kind).at(path);
        let mut pending = vec![String::new()];
        let mut files = Vec::new();
        let mut directories = 0;
        while let Some(prefix) = pending.pop() {
            for file in fs::read_dir(self.root.join(&prefix)).map_err(|e| refused(Fault::FolderNotListed, &prefix).by(&e))? {
                if cancelled() {
                    return Err(PassEnd::PassCancelled.into());
                }
                let file = file.map_err(|e| refused(Fault::ListingCutShort, &prefix).by(&e))?;
                let name = file.file_name().into_string().map_err(|_| refused(Fault::NameNotUnicode, &prefix))?;
                let path = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
                let kind = file.file_type().map_err(|e| refused(Fault::EntryNotRead, &path).by(&e))?;
                if kind.is_symlink() {
                    return Err(refused(Fault::LinkRefused, &path));
                }
                if !crate::navigation::valid_path(&path) {
                    return Err(refused(Fault::NameRefused, &path));
                }
                if kind.is_dir() && selected_directory(&path) {
                    directories += 1;
                    if directories > MAX_DISC_FILES {
                        return Err(Unread::new(PassEnd::PassDiscTooLarge, Fault::TooManyFolders));
                    }
                    pending.push(path);
                } else if !kind.is_dir() && contents_required(&path).is_some() {
                    if !kind.is_file() {
                        return Err(refused(Fault::NotARegularFile, &path));
                    }
                    if files.len() == MAX_DISC_FILES {
                        return Err(Unread::new(PassEnd::PassDiscTooLarge, Fault::TooManyFiles));
                    }
                    let length = file.metadata().map_err(|e| refused(Fault::LengthNotRead, &path).by(&e))?.len();
                    files.push(DiscFile { path, length });
                }
            }
        }
        Ok(files)
    }

    fn read(&self, path: &str) -> Result<Box<dyn Read>, Unread> {
        if contents_required(path) != Some(true) {
            return Err(Unread::new(Invalid, Fault::FileNotNavigation).at(path));
        }
        Ok(Box::new(fs::File::open(self.root.join(path)).map_err(|e| Unread::new(Invalid, Fault::FileNotOpened).at(path).by(&e))?))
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
    /// What the platform answered when that is why no disc is mounted.
    pub io: Option<IoFault>,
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
    /// The optical drives attached, each by its [`Seen::name`]. Asks nothing
    /// of a medium and starts nothing.
    fn attached(&self) -> Vec<Option<String>>;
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
    /// Why the volume's root could not be looked at, when `access` says so.
    unlisted: Option<IoFault>,
    formats: Vec<DiscFormat>,
    label: Option<String>,
    kind: Option<DiscKind>,
    /// Held by whoever looks at the volume: others who ask of this drive
    /// wait for that look, and it is not done twice.
    looking: Arc<Mutex<()>>,
}

/// What one look at a volume found.
struct Look {
    access: DriveState,
    unlisted: Option<IoFault>,
    /// What it holds, when it is readable.
    found: Option<Found>,
}

struct Found {
    formats: Vec<DiscFormat>,
    label: Option<String>,
    kind: Option<DiscKind>,
}

pub(crate) struct Volumes<P> {
    platform: P,
    allowed: Vec<String>,
    /// Never held while a volume is looked at: one drive that does not
    /// answer keeps nobody from the others.
    tracks: Mutex<HashMap<String, Track>>,
    changes: watch::Sender<u64>,
}

/// The current state of one drive, with what a pass needs from it.
struct Current {
    drive: Drive,
    /// What the system answered when that is why the drive is not ready.
    why: Option<NavigationFault>,
    key: String,
    mounted: Option<(PathBuf, PathBuf)>,
}

/// The volume's access, from opening its root once. A volume the worker's
/// user may not read is `PermissionDenied`. With the system's error when it
/// could not be opened.
///
/// On macOS this is the first thing done with a disc that the person has to
/// allow: the system asks them then, once for the app the worker runs in,
/// and the call waits for their answer.
fn access(root: &Path) -> (DriveState, Option<IoFault>) {
    let Err(e) = fs::read_dir(root) else { return (DriveState::Ready, None) };
    (not_listed(&e), Some(io_fault(&e)))
}

/// What a volume whose root could not be listed is. An account's missing
/// rights (`EACCES`) and a person's refusal on macOS (`EPERM`) are one kind.
fn not_listed(error: &io::Error) -> DriveState {
    match error.kind() {
        ErrorKind::PermissionDenied => DriveState::PermissionDenied,
        ErrorKind::NotFound => DriveState::Loading,
        _ => DriveState::Faulted,
    }
}

fn same_name(allowed: &str, name: &str) -> bool {
    let trim = |s: &str| s.trim_end_matches(['\\', '/']).to_ascii_uppercase();
    trim(allowed) == trim(name)
}

impl<P: Platform> Volumes<P> {
    /// No I/O here: the platform is first asked on the first poll. The
    /// platform rings `changes` for its own change events.
    pub(crate) fn new(platform: P, allowed: Vec<String>, changes: watch::Sender<u64>) -> Self {
        Self { platform, allowed, tracks: Mutex::default(), changes }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Track>> {
        self.tracks.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether the operator's list of drives, if there is one, has this.
    fn allows(&self, name: Option<&str>) -> bool {
        self.allowed.is_empty() || name.is_some_and(|n| self.allowed.iter().any(|a| same_name(a, n)))
    }

    /// The drives present that the operator lets be used.
    fn seen(&self) -> Vec<Seen> {
        let mut seen: Vec<Seen> = self.platform.drives();
        seen.retain(|s| self.allows(s.name.as_deref()));
        seen.truncate(MAX_DEVICES);
        seen
    }

    /// The current state of each drive in `seen`. Rings when a disc went in.
    fn current(&self, seen: Vec<Seen>) -> Vec<Current> {
        let mut inserted = false;
        let out = seen.into_iter().map(|s| self.describe(s, &mut inserted)).collect();
        if inserted {
            self.changes.send_modify(|rev| *rev = rev.wrapping_add(1));
        }
        out
    }

    /// The state of one drive; `inserted` is set when its disc is new.
    fn describe(&self, seen: Seen, inserted: &mut bool) -> Current {
        let id = opaque_id(seen.key.as_bytes());
        let mut drive = Drive { id, state: DriveState::Unavailable, generation: 0, formats: Vec::new(), label: None, disc_kind: None };
        let mut mounted = None;
        let mut why = seen.io.map(|io| NavigationFault { io: Some(io), ..NavigationFault::new(Fault::DriveNotReady) });
        let insertion = match &seen.medium {
            Medium::Mounted { insertion, .. } => Some(*insertion),
            Medium::Empty | Medium::Loading | Medium::Faulted | Medium::PermissionDenied | Medium::Unavailable => None,
        };
        let (generation, looking) = {
            let mut tracks = self.lock();
            let track = tracks.entry(seen.key.clone()).or_default();
            if insertion.is_some() && insertion != track.insertion {
                track.generation += 1;
                track.access = None;
                *inserted = true;
            }
            track.insertion = insertion;
            (track.generation, track.looking.clone())
        };
        drive.generation = generation;
        drive.state = match seen.medium {
            Medium::Empty => DriveState::Empty,
            Medium::Loading => DriveState::Loading,
            Medium::Faulted => DriveState::Faulted,
            Medium::PermissionDenied => DriveState::PermissionDenied,
            Medium::Unavailable => DriveState::Unavailable,
            Medium::Mounted { root, device, formats, label, .. } => {
                self.look_once(&seen.key, generation, &looking, &root, formats, label);
                let tracks = self.lock();
                match tracks.get(&seen.key) {
                    Some(track) if track.generation == generation => {
                        why = track.unlisted.map(|io| NavigationFault { io: Some(io), ..NavigationFault::new(Fault::FolderNotListed) });
                        match track.access {
                            Some(DriveState::Ready) => {
                                drive.formats = track.formats.clone();
                                drive.label = track.label.clone();
                                drive.disc_kind = track.kind.clone();
                                mounted = Some((root, device));
                                DriveState::Ready
                            }
                            Some(state) => state,
                            None => DriveState::Loading,
                        }
                    }
                    // Another disc went in meanwhile: that one is looked at
                    // next time.
                    newer => {
                        drive.generation = newer.map_or(generation, |track| track.generation);
                        DriveState::Loading
                    }
                }
            }
        };
        Current { drive, why, key: seen.key, mounted }
    }

    /// Look at the volume at `root`, the disc `generation` of the drive
    /// `key`, unless that was done: only a readable volume is remembered, and
    /// one not there yet, or not readable yet, is looked at again next time.
    fn look_once(&self, key: &str, generation: u64, looking: &Mutex<()>, root: &Path, formats: Option<Vec<DiscFormat>>, label: Option<String>) {
        let _one = looking.lock().unwrap_or_else(|e| e.into_inner());
        if self.lock().get(key).is_none_or(|track| track.generation != generation || track.access == Some(DriveState::Ready)) {
            return;
        }
        let Look { access, unlisted, found } = self.look_at(root, formats, label);
        let mut tracks = self.lock();
        let Some(track) = tracks.get_mut(key).filter(|track| track.generation == generation) else { return };
        track.access = Some(access);
        track.unlisted = unlisted;
        if let Some(Found { formats, label, kind }) = found {
            track.formats = formats;
            track.label = label;
            track.kind = kind;
        }
    }

    /// The volume at `root`, with what the platform told of it already. May
    /// wait for the drive as long as the system does.
    fn look_at(&self, root: &Path, formats: Option<Vec<DiscFormat>>, label: Option<String>) -> Look {
        let (access, unlisted) = access(root);
        let found = (access == DriveState::Ready).then(|| {
            let look = crate::disc_kind::look(root);
            Found {
                formats: formats.unwrap_or(look.formats),
                kind: look.kind,
                label: label.or_else(|| self.platform.label(root)).filter(|l| !l.is_empty() && l.len() <= 256 && !l.chars().any(char::is_control)),
            }
        });
        Look { access, unlisted, found }
    }

    /// The current state of `drive`; no other drive's volume is looked at.
    fn find(&self, drive: &str) -> Option<Current> {
        let seen = self.seen().into_iter().find(|s| opaque_id(s.key.as_bytes()) == drive)?;
        self.current(vec![seen]).pop()
    }

    fn mounted(&self, drive: &str, generation: u64) -> Result<(PathBuf, PathBuf), Unread> {
        let current = self.find(drive).ok_or_else(crate::gone)?;
        crate::disc_end(&current.drive, generation, current.why)?;
        current.mounted.ok_or_else(|| Unread::new(PassEnd::PassDiscUnreadable, Fault::VolumeNotMounted))
    }
}

impl<P: Platform> DriveBackend for Volumes<P> {
    fn present(&self) -> bool {
        self.platform.attached().iter().any(|name| self.allows(name.as_deref()))
    }

    fn list(&self) -> Vec<Drive> {
        self.current(self.seen()).into_iter().map(|c| c.drive).collect()
    }

    fn state(&self, drive: &str) -> Option<Drive> {
        self.find(drive).map(|c| c.drive)
    }

    fn look(&self, drive: &str) -> Option<(Drive, Option<NavigationFault>)> {
        self.find(drive).map(|c| (c.drive, c.why))
    }

    fn watch(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    fn open(&self, drive: &str, generation: u64) -> Result<Box<dyn DiscFolder>, Unread> {
        let (root, _) = self.mounted(drive, generation)?;
        Ok(Box::new(Tree { root }))
    }

    fn target(&self, drive: &str, generation: u64) -> Result<DriveTarget, Unread> {
        let (_, device) = self.mounted(drive, generation)?;
        Ok(DriveTarget { drive: drive.to_owned(), generation, device, generic: None, listed_bytes: 0, listed: Vec::new(), image: None })
    }

    fn eject(&self, drive: &str, generation: u64) -> Result<(), EjectRefusal> {
        let current = self.find(drive).ok_or(EjectRefusal::DriveNotFound)?;
        crate::eject_checked(&current.drive, generation, || self.platform.eject(&current.key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Synthetic {
        drives: Mutex<Vec<Seen>>,
        labels: Mutex<u32>,
        ejected: Mutex<Vec<String>>,
        eject_error: Mutex<Option<ErrorKind>>,
        /// Whose label is asked for, told on the first, and waits for the
        /// second to go.
        blocked: Mutex<Option<(PathBuf, std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
    }

    impl Platform for Arc<Synthetic> {
        fn attached(&self) -> Vec<Option<String>> {
            self.drives.lock().unwrap().iter().map(|s| s.name.clone()).collect()
        }
        fn drives(&self) -> Vec<Seen> {
            self.drives.lock().unwrap().clone()
        }
        fn label(&self, root: &Path) -> Option<String> {
            let blocked = self.blocked.lock().unwrap().take_if(|(at, ..)| at == root);
            if let Some((_, reached, open)) = blocked {
                reached.send(()).unwrap();
                let _ = open.recv();
            }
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
        Seen { key: key.into(), name: name.map(Into::into), medium, io: None }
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
        let volumes = Volumes::new(platform.clone(), Vec::new(), watch::Sender::default());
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
        assert_eq!((empty[0].disc_kind.clone(), ready.disc_kind), (None, Some(DiscKind::BlurayVideo)));
        // What is there is not looked at again for the same disc.
        fs::write(disc.join("BDMV/index.bdmv"), b"INDX0300").unwrap();
        assert!(changes.has_changed().unwrap(), "a new disc rings the inventory");
        changes.mark_unchanged();
        for _ in 0..3 {
            let again = volumes.state(&id).unwrap();
            assert_eq!((again.generation, again.disc_kind), (1, Some(DiscKind::BlurayVideo)));
        }
        assert_eq!(*platform.labels.lock().unwrap(), 1, "the volume is looked at once per insertion");
        assert!(!changes.has_changed().unwrap(), "an unchanged poll rings nothing");

        let folder = volumes.open(&id, 1).unwrap();
        let files = folder.list(&|| false).unwrap();
        assert_eq!(files.len(), 2);
        let stream = "BDMV/STREAM/00001.m2ts";
        assert_eq!(folder.read(stream).err(), Some(Unread::new(Invalid, Fault::FileNotNavigation).at(stream)), "streams are never opened");
        assert_eq!(volumes.open(&id, 0).err(), Some(Unread::new(PassEnd::PassDiscChanged, Fault::OtherDisc)));
        let target = volumes.target(&id, 1).unwrap();
        assert_eq!((target.device, target.generic), (PathBuf::from("SYNTHETIC-DEVICE"), None));

        // The same disc taken out and put back is a new insertion, even
        // where the platform's serial would repeat.
        platform.drives.lock().unwrap()[0].medium = Medium::Empty;
        let empty = volumes.state(&id).unwrap();
        assert_eq!((empty.state, empty.disc_kind), (DriveState::Empty, None));
        assert_eq!(volumes.open(&id, 1).err(), Some(Unread::new(PassEnd::PassDiscRemoved, Fault::NoDisc)));
        platform.drives.lock().unwrap()[0].medium = mounted(7, &disc);
        let next = volumes.state(&id).unwrap();
        assert_eq!((next.generation, next.disc_kind), (2, Some(DiscKind::UhdBlurayVideo)));
        // A swap between two polls changes the serial.
        platform.drives.lock().unwrap()[0].medium = mounted(8, &disc);
        assert_eq!(volumes.state(&id).unwrap().generation, 3);
        fs::remove_dir_all(dir).unwrap();
    }

    /// A volume that does not answer keeps only its own drive waiting.
    #[test]
    fn a_volume_that_does_not_answer_holds_up_no_other_drive() {
        use std::sync::mpsc;
        const BOUND: std::time::Duration = std::time::Duration::from_secs(60);
        let dir = temp("blocked");
        let (first, second) = (dir.join("first"), dir.join("second"));
        for disc in [&first, &second] {
            fs::create_dir_all(disc.join("VIDEO_TS")).unwrap();
        }
        let platform = Arc::new(Synthetic::default());
        *platform.drives.lock().unwrap() = vec![seen("a", None, mounted(1, &first)), seen("b", None, mounted(1, &second))];
        let ((reached, blocked), (open, gate)) = (mpsc::channel(), mpsc::channel());
        *platform.blocked.lock().unwrap() = Some((second, reached, gate));
        let volumes = Volumes::new(platform, Vec::new(), watch::Sender::default());
        std::thread::scope(|threads| {
            let both = threads.spawn(|| volumes.list());
            blocked.recv_timeout(BOUND).expect("the second volume is looked at");
            let (tell, told) = mpsc::channel();
            let state = &volumes;
            threads.spawn(move || tell.send(state.state(&opaque_id(b"a"))));
            let one = told.recv_timeout(BOUND);
            // Before any assertion: the threads end whatever it says.
            drop(open);
            let one = one.expect("the first drive answered beside it").unwrap();
            assert_eq!((one.state, one.generation), (DriveState::Ready, 1));
            let both = both.join().unwrap();
            assert_eq!(both.iter().map(|drive| (drive.state, drive.generation)).collect::<Vec<_>>(), [(DriveState::Ready, 1); 2]);
        });
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_drive_is_present_with_or_without_a_disc_and_only_if_it_is_allowed() {
        let platform = Arc::new(Synthetic::default());
        let volumes = |allowed: &[&str]| Volumes::new(platform.clone(), allowed.iter().map(ToString::to_string).collect(), watch::Sender::default());
        assert!(!volumes(&[]).present());
        *platform.drives.lock().unwrap() = vec![seen("synthetic-drive-key", Some("E:"), Medium::Empty)];
        assert!(volumes(&[]).present() && volumes(&["e:\\"]).present());
        assert!(!volumes(&["F:"]).present(), "not a drive the operator named");
        let mounted = mounted(1, Path::new("/synthetic/not-looked-at"));
        platform.drives.lock().unwrap()[0].medium = mounted;
        assert!(volumes(&[]).present());
        assert_eq!(*platform.labels.lock().unwrap(), 0, "no disc is looked at");
    }

    /// A person's refusal on macOS is `EPERM`, a missing right `EACCES`:
    /// both are for someone to allow, and neither is a fault of the disc.
    #[cfg(unix)]
    #[test]
    fn a_volume_that_was_not_allowed_is_no_faulted_one() {
        const EPERM: i32 = 1;
        const EIO: i32 = 5;
        const EACCES: i32 = 13;
        for (code, state) in [(EPERM, DriveState::PermissionDenied), (EACCES, DriveState::PermissionDenied), (EIO, DriveState::Faulted)] {
            assert_eq!(not_listed(&io::Error::from_raw_os_error(code)), state, "{code}");
        }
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
        let volumes = Volumes::new(platform.clone(), Vec::new(), watch::Sender::default());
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

    /// Why a drive is not ready is told with the system's answer: the media
    /// check's, or the one the volume's root gave.
    #[test]
    fn a_drive_that_is_not_ready_says_what_the_system_answered() {
        use scryer_transcode_link::navigation_fault::IoFaultKind;
        let dir = temp("not-ready");
        let crc = IoFault { kind: IoFaultKind::DeviceError, code: Some(23) };
        let platform = Arc::new(Synthetic::default());
        *platform.drives.lock().unwrap() = vec![
            Seen { io: Some(crc), ..seen("a", None, Medium::Faulted) },
            seen("b", None, mounted(1, &dir.join("not-there"))),
            Seen { io: Some(IoFault { kind: IoFaultKind::NoMedia, code: Some(1112) }), ..seen("c", None, Medium::Empty) },
        ];
        let volumes = Volumes::new(platform.clone(), Vec::new(), watch::Sender::default());
        let unread = |key: &[u8], generation| {
            let opened = volumes.open(&opaque_id(key), generation).err().unwrap();
            assert_eq!(volumes.target(&opaque_id(key), generation).err(), Some(opened.clone()));
            (opened.end, opened.fault.unwrap())
        };
        let not_ready = NavigationFault { state: Some(DriveState::Faulted), io: Some(crc), ..NavigationFault::new(Fault::DriveNotReady) };
        assert_eq!(unread(b"a", 0), (Invalid, not_ready));
        let (end, root) = unread(b"b", 1);
        assert_eq!((end, root.kind, root.file, root.state), (Invalid, Fault::FolderNotListed, None, Some(DriveState::Loading)));
        let io = root.io.unwrap();
        assert!(io.kind == IoFaultKind::NotFound && io.code.is_some());
        let (end, empty) = unread(b"c", 0);
        assert_eq!((end, empty.kind, empty.io.unwrap().code), (PassEnd::PassDiscRemoved, Fault::NoDisc, Some(1112)));
        assert_eq!(unread(b"other", 0), (PassEnd::PassDiscRemoved, NavigationFault::new(Fault::DriveGone)));
        // A volume that can be looked at after all says nothing of before.
        fs::create_dir_all(dir.join("not-there")).unwrap();
        assert!(volumes.open(&opaque_id(b"b"), 1).is_ok());
        assert_eq!(volumes.look(&opaque_id(b"b")).unwrap().1, None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn several_drives_each_report_their_own_disc_and_the_allow_list_uses_names() {
        let dir = temp("several");
        let platform = Arc::new(Synthetic::default());
        *platform.drives.lock().unwrap() = vec![seen("a", None, mounted(1, &dir)), seen("b", None, Medium::Empty)];
        let volumes = Volumes::new(platform.clone(), Vec::new(), watch::Sender::default());
        assert_eq!(volumes.list().iter().map(|d| d.state).collect::<Vec<_>>(), [DriveState::Ready, DriveState::Empty]);
        assert!(volumes.open(&opaque_id(b"a"), 1).is_ok());

        *platform.drives.lock().unwrap() = vec![seen("a", Some("D:"), Medium::Empty), seen("b", Some("E:"), Medium::Empty), seen("c", None, Medium::Empty)];
        let listed = |allowed: &[&str]| Volumes::new(platform.clone(), allowed.iter().map(|s| s.to_string()).collect(), watch::Sender::default()).list().len();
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
        let volumes = Volumes::new(platform.clone(), Vec::new(), watch::Sender::default());
        let id = volumes.list()[0].id.clone();
        assert_eq!(volumes.eject(&id, 0), Err(EjectRefusal::DiscChanged));
        assert_eq!(volumes.eject("other", 1), Err(EjectRefusal::DriveNotFound));
        assert!(platform.ejected.lock().unwrap().is_empty());
        *platform.eject_error.lock().unwrap() = Some(ErrorKind::ResourceBusy);
        assert_eq!(volumes.eject(&id, 1), Err(EjectRefusal::DriveBusy));
        *platform.eject_error.lock().unwrap() = None;
        assert_eq!(volumes.eject(&id, 1), Ok(()));
        assert_eq!(*platform.ejected.lock().unwrap(), ["synthetic-key"]);
        fs::remove_dir_all(dir).unwrap();
    }
}
