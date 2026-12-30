//! The disc read pass: the pass's readers in order, with one fallback rule.
//! A reader moves on to the next only after it ended unavailable, without
//! keys or registration, unable to open the disc or failed, and no file of this
//! run has been accepted. One that is not usable for the disc is passed over.
//! Each reader is tried at most once a run and starts on an empty tree, so two
//! readers' output never mixes. A reader that left finished files is not
//! followed by another. A damaged, removed or changed disc is never a reason to
//! fall back.
//!
//! libdvdcss ([`yields`]) is the exception wherever a reader named after it
//! could take over: none of its files is finished with the core before the sectors
//! were looked at ([`walked`]). When that look fails, or it fails with files
//! finished, in this run or an earlier one, those go and the next reader reads
//! the disc from the start. Without such a reader it is as any other.
//!
//! What an earlier pass kept of libdvdcss or MakeMKV goes too when that reader
//! cannot be used any more, a later one can, and the core has accepted none of
//! it in this run.
//!
//! The reader writes the disc's tree under the run folder. Only files of
//! the pass's listing are uploaded, each from the one name it has in the
//! tree, found by the worker from the tree's own folders and the same but
//! for letter case, never from a path the reader names, and never through a
//! link the reader left in its tree ([`in_tree`]).
//!
//! With a pass whose read is kept ([`super::reading`]), what is kept goes up
//! first, and no reader starts when that was everything. Otherwise the reader
//! that made what was just accepted goes first and no other follows it. Each
//! file a reader writes is taken in, with its hashes, before it goes up; of a
//! Blu-ray's large files most is with the core by then, sent as the reader
//! wrote them ([`super::ahead`]). An
//! upload that fails because the core cannot be reached, is busy, or has no
//! room for the file, cannot store it or could not verify it, does not stop
//! the reader: the read is kept whole, and the next run sends what is missing
//! without the disc. Of a reader that did not end done the files it was done
//! with are kept, and the next read of the disc is checked against them
//! ([`again`]). A reader that can go on where it was cut off writes its image of
//! the disc into the read's own folder, and the next pass has it go on there.
//! Any other failure of an upload, as one whose job is over, stops the reader and
//! frees the drive. An upload that failed and was not
//! made good is in the attempt's cause whatever the reader then ended with.
//!
//! Before a DVD's read is called done, the sectors its titles play are looked
//! at, whichever reader wrote them ([`walked`]), and the core is told how far
//! that is. A failed check of a kept read
//! has the disc read once more by the same reader in the same pass. A read
//! whose titles were looked at and none found bad is done, whatever its reader
//! cannot tell and unless it counted bytes it missed: the evidence says of which titles the look cannot either.
//!
//! Room for the whole disc, beside what is kept of it, is made sure of for each
//! reader, once what the one before it left in its tree is gone.
//!
//! A reader that ends other than done leaves one line in the log and in the
//! report's detail saying why, and the same as a typed cause on its attempt
//! ([`super::why`]). So does a next reader that cannot be used: it is never
//! started, its attempt says what it lacks, and the pass keeps the end of the
//! reader before it. A drive's check that fails before any reader leaves its
//! line too, and its cause on the pass.
use super::*;
use scryer_transcode_command::{DiscFile, DiscRead, ReaderKind};
use scryer_transcode_link::checkin::{DiscFormat, ReaderMissing};
use scryer_transcode_link::messages::{ReaderAttempt, Unreadable};
use scryer_transcode_link::read_cause::{ReadCause, ReadCauseKind};
use scryer_transcode_optical::Unread;
use scryer_transcode_optical::reader::dvdcss::GaveWay;
use scryer_transcode_optical::reader::{Cause, Copied, DriveTarget, EventReceiver, PRE_COPY_STALL, ReaderAdapter, ReaderEvent, events, falls_back, format_of};

use super::ahead::{Ahead, Ring};
use super::early::{MenuFirst, MenuOrder, Turns};
use super::in_tree;
use super::kept::{Damage, IMAGE, KeptFile};
use super::reading::{Ended, KeptUnsent, NotRead, Reading, Unsent};
use super::why::{AtFault, Fault, Read, Why, reader_line};
use crate::client::UploadError;
use again::{Fetch, Finishing, Missing, Verdict, disagreement};
use scryer_transcode_link::evidence::{DiscEvidence, Reread};
use scryer_transcode_optical::dvd_sectors::is_title_video;
use walked::not_again;

mod again;
mod walked;

/// The reader's tree within the run folder.
pub(super) const TREE: &str = "tree";

/// One reader's copy as it goes.
struct Copying<'a> {
    files: &'a [DiscFile],
    tree: PathBuf,
    kind: ReaderKind,
    uploaded: Vec<bool>,
    /// Unreadable bytes by index; None inside: the reader cannot tell.
    unreadable: BTreeMap<u32, Option<u64>>,
    /// Bytes the reader has copied, for its stall bound.
    done: Arc<AtomicU64>,
    /// Signs of work before the copy started, for the pre-copy bound, and
    /// one for each file event dealt with: the reader is not watched while a
    /// file goes up, and its quiet is counted from the end of that.
    preparing: Arc<AtomicU64>,
    removed: u64,
    /// Why the reader's end is not done, once known.
    why: Option<Why>,
    /// With a read that is kept: it, and what this reader added to it.
    reading: Option<&'a mut Reading>,
    taken: BTreeMap<u32, KeptFile>,
    /// Files kept of an earlier read that this reader wrote again.
    compared: BTreeMap<u32, Verdict>,
    /// Those of them that take the kept one's place, by their names in the
    /// reader's tree.
    newer: BTreeMap<u32, String>,
    /// Of a DVD: its navigation, which says which sectors its titles play.
    dvd: Option<Arc<Vec<u8>>>,
    /// Bytes kept of it when this reader started.
    kept: u64,
    finishing: Finishing,
    /// An upload failed while the reader ran; the rest wait for its end.
    held_back: Option<HeldBack>,
    /// The reader's copy was started.
    started: bool,
    /// No file is finished with the core before the sectors were looked at:
    /// another reader takes the disc when the read or that look fails.
    vouch_first: bool,
    /// With a read that sends its menu first: what does so, until the copy
    /// starts, and which files that made out to be the menu's.
    menu: Option<MenuFirst>,
    menu_order: MenuOrder,
    /// Whose turn it is to send a file while both may.
    turns: Turns,
}

/// An upload that failed while the reader ran.
struct HeldBack {
    index: u32,
    error: UploadError,
}

