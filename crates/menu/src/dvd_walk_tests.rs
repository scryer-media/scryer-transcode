use super::*;
use mediaprobe::{MenuButton, MenuPage, MenuProgramChain};
use std::io;

/// Seconds a picture stands, the command after it, its first and last sector.
type CellOf = (u8, u8, u32, u32);

/// A program chain, each of its cells a program.
#[derive(Default, Clone)]
struct Pgc {
    entry: u8,
    /// Hours, minutes and seconds, in decimal digits.
    time: [u8; 3],
    cells: Vec<CellOf>,
    pre: Vec<Command>,
    post: Vec<Command>,
}

impl Pgc {
    fn bytes(&self) -> Vec<u8> {
        let mut bytes = vec![0; 0xec];
        (bytes[2], bytes[3]) = (self.cells.len() as u8, self.cells.len() as u8);
        bytes[4..7].copy_from_slice(&self.time);
        let point = |bytes: &mut Vec<u8>, at: usize| {
            let here = (bytes.len() as u16).to_be_bytes();
            bytes[at..at + 2].copy_from_slice(&here);
        };
        point(&mut bytes, 0xe4);
        [self.pre.len() as u16, self.post.len() as u16, 0, 0].iter().for_each(|count| bytes.extend(count.to_be_bytes()));
        self.pre.iter().chain(&self.post).for_each(|command| bytes.extend(command));
        if !self.cells.is_empty() {
            point(&mut bytes, 0xe6);
            bytes.extend(1..=self.cells.len() as u8);
            point(&mut bytes, 0xe8);
            for (still, command, first, last) in &self.cells {
                let mut cell = [0; 24];
                (cell[2], cell[3]) = (*still, *command);
                cell[8..12].copy_from_slice(&first.to_be_bytes());
                cell[20..].copy_from_slice(&last.to_be_bytes());
                bytes.extend(cell);
            }
        }
        bytes
    }
}

/// A chain of commands alone.
fn commands(pre: &[Command]) -> Pgc {
    Pgc { pre: pre.to_vec(), ..Pgc::default() }
}

/// A menu page that stands still, its buttons in the sector `at`.
fn still(at: u32, pre: &[Command]) -> Pgc {
    Pgc { cells: vec![(255, 0, at, at)], ..commands(pre) }
}

/// A title of 50 minutes.
fn title(cells: usize) -> Pgc {
    Pgc { time: [0, 0x50, 0], cells: (0..cells as u32).map(|at| (0, 0, at, at)).collect(), ..Pgc::default() }
}

fn chains(list: &[Pgc]) -> Vec<u8> {
    let mut head = [(list.len() as u16).to_be_bytes().to_vec(), vec![0; 6]].concat();
    let mut body = Vec::new();
    for chain in list {
        head.extend([chain.entry, 0, 0, 0]);
        head.extend(((8 + list.len() * 8 + body.len()) as u32).to_be_bytes());
        body.extend(chain.bytes());
    }
    [head, body].concat()
}

/// The same chains as the menus of the disc's one language.
fn menus(list: &[Pgc]) -> Vec<u8> {
    [&[0, 1, 0, 0, 0, 0, 0, 0, b'e', b'n', 0, 0x80, 0, 0, 0, 16][..], &chains(list)].concat()
}

/// The titles of the disc: the set and the number in it of each.
fn titles(list: &[(u8, u8)]) -> Vec<u8> {
    let head = [(list.len() as u16).to_be_bytes().to_vec(), vec![0; 6]].concat();
    [head, list.iter().flat_map(|(set, title)| [0, 1, 0, 1, 0, 0, *set, *title, 0, 0, 0, 0]).collect()].concat()
}

/// The chapters of a set's titles, by chain and program.
fn chapters(list: &[&[(u16, u16)]]) -> Vec<u8> {
    let mut head = [(list.len() as u16).to_be_bytes().to_vec(), vec![0; 6]].concat();
    let mut body: Vec<u8> = Vec::new();
    for parts in list {
        head.extend(((8 + list.len() * 4 + body.len()) as u32).to_be_bytes());
        parts.iter().for_each(|(chain, program)| body.extend([chain.to_be_bytes(), program.to_be_bytes()].concat()));
    }
    let end = (head.len() + body.len() - 1) as u32;
    head[4..8].copy_from_slice(&end.to_be_bytes());
    [head, body].concat()
}

