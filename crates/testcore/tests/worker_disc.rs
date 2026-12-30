//! Simultaneous fixture reads through real control, upload, and report
//! streams, with the fake reader as one reader or two.

use std::{fs, sync::Arc, time::Duration};

use scryer_transcode_command::{DiscFile, DiscRead, PassKind, PassSpec, ReaderKind};
use scryer_transcode_link::api::{Target, UPLOAD_BLOCK};
use scryer_transcode_link::checkin::{DriveState, ReaderMissing};
use scryer_transcode_link::error::ErrorKind;
use scryer_transcode_link::evidence::{Reread, TitleVerdict};
use scryer_transcode_link::log::Record;
use scryer_transcode_link::messages::{DriveSource, EjectReason, EjectRefusal, Notice, PassEnd, PassReport, Push, ReaderAttempt, ReaderPhase, Unreadable};
use scryer_transcode_link::read_cause::{ReadCause, ReadCauseKind, UploadFault, UploadFaultKind, UploadStage};
use scryer_transcode_testcore::fixture::temp;
use scryer_transcode_testcore::server::{Event, TestCore};
use scryer_transcode_testcore::standin::disc_ffmpeg;
use scryer_transcode_worker::cache::spill_key;
use scryer_transcode_worker::config::menu_fixture::{DvdTitle, dvd_title_video, dvd_titles_disc};
use scryer_transcode_worker::config::{FakeGate, FakeReader, GaveWay, KeyHome, MakeMkv, WorkerConfig};
use scryer_transcode_worker::fsx::WORK_DIR;
use scryer_transcode_worker::logging::Logger;
use scryer_transcode_worker::worker::Worker;
use tokio::sync::{Barrier, Notify};
use tokio_util::sync::CancellationToken;

const LIMIT: Duration = Duration::from_secs(120);

/// [`TestCore::corrupt_next_digest`] refuses with a reason of its own, which
/// no worker knows.
const DIGEST_REFUSED: UploadFault = UploadFault { stage: UploadStage::Finish, kind: UploadFaultKind::Refused, status: Some(409), reason: None };

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Case {
    Resume,
    Damage,
    Cancel,
    Failure,
    DigestMismatch,
    Changed,
    Reordered,
    /// FreeMKV cannot open the disc; MakeMKV reads it in the same pass.
    FallBack,
    /// FreeMKV fails after a file was accepted: no fallback.
    FailAfterAccepted,
    /// FreeMKV cannot open the disc and MakeMKV has no registration.
    Unregistered,
    /// FreeMKV exits clean without a listed file; MakeMKV reads it.
    Incomplete,
    /// FreeMKV leaves a later file short but calls it complete: nothing of
    /// its tree goes up, and MakeMKV reads the disc.
    Short,
    /// The disc is taken out while FreeMKV reads: no fallback.
    Removed,
    /// FreeMKV reports the disc damaged: no fallback.
    Damaged,
    /// The worker has no reader at all.
    NoReader,
    /// FreeMKV reports a file done, then its final result calls it
    /// incomplete: the uploaded file stands, damaged in an unknown range.
    Retracted,
    /// FreeMKV lacks the disc's keys; MakeMKV reads it in the same pass.
    KeysMissing,
    /// FreeMKV hits a read error before any file: no fallback, nothing
    /// goes up.
    ReadError,
    /// The only reader leaves a file short but calls it complete: nothing
    /// of its tree goes up.
    ShortOnly,
    /// FreeMKV lacks the disc's keys, and MakeMKV writes lower-case file
    /// names for the disc's upper-case ones: every file goes up under its
    /// listed index and is removed. Only a case-sensitive file system tells
    /// the names apart; elsewhere the resolver's own tests do.
    LowerCase,
    /// As [`Case::LowerCase`], from the first reader, each file as it is
    /// done.
    LowerCaseEach,
}

const FIRST: &str = "BDMV/STREAM/00001.m2ts";
const SECOND: &str = "BDMV/STREAM/00002.m2ts";

impl Case {
    /// The fake readers, when not the default one.
    fn readers(self, gate: &FakeGate) -> Option<Vec<FakeReader>> {
        let mut free = FakeReader::new(ReaderKind::FreeMkv);
        let mut make = FakeReader::new(ReaderKind::MakeMkv);
        match self {
            Case::Damage => {
                free.faults.no_file_events = true;
                free.faults.damaged.insert(SECOND.into(), 3);
            }
            Case::Failure => free.faults.end_before = Some((SECOND.into(), PassEnd::PassReaderFailed)),
            Case::FallBack => free.faults.refuse = Some(PassEnd::PassReaderCannotOpen),
            Case::FailAfterAccepted => free.faults.end_before = Some((SECOND.into(), PassEnd::PassReaderFailed)),
            Case::Unregistered => {
                free.faults.refuse = Some(PassEnd::PassReaderCannotOpen);
                make.ready = false;
                make.missing = ReaderMissing::Registration;
            }
            Case::Incomplete => {
                free.faults.no_file_events = true;
                free.faults.skip = Some(SECOND.into());
            }
            Case::Short => {
                free.faults.no_file_events = true;
                free.faults.short = Some(SECOND.into());
            }
            Case::Removed => free.faults.gate = Some(gate.clone()),
            Case::Damaged => free.faults.refuse = Some(PassEnd::PassDiscUnreadable),
            Case::NoReader => return Some(vec![]),
            Case::Retracted => free.faults.retract = Some(SECOND.into()),
            Case::KeysMissing => free.faults.refuse = Some(PassEnd::PassReaderKeysMissing),
            Case::ReadError => free.faults.refuse = Some(PassEnd::PassReaderReadError),
            Case::ShortOnly => {
                free.faults.no_file_events = true;
                free.faults.short = Some(SECOND.into());
                return Some(vec![free]);
            }
            Case::LowerCase => {
                free.faults.refuse = Some(PassEnd::PassReaderKeysMissing);
                make.faults.no_file_events = true;
                make.faults.lower_case = true;
            }
            Case::LowerCaseEach => free.faults.lower_case = true,
            _ => return None,
        }
        Some(vec![free, make])
    }

    /// The disc's own stream file names.
    fn names(self) -> [&'static str; 2] {
        match self {
            Case::LowerCase | Case::LowerCaseEach => ["00001.M2TS", "00002.M2TS"],
            _ => ["00001.m2ts", "00002.m2ts"],
        }
    }

    /// Why the first reader did not end done, or, with none tried, the pass.
    fn cause(self) -> Option<ReadCause> {
        let of = ReadCause::new;
        let second = |kind| ReadCause { file: Some(1), expected_bytes: Some(13), count: Some(1), of: Some(2), ..of(kind) };
        match self {
            Case::Short | Case::ShortOnly => Some(ReadCause { actual_bytes: Some(12), ..second(ReadCauseKind::FileLength) }),
            Case::Incomplete => Some(second(ReadCauseKind::FileNotReported)),
            Case::Damage | Case::Retracted => Some(ReadCause { count: Some(1), ..of(ReadCauseKind::Damaged) }),
            Case::Removed => Some(ReadCause { before: Some(PassEnd::PassReaderFailed), ..of(ReadCauseKind::DiscNotHeld) }),
            Case::NoReader => Some(of(ReadCauseKind::ReaderNotStarted)),
            Case::DigestMismatch => Some(ReadCause { file: Some(0), upload: Some(DIGEST_REFUSED), ..of(ReadCauseKind::UploadFailed) }),
            Case::Changed | Case::Reordered => Some(of(ReadCauseKind::DriveCheckFailed)),
            // Done, or a fake reader's end, which says no more.
            Case::Resume
            | Case::Cancel
            | Case::Failure
            | Case::FallBack
            | Case::FailAfterAccepted
            | Case::Unregistered
            | Case::Damaged
            | Case::KeysMissing
            | Case::ReadError
            | Case::LowerCase
            | Case::LowerCaseEach => None,
        }
    }

