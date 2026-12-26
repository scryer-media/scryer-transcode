//! The handshake: post-quantum only. No elliptic curves, no RSA, no TLS.
//!
//! ```text
//! worker                                           core
//!   Hello {name, protocol range, facts, mode, worker id?, ML-KEM-1024 ek, nonce} + ML-DSA-87 sig ->
//!       <- Reply {name, protocol range, "ok"|CODE, ct, core ML-DSA-87 key, nonce, core time} + sig over hello||reply
//!   (worker: core key == pinned key, or BLAKE3(core key) == enrolment fingerprint)
//!   th = BLAKE3(hello || reply)
//!   k_w2c, k_c2w = BLAKE3 derive_key(context, shared secret || th)
//!   ---- AES-256-GCM records from here, one key per direction ----
//!   Finish {token?, worker public key?, name, sig over th}                 ->
//!       <- Welcome {"ok"|CODE, worker id}
//!   ---- HTTP/2 (the worker is the client) over the same records ----
//! ```
//!
//! A hello-stage refusal is signed by the core over the hello it answers,
//! so only the core the worker pinned can stop it; anything else is treated
//! as a transport failure and the worker dials again. The core tells a
//! revoked worker apart from an unknown one only after the worker's hello
//! signature checked out: an unknown key and a bad signature get the same
//! answer.
//!
//! Versions: the first two fields of the hello and the reply (the protocol
//! name and the sender's [`ProtocolRange`]) and the layout of a refusal
//! stay the same in every protocol version, so a core can refuse a worker
//! whose hello it cannot otherwise read, and the worker can read why. The
//! core refuses a worker whose range does not overlap its own with a signed
//! `LINK_PROTOCOL_TOO_OLD` or `LINK_PROTOCOL_TOO_NEW`; neither stops the
//! worker for good, since upgrading either side resolves it.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aws_lc_rs::kem::{Ciphertext, DecapsulationKey, EncapsulationKey, ML_KEM_1024};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::crypto::{Identity, fingerprint, hex, random, verify, worker_id};
use crate::error::{ErrorKind, LinkError};
use crate::record::{Direction, SecureStream};
use crate::version::{HelloFacts, ProtocolRange, negotiate};

/// The protocol name, the first field of every hello and reply. The
/// version travels beside it as a [`ProtocolRange`].
pub const PROTO: &str = "scryer-transcode-link";
const KDF_W2C: &str = "scryer-media transcode-link/1 2026-12-04 record key worker to core";
const KDF_C2W: &str = "scryer-media transcode-link/1 2026-12-04 record key core to worker";
/// Largest handshake frame either side reads.
pub const MAX_HANDSHAKE_FRAME: usize = 32 * 1024;
/// Largest worker name and enrolment token accepted in a Finish.
pub const MAX_NAME: usize = 256;
pub const MAX_TOKEN: usize = 256;
/// ML-KEM-1024 encapsulation key and ciphertext sizes.
pub const EK_LEN: usize = 1568;
pub const CT_LEN: usize = 1568;
const NONCE_LEN: usize = 32;

fn tlv(fields: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for f in fields {
        out.extend_from_slice(&(f.len() as u32).to_be_bytes());
        out.extend_from_slice(f);
    }
    out
}

fn proto_err(detail: &'static str) -> LinkError {
    LinkError::new(ErrorKind::Protocol, detail)
}

/// Split `b` into exactly `n` length-prefixed fields.
pub fn untlv(mut b: &[u8], n: usize) -> Result<Vec<&[u8]>, LinkError> {
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        if b.len() < 4 {
            return Err(proto_err("short handshake field"));
        }
        let len = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize;
        b = &b[4..];
        if b.len() < len {
            return Err(proto_err("short handshake field"));
        }
        out.push(&b[..len]);
        b = &b[len..];
    }
    if !b.is_empty() {
        return Err(proto_err("trailing handshake bytes"));
    }
    Ok(out)
}

/// The two fields every hello and reply starts with, in every protocol
/// version: the protocol name and the sender's range.
pub fn parse_head(frame: &[u8]) -> Result<ProtocolRange, LinkError> {
    let mut b = frame;
    let mut field = || -> Result<&[u8], LinkError> {
        if b.len() < 4 {
            return Err(proto_err("short handshake field"));
        }
        let len = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize;
        if b.len() - 4 < len {
            return Err(proto_err("short handshake field"));
        }
        let (f, rest) = b[4..].split_at(len);
        b = rest;
        Ok(f)
    };
    if field()? != PROTO.as_bytes() {
        return Err(proto_err("not the transcode link"));
    }
    ProtocolRange::from_bytes(field()?).ok_or_else(|| proto_err("protocol range"))
}

/// A worker's hello, parsed (not yet verified).
#[derive(Debug)]
pub struct Hello<'a> {
    pub range: ProtocolRange,
    pub facts: HelloFacts,
    pub enrol: bool,
    /// Raw 32-byte worker id when `enrol` is false.
    pub worker_id: &'a [u8],
    pub ek: &'a [u8],
    /// Bytes the signature covers (after the "hello" label).
    pub signed: &'a [u8],
    pub sig: &'a [u8],
}

/// Parse a protocol 1 hello.
pub fn parse_hello(hello: &[u8]) -> Result<Hello<'_>, LinkError> {
    let range = parse_head(hello)?;
    let f = untlv(hello, 8)?;
    let facts = HelloFacts::decode(f[2])?;
    let enrol = match f[3] {
        b"enrol" => true,
        b"known" => false,
        _ => return Err(proto_err("hello mode")),
    };
    if (enrol && !f[4].is_empty()) || (!enrol && f[4].len() != 32) || f[5].len() != EK_LEN || f[6].len() != NONCE_LEN {
        return Err(proto_err("hello field sizes"));
    }
    let signed = &hello[..hello.len() - (4 + f[7].len())];
    Ok(Hello { range, facts, enrol, worker_id: f[4], ek: f[5], signed, sig: f[7] })
}

/// The core's reply or refusal, parsed (not yet verified). This layout is
/// the same in every protocol version.
#[derive(Debug)]
pub struct Reply<'a> {
    pub range: ProtocolRange,
    pub status: &'a [u8],
    pub ct: &'a [u8],
    pub core_public: &'a [u8],
    /// The core's clock when it answered, in Unix milliseconds.
    pub core_time_ms: u64,
    pub signed: &'a [u8],
    pub sig: &'a [u8],
}

pub fn parse_reply(reply: &[u8]) -> Result<Reply<'_>, LinkError> {
    let range = parse_head(reply)?;
    let f = untlv(reply, 8)?;
    let core_time_ms = u64::from_be_bytes(f[6].try_into().map_err(|_| proto_err("core time"))?);
    let signed = &reply[..reply.len() - (4 + f[7].len())];
    Ok(Reply { range, status: f[2], ct: f[3], core_public: f[4], core_time_ms, signed, sig: f[7] })
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// The worker's clock against the core's, read from the reply: the core's
/// time lies within `offset_ms ± uncertainty_ms` of the worker's (half the
/// round trip either way).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockReading {
    /// Core time minus worker time at the moment the core answered.
    pub offset_ms: i64,
    pub uncertainty_ms: u64,
}

