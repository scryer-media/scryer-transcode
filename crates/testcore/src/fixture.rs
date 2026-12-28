//! Test sources and a way to run a composed pass against a local file.
//!
//! Two ffmpeg binaries take part. The fixture ffmpeg makes test sources and
//! needs encoders and muxers a production build leaves out (libx264, the
//! audio encoders, the MP4 muxer, the lavfi input device):
//! `SCRYER_TX_FIXTURE_FFMPEG`, else the `ffmpeg` on `PATH`. The ffmpeg under
//! test runs the passes and the worker: `SCRYER_TX_FFMPEG`, else the fixture
//! one.
//!
//! A test that needs an encoder or a binary that is missing is not run: the
//! build script (`build.rs`) reads both binaries and sets the cfgs a test's
//! `ignore` condition names, so the test runner lists it as ignored with
//! what it needs. At run time [`require`] checks the same needs again and
//! fails the test, rather than letting it pass without running, when the
//! binaries changed after the build.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use scryer_transcode_command::{
    Codecs, Command as PassCommand, Dialect, PassContext, PassSpec, RateControl, Refusal, SEGMENT_LIST, SEGMENT_PATTERN, STDOUT, VideoEncoder, X265Speed,
};
use scryer_transcode_link::listings::{Query, read_decoders, read_version};

use crate::caps;
use crate::compose::Quality;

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

/// The release of the ffmpeg under test, read as the worker reads it.
/// `None` without one or for a build from git.
pub fn ffmpeg_release() -> Option<scryer_transcode_link::checkin::FfmpegRelease> {
    caps::listed(&ffmpeg_under_test()?, Query::Version, read_version).ok()?.release()
}

/// The encoders an ffmpeg lists, by name, read as the worker reads them.
pub fn encoders(ffmpeg: &Path) -> Vec<String> {
    caps::encoders(ffmpeg).unwrap_or_else(|e| panic!("the encoders of {}: {e:?}", ffmpeg.display()))
}

/// The decoders an ffmpeg lists, by name.
pub fn decoders(ffmpeg: &Path) -> Vec<String> {
    let listed = caps::listed(ffmpeg, Query::Decoders, read_decoders);
    listed.unwrap_or_else(|e| panic!("the decoders of {}: {e:?}", ffmpeg.display())).into_iter().map(|d| d.name).collect()
}

/// The filters an ffmpeg lists.
pub fn filters(ffmpeg: &Path) -> Vec<String> {
    caps::filters(ffmpeg).unwrap_or_else(|e| panic!("the filters of {}: {e:?}", ffmpeg.display()))
}

/// Which of `wanted` the fixture ffmpeg and the ffmpeg under test lack,
/// one line per binary naming its missing encoders; empty when both have
/// every one. Either binary missing altogether is reported as such.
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

/// Fails the test when either binary lacks an encoder it needs. The test's
/// `ignore` condition names the same needs; this catches binaries that
/// changed after the build script read them.
pub fn require(fixture: &[&str], under_test: &[&str]) {
    let m = missing(fixture, under_test);
    assert!(m.is_empty(), "the test cannot run: {}", m.join("; "));
}

/// Speed and rate for a pass's video encoder.
pub fn quality(encoder: VideoEncoder) -> Quality {
    use scryer_transcode_command::Preset as Speed;
    let (preset, rate) = match encoder {
        VideoEncoder::X265 => (Some(Speed::X265 { speed: X265Speed::Veryfast }), RateControl::Crf { value: 30 }),
        VideoEncoder::SvtAv1 => (Some(Speed::SvtAv1 { level: 10 }), RateControl::Crf { value: 35 }),
        VideoEncoder::HevcNvenc | VideoEncoder::Av1Nvenc => (Some(Speed::Nvenc { level: 4 }), RateControl::Cq { value: 30 }),
        _ => (None, RateControl::Bitrate { bits_per_second: 2_000_000 }),
    };
    Quality { preset, rate: Some(rate) }
}

/// How the ffmpeg under test spells a pass: its release's dialect, or the
/// floor's for a build from git or an older one, on this OS.
pub fn local_dialect() -> Dialect {
    let release = ffmpeg_release().filter(|r| r.meets_floor()).unwrap_or(scryer_transcode_command::FFMPEG_FLOOR);
    Dialect::for_build(Some(release), scryer_transcode_command::Os::this_build()).expect("a dialect for this OS")
}

