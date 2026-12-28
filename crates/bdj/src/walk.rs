//! Finds what a menu can play by trying the keys of the remote control on
//! every screen it shows.
//!
//! The walk starts the disc, waits until it rests, and then goes breadth
//! first: from each resting screen it presses each key on a copy of the run
//! and waits for the next rest. A screen that looks the same as one seen
//! before is not tried again.
//!
//! What it reports is those screens: what each shows, which of it is the
//! chosen item, and where each key leads from there. A playlist that fills
//! the screen on the way is recorded with the screens and keys that lead to
//! it. Whoever follows the steps of the screens, from the first one on, gets
//! to every playlist the way its paths say.
//!
//! Some menus sleep: they ignore keys for a while, or take the first one only
//! to wake up. A screen on which no key does anything is given time and one
//! more key. When that helps, the screen as it is from then on is another
//! screen of the map, since its keys do other things.

use crate::disc::{DiscTree, EntryKind};
use crate::draw::{Drawn, Item};
use crate::error::BdjError;
use crate::limits::Limits;
use crate::machine::Machine;
use crate::player::keys::RemoteKey;
use crate::record::{Detail, DiscSelected, EventKind, KeySelected, MissingMember, Rect, Refusal, RunEnd, StreamChoice, Usage};
use crate::vm::MS;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::rc::Rc;

/// How far a walk goes. `Limits` bounds each run in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalkLimits {
    /// Keys from the start to a screen.
    pub depth: usize,
    /// Different screens recorded. One found past them is not in the map, and
    /// its keys are not tried.
    pub screens: usize,
    /// Ways kept for one playlist; further ones are counted.
    pub paths_per_playlist: usize,
    /// Playlists kept of what one key played; further ones are counted.
    pub plays_per_step: usize,
    /// Drawn things kept of one screen, those on top first.
    pub labels: usize,
    /// Drawn things kept of all screens together. What a map holds grows
    /// with the screens found, about 100 bytes for each thing on them and
    /// what `label_bytes` counts.
    pub all_labels: usize,
    /// Bytes of texts, image names and the parts that are seen, of all
    /// screens together. The same text on many screens is held and counted
    /// once. `Limits::drawn_text_units` bounds a single text.
    pub label_bytes: u64,
    /// Instructions of all runs together.
    pub instructions: u64,
    /// Memory for runs kept to go on from. A screen past it is reached again
    /// from the start.
    pub snapshot_bytes: u64,
}

impl Default for WalkLimits {
    fn default() -> Self {
        WalkLimits {
            depth: 64,
            screens: 10_000,
            paths_per_playlist: 64,
            plays_per_step: 64,
            labels: 2_000,
            all_labels: 500_000,
            label_bytes: 64 << 20,
            instructions: 1_000_000_000_000,
            snapshot_bytes: 1 << 30,
        }
    }
}

/// Something the menu showed. `alpha` is how much of it covers what is below,
/// from 0 to 255: the alpha of the colour and of every draw on the way to the
/// screen together. The alpha channel of an image file is not in it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Label {
    Text {
        text: Rc<str>,
        /// Whether the menu drew more than `text`, which is then the start.
        is_cut: bool,
        /// The size of the font.
        size: i32,
        /// Red, green and blue from the third byte down.
        color: u32,
        alpha: u8,
    },
    /// Part of an image file. `name` is the file's path on the disc, such as
    /// `BDMV/JAR/00000/x.png`, or for a file in an archive the archive's path,
    /// `!/` and the path in it, such as `BDMV/JAR/00000.jar!/menu/x.png`.
    /// [`crate::image_resource`] gives its bytes. An image that is no file of
    /// the disc has a name that is the same for the same image, and no bytes.
    Image {
        name: Rc<str>,
        source: Rect,
        alpha: u8,
        /// Bits of red, green and blue, from the third byte down, that the
        /// menu flipped in every pixel of the file, as highlights do that are
        /// drawn in Java's XOR mode; 0 for none.
        xor: u32,
    },
    /// An area of one colour.
    Fill {
        /// Red, green and blue from the third byte down.
        color: u32,
        alpha: u8,
    },
}

/// A label and where it was on the screen.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Labelled {
    pub label: Label,
    /// Where all of it was drawn. An image's `source` is stretched onto it.
    pub place: Rect,
    /// The parts of `place` that show, at least one: what was erased or
    /// covered by something opaque since is in none. They do not overlap.
    /// A thing nothing cut has one part, which is `place` when none of it was
    /// drawn off the screen or outside the area it was limited to.
    pub seen: Vec<Rect>,
}

/// A playlist that filled the screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Played {
    pub playlist: u32,
    /// The title that was running.
    pub title: u16,
    pub play_item: Option<u32>,
    pub mark: Option<u32>,
    /// What it played with, as far as the disc had chosen when it came to
    /// rest. Two items of a menu may differ in nothing else.
    pub choice: StreamChoice,
    /// What of that the disc selected since the key was pressed.
    pub selected: KeySelected,
}

/// When a key is pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyWait {
    /// Once the disc came to rest.
    Rest,
    /// 30 seconds after that, and the next key 6 seconds later than it would
    /// be. This wakes a menu that sleeps.
    Long,
}

/// Where a key led.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyLed {
    /// The disc rests on the same screen. With nothing in
    /// [`MenuStep::plays`] the key did nothing.
    Stayed,
    /// To another screen, by its place in [`MenuMap::screens`]. A playlist
    /// can still run there: a screen without labels whose `playing` is what
    /// the key played is that playlist with no menu over it.
    Screen(usize),
    /// The menu slept and is awake now. What it shows is the same, but its
    /// keys do what the steps of this other screen say.
    Woke(usize),
    /// A film has the whole screen and nothing came over it. No key is tried
    /// there.
    Playback,
    /// Out of the menu to this title, which is not a Java title.
    OtherTitle(u16),
    /// The disc's program ended or failed; [`MenuMap::faults`] says how.
    Ended,
    /// To a screen that is not in the map, since that has
    /// [`WalkLimits::screens`] already.
    Unrecorded,
    /// The walk was cancelled before the disc came to rest.
    Cancelled,
}