impl ClockReading {
    /// The reading for a reply stamped `core_time_ms`, to a hello sent at
    /// `sent_wall_ms` (worker clock) that took `rtt_ms` to answer. An
    /// offset past what an `i64` holds saturates.
    pub fn new(core_time_ms: u64, sent_wall_ms: u64, rtt_ms: u64) -> Self {
        let midpoint = i128::from(sent_wall_ms) + i128::from(rtt_ms / 2);
        let offset = (i128::from(core_time_ms) - midpoint).clamp(i128::from(i64::MIN), i128::from(i64::MAX));
        Self { offset_ms: offset as i64, uncertainty_ms: rtt_ms.div_ceil(2) }
    }

    /// The least the clocks can be apart, given the uncertainty.
    pub fn least_skew_ms(self) -> u64 {
        self.offset_ms.unsigned_abs().saturating_sub(self.uncertainty_ms)
    }
}

/// The worker's Finish, parsed (not yet verified).
#[derive(Debug)]
pub struct Finish<'a> {
    pub token: &'a [u8],
    pub public: &'a [u8],
    pub name: &'a [u8],
    pub sig: &'a [u8],
}

pub fn parse_finish(fin: &[u8]) -> Result<Finish<'_>, LinkError> {
    let f = untlv(fin, 4)?;
    if f[0].len() > MAX_TOKEN || f[2].len() > MAX_NAME {
        return Err(proto_err("finish field sizes"));
    }
    Ok(Finish { token: f[0], public: f[1], name: f[2], sig: f[3] })
}

/// The core's Welcome: `(status, worker id)`.
pub fn parse_welcome(w: &[u8]) -> Result<(&[u8], &[u8]), LinkError> {
    let f = untlv(w, 2)?;
    Ok((f[0], f[1]))
}

async fn write_frame<S: AsyncWrite + Unpin>(io: &mut S, body: &[u8]) -> std::io::Result<()> {
    io.write_all(&(body.len() as u32).to_be_bytes()).await?;
    io.write_all(body).await?;
    io.flush().await
}

async fn read_frame<S: AsyncRead + Unpin>(io: &mut S) -> Result<Vec<u8>, LinkError> {
    let mut h = [0u8; 4];
    io.read_exact(&mut h).await?;
    let len = u32::from_be_bytes(h) as usize;
    if len > MAX_HANDSHAKE_FRAME {
        return Err(proto_err("handshake frame too large"));
    }
    let mut b = vec![0u8; len];
    io.read_exact(&mut b).await?;
    Ok(b)
}

fn keys(shared: &[u8], th: &[u8; 32]) -> (zeroize::Zeroizing<[u8; 32]>, zeroize::Zeroizing<[u8; 32]>) {
    let mut material = zeroize::Zeroizing::new(Vec::with_capacity(64));
    material.extend_from_slice(shared);
    material.extend_from_slice(th);
    (zeroize::Zeroizing::new(blake3::derive_key(KDF_W2C, &material)), zeroize::Zeroizing::new(blake3::derive_key(KDF_C2W, &material)))
}

/// A hello-stage refusal, signed by the core over the hello it answers:
/// `{name, core range, CODE, "", core public key, "", core time, sig("refuse" || hello || first seven fields)}`.
pub fn refusal_frame(core: &Identity, hello: &[u8], kind: ErrorKind) -> Vec<u8> {
    refusal_frame_with(core, hello, kind, ProtocolRange::OURS)
}

fn refusal_frame_with(core: &Identity, hello: &[u8], kind: ErrorKind, range: ProtocolRange) -> Vec<u8> {
    let body = tlv(&[PROTO.as_bytes(), &range.to_bytes(), kind.code().as_bytes(), b"", core.public(), b"", &now_ms().to_be_bytes()]);
    let sig = core.sign(&[b"refuse", hello, &body]);
    let mut out = body;
    out.extend_from_slice(&tlv(&[&sig]));
    out
}

async fn timed<T>(limit: Duration, f: impl std::future::Future<Output = Result<T, LinkError>>) -> Result<T, LinkError> {
    match tokio::time::timeout(limit, f).await {
        Ok(r) => r,
        Err(_) => Err(LinkError::new(ErrorKind::Timeout, format!("handshake did not finish within {limit:?}"))),
    }
}

/// What the worker trusts the core's key by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CorePin {
    /// First contact: BLAKE3 fingerprint from the enrolment string.
    Fingerprint(String),
    /// Later contacts: the full key saved at enrolment.
    Key(Vec<u8>),
}

/// The worker's end of a finished handshake.
pub struct ClientLink<S> {
    pub stream: SecureStream<S>,
    pub core_public: Vec<u8>,
    pub worker_id: String,
    /// The protocol version this connection speaks.
    pub protocol: u32,
    pub core_range: ProtocolRange,
    pub clock: ClockReading,
}

/// What the worker sends in its hello.
#[derive(Debug, Clone, Copy)]
pub struct ClientHello<'a> {
    /// Set only at enrolment.
    pub token: Option<&'a str>,
    pub name: &'a str,
    pub facts: &'a HelloFacts,
}

/// Worker side. The whole exchange is bounded by `limit`.
pub async fn client_handshake<S: AsyncRead + AsyncWrite + Unpin>(
    io: S,
    me: &Identity,
    pin: &CorePin,
    hello: ClientHello<'_>,
    limit: Duration,
) -> Result<ClientLink<S>, LinkError> {
    timed(limit, client_inner(io, me, pin, hello, ProtocolRange::OURS)).await
}

