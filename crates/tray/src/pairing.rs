//! Asks a Scryer to take this computer as a worker: the person types its
//! address, both sides show a code, and an administrator who sees the same
//! code there approves it. Over HTTP from another computer the person also
//! says here that the codes match ([`Attempt::confirm`]), and an approval is
//! not used before that: one in between could have sent it.
//!
//! One thread per [`Attempt`] runs the exchange to its end over Scryer's
//! ordinary web address; dropping the attempt ends it at its next step, with
//! whatever call is open. The window is woken for every new [`Standing`].
//! What Scryer sends is not trusted before the code was compared: the code
//! is worked out here ([`scryer_transcode_link::pairing`]) over the key
//! Scryer named, and the enrolment string that comes with the approval has
//! to name that same key.
//!
//! A certificate this system does not trust ends the attempt
//! ([`Refused::Certificate`]), unless the person chose to connect anyway
//! ([`CoreCertificate::Any`]). That choice is their word for the Scryer at
//! the address, so no comparison of the codes is asked for on top of it.
//!
//! The nonce, the poll secret and the enrolment string are zeroed when
//! dropped here; the HTTP client keeps buffers of its own.

use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use reqwest::{Client, Url};
use scryer_transcode_link::control::SecretText;
use scryer_transcode_link::crypto::{hex, unhex};
use scryer_transcode_link::enrol::{CoreCertificate, Enrolment, WebAddress};
use scryer_transcode_link::pairing::{Code, Kind, PAIRING_PROTOCOL, code, commitment};
use scryer_transcode_link::web_tls;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, oneshot};
use tokio::time::{Instant, sleep, sleep_until, timeout};
use zeroize::{Zeroize, Zeroizing};

use crate::update::{ASKER, on_network};
use crate::words::{Words, fill};

/// The longest address taken from the field.
const MAX_ADDRESS: usize = 512;
/// The longest name sent, in characters and in bytes.
const MAX_NAME: usize = 64;
/// The most read of one answer.
const MAX_ANSWER: usize = 4 << 10;
const MAX_ID: usize = 128;
const MAX_POLL: usize = 256;
/// A code lives this long at most, whatever the answer says.
const MAX_LIFE: u64 = 3600;
const CONNECT: Duration = Duration::from_secs(10);
const ANSWER: Duration = Duration::from_secs(30);
/// Scryer holds this call for up to 25 seconds.
const WAIT: Duration = Duration::from_secs(40);
/// The longest a busy Scryer is waited for before it is asked again.
const MAX_PAUSE: u64 = 60;
/// Codes in a row that Scryer forgot long before their time. One is a
/// restart of Scryer; this many is something that does not mend.
const MAX_FORGOTTEN: u32 = 3;

/// Where a Scryer is, as the person typed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address {
    /// Tried in this order: one where a scheme was typed, or HTTPS and then
    /// HTTP.
    bases: Vec<Url>,
}

impl Address {
    /// `host`, `host:port` or `http(s)://host[:port][/base]`, and nothing
    /// else an address may hold.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.is_empty() || text.len() > MAX_ADDRESS || text.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '\\' | '?' | '#' | '@')) {
            return None;
        }
        let (schemes, rest): (&[&str], &str) = match text.split_once("://") {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("https") => (&["https"], rest),
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("http") => (&["http"], rest),
            Some(_) => return None,
            None => (&["https", "http"], text),
        };
        // The parser would pass over slashes here and take what follows.
        if rest.starts_with('/') || schemes.len() == 2 && ["http:", "https:"].iter().any(|s| rest.get(..s.len()).is_some_and(|r| r.eq_ignore_ascii_case(s))) {
            return None;
        }
        // Parsed anew for each: a scheme's own port is left out of a URL.
        let base = |scheme: &&str| Url::parse(&format!("{scheme}://{rest}")).ok().filter(|url| url.has_host());
        let bases = schemes.iter().map(base).collect::<Option<Vec<_>>>()?;
        Some(Self { bases })
    }

    /// The first address tried, whole.
    pub fn shown(&self) -> Option<String> {
        self.bases.first().map(shown)
    }
}

fn shown(base: &Url) -> String {
    base.as_str().trim_end_matches('/').to_string()
}

fn is_https(base: &Url) -> bool {
    base.scheme() == "https"
}

