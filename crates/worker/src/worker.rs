//! The worker: dials the core, keeps one connection, holds at most one job,
//! serves the job's source to its own ffmpeg over the loopback, and uploads
//! what ffmpeg writes as it is written.
//!
//! What goes where on the link:
//! - check-in (`POST /v1/checkin`): at every connect and whenever a fact in
//!   it changes (after a recheck). Static facts: versions, platform,
//!   distribution, runtime, system, ffmpeg, hardware probes, settings.
//! - heartbeat (`POST /v1/heartbeat`, every `Intervals::heartbeat`): the
//!   [`Status`] only (uptime, free memory, scratch space, spill bytes, ages
//!   of the last write test and probes, job state, health). Gathering it
//!   reads counters and asks the OS for free space and memory; it writes
//!   nothing.
//! - log batches (`POST /v1/log`): from the ring, every
//!   `Intervals::log_batch` while records wait.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use bytes::Bytes;
use scryer_transcode_command::{Dialect, LogLevel};
use scryer_transcode_link::Identity;
use scryer_transcode_link::api::{CRC_HEADER, MAX_JSON_BODY, MAX_SEGMENTS, MAX_SOURCE_BYTES, Route, Target, UNIT, UPLOAD_BLOCK, crc_header_value};
use scryer_transcode_link::checkin::{
    self, CheckIn, FFMPEG_FLOOR, Ffmpeg, HealthInputs, Heartbeat, JobState, Problem, ProblemCode, ScratchConfig, ScratchStatus, Status, WriteFailure, WriteTest,
};
use scryer_transcode_link::crc64;
use scryer_transcode_link::enrol::Enrolment;
use scryer_transcode_link::error::{ErrorKind, LinkError};
use scryer_transcode_link::handshake::{ClientHello, ClockReading, CorePin, client_handshake};
use scryer_transcode_link::log::{Level, RateGate};
use scryer_transcode_link::messages::{
    CrcAnswer, CrcQuery, JobRefusal, Notice, PassEnd, PassReport, PassSpec, PrefetchUnit, Push, PushReader, UploadFinish, encode_notice,
};
use scryer_transcode_link::version::{HelloFacts, Platform, ProtocolRange, Semver};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::sync::{Notify, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::cache::{CacheBounds, DEFAULT_SLICE_UNITS, JobCache, SPILL_ROOT, SourceRead, SpillListing, list_spill, source_size_ok, spill_key, unit_runs};
use crate::client::Link;
use crate::config::WorkerConfig;
use crate::fsx::{check_owned_dir, check_private_dir, private_dir, work_dir, write_private};
use crate::guard::{self, PassContext};
use crate::logging::Logger;
use crate::loopback::Loopback;
use crate::probe::{self, Probed};
use crate::state;
use crate::sysinfo;

/// Most bytes of ffmpeg's standard error kept for a failed pass's report.
pub const STDERR_KEEP: usize = 16 * 1024;
/// Longest ffmpeg standard-error line before it is cut.
const STDERR_LINE: usize = 4096;
/// ffmpeg standard-error bytes forwarded as records per pass; the rest is
/// counted, and the tail still goes up when the pass fails.
pub const FFMPEG_LOG_PER_PASS: u64 = 16 << 20;
/// Lines of the kept tail sent as warnings when a pass fails.
pub const FAILURE_TAIL_LINES: usize = 40;
/// How long the side uploader holds a short block before sending it, and
/// the most a received byte waits.
const SIDE_FLUSH: Duration = Duration::from_millis(500);
const SIDE_MAX_AGE: Duration = Duration::from_secs(1);
/// How often the segment list and the run folder's size are looked at.
const SEGMENT_POLL: Duration = Duration::from_millis(250);
/// Largest answer to a request that carries no data back.
const SMALL_ANSWER: usize = 4096;
/// Notices waiting for the control stream.
const NOTICE_QUEUE: usize = 16;
/// Largest CRC answer: 16 MiB of JSON covers far more units than any source.
const MAX_CRC_ANSWER: usize = MAX_JSON_BODY;

struct Facts {
    system: checkin::System,
    runtime: checkin::Runtime,
    probed: Probed,
    probed_at: Instant,
    write_failure: Option<WriteFailure>,
    write_at: Instant,
}

/// The one job this worker holds.
struct HeldJob {
    job: String,
    cache: Arc<JobCache>,
    cancel: CancellationToken,
    run: Mutex<Option<u32>>,
}

pub struct Worker {
    cfg: WorkerConfig,
    log: Logger,
    loopback: Arc<Loopback>,
    started: Instant,
    facts: Mutex<Facts>,
    rev: AtomicU64,
    clock: Mutex<Option<ClockReading>>,
    /// Job caches by job id; they outlive a connection (spill included).
    caches: Mutex<HashMap<String, Arc<JobCache>>>,
    held: Mutex<Option<Arc<HeldJob>>>,
    /// True while a job is held: rechecks wait for false.
    busy: watch::Sender<bool>,
    recheck_now: Notify,
    /// A recheck changed the check-in: the session sends it again.
    facts_changed: Notify,
    /// Framed notices for the control stream's request body, while a
    /// session is up.
    notices: Mutex<Option<mpsc::Sender<Bytes>>>,
    shutdown: CancellationToken,
    _scratch_lock: std::fs::File,
}

fn rel_dir(scratch: &Path, job: &str) -> PathBuf {
    scratch.join("jobs").join(spill_key(job))
}

/// Remove the run folders `jobs/<key>` of jobs not in `keep` (keys of
/// [`spill_key`]). Only inside a `jobs` folder that is a real folder of
/// this user, and only entries that are themselves real folders of this
/// user named exactly like a key (12 lowercase hex digits); links are never
/// followed or removed. Returns how many were removed.
fn remove_unlisted_job_dirs(jobs: &Path, keep: &HashSet<String>) -> usize {
    if check_owned_dir(jobs).is_err() {
        return 0;
    }
    let mut n = 0;
    for e in std::fs::read_dir(jobs).into_iter().flatten().flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else { continue };
        let is_key = name.len() == 12 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if !is_key || keep.contains(name) || check_owned_dir(&e.path()).is_err() {
            continue;
        }
        if std::fs::remove_dir_all(e.path()).is_ok() {
            n += 1;
        }
    }
    n
}