async fn client_inner<S: AsyncRead + AsyncWrite + Unpin>(
    mut io: S,
    me: &Identity,
    pin: &CorePin,
    h: ClientHello<'_>,
    ours: ProtocolRange,
) -> Result<ClientLink<S>, LinkError> {
    let (token, name) = (h.token, h.name);
    if name.len() > MAX_NAME || token.is_some_and(|t| t.len() > MAX_TOKEN) {
        return Err(proto_err("worker name or token too long"));
    }
    let facts = h.facts.encode();
    if facts.len() > crate::version::MAX_HELLO_FACTS {
        return Err(proto_err("hello facts too long"));
    }
    let no_key = |_| LinkError::new(ErrorKind::Io, "no ML-KEM key could be made");
    let dk = DecapsulationKey::generate(&ML_KEM_1024).map_err(no_key)?;
    let ek_bytes = dk.encapsulation_key().and_then(|ek| ek.key_bytes()).map_err(no_key)?;
    let my_id = blake3::hash(me.public());
    let (mode, wid): (&[u8], &[u8]) = if token.is_some() { (b"enrol", b"") } else { (b"known", my_id.as_bytes()) };
    let nonce_w: [u8; NONCE_LEN] = random();
    let body = tlv(&[PROTO.as_bytes(), &ours.to_bytes(), &facts, mode, wid, ek_bytes.as_ref(), &nonce_w]);
    let sig = me.sign(&[b"hello", &body]);
    let mut hello = body;
    hello.extend_from_slice(&tlv(&[&sig]));
    let (sent_at, sent_wall) = (Instant::now(), now_ms());
    write_frame(&mut io, &hello).await?;

    let reply_bytes = read_frame(&mut io).await?;
    let rtt_ms = sent_at.elapsed().as_millis() as u64;
    let reply = parse_reply(&reply_bytes)?;
    let pinned = match pin {
        CorePin::Fingerprint(fp) => fingerprint(reply.core_public).eq_ignore_ascii_case(fp.trim()),
        CorePin::Key(k) => k.as_slice() == reply.core_public,
    };
    if reply.status != b"ok" {
        // Honoured only when the pinned core signed it over this hello.
        let kind = std::str::from_utf8(reply.status).ok().and_then(ErrorKind::from_code).filter(|k| k.is_refusal_code());
        if let Some(kind) = kind
            && pinned
            && verify(reply.core_public, &[b"refuse", &hello, reply.signed], reply.sig)
        {
            let r = reply.range;
            let detail = format!("the core refused the hello; it speaks link protocols {} to {}", r.min, r.current);
            return Err(match kind {
                ErrorKind::ProtocolTooOld | ErrorKind::ProtocolTooNew => LinkError::with_protocol(kind, detail, ours, r),
                ErrorKind::TokenUnknown
                | ErrorKind::TokenUsed
                | ErrorKind::TokenExpired
                | ErrorKind::WorkerRevoked
                | ErrorKind::WorkerUnknown
                | ErrorKind::Signature
                | ErrorKind::CoreFingerprint
                | ErrorKind::CoreKeyChanged
                | ErrorKind::Busy
                | ErrorKind::Protocol
                | ErrorKind::Timeout
                | ErrorKind::Io
                | ErrorKind::PushJsonTooLarge
                | ErrorKind::PushAttachmentTooLarge
                | ErrorKind::PushMalformed
                | ErrorKind::BodyTooLarge
                | ErrorKind::Stream
                | ErrorKind::LogRecordTooLarge
                | ErrorKind::LogBatchTooLarge
                | ErrorKind::LogRate
                | ErrorKind::CheckinInvalid
                | ErrorKind::TextUnprintable
                | ErrorKind::ReportInvalid
                | ErrorKind::LeaseUnknown
                | ErrorKind::UploadOffset
                | ErrorKind::UploadQuota
                | ErrorKind::UploadMismatch
                | ErrorKind::UploadCommitted
                | ErrorKind::LogQuota
                | ErrorKind::CheckinMismatch
                | ErrorKind::NoticeInvalid
                | ErrorKind::ChunkMismatch
                | ErrorKind::UploadIncomplete
                | ErrorKind::StoreFull
                | ErrorKind::StoreFailed => LinkError::new(kind, detail),
            });
        }
        return Err(proto_err("a hello refusal that the pinned core did not sign"));
    }
    // The core judged the ranges already; a core that says yes to a range
    // it shares nothing with is broken.
    let reply_range = reply.range;
    let protocol = negotiate(ours, reply.range).map_err(|_| proto_err("the core accepted a protocol range it does not share"))?;
    if !pinned {
        return Err(match pin {
            CorePin::Fingerprint(_) => LinkError::new(ErrorKind::CoreFingerprint, "the core key does not match the enrolment fingerprint"),
            CorePin::Key(_) => LinkError::new(ErrorKind::CoreKeyChanged, "the core key is not the one pinned at enrolment"),
        });
    }
    if !verify(reply.core_public, &[b"reply", &hello, reply.signed], reply.sig) {
        return Err(LinkError::new(ErrorKind::Signature, "core reply signature"));
    }
    // The core's time is read only once the pinned core's signature covers it.
    let clock = ClockReading::new(reply.core_time_ms, sent_wall, rtt_ms);
    if reply.ct.len() != CT_LEN {
        return Err(proto_err("ciphertext size"));
    }
    let shared = dk.decapsulate(Ciphertext::from(reply.ct)).map_err(|_| proto_err("ciphertext size"))?;
    let th: [u8; 32] = *blake3::hash(&[hello.as_slice(), reply_bytes.as_slice()].concat()).as_bytes();
    let (w2c, c2w) = keys(shared.as_ref(), &th);
    let core_public = reply.core_public.to_vec();
    let mut stream = SecureStream::new(io, *w2c, Direction::WorkerToCore, *c2w);

    let fsig = me.sign(&[b"finish", &th]);
    let public: &[u8] = if token.is_some() { me.public() } else { b"" };
    write_frame(&mut stream, &tlv(&[token.unwrap_or("").as_bytes(), public, name.as_bytes(), &fsig])).await?;
    let welcome = read_frame(&mut stream).await?;
    let (status, wid) = parse_welcome(&welcome)?;
    if status != b"ok" {
        // Inside the authenticated records of the pinned core.
        let kind = std::str::from_utf8(status).ok().and_then(ErrorKind::from_code).filter(|k| k.is_refusal_code()).unwrap_or(ErrorKind::Protocol);
        return Err(LinkError::new(kind, "the core refused the worker"));
    }
    Ok(ClientLink { stream, core_public, worker_id: String::from_utf8_lossy(wid).into_owned(), protocol, core_range: reply_range, clock })
}

/// What the core knows about a worker id.
#[derive(Debug, Clone)]
pub enum WorkerRecord {
    Enrolled {
        public: Vec<u8>,
        name: String,
    },
    /// Revoked: the key is kept so the signature can be checked before the
    /// worker learns it was revoked.
    Revoked {
        public: Vec<u8>,
    },
    /// The store has no record of this worker id: a definite miss.
    Unknown,
    /// The store could not answer (an error, a timeout). The worker is
    /// refused with the retryable `LINK_BUSY`, never `LINK_WORKER_UNKNOWN`,
    /// which makes a worker stop for good.
    Unavailable,
}

/// The core's decisions about workers and tokens.
pub trait ServerPolicy: Send + Sync {
    /// Whether to spend work on this hello at all, asked before any
    /// signature check, key encapsulation or store lookup. `peer` describes
    /// where the connection came from (an address, or the stream a worker
    /// was started on); `enrol` is true for an enrolling
    /// worker (nothing about it is known yet). The core rate-limits here,
    /// per source address and overall; a `false` is answered with the
    /// retryable `LINK_BUSY`.
    fn admit(&self, peer: &str, enrol: bool) -> bool {
        let _ = (peer, enrol);
        true
    }
    fn lookup(&self, worker_id: &str) -> WorkerRecord;
    /// Check the token (issued, unexpired, unused or burned by this same
    /// key), burn it and store the worker. A worker whose Welcome was lost
    /// presents the same key and token again and must be accepted. A store
    /// failure returns [`ErrorKind::Busy`], so the worker tries again.
    /// `name` is a clean name ([`crate::text::is_clean_name`]) of at most
    /// [`MAX_NAME`] bytes.
    fn enrol(&self, token: &str, public: &[u8], name: &str) -> Result<(), ErrorKind>;
}

