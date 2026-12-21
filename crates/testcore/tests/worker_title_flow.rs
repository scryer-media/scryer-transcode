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
use scryer_transcode_link::checkin::DriveState;
use scryer_transcode_link::messages::{DriveSource, PassEnd, PassReport, Push, ReaderAttempt, Unreadable};
use scryer_transcode_link::titles::{TitleOutcome, TitleResult, TitleUnmapped};
use scryer_transcode_testcore::fixture::temp;
use scryer_transcode_testcore::server::{Event, TestCore};
use scryer_transcode_worker::config::{FakeReader, KeyHome, MakeMkv, WorkerConfig};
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
/// nobody asked for; title 2's read is refused by the drive.
fn stand_in(dir: &std::path::Path, device: &str) -> std::path::PathBuf {
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$3\" = info ]; then\necho 'DRV:0,2,999,12,\"SYNTHETIC DRIVE\",\"SYNTHETIC_DISC\",\"{device}\"'\necho 'TCOUNT:0'\nexit 0\nfi\n\
         if [ \"$4\" = info ]; then\ncat <<'EOF'\n{SCAN}EOF\nexit 0\nfi\n\
         if [ \"$5\" = mkv ]; then\n\
         echo 'PRGV:0,0,65536'\necho 'PRGV:65536,65536,65536'\n\
         if [ \"$7\" = 0 ]; then printf '{zero}' > \"$8/SYNTH_t00.mkv\"; fi\n\
         if [ \"$7\" = 1 ]; then printf 'synthetic title one, past its cap' > \"$8/SYNTH_t01.mkv\"; fi\n\
         if [ \"$7\" = 2 ]; then echo 'MSG:3306,0,0,\"x\",\"%1\"'; exit 0; fi\n\
         printf 'not asked for' > \"$8/extra.mkv\"\nexit 0\nfi\nexit 9\n",
        zero = std::str::from_utf8(TITLE_ZERO).unwrap()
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
        stills: None,
        preview_clip: None,
    }
}

