//! A disc read whose files go up in chunks, against the reference core: what
//! is lost on the way is sent again alone, and a failed upload never costs
//! another read of the disc.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use scryer_transcode_command::{DiscFile, DiscRead, PassKind, PassSpec, ReaderKind};
use scryer_transcode_link::api::Target;
use scryer_transcode_link::checkin::DriveState;
use scryer_transcode_link::chunks::{CHUNK, KeptUse, ReadId, Resume};
use scryer_transcode_link::error::ErrorKind;
use scryer_transcode_link::messages::{DriveSource, PassEnd, PassReport, Push, ReaderAttempt};
use scryer_transcode_link::read_cause::{ReadCauseKind, UploadFault, UploadFaultKind, UploadStage};
use scryer_transcode_testcore::chunk_store::Stored;
use scryer_transcode_testcore::fixture::temp;
use scryer_transcode_testcore::server::{ChunkSeen, Event, TestCore};
use scryer_transcode_worker::config::{FakeGate, FakeReader, WorkerConfig};
use scryer_transcode_worker::fault;
use scryer_transcode_worker::fsx::WORK_DIR;
use scryer_transcode_worker::logging::Logger;
use scryer_transcode_worker::worker::Worker;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const LIMIT: Duration = Duration::from_secs(180);
const SECOND: &str = "BDMV/STREAM/00002.m2ts";
const SECOND_DATA: &[u8] = b"second stream";
const DAY: Option<Resume> = Some(Resume { keep_secs: 24 * 3600 });

/// The first stream: three chunks and a short one, no two alike.
fn first_data() -> Vec<u8> {
    (0..3 * CHUNK + 5).map(|i| (i / CHUNK * 31 + i % 251) as u8).collect()
}

/// The chunks of both streams.
const CHUNKS: u64 = 5;

struct Rig {
    core: TestCore,
    dir: PathBuf,
    cfg: WorkerConfig,
    running: Option<(CancellationToken, JoinHandle<anyhow::Result<()>>)>,
    /// How often the reader was started.
    reads: Arc<AtomicU64>,
    source: DriveSource,
    spec: PassSpec,
}

fn spec(kind: PassKind, disc_read: Option<DiscRead>) -> PassSpec {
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
        disc_read,
        title_read: None,
        stills: None,
        preview_clip: None,
    }
}

impl Rig {
    async fn new(tag: &str, reader: FakeReader) -> Self {
        Self::with(tag, vec![reader]).await
    }

