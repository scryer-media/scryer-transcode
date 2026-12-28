//! One worker through a whole disc import, against the reference core: it
//! checks in with the fake drive and its readers, holds the key files it is
//! handed, lists the disc, reads every stream file up as it was listed,
//! makes a contact sheet and a clip from what it read when the ffmpeg under
//! test can, and ejects the disc.

use std::fs;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use scryer_transcode_command::{DiscFile, DiscRead, PassKind, PassSpec, PreviewClip, ReaderKind, Source, SourceFormat, Stills};
use scryer_transcode_link::api::{Target, UNIT, UPLOAD_BLOCK};
use scryer_transcode_link::checkin::DriveState;
use scryer_transcode_link::crc64;
use scryer_transcode_link::messages::{DriveSource, Notice, PassEnd, PassReport, PrefetchUnit, Push, ReaderAttempt};
use scryer_transcode_testcore::avif::Avif;
use scryer_transcode_testcore::fixture::{av_source, ffmpeg_under_test, temp};
use scryer_transcode_testcore::server::{Event, TestCore};
use scryer_transcode_testcore::standin::{disc_ffmpeg, disc_ffmpeg_of};
use scryer_transcode_worker::config::WorkerConfig;
use scryer_transcode_worker::fsx::WORK_DIR;
use scryer_transcode_worker::logging::Logger;
use scryer_transcode_worker::worker::Worker;
use tokio_util::sync::CancellationToken;

const LIMIT: Duration = Duration::from_secs(180);
const S: u64 = 1_000_000;
const FIRST: &str = "BDMV/STREAM/00001.m2ts";
const SECOND: &str = "BDMV/STREAM/00002.m2ts";

/// What the stills and clip passes need, and whether this build has it: the
/// fixture ffmpeg makes the source, the ffmpeg under test makes the
/// previews.
const PREVIEW_NEEDS: &[(&str, bool)] = &[
    ("the fixture ffmpeg's libx264 encoder", cfg!(fixture_has = "libx264")),
    ("the fixture ffmpeg's ac3 encoder", cfg!(fixture_has = "ac3")),
    ("an ffmpeg under test at the worker's floor", cfg!(under_test_floor)),
    ("the libaom-av1 encoder", cfg!(under_test_has = "libaom-av1")),
    ("the rawvideo encoder", cfg!(under_test_has = "rawvideo")),
    ("the libx264 encoder", cfg!(under_test_has = "libx264")),
    ("the aac encoder", cfg!(under_test_has = "aac")),
    ("the select filter", cfg!(under_test_filter = "select")),
    ("the tile filter", cfg!(under_test_filter = "tile")),
    ("the concat filter", cfg!(under_test_filter = "concat")),
    ("the scale filter", cfg!(under_test_filter = "scale")),
    ("the format filter", cfg!(under_test_filter = "format")),
    ("the image2 muxer", cfg!(under_test_muxer = "image2")),
    ("the avif muxer", cfg!(under_test_muxer = "avif")),
    ("the matroska muxer", cfg!(under_test_muxer = "matroska")),
];

fn spec(kind: PassKind) -> PassSpec {
    PassSpec {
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
        disc_read: None,
        title_read: None,
        range_read: None,
        stills: None,
        preview_clip: None,
        menu_text: None,
    }
}

fn drive_job(id: &str, source: DriveSource) -> Push {
    Push::Job {
        title: None,
        kept: None,
        job: id.into(),
        resource: Some(format!("drive:{}", source.drive)),
        drive: Some(source),
        handle: String::new(),
        size: 0,
        prefetch: vec![],
        slice_units: None,
    }
}

fn pass(job: &str, run: u32, spec: PassSpec) -> Push {
    Push::Pass {
        menu_language: None,
        early_previews: false,
        title: None,
        job: job.into(),
        run,
        keep_from: None,
        mapped: None,
        resume: None,
        spec: Box::new(spec),
    }
}

