//! The real worker against the reference core with mapped sources: a pass
//! that names the job's source as a file on the worker's host. ffmpeg reads
//! the file directly when it is the job's source, the pass reads over the
//! link with a coded reason when it is not, and a mapped read that fails
//! during a pass sends the job's later passes over the link. The mapped
//! file and everything beside it is never changed by the worker.
//!
//! The source is a synthetic raw-video Matroska file made by the fixture
//! ffmpeg; the pass copies its one stream, so it runs in moments.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use scryer_transcode_command::{PassSpec, SideTrack, Source, SourceFormat};
use scryer_transcode_link::api::{Target, UNIT};
use scryer_transcode_link::checkin::JobState;
use scryer_transcode_link::crc64;
use scryer_transcode_link::log::Level;
use scryer_transcode_link::mapped::{MappedSource, codes};
use scryer_transcode_link::messages::{PassEnd, PassReport, PrefetchUnit, Push, SourceMode, SourceUse};
use scryer_transcode_testcore::fixture::*;
use scryer_transcode_testcore::server::{Event, TestCore, mapped_source};
use scryer_transcode_worker::config::WorkerConfig;
use scryer_transcode_worker::logging::Logger;
use scryer_transcode_worker::state::JobLedger;
use scryer_transcode_worker::worker::Worker;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

mod common;
use common::scratch_let_go;

const LIMIT: Duration = Duration::from_secs(180);

/// A raw-video Matroska file of about 4 MiB: bigger than two sample
/// windows, and its copy bigger than an upload block.
fn make_source(dir: &Path, name: &str) -> PathBuf {
    let p = dir.join(name);
    let s = |x: &str| x.to_string();
    run_fixture(&[
        s("-filter_complex"),
        s("testsrc2=size=160x90:rate=25:duration=8,format=yuv420p"),
        s("-c:v"),
        s("rawvideo"),
        s("-f"),
        s("matroska"),
        p.to_str().unwrap().to_string(),
    ]);
    p
}

fn spec(seek_cs: u32) -> PassSpec {
    PassSpec {
        threads: None,
        source: Some(Source { format: SourceFormat::Matroska, seek_cs, probe: None, video_codec: None }),
        disc_read: None,
        title_read: None,
        range_read: None,
        stills: None,
        preview_clip: None,
        menu_text: None,
        video: None,
        tracks: vec![SideTrack::Copy { stream: 0, stream_id: None, drop_before: None, subtitle: None, title: Default::default(), default: Default::default() }],
        attachments: false,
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
    scratch: PathBuf,
}

impl Running {
    /// Stop the worker and wait until it has: its pass tasks have ended,
    /// their folders removed, and the scratch folder is let go.
    async fn stop(self) {
        self.stop.cancel();
        let _ = tokio::time::timeout(LIMIT, self.task).await.expect("the worker stops");
        drop(self.w);
        scratch_let_go(&self.scratch, LIMIT).await;
    }
}

async fn start_worker(core: &TestCore, state: &Path, scratch: &Path, enrol: bool) -> Running {
    let mut cfg = WorkerConfig::new(state.into(), scratch.into(), ffmpeg_under_test().unwrap());
    cfg.enrol = enrol.then(|| core.enrolment());
    cfg.core = Some(core.addr.to_string());
    cfg.scratch_floor_bytes = 0;
    cfg.cache_units = 16;
    cfg.nice = false;
    cfg.intervals.heartbeat = Duration::from_millis(200);
    let stop = CancellationToken::new();
    let w = Worker::new(cfg, Logger::stderr(Level::Warn), stop.clone()).await.expect("worker");
    let r = w.clone();
    let task = tokio::spawn(async move { r.run().await });
    Running { w, stop, task, scratch: scratch.into() }
}

fn job_push(job: &str, data: &Bytes) -> (Push, Vec<u8>) {
    let head = data.slice(..(UNIT as usize).min(data.len()));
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
            slice_units: Some(4),
        },
        head.to_vec(),
    )
}

