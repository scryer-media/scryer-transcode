//! The version facts in a hello, version strings and protocol ranges.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_link::version::{HelloFacts, ProtocolRange, Semver, judge};

fuzz_target!(|data: &[u8]| {
    if let Ok(f) = HelloFacts::decode(data) {
        assert_eq!(HelloFacts::decode(&f.encode()).unwrap(), f);
    }
    if let Some(r) = ProtocolRange::from_bytes(data) {
        assert_eq!(ProtocolRange::from_bytes(&r.to_bytes()), Some(r));
        let v = Semver::this_build();
        let _ = judge(r, &v, ProtocolRange::OURS, Some(&v));
    }
    if let Ok(s) = std::str::from_utf8(data) {
        let _ = Semver::parse(s);
    }
});
