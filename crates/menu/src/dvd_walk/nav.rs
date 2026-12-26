//! What the walk reads of a DVD: the program chains of its information
//! files, and the buttons its menus' video carries.

use std::collections::HashMap;
use std::io;
use std::rc::Rc;

/// The most bytes of one information file.
const MAX_INFORMATION_BYTES: usize = 32 << 20;
/// How much of a file is read at once.
const BLOCK: usize = 64 << 10;
const SECTOR: usize = 2048;
/// The most cells and commands of the disc's chains, all together. A chain
/// may be listed more than once, so its file's length does not bound them.
const MAX_ITEMS: usize = 1 << 20;
/// The most chains of the disc.
const MAX_CHAINS: usize = 1 << 17;
/// The most sectors looked at for one cell's buttons, and for all.
const MAX_CELL_SECTORS: usize = 1 << 14;
const MAX_SECTORS: usize = 1 << 18;
/// The most different sets of buttons kept of one cell.
const MAX_HIGHLIGHTS: usize = 16;
const BUTTON_SLOTS: usize = 36;
const BUTTON_BYTES: usize = 18;

/// Reads a file of the disc by its path at an offset; zero past its end.
pub type Read<'a> = dyn FnMut(&str, u64, &mut [u8]) -> io::Result<usize> + 'a;

/// One of the commands a DVD player runs.
pub(super) type Command = [u8; 8];

fn u16be(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(*bytes.get(at..)?.first_chunk()?))
}

fn u32be(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(*bytes.get(at..)?.first_chunk()?))
}

/// Which chains of the disc a number is one of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) enum Domain {
    FirstPlay,
    /// The menus of the video manager.
    Manager,
    /// The menus of a title set.
    Menus(u8),
    /// The titles of a title set.
    Titles(u8),
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Cell {
    /// Seconds its last picture stands; 255 for ever.
    pub still: u8,
    /// Which of the chain's cell commands is run after it, from 1; 0 none.
    pub command: u8,
    pub first: u32,
    pub last: u32,
    /// It is another angle of the cell before it.
    pub angle: bool,
}

#[derive(Debug, Default)]
pub(super) struct Chain {
    /// The high bit marks the chain a menu or title starts at; the rest is
    /// which.
    pub entry: u8,
    /// The first cell of each program, from 1.
    pub programs: Vec<u8>,
    pub cells: Vec<Cell>,
    pub seconds: u32,
    pub next: u16,
    pub previous: u16,
    pub up: u16,
    pub still: u8,
    pub pre: Vec<Command>,
    pub post: Vec<Command>,
    pub after_cell: Vec<Command>,
}

/// Take `count` of what is `left`; when that is not enough, nothing is.
fn spend(left: &mut usize, count: usize) -> Option<()> {
    let enough = *left >= count;
    *left = left.saturating_sub(count);
    enough.then_some(())
}

impl Chain {
    fn of(bytes: &[u8], entry: u8, items: &mut usize) -> Option<Self> {
        let table = |pointer: usize| u16be(bytes, pointer).map(usize::from).filter(|at| *at > 0).and_then(|at| bytes.get(at..));
        let (programs, cells) = (usize::from(*bytes.get(2)?), usize::from(*bytes.get(3)?));
        let time = bytes.get(4..7)?;
        let decimal = |byte: u8| u32::from(byte >> 4) * 10 + u32::from(byte & 0xf);
        let mut chain = Self {
            entry,
            seconds: decimal(time[0]) * 3600 + decimal(time[1]) * 60 + decimal(time[2]),
            next: u16be(bytes, 0x9c)?,
            previous: u16be(bytes, 0x9e)?,
            up: u16be(bytes, 0xa0)?,
            still: *bytes.get(0xa2)?,
            ..Self::default()
        };
        if let Some(commands) = table(0xe4) {
            let counts = [u16be(commands, 0)?, u16be(commands, 2)?, u16be(commands, 4)?].map(usize::from);
            let mut rest = commands.get(8..)?;
            for (count, list) in counts.into_iter().zip([&mut chain.pre, &mut chain.post, &mut chain.after_cell]) {
                let (taken, left) = rest.split_at_checked(count * 8)?;
                spend(items, count)?;
                *list = taken.as_chunks::<8>().0.to_vec();
                rest = left;
            }
        }
        if cells > 0
            && let (Some(map), Some(listed)) = (table(0xe6), table(0xe8))
        {
            spend(items, cells + programs)?;
            chain.programs = map.get(..programs)?.to_vec();
            for cell in listed.get(..cells * 24)?.as_chunks::<24>().0 {
                let angle = cell[0] >> 6 >= 2;
                chain.cells.push(Cell { still: cell[2], command: cell[3], first: u32be(cell, 8)?, last: u32be(cell, 20)?, angle });
            }
        }
        Some(chain)
    }

