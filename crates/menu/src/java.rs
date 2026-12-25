//! A disc's Java (BD-J) menu, run and drawn: its files go in, and its pages
//! come out as the frame a worker sends ([`scryer_transcode_link::menu_pages`]).
//!
//! 1. [`walk`] runs the menu's program and presses its keys.
//! 2. [`make`] works out the pages and where their items are (`pages`),
//!    draws each page and each item (`draw`), and encodes the pictures.
//!    Each item's picture goes onto a [`Reel`] first, which the caller has
//!    ffmpeg read.
//! 3. The caller hands back what was read ([`Made::read`]) and takes the
//!    frame ([`Made::frame`]).
//!
//! Nothing here starts a process, writes a file or looks at a clock: the
//! caller gives what is needed. A walk's state is of one thread, so both
//! steps run on one; [`Made`] can leave it.
//!
//! # Memory
//!
//! The walk is bounded by its own limits ([`walk`]). Its runs and saved states
//! are gone before the first picture is drawn. Drawing then holds at most: the
//! menu's files, which the caller has read; the map, 64 MiB of labels; 128 MiB of decoded images, and
//! one of 64 MiB with its file while it is decoded; one page's canvas of
//! 64 MiB and the encoder's working memory for it, about ten times as much
//! for a page of the largest size and 90 MiB for one of 1920 by 1080; 64 MiB
//! of items' pictures waiting for a reel, and the reel of 16 MiB; and the
//! encoded pictures, 128 MiB in all. The frame is made of those, so for that
//! moment they are there as they are and once more as base64, a third longer.

mod disc;
mod draw;
mod images;
mod pages;
#[cfg(test)]
mod testing;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use scryer_transcode_bdj::{
    BdjError, DiscTree, Label, Labelled, Limits, MenuMap, RunEnd, Untried, WalkFault, WalkFaultKind, WalkLimits, WalkStop, walk_menu_until,
};
use scryer_transcode_command::menu_text::{MAX_MENU_PICTURES, MenuArea, PictureText, Reel, Rgba};
use scryer_transcode_link::menu_pages::{
    DrawnButton, DrawnPage, MAX_MENU_TARGETS, MAX_PICTURE_BYTES, MAX_PICTURES_BYTES, MenuPagesError, MenuPagesFacts, MenuPagesFault, MenuPagesKind,
    MenuPagesPartial, MenuPagesSource, MenuPagesState, MenuReading, NoPage, PageBackground, PageLinks, ReadingPlace, ReadingResult, encode, text,
};
use scryer_transcode_link::navigation_fault::{IoFault, IoFaultKind, NavigationFault, NavigationFaultKind};

use crate::Picture;
use crate::disc_pages::PictureKind;
use crate::webp::webp;
pub use disc::DiscFiles;
use draw::{Late, paint};
use images::Images;
pub use images::{ImageFault, ImageFaults};
pub use pages::Unplaced;
use pages::{Area, Item, Page, Plan, plane};

/// The most instructions a walk runs.
const WALK_INSTRUCTIONS: u64 = 30_000_000_000;
/// The most bytes of saved states a walk keeps.
const WALK_SNAPSHOTS: u64 = 512 << 20;
/// How long making the pages and their pictures may take.
pub const DRAWING_BOUND: Duration = Duration::from_secs(600);
/// The most grey pixels of one reel, and so a fourth of the bytes of the
/// pictures waiting for it. Larger ones would only be held longer.
const REEL_PIXELS: usize = 16 << 20;
/// The most reels of a menu: 8,192 pictures. What is past them is not read.
const MAX_REELS: usize = 16;
/// What a reel may add to each side of its pictures.
const REEL_MARGIN: usize = 64;
/// Why there are no pages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    /// The caller asked for it.
    Stopped,
    Fault(NoPage),
}

/// What [`make`] takes from its caller.
pub struct Work<'a> {
    /// Asked often; whether to end.
    pub stop: &'a dyn Fn() -> bool,
    /// The time since any fixed moment.
    pub clock: &'a dyn Fn() -> Duration,
    /// How long the caller gives it, where that is less than
    /// [`DRAWING_BOUND`].
    pub bound: Duration,
    /// Takes each reel, with the number each of its pictures is read by
    /// ([`Made::read`]) in the order of its frames.
    pub reel: &'a mut dyn FnMut(Reel, Vec<usize>),
}

