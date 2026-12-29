//! MakeMKV: the vendor's `makemkvcon`, unmodified, for Blu-ray, UHD and DVD.
//!
//! `makemkvcon backup --decrypt --noscan -r --progress=-same disc:<index> <into>`
//! with `HOME` set to the folder whose `.MakeMKV/settings.conf` was read for
//! the registration. It is run only for a read, and by its own library to
//! fetch a disc's menu clips ([`crate::menu_clips`]), and only with a
//! registration present; never for a version, a check or a probe.
//!
//! On Linux MakeMKV reads its registration key from `app_Key` in
//! `$HOME/.MakeMKV/settings.conf`. The registration a read uses, and the
//! home it is run with ([`MakeMkv::registration`]), is the first of: the
//! worker's own key, written by the worker into a home of its own
//! ([`KeyHome`]); a non-empty `app_Key` in the settings of the home the
//! operator gave it; the key Scryer handed, written into the worker's own
//! home. A key is never written into the operator's settings.
//!
//! On Windows it reads the key from the registry of the account it runs as,
//! one for every caller. The worker says what is there ([`KeyRegistry`]):
//! its own key, or a registration of the operator's, which it never
//! replaces. What is found decides on both: the operator's statement
//! (`stated_registered`) adds nothing there, so a worker that has no
//! registration says so and is handed Scryer's.
//!
//! On macOS its settings are the same file under the home's `Library`,
//! `$HOME/Library/MakeMKV/settings.conf`. A non-empty `app_Key` there is a
//! registration of the operator's, and so is the operator's statement. No
//! key is taken there and the check-in sends no `registration`, so a core
//! never hands one. Elsewhere only the statement counts.
//!
//! `backup` takes a drive only as MakeMKV's own index (`disc:<index>`); it
//! refuses `dev:<device>`. So each read first runs `makemkvcon -r --cache=1
//! info disc:9999`, which lists the drives without opening a disc, within
//! [`LISTING_BOUND`], and takes the index of the one `DRV:` line whose device
//! field is the drive's device path, byte for byte ([`Listing`]). A device
//! it does not list, lists more than once, or a listing that cannot be read
//! ends the read [`PassEnd::PassReaderDriveUnresolved`]: never a guess, never
//! another drive.
//!
//! It writes a Blu-ray as the disc's file tree in the folder it is given. A
//! DVD it writes as one image of the disc, the file system included, at the
//! path it is given: that image is unpacked into the same tree
//! ([`super::image`]) before the read is done.
//!
//! It reports nothing per file and documents no message or exit codes. It
//! can exit 0 after it failed to save a file, or after it skipped every
//! file, so its exit alone decides nothing: a message code recorded in
//! [`MESSAGE_ENDS`] ends the read whatever the exit, as does [`SKIPPED`]
//! for a file the navigation lists, and otherwise the tree it leaves is
//! taken, every file unreadable in a range it cannot tell, for the worker
//! to check against the navigation listing. [`UNVERIFIED`] ends nothing and
//! is carried on the pass. Message text is never read; of a message's
//! fields only its code, and the file a [`SKIPPED`] message names, are.

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use scryer_transcode_command::{ReaderKind, disc_stream_file};
use scryer_transcode_link::checkin::{DiscFormat, Reader, ReaderMissing, Registration};
use scryer_transcode_link::menu_clips::MenuClipsFault;
use scryer_transcode_link::messages::PassEnd;
use scryer_transcode_link::titles::TitleOutcome;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::menu_clips::{FetchEnd, ImageExit};

use super::child::{Ran, Recording, reader_command, run};
use super::image::{self, IMAGE, ImageFault, Stopped};
use super::{
    Cause, Copied, Copy, DriveTarget, EventSender, FileResult, Finished, ListedFile, MAX_READER_FILES, ReaderAdapter, ReaderEvent, Suspect, format_of,
};

/// Message codes (`MSG:<code>,...`) with a known meaning, and the end each
/// gives the read, from captured runs of MakeMKV 2.1. Where a run gives
/// several, a read error wins over a refused authentication, and that over
/// a hash mismatch: a file it could not read or decrypt also fails the hash
/// check, and a failing drive is no reason to try another reader. Codes
/// seen on runs that ended well (1011 the drive mode, 3007 and 3307 from
/// `info`, 5011 done, 5072 backing up, 5085 the hash table loaded) and the
/// done messages 5070 and 5081, which it also gives after skipping every
/// file, end nothing. So do those of `info` and `mkv` runs that ended well
/// (1005 started, 3006, 3025 a title below the minimum length, 3307 a file
/// added as a title, 5005, 5014, 5036, 5042, 5074); the same table decides
/// a title read ([`super::titles`]).
pub const MESSAGE_ENDS: &[(u32, PassEnd)] = &[
    // An error while reading a file at an offset.
    (2003, PassEnd::PassReaderReadError),
    // A count of read errors of one kind.
    (2023, PassEnd::PassReaderReadError),
    // A file it failed to save.
    (5003, PassEnd::PassReaderReadError),
    // The backup finished with files that failed the hash check.
    (5079, PassEnd::PassReaderHashMismatch),
    (5082, PassEnd::PassReaderHashMismatch),
    // The drive would not give the volume id: it has revoked the host
    // certificate MakeMKV authenticates with.
    (3306, PassEnd::PassReaderAuthRefused),
    // The backup failed, with no reason given: seen alone after the start
    // message when the drive would not open, on a run that exited 0.
    (5069, PassEnd::PassReaderFailed),
    (5080, PassEnd::PassReaderFailed),
];

/// A file it skipped, named by the message's first parameter: a read error
/// when the navigation lists that file, or when the file cannot be told.
pub const SKIPPED: u32 = 5094;

/// An error while reading a file at an offset.
const READ_ERROR: u32 = 2003;
/// A count of read errors of one kind.
const READ_ERRORS: u32 = 2023;
/// A file it failed to save, one message a file.
const NOT_SAVED: u32 = 5003;
/// The backup finished with files that failed the hash check, their count
/// its first parameter.
const HASH_FAILED: u32 = 5079;
const HASH_FAILED_DONE: u32 = 5082;

/// It could not load the disc's content hash table, so the files it copies
/// are not checked against it.
pub const UNVERIFIED: u32 = 5084;

/// Longest message line whose fields are read.
const MAX_MESSAGE: usize = 64 * 1024;

/// The most folder levels taken from its output tree; the most files is
/// [`MAX_READER_FILES`].
const MAX_TREE_DEPTH: usize = 32;

/// The largest settings file read for the registration.
const MAX_SETTINGS: u64 = 256 * 1024;

/// How long the drive listing may take: it scans every drive slot.
pub const LISTING_BOUND: Duration = Duration::from_secs(120);

/// The most `DRV:` lines a listing may give. MakeMKV 2.1 lists 16 slots,
/// empty ones included; more ends the read rather than be searched.
const MAX_LISTED_DRIVES: usize = 64;

/// The fields of a `DRV:` line, as MakeMKV 2.1 writes it.
const DRV_FIELDS: usize = 7;

/// The arguments of the drive listing. `disc:9999` names no drive, so
/// MakeMKV lists the drives and opens none.
const LISTING_ARGS: [&str; 4] = ["-r", "--cache=1", "info", "disc:9999"];

/// Of a DVD's read, the share its unpacking is counted as: one part in this
/// many, so that work shows as progress too.
pub(super) const UNPACK_SHARE: u64 = 64;

#[derive(Debug, Clone)]
pub struct MakeMkv {
    /// `--makemkv`.
    pub executable: PathBuf,
    /// The operator's home: the folder holding `.MakeMKV/settings.conf`,
    /// given to it as `HOME` unless a key of the worker's wins.
    pub home: Option<PathBuf>,
    /// `--makemkv-registered`: the operator's statement that it is
    /// registered. It has no effect where a key can be taken (Linux, and
    /// Windows with its registry).
    pub stated_registered: bool,
    /// The home of the worker's own holding a key it wrote, if any, or the
    /// registry that holds one.
    pub keyed: KeyHome,
}

/// A home of the worker's own, holding `.MakeMKV/settings.conf` with a key
/// the worker wrote there, and whose key it is: [`Registration::Worker`]
/// for the worker's own key, [`Registration::Core`] for one Scryer handed.
/// The worker sets it after writing the file and clears it before removing
/// the file; a read takes it as it is when the read starts.
#[derive(Debug, Clone, Default)]
pub struct KeyHome {
    home: Arc<Mutex<Option<(PathBuf, Registration)>>>,
    registry: Option<Arc<dyn KeyRegistry>>,
}

/// Where MakeMKV's registration is one for the whole account, in no file
/// (Windows): what the worker finds there. Asked for each check and read.
pub trait KeyRegistry: std::fmt::Debug + Send + Sync {
    fn registered(&self) -> Registered;
}

/// What a [`KeyRegistry`] holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Registered {
    /// [`Registration::Worker`] for the worker's own key or a registration
    /// of the operator's, [`Registration::Core`] for a key Scryer handed,
    /// [`Registration::None`] for none that can be told.
    pub source: Registration,
    /// [`Reader::key_unused`].
    pub key_unused: bool,
}

/// What kind of system MakeMKV runs on here, for where its settings are and
/// whether the worker takes a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Host {
    /// Settings in `.MakeMKV` of the home; the worker takes a key.
    Linux,
    /// Settings in `Library/MakeMKV` of the home; no key is taken.
    MacOs,
    /// No settings file is known; no key is taken.
    Other,
}

impl Host {
    /// This system.
    const HERE: Self = if cfg!(target_os = "linux") {
        Self::Linux
    } else if cfg!(target_os = "macos") {
        Self::MacOs
    } else {
        Self::Other
    };

    /// The folder of MakeMKV's settings, from the home.
    fn settings_dir(self) -> Option<&'static Path> {
        match self {
            Self::Linux => Some(Path::new(".MakeMKV")),
            Self::MacOs => Some(Path::new("Library/MakeMKV")),
            Self::Other => None,
        }
    }
}

impl KeyHome {
    /// One whose key is in `registry`, never in a home.
    pub fn in_registry(registry: Arc<dyn KeyRegistry>) -> Self {
        Self { home: Arc::default(), registry: Some(registry) }
    }

    pub fn registry(&self) -> Option<&Arc<dyn KeyRegistry>> {
        self.registry.as_ref()
    }

    pub fn set(&self, home: Option<(PathBuf, Registration)>) {
        *self.home.lock().unwrap_or_else(|e| e.into_inner()) = home;
    }

