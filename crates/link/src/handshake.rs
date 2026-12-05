//! The handshake: post-quantum only. No elliptic curves, no RSA, no TLS.
//!
//! ```text
//! worker                                           core
//!   Hello {proto, mode, worker id?, ML-KEM-1024 ek, nonce} + ML-DSA-87 sig ->
//!       <- Reply {proto, "ok"|CODE, ct, core ML-DSA-87 key, nonce} + sig over hello||reply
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

use std::time::Duration;

use ml_kem::{Decapsulate, Encapsulate, Kem, KeyExport, MlKem1024, TryKeyInit};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::crypto::{Identity, fingerprint, hex, random, verify, worker_id};
use crate::error::{ErrorKind, LinkError};
use crate::record::{Direction, SecureStream};

/// The protocol name and version carried in every hello and reply.
pub const PROTO: &str = "scryer-transcode-link/1";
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

/// A worker's hello, parsed (not yet verified).
#[derive(Debug)]
pub struct Hello<'a> {
    pub proto: &'a [u8],
    pub enrol: bool,
    /// Raw 32-byte worker id when `enrol` is false.
    pub worker_id: &'a [u8],
    pub ek: &'a [u8],
    /// Bytes the signature covers (after the "hello" label).
    pub signed: &'a [u8],
    pub sig: &'a [u8],
}

pub fn parse_hello(hello: &[u8]) -> Result<Hello<'_>, LinkError> {
    let f = untlv(hello, 6)?;
    let enrol = match f[1] {
        b"enrol" => true,
        b"known" => false,
        _ => return Err(proto_err("hello mode")),
    };
    if (enrol && !f[2].is_empty()) || (!enrol && f[2].len() != 32) || f[3].len() != EK_LEN || f[4].len() != NONCE_LEN {
        return Err(proto_err("hello field sizes"));
    }
    let signed = &hello[..hello.len() - (4 + f[5].len())];
    Ok(Hello { proto: f[0], enrol, worker_id: f[2], ek: f[3], signed, sig: f[5] })
}

/// The core's reply, parsed (not yet verified).
#[derive(Debug)]
pub struct Reply<'a> {
    pub proto: &'a [u8],
    pub status: &'a [u8],
    pub ct: &'a [u8],
    pub core_public: &'a [u8],
    pub signed: &'a [u8],
    pub sig: &'a [u8],
}

pub fn parse_reply(reply: &[u8]) -> Result<Reply<'_>, LinkError> {
    let f = untlv(reply, 6)?;
    let signed = &reply[..reply.len() - (4 + f[5].len())];
    Ok(Reply { proto: f[0], status: f[1], ct: f[2], core_public: f[3], signed, sig: f[5] })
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
/// `{proto, CODE, "", core public key, "", sig("refuse" || hello || first five fields)}`.
pub fn refusal_frame(core: &Identity, hello: &[u8], kind: ErrorKind) -> Vec<u8> {
    let body = tlv(&[PROTO.as_bytes(), kind.code().as_bytes(), b"", core.public(), b""]);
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
}

/// Worker side. `token` is set only at enrolment. The whole exchange is
/// bounded by `limit`.
pub async fn client_handshake<S: AsyncRead + AsyncWrite + Unpin>(
    io: S,
    me: &Identity,
    pin: &CorePin,
    token: Option<&str>,
    name: &str,
    limit: Duration,
) -> Result<ClientLink<S>, LinkError> {
    timed(limit, client_inner(io, me, pin, token, name)).await
}

