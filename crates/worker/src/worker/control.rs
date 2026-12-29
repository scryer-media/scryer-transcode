//! The worker's side of its control channel
//! ([`scryer_transcode_link::control`]): what a program on this machine
//! told it, what it is told back, and the one task that speaks.
//!
//! The task ([`serve`]) knows no transport: it takes the bytes that arrived
//! as a bounded channel and writes to anything that can be written to, so a
//! socket or a named pipe is served by the same code once its caller has
//! been checked.
//!
//! It answers one request at a time and writes each answer itself. There is
//! no queue of answers: while the program does not read, the task waits in
//! its write and reads nothing more, so the program's own writes wait. An
//! enrolment is the one request answered later than the next. Status events
//! are not queued either: a change only marks that there is something to
//! tell, and what is told is the status at that moment.

use std::time::Duration;

use super::*;
use crate::config::ControlConfig;
use crate::config_error::ConfigError;
use crate::config_file::{self, WriteError};
use scryer_transcode_link::checkin::DriveState;
use scryer_transcode_link::control::{
    CONTROL_PROTOCOL, ConfigChange, ConfigSettings, ControlError, CoreFacts, Detected, DriveFacts, FfmpegFacts, Frame, FrameReader, LinkCause, MAX_FRAME,
    MakeMkvFacts, Message, OpticalFacts, Refusal, Reply, Request, SecretText, WorkerState, WorkerStatus, decode_request, encode_reply, request_id,
};
use scryer_transcode_link::keys::MakeMkvKey;
use scryer_transcode_link::version::negotiate;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use zeroize::{Zeroize, Zeroizing};

/// How long a status waits for the look at the scratch folder. A folder on
/// a share that stalls must not hold up a request to stop: past this the
/// problems last seen are told.
const HEALTH_WAIT: Duration = Duration::from_secs(2);
/// How long the last words may take once the worker is told to stop.
const FAREWELL: Duration = Duration::from_secs(5);

const LOG: &str = "worker::control";

/// Where the run loop is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Starting,
    Probing,
    NotEnrolled,
    /// Linked, dialling, or waiting to dial again.
    Dialling,
    /// The core made a decision that dialling again does not change; the
    /// exit code of a worker that would have ended with it.
    Refused(u8),
}

struct Told {
    paused: bool,
    draining: bool,
    phase: Phase,
    core: Option<CoreFacts>,
    link_error: Option<LinkCause>,
    /// Health problems as last seen.
    problems: Vec<ProblemCode>,
}

type EnrolAnswer = Result<(), Refusal>;

/// What the run loop was asked for over the channel.
#[derive(Default)]
struct Asked {
    /// An enrolment string and the certificate taken with it, for one
    /// attempt.
    text: Option<(SecretText, CoreCertificate)>,
    /// There until the attempt is answered.
    answer: Option<oneshot::Sender<EnrolAnswer>>,
    /// The saved core changed: read it again and dial.
    redial: bool,
}

pub(super) struct Control {
    told: Mutex<Told>,
    asked: Mutex<Asked>,
    /// Something was put in `asked`. One waiter: the run loop.
    given: Notify,
    /// Something in the status may have changed. One waiter: the channel.
    changed: Notify,
}

impl Control {
    pub(super) fn new(paused: bool) -> Self {
        let told = Told { paused, draining: false, phase: Phase::Starting, core: None, link_error: None, problems: Vec::new() };
        Self { told: Mutex::new(told), asked: Mutex::default(), given: Notify::new(), changed: Notify::new() }
    }

    /// The status may have changed. Costs nothing without a channel.
    pub(super) fn changed(&self) {
        self.changed.notify_one();
    }

    /// Paused or draining: no new job and no trial.
    pub(super) fn takes_no_job(&self) -> bool {
        let t = self.told.locked();
        t.paused || t.draining
    }

    fn tell(&self, f: impl FnOnce(&mut Told)) {
        f(&mut self.told.locked());
        self.changed();
    }

    pub(super) fn enter(&self, phase: Phase) {
        self.tell(|t| {
            t.phase = phase;
            if phase == Phase::NotEnrolled {
                t.core = None;
            }
        });
    }

    pub(super) fn dialling(&self, address: &CoreAddress) {
        let address = address.to_string();
        self.tell(|t| {
            t.phase = Phase::Dialling;
            if t.core.as_ref().is_none_or(|c| c.address != address) {
                t.core = Some(CoreFacts { address, link: None });
            }
        });
    }

