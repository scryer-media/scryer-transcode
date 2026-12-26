use std::cell::Cell;

use mediaprobe::{DiscMenuStatus, MenuBackground, MenuButton, MenuColours, MenuHighlight, MenuImage, MenuProgramChain, MenuSubpicture};
use scryer_transcode_link::menu_pages::{
    self, DependsOn, DrawnTargetKind, MenuPagesPartial, MenuPagesSource, MenuPagesState, PageAspect, PageBackground, ReadingResult, WideFit,
};

use super::*;
use crate::dvd_walk::{Aspect, Doubt, Fit};

const BLUE: [u8; 4] = [10, 20, 200, 255];
const WHITE: [u8; 4] = [255, 255, 255, 255];
const BLACK: [u8; 4] = [0, 0, 0, 255];
const RED: [u8; 4] = [254, 0, 0, 255];

/// Frames of one colour, and what was asked for.
struct Frames {
    colour: Result<[u8; 4], FrameFault>,
    smaller: bool,
    asked: Vec<(String, u32)>,
}

impl Frames {
    fn of(colour: Result<[u8; 4], FrameFault>) -> Self {
        Self { colour, smaller: false, asked: Vec::new() }
    }
}

impl FrameSource for Frames {
    fn frame(&mut self, ask: &FrameAsk<'_>) -> Result<Picture, FrameFault> {
        self.asked.push((ask.clip.to_owned(), ask.time_ms));
        let width = ask.width - u16::from(self.smaller);
        self.colour.map(|colour| Picture { width, height: ask.height, rgba: colour.repeat(usize::from(width) * usize::from(ask.height)) })
    }
}

struct Made {
    pages: DiscPages,
    pictures: Vec<Picture>,
    read: Vec<(usize, bool)>,
}

fn run(menu: &DiscMenu, frames: &mut Frames) -> Made {
    let (mut pictures, mut read) = (Plain::default(), Vec::new());
    let work = Work {
        stop: &|| false,
        clock: &|| Duration::ZERO,
        bound: Duration::MAX,
        language: &|playlist| (playlist == 9).then(|| "fre".to_owned()),
        frames,
        pictures: &mut pictures,
        read: &mut |number, _, of_title| read.push((number, of_title)),
    };
    let pages = make(menu, work).unwrap();
    Made { pages, pictures: pictures.0.into_iter().map(|(_, picture)| picture).collect(), read }
}

/// 1 white, 2 half-opaque black, 3 opaque black; the rest transparent.
fn palette() -> Vec<u8> {
    let mut palette = vec![0; crate::PALETTE_BYTES];
    palette[4..16].copy_from_slice(&[235, 128, 128, 255, 16, 128, 128, 128, 16, 128, 128, 255]);
    palette
}

fn image(width: u16, height: u16, pixels: &[u8]) -> MenuImage {
    MenuImage { width, height, palette: palette(), pixels: pixels.to_vec() }
}

/// An image with something in it that could be words.
fn lettering(first: u8) -> MenuImage {
    image(4, 2, &[first, 0, 3, 1, 3, 1, 0, 3])
}

fn button(id: u16, x: u16, y: u16, normal: Option<MenuImage>, selected: Option<MenuImage>) -> MenuButton {
    let (width, height) = normal.as_ref().map_or((0, 0), |image| (image.width, image.height));
    MenuButton { id, rect: MenuRect { x, y, width, height }, image: normal, selected_image: selected, ..Default::default() }
}

fn leading(kind: MenuTargetKind, number: u32) -> MenuTarget {
    MenuTarget { kind, number: Some(number), ..Default::default() }
}

fn page(id: u8, buttons: Vec<MenuButton>) -> MenuPage {
    let background = MenuBackground { clip: "BDMV/STREAM/00002.m2ts".into(), time: 0.0, frame: 1.5 };
    MenuPage { id, width: 40, height: 20, background, buttons, ..Default::default() }
}

