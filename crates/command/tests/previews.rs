//! Each kind of preview translated: a menu background, a title's chapter
//! frames, a scrub strip and a clip, on every release line and OS, and
//! what a preview refuses.

use std::collections::HashMap;

use scryer_transcode_command::*;

const URL: &str = "http://127.0.0.1:41234/s/3f9a0c";
const RELEASES: [FfmpegRelease; 2] = [FfmpegRelease { major: 8, minor: 1 }, FfmpegRelease { major: 9, minor: 1 }];
const OSES: [Os; 3] = [Os::Linux, Os::Macos, Os::Windows];
const S: u64 = 1_000_000;

/// What the previews use, and a few names besides.
const FILTERS: &[&str] = &["setpts", "select", "tile", "concat", "scale", "format", "zscale", "tonemap", "sidedata", "trim"];
const ENCODERS: &[&str] = &["libaom-av1", "rawvideo", "libx264", "aac", "libx265"];
const MUXERS: &[&str] = &["image2", "avif", "mp4", "matroska"];

fn names(v: &[&str]) -> Vec<String> {
    v.iter().map(|a| a.to_string()).collect()
}

fn without(list: &[&str], name: &str) -> Vec<String> {
    list.iter().filter(|n| **n != name).map(|n| n.to_string()).collect()
}

fn spec(kind: PassKind, stills: Option<Stills>, preview_clip: Option<PreviewClip>) -> PassSpec {
    PassSpec {
        threads: None,
        source: Some(Source { format: SourceFormat::Mpegts, seek_cs: 0, probe: None, video_codec: None }),
        video: None,
        tracks: vec![],
        attachments: false,
        covers: false,
        kind,
        audio_arguments: Vec::new(),
        length_us: None,
        disc_read: None,
        title_read: None,
        range_read: None,
        stills,
        preview_clip,
        menu_text: None,
        compare: None,
    }
}

fn stills(frames: Vec<u64>, tile: Option<u32>, width: Option<u32>) -> PassSpec {
    spec(PassKind::Stills, Some(Stills { frames, tile, width, tonemap: None }), None)
}

fn clip(start: u64, length: u64, tonemap: Option<Tonemap>) -> PassSpec {
    spec(PassKind::PreviewClip, None, Some(PreviewClip { start, length, tonemap }))
}

fn on(spec: &PassSpec, release: FfmpegRelease, os: Os, filters: &[String], encoders: &[String], muxers: &[String]) -> Result<Vec<Command>, Refusal> {
    let d = HashMap::new();
    translate_preview(
        spec,
        &Dialect::for_build(Some(release), os).unwrap(),
        &PassContext {
            input: Input::Link(URL),
            devices: &d,
            filters: Filters::Listed(filters),
            decoders: Codecs::Unknown,
            encoders: Codecs::Listed(encoders),
            fork: None,
        },
        Some(muxers),
    )
}

fn linux_steps(spec: &PassSpec) -> Result<Vec<Command>, Refusal> {
    on(spec, RELEASES[1], Os::Linux, &names(FILTERS), &names(ENCODERS), &names(MUXERS))
}

/// A preview that is one ffmpeg run.
fn linux(spec: &PassSpec) -> Result<Command, Refusal> {
    linux_steps(spec).map(|mut steps| {
        assert_eq!(steps.len(), 1, "one run: {steps:?}");
        steps.remove(0)
    })
}

fn after<'a>(argv: &'a [String], option: &str) -> &'a str {
    let i = argv.iter().position(|a| a == option).unwrap_or_else(|| panic!("{option} in {argv:?}"));
    &argv[i + 1]
}

const HEAD: &[&str] = &["-nostdin", "-n", "-loglevel", "level+info", "-progress", "pipe:2"];

