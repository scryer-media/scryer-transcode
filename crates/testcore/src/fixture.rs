//! Test sources and a way to run a composed pass against a local file.
//!
//! Two ffmpeg binaries take part. The fixture ffmpeg makes test sources and
//! needs encoders and muxers a production build leaves out (libx264, the
//! audio encoders, the MP4 muxer, the lavfi input device):
//! `SCRYER_TX_FIXTURE_FFMPEG`, else the `ffmpeg` on `PATH`. The ffmpeg under
//! test runs the passes and the worker: `SCRYER_TX_FFMPEG`, else the fixture
//! one. Tests that need either skip when there is none, and a test that
//! needs an encoder one of them lacks skips naming that encoder.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use scryer_transcode_link::messages::Arg;
use serde_json::Value;

/// A fresh, empty folder under the system temporary folder.
pub fn temp(tag: &str) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!("scryer-txc-{tag}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let name = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
    std::env::split_paths(&path).map(|d| d.join(&name)).find(|p| p.is_file())
}

/// The binary a variable names; a name that is not a file is a mistake in
/// the test set-up, not a reason to skip.
fn from_env(var: &str) -> Option<PathBuf> {
    let v = std::env::var_os(var).filter(|v| !v.is_empty())?;
    let p = PathBuf::from(v);
    assert!(p.is_file(), "{var} names no file: {}", p.display());
    Some(p)
}

/// The ffmpeg that makes test sources: `SCRYER_TX_FIXTURE_FFMPEG`, else the
/// `ffmpeg` on `PATH`.
pub fn fixture_ffmpeg() -> Option<PathBuf> {
    from_env("SCRYER_TX_FIXTURE_FFMPEG").or_else(|| on_path("ffmpeg"))
}

/// The ffmpeg under test, which runs passes and the worker:
/// `SCRYER_TX_FFMPEG`, else the fixture ffmpeg.
pub fn ffmpeg_under_test() -> Option<PathBuf> {
    from_env("SCRYER_TX_FFMPEG").or_else(fixture_ffmpeg)
}

pub fn ffprobe() -> Option<PathBuf> {
    on_path("ffprobe")
}

/// The release of the ffmpeg under test, read as the worker reads it.
/// `None` without one or for a build from git.
pub fn ffmpeg_release() -> Option<scryer_transcode_link::checkin::FfmpegRelease> {
    let out = Command::new(ffmpeg_under_test()?).args(["-hide_banner", "-version"]).output().ok()?;
    scryer_transcode_link::checkin::FfmpegRelease::from_version_line(String::from_utf8_lossy(&out.stdout).lines().next()?)
}

/// The encoders an ffmpeg lists, by name.
pub fn encoders(ffmpeg: &Path) -> Vec<String> {
    let out = Command::new(ffmpeg).args(["-hide_banner", "-encoders"]).output().expect("ffmpeg -encoders");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .skip_while(|l| !l.trim_start().starts_with("------"))
        .skip(1)
        .filter_map(|l| l.split_whitespace().nth(1).map(str::to_string))
        .collect()
}

/// Which of `wanted` the fixture ffmpeg and the ffmpeg under test lack, as
/// skip messages naming each binary's missing encoders; empty when both
/// have every one. Either binary missing altogether is reported as such.
pub fn missing(fixture: &[&str], under_test: &[&str]) -> Vec<String> {
    let mut out = vec![];
    for (role, bin, wanted) in [("fixture", fixture_ffmpeg(), fixture), ("under test", ffmpeg_under_test(), under_test)] {
        let Some(bin) = bin else {
            out.push(format!("no {role} ffmpeg"));
            continue;
        };
        let have = encoders(&bin);
        let lack: Vec<&str> = wanted.iter().copied().filter(|e| !have.iter().any(|h| h == e)).collect();
        if !lack.is_empty() {
            out.push(format!("the {role} ffmpeg ({}) has no {} encoder", bin.display(), lack.join(", ")));
        }
    }
    out
}

