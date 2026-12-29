//! The worker binary started and run by a program on its own machine, as a
//! tray app does: `--control-stdio`, with that program's requests on the
//! worker's standard input and its answers on standard output, while the
//! worker dials the reference core.
#![cfg(unix)]

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use bytes::Bytes;
use scryer_transcode_command::{PassSpec, SideTrack, Source, SourceFormat};
use scryer_transcode_link::ErrorKind;
use scryer_transcode_link::checkin::ProblemCode;
use scryer_transcode_link::control::{
    CONTROL_PROTOCOL, ConfigCause, ConfigChange, ConfigKey, ConfigSettings, Frame, FrameReader, LinkCause, MAX_FRAME, Message, Refusal, RefusalCode, Request,
    SecretText, TakesEffect, WorkerState, WorkerStatus, decode_reply, encode_request,
};
use scryer_transcode_link::crypto::unhex;
use scryer_transcode_link::enrol::{CoreAddress, CoreCertificate, Enrolment};
use scryer_transcode_link::exit;
use scryer_transcode_link::messages::{Notice, PassEnd, PassReport, PrefetchUnit, Push};
use scryer_transcode_link::version::ProtocolRange;
use scryer_transcode_link::web_tls::self_signed;
use scryer_transcode_link::{Identity, crc64};
use scryer_transcode_testcore::fixture::temp;
use scryer_transcode_testcore::server::{Event, TestCore};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// A failure bound only; a correct run never comes near it.
const LIMIT: Duration = Duration::from_secs(180);

/// Answers the worker's probes as a Scryer build with the software
/// encoders. A pass (first argument `-nostdin`) writes `running`, waits
/// while `hold` exists, and writes a few bytes to standard output.
fn fake_ffmpeg(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let d = dir.display();
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "-nostdin" ]; then
  : > '{d}/running'
  while [ -e '{d}/hold' ]; do sleep 0.05; done
  printf 'side stream'
  exit 0
fi
case "$*" in
"-hide_banner -version") cat <<'EOT'
ffmpeg version n9.1-scryer.2-scryer Copyright (c) 2000-2026 the FFmpeg developers
configuration: --enable-gpl --enable-libsvtav1 --enable-libx265
EOT
;;
"-hide_banner -encoders") cat <<'EOT'
Encoders:
 ------
 V....D libsvtav1            SVT-AV1(Scalable Video Technology for AV1) encoder (codec av1)
 V....D libx265              libx265 H.265 / HEVC (codec hevc)
EOT
;;
"-hide_banner -hwaccels") printf 'Hardware acceleration methods:\n\n' ;;
*) exit 1 ;;
esac
"#
    );
    let p = dir.join("ffmpeg");
    std::fs::write(&p, script).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

/// The worker's arguments but its control flag.
fn command(dir: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_scryer-transcode-worker"));
    c.arg("--state").arg(dir.join("state")).arg("--scratch").arg(dir.join("scratch")).arg("--ffmpeg").arg(dir.join("ffmpeg"));
    c.args(["--scratch-floor-gib", "0", "--cache-mib", "1", "--no-nice", "--no-optical", "--log-level", "trace"]);
    c.stdin(Stdio::piped()).stdout(Stdio::piped()).kill_on_drop(true);
    c
}

/// The program that runs the worker.
struct Tray {
    child: Child,
    input: Option<ChildStdin>,
    output: ChildStdout,
    frames: FrameReader,
    unread: Vec<u8>,
    next_id: u64,
    /// Answers that came before the one waited for.
    answers: HashMap<u64, Message>,
    /// Refusals that name no request.
    nameless: Vec<Refusal>,
    /// The status last told in an event.
    status: Option<WorkerStatus>,
    log: PathBuf,
}

impl Tray {
    /// Start the worker, its log going to `log` in `dir` after what is
    /// there.
    fn start(dir: &Path, more: &[&OsStr]) -> Self {
        let log = dir.join("log");
        let to = std::fs::OpenOptions::new().create(true).append(true).open(&log).unwrap();
        let mut child = command(dir).arg("--control-stdio").args(more).stderr(to).spawn().expect("the worker starts");
        let (input, output) = (child.stdin.take(), child.stdout.take().unwrap());
        Self {
            child,
            input,
            output,
            frames: FrameReader::default(),
            unread: Vec::new(),
            next_id: 1,
            answers: HashMap::new(),
            nameless: Vec::new(),
            status: None,
            log,
        }
    }

