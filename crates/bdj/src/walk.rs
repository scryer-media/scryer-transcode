//! Finds what a menu can play by trying the keys of the remote control on
//! every screen it shows.
//!
//! The walk starts the disc, waits until it rests, and then goes breadth
//! first: from each resting screen it presses each key on a copy of the run
//! and waits for the next rest. A screen that looks the same as one seen
//! before is not tried again. Every playlist that fills the screen on the
//! way is recorded with the keys that led there and what the menu showed.

use crate::disc::{DiscTree, EntryKind};
use crate::draw::Drawn;
use crate::error::BdjError;
use crate::limits::Limits;
use crate::machine::Machine;
use crate::player::keys::RemoteKey;
use crate::record::{Detail, EventKind, MissingMember, Rect, Refusal, RunEnd, Usage};
use crate::vm::MS;
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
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
    /// Drawn things kept per way.
    pub labels: usize,
    /// Instructions of all runs together.
    pub instructions: u64,
    /// Memory for runs kept to go on from. A screen past it is reached again
    /// from the start.
    pub snapshot_bytes: u64,
}

impl Default for WalkLimits {
    fn default() -> Self {
        WalkLimits { depth: 64, screens: 10_000, paths_per_playlist: 64, labels: 2_000, instructions: 1_000_000_000_000, snapshot_bytes: 1 << 30 }
    }
}

/// Something the menu showed.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Label {
    Text {
        text: String,
    },
    /// Part of an image file. `name` is the file's path on the disc, such as
    /// `BDMV/JAR/00000/x.png`, or for a file in an archive the archive's path,
    /// `!/` and the path in it, such as `BDMV/JAR/00000.jar!/menu/x.png`.
    /// [`crate::image_resource`] gives its bytes. An image that is no file of
    /// the disc has a name that is the same for the same image, and no bytes.
    Image {
        name: String,
        source: Rect,
    },
}

/// A label and where it was on the screen.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Labelled {
    pub label: Label,
    pub place: Rect,
}

/// One way to a playlist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuPath {
    /// The keys pressed, each after the disc came to rest.
    pub keys: Vec<RemoteKey>,
    /// The title that was running.
    pub title: u16,
    pub play_item: Option<u32>,
    pub mark: Option<u32>,
    /// The playlists the same key played before this one.
    pub before: Vec<u32>,
    /// What only the chosen item showed: what a neighbouring screen, one
    /// arrow key away, did not.
    pub highlighted: Vec<Labelled>,
    /// Everything shown when the key was pressed.
    pub labels: Vec<Labelled>,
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
    /// Different screens found.
    pub screens: usize,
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

/// What is on the screen, without plain fills.
fn labels(machine: &Machine) -> Vec<Labelled> {
    let mut found = Vec::new();
    let mut known = HashSet::new();
    for item in machine.vm().player.screen.items() {
        let label = match &*item.drawn {
            Drawn::Text { text, .. } => Label::Text { text: text.to_string() },
            Drawn::Image { name, source } => Label::Image { name: name.to_string(), source: *source },
            Drawn::Fill { .. } => continue,
        };
        let labelled = Labelled { label, place: item.place };
        if known.insert(labelled.clone()) {
            found.push(labelled);
        }
    }
    found
}

/// A resting point still to be tried. `machine` is `None` when the point is
/// reached again from the start.
struct Point {
    keys: Vec<RemoteKey>,
    machine: Option<Machine>,
}