    pub(super) fn link_failed(&self, e: &anyhow::Error) {
        self.tell(|t| t.link_error = Some(LinkCause::Known(kind_of(e))));
    }

    /// The core welcomed the worker, and speaks these link protocols.
    pub(super) fn linked(&self, range: ProtocolRange) {
        self.tell(|t| {
            t.link_error = None;
            if let Some(c) = &mut t.core {
                c.link = Some(range);
            }
        });
    }

    /// Hand an enrolment string to the run loop; `None` while another is
    /// not answered yet.
    fn ask_enrolment(&self, text: SecretText, certificate: CoreCertificate) -> Option<oneshot::Receiver<EnrolAnswer>> {
        let mut asked = self.asked.locked();
        if asked.answer.is_some() {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        (asked.text, asked.answer) = (Some((text, certificate)), Some(tx));
        drop(asked);
        self.given.notify_one();
        Some(rx)
    }

    /// Wait until an enrolment string waits to be taken. Cancel-safe: it
    /// takes nothing.
    pub(super) async fn enrolment_given(&self) {
        self.until_asked(|asked| asked.text.is_some()).await;
    }

    /// [`Self::enrolment_given`], or the saved core changed.
    pub(super) async fn dial_asked(&self) {
        self.until_asked(|asked| asked.text.is_some() || asked.redial).await;
    }

    async fn until_asked(&self, is: impl Fn(&Asked) -> bool) {
        loop {
            let given = self.given.notified();
            if is(&self.asked.locked()) {
                return;
            }
            given.await;
        }
    }

    pub(super) fn take_enrolment(&self) -> Option<(SecretText, CoreCertificate)> {
        self.asked.locked().text.take()
    }

    fn ask_redial(&self) {
        self.asked.locked().redial = true;
        self.given.notify_one();
    }

    pub(super) fn take_redial(&self) -> bool {
        std::mem::take(&mut self.asked.locked().redial)
    }

    pub(super) fn enrolment_unanswered(&self) -> bool {
        self.asked.locked().answer.is_some()
    }

    /// Answer the enrolment under way, if one is.
    pub(super) fn answer_enrolment(&self, answer: EnrolAnswer) {
        let waiting = self.asked.locked().answer.take();
        if let Some(waiting) = waiting {
            // A channel that closed meanwhile wants no answer.
            let _ = waiting.send(answer);
        }
    }
}

/// The link's own cause of a failed dial. What is no link error is a
/// failure of the connection.
pub(super) fn kind_of(e: &anyhow::Error) -> ErrorKind {
    e.downcast_ref::<LinkError>().map_or(ErrorKind::Io, LinkError::kind)
}

/// The answer to an enrolment whose dial ended without a welcome saved.
pub(super) fn enrolment_failed(dial: &anyhow::Result<Option<Duration>>) -> Refusal {
    match dial {
        Ok(_) => RefusalCode::Stopping.into(),
        Err(e) if e.downcast_ref::<StartFailure>() == Some(&StartFailure::StateUnusable) => RefusalCode::StateUnusable.into(),
        Err(e) => Refusal { link: Some(LinkCause::Known(kind_of(e))), ..RefusalCode::EnrolmentFailed.into() },
    }
}

/// An enrolment token, redacted from the log while it is held, and zeroed
/// after.
pub(super) struct HeldToken {
    text: Zeroizing<String>,
    log: Logger,
}

impl Drop for HeldToken {
    fn drop(&mut self) {
        self.log.forget_secret(&self.text);
    }
}

/// An enrolment string to dial with.
#[derive(Clone)]
pub(super) struct Given {
    address: CoreAddress,
    certificate: CoreCertificate,
    fingerprint: String,
    token: Arc<HeldToken>,
    /// The keyed hash of the whole string ([`state::enrol_mac`]).
    pub(super) mac: String,
}

impl Given {
    pub(super) fn new(e: Enrolment, certificate: CoreCertificate, mac: String, log: &Logger) -> Self {
        let text = Zeroizing::new(e.token);
        log.add_secret(&text);
        Self { address: e.address, certificate, fingerprint: e.fingerprint, token: Arc::new(HeldToken { text, log: log.clone() }), mac }
    }