async fn take_job(core: &TestCore, job: &str, data: &Bytes) {
    let (p, att) = job_push(job, data);
    core.push(&p, &att).await.unwrap();
}

/// Push a pass and collect its uploads and report.
async fn run_pass(core: &TestCore, job: &str, run: u32, seek_cs: u32, mapped: Option<MappedSource>) -> (Box<PassReport>, Vec<(Target, Vec<u8>)>) {
    core.push(
        &Push::Pass {
            menu_language: None,
            early_previews: false,
            title: None,
            job: job.into(),
            run,
            spec: Box::new(spec(seek_cs)),
            keep_from: None,
            mapped,
            resume: None,
        },
        &[],
    )
    .await
    .unwrap();
    let mut files = vec![];
    let report = core
        .wait_for(LIMIT, |e| match e {
            Event::Uploaded { job: j, target, data } if j == job => {
                files.push((target, data));
                None
            }
            Event::Report { job: j, run: r, report } if j == job && r == run => Some(report),
            Event::Parked { report, .. } => panic!("a job was parked: {report:?}"),
            _ => None,
        })
        .await
        .expect("a report");
    (report, files)
}

/// Wait until the worker holds no job: a done job's report was accepted and
/// the worker let it go, so the next job can be taken.
async fn wait_idle(core: &TestCore) {
    core.wait_for(LIMIT, |e| match e {
        Event::Heartbeat(h) if h.status.job == JobState::Idle => Some(()),
        Event::Parked { report, .. } => panic!("a job was parked: {report:?}"),
        _ => None,
    })
    .await
    .expect("an idle heartbeat");
}

fn used(mode: SourceMode, fallback: Option<&str>) -> Option<SourceUse> {
    Some(SourceUse { mode, fallback: fallback.map(String::from) })
}

/// The side stream's blocks (track, timestamp, size).
fn side_blocks(dir: &Path, name: &str, files: &[(Target, Vec<u8>)]) -> Vec<(u64, i64, usize)> {
    let side = &files.iter().find(|(t, _)| matches!(t, Target::Side { .. })).expect("a side stream").1;
    let p = dir.join(name);
    std::fs::write(&p, side).unwrap();
    mkv_blocks(&p)
}

