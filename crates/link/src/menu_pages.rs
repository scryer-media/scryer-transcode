//! A disc's menu, finished: its pages as pictures, the places on them that
//! can be chosen, what choosing each does, and the words read there. The
//! worker parses or runs the menu, draws it and reads it; the core checks
//! what arrives here, looks up which of its titles each target names, and
//! stores and shows the result. It decodes no picture, no video and no menu.
//!
//! One frame serves every kind of menu ([`MenuPagesKind`]): a Blu-ray's
//! interactive graphics, a DVD's, and a Blu-ray's Java program.
//!
//! # The frame
//!
//! | bytes | what |
//! |---|---|
//! | 4 | the JSON's length, a big-endian u32, at most [`MAX_JSON_BYTES`] |
//! | that many | the JSON; nothing follows it |
//!
//! The JSON is one object: `kind`, `state`, `source`, `language` (absent when
//! none), `menu_hash`, `pages`, `pictures`. All but `pictures` are the fields
//! of [`MenuPagesFacts`]. Fields a build does not know are read past.
//!
//! `pictures` is a list of objects of `length` (the decoded bytes), `blake3`
//! (theirs, a list of 32 numbers) and `data` (the bytes in base64: the
//! standard alphabet, padded, on one line, without JSON escapes). Pages and
//! buttons name a picture by its place in that list, and a page by its place
//! in `pages`, both counted from 0. One picture may be named many times, and
//! a worker sends equal pictures once.
//!
//! [`encode`] and [`decode`] hold a frame to the same rules: whatever does
//! not decode does not encode. A frame always has a page. Without one there
//! is no frame, only the state in the report.
//!
//! # Pictures
//!
//! Each is a WebP file of one still image:
//!
//! - lossless: `VP8L` alone;
//! - lossy: `VP8 ` alone, or `VP8X` with an optional `ALPH` and then `VP8 `.
//!
//! A page's still may be either. A button's pictures are lossless. An
//! animation, and any other chunk (a colour profile, metadata), is refused.
//! Sizes are read from the headers; the images themselves are not decoded
//! here, so a receiver treats them as untrusted still.
//!
//! A page's still has exactly the page's size and shows the page with
//! nothing chosen. Where the page is drawn over a video frame that is in it
//! ([`PageBackground::Included`]), it is the finished page as a person sees
//! it, and opaque. Otherwise it is the graphics alone, transparent where
//! nothing is drawn.
//!
//! A button's pictures are drawn over its area, `normal` while it is not
//! chosen and `chosen` while it is. On an HDMV or DVD menu they are opaque
//! crops of the composed page. A button without one shows as the still does.
//!
//! # What a button says
//!
//! Facts, not conclusions: [`DrawnButton::targets`] is what the disc's
//! commands name, with the numbers the disc uses. The core alone resolves
//! them to titles, and assigns nothing where they leave a doubt. So:
//!
//! - targets are in the order the commands reach them, and are never cut:
//!   a button with more than [`MAX_TARGETS`] is sent with none, because half
//!   a list can name one title where the whole names several;
//! - a kind of target this build does not know ([`DrawnTargetKind::Unknown`])
//!   makes what its button leads to unknown, not absent;
//! - a DVD's buttons set registers and leave the choice to the program chain
//!   they go to. The worker runs those commands, from the disc's start and
//!   with every page's buttons pressed. A target that came out the same every
//!   time is [`by_running`](DrawnTarget::by_running), and as certain as one
//!   the commands name outright; else the button says what its outcome hangs on
//!   ([`DrawnButton::depends_on`]), beside the targets as read without
//!   running, which are [`computed`](DrawnTarget::computed);
//! - on a Java menu, `targets` is every playlist that played once the button
//!   was chosen. One the disc also plays at its start or behind the menu says
//!   so, and is no evidence of what the button is for. Its `audio`, `subtitle`
//!   and `angle` are what the program selected after the button was chosen,
//!   and only where that is not what was in force before: a playlist that
//!   plays with what the player picks, or with what was selected on an
//!   earlier page, carries none.
//!
//! Buttons are shown whether or not they lead anywhere.
//!
//! A button's area is where the disc or the program puts it, cut to the page.
//! `None` means that its place is not settled: it is listed, and not drawn on
//! the page. An HDMV or DVD disc states its buttons' places itself, so one of
//! the whole page is taken as said. A Java menu's are worked out from what
//! was drawn, where the whole page is never a button's place: such an area is
//! refused, and the worker sends `None` instead.
//!
//! # A menu drawn again
//!
//! One disc's menu can arrive more than once: drawn from files fetched ahead
//! of the read, from the read in progress, and from the finished read
//! ([`MenuPagesSource`]). [`MenuPagesFacts::menu_hash`] tells whether it is
//! the same menu. It covers what the pages are drawn *by*, never how much of
//! a file had arrived: a clip fetched ahead is cut short, so clip bytes are
//! not part of it. For HDMV and DVD it is the menu as parsed (pages, buttons,
//! images, targets as read without running) and which way of drawing the
//! worker has, for Java the program's own files. [`MenuHasher`] makes it. A
//! receiver that holds a [`MenuPagesState::Complete`] menu of the same
//! hash and language has nothing to replace.
//!
//! # How it travels
//!
//! A `disc_menu_clips` pass draws the menu from files fetched for it alone, a
//! disc read or title read at its end. Each sends one frame at most, to
//! [`Target::MenuPages`](crate::api::Target::MenuPages), and only a worker
//! that says it draws menus is given that target and the room for it
//! ([`Optical::menu_pages`](crate::checkin::Optical::menu_pages),
//! [`menu_pages_room`](crate::accept::menu_pages_room)). The language comes
//! with the pass (`menu_language` in [`Push::Pass`](crate::messages::Push)).
//!
//! The report's [`menu_pages`](crate::messages::PassReport::menu_pages) is
//! the frame's own state when one was sent, a [`MenuPagesState::Failed`] when
//! none was, and `None` when the pass had no menu to draw. A menu's failure
//! never fails a read.

use std::fmt;
use std::marker::PhantomData;

use base64_simd::{AsOut, STANDARD};
use scryer_transcode_command::PassKind;
use scryer_transcode_command::menu_text::{MAX_MENU_TEXT, MenuArea, MenuLanguage, PictureText};
use serde::de::{self, Deserializer, IgnoredAny, SeqAccess, Visitor};
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};

use crate::navigation_fault::NavigationFault;

/// The most pages of a menu.
pub const MAX_PAGES: usize = 256;
/// The most buttons of one page: as many as the disc reader reads.
pub const MAX_PAGE_BUTTONS: usize = 512;
/// The most buttons of a menu, all pages together: 64 a page on a menu of
/// [`MAX_PAGES`]. It keeps the picture indexes in a u16 and the facts within
/// [`MAX_FACTS_BYTES`].
pub const MAX_BUTTONS: usize = 16_384;
/// The most targets of one button.
pub const MAX_TARGETS: usize = 64;
/// The most targets of a menu, all buttons together: four a button on a menu
/// of [`MAX_BUTTONS`].
pub const MAX_MENU_TARGETS: usize = 65_536;
/// The most OCR readings of one button: its picture, itself in the frame,
/// and three places on either side.
pub const MAX_READINGS: usize = 8;
/// The most index titles of one page: past the 32 the disc reader follows.
pub const MAX_PAGE_TITLES: usize = 64;
/// The most pictures of a menu: a still for every page and two pictures for
/// every button.
pub const MAX_PICTURES: usize = MAX_PAGES + MAX_BUTTONS * 2;
/// The longest picture, in bytes of WebP.
pub const MAX_PICTURE_BYTES: u64 = 16 << 20;
/// The most bytes of a menu's pictures, all together, before base64.
pub const MAX_PICTURES_BYTES: u64 = 128 << 20;
/// The widest or tallest page or picture, in pixels.
pub const MAX_PAGE_SIDE: u16 = 4096;
/// The longest text, written or read, in characters: that of any menu text.
pub const MAX_TEXT: usize = MAX_MENU_TEXT;
/// The most of the JSON that is not base64: everything but `data`.
pub const MAX_FACTS_BYTES: usize = 16 << 20;
/// The longest JSON: its facts, and [`MAX_PICTURES_BYTES`] as base64, of
/// which each picture may be padded.
pub const MAX_JSON_BYTES: usize = MAX_FACTS_BYTES + base64_length(MAX_PICTURES_BYTES) as usize + 4 * MAX_PICTURES;
/// The largest frame: what an upload target for menu pages must allow.
pub const MAX_MENU_PAGES_BYTES: u64 = 4 + MAX_JSON_BYTES as u64;

