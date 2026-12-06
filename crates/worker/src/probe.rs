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
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use scryer_transcode_command::{Dialect, Hwaccel, Os};
use scryer_transcode_link::checkin::{
    EncoderDepths, Ffmpeg, FfmpegSource, GpuDevice, GpuVendor, Hardware, HwProbe, MAX_DEVICES, MAX_PROBES, MediaKind, ProbeFailure, ProbeKind,
    VideoEncoderDetail,
};
use scryer_transcode_link::listings::{self, Assembled, Listings, MAX_LISTING, Output, Query, Read, Unavailable, Version};
use tokio::io::AsyncReadExt;

pub use scryer_transcode_link::listings::{SOFTWARE_AUDIO, SOFTWARE_VIDEO};
use scryer_transcode_link::messages::HwFamily;

/// Output codecs the core may ask for. H.264 is never an output.
pub const OUTPUT_CODECS: &[&str] = &["av1", "hevc"];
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

/// Environment variables ffmpeg keeps; everything else is cleared. None of
/// these is a secret: they locate libraries and drivers.
pub const FFMPEG_ENV: &[&str] = &[
    "PATH",
    "LD_LIBRARY_PATH",
    "LIBVA_DRIVER_NAME",
    "LIBVA_DRIVERS_PATH",
    "CUDA_VISIBLE_DEVICES",
    "NVIDIA_VISIBLE_DEVICES",
    "NVIDIA_DRIVER_CAPABILITIES",
    "VK_ICD_FILENAMES",
    "VK_DRIVER_FILES",
    "OCL_ICD_VENDORS",
    "SystemRoot",
    "windir",
    "TEMP",
    "TMP",
];

/// A command for ffmpeg with the cleared environment.
pub fn ffmpeg_command(ffmpeg: &Path) -> tokio::process::Command {
    let mut c = tokio::process::Command::new(ffmpeg);
    c.env_clear();
    for k in FFMPEG_ENV {
        if let Some(v) = std::env::var_os(k) {
            c.env(k, v);
        }
    }
    c.stdin(Stdio::null()).kill_on_drop(true);
    crate::child::tie_to_worker(&mut c);
    c
}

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
    let _ = crate::child::after_spawn(&child);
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

fn needs_node(f: HwFamily) -> bool {
    matches!(f, HwFamily::Vaapi | HwFamily::Qsv)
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
        _ => (vec![], format!("format={f}")),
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
    a.extend(strings(&["-f", "matroska"]));
    a.push(out.to_string_lossy().into_owned());
    a
}

/// Whether an encoder may encode 10 bits by what it lists: a 10-bit pixel
/// format, or only hardware surfaces (no depth of their own). An encoder
/// whose detail was not read is probed.
fn claims_ten(detail: Option<&VideoEncoderDetail>) -> bool {
    detail.is_none_or(|d| d.bit_depths.is_empty() || d.bit_depths.contains(&10))
}

fn file_len(p: &Path) -> u64 {
    std::fs::metadata(p).map_or(0, |m| m.len())
}

async fn probe_encode(ffmpeg: &Path, dir: &Path, encoder: &str, family: HwFamily, node: Option<(&str, &str)>, depth: ProbeDepth) -> HwProbe {
    let out = dir.join(format!("enc-{encoder}-{}-{depth:?}.mkv", node.map_or("none", |n| n.0)));
    let _ = std::fs::remove_file(&out);
    let failure = if needs_node(family) && node.is_none() {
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
async fn probe_decode(
    ffmpeg: &Path,
    dir: &Path,
    dialect: Option<&Dialect>,
    codec: &str,
    family: HwFamily,
    node: Option<(&str, &str)>,
    sample: &Path,
) -> HwProbe {
    let out = dir.join(format!("dec-{codec}-{family:?}.mkv"));
    let _ = std::fs::remove_file(&out);
    let failure = match (dialect.and_then(|d| d.hwaccel(family)), needs_node(family) && node.is_none()) {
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
    let dialect = version.dialect(Os::this_build());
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
        if needs_node(family) && !nodes.is_empty() {
            for (id, path) in &nodes {
                probes.push(probe_encode(ffmpeg, dir, enc, family, Some((id, path)), ProbeDepth::Eight).await);
            }
        } else {
            probes.push(probe_encode(ffmpeg, dir, enc, family, None, ProbeDepth::Eight).await);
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
        let mut depths =
            EncoderDepths { encoder: enc.clone(), family: *family, device: node.as_ref().map(|n| n.0.clone()), bit_depths: vec![8], ten_bit_failure: None };
        if claims_ten(details.iter().find(|d| &d.name == enc)) {
            let node = node.as_ref().map(|(id, path)| (id.as_str(), path.as_str()));
            match probe_encode(ffmpeg, dir, enc, *family, node, ProbeDepth::Ten).await.failure {
                None => depths.bit_depths.push(10),
                f => depths.ten_bit_failure = f,
            }
        }
        encoder_depths.push(depths);
    }
    encoder_depths.truncate(MAX_PROBES);
    // Decode probes: every hardware decode path of a family the worker
    // knows, spelled as passes will spell it.
    for accel in &hwaccels {
        let family = match accel.as_str() {
            "vaapi" => HwFamily::Vaapi,
            "qsv" => HwFamily::Qsv,
            "cuda" => HwFamily::Nvenc,
            "videotoolbox" => HwFamily::Videotoolbox,
            "vulkan" => HwFamily::Vulkan,
            _ => continue,
        };
        for codec in DECODE_CODECS {
            let Some(sample) = make_sample(ffmpeg, dir, codec, &names, &proven).await else { continue };
            if needs_node(family) && !nodes.is_empty() {
                for (id, path) in &nodes {
                    probes.push(probe_decode(ffmpeg, dir, dialect.as_ref(), codec, family, Some((id, path)), &sample).await);
                }
            } else {
                probes.push(probe_decode(ffmpeg, dir, dialect.as_ref(), codec, family, None, &sample).await);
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
    use scryer_transcode_command::VideoEncoder;
    use scryer_transcode_link::checkin::{FfmpegCapabilities, Listing};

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
            ("hevc_nvenc", HwFamily::Nvenc, None, "format=p010le -c:v hevc_nvenc -profile:v main10"),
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
        };
        assert!(claims_ten(None));
        assert!(claims_ten(Some(&detail(&[]))), "a surface-only encoder");
        assert!(claims_ten(Some(&detail(&[8, 10]))));
        assert!(!claims_ten(Some(&detail(&[8]))));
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