async fn client_inner<S: AsyncRead + AsyncWrite + Unpin>(
    mut io: S,
    me: &Identity,
    pin: &CorePin,
    token: Option<&str>,
    name: &str,
) -> Result<ClientLink<S>, LinkError> {
    if name.len() > MAX_NAME || token.is_some_and(|t| t.len() > MAX_TOKEN) {
        return Err(proto_err("worker name or token too long"));
    }
    let (dk, ek) = MlKem1024::generate_keypair();
    let ek_bytes = ek.to_bytes();
    let my_id = blake3::hash(me.public());
    let (mode, wid): (&[u8], &[u8]) = if token.is_some() { (b"enrol", b"") } else { (b"known", my_id.as_bytes()) };
    let nonce_w: [u8; NONCE_LEN] = random();
    let body = tlv(&[PROTO.as_bytes(), mode, wid, &ek_bytes, &nonce_w]);
    let sig = me.sign(&[b"hello", &body]);
    let mut hello = body;
    hello.extend_from_slice(&tlv(&[&sig]));
    write_frame(&mut io, &hello).await?;

    let reply_bytes = read_frame(&mut io).await?;
    let reply = parse_reply(&reply_bytes)?;
    let pinned = match pin {
        CorePin::Fingerprint(fp) => fingerprint(reply.core_public).eq_ignore_ascii_case(fp.trim()),
        CorePin::Key(k) => k.as_slice() == reply.core_public,
    };
    if reply.status != b"ok" {
        // Honoured only when the pinned core signed it over this hello.
        let kind = std::str::from_utf8(reply.status).ok().and_then(ErrorKind::from_code).filter(|k| k.is_refusal_code());
        if let Some(kind) = kind {
            if pinned && verify(reply.core_public, &[b"refuse", &hello, reply.signed], reply.sig) {
                return Err(LinkError::new(kind, "the core refused the hello"));
            }
        }
        return Err(proto_err("a hello refusal that the pinned core did not sign"));
    }
    if reply.proto != PROTO.as_bytes() {
        return Err(LinkError::new(ErrorKind::Version, format!("the core speaks {:?}", String::from_utf8_lossy(reply.proto))));
    }
    if !pinned {
        return Err(match pin {
            CorePin::Fingerprint(_) => LinkError::new(ErrorKind::CoreFingerprint, "the core key does not match the enrolment fingerprint"),
            CorePin::Key(_) => LinkError::new(ErrorKind::CoreKeyChanged, "the core key is not the one pinned at enrolment"),
        });
    }
    if !verify(reply.core_public, &[b"reply", &hello, reply.signed], reply.sig) {
        return Err(LinkError::new(ErrorKind::Signature, "core reply signature"));
    }
    if reply.ct.len() != CT_LEN {
        return Err(proto_err("ciphertext size"));
    }
    let shared = dk.decapsulate_slice(reply.ct).map_err(|_| proto_err("ciphertext size"))?;
    let th: [u8; 32] = *blake3::hash(&[hello.as_slice(), reply_bytes.as_slice()].concat()).as_bytes();
    let (w2c, c2w) = keys(&shared, &th);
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
    Ok(ClientLink { stream, core_public, worker_id: String::from_utf8_lossy(wid).into_owned() })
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
    Unknown,
}

/// The core's decisions about workers and tokens.
pub trait ServerPolicy: Send + Sync {
    fn lookup(&self, worker_id: &str) -> WorkerRecord;
    /// Check the token (issued, unexpired, unused or burned by this same
    /// key), burn it and store the worker. A worker whose Welcome was lost
    /// presents the same key and token again and must be accepted.
    fn enrol(&self, token: &str, public: &[u8], name: &str) -> Result<(), ErrorKind>;
}

/// The core's end of a finished handshake.
#[derive(Debug, Clone)]
pub struct Accepted {
    pub worker_id: String,
    pub name: String,
    pub enrolled_now: bool,
}

/// A fixed key to spend the same verification work on for an unknown
/// worker as for a known one.
fn decoy_key() -> &'static [u8] {
    static DECOY: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    DECOY.get_or_init(|| Identity::from_seed([0x5a; 32]).public().to_vec())
}

/// Core side. The whole exchange is bounded by `limit`. The core caps how
/// many of these run at once and answers the rest with [`refuse_busy`].
pub async fn server_handshake<S: AsyncRead + AsyncWrite + Unpin>(
    io: S,
    me: &Identity,
    policy: &dyn ServerPolicy,
    limit: Duration,
) -> Result<(SecureStream<S>, Accepted), LinkError> {
    timed(limit, server_inner(io, me, policy)).await
}

/// Read a hello and answer it with a signed `LINK_BUSY` refusal: the worker
/// dials again later.
pub async fn refuse_busy<S: AsyncRead + AsyncWrite + Unpin>(mut io: S, me: &Identity, limit: Duration) -> Result<(), LinkError> {
    timed(limit, async {
        let hello = read_frame(&mut io).await?;
        parse_hello(&hello)?;
        write_frame(&mut io, &refusal_frame(me, &hello, ErrorKind::Busy)).await?;
        Ok(())
    })
    .await
}

