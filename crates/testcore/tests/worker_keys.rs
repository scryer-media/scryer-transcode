//! Key files the core hands a worker with disc reading on: announced,
//! fetched in chunks, verified, dropped when no longer announced, and
//! passed by on a worker with disc reading off.

use std::fs;
use std::path::Path;
use std::time::Duration;

use bytes::Bytes;
use scryer_transcode_link::keys::KEY_FILE_CHUNK;
use scryer_transcode_link::messages::{Notice, Push};
use scryer_transcode_testcore::fixture::temp;
use scryer_transcode_testcore::server::{Event, TestCore};
use scryer_transcode_worker::config::WorkerConfig;
use scryer_transcode_worker::fsx::WORK_DIR;
use scryer_transcode_worker::logging::Logger;
use scryer_transcode_worker::worker::Worker;
use tokio_util::sync::CancellationToken;

const LIMIT: Duration = Duration::from_secs(120);

async fn held(core: &TestCore) -> Vec<String> {
    core.wait_for(LIMIT, |e| match e {
        Event::Notice(Notice::KeyFilesHeld { ids }) => Some(ids),
        _ => None,
    })
    .await
    .expect("the worker answers the announcement")
}

async fn checkin(core: &TestCore) -> Option<Vec<String>> {
    core.wait_for(LIMIT, |e| match e {
        Event::CheckIn(c) => Some(c.key_files_held),
        _ => None,
    })
    .await
    .expect("the worker checks in again")
}

fn listing(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

async fn worker(core: &TestCore, dir: &Path, optical: bool) -> (CancellationToken, tokio::task::JoinHandle<anyhow::Result<()>>) {
    let slot = dir.join("slot");
    fs::create_dir_all(&slot).unwrap();
    let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), dir.join("missing-ffmpeg"));
    cfg.optical.reading = scryer_transcode_worker::config::DiscReading::of(Some(optical));
    cfg.optical.fake = Some(slot);
    cfg.core = Some(core.addr.to_string());
    cfg.enrol = Some(core.enrolment());
    let stop = CancellationToken::new();
    let worker = Worker::new(cfg, Logger::quiet(), stop.clone()).await.unwrap();
    let runner = tokio::spawn(worker.clone().run());
    core.wait_for(LIMIT, |e| matches!(e, Event::CheckIn(_)).then_some(())).await.expect("checked in");
    (stop, runner)
}

#[tokio::test]
async fn handed_key_files_are_fetched_verified_and_dropped_when_no_longer_announced() {
    let dir = temp("keys-handed");
    let core = TestCore::start().await.unwrap();
    let (stop, runner) = worker(&core, &dir, true).await;
    let keys = dir.join("scratch").join(WORK_DIR).join("keys");

    let one = Bytes::from_static(b"; synthetic key file one\n");
    let two: Bytes = (0..(KEY_FILE_CHUNK + 7)).map(|i| (i % 253) as u8).collect::<Vec<_>>().into();
    core.announce_key_files(&[("k-1", one.clone()), ("k-2", two.clone())]).await.unwrap();
    assert_eq!(held(&core).await, ["k-1", "k-2"]);
    let names = listing(&keys);
    assert_eq!(names.len(), 2);
    let mut contents: Vec<Vec<u8>> = names.iter().map(|n| fs::read(keys.join(n)).unwrap()).collect();
    contents.sort_by_key(|c| c.len());
    assert_eq!(contents, [one.to_vec(), two.to_vec()]);
    for n in &names {
        assert!(!n.contains("k-1") && !n.contains("k-2"), "the worker names its files itself");
    }

    // A file of the operator's beside them is never touched.
    fs::write(keys.join("operator-note.txt"), b"left alone").unwrap();
    core.announce_key_files(&[("k-2", two.clone())]).await.unwrap();
    assert_eq!(held(&core).await, ["k-2"]);
    assert_eq!(listing(&keys).len(), 2);
    assert_eq!(fs::read(keys.join("operator-note.txt")).unwrap(), b"left alone");
    assert!(listing(&keys).iter().filter(|n| n.as_str() != "operator-note.txt").all(|n| fs::read(keys.join(n)).unwrap() == two));

    // A transfer that does not match its BLAKE3 is refused; what is held
    // already stays.
    core.corrupt_key_files(true);
    core.announce_key_files(&[("k-2", two.clone()), ("k-3", Bytes::from_static(b"; synthetic key file three\n"))]).await.unwrap();
    assert_eq!(held(&core).await, ["k-2"]);
    assert_eq!(listing(&keys).len(), 2, "nothing of the refused file is left");

    // An empty set takes every handed file away.
    core.announce_key_files(&[]).await.unwrap();
    assert!(held(&core).await.is_empty());
    assert_eq!(listing(&keys), ["operator-note.txt"]);

    stop.cancel();
    let _ = runner.await;
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_worker_with_disc_reading_off_passes_key_files_by() {
    let dir = temp("keys-off");
    let core = TestCore::start().await.unwrap();
    let (stop, runner) = worker(&core, &dir, false).await;
    core.announce_key_files(&[("k-1", Bytes::from_static(b"; synthetic key file\n"))]).await.unwrap();
    // The job queue takes pushes in order: the eject's answer comes after
    // whatever the announcement led to.
    core.push(&Push::Eject { drive: "d-1".into(), generation: 1, request: "r-1".into() }, &[]).await.unwrap();
    let first = core
        .wait_for(LIMIT, |e| match e {
            Event::Notice(n @ (Notice::KeyFilesHeld { .. } | Notice::Ejected { .. })) => Some(n),
            _ => None,
        })
        .await
        .expect("the eject is answered");
    assert!(matches!(first, Notice::Ejected { .. }), "{first:?}");
    assert!(!dir.join("scratch").join(WORK_DIR).join("keys").exists());
    stop.cancel();
    let _ = runner.await;
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_file_that_failed_is_fetched_again_on_the_next_link_and_the_check_in_names_what_is_held() {
    let dir = temp("keys-retry");
    let core = TestCore::start().await.unwrap();
    let (stop, runner) = worker(&core, &dir, true).await;

    core.corrupt_key_files(true);
    core.announce_key_files(&[("k-1", Bytes::from_static(b"; synthetic key file one\n"))]).await.unwrap();
    assert!(held(&core).await.is_empty());

    // The next link fetches it again; its check-in still names what was
    // held before that fetch.
    core.corrupt_key_files(false);
    core.drop_link();
    assert_eq!(checkin(&core).await, Some(Vec::new()));
    assert_eq!(held(&core).await, ["k-1"]);

    // A core that reconnects learns it from the check-in.
    core.drop_link();
    assert_eq!(checkin(&core).await, Some(vec!["k-1".to_string()]));

    stop.cancel();
    let _ = runner.await;
    let _ = fs::remove_dir_all(dir);
}