fn information(signature: &[u8; 12], attributes: u8, first_play: Option<&Pgc>, tables: &[(usize, Vec<u8>)]) -> Vec<u8> {
    let mut bytes = vec![0; 2048];
    bytes[..12].copy_from_slice(signature);
    bytes[0x100] = attributes;
    if let Some(chain) = first_play.map(Pgc::bytes) {
        bytes[0x84..0x88].copy_from_slice(&0x400_u32.to_be_bytes());
        bytes[0x400..0x400 + chain.len()].copy_from_slice(&chain);
    }
    for (pointer, table) in tables {
        let sector = (bytes.len() / 2048) as u32;
        bytes[*pointer..pointer + 4].copy_from_slice(&sector.to_be_bytes());
        bytes.extend(table);
        bytes.resize(bytes.len().next_multiple_of(2048), 0);
    }
    bytes
}

/// A sector of menu video, with buttons of these commands or none.
fn sector(buttons: &[Command]) -> Vec<u8> {
    let mut packet = vec![0; 980];
    let control = &mut packet[1..];
    (control[0x61], control[0x6e], control[0x71]) = (u8::from(!buttons.is_empty()), 0x10, buttons.len() as u8);
    for (at, command) in buttons.iter().enumerate() {
        let slot = 0x8e + at * 18;
        control[slot + 5] = at as u8;
        control[slot + 10..slot + 18].copy_from_slice(command);
    }
    let mut bytes = vec![0, 0, 1, 0xba, 0x44, 0, 4, 0, 4, 1, 1, 0x89, 0xc3, 0xf8, 0, 0, 1, 0xbf];
    bytes.extend((packet.len() as u16).to_be_bytes());
    bytes.extend(packet);
    bytes.resize(2048, 0xff);
    bytes
}

fn go_to(chain: u8) -> Command {
    [0x20, 4, 0, 0, 0, 0, 0, chain]
}

/// Go to `chain` when the general register is `value`.
fn go_if(register: u8, value: u8, chain: u8) -> Command {
    [0x20, 0xa4, 0, register, 0, value, 0, chain]
}

fn set(register: u8, value: [u8; 2]) -> Command {
    [0x71, 0, 0, register, value[0], value[1], 0, 0]
}

fn set_and_go(register: u8, value: [u8; 2], chain: u8) -> Command {
    [0x71, 4, 0, register, value[0], value[1], 0, chain]
}

/// Resume the title that was left.
const RESUME: Command = [0x20, 1, 0, 0, 0, 0, 0, 0x10];
/// To the start of the menus of set 1, or of set 2.
const MENUS_OF: [Command; 2] = [[0x30, 6, 0, 1, 1, 0x83, 0, 0], [0x30, 6, 0, 1, 2, 0x83, 0, 0]];
const VMG: &[u8; 12] = b"DVDVIDEO-VMG";
const VTS: &[u8; 12] = b"DVDVIDEO-VTS";

/// From the menus to the chain `chain` of the video manager.
fn manager(chain: u8) -> Command {
    [0x30, 6, 0, chain, 0, 0xc0, 0, 0]
}

type DiscFiles = BTreeMap<&'static str, Vec<u8>>;

/// The menu as the reader gives it: a page of each chain, with as many
/// buttons, each said to lead to a title it cannot tell.
fn menu_of(pages: &[(u8, u16, u16)]) -> DiscMenu {
    let open = MenuTarget { kind: MenuTargetKind::Title, computed: true, ..MenuTarget::default() };
    let page = |(at, (set, chain, buttons)): (usize, &(u8, u16, u16))| MenuPage {
        id: at as u8,
        program_chain: Some(MenuProgramChain { title_set: *set, number: *chain, language: Some("en".into()) }),
        buttons: (1..=*buttons).map(|id| MenuButton { id, targets: vec![open], ..MenuButton::default() }).collect(),
        ..MenuPage::default()
    };
    DiscMenu { pages: pages.iter().enumerate().map(page).collect(), ..DiscMenu::default() }
}

fn walked(files: &DiscFiles, menu: &DiscMenu) -> Option<Walked> {
    walked_until(files, menu, usize::MAX)
}