const _: () = {
    // The frame fits what an upload target takes, the JSON's length its u32,
    // and every index its u16.
    assert!(MAX_MENU_PAGES_BYTES <= crate::api::MAX_OUTPUT_BYTES);
    assert!(MAX_JSON_BYTES as u64 <= u32::MAX as u64);
    assert!(MAX_PICTURES <= u16::MAX as usize && MAX_PAGES <= u16::MAX as usize);
};

/// How long `length` bytes are in padded base64. Only for lengths checked
/// against a bound.
const fn base64_length(length: u64) -> u64 {
    length.div_ceil(3) * 4
}

/// What kind of menu the disc has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MenuPagesKind {
    /// A Blu-ray's interactive graphics.
    Hdmv,
    /// A DVD's menus.
    Dvd,
    /// A Blu-ray's Java (BD-J) program.
    Java,
    /// A kind of a newer worker. Its rules are not known: a frame of it is
    /// refused.
    #[serde(other)]
    Unknown,
}

/// What the pages were drawn from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MenuPagesSource {
    /// The menu's files, fetched ahead of the disc's read.
    FetchedAhead,
    /// The read's own files, before it ended.
    ReadInProgress,
    /// The finished read.
    FinishedRead,
    /// A source of a newer worker that this build does not know. The pages
    /// are good; they are not to be taken for the finished read's.
    #[serde(other)]
    Unknown,
}

/// Why a menu is not all there. The pages that came are good. Where several
/// hold, the first of them in this order is said: what ended the walk, then
/// what ended the drawing, then what lies on single pages and pictures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MenuPagesPartial {
    /// Java: pages lie more key presses away than are followed.
    WalkDepth,
    /// Java: the program has more screens than are followed.
    WalkScreens,
    /// Java: the program ran for as many instructions as it is given.
    WalkInstructions,
    /// Drawing took longer than it is given.
    DrawingDeadline,
    /// The pictures did not fit [`MAX_PICTURES_BYTES`].
    PictureBytesLimit,
    /// There are more than [`MAX_PAGES`] pages.
    PageLimit,
    /// Another bound was reached: of buttons, targets or facts.
    LimitReached,
    /// Java: the keys that led to a screen led to another one when they were
    /// pressed again: what the keys of such a screen do is not known.
    Strayed,
    /// Java: a way through the menu ended the program: what lies past it is
    /// not known.
    PathEnded,
    /// The video frame a page is drawn over could not be taken from its clip.
    /// The page is there without it ([`PageBackground::Missing`]).
    BackgroundMissing,
    /// An image of the menu's could not be drawn, or a picture could not be
    /// encoded: every page is there, and something on one is not shown.
    PicturesMissing,
}

/// [`MenuPagesFault`] with the file it is about. It has no form on the wire:
/// a report has the two in fields of their own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoPage {
    pub fault: MenuPagesFault,
    /// The disc's file the fault is about, and what is wrong with it, where
    /// it is about one.
    pub file: Option<NavigationFault>,
}

impl From<MenuPagesFault> for NoPage {
    fn from(fault: MenuPagesFault) -> Self {
        Self { fault, file: None }
    }
}

/// Why a disc's menu gave no page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MenuPagesFault {
    /// The disc has no menu.
    NoMenu,
    /// A file the menu needs is not on the disc.
    FileMissing,
    /// The drive could not read one.
    FileUnreadable,
    /// One is still scrambled.
    Scrambled,
    /// One is not what its format says.
    FileMalformed,
    /// The menu could not be parsed from its files.
    MenuMalformed,
    /// Java: the program's code is not valid.
    CodeMalformed,
    /// Java: the program does something the worker does not do.
    CodeUnsupported,
    /// The files, the menu or the program are past a bound of the worker's.
    LimitReached,
    /// The disc has Java files and no title that starts them.
    NoJavaTitle,
    /// Java: the program ended before it showed a page.
    ProgramEnded,
    /// The menu was read and showed no page.
    NoPage,
    /// Anything else.
    Other,
}

/// How the work on a disc's menu ended. On the wire it is its code alone. A
/// released code is never renamed or reused.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum MenuPagesState {
    /// Every page that was found is there.
    Complete,
    /// Pages are there, and something is missing.
    Partial(MenuPagesPartial),
    /// No page is there. It is reported and never in a frame.
    Failed(MenuPagesFault),
    /// The code of a newer worker, kept as sent; never one of
    /// [`MenuPagesState::ALL`]. Pages beside it are good, and may not be all.
    Unknown(String),
}

impl MenuPagesState {
    /// Every state this build knows.
    pub const ALL: &[Self] = &[
        Self::Complete,
        Self::Partial(MenuPagesPartial::WalkDepth),
        Self::Partial(MenuPagesPartial::WalkScreens),
        Self::Partial(MenuPagesPartial::WalkInstructions),
        Self::Partial(MenuPagesPartial::DrawingDeadline),
        Self::Partial(MenuPagesPartial::PictureBytesLimit),
        Self::Partial(MenuPagesPartial::PageLimit),
        Self::Partial(MenuPagesPartial::LimitReached),
        Self::Partial(MenuPagesPartial::Strayed),
        Self::Partial(MenuPagesPartial::PathEnded),
        Self::Partial(MenuPagesPartial::BackgroundMissing),
        Self::Partial(MenuPagesPartial::PicturesMissing),
        Self::Failed(MenuPagesFault::NoMenu),
        Self::Failed(MenuPagesFault::FileMissing),
        Self::Failed(MenuPagesFault::FileUnreadable),
        Self::Failed(MenuPagesFault::Scrambled),
        Self::Failed(MenuPagesFault::FileMalformed),
        Self::Failed(MenuPagesFault::MenuMalformed),
        Self::Failed(MenuPagesFault::CodeMalformed),
        Self::Failed(MenuPagesFault::CodeUnsupported),
        Self::Failed(MenuPagesFault::LimitReached),
        Self::Failed(MenuPagesFault::NoJavaTitle),
        Self::Failed(MenuPagesFault::ProgramEnded),
        Self::Failed(MenuPagesFault::NoPage),
        Self::Failed(MenuPagesFault::Other),
    ];