    pub(super) fn cell(&self, number: u8) -> Option<Cell> {
        self.cells.get(usize::from(number).checked_sub(1)?).copied()
    }

    /// The first cell of `program`, from 1.
    pub(super) fn program(&self, program: usize) -> Option<u8> {
        self.programs.get(program.checked_sub(1)?).copied().filter(|cell| self.cell(*cell).is_some())
    }

    /// The program the cell is in, from 1.
    pub(super) fn program_of(&self, cell: u8) -> usize {
        self.programs.iter().take_while(|first| **first <= cell).count().max(1)
    }

    /// The cell played after `cell`.
    pub(super) fn after(&self, cell: u8) -> Option<u8> {
        let later = self.cells.get(usize::from(cell)..)?;
        let skipped = later.iter().position(|cell| !cell.angle)?;
        u8::try_from(usize::from(cell) + skipped + 1).ok()
    }
}

/// The shape a menu's picture is shown in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Aspect {
    /// 4:3.
    Standard,
    /// 16:9.
    Wide,
}

/// How a 16:9 picture may be shown on a 4:3 screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Fit {
    PanScanOrLetterbox,
    PanScan,
    Letterbox,
    /// The disc allows neither.
    Neither,
}

/// The shape of the menus of one domain, as its video's attributes say it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Shape {
    pub aspect: Aspect,
    /// For a 16:9 picture alone.
    pub fit: Option<Fit>,
}

impl Shape {
    /// Of the first byte of the video attributes; `None` for an aspect that
    /// is not defined.
    fn of(attributes: u8) -> Option<Self> {
        let fit = match attributes & 3 {
            0 => Fit::PanScanOrLetterbox,
            1 => Fit::PanScan,
            2 => Fit::Letterbox,
            _ => Fit::Neither,
        };
        match (attributes >> 2) & 3 {
            0 => Some(Self { aspect: Aspect::Standard, fit: None }),
            3 => Some(Self { aspect: Aspect::Wide, fit: Some(fit) }),
            _ => None,
        }
    }
}

/// A chapter of a title: its chain and program, each from 1.
#[derive(Debug, Clone, Copy)]
pub(super) struct Part {
    pub chain: u16,
    pub program: u16,
}

#[derive(Default)]
struct Set {
    shape: Option<Shape>,
    menus: Vec<Rc<Chain>>,
    titles: Vec<Rc<Chain>>,
    /// Each title's chapters.
    parts: Vec<Vec<Part>>,
}

/// One set of buttons a cell shows.
pub(super) struct Highlight {
    /// Each button's place, as the disc writes it, and its command.
    pub buttons: Vec<([u8; 6], Command)>,
}

/// What a cell shows to choose from.
#[derive(Default)]
pub(super) struct Shown {
    pub highlights: Vec<Highlight>,
    /// Whether all of the cell was looked at.
    pub whole: bool,
    /// There is no video of these menus at all.
    pub absent: bool,
}

