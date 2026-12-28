//! The real worker against the reference core runs passes that measure
//! their source's fields.
//!
//! With the ffmpeg under test, one synthetic source per class goes through
//! the worker: the report carries the class, the command that ran carries
//! its treatment, and the encode has the frames the treatment makes.
//!
//! With a stand-in ffmpeg whose field reads never end, a cancel, the
//! worker's shutdown and the scan's bound each end the pass, and no read's
//! process outlives it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use scryer_transcode_command::field_scan::{FieldClass, FilmRateOutcome, KeptTimes};
use scryer_transcode_command::{BitDepth, Decode, Fields, PassSpec, Source, SourceFormat, VideoEncode, VideoEncoder};
use scryer_transcode_link::api::{Target, UNIT};
use scryer_transcode_link::crc64;
use scryer_transcode_link::log::Level;
use scryer_transcode_link::messages::{PassEnd, PassReport, PrefetchUnit, Push};
use scryer_transcode_link::metrics::MetricsSnapshot;
use scryer_transcode_testcore::fixture::{
    Stretch, ffmpeg_under_test, mkv_blocks, moving_picture, mpeg2_fields, quality, require, run_fixture, soft_telecine, temp, video_encoder_under_test,
};
use scryer_transcode_testcore::server::{Event, TestCore};
use scryer_transcode_worker::config::WorkerConfig;
use scryer_transcode_worker::logging::Logger;
use scryer_transcode_worker::worker::Worker;
use tokio_util::sync::CancellationToken;

/// Failure bound on every wait; a correct run never comes near it.
const LIMIT: Duration = Duration::from_secs(300);

fn video(encoder: VideoEncoder, fields: Option<Fields>) -> VideoEncode {
    let q = quality(encoder);
    VideoEncode {
        encoder,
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
        fields,
        dolby_vision: false,
        expert: None,
    }
}

fn measuring(encoder: VideoEncoder, duration_us: u64) -> PassSpec {
    asking(encoder, duration_us, false)
}

fn asking(encoder: VideoEncoder, duration_us: u64, film_rate: bool) -> PassSpec {
    PassSpec {
        threads: None,
        source: Some(Source { format: SourceFormat::Matroska, seek_cs: 0, probe: None, video_codec: None }),
        disc_read: None,
        title_read: None,
        range_read: None,
        stills: None,
        preview_clip: None,
        menu_text: None,
        video: Some(video(encoder, Some(Fields::Measure { duration_us, film_rate }))),
        tracks: vec![],
        attachments: false,
        covers: false,
        kind: Default::default(),
        audio_arguments: Vec::new(),
        length_us: None,
        compare: None,
    }
}

type Running = (Arc<Worker>, CancellationToken, tokio::task::JoinHandle<()>);

async fn start(core: &TestCore, dir: &Path, ffmpeg: PathBuf, field_scan: Duration) -> Running {
    start_bounded(core, dir, ffmpeg, field_scan, LIMIT).await
}

async fn start_bounded(core: &TestCore, dir: &Path, ffmpeg: PathBuf, field_scan: Duration, film_times: Duration) -> Running {
    let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), ffmpeg);
    cfg.enrol = Some(core.enrolment());
    cfg.core = Some(core.addr.to_string());
    cfg.scratch_floor_bytes = 0;
    cfg.cache_units = 64;
    cfg.nice = false;
    cfg.intervals.heartbeat = Duration::from_millis(200);
    cfg.timeouts.field_scan = field_scan;
    cfg.timeouts.film_times = film_times;
    let stop = CancellationToken::new();
    let w = Worker::new(cfg, Logger::stderr(Level::Warn), stop.clone()).await.expect("worker");
    let r = w.clone();
    let task = tokio::spawn(async move {
        let _ = r.run().await;
    });
    (w, stop, task)
}