/// What a key did on a screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuStep {
    pub key: RemoteKey,
    pub wait: KeyWait,
    /// The playlists it played, once each, in order. One that is also in
    /// [`MenuMap::startup`] or [`MenuMap::background`] need not be what the
    /// item is for.
    pub plays: Vec<Played>,
    /// Playlists it played beyond the ones kept.
    pub more_plays: usize,
    pub led: KeyLed,
}

/// Why not every key was tried on a screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Untried {
    /// It is [`WalkLimits::depth`] keys from the start. None was tried.
    Depth,
    /// The walk was out of [`WalkLimits::instructions`]. None was tried.
    Instructions,
    /// The walk was cancelled; `steps` has the keys tried until then.
    Cancelled,
    /// The keys that led to it led elsewhere when they were pressed again;
    /// [`WalkFaultKind::Strayed`] tells the same. None was tried.
    Strayed,
}

/// A screen the disc came to rest on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuScreen {
    /// Its size in pixels, which every place on it is in.
    pub width: i32,
    pub height: i32,
    /// The title that was running.
    pub title: u16,
    /// The playlist that ran behind it.
    pub playing: Option<u32>,
    /// What it showed, what lies on top last. Empty when it showed nothing.
    pub labels: Vec<Labelled>,
    /// Things it showed that are not in `labels`, all of them below those.
    /// When this is not 0 the screen is known in part only.
    pub more_labels: usize,
    /// Which of `labels` belong to the chosen item, by their places there:
    /// those that no screen an arrow key away has. Empty when none tells, when
    /// `more_labels` is not 0 and when the walk was cancelled. Screens with
    /// `more_labels` are not compared with either.
    pub highlighted: Vec<usize>,
    /// What each key tried on it did, in the order they were tried, each key
    /// once.
    pub steps: Vec<MenuStep>,
    /// `None` when every key was tried.
    pub untried: Option<Untried>,
}

/// A key pressed on a screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MenuKey {
    /// The screen's place in [`MenuMap::screens`].
    pub screen: usize,
    pub key: RemoteKey,
    pub wait: KeyWait,
}

/// One way to a playlist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuPath {
    /// The keys pressed and where, from the first screen on. Each is a step
    /// of its screen that led to the screen of the next one.
    pub keys: Vec<MenuKey>,
    /// The title that was running.
    pub title: u16,
    pub play_item: Option<u32>,
    pub mark: Option<u32>,
    /// The playlists the same key played before this one.
    pub before: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuPlayList {
    pub playlist: u32,
    pub duration_ns: u64,
    /// The shortest first.
    pub paths: Vec<MenuPath>,
    /// Ways found beyond the ones kept.
    pub more_paths: usize,
}

/// What went wrong on a path.
#[derive(Clone, Debug, PartialEq)]
pub enum WalkFaultKind {
    /// The run ended.
    Ended(RunEnd),
    /// The path led to this screen once and elsewhere when its keys were
    /// pressed again, so the keys of the screen were not tried.
    Strayed { screen: usize },
}

/// A path on which something went wrong.
#[derive(Clone, Debug, PartialEq)]
pub struct WalkFault {
    pub keys: Vec<RemoteKey>,
    pub kind: WalkFaultKind,
}

/// Why a walk stopped before it had tried everything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WalkStop {
    Depth,
    Screens,
    Instructions,
    /// The caller asked for it. This takes the place of any other reason.
    Cancelled,
}

/// What a disc's menu can play.
#[derive(Clone, Debug, PartialEq)]
pub struct MenuMap {
    /// Playlists a key led to, by number.
    pub playlists: Vec<MenuPlayList>,
    /// Every playlist the disc started by itself before the first key, once
    /// each, in order.
    ///
    /// Whatever a step plays that is in here or in `background` runs without
    /// that key too, so these two lists tell what to leave out of an item. No
    /// length is needed for it. They have what the walk saw: when it
    /// was cancelled before the first screen, or a menu changes what runs
    /// behind it later than the walk waited, a playlist can be missing.
    pub startup: Vec<u32>,
    /// Playlists that ran behind a menu, by number: one that went on when
    /// the disc rested on a screen that shows something, or that the menu
    /// covered from its start. They are in here even when they are in
    /// `playlists` or `startup`, such as a loop that starts before its menu
    /// shows. A film with a pop-up menu over it is not one of them.
    ///
    /// A playlist that was started and at once replaced is here as well when
    /// it is in neither of the other two.
    pub background: Vec<u32>,
    /// Playlists of the disc the walk never saw.
    pub unreached: Vec<u32>,
    /// Titles a menu led to that are not Java titles.
    pub other_titles: Vec<u16>,
    pub faults: Vec<WalkFault>,
    /// The limit the walk reached. When it is `None` every screen was found,
    /// but for those behind a screen whose `untried` is
    /// [`Untried::Strayed`].
    pub stopped: Option<WalkStop>,
    /// The different screens found; the first is the one the disc starts
    /// with.
    pub screens: Vec<MenuScreen>,
    /// Screens whose `untried` is not `None`.
    pub untried: usize,
    /// Keys tried.
    pub tries: usize,
    pub missing: Vec<MissingMember>,
    pub refused: Vec<(Refusal, u64)>,
    /// Of all runs together; the peak and the counts of the largest.
    pub usage: Usage,
}

/// How often the state is looked at while waiting.
const LOOK: u64 = 100 * MS;
/// How long a screen stays the same to count as resting.
const QUIET_ARROW: u64 = 1_000 * MS;
const QUIET_KEY: u64 = 2_500 * MS;
const QUIET_TITLE: u64 = 6_000 * MS;
/// How long an empty screen may be before nothing is expected to come.
const QUIET_BLANK: u64 = 30_000 * MS;
/// How long a film runs before nothing is expected to come over it.
const QUIET_FILM: u64 = 10_000 * MS;
/// How long an empty screen waits before playback is moved on.
const QUIET_HURRY: u64 = 5_000 * MS;
/// A screen that never stops moving counts as resting after this.
const RESTLESS: u64 = 20_000 * MS;
/// The longest wait for a rest.
const PATIENCE: u64 = 3_600_000 * MS;
/// A playlist this long is a film, not a step on the way to a menu.
const FILM: u64 = 600_000 * MS;
/// How long a playlist fills an empty screen to count as played.
const WATCHED: u64 = 1_500 * MS;
/// Screens an arrow key away that a screen is compared with.
const NEAR: usize = 64;
/// Starts of one playlist without a key that make it a loop.
const LOOPED: usize = 3;

