//! One job's source cache: the bytes the core serves by handle, kept in
//! 64 KiB units, read ahead within a bound, spilled to scratch past a RAM
//! cap, and served to the worker's own ffmpeg by the loopback server.

use crate::LockExt;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::bail;
use bytes::Bytes;
use scryer_transcode_link::api::{MAX_SOURCE_BYTES, UNIT};
use scryer_transcode_link::crc64;
use scryer_transcode_link::log::Level;
use scryer_transcode_link::messages::{CacheFacts, PrefetchUnit};
use tokio::sync::Notify;

use crate::fsx::{check_private_dir, private_dir, private_options};
use crate::logging::Logger;
use crate::metrics;

/// Units fetched by one READ (1 MiB).
pub const RUN_UNITS: u64 = 16;
/// Runs kept in flight ahead of the reader.
pub const AHEAD_RUNS: u64 = 2;
/// RAM for one job's source cache, in units beyond the pinned pre-fetch
/// (32 MiB), and the floor (one READ).
pub const CACHE_UNITS: usize = 512;
pub const MIN_CACHE_UNITS: usize = RUN_UNITS as usize;
/// A slice when the core sends none (16 MiB).
pub const DEFAULT_SLICE_UNITS: u64 = 256;
/// READs of one span: the first try and this many more, after a pause
/// that doubles from `FETCH_BACKOFF` each time.
pub const FETCH_RETRIES: u32 = 2;
pub const FETCH_BACKOFF: Duration = Duration::from_millis(500);

/// The scratch bound while a hold is set: eight slices, and never less than
/// two slices plus twice the RAM window, so the hold cannot starve a reader
/// that the RAM bound alone would let go on.
pub fn hold_cap(cap_units: usize, slice_units: u64) -> usize {
    let slice = slice_units.max(1) as usize;
    let loose = cap_units.max(MIN_CACHE_UNITS) + (RUN_UNITS * (AHEAD_RUNS + 1)) as usize;
    (8 * slice).max(2 * slice + 2 * loose)
}

/// Whether a pushed job's source size is one this worker takes: at least one
/// byte and at most [`MAX_SOURCE_BYTES`]. Within that bound every unit
/// product in this module (`units() * UNIT` and below) stays far inside
/// `u64`, so the cache's offset arithmetic cannot overflow.
pub fn source_size_ok(size: u64) -> bool {
    (1..=MAX_SOURCE_BYTES).contains(&size)
}

const _: () = assert!(MAX_SOURCE_BYTES.div_ceil(UNIT).checked_mul(UNIT).is_some());

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Where a job cache's bytes come from: the link's `READ` (a fake in tests).
pub trait SourceRead: Send + Sync {
    fn read<'a>(&'a self, handle: &'a str, offset: u64, length: u64) -> BoxFuture<'a, anyhow::Result<Bytes>>;
}

/// The bounds of one job's cache.
#[derive(Debug, Clone, Copy)]
pub struct CacheBounds {
    /// RAM in units beyond the pinned pre-fetch.
    pub cap_units: usize,
    /// One slice of source in units: the window keeps two behind its reader.
    pub slice_units: u64,
    /// Bound on any single wait for data from the core.
    pub data_wait: Duration,
    /// The source is on this worker's own disk: a unit that leaves RAM is read
    /// there again, so none is written to scratch and nothing is held for a
    /// restart.
    pub local: bool,
    /// Bytes the operator keeps free on the scratch volume: a unit that would
    /// go under it is not written there, and is read again when needed.
    pub floor_bytes: u64,
}

/// Kept source-cache spill lives in `<scratch>/.scry-tx/<key>/` (0700), key
/// = the first 12 hex digits of BLAKE3(job id). In it: `id` (the job id, the
/// folder's binding to its job) and one file per unit named by its index in
/// hex (`1a3`), raw bytes, 0600. A unit is written as `~<hex>` and renamed
/// into place when complete. No CRC is ever written to the disk: while the
/// process lives each spilled unit's CRC64-NVMe is held in RAM; after a
/// restart the core supplies the CRCs of the units it served.
pub const SPILL_ROOT: &str = ".scry-tx";

pub fn spill_key(job: &str) -> String {
    blake3::hash(job.as_bytes()).to_hex()[..12].to_string()
}

fn spill_file(dir: &Path, u: u64) -> PathBuf {
    dir.join(format!("{u:x}"))
}

/// A spilled unit's bytes, `None` when the file is longer than one unit
/// (never read past `UNIT + 1` bytes), or why it could not be read.
fn read_capped(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let mut v = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(std::fs::File::open(path)?, UNIT + 1), &mut v)?;
    Ok((v.len() as u64 <= UNIT).then_some(v))
}

fn write_unit(dir: &Path, u: u64, data: &[u8]) -> std::io::Result<()> {
    let tmp = dir.join(format!("~{u:x}"));
    let mut f = private_options().create(true).truncate(true).open(&tmp)?;
    std::io::Write::write_all(&mut f, data)?;
    drop(f);
    std::fs::rename(&tmp, spill_file(dir, u))
}

/// What a spill folder held when a new worker process took the job over.
#[derive(Debug, PartialEq, Eq)]
pub enum SpillListing {
    /// No folder, or one bound to another job (deleted).
    Fresh,
    /// Unit indexes found under their final names (temporary files deleted).
    Units(Vec<u64>),
    /// The spill root or this job's folder is a link, another user's, or
    /// open to other users: nothing in it is read or deleted, and the job
    /// runs without spill.
    Refused,
}

/// List a job's spill folder after a restart: a folder whose `id` is not
/// this job is deleted; `~` temporary files are deleted. The spill root and
/// the folder are checked first ([`check_private_dir`]); one that fails is
/// left exactly as it is.
pub fn list_spill(dir: &Path, job: &str, units: u64) -> SpillListing {
    for d in [dir.parent(), Some(dir)].into_iter().flatten() {
        match check_private_dir(d) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return SpillListing::Fresh,
            Err(_) => return SpillListing::Refused,
        }
    }
    match std::fs::read_to_string(dir.join("id")) {
        Ok(id) if id == job => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !dir.exists() => return SpillListing::Fresh,
        _ => {
            let _ = std::fs::remove_dir_all(dir);
            return SpillListing::Fresh;
        }
    }
    let mut found = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('~') {
                let _ = std::fs::remove_file(e.path());
            } else if let Ok(u) = u64::from_str_radix(&name, 16) {
                if u < units {
                    found.push(u);
                } else {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }
    found.sort_unstable();
    SpillListing::Units(found)
}

/// `[first, end)` runs of sorted unit indexes.
pub fn unit_runs(units: &[u64]) -> Vec<(u64, u64)> {
    let mut runs: Vec<(u64, u64)> = Vec::new();
    for &u in units {
        match runs.last_mut() {
            Some((_, e)) if *e == u => *e += 1,
            _ => runs.push((u, u + 1)),
        }
    }
    runs
}

struct Unit {
    data: Bytes,
    /// Being written to the spill folder; served from RAM meanwhile.
    spilling: bool,
}

#[derive(Clone, Copy)]
struct Spilled {
    len: u64,
    crc: u64,
}

#[derive(Default)]
struct CacheInner {
    /// Units in RAM, pinned pre-fetch included.
    units: BTreeMap<u64, Unit>,
    /// Units in the spill folder, with their length and CRC64-NVMe (RAM only).
    spilled: BTreeMap<u64, Spilled>,
    spill_bytes: u64,
    /// RAM units being written to the spill folder.
    spilling: usize,
    pinned: HashSet<u64>,
    inflight: HashSet<u64>,
    /// The last failed READ of a unit a reader was waiting on: its failure
    /// number and the error. Readers that were already asking when it failed
    /// see it; a reader that asks later tries again. Kept only while a
    /// reader waits on the unit.
    failed: HashMap<u64, (u64, Arc<str>)>,
    /// Failures so far (numbers the entries of `failed`).
    fail_seq: u64,
    /// The unit ffmpeg asked for last outside the pinned pre-fetch: the
    /// window trails it. `moved` once it was set in this take-over.
    pos: u64,
    moved: bool,
    /// The job ended: the spill folder is going away.
    closed: bool,
    /// Tasks that may still write into or remove from the spill folder.
    writers: usize,
    /// Bumped when the source is swapped: failures of reads on the old
    /// link do not fail the cache.
    generation: u64,
    /// Units present at the last take-over, not yet served.
    kept: HashSet<u64>,
    /// Units fetched at least once by this cache (to count fetching again).
    fetched: HashSet<u64>,
    /// First unit a restart of the current run would read (from the core):
    /// the window does not drop units at or above it, and they are written
    /// to scratch once served. None: no hold (plain two-slice window).
    hold: Option<u64>,
    /// Highest unit the reader asked for since the take-over.
    top: u64,
    /// Where the reader's current sequential stretch began.
    streak_from: u64,
    /// A READ waits because the held units reached `hold_cap`.
    hold_blocked: bool,
    /// Pinned units already written to scratch.
    pinned_on_disk: HashSet<u64>,
    /// Pinned units that could not be written there since the last take.
    unwritten: HashSet<u64>,
    /// Units written there while pinned that no take pins any more and the
    /// window has no room for: their files are to go.
    leaving: Vec<u64>,
    /// The task that writes the pinned units runs.
    pin_writer: bool,
    /// Units a reader is blocked on, with the number of readers. The window
    /// does not drop them when they land below its floor: a reader the
    /// window has left behind (a loopback connection still filling its
    /// socket after ffmpeg seeked away) would otherwise fetch them again
    /// and again until it gives up.
    waiting: HashMap<u64, u32>,
}

/// Counts one reader blocked on a unit for as long as it lives.
struct Waiting<'a> {
    cache: &'a JobCache,
    unit: Option<u64>,
}

