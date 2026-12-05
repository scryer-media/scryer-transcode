//! The JSON bodies of the CRC exchange, upload finishes and pass reports.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_link::messages::{CrcAnswer, CrcQuery, PassReport, UploadFinish};

fuzz_target!(|data: &[u8]| {
    if let Ok(q) = serde_json::from_slice::<CrcQuery>(data) {
        for units in [0, 1, 1 << 20, u64::MAX] {
            if let Some(n) = q.count(units) {
                assert!(n <= units);
            }
        }
    }
    let _ = serde_json::from_slice::<CrcAnswer>(data);
    let _ = serde_json::from_slice::<UploadFinish>(data);
    let _ = serde_json::from_slice::<PassReport>(data);
});
