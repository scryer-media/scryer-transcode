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
use scryer_transcode_command::{PassSpec, SideTrack, Source, SourceFormat, TrialEnd, TrialSpec};
use scryer_transcode_link::api::UNIT;
use scryer_transcode_link::crc64;
use scryer_transcode_link::exit;
use scryer_transcode_link::messages::{Notice, PassEnd, PassReport, PrefetchUnit, Push};
use scryer_transcode_testcore::fixture::temp;
use scryer_transcode_testcore::server::{Event, TestCore};
use scryer_transcode_worker::state::JobLedger;
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

/// A failure bound only; a correct run never comes near it.
const LIMIT: Duration = Duration::from_secs(180);

/// Answers the worker's probes as a Scryer build with the software
/// encoders. A pass or a trial (first argument `-nostdin`) writes its pid to
/// `pid` and sleeps while `hold` exists; then a trial (last argument
/// `trial.mkv`) ends as a passed one and a pass writes a few bytes to
/// standard output.
fn fake_ffmpeg(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let d = dir.display();
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "-nostdin" ]; then
  echo $$ > '{d}/pid.tmp' && mv '{d}/pid.tmp' '{d}/pid'
  if [ -e '{d}/hold' ]; then exec sleep 600; fi
  for last; do :; done
  if [ "$last" = "trial.mkv" ]; then
    printf 'trial' > trial.mkv
    printf 'frame=48\nout_time_us=2000000\nprogress=end\n' >&2
    exit 0
  fi
  printf 'side stream'
  exit 0
fi
case "$*" in
"-hide_banner -version") cat <<'EOF'
ffmpeg version n9.1-scryer.2-scryer Copyright (c) 2000-2026 the FFmpeg developers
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

/// The worker binary, started as its core starts it.
fn start(core: &TestCore, dir: &Path, ffmpeg: &Path) -> Child {
    start_with(core, dir, ffmpeg, &[])
}