    /// How far the first reader said it had read, of streams of `first` and
    /// 13 bytes; `None` when it was not started.
    fn first_reader_read(self, first: u64) -> Option<u64> {
        match self {
            Case::NoReader => None,
            // Refused, or the disc taken out, before a byte.
            Case::FallBack | Case::Unregistered | Case::Damaged | Case::KeysMissing | Case::ReadError | Case::LowerCase | Case::Removed => Some(0),
            Case::Failure | Case::FailAfterAccepted => Some(first),
            // It went past the file it skipped, to the navigation's 10 bytes.
            Case::Incomplete => Some(first + 10),
            _ => Some(first + 13),
        }
    }

    /// Whether the first stream goes up before the test lets uploads run.
    fn uploads_first(self) -> bool {
        !matches!(
            self,
            Case::Changed | Case::Reordered | Case::Unregistered | Case::Removed | Case::Damaged | Case::NoReader | Case::ReadError | Case::ShortOnly
        )
    }
}

fn job(id: &str, source: DriveSource) -> Push {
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

fn pass(id: &str, read: Option<DiscRead>) -> Push {
    let kind = if read.is_some() { PassKind::DiscRead } else { PassKind::DiscNavigation };
    pass_of(id, kind, read)
}

fn pass_of(id: &str, kind: PassKind, read: Option<DiscRead>) -> Push {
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
            disc_read: read,
            title_read: None,
            range_read: None,
            stills: None,
            preview_clip: None,
            menu_text: None,
        }),
    }
}

/// The worker's log line for the end of `job`'s pass, the one that carries
/// its end code: its last word on it, never an empty one.
async fn pass_ended(core: &TestCore, job: &str) -> Record {
    let ended = |r: &Record| r.target == "worker::pass" && r.job.as_deref() == Some(job) && r.fields.iter().any(|(k, _)| k == "end");
    let said = || core.logs().0.into_iter().map(|r| r.record).find(ended);
    match said() {
        Some(record) => record,
        None => core.wait_for(LIMIT, |_| said()).await.expect("the pass's log line"),
    }
}

