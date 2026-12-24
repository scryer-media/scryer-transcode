//! The frame of menu clips and Java menu files a worker sends: what decodes is within its bounds,
//! hashes to its manifest and encodes to a frame that decodes the same.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_link::menu_clips::{MAX_CLIPS, MAX_JAVA_FILES, decode, encode};

fuzz_target!(|data: &[u8]| {
    let Ok(clips) = decode(data) else { return };
    let taken: Vec<_> = clips.iter().map(|(e, bytes)| (e.path.clone(), e.listed, bytes.to_vec())).collect();
    assert!((1..=MAX_CLIPS + MAX_JAVA_FILES).contains(&taken.len()));
    let again = encode(&taken).expect("decoded clips encode");
    let back: Vec<_> = decode(&again).expect("an encoded frame decodes").iter().map(|(e, bytes)| (e.path.clone(), e.listed, bytes.to_vec())).collect();
    assert_eq!(back, taken);
});