/// Whether the address names this computer itself: a loopback address, or
/// `localhost`. No name is looked up, so one that only leads here does not
/// count.
fn on_this_computer(base: &Url) -> bool {
    // The parser wrote the host in its one form: a name in small letters, an
    // IPv4 address as four numbers, an IPv6 address in brackets.
    let Some(host) = base.host_str() else { return false };
    let bare = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    match bare.parse::<IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => host.strip_suffix('.').unwrap_or(host) == "localhost",
    }
}

/// The address of one call. `None` for an address without a path to add to,
/// which [`Address::parse`] lets none through.
fn endpoint(base: &Url, last: &[&str]) -> Option<Url> {
    let mut url = base.clone();
    url.path_segments_mut().ok()?.pop_if_empty().extend(["api", "transcode", "pairing"]).extend(last);
    Some(url)
}

/// Why this computer was not paired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    Unreachable,
    /// This system does not trust the certificate that was shown.
    Certificate,
    /// Something answered, and not as a Scryer that can pair does.
    NotScryer,
    Disabled,
    Busy,
    RateLimited {
        retry_after_s: u64,
    },
    /// Scryer speaks another version of the exchange.
    Protocol,
    Malformed,
    NotFound,
    CommitmentMismatch,
    /// A refusal this app does not know.
    Unknown,
    Denied,
    /// The approval names another Scryer than the one the code was for.
    KeyMismatch,
    /// Approved over HTTP by another computer, and nobody here said that the
    /// codes match.
    NotConfirmed,
    /// This system gave no random numbers, or no thread.
    System,
}

impl Refused {
    pub fn said(self, w: &Words) -> String {
        let text = match self {
            Self::Unreachable => &w.unreachable,
            Self::Certificate => &w.untrusted,
            Self::NotScryer => &w.not_scryer,
            Self::Disabled => &w.pair_disabled,
            Self::Busy => &w.pair_busy,
            Self::RateLimited { retry_after_s } => return fill(&w.pair_limited, "seconds", &retry_after_s.to_string()),
            Self::Protocol => &w.app_too_old,
            Self::Malformed => return fill(&w.pair_failed, "code", "MALFORMED"),
            Self::NotFound => return fill(&w.pair_failed, "code", "NOT_FOUND"),
            Self::CommitmentMismatch => return fill(&w.pair_failed, "code", "COMMITMENT_MISMATCH"),
            Self::Unknown => return fill(&w.pair_failed, "code", "UNKNOWN"),
            Self::Denied => &w.pair_denied,
            Self::KeyMismatch => &w.pair_mismatch,
            Self::NotConfirmed => &w.pair_unconfirmed,
            Self::System => &w.failed,
        };
        text.clone()
    }
}

/// Whether the person here has to say that the codes match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// The approval comes from the Scryer at the address: over HTTPS, with
    /// a certificate this system trusts or one the person chose to take, or
    /// without leaving this computer.
    NotNeeded,
    /// Over anything else they have to, and did not yet.
    Awaited {
        /// The approval is here and waits for it.
        approved: bool,
    },
    Confirmed,
}

impl Check {
    /// For a code from the Scryer at `base`, which showed such a certificate.
    fn of(base: &Url, _certificate: CoreCertificate) -> Self {
        if is_https(base) || on_this_computer(base) { Self::NotNeeded } else { Self::Awaited { approved: false } }
    }
}

/// How an attempt stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Standing {
    /// There is no code yet, or the last one ran out and a new one is asked
    /// for.
    Asking,
    Code {
        code: Code,
        /// The Scryer that answered, with the scheme it answered on.
        address: String,
        encrypted: bool,
        check: Check,
    },
    /// Approved: the enrolment string can be taken.
    Approved,
    Ended(Refused),
}

/// What is asked, and for whom.
pub struct Ask {
    pub address: Address,
    pub certificate: CoreCertificate,
    /// The fingerprint of the worker's key.
    pub worker_key: [u8; 32],
    /// Empty where the person gave the worker none.
    pub name: String,
}

/// How long the exchange rests between its calls.
#[derive(Clone, Copy)]
struct Rests {
    /// Between two waits, counted from their starts: one is held by Scryer,
    /// and one that is not must not become a flood.
    waits: Duration,
    /// As that, between two starts.
    starts: Duration,
    /// After a wait that failed on its way.
    failure: Duration,
    /// The longest an approval over HTTP waits for the person here.
    confirm: Duration,
}