impl Worker {
    /// Lock the scratch, run the write test and the probes. Nothing is sent.
    /// The worker works in its own folder inside the operator's scratch
    /// root ([`work_dir`]); `cfg.scratch` is that folder from here on.
    pub async fn new(mut cfg: WorkerConfig, log: Logger, shutdown: CancellationToken) -> anyhow::Result<Arc<Self>> {
        let root = cfg.scratch.clone();
        cfg.scratch = tokio::task::spawn_blocking(move || work_dir(&root)).await?.context("scratch folder")?;
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(cfg.scratch.join(".lock"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => bail!("the scratch folder is in use by another worker process"),
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        // Both spellings of the folder: the absolute path as configured, and
        // the canonical one (links resolved; `\\?\` form on Windows) that
        // the OS reports in some errors. ffmpeg itself is only given names
        // relative to its run folder.
        if let Ok(abs) = std::path::absolute(&cfg.scratch) {
            log.set_scratch_root(&abs.to_string_lossy());
        }
        if let Ok(canon) = std::fs::canonicalize(&cfg.scratch) {
            let c = canon.to_string_lossy().into_owned();
            if let Some(plain) = c.strip_prefix(r"\\?\") {
                log.add_scratch_root(plain);
            }
            log.add_scratch_root(&c);
        }
        // Run folders of a previous process of this worker; this process
        // holds the lock, so nothing uses them. Spill is kept for a job the
        // core gives back.
        // Only real folders of this user; links are never followed.
        let jobs = cfg.scratch.join("jobs");
        if let Ok(rd) = check_owned_dir(&jobs).and_then(|()| std::fs::read_dir(&jobs)) {
            for job in rd.flatten() {
                if check_owned_dir(&job.path()).is_err() {
                    continue;
                }
                for e in std::fs::read_dir(job.path()).into_iter().flatten().flatten() {
                    if e.file_name().to_string_lossy().starts_with("run-") && e.file_type().is_ok_and(|t| t.is_dir()) {
                        let _ = std::fs::remove_dir_all(e.path());
                    }
                }
            }
        }
        let loopback = Loopback::start(shutdown.clone(), log.clone()).await?;
        let now = Instant::now();
        let facts = Facts {
            system: sysinfo::system(),
            runtime: sysinfo::runtime(cfg.launcher_image),
            probed: Probed::default(),
            probed_at: now,
            write_failure: None,
            write_at: now,
        };
        let me = Arc::new(Self {
            cfg,
            log,
            loopback,
            started: now,
            facts: Mutex::new(facts),
            rev: AtomicU64::new(1),
            clock: Mutex::new(None),
            caches: Mutex::new(HashMap::new()),
            held: Mutex::new(None),
            busy: watch::channel(false).0,
            recheck_now: Notify::new(),
            facts_changed: Notify::new(),
            notices: Mutex::new(None),
            shutdown,
            _scratch_lock: lock,
        });
        me.recheck().await;
        Ok(me)
    }

    pub fn logger(&self) -> &Logger {
        &self.log
    }

    /// The scratch write test and the hardware probes. Bumps the check-in
    /// revision when a fact in it changed.
    pub async fn recheck(&self) {
        let scratch = self.cfg.scratch.clone();
        let write = tokio::task::spawn_blocking(move || sysinfo::write_test(&scratch))
            .await
            .unwrap_or(Err(WriteFailure { stage: checkin::WriteStage::Unknown, io: checkin::IoKind::Unknown }));
        let probed = probe::probe_all(&self.cfg.ffmpeg, self.cfg.ffmpeg_source, &self.cfg.scratch.join("probe")).await;
        let system = sysinfo::system();
        let now = Instant::now();
        let mut f = self.facts.lock().unwrap();
        let changed = f.probed.ffmpeg != probed.ffmpeg || f.probed.hardware != probed.hardware || f.system != system;
        f.write_failure = write.err();
        f.write_at = now;
        f.probed = probed;
        f.probed_at = now;
        f.system = system;
        drop(f);
        if let Err(w) = write {
            self.log.with(
                Level::Error,
                "worker::scratch",
                "the scratch write test failed",
                vec![("stage".into(), format!("{:?}", w.stage)), ("io".into(), format!("{:?}", w.io))],
            );
        }
        if changed {
            self.rev.fetch_add(1, Ordering::SeqCst);
            self.facts_changed.notify_one();
        }
    }

    fn health_inputs(&self, free: Option<u64>) -> HealthInputs {
        let f = self.facts.lock().unwrap();
        HealthInputs {
            ffmpeg_found: f.probed.ffmpeg.as_ref().is_some_and(|x| x.found),
            ffmpeg_release: f.probed.ffmpeg.as_ref().and_then(|x| x.release),
            software_encoders: f.probed.software_video,
            hardware_encoders: f.probed.hardware_video,
            hardware_only: self.cfg.hardware_only,
            write_failure: f.write_failure,
            free_bytes: free,
            floor_bytes: self.cfg.scratch_floor_bytes,
            clock: *self.clock.lock().unwrap(),
            source_guard_failed: !self.loopback.guard_ok(),
        }
    }

    /// The changing facts. Reads counters and asks the OS (the volume and
    /// memory calls run off the async runtime: a scratch on a network share
    /// can stall); writes nothing.
    pub async fn status(&self) -> Status {
        let scratch = self.cfg.scratch.clone();
        let (space, memory) = tokio::task::spawn_blocking(move || (sysinfo::disk_space(&scratch), sysinfo::memory_available())).await.unwrap_or((None, None));
        let free = space.map(|s| s.1);
        let health = checkin::assess(&self.health_inputs(free));
        let f = self.facts.lock().unwrap();
        let write_test = Some(WriteTest { age_s: f.write_at.elapsed().as_secs(), failure: f.write_failure });
        let probes_age_s = Some(f.probed_at.elapsed().as_secs());
        drop(f);
        let spill_bytes = self.caches.lock().unwrap().values().map(|c| c.spill_bytes()).sum();
        let job = match self.held.lock().unwrap().as_ref() {
            None => JobState::Idle,
            Some(h) => JobState::Running { job: h.job.clone(), run: *h.run.lock().unwrap() },
        };
        Status {
            checkin_rev: self.rev.load(Ordering::SeqCst),
            uptime_s: self.started.elapsed().as_secs(),
            memory_available_bytes: memory,
            scratch: ScratchStatus {
                total_bytes: space.map(|s| s.0),
                free_bytes: free,
                below_floor: free.is_some_and(|f| f < self.cfg.scratch_floor_bytes),
                spill_bytes,
                write_test,
            },
            probes_age_s,
            job,
            health: health.into_iter().take(checkin::MAX_PROBLEMS).collect(),
        }
    }

    pub async fn checkin(&self) -> CheckIn {
        let status = self.status().await;
        let f = self.facts.lock().unwrap();
        let mut c = CheckIn {
            rev: status.checkin_rev,
            worker_name: self.cfg.name.clone(),
            worker_version: Semver::this_build(),
            protocol: ProtocolRange::OURS,
            distribution: self.cfg.distribution,
            runtime: f.runtime,
            system: f.system.clone(),
            ffmpeg: f.probed.ffmpeg.clone().unwrap_or(Ffmpeg { found: false, version: None, release: None, source: self.cfg.ffmpeg_source, encoders: vec![] }),
            hardware: f.probed.hardware.clone(),
            hardware_only: self.cfg.hardware_only,
            cache_ram_cap_bytes: self.cfg.cache_units as u64 * UNIT,
            scratch: ScratchConfig { label: self.cfg.scratch_label.clone(), floor_bytes: self.cfg.scratch_floor_bytes },
            status,
        };
        c.scrub();
        c
    }

    /// Problems that stop this worker from taking a pass.
    async fn blocking_problems(&self) -> Vec<Problem> {
        self.status().await.health.into_iter().filter(|p| p.code.blocks_jobs()).collect()
    }

    /// Enrol if needed, then keep one connection to the core, redialling
    /// with backoff. Returns on shutdown, or with an error when the core
    /// made a decision redialling will not change.
    pub async fn run(self: Arc<Self>) -> anyhow::Result<()> {
        let rechecks = self.clone();
        tokio::spawn(async move { rechecks.recheck_loop().await });
        let saved = state::load(&self.cfg.state).context("state folder")?;
        // The key is on disk before the first dial: a Welcome lost after the
        // core burned the token is retried with the same key.
        let (id, mut core, saved_mac) = match saved {
            Some(s) => (s.id, s.core, s.enrol_mac),
            None => {
                let id = Identity::generate();
                state::save_key(&self.cfg.state, &id).context("state folder")?;
                (id, None, None)
            }
        };
        // A fixed start command can name the enrolment file on every start:
        // the string this worker enrolled with is recognised by its keyed
        // hash and ignored, and a different one is a new enrolment. A new
        // string replaces the saved enrolment only by enrolling: until it
        // does, the worker dials with it alone, and a refusal stops the
        // worker with the saved enrolment left as it was.
        let given = self.cfg.enrol.as_ref().map(|s| (s, state::enrol_mac(&id, s)));
        let mut pending = match (&core, given) {
            (None, None) => bail!("not enrolled: give the enrolment string from the core"),
            (Some(_), None) => None,
            (Some(_), Some((_, mac))) if saved_mac.as_deref().is_none_or(|m| scryer_transcode_link::crypto::secret_eq(m.as_bytes(), mac.as_bytes())) => {
                self.log.info("worker::link", "already enrolled with this enrolment string: it is ignored");
                None
            }
            (_, Some((s, mac))) => {
                if core.is_some() {
                    self.log.info("worker::link", "a new enrolment string was given: enrolling again");
                }
                Some((Enrolment::parse(s).ok_or_else(|| anyhow!("malformed enrolment string"))?, mac))
            }
        };
        if let Some((e, _)) = &pending {
            self.log.add_secret(&e.token);
        }
        let mut backoff = self.cfg.intervals.backoff_min;
        let mut attempt = 0u64;
        loop {
            if self.shutdown.is_cancelled() {
                return Ok(());
            }
            attempt += 1;
            let r = match (&pending, &core) {
                (Some((e, mac)), _) => {
                    let addr = self.cfg.core.clone().unwrap_or_else(|| e.address.clone());
                    self.dial(&addr, &id, &CorePin::Fingerprint(e.fingerprint.clone()), Some((&e.token, mac))).await
                }
                (None, Some((public, addr))) => {
                    let addr = self.cfg.core.clone().unwrap_or_else(|| addr.clone());
                    self.dial(&addr, &id, &CorePin::Key(public.clone()), None).await
                }
                (None, None) => unreachable!("checked above"),
            };
            if let Some((_, mac)) = &pending
                && let Some(s) = state::load(&self.cfg.state).context("state folder")?
                && s.core.is_some()
                && s.enrolled_with(mac)
            {
                core = s.core;
                if let Some((e, _)) = pending.take() {
                    self.log.forget_secret(&e.token);
                }
            }
            if self.shutdown.is_cancelled() {
                return Ok(());
            }
            let mut wait = backoff;
            match r {
                Ok(true) => {
                    backoff = self.cfg.intervals.backoff_min;
                    attempt = 0;
                    wait = backoff;
                    self.log.warn("worker::link", "the link to the core closed; redialling");
                }
                Ok(false) => {}
                Err(e) => {
                    let le = e.downcast_ref::<LinkError>().cloned();
                    let fields =
                        vec![("attempt".into(), attempt.to_string()), ("code".into(), le.as_ref().map_or(ErrorKind::Io.code(), LinkError::code).into())];
                    match le {
                        Some(le) if le.is_final() => {
                            self.log.with(Level::Error, "worker::link", format!("the core refused this worker: {}", le.detail()), fields);
                            return Err(e);
                        }
                        Some(le) if matches!(le.kind(), ErrorKind::ProtocolTooOld | ErrorKind::ProtocolTooNew) => {
                            wait = self.cfg.intervals.refused_retry;
                            self.log.with(
                                Level::Error,
                                "worker::link",
                                format!("the core does not speak this worker's link protocol: {}", le.detail()),
                                fields,
                            );
                        }
                        _ => self.log.with(Level::Warn, "worker::link", format!("link down: {e:#}"), fields),
                    }
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = self.shutdown.cancelled() => return Ok(()),
            }
            backoff = (backoff * 2).min(self.cfg.intervals.backoff_max);
        }
    }

    /// Rechecks at the slow interval and on demand, only while no job is held.
    async fn recheck_loop(&self) {
        let mut busy = self.busy.subscribe();
        loop {
            tokio::select! {
                _ = tokio::time::sleep(self.cfg.intervals.recheck) => {}
                _ = self.recheck_now.notified() => {}
                _ = self.shutdown.cancelled() => return,
            }
            tokio::select! {
                _ = busy.wait_for(|b| !*b) => {}
                _ = self.shutdown.cancelled() => return,
            }
            self.recheck().await;
        }
    }

    /// One connection. `Ok(true)` when a session ran and ended.
    async fn dial(self: &Arc<Self>, addr: &str, id: &Identity, pin: &CorePin, enrol: Option<(&str, &str)>) -> anyhow::Result<bool> {
        let t = &self.cfg.timeouts;
        let tcp = tokio::time::timeout(t.connect, TcpStream::connect(addr)).await.map_err(|_| LinkError::new(ErrorKind::Timeout, "connect"))??;
        let _ = tcp.set_nodelay(true);
        let facts = HelloFacts { worker_version: Semver::this_build(), platform: Platform::this_build(), distribution: self.cfg.distribution };
        let name = self.cfg.name.as_deref().unwrap_or("");
        let link = client_handshake(tcp, id, pin, ClientHello { token: enrol.map(|e| e.0), name, facts: &facts }, t.handshake).await?;
        *self.clock.lock().unwrap() = Some(link.clock);
        if let Some((_, mac)) = enrol {
            state::save_core(&self.cfg.state, &link.core_public, addr, mac).context("state folder")?;
            self.log.info("worker::link", format!("enrolled as worker {}", link.worker_id));
        } else {
            self.log.info("worker::link", format!("connected as worker {} (link protocol {})", link.worker_id, link.protocol));
        }
        // No server push, small header blocks: what the core can make this
        // side hold is its flow-control windows and one push frame.
        let (send, mut conn) = scryer_transcode_link::accept::h2_client_builder().handshake::<_, Bytes>(link.stream).await?;
        let session = self.shutdown.child_token();
        let mut pp = conn.ping_pong().expect("ping_pong taken once");
        let s = session.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = conn => {}
                _ = s.cancelled() => {}
            }
            s.cancel();
        });
        let s = session.clone();
        let (every, limit) = (t.ping_every, t.ping_timeout);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(every) => {}
                    _ = s.cancelled() => return,
                }
                if !matches!(tokio::time::timeout(limit, pp.ping(h2::Ping::opaque())).await, Ok(Ok(_))) {
                    s.cancel();
                    return;
                }
            }
        });
        let link = Link::new(send);
        let r = self.session(&link, &session).await;
        session.cancel();
        r.map(|()| true)
    }

    async fn send_checkin(&self, link: &Link) -> anyhow::Result<()> {
        let body = self.checkin().await.encode()?;
        let a = tokio::time::timeout(self.cfg.timeouts.request, link.post(&Route::CheckIn, body)).await.map_err(|_| anyhow!("check-in timed out"))??;
        if a.status != 204 {
            bail!("check-in refused: {} {}", a.status, a.reason.unwrap_or_default());
        }
        Ok(())
    }

    async fn session(self: &Arc<Self>, link: &Link, session: &CancellationToken) -> anyhow::Result<()> {
        self.send_checkin(link).await?;
        let me = self.clone();
        let (l, s) = (link.clone(), session.clone());
        tokio::spawn(async move { me.heartbeats(&l, &s).await });
        let me = self.clone();
        let (l, s) = (link.clone(), session.clone());
        tokio::spawn(async move { me.send_logs(&l, &s).await });

        let mut send = link.sender().ready().await?;
        let req = http::Request::builder().method("POST").uri(format!("https://core{}", Route::Control.path())).body(())?;
        let (resp, mut tx) = send.send_request(req, false)?;
        let resp = resp.await?;
        if resp.status() != 200 {
            bail!("control stream refused: {}", resp.status());
        }
        // Notices go up the same stream. The queue is small and senders
        // never wait on it: a notice that does not fit is dropped, and the
        // log line beside it still says what happened.
        let (ntx, mut nrx) = mpsc::channel::<Bytes>(NOTICE_QUEUE);
        *self.notices.lock().unwrap() = Some(ntx);
        let s = session.clone();
        tokio::spawn(async move {
            loop {
                let frame = tokio::select! {
                    f = nrx.recv() => f,
                    _ = s.cancelled() => None,
                };
                let Some(frame) = frame else { return };
                if scryer_transcode_link::body::send_all(&mut tx, frame, false).await.is_err() {
                    return;
                }
            }
        });
        let mut body = resp.into_body();
        let mut reader = PushReader::default();
        loop {
            let chunk = tokio::select! {
                c = body.data() => c,
                _ = session.cancelled() => None,
            };
            let Some(chunk) = chunk else { break };
            let chunk = chunk?;
            let _ = body.flow_control().release_capacity(chunk.len());
            reader.feed(&chunk);
            while let Some((push, att)) = reader.next_push()? {
                self.on_push(link, session, push, att).await;
            }
        }
        *self.notices.lock().unwrap() = None;
        // The job's pass dies with the connection; its cache (and spill)
        // stays for the core to give back.
        if let Some(h) = self.held.lock().unwrap().take() {
            h.cancel.cancel();
        }
        let _ = self.busy.send(false);
        if self.shutdown.is_cancelled() { Ok(()) } else { Err(anyhow!("control stream ended")) }
    }

    async fn heartbeats(&self, link: &Link, session: &CancellationToken) {
        let mut seq = 0u64;
        let mut tick = tokio::time::interval(self.cfg.intervals.heartbeat);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        loop {
            let resend = tokio::select! {
                _ = tick.tick() => false,
                _ = self.facts_changed.notified() => true,
                _ = session.cancelled() => return,
            };
            let r = if resend {
                self.send_checkin(link).await
            } else {
                seq += 1;
                let hb = Heartbeat { seq, status: self.status().await };
                match hb.encode() {
                    Ok(b) => match tokio::time::timeout(self.cfg.timeouts.request, link.post(&Route::Heartbeat, b)).await {
                        Ok(Ok(a)) if a.status == 204 => Ok(()),
                        Ok(Ok(a)) => Err(anyhow!("heartbeat refused: {} {}", a.status, a.reason.unwrap_or_default())),
                        Ok(Err(e)) => Err(e),
                        Err(_) => Err(anyhow!("heartbeat timed out")),
                    },
                    Err(e) => Err(e.into()),
                }
            };
            if let Err(e) = r {
                self.log.warn("worker::link", format!("{e:#}"));
            }
        }
    }

    /// Batches from the ring. Never waits on a job: records the gate does
    /// not admit, or the core refuses, are dropped and counted.
    async fn send_logs(&self, link: &Link, session: &CancellationToken) {
        let mut gate = RateGate::default();
        loop {
            if self.log.pending() == 0 {
                tokio::select! {
                    _ = self.log.ready() => {}
                    _ = session.cancelled() => return,
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(self.cfg.intervals.log_batch) => {}
                _ = session.cancelled() => return,
            }
            loop {
                let batch = self.log.peek_batch();
                if batch.records.is_empty() {
                    break;
                }
                if gate.admit(Instant::now(), batch.records.len()).is_err() {
                    self.log.shed(&batch);
                    break;
                }
                let body = match batch.encode() {
                    Ok(b) => b,
                    Err(_) => {
                        self.log.shed(&batch);
                        continue;
                    }
                };
                match tokio::time::timeout(self.cfg.timeouts.request, link.post(&Route::Log, body)).await {
                    Ok(Ok(a)) if a.status == 204 => self.log.sent(&batch),
                    // Refused for a bound: these records will not go.
                    Ok(Ok(a)) if (400..500).contains(&a.status) => self.log.shed(&batch),
                    // The link is in trouble; the ring keeps them.
                    _ => return,
                }
            }
        }
    }

    /// Tell the core at once that a pass did not run, rather than leaving it
    /// to wait for the pass's timeout.
    fn not_held(self: &Arc<Self>, link: &Link, job: String, run: u32) {
        let report = PassReport {
            end: PassEnd::PassNotHeld,
            detail: String::new(),
            exit_code: None,
            wall_ms: 0,
            peak_scratch_bytes: 0,
            cache: Default::default(),
            problems: vec![],
            guard: None,
        };
        let link = link.clone();
        tokio::spawn(async move {
            let _ = link.post_json(&Route::Report { job, run }, &report, SMALL_ANSWER).await;
        });
    }

    /// Queue a notice for the control stream. Never waits.
    fn notify(&self, n: Notice) {
        let frame = match encode_notice(&n) {
            Ok(f) => f,
            Err(e) => return self.log.warn("worker::link", format!("notice not sent: {e}")),
        };
        let sent = self.notices.lock().unwrap().as_ref().is_some_and(|q| q.try_send(frame).is_ok());
        if !sent {
            self.log.warn("worker::link", "notice not sent: the control stream is down or its queue is full");
        }
    }

    fn job_dir(&self, job: &str) -> PathBuf {
        rel_dir(&self.cfg.scratch, job)
    }

    fn spill_dir(&self, job: &str) -> PathBuf {
        self.cfg.scratch.join(SPILL_ROOT).join(spill_key(job))
    }

    async fn on_push(self: &Arc<Self>, link: &Link, session: &CancellationToken, push: Push, att: Bytes) {
        match push {
            Push::Job { job, handle, size, prefetch, slice_units } => self.take_job(link, session, job, handle, size, &prefetch, slice_units, &att).await,
            Push::Pass { job, run, spec, keep_from } => {
                let held = self.held.lock().unwrap().clone();
                let Some(h) = held.filter(|h| h.job == job) else {
                    self.log.job(Level::Warn, "worker::job", &job, Some(run), "a pass for a job this worker does not hold");
                    return self.not_held(link, job, run);
                };
                if h.run.lock().unwrap().is_some() {
                    self.log.job(Level::Warn, "worker::job", &job, Some(run), "a pass while another pass of the job runs");
                    return self.not_held(link, job, run);
                }
                *h.run.lock().unwrap() = Some(run);
                h.cache.set_hold_byte(keep_from);
                let me = self.clone();
                let link = link.clone();
                tokio::spawn(async move { me.pass(&link, &h, run, &spec).await });
            }
            Push::Cancel { job } => {
                let gone = {
                    let mut held = self.held.lock().unwrap();
                    if held.as_ref().is_some_and(|h| h.job == job) { held.take() } else { None }
                };
                if let Some(h) = gone {
                    h.cancel.cancel();
                    let _ = self.busy.send(false);
                }
                if let Some(c) = self.caches.lock().unwrap().remove(&job) {
                    c.close(false);
                }
                let _ = tokio::fs::remove_dir_all(self.spill_dir(&job)).await;
                let _ = tokio::fs::remove_dir_all(self.job_dir(&job)).await;
                self.log.job(Level::Info, "worker::job", &job, None, "cancelled by the core");
            }
            Push::Retain { jobs } => self.retain(jobs).await,
            Push::Recheck => self.recheck_now.notify_one(),
            Push::LogLevel { level } => self.log.set_core_level(level),
            Push::Unknown => self.log.debug("worker::link", "a push this build does not know; ignored"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn take_job(
        self: &Arc<Self>,
        link: &Link,
        session: &CancellationToken,
        job: String,
        handle: String,
        size: u64,
        prefetch: &[PrefetchUnit],
        slice_units: Option<u32>,
        att: &Bytes,
    ) {
        let other = self.held.lock().unwrap().as_ref().filter(|h| h.job != job).map(|h| h.job.clone());
        if let Some(held) = other {
            self.log.job(Level::Warn, "worker::job", &job, None, format!("job refused: this worker holds {held} (one job per worker)"));
            return self.notify(Notice::JobRefused { job, reason: JobRefusal::WorkerHoldsAnother, held: Some(held) });
        }
        if !source_size_ok(size) {
            self.log.job(Level::Warn, "worker::job", &job, None, format!("source size {size} is outside 1..={MAX_SOURCE_BYTES} bytes; job refused"));
            return self.notify(Notice::JobRefused { job, reason: JobRefusal::SourceSizeOutOfRange, held: None });
        }
        let bounds = CacheBounds {
            cap_units: self.cfg.cache_units,
            slice_units: slice_units.map_or(DEFAULT_SLICE_UNITS, u64::from).max(1),
            data_wait: self.cfg.timeouts.data_wait,
        };
        let source: Arc<dyn SourceRead> = Arc::new(link.clone());
        let live = self.caches.lock().unwrap().get(&job).cloned();
        let cache = match live {
            Some(c) if c.handle() == handle && c.size() == size && !c.is_closed() => {
                c.take_over(source);
                c
            }
            other => {
                if let Some(old) = other {
                    old.close(false);
                }
                let c = JobCache::new(&job, &handle, size, bounds, self.spill_dir(&job), source, self.log.clone());
                let pre: HashSet<u64> = prefetch.iter().map(|p| p.index).collect();
                self.adopt_spill(link, &job, &c, &pre).await;
                c
            }
        };
        self.caches.lock().unwrap().insert(job.clone(), cache.clone());
        let kept = cache.add_prefetch(prefetch, att);
        cache.persist_pinned();
        self.log.job(
            Level::Info,
            "worker::job",
            &job,
            None,
            format!("{size} bytes; pre-fetch {kept}/{} units; RAM cap {} units", prefetch.len(), self.cfg.cache_units),
        );
        let held = Arc::new(HeldJob { job: job.clone(), cache, cancel: session.child_token(), run: Mutex::new(None) });
        if let Some(old) = self.held.lock().unwrap().replace(held) {
            old.cancel.cancel();
        }
        let _ = self.busy.send(true);
    }

    async fn retain(&self, listed: Vec<String>) {
        let listed: HashSet<String> = listed.into_iter().collect();
        let gone: Vec<Arc<JobCache>> = {
            let mut caches = self.caches.lock().unwrap();
            let ids: Vec<String> = caches.keys().filter(|k| !listed.contains(*k)).cloned().collect();
            ids.iter().filter_map(|k| caches.remove(k)).collect()
        };
        for c in gone {
            c.close(false);
        }
        let listed_keys: HashSet<String> = listed.iter().map(|j| spill_key(j)).collect();
        let root = self.cfg.scratch.join(SPILL_ROOT);
        let removed = tokio::task::spawn_blocking(move || {
            let mut n = 0;
            // Only a spill root that is ours, and only real folders in it.
            if check_private_dir(&root).is_err() {
                return 0;
            }
            for e in std::fs::read_dir(&root).into_iter().flatten().flatten() {
                if !e.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                let id = std::fs::read_to_string(e.path().join("id")).ok();
                if id.is_none_or(|id| !listed.contains(&id)) && std::fs::remove_dir_all(e.path()).is_ok() {
                    n += 1;
                }
            }
            n
        })
        .await
        .unwrap_or(0);
        let mut keep: HashSet<String> = listed_keys;
        if let Some(h) = self.held.lock().unwrap().as_ref() {
            keep.insert(spill_key(&h.job));
        }
        let jobs = self.cfg.scratch.join("jobs");
        let runs = tokio::task::spawn_blocking(move || remove_unlisted_job_dirs(&jobs, &keep)).await.unwrap_or(0);
        if runs > 0 {
            self.log.info("worker::cache", format!("removed {runs} run folder(s) of jobs the core no longer lists"));
        }
        if removed > 0 {
            self.log.info("worker::cache", format!("removed {removed} spill folder(s) of jobs the core no longer lists"));
        }
    }

    /// A new cache for `job`: reuse what its spill folder holds when the
    /// folder is bound to this job and the core vouches for the units with
    /// the CRCs it served; anything else is deleted.
    async fn adopt_spill(&self, link: &Link, job: &str, cache: &Arc<JobCache>, prefetch: &HashSet<u64>) {
        let dir = cache.spill_dir().to_path_buf();
        let (d, j, n) = (dir.clone(), job.to_string(), cache.units());
        let listing = tokio::task::spawn_blocking(move || list_spill(&d, &j, n)).await.unwrap_or(SpillListing::Refused);
        if listing == SpillListing::Refused {
            self.log.job(
                Level::Warn,
                "worker::cache",
                job,
                None,
                "the spill folder is not private to this worker; it is left alone and units beyond the RAM cap are dropped",
            );
            return;
        }
        if let SpillListing::Units(units) = listing {
            let answer = if units.is_empty() {
                None
            } else {
                let query = serde_json::to_vec(&CrcQuery { runs: unit_runs(&units) }).unwrap_or_default();
                let qlen = query.len();
                match link.call(&Route::Crcs { handle: cache.handle().to_string() }, &[], Bytes::from(query), MAX_CRC_ANSWER).await {
                    Ok(a) if a.status == 200 && a.crc == Some(crc64(&a.body)) => {
                        cache.crc_exchange_bytes.store((qlen + a.body.len()) as u64, Ordering::Relaxed);
                        serde_json::from_slice::<CrcAnswer>(&a.body).ok().filter(|a| !a.known || a.crcs.len() == units.len())
                    }
                    Ok(a) => {
                        self.log.job(Level::Warn, "worker::cache", job, None, format!("CRC query refused: {} {}", a.status, a.reason.unwrap_or_default()));
                        None
                    }
                    Err(e) => {
                        self.log.job(Level::Warn, "worker::cache", job, None, format!("CRC query failed: {e:#}"));
                        None
                    }
                }
            };
            match answer {
                Some(a) if a.known => {
                    cache.adopt_spill(&units, &a.crcs, prefetch).await;
                    self.log.job(
                        Level::Info,
                        "worker::cache",
                        job,
                        None,
                        format!("spill kept from a previous process: {} of {} units vouched for", cache.kept_units.load(Ordering::Relaxed), units.len()),
                    );
                }
                _ => {
                    if !units.is_empty() {
                        self.log.job(Level::Info, "worker::cache", job, None, format!("no CRCs for {} spilled units; spill discarded", units.len()));
                    }
                    let d = dir.clone();
                    let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(d)).await;
                }
            }
        }
        let j = job.to_string();
        let r = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            private_dir(dir.parent().unwrap_or(&dir))?;
            private_dir(&dir)?;
            write_private(&dir.join("id"), j.as_bytes())
        })
        .await;
        if !matches!(r, Ok(Ok(()))) {
            self.log.job(Level::Warn, "worker::cache", job, None, "could not prepare the spill folder; units beyond the RAM cap are dropped");
        }
    }

    /// Run one pass and report it. A pass the core accepted as done ends
    /// the job on this worker.
    async fn pass(&self, link: &Link, h: &Arc<HeldJob>, run: u32, spec: &PassSpec) {
        let jd = self.job_dir(&h.job);
        let dir = jd.join(format!("run-{run}"));
        let started = Instant::now();
        let mut report = PassReport {
            end: PassEnd::PassWorkerError,
            detail: String::new(),
            exit_code: None,
            wall_ms: 0,
            peak_scratch_bytes: 0,
            cache: Default::default(),
            problems: vec![],
            guard: None,
        };
        self.run_pass(link, h, run, spec, &dir, &mut report).await;
        let _ = tokio::fs::remove_dir_all(&dir).await;
        report.wall_ms = started.elapsed().as_millis() as u64;
        report.cache = h.cache.facts();
        // Redact first (a secret cut in half would no longer match), then
        // make the text fit the report's bounds.
        report.detail = self.log.clean(&report.detail);
        report.scrub();
        *h.run.lock().unwrap() = None;
        if h.cancel.is_cancelled() {
            return;
        }
        let done = report.end == PassEnd::PassDone;
        let fields = vec![
            ("end".into(), format!("{:?}", report.end)),
            ("wall_ms".into(), report.wall_ms.to_string()),
            ("read_bytes".into(), report.cache.read_bytes.to_string()),
        ];
        let level = if done { Level::Info } else { Level::Warn };
        self.log.record(scryer_transcode_link::log::Record {
            time_ms: crate::logging::now_ms(),
            level,
            source: Default::default(),
            target: "worker::pass".into(),
            message: if done { "pass done".into() } else { format!("pass ended: {}", report.detail.lines().last().unwrap_or("")) },
            job: Some(h.job.clone()),
            run: Some(run),
            fields,
        });
        let accepted = match report.encode() {
            Ok(body) => matches!(link.post(&Route::Report { job: h.job.clone(), run }, body).await, Ok(ref a) if a.status == 204),
            Err(e) => {
                self.log.job(Level::Error, "worker::pass", &h.job, Some(run), format!("report not sendable: {}", e.code()));
                false
            }
        };
        if done && accepted {
            self.forget(h);
            let _ = tokio::fs::remove_dir_all(&jd).await;
        }
    }

    /// Drop a job the worker is done with (only if it is still this job).
    fn forget(&self, h: &Arc<HeldJob>) {
        {
            let mut held = self.held.lock().unwrap();
            if held.as_ref().is_some_and(|x| Arc::ptr_eq(x, h)) {
                held.take();
                let _ = self.busy.send(false);
            }
        }
        h.cancel.cancel();
        let mut caches = self.caches.lock().unwrap();
        if caches.get(&h.job).is_some_and(|c| Arc::ptr_eq(c, &h.cache)) {
            caches.remove(&h.job);
        }
        drop(caches);
        h.cache.close(true);
    }

    async fn run_pass(&self, link: &Link, h: &Arc<HeldJob>, run: u32, spec: &PassSpec, dir: &Path, report: &mut PassReport) {
        let problems = self.blocking_problems().await;
        if !problems.is_empty() {
            if let Some(p) = problems.iter().find(|p| p.code == ProblemCode::FfmpegTooOld) {
                let found = p.ffmpeg_release.map_or_else(|| "an unknown release".to_string(), |r| format!("ffmpeg {r}"));
                self.log.job(
                    Level::Error,
                    "worker::pass",
                    &h.job,
                    Some(run),
                    format!("pass refused: this worker needs ffmpeg {FFMPEG_FLOOR} or later and found {found}"),
                );
            }
            report.end = PassEnd::PassRefused;
            report.detail = format!("health: {}", problems.iter().map(|p| p.code.code().to_string()).collect::<Vec<_>>().join(", "));
            report.problems = problems;
            return;
        }
        let route = self.loopback.register(h.cache.clone());
        let url = route.url();
        let (devices, release) = {
            let f = self.facts.lock().unwrap();
            (f.probed.proven.clone(), f.probed.ffmpeg.as_ref().and_then(|x| x.release))
        };
        let resolved = match Dialect::for_build(release, Platform::this_build().os)
            .and_then(|d| guard::resolve_pass(spec, &d, &PassContext { link_url: &url, devices: &devices }, self.cfg.hardware_only).map(|c| (c, d)))
        {
            Ok(r) => r,
            Err(r) => {
                report.end = PassEnd::PassRefused;
                report.guard = Some(r.code.into());
                report.detail = r.detail;
                return;
            }
        };
        // The route id is not a credential (the loopback serves only this
        // pass's ffmpeg), but it never goes into a log either.
        self.log.add_secret(&url);
        let r = self.spawn_pass(link, h, run, &resolved.0, &resolved.1, dir, &route, report).await;
        self.log.forget_secret(&url);
        drop(route);
        if let Err(e) = r {
            report.end = if report.end == PassEnd::PassDone { PassEnd::PassUploadFailed } else { report.end };
            report.detail = format!("{}{e:#}", report.detail);
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn spawn_pass(
        &self,
        link: &Link,
        h: &Arc<HeldJob>,
        run: u32,
        resolved: &guard::Command,
        dialect: &Dialect,
        dir: &Path,
        route: &crate::loopback::RouteHandle,
        report: &mut PassReport,
    ) -> anyhow::Result<()> {
        let d = dir.to_path_buf();
        tokio::task::spawn_blocking(move || private_dir(&d)).await??;
        self.log.with(Level::Info, "worker::pass", format!("ffmpeg {}", resolved.shown.join(" ")), vec![("run".into(), run.to_string())]);
        let mut cmd = probe::ffmpeg_command(&self.cfg.ffmpeg);
        cmd.args(&resolved.argv).current_dir(dir).stdout(if resolved.stdout { Stdio::piped() } else { Stdio::null() }).stderr(Stdio::piped());
        if self.cfg.nice {
            lower_priority(&mut cmd);
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                report.end = PassEnd::PassWorkerError;
                report.detail = format!("could not start ffmpeg: {:?}", e.kind());
                return Ok(());
            }
        };
        if let Err(e) = crate::child::after_spawn(&child) {
            // Not tied: a killed worker could leave this ffmpeg running.
            let _ = child.start_kill();
            report.end = PassEnd::PassWorkerError;
            report.detail = format!("could not tie ffmpeg to the worker: {:?}", e.kind());
            return Ok(());
        }
        if let Some(pid) = child.id() {
            route.set_pid(pid);
        }
        let list = resolved.segment_list;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take().expect("piped");
        let watch = PassWatch::default();
        let abort = CancellationToken::new();
        let stall = self.cfg.timeouts.pass_stall.max(Duration::from_secs(1));
        let job = h.job.as_str();

        let side = async {
            let Some(out) = stdout else { return Ok(None) };
            let r = upload_side(link, job, run, out, &watch).await.map(Some);
            if r.is_err() {
                abort.cancel();
            }
            r
        };
        let segments = async {
            let r = upload_segments(link, job, run, dir, list, &watch, &abort, &h.cache).await;
            if r.is_err() {
                abort.cancel();
            }
            r
        };
        let errors = read_stderr(stderr, &watch, &self.log, dialect, job, run);
        let main = async {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            let mut last = watch.activity(&h.cache);
            let mut quiet_since = Instant::now();
            let out = loop {
                tokio::select! {
                    s = child.wait() => break Ended::Exited(s),
                    _ = h.cancel.cancelled() => {
                        let _ = child.kill().await;
                        break Ended::Cancelled;
                    }
                    _ = abort.cancelled() => {
                        let _ = child.kill().await;
                        break Ended::Aborted;
                    }
                    _ = tick.tick() => {
                        let now = watch.activity(&h.cache);
                        if now != last {
                            last = now;
                            quiet_since = Instant::now();
                        } else if quiet_since.elapsed() >= stall {
                            let _ = child.kill().await;
                            break Ended::Stalled;
                        }
                    }
                }
            };
            watch.exited.store(true, Ordering::SeqCst);
            out
        };
        let (side_r, seg_r, tail, end) = tokio::join!(side, segments, errors, main);
        report.peak_scratch_bytes = watch.peak_scratch.load(Ordering::Relaxed);
        report.exit_code = match &end {
            Ended::Exited(Ok(s)) => s.code(),
            _ => None,
        };
        let dropped = watch.stderr_unsent.load(Ordering::Relaxed);
        if dropped > 0 {
            self.log.job(Level::Info, "worker::pass", job, Some(run), format!("{dropped} bytes of ffmpeg output past the per-pass bound were not forwarded"));
        }
        let ok_exit = matches!(&end, Ended::Exited(Ok(s)) if s.success());
        report.end = match (&end, &side_r, &seg_r) {
            (Ended::Cancelled, _, _) => PassEnd::PassWorkerError,
            (Ended::Stalled, _, _) => PassEnd::PassStalled,
            (_, Err(_), _) | (_, _, Err(_)) | (Ended::Aborted, _, _) => PassEnd::PassUploadFailed,
            (Ended::Exited(Err(_)), _, _) => PassEnd::PassWorkerError,
            (Ended::Exited(Ok(_)), _, _) if !ok_exit => PassEnd::PassFfmpegFailed,
            _ => PassEnd::PassDone,
        };
        let note = match &end {
            Ended::Stalled => format!("no source read, output or log line for {}s; ffmpeg stopped\n", stall.as_secs()),
            Ended::Aborted => "an upload failed; ffmpeg stopped\n".into(),
            Ended::Cancelled => "cancelled\n".into(),
            Ended::Exited(Err(e)) => format!("could not wait for ffmpeg: {:?}\n", e.kind()),
            Ended::Exited(Ok(_)) => String::new(),
        };
        report.detail = format!("{}{note}", self.log.clean(&tail));
        if report.end != PassEnd::PassDone && report.end != PassEnd::PassWorkerError {
            // The kept tail goes up as ffmpeg records even when the core
            // asked for less than debug.
            let lines: Vec<&str> = tail.lines().collect();
            for l in &lines[lines.len().saturating_sub(FAILURE_TAIL_LINES)..] {
                self.log.ffmpeg(Level::Warn, job, run, l, 0);
            }
        }
        if let Err(e) = &seg_r {
            report.detail.push_str(&format!("{e:#}\n"));
        }
        if let Err(e) = &side_r {
            report.detail.push_str(&format!("{e:#}\n"));
        }
        if report.end != PassEnd::PassDone {
            return Ok(());
        }
        // ffmpeg finished cleanly: the side stream is whole.
        if let Ok(Some((size, crc))) = side_r {
            let a = link.post_json(&Route::UploadFinish { job: job.into(), target: Target::Side { run } }, &UploadFinish { size, crc }, SMALL_ANSWER).await?;
            if a.status != 204 {
                report.end = PassEnd::PassUploadFailed;
                bail!("finish r{run}-side: {} {}", a.status, a.reason.unwrap_or_default());
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
fn lower_priority(cmd: &mut tokio::process::Command) {
    // SAFETY: setpriority is async-signal-safe and touches only the child.
    unsafe {
        cmd.pre_exec(|| {
            libc::setpriority(libc::PRIO_PROCESS as _, 0, 10);
            Ok(())
        });
    }
}

#[cfg(windows)]
fn lower_priority(cmd: &mut tokio::process::Command) {
    const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
    cmd.creation_flags(BELOW_NORMAL_PRIORITY_CLASS);
}

enum Ended {
    Exited(std::io::Result<std::process::ExitStatus>),
    Cancelled,
    Aborted,
    Stalled,
}

/// What a running pass has done so far (for the stall watchdog and peaks).
#[derive(Default)]
struct PassWatch {
    side_bytes: AtomicU64,
    stderr_bytes: AtomicU64,
    stderr_unsent: AtomicU64,
    segments_up: AtomicU64,
    scratch_now: AtomicU64,
    peak_scratch: AtomicU64,
    exited: std::sync::atomic::AtomicBool,
}

impl PassWatch {
    /// Changes whenever ffmpeg read source, wrote output or logged a line.
    fn activity(&self, cache: &JobCache) -> (u64, u64, u64, u64, u64) {
        (
            cache.served_bytes.load(Ordering::Relaxed),
            self.side_bytes.load(Ordering::Relaxed),
            self.stderr_bytes.load(Ordering::Relaxed),
            self.segments_up.load(Ordering::Relaxed),
            self.scratch_now.load(Ordering::Relaxed),
        )
    }
}

/// Splits ffmpeg's standard error into lines at `\n` or `\r` (progress
/// lines end in `\r`), cutting a line at `STDERR_LINE` bytes.
#[derive(Default)]
struct Lines {
    buf: Vec<u8>,
}

impl Lines {
    fn feed(&mut self, data: &[u8], mut each: impl FnMut(&str)) {
        for &b in data {
            if b == b'\n' || b == b'\r' {
                self.flush(&mut each);
            } else {
                self.buf.push(b);
                if self.buf.len() >= STDERR_LINE {
                    self.flush(&mut each);
                }
            }
        }
    }

    fn flush(&mut self, each: &mut impl FnMut(&str)) {
        if !self.buf.is_empty() {
            each(&String::from_utf8_lossy(&self.buf));
            self.buf.clear();
        }
    }
}

/// Sends ffmpeg's standard-error lines up as records: errors and warnings
/// at their own level whenever that level is wanted, everything else at
/// debug. The dialect classifies each line once; nothing here reads
/// ffmpeg's text. A line goes up when it arrives; the same line repeated
/// back to back goes up once more, with the number of repeats, when a
/// different line (or the end) follows. At most [`FFMPEG_LOG_PER_PASS`]
/// bytes go up per pass; what is past it is counted.
struct StderrForward<'a> {
    log: &'a Logger,
    dialect: &'a Dialect,
    watch: &'a PassWatch,
    job: &'a str,
    run: u32,
    forwarded: u64,
    cap: u64,
    /// The last line sent, its level and how many times it came again since.
    last: Option<(Level, String, u64)>,
}

impl<'a> StderrForward<'a> {
    fn new(log: &'a Logger, dialect: &'a Dialect, watch: &'a PassWatch, job: &'a str, run: u32) -> Self {
        Self { log, dialect, watch, job, run, forwarded: 0, cap: FFMPEG_LOG_PER_PASS, last: None }
    }

    fn line(&mut self, l: &str) {
        let (level, text) = self.dialect.classify_log(l);
        let level = match level {
            LogLevel::Error => Level::Error,
            LogLevel::Warn => Level::Warn,
            LogLevel::Debug => Level::Debug,
        };
        if !self.log.enabled(level) {
            return;
        }
        if let Some((ll, lt, n)) = &mut self.last
            && *ll == level
            && *lt == text
        {
            *n += 1;
            return;
        }
        self.flush();
        self.send(level, &text, 0);
        self.last = Some((level, text, 0));
    }

    /// Sends the repeats of the last line, if it came again.
    fn flush(&mut self) {
        if let Some((level, text, n)) = self.last.take()
            && n > 0
        {
            self.send(level, &text, n);
        }
    }

    fn send(&mut self, level: Level, text: &str, repeats: u64) {
        if self.forwarded + text.len() as u64 > self.cap {
            self.watch.stderr_unsent.fetch_add(text.len() as u64 * repeats.max(1), Ordering::Relaxed);
            return;
        }
        self.forwarded += text.len() as u64;
        self.log.ffmpeg(level, self.job, self.run, text, repeats);
    }
}

/// Forward ffmpeg's standard error (see [`StderrForward`]) and keep its
/// tail for the report.
async fn read_stderr(mut stderr: tokio::process::ChildStderr, watch: &PassWatch, log: &Logger, dialect: &Dialect, job: &str, run: u32) -> String {
    let mut keep: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; 8192];
    let mut lines = Lines::default();
    let mut fwd = StderrForward::new(log, dialect, watch, job, run);
    while let Ok(n) = stderr.read(&mut buf).await {
        if n == 0 {
            break;
        }
        watch.stderr_bytes.fetch_add(n as u64, Ordering::Relaxed);
        keep.extend_from_slice(&buf[..n]);
        if keep.len() > 2 * STDERR_KEEP {
            keep.drain(..keep.len() - STDERR_KEEP);
        }
        lines.feed(&buf[..n], |l| fwd.line(l));
    }
    lines.flush(&mut |l: &str| fwd.line(l));
    fwd.flush();
    tail_from_line(&keep, STDERR_KEEP)
}

/// The last `max` bytes of `keep`, starting after the first line break in
/// them when the cut lands inside a line, so the tail never opens with a
/// partial line (or half a UTF-8 character).
fn tail_from_line(keep: &[u8], max: usize) -> String {
    let mut from = keep.len().saturating_sub(max);
    if from > 0
        && let Some(nl) = keep[from - 1..].iter().position(|&b| b == b'\n' || b == b'\r')
    {
        from += nl;
    }
    String::from_utf8_lossy(&keep[from..]).into_owned()
}

/// Forward ffmpeg's standard output to the core in order, one block at a
/// time (the core keeps it as a prefix). Returns the bytes sent and their
/// CRC64-NVMe; the caller finishes the upload only when ffmpeg succeeded.
async fn upload_side(link: &Link, job: &str, run: u32, mut out: tokio::process::ChildStdout, watch: &PassWatch) -> anyhow::Result<(u64, u64)> {
    let mut digest = crc_turbo::Digest::new(crc_turbo::CrcAlgorithm::Crc64Nvme);
    let mut sent = 0u64;
    let mut pending: Vec<u8> = Vec::with_capacity(UPLOAD_BLOCK);
    let mut chunk = vec![0u8; UNIT as usize];
    let mut eof = false;
    // A steady low-rate stream is sent within SIDE_MAX_AGE, not held until a
    // full block, so a lost run keeps what it produced.
    let mut oldest: Option<Instant> = None;
    while !eof || !pending.is_empty() {
        let mut flush = eof;
        if !eof {
            match tokio::time::timeout(SIDE_FLUSH, out.read(&mut chunk)).await {
                Ok(Ok(0)) => {
                    eof = true;
                    flush = true;
                }
                Ok(Ok(n)) => {
                    oldest.get_or_insert_with(Instant::now);
                    pending.extend_from_slice(&chunk[..n]);
                    watch.side_bytes.fetch_add(n as u64, Ordering::Relaxed);
                }
                Ok(Err(e)) => return Err(e.into()),
                Err(_) => flush = true,
            }
        }
        let aged = oldest.is_some_and(|t| t.elapsed() >= SIDE_MAX_AGE);
        if pending.is_empty() || !(flush || aged || pending.len() >= UPLOAD_BLOCK) {
            continue;
        }
        let n = pending.len().min(UPLOAD_BLOCK);
        let block = Bytes::copy_from_slice(&pending[..n]);
        pending.drain(..n);
        digest.update(&block);
        let c = crc64(&block);
        let route = Route::UploadBlock { job: job.into(), target: Target::Side { run }, offset: sent };
        let a = link.call(&route, &[(CRC_HEADER, crc_header_value(c))], block, SMALL_ANSWER).await?;
        if a.status != 204 {
            bail!("side block at {sent}: {} {}", a.status, a.reason.unwrap_or_default());
        }
        sent += n as u64;
        oldest = if pending.is_empty() { None } else { Some(Instant::now()) };
    }
    Ok((sent, digest.finalize()))
}

/// Video segment index from its file name (`v0003.mkv` -> 3).
pub fn segment_index(name: &str) -> Option<u32> {
    let digits = name.strip_prefix('v')?.strip_suffix(".mkv")?;
    if digits.is_empty() || digits.len() > 10 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|n| *n < MAX_SEGMENTS)
}

/// Complete lines of ffmpeg's segment list (csv: `name,start,end`), names
/// only. A line still being written is left for the next look.
pub fn closed_segments(csv: &str) -> Vec<&str> {
    let complete = match csv.rfind('\n') {
        Some(i) => &csv[..i],
        None => return vec![],
    };
    complete.lines().filter_map(|l| l.split(',').next()).filter(|n| !n.is_empty()).collect()
}

fn dir_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir).map(|rd| rd.flatten().filter_map(|e| e.metadata().ok()).filter(|m| m.is_file()).map(|m| m.len()).sum()).unwrap_or(0)
}

