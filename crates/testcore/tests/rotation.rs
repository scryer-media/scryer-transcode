//! A source whose display matrix turns it a quarter turn: the pass keeps
//! the stored picture and carries the turn to its segments, the same as a
//! hardware decode does, instead of turning the pixels in software.

use std::path::Path;

use scryer_transcode_command::{BitDepth, Decode, FfmpegRelease, PassSpec, Source, SourceFormat, VideoEncode, VideoEncoder};
use scryer_transcode_testcore::fixture::{ffmpeg_release, local_argv, quality, require, run_fixture, run_under_test, temp};
use scryer_transcode_testcore::mkv::{Mkv, VIDEO};

const W: u64 = 96;
const H: u64 = 48;

/// The first release whose encode keeps the display matrix under
/// `-noautorotate`. 8.1 drops it from every encoded stream; Scryer's join
/// writes the planned turn back, so a pass on 8.1 is still correct.
const KEEPS_THE_TURN: FfmpegRelease = FfmpegRelease { major: 9, minor: 0 };

fn spec() -> PassSpec {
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

/// The stored size and the pose of the segment's video track.
fn shape(dir: &Path) -> (Option<u64>, Option<u64>, Option<f64>) {
    let m = Mkv::read(&dir.join("v0000.mkv")).unwrap();
    let v = m.tracks.iter().find(|t| t.kind == VIDEO).unwrap();
    (v.width, v.height, v.pose_yaw.or(v.pose_roll).map(|d| d.abs()))
}

#[test]
#[cfg_attr(not(all(fixture_has = "ffv1", under_test_has = "libx265")), ignore = "needs the fixture ffmpeg's ffv1 encoder and libx265 in the ffmpeg under test")]
fn a_turned_source_keeps_its_stored_picture_and_its_turn() {
    require(&["ffv1"], &["libx265"]);
    let dir = temp("rotation");
    let plain = dir.join("plain.mkv");
    let src = dir.join("turned.mov");
    run_fixture(&["-f", "lavfi", "-i", &format!("testsrc=size={W}x{H}:rate=25:duration=1"), "-c:v", "ffv1", &plain.display().to_string()].map(String::from));
    run_fixture(&["-display_rotation", "90", "-i", &plain.display().to_string(), "-c", "copy", &src.display().to_string()].map(String::from));

    let out = dir.join("pass");
    std::fs::create_dir_all(&out).unwrap();
    let argv = local_argv(&spec(), &src, &out, &out.join("side.mkv"));
    assert_eq!(argv.iter().filter(|a| *a == "-noautorotate").count(), 1, "{argv:?}");
    run_under_test(&argv);
    // A build without a release is one a worker refuses, so it says nothing
    // here either.
    let release = ffmpeg_release().expect("the ffmpeg under test states its release");
    let turn = (release >= KEEPS_THE_TURN).then_some(90.0);
    assert_eq!(shape(&out), (Some(W), Some(H), turn), "ffmpeg {release}");

    // Without it ffmpeg turns the pixels and drops the turn: the source is
    // the case. The fixture ffmpeg shows it, losslessly: a pass never runs
    // without -noautorotate, so the ffmpeg under test is not asked to.
    let turned = dir.join("autorotate");
    std::fs::create_dir_all(&turned).unwrap();
    run_fixture(&["-i", &src.display().to_string(), "-map", "0:V:0", "-c:v", "ffv1", &turned.join("v0000.mkv").display().to_string()].map(String::from));
    assert_eq!(shape(&turned), (Some(H), Some(W), None));
    let _ = std::fs::remove_dir_all(&dir);
}