impl Shown {
    /// Whether the buttons shown at `at` are in the places of the first ones.
    /// The page as it was read has those; others in their places are the same
    /// ones with other commands.
    pub(super) fn as_first(&self, at: usize) -> bool {
        let places = |at: usize| self.highlights.get(at).map(|shown| shown.buttons.iter().map(|(place, _)| place));
        places(at).zip(places(0)).is_some_and(|(these, first)| these.eq(first))
    }

    /// Whether it is known which buttons the cell shows. Menus whose first
    /// cells show none may come without their video: then it is known of
    /// those.
    pub(super) fn known(&self, cell: u8) -> bool {
        self.whole || self.absent && cell == 1
    }
}

/// The disc, read as far as it was asked for.
pub(super) struct Disc<'a> {
    read: &'a mut Read<'a>,
    stop: &'a dyn Fn() -> bool,
    language: Option<[u8; 2]>,
    first_play: Rc<Chain>,
    manager: Set,
    /// The set and the number in it of each title, by its number on the disc.
    titles: Vec<(u8, u8)>,
    sets: HashMap<u8, Set>,
    shown: HashMap<(Domain, u32, u32), Rc<Shown>>,
    items: usize,
    chains: usize,
    sectors: usize,
}

impl<'a> Disc<'a> {
    /// `None` when the video manager's information cannot be read.
    pub(super) fn open(read: &'a mut Read<'a>, language: Option<&str>, stop: &'a dyn Fn() -> bool) -> Option<Self> {
        let language = language.and_then(|code| code.as_bytes().try_into().ok());
        let mut disc = Self {
            read,
            stop,
            language,
            first_play: Rc::default(),
            manager: Set::default(),
            titles: Vec::new(),
            sets: HashMap::new(),
            shown: HashMap::new(),
            items: MAX_ITEMS,
            chains: MAX_CHAINS,
            sectors: MAX_SECTORS,
        };
        let bytes = disc.information("VIDEO_TS/VIDEO_TS", b"DVDVIDEO-VMG")?;
        if let Some(at) = u32be(&bytes, 0x84).filter(|at| *at > 0).and_then(|at| usize::try_from(at).ok()) {
            disc.first_play = Rc::new(bytes.get(at..).and_then(|chain| Chain::of(chain, 0, &mut disc.items)).unwrap_or_default());
        }
        let titles = table(&bytes, 0xc4)?;
        let count = usize::from(u16be(titles, 0)?);
        disc.titles = titles.get(8..)?.as_chunks::<12>().0.iter().take(count).map(|title| (title[6], title[7])).collect();
        disc.manager = Set { shape: bytes.get(0x100).and_then(|byte| Shape::of(*byte)), menus: disc.menus(&bytes, 0xc8), ..Set::default() };
        Some(disc)
    }

    /// Whether a bound of what is read was met, so that some of the disc may
    /// not have been looked at.
    pub(super) fn cut(&self) -> bool {
        self.items == 0 || self.chains == 0 || self.sectors == 0
    }

    /// What `counter` says of all the commands of the disc's chains and of its
    /// menus' buttons, put together: which registers count seconds. All of
    /// them, when not every command could be looked at.
    pub(super) fn counters(&mut self, counter: fn(&Command) -> u16) -> u16 {
        let mut found = 0;
        let mut add = |commands: &[Command]| found |= commands.iter().map(counter).fold(0, |all, one| all | one);
        let mut whole = true;
        for number in 0..=99 {
            let (domain, menus, titles) = match number {
                0 => (Domain::Manager, self.manager.menus.clone(), vec![self.first_play.clone()]),
                _ => match self.set(number) {
                    Some(set) => (Domain::Menus(number), set.menus.clone(), set.titles.clone()),
                    None => continue,
                },
            };
            for chain in menus.iter().chain(&titles) {
                [&chain.pre, &chain.post, &chain.after_cell].into_iter().for_each(|commands| add(commands));
            }
            for (at, cell) in menus.iter().flat_map(|chain| (1..).zip(&chain.cells)) {
                let shown = self.shown(domain, *cell);
                whole &= shown.known(at);
                shown.highlights.iter().flat_map(|shown| &shown.buttons).for_each(|(_, command)| add(&[*command]));
            }
        }
        if whole && !self.cut() { found } else { u16::MAX }
    }

