//! A disc read whose files go up in chunks, against the reference core: what
//! is lost on the way is sent again alone, and a failed upload never costs
//! another read of the disc.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(unix)]
use scryer_transcode_command::{CLIP_UNIT, ClipRange, RangeRead};
use scryer_transcode_command::{DiscFile, DiscRead, PassKind, PassSpec, ReaderKind};
use scryer_transcode_link::api::Target;
use scryer_transcode_link::blake3_digest;
use scryer_transcode_link::checkin::{DriveState, ReaderMissing};
use scryer_transcode_link::chunks::{AcceptedFile, CHUNK, FileDamage, KeptUse, ReadId, Resume};
#[cfg(unix)]
use scryer_transcode_link::clip_ranges::{self, RangeOutcome};
#[cfg(unix)]
use scryer_transcode_link::early_previews::{self, EarlyPreviewFault, EarlyPreviewsState, MissingPreview, PreviewFacts};
use scryer_transcode_link::error::ErrorKind;
use scryer_transcode_link::evidence::{DiscEvidence, FaultFound, FileFinding, ReaderWord, Reread, SectorAt, SectorFault, TitleVerdict, Undecided};
use scryer_transcode_link::log::Level;
use scryer_transcode_link::menu_clips::{MenuClipsFault, MenuClipsReason};
use scryer_transcode_link::menu_pages::{
    self, DiscLanguage, DrawnTargetKind, MenuPages, MenuPagesFault, MenuPagesKind, MenuPagesPartial, MenuPagesSource, MenuPagesState,
};
use scryer_transcode_link::messages::{DriveSource, Notice, PassEnd, PassReport, Push, ReaderAttempt, ReaderPhase, Unreadable};
use scryer_transcode_link::navigation_fault::{IoFault, IoFaultKind, NavigationFault, NavigationFaultKind};
use scryer_transcode_link::read_cause::{ReadCauseKind, UploadFault, UploadFaultKind, UploadStage};
use scryer_transcode_testcore::chunk_store::Stored;
use scryer_transcode_testcore::fixture::temp;
use scryer_transcode_testcore::server::{ChunkSeen, Event, TestCore};
use scryer_transcode_testcore::standin::disc_ffmpeg;
#[cfg(unix)]
use scryer_transcode_testcore::standin::{STILL, disc_ffmpeg_black_stills, disc_ffmpeg_stills};
use scryer_transcode_worker::config::menu_fixture::{self, DVD_MENU, EPISODE_CLIP, MENU_CLIP, dvd_menu_disc, menu_clip, menu_disc};
#[cfg(unix)]
use scryer_transcode_worker::config::{FakeDisc, FakeRanges};
use scryer_transcode_worker::config::{FakeFaults, FakeGate, FakeMenuClips, FakeReader, GaveWay, JavaFiles, WorkerConfig};
use scryer_transcode_worker::fault;
use scryer_transcode_worker::fsx::WORK_DIR;
use scryer_transcode_worker::logging::Logger;
use scryer_transcode_worker::worker::{StartFailure, Worker};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

mod common;
use common::scratch_let_go;
mod java_program;

/// What the shared assembler puts a disc's files in.
mod disc {
    #[derive(Default)]
    pub struct MemoryDisc(pub Vec<(String, Vec<u8>)>);

    impl MemoryDisc {
        pub fn new() -> Self {
            Self::default()
        }

        pub fn insert(&mut self, path: impl Into<String>, bytes: Vec<u8>) {
            self.0.push((path.into(), bytes));
        }
    }
}

const LIMIT: Duration = Duration::from_secs(180);
const SECOND: &str = "BDMV/STREAM/00002.m2ts";
const SECOND_DATA: &[u8] = b"second stream";
/// Only on the disc of [`Rig::three`].
const THIRD: &str = "BDMV/STREAM/00003.m2ts";
const THIRD_DATA: &[u8] = b"third stream";
/// The read of a disc whose menu is to come first.
const MENU_FIRST: Option<Resume> = Some(Resume { keep_secs: 24 * 3600, menu_first: true, hold: false, size_later: false });
const DAY: Option<Resume> = Some(Resume { keep_secs: 24 * 3600, menu_first: false, hold: false, size_later: false });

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
    menu_language: Option<DiscLanguage>,
    early_previews: bool,
    /// The frames of menu pages that came up to a report, apart from the
    /// files of the pass.
    pages: Mutex<Vec<Vec<u8>>>,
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
        range_read: None,
        stills: None,
        preview_clip: None,
        menu_text: None,
    }
}

impl Rig {
    async fn new(tag: &str, reader: FakeReader) -> Self {
        Self::with(tag, vec![reader]).await
    }

    /// A worker with `readers`, tried in this order; `reads` counts the
    /// first's.
    async fn with(tag: &str, readers: Vec<FakeReader>) -> Self {
        Self::of(tag, readers, &[]).await
    }

    /// A disc with a third stream.
    async fn three(tag: &str, reader: FakeReader) -> Self {
        Self::of(tag, vec![reader], &[(THIRD, THIRD_DATA)]).await
    }

    async fn of(tag: &str, readers: Vec<FakeReader>, more: &[(&str, &[u8])]) -> Self {
        let mut files = vec![("BDMV/index.bdmv", b"navigation".to_vec()), ("BDMV/STREAM/00001.m2ts", first_data()), (SECOND, SECOND_DATA.to_vec())];
        files.extend(more.iter().map(|(path, data)| (*path, data.to_vec())));
        Self::disc(tag, readers, &files, None).await
    }

    /// A disc of `files`, whose menu clips `menu_clips` fetches.
    async fn disc(tag: &str, readers: Vec<FakeReader>, files: &[(&str, Vec<u8>)], menu_clips: Option<FakeMenuClips>) -> Self {
        let dir = temp(&format!("resume-{tag}"));
        let slot = dir.join("slot");
        for (path, data) in files {
            fs::create_dir_all(slot.join(path).parent().unwrap()).unwrap();
            fs::write(slot.join(path), data).unwrap();
        }
        let core = TestCore::start().await.unwrap();
        let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), disc_ffmpeg(&dir));
        cfg.optical.reading = scryer_transcode_worker::config::DiscReading::On;
        cfg.optical.fake = Some(slot);
        let reads = readers[0].runs.clone();
        let kinds = readers.iter().map(|r| r.kind).collect();
        cfg.optical.fake_readers = Some(readers);
        cfg.optical.fake_menu_clips = menu_clips;
        cfg.scratch_floor_bytes = 0;
        cfg.intervals.heartbeat = Duration::from_millis(200);
        cfg.core = Some(core.addr.into());
        cfg.enrol = Some(core.enrolment());
        let source = DriveSource { drive: String::new(), generation: 0, fingerprint: None };
        let mut rig = Self {
            core,
            dir,
            cfg,
            running: None,
            reads,
            source,
            spec: spec(PassKind::DiscNavigation, None),
            menu_language: None,
            early_previews: false,
            pages: Mutex::default(),
        };
        rig.start().await;
        let (report, uploads) = rig.run("nav", None).await;
        assert_eq!(report.end, PassEnd::PassDone);
        let nav = scryer_transcode_link::navigation::decode(&uploads[0].1).unwrap();
        rig.source.fingerprint = Some(nav.fingerprint);
        let files = nav
            .entries
            .into_iter()
            .filter(|e| e.path.starts_with("BDMV/STREAM/") || e.path.ends_with(".VOB"))
            .map(|e| DiscFile { path: e.path, length: e.length })
            .collect();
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
                Event::CheckIn(c) if c.ffmpeg.does_disc_and_menu_work() => {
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
            scratch_let_go(&self.cfg.scratch, LIMIT).await;
        }
    }

    /// One job with one pass.
    async fn push(&self, job: &str, resume: Option<Resume>) {
        self.try_push(job, resume).await.unwrap();
    }

    /// One job with one pass, which the core may not grant to this worker.
    async fn try_push(&self, job: &str, resume: Option<Resume>) -> anyhow::Result<()> {
        let drive = Push::Job {
            title: None,
            kept: None,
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
        let pass = Push::Pass {
            menu_language: self.menu_language,
            early_previews: self.early_previews,
            title: None,
            job: job.into(),
            run: 1,
            keep_from: None,
            mapped: None,
            resume,
            spec: Box::new(self.spec.clone()),
        };
        self.core.push(&pass, &[]).await.map(|_| ())
    }

    /// One job with one pass to its report, then the job let go.
    async fn run(&self, job: &str, resume: Option<Resume>) -> (Box<PassReport>, Vec<(Target, Vec<u8>)>) {
        self.push(job, resume).await;
        self.report(job).await
    }

    /// The report of `job`, whose pass runs, then the job let go.
    async fn report(&self, job: &str) -> (Box<PassReport>, Vec<(Target, Vec<u8>)>) {
        let mut uploads = Vec::new();
        let report = self
            .core
            .wait_for(LIMIT, |e| match e {
                Event::Uploaded { job: j, target, data } if j == job => {
                    match target {
                        Target::MenuPages { run: 1 } => self.pages.lock().unwrap().push(data),
                        _ => uploads.push((target, data)),
                    }
                    None
                }
                Event::Report { job: j, report, .. } if j == job => Some(report),
                _ => None,
            })
            .await
            .expect("a report");
        self.let_go(job).await;
        (report, uploads)
    }

    /// Let `job`, whose pass has reported, go, and wait for its drive.
    async fn let_go(&self, job: &str) {
        self.core.push(&Push::Cancel { job: job.into() }, &[]).await.unwrap();
        self.core
            .wait_for(LIMIT, |e| match e {
                Event::CheckIn(c) if c.status.jobs.is_empty() && c.optical.as_ref()?.drives.iter().any(|d| d.state == DriveState::Ready) => Some(()),
                _ => None,
            })
            .await
            .expect("the drive is free");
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

    /// What the core stored of how well each of `files` was read.
    fn said(&self, files: u32) -> Vec<Option<AcceptedFile>> {
        (0..files).map(|index| self.core.said(self.id(), index).unwrap()).collect()
    }

    /// The reader is at the third file, and the worker noted the damage of the
    /// second, as it does once it hears that was accepted.
    async fn second_is_noted(&self, third: &FakeGate) {
        let noted = async {
            third.reached.notified().await;
            while !fs::read_to_string(self.kept().join("read.json")).is_ok_and(|json| json.contains(r#""bytes":4"#)) {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(LIMIT, noted).await.expect("the damage of the second file is noted");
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
        let last = std::sync::Mutex::new(None);
        let none = |e| {
            let kept_bytes = match e {
                Event::CheckIn(c) => c.status.scratch.kept_bytes,
                Event::Heartbeat(h) => h.status.scratch.kept_bytes,
                _ => return None,
            };
            *last.lock().unwrap() = Some(kept_bytes);
            (kept_bytes == 0 && !self.kept().exists()).then_some(())
        };
        let gone = self.core.wait_for(LIMIT, none).await;
        let (said, folder) = (*last.lock().unwrap(), self.kept().exists());
        assert!(gone.is_some(), "the kept read is gone: the worker last said it keeps {said:?} bytes, and its folder is there: {folder}");
    }

    async fn end(mut self) {
        self.stop().await;
        fs::remove_dir_all(&self.dir).unwrap();
    }
}

/// What is said of file `index`, read whole by [`reader`] as `data`.
fn good(index: u32, data: &[u8]) -> AcceptedFile {
    AcceptedFile {
        index,
        blake3: blake3_digest(data),
        reader: ReaderKind::FreeMkv,
        unreadable: None,
        hashes_unverified: false,
        provisional: false,
        reads_disagree: false,
    }
}

/// The second stream as a reader that could not read its first four bytes
/// writes it, and what is said of it.
fn bad_second() -> AcceptedFile {
    let mut data = SECOND_DATA.to_vec();
    data[..4].fill(0);
    AcceptedFile { unreadable: Some(FileDamage { bytes: Some(4) }), ..good(1, &data) }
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

/// A copy that ends `end` just before `path`.
fn fails_before(path: &str, end: PassEnd) -> FakeFaults {
    FakeFaults { end_before: Some((path.into(), end)), ..FakeFaults::default() }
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
    let disc = (first_data().len() + SECOND_DATA.len()) as u64;
    assert_eq!(report.tried, [ReaderAttempt::new(ReaderKind::FreeMkv, PassEnd::PassDone).having_read(disc, disc)]);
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
    let (report, _) = rig.run("two", Some(Resume { keep_secs: 1, menu_first: false, hold: false, size_later: false })).await;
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

/// The core's store refuses the first file while the reader runs, for good:
/// the reader goes on, the read is kept whole, and the next run sends it
/// without the disc.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_core_whose_store_fails_mid_read_does_not_cost_the_read() {
    for (kind, reason) in [(std::io::ErrorKind::StorageFull, ErrorKind::StoreFull), (std::io::ErrorKind::PermissionDenied, ErrorKind::StoreFailed)] {
        let mut gated = reader();
        let second = gate(SECOND);
        gated.faults.gate = Some(second.clone());
        let rig = Rig::new(&format!("store-{}", reason.code()), gated).await;
        rig.core.fail_store(Some(kind));
        // The second file is copied only once the first was refused.
        let refused = async {
            tokio::time::timeout(LIMIT, second.reached.notified()).await.expect("the reader is at the second file");
            let mut seen = Vec::new();
            while seen.is_empty() {
                tokio::task::yield_now().await;
                seen = rig.core.take_chunks_seen();
            }
            assert!(seen.iter().all(|chunk| chunk.stored.is_none()));
            second.open.notify_one();
        };
        let ((report, uploads), refused) = tokio::join!(rig.run("one", DAY), tokio::time::timeout(LIMIT, refused));
        refused.expect("the first file was refused");
        assert_eq!(report.end, PassEnd::PassUploadFailed, "{}", report.detail);
        assert!(uploads.is_empty());
        let cause = report.tried[0].cause.clone().unwrap();
        assert_eq!((cause.kind, cause.file), (ReadCauseKind::UploadFailed, Some(0)));
        assert_eq!(cause.upload.unwrap().reason, Some(reason));
        assert_eq!(fs::metadata(rig.kept().join("f1")).unwrap().len(), SECOND_DATA.len() as u64);

        // Chunks of the first run that were on their way when it gave the file
        // up may still be with the core: the store works again after them.
        tokio::time::timeout(LIMIT, rig.core.chunks_settled()).await.expect("the first run's chunks are done with");
        rig.core.fail_store(None);
        assert!(rig.core.take_chunks_seen().iter().all(|chunk| chunk.stored.is_none()));
        let (report, uploads) = rig.run("two", DAY).await;
        assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
        assert_eq!(uploads, whole());
        assert_eq!(sent(&rig.core.take_chunks_seen()), all_written());
        assert_eq!(rig.reads(), 1);
        rig.keeps_nothing().await;
        rig.end().await;
    }
}

/// The core takes nothing more of the job, as one that has let it go: the
/// reader is stopped, and nothing of the read is kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_whose_job_is_over_stops_and_is_not_kept() {
    for reason in [ErrorKind::LeaseUnknown, ErrorKind::UploadQuota] {
        let mut gated = reader();
        // Never opened: only being stopped ends this reader.
        gated.faults.gate = Some(gate(SECOND));
        let rig = Rig::new(&format!("over-{}", reason.code()), gated).await;
        rig.core.refuse_chunks(Some(reason));
        let (report, uploads) = rig.run("read", DAY).await;
        assert_eq!(report.end, PassEnd::PassUploadFailed, "{}", report.detail);
        assert!(uploads.is_empty());
        assert_eq!(report.tried[0].cause.as_ref().unwrap().upload.unwrap().reason, Some(reason));
        rig.keeps_nothing().await;
        rig.end().await;
    }
}

/// A busy core does not stop the reader. When the reader then fails, its
/// attempt says both, and the next run sends what it finished first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upload_held_back_is_in_the_cause_of_the_reader_that_then_failed() {
    let mut failing = reader();
    failing.script = vec![fails_before(SECOND, PassEnd::PassReaderFailed)];
    let rig = Rig::new("held-back", failing).await;
    fault::set_patience("one", Duration::from_secs(1));
    rig.core.busy_chunked_finishes(Some(0));
    let (report, uploads) = rig.run("one", DAY).await;
    rig.core.busy_chunked_finishes(None);
    assert_eq!((report.end, uploads.len()), (PassEnd::PassReaderFailed, 0), "{}", report.detail);
    assert_eq!(report.tried[0].cause.as_ref().unwrap().upload, Some(BUSY));
    // What the reader finished goes up first in the next run.
    let (report, uploads) = rig.run("two", DAY).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(uploads, whole());
    assert_eq!(rig.reads(), 2);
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

/// A reader failed on the second file: the first is kept and sent, and the
/// next read of the disc confirms it, a restart of the worker between them or
/// not. Nothing of it goes up again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_read_keeps_the_files_it_finished_and_the_next_confirms_them() {
    for restart in [false, true] {
        let mut failing = reader();
        failing.script = vec![fails_before(SECOND, PassEnd::PassReaderReadError)];
        let mut rig = Rig::new(&format!("reader-failed-{restart}"), failing).await;
        let (report, uploads) = rig.run("one", DAY).await;
        assert_eq!(report.end, PassEnd::PassReaderReadError, "{}", report.detail);
        assert_eq!(uploads, whole()[..1]);
        // The reader never had its last word on the file that went up.
        let open = AcceptedFile { provisional: true, ..good(0, &first_data()) };
        assert_eq!(report.accepted, [open]);
        assert_eq!(rig.said(2), [Some(open), None]);
        assert!(!open.whole());
        assert_eq!(fs::read(rig.kept().join("f0")).unwrap(), first_data());
        rig.core.take_chunks_seen();
        if restart {
            rig.stop().await;
            rig.start().await;
        }
        let (report, _) = rig.run("two", DAY).await;
        assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
        assert_eq!(sent(&rig.core.take_chunks_seen()), all_written()[4..], "only the second file's chunk goes up");
        assert_eq!(report.kept, Some(KeptUse { files: 1, damaged: 0, chunks_sent: 1, chunks_held: 4 }));
        assert_eq!(report.accepted, [good(0, &first_data()), good(1, SECOND_DATA)]);
        assert_eq!(rig.said(2), [Some(good(0, &first_data())), Some(good(1, SECOND_DATA))]);
        assert_eq!(rig.reads(), 2);
        rig.keeps_nothing().await;
        rig.end().await;
    }
}

/// Each failed read adds the files it got to; the third completes them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_failed_reads_finished_adds_up() {
    let mut failing = reader();
    failing.script = vec![fails_before(SECOND, PassEnd::PassReaderReadError), fails_before(THIRD, PassEnd::PassReaderFailed)];
    let rig = Rig::three("adds-up", failing).await;
    let open = |f| AcceptedFile { provisional: true, ..f };
    let (report, _) = rig.run("one", DAY).await;
    assert_eq!((report.end, report.accepted), (PassEnd::PassReaderReadError, vec![open(good(0, &first_data()))]));
    let (report, _) = rig.run("two", DAY).await;
    assert_eq!((report.end, report.accepted), (PassEnd::PassReaderFailed, vec![open(good(0, &first_data())), open(good(1, SECOND_DATA))]));
    rig.core.take_chunks_seen();
    let (report, _) = rig.run("three", DAY).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(report.accepted, [good(0, &first_data()), good(1, SECOND_DATA), good(2, THIRD_DATA)]);
    assert_eq!(sent(&rig.core.take_chunks_seen()), [(2, 0, Some(Stored::Written))]);
    assert_eq!(rig.reads(), 3);
    rig.keeps_nothing().await;
    rig.end().await;
}

/// The next read gives other bytes for a kept file: neither is trusted, the
/// kept one is not replaced, and the other files are as good as ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_reads_that_disagree_on_a_file_say_so_and_keep_the_others() {
    let mut disagreeing = reader();
    disagreeing.script = vec![fails_before(THIRD, PassEnd::PassReaderFailed), FakeFaults { altered: Some(SECOND.into()), ..FakeFaults::default() }];
    let rig = Rig::three("disagree", disagreeing).await;
    rig.run("one", DAY).await;
    rig.core.take_chunks_seen();
    let (report, _) = rig.run("two", DAY).await;
    assert_eq!(report.end, PassEnd::PassDiscUnreadable, "{}", report.detail);
    let doubted = AcceptedFile { reads_disagree: true, unreadable: Some(FileDamage { bytes: None }), ..good(1, SECOND_DATA) };
    assert_eq!(report.accepted, [good(0, &first_data()), doubted, good(2, THIRD_DATA)]);
    assert_eq!(report.unreadable, [Unreadable { index: 1, bytes: None }]);
    let cause = report.tried[0].cause.unwrap();
    assert_eq!((cause.kind, cause.file, cause.count, cause.of), (ReadCauseKind::ReadsDisagree, Some(1), Some(1), Some(3)));
    assert_eq!(sent(&rig.core.take_chunks_seen()), [(2, 0, Some(Stored::Written))]);
    assert_eq!(rig.said(3)[1], Some(doubted));
    rig.keeps_nothing().await;
    rig.end().await;
}

/// A new copy its reader had trouble with is no reason to doubt the kept one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worse_read_of_a_kept_file_leaves_it_as_good_as_it_was() {
    let mut worse = reader();
    worse.script = vec![fails_before(THIRD, PassEnd::PassReaderFailed)];
    worse.faults.damaged.insert(SECOND.into(), 4);
    let rig = Rig::three("worse", worse).await;
    rig.run("one", DAY).await;
    let (report, _) = rig.run("two", DAY).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(report.accepted, [good(0, &first_data()), good(1, SECOND_DATA), good(2, THIRD_DATA)]);
    rig.keeps_nothing().await;
    rig.end().await;
}

