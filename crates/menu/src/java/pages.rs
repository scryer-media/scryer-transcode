//! The pages of a disc's Java menu, made from the screens a walk of it found.
//!
//! A walk knows screens and what each key did on them, not pages or items.
//! The arrow keys of a remote control move a highlight over a page, so the
//! screens they join that show mostly the same are one page, and what only
//! one of them shows is where its item is. Enter tells what the item does.
//! Of the pages, those with an item that plays something are kept, and those
//! on the shortest way to them; pages that show the same background and do
//! the same, as a menu has them once for each of its languages, are kept
//! once.
//!
//! Nothing is guessed. Where several parts of a screen changed, the item is
//! at the one that all there is to go by agrees on: what the walk itself saw
//! highlighted, the way the keys move, and a mark that only the chosen item
//! has. An item whose place that does not tell has none, and says why
//! ([`Unplaced`]).
//!
//! # Work
//!
//! A walk is bounded by its own limits: 10,000 screens, 500,000 labels on all
//! of them, 2,000 on one. Numbering the labels looks at each once. A page
//! has at most [`MAX_PAGE_SCREENS`] screens, and finding its items looks at
//! each label of those screens once for each part of each screen,
//! 64 * 64 * 64 * 2,000 looks at the very worst, and again whenever a screen
//! turns out to be of another page. `late` is asked before each of those
//! parts and each screen, so no more than 128,000 looks lie between two
//! questions, or five times 512 * 512 to join what is highlighted on a screen
//! and the four beside it, or 64 * 2 * 4,000 to compare a screen with those
//! that lay claim to one place. A page of two screens may have four pictures
//! drawn, two at a time, and drawing asks for itself.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;

use scryer_transcode_bdj::{KeyLed, Label, Labelled, MenuMap, MenuScreen, MenuStep, Rect, RemoteKey};
use scryer_transcode_link::menu_pages::{DrawnTarget, DrawnTargetKind, MAX_PAGE_SIDE, MAX_PAGES, MAX_TARGETS};

use crate::Picture;

/// The most screens, one for each place of the highlight, taken as one page.
const MAX_PAGE_SCREENS: usize = 64;
/// The most things only one screen shows that are looked at for its item.
/// Checked before they are compared with one another.
const MAX_ITEM_THINGS: usize = 512;
/// The most separate parts of a screen looked at for its item.
const MAX_ITEM_PARTS: usize = 64;
/// The most rounds pages are told apart in; a menu that needs more keeps
/// them all.
const MAX_ROUNDS: usize = 256;
/// How far apart, in pixels, two things that make one item may be.
const NEAR: i64 = 8;
/// The fewest pixels that make a mark, and the most of the part it lies in
/// for each of them.
const MARK_PIXELS: usize = 64;
const MARK_SHARE: usize = 200;

/// Draws some of a screen's labels in a part of it no larger than the screen;
/// `None` when they show nothing there or time ran out.
pub(super) type Ink<'a> = &'a dyn Fn(&[Labelled], &Area) -> Option<Picture>;

/// Why it is not known where an item is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Unplaced {
    /// What its screen shows, or what its keys do, is known in part only.
    KnownInPart,
    /// Nothing is seen to change when it is chosen.
    NoDifference,
    /// More changes than is compared.
    TooMuch,
    /// Several parts change, and nothing tells which of them it is.
    SeveralParts,
    /// What tells where it is does not agree.
    Disagreement,
    /// The same part changes for the item beside it: it shows something of
    /// the chosen item, and is not the item.
    SamePart,
    /// Its parts lie around another item.
    AroundOthers,
    /// All of the page changes.
    WholePage,
}

impl Unplaced {
    pub const ALL: [Self; 8] =
        [Self::KnownInPart, Self::NoDifference, Self::TooMuch, Self::SeveralParts, Self::Disagreement, Self::SamePart, Self::AroundOthers, Self::WholePage];
}

/// A rectangle in pixels, its right and bottom edges past its last.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Area {
    pub(super) left: i64,
    pub(super) top: i64,
    pub(super) right: i64,
    pub(super) bottom: i64,
}

impl Area {
    /// `None` for an empty one.
    pub(super) fn of(rect: &Rect) -> Option<Self> {
        (rect.width > 0 && rect.height > 0).then(|| Self {
            left: i64::from(rect.x),
            top: i64::from(rect.y),
            right: i64::from(rect.x) + i64::from(rect.width),
            bottom: i64::from(rect.y) + i64::from(rect.height),
        })
    }

    pub(super) fn width(&self) -> i64 {
        self.right - self.left
    }

    pub(super) fn height(&self) -> i64 {
        self.bottom - self.top
    }

    fn size(&self) -> i64 {
        self.width().saturating_mul(self.height())
    }

    /// The part both have; `None` when they have none.
    pub(super) fn within(&self, other: &Self) -> Option<Self> {
        let both =
            Self { left: self.left.max(other.left), top: self.top.max(other.top), right: self.right.min(other.right), bottom: self.bottom.min(other.bottom) };
        (both.left < both.right && both.top < both.bottom).then_some(both)
    }

    fn around(&self, other: &Self) -> Self {
        Self { left: self.left.min(other.left), top: self.top.min(other.top), right: self.right.max(other.right), bottom: self.bottom.max(other.bottom) }
    }

    fn is_near(&self, other: &Self) -> bool {
        self.left < other.right + NEAR && other.left < self.right + NEAR && self.top < other.bottom + NEAR && other.top < self.bottom + NEAR
    }

    /// Whether more than half of the smaller one is in both.
    fn covers(&self, other: &Self) -> bool {
        self.within(other).is_some_and(|both| both.size().saturating_mul(2) > self.size().min(other.size()))
    }
}