    /// The stable code, as it travels on the wire.
    pub fn code(&self) -> &str {
        match self {
            Self::Complete => "MENU_PAGES_COMPLETE",
            Self::Partial(reason) => match reason {
                MenuPagesPartial::WalkDepth => "MENU_PAGES_PARTIAL_WALK_DEPTH",
                MenuPagesPartial::WalkScreens => "MENU_PAGES_PARTIAL_WALK_SCREENS",
                MenuPagesPartial::WalkInstructions => "MENU_PAGES_PARTIAL_WALK_INSTRUCTIONS",
                MenuPagesPartial::DrawingDeadline => "MENU_PAGES_PARTIAL_DRAWING_DEADLINE",
                MenuPagesPartial::PictureBytesLimit => "MENU_PAGES_PARTIAL_PICTURE_BYTES_LIMIT",
                MenuPagesPartial::PageLimit => "MENU_PAGES_PARTIAL_PAGE_LIMIT",
                MenuPagesPartial::LimitReached => "MENU_PAGES_PARTIAL_LIMIT_REACHED",
                MenuPagesPartial::Strayed => "MENU_PAGES_PARTIAL_STRAYED",
                MenuPagesPartial::PathEnded => "MENU_PAGES_PARTIAL_PATH_ENDED",
                MenuPagesPartial::BackgroundMissing => "MENU_PAGES_PARTIAL_BACKGROUND_MISSING",
                MenuPagesPartial::PicturesMissing => "MENU_PAGES_PARTIAL_PICTURES_MISSING",
            },
            Self::Failed(fault) => match fault {
                MenuPagesFault::NoMenu => "MENU_PAGES_FAILED_NO_MENU",
                MenuPagesFault::FileMissing => "MENU_PAGES_FAILED_FILE_MISSING",
                MenuPagesFault::FileUnreadable => "MENU_PAGES_FAILED_FILE_UNREADABLE",
                MenuPagesFault::Scrambled => "MENU_PAGES_FAILED_SCRAMBLED",
                MenuPagesFault::FileMalformed => "MENU_PAGES_FAILED_FILE_MALFORMED",
                MenuPagesFault::MenuMalformed => "MENU_PAGES_FAILED_MENU_MALFORMED",
                MenuPagesFault::CodeMalformed => "MENU_PAGES_FAILED_CODE_MALFORMED",
                MenuPagesFault::CodeUnsupported => "MENU_PAGES_FAILED_CODE_UNSUPPORTED",
                MenuPagesFault::LimitReached => "MENU_PAGES_FAILED_LIMIT_REACHED",
                MenuPagesFault::NoJavaTitle => "MENU_PAGES_FAILED_NO_JAVA_TITLE",
                MenuPagesFault::ProgramEnded => "MENU_PAGES_FAILED_PROGRAM_ENDED",
                MenuPagesFault::NoPage => "MENU_PAGES_FAILED_NO_PAGE",
                MenuPagesFault::Other => "MENU_PAGES_FAILED_OTHER",
            },
            Self::Unknown(code) => code,
        }
    }

    /// Whether a frame of pages may come with it.
    pub fn has_pages(&self) -> bool {
        match self {
            Self::Complete | Self::Partial(_) | Self::Unknown(_) => true,
            Self::Failed(_) => false,
        }
    }
}

impl From<String> for MenuPagesState {
    fn from(code: String) -> Self {
        Self::ALL.iter().find(|s| s.code() == code).cloned().unwrap_or(Self::Unknown(code))
    }
}

impl From<MenuPagesState> for String {
    fn from(state: MenuPagesState) -> Self {
        state.code().to_owned()
    }
}

/// Whether a pass of `kind` draws the disc's menu and may send its pages.
pub fn draws_menu(kind: PassKind) -> bool {
    match kind {
        PassKind::DiscMenuClips | PassKind::DiscRead | PassKind::DiscTitleRead => true,
        PassKind::Transcode
        | PassKind::Remux
        | PassKind::Compare
        | PassKind::DiscNavigation
        | PassKind::DiscTitleScan
        | PassKind::DiscRangeRead
        | PassKind::Stills
        | PassKind::PreviewClip
        | PassKind::MenuText
        | PassKind::TitleBuild
        | PassKind::Unknown => false,
    }
}

/// A two-letter language code as a disc gives it, in lower case. It need not
/// be one the OCR has data for: [`MenuLanguage`] is that, and comes from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(into = "String")]
pub struct DiscLanguage([u8; 2]);

impl DiscLanguage {
    /// The language of a two-letter code in any letter case; `None` for
    /// anything else.
    pub fn new(code: &str) -> Option<Self> {
        let letters: [u8; 2] = code.as_bytes().try_into().ok()?;
        letters.iter().all(u8::is_ascii_alphabetic).then(|| Self(letters.map(|l| l.to_ascii_lowercase())))
    }
}

impl fmt::Display for DiscLanguage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [first, second] = self.0.map(char::from);
        write!(f, "{first}{second}")
    }
}

impl<'de> Deserialize<'de> for DiscLanguage {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        let Short(code) = Short::deserialize(from)?;
        Self::new(&code).ok_or_else(|| de::Error::custom("not a two-letter language code"))
    }
}

impl From<DiscLanguage> for String {
    fn from(language: DiscLanguage) -> Self {
        language.to_string()
    }
}

impl From<DiscLanguage> for MenuLanguage {
    fn from(language: DiscLanguage) -> Self {
        Self::from_code(&language.to_string())
    }
}

/// Whether a page's still includes the video frame it is drawn over.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageBackground {
    /// It does: the still is the finished, opaque page.
    Included,
    /// The page has a frame and it could not be taken from its clip: the
    /// still, if any, is the graphics alone.
    Missing,
    /// The page has no frame of its own, as a pop-up page or a Java one: the
    /// still is the graphics alone.
    #[default]
    None,
    /// Something of a newer worker that this build does not know.
    #[serde(other)]
    Unknown,
}

/// The shape a DVD's page is shown in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageAspect {
    /// 4:3.
    Standard,
    /// 16:9.
    Wide,
    /// A shape of a newer worker that this build does not know.
    #[serde(other)]
    Unknown,
}

/// How the disc lets a 16:9 page be shown on a 4:3 screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WideFit {
    PanScanOrLetterbox,
    PanScan,
    Letterbox,
    /// It allows neither.
    Neither,
    /// A way of a newer worker that this build does not know.
    #[serde(other)]
    Unknown,
}

/// Which DVD menu program chain a page is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProgramChain {
    /// The title set whose menus hold it, 0 for the video manager's.
    pub title_set: u8,
    /// Its number among that domain's menu program chains, from 1.
    pub number: u16,
}

/// One page of the menu. The first is the one the menu opens with, where
/// that is known.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrawnPage {
    /// Its size in pixels, each side 1 to [`MAX_PAGE_SIDE`]. Every area on it
    /// is in these.
    pub width: u16,
    pub height: u16,
    /// The picture of the whole page, of exactly its size. `None` when there
    /// is none to show.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub still: Option<u16>,
    /// DVD: the shape to show the page in, where the disc says it: the still
    /// stretched to it, and the buttons' areas with it. The pixels of a DVD
    /// are not square, so the page's size does not say its shape. `None`
    /// where they are square, or it is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aspect: Option<PageAspect>,
    /// DVD: of a [`PageAspect::Wide`] page, how it may be shown on a 4:3
    /// screen. The areas are those of the wide picture, never of one so
    /// shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wide_fit: Option<WideFit>,
    /// Whether the still includes the video frame. [`PageBackground::Included`]
    /// comes only with a still.
    #[serde(default)]
    pub background: PageBackground,
    /// The disc reader's id for the page: what the `number` of a
    /// [`DrawnTargetKind::Page`] target names. `None` on a Java menu.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u8>,
    /// HDMV: the playlist whose graphics carry the page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playlist: Option<u32>,
    /// HDMV: the index titles found to play that playlist, at most
    /// [`MAX_PAGE_TITLES`]: 0 is the top menu, 0xffff first play.
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "at_most::<_, _, MAX_PAGE_TITLES>")]
    pub titles: Vec<u32>,
    /// DVD: the program chain the page is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program_chain: Option<ProgramChain>,
    /// HDMV: the page is a pop-up menu, shown over a playing title. Its
    /// `playlist` is then that title and not a menu, and a button that leads
    /// to it plays the title.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pop_up: bool,
    /// The language the disc gives this page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<DiscLanguage>,
    /// What on it can be chosen, at most [`MAX_PAGE_BUTTONS`]; what lies on
    /// top last.
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "at_most::<_, _, MAX_PAGE_BUTTONS>")]
    pub buttons: Vec<DrawnButton>,
    /// Java: where the arrows at its edges lead.
    #[serde(default)]
    pub links: PageLinks,
}