const TOP_MENU: u16 = 0;

const ARROWS: [RemoteKey; 4] = [RemoteKey::Right, RemoteKey::Down, RemoteKey::Left, RemoteKey::Up];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rest {
    /// The menu shows something.
    Screen,
    /// Nothing is shown and nothing comes.
    Blank,
    /// A long playlist has the whole screen.
    Film,
    Over,
    /// The caller wants the walk to end; the disc did not come to rest.
    Cancelled,
}

/// A playlist seen while waiting for a rest.
#[derive(Clone, Debug)]
struct Seen {
    playlist: u32,
    title: u16,
    play_item: Option<u32>,
    mark: Option<u32>,
    choice: StreamChoice,
    by_disc: DiscSelected,
    /// Whether it still plays, so that a choice made now is for it.
    plays_on: bool,
    /// It filled the screen for a while.
    watched: bool,
    /// Something was shown over it for a while.
    covered: bool,
    /// It ran on behind the screen the disc came to rest on.
    rested: bool,
}

impl Seen {
    /// Whether it ran behind a menu. A menu may stay for a moment over the
    /// film it starts, so what was also watched only counts at rest.
    fn is_behind(&self) -> bool {
        self.rested || (self.covered && !self.watched)
    }
}

struct Settled {
    rest: Rest,
    seen: Vec<Seen>,
    /// The look before any time passed.
    before: Look,
    /// The streams and the angle in force then.
    in_force: StreamChoice,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Look {
    screen: u64,
    title: u16,
    playlist: Option<u32>,
}

fn look(machine: &Machine) -> Look {
    let vm = machine.vm();
    let (width, height) = vm.player.object.size();
    Look { screen: vm.player.screen.fingerprint(width, height), title: vm.player.title, playlist: machine.playing().map(|playing| playing.playlist) }
}

/// The look after some time; the screen is only hashed when it was drawn on.
fn next_look(machine: &Machine, last: Look, drawn: u64) -> Look {
    let player = &machine.vm().player;
    if player.screen.changes() != drawn {
        return look(machine);
    }
    Look { screen: last.screen, title: player.title, playlist: machine.playing().map(|playing| playing.playlist) }
}

/// Asks whether the walk is to end.
type Stop<'a> = &'a dyn Fn() -> bool;

/// Lets time pass, and asks in between whether to stop. False when stopped.
fn wait(machine: &mut Machine, time: u64, stop: Stop) -> bool {
    let until = machine.vm().now.saturating_add(time);
    while !machine.is_over() && machine.vm().now < until {
        if stop() {
            return false;
        }
        machine.run_for(LOOK.min(until.saturating_sub(machine.vm().now)));
    }
    true
}

/// Lets the disc run until it rests. `stop` is asked before each look, which
/// is at most 20 million instructions after the last.
fn settle(machine: &mut Machine, after: Option<RemoteKey>, stop: Stop) -> Settled {
    let start = machine.vm().now;
    let mut seen: Vec<Seen> = Vec::new();
    // The events before are of earlier keys.
    let mut read = machine.events().len();
    let mut title = machine.vm().player.title;
    let mut is_new_title = after.is_none();
    let before = look(machine);
    let in_force = machine.vm().player.choice();
    let mut last = before;
    let mut drawn = machine.vm().player.screen.changes();
    let mut changed = start;
    let mut blank_since: Option<u64> = None;
    let mut shown_since: Option<u64> = None;
    let rest = loop {
        if stop() {
            break Rest::Cancelled;
        }
        machine.run_for(LOOK);
        let now = machine.vm().now;
        for event in machine.events().iter().skip(read) {
            match &event.kind {
                EventKind::TitleSelected { title: next } => {
                    title = *next;
                    is_new_title = true;
                    changed = now;
                }
                EventKind::PlayListSelected(selection) => {
                    seen.push(Seen {
                        playlist: selection.playlist,
                        title,
                        play_item: selection.play_item,
                        mark: selection.mark,
                        choice: selection.choice,
                        by_disc: selection.by_disc,
                        plays_on: true,
                        watched: false,
                        covered: false,
                        rested: false,
                    });
                    blank_since = None;
                    shown_since = None;
                    changed = now;
                }
                EventKind::PlayListEnded { .. } => {
                    if let Some(last) = seen.last_mut() {
                        last.plays_on = false;
                    }
                }
                EventKind::StreamSelected { stream, number, shown, is_named } => {
                    if let Some(last) = seen.last_mut().filter(|last| last.plays_on) {
                        last.choice.select(*stream, *number, *shown);
                        if *is_named {
                            last.by_disc.set(*stream, true);
                        }
                    }
                }
                EventKind::AngleSelected { angle } => {
                    if let Some(last) = seen.last_mut().filter(|last| last.plays_on) {
                        last.choice.angle = *angle;
                    }
                }
                EventKind::RegisterWritten { .. }
                | EventKind::KeyPressed { .. }
                | EventKind::TextDrawn { .. }
                | EventKind::ImageDrawn { .. }
                | EventKind::Refused(_)
                | EventKind::UncaughtException { .. } => {}
            }
        }
        read = machine.events().len();
        if machine.is_over() {
            break Rest::Over;
        }
        let current = next_look(machine, last, drawn);
        drawn = machine.vm().player.screen.changes();
        if current != last {
            last = current;
            changed = now;
        }
        let quiet = now - changed;
        let waited = now - start;
        let playing = machine.playing();
        if machine.vm().player.screen.is_blank() {
            shown_since = None;
            let since = *blank_since.get_or_insert(now);
            if let Some(playing) = &playing
                && now - since >= WATCHED
                && let Some(last) = seen.last_mut()
                && last.playlist == playing.playlist
            {
                last.watched = true;
            }
            let starts = playing.map(|playing| seen.iter().filter(|other| other.playlist == playing.playlist).count()).unwrap_or(0);
            if starts >= LOOPED && waited >= QUIET_BLANK {
                break Rest::Blank;
            }
            // A menu can loop over hours too, and take its time to show.
            if quiet >= QUIET_FILM && title != TOP_MENU && playing.is_some_and(|playing| playing.duration >= FILM) {
                break Rest::Film;
            }
            if quiet >= QUIET_BLANK {
                break Rest::Blank;
            }
            if quiet >= QUIET_HURRY && playing.is_some_and(|playing| playing.duration < FILM && !playing.held) {
                machine.hurry();
            }
        } else {
            blank_since = None;
            let since = *shown_since.get_or_insert(now);
            let running = seen.last_mut().filter(|last| playing.is_some_and(|playing| playing.playlist == last.playlist));
            let enough = match after {
                _ if is_new_title => QUIET_TITLE,
                Some(key) if ARROWS.contains(&key) => QUIET_ARROW,
                Some(_) | None => QUIET_KEY,
            };
            if !machine.is_changing() && (quiet >= enough || (waited >= RESTLESS && !is_new_title) || waited >= RESTLESS + QUIET_BLANK) {
                if let Some(running) = running {
                    running.rested = true;
                }
                break Rest::Screen;
            }
            if let Some(running) = running
                && now - since >= WATCHED
            {
                running.covered = true;
            }
        }
        if waited >= PATIENCE {
            break Rest::Blank;
        }
    };
    Settled { rest, seen, before, in_force }
}

/// Presses a key as `wait` says and lets the disc run until it rests.
fn press(machine: &mut Machine, key: RemoteKey, when: KeyWait, stop: Stop) -> Settled {
    let is_late = match when {
        KeyWait::Rest => false,
        KeyWait::Long => true,
    };
    if is_late && !wait(machine, QUIET_BLANK, stop) {
        return Settled { rest: Rest::Cancelled, seen: Vec::new(), before: look(machine), in_force: machine.vm().player.choice() };
    }
    machine.press(key);
    let mut settled = settle(machine, Some(key), stop);
    if is_late && settled.rest != Rest::Cancelled {
        if !wait(machine, QUIET_TITLE, stop) {
            settled.rest = Rest::Cancelled;
        } else if machine.is_over() {
            settled.rest = Rest::Over;
        }
    }
    settled
}

/// The chosen item of a screen that shows `shown`: what is left of it once
/// the things every screen in `near`, one arrow key away, also has are taken
/// out. An item next to it looks chosen on one of those and plain on the
/// others, so each takes out more. One that would leave nothing is another
/// kind of screen and says nothing. A thing cut by another one around it is
/// the same thing, so the parts that show do not count.
///
/// Things are numbers here, in order in `near`.
fn chosen(shown: &[u32], near: &[&[u32]]) -> Vec<usize> {
    let mut left: Vec<(usize, u32)> = shown.iter().copied().enumerate().collect();
    for other in near {
        let only: Vec<(usize, u32)> = left.iter().copied().filter(|(_, thing)| other.binary_search(thing).is_err()).collect();
        if !only.is_empty() {
            left = only;
        }
    }
    if left.len() < shown.len() { left.into_iter().map(|(at, _)| at).collect() } else { Vec::new() }
}

/// The screens an arrow key leads to from each screen, and those one leads
/// here from; the former first when there are more than [`NEAR`].
fn neighbours(screens: &[MenuScreen]) -> Vec<BTreeSet<usize>> {
    let mut edges: Vec<(usize, usize)> = Vec::new();
    for (at, screen) in screens.iter().enumerate() {
        for step in &screen.steps {
            if let KeyLed::Screen(to) = step.led
                && ARROWS.contains(&step.key)
            {
                edges.push((at, to));
            }
        }
    }
    let mut near: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); screens.len()];
    for (at, other) in edges.iter().copied().chain(edges.iter().map(|(from, to)| (*to, *from))) {
        if let Some(near) = near.get_mut(at)
            && near.len() < NEAR
        {
            near.insert(other);
        }
    }
    near
}

