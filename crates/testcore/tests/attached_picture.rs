//! A source whose first video stream is an attached picture (cover art)
//! and whose second is the real video: the pass encodes the real video.
//!
//! The fixture ffmpeg muxes only Matroska, whose demuxer always lists
//! attached pictures after the tracks, so the source is a QuickTime file
//! written here: its cover (`udta/meta/ilst/covr`) comes before the track,
//! which makes the demuxer list the picture first, and its one track is raw
//! RGB. The cover's bytes are a bare JPEG start and end marker: the pass
//! never decodes the picture, and a pass that did would fail on it.

use std::path::{Path, PathBuf};
use std::process::Command;

use scryer_transcode_command::{BitDepth, Decode, PassSpec, Source, SourceFormat, VideoEncode, VideoEncoder};
use scryer_transcode_testcore::fixture::{ffmpeg_under_test, local_argv, quality, require, run_under_test, temp};

const W: u32 = 64;
const H: u32 = 48;
const FRAMES: u32 = 10;

fn atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    v.extend_from_slice(kind);
    v.extend_from_slice(body);
    v
}

fn atoms(kind: &[u8; 4], children: &[Vec<u8>]) -> Vec<u8> {
    atom(kind, &children.concat())
}

/// A version 0 header (version and flags) and then `rest`.
fn full(flags: u32, rest: &[&[u8]]) -> Vec<u8> {
    let mut v = flags.to_be_bytes().to_vec();
    for r in rest {
        v.extend_from_slice(r);
    }
    v
}

fn be32(x: u32) -> [u8; 4] {
    x.to_be_bytes()
}

const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

fn matrix() -> Vec<u8> {
    MATRIX.iter().flat_map(|m| m.to_be_bytes()).collect()
}

/// The QuickTime file: cover first, then one raw RGB track of `FRAMES`
/// frames at 25 per second.
fn quicktime(path: &Path) {
    let frame = (W * H * 3) as usize;
    let mut pixels = Vec::with_capacity(frame * FRAMES as usize);
    for f in 0..FRAMES {
        for y in 0..H {
            for x in 0..W {
                pixels.extend_from_slice(&[(x * 4) as u8, (y * 5) as u8, (f * 20) as u8]);
            }
        }
    }
    let cover = [0xFF, 0xD8, 0xFF, 0xD9];
    // data atom: type 13 (JPEG), locale 0, the picture.
    let data = atom(b"data", &[&be32(13)[..], &be32(0), &cover].concat());
    let meta = atom(
        b"meta",
        &[be32(0).to_vec(), atom(b"hdlr", &full(0, &[&be32(0), b"mdir", b"appl", &[0; 8], &[0]])), atoms(b"ilst", &[atoms(b"covr", &[data])])].concat(),
    );
    let mvhd =
        atom(b"mvhd", &full(0, &[&be32(0), &be32(0), &be32(25), &be32(FRAMES), &be32(0x0001_0000), &[0x01, 0x00], &[0; 10], &matrix(), &[0; 24], &be32(2)]));
    let tkhd = atom(
        b"tkhd",
        &full(
            3,
            &[&be32(0), &be32(0), &be32(1), &be32(0), &be32(FRAMES), &[0; 8], &[0; 2], &[0; 2], &[0; 2], &[0; 2], &matrix(), &be32(W << 16), &be32(H << 16)],
        ),
    );
    let mdhd = atom(b"mdhd", &full(0, &[&be32(0), &be32(0), &be32(25), &be32(FRAMES), &[0x55, 0xC4], &[0; 2]]));
    let hdlr = atom(b"hdlr", &full(0, &[b"mhlr", b"vide", &[0; 12], &[0]]));
    let mut entry = vec![0u8; 6];
    entry.extend_from_slice(&1u16.to_be_bytes());
    entry.extend_from_slice(&[0; 4]); // version, revision
    entry.extend_from_slice(&[0; 12]); // vendor, temporal and spatial quality
    entry.extend_from_slice(&(W as u16).to_be_bytes());
    entry.extend_from_slice(&(H as u16).to_be_bytes());
    entry.extend_from_slice(&be32(0x0048_0000));
    entry.extend_from_slice(&be32(0x0048_0000));
    entry.extend_from_slice(&be32(0));
    entry.extend_from_slice(&1u16.to_be_bytes());
    entry.extend_from_slice(&[0; 32]); // compressor name
    entry.extend_from_slice(&24u16.to_be_bytes());
    entry.extend_from_slice(&0xFFFFu16.to_be_bytes());
    let stsd = atom(b"stsd", &full(0, &[&be32(1), &atom(b"raw ", &entry)]));
    let stts = atom(b"stts", &full(0, &[&be32(1), &be32(FRAMES), &be32(1)]));
    let stsc = atom(b"stsc", &full(0, &[&be32(1), &be32(1), &be32(FRAMES), &be32(1)]));
    let stsz = atom(b"stsz", &full(0, &[&be32(frame as u32), &be32(FRAMES)]));
    let ftyp = atom(b"ftyp", &[&b"qt  "[..], &be32(0x200), b"qt  "].concat());
    // The chunk offset is a fixed-size field, so the moov's size does not
    // depend on its value.
    let moov = |offset: u32| {
        let stco = atom(b"stco", &full(0, &[&be32(1), &be32(offset)]));
        let minf = atoms(
            b"minf",
            &[
                atom(b"vmhd", &full(1, &[&[0; 8]])),
                atoms(b"dinf", &[atom(b"dref", &full(0, &[&be32(1), &atom(b"url ", &be32(1))]))]),
                atoms(b"stbl", &[stsd.clone(), stts.clone(), stsc.clone(), stsz.clone(), stco]),
            ],
        );
        let trak = atoms(b"trak", &[tkhd.clone(), atoms(b"mdia", &[mdhd.clone(), hdlr.clone(), minf])]);
        atoms(b"moov", &[mvhd.clone(), atoms(b"udta", std::slice::from_ref(&meta)), trak])
    };
    let offset = (ftyp.len() + moov(0).len() + 8) as u32;
    let file = [ftyp, moov(offset), atom(b"mdat", &pixels)].concat();
    std::fs::write(path, file).unwrap();
}

