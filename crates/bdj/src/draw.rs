//! What disc code draws, kept as a list of items instead of pixels.
//!
//! A surface remembers each text, image and fill that is still visible on
//! it. An opaque draw removes what it covers, piece by piece, so the list
//! tells what a viewer sees without decoding a picture. The list grows with
//! what is on the surface and is bounded by `Limits::surface_items`; past
//! that the oldest item is dropped and counted. A text is kept up to
//! `Limits::drawn_text_units`.

use crate::record::Rect;
use crate::vm::value::Ref;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

impl Rect {
    pub(crate) fn new(x: i32, y: i32, width: i32, height: i32) -> Rect {
        Rect { x, y, width: width.max(0), height: height.max(0) }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.width <= 0 || self.height <= 0
    }

    pub(crate) fn right(&self) -> i32 {
        self.x.saturating_add(self.width)
    }

    pub(crate) fn bottom(&self) -> i32 {
        self.y.saturating_add(self.height)
    }

    pub(crate) fn between(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect::new(left, top, right.saturating_sub(left), bottom.saturating_sub(top))
    }

    pub(crate) fn meet(&self, other: &Rect) -> Rect {
        Rect::between(self.x.max(other.x), self.y.max(other.y), self.right().min(other.right()), self.bottom().min(other.bottom()))
    }

    /// What is left of it without an area: at most four pieces.
    fn without(&self, area: &Rect) -> impl Iterator<Item = Rect> + use<> {
        let hidden = self.meet(area);
        let pieces = if hidden.is_empty() {
            [*self, Rect::default(), Rect::default(), Rect::default()]
        } else {
            [
                Rect::between(self.x, self.y, self.right(), hidden.y),
                Rect::between(self.x, hidden.bottom(), self.right(), self.bottom()),
                Rect::between(self.x, hidden.y, hidden.x, hidden.bottom()),
                Rect::between(hidden.right(), hidden.y, self.right(), hidden.bottom()),
            ]
        };
        pieces.into_iter().filter(|piece| !piece.is_empty())
    }

    /// The number of pixels in it.
    fn pixels(&self) -> i64 {
        i64::from(self.width.max(0)) * i64::from(self.height.max(0))
    }

    pub(crate) fn moved(&self, x: i32, y: i32) -> Rect {
        Rect { x: self.x.saturating_add(x), y: self.y.saturating_add(y), ..*self }
    }

    /// This rectangle carried along when `from` is stretched onto `to`.
    fn mapped(&self, from: &Rect, to: &Rect) -> Rect {
        if from.width == to.width && from.height == to.height {
            return self.moved(to.x.saturating_sub(from.x), to.y.saturating_sub(from.y));
        }
        let along = |value: i32, from_at: i32, from_size: i32, to_at: i32, to_size: i32| {
            let scaled = (i64::from(value) - i64::from(from_at)) * i64::from(to_size) / i64::from(from_size.max(1)) + i64::from(to_at);
            scaled.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
        };
        let left = along(self.x, from.x, from.width, to.x, to.width);
        let top = along(self.y, from.y, from.height, to.y, to.height);
        let right = along(self.right(), from.x, from.width, to.x, to.width);
        let bottom = along(self.bottom(), from.y, from.height, to.y, to.height);
        Rect::between(left, top, right.max(left.saturating_add(1)), bottom.max(top.saturating_add(1)))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Drawn {
    Text {
        /// The text, or its start.
        text: Rc<str>,
        /// Tells apart texts with the same start; `None` when `text` is all.
        rest: Option<u64>,
        size: i32,
        color: Color,
    },
    Image {
        name: Rc<str>,
        source: Rect,
        alpha: u8,
        /// The bits of red, green and blue flipped in every pixel, 0 for none.
        xor: u32,
    },
    Fill {
        color: Color,
    },
}

/// The colour something was drawn with, and how much of it shows: the alpha
/// of the colour and that of the pen together.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Color {
    /// Red, green and blue from the third byte down.
    pub rgb: u32,
    pub alpha: u8,
}

/// The bits of red, green and blue.
const RGB: u32 = 0xff_ffff;

/// What is less opaque than this leaves no mark when it flips colours.
const HALF_OPAQUE: u8 = 128;

/// One alpha seen through another.
fn through(alpha: u8, other: u8) -> u8 {
    (u16::from(alpha) * u16::from(other) / 255) as u8
}

impl Drawn {
    pub fn alpha(&self) -> u8 {
        match self {
            Drawn::Text { color, .. } | Drawn::Fill { color } => color.alpha,
            Drawn::Image { alpha, .. } => *alpha,
        }
    }