/// Stopped once it was asked about so often.
fn walked_until(files: &DiscFiles, menu: &DiscMenu, asks: usize) -> Option<Walked> {
    let asked = std::cell::Cell::new(0_usize);
    walk(
        menu,
        None,
        &mut |path, at, buf| {
            let bytes = files.get(path).ok_or(io::ErrorKind::NotFound)?;
            let rest = bytes.get(at as usize..).unwrap_or_default();
            let count = rest.len().min(buf.len());
            buf[..count].copy_from_slice(&rest[..count]);
            Ok(count)
        },
        &|| asked.replace(asked.get() + 1) >= asks,
    )
}

/// What each button of the page came to.
fn of_page(walked: &Walked, page: u8) -> Vec<Outcome> {
    walked.buttons.range((page, 0)..=(page, u16::MAX)).map(|(_, outcome)| *outcome).collect()
}

fn to_page(page: u32) -> Outcome {
    Outcome::Reached(MenuTarget { kind: MenuTargetKind::Page, number: Some(page), ..MenuTarget::default() })
}

fn to_title(number: u32) -> Outcome {
    Outcome::Reached(MenuTarget { kind: MenuTargetKind::Title, number: Some(number), ..MenuTarget::default() })
}

/// A disc whose menus are in a set of their own. Its buttons put what is
/// wanted into register 14 and go to a chain that resumes the title when it is
/// the one that was left, in register 15, and else has the video manager start
/// it. Before its first menu it plays a title of a second, which calls it.
fn episodes() -> DiscFiles {
    let remember = |page| set(0, [0, page]);
    let menu_chains = [
        Pgc { entry: 0x83, ..commands(&[go_if(0, 2, 3), go_if(0, 3, 4), go_if(0, 10, 5), go_if(0, 11, 6), go_to(2)]) },
        // It loops for as long as it is watched.
        Pgc { time: [0, 1, 0x19], cells: vec![(0, 0, 0, 0)], post: vec![go_to(2)], ..commands(&[remember(1)]) },
        still(1, &[remember(2)]),
        still(2, &[remember(3)]),
        still(3, &[remember(10)]),
        still(4, &[remember(11)]),
        commands(&[RESUME]),
        commands(&[set(WANTED, [0x20, 0]), SAME, NOW_PLAYING, manager(5)]),
        commands(&[[0x51, 0, 0, 0x81, 0, 0, 0, 0], go_to(4)]),
        commands(&[SAME, NOW_PLAYING, manager(5)]),
        // By a random number of two, and by a timer.
        commands(&[[0x78, 0, 0, 12, 0, 2, 0, 0], go_if(12, 1, 3), go_to(4)]),
        commands(&[[0x52, 0, 0, 9, 0, 2, 0, 0], go_if(0x89, 3, 3), go_to(4)]),
    ];
    let video = [
        sector(&[set_and_go(9, [0, 1], 3), go_to(4), go_to(11), go_to(12)]),
        sector(&[set_and_go(WANTED, [1, 0], 5), set_and_go(WANTED, [2, 0], 6), go_to(8), go_to(2)]),
        sector(&[go_to(9), go_to(7), go_to(2)]),
        sector(&[go_to(10), go_to(3), go_to(2)]),
        sector(&[go_to(10), go_to(3), go_to(2)]),
    ];
    episodes_with(&menu_chains, video.concat())
}

/// The registers the episodes are chosen by.
const WANTED: u8 = 14;
const PLAYING: u8 = 15;
/// Resume when the title that is wanted is the one that was left.
const SAME: Command = [0x20, 0x21, 0, WANTED, 0, PLAYING, 0, 0x10];
const NOW_PLAYING: Command = [0x61, 0, 0, PLAYING, 0, WANTED, 0, 0];