fn menu(pages: Vec<MenuPage>) -> DiscMenu {
    DiscMenu { status: DiscMenuStatus::Available, pages }
}

fn pixel(picture: &Picture, x: usize, y: usize) -> [u8; 4] {
    picture.rgba[4 * (y * usize::from(picture.width) + x)..][..4].try_into().unwrap()
}

#[test]
fn a_still_is_the_frame_with_every_button_not_chosen_over_it() {
    let one = button(1, 2, 3, Some(lettering(2)), Some(lettering(1)));
    let two = button(2, 20, 3, Some(lettering(1)), Some(lettering(3)));
    let mut frames = Frames::of(Ok(BLUE));
    let Made { pages, pictures, .. } = run(&menu(vec![page(1, vec![one, two])]), &mut frames);
    assert_eq!(frames.asked, [("BDMV/STREAM/00002.m2ts".to_owned(), 1500)]);
    let page = &pages.pages[0];
    assert_eq!(page.frame, StillFrame::Shown);
    let still = &pictures[page.still.unwrap()];
    assert_eq!((still.width, still.height), (40, 20));
    assert!(still.rgba.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 255));
    assert_eq!(pixel(still, 0, 0), BLUE);
    assert_eq!(pixel(still, 2, 3), [5, 10, 100, 255], "half black over the frame");
    assert_eq!(pixel(still, 3, 3), BLUE, "through what is transparent");
    assert_eq!(pixel(still, 20, 3), WHITE);
    assert!(pages.missing.is_nothing());
    assert_eq!(pages.state(), MenuPagesState::Complete);
}

#[test]
fn a_chosen_picture_shows_its_own_button_chosen_and_the_others_not() {
    // The second lies over the first's right half.
    let one = button(1, 2, 3, Some(lettering(1)), Some(lettering(3)));
    let two = button(2, 4, 3, Some(lettering(1)), Some(lettering(3)));
    let Made { pages, pictures, .. } = run(&menu(vec![page(1, vec![one, two])]), &mut Frames::of(Ok(BLUE)));
    let page = &pages.pages[0];
    let [normal, chosen] = [page.buttons[0].normal, page.buttons[0].chosen].map(|number| &pictures[number.unwrap()]);
    assert_eq!((pixel(normal, 0, 0), pixel(chosen, 0, 0)), (WHITE, BLACK));
    // Not chosen, it is what the still shows there: the second one on top.
    let still = &pictures[page.still.unwrap()];
    for (x, y) in [(0, 0), (1, 0), (2, 0), (3, 1)] {
        assert_eq!(pixel(normal, x, y), pixel(still, x + 2, y + 3));
    }
    assert_eq!(pixel(normal, 2, 0), WHITE, "the second's");
    assert_eq!(pixel(chosen, 2, 0), BLACK, "its own, on top");
    let second = &pictures[page.buttons[1].chosen.unwrap()];
    assert_eq!(pixel(second, 0, 0), BLACK);
}

#[test]
fn a_button_with_no_normal_graphics_has_the_place_of_its_selected_ones() {
    let Made { pages, pictures, .. } = run(&menu(vec![page(1, vec![button(1, 37, 3, None, Some(lettering(1)))])]), &mut Frames::of(Ok(BLUE)));
    let button = &pages.pages[0].buttons[0];
    assert_eq!(button.area, Some(MenuRect { x: 37, y: 3, width: 3, height: 2 }), "cut at the page's edge");
    assert_eq!(pixel(&pictures[button.normal.unwrap()], 0, 0), BLUE);
    assert_eq!(pixel(&pictures[button.chosen.unwrap()], 0, 0), WHITE);
}