    /// The same thing with bits of its colour flipped. The alpha stays.
    fn flipped(&self, bits: u32) -> Drawn {
        let mut flipped = self.clone();
        match &mut flipped {
            Drawn::Text { color, .. } | Drawn::Fill { color } => color.rgb ^= bits & RGB,
            Drawn::Image { xor, .. } => *xor ^= bits & RGB,
        }
        flipped
    }

    /// Whether both are the same text or part of an image, whatever bits
    /// were flipped or colour was used.
    fn is_shape_of(&self, other: &Drawn) -> bool {
        match (self, other) {
            (Drawn::Text { text, rest, size, .. }, Drawn::Text { text: other, rest: other_rest, size: other_size, .. }) => {
                (text, rest, size) == (other, other_rest, other_size)
            }
            (Drawn::Image { name, source, alpha, .. }, Drawn::Image { name: other, source: other_source, alpha: other_alpha, .. }) => {
                (name, source, alpha) == (other, other_source, other_alpha)
            }
            (Drawn::Text { .. } | Drawn::Image { .. } | Drawn::Fill { .. }, _) => false,
        }
    }

    /// The same thing drawn once more with an alpha of its own.
    pub fn faded(&self, by: u8) -> Drawn {
        let mut faded = self.clone();
        match &mut faded {
            Drawn::Text { color, .. } | Drawn::Fill { color } => color.alpha = through(color.alpha, by),
            Drawn::Image { alpha, .. } => *alpha = through(*alpha, by),
        }
        faded
    }
}

/// One drawn thing: where all of it was placed, and the part still seen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Item {
    pub drawn: Rc<Drawn>,
    pub place: Rect,
    pub seen: Rect,
    pub opaque: bool,
}

impl Item {
    /// Memory it holds; pieces of one thing count it each.
    pub fn bytes(&self) -> usize {
        let text = match &*self.drawn {
            Drawn::Text { text, .. } => text.len(),
            Drawn::Image { .. } | Drawn::Fill { .. } => 0,
        };
        size_of::<Item>() + size_of::<Drawn>() + text
    }

    /// Whether both are parts of one draw.
    pub fn is_part_of(&self, other: &Item) -> bool {
        self.place == other.place && self.opaque == other.opaque && (Rc::ptr_eq(&self.drawn, &other.drawn) || self.drawn == other.drawn)
    }

    /// A number for what is drawn and where its origin is. Two parts of an
    /// image side by side as in the file have the same, and so have two
    /// fills of one colour.
    fn identity(&self) -> u64 {
        let mut hasher = Mixing::default();
        self.opaque.hash(&mut hasher);
        let place = &self.place;
        match &*self.drawn {
            Drawn::Text { text, rest, size, color } => (0u8, text, rest, size, color, place.x, place.y).hash(&mut hasher),
            Drawn::Image { name, source, alpha, xor } if (source.width, source.height) == (place.width, place.height) => {
                (1u8, name, alpha, xor, place.x.saturating_sub(source.x), place.y.saturating_sub(source.y)).hash(&mut hasher)
            }
            Drawn::Image { name, source, alpha, xor } => (2u8, name, alpha, xor, source, place).hash(&mut hasher),
            Drawn::Fill { color } => (3u8, color).hash(&mut hasher),
        }
        hasher.finish()
    }
}

/// How a draw meets what is there already.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Blend {
    /// The drawn pixels replace the old ones, transparent ones included.
    Replace,
    Over,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Surface {
    items: Vec<Item>,
    /// Goes up with every change.
    changes: u64,
    /// Items missing since the surface was last empty.
    dropped: usize,
}

