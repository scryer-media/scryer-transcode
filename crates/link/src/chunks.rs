//! Disc files sent chunk by chunk, so an upload that failed is made good with
//! the chunks that were lost, from the worker's copy of the read. The disc is
//! read again only when that copy is gone or damaged, or was never whole: the
//! reader did not end done, or was stopped because the core refused a file for
//! good while it ran. The files a failed reader was done with are kept and
//! compared with the next read's; one whose bytes differ between the two is
//! told as [`AcceptedFile::reads_disagree`].
//!
//! # Negotiation
//!
//! A worker that can do this says so in its check-in
//! ([`Optical::resume_reads`](crate::checkin::Optical::resume_reads)). A core
//! asks for it per pass, with [`Push::Pass`](crate::messages::Push::Pass)'s
//! `resume` ([`Resume`]), and only for a `disc_read`, `disc_title_read` or
//! `disc_range_read` pass
//! of a drive job that names its disc's fingerprint. Without both, disc files
//! travel as blocks, as every other output does:
//!
//! - An older core passes the capability by and sends no `resume`.
//! - An older worker announces nothing, so the core sends it neither `resume`
//!   nor `release_reads`.
//!
//! # A read's identity
//!
//! Jobs and runs end; what a disc read is for does not. [`ReadId`] names it:
//! the disc's fingerprint and what is read from it. Both ends compute it with
//! [`ReadId::of`]. The core keeps the chunks it verified under it, and the
//! worker the reader's output, across runs, jobs and restarts of either end.
//!
//! # Chunks and their hashes
//!
//! A file is cut in chunks of [`CHUNK`] bytes; the last one is shorter when
//! the size is no multiple. A chunk's hash ([`chunk_hash`]) is the chaining
//! value BLAKE3's own tree has for that chunk, so [`ChunkMap::root`] joins the
//! hashes of a file into the file's plain BLAKE3 (what `b3sum` prints) without
//! reading the file. A file of one chunk has no tree above it: its chunk's
//! hash is the file's BLAKE3. An empty file has no chunks.
//!
//! The hashes take 32 bytes for each 4 MiB: 763 KB for a 100 GB file. A
//! chunk is the largest body a core takes ([`MAX_UPLOAD_BLOCK`]), so it is
//! one request. Smaller chunks would save little of a retransmission and
//! cost as many more requests and hashes.
//!
//! # Requests
//!
//! ```text
//! GET  /v1/up/{job}/{target}/chunks?size=&from=&count=         -> 200 window
//! PUT  /v1/up/{job}/{target}/chunk?size=&index=  chunk, x-blake3 -> 204
//! POST /v1/up/{job}/{target}/finish              UploadFinish    -> 204
//! ```
//!
//! `target` is the run's `Target::Disc` or `Target::Title`. The routes exist
//! only under a lease opened with
//! [`Leases::allow_resumed_read`](crate::accept::Leases::allow_resumed_read),
//! and blocks are refused under one; anything else is `LINK_LEASE_UNKNOWN`.
//!
//! The first answers which of `count` chunks from `from` the core holds
//! verified, with their hashes ([`ChunkMap::window`]): a bitmap, first chunk
//! in the lowest bit, then 32 bytes for each bit set. The worker sends every
//! chunk whose hash is not its own, and asks again about a chunk whose answer
//! it never got before it sends it a second time. It compares hashes and not
//! only presence, because a second read of a disc may give other bytes. The
//! chunks go in any order and each stands alone. The core
//!
//! 1. checks the body against `x-blake3`, writes it, syncs it, reads it back
//!    and checks it again, and answers `LINK_CHUNK_MISMATCH` when either check
//!    fails; the worker then sends that chunk alone again. The read back finds
//!    faults on the way to the disk. It may be answered from the system's
//!    memory, so it does not vouch for the medium;
//! 2. notes the chunk in the file's [`ChunkMap`] and keeps the map
//!    ([`ChunkMap::encode`]): a temporary file, a sync of it, a rename, and a
//!    sync of the folder, without which a crash may bring back the map before
//!    it. It may write the map once for several chunks: chunks not yet noted
//!    are sent again after a crash. The map never names bytes that are not on
//!    the disk.
//!
//! Before it overwrites a chunk the map names, the core takes it off the map
//! and keeps that map, the folder's sync included, first. A chunk held with
//! the same hash is answered at once and not written.
//!
//! Nothing is held of a file when it has no map, when its map does not decode,
//! and when the map is of another `size`, but for a file whose size comes later
//! (next section); the next chunk then starts it anew.
//! A map that cannot be read for any other reason says nothing about the file:
//! the request is refused, and nothing of the file is removed or replaced.
//!
//! A core whose disk is full answers `LINK_STORE_FULL`, and one that cannot
//! read or write there for another reason `LINK_STORE_FAILED`, both with a 4xx
//! status other than 408 and 429: the worker sends no more until its reader has
//! ended, and when the core still answers so then, reports the code and keeps
//! the read for the next run. `LINK_BUSY`, 408, 429 and every 5xx status mean "send it
//! again", which a full disk is not.
//!
//! # A file whose size comes later
//!
//! The reader of a title writes an MKV whose length nobody knows before it
//! ends. With [`Resume::size_later`] the worker sends the whole chunks of such
//! a file while it is written, with `size=open` ([`FileSize::Open`]) in place
//! of a number. The size is settled when the reader has ended: the worker then
//! asks and sends with the number, as for any other file, and its finish says
//! it.
//!
//! This is sound because the hash of a whole chunk is the same in every file
//! longer than one chunk: the tree above it changes with the file's length, its
//! own subtree and place do not. So
//!
//! - an open file takes only whole chunks, hashed as chunks of a longer file.
//!   They are checked, written, read back and mapped as any other;
//! - its map ([`ChunkMap::open`]) has no root and is never whole, so nothing
//!   accepts the file before its size is said;
//! - [`ChunkMap::stated`] turns the map of an open file into the map of a file
//!   of a size, and back. It keeps the chunks that are whole in both, and drops
//!   a last, shorter one and what is past the end. Of a file of one chunk or
//!   less it keeps none: that chunk's hash is the file's own BLAKE3.
//!
//! A question changes nothing: it is answered from the map as `stated` for the
//! size asked about. The size a file is held under changes when a chunk is
//! written, and before it is: the core keeps the map as stated for the chunk's
//! size first, so the map on its disk never names bytes that chunk overwrites.
//! It changes too when the file is accepted ([`HeldFile::accept`]): that keeps
//! the settled map, and cuts the file to its size, since a longer one may have
//! been there. A chunk that is held already changes nothing, so asking about an
//! accepted title as an open file, or sending it the same chunks, leaves it
//! accepted.
//!
//! No size stated is no size unbounded: a chunk of an open title ends within
//! the title's cap and [`MAX_CHUNKED_FILE`], and the finish is held to the cap
//! as before. Neither end sets room aside for a cap: the map grows to the last
//! chunk held, and a file counts toward the worker's budget as far as its
//! chunks reach.
//!
//! An older worker passes `size_later` by and an older core does not ask for
//! it; the title then goes up once its reader has ended.
//!
//! [`HeldFile::accept`]: crate::accept::HeldFile::accept
//!
//! # Who may change a file
//!
//! Files outlive leases, so a lease alone does not order the writers of one: a
//! writer admitted under a lease that has since ended may still be at work, or
//! only begin, when the next run's lease is in use. The core keeps one lock
//! for each file (or one for all), and orders them by it:
//!
//! - A writer takes the lock, asks
//!   [`ChunkWrite::stands`](crate::accept::ChunkWrite::stands), and changes
//!   nothing when its lease has ended. It holds the lock until the chunk is in
//!   the map.
//! - A finish goes through
//!   [`Leases::accept_chunks`](crate::accept::Leases::accept_chunks), which
//!   first closes the file to its own lease's chunks, then has the core take
//!   the lock, and holds it while the map is read, checked and the file
//!   accepted. A map read before that may miss a later change.
//! - The file's lock is taken before the lease lock and never while holding
//!   it.
//! - One lease at a time is granted for one read.
//!
//! The finish is accepted when the map is whole and its root is the finish's
//! `blake3`; the file is not read back again. `LINK_UPLOAD_INCOMPLETE` says
//! chunks are missing: the worker asks again which, and sends them. The
//! finish of a file accepted in an earlier run is accepted again.
//!
//! A file accepted in an earlier run is held like any other: its map answers
//! the question. It is in progress again only when a chunk with another hash
//! is written under a later lease that has not finished it, or under its own
//! lease when that allows it (next section). There is no other way back from
//! accepted.
//!
//! # Files sent ahead of their reader's end
//!
//! A disc's menu can be shown long before its episodes are copied, so with
//! [`Resume::menu_first`] the worker sends the few files the menu is drawn
//! from as soon as its reader is done with them, and finishes them. They are
//! the read's own files, sent like any other. Nothing is said of how well they
//! were read until the reader has ended.
//!
//! When the reader has ended the worker hashes them again. If one is not what
//! was sent it sends the chunks that differ and finishes it again, under the
//! same lease. A core that asked for this grants the read by
//! [`Leases::allow_menu_first_read`](crate::accept::Leases::allow_menu_first_read):
//! a chunk of an accepted file then opens the file again. The core takes back
//! what it recorded of a file that a chunk with another hash reopened, so
//! nothing is made of a mix of the two: it is accepted once more only when
//! its whole map gives the new finish's BLAKE3.
//!
//! # What each end keeps, and until when
//!
//! The core keeps files, maps and accepted files through failed runs, ended
//! jobs and new runs of the same read. It drops them when the import they are
//! for is finished, cancelled or expired, and then pushes
//! [`Push::ReleaseReads`](crate::messages::Push::ReleaseReads).
//!
//! So a file accepted for one run must stay until then: the worker drops an
//! accepted title at once, to have room for the next one, and a later run asks
//! the core for it. If the core lost it, that title is read again.
//!
//! The worker keeps a read's other files until all were accepted and the pass
//! ended, until the read is released, or until `keep_secs` passed since its
//! last pass ended. It also gives up reads no pass uses, the longest unused
//! first: as few as are needed when a read or an encode would otherwise fail
//! for lack of room, and one when it holds more reads than it may. A read
//! whose record is missing or does not decode when the worker starts goes too,
//! and so does a file that does not fit the request. A new run with the same [`ReadId`] sends from the kept files, and starts a reader only
//! when some are missing or damaged there: a title is then read alone, but a
//! whole-disc reader reads the whole disc, and only the chunks the core does
//! not hold are sent of it.
//!
//! # A read that stays with the worker
//!
//! With [`Resume::hold`] a whole-disc read, or a read of parts of its clips
//! ([`crate::clip_ranges`]), is kept and not sent: the worker
//! makes the disc's titles from its own copy ([`crate::kept`]). Such a pass
//! reads, retries and compares as any other. No file of it is finished, so its
//! report's [`accepted`](crate::messages::PassReport::accepted) names instead
//! every file the worker holds whole, by its BLAKE3, with its reader and what
//! that could not read, and says it anew in each report. What an earlier read
//! left is checked against its hashes first; a file that changed is read again.
//!
//! The worker is never done with such a read by itself. It stays until it is
//! released, until `keep_secs` passed since a pass last used it, or until it
//! makes way as any kept read may.
//!
//! # How well an accepted file was read
//!
//! A finish says nothing of damage. The report of a resumed pass does, however
//! the pass ended: [`PassReport::accepted`](crate::messages::PassReport::accepted)
//! names every file the core has accepted, by the BLAKE3 it was accepted by,
//! with its reader and what that reader could not read ([`AcceptedFile`]). A
//! worker that ends without a report, or whose report is not answered, says it
//! in the next report of the same read:
//!
//! - The worker keeps these records with the read, on its disk, and without
//!   the files they are about when those are gone. It drops them when a report
//!   that carried them was answered 2xx, and with a read that is released, has
//!   lapsed or is one too many. A read given up for its room leaves them.
//! - So the core stores what a report says of its files before it answers it.
//!   When it cannot, it answers as it does for any other failure of its store,
//!   and is told again.
//! - The core keys a record by the file's index and BLAKE3, joins it to what it
//!   has of the same bytes ([`AcceptedFile::after`]), and passes over one for a
//!   file it does not hold accepted by that BLAKE3. Damage once told of some
//!   bytes is never taken back.
//! - A file accepted with no record is one nobody vouched for, not a good one.
//!   An older worker sends none. One killed before it noted the record, or
//!   whose finish was accepted and the answer lost, has none until it sends the
//!   file again. The core asks for the read again.
//!
//! A file goes up as soon as its reader has written it, and its finish does not
//! wait for the reader's end. Only then has the reader had its last word on it:
//! it may name damage it had not, call the file incomplete, or say that it
//! could not check hashes. A record from before that is
//! [`provisional`](AcceptedFile::provisional). It stays so when the reader was
//! stopped or failed; the next read of the disc then has the last word.

