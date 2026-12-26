//! The finished pages of a disc's own menu, a Blu-ray's HDMV menu or a DVD's:
//! each page's still over the video frame it is drawn on, its buttons cut out
//! of it chosen and not, what each leads to as the disc says it, and where
//! its words are.
//!
//! [`make`] draws the menu mediaprobe read. The frames come from the caller
//! ([`FrameSource`]) and the pictures go to it as they are drawn
//! ([`PictureSink`]), so nothing here decodes video, and only one page is
//! held decoded at a time. What a target names is looked up by whoever knows
//! the disc's titles; nothing here decides it.
//!
//! # What is drawn
//!
//! - A page's frame is the one the disc reader names. A DVD's video may still
//!   be fading in there; while the frame is all but one colour, later ones are
//!   looked at ([`LATER_MS`]), and the page is drawn over the first that shows
//!   something, or over the one after it when that does too. When none does,
//!   the page is as plain as that.
//! - A page's still is its frame with every button's not-chosen graphics over
//!   it, in the disc's order. It is opaque. A page without a frame
//!   ([`StillFrame`]) is its graphics alone, on a transparent page.
//! - A button's two pictures are cut from the page at the button's area: one
//!   from the still, and one from the page with that button in its selected
//!   look and every other one as it was. The selected look goes on top, since
//!   a disc lists alternatives of one place that a player never shows
//!   together. A state without graphics draws nothing, as a player does.
//! - A button without graphics for its normal state has no size on the disc.
//!   Its area is then that of its first other look.
//!
//! # Bounds
//!
//! [`MAX_PAGES`] pages, [`MAX_PAGE_BUTTONS`] buttons on one and
//! [`MAX_BUTTONS`] in all; page and image sides up to
//! [`IMAGE_SIDE_LIMIT`]; the images of a page within
//! [`MENU_BYTES`](crate::MENU_BYTES); [`MAX_PICTURES_BYTES`] of kept pictures;
//! [`MAX_LATER_FRAMES`] later frames; [`DRAWING_BOUND`] of the caller's clock. The caller's stop is asked at
//! every page and button. Held at once: the last frame and the page drawn
//! over it, each four bytes a pixel (8 MB for 1920x1080, 64 MB at the side
//! limit), one button's picture, and the kept pictures.

mod clip;
mod language;
mod painted;
mod wire;

use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use mediaprobe::MenuTargetKind;
use scryer_transcode_command::menu_text::{MAX_MENU_FRAME_MS, PictureText};

pub use clip::{Clip, Files};
pub use language::two_letter;
pub use painted::WordsPlace;
use painted::{areas, is_text, shows_no_words};
pub use wire::menu_hash;

use crate::dvd_walk::{Outcome, Shape, Walked};
pub use crate::webp::STILL_QUALITY;
use crate::webp::webp;

use crate::{
    Budget, ButtonState, ColourMatrix, DiscMenu, IMAGE_SIDE_LIMIT, Looks, MenuPage, MenuRect, MenuTarget, Picture, Placed, RenderError, check_page, check_side,
    draw_image, intersect, looks, palette_rgba,
};

/// The most pages drawn, as many as the reader reads.
pub const MAX_PAGES: usize = 256;
/// The most buttons of one page, as many as the reader reads.
pub const MAX_PAGE_BUTTONS: usize = 512;
/// The most buttons of a menu, all pages together.
pub const MAX_BUTTONS: usize = 16_384;
/// The most targets of one button. One with more is given none: a part of
/// them could name one title where the whole names several.
pub const MAX_TARGETS: usize = 64;
/// The most index titles of one page. One with more is given none, as a
/// button's targets.
pub const MAX_PAGE_TITLES: usize = 64;
/// The most targets of a menu, all buttons together.
pub const MAX_MENU_TARGETS: usize = 65_536;
/// The most bytes of one kept picture.
pub const MAX_PICTURE_BYTES: u64 = 16 << 20;
/// The most bytes of the kept pictures, all together.
pub const MAX_PICTURES_BYTES: u64 = 128 << 20;
/// How long after a DVD page's own frame, in milliseconds, later ones are
/// looked at when it is all but one colour.
pub const LATER_MS: [u32; 6] = [1_000, 2_000, 4_000, 8_000, 16_000, 32_000];
/// The most of those for a menu, all pages together.
pub const MAX_LATER_FRAMES: usize = 64;
/// How long making the pages may take, the frames' decoding included.
pub const DRAWING_BOUND: Duration = Duration::from_secs(600);

