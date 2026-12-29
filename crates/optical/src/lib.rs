//! Optical drives and navigation. Device access is blocking. Callers use
//! a blocking task for inventory, navigation and tray operations.
use std::io::Read;
use std::sync::{Arc, Mutex};

use scryer_transcode_command::{DiscFile, RangeRead};
use scryer_transcode_link::checkin::{DiscFormat, Drive, DriveState, OPTICAL_CONTRACT, Optical};
use scryer_transcode_link::messages::{DriveSource, EjectRefusal, PassEnd};
use scryer_transcode_link::navigation_fault::{NavigationFault, NavigationFaultKind as Fault};
use tokio::sync::watch;

// The synthetic drive and reader exist for tests. A release is built with
// optimizations and without debug assertions, so a build that unified this
// feature into one (through a dependent's features) stops here.
#[cfg(all(feature = "optical-fake", not(debug_assertions)))]
compile_error!("the optical-fake feature is for test builds only and is never built into an optimized binary");

pub mod access_points;
#[cfg(any(test, feature = "optical-fake"))]
mod fake;
#[cfg(any(test, feature = "optical-fake"))]
pub use fake::{FakeFaults, FakeGate, FakeReader};
#[cfg(any(test, feature = "optical-fake"))]
pub use menu_clips::{FakeDisc, FakeMenuClips, FakeRanges};
mod decrypt;
mod device_folder;
mod disc_kind;
pub mod dvd_sectors;
pub mod java_files;
#[cfg(any(target_os = "linux", all(test, unix)))]
pub mod linux;
#[cfg(any(target_os = "linux", all(test, unix)))]
mod linux_backend;
#[cfg(any(target_os = "linux", all(test, unix)))]
mod linux_sectors;
#[cfg(any(target_os = "macos", test))]
mod macos;
pub mod menu;
pub mod menu_clips;
#[cfg(any(test, feature = "fixtures"))]
pub mod menu_fixture;
pub mod navigation;
pub mod reader;
mod unread;
pub use navigation::Noted;
pub use unread::{Unread, io_fault};
#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code, reason = "only the tree walk is used where the system does not mount the disc"))]
mod volume;
#[cfg(any(windows, test))]
mod windows;

#[cfg(any(test, feature = "optical-fake"))]
mod iso_fixture;
#[cfg(test)]
mod tests;

/// A mounted volume or a directory view over a seekable device. Dropping
/// this handle releases the drive. Paths are relative to the disc root.
pub trait DiscFolder {
    fn list(&self, cancelled: &dyn Fn() -> bool) -> Result<Vec<DiscFile>, Unread>;
    fn read(&self, path: &str) -> Result<Box<dyn Read>, Unread>;
}

pub trait DriveBackend: Send + Sync {
    /// Whether a drive this backend may use is attached now. It looks at no
    /// disc and starts nothing.
    fn present(&self) -> bool;
    fn list(&self) -> Vec<Drive>;
    fn state(&self, drive: &str) -> Option<Drive>;
    /// [`DriveBackend::state`], with what the system answered when that is
    /// why the drive is not ready.
    fn look(&self, drive: &str) -> Option<(Drive, Option<NavigationFault>)> {
        self.state(drive).map(|drive| (drive, None))
    }
    fn watch(&self) -> watch::Receiver<u64>;
    fn open(&self, drive: &str, generation: u64) -> Result<Box<dyn DiscFolder>, Unread>;
    /// The device a reader is given for this disc, refused like `open`.
    fn target(&self, drive: &str, generation: u64) -> Result<reader::DriveTarget, Unread>;
    fn eject(&self, drive: &str, generation: u64) -> Result<(), EjectRefusal>;
}