/// The core's end of a finished handshake.
#[derive(Debug, Clone)]
pub struct Accepted {
    pub worker_id: String,
    pub name: String,
    pub enrolled_now: bool,
    /// The protocol version this connection speaks.
    pub protocol: u32,
    pub worker_range: ProtocolRange,
    /// What the worker said about itself in its signed hello. The core
    /// judges it with [`crate::version::judge`].
    pub facts: HelloFacts,
}

/// A fixed key to spend the same verification work on for an unknown
/// worker as for a known one.
fn decoy_key() -> &'static [u8] {
    static DECOY: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    DECOY.get_or_init(|| Identity::from_seed([0x5a; 32]).public().to_vec())
}

/// Deadlines on the core's side of a handshake, which runs before the
/// worker is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandshakeDeadlines {
    /// Each frame the worker sends (its hello, then its finish) must arrive
    /// whole within this, so a peer that trickles bytes gives its
    /// handshake slot back long before `total`.
    pub frame: Duration,
    /// The whole exchange.
    pub total: Duration,
}

/// Read one frame of the worker's within `limit`.
async fn read_frame_within<S: AsyncRead + Unpin>(io: &mut S, limit: Duration, what: &str) -> Result<Vec<u8>, LinkError> {
    match tokio::time::timeout(limit, read_frame(io)).await {
        Ok(r) => r,
        Err(_) => Err(LinkError::new(ErrorKind::Timeout, format!("the worker's {what} did not arrive within {limit:?}"))),
    }
}

/// Core side, for a connection from `peer` (see [`ServerPolicy::admit`]). The core caps how many of these
/// run at once and answers the rest with [`refuse_busy`].
pub async fn server_handshake<S: AsyncRead + AsyncWrite + Unpin>(
    io: S,
    peer: &str,
    me: &Identity,
    policy: &dyn ServerPolicy,
    deadlines: HandshakeDeadlines,
) -> Result<(SecureStream<S>, Accepted), LinkError> {
    timed(deadlines.total, server_inner(io, peer, me, policy, deadlines.frame, ProtocolRange::OURS)).await
}

/// Read a hello and answer it with a signed `LINK_BUSY` refusal: the worker
/// dials again later.
pub async fn refuse_busy<S: AsyncRead + AsyncWrite + Unpin>(mut io: S, me: &Identity, deadlines: HandshakeDeadlines) -> Result<(), LinkError> {
    timed(deadlines.total, async {
        let hello = read_frame_within(&mut io, deadlines.frame, "hello").await?;
        parse_head(&hello)?;
        write_frame(&mut io, &refusal_frame(me, &hello, ErrorKind::Busy)).await?;
        Ok(())
    })
    .await
}

