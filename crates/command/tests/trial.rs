//! The trial of Expert arguments: its command line, with Scryer's bounds
//! after the operator's arguments.

use scryer_transcode_command::*;

fn words(text: &str) -> Vec<String> {
    expert::split(text).unwrap()
}

fn trial(video: &str, audio: &str) -> Result<Command, Refusal> {
    let all: Vec<String> = ["format", "hwupload", "atrim"].iter().map(|f| f.to_string()).collect();
    translate_trial(
        &TrialSpec { video_arguments: words(video), audio_arguments: words(audio) },
        &Dialect::for_build(Some(FFMPEG_FLOOR), Os::Linux).unwrap(),
        Filters::Listed(&all),
        "trial-0.mkv",
    )
}

#[test]
fn a_trial_encodes_generated_pictures_and_a_tone_bounded_after_the_operators_arguments() {
    let command = trial("-c:v libsvtav1 -crf 30 -preset 8", "-c:a libopus -b:a 96k").unwrap();
    assert_eq!(
        command.argv,
        [
            "-nostdin",
            "-n",
            "-loglevel",
            "level+info",
            "-progress",
            "pipe:2",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=1280x720:rate=24:duration=2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=2",
            "-map",
            "0:v:0",
            "-c:v",
            "libsvtav1",
            "-crf",
            "30",
            "-preset",
            "8",
            "-t",
            "2.000000",
            "-frames:v",
            "48",
            "-map",
            "1:a:0",
            "-c:a",
            "libopus",
            "-b:a",
            "96k",
            "-af",
            "atrim=duration=2.000000",
            "-f",
            "matroska",
            "trial-0.mkv",
        ]
    );
    assert_eq!(command.argv, command.shown);
    let written: Vec<&str> = command.argv.iter().zip(&command.written).filter(|(_, w)| **w == Written::Whole).map(|(a, _)| a.as_str()).collect();
    assert_eq!(written, ["-c:v", "libsvtav1", "-crf", "30", "-preset", "8", "-c:a", "libopus", "-b:a", "96k"]);
    assert!(!command.stdout);
    assert_eq!(command.segment_list, None);
}

#[test]
fn a_hardware_trial_uploads_the_generated_pictures_to_the_encoders_device() {
    let command = trial("-c:v hevc_vaapi -qp 24", "").unwrap();
    let line = command.argv.join(" ");
    assert!(
        line.starts_with("-nostdin -n -loglevel level+info -progress pipe:2 -init_hw_device vaapi=tx -filter_hw_device tx -f lavfi -i testsrc2="),
        "{line}"
    );
    assert!(
        line.contains(" -map 0:v:0 -vf format=pix_fmts=nv12|p010le,hwupload -c:v hevc_vaapi -qp 24 -t 2.000000 -frames:v 48 -f matroska trial-0.mkv"),
        "{line}"
    );
    assert!(!line.contains("sine="), "{line}");
}

#[test]
fn an_audio_only_trial_encodes_the_tone_alone() {
    let line = trial("", "-c:a flac").unwrap().argv.join(" ");
    assert!(
        line.ends_with(" -f lavfi -i sine=frequency=440:sample_rate=48000:duration=2 -map 0:a:0 -c:a flac -af atrim=duration=2.000000 -f matroska trial-0.mkv"),
        "{line}"
    );
    assert!(!line.contains("testsrc2"), "{line}");
}

#[test]
fn a_trial_is_refused_as_a_pass_would_be() {
    assert_eq!(trial("", "").unwrap_err().code, codes::BOUNDS);
    assert_eq!(trial("-crf 20", "").unwrap_err().code, codes::EXPERT_ENCODER);
    assert_eq!(trial("-c:v libsvtav1 -ss 3", "").unwrap_err().code, codes::EXPERT_OPTION);
    let refused = trial("-c:v libx264rgb", "").unwrap_err();
    assert_eq!((refused.code, refused.argument.as_deref()), (codes::ENCODER, Some("libx264rgb")));
    let all = vec![];
    let refused = translate_trial(
        &TrialSpec { video_arguments: words("-c:v libsvtav1"), audio_arguments: vec![] },
        &Dialect::for_build(Some(FFMPEG_FLOOR), Os::Linux).unwrap(),
        Filters::Listed(&all),
        "../trial.mkv",
    )
    .unwrap_err();
    assert_eq!(refused.code, codes::OUTPUT);
}

#[test]
fn a_trial_end_from_a_newer_peer_decodes_as_unknown() {
    let end: TrialEnd = serde_json::from_str(r#"{"result":"exploded","why":1}"#).unwrap();
    assert_eq!(end, TrialEnd::Unknown);
    let end = TrialEnd::Passed { frames: Some(48), out_time_us: Some(2_000_000) };
    assert_eq!(serde_json::from_str::<TrialEnd>(&serde_json::to_string(&end).unwrap()).unwrap(), end);
}