    pub fn get(&self) -> Option<(PathBuf, Registration)> {
        self.home.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl MakeMkv {
    /// The home a read is run with, and where its registration comes from
    /// ([`Registration::None`]: no read is started). Reads the settings
    /// files only.
    pub fn registration(&self) -> (Option<PathBuf>, Registration) {
        self.registration_on(Host::HERE)
    }

    /// [`MakeMkv::registration`], on a system of kind `host`.
    fn registration_on(&self, host: Host) -> (Option<PathBuf>, Registration) {
        if let Some(registry) = self.keyed.registry() {
            return (self.home.clone(), registry.registered().source);
        }
        let operators = || self.home.as_deref().is_some_and(|home| settings_have_key(home, host));
        match host {
            Host::Linux => {}
            Host::MacOs | Host::Other => {
                let source = if self.stated_registered || operators() { Registration::Worker } else { Registration::None };
                return (self.home.clone(), source);
            }
        }
        // A home of the worker's own counts only while its key is there.
        let keyed = self.keyed.get().filter(|(home, _)| settings_have_key(home, host));
        match keyed {
            Some((home, Registration::Worker)) => (Some(home), Registration::Worker),
            _ if operators() => (self.home.clone(), Registration::Worker),
            Some((home, Registration::Core)) => (Some(home), Registration::Core),
            Some((_, Registration::None | Registration::Unknown)) | None => (self.home.clone(), Registration::None),
        }
    }

    /// [`ReaderAdapter::check`], on a system of kind `host`. `registration` is
    /// sent only where the worker can take a key (Linux, and Windows with
    /// its registry); elsewhere it is absent, so a core never hands one
    /// there.
    fn check_on(&self, host: Host) -> Reader {
        let registry = self.keyed.registry().map(|r| r.registered());
        let source = registry.map_or_else(|| self.registration_on(host).1, |r| r.source);
        let missing = if !std::fs::metadata(&self.executable).is_ok_and(|m| m.is_file()) {
            ReaderMissing::Executable
        } else if source == Registration::None {
            ReaderMissing::Registration
        } else {
            ReaderMissing::None
        };
        Reader {
            kind: ReaderKind::MakeMkv,
            version: None,
            ready: missing == ReaderMissing::None,
            missing,
            registration: (host == Host::Linux || registry.is_some()).then_some(source),
            title_read: false,
            key_unused: registry.is_some_and(|r| r.key_unused),
        }
    }

    /// Whether a registration is present ([`MakeMkv::registration`]).
    pub fn registered(&self) -> bool {
        self.registration().1 != Registration::None
    }
}

/// Whether MakeMKV's settings under `home` hold a key, where `host` has such
/// a file.
fn settings_have_key(home: &Path, host: Host) -> bool {
    let Some(dir) = host.settings_dir() else { return false };
    let mut text = String::new();
    let read = std::fs::File::open(home.join(dir).join("settings.conf")).and_then(|f| f.take(MAX_SETTINGS).read_to_string(&mut text));
    read.is_ok() && has_app_key(&text)
}

/// `app_Key = "<key>"` with a non-empty key.
fn has_app_key(settings: &str) -> bool {
    settings.lines().filter_map(|l| l.split_once('=')).any(|(k, v)| k.trim() == "app_Key" && !v.trim().trim_matches('"').trim().is_empty())
}

/// Every video disc, whole or title by title.
fn reads(format: DiscFormat) -> bool {
    match format {
        DiscFormat::BluRay | DiscFormat::Uhd | DiscFormat::Dvd => true,
        DiscFormat::Unknown => false,
    }
}

/// The arguments that back up the disc in MakeMKV's drive `index` to `to`.
fn backup_args(index: u32, to: &Path) -> Vec<OsString> {
    ["backup", "--decrypt", "--noscan", "-r", "--progress=-same"]
        .into_iter()
        .map(OsString::from)
        .chain([OsString::from(format!("disc:{index}")), to.as_os_str().to_owned()])
        .collect()
}

impl ReaderAdapter for MakeMkv {
    fn kind(&self) -> ReaderKind {
        ReaderKind::MakeMkv
    }

    fn check(&self) -> Reader {
        self.check_on(Host::HERE)
    }

    fn reads(&self, format: DiscFormat) -> bool {
        reads(format)
    }

    fn per_file(&self) -> bool {
        false
    }

    /// It writes each file in place under its own name, one after another,
    /// and a file can have its full length before its bytes are right.
    fn finished(&self) -> Finished {
        Finished::NextStarted
    }

    fn image(&self, format: DiscFormat) -> Option<&'static str> {
        match format {
            DiscFormat::Dvd => Some(IMAGE),
            DiscFormat::BluRay | DiscFormat::Uhd | DiscFormat::Unknown => None,
        }
    }

    fn copy(&self, drive: &DriveTarget, into: &Path, events: EventSender, cancel: CancellationToken) -> Copy {
        self.copy_within(drive, into, events, cancel, LISTING_BOUND)
    }
}

impl MakeMkv {
    /// [`ReaderAdapter::copy`], the drive listing held to `listing_bound`.
    fn copy_within(&self, drive: &DriveTarget, into: &Path, events: EventSender, cancel: CancellationToken, listing_bound: Duration) -> Copy {
        // Never started without a registration, by any path.
        let (home, source) = self.registration();
        if source == Registration::None {
            return Box::pin(async { Copied::ended(PassEnd::PassReaderRegistrationRequired) });
        }
        let env: Vec<(&'static str, PathBuf)> = home.into_iter().map(|h| ("HOME", h)).collect();
        let listing_args: Vec<OsString> = LISTING_ARGS.into_iter().map(OsString::from).collect();
        let listing_cmd = reader_command(&self.executable, &listing_args, &env, false);
        let (executable, device, drive_id) = (self.executable.clone(), drive.device.clone().into_os_string(), drive.drive.clone());
        let (into, listed_bytes, listed) = (into.to_path_buf(), drive.listed_bytes, drive.listed.clone());
        Box::pin(async move {
            let index = match drive_index(listing_cmd, Recording::of(&into, &drive_id), &cancel, &device, listing_bound).await {
                Ok(index) => index,
                Err(ended) => return ended,
            };
            // A DVD is written as one image, at a path that must be free.
            let dvd = format_of(listed.iter().map(|f| f.path.as_str()).filter(|path| disc_stream_file(path))) == DiscFormat::Dvd;
            let to = if dvd { into.join(IMAGE) } else { into.clone() };
            if dvd && let Err(e) = tokio::fs::create_dir_all(&into).await {
                return Copied::because(PassEnd::PassReaderFailed, Cause::Image(ImageFault::Scratch(e.kind())));
            }
            let unpacking = if dvd { listed_bytes / UNPACK_SHARE } else { 0 };
            let args = backup_args(index, &to);
            let cmd = reader_command(&executable, &args, &env, false);
            let recording = Recording::of(&into, &drive_id);
            let (mut said, mut copying, mut task) = (Said::default(), false, Task::default());
            let (ran, stderr) = run(cmd, recording, &cancel, |line| {
                // Before the copy progresses, any robot line shows it working.
                if !copying && is_robot(line) {
                    events.send(ReaderEvent::Preparing);
                }
                if let Some(progress) = progress(line, listed_bytes, unpacking) {
                    if !task.prepares() {
                        copying |= matches!(progress, ReaderEvent::Progress { bytes_done, .. } if bytes_done > 0);
                        events.send(progress);
                    }
                } else {
                    task.hear(line);
                    said.hear(line, Some(&listed));
                    if let Some(suspect) = said.suspects(line, &listed) {
                        events.send(ReaderEvent::Suspect(suspect));
                    }
                }
            })
            .await;
            let copied = match ran {
                Ran::Cancelled => Copied::ended(PassEnd::PassCancelled),
                Ran::NotStarted => Copied::ended(PassEnd::PassReaderUnavailable),
                Ran::Overlong => Copied::because(PassEnd::PassReaderFailed, Cause::Overlong),
                Ran::Exited(_) if said.end.is_some() => Copied { cause: said.cause(), ..Copied::ended(said.end.unwrap_or(PassEnd::PassReaderFailed)) },
                Ran::Exited(Some(status)) if status.success() => {
                    let stop = cancel.clone();
                    let left = tokio::task::spawn_blocking(move || match dvd {
                        true => unpacked(&to, &into, &listed, listed_bytes, unpacking, &events, &stop),
                        false => taken(tree(&into)),
                    });
                    let left = left.await.unwrap_or_else(|_| taken(None));
                    Copied { hashes_unverified: said.hashes_unverified && left.end == PassEnd::PassDone, ..left }
                }
                Ran::Exited(status) => Copied::because(PassEnd::PassReaderFailed, exited(status)),
            };
            Copied { said: stderr, ..copied }
        })
    }
}

/// How often the image a DVD's menu is taken from is looked at while it is
/// written.
const IMAGE_LOOK: Duration = Duration::from_millis(250);

/// Why an image that is being written is waited for no more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Waited {
    Enough,
    TimedOut,
    Stalled,
}

/// Wait until what `length` tells is `reach`: for `bound` at most, and no
/// longer than `stall` without a byte more. `written` hears each length.
async fn grown<L: Future<Output = u64>>(
    length: impl Fn() -> L,
    reach: u64,
    (bound, stall): (Duration, Duration),
    written: &(dyn Fn(u64) + Send + Sync),
) -> Waited {
    let started = Instant::now();
    let (mut most, mut since) = (0, started);
    loop {
        let bytes = length().await;
        written(bytes);
        let now = Instant::now();
        if bytes > most {
            (most, since) = (bytes, now);
        }
        if bytes >= reach {
            return Waited::Enough;
        } else if now - started >= bound {
            return Waited::TimedOut;
        } else if now - since >= stall {
            return Waited::Stalled;
        }
        tokio::time::sleep(IMAGE_LOOK).await;
    }
}

impl MakeMkv {
    /// The start of a DVD's decrypted image at `to`, at least `reach` bytes
    /// of it: the backup a read makes, stopped once it holds them. Its bytes
    /// lie where the disc has them and are written in order. It is stopped
    /// after the first of `bounds`, and once it did not grow for the second.
    /// `written` hears how long the image is, each [`IMAGE_LOOK`].
    pub(crate) async fn start_of_image(
        &self,
        drive: &DriveTarget,
        to: &Path,
        reach: u64,
        bounds: (Duration, Duration),
        written: &(dyn Fn(u64) + Send + Sync),
        cancel: &CancellationToken,
    ) -> ImageRun {
        let (home, source) = self.registration();
        if source == Registration::None {
            return ImageRun { result: Err(FetchEnd::Fault(MenuClipsFault::NoRegistration)), exit: ImageExit::NotStarted, said: String::new() };
        }
        let env: Vec<(&'static str, PathBuf)> = home.into_iter().map(|h| ("HOME", h)).collect();
        let listing_args: Vec<OsString> = LISTING_ARGS.into_iter().map(OsString::from).collect();
        let listing_cmd = reader_command(&self.executable, &listing_args, &env, false);
        let index = match drive_index(listing_cmd, Recording::of(to, &drive.drive), cancel, drive.device.as_os_str(), LISTING_BOUND).await {
            Ok(index) => index,
            Err(ended) if cancel.is_cancelled() => {
                return ImageRun { result: Err(FetchEnd::Pass(PassEnd::PassCancelled)), exit: ImageExit::Cancelled, said: ended.said };
            }
            Err(ended) => return ImageRun { result: Err(FetchEnd::Fault(MenuClipsFault::OpenFailed)), exit: ImageExit::NoDrive, said: ended.said },
        };
        let length = || async { tokio::fs::metadata(to).await.ok().filter(|image| image.is_file()).map_or(0, |image| image.len()) };
        let mut said = Said::default();
        let stop = cancel.child_token();
        let mut waited = None;
        let (ran, stderr) = {
            let backup = run(reader_command(&self.executable, &backup_args(index, to), &env, false), Recording::of(to, &drive.drive), &stop, |line| {
                if !line.starts_with("PRG") {
                    said.hear(line, None);
                }
            });
            tokio::pin!(backup);
            tokio::select! {
                ran = &mut backup => ran,
                over = grown(length, reach, bounds, written) => {
                    waited = Some(over);
                    stop.cancel();
                    backup.await
                }
            }
        };
        let (result, exit) = if cancel.is_cancelled() {
            (Err(FetchEnd::Pass(PassEnd::PassCancelled)), ImageExit::Cancelled)
        } else if length().await >= reach {
            (Ok(()), ImageExit::Enough)
        } else {
            let stalled = waited == Some(Waited::Stalled);
            let exit = match &ran {
                Ran::Exited(status) => ImageExit::Exited(status.and_then(|status| status.code())),
                Ran::Cancelled if stalled => ImageExit::Stalled,
                Ran::Cancelled => ImageExit::TimedOut,
                Ran::NotStarted => ImageExit::NotStarted,
                Ran::Overlong => ImageExit::Overlong,
            };
            let fault = match (ran, said.end) {
                (_, Some(PassEnd::PassReaderCannotOpen)) => MenuClipsFault::OpenFailed,
                (Ran::Cancelled, _) if stalled => MenuClipsFault::Stalled,
                (Ran::Cancelled, _) => MenuClipsFault::TimedOut,
                (Ran::Exited(_) | Ran::Overlong | Ran::NotStarted, _) => MenuClipsFault::DecryptFailed,
            };
            (Err(FetchEnd::Fault(fault)), exit)
        };
        ImageRun { result, exit, said: stderr }
    }
}

/// How an image's writing went.
pub(crate) struct ImageRun {
    /// Whether it holds enough.
    pub(crate) result: Result<(), FetchEnd>,
    pub(crate) exit: ImageExit,
    /// The end of MakeMKV's standard error.
    pub(crate) said: String,
}

/// How long a title scan may take once the drive is named: it opens the
/// disc and may ask the vendor's server for keys.
pub const SCAN_BOUND: Duration = Duration::from_secs(30 * 60);

/// The switches of a title scan and of a title read: the same on both, so
/// MakeMKV numbers the titles the same way. `--minlength=0` lists every
/// title, however short.
const TITLE_SWITCHES: [&str; 3] = ["-r", "--noscan", "--minlength=0"];

impl super::titles::TitleReader for MakeMkv {
    fn kind(&self) -> ReaderKind {
        ReaderKind::MakeMkv
    }

    fn reads(&self, format: DiscFormat) -> bool {
        reads(format)
    }

    fn scan(&self, drive: &DriveTarget, work: &Path, events: EventSender, cancel: CancellationToken) -> super::titles::ScanFuture {
        self.scan_within(drive, work, events, cancel, LISTING_BOUND, SCAN_BOUND)
    }

