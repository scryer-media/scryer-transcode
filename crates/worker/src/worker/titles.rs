//! The disc title passes: MakeMKV's scan of the disc's titles
//! (`disc_title_scan`), and the read of chosen titles, each as one MKV
//! remux (`disc_title_read`). Only MakeMKV reads titles, and there is no
//! fallback to another reader.
//!
//! A title read scans first, then maps each request to the one MakeMKV
//! title from its source that plays exactly its clips
//! ([`titles::map`]); a request that maps to none is not read. Each mapped
//! title is read alone into its own fresh folder in the run folder, and
//! only the MKV the scan named for it goes up, opened there without
//! following a link; anything else MakeMKV writes stays in scratch and
//! goes with the folder. A title larger than its request's `max_bytes`,
//! by MakeMKV's estimate or as written, is not sent.
//!
//! MakeMKV says nothing of where on the disc a read went wrong, so every
//! title sent is listed unreadable in an unknown range, as a MakeMKV
//! backup's files are: Scryer holds it until someone looks.
//!
//! When the core takes chunks of a title before its size is known, its whole
//! chunks go up while MakeMKV still writes it ([`super::ahead`]). They say
//! nothing of the title: one that then is too large or fails is not sent, and
//! what the core has of it is a file nobody finished.
//!
//! With a pass whose read is kept ([`super::reading`]), the titles kept go up
//! first; nothing is scanned when that was all of them, and only the others
//! are read. A title is kept from the moment its MKV is whole until the core
//! has accepted it, so there is never more than one read and not yet sent.
//!
//! A pass that ends other than done leaves one line in the log and in the
//! report's detail saying why, and the same as typed causes on the attempt
//! and on each title not sent ([`super::why`]).
use super::*;
use scryer_transcode_command::{ReaderKind, TitleRead};
use scryer_transcode_link::messages::{ReaderAttempt, Unreadable};
use scryer_transcode_link::titles::{self, TitleOutcome, TitleResult};
use scryer_transcode_optical::Unread;
use scryer_transcode_optical::reader::titles::{Scan, TitleEnd, TitleReader};
use scryer_transcode_optical::reader::{DriveTarget, PRE_COPY_STALL, ReaderEvent, events};

use super::ahead::{Ahead, Ring};
use super::in_tree;
use super::kept::{Damage, KeptFile};
use super::reading::{KeptUnsent, NotRead, Reading, Unsent as NotSent};
use super::why::{Fault, Read, Unsent, Why, reader_line};

/// The scan's folder within the run folder.
const SCAN: &str = "scan";
/// The log target of what these passes say.
const LOG: &str = "worker::optical::titles";

/// A pass's reader, the disc it reads and the disc's job source.
struct Prepared {
    inv: Inventory,
    source: DriveSource,
    target: DriveTarget,
    reader: Arc<dyn TitleReader>,
}

/// Progress across a title read: bytes of titles already ended, and all
/// requested, both counted by their `max_bytes`.
#[derive(Default)]
struct Progress {
    before: u64,
    total: u64,
    /// The most bytes MakeMKV said it had read, of `total`.
    read: u64,
    /// The last request MakeMKV reads a title for, by its index: it has
    /// ended for the pass when that title's read has.
    last: Option<u32>,
}

/// The bytes read of all `total` requested, with `before` of titles already
/// ended and `done` of the one being read.
fn read_of_all(before: u64, done: u64, total: u64) -> u64 {
    before.saturating_add(done).min(total)
}

impl Worker {
    /// A `disc_title_scan` pass: MakeMKV's scan, sent in the report.
    pub(super) async fn scan_titles(self: &Arc<Self>, h: &HeldJob, run: u32, dir: &Path, report: &mut PassReport) -> PassEnd {
        let p = match self.prepare_titles(h, run, report).await {
            Ok(p) => p,
            Err(end) => return end,
        };
        let kind = p.reader.kind();
        let mut why = None;
        let end = match self.scan(h, run, &p, dir, &mut why).await {
            Ok(scan) => {
                report.title_scan = Some(scan.report);
                report.reader = Some(kind);
                PassEnd::PassDone
            }
            Err(end) => end,
        };
        let end = self.disc_explains(h, &p.inv, &p.source, end, &mut why).await;
        let cause = why.as_ref().filter(|_| end != PassEnd::PassDone).map(Why::cause);
        report.tried.push(ReaderAttempt::new(kind, end).because(cause));
        if end != PassEnd::PassDone {
            self.log_why(h, run, LOG, Level::Warn, reader_line(kind, end, why.as_ref(), None), report);
            report.reader = None;
            report.title_scan = None;
        }
        end
    }

