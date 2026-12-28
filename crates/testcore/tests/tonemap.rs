//! Tone mapping run by the ffmpeg under test and read back: a PQ or HLG
//! source of grey bands comes out BT.709 SDR, tagged so in the stream and
//! the container, with no HDR side data left, and each band at the level
//! the tone map's curve puts it. Sources are made by the fixture ffmpeg
//! with libx265, losslessly.

use std::path::{Path, PathBuf};
use std::process::Command;

use scryer_transcode_command::{BitDepth, Decode, PassSpec, RateControl, Scale, Source, SourceFormat, Tonemap, TonemapSource, VideoEncode, VideoEncoder};
use scryer_transcode_testcore::fixture::{fixture_ffmpeg, local_argv, quality, require, run_fixture, run_under_test, temp};

const W: u32 = 320;
const H: u32 = 180;

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

/// SMPTE ST 2084 inverse EOTF: cd/m² to signal.
fn pq_signal(nits: f64) -> f64 {
    let (m1, m2, c1, c2, c3) = (0.1593017578125, 78.84375, 0.8359375, 18.8515625, 18.6875);
    let y = (nits / 10_000.0).powf(m1);
    ((c1 + c2 * y) / (1.0 + c3 * y)).powf(m2)
}

/// ARIB STD-B67 display light for a grey of signal `e` on a 1000 cd/m²
/// display (inverse OETF, then the system gamma of 1.2), in cd/m².
fn hlg_nits(e: f64) -> f64 {
    let (a, b, c) = (0.17883277, 0.28466892, 0.55991073);
    let scene = if e <= 0.5 { e * e / 3.0 } else { (((e - c) / a).exp() + b) / 12.0 };
    1000.0 * scene.powf(1.2)
}

/// `vf_tonemap.c`'s Möbius curve with its default 0.3, on light where 1.0
/// is 100 cd/m², for a peak of `peak` in the same units.
fn mobius(x: f64, peak: f64) -> f64 {
    let j = 0.3;
    if x <= j {
        return x;
    }
    let a = -j * j * (peak - 1.0) / (j * j - 2.0 * j + peak);
    let b = (j * j - 2.0 * j * peak + peak) / (peak - 1.0);
    (b + j) * (b + j) / (b - a) * (x + a) / (x + b)
}

/// The limited-range luma a grey of `nits` is written at, at `bits`: the
/// tone map at a 1000 cd/m² peak, then the inverse of BT.1886's EOTF
/// (zimg's display-referred BT.709).
fn sdr_luma(nits: f64, bits: u32) -> f64 {
    let v = mobius(nits / 100.0, 10.0).min(1.0).powf(1.0 / 2.4);
    let scale = f64::from(1u32 << (bits - 8));
    (16.0 + 219.0 * v) * scale
}

/// A lossless 10-bit HEVC source of four vertical grey bands, at the given
/// limited-range luma codes, tagged BT.2020 with `transfer`.
fn bands(dir: &Path, name: &str, codes: [u32; 4], transfer: &str, hdr10: bool) -> PathBuf {
    let out = dir.join(format!("{name}.mkv"));
    let q = W / 4;
    let lum = format!("if(lt(X,{q}),{},if(lt(X,{}),{},if(lt(X,{}),{},{})))", codes[0], 2 * q, codes[1], 3 * q, codes[2], codes[3]);
    let mut params = format!("log-level=error:lossless=1:colorprim=bt2020:transfer={transfer}:colormatrix=bt2020nc:range=limited");
    if hdr10 {
        params.push_str(":hdr10=1:repeat-headers=1:master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,50):max-cll=1000,400");
    }
    run_fixture(
        &[
            s(&["-f", "lavfi", "-i"]),
            vec![format!("color=c=gray:s={W}x{H}:r=25:d=0.24,format=yuv420p10le,geq=lum='{lum}':cb=512:cr=512")],
            s(&["-c:v", "libx265", "-x265-params"]),
            vec![params],
            vec![out.display().to_string()],
        ]
        .concat(),
    );
    out
}

fn limited10(signal: f64) -> u32 {
    (64.0 + 876.0 * signal).round() as u32
}

/// The PQ source's bands, in cd/m².
const PQ_NITS: [f64; 4] = [1.0, 10.0, 100.0, 400.0];
/// The HLG source's bands, as signal.
const HLG_SIGNAL: [f64; 4] = [0.25, 0.5, 0.75, 0.9];

fn pq_source(dir: &Path) -> PathBuf {
    bands(dir, "pq", PQ_NITS.map(|n| limited10(pq_signal(n))), "smpte2084", true)
}

fn hlg_source(dir: &Path) -> PathBuf {
    bands(dir, "hlg", HLG_SIGNAL.map(limited10), "arib-std-b67", false)
}

