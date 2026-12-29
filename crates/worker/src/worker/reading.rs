//! A pass that reads a disc and keeps what it read ([`super::kept`]): what it
//! had when it began, and what of it the core has accepted.
//!
//! What was kept goes up first and starts no reader. Each chunk sent is
//! checked against its hash, taken when the file was read, before it leaves: a
//! file found changed that way is forgotten and read from the disc again. A
//! chunk the core already holds is not sent, and so not looked at here; what
//! the core holds of it was checked there.
//!
//! A title is read alone, and leaves this worker's disk as soon as the core
//! has accepted it, so a pass needs room for one title at a time. A part of a
//! clip ([`super::ranges`]) leaves it as soon, but the next is read meanwhile. A
//! whole-disc
//! reader reads every file whatever is missing, so its files stay until all of
//! them are accepted. When some are missing it reads the whole disc again, and
//! the files kept are compared with what it then reads ([`super::read`]).
//!
//! The title video of a DVD is not sent before its sectors were looked at
//! ([`super::read`]), and not while a failed check of it waits for the one more
//! read that may mend it: the core takes one version of a file from a pass. So
//! none of it is accepted there while the disc is read, and the look is told as
//! it goes ([`super::reader_progress`]).
//!
//! The large files of a disc, and a title when the core takes one whose size
//! comes later, go up in parts while the reader still writes them
//! ([`super::ahead`]). What is said here of sending a file is of sending it
//! whole, which finds those parts with the core.
//!
//! A read that stays with this worker ([`Resume::hold`]) goes the same way but
//! that nothing is sent: a file counts as accepted once it is kept, every
//! chunk of one kept earlier is checked here first, the report says which files
//! are held, and the read is never delivered. Jobs made of it are in
//! [`super::kept_source`].
use super::*;
use std::collections::BTreeSet;

use scryer_transcode_link::checkin::DiscFormat;
use scryer_transcode_link::chunks::{AcceptedFile, KeptUse, ReadId, Resume};
use scryer_transcode_link::evidence::{DiscEvidence, Reread};
use scryer_transcode_optical::dvd_sectors::is_title_video;
use scryer_transcode_optical::reader::{dvdcss, format_of};

use super::ahead::SentAhead;
use super::kept::{Compared, Damage, IMAGE, KeptCopy, KeptError, KeptFile, NotTaken, Standing, take_in};
use super::why::{Fault, Why};
use crate::client::{SendError, Sending, Tally, UploadError};
use scryer_transcode_command::{RangeRead, ReaderKind};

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

/// How a pass ends that cannot use its kept read, and why.
fn unusable(e: KeptError) -> Ended {
    match e {
        // It waited the stall bound for the other pass.
        KeptError::InUse => (PassEnd::PassStalled, Some(Why::KeptInUse)),
        KeptError::Stopped => (PassEnd::PassCancelled, None),
        KeptError::Scratch(kind) => (PassEnd::PassScratchLow, Some(Why::Folder(kind))),
        KeptError::TaskFailed => (PassEnd::PassWorkerError, None),
    }
}

/// How a pass ends for a step of its kept read, and why.
pub(super) type Ended = (PassEnd, Option<Why>);

/// Why not everything kept was sent.
pub(super) enum KeptUnsent {
    /// This file's upload did not complete.
    Upload(u32, UploadError),
    /// The read's folder failed.
    Folder(Why),
}

pub(super) struct Reading {
    /// Out only while a blocking task has it.
    copy: Option<KeptCopy>,
    dir: PathBuf,
    /// Files or titles the pass is to deliver.
    of: usize,
    used: KeptUse,
    tally: Tally,
    /// What went up of files before they were finished.
    ahead: SentAhead,
    /// What the core has accepted in this pass.
    accepted: BTreeMap<u32, Damage>,
    /// A file accepted from the kept copy has hashes its reader did not check.
    unverified: bool,
    /// The pass ended with all it was to read.
    read: bool,
    /// An accepted file's data goes at once: the files are read one by one.
    one_by_one: bool,
    menu_first: bool,
    /// The core takes chunks of a title before its size is known.
    size_later: bool,
    /// The read stays here: nothing of it is sent.
    hold: bool,
    /// Of a DVD read whole: the listed files its titles play. Empty for any
    /// other read.
    title_video: BTreeSet<u32>,
}

impl Reading {
    /// The files kept, in listing order.
    pub fn files(&self) -> Vec<(u32, KeptFile)> {
        self.copy.iter().flat_map(|c| c.files()).map(|(&i, f)| (i, f.clone())).collect()
    }

