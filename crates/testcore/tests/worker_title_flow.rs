//! One worker through a disc title read, against the reference core: it
//! checks in able to read titles, scans the disc's titles with a stand-in
//! `makemkvcon`, and reads the requested titles that map to exactly one of
//! the scan's, sending only the MKV the scan named for each, within its
//! request's `max_bytes`, as a title target with its BLAKE3.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Duration;

use scryer_transcode_command::{PassKind, PassSpec, ReaderKind, TitleRead, TitleRequest, TitleSource};
use scryer_transcode_link::api::Target;
use scryer_transcode_link::blake3_digest;
use scryer_transcode_link::checkin::DriveState;
use scryer_transcode_link::chunks::{AcceptedFile, CHUNK, FileDamage, ReadId, Resume};
use scryer_transcode_link::log::{Level, Record};
use scryer_transcode_link::messages::{DriveSource, Notice, PassEnd, PassReport, Push, ReaderAttempt, ReaderPhase, Unreadable};
use scryer_transcode_link::read_cause::{ReadCause, ReadCauseKind};
use scryer_transcode_link::titles::{TitleOutcome, TitleResult, TitleUnmapped};
use scryer_transcode_testcore::chunk_store::Stored;
use scryer_transcode_testcore::fixture::temp;
use scryer_transcode_testcore::server::{Event, TestCore};
use scryer_transcode_testcore::standin::disc_ffmpeg;
use scryer_transcode_worker::config::{FakeReader, KeyHome, MakeMkv, WorkerConfig};
use scryer_transcode_worker::fault;
use scryer_transcode_worker::fsx::WORK_DIR;
use scryer_transcode_worker::logging::Logger;
use scryer_transcode_worker::worker::Worker;
use tokio_util::sync::CancellationToken;

const LIMIT: Duration = Duration::from_secs(180);

/// MakeMKV's scan of the synthetic disc: playlist 1 of clips 1 and 2,
/// clip 2 offered alone (with no size estimate), and playlist 9 of the
/// same clips.
const SCAN: &str = r#"MSG:1005,0,1,"x","%1","x"
TCOUNT:3
TINFO:0,9,0,"0:20:00"
TINFO:0,11,0,"100"
TINFO:0,16,0,"00001.mpls"
TINFO:0,26,0,"1,2"
TINFO:0,27,0,"SYNTH_t00.mkv"
TINFO:1,9,0,"0:10:00"
TINFO:1,16,0,"00002.m2ts"
TINFO:1,26,0,"2"
TINFO:1,27,0,"SYNTH_t01.mkv"
TINFO:2,9,0,"0:20:00"
TINFO:2,16,0,"00009.mpls"
TINFO:2,26,0,"1,2"
TINFO:2,27,0,"SYNTH_t02.mkv"
MSG:5011,0,0,"x","%1"
"#;

const TITLE_ZERO: &[u8] = b"synthetic title zero";

