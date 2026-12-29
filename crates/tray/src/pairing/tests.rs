use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::thread::JoinHandle;

use rustls::{ServerConfig, ServerConnection, StreamOwned};
use scryer_transcode_link::web_tls::self_signed;
use serde_json::{Value, json};

use super::*;
use crate::words::Locale;

/// A failure bound only.
const LIMIT: Duration = Duration::from_secs(120);
const QUICK: Rests = Rests { waits: Duration::ZERO, starts: Duration::ZERO, failure: Duration::ZERO, confirm: LIMIT };
const WORKER: [u8; 32] = [0x11; 32];
const CORE: [u8; 32] = [0x22; 32];
const CORE_NONCE: [u8; 32] = [0x33; 32];

/// Status, head lines and body.
type Answer = (u16, &'static str, String);

fn ok(body: Value) -> Answer {
    (200, "", body.to_string())
}

fn refusal(status: u16, code: &str) -> Answer {
    (status, "", json!({ "code": code, "message": "words that say something else" }).to_string())
}

/// A stand-in for Scryer on this computer, one call a connection.
struct Standin {
    at: SocketAddr,
    over: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Standin {
    /// `answer` is given the path and the body of each call.
    fn new(answer: impl FnMut(&str, Value) -> Answer + Send + 'static) -> Self {
        Self::over(None, answer)
    }

    /// Over HTTPS, with a certificate it signed itself.
    fn self_signed(answer: impl FnMut(&str, Value) -> Answer + Send + 'static) -> Self {
        let (certificate, key) = self_signed::certificate();
        Self::over(Some(self_signed::server(certificate, &key)), answer)
    }

    fn over(tls: Option<Arc<ServerConfig>>, mut answer: impl FnMut(&str, Value) -> Answer + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = listener.local_addr().unwrap();
        let over = Arc::new(AtomicBool::new(false));
        let ends = over.clone();
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if ends.load(Ordering::SeqCst) {
                    return;
                }
                // A client that went away is no concern of the server's.
                let stream = stream.unwrap();
                stream.set_read_timeout(Some(LIMIT)).unwrap();
                let _ = match &tls {
                    None => serve(stream, &mut answer),
                    Some(tls) => serve(StreamOwned::new(ServerConnection::new(tls.clone()).unwrap(), stream), &mut answer),
                };
            }
        });
        Self { at, over, thread: Some(thread) }
    }

    fn typed(&self) -> String {
        self.at.to_string()
    }
}

impl Drop for Standin {
    fn drop(&mut self) {
        self.over.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.at);
        let ended = self.thread.take().unwrap().join();
        if !std::thread::panicking() {
            ended.unwrap();
        }
    }
}

fn serve(stream: impl Read + Write, answer: &mut impl FnMut(&str, Value) -> Answer) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    // The start of a TLS handshake: this server speaks none.
    if reader.fill_buf()?.first() != Some(&b'P') {
        return Ok(());
    }
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let path = first.split(' ').nth(1).unwrap_or_default().to_string();
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let line = line.trim_end().to_ascii_lowercase();
        if line.is_empty() {
            break;
        }
        if let Some(value) = line.strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let (status, head, body) = answer(&path, serde_json::from_slice(&body).unwrap());
    let stream = reader.get_mut();
    write!(stream, "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n{head}\r\n{body}", body.len())?;
    stream.flush()
}

/// A Scryer that keeps to the exchange, with these answers to the waits.
struct Scryer {
    waits: std::vec::IntoIter<Answer>,
    started: usize,
    commitment: String,
    codes: std::sync::mpsc::Sender<Code>,
}

impl Scryer {
    fn new(waits: Vec<Answer>) -> (Self, Receiver<Code>) {
        let (codes, shown) = channel();
        (Self { waits: waits.into_iter(), started: 0, commitment: String::new(), codes }, shown)
    }