/// Whether the person here has to compare a code.
type Judge = fn(&Url, CoreCertificate) -> Check;

const RESTS: Rests =
    Rests { waits: Duration::from_secs(1), starts: Duration::from_secs(10), failure: Duration::from_secs(3), confirm: Duration::from_secs(10 * 60) };

struct Shared {
    standing: Standing,
    enrolment: Option<SecretText>,
}

/// One attempt, until it is dropped.
pub struct Attempt {
    shared: Arc<Mutex<Shared>>,
    /// Rung when the person confirmed a code.
    confirmed: Arc<Notify>,
    /// Dropped with the attempt, which is how the thread hears of it.
    _cancel: oneshot::Sender<()>,
}

impl Attempt {
    /// `changed` is called from the attempt's thread.
    pub fn start(ask: Ask, changed: impl Fn() + Send + 'static) -> Self {
        Self::run(ask, RESTS, Check::of, changed)
    }

    /// `check` judges the address that answered.
    fn run(ask: Ask, rests: Rests, check: Judge, changed: impl Fn() + Send + 'static) -> Self {
        let shared = Arc::new(Mutex::new(Shared { standing: Standing::Asking, enrolment: None }));
        let (cancel, cancelled) = oneshot::channel();
        let confirmed = Arc::new(Notify::new());
        let board = Board { shared: shared.clone(), confirmed: confirmed.clone(), changed: Box::new(changed) };
        let thread = std::thread::Builder::new().name("pairing".into()).spawn(move || {
            let ended = on_network(async {
                tokio::select! {
                    _ = cancelled => None,
                    ended = pair(&ask, rests, check, &board) => Some(ended),
                }
            });
            match ended {
                Ok(None) => {}
                Ok(Some(Ok(enrolment))) => board.approved(enrolment),
                Ok(Some(Err(why))) => board.put(Standing::Ended(why)),
                Err(_) => board.put(Standing::Ended(Refused::System)),
            }
        });
        if thread.is_err() {
            shared.lock().unwrap_or_else(PoisonError::into_inner).standing = Standing::Ended(Refused::System);
        }
        Self { shared, confirmed, _cancel: cancel }
    }

    pub fn standing(&self) -> Standing {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner).standing.clone()
    }

    /// The person says that Scryer shows the code with these digits. They
    /// stand for no other code: one that ran out meanwhile is not confirmed.
    pub fn confirm(&self, digits: &str) {
        let mut shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        if let Standing::Code { code, check: check @ Check::Awaited { .. }, .. } = &mut shared.standing
            && code.to_string() == digits
        {
            *check = Check::Confirmed;
            self.confirmed.notify_one();
        }
    }

    /// The enrolment string, once, after [`Standing::Approved`].
    pub fn take_enrolment(&self) -> Option<SecretText> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner).enrolment.take()
    }
}

/// Where the thread says how it stands.
struct Board {
    shared: Arc<Mutex<Shared>>,
    confirmed: Arc<Notify>,
    changed: Box<dyn Fn() + Send>,
}

impl Board {
    fn put(&self, standing: Standing) {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner).standing = standing;
        (self.changed)();
    }

    /// Wait until the approval of `code` may be used, for `limit` at most.
    /// Says whether it may.
    async fn may_use(&self, code: Code, limit: Duration) -> bool {
        let settled = async {
            while !self.settled(code) {
                self.confirmed.notified().await;
            }
        };
        timeout(limit, settled).await.is_ok()
    }

    /// Whether nothing is missing here for the approval of `code`; where the
    /// person's word is, the standing says so.
    fn settled(&self, code: Code) -> bool {
        match &mut self.shared.lock().unwrap_or_else(PoisonError::into_inner).standing {
            Standing::Code { code: shown, check, .. } if *shown == code => match check {
                Check::NotNeeded | Check::Confirmed => return true,
                Check::Awaited { approved } => *approved = true,
            },
            Standing::Code { .. } | Standing::Asking | Standing::Approved | Standing::Ended(_) => return false,
        }
        (self.changed)();
        false
    }

    fn approved(&self, enrolment: SecretText) {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner).enrolment = Some(enrolment);
        self.put(Standing::Approved);
    }
}