    /// A `disc_title_read` pass: the scan, then each requested title that
    /// maps to one of MakeMKV's, in request order.
    pub(super) async fn read_titles(
        self: &Arc<Self>,
        h: &HeldJob,
        run: u32,
        read: &TitleRead,
        dir: &Path,
        reading: &mut Option<Reading>,
        report: &mut PassReport,
    ) -> PassEnd {
        let mut kept = BTreeMap::new();
        if let Some(reading) = reading.as_mut() {
            let sent = self.send_kept_first(h, |index| Target::Title { run, index }, reading, report).await;
            kept.extend(reading.files().into_iter().filter(|(index, _)| reading.accepted().contains_key(index)));
            let end = match sent {
                Err((end, failed)) => {
                    let why = failed.map(|failed| match failed {
                        KeptUnsent::Upload(_, error) => Why::MkvUpload(error),
                        KeptUnsent::Folder(why) => why,
                    });
                    if let Some(why) = why {
                        self.ended_without_reader(h, run, LOG, end, why, report);
                    }
                    Some(end)
                }
                Ok(()) if reading.complete() => {
                    let why = Why::Unvouched { count: kept.len() };
                    self.ended_without_reader(h, run, LOG, PassEnd::PassDiscUnreadable, why, report);
                    Some(PassEnd::PassDiscUnreadable)
                }
                Ok(()) => None,
            };
            if let Some(end) = end {
                list_kept(read, &kept, report);
                return end;
            }
        }
        let p = match self.prepare_titles(h, run, report).await {
            Ok(p) => p,
            Err(end) => {
                list_kept(read, &kept, report);
                return end;
            }
        };
        let kind = p.reader.kind();
        let mut why = None;
        let mut progress = Progress { total: read.titles.iter().map(|t| t.max_bytes).fold(0, u64::saturating_add), ..Progress::default() };
        let mut unsent = None;
        let end = match self.scan(h, run, &p, dir, &mut why).await {
            Ok(scan) => self.read_mapped(h, run, read, &p, &scan, dir, &kept, reading, &mut progress, &mut unsent, report).await,
            Err(end) => {
                list_kept(read, &kept, report);
                end
            }
        };
        let end = self.disc_explains(h, &p.inv, &p.source, end, &mut why).await;
        let mut cause = None;
        if end != PassEnd::PassDone {
            // What ended the pass before or after its titles, else the
            // titles not sent, else what was sent and cannot be vouched for.
            cause = why.as_ref().map(Why::cause).or_else(|| unsent.as_ref().map(|u| u.cause(read.titles.len())));
            if why.is_none() && end == PassEnd::PassDiscUnreadable {
                why = Some(Why::Unvouched { count: report.unreadable.len() });
            }
            cause = cause.or_else(|| why.as_ref().map(Why::cause));
            let mut line = reader_line(kind, end, why.as_ref(), Some(Read { done: progress.read, of: progress.total }));
            if let Some(unsent) = &unsent {
                line.push_str(&format!("; {}", unsent.line(read.titles.len())));
            }
            let level = why.as_ref().map_or(Level::Warn, Why::level);
            self.log_why(h, run, LOG, level, line, report);
        }
        let mut attempt = ReaderAttempt::new(kind, end).because(cause);
        // With a title it was asked to read; else it only scanned the disc.
        if progress.last.is_some() {
            attempt = attempt.having_read(progress.read, progress.total);
        }
        report.tried.push(attempt);
        end
    }

