//! Explicit test backend. The directory itself is the medium. Rename a
//! complete fixture into place to insert it and move it away to remove it.
//! Poll only the root's identity. The disc's contents are looked at once per
//! insertion, for its kind.
use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use scryer_transcode_command::{DiscFile, ReaderKind};
use scryer_transcode_link::checkin::{DiscFormat, DiscKind, Drive, DriveState, Reader, ReaderMissing};
use scryer_transcode_link::messages::EjectRefusal;
use scryer_transcode_link::messages::PassEnd::{self, PassDiscUnreadable as Invalid};
use scryer_transcode_link::navigation_fault::{NavigationFault, NavigationFaultKind as Fault};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use crate::reader::dvdcss::GaveWay;
use crate::reader::image::{IMAGE, Stopped, unpack};
use crate::reader::{Cause, Copied, Copy, DriveTarget, FileResult, Finished, ListedFile, ReaderAdapter, ReaderEvent, Suspect};
use crate::volume::Tree;
use crate::{DiscFolder, DriveBackend, Unread};

const ID: &str = "fake";

#[derive(Clone)]
pub(crate) struct Fake {
    root: PathBuf,
    gate: Option<FakeGate>,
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
    /// The kind of the disc that is in, looked at when it came.
    kind: Option<DiscKind>,
}

#[derive(PartialEq, Eq)]
struct Stamp {
    #[cfg(unix)]
    inode: u64,
    created: Option<SystemTime>,
    modified: Option<SystemTime>,
}

impl Fake {
    fn acquire(&self, drive: &str, generation: u64) -> Result<Folder, Unread> {
        let mut state = self.lock();
        let current = self.refresh(&mut state);
        if drive != ID {
            return Err(crate::gone());
        }
        if current == DriveState::Empty {
            return Err(Unread::new(PassEnd::PassDiscRemoved, Fault::NoDisc));
        }
        if state.generation != generation {
            return Err(Unread::new(PassEnd::PassDiscChanged, Fault::OtherDisc));
        }
        if !matches!(current, DriveState::Ready | DriveState::Reading) {
            let fault = NavigationFault { state: Some(current), ..NavigationFault::new(Fault::DriveNotReady) };
            return Err(Unread { end: Invalid, fault: Some(fault) });
        }
        state.open += 1;
        self.notify();
        Ok(Folder(self.clone()))
    }

