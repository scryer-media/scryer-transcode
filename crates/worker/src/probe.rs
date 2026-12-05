//! What this worker's ffmpeg can do, proven rather than listed.
//!
//! `ffmpeg -encoders` lists what the build was configured with, not what
//! works on this machine. Every hardware encoder the worker would use gets a
//! real probe encode to a scratch file, and every hardware decode path a
//! probe decode whose frames must stay on the device; only probes that pass
//! count. A failure is typed from what the worker saw of the process (spawn,
//! exit status, time limit, output size), never from ffmpeg's log text.
//!
//! What the build lists is reported too (`listing`), read from all its
//! listings in parallel. Probes and listings run at start, on the slow
//! recheck interval and on
//! `Push::Recheck`; never per heartbeat.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use scryer_transcode_command::{Dialect, FFMPEG_FLOOR, Hwaccel, Os, VideoEncoder};
use scryer_transcode_link::checkin::{
    Ffmpeg, FfmpegBuild, FfmpegCapabilities, FfmpegRelease, FfmpegSource, GpuDevice, GpuVendor, Hardware, HwProbe, Listing, MAX_DEVICES, MAX_ENCODERS,
    MAX_PROBES, MAX_TEXT, MediaKind, ProbeFailure, ProbeKind, VideoEncoderDetail,
};

use crate::listing;
use scryer_transcode_link::messages::HwFamily;

/// Output codecs the core may ask for. H.264 is never an output.
pub const OUTPUT_CODECS: &[&str] = &["av1", "hevc"];
/// Source codecs a hardware decode path is probed with.
pub const DECODE_CODECS: &[&str] = &["av1", "hevc", "h264"];
/// Software encoders the worker would use: video, then audio.
pub const SOFTWARE_VIDEO: &[&str] = &["libsvtav1", "libx265", "libaom-av1"];
pub const SOFTWARE_AUDIO: &[&str] = &["libopus"];
/// Bound on one probe run.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound on each listing (`-version`, `-encoders`, `-decoders`,
/// `-hwaccels`, `-demuxers`, `-muxers`, `-filters`, `-bsfs`, `-protocols`,
/// `-buildconf`, `-h encoder=<name>`).
pub const LIST_TIMEOUT: Duration = Duration::from_secs(15);
/// Largest output read from a listing.
const MAX_LISTING: usize = 1 << 20;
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
    pub stdout: Vec<u8>,
}

