//! The worker: dials the core, keeps one connection, holds one job per resource,
//! serves the job's source to its own ffmpeg over the loopback, and uploads
//! what ffmpeg writes as it is written.
//!
//! What goes where on the link:
//! - check-in (`POST /v1/checkin`): at every connect and whenever a fact in
//!   it changes (after a recheck). Static facts: versions, platform,
//!   distribution, runtime, system, ffmpeg and what it lists (codecs,
//!   formats, filters, build), hardware probes and devices, settings.
//! - heartbeat (`POST /v1/heartbeat`, every `Intervals::heartbeat`): the
//!   [`Status`] only (uptime, free memory, scratch space, spill bytes, ages
//!   of the last write test and probes, job state, health). Gathering it
//!   reads counters and asks the OS for free space and memory; it writes
//!   nothing.
//! - log batches (`POST /v1/log`): from the ring, every
//!   `Intervals::log_batch` while records wait.
//! - park reports (`POST /v1/park/<job>`): at every connect, until the core
//!   acknowledged each one ([`state::JobLedger`]).
//! - metrics snapshots (`POST /v1/metrics`): at every connect and then every
//!   [`crate::client::METRICS_EVERY`].
//!
//! A job and its pass outlive the connection they came on: what a pass
//! reads and uploads goes on whichever link is up ([`Links`]), waits while
//! none is, and is sent again where the core's answer was lost. The pass's
//! stall bound ends a pass that cannot go on.
//!
//! Each pass runs as its own task ([`panicguard`]): a panic in it ends that
//! pass only. The worker reports it, drops the job's cache and route (a
//! later push builds them again), and counts it against the job; at
//! [`state::PARK_STRIKES`] failures in a row the job is parked for the
//! operator and the worker takes the next job.

use crate::LockExt;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use bytes::{Bytes, BytesMut};
use scryer_transcode_command::compare::{COMPARE_ENCODE_FILE, COMPARE_SOURCE_FILE};
use scryer_transcode_command::menu_text::PictureText;
use scryer_transcode_command::trial::TRIAL_WALL_SECONDS;
use scryer_transcode_command::{Codecs, Dialect, Filters, Input, LogLevel, PREVIEW_CLIP_FILE, PassKind, TrialEnd, TrialSpec, still_file};
use scryer_transcode_link::Identity;
use scryer_transcode_link::api::{MAX_JSON_BODY, MAX_SOURCE_BYTES, Route, Target, UNIT, UPLOAD_BLOCK};
use scryer_transcode_link::attachments::Scanned;
use scryer_transcode_link::carrier;
use scryer_transcode_link::checkin::{
    self, CheckIn, FFMPEG_FLOOR, Ffmpeg, HealthInputs, Heartbeat, JobState, Listing, Problem, ProblemCode, ScratchConfig, ScratchStatus, Status, StatusSeq,
    WriteFailure, WriteTest,
};
use scryer_transcode_link::chunks::Resume;
use scryer_transcode_link::control::RefusalCode;
use scryer_transcode_link::crc64;
use scryer_transcode_link::enrol::{CoreAddress, CoreCertificate, Enrolment, Scheme, WebAddress};
use scryer_transcode_link::error::{ErrorKind, LinkError};
use scryer_transcode_link::handshake::{ClientHello, ClockReading, CorePin, client_handshake};
use scryer_transcode_link::kept::KeptSource;
use scryer_transcode_link::kept_title::{KeptTitle, TitleUse};
use scryer_transcode_link::log::{Level, RateGate};
use scryer_transcode_link::mapped::{MappedFault, MappedSource};
use scryer_transcode_link::menu_pages::DiscLanguage;
use scryer_transcode_link::messages::{
    CrcAnswer, CrcQuery, DriveSource, EjectRefusal, FfmpegIdentity, JobRefusal, Notice, PROGRESS_NOTICE_EVERY_SECS, PassEnd, PassReport, PassSpec,
    PrefetchUnit, Push, PushReader, Ran, SourceMode, SourceUse, TRIAL_CANCELLED, TRIAL_WORKER_BUSY, TRIAL_WORKER_UNABLE, encode_notice,
};
use scryer_transcode_link::park::ParkReason;
use scryer_transcode_link::pass::{Activity, Around, Ended, PassWatch, end_of};
use scryer_transcode_link::version::{HelloFacts, Platform, ProtocolRange, Semver};
use scryer_transcode_optical::Inventory;
use scryer_transcode_optical::reader::leftover::Recorded;
use scryer_transcode_run::process::{self, StartError};
use scryer_transcode_run::segments::{SegmentSite, SegmentWatch, dir_bytes, watch_segments};
use scryer_transcode_run::stderr::{LineCut, read_log};
use scryer_transcode_run::supervise::{Supervision, Work, supervise_within};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio_util::sync::CancellationToken;

/// A failure the worker's exit code names (see
/// [`scryer_transcode_link::exit`]). It is the context of the error it
/// wraps, so the cause stays in the message and the kind is found with
/// `downcast_ref`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartFailure {
    StateUnusable,
    ScratchUnusable,
    ScratchLocked,
    /// No enrolment is saved and none was given.
    NotEnrolled,
    /// The core refused this worker, and dialling again changes nothing.
    Refused,
    /// The core is not the one this worker is enrolled with.
    CoreNotTrusted,
}

impl StartFailure {
    /// The exit code for it.
    pub fn exit_code(self) -> u8 {
        use scryer_transcode_link::exit::ExitReason;
        match self {
            Self::StateUnusable => ExitReason::StateUnusable,
            Self::ScratchUnusable => ExitReason::ScratchUnusable,
            Self::ScratchLocked => ExitReason::ScratchLocked,
            Self::NotEnrolled => ExitReason::NotEnrolled,
            Self::Refused => ExitReason::Refused,
            Self::CoreNotTrusted => ExitReason::CoreNotTrusted,
        }
        .code()
    }

    /// `e`, marked with how it ends the worker when the link says dialling
    /// again changes nothing.
    fn mark_final(e: anyhow::Error) -> anyhow::Error {
        match e.downcast_ref::<LinkError>().map(LinkError::kind).filter(|k| k.is_final()) {
            Some(k) if k.is_refusal_code() => e.context(Self::Refused),
            Some(_) => e.context(Self::CoreNotTrusted),
            None => e,
        }
    }

    /// The exit code for an error that ended the worker.
    pub fn exit_code_of(e: &anyhow::Error) -> u8 {
        e.downcast_ref::<Self>().map_or(scryer_transcode_link::exit::FAILURE, |f| f.exit_code())
    }
}

impl std::fmt::Display for StartFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::StateUnusable => "state folder",
            Self::ScratchUnusable => "scratch folder",
            Self::ScratchLocked => "the scratch folder is in use by another worker process",
            Self::NotEnrolled => "not enrolled: give the enrolment string from the core",
            Self::Refused => "the core refused this worker",
            Self::CoreNotTrusted => "the core is not the one this worker is enrolled with",
        })
    }
}

impl std::error::Error for StartFailure {}

use crate::cache::{CacheBounds, DEFAULT_SLICE_UNITS, JobCache, SPILL_ROOT, SourceRead, SpillListing, list_spill, source_size_ok, spill_key, unit_runs};
use crate::client::{Block, Link, Links, METRICS_EVERY};
use crate::config::WorkerConfig;
use crate::config_error::Flag;
use crate::dial;
use crate::fsx::{check_owned_dir, check_private_dir, private_dir, work_dir, write_private};
use crate::guard::{self, PassContext};
use crate::logging::Logger;
use crate::loopback::Loopback;
use crate::mapped;
use crate::metrics::m;
use crate::panicguard::{self, Outcome, PanicInfo};
use crate::probe::{self, Probed};
use crate::state::{self, JobLedger};
use crate::sysinfo;
use control::{Phase, Presents};
use early_previews::MenuAsked;
use kept_source::KeptRead;
use kept_title::{SideOutput, TitleWork};
use reading::Reading;

/// Most bytes of ffmpeg's standard error kept for a failed pass's report.
pub const STDERR_KEEP: usize = scryer_transcode_run::stderr::STDERR_KEEP;
/// Longest ffmpeg standard-error line before it is cut.
const STDERR_LINE: usize = 4096;

/// Logged once, when that choice is saved.
const ANY_CERTIFICATE: &str = "any certificate is taken from Scryer's web address until this worker enrols again";
/// ffmpeg standard-error bytes forwarded as records per pass; the rest is
/// counted, and the tail still goes up when the pass fails.
pub const FFMPEG_LOG_PER_PASS: u64 = 16 << 20;
/// Lines of the kept tail sent as warnings when a pass fails.
pub const FAILURE_TAIL_LINES: usize = 40;
/// How long the side uploader holds a short block before sending it, and
/// the most a received byte waits.
const SIDE_FLUSH: Duration = Duration::from_millis(500);
const SIDE_MAX_AGE: Duration = Duration::from_secs(1);
/// How often the segment list, the run folder's size and the scratch's free
/// space are looked at while ffmpeg runs (ffmpeg says nothing when it closes
/// a segment); once more at once when it exits.
const SEGMENT_POLL: Duration = Duration::from_millis(250);
/// Pushes waiting for the job queue. Far more than a core ever sends at once.
const JOB_QUEUE: usize = 1024;
/// Bytes of pushes, as they came, waiting for the job queue or being taken
/// by it: eight jobs with the largest prefetch the link carries (64 MiB),
/// where a core sends one job at a time and other pushes are a few KB.
const JOB_QUEUE_BYTES: usize = 512 << 20;
/// Pass tasks at once, those waiting to get their report through included.
/// A job runs one pass at a time, so this many are of passes that ended.
const MOST_PASSES: usize = 64;
/// Answers to passes that did not start, on their way to the core at once.
const MOST_REFUSALS: usize = 256;
/// Largest answer to a request that carries no data back.
const SMALL_ANSWER: usize = 4096;
/// Notices waiting for the control stream.
const NOTICE_QUEUE: usize = 16;
/// Largest CRC answer: 16 MiB of JSON covers far more units than any source.
const MAX_CRC_ANSWER: usize = MAX_JSON_BODY;

mod ahead;
mod control;
mod early;
mod early_previews;
mod in_tree;
mod java_menu;
mod kept;
mod kept_source;
mod kept_title;
mod keys;
#[cfg(test)]
mod lifecycle_tests;
pub(crate) mod makemkv_key;
mod menu_pages;
mod menu_work;
mod optical;
mod ranges;
mod read;
mod reader_progress;
mod reading;
mod titles;
mod why;

struct Facts {
    optical: Option<checkin::Optical>,
    system: checkin::System,
    runtime: checkin::Runtime,
    probed: Probed,
    /// When the probes last ended; `None` until the first ends.
    probed_at: Option<Instant>,
    write_failure: Option<WriteFailure>,
    write_at: Instant,
}

const ENCODER: &str = "encoder";

/// The most jobs held at once: what a check-in can list.
const MOST_HELD: usize = scryer_transcode_link::checkin::MAX_DEVICES + 2;
/// Stills and preview clips: ffmpeg only, beside the encoder.
const PREVIEW: &str = "preview";

enum JobSource {
    File(Arc<JobCache>),
    /// Files kept of a disc read, through a cache like any other's.
    Kept {
        cache: Arc<JobCache>,
        read: Arc<KeptRead>,
        /// The title this worker makes of them, for a job that encodes one.
        title: Option<Arc<TitleWork>>,
    },
    Drive(DriveSource),
}

impl JobSource {
    fn cache(&self) -> Option<&Arc<JobCache>> {
        match self {
            Self::File(cache) | Self::Kept { cache, .. } => Some(cache),
            Self::Drive(_) => None,
        }
    }

    fn title(&self) -> Option<&Arc<TitleWork>> {
        match self {
            Self::Kept { title, .. } => title.as_ref(),
            Self::File(_) | Self::Drive(_) => None,
        }
    }
}

/// The report of a pass that ends so and has done nothing yet.
fn unfinished(end: PassEnd) -> PassReport {
    PassReport {
        end,
        detail: String::new(),
        exit_code: None,
        wall_ms: 0,
        peak_scratch_bytes: 0,
        cache: Default::default(),
        problems: vec![],
        guard: None,
        guard_filter: None,
        guard_stream: None,
        source: None,
        attachments: None,
        ran: None,
        fault: None,
        hashes_unverified: false,
        carried: None,
        fields: None,
        reader: None,
        tried: vec![],
        read_cause: None,
        navigation_fault: None,
        unreadable: vec![],
        title_scan: None,
        menu_text: None,
        titles: vec![],
        ranges: vec![],
        kept: None,
        accepted: vec![],
        menu_clips: None,
        menu_pages: None,
        title: None,
        phases: vec![],
        early_previews: None,
        evidence: None,
        last_status: Default::default(),
    }
}

struct HeldJob {
    job: String,
    source: JobSource,
    /// Cancelled when the job is dropped or the worker shuts down; a
    /// dropped connection does not end it.
    cancel: CancellationToken,
    /// Keep the run and resource reserved until even a lingering child ends.
    run: watch::Sender<Option<u32>>,
    /// A mapped read failed in a pass of this job: later passes read over
    /// the link.
    mapped_failed: AtomicBool,
    /// What the core is told of the reader of a disc read.
    reader: Arc<reader_progress::ReaderProgress>,
    /// The ffmpeg or other work of the pass that just ended, when it was
    /// stopped and did not end in time; the pass's end hands it to
    /// [`Worker::wait_out`].
    stuck: Mutex<Option<Stuck>>,
    /// The cancelled job this one replaced while a pass of it was still
    /// running: no pass of this one starts until that pass has ended.
    replaced: Option<Arc<HeldJob>>,
    side: SideOutput,
}

impl HeldJob {
    /// A pass of this job, or of the job it replaced, is still running.
    fn running(&self) -> bool {
        self.run.borrow().is_some() || self.replaced.as_ref().is_some_and(|old| old.run.borrow().is_some())
    }

    /// No pass of this job, nor of the job it replaced, is running any more.
    /// Waits only: dropping it changes nothing.
    async fn idle(&self) {
        // The senders live as long as the jobs held here: neither wait fails.
        let _ = self.run.subscribe().wait_for(Option::is_none).await;
        if let Some(old) = &self.replaced {
            let _ = old.run.subscribe().wait_for(Option::is_none).await;
        }
    }

    /// `work` was stopped and has not ended. Work of the same pass that
    /// lingers already still holds the job's resource too.
    fn linger(&self, work: Stuck) {
        let mut stuck = self.stuck.locked();
        *stuck = Some(match stuck.take() {
            Some(first) => first.and(work),
            None => work,
        });
    }
}

/// Work of a pass that was stopped and did not end within the stop bound.
struct Stuck {
    /// What it is, for the log: "ffmpeg (pid 12)", "the drive read".
    what: String,
    ended: std::pin::Pin<Box<dyn Future<Output = ()> + Send>>,
}

impl Stuck {
    fn ffmpeg(mut child: tokio::process::Child) -> Self {
        let what = format!("ffmpeg (pid {})", child.id().map_or_else(|| "unknown".into(), |p| p.to_string()));
        Self {
            what,
            ended: Box::pin(async move {
                let _ = child.wait().await;
            }),
        }
    }

    /// Both this work and `other`: ended when both have.
    fn and(self, other: Self) -> Self {
        Self {
            what: format!("{} and {}", self.what, other.what),
            ended: Box::pin(async move {
                self.ended.await;
                other.ended.await;
            }),
        }
    }
}

/// Both indexes change together under the held lock. A job id owns one
/// scratch directory and cannot be admitted on two resources.
#[derive(Default)]
struct HeldJobs {
    by_resource: BTreeMap<String, Arc<HeldJob>>,
    resource_of: HashMap<String, String>,
    /// The number of the last status gathered.
    last_status: StatusSeq,
}

impl HeldJobs {
    fn job(&self, job: &str) -> Option<Arc<HeldJob>> {
        self.by_resource.get(self.resource_of.get(job)?).cloned()
    }

    /// Move `h` from the key `from` to `to`. `false` when it is not held
    /// under `from`.
    fn rekey(&mut self, h: &Arc<HeldJob>, to: String, from: &str) -> bool {
        if !self.by_resource.get(from).is_some_and(|holder| Arc::ptr_eq(holder, h)) {
            return false;
        }
        self.by_resource.remove(from);
        self.resource_of.insert(h.job.clone(), to.clone());
        self.by_resource.insert(to, h.clone());
        true
    }

    /// The number of a new status and the jobs it shows: the encoder's and
    /// all of them.
    fn next_status(&mut self) -> (StatusSeq, JobState, Vec<JobState>) {
        self.last_status = self.last_status.next();
        let mut encoder = JobState::Idle;
        let mut jobs = Vec::with_capacity(self.by_resource.len());
        for (resource, h) in &self.by_resource {
            let state = JobState::Running { job: h.job.clone(), run: *h.run.borrow() };
            if resource == ENCODER {
                encoder = state.clone();
            }
            jobs.push(state);
        }
        (self.last_status, encoder, jobs)
    }
}

/// A pass whose ffmpeg did not end within the stop bound: a cancelled pass
/// stays cancelled; any other ends `PASS_STOP_TIMED_OUT`. The note goes
/// after the pass's own.
fn lingering_end(end: PassEnd, stop_wait: Duration) -> (PassEnd, String) {
    let end = if end == PassEnd::PassCancelled { end } else { PassEnd::PassStopTimedOut };
    (end, format!("ffmpeg did not end within {}s of being stopped; this resource stays busy until it has\n", stop_wait.as_secs()))
}

pub struct Worker {
    cfg: WorkerConfig,
    log: Logger,
    loopback: Arc<Loopback>,
    started: Instant,
    facts: Mutex<Facts>,
    inventory: Option<Inventory>,
    /// The key files Scryer handed, given to FreeMKV after the worker's own.
    handed_keys: scryer_transcode_optical::reader::freemkv::HandedKeys,
    /// The newest key file announcement, and the work under way for it.
    key_generation: AtomicU64,
    key_work: Mutex<keys::KeyWork>,
    /// The last set Scryer announced, what of it is held, and its retries.
    key_set: Mutex<Option<keys::KeySet>>,
    /// The names of the key files verified in this process.
    key_verified: Mutex<HashSet<String>>,
    /// The worker's MakeMKV home holding a key it wrote, or the registry
    /// that does, given to the MakeMKV reader.
    makemkv_keyed: scryer_transcode_optical::reader::makemkv::KeyHome,
    /// The key in the account's registry, where MakeMKV takes it from there.
    makemkv_registry: Option<Arc<makemkv_key::RegistryKey>>,
    /// The worker's own MakeMKV key: its configuration's, or the one given
    /// over the control channel.
    makemkv_own: Mutex<Option<scryer_transcode_link::keys::MakeMkvKey>>,
    /// Held while a key is given to MakeMKV or taken back: Scryer's and one
    /// from the control channel may come at the same time.
    makemkv_settling: tokio::sync::Mutex<()>,
    /// The MakeMKV key Scryer handed, while it is taken.
    makemkv_handed: Mutex<Option<scryer_transcode_link::keys::MakeMkvKey>>,
    /// The last MakeMKV key push not yet taken (`Some(None)` a
    /// withdrawal): one slot, the latest wins, so none is lost to a full
    /// job queue. The job queue takes it ([`Worker::makemkv_key_now`]).
    makemkv_pending: Mutex<Option<Option<scryer_transcode_link::keys::MakeMkvKey>>>,
    makemkv_key_now: Notify,
    refresh_drives: Notify,
    rev: AtomicU64,
    clock: Mutex<Option<ClockReading>>,
    /// Job caches by job id; they outlive a connection (spill included).
    caches: Mutex<HashMap<String, Arc<JobCache>>>,
    held: Mutex<HeldJobs>,
    /// Disc readers a previous process left running that could not be ended,
    /// by the [`spill_key`] of their job: its run folder is kept while they
    /// run.
    left_readers: Mutex<Vec<(String, Recorded)>>,
    /// A trial of Expert arguments is running.
    trialing: AtomicBool,
    /// The running trial: what stops it, and its task. An encoder job stops it.
    trial: Mutex<Option<RunningTrial>>,
    /// True while the encoder is held: rechecks wait for false.
    busy: watch::Sender<bool>,
    recheck_now: Notify,
    /// A recheck changed the check-in: the session sends it again.
    facts_changed: Notify,
    /// Framed notices for the control stream's request body, while a
    /// session is up.
    notices: reader_progress::NoticeQueue,
    /// The link that is up, for everything that outlives a connection.
    links: Arc<Links>,
    /// Disc reads kept until the core has them.
    kept: Arc<kept::KeptReads>,
    /// Passes under way and the jobs parked; saved in the state folder.
    ledger: Mutex<JobLedger>,
    /// Job, pass, cancel, retain and release pushes, in order, for the job
    /// queue: the control stream only reads and hands them on.
    queue: mpsc::Sender<Queued>,
    queue_rx: Mutex<Option<mpsc::Receiver<Queued>>>,
    /// Permits for [`JOB_QUEUE_BYTES`].
    queue_room: Arc<Semaphore>,
    /// Permits for [`MOST_REFUSALS`].
    refusals: Arc<Semaphore>,
    /// Pass tasks still running (their report included).
    passes: watch::Sender<usize>,
    /// What a program on this machine told the worker, and what it is told.
    control: control::Control,
    shutdown: CancellationToken,
    /// The spellings of the operator's scratch root; a mapped source inside
    /// it is never read.
    scratch_roots: Vec<PathBuf>,
    /// As its root was at the start ([`crate::fsx::WorkDir`]).
    scratch_group_writable: bool,
    _scratch_lock: std::fs::File,
}

/// A push for the job queue, and its share of [`JOB_QUEUE_BYTES`], given
/// back when the push has been taken.
struct Queued {
    push: Push,
    att: Bytes,
    _room: Option<OwnedSemaphorePermit>,
}

/// The folder under scratch that holds trial folders, one per trial, named
/// by [`spill_key`] of the trial's id.
const TRIAL_ROOT: &str = "trials";
/// The file a trial writes in its folder.
const TRIAL_OUTPUT: &str = "trial.mkv";

/// The most bytes each text of a refused trial keeps. JSON can spell a byte
/// in two (`\"`, `\\`), so the three texts of a refusal, like a log tail of
/// [`TRIAL_LOG_KEEP`](scryer_transcode_command::trial::TRIAL_LOG_KEEP),
/// stay well inside a notice.
const TRIAL_TEXT_KEEP: usize = 1024;

/// `end` with its text made fit for a notice: each line scrubbed and the
/// log cut to what a notice carries.
fn sendable(mut end: TrialEnd) -> TrialEnd {
    use scryer_transcode_command::trial::TRIAL_LOG_KEEP;
    use scryer_transcode_link::text::{cut, scrub, scrub_lines};
    let line = |t: &mut String| {
        scrub(t);
        cut(t, TRIAL_TEXT_KEEP);
    };
    match &mut end {
        TrialEnd::Failed { log_tail, .. } | TrialEnd::TimedOut { log_tail } => {
            scrub_lines(log_tail);
            *log_tail = scryer_transcode_run::stderr::tail_from_line(log_tail.as_bytes(), TRIAL_LOG_KEEP);
        }
        TrialEnd::Refused { detail, argument, accepted, .. } => {
            line(detail);
            argument.iter_mut().for_each(line);
            accepted.iter_mut().for_each(line);
        }
        TrialEnd::Passed { .. } | TrialEnd::Unknown => {}
    }
    end
}

/// Make a trial's own folder `dir` under the trial root. It must not exist
/// yet, so everything later found in it is the trial's.
fn new_trial_dir(dir: &Path) -> std::io::Result<()> {
    let root = dir.parent().ok_or_else(|| std::io::Error::other("a trial folder has a parent"))?;
    private_dir(root)?;
    check_owned_dir(root)?;
    std::fs::create_dir(dir)?;
    private_dir(dir)
}

/// Remove the folder of one trial, and nothing else: only when it and the
/// trial root are real folders of this user; links are never followed.
fn remove_trial_dir(dir: &Path) -> bool {
    let Some(root) = dir.parent() else { return false };
    if check_owned_dir(root).is_err() || check_owned_dir(dir).is_err() {
        return false;
    }
    std::fs::remove_dir_all(dir).is_ok()
}

fn rel_dir(scratch: &Path, job: &str) -> PathBuf {
    scratch.join("jobs").join(spill_key(job))
}

