//! Pictures of a disc's menu, a Blu-ray's HDMV menu or a DVD's, from what
//! mediaprobe's `read_disc_menu` reads: each button in each state as an
//! RGBA picture and a PNG with alpha, each page's buttons composed at page
//! size over a transparent background, and each page's hot zones.
//!
//! Nothing here runs a process or touches a file: the caller hands in the
//! menu and takes the pictures back.
//!
//! # Following libbluray
//!
//! Behaviour follows libbluray's graphics controller; no code is copied.
//!
//! - A button is drawn at its own position with the object for its state,
//!   at that object's size, and a state without an object draws nothing
//!   (`_render_page`, `_render_button`, `_find_object_for_button`).
//! - A drawn object replaces what is under it in the graphics plane,
//!   transparent pixels included (`_render_object`).
//! - A palette entry is Y, Cr and Cb in limited range with the colour
//!   matrix of the video the page is drawn over, and its fourth byte is the
//!   opacity, 0 fully transparent; entry 255 is always transparent
//!   (`BD_PG_PALETTE_ENTRY` in `overlay.h`; `pg_decode_palette_update` reads
//!   the entries in that order). The matrix is BT.601 for standard
//!   definition pages, 576 lines or fewer, and BT.709 above.
//!
//! The reader lists every button of a page, the alternatives of one button
//! group included, without saying which of them the disc enables; a
//! composite draws them all, in the disc's order.
//!
//! # DVD pages
//!
//! A DVD page carries a subpicture unit instead of button images. Its
//! decoding follows ffmpeg's DVD subtitle decoder (`libavcodec/dvdsubdec.c`);
//! no code is copied.
//!
//! - The control sequences are walked from the offset in the unit's
//!   second and third bytes, each to its `0xff` end, then to the next one
//!   until a sequence names itself (`decode_dvd_subtitles`). Each sequence
//!   takes effect at its date, and what is shown at a time is every
//!   sequence up to it applied in order: the last area, field offsets,
//!   colours and contrasts set, shown unless the last start or stop
//!   command stopped it. ffmpeg instead flattens the whole unit into one
//!   picture, so its last area wins whatever its date; libdvdnav decodes no
//!   subpicture and leaves the timing to the player's decoder, which
//!   applies sequences as their dates come. A menu is shown as it appears:
//!   every sequence of the first date, so a later change of colours is not
//!   drawn ([`SubpictureTime`]).
//! - Each line is runs of two-bit pixels, coded in one to four nibbles; a
//!   run of length zero fills the rest of the line, a run past the line's
//!   end is refused, and each line ends on a byte boundary. The top field
//!   holds the even lines from the first offset, the bottom field the odd
//!   lines from the second (`decode_run_2bit`, `decode_rle`).
//! - A pixel value's colour is an entry of the program chain's 16 Y, Cr and
//!   Cb colours, and its contrast, 0 to 15, is its opacity in fifteenths
//!   (`alpha[i] * 17` in `guess_palette`). DVD pages are standard
//!   definition, so the matrix is BT.601.
//! - The whole unit is drawn in its own colours. A button is the unit's
//!   pixels inside its rectangle, in the unit's colours when normal and in
//!   its highlight's selected or activated colours otherwise; a composite in
//!   one of those states draws the unit, then every button in that state.
//!
//! Units with 8-bit pixels or 4-byte offsets (`0x83` to `0x86`) are
//! refused.
//!
//! # What a DVD's buttons do
//!
//! The reader gives a button's commands unrun. The [`dvd_walk`] module runs
//! them.
//!
//! # Java menus
//!
//! A Blu-ray's menu may be a Java program instead. The `java` feature runs
//! one and draws its pages (the `java` module); without it nothing of that is
//! built.

#[cfg(feature = "java")]
pub mod disc_pages;
pub mod dvd_walk;
#[cfg(feature = "java")]
pub mod java;
#[cfg(feature = "java")]
mod webp;

use std::borrow::Cow;
use std::fmt;

pub use mediaprobe::{DiscMenu, MenuButton, MenuColours, MenuHighlight, MenuImage, MenuPage, MenuProgramChain, MenuRect, MenuSubpicture, MenuTarget};
use serde::Serialize;