/// Press every key of the menu on `disc`, until `stop` says to end, or `late`
/// that it has taken as long as it may: then what it has found is given back.
pub fn walk(disc: Rc<dyn DiscTree>, stop: &dyn Fn() -> bool, late: &dyn Fn() -> bool) -> Result<MenuMap, Ended> {
    let limits = WalkLimits { instructions: WALK_INSTRUCTIONS, snapshot_bytes: WALK_SNAPSHOTS, ..WalkLimits::default() };
    let map = walk_menu_until(disc, Limits::default(), &limits, &|| stop() || late());
    if stop() {
        return Err(Ended::Stopped);
    }
    map.map_err(|error| Ended::Fault(no_page(&error)))
}

fn no_page(error: &BdjError) -> NoPage {
    NoPage { fault: fault_of(error), file: file_of(error) }
}

fn fault_of(error: &BdjError) -> MenuPagesFault {
    match error {
        BdjError::MissingFile { .. } => MenuPagesFault::FileMissing,
        BdjError::UnreadableFile { .. } => MenuPagesFault::FileUnreadable,
        BdjError::MalformedFile { .. } => MenuPagesFault::FileMalformed,
        BdjError::MalformedClass { .. } | BdjError::MalformedCode { .. } => MenuPagesFault::CodeMalformed,
        BdjError::UnsupportedInstruction { .. } => MenuPagesFault::CodeUnsupported,
        BdjError::Limit { .. } => MenuPagesFault::LimitReached,
        BdjError::NoJavaTitle => MenuPagesFault::NoJavaTitle,
    }
}

/// The disc's file `error` is about.
fn file_of(error: &BdjError) -> Option<NavigationFault> {
    let (kind, io, path) = match error {
        BdjError::MissingFile { path } => (NavigationFaultKind::FileNotOpened, Some(IoFault { kind: IoFaultKind::NotFound, code: None }), path),
        BdjError::UnreadableFile { path } => (NavigationFaultKind::FileNotRead, None, path),
        BdjError::MalformedFile { path, .. } => (NavigationFaultKind::FileMalformed, None, path),
        // Of a class, and in no file of its own.
        BdjError::MalformedClass { .. } | BdjError::MalformedCode { .. } | BdjError::UnsupportedInstruction { .. } => return None,
        BdjError::Limit { .. } | BdjError::NoJavaTitle => return None,
    };
    Some(NavigationFault { io, ..NavigationFault::new(kind) }.naming(path))
}

/// The finished pages of a menu.
#[derive(Debug)]
pub struct Made {
    state: MenuPagesState,
    pages: Vec<DrawnPage>,
    /// WebP files: pages' stills are lossy, items' pictures lossless.
    pictures: Vec<Vec<u8>>,
    /// The items, as a page and a place on it, that show the picture read by
    /// each number.
    shown_on: Vec<Vec<(usize, usize)>>,
    /// For each item of each page the screen of the walk that has it chosen,
    /// and why it has no place if it has none.
    pub found: Vec<Vec<(usize, Option<Unplaced>)>>,
    /// The images that had no picture, by why.
    pub images: ImageFaults,
    /// How many pictures the encoder refused or made too long to send.
    pub unencoded: u32,
}

impl Made {
    pub fn state(&self) -> &MenuPagesState {
        &self.state
    }

    pub fn pages(&self) -> &[DrawnPage] {
        &self.pages
    }

    pub fn pictures(&self) -> &[Vec<u8>] {
        &self.pictures
    }

    /// How many items that play something have no place, by why.
    pub fn unplaced(&self) -> impl Iterator<Item = (Unplaced, usize)> {
        let items = || self.pages.iter().zip(&self.found).flat_map(|(page, found)| page.buttons.iter().zip(found));
        let count = move |why: Unplaced| items().filter(|(button, (_, found))| *found == Some(why) && !button.targets.is_empty()).count();
        Unplaced::ALL.into_iter().map(move |why| (why, count(why))).filter(|(_, count)| *count > 0)
    }