/// True when both binaries have the encoders; otherwise prints which are
/// missing, prefixed with `test`, and returns false.
pub fn have_encoders(test: &str, fixture: &[&str], under_test: &[&str]) -> bool {
    let m = missing(fixture, under_test);
    for line in &m {
        eprintln!("{test}: skipped: {line}");
    }
    m.is_empty()
}

/// Video encoders a pass may be composed with, in order of preference, and
/// their quality arguments.
const VIDEO_ENCODERS: &[&str] = &["libx264", "libx265", "libsvtav1", "hevc_videotoolbox", "h264_videotoolbox", "hevc_nvenc", "av1_nvenc"];

/// Quality arguments for a pass's video encoder.
pub fn quality_args(encoder: &str) -> Vec<String> {
    let q: &[&str] = match encoder {
        "libx264" | "libx265" => &["-preset", "veryfast", "-crf", "30"],
        "libsvtav1" => &["-preset", "10", "-crf", "35"],
        e if e.ends_with("_videotoolbox") => &["-b:v", "2M"],
        _ => &["-preset", "p4", "-cq", "30"],
    };
    q.iter().map(|s| s.to_string()).collect()
}

/// The video encoder passes under test use: `SCRYER_TX_E2E_ENCODER` when
/// set, else the first of [`VIDEO_ENCODERS`] the ffmpeg under test lists.
/// `Err` says why there is none.
pub fn video_encoder_under_test() -> Result<String, String> {
    let bin = ffmpeg_under_test().ok_or("no ffmpeg under test")?;
    let have = encoders(&bin);
    let pick = match std::env::var("SCRYER_TX_E2E_ENCODER") {
        Ok(e) if !e.is_empty() => e,
        _ => VIDEO_ENCODERS
            .iter()
            .find(|e| have.iter().any(|h| h == *e))
            .map(|e| e.to_string())
            .ok_or_else(|| format!("the ffmpeg under test ({}) has none of the video encoders {}", bin.display(), VIDEO_ENCODERS.join(", ")))?,
    };
    if !have.contains(&pick) {
        return Err(format!("the ffmpeg under test ({}) has no {pick} encoder", bin.display()));
    }
    Ok(pick)
}

fn run_with(bin: Option<PathBuf>, role: &str, args: &[String]) {
    let bin = bin.unwrap_or_else(|| panic!("no {role} ffmpeg"));
    let out = Command::new(&bin).args(["-hide_banner", "-nostdin", "-y", "-v", "error"]).args(args).output().unwrap();
    assert!(out.status.success(), "{role} ffmpeg {} {args:?}: {}", bin.display(), String::from_utf8_lossy(&out.stderr));
}

/// Run the fixture ffmpeg; panics with its log on failure.
pub fn run_fixture(args: &[String]) {
    run_with(fixture_ffmpeg(), "fixture", args)
}

/// Run the ffmpeg under test; panics with its log on failure.
pub fn run_under_test(args: &[String]) {
    run_with(ffmpeg_under_test(), "under test", args)
}

