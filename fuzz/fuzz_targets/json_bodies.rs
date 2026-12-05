//! The JSON bodies of the CRC exchange, upload finishes and pass reports,
//! through the decoders the accepting side uses.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_link::messages::{CrcAnswer, CrcQuery, MAX_REPORT, MAX_UPLOAD_FINISH, PassReport, UploadFinish};
use scryer_transcode_link::text::is_clean;

fuzz_target!(|data: &[u8]| {
    if let Ok(q) = serde_json::from_slice::<CrcQuery>(data) {
        for units in [0, 1, 1 << 20, u64::MAX] {
            if let Some(n) = q.count(units) {
                assert!(n <= units);
            }
        }
    }
    let _ = serde_json::from_slice::<CrcAnswer>(data);
    if UploadFinish::decode(data).is_ok() {
        assert!(data.len() <= MAX_UPLOAD_FINISH);
    }
    if let Ok(r) = PassReport::decode(data) {
        assert!(data.len() <= MAX_REPORT);
        assert!(r.detail.split('\n').all(is_clean), "a decoded report carries an unclean line");
        if let Ok(b) = r.encode() {
            assert_eq!(PassReport::decode(&b).expect("an encoded report decodes"), r);
        }
    }
    // What the worker sends after scrubbing is accepted.
    if let Ok(mut r) = serde_json::from_slice::<PassReport>(data) {
        r.scrub();
        assert!(r.detail.split('\n').all(is_clean), "scrubbing left an unclean line");
        if let Ok(b) = r.encode() {
            PassReport::decode(&b).expect("a scrubbed report is accepted");
        }
    }
});
