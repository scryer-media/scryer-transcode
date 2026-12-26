//! The look at what a whole-disc reader wrote, before its read is called
//! done: of a DVD, every sector its titles play
//! ([`scryer_transcode_optical::dvd_sectors`]), whichever reader wrote it.
//! What it finds takes the place of a reader's "cannot tell", and is said as
//! the report's evidence.
//!
//! With a read that is kept, a failed check first asks for the disc to be read
//! once more ([`super::again`]), and only what then holds is said. Once: that
//! the disc was read again is kept with the read, so neither another pass nor
//! a restart asks for a third read. Without one, nothing is kept to compare a
//! second read with, and the first is said as it is.
//!
//! The core is told how far the look is, as a phase of its own
//! ([`ReaderPhase::Checking`](scryer_transcode_link::messages::ReaderPhase)):
//! until it is over no video goes up.
//!
//! The look has a bound of its own by the bytes there are. Past it nothing is
//! vouched for that was not reached, and the pass goes on.
use std::collections::BTreeSet;
use std::fs::File;
use std::io;

use scryer_transcode_link::evidence::{DiscEvidence, FileFinding, Reread, TitleVerdict, Undecided};
use scryer_transcode_optical::dvd_sectors::{Go, ListedVideo, Looked, Settings, Stopped, VideoFiles, walk};
use scryer_transcode_optical::navigation;

use super::super::kept::{Standing, data_name};
use super::*;
use crate::fsx::read_exact_at;

const LOG: &str = "worker::optical::sectors";
/// How long a look may take whatever its size, and the bytes a second it must
/// do beyond that: some hundredth of what a disk gives.
const AT_LEAST: Duration = Duration::from_secs(300);
const SLOWEST: u64 = 2 << 20;

/// How long a look at `bytes` may take.
fn bound(bytes: u64) -> Duration {
    AT_LEAST.saturating_add(Duration::from_secs(bytes / SLOWEST))
}

/// Files of a folder by listing index, one held open at a time.
struct InFolder {
    folder: PathBuf,
    names: BTreeMap<u32, String>,
    open: Option<(u32, File, u64)>,
}

impl InFolder {
    fn open(&mut self, file: u32) -> io::Result<&(u32, File, u64)> {
        let held = match self.open.take().filter(|(index, ..)| *index == file) {
            Some(held) => held,
            None => {
                let name = self.names.get(&file).ok_or(io::ErrorKind::NotFound)?;
                let (opened, length) = in_tree::open(&self.folder, name)?;
                (file, opened, length)
            }
        };
        Ok(self.open.insert(held))
    }
}

impl VideoFiles for InFolder {
    fn length(&mut self, file: u32) -> Option<u64> {
        self.open(file).ok().map(|(_, _, length)| *length)
    }

    fn read_exact_at(&mut self, file: u32, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let (_, opened, _) = self.open(file)?;
        read_exact_at(opened, buf, offset)
    }
}

/// Whether listed file `path` is video of a DVD.
fn is_video(path: &str) -> bool {
    path.get(path.len().saturating_sub(4)..).is_some_and(|end| end.eq_ignore_ascii_case(".VOB"))
}

