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
//! it.

use crate::disc::{DiscTree, EntryKind};
use crate::draw::Drawn;
use crate::error::BdjError;
use crate::limits::Limits;
use crate::machine::Machine;
use crate::player::keys::RemoteKey;
use crate::record::{Detail, EventKind, MissingMember, Rect, Refusal, RunEnd, Usage};
use crate::vm::MS;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::rc::Rc;

/// How far a walk goes. `Limits` bounds each run in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalkLimits {
    /// Keys from the start to a screen.
    pub depth: usize,
    /// Different screens tried.
    pub screens: usize,
    /// Ways kept for one playlist; further ones are counted.
    pub paths_per_playlist: usize,
    /// Drawn things kept of one screen.
    pub labels: usize,
    /// Drawn things kept of all screens together. What a map holds grows
    /// with the screens found, about 100 bytes for each thing on them.
    pub all_labels: usize,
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
            labels: 2_000,
            all_labels: 500_000,
            instructions: 1_000_000_000_000,
            snapshot_bytes: 1 << 30,
        }
    }
}

/// Something the menu showed.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Label {
    Text {
        text: Rc<str>,
    },
    /// Part of an image file. `name` is the file's path on the disc, such as
    /// `BDMV/JAR/00000/x.png`, or for a file in an archive the archive's path,
    /// `!/` and the path in it, such as `BDMV/JAR/00000.jar!/menu/x.png`.
    /// [`crate::image_resource`] gives its bytes. An image that is no file of
    /// the disc has a name that is the same for the same image, and no bytes.
    Image {
        name: Rc<str>,
        source: Rect,
    },
    /// An area of one colour: alpha, red, green and blue from the highest
    /// byte down.
    Fill {
        color: u32,
    },
}

/// A label and where it was on the screen.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Labelled {
    pub label: Label,
    /// Where all of it was drawn. An image's `source` is stretched onto it.
    pub place: Rect,
    /// The part of `place` that shows: what was erased or covered by
    /// something opaque since is not in it. A thing partly covered comes as
    /// several labels, one for each part left.
    pub seen: Rect,
}

/// A playlist that filled the screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Played {
    pub playlist: u32,
    /// The title that was running.
    pub title: u16,
    pub play_item: Option<u32>,
    pub mark: Option<u32>,
}

/// What a key did on a screen. Without a playlist and with no other screen it
/// did nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuStep {
    pub key: RemoteKey,
    /// The playlists it played, once each, in order.
    pub plays: Vec<Played>,
    /// The screen the disc came to rest on, by its place in
    /// [`MenuMap::screens`]; `None` when a playlist kept the screen, the run
    /// ended, or a limit of the walk was reached.
    pub screen: Option<usize>,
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
    /// Labels beyond the ones kept.
    pub more_labels: usize,
    /// Which of `labels` belong to the chosen item, by their places there:
    /// those that no screen an arrow key away has. Empty when none tells.
    pub highlighted: Vec<usize>,
    /// What each key tried on it did, in the order they were tried.
    pub steps: Vec<MenuStep>,
}

/// A key pressed on a screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MenuKey {
    /// The screen's place in [`MenuMap::screens`].
    pub screen: usize,
    pub key: RemoteKey,
}

/// One way to a playlist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuPath {
    /// The keys pressed, each after the disc came to rest, and where.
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

/// A path that ended the run.
#[derive(Clone, Debug, PartialEq)]
pub struct WalkFault {
    pub keys: Vec<RemoteKey>,
    pub end: RunEnd,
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
    /// Playlists shown before the first key.
    pub startup: Vec<u32>,
    /// Playlists that only ran behind a menu.
    pub background: Vec<u32>,
    /// Playlists of the disc the walk never saw.
    pub unreached: Vec<u32>,
    /// Titles a menu led to that are not Java titles.
    pub other_titles: Vec<u16>,
    pub faults: Vec<WalkFault>,
    /// `None` when every screen was tried with every key.
    pub stopped: Option<WalkStop>,
    /// The different screens found; the first is the one the disc starts
    /// with.
    pub screens: Vec<MenuScreen>,
    /// Screens found but not tried with every key when the walk stopped.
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
    watched: bool,
}

