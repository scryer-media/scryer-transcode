//! The clip range pass (`disc_range_read`,
//! [`scryer_transcode_link::clip_ranges`]): the parts of a Blu-ray's clips that
//! the chosen titles play, read by MakeMKV's library
//! ([`scryer_transcode_optical::menu_clips::ranges`]), and nothing else of the
//! disc. There is no fallback to another reader.
//!
//! Each part is a file of its own. As the fetcher tells of one that the
//! library vouches for, it is taken in and sent while the next is read; one
//! that failed is told of with its cause and leaves nothing. So the scratch
//! folder may have to hold all of them, and has room for that before the read
//! starts.
//!
//! With a pass whose read is kept ([`super::reading`]), the files kept go up
//! first and only the others are read. A large one goes up in parts while it is
//! written ([`super::ahead`]). An upload the core's connection or its
//! store failed does not end the read: the files are kept and sent once the
//! reader has ended.
//!
//! The pass gives way as every pass does: the job's cancel ends the fetcher,
//! and what was kept by then is there for the next pass of the same read.
use super::*;

use scryer_transcode_command::{MergedRange, RangeRead, ReaderKind};
use scryer_transcode_link::clip_ranges::{RangeOutcome, RangeResult};
use scryer_transcode_link::menu_clips::FETCH_ENDS_BOUND;
use scryer_transcode_link::messages::ReaderAttempt;
use scryer_transcode_optical::Unread;
use scryer_transcode_optical::menu_clips::ranges::{RANGES_FOLDER, RangeEvents, RangeFile, RangesEnd, time_for};
use scryer_transcode_optical::menu_clips::{MenuClipFetcher, Scratch};
use scryer_transcode_optical::reader::DriveTarget;

use super::ahead::{Ahead, Ring};
use super::early::Turns;
use super::in_tree;
use super::reading::{Ended as PassEnded, KeptUnsent, NotRead, Reading, Unsent};
use super::why::{Read, Why, reader_line};

/// The log target of what this pass says.
const LOG: &str = "worker::optical::ranges";
/// The one reader of this pass.
const READER: ReaderKind = ReaderKind::MakeMkv;

/// What came of the files of a read, by their numbers.
type Results = BTreeMap<u32, RangeResult>;

/// A pass's disc, and what reads it.
struct Prepared {
    inv: Inventory,
    source: DriveSource,
    fingerprint: [u8; 32],
    target: DriveTarget,
    fetcher: Arc<dyn MenuClipFetcher>,
}

/// How a pass ends whose file, or all of whose files, came to this.
fn end_of(outcome: &RangeOutcome) -> PassEnd {
    match outcome {
        RangeOutcome::VouchedByReader => PassEnd::PassDone,
        RangeOutcome::DriveReadError => PassEnd::PassReaderReadError,
        RangeOutcome::LibraryMissing | RangeOutcome::LibraryNotLoaded => PassEnd::PassReaderUnavailable,
        RangeOutcome::DiscNotOpened => PassEnd::PassReaderCannotOpen,
        RangeOutcome::NoRegistration => PassEnd::PassReaderRegistrationRequired,
        RangeOutcome::DiscChanged | RangeOutcome::NotOnDisc => PassEnd::PassDiscChanged,
        RangeOutcome::Stopped => PassEnd::PassCancelled,
        RangeOutcome::TimedOut => PassEnd::PassStalled,
        RangeOutcome::NoRoom => PassEnd::PassScratchLow,
        RangeOutcome::NotWritten => PassEnd::PassWorkerError,
        RangeOutcome::UnitNotDecrypted
        | RangeOutcome::SyncLost
        | RangeOutcome::LibraryEnded
        | RangeOutcome::HelperFailed
        | RangeOutcome::NotReached
        | RangeOutcome::Unknown(_) => PassEnd::PassReaderFailed,
    }
}

