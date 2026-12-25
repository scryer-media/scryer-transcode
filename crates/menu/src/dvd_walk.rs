//! What a DVD menu's buttons do, found by running their commands.
//!
//! A DVD's button often says only which registers to set and which program
//! chain to go to; that chain's commands go on from there. Read without
//! being run, such a button leads to "something that depends on a value".
//! [`walk`] plays the part of the player: it starts the disc, and at every
//! menu page it gets to it presses every button, each with the registers as
//! they are there, and follows the commands to the page or the title that
//! comes up.
//!
//! # What is said of a button
//!
//! A page is reached with different registers, by different ways: after one
//! title or another, or after none. A button is given an outcome
//! ([`Outcome::Reached`]) only when it came to the same one every time, on
//! every way there is. Otherwise it is given what that hangs on
//! ([`Outcome::Unsure`]). Resuming the title that was left for the menu is
//! not an outcome by itself, however few titles there are: a button that only
//! ever does that hangs on what was played before. One that starts a title,
//! and resumes that same one when it was left, starts that title.
//!
//! # What the player does
//!
//! - It starts at the disc's first play chain. A title that comes up is left
//!   again in three ways: played to its end, by the menu key and by the title
//!   key. A page is left by each of its buttons, and by leaving it alone.
//! - A title of less than [`PASSING_SECONDS`] whose commands go on somewhere
//!   is a step on the way and no outcome.
//! - A menu chain with no buttons plays through; one that stands still for
//!   ever is where a button ends.
//! - Its menu language is the one the pages were read in. It runs twice, with
//!   no audio stream chosen and with the first one.
//! - A register that holds a random number, a running timer, or what only the
//!   person at the player decides is unknown. Where a command compares it, the
//!   way is followed as it goes on either answer: a button whose ways all end
//!   in one place leads there, and any other hangs on what was not known.
//!
//! # What the ways hang on
//!
//! A menu keeps much that never decides where a button goes: which streams
//! were chosen, which button was used last. Were a page looked at once for
//! each value of all that, a menu of a dozen languages would never be done
//! with. So the walk finds out from the commands themselves which registers
//! are compared, at a page or anywhere after it, before they are set again
//! (`machine` says how), and looks at a page once for each value of those.
//! What a page needs is known once what comes after it was seen, so the walk
//! goes over the menus again until no page is found to need more. In that last
//! round two states taken as one do the same at every command, and what is
//! said of the buttons is what telling all states apart would have come to.
//!
//! Changing streams or titles by the remote control is not tried, nor is a
//! button in the video of a title. A menu whose video cannot be read is passed
//! as one without buttons, and a button whose way leads by it is unsure.
//!
//! # Bounds
//!
//! [`MAX_VISITS`] pages and titles, over all rounds, each with the registers
//! it came up with that matter; [`MAX_WAYS`] ways between two of them;
//! [`MAX_RUN_STEPS`] commands and cells for one button, with all the ways it
//! goes on what is unknown; and [`MAX_STEPS`] in all. There are no more rounds
//! than pages times the places a player keeps something in, and far fewer
//! than the first bound allows. The bounds of what is read are in the `nav`
//! module.
//!
//! After a bound was met there may be ways the walk did not see. The buttons
//! that were seen to lead to one place are then each run once more, from a
//! player of which nothing is known, which stands for every state there is:
//! one that still ends in one place, on every answer to every comparison,
//! leads there. The others are unsure ([`Doubt::Limit`]). This is bounded by
//! [`MAX_RUN_STEPS`] for each button and [`MAX_STEPS`] again. A button whose
//! own commands met their bound is unsure and is not run again. Which bounds
//! were met is in [`Walked::cuts`].

mod machine;
mod nav;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::rc::Rc;

use mediaprobe::{DiscMenu, MenuTarget, MenuTargetKind};

use machine::{AUDIO, BUTTON, CHAIN, Kept, Left, Link, Menus, PART, PLACES, Places, SET_TITLE, State, Step, TITLE, Value};
pub use nav::{Aspect, Fit, Read, Shape};
use nav::{Cell, Chain, Command, Disc, Domain, Shown};

/// A title shorter than this that leads on is passed through.
pub const PASSING_SECONDS: u32 = 5;
/// The most pages and titles looked at, each once for every state of the
/// player that matters to it.
pub const MAX_VISITS: usize = 1 << 16;
/// The most ways from one page or title to another.
pub const MAX_WAYS: usize = 1 << 17;
/// The most commands and cells of one button.
pub const MAX_RUN_STEPS: usize = 1 << 12;
/// The most commands and cells of the walk.
pub const MAX_STEPS: usize = 1 << 24;
/// The menus a player's two keys call.
const TITLE_MENU: u8 = 2;
const ROOT_MENU: u8 = 3;
/// A cell that stands still for ever.
const FOR_EVER: u8 = 255;