    /// A worker with `readers`, tried in this order; `reads` counts the
    /// first's.
    async fn with(tag: &str, readers: Vec<FakeReader>) -> Self {
        let dir = temp(&format!("resume-{tag}"));
        let slot = dir.join("slot");
        fs::create_dir_all(slot.join("BDMV/STREAM")).unwrap();
        fs::write(slot.join("BDMV/index.bdmv"), b"navigation").unwrap();
        fs::write(slot.join("BDMV/STREAM/00001.m2ts"), first_data()).unwrap();
        fs::write(slot.join(SECOND), SECOND_DATA).unwrap();
        let core = TestCore::start().await.unwrap();
        let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), dir.join("missing-ffmpeg"));
        cfg.optical.enabled = true;
        cfg.optical.fake = Some(slot);
        let reads = readers[0].runs.clone();
        let kinds = readers.iter().map(|r| r.kind).collect();
        cfg.optical.fake_readers = Some(readers);
        cfg.scratch_floor_bytes = 0;
        cfg.intervals.heartbeat = Duration::from_millis(200);
        cfg.core = Some(core.addr.to_string());
        cfg.enrol = Some(core.enrolment());
        let source = DriveSource { drive: String::new(), generation: 0, fingerprint: None };
        let mut rig = Self { core, dir, cfg, running: None, reads, source, spec: spec(PassKind::DiscNavigation, None) };
        rig.start().await;
        let (report, uploads) = rig.run("nav", None).await;
        assert_eq!(report.end, PassEnd::PassDone);
        let nav = scryer_transcode_link::navigation::decode(&uploads[0].1).unwrap();
        rig.source.fingerprint = Some(nav.fingerprint);
        let files = nav.entries.into_iter().filter(|e| e.path.starts_with("BDMV/STREAM/")).map(|e| DiscFile { path: e.path, length: e.length }).collect();
        rig.spec = spec(PassKind::DiscRead, Some(DiscRead { readers: kinds, files }));
        rig
    }

    async fn start(&mut self) {
        let stop = CancellationToken::new();
        let worker = Worker::new(self.cfg.clone(), Logger::quiet(), stop.clone()).await.unwrap();
        self.running = Some((stop, tokio::spawn(worker.run())));
        let drive = self
            .core
            .wait_for(LIMIT, |e| match e {
                Event::CheckIn(c) => {
                    let optical = c.optical?;
                    assert!(optical.resume_reads);
                    optical.drives.into_iter().find(|d| d.state == DriveState::Ready)
                }
                _ => None,
            })
            .await
            .expect("the drive checked in ready");
        (self.source.drive, self.source.generation) = (drive.id, drive.generation);
    }

    async fn stop(&mut self) {
        if let Some((stop, runner)) = self.running.take() {
            stop.cancel();
            tokio::time::timeout(LIMIT, runner).await.expect("the worker stopped").unwrap().unwrap();
            self.core.wait_for(LIMIT, |e| matches!(e, Event::Closed).then_some(())).await.expect("its connection closed");
        }
    }

    /// One job with one pass to its report, then the job let go.
    async fn run(&self, job: &str, resume: Option<Resume>) -> (Box<PassReport>, Vec<(Target, Vec<u8>)>) {
        let drive = Push::Job {
            job: job.into(),
            resource: Some(format!("drive:{}", self.source.drive)),
            drive: Some(self.source.clone()),
            handle: String::new(),
            size: 0,
            prefetch: vec![],
            slice_units: None,
        };
        self.core.set_retain(vec![job.into()]);
        self.core.push(&drive, &[]).await.unwrap();
        self.core.wait_taken(LIMIT, job).await.expect("the job is held");
        let pass = Push::Pass { job: job.into(), run: 1, keep_from: None, mapped: None, resume, spec: Box::new(self.spec.clone()) };
        self.core.push(&pass, &[]).await.unwrap();
        let mut uploads = Vec::new();
        let report = self
            .core
            .wait_for(LIMIT, |e| match e {
                Event::Uploaded { job: j, target, data } if j == job => {
                    uploads.push((target, data));
                    None
                }
                Event::Report { job: j, report, .. } if j == job => Some(report),
                _ => None,
            })
            .await
            .expect("a report");
        self.core.push(&Push::Cancel { job: job.into() }, &[]).await.unwrap();
        self.core
            .wait_for(LIMIT, |e| match e {
                Event::CheckIn(c) if c.status.jobs.is_empty() && c.optical.as_ref()?.drives.iter().any(|d| d.state == DriveState::Ready) => Some(()),
                _ => None,
            })
            .await
            .expect("the drive is free");
        (report, uploads)
    }

    /// A read whose every finish is refused once its reader has ended, so its
    /// pass ends upload failed. For a rig with [`late_reader`].
    async fn fail_upload(&self, job: &str) {
        self.core.refuse_chunked_finishes(Some(0));
        let (report, uploads) = self.run(job, DAY).await;
        self.core.refuse_chunked_finishes(None);
        assert_eq!(report.end, PassEnd::PassUploadFailed, "{}", report.detail);
        assert!(uploads.is_empty());
        assert_eq!(self.reads(), 1);
        assert_eq!(fs::metadata(self.kept().join("f0")).unwrap().len(), first_data().len() as u64);
    }

    fn reads(&self) -> u64 {
        self.reads.load(Ordering::SeqCst)
    }

    fn id(&self) -> ReadId {
        ReadId::of(&self.source.fingerprint.unwrap(), &self.spec).unwrap()
    }

    fn kept(&self) -> PathBuf {
        self.dir.join("scratch").join(WORK_DIR).join("kept").join(self.id().to_string())
    }

    /// Wait until the worker says it keeps nothing and the read's folder is
    /// gone, which a pass does after its report.
    async fn keeps_nothing(&self) {
        let none = |e| {
            let kept_bytes = match e {
                Event::CheckIn(c) => c.status.scratch.kept_bytes,
                Event::Heartbeat(h) => h.status.scratch.kept_bytes,
                _ => return None,
            };
            (kept_bytes == 0 && !self.kept().exists()).then_some(())
        };
        self.core.wait_for(LIMIT, none).await.expect("the kept read is gone");
    }

    async fn end(mut self) {
        self.stop().await;
        fs::remove_dir_all(&self.dir).unwrap();
    }
}

