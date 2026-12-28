//! What this worker's ffmpeg can do, proven rather than listed.
//!
//! `ffmpeg -encoders` lists what the build was configured with, not what
//! works on this machine. Every hardware encoder the worker would use gets a
//! real probe encode to a scratch file, and every hardware decode path a
//! probe decode whose frames must stay on the device; only probes that pass
//! count. A failure is typed from what the worker saw of the process (spawn,
//! exit status, time limit, output size), never from ffmpeg's log text.
//!
//! What the build lists is reported too, read from all its listings in
//! parallel and parsed by `scryer_transcode_link::listings`, the same
//! reader any other program uses for an ffmpeg it runs elsewhere. The
//! device probes here need this machine and stay in the worker. Probes and
//! listings run at start, on the slow recheck interval and on
//! `Push::Recheck`; never per heartbeat.

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use scryer_transcode_command::{Decode, Dialect, Hwaccel, Os, PassSpec, VideoEncode, VideoEncoder};
use scryer_transcode_link::checkin::{
    EncoderDepths, Ffmpeg, FfmpegSource, GpuDevice, GpuVendor, Hardware, HwProbe, MAX_DEVICES, MAX_PROBES, MediaKind, ProbeFailure, ProbeKind,
    VideoEncoderDetail,
};
use scryer_transcode_link::listings::{self, Assembled, Listings, MAX_LISTING, Output, Query, Read, Unavailable, Version};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

pub use scryer_transcode_link::listings::{SOFTWARE_AUDIO, SOFTWARE_VIDEO};
use scryer_transcode_link::messages::HwFamily;

/// Output codecs the core may ask for.
pub const OUTPUT_CODECS: &[&str] = &["av1", "hevc", "h264"];
/// Source codecs a hardware decode path is probed with.
pub const DECODE_CODECS: &[&str] = &["av1", "hevc", "h264"];
/// Bound on one probe run.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound on each listing (`-version`, `-encoders`, `-decoders`,
/// `-hwaccels`, `-demuxers`, `-muxers`, `-filters`, `-bsfs`, `-protocols`,
/// `-buildconf`, `-h encoder=<name>`).
pub const LIST_TIMEOUT: Duration = Duration::from_secs(15);
/// One second of 512x512 black, made by a source filter in the filter
/// graph: no input device or demuxer is involved.
const PROBE_SOURCE: &str = "color=c=black:s=512x512:r=25:d=1";
/// One second of a moving pattern, for decode samples.
const SAMPLE_SOURCE: &str = "testsrc2=s=256x144:r=24:d=1";
/// The H.264 decode sample, made ahead of time so no H.264 encoder is
/// needed: one second of `testsrc2` at 256x144, 24 fps, yuv420p, Main
/// profile, one key frame, no B-frames, its SEI removed, written
/// bit-exactly to Matroska (12 KiB). Remade with an ffmpeg that has
/// libx264:
///
/// ```text
/// ffmpeg -f lavfi -i testsrc2=s=256x144:r=24:d=1 -pix_fmt yuv420p \
///   -c:v libx264 -profile:v main -preset veryslow -crf 30 -g 24 -bf 0 \
///   -x264-params threads=1 -bsf:v filter_units=remove_types=6 \
///   -fflags +bitexact -flags:v +bitexact -map_metadata -1 \
///   -f matroska probe-h264.mkv
/// ```
const H264_SAMPLE: &[u8] = include_bytes!("../assets/probe-h264.mkv");

/// The environment ffmpeg keeps, and the command it is started with.
pub use scryer_transcode_run::process::{FFMPEG_ENV, ffmpeg_command};

pub struct Ran {
    pub success: bool,
    /// Standard output, at most [`MAX_LISTING`]` + 1` bytes.
    pub stdout: Vec<u8>,
}

impl Ran {
    /// What the listing reader takes.
    pub fn output(&self) -> Output<'_> {
        Output { success: self.success, stdout: &self.stdout }
    }
}

/// Run ffmpeg to completion within `timeout`; standard error is discarded.
/// At most [`MAX_LISTING`]` + 1` bytes of standard output are kept, so the
/// listing reader can tell an oversized listing apart; the rest is read and
/// dropped so ffmpeg is never stalled on a full pipe.
pub async fn run(ffmpeg: &Path, args: &[String], timeout: Duration) -> Result<Ran, ProbeFailure> {
    let mut child = ffmpeg_command(ffmpeg).args(args).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|_| ProbeFailure::SpawnFailed)?;
    // A probe is short and killed on drop; not tying it is not worth failing it.
    let _ = scryer_transcode_run::child::after_spawn(&child);
    let mut pipe = child.stdout.take();
    let finish = async {
        let mut stdout = Vec::new();
        if let Some(pipe) = pipe.as_mut() {
            (&mut *pipe).take(MAX_LISTING as u64 + 1).read_to_end(&mut stdout).await?;
            tokio::io::copy(pipe, &mut tokio::io::sink()).await?;
        }
        Ok::<_, std::io::Error>((child.wait().await?, stdout))
    };
    match tokio::time::timeout(timeout, finish).await {
        Err(_) => Err(ProbeFailure::Timeout),
        Ok(Err(_)) => Err(ProbeFailure::SpawnFailed),
        Ok(Ok((status, stdout))) => Ok(Ran { success: status.success(), stdout }),
    }
}

/// Bound on listing a pass source's streams ([`presence`]): ffmpeg reads
/// at most the pass's probe limits of it.
pub const PRESENCE_TIMEOUT: Duration = Duration::from_secs(120);

/// How much of ffmpeg's log is taken at a time.
const PRESENCE_PART: usize = 16 * 1024;

/// How much of one log line is kept; the rest of a longer line is dropped.
/// What a stream or input line says of it comes first.
const PRESENCE_LINE: usize = 4 * 1024;

/// What the log of `scryer_transcode_command::translate_presence`'s command
/// said so far, read line by line, so the length of the log does not
/// matter. It holds one line, which grows up to [`PRESENCE_LINE`], and the
/// ids found, as many as the streams ffmpeg opens.
#[derive(Default)]
struct PresenceLog {
    line: Vec<u8>,
    /// The input was opened: ffmpeg lists its streams only then.
    opened: bool,
    ids: Vec<u32>,
}

impl PresenceLog {
    fn take(&mut self, mut part: &[u8]) {
        while let Some(end) = part.iter().position(|b| *b == b'\n') {
            let (rest_of_line, after) = part.split_at(end);
            self.keep(rest_of_line);
            self.end_line();
            part = after.get(1..).unwrap_or_default();
        }
        self.keep(part);
    }

    fn keep(&mut self, text: &[u8]) {
        let room = PRESENCE_LINE.saturating_sub(self.line.len());
        self.line.extend_from_slice(text.get(..room).unwrap_or(text));
    }

    fn end_line(&mut self) {
        self.opened |= self.line.starts_with(b"Input #0,");
        for id in scryer_transcode_command::present_streams(&self.line) {
            if !self.ids.contains(&id) {
                self.ids.push(id);
            }
        }
        self.line.clear();
    }
}

/// The stream ids ffmpeg finds in a pass's source, from
/// `scryer_transcode_command::translate_presence`'s command run to its end
/// within [`PRESENCE_TIMEOUT`]. ffmpeg exits non-zero, as the command has
/// no output; what counts is the stream list it logged, read whole
/// ([`PresenceLog`]). A log without an opened input lists nothing, which
/// says nothing of the source: that is a failure, never an empty list.
/// `started` is given ffmpeg's pid as soon as it runs: the worker's
/// loopback link serves a source only to the ffmpeg registered for it.
pub async fn presence(ffmpeg: &Path, args: &[String], started: impl FnOnce(u32)) -> Result<Vec<u32>, ProbeFailure> {
    let mut command = ffmpeg_command(ffmpeg);
    command.args(args).stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = scryer_transcode_run::process::start(&mut command).map_err(|_| ProbeFailure::SpawnFailed)?;
    if let Some(pid) = child.id() {
        started(pid);
    }
    let mut pipe = child.stderr.take();
    let finish = async {
        let mut log = PresenceLog::default();
        if let Some(pipe) = pipe.as_mut() {
            let mut part = Vec::with_capacity(PRESENCE_PART);
            while pipe.read_buf(&mut part).await? > 0 {
                log.take(&part);
                part.clear();
            }
            // A last line without its end.
            log.end_line();
        }
        Ok::<_, std::io::Error>((child.wait().await?, log))
    };
    match tokio::time::timeout(PRESENCE_TIMEOUT, finish).await {
        Err(_) => Err(ProbeFailure::Timeout),
        Ok(Err(_)) => Err(ProbeFailure::SpawnFailed),
        Ok(Ok((_, log))) if log.opened => Ok(log.ids),
        Ok(Ok((status, _))) if status.success() => Err(ProbeFailure::NoOutput),
        Ok(Ok(_)) => Err(ProbeFailure::ExitedNonZero),
    }
}

/// Why a read of a source's fields ([`field_read`]) gave no samples.
#[derive(Debug)]
pub enum FieldReadStop {
    /// The pass was cancelled (the core's cancel, a replaced job or the
    /// worker's shutdown); ffmpeg was ended.
    Cancelled,
    /// The scan's deadline passed; ffmpeg was ended.
    OutOfTime,
    /// ffmpeg did not start, exited non-zero, or its output could not be
    /// read; or the source could not be read to it.
    Failed(ProbeFailure),
}

/// How long an ended field read's ffmpeg has to exit after it is killed.
/// A killed process exits at once; this bounds only a wait that would
/// otherwise have none.
const FIELD_READ_REAP: Duration = Duration::from_secs(10);

/// How much of a field read's output is taken at a time.
const FIELD_READ_PART: usize = 16 * 1024;

/// The `metadata` print of one `scryer_transcode_command::translate_field_scan`
/// or `scryer_transcode_command::translate_menu_text` command run to its
/// end; at most `keep` bytes are kept and the rest dropped so ffmpeg never stalls on a full pipe. A read that
/// ends early (the source ends) is kept: its counts say how far it got.
/// It ends as [`field_read_to`] does.
pub async fn field_read(
    ffmpeg: &Path,
    args: &[String],
    keep: usize,
    route: Option<&crate::loopback::RouteHandle>,
    cancel: &CancellationToken,
    deadline: tokio::time::Instant,
) -> Result<Vec<u8>, FieldReadStop> {
    let mut out = Vec::new();
    field_read_to(ffmpeg, args, route, cancel, deadline, |print| {
        out.extend_from_slice(&print[..print.len().min(keep.saturating_sub(out.len()))]);
        ControlFlow::Continue(())
    })
    .await?;
    Ok(out)
}