/// The part of `screen` its size says; `None` for a size no page has.
pub(super) fn plane(screen: &MenuScreen) -> Option<Area> {
    let side = |side: i32| (1..=i32::from(MAX_PAGE_SIDE)).contains(&side);
    let whole = Rect { x: 0, y: 0, width: screen.width, height: screen.height };
    (side(screen.width) && side(screen.height)).then(|| Area::of(&whole)).flatten()
}

/// One item of a page.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Item {
    /// The screen that has it chosen, by its place in [`MenuMap::screens`].
    pub(super) screen: usize,
    /// A screen of the same page on which it is not chosen.
    pub(super) resting: Option<usize>,
    /// Where it is on the page, inside it and smaller.
    pub(super) zone: Result<Area, Unplaced>,
    pub(super) plays: Vec<DrawnTarget>,
    /// The page it leads to, by its place in [`Plan::pages`].
    pub(super) page: Option<usize>,
    /// Whether all it does is known. One that does not is listed with
    /// nothing in `plays` or `page`.
    pub(super) is_known: bool,
}

impl Item {
    /// Whether choosing it plays something that does not merely run behind
    /// the menu, or may.
    fn plays_something(&self) -> bool {
        !self.is_known || self.plays.iter().any(|play| !play.behind_menu)
    }
}

/// The edges of a page, with the key that leaves by each.
pub(super) const ARROWS: [RemoteKey; 4] = [RemoteKey::Left, RemoteKey::Right, RemoteKey::Up, RemoteKey::Down];

#[derive(Clone, Debug)]
pub(super) struct Page {
    /// The screens that are this page, the first found first.
    pub(super) screens: Vec<usize>,
    pub(super) items: Vec<Item>,
    /// The pages the keys of [`ARROWS`] lead to.
    pub(super) links: [Option<usize>; 4],
}

impl Page {
    /// Leaves out the items of the page `number` that say nothing: those
    /// without a place that only open a page there is another way to from
    /// here, and all but one of those of which nothing is known.
    fn tidy(&mut self, number: usize) {
        let placed = self.items.iter().filter(|item| item.zone.is_ok()).filter_map(|item| item.page);
        let mut opened: HashSet<usize> = placed.chain(self.links.iter().copied().flatten()).chain([number]).collect();
        let mut has_unknown = false;
        self.items.retain(|item| {
            if item.zone.is_ok() || !item.plays.is_empty() {
                true
            } else if !item.is_known {
                !std::mem::replace(&mut has_unknown, true)
            } else {
                item.page.is_some_and(|page| opened.insert(page))
            }
        });
    }

    fn leads_to(&self) -> impl Iterator<Item = usize> {
        self.items.iter().filter_map(|item| item.page).chain(self.links.iter().copied().flatten())
    }
}

/// The pages kept of a menu, the one it starts with first. Holds no picture.
#[derive(Debug, Default)]
pub(super) struct Plan {
    pub(super) pages: Vec<Page>,
    /// Whether the menu has more than [`MAX_PAGES`].
    pub(super) more: bool,
    /// Whether time ran out before every screen was looked at.
    pub(super) late: bool,
}

impl Plan {
    pub(super) fn of(map: &MenuMap, ink: Ink<'_>, late: &dyn Fn() -> bool) -> Self {
        let screens = Screens::of(&map.screens, ink);
        let (groups, was_late) = screens.groups(late);
        let mut page_of: Vec<Option<usize>> = vec![None; map.screens.len()];
        for (page, group) in groups.iter().enumerate() {
            for (screen, _) in &group.zones {
                if let Some(at) = page_of.get_mut(*screen) {
                    *at = Some(page);
                }
            }
        }
        let sets = Automatic { startup: map.startup.iter().copied().collect(), background: map.background.iter().copied().collect() };
        let mut pages = Vec::with_capacity(groups.len());
        for (number, group) in groups.iter().enumerate() {
            if late() {
                return Self { pages: Vec::new(), more: false, late: true };
            }
            pages.push(Page {
                screens: group.zones.iter().map(|(screen, _)| *screen).collect(),
                items: screens.items(group, &page_of, &sets),
                links: screens.links(group, number, &page_of),
            });
        }
        let whole = Self { pages, more: false, late: was_late };
        let plan = whole.only(&vec![true; whole.pages.len()]).once_each(&screens, late);
        let more = plan.pages.len() > MAX_PAGES;
        let few: Vec<bool> = (0..plan.pages.len()).map(|page| page < MAX_PAGES).collect();
        let mut plan = if more { Self { more, ..plan.only(&few) } } else { plan };
        plan.pages.iter_mut().enumerate().for_each(|(number, page)| page.tidy(number));
        plan
    }

    /// The pages of `allowed` with an item that plays something, those on the
    /// shortest way to them, and the ways between them, in the order they
    /// are reached. A page no known way leads to starts a way of its own: the
    /// walk was there.
    pub(super) fn only(&self, allowed: &[bool]) -> Self {
        let is_allowed = |page: usize| allowed.get(page).copied().unwrap_or(false);
        let mut from: HashMap<usize, Option<usize>> = HashMap::new();
        let mut reached = Vec::new();
        let mut next = VecDeque::new();
        for start in (0..self.pages.len()).filter(|page| is_allowed(*page)) {
            if from.contains_key(&start) {
                continue;
            }
            from.insert(start, None);
            next.push_back(start);
            while let Some(at) = next.pop_front() {
                reached.push(at);
                for to in self.pages.get(at).into_iter().flat_map(Page::leads_to) {
                    if is_allowed(to) && !from.contains_key(&to) {
                        from.insert(to, Some(at));
                        next.push_back(to);
                    }
                }
            }
        }
        let mut kept: HashSet<usize> = HashSet::new();
        for page in &reached {
            if !self.pages.get(*page).is_some_and(|page| page.items.iter().any(Item::plays_something)) {
                continue;
            }
            let mut way = Some(*page);
            while let Some(page) = way.filter(|page| kept.insert(*page)) {
                way = from.get(&page).copied().flatten();
            }
        }
        reached.retain(|page| kept.contains(page));
        let numbers: HashMap<usize, usize> = reached.iter().enumerate().map(|(number, page)| (*page, number)).collect();
        Self { pages: self.renumbered(&reached, &numbers), more: self.more, late: self.late }
    }