    /// The picture with this number says `found`.
    pub fn read(&mut self, number: usize, found: PictureText) {
        let result = ReadingResult::from(found);
        for (page, item) in self.shown_on.get(number).into_iter().flatten() {
            let button = self.pages.get_mut(*page).and_then(|page| page.buttons.get_mut(*item));
            for reading in button.into_iter().flat_map(|button| &mut button.readings) {
                reading.result = result.clone();
            }
        }
    }

    /// The state of the menu, and the frame that has the same. `menu_hash`
    /// is that of the files it was run from ([`DiscFiles::menu_hash`]).
    pub fn frame(self, source: MenuPagesSource, menu_hash: [u8; 32]) -> Result<(MenuPagesState, Vec<u8>), MenuPagesError> {
        let Self { state, pages, pictures, .. } = self;
        // Neither the disc nor its program says which language it is in.
        let facts = MenuPagesFacts { kind: MenuPagesKind::Java, state, source, language: None, menu_hash, pages };
        let frame = encode(&facts, &pictures)?;
        Ok((facts.state, frame))
    }
}

/// The pages of a walked menu, drawn from the images of `disc`.
pub fn make(map: &MenuMap, disc: &dyn DiscTree, work: Work<'_>) -> Result<Made, Ended> {
    let Work { stop, clock, bound, reel } = work;
    if stop() {
        return Err(Ended::Stopped);
    }
    let (started, bound) = (clock(), bound.min(DRAWING_BOUND));
    let late = || stop() || clock().saturating_sub(started) > bound;
    let images = RefCell::new(Images::of(disc));
    let ink = |labels: &[Labelled], shown: &Area| paint(labels, shown, &mut images.borrow_mut(), &late).ok().flatten();
    let plan = Plan::of(map, &ink, &late);
    if stop() {
        return Err(Ended::Stopped);
    }
    let mut studio = Studio { map, images: images.into_inner(), late: &late, encoded: Encoded::default(), reels: Reels::of(reel) };
    let (mut drawn, mut cut) = (HashMap::new(), None);
    let mut is_drawn = Vec::with_capacity(plan.pages.len());
    for page in &plan.pages {
        let made = if cut.is_some() { Ok(None) } else { studio.page(page) };
        if stop() {
            return Err(Ended::Stopped);
        }
        let made = made.unwrap_or_else(|reason| {
            cut = Some(reason);
            None
        });
        is_drawn.push(made.is_some());
        drawn.extend(page.screens.first().copied().zip(made));
    }
    studio.reels.flush();
    let kept = plan.only(&is_drawn);
    if kept.pages.is_empty() {
        return Err(Ended::Fault(if plan.late || cut.is_some() { MenuPagesFault::LimitReached.into() } else { pageless(map) }));
    }
    let Studio { images, encoded, reels, .. } = studio;
    let mut made = Made {
        state: state_of(map, &plan, cut, images.faults.total() > 0 || encoded.refused > 0),
        pages: Vec::with_capacity(kept.pages.len()),
        pictures: Vec::new(),
        found: Vec::with_capacity(kept.pages.len()),
        shown_on: vec![Vec::new(); reels.numbers.len()],
        images: images.faults,
        unencoded: encoded.refused,
    };
    let mut pictures = Sent { of: encoded.pictures.into_iter().map(Some).collect(), numbers: HashMap::new(), sent: Vec::new() };
    let mut targets = 0;
    for page in &kept.pages {
        // Each kept page was drawn.
        let Some(Inked { width, height, still, items }) = page.screens.first().and_then(|screen| drawn.remove(screen)) else { continue };
        let number = made.pages.len();
        for (place, item) in items.iter().enumerate() {
            if let Some(shown) = item.number.and_then(|number| made.shown_on.get_mut(number)) {
                shown.push((number, place));
            }
        }
        made.found.push(page.items.iter().map(|item| (item.screen, item.zone.err())).collect());
        let [left, right, top, bottom] = page.links.map(place);
        made.pages.push(DrawnPage {
            width,
            height,
            still: pictures.send(still),
            // No frame is taken of the video behind it.
            background: PageBackground::None,
            buttons: page.items.iter().zip(items).map(|(item, drawn)| finished(page, item, drawn, &mut targets, &mut pictures)).collect(),
            links: PageLinks { left, right, top, bottom },
            ..DrawnPage::default()
        });
    }
    made.pictures = pictures.sent;
    if targets > MAX_MENU_TARGETS && made.state == MenuPagesState::Complete {
        made.state = MenuPagesState::Partial(MenuPagesPartial::LimitReached);
    }
    Ok(made)
}