impl Surface {
    pub fn bytes(&self) -> usize {
        self.items.iter().map(Item::bytes).sum()
    }

    pub fn changes(&self) -> u64 {
        self.changes
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// How many items are missing because there were too many, here or on a
    /// surface drawn onto this one.
    pub fn dropped(&self) -> usize {
        self.dropped
    }

    /// Notes that something drawn from another surface lacks items.
    pub fn miss(&mut self, items: usize) {
        self.dropped = self.dropped.max(items);
    }

    /// Whether anything but plain fills is on the surface.
    pub fn is_blank(&self) -> bool {
        self.items.iter().all(|item| matches!(*item.drawn, Drawn::Fill { .. }))
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.dropped = 0;
        self.changes += 1;
    }

    /// Makes an area transparent. What lies around it is cut into pieces, of
    /// which the oldest past the limit are dropped.
    pub fn erase(&mut self, area: &Rect, limit: usize) {
        if area.is_empty() || !self.items.iter().any(|item| !item.seen.meet(area).is_empty()) {
            return;
        }
        let mut kept = Vec::with_capacity(self.items.len());
        for item in self.items.drain(..) {
            if item.seen.meet(area).is_empty() {
                kept.push(item);
                continue;
            }
            kept.extend(item.seen.without(area).map(|seen| Item { seen, ..item.clone() }));
        }
        self.items = kept;
        if self.items.is_empty() {
            self.dropped = 0;
        }
        self.trim(limit);
        self.changes += 1;
    }

    /// Adds an item. Its `seen` part is already clipped.
    pub fn draw(&mut self, item: Item, blend: Blend, limit: usize) {
        if item.seen.is_empty() {
            return;
        }
        if item.opaque || blend == Blend::Replace {
            self.erase(&item.seen, limit);
        } else {
            // Drawing the same thing twice shows it once.
            self.items.retain(|other| *other != item);
        }
        self.items.push(item);
        self.changes += 1;
        self.trim(limit);
    }

    /// Drops the oldest items past the limit.
    fn trim(&mut self, limit: usize) {
        let excess = self.items.len().saturating_sub(limit);
        self.items.drain(..excess);
        self.dropped = self.dropped.saturating_add(excess);
    }

    /// Draws items in Java's XOR mode: each pixel gets the bits in which the
    /// drawn colour differs from `against` flipped, so drawing the same
    /// thing twice changes nothing. Nothing is hidden, and nothing shows
    /// where the surface was transparent.
    ///
    /// What is below a fill is recoloured, which is exact for all that is
    /// opaque or lies on something transparent. A text or image is given the
    /// colours it has on the fill below its middle; over an image, which has
    /// no one colour, it is drawn as if that were black.
    pub fn flip(&mut self, items: &[Item], against: u32, limit: usize) {
        let mut before = 0usize;
        for parts in items.chunk_by(Item::is_part_of) {
            // On a surface drawn onto this one the thing below was flipped
            // already, and this only makes up the difference to it.
            let below = parts.first().and_then(|part| ground(items.iter().take(before), &part.seen));
            before += parts.len();
            self.flip_one(parts, below.unwrap_or(against), limit);
            self.changes += 1;
            self.trim(limit);
        }
    }

    /// Flips colours by the parts of one draw.
    fn flip_one(&mut self, parts: &[Item], against: u32, limit: usize) {
        let Some(first) = parts.first() else { return };
        if first.drawn.alpha() < HALF_OPAQUE {
            return;
        }
        match &*first.drawn {
            Drawn::Fill { color } => {
                let areas: Vec<Rect> = parts.iter().map(|part| part.seen).filter(|seen| !seen.is_empty()).collect();
                self.recolour(&areas, (color.rgb ^ against) & RGB, limit);
            }
            Drawn::Text { color, .. } => parts.iter().for_each(|part| self.flip_text(part, (color.rgb ^ against) & RGB)),
            Drawn::Image { .. } => parts.iter().for_each(|part| self.flip_image(part, against)),
        }
    }

    /// Flips the colours of what is in areas that do not overlap.
    fn recolour(&mut self, areas: &[Rect], bits: u32, limit: usize) {
        if bits == 0 {
            return;
        }
        let mut kept: Vec<Item> = Vec::with_capacity(self.items.len());
        for group in self.items.chunk_by(Item::is_part_of) {
            let mut inside = Vec::new();
            for item in group {
                let mut outside = vec![item.seen];
                // A full surface is not cut any further.
                if kept.len() + inside.len() < limit {
                    for area in areas {
                        let hit = item.seen.meet(area);
                        if !hit.is_empty() {
                            inside.push(hit);
                            outside = outside.iter().flat_map(|rest| rest.without(area)).collect();
                        }
                    }
                }
                kept.extend(outside.into_iter().map(|seen| Item { seen, ..item.clone() }));
            }
            if let Some(first) = group.first()
                && !inside.is_empty()
            {
                let drawn = Rc::new(first.drawn.flipped(bits));
                kept.extend(inside.into_iter().map(|seen| Item { drawn: drawn.clone(), seen, ..first.clone() }));
            }
        }
        // What was cut only to be flipped is whole again once it is flipped
        // back.
        self.items = Vec::with_capacity(kept.len());
        for group in kept.chunk_by(Item::is_part_of) {
            match whole(group) {
                Some(whole) => self.items.push(whole),
                None => self.items.extend_from_slice(group),
            }
        }
    }

    fn flip_text(&mut self, part: &Item, bits: u32) {
        let Some(ground) = ground(self.items.iter(), &part.seen) else { return };
        if bits == 0 || part.seen.is_empty() {
            return;
        }
        let mut is_there = false;
        self.items.retain_mut(|other| {
            if other.place != part.place || !other.drawn.is_shape_of(&part.drawn) || other.seen.meet(&part.seen) != other.seen {
                return true;
            }
            is_there = true;
            other.drawn = Rc::new(other.drawn.flipped(bits));
            !matches!(&*other.drawn, Drawn::Text { color, .. } if color.rgb == ground)
        });
        if let Drawn::Text { text, rest, size, .. } = &*part.drawn
            && !is_there
        {
            let color = Color { rgb: ground ^ bits, alpha: u8::MAX };
            let drawn = Rc::new(Drawn::Text { text: text.clone(), rest: *rest, size: *size, color });
            self.items.push(Item { drawn, opaque: false, ..part.clone() });
        }
    }

    fn flip_image(&mut self, part: &Item, against: u32) {
        let is_same = |other: &Item| other.place == part.place && other.drawn.is_shape_of(&part.drawn);
        let Some(ground) = ground(self.items.iter().filter(|other| !is_same(other)), &part.seen) else { return };
        let drawn = Rc::new(part.drawn.flipped(ground ^ against));
        let is_undone = |other: &Item| is_same(other) && other.drawn == drawn && !other.seen.meet(&part.seen).is_empty();
        if !self.items.iter().any(is_undone) {
            self.items.push(Item { drawn, opaque: false, ..part.clone() });
            return;
        }
        let mut kept = Vec::with_capacity(self.items.len());
        for item in self.items.drain(..) {
            if is_undone(&item) {
                kept.extend(item.seen.without(&part.seen).map(|seen| Item { seen, ..item.clone() }));
            } else {
                kept.push(item);
            }
        }
        self.items = kept;
    }

    /// The items of an area of another surface, stretched onto `to`.
    pub fn taken(&self, from: &Rect, to: &Rect, clip: &Rect) -> Vec<Item> {
        self.items
            .iter()
            .filter_map(|item| {
                let part = item.seen.meet(from);
                if part.is_empty() {
                    return None;
                }
                let seen = part.mapped(from, to).meet(clip);
                if seen.is_empty() { None } else { Some(Item { place: item.place.mapped(from, to), seen, ..item.clone() }) }
            })
            .collect()
    }

    /// A number that is the same for surfaces that look the same and, but
    /// for chance, another for one that differs in a single pixel.
    ///
    /// Each item counts with what it is times a measure of the area it is
    /// seen on, and each two that overlap with their order times that of the
    /// area they share. The measures of two areas side by side add up to that
    /// of both, so it does not matter into how many pieces an item was cut or
    /// in which order draws that do not touch were made.
    pub fn fingerprint(&self, width: i32, height: i32) -> u64 {
        const ACROSS: u64 = 1;
        const DOWN: u64 = 2;
        const ORDER: u64 = 3;
        let screen = Rect::new(0, 0, width, height);
        let (columns, rows) = (measures(screen.width, ACROSS), measures(screen.height, DOWN));
        let measure = |area: &Rect| span(&columns, area.x, area.right()).wrapping_mul(span(&rows, area.y, area.bottom()));
        // From the top of the screen down, each with its place in the order
        // they were drawn in.
        let mut things: Vec<(Rect, usize, u64)> =
            self.items.iter().enumerate().map(|(at, item)| (item.seen.meet(&screen), at, item.identity())).filter(|(seen, ..)| !seen.is_empty()).collect();
        things.sort_unstable_by_key(|(seen, at, _)| (seen.y, *at));
        let mut sum = 0u64;
        for (rank, (seen, at, identity)) in things.iter().enumerate() {
            sum = sum.wrapping_add(identity.wrapping_mul(measure(seen)));
            for (other, other_at, other_identity) in things.iter().skip(rank + 1).take_while(|(other, ..)| other.y < seen.bottom()) {
                let both = seen.meet(other);
                if !both.is_empty() {
                    let (below, above) = if at < other_at { (identity, other_identity) } else { (other_identity, identity) };
                    sum = sum.wrapping_add(mix(mix(ORDER, *below), *above).wrapping_mul(measure(&both)));
                }
            }
        }
        mix(0, sum)
    }
}

/// The colour of what lies on top at the middle of an area, texts left out.
fn ground<'a>(items: impl DoubleEndedIterator<Item = &'a Item>, area: &Rect) -> Option<u32> {
    let middle = Rect::new(area.x.saturating_add(area.width / 2), area.y.saturating_add(area.height / 2), 1, 1);
    items.rev().filter(|item| !item.seen.meet(&middle).is_empty()).find_map(|item| match &*item.drawn {
        Drawn::Fill { color } => Some(color.rgb),
        Drawn::Image { .. } => Some(0),
        Drawn::Text { .. } => None,
    })
}