    fn answer(&mut self, path: &str, body: Value) -> Answer {
        let path = path.strip_prefix("/api/transcode/pairing").unwrap();
        if path.is_empty() {
            assert_eq!(body["protocol"], 1);
            assert_eq!(body["name"], "Attic");
            assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
            assert!(["windows", "macos", "linux"].contains(&body["platform"].as_str().unwrap()));
            assert_eq!(body["worker_key"], hex(&WORKER));
            // Where the worker asks, for an enrolment that leads back there.
            assert!(body["web_address"].as_str().unwrap().contains("://127.0.0.1:"), "{body}");
            assert_eq!(body.as_object().unwrap().len(), 7);
            self.commitment = body["commitment"].as_str().unwrap().into();
            self.started += 1;
            return (201, "", started(&format!("pair-{}", self.started)).to_string());
        }
        assert_eq!(body["poll"], "poll-secret");
        let (id, step) = path.strip_prefix('/').unwrap().split_once('/').unwrap();
        assert_eq!(id, format!("pair-{}", self.started));
        match step {
            "reveal" => {
                let nonce = key_of(body["worker_nonce"].as_str().unwrap()).unwrap();
                // Nothing was shown before it, and it is what was promised.
                assert_eq!(hex(&commitment(Kind::TranscodeWorker, &WORKER, &nonce)), self.commitment);
                self.codes.send(code(Kind::TranscodeWorker, &WORKER, &CORE, &nonce, &CORE_NONCE)).unwrap();
                ok(json!({}))
            }
            "wait" => self.waits.next().unwrap_or_else(|| ok(json!({ "state": "WAITING" }))),
            other => panic!("{other}"),
        }
    }
}

fn started(id: &str) -> Value {
    json!({ "pairing": id, "poll": "poll-secret", "core_key": hex(&CORE), "core_nonce": hex(&CORE_NONCE), "expires_in_s": 300 })
}

fn enrolment(core: &[u8; 32]) -> String {
    Enrolment { address: "https://scryer.example/base".parse().unwrap(), fingerprint: hex(core), token: "synthetic-token".into() }.encode()
}

fn approved() -> Answer {
    ok(json!({ "state": "APPROVED", "enrolment": enrolment(&CORE) }))
}

/// The stand-in listens on this computer, where no click is needed. This has
/// it judged as a Scryer on another one, by the same rule.
fn as_if_elsewhere(base: &Url, certificate: CoreCertificate) -> Check {
    Check::of(&Url::parse(&format!("{}://scryer.example", base.scheme())).unwrap(), certificate)
}

struct Run {
    attempt: Attempt,
    changed: Receiver<Standing>,
}

impl Run {
    fn at(typed: &str) -> Self {
        Self::judged(typed, QUICK, as_if_elsewhere)
    }

    fn judged(typed: &str, rests: Rests, check: Judge) -> Self {
        Self::taking(CoreCertificate::Trusted, typed, rests, check)
    }

    fn taking(certificate: CoreCertificate, typed: &str, rests: Rests, check: Judge) -> Self {
        let ask = Ask { address: Address::parse(typed).unwrap(), certificate, worker_key: WORKER, name: "Attic".into() };
        let (tell, woken) = channel();
        let (every, changed) = channel();
        let attempt = Attempt::run(ask, rests, check, move || {
            let _ = tell.send(());
        });
        let shared = attempt.shared.clone();
        std::thread::spawn(move || {
            while woken.recv().is_ok() {
                let _ = every.send(shared.lock().unwrap().standing.clone());
            }
        });
        Self { attempt, changed }
    }

    /// Wait for a standing that `is` it.
    fn until(&self, is: impl Fn(&Standing) -> bool) -> Standing {
        loop {
            let now = self.changed.recv_timeout(LIMIT).unwrap_or_else(|_| panic!("never came: {:?}", self.attempt.standing()));
            if is(&now) {
                return now;
            }
        }
    }

    /// Wait until an approval is here and only the person's word is missing.
    fn held(&self) -> Code {
        match self.until(|s| matches!(s, Standing::Code { check: Check::Awaited { approved: true }, .. })) {
            Standing::Code { code, .. } => code,
            other => panic!("{other:?}"),
        }
    }

    /// Say that the codes match once the approval is here.
    fn agree(&self) {
        self.attempt.confirm(&self.held().to_string());
    }