/// A place in a list whose length the frame bounds.
fn place(at: Option<usize>) -> Option<u16> {
    at.and_then(|at| u16::try_from(at).ok())
}

/// The button of `item`. `targets` is how many targets the buttons have
/// asked for: one that asks for more than the menu may have gets none.
fn finished(page: &Page, item: &Item, drawn: InkedItem, targets: &mut usize, pictures: &mut Sent) -> DrawnButton {
    // The playlist an item plays, when it plays no other.
    let only = |item: &Item| {
        let first = item.plays.first()?.number?;
        item.plays.iter().all(|play| play.number == Some(first)).then_some(first)
    };
    let playlist = only(item);
    let size = |side: i64| u16::try_from(side).ok();
    let area = item
        .zone
        .ok()
        .and_then(|zone| Some(MenuArea { x: size(zone.left)?, y: size(zone.top)?, width: size(zone.width())?, height: size(zone.height())? }));
    *targets += item.plays.len();
    DrawnButton {
        area,
        targets: if *targets > MAX_MENU_TARGETS { Vec::new() } else { item.plays.clone() },
        page: place(item.page),
        playlist_repeated: playlist.is_some() && page.items.iter().filter(|other| only(other) == playlist).count() > 1,
        normal: pictures.send(drawn.normal),
        chosen: pictures.send(drawn.chosen),
        written: drawn.written,
        readings: drawn.pictured.then_some(MenuReading { place: ReadingPlace::Picture, area, result: ReadingResult::NotAttempted }).into_iter().collect(),
        ..DrawnButton::default()
    }
}

/// The pictures that pages still name, renumbered as they are asked for.
struct Sent {
    of: Vec<Option<Vec<u8>>>,
    numbers: HashMap<usize, u16>,
    sent: Vec<Vec<u8>>,
}

impl Sent {
    fn send(&mut self, picture: Option<usize>) -> Option<u16> {
        let picture = picture?;
        if let Some(number) = self.numbers.get(&picture) {
            return Some(*number);
        }
        let bytes = self.of.get_mut(picture)?.take()?;
        let number = u16::try_from(self.sent.len()).ok()?;
        self.sent.push(bytes);
        self.numbers.insert(picture, number);
        Some(number)
    }
}

/// Why pictures were left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cut {
    Late,
    PictureBytes,
}

impl From<Late> for Cut {
    fn from(Late: Late) -> Self {
        Self::Late
    }
}

/// How much of the menu is there. Of several reasons why not all of it is,
/// the first in the order of [`MenuPagesPartial`] is said.
fn state_of(map: &MenuMap, plan: &Plan, cut: Option<Cut>, unshown: bool) -> MenuPagesState {
    let is_strayed = |fault: &WalkFault| matches!(fault.kind, WalkFaultKind::Strayed { .. });
    let walk = map.stopped.map(|stopped| match stopped {
        WalkStop::Depth => MenuPagesPartial::WalkDepth,
        WalkStop::Screens => MenuPagesPartial::WalkScreens,
        WalkStop::Instructions => MenuPagesPartial::WalkInstructions,
        // The caller's time for it ran out.
        WalkStop::Cancelled => MenuPagesPartial::DrawingDeadline,
    });
    let drawing = cut.or(plan.late.then_some(Cut::Late)).map(|cut| match cut {
        Cut::Late => MenuPagesPartial::DrawingDeadline,
        Cut::PictureBytes => MenuPagesPartial::PictureBytesLimit,
    });
    let strayed = map.screens.iter().any(|screen| screen.untried == Some(Untried::Strayed)) || map.faults.iter().any(is_strayed);
    let single = [
        (plan.more, MenuPagesPartial::PageLimit),
        (strayed, MenuPagesPartial::Strayed),
        (map.faults.iter().any(|fault| !is_strayed(fault)), MenuPagesPartial::PathEnded),
        (unshown, MenuPagesPartial::PicturesMissing),
    ];
    let reason = walk.or(drawing).or(single.into_iter().find_map(|(holds, reason)| holds.then_some(reason)));
    reason.map_or(MenuPagesState::Complete, MenuPagesState::Partial)
}

