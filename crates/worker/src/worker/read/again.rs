//! Reading a disc again after a read that failed: what the failed read
//! leaves for the next, and what the next makes of it.
//!
//! A reader that fails leaves every listed file it was provably done with:
//! one it gave its own name once whole, or, of a reader that writes in place,
//! one written before another that a later look at its tree found started
//! ([`Watched`]). Never the last it was writing, never one of another length
//! than listed, and never one it said may be wrong ([`Suspect`]). They are
//! kept under the read, not known good yet ([`Standing::Unconfirmed`]), and
//! sent at once, so what the core builds from them can start.
//!
//! What a read still needs of the disc is [`Missing`], and how it is got is
//! [`Fetch`]. The one way there is today is the whole disc again. A file kept
//! is then compared, chunk by chunk, with the new copy: with the same bytes
//! the kept one stands, and nothing of it is sent again; with other bytes
//! neither read is to be trusted, the file is said to disagree, and the kept
//! one stays as it is. A new copy its own reader had trouble with says nothing
//! against the kept one. Either way the new copy goes: two reads never mix.
//!
//! A kept file whose sectors failed their check ([`super::walked`]) is the one
//! exception ([`Standing::Doubted`]): what is kept is known to be bad, so other
//! bytes take its place, and are looked at in turn. That happens once.
use std::collections::BTreeSet;
use std::ops::Range;

use scryer_transcode_optical::reader::{Finished, Suspect, Watched};

use super::super::kept::{Compared, Standing, hash_open};
use super::*;

/// What a read still needs of the disc, by listing index.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Missing {
    /// The byte ranges not kept of each file; of a file of which nothing is
    /// kept, all of it.
    pub ranges: BTreeMap<u32, Vec<Range<u64>>>,
    /// Files kept that another read is to confirm, or to mend.
    pub unconfirmed: BTreeSet<u32>,
}

impl Missing {
    /// Of a read of `files`, with this kept of it.
    pub fn of(files: &[DiscFile], kept: &[(u32, KeptFile)]) -> Self {
        let kept: BTreeMap<u32, Standing> = kept.iter().map(|(index, file)| (*index, file.standing)).collect();
        let mut missing = Self::default();
        for (index, file) in (0..).zip(files) {
            match kept.get(&index) {
                None => drop(missing.ranges.insert(index, std::iter::once(0..file.length).collect())),
                Some(Standing::Unconfirmed | Standing::Doubted) => drop(missing.unconfirmed.insert(index)),
                Some(Standing::Settled | Standing::Disagrees) => {}
            }
        }
        missing
    }

    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty() && self.unconfirmed.is_empty()
    }
}

/// How what is missing is got from the disc.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fetch {
    /// A reader's copy of the whole disc, whatever of it is missing.
    WholeDisc,
}

impl Fetch {
    /// `None` when nothing is missing.
    pub fn of(missing: &Missing) -> Option<Self> {
        (!missing.is_empty()).then_some(Self::WholeDisc)
    }

    /// The bytes it writes beside what is kept, of a disc of `files`.
    pub fn bytes(self, files: &[DiscFile]) -> u64 {
        match self {
            Self::WholeDisc => files.iter().fold(0, |n, f| n.saturating_add(f.length)),
        }
    }
}

/// Which files a reader that still copies is done with.
#[derive(Debug)]
pub(super) struct Finishing {
    rule: Finished,
    watched: Watched,
    /// Found finished by the last look. They count once whatever the reader
    /// said before that look was heard.
    looked: BTreeSet<u32>,
    done: BTreeSet<u32>,
    suspect: BTreeSet<u32>,
    /// Any file may be wrong.
    any: bool,
}

impl Finishing {
    pub fn new(rule: Finished) -> Self {
        Self { rule, watched: Watched::new(rule), looked: BTreeSet::new(), done: BTreeSet::new(), suspect: BTreeSet::new(), any: false }
    }

    /// Take in a look at the tree: these of `files` are in it.
    fn look(&mut self, files: &[DiscFile], present: &[u32]) {
        self.done.append(&mut self.looked);
        let path = |index: &u32| files.get(*index as usize).map(|f| f.path.clone());
        self.watched.look(present.iter().filter_map(path));
        self.looked = present.iter().copied().filter(|i| !self.done.contains(i) && path(i).is_some_and(|p| self.watched.finished(&p))).collect();
    }

