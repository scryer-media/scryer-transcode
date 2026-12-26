//! The pages as the frame a worker sends ([`scryer_transcode_link::menu_pages`]).

use std::collections::HashMap;

use mediaprobe::{DiscMenu, MenuRect, MenuTarget, MenuTargetKind};
use scryer_transcode_command::menu_text::MenuArea;
use scryer_transcode_link::menu_pages::{
    self, DependsOn, DiscLanguage, DrawnButton, DrawnPage, DrawnTarget, DrawnTargetKind, MenuHasher, MenuPagesError, MenuPagesFacts, MenuPagesKind,
    MenuPagesPartial, MenuPagesSource, MenuPagesState, MenuReading, PageAspect, PageBackground, PageLinks, ProgramChain, ReadingPlace, ReadingResult, WideFit,
};

use super::{Cut, DiscButton, DiscMenuKind, DiscPage, DiscPages, Encoded, StillFrame, WordsPlace, two_letter};

use crate::dvd_walk::{Aspect, Doubt, Fit, Outcome};

/// How a menu is made into pages. One more whenever the same menu gives other
/// pages than it did, so that those of an earlier worker are replaced.
const DRAWING: &[u8] = b"2";
/// How many bytes of the menu one part of its hash takes.
const HASHED_AT_ONCE: usize = 64 << 10;

impl From<DiscMenuKind> for MenuPagesKind {
    fn from(kind: DiscMenuKind) -> Self {
        match kind {
            DiscMenuKind::Hdmv => Self::Hdmv,
            DiscMenuKind::Dvd => Self::Dvd,
        }
    }
}

/// What tells `menu` from another, wherever its files came from: everything
/// the reader made of them, as `write` writes it, which has to be the same
/// bytes for the same menu, and how this build draws one ([`DRAWING`]). At
/// most 64 KiB of that is held.
pub fn menu_hash(menu: &DiscMenu, write: impl FnOnce(&DiscMenu, &mut dyn std::io::Write) -> std::io::Result<()>) -> std::io::Result<[u8; 32]> {
    let mut hashed = Hashed { hasher: MenuHasher::new(DiscMenuKind::of(menu).into()), waiting: Vec::with_capacity(HASHED_AT_ONCE) };
    write(menu, &mut hashed)?;
    hashed.hasher.part("menu", &hashed.waiting).part("drawing", DRAWING);
    Ok(hashed.hasher.finish())
}

/// Hands what is written to the hasher in parts of one length, however it is
/// written.
struct Hashed {
    hasher: MenuHasher,
    waiting: Vec<u8>,
}

