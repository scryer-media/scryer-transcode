//! What travels inside the h2 requests and the push stream.

use bytes::{Buf, Bytes, BytesMut};
use serde::{Deserialize, Serialize};

pub use scryer_transcode_command::{HwFamily, PassSpec, ReaderKind};

use crate::error::{ErrorKind, LinkError};
use crate::read_cause::ReadCause;

/// One pre-fetched unit of the source (index in `UNIT`s).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefetchUnit {
    pub index: u64,
    pub len: u32,
    pub crc: u64,
}

/// A particular insertion in an opaque worker-local drive. Navigation
/// discovers the fingerprint, which the read job echoes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveSource {
    pub drive: String,
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<[u8; 32]>,
}

/// A drive can only be reserved under its own name.
pub fn valid_job_resource(resource: Option<&str>, drive: Option<&DriveSource>) -> bool {
    match (resource.unwrap_or("encoder"), drive) {
        ("encoder" | "preview", None) => true,
        (resource, Some(d)) => crate::api::valid_id(&d.drive) && resource.strip_prefix("drive:") == Some(d.drive.as_str()),
        _ => false,
    }
}

/// What the core pushes down the control stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "push", rename_all = "snake_case")]
pub enum Push {
    /// A job this worker will get a pass for. The attachment holds the
    /// pre-fetched units back to back. `slice_units` is one slice of source
    /// in `UNIT`s: the cache keeps a window of two slices behind its reader.
    ///
    /// `kept`: the source is byte ranges of files this worker kept of a disc
    /// read ([`crate::kept`]), `size` long in all. `handle` then only names
    /// it: the worker asks the core for none of it. Sent only to a worker whose
    /// check-in sets `optical.hold_reads`.
    Job {
        job: String,
        handle: String,
        size: u64,
        prefetch: Vec<PrefetchUnit>,
        #[serde(default)]
        slice_units: Option<u32>,
        /// Absent for the encoder on legacy peers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resource: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        drive: Option<DriveSource>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kept: Option<crate::kept::KeptSource>,
        /// The kept source is a disc title the worker puts together itself
        /// ([`crate::kept_title`]). Sent only to a worker whose check-in has
        /// `optical.title_builds`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<Box<crate::kept_title::KeptTitle>>,
    },
    /// Run one pass of the job: one ffmpeg that reads the source once from
    /// the spec's seek on. The worker translates the spec into its own
    /// ffmpeg's command line. Each encoded video segment goes up as
    /// `r<run>-v<n>` and leaves the scratch once the core accepts it; the
    /// side tracks go up as `r<run>-side` as ffmpeg produces them.
    ///
    /// `keep_from`: the source byte a restart of this run would read from;
    /// the worker keeps the source from there on. Each accepted segment's
    /// finish answers with the next one (`x-keep-from`).
    ///
    /// `mapped`: the source as a file on the worker's host. When the
    /// worker confirms it is the job's source, ffmpeg reads the file and
    /// the pass makes no source reads over the link; otherwise the pass
    /// reads over the link and its report says why
    /// ([`PassReport::source`]). A worker that does not know the field
    /// ignores it.
    ///
    /// `resume`: the files of a disc read go up in chunks and are kept by
    /// both ends until they were delivered ([`crate::chunks`]). Sent only to
    /// a worker whose check-in sets `optical.resume_reads`, with a job whose
    /// drive source names a fingerprint.
    Pass {
        job: String,
        run: u32,
        /// Boxed only to keep `Push` small; encoded as the spec itself.
        spec: Box<PassSpec>,
        #[serde(default)]
        keep_from: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mapped: Option<crate::mapped::MappedSource>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume: Option<crate::chunks::Resume>,
        /// With an encode of a job that has a `title`: the file it reads.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<crate::kept_title::TitleUse>,
        /// With a pass that draws a disc's menu ([`crate::menu_pages`]:
        /// `disc_menu_clips`, a disc read, a title read): the language its
        /// menu is wanted in. Where the disc has none in it, or this is
        /// absent, the menu is drawn in the disc's own first language. A
        /// worker that does not know the field ignores it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        menu_language: Option<crate::menu_pages::DiscLanguage>,
        /// With a `disc_menu_clips` pass: also make stills of the disc's
        /// titles ([`crate::early_previews`]). Sent only to a worker whose
        /// check-in sets `optical.early_previews`; one that does not know the
        /// field ignores it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        early_previews: bool,
    },
    /// Drop the job: stop its ffmpeg and forget its state.
    Cancel { job: String },
    /// First push of every session: the jobs the core may still give this
    /// worker. Kept spill of any other job is deleted.
    Retain { jobs: Vec<String> },
    /// Run the scratch write test and the hardware probes again now (once
    /// the encoder is idle), then send a new check-in.
    Recheck,
    /// The least severe log level the worker sends from now on.
    LogLevel { level: crate::log::Level },
    /// The operator released a job this worker parked: the worker forgets
    /// its strikes and stops reporting it, and takes it again when pushed.
    ReleaseParked { job: String },
    /// Run a trial of an Expert profile's arguments
    /// ([`scryer_transcode_command::trial`]) in a fresh folder in scratch,
    /// and answer with [`Notice::TrialEnded`] for the same `trial`. A
    /// worker that holds an encoder job, or runs another trial, answers
    /// [`TRIAL_WORKER_BUSY`] without running it. Sent only to a worker whose
    /// check-in sets `trials`.
    Trial { trial: String, spec: scryer_transcode_command::TrialSpec },
    /// Stop the trial `trial` when it is the one running: its ffmpeg is
    /// ended and it answers [`Notice::TrialEnded`] with [`TRIAL_CANCELLED`].
    /// A trial that does not run is not affected. A worker that does not
    /// know the push ignores it, and the trial runs to its end.
    CancelTrial { trial: String },
    /// Eject only the named generation. Correlated by request id.
    Eject { drive: String, generation: u64, request: String },
    /// The whole set of the operator's key files the core hands this
    /// worker ([`crate::keys`]), sent only to a worker with disc reading
    /// on. The worker fetches what it lacks, drops what is no longer
    /// named, and answers with [`Notice::KeyFilesHeld`].
    KeyFiles { files: Vec<crate::keys::KeyFile> },
    /// The operator's MakeMKV registration key the core hands this worker
    /// ([`crate::keys::MakeMkvKey`]), or with none the one handed before
    /// taken back. Sent only to a worker with disc reading on whose MakeMKV
    /// reader reports [`crate::checkin::Reader::registration`]. The worker's
    /// own key wins over it; the worker answers with a check-in, not a
    /// notice. A worker that does not know the push ignores it.
    MakeMkvKey {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<crate::keys::MakeMkvKey>,
    },
    /// The imports these disc reads were for are finished, cancelled or
    /// expired: the worker removes what it kept of them ([`crate::chunks`]),
    /// at the end of the pass when one is using it. Ids it does not know are
    /// passed by, so the core may send them again at every connect. Sent only
    /// to a worker whose check-in sets `optical.resume_reads`.
    ReleaseReads { reads: Vec<crate::chunks::ReadId> },
    /// A push a newer core sends that this build does not know. Ignored.
    #[serde(other)]
    Unknown,
}

/// [`scryer_transcode_command::TrialEnd::Refused`] code of a worker that
/// was busy with a job or another trial.
pub const TRIAL_WORKER_BUSY: &str = "TRIAL_WORKER_BUSY";
/// [`scryer_transcode_command::TrialEnd::Refused`] code of a worker that
/// could not run the trial: its ffmpeg or scratch is not usable.
pub const TRIAL_WORKER_UNABLE: &str = "TRIAL_WORKER_UNABLE";
/// [`scryer_transcode_command::TrialEnd::Refused`] code of a trial the
/// core stopped ([`Push::CancelTrial`]).
pub const TRIAL_CANCELLED: &str = "TRIAL_CANCELLED";

/// What the worker sends up the control stream (the request body of
/// `POST /v1/control`), framed by [`encode_notice`] and read with
/// [`NoticeReader`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "notice", rename_all = "snake_case")]
pub enum Notice {
    /// The worker did not take a pushed job; nothing of it runs and any
    /// pass of it ends `PASS_NOT_HELD`. `held` names the job the worker
    /// holds when that is the reason; that job is not affected.
    JobRefused {
        job: String,
        reason: JobRefusal,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        held: Option<String>,
    },
    /// How far a running pass has encoded: the output time ffmpeg reports
    /// (`out_time_us`, counted from the pass's first output timestamp), in
    /// µs. Sent at most every [`PROGRESS_NOTICE_EVERY_SECS`] and only when it
    /// rose. A core that does not know it ignores it.
    ///
    /// A disc read counts `read_bytes` of `total_bytes` instead, and says in
    /// `reader_phase` whether its reader still runs. The notice that it
    /// ended is sent as soon as it did, however it ended and however far it
    /// had read. A read that goes on with another reader is `READER_READING`
    /// again. While MakeMKV writes the decrypted image a protected DVD's menu
    /// is taken from, the phase is `READER_MENU_IMAGE` and the bytes are the
    /// image's: how much there is of what the menu needs. While the worker
    /// checks what was read of a DVD, before its video goes up, the phase is
    /// `READER_CHECKING` and the bytes are the check's: how much it has looked
    /// at of the sectors the disc's titles play. Once it is over the phase is
    /// `READER_FINISHED` again, with what the reader had read, or, in a run
    /// that started no reader, with the check's bytes. Absent from a worker
    /// older than the field and from an encode; an older core passes it by.
    ///
    /// `reader` is the reader the notice is of, from the first one of its
    /// attempt on, and in a check the reader whose files are checked. Absent
    /// where no reader is known, from an encode, while the menu's image is
    /// written and from a worker older than the field; an older core passes
    /// it by.
    PassProgress {
        job: String,
        run: u32,
        encoded_us: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        read_bytes: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total_bytes: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reader_phase: Option<ReaderPhase>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reader: Option<ReaderKind>,
    },
    /// The answer to [`Push::Eject`]. `reason` is there exactly when `ok`
    /// is false; build it with [`Notice::ejected`].
    Ejected {
        request: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<EjectReason>,
    },
    /// How a pushed trial ([`Push::Trial`]) ended. Its output is gone.
    TrialEnded { trial: String, end: scryer_transcode_command::TrialEnd },
    /// The answer to [`Push::KeyFiles`]: the announced ids whose files this
    /// worker holds, verified, and gives its reader.
    KeyFilesHeld { ids: Vec<String> },
    /// A notice a newer worker sends that this build does not know.
    #[serde(other)]
    Unknown,
}

/// The least time between two [`Notice::PassProgress`] of one pass.
pub const PROGRESS_NOTICE_EVERY_SECS: u64 = 2;

/// Whether the reader of a disc read still runs, in
/// [`Notice::PassProgress`]. A released code is never renamed or reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReaderPhase {
    /// The reader runs, or the read has more for it to read.
    #[serde(rename = "READER_READING")]
    Reading,
    /// The reader's process has ended, well or not. What it read may still
    /// be on its way to the core.
    #[serde(rename = "READER_FINISHED")]
    Finished,
    /// The protected menu is read from the disc: MakeMKV writes a decrypted
    /// image of the disc's start until it holds the menu. No reader of the
    /// pass runs meanwhile. A core that does not know it reads `Unknown`.
    #[serde(rename = "READER_MENU_IMAGE")]
    MenuImage,
    /// The reader has ended and the worker checks what it wrote, sector by
    /// sector; what it checks goes up after that. It may have the disc read
    /// once more, which is `READER_READING` again and has a check of its own.
    /// A core that does not know it reads `Unknown`.
    #[serde(rename = "READER_CHECKING")]
    Checking,
    /// A phase a newer worker sends that this build does not know.
    #[serde(other)]
    Unknown,
}

/// Why a worker did not take a pushed job. A released code is never renamed
/// or reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum JobRefusal {
    /// The worker holds another job on this resource.
    #[serde(rename = "JOB_WORKER_HOLDS_ANOTHER")]
    WorkerHoldsAnother,
    /// The job's source size is outside what a worker takes.
    #[serde(rename = "JOB_SOURCE_SIZE_OUT_OF_RANGE")]
    SourceSizeOutOfRange,
    #[serde(rename = "JOB_RESOURCE_UNAVAILABLE")]
    ResourceUnavailable,
    /// The work needs Scryer's own ffmpeg build at the level disc and menu
    /// work needs, and this worker has another, or none.
    #[serde(rename = "JOB_FFMPEG_BUILD")]
    FfmpegBuild,
    #[serde(other)]
    Unknown,
}

/// Why a worker did not eject a disc, carried as [`Notice::Ejected`]'s
/// `reason`. A released code is never renamed or reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EjectRefusal {
    /// The worker runs without drives.
    Disabled,
    /// No drive has that id, or the eject failed for a reason the platform
    /// does not name.
    DriveNotFound,
    /// A read holds the drive, or another program has it mounted or locked.
    DriveBusy,
    /// The worker may not open the drive.
    DrivePermissionDenied,
    /// The drive holds another disc than the one the eject names.
    DiscChanged,
    /// The drive is empty.
    DiscRemoved,
    /// The drive is not ready: loading, faulted or unavailable.
    DiscUnreadable,
}

impl EjectRefusal {
    /// Every refusal this build knows.
    pub const ALL: &[EjectRefusal] = &[
        EjectRefusal::Disabled,
        EjectRefusal::DriveNotFound,
        EjectRefusal::DriveBusy,
        EjectRefusal::DrivePermissionDenied,
        EjectRefusal::DiscChanged,
        EjectRefusal::DiscRemoved,
        EjectRefusal::DiscUnreadable,
    ];

    /// The stable code, as it travels on the wire.
    pub fn code(self) -> &'static str {
        match self {
            EjectRefusal::Disabled => "OPTICAL_DISABLED",
            EjectRefusal::DriveNotFound => "OPTICAL_DRIVE_NOT_FOUND",
            EjectRefusal::DriveBusy => "OPTICAL_DRIVE_BUSY",
            EjectRefusal::DrivePermissionDenied => "OPTICAL_DRIVE_PERMISSION_DENIED",
            EjectRefusal::DiscChanged => "OPTICAL_DISC_CHANGED",
            EjectRefusal::DiscRemoved => "OPTICAL_DISC_REMOVED",
            EjectRefusal::DiscUnreadable => "OPTICAL_DISC_UNREADABLE",
        }
    }

    /// The refusal a wire code names; `None` for a code this build does
    /// not know, which a newer worker may send.
    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|r| r.code() == code)
    }
}

/// [`Notice::Ejected`]'s `reason`: a refusal this build knows, or the code
/// of one it does not, kept as sent so it can be shown. On the wire it is
/// the code alone.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum EjectReason {
    Refused(EjectRefusal),
    /// A code a newer worker sent; never one of [`EjectRefusal::ALL`].
    Unknown(String),
}

impl EjectReason {
    /// The code, as it travels on the wire.
    pub fn code(&self) -> &str {
        match self {
            EjectReason::Refused(refusal) => refusal.code(),
            EjectReason::Unknown(code) => code,
        }
    }
}

impl From<String> for EjectReason {
    fn from(code: String) -> Self {
        EjectRefusal::from_code(&code).map_or(EjectReason::Unknown(code), EjectReason::Refused)
    }
}

impl From<EjectReason> for String {
    fn from(reason: EjectReason) -> Self {
        match reason {
            EjectReason::Refused(refusal) => refusal.code().to_owned(),
            EjectReason::Unknown(code) => code,
        }
    }
}

impl Notice {
    /// The answer to the eject `request`.
    pub fn ejected(request: String, result: Result<(), EjectRefusal>) -> Self {
        Self::Ejected { request, ok: result.is_ok(), reason: result.err().map(EjectReason::Refused) }
    }
}

/// Largest notice JSON.
/// 16 KiB since a notice carries a trial's log tail; a worker sends a
/// notice that large only in answer to a core that pushed the trial.
pub const MAX_NOTICE: usize = 16 * 1024;