/// One full-size frame at a time in a clip: the first frame at or after
/// it, alone, at the picture's shape in square pixels, from a seek the
/// pre-roll before it.
#[test]
fn a_menu_background_is_one_full_size_frame() {
    let spec = stills(vec![12_500_000], None, None);
    let mut want = names(HEAD);
    want.extend(names(&[
        "-ss",
        "9.500000",
        "-t",
        "4.000000",
        "-f",
        "mpegts",
        "-protocol_whitelist",
        "http,tcp",
        "-i",
        URL,
        "-map",
        "0:V:0",
        "-an",
        "-sn",
        "-dn",
        "-vf",
        "setpts=expr=PTS+gt(STARTT\\,3.000000)*1000000.000000/TB,select=expr=gte(t\\,3.000000)*not(gte(prev_t\\,3.000000)),scale=w=trunc(ih*dar/2)*2:h=ih:out_range=full,format=pix_fmts=yuv420p",
        "-fps_mode",
        "passthrough",
        "-frames:v",
        "1",
        "-c:v",
        "libaom-av1",
        "-still-picture",
        "1",
        "-cpu-used",
        "6",
        "-crf",
        "20",
        "-flags:v",
        "+global_header",
        "-f",
        "image2",
        "-start_number",
        "0",
        STILL_PATTERN,
    ]));
    for release in RELEASES {
        for os in OSES {
            let steps = on(&spec, release, os, &names(FILTERS), &names(ENCODERS), &names(MUXERS)).unwrap_or_else(|e| panic!("{release} {os:?}: {e:?}"));
            let [c] = &steps[..] else { panic!("one run: {steps:?}") };
            assert_eq!(c.argv, want, "{release} {os:?}");
            assert!(!c.shown.iter().any(|a| a.contains("127.0.0.1")));
            assert!(!c.stdout && c.segment_list.is_none() && !c.attachments);
        }
    }
    assert_eq!(spec.stills.as_ref().unwrap().sheets(), 1);
    assert_eq!(still_file(0), "s0.avif");
    assert_eq!(STILL_PATTERN, "s%d.avif");
}

/// Runs split where a time lies more than [`STILL_RUN_GAP_US`] after the
/// one before it, and nowhere else.
#[test]
fn stills_are_read_in_runs_split_at_long_gaps() {
    let gap = STILL_RUN_GAP_US;
    assert_eq!(still_runs(&[]), Vec::<std::ops::Range<usize>>::new());
    assert_eq!(still_runs(&[5 * S]), [0..1]);
    assert_eq!(still_runs(&[0, gap, 2 * gap]), [0..3], "a gap of exactly the bound is decoded through");
    assert_eq!(still_runs(&[0, gap + 1, gap + 2, 3 * gap + 3]), [0..1, 1..3, 3..4]);
    // At most a run per still.
    let spread: Vec<u64> = (0..180).map(|i| i * 60 * S).collect();
    assert_eq!(still_runs(&spread).len(), 180);
}

/// A DVD title's program stream is not seeked: one run reads it from the
/// start, so each time is its playback time, whatever its timestamps do
/// where its cells meet.
#[test]
fn a_program_stream_is_read_from_its_start() {
    let mut spec = stills(vec![S / 2, 300 * S, 900 * S], Some(4), Some(320));
    spec.source = Some(Source { format: SourceFormat::Mpeg, seek_cs: 0, probe: None, video_codec: Some(InputVideoCodec::Mpeg2video) });
    let d = HashMap::new();
    let decoders = names(&["mpeg2video"]);
    let steps = translate_preview(
        &spec,
        &Dialect::for_build(Some(RELEASES[1]), Os::Linux).unwrap(),
        &PassContext {
            input: Input::Link(URL),
            devices: &d,
            filters: Filters::Listed(&names(FILTERS)),
            decoders: Codecs::Listed(&decoders),
            encoders: Codecs::Listed(&names(ENCODERS)),
            fork: None,
        },
        Some(&names(MUXERS)),
    )
    .unwrap();
    let [c] = &steps[..] else { panic!("one run: {steps:?}") };
    assert!(!c.argv.iter().any(|a| a == "-ss"), "{:?}", c.argv);
    assert_eq!(after(&c.argv, "-t"), "901.000000");
    assert_eq!(after(&c.argv, "-f"), "mpeg");
    assert!(after(&c.argv, "-vf").starts_with("select=expr=gte(t\\,0.500000)*"));
    assert!(after(&c.argv, "-vf").contains("gte(t\\,900.000000)"));
    assert_eq!(c.argv.last().unwrap(), STILL_PATTERN);
}

