//! Opus channel placement, run through the ffmpeg under test.
//!
//! Each source channel carries its own tone, so a channel written to the
//! wrong place shows as the wrong tone in a decoded channel. The sources
//! are FLAC in Matroska: FLAC carries the layout, where Matroska PCM only
//! gives a channel count and ffmpeg then assumes its default layout.

use std::path::{Path, PathBuf};

use scryer_transcode_command::{DefaultFlag, PassSpec, SideTrack, Source, SourceFormat, Title};
use scryer_transcode_testcore::fixture::{localize, require, run_fixture, run_under_test, temp, translated};

const RATE: usize = 48_000;

/// Tones by source channel; the low-frequency channel gets a tone it can carry.
fn tone(channel: usize, lfe: Option<usize>) -> usize {
    if lfe == Some(channel) { 60 } else { 200 + 150 * channel }
}

/// A two-second FLAC source in `layout`, one tone per channel in ffmpeg's
/// channel order.
fn source(dir: &Path, layout: &str, channels: usize, lfe: Option<usize>) -> PathBuf {
    let out = dir.join(format!("src-{layout}.mkv"));
    let mut args = vec![];
    let mut map = vec![];
    for c in 0..channels {
        args.extend(["-f".to_string(), "lavfi".into(), "-i".into(), format!("sine=f={}:d=2:sample_rate={RATE}", tone(c, lfe))]);
        map.push(format!("{c}.0-{}", channel_name(layout, c)));
    }
    args.extend([
        "-filter_complex".to_string(),
        format!("{}join=inputs={channels}:channel_layout={layout}:map={}[a]", (0..channels).map(|c| format!("[{c}:a]")).collect::<String>(), map.join("|")),
        "-map".into(),
        "[a]".into(),
        "-c:a".into(),
        "flac".into(),
        out.display().to_string(),
    ]);
    run_fixture(&args);
    out
}

/// The name of channel `c` of a layout, in ffmpeg's order.
fn channel_name(layout: &str, c: usize) -> &'static str {
    let names: &[&str] = match layout {
        "3.0" => &["FL", "FR", "FC"],
        "quad" => &["FL", "FR", "BL", "BR"],
        "5.0" => &["FL", "FR", "FC", "BL", "BR"],
        "5.0(side)" => &["FL", "FR", "FC", "SL", "SR"],
        "5.1" => &["FL", "FR", "FC", "LFE", "BL", "BR"],
        "5.1(side)" => &["FL", "FR", "FC", "LFE", "SL", "SR"],
        "6.1" => &["FL", "FR", "FC", "LFE", "BC", "SL", "SR"],
        "7.1" => &["FL", "FR", "FC", "LFE", "BL", "BR", "SL", "SR"],
        _ => unreachable!("{layout}"),
    };
    names[c]
}

/// The decoded output, interleaved, decoded by the fixture ffmpeg.
fn decode(file: &Path, dir: &Path) -> Vec<f32> {
    let raw = dir.join(format!("{}.f32", file.file_stem().unwrap().to_string_lossy()));
    run_fixture(&[
        "-i".into(),
        file.display().to_string(),
        "-map".into(),
        "0:a:0".into(),
        "-f".into(),
        "f32le".into(),
        "-c:a".into(),
        "pcm_f32le".into(),
        raw.display().to_string(),
    ]);
    std::fs::read(&raw).unwrap().chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect()
}

/// Each channel's strongest tone among the ones the sources use, measured
/// over 100 ms from 100 ms in (past the encoder's warm-up).
fn tones(pcm: &[f32], channels: usize) -> Vec<usize> {
    let candidates: Vec<usize> = std::iter::once(60).chain((0..8).map(|c| 200 + 150 * c)).collect();
    (0..channels)
        .map(|c| {
            let x: Vec<f64> = pcm.iter().skip(c).step_by(channels).skip(RATE / 10).take(RATE / 10).map(|v| *v as f64).collect();
            let power = |f: usize| {
                let w = 2.0 * std::f64::consts::PI * f as f64 / RATE as f64;
                let (re, im) = x.iter().enumerate().fold((0.0, 0.0), |(re, im), (i, v)| (re + v * (w * i as f64).cos(), im + v * (w * i as f64).sin()));
                re.hypot(im) / x.len() as f64
            };
            let (f, p) = candidates.iter().map(|f| (*f, power(*f))).fold((0, 0.0), |a, b| if b.1 > a.1 { b } else { a });
            assert!(p > 0.05, "channel {c}: no tone (strongest {f} Hz at {p:.3})");
            f
        })
        .collect()
}

fn opus_pass(channels: u8) -> PassSpec {
    PassSpec {
        threads: None,
        source: Some(Source { format: SourceFormat::Matroska, seek_cs: 0, probe: None, video_codec: None }),
        disc_read: None,
        title_read: None,
        range_read: None,
        stills: None,
        preview_clip: None,
        menu_text: None,
        video: None,
        tracks: vec![SideTrack::Opus {
            stream: 0,
            stream_id: None,
            channels,
            bits_per_second: 48_000 * channels as u32,
            resume: None,
            trim_samples: None,
            preroll_packets: 0,
            title: Title::Keep,
            default: DefaultFlag::Keep,
        }],
        attachments: false,
        covers: false,
        kind: Default::default(),
        audio_arguments: Vec::new(),
        length_us: None,
        compare: None,
    }
}

/// From a source already in the count's Vorbis layout (or its side
/// variant), every channel lands where it was: the decoded output carries
/// the source's tones in the same order.
#[test]
#[cfg_attr(
    not(all(fixture_has = "flac", fixture_has = "pcm_f32le", under_test_has = "libopus")),
    ignore = "needs the fixture ffmpeg's flac and pcm_f32le encoders and libopus in the ffmpeg under test"
)]
fn every_opus_count_keeps_each_channel_in_place() {
    require(&["flac", "pcm_f32le"], &["libopus"]);
    let dir = temp("opus-layout");
    let cases: &[(&str, u8, Option<usize>)] = &[
        ("3.0", 3, None),
        ("quad", 4, None),
        ("5.0", 5, None),
        ("5.0(side)", 5, None),
        ("5.1", 6, Some(3)),
        ("5.1(side)", 6, Some(3)),
        ("6.1", 7, Some(3)),
        ("7.1", 8, Some(3)),
    ];
    let mut wrong = vec![];
    for (layout, n, lfe) in cases {
        let n = *n as usize;
        let src = source(&dir, layout, n, *lfe);
        let want: Vec<usize> = (0..n).map(|c| tone(c, *lfe)).collect();
        assert_eq!(tones(&decode(&src, &dir), n), want, "{layout}: the source itself");
        let out = dir.join(format!("{layout}-{n}"));
        std::fs::create_dir_all(&out).unwrap();
        let side = out.join("side.mkv");
        run_under_test(&localize(translated(&opus_pass(n as u8)), &src, &out, &side));
        let got = tones(&decode(&side, &out), n);
        if got != want {
            wrong.push(format!("{layout} -> {n}: {got:?}, want {want:?}"));
        }
    }
    assert!(wrong.is_empty(), "channels out of place:\n{}", wrong.join("\n"));
}
