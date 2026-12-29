//! What disc reads produced, kept until Scryer has it: an upload that failed
//! is taken up again from here and not from the disc.
//!
//! A read is one folder, `kept/<read id>` in the worker's scratch folder
//! ([`ReadId`]): `read.json` says which reader made the files, how long they
//! are kept and which files are whole; `f<index>` is the data of a listed file
//! or title and `f<index>.map` its chunks' hashes, taken when the reader wrote
//! it. `read.json` names a file only once its data and hashes are on the disk,
//! and stops naming it before they go, so a file it names is one a crash did
//! not tear. A folder without a `read.json`, or with one that does not decode,
//! holds nothing. One that cannot be read for any other reason says nothing
//! about the read, which then stays and is looked at again.
//!
//! A title the core has accepted leaves at once, so that the next one has its
//! room: `read.json` still names it, with its hashes, and the next run asks
//! the core for it without its data.
//!
//! `image.part` is the start of a disc image, which a reader that goes on where
//! it was cut off left ([`KeptCopy::begin_image`]). `read.json` names its reader
//! before a byte of it is written, and a read with nothing but that stays like
//! any other. It is of use to that reader alone: it goes when another reader
//! takes the disc, when the files are taken out of it, and with the read; and
//! one `read.json` does not name goes as any file taken in and never named.
//!
//! `read.json` also holds what no report the core answered has said yet of the
//! files it accepted ([`AcceptedFile`]), whether or not anything else is kept
//! of them. A read with nothing but that stays, until a report is answered.
//!
//! A read goes only when it was delivered, when the core releases it, once
//! `keep_secs` passed since its last pass, when its `read.json` was found
//! missing or undecodable at start, when it is the longest unused of more than
//! [`MAX_READS`], and when a read or an encode would otherwise fail for lack
//! of room ([`KeptReads::make_room`]): then the longest unused first, no more
//! than are needed, and none when all of them would not be enough. What the
//! core was not told yet stays of a read that made room. A file of
//! it goes when it does not fit the request it is kept for. A read whose files
//! stay with this worker ([`super::reading`]) is delivered never, and lives by
//! the rest of these rules; a job made of it renews its time. Passes that only
//! read the files share a read, and nothing of it is written or removed while
//! more than one does; the last of them renews its time. A read a pass uses
//! is never removed under it. Of a read's folder only the names this module
//! gives go, then the folder when nothing else is in it. Nothing else in
//! `kept` is touched.
//!
//! While the worker runs, the time a read has been kept is measured by the
//! monotonic clock, so setting the wall clock removes nothing. The wall clock
//! counts only for the time the worker was not running: it is compared once,
//! at start, with the time in `read.json`, and a clock that is ahead at that
//! moment shortens the time left by as much. No read stays longer than
//! `keep_secs` from a start for being dated in the future. Time the machine
//! sleeps may not count.
//!
//! Every function here that touches the disk blocks; the worker calls them off
//! the async runtime. An idle worker writes nothing: the reads it keeps are
//! known in memory, and it wakes when the next one lapses.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use scryer_transcode_command::{MAX_DISC_FILES, ReaderKind};
use scryer_transcode_link::chunks::{AcceptedFile, CHUNK, ChunkMap, FileDamage, FileSize, ReadId, chunk_hash, chunk_span, max_map_bytes};
use scryer_transcode_link::crc64;
use scryer_transcode_link::evidence::{DiscEvidence, FileEvidence, FileFinding, ReaderWord, Reread};
use scryer_transcode_optical::dvd_sectors::SECTOR;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::in_tree;
use crate::LockExt;
use crate::fsx::{check_owned_dir, private_dir, read_exact_at, sync_parent, write_private};

/// The folder under scratch that holds the reads.
const ROOT: &str = "kept";
const MANIFEST: &str = "read.json";
/// What [`write_private`] writes it under.
const MANIFEST_TMP: &str = "read.tmp";
/// The start of a disc image, for the reader that began it to go on with.
pub(super) const IMAGE: &str = "image.part";
/// The most reads kept at once.
pub(super) const MAX_READS: usize = 8;
/// The most bytes read of a `read.json`: room for [`MAX_DISC_FILES`] files and as
/// many records of accepted ones.
const MAX_MANIFEST: u64 = 64 << 20;
/// How long until a read that could not be read or removed is tried again.
const LOOK_AGAIN: Duration = Duration::from_secs(3600);
/// Some file systems count the room of a removed file as free only a moment
/// later: how often, and how long apart, free space that is short is asked
/// again before anything more is removed for it.
const SETTLES: u32 = 5;
const SETTLE: Duration = Duration::from_millis(100);

/// Why a kept read could not be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum KeptError {
    /// Another pass used it for as long as this one waited.
    InUse,
    Stopped,
    /// The scratch folder failed.
    Scratch(io::ErrorKind),
    /// The task working on it ended without a result.
    TaskFailed,
}

impl From<io::Error> for KeptError {
    fn from(e: io::Error) -> Self {
        Self::Scratch(e.kind())
    }
}

/// What a file's reader could not read of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Damage {
    None,
    /// This many bytes.
    Bytes(u64),
    /// The reader cannot tell.
    Unplaced,
}

impl Damage {
    /// From the count a reader gave; `None`: it cannot tell.
    pub fn of(bytes: Option<u64>) -> Self {
        match bytes {
            Some(0) => Self::None,
            Some(n) => Self::Bytes(n),
            None => Self::Unplaced,
        }
    }

    /// As the record of an accepted file has it.
    fn told(self) -> Option<FileDamage> {
        self.listed().map(|bytes| FileDamage { bytes })
    }

    /// As the report lists it, when there is any.
    pub fn listed(self) -> Option<Option<u64>> {
        match self {
            Self::None => None,
            Self::Bytes(n) => Some(Some(n)),
            Self::Unplaced => Some(None),
        }
    }

    /// As the evidence of a check of the file's sectors has it.
    pub fn said(self) -> ReaderWord {
        match self {
            Self::None => ReaderWord::Whole,
            Self::Bytes(bytes) => ReaderWord::Missed { bytes },
            Self::Unplaced => ReaderWord::CannotTell,
        }
    }

    /// What is known of the file's damage with this `found` of its sectors.
    /// The reader's word stands where they were not looked at, but that it
    /// cannot tell of a file no title plays is no damage.
    pub fn with(self, found: &FileEvidence) -> Self {
        match (found.finding, self) {
            (FileFinding::Vouched, _) | (FileFinding::NotPlayed, Self::Unplaced) => Self::None,
            (FileFinding::Bad, said) => {
                let missed = if let Self::Bytes(n) = said { n } else { 0 };
                let bad = found.bad_sectors.saturating_mul(SECTOR as u64).min(found.expected_bytes);
                Self::Bytes(missed.max(bad).max(1))
            }
            (FileFinding::NotPlayed | FileFinding::Undecided | FileFinding::Unknown, said) => said,
        }
    }
}

/// How far a kept file is known to hold the disc's bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Standing {
    /// Its reader ended done.
    #[default]
    Settled,
    /// Its reader was done with it and then failed: another read of the disc
    /// is to give the same bytes.
    Unconfirmed,
    /// Another read gave other bytes.
    Disagrees,
    /// A check of its sectors failed: the disc is read once more, and other
    /// bytes of that read take its place.
    Doubted,
}

impl Standing {
    /// Another read of the disc is still to settle it.
    pub fn open(self) -> bool {
        match self {
            Self::Unconfirmed | Self::Doubted => true,
            Self::Settled | Self::Disagrees => false,
        }
    }
}

/// A kept file in `read.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Facts {
    size: u64,
    /// CRC64-NVMe of the whole file, for its finish.
    crc: u64,
    damage: Damage,
    /// Its reader could not check it against the disc's hash table.
    #[serde(default)]
    hashes_unverified: bool,
    /// With a title: MakeMKV's index of it.
    #[serde(default)]
    title: Option<u32>,
    /// The core accepted it and its data is gone from here.
    #[serde(default)]
    sent: bool,
    #[serde(default)]
    standing: Standing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Manifest {
    /// The reader that made the files; `None` only without any.
    reader: Option<ReaderKind>,
    /// When its last pass ended (or wrote this), by the wall clock: it must
    /// outlive the process.
    used_ms: u64,
    keep_secs: u32,
    files: BTreeMap<u32, Facts>,
    /// What the core is still to be told of files it accepted, by index.
    #[serde(default)]
    owed: BTreeMap<u32, AcceptedFile>,
    /// What the check of the files' sectors found, of these very files.
    #[serde(default)]
    evidence: Option<DiscEvidence>,
    /// The disc was read once more after a failed check, and what came of it.
    #[serde(default)]
    reread: Option<Reread>,
    /// The reader that began [`IMAGE`] and is to go on with it.
    #[serde(default)]
    image: Option<ReaderKind>,
}

impl Manifest {
    /// It is not worth keeping.
    fn is_empty(&self) -> bool {
        self.files.is_empty() && self.owed.is_empty() && self.image.is_none()
    }
}

/// A file kept, with the hashes of its chunks.
#[derive(Debug, Clone)]
pub(super) struct KeptFile {
    pub size: u64,
    pub crc: u64,
    pub damage: Damage,
    pub hashes_unverified: bool,
    pub title: Option<u32>,
    /// The core accepted it and its data is gone from here.
    pub sent: bool,
    pub standing: Standing,
    pub map: Arc<ChunkMap>,
}

/// Where the data of file `index` of the read kept in `dir` is.
pub(super) fn data_path(dir: &Path, index: u32) -> PathBuf {
    dir.join(data_name(index))
}

pub(super) fn data_name(index: u32) -> String {
    format!("f{index}")
}

fn map_name(index: u32) -> String {
    format!("f{index}.map")
}

/// Whether `name` is one this module gives a file of a read.
fn is_ours(name: &str) -> bool {
    if name == IMAGE {
        return true;
    }
    let index = name.strip_prefix('f').map(|n| n.strip_suffix(".map").or_else(|| n.strip_suffix(".tmp")).unwrap_or(n));
    index.is_some_and(|n| n.parse::<u32>().is_ok_and(|i| i.to_string() == n))
}

