//! The accepting side's guard rails, so a core built on this crate gets the
//! safe behaviour by default:
//!
//! - [`Leases`]: every request that names a source handle, a job, an upload
//!   target or a run resolves through the authenticated worker id to the
//!   lease the core granted it ([`Leases::authorize`]). A handler only ever
//!   holds an [`Authorized`] value; the job behind it is reachable only
//!   through the lease, and refusals carry `LINK_LEASE_UNKNOWN`.
//! - Upload assembly: a block is admitted only at or after the bytes already
//!   received and inside a stated window ([`UploadLimits::window`]), never
//!   overlapping another, within per-target, per-job and per-worker byte
//!   caps. A block cut off before it was written gives its range back. A
//!   finish is sealed only when every byte up to its size was written (no
//!   hole is ever filled with zeros), and the final rename runs only once
//!   the lease is checked again, off the lease lock; a lease that ended while
//!   it ran is reported, so the file is taken back ([`Leases::commit`]).
//! - Chunked disc files ([`crate::chunks`]): under a lease opened with
//!   [`Leases::allow_resumed_read`], a chunk is admitted at its place in a
//!   file of the size the pass allows, or within it while the size is not
//!   known yet ([`Leases::admit_chunk`]), one writer
//!   per chunk, and the finish is accepted only when the core's own map of
//!   verified chunks, read once no chunk can be written any more, is whole
//!   and gives the finish's BLAKE3 ([`Leases::accept_chunks`]). What is held
//!   is the caller's to keep: it outlives the lease.
//! - [`h2_server_builder`] and [`serve`]: h2 limits, handshakes in their own
//!   tasks under a semaphore, a cap on open connections, keep-alive pings
//!   and an idle timeout.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use bytes::Bytes;
use tokio::net::TcpListener;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

use crate::api::{MAX_OUTPUT_BYTES, MAX_UPLOAD_BLOCK, Route, Target};
use crate::checkin::Ffmpeg;
use crate::chunks::{ChunkMap, FileSize};
use crate::crypto::Identity;
use crate::error::{ErrorKind, LinkError};
use crate::handshake::{Accepted, HandshakeDeadlines, ServerPolicy, refuse_busy, server_handshake};
use crate::messages::{PassSpec, UploadFinish};
use crate::metrics::{MAX_METRICS_BODY, MetricsSnapshot};
use crate::park::{MAX_PARK_REPORT, ParkReport};
use crate::record::SecureStream;
use scryer_transcode_command::PassKind;

/// Most concurrent h2 streams one worker may open. The worker uses one
/// control stream, a heartbeat, a log post, a few reads and four upload
/// blocks per file.
pub const MAX_STREAMS: u32 = 64;
/// Largest header block either side accepts.
pub const MAX_HEADER_LIST: u32 = 16 * 1024;
/// h2 frame size both sides use.
pub const MAX_FRAME: u32 = 1 << 20;

/// The core's h2 settings for a worker connection.
pub fn h2_server_builder() -> h2::server::Builder {
    let mut b = h2::server::Builder::new();
    b.initial_window_size(crate::api::H2_WINDOW)
        .initial_connection_window_size(crate::api::H2_WINDOW)
        .max_frame_size(MAX_FRAME)
        .max_concurrent_streams(MAX_STREAMS)
        .max_header_list_size(MAX_HEADER_LIST)
        .max_send_buffer_size(1 << 20)
        .max_concurrent_reset_streams(MAX_STREAMS as usize)
        .max_pending_accept_reset_streams(MAX_STREAMS as usize);
    b
}

/// The worker's h2 settings: no server push, small headers.
pub fn h2_client_builder() -> h2::client::Builder {
    let mut b = h2::client::Builder::new();
    b.initial_window_size(crate::api::H2_WINDOW)
        .initial_connection_window_size(crate::api::H2_WINDOW)
        .max_frame_size(MAX_FRAME)
        .max_header_list_size(MAX_HEADER_LIST)
        .enable_push(false)
        .max_send_buffer_size(1 << 20);
    b
}

// ---------------------------------------------------------------- leases

/// Most admitted blocks one target holds past the bytes it received in
/// order (written out of order, or still being written). The worker keeps
/// four blocks in flight per target.
pub const MAX_PENDING_BLOCKS: usize = 256;
/// Most such blocks one job holds across all its targets. The worker
/// uploads one segment and the side stream at a time.
pub const MAX_JOB_PENDING_BLOCKS: usize = 4096;
/// Most upload targets one job lease keeps state for: every segment of
/// every run of the job, and its side streams.
pub const MAX_JOB_TARGETS: usize = 1 << 18;

/// Most chunks of one file being written at once. The worker sends four at
/// a time.
pub const MAX_CHUNKS_IN_FLIGHT: usize = 16;

/// The room a pass that may send a disc's finished menu needs for it, given
/// what the worker announced: that of one frame ([`crate::menu_pages`]) from a
/// worker that draws menus, none from another. A disc read or title read is
/// granted exactly its files' or titles' bytes and this.
pub fn menu_pages_room(optical: &crate::checkin::Optical) -> u64 {
    pages_room(optical.menu_pages)
}

const fn pages_room(pages: bool) -> u64 {
    if pages { crate::menu_pages::MAX_MENU_PAGES_BYTES } else { 0 }
}

/// The most a `disc_menu_clips` pass may upload, given what the worker
/// announced: the menu's finished pages ([`menu_pages_room`]) and, from a
/// worker that makes them, the disc's early previews, and nothing else. The
/// core grants the pass's job this.
pub fn output_budget(optical: &crate::checkin::Optical) -> u64 {
    menu_pages_room(optical) + previews_room(optical.early_previews)
}

const fn previews_room(previews: bool) -> u64 {
    if previews { crate::early_previews::MAX_PREVIEWS_BYTES } else { 0 }
}

const _: () = assert!(pages_room(true) + previews_room(true) <= MAX_OUTPUT_BYTES);

/// Byte bounds on what a worker uploads.
#[derive(Debug, Clone, Copy)]
pub struct UploadLimits {
    /// How far past the bytes received so far a block may end. The worker
    /// sends `UPLOADS_IN_FLIGHT` blocks of `UPLOAD_BLOCK` at once, so four
    /// of the largest blocks.
    pub window: u64,
    /// Most bytes one worker may have uploaded across its open jobs.
    pub per_worker: u64,
}

impl Default for UploadLimits {
    fn default() -> Self {
        Self { window: 4 * MAX_UPLOAD_BLOCK as u64, per_worker: 1 << 40 }
    }
}

/// What one job lease holds for its uploads ([`Leases::upload_counts`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadCounts {
    /// Targets the lease keeps state for.
    pub targets: usize,
    /// Admitted blocks past the bytes received in order, all targets
    /// together.
    pub pending_blocks: usize,
    /// The most such blocks any one target holds.
    pub most_on_one_target: usize,
    /// Bytes the job's uploads count against its budget.
    pub bytes: u64,
}

/// A job the core gives a worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobGrant {
    pub job: String,
    pub handle: String,
    /// The source's size: reads past it are refused.
    pub size: u64,
    /// Most bytes the job's uploads may hold, all targets together (and so
    /// also the cap on one target).
    pub output_budget: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Open,
    /// A finish matched; the caller checks the bytes.
    Sealed,
    /// The closure of a [`Leases::commit`] runs, off the lease lock.
    Committing,
    Committed,
    Failed,
}

#[derive(Debug)]
struct TargetState {
    /// Every byte below this was written.
    received: u64,
    /// Admitted blocks past `received`: start -> (end, written).
    ranges: BTreeMap<u64, (u64, bool)>,
    /// The furthest end of any block ever admitted, written or not. A
    /// finish must not be shorter, so no byte of a block given back can
    /// lie past the finished size.
    reached: u64,
    bytes: u64,
    /// With a file sent in chunks: the size its last admitted chunk stated.
    stated: Option<FileSize>,
    phase: Phase,
    /// With a file sent in chunks: the chunks being written.
    writing: BTreeSet<u32>,
}

impl TargetState {
    fn new() -> Self {
        Self { received: 0, ranges: BTreeMap::new(), reached: 0, bytes: 0, stated: None, phase: Phase::Open, writing: BTreeSet::new() }
    }

    /// Move `received` over the written blocks that now follow it in
    /// order. Returns how many blocks it took off `ranges`.
    fn advance(&mut self) -> usize {
        let mut taken = 0;
        while let Some((&start, &(end, true))) = self.ranges.first_key_value() {
            if start != self.received {
                break;
            }
            self.ranges.remove(&start);
            self.received = end;
            taken += 1;
        }
        taken
    }

    /// The target takes no more blocks; what it held past `received` is
    /// dropped. Returns how many blocks that was.
    fn fail(&mut self) -> usize {
        self.phase = Phase::Failed;
        let taken = self.ranges.len();
        self.ranges.clear();
        taken
    }

    fn overlaps(&self, start: u64, end: u64) -> bool {
        // The last range starting before `end` is the only one that can reach in.
        self.ranges.range(..end).next_back().is_some_and(|(_, &(e, _))| e > start)
    }
}

/// A legacy run never acquires optical targets just because the worker
/// learned to name them. Only the pass the core issued opens those routes.
#[derive(Debug, PartialEq, Eq)]
enum RunTargets {
    Encoder,
    Navigation,
    /// A fetch of the files a disc's menu is drawn from: the finished pages.
    /// `previews`: the worker makes early previews, and the pass takes them.
    MenuPages {
        previews: bool,
    },
    /// A disc read: each file's bytes, by index. `pages`, here and below: the
    /// worker draws menus, and the pass takes the finished pages of one too.
    Disc {
        sizes: Vec<u64>,
        pages: bool,
    },
    /// A stills pass of this many sheets (or, untiled, one frame).
    Stills(u32),
    Clip,
    /// A disc title read: each title's most bytes, by request index.
    Titles {
        caps: Vec<u64>,
        pages: bool,
    },
    /// A disc title scan: no upload.
    TitleScan,
    /// A menu text pass: no upload.
    MenuText,
    /// A pass that makes a kept title: no upload.
    TitleBuild,
}

impl RunTargets {
    fn allows(&self, target: Target) -> bool {
        match target {
            Target::Video { .. } | Target::Side { .. } | Target::CompareSource { .. } | Target::CompareEncode { .. } => matches!(self, Self::Encoder),
            Target::Navigation { .. } => matches!(self, Self::Navigation),
            Target::MenuPages { .. } => {
                matches!(self, Self::MenuPages { .. } | Self::Disc { pages: true, .. } | Self::Titles { pages: true, .. })
            }
            // `Target::parse` bounds the index.
            Target::EarlyPreview { .. } => matches!(self, Self::MenuPages { previews: true }),
            Target::Disc { index, .. } => matches!(self, Self::Disc { sizes, .. } if (index as usize) < sizes.len()),
            Target::Still { index, .. } => matches!(self, Self::Stills(sheets) if index < *sheets),
            Target::Clip { .. } => matches!(self, Self::Clip),
            Target::Title { index, .. } => matches!(self, Self::Titles { caps, .. } if (index as usize) < caps.len()),
        }
    }
}

/// Whether a chunk opens a file its own lease already accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reopen {
    No,
    Yes,
}

/// What a disc upload's finish must say about its size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileLength {
    /// A listed disc file: exactly this.
    Exact(u64),
    /// A title's MKV: at most this, its size unknown in advance.
    AtMost(u64),
}

impl FileLength {
    fn most(self) -> u64 {
        match self {
            Self::Exact(n) | Self::AtMost(n) => n,
        }
    }

    fn fits(self, size: u64) -> bool {
        match self {
            Self::Exact(n) => size == n,
            Self::AtMost(n) => size <= n,
        }
    }

    /// Whether the chunks up to `last` of a file stated as `size` are of a file
    /// the pass allows. Only a title's size may come later.
    fn takes(self, size: FileSize, last: u32) -> bool {
        match (size, self) {
            (FileSize::Known(size), length) => length.fits(size),
            (FileSize::Open, Self::Exact(_)) => false,
            (FileSize::Open, Self::AtMost(cap)) => size.span(last).is_some_and(|(at, len)| at + len <= cap),
        }
    }
}

#[derive(Debug)]
struct JobLease {
    generation: u64,
    handle: String,
    size: u64,
    budget: u64,
    runs: HashMap<u32, RunTargets>,
    /// Runs whose files go up in chunks, and whether a chunk opens a file
    /// the same lease already accepted.
    chunked: HashMap<u32, Reopen>,
    bytes: u64,
    targets: HashMap<Target, TargetState>,
    /// Blocks held in `ranges` across all targets.
    pending: usize,
}

impl JobLease {
    fn allows(&self, target: Target) -> bool {
        self.runs.get(&target.run()).is_some_and(|targets| targets.allows(target))
    }

    /// Whether `target` goes up in chunks. The menu pages of a read whose
    /// files do still go up in blocks.
    fn chunked(&self, target: Target) -> bool {
        !matches!(target, Target::MenuPages { .. }) && self.chunked.contains_key(&target.run())
    }

    /// What a disc target's finish must say: a listed file's exact
    /// length, or at most a title's cap. Both need a BLAKE3 digest.
    fn file_length(&self, target: Target) -> Option<FileLength> {
        match (target, self.runs.get(&target.run())?) {
            (Target::Disc { index, .. }, RunTargets::Disc { sizes, .. }) => sizes.get(index as usize).copied().map(FileLength::Exact),
            (Target::Title { index, .. }, RunTargets::Titles { caps, .. }) => caps.get(index as usize).copied().map(FileLength::AtMost),
            _ => None,
        }
    }

    /// Fail target `t` of this job and stop counting its pending blocks.
    fn fail_target(&mut self, t: &Target) {
        if let Some(t) = self.targets.get_mut(t) {
            self.pending -= t.fail();
        }
    }
}

#[derive(Debug, Default)]
struct WorkerLeases {
    jobs: HashMap<String, JobLease>,
    bytes: u64,
}

#[derive(Debug, Default)]
struct State {
    workers: HashMap<String, WorkerLeases>,
    next_generation: u64,
    /// The key files last announced to each worker.
    key_files: HashMap<String, Vec<crate::keys::KeyFile>>,
}

fn unknown() -> LinkError {
    LinkError::new(ErrorKind::LeaseUnknown, "no lease for this request")
}

fn mismatch(what: &str) -> LinkError {
    LinkError::new(ErrorKind::UploadMismatch, what.to_string())
}

/// Which worker and which grant of a job a value was made for.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Key {
    worker: String,
    job: String,
    generation: u64,
}

/// A read or CRC exchange on a source this worker holds a lease for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceLease {
    key: Key,
    handle: String,
    size: u64,
}

impl SourceLease {
    pub fn handle(&self) -> &str {
        &self.handle
    }
    pub fn job(&self) -> &str {
        &self.key.job
    }
    pub fn size(&self) -> u64 {
        self.size
    }
}

/// An upload target of a run this worker was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadLease {
    key: Key,
    target: Target,
}

impl UploadLease {
    pub fn job(&self) -> &str {
        &self.key.job
    }
    pub fn target(&self) -> Target {
        self.target
    }
}

/// A chunk of a disc file of a run whose files go up in chunks, or the
/// question which of them are held. The size is one the pass allows, or open
/// for a title, and the chunks are the file's and end within what the pass
/// allows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkLease {
    upload: UploadLease,
    size: FileSize,
}

impl ChunkLease {
    pub fn upload(&self) -> &UploadLease {
        &self.upload
    }
    /// The size of the whole file, as the request states it.
    pub fn size(&self) -> FileSize {
        self.size
    }
}

/// A run this worker was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassLease {
    key: Key,
    run: u32,
}

impl PassLease {
    pub fn job(&self) -> &str {
        &self.key.job
    }
    pub fn run(&self) -> u32 {
        self.run
    }
}

/// A request a handler may act on. Values that name a job come only from
/// [`Leases::authorize`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Authorized {
    CheckIn,
    Heartbeat,
    Log,
    Control,
    Read {
        source: SourceLease,
        offset: u64,
        length: u64,
    },
    Crcs {
        source: SourceLease,
    },
    UploadBlock {
        upload: UploadLease,
        offset: u64,
    },
    UploadFinish {
        upload: UploadLease,
    },
    /// Which of `count` chunks from `from` the core holds; it answers with
    /// [`ChunkMap::window`].
    HeldChunks {
        file: ChunkLease,
        from: u32,
        count: u32,
    },
    /// A chunk; see [`Leases::admit_chunk`].
    UploadChunk {
        file: ChunkLease,
        index: u32,
    },
    /// The finish of a file sent in chunks; see [`Leases::accept_chunks`].
    FinishChunks {
        upload: UploadLease,
    },
    Report {
        pass: PassLease,
    },
    /// A parked job; it needs no lease (see [`take_worker_report`]).
    Park {
        job: String,
    },
    /// A metrics snapshot (see [`take_worker_report`]).
    Metrics,
    /// Part of a key file announced to this worker, within its length. The
    /// core answers with those bytes of the file it announced as `id`.
    KeyFile {
        id: String,
        offset: u64,
        length: u64,
    },
}

/// The core's record of which jobs and runs each worker holds, and of what
/// each upload target has received. Keyed by the worker id the handshake
/// proved, so it outlives a connection.
#[derive(Clone, Default)]
pub struct Leases {
    state: Arc<Mutex<State>>,
    limits: UploadLimits,
}