/// The video encoder passes under test use: `SCRYER_TX_E2E_ENCODER` when
/// set, else the first of [`crate::caps::VIDEO_ENCODERS`] the ffmpeg under
/// test lists. Fails the test when there is none.
pub fn video_encoder_under_test() -> VideoEncoder {
    let name = video_encoder_name_under_test();
    local_dialect().encoder_by_name(&name).unwrap_or_else(|| panic!("{name} is not an encoder a pass can name"))
}

fn video_encoder_name_under_test() -> String {
    let bin = ffmpeg_under_test().expect("no ffmpeg under test");
    let have = encoders(&bin);
    let pick = match std::env::var("SCRYER_TX_E2E_ENCODER") {
        Ok(e) if !e.is_empty() => e,
        _ => caps::VIDEO_ENCODERS
            .iter()
            .find(|e| have.iter().any(|h| h == *e))
            .map(|e| e.to_string())
            .unwrap_or_else(|| panic!("the ffmpeg under test ({}) has none of the video encoders {}", bin.display(), caps::VIDEO_ENCODERS.join(", "))),
    };
    assert!(have.contains(&pick), "the ffmpeg under test ({}) has no {pick} encoder", bin.display());
    pick
}

fn run_with(bin: Option<PathBuf>, role: &str, args: &[String]) {
    let bin = bin.unwrap_or_else(|| panic!("no {role} ffmpeg"));
    let out = Command::new(&bin).args(["-hide_banner", "-nostdin", "-y", "-v", "error"]).args(args).output().unwrap();
    assert!(out.status.success(), "{role} ffmpeg {} {args:?}: {}", bin.display(), String::from_utf8_lossy(&out.stderr));
}

/// A moving picture for sources made of fields: the lavfi `gradients`
/// source, `size` at `rate`, its options open for the caller to extend
/// (`:d=`, filters after a `,`). `gradients` draws its colours at random
/// unless given ("random" is their default, whatever the seed) and places
/// its line at random unless seeded, so both are pinned: every run reads the
/// same picture. The colours are far apart in brightness, which is what
/// `idet` compares, so its verdicts sit well clear of the field scan's
/// thresholds.
pub fn moving_picture(size: &str, rate: &str) -> String {
    format!("gradients=s={size}:r={rate}:speed=0.05:n=4:seed=1:c0=0x102080:c1=0xf0e040:c2=0x30a050:c3=0xe04090")
}

/// The fixture ffmpeg's output options for an MPEG-2 source made of fields:
/// coded as interlaced frames, top field first, unless `progressive`. One
/// encoding thread: the slice-threaded `mpeg2video` encoder codes the same
/// pictures differently from run to run, and a field scan's counts follow
/// the coding noise.
pub fn mpeg2_fields(progressive: bool) -> Vec<String> {
    let mut args = vec!["-c:v", "mpeg2video", "-threads", "1", "-q:v", "3", "-g", "15", "-bf", "2"];
    if !progressive {
        args.extend(["-flags", "+ildct+ilme", "-top", "1"]);
    }
    args.into_iter().map(str::to_string).collect()
}

/// How a stretch of a soft telecine's frames is paced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pace {
    /// Film: 3 and 2 fields in turn, 3 first.
    Film,
    /// 30000/1001 video: 2 fields each.
    Video,
}

/// A stretch of [`soft_telecine`].
#[derive(Debug, Clone, Copy)]
pub struct Stretch {
    pub frames: usize,
    pub pace: Pace,
    /// Fields of nothing before its first frame.
    pub gap: usize,
}

impl Stretch {
    pub fn film(frames: usize) -> Stretch {
        Stretch { frames, pace: Pace::Film, gap: 0 }
    }

    pub fn video(frames: usize) -> Stretch {
        Stretch { frames, pace: Pace::Video, gap: 0 }
    }

    pub fn after(self, gap: usize) -> Stretch {
        Stretch { gap, ..self }
    }

    fn fields(&self, i: usize) -> usize {
        if self.pace == Pace::Film && i.is_multiple_of(2) { 3 } else { 2 }
    }
}