    pub(crate) fn new(root: PathBuf, gate: Option<FakeGate>) -> Self {
        Self { root, gate, state: Arc::default(), changes: watch::Sender::default() }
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
            state.kind = state.stamp.as_ref().and_then(|_| crate::disc_kind::look(&self.root).kind);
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
    /// The folder a medium is put into is the drive: without it there is
    /// none, and with it an empty one.
    fn present(&self) -> bool {
        self.root.parent().is_none_or(|folder| folder.as_os_str().is_empty() || folder.is_dir())
    }

    fn list(&self) -> Vec<Drive> {
        self.state(ID).into_iter().collect()
    }

    fn state(&self, drive: &str) -> Option<Drive> {
        if drive != ID {
            return None;
        }
        let mut state = self.lock();
        let now = self.refresh(&mut state);
        Some(Drive {
            id: ID.into(),
            disc_kind: state.kind.clone().filter(|_| matches!(now, DriveState::Ready | DriveState::Reading)),
            state: now,
            generation: state.generation,
            formats: vec![DiscFormat::BluRay, DiscFormat::Uhd, DiscFormat::Dvd],
            label: None,
        })
    }

    fn watch(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    fn open(&self, drive: &str, generation: u64) -> Result<Box<dyn DiscFolder>, Unread> {
        Ok(Box::new(self.acquire(drive, generation)?))
    }

    fn target(&self, drive: &str, generation: u64) -> Result<DriveTarget, Unread> {
        drop(self.acquire(drive, generation)?);
        Ok(DriveTarget { drive: ID.into(), generation, device: self.root.clone(), generic: None, listed_bytes: 0, listed: Vec::new(), image: None })
    }

    fn eject(&self, drive: &str, generation: u64) -> Result<(), EjectRefusal> {
        if drive != ID {
            return Err(EjectRefusal::DriveNotFound);
        }
        let mut state = self.lock();
        let current = self.refresh(&mut state);
        if state.open > 0 {
            return Err(EjectRefusal::DriveBusy);
        }
        // As a pass's end: an empty drive is a removed disc first.
        if current == DriveState::Empty {
            return Err(EjectRefusal::DiscRemoved);
        }
        if state.generation != generation {
            return Err(EjectRefusal::DiscChanged);
        }
        if current != DriveState::Ready {
            return Err(EjectRefusal::DiscUnreadable);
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

impl DiscFolder for Folder {
    fn list(&self, cancelled: &dyn Fn() -> bool) -> Result<Vec<DiscFile>, Unread> {
        Tree { root: self.0.root.clone() }.list(cancelled)
    }

    fn read(&self, path: &str) -> Result<Box<dyn Read>, Unread> {
        if let Some(gate) = self.0.gate.as_ref().filter(|g| g.path == path) {
            gate.reached.notify_one();
            tokio::runtime::Handle::current().block_on(gate.open.notified());
        }
        Tree { root: self.0.root.clone() }.read(path)
    }
}

/// What the fake reader does wrong. Paths are disc paths.
#[derive(Debug, Clone, Default)]
pub struct FakeFaults {
    /// End at once with this, writing nothing (a reader that cannot open
    /// the disc or lacks its keys).
    pub refuse: Option<PassEnd>,
    /// Leave the disc to the next reader for this, as libdvdcss does: at
    /// once, or with `image` once half the image is written.
    pub gives_way: Option<GaveWay>,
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
    /// Stop within the copy of a file, once this many of its bytes are written
    /// and told of, until its gate opens.
    pub paused: Option<(u64, FakeGate)>,
    /// Leave this file out, finishing as if it had copied everything.
    pub skip: Option<String>,
    /// Report this file done, then call it incomplete in the final result.
    pub retract: Option<String>,
    /// Leave this file one byte short of its length, calling it complete.
    pub short: Option<String>,
    /// Copy these files first, in this order, then the rest in path order.
    pub order: Vec<String>,
    /// Write each file in place under its own name, as MakeMKV does, not
    /// into a `.partial` renamed when whole.
    pub in_place: bool,
    /// Written in place, each of these files has its full length in zeroes
    /// before its gate is reached and its own bytes only after that opens.
    pub filled_late: Vec<FakeGate>,
    /// Written in place with its first byte wrong, which is put right only
    /// as the copy ends.
    pub rewritten: Option<String>,
    /// Write this file with its first byte wrong and say nothing of it.
    pub altered: Option<String>,
    /// Leave zeroes in this range of this file and say nothing of it.
    pub spoiled: Option<(String, Range<u64>)>,
    /// Write every file name in lower case, as MakeMKV does, its folders
    /// as they are, and name the files so in its events and results.
    pub lower_case: bool,
    /// Write one image of the disc and then take the files out of it, as
    /// MakeMKV does with a DVD. `paused` is then of the image, by what is
    /// written of it, and so is `gives_way`; no other fault is.
    pub image: bool,
}

/// The fake reader rings `reached` before copying `path`, then waits for
/// `open`. The fake drive does so before it opens `path` for navigation.
#[derive(Debug, Clone)]
pub struct FakeGate {
    pub path: String,
    pub reached: Arc<Notify>,
    pub open: Arc<Notify>,
}

/// The test reader: copies the synthetic disc's tree from the fake drive's
/// folder. It is the only reader adapter there is. One of
/// [`ReaderKind::DvdCss`] reads DVDs only and goes on with the image it is
/// given the start of, as the real one does.
#[derive(Debug, Clone)]
pub struct FakeReader {
    pub kind: ReaderKind,
    pub ready: bool,
    pub missing: ReaderMissing,
    pub faults: FakeFaults,
    /// What the first copies do wrong instead, one entry a copy.
    pub script: Vec<FakeFaults>,
    /// How many copies were started.
    pub runs: Arc<AtomicU64>,
    /// Of each copy that writes an image, how much of it was there already.
    pub went_on_from: Arc<Mutex<Vec<u64>>>,
}

impl FakeReader {
    pub fn new(kind: ReaderKind) -> Self {
        Self {
            kind,
            ready: true,
            missing: ReaderMissing::None,
            faults: FakeFaults::default(),
            script: Vec::new(),
            runs: Arc::default(),
            went_on_from: Arc::default(),
        }
    }
}

impl ReaderAdapter for FakeReader {
    fn kind(&self) -> ReaderKind {
        self.kind
    }

    fn check(&self) -> Reader {
        Reader {
            kind: self.kind,
            version: Some("synthetic-fixture".into()),
            ready: self.ready,
            missing: self.missing,
            registration: None,
            title_read: false,
            key_unused: false,
        }
    }

    fn reads(&self, format: DiscFormat) -> bool {
        match format {
            DiscFormat::BluRay | DiscFormat::Uhd => self.kind != ReaderKind::DvdCss,
            DiscFormat::Dvd => true,
            DiscFormat::Unknown => false,
        }
    }

    fn per_file(&self) -> bool {
        !self.faults.no_file_events
    }

    fn finished(&self) -> Finished {
        if self.faults.in_place { Finished::NextStarted } else { Finished::Renamed }
    }

    fn image(&self, _format: DiscFormat) -> Option<&'static str> {
        self.faults.image.then_some(IMAGE)
    }

    fn resumes(&self) -> bool {
        self.kind == ReaderKind::DvdCss
    }

    fn copy(&self, drive: &DriveTarget, into: &Path, events: crate::reader::EventSender, cancel: CancellationToken) -> Copy {
        let run = self.runs.fetch_add(1, Ordering::SeqCst);
        let faults = usize::try_from(run).ok().and_then(|run| self.script.get(run)).unwrap_or(&self.faults).clone();
        let (root, into) = (drive.device.clone(), into.to_owned());
        let image = ImageCopy { at: drive.image.clone().unwrap_or_else(|| into.join(IMAGE)), went_on_from: self.went_on_from.clone() };
        Box::pin(async move { copy_tree(root, into, image, faults, events, cancel).await.unwrap_or_else(Copied::ended) })
    }
}

/// Where a copy writes its image, and [`FakeReader::went_on_from`].
struct ImageCopy {
    at: PathBuf,
    went_on_from: Arc<Mutex<Vec<u64>>>,
}

async fn copy_tree(
    root: PathBuf,
    into: PathBuf,
    image: ImageCopy,
    faults: FakeFaults,
    events: crate::reader::EventSender,
    cancel: CancellationToken,
) -> Result<Copied, PassEnd> {
    if let Some(end) = faults.refuse {
        return Ok(Copied::ended(end));
    }
    if let Some(why) = faults.gives_way.filter(|_| !faults.image) {
        return Ok(Copied::because(why.end(), Cause::GaveWay(why)));
    }
    let tree = root.clone();
    let mut files = tokio::task::spawn_blocking(move || walk(&tree)).await.map_err(|_| PassEnd::PassWorkerError)??;
    files.sort_by_key(|(path, _)| faults.order.iter().position(|first| first == path).unwrap_or(faults.order.len()));
    let total = files.iter().map(|(_, length)| length).sum::<u64>();
    if faults.image {
        let on = tokio::runtime::Handle::current();
        let copied = tokio::task::spawn_blocking(move || copy_image(&root, &into, &image, files, &faults, &events, &cancel, &on));
        return copied.await.map_err(|_| PassEnd::PassWorkerError)?;
    }
    let mut done = 0;
    let mut results = Vec::new();
    let mut rewrite = None;
    for (path, length) in files {
        if let Some(gate) = faults.gate.as_ref().filter(|g| g.path == path) {
            // The last progress of a file goes out before the file has its
            // final name. A real reader reports again with its next file.
            if done > 0 {
                events.send(ReaderEvent::Progress { bytes_done: done, bytes_total: total });
            }
            gate.reached.notify_one();
            tokio::select! {
                _ = cancel.cancelled() => return Ok(Copied { end: PassEnd::PassCancelled, files: results, hashes_unverified: false, said: String::new(), cause: None }),
                _ = gate.open.notified() => {}
            }
        }
        if faults.end_before.as_ref().is_some_and(|(p, _)| *p == path) {
            return Ok(Copied { end: faults.end_before.unwrap().1, files: results, hashes_unverified: false, said: String::new(), cause: None });
        }
        if faults.skip.as_deref() == Some(path.as_str()) {
            continue;
        }
        let written = match path.rsplit_once('/') {
            Some((folder, name)) if faults.lower_case => format!("{folder}/{}", name.to_ascii_lowercase()),
            _ => path.clone(),
        };
        let damaged = faults.damaged.get(&path).copied().unwrap_or(0).min(length);
        let (source, target, stop, sink) = (root.join(&path), into.join(&written), cancel.clone(), events.clone());
        let base = done;
        let short = faults.short.as_deref() == Some(path.as_str());
        if let Some(gate) = faults.filled_late.iter().find(|g| g.path == path) {
            let (target, sink) = (target.clone(), events.clone());
            let zeroes = tokio::task::spawn_blocking(move || {
                fs::create_dir_all(target.parent()?).ok()?;
                fs::File::create_new(&target).ok()?.set_len(length).ok()?;
                sink.send(ReaderEvent::Progress { bytes_done: base + length, bytes_total: total });
                Some(())
            });
            zeroes.await.ok().flatten().ok_or(PassEnd::PassReaderFailed)?;
            gate.reached.notify_one();
            tokio::select! {
                _ = cancel.cancelled() => return Err(PassEnd::PassCancelled),
                _ = gate.open.notified() => {}
            }
        }
        let altered = faults.altered.as_deref() == Some(path.as_str());
        let spoiled = faults.spoiled.clone().filter(|(p, _)| *p == path).map(|(_, range)| range);
        if damaged > 0 {
            events.send(ReaderEvent::Suspect(Suspect::File(written.clone())));
        }
        let (in_place, wrong) = (faults.in_place, faults.rewritten.as_deref() == Some(path.as_str()));
        if wrong {
            rewrite = Some((source.clone(), target.clone()));
        }
        let paused = faults.paused.clone().filter(|(_, gate)| gate.path == path);
        let on = tokio::runtime::Handle::current();
        let copied = tokio::task::spawn_blocking(move || {
            let write = if in_place { copy_in_place } else { copy_file };
            let paused = Cell::new(paused);
            write(&source, &target, length, damaged, &stop, &|n| {
                sink.send(ReaderEvent::Progress { bytes_done: base + n, bytes_total: total });
                pause(&paused, n, &stop, &on);
            })?;
            if wrong || altered {
                first_byte(&source, &target, |b| !b).map_err(|_| PassEnd::PassReaderFailed)?;
            }
            if let Some(range) = spoiled {
                zeroes(&target, range).map_err(|_| PassEnd::PassReaderFailed)?;
            }
            if short {
                let file = std::fs::OpenOptions::new().write(true).open(&target).map_err(|_| PassEnd::PassReaderFailed)?;
                file.set_len(length.saturating_sub(1)).map_err(|_| PassEnd::PassReaderFailed)?;
            }
            Ok(())
        })
        .await
        .map_err(|_| PassEnd::PassWorkerError)?;
        if let Err(end) = copied {
            return Ok(Copied { end, files: results, hashes_unverified: false, said: String::new(), cause: None });
        }
        done += length;
        let bytes_unreadable = (!faults.unknown_damage).then_some(damaged);
        if !faults.no_file_events {
            events.send(ReaderEvent::FileDone { path: written.clone(), bytes_unreadable });
        }
        let complete = faults.retract.as_deref() != Some(path.as_str());
        results.push(FileResult { path: written, complete, bytes_unreadable });
    }
    if let Some((source, target)) = rewrite {
        first_byte(&source, &target, |b| b).map_err(|_| PassEnd::PassReaderFailed)?;
    }
    Ok(Copied { end: PassEnd::PassDone, files: results, hashes_unverified: false, said: String::new(), cause: None })
}

/// Wait at the gate `paused` has once `n` bytes are written.
fn pause(paused: &Cell<Option<(u64, FakeGate)>>, n: u64, stop: &CancellationToken, on: &tokio::runtime::Handle) {
    match paused.take() {
        Some((at, gate)) if n >= at => {
            gate.reached.notify_one();
            on.block_on(async {
                tokio::select! {
                    () = stop.cancelled() => {}
                    () = gate.open.notified() => {}
                }
            });
        }
        later => paused.set(later),
    }
}

/// Write the disc's `files` as one image, from where the one that is there
/// ends on, and take them out of it.
#[allow(clippy::too_many_arguments)]
fn copy_image(
    root: &Path,
    into: &Path,
    image: &ImageCopy,
    files: Vec<(String, u64)>,
    faults: &FakeFaults,
    events: &crate::reader::EventSender,
    stop: &CancellationToken,
    on: &tokio::runtime::Handle,
) -> Result<Copied, PassEnd> {
    let failed = |_| PassEnd::PassReaderFailed;
    let bytes_total = files.iter().map(|(_, length)| length).sum::<u64>();
    let bytes: Vec<_> = files.iter().map(|(path, _)| fs::read(root.join(path)).map(|b| (path.as_str(), b))).collect::<Result<_, _>>().map_err(failed)?;
    let disc = crate::iso_fixture::iso(&bytes);
    drop(bytes);
    let paused = Cell::new(faults.paused.clone());
    fs::create_dir_all(into).map_err(failed)?;
    let mut output = fs::OpenOptions::new().append(true).create(true).open(&image.at).map_err(failed)?;
    let mut written = output.metadata().map_err(failed)?.len();
    image.went_on_from.lock().unwrap_or_else(|e| e.into_inner()).push(written);
    let rest = usize::try_from(written).ok().and_then(|there| disc.get(there..)).ok_or(PassEnd::PassReaderFailed)?;
    for part in rest.chunks(128 * 1024) {
        if stop.is_cancelled() {
            return Err(PassEnd::PassCancelled);
        }
        output.write_all(part).map_err(failed)?;
        written += part.len() as u64;
        events.send(ReaderEvent::Progress { bytes_done: written.min(bytes_total), bytes_total });
        pause(&paused, written, stop, on);
        if let Some(why) = faults.gives_way.filter(|_| written >= disc.len() as u64 / 2) {
            return Ok(Copied::because(why.end(), Cause::GaveWay(why)));
        }
    }
    drop(output);
    let listed: Vec<_> = files.into_iter().map(|(path, length)| ListedFile { path, length }).collect();
    let files = unpack(&image.at, into, &listed, |_, _| {}, || stop.is_cancelled()).map_err(|stopped| match stopped {
        Stopped::Cancelled => PassEnd::PassCancelled,
        Stopped::Fault(_) => PassEnd::PassReaderFailed,
    })?;
    Ok(Copied { end: PassEnd::PassDone, files, hashes_unverified: false, said: String::new(), cause: None })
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

/// Give `target` the first byte `source` has, changed by `change`.
fn first_byte(source: &Path, target: &Path, change: impl Fn(u8) -> u8) -> std::io::Result<()> {
    let mut byte = [0];
    fs::File::open(source)?.read_exact(&mut byte)?;
    fs::OpenOptions::new().write(true).open(target)?.write_all(&[change(byte[0])])
}

/// Fill `range` of `target` with zeroes.
fn zeroes(target: &Path, range: Range<u64>) -> std::io::Result<()> {
    let mut file = fs::OpenOptions::new().write(true).open(target)?;
    file.seek(SeekFrom::Start(range.start))?;
    std::io::copy(&mut std::io::repeat(0).take(range.end.saturating_sub(range.start)), &mut file).map(|_| ())
}

/// Copy as FreeMKV does: into `<name>.partial`, renamed when complete.
fn copy_file(source: &Path, target: &Path, length: u64, damaged: u64, stop: &CancellationToken, progress: &dyn Fn(u64)) -> Result<(), PassEnd> {
    let failed = |_| PassEnd::PassReaderFailed;
    fs::create_dir_all(target.parent().ok_or(PassEnd::PassReaderFailed)?).map_err(failed)?;
    let mut partial = target.as_os_str().to_owned();
    partial.push(".partial");
    let partial = PathBuf::from(partial);
    write_file(source, fs::File::create_new(&partial).map_err(failed)?, length, damaged, stop, progress)?;
    fs::rename(partial, target).map_err(failed)
}

/// Copy as MakeMKV does: into the file itself.
fn copy_in_place(source: &Path, target: &Path, length: u64, damaged: u64, stop: &CancellationToken, progress: &dyn Fn(u64)) -> Result<(), PassEnd> {
    let failed = |_| PassEnd::PassReaderFailed;
    fs::create_dir_all(target.parent().ok_or(PassEnd::PassReaderFailed)?).map_err(failed)?;
    let output = fs::OpenOptions::new().write(true).create(true).truncate(false).open(target).map_err(failed)?;
    write_file(source, output, length, damaged, stop, progress)
}

fn write_file(source: &Path, mut output: fs::File, length: u64, damaged: u64, stop: &CancellationToken, progress: &dyn Fn(u64)) -> Result<(), PassEnd> {
    let failed = |_| PassEnd::PassReaderFailed;
    let mut input = fs::File::open(source).map_err(failed)?;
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
    Ok(())
}