/// Remove the regular files of `dir` that this module names, but for those to
/// `keep`.
fn remove_ours(dir: &Path, keep: impl Fn(&str) -> bool) -> io::Result<()> {
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let name = e.file_name();
        let Some(name) = name.to_str().filter(|n| is_ours(n) && !keep(n)) else { continue };
        if e.file_type()?.is_file() {
            remove_named(dir, name)?;
        }
    }
    Ok(())
}

/// Who uses a read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Use {
    Free,
    /// One pass, or this module, which may change what is in its folder.
    Alone,
    /// This many passes, one at least, that only read its files.
    Shared(u32),
}

/// A read in the folder, as known in memory.
#[derive(Debug, Clone, Copy)]
struct Entry {
    /// Bytes of data `read.json` names.
    named: u64,
    /// Bytes taken in and not named yet.
    loose: u64,
    /// Bytes of the image begun, when it was last looked at.
    image: u64,
    /// `read.json` names no file and no image and owes the core no word.
    empty: bool,
    /// `read.json` was read, or is known not to be there. Until then nothing
    /// above is known, and the read does not go for them.
    known: bool,
    /// When its last pass ended, by the wall clock.
    used_ms: u64,
    /// It lapses this long after `rested`.
    left: Duration,
    rested: Instant,
    using: Use,
    /// To be removed as soon as no pass uses it.
    over: bool,
}

impl Entry {
    fn unknown() -> Self {
        Self {
            named: 0,
            loose: 0,
            image: 0,
            empty: true,
            known: false,
            used_ms: 0,
            left: Duration::ZERO,
            rested: Instant::now(),
            using: Use::Free,
            over: false,
        }
    }

    /// What `manifest` says at `now_ms`; without one the read holds nothing.
    fn of(manifest: Option<&Manifest>, now_ms: u64) -> Self {
        let Some(m) = manifest else { return Self { known: true, over: true, ..Self::unknown() } };
        let kept_ms = now_ms.saturating_sub(m.used_ms);
        Self {
            named: bytes_of(m),
            empty: m.is_empty(),
            known: true,
            used_ms: m.used_ms,
            left: Duration::from_secs(m.keep_secs.into()).saturating_sub(Duration::from_millis(kept_ms)),
            over: m.is_empty(),
            ..Self::unknown()
        }
    }

    /// [`Self::of`], with the image `manifest` names in `dir`.
    fn at(dir: &Path, manifest: Option<&Manifest>, now_ms: u64) -> Self {
        let image = if manifest.is_some_and(|m| m.image.is_some()) { image_length(dir).unwrap_or(0) } else { 0 };
        Self { image, ..Self::of(manifest, now_ms) }
    }

    fn bytes(&self) -> u64 {
        self.named.saturating_add(self.loose).saturating_add(self.image)
    }

    fn idle(&self) -> bool {
        self.using == Use::Free
    }

    /// How long until it lapses.
    fn lapses_in(&self, now: Instant) -> Duration {
        self.left.saturating_sub(now.saturating_duration_since(self.rested))
    }
}

/// The reads this worker keeps.
pub(super) struct KeptReads {
    root: PathBuf,
    reads: Mutex<HashMap<ReadId, Entry>>,
    /// Held while room is made, so two that need it do not both remove reads
    /// for the same shortage.
    making: Mutex<()>,
    /// A read stopped being used, or is to go: look again at what lapses.
    changed: Notify,
    /// A read may be taken up again.
    freed: Notify,
}

impl KeptReads {
    /// The reads a previous process left under `scratch`. Run once, holding
    /// the scratch lock, before any pass. A folder that holds nothing is
    /// removed at the first [`Self::sweep`].
    pub fn load(scratch: &Path) -> Self {
        let root = scratch.join(ROOT);
        let now_ms = crate::logging::now_ms();
        let mut reads = HashMap::new();
        let entries = check_owned_dir(&root).and_then(|()| std::fs::read_dir(&root)).into_iter().flatten().flatten();
        for e in entries {
            let Some(id) = e.file_name().to_str().and_then(|n| n.parse::<ReadId>().ok()) else { continue };
            if check_owned_dir(&e.path()).is_err() {
                continue;
            }
            reads.insert(id, read_manifest(&e.path()).map_or(Entry::unknown(), |m| Entry::at(&e.path(), m.as_ref(), now_ms)));
        }
        Self { root, reads: Mutex::new(reads), making: Mutex::default(), changed: Notify::new(), freed: Notify::new() }
    }

    /// Bytes of scratch the reads take.
    pub fn bytes(&self) -> u64 {
        self.reads.locked().values().map(Entry::bytes).sum()
    }

    /// Bytes of the reads no pass uses, which make way before a pass fails
    /// for lack of room.
    pub fn idle_bytes(&self) -> u64 {
        self.reads.locked().values().filter(|e| e.idle()).map(Entry::bytes).sum()
    }

    fn dir(&self, id: ReadId) -> PathBuf {
        self.root.join(id.to_string())
    }

    /// The core needs these no longer. One a pass uses goes when it ends.
    pub fn release(&self, ids: &[ReadId]) {
        let mut reads = self.reads.locked();
        for id in ids {
            if let Some(e) = reads.get_mut(id) {
                e.over = true;
            }
        }
        drop(reads);
        self.changed.notify_waiters();
    }

    /// Remove the reads that are over or have lapsed at `now`, and look again
    /// at those that could not be read. Blocks. The time until the next one is
    /// due, if any is kept.
    pub fn sweep(&self, now: Instant) -> Option<Duration> {
        let idle =
            |due: &dyn Fn(&Entry) -> bool| -> Vec<ReadId> { self.reads.locked().iter().filter(|(_, e)| e.idle() && due(e)).map(|(id, _)| *id).collect() };
        for id in idle(&|e| !e.known && !e.over) {
            self.look_again(id);
        }
        for id in idle(&|e| e.over || e.known && e.lapses_in(now).is_zero()) {
            self.remove(id);
        }
        let reads = self.reads.locked();
        reads.values().filter(|e| e.idle()).map(|e| if e.over || !e.known { LOOK_AGAIN } else { e.lapses_in(now) }).min()
    }