const SECTOR: usize = 2048;

/// A DVD of two titles: the first plays sectors 0 to 199, the second 200 to
/// 299, and none the last 100. Its first video file ends at sector 250.
fn dvd() -> Vec<(String, Vec<u8>)> {
    let titles = [&[(0, 99), (100, 199)][..], &[(200, 299)]].map(|cells| menu_fixture::DvdTitle { cells, still: false });
    menu_fixture::dvd_titles_disc(&titles, &menu_fixture::dvd_title_video(&[100; 4]), &[250, 150])
}

/// A worker with that DVD and a reader that, as MakeMKV, cannot tell whether
/// it read a file whole, and leaves these `spoiled` sectors of a file zeroed
/// in its copies, one entry a copy.
async fn dvd_rig(tag: &str, spoiled: &[Option<(usize, std::ops::Range<usize>)>], refuse: Option<PassEnd>) -> Rig {
    dvd_rig_of(tag, &dvd(), spoiled, refuse).await
}

/// [`dvd_rig`] with a `disc` of its own.
async fn dvd_rig_of(tag: &str, disc: &[(String, Vec<u8>)], spoiled: &[Option<(usize, std::ops::Range<usize>)>], refuse: Option<PassEnd>) -> Rig {
    let untold = FakeFaults { unknown_damage: true, no_file_events: true, refuse, ..FakeFaults::default() };
    let mut reader = FakeReader::new(ReaderKind::MakeMkv);
    let copy = |spoiled: &Option<(usize, std::ops::Range<usize>)>| {
        let spoiled = spoiled.clone().map(|(n, s)| (format!("VIDEO_TS/VTS_01_{n}.VOB"), (s.start * SECTOR) as u64..(s.end * SECTOR) as u64));
        FakeFaults { spoiled, refuse: None, ..untold.clone() }
    };
    reader.script = spoiled.iter().map(copy).collect();
    reader.faults = untold;
    let files: Vec<(&str, Vec<u8>)> = disc.iter().map(|(path, bytes)| (path.as_str(), bytes.clone())).collect();
    Rig::disc(tag, vec![reader], &files, None).await
}

/// What is said of the DVD's video files, read by that reader, each with this
/// many unreadable bytes.
fn dvd_said(unreadable: [Option<u64>; 2]) -> Vec<AcceptedFile> {
    let video = dvd().into_iter().filter(|(path, _)| path.ends_with(".VOB"));
    (0..)
        .zip(video.zip(unreadable))
        .map(|(index, ((_, bytes), missed))| AcceptedFile {
            reader: ReaderKind::MakeMkv,
            unreadable: missed.map(|bytes| FileDamage { bytes: Some(bytes) }),
            ..good(index, &bytes)
        })
        .collect()
}

fn verdicts(evidence: &DiscEvidence) -> Vec<TitleVerdict> {
    evidence.titles.iter().map(|t| t.verdict).collect()
}

/// A DVD's read is vouched for by a look at its sectors, whatever its reader
/// cannot tell; bad sectors no title plays are no reason against it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dvd_whose_sectors_are_good_is_done() {
    for (tag, spoiled) in [("dvd-good", vec![]), ("dvd-unplayed", vec![Some((2, 100..110))])] {
        let rig = dvd_rig(tag, &spoiled, None).await;
        let (report, _) = rig.run("one", DAY).await;
        assert_eq!((report.end, rig.reads()), (PassEnd::PassDone, 1), "{}", report.detail);
        let evidence = report.evidence.as_ref().expect("the evidence");
        assert_eq!((verdicts(evidence), evidence.reread), (vec![TitleVerdict::Vouched; 2], None));
        assert_eq!(evidence.files.iter().map(|f| f.finding).collect::<Vec<_>>(), [FileFinding::Vouched; 2]);
        assert!(report.unreadable.is_empty() && report.accepted.iter().all(|f| f.unreadable.is_none()), "{:?}", report.accepted);
        rig.end().await;
    }
}

/// A title that plays past the files its disc lists cannot be judged. No title
/// is found bad, so the read is done, and its evidence says which title that
/// is and why; with a read that is kept and without.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dvd_with_a_title_that_cannot_be_told_is_done() {
    for (tag, resume) in [("dvd-untold-kept", DAY), ("dvd-untold-not-kept", None)] {
        let mut disc = dvd();
        disc.retain(|(path, _)| !path.ends_with("VTS_01_2.VOB"));
        let rig = dvd_rig_of(tag, &disc, &[], None).await;
        let (report, _) = rig.run("one", resume).await;
        assert_eq!((report.end, report.read_cause.as_ref(), rig.reads()), (PassEnd::PassDone, None, 1), "{tag}: {}", report.detail);
        let evidence = report.evidence.as_ref().expect("the evidence");
        let told: Vec<_> = evidence.titles.iter().map(|t| (t.verdict, t.why)).collect();
        assert_eq!(told, [(TitleVerdict::Vouched, None), (TitleVerdict::Inconclusive, Some(Undecided::CellsUnknown))], "{tag}");
        // A done report lists no unreadable file. What the reader cannot tell
        // is in the evidence, and in the record of each file it kept.
        assert!(report.unreadable.is_empty(), "{tag}: {:?}", report.unreadable);
        assert_eq!(evidence.files.iter().map(|f| (f.said, f.finding)).collect::<Vec<_>>(), [(ReaderWord::CannotTell, FileFinding::Undecided)], "{tag}");
        let kept = if resume.is_some() { vec![Some(FileDamage { bytes: None })] } else { vec![] };
        assert_eq!(report.accepted.iter().map(|f| f.unreadable).collect::<Vec<_>>(), kept, "{tag}");
        let tried: Vec<_> = report.tried.iter().map(|t| (t.end, t.cause.is_none())).collect();
        assert_eq!(tried, [(PassEnd::PassDone, true)], "{tag}");
        rig.end().await;
    }
}

/// A failed check has the disc read once more in the same pass, and the new
/// bytes take the bad ones' place before the core has any.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dvd_whose_check_fails_is_mended_by_one_more_read() {
    let rig = dvd_rig("dvd-mended", &[Some((1, 20..30))], None).await;
    rig.push("one", DAY).await;
    // The notices and the report come on streams of their own.
    let (mut said, mut report) = (Vec::new(), None);
    let two_checks =
        |said: &[ReaderPhase]| said.last() == Some(&ReaderPhase::Finished) && said.iter().filter(|phase| **phase == ReaderPhase::Checking).count() == 2;
    rig.core
        .wait_for(LIMIT, |e| {
            match e {
                Event::Notice(Notice::PassProgress { job, reader_phase: Some(phase), reader, .. }) if job == "one" => {
                    assert_eq!(reader, Some(ReaderKind::MakeMkv));
                    if said.last() != Some(&phase) {
                        said.push(phase);
                    }
                }
                Event::Report { job, report: told, .. } if job == "one" => report = Some(told),
                _ => {}
            }
            (report.is_some() && two_checks(&said)).then_some(())
        })
        .await
        .expect("the report, and both checks told as over");
    rig.let_go("one").await;
    let report = report.unwrap();
    use ReaderPhase::{Checking, Finished, Reading};
    assert!(said.ends_with(&[Finished, Checking, Finished, Reading, Finished, Checking, Finished]), "each read is checked: {said:?}");
    assert_eq!((report.end, rig.reads()), (PassEnd::PassDone, 2), "{}", report.detail);
    let evidence = report.evidence.as_ref().expect("the evidence");
    assert_eq!((verdicts(evidence), evidence.reread), (vec![TitleVerdict::Vouched; 2], Some(Reread::Replaced)));
    assert_eq!(report.tried.iter().map(|t| t.end).collect::<Vec<_>>(), [PassEnd::PassDone]);
    assert_eq!(report.accepted, dvd_said([None; 2]));
    assert_eq!(rig.said(2), dvd_said([None; 2]).into_iter().map(Some).collect::<Vec<_>>());
    rig.keeps_nothing().await;
    rig.end().await;
}

/// The one more read comes out the same, or cannot be done: what the check
/// found stands, the files go up as they are, and there is no third read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dvd_that_stays_bad_is_told_where_and_read_no_third_time() {
    let bad = Some((1, 20..30));
    let cases = [
        ("dvd-same", vec![bad.clone(), bad.clone()], None, Reread::Same),
        ("dvd-not-again", vec![bad], Some(PassEnd::PassReaderReadError), Reread::ReaderFailed),
    ];
    for (tag, spoiled, refuse, came) in cases {
        let rig = dvd_rig(tag, &spoiled, refuse).await;
        let (report, _) = rig.run("one", DAY).await;
        assert_eq!((report.end, rig.reads()), (PassEnd::PassDiscUnreadable, 2), "{tag}: {}", report.detail);
        let evidence = report.evidence.as_ref().expect("the evidence");
        assert_eq!((verdicts(evidence), evidence.reread), (vec![TitleVerdict::Damaged, TitleVerdict::Vouched], Some(came)), "{tag}");
        assert_eq!(evidence.titles[0].faults, [FaultFound { kind: SectorFault::ZeroFilled, sectors: 10, first: SectorAt { file: 0, sector: 20 } }]);
        assert_eq!(report.unreadable, [Unreadable { index: 0, bytes: Some(10 * SECTOR as u64) }]);
        let causes: Vec<_> = report.tried.iter().filter_map(|t| t.cause.as_ref()).chain(&report.read_cause).map(|c| c.kind).collect();
        assert!(causes.contains(&ReadCauseKind::Damaged) && !causes.contains(&ReadCauseKind::Unvouched), "{tag}: {causes:?}");
        let damage: Vec<_> = report.accepted.iter().map(|f| f.unreadable).collect();
        assert_eq!(damage, [Some(FileDamage { bytes: Some(10 * SECTOR as u64) }), None]);
        rig.end().await;
    }
}

