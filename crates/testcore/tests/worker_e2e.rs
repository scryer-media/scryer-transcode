//! The real worker against the reference core: a composed single pass end
//! to end, and a job held across a dropped link and a worker restart. The
//! worker runs the ffmpeg under test; the source comes from the fixture
//! ffmpeg (see `scryer_transcode_testcore::fixture`).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use scryer_transcode_command::{Decode, PassSpec};
use scryer_transcode_link::api::{Target, UNIT};
use scryer_transcode_link::crc64;
use scryer_transcode_link::enrol::Enrolment;
use scryer_transcode_link::log::Level;
use scryer_transcode_link::messages::{EjectReason, EjectRefusal, JobRefusal, Notice, PassEnd, PassReport, PrefetchUnit, Push};
use scryer_transcode_testcore::compose::*;
use scryer_transcode_testcore::facts::SourceFacts;
use scryer_transcode_testcore::fixture::*;
use scryer_transcode_testcore::server::{Event, TestCore};
use scryer_transcode_testcore::standin::disc_ffmpeg_of;
use scryer_transcode_worker::config::WorkerConfig;
use scryer_transcode_worker::logging::Logger;
use scryer_transcode_worker::worker::Worker;
use tokio_util::sync::CancellationToken;

mod common;
use common::scratch_let_go;

const LIMIT: Duration = Duration::from_secs(180);

struct Composed {
    src: PathBuf,
    /// The side stream's codecs.
    side: Vec<&'static str>,
    spec: PassSpec,
    /// First frame of each segment, in ms.
    want: Vec<i64>,
}

/// The pass to run.
fn compose(dir: &Path) -> Composed {
    require(&["libx264", "ac3"], &[]);
    let encoder = video_encoder_under_test();
    // Opus when the ffmpeg under test has its encoder, else the audio copied.
    let (audio, side) = if missing(&[], &["libopus"]).is_empty() {
        (AudioMode::Opus, vec!["opus"])
    } else {
        eprintln!("the ffmpeg under test has no libopus encoder: the audio is copied, not encoded to Opus");
        (AudioMode::Copy, vec!["ac3"])
    };
    eprintln!("encoding with {encoder:?}");
    let src = av_source(dir, "src", &["-c:a", "ac3", "-b:a", "192k"], 48000, "mkv");
    let source = SourceFacts::read(&src).unwrap();
    let frames = source.frames().unwrap();
    let preset = Preset { quality: quality(encoder), encoder, decode: Decode::Software, audio, video_copy: false };
    let shape = Shape::from_facts(&source, &preset).unwrap();
    let opus = shape.side.iter().find(|t| t.kind == SideKind::Opus).map(|t| OpusFacts::new(&source, t.source_index).unwrap());
    let per = 50;
    let b = boundaries(&frames, per);
    let ms = |t: i64| (frames.seconds(t) * 1000.0).round() as i64;
    let want = (0..=b.len()).map(|j| ms(frames.pts[j * per])).collect();
    let origin = segment_origin(&frames, &b, 0);
    let spec = pass_args(&preset, &shape, &b, origin, &Restart::first(&shape), opus.as_ref()).unwrap();
    Composed { src, side, spec, want }
}

async fn start_worker(core: &TestCore, state: &Path, scratch: &Path, enrol: bool, cache_units: usize) -> (Arc<Worker>, CancellationToken) {
    let (w, shutdown) = new_worker(core, state, scratch, enrol.then(|| core.enrolment()), cache_units).await;
    let r = w.clone();
    tokio::spawn(async move { r.run().await });
    (w, shutdown)
}

/// A worker that will dial `core`, given `enrol` as its enrolment string.
async fn new_worker(core: &TestCore, state: &Path, scratch: &Path, enrol: Option<String>, cache_units: usize) -> (Arc<Worker>, CancellationToken) {
    let mut cfg = WorkerConfig::new(state.into(), scratch.into(), ffmpeg_under_test().unwrap());
    cfg.enrol = enrol;
    cfg.core = Some(core.addr.to_string());
    cfg.scratch_floor_bytes = 0;
    cfg.cache_units = cache_units;
    cfg.nice = false;
    cfg.intervals.heartbeat = Duration::from_millis(200);
    let shutdown = CancellationToken::new();
    let w = Worker::new(cfg, Logger::stderr(Level::Warn), shutdown.clone()).await.expect("worker");
    (w, shutdown)
}

