use scryer_transcode_command::{
    CLIP_UNIT, ClipRange, DiscFile, MAX_CLIP_RANGES, MAX_DISC_NUMBER, MAX_READ_TITLES, MAX_TITLE_CLIPS, MAX_TITLE_READ_BYTES, PassKind, PassSpec, RangeRead,
    ReaderKind, Source, SourceFormat, TitleRead, TitleRequest, TitleSource, Tonemap, TonemapSource, codes,
};
use serde_json::{Value, json};

fn pass(value: Value) -> PassSpec {
    serde_json::from_value(value).unwrap()
}

fn valid_roundtrip(spec: &PassSpec) {
    spec.validate().unwrap();
    assert_eq!(&pass(serde_json::to_value(spec).unwrap()), spec);
}

#[test]
fn only_drive_passes_omit_the_file_source() {
    let mut nav = pass(json!({"kind":"disc_navigation"}));
    valid_roundtrip(&nav);
    assert!(serde_json::to_value(&nav).unwrap().get("source").is_none());
    nav.source = Some(Source { format: SourceFormat::Mpegts, seek_cs: 0, probe: None, video_codec: None });
    assert!(nav.validate().is_err());
    let scan = pass(json!({"kind":"disc_title_scan"}));
    valid_roundtrip(&scan);
    assert!(scan.kind.is_drive());
    for kind in ["transcode", "remux", "compare", "stills", "preview_clip", "disc_read", "disc_title_read", "disc_range_read", "future"] {
        assert!(pass(json!({"kind":kind})).validate().is_err());
    }
}

#[test]
fn disc_listing_has_unambiguous_paths_and_bounded_lengths() {
    let read = pass(json!({"kind":"disc_read","disc_read":{"readers":["free_mkv"],
        "files":[{"path":"BDMV/STREAM/00001.m2ts","length":20}]}}));
    valid_roundtrip(&read);
    valid_roundtrip(&pass(json!({"kind":"disc_read","disc_read":{"readers":["free_mkv"],
        "files":[{"path":"VIDEO_TS/VTS_01_1.VOB","length":20}]}})));
    let long = format!("BDMV/STREAM/{}.m2ts", "1".repeat(255));
    for path in [
        "",
        "/root",
        "a/../b",
        "a/./b",
        "a//b",
        "a\\b",
        "C:/data",
        "bdmv/stream/00001.M2TS",
        "BDMV/index.bdmv",
        "BDMV/STREAM/x/y.m2ts",
        "VIDEO_TS/VTS_01_0.IFO",
        "OTHER/00001.m2ts",
        "BDMV/STREAM/00002.m2ts.",
        "BDMV/STREAM/CON",
        "VIDEO_TS/nul.VOB",
        &long,
    ] {
        let mut bad = read.clone();
        bad.disc_read.as_mut().unwrap().files.push(DiscFile { path: path.into(), length: 10 });
        assert!(bad.validate().is_err(), "{path}");
    }
    let mut bad = read.clone();
    bad.disc_read.as_mut().unwrap().files.push(DiscFile { path: "BDMV/STREAM/00002.m2ts".into(), length: u64::MAX });
    assert!(bad.validate().is_err());
    let mut unknown = read;
    unknown.disc_read.as_mut().unwrap().readers.push(ReaderKind::Unknown);
    assert!(unknown.validate().is_err());
}

fn disc(readers: serde_json::Value, path: &str) -> PassSpec {
    pass(json!({"kind":"disc_read","disc_read":{"readers":readers,"files":[{"path":path,"length":2048}]}}))
}

const DVD: &str = "VIDEO_TS/VTS_01_1.VOB";
const BLU_RAY: &str = "BDMV/STREAM/00001.m2ts";

#[test]
fn libdvdcss_is_named_first_and_only_for_a_dvd() {
    for readers in [json!(["dvd_css"]), json!(["dvd_css", "free_mkv"]), json!(["dvd_css", "make_mkv"]), json!(["dvd_css", "free_mkv", "make_mkv"])] {
        valid_roundtrip(&disc(readers.clone(), DVD));
        assert_eq!(disc(readers.clone(), BLU_RAY).validate().unwrap_err().code, codes::SPEC, "{readers}");
    }
    for readers in [json!([]), json!(["free_mkv", "dvd_css"]), json!(["dvd_css", "dvd_css"]), json!(["dvd_css", "later_mkv"])] {
        assert_eq!(disc(readers.clone(), DVD).validate().unwrap_err().code, codes::SPEC, "{readers}");
    }
    let mut mixed = disc(json!(["dvd_css"]), DVD);
    mixed.disc_read.as_mut().unwrap().files.push(DiscFile { path: BLU_RAY.into(), length: 1 });
    assert!(mixed.validate().is_err());
}

