//! The frame of a disc's menu clips and the frame of a menu's pages: what
//! decodes is within its bounds and encodes to a frame that decodes the
//! same.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_link::menu_clips::{MAX_CLIPS, decode, encode};
use scryer_transcode_link::menu_pages::{self, MAX_PAGES, MAX_PICTURES};

fuzz_target!(|data: &[u8]| {
    if let Ok(clips) = decode(data) {
        let taken: Vec<_> = clips.iter().map(|(e, bytes)| (e.path.clone(), e.listed, bytes.to_vec())).collect();
        assert!((1..=MAX_CLIPS).contains(&taken.len()));
        let again = encode(&taken).expect("decoded clips encode");
        let back: Vec<_> = decode(&again).expect("an encoded frame decodes").iter().map(|(e, bytes)| (e.path.clone(), e.listed, bytes.to_vec())).collect();
        assert_eq!(back, taken);
    }
    if let Ok(menu) = menu_pages::decode(data) {
        assert!((1..=MAX_PAGES).contains(&menu.facts.pages.len()) && menu.pictures.len() <= MAX_PICTURES);
        let pictures: Vec<_> = menu.pictures.iter().map(|p| &p.bytes).collect();
        let again = menu_pages::encode(&menu.facts, &pictures).expect("decoded pages encode");
        assert_eq!(menu_pages::decode(&again).expect("an encoded frame decodes"), menu);
    }
});