impl Waiting<'_> {
    fn set(&mut self, u: u64) {
        if self.unit.is_none() {
            *self.cache.inner.locked().waiting.entry(u).or_insert(0) += 1;
            self.unit = Some(u);
        }
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if let Some(u) = self.unit {
            let mut inner = self.cache.inner.locked();
            if let Some(n) = inner.waiting.get_mut(&u) {
                *n -= 1;
                if *n == 0 {
                    inner.waiting.remove(&u);
                    inner.failed.remove(&u);
                }
            }
        }
    }
}

impl CacheInner {
    fn has(&self, u: u64) -> bool {
        self.units.contains_key(&u) || self.spilled.contains_key(&u) || self.inflight.contains(&u)
    }

    fn loose(&self) -> usize {
        self.units.len() - self.pinned.len()
    }

    /// A pinned unit that is not on scratch yet and should be.
    fn next_pin(&self) -> Option<(u64, Bytes)> {
        self.pinned
            .iter()
            .filter(|k| !self.pinned_on_disk.contains(k) && !self.unwritten.contains(k))
            .find_map(|k| self.units.get(k).map(|u| (*k, u.data.clone())))
    }

    /// Unpinned units present, in RAM or on scratch.
    fn held(&self) -> usize {
        self.loose() + self.spilled.len()
    }
}

/// One job's view of its source. A window of two slices trails the reader
/// (the current slice and the one before it), plus the pinned pre-fetch
/// (head and index). The window lives in RAM up to `cap` units beyond the
/// pinned ones; past that its oldest units are written to `spill` and served
/// from there. Units leave, from RAM or the spill folder, when the window
/// moves past them, or when they lie more than `behind` plus three READs
/// ahead of the reader (only units kept from before a restart can). The
/// folder outlives a dropped connection and the worker process; it goes when
/// the job ends, is cancelled, or the core no longer lists it.
///
/// RAM bound: READs are issued only while unpinned units in RAM (being
/// spilled included) plus units on their way stay within `cap` plus three
/// READs; when the scratch is slower than the link, reads wait for spill
/// writes to finish.
pub struct JobCache {
    job: String,
    handle: String,
    size: u64,
    /// RAM bound in units beyond the pinned pre-fetch.
    cap: usize,
    /// Units the window keeps behind the reader: two slices.
    behind: u64,
    /// Held units (RAM and scratch, pinned not counted) past which no READ
    /// is issued while a hold is set: the scratch bound.
    hold_cap: usize,
    data_wait: Duration,
    local: bool,
    floor_bytes: u64,
    pub peak_held: AtomicU64,
    pub hold_released: AtomicU64,
    spill: PathBuf,
    source: Mutex<Arc<dyn SourceRead>>,
    log: Logger,
    /// Tests only: milliseconds slept per unit written, to make the scratch
    /// slower than the link.
    #[cfg(test)]
    pub spill_delay_ms: AtomicU64,
    inner: Mutex<CacheInner>,
    changed: Notify,
    /// Units served to ffmpeg that came from the pre-fetch.
    pub hits_prefetch: AtomicU64,
    pub read_bytes: AtomicU64,
    /// Bytes the loopback server handed to ffmpeg, and its requests.
    pub served_bytes: AtomicU64,
    pub served_requests: AtomicU64,
    /// Most units held in RAM at once (pinned included), and unpinned.
    pub peak_units: AtomicU64,
    pub peak_loose: AtomicU64,
    /// Most bytes held in the spill folder at once; units written there and
    /// units served from there.
    pub peak_spill_bytes: AtomicU64,
    pub spill_writes: AtomicU64,
    pub spill_hits: AtomicU64,
    pub spill_failed: AtomicU64,
    pub kept_units: AtomicU64,
    pub kept_bytes: AtomicU64,
    pub kept_served_bytes: AtomicU64,
    pub crc_dropped: AtomicU64,
    pub unvouched: AtomicU64,
    pub crc_exchange_bytes: AtomicU64,
    /// Bytes fetched for units this cache had fetched before.
    pub refetch_bytes: AtomicU64,
}

impl JobCache {
    pub fn new(job: &str, handle: &str, size: u64, bounds: CacheBounds, spill: PathBuf, source: Arc<dyn SourceRead>, log: Logger) -> Arc<Self> {
        let cap = bounds.cap_units.max(MIN_CACHE_UNITS);
        let slice = bounds.slice_units.max(1);
        Arc::new(Self {
            job: job.into(),
            handle: handle.into(),
            size,
            cap,
            behind: 2 * slice,
            hold_cap: hold_cap(cap, slice),
            data_wait: bounds.data_wait,
            local: bounds.local,
            floor_bytes: bounds.floor_bytes,
            peak_held: AtomicU64::new(0),
            hold_released: AtomicU64::new(0),
            spill,
            source: Mutex::new(source),
            log,
            #[cfg(test)]
            spill_delay_ms: AtomicU64::new(0),
            inner: Mutex::new(CacheInner::default()),
            changed: Notify::new(),
            hits_prefetch: AtomicU64::new(0),
            read_bytes: AtomicU64::new(0),
            served_bytes: AtomicU64::new(0),
            served_requests: AtomicU64::new(0),
            peak_units: AtomicU64::new(0),
            peak_loose: AtomicU64::new(0),
            peak_spill_bytes: AtomicU64::new(0),
            spill_writes: AtomicU64::new(0),
            spill_hits: AtomicU64::new(0),
            spill_failed: AtomicU64::new(0),
            kept_units: AtomicU64::new(0),
            kept_bytes: AtomicU64::new(0),
            kept_served_bytes: AtomicU64::new(0),
            crc_dropped: AtomicU64::new(0),
            unvouched: AtomicU64::new(0),
            crc_exchange_bytes: AtomicU64::new(0),
            refetch_bytes: AtomicU64::new(0),
        })
    }

    pub fn job(&self) -> &str {
        &self.job
    }

    pub fn handle(&self) -> &str {
        &self.handle
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn spill_dir(&self) -> &Path {
        &self.spill
    }

    /// Bytes on scratch now.
    pub fn spill_bytes(&self) -> u64 {
        self.inner.locked().spill_bytes
    }

    pub fn units(&self) -> u64 {
        self.size.div_ceil(UNIT)
    }

    fn unit_len(&self, u: u64) -> u64 {
        UNIT.min(self.size - u * UNIT)
    }

    /// Unpinned RAM units plus units on their way may not pass this.
    pub fn loose_bound(&self) -> usize {
        self.cap + (RUN_UNITS * (AHEAD_RUNS + 1)) as usize
    }

    #[cfg(test)]
    fn spill_delay(&self) -> Duration {
        Duration::from_millis(self.spill_delay_ms.load(Ordering::Relaxed))
    }

    #[cfg(not(test))]
    fn spill_delay(&self) -> Duration {
        Duration::ZERO
    }

    /// One trace record per cache event (the byte ledger), sent only when
    /// the core asked for trace records.
    fn trace(&self, ev: &str, a: u64, b: u64) {
        if self.log.enabled(Level::Trace) {
            self.log.job(Level::Trace, "cache", &self.job, None, format!("{ev} {a} {b}"));
        }
    }

    /// Lowest unit the window keeps: two slices behind the reader, or the
    /// hold when that is lower.
    fn floor(&self, inner: &CacheInner) -> u64 {
        let w = inner.pos.saturating_sub(self.behind);
        inner.hold.map_or(w, |h| w.min(h))
    }

    /// The core says a restart would now read from source byte `byte`
    /// (None: no hold). One unit of margin below it.
    pub fn set_hold_byte(self: &Arc<Self>, byte: Option<u64>) {
        let byte = byte.filter(|_| !self.local);
        let u = byte.map(|b| (b / UNIT).saturating_sub(1));
        {
            let mut inner = self.inner.locked();
            inner.hold = u;
            inner.hold_blocked = false;
        }
        self.trace("hold", u.unwrap_or(u64::MAX), 0);
        self.rebalance();
        self.changed.notify_waiters();
    }

    /// Reads wait on the hold while nothing finished waits to be confirmed:
    /// ffmpeg needs more source to finish the next segment, so the hold
    /// cannot move. Let it go (the next confirmation sets it again).
    pub fn release_if_stuck(self: &Arc<Self>, pending_segments: usize) {
        if pending_segments > 0 {
            return;
        }
        {
            let mut inner = self.inner.locked();
            if !inner.hold_blocked || inner.hold.is_none() {
                return;
            }
            inner.hold = None;
            inner.hold_blocked = false;
        }
        self.hold_released.fetch_add(1, Ordering::Relaxed);
        self.trace("release", 0, 0);
        self.rebalance();
        self.changed.notify_waiters();
    }

    /// Run `work`, which reads the source and finishes no segment: a hold its
    /// reads wait on is let go ([`Self::release_if_stuck`]).
    pub async fn confirming_nothing<T>(self: &Arc<Self>, work: impl Future<Output = T>) -> T {
        tokio::pin!(work);
        loop {
            // Listening before the look, so a stop between the two is seen.
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            self.release_if_stuck(0);
            tokio::select! {
                done = &mut work => return done,
                _ = changed => {}
            }
        }
    }

    /// Write the pinned pre-fetch units to scratch once, so a restarted
    /// worker has them without the core sending them again, and remove those
    /// an earlier take left there that are not kept. One task at a time does
    /// it, and takes what a later take adds.
    /// Refused once the cache is closed, so a write cannot recreate the
    /// folder a close is deleting; the write task checks again before
    /// creating the folder and before each unit.
    pub(crate) fn persist_pinned(self: &Arc<Self>) {
        {
            let mut inner = self.inner.locked();
            if inner.closed || inner.pin_writer || (inner.leaving.is_empty() && inner.next_pin().is_none()) {
                return;
            }
            inner.pin_writer = true;
            inner.writers += 1;
        }
        let me = self.clone();
        tokio::task::spawn_blocking(move || {
            let _writer = WriterGuard(&me);
            me.write_pins();
        });
    }

    /// [`Self::persist_pinned`]'s work. Blocks.
    fn write_pins(&self) {
        loop {
            let (gone, next) = {
                let mut inner = self.inner.locked();
                let next = inner.next_pin();
                if inner.closed || (inner.leaving.is_empty() && next.is_none()) {
                    inner.pin_writer = false;
                    return;
                }
                let mut gone = std::mem::take(&mut inner.leaving);
                // The file may have been written again since, for the window.
                gone.retain(|k| !inner.pinned_on_disk.contains(k) && !inner.spilled.contains_key(k) && !inner.units.get(k).is_some_and(|u| u.spilling));
                (gone, next)
            };
            for k in gone {
                let _ = std::fs::remove_file(spill_file(&self.spill, k));
            }
            let Some((k, data)) = next else { continue };
            let written = private_dir(&self.spill).is_ok() && self.has_room(data.len() as u64) && write_unit(&self.spill, k, &data).is_ok();
            let mut inner = self.inner.locked();
            if !written {
                // Served from RAM all the same; the next take tries again.
                inner.unwritten.insert(k);
            } else if inner.pinned.contains(&k) {
                inner.pinned_on_disk.insert(k);
            } else {
                inner.leaving.push(k);
            }
        }
    }

    /// Whether the scratch volume stays above the operator's floor with
    /// `need` bytes more. One whose free space cannot be told takes them.
    /// Blocks.
    fn has_room(&self, need: u64) -> bool {
        crate::sysinfo::disk_space(&self.spill).is_none_or(|(_, free)| free >= self.floor_bytes.saturating_add(need))
    }

    pub fn is_closed(&self) -> bool {
        self.inner.locked().closed
    }
}

/// Takes a READ's units out of `inflight` when its task ends, however it
/// ends, and wakes the readers.
struct Inflight<'a> {
    cache: &'a JobCache,
    a: u64,
    b: u64,
}

