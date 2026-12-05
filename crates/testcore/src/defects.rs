//! Regression tests for the pass composer. Sources come from the fixture
//! ffmpeg; passes run on the ffmpeg under test (see [`crate::fixture`]).

use std::path::Path;

use scryer_transcode_link::messages::Arg;

use crate::compose::*;
use crate::fixture::*;

fn copy_only_shape() -> Shape {
    // A shape whose only side track is the copied audio: the restart filter
    // under test is the same for every copied track.
    Shape { video_copy: true, side: vec![SideTrack { kind: SideKind::Copy, source_index: 0, tb_num: 1, tb_den: 1000 }], input_format: "matroska".into() }
}

fn preset() -> Preset {
    Preset { encoder: "libx265".into(), decode: None, quality: vec![], audio: AudioMode::Copy, video_copy: true }
}

/// The worker's guard must accept every pass the composer writes: a fix the
/// guard refuses would only show up on a live job.
fn guarded(args: &[Arg], list: Option<&str>) {
    use scryer_transcode_worker::guard::{PassContext, resolve_pass};
    let devices = std::collections::HashMap::new();
    let ctx = PassContext { link_url: "http://127.0.0.1:1/s/0", devices: &devices, segment_list: list };
    if let Err(e) = resolve_pass(args, &ctx) {
        panic!("the worker's guard refuses a composed pass: {e:?}\n{args:?}");
    }
}