/// The titles, and what starts them, with these menus in set 2.
fn episodes_with(menu_chains: &[Pgc], video: Vec<u8>) -> DiscFiles {
    let (wanted, playing) = (WANTED, PLAYING);
    let start = |value: u8, title: u8| [set(10, [value, 0]), [0x30, 0x22, 0, 0, 0, title, playing, 10]];
    let manager_menus = [
        Pgc { entry: 0x82, ..commands(&[go_to(2)]) },
        commands(&[set(playing, [0, 0]), go_to(3)]),
        commands(&[[0x30, 2, 0, 0, 0, 4, 0, 0]]),
        commands(&[MENUS_OF[1]]),
        commands(&[start(0x01, 1), start(0x02, 2), start(0x20, 3)].concat()),
    ];
    let call = [0x30, 8, 0, 4, 1, 0xc0, 0, 0];
    let ending = |chain: Pgc| Pgc { post: vec![call], ..chain };
    let first = Pgc { time: [0, 0, 1], post: vec![set(wanted, [0x20, 0]), NOW_PLAYING, [0x30, 3, 0, 0, 0, 3, 0, 0]], pre: vec![call], ..title(1) };
    let first_set = [
        (0xc8, chapters(&[&[(1, 1), (1, 2)], &[(2, 1)], &[(3, 1)], &[(4, 1)]])),
        (0xcc, chains(&[ending(title(2)), ending(title(1)), ending(title(3)), first])),
        (0xd0, menus(&[Pgc { entry: 0x83, ..commands(&[manager(4)]) }])),
    ];
    let disc = [(0xc4, titles(&[(1, 1), (1, 2), (1, 3), (1, 4)])), (0xc8, menus(&manager_menus))];
    BTreeMap::from([
        ("VIDEO_TS/VIDEO_TS.IFO", information(VMG, 0, Some(&commands(&[manager(2)])), &disc)),
        ("VIDEO_TS/VTS_01_0.IFO", information(VTS, 0, None, &first_set)),
        ("VIDEO_TS/VTS_02_0.IFO", information(VTS, 0x4d, None, &[(0xd0, menus(menu_chains))])),
        ("VIDEO_TS/VTS_02_0.VOB", video),
    ])
}

fn pages_of_episodes() -> DiscMenu {
    menu_of(&[(2, 2, 4), (2, 3, 4), (2, 4, 3), (2, 5, 3), (2, 6, 3)])
}

/// Menus that keep what was chosen: the audio stream in register 1 and the
/// subtitles in register 2, given to the player by a chain every language
/// button goes to, and which button was used last on each page in registers 3
/// to 7, to come back to it. Nothing but the page to return to, in register 0,
/// and the two registers of the episodes ever decides on a way.
fn languages() -> DiscFiles {
    languages_with(|_| {})
}

/// The same with its chains changed.
fn languages_with(change: impl FnOnce(&mut Vec<Pgc>)) -> DiscFiles {
    let (audio, subtitles) = (1, 2);
    let arrive = |page: u8, last: u8| [set(0, [0, page]), [0x46, 0, 0, 0, 0, last, 0, 0]];
    // The button just used into `last`, and on to `chain`.
    let used = |last: u8, chain: u8| [0x61, 4, 0, last, 0, 0x88, 0, chain];
    let streams = [0x41, 0, 0, 0x80 | audio, 0x80 | subtitles, 0, 0, 0];
    // The first audio stream's button, when that is the stream there is.
    let shown = [0x56, 0x20, 0, 0, 4, 0, 0x81, audio];
    let mut menu_chains = vec![
        Pgc { entry: 0x83, ..commands(&[go_if(0, 2, 3), go_if(0, 3, 4), go_if(0, 4, 5), go_if(0, 5, 6), go_to(2)]) },
        still(0, &arrive(1, 3)),
        still(1, &arrive(2, 4)),
        still(2, &[&arrive(3, 5)[..], &[shown]].concat()),
        still(3, &arrive(4, 6)),
        still(4, &arrive(5, 7)),
        commands(&[[0x61, 0, 0, 5, 0, 0x88, 0, 0], streams, go_to(4)]),
        commands(&[streams, SAME, NOW_PLAYING, manager(5)]),
        commands(&[set(WANTED, [0x20, 0]), go_to(8)]),
        commands(&[streams, RESUME]),
    ];
    change(&mut menu_chains);
    let choose = |register: u8, values: std::ops::Range<u8>| values.map(move |value| set_and_go(register, [0, value], 7));
    let episode = |last: u8| sector(&[go_to(8), used(last, 3), used(last, 2)]);
    let video = [
        sector(&[used(3, 3), used(3, 4)]),
        sector(&[set_and_go(WANTED, [1, 0], 5), set_and_go(WANTED, [2, 0], 6), go_to(9), used(4, 2)]),
        sector(&choose(audio, 0..3).chain(choose(subtitles, 0x40..0x48)).chain([go_to(10), used(5, 2)]).collect::<Vec<_>>()),
        episode(6),
        episode(7),
    ];
    episodes_with(&menu_chains, video.concat())
}

