//! What a translated pass writes, run by the ffmpeg under test and read
//! back with mediaprobe: the encoded video's bit depth and chroma layout at
//! each output depth. Sources are made by the fixture ffmpeg from the
//! `testsrc2` filter (no input device) and encoded with libx265.

use std::path::{Path, PathBuf};

use scryer_transcode_command::{BitDepth, Colour, Decode, PassSpec, Preset, Source, SourceFormat, Transfer, VideoEncode, VideoEncoder};
use scryer_transcode_testcore::fixture::{local_argv, quality, require, run_fixture, run_under_test, temp};

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

/// One second of `testsrc2` in `pix_fmt`, encoded with libx265 into
/// Matroska.
fn source(dir: &Path, name: &str, pix_fmt: &str) -> PathBuf {
    let out = dir.join(format!("{name}.mkv"));
    run_fixture(
        &[
            s(&["-filter_complex"]),
            vec![format!("testsrc2=size=320x180:rate=25:duration=1,format={pix_fmt}")],
            s(&["-c:v", "libx265", "-preset", "ultrafast", "-x265-params", "log-level=error", "-g", "25"]),
            vec![out.display().to_string()],
        ]
        .concat(),
    );
    out
}

fn spec(encoder: VideoEncoder, decode: Decode, bit_depth: BitDepth) -> PassSpec {
    let q = quality(encoder);
    let preset = match encoder {
        VideoEncoder::Aom => Some(Preset::Aom { cpu_used: 6 }),
        _ => q.preset,
    };
    PassSpec {
        threads: None,
        source: Some(Source { format: SourceFormat::Matroska, seek_cs: 0, probe: None, video_codec: None }),
        disc_read: None,
        title_read: None,
        range_read: None,
        stills: None,
        preview_clip: None,
        menu_text: None,
        video: Some(VideoEncode {
            encoder,
            stream: None,
            stream_id: None,
            decode,
            rate: q.rate,
            cap: None,
            preset,
            tune: None,
            film_grain: None,
            tuning: None,
            key_interval: None,
            // 8 bits is made only of a picture the pass states is SDR.
            colour: (bit_depth == BitDepth::Eight).then_some(Colour { transfer: Some(Transfer::Bt709), ..Colour::default() }),
            hdr: None,
            bit_depth,
            trim_us: None,
            key_frames_us: vec![],
            cuts_us: vec![],
            first_segment: 0,
            cut_every_us: None,
            crop_even: false,
            scale: None,
            tonemap: None,
            dolby_vision_dual_layer: false,
            fields: None,
            dolby_vision: false,
            expert: None,
        }),
        tracks: vec![],
        attachments: false,
        covers: false,
        kind: Default::default(),
        audio_arguments: Vec::new(),
        length_us: None,
        compare: None,
    }
}

/// The bit depth, chroma subsampling and pixel format mediaprobe reads from
/// the one video segment the pass wrote.
fn encoded(src: &Path, encoder: VideoEncoder, decode: Decode, bit_depth: BitDepth) -> (Option<i32>, Option<&'static str>, Option<String>) {
    let dir = temp("depth");
    let spec = spec(encoder, decode, bit_depth);
    run_under_test(&local_argv(&spec, src, &dir, &dir.join("side.mkv")));
    let seg = dir.join("v0000.mkv");
    let d = mediaprobe::probe(&seg).unwrap_or_else(|e| panic!("mediaprobe {}: {e}", seg.display()));
    let v = d.streams.iter().find(|s| s.kind == mediaprobe::StreamKind::Video).expect("a video stream");
    let m = &v.metadata;
    let out = (m.bit_depth, m.chroma_subsampling.map(|c| c.as_str()), m.pixel_format.clone());
    let _ = std::fs::remove_dir_all(&dir);
    out
}

fn picture(src: &Path) -> (Option<i32>, Option<&'static str>) {
    let d = mediaprobe::probe(src).unwrap();
    let m = &d.streams[0].metadata;
    (m.bit_depth, m.chroma_subsampling.map(|c| c.as_str()))
}

const SOFTWARE: [(VideoEncoder, &str); 3] = [(VideoEncoder::X265, "libx265"), (VideoEncoder::SvtAv1, "libsvtav1"), (VideoEncoder::Aom, "libaom-av1")];

