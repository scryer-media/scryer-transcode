//! Sources made of fields, measured and treated by the ffmpeg under test.
//!
//! The fixture ffmpeg makes MPEG-2 sources from moving `gradients` (whose
//! smooth picture `idet` reads cleanly, where `testsrc2`'s fine lines read
//! as field ordered even when progressive): a hard
//! telecine (24000/1001 through `telecine`'s 3:2 pattern), interlaced video
//! (59.94 pictures woven into 29.97 frames by `tinterlace`), progressive
//! video, each with a still stretch, and one that changes from telecine to
//! interlaced part way. Their samples are read as the worker reads them
//! ([`translate_field_scan`], [`next_spans`]) and classified; the treated
//! encodes are counted; and an inverse telecine resumed part way makes the
//! same frames, at the same times, as one run from the start.

use std::path::{Path, PathBuf};
use std::process::Command;

use scryer_transcode_command::field_scan::{FieldClass, FieldScan, SpanVerdict, next_spans, read_span};
use scryer_transcode_command::{
    BitDepth, Decode, FieldRead, Fields, Filters, Input, PassContext, PassSpec, Refusal, Source, SourceFormat, VideoEncode, telecine_resume,
    translate_field_scan,
};
use scryer_transcode_testcore::fixture::{
    ffmpeg_under_test, filters, local_argv, mkv_blocks, moving_picture, mpeg2_fields, quality, require, run_fixture, run_under_test, temp,
    video_encoder_under_test,
};

const SIZE: &str = "320x240";
/// One film frame and one NTSC frame, in µs, as exact fractions.
const FILM_NUM: u64 = 1_001_000;
const FILM_DEN: u64 = 24;
const NTSC_NUM: u64 = 1_001_000;
const NTSC_DEN: u64 = 30;

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn moving(rate: &str, secs: u32) -> String {
    format!("{}:d={secs},format=yuv420p", moving_picture(SIZE, rate))
}

fn still(rate: &str, secs: u32) -> String {
    format!("color=c=0x406080:s={SIZE}:r={rate}:d={secs},format=yuv420p")
}

/// 3:2 pulldown of film, top field first.
const TELECINE: &str = "telecine=first_field=top:pattern=23";
/// 59.94 pictures woven two to a frame, top field first.
const INTERLACE: &str = "tinterlace=mode=interleave_top,setfield=tff";

/// Encode a lavfi graph ending in `[out0]` to MPEG-2 in Matroska, coded as
/// interlaced frames (top field first) unless `progressive`, its first
/// frame at `start` s.
fn mpeg2(dir: &Path, name: &str, graph: &str, progressive: bool, start: &str) -> PathBuf {
    let out = dir.join(format!("{name}.mkv"));
    let mut args = s(&["-f", "lavfi", "-i", graph, "-output_ts_offset", start]);
    args.extend(mpeg2_fields(progressive));
    args.push(out.display().to_string());
    run_fixture(&args);
    out
}

/// A source of `parts` (lavfi sources at one rate), joined, then `after`.
fn joined(parts: &[String], after: &str) -> String {
    let mut g = String::new();
    for (i, p) in parts.iter().enumerate() {
        g += &format!("{p}[p{i}];");
    }
    for i in 0..parts.len() {
        g += &format!("[p{i}]");
    }
    g += &format!("concat=n={}:v=1:a=0", parts.len());
    if !after.is_empty() {
        g += ",";
        g += after;
    }
    g + "[out0]"
}

fn video(fields: Option<Fields>) -> VideoEncode {
    let encoder = video_encoder_under_test();
    let q = quality(encoder);
    VideoEncode {
        encoder,
        stream: None,
        stream_id: None,
        decode: Decode::Software,
        rate: q.rate,
        cap: None,
        preset: q.preset,
        tune: None,
        film_grain: None,
        tuning: None,
        key_interval: None,
        colour: None,
        hdr: None,
        bit_depth: BitDepth::Source,
        trim_us: None,
        key_frames_us: vec![],
        cuts_us: vec![],
        first_segment: 0,
        cut_every_us: None,
        crop_even: false,
        scale: None,
        tonemap: None,
        dolby_vision_dual_layer: false,
        fields,
        dolby_vision: false,
        expert: None,
    }
}

fn pass(seek_cs: u32, video: VideoEncode) -> PassSpec {
    PassSpec {
        threads: None,
        source: Some(Source { format: SourceFormat::Matroska, seek_cs, probe: None, video_codec: None }),
        disc_read: None,
        title_read: None,
        stills: None,
        preview_clip: None,
        menu_text: None,
        video: Some(video),
        tracks: vec![],
        attachments: false,
        covers: false,
        kind: Default::default(),
        audio_arguments: Vec::new(),
        length_us: None,
        compare: None,
    }
}