use std::fmt;
use std::str::FromStr;

use blake3::hazmat::{self, HasherExt, Mode};
use serde::de::Deserializer;
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};

use scryer_transcode_command::{PassKind, PassSpec, RangeRead, ReaderKind, TitleSource};

use crate::api::MAX_UPLOAD_BLOCK;
use crate::error::{ErrorKind, LinkError};

/// Bytes of a chunk, but for a file's last. A power of two times BLAKE3's
/// own chunk, so every chunk is a whole subtree.
pub const CHUNK: u64 = 4 << 20;
const _: () = assert!(CHUNK == MAX_UPLOAD_BLOCK as u64 && CHUNK.is_power_of_two() && CHUNK > blake3::CHUNK_LEN as u64);

/// The largest file sent in chunks (1 TiB, far past any disc). Its hashes
/// take 8 MiB.
pub const MAX_CHUNKED_FILE: u64 = 1 << 40;

/// The most chunks one request asks about: the hashes of 64 GiB of a file.
pub const MAX_WINDOW: u32 = 16 * 1024;
/// The largest answer to such a request.
pub const MAX_WINDOW_BYTES: usize = MAX_WINDOW as usize / 8 + MAX_WINDOW as usize * 32;

/// Header carrying a chunk's hash (64 lower-case hex digits).
pub const CHUNK_HASH_HEADER: &str = "x-blake3";

