//! The frame of an early preview: what decodes is within its bounds and
//! encodes to a frame that decodes the same.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_link::early_previews::{self, MAX_STILL_BYTES};

fuzz_target!(|data: &[u8]| {
    if let Ok(preview) = early_previews::decode(data) {
        assert!(preview.facts.is_valid() && preview.still.len() as u64 <= MAX_STILL_BYTES);
        let again = early_previews::encode(&preview.facts, &preview.still).expect("a decoded preview encodes");
        assert_eq!(early_previews::decode(&again).expect("an encoded frame decodes"), preview);
    }
});