/// Upload each segment ffmpeg has closed, then remove it from the run
/// folder. Looks again every `SEGMENT_POLL` and once more after ffmpeg
/// exited.
#[allow(clippy::too_many_arguments)]
async fn upload_segments(
    link: &Link,
    job: &str,
    run: u32,
    dir: &Path,
    list: Option<&str>,
    watch: &PassWatch,
    abort: &CancellationToken,
    cache: &Arc<JobCache>,
) -> anyhow::Result<()> {
    let mut done = 0usize;
    loop {
        let last = watch.exited.load(Ordering::SeqCst);
        if let Some(list) = list {
            let csv = tokio::fs::read_to_string(dir.join(list)).await.unwrap_or_default();
            let closed = closed_segments(&csv);
            cache.release_if_stuck(closed.len().saturating_sub(done));
            for name in closed.into_iter().skip(done) {
                guard::check_scratch_name(name).map_err(|r| anyhow!("the segment list names a file outside the run folder ({})", r.code))?;
                let index = segment_index(name).ok_or_else(|| anyhow!("the segment list names a file that is not a segment"))?;
                let path = dir.join(name);
                let size = tokio::fs::metadata(&path).await.map(|m| m.len()).unwrap_or(0);
                let keep = link.upload(job, Target::Video { run, index }, &path).await?;
                if keep.is_some() {
                    cache.set_hold_byte(keep);
                }
                // The core accepted it: it leaves the run folder.
                tokio::fs::remove_file(&path).await?;
                watch.segments_up.fetch_add(size, Ordering::Relaxed);
                done += 1;
            }
        }
        let d = dir.to_path_buf();
        let now = tokio::task::spawn_blocking(move || dir_bytes(&d)).await.unwrap_or(0);
        watch.scratch_now.store(now, Ordering::Relaxed);
        watch.peak_scratch.fetch_max(now, Ordering::Relaxed);
        if last || abort.is_cancelled() {
            return Ok(());
        }
        tokio::time::sleep(SEGMENT_POLL).await;
    }
}

