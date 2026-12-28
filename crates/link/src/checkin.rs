//! The worker's check-in and heartbeat.
//!
//! ```text
//! POST /v1/checkin    CheckIn     at connect, and whenever a static fact changes (rev + 1)
//! POST /v1/heartbeat  Heartbeat   every heartbeat interval: the changing facts only
//! ```
//!
//! A [`CheckIn`] holds what does not change while the worker runs (or
//! changes only when the write test or the hardware probes run again) plus
//! the current [`Status`]. A [`Heartbeat`] holds only the [`Status`], which
//! names the check-in revision it belongs to, so the core can tell when it
//! missed a check-in.
//!
//! Every [`Status`] has a number ([`StatusSeq`]), and a pass's report names
//! the last one that may still show its run
//! ([`PassReport::last_status`](crate::messages::PassReport::last_status)).
//! A status and a report travel on requests of their own, so the core may
//! take them in either order; the number says which came first.
//!
//! Privacy: no host name (the worker name is sent only when the operator
//! set one), no user names, no paths (scratch is described by an optional
//! operator label and devices by ids the worker gives them), no
//! environment, no IP addresses.
//!
//! Every list and string has a bound, checked by [`CheckIn::decode`] and
//! [`Heartbeat::decode`] on the accepting side and by `encode` on the
//! sending side. Forward compatibility follows [`crate::version`]: unknown
//! fields are ignored, later fields default, enums decode unknown values
//! to `Unknown`, and an unknown problem keeps its code.

use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Serialize};

pub use crate::capabilities::{CodecEntry, FfmpegBuild, FfmpegCapabilities, LibVersion, LibraryVersion, Licence, Listing, MediaKind, VideoEncoderDetail};
use crate::error::{ErrorKind, LinkError};
use crate::messages::HwFamily;
use crate::version::{Arch, Distribution, Os, ProtocolRange, Semver};
use scryer_transcode_command::PassKind;
pub use scryer_transcode_command::ReaderKind;

/// Largest encoded check-in and heartbeat. A check-in carries the whole of
/// what the worker's ffmpeg lists ([`FfmpegCapabilities`]): a full
/// distribution build comes to a few hundred KiB, far under this.
pub const MAX_CHECKIN: usize = 16 << 20;
pub const MAX_HEARTBEAT: usize = 64 * 1024;
/// Most parked jobs a status lists; a worker parks no more than this.
pub const MAX_PARKED_JOBS: usize = 64;
/// Longest free-text field (versions for people, OS and CPU names).
pub const MAX_TEXT: usize = 256;
/// Longest name, label, encoder name or device id.
pub const MAX_NAME: usize = 64;
/// Longest name of a worker.
pub const MAX_WORKER_NAME: usize = 256;

/// The worker's clock against the core's, read from the reply: the core's
/// time lies within `offset_ms ± uncertainty_ms` of the worker's (half the
/// round trip either way).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockReading {
    /// Core time minus worker time at the moment the core answered.
    pub offset_ms: i64,
    pub uncertainty_ms: u64,
}

impl ClockReading {
    /// The reading for a reply stamped `core_time_ms`, to a hello sent at
    /// `sent_wall_ms` (worker clock) that took `rtt_ms` to answer. An
    /// offset past what an `i64` holds saturates.
    pub fn new(core_time_ms: u64, sent_wall_ms: u64, rtt_ms: u64) -> Self {
        let midpoint = i128::from(sent_wall_ms) + i128::from(rtt_ms / 2);
        let offset = (i128::from(core_time_ms) - midpoint).clamp(i128::from(i64::MIN), i128::from(i64::MAX));
        Self { offset_ms: offset as i64, uncertainty_ms: rtt_ms.div_ceil(2) }
    }

    /// The least the clocks can be apart, given the uncertainty.
    pub fn least_skew_ms(self) -> u64 {
        self.offset_ms.unsigned_abs().saturating_sub(self.uncertainty_ms)
    }
}

/// Most encoders, devices, probes and problems listed.
pub const MAX_ENCODERS: usize = 128;
pub const MAX_DEVICES: usize = 16;
pub const MAX_PROBES: usize = 128;
pub const MAX_PROBLEMS: usize = 32;
/// Most pass field names a check-in lists.
pub const MAX_PASS_FIELDS: usize = 256;
/// Clocks further apart than this (after allowing for the handshake's
/// round trip) are a [`ProblemCode::ClockSkew`].
pub const MAX_CLOCK_SKEW_MS: u64 = 5 * 60 * 1000;

/// Whether the worker runs in a container. `Unknown` when the worker cannot
/// tell; it never guesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeKind {
    Container,
    Native,
    #[serde(other)]
    Unknown,
}

/// What the runtime kind rests on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeEvidence {
    /// Linux: `/.dockerenv`, which Docker creates in every container.
    DockerEnvFile,
    /// Linux: `/run/.containerenv`, which Podman creates in every container.
    PodmanEnvFile,
    /// The all-in-one image's launcher said so.
    ContainerImage,
    /// macOS: no container runtime runs macOS programs, so a worker built
    /// for macOS runs natively.
    DarwinHost,
    /// Nothing the worker can check settles it.
    None,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Runtime {
    pub kind: RuntimeKind,
    pub evidence: RuntimeEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct System {
    pub os: Os,
    /// Distribution or product name (`Debian GNU/Linux`, `macOS`), and its
    /// version. Inside a container these describe the image, not the host.
    #[serde(default)]
    pub os_name: Option<String>,
    #[serde(default)]
    pub os_version: Option<String>,
    /// Kernel release; on Linux this is the host's, container or not.
    #[serde(default)]
    pub kernel: Option<String>,
    pub arch: Arch,
    #[serde(default)]
    pub cpu_model: Option<String>,
    /// Threads the worker may run on (affinity and container quota applied).
    pub cpu_threads: u32,
    #[serde(default)]
    pub memory_total_bytes: Option<u64>,
    /// A container's memory limit, when one is set below the total.
    #[serde(default)]
    pub memory_limit_bytes: Option<u64>,
}

/// Where the worker's ffmpeg came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FfmpegSource {
    /// The ffmpeg shipped in the all-in-one image.
    Bundled,
    /// The path the operator configured.
    Operator,
    /// `ffmpeg` found on the worker's `PATH`.
    Path,
    /// A jellyfin-ffmpeg install found by an older worker. Kept so check-ins
    /// from those workers still read; current workers never search for it
    /// or report it.
    Jellyfin,
    #[serde(other)]
    Unknown,
}

/// An ffmpeg release and the floor a worker needs; below it, or when the
/// release is unknown, the worker reports [`ProblemCode::FfmpegTooOld`].
pub use scryer_transcode_command::{FFMPEG_FLOOR, FfmpegRelease, ForkLevel};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ffmpeg {
    pub found: bool,
    /// ffmpeg's own version line, for people. Never compared.
    #[serde(default)]
    pub version: Option<String>,
    /// The release read from the version line; `None` when unknown (a
    /// build from git, or no ffmpeg). This is what is compared.
    #[serde(default)]
    pub release: Option<FfmpegRelease>,
    /// The fix level read from the version line when this ffmpeg is
    /// Scryer's own build; `None` for any other build, and from an older
    /// worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork: Option<ForkLevel>,
    pub source: FfmpegSource,
    /// Software encoders the worker would use that this ffmpeg has.
    #[serde(default)]
    pub encoders: Vec<String>,
    /// Everything this ffmpeg lists: codecs, formats, filters, build.
    #[serde(default)]
    pub capabilities: FfmpegCapabilities,
}

impl Ffmpeg {
    /// No ffmpeg, or one that did not run.
    pub fn missing(source: FfmpegSource) -> Self {
        Self { found: false, version: None, release: None, fork: None, source, encoders: vec![], capabilities: FfmpegCapabilities::default() }
    }

    /// Whether this worker may do disc and menu work: read discs, draw
    /// menus, extract their frames, read their text and make previews. Only
    /// with Scryer's own build at [`ForkLevel::DISC_AND_MENU_WORK`] or above,
    /// known from its version line; where the ffmpeg came from
    /// ([`Ffmpeg::source`]) and what it lists do not count. The one place
    /// that rule is written, for both ends.
    pub fn does_disc_and_menu_work(&self) -> bool {
        self.found && ForkLevel::DISC_AND_MENU_WORK.reached_by(self.fork)
    }

    /// Whether a worker with this ffmpeg takes a pass of `kind`: disc and
    /// menu work ([`is_disc_and_menu_work`]) only where it does that work.
    pub fn takes(&self, kind: PassKind) -> bool {
        !is_disc_and_menu_work(kind) || self.does_disc_and_menu_work()
    }
}

/// Whether a pass of `kind` is disc and menu work, for both ends. An encode
/// of a title already copied is a plain encode. A kind a build does not know
/// is judged by the end that does not know it.
pub fn is_disc_and_menu_work(kind: PassKind) -> bool {
    match kind {
        PassKind::DiscNavigation
        | PassKind::DiscMenuClips
        | PassKind::DiscRead
        | PassKind::DiscTitleScan
        | PassKind::DiscTitleRead
        | PassKind::DiscRangeRead
        | PassKind::Stills
        | PassKind::PreviewClip
        | PassKind::MenuText
        | PassKind::TitleBuild => true,
        PassKind::Transcode | PassKind::Remux | PassKind::Compare | PassKind::Unknown => false,
    }
}

/// A GPU's maker, from its PCI vendor id.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuVendor {
    Intel,
    Amd,
    Nvidia,
    Apple,
    Qualcomm,
    Arm,
    /// A virtual GPU (virtio).
    Virtio,
    #[default]
    #[serde(other)]
    Unknown,
}

impl GpuVendor {
    pub fn from_pci(id: u16) -> Self {
        match id {
            0x8086 => Self::Intel,
            0x1002 | 0x1022 => Self::Amd,
            0x10de => Self::Nvidia,
            0x106b => Self::Apple,
            0x5143 => Self::Qualcomm,
            0x13b5 => Self::Arm,
            0x1af4 => Self::Virtio,
            _ => Self::Unknown,
        }
    }
}

/// A GPU device the worker found, by the id it gave it (`gpu0`).
/// A pass names a hardware decode device by this id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuDevice {
    pub id: String,
    /// Families whose probes ran on this device.
    #[serde(default)]
    pub families: Vec<HwFamily>,
    /// Read from the device's PCI identity, when the system shows it.
    #[serde(default)]
    pub vendor: GpuVendor,
    #[serde(default)]
    pub vendor_id: Option<u16>,
    #[serde(default)]
    pub device_id: Option<u16>,
    /// The kernel driver bound to it (`i915`, `xe`, `amdgpu`, `nvidia`).
    #[serde(default)]
    pub driver: Option<String>,
    /// Hardware encoders whose encode probe passed on this device.
    #[serde(default)]
    pub encoders: Vec<String>,
    /// Codecs whose hardware decode probe passed on this device.
    #[serde(default)]
    pub decoders: Vec<String>,
}