    /// Sweep whenever a read lapses or is released, until `stop`.
    pub async fn watch(self: Arc<Self>, stop: CancellationToken) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let me = self.clone();
            let next = tokio::task::spawn_blocking(move || me.sweep(Instant::now())).await.unwrap_or(Some(LOOK_AGAIN));
            let lapse = async {
                match next {
                    Some(d) => tokio::time::sleep(d).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = lapse => {}
                _ = changed => {}
                _ = stop.cancelled() => return,
            }
        }
    }

    /// Mark read `id` used, so no pass takes it up meanwhile. `false` when a
    /// pass uses it or it is gone.
    fn hold(&self, id: ReadId) -> bool {
        match self.reads.locked().get_mut(&id) {
            Some(e) if e.idle() => {
                e.using = Use::Alone;
                true
            }
            _ => false,
        }
    }

    /// Read the `read.json` of `id` that could not be read before.
    fn look_again(&self, id: ReadId) {
        if !self.hold(id) {
            return;
        }
        let dir = self.dir(id);
        let found = read_manifest(&dir).map_or(Entry::unknown(), |m| Entry::at(&dir, m.as_ref(), crate::logging::now_ms()));
        if let Some(e) = self.reads.locked().get_mut(&id) {
            let over = e.over;
            *e = found;
            e.over |= over;
        }
        self.freed.notify_waiters();
    }

    /// Remove read `id` unless a pass uses it. `true` when it is gone.
    fn remove(&self, id: ReadId) -> bool {
        if !self.hold(id) {
            return false;
        }
        let gone = self.remove_folder(id).is_ok();
        let mut reads = self.reads.locked();
        if gone {
            reads.remove(&id);
        } else if let Some(e) = reads.get_mut(&id) {
            (e.using, e.over) = (Use::Free, true);
        }
        drop(reads);
        self.freed.notify_waiters();
        gone
    }

    /// Take the data of read `id` for its room, unless a pass uses it. The
    /// whole read goes but for what the core was not told yet, with the hashes
    /// of the files it accepted. `false` when nothing went.
    fn give_up(&self, id: ReadId) -> bool {
        if !self.hold(id) {
            return false;
        }
        let left = self.strip(id);
        if let Some(e) = self.reads.locked().get_mut(&id) {
            match &left {
                Some(m) => *e = Entry::of(Some(m), crate::logging::now_ms()),
                None => e.using = Use::Free,
            }
        }
        // Without a word owed, or when that cannot be kept alone.
        let gone = left.is_some() || self.remove(id);
        self.freed.notify_waiters();
        gone
    }

    /// Leave of read `id` only what the core was not told yet; `None` when
    /// there is no such thing or it failed.
    fn strip(&self, id: ReadId) -> Option<Manifest> {
        let dir = self.dir(id);
        check_owned_dir(&self.root).and_then(|()| check_owned_dir(&dir)).ok()?;
        let mut m = read_manifest(&dir).ok().flatten().filter(|m| !m.owed.is_empty())?;
        m.files.retain(|_, f| f.sent);
        m.image = None;
        write_private(&dir.join(MANIFEST), &serde_json::to_vec(&m).ok()?).ok()?;
        let named: HashSet<String> = m.files.keys().map(|&i| map_name(i)).collect();
        remove_ours(&dir, |name| named.contains(name)).ok()?;
        Some(m)
    }

    /// Remove the files of `id`, only when its folder and the reads' folder
    /// are real folders of this user, then the folder unless something else is
    /// in it. `read.json` goes first, so a removal cut short leaves a folder
    /// that holds nothing.
    fn remove_folder(&self, id: ReadId) -> io::Result<()> {
        let dir = self.dir(id);
        check_owned_dir(&self.root)?;
        match check_owned_dir(&dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            r => r?,
        }
        remove_named(&dir, MANIFEST)?;
        remove_named(&dir, MANIFEST_TMP)?;
        remove_ours(&dir, |_| false)?;
        match std::fs::remove_dir(&dir) {
            Err(e) if !matches!(e.kind(), io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::NotFound) => Err(e),
            _ => Ok(()),
        }
    }

    /// Call only when a read or an encode fails unless `need` bytes are free.
    /// While `free` says fewer are, remove the reads no pass uses, the longest
    /// unused first, and ask it again after each. Removes none when there is
    /// room, and none when all of them would not be enough. Returns the bytes
    /// free in the end, when they can be told. Blocks.
    pub fn make_room(&self, need: u64, free: impl Fn() -> Option<u64>) -> Option<u64> {
        let _one = self.making.locked();
        let settled = |enough: u64| {
            let mut now = free()?;
            for _ in 0..SETTLES {
                if now >= enough {
                    break;
                }
                std::thread::sleep(SETTLE);
                now = free()?;
            }
            Some(now)
        };
        let mut now = settled(need)?;
        if now >= need {
            return Some(now);
        }
        let mut idle: Vec<(ReadId, Entry)> = self.reads.locked().iter().filter(|(_, e)| e.idle() && e.bytes() > 0).map(|(id, e)| (*id, *e)).collect();
        idle.sort_by_key(|(_, e)| e.used_ms);
        if idle.iter().fold(now, |n, (_, e)| n.saturating_add(e.bytes())) < need {
            return Some(now);
        }
        for (id, e) in idle {
            if now >= need {
                break;
            }
            if self.give_up(id) {
                now = settled(need.min(now.saturating_add(e.bytes())))?;
            }
        }
        Some(now)
    }

    /// Take read `id` up for one pass, once no other pass uses it: at most
    /// for `wait`, or until `stop`.
    pub async fn open(self: &Arc<Self>, id: ReadId, keep_secs: u32, wait: Duration, stop: &CancellationToken) -> Result<KeptCopy, KeptError> {
        let claim = self.once_free(wait, stop, || self.claim(id)).await?;
        Ok(tokio::task::spawn_blocking(move || KeptCopy::load(claim, Some(keep_secs))).await.map_err(|_| KeptError::TaskFailed)??)
    }

    /// Take read `id` up to read its files, beside any other pass that does,
    /// but only when it is kept: no read is begun and none makes way for it. It
    /// is kept on for as long as its reader's pass asked. `None`: it is not
    /// kept, or was released.
    ///
    /// The first of the passes puts the folder in order alone, as
    /// [`Self::open`] does, and only then shares it. How many share a read is
    /// bounded by the jobs the worker holds, one per resource. [`Self::open`]
    /// waits for all of them.
    pub async fn open_kept(self: &Arc<Self>, id: ReadId, wait: Duration, stop: &CancellationToken) -> Result<Option<KeptCopy>, KeptError> {
        let Some(claim) = self.once_free(wait, stop, || self.claim_kept(id)).await? else { return Ok(None) };
        let load = move || {
            let mut copy = KeptCopy::load(claim, None)?;
            copy.claim.share();
            Ok::<_, io::Error>(copy)
        };
        Ok(Some(tokio::task::spawn_blocking(load).await.map_err(|_| KeptError::TaskFailed)??))
    }

    /// What `take` gives, asked again whenever a read may be taken up: at most
    /// for `wait`, or until `stop`.
    async fn once_free<T>(&self, wait: Duration, stop: &CancellationToken, take: impl Fn() -> Option<T>) -> Result<T, KeptError> {
        let taken = async {
            loop {
                let freed = self.freed.notified();
                tokio::pin!(freed);
                freed.as_mut().enable();
                if let Some(taken) = take() {
                    return taken;
                }
                freed.await;
            }
        };
        tokio::select! {
            t = tokio::time::timeout(wait, taken) => t.map_err(|_| KeptError::InUse),
            _ = stop.cancelled() => Err(KeptError::Stopped),
        }
    }

    fn claim(self: &Arc<Self>, id: ReadId) -> Option<Claim> {
        let mut reads = self.reads.locked();
        let e = reads.entry(id).or_insert_with(Entry::unknown);
        if !e.idle() {
            return None;
        }
        (e.using, e.over) = (Use::Alone, false);
        Some(Claim { reads: self.clone(), id, shared: false })
    }

    /// Read `id` for a pass that only reads its files: alone when it is the
    /// first, else shared. `Some(None)`: it is not kept, or was released.
    fn claim_kept(self: &Arc<Self>, id: ReadId) -> Option<Option<Claim>> {
        let mut reads = self.reads.locked();
        let Some(e) = reads.get_mut(&id).filter(|e| !e.over) else { return Some(None) };
        let shared = match e.using {
            Use::Free => {
                e.using = Use::Alone;
                false
            }
            Use::Alone => return None,
            Use::Shared(n) => {
                e.using = Use::Shared(n.checked_add(1)?);
                true
            }
        };
        Some(Some(Claim { reads: self.clone(), id, shared }))
    }
}

/// The use of a read by one pass; it ends when this is dropped.
struct Claim {
    reads: Arc<KeptReads>,
    id: ReadId,
    /// Others may use it too, so nothing in its folder is changed.
    shared: bool,
}

impl Claim {
    fn update(&self, f: impl FnOnce(&mut Entry)) {
        if let Some(e) = self.reads.reads.locked().get_mut(&self.id) {
            f(e);
        }
    }

    /// Let others that only read its files use it from now on.
    fn share(&mut self) {
        if !std::mem::replace(&mut self.shared, true) {
            self.update(|e| e.using = Use::Shared(1));
            self.reads.freed.notify_waiters();
        }
    }

    /// Use it alone again. `false` while another pass shares it.
    fn unshare(&mut self) -> bool {
        if self.shared {
            let mut alone = false;
            self.update(|e| {
                if e.using == Use::Shared(1) {
                    (e.using, alone) = (Use::Alone, true);
                }
            });
            self.shared = !alone;
        }
        !self.shared
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let mut left = false;
        self.update(|e| match e.using {
            Use::Shared(n) if n > 1 => (e.using, left) = (Use::Shared(n - 1), true),
            _ => {
                (e.using, e.rested) = (Use::Free, Instant::now());
                // A read with no whole file is not worth keeping.
                e.over |= e.known && e.empty;
            }
        });
        if left {
            return;
        }
        self.reads.freed.notify_waiters();
        self.reads.changed.notify_waiters();
    }
}

fn read_bounded(dir: &Path, name: &str, max: u64) -> io::Result<Vec<u8>> {
    let (file, length) = in_tree::open(dir, name)?;
    if length > max {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut out = Vec::new();
    file.take(max).read_to_end(&mut out)?;
    Ok(out)
}

/// The `read.json` of `dir`; `None` when there is none or it does not decode.
fn read_manifest(dir: &Path) -> io::Result<Option<Manifest>> {
    let Some(json) = there(read_bounded(dir, MANIFEST, MAX_MANIFEST))? else { return Ok(None) };
    let sound = |m: &Manifest| {
        let listed = |i: &u32| (*i as usize) < MAX_DISC_FILES;
        m.reader.map_or(m.files.is_empty(), |r| r != ReaderKind::Unknown)
            && m.image != Some(ReaderKind::Unknown)
            && m.files.keys().all(listed)
            && m.owed.iter().all(|(i, said)| listed(i) && *i == said.index)
            && m.evidence.as_ref().is_none_or(|e| e.validate().is_ok())
    };
    Ok(serde_json::from_slice(&json).ok().filter(sound))
}

/// `None` for what is not there or longer than it may be; any other error says
/// nothing about it and is returned.
fn there<T>(read: io::Result<T>) -> io::Result<Option<T>> {
    match read {
        Ok(v) => Ok(Some(v)),
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::InvalidData) => Ok(None),
        Err(e) => Err(e),
    }
}

/// How long the image begun in `dir` is.
fn image_length(dir: &Path) -> io::Result<u64> {
    in_tree::open(dir, IMAGE).map(|(_, length)| length)
}

/// The bytes of data `m` names.
fn bytes_of(m: &Manifest) -> u64 {
    m.files.values().filter(|f| !f.sent).fold(0, |n, f| n.saturating_add(f.size))
}