/// What ended a read that its supervision ended so.
fn stopped_by(end: PassEnd) -> RangeOutcome {
    match end {
        PassEnd::PassCancelled => RangeOutcome::Stopped,
        PassEnd::PassStalled => RangeOutcome::TimedOut,
        _ => RangeOutcome::HelperFailed,
    }
}

/// Give what ended the read to the file it was at: the first of `missing`
/// nothing was told of, unless a file was told of with it.
fn give_end(ended: &RangeOutcome, missing: &[RangeFile], results: &mut Results) {
    if missing.iter().any(|file| results.get(&file.index).is_some_and(|r| r.outcome == *ended)) {
        return;
    }
    if let Some(file) = missing.iter().find(|file| !results.contains_key(&file.index)) {
        results.insert(file.index, RangeResult::new(file.index, &file.range, ended.clone()));
    }
}

impl Worker {
    /// A `disc_range_read` pass: each part of a clip that is not kept, read,
    /// kept and sent.
    pub(super) async fn read_ranges(
        self: &Arc<Self>,
        h: &HeldJob,
        run: u32,
        read: &RangeRead,
        dir: &Path,
        reading: &mut Option<Reading>,
        report: &mut PassReport,
    ) -> PassEnd {
        let Some(files) = read.merged() else { return PassEnd::PassRefused };
        let mut results = Results::new();
        let end = self.ranges_read(h, run, read, &files, dir, reading.as_mut(), &mut results, report).await;
        let result = |(index, range)| results.remove(&index).unwrap_or_else(|| RangeResult::new(index, range, RangeOutcome::NotReached));
        report.ranges = (0..).zip(&files).map(result).collect();
        end
    }

    #[allow(clippy::too_many_arguments)]
    async fn ranges_read(
        self: &Arc<Self>,
        h: &HeldJob,
        run: u32,
        read: &RangeRead,
        files: &[MergedRange],
        dir: &Path,
        mut reading: Option<&mut Reading>,
        results: &mut Results,
        report: &mut PassReport,
    ) -> PassEnd {
        if let Some(reading) = reading.as_deref_mut() {
            let sent = self.kept_ranges_sent(h, run, reading, report).await;
            for (index, range) in (0..).zip(files).filter(|(index, _)| reading.accepted().contains_key(index)) {
                results.insert(index, RangeResult::new(index, range, RangeOutcome::VouchedByReader));
            }
            if let Err((end, why)) = sent {
                if let Some(why) = why {
                    self.ended_without_reader(h, run, LOG, end, why, report);
                }
                return end;
            }
            if reading.complete() {
                return PassEnd::PassDone;
            }
        }
        let p = match self.prepare_ranges(h, run, read, report).await {
            Ok(p) => p,
            Err(end) => return end,
        };
        let missing: Vec<RangeFile> =
            (0..).zip(files).filter(|(index, _)| !results.contains_key(index)).map(|(index, range)| RangeFile { index, range: range.clone() }).collect();
        let need = missing.iter().map(|file| file.range.length).fold(0, u64::saturating_add);
        if let Err((end, why)) = self.room(need.saturating_add(self.cfg.scratch_floor_bytes)).await {
            for file in missing.iter().filter(|_| end == PassEnd::PassScratchLow) {
                results.insert(file.index, RangeResult::new(file.index, &file.range, RangeOutcome::NoRoom));
            }
            if let Some(why) = why {
                self.ended_without_reader(h, run, LOG, end, why, report);
            }
            return end;
        }
        let total = files.iter().map(|range| range.length).fold(0, u64::saturating_add);
        let (mut end, mut why, done) = self.missing_read(h, run, &p, &missing, (total.saturating_sub(need), total), dir, reading, results, report).await;
        end = self.disc_explains(h, &p.inv, &p.source, end, &mut why).await;
        let mut attempt = ReaderAttempt::new(READER, end).having_read(done, total);
        if end != PassEnd::PassDone {
            attempt = attempt.because(why.as_ref().map(Why::cause));
            let level = why.as_ref().map_or(Level::Warn, Why::level);
            self.log_why(h, run, LOG, level, reader_line(READER, end, why.as_ref(), Some(Read { done, of: total })), report);
        }
        report.tried.push(attempt);
        end
    }