impl DrawnPage {
    /// Whether the page only passes on to another: it has buttons, and every
    /// one acts as soon as it is selected. It is never shown for a choice.
    pub fn passes_on(&self) -> bool {
        !self.buttons.is_empty() && self.buttons.iter().all(|b| b.auto_action)
    }
}

/// The page an arrow at each edge of a page leads to; `None` where there is
/// no arrow or it is not known where it leads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageLinks {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bottom: Option<u16>,
}

/// Something on a page that can be chosen.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrawnButton {
    /// Where it lies, inside its page. `None` when that is not settled. The
    /// whole page is refused on a Java menu alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub area: Option<MenuArea>,
    /// The disc's id for the button. `None` on a Java menu.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u16>,
    /// HDMV: it acts as soon as it is selected.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_action: bool,
    /// Its picture while it is not chosen; lossless.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normal: Option<u16>,
    /// Its picture while it is chosen; lossless.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chosen: Option<u16>,
    /// What choosing it leads to, in order, at most [`MAX_TARGETS`] and never
    /// cut to that.
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "at_most::<_, _, MAX_TARGETS>")]
    pub targets: Vec<DrawnTarget>,
    /// DVD: what its outcome hangs on, when its commands were run and did not
    /// come to one. `targets` is then no answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depends_on: Option<DependsOn>,
    /// The page of this menu it lands on, by its place in `pages`, which may
    /// be the one it is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<u16>,
    /// Java: `targets` is of one playlist alone, and another button of this
    /// page plays that playlist alone too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub playlist_repeated: bool,
    /// Java: the text the program itself wrote on it, as [`text`] makes it.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "short_text")]
    pub written: Option<String>,
    /// What OCR read on it and around it, at most [`MAX_READINGS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "at_most::<_, _, MAX_READINGS>")]
    pub readings: Vec<MenuReading>,
}

/// What the outcome of a DVD's button hangs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DependsOn {
    /// The title that was playing when the menu was called: it goes on there.
    Resume,
    /// What was chosen or played before its page came up.
    Before,
    /// A random number.
    Random,
    /// A running timer.
    Timer,
    /// Which button was selected on a page that was left without choosing.
    Selection,
    /// How far a title had been played.
    Position,
    /// Menu video on the way that could not be read.
    Unread,
    /// Nothing: its commands lead nowhere the disc has.
    Nowhere,
    /// More than the worker follows.
    Limit,
    /// Something of a newer worker that this build does not know.
    #[serde(other)]
    Unknown,
}

/// What kind of thing a button leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DrawnTargetKind {
    /// A Blu-ray playlist: 800 is `BDMV/PLAYLIST/00800.mpls`.
    Playlist,
    /// An index title: 0 is the top menu, 0xffff first play. On a DVD, a
    /// title of the disc's title table, from 1, or 0xffff.
    Title,
    /// DVD: a chapter of the title `number`; [`DrawnTarget::chapter`] says
    /// which.
    Chapter,
    /// Another page of the menu, by its [`DrawnPage::id`]; without a number
    /// when that page was not read.
    Page,
    /// DVD: a menu program chain that is not one of the pages, by its number
    /// in the domain [`DrawnTarget::title_set`] names; without a number when
    /// the disc defines no such menu.
    Menu,
    /// HDMV: a movie object that could not be followed.
    Object,
    /// A kind of a newer worker that this build does not know.
    #[serde(other)]
    Unknown,
}

/// One thing a button leads to, as the disc names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DrawnTarget {
    pub kind: DrawnTargetKind,
    /// The playlist, title, page, menu or object; `None` when it is taken
    /// from a value the button's commands do not set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<u32>,
    /// Blu-ray: the play item a playlist starts at, from 0; `None` when none
    /// is named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<u32>,
    /// Blu-ray: the mark a playlist starts at, from 0, in its mark table;
    /// `None` when none is named or it is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<u32>,
    /// DVD: the chapter of a chapter target, from 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chapter: Option<u32>,
    /// DVD: the title set whose menus a menu target is in, 0 for the video
    /// manager's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_set: Option<u8>,
    /// The audio stream number selected on the way, when one is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<u16>,
    /// The subtitle stream number selected on the way, when one is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<u16>,
    /// Java: the angle selected on the way, from 1, when one is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub angle: Option<u16>,
    /// The target depends on a value the button's commands do not set. The
    /// disc may never reach it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub computed: bool,
    /// DVD: found by running the button's commands, which came to it every
    /// time. It is then the button's one target, and not
    /// [`computed`](Self::computed).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub by_running: bool,
    /// HDMV: the index title whose movie object the commands went on in on
    /// the way, when they jumped to one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<u32>,
    /// Where a playlist comes, from 0, in a run played one after another, as
    /// "play all" does; `None` when it is played alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<u16>,
    /// Java: the disc also plays this playlist by itself before the first
    /// page.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub at_startup: bool,
    /// Java: the playlist also runs behind a page of the menu.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub behind_menu: bool,
}

impl DrawnTarget {
    /// The target `number` of `kind`, with nothing more said of it.
    pub fn new(kind: DrawnTargetKind, number: Option<u32>) -> Self {
        Self {
            kind,
            number,
            item: None,
            mark: None,
            chapter: None,
            title_set: None,
            audio: None,
            subtitle: None,
            angle: None,
            computed: false,
            by_running: false,
            title: None,
            sequence: None,
            at_startup: false,
            behind_menu: false,
        }
    }
}

/// Where a button's words were looked for, going by the button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadingPlace {
    /// On the button's own picture.
    Picture,
    /// In the page's frame, where the button is.
    OnButton,
    /// In the frame, in the button's row to its left, alone or with the band
    /// over or under that.
    Left,
    LeftAndAbove,
    LeftAndBelow,
    /// The same to its right.
    Right,
    RightAndAbove,
    RightAndBelow,
    /// In the frame, over the button and under it.
    Above,
    Below,
    /// A place of a newer worker that this build does not know.
    #[serde(other)]
    Unknown,
}

/// What became of one OCR reading.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum ReadingResult {
    /// Its text, as [`text`] makes it. A recogniser's guess: to be compared,
    /// never obeyed.
    Read { text: String },
    /// It was read and no text was found.
    Nothing,
    /// It was not read, as when the worker has no OCR.
    #[default]
    NotAttempted,
    /// Reading it failed.
    Failed,
    /// A result of a newer worker that this build does not know.
    Unknown,
}

impl From<PictureText> for ReadingResult {
    /// What a [`MenuTextRun`](scryer_transcode_command::menu_text::MenuTextRun)
    /// found, cleaned for a frame.
    fn from(found: PictureText) -> Self {
        match found {
            PictureText::Read { text: raw } => text(&raw).map_or(Self::Nothing, |text| Self::Read { text }),
            PictureText::Empty => Self::Nothing,
            PictureText::Failed => Self::Failed,
            PictureText::Unknown => Self::Unknown,
        }
    }
}

/// One OCR reading of a button. On the wire: `place`, `area`, `state`
/// (`read`, `nothing`, `not_attempted`, `failed`) and, when read, `text`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "WireReading", into = "WireReading")]
pub struct MenuReading {
    pub place: ReadingPlace,
    /// The area of the page that was read. Only a [`ReadingPlace::Picture`]
    /// can be without: that of a button whose place is not settled.
    pub area: Option<MenuArea>,
    pub result: ReadingResult,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireResult {
    Read,
    Nothing,
    NotAttempted,
    Failed,
    #[serde(other)]
    Unknown,
}

/// Flat, so that no part of it is buffered to find its kind first.
#[derive(Serialize, Deserialize)]
struct WireReading {
    place: ReadingPlace,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    area: Option<MenuArea>,
    state: WireResult,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "short_text")]
    text: Option<String>,
}