    /// The information file `stem`, or its backup when it cannot be read.
    fn information(&mut self, stem: &str, signature: &[u8; 12]) -> Option<Vec<u8>> {
        ["IFO", "BUP"].iter().find_map(|kind| self.file(&format!("{stem}.{kind}")).filter(|bytes| bytes.starts_with(signature)))
    }

    fn file(&mut self, path: &str) -> Option<Vec<u8>> {
        let (mut bytes, mut block) = (Vec::new(), vec![0; BLOCK]);
        loop {
            match (self.read)(path, bytes.len() as u64, &mut block).ok()? {
                0 => return (!bytes.is_empty()).then_some(bytes),
                read => bytes.extend_from_slice(block.get(..read)?),
            }
            if bytes.len() > MAX_INFORMATION_BYTES || (self.stop)() {
                return None;
            }
        }
    }

    /// The menu chains whose table is at `pointer`, in the wanted language or
    /// else the first there, as the menu's reader takes them.
    fn menus(&mut self, bytes: &[u8], pointer: usize) -> Vec<Rc<Chain>> {
        let unit = || {
            let units = table(bytes, pointer)?;
            let listed = units.get(8..)?.as_chunks::<8>().0;
            let listed = listed.get(..usize::from(u16be(units, 0)?).min(listed.len()))?;
            let wanted = |unit: &&Command| self.language.is_some_and(|wanted| unit[..2].eq_ignore_ascii_case(&wanted));
            let unit = listed.iter().find(wanted).or_else(|| listed.first())?;
            units.get(usize::try_from(u32be(unit, 4)?).ok()?..)
        };
        unit().map(|unit| self.chains(unit)).unwrap_or_default()
    }

    /// The chains of a table of them. One that is malformed is empty, so that
    /// the others keep their numbers; past the bound there are no more.
    fn chains(&mut self, table: &[u8]) -> Vec<Rc<Chain>> {
        let count = u16be(table, 0).map_or(0, usize::from);
        let listed = table.get(8..).unwrap_or_default().as_chunks::<8>().0;
        let mut found = Vec::new();
        for entry in listed.iter().take(count) {
            if spend(&mut self.chains, 1).is_none() {
                break;
            }
            let chain = u32be(entry, 4).and_then(|at| table.get(usize::try_from(at).ok()?..));
            found.push(Rc::new(chain.and_then(|chain| Chain::of(chain, entry[0], &mut self.items)).unwrap_or_default()));
        }
        found
    }

    fn set(&mut self, number: u8) -> Option<&Set> {
        if !self.sets.contains_key(&number) {
            // One that cannot be read is empty from here on.
            let read = self.read_set(number).unwrap_or_default();
            self.sets.insert(number, read);
        }
        self.sets.get(&number)
    }

    fn read_set(&mut self, number: u8) -> Option<Set> {
        if !(1..=99).contains(&number) {
            return None;
        }
        let bytes = self.information(&format!("VIDEO_TS/VTS_{number:02}_0"), b"DVDVIDEO-VTS")?;
        let titles = table(&bytes, 0xcc).map(|table| self.chains(table)).unwrap_or_default();
        let shape = bytes.get(0x100).and_then(|byte| Shape::of(*byte));
        let parts = table(&bytes, 0xc8).and_then(|table| self.parts(table)).unwrap_or_default();
        Some(Set { shape, menus: self.menus(&bytes, 0xd0), titles, parts })
    }