/// The parts of one opaque draw as one item, when they make a rectangle.
fn whole(parts: &[Item]) -> Option<Item> {
    let (first, rest) = parts.split_first()?;
    if rest.is_empty() || !first.opaque {
        return None;
    }
    let mut around = first.seen;
    let mut pixels = first.seen.pixels();
    for part in rest {
        let seen = &part.seen;
        around = Rect::between(around.x.min(seen.x), around.y.min(seen.y), around.right().max(seen.right()), around.bottom().max(seen.bottom()));
        pixels = pixels.saturating_add(seen.pixels());
    }
    (around.pixels() == pixels).then(|| Item { seen: around, ..first.clone() })
}

/// The measure of the first pixels of a row or column, for each number of
/// them. Each pixel has one that no other number of pixels adds up to.
fn measures(size: i32, seed: u64) -> Vec<u64> {
    let mut sum = 0u64;
    let mut all = vec![sum];
    for at in 0..size.max(0) {
        sum = sum.wrapping_add(mix(mix(seed, at as u64), seed));
        all.push(sum);
    }
    all
}

fn span(measures: &[u64], from: i32, to: i32) -> u64 {
    let upto = |at: i32| usize::try_from(at).ok().and_then(|at| measures.get(at)).copied().unwrap_or(0);
    upto(to).wrapping_sub(upto(from))
}