impl Leases {
    pub fn new(limits: UploadLimits) -> Self {
        Self { state: Default::default(), limits }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Give `worker` the job. Granting the same job, handle and size again
    /// (after a reconnect or a worker restart) keeps what its uploads have
    /// received; anything else replaces the lease, and values made for the
    /// old one are refused from then on.
    pub fn grant(&self, worker: &str, g: JobGrant) {
        let mut st = self.lock();
        st.next_generation += 1;
        let generation = st.next_generation;
        let w = st.workers.entry(worker.to_string()).or_default();
        if let Some(j) = w.jobs.get(&g.job)
            && j.handle == g.handle
            && j.size == g.size
            && j.budget == g.output_budget
        {
            return;
        }
        if let Some(old) = w.jobs.remove(&g.job) {
            w.bytes -= old.bytes;
        }
        w.jobs.insert(
            g.job,
            JobLease {
                generation,
                handle: g.handle,
                size: g.size,
                budget: g.output_budget,
                runs: HashMap::new(),
                chunked: HashMap::new(),
                bytes: 0,
                targets: HashMap::new(),
                pending: 0,
            },
        );
    }

    /// Give the worker a legacy encoder or comparison run.
    pub fn allow_run(&self, worker: &str, job: &str, run: u32) -> bool {
        self.allow_targets(worker, job, run, RunTargets::Encoder)
    }

    /// Give the worker a run that makes a title from what it kept: it sends
    /// nothing. As every pass of disc and menu work, only with an ffmpeg that
    /// does it ([`Ffmpeg::takes`]).
    pub fn allow_title_build(&self, worker: &str, job: &str, run: u32, ffmpeg: &Ffmpeg) -> bool {
        ffmpeg.takes(PassKind::TitleBuild) && self.allow_targets(worker, job, run, RunTargets::TitleBuild)
    }

    /// Grant a direct navigation run from the enabled optical inventory
    /// when the caller retains only this section of the check-in and its
    /// ffmpeg facts.
    pub fn allow_navigation(&self, worker: &str, job: &str, run: u32, optical: &crate::checkin::Optical, ffmpeg: &Ffmpeg) -> bool {
        ffmpeg.takes(PassKind::DiscNavigation)
            && optical.contract == crate::checkin::OPTICAL_CONTRACT
            && self.allow_targets(worker, job, run, RunTargets::Navigation)
    }

    /// Authorize the targets of a validated pass using this worker's
    /// check-in. Drive jobs have an empty handle, zero source bytes and a
    /// fresh lease per run. Repeating the same grant resumes its uploads.
    pub fn allow_pass(&self, worker: &str, job: &str, run: u32, spec: &PassSpec, checkin: &crate::checkin::CheckIn) -> bool {
        let optical = checkin.optical.as_ref().filter(|o| !checkin.optical_off && o.contract == crate::checkin::OPTICAL_CONTRACT);
        Self::pass_targets(spec, optical, &checkin.ffmpeg).is_some_and(|t| self.allow_targets(worker, job, run, t))
    }

    /// Authorize a validated disc read pass, of the whole disc or of parts of
    /// its clips ([`crate::clip_ranges`]), from the enabled optical
    /// inventory when the caller retains only this section of the check-in
    /// and its ffmpeg facts, as [`allow_pass`](Self::allow_pass) would grant
    /// it.
    pub fn allow_disc_read(&self, worker: &str, job: &str, run: u32, spec: &PassSpec, optical: &crate::checkin::Optical, ffmpeg: &Ffmpeg) -> bool {
        matches!(spec.kind, PassKind::DiscRead | PassKind::DiscRangeRead)
            && Self::pass_targets(spec, Some(optical).filter(|o| o.contract == crate::checkin::OPTICAL_CONTRACT), ffmpeg)
                .is_some_and(|t| self.allow_targets(worker, job, run, t))
    }

    /// Authorize a validated disc title scan or title read from the
    /// enabled optical inventory when the caller retains only this section
    /// of the check-in and its ffmpeg facts, as
    /// [`allow_pass`](Self::allow_pass) would grant it: only a worker whose
    /// reader says it can read titles.
    pub fn allow_title_pass(&self, worker: &str, job: &str, run: u32, spec: &PassSpec, optical: &crate::checkin::Optical, ffmpeg: &Ffmpeg) -> bool {
        matches!(spec.kind, PassKind::DiscTitleScan | PassKind::DiscTitleRead)
            && Self::pass_targets(spec, Some(optical).filter(|o| o.contract == crate::checkin::OPTICAL_CONTRACT), ffmpeg)
                .is_some_and(|t| self.allow_targets(worker, job, run, t))
    }

    /// Authorize a validated disc read or title read whose files go up in
    /// chunks ([`crate::chunks`]), for a pass pushed with `resume`. As
    /// [`allow_disc_read`](Self::allow_disc_read) and
    /// [`allow_title_pass`](Self::allow_title_pass) would grant it, and only
    /// for a worker that announced it.
    pub fn allow_resumed_read(&self, worker: &str, job: &str, run: u32, spec: &PassSpec, optical: &crate::checkin::Optical, ffmpeg: &Ffmpeg) -> bool {
        let Some(targets) = Self::chunked_targets(spec, optical, ffmpeg) else { return false };
        self.allow(worker, job, run, targets, Some(Reopen::No))
    }

    /// [`allow_resumed_read`](Self::allow_resumed_read) for a pass pushed
    /// with [`Resume::menu_first`](crate::chunks::Resume::menu_first): a chunk
    /// of a file this lease accepted opens the file again, and it takes
    /// another finish.
    pub fn allow_menu_first_read(&self, worker: &str, job: &str, run: u32, spec: &PassSpec, optical: &crate::checkin::Optical, ffmpeg: &Ffmpeg) -> bool {
        Self::chunked_targets(spec, optical, ffmpeg).is_some_and(|targets| self.allow(worker, job, run, targets, Some(Reopen::Yes)))
    }

    /// The targets of a read whose files go up in chunks, for a worker that
    /// announced it.
    fn chunked_targets(spec: &PassSpec, optical: &crate::checkin::Optical, ffmpeg: &Ffmpeg) -> Option<RunTargets> {
        (optical.resume_reads && optical.contract == crate::checkin::OPTICAL_CONTRACT && crate::chunks::resumable(spec))
            .then(|| Self::pass_targets(spec, Some(optical), ffmpeg))
            .flatten()
    }

    /// Authorize a `disc_menu_clips` pass from the enabled optical inventory
    /// when the caller retains only this section of the check-in and its
    /// ffmpeg facts: only for a worker that announced both the fetch and
    /// drawing menus. It sends the menu's finished pages
    /// ([`crate::menu_pages`]), and the disc's early previews
    /// ([`crate::early_previews`]) if it announced them, and nothing else.
    /// The job's budget is at most [`output_budget`].
    pub fn allow_menu_clips(&self, worker: &str, job: &str, run: u32, spec: &PassSpec, optical: &crate::checkin::Optical, ffmpeg: &Ffmpeg) -> bool {
        spec.kind == PassKind::DiscMenuClips
            && Self::pass_targets(spec, Some(optical).filter(|o| o.contract == crate::checkin::OPTICAL_CONTRACT), ffmpeg)
                .is_some_and(|t| self.allow_targets(worker, job, run, t))
    }

    /// The targets a validated pass opens, given what the worker reads discs
    /// with and its ffmpeg; `None` when it opens none.
    fn pass_targets(spec: &PassSpec, optical: Option<&crate::checkin::Optical>, ffmpeg: &Ffmpeg) -> Option<RunTargets> {
        if !ffmpeg.takes(spec.kind) {
            return None;
        }
        let titles = optical.is_some_and(|o| o.title_read());
        let menu_clips = optical.is_some_and(|o| o.menu_clips && o.menu_pages);
        let pages = optical.is_some_and(|o| o.menu_pages);
        let previews = optical.is_some_and(|o| o.early_previews);
        let title_builds = optical.is_some_and(|o| o.title_builds.is_some());
        let ranges = optical.is_some_and(|o| o.clip_ranges);
        let optical = optical.is_some();
        spec.validate().ok()?;
        Some(match spec.kind {
            PassKind::DiscNavigation if optical => RunTargets::Navigation,
            PassKind::DiscMenuClips if menu_clips => RunTargets::MenuPages { previews },
            PassKind::DiscRead if optical => RunTargets::Disc { sizes: spec.disc_read.as_ref()?.files.iter().map(|f| f.length).collect(), pages },
            // It draws no menu, so it sends no pages.
            PassKind::DiscRangeRead if ranges => {
                RunTargets::Disc { sizes: spec.range_read.as_ref()?.merged()?.iter().map(|f| f.length).collect(), pages: false }
            }
            PassKind::Stills => RunTargets::Stills(spec.stills.as_ref()?.sheets()),
            PassKind::PreviewClip => RunTargets::Clip,
            PassKind::MenuText => RunTargets::MenuText,
            PassKind::TitleBuild if title_builds => RunTargets::TitleBuild,
            PassKind::DiscTitleScan if titles => RunTargets::TitleScan,
            PassKind::DiscTitleRead if titles => RunTargets::Titles { caps: spec.title_read.as_ref()?.titles.iter().map(|t| t.max_bytes).collect(), pages },
            PassKind::Transcode | PassKind::Remux | PassKind::Compare => RunTargets::Encoder,
            PassKind::DiscNavigation
            | PassKind::DiscMenuClips
            | PassKind::DiscRead
            | PassKind::DiscTitleScan
            | PassKind::DiscTitleRead
            | PassKind::DiscRangeRead
            | PassKind::TitleBuild
            | PassKind::Unknown => return None,
        })
    }

    fn allow_targets(&self, worker: &str, job: &str, run: u32, targets: RunTargets) -> bool {
        self.allow(worker, job, run, targets, None)
    }

    fn allow(&self, worker: &str, job: &str, run: u32, targets: RunTargets, chunked: Option<Reopen>) -> bool {
        if run >= crate::api::MAX_RUNS {
            return false;
        }
        let mut st = self.lock();
        let Some(j) = st.workers.get_mut(worker).and_then(|w| w.jobs.get_mut(job)) else { return false };
        if let Some(existing) = j.runs.get(&run) {
            return existing == &targets && j.chunked.get(&run).copied() == chunked;
        }
        let drive = j.handle.is_empty() && j.size == 0 && j.runs.is_empty();
        let valid = match &targets {
            RunTargets::Encoder | RunTargets::TitleBuild => !j.handle.is_empty(),
            RunTargets::Navigation => drive && j.budget <= crate::api::MAX_NAVIGATION_BYTES,
            RunTargets::MenuPages { previews } => drive && j.budget <= pages_room(true) + previews_room(*previews),
            RunTargets::Disc { sizes: files, pages } | RunTargets::Titles { caps: files, pages } => {
                drive && j.budget <= MAX_OUTPUT_BYTES && files.iter().try_fold(pages_room(*pages), |a, &n| a.checked_add(n)) == Some(j.budget)
            }
            RunTargets::Stills(_) | RunTargets::Clip => !j.handle.is_empty() && j.budget <= crate::api::MAX_PREVIEW_BYTES,
            RunTargets::TitleScan => drive && j.budget == 0,
            RunTargets::MenuText => !j.handle.is_empty() && j.budget <= crate::api::MAX_PREVIEW_BYTES,
        };
        if valid {
            j.runs.insert(run, targets);
            if let Some(reopen) = chunked {
                j.chunked.insert(run, reopen);
            }
        }
        valid
    }

    /// The job ended or was cancelled: its lease and its upload state go.
    pub fn end(&self, worker: &str, job: &str) {
        let mut st = self.lock();
        if let Some(w) = st.workers.get_mut(worker) {
            if let Some(j) = w.jobs.remove(job) {
                w.bytes -= j.bytes;
            }
            if w.jobs.is_empty() {
                st.workers.remove(worker);
            }
        }
    }

    /// The worker was revoked: every lease it held goes.
    pub fn end_worker(&self, worker: &str) {
        let mut st = self.lock();
        st.workers.remove(worker);
        st.key_files.remove(worker);
    }

    /// Record the key files announced to `worker` and give the push that
    /// announces them; `None` for a set outside its bounds. Only these can
    /// be fetched from then on; an empty set ends every fetch.
    pub fn announce_key_files(&self, worker: &str, files: Vec<crate::keys::KeyFile>) -> Option<crate::messages::Push> {
        if !crate::keys::valid_key_files(&files) {
            return None;
        }
        let mut st = self.lock();
        if files.is_empty() {
            st.key_files.remove(worker);
        } else {
            st.key_files.insert(worker.to_string(), files.clone());
        }
        Some(crate::messages::Push::KeyFiles { files })
    }

    /// Jobs the worker holds.
    pub fn jobs(&self, worker: &str) -> Vec<String> {
        self.lock().workers.get(worker).map(|w| w.jobs.keys().cloned().collect()).unwrap_or_default()
    }

    /// Whether any lease still names the source `handle`, so state kept per
    /// handle (the CRCs of units served) can go once none does.
    pub fn handle_in_use(&self, handle: &str) -> bool {
        !handle.is_empty() && self.lock().workers.values().any(|w| w.jobs.values().any(|j| j.handle == handle))
    }

    /// Resolve a parsed route for the authenticated `worker`. Anything that
    /// names a handle, job, target or run the worker does not hold now is
    /// refused with `LINK_LEASE_UNKNOWN`.
    pub fn authorize(&self, worker: &str, route: Route) -> Result<Authorized, LinkError> {
        let st = self.lock();
        let w = st.workers.get(worker);
        let job = |job: &str| w.and_then(|w| w.jobs.get_key_value(job)).ok_or_else(unknown);
        let key = |job: &str, l: &JobLease| Key { worker: worker.to_string(), job: job.to_string(), generation: l.generation };
        let source = |handle: &str| {
            w.and_then(|w| w.jobs.iter().find(|(_, l)| !handle.is_empty() && l.handle == handle))
                .map(|(j, l)| SourceLease { key: key(j, l), handle: l.handle.clone(), size: l.size })
                .ok_or_else(unknown)
        };
        // `last`: the last chunk the request is about.
        let file = |j: &str, target: Target, size: FileSize, last: u32| {
            let (j, l) = job(j)?;
            if !l.allows(target) || !l.chunked(target) {
                return Err(unknown());
            }
            if !l.file_length(target).is_some_and(|length| length.takes(size, last)) {
                return Err(LinkError::new(ErrorKind::UploadQuota, "not the listed disc file length, or past the title cap"));
            }
            Ok(ChunkLease { upload: UploadLease { key: key(j, l), target }, size })
        };
        Ok(match route {
            Route::CheckIn => Authorized::CheckIn,
            Route::Heartbeat => Authorized::Heartbeat,
            Route::Log => Authorized::Log,
            Route::Control => Authorized::Control,
            Route::Read { handle, offset, length } => {
                let source = source(&handle)?;
                if offset.checked_add(length).is_none_or(|e| e > source.size) {
                    return Err(LinkError::new(ErrorKind::Protocol, "read past the end of the source"));
                }
                Authorized::Read { source, offset, length }
            }
            Route::Crcs { handle } => Authorized::Crcs { source: source(&handle)? },
            Route::UploadBlock { job: j, target, offset } => {
                let (j, l) = job(&j)?;
                if !l.allows(target) || l.chunked(target) {
                    return Err(unknown());
                }
                Authorized::UploadBlock { upload: UploadLease { key: key(j, l), target }, offset }
            }
            Route::UploadFinish { job: j, target } => {
                let (j, l) = job(&j)?;
                if !l.allows(target) {
                    return Err(unknown());
                }
                let upload = UploadLease { key: key(j, l), target };
                if l.chunked(target) { Authorized::FinishChunks { upload } } else { Authorized::UploadFinish { upload } }
            }
            Route::HeldChunks { job, target, size, from, count } => {
                Authorized::HeldChunks { file: file(&job, target, size, from.saturating_add(count).saturating_sub(1))?, from, count }
            }
            Route::UploadChunk { job, target, size, index } => Authorized::UploadChunk { file: file(&job, target, size, index)?, index },
            Route::Report { job: j, run } => {
                let (j, l) = job(&j)?;
                if !l.runs.contains_key(&run) {
                    return Err(unknown());
                }
                Authorized::Report { pass: PassLease { key: key(j, l), run } }
            }
            Route::Park { job } => Authorized::Park { job },
            Route::Metrics => Authorized::Metrics,
            Route::KeyFile { id, offset, length } => {
                let file = st.key_files.get(worker).and_then(|files| files.iter().find(|f| f.id == id)).ok_or_else(unknown)?;
                if offset.checked_add(length).is_none_or(|e| e > file.length) {
                    return Err(LinkError::new(ErrorKind::Protocol, "read past the end of the key file"));
                }
                Authorized::KeyFile { id, offset, length }
            }
        })
    }

    /// What `worker`'s lease on `job` holds for its uploads, or `None`
    /// without one. Exposed for diagnostics and the fuzz targets.
    pub fn upload_counts(&self, worker: &str, job: &str) -> Option<UploadCounts> {
        let st = self.lock();
        let j = st.workers.get(worker)?.jobs.get(job)?;
        let pending_blocks = j.targets.values().map(|t| t.ranges.len()).sum();
        debug_assert_eq!(j.pending, pending_blocks, "the job's pending-block count drifted");
        Some(UploadCounts {
            targets: j.targets.len(),
            pending_blocks,
            most_on_one_target: j.targets.values().map(|t| t.ranges.len()).max().unwrap_or(0),
            bytes: j.bytes,
        })
    }

    /// The bytes `up`'s target holds in order, or `None` when the lease is
    /// gone. A core answers it in `x-received` beside a `LINK_UPLOAD_OFFSET`
    /// refusal, so a worker resending blocks goes on from there.
    pub fn received(&self, up: &UploadLease) -> Option<u64> {
        let st = self.lock();
        let j = st.workers.get(&up.key.worker)?.jobs.get(&up.key.job).filter(|j| j.generation == up.key.generation)?;
        Some(j.targets.get(&up.target).map_or(0, |t| t.received))
    }

    /// Whether the lease a value was made for still stands.
    pub fn current(&self, pass: &PassLease) -> bool {
        let st = self.lock();
        st.workers.get(&pass.key.worker).and_then(|w| w.jobs.get(&pass.key.job)).is_some_and(|j| j.generation == pass.key.generation)
    }

    /// Admit a block of `len` bytes at `offset`. It must start at or after
    /// the bytes the target has received, end within the window past them,
    /// overlap no other admitted block, and fit the target's, job's and
    /// worker's caps, and the target, its job and the job's other targets
    /// hold no more than [`MAX_PENDING_BLOCKS`], [`MAX_JOB_PENDING_BLOCKS`]
    /// (a block at the bytes received in order is exempt) and
    /// [`MAX_JOB_TARGETS`]; otherwise `LINK_UPLOAD_OFFSET`,
    /// `LINK_UPLOAD_QUOTA` or `LINK_UPLOAD_MISMATCH` (the target was sealed
    /// or failed). A refused block leaves no state behind. The caller
    /// writes the bytes at `offset` and then calls [`Block::written`]; a
    /// block dropped unwritten gives its range and its bytes back, so the
    /// worker can send it again.
    pub fn admit(&self, up: &UploadLease, offset: u64, len: u64) -> Result<Block, LinkError> {
        let limits = self.limits;
        let mut st = self.lock();
        let w = st.workers.get_mut(&up.key.worker).ok_or_else(unknown)?;
        let WorkerLeases { jobs, bytes: worker_bytes } = w;
        let j = jobs.get_mut(&up.key.job).filter(|j| j.generation == up.key.generation).ok_or_else(unknown)?;
        let offset_err = |what: String| Err(LinkError::new(ErrorKind::UploadOffset, what));
        if len == 0 || len > MAX_UPLOAD_BLOCK as u64 {
            return offset_err(format!("block of {len} bytes"));
        }
        let Some(end) = offset.checked_add(len).filter(|e| *e <= MAX_OUTPUT_BYTES) else {
            return Err(LinkError::new(ErrorKind::UploadQuota, "past the largest output"));
        };
        if j.file_length(up.target).is_some_and(|l| end > l.most()) {
            return Err(LinkError::new(ErrorKind::UploadQuota, "past the listed disc file length or title cap"));
        }
        // A read's budget is mostly its files': the menu gets no more of it
        // than its own room.
        if matches!(up.target, Target::MenuPages { .. }) && end > crate::menu_pages::MAX_MENU_PAGES_BYTES {
            return Err(LinkError::new(ErrorKind::UploadQuota, "past the largest menu pages frame"));
        }
        if matches!(up.target, Target::EarlyPreview { .. }) && end > crate::early_previews::MAX_FRAME_BYTES {
            return Err(LinkError::new(ErrorKind::UploadQuota, "past the largest early preview"));
        }
        let budget = j.budget;
        let fresh = TargetState::new();
        let t = match j.targets.get(&up.target) {
            Some(t) => t,
            None if j.targets.len() >= MAX_JOB_TARGETS => {
                return Err(LinkError::new(ErrorKind::UploadQuota, format!("the job's {MAX_JOB_TARGETS} upload targets")));
            }
            None => &fresh,
        };
        if t.phase != Phase::Open {
            return Err(mismatch("the target is no longer open"));
        }
        if offset < t.received {
            return offset_err(format!("block at {offset} below the {} bytes received", t.received));
        }
        if end > t.received.saturating_add(limits.window) {
            return offset_err(format!("block at {offset} past the window after {}", t.received));
        }
        if t.overlaps(offset, end) {
            return offset_err(format!("block at {offset} overlaps another"));
        }
        if j.bytes + len > budget || t.bytes + len > budget {
            return Err(LinkError::new(ErrorKind::UploadQuota, format!("the job's {budget}-byte budget")));
        }
        if *worker_bytes + len > limits.per_worker {
            return Err(LinkError::new(ErrorKind::UploadQuota, "the worker's upload budget"));
        }
        // A block at the bytes received in order always goes in: it is the
        // one that lets the target move on, and only one such block can be
        // admitted at a time.
        let in_order = offset == t.received;
        if !in_order && t.ranges.len() >= MAX_PENDING_BLOCKS {
            return Err(LinkError::new(ErrorKind::UploadQuota, format!("the target's {MAX_PENDING_BLOCKS} blocks past the bytes received in order")));
        }
        if !in_order && j.pending >= MAX_JOB_PENDING_BLOCKS {
            return Err(LinkError::new(ErrorKind::UploadQuota, format!("the job's {MAX_JOB_PENDING_BLOCKS} blocks past the bytes received in order")));
        }
        let t = j.targets.entry(up.target).or_insert(fresh);
        t.ranges.insert(offset, (end, false));
        t.reached = t.reached.max(end);
        t.bytes += len;
        j.bytes += len;
        j.pending += 1;
        *worker_bytes += len;
        Ok(Block { state: self.state.clone(), up: up.clone(), offset, done: false })
    }

    /// Admit chunk `index` of `file`, sent with a body of `len` bytes, for
    /// writing. Refused as `LINK_BUSY` while the same chunk, or
    /// [`MAX_CHUNKS_IN_FLIGHT`] of the file, are being written or its finish
    /// is being checked, as `LINK_UPLOAD_COMMITTED` once it was accepted
    /// (unless the lease opens it again,
    /// [`allow_menu_first_read`](Self::allow_menu_first_read)), and
    /// as `LINK_UPLOAD_OFFSET` when `len` is not the chunk's length. Chunks
    /// sent with different sizes for one file are not written side by side. The chunk
    /// is free again when the value is dropped, so drop it only once nothing
    /// more is written for it and the map says what became of it. Being
    /// admitted is no leave to write later: the caller takes the file's lock
    /// and asks [`ChunkWrite::stands`] before it touches the file.
    pub fn admit_chunk(&self, file: &ChunkLease, index: u32, len: u64) -> Result<ChunkWrite, LinkError> {
        let per_worker = self.limits.per_worker;
        let up = &file.upload;
        let Some((at, _)) = file.size.span(index).filter(|&(_, n)| n == len) else {
            return Err(LinkError::new(ErrorKind::UploadOffset, format!("chunk {index} of {len} bytes")));
        };
        let mut st = self.lock();
        let WorkerLeases { jobs, bytes: worker_bytes } = st.workers.get_mut(&up.key.worker).ok_or_else(unknown)?;
        let j = jobs.get_mut(&up.key.job).filter(|j| j.generation == up.key.generation).ok_or_else(unknown)?;
        let reopen = j.chunked.get(&up.target.run()).copied().unwrap_or(Reopen::No);
        // As many targets as the pass has files, so their count is bounded.
        let t = j.targets.entry(up.target).or_insert_with(TargetState::new);
        match t.phase {
            Phase::Open => {}
            Phase::Sealed | Phase::Committing => return Err(LinkError::new(ErrorKind::Busy, "the file's finish is being checked")),
            Phase::Committed => match reopen {
                Reopen::No => return Err(LinkError::new(ErrorKind::UploadCommitted, "the file was already accepted")),
                Reopen::Yes => {}
            },
            Phase::Failed => return Err(mismatch("the target is no longer open")),
        }
        if t.writing.contains(&index) || t.writing.len() >= MAX_CHUNKS_IN_FLIGHT || (t.stated != Some(file.size) && !t.writing.is_empty()) {
            return Err(LinkError::new(ErrorKind::Busy, "the chunk, or as many as are taken at once, are being written"));
        }
        // The file counts whole from its first chunk on, and one whose size
        // comes later as far as its chunks reach.
        let counts = match file.size {
            FileSize::Known(size) => size,
            FileSize::Open => t.bytes.max(at + len),
        };
        let others = *worker_bytes - t.bytes;
        if others.checked_add(counts).is_none_or(|n| n > per_worker) {
            return Err(LinkError::new(ErrorKind::UploadQuota, "the worker's upload budget"));
        }
        *worker_bytes = others + counts;
        j.bytes = j.bytes - t.bytes + counts;
        t.bytes = counts;
        t.stated = Some(file.size);
        // Once nothing refuses the chunk any more.
        t.phase = Phase::Open;
        t.writing.insert(index);
        Ok(ChunkWrite { state: self.state.clone(), up: up.clone(), index })
    }

    /// Accept the finish of a file sent in chunks, in the one order that
    /// cannot accept bytes nobody verified:
    ///
    /// 1. the target is sealed, so this lease admits no chunk of it any more
    ///    (`LINK_BUSY` while one is still being written);
    /// 2. `lock` takes the core's own lock on the file, the one its writers
    ///    hold, and keeps it until the end;
    /// 3. the map is read under it and checked: `LINK_UPLOAD_INCOMPLETE` while
    ///    a chunk is missing (no map, or one of another size, holds none; one
    ///    of a file whose size comes later is taken as
    ///    [`stated`](ChunkMap::stated) for the finish's size),
    ///    `LINK_UPLOAD_MISMATCH` when the chunks do not give the finish's
    ///    BLAKE3;
    /// 4. the lease is checked once more and [`HeldFile::accept`] runs, under
    ///    the file's lock and off the lease lock. The target stays closed
    ///    until it returns: chunks and finishes are `LINK_BUSY`.
    ///
    /// A lease that ended while the file was being accepted is
    /// `LINK_LEASE_UNKNOWN`. The file stays accepted: its chunks gave the
    /// finish's BLAKE3 and it is the read's, not the lease's. The finish the
    /// next lease is sent accepts it again.
    ///
    /// A writer that was admitted under a lease that ended waits at the file's
    /// lock, and [`ChunkWrite::stands`] then refuses it. The target is open
    /// again after a refusal: the chunks still stand. The finish's CRC64 is
    /// not checked: each chunk's hash was. Blocks on the file's lock, so call
    /// it off the async runtime, and never while holding that lock.
    pub fn accept_chunks<F: HeldFile>(&self, up: &UploadLease, fin: &UploadFinish, lock: impl FnOnce() -> Result<F, LinkError>) -> Result<(), LinkError> {
        let sealed = self.seal_chunks(up, fin)?;
        let file = lock()?;
        let size = FileSize::Known(fin.size);
        let held = match file.map()? {
            Some(map) => map.stated(size),
            None => ChunkMap::of(size),
        };
        let Some((map, root)) = held.and_then(|map| map.root().map(|root| (map, root))) else {
            return Err(LinkError::new(ErrorKind::UploadIncomplete, "chunks of the file are missing"));
        };
        if Some(root) != fin.blake3 {
            return Err(mismatch("the chunks do not give the finish's BLAKE3"));
        }
        self.commit(sealed, || file.accept(&map))?.standing()
    }

    /// Close a chunked target to chunks until the seal is committed or dropped.
    fn seal_chunks(&self, up: &UploadLease, fin: &UploadFinish) -> Result<Sealed, LinkError> {
        let mut st = self.lock();
        let j =
            st.workers.get_mut(&up.key.worker).and_then(|w| w.jobs.get_mut(&up.key.job)).filter(|j| j.generation == up.key.generation).ok_or_else(unknown)?;
        if !j.chunked(up.target) || !j.file_length(up.target).is_some_and(|l| l.fits(fin.size)) || fin.blake3.is_none() {
            return Err(mismatch("disc finish needs the listed length or a size within the title cap, and a digest"));
        }
        let t = j.targets.entry(up.target).or_insert_with(TargetState::new);
        match t.phase {
            Phase::Open => {}
            Phase::Sealed | Phase::Committing => return Err(LinkError::new(ErrorKind::Busy, "the target's finish is still being checked")),
            Phase::Committed => return Err(LinkError::new(ErrorKind::UploadCommitted, "the target was already committed")),
            Phase::Failed => return Err(mismatch("the target is no longer open")),
        }
        if !t.writing.is_empty() {
            return Err(LinkError::new(ErrorKind::Busy, "a chunk is still being written"));
        }
        t.received = fin.size;
        t.phase = Phase::Sealed;
        Ok(Sealed { state: self.state.clone(), up: up.clone(), size: fin.size, done: false })
    }

    /// Check a finish against what the target received: every byte below
    /// `size` written, no block ever admitted past it, no block in flight.
    /// The target
    /// then takes no more blocks. The caller checks the assembled bytes'
    /// CRC64-NVMe and then [`Leases::commit`]s; dropping the [`Sealed`]
    /// fails the target.
    ///
    /// A finish sent again (its connection was lost) while the first one is
    /// still being checked or committed is refused as [`ErrorKind::Busy`]:
    /// sent again later, it hears how the first one ended.
    ///
    /// A target that was sent no block is refused without keeping any
    /// state, except for an empty side stream or a listed zero-length
    /// disc file. An empty video segment is never sealed.
    pub fn seal(&self, up: &UploadLease, fin: &UploadFinish) -> Result<Sealed, LinkError> {
        let mut st = self.lock();
        let j =
            st.workers.get_mut(&up.key.worker).and_then(|w| w.jobs.get_mut(&up.key.job)).filter(|j| j.generation == up.key.generation).ok_or_else(unknown)?;
        let file_length = j.file_length(up.target);
        if file_length.is_some_and(|l| !l.fits(fin.size) || fin.blake3.is_none()) {
            return Err(mismatch("disc finish needs the listed length or a size within the title cap, and a digest"));
        }
        let may_be_empty = matches!(up.target, Target::Side { .. }) || file_length == Some(FileLength::Exact(0));
        let Some(t) = j.targets.get_mut(&up.target) else {
            if fin.size != 0 || !may_be_empty {
                return Err(mismatch(&format!("no block was received, the finish says {}", fin.size)));
            }
            if j.targets.len() >= MAX_JOB_TARGETS {
                return Err(LinkError::new(ErrorKind::UploadQuota, format!("the job's {MAX_JOB_TARGETS} upload targets")));
            }
            j.targets.insert(up.target, TargetState { phase: Phase::Sealed, ..TargetState::new() });
            return Ok(Sealed { state: self.state.clone(), up: up.clone(), size: 0, done: false });
        };
        if t.phase == Phase::Committed && t.received == fin.size {
            return Err(LinkError::new(ErrorKind::UploadCommitted, "the target was already committed at this size"));
        }
        if matches!(t.phase, Phase::Sealed | Phase::Committing) && t.received == fin.size {
            return Err(LinkError::new(ErrorKind::Busy, "the target's finish is still being checked"));
        }
        if t.phase != Phase::Open {
            return Err(mismatch("the target is no longer open"));
        }
        if !t.ranges.is_empty() || t.received != fin.size || t.reached != fin.size || (fin.size == 0 && !may_be_empty) {
            let received = t.received;
            j.fail_target(&up.target);
            return Err(mismatch(&format!("{received} bytes received in order, the finish says {}", fin.size)));
        }
        t.phase = Phase::Sealed;
        Ok(Sealed { state: self.state.clone(), up: up.clone(), size: fin.size, done: false })
    }

    /// Check the lease once more and run `rename`, which puts the upload in
    /// its place. `rename` runs off the lease lock, so a slow volume holds up
    /// this upload and no other request. It still blocks its thread: call
    /// this off the async runtime.
    ///
    /// The target is closed while `rename` runs: blocks are refused, and the
    /// finish sent again is `LINK_BUSY`. The same job granted again unchanged
    /// (its worker reconnected) keeps the commit.
    ///
    /// - The lease ended or was replaced before: `LINK_LEASE_UNKNOWN`, and
    ///   `rename` does not run.
    /// - `rename` failed: its error. The target is failed or, sent in chunks,
    ///   open again; so it is too when `rename` panics.
    /// - `rename` succeeded: [`Commit::Stands`], or [`Commit::LeaseEnded`]
    ///   when the lease ended or was replaced while it ran.
    pub fn commit<T>(&self, mut sealed: Sealed, rename: impl FnOnce() -> Result<T, LinkError>) -> Result<Commit<T>, LinkError> {
        if !self.step(&sealed.up, Phase::Sealed, Phase::Committing)? {
            return Err(mismatch("the target is not sealed"));
        }
        // After an error or a panic, dropping the seal gives the target up.
        let placed = rename()?;
        let stands = self.step(&sealed.up, Phase::Committing, Phase::Committed).unwrap_or(false);
        sealed.done = true;
        Ok(if stands { Commit::Stands(placed) } else { Commit::LeaseEnded(placed) })
    }

    /// Move `up`'s target from one phase to the next. False when it is not
    /// in `from`, `LINK_LEASE_UNKNOWN` when its lease is gone.
    fn step(&self, up: &UploadLease, from: Phase, to: Phase) -> Result<bool, LinkError> {
        let mut st = self.lock();
        let t = st
            .workers
            .get_mut(&up.key.worker)
            .and_then(|w| w.jobs.get_mut(&up.key.job))
            .filter(|j| j.generation == up.key.generation)
            .and_then(|j| j.targets.get_mut(&up.target))
            .ok_or_else(unknown)?;
        let moves = t.phase == from;
        if moves {
            t.phase = to;
        }
        Ok(moves)
    }
}

/// How a [`Leases::commit`] whose closure succeeded ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "what was placed for a lease that ended is to be taken back"]
pub enum Commit<T> {
    /// The upload is committed.
    Stands(T),
    /// The lease ended or was replaced while the closure ran, so nothing is
    /// committed. The caller takes back what the closure placed, and only
    /// that: a newer lease may use the same names by now. The worker is
    /// answered `LINK_LEASE_UNKNOWN`.
    LeaseEnded(T),
}

impl<T> Commit<T> {
    /// What the closure gave, or `LINK_LEASE_UNKNOWN` when the lease ended:
    /// for a closure that placed nothing to take back.
    pub fn standing(self) -> Result<T, LinkError> {
        match self {
            Self::Stands(placed) => Ok(placed),
            Self::LeaseEnded(_) => Err(unknown()),
        }
    }
}

fn fail_target(state: &Mutex<State>, up: &UploadLease, phase_from: &[Phase]) {
    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(j) = st.workers.get_mut(&up.key.worker).and_then(|w| w.jobs.get_mut(&up.key.job)).filter(|j| j.generation == up.key.generation)
        && let chunked = j.chunked(up.target)
        && let Some(t) = j.targets.get_mut(&up.target).filter(|t| phase_from.contains(&t.phase))
    {
        if chunked {
            t.phase = Phase::Open;
        } else {
            j.fail_target(&up.target);
        }
    }
}

/// An admitted chunk being written; see [`Leases::admit_chunk`].
#[must_use = "the chunk is free again once this is dropped"]
pub struct ChunkWrite {
    state: Arc<Mutex<State>>,
    up: UploadLease,
    index: u32,
}

impl ChunkWrite {
    /// Whether the chunk may still be written: its lease stands and its
    /// target is open, `LINK_LEASE_UNKNOWN` otherwise. Ask it while holding the
    /// file's lock, before anything of the file is changed, and keep the lock
    /// until the chunk is in the map: a lease that ends after that cannot have
    /// its successor accept the file in between.
    pub fn stands(&self) -> Result<(), LinkError> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.workers
            .get(&self.up.key.worker)
            .and_then(|w| w.jobs.get(&self.up.key.job))
            .filter(|j| j.generation == self.up.key.generation)
            .and_then(|j| j.targets.get(&self.up.target))
            .filter(|t| t.phase == Phase::Open && t.writing.contains(&self.index))
            .map(drop)
            .ok_or_else(unknown)
    }
}