/// `args` run by `ffmpeg` in the folder `dir`, which it writes its files to.
/// It ends as [`field_read_to`] does.
pub async fn made_in(ffmpeg: &Path, args: &[String], dir: &Path, cancel: &CancellationToken, deadline: tokio::time::Instant) -> Result<(), FieldReadStop> {
    let mut command = ffmpeg_command(ffmpeg);
    command.args(args).current_dir(dir);
    run_to(command, None, cancel, deadline, |_| ControlFlow::Continue(())).await
}

/// The output of one field read's command, given to `take` as it arrives,
/// to its end or until `take` breaks: ffmpeg is then ended and the read is
/// done.
///
/// The read races `cancel` and `deadline`, checked first and in that
/// order. Either ends ffmpeg: it is killed and waited for (within
/// [`FIELD_READ_REAP`]) before this returns, so no read outlives its pass.
/// Every branch of the race is cancel-safe: the token and the timer hold
/// nothing, and what `take` was given is thrown away whenever it loses,
/// since only a whole read is a sample.
///
/// A source served over the loopback answers only the ffmpeg its `route`
/// names: this read's, from its start until the next read or the pass's
/// ffmpeg takes the route over.
pub async fn field_read_to(
    ffmpeg: &Path,
    args: &[String],
    route: Option<&crate::loopback::RouteHandle>,
    cancel: &CancellationToken,
    deadline: tokio::time::Instant,
    take: impl FnMut(&[u8]) -> ControlFlow<()>,
) -> Result<(), FieldReadStop> {
    let mut command = ffmpeg_command(ffmpeg);
    command.args(args);
    run_to(command, route, cancel, deadline, take).await
}

/// [`field_read_to`] with its command made.
async fn run_to(
    mut command: tokio::process::Command,
    route: Option<&crate::loopback::RouteHandle>,
    cancel: &CancellationToken,
    deadline: tokio::time::Instant,
    mut take: impl FnMut(&[u8]) -> ControlFlow<()>,
) -> Result<(), FieldReadStop> {
    if let Some(route) = route {
        route.starting();
    }
    command.stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = scryer_transcode_run::process::start(&mut command).map_err(|_| FieldReadStop::Failed(ProbeFailure::SpawnFailed))?;
    if let (Some(route), Some(pid)) = (route, child.id()) {
        route.set_pid(pid);
    }
    let mut pipe = child.stdout.take();
    let ended = {
        let finish = async {
            if let Some(pipe) = pipe.as_mut() {
                let mut part = Vec::with_capacity(FIELD_READ_PART);
                while pipe.read_buf(&mut part).await? > 0 {
                    if take(&part).is_break() {
                        return Ok(None);
                    }
                    part.clear();
                }
            }
            Ok::<_, std::io::Error>(Some(child.wait().await?))
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(FieldReadStop::Cancelled),
            _ = tokio::time::sleep_until(deadline) => Err(FieldReadStop::OutOfTime),
            ended = finish => match ended {
                // A read that failed is no evidence of no frames.
                // A source that stopped short made the read end early.
                Ok(_) if route.is_some_and(|r| r.source_failed()) => Err(FieldReadStop::Failed(ProbeFailure::NoOutput)),
                Ok(None) => Ok(None),
                Ok(Some(status)) if status.success() => Ok(Some(status)),
                Ok(Some(_)) => Err(FieldReadStop::Failed(ProbeFailure::ExitedNonZero)),
                Err(_) => Err(FieldReadStop::Failed(ProbeFailure::SpawnFailed)),
            },
        }
    };
    if !matches!(ended, Ok(Some(_))) {
        let _ = child.start_kill();
        let _ = tokio::time::timeout(FIELD_READ_REAP, child.wait()).await;
    }
    ended.map(|_| ())
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// What the probes found. `devices` maps the ids given in the check-in to
/// device paths; only devices with a passing probe are in `proven`.
#[derive(Debug, Clone, Default)]
pub struct Probed {
    pub ffmpeg: Option<Ffmpeg>,
    pub hardware: Hardware,
    pub proven: HashMap<String, String>,
    /// Video encoders (software listed, hardware proven) the worker can run.
    pub software_video: usize,
    pub hardware_video: usize,
    /// Device-side conversions (to P010, and to NV12 for H.264) that ran
    /// here.
    pub conversions: Vec<DeviceConversion>,
}

/// Run one listing; `None` when ffmpeg did not start or ran past
/// [`LIST_TIMEOUT`].
async fn listing(ffmpeg: &Path, query: Query) -> Option<Ran> {
    run(ffmpeg, &query.args(), LIST_TIMEOUT).await.ok()
}

fn output(ran: &Option<Ran>) -> Option<Output<'_>> {
    ran.as_ref().map(Ran::output)
}

/// Each `-h encoder=<name>` query, all at once.
async fn encoder_help(ffmpeg: &Path, queries: Vec<Query>) -> Vec<Read<Option<VideoEncoderDetail>>> {
    let mut set = tokio::task::JoinSet::new();
    for query in queries {
        let ffmpeg = ffmpeg.to_path_buf();
        set.spawn(async move { listings::read_encoder_help(query, output(&listing(&ffmpeg, query).await)) });
    }
    let mut out = Vec::new();
    while let Some(r) = set.join_next().await {
        out.push(r.unwrap_or(Err(Unavailable::NotRun)));
    }
    out
}

/// What the build lists, read from all its listings at once, then the
/// detail of each video encoder a pass may name, at once.
async fn read_listings(ffmpeg: &Path, source: FfmpegSource, version: &Version, dialect: Option<&Dialect>) -> Assembled {
    let (encoders, decoders, hwaccels, demuxers, muxers, filters, bsfs, protocols, buildconf) = tokio::join!(
        listing(ffmpeg, Query::Encoders),
        listing(ffmpeg, Query::Decoders),
        listing(ffmpeg, Query::Hwaccels),
        listing(ffmpeg, Query::Demuxers),
        listing(ffmpeg, Query::Muxers),
        listing(ffmpeg, Query::Filters),
        listing(ffmpeg, Query::BitstreamFilters),
        listing(ffmpeg, Query::Protocols),
        listing(ffmpeg, Query::BuildConf),
    );
    let encoders = listings::read_encoders(output(&encoders));
    let queries = encoders.as_ref().map_or_else(|_| Vec::new(), |e| listings::encoder_help_queries(dialect, e));
    let encoder_help = encoder_help(ffmpeg, queries).await;
    let read = Listings {
        encoders,
        decoders: listings::read_decoders(output(&decoders)),
        hwaccels: listings::read_hwaccels(output(&hwaccels)),
        demuxers: listings::read_demuxers(output(&demuxers)),
        muxers: listings::read_muxers(output(&muxers)),
        filters: listings::read_filters(output(&filters)),
        bitstream_filters: listings::read_bitstream_filters(output(&bsfs)),
        protocols: listings::read_protocols(output(&protocols)),
        build_configuration: listings::read_build_configuration(output(&buildconf)),
        encoder_help,
    };
    listings::assemble(source, version, read)
}

/// The PCI identity and kernel driver of a render node, from sysfs. Fields
/// the system does not show stay empty.
fn identify(dev: &mut GpuDevice, node: &str) {
    let Some(name) = Path::new(node).file_name() else { return };
    let sys = Path::new("/sys/class/drm").join(name).join("device");
    let hex = |f: &str| std::fs::read_to_string(sys.join(f)).ok().and_then(|s| u16::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok());
    dev.vendor_id = hex("vendor");
    dev.device_id = hex("device");
    dev.vendor = dev.vendor_id.map_or(GpuVendor::Unknown, GpuVendor::from_pci);
    dev.driver = std::fs::read_link(sys.join("driver")).ok().and_then(|t| t.file_name().map(|n| n.to_string_lossy().into_owned()));
}

/// The maker whose hardware a family runs on, when the family has one.
fn family_vendor(family: HwFamily) -> GpuVendor {
    match family {
        HwFamily::Qsv => GpuVendor::Intel,
        HwFamily::Nvenc => GpuVendor::Nvidia,
        HwFamily::Videotoolbox => GpuVendor::Apple,
        HwFamily::Amf => GpuVendor::Amd,
        HwFamily::Vaapi | HwFamily::Vulkan | HwFamily::Unknown => GpuVendor::Unknown,
    }
}

/// The id of the row for a family probed with no device.
fn family_row_id(family: HwFamily) -> Option<&'static str> {
    Some(match family {
        HwFamily::Vaapi => "vaapi",
        HwFamily::Qsv => "qsv",
        HwFamily::Nvenc => "nvenc",
        HwFamily::Videotoolbox => "videotoolbox",
        HwFamily::Vulkan => "vulkan",
        HwFamily::Amf => "amf",
        HwFamily::Unknown => return None,
    })
}

/// List what passed with no device: NVENC, VideoToolbox, Vulkan and AMF
/// probe without a render node everywhere, and Quick Sync does off Linux;
/// VAAPI never does ([`needs_node`]). A family goes on the one found device
/// of its maker; with none or several, it gets a row of its own, named for
/// the family, that is no render node.
fn list_deviceless(devices: &mut Vec<GpuDevice>, probes: &[HwProbe]) {
    for pr in probes.iter().filter(|p| p.passed() && p.device.is_none()) {
        let vendor = family_vendor(pr.family);
        let mut of_vendor = devices.iter().enumerate().filter(|(_, d)| vendor != GpuVendor::Unknown && d.vendor == vendor && d.vendor_id.is_some());
        let at = match (of_vendor.next(), of_vendor.next()) {
            (Some((at, _)), None) => at,
            _ => {
                let Some(id) = family_row_id(pr.family) else { continue };
                match devices.iter().position(|d| d.id == id) {
                    Some(at) => at,
                    None if devices.len() < MAX_DEVICES => {
                        let mut row = GpuDevice::new(id);
                        row.vendor = vendor;
                        devices.push(row);
                        devices.len() - 1
                    }
                    None => continue,
                }
            }
        };
        let d = &mut devices[at];
        if !d.families.contains(&pr.family) {
            d.families.push(pr.family);
        }
        let list = if pr.kind == ProbeKind::Encode { &mut d.encoders } else { &mut d.decoders };
        if !list.contains(&pr.name) {
            list.push(pr.name.clone());
        }
    }
}