impl From<WireReading> for MenuReading {
    fn from(WireReading { place, area, state, text }: WireReading) -> Self {
        let result = match state {
            // One without its text is an empty text, which `check` refuses.
            WireResult::Read => ReadingResult::Read { text: text.unwrap_or_default() },
            WireResult::Nothing => ReadingResult::Nothing,
            WireResult::NotAttempted => ReadingResult::NotAttempted,
            WireResult::Failed => ReadingResult::Failed,
            WireResult::Unknown => ReadingResult::Unknown,
        };
        Self { place, area, result }
    }
}

impl From<MenuReading> for WireReading {
    fn from(MenuReading { place, area, result }: MenuReading) -> Self {
        let (state, text) = match result {
            ReadingResult::Read { text } => (WireResult::Read, Some(text)),
            ReadingResult::Nothing => (WireResult::Nothing, None),
            ReadingResult::NotAttempted => (WireResult::NotAttempted, None),
            ReadingResult::Failed => (WireResult::Failed, None),
            ReadingResult::Unknown => (WireResult::Unknown, None),
        };
        Self { place, area, state, text }
    }
}

/// `raw` as a frame carries text: on one line, clean
/// ([`crate::text::is_clean`]), cut to [`MAX_TEXT`] characters. `None` when
/// nothing is left.
pub fn text(raw: &str) -> Option<String> {
    let mut line = String::new();
    let mut left = MAX_TEXT;
    for word in raw.split(|c: char| c.is_whitespace() || c.is_control()).filter(|w| !w.is_empty()) {
        if !line.is_empty() {
            // A word needs room for itself too.
            if left < 2 {
                break;
            }
            line.push(' ');
            left -= 1;
        }
        for c in word.chars().take(left) {
            line.push(c);
            left -= 1;
        }
        if left == 0 {
            break;
        }
    }
    crate::text::scrub(&mut line);
    (!line.is_empty()).then_some(line)
}

/// Makes [`MenuPagesFacts::menu_hash`]: a BLAKE3 over the menu's kind and its
/// parts, each with its name and length, in the order given. The same menu
/// must give the same parts in the same order whatever it was read from.
pub struct MenuHasher(blake3::Hasher);

impl MenuHasher {
    pub fn new(kind: MenuPagesKind) -> Self {
        let mut hasher = blake3::Hasher::new();
        let kind = match kind {
            MenuPagesKind::Hdmv => "menu_pages hdmv\0",
            MenuPagesKind::Dvd => "menu_pages dvd\0",
            MenuPagesKind::Java => "menu_pages java\0",
            MenuPagesKind::Unknown => "menu_pages unknown\0",
        };
        hasher.update(kind.as_bytes());
        Self(hasher)
    }

    /// Add a part: a file by its path on the disc, or the parsed menu by any
    /// fixed name.
    pub fn part(&mut self, name: &str, bytes: &[u8]) -> &mut Self {
        for piece in [name.as_bytes(), bytes] {
            self.0.update(&(piece.len() as u64).to_le_bytes());
            self.0.update(piece);
        }
        self
    }

    pub fn finish(&self) -> [u8; 32] {
        *self.0.finalize().as_bytes()
    }
}

/// Everything of a menu but its pictures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuPagesFacts {
    pub kind: MenuPagesKind,
    pub state: MenuPagesState,
    pub source: MenuPagesSource,
    /// The language the pages were drawn in, of those the disc has: a DVD's
    /// language unit, or that of an HDMV menu's pages. `None` when the disc
    /// names none.
    pub language: Option<DiscLanguage>,
    /// Which menu it is, whatever its files came from: see [`MenuHasher`].
    pub menu_hash: [u8; 32],
    /// 1 to [`MAX_PAGES`].
    pub pages: Vec<DrawnPage>,
}

/// How a picture is coded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PictureCoding {
    /// `VP8L`.
    Lossless,
    /// `VP8 `, in a `VP8X` file or alone.
    Lossy {
        /// It has an `ALPH` chunk.
        alpha: bool,
    },
}

/// A picture of a verified frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawnPicture {
    /// A WebP file. Its size is read from its header; its image has not been
    /// decoded.
    pub bytes: Vec<u8>,
    /// The BLAKE3 of `bytes`.
    pub blake3: [u8; 32],
    pub width: u16,
    pub height: u16,
    pub coding: PictureCoding,
}

/// A verified frame. Every index in `facts.pages` has its page or picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuPages {
    pub facts: MenuPagesFacts,
    pub pictures: Vec<DrawnPicture>,
}

/// Why a frame was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MenuPagesError {
    /// The frame is longer than [`MAX_MENU_PAGES_BYTES`].
    FrameTooLong,
    /// The JSON is longer than [`MAX_JSON_BYTES`], or than
    /// [`MAX_FACTS_BYTES`] without its base64.
    JsonTooLong,
    /// The JSON is not the object it should be.
    JsonMalformed,
    /// The frame ends before its JSON does.
    Truncated,
    /// Bytes follow the JSON.
    TrailingBytes,
    /// The kind is one this build does not know.
    KindUnknown,
    /// The state is not a code.
    State,
    /// The state is one that has no pages.
    StateWithoutPages,
    NoPages,
    TooManyPages,
    /// A page has more than [`MAX_PAGE_BUTTONS`] or the menu more than
    /// [`MAX_BUTTONS`].
    TooManyButtons,
    /// A button has more than [`MAX_TARGETS`] or the menu more than
    /// [`MAX_MENU_TARGETS`].
    TooManyTargets,
    TooManyReadings,
    TooManyTitles,
    TooManyPictures,
    /// A picture is longer than [`MAX_PICTURE_BYTES`].
    PictureTooLong,
    /// The pictures are longer than [`MAX_PICTURES_BYTES`] together.
    PicturesTooLong,
    /// A page has no size, or a side past [`MAX_PAGE_SIDE`].
    PageSize,
    /// A button or a link names a page that is not there.
    PageIndex,
    /// A page or a button names a picture that is not there.
    PictureIndex,
    /// A page says its still includes the video frame, and has no still.
    BackgroundWithoutStill,
    /// A button's or a reading's area is empty or reaches past its page.
    AreaOutsidePage,
    /// A Java menu's button has the whole page as its area.
    AreaWholePage,
    /// A reading of the page's frame does not say which area was read.
    ReadingWithoutArea,
    /// A text is empty or longer than [`MAX_TEXT`].
    TextLength,
    /// A text holds a character [`crate::text::is_clean`] refuses.
    TextUnprintable,
    /// A picture's base64 is not that of as many bytes as it says.
    PictureLength,
    /// A picture's base64 is not of the standard alphabet with its padding.
    PictureEncoding,
    /// A picture's bytes are not those that were sent.
    DigestMismatch,
    /// A picture is not a WebP file of one image as the module says.
    PictureFormat,
    /// A picture is an animation.
    PictureAnimated,
    /// A picture has a side past [`MAX_PAGE_SIDE`].
    PictureSize,
    /// A page's still does not have the page's size.
    StillSize,
    /// A button's picture is lossy.
    ButtonPictureLossy,
}