impl GpuDevice {
    pub fn new(id: impl Into<String>) -> Self {
        Self { id: id.into(), families: vec![], vendor: GpuVendor::Unknown, vendor_id: None, device_id: None, driver: None, encoders: vec![], decoders: vec![] }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeKind {
    Encode,
    Decode,
    #[serde(other)]
    Unknown,
}

/// Why a hardware probe failed. Each is decided from what the worker saw
/// of the process, never from ffmpeg's log text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeFailure {
    /// The family needs a device and none was found.
    DeviceMissing,
    /// ffmpeg could not be started.
    SpawnFailed,
    /// ffmpeg exited non-zero or was killed by a signal.
    ExitedNonZero,
    /// The probe ran past its time limit and was stopped.
    Timeout,
    /// ffmpeg exited 0 but produced no output (or, for decode, frames that
    /// left the device).
    NoOutput,
    #[serde(other)]
    Unknown,
}

/// One real probe encode or decode on hardware.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HwProbe {
    pub kind: ProbeKind,
    /// Encoder name (`hevc_vaapi`) or decoded codec name (`h264`).
    pub name: String,
    pub family: HwFamily,
    #[serde(default)]
    pub device: Option<String>,
    /// `None` when the probe passed.
    #[serde(default)]
    pub failure: Option<ProbeFailure>,
}

impl HwProbe {
    pub fn passed(&self) -> bool {
        self.failure.is_none()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hardware {
    #[serde(default)]
    pub devices: Vec<GpuDevice>,
    /// Every probe, passed or not. Families that need no render node
    /// (NVENC, VideoToolbox, Vulkan) probe with no device.
    #[serde(default)]
    pub probes: Vec<HwProbe>,
    /// `-hwaccels`: the hardware decode methods ffmpeg was built with.
    #[serde(default)]
    pub hwaccels: Vec<String>,
    /// The bit depths each hardware encoder encoded in a probe, one entry
    /// per encode probe that passed (on each device for families that need
    /// one). Absent from a worker that does not probe depths.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub encoder_depths: Vec<EncoderDepths>,
}

/// The bit depths a hardware encoder was proven to encode. 8 comes from the
/// encode probe in [`Hardware::probes`]. 10 comes from a second probe
/// encode from 10-bit frames (`p010le`, uploaded to the device for
/// families whose encoder takes device frames only), run when the 8-bit
/// probe passed and the encoder's pixel formats include a 10-bit one or
/// name only a hardware surface. An HEVC encoder is asked for the
/// `main10` profile there, so one that would write 8 bits fails the probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncoderDepths {
    pub encoder: String,
    pub family: HwFamily,
    #[serde(default)]
    pub device: Option<String>,
    /// Ascending (`[8, 10]`).
    #[serde(default)]
    pub bit_depths: Vec<u8>,
    /// Why the 10-bit probe failed; `None` when it passed or was not run.
    #[serde(default)]
    pub ten_bit_failure: Option<ProbeFailure>,
    /// A one-second 8-bit encode in the encoder's constant-quality mode
    /// passed: the options `constant_quality_args` writes, on the device
    /// the 8-bit probe passed on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub constant_quality: bool,
    /// Why that encode failed; `None` when it passed or was not run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_failure: Option<ProbeFailure>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScratchConfig {
    /// The operator's label for the scratch folder, if one was set.
    #[serde(default)]
    pub label: Option<String>,
    /// Below this much free space the worker takes no job.
    pub floor_bytes: u64,
}

/// The step of the scratch write test that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteStage {
    Create,
    Write,
    Sync,
    ReadBack,
    /// Read back fine, but not the bytes written.
    Mismatch,
    Remove,
    #[serde(other)]
    Unknown,
}

/// The operating system's reason, from the typed error kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IoKind {
    PermissionDenied,
    NotFound,
    StorageFull,
    ReadOnly,
    TimedOut,
    Other,
    #[serde(other)]
    Unknown,
}

impl From<std::io::ErrorKind> for IoKind {
    fn from(k: std::io::ErrorKind) -> Self {
        use std::io::ErrorKind as K;
        match k {
            K::PermissionDenied => Self::PermissionDenied,
            K::NotFound => Self::NotFound,
            K::StorageFull | K::QuotaExceeded => Self::StorageFull,
            K::ReadOnlyFilesystem => Self::ReadOnly,
            K::TimedOut => Self::TimedOut,
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteFailure {
    pub stage: WriteStage,
    pub io: IoKind,
}

/// The last scratch write test: create, write, fsync, read back and delete
/// a small file in the scratch folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteTest {
    /// Seconds since it ran.
    pub age_s: u64,
    #[serde(default)]
    pub failure: Option<WriteFailure>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScratchStatus {
    #[serde(default)]
    pub total_bytes: Option<u64>,
    #[serde(default)]
    pub free_bytes: Option<u64>,
    #[serde(default)]
    pub below_floor: bool,
    /// Bytes of source spilled to scratch by the cache.
    #[serde(default)]
    pub spill_bytes: u64,
    /// Bytes of disc reads kept on scratch to be sent again
    /// ([`crate::chunks`]). They are already missing from `free_bytes`.
    /// Absent when there are none, and from workers that keep none.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub kept_bytes: u64,
    #[serde(default)]
    pub write_test: Option<WriteTest>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum JobState {
    #[default]
    Idle,
    /// Holding a job; `run` while a pass of it runs. Progress travels with
    /// the pass's uploads and report, not here.
    Running {
        job: String,
        #[serde(default)]
        run: Option<u32>,
    },
    #[serde(other)]
    Unknown,
}

/// A health problem's stable code. A code this build does not know is kept
/// as [`ProblemCode::Other`] so it can still be shown.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ProblemCode {
    ScratchNotWritable,
    ScratchBelowFloor,
    FfmpegMissing,
    NoUsableEncoder,
    HardwareOnlyWithoutHardware,
    ClockSkew,
    SourceGuardUnavailable,
    FfmpegTooOld,
    Probing,
    Paused,
    ScratchGroupWritable,
    Other(String),
}

/// Stable codes of [`ProblemCode`].
pub mod codes {
    /// The scratch write test failed.
    pub const SCRATCH_NOT_WRITABLE: &str = "WORKER_SCRATCH_NOT_WRITABLE";
    /// Free space on the scratch volume is below the configured floor.
    pub const SCRATCH_BELOW_FLOOR: &str = "WORKER_SCRATCH_BELOW_FLOOR";
    /// No ffmpeg was found, or it did not run.
    pub const FFMPEG_MISSING: &str = "WORKER_FFMPEG_MISSING";
    /// ffmpeg runs but offers no encoder the worker would use.
    pub const NO_USABLE_ENCODER: &str = "WORKER_NO_USABLE_ENCODER";
    /// The worker is hardware-only and no hardware encoder passed a probe.
    pub const HARDWARE_ONLY_WITHOUT_HARDWARE: &str = "WORKER_HARDWARE_ONLY_WITHOUT_HARDWARE";
    /// The worker's clock is further from the core's than the bound.
    pub const CLOCK_SKEW: &str = "WORKER_CLOCK_SKEW";
    /// The check that only ffmpeg started by this worker may read a source
    /// over the loopback failed its self-test on this system.
    pub const SOURCE_GUARD_UNAVAILABLE: &str = "WORKER_SOURCE_GUARD_UNAVAILABLE";
    /// ffmpeg runs, but its release is below the floor or cannot be read.
    pub const FFMPEG_TOO_OLD: &str = "WORKER_FFMPEG_TOO_OLD";
    /// The worker is linked and still running its first scratch write test
    /// and ffmpeg probes: what it can run is not known yet. It takes no job
    /// until they end and a check-in with their result follows.
    pub const PROBING: &str = "WORKER_PROBING";
    /// The person at the worker's machine paused it, or it finishes its jobs
    /// before an update: it takes no new job or trial until resumed. A job
    /// it already holds goes on, passes pushed for it included. A core built
    /// before this code ignores it; the worker refuses the jobs it is sent.
    pub const PAUSED: &str = "WORKER_PAUSED";
    /// The group of the operator's scratch root can write to it, and it has
    /// no sticky bit: a member can replace the worker's folder in it. A
    /// warning: the worker uses the root and takes jobs. A core built before
    /// this code keeps it as unknown.
    pub const SCRATCH_GROUP_WRITABLE: &str = "WORKER_SCRATCH_GROUP_WRITABLE";
    pub const ALL: &[&str] = &[
        SCRATCH_NOT_WRITABLE,
        SCRATCH_BELOW_FLOOR,
        FFMPEG_MISSING,
        NO_USABLE_ENCODER,
        HARDWARE_ONLY_WITHOUT_HARDWARE,
        CLOCK_SKEW,
        SOURCE_GUARD_UNAVAILABLE,
        FFMPEG_TOO_OLD,
        PROBING,
        PAUSED,
        SCRATCH_GROUP_WRITABLE,
    ];
}

impl ProblemCode {
    pub const KNOWN: &[ProblemCode] = &[
        Self::ScratchNotWritable,
        Self::ScratchBelowFloor,
        Self::FfmpegMissing,
        Self::NoUsableEncoder,
        Self::HardwareOnlyWithoutHardware,
        Self::ClockSkew,
        Self::SourceGuardUnavailable,
        Self::FfmpegTooOld,
        Self::Probing,
        Self::Paused,
        Self::ScratchGroupWritable,
    ];

    pub fn code(&self) -> &str {
        match self {
            Self::ScratchNotWritable => codes::SCRATCH_NOT_WRITABLE,
            Self::ScratchBelowFloor => codes::SCRATCH_BELOW_FLOOR,
            Self::FfmpegMissing => codes::FFMPEG_MISSING,
            Self::NoUsableEncoder => codes::NO_USABLE_ENCODER,
            Self::HardwareOnlyWithoutHardware => codes::HARDWARE_ONLY_WITHOUT_HARDWARE,
            Self::ClockSkew => codes::CLOCK_SKEW,
            Self::SourceGuardUnavailable => codes::SOURCE_GUARD_UNAVAILABLE,
            Self::FfmpegTooOld => codes::FFMPEG_TOO_OLD,
            Self::Probing => codes::PROBING,
            Self::Paused => codes::PAUSED,
            Self::ScratchGroupWritable => codes::SCRATCH_GROUP_WRITABLE,
            Self::Other(c) => c,
        }
    }

    /// Unknown codes must still look like codes: SCREAMING_SNAKE, bounded.
    pub fn parse(s: &str) -> Option<Self> {
        if let Some(k) = Self::KNOWN.iter().find(|k| k.code() == s) {
            return Some(k.clone());
        }
        let ok = !s.is_empty() && s.len() <= MAX_NAME && s.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
        ok.then(|| Self::Other(s.to_string()))
    }

    /// The worker takes no job while this problem stands, and refuses a
    /// pass with it; [`Self::Paused`] alone lets the passes of a job it
    /// already holds go on.
    pub fn blocks_jobs(&self) -> bool {
        !matches!(self, Self::ClockSkew | Self::ScratchGroupWritable | Self::Other(_))
    }
}

impl fmt::Display for ProblemCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl Serialize for ProblemCode {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.code())
    }
}

impl<'de> Deserialize<'de> for ProblemCode {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        ProblemCode::parse(&s).ok_or_else(|| serde::de::Error::custom("not a problem code"))
    }
}

/// One health problem. The facts behind it are fields, not prose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    pub code: ProblemCode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_failure: Option<WriteFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub floor_bytes: Option<u64>,
    /// Core time minus worker time, and the bound it broke.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skew_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_ms: Option<u64>,
    /// The ffmpeg release the worker found (absent when unknown) and the
    /// floor it is below.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ffmpeg_release: Option<FfmpegRelease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ffmpeg_floor: Option<FfmpegRelease>,
}

impl Problem {
    pub fn new(code: ProblemCode) -> Self {
        Self { code, write_failure: None, free_bytes: None, floor_bytes: None, skew_ms: None, bound_ms: None, ffmpeg_release: None, ffmpeg_floor: None }
    }
}