/// Render nodes for VAAPI and QSV: `/dev/dri/renderD*`, sorted, given ids
/// `gpu0`, `gpu1`, ...
pub fn render_nodes() -> Vec<(String, String)> {
    let mut nodes: Vec<String> = std::fs::read_dir("/dev/dri")
        .map(|rd| rd.flatten().map(|e| e.path().to_string_lossy().into_owned()).filter(|p| p.contains("renderD")).collect())
        .unwrap_or_default();
    nodes.sort();
    nodes.truncate(MAX_DEVICES);
    nodes.into_iter().enumerate().map(|(i, p)| (format!("gpu{i}"), p)).collect()
}

/// Whether a family is reached through a render node on `os`. Quick Sync is
/// on Linux, where it runs over VAAPI; elsewhere it finds its own device.
fn needs_node(f: HwFamily, os: Os) -> bool {
    match f {
        HwFamily::Vaapi => true,
        HwFamily::Qsv => match os {
            Os::Linux => true,
            Os::Macos | Os::Windows | Os::Unknown => false,
        },
        HwFamily::Nvenc | HwFamily::Videotoolbox | HwFamily::Vulkan | HwFamily::Amf | HwFamily::Unknown => false,
    }
}

/// The family whose passes decode through the listed hwaccel `accel` on
/// `os`, if the worker knows one. D3D11VA decodes on any maker's GPU, so it
/// is AMF's only where one of AMF's encoders is `proven`: a pass decodes
/// through it for those alone.
fn decode_family(accel: &str, os: Os, proven: &[ProvenEncoder]) -> Option<HwFamily> {
    match accel {
        "vaapi" => Some(HwFamily::Vaapi),
        "qsv" => Some(HwFamily::Qsv),
        "cuda" => Some(HwFamily::Nvenc),
        "videotoolbox" => Some(HwFamily::Videotoolbox),
        "vulkan" => Some(HwFamily::Vulkan),
        "d3d11va" => match os {
            Os::Windows => proven.iter().any(|(_, family, _)| *family == HwFamily::Amf).then_some(HwFamily::Amf),
            Os::Linux | Os::Macos | Os::Unknown => None,
        },
        _ => None,
    }
}

/// Device set-up arguments and the filter that puts software frames on the
/// device, for a probe encode. Probes are composed by the worker itself and
/// never come from the core.
fn device_args(family: HwFamily, node: Option<&str>, depth: ProbeDepth) -> (Vec<String>, String) {
    let f = depth.format();
    match (family, node) {
        (HwFamily::Vaapi, Some(dev)) => (strings(&["-init_hw_device", &format!("vaapi=hw:{dev}"), "-filter_hw_device", "hw"]), format!("format={f},hwupload")),
        (HwFamily::Qsv, Some(dev)) => (
            strings(&["-init_hw_device", &format!("vaapi=va:{dev}"), "-init_hw_device", "qsv=hw@va", "-filter_hw_device", "hw"]),
            format!("format={f},hwupload=extra_hw_frames=64"),
        ),
        (HwFamily::Vulkan, _) => (strings(&["-init_hw_device", "vulkan=hw", "-filter_hw_device", "hw"]), format!("format={f},hwupload")),
        // The platform's own device, or a family that is not probed.
        (HwFamily::Vaapi | HwFamily::Qsv, None) | (HwFamily::Nvenc | HwFamily::Videotoolbox | HwFamily::Amf | HwFamily::Unknown, _) => {
            (vec![], format!("format={f}"))
        }
    }
}

/// The depth of the frames a probe encode is given: `nv12` or `p010le`,
/// the formats passes hand hardware encoders at 8 and 10 bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeDepth {
    Eight,
    Ten,
}

impl ProbeDepth {
    fn format(self) -> &'static str {
        match self {
            Self::Eight => "nv12",
            Self::Ten => "p010le",
        }
    }
}

pub fn probe_encode_args(encoder: &str, family: HwFamily, node: Option<&str>, depth: ProbeDepth, out: &Path) -> Vec<String> {
    encode_args(PROBE_SOURCE, encoder, family, node, depth, out)
}

fn encode_args(source: &str, encoder: &str, family: HwFamily, node: Option<&str>, depth: ProbeDepth, out: &Path) -> Vec<String> {
    let (dev, vf) = device_args(family, node, depth);
    let mut a = strings(&["-nostdin", "-hide_banner", "-v", "error", "-y"]);
    a.extend(dev);
    a.extend(strings(&["-filter_complex", &format!("{source},{vf}"), "-c:v", encoder]));
    if depth == ProbeDepth::Ten && encoder.starts_with("hevc_") {
        // Without it an encoder may write 8 bits from 10-bit frames
        // (VideoToolbox does when asked for `main`); with it, it fails.
        a.extend(strings(&["-profile:v", "main10"]));
    }
    if family == HwFamily::Nvenc {
        // Passes set these on every NVENC encode, and the encoder refuses
        // to open on a GPU without lookahead.
        a.extend(strings(&scryer_transcode_command::NVENC_QUALITY));
    }
    a.extend(strings(&["-f", "matroska"]));
    a.push(out.to_string_lossy().into_owned());
    a
}

/// The value a constant-quality probe encodes at: the middle of the
/// encoder's quality range, and 30 on NVENC's `-cq`.
fn quality_probe_value(encoder: VideoEncoder) -> Option<u8> {
    match encoder {
        VideoEncoder::HevcNvenc | VideoEncoder::Av1Nvenc | VideoEncoder::H264Nvenc => Some(30),
        e => e.quality_range().map(|r| ((u16::from(*r.start()) + u16::from(*r.end())) / 2) as u8),
    }
}

/// The constant-quality probe: the 8-bit probe encode with the options a
/// pass writes for the encoder's constant-quality mode. None for an
/// encoder without one.
pub fn probe_quality_args(encoder: VideoEncoder, name: &str, family: HwFamily, node: Option<&str>, out: &Path) -> Option<Vec<String>> {
    let quality = scryer_transcode_command::constant_quality_args(encoder, quality_probe_value(encoder)?)?;
    let mut a = encode_args(PROBE_SOURCE, name, family, node, ProbeDepth::Eight, out);
    let at = a.iter().position(|x| x == "-c:v")? + 2;
    a.splice(at..at, quality);
    Some(a)
}

/// Whether an encoder may encode 10 bits by what it lists: a 10-bit pixel
/// format, or only hardware surfaces (no depth of their own). An encoder
/// whose detail was not read is probed. H.264 encoders never are: passes
/// give them 8 bits only.
fn claims_ten(encoder: &str, detail: Option<&VideoEncoderDetail>) -> bool {
    !encoder.starts_with("h264_") && detail.is_none_or(|d| d.bit_depths.is_empty() || d.bit_depths.contains(&10))
}

fn file_len(p: &Path) -> u64 {
    std::fs::metadata(p).map_or(0, |m| m.len())
}

async fn probe_encode(ffmpeg: &Path, dir: &Path, encoder: &str, family: HwFamily, node: Option<(&str, &str)>, depth: ProbeDepth, os: Os) -> HwProbe {
    let out = dir.join(format!("enc-{encoder}-{}-{depth:?}.mkv", node.map_or("none", |n| n.0)));
    let _ = std::fs::remove_file(&out);
    let failure = if needs_node(family, os) && node.is_none() {
        Some(ProbeFailure::DeviceMissing)
    } else {
        match run(ffmpeg, &probe_encode_args(encoder, family, node.map(|n| n.1), depth, &out), PROBE_TIMEOUT).await {
            Err(f) => Some(f),
            Ok(r) if !r.success => Some(ProbeFailure::ExitedNonZero),
            Ok(_) if file_len(&out) == 0 => Some(ProbeFailure::NoOutput),
            Ok(_) => None,
        }
    };
    HwProbe { kind: ProbeKind::Encode, name: encoder.into(), family, device: node.map(|n| n.0.to_string()), failure }
}

/// Decode a sample on the device and require the frames to arrive there:
/// `hwdownload` only accepts hardware frames, so a silent fallback to
/// software decode fails the probe. The output must not be empty.
#[allow(clippy::too_many_arguments)]
async fn probe_decode(
    ffmpeg: &Path,
    dir: &Path,
    dialect: Option<&Dialect>,
    codec: &str,
    family: HwFamily,
    node: Option<(&str, &str)>,
    sample: &Path,
    os: Os,
) -> HwProbe {
    let out = dir.join(format!("dec-{codec}-{family:?}.mkv"));
    let _ = std::fs::remove_file(&out);
    let failure = match (dialect.and_then(|d| d.hwaccel(family)), needs_node(family, os) && node.is_none()) {
        (_, true) => Some(ProbeFailure::DeviceMissing),
        (None, _) => Some(ProbeFailure::Unknown),
        (Some(Hwaccel { name: accel, output_format: outfmt }), false) => {
            let mut a = strings(&["-nostdin", "-hide_banner", "-v", "error", "-y", "-hwaccel", accel]);
            if let Some((_, dev)) = node {
                a.extend(strings(&["-hwaccel_device", dev]));
            }
            a.extend(strings(&["-hwaccel_output_format", outfmt, "-i"]));
            a.push(sample.to_string_lossy().into_owned());
            a.extend(strings(&["-vf", "hwdownload,format=nv12", "-c:v", "rawvideo", "-f", "matroska"]));
            a.push(out.to_string_lossy().into_owned());
            match run(ffmpeg, &a, PROBE_TIMEOUT).await {
                Err(f) => Some(f),
                Ok(r) if !r.success => Some(ProbeFailure::ExitedNonZero),
                Ok(_) if file_len(&out) == 0 => Some(ProbeFailure::NoOutput),
                Ok(_) => None,
            }
        }
    };
    HwProbe { kind: ProbeKind::Decode, name: codec.into(), family, device: node.map(|n| n.0.to_string()), failure }
}

/// A family's device-side conversion that ran on this machine: decoded on
/// the device, converted there to `format` and encoded. `device` is the
/// render node id it ran on, for families that need one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceConversion {
    pub family: HwFamily,
    pub device: Option<String>,
    pub format: ConversionFormat,
}