/// Four frames just after each chapter mark, as one sheet four frames
/// wide, each frame 320 pixels wide: a run per chapter, each seeking to its
/// first frame and keeping its four as uncompressed video, then a run that
/// lays the twelve out.
#[test]
fn chapter_frames_are_one_sheet_per_title() {
    let marks = [0, 300 * S, 912 * S];
    let frames: Vec<u64> = marks.iter().flat_map(|m| (1..=4).map(move |i| m + i * S / 2)).collect();
    let spec = stills(frames, Some(4), Some(320));
    assert_eq!(spec.stills.as_ref().unwrap().layout(), (4, 3));
    assert_eq!(spec.stills.as_ref().unwrap().sheets(), 1);
    let steps = linux_steps(&spec).unwrap();
    assert_eq!(steps.len(), 4);
    for (i, mark) in marks.iter().enumerate() {
        let argv = &steps[i].argv;
        // From the pre-roll before the first frame's time through the
        // last's.
        let from = (mark + S / 2).saturating_sub(STILL_RUN_PREROLL_US);
        if from == 0 {
            assert!(!argv.iter().any(|a| a == "-ss"), "{argv:?}");
        } else {
            assert_eq!(after(argv, "-ss"), format!("{}.500000", from / S));
        }
        assert_eq!(after(argv, "-t"), format!("{:.6}", (mark + 3 * S - from) as f64 / S as f64));
        assert_eq!(after(argv, "-i"), URL);
        let first = (mark + S / 2 - from) as f64 / S as f64;
        // A run that seeks moves a late landing's frames far on.
        let vf = match from {
            0 => after(argv, "-vf"),
            _ => after(argv, "-vf").strip_prefix(&format!("setpts=expr=PTS+gt(STARTT\\,{first:.6})*1000000.000000/TB,")).unwrap_or_else(|| panic!("{argv:?}")),
        };
        let picks = vf.strip_prefix("select=expr=").unwrap().split_once("),scale=").unwrap().0;
        assert_eq!(picks.matches("*not(gte(prev_t").count(), 4);
        assert!(vf.starts_with(&format!("select=expr=gte(t\\,{first:.6})*")), "times count from the seek: {vf}");
        assert!(vf.ends_with(",scale=w=320:h=trunc(320/dar/2)*2:out_range=full,format=pix_fmts=yuv420p"), "{vf}");
        assert_eq!(after(argv, "-frames:v"), "4");
        assert_eq!(after(argv, "-c:v"), "rawvideo");
        assert_eq!(&argv[argv.len() - 3..], ["-f", "matroska", &still_part_file(i)]);
    }
    let mut want = names(HEAD);
    for i in 0..3 {
        want.extend(names(&["-f", "matroska", "-protocol_whitelist", "file", "-i", &still_part_file(i)]));
    }
    want.extend(names(&[
        "-filter_complex",
        "[0:v][1:v][2:v]concat=n=3:v=1:a=0,tile=layout=4x3[s]",
        "-map",
        "[s]",
        "-fps_mode",
        "passthrough",
        "-frames:v",
        "1",
        "-c:v",
        "libaom-av1",
        "-still-picture",
        "1",
        "-cpu-used",
        "6",
        "-crf",
        "20",
        "-flags:v",
        "+global_header",
        "-f",
        "image2",
        "-start_number",
        "0",
        STILL_PATTERN,
    ]));
    assert_eq!(steps[3].argv, want);
    assert!(!steps[3].argv.iter().any(|a| a == URL), "the last run reads only the parts");

    // Laid out from the runs that kept frames only.
    let dialect = Dialect::for_build(Some(RELEASES[1]), Os::Linux).unwrap();
    let kept = still_layout(&spec, &dialect, &[0, 2]).unwrap();
    let inputs: Vec<&String> = kept.argv.iter().zip(&kept.argv[1..]).filter(|(a, _)| *a == "-i").map(|(_, b)| b).collect();
    assert_eq!(inputs, [&still_part_file(0), &still_part_file(2)]);
    assert_eq!(after(&kept.argv, "-filter_complex"), "[0:v][1:v]concat=n=2:v=1:a=0,tile=layout=4x3[s]");
    for parts in [&[][..], &[2, 0], &[1, 1], &[3]] {
        assert_eq!(still_layout(&spec, &dialect, parts).unwrap_err().code, codes::BOUNDS, "{parts:?}");
    }
}