/// `name` is a [`spill_key`]: 12 lowercase hex digits.
fn is_job_key(name: &str) -> bool {
    name.len() == 12 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `name` is a run folder's, `run-` and the pass's number.
fn is_run_folder(name: &str) -> bool {
    name.strip_prefix("run-").is_some_and(|run| !run.is_empty() && run.bytes().all(|b| b.is_ascii_digit()))
}

/// Remove the spill folders in `root` of jobs not `listed`, by the job id
/// each names in its `id`. The worker makes a folder before it writes that,
/// so one without it goes too. Only inside a spill root that is private to
/// this user, and only real folders named exactly like a key. Returns how
/// many were removed.
fn remove_unlisted_spill(root: &Path, listed: &HashSet<String>) -> usize {
    if check_private_dir(root).is_err() {
        return 0;
    }
    let mut n = 0;
    for e in std::fs::read_dir(root).into_iter().flatten().flatten() {
        if !e.file_name().to_str().is_some_and(is_job_key) || !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let id = std::fs::read_to_string(e.path().join("id")).ok();
        if id.is_none_or(|id| !listed.contains(&id)) && std::fs::remove_dir_all(e.path()).is_ok() {
            n += 1;
        }
    }
    n
}

/// Remove the run folders `jobs/<key>` of jobs not in `keep` (keys of
/// [`spill_key`]). Only inside a `jobs` folder that is a real folder of
/// this user, and only entries that are themselves real folders of this
/// user named exactly like a key (12 lowercase hex digits); links are never
/// followed or removed. Returns how many were removed.
fn remove_unlisted_job_dirs(jobs: &Path, keep: &HashSet<String>) -> usize {
    if check_owned_dir(jobs).is_err() {
        return 0;
    }
    let mut n = 0;
    for e in std::fs::read_dir(jobs).into_iter().flatten().flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else { continue };
        if !is_job_key(name) || keep.contains(name) || check_owned_dir(&e.path()).is_err() {
            continue;
        }
        if std::fs::remove_dir_all(e.path()).is_ok() {
            n += 1;
        }
    }
    n
}

