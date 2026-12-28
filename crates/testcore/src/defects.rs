//! Regression tests for the pass composer. Sources come from the fixture
//! ffmpeg; passes run on the ffmpeg under test (see [`crate::fixture`]).

use std::path::Path;

use scryer_transcode_command::{Decode, PassSpec, ResumeGrid, SourceFormat, VideoEncoder};

use crate::compose::*;
use crate::fixture::*;

fn copy_only_shape() -> Shape {
    // A shape whose only side track is the copied audio: the restart filter
    // under test is the same for every copied track.
    Shape { video_copy: true, side: vec![SideTrack { kind: SideKind::Copy, source_index: 0, tb_num: 1, tb_den: 1000 }], input_format: SourceFormat::Matroska }
}

fn preset() -> Preset {
    Preset { encoder: VideoEncoder::X265, decode: Decode::Software, quality: Quality::default(), audio: AudioMode::Copy, video_copy: true }
}

/// The worker's guard must accept every pass the composer writes: a fix the
/// guard refuses would only show up on a live job.
fn guarded(spec: &PassSpec) {
    use scryer_transcode_worker::guard::{PassContext, resolve_pass};
    let devices = std::collections::HashMap::new();
    let ctx = PassContext {
        input: scryer_transcode_command::Input::Link("http://127.0.0.1:1/s/0"),
        devices: &devices,
        filters: scryer_transcode_command::Filters::Unknown,
        decoders: Default::default(),
        encoders: Default::default(),
        fork: None,
    };
    if let Err(e) = resolve_pass(spec, &local_dialect(), &ctx, false) {
        panic!("the worker's guard refuses a composed pass: {e:?}\n{spec:?}");
    }
}

/// A run of the copy-only pass, from the start or resuming at `cut_ms`,
/// with the composer's drop filter or `drop` in its place. Returns the
/// side stream's packets. `drop` is filter text written straight onto the
/// command line, to see what ffmpeg's filter sees; a pass cannot say it.
fn copy_run(src: &Path, dir: &Path, cut_ms: Option<i64>, drop: Option<&str>) -> Vec<i64> {
    let r = Restart { ss: 0.0, vj: 0, copy_from_ms: vec![cut_ms], opus_kept: 0 };
    let args = pass_args(&preset(), &copy_only_shape(), &[], 0.0, &r, None).unwrap();
    assert!(args.video.is_none());
    guarded(&args);
    let side = dir.join("side.mkv");
    let mut argv = local_argv(&args, src, dir, &side);
    if let Some(d) = drop {
        match argv.iter().position(|a| a == "-bsf:0") {
            Some(i) => argv[i + 1] = d.into(),
            None => {
                let i = argv.iter().position(|a| a == "-c:0").unwrap();
                argv.splice(i + 2..i + 2, ["-bsf:0".to_string(), d.to_string()]);
            }
        }
    }
    run_under_test(&argv);
    mkv_blocks(&side)
        .into_iter()
        .map(|(_, ts, frames)| {
            assert_eq!(frames, 1);
            ts
        })
        .collect()
}

/// A copied packet the demuxer gives no pts (here a Matroska lace after the
/// first, as with a laced TrueHD track) is kept: `lt(pts,X)` alone would
/// drop it wherever it lies, because NOPTS reads as the most negative
/// number.
#[test]
#[cfg_attr(not(fixture_has = "truehd"), ignore = "needs the truehd encoder in the fixture ffmpeg")]
fn a_restart_keeps_copied_packets_that_have_no_pts() {
    require(&["truehd"], &[]);
    let dir = temp("nopts");
    let frames = truehd_frames(&dir, 4);
    let n = frames.len();
    let src = dir.join("laced.mkv");
    // Eight units a block: units 8k+1..8k+7 demux with neither pts nor dts.
    laced_mkv(&src, "A_TRUEHD", 48000.0, 2, &frames, 40, 8);
    let demuxed = packets(&src, 0);
    assert_eq!(demuxed.len(), n);
    let neither = demuxed.iter().filter(|p| p.pts.is_none()).count();
    eprintln!("demuxed {n} packets, {neither} without a timestamp");
    assert_eq!(neither, n - n.div_ceil(8));

    // The first run writes every packet; its timestamps are what the core's
    // ledger resumes from.
    let first = copy_run(&src, &dir, None, None);
    assert_eq!(first.len(), n);
    // Cut at a lace with no pts of its own: unit 803 is the fourth of its block.
    let k = 803;
    assert!(demuxed[k].pts.is_none());
    let cut = first[k];
    let want = first.iter().filter(|t| **t >= cut).count();

    // What the filter sees: ffmpeg fills in a dts for each copied packet
    // before its bitstream filters, so no packet reaches the filter without
    // one; pts stays unset.
    let lack = |e: &str| n - copy_run(&src, &dir, None, Some(e)).len();
    let (no_pts, no_dts) = (lack("noise=drop=eq(pts\\,nopts)"), lack("noise=drop=eq(dts\\,nopts)"));
    eprintln!("at the filter: {no_pts} packets without pts, {no_dts} without dts");
    assert_eq!(no_pts, neither);
    assert_eq!(no_dts, 0);

    let old = copy_run(&src, &dir, Some(cut), Some(&format!("noise=drop=lt(pts\\,{})", ms_to_ticks(cut, 1, 1000))));
    let new = copy_run(&src, &dir, Some(cut), None);
    eprintln!("cut at {cut} ms: lt(pts) kept {}, the composed filter kept {}, the first run has {want} at or after it", old.len(), new.len());
    assert!(old.len() < want, "the old filter loses packets without pts");
    eprintln!("first run around the cut: {:?}", &first[k - 10..k + 20]);
    eprintln!("restart starts: {:?}", &new[..20]);
    // Every packet at or after the cut, with the timestamps the first run gave it.
    assert_eq!(new.len(), want);
    let tail: Vec<i64> = first.iter().copied().filter(|t| *t >= cut).collect();
    assert_eq!(new, tail);
    let _ = std::fs::remove_dir_all(&dir);
}