fn mix(state: u64, value: u64) -> u64 {
    let mixed = (state.rotate_left(23) ^ value).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    mixed ^ (mixed >> 29)
}

/// Hashes the UTF-16 units of a text.
pub(crate) fn text_hash(units: &[u16]) -> u64 {
    units.iter().fold(units.len() as u64, |state, unit| mix(state, u64::from(*unit)))
}

/// Hashes the bytes of an item; without a seed, so runs agree.
#[derive(Default)]
struct Mixing(u64);

impl Hasher for Mixing {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = mix(self.0, u64::from(*byte));
        }
    }
}

/// How far an image is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PictureState {
    Ready,
    /// The file is missing or no image.
    Failed,
}

/// An image: a file of the disc, or a surface disc code draws on.
#[derive(Clone, Debug)]
pub(crate) struct Picture {
    pub state: PictureState,
    pub width: i32,
    pub height: i32,
    /// The file an image came from. Its content is one item.
    pub name: Option<Rc<str>>,
    pub items: Surface,
}

impl Picture {
    pub fn blank(width: i32, height: i32) -> Picture {
        Picture { state: PictureState::Ready, width: width.max(0), height: height.max(0), name: None, items: Surface::default() }
    }

    pub fn failed() -> Picture {
        Picture { state: PictureState::Failed, ..Picture::blank(-1, -1) }
    }