/// The frame a page is drawn over.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameAsk<'a> {
    /// The disc reader's name for the clip ([`Clip::of`]).
    pub clip: &'a str,
    /// The frame's time from the clip's first: the frame is the first at or
    /// after it. At most [`MAX_MENU_FRAME_MS`].
    pub time_ms: u32,
    /// The page's size, which the frame is to have.
    pub width: u16,
    pub height: u16,
    /// The matrix of the clip's colours when it does not say.
    pub matrix: ColourMatrix,
}

/// Why a frame could not be had.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FrameFault {
    /// The clip's name is not one of a stream file.
    ClipName,
    /// The clip's file is not there, or not whole yet.
    ClipMissing,
    /// The time is past [`MAX_MENU_FRAME_MS`].
    TooFarIn,
    /// The decoder cannot do it: something it needs is not built in.
    Unsupported,
    /// It took longer than it is given.
    TimedOut,
    /// The clip gave no frame there.
    NotDecoded,
    /// The frame is not of the size asked for.
    WrongSize,
    /// The caller asked the work to end.
    Stopped,
}

/// Gives the frames pages are drawn over.
pub trait FrameSource {
    /// The frame, in red, green, blue and alpha; its alpha is not used.
    fn frame(&mut self, ask: &FrameAsk<'_>) -> Result<Picture, FrameFault>;
}

/// What a picture is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PictureKind {
    /// A page's still.
    Still,
    /// A button's, chosen or not.
    Button,
}

/// Why a picture was not kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PictureFault {
    /// It cannot be kept; others can.
    Refused,
    /// The kept pictures would be past the room given.
    NoRoom,
}

/// Takes the pictures as they are drawn, each distinct one once. The first
/// kept is number 0, the next number 1.
pub trait PictureSink {
    /// Keep `picture` if it takes no more than `room` bytes, and say how many
    /// it takes.
    fn keep(&mut self, kind: PictureKind, picture: &Picture, room: u64) -> Result<u64, PictureFault>;
}

/// The pictures as they were drawn.
#[derive(Debug, Default)]
pub struct Plain(pub Vec<(PictureKind, Picture)>);

impl PictureSink for Plain {
    fn keep(&mut self, kind: PictureKind, picture: &Picture, room: u64) -> Result<u64, PictureFault> {
        let length = picture.rgba.len() as u64;
        if length > room {
            return Err(PictureFault::NoRoom);
        }
        self.0.push((kind, picture.clone()));
        Ok(length)
    }
}

/// The pictures as WebP files: a still lossy at [`STILL_QUALITY`], a button's
/// picture lossless.
#[derive(Debug, Default)]
pub struct Encoded(pub Vec<Vec<u8>>);

impl PictureSink for Encoded {
    fn keep(&mut self, kind: PictureKind, picture: &Picture, room: u64) -> Result<u64, PictureFault> {
        let bytes = webp(kind, picture).filter(|bytes| bytes.len() as u64 <= MAX_PICTURE_BYTES).ok_or(PictureFault::Refused)?;
        let length = bytes.len() as u64;
        if length > room {
            return Err(PictureFault::NoRoom);
        }
        self.0.push(bytes);
        Ok(length)
    }
}

/// What [`make`] takes from its caller.
pub struct Work<'a> {
    /// Asked at every page and button; whether to end.
    pub stop: &'a dyn Fn() -> bool,
    /// The time since any fixed moment.
    pub clock: &'a dyn Fn() -> Duration,
    /// How long the caller gives it, where that is less than
    /// [`DRAWING_BOUND`].
    pub bound: Duration,
    /// The language of a Blu-ray menu's playlist, by the playlist's number,
    /// as the disc writes it. A DVD's pages say theirs.
    pub language: &'a dyn Fn(u32) -> Option<String>,
    pub frames: &'a mut dyn FrameSource,
    pub pictures: &'a mut dyn PictureSink,
    /// Takes each picture whose words are to be read, once, by its number:
    /// that of a button whose graphics are not blank, while it is not chosen;
    /// and whether the button leads to a title.
    /// [`DiscPages::read_picture`] takes the answer.
    pub read: &'a mut dyn FnMut(usize, &Picture, bool),
}

/// The caller asked for the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stopped;

/// Which kind of disc the menu is of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscMenuKind {
    Hdmv,
    Dvd,
}