struct OpusCheck {
    snap: Result<ResumeGrid, String>,
    /// The restart's audio against the first run's; `None` when either is
    /// too short to compare.
    found: Option<Match>,
}

impl OpusCheck {
    /// The restart goes on with the same audio, on the sample.
    fn lands(&self) -> bool {
        self.snap.is_ok() && self.found.is_some_and(|m| m.offset == 0 && m.is_same_audio())
    }
}

/// A first run and a restart holding `kept` Opus packets: where the
/// restart's audio lands against the first run's. Both side streams are
/// decoded by the test core's own Opus decoder.
fn opus_restart_offset(src: &Path, kept: u64) -> OpusCheck {
    let preset = Preset { encoder: VideoEncoder::X265, decode: Decode::Software, quality: Quality::default(), audio: AudioMode::Opus, video_copy: true };
    let source = crate::facts::SourceFacts::read(src).unwrap();
    let shape = Shape::from_facts(&source, &preset).unwrap_or_else(|_| {
        // An audio-only fixture: the Opus track alone.
        Shape {
            video_copy: true,
            side: vec![SideTrack { kind: SideKind::Opus, source_index: 0, tb_num: 1, tb_den: 1000 }],
            input_format: SourceFormat::Matroska,
        }
    });
    let opus_at = shape.side.iter().position(|t| t.kind == SideKind::Opus).unwrap();
    let ai = shape.side[opus_at].source_index;
    let facts = OpusFacts::new(&source, ai);
    let snap = facts.as_ref().map(|f| f.grid.expect("a measured grid")).map_err(|e| e.1.clone());
    // No grid: the case fails on `snap`; the run still shows where it lands.
    let facts = facts.unwrap_or(OpusFacts { sample_rate: 48000, per_packet: 960, grid: None, first_sample: 0 });
    let frames = source.frames().ok();
    let keys = frames.as_ref().map(|f| f.key_seconds()).unwrap_or_default();
    let dir = temp("opus");
    let run = |r: &Restart, tag: &str| {
        let args = pass_args(&preset, &shape, &[], 0.0, r, Some(&facts)).unwrap();
        guarded(&args);
        let side = dir.join(format!("{tag}.mkv"));
        run_under_test(&local_argv(&args, src, &dir, &side));
        opus_decode(&side, opus_at, &[(0, usize::MAX)]).windows.remove(0)
    };
    let first = Restart::first(&shape);
    let whole = run(&first, "first");
    let pe = OPUS_PREROLL.min(kept);
    let from_ms = ((kept - pe) * 20) as i64;
    let mut ledger = vec![TrackLedger { track: 1, packets: 1, keep: 1, resume_ts: Some(from_ms) }];
    ledger.truncate(opus_at);
    ledger.push(TrackLedger { track: opus_at as u64 + 1, packets: kept, keep: kept, resume_ts: None });
    let start_s = frames.as_ref().map_or(0.0, |f| f.format_start_s);
    let seek = SeekFacts { start_s, keys_s: &keys, video_from_s: 0.0, format: shape.input_format };
    let r = Restart::after(&first, Some(&ledger), 0, &shape, Some(&facts), &seek);
    assert!(r.ss > 0.0, "the restart seeks");
    let part = run(&r, "restart");
    // The restart's encoder starts `pe` packets before the first one it
    // keeps, so its decoded sample j is the first run's decoded sample
    // kept * 960 + j: both carry the same pre-skip.
    let x = (kept * 960) as usize;
    let found = best_offset(&whole, &part, x, 24000, 4800, 2048);
    let _ = std::fs::remove_dir_all(&dir);
    OpusCheck { snap, found }
}