/// Finds the chosen item of every screen, from those an arrow key away.
/// `None` when told to stop.
///
/// Each thing is hashed once and is a number from then on. The numbers take
/// as much as there are labels, which `WalkLimits::all_labels` bounds.
fn choose(screens: &[MenuScreen], stop: Stop) -> Option<Vec<Vec<usize>>> {
    let mut numbers: HashMap<(&Label, Rect), u32> = HashMap::new();
    let mut things: Vec<Vec<u32>> = Vec::new();
    let mut sorted: Vec<Vec<u32>> = Vec::new();
    for screen in screens {
        if stop() {
            return None;
        }
        // What is known in part would look different by what is missing.
        let labels = if screen.more_labels == 0 { screen.labels.as_slice() } else { &[] };
        let mut all = Vec::new();
        for Labelled { label, place, .. } in labels {
            let next = u32::try_from(numbers.len()).unwrap_or(u32::MAX);
            all.push(*numbers.entry((label, *place)).or_insert(next));
        }
        let mut in_order = all.clone();
        in_order.sort_unstable();
        things.push(all);
        sorted.push(in_order);
    }
    let mut found: Vec<Vec<usize>> = Vec::new();
    for (shown, near) in things.iter().zip(neighbours(screens)) {
        if stop() {
            return None;
        }
        let near: Vec<&[u32]> = near.iter().filter_map(|other| sorted.get(*other)).filter(|other| !other.is_empty()).map(Vec::as_slice).collect();
        found.push(chosen(shown, &near));
    }
    // A screen that slept shows what it does once it is awake.
    for (at, screen) in screens.iter().enumerate() {
        for step in &screen.steps {
            if let KeyLed::Woke(awake) = step.led
                && things.get(at) == things.get(awake)
                && let Some(same) = found.get(awake).cloned()
                && let Some(found) = found.get_mut(at)
            {
                *found = same;
            }
        }
    }
    Some(found)
}

/// A resting point still to be tried. `machine` is `None` when the point is
/// reached again from the start.
struct Point {
    screen: usize,
    look: Look,
    keys: Vec<MenuKey>,
    machine: Option<Machine>,
}