/// Why a walked menu has no page.
fn pageless(map: &MenuMap) -> NoPage {
    let ended = map.faults.iter().find_map(|fault| match &fault.kind {
        WalkFaultKind::Ended(end) if fault.keys.is_empty() => Some(end),
        WalkFaultKind::Ended(_) | WalkFaultKind::Strayed { .. } => None,
    });
    let fault = match ended {
        Some(RunEnd::Failed(error)) => return no_page(error),
        Some(RunEnd::UncaughtException { .. } | RunEnd::Finished | RunEnd::LeftJava { .. } | RunEnd::Idle) => MenuPagesFault::ProgramEnded,
        None if map.stopped.is_some() => MenuPagesFault::LimitReached,
        None => MenuPagesFault::NoPage,
    };
    fault.into()
}

struct Inked {
    width: u16,
    height: u16,
    still: Option<usize>,
    /// One for each of the page's.
    items: Vec<InkedItem>,
}

#[derive(Default)]
struct InkedItem {
    normal: Option<usize>,
    chosen: Option<usize>,
    /// Whether it has a picture to read.
    pictured: bool,
    /// What that is read by; `None` when it is not read.
    number: Option<usize>,
    written: Option<String>,
}

/// Draws the pages of one menu.
struct Studio<'a> {
    map: &'a MenuMap,
    images: Images<'a>,
    late: &'a dyn Fn() -> bool,
    encoded: Encoded,
    reels: Reels<'a>,
}

impl Studio<'_> {
    fn paint(&mut self, screen: usize, shown: &Area) -> Result<Option<Picture>, Cut> {
        let Some(screen) = self.map.screens.get(screen) else { return Ok(None) };
        Ok(paint(&screen.labels, shown, &mut self.images, self.late)?)
    }

    /// `None` for a page of a size no page has.
    fn page(&mut self, page: &Page) -> Result<Option<Inked>, Cut> {
        let Some((first, whole)) = page.screens.first().and_then(|first| Some((*first, plane(self.map.screens.get(*first)?)?))) else { return Ok(None) };
        let (Ok(width), Ok(height)) = (u16::try_from(whole.width()), u16::try_from(whole.height())) else { return Ok(None) };
        let still = match self.paint(first, &whole)? {
            Some(still) => self.encoded.keep(&still, PictureKind::Still)?,
            None => None,
        };
        let mut items = Vec::with_capacity(page.items.len());
        for item in &page.items {
            items.push(self.item(item)?);
        }
        Ok(Some(Inked { width, height, still, items }))
    }

    fn item(&mut self, item: &Item) -> Result<InkedItem, Cut> {
        let Ok(zone) = item.zone else { return Ok(InkedItem::default()) };
        let normal = match item.resting {
            Some(screen) => self.paint(screen, &zone)?,
            None => None,
        };
        let chosen = self.paint(item.screen, &zone)?;
        // What it looks like while it is not chosen is read, and what it
        // looks like otherwise only where nothing else is known.
        let pictured = normal.is_some() || chosen.is_some();
        let number = normal.as_ref().or(chosen.as_ref()).and_then(|picture| self.reels.add(picture));
        let mut keep = |picture: Option<Picture>| picture.map_or(Ok(None), |picture| self.encoded.keep(&picture, PictureKind::Button));
        Ok(InkedItem { normal: keep(normal)?, chosen: keep(chosen)?, pictured, number, written: self.written_on(item.screen, &zone) })
    }

    /// The text the program wrote at `zone` of a screen, from the top left.
    /// Text that lies there by less than half is another item's.
    fn written_on(&self, screen: usize, zone: &Area) -> Option<String> {
        let labels = &self.map.screens.get(screen)?.labels;
        let mut lines: Vec<(i64, i64, &str)> = labels
            .iter()
            .filter_map(|labelled| {
                let Label::Text { text, .. } = &labelled.label else { return None };
                let place = Area::of(&labelled.place)?;
                let inside = place.within(zone)?;
                let is_here = inside.width() * 2 > place.width() && inside.height() * 2 > place.height();
                let is_seen = labelled.seen.iter().filter_map(Area::of).any(|part| part.within(zone).is_some());
                (is_here && is_seen).then_some((place.top, place.left, &**text))
            })
            .collect();
        lines.sort_by_key(|(top, left, _)| (*top, *left));
        text(&lines.iter().map(|(.., line)| *line).collect::<Vec<_>>().join(" "))
    }
}