fn pages_of_languages() -> DiscMenu {
    menu_of(&[(2, 2, 2), (2, 3, 4), (2, 4, 13), (2, 5, 3), (2, 6, 3)])
}

#[test]
fn choices_that_decide_nothing_do_not_multiply_the_ways() {
    let walked = walked(&languages(), &pages_of_languages()).unwrap();
    // Whole states of the player there are more of than could be looked at:
    // 3 by 8 streams, and the last button of each page.
    assert!((1..500).contains(&walked.visits), "{}", walked.visits);
    assert_eq!(walked.cuts, BTreeMap::new());
    assert_eq!(of_page(&walked, 0), [to_page(1), to_page(2)]);
    assert_eq!(of_page(&walked, 1), [to_page(3), to_page(4), to_title(3), to_page(0)]);
    let languages = [vec![to_page(2); 11], vec![Outcome::Unsure(Doubt::Resume), to_page(0)]].concat();
    assert_eq!(of_page(&walked, 2), languages);
    assert_eq!(of_page(&walked, 3), [to_title(1), to_page(1), to_page(0)]);
    assert_eq!(of_page(&walked, 4), [to_title(2), to_page(1), to_page(0)]);
}

/// The menu of [`languages`], with three pages that count how often they came
/// up and compare it: more states that matter than can be looked at.
#[test]
fn a_bound_leaves_what_hangs_on_nothing_settled() {
    let mut files = languages();
    let whole = walked(&files, &pages_of_languages()).unwrap();
    let counts = |register: u8| [0x73, 0, 0, register, 0, 1, 0, 0];
    let chain = |chains: &mut Vec<Pgc>| {
        for (at, register) in [(1, 11), (3, 12), (4, 13)] {
            chains[at].pre.extend([counts(register), go_if(register, 0xff, at as u8 + 1)]);
        }
    };
    files.extend(languages_with(chain));
    let cut = walked(&files, &pages_of_languages()).unwrap();
    assert!(cut.visits == MAX_VISITS, "{}", cut.visits);
    let unsettled = cut.buttons.values().filter(|outcome| **outcome == Outcome::Unsure(Doubt::Limit)).count();
    assert_eq!(cut.cuts, BTreeMap::from([(Bound::Visits, unsettled)]));
    // Nothing else is said of any, and those that go to a page still do.
    assert!(cut.buttons.iter().all(|(button, outcome)| *outcome == Outcome::Unsure(Doubt::Limit) || *outcome == whole.buttons[button]));
    assert_eq!((of_page(&cut, 0), of_page(&cut, 1)[3]), (vec![to_page(1), to_page(2)], to_page(0)));
    assert_eq!(of_page(&cut, 2)[..11], vec![to_page(2); 11]);
}

#[test]
fn a_button_leads_where_the_chain_it_goes_to_takes_it() {
    let menu = pages_of_episodes();
    let found = walked(&episodes(), &menu);
    assert_eq!(walked(&episodes(), &menu), found, "the same every time");
    let (walked, unsure) = (found.unwrap(), Outcome::Unsure);
    assert_eq!(of_page(&walked, 0), [to_page(1), to_page(2), unsure(Doubt::Random), unsure(Doubt::Timer)]);
    assert_eq!(of_page(&walked, 1), [to_page(3), to_page(4), to_title(3), to_page(0)]);
    assert_eq!(of_page(&walked, 2), [to_page(2), unsure(Doubt::Resume), to_page(0)]);
    assert_eq!(of_page(&walked, 3), [to_title(1), to_page(1), to_page(0)]);
    assert_eq!(of_page(&walked, 4), [to_title(2), to_page(1), to_page(0)]);
    assert!((0..5).all(|page| walked.shapes[&page] == Shape { aspect: Aspect::Wide, fit: Some(Fit::PanScan) }));
}