struct Walk<'a> {
    limits: WalkLimits,
    stop: Stop<'a>,
    root: Machine,
    queue: VecDeque<Point>,
    kept_bytes: u64,
    /// The screen of each look. One found asleep is taken out, so that its
    /// look is another screen when the disc comes back to it.
    known: HashMap<Look, usize>,
    /// Looks taken out of `known`, each once.
    woken: HashSet<Look>,
    screens: Vec<MenuScreen>,
    /// Labels the screens hold together.
    labels: usize,
    /// What `WalkLimits::label_bytes` counts.
    label_bytes: u64,
    /// Every text and image name in the labels.
    names: HashSet<Rc<str>>,
    found: BTreeMap<u32, MenuPlayList>,
    background: BTreeSet<u32>,
    /// Every playlist started after a key.
    started: BTreeSet<u32>,
    other_titles: BTreeSet<u16>,
    faults: Vec<WalkFault>,
    stopped: Option<WalkStop>,
    tries: usize,
    usage: Usage,
    missing: BTreeMap<(String, String), u64>,
    refused: BTreeMap<Refusal, u64>,
}

/// Memory a copy of a run takes on its own.
fn weight(machine: &Machine) -> u64 {
    machine.vm().heap.copied_bytes().saturating_add(machine.vm().player.screen.bytes() as u64).saturating_add(1 << 20)
}

/// What one key did.
struct Pressed {
    machine: Machine,
    /// The keys from the start, this one included.
    keys: Vec<MenuKey>,
    settled: Settled,
    plays: Vec<Played>,
    more_plays: usize,
}

impl<'a> Walk<'a> {
    fn new(root: Machine, limits: &WalkLimits, stop: Stop<'a>) -> Self {
        Walk {
            limits: limits.clone(),
            stop,
            root,
            queue: VecDeque::new(),
            kept_bytes: 0,
            known: HashMap::new(),
            woken: HashSet::new(),
            screens: Vec::new(),
            labels: 0,
            label_bytes: 0,
            names: HashSet::new(),
            found: BTreeMap::new(),
            background: BTreeSet::new(),
            started: BTreeSet::new(),
            other_titles: BTreeSet::new(),
            faults: Vec::new(),
            stopped: None,
            tries: 0,
            usage: Usage::default(),
            missing: BTreeMap::new(),
            refused: BTreeMap::new(),
        }
    }

    /// Adds what a run did since `before`.
    fn account(&mut self, before: u64, machine: &Machine) {
        let usage = machine.usage();
        self.usage.instructions = self.usage.instructions.saturating_add(usage.instructions.saturating_sub(before));
        self.usage.virtual_time_ns = self.usage.virtual_time_ns.max(usage.virtual_time_ns);
        self.usage.peak_heap_bytes = self.usage.peak_heap_bytes.max(usage.peak_heap_bytes);
        self.usage.collections = self.usage.collections.max(usage.collections);
        self.usage.classes = self.usage.classes.max(usage.classes);
        self.usage.disc_bytes = self.usage.disc_bytes.max(usage.disc_bytes);
        for member in machine.vm().record.missing_members() {
            let count = self.missing.entry((member.class, member.member)).or_default();
            *count = (*count).max(member.count);
        }
        for (refusal, times) in machine.vm().record.refusals() {
            let count = self.refused.entry(refusal).or_default();
            *count = (*count).max(times);
        }
    }

    /// A text or name for a label, shared with the labels that have the same.
    /// `None` when there is no room for it and `more` bytes.
    fn share(&mut self, name: Option<&Rc<str>>, more: u64) -> Option<Rc<str>> {
        let known = name.and_then(|name| self.names.get(name)).cloned();
        let new = if known.is_none() { name } else { None };
        let bytes = self.label_bytes.saturating_add(more).saturating_add(new.map_or(0, |name| name.len() as u64));
        if bytes > self.limits.label_bytes {
            return None;
        }
        self.label_bytes = bytes;
        if let Some(new) = new {
            self.names.insert(new.clone());
        }
        Some(known.or_else(|| new.cloned()).unwrap_or_default())
    }

    /// One thing on the screen, from the parts of it that show.
    fn label(&mut self, parts: &[Item]) -> Option<Labelled> {
        let first = parts.first()?;
        let more = (size_of::<Rect>() * parts.len()) as u64;
        let label = match &*first.drawn {
            Drawn::Text { text, rest, size, color } => {
                Label::Text { text: self.share(Some(text), more)?, is_cut: rest.is_some(), size: *size, color: color.rgb, alpha: color.alpha }
            }
            Drawn::Image { name, source, alpha, xor } => Label::Image { name: self.share(Some(name), more)?, source: *source, alpha: *alpha, xor: *xor },
            Drawn::Fill { color } => {
                self.share(None, more)?;
                Label::Fill { color: color.rgb, alpha: color.alpha }
            }
        };
        Some(Labelled { label, place: first.place, seen: parts.iter().map(|part| part.seen).collect() })
    }

    /// What is on the screen as far as the limits allow, from the top down,
    /// and how many more things there are. Buttons and marks lie on top, so
    /// what is left out is the background.
    fn labels_of(&mut self, machine: &Machine) -> (Vec<Labelled>, usize) {
        let surface = &machine.vm().player.screen;
        let most = self.limits.labels.min(self.limits.all_labels.saturating_sub(self.labels));
        let mut kept: Vec<Labelled> = Vec::new();
        let mut more = 0usize;
        for parts in surface.items().chunk_by(Item::is_part_of).rev() {
            let label = if more == 0 && kept.len() < most { self.label(parts) } else { None };
            match label {
                Some(label) => kept.push(label),
                None => more = more.saturating_add(1),
            }
        }
        kept.reverse();
        self.labels = self.labels.saturating_add(kept.len());
        (kept, more.saturating_add(surface.dropped()))
    }