/// Remove the run folders a previous process of this worker left under
/// `jobs`, only real folders of this user with the names the worker gives
/// them (`<key>/run-<n>`), never through a link. A disc reader one recorded
/// as still running is ended first; one that cannot be ended keeps its run
/// folder, and is returned with its job's key so that its drive is refused
/// and the folder kept while it runs.
fn remove_run_folders(jobs: &Path, log: &Logger) -> Vec<(String, Recorded)> {
    use scryer_transcode_optical::reader::leftover::{Left, end_left_reader};
    let mut running = Vec::new();
    let Ok(rd) = check_owned_dir(jobs).and_then(|()| std::fs::read_dir(jobs)) else { return running };
    for job in rd.flatten() {
        let key = job.file_name();
        let Some(key) = key.to_str().filter(|key| is_job_key(key)) else { continue };
        if check_owned_dir(&job.path()).is_err() {
            continue;
        }
        for e in std::fs::read_dir(job.path()).into_iter().flatten().flatten() {
            if !(e.file_name().to_str().is_some_and(is_run_folder) && e.file_type().is_ok_and(|t| t.is_dir())) {
                continue;
            }
            match end_left_reader(&e.path()) {
                Left::Running(r) => {
                    log.warn(
                        "worker::optical",
                        format!("a disc reader left by the previous process (pid {}) could not be ended; its drive is unavailable while it runs", r.pid),
                    );
                    running.push((key.to_owned(), r));
                    continue;
                }
                Left::Ended(r) => log.warn("worker::optical", format!("ended a disc reader left running by the previous process (pid {})", r.pid)),
                Left::Gone | Left::None => {}
            }
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
    running
}

impl Worker {
    /// Lock the scratch. Nothing is sent and nothing is probed yet: a worker
    /// that dials probes before its first dial ([`Self::run`]); a worker
    /// whose stream is already open says hello first and probes beside the
    /// link ([`Self::run_on`]). The worker works in its own folder inside
    /// the operator's scratch root ([`work_dir`]); `cfg.scratch` is that
    /// folder from here on.
    pub async fn new(mut cfg: WorkerConfig, log: Logger, shutdown: CancellationToken) -> anyhow::Result<Arc<Self>> {
        let root = cfg.scratch.clone();
        let operator_root = root.clone();
        let work = tokio::task::spawn_blocking(move || work_dir(&root)).await?.context(StartFailure::ScratchUnusable)?;
        cfg.scratch = work.path;
        // Every spelling of the operator's scratch root, which holds the
        // worker's folder: a mapped source inside it is refused.
        let mut scratch_roots = Vec::new();
        if let Ok(abs) = std::path::absolute(&operator_root) {
            scratch_roots.push(abs);
        }
        if let Ok(canon) = std::fs::canonicalize(&operator_root) {
            if let Some(plain) = canon.to_str().and_then(|c| c.strip_prefix(r"\\?\")) {
                scratch_roots.push(PathBuf::from(plain));
            }
            scratch_roots.push(canon);
        }
        let lock =
            std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(cfg.scratch.join(".lock")).context(StartFailure::ScratchUnusable)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(StartFailure::ScratchLocked.into()),
            Err(std::fs::TryLockError::Error(e)) => return Err(anyhow::Error::new(e).context(StartFailure::ScratchUnusable)),
        }
        // Both spellings of the folder: the absolute path as configured, and
        // the canonical one (links resolved; `\\?\` form on Windows) that
        // the OS reports in some errors. ffmpeg itself is only given names
        // relative to its run folder.
        if let Ok(abs) = std::path::absolute(&cfg.scratch) {
            log.set_scratch_root(&abs.to_string_lossy());
        }
        if let Ok(canon) = std::fs::canonicalize(&cfg.scratch) {
            let c = canon.to_string_lossy().into_owned();
            if let Some(plain) = c.strip_prefix(r"\\?\") {
                log.add_scratch_root(plain);
            }
            log.add_scratch_root(&c);
        }
        if work.group_writable {
            log.warn(
                "worker::scratch",
                "the group of the scratch folder can write to it, so its members can replace the worker's files; it is used as it is. Take the group's write permission away, or set the sticky bit, to end this warning",
            );
        }
        // Run folders of a previous process of this worker; this process
        // holds the lock, so nothing uses them. Spill is kept for a job the
        // core gives back.
        let jobs = cfg.scratch.join("jobs");
        let sweep_log = log.clone();
        let left_readers = tokio::task::spawn_blocking(move || remove_run_folders(&jobs, &sweep_log)).await?;
        let scratch = cfg.scratch.clone();
        let kept = tokio::task::spawn_blocking(move || Arc::new(kept::KeptReads::load(&scratch))).await?;
        let loopback = Loopback::start(shutdown.clone(), log.clone()).await?;
        // A pass the ledger still marks as under way stopped with the
        // previous process: one failure of its job. A ledger that cannot be
        // read is started again, and says so.
        let mut ledger = JobLedger::load(&cfg.state).unwrap_or_else(|e| {
            log.error("worker::state", format!("the job ledger could not be read and starts empty: {e:#}"));
            JobLedger::default()
        });
        match ledger.recover(&cfg.state, crate::logging::now_ms()) {
            Ok(reports) => {
                for r in reports {
                    log.job(Level::Warn, "worker::job", &r.job, Some(r.run), format!("parked: {} ({})", r.reason.code(), r.error));
                }
            }
            Err(e) => log.warn("worker::state", format!("the job ledger could not be saved: {e:#}")),
        }
        m::parked_jobs().set((ledger.parked.len() + ledger.unlisted.len()) as i64);
        // A pause that cannot be read is kept: the worker says it is paused,
        // and a resume ends it.
        let paused = cfg.control.is_some()
            && state::load_paused(&cfg.state).unwrap_or_else(|e| {
                log.error("worker::control", format!("whether the worker is paused could not be read; it starts paused: {e:#}"));
                true
            });
        let (queue, queue_rx) = mpsc::channel(JOB_QUEUE);
        let now = Instant::now();
        let facts = Facts {
            optical: None,
            system: sysinfo::system(),
            runtime: sysinfo::runtime(cfg.launcher_image),
            probed: Probed::default(),
            probed_at: None,
            write_failure: None,
            write_at: now,
        };
        let handed_keys = scryer_transcode_optical::reader::freemkv::HandedKeys::default();
        let makemkv_registry = match cfg.optical.makemkv_key_place() {
            makemkv_key::KeyPlace::Registry(store) => Some(Arc::new(makemkv_key::RegistryKey::new(cfg.state.clone(), store))),
            makemkv_key::KeyPlace::Home | makemkv_key::KeyPlace::Nowhere => None,
        };
        let makemkv_keyed = match &makemkv_registry {
            Some(registry) => scryer_transcode_optical::reader::makemkv::KeyHome::in_registry(registry.clone()),
            None => scryer_transcode_optical::reader::makemkv::KeyHome::default(),
        };
        let inventory = optical::inventory(&cfg.optical, &handed_keys, &makemkv_keyed);
        let inventory = optical::where_wanted(cfg.optical.reading, inventory, &log).await;
        let me = Arc::new(Self {
            inventory,
            handed_keys,
            makemkv_keyed,
            makemkv_registry,
            makemkv_own: Mutex::new(cfg.optical.makemkv_key.clone()),
            makemkv_settling: tokio::sync::Mutex::default(),
            makemkv_handed: Mutex::new(None),
            makemkv_pending: Mutex::new(None),
            makemkv_key_now: Notify::new(),
            key_generation: AtomicU64::new(0),
            key_work: Mutex::default(),
            key_set: Mutex::new(None),
            key_verified: Mutex::default(),
            refresh_drives: Notify::new(),
            cfg,
            log,
            loopback,
            started: now,
            facts: Mutex::new(facts),
            rev: AtomicU64::new(1),
            clock: Mutex::new(None),
            caches: Mutex::new(HashMap::new()),
            held: Mutex::new(HeldJobs::default()),
            left_readers: Mutex::new(left_readers.clone()),
            trialing: AtomicBool::new(false),
            trial: Mutex::new(None),
            busy: watch::channel(false).0,
            recheck_now: Notify::new(),
            facts_changed: Notify::new(),
            notices: Arc::default(),
            links: Arc::new(Links::default()),
            kept,
            ledger: Mutex::new(ledger),
            queue,
            queue_rx: Mutex::new(Some(queue_rx)),
            queue_room: Arc::new(Semaphore::new(JOB_QUEUE_BYTES)),
            refusals: Arc::new(Semaphore::new(MOST_REFUSALS)),
            passes: watch::channel(0).0,
            control: control::Control::new(paused),
            shutdown,
            scratch_roots,
            scratch_group_writable: work.group_writable,
            _scratch_lock: lock,
        });
        match &me.inventory {
            Some(inv) => inv.hold_for_left_readers(left_readers.into_iter().map(|(_, reader)| reader).collect()),
            None => me.remove_key_files_while_off(),
        }
        me.settle_makemkv_key().await;
        Ok(me)
    }

    pub fn logger(&self) -> &Logger {
        &self.log
    }

    /// The scratch write test and the hardware probes. Bumps the check-in
    /// revision when a fact in it changed.
    pub async fn recheck(&self) {
        let scratch = self.cfg.scratch.clone();
        let write = tokio::task::spawn_blocking(move || sysinfo::write_test(&scratch))
            .await
            .unwrap_or(Err(WriteFailure { stage: checkin::WriteStage::Unknown, io: checkin::IoKind::Unknown }));
        let probed = probe::probe_all(&self.cfg.ffmpeg, self.cfg.ffmpeg_source, &self.cfg.scratch.join("probe")).await;
        let system = sysinfo::system();
        let now = Instant::now();
        let mut f = self.facts.locked();
        let first = f.probed_at.is_none();
        let changed = first || f.probed.ffmpeg != probed.ffmpeg || f.probed.hardware != probed.hardware || f.system != system;
        f.write_failure = write.err();
        f.write_at = now;
        f.probed = probed;
        f.probed_at = Some(now);
        f.system = system;
        drop(f);
        if let Err(w) = write {
            self.log.with(
                Level::Error,
                "worker::scratch",
                "the scratch write test failed",
                vec![("stage".into(), format!("{:?}", w.stage)), ("io".into(), format!("{:?}", w.io))],
            );
        }
        if changed {
            self.rev.fetch_add(1, Ordering::SeqCst);
            self.facts_changed.notify_one();
        }
        self.control.changed();
    }

    fn health_inputs(&self, free: Option<u64>) -> HealthInputs {
        let f = self.facts.locked();
        HealthInputs {
            ffmpeg_found: f.probed.ffmpeg.as_ref().is_some_and(|x| x.found),
            ffmpeg_release: f.probed.ffmpeg.as_ref().and_then(|x| x.release),
            software_encoders: f.probed.software_video,
            hardware_encoders: f.probed.hardware_video,
            hardware_only: self.cfg.hardware_only,
            write_failure: f.write_failure,
            free_bytes: free,
            floor_bytes: self.cfg.scratch_floor_bytes,
            scratch_group_writable: self.scratch_group_writable,
            clock: *self.clock.locked(),
            source_guard_failed: !self.loopback.guard_ok(),
            probing: f.probed_at.is_none(),
            paused: self.control.takes_no_job(),
        }
    }

    /// The changing facts. Reads counters and asks the OS (the volume and
    /// memory calls run off the async runtime: a scratch on a network share
    /// can stall); writes nothing.
    pub async fn status(&self) -> Status {
        let scratch = self.cfg.scratch.clone();
        let (space, memory) = tokio::task::spawn_blocking(move || (sysinfo::disk_space(&scratch), sysinfo::memory_available())).await.unwrap_or((None, None));
        let free = space.map(|s| s.1);
        if let Some((total, free)) = space {
            m::scratch_used_bytes().set(total.saturating_sub(free).min(i64::MAX as u64) as i64);
            m::scratch_free_bytes().set(free.min(i64::MAX as u64) as i64);
        }
        // Reads kept for later make way before a pass is refused or stopped
        // for lack of room, so their bytes are not missing.
        let usable = free.map(|f| f.saturating_add(self.kept.idle_bytes()));
        let health = checkin::assess(&self.health_inputs(usable));
        let f = self.facts.locked();
        let write_test = Some(WriteTest { age_s: f.write_at.elapsed().as_secs(), failure: f.write_failure });
        let probes_age_s = f.probed_at.map(|at| at.elapsed().as_secs());
        drop(f);
        let spill_bytes = self.caches.locked().values().map(|c| c.spill_bytes()).sum();
        let (seq, job, jobs) = self.held.locked().next_status();
        let (parked_jobs, parked_total) = {
            let l = self.ledger.locked();
            (l.parked_jobs(), l.parked_total)
        };
        Status {
            checkin_rev: self.rev.load(Ordering::SeqCst),
            seq,
            uptime_s: self.started.elapsed().as_secs(),
            memory_available_bytes: memory,
            scratch: ScratchStatus {
                total_bytes: space.map(|s| s.0),
                free_bytes: free,
                below_floor: usable.is_some_and(|f| f < self.cfg.scratch_floor_bytes),
                spill_bytes,
                kept_bytes: self.kept.bytes(),
                write_test,
            },
            probes_age_s,
            job,
            jobs,
            health: health.into_iter().take(checkin::MAX_PROBLEMS).collect(),
            parked_jobs,
            parked_total,
        }
    }

    /// Why this worker does not do disc and menu work now: it needs Scryer's
    /// own ffmpeg ([`Ffmpeg::does_disc_and_menu_work`]).
    fn disc_work_refusal(&self, f: &Facts) -> Option<JobRefusal> {
        match &f.probed.ffmpeg {
            None => Some(JobRefusal::ResourceUnavailable),
            Some(ffmpeg) if ffmpeg.does_disc_and_menu_work() => None,
            Some(_) => Some(JobRefusal::FfmpegBuild),
        }
    }

    pub async fn checkin(&self) -> CheckIn {
        let status = self.status().await;
        let f = self.facts.locked();
        let mut c = CheckIn {
            rev: status.checkin_rev,
            worker_name: self.cfg.name.clone(),
            worker_version: Semver::this_build(),
            protocol: ProtocolRange::OURS,
            distribution: self.cfg.distribution,
            runtime: f.runtime,
            system: f.system.clone(),
            ffmpeg: f.probed.ffmpeg.clone().unwrap_or_else(|| Ffmpeg::missing(self.cfg.ffmpeg_source)),
            hardware: f.probed.hardware.clone(),
            hardware_only: self.cfg.hardware_only,
            cache_ram_cap_bytes: self.cfg.cache_units as u64 * UNIT,
            scratch: ScratchConfig { label: self.cfg.scratch_label.clone(), floor_bytes: self.cfg.scratch_floor_bytes },
            status,
            pass_fields: scryer_transcode_command::fields::ALL.iter().map(|f| f.to_string()).collect(),
            trials: true,
            optical: self.drive_status(f.optical.clone()),
            optical_off: self.inventory.is_none(),
            key_files_held: self.key_files_held(),
        };
        c.scrub();
        c
    }

    /// Problems that stop this worker from running a pass of a job it holds.
    /// A pause is none: the jobs held go on.
    async fn blocking_problems(&self) -> Vec<Problem> {
        self.status().await.health.into_iter().filter(|p| p.code.blocks_jobs() && p.code != ProblemCode::Paused).collect()
    }

    /// Enrol if needed, then keep one connection to the core, redialling
    /// with backoff. Returns on shutdown, or with an error when the core
    /// made a decision redialling will not change.
    ///
    /// With a control channel neither that decision nor a missing enrolment
    /// ends it: it waits for an enrolment string from the channel. One that
    /// comes while a link is up ends that link's session first, and one the
    /// core does not take leaves the saved enrolment in use.
    pub async fn run(self: Arc<Self>) -> anyhow::Result<()> {
        // The stream opens only when the worker dials, after its probes: the
        // core's bound on the hello is never spent on them, and its first
        // check-in already says what the worker runs and which drives it
        // has.
        let controlled = self.cfg.control.is_some();
        self.control.enter(Phase::Probing);
        // Whoever stops the worker does not wait for its probes: dropped,
        // they stop the ffmpeg they run.
        tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => return Ok(()),
            _ = self.recheck() => {}
        }
        if let Some(inv) = &self.inventory {
            self.first_look(inv).await;
        }
        self.start_loops();
        // The key is on disk before the first dial: a Welcome lost after the
        // core burned the token is retried with the same key.
        let state::Saved { id, mut core, enrol_mac: saved_mac } = state::load_or_make(&self.cfg.state).context(StartFailure::StateUnusable)?;
        if let Some(core) = &mut core
            && self.cfg.core_certificate == CoreCertificate::Any
        {
            if state::take_any_certificate(&self.cfg.state).context(StartFailure::StateUnusable)? == state::CertificateChoice::Saved {
                self.log.info("worker::link", ANY_CERTIFICATE);
            }
            core.certificate = CoreCertificate::Any;
        }
        // A fixed start command can name the enrolment file on every start:
        // the string this worker enrolled with is recognised by its keyed
        // hash and ignored, and a different one is a new enrolment. A new
        // string replaces the saved enrolment only by enrolling: until it
        // does, the worker dials with it alone, and a refusal stops the
        // worker with the saved enrolment left as it was.
        let given = self.cfg.enrol.as_ref().map(|s| (s, state::enrol_mac(&id, s)));
        let mut pending = match (&core, given) {
            (None, None) if !controlled => return Err(StartFailure::NotEnrolled.into()),
            (_, None) => None,
            (Some(_), Some((_, mac))) if saved_mac.as_deref().is_none_or(|m| scryer_transcode_link::crypto::secret_eq(m.as_bytes(), mac.as_bytes())) => {
                self.log.info("worker::link", "already enrolled with this enrolment string: it is ignored");
                None
            }
            (_, Some((s, mac))) => {
                if core.is_some() {
                    self.log.info("worker::link", "a new enrolment string was given: enrolling again");
                }
                let e = Enrolment::parse(s).ok_or_else(|| anyhow!("malformed enrolment string"))?;
                Some(control::Given::new(e, self.cfg.core_certificate, mac, &self.log))
            }
        };
        let mut backoff = self.cfg.intervals.backoff_min;
        let mut attempt = 0u64;
        let mut dialled = false;
        loop {
            if self.shutdown.is_cancelled() {
                self.stopping().await;
                return Ok(());
            }
            if self.control.take_redial() {
                core = state::load(&self.cfg.state).context(StartFailure::StateUnusable)?.and_then(|s| s.core);
                (backoff, attempt) = (self.cfg.intervals.backoff_min, 0);
            }
            let asked = match self.control.take_enrolment() {
                None => None,
                Some((text, chosen)) => {
                    let Some(e) = Enrolment::parse(text.expose()) else {
                        self.control.answer_enrolment(Err(RefusalCode::EnrolmentMalformed.into()));
                        continue;
                    };
                    self.log.info("worker::link", "an enrolment string was given on this machine: enrolling");
                    (backoff, attempt) = (self.cfg.intervals.backoff_min, 0);
                    // The flag of this start holds for every core it enrols with.
                    let certificate = if chosen.is_trusted() { self.cfg.core_certificate } else { chosen };
                    Some(control::Given::new(e, certificate, state::enrol_mac(&id, text.expose()), &self.log))
                }
            };
            let is_asked = asked.is_some();
            let (addr, certificate, pin, presents) = match (asked, &pending, &core) {
                // Used for this one dial, and gone with it.
                (Some(given), ..) => given.into_dial(self.cfg.core.as_ref()),
                (None, Some(given), _) => given.clone().into_dial(self.cfg.core.as_ref()),
                (None, None, Some(c)) => (self.cfg.core.as_ref().unwrap_or(&c.address).clone(), c.certificate, CorePin::Key(c.public.clone()), Presents::Key),
                (None, None, None) if controlled => {
                    self.control.enter(Phase::NotEnrolled);
                    tokio::select! {
                        _ = self.control.enrolment_given() => {}
                        _ = self.shutdown.cancelled() => {}
                    }
                    continue;
                }
                (None, None, None) => return Err(StartFailure::NotEnrolled.into()),
            };
            if dialled {
                m::link_reconnects().inc();
            }
            dialled = true;
            attempt += 1;
            self.control.dialling(&addr);
            let r = self.dial(&addr, certificate, &id, &pin, presents).await;
            if let Err(e) = &r {
                self.control.link_failed(e);
            }
            if is_asked {
                if self.control.enrolment_unanswered() {
                    let refusal = control::enrolment_failed(&r);
                    self.log.with(
                        Level::Warn,
                        "worker::link",
                        "the enrolment string given on this machine did not enrol the worker",
                        vec![("code".into(), r.as_ref().err().map_or(ErrorKind::Io, control::kind_of).code().into())],
                    );
                    self.control.answer_enrolment(Err(refusal));
                    continue;
                }
                core = state::load(&self.cfg.state).context(StartFailure::StateUnusable)?.and_then(|s| s.core);
                pending = None;
            } else if let Some(given) = &pending
                && let Some(s) = state::load(&self.cfg.state).context(StartFailure::StateUnusable)?
                && s.core.is_some()
                && s.enrolled_with(&given.mac)
            {
                core = s.core;
                pending = None;
            }
            if self.shutdown.is_cancelled() {
                self.stopping().await;
                return Ok(());
            }
            let mut wait = backoff;
            match r {
                Ok(Some(up_for)) => {
                    // A connection that stayed up starts the backoff over; one
                    // that keeps dropping at once keeps growing it.
                    if up_for >= self.cfg.intervals.backoff_max {
                        backoff = self.cfg.intervals.backoff_min;
                        attempt = 0;
                    }
                    wait = backoff;
                    self.log.warn("worker::link", "the link to the core closed; redialling");
                }
                Ok(None) => {}
                Err(e) => {
                    let le = e.downcast_ref::<LinkError>().cloned();
                    let fields =
                        vec![("attempt".into(), attempt.to_string()), ("code".into(), le.as_ref().map_or(ErrorKind::Io.code(), LinkError::code).into())];
                    match le {
                        Some(le) if le.is_final() => {
                            self.log.with(Level::Error, "worker::link", format!("the core refused this worker: {}", le.detail()), fields);
                            let failed = StartFailure::mark_final(e);
                            if !controlled {
                                self.stopping().await;
                                return Err(failed);
                            }
                            // What another start would do with the string
                            // given at this one: nothing.
                            pending = None;
                            self.control.enter(Phase::Refused(StartFailure::exit_code_of(&failed)));
                            self.retain(Vec::new()).await;
                            tokio::select! {
                                _ = self.control.enrolment_given() => {}
                                _ = self.shutdown.cancelled() => {}
                            }
                            continue;
                        }
                        Some(le) if matches!(le.kind(), ErrorKind::ProtocolTooOld | ErrorKind::ProtocolTooNew) => {
                            wait = self.cfg.intervals.refused_retry;
                            self.log.with(
                                Level::Error,
                                "worker::link",
                                format!("the core does not speak this worker's link protocol: {}", le.detail()),
                                fields,
                            );
                        }
                        // A program that runs the worker has a way of its own.
                        Some(le) if le.kind() == ErrorKind::TlsCertificate && !controlled => {
                            let flag = Flag::CoreAnyCertificate.name();
                            self.log.with(
                                Level::Warn,
                                "worker::link",
                                format!("link down: this system does not trust the certificate of Scryer's web address; {flag} connects anyway: {e:#}"),
                                fields,
                            );
                        }
                        _ => self.log.with(Level::Warn, "worker::link", format!("link down: {e:#}"), fields),
                    }
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(jitter(wait)) => {}
                _ = self.shutdown.cancelled() => {
                    self.stopping().await;
                    return Ok(());
                }
                _ = self.control.dial_asked() => continue,
            }
            backoff = (backoff * 2).min(self.cfg.intervals.backoff_max);
        }
    }

    /// The rechecks, the job queue and the lapse of kept reads, started once.
    fn start_loops(self: &Arc<Self>) {
        let rechecks = self.clone();
        tokio::spawn(async move { rechecks.recheck_loop().await });
        if let Some(inv) = self.inventory.clone() {
            let worker = self.clone();
            tokio::spawn(async move { worker.watch_drives(inv).await });
        }
        let (kept, stop) = (self.kept.clone(), self.shutdown.clone());
        tokio::spawn(async move { kept.watch(stop).await });
        if let Some(rx) = self.queue_rx.locked().take() {
            let jobs = self.clone();
            tokio::spawn(async move { jobs.job_queue(rx).await });
        }
    }

    /// One link over a stream that is already open, for a worker the core
    /// started itself (over SSH, with the link on the worker's standard
    /// input and output). The core bounds the wait for the hello from the
    /// moment the stream opens, so the hello does not wait for the probes:
    /// they run beside the link, the first check-in says the worker is
    /// still probing ([`ProblemCode::Probing`]), it takes no pass or trial
    /// until they end, and a check-in with their result follows. No
    /// address, no enrolment string and no redial: the worker presents its
    /// key on every start and the core decides
    /// from it whether this is the worker it started before. `core` is the
    /// core's fingerprint, given on the command line. When the stream ends
    /// the worker stops: its passes end and nothing waits for another link.
    pub async fn run_on<S>(self: Arc<Self>, io: S, core: &str) -> anyhow::Result<()>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        self.start_loops();
        let id = state::load_or_make(&self.cfg.state).context(StartFailure::StateUnusable)?.id;
        let r = self.connect(io, &id, &CorePin::Fingerprint(core.to_string()), Presents::Started).await;
        self.shutdown.cancel();
        self.stopping().await;
        r.map(|_| ()).map_err(StartFailure::mark_final)
    }

    /// At shutdown with no connection up: let the passes end (each reports
    /// itself cancelled if a link comes up meanwhile).
    async fn stopping(&self) {
        let mut passes = self.passes.subscribe();
        let _ = tokio::time::timeout(self.cfg.timeouts.stopping, passes.wait_for(|n| *n == 0)).await;
    }

    /// The first recheck at once if none ran yet, then rechecks at the slow
    /// interval and on demand, only while the encoder is free.
    async fn recheck_loop(&self) {
        if self.facts.locked().probed_at.is_none() {
            tokio::select! {
                _ = self.recheck() => {}
                _ = self.shutdown.cancelled() => return,
            }
        }
        let mut busy = self.busy.subscribe();
        loop {
            tokio::select! {
                _ = tokio::time::sleep(self.cfg.intervals.recheck) => {}
                _ = self.recheck_now.notified() => {}
                _ = self.shutdown.cancelled() => return,
            }
            tokio::select! {
                _ = busy.wait_for(|b| !*b) => {}
                _ = self.shutdown.cancelled() => return,
            }
            tokio::select! {
                _ = self.recheck() => {}
                _ = self.shutdown.cancelled() => return,
            }
        }
    }

    /// One connection. `Ok(Some(up))` when a session ran, with how long the
    /// connection was up; `Ok(None)` when the dial ended at shutdown.
    async fn dial(
        self: &Arc<Self>,
        addr: &CoreAddress,
        certificate: CoreCertificate,
        id: &Identity,
        pin: &CorePin,
        presents: Presents,
    ) -> anyhow::Result<Option<Duration>> {
        let limit = self.cfg.timeouts.connect;
        match addr {
            CoreAddress::Tcp(a) => self.connect(dial::tcp(a.as_str(), limit).await?, id, pin, presents).await,
            CoreAddress::Web(a) => {
                let tcp = dial::tcp((a.host(), a.port()), limit).await?;
                match a.scheme() {
                    Scheme::Http => self.over_web(tcp, a, id, pin, presents).await,
                    Scheme::Https => self.over_web(dial::tls(tcp, a.host(), certificate, limit).await?, a, id, pin, presents).await,
                }
            }
        }
    }

    /// One connection inside a WebSocket at the core's web address, on `io`.
    /// What went wrong with the WebSocket itself is told with its own code.
    async fn over_web<S>(self: &Arc<Self>, io: S, to: &WebAddress, id: &Identity, pin: &CorePin, presents: Presents) -> anyhow::Result<Option<Duration>>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let carrier = dial::within(self.cfg.timeouts.connect, "the upgrade at the web address", carrier::open(io, to)).await?;
        let end = carrier.end();
        let r = self.connect(carrier, id, pin, presents).await;
        let Some(fault) = end.fault().filter(|f| f.kind() != ErrorKind::Io) else { return r };
        match r {
            // HTTP/2 only says that its transport failed.
            Err(e) if control::kind_of(&e) == ErrorKind::Io && e.downcast_ref::<StartFailure>().is_none() => Err(fault.clone().into()),
            r => {
                let fields = vec![("code".into(), fault.code().into())];
                self.log.with(Level::Warn, "worker::link", format!("the WebSocket failed: {}", fault.detail()), fields);
                r
            }
        }
    }

    /// The handshake and one session on `io`. An enrolment (the address and
    /// the enrolment string's hash) is saved once the core welcomed the
    /// worker, and its token dropped.
    async fn connect<S>(self: &Arc<Self>, io: S, id: &Identity, pin: &CorePin, presents: Presents) -> anyhow::Result<Option<Duration>>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let t = &self.cfg.timeouts;
        let facts = HelloFacts { worker_version: Semver::this_build(), platform: Platform::this_build(), distribution: self.cfg.distribution };
        let name = self.cfg.name.as_deref().unwrap_or("");
        let link = client_handshake(io, id, pin, ClientHello { token: presents.token(), name, facts: &facts }, t.handshake)
            .await
            .inspect_err(|_| m::handshake_failures().inc())?;
        *self.clock.locked() = Some(link.clock);
        self.control.linked(link.core_range);
        if let Some((address, certificate, mac)) = presents.spent() {
            let core = state::PinnedCore { public: link.core_public.clone(), address, certificate };
            state::save_core(&self.cfg.state, &core, &mac).context(StartFailure::StateUnusable)?;
            self.log.info("worker::link", format!("enrolled as worker {}", link.worker_id));
            if !certificate.is_trusted() {
                self.log.info("worker::link", ANY_CERTIFICATE);
            }
            self.control.answer_enrolment(Ok(()));
        } else {
            self.log.info("worker::link", format!("connected as worker {} (link protocol {})", link.worker_id, link.protocol));
        }
        // No server push, small header blocks: what the core can make this
        // side hold is its flow-control windows and one push frame.
        let (send, mut conn) = scryer_transcode_link::accept::h2_client_builder().handshake::<_, Bytes>(link.stream).await?;
        // Not a child of the shutdown token: at shutdown the session stays
        // up until the passes have reported and the logs have gone.
        let session = CancellationToken::new();
        let up = Instant::now();
        let mut pp = conn.ping_pong().expect("ping_pong taken once");
        let s = session.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = conn => {}
                _ = s.cancelled() => {}
            }
            s.cancel();
        });
        let s = session.clone();
        let (every, limit) = (t.ping_every, t.ping_timeout);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(every) => {}
                    _ = s.cancelled() => return,
                }
                if !matches!(tokio::time::timeout(limit, pp.ping(h2::Ping::opaque())).await, Ok(Ok(_))) {
                    s.cancel();
                    return;
                }
            }
        });
        let link = Link::with_request_timeout(send, t.request).ending_with(session.clone());
        let r = self.session(&link, &session).await;
        session.cancel();
        if self.shutdown.is_cancelled() {
            return Ok(None);
        }
        if let Err(e) = r {
            self.log.warn("worker::link", format!("session ended: {e:#}"));
        }
        Ok(Some(up.elapsed()))
    }

    async fn send_checkin(&self, link: &Link) -> anyhow::Result<()> {
        let body = self.checkin().await.encode()?;
        let a = link.post(&Route::CheckIn, body).await?;
        if a.status != 204 {
            bail!("check-in refused: {} {}", a.status, a.reason.unwrap_or_default());
        }
        Ok(())
    }

    async fn session(self: &Arc<Self>, link: &Link, session: &CancellationToken) -> anyhow::Result<()> {
        self.send_checkin(link).await?;
        let r = self.session_up(link, session).await;
        *self.notices.locked() = None;
        // Held jobs and their passes stay: what they send waits for the next
        // link, and the pass's stall bound ends a pass that cannot go on.
        self.links.set(None);
        self.control.changed();
        r
    }

    async fn session_up(self: &Arc<Self>, link: &Link, session: &CancellationToken) -> anyhow::Result<()> {
        self.links.set(Some(link.clone()));
        self.control.changed();
        self.retry_key_files();
        let me = self.clone();
        let (l, s) = (link.clone(), session.clone());
        tokio::spawn(async move { me.heartbeats(&l, &s).await });
        let logs_stop = session.child_token();
        let me = self.clone();
        let (l, s) = (link.clone(), logs_stop.clone());
        let logs = tokio::spawn(async move { me.send_logs(&l, &s).await });
        let me = self.clone();
        let (l, s) = (link.clone(), session.clone());
        tokio::spawn(async move {
            if let Err(e) = l.send_parks(&me.ledger, &me.cfg.state, &s).await
                && !s.is_cancelled()
            {
                me.log.warn("worker::job", format!("park reports not sent: {e:#}"));
            }
        });
        let (l, s) = (link.clone(), session.clone());
        tokio::spawn(async move { l.send_metrics(crate::metrics::global(), METRICS_EVERY, &s).await });

        let mut send = link.sender().ready().await?;
        let req = http::Request::builder().method("POST").uri(format!("https://core{}", Route::Control.path())).body(())?;
        let (resp, mut tx) = send.send_request(req, false)?;
        let resp = tokio::time::timeout(self.cfg.timeouts.request, resp).await.map_err(|_| anyhow!("control stream timed out"))??;
        if resp.status() != 200 {
            bail!("control stream refused: {}", resp.status());
        }
        // Notices go up the same stream. The queue is small and senders
        // never wait on it: a notice that does not fit is dropped, and the
        // log line beside it still says what happened.
        let (ntx, mut nrx) = mpsc::channel::<Bytes>(NOTICE_QUEUE);
        *self.notices.locked() = Some(ntx);
        self.tell_finished_readers();
        let s = session.clone();
        tokio::spawn(async move {
            loop {
                let frame = tokio::select! {
                    f = nrx.recv() => f,
                    _ = s.cancelled() => None,
                };
                let Some(frame) = frame else { return };
                if scryer_transcode_link::body::send_all(&mut tx, frame, false).await.is_err() {
                    return;
                }
            }
        });
        let mut body = resp.into_body();
        let mut reader = PushReader::default();
        loop {
            let chunk = tokio::select! {
                c = body.data() => c,
                _ = session.cancelled() => None,
                // The run loop dials with it once this session has ended.
                _ = self.control.enrolment_given() => return Ok(()),
                _ = self.shutdown.cancelled() => {
                    self.wind_down(link, &logs_stop, logs).await;
                    return Ok(());
                }
            };
            let Some(chunk) = chunk else { break };
            let chunk = chunk?;
            let _ = body.flow_control().release_capacity(chunk.len());
            reader.feed(&chunk);
            loop {
                let before = reader.buffered();
                let Some((push, att)) = reader.next_push()? else { break };
                self.on_push(push, att, before.saturating_sub(reader.buffered()));
            }
        }
        Err(anyhow!("control stream ended"))
    }

    /// The core may not have heard that the reader of a run under way ended:
    /// the link was down, or it is a core started since.
    fn tell_finished_readers(&self) {
        let held: Vec<_> = self.held.locked().by_resource.values().cloned().collect();
        for h in held {
            let run = *h.run.borrow();
            if let Some(run) = run {
                h.reader.tell_finished_again(run);
            }
        }
    }

    /// Shutdown with the link up: the passes end and report themselves
    /// cancelled, then the log records still waiting go up. Each step is
    /// bounded by the request timeout.
    async fn wind_down(&self, link: &Link, logs_stop: &CancellationToken, logs: tokio::task::JoinHandle<()>) {
        self.stopping().await;
        logs_stop.cancel();
        let _ = logs.await;
        let _ = tokio::time::timeout(self.cfg.timeouts.request, self.flush_logs(link)).await;
    }

    /// A heartbeat every interval, and the check-in again when a fact in it
    /// changed. A check-in the core did not take is sent again until it
    /// does, each time after a longer wait: a heartbeat does not carry what
    /// changed. The next session starts with one of its own.
    async fn heartbeats(&self, link: &Link, session: &CancellationToken) {
        let mut seq = 0u64;
        // When a check-in the core did not take is sent again.
        let mut owed: Option<tokio::time::Instant> = None;
        let mut backoff = self.cfg.intervals.backoff_min;
        let mut tick = tokio::time::interval(self.cfg.intervals.heartbeat);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        loop {
            let retry = async {
                match owed {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            // Each of these may be dropped before it is ready: a tick, a
            // change and a time that is due are found again.
            let resend = tokio::select! {
                _ = tick.tick() => false,
                _ = self.facts_changed.notified() => true,
                () = retry => true,
                _ = session.cancelled() => return,
            };
            let r = if resend {
                let r = self.send_checkin(link).await;
                (owed, backoff) = match &r {
                    Ok(()) => (None, self.cfg.intervals.backoff_min),
                    Err(_) => (Some(tokio::time::Instant::now() + jitter(backoff)), backoff.saturating_mul(2).min(self.cfg.intervals.backoff_max)),
                };
                r
            } else {
                seq += 1;
                let hb = Heartbeat { seq, status: self.status().await };
                match hb.encode() {
                    Ok(b) => {
                        let sent = Instant::now();
                        match link.post(&Route::Heartbeat, b).await {
                            Ok(a) if a.status == 204 => {
                                m::heartbeat_seconds().observe(sent.elapsed().as_secs_f64());
                                Ok(())
                            }
                            Ok(a) => Err(anyhow!("heartbeat refused: {} {}", a.status, a.reason.unwrap_or_default())),
                            Err(e) => Err(e),
                        }
                    }
                    Err(e) => Err(e.into()),
                }
            };
            if let Err(e) = r
                && !session.is_cancelled()
            {
                self.log.warn("worker::link", format!("{e:#}"));
            }
        }
    }

    /// Batches from the ring. Never waits on a job: records the gate does
    /// not admit, or the core refuses, are dropped and counted. A batch that
    /// did not get through is sent again while the session is up, each time
    /// after a longer wait; the ring keeps its records meanwhile.
    async fn send_logs(&self, link: &Link, session: &CancellationToken) {
        let mut gate = RateGate::default();
        loop {
            if self.log.pending() == 0 {
                tokio::select! {
                    _ = self.log.ready() => {}
                    _ = session.cancelled() => return,
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(self.cfg.intervals.log_batch) => {}
                _ = session.cancelled() => return,
            }
            loop {
                let batch = self.log.peek_batch();
                if batch.records.is_empty() {
                    break;
                }
                if gate.admit(Instant::now(), batch.records.len()).is_err() {
                    self.log.shed(&batch);
                    break;
                }
                let mut backoff = self.cfg.intervals.backoff_min;
                while !self.send_batch(link, &batch).await {
                    tokio::select! {
                        _ = tokio::time::sleep(jitter(backoff)) => {}
                        _ = session.cancelled() => return,
                    }
                    backoff = backoff.saturating_mul(2).min(self.cfg.intervals.backoff_max);
                }
            }
        }
    }

    /// Send one batch; false when the link is in trouble (the ring keeps
    /// the records).
    async fn send_batch(&self, link: &Link, batch: &scryer_transcode_link::log::Batch) -> bool {
        let body = match batch.encode() {
            Ok(b) => b,
            Err(_) => {
                self.log.shed(batch);
                return true;
            }
        };
        match link.post(&Route::Log, body).await {
            Ok(a) if a.status == 204 => self.log.sent(batch),
            // Refused for a bound: these records will not go.
            Ok(a) if (400..500).contains(&a.status) => self.log.shed(batch),
            _ => return false,
        }
        true
    }

    /// At shutdown: send what the ring holds, without the rate gate.
    async fn flush_logs(&self, link: &Link) {
        loop {
            let batch = self.log.peek_batch();
            if batch.records.is_empty() || !self.send_batch(link, &batch).await {
                return;
            }
        }
    }

    /// Tell the core at once that a pass did not run, rather than leaving it
    /// to wait for the pass's timeout.
    /// Report a pass that did not start: `PassNotHeld`, or `PassRefused`
    /// for a malformed push. With [`MOST_REFUSALS`] still on their way, the
    /// core is left to its timeout.
    fn not_started(&self, job: String, run: u32, end: PassEnd) {
        let report = unfinished(end);
        let Some(link) = self.links.current() else { return };
        let Ok(permit) = self.refusals.clone().try_acquire_owned() else {
            return self.log.job(Level::Warn, "worker::job", &job, Some(run), "too many refused passes wait to be reported; this one is not");
        };
        let stop = self.shutdown.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let route = Route::Report { job, run };
            tokio::select! {
                _ = link.post_json(&route, &report, SMALL_ANSWER) => {}
                _ = stop.cancelled() => {}
            }
        });
    }

    /// Queue a notice for the control stream. Never waits.
    fn notify(&self, n: Notice) {
        reader_progress::send_notice(&self.notices, &self.log, &n);
    }

    fn job_dir(&self, job: &str) -> PathBuf {
        rel_dir(&self.cfg.scratch, job)
    }

    fn spill_dir(&self, job: &str) -> PathBuf {
        self.cfg.scratch.join(SPILL_ROOT).join(spill_key(job))
    }

    fn update_busy(&self, held: &HeldJobs) {
        self.busy.send_replace(held.by_resource.contains_key(ENCODER));
        m::jobs_held().set(held.by_resource.len() as i64);
        self.control.changed();
    }

    fn release_resource(&self, h: &Arc<HeldJob>) {
        let mut held = self.held.locked();
        if held.job(&h.job).is_some_and(|current| Arc::ptr_eq(&current, h))
            && let Some(resource) = held.resource_of.remove(&h.job)
        {
            held.by_resource.remove(&resource);
            self.update_busy(&held);
            if matches!(h.source, JobSource::Drive(_)) {
                self.drives_changed();
            }
        }
    }

    /// Mark `h` as running its pass `run`: only while it is the job held,
    /// is not cancelled and runs none. One step under the lock the end of a
    /// job takes ([`Self::end_job`]).
    fn start_run(&self, h: &Arc<HeldJob>, run: u32) -> bool {
        let held = self.held.locked();
        let free = held.job(&h.job).is_some_and(|current| Arc::ptr_eq(&current, h)) && !h.cancel.is_cancelled() && !h.running();
        if free {
            h.run.send_replace(Some(run));
        }
        free
    }

    /// A cancel may have timed out waiting for this particular child: the
    /// job is released here then, and so is the one that replaced it.
    fn finish_run(&self, h: &Arc<HeldJob>) {
        h.run.send_replace(None);
        if h.cancel.is_cancelled() {
            self.release_resource(h);
        }
        let waited = |next: &Arc<HeldJob>| next.cancel.is_cancelled() && !next.running() && next.replaced.as_ref().is_some_and(|old| Arc::ptr_eq(old, h));
        let next = self.held.locked().job(&h.job).filter(waited);
        if let Some(next) = next {
            self.release_resource(&next);
        }
    }

    /// The keys of the jobs whose run folder a reader left by a previous
    /// process still writes into.
    async fn left_reader_jobs(&self) -> HashSet<String> {
        let left = self.left_readers.locked().clone();
        if left.is_empty() {
            return HashSet::new();
        }
        // Asks the system of each process.
        let looked = left.clone();
        let running = tokio::task::spawn_blocking(move || looked.into_iter().filter(|(_, reader)| reader.alive()).collect::<Vec<_>>()).await;
        // Not known to have ended: kept.
        let running = running.unwrap_or(left);
        let keys = running.iter().map(|(key, _)| key.clone()).collect();
        *self.left_readers.locked() = running;
        keys
    }

    /// Remove the folder of `job`'s runs, unless a reader left by a previous
    /// process still writes into it.
    async fn remove_job_dir(&self, job: &str) {
        if self.left_reader_jobs().await.contains(&spill_key(job)) {
            self.log.job(Level::Warn, "worker::job", job, None, "a disc reader left by the previous process still runs; the job's run folder is kept");
            return;
        }
        let _ = tokio::fs::remove_dir_all(self.job_dir(job)).await;
    }

    /// The control stream only reads: pushes that touch jobs, files or the
    /// network go to the job queue, in order. `len` is the length of the
    /// push as it came, which counts against [`JOB_QUEUE_BYTES`] until the
    /// push has been taken.
    fn on_push(&self, push: Push, att: Bytes, len: usize) {
        m::control_pushes(push_kind(&push)).inc();
        match push {
            Push::Recheck => {
                self.recheck_now.notify_one();
                self.refresh_drives.notify_one();
            }
            Push::LogLevel { level } => self.log.set_core_level(level),
            Push::Unknown => self.log.debug("worker::link", "a push this build does not know; ignored"),
            Push::MakeMkvKey { key } => self.hold_makemkv_key(key, &att),
            other => {
                let len = u32::try_from(len).unwrap_or(u32::MAX);
                let refused = match self.queue_room.clone().try_acquire_many_owned(len) {
                    Ok(room) => match self.queue.try_send(Queued { push: other, att, _room: Some(room) }) {
                        Ok(()) => return,
                        Err(mpsc::error::TrySendError::Full(q) | mpsc::error::TrySendError::Closed(q)) => q.push,
                    },
                    Err(_) => other,
                };
                self.log.error("worker::link", "the job queue is full; a push was dropped");
                self.refuse_push(refused, PassEnd::PassNotHeld, EjectRefusal::DriveBusy);
            }
        }
    }

    /// Answer a push that is not taken, where it has an answer; the refusal
    /// is logged by the caller.
    fn refuse_push(&self, push: Push, end: PassEnd, eject: EjectRefusal) {
        match push {
            Push::Job { job, .. } => self.notify(Notice::JobRefused { job, reason: JobRefusal::ResourceUnavailable, held: None }),
            Push::Pass { job, run, .. } => self.not_started(job, run, end),
            Push::Eject { request, .. } => self.notify(Notice::ejected(request, Err(eject))),
            Push::KeyFiles { .. }
            | Push::MakeMkvKey { .. }
            | Push::Cancel { .. }
            | Push::Retain { .. }
            | Push::Recheck
            | Push::LogLevel { .. }
            | Push::ReleaseParked { .. }
            | Push::ReleaseReads { .. }
            | Push::Trial { .. }
            | Push::CancelTrial { .. }
            | Push::Unknown => {}
        }
    }

    async fn job_queue(self: Arc<Self>, mut rx: mpsc::Receiver<Queued>) {
        loop {
            let next = tokio::select! {
                n = rx.recv() => n,
                _ = self.makemkv_key_now.notified() => {
                    self.take_pending_makemkv_key().await;
                    continue;
                }
                _ = self.shutdown.cancelled() => None,
            };
            let Some(Queued { push, att, _room }) = next else { return };
            // A key pushed before this push is taken before it runs.
            self.take_pending_makemkv_key().await;
            self.on_job_push(push, att).await;
        }
    }

    async fn on_job_push(self: &Arc<Self>, push: Push, att: Bytes) {
        if let Err(e) = scryer_transcode_link::messages::validate_push(&push, &att) {
            self.log.warn("worker::job", format!("a malformed push was refused: {e}"));
            return self.refuse_push(push, PassEnd::PassRefused, EjectRefusal::DriveNotFound);
        }
        match push {
            Push::Job { job, handle, size, prefetch, slice_units, resource, drive, kept, title } => {
                let supported = match drive.as_ref() {
                    None => match resource.as_deref().unwrap_or(ENCODER) {
                        ENCODER | PREVIEW => true,
                        _ => false,
                    },
                    Some(source) => {
                        handle.is_empty()
                            && size == 0
                            && prefetch.is_empty()
                            && att.is_empty()
                            && self.facts.locked().optical.as_ref().is_some_and(|o| o.drives.iter().any(|d| d.id == source.drive))
                    }
                };
                if !supported || !scryer_transcode_link::messages::valid_job_resource(resource.as_deref(), drive.as_ref()) {
                    return self.notify(Notice::JobRefused { job, reason: JobRefusal::ResourceUnavailable, held: None });
                }
                let resource = resource.as_deref().unwrap_or(ENCODER);
                if drive.is_some() || resource == PREVIEW {
                    let refusal = self.disc_work_refusal(&self.facts.locked());
                    if let Some(reason) = refusal {
                        return self.notify(Notice::JobRefused { job, reason, held: None });
                    }
                }
                self.take_job(resource, job, drive, kept.map(|kept| (kept, title.map(|t| *t))), handle, size, &prefetch, slice_units, &att).await;
            }
            Push::Eject { request, drive, generation } => {
                let result = self.eject(drive, generation).await;
                self.notify(Notice::ejected(request, result));
            }
            Push::Pass { job, run, spec, keep_from, mapped, resume, title, menu_language, early_previews } => {
                let held = self.held.locked().job(&job);
                let Some(h) = held.filter(|h| !h.cancel.is_cancelled()) else {
                    self.log.job(Level::Warn, "worker::job", &job, Some(run), "a pass for a job this worker does not hold");
                    return self.not_started(job, run, PassEnd::PassNotHeld);
                };
                if h.running() {
                    self.log.job(Level::Warn, "worker::job", &job, Some(run), "a pass while another pass of the job runs");
                    return self.not_started(job, run, PassEnd::PassNotHeld);
                }
                // Passes whose report has not got through still hold it.
                if *self.passes.borrow() >= MOST_PASSES {
                    self.log.job(Level::Warn, "worker::job", &job, Some(run), format!("a pass while {MOST_PASSES} others have not ended"));
                    return self.not_started(job, run, PassEnd::PassNotHeld);
                }
                // An earlier pass gave the drive up while it drew the menu.
                if !self.take_drive_back(&h) {
                    self.log.job(Level::Warn, "worker::job", &job, Some(run), "a pass for a drive another job has taken");
                    return self.not_started(job, run, PassEnd::PassNotHeld);
                }
                // The end of the job's last pass took it first.
                if !self.start_run(&h, run) {
                    self.log.job(Level::Warn, "worker::job", &job, Some(run), "a pass for a job this worker is done with");
                    return self.not_started(job, run, PassEnd::PassNotHeld);
                }
                if let Some(cache) = h.source.cache() {
                    cache.set_hold_byte(keep_from);
                }
                self.passes.send_modify(|n| *n += 1);
                let me = self.clone();
                tokio::spawn(async move { me.pass(h, run, *spec, mapped, resume, title, MenuAsked { language: menu_language, early_previews }).await });
            }
            Push::Cancel { job } => {
                self.drop_job(&job).await;
                if let Err(e) = self.ledger.locked().release(&self.cfg.state, &job) {
                    self.log.warn("worker::state", format!("the job ledger could not be saved: {e:#}"));
                }
                self.log.job(Level::Info, "worker::job", &job, None, "cancelled by the core");
            }
            Push::Retain { jobs } => self.retain(jobs).await,
            Push::KeyFiles { files } => self.take_key_files(files),
            Push::MakeMkvKey { key } => self.take_makemkv_key(key).await,
            Push::ReleaseParked { job } => match self.ledger.locked().release(&self.cfg.state, &job) {
                Ok(true) => self.log.job(Level::Info, "worker::job", &job, None, "released by the operator; taken again when pushed"),
                Ok(false) => self.log.job(Level::Debug, "worker::job", &job, None, "a release for a job this worker has not parked"),
                Err(e) => self.log.warn("worker::state", format!("the job ledger could not be saved: {e:#}")),
            },
            Push::ReleaseReads { reads } => self.kept.release(&reads),
            Push::Trial { trial, spec } => {
                // A trial is refused as busy until the first probes end:
                // what it would run on is not known yet.
                if self.facts.locked().probed_at.is_none() {
                    let detail = "the worker is still probing its ffmpeg".to_string();
                    let end = TrialEnd::Refused { code: TRIAL_WORKER_BUSY.into(), detail, argument: None, accepted: None };
                    return self.notify(Notice::TrialEnded { trial, end });
                }
                if self.control.takes_no_job() {
                    let detail = "the worker is paused".to_string();
                    let end = TrialEnd::Refused { code: TRIAL_WORKER_BUSY.into(), detail, argument: None, accepted: None };
                    return self.notify(Notice::TrialEnded { trial, end });
                }
                let busy = *self.busy.borrow();
                if busy || self.trialing.swap(true, Ordering::SeqCst) {
                    let detail = "the worker is busy with a job or another trial".to_string();
                    let end = TrialEnd::Refused { code: TRIAL_WORKER_BUSY.into(), detail, argument: None, accepted: None };
                    return self.notify(Notice::TrialEnded { trial, end });
                }
                self.control.changed();
                let me = self.clone();
                let stop = self.shutdown.child_token();
                let cancelled = CancellationToken::new();
                let (id, stopped, asked) = (trial.clone(), stop.clone(), cancelled.clone());
                let task = tokio::spawn(async move {
                    let end = me.run_trial(&trial, &spec, stopped, asked).await;
                    me.trialing.store(false, Ordering::SeqCst);
                    me.control.changed();
                    me.notify(Notice::TrialEnded { trial, end: sendable(end) });
                });
                *self.trial.locked() = Some(RunningTrial { id, stop, cancelled, task });
            }
            Push::CancelTrial { trial } => {
                let running = {
                    let mut held = self.trial.locked();
                    if held.as_ref().is_some_and(|t| t.id == trial) { held.take() } else { None }
                };
                if let Some(running) = running {
                    self.log.info("worker::trial", "the trial was cancelled by the core");
                    running.cancelled.cancel();
                    self.end_trial(running).await;
                }
            }
            Push::Recheck | Push::LogLevel { .. } | Push::Unknown => {}
        }
    }

    /// Stop the running trial, if any, and wait until its ffmpeg has ended
    /// and its folder is gone. Its end is sent as refused, busy.
    async fn stop_trial(&self) {
        let running = self.trial.locked().take();
        if let Some(running) = running {
            self.end_trial(running).await;
        }
    }

    /// Stop `running` and wait until its ffmpeg has ended and its folder is
    /// gone.
    async fn end_trial(&self, running: RunningTrial) {
        running.stop.cancel();
        if tokio::time::timeout(self.cfg.timeouts.request, running.task).await.is_err() {
            self.log.warn("worker::trial", "the stopped trial did not end in time");
        }
    }

    /// Run a trial of Expert arguments in its own folder under
    /// [`TRIAL_ROOT`], which is removed when it ends. `stop` ends it early,
    /// when the worker takes a job or shuts down, or when the core cancelled
    /// it (`cancelled` is then set too).
    async fn run_trial(&self, trial: &str, spec: &TrialSpec, stop: CancellationToken, cancelled: CancellationToken) -> TrialEnd {
        let (release, listed) = {
            let f = self.facts.locked();
            let ffmpeg = f.probed.ffmpeg.as_ref().filter(|x| x.found);
            let listed = ffmpeg.filter(|x| !x.capabilities.unavailable.contains(&Listing::Filters)).map(|x| x.capabilities.filters.clone());
            (ffmpeg.and_then(|x| x.release), listed)
        };
        let dialect = match Dialect::for_build(release, Platform::this_build().os) {
            Ok(d) => d,
            Err(r) => return TrialEnd::refused(&r),
        };
        if self.cfg.hardware_only {
            let named = scryer_transcode_command::expert::video_encoder(&spec.video_arguments);
            let software = named.and_then(|n| dialect.encoder_by_name(n)).is_some_and(|e| e.family().is_none());
            if software {
                return TrialEnd::refused(&scryer_transcode_command::Refusal::new(
                    scryer_transcode_command::codes::HARDWARE_ONLY,
                    "this worker is hardware-only and the arguments name a software encoder",
                ));
            }
        }
        let filters = match &listed {
            Some(l) => Filters::Listed(l),
            None => Filters::Unknown,
        };
        let command = match scryer_transcode_command::translate_trial(spec, &dialect, filters, TRIAL_OUTPUT) {
            Ok(c) => c,
            Err(r) => return TrialEnd::refused(&r),
        };
        let dir = self.cfg.scratch.join(TRIAL_ROOT).join(spill_key(trial));
        let made = {
            let d = dir.clone();
            tokio::task::spawn_blocking(move || new_trial_dir(&d)).await
        };
        if !matches!(made, Ok(Ok(()))) {
            let detail = "the trial's scratch folder could not be made".to_string();
            return TrialEnd::Refused { code: TRIAL_WORKER_UNABLE.into(), detail, argument: None, accepted: None };
        }
        self.log.with(Level::Info, "worker::trial", format!("ffmpeg {}", command.shown.join(" ")), vec![]);
        let mut cmd = probe::ffmpeg_command(&self.cfg.ffmpeg);
        cmd.args(&command.argv).current_dir(&dir);
        if self.cfg.nice {
            process::lower_priority(&mut cmd);
        }
        let end = scryer_transcode_run::trial::run_trial_until(&mut cmd, Duration::from_secs(TRIAL_WALL_SECONDS), stop.cancelled()).await;
        // Only this trial's folder: it was made empty for it.
        let _ = tokio::task::spawn_blocking(move || remove_trial_dir(&dir)).await;
        end.unwrap_or_else(|| {
            let (code, detail) = if cancelled.is_cancelled() {
                (TRIAL_CANCELLED, "the trial was cancelled")
            } else {
                (TRIAL_WORKER_BUSY, "the trial was stopped: the worker took a job or is shutting down")
            };
            TrialEnd::Refused { code: code.into(), detail: detail.into(), argument: None, accepted: None }
        })
    }

    /// Stop the job's ffmpeg, wait for its pass, and for one of the job it
    /// replaced, to let go of its folders and for the cache's spill writers,
    /// then delete its spill and run folders.
    async fn drop_job(&self, job: &str) {
        let held = self.held.locked().job(job);
        if let Some(h) = held {
            h.cancel.cancel();
            if tokio::time::timeout(self.cfg.timeouts.request, h.idle()).await.is_err() {
                self.log.job(Level::Warn, "worker::job", job, None, "the pass did not stop in time; its folders are kept");
                return;
            }
            self.release_resource(&h);
            if let Some(title) = h.source.title() {
                title.let_go();
            }
        }
        let cache = self.caches.locked().remove(job);
        if let Some(c) = cache {
            let _ = c.close_settled().await;
        }
        let _ = tokio::fs::remove_dir_all(self.spill_dir(job)).await;
        self.remove_job_dir(job).await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn take_job(
        self: &Arc<Self>,
        resource: &str,
        job: String,
        drive: Option<DriveSource>,
        kept: Option<(KeptSource, Option<KeptTitle>)>,
        handle: String,
        size: u64,
        prefetch: &[PrefetchUnit],
        slice_units: Option<u32>,
        att: &Bytes,
    ) {
        if self.ledger.locked().is_parked(&job) {
            self.log.job(Level::Warn, "worker::job", &job, None, "this job is parked on this worker until the operator releases it; push ignored");
            return;
        }
        // A job held already goes on when it is pushed again. The core is
        // told `WORKER_PAUSED` too; one built before that code pushes on.
        if self.control.takes_no_job() && !self.held.locked().resource_of.contains_key(&job) {
            self.log.job(Level::Info, "worker::job", &job, None, "job refused: the worker is paused");
            return self.notify(Notice::JobRefused { job, reason: JobRefusal::ResourceUnavailable, held: None });
        }
        // Its menu is being drawn with the drive given up: it goes on.
        if drive.as_ref().is_some_and(|drive| self.drawing_menu_of(&job, drive).is_some()) {
            return;
        }
        let now = {
            let held = self.held.locked();
            if held.resource_of.get(&job).is_some_and(|r| r != resource) {
                return self.notify(Notice::JobRefused { job, reason: JobRefusal::ResourceUnavailable, held: None });
            }
            // One more could not be told in a check-in.
            if !held.by_resource.contains_key(resource) && held.by_resource.len() >= MOST_HELD {
                drop(held);
                self.log.job(Level::Warn, "worker::job", &job, None, format!("job refused: this worker holds {MOST_HELD} jobs, the most it can"));
                return self.notify(Notice::JobRefused { job, reason: JobRefusal::WorkerHoldsAnother, held: None });
            }
            held.by_resource.get(resource).cloned()
        };
        if let Some(h) = &now {
            if h.job != job {
                let held = h.job.clone();
                self.log.job(Level::Warn, "worker::job", &job, None, format!("job refused: this resource holds {held}"));
                return self.notify(Notice::JobRefused { job, reason: JobRefusal::WorkerHoldsAnother, held: Some(held) });
            }
            // A file job pushed again is taken again, as on a single-job
            // worker: a changed source replaces it (see `hold`), and so does
            // a push after a cancel. A drive job names its disc and keeps it.
            let refused = match (&h.source, &drive) {
                (JobSource::File(_) | JobSource::Kept { .. }, None) => false,
                (JobSource::Drive(current), Some(requested)) => h.cancel.is_cancelled() || current != requested,
                (JobSource::File(_) | JobSource::Kept { .. }, Some(_)) | (JobSource::Drive(_), None) => true,
            };
            if refused {
                return self.notify(Notice::JobRefused { job, reason: JobRefusal::ResourceUnavailable, held: None });
            }
        }
        if let Some(drive) = drive {
            if now.is_none() {
                self.hold(resource, job, JobSource::Drive(drive));
                self.drives_changed();
            }
            return;
        }
        if !source_size_ok(size) {
            self.log.job(Level::Warn, "worker::job", &job, None, format!("source size {size} is outside 1..={MAX_SOURCE_BYTES} bytes; job refused"));
            return self.notify(Notice::JobRefused { job, reason: JobRefusal::SourceSizeOutOfRange, held: None });
        }
        if resource == ENCODER {
            self.stop_trial().await;
        }
        let bounds = CacheBounds {
            cap_units: self.cfg.cache_units,
            slice_units: slice_units.map_or(DEFAULT_SLICE_UNITS, u64::from).max(1),
            data_wait: self.cfg.timeouts.data_wait,
            local: kept.is_some(),
            floor_bytes: self.cfg.scratch_floor_bytes,
        };
        if let Some((kept, title)) = kept {
            // The job again on a new connection goes on; anything else of it
            // starts anew, and a cache of it is not of these files.
            if let Some(h) = now.as_ref().filter(|h| !h.cancel.is_cancelled())
                && let JobSource::Kept { cache, read, title: made } = &h.source
                && *read.source() == kept
                && made.as_ref().map(|t| t.recipe()) == title.as_ref()
                && cache.handle() == handle
                && !cache.is_closed()
            {
                return;
            }
            let read = Arc::new(KeptRead::new(kept));
            let cache = JobCache::new(&job, &handle, size, bounds, self.spill_dir(&job), read.clone(), self.log.clone());
            if let Some(old) = self.caches.locked().insert(job.clone(), cache.clone()) {
                old.close(false);
            }
            self.log.job(Level::Info, "worker::job", &job, None, format!("{size} bytes of a disc read kept here"));
            return self.hold(resource, job, JobSource::Kept { cache, read, title: title.map(|t| Arc::new(TitleWork::new(t))) });
        }
        let source: Arc<dyn SourceRead> = self.links.clone();
        let live = self.caches.locked().get(&job).cloned();
        let cache = match live {
            Some(c) if c.handle() == handle && c.size() == size && !c.is_closed() => {
                // A pass under way keeps its counts; otherwise the next pass
                // counts what was kept.
                if now.as_ref().is_none_or(|h| h.run.borrow().is_none()) {
                    c.take_over(source);
                }
                c
            }
            other => {
                if let Some(old) = other {
                    old.close(false);
                }
                let c = JobCache::new(&job, &handle, size, bounds, self.spill_dir(&job), source, self.log.clone());
                let pre: HashSet<u64> = prefetch.iter().map(|p| p.index).collect();
                self.adopt_spill(&job, &c, &pre).await;
                c
            }
        };
        self.caches.locked().insert(job.clone(), cache.clone());
        let kept = cache.add_prefetch(prefetch, att);
        cache.persist_pinned();
        self.log.job(
            Level::Info,
            "worker::job",
            &job,
            None,
            format!("{size} bytes; pre-fetch {kept}/{} units; RAM cap {} units", prefetch.len(), self.cfg.cache_units),
        );
        // The job again on a new connection: the held job, and any pass of
        // it, go on.
        if now.as_ref().filter(|h| !h.cancel.is_cancelled()).and_then(|h| h.source.cache()).is_some_and(|current| Arc::ptr_eq(current, &cache)) {
            return;
        }
        self.hold(resource, job, JobSource::File(cache));
    }

    /// Hold `job` on `resource`. A job it replaces is cancelled; while a
    /// pass of that one still runs, the new one starts none.
    fn hold(&self, resource: &str, job: String, source: JobSource) {
        let mut jobs = self.held.locked();
        let replaced = jobs.by_resource.get(resource).filter(|old| old.running()).cloned();
        let held = Arc::new(HeldJob {
            job: job.clone(),
            reader: Arc::new(reader_progress::ReaderProgress::new(job.clone(), self.notices.clone(), self.log.clone())),
            source,
            cancel: self.shutdown.child_token(),
            run: watch::channel(None).0,
            mapped_failed: AtomicBool::new(false),
            stuck: Mutex::new(None),
            replaced: replaced.map(|old| old.replaced.clone().filter(|older| older.running()).unwrap_or(old)),
            side: SideOutput::Core,
        });
        jobs.resource_of.insert(job, resource.to_string());
        if let Some(old) = jobs.by_resource.insert(resource.to_string(), held) {
            old.cancel.cancel();
        }
        self.update_busy(&jobs);
    }

    async fn retain(&self, listed: Vec<String>) {
        let mut listed: HashSet<String> = listed.into_iter().collect();
        // A job already cancelled is left to end by itself: its resource
        // is released when its pass has ended. The others are all cancelled
        // first, so their passes stop together and the waits overlap.
        let unlisted: Vec<Arc<HeldJob>> = {
            let held = self.held.locked();
            held.by_resource.values().filter(|h| !listed.contains(&h.job) && !h.cancel.is_cancelled()).cloned().collect()
        };
        for h in &unlisted {
            h.cancel.cancel();
        }
        for h in unlisted {
            self.drop_job(&h.job).await;
            self.log.job(Level::Info, "worker::job", &h.job, None, "dropped: the core no longer lists it");
        }
        // Keep the folders of any cancelled job whose child has yet to stop.
        listed.extend(self.held.locked().resource_of.keys().cloned());
        // A parked job keeps its scratch until the operator releases it.
        listed.extend(self.ledger.locked().parked_jobs());
        let gone: Vec<Arc<JobCache>> = {
            let mut caches = self.caches.locked();
            let ids: Vec<String> = caches.keys().filter(|k| !listed.contains(*k)).cloned().collect();
            ids.iter().filter_map(|k| caches.remove(k)).collect()
        };
        for c in gone {
            let _ = c.close_settled().await;
        }
        let mut listed_keys: HashSet<String> = listed.iter().map(|j| spill_key(j)).collect();
        listed_keys.extend(self.left_reader_jobs().await);
        let root = self.cfg.scratch.join(SPILL_ROOT);
        let removed = tokio::task::spawn_blocking(move || remove_unlisted_spill(&root, &listed)).await.unwrap_or(0);
        let jobs = self.cfg.scratch.join("jobs");
        let runs = tokio::task::spawn_blocking(move || remove_unlisted_job_dirs(&jobs, &listed_keys)).await.unwrap_or(0);
        if !self.trialing.load(Ordering::SeqCst) {
            // Folders of trials a stopped worker process left.
            let trials = self.cfg.scratch.join(TRIAL_ROOT);
            let _ = tokio::task::spawn_blocking(move || remove_unlisted_job_dirs(&trials, &HashSet::new())).await;
        }
        if runs > 0 {
            self.log.info("worker::cache", format!("removed {runs} run folder(s) of jobs the core no longer lists"));
        }
        if removed > 0 {
            self.log.info("worker::cache", format!("removed {removed} spill folder(s) of jobs the core no longer lists"));
        }
    }

    /// A new cache for `job`: reuse what its spill folder holds when the
    /// folder is bound to this job and the core vouches for the units with
    /// the CRCs it served; anything else is deleted.
    async fn adopt_spill(&self, job: &str, cache: &Arc<JobCache>, prefetch: &HashSet<u64>) {
        let dir = cache.spill_dir().to_path_buf();
        let (d, j, n) = (dir.clone(), job.to_string(), cache.units());
        let listing = tokio::task::spawn_blocking(move || list_spill(&d, &j, n)).await.unwrap_or(SpillListing::Refused);
        if listing == SpillListing::Refused {
            self.log.job(
                Level::Warn,
                "worker::cache",
                job,
                None,
                "the spill folder is not private to this worker; it is left alone and units beyond the RAM cap are dropped",
            );
            return;
        }
        if let SpillListing::Units(units) = listing {
            let answer = if units.is_empty() {
                None
            } else {
                let query = serde_json::to_vec(&CrcQuery { runs: unit_runs(&units) }).unwrap_or_default();
                let qlen = query.len();
                // Bounded by the link's request timeout.
                let asked = match self.links.current() {
                    Some(link) => link.call(&Route::Crcs { handle: cache.handle().to_string() }, &[], Bytes::from(query), MAX_CRC_ANSWER).await,
                    None => Err(anyhow!("no link")),
                };
                match asked {
                    Ok(a) if a.status == 200 && a.crc == Some(crc64(&a.body)) => {
                        cache.crc_exchange_bytes.store((qlen + a.body.len()) as u64, Ordering::Relaxed);
                        serde_json::from_slice::<CrcAnswer>(&a.body).ok().filter(|a| !a.known || a.crcs.len() == units.len())
                    }
                    Ok(a) => {
                        self.log.job(Level::Warn, "worker::cache", job, None, format!("CRC query refused: {} {}", a.status, a.reason.unwrap_or_default()));
                        None
                    }
                    Err(e) => {
                        self.log.job(Level::Warn, "worker::cache", job, None, format!("CRC query failed: {e:#}"));
                        None
                    }
                }
            };
            match answer {
                Some(a) if a.known => {
                    cache.adopt_spill(&units, &a.crcs, prefetch).await;
                    self.log.job(
                        Level::Info,
                        "worker::cache",
                        job,
                        None,
                        format!("spill kept from a previous process: {} of {} units vouched for", cache.kept_units.load(Ordering::Relaxed), units.len()),
                    );
                }
                _ => {
                    if !units.is_empty() {
                        self.log.job(Level::Info, "worker::cache", job, None, format!("no CRCs for {} spilled units; spill discarded", units.len()));
                    }
                    let d = dir.clone();
                    let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(d)).await;
                }
            }
        }
        let j = job.to_string();
        let r = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            private_dir(dir.parent().unwrap_or(&dir))?;
            private_dir(&dir)?;
            write_private(&dir.join("id"), j.as_bytes())
        })
        .await;
        if !matches!(r, Ok(Ok(()))) {
            self.log.job(Level::Warn, "worker::cache", job, None, "could not prepare the spill folder; units beyond the RAM cap are dropped");
        }
    }

    /// Run one pass and report it. A pass the core accepted as done ends
    /// the job on this worker. The pass runs as its own task: a panic in it
    /// is reported, counted against the job, and drops the job (see
    /// [`Self::panicked`]). Called with the pass counted in `passes`.
    #[allow(clippy::too_many_arguments)]
    async fn pass(
        self: Arc<Self>,
        h: Arc<HeldJob>,
        run: u32,
        spec: PassSpec,
        mapped: Option<MappedSource>,
        resume: Option<Resume>,
        title: Option<TitleUse>,
        menu: MenuAsked,
    ) {
        let ends_job = spec.kind != PassKind::TitleBuild;
        if let Err(e) = self.ledger.locked().begin(&self.cfg.state, &h.job, run) {
            self.log.warn("worker::state", format!("the job ledger could not be saved: {e:#}"));
        }
        let dir = self.job_dir(&h.job).join(format!("run-{run}"));
        let started = Instant::now();
        let (me, hh, d) = (self.clone(), h.clone(), dir.clone());
        // What the pass read, kept past its report when not all was delivered.
        let reading: Arc<Mutex<Option<Reading>>> = Arc::default();
        let left = reading.clone();
        let outcome = panicguard::run(async move {
            let mut report = unfinished(PassEnd::PassWorkerError);
            #[cfg(any(test, feature = "fault-injection"))]
            if let Some(started) = me.injected_fault(&hh.job) {
                started.notify_one();
                hh.cancel.cancelled().await;
                report.end = PassEnd::PassCancelled;
                return report;
            }
            me.run_pass(&hh, run, &spec, (mapped, resume, title, menu), &d, &mut report, &left).await;
            report
        })
        .await;
        let cancelled = h.cancel.is_cancelled();
        let mut report = match outcome {
            Outcome::Done(r) => {
                if let Err(e) = self.ledger.locked().end(&self.cfg.state, &h.job) {
                    self.log.warn("worker::state", format!("the job ledger could not be saved: {e:#}"));
                }
                r
            }
            Outcome::Panicked(p) => self.panicked(&h, run, &p),
            Outcome::Cancelled => PassReport {
                end: PassEnd::PassWorkerError,
                detail: "the pass task was stopped".into(),
                exit_code: None,
                wall_ms: 0,
                peak_scratch_bytes: 0,
                cache: Default::default(),
                problems: vec![],
                guard: None,
                guard_filter: None,
                guard_stream: None,
                source: None,
                attachments: None,
                ran: None,
                fault: None,
                hashes_unverified: false,
                carried: None,
                fields: None,
                reader: None,
                tried: vec![],
                read_cause: None,
                navigation_fault: None,
                unreadable: vec![],
                title_scan: None,
                menu_text: None,
                titles: vec![],
                ranges: vec![],
                kept: None,
                accepted: vec![],
                menu_clips: None,
                menu_pages: None,
                title: None,
                phases: vec![],
                early_previews: None,
                evidence: None,
                last_status: Default::default(),
            },
        };
        let stuck = h.stuck.locked().take();
        let lingering = match stuck {
            Some(stuck) => Some(self.wait_out(&h, run, stuck, dir.clone())),
            None => {
                let _ = tokio::fs::remove_dir_all(&dir).await;
                None
            }
        };
        report.wall_ms = started.elapsed().as_millis() as u64;
        if let Some(title) = h.source.title() {
            report.cache = title.facts();
        } else if let Some(cache) = h.source.cache() {
            report.cache = cache.facts();
        }
        // Redact first (a secret cut in half would no longer match), then
        // make the text fit the report's bounds.
        report.detail = self.log.clean(&report.detail);
        report.scrub();
        if lingering.is_none() {
            self.finish_run(&h);
        }
        // Read after the run was let go: no later status shows it, unless
        // work of the pass lingers.
        report.last_status = self.held.locked().last_status;
        if report.end == PassEnd::PassWorkerPanicked {
            // Publish the new parked and held sets together after cleanup.
            self.rev.fetch_add(1, Ordering::SeqCst);
            self.facts_changed.notify_one();
        }
        m::passes(report.end.code()).inc();
        let done = report.end == PassEnd::PassDone;
        let mut fields = vec![("end".into(), report.end.code().to_string()), ("wall_ms".into(), report.wall_ms.to_string())];
        // Bytes of the source read over the link: a drive job has none.
        if h.source.cache().is_some() {
            fields.push(("read_bytes".into(), report.cache.read_bytes.to_string()));
        }
        // Several causes share an end: a disc's damage, and a read sent whole
        // that nobody vouches for.
        if let Some(cause) = why::cause_of(&report) {
            fields.push(("cause".into(), cause.kind.code().to_string()));
        }
        let level = if done || why::only_unvouched(&report) { Level::Info } else { Level::Warn };
        self.log.record(scryer_transcode_link::log::Record {
            time_ms: crate::logging::now_ms(),
            level,
            source: Default::default(),
            target: "worker::pass".into(),
            message: if done {
                "pass done".into()
            } else {
                format!("pass ended: {}", report.detail.lines().rfind(|l| !l.trim().is_empty()).unwrap_or(report.end.code()))
            },
            job: Some(h.job.clone()),
            run: Some(run),
            fields,
        });
        let accepted = match report.encode() {
            // A cancelled pass is reported once, on the link that is up.
            Ok(body) if cancelled => match self.links.current() {
                Some(link) => link.call(&Route::Report { job: h.job.clone(), run }, &[], Bytes::from(body), SMALL_ANSWER).await.is_ok_and(|a| a.ok()),
                None => false,
            },
            // Otherwise sent again until the core answers it, or the job
            // is dropped (a panicked pass's job already is: until shutdown).
            Ok(body) => {
                let stop = if h.cancel.is_cancelled() { self.shutdown.clone() } else { h.cancel.clone() };
                self.links.report(&h.job, run, Bytes::from(body), &stop).await.unwrap_or(false)
            }
            Err(e) => {
                self.log.job(Level::Error, "worker::pass", &h.job, Some(run), format!("report not sendable: {}", e.code()));
                false
            }
        };
        let read = reading.locked().take();
        if let Some(read) = read {
            // An answered report was heard: the core has what it said.
            let _ = tokio::task::spawn_blocking(move || read.close(accepted)).await;
        }
        // The encodes of a title made here read its file.
        self.settle(&h, run, lingering, done && accepted && ends_job).await;
    }

    /// The pass `run` of `h` is reported: it counts no more, and with
    /// `ends_job` the job ends, once the work of the pass that is
    /// `lingering` has ended too.
    async fn settle(&self, h: &Arc<HeldJob>, run: u32, lingering: Option<tokio::task::JoinHandle<()>>, ends_job: bool) {
        if ends_job && lingering.is_none() {
            self.end_job(h, run).await;
        }
        self.passes.send_modify(|n| *n = n.saturating_sub(1));
        self.control.changed();
        // Work that lingers still uses the drive and the folders: the job is
        // held and listed until it has ended.
        if ends_job
            && let Some(lingering) = lingering
            && lingering.await.is_ok()
        {
            self.end_job(h, run).await;
        }
    }

    /// Reserve this resource until the stopped work of `h`'s pass `run` has
    /// ended, then remove its run folder and mark the job idle.
    fn wait_out(self: &Arc<Self>, h: &Arc<HeldJob>, run: u32, stuck: Stuck, dir: PathBuf) -> tokio::task::JoinHandle<()> {
        let Stuck { what, ended } = stuck;
        self.log.job(Level::Warn, "worker::pass", &h.job, Some(run), format!("{what} did not end after it was stopped; its resource stays busy until it has"));
        let (me, h) = (self.clone(), h.clone());
        tokio::spawn(async move {
            ended.await;
            let _ = tokio::fs::remove_dir_all(&dir).await;
            me.finish_run(&h);
            me.log.job(Level::Info, "worker::pass", &h.job, Some(run), format!("{what} has ended; passes are taken again"));
        })
    }

    /// Supervise `work` of a pass of `h` as ffmpeg is supervised: stopped
    /// on the job's cancel, or after the stall limit with no change in
    /// `activity`. Work that does not end within the stop bound holds the
    /// job's resource until it ends ([`Self::wait_out`]).
    /// `abort` stops it too, for a failure beside it (an upload).
    /// `warmup`, when given, bounds the quiet before the first counter of
    /// `activity` first rises ([`scryer_transcode_link::pass::Stall::warming_up`]).
    async fn supervise_work<T: Send + 'static>(
        &self,
        h: &HeldJob,
        what: &str,
        mut work: Work<T>,
        abort: &CancellationToken,
        warmup: Option<Duration>,
        activity: impl Fn() -> [u64; 2],
    ) -> Result<T, PassEnd> {
        let (quit, watch) = (CancellationToken::new(), PassWatch::default());
        let s = Supervision { cancel: &h.cancel, abort, quit: &quit, watch: &watch, stall: self.cfg.timeouts.pass_stall, warmup };
        let stop_wait = self.cfg.timeouts.stop_wait;
        let counters = || {
            let [first, second] = activity();
            Activity([first, second, 0, 0, 0])
        };
        let supervised = supervise_within(&mut work, s, stop_wait, counters, || std::future::ready(())).await;
        let end = match supervised.ended {
            Ended::Exited { .. } => return work.output().ok_or(PassEnd::PassWorkerError),
            Ended::Cancelled => PassEnd::PassCancelled,
            Ended::Stalled => PassEnd::PassStalled,
            Ended::WaitFailed(_) | Ended::Aborted => PassEnd::PassWorkerError,
        };
        if supervised.lingering {
            h.linger(Stuck { what: what.to_string(), ended: Box::pin(work.into_ended()) });
            return Err(lingering_end(end, stop_wait).0);
        }
        Err(end)
    }

    /// The pass panicked. Its cache and route may have been left half
    /// changed, so the job is dropped (a later push builds them again) and
    /// its scratch kept; the failure counts against the job, and at
    /// [`state::PARK_STRIKES`] in a row the job is parked and reported.
    fn panicked(self: &Arc<Self>, h: &Arc<HeldJob>, run: u32, p: &PanicInfo) -> PassReport {
        let error = self.log.clean(&p.describe());
        self.log.job(Level::Error, "worker::pass", &h.job, Some(run), format!("the pass failed: {error}"));
        let parked = self.ledger.locked().strike(&self.cfg.state, &h.job, run, ParkReason::PanicLoop, &error, crate::logging::now_ms());
        h.cancel.cancel();
        self.close_cache(h, false);
        match parked {
            Ok(Some(r)) => {
                self.log.job(
                    Level::Warn,
                    "worker::job",
                    &h.job,
                    Some(run),
                    format!("parked after {} failed passes in a row; taking the next job: {error}", r.strikes),
                );
                if let Some(link) = self.links.current() {
                    let me = self.clone();
                    tokio::spawn(async move {
                        let stop = me.shutdown.clone();
                        let _ = link.send_parks(&me.ledger, &me.cfg.state, &stop).await;
                    });
                }
            }
            Ok(None) => {}
            Err(e) => self.log.warn("worker::state", format!("the job ledger could not be saved: {e:#}")),
        }
        PassReport {
            end: PassEnd::PassWorkerPanicked,
            detail: error,
            exit_code: None,
            wall_ms: 0,
            peak_scratch_bytes: 0,
            cache: Default::default(),
            problems: vec![],
            guard: None,
            guard_filter: None,
            guard_stream: None,
            source: None,
            attachments: None,
            ran: None,
            fault: None,
            hashes_unverified: false,
            carried: None,
            fields: None,
            reader: None,
            tried: vec![],
            read_cause: None,
            navigation_fault: None,
            unreadable: vec![],
            title_scan: None,
            menu_text: None,
            titles: vec![],
            ranges: vec![],
            kept: None,
            accepted: vec![],
            menu_clips: None,
            menu_pages: None,
            title: None,
            phases: vec![],
            early_previews: None,
            evidence: None,
            last_status: Default::default(),
        }
    }

    /// Hit the fault a test set for this job's pass. A held pass gets the
    /// notify to wake as it starts.
    #[cfg(any(test, feature = "fault-injection"))]
    fn injected_fault(&self, job: &str) -> Option<Arc<Notify>> {
        match crate::fault::take(job) {
            Some(crate::fault::Fault::Panic) => panic!("injected fault"),
            Some(crate::fault::Fault::PanicHoldingLocks) => {
                let _caches = self.caches.locked();
                let _held = self.held.locked();
                let _ledger = self.ledger.locked();
                let _notices = self.notices.locked();
                panic!("injected fault while holding the worker's locks");
            }
            Some(crate::fault::Fault::HoldUntilCancelled(started)) => Some(started),
            None => None,
        }
    }

    /// Drop the job the worker is done with, its pass `run` accepted as the
    /// last, and remove its folder. The core may push the job's next pass
    /// before it answers a report: one that started uses all of it, and
    /// nothing is dropped. Otherwise the job counts as running again until
    /// its folder is gone, so that no pass and no job starts in between.
    async fn end_job(&self, h: &Arc<HeldJob>, run: u32) {
        let ours = {
            let held = self.held.locked();
            if h.run.borrow().is_some() {
                return;
            }
            let ours = held.job(&h.job).is_some_and(|current| Arc::ptr_eq(&current, h));
            if ours {
                h.run.send_replace(Some(run));
            }
            ours
        };
        h.cancel.cancel();
        if let Some(title) = h.source.title() {
            title.let_go();
        }
        self.close_cache(h, true);
        // A job that took its place has the folder.
        if ours {
            self.remove_job_dir(&h.job).await;
            self.finish_run(h);
        }
    }

    fn close_cache(&self, h: &HeldJob, done: bool) {
        let Some(cache) = h.source.cache() else { return };
        let mut caches = self.caches.locked();
        if caches.get(&h.job).is_some_and(|c| Arc::ptr_eq(c, cache)) {
            caches.remove(&h.job);
        }
        drop(caches);
        cache.close(done);
    }

    /// Open and check the pass's mapped source off the async runtime,
    /// within the stall bound. `None`: the job was cancelled meanwhile.
    async fn check_mapped(&self, h: &HeldJob, m: MappedSource) -> Option<Result<mapped::Opened, mapped::Refused>> {
        let roots = self.scratch_roots.clone();
        let size = h.source.cache()?.size();
        let check = tokio::task::spawn_blocking(move || mapped::open(&m, size, &roots));
        let bound = self.cfg.timeouts.pass_stall.max(Duration::from_secs(1));
        let refused = |fault, detail: &str| Some(Err(mapped::Refused { fault, detail: detail.into() }));
        tokio::select! {
            r = tokio::time::timeout(bound, check) => match r {
                Ok(Ok(r)) => Some(r),
                Ok(Err(_)) => refused(MappedFault::IoError, "the check stopped"),
                Err(_) => refused(MappedFault::TimedOut, "the file did not answer within the stall bound"),
            },
            _ = h.cancel.cancelled() => None,
        }
    }

    /// The checked mapped source was removed, changed size or stopped
    /// answering during the pass (asked of the open handle, off the async
    /// runtime, within the stall bound).
    async fn mapped_changed(&self, o: &Arc<mapped::Opened>) -> bool {
        !self.mapped_holds(o, mapped::Opened::still_whole).await
    }

    /// Whether `check` of the open mapped source holds: asked off the async
    /// runtime, within the stall bound.
    async fn mapped_holds(&self, o: &Arc<mapped::Opened>, check: fn(&mapped::Opened) -> Result<(), mapped::Refused>) -> bool {
        let o = o.clone();
        let bound = self.cfg.timeouts.pass_stall.max(Duration::from_secs(1));
        matches!(tokio::time::timeout(bound, tokio::task::spawn_blocking(move || check(&o))).await, Ok(Ok(Ok(()))))
    }

    /// Once ffmpeg has `opened` its input: whether the path of a mapped
    /// source leads to another file than the one checked, so that ffmpeg may
    /// be reading that one. It is stopped by `abort` then. `false` when
    /// something else stopped the pass first, which cancels `quit`. Never
    /// cancelled here: it is joined with ffmpeg, whose end sets `opened` too.
    async fn mapped_replaced(&self, source: &PassSource, opened: &CancellationToken, quit: &CancellationToken, abort: &CancellationToken) -> bool {
        let PassSource::Mapped(o) = source else { return false };
        opened.cancelled().await;
        if quit.is_cancelled() || self.mapped_holds(o, mapped::Opened::still_named).await || abort.is_cancelled() {
            return false;
        }
        abort.cancel();
        true
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_pass(
        self: &Arc<Self>,
        h: &Arc<HeldJob>,
        run: u32,
        spec: &PassSpec,
        (mapped, resume, title_use, menu): (Option<MappedSource>, Option<Resume>, Option<TitleUse>, MenuAsked),
        dir: &Path,
        report: &mut PassReport,
        left: &Mutex<Option<Reading>>,
    ) {
        // The build may have changed since the job was taken.
        if checkin::is_disc_and_menu_work(spec.kind) {
            let refusal = self.disc_work_refusal(&self.facts.locked());
            if refusal.is_some() {
                report.end = PassEnd::PassRefused;
                report.guard = Some(scryer_transcode_command::codes::FFMPEG_BUILD.into());
                report.detail = "disc and menu work needs Scryer's own ffmpeg build, and this worker has another, or none\n".into();
                return;
            }
        }
        match &h.source {
            JobSource::Drive(source) => {
                let mut reading = None;
                report.end = if mapped.is_some() || spec.validate().is_err() {
                    PassEnd::PassRefused
                } else if let Err(end) = self.take_up(h, run, source, spec, resume, &mut reading, report).await {
                    end
                } else {
                    match spec.kind {
                        PassKind::DiscNavigation => self.navigate(h, source.clone(), run, report).await,
                        PassKind::DiscMenuClips => self.menu_ahead(h, run, source, menu, dir, report).await,
                        PassKind::DiscRead => match &spec.disc_read {
                            Some(read) => self.read_disc(h, run, read, dir, &mut reading, report).await,
                            None => PassEnd::PassRefused,
                        },
                        PassKind::DiscTitleScan => self.scan_titles(h, run, dir, report).await,
                        PassKind::DiscTitleRead => match &spec.title_read {
                            Some(read) => self.read_titles(h, run, read, dir, &mut reading, report).await,
                            None => PassEnd::PassRefused,
                        },
                        PassKind::DiscRangeRead => match &spec.range_read {
                            Some(read) => self.read_ranges(h, run, read, dir, &mut reading, report).await,
                            None => PassEnd::PassRefused,
                        },
                        // A drive job runs disc passes only.
                        PassKind::Transcode
                        | PassKind::Remux
                        | PassKind::Compare
                        | PassKind::Stills
                        | PassKind::PreviewClip
                        | PassKind::MenuText
                        | PassKind::TitleBuild
                        | PassKind::Unknown => PassEnd::PassRefused,
                    }
                };
                if matches!(spec.kind, PassKind::DiscRead | PassKind::DiscTitleRead) {
                    self.menu_after_read(h, run, source, spec, menu.language, dir, reading.as_ref(), report).await;
                }
                report.kept = reading.as_mut().map(|r| r.ended(report.end));
                if let Some(reading) = reading.as_mut() {
                    report.accepted = self.said_of_accepted(h, run, reading).await;
                }
                *left.locked() = reading;
            }
            JobSource::File(_) | JobSource::Kept { .. } if spec.kind.is_drive() => report.end = PassEnd::PassRefused,
            JobSource::Kept { .. } if mapped.is_some() => report.end = PassEnd::PassRefused,
            JobSource::Kept { read, title: Some(title), .. } => self.run_title_pass(h, run, spec, title_use, title, read, dir, report).await,
            JobSource::File(_) | JobSource::Kept { .. } if title_use.is_some() => report.end = PassEnd::PassRefused,
            JobSource::Kept { read, .. } => self.run_kept_pass(h, run, spec, read, dir, report).await,
            JobSource::File(_) => self.run_file_pass(h, run, spec, mapped, dir, report).await,
        }
    }

    /// A pass that reads bytes through the job's cache, or a mapped file.
    async fn run_file_pass(self: &Arc<Self>, h: &Arc<HeldJob>, run: u32, spec: &PassSpec, mapped: Option<MappedSource>, dir: &Path, report: &mut PassReport) {
        let Some(cache) = h.source.cache() else {
            report.end = PassEnd::PassRefused;
            return;
        };
        let problems = self.blocking_problems().await;
        if !problems.is_empty() {
            if let Some(p) = problems.iter().find(|p| p.code == ProblemCode::FfmpegTooOld) {
                let found = p.ffmpeg_release.map_or_else(|| "an unknown release".to_string(), |r| format!("ffmpeg {r}"));
                self.log.job(
                    Level::Error,
                    "worker::pass",
                    &h.job,
                    Some(run),
                    format!("pass refused: this worker needs ffmpeg {FFMPEG_FLOOR} or later and found {found}"),
                );
            }
            report.end = PassEnd::PassRefused;
            report.detail = format!("health: {}", problems.iter().map(|p| p.code.code().to_string()).collect::<Vec<_>>().join(", "));
            report.problems = problems;
            return;
        }
        // The floor above counts reads kept for later as free. When it is not
        // reached without them, they make way now.
        if self.kept.idle_bytes() > 0
            && let Err((end, why)) = self.room(self.cfg.scratch_floor_bytes).await
        {
            report.end = end;
            report.detail = why.map(|why| why.to_string()).unwrap_or_default();
            return;
        }
        let (devices, release, fork, listed, decoders, encoders, identity, conversions, muxers, bitstream_filters) = {
            let f = self.facts.locked();
            // The ffmpeg this pass runs, as the check-in shows it.
            let identity = match &f.probed.ffmpeg {
                Some(x) => FfmpegIdentity::of(x),
                None => FfmpegIdentity::of(&Ffmpeg::missing(self.cfg.ffmpeg_source)),
            };
            let ffmpeg = f.probed.ffmpeg.as_ref().filter(|x| x.found);
            // Each listing, when it was read.
            let read = |l: Listing| ffmpeg.filter(|x| !x.capabilities.unavailable.contains(&l));
            let listed = read(Listing::Filters).map(|x| x.capabilities.filters.clone());
            let names = |v: &[checkin::CodecEntry]| v.iter().map(|c| c.name.clone()).collect::<Vec<_>>();
            let decoders = read(Listing::Decoders).map(|x| names(&x.capabilities.decoders));
            let encoders = read(Listing::Encoders).map(|x| names(&x.capabilities.encoders));
            let conversions = f.probed.conversions.clone();
            let muxers = read(Listing::Muxers).map(|x| x.capabilities.muxers.clone());
            let bitstream_filters = read(Listing::BitstreamFilters).map(|x| x.capabilities.bitstream_filters.clone());
            (
                f.probed.proven.clone(),
                f.probed.ffmpeg.as_ref().and_then(|x| x.release),
                ffmpeg.and_then(|x| x.fork),
                listed,
                decoders,
                encoders,
                identity,
                conversions,
                muxers,
                bitstream_filters,
            )
        };
        fn codecs(l: &Option<Vec<String>>) -> Codecs<'_> {
            l.as_deref().map_or(Codecs::Unknown, Codecs::Listed)
        }
        let (decoders, encoders) = (codecs(&decoders), codecs(&encoders));
        let dialect = match Dialect::for_build(release, Platform::this_build().os) {
            Ok(d) => d,
            Err(r) => {
                report.end = PassEnd::PassRefused;
                report.guard = Some(r.code.into());
                report.guard_filter = r.filter;
                report.guard_stream = r.stream;
                report.detail = r.detail;
                return;
            }
        };
        // A device-side converter only where its conversion ran here.
        let listed = listed.map(|l| probe::pass_filters(&l, &dialect, spec, &conversions));
        let filters = match &listed {
            Some(l) => Filters::Listed(l),
            None => Filters::Unknown,
        };
        let (opened, fallback) = match mapped {
            None => (None, None),
            Some(_) if h.mapped_failed.load(Ordering::SeqCst) => (None, Some(MappedFault::FailedEarlier)),
            Some(m) => match self.check_mapped(h, m).await {
                Some(Ok(o)) => (Some(o), None),
                Some(Err(refused)) => {
                    self.log.job(
                        Level::Warn,
                        "worker::pass",
                        &h.job,
                        Some(run),
                        format!("the mapped source is not used ({}): {}; reading over the link", refused.fault.code(), refused.detail),
                    );
                    (None, Some(refused.fault))
                }
                None => {
                    report.end = PassEnd::PassCancelled;
                    report.detail = "cancelled\n".into();
                    return;
                }
            },
        };
        let source = match opened {
            Some(o) => PassSource::Mapped(Arc::new(o)),
            None => {
                let route = self.loopback.register(cache.clone());
                let url = route.url();
                PassSource::Link { route, url }
            }
        };
        let (mode, counted) = match (&source, &h.source) {
            (PassSource::Mapped(_), _) => (SourceMode::Mapped, "mapped"),
            (PassSource::Link { .. }, JobSource::Kept { .. }) => (SourceMode::Kept, "kept"),
            (PassSource::Link { .. }, JobSource::File(_) | JobSource::Drive(_)) => (SourceMode::Link, "link"),
        };
        m::pass_sources(counted).inc();
        if let Some(fault) = fallback {
            m::mapped_fallbacks(fault).inc();
        }
        report.source = Some(SourceUse { mode, fallback: fallback.map(|f| f.code().into()) });
        let input = match &source {
            PassSource::Link { url, .. } => Input::Link(url),
            PassSource::Mapped(o) => Input::File(o.path()),
        };
        let ctx = PassContext { input, devices: &devices, filters, decoders, encoders, fork };
        if spec.kind == PassKind::MenuText {
            let route = match &source {
                PassSource::Link { route, .. } => Some(route),
                PassSource::Mapped(_) => None,
            };
            let read = read_menu_text(&self.cfg.ffmpeg, spec, &ctx, muxers.as_deref(), route, &h.cancel, self.cfg.timeouts.menu_text);
            let read = match h.source.cache() {
                Some(cache) => cache.confirming_nothing(read).await,
                None => read.await,
            };
            match read {
                Ok(mut texts) => {
                    for text in &mut texts {
                        if let PictureText::Read { text } = text {
                            scryer_transcode_link::text::scrub(text);
                        }
                    }
                    report.menu_text = Some(texts);
                    report.end = PassEnd::PassDone;
                }
                Err(Measured::Refused(r)) => {
                    report.end = PassEnd::PassRefused;
                    report.guard = Some(r.code.into());
                    report.guard_filter = r.filter;
                    report.detail = r.detail;
                }
                Err(Measured::Cancelled) => {
                    report.end = PassEnd::PassCancelled;
                    report.detail = "cancelled\n".into();
                }
                Err(Measured::OutOfTime) => {
                    report.end = PassEnd::PassMenuTextTimedOut;
                    report.detail = format!("the menu's pictures were not read within {} s\n", self.cfg.timeouts.menu_text.as_secs());
                }
                Err(Measured::Failed(e)) => {
                    report.end = PassEnd::PassWorkerError;
                    report.detail = format!("reading the menu's text failed: {e:?}");
                }
            }
            return;
        }
        // A DVD title's remux copies only the streams its bytes hold: the
        // IFO declares streams a title need not carry.
        let present;
        let spec = if scryer_transcode_command::needs_presence(spec) {
            let listed = match scryer_transcode_command::translate_presence(spec, &ctx) {
                Ok(c) => {
                    let list = probe::presence(&self.cfg.ffmpeg, &c.argv, |pid| {
                        if let PassSource::Link { route, .. } = &source {
                            route.set_pid(pid);
                        }
                    });
                    match h.source.cache() {
                        Some(cache) => cache.confirming_nothing(list).await,
                        None => list.await,
                    }
                    .map_err(|e| format!("listing the source's streams failed: {e:?}"))
                }
                Err(r) => {
                    report.end = PassEnd::PassRefused;
                    report.guard = Some(r.code.into());
                    report.guard_stream = r.stream;
                    report.detail = r.detail;
                    return;
                }
            };
            match listed {
                Ok(ids) => {
                    let (kept, carried) = scryer_transcode_command::keep_present(spec, &ids);
                    report.carried = Some(carried);
                    present = kept;
                    &present
                }
                Err(detail) => {
                    report.end = PassEnd::PassWorkerError;
                    report.detail = detail;
                    return;
                }
            }
        } else {
            spec
        };
        // A pass that measures its fields reads samples of them first and
        // runs with the treatment they show.
        let measured;
        let spec = match spec.video.as_ref().and_then(|v| v.fields) {
            Some(scryer_transcode_command::Fields::Measure { duration_us, film_rate }) => {
                let route = match &source {
                    PassSource::Link { route, .. } => Some(route),
                    PassSource::Mapped(_) => None,
                };
                let film_times = film_rate.then_some(self.cfg.timeouts.film_times);
                let begun = Instant::now();
                let scan =
                    measure_fields(&self.cfg.ffmpeg, spec, &ctx, muxers.as_deref(), duration_us, route, &h.cancel, self.cfg.timeouts.field_scan, film_times);
                let scan = match h.source.cache() {
                    Some(cache) => cache.confirming_nothing(scan).await,
                    None => scan.await,
                };
                match scan {
                    Ok((scan, film_frames)) => {
                        self.log.job(Level::Info, "worker::fields", &h.job, Some(run), field_scan_line(&scan, film_rate, film_frames, begun.elapsed()));
                        measured = scan.resolve(spec);
                        report.fields = Some(scan);
                        &measured
                    }
                    Err(Measured::Refused(r)) => {
                        report.end = PassEnd::PassRefused;
                        report.guard = Some(r.code.into());
                        report.guard_filter = r.filter;
                        report.guard_stream = r.stream;
                        report.detail = r.detail;
                        return;
                    }
                    Err(Measured::Cancelled) => {
                        report.end = PassEnd::PassCancelled;
                        report.detail = "cancelled\n".into();
                        return;
                    }
                    Err(Measured::OutOfTime) => {
                        report.end = PassEnd::PassFieldScanTimedOut;
                        report.detail = format!("the source's field samples did not finish within {} s\n", self.cfg.timeouts.field_scan.as_secs());
                        return;
                    }
                    Err(Measured::Failed(e)) => {
                        report.end = PassEnd::PassWorkerError;
                        report.detail = format!("reading the source's fields failed: {e:?}");
                        return;
                    }
                }
            }
            None
            | Some(
                scryer_transcode_command::Fields::Deinterlace
                | scryer_transcode_command::Fields::InverseTelecine { .. }
                | scryer_transcode_command::Fields::FilmRate { .. }
                | scryer_transcode_command::Fields::Unknown,
            ) => spec,
        };
        let copied = dir.join(COMPARE_SOURCE_FILE);
        let resolved = match spec.kind {
            PassKind::Compare => match copied.to_str() {
                Some(c) => guard::resolve_compare(spec, &dialect, &ctx, c, muxers.as_deref(), bitstream_filters.as_deref(), self.cfg.hardware_only)
                    .map(Resolved::Compare),
                None => Err(scryer_transcode_command::Refusal::new(guard::codes::OUTPUT, "the run folder's path is not UTF-8")),
            },
            PassKind::Stills | PassKind::PreviewClip => {
                let outputs = spec.stills.as_ref().map_or(1, |s| s.sheets());
                scryer_transcode_command::translate_preview(spec, &dialect, &ctx, muxers.as_deref()).and_then(|steps| {
                    let retries = scryer_transcode_command::translate_preview_retries(spec, &dialect, &ctx, muxers.as_deref())?;
                    Ok(Resolved::Preview(steps, retries, outputs))
                })
            }
            PassKind::Transcode
            | PassKind::Remux
            | PassKind::MenuText
            | PassKind::DiscNavigation
            | PassKind::DiscMenuClips
            | PassKind::DiscRead
            | PassKind::DiscTitleScan
            | PassKind::DiscTitleRead
            | PassKind::DiscRangeRead
            | PassKind::TitleBuild
            | PassKind::Unknown => guard::resolve_pass(spec, &dialect, &ctx, self.cfg.hardware_only).map(Resolved::Pass),
        };
        let resolved = match resolved {
            Ok(r) => r,
            Err(r) => {
                report.end = PassEnd::PassRefused;
                report.guard = Some(r.code.into());
                report.guard_filter = r.filter;
                report.guard_stream = r.stream;
                report.detail = r.detail;
                return;
            }
        };
        // The route id is not a credential (the loopback serves only this
        // pass's ffmpeg), but it never goes into a log either.
        if let PassSource::Link { url, .. } = &source {
            self.log.add_secret(url);
        }
        let r = match &resolved {
            Resolved::Pass(c) => self.spawn_pass(h, run, c, identity, &dialect, dir, &source, report).await.map(drop),
            Resolved::Compare(c) => self.compare(h, run, c, identity, &dialect, dir, &source, report).await,
            Resolved::Preview(steps, retries, outputs) => self.preview(h, run, spec, steps, retries, *outputs, identity, &dialect, dir, &source, report).await,
        };
        if let PassSource::Link { url, .. } = &source {
            self.log.forget_secret(url);
        }
        drop(source);
        if let Err(e) = r {
            report.end = if report.end == PassEnd::PassDone { PassEnd::PassUploadFailed } else { report.end };
            report.detail = format!("{}{e:#}", report.detail);
        }
    }

    /// A comparison's two commands, one after the other, each run as a
    /// pass's ffmpeg is: the copy, then its upload, then the encode of the
    /// copy, then its upload. The pass is done when both files are.
    #[allow(clippy::too_many_arguments)]
    async fn compare(
        &self,
        h: &Arc<HeldJob>,
        run: u32,
        c: &guard::CompareCommands,
        identity: FfmpegIdentity,
        dialect: &Dialect,
        dir: &Path,
        source: &PassSource,
        report: &mut PassReport,
    ) -> anyhow::Result<()> {
        let stall = self.cfg.timeouts.pass_stall.max(Duration::from_secs(1));
        let halves = [(&c.copy, Target::CompareSource { run }, COMPARE_SOURCE_FILE), (&c.encode, Target::CompareEncode { run }, COMPARE_ENCODE_FILE)];
        for (command, target, file) in halves {
            self.spawn_pass(h, run, command, identity.clone(), dialect, dir, source, report).await?;
            if report.end != PassEnd::PassDone {
                return Ok(());
            }
            let quit = h.cancel.child_token();
            if let Err(e) = self.links.upload(&h.job, target, &dir.join(file), &quit, stall).await {
                report.end = PassEnd::PassUploadFailed;
                return Err(anyhow::Error::new(e).context(format!("upload {}", target.name())));
            }
        }
        Ok(())
    }

    /// A preview's commands, each run as a pass's ffmpeg is, one after the
    /// other in the run's folder (the first that does not finish ends the
    /// pass), then the last one's files uploaded in order: a clip as
    /// [`Target::Clip`], each sheet of stills as [`Target::Still`].
    ///
    /// A stills pass read in runs lays out only the parts whose run kept a
    /// frame: a run whose times all lie past the source's end writes a part
    /// ffmpeg cannot open; none kept means no frame was found, and the pass
    /// failed. A stills pass whose last times found no frame writes fewer
    /// sheets than `outputs`, and uploads those it wrote; one that wrote
    /// none failed.
    ///
    /// A stills run whose seek landed past its first time (its progress says
    /// so) runs once more as `retries` has it, with a wider pre-roll; one
    /// that lands late again fails the pass with
    /// [`scryer_transcode_command::faults::INPUT_SEEK_LANDED_LATE`].
    #[allow(clippy::too_many_arguments)]
    async fn preview(
        &self,
        h: &Arc<HeldJob>,
        run: u32,
        spec: &PassSpec,
        steps: &[guard::Command],
        retries: &[Option<guard::Command>],
        outputs: u32,
        identity: FfmpegIdentity,
        dialect: &Dialect,
        dir: &Path,
        source: &PassSource,
        report: &mut PassReport,
    ) -> anyhow::Result<()> {
        let Some((last, parts)) = steps.split_last() else {
            report.end = PassEnd::PassWorkerError;
            report.detail = "a preview with no command".into();
            return Ok(());
        };
        // Which runs kept a frame, in run order; at most a run per still.
        let mut kept = Vec::new();
        for (i, step) in parts.iter().enumerate() {
            let Some(reached) = self.still_run(h, run, step, retries.get(i).and_then(Option::as_ref), identity.clone(), dialect, dir, source, report).await?
            else {
                return Ok(());
            };
            if reached.frame.is_some_and(|n| n > 0) {
                kept.push(i);
            }
        }
        let layout;
        let c = if kept.len() == parts.len() {
            last
        } else if kept.is_empty() {
            report.end = PassEnd::PassFfmpegFailed;
            report.detail = "no still's time lies within the source\n".into();
            return Ok(());
        } else {
            match scryer_transcode_command::still_layout(spec, dialect, &kept) {
                Ok(c) => {
                    layout = c;
                    &layout
                }
                Err(r) => {
                    report.end = PassEnd::PassWorkerError;
                    report.detail = r.detail;
                    return Ok(());
                }
            }
        };
        // The layout has no retry; a pass of one run writes its sheets in it.
        let retry = if std::ptr::eq(c, last) { retries.get(parts.len()).and_then(Option::as_ref) } else { None };
        if self.still_run(h, run, c, retry, identity, dialect, dir, source, report).await?.is_none() {
            return Ok(());
        }
        let files: Vec<(Target, PathBuf)> = if c.argv.last().is_some_and(|a| a == PREVIEW_CLIP_FILE) {
            vec![(Target::Clip { run }, dir.join(PREVIEW_CLIP_FILE))]
        } else {
            let d = dir.to_path_buf();
            // One listing of the run's own folder, not a probe per sheet.
            let written: HashSet<String> = tokio::task::spawn_blocking(move || {
                std::fs::read_dir(&d).map(|r| r.filter_map(|e| e.ok()?.file_name().into_string().ok()).collect()).unwrap_or_default()
            })
            .await?;
            (0..outputs).map_while(|i| written.contains(&still_file(i)).then(|| (Target::Still { run, index: i }, dir.join(still_file(i))))).collect()
        };
        if files.is_empty() {
            report.end = PassEnd::PassFfmpegFailed;
            report.detail = format!("{}no frame was found at the times given\n", report.detail);
            return Ok(());
        }
        let stall = self.cfg.timeouts.pass_stall.max(Duration::from_secs(1));
        for (target, path) in files {
            let quit = h.cancel.child_token();
            if let Err(e) = self.links.upload(&h.job, target, &path, &quit, stall).await {
                report.end = PassEnd::PassUploadFailed;
                return Err(anyhow::Error::new(e).context(format!("upload {}", target.name())));
            }
        }
        Ok(())
    }

    /// One step of a preview, and its retry when its seek landed late: what
    /// its progress last read, or None when the pass ended (`report` says
    /// how), a second late landing included.
    #[allow(clippy::too_many_arguments)]
    async fn still_run(
        &self,
        h: &Arc<HeldJob>,
        run: u32,
        step: &guard::Command,
        retry: Option<&guard::Command>,
        identity: FfmpegIdentity,
        dialect: &Dialect,
        dir: &Path,
        source: &PassSource,
        report: &mut PassReport,
    ) -> anyhow::Result<Option<scryer_transcode_command::progress::Progress>> {
        let mut reached = self.spawn_pass(h, run, step, identity.clone(), dialect, dir, source, report).await?;
        if report.end != PassEnd::PassDone {
            return Ok(None);
        }
        if let Some(retry) = retry
            && scryer_transcode_command::still_run_landed_late(reached.out_time_us)
        {
            self.log.job(
                Level::Info,
                "worker::pass",
                h.job.as_str(),
                Some(run),
                "a stills run's seek landed past its first time; retrying it with a wider pre-roll".to_string(),
            );
            reached = self.spawn_pass(h, run, retry, identity, dialect, dir, source, report).await?;
            if report.end != PassEnd::PassDone {
                return Ok(None);
            }
        }
        if scryer_transcode_command::still_run_landed_late(reached.out_time_us) {
            report.end = PassEnd::PassFfmpegFailed;
            report.fault = Some(scryer_transcode_command::faults::INPUT_SEEK_LANDED_LATE.to_string());
            report.detail = format!("{}a stills run's seek landed past its first time\n", report.detail);
            return Ok(None);
        }
        Ok(Some(reached))
    }

    #[allow(clippy::too_many_arguments)]
    async fn spawn_pass(
        &self,
        h: &Arc<HeldJob>,
        run: u32,
        resolved: &guard::Command,
        identity: FfmpegIdentity,
        dialect: &Dialect,
        dir: &Path,
        source: &PassSource,
        report: &mut PassReport,
    ) -> anyhow::Result<scryer_transcode_command::progress::Progress> {
        let cache = h.source.cache().context("ffmpeg requires a file source")?;
        let d = dir.to_path_buf();
        tokio::task::spawn_blocking(move || private_dir(&d)).await??;
        self.log.with(Level::Info, "worker::pass", format!("ffmpeg {}", resolved.shown.join(" ")), vec![("run".into(), run.to_string())]);
        let mut cmd = probe::ffmpeg_command(&self.cfg.ffmpeg);
        cmd.args(&resolved.argv).current_dir(dir).stdout(if resolved.stdout { Stdio::piped() } else { Stdio::null() }).stderr(Stdio::piped());
        if self.cfg.nice {
            process::lower_priority(&mut cmd);
        }
        if let PassSource::Link { route, .. } = source {
            route.starting();
        }
        // ffmpeg dies with the worker on Linux and Windows. macOS cannot tie
        // it: an ffmpeg left behind by a killed worker loses its source with
        // the worker's loopback listener, so its next read fails and it
        // exits; until then it can still write into its run folder. The next
        // worker process removes run folders only at start, under the
        // scratch lock, and never reuses a run folder, so a late write lands
        // in a folder that is already unlinked or that nothing reads.
        let mut child = match process::start(&mut cmd) {
            Ok(c) => c,
            Err(StartError::Spawn(e)) => {
                report.end = PassEnd::PassWorkerError;
                report.detail = format!("could not start ffmpeg: {:?}", e.kind());
                return Ok(scryer_transcode_command::progress::Progress::default());
            }
            Err(StartError::Tie(e)) => {
                // Not tied, so it was killed: a killed worker could leave
                // this ffmpeg running.
                report.end = PassEnd::PassWorkerError;
                report.detail = format!("could not tie ffmpeg to the worker: {:?}", e.kind());
                return Ok(scryer_transcode_command::progress::Progress::default());
            }
        };
        if let (Some(pid), PassSource::Link { route, .. }) = (child.id(), source) {
            route.set_pid(pid);
        }
        report.ran = Some(Ran::new(&resolved.shown, identity));
        let list = resolved.segment_list;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take().expect("piped");
        let watch = PassWatch::default();
        let abort = CancellationToken::new();
        // Uploads stop when ffmpeg was stopped: what is left of the run is
        // not wanted.
        let quit = h.cancel.child_token();
        let stall = self.cfg.timeouts.pass_stall.max(Duration::from_secs(1));
        let job = h.job.as_str();

        let side = async {
            let Some(out) = stdout else { return Ok(None) };
            let mut out = Scanned::new(out, resolved.attachments);
            let r = match &h.side {
                SideOutput::Core => upload_side(&self.links, job, run, &mut out, &watch, &quit, stall).await.map(|(size, crc)| Some((size, crc, out.count()))),
                SideOutput::Piece(piece) => piece.write(&mut out, &watch, &quit).await.map(|_| None),
            };
            if r.is_err() {
                abort.cancel();
            }
            r
        };
        let segments = async {
            let site = UploadSegments { links: &self.links, job, run, dir, stop: &quit, limit: stall, cache, scratch: &self.cfg.scratch, kept: &self.kept };
            let how = SegmentWatch { list, poll: SEGMENT_POLL, floor_bytes: self.cfg.scratch_floor_bytes };
            let r = watch_segments(&site, how, &watch, &abort).await;
            if r.is_err() {
                abort.cancel();
            }
            r
        };
        // Cut when ffmpeg was stopped and did not end: its pipes stay open
        // while it is there.
        let cut = CancellationToken::new();
        let side = async {
            tokio::select! {
                r = side => r,
                _ = cut.cancelled() => Ok(None),
            }
        };
        let errors = async {
            tokio::select! {
                t = read_stderr(stderr, &watch, &self.log, dialect, job, run) => t,
                _ = cut.cancelled() => String::new(),
            }
        };
        let stop_wait = self.cfg.timeouts.stop_wait;
        // ffmpeg writes and reports nothing before it has opened its input.
        let opened = CancellationToken::new();
        let main = async {
            let mut encoded = EncodedReport::default();
            let watching = Supervision { cancel: &h.cancel, abort: &abort, quit: &quit, watch: &watch, stall, warmup: None };
            let s = supervise_within(
                &mut child,
                watching,
                stop_wait,
                || watch.activity(cache.served_bytes.load(Ordering::Relaxed)),
                || {
                    if watch.activity(0) != Activity::default() {
                        opened.cancel();
                    }
                    let (at, total_bytes) = match &h.side {
                        SideOutput::Core => (watch.furthest().out_time_us, None),
                        SideOutput::Piece(piece) => {
                            let (read, total) = piece.progress(cache.served_bytes.load(Ordering::Relaxed));
                            (i64::try_from(read).ok(), Some(total))
                        }
                    };
                    if let Some(at) = encoded.due(at, Instant::now()) {
                        let (encoded_us, read_bytes) = if total_bytes.is_some() { (0, Some(at)) } else { (at, None) };
                        self.notify(Notice::PassProgress { job: job.to_string(), run, encoded_us, read_bytes, total_bytes, reader_phase: None, reader: None });
                    }
                    std::future::ready(())
                },
            )
            .await;
            opened.cancel();
            if s.lingering {
                cut.cancel();
            }
            s
        };
        let (side_r, seg_r, tail, supervised, replaced) = tokio::join!(side, segments, errors, main, self.mapped_replaced(source, &opened, &quit, &abort));
        let reached = watch.furthest();
        let end = supervised.ended;
        report.peak_scratch_bytes = watch.peak_scratch.load(Ordering::Relaxed);
        report.exit_code = end.exit_code();
        if let Ended::Exited { success, code } = end {
            m::ffmpeg_exits(if success {
                "ok"
            } else if code.is_some() {
                "error"
            } else {
                "signal"
            })
            .inc();
        }
        let dropped = watch.stderr_unsent.load(Ordering::Relaxed);
        if dropped > 0 {
            self.log.job(Level::Info, "worker::pass", job, Some(run), format!("{dropped} bytes of ffmpeg output past the per-pass bound were not forwarded"));
        }
        let scratch_low = watch.scratch_low.load(Ordering::SeqCst);
        let source_failed = match source {
            PassSource::Link { route, .. } => route.source_failed(),
            PassSource::Mapped(o) => {
                // ffmpeg logged a failed read (it may still exit 0 with a
                // short output), the pass stalled, the path leads to another
                // file, or the file was removed or changed size: the mapped
                // read failed.
                let failed = replaced || watch.input_read_failed.load(Ordering::SeqCst) || matches!(end, Ended::Stalled) || self.mapped_changed(o).await;
                if failed {
                    h.mapped_failed.store(true, Ordering::SeqCst);
                    m::mapped_fallbacks(MappedFault::ReadFailed).inc();
                    if let Some(s) = &mut report.source {
                        s.fallback = Some(MappedFault::ReadFailed.code().into());
                    }
                    self.log.job(
                        Level::Warn,
                        "worker::pass",
                        job,
                        Some(run),
                        format!("the mapped source failed during the pass ({}); the job's later passes read over the link", MappedFault::ReadFailed.code()),
                    );
                }
                failed
            }
        };
        let seek_failed = watch.fault.get().copied() == Some(scryer_transcode_command::faults::INPUT_SEEK_FAILED);
        // Stopped for its source, ffmpeg was not stopped for an upload, and
        // the uploads that stopped with it did not fail.
        let (end, upload_failed) = match end {
            Ended::Aborted if replaced => (Ended::Exited { success: false, code: None }, false),
            end => (end, side_r.is_err() || seg_r.is_err()),
        };
        let around = Around { scratch_low, upload_failed, source_failed, seek_failed };
        let (mut end, mut note) = end_of(end, around, stall);
        if supervised.lingering {
            let (e, n) = lingering_end(end, stop_wait);
            end = e;
            note.push_str(&n);
            h.linger(Stuck::ffmpeg(child));
        }
        if end == PassEnd::PassDone
            && let Some(list) = list
        {
            let folder = dir.to_path_buf();
            let looked = tokio::task::spawn_blocking(move || all_segments_sent(&folder, list)).await;
            if let Err(left) = looked.unwrap_or(Err(SegmentsLeft::NotLooked)) {
                end = PassEnd::PassWorkerError;
                note.push_str(&format!("{left}\n"));
            }
        }
        report.end = end;
        if report.end == PassEnd::PassFfmpegFailed {
            report.fault = watch.fault.get().map(|code| code.to_string());
        }
        report.detail = format!("{}{note}", self.log.clean(&tail));
        if !matches!(report.end, PassEnd::PassDone | PassEnd::PassWorkerError | PassEnd::PassCancelled) {
            // The kept tail goes up as ffmpeg records even when the core
            // asked for less than debug.
            let lines: Vec<&str> = tail.lines().collect();
            for l in &lines[lines.len().saturating_sub(FAILURE_TAIL_LINES)..] {
                self.log.ffmpeg(Level::Warn, job, run, l, 0);
            }
        }
        if let Err(e) = &seg_r {
            report.detail.push_str(&format!("{e:#}\n"));
        }
        if let Err(e) = &side_r {
            report.detail.push_str(&format!("{e:#}\n"));
        }
        if report.end != PassEnd::PassDone {
            return Ok(reached);
        }
        // ffmpeg finished cleanly: the side stream is whole.
        if let Ok(Some((size, crc, attachments))) = side_r {
            if let Err(e) = self.links.finish(job, Target::Side { run }, size, crc, &quit, stall).await {
                report.end = PassEnd::PassUploadFailed;
                return Err(anyhow::Error::new(e).context(format!("finish r{run}-side")));
            }
            report.attachments = attachments;
        }
        Ok(reached)
    }
}