/// Every upload of `job` until its report.
async fn uploads_until_report(core: &TestCore, job: &str) -> (Box<PassReport>, Vec<(Target, Vec<u8>)>) {
    let mut uploads = Vec::new();
    let report = core
        .wait_for(LIMIT, |e| match e {
            Event::Uploaded { job: j, target, data } if j == job => {
                uploads.push((target, data));
                None
            }
            Event::Report { job: j, report, .. } if j == job => Some(report),
            Event::Parked { report, .. } => panic!("a job was parked: {report:?}"),
            _ => None,
        })
        .await
        .expect("a report");
    (report, uploads)
}

/// A check-in with no job held and the drive ready: the drive takes the next
/// job. The worker frees it only once the core has accepted the last job's
/// report. Call it after `wait_taken` for that job, so that a check-in from
/// before the job cannot answer.
async fn released(core: &TestCore) {
    core.wait_for(LIMIT, |e| match e {
        Event::CheckIn(c) if c.status.jobs.is_empty() && c.optical.as_ref()?.drives.iter().any(|d| d.state == DriveState::Ready) => Some(()),
        _ => None,
    })
    .await
    .expect("the pass released its drive");
}

/// A preview pass over `data`, a job of its own on the preview resource, which
/// is free again when this returns.
async fn preview(core: &TestCore, job: &str, data: &Bytes, spec: PassSpec) -> Vec<(Target, Vec<u8>)> {
    core.add_source(&format!("src-{job}"), data.clone());
    let head = data.slice(..(UNIT as usize).min(data.len()));
    let unit = PrefetchUnit { index: 0, len: head.len() as u32, crc: crc64(&head) };
    let push = Push::Job {
        title: None,
        kept: None,
        resource: Some("preview".into()),
        drive: None,
        job: job.into(),
        handle: format!("src-{job}"),
        size: data.len() as u64,
        prefetch: vec![unit],
        slice_units: Some(4),
    };
    core.push(&push, &head).await.unwrap();
    core.wait_taken(LIMIT, job).await.expect("the preview job is held");
    core.push(&pass(job, 1, spec), &[]).await.unwrap();
    let (report, uploads) = uploads_until_report(core, job).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    core.wait_released(LIMIT, job).await.expect("the preview resource is free");
    uploads
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disc_is_checked_in_keyed_listed_read_previewed_and_ejected() {
    let dir = temp("optical-flow");
    let lacks: Vec<&str> = PREVIEW_NEEDS.iter().filter(|(_, has)| !has).map(|(need, _)| *need).collect();
    let can_preview = lacks.is_empty();
    // The synthetic disc: an index and two stream files, the first a
    // playable transport stream when the fixture ffmpeg can make one.
    let slot = dir.join("slot");
    let streams = slot.join("BDMV/STREAM");
    fs::create_dir_all(&streams).unwrap();
    fs::write(slot.join("BDMV/index.bdmv"), b"navigation").unwrap();
    let first = if can_preview {
        fs::read(av_source(&dir, "playable", &["-c:a", "ac3", "-b:a", "192k"], 48000, "ts")).unwrap()
    } else {
        vec![0x47; 2 * UPLOAD_BLOCK + 3]
    };
    let second = b"second stream".to_vec();
    fs::write(slot.join(FIRST), &first).unwrap();
    fs::write(slot.join(SECOND), &second).unwrap();

    let core = TestCore::start().await.unwrap();
    let scratch = dir.join("scratch");
    let ffmpeg = ffmpeg_under_test().filter(|_| can_preview).map_or_else(|| disc_ffmpeg(&dir), |real| disc_ffmpeg_of(&dir, &real));
    let mut cfg = WorkerConfig::new(dir.join("state"), scratch.clone(), ffmpeg);
    cfg.optical.reading = scryer_transcode_worker::config::DiscReading::On;
    cfg.optical.fake = Some(slot.clone());
    cfg.scratch_floor_bytes = 0;
    cfg.cache_units = 16;
    cfg.nice = false;
    cfg.intervals.heartbeat = Duration::from_millis(200);
    cfg.core = Some(core.addr.to_string());
    cfg.enrol = Some(core.enrolment());
    let stop = CancellationToken::new();
    let worker: Arc<Worker> = Worker::new(cfg, Logger::quiet(), stop.clone()).await.unwrap();
    let runner = tokio::spawn(worker.clone().run());

    // Check-in: the drive, ready, and the reader.
    let drive = core
        .wait_for(LIMIT, |e| match e {
            Event::CheckIn(c) if c.ffmpeg.does_disc_and_menu_work() => {
                let optical = c.optical?;
                let reader = optical.readers.iter().find(|r| r.kind == ReaderKind::FreeMkv)?;
                assert!(reader.ready);
                assert_eq!(reader.version.as_deref(), Some("synthetic-fixture"));
                optical.drives.into_iter().find(|d| d.state == DriveState::Ready)
            }
            _ => None,
        })
        .await
        .expect("the drive checked in ready");

    // Key files: handed, verified, held, and named in the next check-in.
    let key = Bytes::from_static(b"; synthetic key file\n");
    core.announce_key_files(&[("k-1", key.clone())]).await.unwrap();
    let held = core
        .wait_for(LIMIT, |e| match e {
            Event::Notice(Notice::KeyFilesHeld { ids }) => Some(ids),
            _ => None,
        })
        .await
        .expect("the key files are answered");
    assert_eq!(held, ["k-1"]);
    let keys = scratch.join(WORK_DIR).join("keys");
    let kept: Vec<Vec<u8>> = fs::read_dir(&keys).unwrap().map(|e| fs::read(e.unwrap().path()).unwrap()).collect();
    assert_eq!(kept, [key.to_vec()]);
    core.drop_link();
    core.wait_for(LIMIT, |e| match e {
        Event::CheckIn(c) if c.key_files_held.as_deref() == Some(&["k-1".to_string()][..]) => Some(()),
        _ => None,
    })
    .await
    .expect("the check-in names the held key file");

    // Navigation: the listing, with every file at its length.
    let mut source = DriveSource { drive: drive.id.clone(), generation: drive.generation, fingerprint: None };
    core.push(&drive_job("nav", source.clone()), &[]).await.unwrap();
    core.wait_taken(LIMIT, "nav").await.expect("the navigation job is held");
    core.push(&pass("nav", 1, spec(PassKind::DiscNavigation)), &[]).await.unwrap();
    let frame = core
        .wait_for(LIMIT, |e| match e {
            Event::Uploaded { job, target: Target::Navigation { run: 1 }, data } if job == "nav" => Some(data),
            _ => None,
        })
        .await
        .expect("the navigation listing");
    let nav = scryer_transcode_link::navigation::decode(&frame).unwrap();
    source.fingerprint = Some(nav.fingerprint);
    let listed: Vec<(String, u64)> = nav.entries.iter().map(|e| (e.path.clone(), e.length)).collect();
    for (path, bytes) in [("BDMV/index.bdmv", 10), (FIRST, first.len() as u64), (SECOND, second.len() as u64)] {
        assert!(listed.contains(&(path.to_string(), bytes)), "{path} listed at {bytes}: {listed:?}");
    }
    let end = core
        .wait_for(LIMIT, |e| match e {
            Event::Report { job, run: 1, report } if job == "nav" => Some(report.end),
            _ => None,
        })
        .await
        .expect("the navigation report");
    assert_eq!(end, PassEnd::PassDone);
    released(&core).await;

    // The read: every stream file up as a disc file, in listing order, its
    // bytes and BLAKE3 as on the disc (the core checks the worker's digest
    // of each file before it counts as uploaded).
    let files: Vec<DiscFile> =
        nav.entries.into_iter().filter(|e| e.path.starts_with("BDMV/STREAM/")).map(|e| DiscFile { path: e.path, length: e.length }).collect();
    assert_eq!(files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), [FIRST, SECOND]);
    let mut read = spec(PassKind::DiscRead);
    read.disc_read = Some(DiscRead { readers: vec![ReaderKind::FreeMkv, ReaderKind::MakeMkv], files });
    core.push(&drive_job("read", source.clone()), &[]).await.unwrap();
    core.wait_taken(LIMIT, "read").await.expect("the read job is held");
    core.push(&pass("read", 1, read), &[]).await.unwrap();
    let (report, uploads) = uploads_until_report(&core, "read").await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(report.reader, Some(ReaderKind::FreeMkv));
    let total = (first.len() + second.len()) as u64;
    assert_eq!(report.tried, [ReaderAttempt::new(ReaderKind::FreeMkv, PassEnd::PassDone).having_read(total, total)]);
    assert_eq!(uploads.iter().map(|(t, _)| *t).collect::<Vec<_>>(), [Target::Disc { run: 1, index: 0 }, Target::Disc { run: 1, index: 1 }]);
    for ((_, got), want) in uploads.iter().zip([&first, &second]) {
        assert_eq!(got.len(), want.len());
        assert_eq!(scryer_transcode_link::blake3_digest(got), scryer_transcode_link::blake3_digest(want));
    }
    released(&core).await;

    // Previews of what was read, where the ffmpeg under test can make them.
    if can_preview {
        let data = Bytes::from(uploads[0].1.clone());
        let source = Some(Source { format: SourceFormat::Mpegts, seek_cs: 0, probe: None, video_codec: None });
        let mut stills = PassSpec { source: source.clone(), ..spec(PassKind::Stills) };
        stills.stills = Some(Stills { frames: vec![S, 3 * S, 5 * S, 8 * S], tile: Some(2), width: Some(64), tonemap: None });
        let uploads = preview(&core, "still", &data, stills).await;
        assert_eq!(uploads.iter().map(|(t, _)| *t).collect::<Vec<_>>(), [Target::Still { run: 1, index: 0 }]);
        // Two by two of 64x36.
        let sheet = Avif::still(&uploads[0].1).expect("a still AVIF");
        assert_eq!((sheet.width, sheet.height), (128, 72));
        let mut clip = PassSpec { source, ..spec(PassKind::PreviewClip) };
        clip.preview_clip = Some(PreviewClip { start: 2 * S, length: 3 * S, tonemap: None });
        let uploads = preview(&core, "clip", &data, clip).await;
        assert_eq!(uploads.iter().map(|(t, _)| *t).collect::<Vec<_>>(), [Target::Clip { run: 1 }]);
        assert!(uploads[0].1.windows(4).any(|w| w == b"moov"), "an MP4");
        eprintln!("optical flow: the stills and clip passes ran");
    } else {
        eprintln!("optical flow: the stills and clip passes were skipped: missing {}", lacks.join(", "));
    }

    // Eject: answered, and the fake drive holds the tray open after it. The
    // answer comes on the control stream and the check-in on a request of
    // its own, so either may reach the core first: both are taken from one
    // wait, in whatever order they arrive.
    core.push(&Push::Eject { drive: source.drive.clone(), generation: source.generation, request: "done".into() }, &[]).await.unwrap();
    let (mut answer, mut emptied) = (None, false);
    core.wait_for(LIMIT, |e| {
        match e {
            Event::Notice(Notice::Ejected { request, ok, reason }) if request == "done" => answer = Some((ok, reason)),
            Event::CheckIn(c) if c.optical.as_ref().is_some_and(|o| o.drives.iter().any(|d| d.id == source.drive && d.state == DriveState::Empty)) => {
                emptied = true
            }
            _ => {}
        }
        (answer.is_some() && emptied).then_some(())
    })
    .await
    .unwrap_or_else(|| panic!("the eject is answered ({}) and the drive reports the disc ejected ({emptied})", answer.is_some()));
    let (ok, reason) = answer.expect("the eject is answered");
    assert!(ok, "{reason:?}");
    // The disc itself is untouched.
    assert_eq!(fs::read(slot.join(FIRST)).unwrap(), first);
    assert_eq!(fs::read(slot.join(SECOND)).unwrap(), second);

    stop.cancel();
    runner.await.unwrap().unwrap();
    drop(worker);
    let _ = fs::remove_dir_all(dir);
}
