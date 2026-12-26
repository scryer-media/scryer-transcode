use super::*;
use serde_json::{Value, json};

const NO_HASH: [u8; 32] = [0; 32];

fn riff(chunks: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut file = b"RIFF\0\0\0\0WEBP".to_vec();
    for (name, body) in chunks {
        file.extend(*name);
        file.extend((body.len() as u32).to_le_bytes());
        file.extend(body);
        file.extend(vec![0; body.len() % 2]);
    }
    let length = (file.len() - 8) as u32;
    file[4..8].copy_from_slice(&length.to_le_bytes());
    file
}

/// The body of a `VP8L` chunk with `extra` bytes that are no image: nothing
/// here decodes one.
fn vp8l(width: u32, height: u32, extra: &[u8]) -> Vec<u8> {
    [&[0x2f][..], &((width - 1) | ((height - 1) << 14)).to_le_bytes(), extra].concat()
}

fn vp8(width: u16, height: u16) -> Vec<u8> {
    [&[0, 0, 0, 0x9d, 0x01, 0x2a][..], &width.to_le_bytes(), &height.to_le_bytes(), b"image"].concat()
}

fn vp8x(flags: u8, width: u32, height: u32) -> Vec<u8> {
    [&[flags, 0, 0, 0][..], &(width - 1).to_le_bytes()[..3], &(height - 1).to_le_bytes()[..3]].concat()
}

fn lossless(width: u32, height: u32, extra: &[u8]) -> Vec<u8> {
    riff(&[(b"VP8L", vp8l(width, height, extra))])
}

fn lossy(width: u16, height: u16) -> Vec<u8> {
    riff(&[(b"VP8 ", vp8(width, height))])
}

fn lossy_alpha(width: u16, height: u16) -> Vec<u8> {
    riff(&[(b"VP8X", vp8x(ALPHA, width.into(), height.into())), (b"ALPH", b"see".to_vec()), (b"VP8 ", vp8(width, height))])
}

fn animated() -> Vec<u8> {
    riff(&[(b"VP8X", vp8x(ANIMATED, 720, 480)), (b"ANIM", vec![0; 6]), (b"ANMF", vec![0; 16])])
}

fn area(x: u16, y: u16, width: u16, height: u16) -> Option<MenuArea> {
    Some(MenuArea { x, y, width, height })
}

fn playlist(number: u32) -> DrawnTarget {
    DrawnTarget::new(DrawnTargetKind::Playlist, Some(number))
}

fn read(place: ReadingPlace, area: Option<MenuArea>, text: &str) -> MenuReading {
    MenuReading { place, area, result: ReadingResult::Read { text: text.into() } }
}

fn facts(kind: MenuPagesKind, pages: Vec<DrawnPage>) -> MenuPagesFacts {
    MenuPagesFacts {
        kind,
        state: MenuPagesState::Complete,
        source: MenuPagesSource::FinishedRead,
        language: DiscLanguage::new("EN"),
        menu_hash: MenuHasher::new(kind).part("menu", b"fixture").finish(),
        pages,
    }
}

type Menu = (MenuPagesFacts, Vec<Vec<u8>>);

