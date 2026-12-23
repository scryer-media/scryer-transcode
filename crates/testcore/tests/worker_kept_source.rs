//! A disc read that stays with its worker, and the jobs made of it there,
//! against the reference core: the read sends no file, a remux reads the
//! worker's own copy, and a copy that is gone or damaged ends the job's pass
//! with that reason and touches nothing beside it.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use scryer_transcode_command::{DefaultFlag, DiscFile, DiscRead, PassKind, PassSpec, Probe, ReaderKind, SideTrack, Source, SourceFormat, Title};
use scryer_transcode_link::api::Target;
use scryer_transcode_link::blake3_digest;
use scryer_transcode_link::checkin::DriveState;
use scryer_transcode_link::chunks::{AcceptedFile, FileDamage, ReadId, Resume};
use scryer_transcode_link::kept::{KeptExtent, KeptSource, KeptSourceFile};
use scryer_transcode_link::messages::{DriveSource, PassEnd, PassReport, Push, SourceMode};
use scryer_transcode_testcore::fixture::{av_source, ffmpeg_under_test, require, temp};
use scryer_transcode_testcore::server::{Event, TestCore};
use scryer_transcode_worker::config::{FakeFaults, FakeReader, WorkerConfig};
use scryer_transcode_worker::fsx::WORK_DIR;
use scryer_transcode_worker::logging::Logger;
use scryer_transcode_worker::worker::Worker;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

mod common;
use common::scratch_let_go;

/// Failure bound on every wait.
const LIMIT: Duration = Duration::from_secs(180);
const FIRST: &str = "BDMV/STREAM/00001.m2ts";
const SECOND: &str = "BDMV/STREAM/00002.m2ts";
const SECOND_DATA: &[u8] = b"second stream";
const HELD: Option<Resume> = Some(Resume { keep_secs: 24 * 3600, menu_first: false, hold: true });

struct Rig {
    core: TestCore,
    dir: PathBuf,
    cfg: WorkerConfig,
    running: Option<(CancellationToken, JoinHandle<anyhow::Result<()>>)>,
    /// How often the reader was started.
    reads: Arc<AtomicU64>,
    source: DriveSource,
    read: PassSpec,
    first: Vec<u8>,
}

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
        stills: None,
        preview_clip: None,
        menu_text: None,
    }
}

/// The first stream's video and audio, as the fixture's muxer numbers them.
fn remux() -> PassSpec {
    let copy = |id| SideTrack::Copy { stream: 0, stream_id: Some(id), drop_before: None, subtitle: None, title: Title::Keep, default: DefaultFlag::Keep };
    PassSpec {
        source: Some(Source { format: SourceFormat::Mpegts, seek_cs: 0, probe: Some(Probe { duration_us: 60_000_000, bytes: 16 << 20 }), video_codec: None }),
        tracks: vec![copy(0x100), copy(0x101)],
        ..spec(PassKind::Remux)
    }
}

