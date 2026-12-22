//! Synthetic menus: pixels and alpha as authored, colour conversion per
//! matrix, composite placement, and refusals within bounds.

use scryer_transcode_menu::{
    ButtonState, ColourMatrix, DiscMenu, IMAGE_SIDE_LIMIT, MENU_BYTES, MenuButton, MenuColours, MenuHighlight, MenuImage, MenuPage, MenuRect, MenuSubpicture,
    MenuTarget, PALETTE_BYTES, Picture, RenderError, SubpictureTime, codes, decode_subpicture, decode_subpicture_at, describe_menu, palette_rgba,
    render_composite, render_image, render_page,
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
    MenuButton {
        id,
        rect: MenuRect { x, y, width, height },
        image: normal,
        selected_image: selected,
        activated_image: None,
        highlight: None,
        targets: Vec::new(),
        auto_action: false,
    }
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
    assert_eq!(Picture::from_png(&pic.to_png().unwrap()), Ok(pic.clone()));

    // Entry 255 is transparent even when the disc defines it opaque.
    let mut p = grey_palette();
    p[1020..].copy_from_slice(&[235, 128, 128, 255]);
    assert_eq!(palette_rgba(&p, ColourMatrix::Bt709).unwrap()[255], clear);
}

#[test]
fn a_png_that_is_not_a_menu_picture_is_refused() {
    let mut grey = Vec::new();
    let mut encoder = png::Encoder::new(&mut grey, 1, 1);
    encoder.set_color(png::ColorType::Grayscale);
    encoder.write_header().unwrap().write_image_data(&[0]).unwrap();
    let whole = Picture { width: 1, height: 2, rgba: vec![9; 8] }.to_png().unwrap();
    for data in [&grey[..], b"not a png", b"", &whole[..whole.len() / 2]] {
        assert_eq!(Picture::from_png(data), Err(RenderError::Png));
    }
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
    assert_eq!(rendered.composites.len(), 3);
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

#[test]
fn an_activated_image_is_drawn_in_the_activated_state() {
    let mut b = button(4, 0, 0, Some(image(1, 1, vec![1], grey_palette())), None);
    b.activated_image = Some(image(1, 1, vec![2], grey_palette()));
    let p = page(2, 1, vec![b]);
    let rendered = render_page(&p).unwrap();
    let states: Vec<_> = rendered.buttons.iter().map(|b| b.state).collect();
    assert_eq!(states, [ButtonState::Normal, ButtonState::Activated]);
    let activated = render_composite(&p, ButtonState::Activated).unwrap();
    assert_eq!(rgba_at(&activated.rgba, 2, 0, 0), [0, 0, 0, 128]);
    assert_eq!(rendered.composites[2].picture, activated);
}

/// 16 colours of Y, Cr and Cb: 1 white, 2 black, 3 grey, 5 BT.601 red.
fn dvd_palette() -> Vec<u8> {
    let mut p = vec![16, 128, 128].repeat(16);
    for (i, ycrcb) in [(1, [235, 128, 128]), (2, [16, 128, 128]), (3, [126, 128, 128]), (5, [81, 240, 90])] {
        p[3 * i..][..3].copy_from_slice(&ycrcb);
    }
    p
}

/// A unit drawing 4x2 at (2, 1): the top line 1, 1, 2, 2 and the bottom
/// line 3 to its end, pixel values 0 to 3 taking colours 0 to 3, value 0
/// transparent and the rest opaque. `area` replaces the display area's
/// six bytes, `extra` goes before the end command.
fn unit(area: [u8; 6], extra: &[u8]) -> Vec<u8> {
    // Two pixels of 1 (code 9), two of 2 (code 10); then 3 to the end of
    // the line (code 3, in four nibbles).
    let mut data = vec![0, 0, 0, 0, 0x9a, 0x00, 0x03];
    let at = data.len() as u16;
    data.extend([0, 0]);
    data.extend(at.to_be_bytes());
    data.extend([0x03, 0x32, 0x10, 0x04, 0xff, 0xf0, 0x05]);
    data.extend(area);
    data.extend([0x06, 0, 4, 0, 5]);
    data.extend(extra);
    data.push(0xff);
    let size = data.len() as u16;
    data[..2].copy_from_slice(&size.to_be_bytes());
    data[2..4].copy_from_slice(&at.to_be_bytes());
    data
}

const AREA: [u8; 6] = [0x00, 0x20, 0x05, 0x00, 0x10, 0x02];

fn colours(colours: [u8; 4], contrasts: [u8; 4]) -> MenuColours {
    MenuColours { colours, contrasts }
}

fn dvd_page(data: Vec<u8>, palette: Vec<u8>) -> MenuPage {
    let highlight = MenuHighlight { selected: colours([0, 5, 5, 5], [0, 15, 15, 15]), activated: colours([0, 2, 2, 2], [0, 8, 8, 8]) };
    let lit = MenuButton { highlight: Some(highlight), ..button(1, 2, 1, None, None) };
    let mut lit = lit;
    lit.rect = MenuRect { x: 2, y: 1, width: 2, height: 2 };
    let mut plain = button(2, 4, 1, None, None);
    plain.rect = MenuRect { x: 4, y: 1, width: 2, height: 2 };
    let mut outside = button(3, 0, 0, None, None);
    outside.rect = MenuRect { x: 0, y: 4, width: 2, height: 1 };
    MenuPage { id: 7, width: 720, height: 480, buttons: vec![lit, plain, outside], subpicture: Some(MenuSubpicture { data, palette }), ..Default::default() }
}

#[test]
fn a_dvd_subpicture_decodes_by_field_and_colours_by_its_control_sequence() {
    let p = dvd_page(unit(AREA, &[]), dvd_palette());
    let decoded = decode_subpicture(7, p.subpicture.as_ref().unwrap()).unwrap();
    assert_eq!(decoded.rect, MenuRect { x: 2, y: 1, width: 4, height: 2 });
    assert_eq!(decoded.pixels, [1, 1, 2, 2, 3, 3, 3, 3]);
    assert_eq!(decoded.colours, colours([0, 1, 2, 3], [0, 15, 15, 15]));

    let white = [255, 255, 255, 255];
    let black = [0, 0, 0, 255];
    let grey = [128, 128, 128, 255];
    let red = [254, 0, 0, 255];
    let dark = [0, 0, 0, 136];
    let clear = [0, 0, 0, 0];
    let at = |picture: &scryer_transcode_menu::Picture, x, y| rgba_at(&picture.rgba, 720, x, y);
    let normal = render_composite(&p, ButtonState::Normal).unwrap();
    let row = |picture, y| (1..7).map(|x| at(picture, x, y)).collect::<Vec<_>>();
    assert_eq!(row(&normal, 1), [clear, white, white, black, black, clear]);
    assert_eq!(row(&normal, 2), [clear, grey, grey, grey, grey, clear]);
    assert_eq!(at(&normal, 2, 0), clear);
    assert_eq!(at(&normal, 2, 3), clear);
    // The lit button takes its selected and activated colours; the other,
    // with no highlight, stays as the unit draws it.
    let selected = render_composite(&p, ButtonState::Selected).unwrap();
    assert_eq!(row(&selected, 1), [clear, red, red, black, black, clear]);
    assert_eq!(row(&selected, 2), [clear, red, red, grey, grey, clear]);
    let activated = render_composite(&p, ButtonState::Activated).unwrap();
    assert_eq!(row(&activated, 1), [clear, dark, dark, black, black, clear]);

    let rendered = render_page(&p).unwrap();
    let states: Vec<_> = rendered.buttons.iter().map(|b| (b.id, b.state, b.x, b.y, b.picture.width, b.picture.height)).collect();
    assert_eq!(
        states,
        [
            (1, ButtonState::Normal, 2, 1, 2, 2),
            (1, ButtonState::Selected, 2, 1, 2, 2),
            (1, ButtonState::Activated, 2, 1, 2, 2),
            (2, ButtonState::Normal, 4, 1, 2, 2)
        ]
    );
    assert_eq!(rendered.buttons[1].picture.rgba, [red; 4].concat());
    assert_eq!(rendered.composites[1].picture, selected);
    assert_eq!(rendered.layout.matrix, ColourMatrix::Bt601);
}

/// The pixels of [`unit`], then control sequences of `(date, commands)`
/// chained in order, the last naming itself; each gets its `0xff` end.
fn dated_unit(sequences: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let mut data = vec![0, 0, 0, 0, 0x9a, 0x00, 0x03];
    let first = data.len();
    let mut at = first;
    for (index, (date, commands)) in sequences.iter().enumerate() {
        let next = if index + 1 == sequences.len() { at } else { at + 4 + commands.len() + 1 };
        data.extend(date.to_be_bytes());
        data.extend((next as u16).to_be_bytes());
        data.extend(commands);
        data.push(0xff);
        at = next;
    }
    let size = data.len() as u16;
    data[..2].copy_from_slice(&size.to_be_bytes());
    data[2..4].copy_from_slice(&(first as u16).to_be_bytes());
    data
}

#[test]
fn a_dvd_subpicture_shows_its_sequences_up_to_the_time_and_a_menu_its_first_date() {
    let mut picture = vec![0x00, 0x03, 0x32, 0x10, 0x04, 0xff, 0xf0, 0x05];
    picture.extend(AREA);
    picture.extend([0x06, 0, 4, 0, 5]);
    let data = dated_unit(&[
        (0, picture),
        // Same date: applies as the menu appears.
        (0, vec![0x03, 0x45, 0x67]),
        // Later: a colour change, then the picture stops.
        (100, vec![0x03, 0x01, 0x23]),
        (200, vec![0x02]),
    ]);
    let subpicture = MenuSubpicture { data, palette: dvd_palette() };
    let at = |time| decode_subpicture_at(7, &subpicture, time).map(|d| d.colours.colours);
    assert_eq!(decode_subpicture(7, &subpicture).unwrap().colours.colours, [7, 6, 5, 4]);
    assert_eq!(at(SubpictureTime::Menu), Ok([7, 6, 5, 4]));
    assert_eq!(at(SubpictureTime::At(99)), Ok([7, 6, 5, 4]));
    assert_eq!(at(SubpictureTime::At(100)), Ok([3, 2, 1, 0]));
    assert_eq!(at(SubpictureTime::At(199)).unwrap(), [3, 2, 1, 0]);
    // Stopped by then: nothing is shown.
    assert_eq!(at(SubpictureTime::At(200)).unwrap_err().code(), codes::MENU_SUBPICTURE);
    // The area and offsets of a later sequence of the first date win, as
    // its later dates do for a time past them.
    let mut moved = vec![0x05];
    moved.extend([0x00, 0x30, 0x06, 0x00, 0x10, 0x02]);
    let data = dated_unit(&[(0, dated_picture()), (0, moved.clone()), (5, vec![0x05, 0x00, 0x40, 0x07, 0x00, 0x10, 0x02])]);
    let subpicture = MenuSubpicture { data, palette: dvd_palette() };
    assert_eq!(decode_subpicture(7, &subpicture).unwrap().rect, MenuRect { x: 3, y: 1, width: 4, height: 2 });
    assert_eq!(decode_subpicture_at(7, &subpicture, SubpictureTime::At(5)).unwrap().rect, MenuRect { x: 4, y: 1, width: 4, height: 2 });
}

fn dated_picture() -> Vec<u8> {
    let mut picture = vec![0x01, 0x03, 0x32, 0x10, 0x04, 0xff, 0xf0, 0x05];
    picture.extend(AREA);
    picture.extend([0x06, 0, 4, 0, 5]);
    picture
}

#[test]
fn malformed_dvd_subpictures_are_refused() {
    let refused = |p: &MenuPage| {
        let data = &p.subpicture.as_ref().unwrap().data;
        assert_eq!(render_page(p).err().map(|e| e.code()), Some(codes::MENU_SUBPICTURE), "{data:02x?}");
        assert_eq!(render_composite(p, ButtonState::Normal).unwrap_err().code(), codes::MENU_SUBPICTURE);
    };
    // Too short, and a zero size (4-byte offsets).
    refused(&dvd_page(vec![0, 9, 0, 4, 0, 0, 0, 4, 0xff], dvd_palette()));
    let mut zero = unit(AREA, &[]);
    zero[..2].fill(0);
    refused(&dvd_page(zero, dvd_palette()));
    // A palette not of 16 colours.
    refused(&dvd_page(unit(AREA, &[]), dvd_palette()[..45].to_vec()));
    // An empty area, and one a line long only.
    refused(&dvd_page(unit([0x00, 0x50, 0x02, 0, 0x10, 0x02], &[]), dvd_palette()));
    refused(&dvd_page(unit([0x00, 0x20, 0x05, 0, 0x10, 0x01], &[]), dvd_palette()));
    // Three wide: the runs of the top line pass its end.
    refused(&dvd_page(unit([0x00, 0x20, 0x04, 0, 0x10, 0x02], &[]), dvd_palette()));
    // 8-bit pixels.
    refused(&dvd_page(unit(AREA, &[0x83]), dvd_palette()));
    // Lines past the end of the unit.
    refused(&dvd_page(unit([0x00, 0x20, 0x05, 0, 0x10, 0x09], &[]), dvd_palette()));
    // A sequence without field offsets, that names itself next: no picture.
    let mut unplaced = unit(AREA, &[]);
    let at = unplaced.len() - 6;
    unplaced[at] = 0xff;
    refused(&dvd_page(unplaced, dvd_palette()));
    // The area is counted before its pixels are decoded: the largest one fits
    // the bound, but not with its page.
    let big = dvd_page(unit([0x00, 0x0f, 0xff, 0, 0x0f, 0xff], &[]), dvd_palette());
    let big = MenuPage { width: IMAGE_SIDE_LIMIT, height: IMAGE_SIDE_LIMIT, ..big };
    assert_eq!(render_page(&big).unwrap_err().code(), codes::MENU_BUDGET);
    // A unit off the page draws nothing.
    let far = MenuPage { width: 2, height: 1, ..dvd_page(unit(AREA, &[]), dvd_palette()) };
    assert!(render_composite(&far, ButtonState::Selected).unwrap().rgba.iter().all(|&b| b == 0));
}