/// What a device-side converter makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversionFormat {
    /// 10 bits, for a 10-bit pass: from an 8-bit sample, encoded by an
    /// encoder of the family proven at 10 bits.
    P010,
    /// 8 bits, for an H.264 pass: from a 10-bit sample where one can be
    /// made, encoded by an H.264 encoder of the family.
    Nv12,
}

impl ConversionFormat {
    fn pix_fmt(self) -> &'static str {
        match self {
            Self::P010 => "p010le",
            Self::Nv12 => "nv12",
        }
    }

    /// The format a hardware-decoded pass would have the family's
    /// converter make: NV12 for H.264, P010 for a 10-bit pass, none for a
    /// pass whose frames stay as decoded or are tone-mapped in memory.
    pub fn for_pass(v: &VideoEncode) -> Option<Self> {
        if v.tonemap.is_some() {
            None
        } else if v.encoder.codec() == Some(scryer_transcode_command::Codec::H264) {
            Some(Self::Nv12)
        } else if v.bit_depth == scryer_transcode_command::BitDepth::Ten {
            Some(Self::P010)
        } else {
            None
        }
    }
}

/// Frames a conversion probe encodes.
const CONVERSION_FRAMES: &str = "5";

/// The conversion probe for `family`, spelled as a pass that decodes on the
/// device spells it: the family's decode path with frames left on the
/// device, its converter to `format`, and `encoder`: for P010 one of the
/// family's encoders proven at 10 bits, for NV12 one of its H.264
/// encoders. None for a family without a converter or a decode path on
/// this OS.
pub fn conversion_args(
    dialect: &Dialect,
    family: HwFamily,
    format: ConversionFormat,
    encoder: &str,
    node: Option<&str>,
    sample: &Path,
    out: &Path,
) -> Option<Vec<String>> {
    let converter = dialect.device_format(family)?;
    let Hwaccel { name: accel, output_format } = dialect.hwaccel(family)?;
    let mut a = strings(&["-nostdin", "-hide_banner", "-v", "error", "-y", "-hwaccel", accel]);
    if let Some(dev) = node {
        a.extend(strings(&["-hwaccel_device", dev]));
    }
    a.extend(strings(&["-hwaccel_output_format", output_format, "-i"]));
    a.push(sample.to_string_lossy().into_owned());
    a.extend(strings(&["-frames:v", CONVERSION_FRAMES, "-vf", &format!("{converter}=format={}", format.pix_fmt()), "-c:v", encoder]));
    if format == ConversionFormat::P010 && encoder.starts_with("hevc_") {
        a.extend(strings(&["-profile:v", "main10"]));
    }
    if encoder.starts_with("h264_") {
        a.extend(strings(&["-profile:v", "high"]));
    }
    if family == HwFamily::Nvenc {
        a.extend(strings(&scryer_transcode_command::NVENC_QUALITY));
    }
    a.extend(strings(&["-f", "matroska"]));
    a.push(out.to_string_lossy().into_owned());
    Some(a)
}

/// The filter listing a pass is translated with: a family's device-side
/// converter stays only where its conversion probe passed for the family,
/// the device the pass decodes on and the format the pass converts to, so
/// every other pass converts in memory.
pub fn pass_filters(listed: &[String], dialect: &Dialect, spec: &PassSpec, proven: &[DeviceConversion]) -> Vec<String> {
    let pass = spec.video.as_ref().and_then(|v| match &v.decode {
        Decode::Hardware { device } => v.encoder.family().map(|f| (f, device.as_deref(), ConversionFormat::for_pass(v))),
        Decode::Software | Decode::Unknown => None,
    });
    let ran = |f: HwFamily| {
        pass.is_some_and(|(family, device, format)| {
            family == f && proven.iter().any(|c| c.family == f && c.device.as_deref() == device && Some(c.format) == format)
        })
    };
    let unproven: Vec<&str> = HwFamily::ALL.into_iter().filter(|f| !ran(*f)).filter_map(|f| dialect.device_format(f)).collect();
    listed.iter().filter(|name| !unproven.contains(&name.as_str())).cloned().collect()
}

/// Run each family's conversion probes once per device and format: to
/// P010 with an encoder of the family proven at 10 bits there, from the
/// 8-bit H.264 sample; to NV12 with an H.264 encoder of the family, from a
/// 10-bit HEVC sample when `encoders` lists libx265 (else the H.264
/// sample). A failure leaves the family's encoders as proven as they were;
/// its passes convert in memory.
async fn probe_conversions(
    ffmpeg: &Path,
    dir: &Path,
    dialect: &Dialect,
    depths: &[EncoderDepths],
    nodes: &[(String, String)],
    encoders: &[String],
) -> Vec<DeviceConversion> {
    let mut tried: Vec<(HwFamily, Option<String>, ConversionFormat)> = Vec::new();
    let mut passed = Vec::new();
    let Some(eight) = make_sample(ffmpeg, dir, "h264", &[], &[]).await else { return passed };
    let wants = |d: &EncoderDepths, format: ConversionFormat| match format {
        ConversionFormat::P010 => d.bit_depths.contains(&10),
        ConversionFormat::Nv12 => d.encoder.starts_with("h264_"),
    };
    let mut ten = None;
    if depths.iter().any(|d| wants(d, ConversionFormat::Nv12)) {
        ten = make_ten_bit_sample(ffmpeg, dir, encoders).await;
    }
    for format in [ConversionFormat::P010, ConversionFormat::Nv12] {
        let sample = match format {
            ConversionFormat::Nv12 => ten.as_ref().unwrap_or(&eight),
            ConversionFormat::P010 => &eight,
        };
        for d in depths.iter().filter(|d| wants(d, format)) {
            let key = (d.family, d.device.clone(), format);
            if tried.contains(&key) {
                continue;
            }
            let node = d.device.as_ref().and_then(|id| nodes.iter().find(|(n, _)| n == id)).map(|(_, path)| path.as_str());
            let out = dir.join(format!("conv-{:?}-{}-{}.mkv", d.family, d.device.as_deref().unwrap_or("none"), format.pix_fmt()));
            let _ = std::fs::remove_file(&out);
            let Some(args) = conversion_args(dialect, d.family, format, &d.encoder, node, sample, &out) else { continue };
            tried.push(key);
            if run(ffmpeg, &args, PROBE_TIMEOUT).await.is_ok_and(|r| r.success) && file_len(&out) > 0 {
                passed.push(DeviceConversion { family: d.family, device: d.device.clone(), format });
            }
        }
    }
    passed
}

/// A one-second 10-bit HEVC sample made with libx265, when `encoders`
/// lists it.
async fn make_ten_bit_sample(ffmpeg: &Path, dir: &Path, encoders: &[String]) -> Option<PathBuf> {
    if !encoders.iter().any(|e| e == "libx265") {
        return None;
    }
    let path = dir.join("sample-hevc-10.mkv");
    let mut a =
        strings(&["-nostdin", "-hide_banner", "-v", "error", "-y", "-filter_complex", &format!("{SAMPLE_SOURCE},format=yuv420p10le"), "-c:v", "libx265"]);
    a.push(path.to_string_lossy().into_owned());
    (run(ffmpeg, &a, PROBE_TIMEOUT).await.is_ok_and(|r| r.success) && file_len(&path) > 0).then_some(path)
}

/// A hardware encoder whose encode probe passed: name, family and the
/// render node (id, path) it passed on.
type ProvenEncoder = (String, HwFamily, Option<(String, String)>);

/// A one-second sample in `codec`: the embedded one for H.264; otherwise
/// made with a listed software encoder, or else with a hardware encoder of
/// that codec whose encode probe passed.
async fn make_sample(ffmpeg: &Path, dir: &Path, codec: &str, encoders: &[String], proven: &[ProvenEncoder]) -> Option<PathBuf> {
    let path = dir.join(format!("sample-{codec}.mkv"));
    if codec == "h264" {
        return std::fs::write(&path, H264_SAMPLE).is_ok().then_some(path);
    }
    let software: &[&str] = match codec {
        "hevc" => &["libx265"],
        "av1" => &["libsvtav1", "libaom-av1"],
        _ => &[],
    };
    for enc in software.iter().filter(|e| encoders.iter().any(|x| x == *e)) {
        let mut a = strings(&["-nostdin", "-hide_banner", "-v", "error", "-y", "-filter_complex", &format!("{SAMPLE_SOURCE},format=yuv420p"), "-c:v", enc]);
        a.push(path.to_string_lossy().into_owned());
        if run(ffmpeg, &a, PROBE_TIMEOUT).await.is_ok_and(|r| r.success) && file_len(&path) > 0 {
            return Some(path);
        }
    }
    for (enc, family, node) in proven.iter().filter(|(e, _, _)| e.split('_').next() == Some(codec)) {
        let a = encode_args(SAMPLE_SOURCE, enc, *family, node.as_ref().map(|n| n.1.as_str()), ProbeDepth::Eight, &path);
        if run(ffmpeg, &a, PROBE_TIMEOUT).await.is_ok_and(|r| r.success) && file_len(&path) > 0 {
            return Some(path);
        }
    }
    None
}

