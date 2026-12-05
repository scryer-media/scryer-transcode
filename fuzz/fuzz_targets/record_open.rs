//! The record layer reading any bytes: it must fail closed, never panic,
//! and never buffer past one record.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_fuzz::{Wire, runtime};
use scryer_transcode_link::record::{Direction, SecureStream, check_record_len};
use tokio::io::AsyncReadExt;

fuzz_target!(|data: &[u8]| {
    if let Some(h) = data.get(..4) {
        let _ = check_record_len(h.try_into().unwrap());
    }
    let step = data.first().map_or(1, |b| *b as usize + 1);
    let mut s = SecureStream::new(Wire { data: data.get(1..).unwrap_or_default(), step }, [1; 32], Direction::CoreToWorker, [2; 32]);
    let mut out = Vec::new();
    let r = runtime().block_on(s.read_to_end(&mut out));
    // Without the key nothing opens, so nothing is ever handed out.
    assert!(out.is_empty() || r.is_ok());
});