    fn parts(&mut self, table: &[u8]) -> Option<Vec<Vec<Part>>> {
        let count = usize::from(u16be(table, 0)?);
        let end = usize::try_from(u32be(table, 4)?).ok()?.checked_add(1)?;
        let starts = table.get(8..8 + count * 4)?.as_chunks::<4>().0.iter().map(|at| u32::from_be_bytes(*at) as usize);
        let starts: Vec<usize> = starts.chain([end]).collect();
        let mut titles = Vec::with_capacity(count);
        for bounds in starts.windows(2) {
            let listed = table.get(bounds[0]..bounds[1]).unwrap_or_default().as_chunks::<4>().0;
            spend(&mut self.items, listed.len())?;
            titles.push(
                listed.iter().map(|part| Part { chain: u16::from_be_bytes([part[0], part[1]]), program: u16::from_be_bytes([part[2], part[3]]) }).collect(),
            );
        }
        Some(titles)
    }

    /// The chain `number` of `domain`, from 1.
    pub(super) fn chain(&mut self, domain: Domain, number: u16) -> Option<Rc<Chain>> {
        let at = usize::from(number).checked_sub(1)?;
        match domain {
            Domain::FirstPlay => (at == 0).then(|| self.first_play.clone()),
            Domain::Manager => self.manager.menus.get(at).cloned(),
            Domain::Menus(set) => self.set(set)?.menus.get(at).cloned(),
            Domain::Titles(set) => self.set(set)?.titles.get(at).cloned(),
        }
    }

    /// The number of the chain the menu `menu` of `domain` starts at.
    pub(super) fn menu(&mut self, domain: Domain, menu: u8) -> Option<u16> {
        let chains = match domain {
            Domain::Manager => &self.manager.menus,
            Domain::Menus(set) => &self.set(set)?.menus,
            Domain::FirstPlay | Domain::Titles(_) => return None,
        };
        let at = chains.iter().position(|chain| chain.entry == 0x80 | menu)?;
        u16::try_from(at + 1).ok()
    }

    /// The set and the number in it of the disc's title `number`, from 1.
    pub(super) fn title(&self, number: u8) -> Option<(u8, u8)> {
        self.titles.get(usize::from(number).checked_sub(1)?).copied()
    }

    /// The disc's number of the title `title` of `set`.
    pub(super) fn number(&self, set: u8, title: u8) -> Option<u16> {
        u16::try_from(self.titles.iter().position(|known| *known == (set, title))? + 1).ok()
    }

    /// The chapters of the title `title` of `set`.
    pub(super) fn chapters(&mut self, set: u8, title: u8) -> &[Part] {
        let Some(at) = usize::from(title).checked_sub(1) else { return &[] };
        self.set(set).and_then(|set| set.parts.get(at)).map_or(&[], |parts| parts)
    }

    /// The titles of `set` that have `chain` in them.
    pub(super) fn titles_of(&mut self, set: u8, chain: u16) -> Vec<u8> {
        let parts = self.set(set).map_or(&[][..], |set| &set.parts);
        let has = parts.iter().enumerate().filter(|(_, parts)| parts.iter().any(|part| part.chain == chain));
        has.filter_map(|(at, _)| u8::try_from(at + 1).ok()).collect()
    }

    /// The shape of the menus of the title set, or of the video manager for 0.
    pub(super) fn shape(&mut self, set: u8) -> Option<Shape> {
        if set == 0 { self.manager.shape } else { self.set(set)?.shape }
    }

    /// The buttons a menu's cell shows, from its first sector to its last.
    pub(super) fn shown(&mut self, domain: Domain, cell: Cell) -> Rc<Shown> {
        let key = (domain, cell.first, cell.last);
        if let Some(known) = self.shown.get(&key) {
            return known.clone();
        }
        let file = match domain {
            Domain::Manager => "VIDEO_TS/VIDEO_TS.VOB".to_owned(),
            Domain::Menus(set) => format!("VIDEO_TS/VTS_{set:02}_0.VOB"),
            Domain::FirstPlay | Domain::Titles(_) => return Rc::default(),
        };
        let shown = Rc::new(self.look(&file, cell));
        self.shown.insert(key, shown.clone());
        shown
    }