#[test]
fn a_page_with_no_frame_is_its_graphics_on_nothing() {
    let buttons = || vec![button(1, 2, 3, Some(lettering(1)), None)];
    let bare = MenuPage { background: MenuBackground::default(), ..page(1, buttons()) };
    let over_title = MenuPage { pop_up: true, ..page(2, buttons()) };
    let mut frames = Frames::of(Ok(BLUE));
    let Made { pages, pictures, .. } = run(&menu(vec![bare, over_title]), &mut frames);
    assert!(frames.asked.is_empty());
    assert_eq!(pages.pages.iter().map(|page| page.frame).collect::<Vec<_>>(), [StillFrame::NoClip, StillFrame::OverTitle]);
    assert!(pages.missing.is_nothing(), "nothing the disc has is not shown");
    assert_eq!(pages.pages[0].still, pages.pages[1].still, "one picture for both");
    let still = &pictures[pages.pages[0].still.unwrap()];
    assert_eq!((pixel(still, 0, 0), pixel(still, 2, 3)), ([0; 4], WHITE));
}

#[test]
fn a_frame_that_cannot_be_had_leaves_the_page_and_says_so() {
    let menu = menu(vec![page(1, vec![button(1, 2, 3, Some(lettering(1)), None)])]);
    let mut smaller = Frames { smaller: true, ..Frames::of(Ok(BLUE)) };
    for (frames, fault) in [(&mut Frames::of(Err(FrameFault::TimedOut)), FrameFault::TimedOut), (&mut smaller, FrameFault::WrongSize)] {
        let Made { pages, pictures, .. } = run(&menu, frames);
        let page = &pages.pages[0];
        assert_eq!((page.frame, pages.missing.frames), (StillFrame::Failed(fault), 1));
        assert_eq!(pixel(&pictures[page.still.unwrap()], 0, 0), [0; 4]);
        assert!(page.buttons[0].normal.is_some());
        assert_eq!(pages.state(), MenuPagesState::Partial(MenuPagesPartial::BackgroundMissing));
        assert_eq!(pages.facts(MenuPagesSource::FinishedRead, [0; 32]).pages[0].background, PageBackground::Missing);
    }
}

#[test]
fn pages_over_one_frame_ask_for_it_once() {
    let mut frames = Frames::of(Ok(BLUE));
    let mut later = page(3, vec![]);
    later.background.frame = 700.0;
    run(&menu(vec![page(1, vec![]), page(2, vec![]), later]), &mut frames);
    assert_eq!(frames.asked.len(), 1, "and never for one too far in");
}

/// 16 colours of Y, Cr and Cb: 1 white, 2 black, 3 grey, 5 red.
fn dvd_palette() -> Vec<u8> {
    let mut palette = [16, 128, 128].repeat(16);
    for (at, colour) in [(1, [235, 128, 128]), (3, [126, 128, 128]), (5, [81, 240, 90])] {
        palette[3 * at..][..3].copy_from_slice(&colour);
    }
    palette
}

/// A unit drawing 4x2 at (2, 1): the top line 1, 1, 2, 2 and the bottom one
/// all 3, opaque.
fn unit() -> Vec<u8> {
    let mut data = vec![0, 0, 0, 0, 0x9a, 0x00, 0x03, 0, 0, 0, 7];
    data.extend([0x03, 0x32, 0x10, 0x04, 0xff, 0xf0, 0x05, 0x00, 0x20, 0x05, 0x00, 0x10, 0x02, 0x06, 0, 4, 0, 5, 0xff]);
    data[1] = data.len() as u8;
    data[3] = 7;
    data
}

