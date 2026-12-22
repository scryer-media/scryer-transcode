//! What disc reads produced, kept until Scryer has it: an upload that failed
//! is taken up again from here and not from the disc.
//!
//! A read is one folder, `kept/<read id>` in the worker's scratch folder
//! ([`ReadId`]): `read.json` says which reader made the files, how long they
//! are kept and which files are whole; `f<index>` is the data of a listed file
//! or title and `f<index>.map` its chunks' hashes, taken when the reader wrote
//! it. `read.json` names a file only once its data and hashes are on the disk,
//! and stops naming it before they go, so a file it names is one a crash did
//! not tear. A folder without a readable `read.json` holds nothing.
//!
//! A folder goes when its read was delivered, when the core releases it, and
//! once `keep_secs` passed since its last pass. When room is short the reads
//! no pass uses go too, the longest unused first, and only when that makes
//! enough room. At most [`MAX_READS`] are kept. A folder a pass uses is never
//! removed under it. Nothing is removed from `kept` but real folders of this
//! user named like a read id; anything else there is left alone.
//!
//! Every function here that touches the disk blocks; the worker calls them off
//! the async runtime. An idle worker writes nothing: the reads it keeps are
//! known in memory, and it wakes when the next one lapses.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use scryer_transcode_command::{MAX_DISC_FILES, ReaderKind};
use scryer_transcode_link::chunks::{CHUNK, ChunkMap, ReadId, chunk_hash, chunk_span, max_map_bytes};
use scryer_transcode_link::crc64;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::in_tree;
use crate::LockExt;
use crate::fsx::{check_owned_dir, private_dir, read_exact_at, sync_parent, write_private};

