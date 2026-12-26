use scryer_transcode_bdj::{KeyLed, MemoryDisc, RemoteKey, WalkFault};
use scryer_transcode_link::menu_pages::{PictureCoding, decode};

use super::testing::{fill, image, map, page, rect, screen, step, written};
use super::*;

const DOWN: (RemoteKey, RemoteKey) = (RemoteKey::Down, RemoteKey::Up);

/// The pages, and the numbers of each reel's pictures.
fn made(map: &MenuMap) -> Result<(Made, Vec<Vec<usize>>), Ended> {
    let mut reels = Vec::new();
    let made =
        make(map, &MemoryDisc::new(), Work { stop: &|| false, clock: &|| Duration::ZERO, bound: Duration::MAX, reel: &mut |_, numbers| reels.push(numbers) })?;
    Ok((made, reels))
}

fn two_items() -> MenuMap {
    let mut screens = page(0x30, 0, DOWN, &[(rect(20, 20, 100, 30), 10), (rect(20, 100, 100, 30), 11)]);
    for screen in &mut screens {
        screen.labels.push(written(" The \n first", rect(25, 25, 60, 20)));
    }
    map(screens)
}

#[test]
fn a_menus_pages_and_pictures_are_a_frame_the_core_takes() {
    let (mut made, reels) = made(&two_items()).unwrap();
    assert_eq!(made.state(), &MenuPagesState::Complete);
    assert_eq!(made.pages().len(), 1);
    let page = &made.pages()[0];
    assert_eq!((page.width, page.height, page.buttons.len()), (400, 300, 2));
    let first = page.buttons.iter().position(|button| button.targets.iter().any(|target| target.number == Some(10))).unwrap();
    assert_eq!(page.buttons[first].area, Some(MenuArea { x: 20, y: 20, width: 100, height: 30 }));
    assert_eq!(page.buttons[first].written.as_deref(), Some("The first"));
    assert_eq!(page.buttons[1 - first].written, None);
    let found: Vec<_> = made.found.iter().flatten().map(|(screen, why)| (*screen, *why)).collect();
    assert!(found.contains(&(0, None)) && found.contains(&(1, None)) && made.unplaced().next().is_none());
    assert!(page.still.is_some() && page.buttons.iter().all(|item| item.normal.is_some() && item.chosen.is_some() && item.normal != item.chosen));
    // Each item's picture at rest is read.
    let numbers: Vec<usize> = reels.concat();
    assert_eq!(numbers.len(), 2);
    for number in numbers {
        made.read(number, PictureText::Read { text: format!("item {number}") });
    }
    assert!(made.pages()[0].buttons.iter().all(|item| matches!(&item.readings[..], [MenuReading { place: ReadingPlace::Picture, result: ReadingResult::Read { text }, .. }] if text.starts_with("item "))));
    let (state, frame) = made.frame(MenuPagesSource::FinishedRead, [7; 32]).unwrap();
    let menu = decode(&frame).unwrap();
    assert_eq!((menu.facts.state, menu.facts.pages.len(), menu.pictures.len()), (state, 1, 5));
    // The still alone is lossy.
    for (number, picture) in menu.pictures.iter().enumerate() {
        let is_still = menu.facts.pages[0].still.map(usize::from) == Some(number);
        assert_eq!(matches!(picture.coding, PictureCoding::Lossy { .. }), is_still);
    }
}

/// The chosen colour is one for every item, so its picture is too.
#[test]
fn equal_pictures_are_sent_and_read_once() {
    let mut screens = page(0x30, 0, DOWN, &[(rect(20, 20, 100, 30), 10), (rect(20, 100, 100, 30), 11), (rect(20, 180, 100, 30), 12)]);
    for (chosen, screen) in screens.iter_mut().enumerate() {
        for (n, labelled) in screen.labels.iter_mut().skip(3).enumerate() {
            *labelled = fill(if n == chosen { 0xffffff } else { 0x777777 }, labelled.place);
        }
    }
    let (made, reels) = made(&map(screens)).unwrap();
    assert_eq!((made.pictures().len(), reels.concat().len()), (3, 1));
    assert_eq!(made.shown_on[0].len(), 3);
}