    /// Adds the screen a run rests on. `None` when there are enough.
    fn add_screen(&mut self, machine: &Machine, look: Look) -> Option<usize> {
        let at = self.screens.len();
        if at >= self.limits.screens {
            self.stopped.get_or_insert(WalkStop::Screens);
            return None;
        }
        self.known.insert(look, at);
        let (labels, more_labels) = self.labels_of(machine);
        let (width, height) = machine.vm().player.object.size();
        self.screens.push(MenuScreen {
            width,
            height,
            title: look.title,
            playing: look.playlist,
            labels,
            more_labels,
            highlighted: Vec::new(),
            steps: Vec::new(),
            untried: None,
        });
        Some(at)
    }

    fn push(&mut self, screen: usize, look: Look, keys: Vec<MenuKey>, machine: Machine) {
        let weight = weight(&machine);
        let is_kept = self.kept_bytes.saturating_add(weight) <= self.limits.snapshot_bytes;
        if is_kept {
            self.kept_bytes += weight;
        }
        self.queue.push_back(Point { screen, look, keys, machine: is_kept.then_some(machine) });
    }

    fn is_cancelled(&self) -> bool {
        self.stopped == Some(WalkStop::Cancelled)
    }

    fn leave_untried(&mut self, screen: usize, why: Untried) {
        if let Some(screen) = self.screens.get_mut(screen) {
            screen.untried = Some(why);
        }
    }

    /// Gives up what was still to be tried.
    fn leave_queue(&mut self, why: Untried) {
        for point in std::mem::take(&mut self.queue) {
            self.leave_untried(point.screen, why);
        }
    }

    /// The run at a point, made again from the start when it was not kept.
    /// `None` when the walk was cancelled on the way, or the keys now lead to
    /// something that looks different: what its keys do is not what those of
    /// this screen do.
    fn resume(&mut self, point: &mut Point) -> Option<Machine> {
        if let Some(machine) = point.machine.take() {
            self.kept_bytes = self.kept_bytes.saturating_sub(weight(&machine));
            return Some(machine);
        }
        let mut machine = self.root.clone();
        let before = machine.usage().instructions;
        for MenuKey { key, wait, .. } in &point.keys {
            if press(&mut machine, *key, *wait, self.stop).rest == Rest::Cancelled {
                self.stopped = Some(WalkStop::Cancelled);
                break;
            }
        }
        self.account(before, &machine);
        if self.is_cancelled() {
            self.leave_untried(point.screen, Untried::Cancelled);
            return None;
        }
        if look(&machine) != point.look {
            self.leave_untried(point.screen, Untried::Strayed);
            let keys = point.keys.iter().map(|key| key.key).collect();
            self.faults.push(WalkFault { keys, kind: WalkFaultKind::Strayed { screen: point.screen } });
            return None;
        }
        Some(machine)
    }

    /// Presses a key on a copy of a run, `keys` from the start and on
    /// `screen`, and records what it played and how it ended.
    fn try_key(&mut self, from: &Machine, screen: usize, keys: &[MenuKey], key: RemoteKey, wait: KeyWait) -> Pressed {
        self.tries += 1;
        let mut machine = from.clone();
        let before = machine.usage().instructions;
        let heard = machine.events().len();
        let mut settled = press(&mut machine, key, wait, self.stop);
        self.account(before, &machine);
        if settled.rest == Rest::Cancelled {
            self.stopped = Some(WalkStop::Cancelled);
            self.leave_untried(screen, Untried::Cancelled);
            // What was not watched yet might still have been.
            settled.seen.retain(|seen| seen.watched);
        } else {
            for event in machine.events().iter().skip(heard) {
                if let EventKind::PlayListSelected(selection) = &event.kind {
                    self.started.insert(selection.playlist);
                }
            }
        }
        let mut keys = keys.to_vec();
        keys.push(MenuKey { screen, key, wait });
        self.note_end(machine.end(), &keys);
        let (plays, more_plays) = self.note(&mut machine, &keys, &settled);
        Pressed { machine, keys, settled, plays, more_plays }
    }

    fn note_end(&mut self, end: RunEnd, keys: &[MenuKey]) {
        match end {
            RunEnd::Idle => {}
            RunEnd::LeftJava { title, .. } => {
                self.other_titles.insert(title);
            }
            end @ (RunEnd::UncaughtException { .. } | RunEnd::Finished | RunEnd::Failed(_)) => {
                self.faults.push(WalkFault { keys: keys.iter().map(|key| key.key).collect(), kind: WalkFaultKind::Ended(end) });
            }
        }
    }

    /// Adds a step to a screen. A key pressed later than before replaces what
    /// it did then.
    fn record(&mut self, screen: usize, step: MenuStep) {
        let Some(steps) = self.screens.get_mut(screen).map(|screen| &mut screen.steps) else { return };
        match steps.iter_mut().find(|known| known.key == step.key) {
            Some(known) => *known = step,
            None => steps.push(step),
        }
    }

    /// Tries a key on a screen and records what it did. True when it did
    /// anything: the disc rests elsewhere or played something.
    fn attempt(&mut self, from: &Machine, screen: usize, keys: &[MenuKey], key: RemoteKey) -> bool {
        let wait = KeyWait::Rest;
        let Pressed { machine, keys, settled, plays, more_plays } = self.try_key(from, screen, keys, key, wait);
        let led = self.lead(machine, screen, keys, settled.rest);
        let is_useful = led != KeyLed::Stayed || !plays.is_empty();
        self.record(screen, MenuStep { key, wait, plays, more_plays, led });
        is_useful
    }

    /// Notes what ran behind a menu, and gives what a key played.
    fn note(&mut self, machine: &mut Machine, keys: &[MenuKey], settled: &Settled) -> (Vec<Played>, usize) {
        let mut plays: Vec<Played> = Vec::new();
        let mut more_plays = 0;
        let mut played: BTreeSet<u32> = BTreeSet::new();
        self.background.extend(settled.seen.iter().filter(|seen| seen.is_behind()).map(|seen| seen.playlist));
        for seen in settled.seen.iter().filter(|seen| seen.watched) {
            if !played.insert(seen.playlist) {
                continue;
            }
            let duration_ns = machine.playlist_duration(seen.playlist);
            let list =
                self.found.entry(seen.playlist).or_insert_with(|| MenuPlayList { playlist: seen.playlist, duration_ns, paths: Vec::new(), more_paths: 0 });
            let is_kept = plays.len() < self.limits.plays_per_step;
            if is_kept && list.paths.len() < self.limits.paths_per_playlist {
                list.paths.push(MenuPath {
                    keys: keys.to_vec(),
                    title: seen.title,
                    play_item: seen.play_item,
                    mark: seen.mark,
                    before: plays.iter().map(|played| played.playlist).collect(),
                });
            } else {
                list.more_paths += 1;
            }
            if is_kept {
                plays.push(Played {
                    playlist: seen.playlist,
                    title: seen.title,
                    play_item: seen.play_item,
                    mark: seen.mark,
                    choice: seen.choice,
                    selected: KeySelected::between(&settled.in_force, &seen.choice, seen.by_disc),
                });
            } else {
                more_plays += 1;
            }
        }
        (plays, more_plays)
    }

