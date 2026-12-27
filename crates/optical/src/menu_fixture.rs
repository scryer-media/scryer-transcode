//! A synthetic Blu-ray, and a DVD, whose menu mediaprobe can read, authored
//! byte by byte for tests: one menu page with one button that plays the
//! disc's episode.

/// The clip the menu is drawn from.
pub const MENU_CLIP: &str = "BDMV/STREAM/00002.m2ts";
/// The clip of the episode the button plays. The menu never opens it.
pub const EPISODE_CLIP: &str = "BDMV/STREAM/00010.m2ts";

/// The bytes a Blu-ray encrypts and MakeMKV decrypts at once.
const UNIT: usize = 6144;

/// The menu's files, its button at `x`: the index, the movie objects, the
/// menu's playlist and its clip.
pub fn menu_files(x: u16) -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("BDMV/index.bdmv", index(&object_entry(0))),
        ("BDMV/MovieObject.bdmv", movie_objects(&[play(2), play(10)])),
        ("BDMV/PLAYLIST/00002.mpls", mpls("00002")),
        (MENU_CLIP, menu_clip(x)),
    ]
}

/// [`menu_files`] and the episode, `episode_units` units long.
pub fn menu_disc(x: u16, episode_units: usize) -> Vec<(&'static str, Vec<u8>)> {
    let mut files = menu_files(x);
    files.push(("BDMV/PLAYLIST/00010.mpls", mpls("00010")));
    files.push((EPISODE_CLIP, clip(&[], episode_units)));
    files
}

/// The same disc with a menu that is a Java program.
pub fn java_files() -> Vec<(&'static str, Vec<u8>)> {
    let mut entry = [0; 12];
    entry[0] = 0x80;
    entry[4] = 0xc0;
    entry[6..11].copy_from_slice(b"00000");
    let mut files = menu_files(0);
    files[0].1 = index(&entry);
    files
}

fn object_entry(object: u16) -> [u8; 12] {
    let mut bytes = [0; 12];
    bytes[0] = 0x40;
    bytes[4] = 0x40;
    bytes[6..8].copy_from_slice(&object.to_be_bytes());
    bytes
}

/// No first play, `top_menu`, and one title that runs movie object 1.
fn index(top_menu: &[u8; 12]) -> Vec<u8> {
    let mut body = vec![0; 12];
    body.extend(top_menu);
    body.extend(1_u16.to_be_bytes());
    body.extend(object_entry(1));
    sectioned(b"INDX0200", &body)
}

/// A movie object that plays `playlist`.
fn play(playlist: u32) -> [u8; 12] {
    let mut bytes = [0; 12];
    bytes[0] = 1 << 5 | 2;
    bytes[1] = 1 << 7;
    bytes[4..8].copy_from_slice(&playlist.to_be_bytes());
    bytes
}

fn movie_objects(objects: &[[u8; 12]]) -> Vec<u8> {
    let mut body = vec![0, 0, 0, 0];
    body.extend((objects.len() as u16).to_be_bytes());
    for command in objects {
        body.extend([0, 0, 0, 1]);
        body.extend(command);
    }
    sectioned(b"MOBJ0200", &body)
}

fn sectioned(magic: &[u8; 8], body: &[u8]) -> Vec<u8> {
    let mut bytes = magic.to_vec();
    if magic.starts_with(b"INDX") || magic.starts_with(b"MPLS") {
        bytes.extend(40_u32.to_be_bytes());
    }
    bytes.resize(40, 0);
    bytes.extend((body.len() as u32).to_be_bytes());
    bytes.extend(body);
    bytes
}

/// A playlist of one play item of `clip`, one to twenty seconds in.
fn mpls(clip: &str) -> Vec<u8> {
    let mut list = vec![0, 0, 0, 1, 0, 0];
    list.extend(32_u16.to_be_bytes());
    let mut item = vec![0; 32];
    item[..5].copy_from_slice(clip.as_bytes());
    item[5..9].copy_from_slice(b"M2TS");
    item[10] = 1;
    item[12..16].copy_from_slice(&45_000_u32.to_be_bytes());
    item[16..20].copy_from_slice(&900_000_u32.to_be_bytes());
    list.extend(item);
    sectioned(b"MPLS0200", &list)
}