/// Two items with the same single playlist, and one with a playlist of its
/// own.
#[test]
fn a_playlist_that_several_items_play_is_marked() {
    let places = [(rect(20, 20, 100, 30), 10), (rect(20, 100, 100, 30), 10), (rect(20, 180, 100, 30), 11)];
    let (made, _) = made(&map(page(0x30, 0, DOWN, &places))).unwrap();
    let marks: Vec<_> = made.pages()[0].buttons.iter().map(|item| (item.targets[0].number, item.playlist_repeated)).collect();
    assert!(marks.iter().all(|&(playlist, repeated)| repeated == (playlist == Some(10))), "{marks:?}");
}

#[test]
fn what_is_missing_is_in_the_state() {
    let state = |change: &dyn Fn(&mut MenuMap)| {
        let mut map = two_items();
        change(&mut map);
        made(&map).unwrap().0.state
    };
    assert_eq!(state(&|map| map.stopped = Some(WalkStop::Depth)), MenuPagesState::Partial(MenuPagesPartial::WalkDepth));
    assert_eq!(state(&|map| map.stopped = Some(WalkStop::Screens)), MenuPagesState::Partial(MenuPagesPartial::WalkScreens));
    assert_eq!(state(&|map| map.stopped = Some(WalkStop::Instructions)), MenuPagesState::Partial(MenuPagesPartial::WalkInstructions));
    // The walk was given no more time.
    assert_eq!(state(&|map| map.stopped = Some(WalkStop::Cancelled)), MenuPagesState::Partial(MenuPagesPartial::DrawingDeadline));
    assert_eq!(state(&|map| map.screens[1].untried = Some(Untried::Strayed)), MenuPagesState::Partial(MenuPagesPartial::Strayed));
    let ended = WalkFault { keys: vec![RemoteKey::Red], kind: WalkFaultKind::Ended(RunEnd::Finished) };
    assert_eq!(state(&|map| map.faults.push(ended.clone())), MenuPagesState::Partial(MenuPagesPartial::PathEnded));
    // An image the disc does not have, and then each reason before it.
    let missing = |map: &mut MenuMap| map.screens[0].labels.push(image("BDMV/JAR/00000/none.png", rect(0, 0, 9, 9), rect(300, 200, 9, 9)));
    assert_eq!(state(&missing), MenuPagesState::Partial(MenuPagesPartial::PicturesMissing));
    let both = |map: &mut MenuMap| {
        missing(map);
        map.faults.push(ended.clone());
    };
    assert_eq!(state(&both), MenuPagesState::Partial(MenuPagesPartial::PathEnded));
    let strayed = WalkFault { keys: vec![RemoteKey::Up], kind: WalkFaultKind::Strayed { screen: 1 } };
    let three = |map: &mut MenuMap| {
        both(map);
        map.faults.push(strayed.clone());
    };
    assert_eq!(state(&three), MenuPagesState::Partial(MenuPagesPartial::Strayed));
    let all = |map: &mut MenuMap| {
        three(map);
        map.stopped = Some(WalkStop::Screens);
    };
    assert_eq!(state(&all), MenuPagesState::Partial(MenuPagesPartial::WalkScreens));
}

#[test]
fn a_menu_without_a_page_says_why() {
    let fault = |map: &MenuMap| made(map).err();
    let mut nothing = map(vec![screen(Vec::new())]);
    assert_eq!(fault(&nothing), Some(Ended::Fault(MenuPagesFault::NoPage.into())));
    nothing.faults.push(WalkFault { keys: Vec::new(), kind: WalkFaultKind::Ended(RunEnd::Finished) });
    assert_eq!(fault(&nothing), Some(Ended::Fault(MenuPagesFault::ProgramEnded.into())));
    nothing.faults[0].kind = WalkFaultKind::Ended(RunEnd::Failed(BdjError::UnsupportedInstruction { class: "A".into(), method: "b".into(), opcode: 1 }));
    assert_eq!(fault(&nothing), Some(Ended::Fault(MenuPagesFault::CodeUnsupported.into())));
}