async fn run(case: Case, gate: Arc<Barrier>) {
    let dir = temp(&format!("fixture-{case:?}"));
    let slot = dir.join("slot");
    let streams = slot.join("BDMV/STREAM");
    fs::create_dir_all(&streams).unwrap();
    fs::write(slot.join("BDMV/index.bdmv"), b"navigation").unwrap();
    let first = vec![0x25; 2 * UPLOAD_BLOCK + 3];
    let second = b"second stream";
    let [first_name, second_name] = case.names();
    fs::write(streams.join(first_name), &first).unwrap();
    fs::write(streams.join(second_name), second).unwrap();
    let core = TestCore::start().await.unwrap();
    let scratch = dir.join("scratch");
    let mut cfg = WorkerConfig::new(dir.join("state"), scratch.clone(), disc_ffmpeg(&dir));
    cfg.optical.reading = scryer_transcode_worker::config::DiscReading::On;
    cfg.optical.fake = Some(slot.clone());
    let held = FakeGate { path: FIRST.into(), reached: Arc::new(Notify::new()), open: Arc::new(Notify::new()) };
    cfg.optical.fake_readers = case.readers(&held);
    cfg.scratch_floor_bytes = 0;
    cfg.core = Some(core.addr.into());
    cfg.enrol = Some(core.enrolment());
    let stop = CancellationToken::new();
    let worker = Worker::new(cfg, Logger::quiet(), stop.clone()).await.unwrap();
    let runner = tokio::spawn(worker.clone().run());
    let drive = core
        .wait_for(LIMIT, |e| match e {
            Event::CheckIn(c) if c.ffmpeg.does_disc_and_menu_work() => {
                let optical = c.optical?;
                assert_eq!(
                    optical.readers.iter().any(|r| r.kind == ReaderKind::FreeMkv && r.ready && r.version.as_deref() == Some("synthetic-fixture")),
                    case != Case::NoReader
                );
                optical.drives.into_iter().find(|d| d.state == DriveState::Ready)
            }
            _ => None,
        })
        .await
        .expect("fixture ready");
    let mut source = DriveSource { drive: drive.id, generation: drive.generation, fingerprint: None };
    core.push(&job("nav", source.clone()), &[]).await.unwrap();
    core.wait_taken(LIMIT, "nav").await.expect("the navigation job is held");
    core.push(&pass("nav", None), &[]).await.unwrap();
    let frame = core
        .wait_for(LIMIT, |e| match e {
            Event::Uploaded { job, target: Target::Navigation { run: 1 }, data } if job == "nav" => Some(data),
            _ => None,
        })
        .await
        .expect("navigation bytes");
    let nav = scryer_transcode_link::navigation::decode(&frame).unwrap();
    source.fingerprint = Some(nav.fingerprint);
    let mut files: Vec<_> =
        nav.entries.into_iter().filter(|e| e.path.starts_with("BDMV/STREAM/")).map(|e| DiscFile { path: e.path, length: e.length }).collect();
    let end = core
        .wait_for(LIMIT, |e| match e {
            Event::Report { job, run: 1, report } if job == "nav" => Some(report.end),
            _ => None,
        })
        .await
        .expect("navigation report");
    assert_eq!(end, PassEnd::PassDone);
    core.wait_for(LIMIT, |e| match e {
        Event::CheckIn(c) if c.status.jobs.is_empty() && c.optical.as_ref()?.drives.iter().any(|d| d.state == DriveState::Ready) => Some(()),
        _ => None,
    })
    .await
    .expect("navigation released its drive");

    let jobs = scratch.join(WORK_DIR).join("jobs");
    fs::create_dir_all(&jobs).unwrap();
    let neighbor = jobs.join("unrelated");
    fs::write(&neighbor, b"keep").unwrap();
    if case == Case::Changed {
        fs::write(slot.join("BDMV/index.bdmv"), b"changed").unwrap();
    }
    if case == Case::Reordered {
        files.reverse();
    }
    let read = DiscRead { readers: vec![ReaderKind::FreeMkv, ReaderKind::MakeMkv], files };
    core.set_retain(vec!["read".into()]);
    core.hold_job("read");
    core.push(&job("read", source.clone()), &[]).await.unwrap();
    core.push(&pass("read", Some(read)), &[]).await.unwrap();
    let run_dir = jobs.join(spill_key("read")).join("run-1");
    let tree = run_dir.join("tree/BDMV/STREAM");
    if case == Case::Removed {
        held.reached.notified().await;
        fs::rename(&slot, dir.join("away")).unwrap();
        held.open.notify_one();
    }
    if case.uploads_first() {
        // The drive reports Reading while the read job holds it.
        let (mut reading, mut first_held) = (false, false);
        core.wait_for(LIMIT, |e| {
            match e {
                Event::CheckIn(c) => reading |= c.optical.is_some_and(|o| o.drives.iter().any(|d| d.id == source.drive && d.state == DriveState::Reading)),
                Event::BlockHeld { job, target: Target::Disc { run: 1, index: 0 }, .. } if job == "read" => first_held = true,
                Event::Report { job, report, .. } if job == "read" => panic!("{case:?} ended before upload: {:?}", report.end),
                _ => {}
            }
            (reading && first_held).then_some(())
        })
        .await
        .expect("first stream held while the drive reads");
        assert_eq!(fs::read(tree.join("00001.m2ts")).unwrap(), first);
        if case == Case::Damage {
            // A reader without file events holds every file until it ends.
            assert!(tree.join("00002.m2ts").exists());
        }
        gate.wait().await;
    }
    if case == Case::Resume {
        core.drop_link_after_blocks(1);
    }
    if case == Case::DigestMismatch {
        core.corrupt_next_digest();
    }
    if case != Case::Cancel {
        core.hold_blocks(false);
        let mut uploaded = Vec::new();
        let mut resumed = false;
        let report = core
            .wait_for(LIMIT, |e| match e {
                Event::Connected(_) => {
                    resumed = true;
                    None
                }
                Event::Uploaded { job, target: Target::Disc { run: 1, index }, data } if job == "read" => {
                    assert_eq!(index as usize, uploaded.len());
                    uploaded.push(data);
                    None
                }
                Event::Report { job, run: 1, report } if job == "read" => Some(report),
                _ => None,
            })
            .await
            .expect("read report");
        assert!(!run_dir.exists());
        // The cause arrives typed: on the reader it is about, or on the
        // pass when none was tried.
        let mut tried = report.tried.clone();
        let first_cause = tried.first_mut().map_or(report.read_cause, |attempt| attempt.cause.take());
        assert_eq!(first_cause, case.cause(), "{case:?}");
        assert!(report.tried.is_empty() || report.read_cause.is_none(), "{case:?}");
        // So does how far each reader got: the next one read it all, or was
        // not started.
        let total = (first.len() + second.len()) as u64;
        for (nth, attempt) in tried.iter_mut().enumerate() {
            let read = match nth {
                // The refused upload stops the reader where it is: past the
                // first file, and maybe through the second.
                0 if case == Case::DigestMismatch => attempt.read_bytes.filter(|read| (first.len() as u64..=total).contains(read)).or(Some(total)),
                0 => case.first_reader_read(first.len() as u64),
                _ => (attempt.end == PassEnd::PassDone).then_some(total),
            };
            assert_eq!((attempt.read_bytes.take(), attempt.total_bytes.take()), (read, read.map(|_| total)), "{case:?}, reader {nth}");
        }
        match case {
            Case::Resume | Case::LowerCaseEach => {
                assert_eq!(resumed, case == Case::Resume);
                assert_eq!(report.end, PassEnd::PassDone);
                assert_eq!(report.reader, Some(ReaderKind::FreeMkv));
                assert_eq!(tried, [ReaderAttempt::new(ReaderKind::FreeMkv, PassEnd::PassDone)]);
                assert_eq!(uploaded, [first.clone(), second.to_vec()]);
            }
            Case::FallBack | Case::Incomplete | Case::Short | Case::KeysMissing | Case::LowerCase => {
                let free = match case {
                    Case::FallBack => PassEnd::PassReaderCannotOpen,
                    Case::KeysMissing | Case::LowerCase => PassEnd::PassReaderKeysMissing,
                    _ => PassEnd::PassReaderFailed,
                };
                assert_eq!(report.end, PassEnd::PassDone);
                assert_eq!(report.reader, Some(ReaderKind::MakeMkv));
                assert_eq!(tried, [ReaderAttempt::new(ReaderKind::FreeMkv, free), ReaderAttempt::new(ReaderKind::MakeMkv, PassEnd::PassDone)]);
                assert_eq!(uploaded, [first.clone(), second.to_vec()]);
            }
            Case::FailAfterAccepted => {
                assert_eq!(report.end, PassEnd::PassReaderFailed);
                assert_eq!(report.reader, Some(ReaderKind::FreeMkv));
                assert_eq!(tried, [ReaderAttempt::new(ReaderKind::FreeMkv, PassEnd::PassReaderFailed)]);
                assert_eq!(uploaded, [first.clone()]);
            }
            Case::Retracted => {
                assert_eq!(report.end, PassEnd::PassDiscUnreadable);
                assert_eq!(report.reader, Some(ReaderKind::FreeMkv));
                assert_eq!(report.unreadable, [Unreadable { index: 1, bytes: None }]);
                assert_eq!(tried, [ReaderAttempt::new(ReaderKind::FreeMkv, PassEnd::PassDiscUnreadable)]);
                assert_eq!(uploaded, [first.clone(), second.to_vec()]);
            }
            Case::Unregistered | Case::Removed | Case::Damaged | Case::NoReader | Case::ReadError | Case::ShortOnly => {
                let end = match case {
                    Case::Unregistered => PassEnd::PassReaderCannotOpen,
                    Case::ReadError => PassEnd::PassReaderReadError,
                    Case::ShortOnly => PassEnd::PassReaderFailed,
                    Case::Removed => PassEnd::PassDiscRemoved,
                    Case::Damaged => PassEnd::PassDiscUnreadable,
                    _ => PassEnd::PassReaderUnavailable,
                };
                assert_eq!(report.end, end);
                let why = match case {
                    Case::Unregistered => {
                        "FreeMKV ended PASS_READER_CANNOT_OPEN; it reported 0 of 2097168 bytes read\nMakeMKV ended PASS_READER_REGISTRATION_REQUIRED: it cannot be used for this disc and was not started"
                    }
                    Case::ShortOnly => "1 of 2 listed files not as listed, first BDMV/STREAM/00002.m2ts of 13 bytes: found ",
                    Case::Removed => "the disc is no longer the one this job reads",
                    Case::NoReader => "FreeMKV ended PASS_READER_UNAVAILABLE: it cannot be used for this disc and was not started",
                    _ => end.code(),
                };
                assert!(report.detail.contains(why), "{case:?}: {}", report.detail);
                let pass = pass_ended(&core, "read").await;
                assert_eq!(pass.message, format!("pass ended: {}", report.detail.lines().last().unwrap()));
                assert!(pass.fields.iter().all(|(name, _)| name != "read_bytes"));
                assert_eq!(report.reader, None);
                // MakeMKV never started. Where FreeMKV's end would have fallen
                // back to it, its attempt says what it lacks.
                let lacks = match case {
                    Case::Unregistered => Some(PassEnd::PassReaderRegistrationRequired),
                    Case::NoReader | Case::ShortOnly => Some(PassEnd::PassReaderUnavailable),
                    _ => None,
                };
                let unstarted = lacks.map(|end| ReaderAttempt::new(ReaderKind::MakeMkv, end).because(Some(ReadCause::new(ReadCauseKind::ReaderNotStarted))));
                assert_eq!(tried, [ReaderAttempt::new(ReaderKind::FreeMkv, end)].into_iter().chain(unstarted).collect::<Vec<_>>());
                assert!(uploaded.is_empty());
            }
            Case::Damage => {
                assert_eq!(report.end, PassEnd::PassDiscUnreadable);
                assert_eq!(report.unreadable, [Unreadable { index: 1, bytes: Some(3) }]);
                let mut damaged = second.to_vec();
                damaged[..3].fill(0);
                assert_eq!(uploaded, [first.clone(), damaged]);
            }
            Case::Failure => {
                assert_eq!(report.end, PassEnd::PassReaderFailed);
                assert_eq!(report.tried.len(), 1);
                assert_eq!(uploaded, [first.clone()]);
            }
            Case::DigestMismatch => {
                assert_eq!(report.end, PassEnd::PassUploadFailed);
                assert!(uploaded.is_empty());
                let why = format!(
                    "listed file 0 could not be sent: the finish of {} bytes: the core refused it with 409 without a reason this worker knows",
                    first.len()
                );
                assert!(report.detail.contains(&why), "{}", report.detail);
                assert!(pass_ended(&core, "read").await.message.contains(&why));
            }
            Case::Changed | Case::Reordered => {
                assert_eq!(report.end, PassEnd::PassDiscChanged);
                assert!(uploaded.is_empty() && report.tried.is_empty());
                let why = match case {
                    Case::Changed => "the disc's fingerprint is another (NAV_FINGERPRINT_DIFFERS)",
                    _ => "the stream files are not the ones listed (NAV_STREAMS_DIFFER)",
                };
                assert_eq!(report.detail, format!("the drive's check ended PASS_DISC_CHANGED: no reader was started; {why}"));
                assert_eq!(pass_ended(&core, "read").await.message, format!("pass ended: {}", report.detail));
            }
            Case::Cancel => unreachable!(),
        }
    }
    // Eject is serialized behind cancellation, so its reply proves the
    // worker released the drive and its run files before the assertion.
    // A disc that was taken out cannot be ejected: the refusal still comes
    // after the cancel.
    core.push(&Push::Cancel { job: "read".into() }, &[]).await.unwrap();
    core.push(&Push::Eject { drive: source.drive, generation: source.generation, request: "done".into() }, &[]).await.unwrap();
    let (ok, reason) = core
        .wait_for(LIMIT, |e| match e {
            Event::Notice(Notice::Ejected { request, ok, reason }) if request == "done" => Some((ok, reason)),
            _ => None,
        })
        .await
        .expect("drive released");
    if case == Case::Removed {
        assert_eq!((ok, reason), (false, Some(EjectReason::Refused(EjectRefusal::DiscRemoved))));
        fs::rename(dir.join("away"), &slot).unwrap();
    } else {
        assert!(ok, "{reason:?}");
    }
    core.hold_blocks(false);
    assert!(!run_dir.exists());
    assert_eq!(fs::read(&neighbor).unwrap(), b"keep");
    assert_eq!(fs::read(streams.join(first_name)).unwrap(), first);
    assert_eq!(fs::read(streams.join(second_name)).unwrap(), second);
    assert_eq!(core.reads(), 0);
    stop.cancel();
    runner.await.unwrap().unwrap();
    drop(worker);
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn five_concurrent_disc_reads_resume_cancel_and_fail_independently() {
    tokio::time::timeout(LIMIT, async {
        let mut readers = tokio::task::JoinSet::new();
        let gate = Arc::new(Barrier::new(5));
        for case in [Case::Resume, Case::Failure, Case::Damage, Case::DigestMismatch, Case::Cancel] {
            readers.spawn(run(case, gate.clone()));
        }
        while let Some(result) = readers.join_next().await {
            result.unwrap();
        }
    })
    .await
    .expect("all readers stopped");
}

/// The fallback rule, each case on its own worker, all at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reader_falls_back_only_when_it_failed_and_nothing_was_accepted() {
    tokio::time::timeout(LIMIT, async {
        let cases = [
            Case::FallBack,
            Case::FailAfterAccepted,
            Case::Unregistered,
            Case::Incomplete,
            Case::Short,
            Case::Removed,
            Case::Damaged,
            Case::NoReader,
            Case::Retracted,
            Case::KeysMissing,
            Case::ReadError,
            Case::ShortOnly,
            Case::LowerCase,
            Case::LowerCaseEach,
        ];
        let gate = Arc::new(Barrier::new(cases.iter().filter(|c| c.uploads_first()).count()));
        let mut readers = tokio::task::JoinSet::new();
        for case in cases {
            readers.spawn(run(case, gate.clone()));
        }
        while let Some(result) = readers.join_next().await {
            result.unwrap();
        }
    })
    .await
    .expect("all readers stopped");
}

