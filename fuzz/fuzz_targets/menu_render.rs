//! Menu pages from arbitrary bytes, drawn: refusals are values, never
//! panics, and what is drawn has the sizes it claims.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_menu::{ButtonState, MenuButton, MenuImage, MenuPage, MenuRect, describe_page, render_composite, render_page};

/// A page from raw bytes: sizes and positions from the first bytes, each
/// button's image from what follows, lengths left as they fall.
fn page_from(data: &[u8]) -> Option<MenuPage> {
    let (head, mut rest) = data.split_at_checked(6)?;
    let side = |i: usize| u16::from_be_bytes([head[i], head[i + 1]]) % 300;
    let mut page = MenuPage { width: side(0), height: side(2), ..Default::default() };
    for _ in 0..usize::from(head[4] % 8) {
        let (b, tail) = rest.split_at_checked(8)?;
        let (w, h) = (u16::from(b[4] % 40), u16::from(b[5] % 40));
        let palette_len = if b[6] & 1 == 0 { 1024 } else { usize::from(b[6]) };
        let pixels_len = (usize::from(w) * usize::from(h)).saturating_add(usize::from(b[7] % 3)).saturating_sub(1);
        let take = palette_len + pixels_len;
        let body = tail.get(..take.min(tail.len()))?;
        rest = &tail[body.len()..];
        let mut palette = body.get(..palette_len.min(body.len()))?.to_vec();
        palette.resize(palette_len, 0x80);
        let mut pixels = body[palette.len().min(body.len())..].to_vec();
        pixels.resize(pixels_len, 1);
        let image = MenuImage { width: w, height: h, palette, pixels };
        let rect = MenuRect { x: u16::from(b[0]) << 1, y: u16::from(b[1]) << 1, width: w, height: h };
        let selected = (b[2] & 1 == 1).then(|| image.clone());
        page.buttons.push(MenuButton { id: u16::from(b[3]), rect, image: Some(image), selected_image: selected, targets: Vec::new() });
    }
    Some(page)
}

fn draw(page: &MenuPage) {
    let _ = describe_page(page);
    if let Ok(r) = render_page(page) {
        for c in &r.composites {
            assert_eq!(c.picture.rgba.len(), 4 * usize::from(page.width) * usize::from(page.height));
            assert!(!c.png.is_empty());
        }
        for b in &r.buttons {
            assert_eq!(b.picture.rgba.len(), 4 * usize::from(b.picture.width) * usize::from(b.picture.height));
        }
    }
    for state in ButtonState::ALL {
        let _ = render_composite(page, state);
    }
}

fuzz_target!(|data: &[u8]| {
    if let Some(page) = page_from(data) {
        draw(&page);
    }
    if let Ok(page) = serde_json::from_slice::<MenuPage>(data) {
        draw(&page);
    }
});
