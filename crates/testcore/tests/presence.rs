//! A DVD title's remux lists the streams its source holds before it runs,
//! through the ffmpeg under test: a stream the title declares and its bytes
//! do not hold is not listed, and the copy leaves it out by id.

use scryer_transcode_command::{
    Codecs, DefaultFlag, Filters, Input, InputVideoCodec, PassContext, PassKind, PassSpec, Probe, SideTrack, Source, SourceFormat, Title, keep_present,
    translate_presence,
};
use scryer_transcode_testcore::fixture::{decoders, ffmpeg_under_test, require, run_fixture, temp};

fn copy(id: u32) -> SideTrack {
    SideTrack::Copy { stream: 0, stream_id: Some(id), drop_before: None, subtitle: None, title: Title::Keep, default: DefaultFlag::Keep }
}

#[tokio::test]
#[cfg_attr(
    not(all(fixture_has = "mpeg2video", fixture_has = "ac3", under_test_found)),
    ignore = "needs the fixture ffmpeg's mpeg2video and ac3 encoders and an ffmpeg under test"
)]
async fn a_declared_stream_the_program_stream_lacks_is_not_carried() {
    require(&["mpeg2video", "ac3"], &[]);
    let dir = temp("presence");
    let src = dir.join("title.vob");
    let s = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    // A DVD's video object: MPEG-2 video at 0x1e0 and AC-3 at 0x80, which
    // the DVD muxer numbers so; no subpicture stream.
    run_fixture(&s(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=720x480:rate=30000/1001:duration=2",
        "-f",
        "lavfi",
        "-i",
        "sine=f=440:d=2",
        "-c:v",
        "mpeg2video",
        "-c:a",
        "ac3",
        "-f",
        "dvd",
        &src.display().to_string(),
    ]));
    let spec = PassSpec {
        threads: None,
        source: Some(Source {
            format: SourceFormat::Mpeg,
            seek_cs: 0,
            probe: Some(Probe { duration_us: 60_000_000, bytes: 16 << 20 }),
            video_codec: Some(InputVideoCodec::Mpeg2video),
        }),
        video: None,
        tracks: vec![copy(0x1e0), copy(0x80), copy(0x20)],
        attachments: false,
        covers: false,
        kind: PassKind::Remux,
        audio_arguments: Vec::new(),
        length_us: None,
        disc_read: None,
        stills: None,
        preview_clip: None,
        compare: None,
    };
    let ffmpeg = ffmpeg_under_test().unwrap();
    let listed = decoders(&ffmpeg);
    let devices = Default::default();
    let path = src.display().to_string();
    let ctx = PassContext {
        input: Input::File(&path),
        devices: &devices,
        filters: Filters::Unknown,
        decoders: Codecs::Listed(&listed),
        encoders: Codecs::Unknown,
        fork: None,
    };
    let c = translate_presence(&spec, &ctx).unwrap();
    let present = scryer_transcode_worker::probe::presence(&ffmpeg, &c.argv).await.unwrap();
    // The DVD muxer's navigation packets (0x1bf) are a stream too.
    assert!(present.contains(&0x1e0) && present.contains(&0x80) && !present.contains(&0x20), "{present:x?}");
    let (kept, carried) = keep_present(&spec, &present);
    assert_eq!(carried, [0x1e0, 0x80]);
    assert_eq!(kept.tracks, [copy(0x1e0), copy(0x80)]);
}