/// The disc's one more read is owed by the next pass when this one could not
/// do it, and that is not asked for twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pass_cancelled_in_the_one_more_read_leaves_it_to_the_next() {
    let gate = FakeGate { path: "VIDEO_TS/VTS_01_1.VOB".into(), reached: Arc::default(), open: Arc::default() };
    let bad = ("VIDEO_TS/VTS_01_1.VOB".to_owned(), 20 * SECTOR as u64..30 * SECTOR as u64);
    let untold = FakeFaults { unknown_damage: true, no_file_events: true, ..FakeFaults::default() };
    let mut reader = FakeReader::new(ReaderKind::MakeMkv);
    let spoiled = FakeFaults { spoiled: Some(bad), ..untold.clone() };
    reader.script = vec![spoiled.clone(), FakeFaults { gate: Some(gate.clone()), ..untold.clone() }, spoiled];
    reader.faults = untold;
    let disc = dvd();
    let files: Vec<(&str, Vec<u8>)> = disc.iter().map(|(path, bytes)| (path.as_str(), bytes.clone())).collect();
    let rig = Rig::disc("dvd-owed", vec![reader], &files, None).await;
    rig.push("one", DAY).await;
    tokio::time::timeout(LIMIT, gate.reached.notified()).await.expect("the disc is read once more");
    rig.core.push(&Push::Cancel { job: "one".into() }, &[]).await.unwrap();
    rig.core.wait_released(LIMIT, "one").await.expect("the drive is free");
    // The good file goes up at once, the bad one with what the read found.
    let (report, _) = rig.run("two", DAY).await;
    assert_eq!((report.end, rig.reads()), (PassEnd::PassDiscUnreadable, 3), "{}", report.detail);
    assert_eq!(report.evidence.as_ref().and_then(|e| e.reread), Some(Reread::Same));
    rig.end().await;
}

/// A file its reader could not read whole is sent, and not kept: the next
/// read's copy takes its place.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_damaged_file_of_a_failed_read_is_read_anew() {
    let mut failing = reader();
    let mut damaged = fails_before(THIRD, PassEnd::PassReaderReadError);
    damaged.damaged.insert(SECOND.into(), 4);
    failing.script = vec![damaged];
    let rig = Rig::three("damaged-then-whole", failing).await;
    let (report, _) = rig.run("one", DAY).await;
    assert_eq!(report.accepted[1], AcceptedFile { provisional: true, ..bad_second() });
    let (report, _) = rig.run("two", DAY).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(rig.said(3), [good(0, &first_data()), good(1, SECOND_DATA), good(2, THIRD_DATA)].map(Some));
    rig.end().await;
}

/// A reader that writes in place says nothing when a file is whole: only one
/// it left for the next is kept, never the last it was writing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn of_a_reader_that_writes_in_place_the_last_file_is_never_kept() {
    let mut in_place = FakeReader::new(ReaderKind::MakeMkv);
    let same = FakeFaults { in_place: true, no_file_events: true, unknown_damage: true, ..FakeFaults::default() };
    let second = gate(SECOND);
    in_place.script = vec![FakeFaults { end_before: Some((THIRD.into(), PassEnd::PassReaderReadError)), gate: Some(second.clone()), ..same.clone() }];
    in_place.faults = same;
    let rig = Rig::three("in-place", in_place).await;
    rig.push("one", DAY).await;
    // The worker has looked at the reader's tree when it passes its progress on.
    let looked = |e| matches!(e, Event::Notice(Notice::PassProgress { read_bytes: Some(1..), .. })).then_some(());
    rig.core.wait_for(LIMIT, looked).await.expect("the reader got on");
    second.open.notify_one();
    let (report, uploads) = rig.report("one").await;
    assert_eq!(report.end, PassEnd::PassReaderReadError, "{}", report.detail);
    assert_eq!(uploads, whole()[..1]);
    let by = |f| AcceptedFile { reader: ReaderKind::MakeMkv, ..f };
    assert_eq!(report.accepted, [AcceptedFile { provisional: true, ..by(good(0, &first_data())) }]);
    rig.core.take_chunks_seen();
    let (report, _) = rig.run("two", DAY).await;
    // This reader cannot say what it could not read.
    let told = |f| AcceptedFile { unreadable: Some(FileDamage { bytes: None }), ..by(f) };
    assert_eq!(report.end, PassEnd::PassDiscUnreadable, "{}", report.detail);
    // Nobody looked at a Blu-ray's sectors.
    assert!(report.evidence.is_none());
    assert_eq!(report.tried.last().and_then(|t| t.cause.as_ref()).map(|c| c.kind), Some(ReadCauseKind::Unvouched));
    assert_eq!(report.accepted, [told(good(0, &first_data())), told(good(1, SECOND_DATA)), told(good(2, THIRD_DATA))]);
    assert_eq!(sent(&rig.core.take_chunks_seen()), [(1, 0, Some(Stored::Written)), (2, 0, Some(Stored::Written))]);
    rig.end().await;
}

/// A second reader does not follow one that left files, whose own failure is
/// the pass's end; one that left none is followed as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reader_that_left_files_is_the_reads_only_one() {
    for (fails_at, kept) in [(SECOND, true), ("BDMV/STREAM/00001.m2ts", false)] {
        let (mut failing, next) = (reader(), FakeReader::new(ReaderKind::MakeMkv));
        failing.faults = FakeFaults { no_file_events: true, ..fails_before(fails_at, PassEnd::PassReaderFailed) };
        let next_reads = next.runs.clone();
        let rig = Rig::with(&format!("only-{kept}"), vec![failing, next]).await;
        let (report, _) = rig.run("read", DAY).await;
        let expected = if kept { (PassEnd::PassReaderFailed, 0, Some(ReaderKind::FreeMkv)) } else { (PassEnd::PassDone, 1, Some(ReaderKind::MakeMkv)) };
        assert_eq!((report.end, next_reads.load(Ordering::SeqCst), report.reader), expected, "{}", report.detail);
        rig.end().await;
    }
}

/// A read that is short of room for the disc beside what is kept says so,
/// starts no reader, and what is kept stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disc_read_again_without_room_for_it_keeps_what_was_read() {
    let mut failing = reader();
    failing.script = vec![fails_before(SECOND, PassEnd::PassReaderReadError)];
    let rig = Rig::new("reread-room", failing).await;
    let (first, disc) = (first_data().len() as u64, (first_data().len() + SECOND_DATA.len()) as u64);
    let (kept, short) = (rig.kept(), Arc::new(AtomicU64::new(1)));
    let more = short.clone();
    fault::set_free(&rig.dir.join("scratch").join(WORK_DIR), move || disc + fs::metadata(kept.join("f0")).map_or(first, |_| 0) - more.load(Ordering::SeqCst));
    rig.run("one", DAY).await;
    let (report, _) = rig.run("two", DAY).await;
    assert_eq!(report.end, PassEnd::PassScratchLow, "{}", report.detail);
    let cause = report.read_cause.unwrap();
    assert_eq!((cause.kind, cause.expected_bytes, cause.actual_bytes), (ReadCauseKind::RereadRoom, Some(disc), Some(disc - 1)));
    assert_eq!(rig.reads(), 1);
    assert_eq!(fs::read(rig.kept().join("f0")).unwrap(), first_data());
    short.store(0, Ordering::SeqCst);
    let (report, _) = rig.run("three", DAY).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    rig.keeps_nothing().await;
    rig.end().await;
}

/// The disc that failed its hash check may be wrong in any file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_that_failed_its_hash_check_keeps_nothing() {
    let mut failing = reader();
    failing.faults = fails_before(SECOND, PassEnd::PassReaderHashMismatch);
    let rig = Rig::new("hash-mismatch", failing).await;
    let (report, _) = rig.run("read", DAY).await;
    assert_eq!(report.end, PassEnd::PassReaderHashMismatch);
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
    assert!(uploads.is_empty() && report.accepted.is_empty());
    assert!(!rig.kept().exists());
    let (report, uploads) = rig.run("two", None).await;
    assert_eq!((report.end, report.kept, report.accepted.len()), (PassEnd::PassDone, None, 0));
    assert_eq!(uploads, whole());
    assert_eq!(rig.reads(), 2);
    assert!(rig.core.take_chunks_seen().is_empty());
    rig.end().await;
}

/// Two files accepted, one of them damaged, and then the pass failed and its
/// report was not answered: the next run says it, a restart of the worker
/// between them or not, and no reader starts for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn damage_no_report_delivered_is_in_the_next_one() {
    for restart in [false, true] {
        let mut late = late_reader();
        late.faults.damaged.insert(SECOND.into(), 4);
        let mut rig = Rig::three(&format!("unheard-{restart}"), late).await;
        rig.core.refuse_chunked_finishes(Some(2));
        rig.core.refuse_reports(true);
        let (report, uploads) = rig.run("one", DAY).await;
        assert_eq!((report.end, uploads.len()), (PassEnd::PassUploadFailed, 2), "{}", report.detail);
        let two = [good(0, &first_data()), bad_second()];
        assert_eq!(report.accepted, two);
        assert_eq!(rig.said(3), [None; 3], "a report that is not answered is not stored");
        rig.core.refuse_reports(false);
        if restart {
            rig.stop().await;
            rig.start().await;
        }
        // The first finish of this run fails: what it says is the last run's.
        rig.core.refuse_chunked_finishes(Some(0));
        let (report, uploads) = rig.run("two", DAY).await;
        assert_eq!((report.end, uploads.len()), (PassEnd::PassUploadFailed, 0), "{}", report.detail);
        assert_eq!(report.accepted, two);
        assert_eq!(rig.said(3), [Some(two[0]), Some(two[1]), None]);
        // Heard, so it is not said again but of files accepted again.
        let (report, _) = rig.run("three", DAY).await;
        assert_eq!((report.end, report.accepted.len()), (PassEnd::PassUploadFailed, 0));
        rig.core.refuse_chunked_finishes(None);
        let (report, _) = rig.run("four", DAY).await;
        assert_eq!(report.end, PassEnd::PassDiscUnreadable, "{}", report.detail);
        assert_eq!(report.unreadable, [Unreadable { index: 1, bytes: Some(4) }]);
        assert_eq!(report.accepted, [two[0], two[1], good(2, THIRD_DATA)]);
        assert_eq!(rig.said(3), report.accepted.iter().copied().map(Some).collect::<Vec<_>>());
        assert_eq!(rig.reads(), 1);
        rig.keeps_nothing().await;
        rig.end().await;
    }
}

/// A worker's run has returned and something still holds the worker, as a
/// task of it that has not ended does: the scratch folder stays its own, and
/// the next worker starts once that holder is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stopped_worker_lets_go_of_the_scratch_with_its_last_holder() {
    let mut rig = Rig::new("let-go", reader()).await;
    rig.stop().await;
    let stop = CancellationToken::new();
    let held = Worker::new(rig.cfg.clone(), Logger::quiet(), stop.clone()).await.expect("the first worker let go");
    stop.cancel();
    tokio::time::timeout(LIMIT, held.clone().run()).await.expect("the worker stopped").unwrap();
    let refused = Worker::new(rig.cfg.clone(), Logger::quiet(), CancellationToken::new()).await.err().expect("the scratch folder is held");
    assert_eq!(refused.downcast_ref::<StartFailure>(), Some(&StartFailure::ScratchLocked));
    tokio::join!(scratch_let_go(&rig.cfg.scratch, LIMIT), async move { drop(held) });
    rig.start().await;
    rig.end().await;
}

/// The worker is stopped while its reader runs. None of the read is kept, but
/// the damage of the file that had gone up is, and the next read of the disc
/// has the last word on it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn damage_found_before_the_worker_stopped_is_said_after_it() {
    let mut gated = reader();
    gated.faults.damaged.insert(SECOND.into(), 4);
    let third = gate(THIRD);
    gated.faults.gate = Some(third.clone());
    let mut rig = Rig::three("stopped", gated).await;
    rig.core.refuse_reports(true);
    rig.push("one", DAY).await;
    rig.second_is_noted(&third).await;
    rig.stop().await;
    rig.core.refuse_reports(false);
    assert!(!rig.kept().join("f1").exists());
    rig.start().await;

    // This run's reader is stopped for a refused finish; what the core
    // accepted is the last run's.
    rig.core.refuse_chunked_finishes(Some(0));
    let (report, uploads) = rig.run("two", DAY).await;
    assert_eq!((report.end, uploads.len()), (PassEnd::PassUploadFailed, 0), "{}", report.detail);
    let open = AcceptedFile { provisional: true, ..bad_second() };
    assert_eq!(report.accepted.iter().find(|f| f.index == 1), Some(&open));
    assert_eq!(rig.said(2)[1], Some(open));

    rig.core.refuse_chunked_finishes(None);
    third.open.notify_one();
    let (report, _) = rig.run("three", DAY).await;
    assert_eq!(report.end, PassEnd::PassDiscUnreadable, "{}", report.detail);
    assert_eq!(report.accepted, [good(0, &first_data()), bad_second(), good(2, THIRD_DATA)]);
    assert_eq!(rig.said(3), report.accepted.iter().copied().map(Some).collect::<Vec<_>>());
    assert_eq!(rig.reads(), 3);
    rig.keeps_nothing().await;
    rig.end().await;
}

/// The core cancels a pass, and with the job goes its report: the next job of
/// the same read says what was accepted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_cancelled_pass_had_accepted_is_said_by_the_next_job() {
    let mut gated = reader();
    gated.faults.damaged.insert(SECOND.into(), 4);
    let third = gate(THIRD);
    gated.faults.gate = Some(third.clone());
    let rig = Rig::three("cancelled", gated).await;
    rig.push("one", DAY).await;
    rig.second_is_noted(&third).await;
    rig.core.push(&Push::Cancel { job: "one".into() }, &[]).await.unwrap();
    rig.core.wait_released(LIMIT, "one").await.expect("the job is let go");
    assert_eq!(rig.said(3), [None; 3]);
    rig.core.refuse_chunked_finishes(Some(0));
    let (report, uploads) = rig.run("two", DAY).await;
    assert_eq!((report.end, uploads.len()), (PassEnd::PassUploadFailed, 0), "{}", report.detail);
    let open = |f| AcceptedFile { provisional: true, ..f };
    assert_eq!(report.accepted, [open(good(0, &first_data())), open(bad_second())]);
    assert_eq!(rig.said(3), [Some(report.accepted[0]), Some(report.accepted[1]), None]);
    rig.keeps_nothing().await;
    rig.end().await;
}

/// A file goes up before its reader has ended, which then calls it
/// incomplete: the report has the reader's last word.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_readers_last_word_on_a_file_sent_early_is_in_the_report() {
    let mut retracting = reader();
    retracting.faults.retract = Some(SECOND.into());
    let gated = gate(THIRD);
    retracting.faults.gate = Some(gated.clone());
    let rig = Rig::three("last-word", retracting).await;
    let early = async {
        // The third is copied only once the second was accepted.
        tokio::time::timeout(LIMIT, gated.reached.notified()).await.expect("the reader is at the third");
        while !rig.core.has_accepted(rig.id(), 1) {
            tokio::task::yield_now().await;
        }
        gated.open.notify_one();
    };
    let ((report, _), early) = tokio::join!(rig.run("read", DAY), tokio::time::timeout(LIMIT, early));
    early.expect("the second file is accepted");
    assert_eq!(report.end, PassEnd::PassDiscUnreadable, "{}", report.detail);
    let second = AcceptedFile { unreadable: Some(FileDamage { bytes: None }), ..good(1, SECOND_DATA) };
    assert_eq!(report.accepted, [good(0, &first_data()), second, good(2, THIRD_DATA)]);
    assert_eq!(report.unreadable, [Unreadable { index: 1, bytes: None }]);
    rig.keeps_nothing().await;
    assert_eq!(rig.said(3)[1], Some(second));
    rig.end().await;
}

/// The menu's file and the episode's on [`menu_disc`], in listing order.
const MENU: Target = Target::Disc { run: 1, index: 0 };
const EPISODE: Target = Target::Disc { run: 1, index: 1 };

fn episode() -> Vec<u8> {
    menu_disc(100, 4).into_iter().find(|(path, _)| *path == EPISODE_CLIP).unwrap().1
}

impl Rig {
    /// The one frame of menu pages that came since this was last asked, or
    /// none.
    fn menu_drawn(&self) -> Option<MenuPages> {
        let frames = std::mem::take(&mut *self.pages.lock().unwrap());
        assert!(frames.len() <= 1, "one frame a run");
        frames.first().map(|frame| menu_pages::decode(frame).unwrap())
    }

    async fn menu(tag: &str, reader: FakeReader) -> Self {
        let rig = Self::disc(tag, vec![reader], &menu_disc(100, 4), None).await;
        rig.core.push(&Push::LogLevel { level: Level::Debug }, &[]).await.unwrap();
        rig
    }