/// A stand-in `makemkvcon` for the drive at `device`: the drive listing,
/// the scan, and title reads that write the title's MKV and a file
/// nobody asked for; title 2's read is refused by the drive. With a file
/// `fail-scan` or `fail-read` beside it, the scan or title 2's read exits 7.
/// With a file `large` there, title 0 is that: it writes the bytes of `there`,
/// waits until something is written to the pipe `go`, writes the rest, and
/// last of all changes the first byte, as a header filled in at the end.
/// Each scan and each title read adds a line to the file `runs` there.
fn stand_in(dir: &std::path::Path, device: &str) -> std::path::PathBuf {
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$3\" = info ]; then\necho 'DRV:0,2,999,12,\"SYNTHETIC DRIVE\",\"SYNTHETIC_DISC\",\"{device}\"'\necho 'TCOUNT:0'\nexit 0\nfi\n\
         if [ \"$4\" = info ]; then\necho scan >> '{d}/runs'\nif [ -e '{d}/fail-scan' ]; then exit 7; fi\ncat <<'EOF'\n{SCAN}EOF\nexit 0\nfi\n\
         if [ \"$5\" = mkv ]; then\necho \"title $7\" >> '{d}/runs'\nif [ \"$7\" = 2 ] && [ -e '{d}/fail-read' ]; then exit 7; fi\n\
         echo 'PRGV:0,0,65536'\nif [ ! -e '{d}/large' ]; then echo 'PRGV:65536,65536,65536'; fi\n\
         if [ \"$7\" = 0 ] && [ -e '{d}/large' ]; then\ncat '{d}/there' > \"$8/SYNTH_t00.mkv\"\necho 'PRGV:32768,32768,65536'\ncat '{d}/go' > /dev/null\n\
         cat '{d}/rest' >> \"$8/SYNTH_t00.mkv\"\nprintf M | dd of=\"$8/SYNTH_t00.mkv\" bs=1 count=1 conv=notrunc 2>/dev/null\nexit 0\nfi\n\
         if [ \"$7\" = 0 ]; then printf '{zero}' > \"$8/SYNTH_t00.mkv\"; fi\n\
         if [ \"$7\" = 1 ]; then printf 'synthetic title one, past its cap' > \"$8/SYNTH_t01.mkv\"; fi\n\
         if [ \"$7\" = 2 ]; then echo 'MSG:3306,0,0,\"x\",\"%1\"'; exit 0; fi\n\
         printf 'not asked for' > \"$8/extra.mkv\"\nexit 0\nfi\nexit 9\n",
        zero = std::str::from_utf8(TITLE_ZERO).unwrap(),
        d = dir.display()
    );
    let exe = dir.join("makemkvcon");
    fs::write(&exe, script).unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    exe
}