/// What [`assess`] judges health from.
#[derive(Debug, Clone, Default)]
pub struct HealthInputs {
    pub ffmpeg_found: bool,
    /// The found ffmpeg's release; `None` when it cannot be read.
    pub ffmpeg_release: Option<FfmpegRelease>,
    /// Software encoders the worker would use that ffmpeg offers.
    pub software_encoders: usize,
    /// Hardware encoders that passed a probe.
    pub hardware_encoders: usize,
    pub hardware_only: bool,
    /// The last write test's failure, if it failed.
    pub write_failure: Option<WriteFailure>,
    pub free_bytes: Option<u64>,
    pub floor_bytes: u64,
    /// The scratch root's group can replace the worker's folder in it.
    pub scratch_group_writable: bool,
    /// The handshake's clock reading, when there was one.
    pub clock: Option<ClockReading>,
    /// The loopback peer check failed its self-test.
    pub source_guard_failed: bool,
    /// The first write test and probes have not ended: the facts above
    /// that come from them are not known yet.
    pub probing: bool,
    /// The worker takes no new job, as it was told on its own machine.
    pub paused: bool,
}

/// The health problems these facts amount to. The worker runs it for every
/// check-in and heartbeat and refuses jobs on any problem that
/// [`ProblemCode::blocks_jobs`].
pub fn assess(i: &HealthInputs) -> Vec<Problem> {
    let mut out = Vec::new();
    // Until the first write test and probes end, what the scratch and
    // ffmpeg can do is not judged: the worker only says it cannot take a
    // job yet.
    if i.probing {
        out.push(Problem::new(ProblemCode::Probing));
    } else if let Some(f) = i.write_failure {
        out.push(Problem { write_failure: Some(f), ..Problem::new(ProblemCode::ScratchNotWritable) });
    }
    if let Some(free) = i.free_bytes
        && free < i.floor_bytes
    {
        out.push(Problem { free_bytes: Some(free), floor_bytes: Some(i.floor_bytes), ..Problem::new(ProblemCode::ScratchBelowFloor) });
    }
    if i.scratch_group_writable {
        out.push(Problem::new(ProblemCode::ScratchGroupWritable));
    }
    if !i.probing {
        if i.ffmpeg_found && !i.ffmpeg_release.is_some_and(FfmpegRelease::meets_floor) {
            out.push(Problem { ffmpeg_release: i.ffmpeg_release, ffmpeg_floor: Some(FFMPEG_FLOOR), ..Problem::new(ProblemCode::FfmpegTooOld) });
        }
        if !i.ffmpeg_found {
            out.push(Problem::new(ProblemCode::FfmpegMissing));
        } else if i.hardware_only {
            if i.hardware_encoders == 0 {
                out.push(Problem::new(ProblemCode::HardwareOnlyWithoutHardware));
            }
        } else if i.software_encoders + i.hardware_encoders == 0 {
            out.push(Problem::new(ProblemCode::NoUsableEncoder));
        }
    }
    if i.source_guard_failed {
        out.push(Problem::new(ProblemCode::SourceGuardUnavailable));
    }
    if let Some(c) = i.clock
        && c.least_skew_ms() > MAX_CLOCK_SKEW_MS
    {
        out.push(Problem { skew_ms: Some(c.offset_ms), bound_ms: Some(MAX_CLOCK_SKEW_MS), ..Problem::new(ProblemCode::ClockSkew) });
    }
    if i.paused {
        out.push(Problem::new(ProblemCode::Paused));
    }
    out
}

/// The place of a [`Status`] among those its worker process gathered: each
/// is one above the last, from 1, across connections. It starts again with
/// the process. 0, what an older worker's absent number decodes to, comes
/// before every status that has one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StatusSeq(pub u64);

impl StatusSeq {
    #[must_use]
    pub fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

/// What changes while the worker runs. Sent in every check-in and
/// heartbeat; gathering it reads counters and asks the OS for free space
/// and memory, and writes nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// The check-in revision these facts go with.
    pub checkin_rev: u64,
    /// This status's number, taken together with `job` and `jobs`: they show
    /// what the worker held at that number. 0 from an older worker; a core
    /// built before it ignores it.
    #[serde(default)]
    pub seq: StatusSeq,
    pub uptime_s: u64,
    #[serde(default)]
    pub memory_available_bytes: Option<u64>,
    #[serde(default)]
    pub scratch: ScratchStatus,
    /// Seconds since the hardware probes last ran.
    #[serde(default)]
    pub probes_age_s: Option<u64>,
    #[serde(default)]
    /// Encoder job, retained for peers that only understand one job.
    pub job: JobState,
    /// All held jobs, including the encoder job.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<JobState>,
    #[serde(default)]
    pub health: Vec<Problem>,
    /// Jobs this worker parked and holds no more ([`crate::park`]), until
    /// the core releases them (`Push::ReleaseParked`).
    #[serde(default)]
    pub parked_jobs: Vec<String>,
    /// Jobs this worker parked since its state folder was made.
    #[serde(default)]
    pub parked_total: u64,
}

pub const OPTICAL_CONTRACT: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Optical {
    pub contract: u32,
    pub readers: Vec<Reader>,
    pub drives: Vec<Drive>,
    /// The worker sends a disc read's files in chunks and keeps them until
    /// they were delivered, when the pass asks for it ([`crate::chunks`]).
    /// Absent, so false, from workers built before it; a core ignores it if
    /// built before it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resume_reads: bool,
    /// The worker takes `disc_menu_clips` passes ([`crate::menu_clips`]).
    /// Whether one can bring anything (a registration, MakeMKV's library)
    /// is found when it runs, and its report says. Absent, so false, from
    /// workers built before it; a core ignores it if built before it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub menu_clips: bool,
    /// This worker draws a disc's menu itself, of any kind, and sends its
    /// finished pages ([`crate::menu_pages`]) from a `disc_menu_clips` pass or
    /// from a read of the disc. The core gives each such pass room for them
    /// ([`crate::accept::menu_pages_room`]). Absent, so false, from workers
    /// built before it; a core ignores it if built before it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub menu_pages: bool,
    /// The worker makes stills of a disc's titles in a `disc_menu_clips` pass
    /// that asks for them ([`crate::early_previews`]). The core gives such a
    /// pass room for them ([`crate::accept::output_budget`]). Absent, so
    /// false, from workers built before it; a core ignores it if built before
    /// it, and never asks.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub early_previews: bool,
    /// The worker keeps a whole-disc read instead of sending it when the pass
    /// asks for it ([`Resume::hold`](crate::chunks::Resume::hold)), and takes
    /// jobs whose source is such a read ([`crate::kept`]). Absent, so false,
    /// from workers built before it; a core ignores it if built before it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hold_reads: bool,
    /// The worker takes `disc_range_read` passes: parts of a Blu-ray's clips,
    /// decrypted by MakeMKV's library ([`crate::clip_ranges`]). It says so
    /// only where that library and a registration are there. Absent, so false,
    /// from workers built before it; a core ignores it if built before it, and
    /// never asks.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clip_ranges: bool,
    /// The worker makes a disc title's own file from what it kept of a read,
    /// and encodes from it ([`crate::kept_title`]). Absent from workers built
    /// before it; a core ignores it if built before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_builds: Option<TitleBuilds>,
}

/// What a worker that makes titles says of the facts it reports of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TitleBuilds {
    /// The revision of [`TitleFacts::analysis`](crate::kept_title::TitleFacts::analysis).
    pub analysis: u32,
}

impl Optical {
    /// Whether the worker reads chosen disc titles with MakeMKV
    /// (`disc_title_scan` and `disc_title_read` passes): its MakeMKV reader
    /// says so. Whether that reader is ready is checked when the pass runs.
    pub fn title_read(&self) -> bool {
        self.readers.iter().any(|r| r.title_read && r.kind == ReaderKind::MakeMkv)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reader {
    pub kind: ReaderKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub ready: bool,
    pub missing: ReaderMissing,
    /// For a reader that needs a registration (MakeMKV): where the one it
    /// uses comes from. Sent only by a worker that can take a key on its
    /// platform; absent for a reader that needs none, from a worker that
    /// cannot take a key (MakeMKV on macOS), and from workers built
    /// before it was sent. A core hands its MakeMKV key
    /// (`Push::MakeMkvKey`) only to a worker whose MakeMKV reader sends
    /// [`Registration::None`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration: Option<Registration>,
    /// The reader reads chosen titles of a Blu-ray or UHD disc, each as an
    /// MKV remux (MakeMKV only). Absent, so false, from workers built
    /// before it; a core ignores it if built before it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub title_read: bool,
    /// The operator's own registration is in use, and the key the worker
    /// holds, its own or the core's, was not applied: the worker replaces
    /// no registration it did not write. `registration` is then
    /// [`Registration::Worker`]. Sent where the reader keeps one
    /// registration for all its callers (MakeMKV on Windows). Absent, so
    /// false, from workers built before it; a core built before it ignores
    /// it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub key_unused: bool,
}

/// Where a reader's registration comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Registration {
    /// No registration: none configured on the worker, none handed.
    None,
    /// The worker's own: a key configured on it, a registration already
    /// in the reader's settings, or one the operator states is present.
    /// Wins over a key the core hands.
    Worker,
    /// The key the core handed.
    Core,
    /// A source a newer worker reports.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReaderMissing {
    None,
    Keys,
    Registration,
    Executable,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Drive {
    /// Worker-local opaque identifier. No device paths cross the link.
    pub id: String,
    pub state: DriveState,
    pub generation: u64,
    /// By the kind of the media: a DVD of data is [`DiscFormat::Dvd`] too.
    /// What is on the disc is [`Self::disc_kind`].
    pub formats: Vec<DiscFormat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// What is on the disc that is in, decided once per insertion. Absent
    /// where the worker could not tell, with no disc ready, and from an older
    /// worker, which leaves a core with `formats`. An older core passes it by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_kind: Option<DiscKind>,
}

/// What is on a disc, by its file tree and not by its media. A released code
/// is never renamed or reused.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum DiscKind {
    /// Video laid out as a DVD's.
    DvdVideo,
    /// Video laid out as a Blu-ray's, whatever the media.
    BlurayVideo,
    /// The same, with an index of the UHD format.
    UhdBlurayVideo,
    /// An audio CD.
    AudioCd,
    /// Anything else, as files of data. It holds no video disc.
    Other,
    /// A code a newer worker sent; never one of [`Self::ALL`].
    Unknown(String),
}

impl DiscKind {
    pub const ALL: &[Self] = &[Self::DvdVideo, Self::BlurayVideo, Self::UhdBlurayVideo, Self::AudioCd, Self::Other];

