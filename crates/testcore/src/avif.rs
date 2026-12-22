//! An AVIF still picture reader, so tests can check the files a stills pass
//! writes without an outside tool: the primary item's properties and coded
//! bytes, and the AV1 sequence header in them.
//!
//! [`Avif::still`] reads a file the way a browser does before it decodes
//! one: the item's `av1C` must be there and repeat what the item's sequence
//! header says. ffmpeg's own demuxer does not look, so a file it decodes
//! proves less.

use anyhow::{Context, bail, ensure};

/// An AV1 sequence header OBU's type.
const OBU_SEQUENCE_HEADER: u8 = 1;
/// The most boxes read at one level: ffmpeg writes under ten.
const MAX_BOXES: usize = 64;

/// The `nclx` colour description of an item (`colr`), or of a sequence
/// header, as ITU-T H.273 numbers it; 2 is "unspecified".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Colour {
    pub primaries: u16,
    pub transfer: u16,
    pub matrix: u16,
    pub full_range: bool,
}

/// What an `av1C` box and a sequence header both state of the coded picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Coding {
    pub profile: u8,
    pub level: u8,
    pub tier: u8,
    pub high_bitdepth: bool,
    pub twelve_bit: bool,
    pub monochrome: bool,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub sample_position: u8,
}

/// 8-bit 4:2:0, the main profile.
pub fn is_yuv420p8(c: &Coding) -> bool {
    c.profile == 0 && !c.high_bitdepth && !c.twelve_bit && !c.monochrome && c.subsampling_x && c.subsampling_y
}

/// The sequence header of a still picture (`reduced_still_picture_header`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequenceHeader {
    pub coding: Coding,
    pub width: u32,
    pub height: u32,
    pub colour: Colour,
}

/// The primary item of an AVIF file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Avif {
    /// `ispe`.
    pub width: u32,
    pub height: u32,
    /// `pixi`: bits of each channel.
    pub channels: Vec<u8>,
    pub coding: Coding,
    pub colour: Colour,
    pub sequence: SequenceHeader,
}

impl Avif {
    /// Reads `data` and checks that its properties say what its sequence
    /// header does.
    pub fn still(data: &[u8]) -> anyhow::Result<Self> {
        let top = boxes(data)?;
        let ftyp = one(&top, b"ftyp")?;
        ensure!(ftyp.get(..4) == Some(b"avif"), "the major brand is not avif");
        let meta = boxes(full(one(&top, b"meta")?, 0)?)?;
        let primary = u16_at(full(one(&meta, b"pitm")?, 0)?, 0)?;
        let iprp = boxes(one(&meta, b"iprp")?)?;
        let properties = boxes(one(&iprp, b"ipco")?)?;
        // The properties `ipma` gives the primary item.
        let own = associated(full(one(&iprp, b"ipma")?, 0)?, primary)?
            .into_iter()
            .map(|i| i.checked_sub(1).and_then(|i| properties.get(i)).copied().with_context(|| format!("ipma names property {i}")))
            .collect::<anyhow::Result<Vec<_>>>()?;

        let ispe = full(one(&own, b"ispe")?, 0)?;
        let pixi = full(one(&own, b"pixi")?, 0)?;
        let count = usize::from(*pixi.first().context("an empty pixi")?);
        let channels = pixi.get(1..).filter(|c| c.len() == count).context("pixi's channel count")?.to_vec();
        let coding = av1c(one(&own, b"av1C")?)?;
        let colr = one(&own, b"colr")?;
        ensure!(colr.len() == 11 && colr.starts_with(b"nclx"), "colr is not an nclx description");
        let colour = Colour { primaries: u16_at(colr, 4)?, transfer: u16_at(colr, 6)?, matrix: u16_at(colr, 8)?, full_range: colr[10] & 0x80 != 0 };
        let item = item(data, full(one(&meta, b"iloc")?, 0)?, primary)?;
        let me = Self { width: u32_at(ispe, 0)?, height: u32_at(ispe, 4)?, channels, coding, colour, sequence: sequence_header(item)? };

        ensure!(me.coding == me.sequence.coding, "av1C does not say what the sequence header does: {me:?}");
        ensure!((me.width, me.height) == (me.sequence.width, me.sequence.height), "ispe is not the coded size: {me:?}");
        ensure!(me.colour == me.sequence.colour, "colr does not say what the sequence header does: {me:?}");
        let depth = match (me.coding.high_bitdepth, me.coding.twelve_bit) {
            (false, _) => 8,
            (true, false) => 10,
            (true, true) => 12,
        };
        ensure!(me.channels == vec![depth; if me.coding.monochrome { 1 } else { 3 }], "pixi is not the coded depth: {me:?}");
        Ok(me)
    }
}