    /// The pages at `kept`, each way to a page led to its place in
    /// `numbers`, and those to a page that has none left out.
    fn renumbered(&self, kept: &[usize], numbers: &HashMap<usize, usize>) -> Vec<Page> {
        let to = |page: Option<usize>| page.and_then(|page| numbers.get(&page).copied());
        let pages = kept.iter().filter_map(|page| self.pages.get(*page)).enumerate();
        pages
            .map(|(number, page)| Page {
                screens: page.screens.clone(),
                items: page.items.iter().map(|item| Item { page: to(item.page), ..item.clone() }).collect(),
                links: page.links.map(|link| to(link).filter(|link| *link != number)),
            })
            .collect()
    }

    /// Each page once: those with the same picture behind their items whose
    /// items play the same and lead, key for key, to pages that are the same
    /// in turn stand for one another, so whichever is kept leads to all that
    /// the others did. A menu has such pages for each of its languages. A
    /// page with an item it is not known of what it plays stands for itself.
    fn once_each(self, screens: &Screens<'_>, late: &dyn Fn() -> bool) -> Self {
        let mut kinds = numbered(self.pages.iter().enumerate().map(|(number, page)| {
            let mut plays: Vec<Vec<_>> = page
                .items
                .iter()
                .map(|item| {
                    item.plays
                        .iter()
                        .map(|play| (play.number, play.item, play.mark, play.audio, play.subtitle, play.angle, play.at_startup, play.behind_menu))
                        .collect()
                })
                .collect();
            plays.sort_unstable();
            let largest = page.screens.first().and_then(|at| screens.largest(*at));
            let alone = page.items.iter().any(|item| !item.is_known).then_some(number);
            (largest, plays, alone)
        }));
        // Each round tells more pages apart or is the last.
        let mut rounds = 0;
        loop {
            if rounds == MAX_ROUNDS || late() {
                return self;
            }
            rounds += 1;
            let kind = |page: usize| kinds.of.get(page).copied();
            let finer = numbered(self.pages.iter().enumerate().map(|(number, page)| {
                let mut opens: Vec<_> = page.items.iter().filter_map(|item| item.page.and_then(kind)).collect();
                opens.sort_unstable();
                (kind(number), opens, page.links.map(|to| to.and_then(kind)))
            }));
            if finer.count == kinds.count {
                break;
            }
            kinds = finer;
        }
        let mut places: HashMap<usize, usize> = HashMap::new();
        let mut kept = Vec::new();
        for (page, kind) in kinds.of.iter().enumerate() {
            places.entry(*kind).or_insert_with(|| {
                kept.push(page);
                kept.len() - 1
            });
        }
        let numbers = kinds.of.iter().enumerate().filter_map(|(page, kind)| Some((page, *places.get(kind)?))).collect();
        Self { pages: self.renumbered(&kept, &numbers), more: self.more, late: self.late }
    }
}

/// A number for each of some things, the same for equal ones.
struct Numbered {
    of: Vec<usize>,
    count: usize,
}

fn numbered<T: Eq + Hash>(things: impl Iterator<Item = T>) -> Numbered {
    let mut known: HashMap<T, usize> = HashMap::new();
    let of = things
        .map(|thing| {
            let next = known.len();
            *known.entry(thing).or_insert(next)
        })
        .collect();
    Numbered { of, count: known.len() }
}

/// The playlists that run without any item: from the disc's start, and
/// behind its menu.
struct Automatic {
    startup: HashSet<u32>,
    background: HashSet<u32>,
}

/// The screens of one page with the zone of the item each has chosen.
#[derive(Debug, Default)]
struct Group {
    zones: Vec<(usize, Result<Area, Unplaced>)>,
}

/// Time ran out.
struct Late;

/// The screens of a menu with the things on each, numbered so that the same
/// thing at the same place has one number everywhere.
struct Screens<'m> {
    screens: &'m [MenuScreen],
    ink: Ink<'m>,
    /// The number of each label, in the order they are drawn.
    drawn: Vec<Vec<usize>>,
    /// The same sorted, once each.
    things: Vec<Vec<usize>>,
    places: Vec<Option<Area>>,
    /// The screen that each one is once it is awake: itself for most.
    awake: Vec<usize>,
}

fn led_to(step: &MenuStep) -> Option<usize> {
    match step.led {
        KeyLed::Screen(to) | KeyLed::Woke(to) => Some(to),
        KeyLed::Stayed | KeyLed::Playback | KeyLed::OtherTitle(_) | KeyLed::Ended | KeyLed::Unrecorded | KeyLed::Cancelled => None,
    }
}

