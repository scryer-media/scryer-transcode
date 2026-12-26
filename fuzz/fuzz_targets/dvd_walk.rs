//! A DVD's information files and menu video from arbitrary bytes, walked: it
//! ends, it never panics, and it speaks only of the menu it was given.
#![no_main]
use std::cell::Cell;

use libfuzzer_sys::fuzz_target;
use scryer_transcode_menu::dvd_walk::walk;
use scryer_transcode_menu::{DiscMenu, MenuButton, MenuPage, MenuProgramChain, MenuTarget};

const SECTOR: usize = 2048;
/// The tables an information file points at, and its first play chain.
const POINTERS: [usize; 5] = [0xc4, 0xc8, 0xcc, 0xd0, 0x84];

/// An information file whose tables are the sectors of `data`, so that what is
/// read past the signature and the pointers is the fuzzer's.
fn information(signature: &[u8; 12], data: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0; SECTOR];
    bytes[..12].copy_from_slice(signature);
    bytes[0x100] = data.first().copied().unwrap_or_default();
    for (sector, pointer) in (1_u32..).zip(&POINTERS[..4]) {
        bytes[*pointer..pointer + 4].copy_from_slice(&sector.to_be_bytes());
    }
    bytes[POINTERS[4]..POINTERS[4] + 4].copy_from_slice(&(5 * SECTOR as u32).to_be_bytes());
    // Short input reaches each table all the same.
    for part in 0..5 {
        let size = data.len().div_ceil(5).max(1);
        bytes.extend(data.chunks(size).nth(part).unwrap_or_default().iter().take(SECTOR));
        bytes.resize((part + 2) * SECTOR, 0);
    }
    bytes
}

/// Navigation packs, each with a highlight from the bytes of `data`.
fn video(data: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for control in data.chunks(200).take(16) {
        bytes.extend([0, 0, 1, 0xba, 0x44, 0, 4, 0, 4, 1, 1, 0x89, 0xc3, 0xf8, 0, 0, 1, 0xbf, 3, 0xd4, 0]);
        bytes.extend([0; 0x60]);
        bytes.extend(control);
        bytes.resize(bytes.len().next_multiple_of(SECTOR), 0);
    }
    bytes
}

fuzz_target!(|data: &[u8]| {
    let part = |at: usize| data.chunks(data.len().div_ceil(4).max(1)).nth(at).unwrap_or_default();
    let files = [
        ("VIDEO_TS/VIDEO_TS.IFO", information(b"DVDVIDEO-VMG", part(0))),
        ("VIDEO_TS/VTS_01_0.IFO", information(b"DVDVIDEO-VTS", part(1))),
        ("VIDEO_TS/VIDEO_TS.VOB", video(part(2))),
        ("VIDEO_TS/VTS_01_0.VOB", video(part(3))),
    ];
    let mut read = |path: &str, at: u64, into: &mut [u8]| {
        let (_, bytes) = files.iter().find(|(name, _)| *name == path).ok_or(std::io::ErrorKind::NotFound)?;
        let rest = bytes.get(at as usize..).unwrap_or_default();
        let count = rest.len().min(into.len());
        into[..count].copy_from_slice(&rest[..count]);
        Ok(count)
    };
    let asked = Cell::new(0);
    let stop = || asked.replace(asked.get() + 1) > 2000;
    let button = |id| MenuButton { id, targets: vec![MenuTarget::default()], ..Default::default() };
    // The first chains of the disc's own menus and of the title set's, and one
    // page that names none.
    let chain = |id: u8| (id < 3).then(|| MenuProgramChain { title_set: id & 1, number: u16::from(id / 2) + 1, language: None });
    let page = |id| MenuPage { id, program_chain: chain(id), buttons: (1..=4).map(button).collect(), ..Default::default() };
    let mut menu = DiscMenu { pages: (0..4).map(page).collect(), ..Default::default() };
    if let Some(walked) = walk(&menu, None, &mut read, &stop) {
        assert!(walked.buttons.keys().all(|(page, button)| *page < 4 && (1..=4).contains(button)));
        walked.amend(&mut menu);
    }
});