struct Settled {
    rest: Rest,
    seen: Vec<Seen>,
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
    let mut last = look(machine);
    let mut drawn = machine.vm().player.screen.changes();
    let mut changed = start;
    let mut blank_since: Option<u64> = None;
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
                    seen.push(Seen { playlist: selection.playlist, title, play_item: selection.play_item, mark: selection.mark, watched: false });
                    blank_since = None;
                    changed = now;
                }
                EventKind::PlayListEnded { .. }
                | EventKind::StreamSelected { .. }
                | EventKind::RegisterWritten { .. }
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
            let enough = match after {
                _ if is_new_title => QUIET_TITLE,
                Some(key) if ARROWS.contains(&key) => QUIET_ARROW,
                Some(_) | None => QUIET_KEY,
            };
            if !machine.is_changing() && (quiet >= enough || (waited >= RESTLESS && !is_new_title) || waited >= RESTLESS + QUIET_BLANK) {
                break Rest::Screen;
            }
        }
        if waited >= PATIENCE {
            break Rest::Blank;
        }
    };
    Settled { rest, seen }
}

/// What is on the screen, at most `most` things of it, and how many more
/// there are.
fn labels(machine: &Machine, most: usize) -> (Vec<Labelled>, usize) {
    let items = machine.vm().player.screen.items();
    let kept = items
        .iter()
        .take(most)
        .map(|item| {
            let label = match &*item.drawn {
                Drawn::Text { text, .. } => Label::Text { text: text.clone() },
                Drawn::Image { name, source } => Label::Image { name: name.clone(), source: *source },
                Drawn::Fill { color } => Label::Fill { color: color.cast_unsigned() },
            };
            Labelled { label, place: item.place, seen: item.seen }
        })
        .collect();
    (kept, items.len().saturating_sub(most))
}

/// The chosen item of a screen that shows `shown`: what is left of it once
/// the things every screen in `near`, one arrow key away, also has are taken
/// out. An item next to it looks chosen on one of those and plain on the
/// others, so each takes out more. One that would leave nothing is another
/// kind of screen and says nothing. A thing cut by another one around it is
/// the same thing, so the part that shows does not count.
fn chosen(shown: &[Labelled], near: &[&[Labelled]]) -> Vec<usize> {
    let mut left: Vec<usize> = (0..shown.len()).collect();
    for other in near {
        let other: HashSet<(&Label, Rect)> = other.iter().map(|other| (&other.label, other.place)).collect();
        let only: Vec<usize> = left.iter().copied().filter(|at| shown.get(*at).is_some_and(|label| !other.contains(&(&label.label, label.place)))).collect();
        if !only.is_empty() {
            left = only;
        }
    }
    if left.len() < shown.len() { left } else { Vec::new() }
}

/// Finds the chosen item of every screen, from those an arrow key leads to
/// and those one leads here from.
fn choose(screens: &mut [MenuScreen]) {
    let mut near: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); screens.len()];
    for (at, screen) in screens.iter().enumerate() {
        for step in &screen.steps {
            let Some(to) = step.screen.filter(|to| *to != at && ARROWS.contains(&step.key)) else { continue };
            if let Some(near) = near.get_mut(at) {
                near.insert(to);
            }
            if let Some(near) = near.get_mut(to) {
                near.insert(at);
            }
        }
    }
    let found: Vec<Vec<usize>> = screens
        .iter()
        .zip(&near)
        .map(|(screen, near)| {
            let near: Vec<&[Labelled]> = near.iter().filter_map(|other| screens.get(*other)).map(|other| other.labels.as_slice()).collect();
            chosen(&screen.labels, &near)
        })
        .collect();
    for (screen, found) in screens.iter_mut().zip(found) {
        screen.highlighted = found;
    }
}

/// A resting point still to be tried. `machine` is `None` when the point is
/// reached again from the start.
struct Point {
    screen: usize,
    keys: Vec<MenuKey>,
    machine: Option<Machine>,
}

struct Walk<'a> {
    limits: WalkLimits,
    stop: Stop<'a>,
    root: Machine,
    queue: VecDeque<Point>,
    kept_bytes: u64,
    /// The screen of each look.
    known: HashMap<Look, usize>,
    screens: Vec<MenuScreen>,
    /// Labels the screens hold together.
    labels: usize,
    found: BTreeMap<u32, MenuPlayList>,
    background: BTreeSet<u32>,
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
    machine.vm().heap.bytes().saturating_add(1 << 20)
}