impl DiscMenuKind {
    /// Only a DVD's pages are program chains.
    pub fn of(menu: &DiscMenu) -> Self {
        if menu.pages.iter().any(|page| page.program_chain.is_some()) { Self::Dvd } else { Self::Hdmv }
    }
}

/// Whether a page's still has its video frame in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StillFrame {
    /// It does, and is opaque.
    Shown,
    /// The disc names no frame for the page.
    NoClip,
    /// The page is a pop-up menu, shown over whatever its title is showing.
    OverTitle,
    /// The page has a frame that could not be had.
    Failed(FrameFault),
    /// The drawing had ended before this page.
    NotDrawn,
}

/// A DVD page's place among its domain's menu program chains.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chain {
    /// The title set, 0 for the video manager.
    pub title_set: u8,
    pub number: u16,
}

/// Where one button's words are looked for, and what was read there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reading {
    pub place: WordsPlace,
    pub area: MenuRect,
    /// `None` until it is read.
    pub text: Option<PictureText>,
}

/// A button, with what the disc says of it unresolved.
#[derive(Debug, Clone, PartialEq)]
pub struct DiscButton {
    pub id: u16,
    pub auto_action: bool,
    /// Where it is on the page; `None` when nothing of it is.
    pub area: Option<MenuRect>,
    /// The numbers of its pictures.
    pub normal: Option<usize>,
    pub chosen: Option<usize>,
    /// In the order its commands reach them.
    pub targets: Vec<MenuTarget>,
    /// What running its commands came to, where they were run
    /// ([`DiscPages::walked`]). `targets` are then the walk's.
    pub ran: Option<Outcome>,
    /// Its own picture, or for a button whose graphics carry no words the
    /// areas of the page's frame they may be in, the likeliest first.
    pub readings: Vec<Reading>,
}

impl DiscButton {
    /// Whether it leads to a title, going by the kind of its targets alone.
    pub fn leads_to_title(&self) -> bool {
        leads_to_title(&self.targets)
    }
}

fn leads_to_title(targets: &[MenuTarget]) -> bool {
    targets.iter().any(|target| match target.kind {
        MenuTargetKind::Playlist | MenuTargetKind::Title | MenuTargetKind::Chapter => true,
        MenuTargetKind::Page | MenuTargetKind::Object | MenuTargetKind::Menu => false,
    })
}

/// A page, with what the disc says of it unresolved.
#[derive(Debug, Clone, PartialEq)]
pub struct DiscPage {
    /// The reader's id, which page targets name.
    pub id: u8,
    pub width: u16,
    pub height: u16,
    /// The playlist whose graphics it is of; a pop-up's title.
    pub playlist: Option<u32>,
    /// The index titles found to play that playlist.
    pub titles: Vec<u32>,
    pub chain: Option<Chain>,
    /// The shape a DVD's page is shown in, where the disc says it
    /// ([`DiscPages::walked`]). The page, its still and its buttons' areas are
    /// all in the pixels the video is stored in, whatever the shape.
    pub shape: Option<Shape>,
    pub pop_up: bool,
    /// Every button acts as soon as it is selected, so the page is never
    /// shown for a choice.
    pub passes_on: bool,
    /// As the disc writes it: two letters on a DVD, three on a Blu-ray.
    pub language: Option<String>,
    /// The disc reader's name for the clip its frame is in, and the time of
    /// the one it is drawn over.
    pub clip: Option<(String, u32)>,
    /// The number of its picture.
    pub still: Option<usize>,
    pub frame: StillFrame,
    pub buttons: Vec<DiscButton>,
}

/// What is not there. All zero for a whole menu.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Missing {
    /// Pages past [`MAX_PAGES`].
    pub pages: usize,
    /// Pages left out because the menu's buttons or targets are past their
    /// bound.
    pub crowded_pages: usize,
    /// Pages left out because a page cannot have their size.
    pub sizeless_pages: usize,
    /// Buttons past [`MAX_PAGE_BUTTONS`] of their page.
    pub buttons: usize,
    /// Buttons whose targets are past [`MAX_TARGETS`].
    pub targets: usize,
    /// Pages whose index titles are past [`MAX_PAGE_TITLES`].
    pub titles: usize,
    /// Pages whose frame could not be had.
    pub frames: usize,
    /// Pages whose graphics are malformed.
    pub graphics: usize,
    /// Pictures that could not be kept.
    pub pictures: usize,
    /// What ended the drawing before the last page: the pages from there on
    /// have what the disc says of them and no picture.
    pub cut: Option<Cut>,
}