    /// The disc is the job's by generation and fingerprint, it is one the
    /// title reader reads, and that reader is here.
    async fn prepare_titles(&self, h: &HeldJob, run: u32, report: &mut PassReport) -> Result<Prepared, PassEnd> {
        let JobSource::Drive(source) = &h.source else { return Err(PassEnd::PassRefused) };
        let inv = self.inventory.clone().ok_or(PassEnd::PassReaderUnavailable)?;
        let (checked, held) = (inv.clone(), source.clone());
        let steps = Arc::new(AtomicU64::new(0));
        let (counted, noted) = (steps.clone(), self.navigation_noted(h, run, LOG));
        let work = Work::blocking(move |stop| {
            let looked = || {
                counted.fetch_add(1, Ordering::Relaxed);
                stop.is_cancelled()
            };
            checked.prepare_titles(&held, looked, noted)
        });
        let (target, format) = self
            .supervise_work(h, "the drive's check before its title read", work, &CancellationToken::new(), None, || [steps.load(Ordering::Relaxed), 0])
            .await
            .map_err(Unread::from)
            .flatten()
            .map_err(|unread| {
                let end = unread.end;
                self.ended_without_reader(h, run, LOG, end, Why::DriveCheck(unread), report);
                end
            })?;
        let reader = inv.title_reader().filter(|r| r.reads(format));
        let Some(reader) = reader else {
            // A DVD, a disc of unknown format, or no MakeMKV: never another
            // reader instead.
            let (kind, end, why) = (ReaderKind::MakeMkv, PassEnd::PassReaderUnavailable, Why::NotStarted);
            self.log_why(h, run, LOG, Level::Warn, reader_line(kind, end, Some(&why), None), report);
            report.tried.push(ReaderAttempt::new(kind, end).because(Some(why.cause())));
            return Err(end);
        };
        Ok(Prepared { inv, source: source.clone(), target, reader })
    }

    /// A disc taken out or swapped explains any end but the worker's own.
    pub(super) async fn disc_explains(&self, h: &HeldJob, inv: &Inventory, source: &DriveSource, end: PassEnd, why: &mut Option<Why>) -> PassEnd {
        if matches!(end, PassEnd::PassCancelled | PassEnd::PassUploadFailed | PassEnd::PassWorkerError | PassEnd::PassStopTimedOut) {
            return end;
        }
        match self.same_disc(h, inv, source).await {
            Ok(Ok(())) => end,
            Ok(Err(disc)) => {
                *why = Some(Why::Disc { before: end });
                disc
            }
            Err(stopped) => stopped,
        }
    }

    /// Whether the disc of `source` is still in its drive, or how a pass
    /// ends that finds it is not. The look is supervised as the pass's other
    /// work is, since a drive may never answer: `Err` is how the pass ends
    /// then, and a look that lingers keeps the drive held until it is over.
    pub(super) async fn same_disc(&self, h: &HeldJob, inv: &Inventory, source: &DriveSource) -> Result<Result<(), PassEnd>, PassEnd> {
        let (inv, source) = (inv.clone(), source.clone());
        let work = Work::blocking(move |_| inv.check_disc(&source));
        self.supervise_work(h, "the look whether the disc is still in the drive", work, &CancellationToken::new(), None, || [0, 0]).await
    }

    /// MakeMKV's scan into a fresh folder of the run folder, supervised.
    async fn scan(&self, h: &HeldJob, run: u32, p: &Prepared, dir: &Path, why: &mut Option<Why>) -> Result<Scan, PassEnd> {
        let work_dir = fresh(dir.join(SCAN), why).await?;
        let (events, mut received) = events();
        let (reader, target) = (p.reader.clone(), p.target.clone());
        let work = Work::task(move |stop| reader.scan(&target, &work_dir, events, stop));
        let preparing = Arc::new(AtomicU64::new(0));
        let counted = preparing.clone();
        let abort = CancellationToken::new();
        let supervised = self.supervise_work(h, "the title scan", work, &abort, Some(PRE_COPY_STALL), move || [0, counted.load(Ordering::Relaxed)]);
        tokio::pin!(supervised);
        let scanned = loop {
            tokio::select! {
                scanned = &mut supervised => break scanned?,
                Some(event) = received.recv() => match event {
                    ReaderEvent::Preparing => { preparing.fetch_add(1, Ordering::Relaxed); }
                    // A scan copies nothing.
                    ReaderEvent::Progress { .. } | ReaderEvent::FileDone { .. } | ReaderEvent::Suspect(_) => {}
                },
            }
        };
        self.log_reader(h, run, scanned.result.is_ok(), &scanned.said);
        *why = scanned.cause.map(Why::Reader);
        scanned.result
    }