type Box<'a> = ([u8; 4], &'a [u8]);

/// The boxes `b` holds, end to end.
fn boxes(mut b: &[u8]) -> anyhow::Result<Vec<Box<'_>>> {
    let mut out = Vec::new();
    while !b.is_empty() {
        ensure!(out.len() < MAX_BOXES, "more than {MAX_BOXES} boxes");
        let size = u32_at(b, 0)? as usize;
        let kind = b.get(4..8).context("a box cut short")?.try_into()?;
        ensure!(size >= 8, "a box of {size} bytes");
        out.push((kind, b.get(8..size).with_context(|| format!("a box of {size} bytes in {}", b.len()))?));
        b = &b[size..];
    }
    Ok(out)
}

/// The one box of `kind` among `all`.
fn one<'a>(all: &[Box<'a>], kind: &[u8; 4]) -> anyhow::Result<&'a [u8]> {
    let mut found = all.iter().filter(|(k, _)| k == kind);
    let (Some((_, body)), None) = (found.next(), found.next()) else {
        bail!("not one {} box", kind.escape_ascii());
    };
    Ok(body)
}

/// A full box's body after its flags, when it is of `version`.
fn full(b: &[u8], version: u8) -> anyhow::Result<&[u8]> {
    ensure!(b.first() == Some(&version), "a full box not of version {version}");
    b.get(4..).context("a full box cut short")
}

fn u16_at(b: &[u8], at: usize) -> anyhow::Result<u16> {
    Ok(u16::from_be_bytes(b.get(at..at + 2).context("a number cut short")?.try_into()?))
}

fn u32_at(b: &[u8], at: usize) -> anyhow::Result<u32> {
    Ok(u32::from_be_bytes(b.get(at..at + 4).context("a number cut short")?.try_into()?))
}

/// The property numbers (from 1) `ipma` associates with `item`.
fn associated(b: &[u8], item: u16) -> anyhow::Result<Vec<usize>> {
    let mut at = 4;
    for _ in 0..u32_at(b, 0)? {
        let count = usize::from(*b.get(at + 2).context("ipma cut short")?);
        let list = b.get(at + 3..at + 3 + count).context("ipma cut short")?;
        if u16_at(b, at)? == item {
            // The top bit says the property is essential.
            return Ok(list.iter().map(|p| usize::from(p & 0x7F)).collect());
        }
        at += 3 + count;
    }
    bail!("ipma does not name item {item}")
}

/// The bytes of `item` in the file, as an `iloc` with 4-byte offsets and
/// lengths and no base offset places them, in one extent.
fn item<'a>(file: &'a [u8], iloc: &[u8], item: u16) -> anyhow::Result<&'a [u8]> {
    ensure!(iloc.first() == Some(&0x44) && iloc.get(1).is_some_and(|b| b >> 4 == 0), "an iloc of other sizes");
    // Per item: its number, data reference, extent count, offset, length.
    let items = iloc.get(4..).context("iloc cut short")?.chunks_exact(14);
    ensure!(items.remainder().is_empty() && items.len() == usize::from(u16_at(iloc, 2)?), "an iloc item not of one extent");
    for i in items {
        if u16_at(i, 0)? == item {
            ensure!(u16_at(i, 4)? == 1, "an item not of one extent");
            let (from, len) = (u32_at(i, 6)? as usize, u32_at(i, 10)? as usize);
            return file.get(from..from.saturating_add(len)).context("an item past the file's end");
        }
    }
    bail!("iloc does not place item {item}")
}