/// Remove `name` from `dir`, when it is there.
fn remove_named(dir: &Path, name: &str) -> io::Result<()> {
    match std::fs::remove_file(dir.join(name)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// One read, taken up by one pass.
pub(super) struct KeptCopy {
    claim: Claim,
    dir: PathBuf,
    keep_secs: u32,
    reader: Option<ReaderKind>,
    /// Files that are whole, by index: `read.json` names exactly these.
    files: BTreeMap<u32, KeptFile>,
    /// What the core is still to be told of files it accepted, by index.
    owed: BTreeMap<u32, AcceptedFile>,
    /// `owed` changed since `read.json` was written.
    unsaved: bool,
    evidence: Option<DiscEvidence>,
    reread: Option<Reread>,
    /// The reader that began the image, and how long that was when it was last
    /// looked at.
    image: Option<(ReaderKind, u64)>,
    /// Files `read.json` named that are not there or not of their length.
    lost: u32,
}

impl KeptCopy {
    /// `keep_secs`: how long it is kept from now on; `None` for a read that is
    /// kept already, as long as before.
    fn load(claim: Claim, keep_secs: Option<u32>) -> io::Result<Self> {
        let over_limit = {
            let reads = claim.reads.reads.locked();
            // The one taken up just now is in use and stays.
            let oldest = || reads.iter().filter(|(_, e)| e.idle() && e.known).min_by_key(|(_, e)| e.used_ms).map(|(id, _)| *id);
            if keep_secs.is_some() && reads.len() > MAX_READS { oldest() } else { None }
        };
        if let Some(id) = over_limit {
            claim.reads.remove(id);
        }
        let dir = claim.reads.dir(claim.id);
        private_dir(&claim.reads.root)?;
        private_dir(&dir)?;
        let manifest = read_manifest(&dir)?;
        let keep_secs = keep_secs.or(manifest.as_ref().map(|m| m.keep_secs)).unwrap_or(0);
        let (reader, named, owed, evidence, reread, image) =
            manifest.map_or_else(Default::default, |m| (m.reader, m.files, m.owed, m.evidence, m.reread, m.image));
        // One named and not there was not begun.
        let image = match image {
            Some(by) => there(image_length(&dir))?.map(|length| (by, length)),
            None => None,
        };
        let (mut files, mut lost) = (BTreeMap::new(), 0);
        for (index, f) in named {
            let whole = f.sent || there(in_tree::open(&dir, &data_name(index)))?.is_some_and(|(_, length)| length == f.size);
            let map = match max_map_bytes(f.size) {
                Some(max) => there(read_bounded(&dir, &map_name(index), max as u64))?.and_then(|b| ChunkMap::decode(&b)),
                None => None,
            };
            match map.filter(|m| whole && m.whole() && m.size() == FileSize::Known(f.size)) {
                Some(map) => {
                    let (map, hashes_unverified) = (Arc::new(map), f.hashes_unverified);
                    files.insert(
                        index,
                        KeptFile { size: f.size, crc: f.crc, damage: f.damage, hashes_unverified, title: f.title, sent: f.sent, standing: f.standing, map },
                    );
                }
                None => lost += 1,
            }
        }
        let evidence = evidence.filter(|_| lost == 0);
        let copy = Self { claim, dir, keep_secs, reader, files, owed, unsaved: false, evidence, reread, image, lost };
        if copy.claim.shared {
            // The first of those that share it put the folder in order.
            return Ok(copy);
        }
        // Files of a pass that ended before `read.json` named them.
        copy.remove_unnamed()?;
        if lost > 0 {
            copy.write(&copy.manifest())?;
        }
        let (named, image, empty) = (copy.bytes(), copy.image_bytes(), copy.is_empty());
        copy.claim.update(|e| (e.named, e.loose, e.image, e.empty, e.known, e.left) = (named, 0, image, empty, true, Duration::from_secs(keep_secs.into())));
        Ok(copy)
    }

    /// Remove the files of this read that it does not name.
    fn remove_unnamed(&self) -> io::Result<()> {
        let files = self.files.iter().flat_map(|(&i, f)| [Some(map_name(i)), (!f.sent).then(|| data_name(i))]).flatten();
        let named: HashSet<String> = files.chain(self.image.map(|_| IMAGE.to_owned())).collect();
        remove_ours(&self.dir, |name| named.contains(name))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The reader that made the files kept.
    pub fn reader(&self) -> Option<ReaderKind> {
        self.reader
    }

    pub fn files(&self) -> &BTreeMap<u32, KeptFile> {
        &self.files
    }

    /// Files found missing or cut short when the read was taken up.
    pub fn lost(&self) -> u32 {
        self.lost
    }

    /// The bytes of data named.
    pub fn bytes(&self) -> u64 {
        self.files.values().filter(|f| !f.sent).fold(0, |n, f| n.saturating_add(f.size))
    }

    /// The bytes of the image begun, when it was last looked at.
    pub fn image_bytes(&self) -> u64 {
        self.image.map_or(0, |(_, length)| length)
    }

    /// `reader` is to write an image of the disc at [`IMAGE`] of this folder,
    /// on from where it was cut off, which `settle` makes fit for that and
    /// tells the length of. One another reader began goes. How long what is
    /// there is. Blocks.
    pub fn begin_image(&mut self, reader: ReaderKind, settle: impl FnOnce(&Path) -> io::Result<u64>) -> io::Result<u64> {
        if self.image.is_none_or(|(by, _)| by != reader) {
            self.drop_image()?;
            // One no reader is known of.
            remove_named(&self.dir, IMAGE)?;
        }
        let length = settle(&self.dir.join(IMAGE))?;
        // Named before there is anything of it, so none is left unnamed.
        self.image = Some((reader, length));
        self.save()?;
        self.claim.update(|e| e.image = length);
        Ok(length)
    }

    /// The image is of no more use: stop naming it, then remove it. Blocks.
    pub fn drop_image(&mut self) -> io::Result<()> {
        if self.image.take().is_none() {
            return Ok(());
        }
        self.save()?;
        self.claim.update(|e| e.image = 0);
        remove_named(&self.dir, IMAGE)
    }

    /// Its reader ended: see what there is of the image now. Blocks.
    pub fn measure_image(&mut self) -> io::Result<()> {
        let Some((reader, _)) = self.image else { return Ok(()) };
        match there(image_length(&self.dir))? {
            // The files were taken out of it, or it was never written.
            None | Some(0) => self.drop_image(),
            Some(length) => {
                self.image = Some((reader, length));
                self.claim.update(|e| e.image = length);
                Ok(())
            }
        }
    }

    /// Count `length` bytes being taken in, until they are named or cleared.
    pub fn count(&self, length: u64) {
        self.claim.update(|e| e.loose = e.loose.saturating_add(length));
    }

    /// They were not taken in after all.
    pub fn uncount(&self, length: u64) {
        self.claim.update(|e| e.loose = e.loose.saturating_sub(length));
    }

    /// Every file held whole, as a report names it, in listing order. One whose
    /// data went is not held.
    pub fn held(&self) -> Vec<AcceptedFile> {
        let Some(reader) = self.reader else { return Vec::new() };
        let held = |(&index, f): (&u32, &KeptFile)| {
            Some(AcceptedFile {
                index,
                blake3: f.map.root().filter(|_| !f.sent)?,
                reader,
                unreadable: f.damage.told(),
                hashes_unverified: f.hashes_unverified,
                provisional: f.standing.open(),
                reads_disagree: f.standing == Standing::Disagrees,
            })
        };
        self.files.iter().filter_map(held).collect()
    }

    /// Whether kept file `index` still holds the bytes of `map`, chunk by
    /// chunk; `false` too when `stop` cut the look short. Blocks for as long
    /// as the file takes to read.
    pub fn still_whole(dir: &Path, index: u32, map: &ChunkMap, stop: &CancellationToken) -> bool {
        let Ok((file, length)) = in_tree::open(dir, &data_name(index)) else { return false };
        map.size() == FileSize::Known(length) && hash_open(&file, length, stop).is_ok_and(|(found, _)| found == *map)
    }

    /// Open a kept file for its upload.
    pub fn data(dir: &Path, index: u32) -> io::Result<File> {
        in_tree::open(dir, &data_name(index)).map(|(file, _)| file)
    }

    fn manifest(&self) -> Manifest {
        let facts = |f: &KeptFile| Facts {
            size: f.size,
            crc: f.crc,
            damage: f.damage,
            hashes_unverified: f.hashes_unverified,
            title: f.title,
            sent: f.sent,
            standing: f.standing,
        };
        let files = self.files.iter().map(|(&i, f)| (i, facts(f))).collect();
        let used_ms = crate::logging::now_ms();
        Manifest {
            reader: self.reader,
            used_ms,
            keep_secs: self.keep_secs,
            files,
            owed: self.owed.clone(),
            evidence: self.evidence.clone(),
            reread: self.reread,
            image: self.image.map(|(by, _)| by),
        }
    }

    /// Nothing in it is worth keeping.
    fn is_empty(&self) -> bool {
        self.files.is_empty() && self.owed.is_empty() && self.image.is_none()
    }

    /// Write `read.json` as this is now.
    fn save(&mut self) -> io::Result<()> {
        self.write(&self.manifest())?;
        self.unsaved = false;
        Ok(())
    }

    fn write(&self, m: &Manifest) -> io::Result<()> {
        write_private(&self.dir.join(MANIFEST), &serde_json::to_vec(m)?)?;
        self.claim.update(|e| (e.named, e.empty, e.used_ms) = (bytes_of(m), m.is_empty(), m.used_ms));
        Ok(())
    }

    /// Run `f` on this read off the async runtime.
    pub async fn off<T: Send + 'static>(copy: &mut Option<Self>, f: impl FnOnce(&mut Self) -> io::Result<T> + Send + 'static) -> Result<T, KeptError> {
        let mut own = copy.take().ok_or(KeptError::TaskFailed)?;
        let (own, r) = tokio::task::spawn_blocking(move || {
            let r = f(&mut own);
            (own, r)
        })
        .await
        .map_err(|_| KeptError::TaskFailed)?;
        *copy = Some(own);
        Ok(r?)
    }

    /// Name these files as whole beside those kept, made by `reader`. Files
    /// of another reader are forgotten: two readers' files never mix. Blocks.
    pub fn keep(&mut self, reader: ReaderKind, files: BTreeMap<u32, KeptFile>) -> io::Result<()> {
        if self.reader != Some(reader) || self.files.is_empty() {
            let others: Vec<u32> = self.files.keys().copied().filter(|i| !files.contains_key(i)).collect();
            self.forget(&others)?;
            self.reader = Some(reader);
        }
        self.files.extend(files);
        self.save()?;
        self.claim.update(|e| e.loose = 0);
        Ok(())
    }

    /// The core accepted `file`, made by `reader`, as file `index`: note how
    /// well it was read. A file not named yet is one whose reader still runs,
    /// so its damage is on the disk when this returns; that of a named one is
    /// already. When its room is `done_with`, it stays named and its data goes.
    /// Blocks.
    pub fn accepted(&mut self, index: u32, file: &KeptFile, reader: ReaderKind, done_with: bool) -> io::Result<()> {
        let named = self.files.get(&index).map(|f| f.standing);
        let provisional = named.is_none_or(Standing::open);
        if let Some(blake3) = file.map.root() {
            let (unreadable, hashes_unverified) = (file.damage.told(), file.hashes_unverified);
            let reads_disagree = named == Some(Standing::Disagrees);
            self.note(AcceptedFile { index, blake3, reader, unreadable, hashes_unverified, provisional, reads_disagree });
        }
        if done_with {
            self.sent(index)
        } else if named.is_none() && file.damage != Damage::None {
            self.save()
        } else {
            Ok(())
        }
    }

    fn note(&mut self, said: AcceptedFile) {
        let said = self.owed.get(&said.index).map_or(said, |earlier| said.after(earlier));
        if self.owed.insert(said.index, said) != Some(said) {
            self.unsaved = true;
        }
    }

    /// What its reader said of accepted file `index` as it ended; `last` when
    /// it ended done, so that this is its last word. In memory until the next
    /// write.
    pub fn settle(&mut self, index: u32, damage: Damage, hashes_unverified: bool, last: bool) {
        if let Some(&earlier) = self.owed.get(&index) {
            self.note(AcceptedFile { unreadable: damage.told(), hashes_unverified, provisional: !last, ..earlier });
        }
    }

    /// A second read of kept file `index` ended with it. In memory until the next write.
    pub fn compared(&mut self, index: u32, compared: Compared) {
        let Some(file) = self.files.get_mut(&index).filter(|f| f.standing != Standing::Disagrees) else { return };
        match compared {
            Compared::Stands { damage, hashes_unverified } => {
                (file.damage, file.standing) = (damage, Standing::Settled);
                file.hashes_unverified |= hashes_unverified;
                let hashes_unverified = file.hashes_unverified;
                self.settle(index, damage, hashes_unverified, true);
            }
            Compared::Other => {
                (file.damage, file.standing) = (Damage::Unplaced, Standing::Disagrees);
                if let Some(&earlier) = self.owed.get(&index) {
                    self.note(AcceptedFile { unreadable: Damage::Unplaced.told(), provisional: false, reads_disagree: true, ..earlier });
                }
            }
        }
        self.unsaved = true;
    }

    /// What the check of the files' sectors found, when these files had one.
    pub fn evidence(&self) -> Option<&DiscEvidence> {
        self.evidence.as_ref()
    }

    /// What came of reading the disc once more after a failed check.
    pub fn reread(&self) -> Option<Reread> {
        self.reread
    }

    /// The files are not the ones the check looked at, or their readers' words
    /// changed. In memory until the next write.
    pub fn unwalk(&mut self) {
        self.unsaved |= self.evidence.take().is_some();
    }

    /// The disc was read once more, and this came of it. In memory until the
    /// next write.
    pub fn read_again(&mut self, came: Reread) {
        (self.reread, self.unsaved) = (Some(came), true);
    }

    /// The check of the files' sectors found this; the disc is to be read once
    /// more for those `doubted`. Two reads that disagree still do. Blocks.
    pub fn walked(&mut self, evidence: DiscEvidence, doubted: &BTreeSet<u32>) -> io::Result<()> {
        for found in &evidence.files {
            let Some(file) = self.files.get_mut(&found.file).filter(|f| f.standing != Standing::Disagrees) else { continue };
            file.damage = file.damage.with(found);
            if doubted.contains(&found.file) {
                file.standing = Standing::Doubted;
            }
            let (damage, hashes_unverified, last) = (file.damage, file.hashes_unverified, !file.standing.open());
            self.settle(found.file, damage, hashes_unverified, last);
        }
        self.evidence = Some(DiscEvidence { reread: self.reread, ..evidence });
        self.save()
    }

    /// The disc is not read once more after all, for `why`: what the check
    /// found stands. Blocks.
    pub fn stand(&mut self, why: Reread) -> io::Result<()> {
        for file in self.files.values_mut().filter(|f| f.standing == Standing::Doubted) {
            file.standing = Standing::Settled;
        }
        self.reread = Some(why);
        if let Some(evidence) = &mut self.evidence {
            evidence.reread = Some(why);
        }
        self.save()
    }

    /// What is known of the damage of accepted file `index`.
    pub fn told(&self, index: u32) -> Option<Damage> {
        self.owed.get(&index).map(|f| f.unreadable.map_or(Damage::None, |d| Damage::of(d.bytes)))
    }

    /// What the core is still to be told, in listing order. On the disk when
    /// [`Self::save_owed`] returned.
    pub fn owed(&self) -> Vec<AcceptedFile> {
        self.owed.values().copied().collect()
    }

    /// Blocks.
    pub fn save_owed(&mut self) -> io::Result<()> {
        if self.unsaved { self.save() } else { Ok(()) }
    }

    /// File `index` stays named, and its data goes.
    fn sent(&mut self, index: u32) -> io::Result<()> {
        let Some(file) = self.files.get_mut(&index) else { return Ok(()) };
        if !std::mem::replace(&mut file.sent, true) || self.unsaved {
            self.save()?;
        }
        remove_named(&self.dir, &data_name(index))
    }

    /// Forget every file, and remove those taken in and never named, for a
    /// reader that writes them all. An image begun stays. Blocks.
    pub fn clear(&mut self) -> io::Result<()> {
        (self.evidence, self.reread) = (None, None);
        if !std::mem::take(&mut self.files).is_empty() {
            self.save()?;
        }
        self.remove_unnamed()?;
        self.claim.update(|e| e.loose = 0);
        Ok(())
    }

    /// Stop naming these files, then remove them. Blocks.
    pub fn forget(&mut self, indexes: &[u32]) -> io::Result<()> {
        let before = self.files.len();
        self.files.retain(|i, _| !indexes.contains(i));
        if self.files.len() == before {
            return Ok(());
        }
        self.evidence = None;
        self.save()?;
        indexes.iter().try_for_each(|&i| remove_named(&self.dir, &data_name(i)).and_then(|()| remove_named(&self.dir, &map_name(i))))
    }

    /// The pass is over; `heard` when its report, which said all of
    /// [`Self::owed`], was answered. A read whose files were all `delivered`
    /// goes once that was heard, and so does one with nothing left; any other
    /// is kept for `keep_secs` from now. While another pass shares it, this one
    /// only leaves. Blocks.
    pub fn close(mut self, delivered: bool, heard: bool) {
        if !self.claim.unshare() {
            return;
        }
        if heard {
            self.owed.clear();
        }
        if delivered && heard || self.is_empty() {
            self.claim.update(|e| e.over = true);
        } else {
            // Without it the time counts from the last write, after a restart.
            let _ = self.save();
            // What stays behind is still counted, and goes when the read is
            // next taken up.
            if self.remove_unnamed().is_ok() {
                self.claim.update(|e| e.loose = 0);
            }
        }
        let reads = self.claim.reads.clone();
        drop(self);
        reads.sweep(Instant::now());
    }
}

/// What a second read of a kept file gave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Compared {
    /// The kept bytes stand, and this is known of them now.
    Stands {
        damage: Damage,
        hashes_unverified: bool,
    },
    Other,
}

/// Why [`take_in`] took nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NotTaken {
    /// The file is this long instead.
    Length(u64),
    /// It cannot be opened as a regular file.
    Unopened(io::ErrorKind),
    Stopped,
    /// The scratch folder failed.
    Scratch(io::ErrorKind),
}

