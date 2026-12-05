//! Every handshake frame parser, on any bytes.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_link::handshake::{parse_finish, parse_head, parse_hello, parse_reply, parse_welcome, untlv};

fuzz_target!(|data: &[u8]| {
    let _ = parse_head(data);
    let _ = parse_hello(data);
    let _ = parse_reply(data);
    let _ = parse_finish(data);
    let _ = parse_welcome(data);
    if let Some((&n, rest)) = data.split_first() {
        if let Ok(fields) = untlv(rest, (n % 16) as usize) {
            assert_eq!(fields.len(), (n % 16) as usize);
            assert!(fields.iter().map(|f| f.len()).sum::<usize>() <= rest.len());
        }
    }
});