impl Notice {
    pub fn validate(&self) -> Result<(), LinkError> {
        let bad = |what: &str| Err(LinkError::new(ErrorKind::NoticeInvalid, what.to_string()));
        match self {
            Self::JobRefused { job, held, .. } => {
                if !crate::api::valid_id(job) {
                    return bad("job id");
                }
                if held.as_deref().is_some_and(|h| !crate::api::valid_id(h)) {
                    return bad("held job id");
                }
                Ok(())
            }
            Self::Ejected { request, ok, reason } => {
                if !crate::api::valid_id(request) || *ok != reason.is_none() || reason.as_ref().is_some_and(|r| !is_code(r.code())) {
                    return bad("eject outcome");
                }
                Ok(())
            }
            Self::PassProgress { job, read_bytes, total_bytes, .. } => {
                if matches!((read_bytes, total_bytes), (Some(done), Some(total)) if done > total) {
                    return bad("read progress");
                }
                if !crate::api::valid_id(job) {
                    return bad("job id");
                }
                Ok(())
            }
            Self::KeyFilesHeld { ids } => {
                if !crate::keys::valid_held(ids) {
                    return bad("held key files");
                }
                Ok(())
            }
            Self::TrialEnded { trial, end } => {
                use scryer_transcode_command::TrialEnd;
                use scryer_transcode_command::trial::TRIAL_LOG_KEEP;
                if !crate::api::valid_id(trial) {
                    return bad("trial id");
                }
                let log = |t: &str| t.len() <= TRIAL_LOG_KEEP && crate::text::is_clean_lines(t);
                let text = |t: &str| t.len() <= TRIAL_LOG_KEEP && crate::text::is_clean(t);
                let ok = match end {
                    TrialEnd::Passed { .. } | TrialEnd::Unknown => true,
                    TrialEnd::Failed { log_tail, .. } | TrialEnd::TimedOut { log_tail } => log(log_tail),
                    TrialEnd::Refused { code, detail, argument, accepted } => {
                        !code.is_empty()
                            && code.len() <= 64
                            && code.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                            && text(detail)
                            && argument.as_deref().is_none_or(text)
                            && accepted.as_deref().is_none_or(text)
                    }
                };
                if ok { Ok(()) } else { bad("trial end") }
            }
            Self::Unknown => Ok(()),
        }
    }
}

/// `u32 json length || json`, checked against [`Notice::validate`] and
/// [`MAX_NOTICE`].
pub fn encode_notice(n: &Notice) -> Result<Bytes, LinkError> {
    n.validate()?;
    let json = serde_json::to_vec(n).map_err(|e| LinkError::new(ErrorKind::NoticeInvalid, e.to_string()))?;
    if json.len() > MAX_NOTICE {
        return Err(LinkError::new(ErrorKind::BodyTooLarge, format!("{} bytes", json.len())));
    }
    let mut b = BytesMut::with_capacity(4 + json.len());
    b.extend_from_slice(&(json.len() as u32).to_be_bytes());
    b.extend_from_slice(&json);
    Ok(b.freeze())
}

/// Splits the worker's side of the control stream into notices. The length
/// is checked as soon as its four bytes are in, before anything is buffered
/// toward it; every notice is validated.
#[derive(Default)]
pub struct NoticeReader {
    buf: BytesMut,
}

impl NoticeReader {
    pub fn feed(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    /// Bytes buffered toward the next notice.
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    pub fn next_notice(&mut self) -> Result<Option<Notice>, LinkError> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let jl = u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize;
        if jl > MAX_NOTICE {
            return Err(LinkError::new(ErrorKind::BodyTooLarge, format!("notice of {jl} bytes")));
        }
        if self.buf.len() < 4 + jl {
            return Ok(None);
        }
        self.buf.advance(4);
        let json = self.buf.split_to(jl);
        let n: Notice = serde_json::from_slice(&json).map_err(|e| LinkError::new(ErrorKind::NoticeInvalid, e.to_string()))?;
        n.validate()?;
        Ok(Some(n))
    }
}

/// `POST /v1/crcs/{handle}` after a worker restart: the units the worker
/// still holds on scratch, as `[first, end)` runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrcQuery {
    pub runs: Vec<(u64, u64)>,
}

impl CrcQuery {
    /// Units queried, or `None` when a run is empty, reversed, out of order,
    /// overlapping or past `units` (the source's unit count).
    pub fn count(&self, units: u64) -> Option<u64> {
        let mut last = 0u64;
        let mut n = 0u64;
        for (i, &(a, b)) in self.runs.iter().enumerate() {
            if a >= b || b > units || (i > 0 && a <= last) {
                return None;
            }
            last = b;
            n += b - a;
        }
        Some(n)
    }
}

/// The core's answer: `known` is false when the core holds no CRCs for the
/// job (the worker then discards its spill). Otherwise one entry per
/// queried unit, in order: the CRC64-NVMe of the unit the core served, or
/// `None` when it never served that unit whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrcAnswer {
    pub known: bool,
    pub crcs: Vec<Option<u64>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadFinish {
    pub size: u64,
    pub crc: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blake3: Option<[u8; 32]>,
}

/// Largest encoded [`UploadFinish`].
pub const MAX_UPLOAD_FINISH: usize = 256;

impl UploadFinish {
    /// A finish of at most [`crate::api::MAX_OUTPUT_BYTES`].
    pub fn decode(b: &[u8]) -> Result<Self, LinkError> {
        if b.len() > MAX_UPLOAD_FINISH {
            return Err(LinkError::new(ErrorKind::BodyTooLarge, format!("{} bytes", b.len())));
        }
        let f: Self = serde_json::from_slice(b).map_err(|e| LinkError::new(ErrorKind::ReportInvalid, e.to_string()))?;
        if f.size > crate::api::MAX_OUTPUT_BYTES {
            return Err(LinkError::new(ErrorKind::UploadQuota, format!("{} bytes", f.size)));
        }
        Ok(f)
    }
}

/// How a pass ended on the worker. Stable codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PassEnd {
    /// ffmpeg exited 0 and every upload was accepted.
    PassDone,
    /// The guard refused the arguments; nothing ran and nothing was written.
    PassRefused,
    /// ffmpeg exited non-zero or was killed by a signal.
    PassFfmpegFailed,
    /// No source read, output or progress for the stall limit; ffmpeg stopped.
    PassStalled,
    /// An upload failed; ffmpeg stopped.
    PassUploadFailed,
    /// The worker could not start or watch ffmpeg.
    PassWorkerError,
    /// ffmpeg exited 0, but a source read it asked for failed, so what it
    /// wrote may be cut short. Video segments ffmpeg had closed may already
    /// be finished and are safe to resume from; the side stream is not
    /// finished. Reading a mapped source, also: the file failed or went away
    /// during the pass, whatever ffmpeg's exit
    /// ([`crate::mapped::codes::READ_FAILED`]).
    PassSourceFailed,
    /// The scratch fell below its floor while the pass ran; ffmpeg stopped
    /// before the disk filled.
    PassScratchLow,
    /// The core cancelled the job or the worker is shutting down; ffmpeg
    /// stopped.
    PassCancelled,
    /// The worker itself failed (a panic) while running the pass. Repeated,
    /// it parks the job.
    PassWorkerPanicked,
    /// The worker does not hold this job (it holds another one, or none),
    /// or a pass of the job is already running; nothing ran. A job pushed
    /// while another is held is not taken, so its passes end this way.
    PassNotHeld,
    /// ffmpeg was stopped (a stall or a failed upload) and did not end
    /// within the stop bound; the worker takes no pass until it has ended.
    /// A core that does not know it reads `Unknown`, a failed pass.
    PassStopTimedOut,
    PassDiscChanged,
    PassDiscRemoved,
    PassDiscUnreadable,
    PassDiscTooLarge,
    PassReaderUnavailable,
    PassReaderKeysMissing,
    PassReaderRegistrationRequired,
    PassReaderCannotOpen,
    PassReaderFailed,
    /// The reader could not read part of the disc and left a file out, or
    /// said it did; nothing of the read went up as complete.
    PassReaderReadError,
    /// The reader found a copied file that failed the disc's own content
    /// hash; nothing of the read went up as complete.
    PassReaderHashMismatch,
    /// The drive refused the reader's authentication, so the reader could
    /// not take the disc's keys from it (MakeMKV: the drive has revoked its
    /// host certificate and will not give the volume id). The disc is not
    /// known to be damaged; another reader may still open it.
    PassReaderAuthRefused,
    /// The reader could not name the drive in its own terms: its listing of
    /// drives did not list the drive's device exactly once, or could not be
    /// read (MakeMKV, which backs up a drive only by its own index). Nothing
    /// was read; the disc is not known to be damaged, and another reader may
    /// still read the drive.
    PassReaderDriveUnresolved,
    /// The pass's samples of its source's fields did not finish within the
    /// worker's bound; nothing was encoded. A source too slow to sample is
    /// a fault, never taken as a class.
    PassFieldScanTimedOut,
    /// A menu text pass did not read its pictures within the worker's bound.
    PassMenuTextTimedOut,
    /// A disc title read: a requested title maps to no single title of
    /// MakeMKV's scan, so it was not read ([`crate::titles::TitleUnmapped`]
    /// says why for each); every other title was tried.
    PassTitleNotMapped,
    /// A disc title read: a requested title's MKV, or MakeMKV's estimate of
    /// it, is larger than the request's `max_bytes`, so it was not sent.
    PassTitleTooLarge,
    /// The worker does not have a file of the job's kept source: the read was
    /// given up, lapsed or was released. Nothing ran; the disc has to be read
    /// again.
    PassKeptGone,
    /// A file of the job's kept source is not the bytes the core named, or
    /// failed its hashes as the pass read it. The disc has to be read again.
    PassKeptDamaged,
    /// The title the worker made again is not the file the core named
    /// ([`crate::kept_title::TitleUse::file`]). Nothing was encoded.
    PassTitleChanged,
    /// The scratch has no room for a title's own file beside what is kept of
    /// its disc. Nothing was made.
    PassTitleNoRoom,
    /// The title's play items could not be put together; `fault` is the code
    /// of what refused them.
    PassTitleJoinFailed,
    /// A track's audio does not start where the pass took it to
    /// ([`PassReport::phases`]). Nothing was encoded.
    PassAudioPhase,
    /// An end a newer worker reports that this build does not know.
    #[serde(other)]
    Unknown,
}

impl PassEnd {
    /// Every end this build knows, `Unknown` last.
    pub const ALL: &[PassEnd] = &[
        PassEnd::PassDone,
        PassEnd::PassRefused,
        PassEnd::PassFfmpegFailed,
        PassEnd::PassStalled,
        PassEnd::PassUploadFailed,
        PassEnd::PassWorkerError,
        PassEnd::PassSourceFailed,
        PassEnd::PassScratchLow,
        PassEnd::PassCancelled,
        PassEnd::PassWorkerPanicked,
        PassEnd::PassNotHeld,
        PassEnd::PassStopTimedOut,
        PassEnd::PassDiscChanged,
        PassEnd::PassDiscRemoved,
        PassEnd::PassDiscUnreadable,
        PassEnd::PassDiscTooLarge,
        PassEnd::PassReaderUnavailable,
        PassEnd::PassReaderKeysMissing,
        PassEnd::PassReaderRegistrationRequired,
        PassEnd::PassReaderCannotOpen,
        PassEnd::PassReaderFailed,
        PassEnd::PassReaderReadError,
        PassEnd::PassReaderHashMismatch,
        PassEnd::PassReaderAuthRefused,
        PassEnd::PassReaderDriveUnresolved,
        PassEnd::PassFieldScanTimedOut,
        PassEnd::PassMenuTextTimedOut,
        PassEnd::PassTitleNotMapped,
        PassEnd::PassTitleTooLarge,
        PassEnd::PassKeptGone,
        PassEnd::PassKeptDamaged,
        PassEnd::PassTitleChanged,
        PassEnd::PassTitleNoRoom,
        PassEnd::PassTitleJoinFailed,
        PassEnd::PassAudioPhase,
        PassEnd::Unknown,
    ];

    /// The stable code, as it travels on the wire.
    pub fn code(self) -> &'static str {
        match self {
            PassEnd::PassDone => "PASS_DONE",
            PassEnd::PassRefused => "PASS_REFUSED",
            PassEnd::PassFfmpegFailed => "PASS_FFMPEG_FAILED",
            PassEnd::PassStalled => "PASS_STALLED",
            PassEnd::PassUploadFailed => "PASS_UPLOAD_FAILED",
            PassEnd::PassWorkerError => "PASS_WORKER_ERROR",
            PassEnd::PassSourceFailed => "PASS_SOURCE_FAILED",
            PassEnd::PassScratchLow => "PASS_SCRATCH_LOW",
            PassEnd::PassCancelled => "PASS_CANCELLED",
            PassEnd::PassWorkerPanicked => "PASS_WORKER_PANICKED",
            PassEnd::PassNotHeld => "PASS_NOT_HELD",
            PassEnd::PassStopTimedOut => "PASS_STOP_TIMED_OUT",
            PassEnd::PassDiscChanged => "PASS_DISC_CHANGED",
            PassEnd::PassDiscRemoved => "PASS_DISC_REMOVED",
            PassEnd::PassDiscUnreadable => "PASS_DISC_UNREADABLE",
            PassEnd::PassDiscTooLarge => "PASS_DISC_TOO_LARGE",
            PassEnd::PassReaderUnavailable => "PASS_READER_UNAVAILABLE",
            PassEnd::PassReaderKeysMissing => "PASS_READER_KEYS_MISSING",
            PassEnd::PassReaderRegistrationRequired => "PASS_READER_REGISTRATION_REQUIRED",
            PassEnd::PassReaderCannotOpen => "PASS_READER_CANNOT_OPEN",
            PassEnd::PassReaderFailed => "PASS_READER_FAILED",
            PassEnd::PassReaderReadError => "PASS_READER_READ_ERROR",
            PassEnd::PassReaderHashMismatch => "PASS_READER_HASH_MISMATCH",
            PassEnd::PassReaderAuthRefused => "PASS_READER_AUTH_REFUSED",
            PassEnd::PassReaderDriveUnresolved => "PASS_READER_DRIVE_UNRESOLVED",
            PassEnd::PassFieldScanTimedOut => "PASS_FIELD_SCAN_TIMED_OUT",
            PassEnd::PassMenuTextTimedOut => "PASS_MENU_TEXT_TIMED_OUT",
            PassEnd::PassTitleNotMapped => "PASS_TITLE_NOT_MAPPED",
            PassEnd::PassTitleTooLarge => "PASS_TITLE_TOO_LARGE",
            PassEnd::PassKeptGone => "PASS_KEPT_GONE",
            PassEnd::PassKeptDamaged => "PASS_KEPT_DAMAGED",
            PassEnd::PassTitleChanged => "PASS_TITLE_CHANGED",
            PassEnd::PassTitleNoRoom => "PASS_TITLE_NO_ROOM",
            PassEnd::PassTitleJoinFailed => "PASS_TITLE_JOIN_FAILED",
            PassEnd::PassAudioPhase => "PASS_AUDIO_PHASE",
            PassEnd::Unknown => "UNKNOWN",
        }
    }
}

/// What a worker's source cache did, counted since the cache was made or
/// last taken over.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheFacts {
    /// Units present when the cache was taken over (kept across a dropped
    /// connection, or listed on scratch and vouched for by the core after a
    /// worker restart), and their bytes.
    pub kept_units: u64,
    pub kept_bytes: u64,
    /// Bytes ffmpeg was served from those kept units.
    pub kept_served_bytes: u64,
    /// Spilled units read back that failed their CRC64-NVMe or length check.
    pub crc_dropped: u64,
    /// Units listed on scratch at a restart that the core had no CRC for.
    pub unvouched: u64,
    /// Spill writes that failed (the unit was dropped from RAM).
    pub spill_failed: u64,
    /// Bytes of the CRC exchange at a restart.
    pub crc_exchange_bytes: u64,
    /// Bytes fetched again for units this cache had fetched before.
    pub refetch_bytes: u64,
    /// Bytes fetched over the link, and bytes served to ffmpeg.
    pub read_bytes: u64,
    pub served_bytes: u64,
    /// Most unpinned units in RAM, and the bound on it.
    pub peak_loose_units: u64,
    pub loose_bound_units: u64,
    /// Most units held at once (RAM and spill, pinned not counted), and the
    /// bound past which reads wait for the core to confirm a segment.
    pub peak_held_units: u64,
    pub hold_cap_units: u64,
    /// Times the hold was let go because reads waited on it while no
    /// finished segment waited to be confirmed.
    pub hold_released: u64,
    pub peak_spill_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReaderAttempt {
    pub reader: ReaderKind,
    pub end: PassEnd,
    /// Why `end` is not done, where the end alone does not say; `None` with
    /// [`PassEnd::PassDone`] and from a worker that does not report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<ReadCause>,
    /// How far the reader said it had read, of [`Self::total_bytes`] and
    /// never more. `None` when it did not start to read (it was not started,
    /// or ended before its copy; a title scan reads nothing) and from a
    /// worker that does not report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_bytes: Option<u64>,
    /// What there was for it to read, set with [`Self::read_bytes`]: the
    /// bytes of the listed files, or of a title read the most the requested
    /// titles may take, which one that ends done does not reach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
}

