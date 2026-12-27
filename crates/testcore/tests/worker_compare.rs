//! The real worker against the reference core runs a comparison: the copy,
//! then the encode of the copy, each uploaded under its own target, with a
//! stand-in ffmpeg that writes each command's arguments into the file it
//! names last. A build without the mp4 muxer is refused with a code.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use scryer_transcode_command::compare::{COMPARE_ENCODE_FILE, COMPARE_SOURCE_FILE, Compare, CompareCodec};
use scryer_transcode_command::{BitDepth, Decode, PassKind, PassSpec, Source, SourceFormat, VideoEncode, VideoEncoder, codes};
use scryer_transcode_link::api::{Target, UNIT};
use scryer_transcode_link::checkin::JobState;
use scryer_transcode_link::crc64;
use scryer_transcode_link::log::Level;
use scryer_transcode_link::messages::{PassEnd, PassReport, PrefetchUnit, Push};
use scryer_transcode_testcore::fixture::temp;
use scryer_transcode_testcore::server::{Event, TestCore};
use scryer_transcode_worker::config::WorkerConfig;
use scryer_transcode_worker::logging::Logger;
use scryer_transcode_worker::worker::Worker;

const LIMIT: Duration = Duration::from_secs(180);

/// Answers the worker's probes as a 9.1 build with libx265 and the muxers
/// `muxers`; a pass's command (its first argument is `-nostdin`) writes its
/// arguments, one per line, into the file it names last.
fn fake_ffmpeg(dir: &Path, muxers: &[&str]) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let listed: String = muxers.iter().map(|m| format!("  E  {m:<14} {m}\n")).collect();
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "-nostdin" ]; then
  for last; do :; done
  printf '%s\n' "$@" > "$last"
  exit 0
fi
case "$*" in
"-hide_banner -version") cat <<'EOF'
ffmpeg version 9.1 Copyright (c) 2000-2026 the FFmpeg developers
configuration: --enable-gpl --enable-libx265
EOF
;;
"-hide_banner -encoders") cat <<'EOF'
Encoders:
 ------
 V....D libx265              libx265 H.265 / HEVC (codec hevc)
EOF
;;
"-hide_banner -hwaccels") printf 'Hardware acceleration methods:\n\n' ;;
"-hide_banner -muxers") cat <<'EOF'
Formats:
 D.. = Demuxing supported
 .E. = Muxing supported
 ..d = Is a device
 ---
{listed}EOF
;;
*) exit 1 ;;
esac
"#
    );
    let p = dir.join("ffmpeg");
    std::fs::write(&p, script).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

fn spec() -> PassSpec {
    PassSpec {
        threads: None,
        source: Some(Source { format: SourceFormat::Matroska, seek_cs: 1000, probe: None, video_codec: None }),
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
            rate: None,
            cap: None,
            preset: None,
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
        kind: PassKind::Compare,
        audio_arguments: Vec::new(),
        length_us: Some(30_000_000),
        compare: Some(Compare { source_codec: CompareCodec::Hevc }),
    }
}