#[tokio::test]
async fn changed_navigation_prevents_any_stream_upload() {
    tokio::time::timeout(LIMIT, run(Case::Changed, Arc::new(Barrier::new(1)))).await.expect("changed disc refused");
}

#[tokio::test]
async fn a_reordered_listing_cannot_upload_streams_at_the_wrong_indices() {
    tokio::time::timeout(LIMIT, run(Case::Reordered, Arc::new(Barrier::new(1)))).await.expect("listing refused");
}

/// A worker over a synthetic disc, for passes that end before a reader. It
/// has FreeMKV, and MakeMKV as its title reader; neither is ever started.
struct Bench {
    dir: std::path::PathBuf,
    core: TestCore,
    source: DriveSource,
    stop: CancellationToken,
    runner: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Bench {
    /// The disc is `files`, each with its bytes.
    async fn start(name: &str, files: &[(&str, &[u8])], set: impl FnOnce(&mut WorkerConfig)) -> Self {
        let dir = temp(name);
        let slot = dir.join("slot");
        for (path, bytes) in files {
            let path = slot.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        let core = TestCore::start().await.unwrap();
        let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), disc_ffmpeg(&dir));
        cfg.optical.reading = scryer_transcode_worker::config::DiscReading::On;
        cfg.optical.fake = Some(slot);
        cfg.optical.fake_readers = Some(vec![FakeReader::new(ReaderKind::FreeMkv), FakeReader::new(ReaderKind::MakeMkv)]);
        cfg.optical.fake_title_reader = Some(MakeMkv { executable: dir.join("never-started"), home: None, stated_registered: true, keyed: KeyHome::default() });
        cfg.scratch_floor_bytes = 0;
        cfg.core = Some(core.addr.into());
        cfg.enrol = Some(core.enrolment());
        set(&mut cfg);
        let stop = CancellationToken::new();
        let worker = Worker::new(cfg, Logger::quiet(), stop.clone()).await.unwrap();
        let runner = tokio::spawn(worker.run());
        let drive = core
            .wait_for(LIMIT, |e| match e {
                Event::CheckIn(c) if c.ffmpeg.does_disc_and_menu_work() => c.optical?.drives.into_iter().find(|d| d.state == DriveState::Ready),
                _ => None,
            })
            .await
            .expect("fixture ready");
        let source = DriveSource { drive: drive.id, generation: drive.generation, fingerprint: None };
        Self { dir, core, source, stop, runner }
    }

    /// The report of a pass of `id`, a job of its own on `source`. Its one
    /// line for people is also the log's `pass ended:` line.
    async fn failed(&self, id: &str, source: DriveSource, pass: Push) -> Box<PassReport> {
        self.core.push(&job(id, source), &[]).await.unwrap();
        self.core.wait_taken(LIMIT, id).await.expect("the job is held");
        self.core.push(&pass, &[]).await.unwrap();
        let report = self
            .core
            .wait_for(LIMIT, |e| match e {
                Event::Report { job, run: 1, report } if job == id => Some(report),
                _ => None,
            })
            .await
            .expect("a report");
        assert_eq!(report.detail.lines().count(), 1, "{id}: {:?}", report.detail);
        assert_eq!(pass_ended(&self.core, id).await.message, format!("pass ended: {}", report.detail));
        report
    }

    /// Let go of a job whose pass failed; the drive takes the next one.
    async fn release(&self, id: &str) {
        self.core.push(&Push::Cancel { job: id.into() }, &[]).await.unwrap();
        self.core.wait_released(LIMIT, id).await.expect("the drive is free");
    }

    /// The source with the disc's fingerprint, from a navigation of it.
    async fn fingerprinted(&self) -> DriveSource {
        self.core.push(&job("nav", self.source.clone()), &[]).await.unwrap();
        // A check-in from before the worker took the job, still on its way
        // when the listing is in, would say below that the drive is free.
        self.core.wait_taken(LIMIT, "nav").await.expect("the navigation job is held");
        self.core.push(&pass("nav", None), &[]).await.unwrap();
        let frame = self
            .core
            .wait_for(LIMIT, |e| match e {
                Event::Uploaded { job, target: Target::Navigation { run: 1 }, data } if job == "nav" => Some(data),
                _ => None,
            })
            .await
            .expect("navigation bytes");
        let fingerprint = Some(scryer_transcode_link::navigation::decode(&frame).unwrap().fingerprint);
        self.core.wait_released(LIMIT, "nav").await.expect("the drive is free");
        DriveSource { fingerprint, ..self.source.clone() }
    }

    async fn finish(self) {
        self.stop.cancel();
        self.runner.await.unwrap().unwrap();
        let _ = fs::remove_dir_all(self.dir);
    }
}

/// A navigation that cannot be read or sent and a title scan of a disc
/// its reader does not take each say why, typed and in one line.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pass_without_a_reader_says_why_it_ended() {
    let bench = Bench::start("no-reader-why", &[("VIDEO_TS/VIDEO_TS.IFO", b"navigation")], |_| {}).await;
    let of = ReadCause::new;

    let stale = DriveSource { generation: bench.source.generation + 1, ..bench.source.clone() };
    let report = bench.failed("stale", stale, pass("stale", None)).await;
    assert_eq!((report.end, report.read_cause), (PassEnd::PassDiscChanged, Some(of(ReadCauseKind::NavigationFailed))));
    assert_eq!(report.detail, "the drive's navigation read ended PASS_DISC_CHANGED: the disc is not the one inserted then (NAV_OTHER_DISC)");
    bench.release("stale").await;

    bench.core.corrupt_next_digest();
    let report = bench.failed("unsent", bench.source.clone(), pass("unsent", None)).await;
    assert_eq!(
        (report.end, report.read_cause),
        (PassEnd::PassUploadFailed, Some(ReadCause { upload: Some(DIGEST_REFUSED), ..of(ReadCauseKind::UploadFailed) }))
    );
    let why = "the disc's navigation was read but could not be sent: the finish of ";
    assert!(report.detail.starts_with(why) && report.detail.ends_with("409 without a reason this worker knows"), "{}", report.detail);
    bench.release("unsent").await;

    // No stream file says what the disc is, so MakeMKV is not asked.
    let source = bench.fingerprinted().await;
    let report = bench.failed("scan", source, pass_of("scan", PassKind::DiscTitleScan, None)).await;
    let end = PassEnd::PassReaderUnavailable;
    assert_eq!(report.end, end);
    assert_eq!(report.tried, [ReaderAttempt::new(ReaderKind::MakeMkv, end).because(Some(of(ReadCauseKind::ReaderNotStarted)))]);
    assert_eq!(report.read_cause, None);
    assert_eq!(report.detail, "MakeMKV ended PASS_READER_UNAVAILABLE: it cannot be used for this disc and was not started");
    bench.finish().await;
}

