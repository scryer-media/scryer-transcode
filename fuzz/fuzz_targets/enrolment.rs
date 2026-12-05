//! Enrolment strings.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_link::enrol::Enrolment;

fuzz_target!(|data: &[u8]| {
    let Ok(s) = std::str::from_utf8(data) else { return };
    if let Some(e) = Enrolment::parse(s) {
        assert_eq!(Enrolment::parse(&e.encode()), Some(e));
    }
});