/// The longest a core may have a worker keep a read (30 days).
pub const MAX_KEEP_SECS: u32 = 30 * 24 * 3600;

/// The most reads one `release_reads` names.
pub const MAX_RELEASED_READS: usize = 1024;

/// A chunk's or a file's BLAKE3.
pub type Hash = [u8; 32];

/// What a core asks of a pass whose files are sent in chunks and kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resume {
    /// How long the worker keeps the read's files after a pass that did not
    /// deliver them all, in seconds: 1 to [`MAX_KEEP_SECS`].
    pub keep_secs: u32,
    /// The files a disc's menu is drawn from may be sent and finished while
    /// the reader still runs, ahead of every other file, and sent again
    /// under the same lease if its last word on them differs ("Files sent
    /// ahead of their reader's end"). Absent, so false, from a core built
    /// before it: the worker then sends nothing ahead. A worker built before
    /// it passes over it and sends every file as it did.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub menu_first: bool,
    /// The read stays with the worker: it keeps every file as it would one
    /// not delivered yet, sends none, and reports which it has whole ("A read
    /// that stays with the worker"). Absent, so false, from a core built before
    /// it. Sent only to a worker whose check-in sets `optical.hold_reads`: one
    /// built before it would send the files.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hold: bool,
    /// The core takes the whole chunks of a title while its reader still writes
    /// it, before anyone knows its size ("A file whose size comes later").
    /// Only for a `disc_title_read`. Absent, so false, from a core built before
    /// it, which would refuse them: the worker then sends a title once its
    /// reader has ended. A worker built before it passes over it and does the
    /// same.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub size_later: bool,
}

impl Resume {
    /// Whether a pass of `spec` may carry this.
    pub fn valid_for(&self, spec: &PassSpec) -> bool {
        (1..=MAX_KEEP_SECS).contains(&self.keep_secs)
            && resumable(spec)
            && (!self.menu_first || spec.kind == PassKind::DiscRead)
            && (!self.hold || matches!(spec.kind, PassKind::DiscRead | PassKind::DiscRangeRead))
            && !(self.menu_first && self.hold)
            && (!self.size_later || spec.kind == PassKind::DiscTitleRead)
    }
}

/// Whether the files of a pass of `spec` can be sent in chunks: it reads a
/// disc's files, parts of them or titles, and no file of it is past [`MAX_CHUNKED_FILE`]. A
/// title's cap may be; its MKV may not.
pub fn resumable(spec: &PassSpec) -> bool {
    match spec.kind {
        PassKind::DiscRead => spec.disc_read.as_ref().is_some_and(|r| r.files.iter().all(|f| f.length <= MAX_CHUNKED_FILE)),
        PassKind::DiscTitleRead => spec.title_read.is_some(),
        PassKind::DiscRangeRead => spec.range_read.as_ref().and_then(RangeRead::merged).is_some_and(|files| files.iter().all(|f| f.length <= MAX_CHUNKED_FILE)),
        PassKind::Transcode
        | PassKind::Remux
        | PassKind::Compare
        | PassKind::DiscNavigation
        | PassKind::Stills
        | PassKind::PreviewClip
        | PassKind::MenuText
        | PassKind::DiscTitleScan
        | PassKind::DiscMenuClips
        | PassKind::TitleBuild
        | PassKind::Unknown => false,
    }
}

/// What a disc read is of: the disc and the files or titles read, whatever
/// job, run, reader or size cap reads them. 32 lower-case hex digits.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ReadId([u8; 16]);

impl ReadId {
    /// The id of what a pass of `spec` reads from the disc with this
    /// `fingerprint`; `None` for a pass that is not [`resumable`].
    pub fn of(fingerprint: &[u8; 32], spec: &PassSpec) -> Option<Self> {
        if !resumable(spec) {
            return None;
        }
        let mut h = blake3::Hasher::new_derive_key("scryer-transcode disc read id v1");
        h.update(fingerprint);
        let number = |h: &mut blake3::Hasher, n: u64| {
            h.update(&n.to_be_bytes());
        };
        if let Some(read) = spec.disc_read.as_ref().filter(|_| spec.kind == PassKind::DiscRead) {
            h.update(b"files");
            number(&mut h, read.files.len() as u64);
            for f in &read.files {
                number(&mut h, f.path.len() as u64);
                h.update(f.path.as_bytes());
                number(&mut h, f.length);
            }
        } else if let Some(read) = spec.range_read.as_ref().filter(|_| spec.kind == PassKind::DiscRangeRead) {
            let files = read.merged()?;
            h.update(b"ranges");
            number(&mut h, files.len() as u64);
            for f in &files {
                number(&mut h, f.path.len() as u64);
                h.update(f.path.as_bytes());
                number(&mut h, f.offset);
                number(&mut h, f.length);
            }
        } else {
            let read = spec.title_read.as_ref()?;
            h.update(b"titles");
            number(&mut h, read.titles.len() as u64);
            for t in &read.titles {
                let (kind, n) = match t.source {
                    TitleSource::Playlist { number } => (b"playlist", number),
                    TitleSource::Clip { number } => (b"clipfile", number),
                    TitleSource::Title { number } => (b"dvdtitle", number),
                    TitleSource::Unknown => return None,
                };
                h.update(kind);
                number(&mut h, n.into());
                number(&mut h, t.clips.len() as u64);
                for &clip in &t.clips {
                    number(&mut h, clip.into());
                }
            }
        }
        let mut id = [0; 16];
        h.finalize_xof().fill(&mut id);
        Some(Self(id))
    }
}

impl fmt::Display for ReadId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl fmt::Debug for ReadId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ReadId({self})")
    }
}

/// Not the one spelling of a [`ReadId`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotAReadId;

impl fmt::Display for NotAReadId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a read id")
    }
}

impl std::error::Error for NotAReadId {}

impl FromStr for ReadId {
    type Err = NotAReadId;
    fn from_str(s: &str) -> Result<Self, NotAReadId> {
        parse_hex(s.as_bytes()).map(Self).ok_or(NotAReadId)
    }
}

impl Serialize for ReadId {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ReadId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?.parse().map_err(serde::de::Error::custom)
    }
}

/// Exactly `N` bytes in lower-case hex.
fn parse_hex<const N: usize>(s: &[u8]) -> Option<[u8; N]> {
    let digit = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    };
    let (pairs, rest) = s.as_chunks::<2>();
    if pairs.len() != N || !rest.is_empty() {
        return None;
    }
    let mut out = [0; N];
    for (o, [high, low]) in out.iter_mut().zip(pairs) {
        *o = digit(*high)? << 4 | digit(*low)?;
    }
    Some(out)
}