    /// Where a key pressed on `screen` led. A screen that was not seen before
    /// is queued to be tried.
    fn lead(&mut self, machine: Machine, screen: usize, keys: Vec<MenuKey>, rest: Rest) -> KeyLed {
        match rest {
            Rest::Cancelled => return KeyLed::Cancelled,
            Rest::Film => return KeyLed::Playback,
            Rest::Over => {
                return match machine.end() {
                    RunEnd::LeftJava { title, .. } => KeyLed::OtherTitle(title),
                    RunEnd::Idle | RunEnd::UncaughtException { .. } | RunEnd::Finished | RunEnd::Failed(_) => KeyLed::Ended,
                };
            }
            Rest::Screen | Rest::Blank => {}
        }
        let look = look(&machine);
        if let Some(known) = self.known.get(&look) {
            return if *known == screen { KeyLed::Stayed } else { KeyLed::Screen(*known) };
        }
        let Some(new) = self.add_screen(&machine, look) else { return KeyLed::Unrecorded };
        if keys.len() >= self.limits.depth {
            self.stopped.get_or_insert(WalkStop::Depth);
            self.leave_untried(new, Untried::Depth);
        } else {
            self.push(new, look, keys, machine);
        }
        KeyLed::Screen(new)
    }

    /// Tries every key on a screen, or those before the walk is cancelled.
    /// True when any did something.
    fn try_keys(&mut self, from: &Machine, screen: usize, keys: &[MenuKey]) -> bool {
        // An empty screen may have a menu that only the pop-up key shows.
        let is_empty = from.vm().player.screen.is_blank();
        let mut is_useful = false;
        for key in ARROWS.into_iter().chain([RemoteKey::Enter]).chain(is_empty.then_some(RemoteKey::Popup)) {
            is_useful |= self.attempt(from, screen, keys, key);
            if self.is_cancelled() {
                break;
            }
        }
        is_useful
    }

    fn expand(&mut self, mut point: Point) {
        let Some(from) = self.resume(&mut point) else { return };
        if !self.try_keys(&from, point.screen, &point.keys) && !self.is_cancelled() {
            self.wake(&from, point);
        }
    }

    /// Tries a screen on which no key did anything once more. Some menus take
    /// the first key only to wake up, or take keys late.
    fn wake(&mut self, from: &Machine, point: Point) {
        let Point { screen, look: asleep, keys, .. } = point;
        let (key, wait) = (RemoteKey::Right, KeyWait::Long);
        let Pressed { machine, keys, settled, plays, more_plays } = self.try_key(from, screen, &keys, key, wait);
        let is_resting = match settled.rest {
            Rest::Cancelled => {
                if !plays.is_empty() {
                    self.record(screen, MenuStep { key, wait, plays, more_plays, led: KeyLed::Cancelled });
                }
                return;
            }
            Rest::Screen | Rest::Blank => true,
            Rest::Film | Rest::Over => false,
        };
        let now = look(&machine);
        let led = if is_resting && now == asleep {
            self.try_awake(&machine, screen, asleep, &keys).map_or(KeyLed::Stayed, KeyLed::Woke)
        } else {
            // Time alone can change what a screen shows; it does not make it
            // a screen that slept.
            if is_resting && now != settled.before && self.woken.insert(asleep) {
                self.known.remove(&asleep);
            }
            self.lead(machine, screen, keys, settled.rest)
        };
        if led != KeyLed::Stayed || !plays.is_empty() {
            self.record(screen, MenuStep { key, wait, plays, more_plays, led });
        }
    }

    /// Tries the keys on a screen that looks as it did asleep, as a screen of
    /// its own. `None`, and nothing recorded, when they still do nothing.
    fn try_awake(&mut self, machine: &Machine, screen: usize, look: Look, keys: &[MenuKey]) -> Option<usize> {
        if self.woken.contains(&look) {
            return None;
        }
        if keys.len() >= self.limits.depth {
            self.stopped.get_or_insert(WalkStop::Depth);
            return None;
        }
        let (labels, label_bytes) = (self.labels, self.label_bytes);
        let awake = self.add_screen(machine, look)?;
        let is_useful = self.try_keys(machine, awake, keys);
        if is_useful || self.is_cancelled() {
            self.woken.insert(look);
            return Some(awake);
        }
        // Every key stayed on it, so it is still the last screen and nothing
        // refers to it. Its texts are those of the screen before.
        self.screens.truncate(awake);
        (self.labels, self.label_bytes) = (labels, label_bytes);
        self.known.insert(look, screen);
        None
    }
}

/// Walks the menu of a disc. An error means the disc has no menu to run;
/// what goes wrong later is part of the map.
pub fn walk_menu(disc: Rc<dyn DiscTree>, limits: Limits, walk: &WalkLimits) -> Result<MenuMap, BdjError> {
    walk_menu_until(disc, limits, walk, &|| false)
}

