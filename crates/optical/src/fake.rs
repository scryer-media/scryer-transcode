//! Explicit test backend. The directory itself is the medium. Rename a
//! complete fixture into place to insert it and move it away to remove it.
//! Poll only the root's identity, never the disc's contents.
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use scryer_transcode_command::{DiscFile, MAX_DISC_FILES, ReaderKind};
use scryer_transcode_link::checkin::{DiscFormat, Drive, DriveState, Reader, ReaderMissing};
use scryer_transcode_link::messages::DriveSource;
use scryer_transcode_link::messages::PassEnd::{self, PassDiscUnreadable as Invalid};
use tokio::sync::watch;

use crate::{DiscFolder, DriveBackend, navigation::contents_required};

const ID: &str = "fake";

#[derive(Clone)]
pub(crate) struct Fake {
    root: PathBuf,
    state: Arc<Mutex<State>>,
    changes: watch::Sender<u64>,
}

#[derive(Default)]
struct State {
    stamp: Option<Stamp>,
    generation: u64,
    /// Open views of the disc. A device opens more than once, so this
    /// counts them for the drive's state and never refuses one.
    open: u32,
    ejected: bool,
}

#[derive(PartialEq, Eq)]
struct Stamp {
    #[cfg(unix)]
    inode: u64,
    created: Option<SystemTime>,
    modified: Option<SystemTime>,
}

impl Fake {
    fn acquire(&self, drive: &str, generation: u64) -> Result<Folder, PassEnd> {
        let mut state = self.lock();
        let current = self.refresh(&mut state);
        if drive != ID || current == DriveState::Empty {
            return Err(PassEnd::PassDiscRemoved);
        }
        if state.generation != generation {
            return Err(PassEnd::PassDiscChanged);
        }
        if !matches!(current, DriveState::Ready | DriveState::Reading) {
            return Err(Invalid);
        }
        state.open += 1;
        self.notify();
        Ok(Folder(self.clone()))
    }

    pub(crate) fn start_read(&self, source: &DriveSource, files: Vec<DiscFile>, cancelled: &dyn Fn() -> bool) -> Result<FakeRead, PassEnd> {
        if source.fingerprint.is_none() || files.is_empty() {
            return Err(PassEnd::PassRefused);
        }
        let folder = self.acquire(&source.drive, source.generation)?;
        let frame = crate::navigation::encode(&folder, source.fingerprint, cancelled)?;
        let nav = crate::navigation::decode(&frame)?;
        let expected = nav.entries.iter().filter(|entry| {
            let path = entry.path.to_ascii_uppercase();
            path.starts_with("BDMV/STREAM/") || (path.starts_with("VIDEO_TS/") && path.ends_with(".VOB"))
        });
        if !expected.map(|e| (&e.path, e.length)).eq(files.iter().map(|f| (&f.path, f.length))) {
            return Err(PassEnd::PassDiscChanged);
        }
        let read = FakeRead { folder, files, generation: source.generation };
        read.check_media()?;
        Ok(read)
    }

    pub(crate) fn new(root: PathBuf) -> Self {
        Self { root, state: Arc::default(), changes: watch::Sender::default() }
    }

    fn notify(&self) {
        self.changes.send_modify(|rev| *rev = rev.wrapping_add(1));
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn refresh(&self, state: &mut State) -> DriveState {
        let stamp = match fs::symlink_metadata(&self.root) {
            Ok(m) if m.is_dir() => Some(Stamp {
                #[cfg(unix)]
                inode: std::os::unix::fs::MetadataExt::ino(&m),
                created: m.created().ok(),
                modified: m.modified().ok(),
            }),
            Ok(_) => return DriveState::Faulted,
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) if e.kind() == ErrorKind::PermissionDenied => return DriveState::PermissionDenied,
            Err(_) => return DriveState::Unavailable,
        };
        if state.stamp != stamp {
            state.stamp = stamp;
            state.generation += 1;
            state.ejected = false;
            self.notify();
        }
        if state.stamp.is_none() || state.ejected {
            DriveState::Empty
        } else if state.open > 0 {
            DriveState::Reading
        } else {
            DriveState::Ready
        }
    }
}

impl DriveBackend for Fake {
    fn list(&self) -> Vec<Drive> {
        self.state(ID).into_iter().collect()
    }

    fn readers(&self) -> Vec<Reader> {
        vec![Reader { kind: ReaderKind::FreeMkv, version: Some("synthetic-fixture".into()), ready: true, missing: ReaderMissing::None }]
    }