impl Rig {
    /// A disc whose first stream is `first`, read by a reader with `faults`.
    async fn new(tag: &str, first: Option<Vec<u8>>, faults: FakeFaults) -> Self {
        let dir = temp(&format!("kept-source-{tag}"));
        let ffmpeg = first.is_none();
        let first = first.unwrap_or_else(|| fs::read(av_source(&dir, "stream", &["-c:a", "ac3", "-b:a", "192k"], 48000, "ts")).unwrap());
        let slot = dir.join("slot");
        fs::create_dir_all(slot.join("BDMV/STREAM")).unwrap();
        fs::write(slot.join("BDMV/index.bdmv"), b"navigation").unwrap();
        fs::write(slot.join(FIRST), &first).unwrap();
        fs::write(slot.join(SECOND), SECOND_DATA).unwrap();
        let core = TestCore::start().await.unwrap();
        let ffmpeg = if ffmpeg { ffmpeg_under_test().unwrap() } else { dir.join("missing-ffmpeg") };
        let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), ffmpeg);
        cfg.optical.enabled = true;
        cfg.optical.fake = Some(slot);
        let mut reader = FakeReader::new(ReaderKind::FreeMkv);
        reader.faults = faults;
        let reads = reader.runs.clone();
        cfg.optical.fake_readers = Some(vec![reader]);
        cfg.scratch_floor_bytes = 0;
        cfg.cache_units = 16;
        cfg.nice = false;
        cfg.intervals.heartbeat = Duration::from_millis(200);
        cfg.core = Some(core.addr.to_string());
        cfg.enrol = Some(core.enrolment());
        let source = DriveSource { drive: String::new(), generation: 0, fingerprint: None };
        let mut rig = Self { core, dir, cfg, running: None, reads, source, read: spec(PassKind::DiscNavigation), first };
        rig.start().await;
        let (report, uploads) = rig.read("nav", None).await;
        assert_eq!(report.end, PassEnd::PassDone);
        let nav = scryer_transcode_link::navigation::decode(&uploads[0].1).unwrap();
        rig.source.fingerprint = Some(nav.fingerprint);
        let files = nav.entries.into_iter().filter(|e| e.path.starts_with("BDMV/STREAM/")).map(|e| DiscFile { path: e.path, length: e.length }).collect();
        rig.read = PassSpec { disc_read: Some(DiscRead { readers: vec![ReaderKind::FreeMkv], files }), ..spec(PassKind::DiscRead) };
        rig
    }

    async fn start(&mut self) {
        let stop = CancellationToken::new();
        let worker = Worker::new(self.cfg.clone(), Logger::quiet(), stop.clone()).await.unwrap();
        self.running = Some((stop, tokio::spawn(worker.run())));
        let drive = self
            .core
            .wait_for(LIMIT, |e| match e {
                Event::CheckIn(c) if !c.status.health.iter().any(|p| p.code == scryer_transcode_link::checkin::ProblemCode::Probing) => {
                    let optical = c.optical?;
                    assert!(optical.hold_reads);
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

    async fn push(&self, push: Push, resume: Option<Resume>, spec: PassSpec) {
        let Push::Job { job, .. } = &push else { panic!("not a job") };
        let job = job.clone();
        self.core.set_retain(vec![job.clone()]);
        self.core.push(&push, &[]).await.unwrap();
        self.core.wait_taken(LIMIT, &job).await.expect("the job is held");
        self.core.push(&Push::Pass { job, run: 1, keep_from: None, mapped: None, resume, spec: Box::new(spec) }, &[]).await.unwrap();
    }

    /// A drive job with the rig's drive pass, to its report.
    async fn read(&self, job: &str, resume: Option<Resume>) -> (Box<PassReport>, Vec<(Target, Vec<u8>)>) {
        let push = Push::Job {
            kept: None,
            job: job.into(),
            resource: Some(format!("drive:{}", self.source.drive)),
            drive: Some(self.source.clone()),
            handle: String::new(),
            size: 0,
            prefetch: vec![],
            slice_units: None,
        };
        self.push(push, resume, self.read.clone()).await;
        self.report(job).await
    }

    /// A remux of the first stream as the worker kept it. The core has no
    /// source of its handle, so a read of it from there would fail the pass.
    async fn push_title(&self, job: &str, source: &KeptSource) {
        let push = Push::Job {
            kept: Some(source.clone()),
            job: job.into(),
            resource: None,
            drive: None,
            handle: format!("kept-{job}"),
            size: source.size().unwrap(),
            prefetch: vec![],
            slice_units: None,
        };
        self.push(push, None, remux()).await;
    }

    async fn title(&self, job: &str, source: &KeptSource) -> (Box<PassReport>, Vec<(Target, Vec<u8>)>) {
        self.push_title(job, source).await;
        self.report(job).await
    }

    /// The report of `job`, whose pass runs, then the job let go.
    async fn report(&self, job: &str) -> (Box<PassReport>, Vec<(Target, Vec<u8>)>) {
        let mut uploads = Vec::new();
        let report = self
            .core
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
        self.core.push(&Push::Cancel { job: job.into() }, &[]).await.unwrap();
        self.core.wait_released(LIMIT, job).await.expect("the job is let go");
        (report, uploads)
    }

    /// The first stream, as the read's report named it.
    fn title_source(&self) -> KeptSource {
        let size = self.first.len() as u64;
        KeptSource {
            read: self.id(),
            files: vec![KeptSourceFile { index: 0, size, blake3: blake3_digest(&self.first) }],
            extents: vec![KeptExtent { file: 0, offset: 0, length: size }],
        }
    }

    fn id(&self) -> ReadId {
        ReadId::of(&self.source.fingerprint.unwrap(), &self.read).unwrap()
    }

    fn kept(&self) -> PathBuf {
        self.dir.join("scratch").join(WORK_DIR).join("kept").join(self.id().to_string())
    }

    fn reads(&self) -> u64 {
        self.reads.load(Ordering::SeqCst)
    }

    async fn end(mut self) {
        self.stop().await;
        fs::remove_dir_all(&self.dir).unwrap();
    }
}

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

/// The video and audio packets of a Matroska output.
fn blocks(dir: &std::path::Path, uploads: &[(Target, Vec<u8>)]) -> (usize, usize) {
    let [(_, data)] = uploads else { panic!("{} uploads", uploads.len()) };
    let path = dir.join("out.mkv");
    fs::write(&path, data).unwrap();
    let all = scryer_transcode_testcore::fixture::mkv_blocks(&path);
    (all.iter().filter(|b| b.0 == 1).count(), all.iter().filter(|b| b.0 == 2).count())
}

/// The read tells the core what it holds and sends nothing; read again, it
/// answers from what it kept, checked, without the reader.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_read_reports_its_files_and_sends_none() {
    let mut rig = Rig::new("held", Some(vec![7; 9 << 20]), FakeFaults::default()).await;
    let held = [good(0, &rig.first), good(1, SECOND_DATA)];
    let (report, uploads) = rig.read("one", HELD).await;
    assert_eq!((report.end, uploads.len()), (PassEnd::PassDone, 0), "{}", report.detail);
    assert_eq!(report.accepted, held);
    assert!(rig.core.take_chunks_seen().is_empty());
    rig.stop().await;
    rig.start().await;
    let (report, uploads) = rig.read("two", HELD).await;
    assert_eq!((report.end, uploads.len(), rig.reads()), (PassEnd::PassDone, 0, 1), "{}", report.detail);
    assert_eq!(report.accepted, held);
    // A kept file that changed since is read again, and only then named.
    let path = rig.kept().join("f0");
    let mut data = fs::read(&path).unwrap();
    data[5 << 20] ^= 1;
    fs::write(&path, data).unwrap();
    let (report, uploads) = rig.read("three", HELD).await;
    assert_eq!((report.end, uploads.len(), rig.reads()), (PassEnd::PassDone, 0, 2), "{}", report.detail);
    assert_eq!((report.accepted.as_slice(), report.kept.unwrap().damaged), (&held[..], 1));
    assert_eq!(fs::read(path).unwrap(), rig.first);
    rig.end().await;
}

/// What the reader could not read is said of the held file, so the core can
/// hold back the titles in it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_read_says_which_file_is_damaged() {
    let faults = FakeFaults { damaged: std::collections::BTreeMap::from([(SECOND.into(), 4)]), ..FakeFaults::default() };
    let rig = Rig::new("unreadable", Some(b"first".to_vec()), faults).await;
    let (report, uploads) = rig.read("one", HELD).await;
    assert_eq!((report.end, uploads.len()), (PassEnd::PassDiscUnreadable, 0), "{}", report.detail);
    let second = report.accepted.iter().find(|f| f.index == 1).expect("the damaged file is held");
    assert_eq!(second.unreadable, Some(FileDamage { bytes: Some(4) }));
    assert!(report.accepted.contains(&good(0, b"first")));
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(all(fixture_has = "libx264", fixture_has = "ac3", under_test_found, under_test_floor)),
    ignore = "needs the fixture ffmpeg's libx264 and ac3 encoders and an ffmpeg under test at the worker's floor"
)]
async fn a_title_is_made_of_the_kept_read_and_goes_on_after_a_restart() {
    require(&["libx264", "ac3"], &[]);
    let mut rig = Rig::new("title", None, FakeFaults::default()).await;
    let (report, _) = rig.read("read", HELD).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    let source = rig.title_source();
    // Stopped while the title goes up.
    rig.core.hold_job("cut");
    rig.push_title("cut", &source).await;
    rig.core.wait_for(LIMIT, |e| matches!(e, Event::BlockHeld { job, .. } if job == "cut").then_some(())).await.expect("the title is going up");
    if let Some((stop, _)) = &rig.running {
        stop.cancel();
    }
    rig.core.hold_blocks(false);
    rig.stop().await;
    rig.start().await;
    let (report, uploads) = rig.title("again", &source).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(report.source.as_ref().map(|s| s.mode), Some(SourceMode::Kept));
    let (video, audio) = blocks(&rig.dir, &uploads);
    assert_eq!(video, 500, "20 s at 25 fps");
    assert!(audio > 600, "{audio}");
    // The read is still there for the next title, unchanged.
    assert_eq!(fs::read(rig.kept().join("f0")).unwrap(), rig.first);
    let (report, _) = rig.title("next", &source).await;
    assert_eq!((report.end, rig.reads()), (PassEnd::PassDone, 1), "{}", report.detail);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(all(fixture_has = "libx264", fixture_has = "ac3", under_test_found, under_test_floor)),
    ignore = "needs the fixture ffmpeg's libx264 and ac3 encoders and an ffmpeg under test at the worker's floor"
)]
async fn a_copy_that_is_damaged_or_gone_ends_the_title_with_that_reason() {
    require(&["libx264", "ac3"], &[]);
    let rig = Rig::new("lost", None, FakeFaults::default()).await;
    let beside = rig.kept().with_file_name("beside");
    fs::create_dir_all(&beside).unwrap();
    fs::write(beside.join("a"), b"a").unwrap();
    let (report, _) = rig.read("read", HELD).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    let source = rig.title_source();
    // Not the bytes the core was told of.
    let mut other = source.clone();
    other.files[0].blake3[0] ^= 1;
    let (report, uploads) = rig.title("other", &other).await;
    assert_eq!((report.end, uploads.len()), (PassEnd::PassKeptDamaged, 0), "{}", report.detail);
    // The kept bytes changed since.
    let path = rig.kept().join("f0");
    let mut changed = rig.first.clone();
    let middle = changed.len() / 2;
    changed[middle] ^= 1;
    fs::write(&path, &changed).unwrap();
    let (report, uploads) = rig.title("changed", &source).await;
    assert_eq!((report.end, uploads.len()), (PassEnd::PassKeptDamaged, 0), "{}", report.detail);
    assert_eq!(fs::read(&path).unwrap(), changed, "the pass removes nothing");
    // The next read of the disc puts it right.
    let (report, _) = rig.read("read-2", HELD).await;
    assert_eq!((report.end, rig.reads()), (PassEnd::PassDone, 2), "{}", report.detail);
    let (report, _) = rig.title("right", &source).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    // Let go by the core: nothing is left to read, and nothing is made anew.
    rig.core.release_read(rig.id()).await.unwrap();
    let gone = |e| match e {
        Event::CheckIn(c) => (c.status.scratch.kept_bytes == 0 && !rig.kept().exists()).then_some(()),
        Event::Heartbeat(h) => (h.status.scratch.kept_bytes == 0 && !rig.kept().exists()).then_some(()),
        _ => None,
    };
    rig.core.wait_for(LIMIT, gone).await.expect("the read is gone");
    let (report, uploads) = rig.title("gone", &source).await;
    assert_eq!((report.end, uploads.len()), (PassEnd::PassKeptGone, 0), "{}", report.detail);
    assert!(!rig.kept().exists());
    assert_eq!(fs::read(beside.join("a")).unwrap(), b"a");
    rig.end().await;
}
