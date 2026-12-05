//! The control stream split into pushes, whatever the chunking.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_link::messages::{MAX_PUSH_ATTACHMENT, MAX_PUSH_JSON, PushReader, encode_push};

fuzz_target!(|data: &[u8]| {
    let Some((&step, rest)) = data.split_first() else { return };
    let mut r = PushReader::default();
    for chunk in rest.chunks(step as usize + 1) {
        r.feed(chunk);
        assert!(r.buffered() <= MAX_PUSH_JSON + MAX_PUSH_ATTACHMENT + 8);
        loop {
            match r.next_push() {
                Ok(Some((p, att))) => {
                    // What parses encodes again.
                    encode_push(&p, &att).unwrap();
                }
                Ok(None) => break,
                Err(_) => return,
            }
        }
    }
});