    fn state(&self, drive: &str) -> Option<Drive> {
        if drive != ID {
            return None;
        }
        let mut state = self.lock();
        Some(Drive {
            id: ID.into(),
            state: self.refresh(&mut state),
            generation: state.generation,
            formats: vec![DiscFormat::BluRay, DiscFormat::Uhd, DiscFormat::Dvd],
            label: None,
        })
    }

    fn watch(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    fn open(&self, drive: &str, generation: u64) -> Result<Box<dyn DiscFolder>, PassEnd> {
        Ok(Box::new(self.acquire(drive, generation)?))
    }

    fn eject(&self, drive: &str, generation: u64) -> Result<(), &'static str> {
        if drive != ID {
            return Err("OPTICAL_DRIVE_NOT_FOUND");
        }
        let mut state = self.lock();
        let current = self.refresh(&mut state);
        if state.open > 0 {
            return Err("OPTICAL_DRIVE_BUSY");
        }
        if state.generation != generation {
            return Err("OPTICAL_DISC_CHANGED");
        }
        if current == DriveState::Empty {
            return Err("OPTICAL_DISC_REMOVED");
        }
        if current != DriveState::Ready {
            return Err("OPTICAL_DISC_UNREADABLE");
        }
        state.ejected = true;
        self.notify();
        Ok(())
    }
}

struct Folder(Fake);

impl Drop for Folder {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.open = state.open.saturating_sub(1);
        drop(state);
        self.0.notify();
    }
}

fn selected_directory(path: &str) -> bool {
    let p = path.to_ascii_uppercase();
    matches!(p.as_str(), "BDMV" | "VIDEO_TS" | "BDMV/PLAYLIST" | "BDMV/CLIPINF" | "BDMV/META" | "BDMV/STREAM" | "BDMV/BDJO") || p.starts_with("BDMV/META/")
}

impl DiscFolder for Folder {
    fn list(&self, cancelled: &dyn Fn() -> bool) -> Result<Vec<DiscFile>, PassEnd> {
        let mut pending = vec![String::new()];
        let mut files = Vec::new();
        let mut directories = 0;
        while let Some(prefix) = pending.pop() {
            for file in fs::read_dir(self.0.root.join(&prefix)).map_err(|_| Invalid)? {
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
        Ok(Box::new(fs::File::open(self.0.root.join(path)).map_err(|_| Invalid)?))
    }
}

/// A fixture read holds the device until every copy finishes or is cancelled.
pub struct FakeRead {
    folder: Folder,
    files: Vec<DiscFile>,
    generation: u64,
}

impl FakeRead {
    pub fn check_media(&self) -> Result<(), PassEnd> {
        let drive = self.folder.0.state(ID).ok_or(PassEnd::PassDiscRemoved)?;
        if drive.state == DriveState::Empty {
            return Err(PassEnd::PassDiscRemoved);
        }
        if drive.generation != self.generation {
            return Err(PassEnd::PassDiscChanged);
        }
        if drive.state != DriveState::Reading {
            return Err(Invalid);
        }
        Ok(())
    }

    /// Copy a verified listing entry, never a caller-supplied path. A
    /// synthetic damaged prefix is zero-filled and its length returned.
    pub fn copy_file(
        &self,
        index: usize,
        mut output: impl std::io::Write,
        damaged: u64,
        mut progress: impl FnMut(u64) -> Result<(), PassEnd>,
    ) -> Result<u64, PassEnd> {
        self.check_media()?;
        let file = self.files.get(index).ok_or(PassEnd::PassRefused)?;
        let mut path = self.folder.0.root.clone();
        // A test can replace a fixture between files. Recheck every path
        // component below the fixture root before opening the next stream.
        let mut parts = file.path.split('/').peekable();
        while let Some(component) = parts.next() {
            path.push(component);
            let metadata = fs::symlink_metadata(&path).map_err(|_| Invalid)?;
            if !(if parts.peek().is_some() { metadata.is_dir() } else { metadata.is_file() }) {
                return Err(Invalid);
            }
        }
        let mut input = fs::File::open(path).map_err(|_| Invalid)?;
        let mut written = 0;
        let mut buffer = vec![0; 128 * 1024];
        while written < file.length {
            progress(written)?;
            let n = (file.length - written).min(buffer.len() as u64) as usize;
            input.read_exact(&mut buffer[..n]).map_err(|_| Invalid)?;
            buffer[..damaged.saturating_sub(written).min(n as u64) as usize].fill(0);
            output.write_all(&buffer[..n]).map_err(|_| PassEnd::PassReaderFailed)?;
            written += n as u64;
        }
        if input.read(&mut [0]).map_err(|_| Invalid)? != 0 {
            return Err(PassEnd::PassDiscChanged);
        }
        progress(written)?;
        self.check_media()?;
        Ok(damaged.min(written))
    }
}