impl Drop for Inflight<'_> {
    fn drop(&mut self) {
        let mut inner = self.cache.inner.lock().unwrap_or_else(|e| e.into_inner());
        for x in self.a..self.b {
            inner.inflight.remove(&x);
        }
        drop(inner);
        self.cache.changed.notify_waiters();
    }
}

/// Counts one spill-folder writer out when its task ends, however it ends.
struct WriterGuard<'a>(&'a JobCache);

impl Drop for WriterGuard<'_> {
    fn drop(&mut self) {
        self.0.inner.lock().unwrap_or_else(|e| e.into_inner()).writers -= 1;
        self.0.changed.notify_waiters();
    }
}

impl JobCache {
    pub fn facts(&self) -> CacheFacts {
        let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
        CacheFacts {
            kept_units: l(&self.kept_units),
            kept_bytes: l(&self.kept_bytes),
            kept_served_bytes: l(&self.kept_served_bytes),
            crc_dropped: l(&self.crc_dropped),
            unvouched: l(&self.unvouched),
            spill_failed: l(&self.spill_failed),
            crc_exchange_bytes: l(&self.crc_exchange_bytes),
            refetch_bytes: l(&self.refetch_bytes),
            read_bytes: l(&self.read_bytes),
            served_bytes: l(&self.served_bytes),
            peak_spill_bytes: l(&self.peak_spill_bytes),
            peak_loose_units: l(&self.peak_loose),
            loose_bound_units: self.loose_bound() as u64,
            peak_held_units: l(&self.peak_held),
            hold_cap_units: self.hold_cap as u64,
            hold_released: l(&self.hold_released),
        }
    }

    fn reset_counters(&self) {
        for a in [
            &self.hits_prefetch,
            &self.read_bytes,
            &self.served_bytes,
            &self.served_requests,
            &self.peak_units,
            &self.peak_loose,
            &self.peak_spill_bytes,
            &self.spill_writes,
            &self.spill_hits,
            &self.spill_failed,
            &self.kept_units,
            &self.kept_bytes,
            &self.kept_served_bytes,
            &self.crc_dropped,
            &self.unvouched,
            &self.crc_exchange_bytes,
            &self.refetch_bytes,
            &self.peak_held,
            &self.hold_released,
        ] {
            a.store(0, Ordering::Relaxed);
        }
    }

    /// The job came back on a new connection to this same process: read
    /// from `source` from now on and count what was kept.
    pub fn take_over(&self, source: Arc<dyn SourceRead>) {
        *self.source.locked() = source;
        self.reset_counters();
        let mut inner = self.inner.locked();
        inner.generation += 1;
        inner.failed.clear();
        inner.moved = false;
        inner.top = 0;
        let kept: HashSet<u64> = inner.units.keys().filter(|k| !inner.pinned.contains(k)).chain(inner.spilled.keys()).copied().collect();
        self.kept_units.store(kept.len() as u64, Ordering::Relaxed);
        self.kept_bytes.store(kept.iter().map(|u| self.unit_len(*u)).sum(), Ordering::Relaxed);
        self.peak_spill_bytes.store(inner.spill_bytes, Ordering::Relaxed);
        self.trace("takeover", kept.len() as u64, inner.spilled.len() as u64);
        inner.kept = kept;
    }

    /// A new process found `units` in this job's spill folder and the core
    /// answered with `crcs` (one per unit, in order). Units with a CRC are
    /// kept, to be checked when read; the rest are deleted. File reads and
    /// deletes run off the async runtime and never under the cache's lock.
    pub async fn adopt_spill(&self, units: &[u64], crcs: &[Option<u64>], prefetch: &HashSet<u64>) {
        let n = self.units();
        let pairs: Vec<(u64, Option<u64>)> = units.iter().copied().zip(crcs.iter().copied().chain(std::iter::repeat(None))).filter(|(u, _)| *u < n).collect();
        // Pre-fetch units go back to RAM, so read them first, at most one
        // unit's bytes each.
        let want: Vec<u64> = pairs.iter().filter(|(u, c)| c.is_some() && prefetch.contains(u)).map(|(u, _)| *u).collect();
        let dir = self.spill.clone();
        let mut read: HashMap<u64, Vec<u8>> = if want.is_empty() {
            HashMap::new()
        } else {
            tokio::task::spawn_blocking(move || want.into_iter().filter_map(|u| read_capped(&spill_file(&dir, u)).ok().flatten().map(|v| (u, v))).collect())
                .await
                .unwrap_or_default()
        };
        let mut unvouched = Vec::new();
        {
            let mut inner = self.inner.locked();
            for (u, c) in pairs {
                match c {
                    // A pre-fetch unit goes back to RAM, pinned, if it checks out.
                    Some(crc) if prefetch.contains(&u) => match read.remove(&u) {
                        Some(v) if v.len() as u64 == self.unit_len(u) && crc64(&v) == crc => {
                            self.trace("adopted-pinned", u, u + 1);
                            inner.units.insert(u, Unit { data: Bytes::from(v), spilling: false });
                            inner.pinned.insert(u);
                            inner.pinned_on_disk.insert(u);
                            inner.kept.insert(u);
                        }
                        _ => {
                            self.trace("crc", u, u + 1);
                            self.crc_dropped.fetch_add(1, Ordering::Relaxed);
                            unvouched.push(u);
                        }
                    },
                    Some(crc) => {
                        self.trace("adopted", u, u + 1);
                        let len = self.unit_len(u);
                        inner.spilled.insert(u, Spilled { len, crc });
                        inner.spill_bytes += len;
                        inner.kept.insert(u);
                    }
                    None => {
                        self.trace("unvouched", u, u + 1);
                        unvouched.push(u)
                    }
                }
            }
            self.kept_units.store(inner.kept.len() as u64, Ordering::Relaxed);
            self.kept_bytes.store(inner.kept.iter().map(|u| self.unit_len(*u)).sum(), Ordering::Relaxed);
            self.peak_spill_bytes.fetch_max(inner.spill_bytes, Ordering::Relaxed);
        }
        self.unvouched.store(unvouched.len() as u64, Ordering::Relaxed);
        if !unvouched.is_empty() {
            let dir = self.spill.clone();
            let _ = tokio::task::spawn_blocking(move || {
                for u in unvouched {
                    let _ = std::fs::remove_file(spill_file(&dir, u));
                }
            })
            .await;
        }
    }

    /// Pin the pre-fetch a take of the job carries. It replaces the pinned
    /// set: units pinned by an earlier take and not listed now are unpinned
    /// and leave RAM (one already written to scratch stays there as an
    /// ordinary spilled unit, which the window keeps or drops, while the
    /// units there are fewer than the scratch bound; past it, it goes).
    pub(crate) fn add_prefetch(&self, units: &[PrefetchUnit], data: &Bytes) -> usize {
        let mut inner = self.inner.locked();
        let listed: HashSet<u64> = units.iter().map(|u| u.index).collect();
        let unpin: Vec<u64> = inner.pinned.iter().filter(|k| !listed.contains(k)).copied().collect();
        for k in unpin {
            inner.pinned.remove(&k);
            let unit = inner.units.remove(&k);
            if !inner.pinned_on_disk.remove(&k) || inner.spilled.contains_key(&k) {
                continue;
            }
            // Nothing else bounds them: the window moves only with a reader,
            // and a job can be taken again and again before it has one.
            if let Some(unit) = unit
                && inner.spilled.len() < self.hold_cap
            {
                let len = unit.data.len() as u64;
                inner.spilled.insert(k, Spilled { len, crc: crc64(&unit.data) });
                inner.spill_bytes += len;
            } else {
                inner.leaving.push(k);
            }
        }
        inner.unwritten.clear();
        let mut at = 0usize;
        let mut kept = 0;
        for u in units {
            let end = at + u.len as usize;
            let Some(chunk) = data.get(at..end) else { break };
            at = end;
            // A hint only: anything that does not check out is left to READ.
            if u.index >= self.units() || u.len as u64 != self.unit_len(u.index) || crc64(chunk) != u.crc {
                continue;
            }
            inner.units.insert(u.index, Unit { data: data.slice(at - u.len as usize..at), spilling: false });
            inner.pinned.insert(u.index);
            kept += 1;
        }
        self.peak_units.fetch_max(inner.units.len() as u64, Ordering::Relaxed);
        kept
    }