/// The clock passes the bound once the first page is drawn: that page is
/// sent, and what led on leads nowhere.
#[test]
fn a_drawing_that_is_late_keeps_the_pages_it_made() {
    let mut screens = page(0x30, 0, DOWN, &[(rect(20, 20, 100, 30), 10), (rect(20, 100, 100, 30), 0)]);
    let last = screens[1].steps.len() - 1;
    screens[1].steps[last] = step(RemoteKey::Enter, &[], KeyLed::Screen(2));
    screens.extend(page(0x60, 2, DOWN, &[(rect(20, 20, 100, 30), 12), (rect(20, 100, 100, 30), 13)]));
    let map = map(screens);
    let asked = std::cell::Cell::new(0_u64);
    let run = |late_from: u64| {
        asked.set(0);
        let clock = || {
            asked.set(asked.get() + 1);
            if asked.get() > late_from { DRAWING_BOUND * 2 } else { Duration::ZERO }
        };
        make(&map, &MemoryDisc::new(), Work { stop: &|| false, clock: &clock, bound: Duration::MAX, reel: &mut |_, _| {} })
    };
    assert_eq!(run(u64::MAX).unwrap().pages().len(), 2);
    let all = asked.get();
    let late = run(all - 1).unwrap();
    assert_eq!(late.state(), &MenuPagesState::Partial(MenuPagesPartial::DrawingDeadline));
    assert_eq!(late.pages().len(), 1);
    assert!(late.pages()[0].buttons.iter().all(|item| item.page != Some(1)));
    late.frame(MenuPagesSource::FinishedRead, [7; 32]).unwrap();
    assert_eq!(run(1).err(), Some(Ended::Fault(MenuPagesFault::LimitReached.into())));
}

/// The same files are the same menu in whatever order and letter case they
/// come.
#[test]
fn a_menus_hash_is_that_of_its_files() {
    let hash = |files: &[(&str, &[u8])]| DiscFiles::of(files.iter().map(|(path, bytes)| ((*path).to_owned(), bytes.to_vec()))).menu_hash();
    let one = hash(&[("BDMV/index.bdmv", b"index"), ("BDMV/JAR/00000.jar", b"program")]);
    assert_eq!(hash(&[("bdmv/jar/00000.JAR", b"program"), ("BDMV/INDEX.BDMV", b"index")]), one);
    assert_ne!(hash(&[("BDMV/index.bdmv", b"index"), ("BDMV/JAR/00000.jar", b"another")]), one);
}

/// A page with nothing behind it is seen through in both kinds, and the same
/// picture is another file in each.
#[test]
fn a_picture_keeps_what_is_transparent() {
    let mut rgba = vec![0; 64 * 48 * 4];
    for (n, pixel) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        if n % 64 >= 32 {
            *pixel = [200, 30, 30, if n < 64 * 24 { 255 } else { 100 }];
        }
    }
    let picture = Picture { width: 64, height: 48, rgba };
    let mut encoded = Encoded::default();
    let kinds = [PictureKind::Still, PictureKind::Button];
    let numbers = kinds.map(|kind| encoded.keep(&picture, kind).unwrap().unwrap());
    assert_eq!(numbers, [0, 1]);
    assert_eq!(kinds.map(|kind| encoded.keep(&picture, kind).unwrap().unwrap()), numbers);
    for file in &encoded.pictures {
        let back = webp_turbo::decode(file, 64 * 48).unwrap().pixels;
        let alpha = |rgba: &[u8]| rgba.as_chunks::<4>().0.iter().map(|pixel| pixel[3]).collect::<Vec<_>>();
        assert_eq!(alpha(&back), alpha(&picture.rgba));
    }
}