/// A run of the copy-only pass, from the start or resuming at `cut_ms`,
/// with the composer's drop filter or `drop` in its place. Returns the
/// side stream's packets.
fn copy_run(src: &Path, dir: &Path, cut_ms: Option<i64>, drop: Option<&str>) -> Vec<i64> {
    let r = Restart { ss: 0.0, vj: 0, copy_from_ms: vec![cut_ms], opus_kept: 0 };
    let (mut args, list) = pass_args(&preset(), &copy_only_shape(), &[], 0.0, &r, None);
    assert!(list.is_none());
    guarded(&args, None);
    if let Some(d) = drop {
        match args.iter().position(|a| matches!(a, Arg::Filters(f) if f[0].name == "noise")) {
            Some(i) => args[i] = Arg::Lit(d.into()),
            None => {
                let i = args.iter().position(|a| matches!(a, Arg::Lit(s) if s == "-c:0")).unwrap();
                args.splice(i + 2..i + 2, [Arg::Lit("-bsf:0".into()), Arg::Lit(d.into())]);
            }
        }
    }
    let side = dir.join("side.mkv");
    run_under_test(&local_argv(&args, src, dir, &side));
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
fn a_restart_keeps_copied_packets_that_have_no_pts() {
    if !have_encoders("nopts", &["truehd"], &[]) {
        return;
    }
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

/// The pass with its Opus encoder swapped for PCM, so what the filter chain
/// feeds the encoder can be compared sample by sample.
fn opus_as_pcm(args: Vec<Arg>) -> Vec<Arg> {
    let mut out: Vec<Arg> = vec![];
    let mut it = args.into_iter().peekable();
    while let Some(a) = it.next() {
        match &a {
            Arg::Lit(s) if s == "libopus" => out.push(Arg::Lit("pcm_s16le".into())),
            Arg::Lit(s)
                if s.starts_with("-b:")
                    || (s.starts_with("-bsf:") && matches!(it.peek(), Some(Arg::Filters(f)) if f[0].options[0].value.starts_with("lt(n"))) =>
            {
                it.next();
            }
            _ => out.push(a),
        }
    }
    out
}

struct OpusCheck {
    snap: Result<String, String>,
    /// Sample offset of the restart's audio against the first run's.
    offset: i64,
    error: f64,
}

/// A first run and a restart holding `kept` Opus packets, with PCM in place
/// of Opus: where the restart's audio lands against the first run's.
fn opus_restart_offset(src: &Path, kept: u64) -> OpusCheck {
    let preset = Preset { encoder: "libx265".into(), decode: None, quality: vec![], audio: AudioMode::Opus, video_copy: true };
    let source = crate::facts::SourceFacts::read(src).unwrap();
    let shape = Shape::from_facts(&source, &preset).unwrap_or_else(|_| {
        // An audio-only fixture: the Opus track alone.
        Shape { video_copy: true, side: vec![SideTrack { kind: SideKind::Opus, source_index: 0, tb_num: 1, tb_den: 1000 }], input_format: "matroska".into() }
    });
    let opus_at = shape.side.iter().position(|t| t.kind == SideKind::Opus).unwrap();
    let ai = shape.side[opus_at].source_index;
    let facts = OpusFacts::new(&source, ai);
    let snap = facts.as_ref().map(|f| f.snap.clone()).map_err(|e| e.1.clone());
    let facts = facts.unwrap_or(OpusFacts { sample_rate: 48000, per_packet: 960, snap: "STARTPTS".into() });
    let frames = source.frames().ok();
    let keys = frames.as_ref().map(|f| f.key_seconds()).unwrap_or_default();
    let dir = temp("opus");
    let run = |r: &Restart, tag: &str| {
        let (args, list) = pass_args(&preset, &shape, &[], 0.0, r, Some(&facts));
        guarded(&args, list.as_deref());
        let side = dir.join(format!("{tag}.mkv"));
        run_under_test(&local_argv(&opus_as_pcm(args), src, &dir, &side));
        pcm_first_channel(&side, opus_at)
    };
    let first = Restart::first(&shape);
    let whole = run(&first, "first");
    let pe = OPUS_PREROLL.min(kept);
    let from_ms = ((kept - pe) * 20) as i64;
    let mut ledger = vec![TrackLedger { track: 1, packets: 1, keep: 1, resume_ts: Some(from_ms) }];
    ledger.truncate(opus_at);
    ledger.push(TrackLedger { track: opus_at as u64 + 1, packets: kept, keep: kept, resume_ts: None });
    let start_s = frames.as_ref().map_or(0.0, |f| f.format_start_s);
    let seek = SeekFacts { start_s, keys_s: &keys, video_from_s: 0.0, format: &shape.input_format };
    let r = Restart::after(&first, Some(&ledger), 0, &shape, Some(&facts), &seek);
    assert!(r.ss > 0.0, "the restart seeks");
    let part = run(&r, "restart");
    let x = ((kept - pe) * 960) as usize;
    let (offset, error) = best_offset(&whole, &part, x, 24000, 4800, 2048);
    let _ = std::fs::remove_dir_all(&dir);
    OpusCheck { snap, offset, error }
}

/// After a restart the Opus input must continue exactly where
/// the held packets stop, whatever the first audio track's codec.
///
/// The restart filter holds on ffmpeg 8.1 and later. On 8.0 a Matroska
/// AC-3, E-AC-3 or AAC source resumes off by the codec's priming, so this
/// test does not judge 8.0.
#[test]
fn opus_restarts_land_on_the_sample() {
    // The pass's Opus encoder is swapped for PCM, which the ffmpeg under
    // test must have.
    if !have_encoders("opus restarts", &["libx264"], &["pcm_s16le"]) {
        return;
    }
    let release = ffmpeg_release();
    if !release.is_some_and(|v| v.meets_floor()) {
        eprintln!("skipped: needs ffmpeg {} or later, found {release:?}", scryer_transcode_link::checkin::FFMPEG_FLOOR);
        return;
    }
    let dir = temp("codecs");
    let cases: Vec<(&str, Vec<&str>, u32, &str)> = vec![
        ("ac3", vec!["-c:a", "ac3", "-b:a", "192k"], 48000, "mkv"),
        ("eac3", vec!["-c:a", "eac3", "-b:a", "192k"], 48000, "mkv"),
        ("aac", vec!["-c:a", "aac"], 48000, "mkv"),
        ("aac44", vec!["-c:a", "aac"], 44100, "mkv"),
        ("truehd", vec!["-c:a", "truehd", "-strict", "-2"], 48000, "mkv"),
        ("flac", vec!["-c:a", "flac"], 48000, "mkv"),
        ("dts", vec!["-c:a", "dca", "-strict", "-2"], 48000, "mkv"),
        ("pcm", vec!["-c:a", "pcm_s16le"], 48000, "mkv"),
        ("opus", vec!["-c:a", "libopus"], 48000, "mkv"),
    ];
    // AAC in MP4 (an edit list trims the priming) is not checked here.
    eprintln!("opus restarts, aacmp4: skipped: {}", crate::facts::PACKETS_BLOCKED);
    let mut bad = vec![];
    for (name, audio, sr, container) in cases {
        if !have_encoders(&format!("opus restarts, {name}"), &[audio[1]], &[]) {
            continue;
        }
        let src = av_source(&dir, name, &audio, sr, container);
        let c = opus_restart_offset(&src, 600);
        eprintln!("OPUS {name}: snap {:?}, restart offset {} samples (mean error {:.1})", c.snap, c.offset, c.error);
        if c.snap.is_err() || c.offset != 0 {
            bad.push(name);
        }
    }
    // TrueHD as many sources carry it: eight units laced to a block, so
    // most units demux without a timestamp.
    if have_encoders("opus restarts, laced truehd", &["truehd"], &[]) {
        let laced = dir.join("laced.mkv");
        laced_mkv(&laced, "A_TRUEHD", 48000.0, 2, &truehd_frames(&dir, 20), 40, 8);
        let c = opus_restart_offset(&laced, 600);
        eprintln!("OPUS laced truehd: snap {:?}, restart offset {} samples (mean error {:.1})", c.snap, c.offset, c.error);
        if c.snap.is_err() || c.offset != 0 {
            bad.push("laced truehd");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(bad.is_empty(), "off the sample: {bad:?}");
}

/// Runs a composed pass locally; returns each listed segment's first video
/// timestamp (ms), in list order.
fn segment_starts(args: &[Arg], src: &Path) -> Vec<i64> {
    let run = temp("run");
    let side = run.join("side.mkv");
    run_under_test(&local_argv(args, src, &run, &side));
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

fn without_segment_avoid_negative_ts(mut args: Vec<Arg>) -> Vec<Arg> {
    let f = args.iter().position(|a| matches!(a, Arg::Lit(s) if s == "segment")).unwrap();
    assert!(matches!(&args[f - 2], Arg::Lit(s) if s == "disabled"));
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
#[ignore = "needs per-packet facts of an MP4 source, which mediaprobe 0.1.0 does not read"]
fn segments_start_on_their_boundary_frames() {
    let encoder = match video_encoder_under_test() {
        Ok(e) => e,
        Err(why) => {
            eprintln!("segments: skipped: {why}");
            return;
        }
    };
    if !have_encoders("segments", &["libx264", "aac"], &[]) {
        return;
    }
    let dir = temp("segments");
    let src = edit_list_mp4(&dir);
    let source = crate::facts::SourceFacts::read(&src).unwrap();
    let frames = source.frames().unwrap();
    eprintln!("segments: encoding with {encoder}");
    let preset = Preset { quality: quality_args(&encoder), encoder, decode: None, audio: AudioMode::Copy, video_copy: false };
    let shape = Shape::from_facts(&source, &preset).unwrap();
    assert_eq!(shape.input_format, "mov");
    let per = 50;
    let b = boundaries(&frames, per);
    let ms = |t: i64| (frames.seconds(t) * 1000.0).round() as i64;
    let want: Vec<i64> = (0..=b.len()).map(|j| ms(frames.pts[j * per])).collect();
    let first = Restart::first(&shape);

    let origin = segment_origin(&frames, &b, 0);
    let (args, list) = pass_args(&preset, &shape, &b, origin, &first, None);
    guarded(&args, list.as_deref());
    let got = segment_starts(&args, &src);
    // With the earliest pts as the origin, discarded frames included, the cuts miss.
    let earliest = crate::facts::FrameList::new(source.video().unwrap(), source.start_s, true);
    let old_origin = earliest.seconds(earliest.pts[0]);
    let (old_args, _) = pass_args(&preset, &shape, &b, old_origin, &first, None);
    let old = segment_starts(&old_args, &src);
    // Without `-avoid_negative_ts disabled`, B-frame timestamps shift.
    let shifted = segment_starts(&without_segment_avoid_negative_ts(args.clone()), &src);
    eprintln!("origin {origin} (earliest pts {old_origin}); boundary frames {want:?}");
    eprintln!("segments start at {got:?}; with the earliest-pts origin {old:?}; without -avoid_negative_ts {shifted:?}");
    assert_ne!(old, want, "the earliest-pts origin cuts elsewhere on this source");
    assert_ne!(shifted, want, "shifted timestamps cut elsewhere on this source");
    assert_eq!(got, want);

    // A restart at segment 2, seeking to the key frame before it.
    let keys = frames.key_seconds();
    let o2 = segment_origin(&frames, &b, 2);
    let ledger = [TrackLedger { track: 2, packets: 1, keep: 1, resume_ts: Some((b[1] * 1000.0) as i64) }];
    let seek = SeekFacts { start_s: frames.format_start_s, keys_s: &keys, video_from_s: o2, format: &shape.input_format };
    let r = Restart::after(&first, Some(&ledger), 2, &shape, None, &seek);
    let (args, list) = pass_args(&preset, &shape, &b, o2, &r, None);
    guarded(&args, list.as_deref());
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
fn restart_segments_cut_on_their_boundaries() {
    let encoder = match video_encoder_under_test() {
        Ok(e) => e,
        Err(why) => {
            eprintln!("restart cuts: skipped: {why}");
            return;
        }
    };
    if !have_encoders("restart cuts", &["libx264", "aac"], &[]) {
        return;
    }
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
    eprintln!("restart cuts: encoding with {encoder}");
    let preset = Preset { quality: quality_args(&encoder), encoder, decode: None, audio: AudioMode::Copy, video_copy: false };
    let shape = Shape::from_facts(&source, &preset).unwrap();
    assert_eq!(shape.input_format, "matroska");
    let per = 40;
    let b = boundaries(&frames, per);
    let ms = |t: i64| (frames.seconds(t) * 1000.0).round() as i64;
    let want: Vec<i64> = (0..=b.len()).map(|j| ms(frames.pts[j * per])).collect();
    let keys = frames.key_seconds();
    eprintln!("restart cuts: boundaries {b:?}; key frames {keys:?}; boundary frames {want:?}");
    let first = Restart::first(&shape);
    let (args, list) = pass_args(&preset, &shape, &b, segment_origin(&frames, &b, 0), &first, None);
    guarded(&args, list.as_deref());
    let got = segment_starts(&args, &src);
    eprintln!("restart cuts: first pass segments start at {got:?}");
    assert_eq!(got, want);

    let mut bad = vec![];
    for vj in [2, 3, 5] {
        let origin = segment_origin(&frames, &b, vj);
        let ledger = [TrackLedger { track: 2, packets: 1, keep: 1, resume_ts: Some((b[vj - 1] * 1000.0) as i64) }];
        let seek = SeekFacts { start_s: frames.format_start_s, keys_s: &keys, video_from_s: origin, format: &shape.input_format };
        let r = Restart::after(&first, Some(&ledger), vj, &shape, None, &seek);
        assert!(r.ss > 0.0 && r.ss < origin, "the restart seeks before its first segment");
        let (args, list) = pass_args(&preset, &shape, &b, origin, &r, None);
        guarded(&args, list.as_deref());
        let got = segment_starts(&args, &src);
        // The same pass with its cut times counted from zero, and from -ss.
        let (zero, _) = pass_args(&preset, &shape, &b, 0.0, &r, None);
        let from_zero = segment_starts(&zero, &src);
        let (at_ss, _) = pass_args(&preset, &shape, &b, r.ss, &r, None);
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

/// Over a long first pass, the Opus track's `asetpts` (`snap + N`) places
/// audio by sample count. This measures how far that lands from the
/// source's own timeline at the end of the pass, by the end timestamps.
/// Long-running, so ignored by default; `SCRYER_TX_DRIFT_SECS` sets the
/// length (default 3600).
///
/// The content check (the same window of source and output compared near
/// the start and the end) needs decoded samples of the AC-3, AAC and Opus
/// streams, and an MP4 case needs its packets; neither is read here.
#[test]
#[ignore]
fn opus_timeline_over_a_long_pass() {
    if !have_encoders("drift", &["libx264", "ac3", "aac"], &["libopus"]) {
        return;
    }
    let secs: u32 = std::env::var("SCRYER_TX_DRIFT_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(3600);
    let dir = temp("drift");
    let preset = Preset { encoder: "libx265".into(), decode: None, quality: vec![], audio: AudioMode::Opus, video_copy: true };
    let cases: Vec<(&str, Vec<&str>, u32, &str)> =
        vec![("ac3", vec!["-c:a", "ac3", "-b:a", "192k"], 48000, "mkv"), ("aac44", vec!["-c:a", "aac"], 44100, "mkv")];
    eprintln!("drift, aacmp4: skipped: {}", crate::facts::PACKETS_BLOCKED);
    eprintln!("drift: content offsets not measured: they need decoded samples, which no reader here gives");
    let mut worst = 0.0f64;
    for (name, audio, sr, container) in cases {
        let src = av_source_secs(&dir, name, &audio, sr, container, secs);
        let source = crate::facts::SourceFacts::read(&src).unwrap();
        let shape = Shape::from_facts(&source, &preset).unwrap();
        let opus_at = shape.side.iter().position(|t| t.kind == SideKind::Opus).unwrap();
        let ai = shape.side[opus_at].source_index;
        let facts = OpusFacts::new(&source, ai).unwrap();
        let (args, list) = pass_args(&preset, &shape, &[], 0.0, &Restart::first(&shape), Some(&facts));
        guarded(&args, list.as_deref());
        let side = dir.join(format!("{name}-side.mkv"));
        run_under_test(&local_argv(&args, &src, &dir, &side));
        let (src_end, out_end) = (stream_end_s(&src, ai), stream_end_s(&side, opus_at));
        let end_ms = (out_end - src_end) * 1000.0;
        eprintln!("DRIFT {name} over {secs} s: end {out_end:.4} s vs source {src_end:.4} s ({end_ms:+.1} ms)");
        if end_ms.abs() > worst.abs() {
            worst = end_ms;
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    // The end within one Opus packet (20 ms).
    assert!(worst.abs() <= 20.0, "drift: end {worst:+.1} ms");
}