    /// The stable code, as it travels on the wire.
    pub fn code(&self) -> &str {
        match self {
            Self::DvdVideo => "DISC_KIND_DVD_VIDEO",
            Self::BlurayVideo => "DISC_KIND_BLURAY_VIDEO",
            Self::UhdBlurayVideo => "DISC_KIND_UHD_BLURAY_VIDEO",
            Self::AudioCd => "DISC_KIND_AUDIO_CD",
            Self::Other => "DISC_KIND_OTHER",
            Self::Unknown(code) => code,
        }
    }
}

impl From<String> for DiscKind {
    fn from(code: String) -> Self {
        Self::ALL.iter().find(|k| k.code() == code).cloned().unwrap_or(Self::Unknown(code))
    }
}

impl From<DiscKind> for String {
    fn from(kind: DiscKind) -> Self {
        kind.code().to_owned()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriveState {
    Empty,
    Loading,
    Ready,
    Reading,
    PermissionDenied,
    Unavailable,
    Faulted,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscFormat {
    BluRay,
    Uhd,
    Dvd,
    #[serde(other)]
    Unknown,
}

/// `POST /v1/checkin`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckIn {
    /// Bumped whenever a fact below changes; the first check-in of a
    /// worker process is 1.
    pub rev: u64,
    /// The worker name the operator set, if any. Never the host name.
    #[serde(default)]
    pub worker_name: Option<String>,
    pub worker_version: Semver,
    pub protocol: ProtocolRange,
    pub distribution: Distribution,
    pub runtime: Runtime,
    pub system: System,
    pub ffmpeg: Ffmpeg,
    #[serde(default)]
    pub hardware: Hardware,
    #[serde(default)]
    pub hardware_only: bool,
    /// The cache's RAM cap.
    pub cache_ram_cap_bytes: u64,
    pub scratch: ScratchConfig,
    pub status: Status,
    /// The pass fields this worker reads, by their names in
    /// [`scryer_transcode_command::fields`]. A field a worker does not read
    /// it ignores without a word, so the core gives a pass that sets one
    /// only to a worker that names it. Absent (an older worker): none.
    #[serde(default)]
    pub pass_fields: Vec<String>,
    /// The worker runs trials of Expert arguments (`Push::Trial`). Absent
    /// (an older worker): it does not.
    #[serde(default)]
    pub trials: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub optical: Option<Optical>,
    /// Distinguish a worker that reads no discs from an older one: disc
    /// reading was switched off, or was left to the worker and no drive was
    /// there when it started. A
    /// worker with disc reading off holds no key file Scryer handed: it
    /// removes any an earlier process left, at start-up and when a set is
    /// announced.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optical_off: bool,
    /// The ids of the key files Scryer handed ([`crate::keys`]) that the
    /// worker holds and uses, as its last [`crate::messages::Notice::KeyFilesHeld`]
    /// said, so a core that reconnects knows them without waiting for one.
    /// Absent when no set was announced since the worker started, when disc
    /// reading is off, and from an older worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_files_held: Option<Vec<String>>,
}

/// `POST /v1/heartbeat`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Heartbeat {
    /// Counts up from 1 on each connection.
    pub seq: u64,
    pub status: Status,
}

fn bad(what: impl Into<String>) -> LinkError {
    LinkError::new(ErrorKind::CheckinInvalid, what)
}

fn text(s: &Option<String>, max: usize, what: &str) -> Result<(), LinkError> {
    match s {
        Some(s) if s.len() > max => Err(bad(format!("{what} longer than {max} bytes"))),
        Some(s) if !crate::text::is_clean(s) => Err(LinkError::new(ErrorKind::TextUnprintable, what.to_string())),
        _ => Ok(()),
    }
}

/// The sending side of [`text`]: replace what may not appear, then cut to
/// `max` at a character boundary.
fn scrub_text(s: &mut Option<String>, max: usize) {
    if let Some(s) = s {
        crate::text::scrub(s);
        crate::text::cut(s, max);
    }
}

fn name(s: &str, what: &str) -> Result<(), LinkError> {
    if s.is_empty() || s.len() > MAX_NAME || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)) {
        return Err(bad(format!("{what} is not a short name")));
    }
    Ok(())
}

fn count<T>(v: &[T], max: usize, what: &str) -> Result<(), LinkError> {
    if v.len() > max { Err(bad(format!("more than {max} {what}"))) } else { Ok(()) }
}

fn decode<T: serde::de::DeserializeOwned>(b: &[u8], max: usize) -> Result<T, LinkError> {
    if b.len() > max {
        return Err(LinkError::new(ErrorKind::BodyTooLarge, format!("{} bytes", b.len())));
    }
    serde_json::from_slice(b).map_err(|e| bad(e.to_string()))
}

fn encode<T: Serialize>(v: &T, max: usize) -> Result<Vec<u8>, LinkError> {
    let b = serde_json::to_vec(v).map_err(|e| bad(e.to_string()))?;
    if b.len() > max {
        return Err(LinkError::new(ErrorKind::BodyTooLarge, format!("{} bytes", b.len())));
    }
    Ok(b)
}

impl Status {
    /// New workers mirror the encoder in both fields. Older ones only
    /// have `job`. Never count the mirror as another held job.
    pub fn held_jobs(&self) -> &[JobState] {
        if self.jobs.is_empty() && matches!(self.job, JobState::Running { .. }) { std::slice::from_ref(&self.job) } else { &self.jobs }
    }

    pub fn validate(&self) -> Result<(), LinkError> {
        count(&self.health, MAX_PROBLEMS, "problems")?;
        count(&self.parked_jobs, MAX_PARKED_JOBS, "parked jobs")?;
        if !self.parked_jobs.iter().all(|j| crate::api::valid_id(j)) {
            return Err(bad("parked job id"));
        }
        if let JobState::Running { job, .. } = &self.job
            && !crate::api::valid_id(job)
        {
            return Err(bad("job id"));
        }
        count(&self.jobs, MAX_DEVICES + 2, "held jobs")?;
        let mut seen = HashSet::new();
        for state in &self.jobs {
            match state {
                JobState::Running { job, .. } if crate::api::valid_id(job) && seen.insert(job) => {}
                JobState::Unknown => {}
                JobState::Running { .. } | JobState::Idle => return Err(bad("invalid or duplicate held job")),
            }
        }
        if matches!(self.job, JobState::Running { .. }) && !self.held_jobs().contains(&self.job) {
            return Err(bad("encoder job missing from held jobs"));
        }
        Ok(())
    }
}

impl CheckIn {
    /// Make the free-text facts (OS, kernel, CPU, ffmpeg version, name) fit
    /// [`CheckIn::validate`]: what the OS or ffmpeg reports is not ours to
    /// refuse, so it is cleaned before it is sent.
    pub fn scrub(&mut self) {
        if let Some(n) = &mut self.worker_name {
            crate::text::scrub_name(n);
            crate::text::cut(n, MAX_WORKER_NAME);
        }
        let s = &mut self.system;
        for t in [&mut s.os_name, &mut s.os_version, &mut s.kernel, &mut s.cpu_model] {
            scrub_text(t, MAX_TEXT);
        }
        scrub_text(&mut self.ffmpeg.version, MAX_TEXT);
        self.ffmpeg.capabilities.scrub();
        if let Some(o) = &mut self.optical {
            for d in &mut o.drives {
                scrub_text(&mut d.label, MAX_TEXT);
            }
            for r in &mut o.readers {
                scrub_text(&mut r.version, MAX_TEXT);
            }
        }
        for d in &mut self.hardware.devices {
            if let Some(dr) = &mut d.driver {
                crate::text::scrub(dr);
            }
        }
        self.hardware.hwaccels.iter_mut().for_each(crate::text::scrub);
    }

    pub fn validate(&self) -> Result<(), LinkError> {
        if self.rev == 0 {
            return Err(bad("check-in revision 0"));
        }
        text(&self.worker_name, MAX_WORKER_NAME, "worker name")?;
        if self.worker_name.as_deref().is_some_and(|n| !crate::text::is_clean_name(n)) {
            return Err(LinkError::new(ErrorKind::TextUnprintable, "worker name"));
        }
        if !self.protocol.is_valid() {
            return Err(bad("protocol range"));
        }
        let s = &self.system;
        text(&s.os_name, MAX_TEXT, "OS name")?;
        text(&s.os_version, MAX_TEXT, "OS version")?;
        text(&s.kernel, MAX_TEXT, "kernel")?;
        text(&s.cpu_model, MAX_TEXT, "CPU model")?;
        text(&self.ffmpeg.version, MAX_TEXT, "ffmpeg version")?;
        if let Some(ids) = &self.key_files_held
            && (self.optical_off || !crate::keys::valid_held(ids))
        {
            return Err(bad("key files held"));
        }
        if let Some(o) = &self.optical {
            if self.optical_off || o.contract == 0 {
                return Err(bad("inconsistent optical check-in"));
            }
            count(&o.drives, MAX_DEVICES, "drives")?;
            count(&o.readers, MAX_DEVICES, "readers")?;
            let mut ids = HashSet::new();
            for d in &o.drives {
                if !crate::api::valid_id(&d.id) || !ids.insert(&d.id) {
                    return Err(bad("invalid or duplicate drive id"));
                }
                count(&d.formats, MAX_DEVICES, "disc formats")?;
                text(&d.label, MAX_TEXT, "drive label")?;
                if let Some(DiscKind::Unknown(code)) = &d.disc_kind {
                    name(code, "disc kind")?;
                }
            }
            let mut kinds = HashSet::new();
            for r in &o.readers {
                if r.kind != ReaderKind::Unknown && !kinds.insert(r.kind) {
                    return Err(bad("duplicate reader"));
                }
                text(&r.version, MAX_TEXT, "reader version")?;
            }
        }
        count(&self.ffmpeg.encoders, MAX_ENCODERS, "encoders")?;
        self.ffmpeg.encoders.iter().try_for_each(|e| name(e, "encoder"))?;
        count(&self.hardware.devices, MAX_DEVICES, "devices")?;
        for d in &self.hardware.devices {
            name(&d.id, "device id")?;
            count(&d.families, 16, "families")?;
        }
        count(&self.hardware.probes, MAX_PROBES, "probes")?;
        for p in &self.hardware.probes {
            name(&p.name, "probe name")?;
            if let Some(d) = &p.device {
                name(d, "device id")?;
            }
        }
        if let Some(l) = &self.scratch.label {
            name(l, "scratch label")?;
        }
        count(&self.pass_fields, MAX_PASS_FIELDS, "pass fields")?;
        self.pass_fields.iter().try_for_each(|f| name(f, "pass field"))?;
        if self.status.checkin_rev != self.rev {
            return Err(bad("status of another check-in revision"));
        }
        self.status.validate()
    }

    pub fn encode(&self) -> Result<Vec<u8>, LinkError> {
        self.validate()?;
        encode(self, MAX_CHECKIN)
    }

    pub fn decode(b: &[u8]) -> Result<Self, LinkError> {
        let c: Self = decode(b, MAX_CHECKIN)?;
        c.validate()?;
        Ok(c)
    }

    /// Decode a check-in that arrived on the connection `accepted` was
    /// made for. The facts the worker signed in its hello (version,
    /// protocol range, OS, architecture, distribution) are the ones that
    /// count; a check-in that repeats them differently is refused with
    /// `LINK_CHECKIN_MISMATCH`. `status.job` and `status.health` stay the
    /// worker's claims: the core's own record of the jobs it gave this
    /// worker decides what it holds.
    #[cfg(feature = "transport")]
    pub fn decode_for(b: &[u8], accepted: &crate::handshake::Accepted) -> Result<Self, LinkError> {
        let c = Self::decode(b)?;
        let f = &accepted.facts;
        let mismatch = |what: &str| Err(LinkError::new(ErrorKind::CheckinMismatch, format!("{what} differs from the handshake")));
        if c.protocol != accepted.worker_range {
            return mismatch("protocol range");
        }
        if c.worker_version != f.worker_version {
            return mismatch("worker version");
        }
        if c.distribution != f.distribution {
            return mismatch("distribution");
        }
        if c.system.os != f.platform.os || c.system.arch != f.platform.arch {
            return mismatch("platform");
        }
        Ok(c)
    }
}