fn spec(stream: Option<u32>) -> PassSpec {
    let q = quality(VideoEncoder::X265);
    PassSpec {
        threads: None,
        source: Some(Source { format: SourceFormat::Mov, seek_cs: 0, probe: None, video_codec: None }),
        disc_read: None,
        title_read: None,
        range_read: None,
        stills: None,
        preview_clip: None,
        menu_text: None,
        video: Some(VideoEncode {
            encoder: VideoEncoder::X265,
            stream,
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
            bit_depth: BitDepth::Ten,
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

/// The dimensions and bit depth of the one video stream of the segment.
fn segment(dir: &Path) -> (Option<i32>, Option<i32>, Option<i32>, usize) {
    let seg: PathBuf = dir.join("v0000.mkv");
    let d = mediaprobe::probe(&seg).unwrap_or_else(|e| panic!("mediaprobe {}: {e}", seg.display()));
    let videos: Vec<_> = d.streams.iter().filter(|s| s.kind == mediaprobe::StreamKind::Video).collect();
    let v = videos[0];
    (v.width, v.height, v.metadata.bit_depth, videos.len())
}

#[test]
#[cfg_attr(not(under_test_has = "libx265"), ignore = "needs libx265 in the ffmpeg under test")]
fn the_pass_encodes_the_video_and_not_the_cover_before_it() {
    require(&[], &["libx265"]);
    let dir = temp("cover");
    let src = dir.join("cover-first.mov");
    quicktime(&src);
    // mediaprobe does not read QuickTime cover art, so the order shows in
    // what ffmpeg does: index 1 is the video, and the first video stream
    // is not.

    // The video by its index, and by the first video that is not a picture.
    for (stream, map) in [(Some(1), "0:1"), (None, "0:V:0")] {
        let out = dir.join(map.replace(':', "-"));
        std::fs::create_dir_all(&out).unwrap();
        let argv = local_argv(&spec(stream), &src, &out, &out.join("side.mkv"));
        assert!(argv.windows(2).any(|w| w == ["-map", map]), "{argv:?}");
        run_under_test(&argv);
        assert_eq!(segment(&out), (Some(W as i32), Some(H as i32), Some(10), 1), "{map}");
    }

    // The source is the case it means to be: mapping the first video
    // stream, whatever it is, takes the cover and the pass fails on it.
    let out = dir.join("first-video");
    std::fs::create_dir_all(&out).unwrap();
    let argv: Vec<String> =
        local_argv(&spec(None), &src, &out, &out.join("side.mkv")).into_iter().map(|a| if a == "0:V:0" { "0:v:0".into() } else { a }).collect();
    let run = Command::new(ffmpeg_under_test().unwrap()).args(["-hide_banner", "-nostdin", "-y", "-v", "error"]).args(&argv).output().unwrap();
    let encoded_the_video = run.status.success() && segment(&out).0 == Some(W as i32);
    assert!(!encoded_the_video, "the first video stream is not the cover: {}", String::from_utf8_lossy(&run.stderr));
    let _ = std::fs::remove_dir_all(&dir);
}