#[test]
fn a_dvd_button_is_chosen_in_its_highlight_colours() {
    let highlight = MenuHighlight { selected: MenuColours { colours: [0, 5, 5, 5], contrasts: [0, 15, 15, 15] }, activated: MenuColours::default() };
    let rect = |x| MenuRect { x, y: 1, width: 2, height: 2 };
    let lit = MenuButton { id: 1, rect: rect(2), highlight: Some(highlight), ..Default::default() };
    let plain = MenuButton { id: 2, rect: rect(4), ..Default::default() };
    let page = MenuPage {
        id: 7,
        width: 720,
        height: 480,
        background: MenuBackground { clip: "VIDEO_TS/VTS_01_0.VOB#0-9".into(), time: 0.0, frame: 0.0 },
        buttons: vec![lit, plain],
        subpicture: Some(MenuSubpicture { data: unit(), palette: dvd_palette() }),
        program_chain: Some(MenuProgramChain { title_set: 1, number: 2, language: Some("de".into()) }),
        ..Default::default()
    };
    let Made { pages, pictures, .. } = run(&menu(vec![page]), &mut Frames::of(Ok(BLUE)));
    let page = &pages.pages[0];
    assert_eq!((pages.kind, page.chain, page.language.as_deref()), (DiscMenuKind::Dvd, Some(Chain { title_set: 1, number: 2 }), Some("de")));
    let still = &pictures[page.still.unwrap()];
    assert_eq!([(0, 0), (2, 1), (4, 1), (2, 2)].map(|(x, y)| pixel(still, x, y)), [BLUE, WHITE, BLACK, [128, 128, 128, 255]]);
    let [lit, plain] = &page.buttons[..] else { panic!("two buttons") };
    assert_eq!(pixel(&pictures[lit.normal.unwrap()], 0, 0), WHITE);
    assert_eq!(pixel(&pictures[lit.chosen.unwrap()], 0, 0), RED);
    assert_eq!(plain.chosen, plain.normal, "no highlight, no other picture");
}

#[test]
fn what_the_disc_says_is_carried_unresolved() {
    let targets = vec![
        MenuTarget {
            audio: Some(2),
            subtitle: Some(3),
            title: Some(4),
            sequence: Some(1),
            mark: Some(5),
            computed: true,
            ..leading(MenuTargetKind::Playlist, 801)
        },
        leading(MenuTargetKind::Title, 0xffff),
    ];
    let first = MenuButton { auto_action: true, targets: targets.clone(), ..button(12, 0, 0, None, None) };
    let second = MenuButton { auto_action: true, targets: vec![leading(MenuTargetKind::Page, 9)], ..button(13, 0, 0, None, None) };
    let from = MenuPage { playlist: Some(9), titles: vec![1, 2], ..page(4, vec![first, second.clone()]) };
    let to = page(9, vec![MenuButton { auto_action: false, ..second.clone() }, second]);
    let Made { pages, .. } = run(&menu(vec![from, to]), &mut Frames::of(Ok(BLUE)));
    let page = &pages.pages[0];
    assert_eq!((page.id, page.playlist, &page.titles[..], page.passes_on), (4, Some(9), &[1, 2][..], true));
    assert_eq!(page.language.as_deref(), Some("fre"));
    assert_eq!((page.buttons[0].id, &page.buttons[0].targets), (12, &targets));
    assert!(!pages.pages[1].passes_on, "one of its buttons waits for a choice");
    let facts = pages.facts(MenuPagesSource::FetchedAhead, [0; 32]);
    let sent = &facts.pages[0];
    assert_eq!((sent.language, facts.language), (menu_pages::DiscLanguage::new("fr"), menu_pages::DiscLanguage::new("fr")));
    let target = &sent.buttons[0].targets[0];
    assert_eq!((target.kind, target.number, target.audio, target.mark, target.computed), (DrawnTargetKind::Playlist, Some(801), Some(2), Some(5), true));
    assert_eq!((sent.buttons[0].page, sent.buttons[1].page), (None, Some(1)));
}

