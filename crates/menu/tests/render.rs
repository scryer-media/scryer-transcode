//! Synthetic menus: pixels and alpha as authored, colour conversion per
//! matrix, composite placement, and refusals within bounds.

use scryer_transcode_menu::{
    ButtonState, ColourMatrix, DiscMenu, IMAGE_SIDE_LIMIT, MENU_BYTES, MenuButton, MenuImage, MenuPage, MenuRect, MenuTarget, PALETTE_BYTES, RenderError,
    codes, describe_menu, palette_rgba, render_composite, render_image, render_page,
};

/// A palette with `entries` as (index, Y, Cr, Cb, alpha); the rest zero.
fn palette(entries: &[(u8, u8, u8, u8, u8)]) -> Vec<u8> {
    let mut p = vec![0; PALETTE_BYTES];
    for &(i, y, cr, cb, a) in entries {
        p[4 * usize::from(i)..][..4].copy_from_slice(&[y, cr, cb, a]);
    }
    p
}

/// Limited-range white, opaque, at index 1; half-opaque black at index 2.
fn grey_palette() -> Vec<u8> {
    palette(&[(1, 235, 128, 128, 255), (2, 16, 128, 128, 128)])
}

fn image(width: u16, height: u16, pixels: Vec<u8>, palette: Vec<u8>) -> MenuImage {
    MenuImage { width, height, palette, pixels }
}

fn button(id: u16, x: u16, y: u16, normal: Option<MenuImage>, selected: Option<MenuImage>) -> MenuButton {
    let (width, height) = normal.as_ref().map_or((0, 0), |i| (i.width, i.height));
    MenuButton { id, rect: MenuRect { x, y, width, height }, image: normal, selected_image: selected, targets: Vec::new() }
}

fn page(width: u16, height: u16, buttons: Vec<MenuButton>) -> MenuPage {
    MenuPage { id: 3, width, height, buttons, ..Default::default() }
}

fn rgba_at(rgba: &[u8], width: u16, x: usize, y: usize) -> [u8; 4] {
    rgba[4 * (y * usize::from(width) + x)..][..4].try_into().unwrap()
}

fn decode_png(png: &[u8]) -> (u32, u32, Vec<u8>) {
    let mut reader = png::Decoder::new(std::io::Cursor::new(png)).read_info().unwrap();
    let mut buf = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut buf).unwrap();
    assert_eq!((info.color_type, info.bit_depth), (png::ColorType::Rgba, png::BitDepth::Eight));
    buf.truncate(info.buffer_size());
    (info.width, info.height, buf)
}

#[test]
fn a_buttons_pixels_and_alpha_come_out_as_authored() {
    // 3x2: white, half black, transparent (index 0); transparent (255),
    // white, half black.
    let normal = image(3, 2, vec![1, 2, 0, 255, 1, 2], grey_palette());
    let pic = render_image(&normal, ColourMatrix::Bt709).unwrap();
    let white = [255, 255, 255, 255];
    let half = [0, 0, 0, 128];
    let clear = [0, 0, 0, 0];
    assert_eq!(pic.rgba, [white, half, clear, clear, white, half].concat());

    let (w, h, decoded) = decode_png(&pic.to_png().unwrap());
    assert_eq!((w, h), (3, 2));
    assert_eq!(decoded, pic.rgba);

    // Entry 255 is transparent even when the disc defines it opaque.
    let mut p = grey_palette();
    p[1020..].copy_from_slice(&[235, 128, 128, 255]);
    assert_eq!(palette_rgba(&p, ColourMatrix::Bt709).unwrap()[255], clear);
}

#[test]
fn a_palette_colour_converts_by_the_pages_matrix() {
    // BT.709 limited-range red.
    let p = palette(&[(7, 63, 240, 102, 255)]);
    let hd = page(1920, 1080, vec![button(1, 0, 0, Some(image(1, 1, vec![7], p.clone())), None)]);
    let sd = page(720, 480, vec![button(1, 0, 0, Some(image(1, 1, vec![7], p)), None)]);
    assert_eq!(ColourMatrix::for_page(&hd), ColourMatrix::Bt709);
    assert_eq!(ColourMatrix::for_page(&sd), ColourMatrix::Bt601);
    assert_eq!(ColourMatrix::for_page(&page(720, 576, Vec::new())), ColourMatrix::Bt601);

    let red_hd = render_page(&hd).unwrap();
    assert_eq!(red_hd.buttons[0].picture.rgba, [255, 1, 0, 255]);
    // The same entry read as BT.601: R = 233.49, G = -26.1, B = 2.28.
    let red_sd = render_page(&sd).unwrap();
    assert_eq!(red_sd.buttons[0].picture.rgba, [233, 0, 2, 255]);
    // BT.601 limited-range red is red there, Y rounded to 81 from 81.48:
    // R = 254.4.
    let p601 = palette(&[(7, 81, 240, 90, 255)]);
    assert_eq!(palette_rgba(&p601, ColourMatrix::Bt601).unwrap()[7], [254, 0, 0, 255]);
}