    fn look(&mut self, file: &str, cell: Cell) -> Shown {
        let mut shown = Shown::default();
        let (mut at, mut looked) = (u64::from(cell.first), 0);
        let mut sector = [0; SECTOR];
        while at <= u64::from(cell.last) {
            if looked == MAX_CELL_SECTORS || self.sectors == 0 || (self.stop)() {
                return shown;
            }
            if !self.sector(file, at, &mut sector) {
                shown.absent = looked == 0 && !self.sector(file, 0, &mut sector);
                return shown;
            }
            (looked, self.sectors) = (looked + 1, self.sectors - 1);
            let mut step = 1;
            for packet in navigation(&sector) {
                match packet.split_first() {
                    Some((0, control)) => {
                        if let Some(buttons) = buttons(control)
                            && !shown.highlights.iter().any(|known| known.buttons == buttons)
                        {
                            if shown.highlights.len() == MAX_HIGHLIGHTS {
                                return shown;
                            }
                            shown.highlights.push(Highlight { buttons });
                        }
                    }
                    // How many sectors on the next navigation pack is.
                    Some((1, search)) => step = u32be(search, 8).map_or(1, |last| u64::from(last) + 1),
                    _ => {}
                }
            }
            at += step;
        }
        shown.whole = cell.first <= cell.last;
        shown
    }

    fn sector(&mut self, file: &str, at: u64, sector: &mut [u8; SECTOR]) -> bool {
        let mut had = 0;
        while had < SECTOR {
            match (self.read)(file, at * SECTOR as u64 + had as u64, &mut sector[had..]) {
                Ok(read @ 1..) if read <= SECTOR - had => had += read,
                _ => return false,
            }
        }
        true
    }
}

/// The table whose first sector is at `pointer`, up to the file's end.
fn table(bytes: &[u8], pointer: usize) -> Option<&[u8]> {
    let sector = usize::try_from(u32be(bytes, pointer)?).ok().filter(|sector| *sector > 0)?;
    bytes.get(sector.checked_mul(SECTOR)?..)
}

/// The navigation packets of a pack.
fn navigation(sector: &[u8; SECTOR]) -> impl Iterator<Item = &[u8]> {
    let pack = sector[..4] == [0, 0, 1, 0xba] && sector[4] >> 6 == 1;
    let mut at = if pack { 14 + usize::from(sector[13] & 7) } else { SECTOR };
    std::iter::from_fn(move || {
        let header = sector.get(at..at + 6).filter(|header| header[..3] == [0, 0, 1])?;
        let length = usize::from(u16::from_be_bytes([header[4], header[5]]));
        let packet = sector.get(at + 6..at + 6 + length)?;
        at += 6 + length;
        Some((header[3], packet))
    })
    .filter_map(|(stream, packet)| (stream == 0xbf).then_some(packet))
}

/// The buttons of a presentation control packet, the first group's where
/// they are in groups; `None` when it shows none.
fn buttons(control: &[u8]) -> Option<Vec<([u8; 6], Command)>> {
    let slots = control.get(0x8e..0x8e + BUTTON_SLOTS * BUTTON_BYTES)?.as_chunks::<BUTTON_BYTES>().0;
    if u16be(control, 0x60)? & 3 == 0 {
        return None;
    }
    let groups = usize::from((u16be(control, 0x6e)? >> 12) & 3).max(1);
    let count = usize::from(*control.get(0x71)?).min(BUTTON_SLOTS / groups);
    let found: Option<Vec<_>> = slots.iter().take(count).map(|slot| Some((*slot.first_chunk()?, *slot.last_chunk()?))).collect();
    found.filter(|buttons| !buttons.is_empty())
}