/// A soft telecine as MPEG-2 in Matroska, its first frame at 1.5 s:
/// progressive pictures coded as a 30000/1001 stream, each shown for the 2
/// or 3 fields its `repeat_first_field` flag says, and timed so. No encoder
/// here writes the flags, so they are set in the coded stream: its sequence
/// at 30000/1001 and not progressive only, and each picture's
/// `top_field_first` and `repeat_first_field`. No B-pictures, so coded order
/// is shown order. 256 lines: a sequence that is not progressive only codes
/// its height in 32s.
pub fn soft_telecine(dir: &Path, name: &str, stretches: &[Stretch]) -> PathBuf {
    let frames: usize = stretches.iter().map(|s| s.frames).sum();
    let plain = dir.join(format!("{name}.plain.m2v"));
    let flagged = dir.join(format!("{name}.m2v"));
    let out = dir.join(format!("{name}.mkv"));
    let graph = format!("{},trim=end_frame={frames},format=yuv420p", moving_picture("320x256", "24000/1001"));
    let mut args: Vec<String> = ["-f", "lavfi", "-i", &graph].map(String::from).to_vec();
    args.extend(mpeg2_fields(true));
    args.extend(["-bf", "0", "-f", "mpeg2video", &plain.display().to_string()].map(String::from));
    run_fixture(&args);

    let mut coded = std::fs::read(&plain).unwrap();
    let mut top = true;
    let mut flags = stretches.iter().flat_map(|s| (0..s.frames).map(|i| s.fields(i) == 3)).map(|repeat| {
        let first = top;
        top ^= repeat;
        (first, repeat)
    });
    let mut pictures = 0;
    let mut at = 0;
    while let Some(i) = coded[at..].windows(3).position(|w| w == [0, 0, 1]).map(|i| at + i + 3) {
        match (coded[i], coded[i + 1] >> 4) {
            // The sequence header's frame_rate_code: 30000/1001.
            (0xB3, _) => coded[i + 4] = (coded[i + 4] & 0xF0) | 4,
            // The sequence extension's progressive_sequence.
            (0xB5, 1) => coded[i + 2] &= !0x08,
            // The picture coding extension's top_field_first and
            // repeat_first_field.
            (0xB5, 8) => {
                let (first, repeat) = flags.next().expect("a flag for each picture");
                coded[i + 4] = (coded[i + 4] & !0x82) | if first { 0x80 } else { 0 } | if repeat { 0x02 } else { 0 };
                pictures += 1;
            }
            _ => {}
        }
        at = i;
    }
    assert_eq!(pictures, frames, "every picture has its flags");
    std::fs::write(&flagged, coded).unwrap();

    // Each frame's time in fields, by its number.
    let (mut before, mut fields) = (0, 0);
    let mut time = String::new();
    for s in stretches {
        fields += s.gap;
        let i = format!("(N-{before})");
        let own = match s.pace {
            Pace::Film => format!("floor((5*{i}+1)/2)"),
            Pace::Video => format!("2*{i}"),
        };
        time += &format!("+gte(N,{before})*lt(N,{})*({fields}+{own})", before + s.frames);
        before += s.frames;
        fields += (0..s.frames).map(|i| s.fields(i)).sum::<usize>();
    }
    run_fixture(
        &[
            "-f",
            "mpegvideo",
            "-framerate",
            "30000/1001",
            "-i",
            &flagged.display().to_string(),
            "-c",
            "copy",
            "-bsf:v",
            &format!("setts=ts='(90000+1001*(0{time}))/60000/TB'"),
            &out.display().to_string(),
        ]
        .map(String::from),
    );
    out
}

/// Run the fixture ffmpeg; panics with its log on failure.
pub fn run_fixture(args: &[String]) {
    run_with(fixture_ffmpeg(), "fixture", args)
}

/// Run the ffmpeg under test; panics with its log on failure.
pub fn run_under_test(args: &[String]) {
    run_with(ffmpeg_under_test(), "under test", args)
}

/// The loopback route a local translation names; replaced by the file.
const LOCAL_URL: &str = "http://127.0.0.1:1/s/0";

/// A pass as the worker's translator writes it for the ffmpeg under test.
pub fn translated(spec: &PassSpec) -> PassCommand {
    translated_with(spec, Codecs::Unknown, Codecs::Unknown).unwrap_or_else(|e| panic!("the translator refuses a composed pass: {e:?}\n{spec:?}"))
}