/// A frame every 2 seconds over the first 4 minutes and the last 2, in
/// sheets of 60: one run for each end of the title, the middle never read.
#[test]
fn a_scrub_strip_is_sheets_of_at_most_sixty_frames() {
    let length = 5400 * S;
    let mut frames: Vec<u64> = (0..120).map(|i| i * 2 * S).collect();
    frames.extend((0..60).map(|i| length - 120 * S + i * 2 * S));
    let spec = stills(frames, Some(10), Some(320));
    spec.validate().unwrap();
    let s = spec.stills.as_ref().unwrap();
    assert_eq!((s.layout(), s.sheets()), ((10, 6), 3));
    let steps = linux_steps(&spec).unwrap();
    assert_eq!(steps.len(), 3);
    // From the start: no seek.
    assert!(!steps[0].argv.iter().any(|a| a == "-ss"), "{:?}", steps[0].argv);
    assert_eq!(after(&steps[0].argv, "-t"), "239.000000");
    assert_eq!(after(&steps[0].argv, "-frames:v"), "120");
    assert_eq!(after(&steps[1].argv, "-ss"), "5277.000000");
    assert_eq!(after(&steps[1].argv, "-t"), "122.000000");
    assert_eq!(after(&steps[1].argv, "-frames:v"), "60");
    assert_eq!(after(&steps[2].argv, "-frames:v"), "3");
    assert!(after(&steps[2].argv, "-filter_complex").ends_with(",tile=layout=10x6[s]"));
    // A strip that does not fill its last sheet still writes it.
    let short = stills((0..61).map(|i| i * 2 * S).collect(), Some(10), Some(320));
    assert_eq!(short.stills.as_ref().unwrap().sheets(), 2);
    let c = linux(&short).unwrap();
    assert_eq!(after(&c.argv, "-frames:v"), "2");
    assert!(after(&c.argv, "-vf").ends_with(",tile=layout=10x6"));
}