/// Why the disc is not read once more for a failed check when that read ended
/// `end`. `None`: the pass ends so, and the next one reads it once more.
pub(super) fn not_again(end: PassEnd) -> Option<Reread> {
    match end {
        PassEnd::PassScratchLow => Some(Reread::NoRoom),
        // The disc, the core or the worker ended it, not the reader; or it
        // came to its own end.
        PassEnd::PassDone
        | PassEnd::PassDiscUnreadable
        | PassEnd::PassUploadFailed
        | PassEnd::PassCancelled
        | PassEnd::PassNotHeld
        | PassEnd::PassRefused
        | PassEnd::PassStopTimedOut
        | PassEnd::PassWorkerError
        | PassEnd::PassWorkerPanicked
        | PassEnd::PassDiscRemoved
        | PassEnd::PassDiscChanged => None,
        PassEnd::PassReaderReadError
        | PassEnd::PassReaderFailed
        | PassEnd::PassReaderHashMismatch
        | PassEnd::PassReaderUnavailable
        | PassEnd::PassReaderKeysMissing
        | PassEnd::PassReaderRegistrationRequired
        | PassEnd::PassReaderCannotOpen
        | PassEnd::PassReaderAuthRefused
        | PassEnd::PassReaderDriveUnresolved
        | PassEnd::PassStalled => Some(Reread::ReaderFailed),
        // No whole-disc read ends so.
        PassEnd::PassFfmpegFailed
        | PassEnd::PassSourceFailed
        | PassEnd::PassKeptGone
        | PassEnd::PassKeptDamaged
        | PassEnd::PassTitleChanged
        | PassEnd::PassTitleNoRoom
        | PassEnd::PassTitleJoinFailed
        | PassEnd::PassAudioPhase
        | PassEnd::PassDiscTooLarge
        | PassEnd::PassFieldScanTimedOut
        | PassEnd::PassMenuTextTimedOut
        | PassEnd::PassTitleNotMapped
        | PassEnd::PassTitleTooLarge
        | PassEnd::Unknown => None,
    }
}

impl Worker {
    /// Look at the sectors of the video among the listed `files`, there under
    /// these `names` in `folder`, each with what its `reader` `said` of it.
    #[allow(clippy::too_many_arguments)]
    async fn walk_sectors(
        &self,
        h: &HeldJob,
        run: u32,
        frame: &Arc<Vec<u8>>,
        files: &[DiscFile],
        reader: Option<ReaderKind>,
        said: &BTreeMap<u32, Damage>,
        (folder, names): (PathBuf, BTreeMap<u32, String>),
    ) -> Result<DiscEvidence, PassEnd> {
        let video = (0..).zip(files).filter(|(_, file)| is_video(&file.path));
        let said = |index| said.get(&index).copied().unwrap_or(Damage::Unplaced).said();
        let listed: Vec<ListedVideo> =
            video.map(|(index, file)| ListedVideo { index, path: file.path.clone(), length: file.length, said: said(index) }).collect();
        let bytes = listed.iter().fold(0, |n: u64, file| n.saturating_add(file.length));
        self.log.job(Level::Info, LOG, &h.job, Some(run), format!("looking at the sectors the disc's titles play, in {} files of {bytes} bytes", listed.len()));
        let (begun, seen, frame) = (Instant::now(), Arc::new(AtomicU64::new(0)), frame.clone());
        let (counted, progress) = (seen.clone(), h.reader.clone());
        let work = Work::blocking(move |stop| {
            let Ok(navigation) = navigation::decode(&frame) else { return Ok(DiscEvidence::nothing(Undecided::NavigationUnread)) };
            let mut files = InFolder { folder, names, open: None };
            let mut go = |Looked { read, of }| {
                let looked = counted.fetch_add(read, Ordering::Relaxed).saturating_add(read);
                if stop.is_cancelled() {
                    return Go::Stop;
                }
                progress.checking(run, reader, looked, of);
                if begun.elapsed() > bound(bytes) { Go::OutOfTime } else { Go::On }
            };
            walk(&navigation, &listed, &mut files, &Settings::default(), &mut go)
        });
        let walked =
            self.supervise_work(h, "the look at the disc's sectors", work, &CancellationToken::new(), None, || [seen.load(Ordering::Relaxed), 0]).await;
        h.reader.checked(run);
        let evidence = walked?.map_err(|Stopped| PassEnd::PassCancelled)?;
        let of = |verdict: fn(TitleVerdict) -> bool| evidence.titles.iter().filter(|t| verdict(t.verdict)).count();
        let (vouched, failed) = (of(|v| v == TitleVerdict::Vouched), of(TitleVerdict::failed));
        let line = format!(
            "of {} titles the sectors of {vouched} are good, of {failed} bad, and of {} it cannot be told; {} bytes looked at in {} ms",
            evidence.titles.len(),
            evidence.titles.len().saturating_sub(vouched.saturating_add(failed)),
            seen.load(Ordering::Relaxed),
            begun.elapsed().as_millis(),
        );
        self.log.job(if failed > 0 { Level::Warn } else { Level::Info }, LOG, &h.job, Some(run), line);
        Ok(evidence)
    }