/// A DVD FreeMKV has no keys for is read by MakeMKV in the same pass, with
/// nobody asked. Where MakeMKV is not registered, the pass ends with
/// FreeMKV's word, and the attempt says what MakeMKV lacks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dvd_falls_back_to_makemkv() {
    const DVD: [(&str, &[u8]); 3] =
        [("VIDEO_TS/VIDEO_TS.IFO", b"navigation"), ("VIDEO_TS/VTS_01_0.VOB", b"the menu"), ("VIDEO_TS/VTS_01_1.VOB", b"first stream")];
    let read = DiscRead {
        readers: vec![ReaderKind::FreeMkv, ReaderKind::MakeMkv],

        files: DVD[1..].iter().map(|(path, bytes)| DiscFile { path: (*path).into(), length: bytes.len() as u64 }).collect(),
    };
    for registered in [true, false] {
        let mut free = FakeReader::new(ReaderKind::FreeMkv);
        free.faults.refuse = Some(PassEnd::PassReaderKeysMissing);
        let mut make = FakeReader::new(ReaderKind::MakeMkv);
        (make.ready, make.missing) = if registered { (true, ReaderMissing::None) } else { (false, ReaderMissing::Registration) };
        make.faults.no_file_events = true;
        let name = format!("dvd-falls-back-{registered}");
        let bench = Bench::start(&name, &DVD, |cfg| cfg.optical.fake_readers = Some(vec![free, make])).await;
        let core = &bench.core;
        core.push(&job("read", bench.fingerprinted().await), &[]).await.unwrap();
        core.wait_taken(LIMIT, "read").await.expect("the job is held");
        core.push(&pass("read", Some(read.clone())), &[]).await.unwrap();
        let mut sent = Vec::new();
        let report = core
            .wait_for(LIMIT, |e| match e {
                Event::Uploaded { job, target: Target::Disc { index, .. }, data } if job == "read" => {
                    sent.push((index, data.to_vec()));
                    None
                }
                Event::Report { job, run: 1, report } if job == "read" => Some(report),
                _ => None,
            })
            .await
            .expect("the read's report");
        let ends: Vec<_> = report.tried.iter().map(|t| (t.reader, t.end)).collect();
        sent.sort();
        if registered {
            assert_eq!((report.end, report.reader), (PassEnd::PassDone, Some(ReaderKind::MakeMkv)));
            assert_eq!(sent, [(0, b"the menu".to_vec()), (1, b"first stream".to_vec())]);
            assert_eq!(ends, [(ReaderKind::FreeMkv, PassEnd::PassReaderKeysMissing), (ReaderKind::MakeMkv, PassEnd::PassDone)]);
        } else {
            assert_eq!(report.end, PassEnd::PassReaderKeysMissing);
            assert!(sent.is_empty());
            assert_eq!(ends, [(ReaderKind::FreeMkv, PassEnd::PassReaderKeysMissing), (ReaderKind::MakeMkv, PassEnd::PassReaderRegistrationRequired)]);
        }
        bench.finish().await;
    }
}

/// The report of one read of the disc `files` by `readers`, what each of them
/// was started for, and what was sent.
async fn read_with(name: &str, files: &[(&str, &[u8])], readers: Vec<FakeReader>, asked: Vec<ReaderKind>) -> (Box<PassReport>, Vec<u64>, Vec<(u32, Vec<u8>)>) {
    let runs: Vec<_> = readers.iter().map(|r| r.runs.clone()).collect();
    let bench = Bench::start(name, files, |cfg| cfg.optical.fake_readers = Some(readers)).await;
    let listed = files.iter().filter(|(path, _)| path.ends_with(".VOB") || path.ends_with(".m2ts"));
    let files = listed.map(|(path, bytes)| DiscFile { path: (*path).into(), length: bytes.len() as u64 }).collect();
    let read = DiscRead { readers: asked, files };
    let core = &bench.core;
    core.push(&job("read", bench.fingerprinted().await), &[]).await.unwrap();
    core.wait_taken(LIMIT, "read").await.expect("the job is held");
    core.push(&pass("read", Some(read)), &[]).await.unwrap();
    let mut sent = Vec::new();
    let report = core
        .wait_for(LIMIT, |e| match e {
            Event::Uploaded { job, target: Target::Disc { index, .. }, data } if job == "read" => {
                sent.push((index, data.to_vec()));
                None
            }
            Event::Report { job, run: 1, report } if job == "read" => Some(report),
            _ => None,
        })
        .await
        .expect("the read's report");
    sent.sort();
    bench.finish().await;
    (report, runs.iter().map(|r| r.load(std::sync::atomic::Ordering::SeqCst)).collect(), sent)
}

const SMALL_DVD: [(&str, &[u8]); 3] =
    [("VIDEO_TS/VIDEO_TS.IFO", b"navigation"), ("VIDEO_TS/VTS_01_0.VOB", b"the menu"), ("VIDEO_TS/VTS_01_1.VOB", b"first stream")];

/// Whatever libdvdcss gives way for, the next reader reads the disc in the
/// same pass, its files are the ones sent, and the attempt says why in a code.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn libdvdcss_gives_way_to_the_next_reader_and_says_why() {
    let of = ReadCause::new;
    let cases = [
        (GaveWay::NotOpened { os: Some(5) }, ReadCause { error: Some(5), ..of(ReadCauseKind::DvdNotOpened) }),
        (GaveWay::KeyNotFound { sector: 300 }, of(ReadCauseKind::DvdKeyNotFound)),
        (GaveWay::StillScrambled { sector: 301 }, of(ReadCauseKind::DvdStillScrambled)),
        (GaveWay::KeyWrong { sector: 302 }, of(ReadCauseKind::DvdKeyWrong)),
        (GaveWay::NotPlaced, of(ReadCauseKind::DvdNotPlaced)),
        (GaveWay::SectorNotRead { sector: 303, os: Some(5) }, ReadCause { error: Some(5), ..of(ReadCauseKind::DvdSectorNotRead) }),
        (GaveWay::ChecksFailed, of(ReadCauseKind::DvdChecksFailed)),
    ];
    for (at, (why, cause)) in cases.into_iter().enumerate() {
        let mut css = FakeReader::new(ReaderKind::DvdCss);
        css.faults.gives_way = Some(why);
        let readers = vec![css, FakeReader::new(ReaderKind::FreeMkv), FakeReader::new(ReaderKind::MakeMkv)];
        let asked = vec![ReaderKind::DvdCss, ReaderKind::FreeMkv, ReaderKind::MakeMkv];
        let (report, runs, sent) = read_with(&format!("dvdcss-gives-way-{at}"), &SMALL_DVD, readers, asked).await;
        assert_eq!((report.end, report.reader), (PassEnd::PassDone, Some(ReaderKind::FreeMkv)), "{why:?}: {}", report.detail);
        let first = &report.tried[0];
        assert_eq!((first.end, first.cause.as_ref()), (why.end(), Some(&cause)));
        assert_eq!(report.tried.iter().map(|t| t.reader).collect::<Vec<_>>(), [ReaderKind::DvdCss, ReaderKind::FreeMkv]);
        assert_eq!(runs, [1, 1, 0]);
        assert_eq!(sent, [(0, b"the menu".to_vec()), (1, b"first stream".to_vec())]);
    }
}

