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
const FILTERS: &[&str] = &["select", "tile", "scale", "format", "zscale", "tonemap", "sidedata", "trim"];
const ENCODERS: &[&str] = &["libaom-av1", "libx264", "aac", "libx265"];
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
        stills,
        preview_clip,
        compare: None,
    }
}

fn stills(frames: Vec<u64>, tile: Option<u32>, width: Option<u32>) -> PassSpec {
    spec(PassKind::Stills, Some(Stills { frames, tile, width, tonemap: None }), None)
}

fn clip(start: u64, length: u64, tonemap: Option<Tonemap>) -> PassSpec {
    spec(PassKind::PreviewClip, None, Some(PreviewClip { start, length, tonemap }))
}

fn on(spec: &PassSpec, release: FfmpegRelease, os: Os, filters: &[String], encoders: &[String], muxers: &[String]) -> Result<Command, Refusal> {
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

fn linux(spec: &PassSpec) -> Result<Command, Refusal> {
    on(spec, RELEASES[1], Os::Linux, &names(FILTERS), &names(ENCODERS), &names(MUXERS))
}

fn after<'a>(argv: &'a [String], option: &str) -> &'a str {
    let i = argv.iter().position(|a| a == option).unwrap_or_else(|| panic!("{option} in {argv:?}"));
    &argv[i + 1]
}

const HEAD: &[&str] = &["-nostdin", "-n", "-loglevel", "level+info", "-progress", "pipe:2"];

/// One full-size frame at a time in a clip: the first frame at or after
/// it, alone, at the picture's shape in square pixels.
#[test]
fn a_menu_background_is_one_full_size_frame() {
    let spec = stills(vec![12_500_000], None, None);
    let mut want = names(HEAD);
    want.extend(names(&[
        "-ss",
        "12.500000",
        "-t",
        "1.000000",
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
        "select=expr=gte(t\\,0.000000)*not(gte(prev_t\\,0.000000)),scale=w=trunc(ih*dar/2)*2:h=ih:out_range=full,format=pix_fmts=yuv420p",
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
        "-f",
        "image2",
        "-start_number",
        "0",
        STILL_PATTERN,
    ]));
    for release in RELEASES {
        for os in OSES {
            let c = on(&spec, release, os, &names(FILTERS), &names(ENCODERS), &names(MUXERS)).unwrap_or_else(|e| panic!("{release} {os:?}: {e:?}"));
            assert_eq!(c.argv, want, "{release} {os:?}");
            assert!(!c.shown.iter().any(|a| a.contains("127.0.0.1")));
            assert!(!c.stdout && c.segment_list.is_none() && !c.attachments);
        }
    }
    assert_eq!(spec.stills.as_ref().unwrap().sheets(), 1);
    assert_eq!(still_file(0), "s0.avif");
    assert_eq!(STILL_PATTERN, "s%d.avif");
}

/// Four frames just after each chapter mark, as one sheet four frames
/// wide, each frame 320 pixels wide.
#[test]
fn chapter_frames_are_one_sheet_per_title() {
    let marks = [0, 300 * S, 912 * S];
    let frames: Vec<u64> = marks.iter().flat_map(|m| (1..=4).map(move |i| m + i * S / 2)).collect();
    let spec = stills(frames, Some(4), Some(320));
    assert_eq!(spec.stills.as_ref().unwrap().layout(), (4, 3));
    assert_eq!(spec.stills.as_ref().unwrap().sheets(), 1);
    let c = linux(&spec).unwrap();
    assert_eq!(after(&c.argv, "-ss"), "0.500000");
    // Through the last frame's time.
    assert_eq!(after(&c.argv, "-t"), "914.500000");
    assert_eq!(after(&c.argv, "-frames:v"), "1");
    let vf = after(&c.argv, "-vf");
    let picks = vf.strip_prefix("select=expr=").unwrap().split_once("),scale=").unwrap().0;
    assert_eq!(picks.matches("*not(gte(prev_t").count(), 12);
    assert!(picks.starts_with("gte(t\\"), "{vf}");
    assert!(vf.contains("*not(gte(prev_t\\,913.500000))"), "times are from the first frame: {vf}");
    assert!(vf.ends_with(",scale=w=320:h=trunc(320/dar/2)*2:out_range=full,format=pix_fmts=yuv420p,tile=layout=4x3"), "{vf}");
}

/// A frame every 2 seconds over the first 4 minutes and the last 2, in
/// sheets of 60.
#[test]
fn a_scrub_strip_is_sheets_of_at_most_sixty_frames() {
    let length = 5400 * S;
    let mut frames: Vec<u64> = (0..120).map(|i| i * 2 * S).collect();
    frames.extend((0..60).map(|i| length - 120 * S + i * 2 * S));
    let spec = stills(frames, Some(10), Some(320));
    spec.validate().unwrap();
    let s = spec.stills.as_ref().unwrap();
    assert_eq!((s.layout(), s.sheets()), ((10, 6), 3));
    let c = linux(&spec).unwrap();
    // From the start: no seek.
    assert!(!c.argv.iter().any(|a| a == "-ss"), "{:?}", c.argv);
    assert_eq!(after(&c.argv, "-t"), "5399.000000");
    assert_eq!(after(&c.argv, "-frames:v"), "3");
    assert!(after(&c.argv, "-vf").ends_with(",tile=layout=10x6"));
    // A strip that does not fill its last sheet still writes it.
    let short = stills((0..61).map(|i| i * 2 * S).collect(), Some(10), Some(320));
    assert_eq!(short.stills.as_ref().unwrap().sheets(), 2);
    assert_eq!(after(&linux(&short).unwrap().argv, "-frames:v"), "2");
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
            let c = on(&spec, release, os, &names(FILTERS), &names(ENCODERS), &names(MUXERS)).unwrap_or_else(|e| panic!("{release} {os:?}: {e:?}"));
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