impl ReaderAttempt {
    /// `reader` ended `end`, and nothing more is known of why or how far it
    /// got.
    pub const fn new(reader: ReaderKind, end: PassEnd) -> Self {
        Self { reader, end, cause: None, read_bytes: None, total_bytes: None }
    }

    /// Why it is not done.
    pub const fn because(self, cause: Option<ReadCause>) -> Self {
        Self { cause, ..self }
    }

    /// It started, and said it had read `read` of `total` bytes.
    pub fn having_read(self, read: u64, total: u64) -> Self {
        Self { read_bytes: Some(read.min(total)), total_bytes: Some(total), ..self }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unreadable {
    pub index: u32,
    /// None when the reader cannot locate the damage.
    pub bytes: Option<u64>,
}

/// `POST /v1/report/{job}/{run}`: the end of a pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassReport {
    pub end: PassEnd,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reader: Option<ReaderKind>,
    /// The readers of a disc read or title pass, in the order it came to
    /// them. The last may be one it did not start because it cannot be used
    /// ([`ReadCauseKind::ReaderNotStarted`](crate::read_cause::ReadCauseKind::ReaderNotStarted)):
    /// after a reader that failed, the pass's `end` is then that reader's
    /// and not the last one's. A worker from before this left such a reader
    /// out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tried: Vec<ReaderAttempt>,
    /// With a navigation pass or a fetch of menu clips that did not end
    /// done, or a disc read or title pass that ended before it tried a
    /// reader: why. Each reader tried carries its own
    /// ([`ReaderAttempt::cause`]). `None` when the end says all there is,
    /// for other passes and from a worker that does not report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_cause: Option<ReadCause>,
    /// With `read_cause` `READ_NAVIGATION_FAILED`,
    /// `READ_DRIVE_CHECK_FAILED` or `READ_MENU_CLIPS_FAILED`: what failed in
    /// the look at the disc, with its file and the system's error. With no
    /// `read_cause` and failed `menu_pages`: the same of the files the menu
    /// is drawn from, looked for after a read that is not changed by it. It
    /// says no more of how the pass ended than `end` does. `None` when the
    /// end says all there is, and from a worker that does not report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub navigation_fault: Option<crate::navigation_fault::NavigationFault>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unreadable: Vec<Unreadable>,
    /// For people: the guard's reason, the upload error, the tail of
    /// ffmpeg's log.
    pub detail: String,
    pub exit_code: Option<i32>,
    pub wall_ms: u64,
    pub peak_scratch_bytes: u64,
    pub cache: CacheFacts,
    /// With [`PassEnd::PassRefused`]: the health problems that made the
    /// worker refuse the pass, with the same codes its check-in shows.
    #[serde(default)]
    pub problems: Vec<crate::checkin::Problem>,
    /// With [`PassEnd::PassRefused`] by the guard: one of [`guard`]'s codes
    /// (a newer worker may send one this build does not know).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard: Option<String>,
    /// With the guard code [`guard::FILTER`]: the ffmpeg filter the pass
    /// needs that the worker's ffmpeg does not list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_filter: Option<String>,
    /// With the guard codes [`guard::STREAM_ID`], [`guard::SUBTITLE`] and
    /// [`guard::TITLE`]: the source stream as the pass names it (its id
    /// when the pass gave one, else its index).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_stream: Option<u32>,
    /// How the pass read its source, once the worker chose; `None` from a
    /// worker that does not report it (it read over the link) and for a
    /// pass refused before the choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceUse>,
    /// With [`PassEnd::PassDone`] of a pass that carried attachments
    /// ([`PassSpec::attachments`]): how many attached files the side stream
    /// holds, read from its Matroska header as it went up. `None` for other
    /// passes, from a worker that does not report it, and when the header
    /// could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<u32>,
    /// What ffmpeg ran, once it started; `None` for a pass refused or
    /// failed before ffmpeg started, and from a worker that does not report
    /// it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ran: Option<Ran>,
    /// With [`PassEnd::PassFfmpegFailed`]: the
    /// [`scryer_transcode_command::faults`] code ffmpeg's log named, when it
    /// named one (a newer worker may send one this build does not know).
    /// With [`PassEnd::PassTitleJoinFailed`]: the join's reason code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault: Option<String>,
    /// With a disc read: the reader said it could not check the files it
    /// copied against the disc's content hash table, so the files went up
    /// unverified. Information, not a failure; false otherwise and from a
    /// worker that does not report it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hashes_unverified: bool,
    /// With a pass that lists its source's streams before it runs (a
    /// remux of a DVD title, see `needs_presence`): the source stream ids
    /// of the tracks its side stream carries, in the pass's track order.
    /// A track the pass named and this leaves out was not in the source,
    /// and the side stream has no track for it. `None` for other passes
    /// and for a pass that ended before the list was read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carried: Option<Vec<u32>>,
    /// With a pass that measured its source's fields before it ran
    /// (`Fields::Measure`): what the samples showed, and so the treatment
    /// the pass took; its `film_rate` says whether a soft telecine went to
    /// film's rate, for a pass that asked. `None` for other passes and for a pass that ended
    /// before the samples were read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<scryer_transcode_command::field_scan::FieldScan>,
    /// With a `menu_text` pass that is done: what each picture says, in the
    /// reel's order, then each area of its frames. `None` for other passes and ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub menu_text: Option<Vec<scryer_transcode_command::menu_text::PictureText>>,
    /// With a `disc_title_scan` pass that read MakeMKV's scan: its titles.
    /// `None` for other passes and from a worker that does not report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_scan: Option<crate::titles::TitleScan>,
    /// With a `disc_title_read` pass: one result per requested title, in
    /// request order, once the pass got as far as the titles. Empty for
    /// other passes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub titles: Vec<crate::titles::TitleResult>,
    /// With a pass that asked for it (`resume` in [`Push::Pass`]): what it
    /// did with the files it had kept. `reader` is then the reader that made
    /// the files, and `tried` is empty when the kept files were enough. A
    /// core from before `resume` refuses a report with a `reader` and no
    /// `tried`; it can only get one when it took the place of a newer core
    /// while the pass ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<crate::chunks::KeptUse>,
    /// With a pass that asked for it (`resume` in [`Push::Pass`]), however it
    /// ended: how well each file (or title) of the read that the core has
    /// accepted was read, those of earlier passes included whose report was
    /// not answered. The core stores them before it answers this report 2xx,
    /// which is what lets the worker forget them ([`crate::chunks`]). Empty for
    /// other passes, when nothing was accepted, and from an older worker: a
    /// file accepted and not named here or before is not known to be good.
    ///
    /// With a read that stays with the worker
    /// ([`Resume::hold`](crate::chunks::Resume::hold)): every file the worker
    /// holds whole now, in place of those the core accepted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accepted: Vec<crate::chunks::AcceptedFile>,
    /// With a `disc_menu_clips` pass whose menu clips could not be fetched:
    /// why. `None` for other passes, for one that fetched them, and when the
    /// end says all there is (cancelled, the disc changed). With one that is
    /// done it stands only beside a `menu_pages` that has pages: they were
    /// drawn without the clips.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub menu_clips: Option<crate::menu_clips::MenuClipsReason>,
    /// With a pass that may send a disc's finished menu, `disc_menu_clips`, a
    /// disc read or a title read, from a worker that draws menus
    /// ([`Optical::menu_pages`](crate::checkin::Optical::menu_pages)): whether
    /// its pages came, and why not or not all of them ([`crate::menu_pages`]).
    /// A failed state comes without an upload. It never decides a read's end.
    /// `None` for other passes, for a read that was not done, for a disc with
    /// no menu, and when the pass ended before it was known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub menu_pages: Option<crate::menu_pages::MenuPagesState>,
    /// With a pass that was asked for a disc's early previews: what came of
    /// them ([`crate::early_previews`]). Beside any end, which it never
    /// decides. `None` for other passes, and when the pass ended before the
    /// disc was looked at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub early_previews: Option<crate::early_previews::EarlyPreviewsReport>,
    /// With a `title_build` pass that is done: the title. `None` for other
    /// passes and ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<crate::kept_title::TitleFacts>,
    /// With [`PassEnd::PassAudioPhase`]: what was found for each of the pass's
    /// checks ([`crate::kept_title::TitleUse::phases`]), in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub phases: Vec<crate::kept_title::PhaseFound>,
    /// With a whole-disc read of a DVD whose reader ended done: what the
    /// sectors the disc's titles play were found to be. It is already in
    /// `unreadable`, which no longer lists a file found good whose reader could
    /// not tell. `None` for other passes, and for a read kept by a worker that
    /// did not look.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<crate::evidence::DiscEvidence>,
    /// With a `disc_range_read` pass: what came of each file of the read
    /// ([`crate::clip_ranges`]), by its place in
    /// [`RangeRead::merged`](scryer_transcode_command::RangeRead::merged),
    /// those an earlier pass read included. Empty for other passes, and when
    /// the pass ended before the disc was looked at.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ranges: Vec<crate::clip_ranges::RangeResult>,
    /// With a pass that ran: the number of the last status the worker
    /// gathered before it let the run go. A [`Status`](crate::checkin::Status)
    /// numbered at or below it may still show the run, whenever it arrives,
    /// and says nothing of what the worker holds after this report. One
    /// numbered above it shows the run only while work of the pass lingers.
    /// 0 for a pass that did not start and from an older worker, so that
    /// every status is taken as a later one; a core built before it ignores
    /// it.
    #[serde(default)]
    pub last_status: crate::checkin::StatusSeq,
}

/// Most stream ids [`PassReport::carried`] holds.
pub const MAX_CARRIED: usize = 1024;

/// Most arguments [`Ran::argv`] holds.
pub const MAX_RAN_ARGS: usize = 4096;
/// Longest argument in [`Ran::argv`], in bytes.
pub const MAX_RAN_ARG: usize = 64 * 1024;
/// Most bytes of all of [`Ran::argv`]'s arguments together.
pub const MAX_RAN_ARGV_BYTES: usize = 256 * 1024;

/// The ffmpeg command a pass ran, and the ffmpeg that ran it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ran {
    /// The arguments after the program, as the worker shows them: the
    /// source is `<source>`, a device is its check-in id, and every other
    /// path is a fixed name in the run's folder. No path of the worker's
    /// own appears.
    pub argv: Vec<String>,
    /// The arguments past the bounds were cut: an argument longer than
    /// [`MAX_RAN_ARG`] keeps its first bytes, and arguments past
    /// [`MAX_RAN_ARGS`] or [`MAX_RAN_ARGV_BYTES`] are left out. The ones
    /// kept are exact otherwise.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cut: bool,
    pub ffmpeg: FfmpegIdentity,
}

/// Which ffmpeg ran a pass, from the worker's own probe of it (the one its
/// check-in carries).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FfmpegIdentity {
    /// ffmpeg's version line, for people, at most
    /// [`crate::checkin::MAX_TEXT`] bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The release read from the version line; `None` when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<crate::checkin::FfmpegRelease>,
    /// The fix level when this ffmpeg is Scryer's own build; `None` for any
    /// other build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork: Option<crate::checkin::ForkLevel>,
    pub source: crate::checkin::FfmpegSource,
}

impl FfmpegIdentity {
    /// The identity of the ffmpeg a check-in describes, its version line
    /// scrubbed and cut to the bound.
    pub fn of(ffmpeg: &crate::checkin::Ffmpeg) -> Self {
        let mut version = ffmpeg.version.clone();
        if let Some(v) = &mut version {
            crate::text::scrub(v);
            crate::text::cut(v, crate::checkin::MAX_TEXT);
        }
        Self { version, release: ffmpeg.release, fork: ffmpeg.fork, source: ffmpeg.source }
    }
}

impl Ran {
    /// What a worker reports for `shown` run by `ffmpeg`, scrubbed and cut
    /// to the bounds.
    pub fn new(shown: &[String], ffmpeg: FfmpegIdentity) -> Self {
        let mut cut = false;
        let mut total = 0;
        let mut argv = Vec::with_capacity(shown.len().min(MAX_RAN_ARGS));
        for a in shown {
            let mut a = a.clone();
            crate::text::scrub(&mut a);
            if a.len() > MAX_RAN_ARG {
                crate::text::cut(&mut a, MAX_RAN_ARG);
                cut = true;
            }
            if argv.len() == MAX_RAN_ARGS || total + a.len() > MAX_RAN_ARGV_BYTES {
                cut = true;
                break;
            }
            total += a.len();
            argv.push(a);
        }
        Self { argv, cut, ffmpeg }
    }

    fn validate(&self) -> Result<(), LinkError> {
        let bad = |what: String| Err(LinkError::new(ErrorKind::ReportInvalid, what));
        if self.argv.len() > MAX_RAN_ARGS {
            return bad(format!("more than {MAX_RAN_ARGS} ffmpeg arguments"));
        }
        if self.argv.iter().any(|a| a.len() > MAX_RAN_ARG) || self.argv.iter().map(String::len).sum::<usize>() > MAX_RAN_ARGV_BYTES {
            return bad("ffmpeg arguments past their bounds".into());
        }
        if !self.argv.iter().all(|a| crate::text::is_clean(a)) {
            return Err(LinkError::new(ErrorKind::TextUnprintable, "ffmpeg arguments"));
        }
        match &self.ffmpeg.version {
            Some(v) if v.len() > crate::checkin::MAX_TEXT => bad("ffmpeg version line too long".into()),
            Some(v) if !crate::text::is_clean(v) => Err(LinkError::new(ErrorKind::TextUnprintable, "ffmpeg version line")),
            _ => Ok(()),
        }
    }
}

/// Where a pass read its source from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceMode {
    /// Over the link (`READ`s through the worker's cache and loopback).
    Link,
    /// The mapped file, opened by ffmpeg directly.
    Mapped,
    /// Files this worker kept of a disc read, through its cache and loopback
    /// ([`crate::kept`]).
    Kept,
    /// A mode a newer worker reports that this build does not know.
    #[serde(other)]
    Unknown,
}

/// How a pass read its source, and why it did not use, or stopped using,
/// the mapped source the pass named.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceUse {
    pub mode: SourceMode,
    /// One of [`crate::mapped::codes`] (a newer worker may send one this
    /// build does not know). With [`SourceMode::Link`]: why the mapped
    /// source was not used. With [`SourceMode::Mapped`]:
    /// [`crate::mapped::codes::READ_FAILED`], the mapped read failed during
    /// the pass. `None` when the pass named no mapped source or used it
    /// without a problem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<String>,
}

