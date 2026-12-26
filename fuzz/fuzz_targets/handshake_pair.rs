//! A real worker and a real core, with every signature and key made for
//! real, so the exchange reaches what raw bytes cannot: enrolment, the
//! known, revoked, unknown and unavailable worker paths, admission, the
//! Finish name check and the Welcome. The input picks the core's answers,
//! the worker's mode, pin and name, and one tampered byte on either
//! direction of the wire.
#![no_main]
use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use libfuzzer_sys::fuzz_target;
use scryer_transcode_fuzz::{Tamper, paused_runtime};
use scryer_transcode_link::handshake::{ClientHello, CorePin, HandshakeDeadlines, MAX_NAME, ServerPolicy, WorkerRecord, client_handshake, server_handshake};
use scryer_transcode_link::text::is_clean_name;
use scryer_transcode_link::version::{Distribution, HelloFacts, Platform, Semver};
use scryer_transcode_link::{ErrorKind, Identity, worker_id};

const T: Duration = Duration::from_secs(5);
const PEER: &str = "127.0.0.1:40000";

fn identity(seed: u8) -> &'static Identity {
    static IDS: std::sync::OnceLock<[Identity; 3]> = std::sync::OnceLock::new();
    &IDS.get_or_init(|| [Identity::from_seed([7; 32]), Identity::from_seed([9; 32]), Identity::from_seed([11; 32])])[seed as usize]
}
fn core() -> &'static Identity {
    identity(0)
}
fn worker() -> &'static Identity {
    identity(1)
}
fn stranger() -> &'static Identity {
    identity(2)
}

#[derive(Clone, Copy, Debug)]
enum Record {
    Enrolled,
    OtherKey,
    Revoked,
    Unknown,
    Unavailable,
}

struct Policy {
    admit: bool,
    record: Record,
    enrol: Result<(), ErrorKind>,
    enrolled: AtomicBool,
}

impl ServerPolicy for Policy {
    fn admit(&self, _: &str, _: bool) -> bool {
        self.admit
    }
    fn lookup(&self, _: &str) -> WorkerRecord {
        let public = worker().public().to_vec();
        match self.record {
            Record::Enrolled => WorkerRecord::Enrolled { public, name: "stored".into() },
            Record::OtherKey => WorkerRecord::Enrolled { public: stranger().public().to_vec(), name: "stored".into() },
            Record::Revoked => WorkerRecord::Revoked { public },
            Record::Unknown => WorkerRecord::Unknown,
            Record::Unavailable => WorkerRecord::Unavailable,
        }
    }
    fn enrol(&self, token: &str, public: &[u8], name: &str) -> Result<(), ErrorKind> {
        assert!(is_clean_name(name) && name.len() <= MAX_NAME, "an unclean name reached the policy: {name:?}");
        assert_eq!(token, "token");
        assert_eq!(public, worker().public(), "a key other than the worker's reached enrolment");
        self.enrol?;
        self.enrolled.store(true, Ordering::Relaxed);
        Ok(())
    }
}