fn job_push(handle: &str, data: &Bytes) -> (Push, Vec<u8>) {
    // The head unit pre-fetched, as a core pins the container header.
    let head = data.slice(..(UNIT as usize).min(data.len()));
    let unit = PrefetchUnit { index: 0, len: head.len() as u32, crc: crc64(&head) };
    (
        Push::Job {
            title: None,
            kept: None,
            resource: None,
            drive: None,
            job: "job-1".into(),
            handle: handle.into(),
            size: data.len() as u64,
            prefetch: vec![unit],
            slice_units: Some(4),
        },
        head.to_vec(),
    )
}

/// Runs `run` and collects its uploads and report.
async fn run_pass(core: &TestCore, c: &Composed, run: u32, keep_from: Option<u64>) -> (Box<PassReport>, Vec<(Target, Vec<u8>)>) {
    let pass = Push::Pass {
        menu_language: None,
        early_previews: false,
        job: "job-1".into(),
        run,
        spec: Box::new(c.spec.clone()),
        keep_from,
        mapped: None,
        resume: None,
        title: None,
    };
    core.push(&pass, &[]).await.unwrap();
    let mut files = vec![];
    let report = core
        .wait_for(LIMIT, |e| match e {
            Event::Uploaded { target, data, .. } => {
                files.push((target, data));
                None
            }
            Event::Report { run: r, report, .. } if r == run => Some(report),
            _ => None,
        })
        .await
        .expect("a report");
    (report, files)
}

/// First video timestamp of each uploaded segment, in ms.
fn segment_starts(dir: &Path, files: &[(Target, Vec<u8>)]) -> Vec<i64> {
    let mut segs: Vec<(u32, &Vec<u8>)> = files
        .iter()
        .filter_map(|(t, d)| match t {
            Target::Video { index, .. } => Some((*index, d)),
            _ => None,
        })
        .collect();
    segs.sort_by_key(|s| s.0);
    segs.iter()
        .map(|(i, d)| {
            let p = dir.join(format!("seg{i}.mkv"));
            std::fs::write(&p, d).unwrap();
            mkv_blocks(&p).iter().map(|b| b.1).min().unwrap()
        })
        .collect()
}