    /// The address to dial, the certificate taken there, the core to find
    /// there and what to show it.
    /// `core` is the address the operator set, which wins over the string's.
    pub(super) fn into_dial(self, core: Option<&CoreAddress>) -> (CoreAddress, CoreCertificate, CorePin, Presents) {
        let address = core.cloned().unwrap_or(self.address);
        let presents = Presents::Enrolment { token: self.token, address: address.clone(), certificate: self.certificate, mac: self.mac };
        (address, self.certificate, CorePin::Fingerprint(self.fingerprint), presents)
    }
}

/// What a dial presents to the core.
pub(super) enum Presents {
    /// The worker's key, enrolled before.
    Key,
    /// Its key to the core that started it: an enrolment with no token,
    /// which leaves nothing to save.
    Started,
    Enrolment {
        token: Arc<HeldToken>,
        address: CoreAddress,
        certificate: CoreCertificate,
        mac: String,
    },
}

impl Presents {
    pub(super) fn token(&self) -> Option<&str> {
        match self {
            Self::Key => None,
            Self::Started => Some(""),
            Self::Enrolment { token, .. } => Some(&token.text),
        }
    }

    /// The token is used: let it go. The address, the certificate and the
    /// hash to save the enrolment with.
    pub(super) fn spent(self) -> Option<(CoreAddress, CoreCertificate, String)> {
        match self {
            Self::Key | Self::Started => None,
            Self::Enrolment { address, certificate, mac, .. } => Some((address, certificate, mac)),
        }
    }
}

impl Worker {
    /// [`Worker::run`] with a control channel: `input` is what arrives on
    /// it, in order, and `output` takes the frames sent. When `input` ends,
    /// or `output` fails, the program that ran the worker is gone and the
    /// worker stops as on a signal. Needs [`WorkerConfig::control`].
    pub async fn run_controlled<W>(self: Arc<Self>, input: mpsc::Receiver<Zeroizing<Vec<u8>>>, output: W) -> anyhow::Result<()>
    where
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let channel = tokio::spawn(serve(self.clone(), input, output));
        let ran = self.clone().run().await;
        self.shutdown.cancel();
        // Bounded by the last words' own limit.
        let _ = channel.await;
        ran
    }

    /// A pause, a drain or their end: the core and the program are told.
    fn taking_changed(&self) {
        self.rev.fetch_add(1, Ordering::SeqCst);
        self.facts_changed.notify_one();
        self.control.changed();
    }

    /// Keep whether the worker is paused over a restart.
    async fn save_paused(&self, paused: bool) -> Result<(), Refusal> {
        let dir = self.cfg.state.clone();
        let saved = tokio::task::spawn_blocking(move || state::save_paused(&dir, paused)).await;
        match saved.unwrap_or_else(|e| Err(e.into())) {
            Ok(()) => Ok(()),
            Err(e) => {
                self.log.error(LOG, format!("whether the worker is paused could not be saved: {e:#}"));
                Err(RefusalCode::StateUnusable.into())
            }
        }
    }

    /// The fingerprint of the worker's key, made if there is none yet: the
    /// run loop needs it only after the probes.
    async fn own_key(&self) -> Result<String, Refusal> {
        let dir = self.cfg.state.clone();
        let made = tokio::task::spawn_blocking(move || state::load_or_make(&dir).map(|saved| saved.id.fingerprint())).await;
        made.unwrap_or_else(|e| Err(e.into())).map_err(|e| {
            self.log.error(LOG, format!("the worker's key could not be read or made: {e:#}"));
            RefusalCode::StateUnusable.into()
        })
    }