/// The folder under scratch that holds the reads.
const ROOT: &str = "kept";
const MANIFEST: &str = "read.json";
/// The most reads kept at once.
pub(super) const MAX_READS: usize = 8;
/// The most bytes read of a `read.json`: room for [`MAX_DISC_FILES`] entries.
const MAX_MANIFEST: u64 = 32 << 20;
/// The longest sleep between two looks at the wall clock, which may be set.
const LOOK_EVERY: Duration = Duration::from_secs(3600);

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

    /// As the report lists it, when there is any.
    pub fn listed(self) -> Option<Option<u64>> {
        match self {
            Self::None => None,
            Self::Bytes(n) => Some(Some(n)),
            Self::Unplaced => Some(None),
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
    /// With a title: MakeMKV's index of it.
    #[serde(default)]
    title: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Manifest {
    reader: ReaderKind,
    hashes_unverified: bool,
    /// When its last pass ended (or wrote this), by the wall clock: it must
    /// outlive the process.
    used_ms: u64,
    keep_secs: u32,
    files: BTreeMap<u32, Facts>,
}

/// A file kept, with the hashes of its chunks.
#[derive(Debug, Clone)]
pub(super) struct KeptFile {
    pub size: u64,
    pub crc: u64,
    pub damage: Damage,
    pub title: Option<u32>,
    pub map: Arc<ChunkMap>,
}

fn data_name(index: u32) -> String {
    format!("f{index}")
}

fn map_name(index: u32) -> String {
    format!("f{index}.map")
}

/// Whether `name` is one this module gives a file of a read.
fn is_ours(name: &str) -> bool {
    let index = name.strip_prefix('f').map(|n| n.strip_suffix(".map").or_else(|| n.strip_suffix(".tmp")).unwrap_or(n));
    index.is_some_and(|n| n.parse::<u32>().is_ok_and(|i| i.to_string() == n))
}

/// A read in the folder, as known in memory.
#[derive(Debug, Clone, Copy)]
struct Entry {
    bytes: u64,
    used_ms: u64,
    keep_secs: u32,
    in_use: bool,
    /// To be removed as soon as no pass uses it.
    over: bool,
}

impl Entry {
    fn lapses_ms(&self) -> u64 {
        self.used_ms.saturating_add(u64::from(self.keep_secs) * 1000)
    }
}

/// The reads this worker keeps.
pub(super) struct KeptReads {
    root: PathBuf,
    reads: Mutex<HashMap<ReadId, Entry>>,
    /// A read stopped being used, or is to go: look again at what lapses.
    changed: Notify,
    /// A read may be taken up again.
    freed: Notify,
}

impl KeptReads {
    /// The reads a previous process left under `scratch`. Run once, holding
    /// the scratch lock, before any pass. A folder that holds nothing is
    /// removed.
    pub fn load(scratch: &Path) -> Self {
        let root = scratch.join(ROOT);
        let mut reads = HashMap::new();
        let entries = check_owned_dir(&root).and_then(|()| std::fs::read_dir(&root)).into_iter().flatten().flatten();
        for e in entries {
            let Some(id) = e.file_name().to_str().and_then(|n| n.parse::<ReadId>().ok()) else { continue };
            if check_owned_dir(&e.path()).is_err() {
                continue;
            }
            let entry = match read_manifest(&e.path()) {
                Some(m) => Entry { bytes: bytes_of(&m), used_ms: m.used_ms, keep_secs: m.keep_secs, in_use: false, over: m.files.is_empty() },
                None => Entry { bytes: 0, used_ms: 0, keep_secs: 0, in_use: false, over: true },
            };
            reads.insert(id, entry);
        }
        Self { root, reads: Mutex::new(reads), changed: Notify::new(), freed: Notify::new() }
    }

    /// Bytes of scratch the reads take.
    pub fn bytes(&self) -> u64 {
        self.reads.locked().values().map(|e| e.bytes).sum()
    }

    /// Bytes of the reads no pass uses, which make way when room is short.
    pub fn idle_bytes(&self) -> u64 {
        self.reads.locked().values().filter(|e| !e.in_use).map(|e| e.bytes).sum()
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

    /// Remove the reads that are over or have lapsed at `now_ms`. Blocks.
    /// The time until the next one lapses, if any is kept.
    pub fn sweep(&self, now_ms: u64) -> Option<Duration> {
        let due: Vec<ReadId> = {
            let reads = self.reads.locked();
            reads.iter().filter(|(_, e)| !e.in_use && (e.over || e.lapses_ms() <= now_ms)).map(|(id, _)| *id).collect()
        };
        for id in due {
            self.remove(id);
        }
        let reads = self.reads.locked();
        let next = reads.values().filter(|e| !e.in_use).map(|e| Duration::from_millis(e.lapses_ms().saturating_sub(now_ms))).min()?;
        // One that could not be removed is tried again at the next look.
        Some(if next.is_zero() { LOOK_EVERY } else { next.min(LOOK_EVERY) })
    }

    /// Sweep whenever a read lapses or is released, until `stop`.
    pub async fn watch(self: Arc<Self>, stop: CancellationToken) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let me = self.clone();
            let next = tokio::task::spawn_blocking(move || me.sweep(crate::logging::now_ms())).await.unwrap_or(Some(LOOK_EVERY));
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

    /// Remove read `id` unless a pass uses it. `true` when it is gone. It is
    /// marked used meanwhile, so no pass takes it up half removed.
    fn remove(&self, id: ReadId) -> bool {
        match self.reads.locked().get_mut(&id) {
            Some(e) if !e.in_use => e.in_use = true,
            _ => return false,
        }
        let gone = self.remove_folder(id);
        let mut reads = self.reads.locked();
        if gone {
            reads.remove(&id);
        } else if let Some(e) = reads.get_mut(&id) {
            (e.in_use, e.over) = (false, true);
        }
        drop(reads);
        self.freed.notify_waiters();
        gone
    }

    /// Remove the folder of `id` and nothing else: only when it and the
    /// reads' folder are real folders of this user. Its `read.json` goes
    /// first, so a removal cut short leaves a folder that holds nothing.
    fn remove_folder(&self, id: ReadId) -> bool {
        let dir = self.dir(id);
        if check_owned_dir(&self.root).is_err() {
            return false;
        }
        match check_owned_dir(&dir) {
            Ok(()) => {}
            Err(e) => return e.kind() == io::ErrorKind::NotFound,
        }
        let _ = std::fs::remove_file(dir.join(MANIFEST));
        std::fs::remove_dir_all(&dir).is_ok()
    }

    /// Remove reads no pass uses, the longest unused first, until `free`
    /// bytes have become `need`. Removes none when all of them would not do.
    /// Blocks.
    pub fn make_room(&self, free: u64, need: u64) -> bool {
        let mut idle: Vec<(ReadId, Entry)> = self.reads.locked().iter().filter(|(_, e)| !e.in_use).map(|(id, e)| (*id, *e)).collect();
        idle.sort_by_key(|(_, e)| e.used_ms);
        if idle.iter().fold(free, |n, (_, e)| n.saturating_add(e.bytes)) < need {
            return false;
        }
        let mut free = free;
        for (id, e) in idle {
            if free >= need {
                break;
            }
            if self.remove(id) {
                free = free.saturating_add(e.bytes);
            }
        }
        free >= need
    }

    /// Take read `id` up for one pass, once no other pass uses it: at most
    /// for `wait`, or until `stop`.
    pub async fn open(self: &Arc<Self>, id: ReadId, keep_secs: u32, wait: Duration, stop: &CancellationToken) -> io::Result<KeptCopy> {
        let taken = async {
            loop {
                let freed = self.freed.notified();
                tokio::pin!(freed);
                freed.as_mut().enable();
                if let Some(claim) = self.claim(id, keep_secs) {
                    return claim;
                }
                freed.await;
            }
        };
        let claim = tokio::select! {
            c = tokio::time::timeout(wait, taken) => c.map_err(|_| io::Error::from(io::ErrorKind::ResourceBusy))?,
            _ = stop.cancelled() => return Err(io::ErrorKind::Interrupted.into()),
        };
        tokio::task::spawn_blocking(move || KeptCopy::load(claim, keep_secs)).await.map_err(io::Error::other)?
    }

    fn claim(self: &Arc<Self>, id: ReadId, keep_secs: u32) -> Option<Claim> {
        let mut reads = self.reads.locked();
        let new = Entry { bytes: 0, used_ms: 0, keep_secs, in_use: false, over: false };
        let e = reads.entry(id).or_insert(new);
        if e.in_use {
            return None;
        }
        (e.in_use, e.over) = (true, false);
        Some(Claim { reads: self.clone(), id })
    }
}

/// The use of a read by one pass; it ends when this is dropped.
struct Claim {
    reads: Arc<KeptReads>,
    id: ReadId,
}

impl Claim {
    fn update(&self, f: impl FnOnce(&mut Entry)) {
        if let Some(e) = self.reads.reads.locked().get_mut(&self.id) {
            f(e);
        }
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        // A read with no whole file is not worth keeping.
        self.update(|e| {
            e.in_use = false;
            e.over |= e.bytes == 0;
        });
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

fn read_manifest(dir: &Path) -> Option<Manifest> {
    let m: Manifest = serde_json::from_slice(&read_bounded(dir, MANIFEST, MAX_MANIFEST).ok()?).ok()?;
    let sound = m.reader != ReaderKind::Unknown && m.files.keys().all(|&i| (i as usize) < MAX_DISC_FILES);
    sound.then_some(m)
}

fn bytes_of(m: &Manifest) -> u64 {
    m.files.values().fold(0, |n, f| n.saturating_add(f.size))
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
    pub hashes_unverified: bool,
    /// Files that are whole, by index: `read.json` names exactly these.
    files: BTreeMap<u32, KeptFile>,
    /// Files `read.json` named that are not there or not of their length.
    lost: u32,
}

impl KeptCopy {
    fn load(claim: Claim, keep_secs: u32) -> io::Result<Self> {
        let known = claim.reads.reads.locked().len();
        if known > MAX_READS {
            // The one taken up just now is in use and stays.
            let oldest = claim.reads.reads.locked().iter().filter(|(_, e)| !e.in_use).min_by_key(|(_, e)| e.used_ms).map(|(id, _)| *id);
            if let Some(id) = oldest {
                claim.reads.remove(id);
            }
        }
        let dir = claim.reads.dir(claim.id);
        private_dir(&claim.reads.root)?;
        private_dir(&dir)?;
        let manifest = read_manifest(&dir);
        let (reader, hashes_unverified) = manifest.as_ref().map_or((None, false), |m| (Some(m.reader), m.hashes_unverified));
        let (mut files, mut lost) = (BTreeMap::new(), 0);
        for (index, f) in manifest.map(|m| m.files).unwrap_or_default() {
            let there = in_tree::open(&dir, &data_name(index)).is_ok_and(|(_, length)| length == f.size);
            let map = max_map_bytes(f.size).and_then(|max| read_bounded(&dir, &map_name(index), max as u64).ok()).and_then(|b| ChunkMap::decode(&b));
            match map.filter(|m| there && m.whole() && m.size() == f.size) {
                Some(map) => {
                    files.insert(index, KeptFile { size: f.size, crc: f.crc, damage: f.damage, title: f.title, map: Arc::new(map) });
                }
                None => lost += 1,
            }
        }
        // Files of a pass that ended before `read.json` named them.
        for e in std::fs::read_dir(&dir)?.flatten() {
            let name = e.file_name();
            let Some(name) = name.to_str().filter(|n| is_ours(n)) else { continue };
            let named = files.keys().any(|&i| name == data_name(i) || name == map_name(i));
            if !named && e.file_type().is_ok_and(|t| t.is_file()) {
                remove_named(&dir, name)?;
            }
        }
        let copy = Self { claim, dir, keep_secs, reader, hashes_unverified, files, lost };
        let bytes = copy.bytes();
        copy.claim.update(|e| (e.bytes, e.keep_secs) = (bytes, keep_secs));
        if lost > 0 {
            copy.manifest().map_or(Ok(()), |m| copy.write(&m))?;
        }
        Ok(copy)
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

    pub fn bytes(&self) -> u64 {
        self.files.values().fold(0, |n, f| n.saturating_add(f.size))
    }

    /// Open a kept file for its upload.
    pub fn data(dir: &Path, index: u32) -> io::Result<File> {
        in_tree::open(dir, &data_name(index)).map(|(file, _)| file)
    }

    fn manifest(&self) -> Option<Manifest> {
        let files = self.files.iter().map(|(&i, f)| (i, Facts { size: f.size, crc: f.crc, damage: f.damage, title: f.title })).collect();
        let used_ms = crate::logging::now_ms();
        Some(Manifest { reader: self.reader?, hashes_unverified: self.hashes_unverified, used_ms, keep_secs: self.keep_secs, files })
    }

    fn write(&self, m: &Manifest) -> io::Result<()> {
        write_private(&self.dir.join(MANIFEST), &serde_json::to_vec(m)?)?;
        self.claim.update(|e| (e.bytes, e.used_ms) = (bytes_of(m), m.used_ms));
        Ok(())
    }

    /// Run `f` on this read off the async runtime.
    pub async fn off<T: Send + 'static>(copy: &mut Option<Self>, f: impl FnOnce(&mut Self) -> io::Result<T> + Send + 'static) -> io::Result<T> {
        let mut own = copy.take().ok_or(io::ErrorKind::NotFound)?;
        let (own, r) = tokio::task::spawn_blocking(move || {
            let r = f(&mut own);
            (own, r)
        })
        .await
        .map_err(io::Error::other)?;
        *copy = Some(own);
        r
    }

    /// Name these files as whole beside those kept, made by `reader`. Files
    /// of another reader are forgotten: two readers' files never mix. Blocks.
    pub fn keep(&mut self, reader: ReaderKind, hashes_unverified: bool, files: BTreeMap<u32, KeptFile>) -> io::Result<()> {
        if self.reader != Some(reader) || self.files.is_empty() {
            let others: Vec<u32> = self.files.keys().copied().filter(|i| !files.contains_key(i)).collect();
            self.forget(&others)?;
            (self.reader, self.hashes_unverified) = (Some(reader), false);
        }
        self.hashes_unverified |= hashes_unverified;
        self.files.extend(files);
        self.manifest().map_or(Ok(()), |m| self.write(&m))
    }

    /// Stop naming these files, then remove them. Blocks.
    pub fn forget(&mut self, indexes: &[u32]) -> io::Result<()> {
        let before = self.files.len();
        self.files.retain(|i, _| !indexes.contains(i));
        if self.files.len() == before {
            return Ok(());
        }
        self.manifest().map_or(Ok(()), |m| self.write(&m))?;
        indexes.iter().try_for_each(|&i| remove_named(&self.dir, &data_name(i)).and_then(|()| remove_named(&self.dir, &map_name(i))))
    }

    /// The pass is over. A read whose files were all `delivered` goes; any
    /// other is kept for `keep_secs` from now. Blocks.
    pub fn close(self, delivered: bool) {
        if !delivered && let Some(m) = self.manifest().filter(|m| !m.files.is_empty()) {
            // Without it the time counts from the last write.
            let _ = self.write(&m);
        }
        if delivered {
            self.claim.update(|e| e.over = true);
        }
        let reads = self.claim.reads.clone();
        drop(self);
        reads.sweep(crate::logging::now_ms());
    }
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
        Ok((map, crc)) => Ok(KeptFile { size: length, crc, damage: Damage::None, title: None, map: Arc::new(map) }),
        Err(_) if stop.is_cancelled() => Err(NotTaken::Stopped),
        Err(e) => Err(NotTaken::Scratch(e.kind())),
    }
}

/// The chunk hashes and CRC64-NVMe of file `name` of `dir`, which is then
/// synced with its folder.
fn hash(dir: &Path, name: &str, length: u64, stop: &CancellationToken) -> io::Result<(ChunkMap, u64)> {
    let (file, found) = in_tree::open(dir, name)?;
    let mut map = ChunkMap::new(length).filter(|_| found == length).ok_or(io::ErrorKind::InvalidData)?;
    let mut buf = Vec::new();
    let mut crc = crc64(&[]);
    for index in 0..map.chunks() {
        if stop.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let (offset, len) = chunk_span(length, index).ok_or(io::ErrorKind::InvalidData)?;
        buf.resize(len.min(CHUNK) as usize, 0);
        read_exact_at(&file, &mut buf, offset)?;
        crc = crc_turbo::checksum_combine(crc_turbo::CrcAlgorithm::Crc64Nvme, crc, crc64(&buf), len);
        map.set(index, chunk_hash(length, index, &buf));
    }
    drop(file);
    // Windows syncs only a file opened for writing.
    let path = dir.join(name);
    File::options().write(true).open(&path)?.sync_all()?;
    sync_parent(&path)?;
    Ok((map, crc))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u32 = 24 * 3600;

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
        copy.keep(ReaderKind::FreeMkv, false, BTreeMap::from([(0, file)])).unwrap();
        copy.close(false);
    }

    #[tokio::test]
    async fn a_read_is_found_again_with_its_hashes_after_a_restart() {
        let t = temp("restart");
        let reads = Arc::new(KeptReads::load(&t));
        let data = vec![7; CHUNK as usize + 9];
        let mut copy = open(&reads, 1).await;
        let mut file = take(&t, &copy, 3, &data);
        assert!(!t.join("tree/x").exists(), "moved, not copied");
        file.damage = Damage::Unplaced;
        copy.keep(ReaderKind::MakeMkv, true, BTreeMap::from([(3, file)])).unwrap();
        // One taken in and never named, as a pass cut short leaves it.
        take(&t, &copy, 4, b"unnamed");
        drop(copy);

        let reads = Arc::new(KeptReads::load(&t));
        assert_eq!(reads.bytes(), data.len() as u64);
        let copy = open(&reads, 1).await;
        assert_eq!((copy.reader(), copy.hashes_unverified, copy.lost()), (Some(ReaderKind::MakeMkv), true, 0));
        let kept = &copy.files()[&3];
        assert_eq!((kept.size, kept.crc, kept.damage), (data.len() as u64, crc64(&data), Damage::Unplaced));
        assert_eq!(kept.map.root(), Some(scryer_transcode_link::blake3_digest(&data)));
        assert!(!copy.dir().join("f4").exists() && !copy.dir().join("f4.map").exists());
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[tokio::test]
    async fn a_file_cut_short_or_without_its_hashes_is_lost_alone() {
        let t = temp("lost");
        let reads = Arc::new(KeptReads::load(&t));
        let mut copy = open(&reads, 1).await;
        let files = (0..3).map(|i| (i, take(&t, &copy, i, &[i as u8; 100]))).collect();
        copy.keep(ReaderKind::FreeMkv, false, files).unwrap();
        let dir = copy.dir().to_path_buf();
        copy.close(false);
        File::options().write(true).open(dir.join("f0")).unwrap().set_len(50).unwrap();
        std::fs::write(dir.join("f1.map"), b"torn").unwrap();
        let copy = open(&reads, 1).await;
        assert_eq!((copy.files().keys().copied().collect::<Vec<_>>(), copy.lost()), (vec![2], 2));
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

        let used = reads.reads.locked()[&id(1)].used_ms;
        reads.reads.locked().get_mut(&id(2)).unwrap().used_ms = used + 5000;
        reads.reads.locked().get_mut(&id(3)).unwrap().used_ms = used + 9000;
        let lapse = used + u64::from(DAY) * 1000;
        assert_eq!(reads.sweep(lapse - 1), Some(Duration::from_millis(1)));
        assert!(root.join(id(1).to_string()).exists(), "not lapsed yet");
        assert_eq!(reads.sweep(lapse), Some(Duration::from_millis(5000)));
        assert!(!root.join(id(1).to_string()).exists());
        assert!(root.join(id(2).to_string()).exists() && root.join(id(3).to_string()).exists());

        // One in use outlives its release until the pass is over.
        let copy = open(&reads, 2).await;
        reads.release(&[id(2), id(7)]);
        reads.sweep(used);
        assert!(root.join(id(2).to_string()).exists());
        copy.close(false);
        assert!(!root.join(id(2).to_string()).exists());

        assert!(root.join(id(3).to_string()).exists());
        let again = KeptReads::load(&t);
        again.sweep(u64::MAX);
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
        assert!(!reads.make_room(10, 211), "the one in use does not count");
        assert!(kept(1) && kept(2), "none is removed in vain");
        assert!(reads.make_room(10, 110));
        assert!(kept(1) && !kept(2) && kept(3));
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
        assert_eq!(busy.kind(), io::ErrorKind::ResourceBusy);
        let (next, ()) = tokio::join!(open(&reads, 1), async { copy.close(false) });
        assert!(next.files().is_empty());
        next.close(false);
        assert!(!t.join(ROOT).join(id(1).to_string()).exists());
        assert_eq!(reads.sweep(0), None);
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[tokio::test]
    async fn another_readers_files_are_forgotten() {
        let t = temp("readers");
        let reads = Arc::new(KeptReads::load(&t));
        keep(&t, &reads, 1, b"free").await;
        let mut copy = open(&reads, 1).await;
        let file = take(&t, &copy, 1, b"make");
        copy.keep(ReaderKind::MakeMkv, false, BTreeMap::from([(1, file)])).unwrap();
        assert_eq!(copy.files().keys().copied().collect::<Vec<_>>(), [1]);
        assert!(!copy.dir().join("f0").exists());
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