/// `d` cut to a random point in its upper half, so workers that lost the
/// core together do not redial together.
fn jitter(d: Duration) -> Duration {
    let r = u64::from_le_bytes(scryer_transcode_link::crypto::random::<8>()) % 1001;
    let half = d / 2;
    half + half.mul_f64(r as f64 / 1000.0)
}

/// The trial that runs: its id, what stops it, and its task. `cancelled` is
/// set as well when the core asked for the stop.
struct RunningTrial {
    id: String,
    stop: CancellationToken,
    cancelled: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

/// A push's kind for the control-push counter.
fn push_kind(p: &Push) -> &'static str {
    match p {
        Push::Job { .. } => "job",
        Push::Pass { .. } => "pass",
        Push::Cancel { .. } => "cancel",
        Push::Retain { .. } => "retain",
        Push::Recheck => "recheck",
        Push::LogLevel { .. } => "log_level",
        Push::ReleaseParked { .. } => "release_parked",
        Push::ReleaseReads { .. } => "release_reads",
        Push::Trial { .. } => "trial",
        Push::CancelTrial { .. } => "cancel_trial",
        Push::Eject { .. } => "eject",
        Push::KeyFiles { .. } => "key_files",
        Push::MakeMkvKey { .. } => "makemkv_key",
        Push::Unknown => "unknown",
    }
}