    /// The status with the health problems last seen.
    fn worker_status(&self) -> WorkerStatus {
        let (optical, ffmpeg, detected) = {
            let f = self.facts.locked();
            let ffmpeg = f.probed.ffmpeg.as_ref().map(|x| FfmpegFacts {
                found: x.found,
                version: x.version.clone(),
                release: x.release,
                fork: x.fork,
                source: x.source,
            });
            // One that was not looked at yet has found nothing to tell.
            let detected = f.probed.ffmpeg.as_ref().filter(|_| f.probed_at.is_some()).map(|x| Detected::of(x, &f.probed.hardware));
            (f.optical.clone(), ffmpeg, detected)
        };
        let optical = self.drive_status(optical).map(|o| OpticalFacts {
            makemkv: o.readers.into_iter().find(|r| r.kind == scryer_transcode_command::ReaderKind::MakeMkv).map(|r| MakeMkvFacts {
                version: r.version,
                ready: r.ready,
                missing: r.missing,
                registration: r.registration,
                key_unused: r.key_unused,
            }),
            drives: o.drives.into_iter().map(|d| DriveFacts { id: d.id, state: d.state, formats: d.formats }).collect(),
        });
        let jobs = self.held.locked().by_resource.len();
        let trialing = self.trialing.load(Ordering::SeqCst);
        let idle = jobs == 0 && !trialing && *self.passes.borrow() == 0;
        let connected = self.links.current().is_some();
        let makemkv_key = self.makemkv_key_facts();
        let drive_needs_someone = optical
            .as_ref()
            .is_some_and(|o| o.drives.iter().any(|d| matches!(d.state, DriveState::PermissionDenied | DriveState::Unavailable | DriveState::Faulted)));
        let t = self.control.told.locked();
        let state = match t.phase {
            _ if self.shutdown.is_cancelled() => WorkerState::Stopping,
            _ if t.draining && idle => WorkerState::Drained,
            _ if t.draining => WorkerState::Draining,
            Phase::Starting => WorkerState::Starting,
            Phase::Probing => WorkerState::Probing,
            Phase::Refused(_) => WorkerState::Refused,
            Phase::NotEnrolled => WorkerState::NotEnrolled,
            Phase::Dialling if t.paused => WorkerState::Paused,
            Phase::Dialling if !connected => WorkerState::Connecting,
            Phase::Dialling if !t.problems.is_empty() || drive_needs_someone => WorkerState::NeedsAttention,
            Phase::Dialling if !idle => WorkerState::Working,
            Phase::Dialling => WorkerState::Ready,
        };
        WorkerStatus {
            state,
            jobs: u32::try_from(jobs).unwrap_or(u32::MAX),
            paused: t.paused,
            draining: t.draining,
            connected,
            worker_version: Semver::this_build(),
            link: ProtocolRange::OURS,
            core: t.core.clone(),
            link_error: t.link_error,
            exit_code: match t.phase {
                Phase::Refused(code) => Some(code),
                Phase::Starting | Phase::Probing | Phase::NotEnrolled | Phase::Dialling => None,
            },
            problems: t.problems.clone(),
            optical,
            optical_on: self.inventory.is_some(),
            ffmpeg,
            makemkv_key: Some(makemkv_key),
            detected,
        }
    }
}

/// The program that runs the worker is gone: nothing can be told to it.
struct Gone;

struct Channel<W> {
    worker: Arc<Worker>,
    output: W,
    /// A hello was answered: requests are, and status events go out.
    greeted: bool,
    /// The status last told in an event.
    told: Option<WorkerStatus>,
    /// The look at the worker's health under way, at most one.
    health: Option<JoinHandle<Vec<ProblemCode>>>,
    /// The enrolment under way, with its request.
    enrolling: Option<(u64, oneshot::Receiver<EnrolAnswer>)>,
}

/// Serve one control channel until its input ends, its output fails or the
/// worker stops; the worker stops with it in every case, a panic too.
///
/// Every arm of the `select!` is cancel-safe: receiving from a channel,
/// waiting on a oneshot by reference, a `Notify` (whose permit is kept or
/// handed on), and a sleep to a fixed moment. What writes to the output
/// runs in no arm, only after one has won.
async fn serve<W: AsyncWrite + Unpin>(worker: Arc<Worker>, mut input: mpsc::Receiver<Zeroizing<Vec<u8>>>, output: W) {
    let _stops = worker.shutdown.clone().drop_guard();
    let (apart, at_least) = (worker.cfg.intervals.control_status, worker.cfg.intervals.heartbeat);
    let mut channel = Channel { worker: worker.clone(), output, greeted: false, told: None, health: None, enrolling: None };
    let mut frames = FrameReader::default();
    // Something may have changed since the last event; the soonest the next
    // may go; when to look without having been told of a change.
    let (mut dirty, mut soonest, mut latest) = (false, tokio::time::Instant::now(), tokio::time::Instant::now());
    'open: loop {
        let greeted = channel.greeted;
        tokio::select! {
            _ = worker.shutdown.cancelled() => break,
            chunk = input.recv() => {
                let Some(chunk) = chunk else {
                    worker.log.info(LOG, "the control channel closed: stopping");
                    break;
                };
                let mut rest: &[u8] = &chunk;
                while let Some(frame) = frames.next(&mut rest) {
                    if channel.answer(frame).await.is_err() || worker.shutdown.is_cancelled() {
                        break 'open;
                    }
                }
                if !greeted && channel.greeted {
                    // The first event follows the hello.
                    (dirty, soonest) = (true, tokio::time::Instant::now());
                }
            }
            (id, answer) = enrolled(&mut channel.enrolling) => {
                channel.enrolling = None;
                if channel.reply(Some(id), done_or(answer)).await.is_err() {
                    break;
                }
            }
            _ = worker.control.changed.notified(), if greeted && !dirty => dirty = true,
            _ = tokio::time::sleep_until(if dirty { soonest } else { latest }), if greeted => {
                dirty = false;
                if channel.tell_status().await.is_err() {
                    break;
                }
                let now = tokio::time::Instant::now();
                (soonest, latest) = (now + apart, now + at_least);
            }
        }
    }
    worker.shutdown.cancel();
    channel.farewell().await;
}

