//! A pass that reads a disc and keeps what it read ([`super::kept`]): what it
//! had when it began, and what of it the core has accepted.
//!
//! What was kept goes up first and starts no reader. Its chunks are checked
//! against the hashes taken when it was read, so a file that changed on this
//! worker's disk is found before the core sees it, forgotten, and read from
//! the disc again. A title is read alone. A whole-disc reader reads every
//! file whatever is missing, so then the whole read is taken in anew, and
//! only the chunks the core does not hold are sent of it.
use super::*;
use scryer_transcode_link::chunks::{KeptUse, ReadId, Resume};

use super::kept::{Damage, KeptCopy, KeptFile, NotTaken, take_in};
use super::why::{Fault, Why};
use crate::client::{SendError, Sending, Tally, UploadError};
use scryer_transcode_command::ReaderKind;

/// Why a kept file did not reach the core.
pub(super) enum Unsent {
    Cancelled,
    Failed(UploadError),
}

impl Unsent {
    /// Whether the kept file itself is at fault.
    fn damaged(&self) -> bool {
        matches!(self, Self::Failed(UploadError { error: SendError::Damaged | SendError::Source(_), .. }))
    }
}

pub(super) struct Reading {
    /// Out only while a blocking task has it.
    copy: Option<KeptCopy>,
    dir: PathBuf,
    /// Files or titles the pass is to deliver.
    of: usize,
    used: KeptUse,
    tally: Tally,
    /// What the core has accepted in this pass.
    accepted: BTreeMap<u32, Damage>,
    /// A file accepted from the kept copy has hashes its reader did not check.
    unverified: bool,
    /// The pass ended with all it was to read.
    read: bool,
}

impl Reading {
    /// The files kept, in listing order.
    pub fn files(&self) -> Vec<(u32, KeptFile)> {
        self.copy.iter().flat_map(|c| c.files()).map(|(&i, f)| (i, f.clone())).collect()
    }

    pub fn bytes(&self) -> u64 {
        self.copy.as_ref().map_or(0, KeptCopy::bytes)
    }

    pub fn reader(&self) -> Option<ReaderKind> {
        self.copy.as_ref().and_then(KeptCopy::reader)
    }

    pub fn accepted(&self) -> &BTreeMap<u32, Damage> {
        &self.accepted
    }

    /// The core has all this pass is to deliver.
    pub fn complete(&self) -> bool {
        self.accepted.len() == self.of
    }

    pub fn unverified(&self) -> bool {
        self.unverified
    }

    /// The reader's last word on accepted file `index`.
    pub fn settle(&mut self, index: u32, damage: Damage) {
        if let Some(d) = self.accepted.get_mut(&index) {
            *d = damage;
        }
    }

    pub async fn forget(&mut self, indexes: Vec<u32>) -> Result<(), Why> {
        KeptCopy::off(&mut self.copy, move |c| c.forget(&indexes)).await.map_err(|e| Why::Folder(e.kind()))
    }

    /// Forget every file, for a reader that writes them all again.
    pub async fn clear(&mut self) -> Result<(), Why> {
        let all = self.files().into_iter().map(|(i, _)| i).collect();
        self.forget(all).await
    }

    pub async fn keep(&mut self, reader: ReaderKind, hashes_unverified: bool, files: BTreeMap<u32, KeptFile>) -> Result<(), Why> {
        KeptCopy::off(&mut self.copy, move |c| c.keep(reader, hashes_unverified, files)).await.map_err(|e| Why::Folder(e.kind()))
    }

