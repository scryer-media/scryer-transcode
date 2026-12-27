//! The real worker against the reference core with no ffmpeg at all: a pass
//! that panics (while holding the worker's own locks) is reported, counted
//! against its job and, at the third in a row, the job is parked and
//! reported while the worker takes the next job. Passes here are refused
//! for the missing ffmpeg, which is what the worker reports once it works.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use scryer_transcode_link::api::UNIT;
use scryer_transcode_link::crc64;
use scryer_transcode_link::log::Level;
use scryer_transcode_link::messages::{PassEnd, PassReport, PrefetchUnit, Push};
use scryer_transcode_link::park::{ParkReason, ParkReport};
use scryer_transcode_testcore::fixture::temp;
use scryer_transcode_testcore::server::{Event, TestCore};
use scryer_transcode_worker::config::WorkerConfig;
use scryer_transcode_worker::fault::{self, Fault};
use scryer_transcode_worker::logging::Logger;
use scryer_transcode_worker::state::{JobLedger, PARK_STRIKES};
use scryer_transcode_worker::worker::Worker;
use tokio_util::sync::CancellationToken;

const LIMIT: Duration = Duration::from_secs(180);

async fn start_worker(core: &TestCore, state: &Path, scratch: &Path) -> (Arc<Worker>, CancellationToken) {
    let mut cfg = WorkerConfig::new(state.into(), scratch.into(), PathBuf::from("/nonexistent/ffmpeg"));
    cfg.enrol = Some(core.enrolment());
    cfg.core = Some(core.addr.to_string());
    cfg.scratch_floor_bytes = 0;
    cfg.cache_units = 16;
    cfg.nice = false;
    cfg.intervals.heartbeat = Duration::from_millis(200);
    let shutdown = CancellationToken::new();
    let w = Worker::new(cfg, Logger::stderr(Level::Warn), shutdown.clone()).await.expect("worker");
    let r = w.clone();
    tokio::spawn(async move { r.run().await });
    (w, shutdown)
}

fn job_push(job: &str, data: &Bytes) -> (Push, Vec<u8>) {
    let head = data.slice(..UNIT as usize);
    let unit = PrefetchUnit { index: 0, len: head.len() as u32, crc: crc64(&head) };
    (
        Push::Job {
            title: None,
            kept: None,
            resource: None,
            drive: None,
            job: job.into(),
            handle: "src-1".into(),
            size: data.len() as u64,
            prefetch: vec![unit],
            slice_units: None,
        },
        head.to_vec(),
    )
}

fn pass(job: &str, run: u32) -> Push {
    use scryer_transcode_command::{PassSpec, Source, SourceFormat};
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
        tracks: vec![],
        attachments: false,
        covers: false,
        kind: Default::default(),
        audio_arguments: Vec::new(),
        length_us: None,
        compare: None,
    };
    Push::Pass {
        menu_language: None,
        early_previews: false,
        title: None,
        job: job.into(),
        run,
        spec: Box::new(spec),
        keep_from: None,
        mapped: None,
        resume: None,
    }
}

/// The park reports the core saw while waiting for other events.
#[derive(Default)]
struct Seen {
    parked: Vec<ParkReport>,
}

impl Seen {
    /// Wait for the report of `job` run `run`, keeping what else arrives.
    async fn report(&mut self, core: &TestCore, job: &str, run: u32) -> Box<PassReport> {
        self.wait(core, |e| match e {
            Event::Report { job: j, run: r, report } if j == job && r == run => Some(report),
            _ => None,
        })
        .await
        .unwrap_or_else(|| panic!("a report for {job} run {run}"))
    }

    async fn wait<T>(&mut self, core: &TestCore, mut pick: impl FnMut(Event) -> Option<T>) -> Option<T> {
        core.wait_for(LIMIT, |e| match e {
            Event::Parked { report, .. } => {
                self.parked.push(report.clone());
                pick(Event::Parked { worker: String::new(), report })
            }
            other => pick(other),
        })
        .await
    }

