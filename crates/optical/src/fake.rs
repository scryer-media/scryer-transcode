//! Explicit test backend. The directory itself is the medium. Rename a
//! complete fixture into place to insert it and move it away to remove it.
//! Poll only the root's identity, never the disc's contents.
use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use scryer_transcode_command::{DiscFile, MAX_DISC_FILES, ReaderKind};
use scryer_transcode_link::checkin::{DiscFormat, Drive, DriveState, Reader, ReaderMissing};
use scryer_transcode_link::messages::PassEnd::{self, PassDiscUnreadable as Invalid};
use tokio::sync::{Notify, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::reader::{Copied, Copy, DriveTarget, FileResult, ReaderAdapter, ReaderEvent};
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

    fn target(&self, drive: &str, generation: u64) -> Result<DriveTarget, PassEnd> {
        drop(self.acquire(drive, generation)?);
        Ok(DriveTarget { drive: ID.into(), generation, device: self.root.clone(), generic: None, listed_bytes: 0 })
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
        // As a pass's end: an empty drive is a removed disc first.
        if current == DriveState::Empty {
            return Err("OPTICAL_DISC_REMOVED");
        }
        if state.generation != generation {
            return Err("OPTICAL_DISC_CHANGED");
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

/// What the fake reader does wrong. Paths are disc paths.
#[derive(Debug, Clone, Default)]
pub struct FakeFaults {
    /// End at once with this, writing nothing (a reader that cannot open
    /// the disc or lacks its keys).
    pub refuse: Option<PassEnd>,
    /// End with this just before copying this file.
    pub end_before: Option<(String, PassEnd)>,
    /// Zero-fill this many leading bytes of a file and report them.
    pub damaged: BTreeMap<String, u64>,
    /// Report no file's unreadable bytes, as a reader that cannot tell.
    pub unknown_damage: bool,
    /// Report no file events; the files are taken when the copy ends.
    pub no_file_events: bool,
    /// Stop before copying a file until told (a slow reader).
    pub gate: Option<FakeGate>,
    /// Leave this file out, finishing as if it had copied everything.
    pub skip: Option<String>,
    /// Report this file done, then call it incomplete in the final result.
    pub retract: Option<String>,
}

/// The fake reader rings `reached` before copying `path`, then waits for
/// `open`.
#[derive(Debug, Clone)]
pub struct FakeGate {
    pub path: String,
    pub reached: Arc<Notify>,
    pub open: Arc<Notify>,
}

/// The test reader: copies the synthetic disc's tree from the fake drive's
/// folder. It is the only reader adapter there is.
#[derive(Debug, Clone)]
pub struct FakeReader {
    pub kind: ReaderKind,
    pub ready: bool,
    pub missing: ReaderMissing,
    /// Whether it is used for DVDs (MakeMKV is not).
    pub dvd: bool,
    pub faults: FakeFaults,
}

impl FakeReader {
    pub fn new(kind: ReaderKind) -> Self {
        Self { kind, ready: true, missing: ReaderMissing::None, dvd: true, faults: FakeFaults::default() }
    }
}

impl ReaderAdapter for FakeReader {
    fn kind(&self) -> ReaderKind {
        self.kind
    }

    fn check(&self) -> Reader {
        Reader { kind: self.kind, version: Some("synthetic-fixture".into()), ready: self.ready, missing: self.missing }
    }

    fn reads(&self, format: DiscFormat) -> bool {
        format != DiscFormat::Dvd || self.dvd
    }

    fn per_file(&self) -> bool {
        !self.faults.no_file_events
    }

    fn copy(&self, drive: &DriveTarget, into: &Path, events: mpsc::UnboundedSender<ReaderEvent>, cancel: CancellationToken) -> Copy {
        let (root, into, faults) = (drive.device.clone(), into.to_owned(), self.faults.clone());
        Box::pin(async move { copy_tree(root, into, faults, events, cancel).await.unwrap_or_else(Copied::ended) })
    }
}

async fn copy_tree(
    root: PathBuf,
    into: PathBuf,
    faults: FakeFaults,
    events: mpsc::UnboundedSender<ReaderEvent>,
    cancel: CancellationToken,
) -> Result<Copied, PassEnd> {
    if let Some(end) = faults.refuse {
        return Ok(Copied::ended(end));
    }
    let tree = root.clone();
    let files = tokio::task::spawn_blocking(move || walk(&tree)).await.map_err(|_| PassEnd::PassWorkerError)??;
    let total = files.iter().map(|(_, length)| length).sum::<u64>();
    let mut done = 0;
    let mut results = Vec::new();
    for (path, length) in files {
        if faults.end_before.as_ref().is_some_and(|(p, _)| *p == path) {
            return Ok(Copied { end: faults.end_before.unwrap().1, files: results });
        }
        if let Some(gate) = faults.gate.as_ref().filter(|g| g.path == path) {
            gate.reached.notify_one();
            tokio::select! {
                _ = cancel.cancelled() => return Ok(Copied { end: PassEnd::PassCancelled, files: results }),
                _ = gate.open.notified() => {}
            }
        }
        if faults.skip.as_deref() == Some(path.as_str()) {
            continue;
        }
        let damaged = faults.damaged.get(&path).copied().unwrap_or(0).min(length);
        let (source, target, stop, sink) = (root.join(&path), into.join(&path), cancel.clone(), events.clone());
        let base = done;
        let copied = tokio::task::spawn_blocking(move || {
            copy_file(&source, &target, length, damaged, &stop, |n| {
                let _ = sink.send(ReaderEvent::Progress { bytes_done: base + n, bytes_total: total });
            })
        })
        .await
        .map_err(|_| PassEnd::PassWorkerError)?;
        if let Err(end) = copied {
            return Ok(Copied { end, files: results });
        }
        done += length;
        let bytes_unreadable = (!faults.unknown_damage).then_some(damaged);
        if !faults.no_file_events {
            let _ = events.send(ReaderEvent::FileDone { path: path.clone(), bytes_unreadable });
        }
        let complete = faults.retract.as_deref() != Some(path.as_str());
        results.push(FileResult { path, complete, bytes_unreadable });
    }
    Ok(Copied { end: PassEnd::PassDone, files: results })
}

/// Every file of the disc's tree, in path order, as a reader that walks
/// the whole disc.
fn walk(root: &Path) -> Result<Vec<(String, u64)>, PassEnd> {
    let mut pending = vec![String::new()];
    let mut files = Vec::new();
    while let Some(prefix) = pending.pop() {
        for entry in fs::read_dir(root.join(&prefix)).map_err(|_| PassEnd::PassReaderCannotOpen)? {
            let entry = entry.map_err(|_| PassEnd::PassReaderFailed)?;
            let name = entry.file_name().into_string().map_err(|_| PassEnd::PassReaderFailed)?;
            let path = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
            let kind = entry.file_type().map_err(|_| PassEnd::PassReaderFailed)?;
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file() {
                files.push((path, entry.metadata().map_err(|_| PassEnd::PassReaderFailed)?.len()));
            }
        }
    }
    files.sort();
    Ok(files)
}

/// Copy as a reader does: into `<name>.partial`, renamed when complete.
fn copy_file(source: &Path, target: &Path, length: u64, damaged: u64, stop: &CancellationToken, progress: impl Fn(u64)) -> Result<(), PassEnd> {
    let failed = |_| PassEnd::PassReaderFailed;
    fs::create_dir_all(target.parent().ok_or(PassEnd::PassReaderFailed)?).map_err(failed)?;
    let mut partial = target.as_os_str().to_owned();
    partial.push(".partial");
    let partial = PathBuf::from(partial);
    let mut input = fs::File::open(source).map_err(failed)?;
    let mut output = fs::File::create_new(&partial).map_err(failed)?;
    let mut written = 0;
    let mut buffer = vec![0; 128 * 1024];
    while written < length {
        if stop.is_cancelled() {
            return Err(PassEnd::PassCancelled);
        }
        let n = (length - written).min(buffer.len() as u64) as usize;
        input.read_exact(&mut buffer[..n]).map_err(failed)?;
        buffer[..damaged.saturating_sub(written).min(n as u64) as usize].fill(0);
        output.write_all(&buffer[..n]).map_err(failed)?;
        written += n as u64;
        progress(written);
    }
    drop(output);
    fs::rename(partial, target).map_err(failed)
}