    /// The reader said this of file `index`, or of what it was writing when
    /// `present` were in the tree.
    fn suspect(&mut self, suspect: Doubt<'_>) {
        match suspect {
            Doubt::File(index) => drop(self.suspect.insert(index)),
            Doubt::Writing { present } => {
                self.suspect.extend(present.iter().copied().filter(|i| !self.done.contains(i)));
            }
            Doubt::Any => self.any = true,
        }
    }

    /// The files to keep of a reader that has ended and was heard out.
    fn finished(&mut self) -> BTreeSet<u32> {
        self.done.append(&mut self.looked);
        if self.any { BTreeSet::new() } else { self.done.difference(&self.suspect).copied().collect() }
    }
}

/// [`Suspect`], in terms of the listing.
enum Doubt<'a> {
    File(u32),
    Writing { present: &'a [u32] },
    Any,
}

/// What the new copy of a kept file is to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Verdict {
    Same,
    /// Other bytes, of a reader that had trouble with the file this time.
    Worse,
    /// Other bytes, with no reason to prefer either.
    Other,
    /// Other bytes than those a check found bad: they take their place.
    Newer,
}

impl Verdict {
    /// Of a file kept with this `standing` and read again with the `same`
    /// bytes or others, its reader having had `trouble` with it.
    fn of(standing: Standing, same: bool, trouble: bool) -> Self {
        match (same, standing) {
            (true, _) => Self::Same,
            (false, Standing::Doubted) => Self::Newer,
            (false, Standing::Settled | Standing::Unconfirmed | Standing::Disagrees) if trouble => Self::Worse,
            (false, Standing::Settled | Standing::Unconfirmed | Standing::Disagrees) => Self::Other,
        }
    }
}

/// Whether a reader that ended so leaves the files it was done with.
fn leaves_files(end: PassEnd) -> bool {
    match end {
        // Whatever ended it came after them.
        PassEnd::PassReaderReadError | PassEnd::PassReaderFailed | PassEnd::PassStalled | PassEnd::PassDiscRemoved => true,
        // The hash check names no file, and the files of a disc that was
        // swapped may be another disc's.
        PassEnd::PassReaderHashMismatch | PassEnd::PassDiscChanged => false,
        // It copied nothing.
        PassEnd::PassReaderUnavailable
        | PassEnd::PassReaderKeysMissing
        | PassEnd::PassReaderRegistrationRequired
        | PassEnd::PassReaderCannotOpen
        | PassEnd::PassReaderAuthRefused
        | PassEnd::PassReaderDriveUnresolved => false,
        // The read is whole and kept as such, or nobody wants it, or a reader
        // may still write.
        PassEnd::PassDone
        | PassEnd::PassDiscUnreadable
        | PassEnd::PassUploadFailed
        | PassEnd::PassCancelled
        | PassEnd::PassNotHeld
        | PassEnd::PassRefused
        | PassEnd::PassStopTimedOut
        | PassEnd::PassWorkerError
        | PassEnd::PassWorkerPanicked
        | PassEnd::PassScratchLow => false,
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
        | PassEnd::Unknown => false,
    }
}

/// The files that disagree between two reads, when any do.
pub(super) fn disagreement(reading: &Reading) -> Option<Why> {
    let files: Vec<u32> = reading.files().into_iter().filter(|(_, f)| f.standing == Standing::Disagrees).map(|(index, _)| index).collect();
    files.first().map(|&index| Why::ReadsDisagree { index, count: files.len(), of: reading.of() })
}

