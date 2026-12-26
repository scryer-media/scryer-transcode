//! A menu's pictures as WebP files, for every kind of menu alike.

use webp_turbo::{EncodeOptions, Lossless, Lossy, encode_rgba8};

use crate::Picture;
use crate::disc_pages::PictureKind;

/// The quality of a page's lossy still, of 100. A menu's art is flat, with
/// small lettering on it: below about 85 blocks show around the letters, and
/// above 90 a file grows much faster than its picture gets better.
pub const STILL_QUALITY: f32 = 88.0;

/// `picture` as a WebP file without metadata: a still lossy at
/// [`STILL_QUALITY`], a button's picture lossless. `None` when the encoder
/// refuses it, as it does pixels that are not of the picture's size.
pub(crate) fn webp(kind: PictureKind, picture: &Picture) -> Option<Vec<u8>> {
    let options = match kind {
        // Coloured lettering keeps its edges with the slower chroma. What is
        // transparent stays exactly as it is.
        PictureKind::Still => EncodeOptions::new(Lossy::new(STILL_QUALITY).with_sharp_yuv(true).with_alpha_quality(100)),
        PictureKind::Button => EncodeOptions::new(Lossless::new()),
    };
    encode_rgba8(&picture.rgba, picture.width.into(), picture.height.into(), &options).ok()
}

#[cfg(test)]
mod tests {
    use scryer_transcode_link::menu_pages::{self, *};

    use super::*;

    /// `width` by `height` pixels in stripes, part of them seen through.
    fn picture(width: u16, height: u16) -> Picture {
        let pixel = |n: u32| [200, 30, (n % 7 * 30) as u8, [255, 100, 0][(n % 3) as usize]];
        let rgba = (0..u32::from(width) * u32::from(height)).flat_map(pixel).collect();
        Picture { width, height, rgba }
    }

    /// Both kinds pass the check a menu's frame makes of its pictures.
    #[test]
    fn a_still_and_a_buttons_picture_are_what_a_frame_takes() {
        let pictures = [(PictureKind::Still, picture(64, 48)), (PictureKind::Button, picture(20, 10))].map(|(kind, picture)| webp(kind, &picture).unwrap());
        let button = DrawnButton { normal: Some(1), ..Default::default() };
        let facts = MenuPagesFacts {
            kind: MenuPagesKind::Java,
            state: MenuPagesState::Complete,
            source: MenuPagesSource::FinishedRead,
            language: None,
            menu_hash: [0; 32],
            pages: vec![DrawnPage { width: 64, height: 48, still: Some(0), background: PageBackground::None, buttons: vec![button], ..Default::default() }],
        };
        let menu = menu_pages::decode(&menu_pages::encode(&facts, &pictures).unwrap()).unwrap();
        let forms: Vec<_> = menu.pictures.iter().map(|picture| (picture.width, picture.height, picture.coding)).collect();
        assert_eq!(forms, [(64, 48, PictureCoding::Lossy { alpha: true }), (20, 10, PictureCoding::Lossless)]);
    }

    #[test]
    fn pixels_of_another_size_are_refused() {
        for (width, height, bytes) in [(4, 4, 63), (4, 4, 65), (4, 4, 0), (0, 4, 0)] {
            for kind in [PictureKind::Still, PictureKind::Button] {
                assert_eq!(webp(kind, &Picture { width, height, rgba: vec![0; bytes] }), None, "{width}x{height} {bytes}");
            }
        }
    }
}