    fn read(
        &self,
        drive: &DriveTarget,
        scan: &super::titles::Scan,
        title: u32,
        into: &Path,
        expected_bytes: u64,
        events: EventSender,
        cancel: CancellationToken,
    ) -> super::titles::TitleFuture {
        use super::titles::{TitleCopy, TitleEnd};
        let ended = |end, cause| TitleCopy { end, hashes_unverified: false, said: String::new(), cause };
        let (home, source) = self.registration();
        if source == Registration::None {
            return Box::pin(async move { ended(TitleEnd::Pass(PassEnd::PassReaderRegistrationRequired), None) });
        }
        let Some(name) = scan.names.get(&title).cloned() else {
            return Box::pin(async move { ended(TitleEnd::Title(TitleOutcome::Failed), Some(Cause::Unnamed)) });
        };
        let env: Vec<(&'static str, PathBuf)> = home.into_iter().map(|h| ("HOME", h)).collect();
        let args: Vec<OsString> = TITLE_SWITCHES
            .into_iter()
            .chain(["--progress=-same", "mkv"])
            .map(OsString::from)
            .chain([OsString::from(format!("disc:{}", scan.drive_index)), OsString::from(title.to_string()), into.as_os_str().to_owned()])
            .collect();
        let cmd = reader_command(&self.executable, &args, &env, false);
        let recording = Recording::of(into, &drive.drive);
        let into = into.to_path_buf();
        Box::pin(async move {
            let (mut said, mut copying, mut task) = (Said::default(), false, Task::default());
            let (ran, stderr) = run(cmd, recording, &cancel, |line| {
                if !copying && is_robot(line) {
                    events.send(ReaderEvent::Preparing);
                }
                if let Some(progress) = progress(line, expected_bytes, 0) {
                    if !task.prepares() {
                        copying |= matches!(progress, ReaderEvent::Progress { bytes_done, .. } if bytes_done > 0);
                        events.send(progress);
                    }
                } else {
                    task.hear(line);
                    said.hear(line, None);
                }
            })
            .await;
            let failed = |cause| (TitleEnd::Title(TitleOutcome::Failed), Some(cause));
            let (end, cause) = match ran {
                Ran::Cancelled => (TitleEnd::Pass(PassEnd::PassCancelled), None),
                Ran::NotStarted => (TitleEnd::Pass(PassEnd::PassReaderUnavailable), None),
                Ran::Overlong => failed(Cause::Overlong),
                Ran::Exited(_) if said.end.is_some() => (title_end(said.end.unwrap_or(PassEnd::PassReaderFailed)), said.cause()),
                Ran::Exited(Some(status)) if status.success() => match tokio::task::spawn_blocking(move || written(&into, &name)).await {
                    Ok(Some((path, bytes))) => (TitleEnd::Written { path, bytes }, None),
                    _ => failed(Cause::NoFile),
                },
                Ran::Exited(status) => failed(exited(status)),
            };
            TitleCopy { end, hashes_unverified: said.hashes_unverified, said: stderr, cause }
        })
    }
}

/// What a recorded message end means for one title of a title read: a
/// refused authentication is the drive's, so the pass ends; the rest are
/// the title's.
fn title_end(end: PassEnd) -> super::titles::TitleEnd {
    use super::titles::TitleEnd;
    match end {
        PassEnd::PassReaderReadError => TitleEnd::Title(TitleOutcome::ReadError),
        PassEnd::PassReaderHashMismatch => TitleEnd::Title(TitleOutcome::HashMismatch),
        PassEnd::PassReaderAuthRefused => TitleEnd::Pass(PassEnd::PassReaderAuthRefused),
        PassEnd::PassReaderFailed => TitleEnd::Title(TitleOutcome::Failed),
        // Ends no message gives.
        PassEnd::PassDone
        | PassEnd::PassRefused
        | PassEnd::PassFfmpegFailed
        | PassEnd::PassStalled
        | PassEnd::PassUploadFailed
        | PassEnd::PassWorkerError
        | PassEnd::PassSourceFailed
        | PassEnd::PassKeptGone
        | PassEnd::PassKeptDamaged
        | PassEnd::PassTitleChanged
        | PassEnd::PassTitleNoRoom
        | PassEnd::PassTitleJoinFailed
        | PassEnd::PassAudioPhase
        | PassEnd::PassScratchLow
        | PassEnd::PassCancelled
        | PassEnd::PassWorkerPanicked
        | PassEnd::PassNotHeld
        | PassEnd::PassStopTimedOut
        | PassEnd::PassDiscChanged
        | PassEnd::PassDiscRemoved
        | PassEnd::PassDiscUnreadable
        | PassEnd::PassDiscTooLarge
        | PassEnd::PassReaderUnavailable
        | PassEnd::PassReaderKeysMissing
        | PassEnd::PassReaderRegistrationRequired
        | PassEnd::PassReaderCannotOpen
        | PassEnd::PassReaderDriveUnresolved
        | PassEnd::PassFieldScanTimedOut
        | PassEnd::PassMenuTextTimedOut
        | PassEnd::PassTitleNotMapped
        | PassEnd::PassTitleTooLarge
        | PassEnd::Unknown => TitleEnd::Title(TitleOutcome::Failed),
    }
}

/// The file `name` in `into`, when it is a regular file there (not a link),
/// and its length. Nothing else in `into` is looked at or taken.
fn written(into: &Path, name: &str) -> Option<(PathBuf, u64)> {
    let path = into.join(name);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    (meta.file_type().is_file() && meta.len() > 0).then(|| (path, meta.len()))
}

impl MakeMkv {
    /// [`super::titles::TitleReader::scan`], the drive listing held to
    /// `listing_bound` and the scan to `scan_bound`.
    fn scan_within(
        &self,
        drive: &DriveTarget,
        work: &Path,
        events: EventSender,
        cancel: CancellationToken,
        listing_bound: Duration,
        scan_bound: Duration,
    ) -> super::titles::ScanFuture {
        use super::titles::{ScanParse, Scanned};
        let (home, source) = self.registration();
        if source == Registration::None {
            return Box::pin(async { Scanned { result: Err(PassEnd::PassReaderRegistrationRequired), said: String::new(), cause: None } });
        }
        let env: Vec<(&'static str, PathBuf)> = home.into_iter().map(|h| ("HOME", h)).collect();
        let listing_args: Vec<OsString> = LISTING_ARGS.into_iter().map(OsString::from).collect();
        let listing_cmd = reader_command(&self.executable, &listing_args, &env, false);
        let (executable, device, drive_id, work) = (self.executable.clone(), drive.device.clone().into_os_string(), drive.drive.clone(), work.to_path_buf());
        Box::pin(async move {
            let index = match drive_index(listing_cmd, Recording::of(&work, &drive_id), &cancel, &device, listing_bound).await {
                Ok(index) => index,
                Err(ended) => return Scanned { result: Err(ended.end), said: ended.said, cause: ended.cause },
            };
            let args: Vec<OsString> = TITLE_SWITCHES.into_iter().chain(["info"]).map(OsString::from).chain([OsString::from(format!("disc:{index}"))]).collect();
            let cmd = reader_command(&executable, &args, &env, false);
            let (mut parse, mut said, mut refused) = (ScanParse::default(), Said::default(), false);
            // Stopped through its own token at the bound, or once its output
            // is past the scan's bounds, so either reaps it as a cancel does.
            let stop = cancel.child_token();
            let (ran, stderr) = {
                let scanned = run(cmd, Recording::of(&work, &drive_id), &stop, |line| {
                    if is_robot(line) {
                        events.send(ReaderEvent::Preparing);
                    }
                    if !parse.hear(line) && !refused {
                        refused = true;
                        stop.cancel();
                    }
                    said.hear(line, None);
                });
                tokio::pin!(scanned);
                tokio::select! {
                    ran = &mut scanned => ran,
                    () = tokio::time::sleep(scan_bound) => {
                        stop.cancel();
                        scanned.await
                    }
                }
            };
            let failed = |cause| (Err(PassEnd::PassReaderFailed), Some(cause));
            let (result, cause) = match ran {
                Ran::Cancelled if cancel.is_cancelled() => (Err(PassEnd::PassCancelled), None),
                Ran::NotStarted => (Err(PassEnd::PassReaderUnavailable), None),
                // Past its bounds, out of time, or an overlong line.
                Ran::Cancelled => failed(parse.refused().map_or(Cause::TimedOut, Cause::Scan)),
                Ran::Overlong => failed(Cause::Overlong),
                // A recorded message decides, whatever the exit.
                Ran::Exited(_) if said.end.is_some() => (Err(said.end.unwrap_or(PassEnd::PassReaderFailed)), said.cause()),
                Ran::Exited(Some(status)) if status.success() => match parse.finish(index) {
                    Ok(scan) => (Ok(scan), None),
                    Err(why) => failed(Cause::Scan(why)),
                },
                Ran::Exited(status) => failed(exited(status)),
            };
            Scanned { result, said: stderr, cause }
        })
    }
}

/// Why a drive could not be named by MakeMKV's own index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unresolved {
    /// No listed drive has the device path.
    NotListed,
    /// More than one listed drive has it: which one is the drive cannot be
    /// told.
    Ambiguous,
    /// A `DRV:` line could not be read, or there were more than
    /// [`MAX_LISTED_DRIVES`].
    Malformed,
    /// The listing exited with a failure or wrote an overlong line.
    ListingFailed,
    /// The listing did not end within its bound and was stopped.
    ListingTimedOut,
}

impl Unresolved {
    fn end(self) -> PassEnd {
        match self {
            Unresolved::NotListed | Unresolved::Ambiguous | Unresolved::Malformed | Unresolved::ListingFailed | Unresolved::ListingTimedOut => {
                PassEnd::PassReaderDriveUnresolved
            }
        }
    }

    /// Why, in words for the log: the one end does not tell the causes
    /// apart.
    fn said(self) -> &'static str {
        match self {
            Unresolved::NotListed => "the listing names no drive at this device",
            Unresolved::Ambiguous => "the listing names more than one drive at this device",
            Unresolved::Malformed => "a drive line of the listing could not be read, or it listed too many",
            Unresolved::ListingFailed => "the listing failed or wrote an overlong line",
            Unresolved::ListingTimedOut => "the listing did not end within its bound and was stopped",
        }
    }
}

/// The listing's standard error with a last line saying why no index was
/// taken, for the log ([`Copied::said`]).
fn said_with(mut said: String, why: Unresolved) -> String {
    if !said.is_empty() && !said.ends_with('\n') {
        said.push('\n');
    }
    said.push_str("MakeMKV drive listing: ");
    said.push_str(why.said());
    said.push('\n');
    said
}

/// MakeMKV's index for `device`, from its drive listing run as `cmd`
/// within `bound`; otherwise how the read ends, with the listing's standard
/// error for the log.
async fn drive_index(
    cmd: tokio::process::Command,
    recording: Option<Recording>,
    cancel: &CancellationToken,
    device: &OsStr,
    bound: Duration,
) -> Result<u32, Copied> {
    let mut listing = Listing::default();
    // Stopped through its own token, so a stop at the bound reaps it the
    // way a cancel does.
    let stop = cancel.child_token();
    let (ran, stderr) = {
        let listed = run(cmd, recording, &stop, |line| listing.hear(line, device));
        tokio::pin!(listed);
        tokio::select! {
            ran = &mut listed => ran,
            () = tokio::time::sleep(bound) => {
                stop.cancel();
                listed.await
            }
        }
    };
    let result = match ran {
        Ran::Cancelled if cancel.is_cancelled() => return Err(Copied { said: stderr, ..Copied::ended(PassEnd::PassCancelled) }),
        Ran::Cancelled => Err(Unresolved::ListingTimedOut),
        Ran::NotStarted => return Err(Copied { said: stderr, ..Copied::ended(PassEnd::PassReaderUnavailable) }),
        Ran::Overlong => Err(Unresolved::ListingFailed),
        Ran::Exited(Some(status)) if status.success() => listing.index(),
        Ran::Exited(_) => Err(Unresolved::ListingFailed),
    };
    result.map_err(|why| Copied { said: said_with(stderr, why), ..Copied::ended(why.end()) })
}

/// What a drive listing has said so far about one device.
#[derive(Debug, Default, PartialEq, Eq)]
struct Listing {
    /// `DRV:` lines heard.
    drives: usize,
    /// The index of the first drive with the device path.
    found: Option<u32>,
    /// Set once the listing cannot give an index, whatever follows.
    refused: Option<Unresolved>,
}

impl Listing {
    /// Takes in one output line. Only `DRV:` lines are read; of a line's
    /// fields only the index and the device path are.
    fn hear(&mut self, line: &str, device: &OsStr) {
        if self.refused.is_some() || !line.starts_with("DRV:") {
            return;
        }
        self.drives += 1;
        if self.drives > MAX_LISTED_DRIVES {
            self.refused = Some(Unresolved::Malformed);
            return;
        }
        let Some((index, path)) = drive_line(line) else {
            self.refused = Some(Unresolved::Malformed);
            return;
        };
        // An empty slot lists no device; a device matches by its exact path.
        if path.is_empty() || OsStr::new(&path) != device {
            return;
        }
        if self.found.is_some() {
            self.refused = Some(Unresolved::Ambiguous);
        } else {
            self.found = Some(index);
        }
    }

    fn index(self) -> Result<u32, Unresolved> {
        match (self.refused, self.found) {
            (Some(why), _) => Err(why),
            (None, Some(index)) => Ok(index),
            (None, None) => Err(Unresolved::NotListed),
        }
    }
}

/// `DRV:<index>,<state>,<flags>,<flags>,"<drive>","<disc>","<device>"`: the
/// index and the device path. None when malformed or overlong, or with any
/// other count of fields: a label that adds or swallows a field never moves
/// another into the device's place.
fn drive_line(line: &str) -> Option<(u32, String)> {
    let mut fields = robot_fields(line, "DRV:")?;
    if fields.len() != DRV_FIELDS {
        return None;
    }
    let index = fields.first()?.parse().ok()?;
    let device = fields.get_mut(6).map(std::mem::take)?;
    Some((index, device))
}

/// `PRGV:<current>,<total>,<max>`: `total` of `max` for the whole job,
/// scaled to the listed bytes less `after`, the share of what is left to do
/// once MakeMKV has ended.
fn progress(line: &str, listed_bytes: u64, after: u64) -> Option<ReaderEvent> {
    let mut values = line.trim_end().strip_prefix("PRGV:")?.split(',').map(|v| v.parse::<u64>().ok());
    let (_current, total, max) = (values.next()??, values.next()??, values.next()??);
    if values.next().is_some() || max == 0 || total > max {
        return None;
    }
    let done = (u128::from(listed_bytes.saturating_sub(after)) * u128::from(total) / u128::from(max)) as u64;
    Some(ReaderEvent::Progress { bytes_done: done, bytes_total: listed_bytes })
}

/// The task MakeMKV is on, as its `PRGT:<code>,<id>,"<name>"` lines name it.
/// Each task runs the whole-job bar from nothing, so the bar of a task that
/// only prepares says nothing of the copy: counted, it would hold the copy's
/// progress at its own height until the copy passed it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Task {
    /// No task named yet, or one that is not known to only prepare.
    #[default]
    Other,
    /// 5018, "Scanning CD-ROM devices".
    ScanningDrives,
    /// 3404, "Opening Blu-ray disc".
    OpeningBluRay,
}

impl Task {
    fn of(code: u32) -> Self {
        match code {
            5018 => Self::ScanningDrives,
            3404 => Self::OpeningBluRay,
            _ => Self::Other,
        }
    }

    /// Take the task a `PRGT` line names; any other line changes nothing.
    fn hear(&mut self, line: &str) {
        let code = line.strip_prefix("PRGT:").and_then(|rest| rest.split(',').next()).and_then(|code| code.trim().parse().ok());
        if let Some(code) = code {
            *self = Self::of(code);
        }
    }

    /// Whether this task's bar is of work before the copy.
    fn prepares(self) -> bool {
        match self {
            Self::ScanningDrives | Self::OpeningBluRay => true,
            Self::Other => false,
        }
    }
}

/// A robot-mode line: a capitalised tag, a colon, then its fields.
fn is_robot(line: &str) -> bool {
    line.split_once(':').is_some_and(|(tag, _)| (3..=4).contains(&tag.len()) && tag.bytes().all(|b| b.is_ascii_uppercase()))
}

/// What the read's messages have said so far.
#[derive(Debug, Default, PartialEq, Eq)]
struct Said {
    end: Option<PassEnd>,
    /// The code of the message that gave `end`.
    code: Option<u32>,
    hashes_unverified: bool,
    /// Files it failed to save or skipped.
    lost: u64,
}

impl Said {
    /// What `line` says may not hold the disc's bytes, of the `listed`
    /// files. A file it failed also fails its hash check, which names no
    /// file: only a count past the files it already gave up says another
    /// is wrong too.
    fn suspects(&mut self, line: &str, listed: &[ListedFile]) -> Option<Suspect> {
        let code = code(line)?;
        self.lost += u64::from(code == NOT_SAVED || code == SKIPPED);
        let parameters = || fields(line).unwrap_or_default().into_iter().skip(5);
        match code {
            READ_ERROR | READ_ERRORS | NOT_SAVED | SKIPPED => {
                let named = parameters().find(|p| listed.iter().any(|f| f.path.eq_ignore_ascii_case(p.trim_start_matches('/'))));
                Some(named.map_or(Suspect::Writing, |path| Suspect::File(path.trim_start_matches('/').to_owned())))
            }
            HASH_FAILED | HASH_FAILED_DONE => {
                let failed = parameters().next().and_then(|count| count.parse::<u64>().ok());
                failed.is_none_or(|failed| failed > self.lost).then_some(Suspect::Any)
            }
            // No other code is known to say a file is wrong.
            _ => None,
        }
    }

    /// Takes in one output line; `listed` is the navigation's files. With
    /// none (a title read), any file it skipped is a read error.
    fn hear(&mut self, line: &str, listed: Option<&[ListedFile]>) {
        let Some(code) = code(line) else { return };
        let end = match code {
            UNVERIFIED => {
                self.hashes_unverified = true;
                None
            }
            SKIPPED => {
                let named = fields(line).and_then(|mut fields| (fields.len() > 5).then(|| fields.swap_remove(5)));
                let listed_file = |name: &str| {
                    let name = name.trim_start_matches('/');
                    listed.is_none_or(|listed| listed.iter().any(|f| f.path.eq_ignore_ascii_case(name)))
                };
                named.is_none_or(|name| listed_file(&name)).then_some(PassEnd::PassReaderReadError)
            }
            _ => message(line),
        };
        if let Some(end) = end
            && rank(end) > self.end.map_or(0, rank)
        {
            self.end = Some(end);
            self.code = Some(code);
        }
    }