/// A playlist that plays `items`, each a clip from one time to another on its
/// 45 kHz clock, with a chapter at each of `marks`: an item and a time of it.
pub fn playlist(items: &[(&str, u32, u32)], marks: &[(u16, u32)]) -> Vec<u8> {
    let mut list = vec![0; 2];
    list.extend((items.len() as u16).to_be_bytes());
    list.extend([0, 0]);
    for (clip, from, to) in items {
        list.extend(32_u16.to_be_bytes());
        let mut item = [0; 32];
        item[..5].copy_from_slice(clip.as_bytes());
        item[5..9].copy_from_slice(b"M2TS");
        item[10] = 1;
        item[12..16].copy_from_slice(&from.to_be_bytes());
        item[16..20].copy_from_slice(&to.to_be_bytes());
        list.extend(item);
    }
    let mut bytes = sectioned(b"MPLS0200", &list);
    if !marks.is_empty() {
        let at = bytes.len() as u32;
        bytes[12..16].copy_from_slice(&at.to_be_bytes());
        bytes.extend((2 + 14 * marks.len() as u32).to_be_bytes());
        bytes.extend((marks.len() as u16).to_be_bytes());
        for (item, time) in marks {
            bytes.extend([0, 1]);
            bytes.extend(item.to_be_bytes());
            bytes.extend(time.to_be_bytes());
            bytes.extend([0xff, 0xff, 0, 0, 0, 0]);
        }
    }
    bytes
}

/// A clip information file that holds nothing but the entry points of one
/// video: when each is shown, a multiple of 256 on the 45 kHz clock, and its
/// packet.
pub fn clip_information(points: &[(u32, u32)]) -> Vec<u8> {
    let mut bytes = b"HDMV0200".to_vec();
    bytes.resize(40, 0);
    bytes[16..20].copy_from_slice(&40_u32.to_be_bytes());
    // Each point has a coarse entry of its own.
    let count = points.len() as u32;
    let mut map = vec![0, 1, 0, 1];
    map.extend(0x1011_u16.to_be_bytes());
    map.extend((u64::from(count) << 18 | u64::from(count)).to_be_bytes().split_at(2).1);
    map.extend(14_u32.to_be_bytes());
    map.extend((4 + 8 * count).to_be_bytes());
    for (n, (time, packet)) in (0..).zip(points) {
        map.extend((n << 14 | time >> 18 & 0x3ffe_u32).to_be_bytes());
        map.extend(packet.to_be_bytes());
    }
    for (time, packet) in points {
        map.extend(((time >> 8 & 0x7ff) << 17 | packet & 0x1_ffff).to_be_bytes());
    }
    bytes.extend((map.len() as u32).to_be_bytes());
    bytes.extend(map);
    bytes
}

/// A clip of `units` units, the number of each in all of its packets. Nothing
/// in it can be decoded.
pub fn numbered_clip(units: usize) -> Vec<u8> {
    let mut bytes = clip(&[], units);
    bytes.truncate(units * UNIT);
    for (n, unit) in (0_u32..).zip(bytes.as_chunks_mut::<UNIT>().0) {
        unit.as_chunks_mut::<192>().0.iter_mut().for_each(|packet| packet[188..].copy_from_slice(&n.to_be_bytes()));
    }
    bytes
}

/// How many units a second the titles' clips of [`titles_disc`] have.
pub const TITLE_UNITS: usize = 2;