/// The job `job` on the source `data`, then its pass `spec` as run 0.
async fn push_pass(core: &TestCore, job: &str, data: &Bytes, spec: PassSpec) {
    let handle = format!("src-{job}");
    core.add_source(&handle, data.clone());
    let head = data.slice(..(UNIT as usize).min(data.len()));
    let unit = PrefetchUnit { index: 0, len: head.len() as u32, crc: crc64(&head) };
    let push = Push::Job {
        title: None,
        kept: None,
        resource: None,
        drive: None,
        job: job.into(),
        handle,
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
            job: job.into(),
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
}

/// The report of `job`'s run 0, and every file it uploaded.
async fn report_of(core: &TestCore, job: &str) -> (Box<PassReport>, Vec<(Target, Vec<u8>)>) {
    let mut uploads = Vec::new();
    let report = core
        .wait_for(LIMIT, |e| match e {
            Event::Uploaded { job: j, target, data } if j == job => {
                uploads.push((target, data));
                None
            }
            Event::Report { job: j, report, .. } if j == job => Some(report),
            _ => None,
        })
        .await
        .expect("a report");
    (report, uploads)
}

/// The video frames of a pass's uploaded segments.
fn frames(dir: &Path, uploads: &[(Target, Vec<u8>)]) -> usize {
    uploads
        .iter()
        .filter_map(|(t, d)| match t {
            Target::Video { index, .. } => Some((*index, d)),
            _ => None,
        })
        .map(|(i, d)| {
            let p = dir.join(format!("seg{i}.mkv"));
            std::fs::write(&p, d).unwrap();
            mkv_blocks(&p).iter().filter(|b| b.0 == 1).count()
        })
        .sum()
}

/// `n` frames of moving `gradients` at `rate`, then `after`, as MPEG-2 in
/// Matroska, coded as interlaced frames (top field first) unless
/// `progressive`.
fn mpeg2(dir: &Path, name: &str, rate: &str, n: u32, after: &str, progressive: bool) -> PathBuf {
    let out = dir.join(format!("{name}.mkv"));
    let mut graph = format!("{},trim=end_frame={n},format=yuv420p", moving_picture("320x240", rate));
    if !after.is_empty() {
        graph = format!("{graph},{after}");
    }
    let mut args: Vec<String> = ["-f", "lavfi", "-i", &graph].iter().map(|s| s.to_string()).collect();
    args.extend(mpeg2_fields(progressive));
    args.push(out.display().to_string());
    run_fixture(&args);
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(all(
        fixture_has = "mpeg2video",
        under_test_floor,
        under_test_video,
        under_test_filter = "idet",
        under_test_filter = "metadata",
        under_test_filter = "bwdif",
        under_test_filter = "fieldmatch",
        under_test_filter = "yadif",
        under_test_filter = "decimate",
        under_test_filter = "settb",
        under_test_filter = "setpts",
        under_test_filter = "trim"
    )),
    ignore = "needs the fixture ffmpeg's mpeg2video encoder, and an ffmpeg under test at the worker's floor with a video encoder and the field filters"
)]
async fn a_measured_pass_treats_each_class_of_source_by_its_samples() {
    require(&["mpeg2video"], &[]);
    let dir = temp("worker-fields-classes");
    let encoder = video_encoder_under_test();
    // About 60 s each. 1440 film frames are 288 whole 3:2 cycles.
    let cases = [
        // 1440 film frames telecined to 1800: 4 of every 5 come back.
        ("telecine", "24000/1001", 1440, "telecine=first_field=top:pattern=23", false, FieldClass::HardTelecine, 1800, 1440),
        // 3600 fields woven into 1800 frames: one frame per field.
        ("interlaced", "60000/1001", 3600, "tinterlace=mode=interleave_top,setfield=tff", false, FieldClass::Interlaced, 1800, 3600),
        ("progressive", "30000/1001", 1800, "", true, FieldClass::Progressive, 1800, 1800),
        // Film at film rate in even steps: progressive, left at its rate.
        ("film", "24000/1001", 1440, "", true, FieldClass::Progressive, 1440, 1440),
    ];
    let core = TestCore::start().await.unwrap();
    let (_w, stop, task) = start(&core, &dir, ffmpeg_under_test().unwrap(), Duration::from_secs(600)).await;
    for (name, rate, n, after, progressive, class, source_frames, want) in cases {
        let src = mpeg2(&dir, name, rate, n, after, progressive);
        let src_frames = mkv_blocks(&src).iter().filter(|b| b.0 == 1).count();
        assert_eq!(src_frames, source_frames, "{name}: the source's frames");
        let data = Bytes::from(std::fs::read(&src).unwrap());
        push_pass(&core, name, &data, measuring(encoder, 60_000_000)).await;
        let (report, uploads) = report_of(&core, name).await;
        assert_eq!(report.end, PassEnd::PassDone, "{name}: {}", report.detail);
        let scan = report.fields.as_ref().expect("the samples are reported");
        assert_eq!(scan.class, class, "{name}: {:?}", scan.spans);
        let argv = &report.ran.as_ref().expect("what ran").argv;
        let has = |filter: &str| argv.iter().any(|a| a.contains(filter));
        match class {
            FieldClass::HardTelecine => assert!(has("fieldmatch=") && has("decimate") && !has("bwdif"), "{name}: {argv:?}"),
            FieldClass::Interlaced => assert!(has("bwdif=mode=send_field") && !has("fieldmatch"), "{name}: {argv:?}"),
            _ => assert!(!has("bwdif") && !has("fieldmatch") && !has("idet"), "{name}: {argv:?}"),
        }
        assert_eq!(frames(&dir, &uploads), want, "{name}: the encode's frames");
        idle(&core).await;
    }
    stop.cancel();
    let _ = tokio::time::timeout(LIMIT, task).await.expect("the worker stops");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Waits until the worker says it has no job.
async fn idle(core: &TestCore) {
    core.wait_for(LIMIT, |e| match e {
        Event::Heartbeat(h) if h.status.job == scryer_transcode_link::checkin::JobState::Idle => Some(()),
        _ => None,
    })
    .await
    .expect("an idle heartbeat");
}

/// Waits until the core has the log's line for the field scan of `job`; the
/// line, told once and at info.
async fn fields_line(core: &TestCore, job: &str) -> String {
    let said = || {
        let mut lines = core.logs().0.into_iter().map(|r| r.record).filter(|r| r.target == "worker::fields" && r.job.as_deref() == Some(job));
        let line = lines.next()?;
        assert_eq!((line.level, lines.count()), (Level::Info, 0));
        Some(line.message)
    };
    match said() {
        Some(line) => line,
        None => core.wait_for(LIMIT, |_| said()).await.expect("the scan's line"),
    }
}

/// A soft telecine goes to film's rate when its pass asks and every frame
/// fits; it keeps its own times, and the pass is done, when the pass does
/// not ask, when a frame does not fit, and when the read of its frames runs
/// out of time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(all(
        fixture_has = "mpeg2video",
        under_test_floor,
        under_test_video,
        under_test_filter = "idet",
        under_test_filter = "metadata",
        under_test_filter = "settb",
        under_test_filter = "setpts",
        under_test_filter = "fps",
        under_test_filter = "trim"
    )),
    ignore = "needs the fixture ffmpeg's mpeg2video encoder, and an ffmpeg under test at the worker's floor with a video encoder, idet, metadata, settb, setpts, fps and trim"
)]
async fn a_soft_telecine_goes_to_films_rate_when_asked_and_every_frame_fits() {
    require(&["mpeg2video"], &[]);
    let dir = temp("worker-fields-soft");
    let encoder = video_encoder_under_test();
    let film = Stretch::film;
    let soft = soft_telecine(&dir, "soft", &[film(1_440)]);
    // One frame 5 fields late, past every span of a source said to be 40 s.
    let gap = soft_telecine(&dir, "gap", &[film(1_300), film(140).after(5)]);
    let late = FilmRateOutcome::Kept { why: KeptTimes::UnevenStep, frame: Some(1_300) };
    let cases = [
        ("asked", &soft, 60_000_000, true, LIMIT, Some(FilmRateOutcome::Applied)),
        ("not-asked", &soft, 60_000_000, false, LIMIT, None),
        ("gap", &gap, 40_000_000, true, LIMIT, Some(late)),
        ("no-time", &soft, 60_000_000, true, Duration::ZERO, Some(FilmRateOutcome::kept(KeptTimes::OutOfTime))),
    ];
    // How the log tells each, with the frames read for it where that is sure.
    let logged = [
        ("film's rate applied;", Some(1_440)),
        ("film's rate not asked for;", Some(0)),
        ("film's rate not given, its own times kept (uneven_step, at frame 1300);", Some(1_301)),
        ("film's rate not given, its own times kept (out_of_time);", None),
    ];
    for ((name, src, duration_us, film_rate, bound, want), (outcome, read)) in cases.into_iter().zip(logged) {
        let home = dir.join(name);
        std::fs::create_dir_all(&home).unwrap();
        let core = TestCore::start().await.unwrap();
        let (_w, stop, task) = start_bounded(&core, &home, ffmpeg_under_test().unwrap(), Duration::from_secs(600), bound).await;
        push_pass(&core, name, &Bytes::from(std::fs::read(src).unwrap()), asking(encoder, duration_us, film_rate)).await;
        let (report, uploads) = report_of(&core, name).await;
        assert_eq!(report.end, PassEnd::PassDone, "{name}: {}", report.detail);
        let scan = report.fields.as_ref().expect("the samples are reported");
        assert_eq!((scan.class, scan.film_rate), (FieldClass::SoftTelecine, want), "{name}: {:?}", scan.spans);
        let argv = &report.ran.as_ref().expect("what ran").argv;
        assert_eq!(argv.iter().any(|a| a.contains("fps=fps=24000/1001")), want == Some(FilmRateOutcome::Applied), "{name}: {argv:?}");
        assert_eq!(frames(&home, &uploads), 1_440, "{name}: every frame, once");
        let line = fields_line(&core, name).await;
        assert!(line.starts_with(&format!("the source's fields are soft_telecine, {outcome}")), "{name}: {line}");
        assert!(read.is_none_or(|n| line.contains(&format!(" and {n} read for the rate, in "))), "{name}: {line}");
        stop.cancel();
        let _ = tokio::time::timeout(LIMIT, task).await.expect("the worker stops");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Answers the worker's probes as a 9.1 build with libx265 and the
/// matroska and null muxers. A field read (a command with `idet`) records
/// its process id in `<dir>/reads` and never ends on its own; any other
/// command fails.
#[cfg(unix)]
fn endless_reads(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let reads = dir.join("reads");
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "-nostdin" ]; then
  case "$*" in
  *idet*) echo $$ >> '{reads}'; exec sleep 3600 ;;
  esac
  exit 1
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
 V....D rawvideo             raw video
EOF
;;
"-hide_banner -hwaccels") printf 'Hardware acceleration methods:\n\n' ;;
"-hide_banner -muxers") cat <<'EOF'
Formats:
 D.. = Demuxing supported
 .E. = Muxing supported
 ..d = Is a device
 ---
  E  matroska       Matroska
  E  null           raw null video
