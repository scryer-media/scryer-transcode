//! Side tracks named by container id, converted to SRT, renamed and
//! flagged, run through the ffmpeg under test.
//!
//! The MP4 source carries a timecode track between the video and the audio
//! tracks. ffmpeg lists it as a data stream; mediaprobe leaves it out. So
//! the second audio track is ffmpeg's stream 3 but mediaprobe's third
//! stream: a position taken from mediaprobe reaches the wrong track, and
//! the track's id reaches the right one.

use std::path::{Path, PathBuf};
use std::process::Command;

use mediaprobe::{Codec, StreamDetail, StreamKind};
use scryer_transcode_command::{
    Codecs, DefaultFlag, PassSpec, SRT_ENCODER, SideTrack, Source, SourceFormat, Subtitle, SubtitleAction, SubtitleCodec, Title, codes,
};
use scryer_transcode_testcore::fixture::{decoders, encoders, ffmpeg_under_test, localize, require, run_fixture, run_under_test, temp, translated_with};

fn s(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

/// Video, a timecode track, stereo audio, mono audio and a mov_text
/// subtitle, in that order.
fn mp4_source(dir: &Path) -> PathBuf {
    let srt = dir.join("s.srt");
    std::fs::write(&srt, "1\n00:00:00,200 --> 00:00:01,000\nSynthetic one\n\n2\n00:00:01,200 --> 00:00:01,800\nSynthetic two\n").unwrap();
    let tc = dir.join("tc.mov");
    let tc_s = tc.display().to_string();
    run_fixture(&s(&["-f", "lavfi", "-i", "testsrc=size=64x48:rate=25:duration=2", "-c:v", "mpeg4", "-timecode", "01:00:00:00", &tc_s]));
    let src = dir.join("src.mov");
    run_fixture(&s(&[
        "-i",
        &tc_s,
        "-f",
        "lavfi",
        "-i",
        "sine=f=440:d=2,aformat=channel_layouts=stereo",
        "-f",
        "lavfi",
        "-i",
        "sine=f=660:d=2",
        "-i",
        &srt.display().to_string(),
        "-map",
        "0:v",
        "-map",
        "0:d",
        "-map",
        "1:a",
        "-map",
        "2:a",
        "-map",
        "3:s",
        "-c:v",
        "copy",
        "-c:d",
        "copy",
        "-c:a",
        "aac",
        "-c:s",
        "mov_text",
        &src.display().to_string(),
    ]));
    src
}

fn probe(file: &Path) -> Vec<StreamDetail> {
    mediaprobe::probe(file).unwrap_or_else(|e| panic!("mediaprobe {}: {e}", file.display())).streams
}

fn id(s: &StreamDetail) -> u32 {
    s.metadata.id.as_deref().and_then(|i| i.parse().ok()).unwrap_or_else(|| panic!("no numeric id: {s:?}"))
}

/// Runs a side-only pass and returns what its side output holds.
fn run_side(spec: &PassSpec, src: &Path, dir: &Path, name: &str, decoders: Codecs, encoders: Codecs) -> Vec<StreamDetail> {
    let out = dir.join(name);
    std::fs::create_dir_all(&out).unwrap();
    let side = out.join("side.mkv");
    let c = translated_with(spec, decoders, encoders).unwrap_or_else(|r| panic!("{name}: refused {r:?}"));
    run_under_test(&localize(c, src, &out, &side));
    probe(&side)
}

fn side_pass(format: SourceFormat, tracks: Vec<SideTrack>) -> PassSpec {
    PassSpec { source: Source { format, seek_cs: 0, probe: None }, video: None, tracks, attachments: false }
}

#[test]
#[cfg_attr(
    not(all(fixture_has = "mpeg4", fixture_has = "aac", fixture_has = "mov_text", under_test_found)),
    ignore = "needs the fixture ffmpeg's mpeg4, aac and mov_text encoders and an ffmpeg under test"
)]
fn a_track_named_by_id_is_the_one_past_the_timecode_track() {
    require(&["mpeg4", "aac", "mov_text"], &[]);
    let dir = temp("by-id");
    let src = mp4_source(&dir);
    let streams = probe(&src);
    let audio: Vec<&StreamDetail> = streams.iter().filter(|s| s.kind == StreamKind::Audio).collect();
    assert_eq!(audio.iter().map(|a| a.channels).collect::<Vec<_>>(), [Some(2), Some(1)]);
    // mediaprobe's position of the mono track, which is not ffmpeg's.
    let mono_at = streams.iter().position(|s| s.kind == StreamKind::Audio && s.channels == Some(1)).unwrap() as u32;
    assert_eq!(mono_at, 2);

    let by_position = side_pass(SourceFormat::Mov, vec![SideTrack::copy(mono_at)]);
    let got = run_side(&by_position, &src, &dir, "position", Codecs::Unknown, Codecs::Unknown);
    assert_eq!(got.iter().map(|s| s.channels).collect::<Vec<_>>(), [Some(2)], "the position reaches the stereo track: the source is the case");

    let mut t = SideTrack::copy(mono_at);
    if let SideTrack::Copy { stream_id, .. } = &mut t {
        *stream_id = Some(id(audio[1]));
    }
    let got = run_side(&side_pass(SourceFormat::Mov, vec![t]), &src, &dir, "id", Codecs::Unknown, Codecs::Unknown);
    assert_eq!(got.iter().map(|s| (s.kind, s.channels)).collect::<Vec<_>>(), [(StreamKind::Audio, Some(1))]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// mov_text to SRT runs when the ffmpeg under test lists the mov_text
/// decoder and the subrip encoder. Without them the translator refuses it,
/// and the same command line, forced through, fails in that ffmpeg.
#[test]
#[cfg_attr(
    not(all(fixture_has = "mpeg4", fixture_has = "aac", fixture_has = "mov_text", under_test_found)),
    ignore = "needs the fixture ffmpeg's mpeg4, aac and mov_text encoders and an ffmpeg under test"
)]
fn mov_text_becomes_srt_only_where_the_build_lists_the_codecs() {
    require(&["mpeg4", "aac", "mov_text"], &[]);
    let dir = temp("to-srt");
    let src = mp4_source(&dir);
    let sub = probe(&src).into_iter().find(|s| s.kind == StreamKind::Subtitle).expect("a subtitle");
    assert_eq!(sub.codec, Some(Codec::MovText));
    let spec = side_pass(
        SourceFormat::Mov,
        vec![SideTrack::Copy {
            stream: 0,
            stream_id: Some(id(&sub)),
            drop_before: None,
            subtitle: Some(Subtitle { codec: SubtitleCodec::MovText, action: SubtitleAction::Srt }),
            title: Title::Set { text: "Synthetic SRT".into() },
            default: DefaultFlag::Off,
        }],
    );
    let bin = ffmpeg_under_test().unwrap();
    let (dec, enc) = (decoders(&bin), encoders(&bin));
    let listed = dec.iter().any(|d| d == "mov_text") && enc.iter().any(|e| e == SRT_ENCODER);
    eprintln!("{}: mov_text and subrip listed: {listed}", bin.display());
    if listed {
        let got = run_side(&spec, &src, &dir, "srt", Codecs::Listed(&dec), Codecs::Listed(&enc));
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].kind, got[0].codec.clone()), (StreamKind::Subtitle, Some(Codec::Subrip)));
        assert_eq!(got[0].name.as_deref(), Some("Synthetic SRT"));
        assert_ne!(got[0].metadata.disposition.default, Some(true));
    } else {
        let r = translated_with(&spec, Codecs::Listed(&dec), Codecs::Listed(&enc)).unwrap_err();
        assert_eq!((r.code, r.stream), (codes::SUBTITLE, Some(id(&sub))));
        let pretend = s(&["mov_text", "subrip"]);
        let c = translated_with(&spec, Codecs::Listed(&pretend), Codecs::Listed(&pretend)).unwrap();
        let out = dir.join("forced");
        std::fs::create_dir_all(&out).unwrap();
        let run =
            Command::new(&bin).args(["-hide_banner", "-nostdin", "-y", "-v", "error"]).args(localize(c, &src, &out, &out.join("side.mkv"))).output().unwrap();
        assert!(!run.status.success(), "the refused conversion ran in an ffmpeg that does not list it");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Clearing or setting a title and turning the default flag off or on
/// leaves the forced and hearing-impaired flags as the source has them.
#[test]
#[cfg_attr(not(all(fixture_has = "aac", under_test_found)), ignore = "needs the fixture ffmpeg's aac encoder and an ffmpeg under test")]
fn titles_and_default_flags_keep_the_other_flags() {
    require(&["aac"], &[]);
    let dir = temp("flags");
    let src = dir.join("flags.mkv");
    run_fixture(&s(&[
        "-f",
        "lavfi",
        "-i",
        "sine=f=440:d=1",
        "-f",
        "lavfi",
        "-i",
        "sine=f=660:d=1",
        "-map",
        "0",
        "-map",
        "1",
        "-c:a",
        "aac",
        "-metadata:s:0",
        "title=Original",
        "-disposition:0",
        "default+hearing_impaired",
        "-metadata:s:1",
        "title=Other",
        "-disposition:1",
        "forced",
        &src.display().to_string(),
    ]));
    let before = probe(&src);
    assert_eq!(before[0].metadata.disposition.hearing_impaired, Some(true));
    assert_eq!((before[1].metadata.disposition.forced, before[1].metadata.disposition.default), (Some(true), Some(false)));

    let mut cleared = SideTrack::copy(0);
    let mut named = SideTrack::copy(1);
    if let (SideTrack::Copy { title: t0, default: d0, .. }, SideTrack::Copy { title: t1, default: d1, .. }) = (&mut cleared, &mut named) {
        (*t0, *d0) = (Title::Clear, DefaultFlag::Off);
        (*t1, *d1) = (Title::Set { text: "Synthetic Stereo".into() }, DefaultFlag::On);
    }
    let got = run_side(&side_pass(SourceFormat::Matroska, vec![cleared, named]), &src, &dir, "out", Codecs::Unknown, Codecs::Unknown);
    let flags = |s: &StreamDetail| {
        (s.name.clone(), s.metadata.disposition.default == Some(true), s.metadata.disposition.forced == Some(true), s.metadata.disposition.hearing_impaired)
    };
    assert_eq!(flags(&got[0]), (None, false, false, Some(true)));
    assert_eq!(flags(&got[1]).0.as_deref(), Some("Synthetic Stereo"));
    assert_eq!((flags(&got[1]).1, flags(&got[1]).2), (true, true));
    let _ = std::fs::remove_dir_all(&dir);
}
