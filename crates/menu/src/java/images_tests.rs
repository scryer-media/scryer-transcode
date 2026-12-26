use scryer_transcode_bdj::MemoryDisc;

use super::*;

fn png_of(width: u32, height: u32, color: png::ColorType, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(color);
    encoder.set_depth(png::BitDepth::Eight);
    if color == png::ColorType::Indexed {
        encoder.set_palette(vec![1, 2, 3, 4, 5, 6]);
        encoder.set_trns(vec![255, 0]);
    }
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(data).unwrap();
    writer.finish().unwrap();
    out
}

/// Eight by eight pixels of middle grey: one block whose every coefficient
/// is zero.
fn grey_jpeg() -> Vec<u8> {
    let mut file = vec![0xff, 0xd8, 0xff, 0xdb, 0, 67, 0];
    file.extend([1; 64]);
    file.extend([0xff, 0xc0, 0, 11, 8, 0, 8, 0, 8, 1, 1, 0x11, 0]);
    for table in [0x00, 0x10] {
        // One code of one bit, for zero.
        file.extend([0xff, 0xc4, 0, 20, table, 1]);
        file.extend([0; 16]);
    }
    file.extend([0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0, 0x3f, 0xff, 0xd9]);
    file
}

/// Two frames on a canvas of 3 by 2; the first is one pixel wide.
fn moving_gif() -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = gif::Encoder::new(&mut out, 3, 2, &[9, 8, 7, 1, 1, 1]).unwrap();
    for (left, colour) in [(1, 0), (0, 1)] {
        encoder.write_frame(&gif::Frame { left, width: 1, height: 2, buffer: vec![colour; 2].into(), ..gif::Frame::default() }).unwrap();
    }
    drop(encoder);
    out
}

#[test]
fn each_format_is_read_by_its_bytes() {
    let picture = |width, height, rgba: &[u8]| Ok(Picture { width, height, rgba: rgba.to_vec() });
    assert_eq!(decode(&png_of(2, 1, png::ColorType::Rgba, &[1, 2, 3, 4, 5, 6, 7, 0])), picture(2, 1, &[1, 2, 3, 4, 0, 0, 0, 0]));
    assert_eq!(decode(&png_of(1, 1, png::ColorType::Rgb, &[1, 2, 3])), picture(1, 1, &[1, 2, 3, 255]));
    assert_eq!(decode(&png_of(1, 1, png::ColorType::Grayscale, &[9])), picture(1, 1, &[9, 9, 9, 255]));
    assert_eq!(decode(&png_of(2, 1, png::ColorType::Indexed, &[0, 1])), picture(2, 1, &[1, 2, 3, 255, 0, 0, 0, 0]));
    assert_eq!(decode(&grey_jpeg()), picture(8, 8, &[128, 128, 128, 255].repeat(64)));
    let row = [[0; 4], [9, 8, 7, 255], [0; 4]].concat();
    assert_eq!(decode(&moving_gif()), picture(3, 2, &row.repeat(2)));
}

#[test]
fn a_file_that_is_not_a_whole_image_of_a_size_allowed_is_refused() {
    assert_eq!(decode(b"BM not a menu's"), Err(ImageFault::Format));
    assert_eq!(decode(&[]), Err(ImageFault::Format));
    let whole = [png_of(2, 1, png::ColorType::Rgba, &[7; 8]), grey_jpeg(), moving_gif()];
    for file in &whole {
        assert!(decode(&file[..file.len() / 2]).is_err());
    }
    // Sides the headers state: nothing of that size is allocated.
    let mut png = whole[0].clone();
    png[16..20].copy_from_slice(&5_000_u32.to_be_bytes());
    assert!(decode(&png).is_err());
    let mut jpeg = whole[1].clone();
    let frame = jpeg.windows(2).position(|two| two == [0xff, 0xc0]).unwrap();
    jpeg[frame + 5..frame + 9].fill(0xff);
    assert!(decode(&jpeg).is_err());
    let mut gif = whole[2].clone();
    gif[6..10].fill(0xff);
    assert_eq!(decode(&gif), Err(ImageFault::Size));
}

#[test]
fn an_image_without_a_picture_is_counted_once_and_the_oldest_is_forgotten() {
    let mut disc = MemoryDisc::new();
    disc.insert("menu/a.gif", png_of(1, 1, png::ColorType::Rgb, &[1, 2, 3]));
    disc.insert("menu/broken.png", b"\x89PNG\r\n\x1a\n".to_vec());
    let mut images = Images::of(&disc);
    for _ in 0..2 {
        assert_eq!(images.get("menu/a.gif").unwrap().rgba, [1, 2, 3, 255]);
        assert!(images.get("menu/broken.png").is_none() && images.get("menu/none.png").is_none());
    }
    let faults = images.faults;
    assert_eq!((faults.of(ImageFault::Malformed), faults.of(ImageFault::Missing), faults.total()), (1, 1, 2));
    for n in 0..KEPT_NAMES {
        images.get(&format!("menu/{n}"));
    }
    assert_eq!((images.kept.len(), images.bytes), (KEPT_NAMES, 0));
    assert!(images.get("menu/a.gif").is_some());
}