/// A file sent in chunks as the core holds it, with the lock its writers take
/// held for as long as the value lives; see [`Leases::accept_chunks`].
pub trait HeldFile {
    /// Its map, `None` when nothing of it is held. A map that cannot be read
    /// is an error and not `None`.
    fn map(&self) -> Result<Option<ChunkMap>, LinkError>;
    /// Make it the accepted file: a rename, under the file's own lock and off
    /// the lease lock. A file accepted before is accepted again.
    ///
    /// `whole` is the map it is accepted by, of the finish's size. When the map
    /// kept is of a file whose size was still to come, `whole` is kept in its
    /// place first. Then the file is cut to that size when it is longer, as one
    /// may be of which chunks were sent before its size was known: whatever the
    /// map kept says, since a crash may have come between the two. Both are
    /// synced before the rename, and a crash anywhere leaves a file in progress
    /// whose next finish is accepted.
    fn accept(self, whole: &ChunkMap) -> Result<(), LinkError>;
}

impl Drop for ChunkWrite {
    fn drop(&mut self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = st
            .workers
            .get_mut(&self.up.key.worker)
            .and_then(|w| w.jobs.get_mut(&self.up.key.job))
            .filter(|j| j.generation == self.up.key.generation)
            .and_then(|j| j.targets.get_mut(&self.up.target))
        {
            t.writing.remove(&self.index);
        }
    }
}