#[test]
fn words_are_looked_for_on_a_button_that_has_some_and_else_beside_it() {
    let title = |button: MenuButton| MenuButton { targets: vec![leading(MenuTargetKind::Playlist, 1)], ..button };
    let marker = image(4, 2, &[3; 8]);
    let worded = title(button(1, 0, 0, Some(lettering(1)), None));
    let wordless = title(button(2, 2, 10, Some(marker.clone()), None));
    let settings = button(3, 0, 16, Some(lettering(2)), None);
    let first = page(1, vec![worded, wordless.clone(), settings]);
    let unframed = MenuPage { background: MenuBackground::default(), ..page(2, vec![wordless]) };
    let Made { mut pages, read, .. } = run(&menu(vec![first, unframed]), &mut Frames::of(Ok(BLUE)));
    let buttons = &pages.pages[0].buttons;
    let places = |button: &DiscButton| button.readings.iter().map(|reading| reading.place).collect::<Vec<_>>();
    assert_eq!(places(&buttons[0]), [WordsPlace::Picture]);
    assert!(places(&buttons[1]).starts_with(&[WordsPlace::OnButton]) && places(&buttons[1]).contains(&WordsPlace::Right));
    assert!(places(&pages.pages[1].buttons[0]).is_empty(), "there is no frame to have them");
    let [picture, other] = [0, 2].map(|at: usize| buttons[at].normal.unwrap());
    assert_eq!(read, [(picture, true), (other, false)], "every button, whatever it leads to");
    let areas = pages.areas_to_read(0);
    assert_eq!((areas.own.len(), areas.around.len()), (1, buttons[1].readings.len() - 1));

    pages.read_picture(picture, &PictureText::Read { text: "Episode One".into() });
    pages.read_picture(other, &PictureText::Read { text: "Settings".into() });
    // Artwork beside a button is dropped; on the button it is what was read.
    let noise = PictureText::Read { text: "as = at. > Sa".into() };
    pages.read_area(0, areas.own[0], &noise);
    pages.read_area(0, areas.around[0], &noise);
    let sent = pages.facts(MenuPagesSource::FinishedRead, [0; 32]);
    let results = |at: usize| sent.pages[0].buttons[at].readings.iter().map(|reading| reading.result.clone()).collect::<Vec<_>>();
    assert_eq!(results(0), [ReadingResult::Read { text: "Episode One".into() }]);
    assert_eq!(results(1)[..2], [ReadingResult::Read { text: "as = at. > Sa".into() }, ReadingResult::Nothing]);
    assert!(results(1)[2..].iter().all(|result| *result == ReadingResult::NotAttempted));
    assert_eq!(results(2), [ReadingResult::Read { text: "Settings".into() }]);
}

/// Video that is one colour with a bar on it until `shows_ms`, then half
/// drawn for a second, and that ends at `ends_ms`.
struct Fading {
    shows_ms: u32,
    ends_ms: u32,
    asked: Vec<u32>,
}

impl FrameSource for Fading {
    fn frame(&mut self, ask: &FrameAsk<'_>) -> Result<Picture, FrameFault> {
        self.asked.push(ask.time_ms);
        if ask.time_ms >= self.ends_ms {
            return Err(FrameFault::NotDecoded);
        }
        let shown = match ask.time_ms.checked_sub(self.shows_ms) {
            None => 255,
            Some(..1000) => 200,
            Some(_) => 0,
        };
        let (width, height) = (usize::from(ask.width), usize::from(ask.height));
        // The lowest tenth is the bar, and the left half the artwork.
        let pixel = |at: usize| {
            if at / width * 10 >= height * 9 {
                BLUE
            } else if at % width * 2 < width {
                [shown, shown, shown, 0]
            } else {
                WHITE
            }
        };
        Ok(Picture { width: ask.width, height: ask.height, rgba: (0..width * height).flat_map(pixel).collect() })
    }
}