    /// The next file accepted of `job`.
    async fn uploaded(&self, job: &str) -> (Target, Vec<u8>) {
        let taken = |e| match e {
            Event::Uploaded { job: j, target, data } if j == job => Some((target, data)),
            _ => None,
        };
        self.core.wait_for(LIMIT, taken).await.expect("a file")
    }

    /// The rest of `job`'s pass.
    async fn rest(&self, job: &str) -> (Box<PassReport>, Vec<(Target, Vec<u8>)>) {
        let mut uploads = Vec::new();
        let done = |e| match e {
            Event::Uploaded { job: j, target, data } if j == job => {
                match target {
                    Target::MenuPages { run: 1 } => self.pages.lock().unwrap().push(data),
                    _ => uploads.push((target, data)),
                }
                None
            }
            Event::Report { job: j, report, .. } if j == job => Some(report),
            _ => None,
        };
        (self.core.wait_for(LIMIT, done).await.expect("a report"), uploads)
    }

    /// The worker looked at the menu's file while the reader had started no
    /// other, and says that it waits.
    async fn waits_for_the_next(&self) {
        let said = || self.core.logs().0.into_iter().any(|r| r.record.target == "worker::optical::menu" && r.record.message.contains("full length"));
        if !said() {
            self.core.wait_for(LIMIT, |_| said().then_some(())).await.expect("the worker waits for the next file");
        }
    }
}

async fn reached(gate: &FakeGate) {
    tokio::time::timeout(LIMIT, gate.reached.notified()).await.expect("the reader is at the gate");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_menu_goes_up_before_the_reader_starts_the_episode() {
    let episode_gate = gate(EPISODE_CLIP);
    let mut late = late_reader();
    late.faults.gate = Some(episode_gate.clone());
    let rig = Rig::menu("menu-first", late).await;
    rig.push("read", MENU_FIRST).await;
    reached(&episode_gate).await;
    assert_eq!(rig.uploaded("read").await, (MENU, menu_clip(100)));
    episode_gate.open.notify_one();
    let (report, uploads) = rig.rest("read").await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    // The reader's last word is what the core has already.
    assert_eq!(uploads, [(EPISODE, episode())]);
    assert_eq!(sent(&rig.core.take_chunks_seen()), [(0, 0, Some(Stored::Written)), (1, 0, Some(Stored::Written))]);
    assert_eq!(report.accepted, [good(0, &menu_clip(100)), good(1, &episode())]);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_length_file_still_being_written_is_not_sent() {
    let (menu_gate, episode_gate) = (gate(MENU_CLIP), gate(EPISODE_CLIP));
    let mut makemkv = FakeReader::new(ReaderKind::MakeMkv);
    (makemkv.faults.no_file_events, makemkv.faults.in_place) = (true, true);
    makemkv.faults.filled_late = vec![menu_gate.clone(), episode_gate.clone()];
    let rig = Rig::menu("menu-in-place", makemkv).await;
    rig.push("read", MENU_FIRST).await;
    reached(&menu_gate).await;
    rig.waits_for_the_next().await;
    assert!(rig.core.take_chunks_seen().is_empty());
    menu_gate.open.notify_one();
    // The episode has its full length now, in zeroes.
    reached(&episode_gate).await;
    assert_eq!(rig.uploaded("read").await, (MENU, menu_clip(100)));
    episode_gate.open.notify_one();
    let (report, uploads) = rig.rest("read").await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(uploads, [(EPISODE, episode())]);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_menu_file_the_reader_changes_at_its_end_is_sent_again() {
    let (before, filled) = (gate(EPISODE_CLIP), gate(EPISODE_CLIP));
    let mut makemkv = FakeReader::new(ReaderKind::MakeMkv);
    (makemkv.faults.no_file_events, makemkv.faults.in_place) = (true, true);
    (makemkv.faults.gate, makemkv.faults.filled_late) = (Some(before.clone()), vec![filled.clone()]);
    makemkv.faults.rewritten = Some(MENU_CLIP.into());
    let rig = Rig::menu("menu-changed", makemkv).await;
    rig.push("read", MENU_FIRST).await;
    reached(&before).await;
    rig.waits_for_the_next().await;
    before.open.notify_one();
    reached(&filled).await;
    let mut early = menu_clip(100);
    early[0] = !early[0];
    assert_eq!(rig.uploaded("read").await, (MENU, early));
    filled.open.notify_one();
    let (report, uploads) = rig.rest("read").await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(uploads, [(MENU, menu_clip(100)), (EPISODE, episode())]);
    let written = Some(Stored::Written);
    assert_eq!(sent(&rig.core.take_chunks_seen()), [(0, 0, written), (0, 0, written), (1, 0, written)]);
    let made = |index, data: &[u8]| AcceptedFile { reader: ReaderKind::MakeMkv, ..good(index, data) };
    assert_eq!(report.accepted, [made(0, &menu_clip(100)), made(1, &episode())], "only the last word is told");
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_core_that_did_not_ask_for_the_menu_first_gets_each_file_once() {
    let rig = Rig::menu("menu-unasked", late_reader()).await;
    let (report, uploads) = rig.run("read", DAY).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(uploads, [(MENU, menu_clip(100)), (EPISODE, episode())]);
    rig.end().await;
}

/// The reader says that the menu's file is done, and the menu's own sender
/// finds it, while neither has sent it: one sends it and the other waits for
/// that, so no chunk is on its way twice and the file is accepted once.
#[tokio::test(flavor = "multi_thread")]
async fn a_menu_file_is_sent_once_when_the_reader_reports_it_too() {
    let mut told = reader();
    let episode_gate = gate(EPISODE_CLIP);
    told.faults.gate = Some(episode_gate.clone());
    let rig = Rig::menu("menu-told", told).await;
    rig.core.hold_chunks(true);
    rig.push("read", MENU_FIRST).await;
    reached(&episode_gate).await;
    let held = |e| matches!(e, Event::ChunkHeld { target: MENU, .. }).then_some(());
    rig.core.wait_for(LIMIT, held).await.expect("the menu's file is on its way");
    // What the reader does next has the other look for the file.
    episode_gate.open.notify_one();
    let waits = || rig.core.logs().0.into_iter().any(|r| r.record.message.contains("is being sent already"));
    let other = |e| {
        assert!(!matches!(e, Event::ChunkHeld { .. }), "the chunk is on its way twice");
        waits().then_some(())
    };
    if !waits() {
        rig.core.wait_for(LIMIT, other).await.expect("the other waits");
    }
    rig.core.hold_chunks(false);
    let (report, uploads) = rig.report("read").await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(uploads, [(MENU, menu_clip(100)), (EPISODE, episode())]);
    assert_eq!(sent(&rig.core.take_chunks_seen()), [(0, 0, Some(Stored::Written)), (1, 0, Some(Stored::Written))]);
    rig.end().await;
}

/// A core that refuses the menu's file while the reader runs costs the read
/// nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_menu_file_that_does_not_go_up_early_goes_with_the_rest() {
    let episode_gate = gate(EPISODE_CLIP);
    let mut late = late_reader();
    late.faults.gate = Some(episode_gate.clone());
    let rig = Rig::menu("menu-refused", late).await;
    rig.core.refuse_chunked_finishes(Some(0));
    rig.push("read", MENU_FIRST).await;
    reached(&episode_gate).await;
    let said = || rig.core.logs().0.into_iter().any(|r| r.record.message.contains("could not be sent ahead of the read"));
    if !said() {
        rig.core.wait_for(LIMIT, |_| said().then_some(())).await.expect("the early upload is given up");
    }
    rig.core.refuse_chunked_finishes(None);
    episode_gate.open.notify_one();
    let (report, uploads) = rig.rest("read").await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(uploads, [(MENU, menu_clip(100)), (EPISODE, episode())]);
    rig.end().await;
}

/// A menu's file sent ahead of a read that then fails is kept like any other
/// file the reader finished. The next read of the disc confirms it and does
/// not send it again, first or last.
#[tokio::test(flavor = "multi_thread")]
async fn a_menu_file_sent_ahead_of_a_read_that_fails_is_kept_for_the_next() {
    let (mut failing, episode_gate) = (late_reader(), gate(EPISODE_CLIP));
    failing.script = vec![FakeFaults {
        no_file_events: true,
        gate: Some(episode_gate.clone()),
        end_before: Some((EPISODE_CLIP.into(), PassEnd::PassReaderReadError)),
        ..FakeFaults::default()
    }];
    let rig = Rig::menu("menu-then-failed", failing).await;
    rig.push("one", MENU_FIRST).await;
    reached(&episode_gate).await;
    assert_eq!(rig.uploaded("one").await, (MENU, menu_clip(100)));
    episode_gate.open.notify_one();
    let (report, uploads) = rig.report("one").await;
    assert_eq!((report.end, uploads), (PassEnd::PassReaderReadError, vec![]), "{}", report.detail);
    assert_eq!(report.accepted, [AcceptedFile { provisional: true, ..good(0, &menu_clip(100)) }]);
    assert_eq!(fs::read(rig.kept().join("f0")).unwrap(), menu_clip(100));
    assert_eq!(sent(&rig.core.take_chunks_seen()), [(0, 0, Some(Stored::Written))]);
    let (report, _) = rig.run("two", MENU_FIRST).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(sent(&rig.core.take_chunks_seen()), [(1, 0, Some(Stored::Written))]);
    assert_eq!(report.accepted, [good(0, &menu_clip(100)), good(1, &episode())]);
    rig.keeps_nothing().await;
    rig.end().await;
}

/// The next read gives the kept menu file other bytes, finished long before
/// that read ends: the core's copy is not opened again for them.
#[tokio::test(flavor = "multi_thread")]
async fn another_copy_of_a_kept_menu_file_is_not_sent_ahead() {
    let (mut other, episode_gate) = (late_reader(), gate(EPISODE_CLIP));
    let late = other.faults.clone();
    other.script = vec![
        FakeFaults { end_before: Some((EPISODE_CLIP.into(), PassEnd::PassReaderReadError)), ..late.clone() },
        FakeFaults { altered: Some(MENU_CLIP.into()), gate: Some(episode_gate.clone()), ..late },
    ];
    let rig = Rig::menu("menu-disagrees", other).await;
    let (report, _) = rig.run("one", MENU_FIRST).await;
    assert_eq!(report.end, PassEnd::PassReaderReadError, "{}", report.detail);
    rig.core.take_chunks_seen();
    rig.push("two", MENU_FIRST).await;
    reached(&episode_gate).await;
    episode_gate.open.notify_one();
    let (report, _) = rig.rest("two").await;
    assert_eq!(report.end, PassEnd::PassDiscUnreadable, "{}", report.detail);
    assert_eq!(sent(&rig.core.take_chunks_seen()), [(1, 0, Some(Stored::Written))]);
    let doubted = AcceptedFile { reads_disagree: true, unreadable: Some(FileDamage { bytes: None }), ..good(0, &menu_clip(100)) };
    assert_eq!(report.accepted, [doubted, good(1, &episode())]);
    rig.end().await;
}

/// A stream long enough to be sent while it is written.
const LARGE: &str = "BDMV/STREAM/00001.m2ts";
const LARGE_CHUNKS: u32 = 9;
/// How many of its chunks are written when its reader pauses.
const THERE: u32 = 5;

/// No two of its chunks are alike, and none ends in zeroes.
fn large_data() -> Vec<u8> {
    (0..u64::from(LARGE_CHUNKS - 1) * CHUNK + 5).map(|i| (1 + i / CHUNK * 31 + i % 13) as u8).collect()
}

fn whole_large() -> Vec<(Target, Vec<u8>)> {
    vec![(Target::Disc { run: 1, index: 0 }, large_data()), (Target::Disc { run: 1, index: 1 }, SECOND_DATA.to_vec())]
}

/// A disc with a large stream and a small one, whose reader reports no file
/// and pauses within the large one.
async fn large_rig(tag: &str, in_place: bool) -> (Rig, FakeGate) {
    let (mut late, pause) = (late_reader(), gate(LARGE));
    (late.faults.in_place, late.faults.paused) = (in_place, Some((u64::from(THERE) * CHUNK, pause.clone())));
    let files = [("BDMV/index.bdmv", b"navigation".to_vec()), (LARGE, large_data()), (SECOND, SECOND_DATA.to_vec())];
    let rig = Rig::disc(tag, vec![late], &files, None).await;
    rig.core.push(&Push::LogLevel { level: Level::Debug }, &[]).await.unwrap();
    (rig, pause)
}

impl Rig {
    /// The chunks seen up to when the core has stored `count`.
    async fn stored(&self, count: usize) -> Vec<ChunkSeen> {
        let mut seen = Vec::new();
        let all = async {
            while seen.iter().filter(|chunk: &&ChunkSeen| chunk.stored.is_some()).count() < count {
                tokio::task::yield_now().await;
                seen.extend(self.core.take_chunks_seen());
            }
        };
        tokio::time::timeout(LIMIT, all).await.expect("the chunks arrive while the reader is paused");
        seen
    }
}

/// What is written of a large file is with the core while its reader is still
/// at it, and is not sent again when the file is finished.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_file_goes_up_while_its_reader_writes_it() {
    for (tag, in_place) in [("ahead-renamed", false), ("ahead-in-place", true)] {
        let (rig, pause) = large_rig(tag, in_place).await;
        rig.push("read", DAY).await;
        reached(&pause).await;
        let early = rig.stored(THERE as usize).await;
        let expected: Vec<_> = (0..THERE).map(|chunk| (0, chunk, Some(Stored::Written))).collect();
        assert_eq!(sent(&early), expected, "{tag}");
        pause.open.notify_one();
        let (report, uploads) = rig.report("read").await;
        assert_eq!(report.end, PassEnd::PassDone, "{tag}: {}", report.detail);
        assert_eq!(uploads, whole_large(), "{tag}");
        assert_eq!(report.accepted, [good(0, &large_data()), good(1, SECOND_DATA)], "{tag}");
        let later = sent(&rig.core.take_chunks_seen());
        assert!(later.iter().all(|(file, chunk, _)| (*file, *chunk) >= (0, THERE)), "{tag}: {later:?}");
        let kept = report.kept.unwrap();
        assert!(kept.chunks_sent > u64::from(LARGE_CHUNKS) && kept.chunks_held == 0, "{tag}: {kept:?}");
        assert_eq!(rig.reads(), 1);
        rig.keeps_nothing().await;
        rig.end().await;
    }
}

/// A DVD's files go up out of the image its reader writes: whole chunks of the
/// file that is being written, and all of one that the image is past. None is
/// accepted before the disc's check, and nothing is sent again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dvd_goes_up_while_its_image_is_written() {
    let disc = large_dvd();
    let video: Vec<_> = disc.iter().filter(|(path, _)| path.ends_with(".VOB")).map(|(_, bytes)| bytes.clone()).collect();
    let first = video[0].len() as u64;
    let chunks = first.div_ceil(CHUNK) as u32;
    // The image's file system takes less than a chunk before the first file.
    let cases = [
        ("dvd-within", ReaderKind::MakeMkv, 6 * CHUNK, 5),
        ("dvd-past", ReaderKind::MakeMkv, first + 100 * SECTOR as u64, chunks),
        // Whose image lies in the read's own folder, and which FreeMKV follows.
        ("dvd-css", ReaderKind::DvdCss, 6 * CHUNK, 5),
    ];
    for (tag, kind, at, there) in cases {
        let (mut reader, pause) = (FakeReader::new(kind), gate("disc.image"));
        reader.faults = FakeFaults { image: true, paused: Some((at, pause.clone())), ..FakeFaults::default() };
        let files: Vec<(&str, Vec<u8>)> = disc.iter().map(|(path, bytes)| (path.as_str(), bytes.clone())).collect();
        let mut readers = vec![reader];
        readers.extend((kind == ReaderKind::DvdCss).then(|| FakeReader::new(ReaderKind::FreeMkv)));
        let rig = Rig::disc(tag, readers, &files, None).await;
        rig.push("read", DAY).await;
        reached(&pause).await;
        assert_eq!(rig.kept().join("image.part").exists(), kind == ReaderKind::DvdCss, "{tag}");
        let early = rig.stored(there as usize).await;
        let expected: Vec<_> = (0..there).map(|chunk| (0, chunk, Some(Stored::Written))).collect();
        assert_eq!(sent(&early), expected, "{tag}");
        assert_eq!(rig.said(2), [None, None], "{tag}: accepted before its check");
        pause.open.notify_one();
        let (report, uploads) = rig.report("read").await;
        assert_eq!((report.end, rig.reads()), (PassEnd::PassDone, 1), "{tag}: {}", report.detail);
        let whole: Vec<_> = (0..).zip(&video).map(|(index, bytes)| (Target::Disc { run: 1, index }, bytes.clone())).collect();
        assert!(uploads == whole, "{tag}: other bytes than the disc's");
        let later = sent(&rig.core.take_chunks_seen());
        assert!(later.iter().all(|(file, chunk, _)| (*file, *chunk) >= (0, there)), "{tag}: {later:?}");
        rig.keeps_nothing().await;
        rig.end().await;
    }
}

/// A DVD of two titles, each in a video file of its own, whose image is longer
/// than 33 MiB.
fn large_dvd() -> Vec<(String, Vec<u8>)> {
    const SECTORS: usize = 17_000;
    let titles = [&[(0, SECTORS as u32 - 1)][..], &[(SECTORS as u32, SECTORS as u32 + 199)]].map(|cells| menu_fixture::DvdTitle { cells, still: false });
    menu_fixture::dvd_titles_disc(&titles, &menu_fixture::dvd_title_video(&[100; 172]), &[SECTORS, 200])
}

/// libdvdcss's read is cut off within the image: the next pass has it go on
/// there, sends no chunk the core has, and ends with the disc's own bytes; and
/// nothing is left of the image then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dvd_cut_off_is_gone_on_with() {
    const SYNCED: u64 = 32 << 20;
    let disc = large_dvd();
    let video: Vec<_> = disc.iter().filter(|(path, _)| path.ends_with(".VOB")).map(|(_, bytes)| bytes.clone()).collect();
    let (mut reader, pause) = (FakeReader::new(ReaderKind::DvdCss), gate("disc.image"));
    reader.faults = FakeFaults { image: true, ..FakeFaults::default() };
    reader.script = vec![FakeFaults { paused: Some((SYNCED + (1 << 20), pause.clone())), ..reader.faults.clone() }];
    let went_on_from = reader.went_on_from.clone();
    let files: Vec<(&str, Vec<u8>)> = disc.iter().map(|(path, bytes)| (path.as_str(), bytes.clone())).collect();
    let mut rig = Rig::disc("dvd-cut-off", vec![reader], &files, None).await;
    rig.push("one", DAY).await;
    reached(&pause).await;
    rig.core.push(&Push::Cancel { job: "one".into() }, &[]).await.unwrap();
    rig.core.wait_released(LIMIT, "one").await.expect("the drive is free");
    // Nor does it take the worker that began it.
    rig.stop().await;
    let image = rig.kept().join("image.part");
    assert!(fs::metadata(&image).unwrap().len() > SYNCED);
    rig.core.take_chunks_seen();
    rig.start().await;
    let (report, uploads) = rig.run("two", DAY).await;
    assert_eq!((report.end, rig.reads()), (PassEnd::PassDone, 2), "{}", report.detail);
    let from = went_on_from.lock().unwrap().clone();
    assert!(from.len() == 2 && from[0] == 0 && from[1] >= SYNCED && from[1] % SECTOR as u64 == 0, "{from:?}");
    let whole: Vec<_> = (0..).zip(&video).map(|(index, bytes)| (Target::Disc { run: 1, index }, bytes.clone())).collect();
    assert!(uploads == whole, "other bytes than the disc's");
    assert!(!image.exists());
    rig.keeps_nothing().await;
    rig.end().await;
}