/// Move file `path` of `tree` into `dir` as file `index`, `length` bytes
/// long, with its chunks' hashes, all of it on the disk when this returns.
/// `read.json` must not name it yet. Blocks for as long as the file takes to read.
pub(super) fn take_in(dir: &Path, index: u32, tree: &Path, path: &str, length: u64, stop: &CancellationToken) -> Result<KeptFile, NotTaken> {
    let (file, found) = in_tree::open(tree, path).map_err(|e| NotTaken::Unopened(e.kind()))?;
    // Windows moves no file this process holds open.
    drop(file);
    if found != length {
        return Err(NotTaken::Length(found));
    }
    let data = data_name(index);
    let taken = remove_named(dir, &data)
        .and_then(|()| in_tree::move_to(tree, path, &dir.join(&data)))
        .and_then(|()| hash(dir, &data, length, stop))
        .and_then(|(map, crc)| write_private(&dir.join(map_name(index)), &map.encode()).map(|()| (map, crc)));
    match taken {
        Ok((map, crc)) => Ok(KeptFile {
            size: length,
            crc,
            damage: Damage::None,
            hashes_unverified: false,
            title: None,
            sent: false,
            standing: Standing::Settled,
            map: Arc::new(map),
        }),
        Err(_) if stop.is_cancelled() => Err(NotTaken::Stopped),
        Err(e) => Err(NotTaken::Scratch(e.kind())),
    }
}

