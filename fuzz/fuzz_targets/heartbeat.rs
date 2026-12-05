//! Heartbeat bodies.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_link::checkin::Heartbeat;

fuzz_target!(|data: &[u8]| {
    if let Ok(h) = Heartbeat::decode(data) {
        assert_eq!(Heartbeat::decode(&h.encode().unwrap()).unwrap(), h);
    }
});