/// A pass's command, or a comparison's two.
enum Resolved {
    Pass(guard::Command),
    Compare(guard::CompareCommands),
    /// A preview's commands, run in order, each one's retry when it has one
    /// (in step), and the most files the last writes.
    Preview(Vec<guard::Command>, Vec<Option<guard::Command>>, u32),
}

/// Where a pass's ffmpeg reads the source: the job's loopback route (with
/// its URL), or the checked mapped file, held open for the after-pass check.
/// The worker never writes, moves or deletes the mapped file.
enum PassSource {
    Link { route: crate::loopback::RouteHandle, url: String },
    Mapped(Arc<mapped::Opened>),
}

/// When a pass's encoded time goes to the core: only once it rose, and at
/// most every [`PROGRESS_NOTICE_EVERY_SECS`].
#[derive(Debug, Default)]
struct EncodedReport {
    sent: Option<(u64, Instant)>,
}

impl EncodedReport {
    fn due(&mut self, out_time_us: Option<i64>, now: Instant) -> Option<u64> {
        let encoded = u64::try_from(out_time_us?).ok()?;
        let due = match self.sent {
            None => true,
            Some((last, at)) => encoded > last && now.duration_since(at) >= Duration::from_secs(PROGRESS_NOTICE_EVERY_SECS),
        };
        due.then(|| {
            self.sent = Some((encoded, now));
            encoded
        })
    }
}

