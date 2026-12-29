//! What either end reads about a disc file's chunks: the core's answer which
//! chunks it holds, and the map file each end keeps. Nothing panics, a body
//! that is taken is the one the map would give, and a map that reads back
//! writes the same file.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_link::chunks::{CHUNK, ChunkMap, FileSize, ReadId, parse_hash_header};

fuzz_target!(|data: &[u8]| {
    if let Some(map) = ChunkMap::decode(data) {
        assert_eq!(map.encode(), data);
        assert_eq!(map.root().is_some(), map.whole());
        // What the map says of the file under another size holds no more, and
        // between an open file and one of a size nothing is lost twice.
        let (size, held) = (map.size(), map.held());
        let open = map.stated(FileSize::Open).expect("an open file");
        assert!(open.held() <= held);
        let back = open.clone().stated(size).expect("a size it had");
        assert_eq!(back.stated(FileSize::Open), Some(open));
    }
    let _ = parse_hash_header(data);
    if let Ok(id) = String::from_utf8_lossy(data).parse::<ReadId>() {
        assert_eq!(id.to_string().as_bytes(), data);
    }
    let [chunks, from, count, body @ ..] = data else { return };
    // No chunk: a file whose size comes later.
    let size = if *chunks == 0 { FileSize::Open } else { FileSize::Known(u64::from(*chunks) * CHUNK) };
    let Some(mut map) = ChunkMap::of(size) else { return };
    let (from, count) = (u32::from(*from), u32::from(*count));
    let before = map.clone();
    match map.take_window(from, count, body) {
        Ok(()) => assert_eq!(map.window(from, count).as_deref(), Some(body)),
        Err(_) => assert_eq!(map, before),
    }
    let _ = map.root();
});