impl Copying<'_> {
    /// Which listed files are in the tree under one name.
    async fn present(&self) -> Vec<u32> {
        let (tree, listed) = (self.tree.clone(), self.files.iter().map(|f| f.path.clone()).collect::<Vec<_>>());
        let found = tokio::task::spawn_blocking(move || {
            let listed: Vec<&str> = listed.iter().map(String::as_str).collect();
            (0..).zip(in_tree::resolve(&tree, &listed)).filter(|(_, found)| found.is_ok()).map(|(index, _)| index).collect()
        });
        found.await.unwrap_or_default()
    }

    /// The reader got on: see which files it is done with. One that renames
    /// them is asked once, when it has ended.
    pub(super) async fn look(&mut self) {
        match self.finishing.rule {
            Finished::NextStarted if self.reading.is_some() && !self.finishing.any => {
                let present = self.present().await;
                self.finishing.look(self.files, &present);
            }
            Finished::NextStarted | Finished::Renamed => {}
        }
    }

    pub(super) async fn heard_suspect(&mut self, suspect: Suspect) {
        if self.reading.is_none() {
            return;
        }
        match suspect {
            // A file outside the listing is never kept.
            Suspect::File(path) => {
                if let Some(index) = self.index(&path) {
                    self.finishing.suspect(Doubt::File(index as u32));
                }
            }
            Suspect::Writing => {
                let present = self.present().await;
                self.finishing.suspect(Doubt::Writing { present: &present });
            }
            Suspect::Any => self.finishing.suspect(Doubt::Any),
        }
    }

    /// What the kept files that the reader, which ended done, wrote again are
    /// now known to be.
    pub(super) fn confirmed(&self, hashes_unverified: bool) -> Vec<(u32, Compared)> {
        let confirmed = |(&index, verdict): (&u32, &Verdict)| {
            let damage = match verdict {
                Verdict::Same => self.damage(index),
                // A reader that can count the bytes it misses counted none in
                // the kept one.
                Verdict::Worse if matches!(self.damage(index), Damage::Bytes(_)) => Damage::None,
                Verdict::Worse => Damage::Unplaced,
                Verdict::Other | Verdict::Newer => return None,
            };
            Some((index, Compared::Stands { damage, hashes_unverified }))
        };
        self.compared.iter().filter_map(confirmed).collect()
    }

    /// Whether the reader had trouble with file `index`.
    fn trouble(&self, index: u32) -> bool {
        self.finishing.any || self.finishing.suspect.contains(&index) || matches!(self.damage(index), Damage::Bytes(_))
    }

    /// Files the reader itself did not call whole when it ended.
    pub(super) fn not_whole(&mut self, indexes: impl Iterator<Item = u32>) {
        self.finishing.suspect.extend(indexes);
    }
}

impl Worker {
    /// Room to get what is missing beside what is `kept`, which stays. Of the
    /// disc's image so much is there, `begun`.
    pub(super) async fn room_beside(&self, fetch: Fetch, files: &[DiscFile], kept: u64, begun: u64) -> Result<(), Ended> {
        let need = fetch.bytes(files).saturating_sub(begun).saturating_add(self.cfg.scratch_floor_bytes);
        self.room(need).await.map_err(|(end, why)| match why {
            Some(Why::Room { need, free }) if kept > 0 => (end, Some(Why::RereadRoom { need, free, kept })),
            why => (end, why),
        })
    }

    /// Compare file `path` of the reader's tree with file `index` kept of an
    /// earlier read, and remove it from the tree unless it is to take that
    /// one's place. `false`: none is kept.
    pub(super) async fn against_kept(&self, h: &HeldJob, index: usize, path: &str, c: &mut Copying<'_>) -> Result<bool, PassEnd> {
        let key = index as u32;
        let Some(kept) = c.reading.as_ref().and_then(|r| r.kept(key)) else { return Ok(false) };
        let standing = kept.standing;
        let (tree, name, length, stop) = (c.tree.clone(), path.to_owned(), c.files[index].length, h.cancel.clone());
        let read = tokio::task::spawn_blocking(move || {
            let (file, found) = in_tree::open(&tree, &name).map_err(|e| Fault::Unopened(e.kind()))?;
            if found != length {
                return Err(Fault::Length(found));
            }
            let same = hash_open(&file, length, &stop).map(|(map, _)| map == *kept.map).map_err(|e| Fault::Unopened(e.kind()))?;
            drop(file);
            if same || standing != Standing::Doubted {
                // What stays goes with the run's folder.
                let _ = in_tree::remove(&tree, &name);
            }
            Ok(same)
        });
        match read.await {
            Ok(Ok(same)) => {
                let verdict = Verdict::of(standing, same, c.trouble(key));
                match (verdict, c.reading.as_mut()) {
                    (Verdict::Newer, _) => drop(c.newer.insert(key, path.to_owned())),
                    (Verdict::Other, Some(reading)) => reading.compared(key, Compared::Other),
                    (Verdict::Same | Verdict::Worse | Verdict::Other, _) => {}
                }
                if verdict != Verdict::Newer {
                    c.removed = c.removed.saturating_add(c.files[index].length);
                }
                c.compared.insert(key, verdict);
                Ok(true)
            }
            Ok(Err(_)) if h.cancel.is_cancelled() => Err(PassEnd::PassCancelled),
            Ok(Err(fault)) => Err(c.file_fault(index, fault)),
            Err(_) => Err(PassEnd::PassWorkerError),
        }
    }

