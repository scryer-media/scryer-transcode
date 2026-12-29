//! The real worker and the reference core over the core's web address: the
//! link inside a WebSocket. A synthetic disc folder stands in for a drive and
//! a stand-in for ffmpeg.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use scryer_transcode_command::{DiscFile, DiscRead, PassKind, PassSpec, ReaderKind};
use scryer_transcode_link::api::UPLOAD_BLOCK;
use scryer_transcode_link::checkin::DriveState;
use scryer_transcode_link::messages::{DriveSource, PassEnd, Push};
use scryer_transcode_testcore::fixture::temp;
use scryer_transcode_testcore::server::{Event, TestCore};
use scryer_transcode_testcore::standin::disc_ffmpeg;
use scryer_transcode_worker::config::{DiscReading, WorkerConfig};
use scryer_transcode_worker::logging::Logger;
use scryer_transcode_worker::worker::Worker;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const LIMIT: Duration = Duration::from_secs(120);

/// A worker with nothing but its enrolment string to find the core by.
async fn start(dir: &Path, enrolment: String) -> (Arc<Worker>, CancellationToken, JoinHandle<anyhow::Result<()>>) {
    let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), disc_ffmpeg(dir));
    cfg.optical.reading = DiscReading::On;
    cfg.optical.fake = Some(dir.join("slot"));
    cfg.scratch_floor_bytes = 0;
    cfg.enrol = Some(enrolment);
    cfg.intervals.backoff_min = Duration::from_millis(50);
    let stop = CancellationToken::new();
    let worker = Worker::new(cfg, Logger::quiet(), stop.clone()).await.unwrap();
    let running = tokio::spawn(worker.clone().run());
    (worker, stop, running)
}

fn job(id: &str, source: &DriveSource) -> Push {
    Push::Job {
        title: None,
        kept: None,
        job: id.into(),
        resource: Some(format!("drive:{}", source.drive)),
        drive: Some(source.clone()),
        handle: String::new(),
        size: 0,
        prefetch: vec![],
        slice_units: None,
    }
}

fn pass(id: &str, disc_read: Option<DiscRead>) -> Push {
    let kind = if disc_read.is_some() { PassKind::DiscRead } else { PassKind::DiscNavigation };
    Push::Pass {
        menu_language: None,
        early_previews: false,
        title: None,
        job: id.into(),
        run: 1,
        keep_from: None,
        mapped: None,
        resume: None,
        spec: Box::new(PassSpec {
            kind,
            source: None,
            threads: None,
            video: None,
            tracks: vec![],
            covers: false,
            attachments: false,
            audio_arguments: vec![],
            compare: None,
            length_us: None,
            disc_read,
            title_read: None,
            range_read: None,
            stills: None,
            preview_clip: None,
            menu_text: None,
        }),
    }
}

/// Run one pass of `id`; what it uploaded, once its report says done.
async fn run(core: &TestCore, id: &str, source: &DriveSource, disc_read: Option<DiscRead>) -> Vec<Vec<u8>> {
    core.set_retain(vec![id.into()]);
    core.push(&job(id, source), &[]).await.unwrap();
    core.wait_taken(LIMIT, id).await.expect("the job is held");
    core.push(&pass(id, disc_read), &[]).await.unwrap();
    let mut uploaded = Vec::new();
    let end = core
        .wait_for(LIMIT, |e| match e {
            Event::Uploaded { job, data, .. } if job == id => {
                uploaded.push(data);
                None
            }
            Event::Report { job, report, .. } if job == id => Some(report.end),
            _ => None,
        })
        .await
        .expect("a report");
    assert_eq!(end, PassEnd::PassDone);
    uploaded
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_enrolled_with_a_web_address_works_through_it() {
    let dir = temp("web-link");
    let streams = dir.join("slot/BDMV/STREAM");
    std::fs::create_dir_all(&streams).unwrap();
    std::fs::write(dir.join("slot/BDMV/index.bdmv"), b"navigation").unwrap();
    let stream: Vec<u8> = (0..2 * UPLOAD_BLOCK + 3).map(|i| (i % 251) as u8).collect();
    std::fs::write(streams.join("00001.m2ts"), &stream).unwrap();

    let core = TestCore::start().await.unwrap();
    let web = core.web("/base").await.unwrap();
    let enrolment = core.enrolment_at(web.clone().into());
    assert!(enrolment.ends_with(&format!("@http://127.0.0.1:{}/base", web.port())));
    let (worker, stop, running) = start(&dir, enrolment).await;
    let drive = core
        .wait_for(LIMIT, |e| match e {
            Event::CheckIn(c) => c.optical?.drives.into_iter().find(|d| d.state == DriveState::Ready),
            _ => None,
        })
        .await
        .expect("a check-in with the drive ready");
    assert_eq!(core.web_links(), 1);

    let mut source = DriveSource { drive: drive.id, generation: drive.generation, fingerprint: None };
    let nav = run(&core, "nav", &source, None).await;
    let nav = scryer_transcode_link::navigation::decode(&nav[0]).unwrap();
    source.fingerprint = Some(nav.fingerprint);
    core.wait_for(LIMIT, |e| match e {
        Event::CheckIn(c) if c.status.jobs.is_empty() && c.optical.as_ref()?.drives.iter().any(|d| d.state == DriveState::Ready) => Some(()),
        _ => None,
    })
    .await
    .expect("the drive is free again");

    // The link is lost in the middle of the upload; the worker dials the
    // address it saved and the upload goes on.
    core.drop_link_after_blocks(1);
    let files = nav.entries.into_iter().filter(|e| e.path.starts_with("BDMV/STREAM/")).map(|e| DiscFile { path: e.path, length: e.length }).collect();
    let read = DiscRead { readers: vec![ReaderKind::FreeMkv], files };
    let uploaded = run(&core, "read", &source, Some(read)).await;
    assert!(uploaded == [stream], "the stream arrived whole");
    assert_eq!(core.web_links(), 2);
    let saved = std::fs::read_to_string(dir.join("state/core.json")).unwrap();
    assert!(saved.contains(&web.to_string()), "{saved}");

    stop.cancel();
    running.await.unwrap().unwrap();
    drop(worker);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_enrolment_with_a_host_and_port_is_dialled_over_tcp() {
    let dir = temp("tcp-link");
    std::fs::create_dir_all(dir.join("slot")).unwrap();
    let core = TestCore::start().await.unwrap();
    core.web("").await.unwrap();
    let enrolment = core.enrolment();
    assert!(enrolment.ends_with(&format!("@{}", core.addr)), "the form of every core before");
    let (worker, stop, running) = start(&dir, enrolment).await;
    core.wait_for(LIMIT, |e| matches!(e, Event::CheckIn(_)).then_some(())).await.expect("a check-in");
    assert_eq!(core.web_links(), 0);
    stop.cancel();
    running.await.unwrap().unwrap();
    drop(worker);
    let _ = std::fs::remove_dir_all(&dir);
}