/// A code as reports carry one: uppercase ASCII, digits and `_`, at most
/// [`crate::checkin::MAX_NAME`] bytes.
pub(crate) fn is_code(c: &str) -> bool {
    !c.is_empty() && c.len() <= crate::checkin::MAX_NAME && c.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// Longest [`PassReport::detail`], in bytes.
pub const MAX_DETAIL: usize = 32 * 1024;
/// Largest encoded [`PassReport`]: room for a detail and an argument list
/// of quotes and backslashes, problems, and one damage record and one
/// [`crate::chunks::AcceptedFile`] per file.
pub const MAX_REPORT: usize = (1 << 20) + (48 + 312) * scryer_transcode_command::MAX_DISC_FILES;

impl PassReport {
    /// Make `detail` fit [`PassReport::validate`]: `\r\n` and lone `\r`
    /// (ffmpeg's progress lines) become `\n`, every other character
    /// [`crate::text::is_clean`] refuses is replaced in each line, and the
    /// last [`MAX_DETAIL`] bytes are kept from the start of a line. What
    /// ffmpeg prints is not ours to refuse, so it is cleaned before sending.
    pub fn scrub(&mut self) {
        let d = &mut self.detail;
        let lines_ok = d.split('\n').all(crate::text::is_clean);
        if !lines_ok {
            let mut out = String::with_capacity(d.len());
            for (i, line) in d.replace("\r\n", "\n").split(['\n', '\r']).enumerate() {
                if i > 0 {
                    out.push('\n');
                }
                let mut l = line.to_string();
                crate::text::scrub(&mut l);
                out.push_str(&l);
            }
            *d = out;
        }
        if d.len() > MAX_DETAIL {
            let mut from = d.len() - MAX_DETAIL;
            while !d.is_char_boundary(from) {
                from += 1;
            }
            // Start at a whole line when one begins inside the kept part.
            if let Some(nl) = d[from..].find('\n') {
                from += nl + 1;
            }
            d.drain(..from);
        }
    }

    pub fn validate(&self) -> Result<(), LinkError> {
        let bad = |what: String| Err(LinkError::new(ErrorKind::ReportInvalid, what));
        if self.detail.len() > MAX_DETAIL {
            return bad(format!("detail longer than {MAX_DETAIL} bytes"));
        }
        if !self.detail.split('\n').all(crate::text::is_clean) {
            return Err(LinkError::new(ErrorKind::TextUnprintable, "report detail"));
        }
        if self.problems.len() > crate::checkin::MAX_PROBLEMS {
            return bad(format!("more than {} problems", crate::checkin::MAX_PROBLEMS));
        }
        let mut readers = std::collections::HashSet::new();
        if self.tried.len() > crate::checkin::MAX_DEVICES || self.tried.iter().any(|a| a.reader != ReaderKind::Unknown && !readers.insert(a.reader)) {
            return bad("invalid reader attempts".into());
        }
        for cause in self.read_cause.iter().chain(self.tried.iter().filter_map(|a| a.cause.as_ref())) {
            cause.validate()?;
        }
        if let Some(fault) = &self.navigation_fault {
            fault.validate()?;
        }
        // Once a file is accepted its producer owns the run. A later
        // attempt cannot be credited with another reader's uploads. Kept
        // files were made by a reader of an earlier pass.
        if let Some(reader) = self.reader
            && !(self.kept.is_some() && self.tried.is_empty())
            && self.tried.last().map(|attempt| attempt.reader) != Some(reader)
        {
            return bad("inconsistent upload reader".into());
        }
        if self.end == PassEnd::PassDone {
            if !self.unreadable.is_empty() {
                return bad("successful pass with unreadable files".into());
            }
            if let Some(last) = self.tried.last()
                && (self.reader.is_none() || last.end != PassEnd::PassDone)
            {
                return bad("successful pass without a successful upload reader".into());
            }
        }
        if self.menu_pages.as_ref().is_some_and(|s| !is_code(s.code())) {
            return bad("menu pages state".into());
        }
        let pages = self.menu_pages.as_ref().is_some_and(crate::menu_pages::MenuPagesState::has_pages);
        if self.menu_clips.as_ref().is_some_and(|r| !is_code(r.code()) || (self.end == PassEnd::PassDone && !pages)) {
            return bad("menu clips reason".into());
        }
        if self.early_previews.as_ref().is_some_and(|r| !r.is_valid()) {
            return bad("early previews".into());
        }
        if let Some(carried) = &self.carried {
            let mut seen = std::collections::HashSet::new();
            if carried.len() > MAX_CARRIED || !carried.iter().all(|id| seen.insert(*id)) {
                return bad("invalid carried streams".into());
            }
        }
        if self.fields.as_ref().is_some_and(|f| f.spans.len() > scryer_transcode_command::field_scan::MAX_SPANS) {
            return bad("too many field spans".into());
        }
        if let Some(texts) = &self.menu_text {
            use scryer_transcode_command::menu_text::{MAX_MENU_PICTURES, PictureText};
            if texts.len() > MAX_MENU_PICTURES || !texts.iter().all(PictureText::within) {
                return bad("menu text out of bounds".into());
            }
            if texts.iter().any(|t| matches!(t, PictureText::Read { text } if !crate::text::is_clean(text))) {
                return Err(LinkError::new(ErrorKind::TextUnprintable, "menu text"));
            }
        }
        let mut files = std::collections::HashSet::new();
        if self.unreadable.len() > scryer_transcode_command::MAX_DISC_FILES
            || self.unreadable.iter().any(|f| {
                f.index as usize >= scryer_transcode_command::MAX_DISC_FILES
                    || !files.insert(f.index)
                    || f.bytes.is_some_and(|n| n == 0 || n > crate::api::MAX_OUTPUT_BYTES)
            })
        {
            return bad("invalid unreadable files".into());
        }
        let mut accepted = std::collections::HashSet::new();
        if self.accepted.len() > scryer_transcode_command::MAX_DISC_FILES
            || self.accepted.iter().any(|f| {
                f.index as usize >= scryer_transcode_command::MAX_DISC_FILES
                    || !accepted.insert(f.index)
                    || f.unreadable.and_then(|d| d.bytes).is_some_and(|n| n == 0 || n > crate::api::MAX_OUTPUT_BYTES)
            })
        {
            return bad("invalid accepted files".into());
        }
        if self.guard.as_deref().is_some_and(|g| !is_code(g)) {
            return bad("guard code".into());
        }
        if self
            .guard_filter
            .as_deref()
            .is_some_and(|f| f.is_empty() || f.len() > crate::checkin::MAX_NAME || !f.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        {
            return bad("guard filter name".into());
        }
        if self.source.as_ref().and_then(|s| s.fallback.as_deref()).is_some_and(|c| !is_code(c)) {
            return bad("mapped source code".into());
        }
        if let Some(r) = &self.ran {
            r.validate()?;
        }
        if let Some(scan) = &self.title_scan {
            scan.validate()?;
        }
        if let Some(title) = &self.title {
            title.validate()?;
        }
        if let Some(evidence) = &self.evidence {
            evidence.validate()?;
        }
        if self.phases.len() > crate::kept_title::MAX_TITLE_TRACKS {
            return bad("too many audio phases".into());
        }
        crate::titles::validate_results(&self.titles)?;
        if self.end == PassEnd::PassDone && self.titles.iter().any(|t| t.outcome != crate::titles::TitleOutcome::Done) {
            return bad("successful pass with a title not done".into());
        }
        crate::clip_ranges::validate_results(&self.ranges)?;
        if self.end == PassEnd::PassDone && self.ranges.iter().any(|r| !r.outcome.vouched()) {
            return bad("successful pass with a range not vouched for".into());
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>, LinkError> {
        self.validate()?;
        let b = serde_json::to_vec(self).map_err(|e| LinkError::new(ErrorKind::ReportInvalid, e.to_string()))?;
        if b.len() > MAX_REPORT {
            return Err(LinkError::new(ErrorKind::BodyTooLarge, format!("{} bytes", b.len())));
        }
        Ok(b)
    }

    pub fn decode(b: &[u8]) -> Result<Self, LinkError> {
        if b.len() > MAX_REPORT {
            return Err(LinkError::new(ErrorKind::BodyTooLarge, format!("{} bytes", b.len())));
        }
        let r: Self = serde_json::from_slice(b).map_err(|e| LinkError::new(ErrorKind::ReportInvalid, e.to_string()))?;
        r.validate()?;
        Ok(r)
    }
}

/// Why the worker refused a pass before running it.
pub use scryer_transcode_command::codes as guard;

/// Largest push JSON and attachment the worker accepts.
pub const MAX_PUSH_JSON: usize = 16 << 20;
pub const MAX_PUSH_ATTACHMENT: usize = 64 << 20;

/// Whether a drive job, drive pass or eject push is well formed: a drive's
/// job and passes carry no file source, and an eject names valid ids. The
/// sender checks it before encoding. The receiver checks it per push and
/// refuses that push alone, so a malformed one does not end the session.
pub fn validate_push(p: &Push, attachment: &[u8]) -> Result<(), LinkError> {
    match p {
        Push::Job { drive: Some(_), handle, size, prefetch, slice_units, .. }
            if !handle.is_empty() || *size != 0 || !prefetch.is_empty() || slice_units.is_some() || !attachment.is_empty() =>
        {
            Err(LinkError::new(ErrorKind::PushMalformed, "drive job carries a file source"))
        }
        Push::Job { kept: Some(kept), drive, handle, size, prefetch, .. }
            if drive.is_some() || handle.is_empty() || !prefetch.is_empty() || !attachment.is_empty() || kept.size() != Some(*size) =>
        {
            Err(LinkError::new(ErrorKind::PushMalformed, "invalid kept source"))
        }
        Push::Job { title: Some(title), kept, size, .. } if kept.is_none() || !title.valid_for(*size) => {
            Err(LinkError::new(ErrorKind::PushMalformed, "invalid title"))
        }
        Push::Pass { spec, title, mapped, resume, .. }
            if (spec.kind == scryer_transcode_command::PassKind::TitleBuild && (title.is_some() || mapped.is_some() || resume.is_some()))
                || title.as_ref().is_some_and(|t| mapped.is_some() || !t.valid_for(spec)) =>
        {
            Err(LinkError::new(ErrorKind::PushMalformed, "invalid title pass"))
        }
        Push::Pass { spec, menu_language: Some(_), .. } if !crate::menu_pages::draws_menu(spec.kind) => {
            Err(LinkError::new(ErrorKind::PushMalformed, "the pass draws no menu"))
        }
        Push::Pass { spec, early_previews: true, .. } if spec.kind != scryer_transcode_command::PassKind::DiscMenuClips => {
            Err(LinkError::new(ErrorKind::PushMalformed, "the pass makes no early previews"))
        }
        Push::Pass { spec, keep_from, mapped, .. } if spec.kind.is_drive() && (keep_from.is_some() || mapped.is_some() || !attachment.is_empty()) => {
            Err(LinkError::new(ErrorKind::PushMalformed, "drive pass carries a file source"))
        }
        Push::Pass { spec, resume: Some(resume), .. } if !resume.valid_for(spec) => Err(LinkError::new(ErrorKind::PushMalformed, "the pass cannot be resumed")),
        Push::ReleaseReads { reads } if reads.is_empty() || reads.len() > crate::chunks::MAX_RELEASED_READS || !attachment.is_empty() => {
            Err(LinkError::new(ErrorKind::PushMalformed, "invalid read release"))
        }
        Push::Eject { drive, request, .. } if !crate::api::valid_id(drive) || !crate::api::valid_id(request) || !attachment.is_empty() => {
            Err(LinkError::new(ErrorKind::PushMalformed, "invalid eject request"))
        }
        Push::KeyFiles { files } if !crate::keys::valid_key_files(files) || !attachment.is_empty() => {
            Err(LinkError::new(ErrorKind::PushMalformed, "invalid key file set"))
        }
        Push::MakeMkvKey { key } if key.as_ref().is_some_and(|k| !k.is_valid()) || !attachment.is_empty() => {
            Err(LinkError::new(ErrorKind::PushMalformed, "invalid MakeMKV key"))
        }
        Push::Job { .. }
        | Push::Pass { .. }
        | Push::Eject { .. }
        | Push::KeyFiles { .. }
        | Push::MakeMkvKey { .. }
        | Push::Cancel { .. }
        | Push::Retain { .. }
        | Push::Recheck
        | Push::LogLevel { .. }
        | Push::ReleaseParked { .. }
        | Push::ReleaseReads { .. }
        | Push::Trial { .. }
        | Push::CancelTrial { .. }
        | Push::Unknown => Ok(()),
    }
}

/// `u32 json length || json || u32 attachment length || attachment`
pub fn encode_push(p: &Push, attachment: &[u8]) -> Result<Bytes, LinkError> {
    validate_push(p, attachment)?;
    let json = serde_json::to_vec(p).map_err(|e| LinkError::new(ErrorKind::PushMalformed, e.to_string()))?;
    if json.len() > MAX_PUSH_JSON {
        return Err(LinkError::new(ErrorKind::PushJsonTooLarge, format!("{} bytes", json.len())));
    }
    if attachment.len() > MAX_PUSH_ATTACHMENT {
        return Err(LinkError::new(ErrorKind::PushAttachmentTooLarge, format!("{} bytes", attachment.len())));
    }
    let mut b = BytesMut::with_capacity(8 + json.len() + attachment.len());
    b.extend_from_slice(&(json.len() as u32).to_be_bytes());
    b.extend_from_slice(&json);
    b.extend_from_slice(&(attachment.len() as u32).to_be_bytes());
    b.extend_from_slice(attachment);
    Ok(b.freeze())
}

/// Splits the control stream into pushes. Each length is checked as soon
/// as its four bytes are in, before anything is buffered toward it.
#[derive(Default)]
pub struct PushReader {
    buf: BytesMut,
}

impl PushReader {
    pub fn feed(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    /// Bytes buffered toward the next push.
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    pub fn next_push(&mut self) -> Result<Option<(Push, Bytes)>, LinkError> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let jl = u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize;
        if jl > MAX_PUSH_JSON {
            return Err(LinkError::new(ErrorKind::PushJsonTooLarge, format!("{jl} bytes")));
        }
        if self.buf.len() < 8 + jl {
            return Ok(None);
        }
        let a = &self.buf[4 + jl..8 + jl];
        let al = u32::from_be_bytes([a[0], a[1], a[2], a[3]]) as usize;
        if al > MAX_PUSH_ATTACHMENT {
            return Err(LinkError::new(ErrorKind::PushAttachmentTooLarge, format!("{al} bytes")));
        }
        if self.buf.len() < 8 + jl + al {
            return Ok(None);
        }
        self.buf.advance(4);
        let json = self.buf.split_to(jl);
        self.buf.advance(4);
        let att = self.buf.split_to(al).freeze();
        let push = serde_json::from_slice(&json).map_err(|e| LinkError::new(ErrorKind::PushMalformed, e.to_string()))?;
        Ok(Some((push, att)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read_cause::ReadCauseKind;

    #[test]
    fn guard_codes_are_distinct() {
        let mut all = guard::ALL.to_vec();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), guard::ALL.len());
        assert!(all.iter().all(|c| c.starts_with("GUARD_") && c.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')));
    }

    #[test]
    fn push_frames_round_trip_in_pieces() {
        use scryer_transcode_command::{SideTrack, Source, SourceFormat};
        let spec = PassSpec {
            threads: None,
            source: Some(Source { format: SourceFormat::Mov, seek_cs: 350, probe: None, video_codec: None }),
            disc_read: None,
            title_read: None,
            range_read: None,
            stills: None,
            preview_clip: None,
            menu_text: None,
            video: None,
            tracks: vec![SideTrack::Copy {
                stream: 0,
                stream_id: None,
                drop_before: Some(-3),
                subtitle: None,
                title: Default::default(),
                default: Default::default(),
            }],
            attachments: false,
            covers: false,
            kind: Default::default(),
            audio_arguments: Vec::new(),
            length_us: None,
            compare: None,
        };
        let p = Push::Pass {
            title: None,
            job: "j1".into(),
            run: 2,
            spec: Box::new(spec),
            keep_from: Some(9),
            mapped: None,
            resume: None,
            menu_language: None,
            early_previews: false,
        };
        let f = encode_push(&p, b"abc").unwrap();
        let mut r = PushReader::default();
        for b in f.iter() {
            assert!(r.next_push().unwrap().is_none());
            r.feed(&[*b]);
        }
        let (got, att) = r.next_push().unwrap().unwrap();
        assert_eq!(got, p);
        assert_eq!(&att[..], b"abc");
        assert_eq!(r.buffered(), 0);
    }

    #[test]
    fn oversized_lengths_are_refused_at_once() {
        let mut r = PushReader::default();
        r.feed(&(1u32 << 30).to_be_bytes());
        assert_eq!(r.next_push().unwrap_err().kind(), ErrorKind::PushJsonTooLarge);
        let mut r = PushReader::default();
        r.feed(&2u32.to_be_bytes());
        r.feed(b"{}");
        r.feed(&(1u32 << 30).to_be_bytes());
        assert_eq!(r.next_push().unwrap_err().kind(), ErrorKind::PushAttachmentTooLarge);
        let mut r = PushReader::default();
        r.feed(&2u32.to_be_bytes());
        r.feed(b"{}");
        r.feed(&0u32.to_be_bytes());
        assert_eq!(r.next_push().unwrap_err().kind(), ErrorKind::PushMalformed);
    }

    #[test]
    fn a_kept_source_is_bounded_and_an_older_worker_passes_it_by() {
        use crate::kept::{KeptExtent, KeptSource, KeptSourceFile};
        let kept = KeptSource {
            read: "00112233445566778899aabbccddeeff".parse().unwrap(),
            files: vec![KeptSourceFile { index: 0, size: 9, blake3: [3; 32] }],
            extents: vec![KeptExtent { file: 0, offset: 2, length: 7 }],
        };
        let job = |kept: Option<KeptSource>, size: u64| Push::Job {
            title: None,
            job: "j".into(),
            handle: "h".into(),
            size,
            prefetch: vec![],
            slice_units: Some(4),
            resource: None,
            drive: None,
            kept,
        };
        let good = job(Some(kept.clone()), 7);
        let mut reader = PushReader::default();
        reader.feed(&encode_push(&good, &[]).unwrap());
        assert_eq!(reader.next_push().unwrap(), Some((good.clone(), Bytes::new())));
        assert!(encode_push(&good, &[1]).is_err(), "nothing is fetched ahead of it");
        assert!(encode_push(&job(Some(kept.clone()), 8), &[]).is_err(), "the size is the ranges'");
        let mut outside = kept.clone();
        outside.extents[0].length = 8;
        assert!(encode_push(&job(Some(outside), 8), &[]).is_err());
        let mut both = good.clone();
        if let Push::Job { drive, .. } = &mut both {
            *drive = Some(DriveSource { drive: "unit".into(), generation: 1, fingerprint: None });
        }
        assert!(encode_push(&both, &[]).is_err());
        // Without one the push is what it was before the field.
        assert!(!serde_json::to_string(&job(None, 7)).unwrap().contains("kept"));
        #[derive(Deserialize)]
        #[serde(tag = "push", rename_all = "snake_case")]
        enum Older {
            Job { size: u64 },
        }
        let Older::Job { size } = serde_json::from_slice(&serde_json::to_vec(&good).unwrap()).unwrap();
        assert_eq!(size, 7);
    }

    #[test]
    fn optical_job_and_eject_messages_round_trip() {
        let drive = DriveSource { drive: "unit".into(), generation: 4, fingerprint: Some([255; 32]) };
        assert!(valid_job_resource(None, None));
        assert!(valid_job_resource(Some("preview"), None));
        assert!(valid_job_resource(Some("drive:unit"), Some(&drive)));
        assert!(!valid_job_resource(Some("drive:other"), Some(&drive)));
        assert!(!valid_job_resource(None, Some(&drive)));
        assert!(!valid_job_resource(Some("drive:unit"), None));
        let old = r#"{"push":"job","job":"j","handle":"src","size":5,"prefetch":[],"slice_units":null}"#;
        assert_eq!(serde_json::to_string(&serde_json::from_str::<Push>(old).unwrap()).unwrap(), old);
        let job = Push::Job {
            title: None,
            job: "j".into(),
            handle: String::new(),
            size: 0,
            prefetch: vec![],
            slice_units: None,
            resource: Some("drive:unit".into()),
            drive: Some(drive),
            kept: None,
        };
        assert!(encode_push(&job, &[1]).is_err());
        // A malformed push decodes and is refused alone; the pushes after
        // it on the same stream still arrive.
        let mut reader = PushReader::default();
        let json = serde_json::to_vec(&job).unwrap();
        let mut raw = (json.len() as u32).to_be_bytes().to_vec();
        raw.extend_from_slice(&json);
        raw.extend_from_slice(&1u32.to_be_bytes());
        raw.push(1);
        reader.feed(&raw);
        reader.feed(&encode_push(&Push::Cancel { job: "j".into() }, &[]).unwrap());
        let (malformed, attachment) = reader.next_push().unwrap().unwrap();
        assert!(validate_push(&malformed, &attachment).is_err());
        assert_eq!(reader.next_push().unwrap(), Some((Push::Cancel { job: "j".into() }, Bytes::new())));
        let eject = Push::Eject { drive: "unit".into(), generation: 4, request: "r".into() };
        for push in [job, eject] {
            let mut reader = PushReader::default();
            reader.feed(&encode_push(&push, &[]).unwrap());
            assert_eq!(reader.next_push().unwrap(), Some((push, Bytes::new())));
        }
        for notice in [
            Notice::PassProgress { job: "j".into(), run: 1, encoded_us: 0, read_bytes: Some(9), total_bytes: Some(12), reader_phase: None, reader: None },
            Notice::JobRefused { job: "j".into(), reason: JobRefusal::ResourceUnavailable, held: None },
            Notice::Ejected { request: "r".into(), ok: true, reason: None },
            Notice::ejected("r".into(), Err(EjectRefusal::DriveBusy)),
        ] {
            let mut reader = NoticeReader::default();
            reader.feed(&encode_notice(&notice).unwrap());
            assert_eq!(reader.next_notice().unwrap(), Some(notice));
        }
        assert!(encode_notice(&Notice::Ejected { request: "r".into(), ok: false, reason: None }).is_err());
        assert!(
            encode_notice(&Notice::PassProgress {
                job: "j".into(),
                run: 1,
                encoded_us: 0,
                read_bytes: Some(10),
                total_bytes: Some(5),
                reader_phase: None,
                reader: None
            })
            .is_err()
        );
    }

    #[test]
    fn optical_reports_and_digests_are_bounded() {
        let finish = UploadFinish { size: crate::api::MAX_OUTPUT_BYTES, crc: u64::MAX, blake3: Some([255; 32]) };
        assert_eq!(UploadFinish::decode(&serde_json::to_vec(&finish).unwrap()).unwrap(), finish);
        assert!(UploadFinish::decode(br#"{"size":1,"crc":1,"blake3":[0]}"#).is_err());
        let mut r = report("");
        r.reader = Some(ReaderKind::MakeMkv);
        r.end = PassEnd::PassDiscUnreadable;
        r.tried = vec![ReaderAttempt::new(ReaderKind::FreeMkv, PassEnd::PassReaderCannotOpen), ReaderAttempt::new(ReaderKind::MakeMkv, r.end)];
        r.unreadable = vec![Unreadable { index: 1, bytes: None }, Unreadable { index: 2, bytes: Some(2048) }];
        assert_eq!(PassReport::decode(&r.encode().unwrap()).unwrap(), r);
        // Causes travel on the attempt and on the pass, and are bounded.
        let cause = ReadCause { error: Some(7000), ..ReadCause::new(ReadCauseKind::ReaderError) };
        r.tried[0].cause = Some(cause);
        let bytes = r.encode().unwrap();
        assert_eq!(PassReport::decode(&bytes).unwrap(), r);
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            json["tried"],
            serde_json::json!([
                {"reader": "free_mkv", "end": "PASS_READER_CANNOT_OPEN", "cause": {"kind": "READ_READER_ERROR", "error": 7000}},
                {"reader": "make_mkv", "end": "PASS_DISC_UNREADABLE"}
            ])
        );
        assert!(json.get("read_cause").is_none());
        // A core from before the cause reads the attempts as it did.
        #[derive(Deserialize, Debug, PartialEq)]
        struct OlderAttempt {
            reader: ReaderKind,
            end: PassEnd,
        }
        let older: Vec<OlderAttempt> = serde_json::from_value(json["tried"].clone()).unwrap();
        assert_eq!(older[0], OlderAttempt { reader: ReaderKind::FreeMkv, end: PassEnd::PassReaderCannotOpen });
        let bad = Some(ReadCause { count: Some(2), of: Some(1), ..cause });
        r.tried[0].cause = bad;
        assert_eq!(r.encode().unwrap_err().kind(), ErrorKind::ReportInvalid);
        r.tried[0].cause = None;
        r.read_cause = bad;
        assert_eq!(r.encode().unwrap_err().kind(), ErrorKind::ReportInvalid);
        r.read_cause = Some(cause);
        assert_eq!(PassReport::decode(&r.encode().unwrap()).unwrap(), r);
        r.read_cause = None;
        r.unreadable.push(r.unreadable[0]);
        assert!(r.encode().is_err());
        r.unreadable.clear();
        r.tried.push(r.tried[0]);
        assert!(r.encode().is_err());
        // A next reader that cannot be used is listed after the one that
        // failed; the pass keeps the failed one's end.
        let mut r = report("");
        r.end = PassEnd::PassReaderCannotOpen;
        let unstarted = Some(ReadCause::new(ReadCauseKind::ReaderNotStarted));
        r.tried = vec![
            ReaderAttempt::new(ReaderKind::FreeMkv, r.end),
            ReaderAttempt::new(ReaderKind::MakeMkv, PassEnd::PassReaderRegistrationRequired).because(unstarted),
        ];
        let bytes = r.encode().unwrap();
        assert_eq!(PassReport::decode(&bytes).unwrap(), r);
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            json["tried"][1],
            serde_json::json!({"reader": "make_mkv", "end": "PASS_READER_REGISTRATION_REQUIRED", "cause": {"kind": "READ_READER_NOT_STARTED"}})
        );
        let older: Vec<OlderAttempt> = serde_json::from_value(json["tried"].clone()).unwrap();
        assert_eq!(older[1], OlderAttempt { reader: ReaderKind::MakeMkv, end: PassEnd::PassReaderRegistrationRequired });
        // How far a reader got travels beside its end, within its total. A
        // core from before the counts reads the attempt as it did, and the
        // attempt of a worker from before them has none.
        r.tried[0] = r.tried[0].having_read(12, 10);
        let bytes = r.encode().unwrap();
        assert_eq!(PassReport::decode(&bytes).unwrap(), r);
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["tried"][0], serde_json::json!({"reader": "free_mkv", "end": "PASS_READER_CANNOT_OPEN", "read_bytes": 10, "total_bytes": 10}));
        let older: Vec<OlderAttempt> = serde_json::from_value(json["tried"].clone()).unwrap();
        assert_eq!(older[0], OlderAttempt { reader: ReaderKind::FreeMkv, end: PassEnd::PassReaderCannotOpen });
        let from_older: ReaderAttempt = serde_json::from_str(r#"{"reader":"free_mkv","end":"PASS_READER_CANNOT_OPEN"}"#).unwrap();
        assert_eq!((from_older.read_bytes, from_older.total_bytes), (None, None));
    }

    #[test]
    fn title_reports_travel_and_older_cores_pass_them_by() {
        use crate::titles::{ScannedSource, ScannedTitle, TitleOutcome, TitleResult, TitleScan, TitleUnmapped};
        let mut scan = report("");
        scan.end = PassEnd::PassDone;
        scan.exit_code = Some(0);
        scan.title_scan = Some(TitleScan {
            count: 1,
            titles: vec![ScannedTitle {
                index: 5,
                source: ScannedSource::Playlist { number: 1, part: None },
                clips: Some(vec![13, 14]),
                duration_ms: Some(8_532_000),
                chapters: Some(29),
                bytes: Some(1 << 30),
                named: true,
            }],
        });
        let bytes = scan.encode().unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["title_scan"]["titles"][0]["source"], serde_json::json!({"kind": "playlist", "number": 1}));
        assert_eq!(PassReport::decode(&bytes).unwrap(), scan);
        assert!(json.get("titles").is_none(), "no results on a scan");

        let mut read = report("");
        read.reader = Some(ReaderKind::MakeMkv);
        read.end = PassEnd::PassTitleNotMapped;
        read.tried = vec![ReaderAttempt::new(ReaderKind::MakeMkv, read.end)];
        read.titles = vec![
            TitleResult { index: 0, outcome: TitleOutcome::Done, unmapped: None, bytes: Some(9), makemkv_title: Some(5), cause: None },
            TitleResult {
                index: 1,
                outcome: TitleOutcome::NotMapped,
                unmapped: Some(TitleUnmapped::ClipNotOffered),
                bytes: None,
                makemkv_title: None,
                cause: None,
            },
        ];
        read.unreadable = vec![Unreadable { index: 0, bytes: None }];
        let bytes = read.encode().unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["end"], "PASS_TITLE_NOT_MAPPED");
        assert_eq!(json["titles"][1], serde_json::json!({"index": 1, "outcome": "not_mapped", "unmapped": "clip_not_offered"}));
        assert_eq!(PassReport::decode(&bytes).unwrap(), read);
        // A core from before the titles reads a failed pass of an end it
        // does not know and passes the new fields by.
        #[derive(Deserialize)]
        struct OlderReport {
            end: OlderEnd,
            unreadable: Vec<Unreadable>,
        }
        #[derive(Deserialize, Debug, PartialEq)]
        #[serde(rename_all = "SCREAMING_SNAKE_CASE")]
        enum OlderEnd {
            PassDone,
            #[serde(other)]
            Unknown,
        }
        let older: OlderReport = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(older.end, OlderEnd::Unknown);
        assert_eq!(older.unreadable.len(), 1);
        for end in [PassEnd::PassTitleNotMapped, PassEnd::PassTitleTooLarge] {
            assert_eq!(serde_json::to_value(end).unwrap(), end.code());
        }
        // A pass cannot be done with a title that is not.
        read.end = PassEnd::PassDone;
        read.tried[0].end = PassEnd::PassDone;
        read.unreadable.clear();
        assert_eq!(read.encode().unwrap_err().kind(), ErrorKind::ReportInvalid);
        read.titles[1] = TitleResult { index: 0, ..read.titles[0].clone() };
        assert_eq!(read.encode().unwrap_err().kind(), ErrorKind::ReportInvalid, "a request reported twice");
        read.titles.pop();
        assert!(read.encode().is_ok());
        // An old worker's report decodes with neither field.
        let old = br#"{"end":"PASS_DONE","detail":"","exit_code":0,"wall_ms":1,"peak_scratch_bytes":0,"cache":{"kept_units":0,"kept_bytes":0,"kept_served_bytes":0,"crc_dropped":0,"unvouched":0,"spill_failed":0,"crc_exchange_bytes":0,"refetch_bytes":0,"read_bytes":0,"served_bytes":0,"peak_loose_units":0,"loose_bound_units":0,"peak_held_units":0,"hold_cap_units":0,"hold_released":0,"peak_spill_bytes":0}}"#;
        let old = PassReport::decode(old).unwrap();
        assert!(old.title_scan.is_none() && old.titles.is_empty());
    }

    /// A title pass is a drive pass: it carries no file source, and a
    /// worker from before it refuses the kind it does not know.
    #[test]
    fn title_passes_are_drive_passes_and_older_workers_refuse_them() {
        let spec: PassSpec =
            serde_json::from_str(r#"{"kind":"disc_title_read","title_read":{"titles":[{"source":{"kind":"playlist","number":1},"clips":[1],"max_bytes":1}]}}"#)
                .unwrap();
        assert!(spec.validate().is_ok());
        let pass = |keep_from| Push::Pass {
            job: "j".into(),
            run: 0,
            spec: Box::new(spec.clone()),
            keep_from,
            mapped: None,
            resume: None,
            title: None,
            menu_language: None,
            early_previews: false,
        };
        assert!(validate_push(&pass(None), &[]).is_ok());
        assert!(validate_push(&pass(Some(1)), &[]).is_err());
        assert!(validate_push(&pass(None), &[1]).is_err());
        // What a worker that knows neither the kind nor the field makes of
        // it: an unknown kind it refuses before anything runs.
        let later: PassSpec = serde_json::from_str(r#"{"kind":"disc_title_later","title_later":{"x":1}}"#).unwrap();
        assert_eq!(later.kind, scryer_transcode_command::PassKind::Unknown);
        assert_eq!(later.validate().unwrap_err().code, scryer_transcode_command::codes::SPEC);
    }

    #[test]
    fn optical_reports_cannot_hide_damage_or_mix_upload_producers() {
        let invalid = |r: &PassReport| {
            assert_eq!(r.encode().unwrap_err().kind(), ErrorKind::ReportInvalid);
            let bytes = serde_json::to_vec(r).unwrap();
            assert_eq!(PassReport::decode(&bytes).unwrap_err().kind(), ErrorKind::ReportInvalid);
        };
        let mut r = report("");
        r.end = PassEnd::PassDone;
        r.exit_code = Some(0);
        assert_eq!(PassReport::decode(&r.encode().unwrap()).unwrap(), r);
        r.tried.push(ReaderAttempt::new(ReaderKind::FreeMkv, PassEnd::PassReaderFailed));
        r.tried.push(ReaderAttempt::new(ReaderKind::MakeMkv, PassEnd::PassDone));
        invalid(&r);
        r.reader = Some(ReaderKind::FreeMkv);
        invalid(&r);
        r.reader = Some(ReaderKind::MakeMkv);
        assert_eq!(PassReport::decode(&r.encode().unwrap()).unwrap(), r);
        for bytes in [None, Some(1)] {
            r.unreadable = vec![Unreadable { index: 0, bytes }];
            invalid(&r);
        }
        r.unreadable.clear();
        r.tried[1].end = PassEnd::PassDiscUnreadable;
        invalid(&r);
        r.end = PassEnd::PassDiscUnreadable;
        for bytes in [0, crate::api::MAX_OUTPUT_BYTES + 1] {
            r.unreadable = vec![Unreadable { index: 0, bytes: Some(bytes) }];
            invalid(&r);
        }
    }

    #[test]
    fn pass_progress_round_trips() {
        let n =
            Notice::PassProgress { job: "job-1".into(), run: 3, encoded_us: 61_500_000, read_bytes: None, total_bytes: None, reader_phase: None, reader: None };
        let f = encode_notice(&n).unwrap();
        let mut r = NoticeReader::default();
        r.feed(&f);
        assert_eq!(r.next_notice().unwrap(), Some(n));
    }

    /// The reader's phase is additive: a worker from before it sends none,
    /// a phase this build does not know keeps the notice, and a core from
    /// before it reads the rest of the notice.
    #[test]
    fn a_readers_phase_travels_as_its_code_beside_the_bytes() {
        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(tag = "notice", rename_all = "snake_case")]
        enum OlderNotice {
            PassProgress { job: String, run: u32, encoded_us: u64, read_bytes: Option<u64>, total_bytes: Option<u64> },
        }
        let notice = |reader_phase| Notice::PassProgress {
            job: "j".into(),
            run: 1,
            encoded_us: 0,
            read_bytes: Some(9),
            total_bytes: Some(12),
            reader_phase,
            reader: None,
        };
        for (phase, code) in [
            (ReaderPhase::Reading, "READER_READING"),
            (ReaderPhase::Finished, "READER_FINISHED"),
            (ReaderPhase::MenuImage, "READER_MENU_IMAGE"),
            (ReaderPhase::Checking, "READER_CHECKING"),
        ] {
            let json = serde_json::to_value(notice(Some(phase))).unwrap();
            assert_eq!(json["reader_phase"], code);
            let mut r = NoticeReader::default();
            r.feed(&encode_notice(&notice(Some(phase))).unwrap());
            assert_eq!(r.next_notice().unwrap(), Some(notice(Some(phase))));
            let older: OlderNotice = serde_json::from_value(json).unwrap();
            assert_eq!(older, OlderNotice::PassProgress { job: "j".into(), run: 1, encoded_us: 0, read_bytes: Some(9), total_bytes: Some(12) });
        }
        let said = |phase: &str| format!(r#"{{"notice":"pass_progress","job":"j","run":1,"encoded_us":0,"read_bytes":9,"total_bytes":12{phase}}}"#);
        assert_eq!(serde_json::from_str::<Notice>(&said("")).unwrap(), notice(None));
        assert_eq!(serde_json::from_str::<Notice>(&said(r#","reader_phase":"READER_LATER""#)).unwrap(), notice(Some(ReaderPhase::Unknown)));
    }

    /// Which reader a notice is of is additive too: a worker from before it
    /// sends none, and a reader this build does not know keeps the notice.
    #[test]
    fn a_reader_is_named_beside_its_progress() {
        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(tag = "notice", rename_all = "snake_case")]
        enum OlderNotice {
            PassProgress { read_bytes: Option<u64>, reader_phase: Option<ReaderPhase> },
        }
        let notice = |reader| Notice::PassProgress {
            job: "j".into(),
            run: 1,
            encoded_us: 0,
            read_bytes: Some(9),
            total_bytes: Some(12),
            reader_phase: Some(ReaderPhase::Reading),
            reader,
        };
        for (reader, code) in [(ReaderKind::DvdCss, "dvd_css"), (ReaderKind::FreeMkv, "free_mkv"), (ReaderKind::MakeMkv, "make_mkv")] {
            let json = serde_json::to_value(notice(Some(reader))).unwrap();
            assert_eq!(json["reader"], code);
            let mut r = NoticeReader::default();
            r.feed(&encode_notice(&notice(Some(reader))).unwrap());
            assert_eq!(r.next_notice().unwrap(), Some(notice(Some(reader))));
            let older: OlderNotice = serde_json::from_value(json).unwrap();
            assert_eq!(older, OlderNotice::PassProgress { read_bytes: Some(9), reader_phase: Some(ReaderPhase::Reading) });
        }
        let said = |reader: &str| {
            format!(r#"{{"notice":"pass_progress","job":"j","run":1,"encoded_us":0,"read_bytes":9,"total_bytes":12,"reader_phase":"READER_READING"{reader}}}"#)
        };
        assert!(serde_json::to_value(notice(None)).unwrap().get("reader").is_none());
        assert_eq!(serde_json::from_str::<Notice>(&said("")).unwrap(), notice(None));
        assert_eq!(serde_json::from_str::<Notice>(&said(r#","reader":"later_mkv""#)).unwrap(), notice(Some(ReaderKind::Unknown)));
    }

    #[test]
    fn notices_round_trip_in_pieces_and_are_checked() {
        let n = Notice::JobRefused { job: "job-2".into(), reason: JobRefusal::WorkerHoldsAnother, held: Some("job-1".into()) };
        let mut f = encode_notice(&n).unwrap().to_vec();
        f.extend_from_slice(&encode_notice(&Notice::JobRefused { job: "j3".into(), reason: JobRefusal::SourceSizeOutOfRange, held: None }).unwrap());
        let mut r = NoticeReader::default();
        let mut got = vec![];
        for b in &f {
            r.feed(&[*b]);
            while let Some(x) = r.next_notice().unwrap() {
                got.push(x);
            }
        }
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], n);
        assert_eq!(r.buffered(), 0);
        let json = serde_json::to_string(&n).unwrap();
        assert!(json.contains("\"JOB_WORKER_HOLDS_ANOTHER\""), "{json}");

        let mut r = NoticeReader::default();
        r.feed(&((MAX_NOTICE + 1) as u32).to_be_bytes());
        assert_eq!(r.next_notice().unwrap_err().kind(), ErrorKind::BodyTooLarge, "refused before the body arrives");
        let frame = |j: &str| {
            let mut v = (j.len() as u32).to_be_bytes().to_vec();
            v.extend_from_slice(j.as_bytes());
            v
        };
        let mut r = NoticeReader::default();
        r.feed(&frame(r#"{"notice":"job_refused","job":"../x","reason":"JOB_WORKER_HOLDS_ANOTHER"}"#));
        assert_eq!(r.next_notice().unwrap_err().kind(), ErrorKind::NoticeInvalid);
        assert!(encode_notice(&Notice::JobRefused { job: "j".into(), reason: JobRefusal::WorkerHoldsAnother, held: Some("a/b".into()) }).is_err());
        let mut r = NoticeReader::default();
        r.feed(&frame("{"));
        assert_eq!(r.next_notice().unwrap_err().kind(), ErrorKind::NoticeInvalid);
        // A newer worker's notice and reason decode.
        let mut r = NoticeReader::default();
        r.feed(&frame(r#"{"notice":"draining","until":5}"#));
        r.feed(&frame(r#"{"notice":"job_refused","job":"j","reason":"JOB_GPU_TOO_HOT"}"#));
        assert_eq!(r.next_notice().unwrap(), Some(Notice::Unknown));
        assert_eq!(r.next_notice().unwrap(), Some(Notice::JobRefused { job: "j".into(), reason: JobRefusal::Unknown, held: None }));
    }

    #[test]
    fn key_files_travel_and_older_peers_pass_them_by() {
        let file = crate::keys::KeyFile::new("k-1", b"synthetic key file");
        let p = Push::KeyFiles { files: vec![file.clone()] };
        let mut r = PushReader::default();
        r.feed(&encode_push(&p, b"").unwrap());
        assert_eq!(r.next_push().unwrap().unwrap().0, p);
        assert!(encode_push(&Push::KeyFiles { files: vec![file.clone(), file.clone()] }, b"").is_err());
        assert!(encode_push(&p, b"x").is_err());
        let n = Notice::KeyFilesHeld { ids: vec!["k-1".into()] };
        let mut r = NoticeReader::default();
        r.feed(&encode_notice(&n).unwrap());
        assert_eq!(r.next_notice().unwrap(), Some(n.clone()));
        assert!(encode_notice(&Notice::KeyFilesHeld { ids: vec!["a/b".into()] }).is_err());
        // Builds from before the key files decode both the way every build
        // decodes a message it does not know.
        #[derive(Deserialize, Debug, PartialEq)]
        #[serde(tag = "push", rename_all = "snake_case")]
        enum OlderPush {
            Recheck,
            #[serde(other)]
            Unknown,
        }
        #[derive(Deserialize, Debug, PartialEq)]
        #[serde(tag = "notice", rename_all = "snake_case")]
        enum OlderNotice {
            Ejected {
                request: String,
            },
            #[serde(other)]
            Unknown,
        }
        assert_eq!(serde_json::from_str::<OlderPush>(&serde_json::to_string(&p).unwrap()).unwrap(), OlderPush::Unknown);
        assert_eq!(serde_json::from_str::<OlderNotice>(&serde_json::to_string(&n).unwrap()).unwrap(), OlderNotice::Unknown);
    }

    #[test]
    fn a_makemkv_key_is_given_and_withdrawn_and_older_workers_pass_it_by() {
        let key = crate::keys::MakeMkvKey::parse("T-synthetic-fixture").unwrap();
        let given = Push::MakeMkvKey { key: Some(key) };
        let withdrawn = Push::MakeMkvKey { key: None };
        assert_eq!(serde_json::to_string(&given).unwrap(), r#"{"push":"make_mkv_key","key":"T-synthetic-fixture"}"#);
        assert_eq!(serde_json::to_string(&withdrawn).unwrap(), r#"{"push":"make_mkv_key"}"#);
        for p in [&given, &withdrawn] {
            let mut r = PushReader::default();
            r.feed(&encode_push(p, b"").unwrap());
            assert_eq!(&r.next_push().unwrap().unwrap().0, p);
            assert!(encode_push(p, b"x").is_err(), "no attachment");
        }
        // The key's text never shows in a push's Debug.
        assert!(!format!("{given:?}").contains("synthetic"));
        // A key out of bounds is refused, sent or received.
        for bad in [r#""T-synthetic fixture""#.to_string(), format!("\"{}\"", "T".repeat(crate::keys::MAX_MAKEMKV_KEY + 1))] {
            let p = Push::MakeMkvKey { key: Some(serde_json::from_str(&bad).unwrap()) };
            assert!(encode_push(&p, b"").is_err());
        }
        let json = br#"{"push":"make_mkv_key","key":"T-synthetic\"fixture"}"#;
        let mut raw = (json.len() as u32).to_be_bytes().to_vec();
        raw.extend_from_slice(json);
        raw.extend_from_slice(&0u32.to_be_bytes());
        let mut r = PushReader::default();
        r.feed(&raw);
        let (received, attachment) = r.next_push().unwrap().unwrap();
        assert_eq!(validate_push(&received, &attachment).unwrap_err().kind(), ErrorKind::PushMalformed);
        // A build from before the key decodes it as a push it does not know.
        #[derive(Deserialize, Debug, PartialEq)]
        #[serde(tag = "push", rename_all = "snake_case")]
        enum OlderPush {
            Recheck,
            #[serde(other)]
            Unknown,
        }
        assert_eq!(serde_json::from_str::<OlderPush>(&serde_json::to_string(&given).unwrap()).unwrap(), OlderPush::Unknown);
    }

    #[test]
    fn trials_travel_and_their_ends_are_checked() {
        use scryer_transcode_command::trial::TRIAL_LOG_KEEP;
        use scryer_transcode_command::{TrialEnd, TrialSpec};
        let p = Push::Trial { trial: "trial-1".into(), spec: TrialSpec { video_arguments: vec!["-c:v".into(), "libsvtav1".into()], audio_arguments: vec![] } };
        let mut r = PushReader::default();
        r.feed(&encode_push(&p, b"").unwrap());
        assert_eq!(r.next_push().unwrap().unwrap().0, p);
        // An older worker reads it as a push it does not know.
        let json = serde_json::to_value(&p).unwrap();
        assert_eq!(json["push"], "trial");
        let cancel = Push::CancelTrial { trial: "trial-1".into() };
        let mut r = PushReader::default();
        r.feed(&encode_push(&cancel, b"").unwrap());
        assert_eq!(r.next_push().unwrap().unwrap().0, cancel);
        assert_eq!(serde_json::to_value(&cancel).unwrap()["push"], "cancel_trial");

        let ended = |end: TrialEnd| Notice::TrialEnded { trial: "trial-1".into(), end };
        let failed = |log_tail: &str| ended(TrialEnd::Failed { exit_code: Some(1), log_tail: log_tail.into() });
        for n in [
            ended(TrialEnd::Passed { frames: Some(48), out_time_us: Some(2_000_000) }),
            failed("[error] one\n[error] two\n"),
            failed(&"x".repeat(TRIAL_LOG_KEEP)),
            ended(TrialEnd::Refused { code: TRIAL_WORKER_BUSY.into(), detail: "busy".into(), argument: None, accepted: None }),
            ended(TrialEnd::Refused { code: TRIAL_CANCELLED.into(), detail: "stopped".into(), argument: None, accepted: None }),
        ] {
            let mut r = NoticeReader::default();
            r.feed(&encode_notice(&n).unwrap());
            assert_eq!(r.next_notice().unwrap(), Some(n));
        }
        for n in [
            Notice::TrialEnded { trial: "../t".into(), end: TrialEnd::Unknown },
            failed("[error] \u{1b}[31mred\n"),
            failed(&"x".repeat(TRIAL_LOG_KEEP + 1)),
            ended(TrialEnd::Refused { code: "not a code".into(), detail: String::new(), argument: None, accepted: None }),
            ended(TrialEnd::Refused { code: "GUARD_X".into(), detail: "two\nlines".into(), argument: None, accepted: None }),
        ] {
            assert_eq!(encode_notice(&n).unwrap_err().kind(), ErrorKind::NoticeInvalid, "{n:?}");
        }
    }

    #[test]
    fn crc_queries_are_checked() {
        assert_eq!(CrcQuery { runs: vec![(0, 4), (9, 11)] }.count(11), Some(6));
        assert_eq!(CrcQuery { runs: vec![(0, 4), (9, 12)] }.count(11), None);
        assert_eq!(CrcQuery { runs: vec![(4, 4)] }.count(11), None);
        assert_eq!(CrcQuery { runs: vec![(5, 6), (0, 1)] }.count(11), None);
        assert_eq!(CrcQuery { runs: vec![(0, 4), (4, 6)] }.count(11), None, "adjacent runs are one run");
    }

    fn report(detail: &str) -> PassReport {
        PassReport {
            end: PassEnd::PassFfmpegFailed,
            reader: None,
            tried: vec![],
            read_cause: None,
            navigation_fault: None,
            unreadable: vec![],
            detail: detail.into(),
            exit_code: Some(1),
            wall_ms: 1,
            peak_scratch_bytes: 0,
            cache: CacheFacts::default(),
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

    /// The number of the last status that may show the run travels in the
    /// report; without one, every numbered status is a later one.
    #[test]
    fn the_last_status_of_a_run_travels_in_the_report() {
        use crate::checkin::StatusSeq;
        let mut r = report("");
        r.last_status = StatusSeq(7);
        let sent = r.encode().unwrap();
        assert_eq!(PassReport::decode(&sent).unwrap(), r);
        let mut wire: serde_json::Value = serde_json::from_slice(&sent).unwrap();
        assert_eq!(wire["last_status"], 7);
        wire.as_object_mut().unwrap().remove("last_status");
        let older = PassReport::decode(&serde_json::to_vec(&wire).unwrap()).unwrap();
        assert!(older.last_status < StatusSeq::default().next());
    }

    /// What failed in a navigation read travels in its own field; a report
    /// without one is what it was, and one out of its bounds is refused.
    #[test]
    fn a_navigation_fault_travels_in_the_report() {
        use crate::navigation_fault::{NavigationFault, NavigationFaultKind};
        let mut r = report("");
        assert!(serde_json::to_value(&r).unwrap().get("navigation_fault").is_none());
        for &kind in NavigationFaultKind::ALL {
            r.navigation_fault = Some(NavigationFault::new(kind).naming("VIDEO_TS/VIDEO_TS.IFO"));
            let sent = r.encode().unwrap();
            let json: serde_json::Value = serde_json::from_slice(&sent).unwrap();
            assert_eq!(json["navigation_fault"], serde_json::json!({"kind": kind.code(), "file": "VIDEO_TS/VIDEO_TS.IFO"}));
            assert_eq!(PassReport::decode(&sent).unwrap(), r);
        }
        r.navigation_fault.as_mut().unwrap().file = Some("a\nb".into());
        assert_eq!(r.encode().unwrap_err().kind(), ErrorKind::TextUnprintable);
    }

    /// Why a disc's menu clips did not come travels as its code; a report
    /// without it is what it was, and an unknown code is kept.
    #[test]
    fn the_reason_menu_clips_did_not_come_travels_as_its_code() {
        use crate::menu_clips::{MenuClipsFault, MenuClipsReason};
        let mut r = report("");
        assert!(serde_json::to_value(&r).unwrap().get("menu_clips").is_none());
        for &fault in MenuClipsFault::ALL {
            (r.end, r.menu_clips) = (fault.end(), Some(MenuClipsReason::Known(fault)));
            let body = r.encode().unwrap();
            assert_eq!(serde_json::from_slice::<serde_json::Value>(&body).unwrap()["menu_clips"], fault.code());
            assert_eq!(PassReport::decode(&body).unwrap(), r);
        }
        r.menu_clips = Some(MenuClipsReason::Unknown("MENU_CLIPS_NEWER".into()));
        assert_eq!(PassReport::decode(&r.encode().unwrap()).unwrap(), r);
        r.menu_clips = Some(MenuClipsReason::Unknown("not a code".into()));
        assert_eq!(r.validate().unwrap_err().kind(), ErrorKind::ReportInvalid);
        (r.end, r.menu_clips) = (PassEnd::PassDone, Some(MenuClipsReason::Known(MenuClipsFault::TimedOut)));
        assert_eq!(r.validate().unwrap_err().kind(), ErrorKind::ReportInvalid);
    }

    /// The menu's language travels with the passes that draw one and with no
    /// other; absent it is none, and an older worker passes it by.
    #[test]
    fn the_wanted_menu_language_travels_with_the_passes_that_draw_a_menu() {
        use crate::menu_pages::DiscLanguage;
        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(tag = "push", rename_all = "snake_case")]
        enum OlderPush {
            Pass { run: u32 },
        }
        let pass = |kind: &str, menu_language| Push::Pass {
            title: None,
            job: "j".into(),
            run: 1,
            spec: Box::new(serde_json::from_str(kind).unwrap()),
            keep_from: None,
            mapped: None,
            resume: None,
            menu_language,
            early_previews: false,
        };
        let there = |push: &Push| {
            let mut r = PushReader::default();
            r.feed(&encode_push(push, &[]).unwrap());
            r.next_push().unwrap().unwrap().0
        };
        let swedish = DiscLanguage::new("SV");
        assert!(swedish.is_some());
        let clips = r#"{"kind":"disc_menu_clips"}"#;
        let read = r#"{"kind":"disc_read","disc_read":{"readers":["free_mkv"],"files":[{"path":"BDMV/STREAM/00001.m2ts","length":5}]}}"#;
        let titles = r#"{"kind":"disc_title_read","title_read":{"titles":[{"source":{"kind":"clip","number":23},"clips":[23],"max_bytes":5}]}}"#;
        for kind in [clips, read, titles] {
            for language in [swedish, None] {
                assert_eq!(there(&pass(kind, language)), pass(kind, language));
            }
        }
        let json = serde_json::to_value(pass(clips, swedish)).unwrap();
        assert_eq!(json["menu_language"], "sv");
        assert_eq!(serde_json::from_value::<OlderPush>(json).unwrap(), OlderPush::Pass { run: 1 });
        assert!(serde_json::to_value(pass(clips, None)).unwrap().get("menu_language").is_none());
        for kind in [r#"{"kind":"disc_navigation"}"#, r#"{"kind":"disc_title_scan"}"#] {
            assert_eq!(encode_push(&pass(kind, swedish), &[]).unwrap_err().kind(), ErrorKind::PushMalformed);
        }
    }

    /// Early previews are asked for with a menu fetch and with no other pass;
    /// not asked for they are not named, and an older worker passes it by.
    #[test]
    fn early_previews_are_asked_for_with_a_menu_fetch_alone() {
        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(tag = "push", rename_all = "snake_case")]
        enum OlderPush {
            Pass { run: u32 },
        }
        let pass = |kind: &str, early_previews| Push::Pass {
            title: None,
            job: "j".into(),
            run: 1,
            spec: Box::new(serde_json::from_str(kind).unwrap()),
            keep_from: None,
            mapped: None,
            resume: None,
            menu_language: None,
            early_previews,
        };
        let fetch = r#"{"kind":"disc_menu_clips"}"#;
        for asked in [true, false] {
            let push = pass(fetch, asked);
            let mut r = PushReader::default();
            r.feed(&encode_push(&push, &[]).unwrap());
            assert_eq!(r.next_push().unwrap().unwrap().0, push);
            let json = serde_json::to_value(&push).unwrap();
            assert_eq!(json.get("early_previews"), asked.then_some(&serde_json::Value::Bool(true)));
            assert_eq!(serde_json::from_value::<OlderPush>(json).unwrap(), OlderPush::Pass { run: 1 });
        }
        for kind in [r#"{"kind":"disc_navigation"}"#, r#"{"kind":"disc_title_scan"}"#] {
            assert_eq!(encode_push(&pass(kind, true), &[]).unwrap_err().kind(), ErrorKind::PushMalformed);
        }
    }

    /// What came of early previews travels beside any end, with a code of a
    /// newer worker kept as it was sent.
    #[test]
    fn what_came_of_early_previews_travels_in_the_report() {
        use crate::early_previews::{EarlyPreviewFault, EarlyPreviewsReport, EarlyPreviewsState, MAX_PREVIEWS, MissingPreview};
        let mut r = report("");
        assert!(serde_json::to_value(&r).unwrap().get("early_previews").is_none());
        let newer = EarlyPreviewFault::Unknown("EARLY_PREVIEW_LATER".into());
        for fault in EarlyPreviewFault::ALL.iter().chain([&newer]) {
            let missing = vec![MissingPreview { title: 4, part: Some(1), sample: 0, fault: fault.clone() }];
            for previews in [EarlyPreviewsReport::failed(fault.clone()), EarlyPreviewsReport::of(5, 1, missing, None)] {
                for end in [PassEnd::PassDone, PassEnd::PassCancelled, PassEnd::PassReaderFailed] {
                    (r.end, r.early_previews) = (end, Some(previews.clone()));
                    let body = r.encode().unwrap();
                    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!((&json["early_previews"]["state"], &json["early_previews"]["cause"]), (&previews.state.code().into(), &fault.code().into()));
                    assert_eq!(PassReport::decode(&body).unwrap(), r);
                }
            }
        }
        let good = EarlyPreviewsReport::of(6, 1, vec![], None);
        let later = EarlyPreviewsReport { state: EarlyPreviewsState::Unknown("EARLY_PREVIEWS_LATER".into()), ..good.clone() };
        r.early_previews = Some(later);
        assert_eq!(PassReport::decode(&r.encode().unwrap()).unwrap(), r);
        for wrong in [
            EarlyPreviewsReport { sent: 0, ..good.clone() },
            EarlyPreviewsReport { sent: MAX_PREVIEWS as u32 + 1, ..good.clone() },
            EarlyPreviewsReport { cause: Some(EarlyPreviewFault::Stopped), ..good.clone() },
            EarlyPreviewsReport { state: EarlyPreviewsState::Unknown("not a code".into()), ..good.clone() },
        ] {
            r.early_previews = Some(wrong);
            assert_eq!(r.validate().unwrap_err().kind(), ErrorKind::ReportInvalid);
        }
    }

    /// The state of a disc's drawn menu travels as its code beside any end.
    /// Its pages leave a pass that brought no clips done; its failure does not.
    #[test]
    fn the_state_of_menu_pages_travels_as_its_code() {
        use crate::menu_clips::{MenuClipsFault, MenuClipsReason};
        use crate::menu_pages::MenuPagesState;
        let mut r = report("");
        r.end = PassEnd::PassDone;
        assert!(serde_json::to_value(&r).unwrap().get("menu_pages").is_none());
        let newer = MenuPagesState::Unknown("MENU_PAGES_LATER".into());
        for state in MenuPagesState::ALL.iter().chain([&newer]) {
            (r.menu_pages, r.menu_clips) = (Some(state.clone()), None);
            let body = r.encode().unwrap();
            assert_eq!(serde_json::from_slice::<serde_json::Value>(&body).unwrap()["menu_pages"], state.code());
            assert_eq!(PassReport::decode(&body).unwrap(), r);
            r.menu_clips = Some(MenuClipsReason::Known(MenuClipsFault::NoMenu));
            assert_eq!(r.validate().is_ok(), state.has_pages(), "{state:?}");
        }
        (r.menu_pages, r.menu_clips) = (Some(MenuPagesState::Unknown("not a code".into())), None);
        assert_eq!(r.validate().unwrap_err().kind(), ErrorKind::ReportInvalid);
    }

    /// Sending the menu's files first is asked for in `resume`: absent it is
    /// false, and a worker from before it still reads the rest.
    #[test]
    fn sending_the_menu_first_travels_and_older_peers_pass_it_by() {
        use crate::chunks::Resume;
        #[derive(Debug, PartialEq, Deserialize)]
        struct OlderResume {
            keep_secs: u32,
        }
        let asked = Resume { keep_secs: 60, menu_first: true, hold: false, size_later: false };
        let json = serde_json::to_value(asked).unwrap();
        assert_eq!(json, serde_json::json!({"keep_secs": 60, "menu_first": true}));
        assert_eq!(serde_json::from_value::<OlderResume>(json.clone()).unwrap(), OlderResume { keep_secs: 60 });
        assert_eq!(serde_json::from_value::<Resume>(json).unwrap(), asked);
        assert!(!serde_json::from_value::<Resume>(serde_json::json!({"keep_secs": 60})).unwrap().menu_first);
        let held = Resume { keep_secs: 60, menu_first: false, hold: true, size_later: false };
        let json = serde_json::to_value(held).unwrap();
        assert_eq!(json, serde_json::json!({"keep_secs": 60, "hold": true}));
        assert_eq!(serde_json::from_value::<OlderResume>(json.clone()).unwrap(), OlderResume { keep_secs: 60 });
        assert_eq!(serde_json::from_value::<Resume>(json).unwrap(), held);
        let later = Resume { keep_secs: 60, menu_first: false, hold: false, size_later: true };
        let json = serde_json::to_value(later).unwrap();
        assert_eq!(json, serde_json::json!({"keep_secs": 60, "size_later": true}));
        assert_eq!(serde_json::from_value::<OlderResume>(json.clone()).unwrap(), OlderResume { keep_secs: 60 });
        assert_eq!(serde_json::from_value::<Resume>(json).unwrap(), later);
        let spec = |v| serde_json::from_value::<PassSpec>(v).unwrap();
        let read = serde_json::json!({"readers": ["make_mkv"], "files": [{"path": "a", "length": 3}]});
        assert!(asked.valid_for(&spec(serde_json::json!({"kind": "disc_read", "tracks": [], "disc_read": read}))));
        assert!(!asked.valid_for(&spec(serde_json::json!({"kind": "disc_menu_clips", "tracks": []}))));
    }

    /// `resume` and `release_reads` travel, a pass without them is byte for
    /// byte what it was, and a worker from before them reads the pass and
    /// passes the release by.
    #[test]
    fn resumed_reads_travel_and_older_workers_pass_them_by() {
        use crate::chunks::{MAX_KEEP_SECS, ReadId, Resume};
        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(tag = "push", rename_all = "snake_case")]
        enum OlderPush {
            Pass {
                run: u32,
            },
            #[serde(other)]
            Unknown,
        }
        let read = serde_json::json!({"readers": ["make_mkv"], "files": [{"path": "a", "length": 3}]});
        let spec: PassSpec = serde_json::from_value(serde_json::json!({"kind": "disc_read", "tracks": [], "disc_read": read})).unwrap();
        let pass = |resume| Push::Pass {
            title: None,
            job: "j".into(),
            run: 2,
            spec: Box::new(spec.clone()),
            keep_from: None,
            mapped: None,
            resume,
            menu_language: None,
            early_previews: false,
        };
        let plain = serde_json::to_value(pass(None)).unwrap();
        assert!(plain.get("resume").is_none());
        assert_eq!(serde_json::from_value::<Push>(plain.clone()).unwrap(), pass(None));
        let resumed = serde_json::to_value(pass(Some(Resume { keep_secs: 60, menu_first: false, hold: false, size_later: false }))).unwrap();
        assert_eq!(resumed["resume"], serde_json::json!({"keep_secs": 60}));
        assert_eq!(
            serde_json::from_value::<Push>(resumed.clone()).unwrap(),
            pass(Some(Resume { keep_secs: 60, menu_first: false, hold: false, size_later: false }))
        );
        assert_eq!(serde_json::from_value::<OlderPush>(resumed).unwrap(), OlderPush::Pass { run: 2 });
        for keep_secs in [0, MAX_KEEP_SECS + 1] {
            assert_eq!(
                encode_push(&pass(Some(Resume { keep_secs, menu_first: false, hold: false, size_later: false })), &[]).unwrap_err().kind(),
                ErrorKind::PushMalformed
            );
        }

        let id = ReadId::of(&[1; 32], &spec).unwrap();
        let release = Push::ReleaseReads { reads: vec![id] };
        let json = serde_json::to_value(&release).unwrap();
        assert_eq!(json, serde_json::json!({"push": "release_reads", "reads": [id.to_string()]}));
        assert_eq!(serde_json::from_value::<OlderPush>(json.clone()).unwrap(), OlderPush::Unknown);
        assert_eq!(serde_json::from_value::<Push>(json).unwrap(), release);
        for count in [0, crate::chunks::MAX_RELEASED_READS + 1] {
            assert!(encode_push(&Push::ReleaseReads { reads: vec![id; count] }, &[]).is_err());
        }
    }

    /// A pass served from kept files names their reader with no attempt; a
    /// report without `kept` still may not.
    #[test]
    fn a_report_of_kept_files_names_their_reader() {
        let mut r = report("");
        r.end = PassEnd::PassDone;
        r.reader = Some(ReaderKind::MakeMkv);
        assert!(r.validate().is_err());
        r.kept = Some(crate::chunks::KeptUse { files: 2, damaged: 0, chunks_sent: 1, chunks_held: 5 });
        assert_eq!(PassReport::decode(&r.encode().unwrap()).unwrap(), r);
        r.tried = vec![ReaderAttempt::new(ReaderKind::FreeMkv, PassEnd::PassDone)];
        assert!(r.validate().is_err(), "a reader that ran is the one named");
        assert!(serde_json::to_value(report("")).unwrap().get("kept").is_none());
    }

    /// What a report says of the files accepted, on the wire, to and from an
    /// end that does not know of it.
    #[test]
    fn a_report_of_accepted_files_is_additive() {
        use crate::chunks::{AcceptedFile, FileDamage};
        let good = AcceptedFile {
            index: 0,
            blake3: [7; 32],
            reader: ReaderKind::FreeMkv,
            unreadable: None,
            hashes_unverified: false,
            provisional: false,
            reads_disagree: false,
        };
        let bad = |index, bytes| AcceptedFile { index, unreadable: Some(FileDamage { bytes }), ..good };
        let mut r = report("");
        r.end = PassEnd::PassUploadFailed;
        r.accepted = vec![good, bad(1, Some(4096)), AcceptedFile { hashes_unverified: true, provisional: true, ..bad(2, None) }];
        assert_eq!(PassReport::decode(&r.encode().unwrap()).unwrap(), r);
        let hash = vec![7; 32];
        let mut json = serde_json::to_value(&r).unwrap();
        assert_eq!(
            json["accepted"],
            serde_json::json!([
                {"index": 0, "blake3": hash, "reader": "free_mkv"},
                {"index": 1, "blake3": hash, "reader": "free_mkv", "unreadable": {"bytes": 4096}},
                {"index": 2, "blake3": hash, "reader": "free_mkv", "unreadable": {"bytes": null}, "hashes_unverified": true, "provisional": true},
            ])
        );
        // A newer worker's reader and fields are no reason to refuse it.
        json["accepted"][0]["reader"] = "a_newer_reader".into();
        json["accepted"][0]["a_newer_field"] = 1.into();
        let newer = PassReport::decode(&serde_json::to_vec(&json).unwrap()).unwrap();
        assert_eq!(newer.accepted[0], AcceptedFile { reader: ReaderKind::Unknown, ..good });
        // An older worker sends none, and a pass without any names none. An
        // older core reads past it as this one does past a field it lacks.
        assert!(serde_json::to_value(report("")).unwrap().get("accepted").is_none());
        json["a_field_this_core_lacks"] = json["accepted"].take();
        json.as_object_mut().unwrap().remove("accepted");
        assert!(PassReport::decode(&serde_json::to_vec(&json).unwrap()).unwrap().accepted.is_empty());
        for wrong in [vec![good, good], vec![bad(1, Some(0))], vec![AcceptedFile { index: scryer_transcode_command::MAX_DISC_FILES as u32, ..good }]] {
            r.accepted = wrong;
            assert!(r.encode().is_err());
        }
        // The largest fits.
        let largest = AcceptedFile {
            blake3: [255; 32],
            hashes_unverified: true,
            provisional: true,
            reads_disagree: true,
            ..bad(99_999, Some(crate::api::MAX_OUTPUT_BYTES))
        };
        r.accepted = (0..scryer_transcode_command::MAX_DISC_FILES as u32).map(|index| AcceptedFile { index, ..largest }).collect();
        assert!(r.encode().unwrap().len() < MAX_REPORT - (1 << 20));
    }

    fn scryer_ffmpeg() -> crate::checkin::Ffmpeg {
        crate::checkin::Ffmpeg {
            found: true,
            version: Some("ffmpeg version n8.1-scryer.2 Copyright (c) 2000-2026 the FFmpeg developers".into()),
            release: Some(crate::checkin::FfmpegRelease { major: 8, minor: 1 }),
            fork: Some(crate::checkin::ForkLevel(2)),
            ..crate::checkin::Ffmpeg::missing(crate::checkin::FfmpegSource::Bundled)
        }
    }

    /// The command and the ffmpeg identity travel whole within the bounds,
    /// and are left out when ffmpeg did not start.
    #[test]
    fn reports_carry_what_ffmpeg_ran() {
        let shown: Vec<String> =
            ["-nostdin", "-i", "<source>", "-c:v", "libx265", "-x265-params", "aq-mode=3:deblock=-1,-1", "pipe:1"].map(String::from).into();
        let mut r = report("");
        r.end = PassEnd::PassDone;
        r.ran = Some(Ran::new(&shown, FfmpegIdentity::of(&scryer_ffmpeg())));
        let b = r.encode().unwrap();
        let json = String::from_utf8_lossy(&b).into_owned();
        assert!(
            json.contains(r#""ffmpeg":{"version":"ffmpeg version n8.1-scryer.2 Copyright (c) 2000-2026 the FFmpeg developers","release":{"major":8,"minor":1},"fork":2,"source":"bundled"}"#),
            "{json}"
        );
        assert!(!json.contains("\"cut\""), "{json}");
        let back = PassReport::decode(&b).unwrap();
        assert_eq!(back, r);
        assert_eq!(back.ran.unwrap().argv, shown);

        // Another build: no fork level, no release.
        let other = crate::checkin::Ffmpeg {
            version: Some("ffmpeg version N-1234-gabcdef".into()),
            release: None,
            fork: None,
            ..crate::checkin::Ffmpeg::missing(crate::checkin::FfmpegSource::Path)
        };
        r.ran = Some(Ran::new(&shown, FfmpegIdentity::of(&other)));
        let json = String::from_utf8(r.encode().unwrap()).unwrap();
        assert!(json.contains(r#""ffmpeg":{"version":"ffmpeg version N-1234-gabcdef","source":"path"}"#), "{json}");

        r.ran = None;
        assert!(!String::from_utf8(r.encode().unwrap()).unwrap().contains("ran"));
        // An older worker's report has none.
        let older = String::from_utf8(report("").encode().unwrap()).unwrap();
        assert_eq!(PassReport::decode(older.as_bytes()).unwrap().ran, None);
    }

    /// Arguments are scrubbed and cut to the bounds on send, and refused
    /// past them on arrival; the largest list still fits a report.
    #[test]
    fn what_ffmpeg_ran_is_scrubbed_and_bounded() {
        let ffmpeg = crate::checkin::Ffmpeg { version: Some(format!("ffmpeg\u{202E}{}", "v".repeat(400))), ..scryer_ffmpeg() };
        let ran = Ran::new(&["-metadata".into(), "title=a\u{202E}b".into()], FfmpegIdentity::of(&ffmpeg));
        assert_eq!(ran.argv, ["-metadata", "title=a\u{FFFD}b"]);
        assert!(!ran.cut);
        let v = ran.ffmpeg.version.as_deref().unwrap();
        assert!(v.len() <= crate::checkin::MAX_TEXT && v.starts_with("ffmpeg\u{FFFD}v"), "{v}");

        // One long argument keeps its first bytes.
        let ran = Ran::new(&["-segment_times".into(), "1".repeat(MAX_RAN_ARG + 5)], FfmpegIdentity::of(&ffmpeg));
        assert!(ran.cut);
        assert_eq!(ran.argv[1].len(), MAX_RAN_ARG);
        // Too many arguments, or too many bytes: the list ends early.
        let many = vec!["-y".to_string(); MAX_RAN_ARGS + 1];
        let ran = Ran::new(&many, FfmpegIdentity::of(&ffmpeg));
        assert!(ran.cut && ran.argv.len() == MAX_RAN_ARGS);
        let big = vec!["x".repeat(MAX_RAN_ARG); 5];
        let ran = Ran::new(&big, FfmpegIdentity::of(&ffmpeg));
        assert!(ran.cut && ran.argv.len() == MAX_RAN_ARGV_BYTES / MAX_RAN_ARG);

        // The worst case: every byte escaped, the longest detail beside it.
        let quotes = vec!["\"\\".repeat(MAX_RAN_ARG / 2); 8];
        let mut r = report(&"\"".repeat(MAX_DETAIL));
        r.ran = Some(Ran::new(&quotes, FfmpegIdentity::of(&ffmpeg)));
        assert_eq!(r.ran.as_ref().unwrap().argv.iter().map(String::len).sum::<usize>(), MAX_RAN_ARGV_BYTES);
        assert!(PassReport::decode(&r.encode().unwrap()).is_ok());
        let mut r = report("");
        r.ran = Some(Ran::new(&vec!["\"".to_string(); MAX_RAN_ARGS], FfmpegIdentity::of(&ffmpeg)));
        assert!(PassReport::decode(&r.encode().unwrap()).is_ok());

        // Past the bounds, or unclean, on arrival.
        let ok = Ran::new(&["-y".into()], FfmpegIdentity::of(&scryer_ffmpeg()));
        let bad = [
            Ran { argv: vec!["-y".into(); MAX_RAN_ARGS + 1], ..ok.clone() },
            Ran { argv: vec!["x".repeat(MAX_RAN_ARG + 1)], ..ok.clone() },
            Ran { argv: vec!["x".repeat(MAX_RAN_ARG); 5], ..ok.clone() },
            Ran { ffmpeg: FfmpegIdentity { version: Some("v".repeat(crate::checkin::MAX_TEXT + 1)), ..ok.ffmpeg.clone() }, ..ok.clone() },
        ];
        for (i, ran) in bad.into_iter().enumerate() {
            let mut r = report("");
            r.ran = Some(ran);
            assert_eq!(PassReport::decode(&serde_json::to_vec(&r).unwrap()).unwrap_err().kind(), ErrorKind::ReportInvalid, "case {i}");
        }
        for ran in [
            Ran { argv: vec!["a\u{1b}[31m".into()], ..ok.clone() },
            Ran { ffmpeg: FfmpegIdentity { version: Some("a\u{202E}".into()), ..ok.ffmpeg.clone() }, ..ok.clone() },
        ] {
            let mut r = report("");
            r.ran = Some(ran);
            assert_eq!(PassReport::decode(&serde_json::to_vec(&r).unwrap()).unwrap_err().kind(), ErrorKind::TextUnprintable);
        }
    }

    /// The filter a guard refusal names travels as a plain name, is checked
    /// on arrival, and is left out when there is none.
    #[test]
    fn reports_carry_the_missing_filter() {
        let mut r = report("");
        r.end = PassEnd::PassRefused;
        r.guard = Some(guard::FILTER.into());
        r.guard_filter = Some("scale_cuda".into());
        let b = r.encode().unwrap();
        assert!(String::from_utf8_lossy(&b).contains(r#""guard_filter":"scale_cuda""#));
        assert_eq!(PassReport::decode(&b).unwrap(), r);
        for bad in ["", "scale=cuda", "a b", &"x".repeat(crate::checkin::MAX_NAME + 1)] {
            r.guard_filter = Some(bad.into());
            assert_eq!(PassReport::decode(&serde_json::to_vec(&r).unwrap()).unwrap_err().kind(), ErrorKind::ReportInvalid, "{bad:?}");
        }
        r.guard_filter = None;
        assert!(!String::from_utf8(r.encode().unwrap()).unwrap().contains("guard_filter"));
    }

    /// The source mode and its code travel and are checked like the guard
    /// code; a newer worker's mode decodes as unknown; an older worker's
    /// report has none.
    #[test]
    fn reports_carry_the_source_mode() {
        let mut r = report("");
        r.source = Some(SourceUse { mode: SourceMode::Link, fallback: Some(crate::mapped::codes::SIZE_DIFFERS.into()) });
        let b = r.encode().unwrap();
        let json = String::from_utf8_lossy(&b).into_owned();
        assert!(json.contains(r#""source":{"mode":"link","fallback":"MAPPED_SIZE_DIFFERS"}"#), "{json}");
        assert_eq!(PassReport::decode(&b).unwrap(), r);
        r.source = Some(SourceUse { mode: SourceMode::Mapped, fallback: None });
        assert!(String::from_utf8(r.encode().unwrap()).unwrap().contains(r#""source":{"mode":"mapped"}"#));
        r.source = Some(SourceUse { mode: SourceMode::Mapped, fallback: Some("mapped read".into()) });
        assert_eq!(PassReport::decode(&serde_json::to_vec(&r).unwrap()).unwrap_err().kind(), ErrorKind::ReportInvalid);
        let newer =
            String::from_utf8(report("").encode().unwrap()).unwrap().replacen('{', r#"{"source":{"mode":"remote_cache","fallback":"MAPPED_NEW","x":1},"#, 1);
        assert_eq!(PassReport::decode(newer.as_bytes()).unwrap().source, Some(SourceUse { mode: SourceMode::Unknown, fallback: Some("MAPPED_NEW".into()) }));
        r.source = None;
        assert!(!String::from_utf8(r.encode().unwrap()).unwrap().contains("source"));
    }

    /// ffmpeg's progress lines and escape codes are cleaned before sending;
    /// a report that still holds them, or is past its bounds, is refused.
    #[test]
    fn reports_are_scrubbed_on_send_and_bounded_on_arrival() {
        let mut r = report("frame=1\rframe=2\r\n\x1b[31merror\x1b[0m\nlast\u{202E}");
        assert_eq!(PassReport::decode(&serde_json::to_vec(&r).unwrap()).unwrap_err().kind(), ErrorKind::TextUnprintable);
        r.scrub();
        assert_eq!(r.detail, "frame=1\nframe=2\n\u{FFFD}[31merror\u{FFFD}[0m\nlast\u{FFFD}");
        assert_eq!(PassReport::decode(&r.encode().unwrap()).unwrap(), r);

        let mut long = report(&format!("{}\n{}", "a".repeat(MAX_DETAIL), "b\\\"".repeat(MAX_DETAIL / 4)));
        assert_eq!(PassReport::decode(&serde_json::to_vec(&long).unwrap()).unwrap_err().kind(), ErrorKind::ReportInvalid);
        long.scrub();
        assert!(long.detail.len() <= MAX_DETAIL && long.detail.starts_with('b'), "the tail is kept from a line start");
        assert!(PassReport::decode(&long.encode().unwrap()).is_ok());

        let mut g = report("");
        g.guard = Some("GUARD_option".into());
        assert_eq!(PassReport::decode(&serde_json::to_vec(&g).unwrap()).unwrap_err().kind(), ErrorKind::ReportInvalid);
        g.guard = Some(guard::FORMAT.into());
        g.problems = vec![crate::checkin::Problem::new(crate::checkin::ProblemCode::FfmpegMissing); crate::checkin::MAX_PROBLEMS + 1];
        assert_eq!(PassReport::decode(&serde_json::to_vec(&g).unwrap()).unwrap_err().kind(), ErrorKind::ReportInvalid);
        assert_eq!(PassReport::decode(&vec![b' '; MAX_REPORT + 1]).unwrap_err().kind(), ErrorKind::BodyTooLarge);
    }

    #[test]
    fn finishes_are_bounded() {
        let ok = UploadFinish { size: 9, crc: 1, blake3: None };
        assert_eq!(UploadFinish::decode(&serde_json::to_vec(&ok).unwrap()).unwrap(), ok);
        let big = UploadFinish { size: crate::api::MAX_OUTPUT_BYTES + 1, crc: 1, blake3: None };
        assert_eq!(UploadFinish::decode(&serde_json::to_vec(&big).unwrap()).unwrap_err().kind(), ErrorKind::UploadQuota);
        assert_eq!(UploadFinish::decode(b"{").unwrap_err().kind(), ErrorKind::ReportInvalid);
    }

    #[test]
    fn pass_end_codes_are_stable() {
        assert_eq!(serde_json::to_string(&PassEnd::PassStalled).unwrap(), "\"PASS_STALLED\"");
        for (e, code) in [
            (PassEnd::PassSourceFailed, "PASS_SOURCE_FAILED"),
            (PassEnd::PassScratchLow, "PASS_SCRATCH_LOW"),
            (PassEnd::PassCancelled, "PASS_CANCELLED"),
            (PassEnd::PassWorkerPanicked, "PASS_WORKER_PANICKED"),
            (PassEnd::PassStopTimedOut, "PASS_STOP_TIMED_OUT"),
            (PassEnd::PassReaderDriveUnresolved, "PASS_READER_DRIVE_UNRESOLVED"),
        ] {
            assert_eq!(serde_json::to_string(&e).unwrap(), format!("\"{code}\""));
        }
        for e in PassEnd::ALL.iter().filter(|e| **e != PassEnd::Unknown) {
            assert_eq!(serde_json::to_string(e).unwrap(), format!("\"{}\"", e.code()), "code() is the wire form");
        }
        let p: Push = serde_json::from_str(r#"{"push":"release_parked","job":"j1"}"#).unwrap();
        assert_eq!(p, Push::ReleaseParked { job: "j1".into() });
    }

    #[test]
    fn eject_refusal_codes_are_stable_and_distinct() {
        let released = [
            (EjectRefusal::Disabled, "OPTICAL_DISABLED"),
            (EjectRefusal::DriveNotFound, "OPTICAL_DRIVE_NOT_FOUND"),
            (EjectRefusal::DriveBusy, "OPTICAL_DRIVE_BUSY"),
            (EjectRefusal::DrivePermissionDenied, "OPTICAL_DRIVE_PERMISSION_DENIED"),
            (EjectRefusal::DiscChanged, "OPTICAL_DISC_CHANGED"),
            (EjectRefusal::DiscRemoved, "OPTICAL_DISC_REMOVED"),
            (EjectRefusal::DiscUnreadable, "OPTICAL_DISC_UNREADABLE"),
        ];
        assert_eq!(released.map(|(r, _)| r), EjectRefusal::ALL, "every refusal is listed");
        let mut codes: Vec<&str> = EjectRefusal::ALL.iter().map(|r| r.code()).collect();
        codes.sort();
        codes.dedup();
        assert_eq!(codes.len(), EjectRefusal::ALL.len(), "codes are distinct");
        for (r, code) in released {
            assert_eq!(r.code(), code);
            assert_eq!(EjectRefusal::from_code(code), Some(r));
            assert!(is_code(code));
            let mut reader = NoticeReader::default();
            let notice = Notice::ejected("r".into(), Err(r));
            assert_eq!(serde_json::to_string(&notice).unwrap(), format!(r#"{{"notice":"ejected","request":"r","ok":false,"reason":"{code}"}}"#));
            reader.feed(&encode_notice(&notice).unwrap());
            let reason = Some(EjectReason::Refused(r));
            assert_eq!(reader.next_notice().unwrap(), Some(Notice::Ejected { request: "r".into(), ok: false, reason }));
        }
        // A newer worker's code is kept as sent; text that is no code is not
        // taken.
        assert_eq!(EjectRefusal::from_code("OPTICAL_SOMETHING_NEWER"), None);
        let newer = r#"{"notice":"ejected","request":"r","ok":false,"reason":"OPTICAL_SOMETHING_NEWER"}"#;
        let notice: Notice = serde_json::from_str(newer).unwrap();
        let reason = Some(EjectReason::Unknown("OPTICAL_SOMETHING_NEWER".into()));
        assert_eq!(notice, Notice::Ejected { request: "r".into(), ok: false, reason });
        assert!(notice.validate().is_ok());
        assert_eq!(serde_json::to_string(&notice).unwrap(), newer);
        let text: Notice = serde_json::from_str(r#"{"notice":"ejected","request":"r","ok":false,"reason":"not a code"}"#).unwrap();
        assert!(text.validate().is_err());
        assert_eq!(serde_json::to_string(&Notice::ejected("r".into(), Ok(()))).unwrap(), r#"{"notice":"ejected","request":"r","ok":true}"#);
    }
}