/// Find ffmpeg and prove what it can do. `dir` is a private folder the
/// probes may write to; it is emptied afterwards.
pub async fn probe_all(ffmpeg: &Path, source: FfmpegSource, dir: &Path) -> Probed {
    let mut p = Probed::default();
    let v = listing(ffmpeg, Query::Version).await;
    let Ok(version) = listings::read_version(output(&v)) else {
        p.ffmpeg = Some(Ffmpeg::missing(source));
        return p;
    };
    // Passes and probes are spelled for the release; one older than the
    // floor is spelled as the floor.
    let os = Os::this_build();
    let dialect = version.dialect(os);
    let Assembled { ffmpeg: facts, hwaccels } = read_listings(ffmpeg, source, &version, dialect.as_ref()).await;
    let listed: Vec<(MediaKind, String)> = facts.capabilities.encoders.iter().map(|e| (e.kind, e.name.clone())).collect();
    let names: Vec<String> = listed.iter().map(|(_, n)| n.clone()).collect();
    let details: Vec<VideoEncoderDetail> = facts.capabilities.video_encoders.clone();
    p.software_video = SOFTWARE_VIDEO.iter().filter(|e| facts.encoders.iter().any(|n| n == *e)).count();
    let found = facts.found;
    p.ffmpeg = Some(facts);
    if !found {
        return p;
    }
    p.hardware.hwaccels = hwaccels.clone();
    if crate::fsx::private_dir(dir).is_err() {
        return p;
    }
    let nodes = render_nodes();
    let mut devices: Vec<GpuDevice> = nodes
        .iter()
        .map(|(id, path)| {
            let mut d = GpuDevice::new(id.clone());
            identify(&mut d, path);
            d
        })
        .collect();
    let mut probes = Vec::new();
    // Encode probes: every hardware encoder of a codec the core asks for,
    // on every render node when the family needs one.
    for (kind, enc) in &listed {
        let Some(family) = HwFamily::of_encoder(enc) else { continue };
        if *kind != MediaKind::Video || !OUTPUT_CODECS.contains(&enc.split('_').next().unwrap_or("")) {
            continue;
        }
        if needs_node(family, os) && !nodes.is_empty() {
            for (id, path) in &nodes {
                probes.push(probe_encode(ffmpeg, dir, enc, family, Some((id, path)), ProbeDepth::Eight, os).await);
            }
        } else {
            probes.push(probe_encode(ffmpeg, dir, enc, family, None, ProbeDepth::Eight, os).await);
        }
    }
    let proven: Vec<ProvenEncoder> = probes
        .iter()
        .filter(|p| p.kind == ProbeKind::Encode && p.passed())
        .map(|p| {
            let node = p.device.as_ref().and_then(|id| nodes.iter().find(|(n, _)| n == id)).cloned();
            (p.name.clone(), p.family, node)
        })
        .collect();
    // Depth probes: each encoder that passed at 8 bits and may take 10, on
    // the device it passed on. Kept out of `probes`, which stay 8-bit.
    let mut encoder_depths = Vec::new();
    for (enc, family, node) in &proven {
        let mut depths = EncoderDepths {
            encoder: enc.clone(),
            family: *family,
            device: node.as_ref().map(|n| n.0.clone()),
            bit_depths: vec![8],
            ten_bit_failure: None,
            constant_quality: false,
            quality_failure: None,
        };
        if claims_ten(enc, details.iter().find(|d| &d.name == enc)) {
            let node = node.as_ref().map(|(id, path)| (id.as_str(), path.as_str()));
            match probe_encode(ffmpeg, dir, enc, *family, node, ProbeDepth::Ten, os).await.failure {
                None => depths.bit_depths.push(10),
                f => depths.ten_bit_failure = f,
            }
        }
        if let Some(encoder) = dialect.as_ref().and_then(|d| d.encoder_by_name(enc)) {
            let out = dir.join(format!("cq-{enc}-{}.mkv", node.as_ref().map_or("none", |n| n.0.as_str())));
            let _ = std::fs::remove_file(&out);
            if let Some(args) = probe_quality_args(encoder, enc, *family, node.as_ref().map(|n| n.1.as_str()), &out) {
                match run(ffmpeg, &args, PROBE_TIMEOUT).await {
                    Err(f) => depths.quality_failure = Some(f),
                    Ok(r) if !r.success => depths.quality_failure = Some(ProbeFailure::ExitedNonZero),
                    Ok(_) if file_len(&out) == 0 => depths.quality_failure = Some(ProbeFailure::NoOutput),
                    Ok(_) => depths.constant_quality = true,
                }
            }
        }
        encoder_depths.push(depths);
    }
    encoder_depths.truncate(MAX_PROBES);
    if let Some(dialect) = dialect.as_ref() {
        p.conversions = probe_conversions(ffmpeg, dir, dialect, &encoder_depths, &nodes, &names).await;
    }
    // Decode probes: every hardware decode path of a family the worker
    // knows, spelled as passes will spell it.
    for accel in &hwaccels {
        let Some(family) = decode_family(accel, os, &proven) else { continue };
        for codec in DECODE_CODECS {
            let Some(sample) = make_sample(ffmpeg, dir, codec, &names, &proven).await else { continue };
            if needs_node(family, os) && !nodes.is_empty() {
                for (id, path) in &nodes {
                    probes.push(probe_decode(ffmpeg, dir, dialect.as_ref(), codec, family, Some((id, path)), &sample, os).await);
                }
            } else {
                probes.push(probe_decode(ffmpeg, dir, dialect.as_ref(), codec, family, None, &sample, os).await);
            }
        }
    }
    probes.truncate(MAX_PROBES);
    for pr in probes.iter().filter(|p| p.passed()) {
        let Some(d) = pr.device.as_ref().and_then(|id| devices.iter_mut().find(|d| &d.id == id)) else { continue };
        if !d.families.contains(&pr.family) {
            d.families.push(pr.family);
        }
        let list = if pr.kind == ProbeKind::Encode { &mut d.encoders } else { &mut d.decoders };
        if !list.contains(&pr.name) {
            list.push(pr.name.clone());
        }
    }
    p.hardware_video = probes.iter().filter(|p| p.kind == ProbeKind::Encode && p.passed()).count();
    p.proven = nodes.into_iter().filter(|(id, _)| devices.iter().any(|d| &d.id == id && !d.families.is_empty())).collect();
    list_deviceless(&mut devices, &probes);
    p.hardware = Hardware { devices, probes, hwaccels, encoder_depths };
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let _ = std::fs::remove_file(e.path());
        }
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::temp;
    use scryer_transcode_link::checkin::{FfmpegCapabilities, Listing};

    fn passed(kind: ProbeKind, name: &str, family: HwFamily, device: Option<&str>) -> HwProbe {
        HwProbe { kind, name: name.into(), family, device: device.map(Into::into), failure: None }
    }

    #[test]
    fn hardware_probed_with_no_device_gets_a_row_named_for_its_family() {
        // macOS: no render nodes, VideoToolbox encodes and decodes.
        let mut devices = Vec::new();
        let mut failed = passed(ProbeKind::Encode, "av1_videotoolbox", HwFamily::Videotoolbox, None);
        failed.failure = Some(ProbeFailure::ExitedNonZero);
        let probes = [
            passed(ProbeKind::Encode, "hevc_videotoolbox", HwFamily::Videotoolbox, None),
            passed(ProbeKind::Encode, "h264_videotoolbox", HwFamily::Videotoolbox, None),
            passed(ProbeKind::Decode, "hevc", HwFamily::Videotoolbox, None),
            failed,
        ];
        list_deviceless(&mut devices, &probes);
        assert_eq!(
            devices,
            vec![GpuDevice {
                families: vec![HwFamily::Videotoolbox],
                vendor: GpuVendor::Apple,
                encoders: vec!["hevc_videotoolbox".into(), "h264_videotoolbox".into()],
                decoders: vec!["hevc".into()],
                ..GpuDevice::new("videotoolbox")
            }]
        );
        // Listing again adds nothing.
        list_deviceless(&mut devices, &probes);
        assert_eq!(devices.len(), 1);
    }

    #[test]
    fn a_deviceless_family_goes_on_the_one_found_device_of_its_maker() {
        let nvidia = GpuDevice { vendor: GpuVendor::Nvidia, vendor_id: Some(0x10de), ..GpuDevice::new("gpu0") };
        let intel = GpuDevice {
            vendor: GpuVendor::Intel,
            vendor_id: Some(0x8086),
            families: vec![HwFamily::Vaapi],
            encoders: vec!["hevc_vaapi".into()],
            ..GpuDevice::new("gpu1")
        };
        let probes = [
            passed(ProbeKind::Encode, "hevc_nvenc", HwFamily::Nvenc, None),
            passed(ProbeKind::Encode, "hevc_vulkan", HwFamily::Vulkan, None),
            // Already listed on its node: probes with a device are left alone.
            passed(ProbeKind::Encode, "hevc_vaapi", HwFamily::Vaapi, Some("gpu1")),
        ];
        let mut devices = vec![nvidia.clone(), intel.clone()];
        list_deviceless(&mut devices, &probes);
        assert_eq!(devices[0], GpuDevice { families: vec![HwFamily::Nvenc], encoders: vec!["hevc_nvenc".into()], ..nvidia.clone() });
        assert_eq!(devices[1], intel);
        // Vulkan names no maker, so it has its own row.
        assert_eq!(devices[2], GpuDevice { families: vec![HwFamily::Vulkan], encoders: vec!["hevc_vulkan".into()], ..GpuDevice::new("vulkan") });

        // Two cards of the maker: the family is not guessed onto either.
        let mut two = vec![nvidia.clone(), GpuDevice { id: "gpu1".into(), ..nvidia.clone() }];
        list_deviceless(&mut two, &probes[..1]);
        assert_eq!(two[..2], [nvidia.clone(), GpuDevice { id: "gpu1".into(), ..nvidia }]);
        assert_eq!(two[2].id, "nvenc");
        assert_eq!(two[2].vendor, GpuVendor::Nvidia);
    }

    #[tokio::test]
    async fn a_missing_ffmpeg_is_reported_not_guessed() {
        let d = temp("probe-missing");
        let p = probe_all(&d.join("no-such-ffmpeg"), FfmpegSource::Operator, &d.join("p")).await;
        let f = p.ffmpeg.unwrap();
        assert!(!f.found && f.version.is_none() && f.encoders.is_empty());
        assert_eq!(f.capabilities, FfmpegCapabilities::default());
        assert!(p.hardware.probes.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A stand-in ffmpeg that answers each listing from a fixture, fails
    /// `-demuxers` and libx265's help, and fails every encode.
    #[cfg(unix)]
    const FAKE_FFMPEG: &str = r#"#!/bin/sh
case "$*" in
"-hide_banner -version") cat <<'EOF'
ffmpeg version 8.1.1 Copyright (c) 2000-2026 the FFmpeg developers
built with gcc 14.2.0 (Debian 14.2.0-19)
configuration: --prefix=/usr --enable-gpl
libavutil      60. 26.101 / 60. 26.101
libavcodec     62. 28.101 / 62. 28.101
EOF
;;
"-hide_banner -encoders") cat <<'EOF'
Encoders:
 V..... = Video
 A..... = Audio
 S..... = Subtitle
 .F.... = Frame-level multithreading
 ..S... = Slice-level multithreading
 ...X.. = Codec is experimental
 ....B. = Supports draw_horiz_band
 .....D = Supports direct rendering method 1
 ------
 V....D libsvtav1            SVT-AV1(Scalable Video Technology for AV1) encoder (codec av1)
 V....D libx265              libx265 H.265 / HEVC (codec hevc)
 A....D libopus              libopus Opus (codec opus)