    /// Take file `path` of `tree` in as file `index`. It is kept only once
    /// [`Self::keep`] names it.
    pub async fn take_in(&self, index: u32, tree: &Path, path: String, length: u64, stop: &CancellationToken) -> Result<KeptFile, NotRead> {
        let (dir, tree, stop) = (self.dir.clone(), tree.to_path_buf(), stop.clone());
        match tokio::task::spawn_blocking(move || take_in(&dir, index, &tree, &path, length, &stop)).await {
            Ok(Ok(file)) => Ok(file),
            Ok(Err(NotTaken::Length(found))) => Err(NotRead::File(Fault::Length(found))),
            Ok(Err(NotTaken::Unopened(kind))) => Err(NotRead::File(Fault::Unopened(kind))),
            Ok(Err(NotTaken::Stopped)) => Err(NotRead::Pass(PassEnd::PassCancelled, None)),
            Ok(Err(NotTaken::Scratch(kind))) => Err(NotRead::Pass(PassEnd::PassScratchLow, Some(Why::Folder(kind)))),
            Err(_) => Err(NotRead::Pass(PassEnd::PassWorkerError, None)),
        }
    }

    /// The pass ended `end`: what its report says of this. A read is
    /// delivered only by a pass that ended with all of it.
    pub fn ended(&mut self, end: PassEnd) -> KeptUse {
        self.read = matches!(end, PassEnd::PassDone | PassEnd::PassDiscUnreadable);
        KeptUse { chunks_sent: self.tally.sent, chunks_held: self.tally.held, ..self.used }
    }

    pub fn delivered(&self) -> bool {
        self.read && self.complete()
    }

    /// Blocks.
    pub fn close(self, delivered: bool) {
        if let Some(copy) = self.copy {
            copy.close(delivered);
        }
    }
}

/// Why a file the reader wrote was not taken in.
pub(super) enum NotRead {
    /// It is not as the reader said.
    File(Fault),
    /// The pass ends so.
    Pass(PassEnd, Option<Why>),
}