impl Missing {
    /// Whether nothing is.
    pub fn is_nothing(&self) -> bool {
        *self == Self::default()
    }
}

/// What ended the drawing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cut {
    /// It took [`DRAWING_BOUND`], or what the caller gave it.
    Late,
    /// The pictures took [`MAX_PICTURES_BYTES`].
    PictureBytes,
}

/// The pages of a disc's menu.
#[derive(Debug, Clone, PartialEq)]
pub struct DiscPages {
    pub kind: DiscMenuKind,
    pub pages: Vec<DiscPage>,
    pub missing: Missing,
}

/// The areas of a page's frame to read, each once.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AreasToRead {
    /// Those of the buttons themselves.
    pub own: Vec<MenuRect>,
    /// Those around them.
    pub around: Vec<MenuRect>,
}

impl DiscPages {
    /// Note what running the menu's commands came to. The pages are of the
    /// menu that was [amended](Walked::amend) with it.
    pub fn walked(&mut self, walked: &Walked) {
        for page in &mut self.pages {
            page.shape = walked.shapes.get(&page.id).copied();
            for button in &mut page.buttons {
                button.ran = walked.buttons.get(&(page.id, button.id)).copied();
            }
        }
    }

    /// Note what was read of the picture `number`, for every button that is
    /// shown by it.
    pub fn read_picture(&mut self, number: usize, text: &PictureText) {
        for button in self.pages.iter_mut().flat_map(|page| &mut page.buttons) {
            if button.normal == Some(number) {
                button.readings.iter_mut().filter(|reading| reading.place == WordsPlace::Picture).for_each(|reading| reading.text = Some(text.clone()));
            }
        }
    }

    /// Note what was read in `area` of the frame of the page at `page`, for
    /// every button whose words may be there. Around a button there may be
    /// artwork and no words; what a recogniser makes of that is no text, and
    /// noted as none.
    pub fn read_area(&mut self, page: usize, area: MenuRect, text: &PictureText) {
        let Some(page) = self.pages.get_mut(page) else { return };
        let noise = matches!(text, PictureText::Read { text } if !is_text(text));
        for reading in page.buttons.iter_mut().flat_map(|button| &mut button.readings) {
            if reading.place != WordsPlace::Picture && reading.area == area {
                let around = reading.place != WordsPlace::OnButton;
                reading.text = Some(if noise && around { PictureText::Empty } else { text.clone() });
            }
        }
    }

    /// The areas of the frame of the page at `page` to read.
    pub fn areas_to_read(&self, page: usize) -> AreasToRead {
        let buttons = self.pages.get(page).map_or(&[][..], |page| &page.buttons);
        let mut seen = std::collections::HashSet::new();
        let mut of = |wanted: fn(WordsPlace) -> bool| -> Vec<MenuRect> {
            let there = buttons.iter().flat_map(|button| &button.readings).filter(|reading| wanted(reading.place));
            there.map(|reading| reading.area).filter(|area| seen.insert(*area)).collect()
        };
        let own = of(|place| place == WordsPlace::OnButton);
        let around = of(|place| !matches!(place, WordsPlace::OnButton | WordsPlace::Picture));
        AreasToRead { own, around }
    }

    /// The language most pages are in, or most of those `pages` picks, by
    /// its two-letter code; of equals, that of the earliest page.
    pub fn language(&self, pages: impl Fn(&DiscPage) -> bool) -> Option<String> {
        let mut counts: Vec<(String, usize)> = Vec::new();
        for code in self.pages.iter().filter(|page| pages(page)).filter_map(|page| two_letter(page.language.as_deref()?)) {
            match counts.iter_mut().find(|(known, _)| *known == code) {
                Some((_, count)) => *count += 1,
                None => counts.push((code, 1)),
            }
        }
        let most = counts.iter().map(|(_, count)| *count).max()?;
        counts.into_iter().find(|(_, count)| *count == most).map(|(code, _)| code)
    }
}

