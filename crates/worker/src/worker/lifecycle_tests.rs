//! How a held job and its passes begin, end and leave their folders, and
//! what the worker sends again: the parts of [`Worker`] that meet each other
//! there. Every wait is on a gate, a notice or a state.
use super::menu_work::drive_key;
use super::*;
use scryer_transcode_command::Os;
use scryer_transcode_command::release::FFMPEG_FLOOR;
use scryer_transcode_link::checkin::{Drive, FfmpegSource};
use scryer_transcode_link::messages::{EjectRefusal, NoticeReader};
use scryer_transcode_optical::reader::DriveTarget;
use scryer_transcode_optical::reader::leftover;
use scryer_transcode_optical::{DiscFolder, DriveBackend, Unread};
use tokio::sync::oneshot;

type Asked = (http::Request<h2::RecvStream>, h2::server::SendResponse<Bytes>);

/// A failure bound, never a wait of that length. Under a paused clock it is
/// past every bound of the worker's own.
const BOUND: Duration = Duration::from_secs(24 * 3600);
const REAL_BOUND: Duration = Duration::from_secs(120);

/// A worker with its own folders and no ffmpeg, what it tells the core, what
/// stops it, and the folder to remove after.
pub(super) async fn worker(tag: &str, set: impl FnOnce(&mut WorkerConfig)) -> (Arc<Worker>, mpsc::Receiver<Bytes>, CancellationToken, PathBuf) {
    let dir = crate::testutil::temp(tag);
    let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), dir.join("missing-ffmpeg"));
    set(&mut cfg);
    let stop = CancellationToken::new();
    let worker = Worker::new(cfg, Logger::quiet(), stop.clone()).await.unwrap();
    let (tx, notices) = mpsc::channel(64);
    *worker.notices.locked() = Some(tx);
    (worker, notices, stop, dir)
}

/// A link to an in-memory core; its requests arrive on the channel.
pub(super) async fn link_pair() -> (Link, mpsc::UnboundedReceiver<Asked>) {
    let (a, b) = tokio::io::duplex(1 << 20);
    let (tx, asked) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut conn = h2::server::handshake(b).await.unwrap();
        while let Some(Ok(request)) = conn.accept().await {
            if tx.send(request).is_err() {
                break;
            }
        }
    });
    let (send, conn) = h2::client::handshake(a).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    (Link::with_request_timeout(send, Duration::from_secs(10)), asked)
}

pub(super) fn answer(mut to: h2::server::SendResponse<Bytes>, status: u16) {
    to.send_response(http::Response::builder().status(status).body(()).unwrap(), true).unwrap();
}

/// Work that ends when the sender says so.
pub(super) fn gated(what: &str) -> (oneshot::Sender<()>, Stuck) {
    let (open, gate) = oneshot::channel();
    let ended = Box::pin(async move {
        let _ = gate.await;
    });
    (open, Stuck { what: what.into(), ended })
}

fn on_drive(drive: &str) -> DriveSource {
    DriveSource { drive: drive.into(), generation: 1, fingerprint: None }
}

impl Worker {
    /// Hold `job`, of the disc in `drive`.
    pub(super) fn hold_drive(&self, drive: &str, job: &str) -> Arc<HeldJob> {
        self.hold(&drive_key(drive), job.into(), JobSource::Drive(on_drive(drive)));
        self.held.locked().job(job).unwrap()
    }

    async fn take_source(self: &Arc<Self>, job: &str, handle: &str) -> Arc<HeldJob> {
        self.take_job(ENCODER, job.into(), None, None, handle.into(), 1, &[], None, &Bytes::new()).await;
        self.held.locked().job(job).unwrap()
    }

    fn holds(&self, h: &Arc<HeldJob>) -> bool {
        self.held.locked().job(&h.job).is_some_and(|held| Arc::ptr_eq(&held, h))
    }

    /// A file in the run folder of pass `run` of `job`.
    fn output(&self, job: &str, run: u32) -> PathBuf {
        let dir = self.job_dir(job).join(format!("run-{run}"));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("output.part");
        std::fs::write(&file, b"x").unwrap();
        file
    }
}

