//! The real worker against the reference core, running trials of Expert
//! arguments with a stand-in ffmpeg. A trial runs in a folder of its own,
//! which is removed when it ends and nothing beside it is; a job taken while
//! a trial runs stops the trial first, so no trial runs beside a pass.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use scryer_transcode_command::{PassSpec, SideTrack, Source, SourceFormat, TrialEnd, TrialSpec};
use scryer_transcode_link::api::UNIT;
use scryer_transcode_link::crc64;
use scryer_transcode_link::log::Level;
use scryer_transcode_link::messages::{Notice, PassEnd, PrefetchUnit, Push, TRIAL_CANCELLED, TRIAL_WORKER_BUSY};
use scryer_transcode_testcore::fixture::temp;
use scryer_transcode_testcore::server::{Event, TestCore};
use scryer_transcode_worker::config::WorkerConfig;
use scryer_transcode_worker::logging::Logger;
use scryer_transcode_worker::worker::Worker;

const LIMIT: Duration = Duration::from_secs(180);
const VERSION: &str = "ffmpeg version n9.1-scryer.2-scryer Copyright (c) 2000-2026 the FFmpeg developers";

/// Answers the worker's probes as a Scryer build of 9.1. A trial (its last
/// argument is `trial.mkv`) writes its output and a file of its own choosing
/// in its folder, then its folder to `cwd` and its pid to `pid`; it sleeps
/// while `hold` exists, and otherwise ends as a passed trial. A pass writes
/// a few bytes to standard output.
fn fake_ffmpeg(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let d = dir.display();
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "-nostdin" ]; then
  for last; do :; done
  if [ "$last" = "trial.mkv" ]; then
    printf 'trial' > trial.mkv
    printf 'stats' > ffmpeg2pass-0.log
    pwd > '{d}/cwd.tmp' && mv '{d}/cwd.tmp' '{d}/cwd'
    echo $$ > '{d}/pid.tmp' && mv '{d}/pid.tmp' '{d}/pid'
    if [ -e '{d}/hold' ]; then exec sleep 600; fi
    printf 'frame=48\nout_time_us=2000000\nprogress=end\n' >&2
    exit 0
  fi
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
"#
    );
    let p = dir.join("ffmpeg");
    std::fs::write(&p, script).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

/// Wait for the stand-in to write `name` (it is moved into place whole),
/// and take it away for the next trial.
async fn take(dir: &Path, name: &str) -> String {
    let path = dir.join(name);
    tokio::time::timeout(LIMIT, async {
        loop {
            if let Ok(s) = std::fs::read_to_string(&path) {
                std::fs::remove_file(&path).unwrap();
                return s.trim().to_string();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the trial wrote {name}"))
}

fn runs(pid: &str) -> bool {
    std::process::Command::new("kill").args(["-0", pid]).stderr(std::process::Stdio::null()).status().unwrap().success()
}

async fn trial_end(core: &TestCore, id: &str) -> TrialEnd {
    core.wait_for(LIMIT, |e| match e {
        Event::Notice(Notice::TrialEnded { trial, end }) if trial == id => Some(end),
        _ => None,
    })
    .await
    .unwrap_or_else(|| panic!("{id} ended"))
}

fn trial(id: &str) -> Push {
    Push::Trial { trial: id.into(), spec: TrialSpec { video_arguments: vec!["-c:v".into(), "libx265".into()], audio_arguments: vec![] } }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_trial_removes_only_its_own_folder_and_a_job_stops_it() {
    let dir = temp("trial");
    let ffmpeg = fake_ffmpeg(&dir);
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

    // A trial that passes: its folder, with all it wrote there, is gone.
    core.push(&trial("trial-1"), &[]).await.unwrap();
    let first = PathBuf::from(take(&dir, "cwd").await);
    take(&dir, "pid").await;
    assert_eq!(trial_end(&core, "trial-1").await, TrialEnd::Passed { frames: Some(48), out_time_us: Some(2_000_000) });
    assert!(!first.exists(), "{} is left", first.display());
    let root = first.parent().unwrap().to_path_buf();
    // Beside the trial folders: kept by every trial.
    let neighbour = root.join("neighbour");
    std::fs::create_dir(&neighbour).unwrap();
    std::fs::write(neighbour.join("file"), b"kept").unwrap();
    let other = root.join("0123456789ab");
    std::fs::create_dir(&other).unwrap();
    std::fs::write(other.join("file"), b"kept").unwrap();

    // A trial that runs on is cancelled by the core: its ffmpeg is ended,
    // its folder goes, and the worker takes the next trial. A cancel for a
    // trial that does not run changes nothing.
    std::fs::write(dir.join("hold"), b"").unwrap();
    core.push(&trial("trial-c"), &[]).await.unwrap();
    let cancelled = PathBuf::from(take(&dir, "cwd").await);
    let pid = take(&dir, "pid").await;
    assert!(runs(&pid));
    core.push(&Push::CancelTrial { trial: "trial-other".into() }, &[]).await.unwrap();
    core.push(&Push::CancelTrial { trial: "trial-c".into() }, &[]).await.unwrap();
    let TrialEnd::Refused { code, .. } = trial_end(&core, "trial-c").await else { panic!("the trial was not cancelled") };
    assert_eq!(code, TRIAL_CANCELLED);
    assert!(!runs(&pid), "the cancelled trial's ffmpeg still runs");
    assert!(!cancelled.exists(), "{} is left", cancelled.display());
    assert_eq!(std::fs::read(neighbour.join("file")).unwrap(), b"kept");

    // A trial that runs on, and a job pushed meanwhile: the trial is
    // stopped and its ffmpeg ended before the job's pass runs.
    core.push(&trial("trial-2"), &[]).await.unwrap();
    let second = PathBuf::from(take(&dir, "cwd").await);
    let pid = take(&dir, "pid").await;
    assert!(runs(&pid));
    assert_eq!(second.parent(), Some(root.as_path()));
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
    let TrialEnd::Refused { code, .. } = trial_end(&core, "trial-2").await else { panic!("the trial was not stopped") };
    assert_eq!(code, TRIAL_WORKER_BUSY);
    assert!(!runs(&pid), "the trial's ffmpeg still runs");
    assert!(!second.exists(), "{} is left", second.display());
    assert_eq!(std::fs::read(neighbour.join("file")).unwrap(), b"kept");
    assert_eq!(std::fs::read(other.join("file")).unwrap(), b"kept");

    // While the job is held, a trial is refused without running.
    std::fs::remove_file(dir.join("hold")).unwrap();
    core.push(&trial("trial-3"), &[]).await.unwrap();
    let TrialEnd::Refused { code, .. } = trial_end(&core, "trial-3").await else { panic!("a trial ran beside a job") };
    assert_eq!(code, TRIAL_WORKER_BUSY);
    assert!(!dir.join("cwd").exists());

    let spec = PassSpec {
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
    };
    core.push(
        &Push::Pass {
            menu_language: None,
            early_previews: false,
            title: None,
            job: "job-1".into(),
            run: 0,
            spec: Box::new(spec),
            keep_from: None,
            mapped: None,
            resume: None,
        },
        &[],
    )
    .await
    .unwrap();
    let report = core
        .wait_for(LIMIT, |e| match e {
            Event::Report { job, report, .. } if job == "job-1" => Some(report),
            _ => None,
        })
        .await
        .expect("a report");
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);

    stop.cancel();
    let _ = tokio::time::timeout(LIMIT, task).await.expect("the worker stops");
    drop(w);
    let _ = std::fs::remove_dir_all(&dir);
}