    /// [`Self::start`], and the hello.
    async fn greeted(dir: &Path, more: &[&OsStr]) -> Self {
        let mut t = Self::start(dir, more);
        let hello = t.ask(Request::Hello { protocol: CONTROL_PROTOCOL }).await;
        assert!(matches!(hello, Message::Hello { speaks: 1, protocol: CONTROL_PROTOCOL, .. }), "{hello:?}");
        t
    }

    async fn write(&mut self, bytes: &[u8]) {
        let input = self.input.as_mut().unwrap();
        tokio::time::timeout(LIMIT, input.write_all(bytes)).await.expect("the worker reads").unwrap();
    }

    async fn send(&mut self, request: Request) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.write(&encode_request(id, &request).unwrap()).await;
        id
    }

    /// Take in one message; `false` at the end of the channel.
    async fn read(&mut self) -> bool {
        loop {
            let mut rest = self.unread.as_slice();
            let frame = self.frames.next(&mut rest);
            self.unread = rest.to_vec();
            if let Some(frame) = frame {
                let Frame::Body(body) = frame else { panic!("a frame past the limit from the worker") };
                let reply = decode_reply(&body).unwrap();
                match (reply.id, reply.message) {
                    (Some(id), message) => assert!(self.answers.insert(id, message).is_none(), "request {id} answered twice"),
                    (None, Message::Status { status }) => {
                        assert_ne!(self.status.as_ref(), Some(status.as_ref()), "an event that says nothing new");
                        self.status = Some(*status);
                    }
                    (None, Message::Refused { refusal }) => self.nameless.push(refusal),
                    (None, other) => panic!("an event that is no status: {other:?}"),
                }
                return true;
            }
            let mut buf = vec![0; 4096];
            let n = tokio::time::timeout(LIMIT, self.output.read(&mut buf)).await.expect("the worker says something").unwrap();
            if n == 0 {
                return false;
            }
            buf.truncate(n);
            self.unread = buf;
        }
    }

    async fn answer(&mut self, id: u64) -> Message {
        loop {
            if let Some(m) = self.answers.remove(&id) {
                return m;
            }
            assert!(self.read().await, "the channel ended before request {id} was answered");
        }
    }

    async fn ask(&mut self, request: Request) -> Message {
        let id = self.send(request).await;
        self.answer(id).await
    }

    async fn refused(&mut self, request: Request) -> Refusal {
        match self.ask(request).await {
            Message::Refused { refusal } => refusal,
            other => panic!("not refused: {other:?}"),
        }
    }

    /// The status events until one is in `state`.
    async fn until(&mut self, state: WorkerState) -> WorkerStatus {
        loop {
            if let Some(s) = self.status.as_ref().filter(|s| s.state == state) {
                return s.clone();
            }
            assert!(self.read().await, "the channel ended before {state:?}; last: {:?}", self.status);
        }
    }

    /// Read to the end of the channel and wait for the worker's end.
    async fn ends(&mut self) {
        while self.read().await {}
        assert_eq!(self.status.as_ref().map(|s| s.state), Some(WorkerState::Stopping), "the last event says so");
        let status = tokio::time::timeout(LIMIT, self.child.wait()).await.expect("the worker ends").unwrap();
        assert!(status.success(), "{status:?}");
    }

    async fn stop(&mut self) {
        assert_eq!(self.ask(Request::Stop).await, Message::Done);
        self.ends().await;
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap()
    }
}

fn enrol(text: String) -> Request {
    enrol_with(text, CoreCertificate::Trusted)
}

fn enrol_with(text: String, certificate: CoreCertificate) -> Request {
    Request::Enrol { enrolment: SecretText::new(text), certificate }
}

/// A server on this computer that takes TLS with a certificate it signed
/// itself, for another name, and passes what is inside on to `core`'s web
/// address.
async fn self_signed_front(core: &TestCore) -> CoreAddress {
    let web = core.web("/base").await.unwrap();
    let (certificate, key) = self_signed::certificate();
    let acceptor = tokio_rustls::TlsAcceptor::from(self_signed::server(certificate, &key));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let (acceptor, web) = (acceptor.clone(), web.clone());
            tokio::spawn(async move {
                // A worker that does not take the certificate ends here.
                let Ok(mut outer) = acceptor.accept(tcp).await else { return };
                let mut inner = TcpStream::connect((web.host(), web.port())).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut outer, &mut inner).await;
            });
        }
    });
    format!("https://{at}/base").parse().unwrap()
}