EOF
;;
"-hide_banner -decoders") cat <<'EOF'
Decoders:
 V..... = Video
 ------
 VFS..D hevc                 HEVC (High Efficiency Video Coding)
EOF
;;
"-hide_banner -hwaccels") printf 'Hardware acceleration methods:\n\n' ;;
"-hide_banner -muxers") cat <<'EOF'
Formats:
 D.. = Demuxing supported
 .E. = Muxing supported
 ..d = Is a device
 ---
  E  matroska        Matroska
EOF
;;
"-hide_banner -filters") printf 'Filters:\n  ------\n .. scale            V->V       Scale the input video size.\n' ;;
"-hide_banner -bsfs") printf 'Bitstream filters:\nhevc_mp4toannexb\n' ;;
"-hide_banner -protocols") printf 'Supported file protocols:\nInput:\n  file\nOutput:\n  file\n' ;;
"-hide_banner -buildconf") printf '\n  configuration:\n    --prefix=/usr\n    --enable-gpl\n    --enable-libsvtav1\n' ;;
"-hide_banner -h encoder=libsvtav1") cat <<'EOF'
Encoder libsvtav1 [SVT-AV1(Scalable Video Technology for AV1) encoder]:
    General capabilities: delay threads
    Threading capabilities: other
    Supported pixel formats: yuv420p yuv420p10le
libsvtav1 AVOptions:
  -preset            <int>        E..V....... Encoding preset (from -2 to 13) (default -2)