/// Draw the pages of `menu`, which the disc reader read. The pictures go to
/// `work` as they are made.
pub fn make(menu: &DiscMenu, work: Work<'_>) -> Result<DiscPages, Stopped> {
    let kind = DiscMenuKind::of(menu);
    let late_at = (work.clock)().saturating_add(work.bound.min(DRAWING_BOUND));
    let mut studio =
        Studio { work, late_at, known: HashMap::new(), kept: 0, bytes: 0, read: Default::default(), frame: None, later: 0, missing: Missing::default() };
    let mut pages = Vec::new();
    let (mut buttons, mut targets) = (0_usize, 0_usize);
    for page in &menu.pages {
        studio.step()?;
        if pages.len() == MAX_PAGES {
            studio.missing.pages += 1;
            continue;
        }
        if !check_side(page.width) || !check_side(page.height) {
            studio.missing.sizeless_pages += 1;
            continue;
        }
        let taken = &page.buttons[..page.buttons.len().min(MAX_PAGE_BUTTONS)];
        let (more, leading) = (taken.len(), taken.iter().map(|button| button.targets.len()).filter(|count| *count <= MAX_TARGETS).sum::<usize>());
        if buttons + more > MAX_BUTTONS || targets + leading > MAX_MENU_TARGETS {
            studio.missing.crowded_pages += 1;
            continue;
        }
        (buttons, targets) = (buttons + more, targets + leading);
        pages.push(studio.page(page, taken.len())?);
    }
    Ok(DiscPages { kind, pages, missing: studio.missing })
}

/// What tells one picture from another: what it is for, its size and the
/// BLAKE3 of its pixels.
type Look = (PictureKind, u16, u16, [u8; 32]);

/// The frame of a page, and its time.
type Framed = (Rc<Picture>, u32);

/// A frame asked for, and what came of it.
struct Taken {
    clip: String,
    time_ms: u32,
    size: (u16, u16),
    /// Later ones were to be looked at.
    settles: bool,
    frame: Result<Framed, FrameFault>,
}

/// Draws the pages of one menu.
struct Studio<'a> {
    work: Work<'a>,
    late_at: Duration,
    /// The pictures drawn; `None` for one that was refused.
    known: HashMap<Look, Option<usize>>,
    kept: usize,
    bytes: u64,
    /// The pictures given to be read.
    read: std::collections::HashSet<usize>,
    /// The last frame, which the next page may lie over too.
    frame: Option<Taken>,
    /// How many later frames were looked at.
    later: usize,
    missing: Missing,
}