/// An `av1C` body (AV1 in ISOBMFF, 2.3.3).
fn av1c(b: &[u8]) -> anyhow::Result<Coding> {
    ensure!(b.len() >= 4, "an av1C of {} bytes, which needs at least 4", b.len());
    ensure!(b[0] == 0x81, "av1C's marker and version: {:#04x}", b[0]);
    let bit = |n: u8| b[2] >> n & 1 == 1;
    Ok(Coding {
        profile: b[1] >> 5,
        level: b[1] & 0x1F,
        tier: b[2] >> 7,
        high_bitdepth: bit(6),
        twelve_bit: bit(5),
        monochrome: bit(4),
        subsampling_x: bit(3),
        subsampling_y: bit(2),
        sample_position: b[2] & 3,
    })
}

struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn take(&mut self, n: u32) -> anyhow::Result<u32> {
        let mut v = 0;
        for _ in 0..n {
            let byte = self.data.get(self.at / 8).context("a sequence header cut short")?;
            v = v << 1 | u32::from(byte >> (7 - self.at % 8) & 1);
            self.at += 1;
        }
        Ok(v)
    }

    fn flag(&mut self) -> anyhow::Result<bool> {
        Ok(self.take(1)? == 1)
    }
}

/// The sequence header that opens an item's data (AV1 5.5): a still
/// picture's, in the reduced form, 4:2:0 in the main profile.
fn sequence_header(item: &[u8]) -> anyhow::Result<SequenceHeader> {
    let head = *item.first().context("an empty item")?;
    ensure!(head >> 3 & 0x0F == OBU_SEQUENCE_HEADER, "the item does not open with a sequence header");
    ensure!(head & 0x86 == 0x02, "an OBU header with an extension or no size");
    // A sequence header is far shorter than the 127 bytes one size byte says.
    let size = usize::from(*item.get(1).context("an OBU cut short")?);
    ensure!(size < 0x80, "a sequence header of 128 bytes or more");
    let mut b = Bits { data: item.get(2..2 + size).context("an OBU cut short")?, at: 0 };

    let profile = b.take(3)? as u8;
    ensure!(profile == 0, "profile {profile}");
    ensure!(b.flag()?, "not a still picture");
    ensure!(b.flag()?, "not a reduced still picture header");
    let level = b.take(5)? as u8;
    let (width_bits, height_bits) = (b.take(4)? + 1, b.take(4)? + 1);
    let (width, height) = (b.take(width_bits)? + 1, b.take(height_bits)? + 1);
    // Superblock size, filter intra, intra edge filter, superres, CDEF,
    // restoration.
    b.take(6)?;
    let high_bitdepth = b.flag()?;
    let monochrome = b.flag()?;
    let [primaries, transfer, matrix] = if b.flag()? { [b.take(8)?, b.take(8)?, b.take(8)?] } else { [2; 3] }.map(|v| v as u16);
    ensure!((primaries, transfer, matrix) != (1, 13, 0), "RGB in the main profile");
    let full_range = b.flag()?;
    let sample_position = if monochrome { 0 } else { b.take(2)? as u8 };
    Ok(SequenceHeader {
        coding: Coding { profile, level, tier: 0, high_bitdepth, twelve_bit: false, monochrome, subsampling_x: true, subsampling_y: true, sample_position },
        width,
        height,
        colour: Colour { primaries, transfer, matrix, full_range },
    })
}