    /// Send what is kept and not accepted yet.
    async fn kept_ranges_sent(&self, h: &HeldJob, run: u32, reading: &mut Reading, report: &mut PassReport) -> Result<(), PassEnded> {
        let sent = self.send_kept_first(h, |index| Target::Disc { run, index }, reading, report).await;
        sent.map_err(|(end, failed)| {
            let why = failed.map(|failed| match failed {
                KeptUnsent::Upload(index, error) => Why::Upload { index, error },
                KeptUnsent::Folder(why) => why,
            });
            (end, why)
        })
    }

    /// The disc is the job's, it has every clip named, and MakeMKV's library
    /// is here.
    async fn prepare_ranges(&self, h: &HeldJob, run: u32, read: &RangeRead, report: &mut PassReport) -> Result<Prepared, PassEnd> {
        let JobSource::Drive(source) = &h.source else { return Err(PassEnd::PassRefused) };
        let fingerprint = source.fingerprint.ok_or(PassEnd::PassRefused)?;
        let inv = self.inventory.clone().ok_or(PassEnd::PassReaderUnavailable)?;
        let (checked, held, read) = (inv.clone(), source.clone(), read.clone());
        let steps = Arc::new(AtomicU64::new(0));
        let (counted, noted) = (steps.clone(), self.navigation_noted(h, run, LOG));
        let work = Work::blocking(move |stop| {
            let looked = || {
                counted.fetch_add(1, Ordering::Relaxed);
                stop.is_cancelled()
            };
            let target = checked.prepare_ranges(&held, &read, looked, noted)?;
            Ok((target, checked.menu_clips().is_some_and(|fetcher| fetcher.reads_ranges())))
        });
        let (target, here) = self
            .supervise_work(h, "the drive's check before its read", work, &CancellationToken::new(), None, || [steps.load(Ordering::Relaxed), 0])
            .await
            .map_err(Unread::from)
            .flatten()
            .map_err(|unread| {
                let end = unread.end;
                self.ended_without_reader(h, run, LOG, end, Why::DriveCheck(unread), report);
                end
            })?;
        let Some(fetcher) = inv.menu_clips().filter(|_| here) else {
            let (end, why) = (PassEnd::PassReaderUnavailable, Why::NotStarted);
            self.log_why(h, run, LOG, Level::Warn, reader_line(READER, end, Some(&why), None), report);
            report.tried.push(ReaderAttempt::new(READER, end).because(Some(why.cause())));
            return Err(end);
        };
        Ok(Prepared { inv, source: source.clone(), fingerprint, target, fetcher })
    }