impl fmt::Display for MenuPagesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::FrameTooLong => "the menu pages frame is too long",
            Self::JsonTooLong => "the menu pages' JSON is too long",
            Self::JsonMalformed => "the menu pages' JSON is malformed",
            Self::Truncated => "the menu pages frame is cut short",
            Self::TrailingBytes => "bytes follow the menu pages' JSON",
            Self::KindUnknown => "the menu's kind is not known",
            Self::State => "the menu pages' state is not a code",
            Self::StateWithoutPages => "the menu pages' state has no pages",
            Self::NoPages => "the menu has no page",
            Self::TooManyPages => "the menu has too many pages",
            Self::TooManyButtons => "the menu has too many buttons",
            Self::TooManyTargets => "the menu has too many targets",
            Self::TooManyReadings => "a menu button has too many readings",
            Self::TooManyTitles => "a menu page has too many index titles",
            Self::TooManyPictures => "the menu has too many pictures",
            Self::PictureTooLong => "a menu picture is too long",
            Self::PicturesTooLong => "the menu's pictures are too long together",
            Self::PageSize => "a menu page's size is out of bounds",
            Self::PageIndex => "the menu names a page it does not have",
            Self::PictureIndex => "the menu names a picture it does not have",
            Self::BackgroundWithoutStill => "a menu page's frame is in a still it does not have",
            Self::AreaOutsidePage => "an area lies outside its menu page",
            Self::AreaWholePage => "a Java menu button covers its whole page",
            Self::ReadingWithoutArea => "a reading of a menu page's frame has no area",
            Self::TextLength => "a menu text's length is out of bounds",
            Self::TextUnprintable => "a menu text holds an unprintable character",
            Self::PictureLength => "a menu picture does not have the length it says",
            Self::PictureEncoding => "a menu picture is not valid base64",
            Self::DigestMismatch => "a menu picture is not what was sent",
            Self::PictureFormat => "a menu picture is not a WebP file of one image",
            Self::PictureAnimated => "a menu picture is animated",
            Self::PictureSize => "a menu picture's size is out of bounds",
            Self::StillSize => "a menu still does not have its page's size",
            Self::ButtonPictureLossy => "a menu button's picture is lossy",
        })
    }
}

impl std::error::Error for MenuPagesError {}

/// The JSON as [`decode`] reads it. The base64 is borrowed from the frame.
#[derive(Deserialize)]
struct Header<'a> {
    kind: MenuPagesKind,
    #[serde(deserialize_with = "state")]
    state: MenuPagesState,
    source: MenuPagesSource,
    #[serde(default)]
    language: Option<DiscLanguage>,
    menu_hash: [u8; 32],
    #[serde(deserialize_with = "bounded_pages")]
    pages: Vec<DrawnPage>,
    #[serde(borrow, deserialize_with = "at_most::<_, _, MAX_PICTURES>")]
    pictures: Vec<PictureEntry<'a>>,
}

#[derive(Deserialize)]
struct PictureEntry<'a> {
    length: u64,
    blake3: [u8; 32],
    data: &'a str,
}

/// The JSON as [`encode`] writes it.
#[derive(Serialize)]
struct HeaderRef<'a> {
    kind: MenuPagesKind,
    state: &'a MenuPagesState,
    source: MenuPagesSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    language: Option<DiscLanguage>,
    menu_hash: [u8; 32],
    pages: &'a [DrawnPage],
    pictures: &'a [PictureRef<'a>],
}

#[derive(Serialize)]
struct PictureRef<'a> {
    length: u64,
    blake3: [u8; 32],
    #[serde(serialize_with = "in_pieces")]
    data: &'a [u8],
}

/// The bytes of one piece of base64: a multiple of 3, so that only the last
/// is padded.
const PIECE: usize = 3 << 10;

/// `data` in base64, a piece at a time and never whole in memory.
fn in_pieces<S: Serializer>(data: &[u8], to: S) -> Result<S::Ok, S::Error> {
    struct Base64<'a>(&'a [u8]);
    impl fmt::Display for Base64<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            let mut piece = [0_u8; PIECE / 3 * 4];
            for bytes in self.0.chunks(PIECE) {
                f.write_str(STANDARD.encode_as_str(bytes, piece[..].as_out()))?;
            }
            Ok(())
        }
    }
    to.collect_str(&Base64(data))
}

/// A list of which `MAX` entries are kept, and one more so that [`check`]
/// sees it was too long; the rest is read past.
fn at_most<'de, D: Deserializer<'de>, T: Deserialize<'de>, const MAX: usize>(from: D) -> Result<Vec<T>, D::Error> {
    struct Bounded<T, const MAX: usize>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>, const MAX: usize> Visitor<'de> for Bounded<T, MAX> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a list")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
            let mut kept = Vec::new();
            while kept.len() <= MAX {
                match seq.next_element()? {
                    Some(entry) => kept.push(entry),
                    None => return Ok(kept),
                }
            }
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(kept)
        }
    }
    from.deserialize_seq(Bounded::<T, MAX>(PhantomData))
}

/// The pages, kept until they, their buttons or their targets are past the
/// menu's bounds; [`check`] then sees that they are, and the rest is read
/// past. At most one page more than the bounds allow is ever held.
fn bounded_pages<'de, D: Deserializer<'de>>(from: D) -> Result<Vec<DrawnPage>, D::Error> {
    struct Pages;
    impl<'de> Visitor<'de> for Pages {
        type Value = Vec<DrawnPage>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a list of pages")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<DrawnPage>, A::Error> {
            let mut kept: Vec<DrawnPage> = Vec::new();
            let (mut buttons, mut targets) = (0, 0);
            while kept.len() <= MAX_PAGES && buttons <= MAX_BUTTONS && targets <= MAX_MENU_TARGETS {
                let Some(page) = seq.next_element::<DrawnPage>()? else { return Ok(kept) };
                buttons += page.buttons.len();
                targets += targets_of(&page);
                kept.push(page);
            }
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(kept)
        }
    }
    from.deserialize_seq(Pages)
}

fn targets_of(page: &DrawnPage) -> usize {
    page.buttons.iter().map(|b| b.targets.len()).sum()
}

/// A text of which [`MAX_TEXT`] characters are kept, and one more so that
/// [`check`] sees it was too long.
struct Short(String);

impl<'de> Deserialize<'de> for Short {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        struct Kept;
        impl Visitor<'_> for Kept {
            type Value = Short;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a text")
            }
            fn visit_str<E: de::Error>(self, text: &str) -> Result<Short, E> {
                Ok(Short(text.chars().take(MAX_TEXT + 1).collect()))
            }
        }
        from.deserialize_str(Kept)
    }
}

fn short_text<'de, D: Deserializer<'de>>(from: D) -> Result<Option<String>, D::Error> {
    Ok(Option::<Short>::deserialize(from)?.map(|Short(text)| text))
}

/// A code is far shorter than what [`Short`] keeps, so one that was cut is
/// still refused.
fn state<'de, D: Deserializer<'de>>(from: D) -> Result<MenuPagesState, D::Error> {
    Short::deserialize(from).map(|Short(code)| code.into())
}

/// Counts what is written to it.
struct Count(usize);