impl<'m> Screens<'m> {
    fn of(screens: &'m [MenuScreen], ink: Ink<'m>) -> Self {
        let mut known: HashMap<(&Label, Rect), usize> = HashMap::new();
        let mut places = Vec::new();
        let drawn: Vec<Vec<usize>> = screens
            .iter()
            .map(|screen| {
                let number = |Labelled { label, place, .. }: &'m Labelled| {
                    *known.entry((label, *place)).or_insert_with(|| {
                        places.push(Area::of(place));
                        places.len() - 1
                    })
                };
                screen.labels.iter().map(number).collect()
            })
            .collect();
        let sorted = |drawn: &Vec<usize>| {
            let mut things = drawn.clone();
            things.sort_unstable();
            things.dedup();
            things
        };
        let things = drawn.iter().map(sorted).collect();
        let woken = |screen: &MenuScreen| {
            screen.steps.iter().find_map(|step| match step.led {
                KeyLed::Woke(to) => Some(to),
                KeyLed::Screen(_) | KeyLed::Stayed | KeyLed::Playback | KeyLed::OtherTitle(_) | KeyLed::Ended | KeyLed::Unrecorded | KeyLed::Cancelled => None,
            })
        };
        let next: Vec<Option<usize>> = screens.iter().map(|screen| woken(screen).filter(|to| *to < screens.len())).collect();
        let awake = (0..screens.len())
            .map(|start| {
                // A screen that woke is seldom asleep again; one that goes in
                // a circle is left where a few steps end.
                (0..4).fold(start, |at, _| next.get(at).copied().flatten().unwrap_or(at))
            })
            .collect();
        Self { screens, ink, drawn, things, places, awake }
    }

    fn things(&self, screen: usize) -> &[usize] {
        self.things.get(screen).map_or(&[], Vec::as_slice)
    }

    fn place(&self, thing: usize) -> Option<Area> {
        self.places.get(thing).copied().flatten()
    }

    fn awake(&self, screen: usize) -> usize {
        self.awake.get(screen).copied().unwrap_or(screen)
    }

    /// The largest thing on a screen, most often the page's own background.
    fn largest(&self, screen: usize) -> Option<usize> {
        self.things(screen).iter().copied().max_by_key(|thing| (self.place(*thing).map_or(0, |place| place.size()), Reverse(*thing)))
    }

    fn step(&self, screen: usize, key: RemoteKey) -> Option<&'m MenuStep> {
        self.screens.get(screen)?.steps.iter().find(|step| step.key == key)
    }

    /// The screen `key` leads to from `screen`.
    fn moved(&self, screen: usize, key: RemoteKey) -> Option<usize> {
        self.step(screen, key).and_then(led_to).map(|to| self.awake(to))
    }

    /// Whether everything on the screen is known.
    fn is_whole(&self, screen: usize) -> bool {
        self.screens.get(screen).is_some_and(|screen| screen.more_labels == 0)
    }

    /// Whether everything on the screen and what its keys do is known.
    fn is_tried(&self, screen: usize) -> bool {
        self.is_whole(screen) && self.screens.get(screen).is_some_and(|screen| screen.untried.is_none())
    }

    /// How many things two screens both show.
    fn shared(&self, one: usize, two: usize) -> usize {
        shared(self.things(one), self.things(two))
    }

    /// Whether two screens show at least half the same, over the same film.
    fn alike(&self, one: usize, two: usize) -> bool {
        let over = |at: usize| self.screens.get(at).map(|screen| (screen.playing, screen.width, screen.height));
        let (first, second) = (self.things(one), self.things(two));
        over(one) == over(two) && !second.is_empty() && shared(first, second) * 2 >= first.len().max(second.len())
    }

    /// The screens that show something, by the page they are, and whether
    /// time ran out before all of them had one.
    fn groups(&self, late: &dyn Fn() -> bool) -> (Vec<Group>, bool) {
        let mut grouped = vec![false; self.screens.len()];
        let mut groups = Vec::new();
        // The menu opens with the first screen, as it is once awake.
        let order = self.screens.first().map(|_| self.awake(0)).into_iter().chain(0..self.screens.len());
        for start in order {
            if grouped.get(start) != Some(&false) || self.things(start).is_empty() || self.awake(start) != start {
                continue;
            }
            let mut members = vec![start];
            let mut at = 0;
            while let Some(from) = members.get(at).copied() {
                at += 1;
                for key in [RemoteKey::Right, RemoteKey::Down, RemoteKey::Left, RemoteKey::Up] {
                    if let Some(to) = self.moved(from, key)
                        && members.len() < MAX_PAGE_SCREENS
                        && grouped.get(to) == Some(&false)
                        && !members.contains(&to)
                        && self.alike(start, to)
                    {
                        members.push(to);
                    }
                }
            }
            let Ok(group) = self.group(members, late) else { return (groups, true) };
            for (screen, _) in &group.zones {
                if let Some(grouped) = grouped.get_mut(*screen) {
                    *grouped = true;
                }
            }
            groups.push(group);
        }
        (groups, false)
    }

    /// The page that the first of `members` is on, without those of another
    /// page. That is one with another item at the place of one held, and
    /// what is more like that one than like the one held: pages of one list
    /// look the same but for their items, and the keys that turn them lead
    /// to an item in the middle of the next.
    fn group(&self, mut members: Vec<usize>, late: &dyn Fn() -> bool) -> Result<Group, Late> {
        // What is most like the first has the first claim to a place.
        if let Some(first) = members.first().copied() {
            members.sort_by_cached_key(|screen| (*screen != first, Reverse(self.shared(first, *screen))));
        }
        loop {
            let zones = self.zones(&members, late)?;
            let mut held: Vec<(Area, usize)> = Vec::new();
            let mut other: HashSet<usize> = HashSet::new();
            // The screens of one place: the one held, and one that is not.
            let mut rivals: Vec<(usize, usize)> = Vec::new();
            for (screen, zone) in &zones {
                let Ok(zone) = zone else { continue };
                if let Some((_, by)) = held.iter().find(|(at, by)| at.covers(zone) && !self.enter_alike(*by, *screen)) {
                    other.insert(*screen);
                    rivals.push((*by, *screen));
                } else {
                    held.push((*zone, *screen));
                }
            }
            for (screen, _) in zones.iter().skip(1) {
                if late() {
                    return Err(Late);
                }
                let is_nearer = |(by, rival): &(usize, usize)| *by != *screen && *rival != *screen && self.shared(*rival, *screen) > self.shared(*by, *screen);
                if !other.contains(screen) && rivals.iter().any(is_nearer) {
                    other.insert(*screen);
                }
            }
            // The first screen is never another page's, so a page keeps one.
            if other.is_empty() {
                return Ok(Group { zones });
            }
            members.retain(|screen| !other.contains(screen));
        }
    }

    fn enter_alike(&self, one: usize, two: usize) -> bool {
        let entered = |screen: usize| self.step(screen, RemoteKey::Enter).map(|step| (&step.plays, step.more_plays, self.led_awake(step)));
        entered(one) == entered(two)
    }

    fn led_awake(&self, step: &MenuStep) -> KeyLed {
        led_to(step).map_or(step.led, |to| KeyLed::Screen(self.awake(to)))
    }

    /// Where the item each of `members` has chosen is: what no other of them
    /// shows, or else what the walk saw highlighted. A screen known in part
    /// only is compared with nothing.
    fn zones(&self, members: &[usize], late: &dyn Fn() -> bool) -> Result<Vec<(usize, Result<Area, Unplaced>)>, Late> {
        let compared: Vec<usize> = members.iter().copied().filter(|screen| self.is_whole(*screen)).collect();
        let mut found: HashMap<usize, Result<Found, Unplaced>> = HashMap::new();
        if compared.len() > 1 {
            let own = self.own(&compared);
            for (at, screen) in compared.iter().enumerate() {
                if late() {
                    return Err(Late);
                }
                found.insert(*screen, self.told_apart(at, &compared, &own, late)?);
            }
        }
        // Parts that lie apart are one item only where no other item lies
        // between them. Rows may touch.
        let clashes = |screen: usize, zone: &Found| {
            let mut others = found.iter().filter(|(other, _)| **other != screen).filter_map(|(_, found)| found.as_ref().ok());
            zone.parts.len() > 1 && others.any(|other| other.area() != zone.area() && other.parts.iter().any(|part| zone.area().covers(part)))
        };
        let mut zones = Vec::with_capacity(members.len());
        for screen in members.iter().copied() {
            if late() {
                return Err(Late);
            }
            let compared = found.get(&screen).map(|found| {
                let found = found.as_ref().map_err(|why| *why)?;
                if !self.agrees(screen, members, &found.area()) {
                    Err(Unplaced::Disagreement)
                } else if clashes(screen, found) {
                    Err(Unplaced::AroundOthers)
                } else {
                    Ok(found.area())
                }
            });
            let zone = match compared {
                _ if !self.is_tried(screen) => Err(Unplaced::KnownInPart),
                Some(told @ (Ok(_) | Err(Unplaced::Disagreement))) => told,
                Some(Err(why)) => self.told_by_the_walk(screen).map_err(|_| why),
                None => self.told_by_the_walk(screen),
            };
            zones.push((screen, zone.and_then(|zone| self.on_page(screen, &zone).ok_or(Unplaced::WholePage))));
        }
        Ok(zones)
    }

    /// `area` as it lies on the screen; `None` when it is all of it.
    fn on_page(&self, screen: usize, area: &Area) -> Option<Area> {
        let whole = plane(self.screens.get(screen)?)?;
        area.within(&whole).filter(|area| *area != whole)
    }

    /// The places of what the walk saw highlighted on a screen: what no
    /// screen an arrow key leads to from there shows.
    fn highlighted(&self, screen: usize) -> impl Iterator<Item = Area> {
        self.screens.get(screen).into_iter().flat_map(|screen| screen.highlighted.iter().filter_map(|at| Area::of(&screen.labels.get(*at)?.place)))
    }

    /// The same as parts; `None` for more than are compared.
    fn highlighted_parts(&self, screen: usize) -> Option<Vec<Area>> {
        let places: Vec<Area> = self.highlighted(screen).take(MAX_ITEM_THINGS + 1).collect();
        (places.len() <= MAX_ITEM_THINGS).then(|| together(&places))
    }

    /// The other screens the arrow keys lead to, once each.
    fn beside(&self, screen: usize) -> Vec<usize> {
        let mut beside: Vec<usize> = ARROWS.iter().filter_map(|key| self.moved(screen, *key)).filter(|to| *to != screen && self.is_whole(*to)).collect();
        beside.sort_unstable();
        beside.dedup();
        beside
    }

    /// Whether the walk saw something highlighted where the item was found,
    /// or nothing that is not on the page whatever is chosen: a page that an
    /// arrow key leaves for another has all of its own things highlighted.
    fn agrees(&self, screen: usize, members: &[usize], zone: &Area) -> bool {
        let (Some(shown), Some(drawn)) = (self.screens.get(screen), self.drawn.get(screen)) else { return false };
        let is_shared = |thing: &usize| members.iter().any(|other| *other != screen && self.things(*other).binary_search(thing).is_ok());
        self.highlighted(screen).any(|place| place.within(zone).is_some())
            || shown.highlighted.len() <= MAX_ITEM_THINGS && shown.highlighted.iter().filter_map(|at| drawn.get(*at)).all(is_shared)
    }

    /// The screens beside `screen`, and the part highlighted on each that has
    /// one only.
    fn beside_highlighted(&self, screen: usize) -> Vec<(usize, Option<Area>)> {
        let only = |to: usize| match self.highlighted_parts(to).unwrap_or_default().as_slice() {
            [one] => Some(*one),
            _ => None,
        };
        self.beside(screen).into_iter().map(|to| (to, only(to))).collect()
    }

    /// Whether the highlight at `part` of `screen` is somewhere else on the
    /// screens beside it that show the same page otherwise. Where it is not,
    /// the part only shows something of the chosen item. A key at the end of
    /// a list may wrap around or turn a page, so one that moves the
    /// highlight against its own way counts only where no other key moves it
    /// the right way.
    fn is_moved(&self, screen: usize, part: &Area) -> Result<(), Unplaced> {
        let mut alike = self.beside_highlighted(screen);
        alike.retain(|(to, _)| self.alike(screen, *to));
        if alike.is_empty() {
            return Err(Unplaced::NoDifference);
        }
        let moved: Vec<(usize, Area)> = alike.into_iter().filter_map(|(to, theirs)| Some((to, theirs?))).collect();
        if moved.iter().any(|(to, theirs)| theirs.covers(part) && !self.enter_alike(screen, *to)) {
            return Err(Unplaced::SamePart);
        }
        let told: Vec<Area> = moved.iter().filter_map(|(to, theirs)| self.by_the_keys(screen, *to, part, theirs)).collect();
        if told.is_empty() || told.contains(part) { Ok(()) } else { Err(Unplaced::Disagreement) }
    }

    /// Where the walk itself saw the highlight, on a screen no others tell
    /// about. One part is the item if the highlight moves from it. Of
    /// several, one is not it that is the only one on a screen beside this
    /// one: that screen's item, shown here as the one the way here led from.
    /// Its Enter opens this screen, or the keys between the two lead that way.
    fn told_by_the_walk(&self, screen: usize) -> Result<Area, Unplaced> {
        let parts = self.highlighted_parts(screen).ok_or(Unplaced::TooMuch)?;
        let beside = self.beside_highlighted(screen);
        match parts.as_slice() {
            [] => Err(Unplaced::NoDifference),
            [one] => self.is_moved(screen, one).map(|()| *one),
            several => {
                let left = beside.iter().filter_map(|(to, theirs)| {
                    let theirs = theirs.filter(|_| !self.enter_alike(screen, *to))?;
                    let mut left = several.iter().filter(|part| !theirs.covers(part));
                    let (one, None) = (left.next()?, left.next()) else { return None };
                    let is_opened = self.step(*to, RemoteKey::Enter).and_then(led_to).is_some_and(|to| self.awake(to) == screen);
                    (is_opened || self.by_the_keys(screen, *to, &theirs, one) == Some(*one)).then_some(*one)
                });
                settled(left)
            }
        }
    }

    /// The places of what each of `compared` shows and the fewest others do.
    /// A page seen twice with the same item chosen has each thing of it
    /// twice, so the rarest things count, not only the single ones.
    fn own(&self, compared: &[usize]) -> Vec<Vec<Area>> {
        let others = compared.len().saturating_sub(1);
        let mut shown: HashMap<usize, usize> = HashMap::new();
        for thing in compared.iter().flat_map(|screen| self.things(*screen)) {
            *shown.entry(*thing).or_default() += 1;
        }
        let elsewhere = |thing: &usize| shown.get(thing).map_or(0, |count| count.saturating_sub(1));
        let rare = |screen: &usize| {
            let things = self.things(*screen);
            let rarest = things.iter().map(elsewhere).min().unwrap_or(others);
            if rarest > 0 && rarest * 2 >= others {
                return Vec::new();
            }
            things.iter().filter(|thing| elsewhere(thing) == rarest).filter_map(|thing| self.place(*thing)).collect()
        };
        compared.iter().map(rare).collect()
    }

    /// Of what only the screen at `at` of `compared` shows, the part its own
    /// item is: the rest is where the item chosen elsewhere is, shown there
    /// as not chosen.
    fn told_apart(&self, at: usize, compared: &[usize], own: &[Vec<Area>], late: &dyn Fn() -> bool) -> Result<Result<Found, Unplaced>, Late> {
        let (Some(screen), Some(places)) = (compared.get(at).copied(), own.get(at)) else { return Ok(Err(Unplaced::NoDifference)) };
        if places.is_empty() {
            return Ok(Err(Unplaced::NoDifference));
        }
        if places.len() > MAX_ITEM_THINGS {
            return Ok(Err(Unplaced::TooMuch));
        }
        let parts = together(places);
        if parts.len() > MAX_ITEM_PARTS {
            return Ok(Err(Unplaced::TooMuch));
        }
        if parts.len() == 1 {
            return Ok(Found::of(parts));
        }
        // Of several, those the walk saw highlighted, if any are.
        let highlighted: Vec<Area> = parts.iter().copied().filter(|part| self.highlighted(screen).any(|place| place.within(part).is_some())).collect();
        if let ([one], true) = (highlighted.as_slice(), compared.len() > 2)
            && self.is_moved(screen, one).is_ok()
        {
            return Ok(Found::of(highlighted));
        }
        let is_candidate = |part: &Area| highlighted.is_empty() || highlighted.contains(part);
        let alone: Vec<Area> = if let ([_, _], Some(other)) = (compared, compared.get(1 - at.min(1)).copied()) {
            let theirs = own.get(1 - at.min(1)).map_or(&[][..], Vec::as_slice);
            let (free, both): (Vec<Area>, Vec<Area>) = parts.iter().partition(|part| theirs.iter().all(|place| part.within(place).is_none()));
            let (free, both) = if free.iter().any(is_candidate) { (free.into_iter().filter(is_candidate).collect(), both) } else { (free, both) };
            match (free.as_slice(), both.as_slice()) {
                // Both items look different on both screens.
                ([], [one, two]) => match self.of_two(screen, other, one, two) {
                    Ok(one) => vec![one],
                    Err(why) => return Ok(Err(why)),
                },
                // A mark beside one of the two.
                ([mark], [one, two]) => {
                    match beside(mark, one, two).filter(|part| self.by_the_keys(screen, other, one, two).is_none_or(|told| told == *part)) {
                        Some(part) => vec![*mark, part],
                        None => free,
                    }
                }
                _ => free,
            }
        } else {
            // Where most of the others look the same, they all have their
            // item elsewhere, so this place is this screen's.
            let mut alone = Vec::new();
            for part in parts.into_iter().filter(is_candidate) {
                if late() {
                    return Err(Late);
                }
                let looks = numbered(compared.iter().filter(|member| **member != screen).map(|member| self.look(*member, &part)));
                let mut counts = vec![0_usize; looks.count];
                for look in &looks.of {
                    if let Some(count) = counts.get_mut(*look) {
                        *count += 1;
                    }
                }
                if counts.iter().max().is_some_and(|most| most * 2 > looks.of.len()) {
                    alone.push(part);
                }
            }
            alone
        };
        Ok(Found::of(alone))
    }

    /// Which of the two parts that `screen` and `other` both change is the
    /// item `screen` has chosen: the one that all that says something says.
    fn of_two(&self, screen: usize, other: usize, one: &Area, two: &Area) -> Result<Area, Unplaced> {
        let is_highlighted = |part: &Area| self.highlighted(screen).any(|place| place.within(part).is_some());
        let highlighted = match (is_highlighted(one), is_highlighted(two)) {
            (true, false) => Some(*one),
            (false, true) => Some(*two),
            (true, true) | (false, false) => None,
        };
        let told = [highlighted, self.by_the_keys(screen, other, one, two), self.marked(screen, other, one, two)];
        settled(told.into_iter().flatten())
    }

    /// Which of the two parts has a mark on `screen`, as the other has one on
    /// `other`: something drawn where the other screen, whose picture of the
    /// part is another, draws nothing.
    fn marked(&self, screen: usize, other: usize, one: &Area, two: &Area) -> Option<Area> {
        let (mine, theirs) = (self.not_on(screen, other)?, self.not_on(other, screen)?);
        // Whether the mark in `part` is on `screen`.
        let is_mine = |part: &Area| {
            let part = self.on_page(screen, part)?;
            let (here, there) = ((self.ink)(&mine, &part)?, (self.ink)(&theirs, &part)?);
            let (here, there) = (here.rgba.as_chunks::<4>().0, there.rgba.as_chunks::<4>().0);
            // Seen on one, and next to nothing on the other.
            let only = |on: &[[u8; 4]], off: &[[u8; 4]]| on.iter().zip(off).filter(|(on, off)| on[3] >= 128 && off[3] < 32).count();
            let (more, less) = (only(here, there), only(there, here));
            let is_mark = |mark: usize, rest: usize| mark >= MARK_PIXELS.max(here.len() / MARK_SHARE) && rest * 8 <= mark;
            match (is_mark(more, less), is_mark(less, more)) {
                (true, false) => Some(true),
                (false, true) => Some(false),
                (true, true) | (false, false) => None,
            }
        };
        match (is_mine(one)?, is_mine(two)?) {
            (true, false) => Some(*one),
            (false, true) => Some(*two),
            (true, true) | (false, false) => None,
        }
    }

    /// What `screen` shows and `other` does not, in the order it is drawn.
    fn not_on(&self, screen: usize, other: usize) -> Option<Vec<Labelled>> {
        let theirs: HashSet<(&Label, Rect)> = self.screens.get(other)?.labels.iter().map(|labelled| (&labelled.label, labelled.place)).collect();
        Some(self.screens.get(screen)?.labels.iter().filter(|labelled| !theirs.contains(&(&labelled.label, labelled.place))).cloned().collect())
    }

    /// The things a screen shows at `part`.
    fn look(&self, screen: usize, part: &Area) -> Vec<usize> {
        self.things(screen).iter().copied().filter(|thing| self.place(*thing).is_some_and(|place| place.within(part).is_some())).collect()
    }

    /// Which of two places is the item `screen` has chosen, when the other
    /// is the one `other` has: the key that moves the highlight tells along
    /// its own axis. `None` when no key does, as where the highlight wraps
    /// around, and when two disagree.
    fn by_the_keys(&self, screen: usize, other: usize, one: &Area, two: &Area) -> Option<Area> {
        let leads = |from, to, key| self.moved(from, key) == Some(to);
        // Whether `screen` has the one of the two that lies before the other
        // along an axis.
        let is_before = |on: RemoteKey, back: RemoteKey| {
            let ahead = leads(screen, other, on) || leads(other, screen, back);
            let behind = leads(screen, other, back) || leads(other, screen, on);
            (ahead != behind).then_some(ahead)
        };
        let lies = |from: fn(&Area) -> (i64, i64)| {
            let ((start, end), (other_start, other_end)) = (from(one), from(two));
            if end <= other_start {
                Some((*one, *two))
            } else if other_end <= start {
                Some((*two, *one))
            } else {
                None
            }
        };
        let mut told = None;
        for (before, order) in [
            (is_before(RemoteKey::Right, RemoteKey::Left), lies(|area| (area.left, area.right))),
            (is_before(RemoteKey::Down, RemoteKey::Up), lies(|area| (area.top, area.bottom))),
        ] {
            let Some(before) = before else { continue };
            let (first, second) = order?;
            let place = if before { first } else { second };
            if told.is_some_and(|told| told != place) {
                return None;
            }
            told = Some(place);
        }
        told
    }

    /// The items of a page. One that does nothing at a place not known is
    /// none, and one seen twice at one place is one.
    fn items(&self, group: &Group, page_of: &[Option<usize>], automatic: &Automatic) -> Vec<Item> {
        let mut items: Vec<Item> = Vec::new();
        for (screen, zone) in &group.zones {
            let (plays, page, is_known) = self.done(*screen, page_of, automatic);
            if zone.is_err() && plays.is_empty() && page.is_none() && is_known {
                continue;
            }
            let is_same = |item: &Item| zone.is_ok() && item.zone == *zone && item.plays == plays && item.page == page && item.is_known == is_known;
            if items.iter().any(is_same) {
                continue;
            }
            let resting = zone.ok().and_then(|zone| self.resting(*screen, &zone, group));
            items.push(Item { screen: *screen, resting, zone: *zone, plays, page, is_known });
        }
        // What lies on top last: the smaller of two is what is aimed at.
        items.sort_by_key(|item| Reverse(item.zone.map_or(i64::MAX, |zone| zone.size())));
        items
    }

    /// What Enter does on a screen: what plays, the page it lands on, and
    /// whether that is all of it.
    fn done(&self, screen: usize, page_of: &[Option<usize>], automatic: &Automatic) -> (Vec<DrawnTarget>, Option<usize>, bool) {
        let unknown = (Vec::new(), None, false);
        let Some(step) = self.step(screen, RemoteKey::Enter) else {
            // A key that was not tried may do anything.
            return if self.screens.get(screen).is_some_and(|screen| screen.untried.is_some()) { unknown } else { (Vec::new(), None, true) };
        };
        if step.more_plays > 0 || step.plays.len() > MAX_TARGETS || matches!(step.led, KeyLed::Unrecorded | KeyLed::Cancelled) {
            return unknown;
        }
        let to = led_to(step);
        // What runs behind the page it lands on, be it the one it is on, is
        // nothing the item is for.
        let lands = to.or(matches!(step.led, KeyLed::Stayed).then_some(screen));
        let behind = lands.and_then(|at| self.screens.get(at)).filter(|screen| !screen.labels.is_empty()).and_then(|screen| screen.playing);
        let number = |stream: Option<u32>| stream.and_then(|number| u16::try_from(number).ok());
        let plays = step.plays.iter().map(|played| DrawnTarget {
            item: played.play_item,
            mark: played.mark,
            audio: number(played.selected.audio),
            subtitle: number(played.selected.subtitle),
            angle: number(played.selected.angle),
            at_startup: automatic.startup.contains(&played.playlist),
            behind_menu: automatic.background.contains(&played.playlist) || behind == Some(played.playlist),
            ..DrawnTarget::new(DrawnTargetKind::Playlist, Some(played.playlist))
        });
        (plays.collect(), to.and_then(|to| page_of.get(self.awake(to)).copied().flatten()), true)
    }

    /// The screen that shows `zone` as most of the page's others do, without
    /// the ones whose own item is there.
    fn resting(&self, screen: usize, zone: &Area, group: &Group) -> Option<usize> {
        let others: Vec<usize> = group
            .zones
            .iter()
            .filter(|(other, at)| *other != screen && self.is_whole(*other) && !at.is_ok_and(|at| at.covers(zone)))
            .map(|(other, _)| *other)
            .collect();
        let looks = numbered(others.iter().map(|other| self.look(*other, zone)));
        let mut seen: Vec<(usize, Option<usize>)> = vec![(0, None); looks.count];
        for (look, other) in looks.of.iter().zip(&others) {
            if let Some((count, first)) = seen.get_mut(*look) {
                *count += 1;
                first.get_or_insert(*other);
            }
        }
        // The first of the most: `max_by_key` alone gives the last.
        seen.into_iter().rev().max_by_key(|(count, _)| *count).and_then(|(_, first)| first)
    }

    /// The page each arrow key of the page `number` leads to from most of
    /// its screens, the one found first where two are as many.
    fn links(&self, group: &Group, number: usize, page_of: &[Option<usize>]) -> [Option<usize>; 4] {
        ARROWS.map(|key| {
            let mut counts: HashMap<usize, usize> = HashMap::new();
            for (screen, _) in &group.zones {
                let to = self.moved(*screen, key).and_then(|to| page_of.get(to).copied().flatten());
                if let Some(to) = to.filter(|to| *to != number) {
                    *counts.entry(to).or_default() += 1;
                }
            }
            counts.into_iter().max_by_key(|(page, count)| (*count, Reverse(*page))).map(|(page, _)| page)
        })
    }
}