/// Cancel `token` on SIGTERM or Ctrl-C, so running ffmpeg children are
/// stopped (kill_on_drop) before the process exits.
pub fn cancel_on_signal(token: CancellationToken) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) else { return };
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        token.cancel();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only key-named real folders of unlisted jobs go; listed jobs, other
    /// names, files and links (and what they point at) stay.
    #[cfg(unix)]
    #[test]
    fn retain_removes_only_unlisted_job_folders() {
        let d = crate::testutil::temp("retain-jobs");
        let jobs = d.join("jobs");
        let (kept, gone) = (spill_key("listed-job"), spill_key("old-job"));
        for k in [&kept, &gone] {
            std::fs::create_dir_all(jobs.join(k).join("run-1")).unwrap();
            std::fs::write(jobs.join(k).join("run-1").join("v0000.mkv"), b"x").unwrap();
        }
        std::fs::create_dir_all(jobs.join("not-a-key")).unwrap();
        std::fs::write(jobs.join("abcdefabcdef"), b"a file").unwrap();
        let outside = d.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), b"x").unwrap();
        std::os::unix::fs::symlink(&outside, jobs.join("0123456789ab")).unwrap();

        let keep: HashSet<String> = [kept.clone()].into();
        assert_eq!(remove_unlisted_job_dirs(&jobs, &keep), 1);
        assert!(!jobs.join(&gone).exists());
        assert!(jobs.join(&kept).join("run-1").join("v0000.mkv").exists());
        assert!(jobs.join("not-a-key").exists());
        assert!(jobs.join("abcdefabcdef").exists());
        assert!(std::fs::symlink_metadata(jobs.join("0123456789ab")).is_ok());
        assert!(outside.join("keep").exists());
        // A `jobs` that is a link is not entered at all.
        let jobs2 = d.join("jobs2");
        std::os::unix::fs::symlink(&jobs, &jobs2).unwrap();
        assert_eq!(remove_unlisted_job_dirs(&jobs2, &HashSet::new()), 0);
        assert!(jobs.join(&kept).exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn segment_names_and_lists() {
        assert_eq!(segment_index("v0003.mkv"), Some(3));
        assert_eq!(segment_index("v.mkv"), None);
        assert_eq!(segment_index("x0003.mkv"), None);
        assert_eq!(segment_index("v99999999999.mkv"), None);
        assert_eq!(closed_segments("v0000.mkv,0,6\nv0001.mkv,6,12\nv0002.mk"), vec!["v0000.mkv", "v0001.mkv"]);
        assert!(closed_segments("v0000.mkv,0,6").is_empty());
    }

    #[test]
    fn stderr_lines_split_on_both_ends_and_are_cut() {
        let mut l = Lines::default();
        let mut out = Vec::new();
        l.feed(b"one\ntwo\rthr", |s| out.push(s.to_string()));
        l.feed(b"ee\n", |s| out.push(s.to_string()));
        assert_eq!(out, vec!["one", "two", "three"]);
        out.clear();
        l.feed(&vec![b'a'; STDERR_LINE + 3], |s| out.push(s.to_string()));
        l.feed(b"\n", |s| out.push(s.to_string()));
        assert_eq!(out.iter().map(String::len).collect::<Vec<_>>(), vec![STDERR_LINE, 3]);
    }

    #[test]
    fn the_stderr_tail_starts_at_a_line() {
        assert_eq!(tail_from_line(b"first line\nsecond\nthird", 10), "third");
        assert_eq!(tail_from_line(b"first line\nsecond\nthird", 12), "second\nthird", "a cut on a line start keeps that line");
        assert_eq!(tail_from_line(b"abc\ndef", 4), "def", "a cut right after a break keeps the next line");
        assert_eq!(tail_from_line(b"short\nx", 100), "short\nx");
        assert_eq!(tail_from_line("é\r1".as_bytes(), 3), "1");
    }

    fn linux() -> Dialect {
        Dialect::for_build(Some(FFMPEG_FLOOR), scryer_transcode_command::Os::Linux).unwrap()
    }

    /// The records in the ring: level, message and the repeat count.
    fn sent(log: &Logger) -> Vec<(Level, String, Option<String>)> {
        log.peek_batch()
            .records
            .into_iter()
            .map(|r| {
                assert_eq!((r.job.as_deref(), r.run), (Some("job-1"), Some(2)));
                let n = r.fields.iter().find(|(k, _)| k == "repeated").map(|(_, v)| v.clone());
                (r.level, r.message, n)
            })
            .collect()
    }

    /// At the default core level a warning goes up as a warning and an
    /// info line does not go up at all; errors keep their level.
    #[test]
    fn ffmpeg_warnings_reach_the_core_at_info_and_info_lines_do_not() {
        let (log, d, w) = (Logger::quiet(), linux(), PassWatch::default());
        log.set_core_level(Level::Info);
        let mut f = StderrForward::new(&log, &d, &w, "job-1", 2);
        f.line("[libx265 @ 0x55d0] [warning] VBV buffer size not set");
        f.line("[info] Stream mapping:");
        f.line("frame=  10 fps=0.0 q=-0.0 size=       0KiB time=00:00:00.40");
        f.line("[matroska @ 0x1] [error] Invalid data found when processing input");
        f.line("[fatal] Error opening output files");
        f.flush();
        assert_eq!(
            sent(&log),
            vec![
                (Level::Warn, "[libx265 @ 0x55d0] VBV buffer size not set".to_string(), None),
                (Level::Error, "[matroska @ 0x1] Invalid data found when processing input".to_string(), None),
                (Level::Error, "Error opening output files".to_string(), None),
            ]
        );
        assert_eq!(w.stderr_unsent.load(Ordering::Relaxed), 0);
    }

    /// At debug every line goes up; info and unprefixed lines at debug.
    #[test]
    fn at_debug_every_line_goes_up() {
        let (log, d, w) = (Logger::quiet(), linux(), PassWatch::default());
        log.set_core_level(Level::Debug);
        let mut f = StderrForward::new(&log, &d, &w, "job-1", 2);
        f.line("[info] Stream mapping:");
        f.line("no prefix at all");
        f.line("[hevc @ 0x1] [verbose] verbose text");
        f.flush();
        let levels: Vec<Level> = sent(&log).into_iter().map(|r| r.0).collect();
        assert_eq!(levels, vec![Level::Debug; 3]);
    }

    /// A line repeated back to back goes up once, then once more with the
    /// number of repeats when a different line or the end follows.
    #[test]
    fn repeated_lines_collapse_with_a_count() {
        let (log, d, w) = (Logger::quiet(), linux(), PassWatch::default());
        log.set_core_level(Level::Info);
        let mut f = StderrForward::new(&log, &d, &w, "job-1", 2);
        for _ in 0..5 {
            f.line("[hevc @ 0x1] [warning] missing picture");
        }
        f.line("[hevc @ 0x1] [error] other");
        f.line("[hevc @ 0x1] [error] other");
        // The same text at another level is another line.
        f.line("[hevc @ 0x1] [warning] other");
        f.flush();
        let warn = |m: &str, n: Option<&str>| (Level::Warn, m.to_string(), n.map(str::to_string));
        let err = |m: &str, n: Option<&str>| (Level::Error, m.to_string(), n.map(str::to_string));
        assert_eq!(
            sent(&log),
            vec![
                warn("[hevc @ 0x1] missing picture", None),
                warn("[hevc @ 0x1] missing picture", Some("4")),
                err("[hevc @ 0x1] other", None),
                err("[hevc @ 0x1] other", Some("1")),
                warn("[hevc @ 0x1] other", None),
            ]
        );
    }

    /// Past the per-pass cap nothing more goes up; the dropped bytes are
    /// counted, repeats included.
    #[test]
    fn the_per_pass_cap_holds_and_counts_what_is_dropped() {
        let (log, d, w) = (Logger::quiet(), linux(), PassWatch::default());
        log.set_core_level(Level::Info);
        let mut f = StderrForward::new(&log, &d, &w, "job-1", 2);
        f.cap = 20;
        f.line("[warning] 0123456789"); // 10 bytes sent
        f.line("[warning] abcdefghij"); // 10 more: at the cap
        f.line("[warning] klmnopqrst"); // dropped
        f.line("[warning] klmnopqrst"); // a repeat of a dropped line
        f.line("[warning] klmnopqrst");
        f.line("[error] x"); // dropped
        f.flush();
        assert_eq!(sent(&log).len(), 2);
        assert_eq!(w.stderr_unsent.load(Ordering::Relaxed), 10 + 10 * 2 + 1);
    }
}