fn spec(encoder: VideoEncoder, decode: Decode, bit_depth: BitDepth, scale: Option<Scale>, tonemap: Option<Tonemap>) -> PassSpec {
    let q = quality(encoder);
    let (preset, rate) = match encoder {
        VideoEncoder::H264Videotoolbox | VideoEncoder::HevcVideotoolbox => (q.preset, Some(RateControl::Quality { value: 80 })),
        _ => (q.preset, q.rate),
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
            rate,
            cap: None,
            preset,
            tune: None,
            film_grain: None,
            tuning: None,
            key_interval: None,
            colour: None,
            hdr: None,
            bit_depth,
            trim_us: None,
            key_frames_us: vec![],
            cuts_us: vec![],
            first_segment: 0,
            cut_every_us: None,
            crop_even: false,
            scale,
            tonemap,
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

/// What the pass wrote: the stream's facts and the luma at the middle of
/// each band of its first frame.
struct Written {
    codec: Option<String>,
    bit_depth: Option<i32>,
    colour: mediaprobe::ColorMetadata,
    hdr: mediaprobe::HdrCapabilities,
    luma: [f64; 4],
}

fn encode(src: &Path, spec: &PassSpec) -> Written {
    let dir = temp("tonemap");
    run_under_test(&local_argv(spec, src, &dir, &dir.join("side.mkv")));
    let seg = dir.join("v0000.mkv");
    let d = mediaprobe::probe(&seg).unwrap_or_else(|e| panic!("mediaprobe {}: {e}", seg.display()));
    let v = d.streams.iter().find(|s| s.kind == mediaprobe::StreamKind::Video).expect("a video stream");
    let (w, h) = v.picture_size();
    let (w, h) = (w.unwrap() as usize, h.unwrap() as usize);
    let ten = v.metadata.bit_depth == Some(10);
    let out = Command::new(fixture_ffmpeg().unwrap())
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(&seg)
        // The luma plane as coded: a planar 4:2:0 frame starts with it, where
        // a conversion to grey would expand it to full range.
        .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", if ten { "yuv420p10le" } else { "yuv420p" }, "-"])
        .output()
        .unwrap();
    assert!(out.status.success(), "decoding {}: {}", seg.display(), String::from_utf8_lossy(&out.stderr));
    let px = |x: usize, y: usize| {
        if ten { f64::from(u16::from_le_bytes([out.stdout[2 * (y * w + x)], out.stdout[2 * (y * w + x) + 1]])) } else { f64::from(out.stdout[y * w + x]) }
    };
    let luma = [0, 1, 2, 3].map(|i| px(w * (2 * i + 1) / 8, h / 2));
    let written = Written {
        codec: v.codec.as_ref().map(|c| c.as_str().to_string()),
        bit_depth: v.metadata.bit_depth,
        colour: v.metadata.color.clone(),
        hdr: v.metadata.hdr.clone(),
        luma,
    };
    let _ = std::fs::remove_dir_all(&dir);
    written
}

/// BT.709 limited range throughout, and no HDR signal left.
fn assert_sdr(w: &Written, what: &str) {
    let c = &w.colour;
    assert_eq!((c.primaries, c.transfer, c.matrix, c.full_range), (Some(1), Some(1), Some(1), Some(false)), "{what}: {c:?}");
    assert_eq!((&c.mastering_display, &c.content_light), (&None, &None), "{what}: HDR metadata left");
    let h = &w.hdr;
    for (flag, name) in [(h.dolby_vision, "Dolby Vision"), (h.hdr10plus, "HDR10+"), (h.hdr10, "HDR10"), (h.pq, "PQ"), (h.hlg, "HLG")] {
        assert_ne!(flag, Some(true), "{what}: {name} left");
    }
}

fn assert_levels(w: &Written, want: [f64; 4], tolerance: f64, what: &str) {
    for (i, (got, want)) in w.luma.iter().zip(want).enumerate() {
        assert!((got - want).abs() <= tolerance, "{what}: band {i} at {got}, want {want:.1} (all {:?})", w.luma);
    }
}

const SOFTWARE: [(VideoEncoder, &str, &[BitDepth]); 3] = [
    (VideoEncoder::X264, "h264", &[BitDepth::Source, BitDepth::Eight]),
    (VideoEncoder::X265, "hevc", &[BitDepth::Source, BitDepth::Ten]),
    (VideoEncoder::SvtAv1, "av1", &[BitDepth::Source, BitDepth::Ten]),
];

fn tone_maps_with_software_encoders(src: &Path, source: TonemapSource, nits: [f64; 4]) {
    for (encoder, codec, depths) in SOFTWARE {
        for &depth in depths {
            for scale in [None, Some(Scale { width: W / 2, height: H / 2 })] {
                let what = format!("{encoder:?} {depth:?} {scale:?} {source:?}");
                let w = encode(src, &spec(encoder, Decode::Software, depth, scale, Some(Tonemap { source, peak_nits: Some(1000) })));
                let bits = if depth == BitDepth::Ten { 10 } else { 8 };
                assert_eq!((w.codec.as_deref(), w.bit_depth), (Some(codec), Some(bits as i32)), "{what}");
                assert_sdr(&w, &what);
                assert_levels(&w, nits.map(|n| sdr_luma(n, bits)), 2.0 * f64::from(1u32 << (bits - 8)), &what);
            }
        }
    }
}

#[test]
#[cfg_attr(
    not(all(
        fixture_has = "libx265",
        under_test_has = "libx264",
        under_test_has = "libx265",
        under_test_has = "libsvtav1",
        under_test_filter = "zscale",
        under_test_filter = "tonemap",
        under_test_filter = "sidedata"
    )),
    ignore = "needs libx265 in the fixture ffmpeg, and libx264, libx265, libsvtav1, zscale, tonemap and sidedata in the ffmpeg under test"
)]
fn a_pq_source_comes_out_bt709_sdr_at_the_curves_levels() {
    require(&["libx265"], &["libx264", "libx265", "libsvtav1"]);
    let dir = temp("tonemap-pq");
    let src = pq_source(&dir);
    tone_maps_with_software_encoders(&src, TonemapSource::Pq, PQ_NITS);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[cfg_attr(
    not(all(
        fixture_has = "libx265",
        under_test_has = "libx264",
        under_test_has = "libx265",
        under_test_has = "libsvtav1",
        under_test_filter = "zscale",
        under_test_filter = "tonemap",
        under_test_filter = "sidedata"
    )),
    ignore = "needs libx265 in the fixture ffmpeg, and libx264, libx265, libsvtav1, zscale, tonemap and sidedata in the ffmpeg under test"
)]
fn an_hlg_source_comes_out_bt709_sdr_at_the_curves_levels() {
    require(&["libx265"], &["libx264", "libx265", "libsvtav1"]);
    let dir = temp("tonemap-hlg");
    let src = hlg_source(&dir);
    tone_maps_with_software_encoders(&src, TonemapSource::Hlg, HLG_SIGNAL.map(hlg_nits));
    let _ = std::fs::remove_dir_all(&dir);
}

/// VideoToolbox, decoding in VideoToolbox and in software: H.264 makes 8
/// bits of a 10-bit SDR source, and both encoders take tone-mapped frames
/// from memory, HEVC at 10 bits too.
#[test]
#[cfg_attr(
    not(all(
        fixture_has = "libx265",
        under_test_has = "h264_videotoolbox",
        under_test_has = "hevc_videotoolbox",
        under_test_filter = "zscale",
        under_test_filter = "tonemap",
        under_test_filter = "sidedata"
    )),
    ignore = "needs libx265 in the fixture ffmpeg, and h264_videotoolbox, hevc_videotoolbox, zscale, tonemap and sidedata in the ffmpeg under test"
)]
fn videotoolbox_encodes_h264_and_tone_maps() {
    require(&["libx265"], &["h264_videotoolbox", "hevc_videotoolbox"]);
    let dir = temp("tonemap-vt");
    let sdr = bands(&dir, "sdr10", [200, 400, 600, 800], "bt709", false);
    let pq = pq_source(&dir);
    for decode in [Decode::Software, Decode::Hardware { device: None }] {
        let w = encode(&sdr, &spec(VideoEncoder::H264Videotoolbox, decode.clone(), BitDepth::Source, None, None));
        assert_eq!((w.codec.as_deref(), w.bit_depth), (Some("h264"), Some(8)), "10-bit SDR to H.264, {decode:?}");
        // The bands keep their level, in 8-bit codes.
        assert_levels(&w, [200.0, 400.0, 600.0, 800.0].map(|c| c / 4.0), 3.0, &format!("10-bit SDR to H.264, {decode:?}"));
        let mapped = Some(Tonemap { source: TonemapSource::Pq, peak_nits: Some(1000) });
        for (encoder, codec, depth, bits) in [
            (VideoEncoder::H264Videotoolbox, "h264", BitDepth::Source, 8),
            (VideoEncoder::HevcVideotoolbox, "hevc", BitDepth::Source, 8),
            (VideoEncoder::HevcVideotoolbox, "hevc", BitDepth::Ten, 10),
        ] {
            let what = format!("{encoder:?} {depth:?} {decode:?}");
            let w = encode(&pq, &spec(encoder, decode.clone(), depth, None, mapped));
            assert_eq!((w.codec.as_deref(), w.bit_depth), (Some(codec), Some(bits as i32)), "{what}");
            assert_sdr(&w, &what);
            assert_levels(&w, PQ_NITS.map(|n| sdr_luma(n, bits)), 3.0 * f64::from(1u32 << (bits - 8)), &what);
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