#[test]
fn a_dvd_page_is_drawn_over_the_frame_its_artwork_is_in() {
    let dvd = |id| MenuPage { program_chain: Some(MenuProgramChain { title_set: 1, number: id, language: None }), ..page(id as u8, vec![]) };
    let drawn = |pages, shows_ms, ends_ms| {
        let (mut frames, mut pictures) = (Fading { shows_ms, ends_ms, asked: vec![] }, Plain::default());
        let work = Work {
            stop: &|| false,
            clock: &|| Duration::ZERO,
            bound: Duration::MAX,
            language: &|_| None,
            frames: &mut frames,
            pictures: &mut pictures,
            read: &mut |_, _, _| {},
        };
        let pages = make(&menu(pages), work).unwrap();
        let first = pages.pages[0].clone();
        assert_eq!((first.frame, pages.missing.frames), (StillFrame::Shown, 0));
        (frames.asked, first.clip.unwrap().1, pixel(&pictures.0[first.still.unwrap()].1, 0, 0))
    };
    // The page's own time is 1.5 s.
    assert_eq!(drawn(vec![dvd(1)], 0, u32::MAX), (vec![1500], 1500, BLACK));
    // Two pages over one frame look for it once. The first with something in
    // it is halfway there, and the one after it is taken.
    assert_eq!(drawn(vec![dvd(1), dvd(2)], 5000, u32::MAX), (vec![1500, 2500, 3500, 5500, 9500], 9500, BLACK));
    // It ends before that one.
    assert_eq!(drawn(vec![dvd(1)], 5000, 9000), (vec![1500, 2500, 3500, 5500, 9500], 5500, [200, 200, 200, 255]));
    // One that never shows more is as the disc has it.
    assert_eq!(drawn(vec![dvd(1)], u32::MAX, 3000), (vec![1500, 2500, 3500], 1500, WHITE));
    // A Blu-ray's is taken where the disc reader says.
    assert_eq!(drawn(vec![page(1, vec![])], 5000, u32::MAX), (vec![1500], 1500, WHITE));
}

#[test]
fn later_frames_are_looked_at_up_to_the_bound() {
    let dvd = |at: u16| {
        let mut page = page(at as u8, vec![]);
        (page.background.frame, page.program_chain) = (f64::from(at), Some(MenuProgramChain { title_set: 1, number: at + 1, language: None }));
        page
    };
    let mut frames = Frames::of(Ok(BLUE));
    run(&menu((0..40).map(dvd).collect()), &mut frames);
    assert_eq!(frames.asked.len(), 40 + MAX_LATER_FRAMES);
}

#[test]
fn what_running_a_button_came_to_is_sent_with_it() {
    let title = |number| MenuTarget { number: Some(number), ..leading(MenuTargetKind::Title, number) };
    let open = MenuTarget { computed: true, ..title(1) };
    let button = |id, target| MenuButton { id, targets: vec![target], ..Default::default() };
    let buttons =
        vec![button(1, MenuTarget { number: None, audio: Some(1), ..open }), button(2, open), button(3, title(2)), button(4, open), button(5, title(5))];
    let mut menu = menu(vec![page(3, buttons)]);
    let outcomes = [Outcome::Reached(title(4)), Outcome::Unsure(Doubt::Resume), Outcome::Unsure(Doubt::Limit), Outcome::Unsure(Doubt::Limit)];
    let shape = Shape { aspect: Aspect::Wide, fit: Some(Fit::PanScan) };
    let walked = Walked { buttons: (1..).zip(outcomes).map(|(id, outcome)| ((3, id), outcome)).collect(), shapes: [(3, shape)].into(), ..Walked::default() };
    walked.amend(&mut menu);
    let Made { mut pages, .. } = run(&menu, &mut Frames::of(Ok(BLUE)));
    pages.walked(&walked);
    let sent = &pages.facts(MenuPagesSource::FinishedRead, [0; 32]).pages[0];
    assert_eq!((sent.aspect, sent.wide_fit), (Some(PageAspect::Wide), Some(WideFit::PanScan)));
    let said = |at: usize| {
        let button = &sent.buttons[at];
        (button.targets[0].number, button.targets[0].computed, button.targets[0].by_running, button.depends_on)
    };
    assert_eq!(said(0), (Some(4), false, true, None));
    assert_eq!(sent.buttons[0].targets[0].audio, Some(1), "which streams it chooses is the reader's to say");
    assert_eq!(said(1), (Some(1), true, false, Some(DependsOn::Resume)));
    assert_eq!(said(2), (Some(2), false, false, None), "named outright, it needs no walk");
    assert_eq!(said(3), (Some(1), true, false, Some(DependsOn::Limit)));
    assert_eq!(said(4), (Some(5), false, false, None), "it never came up");
}