/// Sends ffmpeg's standard-error lines up as records: errors and warnings
/// at their own level whenever that level is wanted, everything else at
/// debug. The dialect classifies each line once; nothing here reads
/// ffmpeg's text. A line goes up when it arrives; the same line repeated
/// back to back goes up once more, with the number of repeats, when a
/// different line (or the end) follows. At most [`FFMPEG_LOG_PER_PASS`]
/// bytes go up per pass; what is past it is counted.
struct StderrForward<'a> {
    log: &'a Logger,
    dialect: &'a Dialect,
    watch: &'a PassWatch,
    job: &'a str,
    run: u32,
    forwarded: u64,
    cap: u64,
    /// The last line sent, its level and how many times it came again since.
    last: Option<(Level, String, u64)>,
}

impl<'a> StderrForward<'a> {
    fn new(log: &'a Logger, dialect: &'a Dialect, watch: &'a PassWatch, job: &'a str, run: u32) -> Self {
        Self { log, dialect, watch, job, run, forwarded: 0, cap: FFMPEG_LOG_PER_PASS, last: None }
    }

    fn line(&mut self, l: &str) {
        if let Some(code) = self.dialect.fault(l) {
            let _ = self.watch.fault.set(code);
        }
        let (level, text) = self.dialect.classify_log(l);
        // Whatever level the core asked for: ffmpeg says a read of its
        // input failed, which it otherwise only shows as a short output.
        if self.dialect.read_failed(level, &text) {
            self.watch.input_read_failed.store(true, Ordering::SeqCst);
        }
        let level = match level {
            LogLevel::Error => Level::Error,
            LogLevel::Warn => Level::Warn,
            LogLevel::Debug => Level::Debug,
        };
        if !self.log.enabled(level) {
            return;
        }
        if let Some((ll, lt, n)) = &mut self.last
            && *ll == level
            && *lt == text
        {
            *n += 1;
            return;
        }
        self.flush();
        self.send(level, &text, 0);
        self.last = Some((level, text, 0));
    }