    /// The reader ended `end`, not done: keep the files it was done with for
    /// the next read, and send them. How the pass ends: `end`, unless it was
    /// cancelled meanwhile.
    pub(super) async fn keep_finished(&self, h: &HeldJob, run: u32, end: PassEnd, c: &mut Copying<'_>, report: &mut PassReport) -> PassEnd {
        const LOG: &str = "worker::optical::kept";
        if c.reading.is_none() || !leaves_files(end) {
            return end;
        }
        let present = c.present().await;
        c.finishing.look(c.files, &present);
        let finished = c.finishing.finished();
        // Those taken in as the reader named them done.
        let mut files = std::mem::take(&mut c.taken);
        files.retain(|index, file| !c.finishing.any && !c.finishing.suspect.contains(index) && file.damage == Damage::None);
        // What ended the reader stays the reason, whatever goes wrong here.
        let why = c.why.take();
        for index in finished.into_iter().map(|i| i as usize).filter(|&i| !c.out(i) && !files.contains_key(&(i as u32))).collect::<Vec<_>>() {
            let Some(path) = self.in_tree(index, c).await else { continue };
            match self.take(h, index, path, c).await {
                Ok(()) => files.extend(c.taken.remove_entry(&(index as u32))),
                Err(PassEnd::PassCancelled) => return PassEnd::PassCancelled,
                // Not of its length, or not to be opened: it is not kept.
                Err(PassEnd::PassReaderFailed) => {}
                Err(_) => break,
            }
        }
        c.why = why;
        for file in files.values_mut() {
            file.standing = Standing::Unconfirmed;
            file.hashes_unverified = report.hashes_unverified;
        }
        let kind = c.kind;
        let (count, bytes) = (files.len(), files.values().fold(0, |n: u64, f| n.saturating_add(f.size)));
        let Some(reading) = c.reading.as_mut() else { return end };
        if let Err((_, why)) = reading.keep(kind, files.clone()).await {
            let why = why.map_or_else(|| "the task failed".to_owned(), |why| why.to_string());
            self.log.job(Level::Warn, LOG, &h.job, Some(run), format!("the files the reader finished are not kept: {why}"));
            return end;
        }
        if count > 0 {
            self.log.job(Level::Info, LOG, &h.job, Some(run), format!("{count} files of {bytes} bytes the reader finished are kept for the next read"));
        }
        c.taken = files;
        if c.vouch_first {
            return end;
        }
        for index in c.order() {
            match self.send_taken(h, run, index, c, report).await {
                Ok(()) => {}
                Err(Unsent::Cancelled) => return PassEnd::PassCancelled,
                Err(Unsent::Failed(error)) => {
                    // They are kept, and go up first in the next run.
                    c.held_back.get_or_insert(HeldBack { index: index as u32, error });
                    return end;
                }
            }
        }
        c.held_back = None;
        end
    }