fn whole() -> Vec<(Target, Vec<u8>)> {
    vec![(Target::Disc { run: 1, index: 0 }, first_data()), (Target::Disc { run: 1, index: 1 }, SECOND_DATA.to_vec())]
}

/// What became of each chunk sent, by file and chunk, in that order.
fn sent(seen: &[ChunkSeen]) -> Vec<(u32, u32, Option<Stored>)> {
    let mut sent: Vec<_> = seen
        .iter()
        .map(|c| match c.target {
            Target::Disc { index, .. } | Target::Title { index, .. } => (index, c.index, c.stored),
            other => panic!("a chunk of {other:?}"),
        })
        .collect();
    sent.sort_by_key(|(file, chunk, _)| (*file, *chunk));
    sent
}

fn all_written() -> Vec<(u32, u32, Option<Stored>)> {
    [(0, 0), (0, 1), (0, 2), (0, 3), (1, 0)].map(|(file, chunk)| (file, chunk, Some(Stored::Written))).to_vec()
}

fn reader() -> FakeReader {
    FakeReader::new(ReaderKind::FreeMkv)
}

/// A reader whose files are taken when it ends, so an upload that fails
/// fails after it.
fn late_reader() -> FakeReader {
    let mut late = reader();
    late.faults.no_file_events = true;
    late
}

/// Stop before copying `path`; the test rings `open`.
fn gate(path: &str) -> FakeGate {
    FakeGate { path: path.into(), reached: Arc::default(), open: Arc::default() }
}

