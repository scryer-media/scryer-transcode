//! The image files a Java menu draws from: PNG, JPEG and GIF, told by their
//! first bytes and never by their name. They come from a disc, so a file's
//! length and its picture's sides are checked before anything is decoded.

use std::collections::HashMap;
use std::io::Cursor;
use std::num::NonZeroU64;
use std::rc::Rc;

use scryer_transcode_bdj::{DiscTree, Limits, image_resource};
use zune_core::bytestream::ZCursor;
use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use crate::{IMAGE_SIDE_LIMIT, Picture};

/// The longest image file, and the most one in an archive may unpack to.
const MAX_IMAGE_FILE: u64 = 64 << 20;
/// The most bytes of decoded pictures kept for the next page.
const KEPT_BYTES: usize = 128 << 20;
/// The most names remembered, with or without a picture.
const KEPT_NAMES: usize = 1024;

/// Why an image a menu draws has no picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageFault {
    /// The disc has no such file: the program made the image up.
    Missing,
    /// The file, or the archive it is in, cannot be read.
    Unreadable,
    /// The file is longer than an image file may be.
    TooLong,
    /// The picture has no size, or a side past [`IMAGE_SIDE_LIMIT`].
    Size,
    /// It is none of the formats a disc's menu may use.
    Format,
    /// It is not what its format says, or is cut short.
    Malformed,
}

impl ImageFault {
    /// Every fault, in the order [`ImageFaults`] counts them.
    pub const ALL: [Self; 6] = [Self::Missing, Self::Unreadable, Self::TooLong, Self::Size, Self::Format, Self::Malformed];
}

/// How many images of a menu had no picture, by why.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImageFaults([u32; 6]);

impl ImageFaults {
    fn add(&mut self, fault: ImageFault) {
        for (count, known) in self.0.iter_mut().zip(ImageFault::ALL) {
            if known == fault {
                *count = count.saturating_add(1);
            }
        }
    }

    pub fn of(&self, fault: ImageFault) -> u32 {
        self.0.iter().zip(ImageFault::ALL).filter(|(_, known)| *known == fault).map(|(count, _)| *count).sum()
    }

    pub fn total(&self) -> u32 {
        self.0.iter().fold(0, |sum, count| sum.saturating_add(*count))
    }
}

struct Kept {
    picture: Option<Rc<Picture>>,
    /// When it was last asked for.
    used: u64,
}

/// The decoded images of one menu, the least recently used forgotten first.
///
/// The archive an image lies in is opened again for each image that is not
/// kept: the interpreter gives out one file at a time.
pub(super) struct Images<'d> {
    disc: &'d dyn DiscTree,
    limits: Limits,
    kept: HashMap<String, Kept>,
    bytes: usize,
    clock: u64,
    /// One for each time an image was looked for and had no picture.
    pub(super) faults: ImageFaults,
}

impl<'d> Images<'d> {
    pub(super) fn of(disc: &'d dyn DiscTree) -> Self {
        let whole = Limits::default();
        let limits = Limits { jar_entry_bytes: whole.jar_entry_bytes.min(MAX_IMAGE_FILE), ..whole };
        Self { disc, limits, kept: HashMap::new(), bytes: 0, clock: 0, faults: ImageFaults::default() }
    }

    pub(super) fn get(&mut self, name: &str) -> Option<Rc<Picture>> {
        self.clock += 1;
        if let Some(kept) = self.kept.get_mut(name) {
            kept.used = self.clock;
            return kept.picture.clone();
        }
        let picture = match self.read(name) {
            Ok(picture) => Some(Rc::new(picture)),
            Err(fault) => {
                self.faults.add(fault);
                None
            }
        };
        let size = picture.as_ref().map_or(0, |picture| picture.rgba.len());
        while self.kept.len() >= KEPT_NAMES || (self.bytes.saturating_add(size) > KEPT_BYTES && !self.kept.is_empty()) {
            let Some(oldest) = self.kept.iter().min_by_key(|(_, kept)| kept.used).map(|(name, _)| name.clone()) else { break };
            let gone = self.kept.remove(&oldest).and_then(|kept| kept.picture).map_or(0, |picture| picture.rgba.len());
            self.bytes = self.bytes.saturating_sub(gone);
        }
        self.bytes = self.bytes.saturating_add(size);
        self.kept.insert(name.to_owned(), Kept { picture: picture.clone(), used: self.clock });
        picture
    }

    fn read(&self, name: &str) -> Result<Picture, ImageFault> {
        let bytes = image_resource(self.disc, &self.limits, name).map_err(|_| ImageFault::Unreadable)?.ok_or(ImageFault::Missing)?;
        decode(&bytes)
    }
}