/// The value of [`CHUNK_HASH_HEADER`].
pub fn hash_header_value(hash: &Hash) -> String {
    use fmt::Write;
    hash.iter().fold(String::with_capacity(64), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Exactly 64 lower-case hex digits.
pub fn parse_hash_header(v: &[u8]) -> Option<Hash> {
    parse_hex(v)
}

/// How many chunks a file of `size` bytes has; `None` past
/// [`MAX_CHUNKED_FILE`].
pub fn chunk_count(size: u64) -> Option<u32> {
    (size <= MAX_CHUNKED_FILE).then(|| size.div_ceil(CHUNK)).and_then(|n| n.try_into().ok())
}

/// The offset and length of chunk `index` of a file of `size` bytes; `None`
/// when it has no such chunk.
pub fn chunk_span(size: u64, index: u32) -> Option<(u64, u64)> {
    let offset = u64::from(index) * CHUNK;
    (index < chunk_count(size)?).then(|| (offset, CHUNK.min(size - offset)))
}

/// The hash of chunk `index` of a file of `size` bytes: the chaining value
/// of its subtree, or the file's BLAKE3 when the file is one chunk. `None`
/// when `data` is not of that chunk's length.
pub fn chunk_hash(size: u64, index: u32, data: &[u8]) -> Option<Hash> {
    let (offset, len) = chunk_span(size, index)?;
    if data.len() as u64 != len {
        return None;
    }
    if size <= CHUNK {
        return Some(*blake3::hash(data).as_bytes());
    }
    let mut h = blake3::Hasher::new();
    h.set_input_offset(offset).update(data);
    Some(h.finalize_non_root())
}

/// The size of a file sent in chunks, as a request about them states it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileSize {
    /// This many bytes.
    Known(u64),
    /// Not known yet: its reader still writes it. Only whole chunks of it are
    /// sent ("A file whose size comes later").
    Open,
}

/// How [`FileSize::Open`] is spelt in a request.
pub(crate) const OPEN: &str = "open";

impl fmt::Display for FileSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Known(size) => size.fmt(f),
            Self::Open => f.write_str(OPEN),
        }
    }
}

impl FileSize {
    /// The size the hashes of the file's chunks are taken for. That of an
    /// open file is any past one chunk: its whole chunks hash the same in all
    /// of them.
    fn hashed_as(self) -> u64 {
        match self {
            Self::Known(size) => size,
            Self::Open => MAX_CHUNKED_FILE,
        }
    }

    /// How many chunks the file has, or may have; `None` past
    /// [`MAX_CHUNKED_FILE`].
    pub fn chunks(self) -> Option<u32> {
        chunk_count(self.hashed_as())
    }

    /// [`chunk_span`]; every chunk of an open file is a whole one.
    pub fn span(self, index: u32) -> Option<(u64, u64)> {
        chunk_span(self.hashed_as(), index)
    }

    /// [`chunk_hash`]; of an open file, as a chunk of one longer than it.
    pub fn hash(self, index: u32, data: &[u8]) -> Option<Hash> {
        chunk_hash(self.hashed_as(), index, data)
    }
}

/// Which chunks of a file are held, and their hashes.
#[derive(Clone, PartialEq, Eq)]
pub struct ChunkMap {
    size: FileSize,
    /// One for each chunk; of an open file, up to the last one held.
    hashes: Vec<Option<Hash>>,
    held: u32,
}

impl fmt::Debug for ChunkMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ChunkMap({} of {} chunks, {} bytes)", self.held, self.hashes.len(), self.size)
    }
}

/// The first bytes of [`ChunkMap::encode`], of a file of a known size and of
/// an open one. One that does not know the second takes it for no map.
const MAP_MAGIC: &[u8; 8] = b"stchunk1";
const OPEN_MAGIC: &[u8; 8] = b"stchunko";
/// Magic and size (of an open file, the count of chunks) before the window,
/// BLAKE3 of all of it after.
const MAP_HEAD: usize = 16;
const MAP_SEAL: usize = 32;

/// The largest [`ChunkMap::encode`] of a file of `size` bytes, and of an open
/// file no longer than that; `None` past [`MAX_CHUNKED_FILE`].
pub fn max_map_bytes(size: u64) -> Option<usize> {
    let n = chunk_count(size)? as usize;
    Some(MAP_HEAD + n.div_ceil(8) + n * 32 + MAP_SEAL)
}

impl ChunkMap {
    /// No chunk held of a file of `size` bytes; `None` past
    /// [`MAX_CHUNKED_FILE`].
    pub fn new(size: u64) -> Option<Self> {
        Some(Self { size: FileSize::Known(size), hashes: vec![None; chunk_count(size)? as usize], held: 0 })
    }

    /// No chunk held of a file whose size comes later. It takes no room for
    /// chunks it does not hold.
    pub fn open() -> Self {
        Self { size: FileSize::Open, hashes: Vec::new(), held: 0 }
    }

    /// No chunk held of a file of `size`; `None` past [`MAX_CHUNKED_FILE`].
    pub fn of(size: FileSize) -> Option<Self> {
        match size {
            FileSize::Known(size) => Self::new(size),
            FileSize::Open => Some(Self::open()),
        }
    }

    pub fn size(&self) -> FileSize {
        self.size
    }

    /// What this holds of the file when its size is `size`: all of it when that
    /// is this map's own, and between an open file and one of a known size the
    /// chunks that are whole in both. `None` between two known sizes, which are
    /// two files, and past [`MAX_CHUNKED_FILE`].
    pub fn stated(self, size: FileSize) -> Option<Self> {
        if self.size == size {
            return Some(self);
        }
        let known = match (self.size, size) {
            (FileSize::Known(known), FileSize::Open) | (FileSize::Open, FileSize::Known(known)) => known,
            (FileSize::Known(_), FileSize::Known(_)) | (FileSize::Open, FileSize::Open) => return None,
        };
        let mut stated = Self::of(size)?;
        // The hash of a file's only chunk is the file's own.
        let whole = if known > CHUNK { known / CHUNK } else { 0 };
        for (index, hash) in (0..).zip(self.hashes).take_while(|(index, _)| u64::from(*index) < whole) {
            stated.set(index, hash);
        }
        Some(stated)
    }

    /// How many chunks the file has; of an open one, up to the last one held.
    pub fn chunks(&self) -> u32 {
        self.hashes.len() as u32
    }

    /// How many are held.
    pub fn held(&self) -> u32 {
        self.held
    }

    /// Whether every chunk is held. Never of an open file.
    pub fn whole(&self) -> bool {
        match self.size {
            FileSize::Known(_) => self.held == self.chunks(),
            FileSize::Open => false,
        }
    }

    /// The hash of chunk `index`, when it is held.
    pub fn get(&self, index: u32) -> Option<Hash> {
        self.hashes.get(index as usize).copied().flatten()
    }