/// One read of a source's fields by the ffmpeg under test: its standard
/// output.
fn field_read(src: &Path, spec: &PassSpec, read: FieldRead) -> Result<Vec<u8>, Refusal> {
    let listed = filters(&ffmpeg_under_test().unwrap());
    let devices = std::collections::HashMap::new();
    let path = src.display().to_string();
    let ctx = PassContext {
        input: Input::File(&path),
        devices: &devices,
        filters: Filters::Listed(&listed),
        decoders: scryer_transcode_command::Codecs::Unknown,
        encoders: scryer_transcode_command::Codecs::Unknown,
        fork: None,
    };
    let c = translate_field_scan(spec, &ctx, None, read)?;
    let out = Command::new(ffmpeg_under_test().unwrap()).args(&c.argv).output().unwrap();
    assert!(out.status.success(), "{:?}: {}", c.argv, String::from_utf8_lossy(&out.stderr));
    Ok(out.stdout)
}

/// The samples of a source as the worker reads them.
fn measure(src: &Path, duration_us: u64) -> FieldScan {
    let spec = pass(0, video(Some(Fields::Measure { duration_us })));
    let first = read_span(0, &field_read(src, &spec, FieldRead::FirstFrame).unwrap()).first_frame_us;
    let mut spans = Vec::new();
    loop {
        let starts = next_spans(duration_us, &spans);
        if starts.is_empty() {
            break;
        }
        for start_us in starts {
            spans.push(read_span(start_us, &field_read(src, &spec, FieldRead::Span { start_us }).unwrap()));
        }
    }
    FieldScan::of(first, spans)
}

/// The decoded pictures of a source, one hash each, by the fixture ffmpeg.
fn pictures(src: &Path) -> Vec<String> {
    let md5 = src.with_extension("md5");
    run_fixture(&s(&["-i", &src.display().to_string(), "-map", "0:v:0", "-fps_mode", "passthrough", "-f", "framemd5", &md5.display().to_string()]));
    let text = std::fs::read_to_string(&md5).unwrap();
    text.lines().filter(|l| !l.starts_with('#')).map(str::to_string).collect()
}