/// With no backend there is no hardware discovery or polling. Readers are
/// tried in the order a read pass names them; without one no disc is read.
#[derive(Clone, Default)]
pub struct Inventory {
    backend: Option<Arc<dyn DriveBackend>>,
    readers: Vec<Arc<dyn reader::ReaderAdapter>>,
    idle: watch::Sender<u64>,
    /// Readers an earlier process of this worker left running that could
    /// not be ended: each drive one holds is unavailable until it is gone.
    left: Arc<Mutex<Vec<reader::leftover::Recorded>>>,
    /// The reader of chosen titles (MakeMKV), when the worker has one.
    title_reader: Option<Arc<dyn reader::titles::TitleReader>>,
    /// What fetches a disc's menu clips ahead of a read, when the worker
    /// answers that at all.
    menu_clips: Option<Arc<dyn menu_clips::MenuClipFetcher>>,
}

impl Inventory {
    pub fn new(backend: Arc<dyn DriveBackend>) -> Self {
        Self { backend: Some(backend), ..Self::default() }
    }

    /// The synthetic drive over `root`, with the fake reader as FreeMKV. A
    /// read of the drive's own of the gate's file blocks at it.
    #[cfg(any(test, feature = "optical-fake"))]
    pub fn fake(root: std::path::PathBuf, gate: Option<FakeGate>) -> Self {
        Self::new(Arc::new(fake::Fake::new(root, gate))).with_readers(vec![Arc::new(FakeReader::new(scryer_transcode_command::ReaderKind::FreeMkv))])
    }

    /// The macOS drive, through Disk Arbitration and its mounted volume.
    /// Every optical drive, each with the discs found in it.
    /// `--optical-drive` names no macOS drive, so a list of them leaves
    /// none. Construction does no I/O; Disk Arbitration starts on the first
    /// poll.
    #[cfg(target_os = "macos")]
    pub fn macos(drives: &[std::path::PathBuf]) -> Self {
        let changes = watch::Sender::default();
        let allowed = drives.iter().map(|d| d.to_string_lossy().into_owned()).collect();
        Self::new(Arc::new(volume::Volumes::new(macos::Mac::new(changes.clone()), allowed, changes)))
    }

    /// The Windows drives of type CD-ROM, read through their drive
    /// letters. `--optical-drive` takes letters (`E:`). Construction does
    /// no I/O.
    #[cfg(windows)]
    pub fn windows(drives: &[std::path::PathBuf]) -> Self {
        let allowed = drives.iter().map(|d| d.to_string_lossy().into_owned()).collect();
        Self::new(Arc::new(volume::Volumes::new(windows::Win, allowed, watch::Sender::default())))
    }

    pub fn with_readers(self, readers: Vec<Arc<dyn reader::ReaderAdapter>>) -> Self {
        Self { readers, ..self }
    }

    /// The reader of chosen titles; its reader kind's check-in entry says
    /// it reads titles.
    pub fn with_title_reader(self, title_reader: Option<Arc<dyn reader::titles::TitleReader>>) -> Self {
        Self { title_reader, ..self }
    }

    /// What fetches menu clips. The check-in says the worker answers a
    /// request for them, which may still be a typed refusal.
    pub fn with_menu_clips(self, menu_clips: Option<Arc<dyn menu_clips::MenuClipFetcher>>) -> Self {
        Self { menu_clips, ..self }
    }

    /// Readers left running by an earlier process of this worker that
    /// could not be ended ([`reader::leftover::Left::Running`]). Each drive
    /// one holds is reported unavailable, and is not read, opened or
    /// ejected, until that reader is gone; nothing else is done to it.
    pub fn hold_for_left_readers(&self, left: Vec<reader::leftover::Recorded>) {
        *self.left.lock().unwrap_or_else(|e| e.into_inner()) = left;
    }

    /// Whether a left reader still holds `drive`. Readers that are gone are
    /// forgotten.
    fn held_by_left_reader(&self, drive: &str) -> bool {
        let mut left = self.left.lock().unwrap_or_else(|e| e.into_inner());
        if left.is_empty() {
            return false;
        }
        left.retain(reader::leftover::Recorded::alive);
        left.iter().any(|r| r.drive == drive)
    }

    /// Whether a drive is attached: none is spun up, and no disc is looked
    /// at. Blocking.
    pub fn has_drive(&self) -> bool {
        self.backend.as_ref().is_some_and(|b| b.present())
    }