const BUSY: UploadFault = UploadFault { stage: UploadStage::Finish, kind: UploadFaultKind::Busy, status: Some(503), reason: Some(ErrorKind::Busy) };

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_lost_mid_file_costs_no_chunk_the_core_verified() {
    let rig = Rig::new("drop", reader()).await;
    // The second chunk is stored and its answer never heard.
    rig.core.drop_link_after_chunks(2).await;
    let (report, uploads) = rig.run("read", DAY).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(uploads, whole());
    let seen = rig.core.take_chunks_seen();
    assert_eq!(sent(&seen), all_written(), "each chunk arrived once");
    assert_eq!(seen.iter().map(|c| c.bytes).sum::<u64>(), (first_data().len() + SECOND_DATA.len()) as u64);
    // The worker sent none again either: at most those cut off on their way
    // when the link went, which the core never saw whole.
    let kept = report.kept.unwrap();
    assert!((CHUNKS..CHUNKS + 4).contains(&kept.chunks_sent), "{kept:?}");
    assert_eq!(rig.reads(), 1);
    rig.keeps_nothing().await;
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chunk_changed_on_its_way_is_sent_again_alone() {
    let rig = Rig::new("corrupt", reader()).await;
    rig.core.corrupt_next_chunk(1);
    let (report, uploads) = rig.run("read", DAY).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(uploads, whole());
    let mut expected = all_written();
    expected.insert(1, (0, 1, None));
    assert_eq!(sent(&rig.core.take_chunks_seen()), expected);
    assert_eq!(report.kept, Some(KeptUse { files: 0, damaged: 0, chunks_sent: CHUNKS + 1, chunks_held: 0 }));
    rig.end().await;
}

/// A failed upload, then a new job for the same disc: the reader is not
/// started again, and only what the core does not hold is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_upload_is_taken_up_by_the_next_run_without_the_reader() {
    let rig = Rig::new("failed", late_reader()).await;
    rig.fail_upload("one").await;
    // The first file's chunks arrived; its finish was refused.
    assert_eq!(sent(&rig.core.take_chunks_seen()), all_written()[..4]);
    let (report, uploads) = rig.run("two", DAY).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(uploads, whole());
    assert_eq!(sent(&rig.core.take_chunks_seen()), all_written()[4..]);
    assert_eq!(report.kept, Some(KeptUse { files: 2, damaged: 0, chunks_sent: 1, chunks_held: 4 }));
    assert_eq!((report.reader, report.tried.len()), (Some(ReaderKind::FreeMkv), 0));
    assert_eq!(rig.reads(), 1);
    rig.keeps_nothing().await;
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kept_read_outlives_the_worker_and_a_core_that_forgot_gets_it_all_again() {
    let mut rig = Rig::new("restart", late_reader()).await;
    rig.fail_upload("one").await;
    rig.stop().await;
    rig.core.forget_read(rig.id()).unwrap();
    rig.core.take_chunks_seen();
    rig.start().await;
    let (report, uploads) = rig.run("two", DAY).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(uploads, whole());
    assert_eq!(sent(&rig.core.take_chunks_seen()), all_written());
    assert_eq!(report.kept, Some(KeptUse { files: 2, damaged: 0, chunks_sent: CHUNKS, chunks_held: 0 }));
    assert_eq!(rig.reads(), 1);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kept_file_that_changed_on_the_worker_is_read_again() {
    let rig = Rig::new("damaged", late_reader()).await;
    rig.fail_upload("one").await;
    let kept = rig.kept().join("f0");
    let mut data = fs::read(&kept).unwrap();
    data[2 * CHUNK as usize + 7] ^= 1;
    fs::write(&kept, data).unwrap();
    // Without the core's copy the damaged chunk has to be sent.
    rig.core.forget_read(rig.id()).unwrap();
    let (report, uploads) = rig.run("two", DAY).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    // The file that was whole went up first, from the kept copy.
    let mut uploads = uploads;
    uploads.sort_by_key(|(target, _)| *target != Target::Disc { run: 1, index: 0 });
    assert_eq!(uploads, whole());
    let kept = report.kept.unwrap();
    assert_eq!((kept.files, kept.damaged), (2, 1));
    assert_eq!(report.tried, [ReaderAttempt::new(ReaderKind::FreeMkv, PassEnd::PassDone)]);
    assert_eq!(rig.reads(), 2);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lapsed_or_released_read_is_removed_and_nothing_beside_it() {
    let rig = Rig::new("lapse", late_reader()).await;
    let beside = rig.kept().with_file_name("beside");
    fs::create_dir_all(&beside).unwrap();
    fs::write(beside.join("a"), b"a").unwrap();
    rig.fail_upload("one").await;
    rig.core.release_read(rig.id()).await.unwrap();
    rig.keeps_nothing().await;
    // Kept for a second after its pass.
    rig.core.refuse_chunked_finishes(Some(0));
    let (report, _) = rig.run("two", Some(Resume { keep_secs: 1 })).await;
    assert_eq!((report.end, rig.reads()), (PassEnd::PassUploadFailed, 2));
    rig.keeps_nothing().await;
    assert_eq!(fs::read(beside.join("a")).unwrap(), b"a");
    rig.end().await;
}

/// The core restarts between two runs while the worker stays connected: what
/// it had stored is still verified.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_core_that_restarted_still_holds_what_it_verified() {
    let rig = Rig::new("core-restart", late_reader()).await;
    rig.fail_upload("one").await;
    rig.core.take_chunks_seen();
    rig.core.reopen_store().unwrap();
    let (report, uploads) = rig.run("two", DAY).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(uploads, whole());
    assert_eq!(sent(&rig.core.take_chunks_seen()), all_written()[4..]);
    assert_eq!(report.kept, Some(KeptUse { files: 2, damaged: 0, chunks_sent: 1, chunks_held: 4 }));
    assert_eq!(rig.reads(), 1);
    rig.end().await;
}

/// The core's own copy is what counts of a chunk it holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chunk_the_core_holds_may_change_on_the_worker() {
    let rig = Rig::new("damaged-held", late_reader()).await;
    rig.fail_upload("one").await;
    let kept = rig.kept().join("f0");
    let mut data = fs::read(&kept).unwrap();
    data[7] ^= 1;
    fs::write(&kept, data).unwrap();
    let (report, uploads) = rig.run("two", DAY).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(uploads, whole());
    assert_eq!(report.kept, Some(KeptUse { files: 2, damaged: 0, chunks_sent: 1, chunks_held: 4 }));
    assert_eq!(rig.reads(), 1);
    rig.end().await;
}

/// A core with no room for the read answers so, and the reader does not go on
/// with a disc nobody can take.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_core_without_room_stops_the_reader() {
    let mut gated = reader();
    // Never opened: only being stopped ends this reader.
    gated.faults.gate = Some(gate(SECOND));
    let rig = Rig::new("store-full", gated).await;
    rig.core.fail_store(Some(std::io::ErrorKind::StorageFull));
    let (report, uploads) = rig.run("read", DAY).await;
    assert_eq!(report.end, PassEnd::PassUploadFailed, "{}", report.detail);
    assert!(uploads.is_empty());
    let cause = report.tried[0].cause.clone().unwrap();
    assert_eq!((cause.kind, cause.file), (ReadCauseKind::UploadFailed, Some(0)));
    assert_eq!(cause.upload.unwrap().reason, Some(ErrorKind::StoreFull));
    assert_eq!(rig.reads(), 1);
    rig.keeps_nothing().await;
    rig.end().await;
}

