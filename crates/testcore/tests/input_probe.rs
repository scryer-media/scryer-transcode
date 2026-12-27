//! An MPEG-TS source whose audio PID starts 25 seconds in: ffmpeg's own
//! probe ends before it, the stream has no sample rate and copying it
//! fails; a probe bound past it lets the copy through.

use scryer_transcode_command::{PassSpec, Probe, SideTrack, Source, SourceFormat};
use scryer_transcode_testcore::fixture::{ffmpeg_under_test, local_argv, require, run_fixture, run_under_test, temp};

fn spec(probe: Option<Probe>) -> PassSpec {
    PassSpec {
        threads: None,
        source: Some(Source { format: SourceFormat::Mpegts, seek_cs: 0, probe, video_codec: None }),
        disc_read: None,
        title_read: None,
        range_read: None,
        stills: None,
        preview_clip: None,
        menu_text: None,
        video: None,
        tracks: vec![SideTrack::copy(1)],
        attachments: false,
        covers: false,
        kind: Default::default(),
        audio_arguments: Vec::new(),
        length_us: None,
        compare: None,
    }
}

#[test]
#[cfg_attr(
    not(all(fixture_has = "mpeg2video", fixture_has = "ac3", under_test_found)),
    ignore = "needs the fixture ffmpeg's mpeg2video and ac3 encoders and an ffmpeg under test"
)]
fn a_late_audio_pid_copies_only_with_a_probe_bound_past_it() {
    require(&["mpeg2video", "ac3"], &[]);
    let dir = temp("late-pid");
    let src = dir.join("late.ts");
    run_fixture(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=25:duration=40",
            "-itsoffset",
            "25",
            "-f",
            "lavfi",
            "-i",
            "sine=f=440:d=10",
            "-map",
            "0",
            "-map",
            "1",
            "-c:v",
            "mpeg2video",
            "-b:v",
            "2M",
            "-c:a",
            "ac3",
            &src.display().to_string(),
        ]
        .map(String::from),
    );

    let out = dir.join("default");
    std::fs::create_dir_all(&out).unwrap();
    let argv = local_argv(&spec(None), &src, &out, &out.join("side.mkv"));
    let run = std::process::Command::new(ffmpeg_under_test().unwrap()).args(["-hide_banner", "-nostdin", "-y", "-v", "error"]).args(&argv).output().unwrap();
    assert!(!run.status.success(), "the late PID copied without a probe bound: the source is not the case");

    let out = dir.join("probed");
    std::fs::create_dir_all(&out).unwrap();
    let side = out.join("side.mkv");
    run_under_test(&local_argv(&spec(Some(Probe { duration_us: 30_000_000, bytes: 50_000_000 })), &src, &out, &side));
    let d = mediaprobe::probe(&side).unwrap();
    assert_eq!(d.streams.len(), 1);
    assert_eq!(d.streams[0].metadata.sample_rate, Some(44_100));
    let _ = std::fs::remove_dir_all(&dir);
}