fuzz_target!(|data: &[u8]| {
    // [record][enrol answer][mode][tamper side][tamper at u16][mask] then the name.
    if data.len() < 7 {
        return;
    }
    let record = [Record::Enrolled, Record::OtherKey, Record::Revoked, Record::Unknown, Record::Unavailable][data[0] as usize % 5];
    let enrol = match data[1] & 3 {
        0 | 1 => Ok(()),
        2 => Err(ErrorKind::TokenUnknown),
        _ => Err(ErrorKind::Busy),
    };
    let admit = data[1] & 0x80 == 0;
    let enrolling = data[2] & 1 != 0;
    let wrong_pin = data[2] & 4 != 0;
    let pin_key = if wrong_pin { stranger() } else { core() };
    let pin = if data[2] & 2 != 0 { CorePin::Fingerprint(pin_key.fingerprint()) } else { CorePin::Key(pin_key.public().to_vec()) };
    let side = data[3] % 3;
    let at = u16::from_be_bytes([data[4], data[5]]) as usize;
    let mask = data[6];
    let name = String::from_utf8_lossy(&data[7..]).into_owned();

    let policy = Policy { admit, record, enrol, enrolled: AtomicBool::new(false) };
    let facts = HelloFacts { worker_version: Semver::this_build(), platform: Platform::this_build(), distribution: Distribution::Standalone };
    let hello = ClientHello { token: enrolling.then_some("token"), name: &name, facts: &facts };
    let (a, b) = tokio::io::duplex(1 << 16);
    let w2c_hit = Rc::new(Cell::new(false));
    let c2w_hit = Rc::new(Cell::new(false));
    let (w2c_mask, c2w_mask) = match side {
        1 => (mask, 0),
        2 => (0, mask),
        _ => (0, 0),
    };
    let client_io = Tamper { io: a, at, mask: c2w_mask, read: 0, hit: c2w_hit.clone() };
    let server_io = Tamper { io: b, at, mask: w2c_mask, read: 0, hit: w2c_hit.clone() };
    let (c, s) = paused_runtime().block_on(async {
        tokio::join!(
            client_handshake(client_io, worker(), &pin, hello, T),
            server_handshake(server_io, PEER, core(), &policy, HandshakeDeadlines { frame: T, total: T })
        )
    });
    let tampered = w2c_hit.get() || c2w_hit.get();

    if let Ok((_, acc)) = &s {
        assert!(!w2c_hit.get(), "the core accepted a worker whose bytes were changed");
        assert!(admit, "the core accepted a hello it did not admit");
        assert_eq!(acc.worker_id, worker_id(worker().public()));
        if enrolling {
            assert!(acc.enrolled_now && policy.enrolled.load(Ordering::Relaxed));
            assert_eq!(acc.name, name);
        } else {
            assert!(matches!(record, Record::Enrolled), "the core accepted a {record:?} worker");
            assert_eq!(acc.name, "stored");
        }
    } else if enrolling {
        assert!(!policy.enrolled.load(Ordering::Relaxed) || tampered, "the core enrolled a worker and then failed without a changed byte");
    }
    if let Ok(link) = &c {
        assert!(!c2w_hit.get(), "the worker accepted a core whose bytes were changed");
        assert!(!wrong_pin, "the worker accepted a core it did not pin");
        assert!(s.is_ok(), "the worker was welcomed by a core that did not accept it");
        assert_eq!(link.core_public, core().public());
    }
    if !tampered {
        let name_ok = name.len() <= MAX_NAME && is_clean_name(&name);
        let known_ok = enrolling || matches!(record, Record::Enrolled);
        let enrol_ok = !enrolling || enrol.is_ok();
        if admit && name_ok && known_ok && enrol_ok && !wrong_pin {
            c.as_ref().map(|_| ()).expect("an honest worker and core agree");
            s.as_ref().map(|_| ()).expect("an honest worker and core agree");
        }
        if !admit && !wrong_pin && name.len() <= MAX_NAME {
            assert_eq!(c.as_ref().err().map(|e| e.kind()), Some(ErrorKind::Busy), "a hello the core did not admit is a retryable refusal");
        }
        // A name too long for the wire never leaves the worker, so the core's
        // answer about a known worker is only seen for one that fits.
        let known_asked = admit && !enrolling && !wrong_pin && name.len() <= MAX_NAME;
        if known_asked && matches!(record, Record::Unavailable) {
            assert_eq!(c.as_ref().err().map(|e| e.kind()), Some(ErrorKind::Busy), "a store that cannot answer is a retryable refusal");
        }
        if known_asked && matches!(record, Record::Revoked) {
            assert_eq!(c.as_ref().err().map(|e| e.kind()), Some(ErrorKind::WorkerRevoked));
        }
        if known_asked && matches!(record, Record::Unknown | Record::OtherKey) {
            assert_eq!(c.as_ref().err().map(|e| e.kind()), Some(ErrorKind::WorkerUnknown), "an unknown key and a bad signature look the same");
        }
    }
});