/// A busy core does not stop the reader. When the reader then fails, its
/// attempt says both, and the next reader, which has room only because what
/// the first one left is gone, has its files go up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upload_held_back_is_in_the_cause_of_the_reader_that_then_failed() {
    let (mut failing, mut next) = (reader(), FakeReader::new(ReaderKind::MakeMkv));
    failing.faults.end_before = Some((SECOND.into(), PassEnd::PassReaderFailed));
    let start = gate("BDMV/STREAM/00001.m2ts");
    next.faults.gate = Some(start.clone());
    let second_reads = next.runs.clone();
    let rig = Rig::with("held-back", vec![failing, next]).await;
    fault::set_patience("read", Duration::from_secs(1));
    let (kept, disc) = (rig.kept(), (first_data().len() + SECOND_DATA.len()) as u64);
    let taken_in = move || ["f0", "f1"].iter().filter_map(|n| fs::metadata(kept.join(n)).ok()).map(|m| m.len()).sum::<u64>();
    fault::set_free(&rig.dir.join("scratch").join(WORK_DIR), move || disc - taken_in());
    rig.core.busy_chunked_finishes(Some(0));
    let answers_again = async {
        tokio::time::timeout(LIMIT, start.reached.notified()).await.expect("the next reader started");
        rig.core.busy_chunked_finishes(None);
        start.open.notify_one();
    };
    let ((report, uploads), ()) = tokio::join!(rig.run("read", DAY), answers_again);
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(uploads, whole());
    let first = &report.tried[0];
    assert_eq!((first.reader, first.end), (ReaderKind::FreeMkv, PassEnd::PassReaderFailed));
    assert_eq!(first.cause.as_ref().unwrap().upload, Some(BUSY));
    assert_eq!(report.tried[1], ReaderAttempt::new(ReaderKind::MakeMkv, PassEnd::PassDone));
    assert_eq!((rig.reads(), second_reads.load(Ordering::SeqCst)), (1, 1));
    rig.keeps_nothing().await;
    rig.end().await;
}

/// A core busy until the pass gives up: the disc was read once, whole, and
/// the next run sends it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_busy_core_does_not_cost_the_read() {
    let rig = Rig::new("busy", reader()).await;
    fault::set_patience("one", Duration::from_secs(1));
    rig.core.busy_chunked_finishes(Some(0));
    let (report, uploads) = rig.run("one", DAY).await;
    rig.core.busy_chunked_finishes(None);
    assert_eq!(report.end, PassEnd::PassUploadFailed, "{}", report.detail);
    assert!(uploads.is_empty());
    assert_eq!(report.tried[0].cause.as_ref().unwrap().upload, Some(BUSY));
    let (report, uploads) = rig.run("two", DAY).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(uploads, whole());
    assert_eq!(rig.reads(), 1);
    rig.end().await;
}

/// A reader that did not end done leaves nothing to take up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_that_failed_is_not_kept() {
    let mut failing = reader();
    failing.faults.end_before = Some((SECOND.into(), PassEnd::PassReaderFailed));
    let rig = Rig::new("reader-failed", failing).await;
    let (report, uploads) = rig.run("read", DAY).await;
    assert_eq!(report.end, PassEnd::PassReaderFailed);
    assert_eq!(uploads, whole()[..1]);
    rig.keeps_nothing().await;
    rig.end().await;
}

/// A core that does not ask for it gets blocks, and the worker keeps nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_core_gets_the_files_as_before() {
    let rig = Rig::new("older-core", reader()).await;
    rig.core.corrupt_next_digest();
    let (report, uploads) = rig.run("one", None).await;
    assert_eq!((report.end, report.kept), (PassEnd::PassUploadFailed, None));
    assert!(uploads.is_empty());
    assert!(!rig.kept().exists());
    let (report, uploads) = rig.run("two", None).await;
    assert_eq!((report.end, report.kept), (PassEnd::PassDone, None));
    assert_eq!(uploads, whole());
    assert_eq!(rig.reads(), 2);
    assert!(rig.core.take_chunks_seen().is_empty());
    rig.end().await;
}