impl std::io::Write for Count {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Room for a picture's entry without its `data`: 32 numbers of three
/// digits, a length and the names.
const ENTRY_ROOM: usize = 192;

/// The frame of `facts` and the `pictures` its pages name, each a WebP file.
/// Refused when it would not decode. Beside the frame itself, which is
/// allocated once at about its size, it holds nothing that grows with the
/// pictures' bytes.
pub fn encode<P: AsRef<[u8]>>(facts: &MenuPagesFacts, pictures: &[P]) -> Result<Vec<u8>, MenuPagesError> {
    check(facts, pictures.iter().map(|p| p.as_ref().len() as u64))?;
    let forms = pictures.iter().map(|p| form(p.as_ref())).collect::<Result<Vec<_>, _>>()?;
    check_forms(&facts.pages, &forms)?;
    let entries: Vec<PictureRef<'_>> =
        pictures.iter().map(|p| p.as_ref()).map(|data| PictureRef { length: data.len() as u64, blake3: crate::blake3_digest(data), data }).collect();
    let MenuPagesFacts { kind, state, source, language, menu_hash, pages } = facts;
    let mut header = HeaderRef { kind: *kind, state, source: *source, language: *language, menu_hash: *menu_hash, pages, pictures: &[] };
    let mut count = Count(0);
    serde_json::to_writer(&mut count, &header).map_err(|_| MenuPagesError::JsonMalformed)?;
    if count.0 > MAX_FACTS_BYTES {
        return Err(MenuPagesError::JsonTooLong);
    }
    // `check` bounds the pictures, and with them this sum.
    let base64: usize = pictures.iter().map(|p| base64_length(p.as_ref().len() as u64) as usize).sum();
    let mut frame = Vec::with_capacity(4 + count.0 + base64 + entries.len() * ENTRY_ROOM);
    frame.extend_from_slice(&[0; 4]);
    header.pictures = &entries;
    serde_json::to_writer(&mut frame, &header).map_err(|_| MenuPagesError::JsonMalformed)?;
    let length = frame.len() - 4;
    if length > MAX_JSON_BYTES || length.saturating_sub(base64) > MAX_FACTS_BYTES {
        return Err(MenuPagesError::JsonTooLong);
    }
    let length = u32::try_from(length).map_err(|_| MenuPagesError::JsonTooLong)?;
    frame[..4].copy_from_slice(&length.to_be_bytes());
    Ok(frame)
}

/// Verify the framing, every count, index, area and text, and each picture's
/// length, digest, format and size, before anything is given out. Beside the
/// frame it holds at most [`MAX_PICTURES_BYTES`] of pictures, and nothing of
/// them until everything else holds.
pub fn decode(frame: &[u8]) -> Result<MenuPages, MenuPagesError> {
    if frame.len() as u64 > MAX_MENU_PAGES_BYTES {
        return Err(MenuPagesError::FrameTooLong);
    }
    let (length, json) = frame.split_first_chunk::<4>().ok_or(MenuPagesError::Truncated)?;
    let length = u32::from_be_bytes(*length) as usize;
    if length > MAX_JSON_BYTES {
        return Err(MenuPagesError::JsonTooLong);
    }
    match json.len().cmp(&length) {
        std::cmp::Ordering::Less => return Err(MenuPagesError::Truncated),
        std::cmp::Ordering::Greater => return Err(MenuPagesError::TrailingBytes),
        std::cmp::Ordering::Equal => {}
    }
    let Header { kind, state, source, language, menu_hash, pages, pictures: entries } =
        serde_json::from_slice(json).map_err(|_| MenuPagesError::JsonMalformed)?;
    let facts = MenuPagesFacts { kind, state, source, language, menu_hash, pages };
    check(&facts, entries.iter().map(|e| e.length))?;
    if entries.iter().any(|e| base64_length(e.length) != e.data.len() as u64) {
        return Err(MenuPagesError::PictureLength);
    }
    if length.saturating_sub(entries.iter().map(|e| e.data.len()).sum()) > MAX_FACTS_BYTES {
        return Err(MenuPagesError::JsonTooLong);
    }
    let mut pictures = Vec::with_capacity(entries.len());
    for entry in entries {
        let bytes = picture_bytes(&entry)?;
        if crate::blake3_digest(&bytes) != entry.blake3 {
            return Err(MenuPagesError::DigestMismatch);
        }
        let Form { width, height, coding } = form(&bytes)?;
        pictures.push(DrawnPicture { bytes, blake3: entry.blake3, width, height, coding });
    }
    let forms: Vec<Form> = pictures.iter().map(|p| Form { width: p.width, height: p.height, coding: p.coding }).collect();
    check_forms(&facts.pages, &forms)?;
    Ok(MenuPages { facts, pictures })
}

/// The bytes of `entry`, whose length is checked, in a buffer of just that
/// length.
fn picture_bytes(entry: &PictureEntry<'_>) -> Result<Vec<u8>, MenuPagesError> {
    let length = usize::try_from(entry.length).map_err(|_| MenuPagesError::PictureTooLong)?;
    let data = entry.data.as_bytes();
    // The padding says how many of the last three bytes there are.
    if STANDARD.decoded_length(data).map_err(|_| MenuPagesError::PictureEncoding)? != length {
        return Err(MenuPagesError::PictureLength);
    }
    let mut bytes = vec![0; length];
    let written = STANDARD.decode(data, bytes[..].as_out()).map_err(|_| MenuPagesError::PictureEncoding)?.len();
    if written == length { Ok(bytes) } else { Err(MenuPagesError::PictureLength) }
}

/// Everything of a menu that can be told without its pictures' bytes.
fn check(facts: &MenuPagesFacts, pictures: impl ExactSizeIterator<Item = u64> + Clone) -> Result<(), MenuPagesError> {
    let whole_page = match facts.kind {
        MenuPagesKind::Hdmv | MenuPagesKind::Dvd => true,
        MenuPagesKind::Java => false,
        MenuPagesKind::Unknown => return Err(MenuPagesError::KindUnknown),
    };
    if !crate::messages::is_code(facts.state.code()) {
        return Err(MenuPagesError::State);
    }
    if !facts.state.has_pages() {
        return Err(MenuPagesError::StateWithoutPages);
    }
    let pages = &facts.pages;
    if pages.is_empty() {
        return Err(MenuPagesError::NoPages);
    }
    if pages.len() > MAX_PAGES {
        return Err(MenuPagesError::TooManyPages);
    }
    if pages.iter().any(|p| p.buttons.len() > MAX_PAGE_BUTTONS) || pages.iter().map(|p| p.buttons.len()).sum::<usize>() > MAX_BUTTONS {
        return Err(MenuPagesError::TooManyButtons);
    }
    if pages.iter().map(targets_of).sum::<usize>() > MAX_MENU_TARGETS {
        return Err(MenuPagesError::TooManyTargets);
    }
    let count = pictures.len();
    if count > MAX_PICTURES {
        return Err(MenuPagesError::TooManyPictures);
    }
    if pictures.clone().any(|length| length > MAX_PICTURE_BYTES) {
        return Err(MenuPagesError::PictureTooLong);
    }
    if pictures.sum::<u64>() > MAX_PICTURES_BYTES {
        return Err(MenuPagesError::PicturesTooLong);
    }
    pages.iter().try_for_each(|page| check_page(page, pages.len(), count, whole_page))
}

/// `page`, of a menu of `pages` pages and `pictures` pictures. A button of it
/// may be all of it where `whole_page` says so.
fn check_page(page: &DrawnPage, pages: usize, pictures: usize, whole_page: bool) -> Result<(), MenuPagesError> {
    let page_there = |index: Option<u16>| index.is_none_or(|n| usize::from(n) < pages);
    let picture_there = |index: Option<u16>| index.is_none_or(|n| usize::from(n) < pictures);
    let side = 1..=MAX_PAGE_SIDE;
    if !side.contains(&page.width) || !side.contains(&page.height) {
        return Err(MenuPagesError::PageSize);
    }
    if page.titles.len() > MAX_PAGE_TITLES {
        return Err(MenuPagesError::TooManyTitles);
    }
    let PageLinks { left, right, top, bottom } = page.links;
    if ![left, right, top, bottom].into_iter().all(page_there) {
        return Err(MenuPagesError::PageIndex);
    }
    if !picture_there(page.still) {
        return Err(MenuPagesError::PictureIndex);
    }
    if page.background == PageBackground::Included && page.still.is_none() {
        return Err(MenuPagesError::BackgroundWithoutStill);
    }
    for button in &page.buttons {
        if button.targets.len() > MAX_TARGETS {
            return Err(MenuPagesError::TooManyTargets);
        }
        if button.readings.len() > MAX_READINGS {
            return Err(MenuPagesError::TooManyReadings);
        }
        if !page_there(button.page) {
            return Err(MenuPagesError::PageIndex);
        }
        if !picture_there(button.normal) || !picture_there(button.chosen) {
            return Err(MenuPagesError::PictureIndex);
        }
        if let Some(area) = button.area {
            if !area.on(page.width, page.height) {
                return Err(MenuPagesError::AreaOutsidePage);
            }
            if !whole_page && (area.width, area.height) == (page.width, page.height) {
                return Err(MenuPagesError::AreaWholePage);
            }
        }
        button.written.as_deref().map_or(Ok(()), check_text)?;
        button.readings.iter().try_for_each(|reading| check_reading(reading, page))?;
    }
    Ok(())
}

fn check_reading(reading: &MenuReading, page: &DrawnPage) -> Result<(), MenuPagesError> {
    match reading.area {
        Some(area) if !area.on(page.width, page.height) => return Err(MenuPagesError::AreaOutsidePage),
        Some(_) => {}
        None => match reading.place {
            ReadingPlace::Picture | ReadingPlace::Unknown => {}
            ReadingPlace::OnButton
            | ReadingPlace::Left
            | ReadingPlace::LeftAndAbove
            | ReadingPlace::LeftAndBelow
            | ReadingPlace::Right
            | ReadingPlace::RightAndAbove
            | ReadingPlace::RightAndBelow
            | ReadingPlace::Above
            | ReadingPlace::Below => return Err(MenuPagesError::ReadingWithoutArea),
        },
    }
    match &reading.result {
        ReadingResult::Read { text } => check_text(text),
        ReadingResult::Nothing | ReadingResult::NotAttempted | ReadingResult::Failed | ReadingResult::Unknown => Ok(()),
    }
}

fn check_text(text: &str) -> Result<(), MenuPagesError> {
    if text.is_empty() || text.chars().count() > MAX_TEXT {
        return Err(MenuPagesError::TextLength);
    }
    if crate::text::is_clean(text) { Ok(()) } else { Err(MenuPagesError::TextUnprintable) }
}

/// Whether each still has its page's size and each button's pictures are
/// lossless; `forms` are the pictures'.
fn check_forms(pages: &[DrawnPage], forms: &[Form]) -> Result<(), MenuPagesError> {
    let of = |index: u16| forms.get(usize::from(index)).ok_or(MenuPagesError::PictureIndex);
    for page in pages {
        if let Some(still) = page.still {
            let still = of(still)?;
            if (still.width, still.height) != (page.width, page.height) {
                return Err(MenuPagesError::StillSize);
            }
        }
        for picture in page.buttons.iter().flat_map(|b| [b.normal, b.chosen]).flatten() {
            match of(picture)?.coding {
                PictureCoding::Lossless => {}
                PictureCoding::Lossy { .. } => return Err(MenuPagesError::ButtonPictureLossy),
            }
        }
    }
    Ok(())
}

/// What a WebP file's headers say of its image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Form {
    width: u16,
    height: u16,
    coding: PictureCoding,
}