    /// Sends the repeats of the last line, if it came again.
    fn flush(&mut self) {
        if let Some((level, text, n)) = self.last.take()
            && n > 0
        {
            self.send(level, &text, n);
        }
    }

    fn send(&mut self, level: Level, text: &str, repeats: u64) {
        if self.forwarded + text.len() as u64 > self.cap {
            self.watch.stderr_unsent.fetch_add(text.len() as u64 * repeats.max(1), Ordering::Relaxed);
            return;
        }
        self.forwarded += text.len() as u64;
        match level {
            Level::Error => m::ffmpeg_lines("error").inc(),
            Level::Warn => m::ffmpeg_lines("warn").inc(),
            Level::Info | Level::Debug | Level::Trace | Level::Unknown => {}
        }
        self.log.ffmpeg(level, self.job, self.run, text, repeats);
    }
}

/// Forward ffmpeg's standard error (see [`StderrForward`]) and keep its
/// tail for the report. Lines are cut at [`STDERR_LINE`] bytes. The
/// `-progress` report lines go to `watch` only: they are neither forwarded
/// nor kept.
async fn read_stderr(stderr: tokio::process::ChildStderr, watch: &PassWatch, log: &Logger, dialect: &Dialect, job: &str, run: u32) -> String {
    let mut fwd = StderrForward::new(log, dialect, watch, job, run);
    let (_, tail) = read_log(stderr, LineCut::Split(STDERR_LINE), watch, |l| fwd.line(l)).await;
    fwd.flush();
    tail
}

/// Forward ffmpeg's standard output to the core in order, one block at a
/// time (the core keeps it as a prefix). At most one block and one read
/// are held. Returns the bytes sent and their CRC64-NVMe; the caller
/// finishes the upload only when ffmpeg succeeded. A block whose connection
/// failed is sent again on the next link ([`Links::put_block`]).
async fn upload_side(
    links: &Links,
    job: &str,
    run: u32,
    mut out: impl tokio::io::AsyncRead + Unpin,
    watch: &PassWatch,
    stop: &CancellationToken,
    limit: Duration,
) -> anyhow::Result<(u64, u64)> {
    let mut digest = crc_turbo::Digest::new(crc_turbo::CrcAlgorithm::Crc64Nvme);
    let mut sent = 0u64;
    let mut pending = BytesMut::with_capacity(UPLOAD_BLOCK + UNIT as usize);
    let mut chunk = vec![0u8; UNIT as usize];
    let mut eof = false;
    // A steady low-rate stream is sent within SIDE_MAX_AGE, not held until a
    // full block, so a lost run keeps what it produced.
    let mut oldest: Option<Instant> = None;
    while !eof || !pending.is_empty() {
        let mut flush = eof;
        if !eof {
            match tokio::time::timeout(SIDE_FLUSH, out.read(&mut chunk)).await {
                Ok(Ok(0)) => {
                    eof = true;
                    flush = true;
                }
                Ok(Ok(n)) => {
                    oldest.get_or_insert_with(Instant::now);
                    pending.extend_from_slice(&chunk[..n]);
                    watch.side_bytes.fetch_add(n as u64, Ordering::Relaxed);
                }
                Ok(Err(e)) => return Err(e.into()),
                Err(_) => flush = true,
            }
        }
        let aged = oldest.is_some_and(|t| t.elapsed() >= SIDE_MAX_AGE);
        if pending.is_empty() || !(flush || aged || pending.len() >= UPLOAD_BLOCK) {
            continue;
        }
        let n = pending.len().min(UPLOAD_BLOCK);
        let block = pending.split_to(n).freeze();
        digest.update(&block);
        let c = crc64(&block);
        links
            .put_block(job, Target::Side { run }, Block { offset: sent, data: block, crc: c }, stop, limit)
            .await
            .with_context(|| format!("side block at {sent}"))?;
        sent += n as u64;
        oldest = if pending.is_empty() { None } else { Some(Instant::now()) };
    }
    Ok((sent, digest.finalize()))
}

/// The worker's run folder as a [`SegmentSite`]: each closed segment is
/// uploaded to the core and, once the core accepted it, removed from the
/// run folder. A segment the core says the source can be released up to
/// moves the cache's hold byte; while none is closed and waiting to go up,
/// as in a pass that writes no segments, a hold that reads wait on is let go.
struct UploadSegments<'a> {
    links: &'a Arc<Links>,
    job: &'a str,
    run: u32,
    dir: &'a Path,
    stop: &'a CancellationToken,
    limit: Duration,
    cache: &'a Arc<JobCache>,
    scratch: &'a Path,
    kept: &'a Arc<kept::KeptReads>,
}

impl SegmentSite for UploadSegments<'_> {
    async fn read_list(&self, list: &str) -> String {
        tokio::fs::read_to_string(self.dir.join(list)).await.unwrap_or_default()
    }

    fn closed_waiting(&self, waiting: usize) {
        self.cache.release_if_stuck(waiting);
    }

    async fn take(&self, index: u32, name: &str) -> anyhow::Result<u64> {
        let path = self.dir.join(name);
        let size = tokio::fs::metadata(&path).await.map(|m| m.len()).unwrap_or(0);
        let keep = self.links.upload(self.job, Target::Video { run: self.run, index }, &path, self.stop, self.limit).await?;
        if keep.is_some() {
            self.cache.set_hold_byte(keep);
        }
        // The core accepted it: it leaves the run folder.
        tokio::fs::remove_file(&path).await?;
        m::segments_uploaded().inc();
        Ok(size)
    }

    async fn measure(&self, free: bool) -> (u64, Option<u64>) {
        let (d, scratch) = (self.dir.to_path_buf(), self.scratch.to_path_buf());
        tokio::task::spawn_blocking(move || (dir_bytes(&d), if free { sysinfo::disk_space(&scratch).map(|s| s.1) } else { None })).await.unwrap_or((0, None))
    }

    /// Disc reads kept for later make way before the encode is stopped.
    async fn make_room(&self, need: u64) -> Option<u64> {
        let (kept, scratch) = (self.kept.clone(), self.scratch.to_path_buf());
        tokio::task::spawn_blocking(move || kept.make_room(need, || sysinfo::disk_space(&scratch).map(|s| s.1))).await.ok().flatten()
    }
}

/// Why the segments of an ffmpeg that ended well are not known to be with
/// the core, all of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SegmentsLeft {
    /// The segment list cannot be read.
    List(std::io::ErrorKind),
    /// The segment list ends within a row.
    ListCut,
    /// The run folder cannot be read.
    Folder(std::io::ErrorKind),
    /// This segment is still in the run folder.
    Unsent(u32),
    /// The look itself stopped.
    NotLooked,
}

impl std::fmt::Display for SegmentsLeft {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::List(kind) => write!(f, "ffmpeg ended, and its segment list could not be read: {kind:?}"),
            Self::ListCut => f.write_str("ffmpeg ended, and the last row of its segment list is not whole"),
            Self::Folder(kind) => write!(f, "ffmpeg ended, and its run folder could not be read: {kind:?}"),
            Self::Unsent(index) => write!(f, "ffmpeg ended, and segment {index} was not in its list and not sent"),
            Self::NotLooked => f.write_str("ffmpeg ended, and its run folder could not be looked at"),
        }
    }
}

/// After ffmpeg ended well and what `list` names was sent and removed from
/// the run folder `dir`: the list is whole, and no segment is left. Blocking.
fn all_segments_sent(dir: &Path, list: &str) -> Result<(), SegmentsLeft> {
    let rows = std::fs::read(dir.join(list)).map_err(|e| SegmentsLeft::List(e.kind()))?;
    if rows.last().is_some_and(|last| *last != b'\n') {
        return Err(SegmentsLeft::ListCut);
    }
    let folder = |e: std::io::Error| SegmentsLeft::Folder(e.kind());
    for entry in std::fs::read_dir(dir).map_err(folder)? {
        let name = entry.map_err(folder)?.file_name();
        if let Some(index) = name.to_str().and_then(scryer_transcode_command::segments::segment_index) {
            return Err(SegmentsLeft::Unsent(index));
        }
    }
    Ok(())
}

/// Cancel `token` on SIGTERM, Ctrl-C, or (on Windows) the console's close,
/// log-off, shutdown and break events. The worker then stops taking work,
/// stops ffmpeg, reports the pass cancelled and sends its logs.
pub fn cancel_on_signal(token: CancellationToken) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) else { return };
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        }
        #[cfg(windows)]
        {
            use tokio::signal::windows;
            match (windows::ctrl_close(), windows::ctrl_shutdown(), windows::ctrl_logoff(), windows::ctrl_break()) {
                (Ok(mut close), Ok(mut shutdown), Ok(mut logoff), Ok(mut brk)) => {
                    tokio::select! {
                        _ = close.recv() => {}
                        _ = shutdown.recv() => {}
                        _ = logoff.recv() => {}
                        _ = brk.recv() => {}
                        _ = tokio::signal::ctrl_c() => {}
                    }
                }
                _ => {
                    let _ = tokio::signal::ctrl_c().await;
                }
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        token.cancel();
    });
}

/// Why a pass's fields were not measured.
enum Measured {
    /// The pass cannot read them here (a filter or the null muxer missing).
    Refused(guard::Refusal),
    /// The pass was cancelled, or the worker is stopping.
    Cancelled,
    /// The samples did not finish within [`crate::config::Timeouts::field_scan`].
    OutOfTime,
    /// ffmpeg did not run, or its output could not be read.
    Failed(scryer_transcode_link::checkin::ProbeFailure),
}

impl From<probe::FieldReadStop> for Measured {
    fn from(stop: probe::FieldReadStop) -> Self {
        match stop {
            probe::FieldReadStop::Cancelled => Self::Cancelled,
            probe::FieldReadStop::OutOfTime => Self::OutOfTime,
            probe::FieldReadStop::Failed(e) => Self::Failed(e),
        }
    }
}

/// What a menu text pass's pictures and areas say, its runs one after the
/// other within `bound`. A cancel ends the ffmpeg at once
/// ([`probe::field_read`]). A page's clip that ffmpeg reads but cannot
/// decode leaves its own areas [`PictureText::Failed`]; a reel that does
/// not decode, or a source that cannot be read, fails the pass.
async fn read_menu_text(
    ffmpeg: &Path,
    spec: &guard::PassSpec,
    ctx: &PassContext<'_>,
    muxers: Option<&[String]>,
    route: Option<&crate::loopback::RouteHandle>,
    cancel: &CancellationToken,
    bound: Duration,
) -> Result<Vec<PictureText>, Measured> {
    let runs = scryer_transcode_command::translate_menu_text(spec, ctx, muxers).map_err(Measured::Refused)?;
    let deadline = tokio::time::Instant::now() + bound;
    let mut texts = vec![PictureText::Failed; spec.menu_text.as_ref().map_or(0, |t| t.readings())];
    for run in runs {
        match probe::field_read(ffmpeg, &run.command.argv, scryer_transcode_command::menu_text::MAX_MENU_TEXT_OUTPUT, route, cancel, deadline).await {
            Ok(out) => run.read(&out, &mut texts),
            Err(probe::FieldReadStop::Failed(scryer_transcode_link::checkin::ProbeFailure::ExitedNonZero)) if run.frame => {}
            Err(stop) => return Err(stop.into()),
        }
    }
    Ok(texts)
}

/// The samples of a pass's video ([`scryer_transcode_command::field_scan`]):
/// its first frame's time, then [`scryer_transcode_command::field_scan::FIRST_SPANS`],
/// then [`scryer_transcode_command::field_scan::MORE_SPANS`] when the first
/// are not enough. One ffmpeg at a time; at most
/// [`scryer_transcode_command::field_scan::MAX_SPANS`]` + 1` runs, all of
/// them within `bound` together. A cancel of `cancel` (the job's token, a
/// child of the worker's shutdown) ends the running read's ffmpeg and the
/// scan at once ([`probe::field_read`]).
///
/// With `film_times`, a pass that asks for film's rate: a source its samples
/// show to be a soft telecine then has every frame's time read
/// ([`film_rate`]), within that bound. The count beside the scan is of the
/// frames that read took.
#[allow(clippy::too_many_arguments)]
async fn measure_fields(
    ffmpeg: &Path,
    spec: &guard::PassSpec,
    ctx: &PassContext<'_>,
    muxers: Option<&[String]>,
    duration_us: u64,
    route: Option<&crate::loopback::RouteHandle>,
    cancel: &CancellationToken,
    bound: Duration,
    film_times: Option<Duration>,
) -> Result<(scryer_transcode_command::field_scan::FieldScan, u64), Measured> {
    use scryer_transcode_command::FieldRead;
    use scryer_transcode_command::field_scan::{FieldClass, FieldScan, next_spans, read_span};
    let deadline = tokio::time::Instant::now() + bound;
    let run = |read: FieldRead| async move {
        let c = scryer_transcode_command::translate_field_scan(spec, ctx, muxers, read).map_err(Measured::Refused)?;
        probe::field_read(ffmpeg, &c.argv, scryer_transcode_command::field_scan::MAX_SPAN_OUTPUT, route, cancel, deadline).await.map_err(Measured::from)
    };
    let first_frame_us = read_span(0, &run(FieldRead::FirstFrame).await?).first_frame_us;
    let mut spans = Vec::new();
    loop {
        let starts = next_spans(duration_us, &spans);
        if starts.is_empty() {
            break;
        }
        for start_us in starts {
            spans.push(read_span(start_us, &run(FieldRead::Span { start_us }).await?));
        }
    }
    let mut scan = FieldScan::of(first_frame_us, spans);
    let mut film_frames = 0;
    if let (Some(bound), FieldClass::SoftTelecine) = (film_times, scan.class) {
        let (outcome, frames) = film_rate(ffmpeg, spec, ctx, muxers, first_frame_us, route, cancel, bound).await?;
        (scan.film_rate, film_frames) = (Some(outcome), frames);
    }
    Ok((scan, film_frames))
}

/// The log's line for a field scan that took `wall`, whose pass `asked` for
/// film's rate or not and which read `film_frames` for it: what it found, and
/// nothing of the source's name.
fn field_scan_line(scan: &scryer_transcode_command::field_scan::FieldScan, asked: bool, film_frames: u64, wall: Duration) -> String {
    use scryer_transcode_command::field_scan::FilmRateOutcome;
    let rate = match scan.film_rate {
        Some(FilmRateOutcome::Applied) => "applied".to_string(),
        Some(FilmRateOutcome::Kept { why, frame: Some(frame) }) => format!("not given, its own times kept ({}, at frame {frame})", why.code()),
        Some(FilmRateOutcome::Kept { why, frame: None }) => format!("not given, its own times kept ({})", why.code()),
        Some(FilmRateOutcome::Unknown) => "unknown".to_string(),
        None if asked => "not for this class".to_string(),
        None => "not asked for".to_string(),
    };
    let sampled = scan.spans.iter().fold(0, |n: u64, span| n.saturating_add(span.frames.into()));
    format!(
        "the source's fields are {}, film's rate {rate}; {sampled} frames sampled in {} spans and {film_frames} read for the rate, in {} ms",
        scan.class.code(),
        scan.spans.len(),
        wall.as_millis()
    )
}