struct Walk<'a> {
    limits: WalkLimits,
    stop: Stop<'a>,
    root: Machine,
    queue: VecDeque<Point>,
    kept_bytes: u64,
    known: HashSet<Look>,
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

    fn push(&mut self, keys: Vec<RemoteKey>, machine: Machine) {
        let weight = weight(&machine);
        let is_kept = self.kept_bytes.saturating_add(weight) <= self.limits.snapshot_bytes;
        if is_kept {
            self.kept_bytes += weight;
        }
        self.queue.push_back(Point { keys, machine: is_kept.then_some(machine) });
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
        for key in &point.keys {
            machine.press(*key);
            if settle(&mut machine, Some(*key), self.stop).rest == Rest::Cancelled {
                self.stopped = Some(WalkStop::Cancelled);
                break;
            }
        }
        self.account(before, &machine);
        if self.is_cancelled() { None } else { Some(machine) }
    }

    /// Presses a key on a copy of a run and waits for the next rest.
    fn attempt(&mut self, from: &Machine, keys: &[RemoteKey], key: RemoteKey) -> (Machine, Vec<RemoteKey>, Settled) {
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
        keys.push(key);
        match machine.end() {
            RunEnd::Idle => {}
            RunEnd::LeftJava { title, .. } => {
                self.other_titles.insert(title);
            }
            end @ (RunEnd::UncaughtException { .. } | RunEnd::Finished | RunEnd::Failed(_)) => self.faults.push(WalkFault { keys: keys.clone(), end }),
        }
        (machine, keys, settled)
    }

    /// Records what a key played. True when it played anything.
    fn note(&mut self, machine: &mut Machine, keys: &[RemoteKey], settled: &Settled, shown: &[Labelled], highlighted: &[Labelled]) -> bool {
        let mut before: Vec<u32> = Vec::new();
        for seen in &settled.seen {
            if !seen.watched {
                self.background.insert(seen.playlist);
                continue;
            }
            if before.contains(&seen.playlist) {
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
                    before: before.clone(),
                    highlighted: highlighted.iter().take(self.limits.labels).cloned().collect(),
                    labels: shown.iter().take(self.limits.labels).cloned().collect(),
                });
            } else {
                list.more_paths += 1;
            }
            before.push(seen.playlist);
        }
        !before.is_empty()
    }

    /// Queues a resting point that was not seen before.
    fn visit(&mut self, machine: Machine, keys: Vec<RemoteKey>, rest: Rest) -> bool {
        match rest {
            Rest::Over | Rest::Film | Rest::Cancelled => return false,
            Rest::Screen | Rest::Blank => {}
        }
        if !self.known.insert(look(&machine)) {
            return false;
        }
        if keys.len() >= self.limits.depth {
            self.stopped.get_or_insert(WalkStop::Depth);
            return false;
        }
        if self.known.len() > self.limits.screens {
            self.stopped.get_or_insert(WalkStop::Screens);
            return false;
        }
        self.push(keys, machine);
        true
    }

    /// Tries every key at a point, or those before the walk is cancelled.
    fn expand(&mut self, mut point: Point, may_wake: bool) {
        let Some(from) = self.resume(&mut point) else { return };
        let shown = labels(&from);
        let here = look(&from);
        let mut highlighted: Option<Vec<Labelled>> = None;
        let mut is_useful = false;
        // Arrows first: they tell the chosen item from its neighbours.
        for key in ARROWS {
            let (mut machine, keys, settled) = self.attempt(&from, &point.keys, key);
            if settled.rest == Rest::Screen && highlighted.is_none() && look(&machine) != here {
                let other: HashSet<Labelled> = labels(&machine).into_iter().collect();
                let only: Vec<Labelled> = shown.iter().filter(|label| !other.contains(label)).cloned().collect();
                if !only.is_empty() && only.len() < shown.len() {
                    highlighted = Some(only);
                }
            }
            is_useful |= self.note(&mut machine, &keys, &settled, &shown, highlighted.as_deref().unwrap_or(&[]));
            is_useful |= look(&machine) != here;
            self.visit(machine, keys, settled.rest);
            if self.is_cancelled() {
                return;
            }
        }
        let highlighted = highlighted.unwrap_or_default();
        let more: &[RemoteKey] = if shown.is_empty() { &[RemoteKey::Enter, RemoteKey::Popup] } else { &[RemoteKey::Enter] };
        for key in more {
            let (mut machine, keys, settled) = self.attempt(&from, &point.keys, *key);
            is_useful |= self.note(&mut machine, &keys, &settled, &shown, &highlighted);
            is_useful |= look(&machine) != here;
            self.visit(machine, keys, settled.rest);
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
                keys.push(RemoteKey::Right);
                self.expand(Point { keys, machine: Some(machine) }, false);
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
        known: HashSet::new(),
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
        walk.known.insert(look(&root));
        walk.push(Vec::new(), root.clone());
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
        let (mut machine, keys, settled) = walk.attempt(&from, &[], RemoteKey::TopMenu);
        walk.note(&mut machine, &keys, &settled, &[], &[]);
        walk.visit(machine, keys, settled.rest);
    }
    let Walk { found, mut background, other_titles, faults, stopped, tries, usage, missing, refused, known, .. } = walk;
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
        screens: known.len(),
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