    /// The adapter for a reader kind.
    pub fn reader(&self, kind: scryer_transcode_command::ReaderKind) -> Option<Arc<dyn reader::ReaderAdapter>> {
        self.readers.iter().find(|r| r.kind() == kind).cloned()
    }

    pub fn checkin(&self) -> Optical {
        Optical {
            contract: OPTICAL_CONTRACT,
            resume_reads: true,
            hold_reads: true,
            title_builds: Some(scryer_transcode_link::checkin::TitleBuilds { analysis: mediaprobe::ANALYSIS_REVISION }),
            menu_clips: self.menu_clips.is_some(),
            // By the same helper, from the same open disc.
            early_previews: self.menu_clips.is_some(),
            clip_ranges: self.menu_clips.as_ref().is_some_and(|m| m.reads_ranges()),
            // A menu is drawn from the files fetched for it, or from a read's.
            menu_pages: self.menu_clips.is_some() || !self.readers.is_empty(),
            drives: self
                .backend
                .as_ref()
                .map_or_else(Vec::new, |b| b.list())
                .into_iter()
                .map(|d| if self.held_by_left_reader(&d.id) { Drive { state: DriveState::Unavailable, ..d } } else { d })
                .collect(),
            readers: self
                .readers
                .iter()
                .map(|r| {
                    let title_read = self.title_reader.as_ref().is_some_and(|t| t.kind() == r.kind());
                    scryer_transcode_link::checkin::Reader { title_read, ..r.check() }
                })
                .collect(),
        }
    }