/// What a button's outcome hangs on, when it is not the same every time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Doubt {
    /// The title that was left for the menu, which it resumes.
    Resume,
    /// What was chosen or played before the page came up.
    Before,
    /// A random number.
    Random,
    /// A running timer.
    Timer,
    /// What a person has selected on a page and not chosen.
    Selection,
    /// How far a title was played.
    Position,
    /// Menu video that could not be read.
    Unread,
    /// The commands lead nowhere the disc has.
    Nowhere,
    /// More ways than were followed.
    Limit,
}

/// Which bound ended a walk, or a part of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Bound {
    /// [`MAX_VISITS`].
    Visits,
    /// [`MAX_WAYS`].
    Ways,
    /// [`MAX_STEPS`].
    Steps,
    /// [`MAX_RUN_STEPS`], of a button or of a title that was left.
    RunSteps,
    /// One of those of what is read of the disc.
    Reading,
    /// It was asked to stop.
    Stopped,
}

/// What choosing a button comes to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Outcome {
    /// The title, chapter or page it always leads to.
    Reached(MenuTarget),
    Unsure(Doubt),
}

/// What the walk found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Walked {
    /// By the page's id and the button's. A button of a page that never came
    /// up is not here.
    pub buttons: BTreeMap<(u8, u16), Outcome>,
    /// The shape of each page's picture, by the page's id.
    pub shapes: BTreeMap<u8, Shape>,
    /// How many pages and titles were looked at, over all rounds.
    pub visits: usize,
    /// The bounds that were met, and how many buttons each left without an
    /// outcome that might have had one.
    pub cuts: BTreeMap<Bound, usize>,
}

impl Walked {
    /// Put what was found in the place of what the disc reader made of the
    /// buttons' commands without running them. A button that is unsure keeps
    /// its targets: as computed ones, where it was seen to lead elsewhere or
    /// to hang on something, and as the reader had them, where the walk could
    /// not follow it.
    pub fn amend(&self, menu: &mut DiscMenu) {
        for page in &mut menu.pages {
            for button in &mut page.buttons {
                match self.buttons.get(&(page.id, button.id)) {
                    Some(Outcome::Reached(target)) => {
                        // The reader says which streams are chosen on the way.
                        let said = if let [said] = &button.targets[..] { *said } else { MenuTarget::default() };
                        button.targets = vec![MenuTarget { audio: said.audio, subtitle: said.subtitle, ..*target }];
                    }
                    Some(Outcome::Unsure(Doubt::Resume | Doubt::Before | Doubt::Random | Doubt::Timer | Doubt::Selection | Doubt::Position)) => {
                        button.targets.iter_mut().for_each(|target| target.computed = true);
                    }
                    Some(Outcome::Unsure(Doubt::Unread | Doubt::Nowhere | Doubt::Limit)) | None => {}
                }
            }
        }
    }
}

/// Where the player is: a cell of a chain, from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Spot {
    domain: Domain,
    chain: u16,
    cell: u8,
}

/// Where the player goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Go {
    /// By a button's command, on its page.
    Press(Spot, Command),
    /// Into a chain, then to a program of it.
    Enter(Domain, u16, u16),
    /// A chain's first commands from one on, then the cell.
    Before(Spot, usize),
    Play(Spot),
    /// What comes after a cell.
    After(Spot),
    /// To a chain's end.
    Tail(Spot),
    /// Its last commands from one on.
    Last(Spot, usize),
    Link(Spot, Link),
}

/// Where it stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Landing {
    /// A cell with buttons.
    Page(Spot),
    Title(Spot, Name),
    /// A menu without buttons that stands still for ever.
    Stands(Spot),
}

/// A title by the disc's number, and its chapter when that is not the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Name {
    title: u16,
    chapter: Option<u16>,
}

/// One way a run goes, and what it has passed.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Path {
    go: Go,
    state: State,
    /// It resumed a title on the way.
    resumed: bool,
    /// It passed menu video that could not be read, and may have shown
    /// buttons.
    unread: bool,
    /// A short title it passed, for when nothing comes after it.
    passed: Option<Landing>,
}

/// What a step of a path comes to.
enum On {
    Go(Go),
    Land(Landing),
    /// It ends without anything coming up.
    Lost(Doubt),
    /// It goes one way or another by a value that is not known.
    Either(Doubt),
}

/// How a run went, on all its ways.
#[derive(Default)]
struct Ran {
    ends: Vec<(Path, Result<Landing, Doubt>)>,
    /// What it first went both ways by.
    either: Option<Doubt>,
    /// What decided its ways.
    reads: Places,
    /// It met a bound, so that `ends` may not be all.
    cut: bool,
}

/// What a button came to, told apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Title(Name),
    /// A menu chain with buttons, or one that stands without.
    Chain {
        set: u8,
        chain: u16,
    },
}

impl End {
    fn same_place(self, other: Self) -> bool {
        match (self, other) {
            (Self::Title(one), Self::Title(other)) => one.title == other.title,
            _ => self == other,
        }
    }
}

/// Outcomes as they come in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Agreed {
    #[default]
    Nothing,
    On(End),
    Differs,
}

