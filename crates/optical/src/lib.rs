//! Optical drives and navigation. Device access is blocking. Callers use
//! a blocking task for inventory, navigation and tray operations.
use std::io::Read;
use std::sync::Arc;

use scryer_transcode_command::DiscFile;
use scryer_transcode_link::checkin::{Drive, DriveState, OPTICAL_CONTRACT, Optical};
use scryer_transcode_link::messages::{DriveSource, PassEnd};
use tokio::sync::watch;

// The synthetic drive and reader exist for tests. A release is built with
// optimizations and without debug assertions, so a build that unified this
// feature into one (through a dependent's features) stops here.
#[cfg(all(feature = "optical-fake", not(debug_assertions)))]
compile_error!("the optical-fake feature is for test builds only and is never built into an optimized binary");

#[cfg(any(test, feature = "optical-fake"))]
mod fake;
#[cfg(any(test, feature = "optical-fake"))]
pub use fake::{FakeFaults, FakeGate, FakeReader};
#[cfg(any(target_os = "linux", all(test, unix)))]
pub mod linux;
#[cfg(any(target_os = "linux", all(test, unix)))]
mod linux_backend;
pub mod navigation;
pub mod reader;

#[cfg(all(test, unix))]
mod iso_fixture;
#[cfg(test)]
mod tests;

/// A mounted volume or a directory view over a seekable device. Dropping
/// this handle releases the drive. Paths are relative to the disc root.
pub trait DiscFolder {
    fn list(&self, cancelled: &dyn Fn() -> bool) -> Result<Vec<DiscFile>, PassEnd>;
    fn read(&self, path: &str) -> Result<Box<dyn Read>, PassEnd>;
}

pub trait DriveBackend: Send + Sync {
    fn list(&self) -> Vec<Drive>;
    fn state(&self, drive: &str) -> Option<Drive>;
    fn watch(&self) -> watch::Receiver<u64>;
    fn open(&self, drive: &str, generation: u64) -> Result<Box<dyn DiscFolder>, PassEnd>;
    /// The device a reader is given for this disc, refused like `open`.
    fn target(&self, drive: &str, generation: u64) -> Result<reader::DriveTarget, PassEnd>;
    fn eject(&self, drive: &str, generation: u64) -> Result<(), &'static str>;
}

/// With no backend there is no hardware discovery or polling. Readers are
/// tried in the order a read pass names them; without one no disc is read.
#[derive(Clone, Default)]
pub struct Inventory {
    backend: Option<Arc<dyn DriveBackend>>,
    readers: Vec<Arc<dyn reader::ReaderAdapter>>,
    idle: watch::Sender<u64>,
}

impl Inventory {
    pub fn new(backend: Arc<dyn DriveBackend>) -> Self {
        Self { backend: Some(backend), ..Self::default() }
    }

    /// The synthetic drive over `root`, with the fake reader as FreeMKV.
    #[cfg(any(test, feature = "optical-fake"))]
    pub fn fake(root: std::path::PathBuf) -> Self {
        Self::new(Arc::new(fake::Fake::new(root))).with_readers(vec![Arc::new(FakeReader::new(scryer_transcode_command::ReaderKind::FreeMkv))])
    }

    pub fn with_readers(self, readers: Vec<Arc<dyn reader::ReaderAdapter>>) -> Self {
        Self { readers, ..self }
    }

    /// The adapter for a reader kind.
    pub fn reader(&self, kind: scryer_transcode_command::ReaderKind) -> Option<Arc<dyn reader::ReaderAdapter>> {
        self.readers.iter().find(|r| r.kind() == kind).cloned()
    }

    pub fn checkin(&self) -> Optical {
        Optical {
            contract: OPTICAL_CONTRACT,
            drives: self.backend.as_ref().map_or_else(Vec::new, |b| b.list()),
            readers: self.readers.iter().map(|r| r.check()).collect(),
        }
    }

    /// Before a reader starts: the disc is the one the job names, by
    /// generation and fingerprint, and its stream files are `files` in
    /// order. Returns the device the reader is given.
    pub fn prepare_read(&self, source: &DriveSource, files: &[DiscFile], cancelled: impl Fn() -> bool) -> Result<reader::DriveTarget, PassEnd> {
        if source.fingerprint.is_none() || files.is_empty() {
            return Err(PassEnd::PassRefused);
        }
        let frame = self.navigation(source, &cancelled)?;
        let nav = navigation::decode(&frame)?;
        let streams = nav.entries.iter().filter(|e| scryer_transcode_command::disc_stream_file(&e.path));
        if !streams.map(|e| (e.path.as_str(), e.length)).eq(files.iter().map(|f| (f.path.as_str(), f.length))) {
            return Err(PassEnd::PassDiscChanged);
        }
        let mut target = self.backend.as_ref().ok_or(PassEnd::PassDiscRemoved)?.target(&source.drive, source.generation)?;
        target.listed_bytes = files.iter().map(|f| f.length).sum();
        Ok(target)
    }

    /// After a reader ends: the disc is still there and still the same one.
    pub fn check_disc(&self, source: &DriveSource) -> Result<(), PassEnd> {
        let state = self.backend.as_ref().and_then(|b| b.state(&source.drive)).ok_or(PassEnd::PassDiscRemoved)?;
        disc_end(&state, source.generation)
    }

    pub fn watch(&self) -> watch::Receiver<u64> {
        self.backend.as_ref().map_or_else(|| self.idle.subscribe(), |b| b.watch())
    }

    pub fn eject(&self, drive: &str, generation: u64) -> Result<(), &'static str> {
        self.backend.as_ref().ok_or("OPTICAL_DRIVE_NOT_FOUND")?.eject(drive, generation)
    }

    pub fn navigation(&self, source: &DriveSource, cancelled: impl Fn() -> bool) -> Result<Vec<u8>, PassEnd> {
        if cancelled() {
            return Err(PassEnd::PassCancelled);
        }
        let backend = self.backend.as_ref().ok_or(PassEnd::PassDiscRemoved)?;
        let folder = backend.open(&source.drive, source.generation)?;
        let result = navigation::encode(folder.as_ref(), source.fingerprint, &cancelled);
        let state = backend.state(&source.drive).ok_or(PassEnd::PassDiscRemoved)?;
        if cancelled() {
            return Err(PassEnd::PassCancelled);
        }
        disc_end(&state, source.generation)?;
        result
    }
}

fn disc_end(state: &Drive, generation: u64) -> Result<(), PassEnd> {
    if state.state == DriveState::Empty {
        return Err(PassEnd::PassDiscRemoved);
    }
    if state.generation != generation {
        return Err(PassEnd::PassDiscChanged);
    }
    if !matches!(state.state, DriveState::Ready | DriveState::Reading) {
        return Err(PassEnd::PassDiscUnreadable);
    }
    Ok(())
}