EOF
;;
*) exit 1 ;;
esac
"#,
        reads = reads.display()
    );
    let p = dir.join("ffmpeg");
    std::fs::write(&p, script).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

/// The process ids of the field reads started so far.
#[cfg(unix)]
fn reads(dir: &Path) -> Vec<u32> {
    std::fs::read_to_string(dir.join("reads")).unwrap_or_default().lines().filter_map(|l| l.trim().parse().ok()).collect()
}

/// Waits for the first field read to start, and gives its process id.
#[cfg(unix)]
async fn first_read(dir: &Path) -> u32 {
    tokio::time::timeout(LIMIT, async {
        loop {
            if let Some(pid) = reads(dir).first() {
                return *pid;
            }
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a field read starts")
}

/// How many passes a metrics snapshot counts as ended with `end`.
fn pass_ends(snapshot: &MetricsSnapshot, end: &str) -> Option<u64> {
    snapshot.samples.iter().find(|s| s.name == "scryer_worker_passes_total" && s.labels.get("end").is_some_and(|e| e == end)).map(|s| s.value as u64)
}

/// Whether process `pid` still exists (a zombie counts).
#[cfg(unix)]
fn alive(pid: u32) -> bool {
    std::process::Command::new("kill").args(["-0", &pid.to_string()]).stderr(std::process::Stdio::null()).status().unwrap().success()
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_ends_a_field_scan_and_its_read() {
    let dir = temp("worker-fields-cancel");
    let core = TestCore::start().await.unwrap();
    // A bound no run reaches: only the cancel can end the scan.
    let (_w, stop, task) = start(&core, &dir, endless_reads(&dir), Duration::from_secs(3600)).await;
    push_pass(&core, "job-1", &Bytes::from_static(b"never read by the stand-in"), measuring(VideoEncoder::X265, 60_000_000)).await;
    let pid = first_read(&dir).await;
    assert!(alive(pid));
    core.push(&Push::Cancel { job: "job-1".into() }, &[]).await.unwrap();
    // The core ended the job, so it takes no report for it: the pass's end
    // is counted in the worker's metrics, and the worker goes idle.
    let ended = core
        .wait_for(LIMIT, |e| match e {
            Event::Uploaded { job, .. } if job == "job-1" => panic!("the cancelled pass uploaded"),
            Event::Metrics { snapshot, .. } => pass_ends(&snapshot, "PASS_CANCELLED").filter(|n| *n > 0),
            _ => None,
        })
        .await
        .expect("the pass is counted cancelled");
    assert_eq!(ended, 1);
    // The read was ended and reaped before the pass ended.
    assert_eq!(reads(&dir), [pid], "no read after the cancel");
    assert!(!alive(pid), "the field read outlived its pass");
    stop.cancel();
    let _ = tokio::time::timeout(LIMIT, task).await.expect("the worker stops");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_field_scan_past_its_bound_ends_the_pass_with_its_own_end() {
    let dir = temp("worker-fields-bound");
    let core = TestCore::start().await.unwrap();
    let (_w, stop, task) = start(&core, &dir, endless_reads(&dir), Duration::from_secs(2)).await;
    push_pass(&core, "job-1", &Bytes::from_static(b"never read by the stand-in"), measuring(VideoEncoder::X265, 60_000_000)).await;
    let (report, uploads) = report_of(&core, "job-1").await;
    // Never a class: a source too slow to sample is a fault.
    assert_eq!(report.end, PassEnd::PassFieldScanTimedOut, "{}", report.detail);
    assert_eq!(report.end.code(), "PASS_FIELD_SCAN_TIMED_OUT");
    assert!(report.fields.is_none() && uploads.is_empty());
    let started = reads(&dir);
    assert_eq!(started.len(), 1, "the endless read held the scan to its first");
    assert!(!alive(started[0]), "the field read outlived its pass");
    stop.cancel();
    let _ = tokio::time::timeout(LIMIT, task).await.expect("the worker stops");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_stopping_ends_a_field_scan_and_its_read() {
    let dir = temp("worker-fields-stop");
    let core = TestCore::start().await.unwrap();
    let (_w, stop, task) = start(&core, &dir, endless_reads(&dir), Duration::from_secs(3600)).await;
    push_pass(&core, "job-1", &Bytes::from_static(b"never read by the stand-in"), measuring(VideoEncoder::X265, 60_000_000)).await;
    let pid = first_read(&dir).await;
    stop.cancel();
    let _ = tokio::time::timeout(LIMIT, task).await.expect("the worker stops");
    assert!(!alive(pid), "the field read outlived the worker");
    let _ = std::fs::remove_dir_all(&dir);
}