/// A worker on `ffmpeg`, given the job and the comparison pass; returns
/// its report and every upload, in order.
async fn compare_with(dir: &Path, ffmpeg: PathBuf) -> (Box<PassReport>, Vec<(Target, Vec<u8>)>) {
    let data = Bytes::from_static(b"not really matroska, the stand-in never reads it");
    let core = TestCore::start().await.unwrap();
    core.add_source("src-job-1", data.clone());
    let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), ffmpeg);
    cfg.enrol = Some(core.enrolment());
    cfg.core = Some(core.addr.to_string());
    cfg.scratch_floor_bytes = 0;
    cfg.cache_units = 16;
    cfg.nice = false;
    cfg.intervals.heartbeat = Duration::from_millis(200);
    let stop = tokio_util::sync::CancellationToken::new();
    let w: Arc<Worker> = Worker::new(cfg, Logger::stderr(Level::Warn), stop.clone()).await.expect("worker");
    let r = w.clone();
    let task = tokio::spawn(async move { r.run().await });

    let head = data.slice(..(UNIT as usize).min(data.len()));
    let unit = PrefetchUnit { index: 0, len: head.len() as u32, crc: crc64(&head) };
    let push = Push::Job {
        title: None,
        kept: None,
        resource: None,
        drive: None,
        job: "job-1".into(),
        handle: "src-job-1".into(),
        size: data.len() as u64,
        prefetch: vec![unit],
        slice_units: Some(4),
    };
    core.push(&push, &head).await.unwrap();
    core.push(
        &Push::Pass {
            menu_language: None,
            early_previews: false,
            title: None,
            job: "job-1".into(),
            run: 0,
            spec: Box::new(spec()),
            keep_from: None,
            mapped: None,
            resume: None,
        },
        &[],
    )
    .await
    .unwrap();
    let mut uploads = Vec::new();
    let report = core
        .wait_for(LIMIT, |e| match e {
            Event::Uploaded { job, target, data } if job == "job-1" => {
                uploads.push((target, data));
                None
            }
            Event::Report { job, report, .. } if job == "job-1" => Some(report),
            Event::Parked { report, .. } => panic!("a job was parked: {report:?}"),
            _ => None,
        })
        .await
        .expect("a report");
    // A done pass frees the worker; a refused one leaves the job held
    // until the core cancels it.
    if report.end == PassEnd::PassDone {
        core.wait_for(LIMIT, |e| match e {
            Event::Heartbeat(h) if h.status.job == JobState::Idle => Some(()),
            _ => None,
        })
        .await
        .expect("an idle heartbeat");
    }
    stop.cancel();
    let _ = tokio::time::timeout(LIMIT, task).await.expect("the worker stops");
    drop(w);
    (report, uploads)
}

fn lines(data: &[u8]) -> Vec<String> {
    String::from_utf8(data.to_vec()).unwrap().lines().map(String::from).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_comparison_uploads_the_copy_then_the_encode_of_the_copy() {
    let dir = temp("compare");
    let ffmpeg = fake_ffmpeg(&dir, &["matroska", "mp4", "segment"]);
    let (report, uploads) = compare_with(&dir, ffmpeg).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    let targets: Vec<Target> = uploads.iter().map(|(t, _)| *t).collect();
    assert_eq!(targets, vec![Target::CompareSource { run: 0 }, Target::CompareEncode { run: 0 }]);

    let copy = lines(&uploads[0].1);
    let input = copy.iter().position(|a| a == "-i").expect("an input") + 1;
    assert!(copy[input].starts_with("http://127.0.0.1:"), "the copy reads the source over the loopback: {}", copy[input]);
    assert!(copy.windows(2).any(|w| w == ["-c:v", "copy"]), "{copy:?}");
    assert!(copy.windows(2).any(|w| w == ["-ss", "10.00"]), "{copy:?}");
    assert_eq!(copy.last().map(String::as_str), Some(COMPARE_SOURCE_FILE));

    let encode = lines(&uploads[1].1);
    let input = encode.iter().position(|a| a == "-i").expect("an input") + 1;
    // The encode reads the copy in the run's folder, not the source.
    assert!(encode[input].starts_with("file:") && encode[input].ends_with(&format!("/{COMPARE_SOURCE_FILE}")), "{}", encode[input]);
    assert!(encode.iter().any(|a| a == "libx265"), "{encode:?}");
    assert!(!encode.iter().any(|a| a == "-ss"), "{encode:?}");
    assert_eq!(encode.last().map(String::as_str), Some(COMPARE_ENCODE_FILE));
    // What ran last is shown without a path or the loopback.
    let ran = report.ran.as_ref().expect("what ran");
    assert!(!ran.argv.iter().any(|a| a.contains("127.0.0.1") || a.contains(dir.to_str().unwrap())), "{:?}", ran.argv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_comparison_is_refused_on_a_build_without_the_mp4_muxer() {
    let dir = temp("compare-no-mp4");
    let ffmpeg = fake_ffmpeg(&dir, &["matroska", "segment"]);
    let (report, uploads) = compare_with(&dir, ffmpeg).await;
    assert_eq!(report.end, PassEnd::PassRefused, "{}", report.detail);
    assert_eq!(report.guard.as_deref(), Some(codes::MUXER));
    assert!(uploads.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}
