//! Log batches.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_link::log::Batch;

fuzz_target!(|data: &[u8]| {
    if let Ok(b) = Batch::decode(data) {
        assert_eq!(Batch::decode(&b.encode().unwrap()).unwrap(), b);
    }
});