#[derive(Serialize)]
struct StartOut<'a> {
    protocol: u32,
    name: &'a str,
    platform: Platform,
    version: &'a str,
    worker_key: String,
    commitment: String,
    /// The web address this call goes to, which the worker can dial for the
    /// link too: the enrolment may name it. Says so by being there; a Scryer
    /// from before it passes over it and names a port for the link instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    web_address: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Platform {
    Windows,
    Macos,
    Linux,
}

const PLATFORM: Platform = if cfg!(windows) {
    Platform::Windows
} else if cfg!(target_os = "macos") {
    Platform::Macos
} else {
    Platform::Linux
};

#[derive(Deserialize)]
struct StartIn {
    pairing: String,
    poll: SecretText,
    core_key: String,
    core_nonce: String,
    expires_in_s: u64,
}

#[derive(Serialize)]
struct RevealOut<'a> {
    poll: &'a SecretText,
    worker_nonce: &'a str,
}

#[derive(Deserialize)]
struct RevealIn {}

#[derive(Serialize)]
struct WaitOut<'a> {
    poll: &'a SecretText,
}

#[derive(Deserialize)]
struct WaitIn {
    state: PairingState,
    #[serde(default)]
    enrolment: Option<SecretText>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum PairingState {
    Waiting,
    Approved,
    Denied,
    Expired,
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
struct ErrorIn {
    code: ErrorCode,
    #[serde(default)]
    retry_after_s: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
enum ErrorCode {
    #[serde(rename = "TRANSCODE_PAIRING_DISABLED")]
    Disabled,
    #[serde(rename = "TRANSCODE_PAIRING_BUSY")]
    Busy,
    #[serde(rename = "TRANSCODE_PAIRING_RATE_LIMITED")]
    RateLimited,
    #[serde(rename = "TRANSCODE_PAIRING_UNSUPPORTED_PROTOCOL")]
    UnsupportedProtocol,
    #[serde(rename = "TRANSCODE_PAIRING_MALFORMED")]
    Malformed,
    #[serde(rename = "TRANSCODE_PAIRING_NOT_FOUND")]
    NotFound,
    #[serde(rename = "TRANSCODE_PAIRING_COMMITMENT_MISMATCH")]
    CommitmentMismatch,
    #[serde(other)]
    Unknown,
}

impl ErrorIn {
    fn refused(&self) -> Refused {
        match self.code {
            ErrorCode::Disabled => Refused::Disabled,
            ErrorCode::Busy => Refused::Busy,
            ErrorCode::RateLimited => Refused::RateLimited { retry_after_s: self.retry_after_s.unwrap_or(MAX_PAUSE).clamp(1, MAX_LIFE) },
            ErrorCode::UnsupportedProtocol => Refused::Protocol,
            ErrorCode::Malformed => Refused::Malformed,
            ErrorCode::NotFound => Refused::NotFound,
            ErrorCode::CommitmentMismatch => Refused::CommitmentMismatch,
            ErrorCode::Unknown => Refused::Unknown,
        }
    }
}

/// Why a call brought no answer to go on with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Miss {
    /// No connection was made, or none that is encrypted.
    NoConnection,
    /// None was made, because of the certificate.
    Certificate,
    /// Cut off, too late, or a server in between that is not well.
    Lost,
    /// An answer that is none of this exchange.
    Strange,
    Refused(Refused),
}

impl From<Miss> for Refused {
    fn from(miss: Miss) -> Self {
        match miss {
            Miss::NoConnection | Miss::Lost => Self::Unreachable,
            Miss::Certificate => Self::Certificate,
            Miss::Strange => Self::NotScryer,
            Miss::Refused(why) => why,
        }
    }
}

/// The updater's client takes HTTPS only and follows redirects. This one
/// takes both schemes and follows none: the address is the person's to give.
/// What is for this computer goes through no proxy, as it would leave it.
fn client(address: &Address, certificate: CoreCertificate) -> Result<Client, Refused> {
    let mut client = Client::builder().redirect(reqwest::redirect::Policy::none()).connect_timeout(CONNECT).user_agent(ASKER);
    if address.bases.iter().all(on_this_computer) {
        client = client.no_proxy();
    }
    match certificate {
        CoreCertificate::Trusted => {}
        // The choice is about Scryer's certificate alone. A proxy reached
        // over HTTPS would have its own go unchecked with it, so there is
        // none: the link the pairing leads to goes through none either.
        CoreCertificate::Any => client = client.no_proxy().tls_backend_preconfigured(web_tls::any_certificate().map_err(|_| Refused::System)?),
    }
    client.build().map_err(|_| Refused::System)
}

/// Whether the certificate is why there is no connection.
fn untrusted(e: &reqwest::Error) -> bool {
    let mut at: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(e) = at {
        if let Some(e) = e.downcast_ref::<rustls::Error>() {
            return matches!(e, rustls::Error::InvalidCertificate(_));
        }
        // An I/O error names the source of what it holds, and not that.
        at = match e.downcast_ref::<std::io::Error>().and_then(std::io::Error::get_ref) {
            Some(held) => Some(held),
            None => e.source(),
        };
    }
    false
}

async fn call<T: DeserializeOwned>(client: &Client, url: Url, body: &impl Serialize, within: Duration) -> Result<T, Miss> {
    let body = serde_json::to_vec(body).map_err(|_| Miss::Strange)?;
    let sent = client.post(url).header(reqwest::header::CONTENT_TYPE, "application/json").body(body).timeout(within).send().await;
    let mut answer = sent.map_err(|e| match e.is_connect() {
        true if untrusted(&e) => Miss::Certificate,
        true => Miss::NoConnection,
        false => Miss::Lost,
    })?;
    let status = answer.status();
    // At its full size from the start, so a secret in it is never moved.
    let mut held = Zeroizing::new(Vec::with_capacity(MAX_ANSWER));
    while let Some(piece) = answer.chunk().await.map_err(|_| Miss::Lost)? {
        if held.len().saturating_add(piece.len()) > MAX_ANSWER {
            return Err(if status.is_server_error() { Miss::Lost } else { Miss::Strange });
        }
        held.extend_from_slice(&piece);
    }
    if status.is_success() {
        return serde_json::from_slice(&held).map_err(|_| Miss::Strange);
    }
    match serde_json::from_slice::<ErrorIn>(&held) {
        Ok(refusal) => Err(Miss::Refused(refusal.refused())),
        Err(_) if status.is_server_error() => Err(Miss::Lost),
        Err(_) => Err(Miss::Strange),
    }
}

/// 32 bytes in hex, and nothing that only reads as such.
pub fn key_of(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    unhex(text)?.try_into().ok()
}

/// How one code ended without an answer to give.
enum Round {
    Approved(SecretText),
    /// Its time was over.
    Expired,
    /// Scryer did not know it any more before that.
    Forgotten,
}

/// One code after another until someone decides or it cannot go on. There
/// is no bound on the codes: the window shows each and has a way to stop.
async fn pair(ask: &Ask, rests: Rests, check: Judge, board: &Board) -> Result<SecretText, Refused> {
    let client = client(&ask.address, ask.certificate)?;
    let mut bases = ask.address.bases.clone();
    let mut forgotten = 0;
    loop {
        let started = Instant::now();
        match round(ask, &mut bases, &client, rests, check, board).await? {
            Round::Approved(enrolment) => return Ok(enrolment),
            Round::Expired => forgotten = 0,
            Round::Forgotten => {
                forgotten += 1;
                if forgotten >= MAX_FORGOTTEN {
                    return Err(Refused::NotFound);
                }
            }
        }
        board.put(Standing::Asking);
        sleep_until(started + rests.starts).await;
    }
}

async fn round(ask: &Ask, bases: &mut Vec<Url>, client: &Client, rests: Rests, check: Judge, board: &Board) -> Result<Round, Refused> {
    let mut nonce = Zeroizing::new([0u8; 32]);
    aws_lc_rs::rand::fill(nonce.as_mut_slice()).map_err(|_| Refused::System)?;
    let mut start = StartOut {
        protocol: PAIRING_PROTOCOL,
        name: short(&ask.name),
        platform: PLATFORM,
        version: env!("CARGO_PKG_VERSION"),
        worker_key: hex(&ask.worker_key),
        commitment: hex(&commitment(Kind::TranscodeWorker, &ask.worker_key, &nonce)),
        web_address: None,
    };
    let mut answer = Err(Miss::NoConnection);
    let mut on = None;
    for base in bases.iter() {
        start.web_address = shown(base).parse::<WebAddress>().ok().map(|a| a.to_string());
        answer = call::<StartIn>(client, endpoint(base, &[]).ok_or(Refused::NotScryer)?, &start, ANSWER).await;
        on = Some(base.clone());
        // Only where nothing took the connection is the other scheme tried.
        // An HTTPS server whose certificate is not trusted did take it: the
        // attempt stays on HTTPS and says so, and never drops to HTTP.
        match answer {
            Err(Miss::NoConnection) => {}
            Ok(_) | Err(Miss::Certificate | Miss::Lost | Miss::Strange | Miss::Refused(_)) => break,
        }
    }
    let (answer, base) = (answer?, on.ok_or(Refused::NotScryer)?);
    // Where it answered once it stays: a later code never goes elsewhere.
    *bases = vec![base.clone()];
    let id_fits = (1..=MAX_ID).contains(&answer.pairing.len()) && answer.pairing.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    let fits = id_fits && (1..=MAX_POLL).contains(&answer.poll.expose().len()) && (1..=MAX_LIFE).contains(&answer.expires_in_s);
    let (Some(core_key), Some(core_nonce), true) = (key_of(&answer.core_key), key_of(&answer.core_nonce), fits) else { return Err(Refused::NotScryer) };
    let life = Duration::from_secs(answer.expires_in_s);
    let started = Instant::now();

    let shown_nonce = Zeroizing::new(hex(nonce.as_slice()));
    let reveal = RevealOut { poll: &answer.poll, worker_nonce: &shown_nonce };
    call::<RevealIn>(client, endpoint(&base, &[&answer.pairing, "reveal"]).ok_or(Refused::NotScryer)?, &reveal, ANSWER).await?;
    let code = code(Kind::TranscodeWorker, &ask.worker_key, &core_key, &nonce, &core_nonce);
    board.put(Standing::Code { code, address: shown(&base), encrypted: is_https(&base), check: check(&base, ask.certificate) });

    let wait = endpoint(&base, &[&answer.pairing, "wait"]).ok_or(Refused::NotScryer)?;
    while started.elapsed() < life {
        let asked = Instant::now();
        match call::<WaitIn>(client, wait.clone(), &WaitOut { poll: &answer.poll }, WAIT).await {
            Ok(WaitIn { state: PairingState::Waiting, .. }) => sleep_until(asked + rests.waits).await,
            Ok(WaitIn { state: PairingState::Approved, enrolment: Some(enrolment) }) => {
                if !names(&enrolment, &core_key) {
                    return Err(Refused::KeyMismatch);
                }
                return if board.may_use(code, rests.confirm).await { Ok(Round::Approved(enrolment)) } else { Err(Refused::NotConfirmed) };
            }
            Ok(WaitIn { state: PairingState::Denied, .. }) => return Err(Refused::Denied),
            Ok(WaitIn { state: PairingState::Expired, .. }) => return Ok(Round::Expired),
            Ok(WaitIn { state: PairingState::Approved | PairingState::Unknown, .. }) => return Err(Refused::NotScryer),
            Err(Miss::Refused(Refused::NotFound)) => return Ok(if started.elapsed() * 2 < life { Round::Forgotten } else { Round::Expired }),
            Err(Miss::Refused(Refused::RateLimited { retry_after_s })) => sleep(Duration::from_secs(retry_after_s.min(MAX_PAUSE))).await,
            // A Scryer that starts again, or a network that went away.
            Err(Miss::NoConnection | Miss::Lost | Miss::Refused(Refused::Busy)) => sleep(rests.failure).await,
            Err(miss @ (Miss::Certificate | Miss::Strange | Miss::Refused(_))) => return Err(miss.into()),
        }
    }
    Ok(Round::Expired)
}

/// Whether the enrolment string is for the Scryer with this key.
fn names(enrolment: &SecretText, core_key: &[u8; 32]) -> bool {
    let Some(mut enrolment) = Enrolment::parse(enrolment.expose()) else { return false };
    enrolment.token.zeroize();
    key_of(&enrolment.fingerprint).as_ref() == Some(core_key)
}

/// As much of the name as may be sent.
fn short(name: &str) -> &str {
    let mut end = name.len().min(MAX_NAME);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name.get(..end).unwrap_or_default()
}

#[cfg(test)]
mod tests;
