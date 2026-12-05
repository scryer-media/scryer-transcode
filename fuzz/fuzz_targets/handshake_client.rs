//! The dialing side of the handshake, fed any bytes as the core's answers.
#![no_main]
use std::time::Duration;

use libfuzzer_sys::fuzz_target;
use scryer_transcode_fuzz::{Wire, runtime};
use scryer_transcode_link::Identity;
use scryer_transcode_link::handshake::{ClientHello, CorePin, client_handshake};
use scryer_transcode_link::version::{Distribution, HelloFacts, Platform, Semver};

fn worker() -> &'static Identity {
    static ID: std::sync::OnceLock<Identity> = std::sync::OnceLock::new();
    ID.get_or_init(|| Identity::from_seed([9; 32]))
}

fuzz_target!(|data: &[u8]| {
    let step = data.first().map_or(1, |b| *b as usize + 1);
    let wire = Wire { data: data.get(1..).unwrap_or_default(), step };
    let facts = HelloFacts { worker_version: Semver::this_build(), platform: Platform::this_build(), distribution: Distribution::Standalone };
    let pin = CorePin::Key(Identity::from_seed([7; 32]).public().to_vec());
    let hello = ClientHello { token: None, name: "", facts: &facts };
    let r = runtime().block_on(client_handshake(wire, worker(), &pin, hello, Duration::from_secs(5)));
    assert!(r.is_err(), "no input forges the pinned core's signature");
});