/// [`start`], with more arguments.
fn start_with(core: &TestCore, dir: &Path, ffmpeg: &Path, more: &[&std::ffi::OsStr]) -> Child {
    Command::new(env!("CARGO_BIN_EXE_scryer-transcode-worker"))
        .args(more)
        .arg("--link-stdio")
        .args(["--core-fingerprint", &core.fingerprint()])
        .arg("--scratch")
        .arg(dir.join("scratch"))
        .arg("--ffmpeg")
        .arg(ffmpeg)
        .args(["--scratch-floor-gib", "0", "--cache-mib", "1", "--no-nice", "--no-optical", "--log-level", "warn"])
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

/// Wait for the stand-in to write its pid, and take the file away.
async fn take_pid(dir: &Path) -> String {
    let path = dir.join("pid");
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
    .expect("the stand-in ffmpeg started")
}

fn runs(pid: &str) -> bool {
    std::process::Command::new("kill").args(["-0", pid]).stderr(Stdio::null()).status().unwrap().success()
}

/// Push a job with its first unit, and a pass of it.
async fn push_job(core: &TestCore, data: &Bytes) {
    core.add_source("src-job-1", data.clone());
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

    core.wait_ready(LIMIT).await.map(|_| ()).expect("a check-in");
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
    core.wait_ready(LIMIT).await.map(|_| ()).expect("a check-in");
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
    core.wait_ready(LIMIT).await.map(|_| ()).expect("a check-in after a restart");
    close.cancel();
    served.await.unwrap();
    tokio::time::timeout(LIMIT, child.wait()).await.expect("the worker ends").unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Wait until the process `pid` is gone.
async fn gone(pid: &str) {
    tokio::time::timeout(LIMIT, async {
        while runs(pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the stand-in ffmpeg was stopped");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_trial_runs_over_the_standard_streams() {
    let dir = temp("stdio-trial");
    let ffmpeg = fake_ffmpeg(&dir);
    let core = Arc::new(TestCore::start().await.unwrap());
    let mut child = start(&core, &dir, &ffmpeg);
    let close = CancellationToken::new();
    let served = serve(core.clone(), &mut child, close.clone());

    let checkin = core.wait_ready(LIMIT).await.expect("a check-in");
    assert!(checkin.trials, "a started worker offers trials");
    let spec = TrialSpec { video_arguments: vec!["-c:v".into(), "libx265".into()], audio_arguments: vec![] };
    core.push(&Push::Trial { trial: "trial-1".into(), spec }, &[]).await.unwrap();
    let end = core
        .wait_for(LIMIT, |e| match e {
            Event::Notice(Notice::TrialEnded { trial, end }) if trial == "trial-1" => Some(end),
            _ => None,
        })
        .await
        .expect("the trial ended");
    assert_eq!(end, TrialEnd::Passed { frames: Some(48), out_time_us: Some(2_000_000) });

    close.cancel();
    served.await.unwrap();
    tokio::time::timeout(LIMIT, child.wait()).await.expect("the worker ends with its stream").unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_the_stream_mid_pass_stops_its_ffmpeg_and_the_worker() {
    let dir = temp("stdio-mid-pass");
    let ffmpeg = fake_ffmpeg(&dir);
    std::fs::write(dir.join("hold"), b"").unwrap();
    let core = Arc::new(TestCore::start().await.unwrap());
    let mut child = start(&core, &dir, &ffmpeg);
    let close = CancellationToken::new();
    let served = serve(core.clone(), &mut child, close.clone());
    core.wait_ready(LIMIT).await.map(|_| ()).expect("a check-in");
    push_job(&core, &Bytes::from_static(b"not really matroska, the stand-in never reads it")).await;
    let pid = take_pid(&dir).await;
    assert!(runs(&pid), "the pass is under way");

    close.cancel();
    served.await.unwrap();
    tokio::time::timeout(LIMIT, child.wait()).await.expect("the worker ends with its stream").unwrap();
    gone(&pid).await;
    assert!(scratch_free(&dir));
    // A stop the core asked for is no failure of the job: the pass ended
    // and is not counted against it at the next start.
    let state = dir.join("scratch").join("scryer-transcode-state");
    let mut ledger = JobLedger::load(&state).unwrap();
    assert!(ledger.attempts.is_empty(), "the pass is no longer under way");
    assert!(ledger.recover(&state, 0).unwrap().is_empty());
    assert_eq!(ledger.strikes("job-1"), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_first_key_is_kept_and_a_worker_with_another_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let dir = temp("stdio-key");
    let ffmpeg = fake_ffmpeg(&dir);
    let core = Arc::new(TestCore::start().await.unwrap());
    let mut child = start(&core, &dir, &ffmpeg);
    let close = CancellationToken::new();
    let served = serve(core.clone(), &mut child, close.clone());
    core.wait_ready(LIMIT).await.map(|_| ()).expect("a check-in");
    close.cancel();
    served.await.unwrap();
    tokio::time::timeout(LIMIT, child.wait()).await.expect("the worker ends").unwrap();
    let state = dir.join("scratch").join("scryer-transcode-state");
    assert_eq!(std::fs::metadata(&state).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(std::fs::metadata(state.join("worker.key")).unwrap().permissions().mode() & 0o777, 0o600);

    // Another state folder is another key: refused, and the worker stops.
    let other = dir.join("other-state");
    let mut child = start_with(&core, &dir, &ffmpeg, &["--state".as_ref(), other.as_os_str()]);
    let io = tokio::io::join(child.stdout.take().unwrap(), child.stdin.take().unwrap());
    let refused = tokio::time::timeout(LIMIT, core.serve_stream(io)).await.expect("the handshake ends").expect_err("another key is refused");
    assert_eq!(refused.kind(), scryer_transcode_link::ErrorKind::WorkerUnknown);
    let status = tokio::time::timeout(LIMIT, child.wait()).await.expect("the refused worker ends").unwrap();
    assert_eq!(status.code(), Some(exit::REFUSED.into()), "a refused worker says so");

    // The first key is still taken.
    let mut child = start(&core, &dir, &ffmpeg);
    let close = CancellationToken::new();
    let served = serve(core.clone(), &mut child, close.clone());
    core.wait_ready(LIMIT).await.map(|_| ()).expect("the first key checks in again");
    close.cancel();
    served.await.unwrap();
    tokio::time::timeout(LIMIT, child.wait()).await.expect("the worker ends").unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_state_folder_open_to_others_stops_the_worker_before_any_link_byte() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::AsyncReadExt;
    let dir = temp("stdio-open-state");
    let ffmpeg = fake_ffmpeg(&dir);
    let core = Arc::new(TestCore::start().await.unwrap());
    let state = dir.join("open-state");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut child = start_with(&core, &dir, &ffmpeg, &["--state".as_ref(), state.as_os_str()]);
    let mut out = Vec::new();
    let mut stdout = child.stdout.take().unwrap();
    tokio::time::timeout(LIMIT, stdout.read_to_end(&mut out)).await.expect("the worker ends").unwrap();
    assert!(out.is_empty(), "nothing but link bytes goes to standard output: {out:?}");
    let status = tokio::time::timeout(LIMIT, child.wait()).await.expect("the worker ends").unwrap();
    assert_eq!(status.code(), Some(exit::STATE_UNUSABLE.into()));
    assert!(!state.join("worker.key").exists(), "no key is written to a folder others can read");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_end_of_standard_input_alone_ends_the_worker() {
    let dir = temp("stdio-half-close");
    let ffmpeg = fake_ffmpeg(&dir);
    let core = Arc::new(TestCore::start().await.unwrap());
    let mut child = start(&core, &dir, &ffmpeg);
    // The core's end of the stream, relayed to the worker's pipes, so its
    // standard input can be closed while its standard output stays open.
    let (core_end, relay_end) = tokio::io::duplex(1 << 16);
    let (mut from_core, mut to_core) = tokio::io::split(relay_end);
    let (mut stdin, mut stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
    let half = CancellationToken::new();
    let h = half.clone();
    let to_worker = tokio::spawn(async move {
        tokio::select! {
            _ = tokio::io::copy(&mut from_core, &mut stdin) => {}
            _ = h.cancelled() => {}
        }
        drop(stdin);
    });
    let from_worker = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut stdout, &mut to_core).await;
    });
    let c = core.clone();
    let served = tokio::spawn(async move {
        let _ = c.serve_stream(core_end).await;
    });
    core.wait_ready(LIMIT).await.map(|_| ()).expect("a check-in");

    half.cancel();
    to_worker.await.unwrap();
    tokio::time::timeout(LIMIT, child.wait()).await.expect("the worker ends when its input does").unwrap();
    assert!(scratch_free(&dir));
    tokio::time::timeout(LIMIT, from_worker).await.expect("its output ends with it").unwrap();
    tokio::time::timeout(LIMIT, served).await.expect("the core's side ends").unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Start the worker with `more`, never link it, and return its exit code
/// once it ends, checking it wrote nothing to standard output.
async fn exit_code_of(core: &TestCore, dir: &Path, ffmpeg: &Path, more: &[&std::ffi::OsStr]) -> Option<i32> {
    use tokio::io::AsyncReadExt;
    let mut child = start_with(core, dir, ffmpeg, more);
    let mut out = Vec::new();
    let mut stdout = child.stdout.take().unwrap();
    tokio::time::timeout(LIMIT, stdout.read_to_end(&mut out)).await.expect("the worker ends").unwrap();
    assert!(out.is_empty(), "nothing but link bytes goes to standard output: {out:?}");
    tokio::time::timeout(LIMIT, child.wait()).await.expect("the worker ends").unwrap().code()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_start_up_failure_ends_the_worker_with_its_own_exit_code() {
    let dir = temp("stdio-exit-codes");
    let ffmpeg = fake_ffmpeg(&dir);
    let core = Arc::new(TestCore::start().await.unwrap());
    let file = dir.join("a-file");
    std::fs::write(&file, b"not a folder").unwrap();

    // A state folder that cannot be made.
    let state = file.join("state");
    assert_eq!(exit_code_of(&core, &dir, &ffmpeg, &["--state".as_ref(), state.as_os_str()]).await, Some(exit::STATE_UNUSABLE.into()));

    // A scratch folder that is a file.
    let scratch = dir.join("scratch-file");
    std::fs::write(&scratch, b"not a folder").unwrap();
    let state = dir.join("state-for-scratch");
    let mut child = Command::new(env!("CARGO_BIN_EXE_scryer-transcode-worker"))
        .args(["--link-stdio", "--core-fingerprint", &core.fingerprint(), "--no-nice", "--no-optical", "--log-level", "warn"])
        .arg("--scratch")
        .arg(&scratch)
        .arg("--state")
        .arg(&state)
        .arg("--ffmpeg")
        .arg(&ffmpeg)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let status = tokio::time::timeout(LIMIT, child.wait()).await.expect("the worker ends").unwrap();
    assert_eq!(status.code(), Some(exit::SCRATCH_UNUSABLE.into()));

    // A scratch folder another worker process holds.
    let mut first = start(&core, &dir, &ffmpeg);
    let close = CancellationToken::new();
    let served = serve(core.clone(), &mut first, close.clone());
    core.wait_ready(LIMIT).await.map(|_| ()).expect("a check-in");
    let other = dir.join("other-state");
    assert_eq!(exit_code_of(&core, &dir, &ffmpeg, &["--state".as_ref(), other.as_os_str()]).await, Some(exit::SCRATCH_LOCKED.into()));
    close.cancel();
    served.await.unwrap();
    let status = tokio::time::timeout(LIMIT, first.wait()).await.expect("the worker ends").unwrap();
    assert_eq!(status.code(), Some(0), "a worker whose stream ended ends normally");
    let _ = std::fs::remove_dir_all(&dir);
}

/// [`fake_ffmpeg`], listing NVENC too: its probe encode writes `probing`
/// and does not end until `release` exists, then fails.
fn probe_held_ffmpeg(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let d = dir.display();
    let plain = std::fs::read_to_string(fake_ffmpeg(dir)).unwrap();
    let held = format!(
        r#"case "$*" in
*hevc_nvenc*)
  : > '{d}/probing'
  while [ ! -e '{d}/release' ]; do sleep 0.05; done
  exit 1 ;;
esac
"#
    );
    let script = plain.replacen("#!/bin/sh\n", &format!("#!/bin/sh\n{held}"), 1).replacen(
        " V....D libx265              libx265 H.265 / HEVC (codec hevc)\n",
        " V....D libx265              libx265 H.265 / HEVC (codec hevc)\n V....D hevc_nvenc           NVIDIA NVENC hevc encoder (codec hevc)\n",
        1,
    );
    assert!(script.contains("hevc_nvenc           NVIDIA"), "the listing names NVENC");
    let p = dir.join("ffmpeg-held");
    std::fs::write(&p, script).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

/// A worker whose probes take long links at once: its first check-in says
/// it is still probing and offers nothing, a pass pushed then is refused,
/// and once the probes end it checks in with what they found and runs a
/// pass. A worker that probed before its hello never linked here, since
/// the core waits a bounded time for the hello.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_says_hello_before_its_probes_end_and_takes_no_pass_until_they_do() {
    use scryer_transcode_link::checkin::ProblemCode;
    let dir = temp("stdio-probing");
    let ffmpeg = probe_held_ffmpeg(&dir);
    let core = Arc::new(TestCore::start().await.unwrap());
    let mut child = start(&core, &dir, &ffmpeg);
    let close = CancellationToken::new();
    let served = serve(core.clone(), &mut child, close.clone());

    let first = core.wait_for(LIMIT, |e| if let Event::CheckIn(c) = e { Some(c) } else { None }).await.expect("a check-in while the probes are held");
    assert!(!dir.join("release").exists());
    let codes: Vec<ProblemCode> = first.status.health.iter().map(|p| p.code.clone()).collect();
    assert_eq!(codes, [ProblemCode::Probing], "probing, and nothing judged from probes not yet run");
    assert!(!first.ffmpeg.found, "no ffmpeg facts before the probes");
    assert_eq!(first.status.probes_age_s, None);

    let data = Bytes::from_static(b"not really matroska, the stand-in never reads it");
    push_job(&core, &data).await;
    let refused: Box<PassReport> = core
        .wait_for(LIMIT, |e| match e {
            Event::Report { job, report, .. } if job == "job-1" => Some(report),
            _ => None,
        })
        .await
        .expect("the pass is answered");
    assert_eq!(refused.end, PassEnd::PassRefused, "{}", refused.detail);
    assert!(refused.problems.iter().any(|p| p.code == ProblemCode::Probing), "{:?}", refused.problems);

    std::fs::write(dir.join("release"), b"").unwrap();
    let ready = core.wait_ready(LIMIT).await.expect("a check-in once the probes end");
    assert!(ready.rev > first.rev);
    assert!(ready.ffmpeg.found);
    assert!(ready.status.health.iter().all(|p| p.code != ProblemCode::Probing));
    assert!(ready.status.probes_age_s.is_some());

    core.push(
        &Push::Pass {
            menu_language: None,
            early_previews: false,
            title: None,
            job: "job-1".into(),
            run: 1,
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

    close.cancel();
    served.await.unwrap();
    let status = tokio::time::timeout(LIMIT, child.wait()).await.expect("the worker ends with its stream").unwrap();
    assert!(status.success(), "{status:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