fn spec(kind: PassKind, title_read: Option<TitleRead>) -> PassSpec {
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
        title_read,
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

fn pass(job: &str, spec: PassSpec) -> Push {
    Push::Pass {
        menu_language: None,
        early_previews: false,
        title: None,
        job: job.into(),
        run: 1,
        keep_from: None,
        mapped: None,
        resume: None,
        spec: Box::new(spec),
    }
}

fn resumed(job: &str, spec: PassSpec) -> Push {
    Push::Pass {
        menu_language: None,
        early_previews: false,
        title: None,
        job: job.into(),
        run: 1,
        keep_from: None,
        mapped: None,
        resume: Some(Resume { keep_secs: 3600, menu_first: false, hold: false, size_later: false }),
        spec: Box::new(spec),
    }
}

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

/// The worker holds no job: the drive is free for the next one. Call it after
/// `wait_taken` for the last job, so that a check-in from before that job
/// cannot answer.
async fn released(core: &TestCore) {
    core.wait_for(LIMIT, |e| match e {
        Event::CheckIn(c) if c.status.jobs.is_empty() && c.optical.as_ref()?.drives.iter().any(|d| d.state == DriveState::Ready) => Some(()),
        _ => None,
    })
    .await
    .expect("the pass released its drive");
}

fn request(source: TitleSource, clips: &[u32], max_bytes: u64) -> TitleRequest {
    TitleRequest { source, clips: clips.to_vec(), max_bytes }
}

/// A worker with the synthetic disc and the stand-in, and the reference core.
struct Rig {
    core: TestCore,
    slot: std::path::PathBuf,
    source: DriveSource,
    stop: CancellationToken,
    runner: tokio::task::JoinHandle<anyhow::Result<()>>,
}

/// Start both and read the disc's fingerprint.
async fn rig(dir: &std::path::Path) -> Rig {
    let slot = dir.join("slot");
    fs::create_dir_all(slot.join("BDMV/STREAM")).unwrap();
    fs::write(slot.join("BDMV/index.bdmv"), b"navigation").unwrap();
    fs::write(slot.join("BDMV/STREAM/00001.m2ts"), b"first stream").unwrap();
    fs::write(slot.join("BDMV/STREAM/00002.m2ts"), b"second stream").unwrap();
    let home = dir.join("home");
    fs::create_dir_all(home.join(".MakeMKV")).unwrap();
    fs::write(home.join(".MakeMKV/settings.conf"), "app_Key = \"T-synthetic-fixture\"\n").unwrap();
    let exe = stand_in(dir, slot.to_str().unwrap());

    let core = TestCore::start().await.unwrap();
    let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), disc_ffmpeg(dir));
    cfg.optical.reading = scryer_transcode_worker::config::DiscReading::On;
    cfg.optical.fake = Some(slot.clone());
    cfg.optical.fake_readers = Some(vec![FakeReader::new(ReaderKind::MakeMkv)]);
    cfg.optical.fake_title_reader = Some(MakeMkv { executable: exe, home: Some(home), stated_registered: true, keyed: KeyHome::default() });
    cfg.scratch_floor_bytes = 0;
    cfg.nice = false;
    cfg.intervals.heartbeat = Duration::from_millis(200);
    cfg.core = Some(core.addr.to_string());
    cfg.enrol = Some(core.enrolment());
    let stop = CancellationToken::new();
    let worker: Arc<Worker> = Worker::new(cfg, Logger::quiet(), stop.clone()).await.unwrap();
    let runner = tokio::spawn(worker.run());

    // Check-in: MakeMKV, able to read titles.
    let drive = core
        .wait_for(LIMIT, |e| match e {
            Event::CheckIn(c) if c.ffmpeg.does_disc_and_menu_work() => {
                let optical = c.optical?;
                assert!(optical.readers.iter().any(|r| r.kind == ReaderKind::MakeMkv && r.title_read));
                assert!(optical.title_read());
                optical.drives.into_iter().find(|d| d.state == DriveState::Ready)
            }
            _ => None,
        })
        .await
        .expect("the drive checked in ready");

    // The listing gives the disc's fingerprint.
    let mut source = DriveSource { drive: drive.id.clone(), generation: drive.generation, fingerprint: None };
    core.push(&drive_job("nav", source.clone()), &[]).await.unwrap();
    core.wait_taken(LIMIT, "nav").await.expect("the job is held");
    core.push(&pass("nav", spec(PassKind::DiscNavigation, None)), &[]).await.unwrap();
    let (report, uploads) = uploads_until_report(&core, "nav").await;
    assert_eq!(report.end, PassEnd::PassDone);
    source.fingerprint = Some(scryer_transcode_link::navigation::decode(&uploads[0].1).unwrap().fingerprint);

    Rig { core, slot, source, stop, runner }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chosen_titles_are_scanned_mapped_and_only_their_mkvs_sent() {
    let dir = temp("title-flow");
    let Rig { core, slot, source, stop, runner } = rig(&dir).await;

    // The scan: its titles in the report, nothing uploaded.
    released(&core).await;
    core.push(&drive_job("scan", source.clone()), &[]).await.unwrap();
    core.wait_taken(LIMIT, "scan").await.expect("the job is held");
    core.push(&pass("scan", spec(PassKind::DiscTitleScan, None)), &[]).await.unwrap();
    let (report, uploads) = uploads_until_report(&core, "scan").await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert!(uploads.is_empty());
    let scan = report.title_scan.expect("the scan's titles");
    assert_eq!((scan.count, scan.titles.len()), (3, 3));
    assert_eq!(scan.titles[0].clips.as_deref(), Some(&[1, 2][..]));
    assert_eq!(report.tried, [ReaderAttempt::new(ReaderKind::MakeMkv, PassEnd::PassDone)]);

    // The read: one title sent, one over its cap, two that map to none.
    let titles = TitleRead {
        titles: vec![
            request(TitleSource::Playlist { number: 1 }, &[1, 2], 1000),
            request(TitleSource::Clip { number: 2 }, &[2], 8),
            request(TitleSource::Playlist { number: 3 }, &[3], 1),
            request(TitleSource::Playlist { number: 9 }, &[1], 1),
        ],
    };
    released(&core).await;
    core.push(&drive_job("read", source.clone()), &[]).await.unwrap();
    core.wait_taken(LIMIT, "read").await.expect("the job is held");
    core.push(&pass("read", spec(PassKind::DiscTitleRead, Some(titles))), &[]).await.unwrap();
    let (report, uploads) = uploads_until_report(&core, "read").await;
    assert_eq!(report.end, PassEnd::PassTitleTooLarge, "{}", report.detail);
    assert_eq!(uploads, [(Target::Title { run: 1, index: 0 }, TITLE_ZERO.to_vec())], "only the named MKV of a title within its cap");
    let of = ReadCause::new;
    let result = |index, outcome, unmapped, bytes, makemkv_title, cause| TitleResult { index, outcome, unmapped, bytes, makemkv_title, cause };
    let unsent = |title, count, of| Some(ReadCause { title: Some(title), count: Some(count), of: Some(of), ..ReadCause::new(ReadCauseKind::TitleNotSent) });
    let over = ReadCause { expected_bytes: Some(8), actual_bytes: Some(33), ..of(ReadCauseKind::TitleTooLarge) };
    assert_eq!(
        report.titles,
        [
            result(0, TitleOutcome::Done, None, Some(TITLE_ZERO.len() as u64), Some(0), None),
            result(1, TitleOutcome::TooLarge, None, None, Some(1), Some(over)),
            result(2, TitleOutcome::NotMapped, Some(TitleUnmapped::NotListed), None, None, Some(of(ReadCauseKind::TitleNotMapped))),
            result(3, TitleOutcome::NotMapped, Some(TitleUnmapped::ClipsDiffer), None, None, Some(of(ReadCauseKind::TitleNotMapped))),
        ]
    );
    // MakeMKV names no damaged range: what was sent is held.
    assert_eq!(report.unreadable, [Unreadable { index: 0, bytes: None }]);
    assert_eq!(report.reader, Some(ReaderKind::MakeMkv));
    // It read all of request 1, the last it was asked for, of the most the
    // four may take.
    assert_eq!(report.tried, [ReaderAttempt::new(ReaderKind::MakeMkv, PassEnd::PassTitleTooLarge).because(unsent(1, 3, 4)).having_read(1008, 1010)]);
    let why = "3 of 4 titles not sent, first request 1: it is too large: ";
    assert!(report.detail.starts_with("MakeMKV ended PASS_TITLE_TOO_LARGE") && report.detail.contains(why), "{}", report.detail);
    // A refusal of the drive ends the pass: no title after it is read.
    let titles =
        TitleRead { titles: vec![request(TitleSource::Playlist { number: 9 }, &[1, 2], 1000), request(TitleSource::Playlist { number: 1 }, &[1, 2], 1000)] };
    // A pass that did not end done keeps its job until the core lets it go.
    core.push(&Push::Cancel { job: "read".into() }, &[]).await.unwrap();
    released(&core).await;
    core.push(&drive_job("refused", source.clone()), &[]).await.unwrap();
    core.wait_taken(LIMIT, "refused").await.expect("the job is held");
    core.push(&pass("refused", spec(PassKind::DiscTitleRead, Some(titles))), &[]).await.unwrap();
    let (report, uploads) = uploads_until_report(&core, "refused").await;
    assert_eq!(report.end, PassEnd::PassReaderAuthRefused, "{}", report.detail);
    assert!(uploads.is_empty());
    let refused = ReadCause { message: Some(3306), ..of(ReadCauseKind::ReaderMessage) };
    assert_eq!(report.titles, [result(0, TitleOutcome::Skipped, None, None, Some(2), Some(refused)), result(1, TitleOutcome::Skipped, None, None, None, None)]);
    assert_eq!(report.tried[0].cause, unsent(0, 2, 2));
    assert!(report.unreadable.is_empty() && report.reader.is_none());
    assert!(report.detail.ends_with("2 of 2 titles not sent, first request 0: it was not finished: it gave message 3306"), "{}", report.detail);
    // MakeMKV exits with a failure on the second of two titles: one is sent,
    // one is not, and its result says why.
    core.push(&Push::Cancel { job: "refused".into() }, &[]).await.unwrap();
    released(&core).await;
    fs::write(dir.join("fail-read"), b"").unwrap();
    let titles =
        TitleRead { titles: vec![request(TitleSource::Playlist { number: 1 }, &[1, 2], 1000), request(TitleSource::Playlist { number: 9 }, &[1, 2], 1000)] };
    core.push(&drive_job("failed", source.clone()), &[]).await.unwrap();
    core.wait_taken(LIMIT, "failed").await.expect("the job is held");
    core.push(&pass("failed", spec(PassKind::DiscTitleRead, Some(titles))), &[]).await.unwrap();
    let (report, uploads) = uploads_until_report(&core, "failed").await;
    let exited = ReadCause { exit_status: Some(7), ..of(ReadCauseKind::ReaderExited) };
    assert_eq!(uploads, [(Target::Title { run: 1, index: 0 }, TITLE_ZERO.to_vec())]);
    let sent = result(0, TitleOutcome::Done, None, Some(TITLE_ZERO.len() as u64), Some(0), None);
    assert_eq!(report.titles, [sent, result(1, TitleOutcome::Failed, None, None, Some(2), Some(exited))]);
    assert_eq!(report.tried, [ReaderAttempt::new(ReaderKind::MakeMkv, PassEnd::PassReaderFailed).because(unsent(1, 1, 2)).having_read(1000, 2000)]);

    // Its scan exits with a failure: the reader's own cause.
    core.push(&Push::Cancel { job: "failed".into() }, &[]).await.unwrap();
    released(&core).await;
    fs::write(dir.join("fail-scan"), b"").unwrap();
    core.push(&drive_job("scan-failed", source.clone()), &[]).await.unwrap();
    core.wait_taken(LIMIT, "scan-failed").await.expect("the job is held");
    core.push(&pass("scan-failed", spec(PassKind::DiscTitleScan, None)), &[]).await.unwrap();
    let (report, _) = uploads_until_report(&core, "scan-failed").await;
    assert_eq!(report.tried, [ReaderAttempt::new(ReaderKind::MakeMkv, PassEnd::PassReaderFailed).because(Some(exited))]);
    assert_eq!(report.read_cause, None);
    assert!(report.detail.contains("it exited with status 7"), "{}", report.detail);

    // Another disc than the job's: no reader starts, and the report says so.
    core.push(&Push::Cancel { job: "scan-failed".into() }, &[]).await.unwrap();
    released(&core).await;
    let other = DriveSource { fingerprint: Some([9; 32]), ..source.clone() };
    core.push(&drive_job("other-disc", other), &[]).await.unwrap();
    core.wait_taken(LIMIT, "other-disc").await.expect("the job is held");
    core.push(&pass("other-disc", spec(PassKind::DiscTitleScan, None)), &[]).await.unwrap();
    let (report, _) = uploads_until_report(&core, "other-disc").await;
    assert_eq!(report.end, PassEnd::PassDiscChanged);
    assert!(report.tried.is_empty());
    assert_eq!(report.read_cause, Some(of(ReadCauseKind::DriveCheckFailed)));
    assert_eq!(report.detail, "the drive's check ended PASS_DISC_CHANGED: no reader was started; the disc's fingerprint is another (NAV_FINGERPRINT_DIFFERS)");
    // The disc itself is untouched.
    assert_eq!(fs::read(slot.join("BDMV/STREAM/00001.m2ts")).unwrap(), b"first stream");

    stop.cancel();
    runner.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(dir);
}