impl Agreed {
    fn add(&mut self, end: End) {
        *self = match *self {
            Self::Nothing => Self::On(end),
            Self::On(known) if known == end => return,
            Self::On(_) | Self::Differs => Self::Differs,
        };
    }
}

#[derive(Clone, Copy, Default)]
struct Tally {
    /// Its page came up.
    came: bool,
    direct: Agreed,
    resumed: Agreed,
    doubt: Option<Doubt>,
}

impl Tally {
    /// Add what pressing the button came to. `whole` is whether all its page
    /// shows was read.
    fn add(&mut self, ran: &Ran, whole: bool) {
        let ends: Vec<_> = ran.ends.iter().map(|(path, landing)| (path.resumed, if whole { path.end(*landing) } else { Err(Doubt::Unread) })).collect();
        // Both ways by an unknown value may come to the same.
        let agree = ends.first().is_some_and(|(first_resumed, first)| {
            ends.iter().all(|(resumed, end)| match (end, first) {
                (Ok(end), Ok(first)) if resumed != first_resumed => end.same_place(*first),
                _ => end == first,
            })
        });
        let doubt = match ran.either {
            _ if ran.cut => Some(Doubt::Limit),
            Some(either) if !agree => Some(either),
            _ if ends.is_empty() => Some(Doubt::Nowhere),
            _ => None,
        };
        if let Some(doubt) = doubt {
            return self.unsure(doubt);
        }
        for (resumed, end) in ends {
            match end {
                Ok(end) if resumed => self.resumed.add(end),
                Ok(end) => self.direct.add(end),
                Err(doubt) => self.unsure(doubt),
            }
        }
    }

    /// The first doubt counts, in the order they are listed, so that it is the
    /// same one every time.
    fn unsure(&mut self, doubt: Doubt) {
        self.doubt = Some(self.doubt.map_or(doubt, |known| known.min(doubt)));
    }

    fn verdict(&self) -> Result<End, Doubt> {
        match (self.doubt, self.direct, self.resumed) {
            (Some(doubt), ..) => Err(doubt),
            // It was never run to an end.
            (None, Agreed::Nothing, Agreed::Nothing) => Err(Doubt::Limit),
            (None, Agreed::Differs, _) => Err(Doubt::Before),
            (None, Agreed::On(end), Agreed::Nothing) => Ok(end),
            (None, Agreed::On(end), Agreed::On(resumed)) if end.same_place(resumed) => Ok(end),
            (None, _, _) => Err(Doubt::Resume),
        }
    }
}

impl Path {
    fn end(&self, landing: Result<Landing, Doubt>) -> Result<End, Doubt> {
        if self.unread {
            return Err(Doubt::Unread);
        }
        match landing? {
            // Where in it a title is resumed is no part of which one.
            Landing::Title(_, name) if self.resumed => Ok(End::Title(Name { chapter: None, ..name })),
            Landing::Title(_, name) => Ok(End::Title(name)),
            Landing::Page(at) | Landing::Stands(at) => match at.domain {
                Domain::Menus(set) => Ok(End::Chain { set, chain: at.chain }),
                Domain::Manager => Ok(End::Chain { set: 0, chain: at.chain }),
                Domain::FirstPlay | Domain::Titles(_) => Err(Doubt::Nowhere),
            },
        }
    }
}

/// Run the menus of the disc whose files `read` gives, and say what each
/// button of `menu`, a DVD's, leads to. `language` is the one `menu` was read
/// in. `stop` is asked throughout. `None` when the disc's own table of titles
/// cannot be read.
pub fn walk<'a>(menu: &DiscMenu, language: Option<&str>, read: &'a mut Read<'a>, stop: &'a dyn Fn() -> bool) -> Option<Walked> {
    let mut found = HashMap::new();
    for page in &menu.pages {
        // One that names no chain never comes up as the walk knows it.
        let Some((domain, chain)) = chain_of(page) else { continue };
        found.extend(page.buttons.iter().map(|button| ((domain, chain, button.id), Tally::default())));
    }
    let mut walk = Walk {
        disc: Disc::open(read, language, stop)?,
        stop,
        waiting: VecDeque::new(),
        seen: HashSet::new(),
        matters: HashMap::new(),
        known: HashMap::new(),
        ways: HashMap::new(),
        found,
        visits: 0,
        steps: 0,
        cut: None,
        run_cut: false,
    };
    let shown_in = menu.pages.iter().find_map(|page| page.program_chain.as_ref()?.language.as_deref());
    let spoken: [u8; 2] = language.or(shown_in).and_then(|code| code.as_bytes().try_into().ok()).unwrap_or(*b"en");
    while walk.round(spoken) {}
    Some(walk.said(menu, spoken))
}

/// The chain a page is of, as the walk names it.
fn chain_of(page: &mediaprobe::MenuPage) -> Option<(Domain, u16)> {
    let chain = page.program_chain.as_ref()?;
    Some((if chain.title_set == 0 { Domain::Manager } else { Domain::Menus(chain.title_set) }, chain.number))
}