/// A Blu-ray with a menu and three titles more, their clips of
/// [`TITLE_UNITS`] units a second with an entry point every second:
/// - playlist 20 plays 700 seconds of clip 00020, from its first second on,
///   with a chapter every 100 seconds;
/// - playlist 21 plays 650 seconds of clip 00021 and has no chapter;
/// - playlist 22 plays 20 seconds of clip 00020.
///
/// The clip of the menu's own playlist has one entry point, at its start.
pub fn titles_disc() -> Vec<(&'static str, Vec<u8>)> {
    const S: u32 = 45_000;
    // Every 45056 ticks, a multiple of 256: a point a second, or nearly.
    let points: Vec<(u32, u32)> = (0..720).map(|n| (n * 45_056, n * TITLE_UNITS as u32 * 32)).collect();
    let marks: Vec<(u16, u32)> = (0..7).map(|n| (0, S + n * 100 * S)).collect();
    let mut files = menu_files(100);
    files.extend([
        ("BDMV/PLAYLIST/00020.mpls", playlist(&[("00020", S, 701 * S)], &marks)),
        ("BDMV/PLAYLIST/00021.mpls", playlist(&[("00021", 0, 650 * S)], &[])),
        ("BDMV/PLAYLIST/00022.mpls", playlist(&[("00020", 0, 20 * S)], &[])),
        ("BDMV/CLIPINF/00002.clpi", clip_information(&[(0, 0)])),
        ("BDMV/CLIPINF/00020.clpi", clip_information(&points)),
        ("BDMV/STREAM/00020.m2ts", numbered_clip(720 * TITLE_UNITS)),
        ("BDMV/CLIPINF/00021.clpi", clip_information(&points)),
        ("BDMV/STREAM/00021.m2ts", numbered_clip(720 * TITLE_UNITS)),
    ]);
    files
}

fn segment(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut bytes = vec![kind];
    bytes.extend((body.len() as u16).to_be_bytes());
    bytes.extend(body);
    bytes
}

/// The menu's clip, its one button at `x`.
pub fn menu_clip(x: u16) -> Vec<u8> {
    long_menu_clip(x, 1)
}

/// [`menu_clip`], going on for `units` of 6144 bytes.
pub fn long_menu_clip(x: u16, units: usize) -> Vec<u8> {
    let mut button = Vec::new();
    button.extend([0, 1, 0, 0, 0]);
    button.extend(x.to_be_bytes());
    button.extend(200_u16.to_be_bytes());
    button.extend([0; 8]);
    // Its normal and selected pictures are object 1; it has no other.
    button.extend([0, 1, 0, 1, 0, 0xff]);
    button.extend([0, 1, 0, 1, 0, 0xff]);
    button.extend([0xff; 4]);
    button.extend(1_u16.to_be_bytes());
    // Jump to movie object 1, which plays playlist 10: a button's commands
    // name no playlist that is not in the menu's own.
    button.extend([0x21, 0x80, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0]);
    let mut pages = vec![0x80, 0, 0, 0, 1];
    pages.extend([0, 0]);
    pages.extend([0; 12]);
    pages.extend([0x10, 0, 0, 0, 0, 0, 1]);
    pages.extend([0, 0, 1]);
    pages.extend(button);
    let mut composition = Vec::new();
    composition.extend(1920_u16.to_be_bytes());
    composition.extend(1080_u16.to_be_bytes());
    composition.extend([0x10, 0, 0, 0x80, 0xc0]);
    composition.extend(&(pages.len() as u32).to_be_bytes()[1..]);
    composition.extend(pages);
    // Four by two pixels of colour 1.
    let picture = [0, 0, 16, 0, 4, 0, 2, 0, 0x84, 1, 0, 0, 0, 0x84, 1, 0, 0];
    let mut object = vec![0, 1, 0, 0xc0];
    object.extend(&(picture.len() as u32 - 3).to_be_bytes()[1..]);
    object.extend(&picture[3..]);
    clip(&[segment(0x18, &composition), segment(0x14, &[0, 0, 1, 235, 128, 128, 255]), segment(0x15, &object), segment(0x80, &[])], units)
}