/// An admitted block: write it, then [`Block::written`]. Dropping it
/// unwritten (the connection went away mid-block) gives its range back, so
/// the same bytes can be admitted again; drop it only once nothing more
/// will be written for it.
#[must_use = "a block dropped unwritten gives its range back"]
pub struct Block {
    state: Arc<Mutex<State>>,
    up: UploadLease,
    offset: u64,
    done: bool,
}

impl Block {
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// The bytes are in place.
    pub fn written(mut self) {
        self.done = true;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(j) =
            st.workers.get_mut(&self.up.key.worker).and_then(|w| w.jobs.get_mut(&self.up.key.job)).filter(|j| j.generation == self.up.key.generation)
            && let Some(t) = j.targets.get_mut(&self.up.target)
            && let Some(r) = t.ranges.get_mut(&self.offset)
        {
            r.1 = true;
            j.pending -= t.advance();
        }
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        // Take the unwritten range off the target and give its bytes back
        // to the target's, job's and worker's counts. A target that failed
        // or a lease that changed meanwhile no longer holds the range.
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(w) = st.workers.get_mut(&self.up.key.worker) else { return };
        let WorkerLeases { jobs, bytes: worker_bytes } = w;
        if let Some(j) = jobs.get_mut(&self.up.key.job).filter(|j| j.generation == self.up.key.generation)
            && let Some(t) = j.targets.get_mut(&self.up.target)
            && let Some(&(end, false)) = t.ranges.get(&self.offset)
        {
            t.ranges.remove(&self.offset);
            let len = end - self.offset;
            t.bytes -= len;
            j.bytes -= len;
            j.pending -= 1;
            *worker_bytes -= len;
        }
    }
}

/// A finish that matched what was received; see [`Leases::commit`].
#[must_use = "a seal dropped uncommitted fails its target"]
pub struct Sealed {
    state: Arc<Mutex<State>>,
    up: UploadLease,
    size: u64,
    done: bool,
}

impl Sealed {
    pub fn size(&self) -> u64 {
        self.size
    }
    pub fn upload(&self) -> &UploadLease {
        &self.up
    }
}

impl Drop for Sealed {
    fn drop(&mut self) {
        if !self.done {
            fail_target(&self.state, &self.up, &[Phase::Sealed, Phase::Committing]);
        }
    }
}

// ---------------------------------------------------------------- serving

/// Bounds on the accept loop and each connection.
#[derive(Debug, Clone, Copy)]
pub struct ServeLimits {
    /// Handshakes running at once; past it a hello gets a signed
    /// `LINK_BUSY` refusal while `busy_answers` allows, and is closed
    /// unanswered after that.
    pub handshakes: usize,
    pub busy_answers: usize,
    /// Open worker connections.
    pub connections: usize,
    /// The whole handshake, and the h2 preface after it.
    pub handshake: Duration,
    /// Each handshake frame the worker sends (its hello, its finish) must
    /// arrive within this, so a slow or silent peer frees its handshake
    /// slot well before `handshake`.
    pub handshake_frame: Duration,
    /// A ping goes out this long after the last answer; an unanswered one
    /// ends the connection after `ping_timeout`.
    pub ping_every: Duration,
    pub ping_timeout: Duration,
    /// A connection that opens no stream for this long is closed (the worker
    /// heartbeats far more often).
    pub idle: Duration,
}

impl Default for ServeLimits {
    fn default() -> Self {
        Self {
            handshakes: 16,
            busy_answers: 16,
            connections: 1024,
            handshake: Duration::from_secs(30),
            handshake_frame: Duration::from_secs(10),
            ping_every: Duration::from_secs(10),
            ping_timeout: Duration::from_secs(20),
            idle: Duration::from_secs(120),
        }
    }
}

/// Closes one connection from outside (a revoked worker, a test).
#[derive(Clone, Default)]
pub struct Closer(Arc<Notify>);

impl Closer {
    pub fn close(&self) {
        // A stored permit: a close before the loop waits is not lost.
        self.0.notify_one();
    }
}

pub type BoxFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

/// What the core does with each connection.
pub trait Handler: Send + Sync + 'static {
    /// The handshake finished; `closer` ends this connection. `peer`
    /// describes where it came from (see [`ServerPolicy::admit`]).
    fn opened(&self, accepted: &Accepted, peer: &str, closer: Closer) {
        let _ = (accepted, peer, closer);
    }
    /// One request. Runs in its own task.
    fn request(self: Arc<Self>, who: Arc<Accepted>, req: http::Request<h2::RecvStream>, respond: h2::server::SendResponse<Bytes>) -> BoxFuture;
    /// The connection ended, for any reason.
    fn closed(&self, accepted: &Accepted) {
        let _ = accepted;
    }
    /// The worker parked a job ([`Authorized::Park`], read by
    /// [`take_worker_report`]). The report's job is the one in the path.
    fn parked(&self, who: &Accepted, report: ParkReport) -> Result<(), LinkError> {
        let _ = (who, report);
        Ok(())
    }
    /// The worker sent a metrics snapshot ([`Authorized::Metrics`], read by
    /// [`take_worker_report`]).
    fn metrics(&self, who: &Accepted, snapshot: MetricsSnapshot) -> Result<(), LinkError> {
        let _ = (who, snapshot);
        Ok(())
    }
}

/// How long the whole body of a park report or a metrics snapshot may take
/// to arrive. The larger bound, 4 MiB, needs 35 KB a second for this; real
/// ones are a few KB.
const WORKER_REPORT_WITHIN: Duration = Duration::from_secs(120);

/// A small report's body, whole within [`WORKER_REPORT_WITHIN`].
async fn read_report(body: &mut h2::RecvStream, max: usize) -> Result<Bytes, LinkError> {
    match tokio::time::timeout(WORKER_REPORT_WITHIN, crate::body::read_body(body, max)).await {
        Ok(read) => read,
        Err(_) => Err(LinkError::new(ErrorKind::Timeout, format!("the body did not arrive within {WORKER_REPORT_WITHIN:?}"))),
    }
}

/// For [`Authorized::Park`] and [`Authorized::Metrics`]: read and decode the
/// body within its bound of bytes and of time and hand it to [`Handler::parked`] or
/// [`Handler::metrics`] with the worker's identity. `None` for any other
/// request. `Ok(())` is answered 204; an error is a refusal with its code.
pub async fn take_worker_report<H: Handler + ?Sized>(
    handler: &H,
    who: &Accepted,
    authorized: &Authorized,
    body: &mut h2::RecvStream,
) -> Option<Result<(), LinkError>> {
    Some(match authorized {
        Authorized::Park { job } => {
            async {
                let r = ParkReport::decode(&read_report(body, MAX_PARK_REPORT).await?)?;
                if r.job != *job {
                    return Err(LinkError::new(ErrorKind::Protocol, "the park report names another job than its path"));
                }
                handler.parked(who, r)
            }
            .await
        }
        Authorized::Metrics => async { handler.metrics(who, MetricsSnapshot::decode(&read_report(body, MAX_METRICS_BODY).await?)?) }.await,
        Authorized::CheckIn
        | Authorized::Heartbeat
        | Authorized::Log
        | Authorized::Control
        | Authorized::Read { .. }
        | Authorized::Crcs { .. }
        | Authorized::UploadBlock { .. }
        | Authorized::UploadFinish { .. }
        | Authorized::Report { .. }
        | Authorized::HeldChunks { .. }
        | Authorized::UploadChunk { .. }
        | Authorized::FinishChunks { .. }
        | Authorized::KeyFile { .. } => return None,
    })
}

/// How many workers may be on their way in and how many linked at once,
/// whichever way they come: a core that takes links at its web address and
/// on a port of their own counts them together.
pub struct Door {
    limits: ServeLimits,
    connections: Arc<Semaphore>,
    handshakes: Arc<Semaphore>,
    busy: Arc<Semaphore>,
}

/// Leave for one connection to come in, taken before anything is read from
/// it. Dropped, its place is free again.
pub struct Admitted {
    limits: ServeLimits,
    place: Place,
}

enum Place {
    Served {
        connection: OwnedSemaphorePermit,
        handshake: OwnedSemaphorePermit,
    },
    /// No room: the worker is told so and dials again later.
    Busy(OwnedSemaphorePermit),
}

impl Door {
    pub fn new(limits: ServeLimits) -> Self {
        let places = |n| Arc::new(Semaphore::new(n));
        Self { limits, connections: places(limits.connections), handshakes: places(limits.handshakes), busy: places(limits.busy_answers) }
    }

    /// `None` when there is no room even for a busy answer: the connection is
    /// dropped, or a web server refuses it before the upgrade.
    pub fn admit(&self) -> Option<Admitted> {
        let served = self.connections.clone().try_acquire_owned().ok().zip(self.handshakes.clone().try_acquire_owned().ok());
        let place = match served {
            Some((connection, handshake)) => Place::Served { connection, handshake },
            None => Place::Busy(self.busy.clone().try_acquire_owned().ok()?),
        };
        Some(Admitted { limits: self.limits, place })
    }
}

impl Admitted {
    /// Serve the worker on `io` until its connection ends: the handshake,
    /// then its requests. With no room for it, only the signed `LINK_BUSY`
    /// answer. Returns the handshake's error when the link never opened.
    pub async fn serve<S, H>(self, io: S, peer: &str, me: &Identity, policy: &dyn ServerPolicy, handler: Arc<H>) -> Result<(), LinkError>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
        H: Handler,
    {
        let limits = self.limits;
        match self.place {
            Place::Served { connection, handshake } => {
                let opened = open(io, peer, me, policy, limits).await;
                drop(handshake);
                let (conn, accepted) = opened?;
                run_connection(conn, Arc::new(accepted), peer, limits, handler).await;
                drop(connection);
                Ok(())
            }
            Place::Busy(answer) => {
                let deadlines = HandshakeDeadlines { frame: limits.handshake_frame, total: limits.handshake };
                let told = refuse_busy(io, me, deadlines).await;
                drop(answer);
                told
            }
        }
    }
}

/// Accept worker connections until the listener fails. Each handshake runs
/// in its own task under a semaphore; the accept loop itself never waits
/// on a peer.
pub async fn serve<P: ServerPolicy + Send + Sync + 'static, H: Handler>(
    listener: TcpListener,
    me: Arc<Identity>,
    policy: Arc<P>,
    limits: ServeLimits,
    handler: Arc<H>,
) {
    serve_through(listener, Arc::new(Door::new(limits)), me, policy, handler).await;
}

/// [`serve`] through a [`Door`] that other ways in share.
pub async fn serve_through<P: ServerPolicy + Send + Sync + 'static, H: Handler>(
    listener: TcpListener,
    door: Arc<Door>,
    me: Arc<Identity>,
    policy: Arc<P>,
    handler: Arc<H>,
) {
    while let Ok((tcp, peer)) = listener.accept().await {
        let _ = tcp.set_nodelay(true);
        let Some(admitted) = door.admit() else { continue };
        let (me, policy, handler) = (me.clone(), policy.clone(), handler.clone());
        tokio::spawn(async move {
            let _ = admitted.serve(tcp, &peer.to_string(), &me, &*policy, handler).await;
        });
    }
}

/// The handshake and the h2 preface on one stream.
async fn open<S>(
    io: S,
    peer: &str,
    me: &Identity,
    policy: &dyn ServerPolicy,
    limits: ServeLimits,
) -> Result<(h2::server::Connection<SecureStream<S>, Bytes>, Accepted), LinkError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let deadlines = HandshakeDeadlines { frame: limits.handshake_frame, total: limits.handshake };
    let (stream, accepted) = server_handshake(io, peer, me, policy, deadlines).await?;
    let conn = tokio::time::timeout(limits.handshake, h2_server_builder().handshake::<_, Bytes>(stream))
        .await
        .map_err(|_| LinkError::new(ErrorKind::Timeout, "h2 preface"))??;
    Ok((conn, accepted))
}

/// Serve one worker on a stream that is already open: a worker this side
/// started itself, whose standard input and output are `io`. The handshake,
/// the h2 limits, the pings and the handler are those of [`serve`]; there
/// is no accept loop, no busy answer and no redial. Returns when the
/// connection ends, with the handshake's error when it never opened.
/// `peer` describes the stream for the policy and the handler.
pub async fn serve_one<S, H>(io: S, peer: &str, me: &Identity, policy: &dyn ServerPolicy, limits: ServeLimits, handler: Arc<H>) -> Result<(), LinkError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    H: Handler,
{
    let (conn, accepted) = open(io, peer, me, policy, limits).await?;
    run_connection(conn, Arc::new(accepted), peer, limits, handler).await;
    Ok(())
}

async fn run_connection<S, H>(mut conn: h2::server::Connection<S, Bytes>, who: Arc<Accepted>, peer: &str, limits: ServeLimits, handler: Arc<H>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    H: Handler,
{
    let closer = Closer::default();
    handler.opened(&who, peer, closer.clone());
    // `closed` runs however this ends, a dropped future included: a caller
    // that serves one stream may stop by dropping it.
    let _closed = ClosedOnDrop { handler: handler.as_ref(), who: &who };
    let mut pings = conn.ping_pong();
    let mut outstanding = false;
    let mut next_ping = tokio::time::Instant::now() + limits.ping_every;
    let mut idle_until = tokio::time::Instant::now() + limits.idle;
    loop {
        let pong = async {
            match (&mut pings, outstanding) {
                (Some(p), true) => std::future::poll_fn(|cx| p.poll_pong(cx)).await.is_ok(),
                _ => std::future::pending().await,
            }
        };
        tokio::select! {
            r = conn.accept() => match r {
                Some(Ok((req, respond))) => {
                    idle_until = tokio::time::Instant::now() + limits.idle;
                    tokio::spawn(handler.clone().request(who.clone(), req, respond));
                }
                _ => break,
            },
            ok = pong => {
                if !ok {
                    break;
                }
                outstanding = false;
                next_ping = tokio::time::Instant::now() + limits.ping_every;
            }
            _ = tokio::time::sleep_until(next_ping) => {
                if outstanding {
                    break;
                }
                let sent = pings.as_mut().is_some_and(|p| p.send_ping(h2::Ping::opaque()).is_ok());
                outstanding = sent;
                next_ping = tokio::time::Instant::now() + if sent { limits.ping_timeout } else { limits.ping_every };
            }
            _ = tokio::time::sleep_until(idle_until) => break,
            _ = closer.0.notified() => break,
        }
    }
    conn.abrupt_shutdown(h2::Reason::NO_ERROR);
    // The goodbye waits behind whatever the worker has not read: one that
    // stopped reading does not hold the connection open past this.
    let _ = tokio::time::timeout(limits.ping_timeout, std::future::poll_fn(|cx| conn.poll_closed(cx))).await;
}

/// Tells the handler that a connection ended when it is dropped.
struct ClosedOnDrop<'a, H: Handler> {
    handler: &'a H,
    who: &'a Accepted,
}