/// The core's list is the order and all of it: libdvdcss reads a DVD when it is
/// named, and a disc whose list leaves it out is read without it, though the
/// worker has it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn libdvdcss_reads_a_dvd_when_the_core_names_it() {
    use ReaderKind::{DvdCss, FreeMkv, MakeMkv};
    const BLU_RAY: [(&str, &[u8]); 2] = [("BDMV/index.bdmv", b"navigation"), (FIRST, b"first stream")];
    let cases: [(&str, &[(&str, &[u8])], &[ReaderKind], Vec<ReaderKind>, ReaderKind); 4] = [
        ("named", &SMALL_DVD, &[DvdCss, FreeMkv, MakeMkv], vec![DvdCss, FreeMkv, MakeMkv], DvdCss),
        // As a worker with `--no-makemkv` has them.
        ("no-makemkv", &SMALL_DVD, &[DvdCss, FreeMkv], vec![DvdCss, FreeMkv], DvdCss),
        ("left-out", &SMALL_DVD, &[DvdCss, FreeMkv, MakeMkv], vec![FreeMkv, MakeMkv], FreeMkv),
        ("blu-ray", &BLU_RAY, &[DvdCss, FreeMkv, MakeMkv], vec![FreeMkv, MakeMkv], FreeMkv),
    ];
    for (name, files, has, asked, by) in cases {
        let readers = has.iter().map(|&kind| FakeReader::new(kind)).collect();
        let (report, runs, sent) = read_with(&format!("dvdcss-order-{name}"), files, readers, asked).await;
        assert_eq!((report.end, report.reader), (PassEnd::PassDone, Some(by)), "{name}: {}", report.detail);
        assert_eq!(runs, has.iter().map(|&kind| u64::from(kind == by)).collect::<Vec<_>>(), "{name}");
        assert_eq!(sent.len(), files.len() - 1, "{name}");
    }
}

const SMALL_BLU_RAY: [(&str, &[u8]); 3] = [("BDMV/index.bdmv", b"navigation"), (FIRST, b"first stream"), (SECOND, b"second stream")];

/// The two discs MakeMKV is named before FreeMKV for, with the list of each:
/// of the DVD libdvdcss is tried first and gives way.
fn makemkv_first() -> [(&'static str, &'static [(&'static str, &'static [u8])], Vec<ReaderKind>); 3] {
    use ReaderKind::{DvdCss, FreeMkv, MakeMkv};
    [("blu-ray", &SMALL_BLU_RAY, vec![MakeMkv, FreeMkv]), ("dvd", &SMALL_DVD, vec![MakeMkv, FreeMkv]), ("dvd-led", &SMALL_DVD, vec![DvdCss, MakeMkv, FreeMkv])]
}

/// libdvdcss that cannot open the disc, which only a list that names it finds
/// out.
fn no_libdvdcss() -> FakeReader {
    let mut css = FakeReader::new(ReaderKind::DvdCss);
    css.faults.gives_way = Some(GaveWay::NotOpened { os: None });
    css
}

/// The files of `disc` as they are to be sent.
fn streams(disc: &[(&str, &[u8])]) -> Vec<(u32, Vec<u8>)> {
    (0..).zip(&disc[1..]).map(|(index, (_, bytes))| (index, bytes.to_vec())).collect()
}

/// MakeMKV named before FreeMKV reads the disc, and FreeMKV is not started.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn makemkv_named_first_reads_the_disc_alone() {
    for (name, disc, asked) in makemkv_first() {
        let led = u64::from(asked[0] == ReaderKind::DvdCss);
        let readers = vec![no_libdvdcss(), FakeReader::new(ReaderKind::FreeMkv), FakeReader::new(ReaderKind::MakeMkv)];
        let (report, runs, sent) = read_with(&format!("makemkv-first-{name}"), disc, readers, asked.clone()).await;
        assert_eq!((report.end, report.reader), (PassEnd::PassDone, Some(ReaderKind::MakeMkv)), "{name}: {}", report.detail);
        assert_eq!(report.tried.iter().map(|t| t.reader).collect::<Vec<_>>(), asked[..asked.len() - 1], "{name}");
        assert_eq!(runs, [led, 0, 1], "{name}");
        assert_eq!(sent, streams(disc), "{name}");
    }
}

/// Whatever keeps MakeMKV from reading the disc, FreeMKV named after it reads
/// it from the start in the same pass while MakeMKV finished no file: FreeMKV's
/// files are the ones sent, and MakeMKV's attempt says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn makemkv_named_first_gives_way_to_freemkv_and_says_why() {
    use PassEnd::*;
    // What it lacks, or how its copy ends: at once, or at its first file.
    #[derive(Debug, Clone, Copy)]
    enum Fails {
        NotInstalled,
        Lacks(ReaderMissing),
        AtOnce(PassEnd),
        BeforeAny,
        Short,
    }
    let unstarted = Some(ReadCauseKind::ReaderNotStarted);
    let cases = [
        (Fails::NotInstalled, PassReaderUnavailable, unstarted),
        (Fails::Lacks(ReaderMissing::Executable), PassReaderUnavailable, unstarted),
        (Fails::Lacks(ReaderMissing::Registration), PassReaderRegistrationRequired, unstarted),
        (Fails::AtOnce(PassReaderUnavailable), PassReaderUnavailable, None),
        (Fails::AtOnce(PassReaderRegistrationRequired), PassReaderRegistrationRequired, None),
        (Fails::AtOnce(PassReaderKeysMissing), PassReaderKeysMissing, None),
        (Fails::AtOnce(PassReaderCannotOpen), PassReaderCannotOpen, None),
        (Fails::AtOnce(PassReaderAuthRefused), PassReaderAuthRefused, None),
        (Fails::AtOnce(PassReaderDriveUnresolved), PassReaderDriveUnresolved, None),
        (Fails::AtOnce(PassReaderFailed), PassReaderFailed, None),
        (Fails::BeforeAny, PassReaderFailed, None),
        (Fails::Short, PassReaderFailed, Some(ReadCauseKind::FileLength)),
    ];
    for (name, disc, asked) in makemkv_first() {
        let led = u64::from(asked[0] == ReaderKind::DvdCss);
        for (at, (fails, end, cause)) in cases.into_iter().enumerate() {
            let mut make = FakeReader::new(ReaderKind::MakeMkv);
            // What it writes is not what is on the disc, so any of it shows.
            make.faults.altered = Some(disc[1].0.into());
            let mut started = 1;
            match fails {
                Fails::NotInstalled => started = 0,
                Fails::Lacks(missing) => (make.ready, make.missing, started) = (false, missing, 0),
                Fails::AtOnce(end) => make.faults.refuse = Some(end),
                Fails::BeforeAny => make.faults.end_before = Some((disc[1].0.into(), end)),
                Fails::Short => make.faults.short = Some(disc[1].0.into()),
            }
            let make_runs = make.runs.clone();
            let mut readers = vec![no_libdvdcss(), FakeReader::new(ReaderKind::FreeMkv)];
            if !matches!(fails, Fails::NotInstalled) {
                readers.push(make);
            }
            let (report, runs, sent) = read_with(&format!("makemkv-gives-way-{name}-{at}"), disc, readers, asked.clone()).await;
            let of = format!("{name}, {fails:?}: {}", report.detail);
            assert_eq!((report.end, report.reader), (PassDone, Some(ReaderKind::FreeMkv)), "{of}");
            assert_eq!(report.tried.iter().map(|t| t.reader).collect::<Vec<_>>(), asked, "{of}");
            let tried = &report.tried[asked.len() - 2];
            assert_eq!((tried.end, tried.cause.as_ref().map(|c| c.kind)), (end, cause), "{of}");
            assert_eq!((&runs[..2], make_runs.load(std::sync::atomic::Ordering::SeqCst)), (&[led, 1][..], started), "{of}");
            assert_eq!(sent, streams(disc), "{of}");
        }
    }
}