impl Studio<'_> {
    /// Whether to go on, and whether to go on drawing.
    fn step(&mut self) -> Result<(), Stopped> {
        if (self.work.stop)() {
            return Err(Stopped);
        }
        if self.missing.cut.is_none() && (self.work.clock)() >= self.late_at {
            self.missing.cut = Some(Cut::Late);
        }
        Ok(())
    }

    /// The page, with its first `count` buttons. Its size is checked.
    fn page(&mut self, page: &MenuPage, count: usize) -> Result<DiscPage, Stopped> {
        self.missing.buttons += page.buttons.len() - count;
        let whole = MenuRect { x: 0, y: 0, width: page.width, height: page.height };
        let clip = (!page.background.clip.is_empty() && !page.pop_up).then(|| page.background.clip.clone());
        // A time that is no number is the first frame's.
        let mut time_ms = (page.background.frame.max(0.0) * 1000.0) as u32;
        let graphics = match self.missing.cut {
            Some(_) => None,
            None => match check_page(page).and_then(|()| looks(page, &mut Budget::default())) {
                Ok(looks) => Some(looks),
                Err(_) => {
                    self.missing.graphics += 1;
                    None
                }
            },
        };
        let (frame, taken) = match &clip {
            _ if self.missing.cut.is_some() => (StillFrame::NotDrawn, None),
            None if page.pop_up => (StillFrame::OverTitle, None),
            None => (StillFrame::NoClip, None),
            Some(clip) => match self.frame(page, clip, time_ms) {
                Ok((frame, time)) => {
                    time_ms = time;
                    (StillFrame::Shown, Some(frame))
                }
                Err(FrameFault::Stopped) => return Err(Stopped),
                Err(fault) => {
                    self.missing.frames += 1;
                    (StillFrame::Failed(fault), None)
                }
            },
        };
        let matrix = ColourMatrix::for_page(page);
        let drawn = |zone: MenuRect, chosen: Option<usize>| -> Result<Picture, RenderError> {
            let mut picture = match &graphics {
                Some(looks) => plane(looks, matrix, zone, chosen)?,
                None => blank(zone),
            };
            if let Some(frame) = &taken {
                lay_over(&mut picture, frame, zone);
            }
            Ok(picture)
        };
        let still = if graphics.is_some() || taken.is_some() { drawn(whole, None).ok() } else { None };
        let still_number = still.as_ref().and_then(|still| self.keep(PictureKind::Still, still));
        let places: Vec<Option<MenuRect>> = page.buttons[..count]
            .iter()
            .enumerate()
            .map(|(at, button)| {
                let own = Some(button.rect).filter(|rect| rect.width > 0 && rect.height > 0);
                let looks = graphics.as_ref().and_then(|looks| looks.buttons.get(at));
                let place = own.or_else(|| looks?.iter().flatten().next().map(area_of));
                place.and_then(|place| intersect(place, whole))
            })
            .collect();
        // An area with no size stands for a button that is nowhere.
        let rects: Vec<MenuRect> = places.iter().map(|place| place.unwrap_or_default()).collect();
        let mut buttons = Vec::with_capacity(count);
        for (at, (button, area)) in page.buttons.iter().zip(places).enumerate() {
            self.step()?;
            let targets = if button.targets.len() > MAX_TARGETS {
                self.missing.targets += 1;
                Vec::new()
            } else {
                button.targets.clone()
            };
            let first_look = graphics.as_ref().and_then(|looks| looks.buttons.get(at)?.iter().flatten().next());
            let wordless = first_look.is_none_or(|look| draw_image(&look.image, matrix).is_ok_and(|look| shows_no_words(look.width, &look.rgba)));
            let readings: Vec<Reading> = match area {
                // The words of a page that was not drawn may be on it.
                _ if self.missing.cut.is_some() => Vec::new(),
                Some(_) if wordless && clip.is_some() => {
                    areas((page.width, page.height), &rects, at).into_iter().map(|(place, area)| Reading { place, area, text: None }).collect()
                }
                Some(area) if !wordless => vec![Reading { place: WordsPlace::Picture, area, text: None }],
                Some(_) | None => Vec::new(),
            };
            let (mut normal, mut chosen) = (None, None);
            if let (Some(area), Some(still), None, Some(_)) = (area, &still, self.missing.cut, &graphics) {
                if let Some(picture) = cut(still, area) {
                    normal = self.keep(PictureKind::Button, &picture);
                    let reads = readings.iter().any(|reading| reading.place == WordsPlace::Picture);
                    if let Some(number) = normal.filter(|number| reads && self.read.insert(*number)) {
                        (self.work.read)(number, &picture, leads_to_title(&targets));
                    }
                }
                chosen = drawn(area, Some(at)).ok().and_then(|picture| self.keep(PictureKind::Button, &picture));
            }
            buttons.push(DiscButton { id: button.id, auto_action: button.auto_action, area, normal, chosen, targets, ran: None, readings });
        }
        let titles = if page.titles.len() > MAX_PAGE_TITLES {
            self.missing.titles += 1;
            Vec::new()
        } else {
            page.titles.clone()
        };
        let language = match &page.program_chain {
            Some(chain) => chain.language.clone(),
            None => page.playlist.and_then(|playlist| (self.work.language)(playlist)),
        };
        Ok(DiscPage {
            id: page.id,
            width: page.width,
            height: page.height,
            playlist: page.playlist,
            titles,
            chain: page.program_chain.as_ref().map(|chain| Chain { title_set: chain.title_set, number: chain.number }),
            shape: None,
            pop_up: page.pop_up,
            passes_on: !page.buttons.is_empty() && page.buttons.iter().all(|button| button.auto_action),
            language,
            clip: clip.map(|clip| (clip, time_ms)),
            still: still_number,
            frame,
            buttons,
        })
    }

    /// The frame of the page's clip, made opaque: the one at `time_ms`, or
    /// for a DVD's page a later one.
    fn frame(&mut self, page: &MenuPage, clip: &str, time_ms: u32) -> Result<Framed, FrameFault> {
        let size = (page.width, page.height);
        // A Blu-ray's is taken well past where its video starts.
        let settles = page.program_chain.is_some();
        if let Some(taken) = &self.frame
            && (taken.clip.as_str(), taken.time_ms, taken.size, taken.settles) == (clip, time_ms, size, settles)
        {
            return taken.frame.clone();
        }
        // The last one goes before the next is decoded.
        self.frame = None;
        let frame = match self.frame_at(page, clip, time_ms) {
            Ok(first) if settles && plain(&first) => self.settled(page, clip, time_ms).map(|later| later.unwrap_or((first, time_ms))),
            first => first.map(|first| (first, time_ms)),
        };
        self.frame = Some(Taken { clip: clip.to_owned(), time_ms, size, settles, frame: frame.clone() });
        frame
    }

    /// The frame after the one at `time_ms` that shows something; `None` when
    /// none does. Where a frame cannot be had, as past the clip's end, there is
    /// none after it either.
    fn settled(&mut self, page: &MenuPage, clip: &str, time_ms: u32) -> Result<Option<Framed>, FrameFault> {
        let mut found = None;
        for later in LATER_MS {
            if self.later == MAX_LATER_FRAMES || (self.work.clock)() >= self.late_at {
                break;
            }
            self.later += 1;
            let time_ms = time_ms.saturating_add(later);
            let shows = match self.frame_at(page, clip, time_ms) {
                Ok(frame) => Some(frame).filter(|frame| !plain(frame)),
                Err(FrameFault::Stopped) => return Err(FrameFault::Stopped),
                Err(_) => break,
            };
            // The first may be halfway through a fade; the next one settles it.
            let had = found.is_some();
            if let Some(frame) = shows {
                found = Some((frame, time_ms));
            }
            if had {
                break;
            }
        }
        Ok(found)
    }

    /// The frame at `time_ms` of the page's clip, made opaque.
    fn frame_at(&mut self, page: &MenuPage, clip: &str, time_ms: u32) -> Result<Rc<Picture>, FrameFault> {
        let size = (page.width, page.height);
        let ask = FrameAsk { clip, time_ms, width: size.0, height: size.1, matrix: ColourMatrix::for_page(page) };
        let frame = if time_ms > MAX_MENU_FRAME_MS { Err(FrameFault::TooFarIn) } else { self.work.frames.frame(&ask) };
        frame.and_then(|mut frame| {
            if (frame.width, frame.height) != size || frame.rgba.len() != usize::from(size.0) * usize::from(size.1) * 4 {
                return Err(FrameFault::WrongSize);
            }
            frame.rgba.as_chunks_mut::<4>().0.iter_mut().for_each(|pixel| pixel[3] = 255);
            Ok(Rc::new(frame))
        })
    }

    /// The number of `picture`, kept unless an equal one is; `None` when it
    /// cannot be.
    fn keep(&mut self, kind: PictureKind, picture: &Picture) -> Option<usize> {
        if self.missing.cut == Some(Cut::PictureBytes) {
            return None;
        }
        let look = (kind, picture.width, picture.height, scryer_transcode_link::blake3_digest(&picture.rgba));
        if let Some(known) = self.known.get(&look) {
            return *known;
        }
        let number = match self.work.pictures.keep(kind, picture, MAX_PICTURES_BYTES.saturating_sub(self.bytes)) {
            Ok(length) => {
                self.bytes = self.bytes.saturating_add(length);
                self.kept += 1;
                Some(self.kept - 1)
            }
            Err(PictureFault::Refused) => {
                self.missing.pictures += 1;
                None
            }
            Err(PictureFault::NoRoom) => {
                self.missing.cut = Some(Cut::PictureBytes);
                return None;
            }
        };
        self.known.insert(look, number);
        number
    }
}

