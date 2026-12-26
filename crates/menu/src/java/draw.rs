//! A Java menu's screen drawn from what the walk saw on it: images and
//! filled areas over one another, in the order the program drew them. Text
//! the program wrote is not drawn: it travels as text.

use scryer_transcode_bdj::{Label, Labelled};

use super::images::Images;
use super::pages::Area;
use crate::Picture;

/// Drawing was told to end.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Late;

/// The part `shown` of a screen with `labels`, `None` when they show nothing
/// there. `late` is asked before each label, so at most one label's image is
/// decoded and drawn between two questions. The caller bounds `shown` by a
/// page's size.
pub(super) fn paint(labels: &[Labelled], shown: &Area, images: &mut Images<'_>, late: &dyn Fn() -> bool) -> Result<Option<Picture>, Late> {
    let (Ok(width), Ok(height)) = (u16::try_from(shown.width()), u16::try_from(shown.height())) else { return Ok(None) };
    if width == 0 || height == 0 {
        return Ok(None);
    }
    let mut canvas = Canvas { width: usize::from(width), shown: *shown, rgba: vec![0; usize::from(width) * usize::from(height) * 4] };
    for Labelled { label, place, seen } in labels {
        if late() {
            return Err(Late);
        }
        let Some(at) = Area::of(place) else { continue };
        let mut parts = seen.iter().filter_map(|part| Area::of(part)?.within(&at)?.within(shown)).peekable();
        if parts.peek().is_none() {
            continue;
        }
        match label {
            Label::Image { name, source, alpha, xor } => {
                let Some((image, source)) = images.get(name).zip(Area::of(source)) else { continue };
                parts.for_each(|part| canvas.image(&image, &source, &at, &part, *alpha, *xor));
            }
            Label::Fill { color, alpha } => {
                let [_, red, green, blue] = color.to_be_bytes();
                parts.for_each(|part| canvas.fill([red, green, blue, *alpha], &part));
            }
            Label::Text { .. } => {}
        }
    }
    let is_shown = canvas.rgba.as_chunks::<4>().0.iter().any(|pixel| pixel[3] != 0);
    Ok(is_shown.then_some(Picture { width, height, rgba: canvas.rgba }))
}

struct Canvas {
    width: usize,
    /// The part of the screen it is.
    shown: Area,
    rgba: Vec<u8>,
}

impl Canvas {
    /// Its rows and pixels in `part`, with their places on the screen.
    fn each_row(&mut self, part: &Area, mut row: impl FnMut(i64, &mut dyn Iterator<Item = (i64, &mut [u8; 4])>)) {
        let from = |start: i64, whole: i64| usize::try_from(start - whole).unwrap_or(usize::MAX);
        let (top, left) = (from(part.top, self.shown.top), from(part.left, self.shown.left));
        for (pixels, y) in self.rgba.chunks_exact_mut(self.width * 4).skip(top).zip(part.top..part.bottom) {
            row(y, &mut (part.left..part.right).zip(pixels.as_chunks_mut::<4>().0.iter_mut().skip(left)));
        }
    }

    fn fill(&mut self, over: [u8; 4], part: &Area) {
        self.each_row(part, |_, pixels| pixels.for_each(|(_, under)| blend(under, over)));
    }

    /// Draw the part `source` of `image`, stretched onto `at`, where `part`
    /// says it shows. Where the menu scales, the nearest pixel is taken, as
    /// a player does by default: the images are sheets of many pictures side
    /// by side, and a filter that mixes pixels would mix in the neighbours'.
    /// The bits of `xor` are flipped in the image's own colours.
    fn image(&mut self, image: &Picture, source: &Area, at: &Area, part: &Area, alpha: u8, xor: u32) {
        let [_, flip_red, flip_green, flip_blue] = xor.to_be_bytes();
        self.each_row(part, |y, pixels| {
            let row = usize::try_from(source.top + (y - at.top) * source.height() / at.height()).unwrap_or(usize::MAX);
            let Some(row) = image.rgba.chunks_exact(usize::from(image.width) * 4).nth(row) else { return };
            let row = row.as_chunks::<4>().0;
            pixels.for_each(|(x, under)| {
                let column = usize::try_from(source.left + (x - at.left) * source.width() / at.width()).unwrap_or(usize::MAX);
                if let Some([red, green, blue, own]) = row.get(column) {
                    // Both are at most 255, so the quotient is too.
                    let both = (u16::from(*own) * u16::from(alpha) + 127) / 255;
                    blend(under, [*red ^ flip_red, *green ^ flip_green, *blue ^ flip_blue, both as u8]);
                }
            });
        });
    }
}

/// `over` on top of `under`, both of straight alpha.
fn blend(under: &mut [u8; 4], over: [u8; 4]) {
    let [red, green, blue, alpha] = over;
    if alpha == 0 {
        return;
    }
    let (a, b) = (u32::from(alpha) * 255, u32::from(under[3]) * (255 - u32::from(alpha)));
    // Above zero, since `a` is; a mean of two bytes, so a byte.
    let whole = a + b;
    let mixed = |over: u8, under: u8| ((u32::from(over) * a + u32::from(under) * b + whole / 2) / whole) as u8;
    *under = [mixed(red, under[0]), mixed(green, under[1]), mixed(blue, under[2]), ((whole + 127) / 255) as u8];
}

#[cfg(test)]
#[path = "draw_tests.rs"]
mod tests;
