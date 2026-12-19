//! Optical drives and navigation. Device access is blocking. Callers use
//! a blocking task for inventory, navigation and tray operations.
use std::io::Read;
use std::sync::Arc;

use scryer_transcode_command::DiscFile;
use scryer_transcode_link::checkin::{Drive, DriveState, OPTICAL_CONTRACT, Optical, Reader};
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
pub use fake::FakeRead;
#[cfg(any(target_os = "linux", all(test, unix)))]
pub mod linux;
#[cfg(any(target_os = "linux", all(test, unix)))]
mod linux_backend;
pub mod navigation;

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
    fn readers(&self) -> Vec<Reader>;
    fn state(&self, drive: &str) -> Option<Drive>;
    fn watch(&self) -> watch::Receiver<u64>;
    fn open(&self, drive: &str, generation: u64) -> Result<Box<dyn DiscFolder>, PassEnd>;
    fn eject(&self, drive: &str, generation: u64) -> Result<(), &'static str>;
}

/// With no backend there is no hardware discovery or polling.
#[derive(Clone, Default)]
pub struct Inventory {
    backend: Option<Arc<dyn DriveBackend>>,
    #[cfg(any(test, feature = "optical-fake"))]
    fake: Option<Arc<fake::Fake>>,
    idle: watch::Sender<u64>,
}

impl Inventory {
    pub fn new(backend: Arc<dyn DriveBackend>) -> Self {
        Self { backend: Some(backend), ..Self::default() }
    }

    #[cfg(any(test, feature = "optical-fake"))]
    pub fn fake(root: std::path::PathBuf) -> Self {
        let fake = Arc::new(fake::Fake::new(root));
        Self { fake: Some(fake.clone()), ..Self::new(fake) }
    }

    /// Only a fixture created by Inventory::fake can supply stream bytes.
    #[cfg(any(test, feature = "optical-fake"))]
    pub fn fake_read(&self, source: &DriveSource, files: Vec<DiscFile>, cancelled: impl Fn() -> bool) -> Result<FakeRead, PassEnd> {
        self.fake.as_ref().ok_or(PassEnd::PassReaderUnavailable)?.start_read(source, files, &cancelled)
    }

    pub fn checkin(&self) -> Optical {
        Optical {
            contract: OPTICAL_CONTRACT,
            drives: self.backend.as_ref().map_or_else(Vec::new, |b| b.list()),
            readers: self.backend.as_ref().map_or_else(Vec::new, |b| b.readers()),
        }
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
        if state.state == DriveState::Empty {
            return Err(PassEnd::PassDiscRemoved);
        }
        if state.generation != source.generation {
            return Err(PassEnd::PassDiscChanged);
        }
        if !matches!(state.state, DriveState::Ready | DriveState::Reading) {
            return Err(PassEnd::PassDiscUnreadable);
        }
        result
    }
}