/// The largest width or height of a page or an image, as the reader's.
pub const IMAGE_SIDE_LIMIT: u16 = 4096;
/// The most bytes one call holds for its pictures, as the reader's per-menu
/// bound: each picture's RGBA pixels, and its PNG counted at the same size.
pub const MENU_BYTES: usize = 64 << 20;
/// A palette's length: 256 entries of four bytes.
pub const PALETTE_BYTES: usize = 1024;
/// The palette entry that is always transparent.
pub const TRANSPARENT_ENTRY: u8 = 0xff;
/// A DVD subpicture's palette: 16 colours of Y, Cr and Cb.
pub const SUBPICTURE_PALETTE_BYTES: usize = 48;
/// Control sequences walked in one subpicture unit.
const CONTROL_SEQUENCE_LIMIT: usize = 256;

/// Stable codes for [`RenderError`]. A released code is never renamed or
/// reused.
pub mod codes {
    /// A page's width or height is zero or past [`IMAGE_SIDE_LIMIT`](crate::IMAGE_SIDE_LIMIT).
    pub const MENU_PAGE_SIZE: &str = "MENU_PAGE_SIZE";
    /// An image's width or height is zero or past [`IMAGE_SIDE_LIMIT`](crate::IMAGE_SIDE_LIMIT).
    pub const MENU_IMAGE_SIZE: &str = "MENU_IMAGE_SIZE";
    /// An image's pixel count is not its width times its height.
    pub const MENU_IMAGE_PIXELS: &str = "MENU_IMAGE_PIXELS";
    /// An image's palette is not 256 entries of four bytes.
    pub const MENU_PALETTE_SIZE: &str = "MENU_PALETTE_SIZE";
    /// The pictures of one call would pass [`MENU_BYTES`](crate::MENU_BYTES).
    pub const MENU_BUDGET: &str = "MENU_BUDGET";
    /// The PNG encoder refused a picture.
    pub const MENU_PNG: &str = "MENU_PNG";
    /// A DVD page's subpicture is malformed, not a two-bit unit, or its
    /// palette is not 16 colours of three bytes.
    pub const MENU_SUBPICTURE: &str = "MENU_SUBPICTURE";

    /// Every code.
    pub const ALL: [&str; 7] = [MENU_PAGE_SIZE, MENU_IMAGE_SIZE, MENU_IMAGE_PIXELS, MENU_PALETTE_SIZE, MENU_BUDGET, MENU_PNG, MENU_SUBPICTURE];
}

/// Why a menu could not be drawn. Malformed or oversized input is refused
/// before anything is allocated for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderError {
    /// A page's width or height is zero or past [`IMAGE_SIDE_LIMIT`].
    PageSize { page: u8, width: u16, height: u16 },
    /// An image's width or height is zero or past [`IMAGE_SIDE_LIMIT`].
    ImageSize { width: u16, height: u16 },
    /// An image holds `pixels` indexes for `width` by `height`.
    ImagePixels { width: u16, height: u16, pixels: usize },
    /// An image's palette holds `bytes` bytes, not [`PALETTE_BYTES`].
    PaletteSize { bytes: usize },
    /// The call's pictures would take `bytes`, past [`MENU_BYTES`].
    Budget { bytes: usize },
    /// The PNG encoder refused a picture.
    Png,
    /// Page `page`'s subpicture is malformed, not a two-bit unit, or its
    /// palette is not [`SUBPICTURE_PALETTE_BYTES`].
    Subpicture { page: u8 },
}