    /// Wait for a heartbeat whose parked list is `want`.
    async fn parked_list(&mut self, core: &TestCore, want: &[&str]) {
        self.wait(core, |e| match e {
            Event::Heartbeat(h) if h.status.parked_jobs == want => Some(()),
            _ => None,
        })
        .await
        .unwrap_or_else(|| panic!("a heartbeat listing {want:?} as parked"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_panic_loop_parks_the_job_and_the_worker_takes_the_next() {
    let dir = temp("e2e-park");
    let (state, scratch) = (dir.join("state"), dir.join("scratch"));
    let data = Bytes::from(vec![5u8; 3 * UNIT as usize]);
    let core = TestCore::start().await.unwrap();
    core.add_source("src-1", data.clone());
    core.set_retain(vec!["job-1".into(), "job-2".into()]);
    let (_w, stop) = start_worker(&core, &state, &scratch).await;
    let mut seen = Seen::default();

    // Every pass of job-1 panics while holding the worker's locks; each
    // panic drops the job, so the core gives it again before the next pass.
    fault::inject("job-1", Fault::PanicHoldingLocks, PARK_STRIKES);
    for run in 0..PARK_STRIKES {
        let (job, att) = job_push("job-1", &data);
        core.push(&job, &att).await.unwrap();
        core.push(&pass("job-1", run), &[]).await.unwrap();
        let r = seen.report(&core, "job-1", run).await;
        assert_eq!(r.end, PassEnd::PassWorkerPanicked, "{}", r.detail);
        assert!(r.detail.contains("injected fault"), "{}", r.detail);
    }
    // The park report may arrive before or after the last pass report.
    let parked = match seen.parked.first().cloned() {
        Some(p) => p,
        None => seen.wait(&core, |e| if let Event::Parked { report, .. } = e { Some(report) } else { None }).await.expect("a park report"),
    };
    assert_eq!((parked.job.as_str(), parked.reason, parked.strikes), ("job-1", ParkReason::PanicLoop, PARK_STRIKES));
    assert!(parked.error.contains("injected fault"), "{}", parked.error);
    seen.parked_list(&core, &["job-1"]).await;
    assert!(JobLedger::load(&state).unwrap().is_parked("job-1"), "saved");

    // The parked job is not taken again: its pass is answered as not held.
    let (job, att) = job_push("job-1", &data);
    core.push(&job, &att).await.unwrap();
    core.push(&pass("job-1", 9), &[]).await.unwrap();
    assert_eq!(seen.report(&core, "job-1", 9).await.end, PassEnd::PassNotHeld);

    // The next job runs (refused only for the missing ffmpeg), after three
    // panics that poisoned the worker's locks.
    let (job, att) = job_push("job-2", &data);
    core.push(&job, &att).await.unwrap();
    core.push(&pass("job-2", 0), &[]).await.unwrap();
    let r = seen.report(&core, "job-2", 0).await;
    assert_eq!(r.end, PassEnd::PassRefused, "{}", r.detail);

    // The operator releases job-1: it is taken again when pushed.
    core.push(&Push::Cancel { job: "job-2".into() }, &[]).await.unwrap();
    core.push(&Push::ReleaseParked { job: "job-1".into() }, &[]).await.unwrap();
    seen.parked_list(&core, &[]).await;
    let (job, att) = job_push("job-1", &data);
    core.push(&job, &att).await.unwrap();
    core.push(&pass("job-1", 10), &[]).await.unwrap();
    assert_eq!(seen.report(&core, "job-1", 10).await.end, PassEnd::PassRefused);

    // Metrics went up on the connection, with the passes by how they ended.
    let m = seen.wait(&core, |e| if let Event::Metrics { snapshot, .. } = e { Some(snapshot) } else { None }).await.expect("a metrics snapshot");
    assert!(m.samples.iter().any(|s| s.name.contains("panics")), "{:?}", m.samples.iter().map(|s| &s.name).collect::<Vec<_>>());
    assert_eq!(seen.parked.len(), 1, "one park report, acknowledged once");
    stop.cancel();
    let _ = std::fs::remove_dir_all(&dir);
}