#[test]
fn freemkv_and_makemkv_come_alone_or_in_either_order() {
    let allowed = [json!(["free_mkv"]), json!(["make_mkv"]), json!(["free_mkv", "make_mkv"]), json!(["make_mkv", "free_mkv"])];
    for readers in allowed {
        valid_roundtrip(&disc(readers.clone(), DVD));
        valid_roundtrip(&disc(readers.clone(), BLU_RAY));
        let mut led = readers;
        led.as_array_mut().unwrap().insert(0, json!("dvd_css"));
        valid_roundtrip(&disc(led.clone(), DVD));
        assert_eq!(disc(led.clone(), BLU_RAY).validate().unwrap_err().code, codes::SPEC, "{led}");
    }
    let refused = [
        json!([]),
        json!(["free_mkv", "free_mkv"]),
        json!(["make_mkv", "make_mkv"]),
        json!(["make_mkv", "free_mkv", "make_mkv"]),
        json!(["free_mkv", "make_mkv", "free_mkv"]),
        json!(["dvd_css", "make_mkv", "make_mkv"]),
        json!(["make_mkv", "dvd_css", "free_mkv"]),
        json!(["make_mkv", "free_mkv", "dvd_css"]),
        json!(["later_mkv"]),
        json!(["make_mkv", "later_mkv"]),
        json!(["later_mkv", "free_mkv"]),
    ];
    for readers in refused {
        for path in [DVD, BLU_RAY] {
            assert_eq!(disc(readers.clone(), path).validate().unwrap_err().code, codes::SPEC, "{readers}");
        }
    }
}

#[test]
fn the_reader_kinds_travel_and_an_unknown_one_still_decodes() {
    for (kind, code) in [(ReaderKind::DvdCss, "dvd_css"), (ReaderKind::FreeMkv, "free_mkv"), (ReaderKind::MakeMkv, "make_mkv")] {
        assert_eq!(serde_json::to_value(kind).unwrap(), json!(code));
        assert_eq!(serde_json::from_value::<ReaderKind>(json!(code)).unwrap(), kind);
    }
    assert_eq!(serde_json::from_value::<ReaderKind>(json!("later_mkv")).unwrap(), ReaderKind::Unknown);
}

#[test]
fn a_title_read_names_bounded_distinct_titles_by_source_and_clips() {
    let read = pass(json!({"kind":"disc_title_read","title_read":{"titles":[
        {"source":{"kind":"playlist","number":1},"clips":[13,14,15,13],"max_bytes":20},
        {"source":{"kind":"clip","number":23},"clips":[23],"max_bytes":4}]}}));
    valid_roundtrip(&read);
    assert_eq!(serde_json::to_value(&read).unwrap()["title_read"]["titles"][1]["source"], json!({"kind":"clip","number":23}));
    let bounds = |f: &dyn Fn(&mut TitleRead)| {
        let mut bad = read.clone();
        f(bad.title_read.as_mut().unwrap());
        assert_eq!(bad.validate().unwrap_err().code, codes::BOUNDS);
    };
    bounds(&|r| r.titles.clear());
    bounds(&|r| r.titles = vec![r.titles[0].clone(); 2]);
    bounds(&|r| r.titles[0].clips.clear());
    bounds(&|r| r.titles[0].clips = vec![1; MAX_TITLE_CLIPS + 1]);
    bounds(&|r| r.titles[0].clips[0] = MAX_DISC_NUMBER + 1);
    bounds(&|r| r.titles[0].source = TitleSource::Playlist { number: MAX_DISC_NUMBER + 1 });
    bounds(&|r| r.titles[0].source = TitleSource::Unknown);
    // A DVD's titles are counted from 1 to 99.
    bounds(&|r| r.titles[0].source = TitleSource::Title { number: 0 });
    bounds(&|r| r.titles[0].source = TitleSource::Title { number: 100 });
    bounds(&|r| r.titles[1].clips = vec![23, 24]);
    bounds(&|r| r.titles[1].source = TitleSource::Clip { number: 24 });
    bounds(&|r| r.titles[0].max_bytes = 0);
    bounds(&|r| r.titles[0].max_bytes = MAX_TITLE_READ_BYTES + 1);
    bounds(&|r| {
        r.titles[0].max_bytes = MAX_TITLE_READ_BYTES;
        r.titles[1].max_bytes = 1;
    });
    bounds(&|r| {
        let t = r.titles[1].clone();
        r.titles = (0..=MAX_READ_TITLES as u32).map(|n| TitleRequest { source: TitleSource::Clip { number: n }, clips: vec![n], ..t.clone() }).collect();
    });
    // The same clips from another playlist are another title.
    let mut other = read.clone();
    let mut again = other.title_read.as_ref().unwrap().titles[0].clone();
    again.source = TitleSource::Playlist { number: 2 };
    other.title_read.as_mut().unwrap().titles.push(again);
    valid_roundtrip(&other);
    // The data belongs to its kind alone.
    let mut misplaced = read.clone();
    misplaced.kind = PassKind::DiscTitleScan;
    assert!(misplaced.validate().is_err());
    let later = pass(json!({"kind":"disc_title_read","title_read":{"titles":[{"source":{"kind":"later","number":1},"clips":[1],"max_bytes":1}]}}));
    assert_eq!(later.title_read.as_ref().unwrap().titles[0].source, TitleSource::Unknown);
    assert!(later.validate().is_err());
}