/// The answer to the enrolment under way; never, when none is.
async fn enrolled(under_way: &mut Option<(u64, oneshot::Receiver<EnrolAnswer>)>) -> (u64, EnrolAnswer) {
    match under_way {
        // The sender goes only with the worker.
        Some((id, answer)) => (*id, answer.await.unwrap_or_else(|_| Err(RefusalCode::Stopping.into()))),
        None => std::future::pending().await,
    }
}

fn done_or(r: Result<(), Refusal>) -> Message {
    match r {
        Ok(()) => Message::Done,
        Err(refusal) => Message::Refused { refusal },
    }
}

impl<W: AsyncWrite + Unpin> Channel<W> {
    /// Write one frame, whole. Once the worker stops, a write the program
    /// does not take is given [`FAREWELL`]; nothing is written after it.
    async fn reply(&mut self, id: Option<u64>, message: Message) -> Result<(), Gone> {
        let frame = match encode_reply(&Reply { id, message }) {
            Ok(frame) => frame,
            // Every message is bounded well inside a frame.
            Err(e @ (ControlError::Malformed | ControlError::TooLarge)) => {
                self.worker.log.error(LOG, format!("an answer could not be written: {e}"));
                return Err(Gone);
            }
        };
        let (output, shutdown) = (&mut self.output, &self.worker.shutdown);
        let write = async {
            output.write_all(&frame).await?;
            output.flush().await
        };
        let too_late = async {
            shutdown.cancelled().await;
            tokio::time::sleep(FAREWELL).await;
        };
        // Dropping the write may leave part of a frame behind: it is the
        // last thing done with the output.
        tokio::select! {
            r = write => r.map_err(|_| Gone),
            _ = too_late => Err(Gone),
        }
    }

    async fn refuse(&mut self, id: Option<u64>, refusal: impl Into<Refusal>) -> Result<(), Gone> {
        self.reply(id, Message::Refused { refusal: refusal.into() }).await
    }

    async fn answer(&mut self, frame: Frame) -> Result<(), Gone> {
        let body = match frame {
            Frame::Body(body) => body,
            Frame::TooLarge(_) => {
                return self.refuse(None, Refusal { limit: Some(MAX_FRAME as u64), ..RefusalCode::FrameTooLarge.into() }).await;
            }
        };
        let (id, request) = match decode_request(&body) {
            Ok(r) => r,
            Err(ControlError::Malformed | ControlError::TooLarge) => return self.refuse(request_id(&body), RefusalCode::Malformed).await,
        };
        drop(body);
        if !self.greeted && !matches!(request, Request::Hello { .. }) {
            return self.refuse(Some(id), RefusalCode::HelloFirst).await;
        }
        let message = match request {
            Request::Hello { protocol } => match negotiate(CONTROL_PROTOCOL, protocol) {
                Ok(speaks) => {
                    self.greeted = true;
                    Message::Hello { protocol: CONTROL_PROTOCOL, speaks, worker_version: Semver::this_build() }
                }
                Err(_) => Message::Refused { refusal: Refusal { protocol: Some(CONTROL_PROTOCOL), ..RefusalCode::ProtocolUnsupported.into() } },
            },
            Request::Status => Message::Status { status: Box::new(self.status().await) },
            Request::Pause => done_or(self.pause().await),
            Request::Resume => done_or(self.resume().await),
            Request::Drain => {
                self.worker.log.info(LOG, "draining: the jobs held go on and no new one is taken");
                self.worker.control.told.locked().draining = true;
                self.worker.taking_changed();
                Message::Done
            }
            Request::Enrol { enrolment, certificate } => match self.enrol(id, enrolment, certificate) {
                Ok(()) => return Ok(()),
                Err(code) => Message::Refused { refusal: code.into() },
            },
            Request::AnyCertificate => done_or(self.any_certificate().await),
            Request::ReadConfig => match self.read_config().await {
                Ok(settings) => Message::Config { settings: Box::new(settings) },
                Err(refusal) => Message::Refused { refusal },
            },
            Request::WriteConfig { settings } => match self.write_config(settings).await {
                Ok(changed) => Message::ConfigWritten { changed },
                Err(refusal) => Message::Refused { refusal },
            },
            Request::MakemkvKey { key } => done_or(self.makemkv_key(key).await),
            Request::Identity => match self.worker.own_key().await {
                Ok(key) => Message::Identity { key },
                Err(refusal) => Message::Refused { refusal },
            },
            Request::Stop => {
                self.worker.log.info(LOG, "told to stop on this machine");
                let r = self.reply(Some(id), Message::Done).await;
                self.worker.shutdown.cancel();
                return r;
            }
            Request::Unknown => Message::Refused { refusal: RefusalCode::UnknownRequest.into() },
        };
        self.reply(Some(id), message).await
    }