async fn server_inner<S: AsyncRead + AsyncWrite + Unpin>(
    mut io: S,
    me: &Identity,
    policy: &dyn ServerPolicy,
) -> Result<(SecureStream<S>, Accepted), LinkError> {
    let hello_bytes = read_frame(&mut io).await?;
    let hello = parse_hello(&hello_bytes)?;
    let refuse = |kind: ErrorKind| refusal_frame(me, &hello_bytes, kind);
    if hello.proto != PROTO.as_bytes() {
        write_frame(&mut io, &refuse(ErrorKind::Version)).await?;
        return Err(LinkError::new(ErrorKind::Version, format!("the worker speaks {:?}", String::from_utf8_lossy(hello.proto))));
    }
    let mut known: Option<(Vec<u8>, String, String)> = None;
    if !hello.enrol {
        let wid = hex(hello.worker_id);
        let (key, revoked, name) = match policy.lookup(&wid) {
            WorkerRecord::Enrolled { public, name } => (Some(public), false, name),
            WorkerRecord::Revoked { public } => (Some(public), true, String::new()),
            WorkerRecord::Unknown => (None, false, String::new()),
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
    let ek = ml_kem::ml_kem_1024::EncapsulationKey::new_from_slice(hello.ek).map_err(|_| proto_err("bad ML-KEM key"))?;
    let (ct, shared) = ek.encapsulate();
    let nonce_c: [u8; NONCE_LEN] = random();
    let body = tlv(&[PROTO.as_bytes(), b"ok", &ct, me.public(), &nonce_c]);
    let sig = me.sign(&[b"reply", &hello_bytes, &body]);
    let mut reply = body;
    reply.extend_from_slice(&tlv(&[&sig]));
    write_frame(&mut io, &reply).await?;

    let th: [u8; 32] = *blake3::hash(&[hello_bytes.as_slice(), reply.as_slice()].concat()).as_bytes();
    let (w2c, c2w) = keys(&shared, &th);
    let mut stream = SecureStream::new(io, *c2w, Direction::CoreToWorker, *w2c);
    let fin_bytes = read_frame(&mut stream).await?;
    let fin = parse_finish(&fin_bytes)?;
    let name = String::from_utf8_lossy(fin.name).into_owned();
    let welcome_refuse = |kind: ErrorKind| tlv(&[kind.code().as_bytes(), b""]);
    let accepted = match known {
        Some((public, stored_name, wid)) => {
            if !verify(&public, &[b"finish", &th], fin.sig) {
                write_frame(&mut stream, &welcome_refuse(ErrorKind::WorkerUnknown)).await?;
                return Err(LinkError::new(ErrorKind::WorkerUnknown, "worker finish signature"));
            }
            Accepted { worker_id: wid, name: stored_name, enrolled_now: false }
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
            Accepted { worker_id: worker_id(fin.public), name, enrolled_now: true }
        }
    };
    write_frame(&mut stream, &tlv(&[b"ok", accepted.worker_id.as_bytes()])).await?;
    Ok((stream, accepted))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    const T: Duration = Duration::from_secs(10);

    #[derive(Default)]
    struct Policy {
        worker: Mutex<Option<(Vec<u8>, String)>>,
        revoked: Mutex<bool>,
    }
    impl ServerPolicy for Policy {
        fn lookup(&self, id: &str) -> WorkerRecord {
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

    async fn run(
        core: &Arc<Identity>,
        policy: &Arc<Policy>,
        worker: &Identity,
        pin: CorePin,
        token: Option<&str>,
    ) -> (Result<ClientLink<tokio::io::DuplexStream>, LinkError>, Result<Accepted, LinkError>) {
        let (a, b) = tokio::io::duplex(1 << 16);
        let (c, p) = (core.clone(), policy.clone());
        let server = tokio::spawn(async move { server_handshake(b, &c, p.as_ref(), T).await.map(|(_, acc)| acc) });
        let client = client_handshake(a, worker, &pin, token, "Fixture Worker", T).await;
        (client, server.await.unwrap())
    }

    #[tokio::test]
    async fn enrols_then_reconnects_and_carries_data() {
        let core = Arc::new(Identity::generate());
        let worker = Identity::generate();
        let policy = Arc::new(Policy::default());
        for (pin, token) in [(CorePin::Fingerprint(core.fingerprint()), Some("good")), (CorePin::Key(core.public().to_vec()), None)] {
            let (a, b) = tokio::io::duplex(1 << 16);
            let (c, p) = (core.clone(), policy.clone());
            let server = tokio::spawn(async move { server_handshake(b, &c, p.as_ref(), T).await });
            let mut client = client_handshake(a, &worker, &pin, token, "Fixture Worker", T).await.unwrap();
            let (mut s, acc) = server.await.unwrap().unwrap();
            assert_eq!(acc.name, "Fixture Worker");
            assert_eq!(acc.worker_id, worker.fingerprint());
            assert_eq!(client.worker_id, worker.fingerprint());
            assert_eq!(acc.enrolled_now, token.is_some());
            client.stream.write_all(b"ping").await.unwrap();
            client.stream.flush().await.unwrap();
            let mut got = [0u8; 4];
            s.read_exact(&mut got).await.unwrap();
            assert_eq!(&got, b"ping");
        }
    }

    #[tokio::test]
    async fn a_wrong_fingerprint_stops_the_worker_before_it_sends_anything_secret() {
        let core = Arc::new(Identity::generate());
        let policy = Arc::new(Policy::default());
        let (c, _) = run(&core, &policy, &Identity::generate(), CorePin::Fingerprint(Identity::generate().fingerprint()), Some("good")).await;
        assert_eq!(c.err().unwrap().kind(), ErrorKind::CoreFingerprint);
        assert!(policy.worker.lock().unwrap().is_none(), "the token reached the core");
    }

    /// §9.12: an unknown key and a known key with a bad signature get the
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
        let server = tokio::spawn(async move { server_handshake(b, &cc, p.as_ref(), T).await.map(|_| ()) });
        let (_, ek) = MlKem1024::generate_keypair();
        let body = tlv(&[PROTO.as_bytes(), b"known", blake3::hash(worker.public()).as_bytes(), &ek.to_bytes(), &random::<32>()]);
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
        let err = client_handshake(a, &Identity::generate(), &pin, None, "Fixture Worker", T).await.err().expect("refused");
        server.await.unwrap();
        err
    }

    /// §9.6: only a refusal the pinned core signed over this very hello
    /// stops a worker for good.
    #[tokio::test]
    async fn hello_refusals_count_only_when_signed_by_the_pinned_core() {
        let core = Arc::new(Identity::generate());
        let pin = || CorePin::Key(core.public().to_vec());
        let e = refused_with(|_| tlv(&[PROTO.as_bytes(), ErrorKind::WorkerRevoked.code().as_bytes(), b"", b"", b"", b""]), pin()).await;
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
        let server = tokio::spawn(async move { refuse_busy(b, &c, T).await });
        let e = client_handshake(a, &Identity::generate(), &CorePin::Key(core.public().to_vec()), None, "w", T).await.err().unwrap();
        assert_eq!(e.kind(), ErrorKind::Busy);
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_silent_peer_times_out() {
        let (a, _b) = tokio::io::duplex(1 << 16);
        let e = client_handshake(a, &Identity::generate(), &CorePin::Key(vec![]), None, "w", Duration::from_millis(50)).await.err().unwrap();
        assert_eq!(e.kind(), ErrorKind::Timeout);
        assert!(!e.is_final());
    }

    #[test]
    fn parsers_refuse_malformed_frames() {
        assert!(untlv(&[0, 0, 0, 5, 1], 1).is_err());
        assert!(untlv(&[0, 0, 0, 0, 9], 1).is_err());
        assert!(parse_hello(&tlv(&[PROTO.as_bytes(), b"other", b"", &[0; EK_LEN], &[0; 32], b""])).is_err());
        assert!(parse_hello(&tlv(&[PROTO.as_bytes(), b"known", b"short", &[0; EK_LEN], &[0; 32], b""])).is_err());
        assert!(parse_hello(&tlv(&[PROTO.as_bytes(), b"enrol", b"", &[0; EK_LEN], &[0; 32], b"s"])).is_ok());
        assert!(parse_finish(&tlv(&[&[b'x'; MAX_TOKEN + 1], b"", b"", b""])).is_err());
    }
}