/// Units of a clip 100 units long.
fn part(clip: u32, start: u64, end: u64) -> ClipRange {
    ClipRange { path: format!("BDMV/STREAM/{clip:05}.m2ts"), clip_length: 100 * CLIP_UNIT, offset: start, length: end - start }
}

#[test]
fn a_range_read_is_of_whole_units_and_shares_those_two_parts_need() {
    let u = CLIP_UNIT;
    let files = |ranges: Vec<ClipRange>| {
        let files = RangeRead { ranges }.merged().unwrap();
        files.into_iter().map(|f| (f.path, f.offset / u, f.length / u)).collect::<Vec<_>>()
    };
    let name = |clip: u32| format!("BDMV/STREAM/{clip:05}.m2ts");
    // One play item of a clip that holds several.
    assert_eq!(files(vec![part(1, 10 * u + 192, 20 * u - 192)]), [(name(1), 10, 10)]);
    // Two that share a unit, two that only touch, and one apart, in any order.
    assert_eq!(files(vec![part(1, 20 * u - 192, 30 * u), part(1, 10 * u, 20 * u - 192)]), [(name(1), 10, 20)]);
    assert_eq!(files(vec![part(1, 5 * u, 6 * u), part(1, 4 * u, 5 * u)]), [(name(1), 4, 2)]);
    assert_eq!(
        files(vec![part(2, 0, u), part(1, 50 * u, 60 * u), part(1, 0, u), part(1, 55 * u, 56 * u)]),
        [(name(1), 0, 1), (name(1), 50, 10), (name(2), 0, 1)]
    );
    // The same part twice is read once.
    assert_eq!(files(vec![part(1, 0, 1); 2]), [(name(1), 0, 1)]);
    let file = &RangeRead { ranges: vec![part(1, 10 * u + 192, 20 * u)] }.merged().unwrap()[0];
    assert_eq!(file.position("bdmv/stream/00001.M2TS", 10 * u + 192), Some(192));
    assert_eq!([file.position(&name(1), 10 * u - 1), file.position(&name(1), 20 * u), file.position(&name(2), 10 * u)], [None; 3]);
}

#[test]
fn a_range_read_names_bounded_parts_of_numbered_clips() {
    let read = pass(json!({"kind":"disc_range_read","range_read":{"ranges":[
        {"path":"BDMV/STREAM/00001.m2ts","clip_length":614400,"offset":192,"length":7000}]}}));
    valid_roundtrip(&read);
    assert!(read.kind.is_drive());
    let bounds = |f: &dyn Fn(&mut Vec<ClipRange>)| {
        let mut bad = read.clone();
        f(&mut bad.range_read.as_mut().unwrap().ranges);
        assert_eq!(bad.validate().unwrap_err().code, codes::BOUNDS);
    };
    bounds(&|r| r.clear());
    bounds(&|r| *r = vec![r[0].clone(); MAX_CLIP_RANGES + 1]);
    bounds(&|r| r[0].length = 0);
    bounds(&|r| r[0].offset = 614_400);
    bounds(&|r| r[0].length = 614_400);
    bounds(&|r| r[0].offset = u64::MAX);
    bounds(&|r| r[0].length = u64::MAX);
    // The last unit is not whole.
    bounds(&|r| (r[0].clip_length, r[0].offset) = (614_401, 614_400));
    bounds(&|r| r[0] = ClipRange { clip_length: u64::MAX - u64::MAX % CLIP_UNIT, offset: 0, length: MAX_TITLE_READ_BYTES + 1, ..r[0].clone() });
    bounds(&|r| r.push(ClipRange { clip_length: 614_400 + CLIP_UNIT, ..r[0].clone() }));
    bounds(&|r| r.push(ClipRange { path: "BDMV/STREAM/00001.M2TS".into(), ..r[0].clone() }));
    for path in
        ["VIDEO_TS/VTS_01_1.VOB", "BDMV/STREAM/x.m2ts", "BDMV/STREAM/000001.m2ts", "BDMV/STREAM/+0001.m2ts", "BDMV/STREAM/SSIF/00001.m2ts", "00001.m2ts", ""]
    {
        bounds(&|r| r[0].path = path.into());
    }
    let mut misplaced = read.clone();
    misplaced.kind = PassKind::DiscTitleScan;
    assert!(misplaced.validate().is_err());
}