    /// Look at the files kept, all there are to be. `Some`: a check failed for
    /// the first time, and the disc is to be read once more.
    pub(super) async fn walk_kept(&self, h: &HeldJob, run: u32, frame: &Arc<Vec<u8>>, files: &[DiscFile], reading: &mut Reading) -> Result<Option<Why>, Ended> {
        let kept: BTreeMap<u32, KeptFile> = reading.files().into_iter().collect();
        let names = kept.keys().map(|&index| (index, data_name(index))).collect();
        let said = kept.iter().map(|(&index, file)| (index, file.damage)).collect();
        let evidence =
            self.walk_sectors(h, run, frame, files, reading.reader(), &said, (reading.dir().to_path_buf(), names)).await.map_err(|end| (end, None))?;
        // One the core has cannot be sent anew by this pass, and one that two
        // reads disagree on had its second.
        let mendable = |index: &u32| !reading.accepted().contains_key(index) && kept.get(index).is_some_and(|f| f.standing != Standing::Disagrees);
        let bad = || evidence.files.iter().filter(|f| f.finding == FileFinding::Bad).map(|f| f.file).filter(mendable).collect();
        let doubted: BTreeSet<u32> = if evidence.failed() && reading.reread().is_none() { bad() } else { BTreeSet::new() };
        let why = doubted.first().map(|&index| Why::SectorsBad { index, count: doubted.len(), of: reading.of() });
        reading.walked(evidence, doubted).await?;
        Ok(why)
    }

    /// Look at the files still in the reader's tree, of a read that is not
    /// kept: `found` are their names there. What was found takes the place of
    /// what the reader could not tell.
    pub(super) async fn walk_tree(
        &self,
        h: &HeldJob,
        run: u32,
        frame: &Arc<Vec<u8>>,
        found: BTreeMap<u32, String>,
        c: &mut Copying<'_>,
    ) -> Result<DiscEvidence, PassEnd> {
        let said = (0..).zip(c.files).map(|(index, _)| (index, c.damage(index))).collect();
        let mut evidence = self.walk_sectors(h, run, frame, c.files, Some(c.kind), &said, (c.tree.clone(), found)).await?;
        if evidence.failed() {
            evidence.reread = Some(Reread::NotKept);
        }
        for file in &evidence.files {
            match c.damage(file.file).with(file) {
                Damage::None => drop(c.unreadable.remove(&file.file)),
                Damage::Bytes(bytes) => drop(c.unreadable.insert(file.file, Some(bytes))),
                Damage::Unplaced => drop(c.unreadable.insert(file.file, None)),
            }
        }
        Ok(evidence)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_look_has_time_by_the_bytes_there_are() {
        assert_eq!(bound(0), AT_LEAST);
        // A dual-layer disc.
        assert_eq!(bound(8 << 30), AT_LEAST + Duration::from_secs(4096));
    }

    #[test]
    fn only_an_end_of_the_readers_own_gives_the_one_more_read_up() {
        assert_eq!(not_again(PassEnd::PassScratchLow), Some(Reread::NoRoom));
        for end in [PassEnd::PassReaderReadError, PassEnd::PassReaderFailed, PassEnd::PassReaderUnavailable, PassEnd::PassStalled] {
            assert_eq!(not_again(end), Some(Reread::ReaderFailed), "{}", end.code());
        }
        for end in [PassEnd::PassCancelled, PassEnd::PassDiscRemoved, PassEnd::PassUploadFailed, PassEnd::PassDone, PassEnd::PassDiscUnreadable] {
            assert_eq!(not_again(end), None, "{}", end.code());
        }
    }
}
