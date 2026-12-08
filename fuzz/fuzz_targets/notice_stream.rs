//! The worker's side of the control stream split into notices, whatever
//! the chunking.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_link::messages::{MAX_NOTICE, Notice, NoticeReader, encode_notice};

fuzz_target!(|data: &[u8]| {
    let Some((&step, rest)) = data.split_first() else { return };
    let mut r = NoticeReader::default();
    for chunk in rest.chunks(step as usize + 1) {
        r.feed(chunk);
        assert!(r.buffered() <= MAX_NOTICE + 4 + chunk.len());
        loop {
            match r.next_notice() {
                // What parses encodes again, except a notice this build
                // does not know, which a worker of this build never sends.
                Ok(Some(Notice::Unknown)) => {}
                Ok(Some(n)) => {
                    encode_notice(&n).unwrap();
                }
                Ok(None) => break,
                Err(_) => return,
            }
        }
    }
});