/// MakeMKV runs once a title: it is told as finished when the last title it
/// reads was read, not after one before it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_reader_is_told_as_finished_after_its_last_title() {
    let dir = temp("title-finished");
    let Rig { core, source, stop, runner, .. } = rig(&dir).await;
    // The third maps to no title, so the second is the last that is read.
    let titles = TitleRead {
        titles: vec![
            request(TitleSource::Playlist { number: 1 }, &[1, 2], 1000),
            request(TitleSource::Clip { number: 2 }, &[2], 1000),
            request(TitleSource::Playlist { number: 3 }, &[3], 1000),
        ],
    };
    released(&core).await;
    core.push(&drive_job("read", source), &[]).await.unwrap();
    core.wait_taken(LIMIT, "read").await.expect("the job is held");
    core.push(&pass("read", spec(PassKind::DiscTitleRead, Some(titles))), &[]).await.unwrap();
    let mut first_sent = false;
    let (read, total) = core
        .wait_for(LIMIT, |e| match e {
            Event::Uploaded { job, target: Target::Title { index: 0, .. }, .. } if job == "read" => {
                first_sent = true;
                None
            }
            Event::Notice(Notice::PassProgress { job, read_bytes, total_bytes, reader_phase: Some(ReaderPhase::Finished), reader, .. }) if job == "read" => {
                assert_eq!(reader, Some(ReaderKind::MakeMkv));
                assert!(first_sent, "MakeMKV has a title left to read");
                Some((read_bytes.unwrap(), total_bytes.unwrap()))
            }
            _ => None,
        })
        .await
        .expect("the reader told as finished");
    assert!(read < total, "a title that maps to none is not read: {read} of {total}");
    stop.cancel();
    runner.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(dir);
}