/// A clip of whole units, at least `units`: sixteen null packets, each
/// segment in a PES packet of its own, then null packets.
fn clip(segments: &[Vec<u8>], units: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut put = |pid: u16, start: bool, continuity: u8, payload: &[u8]| {
        let mut packet = [0xff_u8; 192];
        packet[..4].fill(0);
        packet[4] = 0x47;
        packet[5] = u8::from(start) << 6 | (pid >> 8) as u8;
        packet[6] = pid as u8;
        let stuffing = 184 - payload.len();
        packet[7] = if stuffing == 0 { 0x10 } else { 0x30 } | continuity;
        if stuffing > 0 {
            packet[8] = (stuffing - 1) as u8;
        }
        if stuffing > 1 {
            packet[9] = 0;
        }
        packet[8 + stuffing..].copy_from_slice(payload);
        bytes.extend(packet);
    };
    for continuity in 0..16 {
        put(0x1fff, false, continuity, &[0xff; 184]);
    }
    let mut continuity = 0;
    for (n, segment) in segments.iter().enumerate() {
        let pts = 180_000 + n as u32;
        let mut pes = vec![0, 0, 1, 0xbd];
        pes.extend(((8 + segment.len()) as u16).to_be_bytes());
        pes.extend([0x80, 0x80, 5]);
        pes.extend([0x21, (pts >> 22) as u8, (pts >> 14 & 0xfe) as u8 | 1, (pts >> 7) as u8, (pts << 1 & 0xfe) as u8 | 1]);
        pes.extend(segment);
        for (part, chunk) in pes.chunks(184).enumerate() {
            put(0x1400, part == 0, continuity, chunk);
            continuity = (continuity + 1) & 0x0f;
        }
    }
    let null = |n: usize| {
        let mut packet = [0xff_u8; 192];
        packet[..8].copy_from_slice(&[0, 0, 0, 0, 0x47, 0x1f, 0xff, 0x10 | (n % 16) as u8]);
        packet
    };
    let mut n = 0;
    while bytes.len() < units.max(1) * UNIT || !bytes.len().is_multiple_of(UNIT) {
        bytes.extend(null(n));
        n += 1;
    }
    bytes
}

/// The menu file of [`dvd_menu_disc`] its one page is in.
pub const DVD_MENU: &str = "VIDEO_TS/VTS_01_0.VOB";

/// Bytes of a DVD's sector and pack.
const SECTOR: usize = 2048;

/// A synthetic DVD of one title, `episode` sectors long: its title set's
/// menu is one page with one button, at `x`, that plays the title's first
/// chapter; the disc's own menu file shows nothing to choose from. The menu
/// is there in English and in French, and looks the same in both.
pub fn dvd_menu_disc(x: u16, episode: usize) -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("VIDEO_TS/VIDEO_TS.IFO", dvd_information(b"DVDVIDEO-VMG", 0xc8, 0x82, 0)),
        ("VIDEO_TS/VIDEO_TS.VOB", dvd_navigation(None)),
        ("VIDEO_TS/VTS_01_0.IFO", dvd_information(b"DVDVIDEO-VTS", 0xd0, 0x83, 1)),
        (DVD_MENU, dvd_menu(x)),
        ("VIDEO_TS/VTS_01_1.VOB", vec![0x5a; episode * SECTOR]),
    ]
}

/// The bytes of [`DVD_MENU`]: the page's navigation pack and its picture's.
pub fn dvd_menu(x: u16) -> Vec<u8> {
    // One control sequence over four bytes of run-length data.
    let unit = [0, 30, 0, 8, 0x45, 0xbb, 0, 0, 0, 0, 0, 8, 0x03, 0x32, 0x10, 0x04, 0xff, 0xf0, 0x05, 0, 0, 3, 0, 0, 1, 0x06, 0, 4, 0, 5, 0x01, 0xff];
    let mut picture = vec![0x80, 0, 0, 0x20];
    picture.extend((unit.len() as u16).to_be_bytes());
    picture.extend(&unit[2..]);
    let mut bytes = dvd_navigation(Some(x));
    bytes.extend(dvd_pack(&[(0xbd, picture)]));
    bytes
}

/// `clear` as a protected DVD has it: past its first 128 bytes, every pack of
/// the picture is scrambled. Navigation packs never are.
pub fn scrambled(clear: &[u8]) -> Vec<u8> {
    let mut bytes = clear.to_vec();
    for pack in bytes.as_chunks_mut::<SECTOR>().0.iter_mut().filter(|pack| pack[17] == 0xbd) {
        pack[20] |= 0x10;
        pack[128..].iter_mut().for_each(|b| *b ^= 0x5a);
    }
    bytes
}

/// A pack: its header, then each packet with its stream id, padded.
fn dvd_pack(packets: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let mut sector = vec![0, 0, 1, 0xba, 0x44, 0, 4, 0, 4, 1, 1, 0x89, 0xc3, 0xf8];
    for (id, payload) in packets {
        sector.extend([0, 0, 1, *id]);
        sector.extend((payload.len() as u16).to_be_bytes());
        sector.extend(payload);
    }
    sector.resize(SECTOR, 0xff);
    sector
}