EOF
;;
*) exit 1 ;;
esac
"#;

    #[cfg(unix)]
    #[tokio::test]
    async fn every_listing_is_read_and_a_failed_one_is_named() {
        use std::os::unix::fs::PermissionsExt;
        let d = temp("probe-listings");
        let ffmpeg = d.join("ffmpeg");
        std::fs::write(&ffmpeg, FAKE_FFMPEG).unwrap();
        std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
        let p = probe_all(&ffmpeg, FfmpegSource::Operator, &d.join("p")).await;
        let f = p.ffmpeg.clone().unwrap();
        assert!(f.found);
        assert_eq!(f.encoders, ["libsvtav1", "libx265", "libopus"]);
        let c = &f.capabilities;
        assert_eq!(c.encoders.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["libsvtav1", "libx265", "libopus"]);
        assert_eq!(c.encoders[0].codec.as_deref(), Some("av1"));
        assert_eq!(c.decoders.len(), 1);
        assert_eq!(c.video_encoders.len(), 1, "libx265's help failed: {:?}", c.video_encoders);
        assert_eq!((c.video_encoders[0].encoder, c.video_encoders[0].bit_depths.as_slice()), (VideoEncoder::SvtAv1, &[8u8, 10][..]));
        assert!(c.demuxers.is_empty());
        assert_eq!(c.muxers, ["matroska"]);
        assert_eq!(c.filters, ["scale"]);
        assert_eq!(c.bitstream_filters, ["hevc_mp4toannexb"]);
        assert_eq!((c.input_protocols.as_slice(), c.output_protocols.as_slice()), (&["file".to_string()][..], &["file".to_string()][..]));
        assert_eq!(c.build.configuration, ["--enable-gpl", "--enable-libsvtav1"], "the prefix is left out");
        assert_eq!(c.build.licence, scryer_transcode_link::checkin::Licence::Gpl2OrLater);
        assert_eq!(c.build.libraries.len(), 2);
        assert_eq!(c.build.compiler.as_deref(), Some("gcc 14.2.0 (Debian 14.2.0-19)"));
        assert_eq!(c.unavailable, [Listing::Demuxers, Listing::EncoderHelp]);
        assert!(p.hardware.hwaccels.is_empty());
        // The same ffmpeg reads the same: a recheck sees no change.
        let again = probe_all(&ffmpeg, FfmpegSource::Operator, &d.join("p")).await;
        assert_eq!(again.ffmpeg, p.ffmpeg);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A stand-in ffmpeg in `dir` that runs `script`.
    #[cfg(unix)]
    fn stand_in(dir: &Path, script: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let ffmpeg = dir.join("ffmpeg");
        std::fs::write(&ffmpeg, format!("#!/bin/sh\n{script}")).unwrap();
        std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
        ffmpeg
    }

    /// Quick Sync finds its own device off Linux, so its probe runs there
    /// with no render node; on Linux, and VAAPI anywhere, none is a missing
    /// device and nothing runs.
    #[cfg(unix)]
    #[tokio::test]
    async fn quick_sync_needs_a_render_node_on_linux_only() {
        let d = temp("probe-qsv-node");
        // Writes its last argument, the output, as a probe that passes does.
        let ffmpeg = stand_in(&d, "for out; do :; done\necho frames > \"$out\"\n");
        let dialect = Dialect::for_build(Some(scryer_transcode_command::FFMPEG_FLOOR), Os::Windows).unwrap();
        let missing = Some(ProbeFailure::DeviceMissing);
        for (family, os, failure) in [
            (HwFamily::Qsv, Os::Windows, None),
            (HwFamily::Qsv, Os::Linux, missing),
            (HwFamily::Vaapi, Os::Windows, missing),
            (HwFamily::Vaapi, Os::Linux, missing),
            (HwFamily::Nvenc, Os::Linux, None),
        ] {
            let p = probe_encode(&ffmpeg, &d, "hevc_probe", family, None, ProbeDepth::Eight, os).await;
            assert_eq!((p.failure, p.device), (failure, None), "encode, {family:?} on {os:?}");
            let p = probe_decode(&ffmpeg, &d, Some(&dialect), "hevc", family, None, &d.join("sample"), os).await;
            assert_eq!((p.failure, p.device), (failure, None), "decode, {family:?} on {os:?}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn d3d11va_is_amf_s_decode_on_windows_where_amf_encodes() {
        let amf: ProvenEncoder = ("hevc_amf".into(), HwFamily::Amf, None);
        let nvenc: ProvenEncoder = ("hevc_nvenc".into(), HwFamily::Nvenc, None);
        assert_eq!(decode_family("d3d11va", Os::Windows, &[nvenc.clone(), amf.clone()]), Some(HwFamily::Amf));
        // Another maker's GPU decodes through it too: no AMF is made of that.
        assert_eq!(decode_family("d3d11va", Os::Windows, &[nvenc]), None);
        assert_eq!(decode_family("d3d11va", Os::Linux, &[amf]), None);
        for (accel, family) in [
            ("vaapi", Some(HwFamily::Vaapi)),
            ("qsv", Some(HwFamily::Qsv)),
            ("cuda", Some(HwFamily::Nvenc)),
            ("videotoolbox", Some(HwFamily::Videotoolbox)),
            ("vulkan", Some(HwFamily::Vulkan)),
            ("dxva2", None),
        ] {
            assert_eq!(decode_family(accel, Os::Windows, &[]), family, "{accel}");
        }
    }

    /// The whole log is read: a stream listed after more than 256 KiB of
    /// warnings, and one after a line longer than is kept, are found.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stream_listed_after_a_long_log_is_present() {
        let d = temp("probe-presence-long");
        let ffmpeg = stand_in(
            &d,
            "head -c 300000 /dev/zero | tr '\\0' '\\n' >&2\n\
             echo \"Input #0, mpeg, from 'x':\" >&2\n\
             echo '  Stream #0:0[0x1e0]: Video: mpeg2video' >&2\n\
             head -c 100000 /dev/zero | tr '\\0' 'x' >&2\n\
             printf '\\n  Stream #0:1[0x80]: Audio: ac3\\n  Stream #0:1[0x80]: Audio: ac3\\n  Stream #0:2[0x20]: Subtitle: dvd_subtitle' >&2\n\
             exit 1\n",
        );
        let mut pid = None;
        assert_eq!(presence(&ffmpeg, &[], |p| pid = Some(p)).await, Ok(vec![0x1e0, 0x80, 0x20]));
        assert!(pid.is_some());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// An input that was not opened says nothing of its streams; one that
    /// was opened and names none lists none.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_input_that_was_not_opened_is_a_failure_not_an_empty_list() {
        let d = temp("probe-presence-unopened");
        let refused = "echo 'Error opening input: Input/output error' >&2\n";
        for (script, found) in [
            (format!("{refused}exit 1\n"), Err(ProbeFailure::ExitedNonZero)),
            (format!("{refused}exit 0\n"), Err(ProbeFailure::NoOutput)),
            ("echo \"Input #0, mpeg, from 'x':\" >&2\nexit 1\n".to_string(), Ok(vec![])),
        ] {
            let ffmpeg = stand_in(&d, &script);
            assert_eq!(presence(&ffmpeg, &[], drop).await, found, "{script}");
        }
        assert_eq!(presence(&d.join("no-such-ffmpeg"), &[], drop).await, Err(ProbeFailure::SpawnFailed));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A listing longer than the bound is kept only to the bound and one
    /// byte, read to its end so ffmpeg exits, and reported unavailable.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_oversized_listing_is_bounded_and_named() {
        use std::os::unix::fs::PermissionsExt;
        let d = temp("probe-oversized");
        let ffmpeg = d.join("ffmpeg");
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in\n\"-hide_banner -version\") echo 'ffmpeg version 8.1.1' ;;\n\"-hide_banner -encoders\") head -c {} /dev/zero ;;\n*) exit 1 ;;\nesac\n",
            MAX_LISTING + 4096
        );
        std::fs::write(&ffmpeg, script).unwrap();
        std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
        let r = run(&ffmpeg, &Query::Encoders.args(), LIST_TIMEOUT).await.unwrap();
        assert!(r.success);
        assert_eq!(r.stdout.len(), MAX_LISTING + 1);
        assert_eq!(listings::read_encoders(Some(r.output())), Err(Unavailable::Oversized));
        let p = probe_all(&ffmpeg, FfmpegSource::Operator, &d.join("p")).await;
        let c = p.ffmpeg.unwrap().capabilities;
        assert!(c.encoders.is_empty());
        assert_eq!(c.unavailable[0], Listing::Encoders);
        let _ = std::fs::remove_dir_all(&d);
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn hardware_pass(encoder: VideoEncoder, device: Option<&str>) -> PassSpec {
        let mut spec: PassSpec = serde_json::from_value(serde_json::json!({
            "source": {"format": "matroska"},
            "video": {"encoder": "libx265"},
            "kind": "transcode"
        }))
        .unwrap();
        let v = spec.video.as_mut().unwrap();
        v.encoder = encoder;
        v.decode = scryer_transcode_command::Decode::Hardware { device: device.map(String::from) };
        v.bit_depth = scryer_transcode_command::BitDepth::Ten;
        spec
    }

    #[test]
    fn a_converter_is_kept_only_where_its_conversion_ran() {
        let dialect = Dialect::for_build(Some(scryer_transcode_command::FFMPEG_FLOOR), Os::Linux).unwrap();
        let listed = names(&["format", "hwupload", "scale_cuda", "scale_vaapi", "setparams"]);
        let nvenc = hardware_pass(VideoEncoder::HevcNvenc, None);
        let vaapi = hardware_pass(VideoEncoder::HevcVaapi, Some("renderD128"));
        // Nothing proven: every converter leaves, every other filter stays.
        assert_eq!(pass_filters(&listed, &dialect, &nvenc, &[]), names(&["format", "hwupload", "setparams"]));
        let proven = [
            DeviceConversion { family: HwFamily::Nvenc, device: None, format: ConversionFormat::P010 },
            DeviceConversion { family: HwFamily::Vaapi, device: Some("renderD129".into()), format: ConversionFormat::P010 },
        ];
        assert_eq!(pass_filters(&listed, &dialect, &nvenc, &proven), names(&["format", "hwupload", "scale_cuda", "setparams"]));
        // Proven on another render node is not proven on this one.
        assert_eq!(pass_filters(&listed, &dialect, &vaapi, &proven), names(&["format", "hwupload", "setparams"]));
        let on_d128 = [DeviceConversion { family: HwFamily::Vaapi, device: Some("renderD128".into()), format: ConversionFormat::P010 }];
        assert_eq!(pass_filters(&listed, &dialect, &vaapi, &on_d128), names(&["format", "hwupload", "scale_vaapi", "setparams"]));
    }

    #[test]
    fn an_unproven_converter_sends_the_pass_through_memory() {
        use scryer_transcode_command::{Codecs, Filters, Input, PassContext, translate};
        let dialect = Dialect::for_build(Some(scryer_transcode_command::FFMPEG_FLOOR), Os::Linux).unwrap();
        let listed = names(&["format", "hwupload", "hwdownload", "scale_cuda", "setparams", "null"]);
        let spec = hardware_pass(VideoEncoder::HevcNvenc, None);
        let devices = HashMap::new();
        let argv = |proven: &[DeviceConversion]| {
            let usable = pass_filters(&listed, &dialect, &spec, proven);
            let ctx = PassContext {
                input: Input::File("/src.mkv"),
                devices: &devices,
                filters: Filters::Listed(&usable),
                decoders: Codecs::Unknown,
                encoders: Codecs::Unknown,
                fork: None,
            };
            translate(&spec, &dialect, &ctx).unwrap().argv.join(" ")
        };
        let unproven = argv(&[]);
        assert!(!unproven.contains("scale_cuda") && unproven.contains("format=pix_fmts=p010le"), "{unproven}");
        assert!(!unproven.contains("-hwaccel_output_format"), "{unproven}");
        let proven = argv(&[DeviceConversion { family: HwFamily::Nvenc, device: None, format: ConversionFormat::P010 }]);
        assert!(proven.contains("scale_cuda=format=p010le") && proven.contains("-hwaccel_output_format cuda"), "{proven}");
    }

    #[test]
    fn the_conversion_probe_decodes_converts_and_encodes_on_the_device() {
        let dialect = Dialect::for_build(Some(scryer_transcode_command::FFMPEG_FLOOR), Os::Linux).unwrap();
        let (sample, out) = (Path::new("/p/sample-h264.mkv"), Path::new("/p/conv.mkv"));
        let a = conversion_args(&dialect, HwFamily::Nvenc, ConversionFormat::P010, "hevc_nvenc", None, sample, out).unwrap().join(" ");
        assert!(a.contains("-hwaccel cuda -hwaccel_output_format cuda -i /p/sample-h264.mkv"), "{a}");
        assert!(a.contains("-frames:v 5 -vf scale_cuda=format=p010le -c:v hevc_nvenc -profile:v main10 -rc-lookahead 32 -spatial-aq 1"), "{a}");
        assert!(a.ends_with("-f matroska /p/conv.mkv"), "{a}");
        let v = conversion_args(&dialect, HwFamily::Vaapi, ConversionFormat::P010, "av1_vaapi", Some("/dev/dri/renderD128"), sample, out).unwrap().join(" ");
        assert!(v.contains("-hwaccel vaapi -hwaccel_device /dev/dri/renderD128 -hwaccel_output_format vaapi"), "{v}");
        assert!(v.contains("-vf scale_vaapi=format=p010le -c:v av1_vaapi -f matroska"), "{v}");
        let q = conversion_args(&dialect, HwFamily::Qsv, ConversionFormat::P010, "hevc_qsv", Some("/dev/dri/renderD128"), sample, out).unwrap().join(" ");
        assert!(q.contains("-hwaccel qsv -hwaccel_device /dev/dri/renderD128 -hwaccel_output_format qsv") && q.contains("-vf vpp_qsv=format=p010le"), "{q}");
        let w = Dialect::for_build(Some(scryer_transcode_command::FFMPEG_FLOOR), Os::Windows).unwrap();
        let amf = conversion_args(&w, HwFamily::Amf, ConversionFormat::P010, "hevc_amf", None, sample, out).unwrap().join(" ");
        assert!(amf.contains("-hwaccel d3d11va -hwaccel_output_format d3d11") && amf.contains("-vf scale_d3d11=format=p010le"), "{amf}");
        // No converter: Vulkan and VideoToolbox convert in memory only.
        assert_eq!(conversion_args(&dialect, HwFamily::Vulkan, ConversionFormat::P010, "hevc_vulkan", None, sample, out), None);
        let mac = Dialect::for_build(Some(scryer_transcode_command::FFMPEG_FLOOR), Os::Macos).unwrap();
        assert_eq!(conversion_args(&mac, HwFamily::Videotoolbox, ConversionFormat::P010, "hevc_videotoolbox", None, sample, out), None);
    }

    /// A stand-in ffmpeg with NVENC: every encode and decode writes its
    /// output, except a conversion through `scale_cuda` to P010 while
    /// `fail-convert` exists, one to NV12 while `fail-nv12` exists, and a
    /// `-cq` encode while `fail-quality` exists. It lists h264_nvenc and
    /// libx265 while `with-h264` exists.
    #[cfg(unix)]
    fn nvenc_ffmpeg(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let fail = dir.join("fail-convert");
        let script = format!(
            r#"#!/bin/sh
for last; do :; done
case "$*" in
"-hide_banner -version") echo 'ffmpeg version 8.1.1' ;;
"-hide_banner -encoders") printf 'Encoders:\n ------\n V....D hevc_nvenc           NVIDIA NVENC hevc encoder (codec hevc)\n'; if [ -e {with_h264} ]; then printf ' V....D h264_nvenc           NVIDIA NVENC H.264 encoder (codec h264)\n V....D libx265              libx265 H.265 / HEVC (codec hevc)\n'; fi ;;
"-hide_banner -hwaccels") printf 'Hardware acceleration methods:\ncuda\n\n' ;;
"-hide_banner -"*) exit 1 ;;
*scale_cuda=format=nv12*) [ -e {fail_nv12} ] && exit 1; echo x > "$last" ;;
*scale_cuda*) [ -e {fail} ] && exit 1; echo x > "$last" ;;
*" -cq "*) [ -e {fail_quality} ] && exit 1; echo x > "$last" ;;
*) echo x > "$last" ;;
esac
"#,
            fail = fail.display(),
            fail_nv12 = dir.join("fail-nv12").display(),
            with_h264 = dir.join("with-h264").display(),
            fail_quality = dir.join("fail-quality").display()
        );
        let ffmpeg = dir.join("ffmpeg");
        std::fs::write(&ffmpeg, script).unwrap();
        std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
        ffmpeg
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_conversion_keeps_the_encoder_and_drops_only_the_converter() {
        let d = temp("probe-conversion");
        let ffmpeg = nvenc_ffmpeg(&d);
        let ran = probe_all(&ffmpeg, FfmpegSource::Operator, &d.join("p")).await;
        assert_eq!(ran.conversions, [DeviceConversion { family: HwFamily::Nvenc, device: None, format: ConversionFormat::P010 }]);
        std::fs::write(d.join("fail-convert"), "").unwrap();
        let failed = probe_all(&ffmpeg, FfmpegSource::Operator, &d.join("p")).await;
        assert!(failed.conversions.is_empty());
        assert_eq!(failed.hardware_video, 1);
        assert_eq!(failed.hardware.encoder_depths, ran.hardware.encoder_depths);
        assert_eq!(failed.hardware.encoder_depths[0].bit_depths, [8, 10]);
        assert_eq!(failed.hardware.probes, ran.hardware.probes, "the conversion is not one of the reported probes");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The NV12 conversion an H.264 pass makes on the device is probed
    /// with an H.264 encoder of the family, from a 10-bit sample, and kept
    /// apart from the P010 one: each pass keeps the converter only where
    /// its own format ran.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_nv12_conversion_is_probed_for_h264_apart_from_p010() {
        let d = temp("probe-nv12");
        let ffmpeg = nvenc_ffmpeg(&d);
        std::fs::write(d.join("with-h264"), "").unwrap();
        let p010 = DeviceConversion { family: HwFamily::Nvenc, device: None, format: ConversionFormat::P010 };
        let nv12 = DeviceConversion { family: HwFamily::Nvenc, device: None, format: ConversionFormat::Nv12 };
        let ran = probe_all(&ffmpeg, FfmpegSource::Operator, &d.join("p")).await;
        assert_eq!(ran.conversions, [p010.clone(), nv12.clone()]);
        let h264 = ran.hardware.encoder_depths.iter().find(|e| e.encoder == "h264_nvenc").expect("h264_nvenc proven");
        assert_eq!(h264.bit_depths, [8], "H.264 is not probed at 10 bits");
        std::fs::write(d.join("fail-nv12"), "").unwrap();
        let failed = probe_all(&ffmpeg, FfmpegSource::Operator, &d.join("p")).await;
        assert_eq!(failed.conversions, [p010.clone()]);
        assert_eq!(failed.hardware.encoder_depths, ran.hardware.encoder_depths, "the encoders stay proven");
        // Each pass keeps the converter only where its format ran.
        let dialect = Dialect::for_build(Some(scryer_transcode_command::FFMPEG_FLOOR), Os::Linux).unwrap();
        let listed = names(&["format", "scale_cuda", "setparams"]);
        let mut h264_pass = hardware_pass(VideoEncoder::H264Nvenc, None);
        h264_pass.video.as_mut().unwrap().bit_depth = scryer_transcode_command::BitDepth::Source;
        let ten_pass = hardware_pass(VideoEncoder::HevcNvenc, None);
        assert_eq!(pass_filters(&listed, &dialect, &h264_pass, &failed.conversions), names(&["format", "setparams"]));
        assert_eq!(pass_filters(&listed, &dialect, &h264_pass, &ran.conversions), listed);
        assert_eq!(pass_filters(&listed, &dialect, &ten_pass, &[nv12]), names(&["format", "setparams"]));
        assert_eq!(pass_filters(&listed, &dialect, &ten_pass, &[p010]), listed);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_nv12_conversion_probe_encodes_h264_at_high() {
        let dialect = Dialect::for_build(Some(scryer_transcode_command::FFMPEG_FLOOR), Os::Linux).unwrap();
        let (sample, out) = (Path::new("/p/sample-hevc-10.mkv"), Path::new("/p/conv.mkv"));
        let a = conversion_args(&dialect, HwFamily::Nvenc, ConversionFormat::Nv12, "h264_nvenc", None, sample, out).unwrap().join(" ");
        assert!(a.contains("-hwaccel cuda -hwaccel_output_format cuda -i /p/sample-hevc-10.mkv"), "{a}");
        assert!(a.contains("-frames:v 5 -vf scale_cuda=format=nv12 -c:v h264_nvenc -profile:v high -rc-lookahead 32 -spatial-aq 1"), "{a}");
        let q = conversion_args(&dialect, HwFamily::Qsv, ConversionFormat::Nv12, "h264_qsv", Some("/dev/dri/renderD128"), sample, out).unwrap().join(" ");
        assert!(q.contains("-vf vpp_qsv=format=nv12 -c:v h264_qsv -profile:v high -f matroska"), "{q}");
    }

    #[test]
    fn the_quality_probe_writes_the_pass_options() {
        let out = Path::new("/p/q.mkv");
        let n = probe_quality_args(VideoEncoder::HevcNvenc, "hevc_nvenc", HwFamily::Nvenc, None, out).unwrap().join(" ");
        assert!(n.contains("-c:v hevc_nvenc -cq 30 -rc-lookahead 32 -spatial-aq 1 -f matroska /p/q.mkv"), "{n}");
        assert!(n.contains("format=nv12") && !n.contains("main10"), "8 bits: {n}");
        let q = probe_quality_args(VideoEncoder::HevcQsv, "hevc_qsv", HwFamily::Qsv, Some("/dev/dri/renderD128"), out).unwrap().join(" ");
        assert!(q.contains("qsv=hw@va") && q.contains("-c:v hevc_qsv -global_quality 26 -f matroska"), "{q}");
        let a = probe_quality_args(VideoEncoder::Av1Amf, "av1_amf", HwFamily::Amf, None, out).unwrap().join(" ");
        assert!(a.contains("-c:v av1_amf -rc cqp -qp_i 127 -qp_p 127 -qp_b 127 -f matroska"), "{a}");
        let vt = probe_quality_args(VideoEncoder::HevcVideotoolbox, "hevc_videotoolbox", HwFamily::Videotoolbox, None, out).unwrap().join(" ");
        assert!(vt.contains("-c:v hevc_videotoolbox -q:v 50 -f matroska"), "{vt}");
        let vk = probe_quality_args(VideoEncoder::HevcVulkan, "hevc_vulkan", HwFamily::Vulkan, None, out).unwrap().join(" ");
        assert!(vk.contains("-c:v hevc_vulkan -rc_mode cqp -qp 25 -f matroska"), "{vk}");
        assert_eq!(probe_quality_args(VideoEncoder::Av1Vaapi, "av1_vaapi", HwFamily::Vaapi, Some("/dev/dri/renderD128"), out), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn constant_quality_is_reported_only_where_it_encoded() {
        let d = temp("probe-quality");
        let ffmpeg = nvenc_ffmpeg(&d);
        let ran = probe_all(&ffmpeg, FfmpegSource::Operator, &d.join("p")).await;
        let depths = &ran.hardware.encoder_depths[0];
        assert!(depths.constant_quality && depths.quality_failure.is_none(), "{depths:?}");
        std::fs::write(d.join("fail-quality"), "").unwrap();
        let failed = probe_all(&ffmpeg, FfmpegSource::Operator, &d.join("p")).await;
        let depths = &failed.hardware.encoder_depths[0];
        assert!(!depths.constant_quality, "{depths:?}");
        assert_eq!(depths.quality_failure, Some(ProbeFailure::ExitedNonZero));
        // The encoder stays proven at both depths, with its conversion.
        assert_eq!((failed.hardware_video, depths.bit_depths.as_slice()), (1, &[8u8, 10][..]));
        assert_eq!(failed.conversions, ran.conversions);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The 10-bit probe hands each family the frames a 10-bit pass does
    /// (`p010le`, uploaded where the encoder takes device frames only), and
    /// asks an HEVC encoder for `main10`; the 8-bit probe is unchanged.
    #[test]
    fn the_ten_bit_probe_encodes_from_p010() {
        let out = Path::new("/w/o.mkv");
        let tail = |a: Vec<String>| a[a.iter().position(|x| x == "-filter_complex").unwrap() + 1..].join(" ");
        let src = PROBE_SOURCE;
        let cases = [
            ("hevc_vaapi", HwFamily::Vaapi, Some("/dev/dri/renderD128"), "format=p010le,hwupload -c:v hevc_vaapi -profile:v main10"),
            ("av1_vaapi", HwFamily::Vaapi, Some("/dev/dri/renderD128"), "format=p010le,hwupload -c:v av1_vaapi"),
            ("hevc_qsv", HwFamily::Qsv, Some("/dev/dri/renderD128"), "format=p010le,hwupload=extra_hw_frames=64 -c:v hevc_qsv -profile:v main10"),
            ("av1_vulkan", HwFamily::Vulkan, None, "format=p010le,hwupload -c:v av1_vulkan"),
            // The options every NVENC pass sets, which fail where the GPU lacks them.
            ("hevc_nvenc", HwFamily::Nvenc, None, "format=p010le -c:v hevc_nvenc -profile:v main10 -rc-lookahead 32 -spatial-aq 1"),
            ("hevc_videotoolbox", HwFamily::Videotoolbox, None, "format=p010le -c:v hevc_videotoolbox -profile:v main10"),
        ];
        for (enc, family, node, want) in cases {
            assert_eq!(tail(probe_encode_args(enc, family, node, ProbeDepth::Ten, out)), format!("{src},{want} -f matroska /w/o.mkv"), "{enc}");
            let eight = tail(probe_encode_args(enc, family, node, ProbeDepth::Eight, out));
            assert!(eight.starts_with(&format!("{src},format=nv12")) && !eight.contains("-profile"), "{eight}");
        }
        let vaapi = probe_encode_args("hevc_vaapi", HwFamily::Vaapi, Some("/dev/dri/renderD128"), ProbeDepth::Ten, out);
        assert_eq!(vaapi[5..9], ["-init_hw_device", "vaapi=hw:/dev/dri/renderD128", "-filter_hw_device", "hw"]);
    }

    /// An encoder is probed at 10 bits when it lists a 10-bit format, only
    /// hardware surfaces, or was not described; not when it lists 8 bits only.
    #[test]
    fn ten_bits_are_probed_where_the_encoder_may_take_them() {
        let detail = |depths: &[u8]| VideoEncoderDetail {
            name: "x".into(),
            encoder: VideoEncoder::Unknown,
            hardware: true,
            hardware_devices: vec![],
            pixel_formats: vec![],
            bit_depths: depths.to_vec(),
            profiles: vec![],
            dolby_vision: false,
        };
        assert!(claims_ten("hevc_nvenc", None));
        assert!(claims_ten("hevc_vaapi", Some(&detail(&[]))), "a surface-only encoder");
        assert!(claims_ten("hevc_nvenc", Some(&detail(&[8, 10]))));
        assert!(!claims_ten("hevc_nvenc", Some(&detail(&[8]))));
        assert!(!claims_ten("h264_nvenc", None), "H.264 is given 8 bits only");
        assert!(!claims_ten("h264_nvenc", Some(&detail(&[8, 10]))));
    }

    /// A worker that probes no depths writes no `encoder_depths`, and one
    /// that does is read by a reader that does not know the field.
    #[test]
    fn encoder_depths_are_optional_on_the_wire() {
        let none = serde_json::to_value(Hardware::default()).unwrap();
        assert!(none.get("encoder_depths").is_none());
        let h = Hardware {
            encoder_depths: vec![EncoderDepths {
                encoder: "hevc_vaapi".into(),
                family: HwFamily::Vaapi,
                device: Some("gpu0".into()),
                bit_depths: vec![8],
                ten_bit_failure: Some(ProbeFailure::ExitedNonZero),
                constant_quality: false,
                quality_failure: None,
            }],
            ..Hardware::default()
        };
        let json = serde_json::to_string(&h).unwrap();
        assert!(
            json.contains(
                r#""encoder_depths":[{"encoder":"hevc_vaapi","family":"vaapi","device":"gpu0","bit_depths":[8],"ten_bit_failure":"exited_non_zero"}]"#
            ),
            "{json}"
        );
        assert_eq!(serde_json::from_str::<Hardware>(&json).unwrap(), h);
        assert_eq!(serde_json::from_str::<Hardware>(r#"{"devices":[],"probes":[]}"#).unwrap().encoder_depths, vec![]);
    }
}