/// The chunk hashes and CRC64-NVMe of file `name` of `dir`, which is then
/// synced with its folder.
fn hash(dir: &Path, name: &str, length: u64, stop: &CancellationToken) -> io::Result<(ChunkMap, u64)> {
    let (file, found) = in_tree::open(dir, name)?;
    if found != length {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let hashed = hash_open(&file, length, stop)?;
    drop(file);
    // Windows syncs only a file opened for writing.
    let path = dir.join(name);
    File::options().write(true).open(&path)?.sync_all()?;
    sync_parent(&path)?;
    Ok(hashed)
}

/// The chunk hashes and CRC64-NVMe of the first `length` bytes of `file`.
pub(super) fn hash_open(file: &File, length: u64, stop: &CancellationToken) -> io::Result<(ChunkMap, u64)> {
    hash_file(file, length, || stop.is_cancelled())
}

/// [`hash_open`], which asks `stopped` before each chunk.
pub(super) fn hash_file(file: &File, length: u64, mut stopped: impl FnMut() -> bool) -> io::Result<(ChunkMap, u64)> {
    let mut map = ChunkMap::new(length).ok_or(io::ErrorKind::InvalidData)?;
    let mut buf = Vec::new();
    let mut crc = crc64(&[]);
    for index in 0..map.chunks() {
        if stopped() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let (offset, len) = chunk_span(length, index).ok_or(io::ErrorKind::InvalidData)?;
        buf.resize(len.min(CHUNK) as usize, 0);
        read_exact_at(file, &mut buf, offset)?;
        crc = crc_turbo::checksum_combine(crc_turbo::CrcAlgorithm::Crc64Nvme, crc, crc64(&buf), len);
        map.set(index, chunk_hash(length, index, &buf));
    }
    Ok((map, crc))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u32 = 24 * 3600;
    const WHOLE_DAY: Duration = Duration::from_secs(DAY as u64);

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("scryer-worker-kept-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("tree")).unwrap();
        dir
    }

    fn id(n: u8) -> ReadId {
        format!("{n:032x}").parse().unwrap()
    }

    async fn open(reads: &Arc<KeptReads>, n: u8) -> KeptCopy {
        reads.open(id(n), DAY, Duration::from_secs(60), &CancellationToken::new()).await.unwrap()
    }

    /// Put `data` in the tree and take it in as file `index`.
    fn take(t: &Path, copy: &KeptCopy, index: u32, data: &[u8]) -> KeptFile {
        std::fs::write(t.join("tree/x"), data).unwrap();
        take_in(copy.dir(), index, &t.join("tree"), "x", data.len() as u64, &CancellationToken::new()).unwrap()
    }

    async fn keep(t: &Path, reads: &Arc<KeptReads>, n: u8, data: &[u8]) {
        let mut copy = open(reads, n).await;
        let file = take(t, &copy, 0, data);
        copy.keep(ReaderKind::FreeMkv, BTreeMap::from([(0, file)])).unwrap();
        copy.close(false, false);
    }

    #[tokio::test]
    async fn a_read_is_found_again_with_its_hashes_after_a_restart() {
        let t = temp("restart");
        let reads = Arc::new(KeptReads::load(&t));
        let data = vec![7; CHUNK as usize + 9];
        let mut copy = open(&reads, 1).await;
        let mut file = take(&t, &copy, 3, &data);
        assert!(!t.join("tree/x").exists(), "moved, not copied");
        (file.damage, file.hashes_unverified) = (Damage::Unplaced, true);
        copy.keep(ReaderKind::MakeMkv, BTreeMap::from([(3, file)])).unwrap();
        // One taken in and never named, as a pass cut short leaves it.
        take(&t, &copy, 4, b"unnamed");
        drop(copy);

        let reads = Arc::new(KeptReads::load(&t));
        assert_eq!(reads.bytes(), data.len() as u64);
        let copy = open(&reads, 1).await;
        assert_eq!((copy.reader(), copy.files()[&3].hashes_unverified, copy.lost()), (Some(ReaderKind::MakeMkv), true, 0));
        let kept = &copy.files()[&3];
        assert_eq!((kept.size, kept.crc, kept.damage), (data.len() as u64, crc64(&data), Damage::Unplaced));
        assert_eq!(kept.map.root(), Some(scryer_transcode_link::blake3_digest(&data)));
        assert!(!copy.dir().join("f4").exists() && !copy.dir().join("f4.map").exists());
        std::fs::remove_dir_all(&t).unwrap();
    }

    /// Write `data` as what the reader `by` left of its image.
    fn begin(copy: &mut KeptCopy, by: ReaderKind, data: &[u8]) {
        let there = |at: &Path| Ok(std::fs::metadata(at).map_or(0, |m| m.len()));
        assert_eq!(copy.begin_image(by, there).unwrap(), 0);
        std::fs::write(copy.dir().join(IMAGE), data).unwrap();
        copy.measure_image().unwrap();
        assert_eq!(copy.image_bytes(), data.len() as u64);
    }

    /// What a reader that was cut off left of its image is there for it after
    /// a restart, and goes when another reader takes the disc; so does one that
    /// `read.json` does not name. A file this worker did not name stays.
    #[tokio::test]
    async fn an_image_begun_is_kept_for_its_reader_alone() {
        let t = temp("image");
        let reads = Arc::new(KeptReads::load(&t));
        let mut copy = open(&reads, 1).await;
        begin(&mut copy, ReaderKind::DvdCss, &[7; 9]);
        let image = copy.dir().join(IMAGE);
        std::fs::write(copy.dir().join("image.part.mine"), b"a neighbour").unwrap();
        copy.close(false, false);

        let reads = Arc::new(KeptReads::load(&t));
        assert_eq!(reads.bytes(), 9);
        let mut copy = open(&reads, 1).await;
        let seen = std::cell::Cell::new(false);
        let settle = |at: &Path| {
            seen.set(at == image && std::fs::read(at)? == [7; 9]);
            Ok(8)
        };
        assert_eq!((copy.begin_image(ReaderKind::DvdCss, settle).unwrap(), copy.image_bytes(), seen.get()), (8, 8, true));
        // Another reader begins anew.
        begin(&mut copy, ReaderKind::MakeMkv, &[8; 5]);
        copy.drop_image().unwrap();
        assert!(!image.exists() && copy.image_bytes() == 0);
        // It ended with nothing left of it, or without having written any.
        for left in [None, Some(&b""[..])] {
            assert_eq!(copy.begin_image(ReaderKind::DvdCss, |_| Ok(0)).unwrap(), 0);
            if let Some(left) = left {
                std::fs::write(&image, left).unwrap();
            }
            copy.measure_image().unwrap();
            assert!(!image.exists() && copy.manifest().image.is_none());
        }
        let file = take(&t, &copy, 0, b"kept");
        copy.keep(ReaderKind::DvdCss, BTreeMap::from([(0, file)])).unwrap();
        // One no `read.json` names, as a stop between two steps leaves it.
        std::fs::write(&image, b"unnamed").unwrap();
        copy.close(false, false);
        let copy = open(&reads, 1).await;
        assert!(!image.exists());
        assert_eq!(std::fs::read(copy.dir().join("f0")).unwrap(), b"kept");
        assert_eq!(std::fs::read(copy.dir().join("image.part.mine")).unwrap(), b"a neighbour");
        std::fs::remove_dir_all(&t).unwrap();
    }

    /// The image goes with its read, released or making room, and nothing else
    /// does.
    #[tokio::test]
    async fn an_image_begun_goes_with_its_read() {
        let t = temp("image-goes");
        let reads = Arc::new(KeptReads::load(&t));
        for n in 1..=3 {
            let mut copy = open(&reads, n).await;
            begin(&mut copy, ReaderKind::DvdCss, &[n; 9]);
            copy.close(false, false);
        }
        let folder = |n| t.join(ROOT).join(id(n).to_string());
        std::fs::write(folder(1).join("mine"), b"a neighbour").unwrap();
        std::fs::write(t.join(ROOT).join(IMAGE), b"beside the reads").unwrap();
        reads.release(&[id(1)]);
        reads.sweep(Instant::now());
        assert!(!folder(1).join(IMAGE).exists());
        assert_eq!(std::fs::read(folder(1).join("mine")).unwrap(), b"a neighbour");
        assert_eq!((folder(2).join(IMAGE).exists(), folder(3).join(IMAGE).exists(), reads.idle_bytes()), (true, true, 18));
        let free = || Some((2..=3).filter(|&n| !folder(n).exists()).count() as u64 * 9);
        assert_eq!(reads.make_room(5, free), Some(9));
        assert_eq!((2..=3).filter(|&n| folder(n).exists()).count(), 1, "one of them is enough");
        assert_eq!(std::fs::read(t.join(ROOT).join(IMAGE)).unwrap(), b"beside the reads");
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[tokio::test]
    async fn a_file_cut_short_or_without_its_hashes_is_lost_alone() {
        let t = temp("lost");
        let reads = Arc::new(KeptReads::load(&t));
        let mut copy = open(&reads, 1).await;
        let files = (0..3).map(|i| (i, take(&t, &copy, i, &[i as u8; 100]))).collect();
        copy.keep(ReaderKind::FreeMkv, files).unwrap();
        let dir = copy.dir().to_path_buf();
        copy.close(false, false);
        File::options().write(true).open(dir.join("f0")).unwrap().set_len(50).unwrap();
        std::fs::write(dir.join("f1.map"), b"torn").unwrap();
        let copy = open(&reads, 1).await;
        assert_eq!((copy.files().keys().copied().collect::<Vec<_>>(), copy.lost()), (vec![2], 2));
        std::fs::remove_dir_all(&t).unwrap();
    }

    fn found(file: u32, finding: FileFinding, bad_sectors: u64) -> FileEvidence {
        let first_bad = (bad_sectors > 0).then_some(1);
        FileEvidence { file, expected_bytes: 8192, found_bytes: Some(8192), said: ReaderWord::CannotTell, finding, played_sectors: 4, bad_sectors, first_bad }
    }

    #[test]
    fn a_check_of_the_sectors_settles_what_the_reader_could_not_tell() {
        let with = |damage: Damage, finding, bad| damage.with(&found(0, finding, bad));
        assert_eq!(with(Damage::Unplaced, FileFinding::Vouched, 0), Damage::None);
        assert_eq!(with(Damage::Unplaced, FileFinding::NotPlayed, 0), Damage::None);
        assert_eq!(with(Damage::Bytes(7), FileFinding::NotPlayed, 0), Damage::Bytes(7));
        assert_eq!(with(Damage::Unplaced, FileFinding::Bad, 2), Damage::Bytes(4096));
        assert_eq!(with(Damage::Bytes(5000), FileFinding::Bad, 2), Damage::Bytes(5000));
        assert_eq!(with(Damage::None, FileFinding::Bad, 9), Damage::Bytes(8192));
        for finding in [FileFinding::Undecided, FileFinding::Unknown] {
            assert_eq!(with(Damage::Unplaced, finding, 0), Damage::Unplaced);
        }
    }

    /// What a check found, and that the disc is to be read once more for it,
    /// outlives the process; so does that it was.
    #[tokio::test]
    async fn a_failed_check_is_kept_until_another_read_settled_it() {
        let t = temp("doubted");
        let reads = Arc::new(KeptReads::load(&t));
        let mut copy = open(&reads, 1).await;
        let files = (0..2).map(|i| (i, KeptFile { damage: Damage::Unplaced, ..take(&t, &copy, i, &[i as u8; 100]) })).collect();
        copy.keep(ReaderKind::MakeMkv, files).unwrap();
        let evidence = DiscEvidence { files: vec![found(0, FileFinding::Vouched, 0), found(1, FileFinding::Bad, 1)], ..DiscEvidence::default() };
        copy.walked(evidence.clone(), &BTreeSet::from([1])).unwrap();
        copy.close(false, false);

        let reads = Arc::new(KeptReads::load(&t));
        let mut copy = open(&reads, 1).await;
        let known = |copy: &KeptCopy| copy.files().values().map(|f| (f.damage, f.standing)).collect::<Vec<_>>();
        assert_eq!(known(&copy), [(Damage::None, Standing::Settled), (Damage::Bytes(2048), Standing::Doubted)]);
        assert_eq!((copy.evidence(), copy.reread()), (Some(&evidence), None));
        assert_eq!(copy.held().iter().map(|f| f.provisional).collect::<Vec<_>>(), [false, true]);
        copy.stand(Reread::ReaderFailed).unwrap();
        copy.close(false, false);

        let reads = Arc::new(KeptReads::load(&t));
        let mut copy = open(&reads, 1).await;
        assert_eq!(known(&copy)[1], (Damage::Bytes(2048), Standing::Settled));
        assert_eq!(copy.evidence().and_then(|e| e.reread), Some(Reread::ReaderFailed));
        // Without one of its files the evidence is of another read.
        copy.forget(&[0]).unwrap();
        assert_eq!((copy.evidence(), copy.reread()), (None, Some(Reread::ReaderFailed)));
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[tokio::test]
    async fn a_lapsed_or_released_read_goes_alone() {
        let t = temp("lapse");
        let reads = Arc::new(KeptReads::load(&t));
        for n in 1..=3 {
            keep(&t, &reads, n, &[n; 10]).await;
        }
        // Neighbours the worker did not name.
        let root = t.join(ROOT);
        std::fs::create_dir(root.join("notes")).unwrap();
        std::fs::write(root.join("notes/a"), b"a").unwrap();
        std::fs::write(root.join(id(9).to_string()), b"a file named like a read").unwrap();
        std::fs::write(t.join("beside"), b"b").unwrap();
        #[cfg(unix)]
        {
            std::fs::create_dir(t.join("elsewhere")).unwrap();
            std::fs::write(t.join("elsewhere/a"), b"a").unwrap();
            std::os::unix::fs::symlink(t.join("elsewhere"), root.join(id(8).to_string())).unwrap();
        }

        let start = Instant::now();
        for (n, later) in [(1, 0), (2, 5), (3, 9)] {
            let mut entries = reads.reads.locked();
            let e = entries.get_mut(&id(n)).unwrap();
            assert_eq!(e.left, WHOLE_DAY);
            (e.rested, e.left) = (start, WHOLE_DAY + Duration::from_secs(later));
        }
        let lapse = start + WHOLE_DAY;
        assert_eq!(reads.sweep(lapse - Duration::from_millis(1)), Some(Duration::from_millis(1)));
        assert!(root.join(id(1).to_string()).exists(), "not lapsed yet");
        assert_eq!(reads.sweep(lapse), Some(Duration::from_millis(5000)));
        assert!(!root.join(id(1).to_string()).exists());
        assert!(root.join(id(2).to_string()).exists() && root.join(id(3).to_string()).exists());

        // One in use outlives its lapse and its release until the pass is
        // over.
        let copy = open(&reads, 2).await;
        reads.reads.locked().get_mut(&id(3)).unwrap().left = 9 * WHOLE_DAY;
        reads.sweep(start + 8 * WHOLE_DAY);
        assert!(root.join(id(2).to_string()).join("f0").exists());
        reads.release(&[id(2), id(7)]);
        reads.sweep(start);
        assert!(root.join(id(2).to_string()).exists());
        copy.close(false, false);
        assert!(!root.join(id(2).to_string()).exists());

        assert!(root.join(id(3).to_string()).exists());
        let again = KeptReads::load(&t);
        again.sweep(Instant::now() + 2 * WHOLE_DAY);
        assert!(!root.join(id(3).to_string()).exists());
        assert_eq!(std::fs::read(root.join("notes/a")).unwrap(), b"a");
        assert!(root.join(id(9).to_string()).is_file());
        assert_eq!(std::fs::read(t.join("beside")).unwrap(), b"b");
        #[cfg(unix)]
        assert_eq!(std::fs::read(t.join("elsewhere/a")).unwrap(), b"a");
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[tokio::test]
    async fn room_is_made_from_the_longest_unused_and_only_when_it_is_enough() {
        let t = temp("room");
        let reads = Arc::new(KeptReads::load(&t));
        let now = crate::logging::now_ms();
        for n in 1..=3u8 {
            keep(&t, &reads, n, &[n; 100]).await;
            reads.reads.locked().get_mut(&id(n)).unwrap().used_ms = now - 1000 * u64::from(n);
        }
        let kept = |n: u8| t.join(ROOT).join(id(n).to_string()).exists();
        let used = open(&reads, 3).await;
        // The volume: 10 bytes free, and what the reads that went gave back.
        let free = || Some(10 + [1, 2].into_iter().filter(|&n| !kept(n)).map(|n| u64::from(n) * 50).sum::<u64>());
        assert_eq!(reads.make_room(10, free), Some(10), "there is room without");
        assert_eq!(reads.make_room(211, free), Some(10), "the one in use does not count");
        assert!(kept(1) && kept(2), "none is removed without need, or in vain");
        assert_eq!(reads.make_room(110, free), Some(110));
        assert!(kept(1) && !kept(2) && kept(3));
        // The next one gives back half of what it was taken to hold.
        assert_eq!(reads.make_room(200, free), Some(160));
        assert!(!kept(1) && kept(3));
        keep(&t, &reads, 1, b"x").await;
        drop(used);
        // One too many: the longest unused makes way.
        for n in 10..10 + MAX_READS as u8 - 2 {
            keep(&t, &reads, n, b"x").await;
        }
        assert!(kept(1) && kept(3));
        keep(&t, &reads, 99, b"x").await;
        assert!(kept(1) && !kept(3) && kept(99));
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[tokio::test]
    async fn one_pass_at_a_time_and_an_empty_read_leaves_nothing() {
        let t = temp("one");
        let reads = Arc::new(KeptReads::load(&t));
        let copy = open(&reads, 1).await;
        let stop = CancellationToken::new();
        let busy = reads.open(id(1), DAY, Duration::from_millis(1), &stop).await.err().unwrap();
        assert_eq!(busy, KeptError::InUse);
        stop.cancel();
        let stopped = reads.open(id(1), DAY, Duration::from_secs(60), &stop).await.err().unwrap();
        assert_eq!(stopped, KeptError::Stopped);
        let (next, ()) = tokio::join!(open(&reads, 1), async { copy.close(false, false) });
        assert!(next.files().is_empty());
        next.close(false, false);
        assert!(!t.join(ROOT).join(id(1).to_string()).exists());
        assert_eq!(reads.sweep(Instant::now()), None);
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[tokio::test]
    async fn passes_that_only_read_share_a_read_and_nothing_goes_under_them() {
        let t = temp("shared");
        let reads = Arc::new(KeptReads::load(&t));
        keep(&t, &reads, 1, b"one").await;
        keep(&t, &reads, 2, b"another").await;
        let stop = CancellationToken::new();
        let share = || reads.open_kept(id(1), Duration::from_secs(60), &stop);
        let (first, second) = tokio::join!(share(), share());
        let (first, second) = (first.unwrap().unwrap(), second.unwrap().unwrap());
        assert_eq!((first.files().len(), second.files().len()), (1, 1));
        let folder = first.dir().to_path_buf();
        // What a pass that writes would clear away.
        std::fs::write(folder.join("f9"), b"unnamed").unwrap();
        let third = share().await.unwrap().unwrap();
        let written = std::fs::read(folder.join(MANIFEST)).unwrap();

        // No pass that writes takes it, and no room is made of it.
        assert_eq!(reads.open(id(1), DAY, Duration::from_millis(1), &stop).await.err(), Some(KeptError::InUse));
        assert_eq!(reads.idle_bytes(), 7);
        assert_eq!(reads.make_room(u64::MAX, || Some(0)), Some(0));

        first.close(false, false);
        // Dropped, as by a task that ends early.
        drop(second);
        assert_eq!(std::fs::read(folder.join(MANIFEST)).unwrap(), written, "only the last writes");
        assert!(folder.join("f9").exists());

        // Let go meanwhile: no pass joins, and it goes with the last one.
        reads.release(&[id(1)]);
        reads.sweep(Instant::now());
        assert!(share().await.unwrap().is_none());
        assert_eq!(std::fs::read(folder.join("f0")).unwrap(), b"one");
        third.close(false, false);
        assert!(!folder.exists());
        assert_eq!(std::fs::read(t.join(ROOT).join(id(2).to_string()).join("f0")).unwrap(), b"another");
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[tokio::test]
    async fn the_last_pass_to_leave_a_shared_read_renews_it() {
        let t = temp("renewed");
        let reads = Arc::new(KeptReads::load(&t));
        keep(&t, &reads, 1, b"one").await;
        let path = t.join(ROOT).join(id(1).to_string()).join(MANIFEST);
        let dated = |used_ms: Option<u64>| {
            let mut m: Manifest = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            if let Some(used_ms) = used_ms {
                m.used_ms = used_ms;
                std::fs::write(&path, serde_json::to_vec(&m).unwrap()).unwrap();
            }
            m.used_ms
        };
        let stop = CancellationToken::new();
        let first = reads.open_kept(id(1), Duration::from_secs(60), &stop).await.unwrap().unwrap();
        let second = reads.open_kept(id(1), Duration::from_secs(60), &stop).await.unwrap().unwrap();
        dated(Some(1));
        first.close(false, false);
        // It does not lapse while one has it, however long that takes.
        reads.sweep(Instant::now() + Duration::from_secs(30 * 24 * 3600));
        assert_eq!(dated(None), 1);
        second.close(false, false);
        assert!(dated(None) > 1);
        // A pass that writes may have it again.
        open(&reads, 1).await.close(false, false);
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[tokio::test]
    async fn another_readers_files_are_forgotten() {
        let t = temp("readers");
        let reads = Arc::new(KeptReads::load(&t));
        keep(&t, &reads, 1, b"free").await;
        let mut copy = open(&reads, 1).await;
        let file = take(&t, &copy, 1, b"make");
        copy.keep(ReaderKind::MakeMkv, BTreeMap::from([(1, file)])).unwrap();
        assert_eq!(copy.files().keys().copied().collect::<Vec<_>>(), [1]);
        assert!(!copy.dir().join("f0").exists());
        std::fs::remove_dir_all(&t).unwrap();
    }

    /// Only names this module gives go; the folder stays for the others.
    #[tokio::test]
    async fn what_someone_else_put_in_a_reads_folder_stays() {
        let t = temp("foreign");
        let reads = Arc::new(KeptReads::load(&t));
        keep(&t, &reads, 1, b"mine").await;
        keep(&t, &reads, 2, b"mine").await;
        let (dir, other) = (reads.dir(id(1)), reads.dir(id(2)));
        std::fs::write(dir.join("f0.txt"), b"theirs").unwrap();
        std::fs::create_dir(dir.join("f7")).unwrap();
        std::fs::write(dir.join("f7/a"), b"theirs").unwrap();
        std::fs::write(dir.join(MANIFEST_TMP), b"cut short").unwrap();
        reads.release(&[id(1)]);
        reads.sweep(Instant::now());
        let mut left: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, ["f0.txt", "f7"]);
        assert_eq!(std::fs::read(dir.join("f0.txt")).unwrap(), b"theirs");
        assert_eq!(std::fs::read(dir.join("f7/a")).unwrap(), b"theirs");
        assert_eq!(std::fs::read(other.join("f0")).unwrap(), b"mine");
        assert_eq!(reads.bytes(), 4);
        std::fs::remove_dir_all(&t).unwrap();
    }

    /// The wall clock counts once, at start, for the time since the last use.
    #[tokio::test]
    async fn a_wall_clock_that_was_set_removes_no_read() {
        let t = temp("clock");
        let reads = Arc::new(KeptReads::load(&t));
        keep(&t, &reads, 1, b"kept").await;
        let m = read_manifest(&reads.dir(id(1))).unwrap().unwrap();
        let left = |now_ms| Entry::of(Some(&m), now_ms).left;
        assert_eq!(left(m.used_ms + 5000), WHOLE_DAY - Duration::from_secs(5));
        assert_eq!(left(0), WHOLE_DAY, "no longer than asked, dated in the future");
        assert_eq!(left(u64::MAX), Duration::ZERO);
        // While it runs only the time that passed counts, whatever the date
        // of its last use now reads as.
        reads.reads.locked().get_mut(&id(1)).unwrap().used_ms = 0;
        assert!(reads.sweep(Instant::now()).is_some_and(|d| d > WHOLE_DAY / 2));
        assert!(reads.dir(id(1)).join("f0").exists());
        std::fs::remove_dir_all(&t).unwrap();
    }

    /// Files that cannot be read just now are not files that are not there.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_read_that_cannot_be_read_just_now_is_not_lost() {
        use std::os::unix::fs::PermissionsExt;
        let t = temp("transient");
        let reads = Arc::new(KeptReads::load(&t));
        keep(&t, &reads, 1, b"kept").await;
        let dir = reads.dir(id(1));
        let allow = |name: &str, mode| std::fs::set_permissions(dir.join(name), PermissionsExt::from_mode(mode)).unwrap();
        for name in [MANIFEST, "f0.map", "f0"] {
            allow(name, 0);
            if File::open(dir.join(name)).is_ok() {
                // This user reads everything: nothing to see here.
                break;
            }
            let again = Arc::new(KeptReads::load(&t));
            assert_eq!(again.sweep(Instant::now()) == Some(LOOK_AGAIN), name == MANIFEST, "{name}");
            let failed = again.open(id(1), DAY, Duration::from_secs(60), &CancellationToken::new()).await.err();
            assert_eq!(failed, Some(KeptError::Scratch(io::ErrorKind::PermissionDenied)), "{name}");
            again.sweep(Instant::now());
            allow(name, 0o600);
            again.sweep(Instant::now());
            assert_eq!(again.bytes(), 4, "{name}");
            let copy = open(&again, 1).await;
            assert_eq!((copy.files().len(), copy.lost()), (1, 0), "{name}");
            copy.close(false, false);
        }
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[tokio::test]
    async fn files_taken_in_and_not_named_count_and_go_before_the_next_reader() {
        let t = temp("unnamed");
        let reads = Arc::new(KeptReads::load(&t));
        let mut copy = open(&reads, 1).await;
        for index in 0..2 {
            copy.count(10);
            take(&t, &copy, index, &[7; 10]);
        }
        std::fs::write(copy.dir().join("notes"), b"theirs").unwrap();
        assert_eq!((reads.bytes(), copy.files().len()), (20, 0));
        copy.clear().unwrap();
        assert_eq!(reads.bytes(), 0);
        assert!(["f0", "f0.map", "f1", "f1.map"].iter().all(|n| !copy.dir().join(n).exists()));
        assert_eq!(std::fs::read(copy.dir().join("notes")).unwrap(), b"theirs");
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[tokio::test]
    async fn an_accepted_title_gives_its_room_back_and_is_still_known() {
        let t = temp("sent");
        let reads = Arc::new(KeptReads::load(&t));
        let mut copy = open(&reads, 1).await;
        let files = (0..2).map(|i| (i, take(&t, &copy, i, &[i as u8; 100]))).collect();
        copy.keep(ReaderKind::MakeMkv, files).unwrap();
        let file = copy.files()[&0].clone();
        copy.accepted(0, &file, ReaderKind::MakeMkv, true).unwrap();
        assert!(!copy.dir().join("f0").exists() && copy.dir().join("f1").exists());
        assert_eq!((reads.bytes(), copy.bytes()), (100, 100));
        let file = copy.files()[&1].clone();
        copy.accepted(1, &file, ReaderKind::MakeMkv, true).unwrap();
        // As a pass cut short between the two steps leaves it.
        std::fs::write(copy.dir().join("f1"), [1; 100]).unwrap();
        copy.close(false, false);
        let reads = Arc::new(KeptReads::load(&t));
        reads.sweep(Instant::now());
        let copy = open(&reads, 1).await;
        assert_eq!((copy.lost(), copy.files().values().map(|f| f.sent).collect::<Vec<_>>()), (0, vec![true, true]));
        assert!(!copy.dir().join("f1").exists());
        assert_eq!(reads.bytes(), 0);
        std::fs::remove_dir_all(&t).unwrap();
    }

    /// What the core was not told outlives the data, a restart and the room its
    /// read made, and goes once it was heard.
    #[tokio::test]
    async fn what_the_core_was_not_told_stays_until_it_is_heard() {
        let t = temp("owed");
        let reads = Arc::new(KeptReads::load(&t));
        let mut copy = open(&reads, 1).await;
        // One goes up while its reader runs, damaged; its reader fails.
        let mut early = take(&t, &copy, 0, b"early");
        early.damage = Damage::Bytes(3);
        copy.accepted(0, &early, ReaderKind::FreeMkv, false).unwrap();
        let on_disk = |n| read_manifest(&reads.dir(id(n))).unwrap().unwrap().owed.into_values().collect::<Vec<_>>();
        assert_eq!(on_disk(1), copy.owed(), "at once");
        assert_eq!((copy.owed()[0].provisional, copy.told(0)), (true, Some(Damage::Bytes(3))));
        copy.clear().unwrap();
        copy.close(false, false);
        assert!(!reads.dir(id(1)).join("f0").exists());

        // Another read has a title accepted, and one that is not.
        let mut copy = open(&reads, 2).await;
        let files: BTreeMap<_, _> = (0..2).map(|i| (i, take(&t, &copy, i, &[i as u8; 100]))).collect();
        copy.keep(ReaderKind::MakeMkv, files.clone()).unwrap();
        copy.accepted(0, &files[&0], ReaderKind::MakeMkv, true).unwrap();
        copy.close(false, false);

        let reads = Arc::new(KeptReads::load(&t));
        reads.sweep(Instant::now());
        assert_eq!(reads.bytes(), 100);
        let dir = reads.dir(id(2));
        assert_eq!(reads.make_room(100, || Some(if dir.join("f1").exists() { 0 } else { 100 })), Some(100));
        assert_eq!(reads.bytes(), 0);
        assert!(dir.join("f0.map").exists() && !dir.join("f1.map").exists());
        reads.sweep(Instant::now());
        let copy = open(&reads, 2).await;
        assert_eq!((copy.files().keys().copied().collect::<Vec<_>>(), copy.lost(), copy.owed().len()), (vec![0], 0, 1));
        assert!(!copy.owed()[0].provisional);
        copy.close(true, true);

        // The next read of the first finds the same bytes, and more damage in
        // them stays than its own last word names.
        let mut copy = open(&reads, 1).await;
        assert_eq!(copy.owed().len(), 1);
        early.damage = Damage::None;
        copy.accepted(0, &early, ReaderKind::FreeMkv, false).unwrap();
        copy.settle(0, Damage::Bytes(1), true, true);
        let said = copy.owed()[0];
        assert_eq!((said.unreadable, said.hashes_unverified, said.provisional), (Some(FileDamage { bytes: Some(3) }), true, false));
        copy.save_owed().unwrap();
        assert_eq!(read_manifest(copy.dir()).unwrap().unwrap().owed[&0], said);
        copy.close(false, true);
        assert!(!reads.dir(id(1)).exists() && !dir.exists());
        std::fs::remove_dir_all(&t).unwrap();
    }

    /// Two discs read at once: each pass has its own read.
    #[tokio::test]
    async fn two_reads_at_once_do_not_touch_each_other() {
        let t = temp("two");
        let reads = Arc::new(KeptReads::load(&t));
        let (mut one, mut two) = (open(&reads, 1).await, open(&reads, 2).await);
        let (a, b) = (take(&t, &one, 0, b"one"), take(&t, &two, 0, b"other"));
        one.keep(ReaderKind::FreeMkv, BTreeMap::from([(0, a)])).unwrap();
        two.keep(ReaderKind::MakeMkv, BTreeMap::from([(0, b)])).unwrap();
        assert_eq!((reads.bytes(), reads.idle_bytes()), (8, 0));
        two.clear().unwrap();
        assert_eq!(std::fs::read(one.dir().join("f0")).unwrap(), b"one");
        two.close(false, false);
        one.close(true, true);
        assert!(!reads.dir(id(1)).exists() && !reads.dir(id(2)).exists());
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn only_names_this_module_gives_are_its_own() {
        for ours in ["f0", "f12", "f12.map", "f3.tmp"] {
            assert!(is_ours(ours), "{ours}");
        }
        for other in ["f", "f01", "f+1", "f1.mapx", "g1", "read.json", "f1.map.map", "F1"] {
            assert!(!is_ours(other), "{other}");
        }
    }
}