#[test]
fn malformed_graphics_leave_the_frame_and_the_facts() {
    let broken = MenuImage { pixels: vec![1], ..lettering(1) };
    let button = MenuButton { targets: vec![leading(MenuTargetKind::Title, 3)], ..button(1, 2, 3, Some(broken), None) };
    let Made { pages, pictures, .. } = run(&menu(vec![page(1, vec![button])]), &mut Frames::of(Ok(BLUE)));
    let page = &pages.pages[0];
    assert_eq!(pixel(&pictures[page.still.unwrap()], 2, 3), BLUE);
    assert_eq!((page.buttons[0].normal, page.buttons[0].targets.len(), pages.missing.graphics), (None, 1, 1));
    assert_eq!(pages.state(), MenuPagesState::Partial(MenuPagesPartial::PicturesMissing));
}

#[test]
fn what_is_past_a_bound_is_left_out_and_counted() {
    let many = MenuButton { targets: vec![leading(MenuTargetKind::Playlist, 1); MAX_TARGETS + 1], ..Default::default() };
    let mut listed = vec![page(1, vec![many; MAX_PAGE_BUTTONS + 2])];
    listed.extend((0..MAX_PAGES + 2).map(|_| page(2, vec![])));
    listed.insert(1, MenuPage { width: IMAGE_SIDE_LIMIT + 1, ..page(3, vec![]) });
    let Made { pages, .. } = run(&menu(listed), &mut Frames::of(Err(FrameFault::ClipMissing)));
    assert_eq!((pages.pages.len(), pages.pages[0].buttons.len()), (MAX_PAGES, MAX_PAGE_BUTTONS));
    let missing = pages.missing;
    assert_eq!((missing.pages, missing.sizeless_pages, missing.buttons, missing.targets), (3, 1, 2, MAX_PAGE_BUTTONS));
    assert!(pages.pages[0].buttons.iter().all(|button| button.targets.is_empty()), "never a part of them");
    assert_eq!(pages.state(), MenuPagesState::Partial(MenuPagesPartial::PageLimit));
}

#[test]
fn a_stop_ends_it_and_a_late_one_keeps_what_the_disc_says() {
    let menu = menu(vec![page(1, vec![button(1, 0, 0, Some(lettering(1)), None); 3]), page(2, vec![button(2, 0, 0, Some(lettering(1)), None)])]);
    let work = |stop, clock| {
        let (mut frames, mut pictures) = (Frames::of(Ok(BLUE)), Plain::default());
        make(&menu, Work { stop, clock, bound: DRAWING_BOUND, language: &|_| None, frames: &mut frames, pictures: &mut pictures, read: &mut |_, _, _| {} })
    };
    let asked = Cell::new(0);
    let stop = || {
        asked.set(asked.get() + 1);
        asked.get() == 3
    };
    assert_eq!(work(&stop, &|| Duration::ZERO), Err(Stopped));
    assert_eq!(asked.get(), 3);

    // The clock is looked at when it starts, then at each page and button:
    // it is up at the second page.
    let looks = Cell::new(0);
    let clock = || {
        looks.set(looks.get() + 1);
        if looks.get() > 5 { DRAWING_BOUND } else { Duration::ZERO }
    };
    let pages = work(&|| false, &clock).unwrap();
    assert_eq!(pages.missing.cut, Some(Cut::Late));
    assert!(pages.pages[0].still.is_some());
    let second = &pages.pages[1];
    assert_eq!((second.still, second.frame, second.buttons.len(), second.buttons[0].normal), (None, StillFrame::NotDrawn, 1, None));
    assert_eq!(pages.state(), MenuPagesState::Partial(MenuPagesPartial::DrawingDeadline));
}

/// Has no room after the first picture.
struct Full(usize);