async fn server_inner<S: AsyncRead + AsyncWrite + Unpin>(
    mut io: S,
    peer: &str,
    me: &Identity,
    policy: &dyn ServerPolicy,
    frame: Duration,
    ours: ProtocolRange,
) -> Result<(SecureStream<S>, Accepted), LinkError> {
    let hello_bytes = read_frame_within(&mut io, frame, "hello").await?;
    let refuse = |kind: ErrorKind| refusal_frame_with(me, &hello_bytes, kind, ours);
    // The head alone decides whether the rest can be read at all.
    let worker_range = parse_head(&hello_bytes)?;
    let protocol = match negotiate(ours, worker_range) {
        Ok(p) => p,
        Err(kind) => {
            write_frame(&mut io, &refuse(kind)).await?;
            return Err(LinkError::with_protocol(
                kind,
                format!("the worker speaks link protocols {} to {}", worker_range.min, worker_range.current),
                ours,
                worker_range,
            ));
        }
    };
    let hello = parse_hello(&hello_bytes)?;
    if !policy.admit(peer, hello.enrol) {
        write_frame(&mut io, &refuse(ErrorKind::Busy)).await?;
        return Err(LinkError::new(ErrorKind::Busy, "not admitted"));
    }
    let mut known: Option<(Vec<u8>, String, String)> = None;
    if !hello.enrol {
        let wid = hex(hello.worker_id);
        let (key, revoked, name) = match policy.lookup(&wid) {
            WorkerRecord::Enrolled { public, name } => (Some(public), false, name),
            WorkerRecord::Revoked { public } => (Some(public), true, String::new()),
            WorkerRecord::Unknown => (None, false, String::new()),
            WorkerRecord::Unavailable => {
                write_frame(&mut io, &refuse(ErrorKind::Busy)).await?;
                return Err(LinkError::new(ErrorKind::Busy, format!("worker store unavailable for {wid}")));
            }
        };
        // The same work on every path, so timing does not tell them apart.
        let signed_ok = match &key {
            Some(k) => verify(k, &[b"hello", hello.signed], hello.sig) && worker_id(k) == wid,
            None => {
                let _ = verify(decoy_key(), &[b"hello", hello.signed], hello.sig);
                false
            }
        };
        if !signed_ok {
            write_frame(&mut io, &refuse(ErrorKind::WorkerUnknown)).await?;
            return Err(LinkError::new(ErrorKind::WorkerUnknown, format!("worker {wid}")));
        }
        if revoked {
            write_frame(&mut io, &refuse(ErrorKind::WorkerRevoked)).await?;
            return Err(LinkError::new(ErrorKind::WorkerRevoked, format!("worker {wid}")));
        }
        known = Some((key.unwrap_or_default(), name, wid));
    }
    // A key of the right size with values out of range is refused by the
    // encapsulation (FIPS 203 §7.2), not by the parser.
    let ek = EncapsulationKey::new(&ML_KEM_1024, hello.ek).map_err(|_| proto_err("bad ML-KEM key"))?;
    let (ct, shared) = ek.encapsulate().map_err(|_| proto_err("bad ML-KEM key"))?;
    let nonce_c: [u8; NONCE_LEN] = random();
    let body = tlv(&[PROTO.as_bytes(), &ours.to_bytes(), b"ok", ct.as_ref(), me.public(), &nonce_c, &now_ms().to_be_bytes()]);
    let sig = me.sign(&[b"reply", &hello_bytes, &body]);
    let mut reply = body;
    reply.extend_from_slice(&tlv(&[&sig]));
    write_frame(&mut io, &reply).await?;

    let th: [u8; 32] = *blake3::hash(&[hello_bytes.as_slice(), reply.as_slice()].concat()).as_bytes();
    let (w2c, c2w) = keys(shared.as_ref(), &th);
    let mut stream = SecureStream::new(io, *c2w, Direction::CoreToWorker, *w2c);
    let fin_bytes = read_frame_within(&mut stream, frame, "finish").await?;
    let fin = parse_finish(&fin_bytes)?;
    let name = match std::str::from_utf8(fin.name) {
        Ok(n) if crate::text::is_clean_name(n) => n.to_string(),
        _ => return Err(LinkError::new(ErrorKind::TextUnprintable, "worker name")),
    };
    let welcome_refuse = |kind: ErrorKind| tlv(&[kind.code().as_bytes(), b""]);
    let accepted = match known {
        Some((public, stored_name, wid)) => {
            if !verify(&public, &[b"finish", &th], fin.sig) {
                write_frame(&mut stream, &welcome_refuse(ErrorKind::WorkerUnknown)).await?;
                return Err(LinkError::new(ErrorKind::WorkerUnknown, "worker finish signature"));
            }
            Accepted { worker_id: wid, name: stored_name, enrolled_now: false, protocol, worker_range, facts: hello.facts.clone() }
        }
        None => {
            if !verify(fin.public, &[b"hello", hello.signed], hello.sig) || !verify(fin.public, &[b"finish", &th], fin.sig) {
                write_frame(&mut stream, &welcome_refuse(ErrorKind::Signature)).await?;
                return Err(LinkError::new(ErrorKind::Signature, "enrolling worker signature"));
            }
            let token = String::from_utf8_lossy(fin.token).into_owned();
            if let Err(kind) = policy.enrol(&token, fin.public, &name) {
                write_frame(&mut stream, &welcome_refuse(kind)).await?;
                return Err(LinkError::new(kind, format!("enrolment of {name}")));
            }
            Accepted { worker_id: worker_id(fin.public), name, enrolled_now: true, protocol, worker_range, facts: hello.facts.clone() }
        }
    };
    write_frame(&mut stream, &tlv(&[b"ok", accepted.worker_id.as_bytes()])).await?;
    Ok((stream, accepted))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::unhex;
    use crate::error::ProtocolMismatch;
    use std::sync::{Arc, Mutex};

    const T: Duration = Duration::from_secs(10);
    const D: HandshakeDeadlines = HandshakeDeadlines { frame: T, total: T };
    const PEER: &str = "192.0.2.7:40000";

    #[derive(Default)]
    struct Policy {
        worker: Mutex<Option<(Vec<u8>, String)>>,
        revoked: Mutex<bool>,
        store_down: Mutex<bool>,
        refuse_enrol: Mutex<bool>,
        lookups: Mutex<u32>,
        admitted_from: Mutex<Vec<String>>,
    }
    impl ServerPolicy for Policy {
        fn admit(&self, peer: &str, enrol: bool) -> bool {
            self.admitted_from.lock().unwrap().push(peer.to_string());
            !(enrol && *self.refuse_enrol.lock().unwrap())
        }
        fn lookup(&self, id: &str) -> WorkerRecord {
            *self.lookups.lock().unwrap() += 1;
            if *self.store_down.lock().unwrap() {
                return WorkerRecord::Unavailable;
            }
            match &*self.worker.lock().unwrap() {
                Some((p, _)) if *self.revoked.lock().unwrap() && worker_id(p) == id => WorkerRecord::Revoked { public: p.clone() },
                Some((p, n)) if worker_id(p) == id => WorkerRecord::Enrolled { public: p.clone(), name: n.clone() },
                _ => WorkerRecord::Unknown,
            }
        }
        fn enrol(&self, token: &str, public: &[u8], name: &str) -> Result<(), ErrorKind> {
            if token != "good" {
                return Err(ErrorKind::TokenUnknown);
            }
            *self.worker.lock().unwrap() = Some((public.to_vec(), name.into()));
            Ok(())
        }
    }

    fn facts() -> HelloFacts {
        use crate::version::{Distribution, Platform, Semver};
        HelloFacts { worker_version: Semver::parse("1.2.3").unwrap(), platform: Platform::this_build(), distribution: Distribution::Standalone }
    }

    fn kem_public() -> Vec<u8> {
        DecapsulationKey::generate(&ML_KEM_1024).unwrap().encapsulation_key().unwrap().key_bytes().unwrap().as_ref().to_vec()
    }

    /// Keys and ciphertexts are the FIPS 203 encodings: a known ciphertext
    /// opens to the known secret, and a known key is taken as it is.
    #[test]
    fn ml_kem_opens_a_known_ciphertext() {
        let dk_bytes = unhex(crate::vectors::ML_KEM_1024_DK).unwrap();
        let ct = unhex(crate::vectors::ML_KEM_1024_CT).unwrap();
        assert_eq!(ct.len(), CT_LEN);
        let dk = DecapsulationKey::new(&ML_KEM_1024, &dk_bytes).unwrap();
        let shared = dk.decapsulate(Ciphertext::from(ct.as_slice())).unwrap();
        assert_eq!(hex(shared.as_ref()), "7b8f1fa6ebaf42c052d945aa5d5f880199d9b46dfc9b2e5ee29fcd0e0c56f5ec");

        // The decapsulation key holds its public half after the first 1536 bytes.
        let ek_bytes = &dk_bytes[1536..1536 + EK_LEN];
        assert_eq!(fingerprint(ek_bytes), "0373d7efa77073882491c2c884bedb981f96d051ca8cd73f0982447546542d8c");
        let ek = EncapsulationKey::new(&ML_KEM_1024, ek_bytes).unwrap();
        assert_eq!(ek.key_bytes().unwrap().as_ref(), ek_bytes);
        let (ct, shared) = ek.encapsulate().unwrap();
        assert_eq!(ct.as_ref().len(), CT_LEN);
        assert_eq!(dk.decapsulate(ct).unwrap().as_ref(), shared.as_ref());
    }

    /// A signed hello whose ML-KEM key has the right size and values out of
    /// range is refused as malformed, and gets no reply.
    #[tokio::test]
    async fn a_malformed_ml_kem_key_is_refused() {
        let (mut a, b) = tokio::io::duplex(1 << 16);
        let body = tlv(&[PROTO.as_bytes(), &ProtocolRange::OURS.to_bytes(), &facts().encode(), b"enrol", b"", &[0xff; EK_LEN], &random::<32>()]);
        let sig = Identity::generate().sign(&[b"hello", &body]);
        let mut hello = body;
        hello.extend_from_slice(&tlv(&[&sig]));
        write_frame(&mut a, &hello).await.unwrap();
        let e = server_handshake(b, PEER, &Identity::generate(), &Policy::default(), D).await.err().unwrap();
        assert_eq!(e.kind(), ErrorKind::Protocol);
        assert_eq!(a.read(&mut [0; 1]).await.unwrap(), 0);
    }

    async fn dial(
        io: tokio::io::DuplexStream,
        worker: &Identity,
        pin: &CorePin,
        token: Option<&str>,
        range: ProtocolRange,
    ) -> Result<ClientLink<tokio::io::DuplexStream>, LinkError> {
        let f = facts();
        timed(T, client_inner(io, worker, pin, ClientHello { token, name: "Fixture Worker", facts: &f }, range)).await
    }

    async fn run_with(
        core: &Arc<Identity>,
        policy: &Arc<Policy>,
        worker: &Identity,
        pin: CorePin,
        token: Option<&str>,
        worker_range: ProtocolRange,
        core_range: ProtocolRange,
    ) -> (Result<ClientLink<tokio::io::DuplexStream>, LinkError>, Result<Accepted, LinkError>) {
        let (a, b) = tokio::io::duplex(1 << 16);
        let (c, p) = (core.clone(), policy.clone());
        let server = tokio::spawn(async move { timed(T, server_inner(b, PEER, &c, p.as_ref(), T, core_range)).await.map(|(_, acc)| acc) });
        let client = dial(a, worker, &pin, token, worker_range).await;
        (client, server.await.unwrap())
    }

    async fn run(
        core: &Arc<Identity>,
        policy: &Arc<Policy>,
        worker: &Identity,
        pin: CorePin,
        token: Option<&str>,
    ) -> (Result<ClientLink<tokio::io::DuplexStream>, LinkError>, Result<Accepted, LinkError>) {
        run_with(core, policy, worker, pin, token, ProtocolRange::OURS, ProtocolRange::OURS).await
    }

    #[tokio::test]
    async fn enrols_then_reconnects_and_carries_data() {
        let core = Arc::new(Identity::generate());
        let worker = Identity::generate();
        let policy = Arc::new(Policy::default());
        for (pin, token) in [(CorePin::Fingerprint(core.fingerprint()), Some("good")), (CorePin::Key(core.public().to_vec()), None)] {
            let (a, b) = tokio::io::duplex(1 << 16);
            let (c, p) = (core.clone(), policy.clone());
            let server = tokio::spawn(async move { server_handshake(b, PEER, &c, p.as_ref(), D).await });
            let f = facts();
            let mut client = client_handshake(a, &worker, &pin, ClientHello { token, name: "Fixture Worker", facts: &f }, T).await.unwrap();
            let (mut s, acc) = server.await.unwrap().unwrap();
            assert_eq!(acc.name, "Fixture Worker");
            assert_eq!(acc.worker_id, worker.fingerprint());
            assert_eq!(client.worker_id, worker.fingerprint());
            assert_eq!(acc.enrolled_now, token.is_some());
            assert_eq!(acc.facts, f);
            assert_eq!((acc.protocol, client.protocol), (crate::PROTOCOL_VERSION, crate::PROTOCOL_VERSION));
            assert_eq!(acc.worker_range, ProtocolRange::OURS);
            assert_eq!(client.core_range, ProtocolRange::OURS);
            // Same clock on both ends: the reading brackets zero, give or take
            // the millisecond both times are cut to.
            assert!(client.clock.least_skew_ms() <= 1, "{:?}", client.clock);
            client.stream.write_all(b"ping").await.unwrap();
            client.stream.flush().await.unwrap();
            let mut got = [0u8; 4];
            s.read_exact(&mut got).await.unwrap();
            assert_eq!(&got, b"ping");
        }
        assert_eq!(*policy.admitted_from.lock().unwrap(), [PEER, PEER], "the policy is asked with the connection's address");
    }

    /// A peer that sends nothing, or only part of its hello, gives its
    /// handshake slot back at the frame deadline, long before the whole
    /// handshake's; the same holds for a busy answer.
    #[tokio::test(start_paused = true)]
    async fn a_trickled_hello_times_out_at_the_frame_deadline() {
        let core = Identity::generate();
        let policy = Policy::default();
        let d = HandshakeDeadlines { frame: Duration::from_secs(5), total: Duration::from_secs(3600) };
        for sent in [&[][..], &[0, 0][..], &[0, 0, 1, 0, b'x'][..]] {
            let (mut a, b) = tokio::io::duplex(1 << 16);
            a.write_all(sent).await.unwrap();
            let start = tokio::time::Instant::now();
            let e = server_handshake(b, PEER, &core, &policy, d).await.err().unwrap();
            assert_eq!(e.kind(), ErrorKind::Timeout, "{sent:?}");
            assert!(start.elapsed() >= d.frame && start.elapsed() < d.total, "{sent:?} {:?}", start.elapsed());

            let (mut a2, b2) = tokio::io::duplex(1 << 16);
            a2.write_all(sent).await.unwrap();
            let start = tokio::time::Instant::now();
            assert_eq!(refuse_busy(b2, &core, d).await.unwrap_err().kind(), ErrorKind::Timeout, "{sent:?}");
            assert!(start.elapsed() >= d.frame && start.elapsed() < d.total, "{sent:?} {:?}", start.elapsed());
            drop((a, a2));
        }
        assert!(policy.admitted_from.lock().unwrap().is_empty());
    }

    /// An enrolling peer that sends a good hello and then holds back its
    /// finish also loses its slot at the frame deadline.
    #[tokio::test(start_paused = true)]
    async fn a_withheld_finish_times_out_at_the_frame_deadline() {
        let core = Arc::new(Identity::generate());
        let policy = Arc::new(Policy::default());
        let d = HandshakeDeadlines { frame: Duration::from_secs(5), total: Duration::from_secs(3600) };
        let (mut a, b) = tokio::io::duplex(1 << 16);
        let (c, p) = (core.clone(), policy.clone());
        let server = tokio::spawn(async move {
            let start = tokio::time::Instant::now();
            let r = server_handshake(b, PEER, &c, p.as_ref(), d).await.map(|_| ());
            (r, start.elapsed())
        });
        let worker = Identity::generate();
        let ek = kem_public();
        let body = tlv(&[PROTO.as_bytes(), &ProtocolRange::OURS.to_bytes(), &facts().encode(), b"enrol", b"", &ek, &random::<32>()]);
        let sig = worker.sign(&[b"hello", &body]);
        let mut hello = body;
        hello.extend_from_slice(&tlv(&[&sig]));
        write_frame(&mut a, &hello).await.unwrap();
        let reply = read_frame(&mut a).await.unwrap();
        assert_eq!(parse_reply(&reply).unwrap().status, b"ok");
        let (r, took) = server.await.unwrap();
        assert_eq!(r.unwrap_err().kind(), ErrorKind::Timeout);
        assert!(took >= d.frame && took < d.total, "{took:?}");
        assert_eq!(*policy.admitted_from.lock().unwrap(), [PEER]);
        assert!(policy.worker.lock().unwrap().is_none());
    }

    /// A worker whose protocols do not overlap the core's is
    /// refused in the hello with a signed code that does not stop it for
    /// good; overlapping ranges agree on the newest shared version.
    #[tokio::test]
    async fn protocol_ranges_are_refused_or_negotiated_in_the_hello() {
        let core = Arc::new(Identity::generate());
        let worker = Identity::generate();
        let policy = Arc::new(Policy::default());
        let pin = || CorePin::Key(core.public().to_vec());
        run(&core, &policy, &worker, CorePin::Fingerprint(core.fingerprint()), Some("good")).await.0.unwrap();
        let r = |current, min| ProtocolRange { current, min };
        for (w, c, want) in [(r(1, 1), r(3, 2), ErrorKind::ProtocolTooOld), (r(5, 4), r(3, 2), ErrorKind::ProtocolTooNew)] {
            let (client, server) = run_with(&core, &policy, &worker, pin(), None, w, c).await;
            let e = client.err().unwrap();
            assert_eq!(e.kind(), want);
            assert!(!e.is_final(), "{e}");
            assert!(e.detail().contains("2 to 3"), "{e}");
            assert_eq!(e.protocol(), Some(ProtocolMismatch { ours: w, peer: c }), "the worker's error names both ranges");
            let e = server.unwrap_err();
            assert_eq!(e.kind(), want);
            assert_eq!(e.protocol(), Some(ProtocolMismatch { ours: c, peer: w }), "the core's error names both ranges");
        }
        // An unsigned version refusal is a transport failure, like any other.
        let e = refused_with(
            |_| tlv(&[PROTO.as_bytes(), &ProtocolRange::OURS.to_bytes(), ErrorKind::ProtocolTooOld.code().as_bytes(), b"", b"", b"", &[0; 8], b""]),
            pin(),
        )
        .await;
        assert_eq!(e.kind(), ErrorKind::Protocol);
        assert_eq!(e.protocol(), None);
        // Overlapping ranges: the newest version both speak. Only protocol
        // 1 exists, so a newer worker still has to include it.
        let (client, server) = run_with(&core, &policy, &worker, pin(), None, r(4, 1), ProtocolRange::OURS).await;
        assert_eq!(client.unwrap().protocol, 1);
        let acc = server.unwrap();
        assert_eq!((acc.protocol, acc.worker_range), (1, r(4, 1)));
    }

    #[tokio::test]
    async fn a_wrong_fingerprint_stops_the_worker_before_it_sends_anything_secret() {
        let core = Arc::new(Identity::generate());
        let policy = Arc::new(Policy::default());
        let (c, _) = run(&core, &policy, &Identity::generate(), CorePin::Fingerprint(Identity::generate().fingerprint()), Some("good")).await;
        assert_eq!(c.err().unwrap().kind(), ErrorKind::CoreFingerprint);
        assert!(policy.worker.lock().unwrap().is_none(), "the token reached the core");
    }

    /// A store that cannot answer is a retryable refusal, never the final
    /// `WORKER_UNKNOWN`; an enrol hello the core does not admit costs no
    /// lookup or crypto and is retryable too; a worker name with a control
    /// character is refused before the policy sees it.
    #[tokio::test]
    async fn store_errors_and_admission_are_retryable_and_names_are_clean() {
        let core = Arc::new(Identity::generate());
        let worker = Identity::generate();
        let policy = Arc::new(Policy::default());
        let pin = || CorePin::Key(core.public().to_vec());
        run(&core, &policy, &worker, CorePin::Fingerprint(core.fingerprint()), Some("good")).await.0.unwrap();
        *policy.store_down.lock().unwrap() = true;
        let (c, s) = run(&core, &policy, &worker, pin(), None).await;
        let e = c.err().unwrap();
        assert_eq!(e.kind(), ErrorKind::Busy);
        assert!(!e.is_final());
        assert_eq!(s.unwrap_err().kind(), ErrorKind::Busy);
        *policy.store_down.lock().unwrap() = false;
        run(&core, &policy, &worker, pin(), None).await.0.unwrap();

        let fresh = Arc::new(Policy::default());
        *fresh.refuse_enrol.lock().unwrap() = true;
        let (c, s) = run(&core, &fresh, &Identity::generate(), CorePin::Fingerprint(core.fingerprint()), Some("good")).await;
        assert_eq!(c.err().unwrap().kind(), ErrorKind::Busy);
        assert_eq!(s.unwrap_err().kind(), ErrorKind::Busy);
        assert!(fresh.worker.lock().unwrap().is_none());
        assert_eq!(*fresh.lookups.lock().unwrap(), 0);

        let fresh = Arc::new(Policy::default());
        for bad in ["Evil\nWorker", "x\u{202E}y", "\x1b[2J"] {
            let (a, b) = tokio::io::duplex(1 << 16);
            let (cc, p) = (core.clone(), fresh.clone());
            let server = tokio::spawn(async move { server_handshake(b, PEER, &cc, p.as_ref(), D).await.map(|_| ()) });
            let f = facts();
            let pin = CorePin::Fingerprint(core.fingerprint());
            let _ = client_handshake(a, &Identity::generate(), &pin, ClientHello { token: Some("good"), name: bad, facts: &f }, T).await;
            assert_eq!(server.await.unwrap().unwrap_err().kind(), ErrorKind::TextUnprintable, "{bad:?}");
        }
        assert!(fresh.worker.lock().unwrap().is_none(), "an unclean name reached the store");
    }

    /// An unknown key and a known key with a bad signature get the
    /// same refusal; a revoked worker learns it only after its signature
    /// checked out.
    #[tokio::test]
    async fn revoked_is_told_apart_only_after_a_good_signature() {
        let core = Arc::new(Identity::generate());
        let worker = Identity::generate();
        let policy = Arc::new(Policy::default());
        let pin = || CorePin::Key(core.public().to_vec());
        run(&core, &policy, &worker, CorePin::Fingerprint(core.fingerprint()), Some("good")).await.0.unwrap();
        *policy.revoked.lock().unwrap() = true;
        let (c, s) = run(&core, &policy, &worker, pin(), None).await;
        assert_eq!(c.err().unwrap().kind(), ErrorKind::WorkerRevoked);
        assert_eq!(s.err().unwrap().kind(), ErrorKind::WorkerRevoked);
        // An unknown worker.
        let (c, _) = run(&core, &policy, &Identity::generate(), pin(), None).await;
        assert_eq!(c.err().unwrap().kind(), ErrorKind::WorkerUnknown);
        // Someone claiming the revoked worker's id without its key: the
        // hello is built by hand with the revoked id and another key's
        // signature.
        let (mut a, b) = tokio::io::duplex(1 << 16);
        let (cc, p) = (core.clone(), policy.clone());
        let server = tokio::spawn(async move { server_handshake(b, PEER, &cc, p.as_ref(), D).await.map(|_| ()) });
        let ek = kem_public();
        let body = tlv(&[
            PROTO.as_bytes(),
            &ProtocolRange::OURS.to_bytes(),
            &facts().encode(),
            b"known",
            blake3::hash(worker.public()).as_bytes(),
            &ek,
            &random::<32>(),
        ]);
        let sig = Identity::generate().sign(&[b"hello", &body]);
        let mut hello = body;
        hello.extend_from_slice(&tlv(&[&sig]));
        write_frame(&mut a, &hello).await.unwrap();
        let reply = read_frame(&mut a).await.unwrap();
        let r = parse_reply(&reply).unwrap();
        assert_eq!(r.status, ErrorKind::WorkerUnknown.code().as_bytes());
        assert_eq!(server.await.unwrap().unwrap_err().kind(), ErrorKind::WorkerUnknown);
    }

    async fn refused_with(make: impl FnOnce(&[u8]) -> Vec<u8> + Send + 'static, pin: CorePin) -> LinkError {
        let (a, mut b) = tokio::io::duplex(1 << 16);
        let server = tokio::spawn(async move {
            let hello = read_frame(&mut b).await.unwrap();
            write_frame(&mut b, &make(&hello)).await.unwrap();
        });
        let err = dial(a, &Identity::generate(), &pin, None, ProtocolRange::OURS).await.err().expect("refused");
        server.await.unwrap();
        err
    }

    /// Only a refusal the pinned core signed over this very hello
    /// stops a worker for good.
    #[tokio::test]
    async fn hello_refusals_count_only_when_signed_by_the_pinned_core() {
        let core = Arc::new(Identity::generate());
        let pin = || CorePin::Key(core.public().to_vec());
        let e = refused_with(
            |_| tlv(&[PROTO.as_bytes(), &ProtocolRange::OURS.to_bytes(), ErrorKind::WorkerRevoked.code().as_bytes(), b"", b"", b"", &[0; 8], b""]),
            pin(),
        )
        .await;
        assert!(!e.is_final(), "unsigned refusal honoured: {e}");
        let other = Identity::generate();
        let e = refused_with(move |h| refusal_frame(&other, h, ErrorKind::WorkerRevoked), pin()).await;
        assert!(!e.is_final(), "foreign refusal honoured: {e}");
        let c = core.clone();
        let e = refused_with(move |h| refusal_frame(&c, h, ErrorKind::WorkerRevoked), pin()).await;
        assert_eq!(e.kind(), ErrorKind::WorkerRevoked);
        assert!(e.is_final());
        let c = core.clone();
        let e = refused_with(move |_| refusal_frame(&c, b"an earlier hello", ErrorKind::WorkerRevoked), pin()).await;
        assert!(!e.is_final(), "replayed refusal honoured: {e}");
        // A signed busy answer is a refusal, but the worker dials again.
        let c = core.clone();
        let e = refused_with(move |h| refusal_frame(&c, h, ErrorKind::Busy), pin()).await;
        assert_eq!(e.kind(), ErrorKind::Busy);
        assert!(!e.is_final());
        // A code that is not a refusal is never honoured as one.
        let c = core.clone();
        let e = refused_with(move |h| refusal_frame(&c, h, ErrorKind::CoreKeyChanged), pin()).await;
        assert_eq!(e.kind(), ErrorKind::Protocol);
    }

    #[tokio::test]
    async fn refuse_busy_answers_with_a_signed_busy() {
        let core = Arc::new(Identity::generate());
        let (a, b) = tokio::io::duplex(1 << 16);
        let c = core.clone();
        let server = tokio::spawn(async move { refuse_busy(b, &c, D).await });
        let e = dial(a, &Identity::generate(), &CorePin::Key(core.public().to_vec()), None, ProtocolRange::OURS).await.err().unwrap();
        assert_eq!(e.kind(), ErrorKind::Busy);
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_silent_peer_times_out() {
        let (a, _b) = tokio::io::duplex(1 << 16);
        let f = facts();
        let e = client_handshake(a, &Identity::generate(), &CorePin::Key(vec![]), ClientHello { token: None, name: "w", facts: &f }, Duration::from_millis(50))
            .await
            .err()
            .unwrap();
        assert_eq!(e.kind(), ErrorKind::Timeout);
        assert!(!e.is_final());
    }

    #[test]
    fn clock_readings_allow_for_the_round_trip() {
        assert_eq!(ClockReading { offset_ms: 400_000, uncertainty_ms: 50 }.least_skew_ms(), 399_950);
        assert_eq!(ClockReading { offset_ms: -40, uncertainty_ms: 50 }.least_skew_ms(), 0);
        assert_eq!(ClockReading { offset_ms: i64::MIN, uncertainty_ms: 0 }.least_skew_ms(), 1 << 63);
        assert_eq!(ClockReading::new(1_000_500, 1_000_000, 100), ClockReading { offset_ms: 450, uncertainty_ms: 50 });
        assert_eq!(ClockReading::new(1_000, 1_000_000, 101), ClockReading { offset_ms: -999_050, uncertainty_ms: 51 });
        // Times no real clock gives saturate instead of overflowing.
        assert_eq!(ClockReading::new(u64::MAX, 0, 0).offset_ms, i64::MAX);
        assert_eq!(ClockReading::new(0, u64::MAX, u64::MAX).offset_ms, i64::MIN);
        assert_eq!(ClockReading::new(u64::MAX, u64::MAX, 0).offset_ms, 0);
    }

    /// A reply carrying a core time no clock gives is refused like any
    /// other reply that is not the pinned core's, and the time is never
    /// read before the signature check.
    #[tokio::test]
    async fn an_unsigned_reply_with_an_extreme_core_time_is_refused() {
        let core = Arc::new(Identity::generate());
        for time in [u64::MAX, 1 << 63, 0] {
            let pin = CorePin::Key(core.public().to_vec());
            let c = core.clone();
            let e = refused_with(
                move |_| {
                    let body = tlv(&[PROTO.as_bytes(), &ProtocolRange::OURS.to_bytes(), b"ok", &[0; CT_LEN], c.public(), &[0; 32], &time.to_be_bytes()]);
                    let mut out = body;
                    out.extend_from_slice(&tlv(&[b"not a signature"]));
                    out
                },
                pin,
            )
            .await;
            assert_eq!(e.kind(), ErrorKind::Signature, "{time}");
        }
    }

    #[test]
    fn parsers_refuse_malformed_frames() {
        let range = ProtocolRange::OURS.to_bytes();
        let f = facts().encode();
        assert!(untlv(&[0, 0, 0, 5, 1], 1).is_err());
        assert!(untlv(&[0, 0, 0, 0, 9], 1).is_err());
        assert!(parse_head(&tlv(&[b"something-else", &range])).is_err());
        assert!(parse_head(&tlv(&[PROTO.as_bytes(), &[0; 8]])).is_err());
        assert_eq!(parse_head(&tlv(&[PROTO.as_bytes(), &range, b"anything a later version adds"])).unwrap(), ProtocolRange::OURS);
        assert!(parse_hello(&tlv(&[PROTO.as_bytes(), &range, &f, b"other", b"", &[0; EK_LEN], &[0; 32], b""])).is_err());
        assert!(parse_hello(&tlv(&[PROTO.as_bytes(), &range, &f, b"known", b"short", &[0; EK_LEN], &[0; 32], b""])).is_err());
        assert!(parse_hello(&tlv(&[PROTO.as_bytes(), &range, b"{}", b"enrol", b"", &[0; EK_LEN], &[0; 32], b"s"])).is_err());
        assert!(parse_hello(&tlv(&[PROTO.as_bytes(), &range, &f, b"enrol", b"", &[0; EK_LEN], &[0; 32], b"s"])).is_ok());
        assert!(parse_reply(&tlv(&[PROTO.as_bytes(), &range, b"ok", b"", b"", b"", &[0; 7], b""])).is_err());
        assert!(parse_finish(&tlv(&[&[b'x'; MAX_TOKEN + 1], b"", b"", b""])).is_err());
    }
}