/// A navigation pack, with a highlight of one button at `button`.
fn dvd_navigation(button: Option<u16>) -> Vec<u8> {
    let mut packet = vec![0; 980];
    let pci = &mut packet[1..];
    if let Some(x) = button {
        (pci[0x61], pci[0x6e], pci[0x71]) = (1, 0x10, 1);
        pci[0x76..0x7e].copy_from_slice(&[0x32, 0x10, 0xfe, 0xdc, 0x76, 0x54, 0xba, 0x98]);
        let (right, bottom) = (x + 3, 1_u16);
        pci[0x8e..0x94].copy_from_slice(&[
            1 << 6 | (x >> 4) as u8,
            ((x & 0xf) as u8) << 4 | (right >> 8) as u8,
            right as u8,
            0,
            (bottom >> 8) as u8,
            bottom as u8,
        ]);
        // JumpVTS_PTT: title 1 of the set, chapter 1.
        pci[0x98..0xa0].copy_from_slice(&[0x30, 5, 0, 1, 0, 1, 0, 0]);
    }
    dvd_pack(&[(0xbb, vec![0; 18]), (0xbf, packet)])
}

/// An information file: its header sector, the disc's title table when it
/// is the video manager's, and at `pointer` a table of one menu, `entry`, in
/// English and in French, from the file's first sector to its `last`.
fn dvd_information(signature: &[u8; 12], pointer: usize, entry: u8, last: u32) -> Vec<u8> {
    let mut chain = vec![0; 260];
    chain[3] = 1;
    chain[232..234].copy_from_slice(&236_u16.to_be_bytes());
    chain[256..260].copy_from_slice(&last.to_be_bytes());
    let mut unit = vec![0, 1, 0, 0, 0, 0, 0, 0, entry, 0, 0, 0, 0, 0, 0, 16];
    unit.extend(&chain);
    let end = unit.len() as u32 - 1;
    unit[4..8].copy_from_slice(&end.to_be_bytes());
    // Both languages show the one unit.
    let mut menus = vec![0, 2, 0, 0, 0, 0, 0, 0, b'e', b'n', 0, 0, 0, 0, 0, 24, b'f', b'r', 0, 0, 0, 0, 0, 24];
    menus.extend(unit);
    let end = menus.len() as u32 - 1;
    menus[4..8].copy_from_slice(&end.to_be_bytes());
    let mut bytes = vec![0; SECTOR];
    bytes[..12].copy_from_slice(signature);
    let mut tables = vec![(pointer, menus)];
    if signature == b"DVDVIDEO-VMG" {
        // One title: title 1 of set 1.
        tables.insert(0, (0xc4, vec![0, 1, 0, 0, 0, 0, 0, 19, 0, 1, 0, 1, 0, 0, 1, 1, 0, 0, 0, 0]));
    }
    for (pointer, mut table) in tables {
        let sector = (bytes.len() / SECTOR) as u32;
        bytes[pointer..pointer + 4].copy_from_slice(&sector.to_be_bytes());
        table.resize(table.len().next_multiple_of(SECTOR), 0);
        bytes.extend(table);
    }
    bytes
}

/// A title of [`dvd_titles_disc`]: the first and last sector of each of its
/// cells. A `still` one stops on its last cell until the viewer goes on.
pub struct DvdTitle<'a> {
    pub cells: &'a [(u32, u32)],
    pub still: bool,
}