/// Up to eight times are a plain sum in the run's `select`. More are summed
/// in halves, to the most a pass takes, so the sum nests a few levels deep:
/// ffmpeg refuses an expression whose operations nest a hundred deep, and a
/// plain sum nests a level per term. The wide retry sums its times the same
/// way.
#[test]
fn a_run_of_many_times_sums_them_in_halves() {
    let half = |i: usize| i as u64 * S / 2;
    let pick = |t: u64| format!("gte(t\\,{0:.6})*not(gte(prev_t\\,{0:.6}))", t as f64 / S as f64);
    let select = |c: &Command| {
        let vf = after(&c.argv, "-vf");
        vf.split_once("select=expr=").unwrap().1.split_once(",scale=").unwrap().0.to_string()
    };
    // The sizes of the plain sums, in order; each pass over them joins
    // neighbours in pairs until one is left.
    let grouped = |sizes: &[usize], at: &dyn Fn(usize) -> u64| {
        let mut next = 0;
        let mut sums: Vec<String> = sizes
            .iter()
            .map(|n| {
                next += n;
                (next - n..next).map(|i| pick(at(i))).collect::<Vec<_>>().join("+")
            })
            .collect();
        while sums.len() > 1 {
            sums = sums.chunks(2).map(|pair| format!("({})+({})", pair[0], pair[1])).collect();
        }
        sums.remove(0)
    };
    let run = |n: usize| linux(&stills((0..n).map(half).collect(), Some(10), Some(320))).unwrap();
    assert_eq!(select(&run(8)), grouped(&[8], &half));
    assert_eq!(select(&run(9)), grouped(&[4, 5], &half));
    let most = [5, 6, 5, 6, 5, 6, 6, 6].repeat(4);
    assert_eq!(most.iter().sum::<usize>(), MAX_STILL_FRAMES);
    assert_eq!(select(&run(MAX_STILL_FRAMES)), grouped(&most, &half));

    let late = stills((0..MAX_STILL_FRAMES).map(|i| 60 * S + half(i)).collect(), Some(10), Some(320));
    let d = HashMap::new();
    let ctx = PassContext {
        input: Input::Link(URL),
        devices: &d,
        filters: Filters::Listed(&names(FILTERS)),
        decoders: Codecs::Unknown,
        encoders: Codecs::Listed(&names(ENCODERS)),
        fork: None,
    };
    let retries = translate_preview_retries(&late, &Dialect::for_build(Some(RELEASES[1]), Os::Linux).unwrap(), &ctx, Some(&names(MUXERS))).unwrap();
    let [Some(wide)] = &retries[..] else { panic!("one retried run: {retries:?}") };
    let first: u64 = after(&wide.argv, "-ss").split_once('.').unwrap().0.parse().unwrap();
    assert_eq!(select(wide), grouped(&most, &|i| (60 - first) * S + half(i)));
}

/// H.264 480 pixels high with stereo AAC from the first audio stream, if
/// any, in an MP4 with its index at the front; no subtitles.
#[test]
fn a_clip_is_h264_480_high_with_stereo_aac() {
    let spec = clip(600 * S, 60 * S, None);
    let mut want = names(HEAD);
    want.extend(names(&[
        "-ss",
        "600.000000",
        "-t",
        "60.000000",
        "-f",
        "mpegts",
        "-protocol_whitelist",
        "http,tcp",
        "-i",
        URL,
        "-map",
        "0:V:0",
        "-map",
        "0:a:0?",
        "-sn",
        "-dn",
        "-vf",
        "scale=w=trunc(480*dar/2)*2:h=480,format=pix_fmts=yuv420p",
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "23",
        "-c:a",
        "aac",
        "-ac",
        "2",
        "-b:a",
        "128k",
        "-movflags",
        "+faststart",
        "-f",
        "mp4",
        PREVIEW_CLIP_FILE,
    ]));
    for release in RELEASES {
        for os in OSES {
            let steps = on(&spec, release, os, &names(FILTERS), &names(ENCODERS), &names(MUXERS)).unwrap_or_else(|e| panic!("{release} {os:?}: {e:?}"));
            let [c] = &steps[..] else { panic!("one run: {steps:?}") };
            assert_eq!(c.argv, want, "{release} {os:?}");
        }
    }
    let mut threaded = spec.clone();
    threaded.threads = Some(4);
    let t = linux(&threaded).unwrap().argv;
    assert_eq!(after(&t, "-filter_threads"), "4");
    assert_eq!(after(&t, "-threads"), "4");
}