    /// Saved first: a pause that would not outlive a restart is refused.
    async fn pause(&mut self) -> Result<(), Refusal> {
        let w = &self.worker;
        w.save_paused(true).await?;
        w.log.info(LOG, "paused on this machine: the jobs held go on and no new one is taken");
        w.control.told.locked().paused = true;
        w.taking_changed();
        Ok(())
    }

    async fn resume(&mut self) -> Result<(), Refusal> {
        let w = &self.worker;
        let paused = w.control.told.locked().paused;
        if paused {
            w.save_paused(false).await?;
        }
        w.log.info(LOG, "resumed on this machine");
        {
            let mut t = w.control.told.locked();
            (t.paused, t.draining) = (false, false);
        }
        w.taking_changed();
        Ok(())
    }

    /// Hand the string to the run loop; its answer comes later.
    fn enrol(&mut self, id: u64, text: SecretText, certificate: CoreCertificate) -> Result<(), RefusalCode> {
        let w = &self.worker;
        // The run loop parses it again when it dials: only the text waits.
        match Enrolment::parse(text.expose()) {
            Some(mut e) => e.token.zeroize(),
            None => return Err(RefusalCode::EnrolmentMalformed),
        }
        if self.enrolling.is_some() {
            return Err(RefusalCode::EnrolmentUnderWay);
        }
        if w.links.current().is_some() && !w.held.locked().by_resource.is_empty() {
            return Err(RefusalCode::JobsHeld);
        }
        let answer = w.control.ask_enrolment(text, certificate).ok_or(RefusalCode::EnrolmentUnderWay)?;
        self.enrolling = Some((id, answer));
        Ok(())
    }

    /// Saved before the answer, for the core the worker is enrolled with.
    async fn any_certificate(&mut self) -> Result<(), Refusal> {
        // Its own end says which core that is.
        if self.enrolling.is_some() {
            return Err(RefusalCode::EnrolmentUnderWay.into());
        }
        let w = &self.worker;
        let dir = w.cfg.state.clone();
        let saved = tokio::task::spawn_blocking(move || state::take_any_certificate(&dir)).await;
        match saved.unwrap_or_else(|e| Err(e.into())) {
            Ok(state::CertificateChoice::Saved) => w.log.info(LOG, ANY_CERTIFICATE),
            Ok(state::CertificateChoice::Already) => {}
            Ok(state::CertificateChoice::NotEnrolled) => return Err(RefusalCode::NotEnrolled.into()),
            Err(e) => {
                w.log.error(LOG, format!("the choice of certificate could not be saved: {e:#}"));
                return Err(RefusalCode::StateUnusable.into());
            }
        }
        w.control.ask_redial();
        Ok(())
    }

    /// The key is applied before the answer; it is never told back.
    async fn makemkv_key(&mut self, text: Option<SecretText>) -> Result<(), Refusal> {
        let key = match text {
            Some(text) => Some(MakeMkvKey::parse(text.expose()).ok_or(RefusalCode::MakemkvKeyMalformed)?),
            None => None,
        };
        self.worker.own_makemkv_key(key).await?;
        self.worker.control.changed();
        Ok(())
    }