/// A synthetic DVD of one title set with these `titles`, and with `video` in
/// files of these `sectors` each.
pub fn dvd_titles_disc(titles: &[DvdTitle<'_>], video: &[u8], sectors: &[usize]) -> Vec<(String, Vec<u8>)> {
    let word = |n: usize| (n as u32).to_be_bytes();
    let short = |n: usize| (n as u16).to_be_bytes();
    let table = |count: usize, mut body: Vec<u8>, from: usize| {
        let mut table = short(count).to_vec();
        table.extend([0, 0]);
        table.extend(word(from + body.len() - 1));
        table.append(&mut body);
        table
    };
    let file = |signature: &[u8; 12], tables: Vec<(usize, Vec<u8>)>| {
        let mut bytes = vec![0; SECTOR];
        bytes[..12].copy_from_slice(signature);
        for (pointer, table) in tables {
            let sector = word(bytes.len() / SECTOR);
            bytes[pointer..pointer + 4].copy_from_slice(&sector);
            bytes.extend(table);
            bytes.resize(bytes.len().next_multiple_of(SECTOR), 0);
        }
        bytes
    };
    let (mut disc, mut parts, mut part_entries, mut chains, mut chain_bytes) = (vec![], vec![], vec![], vec![], vec![]);
    for (n, title) in titles.iter().enumerate() {
        disc.extend([0, 1]);
        disc.extend(short(title.cells.len()));
        disc.extend([0, 0, 1, n as u8 + 1, 0, 0, 0, 0]);
        parts.extend(word(8 + 4 * titles.len() + part_entries.len()));
        for cell in 1..=title.cells.len() {
            part_entries.extend(short(n + 1));
            part_entries.extend(short(cell));
        }
        chains.extend([0x81 + n as u8, 0, 0, 0]);
        chains.extend(word(8 + 8 * titles.len() + chain_bytes.len()));
        let count = title.cells.len();
        let map = count.next_multiple_of(4);
        let mut chain = vec![0; 236];
        (chain[2], chain[3]) = (count as u8, count as u8);
        (chain[6], chain[7]) = (count as u8, 0x40);
        chain[230..232].copy_from_slice(&short(236));
        chain[232..234].copy_from_slice(&short(236 + map));
        chain.extend((1..=count as u8).chain(std::iter::repeat(0)).take(map));
        for (at, (first, last)) in title.cells.iter().enumerate() {
            let navigation = |sector: &u32| video.get(*sector as usize * SECTOR + 14..).is_some_and(|b| b.starts_with(&[0, 0, 1, 0xbb]));
            let unit = (*first..=*last).rev().find(navigation).unwrap_or(*first);
            chain.extend([0, 0, if title.still && at + 1 == count { 0xff } else { 0 }, 0, 0, 0, 1, 0x40]);
            chain.extend([*first, 0, unit, *last].iter().flat_map(|sector| sector.to_be_bytes()));
        }
        chain_bytes.append(&mut chain);
    }
    parts.append(&mut part_entries);
    chains.append(&mut chain_bytes);
    let mut files = vec![
        ("VIDEO_TS/VIDEO_TS.IFO".to_owned(), file(b"DVDVIDEO-VMG", vec![(0xc4, table(titles.len(), disc, 8))])),
        ("VIDEO_TS/VTS_01_0.IFO".to_owned(), file(b"DVDVIDEO-VTS", vec![(0xc8, table(titles.len(), parts, 8)), (0xcc, table(titles.len(), chains, 8))])),
    ];
    let mut rest = video;
    for (n, sectors) in sectors.iter().enumerate() {
        let (file, after) = rest.split_at((sectors * SECTOR).min(rest.len()));
        files.push((format!("VIDEO_TS/VTS_01_{}.VOB", n + 1), file.to_vec()));
        rest = after;
    }
    files
}

/// The navigation frame of a disc of these `files`. `None` when they are no
/// disc's.
pub fn navigation_frame(files: &[(String, Vec<u8>)]) -> Option<Vec<u8>> {
    struct Memory<'a>(&'a [(String, Vec<u8>)]);
    impl crate::DiscFolder for Memory<'_> {
        fn list(&self, _: &dyn Fn() -> bool) -> Result<Vec<scryer_transcode_command::DiscFile>, crate::Unread> {
            Ok(self.0.iter().map(|(path, bytes)| scryer_transcode_command::DiscFile { path: path.clone(), length: bytes.len() as u64 }).collect())
        }
        fn read(&self, path: &str) -> Result<Box<dyn std::io::Read>, crate::Unread> {
            let found = self.0.iter().find(|(p, _)| p == path).ok_or(scryer_transcode_link::messages::PassEnd::PassDiscUnreadable)?;
            Ok(Box::new(std::io::Cursor::new(found.1.clone())))
        }
    }
    crate::navigation::encode_noting(&Memory(files), None, &|| false, &|_| {}).ok()
}