    /// Before a reader starts: the disc is the one the job names, by
    /// generation and fingerprint, and its stream files are `files` in
    /// order. Returns the device the reader is given, and the disc's
    /// navigation frame. `noted` is as for [`Inventory::navigation_noting`].
    pub fn prepare_read(
        &self,
        source: &DriveSource,
        files: &[DiscFile],
        cancelled: impl Fn() -> bool,
        noted: impl Fn(Noted<'_>),
    ) -> Result<(reader::DriveTarget, Vec<u8>), Unread> {
        let as_listed = |streams: &[(&str, u64)]| streams.iter().copied().eq(files.iter().map(|f| (f.path.as_str(), f.length)));
        self.prepare_streams(source, !files.is_empty(), as_listed, files.iter().map(|f| f.length).sum(), &cancelled, noted)
    }

    /// [`Inventory::prepare_read`] for a read of parts of clips: the disc
    /// lists each clip of `read` with the length named there. The clips the
    /// read leaves out are not looked for.
    pub fn prepare_ranges(
        &self,
        source: &DriveSource,
        read: &RangeRead,
        cancelled: impl Fn() -> bool,
        noted: impl Fn(Noted<'_>),
    ) -> Result<reader::DriveTarget, Unread> {
        let files = read.merged().ok_or(PassEnd::PassRefused)?;
        let as_listed = |streams: &[(&str, u64)]| {
            let listed: std::collections::HashMap<String, u64> = streams.iter().map(|(path, length)| (path.to_ascii_uppercase(), *length)).collect();
            read.ranges.iter().all(|r| listed.get(&r.path.to_ascii_uppercase()) == Some(&r.clip_length))
        };
        self.prepare_streams(source, true, as_listed, files.iter().map(|f| f.length).sum(), &cancelled, noted).map(|(target, _)| target)
    }

    /// The disc is the one the job names and its stream files, by path and
    /// length, are `as_listed`; a reader is to read `bytes` of them.
    fn prepare_streams(
        &self,
        source: &DriveSource,
        asked: bool,
        as_listed: impl Fn(&[(&str, u64)]) -> bool,
        bytes: u64,
        cancelled: &dyn Fn() -> bool,
        noted: impl Fn(Noted<'_>),
    ) -> Result<(reader::DriveTarget, Vec<u8>), Unread> {
        if source.fingerprint.is_none() || !asked {
            return Err(PassEnd::PassRefused.into());
        }
        let frame = self.navigation_noting(source, cancelled, noted)?;
        let nav = navigation::decode(&frame).map_err(|end| Unread::new(end, Fault::FrameNotDecoded))?;
        let streams = nav.entries.iter().filter(|e| scryer_transcode_command::disc_stream_file(&e.path));
        if !as_listed(&streams.map(|e| (e.path.as_str(), e.length)).collect::<Vec<_>>()) {
            return Err(Unread::new(PassEnd::PassDiscChanged, Fault::StreamsDiffer));
        }
        if self.held_by_left_reader(&source.drive) {
            return Err(held());
        }
        let mut target = self.backend.as_ref().ok_or_else(gone)?.target(&source.drive, source.generation)?;
        target.listed_bytes = bytes;
        target.listed = nav.entries.iter().map(|e| reader::ListedFile { path: e.path.clone(), length: e.length }).collect();
        drop(nav);
        Ok((target, frame))
    }

    /// Before a title scan or title read starts: the disc is the one the job
    /// names, by generation and fingerprint. Returns the device the reader
    /// is given and the disc's format, from its stream listing. `noted` is as
    /// for [`Inventory::navigation_noting`].
    pub fn prepare_titles(
        &self,
        source: &DriveSource,
        cancelled: impl Fn() -> bool,
        noted: impl Fn(Noted<'_>),
    ) -> Result<(reader::DriveTarget, DiscFormat), Unread> {
        if source.fingerprint.is_none() {
            return Err(PassEnd::PassRefused.into());
        }
        let frame = self.navigation_noting(source, &cancelled, noted)?;
        let nav = navigation::decode(&frame).map_err(|end| Unread::new(end, Fault::FrameNotDecoded))?;
        let streams: Vec<&str> = nav.entries.iter().filter(|e| scryer_transcode_command::disc_stream_file(&e.path)).map(|e| e.path.as_str()).collect();
        let format = if streams.is_empty() { DiscFormat::Unknown } else { reader::format_of(streams) };
        if self.held_by_left_reader(&source.drive) {
            return Err(held());
        }
        let target = self.backend.as_ref().ok_or_else(gone)?.target(&source.drive, source.generation)?;
        Ok((target, format))
    }

    /// Before menu clips are fetched: the drive holds the disc the job names,
    /// by generation. The fetch checks its fingerprint, on its own look at
    /// the disc.
    pub fn prepare_menu_clips(&self, source: &DriveSource) -> Result<reader::DriveTarget, Unread> {
        if self.held_by_left_reader(&source.drive) {
            return Err(held());
        }
        self.backend.as_ref().ok_or_else(gone)?.target(&source.drive, source.generation)
    }

    /// What fetches menu clips, when this worker has it.
    pub fn menu_clips(&self) -> Option<Arc<dyn menu_clips::MenuClipFetcher>> {
        self.menu_clips.clone()
    }

    /// The reader that reads chosen titles, when this worker has one.
    pub fn title_reader(&self) -> Option<Arc<dyn reader::titles::TitleReader>> {
        self.title_reader.clone()
    }

    /// After a reader ends: the disc is still there and still the same one.
    pub fn check_disc(&self, source: &DriveSource) -> Result<(), PassEnd> {
        let state = self.backend.as_ref().and_then(|b| b.state(&source.drive)).ok_or(PassEnd::PassDiscRemoved)?;
        disc_end(&state, source.generation, None).map_err(|unread| unread.end)
    }

    pub fn watch(&self) -> watch::Receiver<u64> {
        self.backend.as_ref().map_or_else(|| self.idle.subscribe(), |b| b.watch())
    }

    pub fn eject(&self, drive: &str, generation: u64) -> Result<(), EjectRefusal> {
        if self.held_by_left_reader(drive) {
            return Err(EjectRefusal::DriveBusy);
        }
        self.backend.as_ref().ok_or(EjectRefusal::DriveNotFound)?.eject(drive, generation)
    }

    /// The disc's navigation frame, or how the look at it ended and what
    /// failed in it.
    pub fn navigation(&self, source: &DriveSource, cancelled: impl Fn() -> bool) -> Result<Vec<u8>, Unread> {
        self.navigation_noting(source, cancelled, |_| {})
    }

    /// [`Inventory::navigation`], telling `noted` of each file with contents
    /// whether it was read, at most
    /// [`scryer_transcode_command::MAX_DISC_FILES`] of them.
    pub fn navigation_noting(&self, source: &DriveSource, cancelled: impl Fn() -> bool, noted: impl Fn(Noted<'_>)) -> Result<Vec<u8>, Unread> {
        if cancelled() {
            return Err(PassEnd::PassCancelled.into());
        }
        let backend = self.backend.as_ref().ok_or_else(gone)?;
        // As for a drive reported unavailable (see `disc_end`).
        if self.held_by_left_reader(&source.drive) {
            return Err(held());
        }
        let folder = backend.open(&source.drive, source.generation)?;
        let result = navigation::encode_noting(folder.as_ref(), source.fingerprint, &cancelled, &noted);
        // The drive's state decides the end; a read that had failed by then
        // is still what is told of it.
        let failed = || result.as_ref().err().and_then(|unread| unread.fault.clone());
        let (state, why) = backend.look(&source.drive).ok_or_else(|| gone().after(failed()))?;
        if cancelled() {
            return Err(PassEnd::PassCancelled.into());
        }
        disc_end(&state, source.generation, why).map_err(|unread| unread.after(failed()))?;
        result
    }
}

/// The worker does not have the drive.
fn gone() -> Unread {
    Unread::new(PassEnd::PassDiscRemoved, Fault::DriveGone)
}

/// A reader an earlier worker left has the drive.
fn held() -> Unread {
    Unread::new(PassEnd::PassDiscUnreadable, Fault::DriveHeld)
}

/// Whether the drive holds the disc of `generation`, ready. `why` is what
/// the system answered when it is not, where that is known.
fn disc_end(state: &Drive, generation: u64, why: Option<NavigationFault>) -> Result<(), Unread> {
    if state.state == DriveState::Empty {
        let io = why.and_then(|why| why.io);
        return Err(Unread { end: PassEnd::PassDiscRemoved, fault: Some(NavigationFault { io, ..NavigationFault::new(Fault::NoDisc) }) });
    }
    if state.generation != generation {
        return Err(Unread::new(PassEnd::PassDiscChanged, Fault::OtherDisc));
    }
    if !matches!(state.state, DriveState::Ready | DriveState::Reading) {
        let why = why.unwrap_or(NavigationFault::new(Fault::DriveNotReady));
        return Err(Unread { end: PassEnd::PassDiscUnreadable, fault: Some(NavigationFault { state: Some(state.state), ..why }) });
    }
    Ok(())
}

/// Open the tray only for a ready drive holding the disc the caller saw.
fn eject_checked(current: &Drive, generation: u64, eject: impl FnOnce() -> std::io::Result<()>) -> Result<(), EjectRefusal> {
    match current.state {
        DriveState::Empty => return Err(EjectRefusal::DiscRemoved),
        DriveState::PermissionDenied => return Err(EjectRefusal::DrivePermissionDenied),
        DriveState::Loading | DriveState::Ready | DriveState::Reading | DriveState::Unavailable | DriveState::Faulted | DriveState::Unknown => {}
    }
    if current.generation != generation {
        return Err(EjectRefusal::DiscChanged);
    }
    if current.state != DriveState::Ready {
        return Err(EjectRefusal::DiscUnreadable);
    }
    eject().map_err(|e| match e.kind() {
        // Mounted or locked by another program.
        std::io::ErrorKind::ResourceBusy => EjectRefusal::DriveBusy,
        std::io::ErrorKind::PermissionDenied => EjectRefusal::DrivePermissionDenied,
        _ => EjectRefusal::DriveNotFound,
    })
}

/// A drive's opaque id: a fixed FNV-1a hash of a platform identity that
/// never leaves the worker, independent of the standard library's hash
/// version. A local resource key, never a secret.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos", windows, test)), allow(dead_code))]
fn opaque_id(identity: &[u8]) -> String {
    let mut hash = 0xcbf29ce484222325_u64;
    for &byte in identity {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}