/// An 8-bit source comes out 10-bit at `Ten` and stays 8-bit at `Source`,
/// from each software encoder.
#[test]
#[cfg_attr(
    not(all(fixture_has = "libx265", under_test_has = "libx265", under_test_has = "libsvtav1", under_test_has = "libaom-av1")),
    ignore = "needs libx265 in the fixture ffmpeg and libx265, libsvtav1 and libaom-av1 in the ffmpeg under test"
)]
fn software_encoders_make_ten_bits_of_an_eight_bit_source() {
    require(&["libx265"], &["libx265", "libsvtav1", "libaom-av1"]);
    let dir = temp("depth-src");
    let src = source(&dir, "eight", "yuv420p");
    assert_eq!(picture(&src), (Some(8), Some("4:2:0")));
    for (e, name) in SOFTWARE {
        let (depth, chroma, fmt) = encoded(&src, e, Decode::Software, BitDepth::Ten);
        assert_eq!((depth, chroma), (Some(10), Some("4:2:0")), "{name} at ten bits ({fmt:?})");
        let (depth, chroma, fmt) = encoded(&src, e, Decode::Software, BitDepth::Source);
        assert_eq!((depth, chroma), (Some(8), Some("4:2:0")), "{name} at the source's depth ({fmt:?})");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A 10-bit SDR source comes out 8-bit at `Eight` from each software
/// encoder.
#[test]
#[cfg_attr(
    not(all(fixture_has = "libx265", under_test_has = "libx265", under_test_has = "libsvtav1", under_test_has = "libaom-av1")),
    ignore = "needs libx265 in the fixture ffmpeg and libx265, libsvtav1 and libaom-av1 in the ffmpeg under test"
)]
fn software_encoders_make_eight_bits_of_a_ten_bit_source() {
    require(&["libx265"], &["libx265", "libsvtav1", "libaom-av1"]);
    let dir = temp("depth-src");
    let src = source(&dir, "ten", "yuv420p10le");
    assert_eq!(picture(&src), (Some(10), Some("4:2:0")));
    for (e, name) in SOFTWARE {
        let (depth, chroma, fmt) = encoded(&src, e, Decode::Software, BitDepth::Eight);
        assert_eq!((depth, chroma), (Some(8), Some("4:2:0")), "{name} at eight bits ({fmt:?})");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A 4:2:2 source comes out 4:2:0 from each software encoder, at ten bits
/// and at the source's depth.
#[test]
#[cfg_attr(
    not(all(fixture_has = "libx265", under_test_has = "libx265", under_test_has = "libsvtav1", under_test_has = "libaom-av1")),
    ignore = "needs libx265 in the fixture ffmpeg and libx265, libsvtav1 and libaom-av1 in the ffmpeg under test"
)]
fn software_encoders_make_four_two_zero_of_a_four_two_two_source() {
    require(&["libx265"], &["libx265", "libsvtav1", "libaom-av1"]);
    let dir = temp("depth-src");
    let src = source(&dir, "422", "yuv422p");
    assert_eq!(picture(&src), (Some(8), Some("4:2:2")));
    for (e, name) in SOFTWARE {
        let (depth, chroma, fmt) = encoded(&src, e, Decode::Software, BitDepth::Ten);
        assert_eq!((depth, chroma), (Some(10), Some("4:2:0")), "{name} at ten bits ({fmt:?})");
        let (depth, chroma, fmt) = encoded(&src, e, Decode::Software, BitDepth::Source);
        assert_eq!((depth, chroma), (Some(8), Some("4:2:0")), "{name} at the source's depth ({fmt:?})");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// VideoToolbox makes 10 bits of an 8-bit source decoding in software and
/// decoding in VideoToolbox (whose frames are handed over in memory,
/// converted and taken back by the encoder).
#[test]
#[cfg_attr(
    not(all(fixture_has = "libx265", under_test_has = "hevc_videotoolbox")),
    ignore = "needs libx265 in the fixture ffmpeg and hevc_videotoolbox in the ffmpeg under test"
)]
fn videotoolbox_makes_ten_bits_of_an_eight_bit_source() {
    require(&["libx265"], &["hevc_videotoolbox"]);
    let dir = temp("depth-src");
    let src = source(&dir, "eight", "yuv420p");
    for decode in [Decode::Software, Decode::Hardware { device: None }] {
        let (depth, chroma, fmt) = encoded(&src, VideoEncoder::HevcVideotoolbox, decode.clone(), BitDepth::Ten);
        assert_eq!((depth, chroma), (Some(10), Some("4:2:0")), "{decode:?} ({fmt:?})");
        let (depth, _, fmt) = encoded(&src, VideoEncoder::HevcVideotoolbox, decode.clone(), BitDepth::Source);
        assert_eq!(depth, Some(8), "{decode:?} at the source's depth ({fmt:?})");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
