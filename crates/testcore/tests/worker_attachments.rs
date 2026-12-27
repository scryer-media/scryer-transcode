//! The real worker against the reference core with a pass that carries the
//! source's attachments into the side stream. The source is a raw-video
//! Matroska file made by the fixture ffmpeg with one small attached file;
//! the side stream is read back with mediaprobe and the report states how
//! many attached files it holds.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use scryer_transcode_command::{PassSpec, SideTrack, Source, SourceFormat};
use scryer_transcode_link::api::{Target, UNIT};
use scryer_transcode_link::checkin::JobState;
use scryer_transcode_link::crc64;
use scryer_transcode_link::log::Level;
use scryer_transcode_link::messages::{PassEnd, PassReport, PrefetchUnit, Push};
use scryer_transcode_testcore::fixture::*;
use scryer_transcode_testcore::server::{Event, TestCore};
use scryer_transcode_worker::config::WorkerConfig;
use scryer_transcode_worker::logging::Logger;
use scryer_transcode_worker::worker::Worker;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const LIMIT: Duration = Duration::from_secs(180);
const NOTE: &[u8] = b"a small attached file\n";

/// Two seconds of raw video in Matroska, with `note.txt` attached as
/// `text/plain` when `attach`.
fn make_source(dir: &Path, name: &str, attach: bool) -> PathBuf {
    let p = dir.join(name);
    let note = dir.join("note.txt");
    std::fs::write(&note, NOTE).unwrap();
    let s = |x: &str| x.to_string();
    let mut args = vec![s("-filter_complex"), s("testsrc2=size=160x90:rate=25:duration=2,format=yuv420p")];
    if attach {
        args.extend([s("-attach"), note.to_str().unwrap().to_string(), s("-metadata:s:t:0"), s("mimetype=text/plain")]);
    }
    args.extend([s("-c:v"), s("rawvideo"), s("-f"), s("matroska"), p.to_str().unwrap().to_string()]);
    run_fixture(&args);
    p
}

fn spec(attachments: bool) -> PassSpec {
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
        tracks: vec![SideTrack::Copy { stream: 0, stream_id: None, drop_before: None, subtitle: None, title: Default::default(), default: Default::default() }],
        attachments,
        covers: false,
        kind: Default::default(),
        audio_arguments: Vec::new(),
        length_us: None,
        compare: None,
    }
}

struct Running {
    w: Arc<Worker>,
    stop: CancellationToken,
    task: JoinHandle<anyhow::Result<()>>,
}

async fn start_worker(core: &TestCore, state: &Path, scratch: &Path) -> Running {
    let mut cfg = WorkerConfig::new(state.into(), scratch.into(), ffmpeg_under_test().unwrap());
    cfg.enrol = Some(core.enrolment());
    cfg.core = Some(core.addr.to_string());
    cfg.scratch_floor_bytes = 0;
    cfg.cache_units = 16;
    cfg.nice = false;
    cfg.intervals.heartbeat = Duration::from_millis(200);
    let stop = CancellationToken::new();
    let w = Worker::new(cfg, Logger::stderr(Level::Warn), stop.clone()).await.expect("worker");
    let r = w.clone();
    let task = tokio::spawn(async move { r.run().await });
    Running { w, stop, task }
}

/// Take `job` over `data`, run one pass and collect its side stream and
/// report, then wait until the worker has let the job go.
async fn run_job(core: &TestCore, job: &str, data: &Bytes, spec: PassSpec) -> (Box<PassReport>, Vec<u8>) {
    let head = data.slice(..(UNIT as usize).min(data.len()));
    let unit = PrefetchUnit { index: 0, len: head.len() as u32, crc: crc64(&head) };
    let push = Push::Job {
        title: None,
        kept: None,
        resource: None,
        drive: None,
        job: job.into(),
        handle: format!("src-{job}"),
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
    let mut side = None;
    let report = core
        .wait_for(LIMIT, |e| match e {
            Event::Uploaded { job: j, target: Target::Side { .. }, data } if j == job => {
                side = Some(data);
                None
            }
            Event::Report { job: j, report, .. } if j == job => Some(report),
            Event::Parked { report, .. } => panic!("a job was parked: {report:?}"),
            _ => None,
        })
        .await
        .expect("a report");
    core.wait_for(LIMIT, |e| match e {
        Event::Heartbeat(h) if h.status.job == JobState::Idle => Some(()),
        _ => None,
    })
    .await
    .expect("an idle heartbeat");
    (report, side.expect("a side stream"))
}

/// The attachments mediaprobe reads from a side stream: name, media type
/// and size.
fn attachments(dir: &Path, name: &str, side: &[u8]) -> Vec<(Option<String>, Option<String>, u64)> {
    let p = dir.join(name);
    std::fs::write(&p, side).unwrap();
    let d = mediaprobe::probe(&p).unwrap_or_else(|e| panic!("mediaprobe {}: {e}", p.display()));
    d.attachments.into_iter().map(|a| (a.name, a.media_type, a.size_bytes)).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(all(under_test_floor, fixture_has = "rawvideo")),
    ignore = "needs the fixture ffmpeg's rawvideo encoder and an ffmpeg under test at the worker's floor"
)]
async fn a_pass_carries_the_sources_attachments_and_reports_how_many() {
    let dir = temp("attachments");
    let src = make_source(&dir, "src.mkv", true);
    let bare = make_source(&dir, "bare.mkv", false);
    let src_d = mediaprobe::probe(&src).unwrap();
    assert_eq!(src_d.attachments.len(), 1, "the source has its attachment");
    let data = Bytes::from(std::fs::read(&src).unwrap());
    let bare_data = Bytes::from(std::fs::read(&bare).unwrap());
    let core = TestCore::start().await.unwrap();
    core.add_source("src-job-1", data.clone());
    core.add_source("src-job-2", data.clone());
    core.add_source("src-job-3", bare_data.clone());
    let w = start_worker(&core, &dir.join("state"), &dir.join("scratch")).await;

    let note = (Some("note.txt".to_string()), Some("text/plain".to_string()), NOTE.len() as u64);
    let (report, side) = run_job(&core, "job-1", &data, spec(true)).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(report.attachments, Some(1));
    assert_eq!(attachments(&dir, "with.mkv", &side), vec![note]);

    // Without the flag the side stream carries none, as before.
    let (report, side) = run_job(&core, "job-2", &data, spec(false)).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(report.attachments, None);
    assert_eq!(attachments(&dir, "without.mkv", &side), vec![]);

    // A source without attachments: the flag is harmless and the count 0.
    let (report, side) = run_job(&core, "job-3", &bare_data, spec(true)).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(report.attachments, Some(0));
    assert_eq!(attachments(&dir, "bare-side.mkv", &side), vec![]);

    w.stop.cancel();
    let _ = tokio::time::timeout(LIMIT, w.task).await.expect("the worker stops");
    drop(w.w);
    let _ = std::fs::remove_dir_all(&dir);
}