impl Copying<'_> {
    /// The listing index of a path the reader named. Matching is by the
    /// listed stream paths only: a file the reader renamed or sanitized
    /// (FreeMKV's decrypted folder names, its host-safe file names) is not
    /// in the listing and stays in scratch.
    fn index(&self, path: &str) -> Option<usize> {
        self.files.iter().position(|f| f.path == path).or_else(|| self.files.iter().position(|f| f.path.eq_ignore_ascii_case(path)))
    }

    /// End `end` for `why`.
    fn fail(&mut self, end: PassEnd, why: Why) -> PassEnd {
        self.why = Some(why);
        end
    }

    /// End for a step of the kept read that failed.
    fn unkept(&mut self, (end, why): Ended) -> PassEnd {
        self.why = why;
        end
    }

    /// The reader failed on the one listed file looked at.
    fn file_fault(&mut self, index: usize, fault: Fault) -> PassEnd {
        let at = AtFault::first(self.files.get(index).map(|f| (index as u32, f.path.as_str(), f.length, Some(fault))));
        self.why = at.map(Why::Files);
        PassEnd::PassReaderFailed
    }

    /// Whether file `index` has left the reader's tree.
    fn out(&self, index: usize) -> bool {
        let key = index as u32;
        self.uploaded[index] || self.taken.contains_key(&key) || self.compared.contains_key(&key)
    }

    /// Every listed file in the order to send them once the reader ended:
    /// the menu's before the episodes, when they did not go already.
    fn order(&self) -> Vec<usize> {
        let mut order: Vec<usize> = self.menu_order.locked().iter().map(|&index| index as usize).collect();
        let rest: Vec<usize> = (0..self.files.len()).filter(|index| !order.contains(index)).collect();
        order.extend(rest);
        order
    }

    fn set_unreadable(&mut self, index: usize, bytes: Option<u64>) {
        if bytes == Some(0) {
            self.unreadable.remove(&(index as u32));
        } else {
            self.unreadable.insert(index as u32, bytes);
        }
    }

    /// What the reader said of file `index`.
    fn damage(&self, index: u32) -> Damage {
        self.unreadable.get(&index).map_or(Damage::None, |bytes| Damage::of(*bytes))
    }

    /// File `index` of a read that is not kept stays in the reader's tree for
    /// the look at the sectors, as [`Reading::waits`] has it of a kept one.
    fn waits(&self, index: usize) -> bool {
        self.vouch_first || self.dvd.is_some() && (is_title_video(&self.files[index].path) || self.damage(index as u32) == Damage::Unplaced)
    }

    /// The reader ended: what it said of the files that went up while it ran,
    /// its `last` word when it ended done. A file accepted from the earlier
    /// read keeps that read's.
    fn settle(&mut self, hashes_unverified: bool, last: bool) {
        for index in (0..self.files.len()).filter(|&i| self.uploaded[i]).map(|i| i as u32) {
            let damage = self.damage(index);
            if let Some(reading) = self.reading.as_mut() {
                reading.settle(index, damage, hashes_unverified, last);
            }
        }
    }
}

impl Worker {
    pub(super) async fn read_disc(
        self: &Arc<Self>,
        h: &HeldJob,
        run: u32,
        read: &DiscRead,
        dir: &Path,
        reading: &mut Option<Reading>,
        report: &mut PassReport,
    ) -> PassEnd {
        let JobSource::Drive(source) = &h.source else { return PassEnd::PassRefused };
        let Some(inv) = self.inventory.clone() else { return PassEnd::PassReaderUnavailable };
        let format = format_of(read.files.iter().map(|f| f.path.as_str()));
        // What libdvdcss read may still give way to another reader's read, so
        // none of it goes up before it is whole and was looked at.
        let unsure = |r: &&Reading| format == DiscFormat::Dvd && r.evidence().is_none() || !Missing::of(&read.files, &r.files()).is_empty();
        let held = match reading.as_ref().filter(unsure).and_then(|r| r.reader()) {
            Some(kind) => yields(kind) && self.later_usable(&inv, read, kind, format).await,
            None => false,
        };
        if let Some(reading) = reading.as_mut().filter(|_| !held)
            && let Some(end) = self.deliver_kept(h, run, reading, report).await
        {
            return end;
        }
        let (target, navigation) = match self.prepare_read(h, run, &inv, source, &read.files, report).await {
            Ok((target, navigation)) => (target, Arc::new(navigation)),
            Err(end) => return end,
        };
        if format == DiscFormat::Dvd
            && let Some(reading) = reading.as_mut()
            && let Some(end) = self.walk_earlier(h, run, &navigation, read, reading, report).await
        {
            return end;
        }
        let end = self.read_missing(h, run, read, &inv, source, (&target, &navigation), format, dir, reading.as_mut(), report).await;
        // The one more read a failed check asks for is not to be had: what the
        // check found stands.
        if let Some(reading) = reading.as_mut().filter(|r| r.doubted())
            && let Some(why) = not_again(end)
        {
            return self.stand(h, run, why, reading, report).await.unwrap_or(end);
        }
        end
    }

    /// Look at the files of an earlier pass that has them all and ended before
    /// it did. The pass's end when it ends here.
    async fn walk_earlier(
        &self,
        h: &HeldJob,
        run: u32,
        navigation: &Arc<Vec<u8>>,
        read: &DiscRead,
        reading: &mut Reading,
        report: &mut PassReport,
    ) -> Option<PassEnd> {
        const LOG: &str = "worker::optical::read";
        if reading.evidence().is_some() || !Missing::of(&read.files, &reading.files()).is_empty() {
            return None;
        }
        match self.walk_kept(h, run, navigation, &read.files, reading).await {
            Ok(None) => self.deliver_kept(h, run, reading, report).await,
            Ok(Some(why)) => {
                self.log_why(h, run, LOG, why.level(), why.to_string(), report);
                None
            }
            Err((end, why)) => {
                if let Some(why) = why {
                    self.ended_without_reader(h, run, LOG, end, why, report);
                }
                Some(end)
            }
        }
    }

    /// The disc is not read once more for a failed check, for `why`: send what
    /// waited for that, with what the check found.
    async fn stand(&self, h: &HeldJob, run: u32, why: Reread, reading: &mut Reading, report: &mut PassReport) -> Option<PassEnd> {
        let line = match why {
            Reread::NoRoom => "the disc is not read once more for want of room; what the check of its sectors found stands",
            Reread::Same | Reread::Replaced | Reread::ReaderFailed | Reread::NotKept | Reread::Unknown => {
                "the disc could not be read once more; what the check of its sectors found stands"
            }
        };
        self.log.job(Level::Warn, "worker::optical::read", &h.job, Some(run), line);
        if let Err((end, _)) = reading.stand(why).await {
            return Some(end);
        }
        self.deliver_kept(h, run, reading, report).await
    }