    /// Note chunk `index` as held with `hash`, or as not held. An index past
    /// the file changes nothing.
    pub fn set(&mut self, index: u32, hash: Option<Hash>) {
        let open = self.size == FileSize::Open;
        if open && hash.is_some() && index >= self.chunks() && self.size.span(index).is_some() {
            self.hashes.resize(index as usize + 1, None);
        }
        if let Some(slot) = self.hashes.get_mut(index as usize) {
            self.held -= u32::from(slot.is_some());
            self.held += u32::from(hash.is_some());
            *slot = hash;
        }
        while open && self.hashes.last().is_some_and(Option::is_none) {
            self.hashes.pop();
        }
    }

    /// The chunks of `self` that `other` does not hold with the same hash.
    pub fn missing_from(&self, other: &Self) -> Vec<u32> {
        (0..self.chunks()).filter(|&i| other.size != self.size || other.get(i).is_none() || other.get(i) != self.get(i)).collect()
    }

    /// The BLAKE3 of the whole file; `None` while a chunk is not held, and of
    /// an open file.
    pub fn root(&self) -> Option<Hash> {
        let FileSize::Known(size) = self.size else { return None };
        let all: Vec<Hash> = self.hashes.iter().copied().collect::<Option<_>>()?;
        Some(match all.as_slice() {
            [] => *blake3::hash(b"").as_bytes(),
            [one] => *one,
            _ => {
                let (left, right) = halves(&all, size);
                *hazmat::merge_subtrees_root(&left, &right, Mode::Hash).as_bytes()
            }
        })
    }

    /// The answer for `count` chunks from `from`, as this module's
    /// documentation gives it; `None` when they are not all chunks of the file
    /// (which an open one may yet have) or are more than [`MAX_WINDOW`].
    pub fn window(&self, from: u32, count: u32) -> Option<Vec<u8>> {
        window_fits(self.size.chunks()?, from, count).then(|| self.part(from, count))
    }

    fn part(&self, from: u32, count: u32) -> Vec<u8> {
        let slots = self.hashes.iter().skip(from as usize).take(count as usize);
        let mut out = vec![0; count.div_ceil(8) as usize];
        for (i, hash) in slots.enumerate() {
            if let Some(hash) = hash {
                out[i / 8] |= 1 << (i % 8);
                out.extend_from_slice(hash);
            }
        }
        out
    }

    /// Take in a peer's [`window`](Self::window) of the same request. A body
    /// that is not exactly one changes nothing.
    pub fn take_window(&mut self, from: u32, count: u32, body: &[u8]) -> Result<(), LinkError> {
        if !self.size.chunks().is_some_and(|chunks| window_fits(chunks, from, count)) {
            return Err(LinkError::new(ErrorKind::Protocol, "a window outside the file"));
        }
        self.take_part(from, count, body)
    }

    fn take_part(&mut self, from: u32, count: u32, body: &[u8]) -> Result<(), LinkError> {
        let bad = || LinkError::new(ErrorKind::Protocol, "a malformed chunk window");
        let count = count as usize;
        let (bits, hashes) = body.split_at_checked(count.div_ceil(8)).ok_or_else(bad)?;
        let (hashes, rest) = hashes.as_chunks::<32>();
        let set = |i: usize| bits[i / 8] >> (i % 8) & 1 == 1;
        let held: usize = bits.iter().map(|b| b.count_ones() as usize).sum();
        if !rest.is_empty() || held != hashes.len() || (count..bits.len() * 8).any(set) {
            return Err(bad());
        }
        let mut hashes = hashes.iter();
        for i in 0..count {
            let hash = if set(i) { hashes.next().copied() } else { None };
            self.set(from + i as u32, hash);
        }
        Ok(())
    }

    /// The map as a file: what it is, the size, every chunk as in one window,
    /// and a BLAKE3 of all that, so a torn or damaged file is not taken.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(MAP_HEAD + self.hashes.len().div_ceil(8) + self.held as usize * 32 + MAP_SEAL);
        let (magic, size) = match self.size {
            FileSize::Known(size) => (MAP_MAGIC, size),
            FileSize::Open => (OPEN_MAGIC, u64::from(self.chunks())),
        };
        out.extend_from_slice(magic);
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(&self.part(0, self.chunks()));
        let seal = blake3::hash(&out);
        out.extend_from_slice(seal.as_bytes());
        out
    }

    /// Read [`encode`](Self::encode)'s form back; `None` for anything else.
    pub fn decode(b: &[u8]) -> Option<Self> {
        let (body, seal) = b.split_last_chunk::<MAP_SEAL>()?;
        let (magic, rest) = body.split_first_chunk::<8>()?;
        let (size, window) = rest.split_first_chunk::<8>()?;
        if blake3::hash(body) != *seal {
            return None;
        }
        let size = u64::from_be_bytes(*size);
        let (mut map, chunks) = match magic {
            MAP_MAGIC => (Self::new(size)?, chunk_count(size)?),
            OPEN_MAGIC => (Self::open(), u32::try_from(size).ok().filter(|chunks| Some(*chunks) <= FileSize::Open.chunks())?),
            _ => return None,
        };
        map.take_part(0, chunks, window).ok()?;
        // That of an open file ends with a chunk it holds.
        (map.chunks() == chunks).then_some(map)
    }
}

/// Whether `count` chunks from `from` are 1 to [`MAX_WINDOW`] chunks of a
/// file of `chunks`.
pub fn window_fits(chunks: u32, from: u32, count: u32) -> bool {
    (1..=MAX_WINDOW).contains(&count) && from.checked_add(count).is_some_and(|end| end <= chunks)
}

/// The chaining values of the two subtrees under a node of `len` bytes, of
/// two or more chunks.
fn halves(chunks: &[Hash], len: u64) -> (Hash, Hash) {
    let left = hazmat::left_subtree_len(len);
    let (l, r) = chunks.split_at((left / CHUNK) as usize);
    (subtree(l, left), subtree(r, len - left))
}

/// The chaining value of a subtree of `len` bytes below the root. As deep as
/// the logarithm of the chunk count.
fn subtree(chunks: &[Hash], len: u64) -> Hash {
    if let [one] = chunks {
        return *one;
    }
    let (left, right) = halves(chunks, len);
    hazmat::merge_subtrees_non_root(&left, &right, Mode::Hash)
}

/// What a resumed pass did with the files kept, in its report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptUse {
    /// Files (or titles) the worker already had when the pass began, those
    /// the core had accepted of a title read included. Each chunk sent of them
    /// was checked against its hash first; one the core already held was not
    /// looked at.
    #[serde(default)]
    pub files: u32,
    /// Files it had that were found damaged or missing, and so were read
    /// from the disc again.
    #[serde(default)]
    pub damaged: u32,
    /// Chunks sent, each time one was sent.
    #[serde(default)]
    pub chunks_sent: u64,
    /// Chunks the core already held.
    #[serde(default)]
    pub chunks_held: u64,
}

/// What a file's reader could not read of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDamage {
    /// How many bytes; `None` when the reader cannot tell.
    #[serde(default)]
    pub bytes: Option<u64>,
}

