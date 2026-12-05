//! Check-in bodies.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_link::checkin::CheckIn;

fuzz_target!(|data: &[u8]| {
    if let Ok(c) = CheckIn::decode(data) {
        let again = CheckIn::decode(&c.encode().unwrap()).unwrap();
        assert_eq!(again, c);
    }
});
