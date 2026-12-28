//! The real worker against the reference core, with a stand-in ffmpeg that
//! reports itself as Scryer's build and records the arguments of each pass.
//! The pass report states the command as the worker shows it and which
//! ffmpeg ran it.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use scryer_transcode_command::{PassSpec, SideTrack, Source, SourceFormat};
use scryer_transcode_link::api::UNIT;
use scryer_transcode_link::checkin::{FfmpegRelease, FfmpegSource, ForkLevel, JobState};
use scryer_transcode_link::crc64;
use scryer_transcode_link::log::Level;
use scryer_transcode_link::messages::{PassEnd, PassReport, PrefetchUnit, Push};
use scryer_transcode_testcore::fixture::temp;
use scryer_transcode_testcore::server::{Event, TestCore};
use scryer_transcode_worker::config::WorkerConfig;
use scryer_transcode_worker::logging::Logger;
use scryer_transcode_worker::worker::Worker;

const LIMIT: Duration = Duration::from_secs(180);
const VERSION: &str = "ffmpeg version n9.1-scryer.2-scryer Copyright (c) 2000-2026 the FFmpeg developers";

/// Answers the worker's probes as a Scryer build of 9.1 with the software
/// encoders, and for a pass (its first argument is `-nostdin`) writes its
/// arguments, one per line, to `args` and a few bytes to standard output.
fn fake_ffmpeg(dir: &Path, args: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "-nostdin" ]; then
  printf '%s\n' "$@" > '{args}'
  printf 'side stream'
  exit 0
fi
case "$*" in
"-hide_banner -version") cat <<'EOF'
{VERSION}
configuration: --enable-gpl --enable-libsvtav1 --enable-libx265
EOF
;;
"-hide_banner -encoders") cat <<'EOF'
Encoders:
 ------
 V....D libsvtav1            SVT-AV1(Scalable Video Technology for AV1) encoder (codec av1)
 V....D libx265              libx265 H.265 / HEVC (codec hevc)
EOF
;;
"-hide_banner -hwaccels") printf 'Hardware acceleration methods:\n\n' ;;
*) exit 1 ;;
esac
"#,
        args = args.display()
    );
    let p = dir.join("ffmpeg");
    std::fs::write(&p, script).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

fn spec() -> PassSpec {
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
        tracks: vec![SideTrack::copy(0)],
        attachments: false,
        covers: false,
        kind: Default::default(),
        audio_arguments: Vec::new(),
        length_us: None,
        compare: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pass_report_names_the_command_and_the_ffmpeg_that_ran_it() {
    let dir = temp("ran");
    let args = dir.join("args.txt");
    let ffmpeg = fake_ffmpeg(&dir, &args);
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
    let source = cfg.ffmpeg_source;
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
    let report: Box<PassReport> = core
        .wait_for(LIMIT, |e| match e {
            Event::Report { job, report, .. } if job == "job-1" => Some(report),
            Event::Parked { report, .. } => panic!("a job was parked: {report:?}"),
            _ => None,
        })
        .await
        .expect("a report");
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);

    let ran = report.ran.as_ref().expect("what ran");
    assert!(!ran.cut);
    let recorded: Vec<String> = std::fs::read_to_string(&args).unwrap().lines().map(String::from).collect();
    let input = recorded.iter().position(|a| a == "-i").expect("an input") + 1;
    assert!(recorded[input].starts_with("http://127.0.0.1:"), "ffmpeg read over the loopback: {}", recorded[input]);
    // The same command, with the source shown as a fixed name.
    let mut shown = recorded.clone();
    shown[input] = "<source>".into();
    assert_eq!(ran.argv, shown);
    assert!(!ran.argv.iter().any(|a| a.contains("127.0.0.1") || a.contains(dir.to_str().unwrap())), "{:?}", ran.argv);
    assert_eq!(ran.ffmpeg.version.as_deref(), Some(VERSION));
    assert_eq!(ran.ffmpeg.release, Some(FfmpegRelease { major: 9, minor: 1 }));
    assert_eq!(ran.ffmpeg.fork, Some(ForkLevel(2)));
    assert_eq!(ran.ffmpeg.source, source);
    assert_ne!(source, FfmpegSource::Unknown);

    core.wait_for(LIMIT, |e| match e {
        Event::Heartbeat(h) if h.status.job == JobState::Idle => Some(()),
        _ => None,
    })
    .await
    .expect("an idle heartbeat");
    stop.cancel();
    let _ = tokio::time::timeout(LIMIT, task).await.expect("the worker stops");
    drop(w);
    let _ = std::fs::remove_dir_all(&dir);
}