fn refused(notices: &mut mpsc::Receiver<Bytes>) -> Notice {
    let mut reader = NoticeReader::default();
    reader.feed(&notices.try_recv().expect("a notice was sent"));
    reader.next_notice().unwrap().unwrap()
}

/// The core may push the next pass before it answers the report of the last:
/// that pass keeps the job, its cache and its folders.
#[tokio::test]
async fn a_pass_begun_before_the_last_report_was_answered_keeps_its_job() {
    let (worker, _notices, stop, dir) = worker("next-pass", |_| ()).await;
    let h = worker.take_source("encode", "source").await;
    assert!(worker.start_run(&h, 1));
    worker.finish_run(&h);
    assert!(worker.start_run(&h, 2));
    let output = worker.output("encode", 2);
    worker.end_job(&h, 1).await;
    assert!(worker.holds(&h) && !h.cancel.is_cancelled());
    assert_eq!(*h.run.borrow(), Some(2));
    assert!(worker.caches.locked().contains_key("encode") && output.exists());
    // With no newer pass the job ends, and none starts after that.
    worker.finish_run(&h);
    worker.end_job(&h, 2).await;
    assert!(!worker.holds(&h) && h.cancel.is_cancelled());
    assert!(!worker.caches.locked().contains_key("encode") && !worker.job_dir("encode").exists());
    assert!(!worker.start_run(&h, 3));
    stop.cancel();
    let _ = std::fs::remove_dir_all(dir);
}