/// As [`walk_menu`], but ends with [`WalkStop::Cancelled`] and what it has
/// once `stop` says true.
///
/// `stop` is asked before each key and, while the disc runs, each 20 million
/// instructions at the latest, so it should answer at once. A callback the
/// platform makes into the disc's code is not interrupted; `Limits` bounds it.
pub fn walk_menu_until(disc: Rc<dyn DiscTree>, limits: Limits, walk: &WalkLimits, stop: &dyn Fn() -> bool) -> Result<MenuMap, BdjError> {
    let mut root = Machine::start(disc.clone(), limits, Detail::Selections)?;
    let settled = settle(&mut root, None, stop);
    let mut walk = Walk::new(root.clone(), walk, stop);
    walk.stopped = (settled.rest == Rest::Cancelled).then_some(WalkStop::Cancelled);
    walk.account(0, &root);
    let mut startup: Vec<u32> = Vec::new();
    let mut known: BTreeSet<u32> = BTreeSet::new();
    for seen in &settled.seen {
        if known.insert(seen.playlist) {
            startup.push(seen.playlist);
        }
        if seen.is_behind() {
            walk.background.insert(seen.playlist);
        }
    }
    walk.note_end(root.end(), &[]);
    let mut tried_top_menu = true;
    if !matches!(settled.rest, Rest::Over | Rest::Cancelled) {
        let look = look(&root);
        if let Some(screen) = walk.add_screen(&root, look) {
            tried_top_menu = false;
            walk.push(screen, look, Vec::new(), root.clone());
        }
    }
    loop {
        while let Some(point) = walk.queue.pop_front() {
            if walk.usage.instructions >= walk.limits.instructions {
                walk.stopped = Some(WalkStop::Instructions);
                walk.leave_untried(point.screen, Untried::Instructions);
                walk.leave_queue(Untried::Instructions);
                break;
            }
            walk.expand(point);
            if walk.is_cancelled() {
                walk.leave_queue(Untried::Cancelled);
            }
        }
        if tried_top_menu || matches!(walk.stopped, Some(WalkStop::Instructions | WalkStop::Cancelled)) {
            break;
        }
        // The top menu is a way in of its own.
        tried_top_menu = true;
        // Tried from the start, whose screen is the first.
        walk.attempt(&root, 0, &[], RemoteKey::TopMenu);
    }
    if !walk.is_cancelled() {
        match choose(&walk.screens, stop) {
            Some(found) => {
                for (screen, found) in walk.screens.iter_mut().zip(found) {
                    screen.highlighted = found;
                }
            }
            None => walk.stopped = Some(WalkStop::Cancelled),
        }
    }
    let Walk { mut found, mut background, started, other_titles, faults, stopped, tries, usage, missing, refused, screens, .. } = walk;
    background.extend(started.into_iter().filter(|playlist| !found.contains_key(playlist) && !known.contains(playlist)));
    let unreached =
        playlists_of(&*disc).into_iter().filter(|number| !found.contains_key(number) && !background.contains(number) && !known.contains(number)).collect();
    for list in found.values_mut() {
        // Ways that start by waking the menu were found a key early.
        list.paths.sort_by_key(|path| path.keys.len());
    }
    let untried = screens.iter().filter(|screen| screen.untried.is_some()).count();
    Ok(MenuMap {
        playlists: found.into_values().collect(),
        startup,
        background: background.into_iter().collect(),
        unreached,
        other_titles: other_titles.into_iter().collect(),
        faults,
        stopped,
        screens,
        untried,
        tries,
        missing: missing.into_iter().map(|((class, member), count)| MissingMember { class, member, count }).collect(),
        refused: refused.into_iter().collect(),
        usage,
    })
}

/// The numbers of the playlist files of a disc.
pub(crate) fn playlists_of(disc: &dyn DiscTree) -> BTreeSet<u32> {
    disc.list("BDMV/PLAYLIST")
        .iter()
        .filter(|entry| matches!(entry.kind, EntryKind::File { .. }))
        .filter_map(|entry| {
            let (stem, extension) = entry.name.split_once('.')?;
            if extension.eq_ignore_ascii_case("mpls") { stem.parse().ok() } else { None }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::menu::menu;

    /// A walk of the small menu that has its first screen, and its run.
    fn begun() -> (Walk<'static>, Look) {
        let mut root = Machine::start(Rc::new(menu(0)), Limits::default(), Detail::Selections).expect("a disc that starts");
        settle(&mut root, None, &|| false);
        let look = look(&root);
        let mut walk = Walk::new(root.clone(), &WalkLimits::default(), &|| false);
        assert_eq!(walk.add_screen(&root, look), Some(0));
        (walk, look)
    }

    #[test]
    fn a_path_that_leads_elsewhere_the_second_time_records_no_step() {
        let (mut walk, look) = begun();
        let keys = vec![MenuKey { screen: 0, key: RemoteKey::Right, wait: KeyWait::Rest }];
        walk.expand(Point { screen: 0, look, keys, machine: None });
        assert_eq!((walk.screens[0].steps.len(), walk.screens[0].untried), (0, Some(Untried::Strayed)));
        assert_eq!(walk.faults, [WalkFault { keys: vec![RemoteKey::Right], kind: WalkFaultKind::Strayed { screen: 0 } }]);
        assert!(walk.found.is_empty());
        // The same without the key is the screen itself.
        walk.expand(Point { screen: 0, look, keys: Vec::new(), machine: None });
        assert_eq!((walk.screens[0].steps.len(), walk.faults.len()), (5, 1));
    }

    #[test]
    fn a_screen_is_compared_with_a_bounded_number_of_others() {
        let (walk, _) = begun();
        let step = MenuStep { key: RemoteKey::Left, wait: KeyWait::Rest, plays: Vec::new(), more_plays: 0, led: KeyLed::Screen(0) };
        let mut screens = vec![walk.screens[0].clone(); NEAR * 2];
        for screen in screens.iter_mut().skip(1) {
            screen.steps = vec![step.clone()];
        }
        screens[0].steps = vec![MenuStep { led: KeyLed::Screen(NEAR * 2 - 1), ..step }];
        let near = neighbours(&screens);
        assert_eq!(near[0].len(), NEAR);
        assert!(near[0].contains(&(NEAR * 2 - 1)));
        // Asked for each screen, and no more once it said so.
        let asked = std::cell::Cell::new(0);
        let stop = || {
            asked.set(asked.get() + 1);
            asked.get() == NEAR * 2 + 3
        };
        assert_eq!(choose(&screens, &stop), None);
        assert_eq!(asked.get(), NEAR * 2 + 3);
    }
}