    /// An image file. Its pixels are never decoded.
    pub fn file(name: &str, data: &[u8]) -> Picture {
        let Some(header) = image_header(data) else { return Picture { name: Some(name.into()), ..Picture::failed() } };
        let name: Rc<str> = name.into();
        let all = Rect::new(0, 0, header.width, header.height);
        let mut items = Surface::default();
        items.items.push(Item {
            drawn: Rc::new(Drawn::Image { name: name.clone(), source: all, alpha: u8::MAX, xor: 0 }),
            place: all,
            seen: all,
            opaque: header.opaque,
        });
        Picture { state: PictureState::Ready, width: header.width, height: header.height, name: Some(name), items }
    }

    pub fn area(&self) -> Rect {
        Rect::new(0, 0, self.width, self.height)
    }
}

struct ImageHeader {
    width: i32,
    height: i32,
    opaque: bool,
}

fn number(data: &[u8], at: usize, bytes: usize) -> Option<u32> {
    data.get(at..at.checked_add(bytes)?).map(|bytes| bytes.iter().fold(0, |value, byte| value << 8 | u32::from(*byte)))
}

/// The size of a PNG, JPEG or GIF.
fn image_header(data: &[u8]) -> Option<ImageHeader> {
    const LARGEST: u32 = 1 << 20;
    let sized = |width: u32, height: u32, opaque: bool| {
        if width == 0 || height == 0 || width > LARGEST || height > LARGEST {
            None
        } else {
            Some(ImageHeader { width: width as i32, height: height as i32, opaque })
        }
    };
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        let kind = data.get(25).copied()?;
        // Grey and colour without alpha, unless a chunk names a
        // transparent colour before the pixels start.
        let mut transparent = false;
        let mut at = 8usize;
        while let (Some(length), Some(name)) = (number(data, at, 4), data.get(at + 4..at + 8)) {
            if name == b"tRNS" {
                transparent = true;
            }
            if name == b"IDAT" || transparent {
                break;
            }
            at = at.checked_add(12)?.checked_add(length as usize)?;
        }
        return sized(number(data, 16, 4)?, number(data, 20, 4)?, matches!(kind, 0 | 2 | 3) && !transparent);
    }
    if data.starts_with(&[0xff, 0xd8]) {
        let mut at = 2usize;
        loop {
            while data.get(at) == Some(&0xff) && data.get(at + 1) == Some(&0xff) {
                at += 1;
            }
            if data.get(at) != Some(&0xff) {
                return None;
            }
            let marker = data.get(at + 1).copied()?;
            if matches!(marker, 0xc0..=0xcf) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
                return sized(number(data, at + 7, 2)?, number(data, at + 5, 2)?, true);
            }
            let length = if matches!(marker, 0x01 | 0xd0..=0xd8) { 0 } else { number(data, at + 2, 2)?.max(2) as usize };
            at = at.checked_add(2)?.checked_add(length)?;
        }
    }
    if data.starts_with(b"GIF8") {
        let little = |at: usize| data.get(at..at + 2).map(|bytes| bytes.iter().rev().fold(0, |value, byte| value << 8 | u32::from(*byte)));
        return sized(little(6)?, little(8)?, false);
    }
    None
}