/// Titles whose upload failed are sent by the next run without MakeMKV. Only
/// a title damaged meanwhile, or never read, is read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn titles_kept_after_a_failed_upload_are_not_read_again() {
    let dir = temp("title-resume");
    let Rig { core, source, stop, runner, .. } = rig(&dir).await;
    let titles = TitleRead { titles: vec![request(TitleSource::Playlist { number: 1 }, &[1, 2], 1000), request(TitleSource::Clip { number: 2 }, &[2], 1000)] };
    let spec = spec(PassKind::DiscTitleRead, Some(titles));
    let id = ReadId::of(&source.fingerprint.unwrap(), &spec).unwrap();
    let kept = dir.join("scratch").join(WORK_DIR).join("kept").join(id.to_string());
    let runs = || {
        let lines = fs::read_to_string(dir.join("runs")).unwrap_or_default();
        let _ = fs::remove_file(dir.join("runs"));
        lines.lines().map(str::to_string).collect::<Vec<_>>()
    };
    let title_one = b"synthetic title one, past its cap".to_vec();
    let whole = [(Target::Title { run: 1, index: 0 }, TITLE_ZERO.to_vec()), (Target::Title { run: 1, index: 1 }, title_one.clone())];

    // The jobs whose titles were all sent, and what their reports say.
    let mut sent_whole = Vec::new();
    // The first title to be refused, whether title 0 was damaged here and
    // forgotten by the core before the run, what it reads and how many titles
    // it sends.
    for (job, refuse, damage, reads, sent) in [
        ("failed", Some(0), false, &["scan", "title 0"][..], 0),
        ("failed-again", Some(0), false, &[], 0),
        ("second-refused", Some(1), false, &["scan", "title 1"], 1),
        ("sent", None, false, &[], 2),
        ("anew", Some(1), false, &["scan", "title 0", "title 1"], 1),
        ("damaged", None, true, &["scan", "title 0"], 2),
    ] {
        released(&core).await;
        if damage {
            fs::write(kept.join("f0"), vec![b'x'; TITLE_ZERO.len()]).unwrap();
            core.forget_read(id).unwrap();
        }
        core.refuse_chunked_finishes(refuse);
        core.push(&drive_job(job, source.clone()), &[]).await.unwrap();
        core.wait_taken(LIMIT, job).await.expect("the job is held");
        core.push(&resumed(job, spec.clone()), &[]).await.unwrap();
        let (report, mut uploads) = uploads_until_report(&core, job).await;
        // Kept titles go up before the others are read.
        uploads.sort_by_key(|(_, data)| data != TITLE_ZERO);
        // MakeMKV names no damaged range, so a read sent whole ends so.
        assert_eq!(report.end, if refuse.is_some() { PassEnd::PassUploadFailed } else { PassEnd::PassDiscUnreadable }, "{job}: {}", report.detail);
        assert_eq!(uploads, whole[..sent], "{job}");
        assert_eq!(runs(), reads, "{job}");
        core.push(&Push::Cancel { job: job.into() }, &[]).await.unwrap();
        if refuse.is_none() {
            // All of it was sent: neither the operator nor the log is told
            // of a disc that cannot be read.
            assert!(report.detail.contains("every file was sent") && !report.detail.contains("PASS_DISC_UNREADABLE"), "{job}: {}", report.detail);
            // The end is the one an older core takes such a read by; the cause
            // says that it is no damage.
            let cause = report.read_cause.or_else(|| report.tried.last()?.cause).expect("why it is not done");
            assert_eq!((cause.kind, cause.count), (ReadCauseKind::Unvouched, Some(2)), "{job}");
            sent_whole.push((job, report.detail.clone()));
            let results: Vec<_> = report.titles.iter().map(|t| (t.index, t.outcome, t.bytes, t.makemkv_title)).collect();
            let done = |index, data: &[u8]| (index, TitleOutcome::Done, Some(data.len() as u64), Some(index));
            assert_eq!(results, [done(0, TITLE_ZERO), done(1, &title_one)], "{job}");
            let kept_use = report.kept.unwrap();
            assert_eq!((kept_use.files, kept_use.damaged), (2, u32::from(damage)), "{job}");
            assert_eq!((report.reader, report.tried.len()), (Some(ReaderKind::MakeMkv), usize::from(damage)), "{job}");
        }
    }

    // The read goes once its report was answered, which the job's end does
    // not wait for.
    let gone = |e| matches!(e, Event::CheckIn(_) | Event::Heartbeat(_)).then(|| kept.exists()).filter(|there| !there);
    core.wait_for(LIMIT, gone).await.expect("the kept read is gone");
    for (job, detail) in sent_whole {
        let ended = |r: &Record| r.target == "worker::pass" && r.job.as_deref() == Some(job) && r.fields.iter().any(|(k, _)| k == "end");
        let said = || core.logs().0.into_iter().map(|r| r.record).find(ended);
        let record = match said() {
            Some(record) => record,
            None => core.wait_for(LIMIT, |_| said()).await.expect("the pass's log line"),
        };
        assert!(record.fields.contains(&("cause".into(), "READ_UNVOUCHED".into())), "{job}: {:?}", record.fields);
        assert_eq!((record.level, record.message), (Level::Info, format!("pass ended: {detail}")), "{job}");
    }
    stop.cancel();
    runner.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(dir);
}