/// One case of [`opus_restarts_land_on_the_sample`]: a source of the
/// fixture ffmpeg with `audio`, restarted after 600 Opus packets. Returns
/// whether the restart landed on the sample.
fn opus_case(dir: &Path, name: &str, audio: &[&str], sr: u32, container: &str) -> bool {
    let src = av_source(dir, name, audio, sr, container);
    let c = opus_restart_offset(&src, 600);
    eprintln!("OPUS {name}: snap {:?}, restart found {:?}", c.snap, c.found);
    c.lands()
}

/// After a restart the Opus input must continue exactly where
/// the held packets stop, whatever the first audio track's codec.
///
/// The restart filter holds on ffmpeg 8.1 and later. On 8.0 a Matroska
/// AC-3, E-AC-3 or AAC source resumes off by the codec's priming, so the
/// test needs an ffmpeg under test at the worker's floor.
#[test]
#[cfg_attr(
    not(all(
        under_test_floor,
        under_test_has = "libopus",
        fixture_has = "libx264",
        fixture_has = "ac3",
        fixture_has = "eac3",
        fixture_has = "aac",
        fixture_has = "truehd",
        fixture_has = "flac",
        fixture_has = "dca",
        fixture_has = "pcm_s16le",
        fixture_has = "libopus"
    )),
    ignore = "needs the fixture ffmpeg's libx264, ac3, eac3, aac, truehd, flac, dca, pcm_s16le and libopus encoders, and an ffmpeg under test at the release floor with libopus"
)]
fn opus_restarts_land_on_the_sample() {
    require(&["libx264", "ac3", "eac3", "aac", "truehd", "flac", "dca", "pcm_s16le", "libopus"], &["libopus"]);
    let release = ffmpeg_release();
    assert!(release.is_some_and(|v| v.meets_floor()), "needs ffmpeg {} or later, found {release:?}", scryer_transcode_link::checkin::FFMPEG_FLOOR);
    let dir = temp("codecs");
    let cases: Vec<(&str, Vec<&str>, u32)> = vec![
        ("ac3", vec!["-c:a", "ac3", "-b:a", "192k"], 48000),
        ("eac3", vec!["-c:a", "eac3", "-b:a", "192k"], 48000),
        ("aac", vec!["-c:a", "aac"], 48000),
        ("aac44", vec!["-c:a", "aac"], 44100),
        ("truehd", vec!["-c:a", "truehd", "-strict", "-2"], 48000),
        ("flac", vec!["-c:a", "flac"], 48000),
        ("dts", vec!["-c:a", "dca", "-strict", "-2"], 48000),
        ("pcm", vec!["-c:a", "pcm_s16le"], 48000),
        ("opus", vec!["-c:a", "libopus"], 48000),
    ];
    let mut bad = vec![];
    for (name, audio, sr) in cases {
        if !opus_case(&dir, name, &audio, sr, "mkv") {
            bad.push(name);
        }
    }
    // TrueHD as many sources carry it: eight units laced to a block, so
    // most units demux without a timestamp.
    let laced = dir.join("laced.mkv");
    laced_mkv(&laced, "A_TRUEHD", 48000.0, 2, &truehd_frames(&dir, 20), 40, 8);
    let c = opus_restart_offset(&laced, 600);
    eprintln!("OPUS laced truehd: snap {:?}, restart found {:?}", c.snap, c.found);
    if !c.lands() {
        bad.push("laced truehd");
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(bad.is_empty(), "off the sample: {bad:?}");
}

/// [`opus_restarts_land_on_the_sample`] for AAC in MP4, where an edit list
/// trims the priming.
#[test]
#[ignore = "blocked: needs a per-stream packet index (pts, dts, duration, key, discard), time base and start time for MP4/MOV, which mediaprobe 0.1.0 does not give"]
fn opus_restarts_land_on_the_sample_aac_in_mp4() {
    require(&["libx264", "aac"], &["libopus"]);
    let dir = temp("codecs-mp4");
    assert!(opus_case(&dir, "aacmp4", &["-c:a", "aac"], 48000, "mp4"), "off the sample");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Runs a composed pass locally; returns each listed segment's first video
/// timestamp (ms), in list order.
fn segment_starts(spec: &PassSpec, src: &Path) -> Vec<i64> {
    segment_starts_with(spec, src, |a| a)
}

/// [`segment_starts`] with the local command line changed by `edit`.
fn segment_starts_with(spec: &PassSpec, src: &Path, edit: impl FnOnce(Vec<String>) -> Vec<String>) -> Vec<i64> {
    let run = temp("run");
    let side = run.join("side.mkv");
    run_under_test(&edit(local_argv(spec, src, &run, &side)));
    let list = std::fs::read_to_string(run.join(SEGMENT_LIST)).unwrap();
    let starts = list
        .lines()
        .map(|l| {
            let name = l.split(',').next().unwrap();
            mkv_blocks(&run.join(name)).iter().map(|b| b.1).min().unwrap()
        })
        .collect();
    let _ = std::fs::remove_dir_all(&run);
    starts
}

fn without_segment_avoid_negative_ts(mut args: Vec<String>) -> Vec<String> {
    let f = args.iter().position(|a| a == "segment").unwrap();
    assert_eq!(args[f - 2], "disabled");
    args.drain(f - 3..f - 1);
    args
}

/// Segments must start on the frames their boundaries name:
/// the cut origin is the first frame shown, not the earliest pts (an MP4
/// edit list puts discarded frames before it), and the segment output must
/// not shift B-frame timestamps (`-avoid_negative_ts disabled`).
///
/// Ignored: the source is an MP4, whose packets the test core cannot read
/// ([`crate::facts::PACKETS_BLOCKED`]).
#[test]
#[ignore = "blocked: needs a per-stream packet index (pts, dts, duration, key, discard), time base and start time for MP4/MOV, which mediaprobe 0.1.0 does not give"]
fn segments_start_on_their_boundary_frames() {
    require(&["libx264", "aac"], &[]);
    let encoder = video_encoder_under_test();
    let dir = temp("segments");
    let src = edit_list_mp4(&dir);
    let source = crate::facts::SourceFacts::read(&src).unwrap();
    let frames = source.frames().unwrap();
    eprintln!("segments: encoding with {encoder:?}");
    let preset = Preset { quality: quality(encoder), encoder, decode: Decode::Software, audio: AudioMode::Copy, video_copy: false };
    let shape = Shape::from_facts(&source, &preset).unwrap();
    assert_eq!(shape.input_format, SourceFormat::Mov);
    let per = 50;
    let b = boundaries(&frames, per);
    let ms = |t: i64| (frames.seconds(t) * 1000.0).round() as i64;
    let want: Vec<i64> = (0..=b.len()).map(|j| ms(frames.pts[j * per])).collect();
    let first = Restart::first(&shape);

    let origin = segment_origin(&frames, &b, 0);
    let args = pass_args(&preset, &shape, &b, origin, &first, None).unwrap();
    guarded(&args);
    let got = segment_starts(&args, &src);
    // With the earliest pts as the origin, discarded frames included, the cuts miss.
    let earliest = crate::facts::FrameList::new(source.video().unwrap(), source.start_s, true);
    let old_origin = earliest.seconds(earliest.pts[0]);
    let old_args = pass_args(&preset, &shape, &b, old_origin, &first, None).unwrap();
    let old = segment_starts(&old_args, &src);
    // Without `-avoid_negative_ts disabled`, B-frame timestamps shift.
    let shifted = segment_starts_with(&args, &src, without_segment_avoid_negative_ts);
    eprintln!("origin {origin} (earliest pts {old_origin}); boundary frames {want:?}");
    eprintln!("segments start at {got:?}; with the earliest-pts origin {old:?}; without -avoid_negative_ts {shifted:?}");
    assert_ne!(old, want, "the earliest-pts origin cuts elsewhere on this source");
    assert_ne!(shifted, want, "shifted timestamps cut elsewhere on this source");
    assert_eq!(got, want);

    // A restart at segment 2, seeking to the key frame before it.
    let keys = frames.key_seconds();
    let o2 = segment_origin(&frames, &b, 2);
    let ledger = [TrackLedger { track: 2, packets: 1, keep: 1, resume_ts: Some((b[1] * 1000.0) as i64) }];
    let seek = SeekFacts { start_s: frames.format_start_s, keys_s: &keys, video_from_s: o2, format: shape.input_format };
    let r = Restart::after(&first, Some(&ledger), 2, &shape, None, &seek);
    let args = pass_args(&preset, &shape, &b, o2, &r, None).unwrap();
    guarded(&args);
    let got = segment_starts(&args, &src);
    eprintln!("restart at segment 2 with -ss {}: segments start at {got:?}", r.ss);
    assert!(r.ss > 0.0);
    assert_eq!(got, want[2..]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A restart pass cuts its segments on the planned boundaries. Under
/// `-copyts` with an input seek, the segment muxer counts `-segment_times`
/// from the first packet it is given, which is neither zero nor the `-ss`
/// point: the restart seeks to a key frame before its first segment and
/// trims up to it. The composer's cut times count from `segment_origin`;
/// the same pass with the cut times counted from zero or from `-ss` is run
/// too, and must cut elsewhere.
#[test]
#[cfg_attr(
    not(all(under_test_floor, under_test_video, fixture_has = "libx264", fixture_has = "aac")),
    ignore = "needs the fixture ffmpeg's libx264 and aac encoders, and an ffmpeg under test at the worker's floor with a video encoder (libx265, libsvtav1, hevc_videotoolbox, hevc_nvenc or av1_nvenc, or SCRYER_TX_E2E_ENCODER)"
)]
fn restart_segments_cut_on_their_boundaries() {
    require(&["libx264", "aac"], &[]);
    let encoder = video_encoder_under_test();
    let dir = temp("restart-cuts");
    // Key frames every 2 s, B-frames, and segments of 40 frames (1.6 s), so
    // no boundary sits on a key frame and the seek lands well before it.
    let src = dir.join("src.mkv");
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    run_fixture(
        &[
            s(&["-f", "lavfi", "-i", "testsrc2=size=320x180:rate=25:duration=16", "-f", "lavfi", "-i", "sine=sample_rate=48000:duration=16"]),
            s(&["-c:v", "libx264", "-preset", "veryfast", "-g", "50", "-bf", "2", "-c:a", "aac", "-shortest"]),
            vec![src.display().to_string()],
        ]
        .concat(),
    );
    let source = crate::facts::SourceFacts::read(&src).unwrap();
    let frames = source.frames().unwrap();
    eprintln!("restart cuts: encoding with {encoder:?}");
    let preset = Preset { quality: quality(encoder), encoder, decode: Decode::Software, audio: AudioMode::Copy, video_copy: false };
    let shape = Shape::from_facts(&source, &preset).unwrap();
    assert_eq!(shape.input_format, SourceFormat::Matroska);
    let per = 40;
    let b = boundaries(&frames, per);
    let ms = |t: i64| (frames.seconds(t) * 1000.0).round() as i64;
    let want: Vec<i64> = (0..=b.len()).map(|j| ms(frames.pts[j * per])).collect();
    let keys = frames.key_seconds();
    eprintln!("restart cuts: boundaries {b:?}; key frames {keys:?}; boundary frames {want:?}");
    let first = Restart::first(&shape);
    let args = pass_args(&preset, &shape, &b, segment_origin(&frames, &b, 0), &first, None).unwrap();
    guarded(&args);
    let got = segment_starts(&args, &src);
    eprintln!("restart cuts: first pass segments start at {got:?}");
    assert_eq!(got, want);

    let mut bad = vec![];
    for vj in [2, 3, 5] {
        let origin = segment_origin(&frames, &b, vj);
        let ledger = [TrackLedger { track: 2, packets: 1, keep: 1, resume_ts: Some((b[vj - 1] * 1000.0) as i64) }];
        let seek = SeekFacts { start_s: frames.format_start_s, keys_s: &keys, video_from_s: origin, format: shape.input_format };
        let r = Restart::after(&first, Some(&ledger), vj, &shape, None, &seek);
        assert!(r.ss > 0.0 && r.ss < origin, "the restart seeks before its first segment");
        let args = pass_args(&preset, &shape, &b, origin, &r, None).unwrap();
        guarded(&args);
        let got = segment_starts(&args, &src);
        // The same pass with its cut times counted from zero, and from -ss.
        let zero = pass_args(&preset, &shape, &b, 0.0, &r, None).unwrap();
        let from_zero = segment_starts(&zero, &src);
        let at_ss = pass_args(&preset, &shape, &b, r.ss, &r, None).unwrap();
        let from_ss = segment_starts(&at_ss, &src);
        eprintln!(
            "restart cuts: at segment {vj}, -ss {:.2}, origin {origin}: segments start at {got:?}; cut times from zero {from_zero:?}; from -ss {from_ss:?}; planned {:?}",
            r.ss,
            &want[vj..]
        );
        if got != want[vj..] {
            bad.push(vj);
        }
        assert_ne!(from_zero, want[vj..], "cut times counted from zero cut elsewhere");
        assert_ne!(from_ss, want[vj..], "cut times counted from -ss cut elsewhere");
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(bad.is_empty(), "restarts at segments {bad:?} cut off their boundaries");
}

/// End of one stream of a Matroska file in seconds: its last packet's
/// timestamp plus one packet (the spacing of the last two timestamped
/// packets).
fn stream_end_s(file: &Path, stream: usize) -> f64 {
    let f = crate::facts::SourceFacts::read(file).unwrap();
    let s = f.stream(stream).unwrap();
    let t: Vec<i64> = s.packets.iter().filter_map(|p| p.pts).collect();
    let (Some(last), Some(prev)) = (t.last(), t.len().checked_sub(2).map(|i| t[i])) else { return 0.0 };
    (2 * last - prev) as f64 * s.tb_num as f64 / s.tb_den as f64
}

/// The first channel of [`av_source_secs`]'s chirp at `t` seconds of a
/// source of `secs` seconds, at full scale.
fn chirp(t: f64, secs: u32) -> i16 {
    let u = if secs <= 20 { t } else { t.rem_euclid(10.0) };
    ((2.0 * std::f64::consts::PI * (200.0 + 40.0 * u) * u).sin() * 32767.0).round() as i16
}

/// One case of [`opus_timeline_over_a_long_pass`]: a first pass over a
/// source of `secs` seconds with `audio`. Checks the Opus track's packets
/// (each 960 samples, each timestamp on the 20 ms grid counted from the
/// first) and returns the end against the source's (ms) and the content
/// drift (samples): where the decoded output matches the source's chirp
/// near the end, less where it matches near the start.
fn drift_case(dir: &Path, name: &str, audio: &[&str], sr: u32, container: &str, secs: u32) -> (f64, i64) {
    let preset = Preset { encoder: VideoEncoder::X265, decode: Decode::Software, quality: Quality::default(), audio: AudioMode::Opus, video_copy: true };
    let src = av_source_secs(dir, name, audio, sr, container, secs);
    let source = crate::facts::SourceFacts::read(&src).unwrap();
    let shape = Shape::from_facts(&source, &preset).unwrap();
    let opus_at = shape.side.iter().position(|t| t.kind == SideKind::Opus).unwrap();
    let ai = shape.side[opus_at].source_index;
    let facts = OpusFacts::new(&source, ai).unwrap();
    let args = pass_args(&preset, &shape, &[], 0.0, &Restart::first(&shape), Some(&facts)).unwrap();
    guarded(&args);
    let side = dir.join(format!("{name}-side.mkv"));
    run_under_test(&local_argv(&args, &src, dir, &side));
    let (src_end, out_end) = (stream_end_s(&src, ai), stream_end_s(&side, opus_at));

    // Ten seconds from 5 s in and from 15 s before the end, by output
    // timestamp: decoder sample k is at first_ts + (k - pre_skip) / 48 kHz.
    let m = crate::mkv::Mkv::read(&side).unwrap();
    let t = m.track_at(opus_at).unwrap();
    let first_ts = m.blocks.iter().find(|b| b.track == t.number).unwrap().ts;
    let pre_skip = ((t.codec_delay_ns as i128 * 48_000 + 500_000_000) / 1_000_000_000) as i64;
    drop(m);
    let len = 480_000;
    let (early_s, late_s) = (5.0, f64::from(secs) - 15.0);
    let at = |t: f64| (pre_skip + ((t - first_ts as f64 / 1000.0) * 48_000.0).round() as i64) as usize;
    let d = opus_decode(&side, opus_at, &[(at(early_s), len), (at(late_s), len)]);
    let mut counted = 0usize;
    for (i, (ts, n)) in d.packets.iter().enumerate() {
        let want = first_ts + (counted as f64 / 48.0).round() as i64;
        assert!((ts - want).abs() <= 1, "{name}: packet {i} at {ts} ms, {want} ms by sample count");
        assert!(*n == 960 || i + 1 == d.packets.len(), "{name}: packet {i} decodes to {n} samples");
        counted += n;
    }
    // The chirp from 0.2 s before each window, so the match is searched
    // 0.2 s either side.
    let offset_at = |w: &[i16], t: f64| {
        let reference: Vec<i16> = (0..len + 2 * 9600).map(|i| chirp(t - 0.2 + i as f64 / 48_000.0, secs)).collect();
        let found = best_offset(&reference, w, 9600, 4800, 24_000, 9600);
        let found = found.unwrap_or_else(|| panic!("{name}: {} samples at {t} s are too few to compare", w.len()));
        assert!(found.is_same_audio(), "{name}: the source's audio is not within 0.2 s of {t} s: {found:?}");
        (found.offset, found.error)
    };
    let (early, e1) = offset_at(&d.windows[0], early_s);
    let (late, e2) = offset_at(&d.windows[1], late_s);
    let end_ms = (out_end - src_end) * 1000.0;
    eprintln!(
        "DRIFT {name} over {secs} s: {} packets of 960 samples on the 20 ms grid; end {out_end:.4} s vs source {src_end:.4} s ({end_ms:+.1} ms); content offset {early} samples at {early_s} s, {late} at {late_s} s (drift {:+} samples; mean errors {e1:.1}, {e2:.1})",
        d.packets.len(),
        late - early
    );
    (end_ms, late - early)
}

/// Over a long first pass, the Opus track's `asetpts` (`snap + N`) places
/// audio by sample count. This measures how far that lands from the
/// source's own timeline at the end of the pass: by the end timestamps,
/// by the packet grid, and by the content found at the same timestamp near
/// the start and near the end, against the chirp the source was made from.
/// Long-running, so ignored by default; `SCRYER_TX_DRIFT_SECS` sets the
/// length (default 3600, at least 30).
#[test]
#[ignore = "long: an hour of media by default (SCRYER_TX_DRIFT_SECS); needs the fixture ffmpeg's libx264, ac3 and aac encoders and libopus in the ffmpeg under test"]
fn opus_timeline_over_a_long_pass() {
    require(&["libx264", "ac3", "aac"], &["libopus"]);
    let secs: u32 = std::env::var("SCRYER_TX_DRIFT_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(3600);
    assert!(secs >= 30, "SCRYER_TX_DRIFT_SECS below 30");
    let dir = temp("drift");
    let mut worst = (0.0f64, 0i64);
    for (name, audio, sr) in [("ac3", &["-c:a", "ac3", "-b:a", "192k"][..], 48000), ("aac44", &["-c:a", "aac"][..], 44100)] {
        let (end_ms, drift) = drift_case(&dir, name, audio, sr, "mkv", secs);
        if end_ms.abs() > worst.0.abs() {
            worst.0 = end_ms;
        }
        if drift.abs() > worst.1.abs() {
            worst.1 = drift;
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    // The end within one Opus packet (20 ms); no content drift past one
    // sample at 48 kHz.
    assert!(worst.0.abs() <= 20.0 && worst.1.abs() <= 1, "drift: end {:+.1} ms, content {} samples", worst.0, worst.1);
}

/// [`opus_timeline_over_a_long_pass`] for AAC in MP4.
#[test]
#[ignore = "blocked: needs a per-stream packet index (pts, dts, duration, key, discard), time base and start time for MP4/MOV, which mediaprobe 0.1.0 does not give"]
fn opus_timeline_over_a_long_pass_aac_in_mp4() {
    require(&["libx264", "aac"], &["libopus"]);
    let secs: u32 = std::env::var("SCRYER_TX_DRIFT_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(3600);
    let dir = temp("drift-mp4");
    let (end_ms, drift) = drift_case(&dir, "aacmp4", &["-c:a", "aac"], 48000, "mp4", secs);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(end_ms.abs() <= 20.0 && drift.abs() <= 1, "drift: end {end_ms:+.1} ms, content {drift} samples");
}

/// Frame numbers held by each listed segment of a local run, in list order.
/// Frame `n` of [`numbered_avi`] carries `n` in binary as eight bars, read
/// back by each bar's mean luma.
fn segment_frame_numbers(spec: &PassSpec, src: &Path) -> Vec<Vec<i64>> {
    let run = temp("avi-run");
    let side = run.join("side.mkv");
    run_under_test(&local_argv(spec, src, &run, &side));
    let list = std::fs::read_to_string(run.join(SEGMENT_LIST)).unwrap();
    let out = list
        .lines()
        .map(|l| {
            let name = l.split(',').next().unwrap();
            let raw = std::process::Command::new(fixture_ffmpeg().unwrap())
                .args(["-hide_banner", "-v", "error", "-i"])
                .arg(run.join(name))
                .args(["-map", "0:v", "-vf", "scale=8:1:flags=area", "-pix_fmt", "gray", "-f", "rawvideo", "-"])
                .output()
                .unwrap();
            assert!(raw.status.success());
            // One byte per bar, lowest bit first.
            raw.stdout.chunks(8).map(|f| f.iter().enumerate().map(|(bit, y)| i64::from(*y > 125) << bit).sum()).collect()
        })
        .collect();
    let _ = std::fs::remove_dir_all(&run);
    out
}

/// An Xvid AVI with B-frames: 150 frames at 25 fps, key frames every 2 s.
/// Frame `n` shows `n` as eight vertical bars, 8 pixels wide, lowest bit on
/// the left: black (16) for 0, white (235) for 1. A lossy pass moves a
/// flat picture's luma by a level or more, so the number is not a luma
/// level.
fn numbered_avi(dir: &Path) -> std::path::PathBuf {
    let src = dir.join("src.avi");
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    run_fixture(
        &[
            s(&[
                "-f",
                "lavfi",
                "-i",
                "color=c=black:size=64x64:rate=25:duration=6,format=yuv420p,geq=lum='16+219*mod(floor(N/pow(2,floor(X/8))),2)':cb=128:cr=128",
            ]),
            s(&["-c:v", "mpeg4", "-q:v", "2", "-bf", "2", "-g", "50", "-vtag", "XVID"]),
            vec![src.display().to_string()],
        ]
        .concat(),
    );
    src
}

/// An AVI holds no presentation times: its packets carry the decode-order
/// index, and B-frames make ffmpeg's decoded times run one frame late, so
/// frame `k` is decoded at `(k + 1) / 25` s. A plan on those decoded times
/// cuts every segment on its boundary, and a restart at segment 2 joins
/// with the first run's segments 0 and 1 to every frame exactly once.
///
/// A plan on the index times (`k / 25` s) does not: the forced key frames
/// land one frame early, before the segment muxer's cut (which counts from
/// the first frame's decoded time), so the cuts slide to the next key frame
/// (the first run writes frames 0-48, 49-73, 74-149), and a restart's trim
/// keeps frames the held segments already hold.
#[test]
#[cfg_attr(
    not(all(under_test_floor, under_test_video, fixture_has = "mpeg4")),
    ignore = "needs the fixture ffmpeg's mpeg4 encoder, and an ffmpeg under test at the worker's floor with a video encoder"
)]
fn avi_b_frame_restarts_keep_every_frame_once_on_decoded_times() {
    let encoder = video_encoder_under_test();
    let dir = temp("avi-bf");
    let src = numbered_avi(&dir);
    let preset = Preset { quality: quality(encoder), encoder, decode: Decode::Software, audio: AudioMode::Copy, video_copy: false };
    let shape = Shape { video_copy: false, side: vec![], input_format: SourceFormat::Avi };
    let first = Restart::first(&shape);
    let plan = |delay: i64| crate::facts::FrameList {
        codec: "mpeg4".into(),
        tb_num: 1,
        tb_den: 25,
        format_start_s: 0.0,
        pts: (delay..150 + delay).collect(),
        key_pts: vec![delay, 50 + delay, 100 + delay],
    };
    let all: Vec<i64> = (0..150).collect();
    let planned: Vec<Vec<i64>> = vec![(0..25).collect(), (25..50).collect(), (50..75).collect(), (75..150).collect()];

    let index = plan(0);
    let b = boundaries(&index, 25);
    let args = pass_args(&preset, &shape, &b, segment_origin(&index, &b, 0), &first, None).unwrap();
    let on_index = segment_frame_numbers(&args, &src);
    eprintln!("index times: segments hold {:?}", on_index.iter().map(|s| (s[0], s.len())).collect::<Vec<_>>());
    assert_ne!(on_index, planned, "a plan on index times cuts elsewhere on this source");

    let decoded = plan(1);
    let b = boundaries(&decoded, 25);
    let args = pass_args(&preset, &shape, &b, segment_origin(&decoded, &b, 0), &first, None).unwrap();
    guarded(&args);
    let one = segment_frame_numbers(&args, &src);
    assert_eq!(one, planned, "first run");

    let vj = 2;
    let keys = decoded.key_seconds();
    let origin = segment_origin(&decoded, &b, vj);
    let seek = SeekFacts { start_s: 0.0, keys_s: &keys, video_from_s: origin, format: SourceFormat::Avi };
    let r = Restart::after(&first, None, vj, &shape, None, &seek);
    assert!(r.ss > 0.0, "the restart seeks");
    let args = pass_args(&preset, &shape, &b, origin, &r, None).unwrap();
    guarded(&args);
    let two = segment_frame_numbers(&args, &src);
    assert_eq!(two, planned[vj..], "restart at segment {vj}, -ss {}", r.ss);
    let joined: Vec<i64> = one.iter().take(vj).chain(two.iter()).flatten().copied().collect();
    assert_eq!(joined, all);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The pass Scryer sends today plans no cut, forced key frame, trim or seek:
/// it encodes the source from its start into one segment. On a B-frame AVI,
/// where decoded times run a frame behind the index, that segment holds every
/// frame once, in order, so nothing in the pass depends on either time base.
#[test]
#[cfg_attr(
    not(all(under_test_floor, under_test_video, fixture_has = "mpeg4")),
    ignore = "needs the fixture ffmpeg's mpeg4 encoder, and an ffmpeg under test at the worker's floor with a video encoder"
)]
fn avi_b_frame_source_from_its_start_writes_every_frame_once() {
    let encoder = video_encoder_under_test();
    let dir = temp("avi-bf-whole");
    let src = numbered_avi(&dir);
    let preset = Preset { quality: quality(encoder), encoder, decode: Decode::Software, audio: AudioMode::Copy, video_copy: false };
    let shape = Shape { video_copy: false, side: vec![], input_format: SourceFormat::Avi };
    let first = Restart::first(&shape);
    let args = pass_args(&preset, &shape, &[], 0.0, &first, None).unwrap();
    let video = args.video.as_ref().unwrap();
    assert_eq!((video.trim_us, video.key_frames_us.len(), video.cuts_us.len(), args.source.as_ref().unwrap().seek_cs), (None, 0, 0, 0));
    guarded(&args);
    let segments = segment_frame_numbers(&args, &src);
    assert_eq!(segments, vec![(0..150).collect::<Vec<i64>>()]);
    let _ = std::fs::remove_dir_all(&dir);
}