    /// The core asked for the menu's files ahead of the rest.
    pub fn menu_first(&self) -> bool {
        self.menu_first
    }

    /// The read stays with this worker: its files are not removed.
    pub fn stays(&self) -> bool {
        self.hold
    }

    /// A title goes up while its reader still writes it.
    pub fn sends_open(&self) -> bool {
        self.size_later && !self.hold
    }

    /// Where to count what is sent of files before they are finished.
    pub fn ahead(&self) -> SentAhead {
        self.ahead.clone()
    }

    /// The read's own folder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn bytes(&self) -> u64 {
        self.copy.as_ref().map_or(0, KeptCopy::bytes)
    }

    /// The bytes there are of the image a reader began.
    pub fn image_bytes(&self) -> u64 {
        self.copy.as_ref().map_or(0, KeptCopy::image_bytes)
    }

    /// `reader` writes its image of the disc into the read's folder, on from
    /// where it was cut off: where, and how much there is of it.
    pub async fn begin_image(&mut self, reader: ReaderKind) -> Result<(PathBuf, u64), Ended> {
        let there = KeptCopy::off(&mut self.copy, move |c| c.begin_image(reader, dvdcss::settle)).await.map_err(unusable)?;
        Ok((self.dir.join(IMAGE), there))
    }

    /// No reader goes on with the image one began.
    pub async fn drop_image(&mut self) -> Result<(), Ended> {
        KeptCopy::off(&mut self.copy, KeptCopy::drop_image).await.map_err(unusable)
    }

    /// The reader that wrote the image ended.
    pub async fn measure_image(&mut self) -> Result<(), Ended> {
        KeptCopy::off(&mut self.copy, KeptCopy::measure_image).await.map_err(unusable)
    }

    pub fn has_files(&self) -> bool {
        self.copy.as_ref().is_some_and(|c| !c.files().is_empty())
    }

    pub fn reader(&self) -> Option<ReaderKind> {
        self.copy.as_ref().and_then(KeptCopy::reader)
    }

    pub fn accepted(&self) -> &BTreeMap<u32, Damage> {
        &self.accepted
    }

    /// File `index`, when it is kept.
    pub fn kept(&self, index: u32) -> Option<KeptFile> {
        self.copy.as_ref().and_then(|c| c.files().get(&index)).cloned()
    }

    /// Files or titles the pass is to deliver.
    pub fn of(&self) -> usize {
        self.of
    }

    /// The core has all this pass is to deliver, and no other read is to
    /// confirm any of it.
    pub fn complete(&self) -> bool {
        let open = |c: &KeptCopy| c.files().values().any(|f| f.standing.open());
        self.accepted.len() == self.of && !self.copy.as_ref().is_some_and(open)
    }

    /// File `index`, with this known of its damage, waits for the look at the
    /// sectors: titles play it, or its reader could not tell of it and that
    /// look may.
    pub fn waits(&self, index: u32, damage: Damage) -> bool {
        if self.title_video.is_empty() {
            return false;
        }
        let doubted = self.copy.as_ref().and_then(|c| c.files().get(&index)).is_some_and(|f| f.standing == Standing::Doubted);
        doubted || self.evidence().is_none() && (damage == Damage::Unplaced || self.title_video.contains(&index))
    }

    /// A failed check waits for the disc to be read once more.
    pub fn doubted(&self) -> bool {
        self.copy.as_ref().is_some_and(|c| c.files().values().any(|f| f.standing == Standing::Doubted))
    }

    /// What the look at the sectors of the files kept found.
    pub fn evidence(&self) -> Option<&DiscEvidence> {
        self.copy.as_ref().and_then(KeptCopy::evidence)
    }

    /// What came of reading the disc once more, when it was.
    pub fn reread(&self) -> Option<Reread> {
        self.copy.as_ref().and_then(KeptCopy::reread)
    }

    /// The files kept are to be looked at anew. On the disk with the next
    /// write.
    pub fn unwalk(&mut self) {
        if let Some(copy) = self.copy.as_mut() {
            copy.unwalk();
        }
    }

    /// The disc was read once more. On the disk with the next write.
    pub fn read_again(&mut self, came: Reread) {
        if let Some(copy) = self.copy.as_mut() {
            copy.read_again(came);
        }
    }

    pub async fn walked(&mut self, evidence: DiscEvidence, doubted: BTreeSet<u32>) -> Result<(), Ended> {
        KeptCopy::off(&mut self.copy, move |c| c.walked(evidence, &doubted)).await.map_err(unusable)?;
        for index in self.accepted.keys().copied().collect::<Vec<_>>() {
            self.told(index);
        }
        Ok(())
    }

    /// The disc is not read once more after all.
    pub async fn stand(&mut self, why: Reread) -> Result<(), Ended> {
        KeptCopy::off(&mut self.copy, move |c| c.stand(why)).await.map_err(unusable)
    }

    /// What a second read of kept file `index` gave. On the disk with the
    /// next write.
    pub fn compared(&mut self, index: u32, compared: Compared) {
        if let Some(copy) = self.copy.as_mut() {
            copy.compared(index, compared);
        }
        self.told(index);
    }

    pub fn unverified(&self) -> bool {
        self.unverified
    }

    /// What the reader said of accepted file `index` as it ended, `last` when
    /// it ended done.
    pub fn settle(&mut self, index: u32, damage: Damage, hashes_unverified: bool, last: bool) {
        if let Some(copy) = self.copy.as_mut() {
            copy.settle(index, damage, hashes_unverified, last);
        }
        self.told(index);
    }

    /// Take over what is known of the damage of accepted file `index`: an
    /// earlier pass may have found more in the same bytes.
    fn told(&mut self, index: u32) {
        let told = match self.hold {
            true => self.copy.as_ref().and_then(|c| c.files().get(&index)).map(|f| f.damage),
            false => self.copy.as_ref().and_then(|c| c.told(index)),
        };
        if let (Some(told), Some(damage)) = (told, self.accepted.get_mut(&index)) {
            *damage = told;
        }
    }

    pub async fn forget(&mut self, indexes: Vec<u32>) -> Result<(), Ended> {
        KeptCopy::off(&mut self.copy, move |c| c.forget(&indexes)).await.map_err(unusable)
    }

    /// Forget every file, those an earlier reader of this pass left included,
    /// for a reader that writes them all again.
    pub async fn clear(&mut self) -> Result<(), Ended> {
        KeptCopy::off(&mut self.copy, KeptCopy::clear).await.map_err(unusable)
    }

    pub async fn keep(&mut self, reader: ReaderKind, files: BTreeMap<u32, KeptFile>) -> Result<(), Ended> {
        KeptCopy::off(&mut self.copy, move |c| c.keep(reader, files)).await.map_err(unusable)?;
        if self.hold {
            for index in self.accepted.keys().copied().collect::<Vec<_>>() {
                self.told(index);
            }
        }
        Ok(())
    }

    /// Take file `path` of `tree` in as file `index`. It is kept only once
    /// [`Self::keep`] names it.
    pub async fn take_in(&self, index: u32, tree: &Path, path: String, length: u64, stop: &CancellationToken) -> Result<KeptFile, NotRead> {
        let (dir, tree, stop) = (self.dir.clone(), tree.to_path_buf(), stop.clone());
        let Some(copy) = &self.copy else { return Err(NotRead::Pass(PassEnd::PassWorkerError, None)) };
        copy.count(length);
        let taken = tokio::task::spawn_blocking(move || take_in(&dir, index, &tree, &path, length, &stop)).await;
        if let Ok(Err(NotTaken::Length(_) | NotTaken::Unopened(_))) = taken {
            copy.uncount(length);
        }
        match taken {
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
        KeptUse { chunks_sent: self.tally.sent + self.ahead.sent(), chunks_held: self.tally.held, ..self.used }
    }

    /// The report of the pass was `heard`, or not. Blocks.
    pub fn close(self, heard: bool) {
        // One that stays here is never delivered, and its report said nothing
        // of files the core accepted of the same read earlier.
        let delivered = !self.hold && self.read && self.complete();
        if let Some(copy) = self.copy {
            copy.close(delivered, heard && !self.hold);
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
            Err(e) => return Err(self.kept_unusable(h, run, e, report)),
        };
        // A file fits its request by its length, and its reader is one the
        // pass may use.
        let ranges = spec.range_read.as_ref().and_then(RangeRead::merged);
        let (of, usable) = match (&spec.disc_read, &spec.title_read, &ranges) {
            (Some(read), _, _) => (read.files.len(), copy.reader().is_some_and(|r| read.readers.contains(&r))),
            (None, Some(read), _) => (read.titles.len(), true),
            (None, None, Some(files)) => (files.len(), true),
            (None, None, None) => return Err(PassEnd::PassRefused),
        };
        let fits = |index: u32, size: u64| match (&spec.disc_read, &spec.title_read, &ranges) {
            (Some(read), _, _) => read.files.get(index as usize).is_some_and(|f| f.length == size),
            (None, Some(read), _) => read.titles.get(index as usize).is_some_and(|t| size <= t.max_bytes),
            (None, None, Some(files)) => files.get(index as usize).is_some_and(|f| f.length == size),
            (None, None, None) => false,
        };
        let unfit: Vec<u32> = copy.files().iter().filter(|(i, f)| !usable || !fits(**i, f.size)).map(|(i, _)| *i).collect();
        let title_video = match &spec.disc_read {
            Some(read) if format_of(read.files.iter().map(|f| f.path.as_str())) == DiscFormat::Dvd => {
                (0..).zip(&read.files).filter(|(_, f)| is_title_video(&f.path)).map(|(index, _)| index).collect()
            }
            Some(_) | None => BTreeSet::new(),
        };
        let (dir, lost) = (copy.dir().to_path_buf(), copy.lost());
        if !unfit.is_empty() {
            let cleaned = tokio::task::spawn_blocking(move || copy.forget(&unfit).map(|()| copy)).await;
            copy = cleaned.map_err(|_| KeptError::TaskFailed).and_then(|r| r.map_err(KeptError::from)).map_err(|e| self.kept_unusable(h, run, e, report))?;
        }
        let used = KeptUse { files: copy.files().len() as u32 + lost, damaged: lost, ..KeptUse::default() };
        *reading = Some(Reading {
            copy: Some(copy),
            dir,
            of,
            used,
            tally: Tally::default(),
            ahead: SentAhead::default(),
            accepted: BTreeMap::new(),
            unverified: false,
            read: false,
            one_by_one: spec.title_read.is_some() || spec.range_read.is_some(),
            menu_first: resume.menu_first,
            size_later: resume.size_later,
            hold: resume.hold,
            title_video,
        });
        Ok(())
    }

    /// The end of a pass whose kept read cannot be used, said in its report.
    fn kept_unusable(&self, h: &HeldJob, run: u32, e: KeptError, report: &mut PassReport) -> PassEnd {
        let (end, why) = unusable(e);
        if let Some(why) = why {
            self.ended_without_reader(h, run, LOG, end, why, report);
        }
        end
    }

    /// What the core is to be told of the files it accepted, noted on the disk
    /// first: the report may never arrive, and this worker may not live to
    /// send it again.
    ///
    /// Of a read that stays here: every file held now.
    pub(super) async fn said_of_accepted(&self, h: &HeldJob, run: u32, reading: &mut Reading) -> Vec<AcceptedFile> {
        if reading.hold {
            return reading.copy.as_ref().map(KeptCopy::held).unwrap_or_default();
        }
        if let Err((_, why)) = KeptCopy::off(&mut reading.copy, KeptCopy::save_owed).await.map_err(unusable) {
            let why = why.map_or_else(|| "the task failed".to_string(), |why| why.to_string());
            self.log.job(Level::Warn, LOG, &h.job, Some(run), format!("how well the accepted files were read is not noted in the scratch folder: {why}"));
        }
        reading.copy.as_ref().map(KeptCopy::owed).unwrap_or_default()
    }

    /// Send one kept file, made by `by`, as `target`.
    pub(super) async fn send_kept(
        &self,
        h: &HeldJob,
        target: Target,
        index: u32,
        file: &KeptFile,
        by: ReaderKind,
        reading: &mut Reading,
    ) -> Result<(), Unsent> {
        if h.cancel.is_cancelled() {
            return Err(Unsent::Cancelled);
        }
        if reading.hold {
            reading.accepted.insert(index, file.damage);
            return Ok(());
        }
        let failed = |error| Unsent::Failed(UploadError { sending: Sending::Block(0), error });
        let data = if file.sent {
            None
        } else {
            let dir = reading.dir.clone();
            let data = tokio::task::spawn_blocking(move || KeptCopy::data(&dir, index)).await.map_err(|_| failed(SendError::Internal))?;
            Some(Arc::new(data.map_err(|e| failed(SendError::Source(e.kind())))?))
        };
        let limit = self.cfg.timeouts.pass_stall;
        #[cfg(any(test, feature = "fault-injection"))]
        let limit = crate::fault::patience(&h.job).unwrap_or(limit);
        let mut tally = Tally::default();
        let sent = tokio::select! {
            _ = h.cancel.cancelled() => None,
            r = self.links.upload_chunks(&h.job, target, data, file.map.clone(), file.crc, &mut tally, &h.cancel, limit) => Some(r),
        };
        reading.tally.sent += tally.sent;
        // Sent by this pass while the file was written: not held before it.
        reading.tally.held += reading.ahead.held_before(index, tally.held);
        let Some(sent) = sent else { return Err(Unsent::Cancelled) };
        match sent {
            Ok(()) => {
                reading.accepted.insert(index, file.damage);
                let (file, one_by_one) = (file.clone(), reading.one_by_one);
                let noted = KeptCopy::off(&mut reading.copy, move |c| c.accepted(index, &file, by, one_by_one)).await;
                if let Err((_, why)) = noted.map_err(unusable) {
                    // The core has it. Room short for the next title ends the
                    // pass there.
                    let why = why.map_or_else(|| "the task failed".to_string(), |why| why.to_string());
                    self.log.job(Level::Warn, LOG, &h.job, None, format!("file {index} was accepted, which the scratch folder does not show: {why}"));
                }
                reading.told(index);
                Ok(())
            }
            Err(_) if h.cancel.is_cancelled() => Err(Unsent::Cancelled),
            Err(e) => Err(Unsent::Failed(e)),
        }
    }

    /// Send everything kept and not accepted yet, but for what waits for the
    /// look at the sectors ([`Reading::waits`]). Files found damaged are
    /// forgotten and left to the reader; any other failure ends the pass, as
    /// this. The report gets the reader that made what was accepted.
    pub(super) async fn send_kept_first(
        &self,
        h: &HeldJob,
        target: impl Fn(u32) -> Target,
        reading: &mut Reading,
        report: &mut PassReport,
    ) -> Result<(), (PassEnd, Option<KeptUnsent>)> {
        let mut damaged = Vec::new();
        for (index, file) in reading.files() {
            let Some(by) = reading.reader() else { return Err((PassEnd::PassWorkerError, None)) };
            if reading.accepted.contains_key(&index) || reading.waits(index, file.damage) {
                continue;
            }
            if reading.hold {
                let (dir, map, stop) = (reading.dir.clone(), file.map.clone(), h.cancel.clone());
                let whole = tokio::task::spawn_blocking(move || KeptCopy::still_whole(&dir, index, &map, &stop)).await;
                match whole {
                    _ if h.cancel.is_cancelled() => return Err((PassEnd::PassCancelled, None)),
                    Ok(true) => {}
                    Ok(false) => {
                        damaged.push(index);
                        continue;
                    }
                    Err(_) => return Err((PassEnd::PassWorkerError, None)),
                }
            }
            match self.send_kept(h, target(index), index, &file, by, reading).await {
                Ok(()) => {
                    report.reader = Some(by);
                    reading.unverified |= file.hashes_unverified;
                    report.hashes_unverified |= reading.unverified;
                }
                Err(e) if e.damaged() => damaged.push(index),
                Err(Unsent::Cancelled) => return Err((PassEnd::PassCancelled, None)),
                Err(Unsent::Failed(e)) => return Err((PassEnd::PassUploadFailed, Some(KeptUnsent::Upload(index, e)))),
            }
        }
        reading.used.damaged += damaged.len() as u32;
        reading.forget(damaged).await.map_err(|(end, why)| (end, why.map(KeptUnsent::Folder)))
    }

    /// Room for `need` bytes on the scratch volume, without which the pass
    /// fails; made from reads kept for later only when it is short
    /// ([`super::kept::KeptReads::make_room`]). `Err`: how the pass ends, and why.
    pub(super) async fn room(&self, need: u64) -> Result<(), Ended> {
        let (scratch, kept) = (self.cfg.scratch.clone(), self.kept.clone());
        let free = tokio::task::spawn_blocking(move || kept.make_room(need, || sysinfo::disk_space(&scratch).map(|(_, free)| free)));
        match free.await {
            Ok(Some(free)) if free >= need => Ok(()),
            Ok(free) => Err((PassEnd::PassScratchLow, Some(Why::Room { need, free }))),
            Err(_) => Err((PassEnd::PassWorkerError, None)),
        }
    }
}

const LOG: &str = "worker::optical::kept";

#[cfg(test)]
mod tests {
    use super::*;
    use scryer_transcode_link::read_cause::ReadCauseKind;

    #[test]
    fn each_way_a_kept_read_cannot_be_used_ends_the_pass_as_itself() {
        let ended = |e| {
            let (end, why) = unusable(e);
            (end, why.map(|why| why.cause().kind))
        };
        assert_eq!(ended(KeptError::InUse), (PassEnd::PassStalled, Some(ReadCauseKind::KeptInUse)));
        assert_eq!(ended(KeptError::Stopped), (PassEnd::PassCancelled, None));
        assert_eq!(ended(KeptError::Scratch(std::io::ErrorKind::StorageFull)), (PassEnd::PassScratchLow, Some(ReadCauseKind::ScratchFolder)));
        assert_eq!(ended(KeptError::TaskFailed), (PassEnd::PassWorkerError, None));
    }
}