struct Walk<'a> {
    disc: Disc<'a>,
    stop: &'a dyn Fn() -> bool,
    waiting: VecDeque<(Landing, State)>,
    /// What came up in this round, with what matters of its state.
    seen: HashSet<(Spot, Kept)>,
    /// The places that decide a way from here on, as far as this round found.
    matters: HashMap<Spot, Places>,
    /// The same at the end of the round before, which this one goes by.
    known: HashMap<Spot, Places>,
    /// What each place holds at the end of a way comes from these at its start.
    ways: HashMap<(Spot, Spot), [Places; PLACES]>,
    /// By the chain and the button; those of the menu, and no others.
    found: HashMap<(Domain, u16, u16), Tally>,
    visits: usize,
    steps: usize,
    /// The bound that ended it.
    cut: Option<Bound>,
    /// What one button or title came to was not followed to its end.
    run_cut: bool,
}

impl Walk<'_> {
    /// Go over the menus once. Says whether that found something to matter
    /// that it did not go by, so that they must be gone over again.
    fn round(&mut self, spoken: [u8; 2]) -> bool {
        self.seen.clear();
        let start = |audio: Option<u16>| {
            let mut state = State::new(spoken);
            if let Some(audio) = audio {
                state.set_system(AUDIO, Value::Known(audio));
            }
            state
        };
        let players = [start(None), start(Some(0))];
        for state in &players {
            self.explore(None, state.clone(), Go::Enter(Domain::FirstPlay, 1, 1));
        }
        if self.waiting.is_empty() {
            // A disc that starts with nothing shows its title menu.
            for state in players {
                let from = Spot { domain: Domain::FirstPlay, chain: 1, cell: 1 };
                self.explore(None, state, Go::Link(from, Link::Menus(Menus::Manager(TITLE_MENU), None)));
            }
        }
        while let Some((landing, state)) = self.waiting.pop_front() {
            if (self.stop)() {
                self.cut.get_or_insert(Bound::Stopped);
            }
            if self.cut.is_some() {
                return false;
            }
            match landing {
                Landing::Page(spot) => self.press_all(spot, &state),
                Landing::Title(spot, _) => self.leave(spot, &state),
                Landing::Stands(_) => {}
            }
        }
        self.cut.is_none() && self.spread()
    }

    /// Take what matters back over the ways to where they start. Says whether
    /// more matters anywhere than this round went by.
    fn spread(&mut self) -> bool {
        let mut into: HashMap<Spot, Vec<(Spot, &[Places; PLACES])>> = HashMap::new();
        for ((from, to), sources) in &self.ways {
            into.entry(*to).or_default().push((*from, sources));
        }
        let mut changed: Vec<Spot> = self.matters.keys().copied().collect();
        // A place is added to a spot at most once, so this ends.
        while let Some(to) = changed.pop() {
            let wanted = self.matters.get(&to).copied().unwrap_or(0);
            for (from, sources) in into.get(&to).into_iter().flatten() {
                let needed = sources.iter().enumerate().filter(|(at, _)| wanted >> at & 1 == 1).fold(0, |needed, (_, from)| needed | from);
                let matters = self.matters.entry(*from).or_default();
                if needed & !*matters != 0 {
                    *matters |= needed;
                    changed.push(*from);
                }
            }
        }
        let grown = self.matters != self.known;
        self.known.clone_from(&self.matters);
        grown
    }

    /// Go on from `go`, and look at what comes up later.
    fn explore(&mut self, from: Option<Spot>, state: State, go: Go) {
        let ran = self.run(state, go, None);
        self.take(from, ran);
    }

    /// Keep what came up after `from`, unless it was there before with the
    /// same of what matters.
    fn take(&mut self, from: Option<Spot>, ran: Ran) {
        self.run_cut |= ran.cut;
        if let Some(from) = from {
            *self.matters.entry(from).or_default() |= ran.reads;
        }
        for (Path { mut state, .. }, landing) in ran.ends {
            let Ok(landing) = landing else { continue };
            let (Landing::Page(spot) | Landing::Title(spot, _)) = landing else { continue };
            // From here on these are up to whoever sits there.
            match landing {
                Landing::Title(..) => state.set_system(PART, Value::Unknown(Doubt::Position)),
                Landing::Page(_) | Landing::Stands(_) => state.set_system(BUTTON, Value::Unknown(Doubt::Selection)),
            }
            if let Some(from) = from {
                if self.ways.len() >= MAX_WAYS && !self.ways.contains_key(&(from, spot)) {
                    self.cut.get_or_insert(Bound::Ways);
                    return;
                }
                let sources = self.ways.entry((from, spot)).or_insert([0; PLACES]);
                sources.iter_mut().zip(state.sources()).for_each(|(known, new)| *known |= new);
            }
            let kept = state.kept(self.known.get(&spot).copied().unwrap_or(0));
            if self.seen.contains(&(spot, kept.clone())) {
                continue;
            }
            if self.visits >= MAX_VISITS {
                self.cut.get_or_insert(Bound::Visits);
                return;
            }
            self.visits += 1;
            self.seen.insert((spot, kept));
            self.waiting.push_back((landing, state));
        }
    }

    /// The cell at `spot`, and what it shows.
    fn page(&mut self, spot: Spot) -> Option<(Cell, Rc<Shown>)> {
        let cell = self.disc.chain(spot.domain, spot.chain)?.cell(spot.cell)?;
        Some((cell, self.disc.shown(spot.domain, cell)))
    }

    /// Press every button of the page, and leave it alone.
    fn press_all(&mut self, spot: Spot, state: &State) {
        let Some((cell, shown)) = self.page(spot) else { return };
        for (at, highlight) in shown.highlights.iter().enumerate() {
            let known = spot.cell == 1 && shown.as_first(at);
            for (number, (_, command)) in (1_u8..).zip(&highlight.buttons) {
                let ran = self.press(state.clone(), spot, number, command);
                if self.cut.is_some() {
                    return;
                }
                if known && let Some(tally) = self.found.get_mut(&(spot.domain, spot.chain, number.into())) {
                    tally.came = true;
                    tally.add(&ran, shown.whole);
                }
                self.take(Some(spot), ran);
            }
        }
        if cell.still != FOR_EVER {
            self.explore(Some(spot), state.clone(), Go::After(spot));
        }
    }

    /// Choose the button `number` of the page at `spot`, whose command that
    /// is.
    fn press(&mut self, mut state: State, spot: Spot, number: u8, command: &Command) -> Ran {
        state.choose(number);
        self.run(state, Go::Press(spot, *command), None)
    }

    /// Leave a title in the ways a player does.
    fn leave(&mut self, spot: Spot, state: &State) {
        let ran = self.run(state.clone(), Go::After(spot), Some((spot.domain, spot.chain)));
        self.take(Some(spot), ran);
        for menus in [Menus::Set { set: 0, title: 0, menu: ROOT_MENU }, Menus::Manager(TITLE_MENU)] {
            self.explore(Some(spot), state.clone(), Go::Link(spot, Link::Menus(menus, Some(spot.cell))));
        }
    }

    /// Run on from `go` until something comes up, on every way there is. A
    /// title that is the chain `through` is played through.
    fn run(&mut self, mut state: State, go: Go, through: Option<(Domain, u16)>) -> Ran {
        state.begin();
        let mut ran = Ran::default();
        let mut left = MAX_RUN_STEPS;
        let mut paths = vec![(Path { go, state, resumed: false, unread: false, passed: None }, None)];
        // Where it went both ways already, and how.
        let mut parted = HashSet::new();
        while let Some((mut path, mut decided)) = paths.pop() {
            // One earlier step of the path: when it is there again just as it
            // was, it goes round for ever and nothing comes up.
            let (mut mark, mut taken) = (path.clone(), 0_usize);
            let landing = loop {
                if left == 0 || self.cut.is_some() {
                    ran.cut = true;
                    return ran;
                }
                left -= 1;
                self.steps += 1;
                if self.steps >= MAX_STEPS {
                    self.cut = Some(Bound::Steps);
                } else if self.steps.is_multiple_of(1 << 12) && (self.stop)() {
                    self.cut = Some(Bound::Stopped);
                }
                match self.step(&mut path, decided.take(), through, &mut ran.reads) {
                    On::Go(go) => path.go = go,
                    On::Land(landing) => break Some(Ok(landing)),
                    On::Lost(Doubt::Nowhere) => break Some(path.passed.ok_or(Doubt::Nowhere)),
                    On::Lost(doubt) => break Some(Err(doubt)),
                    On::Either(why) => {
                        ran.either.get_or_insert(why);
                        if parted.insert(path.clone()) {
                            paths.push((path.clone(), Some(false)));
                            paths.push((path.clone(), Some(true)));
                        }
                        break None;
                    }
                }
                taken += 1;
                if path == mark {
                    break Some(Err(Doubt::Nowhere));
                }
                if taken.is_power_of_two() {
                    mark.clone_from(&path);
                }
            };
            if let Some(landing) = landing {
                ran.ends.push((path, landing));
            }
        }
        ran
    }

    /// One command or cell of `path`. When a comparison hangs on what is not
    /// known, it goes as `decided` or, without that, stays where it was.
    fn step(&mut self, path: &mut Path, decided: Option<bool>, through: Option<(Domain, u16)>, reads: &mut Places) -> On {
        const NOWHERE: On = On::Lost(Doubt::Nowhere);
        let state = &mut path.state;
        // The command `at` of a list, and where the list goes on after it.
        let mut obey = |commands: &[Command], at: usize| match commands.get(at) {
            None => Ok(None),
            Some(command) => state.run(command, decided, reads).map(|step| {
                Some(match step {
                    Step::Next => Ok(at + 1),
                    // One of no command ends the list.
                    Step::Line(line) => Ok(usize::from(line).checked_sub(1).unwrap_or(commands.len())),
                    Step::Break => Ok(commands.len()),
                    Step::Go(link) => Err(link),
                })
            }),
        };
        match path.go {
            Go::Press(spot, command) => match obey(&[command], 0) {
                Err(doubt) => On::Either(doubt),
                Ok(Some(Err(link))) => On::Go(Go::Link(spot, link)),
                Ok(Some(Ok(_)) | None) => On::Land(Landing::Page(spot)),
            },
            Go::Enter(domain, number, program) => {
                let Some(chain) = self.disc.chain(domain, number) else { return NOWHERE };
                if let Domain::Titles(_) = domain {
                    path.state.set_system(CHAIN, Value::Known(number));
                }
                On::Go(Go::Before(Spot { domain, chain: number, cell: chain.program(program.into()).unwrap_or(1) }, 0))
            }
            Go::Before(spot, at) => {
                let Some(chain) = self.disc.chain(spot.domain, spot.chain) else { return NOWHERE };
                match obey(&chain.pre, at) {
                    Err(doubt) => On::Either(doubt),
                    Ok(Some(Ok(at))) => On::Go(Go::Before(spot, at)),
                    Ok(Some(Err(link))) => On::Go(Go::Link(spot, link)),
                    Ok(None) if chain.cells.is_empty() => On::Go(Go::Tail(spot)),
                    Ok(None) => On::Go(Go::Play(spot)),
                }
            }
            Go::Play(spot) => {
                let Some(chain) = self.disc.chain(spot.domain, spot.chain) else { return NOWHERE };
                let Some(cell) = chain.cell(spot.cell) else { return On::Go(Go::Tail(spot)) };
                match spot.domain {
                    Domain::FirstPlay => {}
                    Domain::Titles(set) if through != Some((spot.domain, spot.chain)) => {
                        let name = match self.name(&path.state, set, spot, &chain, reads) {
                            Ok(name) => name,
                            Err(doubt) => return On::Lost(doubt),
                        };
                        let landing = Landing::Title(spot, name);
                        let stands = chain.still == FOR_EVER || chain.cells.iter().any(|cell| cell.still == FOR_EVER);
                        let leads_on = chain.next != 0 || !chain.post.is_empty() || !chain.after_cell.is_empty();
                        if chain.seconds >= PASSING_SECONDS || stands || !leads_on {
                            return On::Land(landing);
                        }
                        path.passed.get_or_insert(landing);
                    }
                    Domain::Titles(_) => {}
                    Domain::Manager | Domain::Menus(_) => {
                        let shown = self.disc.shown(spot.domain, cell);
                        if !shown.highlights.is_empty() {
                            return On::Land(Landing::Page(spot));
                        }
                        path.unread |= !shown.known(spot.cell);
                        if cell.still == FOR_EVER {
                            return On::Land(Landing::Stands(spot));
                        }
                    }
                }
                On::Go(Go::After(spot))
            }
            Go::After(spot) => {
                let Some(chain) = self.disc.chain(spot.domain, spot.chain) else { return NOWHERE };
                let command = chain.cell(spot.cell).and_then(|cell| usize::from(cell.command).checked_sub(1));
                match command.map(|command| obey(&chain.after_cell, command)) {
                    Some(Err(doubt)) => return On::Either(doubt),
                    Some(Ok(Some(Err(link)))) => return On::Go(Go::Link(spot, link)),
                    Some(Ok(Some(Ok(_)) | None)) | None => {}
                }
                On::Go(chain.after(spot.cell).map_or(Go::Tail(spot), |cell| Go::Play(Spot { cell, ..spot })))
            }
            Go::Tail(spot) => {
                let Some(chain) = self.disc.chain(spot.domain, spot.chain) else { return NOWHERE };
                match spot.domain {
                    _ if chain.still != FOR_EVER => On::Go(Go::Last(spot, 0)),
                    Domain::Manager | Domain::Menus(_) => On::Land(Landing::Stands(spot)),
                    Domain::FirstPlay | Domain::Titles(_) => NOWHERE,
                }
            }
            Go::Last(spot, at) => {
                let Some(chain) = self.disc.chain(spot.domain, spot.chain) else { return NOWHERE };
                match obey(&chain.post, at) {
                    Err(doubt) => On::Either(doubt),
                    Ok(Some(Ok(at))) => On::Go(Go::Last(spot, at)),
                    Ok(Some(Err(link))) => On::Go(Go::Link(spot, link)),
                    Ok(None) if chain.next != 0 => On::Go(Go::Enter(spot.domain, chain.next, 1)),
                    Ok(None) => NOWHERE,
                }
            }
            Go::Link(spot, link) => self.linked(path, spot, link, reads).map_or_else(On::Lost, On::Go),
        }
    }

    /// Where `link`, taken at `spot`, goes on.
    fn linked(&mut self, path: &mut Path, spot: Spot, link: Link, reads: &mut Places) -> Result<Go, Doubt> {
        let nowhere = Doubt::Nowhere;
        let state = &mut path.state;
        let Spot { domain, chain: number, cell } = spot;
        let chain = self.disc.chain(domain, number).ok_or(nowhere)?;
        let play = |cell: u8| Go::Play(Spot { cell, ..spot });
        let program = |program: usize| chain.program(program).map(play);
        let enter = |number: u16| if number == 0 { Err(nowhere) } else { Ok(Go::Enter(domain, number, 1)) };
        let of_set = match domain {
            Domain::Menus(set) | Domain::Titles(set) => Some(set),
            Domain::FirstPlay | Domain::Manager => None,
        };
        Ok(match link {
            Link::TopCell => play(cell),
            Link::NextCell => chain.after(cell).map_or(Go::Tail(spot), play),
            Link::PreviousCell => play(cell.saturating_sub(1).max(1)),
            Link::TopProgram => program(chain.program_of(cell)).unwrap_or(play(cell)),
            Link::NextProgram => program(chain.program_of(cell) + 1).unwrap_or(Go::Tail(spot)),
            Link::PreviousProgram => program((chain.program_of(cell) - 1).max(1)).unwrap_or(play(1)),
            Link::TopChain => enter(number)?,
            Link::NextChain => enter(chain.next)?,
            Link::PreviousChain => enter(chain.previous)?,
            Link::Up => enter(chain.up)?,
            Link::Tail => Go::Tail(spot),
            Link::Chain(number) => enter(number)?,
            Link::Program(wanted) => program(wanted.into()).ok_or(nowhere)?,
            Link::Cell(wanted) => chain.cell(wanted).map(|_| play(wanted)).ok_or(nowhere)?,
            Link::Exit => return Err(nowhere),
            Link::Resume => {
                path.resumed = true;
                match state.resume(reads) {
                    Left::Title { set, chain, cell } => Go::Play(Spot { domain: Domain::Titles(set), chain, cell }),
                    Left::Nothing => return Err(Doubt::Resume),
                    Left::Unknown => return Err(Doubt::Limit),
                }
            }
            Link::Title(title) => {
                let (set, title) = self.disc.title(title).ok_or(nowhere)?;
                self.start(state, set, title, 1)?
            }
            Link::SetTitle(title) => self.start(state, of_set.ok_or(nowhere)?, title, 1)?,
            Link::SetPart(title, part) => self.start(state, of_set.ok_or(nowhere)?, title, part)?,
            Link::Part(part) => match (domain, state.system(SET_TITLE, reads)) {
                (Domain::Titles(set), Value::Known(title)) => self.start(state, set, u8::try_from(title).map_err(|_| nowhere)?, part)?,
                (_, Value::Unknown(doubt)) => return Err(doubt),
                _ => return Err(nowhere),
            },
            Link::Menus(menus, call) => {
                if let (Some(call), Domain::Titles(set)) = (call, domain) {
                    state.leave(set, number, if call == 0 { cell } else { call });
                }
                match menus {
                    Menus::FirstPlay => Go::Enter(Domain::FirstPlay, 1, 1),
                    Menus::Manager(menu) => Go::Enter(Domain::Manager, self.disc.menu(Domain::Manager, menu).ok_or(nowhere)?, 1),
                    Menus::ManagerChain(number) => Go::Enter(Domain::Manager, number, 1),
                    Menus::Set { set, title, menu } => {
                        let set = if set == 0 { of_set.ok_or(nowhere)? } else { set };
                        if title != 0 {
                            state.set_system(SET_TITLE, Value::Known(title.into()));
                        }
                        Go::Enter(Domain::Menus(set), self.disc.menu(Domain::Menus(set), menu).ok_or(nowhere)?, 1)
                    }
                }
            }
        })
    }

    /// Start the title `title` of `set` at its chapter `part`.
    fn start(&mut self, state: &mut State, set: u8, title: u8, part: u16) -> Result<Go, Doubt> {
        let at = usize::from(part).checked_sub(1).ok_or(Doubt::Nowhere)?;
        let chapter = self.disc.chapters(set, title).get(at).copied().ok_or(Doubt::Nowhere)?;
        let number = self.disc.number(set, title).ok_or(Doubt::Nowhere)?;
        for (register, value) in [(TITLE, number), (SET_TITLE, title.into()), (PART, part)] {
            state.set_system(register, Value::Known(value));
        }
        Ok(Go::Enter(Domain::Titles(set), chapter.chain, chapter.program))
    }

    /// Which title and chapter `spot` is in: of the current title when it is
    /// one of its chains, else of the only one that has the chain.
    fn name(&mut self, state: &State, set: u8, spot: Spot, chain: &Chain, reads: &mut Places) -> Result<Name, Doubt> {
        let titles = self.disc.titles_of(set, spot.chain);
        let title = match titles[..] {
            // There may be titles past the bound of what is read.
            [] => Some(chain.entry & 0x7f).filter(|_| chain.entry & 0x80 != 0 && !self.disc.cut()),
            [only] => Some(only),
            _ => match state.system(SET_TITLE, reads) {
                Value::Known(title) => u8::try_from(title).ok().filter(|title| titles.contains(title)),
                Value::Unknown(doubt) => return Err(doubt),
            },
        };
        let title = title.ok_or(Doubt::Nowhere)?;
        let started = |part: &nav::Part| part.chain == spot.chain && chain.program(part.program.into()).is_some_and(|first| first <= spot.cell);
        let chapter = self.disc.chapters(set, title).iter().rposition(started).and_then(|at| u16::try_from(at + 1).ok());
        let title = self.disc.number(set, title).ok_or(Doubt::Nowhere)?;
        Ok(Name { title, chapter: chapter.filter(|chapter| *chapter > 1) })
    }

    /// What was found of the buttons of `menu`.
    fn said(mut self, menu: &DiscMenu, spoken: [u8; 2]) -> Walked {
        let number_of = |page: &mediaprobe::MenuPage| page.program_chain.as_ref().map(|chain| (chain.title_set, chain.number));
        // Of two pages of one chain the first is meant, as anywhere.
        let ids: HashMap<(u8, u16), u8> = menu.pages.iter().rev().filter_map(|page| Some((number_of(page)?, page.id))).collect();
        let mut walked = Walked { visits: self.visits, ..Walked::default() };
        // The one that kept ways from being seen.
        let cut = self.cut.or(self.disc.cut().then_some(Bound::Reading)).or(self.run_cut.then_some(Bound::RunSteps));
        walked.cuts.extend(cut.map(|cut| (cut, 0)));
        walked.cuts.extend(self.run_cut.then_some((Bound::RunSteps, 0)));
        let unknown = match cut {
            None | Some(Bound::Stopped) => None,
            Some(Bound::Visits | Bound::Ways | Bound::Steps | Bound::RunSteps | Bound::Reading) => {
                (self.cut, self.steps) = (None, 0);
                Some(State::unknown(spoken, self.disc.counters(machine::counter)))
            }
        };
        for page in &menu.pages {
            let (Some((set, _)), Some((domain, chain))) = (number_of(page), chain_of(page)) else { continue };
            walked.shapes.extend(self.disc.shape(set).map(|shape| (page.id, shape)));
            for button in &page.buttons {
                let Some(tally) = self.found.get(&(domain, chain, button.id)).copied().filter(|tally| tally.came) else { continue };
                let verdict = match (tally.verdict(), cut) {
                    (Err(Doubt::Limit), _) => Err((Doubt::Limit, Bound::RunSteps)),
                    (Err(doubt), _) => Err((doubt, Bound::RunSteps)),
                    (Ok(end), None) => Ok(end),
                    (Ok(_), Some(cut)) => {
                        let alone = unknown.as_ref().and_then(|unknown| self.alone(unknown, Spot { domain, chain, cell: 1 }, button.id));
                        alone.ok_or((Doubt::Limit, cut))
                    }
                };
                let outcome = match verdict {
                    Ok(end) => Outcome::Reached(target(end, &ids)),
                    Err((doubt, bound)) => {
                        if doubt == Doubt::Limit {
                            *walked.cuts.entry(bound).or_default() += 1;
                        }
                        Outcome::Unsure(doubt)
                    }
                };
                walked.buttons.insert((page.id, button.id), outcome);
            }
        }
        walked
    }

    /// Where the button `number` of the page at `spot` leads whatever the
    /// player holds, if that is one place.
    fn alone(&mut self, unknown: &State, spot: Spot, number: u16) -> Option<End> {
        let (_, shown) = self.page(spot)?;
        let number = u8::try_from(number).ok()?;
        let mut tally = Tally::default();
        for (_, highlight) in shown.highlights.iter().enumerate().filter(|(at, _)| shown.as_first(*at)) {
            let Some((_, command)) = highlight.buttons.get(usize::from(number).checked_sub(1)?) else { continue };
            let ran = self.press(unknown.clone(), spot, number, command);
            tally.add(&ran, shown.whole);
        }
        tally.verdict().ok()
    }
}

fn target(end: End, ids: &HashMap<(u8, u16), u8>) -> MenuTarget {
    match end {
        End::Title(Name { title, chapter }) => MenuTarget {
            kind: if chapter.is_some() { MenuTargetKind::Chapter } else { MenuTargetKind::Title },
            number: Some(title.into()),
            chapter: chapter.map(u32::from),
            ..MenuTarget::default()
        },
        End::Chain { set, chain } => match ids.get(&(set, chain)) {
            Some(id) => MenuTarget { kind: MenuTargetKind::Page, number: Some((*id).into()), ..MenuTarget::default() },
            None => MenuTarget { kind: MenuTargetKind::Menu, number: Some(chain.into()), title_set: Some(set), ..MenuTarget::default() },
        },
    }
}

const _: () = assert!(MAX_RUN_STEPS < MAX_STEPS);

#[cfg(test)]
#[path = "dvd_walk_tests.rs"]
mod tests;