    /// Each request in order: mapped, then read and sent, or why not. The
    /// pass's end is the worst title's, or the pass-wide end that stopped
    /// it, every title after it skipped.
    #[allow(clippy::too_many_arguments)]
    async fn read_mapped(
        &self,
        h: &HeldJob,
        run: u32,
        read: &TitleRead,
        p: &Prepared,
        scan: &Scan,
        dir: &Path,
        kept: &BTreeMap<u32, KeptFile>,
        reading: &mut Option<Reading>,
        progress: &mut Progress,
        unsent: &mut Option<Unsent>,
        report: &mut PassReport,
    ) -> PassEnd {
        let mapped = titles::map(&read.titles, &scan.report.titles);
        let estimates: BTreeMap<u32, Option<u64>> = scan.report.titles.iter().map(|t| (t.index, t.bytes)).collect();
        // The scan's estimate of a title, when that is past what was asked for.
        let too_large = |title: u32, max_bytes: u64| estimates.get(&title).copied().flatten().filter(|bytes| *bytes > max_bytes);
        progress.last = read
            .titles
            .iter()
            .zip(&mapped)
            .zip(0..)
            .filter(|((request, mapping), index)| {
                !kept.contains_key(index) && mapping.as_ref().is_ok_and(|title| too_large(*title, request.max_bytes).is_none())
            })
            .map(|(_, index)| index)
            .last();
        if progress.last.is_some() {
            let _ = h.reader.begin(run, p.reader.kind(), progress.total);
        }
        let mut stopped: Option<PassEnd> = None;
        for (index, (request, mapping)) in read.titles.iter().zip(mapped).enumerate() {
            let index = index as u32;
            if let Some(file) = kept.get(&index) {
                progress.before = progress.before.saturating_add(request.max_bytes);
                report.titles.push(kept_title(index, file));
                continue;
            }
            let mut result = TitleResult { index, outcome: TitleOutcome::Skipped, unmapped: None, bytes: None, makemkv_title: None, cause: None };
            let mut told = None;
            if stopped.is_none() {
                match mapping {
                    Err(why) => {
                        result.outcome = TitleOutcome::NotMapped;
                        result.unmapped = Some(why);
                        told = Some(Why::Unmapped(why));
                    }
                    Ok(title) => {
                        result.makemkv_title = Some(title);
                        if let Some(bytes) = too_large(title, request.max_bytes) {
                            result.outcome = TitleOutcome::TooLarge;
                            told = Some(Why::TooLarge { bytes, max: request.max_bytes, estimate: true });
                        } else {
                            match self.read_one(h, run, p, scan, title, index, request.max_bytes, dir, reading, progress, &mut told, report).await {
                                Ok(Ok(bytes)) => {
                                    result.outcome = TitleOutcome::Done;
                                    result.bytes = Some(bytes);
                                }
                                Ok(Err(outcome)) => result.outcome = outcome,
                                Err(end) => {
                                    // No title after it is read. One that did
                                    // not stop in time may still run.
                                    if !matches!(end, PassEnd::PassCancelled | PassEnd::PassStopTimedOut) {
                                        h.reader.finished(None);
                                    }
                                    stopped = Some(end);
                                }
                            }
                        }
                    }
                }
            }
            progress.before = progress.before.saturating_add(request.max_bytes);
            if result.outcome != TitleOutcome::Done {
                result.cause = told.as_ref().map(Why::cause);
                Unsent::add(unsent, index, result.outcome, told);
            }
            report.titles.push(result);
        }
        // Every title sent is held, however the pass ended.
        list_unreadable(report);
        stopped.unwrap_or_else(|| title_pass_end(&report.titles))
    }