impl RenderError {
    /// The error's stable code, one of [`codes::ALL`].
    pub fn code(&self) -> &'static str {
        match self {
            Self::PageSize { .. } => codes::MENU_PAGE_SIZE,
            Self::ImageSize { .. } => codes::MENU_IMAGE_SIZE,
            Self::ImagePixels { .. } => codes::MENU_IMAGE_PIXELS,
            Self::PaletteSize { .. } => codes::MENU_PALETTE_SIZE,
            Self::Budget { .. } => codes::MENU_BUDGET,
            Self::Png => codes::MENU_PNG,
            Self::Subpicture { .. } => codes::MENU_SUBPICTURE,
        }
    }
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PageSize { page, width, height } => write!(f, "menu page {page} is {width}x{height}, outside 1 to {IMAGE_SIDE_LIMIT} a side"),
            Self::ImageSize { width, height } => write!(f, "a menu image is {width}x{height}, outside 1 to {IMAGE_SIDE_LIMIT} a side"),
            Self::ImagePixels { width, height, pixels } => write!(f, "a {width}x{height} menu image holds {pixels} pixels"),
            Self::PaletteSize { bytes } => write!(f, "a menu palette holds {bytes} bytes, not {PALETTE_BYTES}"),
            Self::Budget { bytes } => write!(f, "the menu's pictures would take {bytes} bytes, past {MENU_BYTES}"),
            Self::Png => f.write_str("the PNG encoder refused a menu picture"),
            Self::Subpicture { page } => write!(f, "the subpicture of menu page {page} cannot be drawn"),
        }
    }
}

impl std::error::Error for RenderError {}

/// A button's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ButtonState {
    /// Not selected: the button's `image`.
    Normal,
    /// Selected: the button's `selected_image`.
    Selected,
    /// Activated: the button's `activated_image`.
    Activated,
}

impl ButtonState {
    /// Every state: normal, selected, activated.
    pub const ALL: [ButtonState; 3] = [ButtonState::Normal, ButtonState::Selected, ButtonState::Activated];

    /// The button's own image in this state, if it has one. A DVD button
    /// has none; it is drawn from its page's subpicture.
    pub fn image(self, button: &MenuButton) -> Option<&MenuImage> {
        match self {
            Self::Normal => button.image.as_ref(),
            Self::Selected => button.selected_image.as_ref(),
            Self::Activated => button.activated_image.as_ref(),
        }
    }

    fn at(self) -> usize {
        self as usize
    }
}

/// The colour matrix a palette's Y, Cr and Cb are in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ColourMatrix {
    /// Standard definition video.
    Bt601,
    /// High definition video.
    Bt709,
}

impl ColourMatrix {
    /// The matrix of the video a page of this size is drawn over: BT.601 up
    /// to 576 lines, BT.709 above.
    pub fn for_page(page: &MenuPage) -> Self {
        if page.height <= 576 { Self::Bt601 } else { Self::Bt709 }
    }

    /// The red and blue weights, Kr and Kb.
    fn weights(self) -> (f64, f64) {
        match self {
            Self::Bt601 => (0.299, 0.114),
            Self::Bt709 => (0.2126, 0.0722),
        }
    }
}

/// A picture: `width * height` pixels of red, green, blue and alpha, row by
/// row from the top. Alpha is straight, not premultiplied; a fully
/// transparent pixel is all zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picture {
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
    /// Four bytes a pixel.
    pub rgba: Vec<u8>,
}

impl Picture {
    /// The picture as an 8-bit RGBA PNG.
    pub fn to_png(&self) -> Result<Vec<u8>, RenderError> {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, u32::from(self.width), u32::from(self.height));
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|_| RenderError::Png)?;
        writer.write_image_data(&self.rgba).map_err(|_| RenderError::Png)?;
        writer.finish().map_err(|_| RenderError::Png)?;
        Ok(out)
    }

    /// The picture a [`Self::to_png`] PNG holds. Any other kind of PNG, or
    /// one with a side past [`IMAGE_SIDE_LIMIT`], is refused.
    pub fn from_png(data: &[u8]) -> Result<Self, RenderError> {
        let limits = png::Limits { bytes: MENU_BYTES };
        let mut reader = png::Decoder::new_with_limits(std::io::Cursor::new(data), limits).read_info().map_err(|_| RenderError::Png)?;
        let info = reader.info();
        let side = |side: u32| u16::try_from(side).ok().filter(|side| *side <= IMAGE_SIDE_LIMIT).ok_or(RenderError::Png);
        let (width, height) = (side(info.width)?, side(info.height)?);
        if (info.color_type, info.bit_depth) != (png::ColorType::Rgba, png::BitDepth::Eight) {
            return Err(RenderError::Png);
        }
        let mut rgba = vec![0; usize::from(width) * usize::from(height) * 4];
        if reader.output_buffer_size() != Some(rgba.len()) {
            return Err(RenderError::Png);
        }
        reader.next_frame(&mut rgba).map_err(|_| RenderError::Png)?;
        Ok(Self { width, height, rgba })
    }
}