/// How well a file (or title) that the core accepted, or that the worker holds
/// for it ([`Resume::hold`]), was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptedFile {
    /// Its place in the request's list.
    pub index: u32,
    /// The BLAKE3 it was accepted by, as its finish gave it, or it is held by.
    pub blake3: Hash,
    /// The reader that made it.
    pub reader: ReaderKind,
    /// `None`: its reader read all of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreadable: Option<FileDamage>,
    /// Its reader could not check it against the disc's hash table.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hashes_unverified: bool,
    /// Its reader had not ended done when this was said: more damage may be
    /// known later, and without any the file is not known to be good.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub provisional: bool,
    /// Another read of the same disc gave other bytes for it: neither is to
    /// be trusted. Sent with `unreadable`, which an older core knows.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reads_disagree: bool,
}

impl AcceptedFile {
    /// This, said after `earlier`. Of the same bytes both stand: damage and
    /// unchecked hashes stay, and a last word is not made provisional again.
    /// Of other bytes `earlier` says nothing.
    pub fn after(self, earlier: &Self) -> Self {
        if (self.index, self.blake3) != (earlier.index, earlier.blake3) {
            return self;
        }
        let unreadable = match (self.unreadable, earlier.unreadable) {
            (Some(a), Some(b)) => Some(FileDamage { bytes: a.bytes.max(b.bytes) }),
            (a, b) => a.or(b),
        };
        Self {
            unreadable,
            hashes_unverified: self.hashes_unverified || earlier.hashes_unverified,
            provisional: self.provisional && earlier.provisional,
            reads_disagree: self.reads_disagree || earlier.reads_disagree,
            ..self
        }
    }