    /// Read what is missing with the pass's readers in order, and once more
    /// with the one whose files failed their check.
    #[allow(clippy::too_many_arguments)]
    async fn read_missing(
        self: &Arc<Self>,
        h: &HeldJob,
        run: u32,
        read: &DiscRead,
        inv: &Inventory,
        source: &DriveSource,
        disc: (&DriveTarget, &Arc<Vec<u8>>),
        format: DiscFormat,
        dir: &Path,
        mut reading: Option<&mut Reading>,
        report: &mut PassReport,
    ) -> PassEnd {
        let missing = Missing::of(&read.files, &reading.as_ref().map(|r| r.files()).unwrap_or_default());
        let Some(fetch) = Fetch::of(&missing) else { return PassEnd::PassWorkerError };
        let mut end: Option<PassEnd> = None;
        // The look at a read an earlier pass left found it bad, or its reader
        // cannot be used any more.
        let mut given_way = None;
        if let Some(reading) = reading.as_deref_mut().filter(|r| r.has_files() && r.accepted().is_empty())
            && report.reader.is_none()
            && let Some(kind) = reading.reader()
            && let Some((gave_way, why)) = match kind {
                ReaderKind::DvdCss if reading.doubted() => Some(checks_failed()),
                ReaderKind::DvdCss | ReaderKind::MakeMkv => {
                    usable(inv, kind, format).await.err().filter(|&end| falls_back(end)).map(|end| (end, Why::NotStarted))
                }
                ReaderKind::FreeMkv | ReaderKind::Unknown => None,
            }
            && self.later_usable(inv, read, kind, format).await
        {
            if let Err((end, why)) = reading.clear().await {
                if let Some(why) = why {
                    self.ended_without_reader(h, run, "worker::optical::read", end, why, report);
                }
                return end;
            }
            self.log_why(h, run, "worker::optical::read", why.level(), reader_line(kind, gave_way, Some(&why), None), report);
            report.tried.push(ReaderAttempt::new(kind, gave_way).because(Some(why.cause())));
            (end, given_way) = (Some(gave_way), Some(kind));
        }
        let (kept, begun) = reading.as_ref().map_or((0, 0), |r| (r.bytes(), r.image_bytes()));
        if let Err((end, why)) = self.room_beside(fetch, &read.files, kept, begun).await {
            if let Some(why) = why {
                self.ended_without_reader(h, run, "worker::optical::read", end, why, report);
            }
            return end;
        }
        let mut order: Vec<ReaderKind> = Vec::new();
        // Two readers' output never mixes, and what is kept may not have gone
        // up yet.
        let kept_of = reading.as_ref().filter(|r| r.has_files()).and_then(|r| r.reader());
        for kind in report.reader.into_iter().chain(kept_of).chain(read.readers.iter().copied()) {
            if !order.contains(&kind) && given_way != Some(kind) {
                order.push(kind);
            }
        }
        for kind in order {
            if let Some(e) = end
                && (!falls_back(e) || report.reader.is_some() || reading.as_ref().is_some_and(|r| r.has_files()))
            {
                break;
            }
            let adapter = match usable(inv, kind, format).await {
                Ok(adapter) => adapter,
                Err(e) => {
                    self.log_why(h, run, "worker::optical::read", Level::Warn, reader_line(kind, e, Some(&Why::NotStarted), None), report);
                    report.tried.push(ReaderAttempt::new(kind, e).because(Some(Why::NotStarted.cause())));
                    // The first reader's own end; a later one that cannot be
                    // used is never started and leaves the end as it was.
                    match end {
                        None => end = Some(e),
                        Some(_) if falls_back(e) => {}
                        Some(_) => break,
                    }
                    continue;
                }
            };
            let doubted = reading.as_ref().is_some_and(|r| r.doubted());
            let vouch_first = yields(kind)
                && report.reader.is_none()
                && reading.as_ref().is_none_or(|r| r.accepted().is_empty())
                && self.later_usable(inv, read, kind, format).await;
            let mut attempt = self.with_reader(h, run, read, inv, source, disc, adapter.clone(), fetch, dir, reading.as_deref_mut(), vouch_first, report).await;
            // None of its files were sent, so the next reader can take over
            // whatever it left.
            if vouch_first
                && falls_back(attempt.end)
                && let Some(reading) = reading.as_deref_mut().filter(|r| r.has_files())
                && let Err((end, _)) = reading.clear().await
            {
                report.tried.push(attempt);
                return end;
            }
            // A check failed for the first time, so the same reader reads the
            // disc once more. It is one attempt, which ended as the last did.
            if attempt.end == PassEnd::PassDiscUnreadable && !doubted && reading.as_ref().is_some_and(|r| r.doubted()) {
                attempt = self.with_reader(h, run, read, inv, source, disc, adapter, fetch, dir, reading.as_deref_mut(), false, report).await;
            }
            report.tried.push(attempt);
            end = Some(attempt.end);
        }
        end.unwrap_or(PassEnd::PassReaderUnavailable)
    }

    /// Whether a reader the pass names after `kind` could read the disc.
    async fn later_usable(&self, inv: &Inventory, read: &DiscRead, kind: ReaderKind, format: DiscFormat) -> bool {
        for &later in read.readers.iter().skip_while(|&&named| named != kind).skip(1) {
            if usable(inv, later, format).await.is_ok() {
                return true;
            }
        }
        false
    }

    /// The disc is the job's by generation and fingerprint, and its stream
    /// files are the pass's listing, before any reader starts. Returns its
    /// navigation frame beside the reader's target.
    async fn prepare_read(
        &self,
        h: &HeldJob,
        run: u32,
        inv: &Inventory,
        source: &DriveSource,
        files: &[DiscFile],
        report: &mut PassReport,
    ) -> Result<(DriveTarget, Vec<u8>), PassEnd> {
        let (inv, source, files) = (inv.clone(), source.clone(), files.to_vec());
        let steps = Arc::new(AtomicU64::new(0));
        let (counted, noted) = (steps.clone(), self.navigation_noted(h, run, "worker::optical::read"));
        let work = Work::blocking(move |stop| {
            let looked = || {
                counted.fetch_add(1, Ordering::Relaxed);
                stop.is_cancelled()
            };
            inv.prepare_read(&source, &files, looked, noted)
        });
        self.supervise_work(h, "the drive's check before its read", work, &CancellationToken::new(), None, || [steps.load(Ordering::Relaxed), 0])
            .await
            .map_err(Unread::from)
            .flatten()
            .map_err(|unread| {
                let end = unread.end;
                self.ended_without_reader(h, run, "worker::optical::read", end, Why::DriveCheck(unread), report);
                end
            })
    }

    /// The pass ended `end` before any reader: say why, in the log, the
    /// report's detail, its cause and what failed in the look at the disc.
    /// Not for a cancel or a refused pass,
    /// whose end says it all.
    pub(super) fn ended_without_reader(&self, h: &HeldJob, run: u32, target: &'static str, end: PassEnd, why: Why, report: &mut PassReport) {
        if matches!(end, PassEnd::PassCancelled | PassEnd::PassRefused) {
            return;
        }
        self.log_why(h, run, target, why.level(), why.to_string(), report);
        report.read_cause = Some(why.cause());
        report.navigation_fault = why.navigation_fault().cloned();
    }