/// A pass as the worker's translator writes it for the filters the ffmpeg
/// under test lists, given what its decoder and encoder listings hold.
pub fn translated_with(spec: &PassSpec, decoders: Codecs, encoders: Codecs) -> Result<PassCommand, Refusal> {
    let devices = std::collections::HashMap::new();
    let filters = filters(&ffmpeg_under_test().expect("no ffmpeg under test"));
    scryer_transcode_command::translate(
        spec,
        &local_dialect(),
        &PassContext {
            input: scryer_transcode_command::Input::Link(LOCAL_URL),
            devices: &devices,
            filters: scryer_transcode_command::Filters::Listed(&filters),
            decoders,
            encoders,
            fork: None,
        },
    )
}

/// A composed pass as a local ffmpeg command line: the link input becomes
/// `input`, scratch names land in `scratch`, standard output in `side`.
/// The worker's own run settings (no stdin, overwrite or not, the log level,
/// the protocol list a link input needs) are left to [`run_under_test`].
pub fn local_argv(spec: &PassSpec, input: &Path, scratch: &Path, side: &Path) -> Vec<String> {
    localize(translated(spec), input, scratch, side)
}

/// A translated pass as a local ffmpeg command line, as [`local_argv`].
pub fn localize(c: PassCommand, input: &Path, scratch: &Path, side: &Path) -> Vec<String> {
    let dialect = local_dialect();
    let mut argv = c.argv;
    // A preview run's retry overwrites its first try's files.
    assert!(argv[0] == "-nostdin" && (argv[1] == "-n" || argv[1] == "-y"), "{argv:?}");
    argv.drain(..2);
    let level = dialect.log_level();
    assert_eq!(&argv[..level.len()], level);
    argv.drain(..level.len());
    let w = argv.iter().position(|a| a == "-protocol_whitelist").unwrap();
    argv.drain(w..w + 2);
    assert!(!argv.iter().any(|a| a == "-hwaccel_device"), "no device in local runs");
    argv.into_iter()
        .map(|a| match a.as_str() {
            LOCAL_URL => input.display().to_string(),
            SEGMENT_LIST | SEGMENT_PATTERN => scratch.join(&a).display().to_string(),
            STDOUT => side.display().to_string(),
            _ => a,
        })
        .collect()
}

/// The packets of the stream at ffmpeg index `stream` of a Matroska file,
/// as the demuxer gives them.
pub fn packets(file: &Path, stream: usize) -> Vec<crate::facts::Packet> {
    let m = crate::mkv::Mkv::read(file).unwrap();
    let number = m.track_at(stream).unwrap().number;
    m.packets(number)
}

/// The blocks of a Matroska file, read without any codec parser: (track,
/// timestamp in ms, frames in the block).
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
/// an edit list that discards them (the demuxer flags them discarded), so the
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

/// An Opus track of a pass's output, decoded by the test core's own decoder
/// (`opus1`, a Rust port of libopus; not ffmpeg) from its first packet on.
pub struct OpusDecoded {
    /// The first channel, as the decoder puts it out: the pre-skip
    /// (Matroska `CodecDelay`) is not removed. Only the samples inside the
    /// windows asked for are kept, one vector per window.
    pub windows: Vec<Vec<i16>>,
    /// Samples the decoder put out, per channel.
    pub samples: usize,
    /// Pre-skip in samples at 48 kHz.
    pub pre_skip: i64,
    /// Each packet's block timestamp (ms, as stored) and decoded length in
    /// samples, in file order.
    pub packets: Vec<(i64, usize)>,
}