/// Every file under `dir` with its size and CRC64-NVMe, and every folder.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Option<(u64, u64)>> {
    let mut out = BTreeMap::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let e = e.unwrap();
            let t = e.file_type().unwrap();
            if t.is_dir() {
                out.insert(e.path(), None);
                todo.push(e.path());
            } else {
                // A file this user may not read is compared by its size.
                let seen = match std::fs::read(e.path()) {
                    Ok(b) => (b.len() as u64, crc64(&b)),
                    Err(_) => (e.metadata().unwrap().len(), u64::MAX),
                };
                out.insert(e.path(), Some(seen));
            }
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(all(under_test_floor, fixture_has = "rawvideo")),
    ignore = "needs the fixture ffmpeg's rawvideo encoder and an ffmpeg under test at the worker's floor"
)]
async fn a_matching_mapped_source_is_read_directly_and_a_pass_without_one_as_before() {
    let dir = temp("mapped-match");
    let media = dir.join("media");
    std::fs::create_dir_all(&media).unwrap();
    let src = make_source(&media, "src.mkv");
    let data = Bytes::from(std::fs::read(&src).unwrap());
    let core = TestCore::start().await.unwrap();
    core.add_source("src-1", data.clone());
    let w = start_worker(&core, &dir.join("state"), &dir.join("scratch"), true).await;

    take_job(&core, "job-1", &data).await;
    let before = core.reads();
    let (report, files) = run_pass(&core, "job-1", 0, 0, Some(mapped_source(&src).unwrap())).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(report.source, used(SourceMode::Mapped, None));
    assert_eq!(core.reads(), before, "no source read over the link");
    assert_eq!(report.cache.served_bytes, 0, "the loopback served nothing");
    let mapped_blocks = side_blocks(&dir, "mapped.mkv", &files);
    wait_idle(&core).await;

    // A pass without a mapped source reads over the link, as before.
    take_job(&core, "job-2", &data).await;
    let before = core.reads();
    let (report, files) = run_pass(&core, "job-2", 0, 0, None).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(report.source, used(SourceMode::Link, None));
    assert!(core.reads() > before);
    assert!(report.cache.served_bytes >= data.len() as u64 - UNIT);
    assert_eq!(side_blocks(&dir, "link.mkv", &files), mapped_blocks, "the same packets either way");

    let m = core
        .wait_for(LIMIT, |e| match e {
            Event::Metrics { snapshot, .. }
                if snapshot.samples.iter().any(|s| s.name == "scryer_worker_pass_sources_total" && s.labels.get("mode").is_some_and(|m| m == "link")) =>
            {
                Some(snapshot)
            }
            _ => None,
        })
        .await
        .expect("metrics with the pass sources");
    let count = |mode: &str| {
        m.samples.iter().find(|s| s.name == "scryer_worker_pass_sources_total" && s.labels.get("mode").map(String::as_str) == Some(mode)).map(|s| s.value)
    };
    assert_eq!((count("mapped"), count("link")), (Some(1.0), Some(1.0)));
    assert_eq!(std::fs::read(&src).unwrap(), data, "the mapped file is untouched");
    w.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(all(under_test_floor, fixture_has = "rawvideo")),
    ignore = "needs the fixture ffmpeg's rawvideo encoder and an ffmpeg under test at the worker's floor"
)]
async fn each_refused_mapped_source_reads_over_the_link_with_its_code() {
    let dir = temp("mapped-refused");
    let media = dir.join("media");
    std::fs::create_dir_all(&media).unwrap();
    let src = make_source(&media, "src.mkv");
    let data = Bytes::from(std::fs::read(&src).unwrap());
    let real = mapped_source(&src).unwrap();
    let scratch = dir.join("scratch");
    let at = |p: &Path| MappedSource { path: p.to_str().unwrap().into(), ..real.clone() };

    let mut cases: Vec<(&str, MappedSource, &str)> = vec![];
    cases.push(("missing", at(&media.join("gone.mkv")), codes::NOT_FOUND));
    let folder = media.join("a-folder.mkv");
    std::fs::create_dir(&folder).unwrap();
    cases.push(("a folder", at(&folder), codes::NOT_A_FILE));
    let short = media.join("short.mkv");
    std::fs::write(&short, &data[..data.len() - 1]).unwrap();
    cases.push(("one byte short", at(&short), codes::SIZE_DIFFERS));
    let tail = media.join("other-tail.mkv");
    let mut other = data.to_vec();
    let n = other.len();
    other[n - 5] ^= 0xff;
    std::fs::write(&tail, &other).unwrap();
    cases.push(("a byte changed in the tail", at(&tail), codes::SAMPLE_DIFFERS));
    cases.push(("a relative path", MappedSource { path: "media/src.mkv".into(), ..real.clone() }, codes::INVALID));
    cases.push(("another size", MappedSource { size_bytes: real.size_bytes + 1, ..real.clone() }, codes::INVALID));
    // A copy of the source inside the scratch root, outside the worker's
    // own folder: refused, and never removed.
    std::fs::create_dir_all(&scratch).unwrap();
    let in_scratch = scratch.join("src.mkv");
    std::fs::copy(&src, &in_scratch).unwrap();
    cases.push(("inside the scratch", at(&in_scratch), codes::IN_SCRATCH));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = media.join("locked.mkv");
        std::fs::copy(&src, &locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        // A user that reads everything opens it anyway.
        if std::fs::File::open(&locked).is_err() {
            cases.push(("unreadable", at(&locked), codes::PERMISSION_DENIED));
        }
    }
    let before_all = snapshot(&media);
    let scratch_copy = std::fs::read(&in_scratch).unwrap();

    let core = TestCore::start().await.unwrap();
    core.add_source("src-1", data.clone());
    let w = start_worker(&core, &dir.join("state"), &scratch, true).await;
    for (i, (what, m, code)) in cases.iter().enumerate() {
        let job = format!("job-{i}");
        take_job(&core, &job, &data).await;
        let before = core.reads();
        let (report, _) = run_pass(&core, &job, 0, 0, Some(m.clone())).await;
        assert_eq!(report.end, PassEnd::PassDone, "{what}: {}", report.detail);
        assert_eq!(report.source, used(SourceMode::Link, Some(code)), "{what}");
        assert!(core.reads() > before, "{what}: read over the link");
        wait_idle(&core).await;
    }
    let m = core
        .wait_for(LIMIT, |e| match e {
            Event::Metrics { snapshot, .. }
                if snapshot
                    .samples
                    .iter()
                    .any(|s| s.name == "scryer_worker_mapped_fallbacks_total" && s.labels.get("reason").is_some_and(|r| r == codes::IN_SCRATCH)) =>
            {
                Some(snapshot)
            }
            _ => None,
        })
        .await
        .expect("metrics with the fallbacks");
    let fallbacks = |code: &str| {
        m.samples.iter().find(|s| s.name == "scryer_worker_mapped_fallbacks_total" && s.labels.get("reason").map(String::as_str) == Some(code)).map(|s| s.value)
    };
    assert_eq!(fallbacks(codes::INVALID), Some(2.0));
    assert_eq!(fallbacks(codes::NOT_FOUND), Some(1.0));
    w.stop().await;
    assert_eq!(snapshot(&media), before_all, "nothing in the media folder changed");
    assert_eq!(std::fs::read(&in_scratch).unwrap(), scratch_copy, "the copy in the scratch root is untouched");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(media.join("locked.mkv"), std::fs::Permissions::from_mode(0o600));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The mapped file goes away (or changes size) while ffmpeg reads it: the
/// pass ends `PASS_SOURCE_FAILED` with `MAPPED_READ_FAILED`, nothing is
/// counted against the job, and its next pass reads over the link.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(all(under_test_floor, fixture_has = "rawvideo")),
    ignore = "needs the fixture ffmpeg's rawvideo encoder and an ffmpeg under test at the worker's floor"
)]
async fn a_mapped_file_lost_mid_pass_sends_the_job_over_the_link() {
    let dir = temp("mapped-lost");
    let media = dir.join("media");
    std::fs::create_dir_all(&media).unwrap();
    let src = make_source(&media, "src.mkv");
    let data = Bytes::from(std::fs::read(&src).unwrap());
    let state = dir.join("state");
    let core = TestCore::start().await.unwrap();
    core.add_source("src-1", data.clone());
    let w = start_worker(&core, &state, &dir.join("scratch"), true).await;

    for (i, lose) in ["removed", "truncated"].into_iter().enumerate() {
        let job = format!("job-{i}");
        let copy = media.join(format!("{lose}.mkv"));
        std::fs::copy(&src, &copy).unwrap();
        let m = mapped_source(&copy).unwrap();
        take_job(&core, &job, &data).await;
        // ffmpeg waits on its output while the core holds the first block.
        core.hold_blocks(true);
        core.push(
            &Push::Pass {
                menu_language: None,
                early_previews: false,
                title: None,
                job: job.clone(),
                run: 0,
                spec: Box::new(spec(0)),
                keep_from: None,
                mapped: Some(m.clone()),
                resume: None,
            },
            &[],
        )
        .await
        .unwrap();
        core.wait_for(LIMIT, |e| matches!(e, Event::BlockHeld { .. }).then_some(())).await.expect("a held block");
        match lose {
            "removed" => std::fs::remove_file(&copy).unwrap(),
            _ => std::fs::OpenOptions::new().write(true).open(&copy).unwrap().set_len(data.len() as u64 / 3).unwrap(),
        }
        core.hold_blocks(false);
        let report = core
            .wait_for(LIMIT, |e| match e {
                Event::Report { job: j, run: 0, report } if j == job => Some(report),
                Event::Parked { report, .. } => panic!("parked: {report:?}"),
                _ => None,
            })
            .await
            .expect("a report");
        assert_eq!(report.end, PassEnd::PassSourceFailed, "{lose}: {}", report.detail);
        assert_eq!(report.source, used(SourceMode::Mapped, Some(codes::READ_FAILED)), "{lose}");

        // The next pass of the job reads over the link, even though the
        // core names the file again.
        let before = core.reads();
        let (next, _) = run_pass(&core, &job, 1, 0, Some(m)).await;
        assert_eq!(next.end, PassEnd::PassDone, "{lose}: {}", next.detail);
        assert_eq!(next.source, used(SourceMode::Link, Some(codes::FAILED_EARLIER)), "{lose}");
        assert!(core.reads() > before);
        wait_idle(&core).await;
    }
    w.stop().await;
    let ledger = JobLedger::load(&state).unwrap();
    assert!(!ledger.is_parked("job-0") && !ledger.is_parked("job-1"), "no strike, no park");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The core does not accept the first report, so the worker keeps the job;
/// the worker process restarts and the job's resume pass, seeking into the
/// source, reads the mapped file again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(all(under_test_floor, fixture_has = "rawvideo")),
    ignore = "needs the fixture ffmpeg's rawvideo encoder and an ffmpeg under test at the worker's floor"
)]
async fn a_restarted_worker_resumes_from_the_mapped_file() {
    let dir = temp("mapped-restart");
    let media = dir.join("media");
    std::fs::create_dir_all(&media).unwrap();
    let src = make_source(&media, "src.mkv");
    let data = Bytes::from(std::fs::read(&src).unwrap());
    let (state, scratch) = (dir.join("state"), dir.join("scratch"));
    let m = mapped_source(&src).unwrap();
    let core = TestCore::start().await.unwrap();
    core.add_source("src-1", data.clone());
    core.set_retain(vec!["job-1".into()]);
    core.refuse_reports(true);
    let w = start_worker(&core, &state, &scratch, true).await;
    take_job(&core, "job-1", &data).await;
    let (first, files) = run_pass(&core, "job-1", 0, 0, Some(m.clone())).await;
    assert_eq!(first.end, PassEnd::PassDone, "{}", first.detail);
    assert_eq!(first.source, used(SourceMode::Mapped, None));
    let whole = side_blocks(&dir, "first.mkv", &files).len();

    core.drop_link();
    w.stop().await;
    core.refuse_reports(false);
    let w = start_worker(&core, &state, &scratch, false).await;
    take_job(&core, "job-1", &data).await;
    let before = core.reads();
    let (second, files) = run_pass(&core, "job-1", 1, 400, Some(m)).await;
    assert_eq!(second.end, PassEnd::PassDone, "{}", second.detail);
    assert_eq!(second.source, used(SourceMode::Mapped, None));
    assert_eq!(core.reads(), before, "the resume read nothing over the link");
    // Four of the eight seconds skipped: about half the frames.
    let resumed = side_blocks(&dir, "resumed.mkv", &files).len();
    assert!(resumed > whole / 4 && resumed < whole * 3 / 4, "the resume starts at its seek: {resumed} of {whole} frames");
    w.stop().await;
    assert_eq!(std::fs::read(&src).unwrap(), data);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Names ffmpeg could take for an option, a protocol or a quoted string
/// reach it as one file argument, and nothing else is made beside them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(all(under_test_floor, fixture_has = "rawvideo")),
    ignore = "needs the fixture ffmpeg's rawvideo encoder and an ffmpeg under test at the worker's floor"
)]
async fn hostile_file_names_are_read_as_files() {
    let dir = temp("mapped-names");
    let media = dir.join("-media: 'x'");
    std::fs::create_dir_all(&media).unwrap();
    let src = make_source(&dir, "src.mkv");
    let data = Bytes::from(std::fs::read(&src).unwrap());
    let names = ["-lead.mkv", "-i", "sp ace 'single' \"double\".mkv", "a:b.mkv", "file:x.mkv", "http:x.mkv", "pipe:0", "%d$x;|&.mkv"];
    for n in names {
        std::fs::copy(&src, media.join(n)).unwrap();
    }
    let before = snapshot(&media);
    let core = TestCore::start().await.unwrap();
    core.add_source("src-1", data.clone());
    let w = start_worker(&core, &dir.join("state"), &dir.join("scratch"), true).await;
    for (i, n) in names.iter().enumerate() {
        let job = format!("job-{i}");
        take_job(&core, &job, &data).await;
        let reads = core.reads();
        let (report, _) = run_pass(&core, &job, 0, 0, Some(mapped_source(&media.join(n)).unwrap())).await;
        assert_eq!(report.end, PassEnd::PassDone, "{n}: {}", report.detail);
        assert_eq!(report.source, used(SourceMode::Mapped, None), "{n}");
        assert_eq!(core.reads(), reads, "{n}");
        wait_idle(&core).await;
    }
    w.stop().await;
    assert_eq!(snapshot(&media), before, "nothing made, changed or removed beside the sources");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The worker's clean-ups (a done job, a cancelled pass, a restart's sweep
/// of its scratch) never reach the mapped file or anything beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(all(under_test_floor, fixture_has = "rawvideo")),
    ignore = "needs the fixture ffmpeg's rawvideo encoder and an ffmpeg under test at the worker's floor"
)]
async fn clean_ups_never_touch_the_mapped_file() {
    let dir = temp("mapped-clean");
    let media = dir.join("media");
    std::fs::create_dir_all(media.join("extras")).unwrap();
    let src = make_source(&media, "src.mkv");
    for (n, b) in [("src.nfo", &b"<movie/>"[..]), ("src.mkv.part", b"partial"), ("run-0", b"a file named like a run folder"), ("extras/x.srt", b"1")] {
        std::fs::write(media.join(n), b).unwrap();
    }
    let data = Bytes::from(std::fs::read(&src).unwrap());
    let m = mapped_source(&src).unwrap();
    let before = snapshot(&media);
    let (state, scratch) = (dir.join("state"), dir.join("scratch"));
    let core = TestCore::start().await.unwrap();
    core.add_source("src-1", data.clone());
    let w = start_worker(&core, &state, &scratch, true).await;

    // A done pass: the job's folders are removed.
    take_job(&core, "job-1", &data).await;
    let (r, _) = run_pass(&core, "job-1", 0, 0, Some(m.clone())).await;
    assert_eq!((r.end, r.source.clone()), (PassEnd::PassDone, used(SourceMode::Mapped, None)), "{}", r.detail);
    wait_idle(&core).await;

    // A pass cancelled while ffmpeg runs: the job is dropped.
    take_job(&core, "job-2", &data).await;
    core.hold_blocks(true);
    core.push(
        &Push::Pass {
            menu_language: None,
            early_previews: false,
            title: None,
            job: "job-2".into(),
            run: 0,
            spec: Box::new(spec(0)),
            keep_from: None,
            mapped: Some(m.clone()),
            resume: None,
        },
        &[],
    )
    .await
    .unwrap();
    core.wait_for(LIMIT, |e| matches!(e, Event::BlockHeld { .. }).then_some(())).await.expect("a held block");
    core.push(&Push::Cancel { job: "job-2".into() }, &[]).await.unwrap();
    core.hold_blocks(false);
    // The worker takes pushes in order: the next job's report comes after
    // the cancelled job's folders are gone.
    take_job(&core, "job-3", &data).await;
    let (r, _) = run_pass(&core, "job-3", 0, 0, None).await;
    assert_eq!(r.end, PassEnd::PassDone, "{}", r.detail);
    w.stop().await;

    // A restart sweeps run folders and the folders of jobs the core no
    // longer lists.
    core.set_retain(vec![]);
    let w = start_worker(&core, &state, &scratch, false).await;
    take_job(&core, "job-4", &data).await;
    let (r, _) = run_pass(&core, "job-4", 0, 0, Some(m)).await;
    assert_eq!(r.end, PassEnd::PassDone, "{}", r.detail);
    w.stop().await;
    assert_eq!(snapshot(&media), before, "the mapped file and everything beside it are as they were");
    let _ = std::fs::remove_dir_all(&dir);
}