/// An HDR source is tone mapped for the preview, before it is scaled.
#[test]
fn hdr_previews_are_tone_mapped() {
    let pq = Tonemap { source: TonemapSource::Pq, peak_nits: Some(1000) };
    let c = linux(&clip(0, 10 * S, Some(pq))).unwrap();
    let vf = after(&c.argv, "-vf");
    assert!(vf.starts_with("zscale=transferin=smpte2084:"), "{vf}");
    assert!(vf.contains(",tonemap=tonemap=mobius:desat=0:peak=10.00,"), "{vf}");
    assert!(vf.ends_with(",scale=w=trunc(480*dar/2)*2:h=480,format=pix_fmts=yuv420p"), "{vf}");
    let mut sheet = stills(vec![S, 2 * S], Some(2), Some(320));
    sheet.stills.as_mut().unwrap().tonemap = Some(Tonemap { source: TonemapSource::Hlg, peak_nits: None });
    let vf = after(&linux(&sheet).unwrap().argv, "-vf").to_string();
    let (select, rest) = vf.split_once("),zscale=transferin=arib-std-b67:").expect("the tone map follows the pick");
    assert!(select.starts_with("select=") && rest.contains(",scale=w=320:"), "{vf}");
    // Profile 5 has no HDR10 base.
    let dv = Tonemap { source: TonemapSource::DolbyVisionProfile5, peak_nits: None };
    assert_eq!(linux(&clip(0, S, Some(dv))).unwrap_err().code, codes::TONEMAP);
    let mut sheet = stills(vec![S], None, None);
    sheet.stills.as_mut().unwrap().tonemap = Some(dv);
    assert_eq!(linux(&sheet).unwrap_err().code, codes::TONEMAP);
}

/// A build that lists its components and lacks one the preview needs.
#[test]
fn a_preview_is_refused_by_what_the_build_lacks() {
    let still = stills(vec![S, 2 * S], Some(2), None);
    let movie = clip(0, S, None);
    let (f, e, m) = (names(FILTERS), names(ENCODERS), names(MUXERS));
    let refused = |spec: &PassSpec, f: &[String], e: &[String], m: &[String]| on(spec, RELEASES[1], Os::Linux, f, e, m).unwrap_err();
    for filter in ["select", "tile", "scale", "format"] {
        let r = refused(&still, &without(FILTERS, filter), &e, &m);
        assert_eq!((r.code, r.filter.as_deref()), (codes::FILTER, Some(filter)));
    }
    assert_eq!(refused(&still, &f, &without(ENCODERS, "libaom-av1"), &m).code, codes::ENCODER);
    assert_eq!(refused(&still, &f, &e, &without(MUXERS, "image2")).code, codes::MUXER);
    assert_eq!(refused(&still, &f, &e, &without(MUXERS, "avif")).code, codes::MUXER);
    // Stills far apart are read in runs whose frames are joined.
    let apart = stills(vec![S, 100 * S], Some(2), Some(320));
    let r = refused(&apart, &without(FILTERS, "concat"), &e, &m);
    assert_eq!((r.code, r.filter.as_deref()), (codes::FILTER, Some("concat")));
    // A run that seeks marks a late landing with setpts.
    let r = refused(&apart, &without(FILTERS, "setpts"), &e, &m);
    assert_eq!((r.code, r.filter.as_deref()), (codes::FILTER, Some("setpts")));
    assert_eq!(refused(&apart, &f, &without(ENCODERS, "rawvideo"), &m).code, codes::ENCODER);
    assert_eq!(refused(&apart, &f, &e, &without(MUXERS, "matroska")).code, codes::MUXER);
    assert_eq!(refused(&movie, &f, &without(ENCODERS, "libx264"), &m).code, codes::ENCODER);
    assert_eq!(refused(&movie, &f, &without(ENCODERS, "aac"), &m).code, codes::ENCODER);
    assert_eq!(refused(&movie, &f, &e, &without(MUXERS, "mp4")).code, codes::MUXER);
    // A clip needs neither the stills' filters nor their encoder.
    on(
        &movie,
        RELEASES[1],
        Os::Linux,
        &without(&without(FILTERS, "tile").iter().map(String::as_str).collect::<Vec<_>>(), "select"),
        &without(ENCODERS, "libaom-av1"),
        &without(MUXERS, "avif"),
    )
    .unwrap();
    // Listings not read refuse nothing.
    let d = HashMap::new();
    let ctx = PassContext { input: Input::Link(URL), devices: &d, filters: Filters::Unknown, decoders: Codecs::Unknown, encoders: Codecs::Unknown, fork: None };
    translate_preview(&still, &Dialect::for_build(Some(RELEASES[1]), Os::Linux).unwrap(), &ctx, None).unwrap();
    // Neither runs as an ordinary pass.
    let d = Dialect::for_build(Some(RELEASES[1]), Os::Linux).unwrap();
    assert_eq!(translate(&still, &d, &ctx).unwrap_err().code, codes::SPEC);
    assert_eq!(translate(&movie, &d, &ctx).unwrap_err().code, codes::SPEC);
    // Nor anything else as a preview.
    let mut other = movie.clone();
    other.kind = PassKind::Transcode;
    other.preview_clip = None;
    assert!(translate_preview(&other, &d, &ctx, None).is_err());
}

