//! What this worker's ffmpeg can do, proven rather than listed.
//!
//! `ffmpeg -encoders` lists what the build was configured with, not what
//! works on this machine. Every hardware encoder the worker would use gets a
//! real probe encode to a scratch file, and every hardware decode path a
//! probe decode whose frames must stay on the device; only probes that pass
//! count. A failure is typed from what the worker saw of the process (spawn,
//! exit status, time limit, output size), never from ffmpeg's log text.
//!
//! Probes run at start, on the slow recheck interval and on
//! `Push::Recheck`; never per heartbeat.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use scryer_transcode_link::checkin::{
    Ffmpeg, FfmpegRelease, FfmpegSource, GpuDevice, Hardware, HwProbe, MAX_DEVICES, MAX_ENCODERS, MAX_PROBES, MAX_TEXT, ProbeFailure, ProbeKind,
};
use scryer_transcode_link::messages::HwFamily;

/// Output codecs the core may ask for.
pub const CODECS: &[&str] = &["av1", "hevc", "h264"];
/// Software encoders the worker would use: video, then audio.
pub const SOFTWARE_VIDEO: &[&str] = &["libsvtav1", "libx265", "libaom-av1"];
pub const SOFTWARE_AUDIO: &[&str] = &["libopus"];
/// Bound on one probe run.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound on `-version`, `-encoders` and `-hwaccels`.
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