/// libdvdcss leaves half an image, or a whole one the look at its sectors
/// finds bad: nothing of it is sent or stays, and FreeMKV's read of the disc is
/// the one the core gets, whether the read is kept or not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_libdvdcss_left_goes_when_it_gives_way() {
    let half = FakeFaults { image: true, gives_way: Some(GaveWay::SectorNotRead { sector: 77, os: None }), ..FakeFaults::default() };
    let spoiled = Some(("VIDEO_TS/VTS_01_1.VOB".to_owned(), 20 * SECTOR as u64..30 * SECTOR as u64));
    let bad = FakeFaults { spoiled, unknown_damage: true, no_file_events: true, ..FakeFaults::default() };
    let cases = [("half", half, ReadCauseKind::DvdSectorNotRead), ("bad", bad, ReadCauseKind::DvdChecksFailed)];
    let disc = dvd();
    let files: Vec<(&str, Vec<u8>)> = disc.iter().map(|(path, bytes)| (path.as_str(), bytes.clone())).collect();
    let video: Vec<_> = disc.iter().filter(|(path, _)| path.ends_with(".VOB")).map(|(_, bytes)| bytes.clone()).collect();
    let whole: Vec<_> = (0..).zip(&video).map(|(index, bytes)| (Target::Disc { run: 1, index }, bytes.clone())).collect();
    for (tag, faults, cause) in cases {
        for resume in [DAY, None] {
            let tag = format!("dvdcss-{tag}-{}", resume.is_some());
            let (mut css, free) = (FakeReader::new(ReaderKind::DvdCss), reader());
            css.faults = faults.clone();
            let next = free.runs.clone();
            let rig = Rig::disc(&tag, vec![css, free], &files, None).await;
            let (report, uploads) = rig.run("read", resume).await;
            assert_eq!((report.end, report.reader), (PassEnd::PassDone, Some(ReaderKind::FreeMkv)), "{tag}: {}", report.detail);
            assert_eq!((rig.reads(), next.load(Ordering::SeqCst)), (1, 1), "{tag}");
            let tried: Vec<_> = report.tried.iter().map(|t| (t.reader, t.cause.as_ref().map(|c| c.kind))).collect();
            assert_eq!(tried, [(ReaderKind::DvdCss, Some(cause)), (ReaderKind::FreeMkv, None)], "{tag}");
            assert!(uploads == whole, "{tag}: other bytes than the disc's");
            assert!(report.accepted.iter().all(|f| f.reader == ReaderKind::FreeMkv), "{tag}: {:?}", report.accepted);
            rig.keeps_nothing().await;
            rig.end().await;
        }
    }
}

/// The look at libdvdcss's read failed and the pass was cancelled in its one
/// more read, with no other reader to take over. A later pass that names one
/// hands the disc to it: what libdvdcss left is not sent, and it does not read
/// again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_later_pass_hands_a_read_libdvdcss_failed_to_the_next_reader() {
    const VIDEO: &str = "VIDEO_TS/VTS_01_1.VOB";
    let title = menu_fixture::DvdTitle { cells: &[(0, 199)], still: false };
    let disc = menu_fixture::dvd_titles_disc(&[title], &menu_fixture::dvd_title_video(&[100; 2]), &[200]);
    let files: Vec<(&str, Vec<u8>)> = disc.iter().map(|(path, bytes)| (path.as_str(), bytes.clone())).collect();
    let video = files.iter().find(|(path, _)| *path == VIDEO).unwrap().1.clone();
    let (mut css, free, again) = (FakeReader::new(ReaderKind::DvdCss), reader(), gate(VIDEO));
    let bad = Some((VIDEO.to_owned(), 20 * SECTOR as u64..30 * SECTOR as u64));
    let untold = FakeFaults { unknown_damage: true, no_file_events: true, ..FakeFaults::default() };
    css.script = vec![FakeFaults { spoiled: bad, ..untold.clone() }, FakeFaults { gate: Some(again.clone()), ..untold.clone() }];
    css.faults = untold;
    let next = free.runs.clone();
    let mut rig = Rig::disc("dvdcss-later", vec![css, free], &files, None).await;
    let both = std::mem::replace(&mut rig.spec.disc_read.as_mut().unwrap().readers, vec![ReaderKind::DvdCss]);
    rig.push("one", DAY).await;
    reached(&again).await;
    rig.core.push(&Push::Cancel { job: "one".into() }, &[]).await.unwrap();
    rig.core.wait_released(LIMIT, "one").await.expect("the drive is free");
    assert_eq!((rig.reads(), next.load(Ordering::SeqCst)), (2, 0));

    rig.spec.disc_read.as_mut().unwrap().readers = both;
    let (report, uploads) = rig.run("two", DAY).await;
    assert_eq!((report.end, report.reader), (PassEnd::PassDone, Some(ReaderKind::FreeMkv)), "{}", report.detail);
    let tried: Vec<_> = report.tried.iter().map(|t| (t.reader, t.cause.as_ref().map(|c| c.kind))).collect();
    assert_eq!(tried, [(ReaderKind::DvdCss, Some(ReadCauseKind::DvdChecksFailed)), (ReaderKind::FreeMkv, None)]);
    assert_eq!((rig.reads(), next.load(Ordering::SeqCst)), (2, 1));
    assert!(uploads == [(Target::Disc { run: 1, index: 0 }, video)], "other bytes than the disc's");
    rig.keeps_nothing().await;
    rig.end().await;
}

/// A MakeMKV whose files are taken when it ends, as the real one's are. Its
/// first stream is not the disc's, so any of it shows.
fn makemkv() -> FakeReader {
    let mut make = FakeReader::new(ReaderKind::MakeMkv);
    let altered = Some("BDMV/STREAM/00001.m2ts".to_owned());
    make.faults = FakeFaults { no_file_events: true, altered, ..FakeFaults::default() };
    make
}

impl Rig {
    /// Start the worker anew, its first reader, MakeMKV, without a
    /// registration.
    async fn unregister_makemkv(&mut self) {
        self.stop().await;
        let make = &mut self.cfg.optical.fake_readers.as_mut().unwrap()[0];
        assert_eq!(make.kind, ReaderKind::MakeMkv);
        (make.ready, make.missing) = (false, ReaderMissing::Registration);
        self.start().await;
    }
}

/// The three streams of [`Rig::three`]'s disc.
fn three() -> Vec<(Target, Vec<u8>)> {
    let mut all = whole();
    all.push((Target::Disc { run: 1, index: 2 }, THIRD_DATA.to_vec()));
    all
}

/// Who was tried in `report`, how each ended and why.
fn tried(report: &PassReport) -> Vec<(ReaderKind, PassEnd, Option<ReadCauseKind>)> {
    report.tried.iter().map(|t| (t.reader, t.end, t.cause.as_ref().map(|c| c.kind))).collect()
}

/// MakeMKV, named before FreeMKV, sends as it reads: the menu's file and a
/// finished stream are with the core while it is still at the disc. No other
/// reader follows it then, whatever its own end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn makemkv_named_first_sends_while_it_reads_and_nothing_follows_it() {
    const LAST: &str = "BDMV/STREAM/00900.m2ts";
    for fails in [None, Some(PassEnd::PassReaderFailed)] {
        let tag = format!("makemkv-sends-{}", fails.is_some());
        let mut files = menu_disc(100, 4);
        files.push((LAST, THIRD_DATA.to_vec()));
        let (mut make, free, last) = (FakeReader::new(ReaderKind::MakeMkv), reader(), gate(LAST));
        make.faults = FakeFaults { gate: Some(last.clone()), ..FakeFaults::default() };
        make.faults.end_before = fails.map(|end| (LAST.to_owned(), end));
        let next = free.runs.clone();
        let rig = Rig::disc(&tag, vec![make, free], &files, None).await;
        rig.push("read", MENU_FIRST).await;
        reached(&last).await;
        assert_eq!(rig.uploaded("read").await, (MENU, menu_clip(100)), "{tag}");
        assert_eq!(rig.uploaded("read").await, (EPISODE, episode()), "{tag}");
        last.open.notify_one();
        let (report, uploads) = rig.rest("read").await;
        assert_eq!((report.end, report.reader), (fails.unwrap_or(PassEnd::PassDone), Some(ReaderKind::MakeMkv)), "{tag}: {}", report.detail);
        assert_eq!(tried(&report), [(ReaderKind::MakeMkv, report.end, None)], "{tag}");
        assert_eq!((rig.reads(), next.load(Ordering::SeqCst)), (1, 0), "{tag}");
        let rest = (Target::Disc { run: 1, index: 2 }, THIRD_DATA.to_vec());
        assert_eq!(uploads, if fails.is_some() { vec![] } else { vec![rest] }, "{tag}");
        rig.end().await;
    }
}

/// The look at the sectors of a DVD MakeMKV read fails, with FreeMKV named
/// after it: MakeMKV reads the disc once more, as when it is the only one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dvd_makemkv_read_badly_is_mended_by_makemkv() {
    let untold = FakeFaults { unknown_damage: true, no_file_events: true, ..FakeFaults::default() };
    let spoiled = Some(("VIDEO_TS/VTS_01_1.VOB".to_owned(), 20 * SECTOR as u64..30 * SECTOR as u64));
    let (mut make, free, disc) = (FakeReader::new(ReaderKind::MakeMkv), reader(), dvd());
    make.script = vec![FakeFaults { spoiled, ..untold.clone() }];
    make.faults = untold;
    let next = free.runs.clone();
    let files: Vec<(&str, Vec<u8>)> = disc.iter().map(|(path, bytes)| (path.as_str(), bytes.clone())).collect();
    let rig = Rig::disc("makemkv-mends", vec![make, free], &files, None).await;
    let (report, _) = rig.run("read", DAY).await;
    assert_eq!((report.end, report.reader), (PassEnd::PassDone, Some(ReaderKind::MakeMkv)), "{}", report.detail);
    assert_eq!((rig.reads(), next.load(Ordering::SeqCst), report.tried.len()), (2, 0, 1));
    assert!(report.accepted.iter().all(|f| f.reader == ReaderKind::MakeMkv), "{:?}", report.accepted);
    rig.keeps_nothing().await;
    rig.end().await;
}

/// What MakeMKV finished of a read that failed is kept, and a later pass sends
/// it first. FreeMKV does not follow it then, though MakeMKV cannot be used any
/// more or fails again. A pass that does not name MakeMKV sends none of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_makemkv_left_is_sent_first_unless_it_is_not_named() {
    use ReaderKind::{FreeMkv, MakeMkv};
    let registration = (MakeMkv, PassEnd::PassReaderRegistrationRequired, Some(ReadCauseKind::ReaderNotStarted));
    let cases = [
        ("unregistered", vec![MakeMkv, FreeMkv], registration, (1, 0)),
        ("fails", vec![MakeMkv, FreeMkv], (MakeMkv, PassEnd::PassReaderFailed, None), (2, 0)),
        ("unnamed", vec![FreeMkv], (FreeMkv, PassEnd::PassDone, None), (1, 1)),
    ];
    for (tag, asked, last, runs) in cases {
        let (mut make, free) = (makemkv(), reader());
        make.script = [PassEnd::PassReaderReadError, PassEnd::PassReaderFailed]
            .map(|end| FakeFaults { end_before: Some((THIRD.into(), end)), ..make.faults.clone() })
            .to_vec();
        let next = free.runs.clone();
        let mut rig = Rig::of(&format!("makemkv-later-{tag}"), vec![make, free], &[(THIRD, THIRD_DATA)]).await;
        let (report, _) = rig.run("one", DAY).await;
        assert_eq!(tried(&report), [(MakeMkv, PassEnd::PassReaderReadError, None)], "{tag}");
        assert!(rig.kept().join("f0").exists(), "{tag}: the finished file is kept");
        if tag == "unregistered" {
            rig.unregister_makemkv().await;
        }
        rig.spec.disc_read.as_mut().unwrap().readers = asked;
        let (report, uploads) = rig.run("two", DAY).await;
        assert_eq!((report.end, report.reader), (last.1, Some(last.0)), "{tag}: {}", report.detail);
        assert_eq!(tried(&report), [last], "{tag}");
        assert_eq!((rig.reads(), next.load(Ordering::SeqCst)), runs, "{tag}");
        assert!(report.accepted.iter().all(|f| f.reader == last.0), "{tag}: {:?}", report.accepted);
        if last.0 == FreeMkv {
            assert!(uploads == three(), "{tag}: other bytes than the disc's");
            rig.keeps_nothing().await;
        }
        rig.end().await;
    }
}