#[test]
fn disc_paths_refuse_windows_device_names_in_every_part() {
    for name in [
        "CON",
        "con",
        "Prn",
        "AUX",
        "nul",
        "CONIN$",
        "conout$",
        "COM1",
        "com9",
        "COM0",
        "LPT1",
        "lpt9",
        "COM¹",
        "LPT³",
        "CON.txt",
        "aux.m2ts",
        "NUL.tar.gz",
        "CON .txt",
        "Com1  .m2ts",
        "LPT2..x",
    ] {
        for path in [format!("BDMV/STREAM/{name}"), format!("BDMV/{name}/00001.m2ts"), format!("{name}/VIDEO_TS")] {
            assert!(!scryer_transcode_command::valid_disc_path(&path), "{path}");
        }
    }
    for path in [
        "BDMV/STREAM/00001.m2ts",
        "VIDEO_TS/VTS_01_1.VOB",
        "BDMV/STREAM/CONSOLE.m2ts",
        "BDMV/STREAM/COM10",
        "BDMV/STREAM/LPT",
        "BDMV/STREAM/xCON",
        "BDMV/STREAM/NULL.m2ts",
        "BDMV/STREAM/COM1x.m2ts",
        "BDMV/AUXDATA/00001.m2ts",
    ] {
        assert!(scryer_transcode_command::valid_disc_path(path), "{path}");
    }
}

#[test]
fn previews_require_matching_parameters_and_a_bounded_timeline() {
    let source = Source { format: SourceFormat::Mpegts, seek_cs: 0, probe: None, video_codec: None };
    let mut stills = pass(json!({"kind":"stills","source":source,"stills":{"frames":[100,200],"tile":2}}));
    valid_roundtrip(&stills);
    stills.stills.as_mut().unwrap().frames = vec![1; 61];
    assert!(stills.validate().is_err());
    // Up to a scrub strip's 180 rising frames, a sheet holding at most 60.
    let rising = |n: u64| (1..=n).map(|i| i * 2_000_000).collect::<Vec<u64>>();
    let strip = |frames: Vec<u64>, tile: u32| {
        pass(json!({"kind":"stills","source":source,"stills":{"frames":frames,"tile":tile,"width":320,"tonemap":{"source":"pq"}}}))
    };
    valid_roundtrip(&strip(rising(180), 10));
    assert_eq!(strip(rising(181), 10).validate().unwrap_err().code, codes::BOUNDS);
    // 7 columns of 60 frames take 9 rows: 63 a sheet.
    assert_eq!(strip(rising(60), 7).validate().unwrap_err().code, codes::BOUNDS);
    valid_roundtrip(&strip(rising(60), 6));
    for width in [0, 14, 321, 16_386] {
        let mut s = strip(rising(4), 2);
        s.stills.as_mut().unwrap().width = Some(width);
        assert_eq!(s.validate().unwrap_err().code, codes::BOUNDS, "{width}");
    }
    let mut dv = strip(rising(4), 2);
    dv.stills.as_mut().unwrap().tonemap = Some(Tonemap { source: TonemapSource::DolbyVisionProfile5, peak_nits: None });
    assert_eq!(dv.validate().unwrap_err().code, codes::TONEMAP);
    let mut dim = pass(json!({"kind":"preview_clip","source":source,"preview_clip":{"start":0,"length":1,"tonemap":{"source":"hlg","peak_nits":99}}}));
    assert_eq!(dim.validate().unwrap_err().code, codes::BOUNDS);
    dim.preview_clip.as_mut().unwrap().tonemap = Some(Tonemap { source: TonemapSource::Hlg, peak_nits: Some(1000) });
    valid_roundtrip(&dim);
    let mut clip = pass(json!({"kind":"preview_clip","source":source,"preview_clip":{"start":0,"length":60_000_000}}));
    valid_roundtrip(&clip);
    clip.preview_clip.as_mut().unwrap().length += 1;
    assert!(clip.validate().is_err());
    clip.preview_clip.as_mut().unwrap().length = 1;
    clip.preview_clip.as_mut().unwrap().start = u64::MAX;
    assert!(clip.validate().is_err());
    clip.stills = stills.stills;
    assert!(clip.validate().is_err());
}