/// Names from `-encoders`: lines like ` V....D libsvtav1  ...`, with their
/// media type letter.
pub fn codec_list(text: &str) -> Vec<(char, String)> {
    text.lines()
        .skip_while(|l| !l.trim_start().starts_with("------"))
        .skip(1)
        .filter_map(|l| {
            let mut parts = l.split_whitespace();
            let flags = parts.next()?;
            let name = parts.next()?;
            let kind = flags.chars().next()?;
            (name.len() <= 64).then(|| (kind, name.to_string()))
        })
        .collect()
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
async fn probe_decode(ffmpeg: &Path, dir: &Path, codec: &str, family: HwFamily, node: Option<(&str, &str)>, sample: &Path) -> HwProbe {
    let out = dir.join(format!("dec-{codec}-{family:?}.mkv"));
    let _ = std::fs::remove_file(&out);
    let failure = match (family.hwaccel(), needs_node(family) && node.is_none()) {
        (_, true) => Some(ProbeFailure::DeviceMissing),
        (None, _) => Some(ProbeFailure::Unknown),
        (Some((accel, outfmt)), false) => {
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
        p.ffmpeg = Some(Ffmpeg { found: false, version: None, release: None, source, encoders: vec![] });
        return p;
    };
    let mut version = String::from_utf8_lossy(&v.stdout).lines().next().unwrap_or_default().to_string();
    version.truncate(MAX_TEXT);
    let listed = match run(ffmpeg, &strings(&["-hide_banner", "-encoders"]), LIST_TIMEOUT).await {
        Ok(r) if r.success => codec_list(&String::from_utf8_lossy(&r.stdout)),
        _ => vec![],
    };
    let names: Vec<String> = listed.iter().map(|(_, n)| n.clone()).collect();
    let mut encoders: Vec<String> = SOFTWARE_VIDEO.iter().chain(SOFTWARE_AUDIO).filter(|e| names.iter().any(|n| n == *e)).map(|e| e.to_string()).collect();
    encoders.truncate(MAX_ENCODERS);
    p.software_video = SOFTWARE_VIDEO.iter().filter(|e| encoders.iter().any(|n| n == *e)).count();
    let release = FfmpegRelease::from_version_line(&version);
    p.ffmpeg = Some(Ffmpeg { found: v.success, version: (!version.is_empty()).then_some(version), release, source, encoders: encoders.clone() });
    if !v.success {
        return p;
    }
    let hwaccels = match run(ffmpeg, &strings(&["-hide_banner", "-hwaccels"]), LIST_TIMEOUT).await {
        Ok(r) if r.success => hwaccel_list(&String::from_utf8_lossy(&r.stdout)),
        _ => vec![],
    };
    if crate::fsx::private_dir(dir).is_err() {
        return p;
    }
    let nodes = render_nodes();
    let mut devices: Vec<GpuDevice> = nodes.iter().map(|(id, _)| GpuDevice { id: id.clone(), families: vec![] }).collect();
    let mut probes = Vec::new();
    // Encode probes: every hardware encoder of a codec the core asks for,
    // on every render node when the family needs one.
    for (kind, enc) in &listed {
        let Some(family) = HwFamily::of_encoder(enc) else { continue };
        if *kind != 'V' || !CODECS.contains(&enc.split('_').next().unwrap_or("")) {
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
    // Decode probes: every hardware decode path of a family the worker knows.
    for accel in &hwaccels {
        let family = match accel.as_str() {
            "vaapi" => HwFamily::Vaapi,
            "qsv" => HwFamily::Qsv,
            "cuda" => HwFamily::Nvenc,
            "videotoolbox" => HwFamily::Videotoolbox,
            "vulkan" => HwFamily::Vulkan,
            _ => continue,
        };
        for codec in CODECS {
            let Some(sample) = make_sample(ffmpeg, dir, codec, &names, &proven).await else { continue };
            if needs_node(family) && !nodes.is_empty() {
                for (id, path) in &nodes {
                    probes.push(probe_decode(ffmpeg, dir, codec, family, Some((id, path)), &sample).await);
                }
            } else {
                probes.push(probe_decode(ffmpeg, dir, codec, family, None, &sample).await);
            }
        }
    }
    probes.truncate(MAX_PROBES);
    for pr in probes.iter().filter(|p| p.passed()) {
        if let Some(d) = pr.device.as_ref().and_then(|id| devices.iter_mut().find(|d| &d.id == id))
            && !d.families.contains(&pr.family)
        {
            d.families.push(pr.family);
        }
    }
    p.hardware_video = probes.iter().filter(|p| p.kind == ProbeKind::Encode && p.passed()).count();
    p.proven = nodes.into_iter().filter(|(id, _)| devices.iter().any(|d| &d.id == id && !d.families.is_empty())).collect();
    p.hardware = Hardware { devices, probes };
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
        let enc = " V..... = Video\n ------\n V....D libx265   HEVC\n A....D libopus  Opus\n V....D hevc_vaapi  HEVC\n";
        assert_eq!(codec_list(enc), vec![('V', "libx265".into()), ('A', "libopus".into()), ('V', "hevc_vaapi".into())]);
        assert_eq!(hwaccel_list("Hardware acceleration methods:\nvaapi\ncuda\n\n"), vec!["vaapi", "cuda"]);
        assert!(codec_list("no table").is_empty());
    }

    #[tokio::test]
    async fn a_missing_ffmpeg_is_reported_not_guessed() {
        let d = temp("probe-missing");
        let p = probe_all(&d.join("no-such-ffmpeg"), FfmpegSource::Operator, &d.join("p")).await;
        let f = p.ffmpeg.unwrap();
        assert!(!f.found && f.version.is_none() && f.encoders.is_empty());
        assert!(p.hardware.probes.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The ffmpeg under test: found, able to encode video with at least one
    /// listed software encoder or one hardware encoder whose probe passed,
    /// and every hardware probe either passed or failed with a typed kind.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_local_ffmpeg_is_probed() {
        let Some(ffmpeg) = crate::testutil::ffmpeg() else { return };
        let d = temp("probe");
        let p = probe_all(&ffmpeg, FfmpegSource::Operator, &d.join("p")).await;
        let f = p.ffmpeg.unwrap();
        assert!(f.found && f.version.as_deref().is_some_and(|v| v.starts_with("ffmpeg version")));
        for pr in &p.hardware.probes {
            eprintln!("probe {:?} {} {:?} -> {:?}", pr.kind, pr.name, pr.family, pr.failure);
            assert!(pr.failure != Some(ProbeFailure::Unknown), "{pr:?}");
        }
        assert!(p.software_video + p.hardware_video > 0, "no video encoder: software {:?}, probes {:?}", f.encoders, p.hardware.probes);
        assert_eq!(std::fs::read_dir(d.join("p")).unwrap().count(), 0, "probe files are removed");
        let _ = std::fs::remove_dir_all(&d);
    }
}