/// Where an item is: one part, or several that lie apart.
struct Found {
    parts: Vec<Area>,
    around: Area,
}

impl Found {
    fn of(parts: Vec<Area>) -> Result<Self, Unplaced> {
        let around = parts.iter().copied().reduce(|one, two| one.around(&two)).ok_or(Unplaced::SeveralParts)?;
        Ok(Self { parts, around })
    }

    /// What is around all of it.
    fn area(&self) -> Area {
        self.around
    }
}

/// The one place that all of `told` say.
fn settled(mut told: impl Iterator<Item = Area>) -> Result<Area, Unplaced> {
    let place = told.next().ok_or(Unplaced::SeveralParts)?;
    if told.all(|other| other == place) { Ok(place) } else { Err(Unplaced::Disagreement) }
}

/// Which of two parts `mark` is beside: the only one in its row, or the one
/// at most half as far along it as the other. A mark is no larger than what
/// it marks; anything larger is something else.
fn beside(mark: &Area, one: &Area, two: &Area) -> Option<Area> {
    let away = |part: &Area| {
        let is_in_row = mark.top < part.bottom && part.top < mark.bottom && mark.size() <= part.size();
        is_in_row.then(|| (part.left - mark.right).max(mark.left - part.right).max(0))
    };
    match (away(one), away(two)) {
        (Some(_), None) => Some(*one),
        (None, Some(_)) => Some(*two),
        (Some(first), Some(second)) if first * 2 <= second && first < second => Some(*one),
        (Some(first), Some(second)) if second * 2 <= first && second < first => Some(*two),
        (Some(_), Some(_)) | (None, None) => None,
    }
}

/// How many numbers two sorted lists share.
fn shared(one: &[usize], two: &[usize]) -> usize {
    let mut two = two.iter().peekable();
    one.iter()
        .filter(|thing| {
            while two.next_if(|other| other < thing).is_some() {}
            two.next_if_eq(thing).is_some()
        })
        .count()
}

/// The places that lie together as one each. Each place that joins others
/// takes at least one part away, so this is quadratic in their number, which
/// the caller bounds.
fn together(places: &[Area]) -> Vec<Area> {
    let mut parts: Vec<Area> = Vec::new();
    for place in places {
        let mut whole = *place;
        while let Some(near) = parts.iter().position(|part| part.is_near(&whole)) {
            whole = whole.around(&parts.swap_remove(near));
        }
        parts.push(whole);
    }
    parts.sort_unstable_by_key(|part| (part.top, part.left));
    parts
}

#[cfg(test)]
#[path = "pages_tests.rs"]
mod tests;