/// The look at MakeMKV's DVD failed and the pass was cancelled in its one more
/// read, so the core has accepted nothing. By the next pass MakeMKV has no
/// registration: what it left goes, and FreeMKV reads the disc.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_later_pass_hands_what_makemkv_left_unsent_to_freemkv() {
    const VIDEO: &str = "VIDEO_TS/VTS_01_1.VOB";
    let title = menu_fixture::DvdTitle { cells: &[(0, 199)], still: false };
    let disc = menu_fixture::dvd_titles_disc(&[title], &menu_fixture::dvd_title_video(&[100; 2]), &[200]);
    let files: Vec<(&str, Vec<u8>)> = disc.iter().map(|(path, bytes)| (path.as_str(), bytes.clone())).collect();
    let video = files.iter().find(|(path, _)| *path == VIDEO).unwrap().1.clone();
    let (mut make, free, again) = (FakeReader::new(ReaderKind::MakeMkv), reader(), gate(VIDEO));
    let untold = FakeFaults { unknown_damage: true, no_file_events: true, ..FakeFaults::default() };
    let spoiled = Some((VIDEO.to_owned(), 20 * SECTOR as u64..30 * SECTOR as u64));
    make.script = vec![FakeFaults { spoiled, ..untold.clone() }, FakeFaults { gate: Some(again.clone()), ..untold }];
    let next = free.runs.clone();
    let mut rig = Rig::disc("makemkv-unsent", vec![make, free], &files, None).await;
    rig.push("one", DAY).await;
    reached(&again).await;
    rig.core.push(&Push::Cancel { job: "one".into() }, &[]).await.unwrap();
    rig.core.wait_released(LIMIT, "one").await.expect("the drive is free");
    assert_eq!((rig.reads(), next.load(Ordering::SeqCst)), (2, 0));
    assert!(rig.kept().join("f0").exists());
    rig.unregister_makemkv().await;

    let (report, uploads) = rig.run("two", DAY).await;
    assert_eq!((report.end, report.reader), (PassEnd::PassDone, Some(ReaderKind::FreeMkv)), "{}", report.detail);
    let given_way = (ReaderKind::MakeMkv, PassEnd::PassReaderRegistrationRequired, Some(ReadCauseKind::ReaderNotStarted));
    assert_eq!(tried(&report), [given_way, (ReaderKind::FreeMkv, PassEnd::PassDone, None)]);
    assert_eq!((rig.reads(), next.load(Ordering::SeqCst)), (2, 1));
    assert!(uploads == [(Target::Disc { run: 1, index: 0 }, video)], "other bytes than the disc's");
    rig.keeps_nothing().await;
    rig.end().await;
}

/// The reverse: what FreeMKV finished of a read that failed goes when a later
/// pass names MakeMKV alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_later_pass_hands_what_freemkv_left_to_makemkv() {
    let (mut free, mut make) = (late_reader(), FakeReader::new(ReaderKind::MakeMkv));
    free.faults.altered = Some("BDMV/STREAM/00001.m2ts".into());
    free.script = vec![FakeFaults { end_before: Some((THIRD.into(), PassEnd::PassReaderFailed)), ..free.faults.clone() }];
    make.faults.no_file_events = true;
    let next = make.runs.clone();
    let mut rig = Rig::of("freemkv-later", vec![free, make], &[(THIRD, THIRD_DATA)]).await;
    let (report, _) = rig.run("one", DAY).await;
    assert_eq!((report.end, report.reader), (PassEnd::PassReaderFailed, Some(ReaderKind::FreeMkv)), "{}", report.detail);
    assert!(rig.kept().join("f0").exists());
    rig.spec.disc_read.as_mut().unwrap().readers = vec![ReaderKind::MakeMkv];
    let (report, uploads) = rig.run("two", DAY).await;
    assert_eq!((report.end, report.reader), (PassEnd::PassDone, Some(ReaderKind::MakeMkv)), "{}", report.detail);
    assert_eq!((rig.reads(), next.load(Ordering::SeqCst)), (1, 1));
    assert!(uploads == three(), "other bytes than the disc's");
    assert!(report.accepted.iter().all(|f| f.reader == ReaderKind::MakeMkv), "{:?}", report.accepted);
    rig.keeps_nothing().await;
    rig.end().await;
}

/// A read that stays with the worker sends nothing, however large its files.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_of_a_read_that_stays_is_sent_ahead() {
    let (rig, pause) = large_rig("ahead-stays", false).await;
    rig.push("read", Some(Resume { keep_secs: 24 * 3600, menu_first: false, hold: true, size_later: false })).await;
    reached(&pause).await;
    pause.open.notify_one();
    let (report, uploads) = rig.report("read").await;
    assert_eq!((report.end, uploads.len()), (PassEnd::PassDone, 0), "{}", report.detail);
    assert!(rig.core.take_chunks_seen().is_empty());
    assert_eq!(report.kept.unwrap().chunks_sent, 0);
    rig.end().await;
}

/// The link is lost and a chunk spoilt while the reader runs: both chunks go
/// again, and the disc is read once.
#[tokio::test(flavor = "multi_thread")]
async fn a_chunk_lost_while_the_reader_runs_is_sent_again() {
    let (rig, pause) = large_rig("ahead-lost", false).await;
    rig.core.corrupt_next_chunk(3);
    rig.core.drop_link_after_chunks(2).await;
    rig.push("read", DAY).await;
    reached(&pause).await;
    let mut there: Vec<u32> = rig.stored(THERE as usize).await.iter().filter(|chunk| chunk.stored.is_some()).map(|chunk| chunk.index).collect();
    there.sort_unstable();
    assert_eq!(there, (0..THERE).collect::<Vec<_>>());
    pause.open.notify_one();
    let (report, uploads) = rig.report("read").await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(uploads, whole_large());
    assert_eq!(report.accepted, [good(0, &large_data()), good(1, SECOND_DATA)]);
    assert_eq!(rig.reads(), 1);
    rig.end().await;
}

/// The core cannot store anything while the reader runs: the reader goes on,
/// and the whole read goes up once it has ended.
#[tokio::test(flavor = "multi_thread")]
async fn what_cannot_be_sent_ahead_goes_up_when_the_reader_has_ended() {
    let (rig, pause) = large_rig("ahead-refused", false).await;
    rig.core.fail_store(Some(std::io::ErrorKind::PermissionDenied));
    rig.push("read", DAY).await;
    reached(&pause).await;
    let said = || rig.core.logs().0.into_iter().any(|r| r.record.message.contains("no more is sent while the reader runs"));
    if !said() {
        rig.core.wait_for(LIMIT, |_| said().then_some(())).await.expect("sending ahead is given up");
    }
    // Those that were on their way with the refused one.
    tokio::time::timeout(LIMIT, rig.core.chunks_settled()).await.expect("the chunks are done with");
    assert!(rig.core.take_chunks_seen().iter().all(|chunk| chunk.stored.is_none()));
    rig.core.fail_store(None);
    pause.open.notify_one();
    let (report, uploads) = rig.report("read").await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(uploads, whole_large());
    let mut expected: Vec<_> = (0..LARGE_CHUNKS).map(|chunk| (0, chunk, Some(Stored::Written))).collect();
    expected.push((1, 0, Some(Stored::Written)));
    assert_eq!(sent(&rig.core.take_chunks_seen()), expected);
    assert_eq!(rig.reads(), 1);
    rig.end().await;
}

/// A pass that fetches the menu of the disc `files`.
async fn fetch_rig(tag: &str, files: &[(&str, Vec<u8>)], fake: FakeMenuClips) -> Rig {
    let mut rig = Rig::disc(tag, vec![reader()], files, Some(fake)).await;
    rig.spec = spec(PassKind::DiscMenuClips, None);
    rig
}

async fn clips_rig(tag: &str, fake: FakeMenuClips) -> Rig {
    fetch_rig(tag, &menu_disc(100, 4), fake).await
}

/// The state of an HDMV or DVD menu drawn with an ffmpeg that gives no
/// frame.
const WITHOUT_FRAMES: MenuPagesState = MenuPagesState::Partial(MenuPagesPartial::BackgroundMissing);

/// The menu of [`menu_disc`]: one page whose one button plays the episode.
fn assert_menu(menu: &MenuPages, state: &Option<MenuPagesState>, source: MenuPagesSource) {
    let facts = &menu.facts;
    assert_eq!((state.as_ref(), &facts.state), (Some(&facts.state), &WITHOUT_FRAMES));
    assert_eq!((facts.kind, facts.source), (MenuPagesKind::Hdmv, source));
    let [page] = &facts.pages[..] else { panic!("{:?}", facts.pages) };
    let [button] = &page.buttons[..] else { panic!("{:?}", page.buttons) };
    let plays: Vec<_> = button.targets.iter().map(|target| (target.kind, target.number)).collect();
    assert_eq!(plays, [(DrawnTargetKind::Playlist, Some(10))]);
    assert_eq!(button.area.map(|area| area.x), Some(100));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_menu_is_fetched_and_drawn_without_a_read() {
    let rig = clips_rig("clips", FakeMenuClips { clips: vec![MENU_CLIP.into()], ..FakeMenuClips::default() }).await;
    let (report, uploads) = rig.run("clips", None).await;
    assert_eq!((report.end, &report.menu_clips), (PassEnd::PassDone, &None), "{}", report.detail);
    assert!(uploads.is_empty(), "the clips stay with the worker");
    assert_menu(&rig.menu_drawn().expect("the menu's pages"), &report.menu_pages, MenuPagesSource::FetchedAhead);
    assert_eq!(rig.reads(), 0);
    rig.end().await;
}

/// The menu of a DVD is drawn in the language the pass names, and without
/// one in the disc's first.
#[tokio::test(flavor = "multi_thread")]
async fn a_menu_is_drawn_in_the_language_the_pass_names() {
    let fake = FakeMenuClips { clips: vec!["VIDEO_TS/VIDEO_TS.VOB".into(), DVD_MENU.into()], ..FakeMenuClips::default() };
    let mut rig = fetch_rig("clips-language", &dvd_menu_disc(40, 1), fake).await;
    for (job, asked, drawn) in [("default", None, "en"), ("french", Some("fr"), "fr"), ("absent", Some("ja"), "en")] {
        rig.menu_language = asked.map(|code| DiscLanguage::new(code).unwrap());
        let (report, _) = rig.run(job, None).await;
        assert_eq!((report.end, &report.menu_pages), (PassEnd::PassDone, &Some(WITHOUT_FRAMES)), "{job}: {}", report.detail);
        let menu = rig.menu_drawn().expect("the menu's pages");
        assert_eq!((menu.facts.kind, menu.facts.language), (MenuPagesKind::Dvd, DiscLanguage::new(drawn)), "{job}");
    }
    rig.end().await;
}

/// Wait until the core has a line of the menu's work, at `level`, that starts
/// with `start`; the line.
async fn menu_line(rig: &Rig, level: Level, start: &str) -> String {
    let said = || {
        let records = rig.core.logs().0.into_iter().map(|r| r.record);
        records.into_iter().find(|r| r.target == "worker::optical::menu_pages" && r.level == level && r.message.starts_with(start)).map(|r| r.message)
    };
    match said() {
        Some(line) => line,
        None => rig.core.wait_for(LIMIT, |_| said()).await.expect("the line"),
    }
}

/// What the fetch leaves is all the menu is drawn from: the helper's own
/// code brings it from an image of the disc. The parser opens the menu file
/// of a DVD that shows no page as well, and the file of a Blu-ray's menu may
/// be longer than what is fetched of it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_menu_is_drawn_from_what_the_fetch_brings_alone() {
    let mut long = menu_disc(100, 4);
    long.iter_mut().filter(|(path, _)| *path == MENU_CLIP).for_each(|(_, clip)| *clip = menu_fixture::long_menu_clip(100, (9 << 20) / 6144));
    for (tag, disc, files, kind) in [
        ("alone-dvd", FakeDisc::Clear, dvd_menu_disc(40, 1), MenuPagesKind::Dvd),
        ("alone-bluray", FakeDisc::Clear, menu_disc(100, 4), MenuPagesKind::Hdmv),
        ("alone-bluray-long", FakeDisc::Clear, long, MenuPagesKind::Hdmv),
    ] {
        let rig = fetch_rig(tag, &files, FakeMenuClips { disc: Some(disc), ..FakeMenuClips::default() }).await;
        let (report, _) = rig.run("clips", None).await;
        assert_eq!((report.end, &report.menu_clips, &report.menu_pages), (PassEnd::PassDone, &None, &Some(WITHOUT_FRAMES)), "{tag}: {}", report.detail);
        assert_eq!(rig.menu_drawn().expect("the menu's pages").facts.kind, kind, "{tag}");
        rig.end().await;
    }
}

/// The same of a protected DVD; and the image it needs is in the log and
/// told to the core.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_protected_menus_image_is_told_and_the_menu_drawn_from_it() {
    let rig = fetch_rig("alone-protected", &dvd_menu_disc(40, 1), FakeMenuClips { disc: Some(FakeDisc::Protected), ..FakeMenuClips::default() }).await;
    rig.push("clips", None).await;
    let image = |e| match e {
        Event::Notice(Notice::PassProgress { reader_phase: Some(ReaderPhase::MenuImage), read_bytes, total_bytes, .. }) => Some((read_bytes, total_bytes)),
        Event::Report { .. } => panic!("the image was not told"),
        _ => None,
    };
    let (read, need) = rig.core.wait_for(LIMIT, image).await.expect("the image is told");
    let need = need.expect("what it needs");
    assert!(need > 0 && read == Some(0), "{read:?} of {need}");
    let (report, _) = rig.rest("clips").await;
    assert_eq!((report.end, &report.menu_clips, &report.menu_pages), (PassEnd::PassDone, &None, &Some(WITHOUT_FRAMES)), "{}", report.detail);
    assert_eq!(rig.menu_drawn().expect("the menu's pages").facts.kind, MenuPagesKind::Dvd);
    let started = menu_line(&rig, Level::Info, "the disc's menu is protected").await;
    assert_eq!(started, format!("the disc's menu is protected: MakeMKV starts on an image of the disc's first {need} bytes for {DVD_MENU}"));
    let ended = menu_line(&rig, Level::Info, "MakeMKV's image for the disc's menu is over").await;
    assert!(ended.contains(&format!("{need} of {need} bytes after 0 s")), "{ended}");
    rig.end().await;
}

/// A file the menu needs and that did not come is named, in the log and in
/// the report.
#[tokio::test(flavor = "multi_thread")]
async fn the_file_a_menu_misses_is_named() {
    let rig = fetch_rig("alone-missing", &dvd_menu_disc(40, 1), FakeMenuClips { clips: vec![DVD_MENU.into()], ..FakeMenuClips::default() }).await;
    let (report, _) = rig.run("clips", None).await;
    assert_eq!((report.end, &report.menu_pages), (PassEnd::PassDone, &Some(MenuPagesState::Failed(MenuPagesFault::FileMissing))), "{}", report.detail);
    let fault = report.navigation_fault.as_ref().expect("the file");
    assert_eq!((fault.kind, fault.file.as_deref()), (NavigationFaultKind::FileNotOpened, Some("VIDEO_TS/VIDEO_TS.VOB")));
    let line = menu_line(&rig, Level::Warn, "the disc's menu gave no page: MENU_PAGES_FAILED_FILE_MISSING").await;
    assert!(line.contains("VIDEO_TS/VIDEO_TS.VOB"), "{line}");
    rig.end().await;
}