fn core_file(dir: &Path) -> PathBuf {
    dir.join("state/core.json")
}

/// The saved choice, as the file has it.
fn takes_any(dir: &Path) -> bool {
    let core: serde_json::Value = serde_json::from_slice(&std::fs::read(core_file(dir)).unwrap()).unwrap();
    core.get("any_certificate").is_some_and(|v| v == true)
}

fn plain(code: RefusalCode) -> Refusal {
    code.into()
}

async fn push_job(core: &TestCore, job: &str) {
    let data = Bytes::from_static(b"not really matroska, the stand-in never reads it");
    let handle = format!("src-{job}");
    core.add_source(&handle, data.clone());
    let unit = PrefetchUnit { index: 0, len: data.len() as u32, crc: crc64(&data) };
    let push = Push::Job {
        title: None,
        kept: None,
        resource: None,
        drive: None,
        job: job.into(),
        handle,
        size: data.len() as u64,
        prefetch: vec![unit],
        slice_units: Some(4),
    };
    core.push(&push, &data).await.unwrap();
}

async fn push_pass(core: &TestCore, job: &str) {
    let spec = PassSpec {
        threads: None,
        source: Some(Source { format: SourceFormat::Matroska, seek_cs: 0, probe: None, video_codec: None }),
        disc_read: None,
        title_read: None,
        range_read: None,
        stills: None,
        preview_clip: None,
        menu_text: None,
        video: None,
        tracks: vec![SideTrack::copy(0)],
        attachments: false,
        covers: false,
        kind: Default::default(),
        audio_arguments: Vec::new(),
        length_us: None,
        compare: None,
    };
    let push = Push::Pass {
        menu_language: None,
        early_previews: false,
        title: None,
        job: job.into(),
        run: 0,
        spec: Box::new(spec),
        keep_from: None,
        mapped: None,
        resume: None,
    };
    core.push(&push, &[]).await.unwrap();
}

async fn report_of(core: &TestCore, of: &str) -> Box<PassReport> {
    core.wait_for(LIMIT, |e| match e {
        Event::Report { job, report, .. } if job == of => Some(report),
        Event::Parked { report, .. } => panic!("a job was parked: {report:?}"),
        _ => None,
    })
    .await
    .expect("a report")
}