fn hdmv() -> Menu {
    let run = |number, sequence| DrawnTarget { sequence: Some(sequence), title: Some(3), audio: Some(1), subtitle: Some(2), ..playlist(number) };
    let first = DrawnPage {
        width: 1920,
        height: 1080,
        still: Some(0),
        background: PageBackground::Included,
        id: Some(0),
        playlist: Some(1),
        titles: vec![0, 0xffff],
        language: DiscLanguage::new("en"),
        buttons: vec![
            DrawnButton {
                area: area(100, 200, 300, 40),
                id: Some(7),
                normal: Some(1),
                chosen: Some(2),
                targets: vec![run(800, 0), run(801, 1)],
                readings: vec![
                    read(ReadingPlace::Picture, area(100, 200, 300, 40), "Part One"),
                    MenuReading { place: ReadingPlace::RightAndBelow, area: area(400, 200, 300, 80), result: ReadingResult::Nothing },
                ],
                ..Default::default()
            },
            DrawnButton {
                area: area(0, 0, 1920, 1080),
                id: Some(8),
                auto_action: true,
                targets: vec![DrawnTarget { computed: true, ..DrawnTarget::new(DrawnTargetKind::Object, None) }],
                page: Some(1),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let pop_up = DrawnPage { width: 1920, height: 1080, still: Some(3), id: Some(1), pop_up: true, ..Default::default() };
    let pictures = vec![lossy(1920, 1080), lossless(300, 40, b"normal"), lossless(300, 40, b"chosen"), lossy_alpha(1920, 1080)];
    (facts(MenuPagesKind::Hdmv, vec![first, pop_up]), pictures)
}

fn dvd() -> Menu {
    let page = DrawnPage {
        width: 720,
        height: 480,
        still: Some(0),
        background: PageBackground::Missing,
        id: Some(0),
        aspect: Some(PageAspect::Wide),
        wide_fit: Some(WideFit::Letterbox),
        program_chain: Some(ProgramChain { title_set: 1, number: 2 }),
        language: DiscLanguage::new("fr"),
        buttons: vec![DrawnButton {
            area: area(10, 10, 100, 20),
            id: Some(1),
            targets: vec![
                DrawnTarget { chapter: Some(4), by_running: true, ..DrawnTarget::new(DrawnTargetKind::Chapter, Some(2)) },
                DrawnTarget { title_set: Some(1), ..DrawnTarget::new(DrawnTargetKind::Menu, Some(3)) },
            ],
            readings: vec![MenuReading { place: ReadingPlace::Picture, area: None, result: ReadingResult::Failed }],
            depends_on: Some(DependsOn::Resume),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut facts = facts(MenuPagesKind::Dvd, vec![page]);
    facts.state = MenuPagesState::Partial(MenuPagesPartial::BackgroundMissing);
    facts.source = MenuPagesSource::FetchedAhead;
    (facts, vec![lossless(720, 480, b"")])
}

fn java() -> Menu {
    let play =
        DrawnTarget { item: Some(1), mark: Some(2), audio: Some(3), subtitle: Some(4), angle: Some(2), at_startup: true, behind_menu: true, ..playlist(800) };
    let first = DrawnPage {
        width: 1280,
        height: 720,
        still: Some(0),
        buttons: vec![
            DrawnButton { area: area(5, 5, 50, 50), targets: vec![play], playlist_repeated: true, normal: Some(1), ..Default::default() },
            DrawnButton { page: Some(1), written: Some("Extras".into()), ..Default::default() },
        ],
        links: PageLinks { right: Some(1), ..Default::default() },
        ..Default::default()
    };
    let second = DrawnPage { width: 1280, height: 720, links: PageLinks { left: Some(0), ..Default::default() }, ..Default::default() };
    let mut facts = facts(MenuPagesKind::Java, vec![first, second]);
    facts.source = MenuPagesSource::ReadInProgress;
    facts.language = None;
    (facts, vec![lossy_alpha(1280, 720), lossless(50, 50, b"normal")])
}

fn page() -> DrawnPage {
    DrawnPage { width: 10, height: 10, ..Default::default() }
}

fn entry(bytes: &[u8]) -> Value {
    json!({ "length": bytes.len(), "blake3": crate::blake3_digest(bytes), "data": STANDARD.encode_to_string(bytes) })
}

fn header(facts: &MenuPagesFacts, pictures: &[Value]) -> Value {
    let MenuPagesFacts { kind, state, source, language, menu_hash, pages } = facts;
    json!({
        "kind": kind, "state": state, "source": source, "language": language,
        "menu_hash": menu_hash, "pages": pages, "pictures": pictures,
    })
}

/// A frame of any JSON, valid or not.
fn raw(header: &Value) -> Vec<u8> {
    let json = serde_json::to_vec(header).unwrap();
    [&(json.len() as u32).to_be_bytes()[..], &json].concat()
}

/// Both ends refuse the menu for the same reason.
fn refused(facts: &MenuPagesFacts, pictures: &[Vec<u8>]) -> MenuPagesError {
    let entries: Vec<Value> = pictures.iter().map(|p| entry(p)).collect();
    let why = decode(&raw(&header(facts, &entries))).unwrap_err();
    assert_eq!(encode(facts, pictures), Err(why));
    why
}

#[test]
fn a_frame_gives_back_each_kind_of_menu() {
    for (mut facts, pictures) in [hdmv(), dvd(), java()] {
        for state in MenuPagesState::ALL.iter().filter(|s| s.has_pages()) {
            facts.state = state.clone();
            let menu = decode(&encode(&facts, &pictures).unwrap()).unwrap();
            assert_eq!(menu.facts, facts);
            assert_eq!(menu.pictures.iter().map(|p| &p.bytes).collect::<Vec<_>>(), pictures.iter().collect::<Vec<_>>());
            assert!(menu.pictures.iter().all(|p| p.blake3 == crate::blake3_digest(&p.bytes)));
        }
    }
    let (facts, pictures) = hdmv();
    let menu = decode(&encode(&facts, &pictures).unwrap()).unwrap();
    let forms: Vec<_> = menu.pictures.iter().map(|p| (p.width, p.height, p.coding)).collect();
    assert_eq!(
        forms,
        [
            (1920, 1080, PictureCoding::Lossy { alpha: false }),
            (300, 40, PictureCoding::Lossless),
            (300, 40, PictureCoding::Lossless),
            (1920, 1080, PictureCoding::Lossy { alpha: true }),
        ]
    );
}

/// Written in pieces, a picture is the same base64 as written whole, at
/// every length around a piece's.
#[test]
fn a_picture_of_any_length_comes_back() {
    let mut facts = facts(MenuPagesKind::Dvd, vec![page()]);
    facts.pages[0].still = Some(0);
    for extra in (0..8).chain(PIECE - 30..PIECE + 4).chain([5 * PIECE + 1]) {
        let picture = lossless(10, 10, &vec![0xfb; extra]);
        let frame = encode(&facts, std::slice::from_ref(&picture)).unwrap();
        let sent: Value = serde_json::from_slice(&frame[4..]).unwrap();
        assert_eq!(sent["pictures"][0]["data"], STANDARD.encode_to_string(&picture));
        assert_eq!(decode(&frame).unwrap().pictures[0].bytes, picture);
    }
}

#[test]
fn too_many_of_anything_is_refused() {
    let none: &[Vec<u8>] = &[];
    let of = |pages| facts(MenuPagesKind::Hdmv, pages);
    let with = |button: DrawnButton, n: usize| DrawnPage { buttons: vec![button; n], ..page() };
    let targets = |n| DrawnButton { targets: vec![playlist(1); n], ..Default::default() };
    let readings = |n| DrawnButton {
        readings: vec![MenuReading { place: ReadingPlace::Picture, area: None, result: ReadingResult::NotAttempted }; n],
        ..Default::default()
    };
    let titles = |n| DrawnPage { titles: vec![1; n], ..page() };
    for most in [
        vec![page(); MAX_PAGES],
        vec![with(targets(0), MAX_PAGE_BUTTONS); MAX_BUTTONS / MAX_PAGE_BUTTONS],
        vec![with(targets(MAX_TARGETS), MAX_PAGE_BUTTONS); MAX_MENU_TARGETS / MAX_TARGETS / MAX_PAGE_BUTTONS],
        vec![with(readings(MAX_READINGS), 1)],
        vec![titles(MAX_PAGE_TITLES)],
    ] {
        let menu = of(most);
        assert_eq!(decode(&encode(&menu, none).unwrap()).unwrap().facts, menu);
    }
    // Well past the bound: what is not kept is still read past.
    for (pages, why) in [
        (vec![], MenuPagesError::NoPages),
        (vec![page(); MAX_PAGES + 5], MenuPagesError::TooManyPages),
        (vec![with(targets(0), MAX_PAGE_BUTTONS + 5)], MenuPagesError::TooManyButtons),
        (vec![with(targets(0), MAX_PAGE_BUTTONS); MAX_BUTTONS / MAX_PAGE_BUTTONS + 3], MenuPagesError::TooManyButtons),
        (vec![with(targets(MAX_TARGETS + 5), 1)], MenuPagesError::TooManyTargets),
        (vec![with(targets(MAX_TARGETS), MAX_PAGE_BUTTONS); 5], MenuPagesError::TooManyTargets),
        (vec![with(readings(MAX_READINGS + 1), 1)], MenuPagesError::TooManyReadings),
        (vec![titles(MAX_PAGE_TITLES + 1)], MenuPagesError::TooManyTitles),
    ] {
        assert_eq!(refused(&of(pages), none), why);
    }
    assert_eq!(refused(&of(vec![page()]), &vec![lossless(1, 1, b""); MAX_PICTURES + 1]), MenuPagesError::TooManyPictures);
}

#[test]
fn an_index_without_its_page_or_picture_is_refused() {
    type Change = fn(&mut Vec<DrawnPage>);
    let changes: [(Change, MenuPagesError); 9] = [
        (|p| p[0].buttons[0].page = Some(2), MenuPagesError::PageIndex),
        (|p| p[0].links.left = Some(2), MenuPagesError::PageIndex),
        (|p| p[0].links.right = Some(2), MenuPagesError::PageIndex),
        (|p| p[0].links.top = Some(2), MenuPagesError::PageIndex),
        (|p| p[1].links.bottom = Some(u16::MAX), MenuPagesError::PageIndex),
        (|p| p[0].still = Some(4), MenuPagesError::PictureIndex),
        (|p| p[0].buttons[0].normal = Some(4), MenuPagesError::PictureIndex),
        (|p| p[0].buttons[1].chosen = Some(u16::MAX), MenuPagesError::PictureIndex),
        (|p| p[0].still = None, MenuPagesError::BackgroundWithoutStill),
    ];
    for (change, why) in changes {
        let (mut facts, pictures) = hdmv();
        change(&mut facts.pages);
        assert_eq!(refused(&facts, &pictures), why);
    }
}

#[test]
fn an_area_lies_on_its_page_and_may_be_all_of_it_only_where_the_disc_says_so() {
    for off in [area(1901, 0, 20, 20), area(0, 1061, 20, 20), area(5, 5, 0, 40), area(u16::MAX, 0, 20, 20)] {
        let (mut facts, pictures) = hdmv();
        facts.pages[0].buttons[0].readings[1].area = off;
        assert_eq!(refused(&facts, &pictures), MenuPagesError::AreaOutsidePage, "{off:?}");
        facts.pages[0].buttons[0].area = off;
        facts.pages[0].buttons[0].readings.clear();
        assert_eq!(refused(&facts, &pictures), MenuPagesError::AreaOutsidePage, "{off:?}");
    }
    for ((mut facts, pictures), whole) in [(hdmv(), None), (dvd(), None), (java(), Some(MenuPagesError::AreaWholePage))] {
        let (width, height) = (facts.pages[0].width, facts.pages[0].height);
        facts.pages[0].buttons[0].area = area(0, 0, width, height);
        match whole {
            None => assert!(encode(&facts, &pictures).is_ok()),
            Some(why) => assert_eq!(refused(&facts, &pictures), why),
        }
        facts.pages[0].buttons[0].area = area(0, 0, width, height - 1);
        assert!(encode(&facts, &pictures).is_ok());
    }
    let (mut facts, pictures) = hdmv();
    facts.pages[0].buttons[0].readings[1].area = None;
    assert_eq!(refused(&facts, &pictures), MenuPagesError::ReadingWithoutArea);
}

#[test]
fn pages_and_pictures_have_a_size_within_bounds() {
    let (good, pictures) = java();
    for (width, height) in [(0, 720), (1280, 0), (MAX_PAGE_SIDE + 1, 720), (1280, MAX_PAGE_SIDE + 1)] {
        let mut facts = good.clone();
        (facts.pages[1].width, facts.pages[1].height) = (width, height);
        assert_eq!(refused(&facts, &pictures), MenuPagesError::PageSize);
    }
    let still = |picture: Vec<u8>| refused(&good, &[picture, pictures[1].clone()]);
    assert_eq!(still(lossy(720, 480)), MenuPagesError::StillSize);
    assert_eq!(still(lossless(1281, 720, b"")), MenuPagesError::StillSize);
    assert_eq!(still(lossless(4097, 720, b"")), MenuPagesError::PictureSize);
    assert_eq!(still(lossy(1280, 4097)), MenuPagesError::PictureSize);
}

#[test]
fn a_still_may_be_lossy_and_a_buttons_picture_may_not() {
    let (facts, pictures) = java();
    for still in [lossy(1280, 720), lossy_alpha(1280, 720), lossless(1280, 720, b""), riff(&[(b"VP8X", vp8x(0, 1280, 720)), (b"VP8 ", vp8(1280, 720))])] {
        assert!(decode(&encode(&facts, &[still, pictures[1].clone()]).unwrap()).is_ok());
    }
    for button in [lossy(50, 50), lossy_alpha(50, 50)] {
        assert_eq!(refused(&facts, &[pictures[0].clone(), button.clone()]), MenuPagesError::ButtonPictureLossy);
        let mut chosen = facts.clone();
        (chosen.pages[0].buttons[0].normal, chosen.pages[0].buttons[0].chosen) = (None, Some(1));
        assert_eq!(refused(&chosen, &[pictures[0].clone(), button]), MenuPagesError::ButtonPictureLossy);
    }
}

#[test]
fn any_other_picture_is_refused() {
    let (facts, pictures) = java();
    let still = |picture: Vec<u8>| refused(&facts, &[picture, pictures[1].clone()]);
    let (body, x) = (vp8(1280, 720), |flags| vp8x(flags, 1280, 720));
    for moving in [
        animated(),
        riff(&[(b"VP8X", x(0)), (b"ANIM", vec![0; 6])]),
        riff(&[(b"VP8X", x(ALPHA)), (b"ANMF", vec![0; 16])]),
        riff(&[(b"VP8 ", body.clone()), (b"ANMF", vec![0; 16])]),
    ] {
        assert_eq!(still(moving), MenuPagesError::PictureAnimated);
    }
    let with = |mut file: Vec<u8>, at: usize, byte: u8| {
        file[at] = byte;
        file
    };
    let longer = |mut file: Vec<u8>| {
        file.push(0);
        file
    };
    for bad in [
        vec![],
        b"not a picture, though long enough".to_vec(),
        riff(&[]),
        longer(lossy(1280, 720)),
        with(lossy(1280, 720), 4, 0xff),
        with(lossy(1280, 720), 16, 0xff),
        // An interframe, no start code, no width, and a version past 0.
        with(lossy(1280, 720), 20, 1),
        with(lossy(1280, 720), 23, 0),
        riff(&[(b"VP8 ", vp8(0, 720))]),
        with(lossless(1280, 720, b""), 24, 0xe0),
        with(lossless(1280, 720, b""), 20, 0),
        // The canvas is not the image, the flag says no alpha or one that is
        // not there, and chunks that are not named.
        riff(&[(b"VP8X", vp8x(0, 1281, 720)), (b"VP8 ", body.clone())]),
        riff(&[(b"VP8X", x(0)), (b"ALPH", vec![0; 3]), (b"VP8 ", body.clone())]),
        riff(&[(b"VP8X", x(ALPHA)), (b"VP8 ", body.clone())]),
        riff(&[(b"VP8X", x(0x20)), (b"ICCP", vec![0; 4]), (b"VP8 ", body.clone())]),
        riff(&[(b"VP8X", x(0)), (b"VP8L", vp8l(1280, 720, b""))]),
        riff(&[(b"VP8 ", body.clone()), (b"EXIF", vec![0; 4])]),
        riff(&[(b"VP8X", x(0))]),
    ] {
        assert_eq!(still(bad.clone()), MenuPagesError::PictureFormat, "{bad:02x?}");
    }
}

/// A length is refused by what the frame claims, before any of its bytes.
#[test]
fn picture_lengths_past_the_bounds_are_refused() {
    let facts = facts(MenuPagesKind::Hdmv, vec![page()]);
    let claim = |lengths: &[u64]| {
        let entries: Vec<_> = lengths.iter().map(|length| json!({ "length": length, "blake3": NO_HASH, "data": "" })).collect();
        decode(&raw(&header(&facts, &entries))).unwrap_err()
    };
    assert_eq!(claim(&[MAX_PICTURE_BYTES + 1]), MenuPagesError::PictureTooLong);
    assert_eq!(claim(&[u64::MAX, u64::MAX]), MenuPagesError::PictureTooLong);
    assert_eq!(claim(&[MAX_PICTURE_BYTES; 9]), MenuPagesError::PicturesTooLong);
    assert_eq!(claim(&[MAX_PICTURE_BYTES; 8]), MenuPagesError::PictureLength);
}

#[test]
fn a_picture_that_is_not_what_was_sent_is_refused() {
    let facts = facts(MenuPagesKind::Hdmv, vec![page()]);
    // 26 bytes: 36 characters, of which one is padding.
    let picture = lossless(10, 10, b"");
    let with = |change: &dyn Fn(&mut Value)| {
        let mut entry = entry(&picture);
        change(&mut entry);
        decode(&raw(&header(&facts, &[entry])))
    };
    let data = STANDARD.encode_to_string(&picture);
    assert_eq!((picture.len(), data.len()), (26, 36));
    assert!(with(&|_| ()).is_ok());
    assert_eq!(with(&|e| e["length"] = json!(25)), Err(MenuPagesError::PictureLength));
    assert_eq!(with(&|e| e["length"] = json!(28)), Err(MenuPagesError::PictureLength));
    assert_eq!(with(&|e| e["data"] = json!(data.trim_end_matches('='))), Err(MenuPagesError::PictureLength));
    assert_eq!(with(&|e| e["data"] = json!(format!("{data}===="))), Err(MenuPagesError::PictureLength));
    for alphabet in ["-", "_", " ", "="] {
        let bad = format!("{}{alphabet}{}", &data[..8], &data[9..]);
        assert_eq!(with(&|e| e["data"] = json!(bad)), Err(MenuPagesError::PictureEncoding), "{alphabet:?}");
    }
    let other = lossless(10, 11, b"");
    assert_eq!(with(&|e| e["data"] = json!(STANDARD.encode_to_string(&other))), Err(MenuPagesError::DigestMismatch));
    assert_eq!(with(&|e| e["blake3"] = json!(NO_HASH)), Err(MenuPagesError::DigestMismatch));
}

#[test]
fn a_frame_that_is_not_one_json_object_is_refused() {
    let (facts, pictures) = java();
    let good = encode(&facts, &pictures).unwrap();
    for cut in 0..good.len() {
        assert_eq!(decode(&good[..cut]), Err(MenuPagesError::Truncated), "cut at {cut}");
    }
    let mut longer = good.clone();
    longer.push(b' ');
    assert_eq!(decode(&longer), Err(MenuPagesError::TrailingBytes));
    let mut other = good;
    other[4] = b'[';
    assert_eq!(decode(&other), Err(MenuPagesError::JsonMalformed));
    assert_eq!(decode(&u32::MAX.to_be_bytes()), Err(MenuPagesError::JsonTooLong));
    assert_eq!(decode(&vec![0; MAX_MENU_PAGES_BYTES as usize + 1]), Err(MenuPagesError::FrameTooLong));
    // Within the whole bound, and past that of what is not a picture.
    let mut padded = header(&facts, &pictures.iter().map(|p| entry(p)).collect::<Vec<_>>());
    padded["newer"] = json!("x".repeat(MAX_FACTS_BYTES));
    assert_eq!(decode(&raw(&padded)), Err(MenuPagesError::JsonTooLong));
}

#[test]
fn text_is_bounded_and_clean() {
    let (mut facts, pictures) = java();
    for (bad, why) in [
        (String::new(), MenuPagesError::TextLength),
        ("a".repeat(MAX_TEXT + 5), MenuPagesError::TextLength),
        ("a\nb".into(), MenuPagesError::TextUnprintable),
        ("a\u{202e}b".into(), MenuPagesError::TextUnprintable),
    ] {
        facts.pages[0].buttons[0].written = Some(bad.clone());
        assert_eq!(refused(&facts, &pictures), why);
        facts.pages[0].buttons[0].written = None;
        facts.pages[0].buttons[0].readings = vec![read(ReadingPlace::Picture, None, &bad)];
        assert_eq!(refused(&facts, &pictures), why);
        facts.pages[0].buttons[0].readings.clear();
    }
    facts.pages[0].buttons[0].written = Some("é".repeat(MAX_TEXT));
    assert_eq!(decode(&encode(&facts, &pictures).unwrap()).unwrap().facts, facts);
    assert_eq!(text(" Part\r\n  One\u{7} ").as_deref(), Some("Part One"));
    assert_eq!(text(" \n\u{0}"), None);
    for raw in ["é".repeat(500), "ab ".repeat(500), format!("{} b", "a".repeat(MAX_TEXT - 1)), "\u{202e}x".into()] {
        assert_eq!(check_text(&text(&raw).unwrap()), Ok(()), "{raw}");
    }
    assert_eq!(ReadingResult::from(PictureText::Read { text: "a\u{202e}".into() }), ReadingResult::Read { text: "a\u{fffd}".into() });
    assert_eq!(ReadingResult::from(PictureText::Empty), ReadingResult::Nothing);
}

#[test]
fn a_language_is_two_letters() {
    assert_eq!(DiscLanguage::new("EN").unwrap().to_string(), "en");
    assert_eq!(MenuLanguage::from(DiscLanguage::new("ja").unwrap()), MenuLanguage::Ja);
    let (facts, _) = java();
    for bad in ["", "e", "eng", "e1", "é"] {
        assert_eq!(DiscLanguage::new(bad), None);
        let mut header = header(&facts, &[]);
        header["language"] = json!(bad);
        assert_eq!(decode(&raw(&header)), Err(MenuPagesError::JsonMalformed));
    }
}

#[test]
fn a_menu_hash_tells_menus_and_their_parts_apart() {
    let of = |kind, parts: &[(&str, &[u8])]| {
        let mut hasher = MenuHasher::new(kind);
        for (name, bytes) in parts {
            hasher.part(name, bytes);
        }
        hasher.finish()
    };
    let hdmv = of(MenuPagesKind::Hdmv, &[("ab", b"c")]);
    assert_eq!(hdmv, of(MenuPagesKind::Hdmv, &[("ab", b"c")]));
    assert_ne!(hdmv, of(MenuPagesKind::Dvd, &[("ab", b"c")]));
    assert_ne!(hdmv, of(MenuPagesKind::Hdmv, &[("a", b"bc")]));
}

#[test]
fn a_page_passes_on_when_every_button_acts_at_once() {
    let button = |auto_action| DrawnButton { auto_action, ..Default::default() };
    for (buttons, passes) in [(vec![], false), (vec![button(true)], true), (vec![button(true), button(false)], false)] {
        assert_eq!(DrawnPage { buttons, ..page() }.passes_on(), passes);
    }
}

#[test]
fn every_state_has_its_own_code_and_comes_back_from_it() {
    let mut codes = std::collections::HashSet::new();
    for state in MenuPagesState::ALL {
        assert!(codes.insert(state.code()) && state.code().starts_with("MENU_PAGES_") && crate::messages::is_code(state.code()));
        assert_eq!(MenuPagesState::from(state.code().to_owned()), *state);
    }
}

/// Which way a page is shown and what a button hangs on, by the names that
/// travel.
#[test]
fn what_is_said_of_a_dvds_page_has_its_own_names() {
    let names = |values: Vec<Value>| values.into_iter().map(|value| value.as_str().unwrap().to_owned()).collect::<Vec<_>>();
    assert_eq!(names([PageAspect::Standard, PageAspect::Wide].iter().map(|aspect| json!(aspect)).collect()), ["standard", "wide"]);
    let fits = [WideFit::PanScanOrLetterbox, WideFit::PanScan, WideFit::Letterbox, WideFit::Neither];
    assert_eq!(names(fits.iter().map(|fit| json!(fit)).collect()), ["pan_scan_or_letterbox", "pan_scan", "letterbox", "neither"]);
    use DependsOn as On;
    let hangs = [On::Resume, On::Before, On::Random, On::Timer, On::Selection, On::Position, On::Unread, On::Nowhere, On::Limit];
    let named = names(hangs.iter().map(|on| json!(on)).collect());
    assert_eq!(named, ["resume", "before", "random", "timer", "selection", "position", "unread", "nowhere", "limit"]);
    for (on, name) in hangs.iter().zip(named) {
        assert_eq!(serde_json::from_value::<DependsOn>(json!(name)).unwrap(), *on);
    }
}

#[test]
fn what_a_newer_worker_says_is_unknown_and_its_pages_are_kept() {
    let of = |kind: &str, state: &str| {
        raw(&json!({
            "kind": kind, "state": state, "source": "later", "menu_hash": NO_HASH, "newer": 1, "pictures": [],
            "pages": [{ "width": 10, "height": 10, "background": "later", "aspect": "later", "wide_fit": "later", "newer": 1, "buttons": [{
                "depends_on": "later",
                "targets": [{ "kind": "later", "number": 1, "newer": 1 }],
                "readings": [{ "place": "later", "state": "later", "text": "x" }],
            }] }],
        }))
    };
    let MenuPagesFacts { state, source, pages, .. } = decode(&of("hdmv", "MENU_PAGES_LATER")).unwrap().facts;
    assert_eq!((state, source), (MenuPagesState::Unknown("MENU_PAGES_LATER".into()), MenuPagesSource::Unknown));
    assert_eq!((pages[0].background, pages[0].buttons[0].targets[0].kind), (PageBackground::Unknown, DrawnTargetKind::Unknown));
    assert_eq!((pages[0].aspect, pages[0].wide_fit), (Some(PageAspect::Unknown), Some(WideFit::Unknown)));
    assert_eq!(pages[0].buttons[0].depends_on, Some(DependsOn::Unknown));
    let later = MenuReading { place: ReadingPlace::Unknown, area: None, result: ReadingResult::Unknown };
    assert_eq!(pages[0].buttons[0].readings, [later]);
    assert_eq!(decode(&of("later", "MENU_PAGES_COMPLETE")), Err(MenuPagesError::KindUnknown));
    for bad in ["not a code".to_owned(), "A".repeat(MAX_TEXT * 2)] {
        assert_eq!(decode(&of("hdmv", &bad)), Err(MenuPagesError::State));
    }
    for state in MenuPagesState::ALL.iter().filter(|s| !s.has_pages()) {
        assert_eq!(decode(&of("hdmv", state.code())), Err(MenuPagesError::StateWithoutPages));
    }
}

#[test]
fn a_target_that_selects_nothing_says_nothing_of_it() {
    let plain = serde_json::to_value(playlist(800)).unwrap();
    for name in ["audio", "subtitle", "angle"] {
        assert_eq!(plain.get(name), None);
    }
    let chosen = DrawnTarget { angle: Some(2), ..playlist(800) };
    assert_eq!(serde_json::to_value(chosen).unwrap()["angle"], 2);
    // An older worker sends none.
    assert_eq!(serde_json::from_value::<DrawnTarget>(plain).unwrap(), playlist(800));
}