/// A damaged disc and a stalled read are the pass's end, with FreeMKV named
/// after MakeMKV or not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn makemkv_named_first_keeps_a_disc_it_found_damaged() {
    use PassEnd::*;
    for (at, end) in [PassReaderReadError, PassReaderHashMismatch, PassDiscUnreadable, PassStalled].into_iter().enumerate() {
        let mut make = FakeReader::new(ReaderKind::MakeMkv);
        make.faults.refuse = Some(end);
        let readers = vec![FakeReader::new(ReaderKind::FreeMkv), make];
        let asked = vec![ReaderKind::MakeMkv, ReaderKind::FreeMkv];
        let (report, runs, sent) = read_with(&format!("makemkv-damaged-{at}"), &SMALL_BLU_RAY, readers, asked).await;
        assert_eq!((report.end, report.reader, report.tried.len()), (end, None, 1), "{}", report.detail);
        assert_eq!((runs, sent.len()), (vec![0, 1], 0), "{end:?}");
    }
}

/// A reader that cannot be used is passed over wherever it is named, and with
/// none left the pass ends as the first did.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reader_that_cannot_be_used_is_passed_over() {
    use ReaderKind::{DvdCss, FreeMkv, MakeMkv};
    let without = |kind, missing| {
        let mut reader = FakeReader::new(kind);
        (reader.ready, reader.missing) = (false, missing);
        reader
    };
    let readers = vec![no_libdvdcss(), without(FreeMkv, ReaderMissing::Executable), FakeReader::new(MakeMkv)];
    let (report, runs, sent) = read_with("passed-over-middle", &SMALL_DVD, readers, vec![DvdCss, FreeMkv, MakeMkv]).await;
    assert_eq!((report.end, report.reader), (PassEnd::PassDone, Some(MakeMkv)), "{}", report.detail);
    assert_eq!((runs, sent), (vec![1, 0, 1], streams(&SMALL_DVD)));

    let readers = vec![without(MakeMkv, ReaderMissing::Registration), without(FreeMkv, ReaderMissing::Keys)];
    let (report, runs, sent) = read_with("passed-over-all", &SMALL_BLU_RAY, readers, vec![MakeMkv, FreeMkv]).await;
    let ends: Vec<_> = report.tried.iter().map(|t| (t.reader, t.end)).collect();
    assert_eq!(ends, [(MakeMkv, PassEnd::PassReaderRegistrationRequired), (FreeMkv, PassEnd::PassReaderKeysMissing)]);
    assert_eq!((report.end, runs, sent.len()), (PassEnd::PassReaderRegistrationRequired, vec![0, 0], 0));
}

/// A core that asks for nothing to be kept: every reader's DVD is looked at
/// before any of it goes up, and a bad one is told as it is, read once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dvd_is_looked_at_whoever_read_it_and_without_a_kept_read() {
    let disc = dvd_titles_disc(&[DvdTitle { cells: &[(0, 199)], still: false }], &dvd_title_video(&[100; 2]), &[200]);
    let files: Vec<(&str, &[u8])> = disc.iter().map(|(path, bytes)| (path.as_str(), bytes.as_slice())).collect();
    let video = "VIDEO_TS/VTS_01_1.VOB";
    for kind in [ReaderKind::FreeMkv, ReaderKind::MakeMkv] {
        for spoiled in [false, true] {
            let mut reader = FakeReader::new(kind);
            // FreeMKV says it read all of it, and MakeMKV cannot tell.
            reader.faults.unknown_damage = kind == ReaderKind::MakeMkv;
            reader.faults.spoiled = spoiled.then(|| (video.into(), 20 * 2048..30 * 2048));
            let runs = reader.runs.clone();
            let bench = Bench::start(&format!("dvd-walked-{kind:?}-{spoiled}"), &files, |cfg| cfg.optical.fake_readers = Some(vec![reader])).await;
            let read = DiscRead { readers: vec![kind], files: vec![DiscFile { path: video.into(), length: 200 * 2048 }] };
            let source = bench.fingerprinted().await;
            bench.core.push(&job("read", source), &[]).await.unwrap();
            bench.core.wait_taken(LIMIT, "read").await.expect("the job is held");
            bench.core.push(&pass("read", Some(read)), &[]).await.unwrap();
            // The notices and the report come on streams of their own.
            let (mut said, mut report, mut sent) = (Vec::new(), None, false);
            let mut checks = None;
            bench
                .core
                .wait_for(LIMIT, |e| {
                    match e {
                        Event::Notice(Notice::PassProgress { job, run: 1, read_bytes, total_bytes, reader_phase, reader, .. }) if job == "read" => {
                            assert_eq!(reader, Some(kind), "every notice names the reader");
                            if reader_phase == Some(ReaderPhase::Checking) {
                                checks = Some((read_bytes.unwrap(), total_bytes.unwrap()));
                            }
                            if said.last() != reader_phase.as_ref() {
                                said.extend(reader_phase);
                            }
                        }
                        Event::Uploaded { job, .. } if job == "read" => sent = true,
                        Event::Report { job, run: 1, report: told } if job == "read" => report = Some(told),
                        _ => {}
                    }
                    (report.is_some() && said.ends_with(&[ReaderPhase::Checking, ReaderPhase::Finished])).then_some(())
                })
                .await
                .expect("the read's report, and its check told as over");
            // Read, then checked, all the titles play, then sent.
            assert!(sent);
            assert_eq!(said.iter().filter(|phase| **phase == ReaderPhase::Checking).count(), 1, "{said:?}");
            assert!(said.ends_with(&[ReaderPhase::Finished, ReaderPhase::Checking, ReaderPhase::Finished]), "{said:?}");
            assert_eq!(checks, Some((200 * 2048, 200 * 2048)));
            let report = report.unwrap();
            let evidence = report.evidence.expect("the evidence");
            let (end, verdict, reread, unreadable) = if spoiled {
                let unreadable = vec![Unreadable { index: 0, bytes: Some(10 * 2048) }];
                (PassEnd::PassDiscUnreadable, TitleVerdict::Damaged, Some(Reread::NotKept), unreadable)
            } else {
                (PassEnd::PassDone, TitleVerdict::Vouched, None, vec![])
            };
            assert_eq!((report.end, evidence.reread, report.unreadable), (end, reread, unreadable), "{kind:?}: {}", report.detail);
            assert_eq!(evidence.titles.iter().map(|t| t.verdict).collect::<Vec<_>>(), [verdict]);
            assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
            bench.finish().await;
        }
    }
}

/// FreeMKV ends short of the disc's bytes and MakeMKV reads it after it:
/// each is told as finished when it ended, the last while its first file
/// still goes up, and MakeMKV as reading again between them. Every notice names
/// the reader it is of.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reader_is_told_as_finished_when_it_ends_however_far_it_read() {
    let mut free = FakeReader::new(ReaderKind::FreeMkv);
    free.faults.no_file_events = true;
    free.faults.skip = Some(SECOND.into());
    let files: [(&str, &[u8]); 3] = [("BDMV/index.bdmv", b"navigation"), (FIRST, b"first stream"), (SECOND, b"second stream")];
    let bench = Bench::start("reader-finished", &files, |cfg| cfg.optical.fake_readers = Some(vec![free, FakeReader::new(ReaderKind::MakeMkv)])).await;
    let core = &bench.core;
    let source = bench.fingerprinted().await;
    core.hold_job("read");
    core.push(&job("read", source), &[]).await.unwrap();
    core.wait_taken(LIMIT, "read").await.expect("the job is held");
    let files = [(FIRST, 12), (SECOND, 13)].map(|(path, length)| DiscFile { path: path.into(), length }).to_vec();
    core.push(&pass("read", Some(DiscRead { readers: vec![ReaderKind::FreeMkv, ReaderKind::MakeMkv], files })), &[]).await.unwrap();

    let (mut said, mut named) = (Vec::new(), Vec::new());
    core.wait_for(LIMIT, |e| {
        match e {
            Event::Notice(Notice::PassProgress { job, run: 1, read_bytes, total_bytes, reader_phase, reader, .. }) if job == "read" => {
                named.push(reader);
                said.push((read_bytes.unwrap(), total_bytes.unwrap(), reader_phase.expect("a disc read names its reader's phase")));
            }
            Event::Uploaded { job, .. } | Event::Report { job, .. } if job == "read" => panic!("the first file's upload is held"),
            _ => {}
        }
        (said.iter().filter(|(.., phase)| *phase == ReaderPhase::Finished).count() == 2).then_some(())
    })
    .await
    .expect("both readers told as finished");
    let first = said.iter().position(|(.., phase)| *phase == ReaderPhase::Finished).unwrap();
    // The navigation and the first stream, of those and the second.
    assert_eq!(said[first], (22, 35, ReaderPhase::Finished), "FreeMKV ended short: {said:?}");
    assert_eq!(said[first + 1].2, ReaderPhase::Reading, "{said:?}");
    let (free, make) = named.split_at(first + 1);
    assert!(free.iter().all(|reader| *reader == Some(ReaderKind::FreeMkv)), "{named:?}");
    assert!(make.iter().all(|reader| *reader == Some(ReaderKind::MakeMkv)), "{named:?}");

    core.hold_blocks(false);
    let end = core
        .wait_for(LIMIT, |e| match e {
            Event::Report { job, run: 1, report } if job == "read" => Some(report.end),
            _ => None,
        })
        .await
        .expect("the read's report");
    assert_eq!(end, PassEnd::PassDone);
    bench.finish().await;
}