pub fn probe(args: &[&str], file: &Path) -> Value {
    let out = Command::new(ffprobe().expect("ffprobe")).args(args).arg(file).output().unwrap();
    assert!(out.status.success(), "ffprobe: {}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

pub fn probe_text(args: &[&str], file: &Path) -> String {
    probe(args, file).to_string()
}

/// A composed pass as a local ffmpeg command line: the link input becomes
/// `input`, scratch names land in `scratch`, standard output in `side`.
pub fn local_argv(args: &[Arg], input: &Path, scratch: &Path, side: &Path) -> Vec<String> {
    args.iter()
        .map(|a| match a {
            Arg::Lit(s) => s.clone(),
            Arg::Scratch(n) => scratch.join(n).display().to_string(),
            Arg::LinkInput => input.display().to_string(),
            Arg::Stdout => side.display().to_string(),
            Arg::Device(d) => panic!("no device {d} in local runs"),
            Arg::Filters(fs) => scryer_transcode_link::messages::render_filters(fs),
        })
        .collect()
}

/// Packets of one stream: (pts, dts) with `None` for N/A.
pub fn packets(file: &Path, stream: usize) -> Vec<(Option<i64>, Option<i64>)> {
    let v = probe(&["-v", "error", "-select_streams", &stream.to_string(), "-show_entries", "packet=pts,dts", "-of", "json"], file);
    v["packets"].as_array().unwrap().iter().map(|p| (p["pts"].as_i64(), p["dts"].as_i64())).collect()
}

/// The blocks of a Matroska file, read without any codec parser (ffprobe's
/// parsers drop TrueHD units before the first major sync, for one):
/// (track, timestamp in ms, frames in the block).
pub fn mkv_blocks(file: &Path) -> Vec<(u64, i64, usize)> {
    fn vint(b: &[u8], strip: bool) -> Option<(u64, usize)> {
        let first = *b.first()?;
        let len = first.leading_zeros() as usize + 1;
        if len > 8 || b.len() < len {
            return None;
        }
        let mut v = if strip { (first as u64) & (0xFF >> len) } else { first as u64 };
        for x in &b[1..len] {
            v = (v << 8) | *x as u64;
        }
        Some((v, len))
    }
    fn walk(b: &[u8], cluster_ts: &mut i64, out: &mut Vec<(u64, i64, usize)>) {
        let mut i = 0;
        while i < b.len() {
            let Some((id, il)) = vint(&b[i..], false) else { return };
            let Some((size, sl)) = vint(&b[i + il..], true) else { return };
            let start = i + il + sl;
            // An unknown size (all ones) runs to the end of the parent.
            let end = if size == (1u64 << (7 * sl)) - 1 { b.len() } else { (start + size as usize).min(b.len()) };
            let data = &b[start..end];
            match id {
                0x18538067 | 0x1F43B675 | 0xA0 => walk(data, cluster_ts, out),
                0xE7 => *cluster_ts = data.iter().fold(0i64, |a, x| (a << 8) | *x as i64),
                0xA3 | 0xA1 => {
                    if let Some((track, tl)) = vint(data, true) {
                        let rel = i16::from_be_bytes([data[tl], data[tl + 1]]) as i64;
                        let flags = data[tl + 2];
                        let frames = if flags & 0x06 != 0 { data[tl + 3] as usize + 1 } else { 1 };
                        out.push((track, *cluster_ts + rel, frames));
                    }
                }
                _ => {}
            }
            i = end;
        }
    }
    let b = std::fs::read(file).unwrap();
    let mut out = vec![];
    walk(&b, &mut 0, &mut out);
    out
}

fn vint_size(n: u64) -> Vec<u8> {
    // Eight-byte size: 0x01 then seven bytes.
    let mut v = vec![0x01];
    v.extend_from_slice(&n.to_be_bytes()[1..]);
    v
}

fn el(id: u32, data: &[u8]) -> Vec<u8> {
    let idb = id.to_be_bytes();
    let skip = idb.iter().position(|b| *b != 0).unwrap_or(3);
    let mut v = idb[skip..].to_vec();
    v.extend(vint_size(data.len() as u64));
    v.extend_from_slice(data);
    v
}

fn uint(id: u32, n: u64) -> Vec<u8> {
    el(id, &n.to_be_bytes())
}

/// A Matroska file with one audio track whose blocks each carry `per_block`
/// frames (fixed-size lacing when they are equal, Xiph lacing otherwise),
/// with no block or default duration, so the demuxer gives every lace after
/// the first no timestamp of its own. `frame_samples` is one frame's length
/// in samples; block timestamps are whole milliseconds, rounded down from the
/// exact sample position, as a muxer writes them.
pub fn laced_mkv(out: &Path, codec_id: &str, sample_rate: f64, channels: u64, frames: &[Vec<u8>], frame_samples: i64, per_block: usize) {
    let sr = sample_rate as i64;
    let ebml = el(
        0x1A45DFA3,
        &[uint(0x4286, 1), uint(0x42F7, 1), uint(0x42F2, 4), uint(0x42F3, 8), el(0x4282, b"matroska"), uint(0x4287, 4), uint(0x4285, 2)].concat(),
    );
    let info = el(0x1549A966, &[uint(0x2AD7B1, 1_000_000), el(0x4D80, b"fixture"), el(0x5741, b"fixture")].concat());
    let audio = el(0xE1, &[el(0xB5, &sample_rate.to_be_bytes()), uint(0x9F, channels)].concat());
    let entry = el(0xAE, &[uint(0xD7, 1), uint(0x73C5, 1), uint(0x83, 2), uint(0x9C, 1), el(0x86, codec_id.as_bytes()), audio].concat());
    let tracks = el(0x1654AE6B, &entry);
    let mut body = [info, tracks].concat();
    for (bi, chunk) in frames.chunks(per_block).enumerate() {
        let size = chunk[0].len();
        let ts = (bi * per_block) as i64 * frame_samples * 1000 / sr;
        let mut block = vec![0x81, 0, 0];
        if chunk.len() > 1 && chunk.iter().all(|f| f.len() == size) {
            block.push(0x80 | 0x04);
            block.push((chunk.len() - 1) as u8);
        } else if chunk.len() > 1 {
            // Xiph lacing: each size but the last as a run of 255s plus the rest.
            block.push(0x80 | 0x02);
            block.push((chunk.len() - 1) as u8);
            for f in &chunk[..chunk.len() - 1] {
                block.extend(std::iter::repeat_n(255u8, f.len() / 255));
                block.push((f.len() % 255) as u8);
            }
        } else {
            block.push(0x80);
        }
        for f in chunk {
            block.extend_from_slice(f);
        }
        body.extend(el(0x1F43B675, &[uint(0xE7, ts as u64), el(0xA3, &block)].concat()));
    }
    let seg = el(0x18538067, &body);
    std::fs::write(out, [ebml, seg].concat()).unwrap();
}

/// An H.264 + AAC MP4 cut by stream copy at a point between key frames: the
/// MP4 muxer keeps the frames from the key frame before the cut and writes
/// an edit list that discards them (ffprobe flags them `D`), so the
/// earliest pts is negative while the first frame shown is at 0.
pub fn edit_list_mp4(dir: &Path) -> PathBuf {
    let src = dir.join("src.mp4");
    let cut = dir.join("cut.mp4");
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    run_fixture(
        &[
            s(&["-f", "lavfi", "-i", "testsrc2=size=320x180:rate=25:duration=12", "-f", "lavfi", "-i", "sine=sample_rate=48000:duration=12"]),
            s(&["-c:v", "libx264", "-preset", "veryfast", "-g", "50", "-bf", "2", "-c:a", "aac", "-shortest"]),
            vec![src.display().to_string()],
        ]
        .concat(),
    );
    run_fixture(&[s(&["-ss", "3.5", "-i"]), vec![src.display().to_string()], s(&["-c", "copy"]), vec![cut.display().to_string()]].concat());
    cut
}

/// 20 s of H.264 video (25 fps, a key frame every 2 s) and a stereo chirp
/// (no period, so a sample offset shows) encoded with `audio`, in
/// `container` ("mkv" or "mp4").
pub fn av_source(dir: &Path, name: &str, audio: &[&str], sample_rate: u32, container: &str) -> PathBuf {
    av_source_secs(dir, name, audio, sample_rate, container, 20)
}

/// [`av_source`] of `secs` seconds. The chirp's frequency is folded every
/// 10 s so it stays audible however long the source is.
pub fn av_source_secs(dir: &Path, name: &str, audio: &[&str], sample_rate: u32, container: &str, secs: u32) -> PathBuf {
    let out = dir.join(format!("{name}.{container}"));
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let chirp = if secs <= 20 {
        format!("aevalsrc=exprs=sin(2*PI*(200+40*t)*t)|0.5*sin(2*PI*(300+20*t)*t):s={sample_rate}:d={secs}")
    } else {
        format!("aevalsrc=exprs=sin(2*PI*(200+40*mod(t\\,10))*mod(t\\,10))|0.5*sin(2*PI*(300+20*mod(t\\,10))*mod(t\\,10)):s={sample_rate}:d={secs}")
    };
    run_fixture(
        &[
            vec!["-f".into(), "lavfi".into(), "-i".into(), format!("testsrc2=size=160x90:rate=25:duration={secs}"), "-f".into(), "lavfi".into(), "-i".into()],
            vec![chirp],
            s(&["-c:v", "libx264", "-preset", "veryfast", "-g", "50", "-bf", "0"]),
            s(audio),
            vec![out.display().to_string()],
        ]
        .concat(),
    );
    out
}

/// One audio stream of a file, decoded to 48 kHz stereo, first channel.
pub fn decode_first_channel(file: &Path, stream: usize) -> Vec<i16> {
    let raw = file.with_extension("s16");
    run_fixture(&[
        "-i".into(),
        file.display().to_string(),
        "-map".into(),
        format!("0:{stream}"),
        "-ar".into(),
        "48000".into(),
        "-ac".into(),
        "2".into(),
        "-f".into(),
        "s16le".into(),
        raw.display().to_string(),
    ]);
    let b = std::fs::read(&raw).unwrap();
    b.as_chunks::<4>().0.iter().map(|c| i16::from_le_bytes([c[0], c[1]])).collect()
}

/// The offset `d` (samples) at which `part` best matches `whole[start + d..]`,
/// over `part[skip..skip + len]`, searched within ±`reach`.
pub fn best_offset(whole: &[i16], part: &[i16], start: usize, skip: usize, len: usize, reach: i64) -> (i64, f64) {
    let mut best = (0, f64::INFINITY);
    for d in -reach..=reach {
        let at = start as i64 + skip as i64 + d;
        if at < 0 || at as usize + len > whole.len() || skip + len > part.len() {
            continue;
        }
        let w = &whole[at as usize..at as usize + len];
        let e: f64 = w.iter().zip(&part[skip..skip + len]).map(|(a, b)| (*a as f64 - *b as f64).abs()).sum::<f64>() / len as f64;
        if e < best.1 {
            best = (d, e);
        }
    }
    best
}

/// TrueHD access units (40 samples at 48 kHz) of a test tone. Each unit's
/// first two bytes carry its length in 16-bit words (low 12 bits).
pub fn truehd_frames(dir: &Path, seconds: u32) -> Vec<Vec<u8>> {
    let raw = dir.join("tone.thd");
    run_fixture(&[
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        // A chirp, not a tone: no two stretches match, so an alignment
        // check cannot settle on a whole number of periods.
        format!("aevalsrc=exprs=sin(2*PI*(200+40*t)*t)|0.5*sin(2*PI*(300+20*t)*t):s=48000:d={seconds}"),
        "-ac".into(),
        "2".into(),
        "-c:a".into(),
        "truehd".into(),
        "-strict".into(),
        "-2".into(),
        "-f".into(),
        "truehd".into(),
        raw.display().to_string(),
    ]);
    let data = std::fs::read(&raw).unwrap();
    let mut out = vec![];
    let mut i = 0;
    while i + 2 <= data.len() {
        let len = ((u16::from_be_bytes([data[i], data[i + 1]]) & 0x0FFF) as usize) * 2;
        assert!(len >= 4 && i + len <= data.len(), "TrueHD unit length");
        out.push(data[i..i + len].to_vec());
        i += len;
    }
    out
}

/// AC-3 frames (1536 samples, 32 ms at 48 kHz) of a test tone, all the same
/// size (constant bit rate).
pub fn ac3_frames(dir: &Path, seconds: u32) -> Vec<Vec<u8>> {
    let raw = dir.join("tone.ac3");
    run_fixture(&[
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        format!("sine=frequency=440:sample_rate=48000:duration={seconds}"),
        "-ac".into(),
        "2".into(),
        "-c:a".into(),
        "ac3".into(),
        "-b:a".into(),
        "192k".into(),
        "-f".into(),
        "ac3".into(),
        raw.display().to_string(),
    ]);
    let data = std::fs::read(&raw).unwrap();
    // 192 kb/s at 48 kHz: 768 bytes a frame.
    let frames: Vec<Vec<u8>> = data.chunks(768).map(<[u8]>::to_vec).collect();
    assert!(frames.iter().all(|f| f.len() == 768 && f[0] == 0x0B && f[1] == 0x77), "constant-size AC-3 frames");
    frames
}