impl Walk<'_> {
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

    /// The screen a run rests on, and whether it is a new one.
    fn screen_of(&mut self, machine: &Machine) -> (usize, bool) {
        let look = look(machine);
        if let Some(known) = self.known.get(&look) {
            return (*known, false);
        }
        let at = self.screens.len();
        self.known.insert(look, at);
        let (labels, more_labels) = labels(machine, self.limits.labels.min(self.limits.all_labels.saturating_sub(self.labels)));
        self.labels = self.labels.saturating_add(labels.len());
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
        });
        (at, true)
    }

    fn push(&mut self, screen: usize, keys: Vec<MenuKey>, machine: Machine) {
        let weight = weight(&machine);
        let is_kept = self.kept_bytes.saturating_add(weight) <= self.limits.snapshot_bytes;
        if is_kept {
            self.kept_bytes += weight;
        }
        self.queue.push_back(Point { screen, keys, machine: is_kept.then_some(machine) });
    }

    fn is_cancelled(&self) -> bool {
        self.stopped == Some(WalkStop::Cancelled)
    }

    /// The run at a point, made again from the start when it was not kept.
    /// `None` when the walk was cancelled on the way.
    fn resume(&mut self, point: &mut Point) -> Option<Machine> {
        if let Some(machine) = point.machine.take() {
            self.kept_bytes = self.kept_bytes.saturating_sub(weight(&machine));
            return Some(machine);
        }
        let mut machine = self.root.clone();
        let before = machine.usage().instructions;
        for MenuKey { key, .. } in &point.keys {
            machine.press(*key);
            if settle(&mut machine, Some(*key), self.stop).rest == Rest::Cancelled {
                self.stopped = Some(WalkStop::Cancelled);
                break;
            }
        }
        self.account(before, &machine);
        if self.is_cancelled() { None } else { Some(machine) }
    }

    /// Presses a key on a copy of a run, `keys` from the start and on
    /// `screen`, and records what it did. True when it did anything: the
    /// disc looks different or played something.
    fn attempt(&mut self, from: &Machine, screen: usize, keys: &[MenuKey], key: RemoteKey) -> bool {
        self.tries += 1;
        let mut machine = from.clone();
        let before = machine.usage().instructions;
        machine.press(key);
        let mut settled = settle(&mut machine, Some(key), self.stop);
        self.account(before, &machine);
        if settled.rest == Rest::Cancelled {
            self.stopped = Some(WalkStop::Cancelled);
            // What was not watched yet might still have been.
            settled.seen.retain(|seen| seen.watched);
        }
        let mut keys = keys.to_vec();
        keys.push(MenuKey { screen, key });
        match machine.end() {
            RunEnd::Idle => {}
            RunEnd::LeftJava { title, .. } => {
                self.other_titles.insert(title);
            }
            end @ (RunEnd::UncaughtException { .. } | RunEnd::Finished | RunEnd::Failed(_)) => {
                self.faults.push(WalkFault { keys: keys.iter().map(|key| key.key).collect(), end });
            }
        }
        let plays = self.note(&mut machine, &keys, &settled);
        let is_useful = !plays.is_empty() || look(&machine) != look(from);
        let to = self.visit(machine, keys, settled.rest);
        if let Some(steps) = self.screens.get_mut(screen).map(|screen| &mut screen.steps) {
            let step = MenuStep { key, plays, screen: to };
            // A screen tried again after it woke up: the later try counts.
            match steps.iter_mut().find(|known| known.key == key) {
                Some(known) => *known = step,
                None => steps.push(step),
            }
        }
        is_useful
    }

    /// Records what a key played.
    fn note(&mut self, machine: &mut Machine, keys: &[MenuKey], settled: &Settled) -> Vec<Played> {
        let mut plays: Vec<Played> = Vec::new();
        for seen in &settled.seen {
            if !seen.watched {
                self.background.insert(seen.playlist);
                continue;
            }
            if plays.iter().any(|played| played.playlist == seen.playlist) {
                continue;
            }
            let duration_ns = machine.playlist_duration(seen.playlist);
            let list =
                self.found.entry(seen.playlist).or_insert_with(|| MenuPlayList { playlist: seen.playlist, duration_ns, paths: Vec::new(), more_paths: 0 });
            if list.paths.len() < self.limits.paths_per_playlist {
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
            plays.push(Played { playlist: seen.playlist, title: seen.title, play_item: seen.play_item, mark: seen.mark });
        }
        plays
    }

    /// The screen a run rests on, queued to be tried when it was not seen
    /// before.
    fn visit(&mut self, machine: Machine, keys: Vec<MenuKey>, rest: Rest) -> Option<usize> {
        match rest {
            Rest::Over | Rest::Film | Rest::Cancelled => return None,
            Rest::Screen | Rest::Blank => {}
        }
        let (screen, is_new) = self.screen_of(&machine);
        if is_new {
            if keys.len() >= self.limits.depth {
                self.stopped.get_or_insert(WalkStop::Depth);
            } else if self.screens.len() > self.limits.screens {
                self.stopped.get_or_insert(WalkStop::Screens);
            } else {
                self.push(screen, keys, machine);
            }
        }
        Some(screen)
    }

    /// Tries every key at a point, or those before the walk is cancelled.
    fn expand(&mut self, mut point: Point, may_wake: bool) {
        let Some(from) = self.resume(&mut point) else { return };
        let is_empty = from.vm().player.screen.is_blank();
        let mut is_useful = false;
        // An empty screen may have a menu that only the pop-up key shows.
        let keys = ARROWS.into_iter().chain([RemoteKey::Enter]).chain(is_empty.then_some(RemoteKey::Popup));
        for key in keys {
            is_useful |= self.attempt(&from, point.screen, &point.keys, key);
            if self.is_cancelled() {
                return;
            }
        }
        if !is_useful && may_wake {
            // Some menus take the first key only to wake up, or take keys
            // late. The same screen is tried once more after both.
            let mut machine = from;
            let before = machine.usage().instructions;
            let mut rest = Rest::Cancelled;
            if wait(&mut machine, QUIET_BLANK, self.stop) {
                machine.press(RemoteKey::Right);
                rest = settle(&mut machine, Some(RemoteKey::Right), self.stop).rest;
            }
            if rest != Rest::Cancelled && !wait(&mut machine, QUIET_TITLE, self.stop) {
                rest = Rest::Cancelled;
            }
            self.account(before, &machine);
            if rest == Rest::Cancelled {
                self.stopped = Some(WalkStop::Cancelled);
            } else if rest != Rest::Over {
                let mut keys = point.keys;
                keys.push(MenuKey { screen: point.screen, key: RemoteKey::Right });
                let (screen, _) = self.screen_of(&machine);
                if let Some(steps) = self.screens.get_mut(point.screen).map(|screen| &mut screen.steps)
                    && let Some(woken) = steps.iter_mut().find(|step| step.key == RemoteKey::Right)
                {
                    woken.screen = Some(screen);
                }
                self.expand(Point { screen, keys, machine: Some(machine) }, false);
            }
        }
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
    let mut walk = Walk {
        limits: walk.clone(),
        stop,
        root: root.clone(),
        queue: VecDeque::new(),
        kept_bytes: 0,
        known: HashMap::new(),
        screens: Vec::new(),
        labels: 0,
        found: BTreeMap::new(),
        background: BTreeSet::new(),
        other_titles: BTreeSet::new(),
        faults: Vec::new(),
        stopped: (settled.rest == Rest::Cancelled).then_some(WalkStop::Cancelled),
        tries: 0,
        usage: Usage::default(),
        missing: BTreeMap::new(),
        refused: BTreeMap::new(),
    };
    walk.account(0, &root);
    let mut startup: Vec<u32> = Vec::new();
    for seen in &settled.seen {
        if !startup.contains(&seen.playlist) {
            startup.push(seen.playlist);
        }
    }
    match root.end() {
        RunEnd::Idle => {}
        RunEnd::LeftJava { title, .. } => {
            walk.other_titles.insert(title);
        }
        end @ (RunEnd::UncaughtException { .. } | RunEnd::Finished | RunEnd::Failed(_)) => walk.faults.push(WalkFault { keys: Vec::new(), end }),
    }
    let is_over = matches!(settled.rest, Rest::Over | Rest::Cancelled);
    if !is_over {
        let (screen, _) = walk.screen_of(&root);
        walk.push(screen, Vec::new(), root.clone());
    }
    let mut untried = 0;
    let mut tried_top_menu = is_over;
    loop {
        while let Some(point) = walk.queue.pop_front() {
            if walk.usage.instructions >= walk.limits.instructions {
                walk.stopped = Some(WalkStop::Instructions);
                untried = walk.queue.len() + 1;
                walk.queue.clear();
                break;
            }
            walk.expand(point, true);
            if walk.is_cancelled() {
                untried = walk.queue.len() + 1;
                walk.queue.clear();
            }
        }
        if tried_top_menu || matches!(walk.stopped, Some(WalkStop::Instructions | WalkStop::Cancelled)) {
            break;
        }
        // The top menu is a way in of its own.
        tried_top_menu = true;
        let from = root.clone();
        // Tried from the start, whose screen is the first.
        walk.attempt(&from, 0, &[], RemoteKey::TopMenu);
    }
    let Walk { found, mut background, other_titles, faults, stopped, tries, usage, missing, refused, mut screens, .. } = walk;
    choose(&mut screens);
    background.retain(|playlist| !found.contains_key(playlist) && !startup.contains(playlist));
    let unreached =
        playlists_of(&*disc).into_iter().filter(|number| !found.contains_key(number) && !background.contains(number) && !startup.contains(number)).collect();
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
fn playlists_of(disc: &dyn DiscTree) -> BTreeSet<u32> {
    disc.list("BDMV/PLAYLIST")
        .iter()
        .filter(|entry| matches!(entry.kind, EntryKind::File { .. }))
        .filter_map(|entry| {
            let (stem, extension) = entry.name.split_once('.')?;
            if extension.eq_ignore_ascii_case("mpls") { stem.parse().ok() } else { None }
        })
        .collect()
}