    fn end(&self) -> Refused {
        match self.until(|s| matches!(s, Standing::Ended(_) | Standing::Approved)) {
            Standing::Ended(why) => why,
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn an_approved_computer_gets_its_enrolment_once() {
    let (tell, asked) = channel();
    let (release, released) = channel::<()>();
    let (mut scryer, codes) = Scryer::new(vec![ok(json!({ "state": "WAITING" })), approved()]);
    let mut waits = 0;
    let server = Standin::new(move |path, body| {
        if path.ends_with("/wait") {
            waits += 1;
            if waits == 1 {
                // Until the code was read there is no answer.
                tell.send(()).unwrap();
                released.recv_timeout(LIMIT).unwrap();
            }
        }
        scryer.answer(path, body)
    });
    // No scheme was typed: HTTPS is tried, and then HTTP.
    let run = Run::at(&server.typed());
    asked.recv_timeout(LIMIT).unwrap();
    let shown = codes.recv_timeout(LIMIT).unwrap();
    let stands = |check| Standing::Code { code: shown, address: format!("http://{}", server.at), encrypted: false, check };
    assert_eq!(run.attempt.standing(), stands(Check::Awaited { approved: false }));
    assert!(run.attempt.take_enrolment().is_none());
    release.send(()).unwrap();
    // Approved in Scryer, which is not enough over HTTP.
    assert_eq!(run.held(), shown);
    run.attempt.confirm("another code");
    assert_eq!(run.attempt.standing(), stands(Check::Awaited { approved: true }));
    assert!(run.attempt.take_enrolment().is_none());
    run.attempt.confirm(&shown.to_string());
    run.until(|s| *s == Standing::Approved);
    assert_eq!(run.attempt.take_enrolment().unwrap().expose(), enrolment(&CORE));
    assert!(run.attempt.take_enrolment().is_none());
}

#[test]
fn a_certificate_that_is_not_trusted_is_told_and_nothing_is_asked() {
    let server = Standin::self_signed(|path, _| panic!("asked {path}"));
    // Without a scheme HTTPS is tried first, and the attempt ends there.
    for typed in [format!("https://{}", server.at), server.typed()] {
        assert_eq!(Run::at(&typed).end(), Refused::Certificate, "{typed}");
    }
}

#[test]
fn any_certificate_is_taken_where_the_person_chose_so_with_no_comparison_asked() {
    let (mut scryer, _codes) = Scryer::new(vec![approved()]);
    let server = Standin::self_signed(move |path, body| scryer.answer(path, body));
    // Judged as a Scryer on another computer, it still asks for no click.
    let run = Run::taking(CoreCertificate::Any, &server.typed(), QUICK, as_if_elsewhere);
    run.until(|s| *s == Standing::Approved);
    assert_eq!(run.attempt.take_enrolment().unwrap().expose(), enrolment(&CORE));
}

#[test]
fn a_server_without_tls_is_not_reached_over_https_whichever_certificate_is_taken() {
    let server = Standin::new(|path, _| panic!("asked {path}"));
    let run = Run::taking(CoreCertificate::Any, &format!("https://{}", server.at), QUICK, as_if_elsewhere);
    assert_eq!(run.end(), Refused::Unreachable);
}

/// A server whose first wait is answered only when the test says so: what
/// tells that it was asked, and what releases it.
fn gated(mut scryer: Scryer) -> (Standin, Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (tell, asked) = channel();
    let (release, released) = channel::<()>();
    let mut first = true;
    let server = Standin::new(move |path, body| {
        if path.ends_with("/wait") && std::mem::take(&mut first) {
            tell.send(()).unwrap();
            released.recv_timeout(LIMIT).unwrap();
        }
        scryer.answer(path, body)
    });
    (server, asked, release)
}

#[test]
fn codes_that_match_may_be_confirmed_before_the_approval() {
    let (scryer, codes) = Scryer::new(vec![approved()]);
    let (server, asked, release) = gated(scryer);
    let run = Run::at(&server.typed());
    asked.recv_timeout(LIMIT).unwrap();
    run.attempt.confirm(&codes.recv_timeout(LIMIT).unwrap().to_string());
    assert!(matches!(run.attempt.standing(), Standing::Code { check: Check::Confirmed, .. }));
    assert!(run.attempt.take_enrolment().is_none());
    release.send(()).unwrap();
    run.until(|s| *s == Standing::Approved);
    assert_eq!(run.attempt.take_enrolment().unwrap().expose(), enrolment(&CORE));
}

#[test]
fn a_confirmed_code_that_ran_out_does_not_confirm_the_next() {
    let (scryer, codes) = Scryer::new(vec![ok(json!({ "state": "EXPIRED" })), approved()]);
    let (server, asked, release) = gated(scryer);
    let run = Run::at(&server.typed());
    asked.recv_timeout(LIMIT).unwrap();
    run.attempt.confirm(&codes.recv_timeout(LIMIT).unwrap().to_string());
    release.send(()).unwrap();
    assert_eq!(run.held(), codes.recv_timeout(LIMIT).unwrap());
    assert!(run.attempt.take_enrolment().is_none());
}

#[test]
fn an_approval_over_http_that_nobody_confirms_here_is_not_used() {
    let (mut scryer, _codes) = Scryer::new(vec![approved()]);
    let server = Standin::new(move |path, body| scryer.answer(path, body));
    let run = Run::judged(&server.typed(), Rests { confirm: Duration::ZERO, ..QUICK }, as_if_elsewhere);
    assert_eq!(run.end(), Refused::NotConfirmed);
    assert!(run.attempt.take_enrolment().is_none());
    let words = Locale::En.words().unwrap();
    assert_eq!(Refused::NotConfirmed.said(&words), words.pair_unconfirmed);
}

#[test]
fn only_https_and_this_computer_need_no_word_from_the_person() {
    let check = |base: &str| Check::of(&Url::parse(base).unwrap(), CoreCertificate::Trusted);
    let any = |base: &str| Check::of(&Url::parse(base).unwrap(), CoreCertificate::Any);
    // Taking any certificate is the person's word for that Scryer.
    assert_eq!(any("https://scryer.example"), Check::NotNeeded);
    assert_eq!(any("https://localhost"), Check::NotNeeded);
    for safe in [
        "https://scryer.example",
        "https://192.168.1.10",
        "http://127.0.0.1:8080",
        "http://127.9.9.9",
        "http://[::1]:8080",
        "http://localhost:8080",
        "http://LOCALHOST",
        "http://localhost.:8080",
    ] {
        assert_eq!(check(safe), Check::NotNeeded, "{safe}");
    }
    for open in [
        "http://scryer.example",
        "http://192.168.1.10",
        "http://0.0.0.0",
        "http://[::]",
        "http://localhost.example",
        "http://127.0.0.1.example",
        "http://notlocalhost",
    ] {
        assert_eq!(check(open), Check::Awaited { approved: false }, "{open}");
    }
}

#[test]
fn an_approval_from_this_computer_is_used_at_once() {
    let (mut scryer, _codes) = Scryer::new(vec![approved()]);
    let server = Standin::new(move |path, body| scryer.answer(path, body));
    // Nobody confirms, and no time is given for it.
    let run = Run::judged(&server.typed(), Rests { confirm: Duration::ZERO, ..QUICK }, Check::of);
    run.until(|s| matches!(s, Standing::Approved | Standing::Ended(_)));
    assert_eq!(run.attempt.standing(), Standing::Approved);
    assert_eq!(run.attempt.take_enrolment().unwrap().expose(), enrolment(&CORE));
}

#[test]
fn an_approval_over_https_is_used_at_once() {
    let code = code(Kind::TranscodeWorker, &WORKER, &CORE, &[0x44; 32], &CORE_NONCE);
    let standing = Standing::Code { code, address: "https://scryer.example".into(), encrypted: true, check: Check::NotNeeded };
    let board = Board { shared: Arc::new(Mutex::new(Shared { standing, enrolment: None })), confirmed: Arc::default(), changed: Box::new(|| ()) };
    assert!(board.settled(code));
}

#[test]
fn a_denied_computer_is_told_so() {
    let (mut scryer, _codes) = Scryer::new(vec![ok(json!({ "state": "DENIED" }))]);
    let server = Standin::new(move |path, body| scryer.answer(path, body));
    assert_eq!(Run::at(&server.typed()).end(), Refused::Denied);
}

#[test]
fn a_code_that_ran_out_is_followed_by_another() {
    let (mut scryer, codes) = Scryer::new(vec![ok(json!({ "state": "EXPIRED" })), approved()]);
    let server = Standin::new(move |path, body| scryer.answer(path, body));
    let run = Run::at(&format!("http://{}", server.at));
    run.agree();
    run.until(|s| *s == Standing::Approved);
    let (first, second) = (codes.recv_timeout(LIMIT).unwrap(), codes.recv_timeout(LIMIT).unwrap());
    // Fresh numbers each time; one in a million would be the same.
    assert!(first != second || codes.try_recv().is_err());
}

#[test]
fn a_scryer_that_keeps_forgetting_ends_it() {
    let (mut scryer, codes) = Scryer::new((0..10).map(|_| refusal(404, "TRANSCODE_PAIRING_NOT_FOUND")).collect());
    let server = Standin::new(move |path, body| scryer.answer(path, body));
    assert_eq!(Run::at(&server.typed()).end(), Refused::NotFound);
    drop(server);
    assert_eq!(codes.iter().count(), MAX_FORGOTTEN as usize);
}

#[test]
fn a_wait_that_is_lost_or_put_off_is_asked_again() {
    let mut busy = refusal(429, "TRANSCODE_PAIRING_RATE_LIMITED");
    busy.2 = json!({ "code": "TRANSCODE_PAIRING_RATE_LIMITED", "message": "", "retry_after_s": 0 }).to_string();
    let bad_gateway = (502, "", "<html>".to_string());
    let (mut scryer, codes) = Scryer::new(vec![bad_gateway, busy, approved()]);
    let server = Standin::new(move |path, body| scryer.answer(path, body));
    let run = Run::at(&server.typed());
    run.agree();
    run.until(|s| *s == Standing::Approved);
    drop(server);
    assert_eq!(codes.iter().count(), 1);
}

#[test]
fn an_approval_for_another_scryer_is_not_used() {
    let (mut scryer, _codes) = Scryer::new(vec![ok(json!({ "state": "APPROVED", "enrolment": enrolment(&[0x44; 32]) }))]);
    let server = Standin::new(move |path, body| scryer.answer(path, body));
    let run = Run::at(&server.typed());
    assert_eq!(run.end(), Refused::KeyMismatch);
    assert!(run.attempt.take_enrolment().is_none());
}

/// How an attempt ends whose first call is answered with this.
fn first(answer: Answer) -> Refused {
    let server = Standin::new(move |_, _| answer.clone());
    Run::at(&server.typed()).end()
}

#[test]
fn each_refusal_has_its_own_reason() {
    for (status, code, why) in [
        (403, "TRANSCODE_PAIRING_DISABLED", Refused::Disabled),
        (429, "TRANSCODE_PAIRING_BUSY", Refused::Busy),
        (400, "TRANSCODE_PAIRING_UNSUPPORTED_PROTOCOL", Refused::Protocol),
        (400, "TRANSCODE_PAIRING_MALFORMED", Refused::Malformed),
        (404, "TRANSCODE_PAIRING_NOT_FOUND", Refused::NotFound),
        (400, "TRANSCODE_PAIRING_COMMITMENT_MISMATCH", Refused::CommitmentMismatch),
        (400, "TRANSCODE_PAIRING_OF_A_LATER_DAY", Refused::Unknown),
    ] {
        assert_eq!(first(refusal(status, code)), why, "{code}");
    }
    let limited = json!({ "code": "TRANSCODE_PAIRING_RATE_LIMITED", "message": "", "retry_after_s": 42 }).to_string();
    let why = first((429, "", limited));
    assert_eq!(why, Refused::RateLimited { retry_after_s: 42 });
    assert!(why.said(&Locale::En.words().unwrap()).contains("42"));
}

#[test]
fn what_is_no_scryer_is_told_from_one_that_is_away() {
    let with = |key: &str, value: Value| {
        let mut body = started("pair-1");
        body[key] = value;
        (201, "", body.to_string())
    };
    for strange in [
        (404, "", "<html>not here</html>".into()),
        (200, "", "<html>hello</html>".into()),
        (302, "Location: /login\r\n", String::new()),
        (201, "", " ".repeat(MAX_ANSWER + 1)),
        with("core_key", json!("ab")),
        with("core_nonce", json!("+0".repeat(32))),
        with("pairing", json!("../../else")),
        with("pairing", json!("a".repeat(MAX_ID + 1))),
        with("poll", json!("")),
        with("expires_in_s", json!(0)),
        with("expires_in_s", json!(u64::MAX)),
    ] {
        let said = format!("{strange:?}");
        assert_eq!(first(strange), Refused::NotScryer, "{said}");
    }
    assert_eq!(first((503, "", "<html>".into())), Refused::Unreachable);
    // A port nothing listens on any more.
    let gone = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    assert_eq!(Run::at(&gone.to_string()).end(), Refused::Unreachable);
}

#[test]
fn an_attempt_that_is_dropped_ends() {
    let (mut scryer, _codes) = Scryer::new(Vec::new());
    let server = Standin::new(move |path, body| scryer.answer(path, body));
    let Run { attempt, changed } = Run::at(&server.typed());
    while !matches!(changed.recv_timeout(LIMIT).unwrap(), Standing::Code { .. }) {}
    drop(attempt);
    // The thread ended, and with it what it calls.
    assert_eq!(changed.recv_timeout(LIMIT), Err(RecvTimeoutError::Disconnected));
}

#[test]
fn an_address_is_read_as_people_type_it() {
    let bases = |text: &str| Address::parse(text).map(|a| a.bases.iter().map(shown).collect::<Vec<_>>());
    for (text, read) in [
        ("scryer.local", &["https://scryer.local", "http://scryer.local"][..]),
        ("  scryer.local:8080 ", &["https://scryer.local:8080", "http://scryer.local:8080"]),
        ("192.0.2.7:8080/base/", &["https://192.0.2.7:8080/base", "http://192.0.2.7:8080/base"]),
        ("[2001:db8::1]:8080", &["https://[2001:db8::1]:8080", "http://[2001:db8::1]:8080"]),
        ("scryer:443", &["https://scryer", "http://scryer:443"]),
        ("HTTP://scryer:8080", &["http://scryer:8080"]),
        ("https://scryer.example/", &["https://scryer.example"]),
        ("https://scryer.example/a/b", &["https://scryer.example/a/b"]),
    ] {
        assert_eq!(bases(text), Some(read.iter().map(ToString::to_string).collect()), "{text}");
    }
    let long = "a".repeat(MAX_ADDRESS + 1);
    for not in [
        "",
        "  ",
        "ftp://scryer",
        "http://",
        "https:///scryer",
        "http:/scryer",
        "https:scryer",
        "scry er",
        "me@scryer",
        "scryer?x=1",
        "scryer/#top",
        "scryer:99999",
        "a\\b",
        "scry\u{0}er",
        "scryer-tx1:ab:cd@scryer.example:4500",
        &long,
    ] {
        assert_eq!(bases(not), None, "{not:?}");
    }
}

#[test]
fn a_call_goes_below_the_base() {
    let at = |text: &str| endpoint(&Address::parse(text).unwrap().bases[0], &["id", "wait"]).unwrap().to_string();
    assert_eq!(at("http://scryer:8080"), "http://scryer:8080/api/transcode/pairing/id/wait");
    assert_eq!(at("http://scryer/media/"), "http://scryer/media/api/transcode/pairing/id/wait");
}

#[test]
fn a_name_is_cut_between_letters() {
    assert_eq!(short("Attic"), "Attic");
    assert_eq!(short(&"é".repeat(40)), "é".repeat(32));
    assert_eq!(short(&format!("a{}", "é".repeat(40))).len(), 63);
}