/// A button's hot zone on its page.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ButtonZone {
    /// The button's id.
    pub id: u16,
    /// Where the button is, in page pixels.
    pub rect: MenuRect,
    /// What the button leads to, as the reader found it.
    pub targets: Vec<MenuTarget>,
}

/// A page's size and hot zones, for drawing them over its pictures.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PageLayout {
    /// The page's id.
    pub id: u8,
    /// Page width in pixels.
    pub width: u16,
    /// Page height in pixels.
    pub height: u16,
    /// The matrix its palettes are converted with.
    pub matrix: ColourMatrix,
    /// Its buttons, in the disc's order.
    pub buttons: Vec<ButtonZone>,
}

/// One button drawn in one state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedButton {
    /// The button's id.
    pub id: u16,
    /// The state drawn.
    pub state: ButtonState,
    /// Where its top left corner goes on the page.
    pub x: u16,
    /// As `x`, from the top.
    pub y: u16,
    /// The picture, at the image's own size.
    pub picture: Picture,
    /// The picture as a PNG.
    pub png: Vec<u8>,
}

/// A page's buttons composed in one state at page size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedComposite {
    /// The state every button is drawn in.
    pub state: ButtonState,
    /// The picture, transparent where no button draws.
    pub picture: Picture,
    /// The picture as a PNG.
    pub png: Vec<u8>,
}

/// Everything drawn for one page.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderedPage {
    /// The page's size and hot zones.
    pub layout: PageLayout,
    /// Each button in each state it has an image for: per button in the
    /// disc's order, normal, selected, then activated.
    pub buttons: Vec<RenderedButton>,
    /// The composite in each state, normal, selected, then activated.
    pub composites: Vec<RenderedComposite>,
}

/// The page's size and hot zones.
pub fn describe_page(page: &MenuPage) -> PageLayout {
    PageLayout {
        id: page.id,
        width: page.width,
        height: page.height,
        matrix: ColourMatrix::for_page(page),
        buttons: page.buttons.iter().map(|b| ButtonZone { id: b.id, rect: b.rect, targets: b.targets.clone() }).collect(),
    }
}

/// Each page's size and hot zones, in the menu's order.
pub fn describe_menu(menu: &DiscMenu) -> Vec<PageLayout> {
    menu.pages.iter().map(describe_page).collect()
}

/// A palette as RGBA, one entry of four bytes each.
pub fn palette_rgba(palette: &[u8], matrix: ColourMatrix) -> Result<[[u8; 4]; 256], RenderError> {
    if palette.len() != PALETTE_BYTES {
        return Err(RenderError::PaletteSize { bytes: palette.len() });
    }
    let (kr, kb) = matrix.weights();
    let kg = 1.0 - kr - kb;
    let mut out = [[0u8; 4]; 256];
    for (i, (entry, rgba)) in palette.as_chunks::<4>().0.iter().zip(out.iter_mut()).enumerate() {
        let [y, cr, cb, alpha] = *entry;
        if alpha == 0 || i == usize::from(TRANSPARENT_ENTRY) {
            continue;
        }
        let y = (f64::from(y) - 16.0) * 255.0 / 219.0;
        let cr = (f64::from(cr) - 128.0) * 255.0 / 224.0;
        let cb = (f64::from(cb) - 128.0) * 255.0 / 224.0;
        let r = y + 2.0 * (1.0 - kr) * cr;
        let g = y - 2.0 * kb * (1.0 - kb) / kg * cb - 2.0 * kr * (1.0 - kr) / kg * cr;
        let b = y + 2.0 * (1.0 - kb) * cb;
        *rgba = [channel(r), channel(g), channel(b), alpha];
    }
    Ok(out)
}

fn channel(v: f64) -> u8 {
    v.round().clamp(0.0, 255.0) as u8
}

/// The image as a picture at its own size.
pub fn render_image(image: &MenuImage, matrix: ColourMatrix) -> Result<Picture, RenderError> {
    check_image(image)?;
    Budget::default().charge(picture_bytes(image.width, image.height))?;
    draw_image(image, matrix)
}