/// The animation flag of a `VP8X` chunk, and its alpha flag.
const ANIMATED: u8 = 0x02;
const ALPHA: u8 = 0x10;

/// Read the headers of the WebP `file`: `RIFF`, the length of what follows,
/// `WEBP`, then its chunks, which are those the module names and no others.
fn form(file: &[u8]) -> Result<Form, MenuPagesError> {
    use MenuPagesError::PictureFormat as Bad;
    let (head, mut chunks) = file.split_first_chunk::<12>().ok_or(Bad)?;
    let [r, i, f, f2, a, b, c, d, name @ ..] = *head;
    if [r, i, f, f2] != *b"RIFF" || name != *b"WEBP" || u64::from(u32::from_le_bytes([a, b, c, d])) + 8 != file.len() as u64 {
        return Err(Bad);
    }
    let (name, body) = chunk(&mut chunks)?;
    let form = match &name {
        b"VP8L" => {
            let (width, height) = lossless_size(body)?;
            Form { width, height, coding: PictureCoding::Lossless }
        }
        b"VP8 " => {
            let (width, height) = lossy_size(body)?;
            Form { width, height, coding: PictureCoding::Lossy { alpha: false } }
        }
        b"VP8X" => {
            let &[flags, _, _, _, w0, w1, w2, h0, h1, h2] = body else { return Err(Bad) };
            if flags & ANIMATED != 0 {
                return Err(MenuPagesError::PictureAnimated);
            }
            let alpha = flags == ALPHA;
            if !alpha && flags != 0 {
                return Err(Bad);
            }
            let (mut name, mut body) = chunk(&mut chunks)?;
            // An `ALPH` chunk is there exactly when the flag says so.
            if alpha {
                if name != *b"ALPH" {
                    return Err(animated_or_bad(name));
                }
                (name, body) = chunk(&mut chunks)?;
            }
            if name != *b"VP8 " {
                return Err(animated_or_bad(name));
            }
            let (width, height) = lossy_size(body)?;
            let canvas = [[w0, w1, w2], [h0, h1, h2]].map(|[a, b, c]| u32::from_le_bytes([a, b, c, 0]) + 1);
            if canvas != [u32::from(width), u32::from(height)] {
                return Err(Bad);
            }
            Form { width, height, coding: PictureCoding::Lossy { alpha } }
        }
        _ => return Err(animated_or_bad(name)),
    };
    if !chunks.is_empty() {
        return Err(chunk(&mut chunks).map_or(Bad, |(name, _)| animated_or_bad(name)));
    }
    if form.width.max(form.height) > MAX_PAGE_SIDE { Err(MenuPagesError::PictureSize) } else { Ok(form) }
}

fn animated_or_bad(name: [u8; 4]) -> MenuPagesError {
    match &name {
        b"ANIM" | b"ANMF" => MenuPagesError::PictureAnimated,
        _ => MenuPagesError::PictureFormat,
    }
}

/// Take the first chunk off `chunks`: its name and its body, which a zero
/// byte follows when its length is odd.
fn chunk<'a>(chunks: &mut &'a [u8]) -> Result<([u8; 4], &'a [u8]), MenuPagesError> {
    let all: &'a [u8] = chunks;
    let taken = || {
        let (name, rest) = all.split_first_chunk::<4>()?;
        let (length, rest) = rest.split_first_chunk::<4>()?;
        let length = usize::try_from(u32::from_le_bytes(*length)).ok()?;
        let (body, rest) = rest.split_at_checked(length)?;
        Some((*name, body, rest.split_at_checked(length % 2)?.1))
    };
    let (name, body, rest) = taken().ok_or(MenuPagesError::PictureFormat)?;
    *chunks = rest;
    Ok((name, body))
}

/// The width and height of a `VP8L` chunk: 0x2f, then 14 bits each of width
/// and height less one, one for alpha, and three of version, which is 0.
fn lossless_size(body: &[u8]) -> Result<(u16, u16), MenuPagesError> {
    let &[0x2f, a, b, c, d, ..] = body else { return Err(MenuPagesError::PictureFormat) };
    let size = u32::from_le_bytes([a, b, c, d]);
    if size >> 29 != 0 {
        return Err(MenuPagesError::PictureFormat);
    }
    // Each is at most 2^14, so neither cast cuts.
    Ok((((size & 0x3fff) + 1) as u16, (((size >> 14) & 0x3fff) + 1) as u16))
}

/// The width and height of a `VP8 ` chunk: a key frame's tag of three bytes,
/// the lowest bit 0, its start code, then 14 bits each of width and height,
/// each below two of scaling.
fn lossy_size(body: &[u8]) -> Result<(u16, u16), MenuPagesError> {
    let &[tag, _, _, 0x9d, 0x01, 0x2a, a, b, c, d, ..] = body else { return Err(MenuPagesError::PictureFormat) };
    let (width, height) = (u16::from_le_bytes([a, b]) & 0x3fff, u16::from_le_bytes([c, d]) & 0x3fff);
    if tag & 1 != 0 || width == 0 || height == 0 { Err(MenuPagesError::PictureFormat) } else { Ok((width, height)) }
}

#[cfg(test)]
#[path = "menu_pages_tests.rs"]
mod tests;