    /// One reader from an empty tree to its end: how it ended, why it is not
    /// done, and how far it said it got.
    #[allow(clippy::too_many_arguments)]
    async fn with_reader(
        self: &Arc<Self>,
        h: &HeldJob,
        run: u32,
        read: &DiscRead,
        inv: &Inventory,
        source: &DriveSource,
        (target, navigation): (&DriveTarget, &Arc<Vec<u8>>),
        adapter: Arc<dyn ReaderAdapter>,
        fetch: Fetch,
        dir: &Path,
        reading: Option<&mut Reading>,
        vouch_first: bool,
        report: &mut PassReport,
    ) -> ReaderAttempt {
        let menu = reading
            .as_ref()
            .filter(|r| r.menu_first() && !vouch_first)
            .map(|r| MenuFirst::new(adapter.finished(), navigation.clone(), &read.files, dir.join(TREE), r.dir().to_path_buf()));
        let mut c = Copying {
            files: &read.files,
            tree: dir.join(TREE),
            kind: adapter.kind(),
            uploaded: vec![false; read.files.len()],
            unreadable: BTreeMap::new(),
            done: Arc::default(),
            preparing: Arc::default(),
            removed: 0,
            why: None,
            reading,
            taken: BTreeMap::new(),
            compared: BTreeMap::new(),
            newer: BTreeMap::new(),
            dvd: (format_of(read.files.iter().map(|f| f.path.as_str())) == DiscFormat::Dvd).then(|| navigation.clone()),
            kept: 0,
            finishing: Finishing::new(adapter.finished()),
            held_back: None,
            started: false,
            vouch_first,
            menu_order: menu.as_ref().map(MenuFirst::order).unwrap_or_default(),
            turns: menu.as_ref().map(MenuFirst::turns).unwrap_or_default(),
            menu,
        };
        let end = self.read_with(h, run, inv, source, target, adapter, fetch, &mut c, report).await;
        let bytes = Read { done: c.done.load(Ordering::Relaxed), of: target.listed_bytes };
        let mut attempt = ReaderAttempt::new(c.kind, end);
        if c.started {
            attempt = attempt.having_read(bytes.done, bytes.of);
        }
        if end == PassEnd::PassDone {
            return attempt;
        }
        let mut line = reader_line(c.kind, end, c.why.as_ref(), Some(bytes));
        let mut cause = c.why.as_ref().map(Why::cause);
        // Not when the pass ended for an upload, which is then the cause.
        if let Some(HeldBack { index, error }) = c.held_back
            && end != PassEnd::PassUploadFailed
        {
            let upload = Why::Upload { index, error };
            line.push_str(&format!("; before that {upload}"));
            let cause = cause.get_or_insert(ReadCause { file: Some(index), ..ReadCause::new(ReadCauseKind::UploadFailed) });
            cause.upload = Some(error.fault());
        }
        let level = c.why.as_ref().map_or(Level::Warn, Why::level);
        self.log_why(h, run, "worker::optical::read", level, line, report);
        attempt.because(cause)
    }

    /// Tell people why a reader's end is not done: one line in the log, and
    /// one in the report's detail.
    pub(super) fn log_why(&self, h: &HeldJob, run: u32, target: &'static str, level: Level, line: String, report: &mut PassReport) {
        self.log.job(level, target, &h.job, Some(run), line.as_str());
        if !report.detail.is_empty() {
            report.detail.push('\n');
        }
        report.detail.push_str(&line);
    }