    /// Read the `missing` files, `before` of the `total` bytes being there
    /// already: how that ended, why, and how many bytes there are then.
    #[allow(clippy::too_many_arguments)]
    async fn missing_read(
        &self,
        h: &HeldJob,
        run: u32,
        p: &Prepared,
        missing: &[RangeFile],
        (before, total): (u64, u64),
        dir: &Path,
        mut reading: Option<&mut Reading>,
        results: &mut Results,
        report: &mut PassReport,
    ) -> (PassEnd, Option<Why>, u64) {
        // The pass may not have made the run's folder yet.
        let folder = dir.to_path_buf();
        match tokio::task::spawn_blocking(move || private_dir(&folder)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return (PassEnd::PassScratchLow, Some(Why::Folder(e.kind())), before),
            Err(_) => return (PassEnd::PassWorkerError, None, before),
        }
        let need = total.saturating_sub(before);
        let (read, mut progress) = tokio::sync::watch::channel(0);
        // Room for one word of each file, so none is ever lost.
        let (files, heard) = mpsc::channel(missing.len().max(1));
        let begun = h.reader.begin(run, READER, total);
        let newest = progress.clone();
        let reached = move |bytes: u64| before.saturating_add(bytes).min(total);
        let work = {
            let (fetcher, target, fingerprint, wanted) = (p.fetcher.clone(), p.target.clone(), p.fingerprint, missing.to_vec());
            // Its room was looked at just now.
            let scratch = Scratch { dir: dir.to_path_buf(), room: need };
            let (reader, newest) = (h.reader.clone(), newest.clone());
            Work::task(move |stop| {
                let ended = fetcher.read_ranges(&target, fingerprint, wanted, scratch, RangeEvents { read, files }, stop);
                async move {
                    let ended = ended.await;
                    reader.finished_of(begun, Some((reached(*newest.borrow()), total)));
                    ended
                }
            })
        };
        // The fetcher has its own bounds, below this one.
        let quiet = Some(time_for(missing.len(), need).saturating_add(FETCH_ENDS_BOUND));
        let (abort, stop) = (CancellationToken::new(), h.cancel.child_token());
        let fetching = async {
            let end = self.supervise_work(h, "the read of the clips' parts", work, &abort, quiet, || [0, 0]).await;
            if end.is_err() {
                // It may still hold on to its channels.
                stop.cancel();
            }
            end
        };
        let telling = async {
            loop {
                tokio::select! {
                    () = stop.cancelled() => return,
                    more = progress.changed() => if more.is_err() { return },
                }
                let bytes = *progress.borrow_and_update();
                h.reader.read(reached(bytes), total);
            }
        };
        let turns = Turns::default();
        let ahead = reading.as_ref().filter(|r| !r.stays()).map(|r| {
            let files = missing.iter().map(|file| (file.index, file.range.length));
            (Ahead::of_numbered(files, dir.join(RANGES_FOLDER), turns.clone(), r.ahead()), Ring::Bytes(newest.clone()))
        });
        let streamed = async {
            match ahead {
                Some((ahead, ring)) => self.send_ahead(h, run, ahead, ring).await,
                None => std::future::pending().await,
            }
        };
        let taking = async {
            let folder = dir.join(RANGES_FOLDER);
            let taken = self.ranges_taken(h, run, p, folder, heard, &stop, &newest, &turns, reading.as_deref_mut(), results, report).await;
            if taken.is_err() {
                abort.cancel();
            }
            taken
        };
        // What is sent ahead never ends by itself, and is dropped when the
        // read has ended.
        let (fetched, (), taken) = tokio::select! {
            ended = async { tokio::join!(fetching, telling, taking) } => ended,
            never = streamed => match never {},
        };
        let done = reached(*newest.borrow());

        let (ended, supervised) = match fetched {
            Ok(RangesEnd { ended, speed, said }) => {
                let level = if ended.is_none() { Level::Info } else { Level::Warn };
                for line in super::read::said_lines(&said) {
                    self.log.job(level, LOG, &h.job, Some(run), line);
                }
                if let Some(speed) = speed {
                    self.log.job(Level::Info, LOG, &h.job, Some(run), format!("MakeMKV's library read {speed}"));
                }
                (ended, None)
            }
            // Stopped for a file that could not be kept or sent.
            Err(end) if abort.is_cancelled() => (Some(RangeOutcome::Stopped), Some(end)),
            Err(end) => (Some(stopped_by(end)), Some(end)),
        };
        if let Some(ended) = &ended {
            give_end(ended, missing, results);
        }
        let held_back = match taken {
            // A stop of the job is not the upload's doing.
            Err(_) if h.cancel.is_cancelled() => return (supervised.unwrap_or(PassEnd::PassCancelled), None, done),
            Err((end, why)) => return (end, why, done),
            Ok(held_back) => held_back,
        };
        if let Some(end) = supervised {
            return (end, None, done);
        }
        if let Some(reading) = reading.filter(|_| held_back) {
            if let Err((end, why)) = self.kept_ranges_sent(h, run, reading, report).await {
                return (end, why, done);
            }
            // One found changed on the disk before it went is not there now.
            for (index, result) in results.iter_mut().filter(|(index, r)| r.outcome.vouched() && !reading.accepted().contains_key(index)) {
                self.log.job(Level::Warn, LOG, &h.job, Some(run), format!("part {index} changed in the scratch folder before it was sent"));
                result.outcome = RangeOutcome::NotWritten;
            }
        }
        let failed: Vec<&RangeResult> = missing.iter().filter_map(|file| results.get(&file.index)).filter(|r| !r.outcome.vouched()).collect();
        let first = failed.iter().find(|r| ended.as_ref() == Some(&r.outcome)).or(failed.first());
        match first {
            Some(first) => {
                let why = Why::Ranges {
                    index: first.index,
                    outcome: first.outcome.clone(),
                    count: missing.len().saturating_sub(vouched(missing, results)),
                    of: missing.len(),
                };
                (end_of(&first.outcome), Some(why), done)
            }
            None if vouched(missing, results) == missing.len() => (PassEnd::PassDone, None, done),
            None => (PassEnd::PassReaderFailed, None, done),
        }
    }