impl Heartbeat {
    pub fn encode(&self) -> Result<Vec<u8>, LinkError> {
        self.status.validate()?;
        encode(self, MAX_HEARTBEAT)
    }

    pub fn decode(b: &[u8]) -> Result<Self, LinkError> {
        let h: Self = decode(b, MAX_HEARTBEAT)?;
        h.status.validate()?;
        Ok(h)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::version::Platform;

    /// An ffmpeg that does disc and menu work.
    pub(crate) fn disc_ffmpeg() -> Ffmpeg {
        Ffmpeg { found: true, fork: Some(ForkLevel::DISC_AND_MENU_WORK), ..Ffmpeg::missing(FfmpegSource::Bundled) }
    }

    pub(crate) fn optical() -> Optical {
        Optical {
            contract: OPTICAL_CONTRACT,
            readers: vec![
                Reader {
                    kind: ReaderKind::FreeMkv,
                    version: Some("1".into()),
                    ready: true,
                    missing: ReaderMissing::None,
                    registration: None,
                    title_read: false,
                    key_unused: false,
                },
                Reader {
                    kind: ReaderKind::MakeMkv,
                    version: None,
                    ready: false,
                    missing: ReaderMissing::Registration,
                    registration: Some(Registration::None),
                    title_read: false,
                    key_unused: false,
                },
            ],
            drives: vec![Drive {
                id: "drive-1".into(),
                state: DriveState::Ready,
                generation: 7,
                formats: vec![DiscFormat::BluRay, DiscFormat::Uhd, DiscFormat::Dvd],
                label: Some("Synthetic".into()),
                disc_kind: None,
            }],
            resume_reads: false,
            menu_clips: false,
            menu_pages: false,
            early_previews: false,
            hold_reads: false,
            clip_ranges: false,
            title_builds: None,
        }
    }

    #[test]
    fn held_reads_are_announced_and_older_peers_pass_them_by() {
        #[derive(Deserialize)]
        struct OlderOptical {
            contract: u32,
        }
        let mut o = optical();
        let old = serde_json::to_value(&o).unwrap();
        assert!(old.get("hold_reads").is_none(), "false is not sent");
        assert!(!serde_json::from_value::<Optical>(old).unwrap().hold_reads);
        o.hold_reads = true;
        let json = serde_json::to_value(&o).unwrap();
        assert_eq!(json["hold_reads"], true);
        assert_eq!(serde_json::from_value::<Optical>(json.clone()).unwrap(), o);
        assert_eq!(serde_json::from_value::<OlderOptical>(json).unwrap().contract, OPTICAL_CONTRACT);
    }

    #[test]
    fn the_menu_clip_fetch_is_announced_and_older_peers_pass_it_by() {
        #[derive(Deserialize)]
        struct OlderOptical {
            contract: u32,
        }
        let mut o = optical();
        let old = serde_json::to_value(&o).unwrap();
        assert!(old.get("menu_clips").is_none(), "false is not sent");
        assert!(!serde_json::from_value::<Optical>(old).unwrap().menu_clips);
        o.menu_clips = true;
        let json = serde_json::to_value(&o).unwrap();
        assert_eq!(json["menu_clips"], true);
        assert_eq!(serde_json::from_value::<Optical>(json.clone()).unwrap(), o);
        assert_eq!(serde_json::from_value::<OlderOptical>(json).unwrap().contract, OPTICAL_CONTRACT);
    }

    #[test]
    fn disc_and_menu_work_needs_scryers_ffmpeg_at_its_level() {
        let with = |found, fork| Ffmpeg { found, fork, ..Ffmpeg::missing(FfmpegSource::Bundled) };
        assert!(!Ffmpeg::missing(FfmpegSource::Bundled).does_disc_and_menu_work(), "no ffmpeg");
        assert!(!with(true, None).does_disc_and_menu_work(), "an outside build, whatever its source says");
        assert!(!with(true, Some(ForkLevel(6))).does_disc_and_menu_work());
        assert!(with(true, Some(ForkLevel(7))).does_disc_and_menu_work());
        assert!(with(true, Some(ForkLevel(8))).does_disc_and_menu_work());
        assert!(!with(false, Some(ForkLevel(7))).does_disc_and_menu_work(), "a build that did not run");
        for source in [FfmpegSource::Operator, FfmpegSource::Path, FfmpegSource::Jellyfin, FfmpegSource::Unknown] {
            assert!(Ffmpeg { source, ..with(true, Some(ForkLevel(7))) }.does_disc_and_menu_work(), "{source:?}");
        }
    }

    #[test]
    fn a_plain_encode_needs_no_ffmpeg_of_scryers() {
        let outside = Ffmpeg { found: true, ..Ffmpeg::missing(FfmpegSource::Operator) };
        for kind in [PassKind::Transcode, PassKind::Remux, PassKind::Compare] {
            assert!(outside.takes(kind), "{kind:?}");
        }
        for kind in [PassKind::DiscNavigation, PassKind::DiscRead, PassKind::DiscTitleRead, PassKind::DiscRangeRead, PassKind::Stills, PassKind::TitleBuild] {
            assert!(!outside.takes(kind) && disc_ffmpeg().takes(kind), "{kind:?}");
        }
    }

    #[test]
    fn the_kind_of_a_disc_is_a_code_and_older_peers_pass_it_by() {
        #[derive(Deserialize)]
        struct OlderDrive {
            formats: Vec<DiscFormat>,
        }
        let codes: HashSet<&str> = DiscKind::ALL.iter().map(DiscKind::code).collect();
        assert_eq!(codes.len(), DiscKind::ALL.len());
        let mut drive = optical().drives.remove(0);
        let old = serde_json::to_value(&drive).unwrap();
        assert!(old.get("disc_kind").is_none(), "what is not known is not sent");
        assert_eq!(serde_json::from_value::<Drive>(old).unwrap().disc_kind, None);
        let newer = DiscKind::Unknown("DISC_KIND_LATER".into());
        for kind in DiscKind::ALL.iter().chain([&newer]) {
            assert!(kind.code().starts_with("DISC_KIND_"));
            drive.disc_kind = Some(kind.clone());
            let json = serde_json::to_value(&drive).unwrap();
            assert_eq!(json["disc_kind"], kind.code());
            assert_eq!(serde_json::from_value::<Drive>(json.clone()).unwrap(), drive);
            assert_eq!(serde_json::from_value::<OlderDrive>(json).unwrap().formats, drive.formats);
        }
    }

    #[test]
    fn early_previews_are_announced_and_older_peers_pass_them_by() {
        let mut o = optical();
        let old = serde_json::to_value(&o).unwrap();
        assert!(old.get("early_previews").is_none(), "false is not sent");
        assert!(!serde_json::from_value::<Optical>(old).unwrap().early_previews);
        o.early_previews = true;
        let json = serde_json::to_value(&o).unwrap();
        assert_eq!(json["early_previews"], true);
        assert_eq!(serde_json::from_value::<Optical>(json).unwrap(), o);
    }

    #[test]
    fn menu_pages_are_announced_and_older_peers_pass_them_by() {
        #[derive(Deserialize)]
        struct OlderOptical {
            contract: u32,
        }
        let mut o = optical();
        let old = serde_json::to_value(&o).unwrap();
        assert!(old.get("menu_pages").is_none(), "false is not sent");
        assert!(!serde_json::from_value::<Optical>(old).unwrap().menu_pages);
        o.menu_pages = true;
        let json = serde_json::to_value(&o).unwrap();
        assert_eq!(json["menu_pages"], true);
        assert_eq!(serde_json::from_value::<Optical>(json.clone()).unwrap(), o);
        assert_eq!(serde_json::from_value::<OlderOptical>(json).unwrap().contract, OPTICAL_CONTRACT);
    }

    #[test]
    fn resumed_reads_are_announced_and_older_peers_pass_them_by() {
        let mut o = optical();
        let old = serde_json::to_value(&o).unwrap();
        assert!(old.get("resume_reads").is_none(), "false is not sent");
        assert!(!serde_json::from_value::<Optical>(old).unwrap().resume_reads);
        o.resume_reads = true;
        let json = serde_json::to_value(&o).unwrap();
        assert_eq!(json["resume_reads"], true);
        assert_eq!(serde_json::from_value::<Optical>(json.clone()).unwrap(), o);
        #[derive(Deserialize)]
        struct OlderOptical {
            contract: u32,
        }
        assert_eq!(serde_json::from_value::<OlderOptical>(json).unwrap().contract, OPTICAL_CONTRACT);
        let mut s = ScratchStatus::default();
        assert!(serde_json::to_value(&s).unwrap().get("kept_bytes").is_none());
        s.kept_bytes = 7;
        assert_eq!(serde_json::from_value::<ScratchStatus>(serde_json::to_value(&s).unwrap()).unwrap(), s);
    }

    #[test]
    fn old_and_new_peers_see_the_same_encoder_once() {
        #[derive(Deserialize)]
        struct LegacyCheckIn {
            status: LegacyStatus,
        }
        #[derive(Deserialize)]
        struct LegacyStatus {
            job: JobState,
        }
        let mut c = sample();
        c.status.job = JobState::Running { job: "encode".into(), run: Some(2) };
        let old = serde_json::to_value(&c).unwrap();
        assert!(old.get("optical").is_none() && old.get("optical_off").is_none());
        assert!(old.get("key_files_held").is_none());
        assert!(old["status"].get("jobs").is_none());
        let back = CheckIn::decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(back, c);
        assert_eq!(back.status.held_jobs(), std::slice::from_ref(&c.status.job));

        c.optical_off = true;
        assert_eq!(CheckIn::decode(&c.encode().unwrap()).unwrap(), c);
        c.optical_off = false;
        c.optical = Some(optical());
        c.key_files_held = Some(vec!["k-1".into(), "k-2".into()]);
        c.status.jobs = vec![c.status.job.clone(), JobState::Running { job: "drive".into(), run: Some(1) }];
        let bytes = c.encode().unwrap();
        let old: LegacyCheckIn = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(old.status.job, c.status.job);
        let back = CheckIn::decode(&bytes).unwrap();
        assert_eq!(back, c);
        assert_eq!(back.status.held_jobs(), c.status.jobs);
        let h = Heartbeat { seq: 1, status: c.status };
        assert_eq!(Heartbeat::decode(&h.encode().unwrap()).unwrap(), h);
    }

    /// A status without a number is an older worker's, and comes before
    /// every one that has one.
    #[test]
    fn a_status_number_travels_and_an_absent_one_comes_first() {
        let status = sample().status;
        let mut wire = serde_json::to_value(&status).unwrap();
        assert_eq!(wire["seq"], 4);
        assert_eq!(serde_json::from_value::<Status>(wire.clone()).unwrap(), status);
        wire.as_object_mut().unwrap().remove("seq");
        let older = serde_json::from_value::<Status>(wire).unwrap();
        assert_eq!(older.seq, StatusSeq::default());
        assert!(older.seq < StatusSeq::default().next() && status.seq < status.seq.next());
    }

    #[test]
    fn a_readers_registration_source_travels_and_older_peers_still_decode() {
        let reader = |registration| Reader {
            kind: ReaderKind::MakeMkv,
            version: None,
            ready: true,
            missing: ReaderMissing::None,
            registration,
            title_read: false,
            key_unused: false,
        };
        for (source, wire) in [(Registration::None, "none"), (Registration::Worker, "worker"), (Registration::Core, "core")] {
            let json = serde_json::to_value(reader(Some(source))).unwrap();
            assert_eq!(json["registration"], wire);
            assert_eq!(serde_json::from_value::<Reader>(json).unwrap(), reader(Some(source)));
        }
        // A held key the operator's own registration kept out: said only
        // when so, and false from a worker that does not say.
        assert!(serde_json::to_value(reader(Some(Registration::Worker))).unwrap().get("key_unused").is_none());
        let unused = Reader { key_unused: true, ..reader(Some(Registration::Worker)) };
        let json = serde_json::to_value(&unused).unwrap();
        assert_eq!((&json["registration"], &json["key_unused"]), (&"worker".into(), &true.into()));
        assert_eq!(serde_json::from_value::<Reader>(json).unwrap(), unused);
        // A reader that needs none sends no field.
        assert!(serde_json::to_value(reader(None)).unwrap().get("registration").is_none());
        // A worker from before the field, and a newer worker's source.
        let old = r#"{"kind":"make_mkv","ready":false,"missing":"registration"}"#;
        assert_eq!(serde_json::from_str::<Reader>(old).unwrap().registration, None);
        let newer = r#"{"kind":"make_mkv","ready":true,"missing":"none","registration":"elsewhere"}"#;
        assert_eq!(serde_json::from_str::<Reader>(newer).unwrap().registration, Some(Registration::Unknown));
        // A core from before the field decodes a check-in that carries it.
        #[derive(Deserialize)]
        struct OlderReader {
            ready: bool,
        }
        #[derive(Deserialize)]
        struct OlderOptical {
            readers: Vec<OlderReader>,
        }
        #[derive(Deserialize)]
        struct OlderCheckIn {
            optical: Option<OlderOptical>,
        }
        let mut c = sample();
        c.optical = Some(optical());
        c.optical.as_mut().unwrap().readers[1].registration = Some(Registration::Core);
        let bytes = c.encode().unwrap();
        let older: OlderCheckIn = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(older.optical.unwrap().readers.iter().map(|r| r.ready).collect::<Vec<_>>(), [true, false]);
        assert_eq!(CheckIn::decode(&bytes).unwrap(), c);
    }

    #[test]
    fn the_clip_ranges_capability_travels_and_older_peers_pass_it_by() {
        #[derive(Deserialize)]
        struct OlderOptical {
            contract: u32,
        }
        let mut o = optical();
        let old = serde_json::to_value(&o).unwrap();
        assert!(old.get("clip_ranges").is_none(), "false is not sent");
        assert!(!serde_json::from_value::<Optical>(old).unwrap().clip_ranges);
        o.clip_ranges = true;
        let json = serde_json::to_value(&o).unwrap();
        assert_eq!(json["clip_ranges"], true);
        assert_eq!(serde_json::from_value::<Optical>(json.clone()).unwrap(), o);
        assert_eq!(serde_json::from_value::<OlderOptical>(json).unwrap().contract, OPTICAL_CONTRACT);
    }

    #[test]
    fn title_read_capability_travels_and_older_peers_pass_it_by() {
        let mut o = optical();
        assert!(!o.title_read());
        assert!(serde_json::to_value(&o).unwrap()["readers"][1].get("title_read").is_none(), "false is not sent");
        o.readers[0].title_read = true;
        assert!(!o.title_read(), "only MakeMKV reads titles");
        o.readers[1].title_read = true;
        assert!(o.title_read());
        let json = serde_json::to_value(&o).unwrap();
        assert_eq!(json["readers"][1]["title_read"], true);
        assert_eq!(serde_json::from_value::<Optical>(json).unwrap(), o);
        // A worker from before the field: no title reads.
        let old = r#"{"kind":"make_mkv","ready":true,"missing":"none"}"#;
        assert!(!serde_json::from_str::<Reader>(old).unwrap().title_read);
        // A core from before the field decodes a check-in that carries it.
        #[derive(Deserialize)]
        struct OlderReader {
            ready: bool,
        }
        #[derive(Deserialize)]
        struct OlderOptical {
            contract: u32,
            readers: Vec<OlderReader>,
        }
        #[derive(Deserialize)]
        struct OlderCheckIn {
            optical: Option<OlderOptical>,
        }
        let mut c = sample();
        c.optical = Some(o);
        let bytes = c.encode().unwrap();
        let older: OlderCheckIn = serde_json::from_slice(&bytes).unwrap();
        let older = older.optical.unwrap();
        assert_eq!(older.contract, OPTICAL_CONTRACT);
        assert_eq!(older.readers.iter().map(|r| r.ready).collect::<Vec<_>>(), [true, false]);
        assert_eq!(CheckIn::decode(&bytes).unwrap(), c);
    }

    #[test]
    fn key_files_held_are_checked() {
        let mut c = sample();
        c.optical = Some(optical());
        c.key_files_held = Some(vec!["k-1".into()]);
        assert!(c.validate().is_ok());
        c.key_files_held = Some(vec!["k-1".into(), "k-1".into()]);
        assert!(c.validate().is_err(), "a repeated id");
        c.key_files_held = Some(vec!["a/b".into()]);
        assert!(c.validate().is_err(), "a malformed id");
        c.key_files_held = Some(Vec::new());
        c.optical = None;
        c.optical_off = true;
        assert!(c.validate().is_err(), "disc reading off holds none");
    }

    #[test]
    fn optical_facts_and_job_mirrors_are_checked() {
        let mut c = sample();
        c.optical = Some(optical());
        c.optical_off = true;
        assert!(c.validate().is_err());
        c.optical_off = false;
        c.optical.as_mut().unwrap().drives[0].label = Some("label\n".into());
        assert!(c.validate().is_err());
        c.scrub();
        c.validate().unwrap();
        c.optical.as_mut().unwrap().drives[0].id = "/device".into();
        assert!(c.validate().is_err());
        let job = JobState::Running { job: "encode".into(), run: None };
        let mut s = Status { job: job.clone(), jobs: vec![job.clone(), job], ..Default::default() };
        assert!(s.validate().is_err());
        s.jobs = vec![JobState::Running { job: "drive".into(), run: None }];
        assert!(s.validate().is_err());
        s.job = JobState::Idle;
        s.validate().unwrap();
        s.jobs = vec![JobState::Running { job: "../drive".into(), run: None }];
        assert!(s.validate().is_err());
    }

    /// Text the OS or ffmpeg reports is cleaned before sending; a check-in
    /// that still holds a control character is refused on arrival.
    #[test]
    fn unprintable_facts_are_scrubbed_on_send_and_refused_on_arrival() {
        let mut c = sample();
        c.ffmpeg.version = Some("8.1\u{202E}".into());
        let raw = serde_json::to_vec(&c).unwrap();
        assert_eq!(CheckIn::decode(&raw).unwrap_err().kind(), ErrorKind::TextUnprintable);
        c.system.cpu_model = Some(format!("CPU\r\n{}", "x".repeat(MAX_TEXT)));
        c.scrub();
        let back = CheckIn::decode(&c.encode().unwrap()).unwrap();
        assert!(back.system.cpu_model.unwrap().len() <= MAX_TEXT);
    }

    #[test]
    fn a_reversed_protocol_range_or_a_format_character_in_the_name_is_refused() {
        let mut c = sample();
        c.protocol = ProtocolRange { current: 1, min: 2 };
        assert_eq!(CheckIn::decode(&serde_json::to_vec(&c).unwrap()).unwrap_err().kind(), ErrorKind::CheckinInvalid);
        c.protocol = ProtocolRange { current: 0, min: 0 };
        assert_eq!(CheckIn::decode(&serde_json::to_vec(&c).unwrap()).unwrap_err().kind(), ErrorKind::CheckinInvalid);
        let mut c = sample();
        c.worker_name = Some("box\u{200D}1".into());
        assert_eq!(CheckIn::decode(&serde_json::to_vec(&c).unwrap()).unwrap_err().kind(), ErrorKind::TextUnprintable);
        c.scrub();
        assert!(CheckIn::decode(&c.encode().unwrap()).is_ok());
    }

    /// A check-in names the pass fields its worker reads; one from an older
    /// worker, without the list, reads none.
    #[test]
    fn pass_fields_travel_and_an_older_check_in_reads_none() {
        let c = sample();
        let back = CheckIn::decode(&c.encode().unwrap()).unwrap();
        assert_eq!(back.pass_fields, scryer_transcode_command::fields::ALL);
        let mut v = serde_json::to_value(&c).unwrap();
        v.as_object_mut().unwrap().remove("pass_fields");
        assert!(CheckIn::decode(&serde_json::to_vec(&v).unwrap()).unwrap().pass_fields.is_empty());
        // Nor does it run trials.
        assert!(c.trials);
        v.as_object_mut().unwrap().remove("trials");
        assert!(!CheckIn::decode(&serde_json::to_vec(&v).unwrap()).unwrap().trials);
        let mut bad = sample();
        bad.pass_fields.push("bit depth".into());
        assert_eq!(CheckIn::decode(&serde_json::to_vec(&bad).unwrap()).unwrap_err().kind(), ErrorKind::CheckinInvalid);
    }

    /// The handshake's signed facts decide; a check-in that repeats them
    /// differently is refused.
    #[test]
    fn a_check_in_that_disagrees_with_the_handshake_is_refused() {
        let c = sample();
        let accepted = |f: crate::version::HelloFacts, range| crate::handshake::Accepted {
            worker_id: "w".into(),
            name: String::new(),
            enrolled_now: false,
            protocol: 1,
            worker_range: range,
            facts: f,
        };
        let facts = crate::version::HelloFacts { worker_version: c.worker_version.clone(), platform: Platform::this_build(), distribution: c.distribution };
        let raw = c.encode().unwrap();
        assert!(CheckIn::decode_for(&raw, &accepted(facts.clone(), ProtocolRange::OURS)).is_ok());
        let wider = ProtocolRange { current: ProtocolRange::OURS.current + 1, min: 1 };
        assert_eq!(CheckIn::decode_for(&raw, &accepted(facts.clone(), wider)).unwrap_err().kind(), ErrorKind::CheckinMismatch);
        let older = crate::version::HelloFacts { worker_version: Semver::parse("0.0.1").unwrap(), ..facts.clone() };
        assert_eq!(CheckIn::decode_for(&raw, &accepted(older, ProtocolRange::OURS)).unwrap_err().kind(), ErrorKind::CheckinMismatch);
        let other = crate::version::HelloFacts { distribution: Distribution::Standalone, ..facts };
        assert_eq!(CheckIn::decode_for(&raw, &accepted(other, ProtocolRange::OURS)).unwrap_err().kind(), ErrorKind::CheckinMismatch);
    }

    pub(crate) fn sample() -> CheckIn {
        let p = Platform::this_build();
        CheckIn {
            rev: 1,
            worker_name: Some("Fixture Worker".into()),
            worker_version: Semver::this_build(),
            protocol: ProtocolRange::OURS,
            distribution: Distribution::Container,
            runtime: Runtime { kind: RuntimeKind::Container, evidence: RuntimeEvidence::ContainerImage },
            system: System {
                os: p.os,
                os_name: Some("Fixture OS".into()),
                os_version: Some("1".into()),
                kernel: None,
                arch: p.arch,
                cpu_model: Some("Fixture CPU".into()),
                cpu_threads: 8,
                memory_total_bytes: Some(1 << 34),
                memory_limit_bytes: None,
            },
            ffmpeg: Ffmpeg {
                found: true,
                version: Some("ffmpeg version n8.1".into()),
                release: Some(FfmpegRelease { major: 8, minor: 1 }),
                fork: None,
                source: FfmpegSource::Bundled,
                encoders: vec!["libsvtav1".into(), "libopus".into()],
                capabilities: FfmpegCapabilities::default(),
            },
            hardware: Hardware {
                hwaccels: vec!["vaapi".into()],
                devices: vec![GpuDevice {
                    families: vec![HwFamily::Vaapi],
                    vendor: GpuVendor::Intel,
                    vendor_id: Some(0x8086),
                    device_id: Some(0x56a0),
                    driver: Some("i915".into()),
                    encoders: vec!["hevc_vaapi".into()],
                    decoders: vec![],
                    ..GpuDevice::new("gpu0")
                }],
                probes: vec![
                    HwProbe { kind: ProbeKind::Encode, name: "hevc_vaapi".into(), family: HwFamily::Vaapi, device: Some("gpu0".into()), failure: None },
                    HwProbe {
                        kind: ProbeKind::Encode,
                        name: "av1_vaapi".into(),
                        family: HwFamily::Vaapi,
                        device: Some("gpu0".into()),
                        failure: Some(ProbeFailure::ExitedNonZero),
                    },
                ],
                encoder_depths: vec![EncoderDepths {
                    encoder: "hevc_vaapi".into(),
                    family: HwFamily::Vaapi,
                    device: Some("gpu0".into()),
                    bit_depths: vec![8, 10],
                    ten_bit_failure: None,
                    constant_quality: true,
                    quality_failure: None,
                }],
            },
            hardware_only: false,
            cache_ram_cap_bytes: 1 << 30,
            scratch: ScratchConfig { label: Some("fast-ssd".into()), floor_bytes: 10 << 30 },
            pass_fields: scryer_transcode_command::fields::ALL.iter().map(|f| f.to_string()).collect(),
            trials: true,
            optical: None,
            optical_off: false,
            key_files_held: None,
            status: Status {
                checkin_rev: 1,
                seq: StatusSeq(4),
                uptime_s: 3,
                memory_available_bytes: Some(1 << 33),
                scratch: ScratchStatus {
                    total_bytes: Some(1 << 40),
                    free_bytes: Some(1 << 39),
                    below_floor: false,
                    spill_bytes: 0,
                    kept_bytes: 0,
                    write_test: Some(WriteTest { age_s: 3, failure: None }),
                },
                probes_age_s: Some(3),
                job: JobState::Idle,
                jobs: vec![],
                health: vec![],
                parked_jobs: vec![],
                parked_total: 0,
            },
        }
    }

    /// What a full distribution ffmpeg lists, rounded up: counts and text
    /// lengths above those of a stock 8.x build with every library enabled.
    fn full_capabilities() -> FfmpegCapabilities {
        let codec = |i: usize, kind| CodecEntry {
            name: format!("codec_name_{i:04}_vaapi"),
            kind,
            frame_threads: true,
            slice_threads: i.is_multiple_of(2),
            experimental: i.is_multiple_of(7),
            hardware: i.is_multiple_of(5),
            family: i.is_multiple_of(5).then_some(HwFamily::Vaapi),
            codec: Some(format!("codec{i}")),
            description: format!("A long codec description for people, number {i}, as ffmpeg prints it (codec codec{i})"),
        };
        let names = |n: usize, what: &str| (0..n).map(|i| format!("{what}_{i:04}_name")).collect::<Vec<_>>();
        let detail = |e: scryer_transcode_command::VideoEncoder| VideoEncoderDetail {
            name: format!("{e:?}").to_lowercase(),
            encoder: e,
            hardware: e.family().is_some(),
            hardware_devices: vec!["vaapi".into(), "cuda".into()],
            pixel_formats: names(40, "yuv420p10le"),
            bit_depths: vec![8, 10, 12],
            profiles: names(8, "main10"),
            dolby_vision: true,
        };
        FfmpegCapabilities {
            decoders: (0..800).map(|i| codec(i, MediaKind::Video)).collect(),
            encoders: (0..400).map(|i| codec(i, MediaKind::Audio)).collect(),
            video_encoders: scryer_transcode_command::VideoEncoder::ALL.into_iter().map(detail).collect(),
            demuxers: names(600, "demuxer"),
            muxers: names(300, "muxer"),
            filters: names(800, "filter"),
            bitstream_filters: names(100, "bsf"),
            input_protocols: names(80, "in"),
            output_protocols: names(80, "out"),
            build: FfmpegBuild {
                configuration: names(300, "--enable-feature"),
                libraries: (0..8)
                    .map(|i| LibraryVersion { name: format!("libav{i}"), built: Some(LibVersion { major: 62, minor: 28, micro: 101 }), linked: None })
                    .collect(),
                licence: Licence::Gpl3OrLater,
                compiler: Some("gcc 14.2.0 (Debian 14.2.0-19)".into()),
            },
            unavailable: vec![Listing::EncoderHelp],
        }
    }

    /// A full listing fits the check-in bound many times over, and the
    /// heartbeat carries none of it.
    #[test]
    fn a_full_ffmpeg_listing_fits_the_check_in_many_times_over() {
        let mut c = sample();
        c.ffmpeg.capabilities = full_capabilities();
        let b = c.encode().unwrap();
        assert!(b.len() * 16 < MAX_CHECKIN, "{} bytes", b.len());
        assert_eq!(CheckIn::decode(&b).unwrap(), c);
        let h = Heartbeat { seq: 1, status: c.status.clone() };
        assert!(h.encode().unwrap().len() < 1024);
    }

    /// Capabilities from an older worker (none) or a newer one (values
    /// this build does not know) decode.
    #[test]
    fn capabilities_decode_across_versions() {
        let mut old = serde_json::to_value(sample()).unwrap();
        old["ffmpeg"].as_object_mut().unwrap().remove("capabilities");
        old["hardware"].as_object_mut().unwrap().remove("hwaccels");
        old["hardware"]["devices"] = serde_json::json!([{"id": "gpu0", "families": ["vaapi"]}]);
        let c = CheckIn::decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(c.ffmpeg.capabilities, FfmpegCapabilities::default());
        assert_eq!(c.hardware.devices[0], GpuDevice { families: vec![HwFamily::Vaapi], ..GpuDevice::new("gpu0") });
        let mut new = sample();
        new.ffmpeg.capabilities = full_capabilities();
        let mut v = serde_json::to_value(new).unwrap();
        let caps = &mut v["ffmpeg"]["capabilities"];
        caps["decoders"][0]["kind"] = "hologram".into();
        caps["decoders"][0]["family"] = "npu".into();
        caps["decoders"][1] = serde_json::json!({"name": "minimal"});
        caps["video_encoders"][0]["encoder"] = "vvc_npu".into();
        caps["video_encoders"][1] = serde_json::json!({});
        caps["build"]["licence"] = "gpl4".into();
        caps["unavailable"] = serde_json::json!(["teleport"]);
        caps["field_from_the_future"] = 1.into();
        v["hardware"]["devices"][0]["vendor"] = "newco".into();
        let c = CheckIn::decode(&serde_json::to_vec(&v).unwrap()).unwrap();
        let caps = &c.ffmpeg.capabilities;
        assert_eq!((caps.decoders[0].kind, caps.decoders[0].family), (MediaKind::Unknown, Some(HwFamily::Unknown)));
        assert_eq!(caps.decoders[1], CodecEntry { name: "minimal".into(), ..Default::default() });
        assert_eq!(caps.video_encoders[0].encoder, scryer_transcode_command::VideoEncoder::Unknown);
        assert_eq!(caps.video_encoders[1].encoder, scryer_transcode_command::VideoEncoder::Unknown);
        assert_eq!(caps.build.licence, Licence::Unknown);
        assert_eq!(caps.unavailable, [Listing::Unknown]);
        assert_eq!(c.hardware.devices[0].vendor, GpuVendor::Unknown);
    }

    #[test]
    fn listed_text_is_scrubbed_before_sending() {
        let mut c = sample();
        c.ffmpeg.capabilities.decoders.push(CodecEntry { name: "x".into(), description: "bad\u{202E}text".into(), ..Default::default() });
        c.scrub();
        assert!(crate::text::is_clean(&c.ffmpeg.capabilities.decoders[0].description));
        assert_eq!(GpuVendor::from_pci(0x10de), GpuVendor::Nvidia);
        assert_eq!(GpuVendor::from_pci(0x1234), GpuVendor::Unknown);
    }

    #[test]
    fn check_ins_round_trip_and_bounds_hold_on_both_sides() {
        let c = sample();
        assert_eq!(CheckIn::decode(&c.encode().unwrap()).unwrap(), c);
        let mut big = sample();
        big.ffmpeg.encoders = vec!["x".into(); MAX_ENCODERS + 1];
        assert_eq!(big.encode().unwrap_err().kind(), ErrorKind::CheckinInvalid);
        let raw = serde_json::to_vec(&big).unwrap();
        assert_eq!(CheckIn::decode(&raw).unwrap_err().kind(), ErrorKind::CheckinInvalid, "the accepting side checks too");
        let mut long = sample();
        long.system.cpu_model = Some("x".repeat(MAX_TEXT + 1));
        assert!(CheckIn::decode(&serde_json::to_vec(&long).unwrap()).is_err());
        let mut path = sample();
        path.hardware.devices[0].id = "/dev/dri/renderD128".into();
        assert!(CheckIn::decode(&serde_json::to_vec(&path).unwrap()).is_err(), "device paths are not ids");
        let mut label = sample();
        label.scratch.label = Some("/srv/scratch".into());
        assert!(CheckIn::decode(&serde_json::to_vec(&label).unwrap()).is_err(), "a label is not a path");
        assert_eq!(CheckIn::decode(&vec![b' '; MAX_CHECKIN + 1]).unwrap_err().kind(), ErrorKind::BodyTooLarge);
        let mut stale = sample();
        stale.status.checkin_rev = 2;
        assert!(CheckIn::decode(&serde_json::to_vec(&stale).unwrap()).is_err());
    }

    #[test]
    fn heartbeats_stay_small() {
        let mut s = sample().status;
        s.job = JobState::Running { job: "job_1".into(), run: Some(2) };
        s.health = assess(&HealthInputs {
            ffmpeg_found: false,
            write_failure: Some(WriteFailure { stage: WriteStage::Sync, io: IoKind::StorageFull }),
            free_bytes: Some(1),
            floor_bytes: 2,
            clock: Some(ClockReading { offset_ms: -900_000, uncertainty_ms: 10 }),
            ..Default::default()
        });
        let h = Heartbeat { seq: 1, status: s };
        let b = h.encode().unwrap();
        assert!(b.len() < 1024, "{} bytes", b.len());
        assert_eq!(Heartbeat::decode(&b).unwrap(), h);
        let mut bad_job = h.clone();
        bad_job.status.job = JobState::Running { job: "../x".into(), run: None };
        assert!(Heartbeat::decode(&serde_json::to_vec(&bad_job).unwrap()).is_err());
        assert_eq!(Heartbeat::decode(&vec![b' '; MAX_HEARTBEAT + 1]).unwrap_err().kind(), ErrorKind::BodyTooLarge);
    }

    /// The most parked jobs, each with the longest id, fit a heartbeat and a
    /// check-in; one more, or an id that is not one, is refused.
    #[test]
    fn parked_jobs_fit_and_are_checked() {
        let ids: Vec<String> = (0..MAX_PARKED_JOBS).map(|i| format!("{i:0>width$}", width = crate::api::MAX_ID)).collect();
        let mut h = Heartbeat { seq: 1, status: sample().status };
        h.status.parked_jobs = ids.clone();
        h.status.parked_total = 70;
        assert_eq!(Heartbeat::decode(&h.encode().unwrap()).unwrap(), h);
        let mut c = sample();
        c.status.parked_jobs = ids;
        assert_eq!(CheckIn::decode(&c.encode().unwrap()).unwrap(), c);
        let mut more = h.clone();
        more.status.parked_jobs.push("one_more".into());
        assert_eq!(more.encode().unwrap_err().kind(), ErrorKind::CheckinInvalid);
        let mut bad = h;
        bad.status.parked_jobs = vec!["../x".into()];
        assert!(Heartbeat::decode(&serde_json::to_vec(&bad).unwrap()).is_err());
    }

    #[test]
    fn messages_from_a_newer_worker_decode() {
        let mut v = serde_json::to_value(sample()).unwrap();
        v["field_from_the_future"] = serde_json::json!({"x": 1});
        v["runtime"]["kind"] = "microvm".into();
        v["runtime"]["evidence"] = "hypervisor_leaf".into();
        v["ffmpeg"]["source"] = "network".into();
        v["hardware"]["probes"][0]["family"] = "npu".into();
        v["hardware"]["probes"][1]["failure"] = "thermal".into();
        v["status"]["job"] = serde_json::json!({"state": "draining", "until": 5});
        v["status"]["health"] = serde_json::json!([{"code": "WORKER_GPU_TOO_HOT", "celsius": 99}]);
        let c = CheckIn::decode(&serde_json::to_vec(&v).unwrap()).unwrap();
        assert_eq!(c.runtime, Runtime { kind: RuntimeKind::Unknown, evidence: RuntimeEvidence::Unknown });
        assert_eq!(c.ffmpeg.source, FfmpegSource::Unknown);
        let mut no_release = serde_json::to_value(sample()).unwrap();
        no_release["ffmpeg"].as_object_mut().unwrap().remove("release");
        assert_eq!(CheckIn::decode(&serde_json::to_vec(&no_release).unwrap()).unwrap().ffmpeg.release, None, "an older worker sends no release");
        assert_eq!(c.hardware.probes[0].family, HwFamily::Unknown);
        assert_eq!(c.hardware.probes[1].failure, Some(ProbeFailure::Unknown));
        assert_eq!(c.status.job, JobState::Unknown);
        assert_eq!(c.status.health[0].code, ProblemCode::Other("WORKER_GPU_TOO_HOT".into()));
        assert!(!c.status.health[0].code.blocks_jobs());
        // An older worker's check-in, without the optional fields.
        let mut old = serde_json::to_value(sample()).unwrap();
        for k in ["worker_name", "hardware", "hardware_only"] {
            old.as_object_mut().unwrap().remove(k);
        }
        old["status"] = serde_json::json!({"checkin_rev": 1, "uptime_s": 0});
        let c = CheckIn::decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert!(c.hardware.devices.is_empty() && c.status.health.is_empty() && c.status.job == JobState::Idle);
        // A problem code that is not a code is refused.
        assert!(serde_json::from_str::<Problem>(r#"{"code":"not a code"}"#).is_err());
    }

    fn healthy() -> HealthInputs {
        HealthInputs {
            ffmpeg_found: true,
            ffmpeg_release: Some(FFMPEG_FLOOR),
            software_encoders: 2,
            hardware_encoders: 0,
            floor_bytes: 100,
            free_bytes: Some(1000),
            ..Default::default()
        }
    }

    #[test]
    fn ffmpeg_releases_parse_from_version_lines() {
        let r = |l: &str| FfmpegRelease::from_version_line(l);
        assert_eq!(r("ffmpeg version 8.1.1 Copyright (c) 2000-2026"), Some(FfmpegRelease { major: 8, minor: 1 }));
        assert_eq!(r("ffmpeg version n9.1-10-g918444b930-20261204 Copyright"), Some(FfmpegRelease { major: 9, minor: 1 }));
        assert_eq!(r("ffmpeg version 8.0.1-3ubuntu2 Copyright"), Some(FfmpegRelease { major: 8, minor: 0 }));
        assert_eq!(r("ffmpeg version 7.1.2-Jellyfin Copyright"), Some(FfmpegRelease { major: 7, minor: 1 }));
        assert_eq!(r("ffmpeg version N-120000-g0123456789-20261204 Copyright"), None, "a git build has no release");
        assert_eq!(r("ffmpeg version 8 Copyright"), None);
        assert_eq!(r("ffplay version 8.1"), None);
        assert!(FfmpegRelease { major: 10, minor: 0 }.meets_floor());
        assert!(FfmpegRelease { major: 8, minor: 1 }.meets_floor());
        assert!(!FfmpegRelease { major: 8, minor: 0 }.meets_floor());
        assert!(!FfmpegRelease { major: 7, minor: 9 }.meets_floor());
    }

    #[test]
    fn ffmpeg_too_old() {
        let old = FfmpegRelease { major: 8, minor: 0 };
        let p = assess(&HealthInputs { ffmpeg_release: Some(old), ..healthy() });
        assert_eq!(p[0].code.code(), codes::FFMPEG_TOO_OLD);
        assert_eq!((p[0].ffmpeg_release, p[0].ffmpeg_floor), (Some(old), Some(FFMPEG_FLOOR)));
        assert!(p[0].code.blocks_jobs());
        let unknown = assess(&HealthInputs { ffmpeg_release: None, ..healthy() });
        assert_eq!((unknown[0].code.clone(), unknown[0].ffmpeg_release), (ProblemCode::FfmpegTooOld, None), "an unknown release is too old");
        assert!(assess(&HealthInputs { ffmpeg_release: Some(FfmpegRelease { major: 9, minor: 1 }), ..healthy() }).is_empty());
        assert_eq!(
            codes_of(&HealthInputs { ffmpeg_found: false, ffmpeg_release: None, ..healthy() }),
            [ProblemCode::FfmpegMissing],
            "missing is not also too old"
        );
    }

    fn codes_of(i: &HealthInputs) -> Vec<ProblemCode> {
        assess(i).into_iter().map(|p| p.code).collect()
    }

    #[test]
    fn healthy_has_no_problems() {
        assert!(assess(&healthy()).is_empty());
        assert!(assess(&HealthInputs { clock: Some(ClockReading { offset_ms: 299_000, uncertainty_ms: 0 }), ..healthy() }).is_empty());
    }

    #[test]
    fn scratch_not_writable() {
        let f = WriteFailure { stage: WriteStage::Create, io: IoKind::PermissionDenied };
        let p = assess(&HealthInputs { write_failure: Some(f), ..healthy() });
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].code.code(), codes::SCRATCH_NOT_WRITABLE);
        assert_eq!(p[0].write_failure, Some(f));
        assert!(p[0].code.blocks_jobs());
        assert_eq!(IoKind::from(std::io::ErrorKind::ReadOnlyFilesystem), IoKind::ReadOnly);
    }

    #[test]
    fn scratch_below_floor() {
        let p = assess(&HealthInputs { free_bytes: Some(99), ..healthy() });
        assert_eq!(p[0].code.code(), codes::SCRATCH_BELOW_FLOOR);
        assert_eq!((p[0].free_bytes, p[0].floor_bytes), (Some(99), Some(100)));
        assert!(p[0].code.blocks_jobs());
        assert!(assess(&HealthInputs { free_bytes: None, ..healthy() }).is_empty(), "unknown free space is not a problem by itself");
    }

    #[test]
    fn ffmpeg_missing() {
        assert_eq!(codes_of(&HealthInputs { ffmpeg_found: false, software_encoders: 0, ..healthy() }), [ProblemCode::FfmpegMissing]);
        assert!(ProblemCode::FfmpegMissing.blocks_jobs());
    }

    #[test]
    fn no_usable_encoder() {
        assert_eq!(codes_of(&HealthInputs { software_encoders: 0, ..healthy() }), [ProblemCode::NoUsableEncoder]);
        assert!(assess(&HealthInputs { software_encoders: 0, hardware_encoders: 1, ..healthy() }).is_empty());
    }

    #[test]
    fn hardware_only_without_hardware() {
        assert_eq!(codes_of(&HealthInputs { hardware_only: true, ..healthy() }), [ProblemCode::HardwareOnlyWithoutHardware]);
        assert!(assess(&HealthInputs { hardware_only: true, hardware_encoders: 1, ..healthy() }).is_empty());
        assert!(ProblemCode::HardwareOnlyWithoutHardware.blocks_jobs());
    }

    #[test]
    fn clock_skew() {
        let p = assess(&HealthInputs { clock: Some(ClockReading { offset_ms: -400_000, uncertainty_ms: 1000 }), ..healthy() });
        assert_eq!(p[0].code.code(), codes::CLOCK_SKEW);
        assert_eq!((p[0].skew_ms, p[0].bound_ms), (Some(-400_000), Some(MAX_CLOCK_SKEW_MS)));
        assert!(!p[0].code.blocks_jobs(), "a skewed clock is shown, not refused");
        // The round trip's uncertainty is allowed for.
        assert!(assess(&HealthInputs { clock: Some(ClockReading { offset_ms: 301_000, uncertainty_ms: 2000 }), ..healthy() }).is_empty());
    }

    #[test]
    fn a_worker_still_probing_says_so_and_nothing_its_probes_decide() {
        let unprobed = HealthInputs { probing: true, ffmpeg_found: false, software_encoders: 0, ..healthy() };
        assert_eq!(codes_of(&unprobed), [ProblemCode::Probing], "not missing ffmpeg, not without encoders");
        assert!(ProblemCode::Probing.blocks_jobs());
        let full = HealthInputs { free_bytes: Some(99), ..unprobed };
        assert_eq!(codes_of(&full), [ProblemCode::Probing, ProblemCode::ScratchBelowFloor], "free space is read, not probed");
    }

    #[test]
    fn source_guard_unavailable() {
        assert_eq!(codes_of(&HealthInputs { source_guard_failed: true, ..healthy() }), [ProblemCode::SourceGuardUnavailable]);
        assert!(ProblemCode::SourceGuardUnavailable.blocks_jobs());
    }

    #[test]
    fn a_paused_worker_says_so_beside_its_other_problems() {
        assert_eq!(codes_of(&HealthInputs { paused: true, ..healthy() }), [ProblemCode::Paused]);
        assert_eq!(codes_of(&HealthInputs { paused: true, free_bytes: Some(99), ..healthy() }), [ProblemCode::ScratchBelowFloor, ProblemCode::Paused]);
        assert!(ProblemCode::Paused.blocks_jobs());
        assert_eq!(ProblemCode::Paused.code(), "WORKER_PAUSED");
    }

    #[test]
    fn a_scratch_root_its_group_can_write_is_a_warning() {
        assert_eq!(codes_of(&HealthInputs { scratch_group_writable: true, ..healthy() }), [ProblemCode::ScratchGroupWritable]);
        assert!(!ProblemCode::ScratchGroupWritable.blocks_jobs());
        assert_eq!(ProblemCode::ScratchGroupWritable.code(), "WORKER_SCRATCH_GROUP_WRITABLE");
    }

    #[test]
    fn problem_codes_are_distinct_and_round_trip() {
        let mut all = codes::ALL.to_vec();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), ProblemCode::KNOWN.len());
        for k in ProblemCode::KNOWN {
            assert!(k.code().starts_with("WORKER_"));
            assert_eq!(ProblemCode::parse(k.code()).as_ref(), Some(k));
            assert_eq!(serde_json::from_str::<ProblemCode>(&serde_json::to_string(k).unwrap()).unwrap(), *k);
        }
    }
}