    #[allow(clippy::too_many_arguments)]
    async fn read_with(
        self: &Arc<Self>,
        h: &HeldJob,
        run: u32,
        inv: &Inventory,
        source: &DriveSource,
        target: &DriveTarget,
        adapter: Arc<dyn ReaderAdapter>,
        fetch: Fetch,
        c: &mut Copying<'_>,
        report: &mut PassReport,
    ) -> PassEnd {
        if let Some(reading) = c.reading.as_mut()
            && (!reading.has_files() || reading.reader() != Some(c.kind))
            && let Err(ended) = reading.clear().await
        {
            return c.unkept(ended);
        }
        let fresh = c.tree.clone();
        let cleared = tokio::task::spawn_blocking(move || {
            match std::fs::remove_dir_all(&fresh) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            private_dir(&fresh)
        });
        match cleared.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return c.fail(PassEnd::PassScratchLow, Why::Folder(e.kind())),
            Err(_) => return PassEnd::PassWorkerError,
        }
        let (mut target, mut begun) = (target.clone(), 0);
        if let Some(reading) = c.reading.as_mut() {
            let image = match adapter.resumes() {
                true => reading.begin_image(c.kind).await.map(Some),
                false => reading.drop_image().await.map(|()| None),
            };
            match image {
                Ok(Some((path, there))) => (target.image, begun) = (Some(path), there),
                Ok(None) => {}
                Err(ended) => return c.unkept(ended),
            }
        }
        c.kept = c.reading.as_ref().map_or(0, |r| r.bytes());
        if let Err(ended) = self.room_beside(fetch, c.files, c.kept, begun).await {
            return c.unkept(ended);
        }
        if c.kind == ReaderKind::DvdCss {
            let said = match begun {
                0 => "the disc is read with libdvdcss".to_owned(),
                begun => format!("the disc is read with libdvdcss, on from the {begun} bytes an earlier read left"),
            };
            self.log.job(Level::Info, "worker::optical::read", &h.job, Some(run), said);
        }
        let copied = self.copy(h, run, &target, adapter.as_ref(), c, report).await;
        if let Some(reading) = c.reading.as_mut()
            && let Err((_, Some(why))) = reading.measure_image().await
        {
            self.log.job(Level::Warn, "worker::optical::read", &h.job, Some(run), format!("how much of the disc's image is kept is not known: {why}"));
        }
        let end = match copied {
            Ok(copied) => {
                self.log_said(h, run, &copied);
                self.finish(h, run, copied, c, report).await
            }
            Err(end) => end,
        };
        if matches!(end, PassEnd::PassCancelled | PassEnd::PassUploadFailed | PassEnd::PassWorkerError | PassEnd::PassStopTimedOut) {
            return end;
        }
        // A disc taken out or swapped explains any reader's end.
        let same = self.same_disc(h, inv, source).await;
        if !matches!(same, Ok(Ok(()) | Err(PassEnd::PassDiscRemoved)))
            && let Some(reading) = c.reading.as_mut()
            && let Err(ended) = reading.drop_image().await
        {
            return c.unkept(ended);
        }
        let end = match same {
            Ok(Ok(())) => end,
            Ok(Err(disc)) => c.fail(disc, Why::Disc { before: end }),
            // Not known to be the job's disc: nothing of it is kept.
            Err(stopped) => return stopped,
        };
        self.keep_finished(h, run, end, c, report).await
    }

    /// Log what the reader wrote to standard error, a line a record: for
    /// people reading why a pass went as it did, never for its outcome.
    fn log_said(&self, h: &HeldJob, run: u32, copied: &Copied) {
        let level = if copied.end == PassEnd::PassDone { Level::Info } else { Level::Warn };
        for line in said_lines(&copied.said) {
            self.log.job(level, "worker::optical::reader", &h.job, Some(run), line);
        }
    }

    /// Run the reader, supervised like ffmpeg, uploading each file it
    /// reports done, and beside that the menu's files ahead of the others
    /// ([`super::early`]) and the large files as they are written
    /// ([`super::ahead`]).
    async fn copy(
        self: &Arc<Self>,
        h: &HeldJob,
        run: u32,
        target: &DriveTarget,
        adapter: &dyn ReaderAdapter,
        c: &mut Copying<'_>,
        report: &mut PassReport,
    ) -> Result<Copied, PassEnd> {
        // Bounded however fast the reader reports: progress is coalesced
        // while a file goes up.
        let (events, received) = events();
        let (target, tree) = (target.clone(), c.tree.clone());
        // What is kept now went up before this reader started.
        let earlier: HashSet<u32> = c.reading.as_ref().map(|r| r.files().into_iter().map(|(index, _)| index).collect()).unwrap_or_default();
        let ahead = c.reading.as_ref().filter(|r| !r.stays()).map(|r| {
            let had = earlier.iter().chain(r.accepted().keys()).copied().collect();
            let (tree, turns, sent) = (c.tree.clone(), c.turns.clone(), r.ahead());
            let ahead = match adapter.image(format_of(c.files.iter().map(|f| f.path.as_str()))) {
                Some(_) if target.image.is_some() => Ahead::of_image(IMAGE, c.files, r.dir().to_path_buf(), &had, turns, sent),
                Some(image) => Ahead::of_image(image, c.files, tree, &had, turns, sent),
                None => Ahead::of_disc(adapter.finished(), c.files, tree, &had, turns, sent),
            };
            (ahead, Ring::Events(received.activity()))
        });
        let menu = c.menu.take().map(|menu| (menu.beside(earlier), received.activity()));
        let (begun, newest) = (h.reader.begin(run, c.kind, target.listed_bytes), received.newest());
        c.started = true;
        let work = Work::task(|stop| {
            let (copy, reader) = (adapter.copy(&target, &tree, events, stop), h.reader.clone());
            async move {
                let copied = copy.await;
                reader.finished_of(begun, newest.progress());
                copied
            }
        });
        let abort = CancellationToken::new();
        let (done, preparing) = (c.done.clone(), c.preparing.clone());
        let supervised = self.supervise_work(h, "the disc reader", work, &abort, Some(PRE_COPY_STALL), move || {
            [done.load(Ordering::Relaxed), preparing.load(Ordering::Relaxed)]
        });
        tokio::pin!(supervised);
        let early = async {
            match menu {
                Some((menu, activity)) => self.send_menu_first(h, run, menu, activity).await,
                None => std::future::pending().await,
            }
        };
        let streamed = async {
            match ahead {
                Some((ahead, ring)) => self.send_ahead(h, run, ahead, ring).await,
                None => std::future::pending().await,
            }
        };
        let copying = self.take_events(h, run, supervised, received, &abort, c, report);
        // The two that send ahead never end by themselves. Dropped with the
        // reader's end, wherever they are, they leave the core chunks of files
        // that are still to be finished.
        tokio::select! {
            copied = copying => copied,
            never = early => match never {},
            never = streamed => match never {},
        }
    }

    /// The reader's events until it ends as `supervised` says, and those it
    /// sent before that.
    #[allow(clippy::too_many_arguments)]
    async fn take_events(
        &self,
        h: &HeldJob,
        run: u32,
        mut supervised: std::pin::Pin<&mut impl Future<Output = Result<Copied, PassEnd>>>,
        mut received: EventReceiver,
        abort: &CancellationToken,
        c: &mut Copying<'_>,
        report: &mut PassReport,
    ) -> Result<Copied, PassEnd> {
        let mut failed = None;
        let copied = loop {
            tokio::select! {
                copied = &mut supervised => break copied,
                Some(event) = received.recv(), if failed.is_none() => {
                    let file = matches!(event, ReaderEvent::FileDone { .. });
                    if let Err(end) = self.on_event(h, run, event, c, report).await {
                        failed = Some(end);
                        abort.cancel();
                    }
                    if file {
                        c.preparing.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        };
        // Events sent before the reader ended.
        while failed.is_none()
            && let Some(event) = received.try_recv()
        {
            if let Err(end) = self.on_event(h, run, event, c, report).await {
                failed = Some(end);
            }
        }
        match failed {
            Some(end) => Err(end),
            None => copied,
        }
    }

    async fn on_event(&self, h: &HeldJob, run: u32, event: ReaderEvent, c: &mut Copying<'_>, report: &mut PassReport) -> Result<(), PassEnd> {
        match event {
            ReaderEvent::Preparing => {
                if c.done.load(Ordering::Relaxed) == 0 {
                    c.preparing.fetch_add(1, Ordering::Relaxed);
                }
                Ok(())
            }
            ReaderEvent::Progress { bytes_done, bytes_total } => {
                c.done.fetch_max(bytes_done, Ordering::Relaxed);
                report.peak_scratch_bytes = report.peak_scratch_bytes.max(c.kept.saturating_add(bytes_done).saturating_sub(c.removed));
                c.look().await;
                h.reader.read(bytes_done, bytes_total);
                Ok(())
            }
            ReaderEvent::Suspect(suspect) => {
                c.heard_suspect(suspect).await;
                Ok(())
            }
            ReaderEvent::FileDone { path, bytes_unreadable } => {
                // Files outside the listing stay in scratch and go with it.
                let Some(index) = c.index(&path) else { return Ok(()) };
                if c.out(index) {
                    return Ok(());
                }
                c.set_unreadable(index, bytes_unreadable);
                // With every listed name it could be taken for.
                let listed: Vec<String> = c.files.iter().map(|f| f.path.clone()).filter(|p| p.eq_ignore_ascii_case(&path)).collect();
                let at = listed.iter().position(|p| *p == c.files[index].path).unwrap_or_default();
                let tree = c.tree.clone();
                let found = tokio::task::spawn_blocking(move || {
                    let listed: Vec<&str> = listed.iter().map(String::as_str).collect();
                    in_tree::resolve(&tree, &listed).into_iter().nth(at)
                });
                match found.await {
                    Ok(Some(Ok(found))) if c.reading.is_some() => self.take_file(h, run, index, found, c, report).await,
                    Ok(Some(Ok(_))) if c.waits(index) => Ok(()),
                    Ok(Some(Ok(found))) => self.upload_file(h, run, index, found, c, report).await,
                    Ok(found) => {
                        let why = found.and_then(Result::err).unwrap_or(in_tree::Unresolved::Missing);
                        Err(c.file_fault(index, Fault::NotFound(why)))
                    }
                    Err(_) => Err(PassEnd::PassWorkerError),
                }
            }
        }
    }

    /// The reader ended by itself, which alone is not success: every listed
    /// file must be there, complete and of its listed length, before the
    /// rest go up. A file with unreadable bytes still goes up, and is listed.
    async fn finish(&self, h: &HeldJob, run: u32, copied: Copied, c: &mut Copying<'_>, report: &mut PassReport) -> PassEnd {
        report.hashes_unverified = copied.hashes_unverified || c.reading.as_ref().is_some_and(|r| r.unverified());
        if copied.end != PassEnd::PassDone {
            c.settle(copied.hashes_unverified, false);
            c.why = copied.cause.map(Why::Reader);
            return copied.end;
        }
        let mut results = vec![None; c.files.len()];
        for file in &copied.files {
            // A result under the listed name itself wins over one that
            // differs from it in letter case.
            if let Some(index) = c.index(&file.path)
                && (results[index].is_none() || file.path == c.files[index].path)
            {
                results[index] = Some((file.complete, file.bytes_unreadable));
            }
        }
        // The final result wins over a file event. A file already up that
        // it does not call complete stands, damaged in an unknown range;
        // one not up yet fails the read.
        let mut faults = vec![None; c.files.len()];
        for (index, result) in results.into_iter().enumerate() {
            match result {
                Some((true, bytes)) => c.set_unreadable(index, bytes),
                _ if c.out(index) => c.set_unreadable(index, None),
                Some((false, _)) => faults[index] = Some(Fault::Incomplete),
                None => faults[index] = Some(Fault::Unnamed),
            }
        }
        c.not_whole((0..).zip(&faults).filter(|(_, fault)| fault.is_some()).map(|(index, _)| index));
        c.settle(copied.hashes_unverified, true);
        if let Some(at) = AtFault::first((0..).zip(c.files).zip(faults).map(|((index, f), fault)| (index, f.path.as_str(), f.length, fault))) {
            return c.fail(PassEnd::PassReaderFailed, Why::Files(at));
        }
        // Every file still to go up is there at its listed length before any
        // does: a tree with one missing or short is never sent in part.
        let pending: Vec<usize> = (0..c.files.len()).filter(|&index| !c.out(index)).collect();
        let (tree, files) = (c.tree.clone(), pending.iter().map(|&index| (index as u32, c.files[index].clone())).collect::<Vec<_>>());
        let found = match tokio::task::spawn_blocking(move || found(&tree, &files)).await {
            Ok(Ok(found)) => found,
            Ok(Err(at)) => return c.fail(PassEnd::PassReaderFailed, Why::Files(at)),
            Err(_) => return PassEnd::PassWorkerError,
        };
        let recased = pending.iter().zip(&found).filter(|&(&index, path)| c.files[index].path != *path).count();
        if recased > 0 {
            let said = format!("{recased} of {} files were written under names that differ from the disc's listing only in letter case", pending.len());
            self.log.job(Level::Debug, "worker::optical::read", &h.job, Some(run), said);
        }
        if c.reading.is_some() {
            return self.finish_kept(h, run, copied.hashes_unverified, pending.into_iter().zip(found), c, report).await;
        }
        if let Some(navigation) = c.dvd.clone() {
            let names = pending.iter().map(|&index| index as u32).zip(found.iter().cloned()).collect();
            match self.walk_tree(h, run, &navigation, names, c).await {
                Ok(evidence) if c.vouch_first && evidence.failed() => {
                    let (end, why) = checks_failed();
                    return c.fail(end, why);
                }
                Ok(evidence) => report.evidence = Some(evidence),
                Err(end) => return end,
            }
        }
        for (index, path) in pending.into_iter().zip(found) {
            if let Err(end) = self.upload_file(h, run, index, path, c, report).await {
                return end;
            }
        }
        report.unreadable = c.unreadable.iter().map(|(&index, &bytes)| Unreadable { index, bytes }).collect();
        match judged(report, None, Some(c.kind)) {
            Some(why) => c.fail(PassEnd::PassDiscUnreadable, why),
            None => PassEnd::PassDone,
        }
    }

    /// Send what is kept of the disc. The pass's end when it ends here: all
    /// of it was accepted, or something else than a damaged file kept the
    /// rest back.
    async fn deliver_kept(&self, h: &HeldJob, run: u32, reading: &mut Reading, report: &mut PassReport) -> Option<PassEnd> {
        const LOG: &str = "worker::optical::read";
        if let Err((end, failed)) = self.send_kept_first(h, |index| Target::Disc { run, index }, reading, report).await {
            let why = failed.map(|failed| match failed {
                KeptUnsent::Upload(index, error) => Why::Upload { index, error },
                KeptUnsent::Folder(why) => why,
            });
            if let Some(why) = why {
                self.ended_without_reader(h, run, LOG, end, why, report);
            }
            return Some(end);
        }
        if !reading.complete() {
            return None;
        }
        report.unreadable = unreadable(reading);
        report.evidence = reading.evidence().cloned();
        let Some(why) = judged(report, disagreement(reading), reading.reader()) else { return Some(PassEnd::PassDone) };
        self.ended_without_reader(h, run, LOG, PassEnd::PassDiscUnreadable, why, report);
        Some(PassEnd::PassDiscUnreadable)
    }

    /// Take listed file `index` in from `path`, its name in the reader's
    /// tree, and send it. An upload that failed for the core's connection or
    /// its store is tried again once the reader has ended; any other failure
    /// ends the read.
    async fn take_file(&self, h: &HeldJob, run: u32, index: usize, path: String, c: &mut Copying<'_>, report: &mut PassReport) -> Result<(), PassEnd> {
        self.take(h, index, path, c).await?;
        if c.vouch_first || c.held_back.is_some() {
            return Ok(());
        }
        match self.send_taken(h, run, index, c, report).await {
            Err(Unsent::Failed(error)) => {
                let index = index as u32;
                let why = Why::Upload { index, error };
                if !error.error.spares_the_read() {
                    return Err(c.fail(PassEnd::PassUploadFailed, why));
                }
                c.held_back = Some(HeldBack { index, error });
                let said = why.to_string();
                self.log.job(Level::Warn, "worker::optical::read", &h.job, Some(run), format!("{said}; it is kept and sent again once the reader has ended"));
                Ok(())
            }
            Err(Unsent::Cancelled) => Err(PassEnd::PassCancelled),
            Ok(()) => Ok(()),
        }
    }

    /// Take file `index` in from `path`, or, when an earlier read's is kept,
    /// compare the two.
    async fn take(&self, h: &HeldJob, index: usize, path: String, c: &mut Copying<'_>) -> Result<(), PassEnd> {
        if self.against_kept(h, index, &path, c).await? {
            return Ok(());
        }
        let Some(reading) = c.reading.as_ref() else { return Err(PassEnd::PassWorkerError) };
        match reading.take_in(index as u32, &c.tree, path, c.files[index].length, &h.cancel).await {
            Ok(mut file) => {
                file.damage = c.damage(index as u32);
                c.taken.insert(index as u32, file);
                Ok(())
            }
            Err(NotRead::File(fault)) => Err(c.file_fault(index, fault)),
            Err(NotRead::Pass(end, why)) => {
                c.why = why;
                Err(end)
            }
        }
    }

    /// Send file `index`, taken in, unless the core accepted it earlier in
    /// this pass.
    async fn send_taken(&self, h: &HeldJob, run: u32, index: usize, c: &mut Copying<'_>, report: &mut PassReport) -> Result<(), Unsent> {
        let key = index as u32;
        let (Some(reading), Some(file)) = (c.reading.as_mut(), c.taken.get(&key)) else { return Ok(()) };
        if reading.accepted().contains_key(&key) || reading.waits(key, file.damage) {
            return Ok(());
        }
        let _turn = tokio::select! {
            _ = h.cancel.cancelled() => return Err(Unsent::Cancelled),
            turn = self.turn_to_send(h, run, &c.turns, key) => turn,
        };
        self.send_kept(h, Target::Disc { run, index: key }, key, file, c.kind, reading).await?;
        c.uploaded[index] = true;
        report.reader = Some(c.kind);
        Ok(())
    }

    /// The reader ended with every listed file as it must be: take in the
    /// rest, keep the read, look at a DVD's sectors, then send what the core
    /// has not accepted.
    async fn finish_kept(
        &self,
        h: &HeldJob,
        run: u32,
        hashes_unverified: bool,
        rest: impl Iterator<Item = (usize, String)>,
        c: &mut Copying<'_>,
        report: &mut PassReport,
    ) -> PassEnd {
        for (index, path) in rest {
            if let Err(end) = self.take(h, index, path, c).await {
                return end;
            }
        }
        if let Err(end) = self.take_newer(h, c).await {
            return end;
        }
        let mut files = std::mem::take(&mut c.taken);
        for (index, file) in &mut files {
            (file.damage, file.hashes_unverified) = (c.damage(*index), hashes_unverified);
        }
        c.taken = files.clone();
        let kind = c.kind;
        let confirmed = c.confirmed(hashes_unverified);
        let Some(reading) = c.reading.as_mut() else { return PassEnd::PassWorkerError };
        for (index, compared) in confirmed {
            reading.compared(index, compared);
        }
        if c.dvd.is_some() {
            reading.unwalk();
        }
        if let Err(ended) = reading.keep(kind, files).await {
            return c.unkept(ended);
        }
        if let Some(navigation) = c.dvd.clone() {
            let looked = self.walk_kept(h, run, &navigation, c.files, reading).await;
            if c.vouch_first && looked.is_ok() && reading.evidence().is_some_and(|e| e.failed()) {
                c.taken.clear();
                let (end, why) = checks_failed();
                return c.fail(end, why);
            }
            match looked {
                Ok(None) => {}
                Ok(Some(why)) => {
                    // They are kept as they are, for the one more read.
                    c.taken.clear();
                    return c.fail(PassEnd::PassDiscUnreadable, why);
                }
                Err(ended) => return c.unkept(ended),
            }
            // With what was found of them, and those an earlier read left.
            c.taken = reading.files().into_iter().collect();
        }
        c.vouch_first = false;
        for index in c.order() {
            match self.send_taken(h, run, index, c, report).await {
                Ok(()) => {}
                Err(Unsent::Cancelled) => return PassEnd::PassCancelled,
                Err(Unsent::Failed(error)) => return c.fail(PassEnd::PassUploadFailed, Why::Upload { index: index as u32, error }),
            }
        }
        c.held_back = None;
        report.unreadable = c.reading.as_ref().map(|r| unreadable(r)).unwrap_or_default();
        report.evidence = c.reading.as_ref().and_then(|r| r.evidence()).cloned();
        let differs = c.reading.as_ref().and_then(|r| disagreement(r));
        match judged(report, differs, Some(c.kind)) {
            Some(why) => c.fail(PassEnd::PassDiscUnreadable, why),
            None => PassEnd::PassDone,
        }
    }

    /// The reader read the disc once more after a failed check: its other bytes
    /// take the place of those the check found bad.
    async fn take_newer(&self, h: &HeldJob, c: &mut Copying<'_>) -> Result<(), PassEnd> {
        let newer = std::mem::take(&mut c.newer);
        let Some(reading) = c.reading.as_mut().filter(|r| r.doubted()) else { return Ok(()) };
        // Noted first: whatever comes next, the disc is not read a third time
        // for it.
        reading.read_again(if newer.is_empty() { Reread::Same } else { Reread::Replaced });
        if let Err(ended) = reading.forget(newer.keys().copied().collect()).await {
            return Err(c.unkept(ended));
        }
        for (index, path) in newer {
            c.compared.remove(&index);
            self.take(h, index as usize, path, c).await?;
        }
        Ok(())
    }

    /// Upload listed file `index` from `path`, its name in the reader's
    /// tree, and remove it once Scryer has accepted it.
    async fn upload_file(&self, h: &HeldJob, run: u32, index: usize, path: String, c: &mut Copying<'_>, report: &mut PassReport) -> Result<(), PassEnd> {
        if h.cancel.is_cancelled() {
            return Err(PassEnd::PassCancelled);
        }
        let file = &c.files[index];
        let (tree, name) = (c.tree.clone(), path.clone());
        let opened = tokio::task::spawn_blocking(move || in_tree::open(&tree, &name)).await.map_err(|_| PassEnd::PassWorkerError)?;
        let opened = match opened {
            Ok((opened, length)) if length == file.length => opened,
            Ok((_, length)) => return Err(c.file_fault(index, Fault::Length(length))),
            Err(e) => return Err(c.file_fault(index, Fault::Unopened(e.kind()))),
        };
        let target = Target::Disc { run, index: index as u32 };
        tokio::select! {
            _ = h.cancel.cancelled() => return Err(PassEnd::PassCancelled),
            result = self.links.upload_open(&h.job, target, opened, file.length, &h.cancel, self.cfg.timeouts.pass_stall) => {
                if let Err(error) = result {
                    if h.cancel.is_cancelled() {
                        return Err(PassEnd::PassCancelled);
                    }
                    return Err(c.fail(PassEnd::PassUploadFailed, Why::Upload { index: index as u32, error }));
                }
            }
        }
        // The receiver has accepted the file even if local cleanup fails.
        c.uploaded[index] = true;
        c.removed += file.length;
        report.reader = Some(c.kind);
        let tree = c.tree.clone();
        match tokio::task::spawn_blocking(move || in_tree::remove(&tree, &path)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                let path = file.path.clone();
                Err(c.fail(PassEnd::PassWorkerError, Why::Kept { index: index as u32, path, kind: e.kind() }))
            }
            Err(_) => Err(PassEnd::PassWorkerError),
        }
    }
}

/// Whether `kind`'s files wait until its read is known good while a later
/// reader could take the disc. The others' are sent as they come, and then no
/// other reader follows.
fn yields(kind: ReaderKind) -> bool {
    match kind {
        ReaderKind::DvdCss => true,
        ReaderKind::FreeMkv | ReaderKind::MakeMkv | ReaderKind::Unknown => false,
    }
}

/// How libdvdcss's read ends when the look at its sectors failed, and why.
fn checks_failed() -> (PassEnd, Why) {
    (GaveWay::ChecksFailed.end(), Why::Reader(Cause::GaveWay(GaveWay::ChecksFailed)))
}

/// What the accepted files' readers could not read of them.
pub(super) fn unreadable(reading: &Reading) -> Vec<Unreadable> {
    reading.accepted().iter().filter_map(|(&index, damage)| damage.listed().map(|bytes| Unreadable { index, bytes })).collect()
}

/// Why the read of `report`, whose files were all sent, is not done: its two
/// reads `differ`, or [`not_done`]. A done report names no unreadable file,
/// which the link refuses: that its reader cannot tell of one is then in the
/// evidence and in the file's own record.
fn judged(report: &mut PassReport, differ: Option<Why>, reader: Option<ReaderKind>) -> Option<Why> {
    let why = differ.or_else(|| not_done(report.evidence.as_ref(), &report.unreadable, reader));
    if why.is_none() {
        report.unreadable.clear();
    }
    why
}

/// Why a read whose files were all sent is not done. Where its titles were
/// looked at, that decides: one found bad is damage, and with none the read is
/// done, `evidence` saying of which titles it cannot be told. Bytes its
/// `reader` counted as missed, and the look did not clear, are damage all the
/// same. Where no title was looked at, the reader's word decides: it left
/// files damaged or, as MakeMKV, not vouched for.
fn not_done(evidence: Option<&DiscEvidence>, unreadable: &[Unreadable], reader: Option<ReaderKind>) -> Option<Why> {
    let known = unreadable.iter().filter(|u| u.bytes.is_some()).count();
    let bytes = unreadable.iter().filter_map(|u| u.bytes).fold(0, u64::saturating_add);
    let damage = Why::Damage { known, bytes, unknown: unreadable.len().saturating_sub(known) };
    match evidence.filter(|e| !e.titles.is_empty()) {
        Some(looked) => (looked.failed() || known > 0).then_some(damage),
        None if unreadable.is_empty() => None,
        None if known == 0 && reader == Some(ReaderKind::MakeMkv) => Some(Why::Unvouched { count: unreadable.len() }),
        None => Some(damage),
    }
}

/// The name each of `files`, by its listing index, has in `tree`, when
/// every one is there at its listed length, or the first that is not and
/// how many are not.
fn found(tree: &Path, files: &[(u32, DiscFile)]) -> Result<Vec<String>, AtFault> {
    let listed: Vec<&str> = files.iter().map(|(_, f)| f.path.as_str()).collect();
    let resolved = in_tree::resolve(tree, &listed);
    let faults = files.iter().zip(&resolved).map(|((index, file), found)| {
        let fault = match found.as_ref().map(|path| in_tree::open(tree, path)) {
            Ok(Ok((_, length))) => (length != file.length).then_some(Fault::Length(length)),
            Ok(Err(e)) => Some(Fault::Unopened(e.kind())),
            Err(why) => Some(Fault::NotFound(*why)),
        };
        (*index, file.path.as_str(), file.length, fault)
    });
    match AtFault::first(faults) {
        Some(at) => Err(at),
        None => Ok(resolved.into_iter().flatten().collect()),
    }
}

/// The adapter for `kind`, when it can be used for this disc.
async fn usable(inv: &Inventory, kind: ReaderKind, format: DiscFormat) -> Result<Arc<dyn ReaderAdapter>, PassEnd> {
    let adapter = inv.reader(kind).ok_or(PassEnd::PassReaderUnavailable)?;
    let checked = adapter.clone();
    // A check reads files only, never the reader.
    let state = tokio::task::spawn_blocking(move || checked.check()).await.map_err(|_| PassEnd::PassWorkerError)?;
    if !state.ready {
        return Err(match state.missing {
            ReaderMissing::Keys => PassEnd::PassReaderKeysMissing,
            ReaderMissing::Registration => PassEnd::PassReaderRegistrationRequired,
            ReaderMissing::None | ReaderMissing::Executable | ReaderMissing::Unknown => PassEnd::PassReaderUnavailable,
        });
    }
    if !adapter.reads(format) {
        return Err(PassEnd::PassReaderUnavailable);
    }
    // A reader ready without its key file still reads a DVD.
    if state.missing == ReaderMissing::Keys && format != DiscFormat::Dvd {
        return Err(PassEnd::PassReaderKeysMissing);
    }
    Ok(adapter)
}

/// The most lines of a reader's standard error logged for one copy.
const SAID_LINES: usize = 16;

/// The last [`SAID_LINES`] lines of `said` that hold anything.
pub(super) fn said_lines(said: &str) -> impl Iterator<Item = &str> {
    let lines: Vec<&str> = said.lines().map(str::trim_end).filter(|l| !l.trim().is_empty()).collect();
    let skip = lines.len().saturating_sub(SAID_LINES);
    lines.into_iter().skip(skip)
}

#[cfg(test)]
mod not_done_tests {
    use super::*;
    use scryer_transcode_link::evidence::{DescrambleTests, TitleEvidence, TitleVerdict, Undecided};

    fn looked(verdicts: &[TitleVerdict]) -> DiscEvidence {
        let titles = (1..).zip(verdicts).map(|(title, &verdict)| TitleEvidence {
            title,
            aliases: vec![],
            verdict,
            why: None,
            checks: vec![],
            expected_sectors: 10,
            walked_sectors: 10,
            bad_sectors: 0,
            faults: vec![],
            descramble: DescrambleTests::default(),
        });
        DiscEvidence { why: None, titles: titles.collect(), files: vec![], reread: None }
    }

    #[test]
    fn a_look_at_the_titles_decides_and_without_one_the_readers_word() {
        use TitleVerdict::{Damaged, Incomplete, Inconclusive, NotDescrambled, Unknown, Vouched};
        let untold = [Unreadable { index: 0, bytes: None }, Unreadable { index: 1, bytes: None }];
        let counted = [Unreadable { index: 0, bytes: Some(4096) }, Unreadable { index: 1, bytes: None }];
        let (make, free) = (Some(ReaderKind::MakeMkv), Some(ReaderKind::FreeMkv));
        // No title bad: done, whatever cannot be told.
        for verdicts in [&[Vouched, Vouched][..], &[Vouched, Inconclusive], &[Inconclusive], &[Unknown]] {
            for unreadable in [&[][..], &untold] {
                assert_eq!(not_done(Some(&looked(verdicts)), unreadable, make), None, "{verdicts:?}");
            }
            // But for bytes the reader itself missed.
            assert_eq!(not_done(Some(&looked(verdicts)), &counted, free), Some(Why::Damage { known: 1, bytes: 4096, unknown: 1 }), "{verdicts:?}");
        }
        // One bad: damage, never only not vouched for.
        for bad in [Damaged, NotDescrambled, Incomplete] {
            let evidence = looked(&[Vouched, Inconclusive, bad]);
            assert_eq!(not_done(Some(&evidence), &counted, make), Some(Why::Damage { known: 1, bytes: 4096, unknown: 1 }), "{bad:?}");
            assert_eq!(not_done(Some(&evidence), &untold, make), Some(Why::Damage { known: 0, bytes: 0, unknown: 2 }), "{bad:?}");
        }
        // Nobody looked, or nothing could be looked at.
        for evidence in [None, Some(DiscEvidence::nothing(Undecided::NavigationUnread))] {
            assert_eq!(not_done(evidence.as_ref(), &untold, make), Some(Why::Unvouched { count: 2 }));
            assert_eq!(not_done(evidence.as_ref(), &untold, free), Some(Why::Damage { known: 0, bytes: 0, unknown: 2 }));
            assert_eq!(not_done(evidence.as_ref(), &counted, make), Some(Why::Damage { known: 1, bytes: 4096, unknown: 1 }));
            assert_eq!(not_done(evidence.as_ref(), &[], make), None);
        }
    }
}

#[cfg(test)]
mod said_tests {
    use super::*;

    #[test]
    fn the_last_lines_a_reader_wrote_are_logged() {
        assert_eq!(said_lines("").count(), 0);
        assert_eq!(said_lines("\n  \nlibfreemkv: E5000: 22 (IoError)\r\n").collect::<Vec<_>>(), ["libfreemkv: E5000: 22 (IoError)"]);
        let many: String = (0..40).map(|n| format!("line {n}\n")).collect();
        let kept: Vec<_> = said_lines(&many).collect();
        assert_eq!((kept.len(), kept[0], kept[SAID_LINES - 1]), (SAID_LINES, "line 24", "line 39"));
    }
}