impl Worker {
    /// Take up what this worker keeps of the read, when the core asks for
    /// it to be kept.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn take_up(
        &self,
        h: &HeldJob,
        run: u32,
        source: &DriveSource,
        spec: &PassSpec,
        resume: Option<Resume>,
        reading: &mut Option<Reading>,
        report: &mut PassReport,
    ) -> Result<(), PassEnd> {
        let Some(resume) = resume else { return Ok(()) };
        let id = source.fingerprint.as_ref().filter(|_| resume.valid_for(spec)).and_then(|f| ReadId::of(f, spec)).ok_or(PassEnd::PassRefused)?;
        let mut copy = match self.kept.open(id, resume.keep_secs, self.cfg.timeouts.pass_stall, &h.cancel).await {
            Ok(copy) => copy,
            Err(_) if h.cancel.is_cancelled() => return Err(PassEnd::PassCancelled),
            Err(e) => {
                self.ended_without_reader(h, run, LOG, PassEnd::PassScratchLow, Why::Folder(e.kind()), report);
                return Err(PassEnd::PassScratchLow);
            }
        };
        // A file fits its request by its length, and its reader is one the
        // pass may use.
        let (of, usable) = match (&spec.disc_read, &spec.title_read) {
            (Some(read), _) => (read.files.len(), copy.reader().is_some_and(|r| read.readers.contains(&r))),
            (None, Some(read)) => (read.titles.len(), true),
            (None, None) => return Err(PassEnd::PassRefused),
        };
        let fits = |index: u32, size: u64| match (&spec.disc_read, &spec.title_read) {
            (Some(read), _) => read.files.get(index as usize).is_some_and(|f| f.length == size),
            (None, Some(read)) => read.titles.get(index as usize).is_some_and(|t| size <= t.max_bytes),
            (None, None) => false,
        };
        let unfit: Vec<u32> = copy.files().iter().filter(|(i, f)| !usable || !fits(**i, f.size)).map(|(i, _)| *i).collect();
        let (dir, lost) = (copy.dir().to_path_buf(), copy.lost());
        if !unfit.is_empty() {
            let cleaned = tokio::task::spawn_blocking(move || copy.forget(&unfit).map(|()| copy)).await.map_err(|_| PassEnd::PassWorkerError)?;
            copy = cleaned.map_err(|e| {
                self.ended_without_reader(h, run, LOG, PassEnd::PassScratchLow, Why::Folder(e.kind()), report);
                PassEnd::PassScratchLow
            })?;
        }
        let used = KeptUse { files: copy.files().len() as u32 + lost, damaged: lost, ..KeptUse::default() };
        *reading = Some(Reading { copy: Some(copy), dir, of, used, tally: Tally::default(), accepted: BTreeMap::new(), unverified: false, read: false });
        Ok(())
    }

    /// Send one kept file, as `target`.
    pub(super) async fn send_kept(&self, h: &HeldJob, target: Target, index: u32, file: &KeptFile, reading: &mut Reading) -> Result<(), Unsent> {
        if h.cancel.is_cancelled() {
            return Err(Unsent::Cancelled);
        }
        let failed = |error| Unsent::Failed(UploadError { sending: Sending::Block(0), error });
        let dir = reading.dir.clone();
        let data = tokio::task::spawn_blocking(move || KeptCopy::data(&dir, index)).await.map_err(|_| failed(SendError::Internal))?;
        let data = Arc::new(data.map_err(|e| failed(SendError::Source(e.kind())))?);
        let limit = self.cfg.timeouts.pass_stall;
        let sent = tokio::select! {
            _ = h.cancel.cancelled() => return Err(Unsent::Cancelled),
            r = self.links.upload_chunks(&h.job, target, data, file.map.clone(), file.crc, &mut reading.tally, &h.cancel, limit) => r,
        };
        match sent {
            Ok(()) => {
                reading.accepted.insert(index, file.damage);
                Ok(())
            }
            Err(_) if h.cancel.is_cancelled() => Err(Unsent::Cancelled),
            Err(e) => Err(Unsent::Failed(e)),
        }
    }

    /// Send everything kept from earlier passes. Files found damaged are
    /// forgotten and left to the reader; any other failure ends the pass, as
    /// this. The report gets the reader that made what was accepted.
    pub(super) async fn send_kept_first(
        &self,
        h: &HeldJob,
        target: impl Fn(u32) -> Target,
        reading: &mut Reading,
        report: &mut PassReport,
    ) -> Result<(), (PassEnd, Option<(u32, UploadError)>)> {
        let mut damaged = Vec::new();
        for (index, file) in reading.files() {
            match self.send_kept(h, target(index), index, &file, reading).await {
                Ok(()) => {
                    report.reader = reading.reader();
                    reading.unverified = reading.copy.as_ref().is_some_and(|c| c.hashes_unverified);
                    report.hashes_unverified |= reading.unverified;
                }
                Err(e) if e.damaged() => damaged.push(index),
                Err(Unsent::Cancelled) => return Err((PassEnd::PassCancelled, None)),
                Err(Unsent::Failed(e)) => return Err((PassEnd::PassUploadFailed, Some((index, e)))),
            }
        }
        reading.used.damaged += damaged.len() as u32;
        reading.forget(damaged).await.map_err(|_| (PassEnd::PassScratchLow, None))
    }

    /// Room for `need` bytes on the scratch volume, made if need be from
    /// reads kept for later. `Err`: how the pass ends, and why.
    pub(super) async fn room(&self, need: u64) -> Result<(), (PassEnd, Option<Why>)> {
        let (scratch, kept) = (self.cfg.scratch.clone(), self.kept.clone());
        let looked = tokio::task::spawn_blocking(move || {
            let free = sysinfo::disk_space(&scratch).map(|(_, free)| free);
            (free.is_some_and(|free| free >= need || kept.make_room(free, need)), free)
        });
        match looked.await {
            Ok((true, _)) => Ok(()),
            Ok((false, free)) => Err((PassEnd::PassScratchLow, Some(Why::Room { need, free }))),
            Err(_) => Err((PassEnd::PassWorkerError, None)),
        }
    }
}

const LOG: &str = "worker::optical::kept";