    fn cause(&self) -> Option<Cause> {
        self.code.map(Cause::Message)
    }
}

/// The cause of an exit that was not a success.
fn exited(status: Option<std::process::ExitStatus>) -> Cause {
    Cause::Exited(status.and_then(|s| s.code()))
}

/// Which of two message ends wins.
fn rank(end: PassEnd) -> u8 {
    match end {
        PassEnd::PassReaderReadError => 3,
        PassEnd::PassReaderAuthRefused => 2,
        PassEnd::PassReaderHashMismatch | PassEnd::PassReaderFailed => 1,
        // Ends no message gives: ranked with the least, as before.
        PassEnd::PassDone
        | PassEnd::PassRefused
        | PassEnd::PassFfmpegFailed
        | PassEnd::PassStalled
        | PassEnd::PassUploadFailed
        | PassEnd::PassWorkerError
        | PassEnd::PassSourceFailed
        | PassEnd::PassKeptGone
        | PassEnd::PassKeptDamaged
        | PassEnd::PassTitleChanged
        | PassEnd::PassTitleNoRoom
        | PassEnd::PassTitleJoinFailed
        | PassEnd::PassAudioPhase
        | PassEnd::PassScratchLow
        | PassEnd::PassCancelled
        | PassEnd::PassWorkerPanicked
        | PassEnd::PassNotHeld
        | PassEnd::PassStopTimedOut
        | PassEnd::PassDiscChanged
        | PassEnd::PassDiscRemoved
        | PassEnd::PassDiscUnreadable
        | PassEnd::PassDiscTooLarge
        | PassEnd::PassReaderUnavailable
        | PassEnd::PassReaderKeysMissing
        | PassEnd::PassReaderRegistrationRequired
        | PassEnd::PassReaderCannotOpen
        | PassEnd::PassReaderDriveUnresolved
        | PassEnd::PassFieldScanTimedOut
        | PassEnd::PassMenuTextTimedOut
        | PassEnd::PassTitleNotMapped
        | PassEnd::PassTitleTooLarge
        | PassEnd::Unknown => 1,
    }
}

/// The code of a `MSG:<code>,...` line.
fn code(line: &str) -> Option<u32> {
    line.strip_prefix("MSG:")?.split(',').next()?.parse().ok()
}

/// The end a `MSG:<code>,...` line gives, when its code is recorded.
fn message(line: &str) -> Option<PassEnd> {
    let code = code(line)?;
    MESSAGE_ENDS.iter().find(|(c, _)| *c == code).map(|&(_, end)| end)
}

/// The comma-separated fields of a `MSG:` line: code, flags, count, the
/// message, its format, then its parameters.
fn fields(line: &str) -> Option<Vec<String>> {
    robot_fields(line, "MSG:")
}

/// The comma-separated fields of a robot line tagged `tag`. A field may be
/// quoted, with a quote inside written `\"` or `""`; a closing quote is
/// followed by a comma or the end, and an unquoted field holds no quote.
/// None when malformed or overlong.
pub(crate) fn robot_fields(line: &str, tag: &str) -> Option<Vec<String>> {
    let rest = line.trim_end_matches(['\r', '\n']).strip_prefix(tag)?;
    if rest.len() > MAX_MESSAGE {
        return None;
    }
    let (mut fields, mut field, mut chars) = (Vec::new(), String::new(), rest.chars().peekable());
    loop {
        if chars.peek() == Some(&'"') {
            chars.next();
            loop {
                match chars.next()? {
                    '\\' => field.push(chars.next()?),
                    '"' if chars.peek() == Some(&'"') => {
                        chars.next();
                        field.push('"');
                    }
                    '"' => break,
                    c => field.push(c),
                }
            }
            if !matches!(chars.peek(), None | Some(',')) {
                return None;
            }
        }
        match chars.next() {
            None => {
                fields.push(field);
                return Some(fields);
            }
            Some(',') => fields.push(std::mem::take(&mut field)),
            Some('"') => return None,
            Some(c) => field.push(c),
        }
    }
}

/// The read that left `files`: none, or none at all, is no copy, whatever
/// the exit status says.
pub(super) fn taken(files: Option<Vec<FileResult>>) -> Copied {
    match files {
        Some(files) if !files.is_empty() => Copied::done(files),
        Some(_) | None => Copied::because(PassEnd::PassReaderFailed, Cause::NoTree),
    }
}

/// The read that left a DVD's image at `image`, its files taken out into
/// `into`. `share` of the `listed_bytes` is what the taking out counts as.
pub(super) fn unpacked(
    image: &Path,
    into: &Path,
    listed: &[ListedFile],
    listed_bytes: u64,
    share: u64,
    events: &EventSender,
    cancel: &CancellationToken,
) -> Copied {
    if !std::fs::symlink_metadata(image).is_ok_and(|m| m.file_type().is_file()) {
        return taken(None);
    }
    let copied = listed_bytes.saturating_sub(share);
    let moved = |out: u64, of: u64| {
        let part = (u128::from(share) * u128::from(out) / u128::from(of.max(1))) as u64;
        events.send(ReaderEvent::Progress { bytes_done: copied.saturating_add(part), bytes_total: listed_bytes });
    };
    match image::unpack(image, into, listed, moved, || cancel.is_cancelled()) {
        Ok(files) => taken(Some(files)),
        Err(Stopped::Cancelled) => Copied::ended(PassEnd::PassCancelled),
        Err(Stopped::Fault(fault)) => Copied::because(PassEnd::PassReaderFailed, Cause::Image(fault)),
    }
}

/// Every regular file under `into`, as unreadable in an unknown range:
/// MakeMKV says nothing per file. Links are not followed. None past the
/// bounds or on a read error.
fn tree(into: &Path) -> Option<Vec<FileResult>> {
    let mut files = Vec::new();
    let mut folders = vec![(into.to_path_buf(), String::new(), 0)];
    while let Some((folder, prefix, depth)) = folders.pop() {
        for entry in std::fs::read_dir(&folder).ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name().into_string().ok()?;
            let path = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
            let kind = entry.file_type().ok()?;
            if kind.is_dir() {
                if depth + 1 >= MAX_TREE_DEPTH {
                    return None;
                }
                folders.push((entry.path(), path, depth + 1));
            } else if kind.is_file() {
                if files.len() == MAX_READER_FILES {
                    return None;
                }
                files.push(FileResult { path, complete: true, bytes_unreadable: None });
            }
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Some(files)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::reader::test_support::{stand_in, target};

    /// By the runtime's own clock, which runs only while all wait.
    #[tokio::test(start_paused = true)]
    async fn an_image_is_waited_for_while_it_grows() {
        use crate::menu_clips::IMAGE_STALL;
        const HOUR: Duration = Duration::from_secs(3600);
        const MINUTE: Duration = Duration::from_secs(60);
        // A byte a second, but none between two times.
        let wait = async |reach: u64, bound: Duration, (from, to): (Duration, Duration)| {
            let started = Instant::now();
            let length = || {
                let at = started.elapsed();
                std::future::ready((if at < from { at } else { from + at.saturating_sub(to) }).as_secs())
            };
            let heard = std::sync::atomic::AtomicU64::new(0);
            let over = grown(length, reach, (bound, IMAGE_STALL), &|bytes| heard.store(bytes, std::sync::atomic::Ordering::Relaxed)).await;
            (over, started.elapsed().as_secs(), heard.into_inner())
        };
        let never = (HOUR * 9, HOUR * 9);
        assert_eq!(wait(4000, HOUR * 2, never).await, (Waited::Enough, 4000, 4000), "over an hour, all of it growing");
        assert_eq!(wait(4000, HOUR, never).await, (Waited::TimedOut, 3600, 3600));
        // Nine minutes at bad sectors, then on.
        assert_eq!(wait(4000, HOUR * 2, (MINUTE * 5, MINUTE * 14)).await, (Waited::Enough, 4540, 4000));
        // At the next look past ten minutes after its last byte.
        assert_eq!(wait(4000, HOUR * 2, (MINUTE * 5, HOUR * 9)).await, (Waited::Stalled, 900, 300));
        // It never began.
        assert_eq!(wait(4000, HOUR * 2, (Duration::ZERO, HOUR * 9)).await, (Waited::Stalled, 600, 0));
    }

    /// MakeMKV that writes no more is stopped, and that is told apart from
    /// time that ran out.
    #[tokio::test]
    async fn an_image_that_does_not_grow_is_stopped() {
        const LONG: Duration = Duration::from_secs(100_000);
        const SHORT: Duration = Duration::from_millis(1);
        let listing = "echo 'DRV:0,2,999,12,\"DRIVE\",\"DISC\",\"/dev/sr-synthetic-fixture\"'";
        let script = format!("case \"$*\" in *disc:9999*) {listing}\nexit 0;; esac\nfor into; do :; done\nprintf part > \"$into\"\nexec sleep 100000\n");
        for (name, bounds, fault, exit) in [
            ("image-stalled", (LONG, SHORT), MenuClipsFault::Stalled, ImageExit::Stalled),
            ("image-late", (SHORT, LONG), MenuClipsFault::TimedOut, ImageExit::TimedOut),
        ] {
            let (dir, exe) = stand_in(name, &script);
            let (makemkv, drive, image, cancel) = (titles_adapter(&dir, &exe), target(), dir.join("image"), CancellationToken::new());
            let ran = makemkv.start_of_image(&drive, &image, 4096, bounds, &|_| {}, &cancel);
            let ran = tokio::time::timeout(Duration::from_secs(120), ran).await.expect("it is stopped");
            assert_eq!((ran.result, ran.exit), (Err(FetchEnd::Fault(fault)), exit), "{name}");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    fn registered_home(dir: &Path) -> PathBuf {
        let home = dir.join("home");
        std::fs::create_dir_all(home.join(".MakeMKV")).unwrap();
        std::fs::write(home.join(".MakeMKV/settings.conf"), "app_DestinationType = \"2\"\napp_Key = \"T-synthetic-fixture\"\n").unwrap();
        home
    }

    /// The drive listing of a captured MakeMKV 2.1 run (one drive, then
    /// empty slots), its names made synthetic, the drive at
    /// [`target`]'s device.
    const LISTING: &str = "\
MSG:1005,0,1,\"MakeMKV started\",\"%1 started\",\"x\"
DRV:0,2,999,12,\"BD-RE SYNTHETIC DRIVE 1.00\",\"SYNTHETIC_DISC\",\"/dev/sr-synthetic-fixture\"
DRV:1,256,999,0,\"\",\"\",\"\"
DRV:2,256,999,0,\"\",\"\",\"\"
MSG:5010,0,0,\"Failed to open disc\",\"Failed to open disc\"
TCOUNT:0
";

    /// A script prefix answering the drive listing with `listing`, its
    /// arguments recorded, then exiting `status`; any other run goes on.
    fn listing_branch(listing: &str, status: i32) -> String {
        format!("if [ \"$3\" = info ]; then\nprintf '%s\\n' \"$@\" > \"$0.listing\"\ncat <<'EOF'\n{listing}EOF\nexit {status}\nfi\n")
    }

    /// A stand-in `makemkvcon` that answers the listing with [`LISTING`],
    /// and for the backup records its arguments and `HOME`, prints robot
    /// lines and writes a tree into its last argument.
    fn stand_in_makemkv(name: &str, status: i32) -> (PathBuf, PathBuf) {
        let script = format!(
            "{}printf '%s\\n' \"$@\" > \"$0.args\"\nprintf '%s\\n' \"$HOME\" > \"$0.home\"\nenv > \"$0.env\"\n\
             for into; do :; done\n\
             echo 'MSG:5085,0,0,\"Loaded content hash table\",\"%1\",\"x\"'\n\
             echo 'PRGV:0,0,65536'\necho 'PRGV:100,32768,65536'\necho 'PRGV:200,65536,65536'\n\
             mkdir -p \"$into/BDMV/STREAM\" \"$into/CERTIFICATE\"\n\
             printf 'abc' > \"$into/BDMV/STREAM/00001.m2ts\"\nprintf 'navigation' > \"$into/BDMV/index.bdmv\"\n\
             ln -s /etc/passwd \"$into/BDMV/STREAM/link.m2ts\"\n\
             exit {status}\n",
            listing_branch(LISTING, 0)
        );
        stand_in(name, &script)
    }

    #[tokio::test]
    async fn a_finished_read_marks_every_file_unreadable_in_an_unknown_range() {
        let (dir, exe) = stand_in_makemkv("makemkv-done", 0);
        let into = dir.join("tree");
        std::fs::create_dir_all(&into).unwrap();
        let home = registered_home(&dir);
        let adapter = MakeMkv { executable: exe.clone(), home: Some(home.clone()), stated_registered: true, keyed: KeyHome::default() };
        let (tx, rx) = crate::reader::events();
        let copied = adapter.copy(&target(), &into, tx, CancellationToken::new()).await;
        assert_eq!(copied.end, PassEnd::PassDone);
        // Listed or not, every regular file; the link is not one.
        assert_eq!(
            copied.files,
            [
                FileResult { path: "BDMV/STREAM/00001.m2ts".into(), complete: true, bytes_unreadable: None },
                FileResult { path: "BDMV/index.bdmv".into(), complete: true, bytes_unreadable: None },
            ]
        );
        assert_eq!(
            rx.sent(),
            [
                ReaderEvent::Preparing,
                ReaderEvent::Preparing,
                ReaderEvent::Progress { bytes_done: 0, bytes_total: 8_192 },
                ReaderEvent::Preparing,
                ReaderEvent::Progress { bytes_done: 4_096, bytes_total: 8_192 },
                ReaderEvent::Progress { bytes_done: 8_192, bytes_total: 8_192 },
            ]
        );
        let args = std::fs::read_to_string(exe.with_extension("sh.args")).unwrap();
        assert_eq!(args.lines().collect::<Vec<_>>(), ["backup", "--decrypt", "--noscan", "-r", "--progress=-same", "disc:0", into.to_str().unwrap()]);
        // The drive was named by the listing, which opens no disc.
        let listing = std::fs::read_to_string(exe.with_extension("sh.listing")).unwrap();
        assert_eq!(listing.lines().collect::<Vec<_>>(), LISTING_ARGS);
        assert_eq!(std::fs::read_to_string(exe.with_extension("sh.home")).unwrap().trim_end(), home.to_str().unwrap());
        // A minimal environment: HOME and what the shell sets itself.
        let env = std::fs::read_to_string(exe.with_extension("sh.env")).unwrap();
        for line in env.lines() {
            let key = line.split('=').next().unwrap();
            assert!(["HOME", "PWD", "SHLVL", "_", "OLDPWD"].contains(&key), "{line}");
        }
    }

    /// A DVD's image, as a stand-in `makemkvcon` leaves it at its last
    /// argument, and the drive holding that disc. The menu file is not a
    /// stream the read asks for alone; it comes out like the rest.
    fn dvd(name: &str, image: &[u8], body: &str) -> (PathBuf, MakeMkv, DriveTarget) {
        let script = format!(
            "{}printf '%s\\n' \"$@\" > \"$0.args\"\nfor into; do :; done\n[ -e \"$into\" ] && exit 9\necho 'PRGV:0,65536,65536'\n{body}",
            listing_branch(LISTING, 0)
        );
        let (dir, executable) = stand_in(name, &script);
        std::fs::write(dir.join("disc"), image).unwrap();
        let home = registered_home(&dir);
        let file = |path: &str, length| ListedFile { path: path.into(), length };
        let target = DriveTarget {
            listed_bytes: 6_400,
            listed: vec![file("VIDEO_TS/VIDEO_TS.IFO", 10), file("VIDEO_TS/VTS_01_0.VOB", 1_400), file("VIDEO_TS/VTS_01_1.VOB", 5_000)],
            ..target()
        };
        (dir, MakeMkv { executable, home: Some(home), stated_registered: true, keyed: KeyHome::default() }, target)
    }

    fn dvd_image() -> Vec<u8> {
        crate::iso_fixture::iso(&[
            ("VIDEO_TS/VIDEO_TS.IFO", b"navigation".to_vec()),
            ("VIDEO_TS/VTS_01_0.VOB", vec![1; 1_400]),
            ("VIDEO_TS/VTS_01_1.VOB", vec![2; 5_000]),
        ])
    }

    const LEAVES_IMAGE: &str = "cp \"$(dirname \"$0\")/disc\" \"$into\"\nexit 0\n";

    #[tokio::test]
    async fn a_dvds_image_becomes_the_same_tree_a_blu_ray_is_written_as() {
        let (dir, adapter, target) = dvd("makemkv-dvd", &dvd_image(), LEAVES_IMAGE);
        let into = dir.join("tree");
        let (tx, rx) = crate::reader::events();
        let copied = adapter.copy(&target, &into, tx, CancellationToken::new()).await;
        let done = |path: &str| FileResult { path: path.into(), complete: true, bytes_unreadable: None };
        assert_eq!(copied, Copied::done(vec![done("VIDEO_TS/VIDEO_TS.IFO"), done("VIDEO_TS/VTS_01_0.VOB"), done("VIDEO_TS/VTS_01_1.VOB")]));
        assert_eq!(std::fs::read(into.join("VIDEO_TS/VTS_01_1.VOB")).unwrap(), vec![2; 5_000]);
        assert_eq!(tree(&into).unwrap().len(), 3, "the image is gone");
        let args = std::fs::read_to_string(adapter.executable.with_extension("sh.args")).unwrap();
        assert_eq!(args.lines().last(), into.join(IMAGE).to_str());
        // The copy is not told as whole until the files are out, and each
        // chunk of that shows as progress.
        let progress: Vec<u64> =
            rx.sent().iter().filter_map(|e| if let ReaderEvent::Progress { bytes_done, .. } = e { Some(*bytes_done) } else { None }).collect();
        assert_eq!(progress.first(), Some(&6_300));
        assert!(progress.windows(2).all(|w| w[0] < w[1]) && progress.last() == Some(&6_400), "{progress:?}");
    }

    #[tokio::test]
    async fn a_dvd_without_its_whole_image_is_no_copy() {
        let image = dvd_image();
        let short = image[..image.len() - 2 * 2048].to_vec();
        let failed = |cause| Copied::because(PassEnd::PassReaderFailed, cause);
        let long = crate::iso_fixture::iso(&[("VIDEO_TS/VTS_01_1.VOB", vec![2; 5_001])]);
        let other = crate::iso_fixture::iso(&[("VIDEO_TS/VTS_07_1.VOB", vec![2; 5_000])]);
        for (name, image, body, expected) in [
            ("makemkv-dvd-short", short, LEAVES_IMAGE, failed(Cause::Image(ImageFault::NotADisc))),
            ("makemkv-dvd-long", long, LEAVES_IMAGE, failed(Cause::Image(ImageFault::OtherLength))),
            ("makemkv-dvd-other", other, LEAVES_IMAGE, failed(Cause::NoTree)),
            ("makemkv-dvd-none", Vec::new(), "exit 0\n", failed(Cause::NoTree)),
            ("makemkv-dvd-folder", Vec::new(), "mkdir \"$into\"\nexit 0\n", failed(Cause::NoTree)),
            ("makemkv-dvd-exit", image.clone(), "cp \"$(dirname \"$0\")/disc\" \"$into\"\nexit 4\n", failed(Cause::Exited(Some(4)))),
        ] {
            let (dir, adapter, target) = dvd(name, &image, body);
            let (tx, _rx) = crate::reader::events();
            assert_eq!(adapter.copy(&target, &dir.join("tree"), tx, CancellationToken::new()).await, expected, "{name}");
        }
    }

    #[tokio::test]
    async fn a_failed_exit_or_a_cancel_is_typed_and_no_registration_never_starts_it() {
        let (dir, exe) = stand_in_makemkv("makemkv-failed", 3);
        let home = registered_home(&dir);
        let (tx, _rx) = crate::reader::events();
        let adapter = MakeMkv { executable: exe.clone(), home: Some(home.clone()), stated_registered: true, keyed: KeyHome::default() };
        assert_eq!(adapter.copy(&target(), &dir.join("tree"), tx.clone(), CancellationToken::new()).await.end, PassEnd::PassReaderFailed);

        let cancel = CancellationToken::new();
        cancel.cancel();
        assert_eq!(adapter.copy(&target(), &dir.join("tree"), tx.clone(), cancel).await.end, PassEnd::PassCancelled);

        let (dir, exe) = stand_in_makemkv("makemkv-unregistered", 0);
        let unregistered =
            MakeMkv { executable: exe.clone(), home: Some(dir.join("empty-home")), stated_registered: cfg!(target_os = "linux"), keyed: KeyHome::default() };
        assert_eq!(unregistered.check().missing, ReaderMissing::Registration);
        assert!(!unregistered.check().ready);
        assert_eq!(unregistered.copy(&target(), &dir.join("tree"), tx, CancellationToken::new()).await.end, PassEnd::PassReaderRegistrationRequired);
        assert!(!exe.with_extension("sh.args").exists(), "MakeMKV ran without a registration");
        assert!(!exe.with_extension("sh.listing").exists(), "MakeMKV listed drives without a registration");
    }

    #[test]
    fn the_check_reads_files_only() {
        let (dir, exe) = stand_in_makemkv("makemkv-check", 0);
        let home = registered_home(&dir);
        let adapter = MakeMkv { executable: exe.clone(), home: Some(home), stated_registered: true, keyed: KeyHome::default() };
        assert_eq!((adapter.check().ready, adapter.check().missing), (true, ReaderMissing::None));
        for (format, read) in [(DiscFormat::Dvd, true), (DiscFormat::BluRay, true), (DiscFormat::Uhd, true), (DiscFormat::Unknown, false)] {
            assert_eq!((ReaderAdapter::reads(&adapter, format), crate::reader::titles::TitleReader::reads(&adapter, format)), (read, read), "{format:?}");
        }
        let missing = MakeMkv { executable: dir.join("absent"), home: None, stated_registered: true, keyed: KeyHome::default() };
        assert_eq!(missing.check().missing, ReaderMissing::Executable);
        assert!(!exe.with_extension("sh.args").exists() && !exe.with_extension("sh.listing").exists(), "a check ran MakeMKV");
    }

    /// A home holding `settings` as MakeMKV's settings file.
    fn home_with(dir: &Path, name: &str, settings: &str) -> PathBuf {
        let home = dir.join(name);
        std::fs::create_dir_all(home.join(".MakeMKV")).unwrap();
        std::fs::write(home.join(".MakeMKV/settings.conf"), settings).unwrap();
        home
    }

    /// On macOS the operator's settings are under `Library`, the statement
    /// still counts, and no key home is used.
    #[test]
    fn on_macos_the_operators_settings_or_statement_is_the_registration() {
        let (dir, exe) = stand_in_makemkv("makemkv-macos", 0);
        let keyed = "app_Key = \"T-synthetic-fixture\"\n";
        let home = |name: &str, folder: &str, settings: &str| {
            let home = dir.join(name);
            std::fs::create_dir_all(home.join(folder)).unwrap();
            std::fs::write(home.join(folder).join("settings.conf"), settings).unwrap();
            home
        };
        let registered = home("registered", "Library/MakeMKV", keyed);
        let bare = home("bare", "Library/MakeMKV", "app_Key = \"\"\n");
        let linux_style = home("linux-style", ".MakeMKV", keyed);
        let adapter =
            |home: &Path, stated| MakeMkv { executable: exe.clone(), home: Some(home.to_path_buf()), stated_registered: stated, keyed: KeyHome::default() };
        assert_eq!(adapter(&registered, false).registration_on(Host::MacOs), (Some(registered.clone()), Registration::Worker));
        assert_eq!(adapter(&bare, false).registration_on(Host::MacOs), (Some(bare.clone()), Registration::None));
        assert_eq!(adapter(&bare, true).registration_on(Host::MacOs), (Some(bare.clone()), Registration::Worker));
        assert_eq!(adapter(&linux_style, false).registration_on(Host::MacOs).1, Registration::None);
        assert_eq!(adapter(&registered, false).registration_on(Host::Other).1, Registration::None);
        // A key home of the worker's is not used, and nothing is sent that
        // would have a core hand a key.
        let held = adapter(&bare, false);
        held.keyed.set(Some((linux_style.clone(), Registration::Core)));
        assert_eq!(held.registration_on(Host::MacOs), (Some(bare.clone()), Registration::None));
        let check = adapter(&registered, false).check_on(Host::MacOs);
        assert_eq!((check.ready, check.missing, check.registration), (true, ReaderMissing::None, None));
        assert_eq!(adapter(&bare, false).check_on(Host::MacOs).missing, ReaderMissing::Registration);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_workers_own_key_wins_then_the_operators_settings_then_the_cores_key() {
        let (dir, _) = stand_in("makemkv-precedence", "exit 0\n");
        let keyed = "app_Key = \"T-synthetic-fixture\"\n";
        let operator = home_with(&dir, "operator", keyed);
        let bare = home_with(&dir, "bare", "app_DestinationType = \"2\"\n");
        let own = home_with(&dir, "own", keyed);
        let adapter = |home: &Path, held: Option<(PathBuf, Registration)>, stated| {
            let a = MakeMkv { executable: dir.join("makemkvcon"), home: Some(home.to_path_buf()), stated_registered: stated, keyed: KeyHome::default() };
            a.keyed.set(held);
            a
        };
        // (a) The worker's own key, over the operator's settings.
        assert_eq!(
            adapter(&operator, Some((own.clone(), Registration::Worker)), false).registration_on(Host::Linux),
            (Some(own.clone()), Registration::Worker)
        );
        // (b) The operator's settings, over the core's key.
        assert_eq!(
            adapter(&operator, Some((own.clone(), Registration::Core)), false).registration_on(Host::Linux),
            (Some(operator.clone()), Registration::Worker)
        );
        assert_eq!(adapter(&operator, None, false).registration_on(Host::Linux), (Some(operator.clone()), Registration::Worker));
        // (c) The core's key, only where the operator's settings hold none.
        assert_eq!(adapter(&bare, Some((own.clone(), Registration::Core)), false).registration_on(Host::Linux), (Some(own.clone()), Registration::Core));
        // None of them: no registration, whatever is stated, on Linux.
        assert_eq!(adapter(&bare, None, true).registration_on(Host::Linux), (Some(bare.clone()), Registration::None));
        // A home of the worker's whose key is gone counts for nothing.
        let emptied = home_with(&dir, "emptied", "app_Key = \"\"\n");
        assert_eq!(adapter(&bare, Some((emptied.clone(), Registration::Core)), false).registration_on(Host::Linux).1, Registration::None);
        assert_eq!(
            adapter(&operator, Some((emptied, Registration::Worker)), false).registration_on(Host::Linux),
            (Some(operator.clone()), Registration::Worker)
        );
        // Elsewhere only the operator's statement counts, and no key home is used.
        assert_eq!(adapter(&bare, Some((own.clone(), Registration::Core)), true).registration_on(Host::Other), (Some(bare.clone()), Registration::Worker));
        assert_eq!(adapter(&operator, Some((own, Registration::Worker)), false).registration_on(Host::Other), (Some(operator), Registration::None));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// With a registry, what it holds counts and is sent, then the
    /// operator's statement; no key home is looked at.
    #[test]
    fn the_registry_says_where_a_registration_comes_from() {
        #[derive(Debug)]
        struct Holds(Registered);
        impl KeyRegistry for Holds {
            fn registered(&self) -> Registered {
                self.0
            }
        }
        let (dir, exe) = stand_in_makemkv("makemkv-registry", 0);
        let own = home_with(&dir, "own", "app_Key = \"T-synthetic-fixture\"\n");
        for (source, key_unused, stated, expected) in [
            (Registration::Worker, false, false, Registration::Worker),
            (Registration::Worker, true, false, Registration::Worker),
            (Registration::Core, false, true, Registration::Core),
            // Said to be registered, and not: Scryer's key is asked for.
            (Registration::None, false, true, Registration::None),
            (Registration::None, false, false, Registration::None),
        ] {
            let keyed = KeyHome::in_registry(Arc::new(Holds(Registered { source, key_unused })));
            keyed.set(Some((own.clone(), Registration::Core)));
            let adapter = MakeMkv { executable: exe.clone(), home: None, stated_registered: stated, keyed };
            assert_eq!(adapter.registration(), (None, expected));
            let check = adapter.check();
            assert_eq!((check.registration, check.key_unused), (Some(expected), key_unused));
            assert_eq!(check.missing == ReaderMissing::Registration, expected == Registration::None);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_read_runs_with_the_home_its_registration_comes_from() {
        let (dir, exe) = stand_in_makemkv("makemkv-keyed-home", 0);
        let bare = home_with(&dir, "bare", "app_DestinationType = \"2\"\n");
        let own = home_with(&dir, "own", "app_Key = \"T-synthetic-fixture\"\n");
        let adapter = MakeMkv { executable: exe.clone(), home: Some(bare), stated_registered: true, keyed: KeyHome::default() };
        // Linux reads the key homes; elsewhere the statement and the
        // operator's home stand.
        let expected = if cfg!(target_os = "linux") { own.clone() } else { adapter.home.clone().unwrap() };
        adapter.keyed.set(Some((own, Registration::Core)));
        let (tx, _rx) = crate::reader::events();
        let into = dir.join("tree");
        std::fs::create_dir_all(&into).unwrap();
        assert_eq!(adapter.copy(&target(), &into, tx, CancellationToken::new()).await.end, PassEnd::PassDone);
        assert_eq!(std::fs::read_to_string(exe.with_extension("sh.home")).unwrap().trim_end(), expected.to_str().unwrap());
        let source = adapter.check().registration;
        assert_eq!(source, cfg!(target_os = "linux").then_some(Registration::Core));
    }

    /// The check-in says where a registration comes from only where a key
    /// can be taken; elsewhere it is absent, registered or not, and whether
    /// one is present shows in `missing` alone.
    #[test]
    fn the_registration_is_sent_only_where_a_key_can_be_taken() {
        let (dir, exe) = stand_in_makemkv("makemkv-check-platform", 0);
        let bare = home_with(&dir, "bare", "app_DestinationType = \"2\"\n");
        for stated in [false, true] {
            let adapter = MakeMkv { executable: exe.clone(), home: Some(bare.clone()), stated_registered: stated, keyed: KeyHome::default() };
            let linux = adapter.check_on(Host::Linux);
            assert_eq!((linux.registration, linux.missing), (Some(Registration::None), ReaderMissing::Registration), "stated {stated}");
            let elsewhere = adapter.check_on(Host::Other);
            assert_eq!(elsewhere.registration, None, "stated {stated}");
            assert_eq!(elsewhere.missing, if stated { ReaderMissing::None } else { ReaderMissing::Registration });
            assert!(!serde_json::to_string(&elsewhere).unwrap().contains("\"registration\":"));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn registration_is_a_non_empty_app_key() {
        assert!(has_app_key("app_Key = \"T-synthetic-fixture\"\n"));
        assert!(has_app_key("x = 1\napp_Key=T-synthetic-fixture\n"));
        for settings in ["", "app_Key = \"\"\n", "app_Key =   \n", "app_KeyOld = \"T-synthetic-fixture\"\n", "# app_Key\n"] {
            assert!(!has_app_key(settings), "{settings:?}");
        }
    }

    /// The robot lines of a captured run that exited 0 although a stream
    /// file failed to read and was left out of the tree (texts shortened).
    const FAILED_RUN: &str = "\
MSG:1011,0,1,\"Using LibreDrive mode\",\"%1\",\"x\"
MSG:5085,0,0,\"Loaded content hash table, will verify integrity of M2TS files.\",\"%1\",\"x\"
MSG:5072,0,1,\"Backing up disc into folder\",\"%1\",\"x\"
PRGV:100,32768,65536
MSG:2003,0,3,\"Error occurred while reading\",\"%1\",\"x\"
MSG:5003,16777216,2,\"Failed to save title\",\"%1\",\"x\"
MSG:2023,131072,3,\"Encountered 8 errors of type 'Read Error'\",\"%1\",\"x\"
MSG:5079,128,1,\"Backup done but 1 files failed hash check\",\"%1\",\"x\"
MSG:5082,1028,1,\"Backup done but 1 files failed hash check.\",\"%1\",\"x\"
";

    /// A stand-in that prints `lines`, writes the second stream only and
    /// exits 0.
    fn stand_in_printing(name: &str, lines: &str) -> (PathBuf, PathBuf) {
        let script = format!(
            "{}for into; do :; done\ncat <<'EOF'\n{lines}EOF\nmkdir -p \"$into/BDMV/STREAM\"\nprintf 'abc' > \"$into/BDMV/STREAM/00002.m2ts\"\nexit 0\n",
            listing_branch(LISTING, 0)
        );
        stand_in(name, &script)
    }

    async fn copy_printing(name: &str, lines: &str) -> Copied {
        let (dir, exe) = stand_in_printing(name, lines);
        let into = dir.join("tree");
        std::fs::create_dir_all(&into).unwrap();
        let adapter = MakeMkv { executable: exe, home: Some(registered_home(&dir)), stated_registered: true, keyed: KeyHome::default() };
        let (tx, _rx) = crate::reader::events();
        adapter.copy(&target(), &into, tx, CancellationToken::new()).await
    }

    #[tokio::test]
    async fn a_clean_exit_after_a_failed_file_ends_by_its_message_codes() {
        // Read errors win over the hash check they cause, and no tree goes up.
        let copied = copy_printing("makemkv-read-error", FAILED_RUN).await;
        assert_eq!(copied, Copied::because(PassEnd::PassReaderReadError, Cause::Message(2003)));
        // A hash mismatch alone is its own end.
        let hash_only: String = FAILED_RUN.lines().filter(|l| !l.starts_with("MSG:2") && !l.starts_with("MSG:5003")).map(|l| format!("{l}\n")).collect();
        assert_eq!(copy_printing("makemkv-hash", &hash_only).await, Copied::because(PassEnd::PassReaderHashMismatch, Cause::Message(5079)));
        // Codes of a good run end nothing: the tree is taken for the worker
        // to check against the listing.
        let good = "MSG:3007,0,0,\"x\",\"%1\",\"x\"\nMSG:3307,0,0,\"x\",\"%1\",\"x\"\nMSG:5011,0,0,\"Operation successfully completed\",\"%1\",\"x\"\n";
        let copied = copy_printing("makemkv-good", good).await;
        assert_eq!(copied.end, PassEnd::PassDone);
        assert_eq!(copied.files, [FileResult { path: "BDMV/STREAM/00002.m2ts".into(), complete: true, bytes_unreadable: None }]);
    }

    #[test]
    fn message_ends_are_read_by_code_only() {
        assert_eq!(message("MSG:5003,0,0,\"Operation successfully completed\""), Some(PassEnd::PassReaderReadError));
        assert_eq!(message("MSG:5011,0,0,\"Failed to save title\""), None);
        assert_eq!(message("MSG:5079x,0,0"), None);
        let codes: Vec<u32> = MESSAGE_ENDS.iter().map(|(c, _)| *c).collect();
        assert_eq!(codes, [2003, 2023, 5003, 5079, 5082, 3306, 5069, 5080]);
    }

    #[test]
    fn a_fault_is_laid_to_the_file_it_names_or_the_one_being_written() {
        let listed = ["BDMV/STREAM/00001.m2ts", "BDMV/STREAM/00002.m2ts"].map(|path| ListedFile { path: path.into(), length: 1 });
        let mut said = Said::default();
        let named = "MSG:2003,0,3,\"x\",\"%1 %2 %3\",\"MEDIUM ERROR\",\"/BDMV/STREAM/00002.M2TS\",\"4096\"";
        assert_eq!(said.suspects(named, &listed), Some(Suspect::File("BDMV/STREAM/00002.M2TS".into())));
        assert_eq!(said.suspects("MSG:2003,0,3,\"x\",\"%1 %2 %3\",\"MEDIUM ERROR\",\"DRIVE\",\"4096\"", &listed), Some(Suspect::Writing));
        assert_eq!(said.suspects("PRGV:1,2,3", &listed), None);
        assert_eq!(said.suspects("MSG:5072,0,1,\"x\",\"%1\",\"x\"", &listed), None);
        // One file failed the hash check: which one is known only once one
        // was given up.
        let failed_check = "MSG:5079,128,1,\"x\",\"%1\",\"1\"";
        assert_eq!(said.suspects(failed_check, &listed), Some(Suspect::Any));
        assert_eq!(said.suspects("MSG:5003,0,2,\"x\",\"%1\",\"x\"", &listed), Some(Suspect::Writing));
        assert_eq!(said.suspects(failed_check, &listed), None);
        assert_eq!(said.suspects("MSG:5079,128,1,\"x\",\"%1\",\"2\"", &listed), Some(Suspect::Any));
        assert_eq!(said.suspects("MSG:5079,128,1,\"x\",\"%1\",\"x\"", &listed), Some(Suspect::Any));
    }

    #[test]
    fn robot_lines_are_parsed_strictly() {
        assert_eq!(progress("PRGV:5,16384,65536\n", 1 << 30, 0), Some(ReaderEvent::Progress { bytes_done: 1 << 28, bytes_total: 1 << 30 }));
        for line in ["PRGV:1,2", "PRGV:1,3,2", "PRGV:1,2,0", "PRGV:a,b,c", "PRGV:1,2,3,4", "PRGC:1,2,3"] {
            assert_eq!(progress(line, 100, 0), None, "{line}");
        }
        assert!(is_robot("MSG:5010,0,0") && is_robot("PRGV:1,2,3") && !is_robot("libmkv: note") && !is_robot("no colon"));
    }

    #[test]
    fn a_task_that_only_prepares_is_told_from_the_copy() {
        let mut task = Task::default();
        assert!(!task.prepares());
        task.hear("PRGT:5018,0,\"Scanning CD-ROM devices\"");
        assert_eq!(task, Task::ScanningDrives);
        assert!(task.prepares());
        task.hear("PRGT:3404,0,\"Opening Blu-ray disc\"");
        assert!(task.prepares());
        // A step of the task, a message and a line that is not a task's change nothing.
        for line in ["PRGC:3406,0,\"Processing BD+ code\"", "MSG:5010,0,0", "PRGT:x,0,\"?\"", "PRGV:1,2,3"] {
            task.hear(line);
            assert_eq!(task, Task::OpeningBluRay, "{line}");
        }
        task.hear("PRGT:5024,0,\"Saving all titles to MKV files\"");
        assert!(!task.prepares());
        task.hear("PRGT:5047,0,\"Copying all files\"");
        assert!(!task.prepares());
        assert_eq!(message("MSG:5010,0,0,\"Failed to open disc\",\"\""), None);
    }

    /// The robot lines of a captured run on a failing drive that exited 0
    /// and said the backup was done after skipping every file (texts
    /// shortened, each code once).
    const SKIPPED_RUN: &str = "\
MSG:1005,0,1,\"MakeMKV started\",\"%1\",\"x\"
MSG:1011,0,1,\"Using LibreDrive mode\",\"%1\",\"x\"
MSG:1012,0,1,\"udf: node fe/efe failed!\",\"%1\",\"x\"
MSG:3338,0,1,\"Downloading latest HK\",\"%1\",\"x\"
MSG:2003,0,3,\"Error while reading the drive\",\"%1\",\"x\"
MSG:2004,0,3,\"Error while issuing a command\",\"%1\",\"x\"
MSG:3306,0,1,\"Can't read AACS VID from disc\",\"%1\",\"x\"
MSG:5072,0,1,\"Backing up disc into folder\",\"%1\",\"x\"
MSG:5084,0,1,\"Failed to load content hash table\",\"%1\",\"x\"
MSG:5094,0,1,\"File \\\"/BDMV/index.bdmv\\\" was skipped\",\"File \\\"%1\\\" was skipped\",\"/BDMV/index.bdmv\"
MSG:5070,0,1,\"Backup done\",\"%1\",\"x\"
MSG:5081,0,1,\"Backup done.\",\"%1\",\"x\"
";

    /// The robot lines of a captured run that backed up a whole disc and
    /// exited 0 (texts shortened, each code once).
    const GOOD_RUN: &str = "\
MSG:1005,0,1,\"MakeMKV started\",\"%1\",\"x\"
MSG:1011,0,1,\"Using LibreDrive mode\",\"%1\",\"x\"
MSG:5072,0,1,\"Backing up disc into folder\",\"%1\",\"x\"
MSG:5085,0,0,\"Loaded content hash table\",\"%1\",\"x\"
PRGV:65535,65524,65536
MSG:5070,0,1,\"Backup done\",\"%1\",\"x\"
MSG:5081,0,1,\"Backup done.\",\"%1\",\"x\"
";

    #[tokio::test]
    async fn a_whole_disc_backup_is_done_with_its_files_named_as_written() {
        assert_eq!(heard(GOOD_RUN), Said::default());
        let copied = copy_printing("makemkv-whole", GOOD_RUN).await;
        let file = FileResult { path: "BDMV/STREAM/00002.m2ts".into(), complete: true, bytes_unreadable: None };
        assert_eq!(copied, Copied::done(vec![file]));
    }

    fn heard(lines: &str) -> Said {
        let listed = target().listed;
        let mut said = Said::default();
        for line in lines.lines() {
            said.hear(line, Some(&listed));
        }
        said
    }

    fn only(lines: &str, codes: &[&str]) -> String {
        lines.lines().filter(|l| codes.iter().any(|c| l.starts_with(&format!("MSG:{c},")))).map(|l| format!("{l}\n")).collect()
    }

    #[tokio::test]
    async fn a_failing_drive_that_skipped_every_file_ends_in_a_read_error_and_nothing_goes_up() {
        assert_eq!(copy_printing("makemkv-skipped", SKIPPED_RUN).await, Copied::because(PassEnd::PassReaderReadError, Cause::Message(2003)));
        // Each failure alone.
        assert_eq!(heard(&only(SKIPPED_RUN, &["5094", "5070"])).end, Some(PassEnd::PassReaderReadError));
        assert_eq!(heard(&only(SKIPPED_RUN, &["3306", "5070"])).end, Some(PassEnd::PassReaderAuthRefused));
        // A read error wins over the refused authentication.
        assert_eq!(heard(&only(SKIPPED_RUN, &["3306", "2003"])).end, Some(PassEnd::PassReaderReadError));
        // The refused authentication wins over the hash check it causes,
        // in either order.
        let hash = "MSG:5079,128,1,\"x\",\"%1\",\"x\"\n";
        assert_eq!(heard(&format!("{hash}{}", only(SKIPPED_RUN, &["3306"]))).end, Some(PassEnd::PassReaderAuthRefused));
        assert_eq!(heard(&format!("{}{hash}", only(SKIPPED_RUN, &["3306"]))).end, Some(PassEnd::PassReaderAuthRefused));
        // The other codes of the run end nothing.
        assert_eq!(heard(&only(SKIPPED_RUN, &["1005", "1011", "1012", "3338", "2004", "5072", "5070", "5081"])), Said::default());
    }

    #[test]
    fn a_skipped_file_fails_the_read_when_the_navigation_lists_it() {
        let skipped = |name: &str| format!("MSG:5094,0,1,\"File skipped\",\"File %1 skipped\",\"{name}\"");
        assert_eq!(heard(&skipped("/bdmv/STREAM/00001.M2TS")).end, Some(PassEnd::PassReaderReadError));
        // A file the navigation does not list is not the read's.
        assert_eq!(heard(&skipped("/MAKEMKV/discattd.dat")).end, None);
        // A file it does not name could be any.
        assert_eq!(heard("MSG:5094,0,1,\"File skipped\"").end, Some(PassEnd::PassReaderReadError));
        assert_eq!(heard("MSG:5094,0,1,\"unterminated,\"%1\",\"/MAKEMKV/x").end, Some(PassEnd::PassReaderReadError));
    }

    #[test]
    fn message_fields_are_split_by_their_quoting() {
        assert_eq!(
            fields("MSG:5094,0,1,\"File \\\"a,b\\\" was skipped\",\"\"\"%1\"\"\",/x\r\n").unwrap(),
            ["5094", "0", "1", "File \"a,b\" was skipped", "\"%1\"", "/x"]
        );
        assert_eq!(fields("MSG:1,2"), Some(vec!["1".into(), "2".into()]));
        assert_eq!(fields("MSG:1,\"open"), None);
        assert_eq!(fields(&format!("MSG:1,{}", "x".repeat(MAX_MESSAGE))), None);
        assert_eq!(fields("PRGV:1,2,3"), None);
    }

    #[tokio::test]
    async fn a_tree_it_could_not_check_against_the_hash_table_goes_up_marked_unverified() {
        let copied = copy_printing("makemkv-unverified", "MSG:5084,0,1,\"Failed to load content hash table\",\"%1\",\"x\"\n").await;
        assert_eq!(copied.end, PassEnd::PassDone);
        assert!(copied.hashes_unverified);
        assert!(!copy_printing("makemkv-verified", "MSG:5085,0,0,\"x\",\"%1\",\"x\"\n").await.hashes_unverified);
    }

    /// The robot lines of a captured run that exited 0 with no tree when
    /// the drive would not open (texts shortened).
    const FAILED_OPEN_RUN: &str = "\
MSG:1005,0,1,\"MakeMKV started\",\"%1\",\"x\"
MSG:5069,0,1,\"Backup failed\",\"%1\",\"x\"
MSG:5080,0,1,\"Backup failed.\",\"%1\",\"x\"
";

    #[tokio::test]
    async fn a_failed_backup_that_exits_cleanly_is_a_reader_failure_never_a_copy() {
        // Its messages end it, even beside a tree.
        assert_eq!(copy_printing("makemkv-backup-failed", FAILED_OPEN_RUN).await, Copied::because(PassEnd::PassReaderFailed, Cause::Message(5069)));
        assert_eq!(heard(&only(FAILED_OPEN_RUN, &["5069"])).end, Some(PassEnd::PassReaderFailed));
        assert_eq!(heard(&only(FAILED_OPEN_RUN, &["5080"])).end, Some(PassEnd::PassReaderFailed));
        assert_eq!(heard(&only(FAILED_OPEN_RUN, &["1005"])), Said::default());
        // A read error it gives too still wins.
        assert_eq!(heard(&format!("{}{FAILED_OPEN_RUN}", only(FAILED_RUN, &["2003"]))).end, Some(PassEnd::PassReaderReadError));
        // With no message at all, an empty or missing tree is no copy.
        for (name, body) in [("makemkv-empty-tree", "for into; do :; done\nmkdir -p \"$into\"\nexit 0\n"), ("makemkv-no-tree", "exit 0\n")] {
            let (dir, exe) = stand_in(name, &format!("{}{body}", listing_branch(LISTING, 0)));
            let into = dir.join("tree");
            let adapter = MakeMkv { executable: exe, home: Some(registered_home(&dir)), stated_registered: true, keyed: KeyHome::default() };
            let (tx, _rx) = crate::reader::events();
            assert_eq!(adapter.copy(&target(), &into, tx, CancellationToken::new()).await, Copied::because(PassEnd::PassReaderFailed, Cause::NoTree), "{name}");
        }
    }

    const DEVICE: &str = "/dev/sr-synthetic-fixture";

    fn drv(index: u32, device: &str) -> String {
        let state = if device.is_empty() { 256 } else { 2 };
        format!("DRV:{index},{state},999,0,\"SYNTHETIC DRIVE {index}\",\"SYNTHETIC_DISC\",\"{device}\"\n")
    }

    fn listed(lines: &str) -> Result<u32, Unresolved> {
        let mut listing = Listing::default();
        for line in lines.lines() {
            listing.hear(line, OsStr::new(DEVICE));
        }
        listing.index()
    }

    #[test]
    fn the_drive_is_named_by_the_index_of_its_exact_device_path_only() {
        assert_eq!(listed(LISTING), Ok(0));
        // Not first, among empty slots and other drives.
        let several = format!("{}{}{}{}{}", drv(0, "/dev/sr-synthetic-other"), drv(1, ""), drv(2, "/dev/sr-synthetic-third"), drv(3, DEVICE), drv(4, ""));
        assert_eq!(listed(&several), Ok(3));
        // Empty slots, other drives, a prefix or an extension of the path,
        // and the path in the drive's name are no match.
        let others = format!(
            "{}{}{}{}DRV:4,2,999,0,\"{DEVICE}\",\"{DEVICE}\",\"/dev/sr-synthetic-elsewhere\"\n",
            drv(0, ""),
            drv(1, "/dev/sr-synthetic-other"),
            drv(2, "/dev/sr-synthetic"),
            drv(3, "/dev/sr-synthetic-fixture0"),
        );
        assert_eq!(listed(&others), Err(Unresolved::NotListed));
        assert_eq!(listed(""), Err(Unresolved::NotListed));
        assert_eq!(listed("MSG:5010,0,0,\"Failed to open disc\"\nTCOUNT:0\n"), Err(Unresolved::NotListed));
        // Two drives with the path: which is the drive cannot be told.
        assert_eq!(listed(&format!("{}{}{}", drv(0, DEVICE), drv(1, ""), drv(5, DEVICE))), Err(Unresolved::Ambiguous));
        // A quoted path is read by its quoting.
        assert_eq!(listed("DRV:7,2,999,0,\"a,\\\"b\\\"\",\"c,d\",\"/dev/sr-synthetic-fixture\"\r\n"), Ok(7));
    }

    #[test]
    fn a_malformed_or_oversized_listing_names_no_drive() {
        for bad in [
            "DRV:x,2,999,0,\"d\",\"n\",\"/dev/sr-synthetic-fixture\"",
            "DRV:-1,2,999,0,\"d\",\"n\",\"/dev/sr-synthetic-fixture\"",
            "DRV:99999999999,2,999,0,\"d\",\"n\",\"/dev/sr-synthetic-fixture\"",
            "DRV:0,2,999,0,\"d\",\"/dev/sr-synthetic-fixture\"",
            "DRV:0,2,999,0,\"d\",\"n\",\"/dev/sr-synthetic-fixture",
            // One field too many, as a disc label `n","/dev/...` left
            // unescaped would make it: the field in the device's place is
            // not taken.
            "DRV:1,2,999,0,\"d\",\"n\",\"/dev/sr-synthetic-fixture\",\"/dev/sr-synthetic-other\"",
            // A label swallowing the field after it by a trailing escape.
            "DRV:1,2,999,0,\"d\",\"/dev/sr-synthetic-fixture\\\",\"/dev/sr-synthetic-other\"",
            // Text after a closing quote, or a quote in an unquoted field.
            "DRV:0,2,999,0,\"d\"x,\"n\",\"/dev/sr-synthetic-fixture\"",
            "DRV:0,2,999,0,d\"x,\"n\",\"/dev/sr-synthetic-fixture\"",
            "DRV:0,2,999,0,\"d\",\"n\",\"/dev/sr-synthetic-fixture\"\"",
        ] {
            // Malformed anywhere, even beside a good line for the drive.
            assert_eq!(listed(&format!("{}{bad}\n", drv(0, DEVICE))), Err(Unresolved::Malformed), "{bad}");
            assert_eq!(listed(&format!("{bad}\n{}", drv(0, DEVICE))), Err(Unresolved::Malformed), "{bad}");
        }
        let overlong = format!("DRV:0,2,999,0,\"{}\",\"n\",\"{DEVICE}\"\n", "x".repeat(MAX_MESSAGE));
        assert_eq!(listed(&overlong), Err(Unresolved::Malformed));
        let mut many = drv(0, DEVICE);
        for index in 1..MAX_LISTED_DRIVES as u32 {
            many.push_str(&drv(index, ""));
        }
        assert_eq!(listed(&many), Ok(0));
        many.push_str(&drv(MAX_LISTED_DRIVES as u32, ""));
        assert_eq!(listed(&many), Err(Unresolved::Malformed));
    }

    /// A copy by a stand-in that answers the listing with `listing` and
    /// exits `status`, and backs up as [`stand_in_printing`] does.
    async fn copy_listing(name: &str, listing: &str, status: i32) -> (Copied, PathBuf) {
        let body = format!(
            "{}for into; do :; done\nprintf '%s\\n' \"$@\" > \"$0.args\"\nmkdir -p \"$into/BDMV\"\nprintf 'x' > \"$into/BDMV/index.bdmv\"\nexit 0\n",
            listing_branch(listing, status)
        );
        let (dir, exe) = stand_in(name, &body);
        let into = dir.join("tree");
        std::fs::create_dir_all(&into).unwrap();
        let adapter = MakeMkv { executable: exe.clone(), home: Some(registered_home(&dir)), stated_registered: true, keyed: KeyHome::default() };
        let (tx, _rx) = crate::reader::events();
        (adapter.copy(&target(), &into, tx, CancellationToken::new()).await, exe)
    }

    fn backup_source(exe: &Path) -> Option<String> {
        std::fs::read_to_string(exe.with_extension("sh.args")).ok().and_then(|args| args.lines().nth(5).map(str::to_owned))
    }

    #[tokio::test]
    async fn the_backup_reads_the_listed_index_and_never_runs_unresolved() {
        let several = format!("{}{}{}", drv(0, "/dev/sr-synthetic-other"), drv(1, ""), drv(3, DEVICE));
        let (copied, exe) = copy_listing("makemkv-list-third", &several, 0).await;
        assert_eq!(copied.end, PassEnd::PassDone);
        assert_eq!(backup_source(&exe).as_deref(), Some("disc:3"));

        for (name, listing, status, why) in [
            ("makemkv-list-absent", format!("{}{}", drv(0, "/dev/sr-synthetic-other"), drv(1, "")), 0, Unresolved::NotListed),
            ("makemkv-list-twice", format!("{}{}", drv(0, DEVICE), drv(1, DEVICE)), 0, Unresolved::Ambiguous),
            ("makemkv-list-malformed", "DRV:0,2,999,0,\"d\"\n".to_owned(), 0, Unresolved::Malformed),
            // A listing that failed is not read, even where it names the drive.
            ("makemkv-list-failed", drv(0, DEVICE), 2, Unresolved::ListingFailed),
        ] {
            let (copied, exe) = copy_listing(name, &listing, status).await;
            assert_eq!(copied.end, PassEnd::PassReaderDriveUnresolved, "{name}");
            // The one end, its cause told in the log.
            assert_eq!(copied.said.lines().last(), Some(format!("MakeMKV drive listing: {}", why.said()).as_str()), "{name}");
            assert!(copied.files.is_empty(), "{name}");
            assert_eq!(backup_source(&exe), None, "{name}: the backup ran");
        }
    }

    #[tokio::test]
    async fn a_listing_that_does_not_end_is_stopped_at_its_bound() {
        // It blocks opening a pipe nobody writes; only the bound ends it.
        let body = "if [ \"$3\" = info ]; then\nmkfifo \"$0.fifo\"\nread never < \"$0.fifo\"\ntouch \"$0.unblocked\"\nexit 0\nfi\nprintf '%s\\n' \"$@\" > \"$0.args\"\nexit 0\n";
        let (dir, exe) = stand_in("makemkv-list-hangs", body);
        let into = dir.join("tree");
        std::fs::create_dir_all(&into).unwrap();
        let adapter = MakeMkv { executable: exe.clone(), home: Some(registered_home(&dir)), stated_registered: true, keyed: KeyHome::default() };
        let (tx, _rx) = crate::reader::events();
        let copied =
            tokio::time::timeout(Duration::from_secs(120), adapter.copy_within(&target(), &into, tx, CancellationToken::new(), Duration::from_millis(50)))
                .await
                .expect("the listing was not stopped");
        assert_eq!(copied.end, PassEnd::PassReaderDriveUnresolved);
        assert_eq!(copied.said.lines().last(), Some(format!("MakeMKV drive listing: {}", Unresolved::ListingTimedOut.said()).as_str()));
        assert!(!exe.with_extension("sh.unblocked").exists(), "the listing ended by itself");
        assert!(!exe.with_extension("sh.args").exists(), "the backup ran");
        // Its run record went with it.
        assert!(!crate::reader::leftover::record_for(&into).unwrap().exists());
    }

    // ------------------------------------------------------- title reads

    use crate::reader::titles::{Scan, TitleCopy, TitleEnd, TitleReader};

    /// A stand-in `makemkvcon` for title reads: the drive listing answers
    /// [`LISTING`]; the scan (`info` fourth) records its arguments and
    /// prints `scan`; a title read (`mkv` fifth) records its arguments and
    /// runs `read` with `$title` and `$into` set.
    fn stand_in_titles(name: &str, scan: &str, read: &str) -> (PathBuf, PathBuf) {
        let body = format!(
            "{}if [ \"$4\" = info ]; then\nprintf '%s\\n' \"$@\" > \"$0.scan\"\ncat <<'EOF'\n{scan}EOF\nexit 0\nfi\n\
             if [ \"$5\" = mkv ]; then\nprintf '%s\\n' \"$@\" > \"$0.mkv.$7\"\ntitle=\"$7\"\ninto=\"$8\"\n{read}\nfi\nexit 9\n",
            listing_branch(LISTING, 0)
        );
        stand_in(name, &body)
    }

    fn titles_adapter(dir: &Path, exe: &Path) -> MakeMkv {
        MakeMkv { executable: exe.to_path_buf(), home: Some(registered_home(dir)), stated_registered: true, keyed: KeyHome::default() }
    }

    async fn scanned(adapter: &MakeMkv, dir: &Path) -> Result<Scan, PassEnd> {
        let work = dir.join("scan");
        std::fs::create_dir_all(&work).unwrap();
        let (tx, _rx) = crate::reader::events();
        adapter.scan(&target(), &work, tx, CancellationToken::new()).await.result
    }

    async fn read_title(adapter: &MakeMkv, dir: &Path, scan: &Scan, title: u32) -> (TitleCopy, Vec<ReaderEvent>) {
        let into = dir.join(format!("t{title}"));
        std::fs::create_dir_all(&into).unwrap();
        let (tx, rx) = crate::reader::events();
        let copy = adapter.read(&target(), scan, title, &into, 1000, tx, CancellationToken::new()).await;
        (copy, rx.sent())
    }

    const WRITES: &str = "echo 'MSG:5014,0,1,\"x\",\"%1\",\"x\"'\necho 'PRGV:0,0,65536'\necho 'PRGV:10,32768,65536'\necho 'PRGV:20,65536,65536'\n\
        printf 'mkv-bytes' > \"$into/SYNTH_t0$title.mkv\"\nprintf 'other' > \"$into/extra.mkv\"\nmkdir \"$into/sub\"\n\
        echo 'MSG:5036,0,1,\"x\",\"%1\",\"x\"'\nexit 0";

    #[tokio::test]
    async fn a_title_scan_and_read_use_the_same_switches_and_take_only_the_named_mkv() {
        use crate::reader::titles::tests::CAPTURED_SHAPE;
        let (dir, exe) = stand_in_titles("makemkv-titles", CAPTURED_SHAPE, WRITES);
        let adapter = titles_adapter(&dir, &exe);
        let scan = scanned(&adapter, &dir).await.unwrap();
        assert_eq!(scan.drive_index, 0);
        assert_eq!(scan.report.titles.len(), 5);
        let scan_args = std::fs::read_to_string(exe.with_extension("sh.scan")).unwrap();
        assert_eq!(scan_args.lines().collect::<Vec<_>>(), ["-r", "--noscan", "--minlength=0", "info", "disc:0"]);
        let (copy, events) = read_title(&adapter, &dir, &scan, 5).await;
        let into = dir.join("t5");
        assert_eq!(copy.end, TitleEnd::Written { path: into.join("SYNTH_t05.mkv"), bytes: 9 });
        assert!(!copy.hashes_unverified);
        let read_args = std::fs::read_to_string(exe.with_extension("sh.mkv.5")).unwrap();
        let into_arg = into.to_string_lossy();
        assert_eq!(read_args.lines().collect::<Vec<_>>(), ["-r", "--noscan", "--minlength=0", "--progress=-same", "mkv", "disc:0", "5", &into_arg]);
        // Progress is scaled to the bytes the title is expected to be.
        assert!(events.contains(&ReaderEvent::Progress { bytes_done: 500, bytes_total: 1000 }), "{events:?}");
        assert_eq!(events.last(), Some(&ReaderEvent::Progress { bytes_done: 1000, bytes_total: 1000 }));
    }

    /// MakeMKV opens the disc as a task of its own, whose bar climbs and
    /// then starts again from nothing when the copy begins.
    #[tokio::test]
    async fn a_title_read_does_not_count_the_bar_of_opening_the_disc() {
        use crate::reader::titles::tests::CAPTURED_SHAPE;
        const OPENS_FIRST: &str = "echo 'PRGT:5018,0,\"Scanning CD-ROM devices\"'\necho 'PRGV:65536,65536,65536'\n\
            echo 'PRGT:3404,0,\"Opening Blu-ray disc\"'\necho 'PRGV:0,0,65536'\necho 'PRGV:5095,5095,65536'\n\
            echo 'PRGT:5024,0,\"Saving all titles to MKV files\"'\necho 'PRGV:0,0,65536'\necho 'PRGV:656,656,65536'\n\
            printf 'mkv-bytes' > \"$into/SYNTH_t0$title.mkv\"\necho 'MSG:5036,0,1,\"x\",\"%1\",\"x\"'\nexit 0";
        let (dir, exe) = stand_in_titles("makemkv-title-opens-first", CAPTURED_SHAPE, OPENS_FIRST);
        let adapter = titles_adapter(&dir, &exe);
        let scan = scanned(&adapter, &dir).await.unwrap();
        let (copy, events) = read_title(&adapter, &dir, &scan, 5).await;
        assert_eq!(copy.end, TitleEnd::Written { path: dir.join("t5").join("SYNTH_t05.mkv"), bytes: 9 });
        let progress: Vec<u64> = events
            .iter()
            .filter_map(|event| match event {
                ReaderEvent::Progress { bytes_done, .. } => Some(*bytes_done),
                ReaderEvent::Preparing | ReaderEvent::FileDone { .. } | ReaderEvent::Suspect(_) => None,
            })
            .collect();
        // Only the copy's own bar: nothing, then 656 of 65536 of 1000 bytes.
        assert_eq!(progress, [0, 10], "{events:?}");
        assert!(events.contains(&ReaderEvent::Preparing));
    }

    #[tokio::test]
    async fn a_title_read_ends_by_its_messages_and_by_what_it_wrote() {
        use crate::reader::titles::tests::CAPTURED_SHAPE;
        let message = |code: u32| format!("echo 'MSG:{code},0,1,\"x\",\"%1\",\"x\"'\nprintf 'x' > \"$into/SYNTH_t0$title.mkv\"\nexit 0");
        for (name, read, end) in [
            ("makemkv-title-read-error", message(2003), TitleEnd::Title(TitleOutcome::ReadError)),
            ("makemkv-title-saved-error", message(5003), TitleEnd::Title(TitleOutcome::ReadError)),
            ("makemkv-title-skipped", message(SKIPPED), TitleEnd::Title(TitleOutcome::ReadError)),
            ("makemkv-title-hash", message(5079), TitleEnd::Title(TitleOutcome::HashMismatch)),
            ("makemkv-title-failed", message(5080), TitleEnd::Title(TitleOutcome::Failed)),
            ("makemkv-title-auth", message(3306), TitleEnd::Pass(PassEnd::PassReaderAuthRefused)),
            ("makemkv-title-nothing", "exit 0".to_owned(), TitleEnd::Title(TitleOutcome::Failed)),
            ("makemkv-title-empty", ": > \"$into/SYNTH_t0$title.mkv\"\nexit 0".to_owned(), TitleEnd::Title(TitleOutcome::Failed)),
            ("makemkv-title-link", "ln -s /etc/hosts \"$into/SYNTH_t0$title.mkv\"\nexit 0".to_owned(), TitleEnd::Title(TitleOutcome::Failed)),
            ("makemkv-title-other-name", "printf 'x' > \"$into/other.mkv\"\nexit 0".to_owned(), TitleEnd::Title(TitleOutcome::Failed)),
            ("makemkv-title-exit", "printf 'x' > \"$into/SYNTH_t0$title.mkv\"\nexit 1".to_owned(), TitleEnd::Title(TitleOutcome::Failed)),
        ] {
            let (dir, exe) = stand_in_titles(name, CAPTURED_SHAPE, &read);
            let adapter = titles_adapter(&dir, &exe);
            let scan = scanned(&adapter, &dir).await.unwrap();
            assert_eq!(read_title(&adapter, &dir, &scan, 6).await.0.end, end, "{name}");
        }
        // Unverified hashes are carried, not a failure.
        let (dir, exe) = stand_in_titles("makemkv-title-unverified", CAPTURED_SHAPE, &message(UNVERIFIED));
        let adapter = titles_adapter(&dir, &exe);
        let scan = scanned(&adapter, &dir).await.unwrap();
        let (copy, _) = read_title(&adapter, &dir, &scan, 6).await;
        assert!(matches!(copy.end, TitleEnd::Written { .. }) && copy.hashes_unverified);
        // A title the scan gave no output name is never run.
        let (copy, _) = read_title(&adapter, &dir, &scan, 2).await;
        assert_eq!(copy.end, TitleEnd::Title(TitleOutcome::Failed));
        assert!(!exe.with_extension("sh.mkv.2").exists());
    }

    #[tokio::test]
    async fn title_reads_need_a_registration_and_a_good_scan() {
        use crate::reader::titles::tests::CAPTURED_SHAPE;
        let (dir, exe) = stand_in_titles("makemkv-title-unregistered", CAPTURED_SHAPE, WRITES);
        let unregistered = MakeMkv { executable: exe.clone(), home: Some(dir.join("nohome")), stated_registered: false, keyed: KeyHome::default() };
        let work = dir.join("scan");
        std::fs::create_dir_all(&work).unwrap();
        let (tx, _rx) = crate::reader::events();
        assert_eq!(
            unregistered.scan_within(&target(), &work, tx, CancellationToken::new(), LISTING_BOUND, SCAN_BOUND).await.result,
            Err(PassEnd::PassReaderRegistrationRequired)
        );
        assert!(!exe.with_extension("sh.listing").exists() && !exe.with_extension("sh.scan").exists(), "nothing ran");
        let scan = scanned(&titles_adapter(&dir, &exe), &dir).await.unwrap();
        let into = dir.join("t5");
        std::fs::create_dir_all(&into).unwrap();
        let (tx, _rx) = crate::reader::events();
        let unregistered_on_linux = MakeMkv { stated_registered: false, ..unregistered };
        let copy = unregistered_on_linux.read(&target(), &scan, 5, &into, 1, tx, CancellationToken::new()).await;
        assert_eq!(copy.end, TitleEnd::Pass(PassEnd::PassReaderRegistrationRequired));
        assert!(!exe.with_extension("sh.mkv.5").exists());

        // A scan whose messages or exit say it failed, or that lists no
        // count, is no scan.
        for (name, scan) in [
            ("makemkv-scan-open-failed", "MSG:5069,0,0,\"x\",\"%1\"\nTCOUNT:0\n".to_owned()),
            ("makemkv-scan-auth", format!("MSG:3306,0,0,\"x\",\"%1\"\n{CAPTURED_SHAPE}")),
            ("makemkv-scan-no-count", "MSG:5010,0,0,\"x\",\"%1\"\n".to_owned()),
        ] {
            let (dir, exe) = stand_in_titles(name, &scan, WRITES);
            let end = scanned(&titles_adapter(&dir, &exe), &dir).await.unwrap_err();
            let expected = if name == "makemkv-scan-auth" { PassEnd::PassReaderAuthRefused } else { PassEnd::PassReaderFailed };
            assert_eq!(end, expected, "{name}");
        }
        // The drive must be named, as for a backup.
        let body = format!("{}exit 0\n", listing_branch(&drv(0, "/dev/sr-synthetic-other"), 0));
        let (dir, exe) = stand_in("makemkv-scan-unresolved", &body);
        assert_eq!(scanned(&titles_adapter(&dir, &exe), &dir).await.unwrap_err(), PassEnd::PassReaderDriveUnresolved);
    }

    #[tokio::test]
    async fn a_scan_past_its_bounds_or_its_time_is_stopped() {
        // Endless output: stopped once past the lines read.
        let body = format!("{}if [ \"$4\" = info ]; then\necho 'TCOUNT:1'\nexec yes 'SINFO:0,0,1,6201,\"Video\"'\nfi\nexit 9\n", listing_branch(LISTING, 0));
        let (dir, exe) = stand_in("makemkv-scan-endless", &body);
        let scan = tokio::time::timeout(Duration::from_secs(120), scanned(&titles_adapter(&dir, &exe), &dir)).await.expect("the scan was not stopped");
        assert_eq!(scan.unwrap_err(), PassEnd::PassReaderFailed);
        // Silence: stopped at its time bound.
        let body = format!(
            "{}if [ \"$4\" = info ]; then\nmkfifo \"$0.fifo\"\nread never < \"$0.fifo\"\ntouch \"$0.unblocked\"\nfi\nexit 0\n",
            listing_branch(LISTING, 0)
        );
        let (dir, exe) = stand_in("makemkv-scan-hangs", &body);
        let work = dir.join("scan");
        std::fs::create_dir_all(&work).unwrap();
        let (tx, _rx) = crate::reader::events();
        let scan = tokio::time::timeout(
            Duration::from_secs(120),
            titles_adapter(&dir, &exe).scan_within(&target(), &work, tx, CancellationToken::new(), LISTING_BOUND, Duration::from_millis(50)),
        )
        .await
        .expect("the scan was not stopped");
        assert_eq!(scan.result, Err(PassEnd::PassReaderFailed));
        assert!(!exe.with_extension("sh.unblocked").exists(), "the scan ended by itself");
        assert!(!crate::reader::leftover::record_for(&work).unwrap().exists(), "its run record went with it");
    }

    #[tokio::test]
    async fn a_cancelled_title_read_stops_its_reader_and_ends_the_pass() {
        use crate::reader::titles::tests::CAPTURED_SHAPE;
        let read = "echo 'MSG:1005,0,1,\"x\",\"%1\",\"x\"'\nmkfifo \"$0.fifo\"\nread never < \"$0.fifo\"\ntouch \"$0.unblocked\"\nexit 0";
        let (dir, exe) = stand_in_titles("makemkv-title-cancel", CAPTURED_SHAPE, read);
        let adapter = titles_adapter(&dir, &exe);
        let scan = scanned(&adapter, &dir).await.unwrap();
        let into = dir.join("t5");
        std::fs::create_dir_all(&into).unwrap();
        let (tx, mut rx) = crate::reader::events();
        let cancel = CancellationToken::new();
        let copy = adapter.read(&target(), &scan, 5, &into, 1, tx, cancel.clone());
        let copy = tokio::spawn(copy);
        // Cancelled once it shows it is working.
        assert_eq!(tokio::time::timeout(Duration::from_secs(120), rx.recv()).await.unwrap(), Some(ReaderEvent::Preparing));
        cancel.cancel();
        let copy = tokio::time::timeout(Duration::from_secs(120), copy).await.expect("the read was not stopped").unwrap();
        assert_eq!(copy.end, TitleEnd::Pass(PassEnd::PassCancelled));
        assert!(!exe.with_extension("sh.unblocked").exists());
    }

    #[test]
    fn title_reads_are_for_blu_ray_and_uhd_only() {
        let adapter = MakeMkv { executable: PathBuf::new(), home: None, stated_registered: true, keyed: KeyHome::default() };
        assert!(TitleReader::reads(&adapter, DiscFormat::BluRay));
        assert!(TitleReader::reads(&adapter, DiscFormat::Uhd));
        assert!(TitleReader::reads(&adapter, DiscFormat::Dvd));
        assert!(!TitleReader::reads(&adapter, DiscFormat::Unknown));
    }
}
