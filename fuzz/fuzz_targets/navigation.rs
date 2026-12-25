//! The frame of a disc's navigation: what decodes gives each file with a
//! digest the contents that have it, a file that could not be read those of
//! its twin, and has the fingerprint of its listing.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_link::blake3_digest;
use scryer_transcode_link::navigation::{decode, fingerprint, read_twins};

fuzz_target!(|data: &[u8]| {
    let Ok(nav) = decode(data) else { return };
    assert_eq!(fingerprint(&nav.entries).expect("a decoded listing encodes"), nav.fingerprint);
    for (index, entry) in nav.entries.iter().enumerate() {
        assert_eq!(nav.contents(index).map(blake3_digest), entry.blake3);
    }
    for (unread, twin) in read_twins(&nav.entries).expect("each unread file has a twin") {
        assert_eq!(nav.contents(unread), nav.contents(twin));
    }
});