    /// Make sure the run holding `u` and the next `ahead` runs are present
    /// or on their way, within the RAM bound.
    fn schedule(self: &Arc<Self>, u: u64, ahead: u64) {
        let total = self.units();
        let first_run = u / RUN_UNITS;
        let mut spans = Vec::new();
        let mut now_blocked = false;
        {
            let mut inner = self.inner.locked();
            if inner.closed {
                return;
            }
            let bound = self.loose_bound();
            // Before a reader has gone a whole run forward from where it
            // jumped to, ask only for as many units as it has read in a row
            // (1, 2, 4, ... up to the run): a probe that ffmpeg abandons
            // (the loopback asks for the next unit as soon as the socket
            // takes the last) costs one unit, not the rest of the run.
            let reach = if ahead > 0 { RUN_UNITS } else { (u.saturating_sub(inner.streak_from) + 1).min(RUN_UNITS) };
            'runs: for r in first_run..=first_run + ahead {
                let lo = (r * RUN_UNITS).max(if r == first_run { u } else { 0 });
                let mut hi = ((r + 1) * RUN_UNITS).min(total);
                if r == first_run {
                    hi = hi.min(u + reach);
                }
                // One READ per contiguous run of missing units; units already
                // here (RAM or spill) or on their way are not asked for again.
                let mut x = lo;
                while x < hi {
                    if inner.has(x) {
                        x += 1;
                        continue;
                    }
                    let a = x;
                    let mut b = x;
                    while b < hi && !inner.has(b) {
                        b += 1;
                    }
                    // Back-pressure: wait for spill writes rather than grow RAM.
                    if inner.loose() + inner.inflight.len() + (b - a) as usize > bound {
                        break 'runs;
                    }
                    // Scratch bound: with a hold set, wait for the core to
                    // confirm a segment (the hold moves up) rather than grow.
                    if inner.hold.is_some() && inner.held() + inner.inflight.len() + (b - a) as usize > self.hold_cap {
                        now_blocked = !inner.hold_blocked;
                        inner.hold_blocked = true;
                        break 'runs;
                    }
                    for k in a..b {
                        inner.inflight.insert(k);
                    }
                    spans.push((a, b));
                    x = b;
                }
            }
        }
        // Whoever watches for reads stopped at the scratch bound learns of it.
        if now_blocked {
            self.changed.notify_waiters();
        }
        for (a, b) in spans {
            let me = self.clone();
            tokio::spawn(async move { me.fetch(a, b).await });
        }
    }

    async fn fetch(self: Arc<Self>, a: u64, b: u64) {
        // Units a..b leave `inflight` however this ends.
        let _inflight = Inflight { cache: &self, a, b };
        let offset = a * UNIT;
        let length = (b * UNIT).min(self.size) - offset;
        let source = self.source.locked().clone();
        let generation = self.inner.locked().generation;
        let mut last = String::new();
        for attempt in 0..=FETCH_RETRIES {
            if attempt > 0 {
                tokio::time::sleep(FETCH_BACKOFF * (1 << (attempt - 1))).await;
                if self.is_closed() {
                    return;
                }
            }
            let read = match tokio::time::timeout(self.data_wait, source.read(&self.handle, offset, length)).await {
                Ok(r) => r,
                Err(_) => Err(anyhow::anyhow!("no answer within {:?}", self.data_wait)),
            };
            match read {
                Ok(data) => {
                    self.read_bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
                    metrics::m::source_read_bytes().add(data.len() as u64);
                    metrics::m::source_reads(if attempt == 0 { "ok" } else { "retried" }).inc();
                    self.trace("fetch", a, b);
                    let mut inner = self.inner.locked();
                    for x in a..b {
                        let lo = ((x - a) * UNIT) as usize;
                        let hi = (lo + self.unit_len(x) as usize).min(data.len());
                        inner.inflight.remove(&x);
                        if !inner.fetched.insert(x) {
                            self.refetch_bytes.fetch_add((hi - lo) as u64, Ordering::Relaxed);
                        }
                        if !inner.closed && !inner.units.contains_key(&x) && !inner.spilled.contains_key(&x) {
                            inner.units.insert(x, Unit { data: data.slice(lo..hi), spilling: false });
                        }
                    }
                    // Peaks before spilling: what RAM really held.
                    self.peak_units.fetch_max(inner.units.len() as u64, Ordering::Relaxed);
                    self.peak_loose.fetch_max(inner.loose() as u64, Ordering::Relaxed);
                    self.peak_held.fetch_max(inner.held() as u64, Ordering::Relaxed);
                    drop(inner);
                    self.rebalance();
                    self.changed.notify_waiters();
                    return;
                }
                Err(e) => last = format!("{e:#}"),
            }
        }
        metrics::m::source_reads("failed").inc();
        let mut inner = self.inner.locked();
        // A read on a link that has since been replaced fails nothing.
        if inner.generation == generation {
            inner.fail_seq += 1;
            let (seq, e): (u64, Arc<str>) = (inner.fail_seq, last.into());
            for x in a..b {
                if inner.waiting.contains_key(&x) {
                    inner.failed.insert(x, (seq, e.clone()));
                }
            }
        }
        // `_inflight` clears the units and wakes the readers.
    }

    /// Bring a local source's units back to `cap` by dropping them: those the
    /// reader has passed, oldest first, then those furthest beyond what is
    /// read ahead for it. What it asks for next stays, so none of it is read
    /// twice.
    fn drop_over_cap(&self, inner: &mut CacheInner) {
        let over = inner.loose().saturating_sub(self.cap);
        if over == 0 {
            return;
        }
        // What is read ahead starts at the unit after the reader's.
        let ahead = inner.pos.saturating_add(1 + RUN_UNITS * (AHEAD_RUNS + 1));
        let passed = inner.units.range(..inner.pos).map(|(k, _)| *k);
        let beyond = inner.units.range(ahead..).rev().map(|(k, _)| *k);
        let drop: Vec<u64> = passed.chain(beyond).filter(|k| !inner.pinned.contains(k) && !inner.waiting.contains_key(k)).take(over).collect();
        for k in drop {
            self.trace("dropram-local", k, k + 1);
            inner.units.remove(&k);
            metrics::m::cache_evictions().inc();
        }
    }

    /// Move the window to the reader and keep RAM within `cap`: drop what
    /// the window left behind or lies too far ahead (RAM and spill folder),
    /// and write the oldest RAM units beyond the cap to the spill folder.
    fn rebalance(self: &Arc<Self>) {
        let (gone, take) = {
            let mut guard = self.inner.locked();
            let inner = &mut *guard;
            if inner.closed {
                return;
            }
            let floor = self.floor(inner);
            // Relative to the furthest the reader got: a seek back (a head or
            // index lookup) does not drop what lies ahead.
            let ceil = inner.moved.then(|| inner.top.max(inner.pos) + self.behind + RUN_UNITS * (AHEAD_RUNS + 1));
            let mut keep = inner.units.split_off(&floor);
            let mut out = std::mem::take(&mut inner.units);
            if let Some(c) = ceil {
                let above = keep.split_off(&(c + 1));
                for (k, unit) in above {
                    if inner.kept.contains(&k) {
                        keep.insert(k, unit);
                    } else {
                        out.insert(k, unit);
                    }
                }
            }
            inner.units = keep;
            for (k, unit) in out {
                // Pinned units stay; a unit being written is settled when
                // its write finishes.
                if unit.spilling || inner.pinned.contains(&k) || inner.waiting.contains_key(&k) {
                    inner.units.insert(k, unit);
                } else {
                    self.trace(if k < floor { "dropram-floor" } else { "dropram-ceil" }, k, k + 1);
                    inner.kept.remove(&k);
                    metrics::m::cache_evictions().inc();
                }
            }
            let mut keep = inner.spilled.split_off(&floor);
            let mut gone = std::mem::take(&mut inner.spilled);
            if let Some(c) = ceil {
                let above = keep.split_off(&(c + 1));
                for (k, sp) in above {
                    if inner.kept.contains(&k) {
                        keep.insert(k, sp);
                    } else {
                        gone.insert(k, sp);
                    }
                }
            }
            inner.spilled = keep;
            inner.spill_bytes -= gone.values().map(|s| s.len).sum::<u64>();
            for k in gone.keys() {
                self.trace(if *k < floor { "dropdisk-floor" } else { "dropdisk-ceil" }, *k, *k + 1);
                inner.kept.remove(k);
            }
            metrics::m::cache_evictions().add(gone.len() as u64);
            if self.local {
                self.drop_over_cap(inner);
            }
            let over = inner.loose().saturating_sub(inner.spilling + self.cap);
            let mut over = if self.local { 0 } else { over };
            // Served units a restart would need go to scratch now, so a
            // killed worker does not lose them with its RAM.
            let durable = inner.hold.map(|h| h..inner.pos);
            let mut take = Vec::new();
            for (k, unit) in inner.units.iter_mut() {
                let need = durable.as_ref().is_some_and(|r| r.contains(k));
                if over == 0 && !need {
                    if durable.as_ref().is_none_or(|r| *k >= r.end) {
                        break;
                    }
                    continue;
                }
                if unit.spilling || inner.pinned.contains(k) {
                    continue;
                }
                over = over.saturating_sub(1);
                unit.spilling = true;
                take.push((*k, unit.data.clone()));
            }
            inner.spilling += take.len();
            if !gone.is_empty() || !take.is_empty() {
                inner.writers += 1;
            }
            (gone.into_keys().collect::<Vec<_>>(), take)
        };
        if gone.is_empty() && take.is_empty() {
            return;
        }
        let me = self.clone();
        tokio::spawn(async move {
            let _writer = WriterGuard(&me);
            let dir = me.spill.clone();
            let delay = me.spill_delay();
            let w = me.clone();
            let written = tokio::task::spawn_blocking(move || {
                for k in gone {
                    let _ = std::fs::remove_file(spill_file(&dir, k));
                }
                // A closed job's folder is not created again.
                let bytes = take.iter().map(|(_, b)| b.len() as u64).sum();
                let ready = !take.is_empty() && !w.is_closed() && private_dir(&dir).is_ok() && w.has_room(bytes);
                take.into_iter()
                    .map(|(k, b)| {
                        if !delay.is_zero() {
                            std::thread::sleep(delay);
                        }
                        let s = Spilled { len: b.len() as u64, crc: crc64(&b) };
                        (k, s, ready && !w.is_closed() && write_unit(&dir, k, &b).is_ok())
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default();
            let mut late = Vec::new();
            {
                let mut guard = me.inner.locked();
                let inner = &mut *guard;
                let floor = me.floor(inner);
                for (k, s, ok) in written {
                    let Some(unit) = inner.units.get_mut(&k).filter(|u| u.spilling) else {
                        // The job closed meanwhile.
                        if ok {
                            late.push(k);
                        }
                        continue;
                    };
                    unit.spilling = false;
                    inner.spilling -= 1;
                    inner.units.remove(&k);
                    if !ok {
                        // Dropped from RAM; fetched again if still needed.
                        me.trace("spillfail", k, k + 1);
                        me.spill_failed.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    if k < floor {
                        me.trace("dropdisk-floor", k, k + 1);
                        late.push(k);
                        continue;
                    }
                    me.trace("spill", k, k + 1);
                    inner.spilled.insert(k, s);
                    inner.spill_bytes += s.len;
                    me.spill_writes.fetch_add(1, Ordering::Relaxed);
                    metrics::m::cache_spill_writes().inc();
                }
                me.peak_spill_bytes.fetch_max(inner.spill_bytes, Ordering::Relaxed);
            }
            // Reads waiting on the RAM bound may go on.
            me.changed.notify_waiters();
            // Units written after a close are this task's own files; a
            // deleting close removes the folder once this task is done.
            if !late.is_empty() {
                let dir = me.spill.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    for k in late {
                        let _ = std::fs::remove_file(spill_file(&dir, k));
                    }
                })
                .await;
            }
        });
    }

    /// Stop serving: forget every unit. `delete` removes the spill folder,
    /// off the async runtime; the returned handle finishes once it is gone
    /// (`None` when nothing is deleted).
    pub(crate) fn close(self: &Arc<Self>, delete: bool) -> Option<tokio::task::JoinHandle<()>> {
        {
            let mut inner = self.inner.locked();
            inner.closed = true;
            inner.units.clear();
            inner.pinned.clear();
            inner.spilled.clear();
            inner.spill_bytes = 0;
        }
        self.changed.notify_waiters();
        if !delete {
            return None;
        }
        // Writes already under way finish (they write nothing more once
        // closed) before the folder goes, so none can create it again.
        let me = self.clone();
        Some(tokio::spawn(async move {
            me.writers_done().await;
            let dir = me.spill.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = std::fs::remove_dir_all(dir);
            })
            .await;
        }))
    }

    /// [`close`](Self::close) without deleting, and a handle that finishes
    /// once no task can still write into or remove from the spill folder,
    /// so the caller may then remove the folder itself.
    pub(crate) fn close_settled(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        self.close(false);
        let me = self.clone();
        tokio::spawn(async move { me.writers_done().await })
    }

    async fn writers_done(&self) {
        loop {
            let changed = self.changed.notified();
            if self.inner.locked().writers == 0 {
                return;
            }
            changed.await;
        }
    }

    /// Unit `u`'s spill file ([`read_capped`]), read off the async runtime.
    async fn read_spilled(&self, u: u64) -> std::io::Result<Option<Vec<u8>>> {
        let path = spill_file(&self.spill, u);
        tokio::task::spawn_blocking(move || read_capped(&path)).await.unwrap_or_else(|_| Err(std::io::ErrorKind::Other.into()))
    }

    /// The unit's bytes, fetching it (and read-ahead) when missing.
    pub async fn get(self: &Arc<Self>, u: u64) -> anyhow::Result<Bytes> {
        let deadline = tokio::time::Instant::now() + self.data_wait;
        let mut waiting = Waiting { cache: self, unit: None };
        // Failures numbered above this happened while this reader asked.
        let asked_at = self.inner.locked().fail_seq;
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let (ram, on_disk, pinned, ahead) = {
                let mut inner = self.inner.locked();
                if let Some((seq, e)) = inner.failed.get(&u)
                    && *seq > asked_at
                {
                    bail!("source read failed: {e}");
                }
                if inner.closed {
                    bail!("job closed");
                }
                let pinned = inner.pinned.contains(&u);
                // Read ahead only for a reader that has gone forward one whole
                // run from where it last jumped to: a lookup or a short probe
                // (ffmpeg drops the connection after a few units) fetches its
                // own run only.
                let sequential = inner.moved && (u == inner.pos || u == inner.pos + 1);
                // Head and index lookups do not move the window.
                if !pinned {
                    if !sequential {
                        inner.streak_from = u;
                    }
                    inner.pos = u;
                    inner.moved = true;
                    inner.top = inner.top.max(u);
                }
                let ahead = if !pinned && sequential && u >= inner.streak_from + RUN_UNITS { AHEAD_RUNS } else { 0 };
                (inner.units.get(&u).map(|x| x.data.clone()), inner.spilled.get(&u).copied(), pinned, ahead)
            };
            let from_ram = ram.is_some();
            let found = match (ram, on_disk) {
                (Some(b), _) => Some(b),
                (None, Some(s)) => match self.read_spilled(u).await {
                    Ok(Some(v)) if v.len() as u64 == s.len && crc64(&v) == s.crc => {
                        self.spill_hits.fetch_add(1, Ordering::Relaxed);
                        Some(Bytes::from(v))
                    }
                    r => {
                        // Of the wrong length or failing its CRC: dropped and
                        // fetched like any miss. Missing: it left the window
                        // under us.
                        if r.is_ok() {
                            self.crc_dropped.fetch_add(1, Ordering::Relaxed);
                            self.trace("crc", u, u + 1);
                            self.log.job(Level::Warn, "cache", &self.job, None, format!("spilled unit {u:x} failed its check; fetching it again"));
                            let _ = tokio::fs::remove_file(spill_file(&self.spill, u)).await;
                        }
                        let mut inner = self.inner.locked();
                        if let Some(s) = inner.spilled.remove(&u) {
                            inner.spill_bytes -= s.len;
                        }
                        inner.kept.remove(&u);
                        None
                    }
                },
                (None, None) => None,
            };
            if let Some(b) = found {
                metrics::m::cache_lookups(if on_disk.is_some() && !from_ram { "scratch" } else { "ram" }).inc();
                if pinned {
                    self.hits_prefetch.fetch_add(1, Ordering::Relaxed);
                }
                if self.inner.locked().kept.remove(&u) {
                    self.kept_served_bytes.fetch_add(b.len() as u64, Ordering::Relaxed);
                }
                // Keep the reader fed; move the window once per run.
                if !pinned {
                    self.schedule(u + 1, ahead);
                }
                if u.is_multiple_of(RUN_UNITS) {
                    self.rebalance();
                }
                return Ok(b);
            }
            if waiting.unit.is_none() {
                metrics::m::cache_lookups("miss").inc();
            }
            waiting.set(u);
            // Nothing else makes room for a reader that jumped: a local
            // source's units stay in RAM until the window leaves them.
            if self.local {
                self.rebalance();
            }
            self.schedule(u, ahead);
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                bail!("source unit {u} did not arrive within {:?}", self.data_wait);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsx::write_private;
    use crate::testutil::temp;

    #[test]
    fn source_sizes_outside_the_bound_are_refused() {
        assert!(!source_size_ok(0));
        assert!(source_size_ok(1));
        assert!(source_size_ok(MAX_SOURCE_BYTES));
        assert!(!source_size_ok(MAX_SOURCE_BYTES + 1));
        assert!(!source_size_ok(u64::MAX));
    }

    fn bounds(slice_units: u64) -> CacheBounds {
        CacheBounds { cap_units: MIN_CACHE_UNITS, slice_units, data_wait: Duration::from_secs(120), local: false, floor_bytes: 0 }
    }

    // ------------------------------------------------------------ job cache

    /// A source of `size` bytes whose byte `i` is a function of `i`; counts
    /// the bytes read from it.
    struct FakeSource {
        size: u64,
        salt: u8,
        read: AtomicU64,
    }

    fn fake_byte(i: u64, salt: u8) -> u8 {
        (i.wrapping_mul(31) ^ (i >> 13)) as u8 ^ salt
    }

    impl SourceRead for FakeSource {
        fn read<'a>(&'a self, _h: &'a str, offset: u64, length: u64) -> BoxFuture<'a, anyhow::Result<Bytes>> {
            Box::pin(async move {
                let end = (offset + length).min(self.size);
                self.read.fetch_add(end - offset, Ordering::Relaxed);
                Ok(Bytes::from((offset..end).map(|i| fake_byte(i, self.salt)).collect::<Vec<u8>>()))
            })
        }
    }

    fn expect_unit(size: u64, u: u64, salt: u8) -> Vec<u8> {
        (u * UNIT..((u + 1) * UNIT).min(size)).map(|i| fake_byte(i, salt)).collect()
    }

    /// Wait (bounded) until `f` holds; woken by the cache's own notices.
    async fn wait_for(cache: &Arc<JobCache>, mut f: impl FnMut(&CacheInner) -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let n = cache.changed.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            if f(&cache.inner.locked()) {
                return;
            }
            tokio::time::timeout_at(deadline, n).await.expect("condition not reached");
        }
    }

    fn settled(i: &CacheInner) -> bool {
        i.spilling == 0 && i.inflight.is_empty()
    }

    /// The window spills beyond the RAM cap, every spilled read is checked
    /// against the CRC held in RAM, and a damaged block is fetched again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spilled_units_are_checked_and_a_damaged_one_is_fetched_again() {
        let d = temp("cache-crc");
        let size = 80 * UNIT + 100;
        let src = Arc::new(FakeSource { size, salt: 0, read: AtomicU64::new(0) });
        let spill = d.join(SPILL_ROOT).join(spill_key("sample-job"));
        let cache = JobCache::new("sample-job", "h", size, bounds(16), spill.clone(), src.clone(), Logger::quiet());
        for u in 0..40 {
            assert_eq!(cache.get(u).await.unwrap().as_ref(), expect_unit(size, u, 0).as_slice(), "unit {u}");
        }
        wait_for(&cache, |i| settled(i) && !i.spilled.is_empty()).await;
        assert!(cache.peak_loose.load(Ordering::Relaxed) as usize <= cache.loose_bound());
        let victim = *cache.inner.locked().spilled.keys().next().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(spill_file(&spill, victim)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let mut bad = std::fs::read(spill_file(&spill, victim)).unwrap();
        bad[7] ^= 1;
        std::fs::write(spill_file(&spill, victim), &bad).unwrap();
        let before = src.read.load(Ordering::Relaxed);
        assert_eq!(cache.get(victim).await.unwrap().as_ref(), expect_unit(size, victim, 0).as_slice());
        assert_eq!(cache.crc_dropped.load(Ordering::Relaxed), 1);
        assert!(src.read.load(Ordering::Relaxed) > before, "the damaged unit came over the source again");
        cache.close(true).unwrap().await.unwrap();
        assert!(!spill.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A spill file's length that no read may follow. Where a file grows
    /// without using the disk it is longer than any memory.
    const TOO_LONG: u64 = if cfg!(unix) { 1 << 40 } else { 4 * UNIT };

    /// A spill file is read up to one byte past a unit, whatever its size;
    /// too long is told apart from not there.
    #[test]
    fn a_spill_file_is_read_to_one_unit_at_most() {
        let d = temp("cache-capped");
        let file = d.join("1");
        for (len, read) in [(0, Some(0)), (UNIT, Some(UNIT)), (UNIT + 1, None)] {
            std::fs::write(&file, vec![1u8; len as usize]).unwrap();
            assert_eq!(read_capped(&file).unwrap().map(|v| v.len() as u64), read, "{len} bytes");
        }
        std::fs::File::create(&file).unwrap().set_len(TOO_LONG).unwrap();
        assert_eq!(read_capped(&file).unwrap(), None);
        assert_eq!(read_capped(&d.join("2")).unwrap_err().kind(), std::io::ErrorKind::NotFound);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A spilled unit whose file is too long or too short is dropped and
    /// fetched again, counted as damaged; one whose file is gone is fetched
    /// again and is not. Its neighbours' files stay.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_spilled_unit_of_the_wrong_length_is_fetched_again() {
        enum Now {
            Longer,
            Short,
            Gone,
        }
        let d = temp("cache-length");
        let size = 80 * UNIT + 100;
        for (now, dropped) in [(Now::Longer, 1), (Now::Short, 1), (Now::Gone, 0)] {
            let src = Arc::new(FakeSource { size, salt: 0, read: AtomicU64::new(0) });
            let spill = d.join(SPILL_ROOT).join(spill_key("sample-job"));
            let cache = JobCache::new("sample-job", "h", size, bounds(16), spill.clone(), src.clone(), Logger::quiet());
            for u in 0..40 {
                cache.get(u).await.unwrap();
            }
            wait_for(&cache, |i| settled(i) && i.spilled.len() > 1).await;
            let (victim, neighbour) = {
                let inner = cache.inner.locked();
                let mut spilled = inner.spilled.keys().copied();
                (spilled.next().unwrap(), spilled.next().unwrap())
            };
            let file = spill_file(&spill, victim);
            match now {
                // Its first unit is right: only the length tells.
                Now::Longer => std::fs::File::options().write(true).open(&file).unwrap().set_len(TOO_LONG).unwrap(),
                Now::Short => std::fs::File::options().write(true).open(&file).unwrap().set_len(UNIT - 1).unwrap(),
                Now::Gone => std::fs::remove_file(&file).unwrap(),
            }
            let before = src.read.load(Ordering::Relaxed);
            assert_eq!(cache.get(victim).await.unwrap().as_ref(), expect_unit(size, victim, 0).as_slice());
            assert_eq!(cache.crc_dropped.load(Ordering::Relaxed), dropped);
            assert!(src.read.load(Ordering::Relaxed) > before, "the unit came over the source again");
            assert_eq!(std::fs::read(spill_file(&spill, neighbour)).unwrap(), expect_unit(size, neighbour, 0));
            cache.close(true).unwrap().await.unwrap();
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A source on this disk is read through RAM alone: units over the cap go
    /// and are read again, one read ahead is not lost to that, and nothing is
    /// written, whatever hold the core asks for.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_local_source_leaves_nothing_in_scratch() {
        let d = temp("cache-local");
        let size = 300 * UNIT + 100;
        let src = Arc::new(FakeSource { size, salt: 0, read: AtomicU64::new(0) });
        let spill = d.join(SPILL_ROOT).join(spill_key("sample-job"));
        let cache = JobCache::new("sample-job", "h", size, CacheBounds { local: true, ..bounds(16) }, spill.clone(), src.clone(), Logger::quiet());
        cache.set_hold_byte(Some(0));
        for u in 0..=300 {
            assert_eq!(cache.get(u).await.unwrap().as_ref(), expect_unit(size, u, 0).as_slice(), "unit {u}");
        }
        assert_eq!(src.read.load(Ordering::Relaxed), size, "each unit was read once");
        wait_for(&cache, settled).await;
        assert!(cache.peak_loose.load(Ordering::Relaxed) as usize <= cache.loose_bound());
        assert_eq!(cache.get(3).await.unwrap().as_ref(), expect_unit(size, 3, 0).as_slice(), "a unit that went is read again");
        assert!(src.read.load(Ordering::Relaxed) > size);
        assert!(!spill.exists());
        if let Some(closed) = cache.close(true) {
            closed.await.unwrap();
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A reader at the last unit of a run has three whole runs read ahead of
    /// it. All of them may land before it moves on, and all of them stay.
    #[tokio::test]
    async fn what_a_local_source_reads_ahead_is_never_dropped() {
        let d = temp("cache-local-ahead");
        let size = 300 * UNIT;
        let src = Arc::new(FakeSource { size, salt: 0, read: AtomicU64::new(0) });
        let cache = JobCache::new("sample-job", "h", size, CacheBounds { local: true, ..bounds(16) }, d.join("spill"), src, Logger::quiet());
        let at = 2 * RUN_UNITS - 1;
        let last = at + RUN_UNITS * (AHEAD_RUNS + 1);
        let mut inner = cache.inner.locked();
        inner.pos = at;
        for u in at - 3..=last + 1 {
            inner.units.insert(u, Unit { data: Bytes::new(), spilling: false });
        }
        cache.drop_over_cap(&mut inner);
        assert_eq!(inner.units.keys().copied().collect::<Vec<_>>(), (at..=last).collect::<Vec<_>>());
        drop(inner);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// After a restart only units bound to the job and vouched for by the
    /// core's CRCs are reused; a foreign or unvouched unit is not served.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restart_reuses_only_vouched_units_of_its_own_job() {
        let d = temp("cache-adopt");
        let size = 40 * UNIT;
        let dir = d.join(SPILL_ROOT).join(spill_key("sample-job"));
        private_dir(dir.parent().unwrap()).unwrap();
        private_dir(&dir).unwrap();
        write_private(&dir.join("id"), b"sample-job").unwrap();
        for u in 0..4u64 {
            // Unit 1 holds another source's bytes.
            std::fs::write(spill_file(&dir, u), expect_unit(size, u, if u == 1 { 0x77 } else { 0 })).unwrap();
        }
        std::fs::write(dir.join("~4"), b"partial").unwrap();
        assert_eq!(list_spill(&dir, "sample-job", 40), SpillListing::Units(vec![0, 1, 2, 3]));
        assert!(!dir.join("~4").exists());
        assert_eq!(unit_runs(&[0, 1, 2, 3, 9, 10]), vec![(0, 4), (9, 11)]);
        // What the core would answer: the CRCs of what it served; none for unit 3.
        let crc = |u| Some(crc64(&expect_unit(size, u, 0)));
        let src = Arc::new(FakeSource { size, salt: 0, read: AtomicU64::new(0) });
        let cache = JobCache::new("sample-job", "h", size, bounds(16), dir.clone(), src.clone(), Logger::quiet());
        cache.adopt_spill(&[0, 1, 2, 3], &[crc(0), crc(1), crc(2), None], &HashSet::new()).await;
        assert_eq!(cache.unvouched.load(Ordering::Relaxed), 1);
        assert!(!spill_file(&dir, 3).exists());
        for u in 0..4 {
            assert_eq!(cache.get(u).await.unwrap().as_ref(), expect_unit(size, u, 0).as_slice(), "unit {u}");
        }
        assert_eq!(cache.crc_dropped.load(Ordering::Relaxed), 1, "the foreign unit failed its CRC");
        assert_eq!(cache.kept_served_bytes.load(Ordering::Relaxed), 2 * UNIT);
        cache.close(true);
        // A folder bound to another job is deleted, not read.
        let dir = d.join(SPILL_ROOT).join(spill_key("other-job"));
        private_dir(dir.parent().unwrap()).unwrap();
        private_dir(&dir).unwrap();
        write_private(&dir.join("id"), b"other-job").unwrap();
        std::fs::write(spill_file(&dir, 0), expect_unit(size, 0, 0)).unwrap();
        assert_eq!(list_spill(&dir, "sample-job", 40), SpillListing::Fresh);
        assert!(!dir.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A vouched pre-fetch unit comes back to RAM pinned; a spill file
    /// longer than a unit is never read whole and counts as failed; a closed
    /// cache writes nothing and its folder is gone once close finishes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn adoption_reads_bounded_and_a_closed_cache_writes_nothing() {
        let d = temp("cache-adopt-pinned");
        let size = 8 * UNIT;
        let dir = d.join(SPILL_ROOT).join(spill_key("sample-job"));
        private_dir(dir.parent().unwrap()).unwrap();
        private_dir(&dir).unwrap();
        write_private(&dir.join("id"), b"sample-job").unwrap();
        std::fs::write(spill_file(&dir, 0), expect_unit(size, 0, 0)).unwrap();
        let mut long = expect_unit(size, 1, 0);
        long.extend_from_slice(&[0; 9]);
        std::fs::write(spill_file(&dir, 1), &long).unwrap();
        let crc = |u| Some(crc64(&expect_unit(size, u, 0)));
        let src = Arc::new(FakeSource { size, salt: 0, read: AtomicU64::new(0) });
        let cache = JobCache::new("sample-job", "h", size, bounds(4), dir.clone(), src.clone(), Logger::quiet());
        let pre: HashSet<u64> = [0, 1].into();
        // Unit 99 is past the source: ignored, not a panic.
        cache.adopt_spill(&[0, 1, 99], &[crc(0), crc(1), Some(0)], &pre).await;
        assert!(cache.inner.locked().pinned.contains(&0));
        assert_eq!(cache.crc_dropped.load(Ordering::Relaxed), 1);
        assert!(!spill_file(&dir, 1).exists(), "the over-long file was dropped");
        assert_eq!(cache.get(0).await.unwrap().as_ref(), expect_unit(size, 0, 0).as_slice());
        assert_eq!(src.read.load(Ordering::Relaxed), 0, "unit 0 came from the adopted file");

        cache.close(true).unwrap().await.unwrap();
        assert!(!dir.exists());
        cache.inner.locked().pinned.insert(2);
        cache.inner.locked().units.insert(2, Unit { data: Bytes::from(vec![1u8; UNIT as usize]), spilling: false });
        cache.persist_pinned();
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        assert!(!dir.exists(), "a closed cache does not recreate its folder");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// With the scratch slower than the source, RAM stays within its bound:
    /// reads wait for spill writes instead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slow_scratch_holds_reads_back_instead_of_growing_ram() {
        let d = temp("cache-bp");
        let size = 400 * UNIT;
        let src = Arc::new(FakeSource { size, salt: 0, read: AtomicU64::new(0) });
        let cache = JobCache::new("sample-job", "h", size, bounds(128), d.join("s"), src.clone(), Logger::quiet());
        cache.spill_delay_ms.store(5, Ordering::Relaxed);
        for u in 0..300 {
            assert_eq!(cache.get(u).await.unwrap().as_ref(), expect_unit(size, u, 0).as_slice(), "unit {u}");
        }
        wait_for(&cache, settled).await;
        let peak = cache.peak_loose.load(Ordering::Relaxed) as usize;
        assert!(peak <= cache.loose_bound(), "peak {peak} > bound {}", cache.loose_bound());
        assert!(cache.spill_writes.load(Ordering::Relaxed) > 100);
        assert_eq!(cache.spill_failed.load(Ordering::Relaxed), 0);
        cache.close(true);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// With a hold, served units from the hold on are written to scratch
    /// and kept however far the reader moves; the held units stop at
    /// `hold_cap` (reads wait) until the hold moves up or is let go, which
    /// happens only while no finished segment waits to be confirmed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hold_keeps_the_restart_point_on_scratch_within_a_bound() {
        let d = temp("cache-hold");
        let size = 400 * UNIT;
        let src = Arc::new(FakeSource { size, salt: 0, read: AtomicU64::new(0) });
        let spill = d.join(SPILL_ROOT).join(spill_key("sample-job"));
        let cache = JobCache::new("sample-job", "h", size, bounds(8), spill.clone(), src.clone(), Logger::quiet());
        assert_eq!(cache.hold_cap, 144);
        cache.set_hold_byte(Some(10 * UNIT + 5));
        for u in 0..120 {
            assert_eq!(cache.get(u).await.unwrap().as_ref(), expect_unit(size, u, 0).as_slice(), "unit {u}");
        }
        wait_for(&cache, settled).await;
        {
            let i = cache.inner.locked();
            assert_eq!(i.hold, Some(9));
            for u in 9..112 {
                assert!(i.spilled.contains_key(&u), "unit {u} was served after the hold and is not on scratch");
                assert!(spill_file(&spill, u).exists());
            }
            assert!(!i.has(8), "below the hold and behind the window: dropped");
        }
        // No confirmation: the reader stops at the scratch bound.
        let reader = {
            let c = cache.clone();
            tokio::spawn(async move {
                for u in 120..260 {
                    c.get(u).await.unwrap();
                }
            })
        };
        wait_for(&cache, |i| i.hold_blocked).await;
        cache.release_if_stuck(1);
        assert!(cache.inner.locked().hold.is_some(), "a segment waits to be confirmed: the hold stays");
        assert!(cache.peak_held.load(Ordering::Relaxed) as usize <= cache.hold_cap);
        // A confirmation moves the hold up: the units below it go.
        cache.set_hold_byte(Some(100 * UNIT));
        // The file goes in the spill task, which notifies when done.
        wait_for(&cache, |i| settled(i) && !i.spilled.contains_key(&50) && !spill_file(&spill, 50).exists()).await;
        // Stuck with nothing to confirm: the hold is let go and reading goes on.
        wait_for(&cache, |i| i.hold_blocked || i.pos >= 259).await;
        cache.release_if_stuck(0);
        tokio::time::timeout(Duration::from_secs(30), reader).await.expect("reader finished").unwrap();
        assert!(cache.peak_held.load(Ordering::Relaxed) as usize <= cache.hold_cap);
        cache.close(true);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Reads that finish no segment go past the bound of a hold.
    #[tokio::test]
    async fn work_that_confirms_nothing_reads_past_the_hold() {
        let d = temp("hold-nothing");
        let size = 400 * UNIT;
        let src = Arc::new(FakeSource { size, salt: 0, read: AtomicU64::new(0) });
        let cache = JobCache::new("sample-job", "h", size, bounds(8), d.join(SPILL_ROOT).join(spill_key("sample-job")), src, Logger::quiet());
        cache.set_hold_byte(Some(0));
        let read = cache.confirming_nothing(async {
            for u in 0..400 {
                assert_eq!(cache.get(u).await.unwrap().len() as u64, UNIT, "unit {u}");
            }
        });
        tokio::time::timeout(Duration::from_secs(60), read).await.expect("the reads finish");
        assert_eq!(cache.hold_released.load(Ordering::Relaxed), 1);
        cache.close(true);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A source that fails reads below `bad_below` (always) and the first
    /// `fail_first` reads, never answers the first `hang_first` reads, and
    /// records when each read was asked for.
    struct ScriptedSource {
        inner: FakeSource,
        bad_below: u64,
        fail_first: std::sync::atomic::AtomicU32,
        hang_first: std::sync::atomic::AtomicU32,
        asked: Mutex<Vec<(u64, tokio::time::Instant)>>,
    }

    impl ScriptedSource {
        fn new(size: u64) -> Self {
            Self {
                inner: FakeSource { size, salt: 0, read: AtomicU64::new(0) },
                bad_below: 0,
                fail_first: Default::default(),
                hang_first: Default::default(),
                asked: Mutex::new(Vec::new()),
            }
        }

        fn asked(&self) -> Vec<(u64, tokio::time::Instant)> {
            self.asked.locked().clone()
        }
    }

    fn take_one(n: &std::sync::atomic::AtomicU32) -> bool {
        n.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_sub(1)).is_ok()
    }

    impl SourceRead for ScriptedSource {
        fn read<'a>(&'a self, h: &'a str, offset: u64, length: u64) -> BoxFuture<'a, anyhow::Result<Bytes>> {
            self.asked.locked().push((offset, tokio::time::Instant::now()));
            Box::pin(async move {
                if take_one(&self.hang_first) {
                    std::future::pending::<()>().await;
                }
                if offset < self.bad_below || take_one(&self.fail_first) {
                    bail!("the core could not read the source");
                }
                self.inner.read(h, offset, length).await
            })
        }
    }

    fn scripted_cache(name: &str, src: Arc<ScriptedSource>) -> (PathBuf, Arc<JobCache>) {
        let d = temp(name);
        let size = 8 * RUN_UNITS * UNIT;
        let cache = JobCache::new("sample-job", "h", size, bounds(16), d.join("spill"), src, Logger::quiet());
        (d, cache)
    }

    /// A failed READ is tried again after a pause that grows, and the reader
    /// gets the unit once a try succeeds.
    #[tokio::test(start_paused = true)]
    async fn a_failed_read_is_tried_again_after_a_growing_pause() {
        let src = Arc::new(ScriptedSource::new(8 * RUN_UNITS * UNIT));
        src.fail_first.store(FETCH_RETRIES, Ordering::Relaxed);
        let (d, cache) = scripted_cache("cache-retry", src.clone());
        let size = cache.size();
        assert_eq!(cache.get(0).await.unwrap().as_ref(), expect_unit(size, 0, 0).as_slice());
        let asked = src.asked();
        let first: Vec<_> = asked.iter().filter(|(o, _)| *o == 0).map(|(_, t)| *t).collect();
        assert_eq!(first.len(), FETCH_RETRIES as usize + 1, "{asked:?}");
        for (i, w) in first.windows(2).enumerate() {
            assert!(w[1] - w[0] >= FETCH_BACKOFF * (1 << i), "pause {i}: {:?}", w[1] - w[0]);
        }
        wait_for(&cache, settled).await;
        cache.close(true);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A READ that fails every try fails every reader waiting on its units,
    /// leaves nothing in flight, and does not fail reads of other units or a
    /// later read of the same unit, which asks again.
    #[tokio::test(start_paused = true)]
    async fn a_failure_reaches_every_waiting_reader_and_no_later_one() {
        let mut s = ScriptedSource::new(8 * RUN_UNITS * UNIT);
        s.bad_below = RUN_UNITS * UNIT;
        let src = Arc::new(s);
        let (d, cache) = scripted_cache("cache-fail", src.clone());
        let (a, b) = tokio::join!(cache.get(0), cache.get(0));
        for r in [a, b] {
            let e = r.expect_err("failed");
            assert!(format!("{e:#}").contains("could not read"), "{e:#}");
        }
        {
            let inner = cache.inner.locked();
            assert!(inner.inflight.is_empty() && inner.failed.is_empty() && inner.waiting.is_empty());
        }
        let asked = src.asked().len();
        assert_eq!(asked, FETCH_RETRIES as usize + 1, "both readers shared one READ");
        let other = 4 * RUN_UNITS;
        assert_eq!(cache.get(other).await.unwrap().as_ref(), expect_unit(cache.size(), other, 0).as_slice());
        assert!(cache.get(0).await.is_err(), "still failing at the source");
        assert!(src.asked().iter().filter(|(o, _)| *o == 0).count() > asked, "a later reader asked again");
        wait_for(&cache, settled).await;
        cache.close(true);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A READ that never answers is given up after the data wait; its units
    /// leave the in-flight set and the next try fetches them.
    #[tokio::test(start_paused = true)]
    async fn a_read_that_never_answers_is_given_up_and_tried_again() {
        let src = Arc::new(ScriptedSource::new(8 * RUN_UNITS * UNIT));
        src.hang_first.store(1, Ordering::Relaxed);
        let (d, cache) = scripted_cache("cache-hang", src.clone());
        let start = tokio::time::Instant::now();
        assert!(cache.get(0).await.is_err(), "the reader's own wait ran out");
        wait_for(&cache, settled).await;
        assert!(start.elapsed() >= cache.data_wait);
        assert_eq!(cache.get(0).await.unwrap().as_ref(), expect_unit(cache.size(), 0, 0).as_slice());
        assert_eq!(src.asked().iter().filter(|(o, _)| *o == 0).count(), 2);
        cache.close(true);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A pre-fetch push for `units` of a FakeSource-shaped source.
    fn push_of(size: u64, units: &[u64]) -> (Vec<PrefetchUnit>, Bytes) {
        let mut data = Vec::new();
        let list = units
            .iter()
            .map(|&u| {
                let b = expect_unit(size, u, 0);
                data.extend_from_slice(&b);
                PrefetchUnit { index: u, len: b.len() as u32, crc: crc64(&b) }
            })
            .collect();
        (list, Bytes::from(data))
    }

    /// A later take of the job replaces the pinned pre-fetch: units it no
    /// longer lists leave RAM, and one already on scratch is still served
    /// from there, checked.
    #[tokio::test(start_paused = true)]
    async fn a_new_pre_fetch_replaces_the_pinned_set() {
        let src = Arc::new(ScriptedSource::new(8 * RUN_UNITS * UNIT));
        let (d, cache) = scripted_cache("cache-repin", src.clone());
        let size = cache.size();
        let (list, data) = push_of(size, &[0, 1, 2]);
        assert_eq!(cache.add_prefetch(&list, &data), 3);
        cache.persist_pinned();
        wait_for(&cache, |i| i.writers == 0).await;
        cache.take_over(src.clone());
        let (list, data) = push_of(size, &[1, 40]);
        assert_eq!(cache.add_prefetch(&list, &data), 2);
        {
            let inner = cache.inner.locked();
            assert_eq!(inner.pinned, HashSet::from([1, 40]));
            assert!(!inner.units.contains_key(&0) && !inner.units.contains_key(&2), "unpinned units left RAM");
            assert!(inner.spilled.contains_key(&0) && inner.spilled.contains_key(&2), "their scratch copies stay");
            assert!(!inner.pinned_on_disk.contains(&0) && inner.pinned_on_disk.contains(&1));
        }
        assert_eq!(cache.get(2).await.unwrap().as_ref(), expect_unit(size, 2, 0).as_slice());
        assert_eq!(cache.spill_hits.load(Ordering::Relaxed), 1, "served from scratch");
        assert!(!src.asked().iter().any(|(o, _)| *o <= 2 * UNIT), "unit 2 not fetched");
        // Repeated takes do not grow the pinned set.
        for _ in 0..4 {
            let (list, data) = push_of(size, &[3, 4]);
            cache.add_prefetch(&list, &data);
        }
        assert_eq!(cache.inner.locked().pinned, HashSet::from([3, 4]));
        cache.close(true).unwrap().await.unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A job taken again and again with another pre-fetch each time, and no
    /// reader, keeps no more on scratch than the bound, in what it counts and
    /// in files.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pre_fetches_of_many_takes_do_not_pile_up_on_scratch() {
        let d = temp("cache-retakes");
        let size = 400 * UNIT;
        let src = Arc::new(FakeSource { size, salt: 0, read: AtomicU64::new(0) });
        let spill = d.join(SPILL_ROOT).join(spill_key("sample-job"));
        let cache = JobCache::new("sample-job", "h", size, bounds(1), spill.clone(), src, Logger::quiet());
        for u in 0..400 {
            let (list, data) = push_of(size, &[u]);
            assert_eq!(cache.add_prefetch(&list, &data), 1);
            cache.persist_pinned();
            wait_for(&cache, |i| i.writers == 0).await;
        }
        assert!(cache.hold_cap < 400);
        assert_eq!(cache.inner.locked().spilled.len(), cache.hold_cap);
        // Those, and the one pinned now.
        assert_eq!(std::fs::read_dir(&spill).unwrap().count(), cache.hold_cap + 1);
        cache.close(true).unwrap().await.unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Under the operator's floor nothing is written to scratch, pinned or
    /// not, and every unit is served all the same.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nothing_is_written_under_the_scratch_floor() {
        let d = temp("cache-floor");
        let size = 80 * UNIT;
        let src = Arc::new(FakeSource { size, salt: 0, read: AtomicU64::new(0) });
        let spill = d.join(SPILL_ROOT).join(spill_key("sample-job"));
        let cache = JobCache::new("sample-job", "h", size, CacheBounds { floor_bytes: u64::MAX, ..bounds(16) }, spill.clone(), src, Logger::quiet());
        let (list, data) = push_of(size, &[0, 1]);
        assert_eq!(cache.add_prefetch(&list, &data), 2);
        cache.persist_pinned();
        wait_for(&cache, |i| i.writers == 0).await;
        assert!(cache.inner.locked().pinned_on_disk.is_empty());
        // Unpinned, a unit that never got there is not taken for one that did.
        let (list, data) = push_of(size, &[1]);
        assert_eq!(cache.add_prefetch(&list, &data), 1);
        assert!(cache.inner.locked().spilled.is_empty());
        for u in 0..60 {
            assert_eq!(cache.get(u).await.unwrap().as_ref(), expect_unit(size, u, 0).as_slice(), "unit {u}");
        }
        wait_for(&cache, |i| settled(i) && i.writers == 0).await;
        assert!(cache.inner.locked().spilled.is_empty());
        assert_eq!(std::fs::read_dir(&spill).unwrap().count(), 0);
        cache.close(true).unwrap().await.unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }

    /// `close_settled` finishes only once no task can still write into the
    /// spill folder, and leaves the folder in place.
    #[tokio::test(start_paused = true)]
    async fn close_settled_waits_for_the_writers() {
        let src = Arc::new(ScriptedSource::new(8 * RUN_UNITS * UNIT));
        let (d, cache) = scripted_cache("cache-settle", src);
        private_dir(cache.spill_dir()).unwrap();
        cache.inner.locked().writers += 1;
        let writer = WriterGuard(&cache);
        let mut done = cache.close_settled();
        assert!(tokio::time::timeout(Duration::from_secs(60), &mut done).await.is_err(), "a writer is still at work");
        assert!(cache.is_closed());
        drop(writer);
        tokio::time::timeout(Duration::from_secs(60), done).await.expect("settled").unwrap();
        assert!(cache.spill_dir().is_dir(), "not deleted");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A deleting close removes the spill folder only after the writer that
    /// was at work has ended, so what that one still wrote goes too, and
    /// nothing writes a unit after it.
    #[tokio::test(start_paused = true)]
    async fn a_deleting_close_leaves_nothing_a_writer_still_wrote() {
        let src = Arc::new(ScriptedSource::new(8 * RUN_UNITS * UNIT));
        let (d, cache) = scripted_cache("cache-close-writer", src);
        private_dir(cache.spill_dir()).unwrap();
        cache.inner.locked().writers += 1;
        let writer = WriterGuard(&cache);
        let mut gone = cache.close(true).unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(60), &mut gone).await.is_err(), "a writer is still at work");
        private_dir(cache.spill_dir()).unwrap();
        write_unit(cache.spill_dir(), 3, b"unit").unwrap();
        drop(writer);
        tokio::time::timeout(Duration::from_secs(60), gone).await.expect("removed").unwrap();
        assert!(!cache.spill_dir().exists());
        cache.inner.locked().units.insert(4, Unit { data: Bytes::from_static(b"unit"), spilling: false });
        cache.inner.locked().pinned.insert(4);
        cache.persist_pinned();
        cache.rebalance();
        assert_eq!(cache.inner.locked().writers, 0, "no writer starts on a closed cache");
        let _ = std::fs::remove_dir_all(&d);
    }
}
