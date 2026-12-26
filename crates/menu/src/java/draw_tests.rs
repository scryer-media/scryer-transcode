use scryer_transcode_bdj::{MemoryDisc, Rect};

use super::super::testing::{fill, image, rect, written};
use super::*;

fn area(rect: Rect) -> Area {
    Area::of(&rect).unwrap()
}

/// `shown` of `labels`, a pixel each.
fn drawn(disc: &MemoryDisc, labels: &[Labelled], shown: Rect) -> Option<Vec<[u8; 4]>> {
    let picture = paint(labels, &area(shown), &mut Images::of(disc), &|| false).unwrap()?;
    assert_eq!((i32::from(picture.width), i32::from(picture.height)), (shown.width, shown.height));
    Some(picture.rgba.as_chunks::<4>().0.to_vec())
}

const RED: [u8; 4] = [255, 0, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const NONE: [u8; 4] = [0; 4];

#[test]
fn later_things_cover_earlier_ones_and_only_what_is_seen_is_drawn() {
    let disc = MemoryDisc::new();
    let (red, blue) = (fill(0xff0000, rect(0, 0, 3, 1)), fill(0x0000ff, rect(1, 0, 3, 1)));
    let all = rect(0, 0, 5, 1);
    assert_eq!(drawn(&disc, &[red.clone(), blue.clone()], all), Some(vec![RED, BLUE, BLUE, BLUE, NONE]));
    assert_eq!(drawn(&disc, &[blue.clone(), red.clone()], all), Some(vec![RED, RED, RED, BLUE, NONE]));
    // Cut into two pieces, one reaching past where it lies.
    let pieces = Labelled { seen: vec![rect(0, 0, 1, 1), rect(2, 0, 9, 9)], ..red.clone() };
    assert_eq!(drawn(&disc, &[pieces], all), Some(vec![RED, NONE, RED, NONE, NONE]));
    // A part of the screen, away from its corner.
    assert_eq!(drawn(&disc, &[red, blue], rect(2, 0, 3, 1)), Some(vec![BLUE, BLUE, NONE]));
}

#[test]
fn what_shows_through_is_blended() {
    let disc = MemoryDisc::new();
    let mut half = fill(0x0000ff, rect(0, 0, 2, 1));
    let Label::Fill { alpha, .. } = &mut half.label else { unreachable!() };
    *alpha = 128;
    let pixels = drawn(&disc, &[fill(0xff0000, rect(0, 0, 1, 1)), half], rect(0, 0, 2, 1));
    assert_eq!(pixels, Some(vec![[127, 0, 128, 255], [0, 0, 255, 128]]));
}

#[test]
fn an_images_part_is_drawn_and_stretched_by_the_nearest_pixel() {
    let mut disc = MemoryDisc::new();
    let sheet = Picture { width: 4, height: 1, rgba: [[9, 9, 9, 255], [1, 0, 0, 255], [2, 0, 0, 128], [9, 9, 9, 255]].concat() };
    disc.insert("sheet.bin", sheet.to_png().unwrap());
    let middle = rect(1, 0, 2, 1);
    let one = [1, 0, 0, 255];
    let two = [2, 0, 0, 128];
    assert_eq!(drawn(&disc, &[image("sheet.bin", middle, rect(0, 0, 2, 1))], rect(0, 0, 2, 1)), Some(vec![one, two]));
    assert_eq!(drawn(&disc, &[image("sheet.bin", middle, rect(0, 0, 4, 2))], rect(0, 0, 4, 2)), Some([one, one, two, two].repeat(2)));
    // The image's alpha and the program's are one after the other.
    let mut faint = image("sheet.bin", middle, rect(0, 0, 2, 1));
    let Label::Image { alpha, .. } = &mut faint.label else { unreachable!() };
    *alpha = 128;
    assert_eq!(drawn(&disc, &[faint], rect(0, 0, 2, 1)), Some(vec![[1, 0, 0, 128], [2, 0, 0, 64]]));
    // Bits the program flipped are flipped before the image is blended.
    let mut flipped = image("sheet.bin", middle, rect(0, 0, 2, 1));
    let Label::Image { xor, .. } = &mut flipped.label else { unreachable!() };
    *xor = 0xff00f0;
    assert_eq!(drawn(&disc, &[flipped], rect(0, 0, 2, 1)), Some(vec![[254, 0, 240, 255], [253, 0, 240, 128]]));
    // A part past the image's end shows nothing there.
    assert_eq!(drawn(&disc, &[image("sheet.bin", rect(3, 0, 2, 1), rect(0, 0, 2, 1))], rect(0, 0, 2, 1)), Some(vec![[9, 9, 9, 255], NONE]));
}

#[test]
fn nothing_to_draw_is_no_picture() {
    let disc = MemoryDisc::new();
    let place = rect(0, 0, 2, 2);
    assert_eq!(drawn(&disc, &[written("Episode 1", place), image("missing.png", place, place)], place), None);
    assert_eq!(drawn(&disc, &[fill(1, rect(5, 5, 2, 2))], place), None);
    assert_eq!(paint(&[fill(1, place)], &area(place), &mut Images::of(&disc), &|| true), Err(Late));
}