/// The side stream's codecs, as mediaprobe reads them.
fn side_codecs(dir: &Path, files: &[(Target, Vec<u8>)]) -> Vec<String> {
    let side = &files.iter().find(|(t, _)| matches!(t, Target::Side { .. })).expect("a side stream").1;
    let p = dir.join("side.mkv");
    std::fs::write(&p, side).unwrap();
    let d = mediaprobe::probe(&p).unwrap();
    d.streams.iter().map(|s| s.codec.as_ref().map(|c| c.as_str().to_string()).unwrap_or_default()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(all(under_test_floor, under_test_video, fixture_has = "libx264", fixture_has = "ac3")),
    ignore = "needs the fixture ffmpeg's libx264 and ac3 encoders, and an ffmpeg under test at the worker's floor with a video encoder (libx265, libsvtav1, hevc_videotoolbox, hevc_nvenc or av1_nvenc, or SCRYER_TX_E2E_ENCODER)"
)]
async fn navigation_finishes_while_the_encoder_is_uploading() {
    use scryer_transcode_command::PassKind;
    use scryer_transcode_link::checkin::{DriveState, JobState};
    use scryer_transcode_link::messages::DriveSource;

    let dir = temp("e2e-navigation");
    let slot = dir.join("slot");
    let c = compose(&dir);
    let data = Bytes::from(std::fs::read(&c.src).unwrap());
    let core = TestCore::start().await.unwrap();
    core.add_source("src-1", data.clone());
    // The encode is real; the drive's pass is taken from Scryer's build alone.
    let ffmpeg = disc_ffmpeg_of(&dir, &ffmpeg_under_test().unwrap());
    let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), ffmpeg);
    cfg.optical.reading = scryer_transcode_worker::config::DiscReading::On;
    cfg.optical.fake = Some(slot.clone());
    cfg.enrol = Some(core.enrolment());
    cfg.core = Some(core.addr.to_string());
    cfg.scratch_floor_bytes = 0;
    let stop = CancellationToken::new();
    let worker = Worker::new(cfg, Logger::stderr(Level::Warn), stop.clone()).await.unwrap();
    let runner = tokio::spawn(worker.clone().run());
    tokio::time::timeout(LIMIT, async {
        let empty = core
            .wait_for(LIMIT, |e| match e {
                Event::CheckIn(c) if c.ffmpeg.does_disc_and_menu_work() => c.optical?.drives.into_iter().find(|d| d.state == DriveState::Empty),
                _ => None,
            })
            .await
            .expect("empty drive");
        core.hold_job("job-1");
        let (job, att) = job_push("src-1", &data);
        core.push(&job, &att).await.unwrap();
        core.push(
            &Push::Pass {
                menu_language: None,
                early_previews: false,
                title: None,
                job: "job-1".into(),
                run: 1,
                spec: Box::new(c.spec),
                keep_from: None,
                mapped: None,
                resume: None,
            },
            &[],
        )
        .await
        .unwrap();
        core.wait_for(LIMIT, |e| matches!(e, Event::BlockHeld { job, .. } if job == "job-1").then_some(())).await.expect("encode uploading");

        let payload = vec![0x2a; scryer_transcode_link::api::UPLOAD_BLOCK + 1];
        let mut generation = empty.generation;
        let mut first = None;
        for n in 0..2 {
            let fixture = dir.join(format!("disc-{n}"));
            std::fs::create_dir_all(fixture.join("BDMV/STREAM")).unwrap();
            std::fs::write(fixture.join("BDMV/index.bdmv"), &payload).unwrap();
            std::fs::write(fixture.join("BDMV/STREAM/00001.m2ts"), b"stream").unwrap();
            if n == 1 {
                std::fs::rename(&slot, dir.join("removed")).unwrap();
            }
            std::fs::rename(fixture, &slot).unwrap();
            core.push(&Push::Recheck, &[]).await.unwrap();
            generation = core
                .wait_for(LIMIT, |e| match e {
                    Event::CheckIn(c) => c
                        .optical?
                        .drives
                        .into_iter()
                        .find(|d| d.id == empty.id && d.state == DriveState::Ready && d.generation != generation)
                        .map(|d| d.generation),
                    _ => None,
                })
                .await
                .expect("new insertion while encoding");
            first.get_or_insert(generation);
        }
        let drive_job = |job: &str, generation| Push::Job {
            title: None,
            kept: None,
            job: job.into(),
            handle: String::new(),
            size: 0,
            prefetch: vec![],
            slice_units: None,
            resource: Some(format!("drive:{}", empty.id)),
            drive: Some(DriveSource { drive: empty.id.clone(), generation, fingerprint: None }),
        };
        let navigation = |job: &str, run| Push::Pass {
            menu_language: None,
            early_previews: false,
            title: None,
            job: job.into(),
            run,
            keep_from: None,
            mapped: None,
            resume: None,
            spec: Box::new(PassSpec {
                kind: PassKind::DiscNavigation,
                source: None,
                threads: None,
                video: None,
                tracks: vec![],
                covers: false,
                attachments: false,
                audio_arguments: vec![],
                compare: None,
                length_us: None,
                disc_read: None,
                title_read: None,
                range_read: None,
                stills: None,
                preview_clip: None,
                menu_text: None,
            }),
        };
        core.push(&drive_job("stale", first.unwrap()), &[]).await.unwrap();
        core.push(&navigation("stale", 1), &[]).await.unwrap();
        let stale = core
            .wait_for(LIMIT, |e| match e {
                Event::Report { job, run: 1, report } if job == "stale" => Some(report.end),
                Event::Uploaded { job, .. } if job == "stale" => panic!("navigation ran on the wrong disc"),
                _ => None,
            })
            .await
            .expect("stale drive refusal");
        assert_eq!(stale, PassEnd::PassDiscChanged);
        core.push(&Push::Cancel { job: "stale".into() }, &[]).await.unwrap();
        core.push(&drive_job("nav", generation), &[]).await.unwrap();
        core.push(&Push::Eject { drive: empty.id.clone(), generation, request: "busy".into() }, &[]).await.unwrap();
        let eject = core
            .wait_for(LIMIT, |e| match e {
                Event::Notice(Notice::Ejected { request, ok, reason }) if request == "busy" => Some((ok, reason)),
                _ => None,
            })
            .await
            .expect("busy drive refusal");
        assert_eq!(eject, (false, Some(EjectReason::Refused(EjectRefusal::DriveBusy))));
        let status = worker.status().await;
        assert_eq!(status.job, JobState::Running { job: "job-1".into(), run: Some(1) });
        assert!(status.jobs.contains(&JobState::Running { job: "nav".into(), run: None }));
        core.push(&navigation("nav", 2), &[]).await.unwrap();
        let frame = core
            .wait_for(LIMIT, |e| match e {
                Event::Uploaded { job, target: Target::Navigation { run: 2 }, data } if job == "nav" => Some(data),
                Event::Report { job, report, .. } if job == "nav" => panic!("navigation failed: {:?}", report.end),
                _ => None,
            })
            .await
            .expect("navigation upload");
        let prefix = 4 + u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize;
        assert_eq!(&frame[prefix..], &payload);
        let manifest: serde_json::Value = serde_json::from_slice(&frame[4..prefix]).unwrap();
        assert_eq!(manifest[0]["path"], "BDMV/STREAM/00001.m2ts");
        assert_eq!(manifest[0]["length"], 6);
        assert!(manifest[0]["blake3"].is_null());
        assert_eq!(manifest[1]["path"], "BDMV/index.bdmv");
        assert_eq!(manifest[1]["blake3"].as_array().unwrap().len(), 32);
        let report = core
            .wait_for(LIMIT, |e| match e {
                Event::Report { job, run: 2, report } if job == "nav" => Some(report),
                _ => None,
            })
            .await
            .expect("navigation report");
        assert_eq!(report.end, PassEnd::PassDone);
        assert!(report.ran.is_none() && report.source.is_none());
        assert_eq!(worker.status().await.job, status.job);
        core.hold_blocks(false);
        let end = core
            .wait_for(LIMIT, |e| match e {
                Event::Report { job, run: 1, report } if job == "job-1" => Some(report.end),
                _ => None,
            })
            .await
            .expect("encoder report");
        assert_eq!(end, PassEnd::PassDone);
        stop.cancel();
        runner.await.unwrap().unwrap();
    })
    .await
    .expect("worker completed both jobs");
    drop(worker);
    assert_eq!(std::fs::read(slot.join("BDMV/index.bdmv")).unwrap(), vec![0x2a; scryer_transcode_link::api::UPLOAD_BLOCK + 1]);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(all(under_test_floor, under_test_video, fixture_has = "libx264", fixture_has = "ac3")),
    ignore = "needs the fixture ffmpeg's libx264 and ac3 encoders, and an ffmpeg under test at the worker's floor with a video encoder (libx265, libsvtav1, hevc_videotoolbox, hevc_nvenc or av1_nvenc, or SCRYER_TX_E2E_ENCODER)"
)]
async fn a_composed_pass_runs_end_to_end() {
    let dir = temp("e2e");
    let c = compose(&dir);
    let data = Bytes::from(std::fs::read(&c.src).unwrap());
    let core = TestCore::start().await.unwrap();
    core.add_source("src-1", data.clone());
    let (_w, stop) = start_worker(&core, &dir.join("state"), &dir.join("scratch"), true, 1024).await;

    let checkin = core.wait_for(LIMIT, |e| if let Event::CheckIn(c) = e { Some(c) } else { None }).await.expect("a check-in");
    assert!(checkin.ffmpeg.found, "the check-in reports the ffmpeg it found");
    assert!(!checkin.ffmpeg.capabilities.encoders.is_empty() && !checkin.ffmpeg.capabilities.decoders.is_empty(), "and what it lists");
    eprintln!("check-in: {checkin:#?}");
    let (job, att) = job_push("src-1", &data);
    core.push(&job, &att).await.unwrap();
    // A second job while one is held is refused up the control stream,
    // naming both jobs; its pass is answered at once as not held, and
    // nothing of it runs. The held job is not affected.
    let other = Push::Job {
        title: None,
        kept: None,
        resource: None,
        drive: None,
        job: "job-2".into(),
        handle: "src-1".into(),
        size: data.len() as u64,
        prefetch: vec![],
        slice_units: None,
    };
    core.push(&other, &[]).await.unwrap();
    core.push(
        &Push::Pass {
            menu_language: None,
            early_previews: false,
            title: None,
            job: "job-2".into(),
            run: 7,
            spec: Box::new(c.spec.clone()),
            keep_from: None,
            mapped: None,
            resume: None,
        },
        &[],
    )
    .await
    .unwrap();
    // The refusal and the report travel on different streams; either may come first.
    let (mut refusal, mut stray) = (None, None);
    core.wait_for(LIMIT, |e| {
        match e {
            Event::Notice(n) => refusal = Some(n),
            Event::Report { run: 7, report, .. } => stray = Some(report),
            _ => {}
        }
        (refusal.is_some() && stray.is_some()).then_some(())
    })
    .await
    .expect("a refusal and a report");
    assert_eq!(refusal.unwrap(), Notice::JobRefused { job: "job-2".into(), reason: JobRefusal::WorkerHoldsAnother, held: Some("job-1".into()) });
    assert_eq!(stray.unwrap().end, PassEnd::PassNotHeld);
    let (report, files) = run_pass(&core, &c, 0, None).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    eprintln!("pass: {:?} in {} ms, {} uploads", report.end, report.wall_ms, files.len());
    assert_eq!(segment_starts(&dir, &files), c.want, "every segment starts on its boundary frame");
    assert_eq!(side_codecs(&dir, &files), c.side);
    assert!(report.cache.served_bytes >= data.len() as u64 - UNIT);
    let hb = core.wait_for(LIMIT, |e| if let Event::Heartbeat(h) = e { Some(h) } else { None }).await;
    assert!(hb.is_some(), "heartbeats keep coming");
    stop.cancel();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The core does not accept the first report, so the worker keeps the job;
/// the link drops and the worker process restarts. The new process lists
/// its spill, the core vouches for it with the CRCs it served, and the
/// pass runs again reading less from the core.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(all(under_test_floor, under_test_video, fixture_has = "libx264", fixture_has = "ac3")),
    ignore = "needs the fixture ffmpeg's libx264 and ac3 encoders, and an ffmpeg under test at the worker's floor with a video encoder (libx265, libsvtav1, hevc_videotoolbox, hevc_nvenc or av1_nvenc, or SCRYER_TX_E2E_ENCODER)"
)]
async fn spill_outlives_the_link_and_the_process() {
    let dir = temp("e2e-restart");
    let c = compose(&dir);
    let data = Bytes::from(std::fs::read(&c.src).unwrap());
    let (state, scratch) = (dir.join("state"), dir.join("scratch"));
    let core = TestCore::start().await.unwrap();
    core.add_source("src-1", data.clone());
    core.set_retain(vec!["job-1".into()]);
    core.refuse_reports(true);
    // A RAM cap far below the source: holding from byte 0 spills the rest.
    let (w, stop) = start_worker(&core, &state, &scratch, true, 2).await;
    let (job, att) = job_push("src-1", &data);
    core.push(&job, &att).await.unwrap();
    let (first, _) = run_pass(&core, &c, 0, Some(0)).await;
    assert_eq!(first.end, PassEnd::PassDone, "{}", first.detail);
    let reads_first = core.reads();
    assert!(first.cache.peak_spill_bytes > 0, "the hold spilled: {:?}", first.cache);

    core.drop_link();
    stop_worker(w, stop, &scratch).await;
    let (_w, stop) = start_worker(&core, &state, &scratch, false, 2).await;
    // Only now, with the old worker gone (it let go of the scratch
    // folder), may a report end the job: a report of the first run still being
    // sent would otherwise end it, and the core would forget the CRCs that
    // vouch for the spill.
    core.refuse_reports(false);
    core.push(&job, &att).await.unwrap();
    let crcs = core.wait_for(LIMIT, |e| if let Event::Crcs { asked, known, .. } = e { Some((asked, known)) } else { None }).await;
    let (asked, known) = crcs.expect("a CRC exchange");
    assert!(asked > 0 && known);
    let (second, files) = run_pass(&core, &c, 1, Some(0)).await;
    assert_eq!(second.end, PassEnd::PassDone, "{}", second.detail);
    let reads_second = core.reads() - reads_first;
    eprintln!("first run: {reads_first} reads; after the restart: {reads_second} reads; cache {:?}", second.cache);
    assert!(second.cache.kept_units > 0 && second.cache.kept_served_bytes > 0, "{:?}", second.cache);
    assert_eq!((second.cache.crc_dropped, second.cache.unvouched), (0, 0));
    assert!(reads_second < reads_first);
    assert_eq!(segment_starts(&dir, &files), c.want);
    stop.cancel();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The next connection `core` accepts: whether the worker enrolled on it.
async fn next_connection(core: &TestCore) -> bool {
    core.wait_for(LIMIT, |e| if let Event::Connected(a) = e { Some(a.enrolled_now) } else { None }).await.expect("a connection")
}

/// Stops a worker and waits until it has let go of the scratch folder, so
/// the next one can start. It does not redial once told to stop.
async fn stop_worker(w: Arc<Worker>, stop: CancellationToken, scratch: &Path) {
    stop.cancel();
    drop(w);
    scratch_let_go(scratch, LIMIT).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(not(under_test_found), ignore = "needs an ffmpeg under test")]
async fn an_enrolled_worker_ignores_the_string_it_enrolled_with() {
    let dir = temp("e2e-reenrol-same");
    let (state, scratch) = (dir.join("state"), dir.join("scratch"));
    let core = TestCore::start().await.unwrap();
    let (w, stop) = start_worker(&core, &state, &scratch, true, 2).await;
    assert!(next_connection(&core).await, "the first connection enrols");
    stop_worker(w, stop, &scratch).await;
    let (_w, stop) = start_worker(&core, &state, &scratch, true, 2).await;
    assert!(!next_connection(&core).await, "the same string again: connected with the saved key, not enrolled again");
    stop.cancel();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(not(under_test_found), ignore = "needs an ffmpeg under test")]
async fn a_new_enrolment_string_enrols_the_worker_again() {
    let dir = temp("e2e-reenrol-new");
    let (state, scratch) = (dir.join("state"), dir.join("scratch"));
    let first = TestCore::start().await.unwrap();
    let (w, stop) = start_worker(&first, &state, &scratch, true, 2).await;
    assert!(next_connection(&first).await);
    stop_worker(w, stop, &scratch).await;
    // Another core's string: the worker enrols there and pins its key.
    let second = TestCore::start().await.unwrap();
    let (w, stop) = start_worker(&second, &state, &scratch, true, 2).await;
    assert!(next_connection(&second).await, "enrolled with the second core");
    stop_worker(w, stop, &scratch).await;
    let (_w, stop) = start_worker(&second, &state, &scratch, true, 2).await;
    assert!(!next_connection(&second).await, "the second string is now the one it enrolled with");
    stop.cancel();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(not(under_test_found), ignore = "needs an ffmpeg under test")]
async fn a_refused_new_string_stops_the_worker() {
    let dir = temp("e2e-reenrol-refused");
    let (state, scratch) = (dir.join("state"), dir.join("scratch"));
    let core = TestCore::start().await.unwrap();
    let (w, stop) = start_worker(&core, &state, &scratch, true, 2).await;
    assert!(next_connection(&core).await);
    stop_worker(w, stop, &scratch).await;
    let saved = std::fs::read(state.join("enrol.mac")).unwrap();
    // A different string for the same core, with a token it does not know.
    let mut other = Enrolment::parse(&core.enrolment()).unwrap();
    other.token = "not-the-token".into();
    let (w, stop) = new_worker(&core, &state, &scratch, Some(other.encode()), 2).await;
    let r = tokio::time::timeout(LIMIT, w.run()).await.expect("the worker stops");
    assert!(r.is_err(), "a refused enrolment string is an error, not a fall back to the saved enrolment");
    // Its background tasks let go of the scratch folder once told to stop.
    stop.cancel();
    scratch_let_go(&scratch, LIMIT).await;
    // The saved enrolment is untouched: the string it was made with still connects.
    assert_eq!(std::fs::read(state.join("enrol.mac")).unwrap(), saved);
    let (_w, stop) = start_worker(&core, &state, &scratch, true, 2).await;
    assert!(!next_connection(&core).await);
    stop.cancel();
    let _ = std::fs::remove_dir_all(&dir);
}
