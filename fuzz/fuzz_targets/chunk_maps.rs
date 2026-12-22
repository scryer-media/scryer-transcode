//! What either end reads about a disc file's chunks: the core's answer which
//! chunks it holds, and the map file each end keeps. Nothing panics, a body
//! that is taken is the one the map would give, and a map that reads back
//! writes the same file.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_link::chunks::{CHUNK, ChunkMap, ReadId, parse_hash_header};

fuzz_target!(|data: &[u8]| {
    if let Some(map) = ChunkMap::decode(data) {
        assert_eq!(map.encode(), data);
        assert_eq!(map.root().is_some(), map.whole());
    }
    let _ = parse_hash_header(data);
    if let Ok(id) = String::from_utf8_lossy(data).parse::<ReadId>() {
        assert_eq!(id.to_string().as_bytes(), data);
    }
    let [chunks, from, count, body @ ..] = data else { return };
    let Some(mut map) = ChunkMap::new(u64::from(*chunks) * CHUNK) else { return };
    let (from, count) = (u32::from(*from), u32::from(*count));
    let before = map.clone();
    match map.take_window(from, count, body) {
        Ok(()) => assert_eq!(map.window(from, count).as_deref(), Some(body)),
        Err(_) => assert_eq!(map, before),
    }
    let _ = map.root();
});
