//! A disc read that stays with its worker, and the jobs made of it there,
//! against the reference core: the read sends no file, a remux reads the
//! worker's own copy, and a copy that is gone or damaged ends the job's pass
//! with that reason and touches nothing beside it. A title the worker makes of
//! it stays there too, and its encodes read it there.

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
use scryer_transcode_link::kept_title::{KeptTitle, PhaseCheck, PhaseFound, TitleChapter, TitleFacts, TitleFile, TitleItem, TitleTrack, TitleUse};
use scryer_transcode_link::messages::{DriveSource, PassEnd, PassReport, Push, SourceMode};
use scryer_transcode_testcore::fixture::{av_source, ffmpeg_under_test, require, temp};
use scryer_transcode_testcore::server::{Event, TestCore};
use scryer_transcode_testcore::standin::{disc_ffmpeg, disc_ffmpeg_of};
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
const HELD: Option<Resume> = Some(Resume { keep_secs: 24 * 3600, menu_first: false, hold: true, size_later: false });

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
        range_read: None,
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
        let ffmpeg = if ffmpeg { disc_ffmpeg_of(&dir, &ffmpeg_under_test().unwrap()) } else { disc_ffmpeg(&dir) };
        let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), ffmpeg);
        cfg.optical.reading = scryer_transcode_worker::config::DiscReading::On;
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
                    assert!(c.ffmpeg.does_disc_and_menu_work());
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
        self.core
            .push(
                &Push::Pass {
                    menu_language: None,
                    early_previews: false,
                    title: None,
                    job,
                    run: 1,
                    keep_from: None,
                    mapped: None,
                    resume,
                    spec: Box::new(spec),
                },
                &[],
            )
            .await
            .unwrap();
    }

    /// A drive job with the rig's drive pass, to its report.
    async fn read(&self, job: &str, resume: Option<Resume>) -> (Box<PassReport>, Vec<(Target, Vec<u8>)>) {
        let push = Push::Job {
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
        self.push(push, resume, self.read.clone()).await;
        self.report(job).await
    }

    /// A remux of the first stream as the worker kept it. The core has no
    /// source of its handle, so a read of it from there would fail the pass.
    async fn push_title(&self, job: &str, source: &KeptSource) {
        let push = Push::Job {
            title: None,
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

/// When the first stream's video starts and ends on its own clock: the muxer
/// starts the audio at 1.4 s, the video after the audio's 256 samples of
/// priming, and it is 20 s long.
const IN: u32 = 63_240;
const OUT: u32 = IN + 20 * 45_000;

/// The first stream twice, as a title of two play items.
fn two_items(rig: &Rig) -> (KeptSource, KeptTitle) {
    let one = rig.title_source();
    let source = KeptSource { extents: vec![one.extents[0]; 2], ..one };
    let item = TitleItem {
        bytes: rig.first.len() as u64,
        copy: remux(),
        codecs: vec!["V_MPEG4/ISO/AVC".into(), "A_AC3".into()],
        tracks: vec![1, 2],
        in_45k: IN,
        out_45k: OUT,
        connection: 1,
    };
    let track = |language: &str| TitleTrack { language: language.into() };
    let title = KeptTitle {
        items: vec![item.clone(), item],
        tracks: vec![track("und"), track("eng")],
        chapters: vec![TitleChapter { at_45k: 0, name: Some("One".into()) }],
        forced_subtitle: None,
        dolby_vision: None,
    };
    (source, title)
}

/// An encode's pass of the title's file: here both its tracks, copied.
fn encode() -> PassSpec {
    let copy = |stream| SideTrack::Copy { stream, stream_id: None, drop_before: None, subtitle: None, title: Title::Keep, default: DefaultFlag::Keep };
    PassSpec {
        source: Some(Source { format: SourceFormat::Matroska, seek_cs: 0, probe: None, video_codec: None }),
        tracks: vec![copy(0), copy(1)],
        ..spec(PassKind::Transcode)
    }
}

type Answer = (Box<PassReport>, Vec<(Target, Vec<u8>)>);

impl Rig {
    async fn hold_title(&self, job: &str, source: &KeptSource, title: &KeptTitle) {
        let push = Push::Job {
            title: Some(Box::new(title.clone())),
            kept: Some(source.clone()),
            job: job.into(),
            resource: None,
            drive: None,
            handle: format!("kept-{job}"),
            size: source.size().unwrap(),
            prefetch: vec![],
            slice_units: None,
        };
        self.core.set_retain(vec![job.into()]);
        self.core.push(&push, &[]).await.unwrap();
        self.core.wait_taken(LIMIT, job).await.expect("the job is held");
    }

    /// One pass of a job that stays held.
    async fn run(&self, job: &str, run: u32, spec: PassSpec, title: Option<TitleUse>) -> Answer {
        self.core
            .push(
                &Push::Pass {
                    menu_language: None,
                    early_previews: false,
                    title,
                    job: job.into(),
                    run,
                    keep_from: None,
                    mapped: None,
                    resume: None,
                    spec: Box::new(spec),
                },
                &[],
            )
            .await
            .unwrap();
        let mut uploads = Vec::new();
        let report = self
            .core
            .wait_for(LIMIT, |e| match e {
                Event::Uploaded { job: j, target, data } if j == job => {
                    uploads.push((target, data));
                    None
                }
                Event::Report { job: j, run: r, report } if (j.as_str(), r) == (job, run) => Some(report),
                _ => None,
            })
            .await
            .expect("a report");
        (report, uploads)
    }

    async fn build(&self, job: &str, run: u32) -> TitleFacts {
        let (report, uploads) = self.run(job, run, PassSpec::title_build(), None).await;
        assert_eq!((report.end, uploads.len()), (PassEnd::PassDone, 0), "{}", report.detail);
        report.title.expect("the title's facts")
    }

    async fn let_go(&self, job: &str) {
        self.core.push(&Push::Cancel { job: job.into() }, &[]).await.unwrap();
        self.ended(job).await;
    }

    /// The worker holds `job` no longer, so it takes the next one.
    async fn ended(&self, job: &str) {
        self.core.wait_released(LIMIT, job).await.expect("the job is let go");
    }

    /// The title's file of the one job that has one.
    fn title_file(&self) -> PathBuf {
        let jobs = self.dir.join("scratch").join(WORK_DIR).join("jobs");
        let mut found = fs::read_dir(jobs).unwrap().map(|e| e.unwrap().path().join("title.mkv")).filter(|p| p.exists());
        let file = found.next().expect("a title's file");
        assert!(found.next().is_none());
        file
    }
}

fn of(file: TitleFile) -> Option<TitleUse> {
    Some(TitleUse { file, phases: vec![] })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(all(fixture_has = "libx264", fixture_has = "ac3", under_test_found, under_test_floor)),
    ignore = "needs the fixture ffmpeg's libx264 and ac3 encoders and an ffmpeg under test at the worker's floor"
)]
async fn a_title_is_made_and_encoded_where_its_disc_was_read() {
    require(&["libx264", "ac3"], &[]);
    let mut rig = Rig::new("built", None, FakeFaults::default()).await;
    let (report, _) = rig.read("read", HELD).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    let (source, title) = two_items(&rig);
    rig.hold_title("t", &source, &title).await;
    let facts = rig.build("t", 1).await;
    assert_eq!(facts.file.size, fs::metadata(rig.title_file()).unwrap().len());
    assert_eq!(facts.file.blake3, blake3_digest(&fs::read(rig.title_file()).unwrap()));
    assert_eq!(facts.edges.iter().map(|e| e.track).collect::<Vec<_>>(), [1, 2]);
    assert_eq!(facts.edges[0].first_key_ns, Some(0));
    assert_eq!(facts.edges[0].last_ns, Some(39_960_000_000), "the last of 40 s at 25 fps");
    assert_eq!(facts.grids.iter().map(|g| g.stream).collect::<Vec<_>>(), [1]);
    assert_eq!(facts.analysis["duration_seconds"], 40.0);
    assert_eq!(facts.analysis["streams"].as_array().map(Vec::len), Some(2));
    // Asked again, it says the same of the same file.
    let again = rig.build("t", 2).await;
    assert_eq!((again.file, &again.edges, &again.grids), (facts.file, &facts.edges, &facts.grids));
    assert_eq!(again.analysis["streams"], facts.analysis["streams"]);

    // Only what the encode puts out is sent.
    let (report, uploads) = rig.run("t", 3, encode(), of(facts.file)).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(report.source.as_ref().map(|s| s.mode), Some(SourceMode::Kept));
    let (video, audio) = blocks(&rig.dir, &uploads);
    assert_eq!(video, 1000, "both items");
    assert!(audio > 1200, "{audio}");
    // Neither the read nor its neighbour in the title changed.
    assert_eq!(fs::read(rig.kept().join("f0")).unwrap(), rig.first);
    assert_eq!(fs::read(rig.kept().join("f1")).unwrap(), SECOND_DATA);
    assert_eq!(rig.reads(), 1);

    // Not where the title's audio starts.
    let grid = facts.grids[0].grid;
    let check = PhaseCheck { stream: 1, seek_ms: 10_000, seam_ms: 12_000, grid, key_offset: grid.key_offset + 1 };

    rig.ended("t").await;
    // After a restart the file left behind is read if it still is the one the
    // core named, and made again, byte for byte, if it is not.
    rig.hold_title("again", &source, &title).await;
    assert_eq!(rig.build("again", 1).await.file, facts.file);
    let whole = fs::read(rig.title_file()).unwrap();
    for (run, spoilt) in [(2, false), (3, true)] {
        rig.stop().await;
        let mut left = whole.clone();
        if spoilt {
            let middle = left.len() / 2;
            left[middle] ^= 1;
        }
        fs::write(rig.title_file(), left).unwrap();
        rig.start().await;
        rig.hold_title("again", &source, &title).await;
        // A pass that starts nothing, so the job goes on.
        let (report, uploads) = rig.run("again", run, encode(), Some(TitleUse { file: facts.file, phases: vec![check] })).await;
        assert_eq!((report.end, uploads.len()), (PassEnd::PassAudioPhase, 0), "{}", report.detail);
        assert_eq!(report.cache.served_bytes > 0, spoilt, "it reads the kept clips only to make the file again");
        assert_eq!(fs::read(rig.title_file()).unwrap(), whole);
    }
    let (report, uploads) = rig.run("again", 4, encode(), of(facts.file)).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(blocks(&rig.dir, &uploads).0, 1000);
    rig.ended("again").await;

    // It is damaged while the worker has it: the encode that meets that fails,
    // and the next one makes it again.
    rig.hold_title("spoilt", &source, &title).await;
    rig.build("spoilt", 1).await;
    let mut file = fs::OpenOptions::new().write(true).open(rig.title_file()).unwrap();
    std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(whole.len() as u64 / 2)).unwrap();
    std::io::Write::write_all(&mut file, &[0; 64]).unwrap();
    let (report, _) = rig.run("spoilt", 2, encode(), of(facts.file)).await;
    assert_eq!(report.end, PassEnd::PassSourceFailed, "{}", report.detail);
    let (report, _) = rig.run("spoilt", 3, encode(), of(facts.file)).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);

    rig.ended("spoilt").await;
    // The core names another file: nothing is encoded, and the job's later
    // passes may still read this one.
    rig.hold_title("other", &source, &title).await;
    let mut other = facts.file;
    other.blake3[0] ^= 1;
    let (report, uploads) = rig.run("other", 1, encode(), of(other)).await;
    assert_eq!((report.end, uploads.len()), (PassEnd::PassTitleChanged, 0), "{}", report.detail);
    // The audio does not start where the core took it to.
    let (report, uploads) = rig.run("other", 2, encode(), Some(TitleUse { file: facts.file, phases: vec![check] })).await;
    assert_eq!((report.end, uploads.len()), (PassEnd::PassAudioPhase, 0), "{}", report.detail);
    let [PhaseFound::At { key_offset }] = report.phases[..] else { panic!("{:?}", report.phases) };
    let right = TitleUse { file: facts.file, phases: vec![PhaseCheck { key_offset, ..check }] };
    let (report, _) = rig.run("other", 3, encode(), Some(right)).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(all(fixture_has = "libx264", fixture_has = "ac3", under_test_found, under_test_floor)),
    ignore = "needs the fixture ffmpeg's libx264 and ac3 encoders and an ffmpeg under test at the worker's floor"
)]
async fn a_title_that_cannot_be_made_says_why_and_leaves_what_is_kept() {
    require(&["libx264", "ac3"], &[]);
    let mut rig = Rig::new("unbuilt", None, FakeFaults::default()).await;
    let beside = rig.kept().with_file_name("beside");
    fs::create_dir_all(&beside).unwrap();
    fs::write(beside.join("a"), b"a").unwrap();
    let (report, _) = rig.read("read", HELD).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    let (source, title) = two_items(&rig);

    // Other tracks than the core planned for.
    let mut tracks = title.clone();
    tracks.items[1].codecs[1] = "A_DTS".into();
    rig.hold_title("tracks", &source, &tracks).await;
    let (report, _) = rig.run("tracks", 1, PassSpec::title_build(), None).await;
    assert_eq!((report.end, report.fault.as_deref()), (PassEnd::PassTitleJoinFailed, Some("TRANSCODE_JOIN_APPEND_TRACK_MISMATCH")), "{}", report.detail);
    rig.let_go("tracks").await;
    // Items that do not meet.
    let mut gap = title.clone();
    gap.items[0].out_45k += 45_000;
    rig.hold_title("gap", &source, &gap).await;
    let (report, _) = rig.run("gap", 1, PassSpec::title_build(), None).await;
    assert_eq!(report.end, PassEnd::PassTitleJoinFailed, "{}", report.detail);
    assert!(report.fault.is_some_and(|f| f.starts_with("TRANSCODE_JOIN_")));
    // A pass that is neither of a title's.
    let (report, _) = rig.run("gap", 2, remux(), None).await;
    assert_eq!(report.end, PassEnd::PassRefused);
    rig.let_go("gap").await;

    // The kept bytes changed since: the disc is to be read again.
    let path = rig.kept().join("f0");
    let mut changed = rig.first.clone();
    let middle = changed.len() / 2;
    changed[middle] ^= 1;
    fs::write(&path, &changed).unwrap();
    rig.hold_title("damaged", &source, &title).await;
    let (report, _) = rig.run("damaged", 1, PassSpec::title_build(), None).await;
    assert_eq!(report.end, PassEnd::PassKeptDamaged, "{}", report.detail);
    rig.let_go("damaged").await;
    // No room for a second file as large as the title.
    rig.stop().await;
    rig.cfg.scratch_floor_bytes = 1 << 60;
    rig.start().await;
    rig.hold_title("room", &source, &title).await;
    let (report, _) = rig.run("room", 1, PassSpec::title_build(), None).await;
    assert_eq!(report.end, PassEnd::PassTitleNoRoom, "{}", report.detail);
    rig.let_go("room").await;
    // Letting the jobs go took their own folders and nothing else.
    assert_eq!(fs::read(&path).unwrap(), changed);
    assert_eq!(fs::read(rig.kept().join("f1")).unwrap(), SECOND_DATA);
    assert_eq!(fs::read(beside.join("a")).unwrap(), b"a");
    rig.end().await;
}