/// A large title is with the core, but for its end, while MakeMKV still writes
/// it, and only what that changes afterwards goes again. A core that does not
/// ask for this gets each chunk once, after the read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_large_title_goes_up_while_it_is_written() {
    // Its last chunk is short, and MakeMKV waits within the one before.
    const CHUNKS: u32 = 10;
    const THERE: u32 = 8;
    let mut title: Vec<u8> = (0..u64::from(CHUNKS - 1) * CHUNK + 5).map(|i| (1 + i / CHUNK * 31 + i % 13) as u8).collect();
    for size_later in [true, false] {
        let dir = temp(if size_later { "title-ahead" } else { "title-after" });
        let Rig { core, source, stop, runner, .. } = rig(&dir).await;
        title[0] = 1;
        let (there, rest) = title.split_at((u64::from(THERE) * CHUNK) as usize + 1);
        fs::write(dir.join("there"), there).unwrap();
        fs::write(dir.join("rest"), rest).unwrap();
        fs::write(dir.join("large"), b"").unwrap();
        let go = dir.join("go");
        assert!(std::process::Command::new("mkfifo").arg(&go).status().unwrap().success());
        title[0] = b'M';

        released(&core).await;
        core.push(&drive_job("read", source), &[]).await.unwrap();
        core.wait_taken(LIMIT, "read").await.expect("the job is held");
        let titles = TitleRead { titles: vec![request(TitleSource::Playlist { number: 1 }, &[1, 2], 20 * CHUNK)] };
        let mut push = resumed("read", spec(PassKind::DiscTitleRead, Some(titles)));
        if let Push::Pass { resume: Some(resume), .. } = &mut push {
            resume.size_later = size_later;
        }
        core.push(&push, &[]).await.unwrap();

        let mut seen = Vec::new();
        if size_later {
            let all = async {
                while seen.len() < THERE as usize {
                    tokio::task::yield_now().await;
                    seen.extend(core.take_chunks_seen());
                }
            };
            tokio::time::timeout(LIMIT, all).await.expect("the chunks arrive while MakeMKV waits");
        }
        // Opens once MakeMKV waits at the other end.
        let opened = tokio::task::spawn_blocking(move || fs::write(go, b"go"));
        tokio::time::timeout(LIMIT, opened).await.expect("MakeMKV waits").unwrap().unwrap();
        let (report, uploads) = uploads_until_report(&core, "read").await;
        // MakeMKV names no damaged range, so a read sent whole ends so.
        assert_eq!(report.end, PassEnd::PassDiscUnreadable, "{}", report.detail);
        assert!(uploads == [(Target::Title { run: 1, index: 0 }, title.clone())], "the title as it is at the end");

        let chunks = |seen: &[scryer_transcode_testcore::server::ChunkSeen]| {
            assert!(seen.iter().all(|c| c.target == Target::Title { run: 1, index: 0 }), "{seen:?}");
            let mut chunks: Vec<_> = seen.iter().map(|c| c.index).collect();
            chunks.sort_unstable();
            chunks
        };
        let later = chunks(&core.take_chunks_seen());
        if size_later {
            assert_eq!(chunks(&seen), (0..THERE).collect::<Vec<_>>());
            assert!(seen.iter().all(|c| c.stored == Some(Stored::Written)), "{seen:?}");
            // Its first again, for the byte that changed. One of the end may
            // have been under way as MakeMKV ended, and gone twice.
            assert!(later.contains(&0) && later.contains(&(CHUNKS - 1)), "{later:?}");
            assert!(later.iter().all(|chunk| *chunk == 0 || *chunk >= THERE), "{later:?}");
        } else {
            assert_eq!(later, (0..CHUNKS).collect::<Vec<_>>());
        }
        stop.cancel();
        runner.await.unwrap().unwrap();
        let _ = fs::remove_dir_all(dir);
    }
}