/// The picture in an image file.
pub(super) fn decode(bytes: &[u8]) -> Result<Picture, ImageFault> {
    if bytes.len() as u64 > MAX_IMAGE_FILE {
        Err(ImageFault::TooLong)
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        png(bytes)
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        jpeg(bytes)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        gif(bytes)
    } else {
        Err(ImageFault::Format)
    }
}

fn side<T>(side: T) -> Result<u16, ImageFault>
where
    u16: TryFrom<T>,
{
    u16::try_from(side).ok().filter(|side| (1..=IMAGE_SIDE_LIMIT).contains(side)).ok_or(ImageFault::Size)
}

/// Whole pixels of zero, the bound on both sides already checked.
fn blank(width: u16, height: u16) -> Vec<u8> {
    vec![0; usize::from(width) * usize::from(height) * 4]
}

/// A pixel that shows nothing is all zero, as in any [`Picture`].
fn cleared(mut picture: Picture) -> Picture {
    for pixel in picture.rgba.as_chunks_mut::<4>().0 {
        if pixel[3] == 0 {
            *pixel = [0; 4];
        }
    }
    picture
}

fn png(bytes: &[u8]) -> Result<Picture, ImageFault> {
    let malformed = |_| ImageFault::Malformed;
    let mut decoder = png::Decoder::new_with_limits(Cursor::new(bytes), png::Limits { bytes: crate::MENU_BYTES });
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(malformed)?;
    let (width, height) = (side(reader.info().width)?, side(reader.info().height)?);
    let pixels = usize::from(width) * usize::from(height);
    let length = reader.output_buffer_size().filter(|length| *length <= pixels * 4).ok_or(ImageFault::Malformed)?;
    let mut data = vec![0; length];
    let frame = reader.next_frame(&mut data).map_err(malformed)?;
    if (frame.width, frame.height) != (u32::from(width), u32::from(height)) {
        return Err(ImageFault::Malformed);
    }
    let rgba: Vec<u8> = match frame.color_type {
        png::ColorType::Rgba => data,
        png::ColorType::Rgb => data.as_chunks::<3>().0.iter().flat_map(|[red, green, blue]| [*red, *green, *blue, u8::MAX]).collect(),
        png::ColorType::GrayscaleAlpha => data.as_chunks::<2>().0.iter().flat_map(|[grey, alpha]| [*grey, *grey, *grey, *alpha]).collect(),
        png::ColorType::Grayscale => data.iter().flat_map(|grey| [*grey, *grey, *grey, u8::MAX]).collect(),
        // Asked to be expanded.
        png::ColorType::Indexed => return Err(ImageFault::Malformed),
    };
    if rgba.len() != pixels * 4 {
        return Err(ImageFault::Malformed);
    }
    Ok(cleared(Picture { width, height, rgba }))
}

fn jpeg(bytes: &[u8]) -> Result<Picture, ImageFault> {
    let limit = usize::from(IMAGE_SIDE_LIMIT);
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGBA).set_max_width(limit).set_max_height(limit);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder.set_refuse_truncated(true);
    decoder.decode_headers().map_err(|_| ImageFault::Malformed)?;
    let (width, height) = decoder.dimensions().ok_or(ImageFault::Malformed)?;
    let (width, height) = (side(width)?, side(height)?);
    let mut rgba = blank(width, height);
    if decoder.output_buffer_size() != Some(rgba.len()) {
        return Err(ImageFault::Malformed);
    }
    decoder.decode_into(&mut rgba).map_err(|_| ImageFault::Malformed)?;
    Ok(Picture { width, height, rgba })
}

/// The first frame, where the file says it lies.
fn gif(bytes: &[u8]) -> Result<Picture, ImageFault> {
    let malformed = |_| ImageFault::Malformed;
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    // A frame's own size is checked by the decoder, before its buffer.
    let most = NonZeroU64::new(crate::MENU_BYTES as u64).ok_or(ImageFault::Size)?;
    options.set_memory_limit(gif::MemoryLimit::Bytes(most));
    let mut decoder = options.read_info(Cursor::new(bytes)).map_err(malformed)?;
    let (width, height) = (side(decoder.width())?, side(decoder.height())?);
    let frame = decoder.read_next_frame().map_err(malformed)?.ok_or(ImageFault::Malformed)?;
    let mut rgba = blank(width, height);
    let line = usize::from(frame.width) * 4;
    if line > 0 {
        let rows = rgba.chunks_exact_mut(usize::from(width) * 4).skip(usize::from(frame.top));
        for (row, drawn) in rows.zip(frame.buffer.chunks_exact(line)) {
            for (to, from) in row.as_chunks_mut::<4>().0.iter_mut().skip(usize::from(frame.left)).zip(drawn.as_chunks::<4>().0) {
                *to = *from;
            }
        }
    }
    Ok(cleared(Picture { width, height, rgba }))
}

#[cfg(test)]
#[path = "images_tests.rs"]
mod tests;