/// Whether a soft telecine goes to film's rate: one read of every frame's
/// time, ended at the first that does not fit
/// ([`scryer_transcode_command::field_scan::FilmTimes`]). A read that does
/// not finish within `bound` keeps the source's times, as a frame that does
/// not fit does; one that fails, fails the pass as a sample's does. A
/// comparison is not read: it keeps its copy's times. The count beside the
/// outcome is of the frames read.
#[allow(clippy::too_many_arguments)]
async fn film_rate(
    ffmpeg: &Path,
    spec: &guard::PassSpec,
    ctx: &PassContext<'_>,
    muxers: Option<&[String]>,
    first_frame_us: Option<u64>,
    route: Option<&crate::loopback::RouteHandle>,
    cancel: &CancellationToken,
    bound: Duration,
) -> Result<(scryer_transcode_command::field_scan::FilmRateOutcome, u64), Measured> {
    use scryer_transcode_command::field_scan::{FilmRateOutcome, FilmTimes, KeptTimes};
    if spec.kind == PassKind::Compare {
        return Ok((FilmRateOutcome::kept(KeptTimes::Comparison), 0));
    }
    let Some(first_frame_us) = first_frame_us else {
        return Ok((FilmRateOutcome::kept(KeptTimes::NoFirstFrame), 0));
    };
    let c = scryer_transcode_command::translate_field_scan(spec, ctx, muxers, scryer_transcode_command::FieldRead::EveryTime).map_err(Measured::Refused)?;
    let deadline = tokio::time::Instant::now() + bound;
    let mut times = FilmTimes::new(first_frame_us);
    let read = probe::field_read_to(ffmpeg, &c.argv, route, cancel, deadline, |print| times.push(print)).await;
    let frames = times.frames();
    match read {
        Ok(()) => Ok((times.finish(), frames)),
        Err(probe::FieldReadStop::OutOfTime) => Ok((FilmRateOutcome::kept(KeptTimes::OutOfTime), frames)),
        Err(stop) => Err(stop.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scryer_transcode_command::ForkLevel;

    struct NoSource;
    impl SourceRead for NoSource {
        fn read<'a>(&'a self, _: &'a str, _: u64, _: u64) -> crate::cache::BoxFuture<'a, anyhow::Result<Bytes>> {
            Box::pin(async { bail!("not asked for") })
        }
    }

    #[test]
    fn a_field_scans_line_says_its_outcome_the_frames_read_and_the_time() {
        use scryer_transcode_command::field_scan::{FieldClass, FieldScan, FilmRateOutcome, KeptTimes};
        let line = |class, film_rate, asked, frames| {
            let scan = FieldScan { class, first_frame_us: Some(0), spans: vec![], film_rate };
            field_scan_line(&scan, asked, frames, Duration::from_millis(61_250))
        };
        let soft = FieldClass::SoftTelecine;
        let read = |n: u64| format!("; 0 frames sampled in 0 spans and {n} read for the rate, in 61250 ms");
        let late = FilmRateOutcome::Kept { why: KeptTimes::UnevenStep, frame: Some(1_300) };
        let cases = [
            (soft, Some(FilmRateOutcome::Applied), true, 1_440, "soft_telecine, film's rate applied"),
            (soft, Some(late), true, 1_301, "soft_telecine, film's rate not given, its own times kept (uneven_step, at frame 1300)"),
            (soft, Some(FilmRateOutcome::kept(KeptTimes::OutOfTime)), true, 7, "soft_telecine, film's rate not given, its own times kept (out_of_time)"),
            (soft, Some(FilmRateOutcome::Unknown), true, 7, "soft_telecine, film's rate unknown"),
            (soft, None, false, 0, "soft_telecine, film's rate not asked for"),
            (FieldClass::Interlaced, None, true, 0, "interlaced, film's rate not for this class"),
        ];
        for (class, film_rate, asked, frames, said) in cases {
            assert_eq!(line(class, film_rate, asked, frames), format!("the source's fields are {said}{}", read(frames)));
        }
    }

    /// An encode beside reads kept for later: a scratch that has room keeps
    /// them all, one that falls below its floor gives up the longest unused
    /// and no more, and the encode goes on. When all of them would not be
    /// enough none goes, and it is stopped.
    #[tokio::test]
    async fn an_encode_short_of_room_takes_it_from_the_reads_kept_for_later() {
        const FLOOR: u64 = 10;
        // Free beside the reads, and whether the older read, the newer one and
        // the encode are still there.
        for (case, free, left) in [("fits", 10, (true, true, true)), ("short", 9, (false, true, true)), ("hopeless", 1, (true, true, false))] {
            let scratch = std::env::temp_dir().join(format!("scryer-worker-room-{}-{case}", std::process::id()));
            let _ = std::fs::remove_dir_all(&scratch);
            let read = |n: u64| scratch.join("kept").join(format!("{n:032x}"));
            let now = crate::logging::now_ms();
            for n in [1, 2] {
                std::fs::create_dir_all(read(n)).unwrap();
                std::fs::write(read(n).join("f0"), [0; 3]).unwrap();
                let json = format!(
                    r#"{{"used_ms":{},"keep_secs":86400,"reader":{},"files":{{"0":{{"size":3,"crc":0,"damage":"none"}}}}}}"#,
                    now - 10_000 + n,
                    serde_json::to_string(&scryer_transcode_command::ReaderKind::FreeMkv).unwrap()
                );
                std::fs::write(read(n).join("read.json"), json).unwrap();
            }
            private_dir(&scratch.join("kept")).unwrap();
            for n in [1, 2] {
                private_dir(&read(n)).unwrap();
            }
            let run = scratch.join("run");
            std::fs::create_dir(&run).unwrap();
            let kept = Arc::new(kept::KeptReads::load(&scratch));
            assert_eq!(kept.idle_bytes(), 6, "{case}");
            let gone = [read(1), read(2)];
            crate::fault::set_free(&scratch, move || free + 3 * gone.iter().filter(|r| !r.exists()).count() as u64);

            let bounds = CacheBounds { cap_units: 16, slice_units: 16, data_wait: Duration::from_secs(30), local: false, floor_bytes: 0 };
            let cache = JobCache::new("job-1", "h", UNIT, bounds, scratch.join("s"), Arc::new(NoSource), Logger::quiet());
            let (links, stop, abort, watch) = (Arc::new(Links::default()), CancellationToken::new(), CancellationToken::new(), PassWatch::default());
            let site =
                UploadSegments { links: &links, job: "job-1", run: 1, dir: &run, stop: &stop, limit: LIMIT, cache: &cache, scratch: &scratch, kept: &kept };
            let how = SegmentWatch { list: None, poll: LIMIT, floor_bytes: FLOOR };
            // The first look is at an encode that runs.
            let looks = async {
                while watch.peak_scratch.load(Ordering::Relaxed) == 0 && !abort.is_cancelled() {
                    tokio::task::yield_now().await;
                }
                watch.exited.store(true, Ordering::SeqCst);
                watch.exit.notify_one();
            };
            std::fs::write(run.join("v0000.mkv"), b"x").unwrap();
            let (r, ()) = tokio::time::timeout(LIMIT, async { tokio::join!(watch_segments(&site, how, &watch, &abort), looks) }).await.unwrap();
            r.unwrap();
            assert_eq!((read(1).exists(), read(2).exists(), !abort.is_cancelled()), left, "{case}");
            assert_eq!(watch.scratch_low.load(Ordering::SeqCst), !left.2, "{case}");
            assert!(run.join("v0000.mkv").exists());
            std::fs::remove_dir_all(&scratch).unwrap();
        }
    }

    /// A source of zeros.
    struct Zeros;
    impl SourceRead for Zeros {
        fn read<'a>(&'a self, _: &'a str, _: u64, length: u64) -> crate::cache::BoxFuture<'a, anyhow::Result<Bytes>> {
            Box::pin(async move { Ok(Bytes::from(vec![0; length as usize])) })
        }
    }

    /// A pass that writes no segments (a copy of streams) confirms none, so
    /// the hold it starts with never moves. It still reads a source longer
    /// than the hold may keep on scratch.
    #[tokio::test]
    async fn a_pass_without_segments_reads_past_the_hold() {
        let scratch = crate::testutil::temp("hold-without-segments");
        let run = scratch.join("run");
        std::fs::create_dir_all(&run).unwrap();
        let bounds = CacheBounds { cap_units: 16, slice_units: 16, data_wait: Duration::from_secs(30), local: false, floor_bytes: 0 };
        let units = 2 * crate::cache::hold_cap(bounds.cap_units, bounds.slice_units) as u64;
        let cache = JobCache::new("job-1", "h", units * UNIT, bounds, scratch.join("s"), Arc::new(Zeros), Logger::quiet());
        cache.set_hold_byte(Some(0));
        let (links, stop, abort, watch) = (Arc::new(Links::default()), CancellationToken::new(), CancellationToken::new(), PassWatch::default());
        let kept = Arc::new(kept::KeptReads::load(&scratch));
        let site = UploadSegments { links: &links, job: "job-1", run: 1, dir: &run, stop: &stop, limit: LIMIT, cache: &cache, scratch: &scratch, kept: &kept };
        let how = SegmentWatch { list: None, poll: Duration::from_millis(1), floor_bytes: 0 };
        let read = async {
            let mut read = Ok(());
            for u in 0..units {
                if let Err(e) = cache.get(u).await {
                    read = Err(e);
                    break;
                }
            }
            watch.exited.store(true, Ordering::SeqCst);
            watch.exit.notify_one();
            read
        };
        let (watched, read) = tokio::time::timeout(LIMIT, async { tokio::join!(watch_segments(&site, how, &watch, &abort), read) }).await.unwrap();
        watched.unwrap();
        read.unwrap();
        // The cache's writers and its own removal of its folder have ended.
        tokio::time::timeout(LIMIT, cache.close(true).unwrap()).await.unwrap().unwrap();
        std::fs::remove_dir_all(&scratch).unwrap();
    }

    const LIMIT: Duration = Duration::from_secs(60);

    #[test]
    fn a_trial_end_is_made_fit_for_its_notice() {
        use scryer_transcode_command::trial::TRIAL_LOG_KEEP;
        use scryer_transcode_link::messages::encode_notice;
        let long = format!("{}\n[error] \u{1b}[31mlast\n", "[info] line\n".repeat(1000));
        let end = sendable(TrialEnd::Failed { exit_code: Some(1), log_tail: long });
        let TrialEnd::Failed { log_tail, .. } = &end else { panic!("{end:?}") };
        assert!(log_tail.len() <= TRIAL_LOG_KEEP);
        assert!(log_tail.starts_with("[info] line\n"), "starts at a line: {log_tail:?}");
        assert!(log_tail.ends_with("[error] \u{fffd}[31mlast\n"), "{log_tail:?}");
        assert!(encode_notice(&Notice::TrialEnded { trial: "t".into(), end }).is_ok());
        let end = sendable(TrialEnd::Refused { code: "GUARD_X".into(), detail: "a\nb".into(), argument: Some("x".repeat(9000)), accepted: None });
        assert!(encode_notice(&Notice::TrialEnded { trial: "t".into(), end }).is_ok());
    }

    #[tokio::test]
    async fn unavailable_resources_leave_the_encoder_and_its_cache_alone() {
        use scryer_transcode_link::messages::{DriveSource, NoticeReader};

        let dir = crate::testutil::temp("unavailable-resources");
        let cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), dir.join("missing-ffmpeg"));
        let stop = CancellationToken::new();
        tokio::time::timeout(Duration::from_secs(60), async {
            let worker = Worker::new(cfg, Logger::quiet(), stop.clone()).await.unwrap();
            let (tx, mut rx) = mpsc::channel(8);
            *worker.notices.locked() = Some(tx);
            let mut notices = NoticeReader::default();
            let job = |name: &str, resource: Option<&str>, drive: Option<DriveSource>| Push::Job {
                title: None,
                kept: None,
                job: name.into(),
                resource: resource.map(String::from),
                handle: if drive.is_some() { String::new() } else { name.into() },
                size: if drive.is_some() { 0 } else { 1 },
                prefetch: vec![],
                slice_units: None,
                drive,
            };
            worker.on_job_push(job("encode", None, None), Bytes::new()).await;
            let drive = DriveSource { drive: "slot".into(), generation: 1, fingerprint: None };
            for (name, resource, drive) in [("read", "drive:slot", Some(drive)), ("still", "preview", None), ("extra", "extra", None)] {
                worker.on_job_push(job(name, Some(resource), drive), Bytes::new()).await;
                notices.feed(&rx.recv().await.unwrap());
                assert_eq!(notices.next_notice().unwrap(), Some(Notice::JobRefused { job: name.into(), reason: JobRefusal::ResourceUnavailable, held: None }));
            }
            // Malformed drive pushes are refused one by one.
            let mut malformed = job("bad-read", Some("drive:slot"), Some(DriveSource { drive: "slot".into(), generation: 1, fingerprint: None }));
            if let Push::Job { handle, .. } = &mut malformed {
                *handle = "file".into();
            }
            worker.on_job_push(malformed, Bytes::new()).await;
            notices.feed(&rx.recv().await.unwrap());
            assert_eq!(
                notices.next_notice().unwrap(),
                Some(Notice::JobRefused { job: "bad-read".into(), reason: JobRefusal::ResourceUnavailable, held: None })
            );
            worker.on_job_push(Push::Eject { drive: "../slot".into(), generation: 1, request: "bad".into() }, Bytes::new()).await;
            notices.feed(&rx.recv().await.unwrap());
            assert!(matches!(notices.next_notice().unwrap(), Some(Notice::Ejected { request, ok: false, .. }) if request == "bad"));
            worker.on_job_push(Push::Eject { drive: "slot".into(), generation: 1, request: "request".into() }, Bytes::new()).await;
            notices.feed(&rx.recv().await.unwrap());
            assert_eq!(notices.next_notice().unwrap(), Some(Notice::ejected("request".into(), Err(EjectRefusal::Disabled))));
            let checkin = worker.checkin().await;
            assert!(checkin.optical.is_none() && checkin.optical_off);
            assert_eq!(checkin.status.job, JobState::Running { job: "encode".into(), run: None });
            assert_eq!(checkin.status.jobs, [checkin.status.job]);
            assert_eq!(worker.caches.locked().len(), 1);
            // Any other build does no preview, and neither does an older one
            // of Scryer's own.
            let of = |found, fork: Option<u32>| Ffmpeg { found, fork: fork.map(ForkLevel), ..Ffmpeg::missing(checkin::FfmpegSource::Path) };
            let level = ForkLevel::DISC_AND_MENU_WORK.0;
            for (name, ffmpeg) in [("missing", of(false, None)), ("outside", of(true, None)), ("older", of(true, Some(level - 1)))] {
                worker.facts.locked().probed.ffmpeg = Some(ffmpeg);
                worker.on_job_push(job(name, Some(PREVIEW), None), Bytes::new()).await;
                notices.feed(&rx.recv().await.unwrap());
                assert_eq!(notices.next_notice().unwrap(), Some(Notice::JobRefused { job: name.into(), reason: JobRefusal::FfmpegBuild, held: None }));
            }
            // At the level it does, with disc reading off.
            worker.facts.locked().probed.ffmpeg = Some(of(true, Some(level)));
            worker.on_job_push(job("still", Some(PREVIEW), None), Bytes::new()).await;
            let held = worker.held.locked().job("still").expect("the job is held");
            assert_eq!(worker.caches.locked().len(), 2);
            // The build changed after the job was taken: its passes are not
            // run.
            worker.facts.locked().probed.ffmpeg = Some(of(true, None));
            for kind in ["stills", "disc_navigation", "title_build"] {
                let spec: PassSpec = serde_json::from_value(serde_json::json!({"kind": kind})).unwrap();
                let mut report = unfinished(PassEnd::PassWorkerError);
                worker.run_pass(&held, 1, &spec, (None, None, None, MenuAsked::default()), &dir.join("run"), &mut report, &Mutex::default()).await;
                let refused = (PassEnd::PassRefused, Some(scryer_transcode_command::codes::FFMPEG_BUILD));
                assert_eq!((report.end, report.guard.as_deref()), refused, "{kind}");
            }
            worker.drop_job("still").await;
            worker.drop_job("encode").await;
            stop.cancel();
        })
        .await
        .expect("resource refusals arrived");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn concurrent_jobs_retain_their_runs_and_release_only_their_own_resource() {
        use scryer_transcode_command::{SideTrack, Source, SourceFormat};
        use scryer_transcode_link::messages::NoticeReader;

        let dir = crate::testutil::temp("concurrent-jobs");
        let cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), dir.join("missing-ffmpeg"));
        let stop = CancellationToken::new();
        tokio::time::timeout(Duration::from_secs(60), async {
            let worker = Worker::new(cfg, Logger::quiet(), stop.clone()).await.unwrap();
            let (tx, mut rx) = mpsc::channel(8);
            *worker.notices.locked() = Some(tx);
            let mut notices = NoticeReader::default();
            let spec = PassSpec {
                threads: None,
                source: Some(Source { format: SourceFormat::Matroska, seek_cs: 0, probe: None, video_codec: None }),
                video: None,
                tracks: vec![SideTrack::copy(0)],
                attachments: false,
                covers: false,
                kind: Default::default(),
                audio_arguments: Vec::new(),
                length_us: None,
                compare: None,
                disc_read: None,
                title_read: None,
                range_read: None,
                stills: None,
                preview_clip: None,
                menu_text: None,
            };
            let jobs = [(ENCODER, "encode", 3), ("preview", "still", 7)];
            for (resource, job, run) in jobs {
                // Exercise the scheduler with a synthetic second resource
                // without advertising preview support to a real peer.
                worker.take_job(resource, job.into(), None, None, job.into(), 1, &[], None, &Bytes::new()).await;
                let started = Arc::new(Notify::new());
                crate::fault::inject(job, crate::fault::Fault::HoldUntilCancelled(started.clone()), 1);
                let pass = Push::Pass {
                    menu_language: None,
                    early_previews: false,
                    title: None,
                    job: job.into(),
                    run,
                    spec: Box::new(spec.clone()),
                    keep_from: None,
                    mapped: None,
                    resume: None,
                };
                worker.on_job_push(pass, Bytes::new()).await;
                started.notified().await;
                let run_dir = worker.job_dir(job).join(format!("run-{run}"));
                std::fs::create_dir_all(&run_dir).unwrap();
                std::fs::write(run_dir.join("output.part"), job).unwrap();
            }
            assert!(*worker.busy.borrow());
            worker.take_job("preview", "other".into(), None, None, "other".into(), 1, &[], None, &Bytes::new()).await;
            notices.feed(&rx.recv().await.unwrap());
            assert_eq!(
                notices.next_notice().unwrap(),
                Some(Notice::JobRefused { job: "other".into(), reason: JobRefusal::WorkerHoldsAnother, held: Some("still".into()) })
            );
            worker.retain(vec!["encode".into(), "still".into()]).await;
            for (resource, job, run) in jobs {
                worker.take_job(resource, job.into(), None, None, job.into(), 1, &[], None, &Bytes::new()).await;
                let part = worker.job_dir(job).join(format!("run-{run}/output.part"));
                assert_eq!(std::fs::read_to_string(part).unwrap(), job);
                assert_eq!(worker.ledger.locked().attempts.get(job), Some(&run));
            }
            let status = worker.status().await;
            let encode = JobState::Running { job: "encode".into(), run: Some(3) };
            let preview = JobState::Running { job: "still".into(), run: Some(7) };
            assert_eq!(status.job, encode);
            assert_eq!(status.jobs, [encode, preview.clone()]);
            worker.retain(vec!["still".into()]).await;
            let status = worker.status().await;
            assert_eq!(status.job, JobState::Idle);
            assert_eq!(status.jobs, [preview]);
            assert!(!*worker.busy.borrow());
            assert!(!worker.job_dir("encode").exists());
            assert!(worker.job_dir("still").join("run-7/output.part").exists());
            worker.drop_job("still").await;
            assert!(worker.status().await.jobs.is_empty());
            assert!(worker.ledger.locked().attempts.is_empty());
            stop.cancel();
            worker.stopping().await;
        })
        .await
        .expect("concurrent passes stopped");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_job_pushed_again_is_taken_again_and_retain_does_not_wait_on_a_cancelled_one() {
        use scryer_transcode_command::{SideTrack, Source, SourceFormat};

        let dir = crate::testutil::temp("job-again");
        let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), dir.join("missing-ffmpeg"));
        // A wait on the request bound would outlast the test's own bound.
        cfg.timeouts.request = Duration::from_secs(3600);
        let stop = CancellationToken::new();
        tokio::time::timeout(Duration::from_secs(60), async {
            let worker = Worker::new(cfg, Logger::quiet(), stop.clone()).await.unwrap();
            let (tx, mut rx) = mpsc::channel(8);
            *worker.notices.locked() = Some(tx);
            let spec = PassSpec {
                threads: None,
                source: Some(Source { format: SourceFormat::Matroska, seek_cs: 0, probe: None, video_codec: None }),
                video: None,
                tracks: vec![SideTrack::copy(0)],
                attachments: false,
                covers: false,
                kind: Default::default(),
                audio_arguments: Vec::new(),
                length_us: None,
                compare: None,
                disc_read: None,
                title_read: None,
                range_read: None,
                stills: None,
                preview_clip: None,
                menu_text: None,
            };
            worker.take_job(ENCODER, "encode".into(), None, None, "first".into(), 1, &[], None, &Bytes::new()).await;
            let started = Arc::new(Notify::new());
            crate::fault::inject("encode", crate::fault::Fault::HoldUntilCancelled(started.clone()), 1);
            let pass = Push::Pass {
                menu_language: None,
                early_previews: false,
                title: None,
                job: "encode".into(),
                run: 1,
                spec: Box::new(spec),
                keep_from: None,
                mapped: None,
                resume: None,
            };
            worker.on_job_push(pass, Bytes::new()).await;
            started.notified().await;
            let first = worker.held.locked().job("encode").unwrap();
            // The same job with another source while its pass runs replaces
            // it, as on a single-job worker; nothing is refused.
            worker.take_job(ENCODER, "encode".into(), None, None, "second".into(), 1, &[], None, &Bytes::new()).await;
            assert!(rx.try_recv().is_err(), "the job was taken again");
            let second = worker.held.locked().job("encode").unwrap();
            assert!(!Arc::ptr_eq(&first, &second));
            assert_eq!(second.source.cache().unwrap().handle(), "second");
            assert!(first.cancel.is_cancelled());
            // No pass of the new one starts before the replaced pass ends.
            assert!(second.running());
            first.run.subscribe().wait_for(Option::is_none).await.unwrap();
            assert!(!second.running());
            // A cancelled job whose pass has not ended is not waited on again.
            second.cancel.cancel();
            second.run.send_replace(Some(2));
            worker.retain(vec![]).await;
            assert!(worker.held.locked().job("encode").is_some_and(|h| Arc::ptr_eq(&h, &second)));
            second.run.send_replace(None);
            worker.drop_job("encode").await;
            assert!(worker.status().await.jobs.is_empty());
            stop.cancel();
            worker.stopping().await;
        })
        .await
        .expect("the job was taken again");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A stopped pass whose ffmpeg did not end is coded; a cancel stays one.
    #[test]
    fn a_stop_that_timed_out_is_coded() {
        let wait = Duration::from_secs(30);
        for end in [PassEnd::PassStalled, PassEnd::PassUploadFailed, PassEnd::PassScratchLow] {
            assert_eq!(lingering_end(end, wait).0, PassEnd::PassStopTimedOut);
        }
        let (end, note) = lingering_end(PassEnd::PassCancelled, wait);
        assert_eq!(end, PassEnd::PassCancelled);
        assert!(note.ends_with('\n') && note.contains("30s"));
    }

    /// Only key-named real folders of unlisted jobs go; listed jobs, other
    /// names, files and links (and what they point at) stay.
    #[cfg(unix)]
    #[test]
    fn encoded_time_is_sent_when_it_rose_and_at_a_bounded_rate() {
        let mut r = EncodedReport::default();
        let t0 = Instant::now();
        let every = Duration::from_secs(PROGRESS_NOTICE_EVERY_SECS);
        // Nothing reported yet, or N/A: nothing to send.
        assert_eq!(r.due(None, t0), None);
        assert_eq!(r.due(Some(-5), t0), None);
        assert_eq!(r.due(Some(1_000_000), t0), Some(1_000_000));
        // Too soon, however far it rose.
        assert_eq!(r.due(Some(9_000_000), t0 + every / 2), None);
        // Due, but it did not rise.
        assert_eq!(r.due(Some(1_000_000), t0 + every), None);
        assert_eq!(r.due(Some(3_000_000), t0 + every), Some(3_000_000));
        assert_eq!(r.due(Some(2_000_000), t0 + every * 3), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_disc_reader_left_by_the_previous_process_is_ended_before_its_run_folder_goes() {
        use std::os::unix::process::CommandExt;
        let d = crate::testutil::temp("left-reader");
        let jobs = d.join("jobs");
        let job = jobs.join(spill_key("disc-job"));
        std::fs::create_dir_all(job.join("run-1/tree")).unwrap();
        std::fs::create_dir_all(job.join("spill")).unwrap();
        std::fs::write(job.join("spill/kept"), b"x").unwrap();
        // A reader that outlived its worker, leading its own group.
        let mut left = std::process::Command::new("sleep");
        left.arg("600").stdin(std::process::Stdio::null()).process_group(0);
        let mut left = crate::testutil::Reaped(left.spawn().unwrap());
        let record = job.join("run-1").join(scryer_transcode_optical::reader::leftover::RECORD);
        assert!(scryer_transcode_optical::reader::leftover::record(&record, left.0.id(), "sr0").unwrap());

        let running = remove_run_folders(&jobs, &Logger::new(Level::Info, None));
        assert!(running.is_empty(), "it was ended");
        // Ended: the signal is what it exited of. One left running fails
        // here, long before it would exit by itself.
        use std::os::unix::process::ExitStatusExt;
        let status = left.exited(Duration::from_secs(60)).expect("the reader was ended");
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        assert!(!job.join("run-1").exists());
        assert!(job.join("spill/kept").exists(), "spill stays");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn retain_removes_only_unlisted_job_folders() {
        let d = crate::testutil::temp("retain-jobs");
        let jobs = d.join("jobs");
        let (kept, gone) = (spill_key("listed-job"), spill_key("old-job"));
        for k in [&kept, &gone] {
            std::fs::create_dir_all(jobs.join(k).join("run-1")).unwrap();
            std::fs::write(jobs.join(k).join("run-1").join("v0000.mkv"), b"x").unwrap();
        }
        std::fs::create_dir_all(jobs.join("not-a-key")).unwrap();
        std::fs::write(jobs.join("abcdefabcdef"), b"a file").unwrap();
        let outside = d.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), b"x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, jobs.join("0123456789ab")).unwrap();

        let keep: HashSet<String> = [kept.clone()].into();
        assert_eq!(remove_unlisted_job_dirs(&jobs, &keep), 1);
        assert!(!jobs.join(&gone).exists());
        assert!(jobs.join(&kept).join("run-1").join("v0000.mkv").exists());
        assert!(jobs.join("not-a-key").exists());
        assert!(jobs.join("abcdefabcdef").exists());
        assert!(outside.join("keep").exists());
        // A link named like a job is left alone, and a `jobs` that is a
        // link is not entered at all.
        #[cfg(unix)]
        {
            assert!(std::fs::symlink_metadata(jobs.join("0123456789ab")).is_ok());
            let jobs2 = d.join("jobs2");
            std::os::unix::fs::symlink(&jobs, &jobs2).unwrap();
            assert_eq!(remove_unlisted_job_dirs(&jobs2, &HashSet::new()), 0);
            assert!(jobs.join(&kept).exists());
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn stderr_lines_split_on_both_ends_and_are_cut() {
        let mut l = scryer_transcode_run::stderr::LogLines::new(LineCut::Split(STDERR_LINE));
        let mut out = Vec::new();
        l.feed(b"one\ntwo\rthr", |s, _| out.push(s.to_string()));
        l.feed(b"ee\n", |s, _| out.push(s.to_string()));
        assert_eq!(out, vec!["one", "two", "three"]);
        out.clear();
        l.feed(&vec![b'a'; STDERR_LINE + 3], |s, _| out.push(s.to_string()));
        l.feed(b"\n", |s, _| out.push(s.to_string()));
        assert_eq!(out.iter().map(String::len).collect::<Vec<_>>(), vec![STDERR_LINE, 3]);
    }

    #[test]
    fn the_stderr_tail_starts_at_a_line() {
        use scryer_transcode_run::stderr::tail_from_line;
        assert_eq!(tail_from_line(b"first line\nsecond\nthird", 10), "third");
        assert_eq!(tail_from_line(b"first line\nsecond\nthird", 12), "second\nthird", "a cut on a line start keeps that line");
        assert_eq!(tail_from_line(b"abc\ndef", 4), "def", "a cut right after a break keeps the next line");
        assert_eq!(tail_from_line(b"short\nx", 100), "short\nx");
        assert_eq!(tail_from_line("é\r1".as_bytes(), 3), "1");
    }

    fn linux() -> Dialect {
        Dialect::for_build(Some(FFMPEG_FLOOR), scryer_transcode_command::Os::Linux).unwrap()
    }

    /// The records in the ring: level, message and the repeat count.
    fn sent(log: &Logger) -> Vec<(Level, String, Option<String>)> {
        log.peek_batch()
            .records
            .into_iter()
            .map(|r| {
                assert_eq!((r.job.as_deref(), r.run), (Some("job-1"), Some(2)));
                let n = r.fields.iter().find(|(k, _)| k == "repeated").map(|(_, v)| v.clone());
                (r.level, r.message, n)
            })
            .collect()
    }

    /// At the default core level a warning goes up as a warning and an
    /// info line does not go up at all; errors keep their level.
    #[test]
    fn ffmpeg_warnings_reach_the_core_at_info_and_info_lines_do_not() {
        let (log, d, w) = (Logger::quiet(), linux(), PassWatch::default());
        log.set_core_level(Level::Info);
        let mut f = StderrForward::new(&log, &d, &w, "job-1", 2);
        f.line("[libx265 @ 0x55d0] [warning] VBV buffer size not set");
        f.line("[info] Stream mapping:");
        f.line("frame=  10 fps=0.0 q=-0.0 size=       0KiB time=00:00:00.40");
        f.line("[matroska @ 0x1] [error] Invalid data found when processing input");
        f.line("[fatal] Error opening output files");
        f.flush();
        assert_eq!(
            sent(&log),
            vec![
                (Level::Warn, "[libx265 @ 0x55d0] VBV buffer size not set".to_string(), None),
                (Level::Error, "[matroska @ 0x1] Invalid data found when processing input".to_string(), None),
                (Level::Error, "Error opening output files".to_string(), None),
            ]
        );
        assert_eq!(w.stderr_unsent.load(Ordering::Relaxed), 0);
    }

    /// At debug every line goes up; info and unprefixed lines at debug.
    #[test]
    fn at_debug_every_line_goes_up() {
        let (log, d, w) = (Logger::quiet(), linux(), PassWatch::default());
        log.set_core_level(Level::Debug);
        let mut f = StderrForward::new(&log, &d, &w, "job-1", 2);
        f.line("[info] Stream mapping:");
        f.line("no prefix at all");
        f.line("[hevc @ 0x1] [verbose] verbose text");
        f.flush();
        let levels: Vec<Level> = sent(&log).into_iter().map(|r| r.0).collect();
        assert_eq!(levels, vec![Level::Debug; 3]);
    }

    /// A line repeated back to back goes up once, then once more with the
    /// number of repeats when a different line or the end follows.
    #[test]
    fn repeated_lines_collapse_with_a_count() {
        let (log, d, w) = (Logger::quiet(), linux(), PassWatch::default());
        log.set_core_level(Level::Info);
        let mut f = StderrForward::new(&log, &d, &w, "job-1", 2);
        for _ in 0..5 {
            f.line("[hevc @ 0x1] [warning] missing picture");
        }
        f.line("[hevc @ 0x1] [error] other");
        f.line("[hevc @ 0x1] [error] other");
        // The same text at another level is another line.
        f.line("[hevc @ 0x1] [warning] other");
        f.flush();
        let warn = |m: &str, n: Option<&str>| (Level::Warn, m.to_string(), n.map(str::to_string));
        let err = |m: &str, n: Option<&str>| (Level::Error, m.to_string(), n.map(str::to_string));
        assert_eq!(
            sent(&log),
            vec![
                warn("[hevc @ 0x1] missing picture", None),
                warn("[hevc @ 0x1] missing picture", Some("4")),
                err("[hevc @ 0x1] other", None),
                err("[hevc @ 0x1] other", Some("1")),
                warn("[hevc @ 0x1] other", None),
            ]
        );
    }

    /// Past the per-pass cap nothing more goes up; the dropped bytes are
    /// counted, repeats included.
    #[test]
    fn the_per_pass_cap_holds_and_counts_what_is_dropped() {
        let (log, d, w) = (Logger::quiet(), linux(), PassWatch::default());
        log.set_core_level(Level::Info);
        let mut f = StderrForward::new(&log, &d, &w, "job-1", 2);
        f.cap = 20;
        f.line("[warning] 0123456789"); // 10 bytes sent
        f.line("[warning] abcdefghij"); // 10 more: at the cap
        f.line("[warning] klmnopqrst"); // dropped
        f.line("[warning] klmnopqrst"); // a repeat of a dropped line
        f.line("[warning] klmnopqrst");
        f.line("[error] x"); // dropped
        f.flush();
        assert_eq!(sent(&log).len(), 2);
        assert_eq!(w.stderr_unsent.load(Ordering::Relaxed), 10 + 10 * 2 + 1);
    }

    /// x265's refusal of Dolby Vision 8.1 without a mastering display is
    /// kept as the pass's fault whatever level the core asked for; the
    /// first fault named stays.
    #[test]
    fn an_encoder_fault_in_the_log_is_kept_at_any_level() {
        let (log, d, w) = (Logger::quiet(), linux(), PassWatch::default());
        log.set_core_level(Level::Error);
        let mut f = StderrForward::new(&log, &d, &w, "job-1", 2);
        f.line("x265 [info]: HEVC encoder version 4.2");
        assert_eq!(w.fault.get(), None);
        f.line("x265 [error]: Dolby Vision profile - 8.1 requires Mastering display color volume information");
        f.line("[libx265 @ 0x7c4ac58000] [error] Cannot open libx265 encoder.");
        f.flush();
        assert_eq!(w.fault.get().copied(), Some(scryer_transcode_command::faults::DOLBY_VISION_NEEDS_MASTERING_DISPLAY));
    }

    /// ffmpeg's warning that it could not seek its input is kept as the
    /// pass's fault even when the core asked only for errors.
    #[test]
    fn a_failed_input_seek_in_the_log_is_kept_at_any_level() {
        let (log, d, w) = (Logger::quiet(), linux(), PassWatch::default());
        log.set_core_level(Level::Error);
        let mut f = StderrForward::new(&log, &d, &w, "job-1", 2);
        f.line("[in#0/matroska,webm @ 0x1] [warning] could not seek to position 10.000");
        f.flush();
        assert_eq!(w.fault.get().copied(), Some(scryer_transcode_command::faults::INPUT_SEEK_FAILED));
    }
}