impl<H: Handler> Drop for ClosedOnDrop<'_, H> {
    fn drop(&mut self) {
        self.handler.closed(self.who);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkin::tests::disc_ffmpeg;

    const W: &str = "worker-a";

    fn leases() -> Leases {
        let l = Leases::default();
        l.grant(W, JobGrant { job: "job-1".into(), handle: "src-1".into(), size: 1000, output_budget: 64 << 20 });
        assert!(l.allow_run(W, "job-1", 0));
        l
    }

    fn upload(l: &Leases, target: Target) -> UploadLease {
        match l.authorize(W, Route::UploadFinish { job: "job-1".into(), target }).unwrap() {
            Authorized::UploadFinish { upload } => upload,
            other => panic!("{other:?}"),
        }
    }

    fn optical_spec(json: &str) -> PassSpec {
        use crate::messages::{Push, PushReader, encode_push};
        let spec: PassSpec = serde_json::from_str(json).unwrap();
        spec.validate().unwrap();
        let push = Push::Pass {
            title: None,
            job: "job-1".into(),
            run: 0,
            spec: Box::new(spec.clone()),
            keep_from: None,
            mapped: None,
            resume: None,
            menu_language: None,
            early_previews: false,
        };
        let mut r = PushReader::default();
        r.feed(&encode_push(&push, &[]).unwrap());
        assert_eq!(r.next_push().unwrap(), Some((push, Bytes::new())));
        spec
    }

    #[test]
    fn optical_targets_require_the_contract_and_the_matching_run() {
        let mut c = crate::checkin::tests::sample();
        let nav = optical_spec(r#"{"kind":"disc_navigation"}"#);
        let still = optical_spec(r#"{"kind":"stills","source":{"format":"mpegts"},"stills":{"frames":[0,100],"tile":2}}"#);
        let clip = optical_spec(r#"{"kind":"preview_clip","source":{"format":"mpegts"},"preview_clip":{"start":0,"length":1000}}"#);
        let l = leases();
        let allowed = |target| {
            let block = Route::UploadBlock { job: "job-1".into(), target, offset: 0 };
            let finish = Route::UploadFinish { job: "job-1".into(), target };
            assert_eq!(l.authorize(W, block).is_ok(), l.authorize(W, finish.clone()).is_ok());
            l.authorize(W, finish).is_ok()
        };
        for target in [Target::Navigation { run: 0 }, Target::Disc { run: 0, index: 0 }, Target::Still { run: 0, index: 0 }, Target::Clip { run: 0 }] {
            assert!(!allowed(target));
        }
        assert!(!l.allow_pass(W, "job-1", 1, &still, &c));
        assert!(!l.allow_pass(W, "job-1", 2, &clip, &c));
        let older = std::mem::replace(&mut c.ffmpeg, crate::checkin::tests::disc_ffmpeg());
        assert!(!older.does_disc_and_menu_work());
        assert!(!l.allow_pass(W, "job-1", 0, &clip, &c));
        assert!(l.allow_pass(W, "job-1", 1, &still, &c));
        assert!(l.allow_pass(W, "job-1", 2, &clip, &c));
        assert!(allowed(Target::Still { run: 1, index: 0 }));
        assert!(!allowed(Target::Still { run: 1, index: 1 }));
        // A scrub strip of 121 frames, 10 a row: sheets of 60, three in all.
        let frames: Vec<String> = (0..121).map(|i| (i * 2_000_000).to_string()).collect();
        let strip = optical_spec(&format!(r#"{{"kind":"stills","source":{{"format":"mpegts"}},"stills":{{"frames":[{}],"tile":10}}}}"#, frames.join(",")));
        assert!(l.allow_pass(W, "job-1", 4, &strip, &c));
        assert!((0..3).all(|index| allowed(Target::Still { run: 4, index })));
        assert!(!allowed(Target::Still { run: 4, index: 3 }));
        assert!(!allowed(Target::Clip { run: 1 }));
        assert!(allowed(Target::Clip { run: 2 }));
        assert!(!allowed(Target::Side { run: 2 }));
        c.optical = Some(crate::checkin::tests::optical());
        assert!(!l.allow_pass(W, "job-1", 3, &nav, &c));

        l.grant(W, JobGrant { job: "job-1".into(), handle: String::new(), size: 0, output_budget: crate::api::MAX_NAVIGATION_BYTES });
        assert!(!l.handle_in_use(""));
        assert!(l.authorize(W, Route::Crcs { handle: String::new() }).is_err());
        assert!(!l.allow_run(W, "job-1", 0));
        assert!(!l.allow_pass(W, "job-1", 0, &clip, &c));
        c.optical.as_mut().unwrap().contract += 1;
        assert!(!l.allow_navigation(W, "job-1", 0, c.optical.as_ref().unwrap(), &c.ffmpeg));
        assert!(!l.allow_pass(W, "job-1", 0, &nav, &c));
        c.optical = None;
        assert!(!l.allow_pass(W, "job-1", 0, &nav, &c));
        c.optical = Some(crate::checkin::tests::optical());
        assert!(!l.allow_navigation(W, "job-1", 0, c.optical.as_ref().unwrap(), &older));
        assert!(l.allow_navigation(W, "job-1", 0, c.optical.as_ref().unwrap(), &c.ffmpeg));
        assert!(l.allow_pass(W, "job-1", 0, &nav, &c));
        assert!(allowed(Target::Navigation { run: 0 }));
        assert!(!allowed(Target::Disc { run: 0, index: 0 }));
    }

    #[test]
    fn optical_read_resumes_alongside_an_encode_and_a_new_run_requires_a_fresh_lease() {
        let mut c = crate::checkin::tests::sample();
        c.ffmpeg = disc_ffmpeg();
        c.optical = Some(crate::checkin::tests::optical());
        let read = optical_spec(
            r#"{"kind":"disc_read","disc_read":{"readers":["free_mkv"],"files":[
            {"path":"BDMV/STREAM/00001.m2ts","length":5},{"path":"BDMV/STREAM/00002.m2ts","length":7}]}}"#,
        );
        let l = leases();
        let video = upload(&l, Target::Video { run: 0, index: 0 });
        l.admit(&video, 0, 10).unwrap().written();
        let grant = JobGrant { job: "read".into(), handle: String::new(), size: 0, output_budget: 12 };
        l.grant(W, JobGrant { output_budget: 13, ..grant.clone() });
        assert!(!l.allow_pass(W, "read", 0, &read, &c));
        l.grant(W, grant.clone());
        assert!(l.allow_pass(W, "read", 0, &read, &c));
        let file = |index| Route::UploadFinish { job: "read".into(), target: Target::Disc { run: 0, index } };
        assert!(l.authorize(W, file(2)).is_err());
        let Authorized::UploadFinish { upload } = l.authorize(W, file(0)).unwrap() else { panic!() };
        assert!(l.admit(&upload, 0, 6).is_err());
        l.admit(&upload, 0, 3).unwrap().written();
        l.grant(W, grant.clone());
        assert!(l.allow_pass(W, "read", 0, &read, &c));
        assert_eq!(l.received(&video), Some(10));
        assert_eq!(l.received(&upload), Some(3));
        l.admit(&upload, 3, 2).unwrap().written();
        let mut finish = UploadFinish { size: 5, crc: 0, blake3: None };
        assert!(l.seal(&upload, &finish).is_err());
        finish.blake3 = Some([0; 32]);
        l.commit(l.seal(&upload, &finish).unwrap(), || Ok(())).unwrap().standing().unwrap();
        assert!(!l.allow_pass(W, "read", 1, &read, &c));
        l.end(W, "read");
        l.grant(W, grant);
        assert!(l.allow_pass(W, "read", 1, &read, &c));
        assert!(l.authorize(W, file(0)).is_err());
        assert_eq!(l.upload_counts(W, "read").unwrap().bytes, 0);
        assert_eq!(l.received(&video), Some(10));
    }

    /// The optical section alone grants a disc read as the whole check-in
    /// does, and nothing else.
    #[test]
    fn a_disc_read_is_granted_from_the_optical_section_alone() {
        let optical = crate::checkin::tests::optical();
        let read = optical_spec(r#"{"kind":"disc_read","disc_read":{"readers":["free_mkv"],"files":[{"path":"BDMV/STREAM/00001.m2ts","length":5}]}}"#);
        let nav = optical_spec(r#"{"kind":"disc_navigation"}"#);
        let l = leases();
        let grant = |budget| l.grant(W, JobGrant { job: "read".into(), handle: String::new(), size: 0, output_budget: budget });
        let file = Route::UploadFinish { job: "read".into(), target: Target::Disc { run: 0, index: 0 } };
        assert!(!l.allow_disc_read(W, "read", 0, &read, &optical, &disc_ffmpeg()));
        grant(6);
        assert!(!l.allow_disc_read(W, "read", 0, &read, &optical, &disc_ffmpeg()));
        grant(5);
        assert!(!l.allow_disc_read(W, "read", 0, &nav, &optical, &disc_ffmpeg()));
        let mut stale = optical.clone();
        stale.contract += 1;
        assert!(!l.allow_disc_read(W, "read", 0, &read, &stale, &disc_ffmpeg()));
        assert!(l.authorize(W, file.clone()).is_err());
        assert!(l.allow_disc_read(W, "read", 0, &read, &optical, &disc_ffmpeg()));
        assert!(l.authorize(W, file).is_ok());
        // The same grant through the check-in resumes it.
        let mut c = crate::checkin::tests::sample();
        c.ffmpeg = disc_ffmpeg();
        c.optical = Some(optical);
        assert!(l.allow_pass(W, "read", 0, &read, &c));
    }

    /// A title read opens one capped target per request only on a worker
    /// whose MakeMKV says it reads titles; each finish is at most its cap
    /// and carries a digest. A title scan opens none.
    #[test]
    fn title_targets_are_capped_and_need_the_capability() {
        let mut optical = crate::checkin::tests::optical();
        let read = optical_spec(
            r#"{"kind":"disc_title_read","title_read":{"titles":[
            {"source":{"kind":"playlist","number":1},"clips":[13,14],"max_bytes":10},
            {"source":{"kind":"clip","number":23},"clips":[23],"max_bytes":4}]}}"#,
        );
        let scan = optical_spec(r#"{"kind":"disc_title_scan"}"#);
        let l = leases();
        let grant = |job: &str, budget| l.grant(W, JobGrant { job: job.into(), handle: String::new(), size: 0, output_budget: budget });
        let title = |index| Route::UploadFinish { job: "read".into(), target: Target::Title { run: 0, index } };
        grant("read", 14);
        assert!(!l.allow_title_pass(W, "read", 0, &read, &optical, &disc_ffmpeg()), "no reader says it reads titles");
        let mut c = crate::checkin::tests::sample();
        c.ffmpeg = disc_ffmpeg();
        c.optical = Some(optical.clone());
        assert!(!l.allow_pass(W, "read", 0, &read, &c));
        optical.readers[1].title_read = true;
        assert!(!l.allow_disc_read(W, "read", 0, &read, &optical, &disc_ffmpeg()), "not a whole-disc read");
        let mut stale = optical.clone();
        stale.contract += 1;
        assert!(!l.allow_title_pass(W, "read", 0, &read, &stale, &disc_ffmpeg()));
        grant("read", 15);
        assert!(!l.allow_title_pass(W, "read", 0, &read, &optical, &disc_ffmpeg()), "the budget is the caps' sum");
        grant("read", 14);
        assert!(l.authorize(W, title(0)).is_err());
        assert!(l.allow_title_pass(W, "read", 0, &read, &optical, &disc_ffmpeg()));
        assert!(l.authorize(W, title(2)).is_err());
        assert!(l.authorize(W, Route::UploadFinish { job: "read".into(), target: Target::Disc { run: 0, index: 0 } }).is_err());
        let Authorized::UploadFinish { upload } = l.authorize(W, title(1)).unwrap() else { panic!() };
        assert_eq!(l.admit(&upload, 0, 5).err().unwrap().kind(), ErrorKind::UploadQuota, "past the title's cap");
        l.admit(&upload, 0, 3).unwrap().written();
        assert!(l.seal(&upload, &UploadFinish { size: 3, crc: 0, blake3: None }).is_err(), "no digest");
        l.commit(l.seal(&upload, &UploadFinish { size: 3, crc: 0, blake3: Some([0; 32]) }).unwrap(), || Ok(())).unwrap().standing().unwrap();
        let Authorized::UploadFinish { upload: empty } = l.authorize(W, title(0)).unwrap() else { panic!() };
        assert!(l.seal(&empty, &UploadFinish { size: 0, crc: 0, blake3: Some([0; 32]) }).is_err(), "an empty title is never sealed");
        // The same grant through the check-in resumes it.
        c.optical = Some(optical.clone());
        assert!(l.allow_pass(W, "read", 0, &read, &c));
        // A scan opens no target, on a lease of no bytes.
        grant("scan", 1);
        assert!(!l.allow_title_pass(W, "scan", 0, &scan, &optical, &disc_ffmpeg()));
        grant("scan", 0);
        assert!(l.allow_title_pass(W, "scan", 0, &scan, &optical, &disc_ffmpeg()));
        assert!(l.authorize(W, Route::UploadFinish { job: "scan".into(), target: Target::Title { run: 0, index: 0 } }).is_err());
        assert!(!l.allow_title_pass(W, "scan", 1, &read, &optical, &disc_ffmpeg()), "one drive run per lease");
    }

    /// A range read opens one target per merged file, of exactly its length,
    /// only for a worker that announced it, and none for a menu's pages.
    #[test]
    fn range_targets_are_the_merged_files_and_need_the_capability() {
        let mut optical = crate::checkin::tests::optical();
        let read = optical_spec(
            r#"{"kind":"disc_range_read","range_read":{"ranges":[
            {"path":"BDMV/STREAM/00001.m2ts","clip_length":614400,"offset":192,"length":7000},
            {"path":"BDMV/STREAM/00001.m2ts","clip_length":614400,"offset":7192,"length":100},
            {"path":"BDMV/STREAM/00002.m2ts","clip_length":614400,"offset":6144,"length":6144}]}}"#,
        );
        let l = leases();
        let grant = |budget| l.grant(W, JobGrant { job: "read".into(), handle: String::new(), size: 0, output_budget: budget });
        grant(18432);
        (optical.resume_reads, optical.menu_pages) = (true, true);
        assert!(!l.allow_disc_read(W, "read", 0, &read, &optical, &disc_ffmpeg()), "the worker did not announce it");
        assert!(!l.allow_resumed_read(W, "read", 0, &read, &optical, &disc_ffmpeg()));
        optical.clip_ranges = true;
        grant(18431);
        assert!(!l.allow_resumed_read(W, "read", 0, &read, &optical, &disc_ffmpeg()), "the budget is the files' sum");
        grant(18432);
        assert!(l.allow_resumed_read(W, "read", 0, &read, &optical, &disc_ffmpeg()));
        let chunk = |index, size| Route::UploadChunk { job: "read".into(), target: Target::Disc { run: 0, index }, size: FileSize::Known(size), index: 0 };
        assert!(l.authorize(W, chunk(0, 12288)).is_ok() && l.authorize(W, chunk(1, 6144)).is_ok());
        assert!(l.authorize(W, chunk(2, 6144)).is_err() && l.authorize(W, chunk(1, 6145)).is_err());
        assert!(l.authorize(W, Route::UploadFinish { job: "read".into(), target: Target::MenuPages { run: 0 } }).is_err());
    }

    /// A resumed read opens only the chunk routes, and only for a worker that
    /// announced it; each chunk has one writer, and a file is sealed when the
    /// core's own map of it gives the finish's BLAKE3.
    #[test]
    fn a_resumed_read_takes_chunks_and_nothing_else() {
        use crate::chunks::{CHUNK, chunk_hash};
        let size = 2 * CHUNK + 3;
        let mut optical = crate::checkin::tests::optical();
        let read = optical_spec(&format!(
            r#"{{"kind":"disc_read","disc_read":{{"readers":["free_mkv"],"files":[{{"path":"BDMV/STREAM/00001.m2ts","length":{size}}},{{"path":"BDMV/STREAM/00002.m2ts","length":0}}]}}}}"#
        ));
        let l = leases();
        l.grant(W, JobGrant { job: "read".into(), handle: String::new(), size: 0, output_budget: size });
        assert!(!l.allow_resumed_read(W, "read", 0, &read, &optical, &disc_ffmpeg()), "the worker did not announce it");
        optical.resume_reads = true;
        assert!(!l.allow_resumed_read(W, "read", 0, &optical_spec(r#"{"kind":"disc_navigation"}"#), &optical, &disc_ffmpeg()));
        assert!(l.allow_resumed_read(W, "read", 0, &read, &optical, &disc_ffmpeg()));
        assert!(l.allow_resumed_read(W, "read", 0, &read, &optical, &disc_ffmpeg()), "the same grant again");
        assert!(!l.allow_disc_read(W, "read", 0, &read, &optical, &disc_ffmpeg()), "a run is of one form");

        let kind = |r: Result<(), LinkError>| r.unwrap_err().kind();
        let target = |index| Target::Disc { run: 0, index };
        let chunk = |size, index| Route::UploadChunk { job: "read".into(), target: target(0), size: FileSize::Known(size), index };
        assert_eq!(kind(l.authorize(W, Route::UploadBlock { job: "read".into(), target: target(0), offset: 0 }).map(drop)), ErrorKind::LeaseUnknown);
        assert_eq!(kind(l.authorize(W, chunk(size + 1, 0)).map(drop)), ErrorKind::UploadQuota, "not the listed length");
        assert_eq!(kind(l.authorize("worker-b", chunk(size, 0)).map(drop)), ErrorKind::LeaseUnknown);
        let Authorized::UploadChunk { file, index: 1 } = l.authorize(W, chunk(size, 1)).unwrap() else { panic!() };
        let Authorized::FinishChunks { upload } = l.authorize(W, Route::UploadFinish { job: "read".into(), target: target(0) }).unwrap() else { panic!() };

        let data = vec![5; size as usize];
        let mut held = ChunkMap::new(size).unwrap();
        for i in 0..2 {
            held.set(i, chunk_hash(size, i, &data[(u64::from(i) * CHUNK) as usize..][..CHUNK as usize]));
        }
        /// A core's file whose rename goes as told.
        struct Mapped(Option<ChunkMap>, Result<(), LinkError>);
        impl HeldFile for Mapped {
            fn map(&self) -> Result<Option<ChunkMap>, LinkError> {
                Ok(self.0.clone())
            }
            fn accept(self, _whole: &ChunkMap) -> Result<(), LinkError> {
                self.1
            }
        }
        let finish = |up: &UploadLease, fin: &UploadFinish, held: Option<&ChunkMap>| l.accept_chunks(up, fin, || Ok(Mapped(held.cloned(), Ok(()))));
        let mut fin = UploadFinish { size, crc: 0, blake3: Some([0; 32]) };
        assert_eq!(kind(l.admit_chunk(&file, 2, 4).map(drop)), ErrorKind::UploadOffset);
        let writing = l.admit_chunk(&file, 2, 3).unwrap();
        writing.stands().unwrap();
        assert_eq!(kind(l.admit_chunk(&file, 2, 3).map(drop)), ErrorKind::Busy, "one writer per chunk");
        assert_eq!(l.upload_counts(W, "read").unwrap().bytes, size);
        assert_eq!(kind(l.accept_chunks(&upload, &fin, || -> Result<Mapped, _> { panic!("a file being written is not locked") })), ErrorKind::Busy);
        drop(writing);
        assert_eq!(kind(finish(&upload, &fin, Some(&held))), ErrorKind::UploadIncomplete);
        assert_eq!(kind(finish(&upload, &fin, None)), ErrorKind::UploadIncomplete);
        held.set(2, chunk_hash(size, 2, &[5; 3]));
        assert_eq!(kind(finish(&upload, &fin, Some(&held))), ErrorKind::UploadMismatch);
        fin.blake3 = Some(crate::blake3_digest(&data));
        // The file is closed to chunks before its map is read. A lock, a map
        // or a rename that fails leaves the chunks standing.
        let refused = l.accept_chunks(&upload, &fin, || -> Result<Mapped, _> {
            assert_eq!(kind(l.admit_chunk(&file, 0, CHUNK).map(drop)), ErrorKind::Busy);
            assert_eq!(kind(finish(&upload, &fin, Some(&held))), ErrorKind::Busy);
            Err(LinkError::new(ErrorKind::StoreFailed, "lock"))
        });
        assert_eq!(kind(refused), ErrorKind::StoreFailed);
        let refused = l.accept_chunks(&upload, &fin, || Ok(Mapped(Some(held.clone()), Err(LinkError::new(ErrorKind::StoreFull, "rename")))));
        assert_eq!(kind(refused), ErrorKind::StoreFull);
        finish(&upload, &fin, Some(&held)).unwrap();
        assert_eq!(kind(finish(&upload, &fin, Some(&held))), ErrorKind::UploadCommitted);
        assert_eq!(kind(l.admit_chunk(&file, 0, CHUNK).map(drop)), ErrorKind::UploadCommitted);

        // An empty file has no chunk to hold, and needs no map.
        let Authorized::FinishChunks { upload: empty } = l.authorize(W, Route::UploadFinish { job: "read".into(), target: target(1) }).unwrap() else {
            panic!()
        };
        let fin = UploadFinish { size: 0, crc: 0, blake3: Some(crate::blake3_digest(b"")) };
        finish(&empty, &fin, None).unwrap();
        l.end(W, "read");
        assert_eq!(kind(l.admit_chunk(&file, 0, CHUNK).map(drop)), ErrorKind::LeaseUnknown);
    }

    /// The whole chunks of a title are taken before its size is known, within
    /// its cap and no disc file's; they are not written beside chunks of a
    /// size, and the title is accepted by the size its finish gives.
    #[test]
    fn a_title_takes_whole_chunks_before_its_size_is_known() {
        use crate::chunks::CHUNK;
        let cap = 4 * CHUNK + 9;
        let mut optical = crate::checkin::tests::optical();
        (optical.resume_reads, optical.menu_pages) = (true, false);
        optical.readers[1].title_read = true;
        let read = optical_spec(&format!(
            r#"{{"kind":"disc_title_read","title_read":{{"titles":[{{"source":{{"kind":"playlist","number":1}},"clips":[1],"max_bytes":{cap}}}]}}}}"#
        ));
        let l = leases();
        l.grant(W, JobGrant { job: "read".into(), handle: String::new(), size: 0, output_budget: cap });
        assert!(l.allow_resumed_read(W, "read", 0, &read, &optical, &disc_ffmpeg()));
        let kind = |r: Result<(), LinkError>| r.unwrap_err().kind();
        let target = Target::Title { run: 0, index: 0 };
        let chunk = |size, index| {
            let route = Route::UploadChunk { job: "read".into(), target, size, index };
            l.authorize(W, route).map(|a| match a {
                Authorized::UploadChunk { file, .. } => file,
                other => panic!("{other:?}"),
            })
        };
        let ask = |count| l.authorize(W, Route::HeldChunks { job: "read".into(), target, size: FileSize::Open, from: 0, count }).map(drop);
        ask(4).unwrap();
        assert_eq!(kind(ask(5)), ErrorKind::UploadQuota, "a whole chunk past the cap");
        assert_eq!(kind(chunk(FileSize::Open, 4).map(drop)), ErrorKind::UploadQuota);

        let open = chunk(FileSize::Open, 3).unwrap();
        assert_eq!(kind(l.admit_chunk(&open, 3, CHUNK - 1).map(drop)), ErrorKind::UploadOffset, "only whole chunks");
        let first = l.admit_chunk(&open, 1, CHUNK).unwrap();
        assert_eq!(l.upload_counts(W, "read").unwrap().bytes, 2 * CHUNK, "as far as its chunks reach");
        let second = l.admit_chunk(&open, 3, CHUNK).unwrap();
        assert_eq!(l.upload_counts(W, "read").unwrap().bytes, 4 * CHUNK);
        let size = 3 * CHUNK + 5;
        let sized = chunk(FileSize::Known(size), 3).unwrap();
        assert_eq!(kind(l.admit_chunk(&sized, 3, 5).map(drop)), ErrorKind::Busy, "chunks of no size are being written");
        drop((first, second));
        drop(l.admit_chunk(&sized, 3, 5).unwrap());
        assert_eq!(l.upload_counts(W, "read").unwrap().bytes, size);

        /// Notes the map it is accepted by.
        struct Held<'a>(ChunkMap, &'a std::cell::RefCell<Option<ChunkMap>>);
        impl HeldFile for Held<'_> {
            fn map(&self) -> Result<Option<ChunkMap>, LinkError> {
                Ok(Some(self.0.clone()))
            }
            fn accept(self, whole: &ChunkMap) -> Result<(), LinkError> {
                *self.1.borrow_mut() = Some(whole.clone());
                Ok(())
            }
        }
        let Authorized::FinishChunks { upload } = l.authorize(W, Route::UploadFinish { job: "read".into(), target }).unwrap() else { panic!() };
        let (data, by) = (vec![5; 3 * CHUNK as usize], std::cell::RefCell::default());
        let mut map = ChunkMap::open();
        (0..4).for_each(|i| map.set(i, FileSize::Open.hash(i, &data[..CHUNK as usize])));
        let finish = |size: u64| {
            let blake3 = Some(crate::blake3_digest(&data));
            l.accept_chunks(&upload, &UploadFinish { size, crc: 0, blake3 }, || Ok(Held(map.clone(), &by)))
        };
        assert_eq!(kind(finish(size)), ErrorKind::UploadIncomplete, "its last chunk is not there");
        assert_eq!(kind(finish(cap + 1)), ErrorKind::UploadMismatch, "past the cap");
        finish(3 * CHUNK).unwrap();
        let by = by.into_inner().expect("accepted");
        assert_eq!((by.size(), by.root()), (FileSize::Known(3 * CHUNK), Some(crate::blake3_digest(&data))), "without the chunk past its end");
    }

    /// A disc file's length is on the disc: its chunks always say it.
    #[test]
    fn a_disc_file_has_no_chunks_without_a_size() {
        let length = FileLength::Exact(8 * crate::chunks::CHUNK);
        assert!(!length.takes(FileSize::Open, 0));
        assert!(length.takes(FileSize::Known(8 * crate::chunks::CHUNK), 0));
        assert!(!FileLength::AtMost(u64::MAX).takes(FileSize::Open, 1 << 18), "past the largest file");
    }

    /// A key file is fetched only by the worker it was announced to, only
    /// within its length, and not once a later set leaves it out.
    #[test]
    fn a_key_file_is_fetched_only_as_announced() {
        let l = Leases::new(UploadLimits::default());
        let file = crate::keys::KeyFile::new("k-1", &[7u8; 100]);
        let fetch = |offset, length| Route::KeyFile { id: "k-1".into(), offset, length };
        assert!(l.authorize(W, fetch(0, 1)).is_err());
        let push = l.announce_key_files(W, vec![file.clone()]).unwrap();
        assert_eq!(push, crate::messages::Push::KeyFiles { files: vec![file.clone()] });
        assert_eq!(l.authorize(W, fetch(60, 40)).unwrap(), Authorized::KeyFile { id: "k-1".into(), offset: 60, length: 40 });
        assert!(l.authorize(W, fetch(60, 41)).is_err());
        assert!(l.authorize("worker-b", fetch(0, 1)).is_err());
        assert!(l.authorize(W, Route::KeyFile { id: "k-2".into(), offset: 0, length: 1 }).is_err());
        assert!(l.announce_key_files(W, vec![file.clone(), file.clone()]).is_none());
        assert!(l.authorize(W, fetch(0, 1)).is_ok(), "a refused set changes nothing");
        l.announce_key_files(W, vec![]).unwrap();
        assert!(l.authorize(W, fetch(0, 1)).is_err());
        l.announce_key_files(W, vec![file]).unwrap();
        l.end_worker(W);
        assert!(l.authorize(W, fetch(0, 1)).is_err());
    }

    /// Nothing that names a job, handle, target or run resolves unless the
    /// authenticated worker holds it now.
    #[test]
    fn every_route_parameter_resolves_through_the_workers_lease() {
        let l = leases();
        let v = Target::Video { run: 0, index: 0 };
        assert!(matches!(l.authorize(W, Route::Read { handle: "src-1".into(), offset: 0, length: 1000 }), Ok(Authorized::Read { .. })));
        assert!(matches!(l.authorize(W, Route::Report { job: "job-1".into(), run: 0 }), Ok(Authorized::Report { .. })));
        // Park and metrics reports need no lease.
        assert_eq!(l.authorize("worker-b", Route::Park { job: "gone".into() }).unwrap(), Authorized::Park { job: "gone".into() });
        assert_eq!(l.authorize("worker-b", Route::Metrics).unwrap(), Authorized::Metrics);
        let refused = [
            ("worker-b", Route::Read { handle: "src-1".into(), offset: 0, length: 1 }),
            ("worker-b", Route::UploadBlock { job: "job-1".into(), target: v, offset: 0 }),
            (W, Route::Read { handle: "src-2".into(), offset: 0, length: 1 }),
            (W, Route::Crcs { handle: "src-2".into() }),
            (W, Route::UploadBlock { job: "job-2".into(), target: v, offset: 0 }),
            (W, Route::UploadFinish { job: "job-1".into(), target: Target::Side { run: 1 } }),
            (W, Route::Report { job: "job-1".into(), run: 1 }),
        ];
        for (who, r) in refused {
            assert_eq!(l.authorize(who, r.clone()).unwrap_err().kind(), ErrorKind::LeaseUnknown, "{who} {r:?}");
        }
        assert_eq!(l.authorize(W, Route::Read { handle: "src-1".into(), offset: 999, length: 2 }).unwrap_err().kind(), ErrorKind::Protocol);
        let up = upload(&l, v);
        l.end(W, "job-1");
        assert_eq!(l.admit(&up, 0, 1).err().unwrap().kind(), ErrorKind::LeaseUnknown);
        assert_eq!(l.received(&up), None);
        // A new grant of the same job is a new lease: old values stay refused.
        l.grant(W, JobGrant { job: "job-1".into(), handle: "src-1".into(), size: 1000, output_budget: 64 << 20 });
        l.allow_run(W, "job-1", 0);
        assert_eq!(l.admit(&up, 0, 1).err().unwrap().kind(), ErrorKind::LeaseUnknown);
    }

    /// Blocks arrive out of order within the window; anything below what was
    /// received, past the window, or overlapping is refused, and a finish
    /// seals only a target with no hole.
    #[test]
    fn blocks_are_admitted_in_a_window_without_overlap_or_holes() {
        let l = leases();
        let t = Target::Video { run: 0, index: 0 };
        let up = upload(&l, t);
        let m = MAX_UPLOAD_BLOCK as u64;
        let b1 = l.admit(&up, m, m).unwrap();
        let b0 = l.admit(&up, 0, m).unwrap();
        assert_eq!(l.admit(&up, m / 2, m).err().unwrap().kind(), ErrorKind::UploadOffset, "overlap");
        assert_eq!(l.admit(&up, 4 * m, m).err().unwrap().kind(), ErrorKind::UploadOffset, "past the window");
        assert_eq!(l.admit(&up, 2 * m, 0).err().unwrap().kind(), ErrorKind::UploadOffset, "empty");
        assert_eq!(l.admit(&up, 2 * m, m + 1).err().unwrap().kind(), ErrorKind::UploadOffset, "too large");
        b1.written();
        // Block 0 is still in flight: a finish now would leave a hole.
        let other = upload(&l, Target::Side { run: 0 });
        let sealed = l.seal(&other, &UploadFinish { size: 0, crc: 0, blake3: None }).unwrap();
        l.commit(sealed, || Ok(())).unwrap().standing().unwrap();
        assert_eq!(l.received(&up), Some(0));
        b0.written();
        assert_eq!(l.received(&up), Some(2 * m), "a resending worker goes on from here");
        assert_eq!(l.admit(&up, 0, 10).err().unwrap().kind(), ErrorKind::UploadOffset, "below what was received");
        let b2 = l.admit(&up, 2 * m, 10).unwrap();
        b2.written();
        let fin = UploadFinish { size: 2 * m + 10, crc: 0, blake3: None };
        let sealed = l.seal(&up, &fin).unwrap();
        assert_eq!(l.admit(&up, 2 * m + 10, 1).err().unwrap().kind(), ErrorKind::UploadMismatch, "a sealed target takes no blocks");
        assert_eq!(l.seal(&up, &fin).err().unwrap().kind(), ErrorKind::Busy, "still being checked: ask again");
        assert_eq!(l.seal(&up, &UploadFinish { size: 1, crc: 0, blake3: None }).err().unwrap().kind(), ErrorKind::UploadMismatch, "another size");
        let renamed = l.commit(sealed, || Ok("renamed")).unwrap().standing().unwrap();
        assert_eq!(renamed, "renamed");
        assert_eq!(l.seal(&up, &fin).err().unwrap().kind(), ErrorKind::UploadCommitted, "committed once; a resent finish is told so");
        assert_eq!(l.seal(&up, &UploadFinish { size: 1, crc: 0, blake3: None }).err().unwrap().kind(), ErrorKind::UploadMismatch);
        assert_eq!(l.received(&up), Some(2 * m + 10));
    }

    #[test]
    fn a_finish_with_a_hole_fails_the_target() {
        let l = leases();
        let up = upload(&l, Target::Video { run: 0, index: 1 });
        l.admit(&up, 10, 10).unwrap().written();
        assert_eq!(l.seal(&up, &UploadFinish { size: 20, crc: 0, blake3: None }).err().unwrap().kind(), ErrorKind::UploadMismatch);
        assert_eq!(l.admit(&up, 0, 10).err().unwrap().kind(), ErrorKind::UploadMismatch, "failed for good");
    }

    /// A block cut off before it was written gives its range and its bytes
    /// back and can be sent again; the overlap, window and budget checks
    /// still hold, and no finish can stop short of any block ever admitted.
    #[test]
    fn a_block_dropped_unwritten_can_be_sent_again() {
        let l = Leases::new(UploadLimits { window: 100, per_worker: 1 << 20 });
        l.grant(W, JobGrant { job: "job-1".into(), handle: "src-1".into(), size: 1000, output_budget: 30 });
        l.allow_run(W, "job-1", 0);
        let up = upload(&l, Target::Video { run: 0, index: 2 });
        let held = l.admit(&up, 0, 10).unwrap();
        drop(l.admit(&up, 10, 20).unwrap());
        assert_eq!(job_state(&l, |j| (j.bytes, j.pending, j.targets[&up.target].bytes)), (10, 1, 10), "the dropped block's bytes are back");
        assert_eq!(l.admit(&up, 5, 10).err().unwrap().kind(), ErrorKind::UploadOffset, "a held block still refuses overlap");
        assert_eq!(l.admit(&up, 10, 21).err().unwrap().kind(), ErrorKind::UploadQuota, "the budget still holds");
        // The same range again, written this time.
        l.admit(&up, 10, 20).unwrap().written();
        held.written();
        l.commit(l.seal(&up, &UploadFinish { size: 30, crc: 0, blake3: None }).unwrap(), || Ok(())).unwrap().standing().unwrap();

        // Sent again shorter: the finish may not stop before the dropped
        // block's end, so none of its bytes can lie past the output.
        let up = upload(&l, Target::Video { run: 0, index: 3 });
        l.end(W, "job-1");
        l.grant(W, JobGrant { job: "job-1".into(), handle: "src-1".into(), size: 1000, output_budget: 30 });
        l.allow_run(W, "job-1", 0);
        let up = upload(&l, up.target);
        l.admit(&up, 0, 10).unwrap().written();
        drop(l.admit(&up, 10, 20).unwrap());
        l.admit(&up, 10, 5).unwrap().written();
        assert_eq!(l.seal(&up, &UploadFinish { size: 15, crc: 0, blake3: None }).err().unwrap().kind(), ErrorKind::UploadMismatch);

        // A block dropped after its target failed or its lease changed
        // changes nothing.
        let up = upload(&l, Target::Video { run: 0, index: 4 });
        let late = l.admit(&up, 0, 5).unwrap();
        l.end(W, "job-1");
        drop(late);
        assert!(!l.lock().workers.contains_key(W));
    }

    #[test]
    fn byte_caps_hold_per_job_and_per_worker() {
        let l = Leases::new(UploadLimits { window: 1 << 30, per_worker: 30 });
        l.grant(W, JobGrant { job: "a".into(), handle: "h".into(), size: 1, output_budget: 20 });
        l.grant(W, JobGrant { job: "b".into(), handle: "h".into(), size: 1, output_budget: 20 });
        l.allow_run(W, "a", 0);
        l.allow_run(W, "b", 0);
        let ua = match l.authorize(W, Route::UploadFinish { job: "a".into(), target: Target::Side { run: 0 } }).unwrap() {
            Authorized::UploadFinish { upload } => upload,
            _ => unreachable!(),
        };
        let ub = match l.authorize(W, Route::UploadFinish { job: "b".into(), target: Target::Side { run: 0 } }).unwrap() {
            Authorized::UploadFinish { upload } => upload,
            _ => unreachable!(),
        };
        l.admit(&ua, 0, 15).unwrap().written();
        assert_eq!(l.admit(&ua, 15, 10).err().unwrap().kind(), ErrorKind::UploadQuota, "the job's budget");
        l.admit(&ub, 0, 15).unwrap().written();
        assert_eq!(l.admit(&ub, 15, 1).err().unwrap().kind(), ErrorKind::UploadQuota, "the worker's budget");
        l.end(W, "a");
        l.admit(&ub, 15, 1).unwrap().written();
    }

    fn job_state<T>(l: &Leases, f: impl FnOnce(&JobLease) -> T) -> T {
        f(&l.lock().workers[W].jobs["job-1"])
    }

    fn target_lease(up: &UploadLease, target: Target) -> UploadLease {
        UploadLease { key: up.key.clone(), target }
    }

    /// Small blocks with gaps between them cannot grow a target's or a
    /// job's state past the pending-block caps, and refusals keep nothing.
    #[test]
    fn pending_blocks_are_capped_per_target_and_per_job() {
        let l = leases();
        let up = upload(&l, Target::Video { run: 0, index: 0 });
        for i in 0..MAX_PENDING_BLOCKS as u64 {
            l.admit(&up, 1 + 2 * i, 1).unwrap().written();
        }
        let e = l.admit(&up, 1 + 2 * MAX_PENDING_BLOCKS as u64, 1).err().unwrap();
        assert_eq!(e.kind(), ErrorKind::UploadQuota);
        assert_eq!(job_state(&l, |j| (j.pending, j.targets[&up.target].ranges.len())), (MAX_PENDING_BLOCKS, MAX_PENDING_BLOCKS));
        assert_eq!(
            l.upload_counts(W, "job-1"),
            Some(UploadCounts { targets: 1, pending_blocks: MAX_PENDING_BLOCKS, most_on_one_target: MAX_PENDING_BLOCKS, bytes: MAX_PENDING_BLOCKS as u64 })
        );
        assert_eq!(l.upload_counts(W, "job-2"), None);
        // Filling the first gap lets the target move on in order.
        l.admit(&up, 0, 1).unwrap().written();
        assert_eq!(job_state(&l, |j| (j.pending, j.targets[&up.target].received)), (MAX_PENDING_BLOCKS - 1, 2));

        let l = leases();
        let up = upload(&l, Target::Video { run: 0, index: 0 });
        let per_target = MAX_PENDING_BLOCKS as u64;
        let targets = (MAX_JOB_PENDING_BLOCKS as u64).div_ceil(per_target) as u32;
        let mut held = 0;
        'fill: for index in 0..targets {
            let t = target_lease(&up, Target::Video { run: 0, index });
            for i in 0..per_target {
                if held == MAX_JOB_PENDING_BLOCKS {
                    break 'fill;
                }
                l.admit(&t, 1 + 2 * i, 1).unwrap().written();
                held += 1;
            }
        }
        let t = target_lease(&up, Target::Video { run: 0, index: targets });
        assert_eq!(l.admit(&t, 1, 1).err().unwrap().kind(), ErrorKind::UploadQuota);
        assert_eq!(job_state(&l, |j| (j.pending, j.targets.len())), (MAX_JOB_PENDING_BLOCKS, targets as usize), "a refused block keeps no target");
        // A target that fails gives its pending blocks back.
        let first = target_lease(&up, Target::Video { run: 0, index: 0 });
        assert_eq!(l.seal(&first, &UploadFinish { size: 1, crc: 0, blake3: None }).err().unwrap().kind(), ErrorKind::UploadMismatch);
        assert_eq!(job_state(&l, |j| j.pending), MAX_JOB_PENDING_BLOCKS - MAX_PENDING_BLOCKS);
        l.admit(&t, 1, 1).unwrap().written();
    }

    #[test]
    fn upload_targets_are_capped_per_job() {
        let l = leases();
        let up = upload(&l, Target::Video { run: 0, index: 0 });
        for index in 0..MAX_JOB_TARGETS as u32 {
            l.admit(&target_lease(&up, Target::Video { run: 0, index }), 0, 1).unwrap().written();
        }
        let next = target_lease(&up, Target::Video { run: 0, index: MAX_JOB_TARGETS as u32 });
        assert_eq!(l.admit(&next, 0, 1).err().unwrap().kind(), ErrorKind::UploadQuota);
        let side = target_lease(&up, Target::Side { run: 0 });
        assert_eq!(l.seal(&side, &UploadFinish { size: 0, crc: 0, blake3: None }).err().unwrap().kind(), ErrorKind::UploadQuota);
        assert_eq!(job_state(&l, |j| j.targets.len()), MAX_JOB_TARGETS);
        // Targets that already have state still finish.
        l.commit(l.seal(&up, &UploadFinish { size: 1, crc: 0, blake3: None }).unwrap(), || Ok(())).unwrap().standing().unwrap();
    }

    /// A finish for a target that was sent nothing keeps no state and seals
    /// only an empty side stream; an empty video segment never seals.
    #[test]
    fn a_finish_without_blocks_seals_only_an_empty_side_stream() {
        let l = leases();
        let up = upload(&l, Target::Video { run: 0, index: 7 });
        assert_eq!(l.seal(&up, &UploadFinish { size: 10, crc: 0, blake3: None }).err().unwrap().kind(), ErrorKind::UploadMismatch);
        assert_eq!(l.seal(&up, &UploadFinish { size: 0, crc: 0, blake3: None }).err().unwrap().kind(), ErrorKind::UploadMismatch);
        let side = upload(&l, Target::Side { run: 0 });
        assert_eq!(l.seal(&side, &UploadFinish { size: 10, crc: 0, blake3: None }).err().unwrap().kind(), ErrorKind::UploadMismatch);
        assert_eq!(job_state(&l, |j| j.targets.len()), 0, "refused finishes keep no state");
        // A refused finish did not fail the target: blocks still go in.
        l.admit(&up, 0, 10).unwrap().written();
        l.commit(l.seal(&up, &UploadFinish { size: 10, crc: 0, blake3: None }).unwrap(), || Ok(())).unwrap().standing().unwrap();
        l.commit(l.seal(&side, &UploadFinish { size: 0, crc: 0, blake3: None }).unwrap(), || Ok(())).unwrap().standing().unwrap();
        assert_eq!(l.seal(&side, &UploadFinish { size: 0, crc: 0, blake3: None }).err().unwrap().kind(), ErrorKind::UploadCommitted, "committed once");
    }

    /// The rename does not run once the lease is gone.
    #[test]
    fn a_commit_rechecks_the_lease() {
        let l = leases();
        let up = upload(&l, Target::Side { run: 0 });
        l.admit(&up, 0, 5).unwrap().written();
        let sealed = l.seal(&up, &UploadFinish { size: 5, crc: 0, blake3: None }).unwrap();
        l.end(W, "job-1");
        let mut ran = false;
        let r = l.commit(sealed, || {
            ran = true;
            Ok(())
        });
        assert_eq!(r.unwrap_err().kind(), ErrorKind::LeaseUnknown);
        assert!(!ran);
    }

    /// Bounds a wait that a correct run never reaches.
    const BOUND: Duration = Duration::from_secs(60);

    /// Run `work`, whose argument stands at a gate, and `meanwhile` while it
    /// stands there. The gate gives up after [`BOUND`], so a `meanwhile` that
    /// is held up by it fails the work instead of hanging the test.
    fn at_the_gate<T: Send>(work: impl FnOnce(&dyn Fn() -> Result<(), LinkError>) -> T + Send, meanwhile: impl FnOnce()) -> T {
        use std::sync::mpsc::channel;
        let ((reached, at_gate), (open, opened)) = (channel(), channel::<()>());
        std::thread::scope(move |s| {
            // Dropped here when `meanwhile` panics, which opens the gate.
            let open = open;
            let work = s.spawn(move || {
                work(&|| {
                    reached.send(()).unwrap();
                    opened.recv_timeout(BOUND).map_err(|_| LinkError::new(ErrorKind::Io, "the gate stayed shut"))
                })
            });
            at_gate.recv_timeout(BOUND).expect("the gate is reached");
            meanwhile();
            open.send(()).expect("the work still stands at the gate");
            work.join().unwrap()
        })
    }

    fn refused<T>(r: Result<T, LinkError>) -> ErrorKind {
        r.err().expect("refused").kind()
    }

    const FIN: UploadFinish = UploadFinish { size: 5, crc: 0, blake3: None };

    /// The side stream of job-1's first run, five bytes of it received.
    fn five_bytes(l: &Leases) -> UploadLease {
        let up = upload(l, Target::Side { run: 0 });
        l.admit(&up, 0, 5).unwrap().written();
        up
    }

    /// A rename that takes long holds up neither another worker nor another
    /// upload of its own, and its own finish and blocks are refused.
    #[test]
    fn a_slow_commit_holds_up_only_its_own_upload() {
        let l = leases();
        let up = five_bytes(&l);
        let sealed = l.seal(&up, &FIN).unwrap();
        let committed = at_the_gate(
            |gate| l.commit(sealed, || gate().map(|()| "placed")),
            || {
                let b = "worker-b";
                l.grant(b, JobGrant { job: "job-2".into(), handle: "src-2".into(), size: 10, output_budget: 100 });
                assert!(l.allow_run(b, "job-2", 0));
                l.authorize(b, Route::Read { handle: "src-2".into(), offset: 0, length: 10 }).unwrap();
                let Authorized::Report { pass } = l.authorize(b, Route::Report { job: "job-2".into(), run: 0 }).unwrap() else { panic!() };
                assert!(l.current(&pass));
                let finish = Route::UploadFinish { job: "job-2".into(), target: up.target };
                let Authorized::UploadFinish { upload: other } = l.authorize(b, finish).unwrap() else { panic!() };
                l.admit(&other, 0, 5).unwrap().written();
                l.commit(l.seal(&other, &FIN).unwrap(), || Ok(())).unwrap().standing().unwrap();

                l.admit(&target_lease(&up, Target::Video { run: 0, index: 0 }), 0, 5).unwrap().written();
                assert_eq!(refused(l.seal(&up, &FIN)), ErrorKind::Busy);
                assert_eq!(refused(l.seal(&up, &UploadFinish { size: 6, ..FIN })), ErrorKind::UploadMismatch);
                assert_eq!(refused(l.admit(&up, 5, 1)), ErrorKind::UploadMismatch);
            },
        );
        assert_eq!(committed.unwrap(), Commit::Stands("placed"));
        assert_eq!(refused(l.seal(&up, &FIN)), ErrorKind::UploadCommitted);
    }

    /// A lease that ends or is replaced while the rename runs commits
    /// nothing, says so, and leaves the newer lease's upload alone.
    #[test]
    fn a_lease_that_ends_during_the_commit_is_reported() {
        let again = |l: &Leases| {
            l.grant(W, JobGrant { job: "job-1".into(), handle: "src-1".into(), size: 1000, output_budget: 64 << 20 });
            assert!(l.allow_run(W, "job-1", 0));
        };
        let end = |l: &Leases| l.end(W, "job-1");
        let end_worker = |l: &Leases| l.end_worker(W);
        let ended_and_granted = |l: &Leases| {
            l.end(W, "job-1");
            again(l);
            // The new lease's upload of the same target is under way.
            let up = upload(l, Target::Side { run: 0 });
            l.admit(&up, 0, 3).unwrap().written();
        };
        let replaced = |l: &Leases| l.grant(W, JobGrant { job: "job-1".into(), handle: "src-2".into(), size: 1000, output_budget: 64 << 20 });
        let cases: [(&str, &dyn Fn(&Leases), Option<u64>); 4] =
            [("ended", &end, None), ("worker ended", &end_worker, None), ("granted anew", &ended_and_granted, Some(3)), ("replaced", &replaced, Some(0))];
        for (name, meanwhile, bytes) in cases {
            for fails in [false, true] {
                let l = leases();
                let sealed = l.seal(&five_bytes(&l), &FIN).unwrap();
                let up = sealed.upload().clone();
                let rename = |gate: &dyn Fn() -> Result<(), LinkError>| {
                    gate()?;
                    if fails { Err(LinkError::new(ErrorKind::StoreFull, "rename")) } else { Ok("placed") }
                };
                let committed = at_the_gate(|gate| l.commit(sealed, || rename(gate)), || meanwhile(&l));
                match committed {
                    Ok(c) => assert_eq!((c, fails), (Commit::LeaseEnded("placed"), false), "{name}"),
                    Err(e) => assert_eq!((e.kind(), fails), (ErrorKind::StoreFull, true), "{name}"),
                }
                assert_eq!(refused(l.seal(&up, &FIN)), ErrorKind::LeaseUnknown, "{name}");
                assert_eq!(l.upload_counts(W, "job-1").map(|c| c.bytes), bytes, "{name}");
                if bytes == Some(3) {
                    let up = upload(&l, up.target);
                    l.admit(&up, 3, 2).unwrap().written();
                    assert_eq!(l.commit(l.seal(&up, &FIN).unwrap(), || Ok(())).unwrap(), Commit::Stands(()), "{name}");
                }
            }
        }
        assert_eq!(refused(Commit::LeaseEnded(()).standing()), ErrorKind::LeaseUnknown);
    }

    /// A worker that reconnects is granted its job again unchanged, and one
    /// that goes on is given another run: the commit stands.
    #[test]
    fn the_same_grant_during_a_commit_keeps_it() {
        let l = leases();
        let up = five_bytes(&l);
        let sealed = l.seal(&up, &FIN).unwrap();
        let committed = at_the_gate(
            |gate| l.commit(sealed, gate),
            || {
                l.grant(W, JobGrant { job: "job-1".into(), handle: "src-1".into(), size: 1000, output_budget: 64 << 20 });
                assert!(l.allow_run(W, "job-1", 0));
                assert!(l.allow_run(W, "job-1", 1));
                assert_eq!(refused(l.seal(&upload(&l, up.target), &FIN)), ErrorKind::Busy);
            },
        );
        assert_eq!(committed.unwrap(), Commit::Stands(()));
        assert_eq!(refused(l.seal(&upload(&l, up.target), &FIN)), ErrorKind::UploadCommitted);
    }

    fn panics<T>(f: impl FnOnce() -> T) {
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err());
    }

    /// A rename that fails or panics fails its target, and the leases go on.
    #[test]
    fn a_commit_that_fails_or_panics_fails_the_target() {
        for panicking in [false, true] {
            let l = leases();
            let up = five_bytes(&l);
            let sealed = l.seal(&up, &FIN).unwrap();
            if panicking {
                panics(|| l.commit(sealed, || -> Result<(), _> { panic!("rename") }));
            } else {
                assert_eq!(refused(l.commit(sealed, || Err::<(), _>(LinkError::new(ErrorKind::StoreFull, "rename")))), ErrorKind::StoreFull);
            }
            assert!(!l.state.is_poisoned());
            assert_eq!(job_state(&l, |j| j.targets[&up.target].phase), Phase::Failed);
            assert_eq!(refused(l.seal(&up, &FIN)), ErrorKind::UploadMismatch);
            l.admit(&target_lease(&up, Target::Video { run: 0, index: 0 }), 0, 5).unwrap().written();
        }
    }

    /// The same for a file sent in chunks, whose chunks outlive a finish that
    /// did not go through.
    #[test]
    fn a_chunked_file_is_closed_while_it_is_accepted() {
        let data = [7u8; 5];
        let mut optical = crate::checkin::tests::optical();
        optical.resume_reads = true;
        let read = optical_spec(r#"{"kind":"disc_read","disc_read":{"readers":["free_mkv"],"files":[{"path":"BDMV/STREAM/00001.m2ts","length":5}]}}"#);
        let target = Target::Disc { run: 0, index: 0 };
        let l = Leases::default();
        let lease = || {
            l.grant(W, JobGrant { job: "read".into(), handle: String::new(), size: 0, output_budget: 5 });
            assert!(l.allow_resumed_read(W, "read", 0, &read, &optical, &disc_ffmpeg()));
            let Authorized::FinishChunks { upload } = l.authorize(W, Route::UploadFinish { job: "read".into(), target }).unwrap() else { panic!() };
            let Authorized::UploadChunk { file, .. } =
                l.authorize(W, Route::UploadChunk { job: "read".into(), target, size: FileSize::Known(5), index: 0 }).unwrap()
            else {
                panic!()
            };
            (upload, file)
        };
        let mut map = ChunkMap::new(5).unwrap();
        map.set(0, crate::chunks::chunk_hash(5, 0, &data));
        struct Held<F>(ChunkMap, F);
        impl<F: FnOnce() -> Result<(), LinkError>> HeldFile for Held<F> {
            fn map(&self) -> Result<Option<ChunkMap>, LinkError> {
                Ok(Some(self.0.clone()))
            }
            fn accept(self, _whole: &ChunkMap) -> Result<(), LinkError> {
                (self.1)()
            }
        }
        let fin = UploadFinish { size: 5, crc: 0, blake3: Some(crate::blake3_digest(&data)) };
        let accept = |up: &UploadLease, rename: &dyn Fn() -> Result<(), LinkError>| l.accept_chunks(up, &fin, || Ok(Held(map.clone(), rename)));

        let (up, file) = lease();
        let writer = l.admit_chunk(&file, 0, 5).unwrap();
        drop(writer);
        // The lease ends while the file is accepted: the finish is refused,
        // and the next lease's accepts the file again.
        let ended = at_the_gate(|gate| accept(&up, gate), || l.end(W, "read"));
        assert_eq!(refused(ended), ErrorKind::LeaseUnknown);

        let (up, file) = lease();
        assert_eq!(refused(accept(&up, &|| Err(LinkError::new(ErrorKind::StoreFull, "rename")))), ErrorKind::StoreFull);
        drop(l.admit_chunk(&file, 0, 5).unwrap());
        panics(|| accept(&up, &|| panic!("rename")));
        drop(l.admit_chunk(&file, 0, 5).unwrap());
        let accepted = at_the_gate(
            |gate| accept(&up, gate),
            || {
                assert_eq!(refused(l.admit_chunk(&file, 0, 5)), ErrorKind::Busy);
                assert_eq!(refused(accept(&up, &|| panic!("accepted twice"))), ErrorKind::Busy);
                // Granted again as it was, the read is as closed.
                let (up, file) = lease();
                assert_eq!(refused(l.admit_chunk(&file, 0, 5)), ErrorKind::Busy);
                assert_eq!(refused(accept(&up, &|| panic!("accepted twice"))), ErrorKind::Busy);
            },
        );
        accepted.unwrap();
        assert_eq!(refused(accept(&up, &|| panic!("accepted twice"))), ErrorKind::UploadCommitted);
        assert_eq!(refused(l.admit_chunk(&file, 0, 5)), ErrorKind::UploadCommitted);
    }

    /// A lease that allows it takes a chunk of a file it accepted, which
    /// opens the file again and takes another finish; a plain one does not.
    #[test]
    fn a_menu_first_read_opens_its_own_accepted_file_again() {
        let mut optical = crate::checkin::tests::optical();
        optical.resume_reads = true;
        let read = optical_spec(r#"{"kind":"disc_read","disc_read":{"readers":["free_mkv"],"files":[{"path":"BDMV/STREAM/00001.m2ts","length":5}]}}"#);
        let target = Target::Disc { run: 0, index: 0 };
        let l = Leases::default();
        l.grant(W, JobGrant { job: "read".into(), handle: String::new(), size: 0, output_budget: 5 });
        assert!(l.allow_menu_first_read(W, "read", 0, &read, &optical, &disc_ffmpeg()));
        assert!(l.allow_menu_first_read(W, "read", 0, &read, &optical, &disc_ffmpeg()), "the same grant again");
        assert!(!l.allow_resumed_read(W, "read", 0, &read, &optical, &disc_ffmpeg()), "another grant of the run");
        let Authorized::FinishChunks { upload } = l.authorize(W, Route::UploadFinish { job: "read".into(), target }).unwrap() else { panic!() };
        let Authorized::UploadChunk { file, .. } =
            l.authorize(W, Route::UploadChunk { job: "read".into(), target, size: FileSize::Known(5), index: 0 }).unwrap()
        else {
            panic!()
        };
        struct Held(ChunkMap);
        impl HeldFile for Held {
            fn map(&self) -> Result<Option<ChunkMap>, LinkError> {
                Ok(Some(self.0.clone()))
            }
            fn accept(self, _whole: &ChunkMap) -> Result<(), LinkError> {
                Ok(())
            }
        }
        let accept = |held: &[u8], finish: &[u8]| {
            let mut map = ChunkMap::new(5).unwrap();
            map.set(0, crate::chunks::chunk_hash(5, 0, held));
            let fin = UploadFinish { size: 5, crc: 0, blake3: Some(crate::blake3_digest(finish)) };
            l.accept_chunks(&upload, &fin, || Ok(Held(map)))
        };
        drop(l.admit_chunk(&file, 0, 5).unwrap());
        accept(b"early", b"early").unwrap();
        let again = l.admit_chunk(&file, 0, 5).unwrap();
        again.stands().unwrap();
        assert_eq!(refused(accept(b"final", b"final")), ErrorKind::Busy, "while the chunk is written");
        drop(again);
        assert_eq!(refused(accept(b"final", b"early")), ErrorKind::UploadMismatch, "the finish of what was there before");
        accept(b"final", b"final").unwrap();
    }

    /// A menu fetch opens the pages' target and no file of a read. Only a
    /// worker that announced the fetch and draws menus is granted it.
    #[test]
    fn a_menu_fetch_is_granted_apart_from_a_read() {
        let mut optical = crate::checkin::tests::optical();
        let fetch = optical_spec(r#"{"kind":"disc_menu_clips"}"#);
        let l = Leases::default();
        l.grant(W, JobGrant { job: "menu".into(), handle: String::new(), size: 0, output_budget: crate::menu_pages::MAX_MENU_PAGES_BYTES });
        assert!(!l.allow_menu_clips(W, "menu", 0, &fetch, &optical, &disc_ffmpeg()));
        optical.menu_clips = true;
        assert!(!l.allow_menu_clips(W, "menu", 0, &fetch, &optical, &disc_ffmpeg()), "it could send nothing");
        optical.menu_pages = true;
        assert!(!l.allow_menu_clips(W, "menu", 0, &optical_spec(r#"{"kind":"disc_navigation"}"#), &optical, &disc_ffmpeg()));
        assert!(!l.allow_menu_clips(W, "menu", 0, &fetch, &optical, &Ffmpeg::missing(crate::checkin::FfmpegSource::Bundled)));
        assert!(l.allow_menu_clips(W, "menu", 0, &fetch, &optical, &disc_ffmpeg()));
        let block = |target| l.authorize(W, Route::UploadBlock { job: "menu".into(), target, offset: 0 });
        assert!(block(Target::MenuPages { run: 0 }).is_ok());
        for target in [Target::Disc { run: 0, index: 0 }, Target::Navigation { run: 0 }, Target::MenuPages { run: 1 }] {
            assert_eq!(refused(block(target)), ErrorKind::LeaseUnknown);
        }
    }

    /// Early previews are taken, and given room, only with a menu fetch of a
    /// worker that announced them.
    #[test]
    fn early_previews_are_granted_with_the_menu_fetch_alone() {
        use crate::early_previews::{MAX_FRAME_BYTES, MAX_PREVIEWS_BYTES};
        let mut without = crate::checkin::tests::optical();
        (without.menu_clips, without.menu_pages) = (true, true);
        let mut with = without.clone();
        with.early_previews = true;
        assert_eq!(output_budget(&with), output_budget(&without) + MAX_PREVIEWS_BYTES);
        let fetch = optical_spec(r#"{"kind":"disc_menu_clips"}"#);
        let read = optical_spec(r#"{"kind":"disc_read","disc_read":{"readers":["free_mkv"],"files":[{"path":"BDMV/STREAM/00001.m2ts","length":5}]}}"#);
        let l = Leases::new(UploadLimits { window: MAX_OUTPUT_BYTES, ..UploadLimits::default() });
        let grant = |job: &str, output_budget| l.grant(W, JobGrant { job: job.into(), handle: String::new(), size: 0, output_budget });
        let still = |job: &str, run, index| l.authorize(W, Route::UploadFinish { job: job.into(), target: Target::EarlyPreview { run, index } });
        grant("older", output_budget(&with));
        assert!(!l.allow_menu_clips(W, "older", 0, &fetch, &without, &disc_ffmpeg()), "more room than it can use");
        grant("older", output_budget(&without));
        assert!(l.allow_menu_clips(W, "older", 0, &fetch, &without, &disc_ffmpeg()));
        assert_eq!(refused(still("older", 0, 0)), ErrorKind::LeaseUnknown);
        grant("menu", output_budget(&with));
        assert!(l.allow_menu_clips(W, "menu", 0, &fetch, &with, &disc_ffmpeg()));
        assert!(l.authorize(W, Route::UploadFinish { job: "menu".into(), target: Target::MenuPages { run: 0 } }).is_ok());
        assert_eq!(refused(still("menu", 1, 0)), ErrorKind::LeaseUnknown);
        let Authorized::UploadFinish { upload } = still("menu", 0, 179).unwrap() else { panic!() };
        assert_eq!(refused(l.admit(&upload, MAX_FRAME_BYTES, 1)), ErrorKind::UploadQuota);
        l.admit(&upload, MAX_FRAME_BYTES - 1, 1).unwrap().written();
        grant("read", 5 + menu_pages_room(&with));
        assert!(l.allow_disc_read(W, "read", 0, &read, &with, &disc_ffmpeg()));
        assert_eq!(refused(still("read", 0, 0)), ErrorKind::LeaseUnknown);
    }

    /// A disc's finished menu is taken, and given room, only from a worker
    /// that draws menus: from a menu fetch, a disc read and a title read.
    #[test]
    fn menu_pages_are_granted_with_the_fetch_and_the_reads() {
        let mut without = crate::checkin::tests::optical();
        without.menu_clips = true;
        without.readers[1].title_read = true;
        let mut with = without.clone();
        with.menu_pages = true;
        assert_eq!((output_budget(&without), output_budget(&with)), (0, crate::menu_pages::MAX_MENU_PAGES_BYTES));
        let fetch = optical_spec(r#"{"kind":"disc_menu_clips"}"#);
        let read = optical_spec(r#"{"kind":"disc_read","disc_read":{"readers":["free_mkv"],"files":[{"path":"BDMV/STREAM/00001.m2ts","length":5}]}}"#);
        let titles = optical_spec(r#"{"kind":"disc_title_read","title_read":{"titles":[{"source":{"kind":"clip","number":23},"clips":[23],"max_bytes":5}]}}"#);
        type Allow = fn(&Leases, &str, &str, u32, &PassSpec, &crate::checkin::Optical, &Ffmpeg) -> bool;
        let passes: [(&str, &PassSpec, u64, Allow); 3] =
            [("clips", &fetch, 0, Leases::allow_menu_clips), ("read", &read, 5, Leases::allow_disc_read), ("titles", &titles, 5, Leases::allow_title_pass)];
        let ffmpeg = disc_ffmpeg();
        let l = Leases::default();
        let grant = |job: &str, output_budget| l.grant(W, JobGrant { job: job.into(), handle: String::new(), size: 0, output_budget });
        let block = |job: &str, run| l.authorize(W, Route::UploadBlock { job: job.into(), target: Target::MenuPages { run }, offset: 0 });
        for (job, spec, files, allow) in passes {
            let raised = files + menu_pages_room(&with);
            grant(job, files);
            assert_eq!(allow(&l, W, job, 0, spec, &without, &ffmpeg), files > 0, "{job}: a fetch brings only pages");
            assert_eq!(refused(block(job, 0)), ErrorKind::LeaseUnknown, "{job}");
            grant(job, raised);
            assert!(!allow(&l, W, job, 0, spec, &without, &ffmpeg), "{job}: more room than its files need");
            assert!(allow(&l, W, job, 0, spec, &with, &ffmpeg), "{job}");
            assert!(block(job, 0).is_ok(), "{job}");
            assert_eq!(refused(block(job, 1)), ErrorKind::LeaseUnknown, "{job}");
        }
        grant("read", 5);
        assert!(!l.allow_disc_read(W, "read", 0, &read, &with, &disc_ffmpeg()), "no room for the pages");
    }

    /// The menu pages of a read whose files go up in chunks go up in blocks,
    /// and take none of the files' room.
    #[test]
    fn menu_pages_of_a_resumed_read_go_up_in_blocks() {
        use crate::menu_pages::MAX_MENU_PAGES_BYTES;
        let mut optical = crate::checkin::tests::optical();
        (optical.resume_reads, optical.menu_pages) = (true, true);
        let size = 2 * MAX_MENU_PAGES_BYTES;
        let read = optical_spec(&format!(
            r#"{{"kind":"disc_read","disc_read":{{"readers":["free_mkv"],"files":[{{"path":"BDMV/STREAM/00001.m2ts","length":{size}}}]}}}}"#
        ));
        // A window past the frame, so that only the frame's bound refuses.
        let l = Leases::new(UploadLimits { window: MAX_OUTPUT_BYTES, ..UploadLimits::default() });
        l.grant(W, JobGrant { job: "read".into(), handle: String::new(), size: 0, output_budget: size + menu_pages_room(&optical) });
        assert!(l.allow_resumed_read(W, "read", 0, &read, &optical, &disc_ffmpeg()));
        let target = Target::MenuPages { run: 0 };
        let chunk = Route::UploadChunk { job: "read".into(), target, size: FileSize::Known(5), index: 0 };
        assert_eq!(refused(l.authorize(W, chunk)), ErrorKind::LeaseUnknown);
        assert!(l.authorize(W, Route::UploadBlock { job: "read".into(), target, offset: 0 }).is_ok());
        let Authorized::UploadFinish { upload } = l.authorize(W, Route::UploadFinish { job: "read".into(), target }).unwrap() else { panic!() };
        assert_eq!(refused(l.admit(&upload, MAX_MENU_PAGES_BYTES, 1)), ErrorKind::UploadQuota);
        l.admit(&upload, 0, 5).unwrap().written();
        let sealed = l.seal(&upload, &UploadFinish { size: 5, crc: 0, blake3: None }).unwrap();
        l.commit(sealed, || Ok(())).unwrap().standing().unwrap();
        // The file of the read is still sent in chunks.
        let file = Target::Disc { run: 0, index: 0 };
        assert!(l.authorize(W, Route::UploadChunk { job: "read".into(), target: file, size: FileSize::Known(size), index: 0 }).is_ok());
        assert_eq!(refused(l.authorize(W, Route::UploadBlock { job: "read".into(), target: file, offset: 0 })), ErrorKind::LeaseUnknown);
    }

    struct OneWorker;

    impl ServerPolicy for OneWorker {
        fn lookup(&self, _: &str) -> crate::handshake::WorkerRecord {
            crate::handshake::WorkerRecord::Unknown
        }
        fn enrol(&self, _: &str, _: &[u8], _: &str) -> Result<(), ErrorKind> {
            Ok(())
        }
    }

    /// Answers every request with more than the transport holds.
    struct LargeAnswers;

    impl Handler for LargeAnswers {
        fn request(self: Arc<Self>, _: Arc<Accepted>, _: http::Request<h2::RecvStream>, mut respond: h2::server::SendResponse<Bytes>) -> BoxFuture {
            Box::pin(async move {
                let mut tx = respond.send_response(http::Response::new(()), false).unwrap();
                let _ = crate::body::send_all(&mut tx, vec![1u8; 1 << 20].into(), true).await;
            })
        }
    }

    /// Under an open link HTTP/2 only says that its transport failed: the
    /// carrier's end keeps the code. Something between the two ends turns a
    /// message into text.
    #[tokio::test]
    async fn a_fault_of_the_carrier_under_an_open_link_keeps_its_code() {
        use crate::carrier::{Carrier, config};
        use crate::handshake::{ClientHello, CorePin, client_handshake};
        use crate::version::{Distribution, HelloFacts, Platform, Semver};
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::WebSocketStream;
        use tokio_tungstenite::tungstenite::{Message, protocol::Role};

        let socket = |io, role| WebSocketStream::from_raw_socket(io, role, Some(config()));
        let (worker_io, near) = tokio::io::duplex(64 * 1024);
        let (far, core_io) = tokio::io::duplex(64 * 1024);
        let (worker_io, mut near) = (Carrier::new(socket(worker_io, Role::Client).await), socket(near, Role::Server).await);
        let (mut far, core_io) = (socket(far, Role::Client).await, Carrier::new(socket(core_io, Role::Server).await));
        let (core_end, worker_end) = (core_io.end(), worker_io.end());
        let (cut, mut told) = tokio::sync::oneshot::channel::<()>();
        let between = async move {
            loop {
                tokio::select! {
                    _ = &mut told => break,
                    Some(Ok(m)) = near.next() => far.send(m).await.unwrap(),
                    Some(Ok(m)) = far.next() => near.send(m).await.unwrap(),
                }
            }
            let _ = far.send(Message::text("not the link")).await;
            let _ = near.send(Message::Close(None)).await;
        };

        let (me, worker) = (Identity::generate(), Identity::generate());
        let limits = ServeLimits::default();
        let pin = CorePin::Key(me.public().to_vec());
        let facts = HelloFacts { worker_version: Semver::this_build(), platform: Platform::this_build(), distribution: Distribution::Standalone };
        let served = Door::new(limits).admit().expect("room").serve(core_io, "a worker", &me, &OneWorker, Arc::new(LargeAnswers));
        let dialled = async {
            let hello = ClientHello { token: Some("t"), name: "w", facts: &facts };
            let link = client_handshake(worker_io, &worker, &pin, hello, limits.handshake).await.unwrap();
            let (mut send, mut conn) = h2_client_builder().handshake::<_, Bytes>(link.stream).await.unwrap();
            let (answer, _) = send.send_request(http::Request::post("https://core/x").body(()).unwrap(), true).unwrap();
            tokio::select! {
                r = answer => assert_eq!(r.unwrap().status(), 200),
                r = &mut conn => panic!("the connection ended: {r:?}"),
            }
            cut.send(()).unwrap();
            let _ = conn.await;
        };
        let all = async { tokio::join!(served, dialled, between) };
        let (served, ..) = tokio::time::timeout(Duration::from_secs(60), all).await.expect("both ends let go");
        served.expect("the link had opened");
        assert_eq!(core_end.fault().map(LinkError::code), Some("LINK_PROTOCOL"));
        assert!(worker_end.fault().is_none() && worker_end.get().is_some(), "closed: {worker_end:?}");
    }

    /// Before the link is open the error itself says it.
    #[tokio::test]
    async fn a_carrier_that_fails_in_the_handshake_ends_it_with_its_code() {
        use crate::carrier::{Carrier, config};
        use futures_util::SinkExt;
        use tokio_tungstenite::WebSocketStream;
        use tokio_tungstenite::tungstenite::{Message, protocol::Role};
        for (sent, kind) in [(Message::text("hello"), ErrorKind::Protocol), (Message::Close(None), ErrorKind::Io)] {
            let (a, b) = tokio::io::duplex(64 * 1024);
            let mut worker = WebSocketStream::from_raw_socket(a, Role::Client, Some(config())).await;
            let core = Carrier::new(WebSocketStream::from_raw_socket(b, Role::Server, Some(config())).await);
            worker.send(Message::Binary(Bytes::from_static(&[0, 0]))).await.unwrap();
            worker.send(sent).await.unwrap();
            let e = serve_one(core, "a worker", &Identity::generate(), &OneWorker, ServeLimits::default(), Arc::new(LargeAnswers)).await.unwrap_err();
            assert_eq!(e.kind(), kind, "{e}");
        }
    }

    #[test]
    fn a_door_says_busy_and_then_nothing_until_a_place_is_free() {
        let door = Door::new(ServeLimits { connections: 1, busy_answers: 1, ..ServeLimits::default() });
        let first = door.admit().expect("room");
        assert!(matches!(first.place, Place::Served { .. }));
        let second = door.admit().expect("a busy answer");
        assert!(matches!(second.place, Place::Busy(_)));
        assert!(door.admit().is_none());
        drop(first);
        assert!(matches!(door.admit().expect("room again").place, Place::Served { .. }));
    }

    /// A small report whose body never ends is refused in the end, though
    /// the connection stays alive and bytes keep coming.
    #[tokio::test(start_paused = true)]
    async fn a_report_whose_body_never_ends_is_refused() {
        use crate::version::{Distribution, HelloFacts, Platform, ProtocolRange, Semver};
        struct Nothing;
        impl Handler for Nothing {
            fn request(self: Arc<Self>, _: Arc<Accepted>, _: http::Request<h2::RecvStream>, _: h2::server::SendResponse<Bytes>) -> BoxFuture {
                Box::pin(async {})
            }
        }
        let who = Accepted {
            worker_id: W.into(),
            name: "w".into(),
            enrolled_now: false,
            protocol: 1,
            worker_range: ProtocolRange { current: 1, min: 1 },
            facts: HelloFacts { worker_version: Semver::this_build(), platform: Platform::this_build(), distribution: Distribution::Standalone },
        };
        for authorized in [Authorized::Park { job: "job-1".into() }, Authorized::Metrics] {
            let (worker_io, core_io) = tokio::io::duplex(64 * 1024);
            let sends = async {
                let (mut send, conn) = h2::client::handshake(worker_io).await.unwrap();
                let (_answer, mut tx) = send.send_request(http::Request::post("https://core/x").body(()).unwrap(), false).unwrap();
                let trickle = async {
                    loop {
                        tx.send_data(Bytes::from_static(b" "), false).unwrap();
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                };
                tokio::join!(conn, trickle).0.unwrap();
            };
            let takes = async {
                let mut conn = h2::server::handshake(core_io).await.unwrap();
                let (request, _respond) = conn.accept().await.unwrap().unwrap();
                let mut body = request.into_body();
                tokio::select! {
                    taken = take_worker_report(&Nothing, &who, &authorized, &mut body) => taken,
                    _ = conn.accept() => panic!("the connection ended"),
                }
            };
            let taken = tokio::select! {
                taken = tokio::time::timeout(WORKER_REPORT_WITHIN * 10, takes) => taken.expect("the read is given up"),
                () = sends => panic!("the connection ended"),
            };
            assert_eq!(taken.unwrap().unwrap_err().kind(), ErrorKind::Timeout, "{authorized:?}");
        }
    }

    /// A worker that stops reading, its connection still open, is let go
    /// once its ping goes unanswered, though the goodbye never leaves.
    #[tokio::test(start_paused = true)]
    async fn a_worker_that_stops_reading_does_not_hold_its_connection() {
        use crate::handshake::{ClientHello, CorePin, client_handshake};
        use crate::version::{Distribution, HelloFacts, Platform, Semver};
        let (worker_io, core_io) = tokio::io::duplex(64 * 1024);
        let (me, worker) = (Identity::generate(), Identity::generate());
        let limits = ServeLimits::default();
        let pin = CorePin::Key(me.public().to_vec());
        let facts = HelloFacts { worker_version: Semver::this_build(), platform: Platform::this_build(), distribution: Distribution::Standalone };
        let served = serve_one(core_io, "a worker", &me, &OneWorker, limits, Arc::new(LargeAnswers));
        let dialled = async {
            let hello = ClientHello { token: Some("t"), name: "w", facts: &facts };
            let link = client_handshake(worker_io, &worker, &pin, hello, limits.handshake).await.unwrap();
            let (mut send, mut conn) = h2_client_builder().handshake::<_, Bytes>(link.stream).await.unwrap();
            let (answer, _) = send.send_request(http::Request::post("https://core/x").body(()).unwrap(), true).unwrap();
            tokio::select! {
                r = answer => assert_eq!(r.unwrap().status(), 200),
                r = &mut conn => panic!("the connection ended: {r:?}"),
            }
            // Open, and never polled again.
            (send, conn)
        };
        let both = async { tokio::join!(served, dialled) };
        let bound = limits.ping_every + limits.ping_timeout * 3;
        let (served, _open) = tokio::time::timeout(bound, both).await.expect("the connection is let go");
        served.unwrap();
    }
}
