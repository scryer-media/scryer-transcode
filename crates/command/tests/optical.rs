use scryer_transcode_command::{DiscFile, PassSpec, ReaderKind, Source, SourceFormat, Tonemap, TonemapSource, codes};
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
    for kind in ["transcode", "remux", "compare", "stills", "preview_clip", "disc_read", "future"] {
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