    /// Take in and send each file the fetcher tells of, noting what came of
    /// it. Whether files wait to be sent until the reader has ended; `Err` ends
    /// the read.
    #[allow(clippy::too_many_arguments)]
    async fn ranges_taken(
        &self,
        h: &HeldJob,
        run: u32,
        p: &Prepared,
        folder: PathBuf,
        mut heard: mpsc::Receiver<RangeResult>,
        stop: &CancellationToken,
        read: &tokio::sync::watch::Receiver<u64>,
        turns: &Turns,
        mut reading: Option<&mut Reading>,
        results: &mut Results,
        report: &mut PassReport,
    ) -> Result<bool, PassEnded> {
        let (mut held_back, mut gone) = (false, 0_u64);
        loop {
            let mut result = tokio::select! {
                () = stop.cancelled() => return Ok(held_back),
                result = heard.recv() => match result {
                    Some(result) => result,
                    None => return Ok(held_back),
                },
            };
            let (index, length) = (result.index, result.length);
            report.peak_scratch_bytes = report.peak_scratch_bytes.max(read.borrow().saturating_sub(gone));
            if !result.outcome.vouched() {
                results.insert(index, result);
                continue;
            }
            // Nothing read while the disc was swapped is taken for the job's.
            let same = match self.same_disc(h, &p.inv, &p.source).await {
                Ok(same) => same,
                Err(end) => {
                    result.outcome = stopped_by(end);
                    results.insert(index, result);
                    return Err((end, None));
                }
            };
            if let Err(end) = same {
                result.outcome = RangeOutcome::DiscChanged;
                results.insert(index, result);
                return Err((end, Some(Why::Disc { before: PassEnd::PassDone })));
            }
            let Some(reading) = reading.as_deref_mut() else {
                results.insert(index, result);
                self.range_sent(h, run, index, &folder, length).await?;
                report.reader = Some(READER);
                gone = gone.saturating_add(length);
                continue;
            };
            let file = match reading.take_in(index, &folder, index.to_string(), length, &h.cancel).await {
                Ok(file) => file,
                Err(NotRead::File(fault)) => {
                    self.log.job(Level::Warn, LOG, &h.job, Some(run), format!("part {index} is not as it was told: {fault}"));
                    result.outcome = RangeOutcome::HelperFailed;
                    results.insert(index, result);
                    continue;
                }
                Err(NotRead::Pass(end, why)) => {
                    result.outcome = if end == PassEnd::PassCancelled { RangeOutcome::Stopped } else { RangeOutcome::NotWritten };
                    results.insert(index, result);
                    return Err((end, why));
                }
            };
            if let Err(ended) = reading.keep(READER, BTreeMap::from([(index, file.clone())])).await {
                result.outcome = RangeOutcome::NotWritten;
                results.insert(index, result);
                return Err(ended);
            }
            results.insert(index, result);
            if held_back {
                continue;
            }
            let turn = tokio::select! {
                () = h.cancel.cancelled() => return Err((PassEnd::PassCancelled, None)),
                turn = self.turn_to_send(h, run, turns, index) => turn,
            };
            let sent = self.send_kept(h, Target::Disc { run, index }, index, &file, READER, reading).await;
            drop(turn);
            match sent {
                Ok(()) => {
                    report.reader = Some(READER);
                    if !reading.stays() {
                        gone = gone.saturating_add(length);
                    }
                }
                Err(Unsent::Cancelled) => return Err((PassEnd::PassCancelled, None)),
                Err(Unsent::Failed(error)) => {
                    let why = Why::Upload { index, error };
                    if !error.error.spares_the_read() {
                        return Err((PassEnd::PassUploadFailed, Some(why)));
                    }
                    held_back = true;
                    self.log.job(Level::Warn, LOG, &h.job, Some(run), format!("{why}; what is read is kept and sent once the reader has ended"));
                }
            }
        }
    }