#[test]
fn an_information_file_that_is_damaged_is_read_from_its_backup() {
    let (menu, whole) = (pages_of_episodes(), episodes());
    let mut files = whole.clone();
    for (file, backup) in [("VIDEO_TS/VIDEO_TS.IFO", "VIDEO_TS/VIDEO_TS.BUP"), ("VIDEO_TS/VTS_02_0.IFO", "VIDEO_TS/VTS_02_0.BUP")] {
        let bytes = files.insert(file, vec![0; 4096]).unwrap();
        files.insert(backup, bytes);
    }
    assert_eq!(walked(&files, &menu), walked(&whole, &menu));
    files.remove("VIDEO_TS/VIDEO_TS.BUP");
    assert_eq!(walked(&files, &menu), None);
}

/// A disc whose set has two titles, the first of two chapters, and a page
/// that both of the first page's first buttons go to.
fn ways() -> DiscFiles {
    let shows = |chain| Pgc { entry: 0x83, ..chain };
    let menu_chains = [
        shows(still(0, &[])),
        still(1, &[]),
        commands(&[go_if(14, 1, 7), [0x30, 3, 0, 0, 0, 2, 0, 0]]),
        // Its second cell is past the end of the video.
        Pgc { cells: vec![(0, 0, 2, 2), (0, 0, 900, 900)], post: vec![go_to(1)], ..Pgc::default() },
        commands(&[[0x73, 0, 0, 1, 0, 1, 0, 0], go_to(5)]),
        commands(&[go_if(0x87, 5, 2), go_to(1)]),
        commands(&[[0x30, 3, 0, 0, 0, 1, 0, 0]]),
    ];
    let buttons = [
        set_and_go(14, [0, 1], 2),
        set_and_go(14, [0, 2], 2),
        [0x30, 5, 0, 2, 0, 1, 0, 0],
        [0x30, 2, 0, 0, 0, 9, 0, 0],
        go_to(4),
        go_to(5),
        go_to(6),
        [0x30, 6, 0, 0, 0, 0x42, 0, 0],
    ];
    let set = [(0xc8, chapters(&[&[(1, 1), (1, 2)], &[(2, 1)]])), (0xcc, chains(&[title(2), title(1)])), (0xd0, menus(&menu_chains))];
    // The video manager's menus come without their video.
    let disc = [(0xc4, titles(&[(1, 1), (1, 2)])), (0xc8, menus(&[Pgc { entry: 0x82, ..still(0, &[]) }]))];
    BTreeMap::from([
        ("VIDEO_TS/VIDEO_TS.IFO", information(VMG, 0, Some(&commands(&[MENUS_OF[0]])), &disc)),
        ("VIDEO_TS/VIDEO_TS.VOB", vec![]),
        ("VIDEO_TS/VTS_01_0.IFO", information(VTS, 0, None, &set)),
        ("VIDEO_TS/VTS_01_0.VOB", [sector(&buttons), sector(&[go_to(3), go_to(1)]), sector(&[])].concat()),
    ])
}

#[test]
fn a_button_without_one_outcome_says_what_it_hangs_on() {
    let mut menu = menu_of(&[(1, 1, 8), (1, 2, 2)]);
    // One the reader could tell, though the walk cannot follow it.
    menu.pages[0].buttons[4].targets[0].computed = false;
    menu.pages[1].buttons[0].targets[0].computed = false;
    let walked = walked(&ways(), &menu).unwrap();
    let unsure = Outcome::Unsure;
    let chapter = MenuTarget { kind: MenuTargetKind::Chapter, number: Some(1), chapter: Some(2), ..MenuTarget::default() };
    let stands = MenuTarget { kind: MenuTargetKind::Menu, number: Some(1), title_set: Some(0), ..MenuTarget::default() };
    let first = [
        to_page(1),
        to_page(1),
        Outcome::Reached(chapter),
        unsure(Doubt::Nowhere),
        unsure(Doubt::Unread),
        unsure(Doubt::Limit),
        unsure(Doubt::Position),
        Outcome::Reached(stands),
    ];
    assert_eq!(of_page(&walked, 0), first);
    // Which title it starts was chosen a page earlier.
    assert_eq!(of_page(&walked, 1), [unsure(Doubt::Before), to_page(0)]);
    assert_eq!(walked.shapes[&0], Shape { aspect: Aspect::Standard, fit: None });
    // The one whose commands count on and on is the only one that is for that.
    assert_eq!(walked.cuts, BTreeMap::from([(Bound::RunSteps, 1)]));

    walked.amend(&mut menu);
    let computed = |page: usize| menu.pages[page].buttons.iter().map(|button| button.targets[0].computed).collect::<Vec<_>>();
    assert_eq!(computed(0), [false, false, false, true, false, true, true, false]);
    assert_eq!(computed(1), [true, false]);
    assert_eq!(menu.pages[0].buttons[2].targets, [chapter]);
}