/// A piece cut out of a clip gives its first frame, wherever in the piece it
/// comes, as the same still a stills pass writes.
#[test]
fn a_sample_is_the_first_frame_of_its_piece() {
    let d = HashMap::new();
    let (filters, encoders, decoders) = (names(FILTERS), names(ENCODERS), names(&["mpeg2video"]));
    let ctx = PassContext {
        input: Input::Link(URL),
        devices: &d,
        filters: Filters::Listed(&filters),
        decoders: Codecs::Listed(&decoders),
        encoders: Codecs::Listed(&encoders),
        fork: None,
    };
    let dialect = Dialect::for_build(Some(RELEASES[1]), Os::Linux).unwrap();
    let sample = |spec: &PassSpec, muxers: &[String]| translate_sample(spec, &dialect, &ctx, Some(muxers));
    let ts = stills(vec![0], None, Some(480));
    let mut dvd = ts.clone();
    dvd.source = Some(Source { format: SourceFormat::Mpeg, seek_cs: 0, probe: None, video_codec: Some(InputVideoCodec::Mpeg2video) });
    for spec in [&ts, &dvd] {
        let made = sample(spec, &names(MUXERS)).unwrap();
        assert_eq!(after(&made.argv, "-t"), "30.000000");
        let steps = translate_preview(spec, &dialect, &ctx, Some(&names(MUXERS))).unwrap();
        let [step] = steps.as_slice() else { panic!("one run") };
        let mut same = step.argv.clone();
        let t = same.iter().position(|a| a == "-t").unwrap();
        same[t + 1] = "30.000000".into();
        assert_eq!(made.argv, same, "but for how far it reads, the stills pass");
        assert!(!made.argv.iter().any(|a| a == "-ss"));
    }
    assert_eq!(sample(&ts, &without(MUXERS, "avif")).unwrap_err().code, codes::MUXER);
    // A program stream's codec is named, so its decoder has to be listed; for
    // the stills pass as well.
    let unlisted = PassContext { decoders: Codecs::Unknown, ..ctx };
    assert_eq!(translate_sample(&dvd, &dialect, &unlisted, Some(&names(MUXERS))).unwrap_err().code, codes::VIDEO_DECODER);
    assert_eq!(translate_preview(&dvd, &dialect, &unlisted, Some(&names(MUXERS))).unwrap_err().code, codes::VIDEO_DECODER);
    let not_one_frame = [stills(vec![S], None, None), stills(vec![0, S], Some(2), None), stills(vec![0], Some(1), None), clip(0, S, None)];
    for spec in &not_one_frame {
        assert_eq!(sample(spec, &names(MUXERS)).unwrap_err().code, codes::SPEC);
    }
}