/// `--optical-keep-menu`: what was fetched is also in a new folder of the one
/// it names, and what was there is as it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_fetched_menu_is_also_kept_where_a_developer_asks() {
    let disc = dvd_menu_disc(40, 1);
    let fake = FakeMenuClips { clips: vec!["VIDEO_TS/VIDEO_TS.VOB".into(), DVD_MENU.into()], ..FakeMenuClips::default() };
    let mut rig = fetch_rig("clips-kept", &disc, fake).await;
    rig.stop().await;
    let kept = rig.dir.join("kept");
    fs::create_dir_all(kept.join("menu-1")).unwrap();
    fs::write(kept.join("menu-1/neighbour"), b"kept").unwrap();
    rig.cfg.optical.keep_menu = Some(kept.clone());
    rig.start().await;
    let (report, _) = rig.run("clips", None).await;
    assert_eq!((report.end, &report.menu_pages), (PassEnd::PassDone, &Some(WITHOUT_FRAMES)), "{}", report.detail);
    let line = menu_line(&rig, Level::Warn, "--optical-keep-menu is set").await;
    assert!(line.contains("menu-2") && !line.contains(&*kept.to_string_lossy()), "{line}");
    for file in ["VIDEO_TS/VIDEO_TS.IFO", "VIDEO_TS/VIDEO_TS.VOB", DVD_MENU] {
        let whole = &disc.iter().find(|(path, _)| *path == file).unwrap().1;
        assert_eq!(&fs::read(kept.join("menu-2").join(file)).unwrap(), whole, "{file}");
    }
    let names = |dir: &Path| fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().file_name()).collect::<Vec<_>>();
    assert_eq!((names(&kept).len(), names(&kept.join("menu-1"))), (2, vec!["neighbour".into()]));
    rig.end().await;
}

/// Wait until no fetched file is left in the worker's scratch, which a pass
/// sees to after its report.
async fn no_clips_left(rig: &Rig) {
    fn fetched(dir: &Path) -> bool {
        let entries = fs::read_dir(dir).into_iter().flatten().flatten();
        entries.into_iter().any(|entry| entry.file_name() == "menu-clips" || (entry.path().is_dir() && fetched(&entry.path())))
    }
    let gone = async {
        while fetched(&rig.dir.join("scratch")) {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(LIMIT, gone).await.expect("the fetched files are gone");
}

/// A DVD's menu file may be far longer than what its menu is drawn from:
/// it is streamed to the worker's scratch, drawn from there and gone after.
#[tokio::test(flavor = "multi_thread")]
async fn a_dvds_long_menu_file_is_fetched_and_drawn() {
    let fake = FakeMenuClips { clips: vec!["VIDEO_TS/VIDEO_TS.VOB".into(), DVD_MENU.into()], ..FakeMenuClips::default() };
    let mut disc = dvd_menu_disc(40, 1);
    disc.iter_mut().filter(|(path, _)| *path == DVD_MENU).for_each(|(_, bytes)| bytes.resize(130 << 20, 0));
    let rig = fetch_rig("clips-long", &disc, fake).await;
    let neighbour = rig.dir.join("scratch/neighbour");
    fs::write(&neighbour, b"kept").unwrap();
    let (report, uploads) = rig.run("clips", None).await;
    assert_eq!((report.end, &report.menu_pages), (PassEnd::PassDone, &Some(WITHOUT_FRAMES)), "{}", report.detail);
    assert!(uploads.is_empty(), "the clips stay with the worker");
    assert_eq!(rig.menu_drawn().expect("the menu's pages").facts.kind, MenuPagesKind::Dvd);
    no_clips_left(&rig).await;
    assert_eq!(fs::read(neighbour).unwrap(), b"kept");
    rig.end().await;
}

/// What a pass that fetches `fake` of a disc with a Java menu reports, and
/// the pages it sends.
async fn java_pass(tag: &str, fake: FakeMenuClips) -> (Box<PassReport>, Option<MenuPages>) {
    let rig = fetch_rig(tag, &menu_fixture::java_files(), fake).await;
    let (report, uploads) = rig.run("clips", None).await;
    assert!(uploads.is_empty());
    let menu = rig.menu_drawn();
    rig.end().await;
    (report, menu)
}

fn java_files() -> JavaFiles {
    JavaFiles::synthetic(java_program::disc())
}

/// The pages of the Java menu every such test runs: three items in a
/// column, each of which plays a playlist.
fn assert_java_pages(state: &Option<MenuPagesState>, menu: &MenuPages) {
    let facts = &menu.facts;
    assert_eq!((state.as_ref(), &facts.state), (Some(&facts.state), &MenuPagesState::Complete));
    assert_eq!((facts.kind, facts.source), (MenuPagesKind::Java, MenuPagesSource::FetchedAhead));
    let [page] = &facts.pages[..] else { panic!("{:?}", facts.pages) };
    let mut items: Vec<_> = page
        .buttons
        .iter()
        .map(|item| {
            let area = item.area.expect("a place");
            let own = item.targets.iter().filter(|target| target.kind == DrawnTargetKind::Playlist && !target.at_startup && !target.behind_menu);
            assert!(item.normal.is_some() && item.chosen.is_some());
            ((area.x, area.y, area.width, area.height), own.map(|target| target.number).collect::<Vec<_>>())
        })
        .collect();
    items.sort();
    assert_eq!(items, [((100, 100, 300, 50), vec![Some(100)]), ((100, 200, 300, 50), vec![Some(101)]), ((100, 300, 300, 50), vec![Some(102)])]);
}

/// With clips beside it, and without any.
#[tokio::test(flavor = "multi_thread")]
async fn a_java_menu_is_drawn_like_any_other() {
    for (tag, fault) in [("java-clips", None), ("java-alone", Some(MenuClipsFault::NoMenu))] {
        let fake = FakeMenuClips { clips: vec![MENU_CLIP.into()], fault, java: Some(Ok(java_files())), ..FakeMenuClips::default() };
        let (report, menu) = java_pass(tag, fake).await;
        assert_eq!((report.end, &report.menu_clips), (PassEnd::PassDone, &fault.map(MenuClipsReason::Known)), "{tag}: {}", report.detail);
        assert_java_pages(&report.menu_pages, &menu.expect("the menu's pages"));
    }
}

/// Its files could not be read, did not come, or are no program.
#[tokio::test(flavor = "multi_thread")]
async fn a_java_menu_that_fails_says_why_and_sends_nothing() {
    let broken = java_program::disc().into_iter().map(|(path, bytes)| if path.ends_with(".jar") { (path, vec![0; 64]) } else { (path, bytes) }).collect();
    for (tag, java, expected) in [
        ("java-unreadable", Some(Err(MenuPagesFault::FileUnreadable.into())), Some(MenuPagesFault::FileUnreadable)),
        ("java-absent", None, Some(MenuPagesFault::FileMissing)),
        ("java-broken", Some(Ok(JavaFiles::synthetic(broken))), None),
    ] {
        let (report, menu) = java_pass(tag, FakeMenuClips { clips: vec![MENU_CLIP.into()], java, ..FakeMenuClips::default() }).await;
        assert_eq!((report.end, &report.menu_clips), (PassEnd::PassDone, &None), "{tag}: {}", report.detail);
        let Some(MenuPagesState::Failed(fault)) = report.menu_pages else { panic!("{tag}: {:?}", report.menu_pages) };
        assert!(expected.is_none_or(|expected| expected == fault), "{tag}: {fault:?}");
        assert!(menu.is_none(), "{tag}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn with_neither_clips_nor_pages_the_clips_fault_ends_the_pass() {
    let (fault, java) = (MenuClipsFault::OpenFailed, MenuPagesFault::LimitReached);
    let (report, menu) = java_pass("java-neither", FakeMenuClips { fault: Some(fault), java: Some(Err(java.into())), ..FakeMenuClips::default() }).await;
    assert_eq!((report.end, report.menu_clips), (fault.end(), Some(MenuClipsReason::Known(fault))));
    assert_eq!((report.menu_pages, menu), (Some(MenuPagesState::Failed(java)), None));
}

#[tokio::test(flavor = "multi_thread")]
async fn why_menu_clips_did_not_come_is_in_the_report() {
    for &fault in MenuClipsFault::ALL {
        let rig = clips_rig(&format!("clips-{}", fault.code().to_lowercase()), FakeMenuClips { fault: Some(fault), ..FakeMenuClips::default() }).await;
        let (report, uploads) = rig.run("clips", None).await;
        assert_eq!((report.end, report.menu_clips), (fault.end(), Some(MenuClipsReason::Known(fault))));
        assert_eq!((report.read_cause.map(|cause| cause.kind), report.navigation_fault), (Some(ReadCauseKind::MenuClipsFailed), None));
        // A disc without a menu is no failure of its pages.
        assert_eq!(report.menu_pages.is_none(), fault == MenuClipsFault::NoMenu, "{fault:?}: {:?}", report.menu_pages);
        assert!(report.menu_pages.is_none_or(|state| !state.has_pages()));
        assert!(uploads.is_empty() && rig.menu_drawn().is_none());
        rig.end().await;
    }
}

/// The file, where in it and the system's error, beside the fault's code.
#[tokio::test(flavor = "multi_thread")]
async fn what_kept_menu_clips_from_coming_is_in_the_report() {
    let io = Some(IoFault { kind: IoFaultKind::CopyProtected, code: Some(-2147286263) });
    let refused = NavigationFault { length: Some(4096), offset: Some(0), io, ..NavigationFault::new(NavigationFaultKind::FileNotRead) }.naming(DVD_MENU);
    let fake = FakeMenuClips { fault: Some(MenuClipsFault::Scrambled), told: Some(refused.clone()), ..FakeMenuClips::default() };
    let rig = fetch_rig("clips-refused", &dvd_menu_disc(40, 1), fake).await;
    let (report, _) = rig.run("clips", None).await;
    assert_eq!((report.end, report.navigation_fault), (MenuClipsFault::Scrambled.end(), Some(refused)));
    let line = "the disc's menu clips were not fetched: MENU_CLIPS_SCRAMBLED: a file could not be read, VIDEO_TS/VTS_01_0.VOB of 4096 bytes from byte 0 \
                (NAV_FILE_NOT_READ, IO_COPY_PROTECTED -2147286263)";
    assert_eq!(report.detail, line);
    rig.end().await;
}

/// From the read's own files, once, after them.
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_reads_menu_is_drawn_from_its_files() {
    for (tag, resume) in [("pages-day", DAY), ("pages-menu-first", MENU_FIRST)] {
        let rig = Rig::menu(tag, reader()).await;
        let (report, uploads) = rig.run("read", resume).await;
        assert_eq!((report.end, uploads.len()), (PassEnd::PassDone, 2), "{tag}: {}", report.detail);
        assert_eq!(sent(&rig.core.take_chunks_seen()), [(0, 0, Some(Stored::Written)), (1, 0, Some(Stored::Written))], "{tag}");
        assert_menu(&rig.menu_drawn().expect("the menu's pages"), &report.menu_pages, MenuPagesSource::FinishedRead);
        rig.end().await;
    }
}

/// A read that keeps nothing here has its menu fetched, and is none the
/// worse when that fails.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_menu_never_fails_the_read() {
    let fault = MenuClipsFault::DiscUnreadable;
    for (tag, fault) in [("pages-fetched", None), ("pages-failed", Some(fault))] {
        let fake = FakeMenuClips { clips: vec![MENU_CLIP.into()], fault, ..FakeMenuClips::default() };
        let fetches = fake.runs.clone();
        let rig = Rig::disc(tag, vec![reader()], &menu_disc(100, 4), Some(fake)).await;
        let (report, uploads) = rig.run("read", None).await;
        assert_eq!(report.end, PassEnd::PassDone, "{tag}: {}", report.detail);
        assert_eq!(uploads, [(MENU, menu_clip(100)), (EPISODE, episode())], "{tag}");
        assert_eq!((fetches.load(Ordering::SeqCst), &report.menu_clips), (1, &None), "{tag}");
        match (fault, rig.menu_drawn()) {
            (None, Some(menu)) => assert_menu(&menu, &report.menu_pages, MenuPagesSource::FetchedAhead),
            (Some(_), None) => assert_eq!(report.menu_pages, Some(MenuPagesState::Failed(MenuPagesFault::FileUnreadable)), "{tag}"),
            (_, menu) => panic!("{tag}: {menu:?}"),
        }
        rig.end().await;
    }
}

/// While the menu is drawn the pass is told to go on, its drive is free for
/// another job, and a cancel ends it at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_menu_is_drawn_without_the_drive_and_stops_with_its_job() {
    let rig = Rig::menu("pages-cancel", reader()).await;
    let drawing = Arc::new(tokio::sync::Notify::new());
    fault::hold_menu("pages-cancel-read", drawing.clone());
    rig.push("pages-cancel-read", DAY).await;
    tokio::time::timeout(LIMIT, drawing.notified()).await.expect("the menu is being drawn");
    let goes_on = |e| match e {
        Event::Uploaded { target: Target::MenuPages { .. }, .. } | Event::Report { .. } => panic!("the menu is held"),
        Event::Notice(Notice::PassProgress { job, run: 1, .. }) if job == "pages-cancel-read" => Some(()),
        _ => None,
    };
    rig.core.wait_for(LIMIT, goes_on).await.expect("the pass is told to go on");
    let other = Push::Job {
        title: None,
        kept: None,
        job: "other".into(),
        resource: Some(format!("drive:{}", rig.source.drive)),
        drive: Some(rig.source.clone()),
        handle: String::new(),
        size: 0,
        prefetch: vec![],
        slice_units: None,
    };
    rig.core.set_retain(vec!["pages-cancel-read".into(), "other".into()]);
    rig.core.push(&other, &[]).await.unwrap();
    let both = |e| match e {
        Event::CheckIn(c) => (c.status.jobs.len() == 2).then_some(()),
        Event::Heartbeat(h) => (h.status.jobs.len() == 2).then_some(()),
        Event::Notice(Notice::JobRefused { reason, .. }) => panic!("{reason:?}"),
        _ => None,
    };
    rig.core.wait_for(LIMIT, both).await.expect("the drive went to the other job");
    rig.core.push(&Push::Cancel { job: "pages-cancel-read".into() }, &[]).await.unwrap();
    let gone = |e| match e {
        Event::Uploaded { target: Target::MenuPages { .. }, .. } => panic!("no pages of a cancelled job"),
        Event::CheckIn(c) => (c.status.jobs.len() == 1).then_some(()),
        Event::Heartbeat(h) => (h.status.jobs.len() == 1).then_some(()),
        _ => None,
    };
    rig.core.wait_for(LIMIT, gone).await.expect("the cancelled job is gone");
    rig.end().await;
}

/// The core ends the fetch when it wants the drive for a read.
#[tokio::test(flavor = "multi_thread")]
async fn a_fetch_of_menu_clips_gives_way_to_a_read() {
    let held = gate("");
    let fake = FakeMenuClips { clips: vec![MENU_CLIP.into()], gate: Some(held.clone()), ..FakeMenuClips::default() };
    let mut rig = clips_rig("clips-give-way", fake).await;
    let neighbour = rig.dir.join("scratch/neighbour");
    fs::write(&neighbour, b"kept").unwrap();
    rig.push("clips", None).await;
    reached(&held).await;
    // It is in the middle of a file, and the core hears that it goes on.
    let goes_on = |e| matches!(e, Event::Notice(Notice::PassProgress { job, run: 1, .. }) if job == "clips").then_some(());
    rig.core.wait_for(LIMIT, goes_on).await.expect("the pass is told to go on");
    rig.core.push(&Push::Cancel { job: "clips".into() }, &[]).await.unwrap();
    rig.core.wait_released(LIMIT, "clips").await.expect("the drive is free");
    no_clips_left(&rig).await;
    assert_eq!(fs::read(neighbour).unwrap(), b"kept");
    rig.spec = spec(PassKind::DiscRead, Some(DiscRead { readers: vec![ReaderKind::FreeMkv], files: listed() }));
    let (report, _) = rig.run("read", MENU_FIRST).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    rig.end().await;
}

/// A pass that fetches the menu of the disc `files` and samples its titles,
/// with an ffmpeg that makes stills if `stills`.
#[cfg(unix)]
async fn previews_rig(tag: &str, files: &[(&str, Vec<u8>)], fake: FakeMenuClips, stills: bool) -> Rig {
    let mut rig = fetch_rig(tag, files, fake).await;
    rig.early_previews = true;
    if stills {
        rig.stop().await;
        rig.cfg.ffmpeg = disc_ffmpeg_stills(&rig.dir);
        rig.start().await;
    }
    rig
}

/// The facts of the early previews in `uploads`, which hold nothing else, in
/// the order they came.
#[cfg(unix)]
fn previews_of(uploads: &[(Target, Vec<u8>)]) -> Vec<PreviewFacts> {
    let each = uploads.iter().zip(0..).map(|((target, frame), n)| {
        assert_eq!(*target, Target::EarlyPreview { run: 1, index: n });
        let preview = early_previews::decode(frame).unwrap();
        assert_eq!(preview.still, STILL);
        preview.facts
    });
    each.collect()
}

/// The numbers of the samples of `title`.
#[cfg(unix)]
fn samples_of(previews: &[PreviewFacts], title: u32) -> Vec<u32> {
    previews.iter().filter(|facts| facts.title == title).map(|facts| facts.sample).collect()
}

/// The early previews come whatever becomes of the menu, which alone says
/// how the pass ended; and not at all when nobody asks.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn early_previews_come_with_a_menu_and_without() {
    for (tag, fault) in [("previews", None), ("previews-no-menu", Some(MenuClipsFault::NoMenu)), ("previews-failed-menu", Some(MenuClipsFault::DiscUnreadable))]
    {
        let fake = FakeMenuClips { clips: vec![MENU_CLIP.into()], fault, ..FakeMenuClips::default() };
        let mut rig = previews_rig(tag, &menu_fixture::titles_disc(), fake, true).await;
        let (report, uploads) = rig.run("asked", None).await;
        assert_eq!(report.end, fault.map_or(PassEnd::PassDone, |fault| fault.end()), "{tag}: {}", report.detail);
        assert_eq!(rig.menu_drawn().is_some(), fault.is_none(), "{tag}");
        let previews = previews_of(&uploads);
        let said = report.early_previews.expect("what came of them");
        assert_eq!((said.state, said.cause, said.sent as usize), (EarlyPreviewsState::Complete, None, previews.len()), "{tag}");
        assert!(said.missing.is_empty(), "{tag}: {:?}", said.missing);
        // The titles as long as an episode first.
        assert_eq!(previews.iter().map(|facts| facts.title).take(12).collect::<Vec<_>>(), [[20; 6], [21; 6]].concat(), "{tag}");
        assert_eq!([20, 21, 22].map(|title| samples_of(&previews, title).len()), [6, 6, 2], "{tag}");
        assert_eq!((previews[0].at_ms, previews[0].chapter), (130_000, Some(2)), "{tag}");
        no_clips_left(&rig).await;

        rig.early_previews = false;
        let (report, uploads) = rig.run("not-asked", None).await;
        assert_eq!((report.early_previews, uploads), (None, vec![]), "{tag}");
        rig.end().await;
    }
}

/// Every picture is black: each still is looked for further on in its
/// chapter, and what is there at the last try is sent.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn black_early_previews_are_looked_for_further_on() {
    let fake = FakeMenuClips { fault: Some(MenuClipsFault::NoMenu), ..FakeMenuClips::default() };
    let mut rig = previews_rig("previews-black", &menu_fixture::titles_disc(), fake, false).await;
    rig.stop().await;
    rig.cfg.ffmpeg = disc_ffmpeg_black_stills(&rig.dir);
    rig.start().await;
    let (report, uploads) = rig.run("asked", None).await;
    let mut previews = previews_of(&uploads);
    let said = report.early_previews.expect("what came of them");
    assert_eq!((said.state, said.cause, said.sent as usize), (EarlyPreviewsState::Complete, None, previews.len()));
    assert_eq!([20, 21, 22].map(|title| samples_of(&previews, title).len()), [6, 6, 2]);
    previews.retain(|facts| facts.title == 20);
    previews.sort_by_key(|facts| facts.sample);
    // Half a minute into a chapter of 100 seconds, and two thirds of the rest.
    let of: Vec<_> = previews.iter().map(|facts| (facts.chapter, facts.at_ms)).collect();
    assert_eq!(of, (1..=6_u32).map(|n| (Some(n + 1), u64::from(n) * 100_000 + 76_666)).collect::<Vec<_>>());
    rig.end().await;
}