/// Wait for `path`, which the stand-in ffmpeg makes.
async fn made(path: &Path) {
    tokio::time::timeout(LIMIT, async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the stand-in ffmpeg started");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_waits_for_its_enrolment_and_enrols_over_the_channel() {
    let dir = temp("control-enrol");
    fake_ffmpeg(&dir);
    let core = TestCore::start().await.unwrap();
    let mut tray = Tray::greeted(&dir, &[]).await;
    let status = tray.until(WorkerState::NotEnrolled).await;
    assert!(!status.connected && status.core.is_none() && status.link_error.is_none());
    assert_eq!(status.link, ProtocolRange::OURS);
    let detected = status.detected.expect("the probes ended before");
    assert_eq!(detected.software_encoders, ["libsvtav1", "libx265"]);
    assert!(detected.hardware.is_empty() && !detected.features.is_empty(), "{detected:?}");

    assert_eq!(tray.refused(enrol("synthetic-not-an-enrolment".into())).await, plain(RefusalCode::EnrolmentMalformed));
    let good = Enrolment::parse(&core.enrolment()).unwrap();
    let wrong = Enrolment { token: "synthetic-wrong-token".into(), ..good.clone() };
    let refusal = tray.refused(enrol(wrong.encode())).await;
    assert_eq!(refusal, Refusal { link: Some(LinkCause::Known(ErrorKind::TokenUnknown)), ..plain(RefusalCode::EnrolmentFailed) });
    let status = tray.until(WorkerState::NotEnrolled).await;
    assert!(status.core.is_none());

    assert_eq!(tray.ask(enrol(good.encode())).await, Message::Done);
    let status = tray.until(WorkerState::Ready).await;
    assert!(status.connected && status.link_error.is_none() && status.problems.is_empty());
    let told = status.core.expect("the core dialled");
    assert_eq!((told.address, told.link), (good.address.to_string(), Some(ProtocolRange::OURS)));
    match tray.ask(Request::Status).await {
        Message::Status { status } => assert_eq!(status.state, WorkerState::Ready),
        other => panic!("no status: {other:?}"),
    }
    tray.stop().await;

    // The enrolment is kept, its string is not.
    let mut tray = Tray::greeted(&dir, &[]).await;
    tray.until(WorkerState::Ready).await;
    tray.stop().await;
    let log = tray.log();
    assert!(log.contains("enrolled as worker"), "the log is the worker's: {log}");
    for secret in [good.token.as_str(), "synthetic-wrong-token", "synthetic-not-an-enrolment"] {
        assert!(!log.contains(secret), "a secret in the log: {log}");
    }
    for file in std::fs::read_dir(dir.join("state")).unwrap() {
        let held = std::fs::read(file.unwrap().path()).unwrap_or_default();
        assert!(!held.windows(good.token.len()).any(|w| w == good.token.as_bytes()), "a token in the state folder");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn any_certificate_is_taken_once_told_and_is_kept() {
    let dir = temp("control-certificate");
    fake_ffmpeg(&dir);
    let core = TestCore::start().await.unwrap();
    let text = core.enrolment_at(self_signed_front(&core).await);
    let untrusted = Some(LinkCause::Known(ErrorKind::TlsCertificate));
    let mut tray = Tray::greeted(&dir, &[]).await;
    tray.until(WorkerState::NotEnrolled).await;
    assert_eq!(tray.refused(Request::AnyCertificate).await, plain(RefusalCode::NotEnrolled));
    assert_eq!(tray.refused(enrol(text.clone())).await, Refusal { link: untrusted, ..plain(RefusalCode::EnrolmentFailed) });
    assert_eq!(core.web_links(), 0);
    assert_eq!(tray.ask(enrol_with(text, CoreCertificate::Any)).await, Message::Done);
    tray.until(WorkerState::Ready).await;
    assert_eq!(core.web_links(), 1);
    tray.stop().await;
    assert!(takes_any(&dir));

    // Kept for the next start.
    let mut tray = Tray::greeted(&dir, &[]).await;
    tray.until(WorkerState::Ready).await;
    tray.stop().await;

    // An enrolment without the choice, whose server's certificate is not
    // trusted (any more): it is made for it alone.
    let mut saved: serde_json::Value = serde_json::from_slice(&std::fs::read(core_file(&dir)).unwrap()).unwrap();
    saved.as_object_mut().unwrap().remove("any_certificate");
    std::fs::write(core_file(&dir), saved.to_string()).unwrap();
    let mut tray = Tray::greeted(&dir, &[]).await;
    while tray.until(WorkerState::Connecting).await.link_error != untrusted {
        assert!(tray.read().await);
    }
    assert_eq!(tray.ask(Request::AnyCertificate).await, Message::Done);
    assert!(takes_any(&dir));
    tray.until(WorkerState::Ready).await;
    tray.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Start the worker by its flags alone; wait for a line of its log with all
/// of `parts`, and end it.
async fn logs(dir: &Path, more: &[&OsStr], parts: &[&str]) {
    let mut child = command(dir).args(more).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let said = async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if parts.iter().all(|part| line.contains(part)) {
                return;
            }
        }
        panic!("ended without a line with {parts:?}");
    };
    tokio::time::timeout(LIMIT, said).await.expect("the line comes");
    child.kill().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_without_a_program_names_the_flag_that_takes_any_certificate() {
    let dir = temp("flag-certificate");
    fake_ffmpeg(&dir);
    let core = TestCore::start().await.unwrap();
    let file = dir.join("enrolment");
    std::fs::write(&file, core.enrolment_at(self_signed_front(&core).await)).unwrap();
    let (flag, anyway) = ("--core-any-certificate", OsStr::new("--core-any-certificate"));
    let enrolling = [OsStr::new("--enrol-file"), file.as_os_str()];
    logs(&dir, &enrolling, &["link down", flag, "LINK_TLS_CERTIFICATE"]).await;
    assert!(!core_file(&dir).exists());
    logs(&dir, &[enrolling[0], enrolling[1], anyway], &["any certificate is taken"]).await;
    assert!(takes_any(&dir));

    // The worker is enrolled, and the choice is made afterwards.
    let mut saved: serde_json::Value = serde_json::from_slice(&std::fs::read(core_file(&dir)).unwrap()).unwrap();
    saved.as_object_mut().unwrap().remove("any_certificate");
    std::fs::write(core_file(&dir), saved.to_string()).unwrap();
    logs(&dir, &[], &["link down", flag, "LINK_TLS_CERTIFICATE"]).await;
    logs(&dir, &[anyway], &["any certificate is taken"]).await;
    assert!(takes_any(&dir));
    // Kept without the flag.
    let before = core.web_links();
    let mut child = command(&dir).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    core.wait_for(LIMIT, |e| (matches!(e, Event::CheckIn(_)) && core.web_links() > before).then_some(())).await.expect("it links");
    child.kill().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The key of the worker, as its own file has it.
fn saved_key(dir: &Path) -> String {
    let seed = std::fs::read_to_string(dir.join("state/worker.key")).unwrap();
    Identity::from_seed(unhex(seed.trim()).unwrap().try_into().unwrap()).fingerprint()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_tells_its_key_at_once_and_keeps_it() {
    let dir = temp("control-identity");
    fake_ffmpeg(&dir);
    // Asked right after the hello: its probes may still run and nothing was
    // dialled yet.
    let mut tray = Tray::greeted(&dir, &[]).await;
    let first = tray.ask(Request::Identity).await;
    assert_eq!(first, Message::Identity { key: saved_key(&dir) });
    tray.until(WorkerState::NotEnrolled).await;
    assert_eq!(tray.ask(Request::Identity).await, first);
    let core = TestCore::start().await.unwrap();
    assert_eq!(tray.ask(enrol(core.enrolment())).await, Message::Done);
    tray.until(WorkerState::Ready).await;
    tray.stop().await;

    let mut tray = Tray::greeted(&dir, &[]).await;
    assert_eq!(tray.ask(Request::Identity).await, first);
    assert_eq!(first, Message::Identity { key: saved_key(&dir) });
    tray.until(WorkerState::Ready).await;
    tray.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_enrolment_runs_at_a_time_and_a_stop_answers_it() {
    let dir = temp("control-enrol-twice");
    fake_ffmpeg(&dir);
    // Takes the connection and never says a word.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let text = Enrolment { address: silent.local_addr().unwrap().into(), fingerprint: "ab".repeat(32), token: "synthetic-token".into() }.encode();
    let mut tray = Tray::greeted(&dir, &[]).await;
    let first = tray.send(enrol(text.clone())).await;
    assert_eq!(tray.refused(enrol(text)).await, plain(RefusalCode::EnrolmentUnderWay));
    assert_eq!(tray.ask(Request::Stop).await, Message::Done);
    assert_eq!(tray.answer(first).await, Message::Refused { refusal: plain(RefusalCode::Stopping) });
    drop(silent);
    tray.ends().await;
    assert!(!tray.log().contains("synthetic-token"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_worker_refuses_jobs_until_it_is_resumed_also_after_a_restart() {
    let dir = temp("control-pause");
    fake_ffmpeg(&dir);
    let core = TestCore::start().await.unwrap();
    let mut tray = Tray::greeted(&dir, &[]).await;
    assert_eq!(tray.ask(enrol(core.enrolment())).await, Message::Done);
    tray.until(WorkerState::Ready).await;

    assert_eq!(tray.ask(Request::Pause).await, Message::Done);
    let status = tray.until(WorkerState::Paused).await;
    assert!(status.paused && !status.draining && status.connected && status.problems.is_empty());
    let says_paused = |e| match e {
        Event::CheckIn(c) => c.status.health.iter().any(|p| p.code == ProblemCode::Paused).then_some(()),
        _ => None,
    };
    let refuses = |of: &'static str| {
        move |e| match e {
            Event::Notice(Notice::JobRefused { job, .. }) if job == of => Some(()),
            _ => None,
        }
    };
    core.wait_for(LIMIT, says_paused).await.expect("a check-in says the worker is paused");
    push_job(&core, "job-1").await;
    core.wait_for(LIMIT, refuses("job-1")).await.expect("the job is refused");
    tray.stop().await;

    let mut tray = Tray::greeted(&dir, &[]).await;
    tray.until(WorkerState::Paused).await;
    core.wait_for(LIMIT, says_paused).await.expect("the first check-in says the worker is paused");
    // The status is told connected once pushes are read.
    while !tray.status.as_ref().unwrap().connected {
        assert!(tray.read().await);
    }
    push_job(&core, "job-2").await;
    core.wait_for(LIMIT, refuses("job-2")).await.expect("the job is refused after a restart");

    assert_eq!(tray.ask(Request::Resume).await, Message::Done);
    tray.until(WorkerState::Ready).await;
    push_job(&core, "job-3").await;
    core.wait_taken(LIMIT, "job-3").await.expect("the job is taken");
    push_pass(&core, "job-3").await;
    let report = report_of(&core, "job-3").await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    tray.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drain_ends_with_the_running_job_and_a_resume_ends_the_drain() {
    let dir = temp("control-drain");
    fake_ffmpeg(&dir);
    std::fs::write(dir.join("hold"), b"").unwrap();
    let core = TestCore::start().await.unwrap();
    let mut tray = Tray::greeted(&dir, &[]).await;
    assert_eq!(tray.ask(enrol(core.enrolment())).await, Message::Done);
    tray.until(WorkerState::Ready).await;
    push_job(&core, "job-1").await;
    core.wait_taken(LIMIT, "job-1").await.expect("the job is taken");
    push_pass(&core, "job-1").await;
    made(&dir.join("running")).await;
    assert_eq!(tray.until(WorkerState::Working).await.jobs, 1);

    assert_eq!(tray.ask(Request::Drain).await, Message::Done);
    let status = tray.until(WorkerState::Draining).await;
    assert!(status.draining && !status.paused && status.jobs == 1);
    assert_eq!(tray.refused(enrol(core.enrolment())).await, plain(RefusalCode::JobsHeld));
    std::fs::remove_file(dir.join("hold")).unwrap();
    let report = report_of(&core, "job-1").await;
    assert_eq!(report.end, PassEnd::PassDone, "the running job goes on to its end: {}", report.detail);
    assert_eq!(tray.until(WorkerState::Drained).await.jobs, 0);
    push_job(&core, "job-2").await;
    let refused = |e| match e {
        Event::Notice(Notice::JobRefused { job, .. }) if job == "job-2" => Some(()),
        _ => None,
    };
    core.wait_for(LIMIT, refused).await.expect("a drained worker takes no job");

    assert_eq!(tray.ask(Request::Resume).await, Message::Done);
    tray.until(WorkerState::Ready).await;
    // A drain is of this process only.
    assert_eq!(tray.ask(Request::Drain).await, Message::Done);
    tray.until(WorkerState::Drained).await;
    tray.stop().await;
    let mut tray = Tray::greeted(&dir, &[]).await;
    assert!(!tray.until(WorkerState::Ready).await.draining);
    tray.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_the_worker_cannot_read_is_refused_and_the_closed_pipe_ends_it() {
    let dir = temp("control-refusals");
    fake_ffmpeg(&dir);
    let mut tray = Tray::start(&dir, &[]);
    assert_eq!(tray.refused(Request::Status).await, plain(RefusalCode::HelloFirst));
    let later = ProtocolRange { current: CONTROL_PROTOCOL.current + 2, min: CONTROL_PROTOCOL.current + 1 };
    let refusal = tray.refused(Request::Hello { protocol: later }).await;
    assert_eq!(refusal, Refusal { protocol: Some(CONTROL_PROTOCOL), ..plain(RefusalCode::ProtocolUnsupported) });
    assert!(tray.status.is_none(), "no event before the hello");
    let hello = tray.ask(Request::Hello { protocol: ProtocolRange { min: 1, ..later } }).await;
    assert!(matches!(hello, Message::Hello { speaks: 1, .. }), "{hello:?}");

    let raw = |json: &[u8]| [&(json.len() as u32).to_be_bytes()[..], json].concat();
    let unknown = raw(br#"{"id":900,"request":"synthetic_later_request","with":[1]}"#);
    tray.write(&unknown).await;
    assert_eq!(tray.answer(900).await, Message::Refused { refusal: plain(RefusalCode::UnknownRequest) });
    let lacking = raw(br#"{"id":901,"request":"enrol"}"#);
    tray.write(&lacking).await;
    assert_eq!(tray.answer(901).await, Message::Refused { refusal: plain(RefusalCode::Malformed) });
    // Neither of these names a request; the one after them is answered.
    let garbage = raw(b"synthetic garbage");
    tray.write(&garbage).await;
    let mut long = vec![b'x'; 4 + MAX_FRAME + 1];
    long[..4].copy_from_slice(&(MAX_FRAME as u32 + 1).to_be_bytes());
    tray.write(&long).await;
    assert_eq!(tray.refused(Request::ReadConfig).await, plain(RefusalCode::NoConfigFile));
    let too_long = Refusal { limit: Some(MAX_FRAME as u64), ..plain(RefusalCode::FrameTooLarge) };
    assert_eq!(tray.nameless, [plain(RefusalCode::Malformed), too_long]);
    tray.until(WorkerState::NotEnrolled).await;

    drop(tray.input.take());
    tray.ends().await;
    assert!(!tray.log().contains("synthetic garbage"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_configuration_file_is_read_and_replaced_over_the_channel() {
    let dir = temp("control-config");
    fake_ffmpeg(&dir);
    let file = dir.join("worker.toml");
    std::fs::write(&file, "version = 1\nname = 'box-1'\n").unwrap();
    let mut tray = Tray::greeted(&dir, &["--config".as_ref(), file.as_os_str()]).await;
    let had = ConfigSettings { name: Some("box-1".into()), ..ConfigSettings::default() };
    assert_eq!(tray.ask(Request::ReadConfig).await, Message::Config { settings: Box::new(had) });

    let wanted = ConfigSettings { name: Some("box-2".into()), cache_mib: Some(64), ..ConfigSettings::default() };
    let changed = vec![
        ConfigChange { key: ConfigKey::Name, takes_effect: TakesEffect::NextStart },
        // The worker was started with this one's flag.
        ConfigChange { key: ConfigKey::CacheMib, takes_effect: TakesEffect::FlagWins },
    ];
    assert_eq!(tray.ask(Request::WriteConfig { settings: Box::new(wanted.clone()) }).await, Message::ConfigWritten { changed });
    assert_eq!(tray.ask(Request::ReadConfig).await, Message::Config { settings: Box::new(wanted) });

    let before = std::fs::read(&file).unwrap();
    let bad = ConfigSettings { name: Some("has/slash".into()), ..ConfigSettings::default() };
    let refusal = tray.refused(Request::WriteConfig { settings: Box::new(bad) }).await;
    let fault = refusal.config.expect("why");
    assert_eq!((refusal.code, fault.code, fault.key), (RefusalCode::ConfigRefused, ConfigCause::OutOfRange, Some(ConfigKey::Name)));
    let secret = br#"{"id":900,"request":"write_config","settings":{"makemkv_key":"synthetic-secret"}}"#;
    tray.write(&[&(secret.len() as u32).to_be_bytes()[..], secret].concat()).await;
    match tray.answer(900).await {
        Message::Refused { refusal } => assert_eq!(refusal.config.map(|c| c.code), Some(ConfigCause::SecretInFile)),
        other => panic!("not refused: {other:?}"),
    }
    assert_eq!(std::fs::read(&file).unwrap(), before);
    tray.stop().await;
    assert!(!tray.log().contains("synthetic-secret"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_the_flag_a_worker_with_no_enrolment_still_ends_with_its_code() {
    let dir = temp("control-plain");
    fake_ffmpeg(&dir);
    let output = tokio::time::timeout(LIMIT, command(&dir).stderr(Stdio::null()).output()).await.expect("the worker ends").unwrap();
    assert_eq!(output.status.code(), Some(exit::NOT_ENROLLED.into()));
    assert!(output.stdout.is_empty());
    let both = ["--control-stdio", "--link-stdio", "--core-fingerprint", "ab"];
    let output = tokio::time::timeout(LIMIT, command(&dir).args(both).stderr(Stdio::piped()).output()).await.expect("the worker ends").unwrap();
    assert_eq!(output.status.code(), Some(exit::USAGE.into()));
    assert!(output.stdout.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}
