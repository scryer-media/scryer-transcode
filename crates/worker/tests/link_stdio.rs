//! The worker binary started by its core, as Scryer starts one over SSH:
//! `--link-stdio`, with the link on the worker's standard input and output
//! and the reference core serving that one stream. It runs a pass with a
//! stand-in ffmpeg, and it ends, freeing its scratch folder, when the core
//! closes the stream.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use scryer_transcode_command::{PassSpec, SideTrack, Source, SourceFormat};
use scryer_transcode_link::api::UNIT;
use scryer_transcode_link::crc64;
use scryer_transcode_link::messages::{PassEnd, PassReport, PrefetchUnit, Push};
use scryer_transcode_testcore::fixture::temp;
use scryer_transcode_testcore::server::{Event, TestCore};
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

/// A failure bound only; a correct run never comes near it.
const LIMIT: Duration = Duration::from_secs(180);

/// Answers the worker's probes as a Scryer build with the software
/// encoders, and for a pass (first argument `-nostdin`) writes a few bytes
/// to standard output.
fn fake_ffmpeg(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = r#"#!/bin/sh
if [ "$1" = "-nostdin" ]; then
  printf 'side stream'
  exit 0
fi
case "$*" in
"-hide_banner -version") cat <<'EOF'
ffmpeg version n9.1-scryer.2-scryer Copyright (c) 2000-2026 the FFmpeg developers
configuration: --enable-gpl --enable-libsvtav1
EOF
;;
"-hide_banner -encoders") cat <<'EOF'
Encoders:
 ------
 V....D libsvtav1            SVT-AV1(Scalable Video Technology for AV1) encoder (codec av1)
EOF
;;
"-hide_banner -hwaccels") printf 'Hardware acceleration methods:\n\n' ;;
*) exit 1 ;;
esac
"#;
    let p = dir.join("ffmpeg");
    std::fs::write(&p, script).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

/// The worker binary, started as its core starts it.
fn start(core: &TestCore, dir: &Path, ffmpeg: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_scryer-transcode-worker"))
        .arg("--link-stdio")
        .args(["--core-fingerprint", &core.fingerprint()])
        .arg("--scratch")
        .arg(dir.join("scratch"))
        .arg("--ffmpeg")
        .arg(ffmpeg)
        .args(["--scratch-floor-gib", "0", "--cache-mib", "1", "--no-nice", "--log-level", "warn"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("the worker starts")
}

/// Serve the child's standard input and output until `close` is cancelled
/// or the connection ends; the stream is dropped then, closing it.
fn serve(core: Arc<TestCore>, child: &mut Child, close: CancellationToken) -> tokio::task::JoinHandle<()> {
    let io = tokio::io::join(child.stdout.take().unwrap(), child.stdin.take().unwrap());
    tokio::spawn(async move {
        tokio::select! {
            _ = core.serve_stream(io) => {}
            _ = close.cancelled() => {}
        }
    })
}

fn spec() -> PassSpec {
    PassSpec {
        threads: None,
        source: Source { format: SourceFormat::Matroska, seek_cs: 0, probe: None },
        video: None,
        tracks: vec![SideTrack::copy(0)],
        attachments: false,
        covers: false,
        kind: Default::default(),
        audio_arguments: Vec::new(),
        length_us: None,
    }
}

/// The scratch folder's lock can be taken: no worker process holds it.
fn scratch_free(dir: &Path) -> bool {
    let lock = std::fs::OpenOptions::new().write(true).open(dir.join("scratch").join("scryer-transcode").join(".lock")).expect("the worker made its lock file");
    lock.try_lock().is_ok()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_started_worker_runs_a_pass_over_its_standard_streams() {
    let dir = temp("stdio-pass");
    let ffmpeg = fake_ffmpeg(&dir);
    let core = Arc::new(TestCore::start().await.unwrap());
    let data = Bytes::from_static(b"not really matroska, the stand-in never reads it");
    core.add_source("src-job-1", data.clone());
    let mut child = start(&core, &dir, &ffmpeg);
    let close = CancellationToken::new();
    let served = serve(core.clone(), &mut child, close.clone());

    core.wait_for(LIMIT, |e| matches!(e, Event::CheckIn(_)).then_some(())).await.expect("a check-in");
    let head = data.slice(..(UNIT as usize).min(data.len()));
    let unit = PrefetchUnit { index: 0, len: head.len() as u32, crc: crc64(&head) };
    let push = Push::Job { job: "job-1".into(), handle: "src-job-1".into(), size: data.len() as u64, prefetch: vec![unit], slice_units: Some(4) };
    core.push(&push, &head).await.unwrap();
    core.push(&Push::Pass { job: "job-1".into(), run: 0, spec: Box::new(spec()), keep_from: None, mapped: None }, &[]).await.unwrap();
    let report: Box<PassReport> = core
        .wait_for(LIMIT, |e| match e {
            Event::Report { job, report, .. } if job == "job-1" => Some(report),
            Event::Parked { report, .. } => panic!("a job was parked: {report:?}"),
            _ => None,
        })
        .await
        .expect("a report");
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);

    close.cancel();
    served.await.unwrap();
    let status = tokio::time::timeout(LIMIT, child.wait()).await.expect("the worker ends with its stream").unwrap();
    assert!(status.success(), "{status:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_the_stream_ends_the_worker_and_frees_its_scratch() {
    let dir = temp("stdio-close");
    let ffmpeg = fake_ffmpeg(&dir);
    let core = Arc::new(TestCore::start().await.unwrap());
    let mut child = start(&core, &dir, &ffmpeg);
    let close = CancellationToken::new();
    let served = serve(core.clone(), &mut child, close.clone());
    core.wait_for(LIMIT, |e| matches!(e, Event::CheckIn(_)).then_some(())).await.expect("a check-in");
    assert!(!scratch_free(&dir), "the running worker holds its scratch");

    close.cancel();
    served.await.unwrap();
    // Stopping by dropping the served stream still reports the close.
    core.wait_for(LIMIT, |e| matches!(e, Event::Closed).then_some(())).await.expect("the connection is reported closed");
    let status = tokio::time::timeout(LIMIT, child.wait()).await.expect("the worker ends with its stream").unwrap();
    assert!(status.success(), "{status:?}");
    assert!(scratch_free(&dir));

    // The same key is presented again by the next start, and taken.
    let mut child = start(&core, &dir, &ffmpeg);
    let close = CancellationToken::new();
    let served = serve(core.clone(), &mut child, close.clone());
    core.wait_for(LIMIT, |e| matches!(e, Event::CheckIn(_)).then_some(())).await.expect("a check-in after a restart");
    close.cancel();
    served.await.unwrap();
    tokio::time::timeout(LIMIT, child.wait()).await.expect("the worker ends").unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