/// What a component's listeners listen for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ListenerKind {
    Key,
    Focus,
    Component,
    Container,
    Mouse,
    Window,
    Action,
}

#[derive(Clone, Debug)]
pub(crate) struct Component {
    pub bounds: Rect,
    pub visible: bool,
    pub enabled: bool,
    pub parent: Ref,
    pub children: Vec<Ref>,
    pub listeners: Vec<(ListenerKind, Ref)>,
    /// The kinds of event it asked for without a listener, as a mask.
    pub wanted_events: i64,
    pub font: Ref,
    pub foreground: Ref,
    pub background: Ref,
    pub cursor: Ref,
    pub name: Ref,
    /// The layout manager that places what it holds; null for none.
    pub layout: Ref,
    /// What the layout of what holds it was told about it.
    pub placing: Placing,
    /// Whether its layout ran since something it depends on changed.
    pub valid: bool,
    pub window: WindowState,
}

/// What a layout manager was told about a component.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Placing {
    /// Nothing.
    #[default]
    Unset,
    /// Its side in a `BorderLayout`.
    Side(Side),
    /// Its name in a `CardLayout`; null for a card that cannot be found by
    /// one.
    Card(Ref),
    /// A `GridBagLayout` and its own copy of the constraints. They may be
    /// set before the component is put into anything.
    Cell { layout: Ref, constraints: Ref },
}

/// The places of a `BorderLayout`, in the order it fills them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Side {
    North,
    South,
    East,
    West,
    Center,
}

/// What the listeners of a window or scene were told last.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct WindowState {
    /// Whether it was shown since it was made or disposed of. A scene is
    /// on the screen before that, but its listeners do not know.
    pub opened: bool,
    pub active: bool,
}

impl Component {
    pub fn new() -> Component {
        Component {
            bounds: Rect::default(),
            visible: true,
            enabled: true,
            parent: Ref::NULL,
            children: Vec::new(),
            listeners: Vec::new(),
            wanted_events: 0,
            font: Ref::NULL,
            foreground: Ref::NULL,
            background: Ref::NULL,
            cursor: Ref::NULL,
            name: Ref::NULL,
            layout: Ref::NULL,
            placing: Placing::Unset,
            valid: false,
            window: WindowState::default(),
        }
    }

    pub fn trace(&self, visit: &mut Vec<Ref>) {
        visit.extend([self.parent, self.font, self.foreground, self.background, self.cursor, self.name, self.layout]);
        match self.placing {
            Placing::Unset | Placing::Side(_) => {}
            Placing::Card(name) => visit.push(name),
            Placing::Cell { layout, constraints } => visit.extend([layout, constraints]),
        }
        visit.extend(&self.children);
        visit.extend(self.listeners.iter().map(|(_, listener)| *listener));
    }

    /// Adds a listener; one that is there already moves to the end.
    pub fn listen(&mut self, kind: ListenerKind, listener: Ref) {
        self.unlisten(kind, listener);
        self.listeners.push((kind, listener));
    }

    pub fn unlisten(&mut self, kind: ListenerKind, listener: Ref) {
        self.listeners.retain(|entry| *entry != (kind, listener));
    }

    pub fn listening(&self, kind: ListenerKind) -> Vec<Ref> {
        self.listeners.iter().filter(|(other, _)| *other == kind).map(|(_, listener)| *listener).collect()
    }
}

/// A `java.awt.Graphics`.
#[derive(Clone, Debug)]
pub(crate) struct Pen {
    /// The image or component drawn on.
    pub target: Ref,
    /// Where the pen's origin is on the target surface.
    pub x: i32,
    pub y: i32,
    /// On the target surface. The outer bounds cannot be left.
    pub bounds: Rect,
    pub clip: Option<Rect>,
    pub color: Ref,
    pub font: Ref,
    pub composite: Ref,
    pub background: Ref,
    /// The colour of XOR mode; `None` in paint mode.
    pub xor: Option<u32>,
    pub disposed: bool,
}