/// Run ffmpeg to completion within `timeout`; standard error is discarded.
pub async fn run(ffmpeg: &Path, args: &[String], timeout: Duration) -> Result<Ran, ProbeFailure> {
    let child = ffmpeg_command(ffmpeg).args(args).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|_| ProbeFailure::SpawnFailed)?;
    // A probe is short and killed on drop; not tying it is not worth failing it.
    let _ = crate::child::after_spawn(&child);
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Err(_) => Err(ProbeFailure::Timeout),
        Ok(Err(_)) => Err(ProbeFailure::SpawnFailed),
        Ok(Ok(mut out)) => {
            out.stdout.truncate(MAX_LISTING);
            Ok(Ran { success: out.status.success(), stdout: out.stdout })
        }
    }
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// `-hwaccels` output.
pub fn hwaccel_list(text: &str) -> Vec<String> {
    text.lines().skip_while(|l| !l.starts_with("Hardware acceleration methods")).skip(1).map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect()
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

/// A listing's standard output; `None` when ffmpeg did not start, exited
/// non-zero or ran past [`LIST_TIMEOUT`].
async fn listing(ffmpeg: &Path, args: &[&str]) -> Option<String> {
    let mut a = strings(&["-hide_banner"]);
    a.extend(strings(args));
    match run(ffmpeg, &a, LIST_TIMEOUT).await {
        Ok(r) if r.success => Some(String::from_utf8_lossy(&r.stdout).into_owned()),
        _ => None,
    }
}

/// `-h encoder=<name>` for each video encoder a pass may name that ffmpeg
/// lists, all at once; in [`VideoEncoder::ALL`]'s order. The flag is set
/// when one of them could not be read.
async fn encoder_details(ffmpeg: &Path, dialect: Option<&Dialect>, listed: &[String]) -> (Vec<VideoEncoderDetail>, bool) {
    let mut set = tokio::task::JoinSet::new();
    for (i, e) in VideoEncoder::ALL.into_iter().enumerate() {
        let Some(name) = dialect.and_then(|d| d.encoder_name(e)) else { continue };
        if !listed.iter().any(|n| n == name) {
            continue;
        }
        let ffmpeg = ffmpeg.to_path_buf();
        set.spawn(async move {
            let text = listing(&ffmpeg, &["-h", &format!("encoder={name}")]).await;
            (i, text.map(|t| listing::encoder_help(&t, name, e)))
        });
    }
    let (mut out, mut failed) = (Vec::new(), false);
    while let Some(r) = set.join_next().await {
        match r {
            Ok((i, Some(Some(d)))) => out.push((i, d)),
            Ok((_, Some(None))) => {}
            _ => failed = true,
        }
    }
    out.sort_by_key(|(i, _)| *i);
    (out.into_iter().map(|(_, d)| d).collect(), failed)
}

/// What the build lists, read from all its listings at once, then the
/// detail of each video encoder a pass may name, at once. The `-hwaccels`
/// list goes into the hardware facts and is returned apart.
async fn capabilities(ffmpeg: &Path, version_text: &str, dialect: Option<&Dialect>) -> (FfmpegCapabilities, Vec<String>) {
    let (encoders, decoders, hwaccels, demuxers, muxers, filters, bsfs, protocols, buildconf) = tokio::join!(
        listing(ffmpeg, &["-encoders"]),
        listing(ffmpeg, &["-decoders"]),
        listing(ffmpeg, &["-hwaccels"]),
        listing(ffmpeg, &["-demuxers"]),
        listing(ffmpeg, &["-muxers"]),
        listing(ffmpeg, &["-filters"]),
        listing(ffmpeg, &["-bsfs"]),
        listing(ffmpeg, &["-protocols"]),
        listing(ffmpeg, &["-buildconf"]),
    );
    let mut unavailable = Vec::new();
    let mut read = |text: Option<String>, what: Listing| {
        if text.is_none() {
            unavailable.push(what);
        }
        text.unwrap_or_default()
    };
    let encoders = listing::codec_entries(&read(encoders, Listing::Encoders));
    let decoders = listing::codec_entries(&read(decoders, Listing::Decoders));
    let hwaccels = hwaccel_list(&read(hwaccels, Listing::Hwaccels));
    let demuxers = listing::format_names(&read(demuxers, Listing::Demuxers), 'D');
    let muxers = listing::format_names(&read(muxers, Listing::Muxers), 'E');
    let filters = listing::filter_names(&read(filters, Listing::Filters));
    let bitstream_filters = listing::bsf_names(&read(bsfs, Listing::BitstreamFilters));
    let (input_protocols, output_protocols) = listing::protocol_names(&read(protocols, Listing::Protocols));
    let buildconf = buildconf.map(|t| listing::configure_flags(&t));
    if buildconf.is_none() {
        unavailable.push(Listing::BuildConf);
    }
    let names: Vec<String> = encoders.iter().map(|e| e.name.clone()).collect();
    let (video_encoders, help_failed) = encoder_details(ffmpeg, dialect, &names).await;
    if help_failed {
        unavailable.push(Listing::EncoderHelp);
    }
    let (libraries, compiler) = listing::version_info(version_text);
    let build = FfmpegBuild {
        licence: buildconf.as_deref().map_or(Default::default(), listing::licence),
        configuration: buildconf.unwrap_or_default(),
        libraries,
        compiler,
    };
    let caps = FfmpegCapabilities {
        decoders,
        encoders,
        video_encoders,
        demuxers,
        muxers,
        filters,
        bitstream_filters,
        input_protocols,
        output_protocols,
        build,
        unavailable,
    };
    (caps, hwaccels)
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
fn device_args(family: HwFamily, node: Option<&str>) -> (Vec<String>, &'static str) {
    match (family, node) {
        (HwFamily::Vaapi, Some(dev)) => (strings(&["-init_hw_device", &format!("vaapi=hw:{dev}"), "-filter_hw_device", "hw"]), "format=nv12,hwupload"),
        (HwFamily::Qsv, Some(dev)) => (
            strings(&["-init_hw_device", &format!("vaapi=va:{dev}"), "-init_hw_device", "qsv=hw@va", "-filter_hw_device", "hw"]),
            "format=nv12,hwupload=extra_hw_frames=64",
        ),
        (HwFamily::Vulkan, _) => (strings(&["-init_hw_device", "vulkan=hw", "-filter_hw_device", "hw"]), "format=nv12,hwupload"),
        _ => (vec![], "format=nv12"),
    }
}

pub fn probe_encode_args(encoder: &str, family: HwFamily, node: Option<&str>, out: &Path) -> Vec<String> {
    encode_args(PROBE_SOURCE, encoder, family, node, out)
}

fn encode_args(source: &str, encoder: &str, family: HwFamily, node: Option<&str>, out: &Path) -> Vec<String> {
    let (dev, vf) = device_args(family, node);
    let mut a = strings(&["-nostdin", "-hide_banner", "-v", "error", "-y"]);
    a.extend(dev);
    a.extend(strings(&["-filter_complex", &format!("{source},{vf}"), "-c:v", encoder, "-f", "matroska"]));
    a.push(out.to_string_lossy().into_owned());
    a
}

fn file_len(p: &Path) -> u64 {
    std::fs::metadata(p).map_or(0, |m| m.len())
}

async fn probe_encode(ffmpeg: &Path, dir: &Path, encoder: &str, family: HwFamily, node: Option<(&str, &str)>) -> HwProbe {
    let out = dir.join(format!("enc-{encoder}-{}.mkv", node.map_or("none", |n| n.0)));
    let _ = std::fs::remove_file(&out);
    let failure = if needs_node(family) && node.is_none() {
        Some(ProbeFailure::DeviceMissing)
    } else {
        match run(ffmpeg, &probe_encode_args(encoder, family, node.map(|n| n.1), &out), PROBE_TIMEOUT).await {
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
        let a = encode_args(SAMPLE_SOURCE, enc, *family, node.as_ref().map(|n| n.1.as_str()), &path);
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
    let Ok(v) = run(ffmpeg, &strings(&["-hide_banner", "-version"]), LIST_TIMEOUT).await else {
        p.ffmpeg = Some(Ffmpeg::missing(source));
        return p;
    };
    let version_text = String::from_utf8_lossy(&v.stdout).into_owned();
    let mut version = version_text.lines().next().unwrap_or_default().to_string();
    version.truncate(MAX_TEXT);
    let release = FfmpegRelease::from_version_line(&version);
    // Passes and probes are spelled for the release; one older than the
    // floor is spelled as the floor.
    let dialect = Dialect::for_build(Some(release.filter(|r| r.meets_floor()).unwrap_or(FFMPEG_FLOOR)), Os::this_build()).ok();
    let (caps, hwaccels) = capabilities(ffmpeg, &version_text, dialect.as_ref()).await;
    let listed: Vec<(MediaKind, String)> = caps.encoders.iter().map(|e| (e.kind, e.name.clone())).collect();
    let names: Vec<String> = listed.iter().map(|(_, n)| n.clone()).collect();
    let mut encoders: Vec<String> = SOFTWARE_VIDEO.iter().chain(SOFTWARE_AUDIO).filter(|e| names.iter().any(|n| n == *e)).map(|e| e.to_string()).collect();
    encoders.truncate(MAX_ENCODERS);
    p.software_video = SOFTWARE_VIDEO.iter().filter(|e| encoders.iter().any(|n| n == *e)).count();
    p.ffmpeg =
        Some(Ffmpeg { found: v.success, version: (!version.is_empty()).then_some(version), release, source, encoders: encoders.clone(), capabilities: caps });
    if !v.success {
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
                probes.push(probe_encode(ffmpeg, dir, enc, family, Some((id, path))).await);
            }
        } else {
            probes.push(probe_encode(ffmpeg, dir, enc, family, None).await);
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
    p.hardware = Hardware { devices, probes, hwaccels };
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

    #[test]
    fn listings_parse() {
        assert_eq!(hwaccel_list("Hardware acceleration methods:\nvaapi\ncuda\n\n"), vec!["vaapi", "cuda"]);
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
}