/// A job whose pass is accepted ends when the work the pass left behind has
/// ended too, whichever comes last. Until then its drive is held and its
/// folder kept.
#[tokio::test]
async fn an_accepted_job_ends_only_when_its_lingering_work_has() {
    for accepted_first in [true, false] {
        let (worker, mut notices, stop, dir) = worker("lingering", |_| ()).await;
        let h = worker.hold_drive("slot", "disc");
        assert!(worker.start_run(&h, 1));
        let run_file = worker.output("disc", 1);
        let kept = worker.job_dir("disc").join("menu");
        std::fs::write(&kept, b"x").unwrap();
        worker.passes.send_modify(|n| *n += 1);
        let (open, stuck) = gated("the preview");
        let lingering = worker.wait_out(&h, 1, stuck, worker.job_dir("disc").join("run-1"));
        let settle = {
            let (worker, h) = (worker.clone(), h.clone());
            async move { worker.settle(&h, 1, Some(lingering), true).await }
        };
        if accepted_first {
            let settled = tokio::spawn(settle);
            tokio::time::timeout(REAL_BOUND, worker.passes.subscribe().wait_for(|n| *n == 0)).await.unwrap().unwrap();
            assert!(run_file.exists());
            still_held(&worker, &h, &kept, &mut notices).await;
            open.send(()).unwrap();
            tokio::time::timeout(REAL_BOUND, settled).await.unwrap().unwrap();
        } else {
            open.send(()).unwrap();
            tokio::time::timeout(REAL_BOUND, h.run.subscribe().wait_for(Option::is_none)).await.unwrap().unwrap();
            assert!(!run_file.exists());
            still_held(&worker, &h, &kept, &mut notices).await;
            tokio::time::timeout(REAL_BOUND, settle).await.unwrap();
        }
        assert!(!worker.holds(&h) && !worker.job_dir("disc").exists());
        stop.cancel();
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// The drive of `h` is refused to another job, and its folder is there.
async fn still_held(worker: &Arc<Worker>, h: &Arc<HeldJob>, kept: &Path, notices: &mut mpsc::Receiver<Bytes>) {
    worker.take_job(&drive_key("slot"), "other".into(), Some(on_drive("slot")), None, String::new(), 0, &[], None, &Bytes::new()).await;
    assert_eq!(refused(notices), Notice::JobRefused { job: "other".into(), reason: JobRefusal::WorkerHoldsAnother, held: Some("disc".into()) });
    assert!(worker.holds(h) && !h.cancel.is_cancelled() && kept.exists());
    assert_eq!(worker.status().await.jobs.len(), 1);
}

/// The pass of the job that was replaced still writes into the folders the
/// two share: a drop leaves them until it has ended.
#[tokio::test(start_paused = true)]
async fn a_dropped_job_keeps_the_folders_the_replaced_ones_pass_writes_into() {
    let (worker, _notices, stop, dir) = worker("drop-replaced", |_| ()).await;
    let first = worker.take_source("encode", "first").await;
    assert!(worker.start_run(&first, 1));
    let output = worker.output("encode", 1);
    let second = worker.take_source("encode", "second").await;
    assert!(!Arc::ptr_eq(&first, &second));
    tokio::time::timeout(BOUND, worker.drop_job("encode")).await.unwrap();
    assert!(output.exists() && worker.holds(&second));
    // Its pass over, the job is released, and a drop takes the folders.
    worker.finish_run(&first);
    assert!(!worker.holds(&second));
    tokio::time::timeout(BOUND, worker.drop_job("encode")).await.unwrap();
    assert!(!worker.job_dir("encode").exists());
    stop.cancel();
    let _ = std::fs::remove_dir_all(dir);
}

/// The sweep at the start takes only folders with the exact names the worker
/// gives.
#[test]
fn a_start_removes_only_run_folders_the_worker_named() {
    let dir = crate::testutil::temp("run-names");
    let (jobs, key) = (dir.join("jobs"), spill_key("job"));
    let theirs = [
        jobs.join(&key).join("run-"),
        jobs.join(&key).join("run-x"),
        jobs.join(&key).join("run-1a"),
        jobs.join(&key).join("run-+1"),
        jobs.join("not-a-key").join("run-1"),
        jobs.join("0123456789a").join("run-1"),
        jobs.join("0123456789abc").join("run-1"),
        jobs.join("0123456789AB").join("run-1"),
    ];
    let ours = [jobs.join(&key).join("run-1"), jobs.join(&key).join("run-23")];
    for folder in theirs.iter().chain(&ours) {
        std::fs::create_dir_all(folder).unwrap();
        std::fs::write(folder.join("file"), b"x").unwrap();
    }
    assert!(remove_run_folders(&jobs, &Logger::quiet()).is_empty());
    assert!(theirs.iter().all(|folder| folder.join("file").exists()));
    assert!(ours.iter().all(|folder| !folder.exists()));
    let _ = std::fs::remove_dir_all(dir);
}

/// The spill sweep takes the folders of jobs that are not listed, and one the
/// worker made and did not come to name; nothing else beside them.
#[test]
fn a_spill_sweep_removes_only_folders_named_like_a_key() {
    let dir = crate::testutil::temp("spill-names");
    let root = dir.join("spill");
    private_dir(&root).unwrap();
    let folder = |name: &str, id: Option<&str>| {
        let folder = root.join(name);
        std::fs::create_dir_all(&folder).unwrap();
        if let Some(id) = id {
            std::fs::write(folder.join("id"), id).unwrap();
        }
        folder
    };
    let listed = folder(&spill_key("listed"), Some("listed"));
    let gone = [folder(&spill_key("old"), Some("old")), folder(&spill_key("half-made"), None)];
    let theirs = [folder("not-a-key", None), folder("0123456789AB", None), folder("0123456789abc", Some("old")), folder("notes", Some("old"))];
    assert_eq!(remove_unlisted_spill(&root, &["listed".to_owned()].into()), 2);
    assert!(listed.exists() && theirs.iter().all(|folder| folder.exists()));
    assert!(gone.iter().all(|folder| !folder.exists()));
    let _ = std::fs::remove_dir_all(dir);
}

/// A disc reader an earlier process left running still writes into its run
/// folder: neither a retain nor a drop takes it until the reader is gone.
#[cfg(unix)]
#[tokio::test]
async fn a_left_readers_folder_stays_while_the_reader_runs() {
    use std::os::unix::process::CommandExt;
    let (worker, _notices, stop, dir) = worker("left-pinned", |_| ()).await;
    let output = worker.output("disc", 1);
    let mut left = std::process::Command::new("sleep");
    let mut left = crate::testutil::Reaped(left.arg("600").stdin(Stdio::null()).process_group(0).spawn().unwrap());
    let record = output.with_file_name(leftover::RECORD);
    assert!(leftover::record(&record, left.0.id(), "sr0").unwrap());
    let recorded = leftover::read_record(&record).unwrap();
    worker.left_readers.locked().push((spill_key("disc"), recorded));
    worker.retain(vec![]).await;
    assert!(output.exists());
    worker.drop_job("disc").await;
    assert!(output.exists());
    left.0.kill().unwrap();
    left.0.wait().unwrap();
    worker.retain(vec![]).await;
    assert!(!worker.job_dir("disc").exists() && worker.left_readers.locked().is_empty());
    stop.cancel();
    let _ = std::fs::remove_dir_all(dir);
}

/// As many jobs as a check-in can say are held, and no more.
#[tokio::test]
async fn a_job_more_than_a_check_in_can_say_is_refused() {
    let (worker, mut notices, stop, dir) = worker("most-held", |_| ()).await;
    for n in 0..MOST_HELD {
        worker.hold_drive(&format!("slot-{n}"), &format!("disc-{n}"));
    }
    worker.take_job(ENCODER, "encode".into(), None, None, "source".into(), 1, &[], None, &Bytes::new()).await;
    assert_eq!(refused(&mut notices), Notice::JobRefused { job: "encode".into(), reason: JobRefusal::WorkerHoldsAnother, held: None });
    assert_eq!(worker.status().await.jobs.len(), MOST_HELD);
    worker.checkin().await.encode().unwrap();
    stop.cancel();
    let _ = std::fs::remove_dir_all(dir);
}

fn pass_push(job: &str, run: u32) -> Push {
    let spec = serde_json::from_str(r#"{"kind":"disc_navigation"}"#).unwrap();
    Push::Pass {
        title: None,
        job: job.into(),
        run,
        spec: Box::new(spec),
        keep_from: None,
        mapped: None,
        resume: None,
        menu_language: None,
        early_previews: false,
    }
}

/// Pushes wait for the job queue within a bound of bytes, whatever their
/// number, and one that does not fit is answered. The bytes come back when a
/// push has been taken.
#[tokio::test]
async fn pushes_waiting_for_the_job_queue_are_bounded_in_bytes() {
    let (worker, mut notices, stop, dir) = worker("queue-bytes", |_| ()).await;
    let job = |n: usize| Push::Job {
        job: format!("job-{n}"),
        handle: "source".into(),
        size: 0,
        prefetch: vec![],
        slice_units: None,
        resource: None,
        drive: None,
        kept: None,
        title: None,
    };
    for n in 0..8 {
        worker.on_push(job(n), Bytes::new(), JOB_QUEUE_BYTES / 8);
    }
    assert!(notices.try_recv().is_err());
    worker.on_push(job(8), Bytes::new(), 1);
    assert_eq!(refused(&mut notices), Notice::JobRefused { job: "job-8".into(), reason: JobRefusal::ResourceUnavailable, held: None });
    // Each of the eight is refused for its size, and so has been taken.
    let queue = tokio::spawn(worker.clone().job_queue(worker.queue_rx.locked().take().unwrap()));
    let all = u32::try_from(JOB_QUEUE_BYTES).unwrap();
    drop(tokio::time::timeout(REAL_BOUND, worker.queue_room.acquire_many(all)).await.unwrap().unwrap());
    for n in 0..8 {
        assert_eq!(refused(&mut notices), Notice::JobRefused { job: format!("job-{n}"), reason: JobRefusal::SourceSizeOutOfRange, held: None });
    }
    stop.cancel();
    tokio::time::timeout(REAL_BOUND, queue).await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

/// Passes that have ended but whose reports do not get through count toward
/// a bound; at it, the next pass is answered and not begun.
#[tokio::test]
async fn a_pass_past_the_most_still_ending_is_answered_and_not_begun() {
    let (worker, _notices, stop, dir) = worker("most-passes", |_| ()).await;
    let (link, mut asked) = link_pair().await;
    worker.links.set(Some(link));
    let h = worker.hold_drive("slot", "disc");
    worker.passes.send_replace(MOST_PASSES);
    worker.on_job_push(pass_push("disc", 1), Bytes::new()).await;
    assert!(!h.running() && worker.holds(&h) && !h.cancel.is_cancelled());
    assert_eq!(*worker.passes.borrow(), MOST_PASSES);
    let (request, respond) = tokio::time::timeout(REAL_BOUND, asked.recv()).await.unwrap().unwrap();
    assert_eq!(request.uri().path(), Route::Report { job: "disc".into(), run: 1 }.path());
    answer(respond, 204);
    stop.cancel();
    let _ = std::fs::remove_dir_all(dir);
}

/// The core may take a status gathered before a run was let go after the
/// run's report. The report names the last such status: that one shows the
/// run and is not numbered above it, and the next one is, without the run.
#[tokio::test]
async fn a_report_names_the_last_status_that_shows_its_run() {
    let (worker, _notices, stop, dir) = worker("last-status", |_| ()).await;
    let (link, mut asked) = link_pair().await;
    worker.links.set(Some(link));
    let h = worker.hold_drive("slot", "last-status");
    let started = Arc::new(Notify::new());
    crate::fault::inject("last-status", crate::fault::Fault::HoldUntilCancelled(started.clone()), 1);
    worker.on_job_push(pass_push("last-status", 1), Bytes::new()).await;
    tokio::time::timeout(REAL_BOUND, started.notified()).await.unwrap();
    let before = worker.status().await;
    assert_eq!(before.jobs, [JobState::Running { job: "last-status".into(), run: Some(1) }]);
    h.cancel.cancel();
    let (request, respond) = tokio::time::timeout(REAL_BOUND, asked.recv()).await.unwrap().unwrap();
    assert_eq!(request.uri().path(), Route::Report { job: "last-status".into(), run: 1 }.path());
    // Gathered before the core has answered the report.
    let after = worker.status().await;
    let mut body = request.into_body();
    let mut sent = Vec::new();
    while let Some(part) = tokio::time::timeout(REAL_BOUND, body.data()).await.unwrap() {
        sent.extend_from_slice(&part.unwrap());
    }
    let report = PassReport::decode(&sent).unwrap();
    assert_eq!(report.end, PassEnd::PassCancelled);
    assert_eq!(report.last_status, before.seq);
    assert!(after.seq > report.last_status && after.jobs.is_empty());
    answer(respond, 204);
    stop.cancel();
    let _ = std::fs::remove_dir_all(dir);
}

/// Answers to passes that did not start are bounded, and end at shutdown.
#[tokio::test]
async fn refused_passes_wait_for_their_answer_within_a_bound() {
    let (worker, _notices, stop, dir) = worker("refusals", |_| ()).await;
    // A core that answers nothing.
    let (link, _asked) = link_pair().await;
    worker.links.set(Some(link));
    for run in 0..=u32::try_from(MOST_REFUSALS).unwrap() {
        worker.not_started("gone".into(), run, PassEnd::PassNotHeld);
    }
    assert_eq!(worker.refusals.available_permits(), 0);
    stop.cancel();
    let all = u32::try_from(MOST_REFUSALS).unwrap();
    drop(tokio::time::timeout(REAL_BOUND, worker.refusals.acquire_many(all)).await.unwrap().unwrap());
    let _ = std::fs::remove_dir_all(dir);
}

/// A check-in the core did not take is sent again before the next heartbeat,
/// and not once more after it was taken.
#[tokio::test(start_paused = true)]
async fn a_check_in_that_was_not_taken_is_sent_again() {
    let (worker, _notices, stop, dir) = worker("check-in-owed", |_| ()).await;
    let (link, mut asked) = link_pair().await;
    let session = CancellationToken::new();
    let beats = tokio::spawn({
        let (worker, session) = (worker.clone(), session.clone());
        async move { worker.heartbeats(&link, &session).await }
    });
    worker.facts_changed.notify_one();
    for (path, status) in [("/v1/checkin", 503), ("/v1/checkin", 503), ("/v1/checkin", 204), ("/v1/heartbeat", 204)] {
        let (request, respond) = tokio::time::timeout(BOUND, asked.recv()).await.unwrap().unwrap();
        assert_eq!(request.uri().path(), path);
        answer(respond, status);
    }
    session.cancel();
    tokio::time::timeout(BOUND, beats).await.unwrap().unwrap();
    stop.cancel();
    let _ = std::fs::remove_dir_all(dir);
}

/// Log records that did not get through go up again, and those after them.
#[tokio::test(start_paused = true)]
async fn logs_that_did_not_get_through_are_sent_again() {
    let (worker, _notices, stop, dir) = worker("logs-again", |_| ()).await;
    let (link, mut asked) = link_pair().await;
    let session = CancellationToken::new();
    worker.log.error("test", "first");
    let logs = tokio::spawn({
        let (worker, session) = (worker.clone(), session.clone());
        async move { worker.send_logs(&link, &session).await }
    });
    for status in [503, 503, 204] {
        let (request, respond) = tokio::time::timeout(BOUND, asked.recv()).await.unwrap().unwrap();
        assert_eq!(request.uri().path(), "/v1/log");
        answer(respond, status);
    }
    worker.log.error("test", "second");
    let (_, respond) = tokio::time::timeout(BOUND, asked.recv()).await.unwrap().unwrap();
    answer(respond, 204);
    session.cancel();
    tokio::time::timeout(BOUND, logs).await.unwrap().unwrap();
    stop.cancel();
    let _ = std::fs::remove_dir_all(dir);
}

/// Stopped before its probes are over, a worker that nothing controls ends
/// well too, and does not come to its enrolment.
#[tokio::test]
async fn a_worker_stopped_while_it_probes_ends_well() {
    let (worker, _notices, stop, dir) = worker("stopped-probing", |_| ()).await;
    stop.cancel();
    tokio::time::timeout(REAL_BOUND, worker.run()).await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

/// A drive whose look blocks until it is let go.
struct Blocked {
    reached: Arc<Notify>,
    gate: Mutex<std::sync::mpsc::Receiver<()>>,
    changes: watch::Sender<u64>,
}

impl DriveBackend for Blocked {
    fn present(&self) -> bool {
        true
    }
    fn list(&self) -> Vec<Drive> {
        Vec::new()
    }
    fn state(&self, _: &str) -> Option<Drive> {
        self.reached.notify_one();
        let _ = self.gate.locked().recv();
        None
    }
    fn watch(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }
    fn open(&self, _: &str, _: u64) -> Result<Box<dyn DiscFolder>, Unread> {
        unreachable!("no disc is read")
    }
    fn target(&self, _: &str, _: u64) -> Result<DriveTarget, Unread> {
        unreachable!("no disc is read")
    }
    fn eject(&self, _: &str, _: u64) -> Result<(), EjectRefusal> {
        Err(EjectRefusal::DriveBusy)
    }
}

/// A cancel ends a pass whose look at its own disc does not come back, and
/// the look keeps the drive until it does.
#[tokio::test]
async fn a_cancel_ends_a_pass_whose_look_at_its_disc_is_blocked() {
    let (worker, _notices, stop, dir) = worker("blocked-look", |cfg| {
        cfg.timeouts.pass_stall = Duration::from_secs(3600);
        cfg.timeouts.stop_wait = Duration::from_millis(10);
    })
    .await;
    let h = worker.hold_drive("slot", "disc");
    let (reached, (open, gate)) = (Arc::new(Notify::new()), std::sync::mpsc::channel());
    let inv = Inventory::new(Arc::new(Blocked { reached: reached.clone(), gate: Mutex::new(gate), changes: watch::channel(0).0 }));
    let (source, mut why) = (on_drive("slot"), None);
    let looked = async { worker.disc_explains(&h, &inv, &source, PassEnd::PassReaderFailed, &mut why).await };
    let cancel = async {
        reached.notified().await;
        h.cancel.cancel();
    };
    let (end, ()) = tokio::time::timeout(REAL_BOUND, async { tokio::join!(looked, cancel) }).await.unwrap();
    assert_eq!(end, PassEnd::PassCancelled);
    assert!(why.is_none(), "the disc was not found to be another");
    let stuck = h.stuck.locked().take().expect("the look is held");
    open.send(()).unwrap();
    tokio::time::timeout(REAL_BOUND, stuck.ended).await.unwrap();
    stop.cancel();
    let _ = std::fs::remove_dir_all(dir);
}

/// Every way the segments of an ffmpeg that ended well may not all be sent.
#[test]
fn what_is_left_of_the_segments_is_told() {
    let dir = crate::testutil::temp("segments-left");
    let look = || all_segments_sent(&dir, "v.csv");
    assert_eq!(look(), Err(SegmentsLeft::List(std::io::ErrorKind::NotFound)));
    std::fs::write(dir.join("v.csv"), "").unwrap();
    assert_eq!(look(), Ok(()));
    std::fs::write(dir.join("v.csv"), "v0000.mkv,0,6\nv0001.mkv,6").unwrap();
    assert_eq!(look(), Err(SegmentsLeft::ListCut));
    std::fs::write(dir.join("v.csv"), "v0000.mkv,0,6\n").unwrap();
    std::fs::write(dir.join("side.mkv"), "x").unwrap();
    assert_eq!(look(), Ok(()));
    std::fs::write(dir.join("v0001.mkv"), "x").unwrap();
    assert_eq!(look(), Err(SegmentsLeft::Unsent(1)));
    let _ = std::fs::remove_dir_all(dir);
}

/// Run `script` as the pass's ffmpeg over `source`, and give its report.
#[cfg(unix)]
async fn ran(worker: &Arc<Worker>, h: &Arc<HeldJob>, run: u32, script: &str, segment_list: Option<&'static str>, source: &PassSource) -> PassReport {
    let argv = vec!["-c".to_owned(), script.to_owned()];
    let shown = argv.clone();
    let command = guard::Command { argv, shown, stdout: false, segment_list, attachments: false, written: Vec::new() };
    let identity = FfmpegIdentity { version: None, release: Some(FFMPEG_FLOOR), fork: None, source: FfmpegSource::Operator };
    let dialect = Dialect::for_build(Some(FFMPEG_FLOOR), Os::Linux).unwrap();
    let dir = worker.job_dir(&h.job).join(format!("run-{run}"));
    let mut report = unfinished(PassEnd::PassWorkerError);
    let passed = worker.spawn_pass(h, run, &command, identity, &dialect, &dir, source, &mut report);
    tokio::time::timeout(REAL_BOUND, passed).await.expect("the pass ended").unwrap();
    report
}

/// A mapped source of the worker's, checked.
#[cfg(unix)]
fn mapped_source(path: &Path) -> PassSource {
    std::fs::write(path, b"the source").unwrap();
    PassSource::Mapped(Arc::new(mapped::open(&mapped::tests::describe(path), 10, &[]).unwrap()))
}

/// An ffmpeg that exits well with video that was not sent did not finish its
/// pass. One that fails keeps its own end.
#[cfg(unix)]
#[tokio::test]
async fn a_pass_with_unsent_video_is_not_done() {
    let (worker, _notices, stop, dir) = worker("unsent", |cfg| cfg.ffmpeg = "/bin/sh".into()).await;
    let h = worker.take_source("encode", "source").await;
    let source = mapped_source(&dir.join("source.mkv"));
    let cases = [
        ("printf 'v0000.mkv,0,6' > v.csv; echo x > v0000.mkv", Some("v.csv"), PassEnd::PassWorkerError),
        (": > v.csv; echo x > v0000.mkv", Some("v.csv"), PassEnd::PassWorkerError),
        ("exit 0", Some("v.csv"), PassEnd::PassWorkerError),
        (": > v.csv", Some("v.csv"), PassEnd::PassDone),
        ("exit 0", None, PassEnd::PassDone),
        ("echo x > v0000.mkv; exit 3", Some("v.csv"), PassEnd::PassFfmpegFailed),
    ];
    for (run, (script, list, end)) in (1..).zip(cases) {
        let report = ran(&worker, &h, run, script, list, &source).await;
        assert_eq!(report.end, end, "{script}: {}", report.detail);
    }
    stop.cancel();
    let _ = std::fs::remove_dir_all(dir);
}

/// Another file that took the path of a mapped source before ffmpeg opened
/// it ends the pass as a failed mapped read, while ffmpeg runs as well as
/// after it ended by itself.
#[cfg(unix)]
#[tokio::test]
async fn another_file_at_a_mapped_sources_path_fails_the_mapped_read() {
    let (worker, _notices, stop, dir) = worker("replaced-source", |cfg| {
        cfg.ffmpeg = "/bin/sh".into();
        cfg.timeouts.pass_stall = Duration::from_secs(3600);
    })
    .await;
    for (run, script) in [(1, "exit 0"), (2, "echo x > side; exec /bin/sleep 1000")] {
        let h = worker.take_source("encode", &format!("source-{run}")).await;
        let path = dir.join(format!("source-{run}.mkv"));
        let source = mapped_source(&path);
        let other = dir.join("other.mkv");
        std::fs::write(&other, b"the source").unwrap();
        std::fs::rename(&other, &path).unwrap();
        let report = ran(&worker, &h, run, script, None, &source).await;
        assert_eq!(report.end, PassEnd::PassSourceFailed, "{script}: {}", report.detail);
        assert!(h.mapped_failed.load(Ordering::SeqCst), "later passes read over the link");
    }
    stop.cancel();
    let _ = std::fs::remove_dir_all(dir);
}

/// A local log the test can read.
#[cfg(unix)]
#[derive(Clone, Default)]
struct Written(Arc<Mutex<Vec<u8>>>);

#[cfg(unix)]
impl std::io::Write for Written {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.locked().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A scratch root its group can write to is used: the log says so once, and
/// the health names it without holding jobs back. One that is the worker's
/// alone is not spoken of.
#[cfg(unix)]
#[tokio::test]
async fn a_scratch_root_its_group_can_write_is_used_with_one_warning() {
    use std::os::unix::fs::PermissionsExt;
    for (mode, warned) in [(0o770, true), (0o1770, false), (0o700, false)] {
        let dir = crate::testutil::temp("group-scratch");
        let scratch = dir.join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::set_permissions(&scratch, std::fs::Permissions::from_mode(mode)).unwrap();
        let (written, stop) = (Written::default(), CancellationToken::new());
        let log = Logger::new(Level::Warn, Some(Box::new(written.clone())));
        let cfg = WorkerConfig::new(dir.join("state"), scratch, dir.join("missing-ffmpeg"));
        let worker = Worker::new(cfg, log.clone(), stop.clone()).await.unwrap();
        for _ in 0..2 {
            let health = worker.status().await.health;
            assert_eq!(health.iter().any(|p| p.code == ProblemCode::ScratchGroupWritable), warned, "{mode:o}");
        }
        assert!(worker.blocking_problems().await.iter().all(|p| p.code != ProblemCode::ScratchGroupWritable));
        assert!(tokio::task::spawn_blocking(move || log.flush_local(REAL_BOUND)).await.unwrap());
        let text = String::from_utf8(written.0.locked().clone()).unwrap();
        assert_eq!(text.matches("the group of the scratch folder").count(), usize::from(warned), "{mode:o}: {text}");
        stop.cancel();
        let _ = std::fs::remove_dir_all(dir);
    }
}