impl std::io::Write for Hashed {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let taken = bytes.len().min(HASHED_AT_ONCE - self.waiting.len());
        self.waiting.extend_from_slice(&bytes[..taken]);
        if self.waiting.len() == HASHED_AT_ONCE {
            self.hasher.part("menu", &self.waiting);
            self.waiting.clear();
        }
        Ok(taken)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl DiscPages {
    /// Whether all of the menu is here; what is missing the most of it when
    /// not.
    pub fn state(&self) -> MenuPagesState {
        let missing = &self.missing;
        let past_a_bound = missing.crowded_pages + missing.sizeless_pages + missing.buttons + missing.targets + missing.titles > 0;
        MenuPagesState::Partial(match missing.cut {
            Some(Cut::Late) => MenuPagesPartial::DrawingDeadline,
            Some(Cut::PictureBytes) => MenuPagesPartial::PictureBytesLimit,
            None if missing.pages > 0 => MenuPagesPartial::PageLimit,
            None if past_a_bound => MenuPagesPartial::LimitReached,
            None if missing.frames > 0 => MenuPagesPartial::BackgroundMissing,
            None if missing.graphics + missing.pictures > 0 => MenuPagesPartial::PicturesMissing,
            None => return MenuPagesState::Complete,
        })
    }

    /// What the frame says of the pages.
    pub fn facts(&self, source: MenuPagesSource, menu_hash: [u8; 32]) -> MenuPagesFacts {
        let places: HashMap<u32, u16> =
            self.pages.iter().enumerate().rev().filter_map(|(at, page)| Some((u32::from(page.id), u16::try_from(at).ok()?))).collect();
        MenuPagesFacts {
            kind: self.kind.into(),
            state: self.state(),
            source,
            language: self.language(|_| true).and_then(|code| DiscLanguage::new(&code)),
            menu_hash,
            pages: self.pages.iter().map(|page| drawn_page(page, &places)).collect(),
        }
    }

    /// The frame, with the pictures [`Encoded`] kept.
    pub fn frame(&self, pictures: &Encoded, source: MenuPagesSource, menu_hash: [u8; 32]) -> Result<Vec<u8>, MenuPagesError> {
        menu_pages::encode(&self.facts(source, menu_hash), &pictures.0)
    }
}

fn drawn_page(page: &DiscPage, places: &HashMap<u32, u16>) -> DrawnPage {
    let still = picture(page.still);
    DrawnPage {
        width: page.width,
        height: page.height,
        still,
        background: match page.frame {
            StillFrame::Shown if still.is_some() => PageBackground::Included,
            StillFrame::Shown | StillFrame::Failed(_) => PageBackground::Missing,
            StillFrame::NotDrawn if page.clip.is_some() => PageBackground::Missing,
            StillFrame::NotDrawn | StillFrame::NoClip | StillFrame::OverTitle => PageBackground::None,
        },
        id: Some(page.id),
        playlist: page.playlist,
        titles: page.titles.clone(),
        aspect: page.shape.map(|shape| match shape.aspect {
            Aspect::Standard => PageAspect::Standard,
            Aspect::Wide => PageAspect::Wide,
        }),
        wide_fit: page.shape.and_then(|shape| shape.fit).map(|fit| match fit {
            Fit::PanScanOrLetterbox => WideFit::PanScanOrLetterbox,
            Fit::PanScan => WideFit::PanScan,
            Fit::Letterbox => WideFit::Letterbox,
            Fit::Neither => WideFit::Neither,
        }),
        program_chain: page.chain.map(|chain| ProgramChain { title_set: chain.title_set, number: chain.number }),
        pop_up: page.pop_up,
        language: page.language.as_deref().and_then(two_letter).and_then(|code| DiscLanguage::new(&code)),
        buttons: page.buttons.iter().map(|button| drawn_button(button, places)).collect(),
        links: PageLinks::default(),
    }
}

fn drawn_button(button: &DiscButton, places: &HashMap<u32, u16>) -> DrawnButton {
    DrawnButton {
        area: button.area.map(area),
        id: Some(button.id),
        auto_action: button.auto_action,
        normal: picture(button.normal),
        chosen: picture(button.chosen),
        targets: button.targets.iter().map(|said| DrawnTarget { by_running: matches!(button.ran, Some(Outcome::Reached(_))), ..target(said) }).collect(),
        depends_on: depends_on(button),
        page: lands_on(&button.targets).and_then(|id| places.get(&id).copied()),
        playlist_repeated: false,
        written: None,
        readings: button
            .readings
            .iter()
            .map(|reading| MenuReading {
                place: place(reading.place),
                area: Some(area(reading.area)),
                result: reading.text.clone().map_or(ReadingResult::NotAttempted, ReadingResult::from),
            })
            .collect(),
    }
}

/// What a button's outcome hangs on. One whose commands name their target
/// outright has none, whatever ended the walk.
fn depends_on(button: &DiscButton) -> Option<DependsOn> {
    let Some(Outcome::Unsure(doubt)) = button.ran else { return None };
    let open = button.targets.is_empty() || button.targets.iter().any(|target| target.computed);
    open.then_some(match doubt {
        Doubt::Resume => DependsOn::Resume,
        Doubt::Before => DependsOn::Before,
        Doubt::Random => DependsOn::Random,
        Doubt::Timer => DependsOn::Timer,
        Doubt::Selection => DependsOn::Selection,
        Doubt::Position => DependsOn::Position,
        Doubt::Unread => DependsOn::Unread,
        Doubt::Nowhere => DependsOn::Nowhere,
        Doubt::Limit => DependsOn::Limit,
    })
}

/// The page a button leads to when that is all it does: every target of it
/// is that page, and none hangs on a value its commands do not set.
fn lands_on(targets: &[MenuTarget]) -> Option<u32> {
    let id = targets.first()?.number?;
    targets.iter().all(|target| target.kind == MenuTargetKind::Page && target.number == Some(id) && !target.computed).then_some(id)
}

fn target(target: &MenuTarget) -> DrawnTarget {
    let MenuTarget { kind, number, audio, subtitle, computed, chapter, title_set, title, sequence, mark, item } = *target;
    let kind = match kind {
        MenuTargetKind::Playlist => DrawnTargetKind::Playlist,
        MenuTargetKind::Title => DrawnTargetKind::Title,
        MenuTargetKind::Page => DrawnTargetKind::Page,
        MenuTargetKind::Object => DrawnTargetKind::Object,
        MenuTargetKind::Chapter => DrawnTargetKind::Chapter,
        MenuTargetKind::Menu => DrawnTargetKind::Menu,
    };
    DrawnTarget { item, mark, chapter, title_set, audio, subtitle, computed, title, sequence, ..DrawnTarget::new(kind, number) }
}

fn place(place: WordsPlace) -> ReadingPlace {
    match place {
        WordsPlace::Picture => ReadingPlace::Picture,
        WordsPlace::OnButton => ReadingPlace::OnButton,
        WordsPlace::Left => ReadingPlace::Left,
        WordsPlace::LeftAndAbove => ReadingPlace::LeftAndAbove,
        WordsPlace::LeftAndBelow => ReadingPlace::LeftAndBelow,
        WordsPlace::Right => ReadingPlace::Right,
        WordsPlace::RightAndAbove => ReadingPlace::RightAndAbove,
        WordsPlace::RightAndBelow => ReadingPlace::RightAndBelow,
        WordsPlace::Above => ReadingPlace::Above,
        WordsPlace::Below => ReadingPlace::Below,
    }
}

fn area(rect: MenuRect) -> MenuArea {
    MenuArea { x: rect.x, y: rect.y, width: rect.width, height: rect.height }
}

/// A picture's number; there are fewer of them than it can hold.
fn picture(number: Option<usize>) -> Option<u16> {
    number.and_then(|number| u16::try_from(number).ok())
}