/// The page's buttons in `state`, each at its position over a transparent
/// page, in the disc's order; a later button replaces what an earlier one
/// drew under it. A DVD page's subpicture is drawn first.
pub fn render_composite(page: &MenuPage, state: ButtonState) -> Result<Picture, RenderError> {
    check_page(page)?;
    let mut budget = Budget::default();
    budget.charge(picture_bytes(page.width, page.height))?;
    let looks = looks(page, &mut budget)?;
    compose(page, &looks, state)
}

/// Everything for one page: its layout, each button in each state it has an
/// image for, and the composite in every state, each picture with its PNG.
/// The whole page is checked and its bytes counted against [`MENU_BYTES`]
/// before any picture is drawn.
pub fn render_page(page: &MenuPage) -> Result<RenderedPage, RenderError> {
    check_page(page)?;
    let mut budget = Budget::default();
    for _ in ButtonState::ALL {
        budget.charge(picture_bytes(page.width, page.height))?;
    }
    let looks = looks(page, &mut budget)?;
    for placed in looks.buttons.iter().flatten().flatten() {
        budget.charge(picture_bytes(placed.image.width, placed.image.height))?;
    }
    let matrix = ColourMatrix::for_page(page);
    let mut buttons = Vec::new();
    for (button, states) in page.buttons.iter().zip(&looks.buttons) {
        for (state, placed) in ButtonState::ALL.into_iter().zip(states) {
            if let Some(placed) = placed {
                let picture = draw_image(&placed.image, matrix)?;
                let png = picture.to_png()?;
                buttons.push(RenderedButton { id: button.id, state, x: placed.x, y: placed.y, picture, png });
            }
        }
    }
    let mut composites = Vec::with_capacity(ButtonState::ALL.len());
    for state in ButtonState::ALL {
        let picture = compose(page, &looks, state)?;
        let png = picture.to_png()?;
        composites.push(RenderedComposite { state, picture, png });
    }
    Ok(RenderedPage { layout: describe_page(page), buttons, composites })
}

/// A DVD subpicture unit decoded: where it is drawn and its two-bit pixel
/// values, with the colours its control sequences give them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedSubpicture {
    /// Its display area on the page.
    pub rect: MenuRect,
    /// `width * height` pixel values, 0 to 3, row by row from the top.
    pub pixels: Vec<u8>,
    /// The palette entry and contrast of each pixel value.
    pub colours: MenuColours,
}

/// When a subpicture unit is looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubpictureTime {
    /// As a menu appears: the sequences of the unit's first date.
    Menu,
    /// This many 1024/90000 s ticks after the unit's presentation time:
    /// every sequence dated up to it.
    At(u16),
}

/// Decodes page `page`'s subpicture unit `subpicture` as the menu shows it.
pub fn decode_subpicture(page: u8, subpicture: &MenuSubpicture) -> Result<DecodedSubpicture, RenderError> {
    decode_subpicture_at(page, subpicture, SubpictureTime::Menu)
}

/// Decodes page `page`'s subpicture unit `subpicture` as it is shown at
/// `time`; refused when nothing is shown then.
pub fn decode_subpicture_at(page: u8, subpicture: &MenuSubpicture, time: SubpictureTime) -> Result<DecodedSubpicture, RenderError> {
    let buf = subpicture.data.as_slice();
    control(buf, time).and_then(|unit| decode_pixels(buf, unit)).ok_or(RenderError::Subpicture { page })
}

/// What a unit's picture control sequence sets.
struct Control {
    rect: MenuRect,
    offsets: (usize, usize),
    colours: MenuColours,
}