/// Decodes the Opus track at ffmpeg index `stream` of a Matroska file,
/// keeping the first channel's samples in `windows` (start, length; in
/// decoder output samples, pre-skip included).
pub fn opus_decode(file: &Path, stream: usize, windows: &[(usize, usize)]) -> OpusDecoded {
    let m = crate::mkv::Mkv::read(file).unwrap();
    let t = m.track_at(stream).unwrap();
    assert_eq!(t.codec_id, "A_OPUS", "stream {stream} of {}", file.display());
    let ch = t.channels.unwrap_or(2) as usize;
    let channels = if ch == 1 { opus1::Channels::Mono } else { opus1::Channels::Stereo };
    let mut dec = opus1::OpusDecoder::new(opus1::SampleRate::Hz48000, channels).unwrap();
    // 120 ms, the longest Opus packet.
    let max = 5760;
    let mut pcm = vec![0i16; max * ch];
    let mut out: Vec<Vec<i16>> = windows.iter().map(|_| vec![]).collect();
    let (mut at, mut packets) = (0usize, vec![]);
    for b in m.blocks.iter().filter(|b| b.track == t.number) {
        for f in &b.frames {
            let n = dec.decode_i16(f, max, &mut pcm).unwrap_or_else(|e| panic!("opus packet at {} ms: {e}", b.ts));
            packets.push((b.ts, n));
            for (w, (start, len)) in out.iter_mut().zip(windows) {
                let (lo, hi) = (at.max(*start), (at + n).min(start.saturating_add(*len)));
                if lo < hi {
                    w.extend(pcm[(lo - at) * ch..(hi - at) * ch].iter().step_by(ch));
                }
            }
            at += n;
        }
    }
    let pre_skip = ((t.codec_delay_ns as i128 * 48_000 + 500_000_000) / 1_000_000_000) as i64;
    OpusDecoded { windows: out, samples: at, pre_skip, packets }
}

/// Where `part` was found by [`best_offset`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Match {
    /// Samples away from where it was looked for.
    pub offset: i64,
    /// The mean difference of a sample there.
    pub error: f64,
}

/// The mean difference below which two stretches of the full-scale test
/// chirp are the same audio, coded or not. A full-scale sine's mean level is
/// 20 900; a chirp against another stretch of itself differs by as much.
pub const SAME_AUDIO: f64 = 2_000.0;

impl Match {
    /// The audio there is the same, not only the least different.
    pub fn is_same_audio(&self) -> bool {
        self.error < SAME_AUDIO
    }
}

/// The offset `d` (samples) at which `part` best matches `whole[start + d..]`,
/// over `part[skip..skip + len]`, searched within ±`reach`. `None` when there
/// is nothing to compare: `part` is too short, or `whole` is everywhere in
/// reach. The best match may still be a bad one: see
/// [`Match::is_same_audio`].
pub fn best_offset(whole: &[i16], part: &[i16], start: usize, skip: usize, len: usize, reach: i64) -> Option<Match> {
    let part = part.get(skip..skip + len).filter(|p| !p.is_empty())?;
    let mut best: Option<Match> = None;
    for offset in -reach..=reach {
        let window = usize::try_from((start + skip) as i64 + offset).ok().and_then(|at| whole.get(at..at + len));
        let Some(window) = window else { continue };
        let error = window.iter().zip(part).map(|(a, b)| (*a as f64 - *b as f64).abs()).sum::<f64>() / len as f64;
        if best.is_none_or(|b| error < b.error) {
            best = Some(Match { offset, error });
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A second of the test chirp.
    fn chirp(samples: usize) -> Vec<i16> {
        let at = |i: usize| i as f64 / 48_000.0;
        (0..samples).map(|i| ((2.0 * std::f64::consts::PI * (200.0 + 400.0 * at(i)) * at(i)).sin() * 32_767.0) as i16).collect()
    }

    #[test]
    fn audio_is_found_where_it_is_and_nowhere_when_too_short() {
        let whole = chirp(48_000);
        for offset in [-300, 0, 7] {
            let part = &whole[(10_000 + offset) as usize..];
            let found = best_offset(&whole, part, 10_000, 1000, 4800, 512).unwrap();
            assert_eq!(found, Match { offset, error: 0.0 });
            assert!(found.is_same_audio());
        }
        // Too short a part, or none of the whole in reach, matches nothing.
        assert_eq!(best_offset(&whole, &whole[..5799], 0, 1000, 4800, 512), None);
        assert_eq!(best_offset(&whole, &[], 0, 0, 0, 512), None);
        assert_eq!(best_offset(&whole, &whole, 48_000, 0, 4800, 512), None);
        // The least different of what is in reach is not the same audio.
        let elsewhere = best_offset(&whole, &whole[30_000..], 0, 0, 4800, 512).unwrap();
        assert!(!elsewhere.is_same_audio(), "{elsewhere:?}");
        let silence = best_offset(&whole, &[0; 4800], 0, 0, 4800, 512).unwrap();
        assert!(!silence.is_same_audio(), "{silence:?}");
    }
}
