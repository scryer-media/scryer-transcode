//! The accepting side of the handshake, fed any bytes as the worker's side.
#![no_main]
use std::time::Duration;

use libfuzzer_sys::fuzz_target;
use scryer_transcode_fuzz::{Wire, runtime};
use scryer_transcode_link::handshake::{HandshakeDeadlines, ServerPolicy, WorkerRecord, server_handshake};
use scryer_transcode_link::{ErrorKind, Identity};

const PEER: std::net::SocketAddr = std::net::SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 40_000);

struct Policy;
impl ServerPolicy for Policy {
    fn lookup(&self, _: &str) -> WorkerRecord {
        WorkerRecord::Unknown
    }
    fn enrol(&self, _: &str, _: &[u8], _: &str) -> Result<(), ErrorKind> {
        Err(ErrorKind::TokenUnknown)
    }
}

fn core() -> &'static Identity {
    static ID: std::sync::OnceLock<Identity> = std::sync::OnceLock::new();
    ID.get_or_init(|| Identity::from_seed([7; 32]))
}

fuzz_target!(|data: &[u8]| {
    let step = data.first().map_or(1, |b| *b as usize + 1);
    let wire = Wire { data: data.get(1..).unwrap_or_default(), step };
    let r =
        runtime().block_on(server_handshake(wire, PEER, core(), &Policy, HandshakeDeadlines { frame: Duration::from_secs(5), total: Duration::from_secs(5) }));
    assert!(r.is_err(), "no input enrols with an unknown token");
});
