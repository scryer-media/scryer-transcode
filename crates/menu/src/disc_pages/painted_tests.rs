use WordsPlace as Place;

use super::*;

const SIZE: (u16, u16) = (720, 480);

fn rect(x: u16, y: u16, width: u16, height: u16) -> MenuRect {
    MenuRect { x, y, width, height }
}

fn edges(rect: MenuRect) -> Edges {
    Edges { left: rect.x.into(), top: rect.y.into(), right: (rect.x + rect.width).into(), bottom: (rect.y + rect.height).into() }
}

/// The area at `place` of the button `index`.
fn at(rects: &[MenuRect], index: usize, place: Place) -> Option<MenuRect> {
    areas(SIZE, rects, index).into_iter().find(|(found, _)| *found == place).map(|(_, rect)| rect)
}

/// Rows of a list with two buttons to the right of each row's words.
fn list_of_pairs() -> Vec<MenuRect> {
    [100, 140, 180, 260].into_iter().flat_map(|y| [rect(440, y, 100, 32), rect(550, y, 100, 32)]).collect()
}

#[test]
fn a_picture_with_nothing_or_one_plain_box_on_it_shows_no_words() {
    let picture = |cells: &str| -> Vec<u8> {
        cells
            .bytes()
            .flat_map(|cell| match cell {
                b'#' => [9, 9, 9, 128],
                b'o' => [200, 9, 9, 255],
                b'-' => [7, 7, 7, 8],
                _ => [0; 4],
            })
            .collect()
    };
    for (cells, none) in [
        ("............", true),
        ("############", true),
        (".##..##.....", true),
        ("-##--##-----", true),
        (".##..#......", false),
        ("#.#.#.#.#.#.", false),
        (".#o..#o.....", false),
    ] {
        assert_eq!(shows_no_words(4, &picture(cells)), none, "{cells}");
    }
    assert!(shows_no_words(0, &[]));
}

#[test]
fn both_buttons_of_a_row_are_given_the_words_they_stand_beside() {
    let rects = list_of_pairs();
    let first = Some(rect(0, 100, 440, 32));
    assert_eq!(at(&rects, 0, Place::Left), first);
    assert_eq!(at(&rects, 1, Place::Left), first, "past its neighbour, which no words fit before");
    assert_eq!(at(&rects, 0, Place::Right), None, "70 pixels are no line");
    // The rows are tight, but for the space over the last one.
    assert_eq!(at(&rects, 2, Place::LeftAndAbove), None);
    assert_eq!(at(&rects, 6, Place::LeftAndAbove), Some(rect(0, 228, 440, 64)));
    assert_eq!(at(&rects, 7, Place::LeftAndAbove), Some(rect(0, 228, 440, 64)));
}

#[test]
fn a_marker_before_its_words_is_given_the_rest_of_the_row() {
    let rects = [rect(60, 100, 30, 30), rect(60, 150, 30, 30)];
    assert_eq!(at(&rects, 1, Place::Right), Some(rect(90, 150, 630, 30)));
    // In two columns, the row ends at the next column's marker.
    let columns = [rect(20, 100, 30, 30), rect(380, 100, 30, 30)];
    assert_eq!(at(&columns, 0, Place::Right), Some(rect(50, 100, 330, 30)));
    assert_eq!(at(&columns, 1, Place::Right), Some(rect(410, 100, 310, 30)));
}

#[test]
fn a_picture_with_a_caption_is_given_the_bands_over_and_under_it() {
    // Three stills side by side, two rows of them.
    let rects: Vec<_> = [60, 270].into_iter().flat_map(|y| [20, 260, 500].map(|x| rect(x, y, 200, 120))).collect();
    assert_eq!(at(&rects, 1, Place::Below), Some(rect(260, 180, 200, 90)));
    assert_eq!(at(&rects, 4, Place::Above), Some(rect(260, 180, 200, 90)));
    assert_eq!(at(&rects, 4, Place::Below), Some(rect(260, 390, 200, 90)));
    assert_eq!(at(&rects, 1, Place::Left), None);
    // The areas of one button never reach into another.
    for index in 0..rects.len() {
        for (place, area) in areas(SIZE, &rects, index) {
            for (other, rect) in rects.iter().enumerate() {
                assert!(other == index || !edges(area).meets(edges(*rect)), "{place:?} of {index} reaches {other}");
            }
        }
    }
}

#[test]
fn what_is_read_in_artwork_is_no_text() {
    for text in ["The Long Way", "EPISODE 3", "Up in the Air", "Kapitel 12: Der Anfang", "Play | All", "第一話", "Глава первая", "4", "12 / 24", "Don't Look"]
    {
        assert!(is_text(text), "{text}");
    }
    for noise in [
        "",
        "— .",
        "— ad . ee pu . <a ~ . * : . ¥ X = . ee >",
        "im a ee te eh eee te pr - “Yao ~ oe",
        "pee:",
        "ec j (a ‘e,é.",
        "BK PHN be At ap Aa ee ‘",
        "as = at. > —“ Sa",
        ":. aay Sacer | So Scat Bek ; ay",
        "—— le i ee sk",
        "Hitt, 0 ee On i eR, ete e >.",
        "3H ity Yi RMR ES 2 ADIN yak Mi ae f aA t ies Ae ¥",
        "aS ey 5 ee ay he re",
        "Fis 8 NE i 4 Near My aoe age at ES ee eee >",
    ] {
        assert!(!is_text(noise), "{noise}");
    }
}

#[test]
fn every_area_lies_on_the_page_whatever_the_buttons_are() {
    let odd = [
        rect(0, 0, 0, 0),
        rect(719, 479, 50, 50),
        rect(0, 0, u16::MAX, u16::MAX),
        rect(u16::MAX, u16::MAX, 1, 1),
        rect(100, 100, 40, 1),
        rect(100, 100, 40, 1),
        rect(700, 100, 40, 200),
    ];
    for index in 0..=odd.len() {
        for (place, area) in areas(SIZE, &odd, index) {
            assert!(area.width > 0 && area.height > 0, "{place:?} of {index}");
            assert!(area.x + area.width <= SIZE.0 && area.y + area.height <= SIZE.1);
        }
    }
    assert!(areas(SIZE, &odd, 0).is_empty());
    assert!(areas((0, 0), &odd, 1).is_empty());
}