/// A source's field counts are only a test of the classifier when the
/// source is the same every time: made twice, a fixture decodes to the same
/// pictures.
#[test]
#[cfg_attr(not(fixture_has = "mpeg2video"), ignore = "needs the fixture ffmpeg's mpeg2video encoder")]
fn field_fixtures_are_made_the_same_every_time() {
    require(&["mpeg2video"], &[]);
    let dir = temp("fields-same");
    let graph = joined(&[moving("24000/1001", 20)], TELECINE);
    let a = pictures(&mpeg2(&dir, "a", &graph, false, "0"));
    let b = pictures(&mpeg2(&dir, "b", &graph, false, "0"));
    assert_eq!(a.len(), 600);
    let differ = a.iter().zip(&b).position(|(a, b)| a != b);
    assert_eq!(differ, None, "the same fixture made twice decodes to other pictures from frame {differ:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

fn verdicts(scan: &FieldScan) -> Vec<SpanVerdict> {
    scan.spans.iter().map(|s| s.verdict).collect()
}

#[test]
#[cfg_attr(
    not(all(fixture_has = "mpeg2video", under_test_filter = "idet", under_test_filter = "metadata")),
    ignore = "needs the fixture ffmpeg's mpeg2video encoder, and idet and metadata in the ffmpeg under test"
)]
fn sources_are_classified_by_their_samples() {
    require(&["mpeg2video"], &[]);
    let dir = temp("fields-classes");
    let film = "24000/1001";
    let field = "60000/1001";
    let ntsc = "30000/1001";
    // 120 s each: spans start at 6, 24, 42, 60, 78 and 96 s.
    let cases = [
        ("telecine", joined(&[moving(film, 120)], TELECINE), false, FieldClass::HardTelecine),
        // Still from 36 to 76 s: the spans at 42 and 60 s show nothing.
        ("telecine-still", joined(&[moving(film, 36), still(film, 40), moving(film, 44)], TELECINE), false, FieldClass::HardTelecine),
        ("interlaced", joined(&[moving(field, 120)], INTERLACE), false, FieldClass::Interlaced),
        ("interlaced-still", joined(&[moving(field, 36), still(field, 40), moving(field, 44)], INTERLACE), false, FieldClass::Interlaced),
        ("progressive", joined(&[moving(ntsc, 120)], ""), true, FieldClass::Progressive),
        // Telecine to 54 s, interlaced after.
        (
            "mixed",
            format!(
                "{};{}[i];[t][i]concat=n=2:v=1:a=0[out0]",
                joined(&[moving(film, 54)], TELECINE).replace("[out0]", "[t]"),
                joined(&[moving(field, 66)], INTERLACE).replace("[out0]", "").replace("[p0]", "[q0]")
            ),
            false,
            FieldClass::Mixed,
        ),
    ];
    for (name, graph, progressive, want) in cases {
        let src = mpeg2(&dir, name, &graph, progressive, "0");
        let scan = measure(&src, 120_000_000);
        assert_eq!(scan.class, want, "{name}: {:?}", scan.spans);
        assert_eq!(scan.first_frame_us, Some(0), "{name}");
        match name {
            // The still stretch reads as no evidence, not as progressive.
            "telecine-still" | "interlaced-still" => {
                let quiet = verdicts(&scan).iter().filter(|v| **v == SpanVerdict::Quiet).count();
                assert_eq!(quiet, 2, "{name}: {:?}", verdicts(&scan));
            }
            "progressive" => assert_eq!(scan.spans.len(), 12, "nothing to go on in the first spans: the rest are read"),
            _ => {}
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The video frames' times of a pass's segments, in ms, in order.
fn frame_times(dir: &Path) -> Vec<i64> {
    let mut segs: Vec<PathBuf> =
        std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).filter(|p| p.file_name().unwrap().to_string_lossy().starts_with('v')).collect();
    segs.sort();
    let mut t: Vec<i64> = segs.iter().flat_map(|p| mkv_blocks(p)).filter(|b| b.0 == 1).map(|b| b.1).collect();
    t.sort();
    t
}

fn encode(src: &Path, spec: &PassSpec, tag: &str) -> Vec<i64> {
    let out = temp(tag);
    run_under_test(&local_argv(spec, src, &out, &out.join("side.mkv")));
    let t = frame_times(&out);
    let _ = std::fs::remove_dir_all(&out);
    t
}

/// The frames a pass's video graph makes, before the encoder: each one's
/// time in the graph's time base and a hash of its picture.
fn graph_frames(src: &Path, spec: &PassSpec) -> Vec<String> {
    let dir = temp("fields-graph");
    let argv = local_argv(spec, src, &dir, &dir.join("side.mkv"));
    let input = argv.iter().position(|a| a == "-i").unwrap() + 2;
    let map = argv[input..].iter().position(|a| a == "-map").map(|i| argv[input + i + 1].clone()).unwrap();
    let vf = argv.iter().position(|a| a == "-vf").map(|i| argv[i + 1].clone()).unwrap();
    let md5 = dir.join("frames.md5");
    let mut cmd = argv[..input].to_vec();
    cmd.extend([s(&["-map", &map, "-fps_mode", "passthrough", "-vf", &vf, "-f", "framemd5"]), vec![md5.display().to_string()]].concat());
    run_under_test(&cmd);
    let text = std::fs::read_to_string(&md5).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    // `stream, dts, pts, duration, size, hash`: the time and the hash.
    text.lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| {
            let f: Vec<&str> = l.split(',').map(str::trim).collect();
            format!("{} {}", f[2], f[5])
        })
        .collect()
}

#[test]
#[cfg_attr(
    not(all(
        fixture_has = "mpeg2video",
        under_test_video,
        under_test_filter = "bwdif",
        under_test_filter = "fieldmatch",
        under_test_filter = "yadif",
        under_test_filter = "decimate",
        under_test_filter = "settb",
        under_test_filter = "setpts",
        under_test_filter = "trim"
    )),
    ignore = "needs the fixture ffmpeg's mpeg2video encoder, and a video encoder, bwdif, fieldmatch, yadif, decimate, settb, setpts and trim in the ffmpeg under test"
)]
fn treated_sources_come_out_at_their_rates() {
    require(&["mpeg2video"], &[]);
    let dir = temp("fields-rates");
    // The first frame at 1.5 s, as a source's first frame often is not at 0.
    let telecine = mpeg2(&dir, "telecine", &joined(&[moving("24000/1001", 10)], TELECINE), false, "1.5");
    let interlaced = mpeg2(&dir, "interlaced", &joined(&[moving("60000/1001", 10)], INTERLACE), false, "1.5");

    // 240 film frames carried as 300: back to 240, one film frame apart,
    // counted from the first frame.
    let t = encode(&telecine, &pass(0, video(Some(Fields::InverseTelecine { first_frame_us: 1_500_000 }))), "fields-ivtc");
    assert_eq!(t.len(), 240);
    for (n, ms) in t.iter().enumerate() {
        let want = (1_500_000 + n as u64 * FILM_NUM / FILM_DEN + 500) / 1000;
        assert!((*ms - want as i64).abs() <= 1, "frame {n} at {ms} ms, want {want}");
    }

    // 300 frames of two fields: 600, one field apart.
    let t = encode(&interlaced, &pass(0, video(Some(Fields::Deinterlace))), "fields-deint");
    assert_eq!(t.len(), 600);
    for (n, ms) in t.iter().enumerate() {
        let want = (1_500_000 + n as u64 * NTSC_NUM / NTSC_DEN / 2 + 500) / 1000;
        assert!((*ms - want as i64).abs() <= 1, "field {n} at {ms} ms, want {want}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The seek a resumed pass is given: a second before its trim, counted
/// from the source's start (`start_us`) in hundredths, as Scryer's restart
/// places it.
fn seek_before(start_us: u64, trim_us: u64) -> u32 {
    (trim_us.saturating_sub(start_us + 1_000_000) / 10_000) as u32
}

#[test]
#[cfg_attr(
    not(all(
        fixture_has = "mpeg2video",
        under_test_video,
        under_test_filter = "bwdif",
        under_test_filter = "fieldmatch",
        under_test_filter = "yadif",
        under_test_filter = "decimate",
        under_test_filter = "settb",
        under_test_filter = "setpts",
        under_test_filter = "trim",
        under_test_muxer = "framemd5"
    )),
    ignore = "needs the fixture ffmpeg's mpeg2video encoder, and a video encoder, bwdif, fieldmatch, yadif, decimate, settb, setpts, trim and the framemd5 muxer in the ffmpeg under test"
)]
fn a_resumed_treatment_makes_the_frames_of_an_unbroken_one() {
    require(&["mpeg2video"], &[]);
    let dir = temp("fields-resume");
    let first_us = 1_500_000;
    let telecine = mpeg2(&dir, "telecine", &joined(&[moving("24000/1001", 30)], TELECINE), false, "1.5");
    let interlaced = mpeg2(&dir, "interlaced", &joined(&[moving("60000/1001", 30)], INTERLACE), false, "1.5");
    let ivtc = || video(Some(Fields::InverseTelecine { first_frame_us: first_us }));
    let deint = || video(Some(Fields::Deinterlace));

    for (src, make, name) in [(&telecine, &ivtc as &dyn Fn() -> VideoEncode, "inverse telecine"), (&interlaced, &deint, "deinterlace")] {
        let whole = graph_frames(src, &pass(0, make()));
        let whole_times = encode(src, &pass(0, make()), "fields-whole");
        // Within a few µs of a cycle's first frame (the cycle rounds down),
        // inside one, just after the start, past the first cycle, and near
        // the end.
        let cycle_us = 5 * NTSC_NUM / NTSC_DEN;
        for trim_us in [first_us + 8 * cycle_us, first_us + 8 * cycle_us + 123_457, first_us + 40_000, first_us + cycle_us + 1, first_us + 28_900_000] {
            let mut v = make();
            v.trim_us = Some(trim_us);
            let resumed = pass(seek_before(first_us, trim_us), v);
            let part = graph_frames(src, &resumed);
            // The frames from the trim on: their times in the graph's time
            // base and their pictures.
            let tail: Vec<&String> = whole[whole.len() - part.len()..].iter().collect();
            assert_eq!(part.iter().collect::<Vec<_>>(), tail, "{name} resumed at {trim_us} µs");
            assert!(!part.is_empty(), "{name} resumed at {trim_us} µs made nothing");
            let times = encode(src, &resumed, "fields-part");
            assert_eq!(times[..], whole_times[whole_times.len() - times.len()..], "{name} resumed at {trim_us} µs");
            let first_ms = times[0];
            assert!(first_ms as u64 * 1000 + 1000 >= trim_us, "{name} resumed at {trim_us} µs starts at {first_ms} ms");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_inverse_telecine_resumes_one_cycle_early() {
    // Frame 5k is at first + k · 166833.33 µs; the trim at 2 s past the
    // first frame is in cycle 11, so cycle 10 (frame 50, output 40) is read
    // from, half a frame early.
    let r = telecine_resume(1_500_000, 3_500_000).unwrap();
    assert_eq!((r.source_frame, r.output_frame), (50, 40));
    assert_eq!(r.read_from_us, 1_500_000 + 50 * NTSC_NUM / NTSC_DEN - 16_683);
    // Inside the first cycle there is none before it: from the start.
    let r = telecine_resume(1_500_000, 1_600_000).unwrap();
    assert_eq!((r.source_frame, r.output_frame), (0, 0));
}