/// A reader that ends while the read is busy with an upload, its last
/// progress not taken yet: it is told as finished once, with all it had read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reader_that_ends_behind_an_upload_is_told_as_finished_once_with_all_it_read() {
    let gate = FakeGate { path: SECOND.into(), reached: Arc::new(Notify::new()), open: Arc::new(Notify::new()) };
    let mut free = FakeReader::new(ReaderKind::FreeMkv);
    free.faults.gate = Some(gate.clone());
    let files: [(&str, &[u8]); 3] = [("BDMV/index.bdmv", b"navigation"), (FIRST, b"first stream"), (SECOND, b"second stream")];
    let bench = Bench::start("reader-finished-once", &files, |cfg| cfg.optical.fake_readers = Some(vec![free])).await;
    let core = &bench.core;
    let source = bench.fingerprinted().await;
    core.hold_job("read");
    core.push(&job("read", source), &[]).await.unwrap();
    core.wait_taken(LIMIT, "read").await.expect("the job is held");
    let files = [(FIRST, 12), (SECOND, 13)].map(|(path, length)| DiscFile { path: path.into(), length }).to_vec();
    core.push(&pass("read", Some(DiscRead { readers: vec![ReaderKind::FreeMkv], files })), &[]).await.unwrap();

    // The first file's upload holds the read before the second is copied, so
    // what the reader says from here on waits.
    core.wait_for(LIMIT, |e| matches!(e, Event::BlockHeld { job, .. } if job == "read").then_some(())).await.expect("the first upload is held");
    gate.open.notify_one();
    let ended = |e: &Event| match e {
        Event::Notice(Notice::PassProgress { job, run: 1, read_bytes, total_bytes, reader_phase: Some(ReaderPhase::Finished), .. }) if job == "read" => {
            Some((*read_bytes, *total_bytes))
        }
        _ => None,
    };
    let mut ends = vec![core.wait_for(LIMIT, |e| ended(&e)).await.expect("the reader told as finished")];
    core.hold_blocks(false);
    let end = core
        .wait_for(LIMIT, |e| {
            ends.extend(ended(&e));
            match e {
                Event::Report { job, run: 1, report } if job == "read" => Some(report.end),
                _ => None,
            }
        })
        .await
        .expect("the read's report");
    assert_eq!((end, ends), (PassEnd::PassDone, vec![(Some(35), Some(35))]));
    bench.finish().await;
}

/// A core still checking a file when the link drops: the worker sends the
/// finish again on the next link, is told to wait, and the file it already
/// sent counts. Nothing is read or sent twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finish_still_being_checked_outlives_its_link() {
    let bench = Bench::start("slow-finish", &[("BDMV/index.bdmv", b"navigation"), (FIRST, b"first stream")], |_| {}).await;
    let core = &bench.core;
    let source = bench.fingerprinted().await;
    core.set_retain(vec!["read".into()]);
    core.hold_finishes(true);
    core.push(&job("read", source), &[]).await.unwrap();
    core.wait_taken(LIMIT, "read").await.expect("the job is held");
    let read = DiscRead { readers: vec![ReaderKind::FreeMkv], files: vec![DiscFile { path: FIRST.into(), length: 12 }] };
    core.push(&pass("read", Some(read)), &[]).await.unwrap();
    let disc = Target::Disc { run: 1, index: 0 };
    core.wait_for(LIMIT, |e| matches!(e, Event::FinishHeld { job, target } if job == "read" && target == disc).then_some(()))
        .await
        .expect("the core checks the file");
    core.drop_link();
    let refused = core
        .wait_for(LIMIT, |e| match e {
            Event::FinishRefused { job, target, kind } if job == "read" && target == disc => Some(kind),
            Event::Report { job, report, .. } if job == "read" => panic!("ended while the core checked: {}", report.detail),
            _ => None,
        })
        .await
        .expect("the finish is sent again");
    assert_eq!(refused, ErrorKind::Busy);
    core.hold_finishes(false);
    let mut uploaded = Vec::new();
    let report = core
        .wait_for(LIMIT, |e| match e {
            Event::Uploaded { job, target, data } if job == "read" => {
                uploaded.push((target, data));
                None
            }
            Event::Report { job, run: 1, report } if job == "read" => Some(report),
            _ => None,
        })
        .await
        .expect("a report");
    assert_eq!((report.end, report.detail.as_str()), (PassEnd::PassDone, ""));
    assert_eq!(uploaded, [(disc, b"first stream".to_vec())]);
    bench.finish().await;
}

/// Opens a gate when dropped: a drive thread still blocked at it would keep
/// a failed test from ending.
struct OpenAtEnd(Arc<Notify>);

impl Drop for OpenAtEnd {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

/// A drive that does not answer: the check before a read or a title scan,
/// and the navigation read, stall and do not stop. Each says so, and holds
/// the drive until it has ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drive_that_does_not_answer_says_why_the_pass_ended() {
    let gate = FakeGate { path: "BDMV/index.bdmv".into(), reached: Arc::new(Notify::new()), open: Arc::new(Notify::new()) };
    let _open = OpenAtEnd(gate.open.clone());
    let bench = Bench::start("silent-drive", &[("BDMV/index.bdmv", b"navigation"), (FIRST, b"first stream")], |cfg| {
        cfg.optical.fake_gate = Some(gate.clone());
        // Every pass here blocks at the gate; the few steps before it must
        // each take less than this.
        cfg.timeouts.pass_stall = Duration::from_secs(3);
        cfg.timeouts.stop_wait = Duration::from_millis(10);
    })
    .await;
    let source = DriveSource { fingerprint: Some([9; 32]), ..bench.source.clone() };
    let read = DiscRead { readers: vec![ReaderKind::FreeMkv], files: vec![DiscFile { path: FIRST.into(), length: 12 }] };
    let check = (ReadCauseKind::DriveCheckFailed, "the drive's check ended PASS_STOP_TIMED_OUT: no reader was started");
    let navigation = (ReadCauseKind::NavigationFailed, "the drive's navigation read ended PASS_STOP_TIMED_OUT");
    for (id, pass, (kind, line)) in
        [("read", pass("read", Some(read)), check), ("scan", pass_of("scan", PassKind::DiscTitleScan, None), check), ("nav", pass("nav", None), navigation)]
    {
        let report = bench.failed(id, source.clone(), pass).await;
        assert_eq!(report.end, PassEnd::PassStopTimedOut, "{id}");
        assert_eq!(report.read_cause, Some(ReadCause::new(kind)), "{id}");
        assert_eq!(report.detail, line, "{id}");
        assert!(report.tried.is_empty(), "{id}");
        tokio::time::timeout(LIMIT, gate.reached.notified()).await.expect("the drive is at the gate");
        gate.open.notify_one();
        bench.release(id).await;
    }
    bench.finish().await;
}
