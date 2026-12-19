//! Pictures of a Blu-ray disc's HDMV menu, from what mediaprobe's
//! `read_disc_menu` reads: each button in each state as an RGBA picture and
//! a PNG with alpha, each page's buttons composed at page size over a
//! transparent background, and each page's hot zones.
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
//! The reader gives no activated state, so there is none here. It also lists
//! every button of a page, the alternatives of one button group included,
//! without saying which of them the disc enables; a composite draws them
//! all, in the disc's order.

use std::fmt;

pub use mediaprobe::{DiscMenu, MenuButton, MenuImage, MenuPage, MenuRect, MenuTarget};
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

    /// Every code.
    pub const ALL: [&str; 6] = [MENU_PAGE_SIZE, MENU_IMAGE_SIZE, MENU_IMAGE_PIXELS, MENU_PALETTE_SIZE, MENU_BUDGET, MENU_PNG];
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
}

impl ButtonState {
    /// Both states, normal first.
    pub const ALL: [ButtonState; 2] = [ButtonState::Normal, ButtonState::Selected];

    /// The button's image in this state, if it has one.
    pub fn image(self, button: &MenuButton) -> Option<&MenuImage> {
        match self {
            Self::Normal => button.image.as_ref(),
            Self::Selected => button.selected_image.as_ref(),
        }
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
    /// disc's order, normal then selected.
    pub buttons: Vec<RenderedButton>,
    /// The composite in each state, normal then selected.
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
/// drew under it.
pub fn render_composite(page: &MenuPage, state: ButtonState) -> Result<Picture, RenderError> {
    check_page(page)?;
    let mut budget = Budget::default();
    budget.charge(picture_bytes(page.width, page.height))?;
    compose(page, state, palettes(page, state)?)
}

/// Everything for one page: its layout, each button in each state it has an
/// image for, and the composite in both states, every picture with its PNG.
/// The whole page is checked and its bytes counted against [`MENU_BYTES`]
/// before any picture is drawn.
pub fn render_page(page: &MenuPage) -> Result<RenderedPage, RenderError> {
    check_page(page)?;
    let mut budget = Budget::default();
    for _ in ButtonState::ALL {
        budget.charge(picture_bytes(page.width, page.height))?;
    }
    for button in &page.buttons {
        for state in ButtonState::ALL {
            if let Some(image) = state.image(button) {
                budget.charge(picture_bytes(image.width, image.height))?;
            }
        }
    }
    let matrix = ColourMatrix::for_page(page);
    let mut buttons = Vec::new();
    for button in &page.buttons {
        for state in ButtonState::ALL {
            if let Some(image) = state.image(button) {
                let picture = draw_image(image, matrix)?;
                let png = picture.to_png()?;
                buttons.push(RenderedButton { id: button.id, state, x: button.rect.x, y: button.rect.y, picture, png });
            }
        }
    }
    let mut composites = Vec::with_capacity(ButtonState::ALL.len());
    for state in ButtonState::ALL {
        let picture = compose(page, state, palettes(page, state)?)?;
        let png = picture.to_png()?;
        composites.push(RenderedComposite { state, picture, png });
    }
    Ok(RenderedPage { layout: describe_page(page), buttons, composites })
}

/// Bytes counted for one picture: its RGBA pixels and its PNG.
fn picture_bytes(width: u16, height: u16) -> usize {
    2 * 4 * usize::from(width) * usize::from(height)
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
    for button in &page.buttons {
        for state in ButtonState::ALL {
            if let Some(image) = state.image(button) {
                check_image(image)?;
            }
        }
    }
    Ok(())
}

/// Each button's converted palette in `state`, `None` where it has no image.
fn palettes(page: &MenuPage, state: ButtonState) -> Result<Vec<Option<[[u8; 4]; 256]>>, RenderError> {
    let matrix = ColourMatrix::for_page(page);
    page.buttons.iter().map(|b| state.image(b).map(|i| palette_rgba(&i.palette, matrix)).transpose()).collect()
}

fn draw_image(image: &MenuImage, matrix: ColourMatrix) -> Result<Picture, RenderError> {
    let palette = palette_rgba(&image.palette, matrix)?;
    let mut rgba = Vec::with_capacity(4 * image.pixels.len());
    for &index in &image.pixels {
        rgba.extend_from_slice(&palette[usize::from(index)]);
    }
    Ok(Picture { width: image.width, height: image.height, rgba })
}

/// The checked page's buttons drawn over a transparent page, each clipped
/// to the page.
fn compose(page: &MenuPage, state: ButtonState, palettes: Vec<Option<[[u8; 4]; 256]>>) -> Result<Picture, RenderError> {
    let (page_w, page_h) = (usize::from(page.width), usize::from(page.height));
    let mut rgba = vec![0u8; 4 * page_w * page_h];
    for (button, palette) in page.buttons.iter().zip(palettes) {
        let (Some(image), Some(palette)) = (state.image(button), palette) else {
            continue;
        };
        let (x, y) = (usize::from(button.rect.x), usize::from(button.rect.y));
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