    /// Whether the file is known to hold all the disc has of it.
    pub fn whole(&self) -> bool {
        self.unreadable.is_none() && !self.provisional && !self.reads_disagree
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scryer_transcode_command::{CLIP_UNIT, ClipRange, DiscFile, DiscRead, TitleRead, TitleRequest};

    /// Bytes no two KiB of which are alike.
    fn bytes(len: u64) -> Vec<u8> {
        let mut out: Vec<u8> = (0..len.div_ceil(1024)).flat_map(|i| [i.to_be_bytes(); 128]).flatten().collect();
        out.truncate(len as usize);
        out
    }

    fn map_of(data: &[u8]) -> ChunkMap {
        let size = data.len() as u64;
        let mut map = ChunkMap::new(size).unwrap();
        for i in 0..map.chunks() {
            let (at, len) = chunk_span(size, i).unwrap();
            map.set(i, chunk_hash(size, i, &data[at as usize..][..len as usize]));
        }
        map
    }

    /// The hashes of the chunks give the BLAKE3 of the file, for every shape
    /// of tree: empty, one chunk, whole chunks, a last chunk of one byte and
    /// one that is short.
    #[test]
    fn the_root_of_the_chunks_is_the_blake3_of_the_file() {
        for size in [0, 1, 1025, CHUNK - 1, CHUNK, CHUNK + 1, 2 * CHUNK, 3 * CHUNK + 1023, 5 * CHUNK + 1] {
            let data = bytes(size);
            let map = map_of(&data);
            assert!(map.whole());
            assert_eq!(u64::from(map.chunks()), size.div_ceil(CHUNK));
            assert_eq!(map.root(), Some(*blake3::hash(&data).as_bytes()), "{size} bytes");
        }
    }

    #[test]
    fn a_chunk_is_hashed_at_its_place_and_length() {
        let data = bytes(2 * CHUNK + 5);
        let size = data.len() as u64;
        let first = &data[..CHUNK as usize];
        assert_ne!(chunk_hash(size, 0, first), chunk_hash(size, 1, first), "the same bytes elsewhere are another chunk");
        assert_eq!(chunk_hash(size, 0, &first[1..]), None);
        assert_eq!(chunk_hash(size, 2, first), None, "the last chunk is short");
        assert_eq!(chunk_hash(size, 3, b""), None);
        assert_eq!(chunk_hash(0, 0, b""), None);
        assert_eq!(chunk_span(size, 2), Some((2 * CHUNK, 5)));
        assert_eq!(chunk_count(MAX_CHUNKED_FILE), Some(1 << 18));
        assert_eq!(chunk_count(MAX_CHUNKED_FILE + 1), None);
        assert!(ChunkMap::new(u64::MAX).is_none());
    }

    #[test]
    fn a_missing_chunk_leaves_no_root_and_is_the_one_missing() {
        let all = map_of(&bytes(5 * CHUNK + 9));
        let mut some = all.clone();
        some.set(1, None);
        some.set(4, Some([7; 32]));
        some.set(6, Some([7; 32]));
        assert_eq!((some.held(), some.whole(), some.root()), (5, false, None));
        assert_eq!(all.missing_from(&some), [1, 4]);
        assert_eq!(all.missing_from(&all), [0u32; 0]);
        assert_eq!(all.missing_from(&ChunkMap::new(5 * CHUNK + 8).unwrap()).len(), 6, "another size holds nothing of this file");
    }

    /// The whole chunks of a file still being written, hashed before its size
    /// is known, are those of the file it becomes; its last one is not, and a
    /// file of one chunk has none of them.
    #[test]
    fn chunks_sent_before_the_size_is_known_are_the_finished_files() {
        for size in [1, CHUNK - 1, CHUNK, CHUNK + 1, 2 * CHUNK, 3 * CHUNK + 1023, 5 * CHUNK] {
            let data = bytes(size);
            let mut open = ChunkMap::open();
            for (i, chunk) in (0..).zip(data.as_chunks::<{ CHUNK as usize }>().0) {
                open.set(i, FileSize::Open.hash(i, chunk));
            }
            assert_eq!(u64::from(open.held()), size / CHUNK);
            assert!(!open.whole() && open.root().is_none(), "nothing accepts a file without a size");
            let whole = map_of(&data);
            let mut settled = open.clone().stated(FileSize::Known(size)).unwrap();
            let last = whole.chunks() - 1;
            let expected: Vec<u32> = match size {
                ..=CHUNK => vec![0],
                _ if size.is_multiple_of(CHUNK) => vec![],
                _ => vec![last],
            };
            assert_eq!(whole.missing_from(&settled), expected, "{size} bytes");
            settled.set(last, whole.get(last));
            assert_eq!(settled.root(), Some(*blake3::hash(&data).as_bytes()), "{size} bytes");
            // And back, for a read of the same title again.
            let expected = if size > CHUNK { open } else { ChunkMap::open() };
            assert_eq!(whole.stated(FileSize::Open), Some(expected), "{size} bytes");
        }
    }

    #[test]
    fn a_size_settled_below_what_is_held_drops_what_is_past_it() {
        let mut open = ChunkMap::open();
        (0..6).for_each(|i| open.set(i, Some([i as u8; 32])));
        let settled = open.clone().stated(FileSize::Known(3 * CHUNK + 1)).unwrap();
        assert_eq!((settled.held(), settled.chunks(), settled.get(3)), (3, 4, None));
        assert_eq!(settled.clone().stated(FileSize::Known(3 * CHUNK + 2)), None, "two sizes are two files");
        assert_eq!(open.clone().stated(FileSize::Open), Some(open.clone()));
        assert_eq!(open.stated(FileSize::Known(MAX_CHUNKED_FILE + 1)), None);
    }

    /// The map of an open file is as long as what it holds, answers for chunks
    /// it may yet have, and is kept and read back as itself.
    #[test]
    fn an_open_map_grows_with_its_chunks_and_reads_back() {
        let mut map = ChunkMap::open();
        assert_eq!(map.window(0, 9).unwrap(), [0, 0]);
        map.set(4, Some([4; 32]));
        map.set(1, Some([1; 32]));
        map.set(1 << 18, Some([9; 32]));
        assert_eq!((map.chunks(), map.held()), (5, 2), "nothing past the largest file");
        let window = map.window(1, 9).unwrap();
        assert_eq!(window, [&[0b1001, 0][..], &[1; 32], &[4; 32]].concat());
        let mut read = ChunkMap::open();
        read.take_window(1, 9, &window).unwrap();
        assert_eq!(read, map);
        assert!(map.window((1 << 18) - 1, 2).is_none() && map.window((1 << 18) - 1, 1).is_some());

        let file = map.encode();
        assert!(file.len() <= max_map_bytes(5 * CHUNK).unwrap());
        assert_eq!(ChunkMap::decode(&file), Some(map.clone()));
        for cut in 0..file.len() {
            assert_eq!(ChunkMap::decode(&file[..cut]), None);
        }
        let sealed = |chunks: u64, window: &[u8]| {
            let body = [&OPEN_MAGIC[..], &chunks.to_be_bytes(), window].concat();
            [&body[..], blake3::hash(&body).as_bytes()].concat()
        };
        assert_eq!(ChunkMap::decode(&sealed(0, &[])), Some(ChunkMap::open()));
        assert_eq!(ChunkMap::decode(&sealed(3, &[0])), None, "longer than what it holds");
        assert_eq!(ChunkMap::decode(&sealed(u64::MAX, &[])), None);

        map.set(4, None);
        assert_eq!((map.chunks(), map.held()), (2, 1));
        map.set(1, None);
        assert_eq!(map, ChunkMap::open());
    }

    #[test]
    fn windows_round_trip_and_refuse_every_other_body() {
        let size = 19 * CHUNK + 1;
        let mut map = ChunkMap::new(size).unwrap();
        for i in [0, 3, 8, 9, 17, 19] {
            map.set(i, Some([i as u8; 32]));
        }
        let mut read = ChunkMap::new(size).unwrap();
        for (from, count) in [(0, 9), (9, 11)] {
            read.take_window(from, count, &map.window(from, count).unwrap()).unwrap();
        }
        assert_eq!(read, map);
        assert_eq!(map.window(17, 3).unwrap(), [&[0b101][..], &[17; 32], &[19; 32]].concat(), "the wire form is fixed");
        for (from, count) in [(0, 0), (0, 21), (20, 1), (u32::MAX, 2), (0, MAX_WINDOW + 1)] {
            assert!(map.window(from, count).is_none());
            assert!(read.take_window(from, count, &[]).is_err());
        }
        let good = map.window(17, 3).unwrap();
        for bad in [&good[..64], &[], &[&good[..], &[0]].concat(), &[&good[..], &[0; 32]].concat(), &[&[0b1101][..], &[1; 96]].concat()] {
            assert_eq!(read.take_window(17, 3, bad).unwrap_err().kind(), ErrorKind::Protocol);
        }
        assert_eq!(read, map);
        // The whole of the largest window is within its bound.
        let mut full = ChunkMap::new(u64::from(MAX_WINDOW) * CHUNK).unwrap();
        (0..MAX_WINDOW).for_each(|i| full.set(i, Some([1; 32])));
        assert_eq!(full.window(0, MAX_WINDOW).unwrap().len(), MAX_WINDOW_BYTES);
    }

    #[test]
    fn a_map_file_reads_back_and_a_torn_one_does_not() {
        for size in [0, 5, 9 * CHUNK + 2] {
            let mut map = ChunkMap::new(size).unwrap();
            map.set(0, Some([3; 32]));
            map.set(8, Some([4; 32]));
            let file = map.encode();
            assert!(file.len() <= max_map_bytes(size).unwrap());
            assert_eq!(ChunkMap::decode(&file), Some(map));
            for cut in 0..file.len() {
                assert_eq!(ChunkMap::decode(&file[..cut]), None);
                let mut flipped = file.clone();
                flipped[cut] ^= 1;
                assert_eq!(ChunkMap::decode(&flipped), None);
            }
        }
        let hundred_gb = max_map_bytes(100_000_000_000).unwrap();
        assert_eq!((chunk_count(100_000_000_000), hundred_gb), (Some(23_842), 765_973));
    }

    #[test]
    fn hash_headers_have_one_spelling() {
        let hash = *blake3::hash(b"x").as_bytes();
        let text = hash_header_value(&hash);
        assert_eq!(text, blake3::hash(b"x").to_hex().as_str());
        assert_eq!(parse_hash_header(text.as_bytes()), Some(hash));
        for bad in [&text[1..], &text.to_uppercase(), &format!("{text}00"), &text.replace(|c: char| c.is_ascii_digit(), "g"), ""] {
            assert_eq!(parse_hash_header(bad.as_bytes()), None);
        }
    }

    fn pass(kind: PassKind, disc_read: Option<DiscRead>, title_read: Option<TitleRead>) -> PassSpec {
        let json = serde_json::json!({"kind": kind, "tracks": [], "disc_read": disc_read, "title_read": title_read});
        serde_json::from_value(json).unwrap()
    }

    fn files(readers: Vec<ReaderKind>, length: u64) -> PassSpec {
        let files = vec![DiscFile { path: "BDMV/index.bdmv".into(), length: 3 }, DiscFile { path: "BDMV/STREAM/00001.m2ts".into(), length }];
        pass(PassKind::DiscRead, Some(DiscRead { readers, files }), None)
    }

    fn titles(source: TitleSource, clips: Vec<u32>, max_bytes: u64) -> PassSpec {
        pass(PassKind::DiscTitleRead, None, Some(TitleRead { titles: vec![TitleRequest { source, clips, max_bytes }] }))
    }

    /// The id is of the disc and what is read, not of how. Its value is what
    /// both ends have on disk, so it is fixed here.
    #[test]
    fn a_read_id_is_the_disc_and_what_is_read() {
        let disc = [9; 32];
        let base = ReadId::of(&disc, &files(vec![ReaderKind::MakeMkv], 10)).unwrap();
        assert_eq!(ReadId::of(&disc, &files(vec![ReaderKind::FreeMkv, ReaderKind::MakeMkv], 10)), Some(base), "the readers are not part of it");
        let playlist = |n| TitleSource::Playlist { number: n };
        let title = ReadId::of(&disc, &titles(playlist(1), vec![1, 2], 100)).unwrap();
        assert_eq!(ReadId::of(&disc, &titles(playlist(1), vec![1, 2], 200)), Some(title), "a title's cap is not part of it");
        let others = [
            ReadId::of(&[8; 32], &files(vec![ReaderKind::MakeMkv], 10)),
            ReadId::of(&disc, &files(vec![ReaderKind::MakeMkv], 11)),
            ReadId::of(&disc, &titles(playlist(2), vec![1, 2], 100)),
            ReadId::of(&disc, &titles(playlist(1), vec![1], 100)),
            ReadId::of(&disc, &titles(TitleSource::Clip { number: 1 }, vec![1], 100)),
        ];
        let distinct: std::collections::HashSet<_> = others.iter().map(|o| o.unwrap()).chain([base, title]).collect();
        assert_eq!(distinct.len(), 7);
        assert_eq!((base.to_string().as_str(), title.to_string().as_str()), ("037477d7dbb092d1cc2a8748767a5a9b", "347fae08761b20444c64a37d989f8e1b"));
        assert_eq!(base.to_string().parse(), Ok(base));
        assert_eq!(serde_json::from_value::<ReadId>(serde_json::to_value(base).unwrap()).unwrap(), base);
        for bad in ["", "../../../../../../../../../../..", "ABCDEF00ABCDEF00ABCDEF00ABCDEF00", "0123"] {
            assert_eq!(bad.parse::<ReadId>(), Err(NotAReadId));
        }
    }

    #[test]
    fn only_a_disc_read_within_its_bounds_is_resumed() {
        let keep = |keep_secs| Resume { keep_secs, menu_first: false, hold: false, size_later: false };
        let read = files(vec![ReaderKind::MakeMkv], 10);
        assert!(keep(1).valid_for(&read) && keep(MAX_KEEP_SECS).valid_for(&read));
        assert!(!keep(0).valid_for(&read) && !keep(MAX_KEEP_SECS + 1).valid_for(&read));
        assert!(!keep(1).valid_for(&files(vec![ReaderKind::MakeMkv], MAX_CHUNKED_FILE + 1)));
        assert!(keep(1).valid_for(&titles(TitleSource::Playlist { number: 1 }, vec![1], u64::MAX)));
        // Only a title's size comes later.
        let later = Resume { size_later: true, ..keep(1) };
        assert!(later.valid_for(&titles(TitleSource::Playlist { number: 1 }, vec![1], 10)) && !later.valid_for(&read));
        // Only a read of the disc's own files stays with the worker, and then nothing goes
        // ahead of it.
        let held = Resume { hold: true, ..keep(1) };
        assert!(held.valid_for(&read));
        assert!(!held.valid_for(&titles(TitleSource::Playlist { number: 1 }, vec![1], 10)));
        assert!(!Resume { menu_first: true, ..held }.valid_for(&read));
        let other = pass(PassKind::DiscTitleScan, None, None);
        assert!(!keep(1).valid_for(&other));
        assert_eq!(ReadId::of(&[0; 32], &other), None);
    }

    /// The id is of what is read off the disc: the same units asked for in
    /// other words are the same read, and any other list is another one.
    #[test]
    fn a_read_id_covers_the_ranges_and_a_changed_list_is_another_read() {
        let part =
            |clip: u32, start: u64, length: u64| ClipRange { path: format!("BDMV/STREAM/{clip:05}.m2ts"), clip_length: 100 * CLIP_UNIT, offset: start, length };
        let ranges = |ranges: Vec<ClipRange>| -> PassSpec {
            serde_json::from_value(serde_json::json!({"kind": "disc_range_read", "tracks": [], "range_read": {"ranges": ranges}})).unwrap()
        };
        let id = |spec: &PassSpec| ReadId::of(&[9; 32], spec).unwrap();
        let read = ranges(vec![part(1, 0, 2 * CLIP_UNIT), part(2, 192, 192)]);
        let keep = Resume { keep_secs: 60, menu_first: false, hold: false, size_later: false };
        assert!(resumable(&read) && keep.valid_for(&read) && Resume { hold: true, ..keep }.valid_for(&read));
        assert!(!Resume { menu_first: true, ..keep }.valid_for(&read));
        assert_eq!(id(&read), id(&ranges(vec![part(2, 0, CLIP_UNIT), part(1, CLIP_UNIT, 1), part(1, 1, CLIP_UNIT - 1)])));
        let others = [
            ranges(vec![part(1, 0, 2 * CLIP_UNIT)]),
            ranges(vec![part(1, 0, 3 * CLIP_UNIT), part(2, 0, CLIP_UNIT)]),
            ranges(vec![part(1, CLIP_UNIT, 2 * CLIP_UNIT), part(2, 0, CLIP_UNIT)]),
            ranges(vec![part(1, 0, 2 * CLIP_UNIT), part(3, 0, CLIP_UNIT)]),
        ];
        let distinct: std::collections::HashSet<_> = others.iter().map(id).chain([id(&read)]).collect();
        assert_eq!(distinct.len(), 5);
        assert_ne!(ReadId::of(&[8; 32], &read), Some(id(&read)));
        let none = ranges(vec![]);
        assert!(!resumable(&none) && ReadId::of(&[9; 32], &none).is_none());
    }

    #[test]
    fn damage_told_of_the_same_bytes_is_never_taken_back() {
        let good = AcceptedFile {
            index: 1,
            blake3: [1; 32],
            reader: ReaderKind::FreeMkv,
            unreadable: None,
            hashes_unverified: false,
            provisional: false,
            reads_disagree: false,
        };
        let bad = |bytes| AcceptedFile { unreadable: Some(FileDamage { bytes }), ..good };
        assert!(good.whole() && !bad(None).whole() && !AcceptedFile { provisional: true, ..good }.whole());
        let doubted = AcceptedFile { reads_disagree: true, ..good };
        assert!(!doubted.whole());
        assert_eq!((good.after(&doubted), doubted.after(&good)), (doubted, doubted), "a read that agrees with one of two settles nothing");
        assert_eq!(good.after(&bad(Some(5))), bad(Some(5)));
        assert_eq!(bad(Some(5)).after(&good), bad(Some(5)));
        assert_eq!(bad(Some(5)).after(&bad(Some(9))), bad(Some(9)));
        assert_eq!(bad(None).after(&bad(Some(9))), bad(Some(9)));
        // A last word stands against a later provisional one, and ends one.
        let open = AcceptedFile { provisional: true, hashes_unverified: true, ..bad(Some(5)) };
        assert_eq!(good.after(&open), AcceptedFile { provisional: false, ..open });
        assert_eq!(open.after(&good), AcceptedFile { provisional: false, ..open });
        assert_eq!(open.after(&open), open);
        // Nothing is known of other bytes, nor of another file.
        assert_eq!(good.after(&AcceptedFile { blake3: [2; 32], ..open }), good);
        assert_eq!(good.after(&AcceptedFile { index: 2, ..open }), good);
    }
}