/// What the unit's control sequences set for `time`; `None` when the unit
/// is malformed or shows no picture then.
fn control(buf: &[u8], time: SubpictureTime) -> Option<Control> {
    let word = |at: usize| buf.get(at..at + 2).map(|b| usize::from(u16::from_be_bytes([b[0], b[1]])));
    // Below ten bytes the unit holds no control sequence; a zero size marks
    // 4-byte offsets.
    if buf.len() < 10 || word(0)? == 0 {
        return None;
    }
    let mut colours = MenuColours::default();
    let (mut area, mut offsets, mut stopped) = (None, None, false);
    let mut first_date = None;
    let mut at = word(2)?;
    for _ in 0..CONTROL_SEQUENCE_LIMIT {
        if at == 0 || at >= buf.len() - 4 {
            return None;
        }
        let date = word(at)?;
        let first = *first_date.get_or_insert(date);
        let applies = match time {
            SubpictureTime::Menu => date == first,
            SubpictureTime::At(ticks) => date <= usize::from(ticks),
        };
        if !applies {
            break;
        }
        let next = word(at + 2)?;
        let mut pos = at + 4;
        while let Some(&command) = buf.get(pos) {
            pos += 1;
            let width = match command {
                0x03 | 0x04 => 2,
                0x05 => 6,
                0x06 => 4,
                _ => 0,
            };
            let b = buf.get(pos..pos + width)?;
            pos += width;
            match command {
                0x00 | 0x01 => stopped = false,
                0x02 => stopped = true,
                0x03 => colours.colours = [b[1] & 0x0f, b[1] >> 4, b[0] & 0x0f, b[0] >> 4],
                0x04 => colours.contrasts = [b[1] & 0x0f, b[1] >> 4, b[0] & 0x0f, b[0] >> 4],
                0x05 => {
                    let x1 = u16::from(b[0]) << 4 | u16::from(b[1] >> 4);
                    let x2 = u16::from(b[1] & 0x0f) << 8 | u16::from(b[2]);
                    let y1 = u16::from(b[3]) << 4 | u16::from(b[4] >> 4);
                    let y2 = u16::from(b[4] & 0x0f) << 8 | u16::from(b[5]);
                    area = Some((x1, y1, (x2 + 1).saturating_sub(x1), (y2 + 1).saturating_sub(y1)));
                }
                0x06 => offsets = Some((usize::from(u16::from_be_bytes([b[0], b[1]])), usize::from(u16::from_be_bytes([b[2], b[3]])))),
                0x83..=0x86 => return None,
                _ => break,
            }
        }
        // The last sequence names itself; one that points back ends the walk.
        if next <= at {
            break;
        }
        at = next;
    }
    let (Some((x, y, width, height)), Some((top, bottom))) = (area, offsets) else { return None };
    if stopped || width == 0 || height < 2 || top >= buf.len() || bottom >= buf.len() {
        return None;
    }
    Some(Control { rect: MenuRect { x, y, width, height }, offsets: (top, bottom), colours })
}

/// The unit's two fields, interleaved.
fn decode_pixels(buf: &[u8], unit: Control) -> Option<DecodedSubpicture> {
    let (w, h) = (usize::from(unit.rect.width), usize::from(unit.rect.height));
    let mut pixels = vec![0; w * h];
    decode_field(buf, unit.offsets.0, w, h.div_ceil(2), &mut pixels, 0)?;
    decode_field(buf, unit.offsets.1, w, h / 2, &mut pixels, 1)?;
    Some(DecodedSubpicture { rect: unit.rect, pixels, colours: unit.colours })
}

/// Decodes `rows` lines of `width` two-bit pixels from byte `start` of
/// `buf` into every second line of `pixels` from line `first`; `None` when
/// the data runs out or a run passes a line's end.
fn decode_field(buf: &[u8], start: usize, width: usize, rows: usize, pixels: &mut [u8], first: usize) -> Option<()> {
    let mut nibble = 2 * start;
    for row in 0..rows {
        let line = &mut pixels[(first + 2 * row) * width..][..width];
        let mut x = 0;
        while x < width {
            let mut v = 0u32;
            let mut t = 1u32;
            while v < t && t <= 0x40 {
                let byte = *buf.get(nibble / 2)?;
                v = v << 4 | u32::from(if nibble % 2 == 0 { byte >> 4 } else { byte & 0x0f });
                nibble += 1;
                t <<= 2;
            }
            let run = if v < 4 { width - x } else { (v >> 2) as usize };
            if run > width - x {
                return None;
            }
            line[x..x + run].fill((v & 3) as u8);
            x += run;
        }
        nibble = nibble.next_multiple_of(2);
    }
    Some(())
}