impl Pen {
    pub fn area(&self) -> Rect {
        match &self.clip {
            Some(clip) => clip.meet(&self.bounds),
            None => self.bounds,
        }
    }
}

/// How many pixels a text takes. The fonts of a disc are not read, so the
/// numbers are those of an average face.
pub(crate) fn text_width(units: usize, size: i32) -> i32 {
    (units as i64 * i64::from(size) / 2).min(i64::from(i32::MAX)) as i32
}

pub(crate) fn ascent(size: i32) -> i32 {
    size.saturating_mul(9) / 10
}

pub(crate) fn descent(size: i32) -> i32 {
    size.saturating_mul(3) / 10
}

pub(crate) fn line_height(size: i32) -> i32 {
    size.saturating_mul(6) / 5
}

#[cfg(test)]
mod tests {
    use super::{Blend, Color, Drawn, Item, Rect, Surface};
    use std::rc::Rc;

    fn image(source: Rect, place: Rect, alpha: u8) -> Item {
        Item { drawn: Rc::new(Drawn::Image { name: "x.png".into(), source, alpha, xor: 0 }), place, seen: place, opaque: false }
    }

    fn fill(rgb: u32, place: Rect) -> Item {
        Item { drawn: Rc::new(Drawn::Fill { color: Color { rgb, alpha: 128 } }), place, seen: place, opaque: false }
    }

    fn print_of(items: &[Item]) -> u64 {
        let mut surface = Surface::default();
        for item in items {
            surface.draw(item.clone(), Blend::Over, 100);
        }
        surface.fingerprint(1920, 1080)
    }

    #[test]
    fn a_fingerprint_does_not_depend_on_how_a_thing_was_cut() {
        let whole = Rect::new(10, 10, 100, 40);
        let (left, right) = (Rect::new(10, 10, 33, 40), Rect::new(43, 10, 67, 40));
        assert_eq!(print_of(&[image(whole, whole, 255)]), print_of(&[image(right, right, 255), image(left, left, 255)]));
        let over = fill(1, Rect::new(0, 0, 60, 60));
        assert_eq!(print_of(&[fill(2, whole), over.clone()]), print_of(&[fill(2, left), fill(2, right), over]));
    }

    #[test]
    fn a_fingerprint_tells_apart_what_looks_different() {
        let place = Rect::new(10, 10, 100, 40);
        let plain = print_of(&[image(place, place, 255)]);
        assert_ne!(plain, print_of(&[image(place, place, 128)]));
        // More of the file on the same place, with the same corner.
        assert_ne!(plain, print_of(&[image(Rect::new(10, 10, 200, 80), place, 255)]));
        let (one, other) = (fill(1, place), fill(2, Rect::new(50, 20, 100, 40)));
        assert_ne!(print_of(&[one.clone(), other.clone()]), print_of(&[other, one]));
        // A single pixel.
        assert_ne!(print_of(&[fill(1, Rect::new(101, 101, 1, 1))]), print_of(&[fill(1, Rect::new(102, 101, 1, 1))]));
        assert_ne!(print_of(&[fill(1, Rect::new(101, 101, 1, 1))]), print_of(&[]));
    }

    #[test]
    fn cutting_holes_makes_no_more_pieces_than_the_limit() {
        let mut surface = Surface::default();
        surface.draw(fill(1, Rect::new(0, 0, 1000, 1000)), Blend::Over, 50);
        for at in 0..100 {
            surface.erase(&Rect::new(at * 10 + 1, at * 10 + 1, 2, 2), 50);
            assert!(surface.len() <= 50, "{}", surface.len());
        }
        assert!(surface.dropped() > 0);
    }

    #[test]
    fn dropped_items_are_counted_until_the_surface_is_empty() {
        let mut surface = Surface::default();
        for at in 0..5 {
            surface.draw(fill(1, Rect::new(at * 10, 0, 5, 5)), Blend::Over, 3);
        }
        assert_eq!((surface.len(), surface.dropped()), (3, 2));
        surface.erase(&Rect::new(0, 0, 100, 100), 3);
        assert_eq!((surface.len(), surface.dropped()), (0, 0));
    }
}