#[test]
fn a_walk_that_is_stopped_is_sure_of_nothing() {
    let (files, menu) = (episodes(), pages_of_episodes());
    let whole = walked(&files, &menu).unwrap();
    for after in [40, 80, 160] {
        let walked = walked_until(&files, &menu, after).unwrap();
        let reached = walked.buttons.values().any(|outcome| matches!(outcome, Outcome::Reached(_)));
        assert!(!reached || walked == whole, "{after}");
    }
}

/// What is cut short or overwritten is refused or read as less, never a panic.
#[test]
fn a_damaged_disc_is_walked_without_a_panic() {
    let (whole, menu) = (episodes(), pages_of_episodes());
    for file in whole.keys() {
        let length = whole[file].len();
        for at in (0..length).step_by(61) {
            let mut files = whole.clone();
            files.get_mut(file).unwrap().truncate(at);
            walked_until(&files, &menu, 1000);
            let mut files = whole.clone();
            files.get_mut(file).unwrap()[at..(at + 4).min(length)].fill(0xff);
            walked_until(&files, &menu, 1000);
        }
    }
}

/// What the `dvd_walk` fuzz target makes of no bytes: tables of nothing but
/// zeros, no menu video, and pages that name no program chain.
#[test]
fn an_empty_disc_and_pages_without_a_chain_end_at_once() {
    let empty = |signature: &[u8; 12]| {
        let mut bytes = vec![0; 6 * 2048];
        bytes[..12].copy_from_slice(signature);
        for (sector, pointer) in (1_u32..).zip([0xc4, 0xc8, 0xcc, 0xd0]) {
            bytes[pointer..pointer + 4].copy_from_slice(&sector.to_be_bytes());
        }
        bytes[0x84..0x88].copy_from_slice(&(5 * 2048_u32).to_be_bytes());
        bytes
    };
    let (told, walked) = std::sync::mpsc::channel();
    // On a thread of its own: a loop that neither reads nor asks to stop
    // leaves nothing to count.
    std::thread::spawn(move || {
        let files = [("VIDEO_TS/VIDEO_TS.IFO", empty(b"DVDVIDEO-VMG")), ("VIDEO_TS/VTS_01_0.IFO", empty(b"DVDVIDEO-VTS"))];
        let (reads, asks) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
        let mut read = |path: &str, at: u64, into: &mut [u8]| {
            reads.set(reads.get() + 1);
            let (_, bytes) = files.iter().find(|(name, _)| *name == path).ok_or(std::io::ErrorKind::NotFound)?;
            let rest = bytes.get(at as usize..).unwrap_or_default();
            let count = rest.len().min(into.len());
            into[..count].copy_from_slice(&rest[..count]);
            Ok(count)
        };
        // Never told to stop: it ends by itself.
        let stop = || {
            asks.set(asks.get() + 1);
            false
        };
        let button = |id| MenuButton { id, ..Default::default() };
        let page = |id| MenuPage { id, buttons: (1..=4).map(button).collect(), ..Default::default() };
        let menu = DiscMenu { pages: (0..4).map(page).collect(), ..Default::default() };
        let walked = walk(&menu, None, &mut read, &stop);
        let _ = told.send((walked.map(|walked| (walked.buttons.len(), walked.visits)), reads.get(), asks.get()));
    });
    let (walked, reads, asks) = walked.recv_timeout(std::time::Duration::from_secs(120)).expect("the walk did not end");
    assert_eq!(walked, Some((0, 0)));
    assert!(reads <= 64 && asks <= 64, "{reads} reads, {asks} asks");
}