#[test]
fn the_composite_places_each_button_at_its_rectangle() {
    let white = image(2, 2, vec![1; 4], grey_palette());
    let half = image(3, 1, vec![2; 3], grey_palette());
    let selected = image(2, 2, vec![2; 4], grey_palette());
    let mut first = button(10, 1, 1, Some(white), Some(selected));
    first.targets = vec![MenuTarget { number: Some(5), ..Default::default() }];
    // The second runs off the right edge and is clipped there.
    let second = button(11, 6, 3, Some(half), None);
    let p = page(8, 5, vec![first, second]);

    let normal = render_composite(&p, ButtonState::Normal).unwrap();
    assert_eq!((normal.width, normal.height, normal.rgba.len()), (8, 5, 8 * 5 * 4));
    for y in 0..5 {
        for x in 0..8 {
            let want = match (x, y) {
                (1..=2, 1..=2) => [255, 255, 255, 255],
                (6..=7, 3) => [0, 0, 0, 128],
                _ => [0, 0, 0, 0],
            };
            assert_eq!(rgba_at(&normal.rgba, 8, x, y), want, "({x}, {y})");
        }
    }

    let rendered = render_page(&p).unwrap();
    let states: Vec<_> = rendered.buttons.iter().map(|b| (b.id, b.state, b.x, b.y)).collect();
    assert_eq!(states, [(10, ButtonState::Normal, 1, 1), (10, ButtonState::Selected, 1, 1), (11, ButtonState::Normal, 6, 3)]);
    assert_eq!(rendered.composites[0].picture, normal);
    let sel = &rendered.composites[1];
    assert_eq!(sel.state, ButtonState::Selected);
    // The second button has no selected image, so draws nothing selected.
    assert_eq!(rgba_at(&sel.picture.rgba, 8, 1, 1), [0, 0, 0, 128]);
    assert_eq!(rgba_at(&sel.picture.rgba, 8, 6, 3), [0, 0, 0, 0]);
    let (w, h, decoded) = decode_png(&sel.png);
    assert_eq!((w, h, decoded), (8, 5, sel.picture.rgba.clone()));

    let layout = &rendered.layout;
    assert_eq!((layout.id, layout.width, layout.height, layout.matrix), (3, 8, 5, ColourMatrix::Bt601));
    assert_eq!(layout.buttons[0].rect, MenuRect { x: 1, y: 1, width: 2, height: 2 });
    assert_eq!(layout.buttons[0].targets[0].number, Some(5));
    let menu = DiscMenu { pages: vec![p.clone(), p], ..Default::default() };
    assert_eq!(describe_menu(&menu).len(), 2);
    let json = serde_json::to_value(layout).unwrap();
    assert_eq!(json["matrix"], "bt601");
    assert_eq!(json["buttons"][0]["targets"][0]["kind"], "playlist");
}

#[test]
fn oversized_and_malformed_input_is_refused() {
    let ok = || image(2, 2, vec![1; 4], grey_palette());
    let cases: Vec<(MenuPage, &str)> = vec![
        (page(0, 480, Vec::new()), codes::MENU_PAGE_SIZE),
        (page(IMAGE_SIDE_LIMIT + 1, 480, Vec::new()), codes::MENU_PAGE_SIZE),
        (page(64, 64, vec![button(1, 0, 0, Some(image(0, 2, Vec::new(), grey_palette())), None)]), codes::MENU_IMAGE_SIZE),
        (page(64, 64, vec![button(1, 0, 0, None, Some(image(IMAGE_SIDE_LIMIT + 1, 1, Vec::new(), grey_palette())))]), codes::MENU_IMAGE_SIZE),
        (page(64, 64, vec![button(1, 0, 0, Some(image(2, 2, vec![1; 3], grey_palette())), None)]), codes::MENU_IMAGE_PIXELS),
        (page(64, 64, vec![button(1, 0, 0, Some(image(2, 2, vec![1; 4], vec![0; 1023])), None)]), codes::MENU_PALETTE_SIZE),
    ];
    for (p, code) in cases {
        assert_eq!(render_page(&p).unwrap_err().code(), code);
        assert_eq!(render_composite(&p, ButtonState::Normal).unwrap_err().code(), code);
    }

    // A page at the side limit takes 2 x 4 x 4096 x 4096 bytes for one
    // composite and its PNG, past the menu bound on its own. The pixels are
    // only described, not allocated: the refusal comes first.
    let big = page(IMAGE_SIDE_LIMIT, IMAGE_SIDE_LIMIT, Vec::new());
    for refused in [render_page(&big).unwrap_err(), render_composite(&big, ButtonState::Normal).unwrap_err()] {
        match refused {
            RenderError::Budget { bytes } => assert!(bytes > MENU_BYTES),
            other => panic!("{other:?}"),
        }
    }
    // An HD page, both composites and their PNGs, fits.
    let hd = render_page(&page(1920, 1080, Vec::new())).unwrap();
    assert!(hd.composites.iter().all(|c| c.picture.rgba.len() == 4 * 1920 * 1080));
    // Buttons count too: a page that fits, with too many images.
    let crowded = page(1920, 1080, (0..600).map(|i| button(i, 0, 0, Some(image(256, 256, vec![1; 256 * 256], grey_palette())), None)).collect());
    assert_eq!(render_page(&crowded).unwrap_err().code(), codes::MENU_BUDGET);
    // A button placed past the page draws nothing and is not an error.
    let off = page(8, 8, vec![button(1, 200, 200, Some(ok()), None)]);
    assert!(render_composite(&off, ButtonState::Normal).unwrap().rgba.iter().all(|&b| b == 0));
}