    /// The configuration file, and the flags that win over it.
    fn config(&self) -> Result<(PathBuf, config_file::Settings), Refusal> {
        match &self.worker.cfg.control {
            Some(ControlConfig { config_file: Some(file), flags }) => Ok((file.clone(), flags.clone())),
            Some(ControlConfig { config_file: None, .. }) | None => Err(RefusalCode::NoConfigFile.into()),
        }
    }

    async fn read_config(&mut self) -> Result<ConfigSettings, Refusal> {
        let (file, _) = self.config()?;
        let read = tokio::task::spawn_blocking(move || config_file::read(&file)).await;
        match read.unwrap_or(Err(ConfigError::Unreadable(std::io::ErrorKind::Other))) {
            Ok(settings) => Ok(config_file::spoken(&settings)),
            Err(e) => Err(file_refused(&e)),
        }
    }

    async fn write_config(&mut self, settings: Box<ConfigSettings>) -> Result<Vec<ConfigChange>, Refusal> {
        let (file, flags) = self.config()?;
        let written = tokio::task::spawn_blocking(move || config_file::write(&file, &flags, &settings)).await;
        match written.unwrap_or(Err(WriteError::NotWritten(std::io::ErrorKind::Other))) {
            Ok(changed) => {
                if !changed.is_empty() {
                    self.worker.log.info(LOG, "the configuration file was replaced on this machine");
                }
                Ok(changed)
            }
            Err(WriteError::File(e)) => Err(file_refused(&e)),
            Err(WriteError::Settings(e)) => Err(Refusal { config: Some(config_file::fault(&e, false)), ..RefusalCode::ConfigRefused.into() }),
            Err(WriteError::NotWritten(kind)) => {
                self.worker.log.warn(LOG, format!("the configuration file could not be written: {kind}"));
                Err(Refusal { io: Some(kind.into()), ..RefusalCode::ConfigNotWritten.into() })
            }
        }
    }

    /// The status now, with a fresh look at the worker's health unless that
    /// takes too long.
    async fn status(&mut self) -> WorkerStatus {
        // One that ended after its wait was over looked too early.
        if self.health.as_ref().is_some_and(JoinHandle::is_finished) {
            self.health = None;
        }
        let worker = &self.worker;
        let look = self.health.get_or_insert_with(|| {
            let worker = worker.clone();
            tokio::spawn(async move { worker.status().await.health.into_iter().map(|p| p.code).collect() })
        });
        if let Ok(looked) = tokio::time::timeout(HEALTH_WAIT, look).await {
            self.health = None;
            if let Ok(mut problems) = looked {
                // The state says these two.
                problems.retain(|p| !matches!(p, ProblemCode::Probing | ProblemCode::Paused));
                self.worker.control.told.locked().problems = problems;
            }
        }
        self.worker.worker_status()
    }

    /// Send the status as an event when it is not the one last sent.
    async fn tell_status(&mut self) -> Result<(), Gone> {
        let status = self.status().await;
        self.send_status(status).await
    }

    async fn send_status(&mut self, status: WorkerStatus) -> Result<(), Gone> {
        if self.told.as_ref() == Some(&status) {
            return Ok(());
        }
        self.told = Some(status.clone());
        self.reply(None, Message::Status { status: Box::new(status) }).await
    }

    /// The worker stops: an enrolment under way is answered, and the last
    /// event says so.
    async fn farewell(&mut self) {
        if let Some(look) = self.health.take() {
            look.abort();
        }
        if let Some((id, mut answer)) = self.enrolling.take() {
            let answer = answer.try_recv().unwrap_or_else(|_| Err(RefusalCode::Stopping.into()));
            if self.reply(Some(id), done_or(answer)).await.is_err() {
                return;
            }
        }
        if self.greeted {
            let status = self.worker.worker_status();
            let _ = self.send_status(status).await;
        }
    }
}

/// The refusal of the file as it is.
fn file_refused(e: &ConfigError) -> Refusal {
    let io = match e {
        ConfigError::Unreadable(kind) => Some((*kind).into()),
        _ => None,
    };
    Refusal { config: Some(config_file::fault(e, true)), io, ..RefusalCode::ConfigRefused.into() }
}