    /// The name listed file `index` has in the reader's tree.
    async fn in_tree(&self, index: usize, c: &Copying<'_>) -> Option<String> {
        let (tree, listed) = (c.tree.clone(), c.files.iter().map(|f| f.path.clone()).collect::<Vec<_>>());
        let found = tokio::task::spawn_blocking(move || {
            let listed: Vec<&str> = listed.iter().map(String::as_str).collect();
            in_tree::resolve(&tree, &listed).into_iter().nth(index)
        });
        found.await.ok()??.ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(lengths: &[u64]) -> Vec<DiscFile> {
        lengths.iter().enumerate().map(|(n, &length)| DiscFile { path: format!("BDMV/STREAM/{n:05}.M2TS"), length }).collect()
    }

    fn kept(standing: Standing) -> KeptFile {
        let map = Arc::new(scryer_transcode_link::chunks::ChunkMap::new(0).unwrap());
        KeptFile { size: 0, crc: 0, damage: Damage::None, hashes_unverified: false, title: None, sent: false, standing, map }
    }

    fn set(indexes: &[u32]) -> BTreeSet<u32> {
        indexes.iter().copied().collect()
    }

    #[test]
    fn what_is_missing_is_what_is_not_kept_and_what_is_to_be_confirmed() {
        let files = files(&[5, 6, 7, 8]);
        let missing = Missing::of(&files, &[(0, kept(Standing::Settled)), (1, kept(Standing::Unconfirmed)), (3, kept(Standing::Disagrees))]);
        assert_eq!(missing, Missing { ranges: BTreeMap::from([(2, vec![Range { start: 0, end: 7 }])]), unconfirmed: set(&[1]) });
        let fetch = Fetch::of(&missing).unwrap();
        assert_eq!((fetch, fetch.bytes(&files)), (Fetch::WholeDisc, 26));
        let all: Vec<_> = (0..4).map(|index| (index, kept(Standing::Settled))).collect();
        assert_eq!(Fetch::of(&Missing::of(&files, &all)), None);
    }

    #[test]
    fn only_a_file_whose_check_failed_is_replaced_by_a_new_read() {
        let missing = Missing::of(&files(&[5]), &[(0, kept(Standing::Doubted))]);
        assert_eq!(missing, Missing { ranges: BTreeMap::new(), unconfirmed: set(&[0]) });
        for trouble in [false, true] {
            assert_eq!(Verdict::of(Standing::Doubted, false, trouble), Verdict::Newer);
            assert_eq!(Verdict::of(Standing::Doubted, true, trouble), Verdict::Same);
            let other = if trouble { Verdict::Worse } else { Verdict::Other };
            for standing in [Standing::Settled, Standing::Unconfirmed, Standing::Disagrees] {
                assert_eq!(Verdict::of(standing, false, trouble), other);
            }
        }
    }

    #[test]
    fn the_file_a_reader_was_writing_when_it_failed_is_never_kept() {
        let files = files(&[1; 4]);
        let mut f = Finishing::new(Finished::NextStarted);
        for present in [&[0][..], &[0, 1], &[0, 1, 2], &[0, 1, 2]] {
            f.look(&files, present);
        }
        assert_eq!(f.finished(), set(&[0, 1]));
        let mut f = Finishing::new(Finished::NextStarted);
        f.look(&files, &[0, 1, 2]);
        assert_eq!(f.finished(), set(&[]), "files of one look cannot be told apart");
        let mut f = Finishing::new(Finished::Renamed);
        f.look(&files, &[0, 1]);
        assert_eq!(f.finished(), set(&[0, 1]));
    }

    #[test]
    fn a_file_a_reader_doubts_is_never_kept() {
        let files = files(&[1; 5]);
        let mut f = Finishing::new(Finished::NextStarted);
        f.look(&files, &[0]);
        f.look(&files, &[0, 1]);
        f.look(&files, &[0, 1, 2]);
        // A fault it lays to no file, heard after a look that already saw the
        // next file started: that look does not count yet.
        f.suspect(Doubt::Writing { present: &[0, 1, 2] });
        f.look(&files, &[0, 1, 2, 3]);
        f.look(&files, &[0, 1, 2, 3, 4]);
        assert_eq!(f.finished(), set(&[0, 3]));
        f.suspect(Doubt::File(0));
        assert_eq!(f.finished(), set(&[3]));
        f.suspect(Doubt::Any);
        assert_eq!(f.finished(), set(&[]));
    }

    #[test]
    fn only_a_reader_that_failed_on_the_disc_it_was_given_leaves_files() {
        for end in [PassEnd::PassReaderReadError, PassEnd::PassReaderFailed, PassEnd::PassStalled, PassEnd::PassDiscRemoved] {
            assert!(leaves_files(end), "{}", end.code());
        }
        for end in [PassEnd::PassReaderHashMismatch, PassEnd::PassDiscChanged, PassEnd::PassCancelled, PassEnd::PassStopTimedOut, PassEnd::PassDone] {
            assert!(!leaves_files(end), "{}", end.code());
        }
    }
}