fn drive_job(id: &str, source: DriveSource) -> Push {
    Push::Job {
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
    Push::Pass { job: job.into(), run: 1, keep_from: None, mapped: None, spec: Box::new(spec) }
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

/// The worker holds no job: the drive is free for the next one.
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chosen_titles_are_scanned_mapped_and_only_their_mkvs_sent() {
    let dir = temp("title-flow");
    let slot = dir.join("slot");
    fs::create_dir_all(slot.join("BDMV/STREAM")).unwrap();
    fs::write(slot.join("BDMV/index.bdmv"), b"navigation").unwrap();
    fs::write(slot.join("BDMV/STREAM/00001.m2ts"), b"first stream").unwrap();
    fs::write(slot.join("BDMV/STREAM/00002.m2ts"), b"second stream").unwrap();
    let home = dir.join("home");
    fs::create_dir_all(home.join(".MakeMKV")).unwrap();
    fs::write(home.join(".MakeMKV/settings.conf"), "app_Key = \"T-synthetic-fixture\"\n").unwrap();
    let exe = stand_in(&dir, slot.to_str().unwrap());

    let core = TestCore::start().await.unwrap();
    let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), dir.join("missing-ffmpeg"));
    cfg.optical.enabled = true;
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
    let runner = tokio::spawn(worker.clone().run());

    // Check-in: MakeMKV, able to read titles.
    let drive = core
        .wait_for(LIMIT, |e| match e {
            Event::CheckIn(c) => {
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
    core.push(&pass("nav", spec(PassKind::DiscNavigation, None)), &[]).await.unwrap();
    let (report, uploads) = uploads_until_report(&core, "nav").await;
    assert_eq!(report.end, PassEnd::PassDone);
    source.fingerprint = Some(scryer_transcode_link::navigation::decode(&uploads[0].1).unwrap().fingerprint);

    // The scan: its titles in the report, nothing uploaded.
    released(&core).await;
    core.push(&drive_job("scan", source.clone()), &[]).await.unwrap();
    core.push(&pass("scan", spec(PassKind::DiscTitleScan, None)), &[]).await.unwrap();
    let (report, uploads) = uploads_until_report(&core, "scan").await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert!(uploads.is_empty());
    let scan = report.title_scan.expect("the scan's titles");
    assert_eq!((scan.count, scan.titles.len()), (3, 3));
    assert_eq!(scan.titles[0].clips.as_deref(), Some(&[1, 2][..]));
    assert_eq!(report.tried, [ReaderAttempt { reader: ReaderKind::MakeMkv, end: PassEnd::PassDone }]);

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
    core.push(&pass("read", spec(PassKind::DiscTitleRead, Some(titles))), &[]).await.unwrap();
    let (report, uploads) = uploads_until_report(&core, "read").await;
    assert_eq!(report.end, PassEnd::PassTitleTooLarge, "{}", report.detail);
    assert_eq!(uploads, [(Target::Title { run: 1, index: 0 }, TITLE_ZERO.to_vec())], "only the named MKV of a title within its cap");
    let result = |index, outcome, unmapped, bytes, makemkv_title| TitleResult { index, outcome, unmapped, bytes, makemkv_title };
    assert_eq!(
        report.titles,
        [
            result(0, TitleOutcome::Done, None, Some(TITLE_ZERO.len() as u64), Some(0)),
            result(1, TitleOutcome::TooLarge, None, None, Some(1)),
            result(2, TitleOutcome::NotMapped, Some(TitleUnmapped::NotListed), None, None),
            result(3, TitleOutcome::NotMapped, Some(TitleUnmapped::ClipsDiffer), None, None),
        ]
    );
    // MakeMKV names no damaged range: what was sent is held.
    assert_eq!(report.unreadable, [Unreadable { index: 0, bytes: None }]);
    assert_eq!(report.reader, Some(ReaderKind::MakeMkv));
    assert_eq!(report.tried, [ReaderAttempt { reader: ReaderKind::MakeMkv, end: PassEnd::PassTitleTooLarge }]);
    let why = "3 of 4 titles not sent, first request 1: it is too large: ";
    assert!(report.detail.starts_with("MakeMKV ended PASS_TITLE_TOO_LARGE") && report.detail.contains(why), "{}", report.detail);
    // A refusal of the drive ends the pass: no title after it is read.
    let titles =
        TitleRead { titles: vec![request(TitleSource::Playlist { number: 9 }, &[1, 2], 1000), request(TitleSource::Playlist { number: 1 }, &[1, 2], 1000)] };
    // A pass that did not end done keeps its job until the core lets it go.
    core.push(&Push::Cancel { job: "read".into() }, &[]).await.unwrap();
    released(&core).await;
    core.push(&drive_job("refused", source.clone()), &[]).await.unwrap();
    core.push(&pass("refused", spec(PassKind::DiscTitleRead, Some(titles))), &[]).await.unwrap();
    let (report, uploads) = uploads_until_report(&core, "refused").await;
    assert_eq!(report.end, PassEnd::PassReaderAuthRefused, "{}", report.detail);
    assert!(uploads.is_empty());
    assert_eq!(report.titles, [result(0, TitleOutcome::Skipped, None, None, Some(2)), result(1, TitleOutcome::Skipped, None, None, None)]);
    assert!(report.unreadable.is_empty() && report.reader.is_none());
    assert!(report.detail.ends_with("2 of 2 titles not sent, first request 0: it was not finished: it gave message 3306"), "{}", report.detail);
    // The disc itself is untouched.
    assert_eq!(fs::read(slot.join("BDMV/STREAM/00001.m2ts")).unwrap(), b"first stream");

    stop.cancel();
    runner.await.unwrap().unwrap();
    drop(worker);
    let _ = fs::remove_dir_all(dir);
}