/// The bytes of MKVs and kept titles anywhere under `dir`.
fn title_bytes(dir: &std::path::Path) -> u64 {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => title_bytes(&e.path()),
            Ok(m) if matches!(e.file_name().to_str(), Some(n) if n.ends_with(".mkv") || n == "f0" || n == "f1") => m.len(),
            _ => 0,
        })
        .sum()
}

/// Two titles on a scratch with room for one: the first leaves it once the
/// core has accepted it, and a run after a failure goes on from there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn titles_need_room_for_one_at_a_time() {
    let dir = temp("title-room");
    let Rig { core, source, stop, runner, .. } = rig(&dir).await;
    let scratch = dir.join("scratch").join(WORK_DIR);
    let volume = scratch.clone();
    fault::set_free(&scratch, move || 1000 - title_bytes(&volume));
    let titles = TitleRead { titles: vec![request(TitleSource::Playlist { number: 1 }, &[1, 2], 1000), request(TitleSource::Clip { number: 2 }, &[2], 1000)] };
    let spec = spec(PassKind::DiscTitleRead, Some(titles));
    let id = ReadId::of(&source.fingerprint.unwrap(), &spec).unwrap();
    for (job, refuse, sent, reads) in [("one", Some(1), 1, "scan\ntitle 0\ntitle 1\n"), ("two", None, 2, "")] {
        released(&core).await;
        let _ = fs::remove_file(dir.join("runs"));
        core.refuse_chunked_finishes(refuse);
        // The first run's report is not answered, so the core knows nothing of
        // the title whose data is gone from the worker.
        core.refuse_reports(refuse.is_some());
        core.push(&drive_job(job, source.clone()), &[]).await.unwrap();
        core.wait_taken(LIMIT, job).await.expect("the job is held");
        core.push(&resumed(job, spec.clone()), &[]).await.unwrap();
        let (report, uploads) = uploads_until_report(&core, job).await;
        assert_eq!(report.end, if refuse.is_some() { PassEnd::PassUploadFailed } else { PassEnd::PassDiscUnreadable }, "{job}: {}", report.detail);
        assert_eq!(uploads.len(), sent, "{job}");
        let said: Vec<_> = (0..2).map(|index| core.said(id, index).unwrap()).collect();
        let held = |index: usize| AcceptedFile {
            index: index as u32,
            blake3: blake3_digest(&uploads[index].1),
            reader: ReaderKind::MakeMkv,
            unreadable: Some(FileDamage { bytes: None }),
            hashes_unverified: false,
            provisional: false,
            reads_disagree: false,
        };
        assert_eq!(report.accepted, (0..sent).map(held).collect::<Vec<_>>(), "{job}");
        assert_eq!(said, if refuse.is_some() { vec![None, None] } else { report.accepted.iter().copied().map(Some).collect() }, "{job}");
        assert_eq!(fs::read_to_string(dir.join("runs")).unwrap_or_default(), reads, "{job}");
        if refuse.is_some() {
            let kept = scratch.join("kept").join(id.to_string());
            assert!(!kept.join("f0").exists() && kept.join("f0.map").exists() && kept.join("f1").exists());
        }
        core.push(&Push::Cancel { job: job.into() }, &[]).await.unwrap();
    }
    released(&core).await;
    stop.cancel();
    runner.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(dir);
}