/// A palette for a DVD image: pixel values 0 to 3 take the colours and
/// contrasts `colours` names from the 16 colours of `palette`.
pub fn subpicture_palette(palette: &[u8], colours: &MenuColours) -> Option<Vec<u8>> {
    if palette.len() != SUBPICTURE_PALETTE_BYTES {
        return None;
    }
    let mut out = vec![0; PALETTE_BYTES];
    for (value, entry) in out.as_chunks_mut::<4>().0.iter_mut().take(4).enumerate() {
        let colour = usize::from(colours.colours[value] & 0x0f) * 3;
        let contrast = colours.contrasts[value] & 0x0f;
        *entry = [palette[colour], palette[colour + 1], palette[colour + 2], contrast * 17];
    }
    Some(out)
}

/// Bytes counted for one picture: its RGBA pixels and its PNG.
fn picture_bytes(width: u16, height: u16) -> usize {
    2 * 4 * usize::from(width) * usize::from(height)
}

/// Bytes counted for one palette image.
fn image_bytes(width: u16, height: u16) -> usize {
    usize::from(width) * usize::from(height) + PALETTE_BYTES
}

#[derive(Default)]
struct Budget(usize);

impl Budget {
    fn charge(&mut self, bytes: usize) -> Result<(), RenderError> {
        let total = self.0.saturating_add(bytes);
        if total > MENU_BYTES {
            return Err(RenderError::Budget { bytes: total });
        }
        self.0 = total;
        Ok(())
    }
}

fn check_side(side: u16) -> bool {
    (1..=IMAGE_SIDE_LIMIT).contains(&side)
}

fn check_image(image: &MenuImage) -> Result<(), RenderError> {
    let (width, height) = (image.width, image.height);
    if !check_side(width) || !check_side(height) {
        return Err(RenderError::ImageSize { width, height });
    }
    if image.pixels.len() != usize::from(width) * usize::from(height) {
        return Err(RenderError::ImagePixels { width, height, pixels: image.pixels.len() });
    }
    if image.palette.len() != PALETTE_BYTES {
        return Err(RenderError::PaletteSize { bytes: image.palette.len() });
    }
    Ok(())
}

fn check_page(page: &MenuPage) -> Result<(), RenderError> {
    if !check_side(page.width) || !check_side(page.height) {
        return Err(RenderError::PageSize { page: page.id, width: page.width, height: page.height });
    }
    if page.subpicture.is_some() {
        return Ok(());
    }
    for button in &page.buttons {
        for state in ButtonState::ALL {
            if let Some(image) = state.image(button) {
                check_image(image)?;
            }
        }
    }
    Ok(())
}

/// An image and where its top left corner goes on the page.
struct Placed<'a> {
    x: u16,
    y: u16,
    image: Cow<'a, MenuImage>,
}

/// What a page draws: a DVD page's whole subpicture, and each button's
/// image in each state.
struct Looks<'a> {
    base: Option<Placed<'a>>,
    buttons: Vec<[Option<Placed<'a>>; 3]>,
}

/// The checked page's looks. A DVD page's are cut from its subpicture, and
/// their bytes counted on `budget` as they are made.
fn looks<'a>(page: &'a MenuPage, budget: &mut Budget) -> Result<Looks<'a>, RenderError> {
    let Some(subpicture) = &page.subpicture else {
        let buttons = page
            .buttons
            .iter()
            .map(|b| ButtonState::ALL.map(|state| state.image(b).map(|image| Placed { x: b.rect.x, y: b.rect.y, image: Cow::Borrowed(image) })))
            .collect();
        return Ok(Looks { base: None, buttons });
    };
    let refused = RenderError::Subpicture { page: page.id };
    let buf = subpicture.data.as_slice();
    let unit = control(buf, SubpictureTime::Menu).ok_or_else(|| refused.clone())?;
    let rect = unit.rect;
    if !check_side(rect.width) || !check_side(rect.height) {
        return Err(refused);
    }
    budget.charge(image_bytes(rect.width, rect.height))?;
    let unit = decode_pixels(buf, unit).ok_or_else(|| refused.clone())?;
    let normal = subpicture_palette(&subpicture.palette, &unit.colours).ok_or_else(|| refused.clone())?;
    let mut buttons = Vec::with_capacity(page.buttons.len());
    for button in &page.buttons {
        let Some(cut) = intersect(button.rect, rect) else {
            buttons.push([None, None, None]);
            continue;
        };
        let (dx, dy) = (usize::from(cut.x - rect.x), usize::from(cut.y - rect.y));
        let (w, h) = (usize::from(cut.width), usize::from(cut.height));
        let mut pixels = Vec::with_capacity(w * h);
        for row in 0..h {
            pixels.extend_from_slice(&unit.pixels[(dy + row) * usize::from(rect.width) + dx..][..w]);
        }
        let mut states = [None, None, None];
        for state in ButtonState::ALL {
            let palette = match (state, &button.highlight) {
                (ButtonState::Normal, _) => normal.clone(),
                (ButtonState::Selected, Some(highlight)) => subpicture_palette(&subpicture.palette, &highlight.selected).ok_or_else(|| refused.clone())?,
                (ButtonState::Activated, Some(highlight)) => subpicture_palette(&subpicture.palette, &highlight.activated).ok_or_else(|| refused.clone())?,
                (ButtonState::Selected | ButtonState::Activated, None) => continue,
            };
            budget.charge(image_bytes(cut.width, cut.height))?;
            let image = MenuImage { width: cut.width, height: cut.height, palette, pixels: pixels.clone() };
            states[state.at()] = Some(Placed { x: cut.x, y: cut.y, image: Cow::Owned(image) });
        }
        buttons.push(states);
    }
    let base = MenuImage { width: rect.width, height: rect.height, palette: normal, pixels: unit.pixels };
    Ok(Looks { base: Some(Placed { x: rect.x, y: rect.y, image: Cow::Owned(base) }), buttons })
}