/// What tells one picture from another: its size and the BLAKE3 of its
/// pixels.
type Look = (u16, u16, [u8; 32]);

fn look_of(picture: &Picture) -> Look {
    (picture.width, picture.height, scryer_transcode_link::blake3_digest(&picture.rgba))
}

/// The encoded pictures, equal ones once.
#[derive(Default)]
struct Encoded {
    /// `None` for one that cannot be sent.
    known: HashMap<(Look, PictureKind), Option<usize>>,
    pictures: Vec<Vec<u8>>,
    bytes: u64,
    refused: u32,
}

impl Encoded {
    fn keep(&mut self, picture: &Picture, kind: PictureKind) -> Result<Option<usize>, Cut> {
        let look = (look_of(picture), kind);
        if let Some(known) = self.known.get(&look) {
            return Ok(*known);
        }
        let Some(bytes) = webp(kind, picture).filter(|bytes| bytes.len() as u64 <= MAX_PICTURE_BYTES) else {
            self.refused = self.refused.saturating_add(1);
            self.known.insert(look, None);
            return Ok(None);
        };
        let length = self.bytes.saturating_add(bytes.len() as u64);
        if length > MAX_PICTURES_BYTES {
            return Err(Cut::PictureBytes);
        }
        self.bytes = length;
        self.pictures.push(bytes);
        let number = Some(self.pictures.len() - 1);
        self.known.insert(look, number);
        Ok(number)
    }
}

/// The items' pictures on their way to be read, equal ones once.
struct Reels<'a> {
    take: &'a mut dyn FnMut(Reel, Vec<usize>),
    numbers: HashMap<Look, usize>,
    waiting: Vec<(usize, Picture)>,
    /// The largest sides among `waiting`: every frame of a reel has them.
    sides: (usize, usize),
    /// How many were given to `take`.
    taken: usize,
}

impl<'a> Reels<'a> {
    fn of(take: &'a mut dyn FnMut(Reel, Vec<usize>)) -> Self {
        Self { take, numbers: HashMap::new(), waiting: Vec::new(), sides: (0, 0), taken: 0 }
    }

    /// The number the picture is read by; `None` past the last reel.
    fn add(&mut self, picture: &Picture) -> Option<usize> {
        let look = look_of(picture);
        if let Some(number) = self.numbers.get(&look) {
            return Some(*number);
        }
        let sides =
            |(width, height): (usize, usize)| (width.max(usize::from(picture.width) + REEL_MARGIN), height.max(usize::from(picture.height) + REEL_MARGIN));
        let (width, height) = sides(self.sides);
        if self.waiting.len() >= MAX_MENU_PICTURES || width * height * (self.waiting.len() + 1) > REEL_PIXELS {
            self.flush();
        }
        if self.taken >= MAX_REELS {
            return None;
        }
        self.sides = sides(self.sides);
        let number = self.numbers.len();
        self.numbers.insert(look, number);
        self.waiting.push((number, picture.clone()));
        Some(number)
    }

    fn flush(&mut self) {
        let waiting = std::mem::take(&mut self.waiting);
        self.sides = (0, 0);
        let pictures = waiting.iter().map(|(_, picture)| Rgba { width: picture.width.into(), height: picture.height.into(), pixels: &picture.rgba });
        let Some(reel) = Reel::of(pictures) else { return };
        let numbers = reel.frames.iter().filter_map(|frame| waiting.get(*frame)).map(|(number, _)| *number).collect();
        drop(waiting);
        self.taken += 1;
        (self.take)(reel, numbers);
    }
}

#[cfg(test)]
#[path = "java_tests.rs"]
mod tests;