/// Bytes that look random and are the same each time.
struct Noise(u64);

impl Noise {
    fn byte(&mut self) -> u8 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 32) as u8
    }
}

/// The video of a title set: units of `units` sectors each, every one a
/// navigation pack and then sound in each eighth pack and video in the rest,
/// with a picture row's start code in every third.
pub fn dvd_title_video(units: &[u32]) -> Vec<u8> {
    let mut noise = Noise(0x9e37_79b9_7f4a_7c15);
    let mut bytes = Vec::new();
    for length in units {
        let first = (bytes.len() / SECTOR) as u32;
        for sector in first..first + length {
            bytes.extend(if sector == first { title_navigation(sector, length - 1) } else { title_media(sector, &mut noise) });
        }
    }
    bytes
}

/// The header of the pack that is `sector`, its clock in step.
fn title_pack(sector: u32) -> [u8; 14] {
    let clock = u64::from(sector) * 100 + 1000;
    let bits = |shift: u32, mask: u64| ((clock >> shift) & mask) as u8;
    let (high, middle, low) = (0x44 | bits(27, 0x38) | bits(28, 3), bits(12, 0xf8) | 4 | bits(13, 3), ((clock << 3) & 0xf8) as u8 | 4);
    [0, 0, 1, 0xba, high, bits(20, 0xff), middle, bits(5, 0xff), low, 1, 1, 0x89, 0xc3, 0xf8]
}

fn title_navigation(sector: u32, end: u32) -> Vec<u8> {
    let mut presentation = vec![0; 980];
    presentation[1..5].copy_from_slice(&sector.to_be_bytes());
    let mut search = vec![0; 1018];
    search[0] = 1;
    search[5..9].copy_from_slice(&sector.to_be_bytes());
    search[9..13].copy_from_slice(&end.to_be_bytes());
    let mut pack = dvd_pack(&[(0xbb, vec![0; 18]), (0xbf, presentation), (0xbf, search)]);
    pack[..14].copy_from_slice(&title_pack(sector));
    pack
}

fn title_media(sector: u32, noise: &mut Noise) -> Vec<u8> {
    // No byte of it is zero, so it holds no start code but those put there.
    let mut noise = |bytes: usize| std::iter::from_fn(|| Some(noise.byte() | 1)).take(bytes).collect::<Vec<u8>>();
    let mut pack = if sector.is_multiple_of(8) {
        // Three bytes of header, and four that say where the frame starts.
        let mut sound = vec![0x81, 0, 0, 0x80, 1, 2, 1];
        sound.extend(noise(1493));
        // Counted from the pointer's last byte.
        sound[6 + 0x201..6 + 0x203].copy_from_slice(&[0x0b, 0x77]);
        let padding = SECTOR - 14 - 6 - sound.len() - 6;
        dvd_pack(&[(0xbd, sound), (0xbe, vec![0xff; padding])])
    } else {
        let mut video = vec![0x81, 0, 0];
        video.extend(noise(SECTOR - 14 - 6 - 3));
        if sector.is_multiple_of(3) {
            let row = (sector % 30) as u8 + 1;
            video[900..904].copy_from_slice(&[0, 0, 1, row]);
        }
        dvd_pack(&[(0xe0, video)])
    };
    pack[..14].copy_from_slice(&title_pack(sector));
    pack
}

/// What `video` is scrambled with one key and then descrambled with another:
/// past the first 128 bytes, every pack that is no navigation pack is as good
/// as random. `marked`: as it is before it is descrambled, still saying so.
pub fn wrongly_descrambled(video: &[u8], marked: bool) -> Vec<u8> {
    let mut noise = Noise(0x2545_f491_4f6c_dd1d);
    let mut bytes = video.to_vec();
    for pack in bytes.as_chunks_mut::<SECTOR>().0.iter_mut().filter(|pack| pack[17] != 0xbb) {
        pack[20] |= if marked { 0x10 } else { 0 };
        pack[128..].iter_mut().for_each(|b| *b ^= noise.byte());
    }
    bytes
}