    /// Send file `index` of `folder`, which is not kept, and remove it.
    async fn range_sent(&self, h: &HeldJob, run: u32, index: u32, folder: &Path, length: u64) -> Result<(), PassEnded> {
        let of = folder.to_path_buf();
        let opened = tokio::task::spawn_blocking(move || in_tree::open(&of, &index.to_string())).await.map_err(|_| (PassEnd::PassWorkerError, None))?;
        let opened = match opened {
            Ok((opened, found)) if found == length => opened,
            Ok(_) => return Err((PassEnd::PassWorkerError, None)),
            Err(e) => return Err((PassEnd::PassWorkerError, Some(Why::Folder(e.kind())))),
        };
        let sent = tokio::select! {
            _ = h.cancel.cancelled() => return Err((PassEnd::PassCancelled, None)),
            sent = self.links.upload_open(&h.job, Target::Disc { run, index }, opened, length, &h.cancel, self.cfg.timeouts.pass_stall) => sent,
        };
        match sent {
            Ok(_) => {
                // Left there, it goes with the run's folder.
                let _ = tokio::fs::remove_file(folder.join(index.to_string())).await;
                Ok(())
            }
            Err(_) if h.cancel.is_cancelled() => Err((PassEnd::PassCancelled, None)),
            Err(error) => Err((PassEnd::PassUploadFailed, Some(Why::Upload { index, error }))),
        }
    }
}

/// How many of `missing` were read after all.
fn vouched(missing: &[RangeFile], results: &Results) -> usize {
    missing.iter().filter(|file| results.get(&file.index).is_some_and(|r| r.outcome.vouched())).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(count: u32) -> Vec<RangeFile> {
        let range = |n: u32| MergedRange { path: "BDMV/STREAM/00001.m2ts".into(), offset: u64::from(n) * 12_288, length: 6144 };
        (0..count).map(|index| RangeFile { index, range: range(index) }).collect()
    }

    #[test]
    fn what_ended_a_read_is_told_of_the_file_it_was_at_and_of_no_other() {
        let files = files(3);
        let result = |n: usize, outcome| (files[n].index, RangeResult::new(files[n].index, &files[n].range, outcome));
        let mut results = Results::from([result(0, RangeOutcome::VouchedByReader)]);
        give_end(&RangeOutcome::TimedOut, &files, &mut results);
        assert_eq!(results.values().map(|r| r.outcome.clone()).collect::<Vec<_>>(), [RangeOutcome::VouchedByReader, RangeOutcome::TimedOut]);
        // The reader told of it itself.
        let mut results = Results::from([result(0, RangeOutcome::LibraryEnded)]);
        give_end(&RangeOutcome::LibraryEnded, &files, &mut results);
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn only_a_vouched_file_ends_a_pass_done() {
        for outcome in RangeOutcome::ALL {
            assert_eq!(end_of(outcome) == PassEnd::PassDone, outcome.vouched(), "{outcome:?}");
        }
        assert_eq!(end_of(&RangeOutcome::Unknown("RANGE_LATER".into())), PassEnd::PassReaderFailed);
    }
}