/// A read wants the drive: the sampling stops at once, and what had come
/// stays with the core.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn early_previews_give_way_to_a_read() {
    let held = gate("");
    let fake = FakeMenuClips { clips: vec![MENU_CLIP.into()], sample_gate: Some((2, held.clone())), ..FakeMenuClips::default() };
    let mut rig = previews_rig("previews-give-way", &menu_fixture::titles_disc(), fake, true).await;
    let neighbour = rig.dir.join("scratch/neighbour");
    fs::write(&neighbour, b"kept").unwrap();
    rig.push("previews", None).await;
    reached(&held).await;
    let mut sent = Vec::new();
    while sent.len() < 2 {
        let preview = |e| match e {
            Event::Uploaded { target: target @ Target::EarlyPreview { .. }, data, .. } => Some((target, data)),
            Event::Report { .. } => panic!("the sampling is held"),
            _ => None,
        };
        sent.push(rig.core.wait_for(LIMIT, preview).await.expect("an early preview"));
    }
    assert_eq!(samples_of(&previews_of(&sent), 20), [0, 1]);
    rig.core.push(&Push::Cancel { job: "previews".into() }, &[]).await.unwrap();
    rig.core.wait_released(LIMIT, "previews").await.expect("the drive is free");
    let gone = async {
        while files_under(&rig.dir.join("scratch")).iter().any(|name| name == "early-previews") {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(LIMIT, gone).await.expect("the windows are gone");
    assert_eq!(fs::read(neighbour).unwrap(), b"kept");
    let files = menu_fixture::titles_disc().into_iter().filter(|(path, _)| path.starts_with("BDMV/STREAM/"));
    let mut files: Vec<_> = files.map(|(path, data)| DiscFile { path: path.into(), length: data.len() as u64 }).collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    rig.spec = spec(PassKind::DiscRead, Some(DiscRead { readers: vec![ReaderKind::FreeMkv], files }));
    rig.early_previews = false;
    let (report, _) = rig.run("read", None).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    rig.end().await;
}

/// The names of all that is in `dir`, at any depth.
#[cfg(unix)]
fn files_under(dir: &Path) -> Vec<std::ffi::OsString> {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    entries.flat_map(|entry| [vec![entry.file_name()], if entry.path().is_dir() { files_under(&entry.path()) } else { vec![] }].concat()).collect()
}

/// The titles whose samples cannot be placed, and the ones ffmpeg makes no
/// still of, are told of one by one and stop no other.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_early_preview_that_does_not_come_is_told_of() {
    let files: Vec<_> = menu_fixture::titles_disc().into_iter().filter(|(path, _)| *path != "BDMV/CLIPINF/00020.clpi").collect();
    let missing_of = |missing: &[MissingPreview], title: u32| -> Vec<EarlyPreviewFault> {
        missing.iter().filter(|missing| missing.title == title).map(|missing| missing.fault.clone()).collect()
    };
    for (tag, stills) in [("previews-partial", true), ("previews-not-decoded", false)] {
        let fake = FakeMenuClips { fault: Some(MenuClipsFault::NoMenu), ..FakeMenuClips::default() };
        let rig = previews_rig(tag, &files, fake, stills).await;
        let (report, uploads) = rig.run("asked", None).await;
        let said = report.early_previews.expect("what came of them");
        assert_eq!(missing_of(&said.missing, 20), vec![EarlyPreviewFault::NoAccessPoint; 6], "{tag}");
        let previews = previews_of(&uploads);
        if stills {
            assert_eq!((said.state, samples_of(&previews, 21)), (EarlyPreviewsState::Partial, (0..6).collect()), "{tag}");
        } else {
            assert_eq!((said.state, previews.len()), (EarlyPreviewsState::Failed, 0), "{tag}");
            assert_eq!(missing_of(&said.missing, 21), vec![EarlyPreviewFault::NotDecoded; 6], "{tag}");
        }
        rig.end().await;
    }
}

/// Two clips of [`menu_fixture::titles_disc`].
#[cfg(unix)]
const EPISODES: [&str; 2] = ["BDMV/STREAM/00020.m2ts", "BDMV/STREAM/00021.m2ts"];

/// The units of the files the read of [`ranges_rig`] merges to.
#[cfg(unix)]
const PARTS: [(&str, std::ops::Range<usize>); 3] = [(EPISODES[0], 10..20), (EPISODES[0], 300..301), (EPISODES[1], 100..102)];

#[cfg(unix)]
fn part_data(index: usize) -> Vec<u8> {
    let (_, units) = &PARTS[index];
    let unit = CLIP_UNIT as usize;
    menu_fixture::numbered_clip(720 * menu_fixture::TITLE_UNITS)[units.start * unit..units.end * unit].to_vec()
}

/// A pass that reads four parts of two clips, two of which share a unit.
#[cfg(unix)]
async fn ranges_rig(tag: &str, ranges: Option<FakeRanges>) -> Rig {
    let fake = FakeMenuClips { ranges, ..FakeMenuClips::default() };
    let mut rig = Rig::disc(tag, vec![reader()], &menu_fixture::titles_disc(), Some(fake)).await;
    let clip_length = (720 * menu_fixture::TITLE_UNITS) as u64 * CLIP_UNIT;
    let part = |clip: usize, offset: u64, length: u64| ClipRange { path: EPISODES[clip].into(), clip_length, offset, length };
    let u = CLIP_UNIT;
    let ranges = vec![part(1, 100 * u + 7, u), part(0, 10 * u + 192, 5 * u), part(0, 15 * u + 192, 4 * u), part(0, 300 * u, 1)];
    rig.spec = PassSpec { range_read: Some(RangeRead { ranges }), ..spec(PassKind::DiscRangeRead, None) };
    rig
}

/// What the report says of each part.
#[cfg(unix)]
fn parts_of(rig: &Rig, report: &PassReport) -> Vec<RangeOutcome> {
    let files = rig.spec.range_read.as_ref().unwrap().merged().unwrap();
    assert_eq!(report.ranges.len(), files.len());
    for ((index, file), result) in (0..).zip(&files).zip(&report.ranges) {
        assert!(result.index == index && result.is_of(file), "{result:?}");
    }
    report.ranges.iter().map(|result| result.outcome.clone()).collect()
}

/// The places in the clips the library was given units of.
#[cfg(unix)]
fn units(of: &[(u32, std::ops::Range<u64>)]) -> Vec<(u32, u64)> {
    of.iter().flat_map(|(clip, units)| units.clone().map(|unit| (*clip, unit * CLIP_UNIT))).collect()
}

/// Only the units the chosen parts lie in are read, once each, and no reader
/// of the whole disc is started.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn clip_ranges_are_read_and_nothing_else_of_the_disc() {
    for (tag, resume) in [("ranges", None), ("ranges-kept", DAY)] {
        let fake = FakeRanges::default();
        let rig = ranges_rig(tag, Some(fake.clone())).await;
        let (report, uploads) = rig.run("read", resume).await;
        assert_eq!(report.end, PassEnd::PassDone, "{tag}: {}", report.detail);
        let all: Vec<_> = (0..3).map(|index| (Target::Disc { run: 1, index }, part_data(index as usize))).collect();
        assert_eq!(uploads, all, "{tag}");
        assert_eq!(*fake.given.lock().unwrap(), units(&[(20, 10..20), (20, 300..301), (21, 100..102)]), "{tag}");
        assert_eq!(parts_of(&rig, &report), vec![RangeOutcome::VouchedByReader; 3], "{tag}");
        assert_eq!(clip_ranges::vouched(rig.spec.range_read.as_ref().unwrap(), &report.ranges), [true; 3], "{tag}");
        assert_eq!((report.reader, rig.reads()), (Some(ReaderKind::MakeMkv), 0), "{tag}");
        assert!(report.unreadable.is_empty() && report.menu_pages.is_none(), "{tag}");
        if resume.is_some() {
            let accepted: Vec<_> = (0..3).map(|index| AcceptedFile { reader: ReaderKind::MakeMkv, ..good(index, &part_data(index as usize)) }).collect();
            assert_eq!(report.accepted, accepted);
        }
        rig.end().await;
    }
}

/// A part the library could not decrypt comes with its cause and no bytes;
/// the others come all the same.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_clip_range_that_fails_is_told_of_and_the_others_come() {
    let fake = FakeRanges { refused: vec![(20, 12 * CLIP_UNIT)], ..FakeRanges::default() };
    let rig = ranges_rig("ranges-failed", Some(fake)).await;
    let neighbour = rig.dir.join("scratch/neighbour");
    fs::write(&neighbour, b"kept").unwrap();
    let (report, uploads) = rig.run("read", DAY).await;
    assert_eq!(report.end, PassEnd::PassReaderFailed, "{}", report.detail);
    assert_eq!(uploads, [1, 2].map(|index| (Target::Disc { run: 1, index }, part_data(index as usize))));
    assert_eq!(parts_of(&rig, &report), [RangeOutcome::UnitNotDecrypted, RangeOutcome::VouchedByReader, RangeOutcome::VouchedByReader]);
    assert_eq!(report.ranges[0].at, Some(12 * CLIP_UNIT));
    let cause = report.tried[0].cause.as_ref().expect("why");
    assert_eq!((&cause.kind, cause.file, cause.count, cause.of), (&ReadCauseKind::RangesNotRead, Some(0), Some(1), Some(3)));
    assert_eq!(fs::read(neighbour).unwrap(), b"kept");
    rig.end().await;
}

/// A read that gives way keeps the parts it has, and the next pass reads the
/// others only.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_read_of_clip_ranges_gives_way_and_goes_on_later() {
    let held = gate("");
    let fake = FakeRanges { gate: Some((1, held.clone())), ..FakeRanges::default() };
    let mut rig = ranges_rig("ranges-give-way", Some(fake.clone())).await;
    let neighbour = rig.dir.join("scratch/neighbour");
    fs::write(&neighbour, b"kept").unwrap();
    rig.push("first", DAY).await;
    reached(&held).await;
    // The first part goes up while the reader is at the second.
    assert_eq!(rig.uploaded("first").await, (Target::Disc { run: 1, index: 0 }, part_data(0)));
    rig.core.push(&Push::Cancel { job: "first".into() }, &[]).await.unwrap();
    rig.core.wait_released(LIMIT, "first").await.expect("the drive is free");
    let gone = async {
        while files_under(&rig.dir.join("scratch")).iter().any(|name| name == "clip-ranges") {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(LIMIT, gone).await.expect("the read's own folder is gone");
    assert_eq!(fs::read(&neighbour).unwrap(), b"kept");

    // Another job has the drive meanwhile.
    let ranges = std::mem::replace(&mut rig.spec, spec(PassKind::DiscNavigation, None));
    let (report, _) = rig.run("between", None).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);

    fake.given.lock().unwrap().clear();
    held.open.notify_one();
    rig.spec = ranges;
    let (report, _) = rig.run("second", DAY).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(*fake.given.lock().unwrap(), units(&[(20, 300..301), (21, 100..102)]));
    assert_eq!(parts_of(&rig, &report), vec![RangeOutcome::VouchedByReader; 3]);
    assert_eq!(report.accepted.iter().map(|file| file.index).collect::<Vec<_>>(), [0, 1, 2]);
    rig.end().await;
}

/// A worker says that it can read parts of clips only when it can, and the
/// core sends such a pass to no other.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_without_the_library_is_sent_no_clip_ranges() {
    for (tag, fake) in [("ranges-can", Some(FakeRanges::default())), ("ranges-cannot", None)] {
        let can = fake.is_some();
        let rig = ranges_rig(tag, fake).await;
        assert_eq!(rig.try_push("read", None).await.is_ok(), can, "{tag}");
        if can {
            let done = |e| if let Event::Report { report, .. } = e { Some(report) } else { None };
            let report = rig.core.wait_for(LIMIT, done).await.expect("a report");
            assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
        }
        rig.core.push(&Push::Cancel { job: "read".into() }, &[]).await.unwrap();
        let idle = |e| match e {
            Event::CheckIn(c) if c.status.jobs.is_empty() => c.optical.map(|optical| optical.clip_ranges),
            _ => None,
        };
        assert_eq!(rig.core.wait_for(LIMIT, idle).await, Some(can), "{tag}");
        rig.end().await;
    }
}

fn listed() -> Vec<DiscFile> {
    [(MENU_CLIP, menu_clip(100)), (EPISODE_CLIP, episode())].map(|(path, data)| DiscFile { path: path.into(), length: data.len() as u64 }).to_vec()
}