    /// One title from a fresh folder to its MKV sent, or this title's
    /// outcome; `Err` ends the pass.
    #[allow(clippy::too_many_arguments)]
    async fn read_one(
        &self,
        h: &HeldJob,
        run: u32,
        p: &Prepared,
        scan: &Scan,
        title: u32,
        index: u32,
        max_bytes: u64,
        dir: &Path,
        reading: &mut Option<Reading>,
        progress: &mut Progress,
        why: &mut Option<Why>,
        report: &mut PassReport,
    ) -> Result<Result<u64, TitleOutcome>, PassEnd> {
        if h.cancel.is_cancelled() {
            return Err(PassEnd::PassCancelled);
        }
        // Room for the largest MKV this title may be, above the floor.
        if let Err((end, short)) = self.room(max_bytes.saturating_add(self.cfg.scratch_floor_bytes)).await {
            *why = short;
            return Err(end);
        }
        let into = fresh(dir.join(format!("t{index}")), why).await?;
        let sent = self.read_into(h, run, p, scan, title, index, max_bytes, &into, reading.as_mut(), progress, why, report).await;
        // What MakeMKV wrote beside the MKV, and the MKV once sent or
        // refused, go with the title's folder.
        let gone = into.clone();
        match tokio::task::spawn_blocking(move || std::fs::remove_dir_all(gone)).await {
            Ok(Ok(())) => sent,
            Ok(Err(e)) => {
                if sent.is_ok() {
                    *why = Some(Why::Folder(e.kind()));
                }
                sent.and(Err(PassEnd::PassWorkerError))
            }
            Err(_) => sent.and(Err(PassEnd::PassWorkerError)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn read_into(
        &self,
        h: &HeldJob,
        run: u32,
        p: &Prepared,
        scan: &Scan,
        title: u32,
        index: u32,
        max_bytes: u64,
        into: &Path,
        reading: Option<&mut Reading>,
        progress: &mut Progress,
        why: &mut Option<Why>,
        report: &mut PassReport,
    ) -> Result<Result<u64, TitleOutcome>, PassEnd> {
        let (events, mut received) = events();
        let ahead = reading.as_ref().filter(|r| r.sends_open()).and_then(|r| {
            let name = scan.names.get(&title)?.clone();
            Some((Ahead::of_title(index, name, max_bytes, into.to_path_buf(), r.ahead()), Ring::Events(received.activity())))
        });
        let (reader, target, scan, folder) = (p.reader.clone(), p.target.clone(), scan.clone(), into.to_path_buf());
        let ends = (progress.last == Some(index)).then(|| (h.reader.clone(), received.newest()));
        let (before, total) = (progress.before, progress.total);
        let work = Work::task(move |stop| {
            let read = reader.read(&target, &scan, title, &folder, max_bytes, events, stop);
            async move {
                let copy = read.await;
                if let Some((reader, newest)) = ends {
                    reader.finished(newest.progress().map(|(done, _)| (read_of_all(before, done, total), total)));
                }
                copy
            }
        });
        let (done, preparing) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let (d, w) = (done.clone(), preparing.clone());
        let abort = CancellationToken::new();
        let supervised =
            self.supervise_work(h, "the title read", work, &abort, Some(PRE_COPY_STALL), move || [d.load(Ordering::Relaxed), w.load(Ordering::Relaxed)]);
        tokio::pin!(supervised);
        let copy = {
            let streamed = async {
                match ahead {
                    Some((ahead, ring)) => self.send_ahead(h, run, ahead, ring).await,
                    None => std::future::pending().await,
                }
            };
            tokio::pin!(streamed);
            // Sending ahead never ends by itself. Dropped with the reader's
            // end, wherever it is, it leaves the core chunks of a title that
            // is still to be finished.
            loop {
                tokio::select! {
                    copy = &mut supervised => break copy?,
                    Some(event) = received.recv() => self.on_title_event(h, event, &done, &preparing, progress),
                    never = &mut streamed => match never {},
                }
            }
        };
        while let Some(event) = received.try_recv() {
            self.on_title_event(h, event, &done, &preparing, progress);
        }
        report.hashes_unverified |= copy.hashes_unverified;
        *why = copy.cause.map(Why::Reader);
        let (path, bytes) = match copy.end {
            TitleEnd::Written { path, bytes } => (path, bytes),
            TitleEnd::Title(outcome) => {
                self.log_reader(h, run, false, &copy.said);
                return Ok(Err(outcome));
            }
            TitleEnd::Pass(end) => {
                self.log_reader(h, run, false, &copy.said);
                return Err(end);
            }
        };
        self.log_reader(h, run, true, &copy.said);
        if bytes > max_bytes {
            *why = Some(Why::TooLarge { bytes, max: max_bytes, estimate: false });
            return Ok(Err(TitleOutcome::TooLarge));
        }
        // Only the MKV the scan named, opened from the title's own folder.
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            *why = Some(Why::Mkv(Fault::Unnamed));
            return Ok(Err(TitleOutcome::Failed));
        };
        if let Some(reading) = reading {
            let taken = reading.take_in(index, into, name, bytes, &h.cancel).await;
            let mut file = match taken {
                Ok(file) => file,
                Err(NotRead::File(fault)) => {
                    *why = Some(Why::Mkv(fault));
                    return Ok(Err(TitleOutcome::Failed));
                }
                Err(NotRead::Pass(end, short)) => {
                    *why = short;
                    return Err(end);
                }
            };
            (file.damage, file.hashes_unverified, file.title) = (Damage::Unplaced, copy.hashes_unverified, Some(title));
            report.peak_scratch_bytes = report.peak_scratch_bytes.max(bytes);
            if let Err((end, failed)) = reading.keep(p.reader.kind(), BTreeMap::from([(index, file.clone())])).await {
                *why = failed;
                return Err(end);
            }
            return match self.send_kept(h, Target::Title { run, index }, index, &file, p.reader.kind(), reading).await {
                Ok(()) => {
                    report.reader = Some(p.reader.kind());
                    Ok(Ok(bytes))
                }
                Err(NotSent::Cancelled) => Err(PassEnd::PassCancelled),
                Err(NotSent::Failed(error)) => {
                    *why = Some(Why::MkvUpload(error));
                    Err(PassEnd::PassUploadFailed)
                }
            };
        }
        let folder = into.to_path_buf();
        let opened = tokio::task::spawn_blocking(move || in_tree::open(&folder, &name)).await.map_err(|_| PassEnd::PassWorkerError)?;
        let (opened, length) = match opened {
            Ok((opened, length)) if length == bytes => (opened, length),
            other => {
                *why = Some(Why::Mkv(match other {
                    Ok((_, length)) => Fault::Length(length),
                    Err(e) => Fault::Unopened(e.kind()),
                }));
                return Ok(Err(TitleOutcome::Failed));
            }
        };
        report.peak_scratch_bytes = report.peak_scratch_bytes.max(length);
        let target = Target::Title { run, index };
        tokio::select! {
            _ = h.cancel.cancelled() => return Err(PassEnd::PassCancelled),
            result = self.links.upload_open(&h.job, target, opened, length, &h.cancel, self.cfg.timeouts.pass_stall) => {
                if let Err(error) = result {
                    if h.cancel.is_cancelled() {
                        return Err(PassEnd::PassCancelled);
                    }
                    *why = Some(Why::MkvUpload(error));
                    return Err(PassEnd::PassUploadFailed);
                }
            }
        }
        report.reader = Some(p.reader.kind());
        Ok(Ok(length))
    }

    fn on_title_event(&self, h: &HeldJob, event: ReaderEvent, done: &AtomicU64, preparing: &AtomicU64, progress: &mut Progress) {
        match event {
            ReaderEvent::Preparing => {
                if done.load(Ordering::Relaxed) == 0 {
                    preparing.fetch_add(1, Ordering::Relaxed);
                }
            }
            ReaderEvent::Progress { bytes_done, .. } => {
                done.fetch_max(bytes_done, Ordering::Relaxed);
                let read = read_of_all(progress.before, bytes_done, progress.total);
                progress.read = progress.read.max(read);
                h.reader.read(read, progress.total);
            }
            // A title read reports no files, and a title that fails is not kept.
            ReaderEvent::FileDone { .. } | ReaderEvent::Suspect(_) => {}
        }
    }

    /// Log what MakeMKV wrote to standard error, for people.
    fn log_reader(&self, h: &HeldJob, run: u32, ok: bool, said: &str) {
        let level = if ok { Level::Info } else { Level::Warn };
        for line in super::read::said_lines(said) {
            self.log.job(level, LOG, &h.job, Some(run), line);
        }
    }
}

/// The result of a title sent from what was kept.
fn kept_title(index: u32, file: &KeptFile) -> TitleResult {
    TitleResult { index, outcome: TitleOutcome::Done, unmapped: None, bytes: Some(file.size), makemkv_title: file.title, cause: None }
}

/// The results of a pass that ended before it read a title: those sent from
/// what was kept, and every other skipped. None when none was sent.
fn list_kept(read: &TitleRead, kept: &BTreeMap<u32, KeptFile>, report: &mut PassReport) {
    if kept.is_empty() {
        return;
    }
    let skipped = |index| TitleResult { index, outcome: TitleOutcome::Skipped, unmapped: None, bytes: None, makemkv_title: None, cause: None };
    report.titles = (0..read.titles.len() as u32).map(|index| kept.get(&index).map_or_else(|| skipped(index), |file| kept_title(index, file))).collect();
    list_unreadable(report);
}

/// MakeMKV places no damage: every title sent is listed.
fn list_unreadable(report: &mut PassReport) {
    report.unreadable = report.titles.iter().filter(|t| t.outcome == TitleOutcome::Done).map(|t| Unreadable { index: t.index, bytes: None }).collect();
}

/// A fresh private folder: an earlier one of the same name is removed.
async fn fresh(folder: PathBuf, why: &mut Option<Why>) -> Result<PathBuf, PassEnd> {
    let made = folder.clone();
    let cleared = tokio::task::spawn_blocking(move || {
        match std::fs::remove_dir_all(&made) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        private_dir(&made)
    });
    match cleared.await {
        Ok(Ok(())) => Ok(folder),
        Ok(Err(e)) => {
            *why = Some(Why::Folder(e.kind()));
            Err(PassEnd::PassScratchLow)
        }
        Err(_) => Err(PassEnd::PassWorkerError),
    }
}

/// A title read's end from its titles: the worst outcome's, or, with every
/// title sent, unreadable in an unknown range.
fn title_pass_end(results: &[TitleResult]) -> PassEnd {
    let rank = |o: TitleOutcome| match o {
        TitleOutcome::ReadError => 5,
        TitleOutcome::HashMismatch => 4,
        TitleOutcome::TooLarge => 3,
        TitleOutcome::NotMapped => 2,
        TitleOutcome::Failed | TitleOutcome::Skipped | TitleOutcome::Unknown => 1,
        TitleOutcome::Done => 0,
    };
    match results.iter().map(|r| r.outcome).max_by_key(|o| rank(*o)) {
        Some(TitleOutcome::ReadError) => PassEnd::PassReaderReadError,
        Some(TitleOutcome::HashMismatch) => PassEnd::PassReaderHashMismatch,
        Some(TitleOutcome::TooLarge) => PassEnd::PassTitleTooLarge,
        Some(TitleOutcome::NotMapped) => PassEnd::PassTitleNotMapped,
        Some(TitleOutcome::Failed | TitleOutcome::Skipped | TitleOutcome::Unknown) => PassEnd::PassReaderFailed,
        // Every title sent: MakeMKV names no damaged range.
        Some(TitleOutcome::Done) => PassEnd::PassDiscUnreadable,
        None => PassEnd::PassRefused,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(index: u32, outcome: TitleOutcome) -> TitleResult {
        TitleResult { index, outcome, unmapped: None, bytes: None, makemkv_title: None, cause: None }
    }

    #[test]
    fn a_title_read_ends_by_its_worst_title() {
        use TitleOutcome::*;
        let end = |outcomes: &[TitleOutcome]| title_pass_end(&outcomes.iter().enumerate().map(|(i, o)| result(i as u32, *o)).collect::<Vec<_>>());
        assert_eq!(end(&[Done, Done]), PassEnd::PassDiscUnreadable);
        assert_eq!(end(&[Done, Failed]), PassEnd::PassReaderFailed);
        assert_eq!(end(&[Failed, NotMapped, Done]), PassEnd::PassTitleNotMapped);
        assert_eq!(end(&[NotMapped, TooLarge]), PassEnd::PassTitleTooLarge);
        assert_eq!(end(&[TooLarge, HashMismatch]), PassEnd::PassReaderHashMismatch);
        assert_eq!(end(&[HashMismatch, ReadError, Done]), PassEnd::PassReaderReadError);
        assert_eq!(end(&[]), PassEnd::PassRefused);
    }
}