impl PictureSink for Full {
    fn keep(&mut self, _: PictureKind, _: &Picture, room: u64) -> Result<u64, PictureFault> {
        assert!(self.0 == 0 || room < MAX_PICTURES_BYTES);
        self.0 += 1;
        if self.0 > 1 { Err(PictureFault::NoRoom) } else { Ok(MAX_PICTURES_BYTES - 1) }
    }
}

#[test]
fn pictures_past_their_room_end_the_drawing() {
    let menu = menu(vec![page(1, vec![button(1, 0, 0, Some(lettering(1)), None)]), page(2, vec![])]);
    let (mut frames, mut full) = (Frames::of(Ok(BLUE)), Full(0));
    let work = Work {
        stop: &|| false,
        clock: &|| Duration::ZERO,
        bound: Duration::MAX,
        language: &|_| None,
        frames: &mut frames,
        pictures: &mut full,
        read: &mut |_, _, _| {},
    };
    let pages = make(&menu, work).unwrap();
    assert_eq!((pages.missing.cut, full.0, pages.pages.len()), (Some(Cut::PictureBytes), 2, 2));
}

#[test]
fn the_pages_go_in_the_frame_a_worker_sends() {
    let shown = MenuButton { targets: vec![leading(MenuTargetKind::Playlist, 1)], ..button(1, 2, 3, Some(lettering(1)), Some(lettering(3))) };
    let menu = menu(vec![page(1, vec![shown.clone()]), page(2, vec![shown])]);
    let (mut frames, mut pictures) = (Frames::of(Ok(BLUE)), Encoded::default());
    let work = Work {
        stop: &|| false,
        clock: &|| Duration::ZERO,
        bound: Duration::MAX,
        language: &|_| None,
        frames: &mut frames,
        pictures: &mut pictures,
        read: &mut |_, _, _| {},
    };
    let pages = make(&menu, work).unwrap();
    assert_eq!(pictures.0.len(), 3, "equal pages share a still and both button pictures");
    let hash = |menu: &DiscMenu| menu_hash(menu, |menu, into| Ok(serde_json::to_writer(into, menu)?)).unwrap();
    let frame = pages.frame(&pictures, MenuPagesSource::ReadInProgress, hash(&menu)).unwrap();
    let sent = menu_pages::decode(&frame).unwrap();
    assert_eq!(sent.facts, pages.facts(MenuPagesSource::ReadInProgress, hash(&menu)));
    assert_eq!(sent.facts.pages[0].background, PageBackground::Included);
    let mut other = menu.clone();
    other.pages[1].buttons[0].targets[0].number = Some(2);
    assert_ne!(hash(&menu), hash(&other));
}

#[test]
fn a_clip_is_a_file_or_sectors_of_a_dvds() {
    let clip = Clip::of("VIDEO_TS/VTS_01_0.VOB#3-4").unwrap();
    assert_eq!((clip.file, clip.at, clip.length), ("VIDEO_TS/VTS_01_0.VOB", 3 * 2048, Some(2 * 2048)));
    assert_eq!(clip.source().format, scryer_transcode_command::SourceFormat::Mpeg);
    let whole = Clip::of("BDMV/STREAM/00002.m2ts").unwrap();
    assert_eq!((whole.at, whole.length, whole.source().format), (0, None, scryer_transcode_command::SourceFormat::Mpegts));
    for name in ["", "../00002.m2ts", "BDMV/index.bdmv", "VIDEO_TS/VTS_01_0.VOB#4-3", "VIDEO_TS/VTS_01_0.VOB#x", "VIDEO_TS/VTS_01_0.VOB#0-4294967296"] {
        assert_eq!(Clip::of(name), None, "{name}");
    }
}

#[test]
fn languages_are_looked_up_by_two_letters_or_three() {
    assert_eq!(["ger", "DEU", "de", "xxx", "", "d1"].map(two_letter), [Some("de".into()), Some("de".into()), Some("de".into()), None, None, None]);
}