/// Whether a frame is all but one colour: 17 of 20 of its pixels are close
/// to its commonest one. A menu whose artwork has not come up yet is, with its
/// lettering on it or without.
fn plain(frame: &Picture) -> bool {
    /// How far a value of a pixel is from the colour's at most.
    const CLOSE: u32 = 16;
    let pixels = frame.rgba.as_chunks::<4>().0;
    // Each colour by the upper four bits of its three values.
    let bin = |pixel: &[u8; 4]| usize::from(pixel[0] >> 4) << 8 | usize::from(pixel[1] >> 4) << 4 | usize::from(pixel[2] >> 4);
    let mut counts = vec![0_u32; 1 << 12];
    pixels.iter().for_each(|pixel| counts[bin(pixel)] += 1);
    let Some((most, count)) = counts.iter().enumerate().max_by_key(|(_, count)| **count).filter(|(_, count)| **count > 0) else { return true };
    let mut sums = [0_u64; 3];
    for pixel in pixels.iter().filter(|pixel| bin(pixel) == most) {
        sums.iter_mut().zip(pixel).for_each(|(sum, value)| *sum += u64::from(*value));
    }
    let colour = sums.map(|sum| (sum / u64::from(*count)) as u32);
    let close = |pixel: &&[u8; 4]| colour.iter().zip(pixel.iter()).all(|(colour, value)| colour.abs_diff(u32::from(*value)) <= CLOSE);
    pixels.iter().filter(close).count() * 20 >= pixels.len() * 17
}

