//! The frame of a menu's pages: what decodes is within its bounds and encodes
//! to a frame that decodes the same. A disc's menu clips have no frame; what
//! the worker's own helper tells of them is one line of JSON each.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_link::menu_pages::{self, MAX_PAGES, MAX_PICTURES};

fuzz_target!(|data: &[u8]| {
    if let Ok(menu) = menu_pages::decode(data) {
        assert!((1..=MAX_PAGES).contains(&menu.facts.pages.len()) && menu.pictures.len() <= MAX_PICTURES);
        let pictures: Vec<_> = menu.pictures.iter().map(|p| &p.bytes).collect();
        let again = menu_pages::encode(&menu.facts, &pictures).expect("decoded pages encode");
        assert_eq!(menu_pages::decode(&again).expect("an encoded frame decodes"), menu);
    }
});