/// The part of `a` inside `b`, `None` when they do not overlap.
fn intersect(a: MenuRect, b: MenuRect) -> Option<MenuRect> {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let right = (u32::from(a.x) + u32::from(a.width)).min(u32::from(b.x) + u32::from(b.width));
    let bottom = (u32::from(a.y) + u32::from(a.height)).min(u32::from(b.y) + u32::from(b.height));
    (right > u32::from(x) && bottom > u32::from(y)).then(|| MenuRect { x, y, width: (right - u32::from(x)) as u16, height: (bottom - u32::from(y)) as u16 })
}

fn draw_image(image: &MenuImage, matrix: ColourMatrix) -> Result<Picture, RenderError> {
    let palette = palette_rgba(&image.palette, matrix)?;
    let mut rgba = Vec::with_capacity(4 * image.pixels.len());
    for &index in &image.pixels {
        rgba.extend_from_slice(&palette[usize::from(index)]);
    }
    Ok(Picture { width: image.width, height: image.height, rgba })
}

/// The checked page drawn over a transparent page in `state`: a DVD
/// page's subpicture, then each button's image, each clipped to the page.
fn compose(page: &MenuPage, looks: &Looks<'_>, state: ButtonState) -> Result<Picture, RenderError> {
    let matrix = ColourMatrix::for_page(page);
    let (page_w, page_h) = (usize::from(page.width), usize::from(page.height));
    let mut rgba = vec![0u8; 4 * page_w * page_h];
    for placed in looks.base.iter().chain(looks.buttons.iter().filter_map(|states| states[state.at()].as_ref())) {
        let palette = palette_rgba(&placed.image.palette, matrix)?;
        let image = &placed.image;
        let (x, y) = (usize::from(placed.x), usize::from(placed.y));
        if x >= page_w || y >= page_h {
            continue;
        }
        let w = usize::from(image.width).min(page_w - x);
        let h = usize::from(image.height).min(page_h - y);
        for row in 0..h {
            let src = &image.pixels[row * usize::from(image.width)..][..w];
            let dst = &mut rgba[4 * ((y + row) * page_w + x)..][..4 * w];
            for (px, &index) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src) {
                *px = palette[usize::from(index)];
            }
        }
    }
    Ok(Picture { width: page.width, height: page.height, rgba })
}

#[cfg(test)]
mod tests {
    use super::codes;
    use std::collections::HashSet;

    #[test]
    fn codes_are_distinct_and_area_prefixed() {
        let set: HashSet<_> = codes::ALL.iter().collect();
        assert_eq!(set.len(), codes::ALL.len());
        for code in codes::ALL {
            assert!(code.starts_with("MENU_") && code.bytes().all(|b| b.is_ascii_uppercase() || b == b'_'), "{code}");
        }
    }
}