/// Where a look lies.
fn area_of(look: &Placed<'_>) -> MenuRect {
    MenuRect { x: look.x, y: look.y, width: look.image.width, height: look.image.height }
}

fn blank(zone: MenuRect) -> Picture {
    Picture { width: zone.width, height: zone.height, rgba: vec![0; usize::from(zone.width) * usize::from(zone.height) * 4] }
}

/// The page's graphics inside `zone`, over nothing: every button's normal
/// look in the disc's order, but for the button at `chosen`, whose selected
/// look goes on last. Each look replaces what is under it, its transparent
/// pixels too, as in a player's graphics plane.
fn plane(looks: &Looks<'_>, matrix: ColourMatrix, zone: MenuRect, chosen: Option<usize>) -> Result<Picture, RenderError> {
    let mut picture = blank(zone);
    let normal = looks.buttons.iter().enumerate().filter(|(at, _)| Some(*at) != chosen).filter_map(|(_, states)| states[ButtonState::Normal.at()].as_ref());
    let selected = chosen.and_then(|at| looks.buttons.get(at)?[ButtonState::Selected.at()].as_ref());
    for look in looks.base.iter().chain(normal).chain(selected) {
        let place = area_of(look);
        let Some(part) = intersect(place, zone) else { continue };
        let palette = palette_rgba(&look.image.palette, matrix)?;
        let (from_x, from_y) = (usize::from(part.x - place.x), usize::from(part.y - place.y));
        let (to_x, to_y) = (usize::from(part.x - zone.x), usize::from(part.y - zone.y));
        let width = usize::from(part.width);
        let from = look.image.pixels.chunks_exact(usize::from(place.width)).skip(from_y);
        let to = picture.rgba.chunks_exact_mut(usize::from(zone.width) * 4).skip(to_y);
        for (from, to) in from.zip(to).take(usize::from(part.height)) {
            let to = to[to_x * 4..].as_chunks_mut::<4>().0;
            for (pixel, index) in to.iter_mut().zip(&from[from_x..from_x + width]) {
                *pixel = palette[usize::from(*index)];
            }
        }
    }
    Ok(picture)
}

/// Lay `picture`, which is `zone` of the page, over that part of the page's
/// opaque `frame`. `zone` lies on the page.
fn lay_over(picture: &mut Picture, frame: &Picture, zone: MenuRect) {
    let (left, width) = (usize::from(zone.x) * 4, usize::from(zone.width) * 4);
    let under = frame.rgba.chunks_exact(usize::from(frame.width) * 4).skip(usize::from(zone.y));
    for (over, under) in picture.rgba.chunks_exact_mut(width).zip(under) {
        for (over, under) in over.as_chunks_mut::<4>().0.iter_mut().zip(under[left..left + width].as_chunks::<4>().0) {
            let alpha = u32::from(over[3]);
            for (over, under) in over.iter_mut().zip(under).take(3) {
                *over = ((u32::from(*over) * alpha + u32::from(*under) * (255 - alpha) + 127) / 255) as u8;
            }
            over[3] = 255;
        }
    }
}

/// The part of `page` at `zone`; `None` when that does not lie on it.
fn cut(page: &Picture, zone: MenuRect) -> Option<Picture> {
    let (left, width) = (usize::from(zone.x) * 4, usize::from(zone.width) * 4);
    let mut rgba = Vec::with_capacity(width * usize::from(zone.height));
    for row in page.rgba.chunks_exact(usize::from(page.width) * 4).skip(usize::from(zone.y)).take(usize::from(zone.height)) {
        rgba.extend_from_slice(row.get(left..left + width)?);
    }
    (rgba.len() == width * usize::from(zone.height)).then_some(Picture { width: zone.width, height: zone.height, rgba })
}

const _: () = assert!(MAX_PICTURE_BYTES <= MAX_PICTURES_BYTES && IMAGE_SIDE_LIMIT <= 4096);

#[cfg(test)]
#[path = "disc_pages_tests.rs"]
mod tests;
