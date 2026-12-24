//! `java.awt.Graphics`, images and the toolkit that loads them.
//!
//! A component draws straight onto the screen at its place, an image onto
//! its own surface. Drawing one image onto another surface copies the items
//! seen in it, so a menu built off screen still reads as text and pictures
//! once it is shown.

use super::awt::{boxed_rect, font_size, metrics, rect_of};
use super::lang::bytes_of;
use super::net::{content, url_source, url_text};
use super::{NativeFn, Natives, no, nothing, null, yes};
use crate::draw::{Blend, Color, Component, Drawn, Item, Pen, Picture, PictureState, Surface, ascent, line_height, text_hash, text_width};
use crate::record::{DrawSurface, EventKind, Rect};
use crate::vm::Vm;
use crate::vm::flow::{Exc, Flow, Outcome, raise};
use crate::vm::heap::Payload;
use crate::vm::value::{Arguments, NULL, Ref, Value};
use std::rc::Rc;

const CLEAR: i32 = 1;
const SRC: i32 = 2;
const SRC_OVER: i32 = 3;

const OPAQUE: i32 = 0xff;

/// How deep components may be nested.
const DEEPEST: usize = 1000;

/// Where a component is on the screen.
pub(super) struct Position {
    pub x: i32,
    pub y: i32,
    /// The part of the screen it may draw on.
    pub area: Rect,
    /// Whether it and all that holds it are visible in a scene.
    pub shown: bool,
}

pub(super) fn position(vm: &Vm, r: Ref) -> Outcome<Position> {
    let own = vm.component(r)?.bounds;
    let (mut x, mut y) = (0i32, 0i32);
    // Every holder's bounds, moved along as the origin becomes known.
    let mut area = Rect::new(0, 0, own.width, own.height);
    let mut shown = true;
    let mut at = r;
    for _ in 0..DEEPEST {
        let component = vm.component(at)?;
        shown &= component.visible;
        let bounds = component.bounds;
        area = area.meet(&Rect::new(0, 0, bounds.width, bounds.height)).moved(bounds.x, bounds.y);
        x = x.saturating_add(bounds.x);
        y = y.saturating_add(bounds.y);
        if component.parent.is_null() {
            let on_screen = vm.is_instance(at, "org/havi/ui/HScene") || vm.is_instance(at, "org/bluray/ui/FrameAccurateAnimation");
            return Ok(Position { x, y, area, shown: shown && on_screen });
        }
        at = component.parent;
    }
    raise(Exc::IllegalState, "components nested too deeply")
}

fn new_pen(vm: &mut Vm, pen: Pen) -> Outcome<Ref> {
    vm.make_with("org/dvb/ui/DVBGraphics", Payload::Pen(Box::new(pen)))
}

/// A font or colour a component has or inherits.
pub(super) fn inherited(vm: &Vm, mut r: Ref, part: impl Fn(&Component) -> Ref) -> Outcome<Ref> {
    for _ in 0..DEEPEST {
        if r.is_null() {
            break;
        }
        let component = vm.component(r)?;
        if !part(component).is_null() {
            return Ok(part(component));
        }
        r = component.parent;
    }
    Ok(Ref::NULL)
}

impl Vm {
    /// A new `Graphics` that draws on a component.
    pub fn component_pen(&mut self, r: Ref) -> Outcome<Ref> {
        let Position { x, y, area, .. } = position(self, r)?;
        let font = inherited(self, r, |component| component.font)?;
        let color = inherited(self, r, |component| component.foreground)?;
        let background = inherited(self, r, |component| component.background)?;
        new_pen(self, Pen { target: r, x, y, bounds: area, clip: None, color, font, composite: Ref::NULL, background, disposed: false })
    }
}

fn picture(vm: &Vm, r: Ref) -> Outcome<&Picture> {
    match vm.payload(r)? {
        Payload::Picture(picture) => Ok(picture),
        _ => raise(Exc::IllegalArgument, "not an image"),
    }
}

fn picture_pen(vm: &mut Vm, r: Ref) -> Outcome {
    let image = picture(vm, r)?;
    if image.state == PictureState::Failed {
        return Ok(NULL);
    }
    let bounds = image.area();
    let null = Ref::NULL;
    new_pen(vm, Pen { target: r, x: 0, y: 0, bounds, clip: None, color: null, font: null, composite: null, background: null, disposed: false }).map(Value::Ref)
}

fn pen(vm: &Vm, r: Ref) -> Outcome<&Pen> {
    match vm.payload(r)? {
        Payload::Pen(pen) => Ok(pen),
        _ => raise(Exc::IllegalState, "no graphics"),
    }
}

fn pen_mut(vm: &mut Vm, r: Ref) -> Outcome<&mut Pen> {
    match vm.payload_mut(r)? {
        Payload::Pen(pen) => Ok(pen),
        _ => raise(Exc::IllegalState, "no graphics"),
    }
}

/// A draw in progress: what the pen says about where and how.
struct Stroke {
    target: Ref,
    x: i32,
    y: i32,
    clip: Rect,
    rule: i32,
    /// 0 to 255.
    alpha: i32,
    color: i32,
    on_screen: bool,
    font: Ref,
}

impl Stroke {
    /// `None` when nothing drawn now can be seen.
    fn of(vm: &Vm, r: Ref) -> Outcome<Option<Stroke>> {
        let pen = pen(vm, r)?;
        if pen.disposed {
            return Ok(None);
        }
        let on_screen = matches!(vm.payload(pen.target)?, Payload::Component(_));
        if on_screen && !position(vm, pen.target)?.shown {
            return Ok(None);
        }
        let (rule, alpha) =
            if pen.composite.is_null() { (SRC_OVER, 1.0) } else { (vm.field_int(pen.composite, "rule"), vm.field_float(pen.composite, "alpha")) };
        let color = if pen.color.is_null() { -1 } else { vm.field_int(pen.color, "value") };
        Ok(Some(Stroke {
            target: pen.target,
            x: pen.x,
            y: pen.y,
            clip: pen.area(),
            rule,
            alpha: ((alpha * 255.0) as i32).clamp(0, OPAQUE),
            color,
            on_screen,
            font: pen.font,
        }))
    }

    fn surface<'a>(&self, vm: &'a mut Vm) -> Outcome<&'a mut Surface> {
        if self.on_screen {
            return Ok(&mut vm.player.screen);
        }
        match vm.payload_mut(self.target)? {
            Payload::Picture(picture) => Ok(&mut picture.items),
            _ => raise(Exc::IllegalArgument, "not an image"),
        }
    }

    fn put(&self, vm: &mut Vm, items: Vec<Item>, blend: Blend) -> Outcome<()> {
        let limit = vm.limits.surface_items;
        if !self.on_screen {
            vm.grow(items.iter().map(Item::bytes).sum())?;
        }
        let there = self.surface(vm)?.len();
        vm.charge(there / 8 * items.len());
        let surface = self.surface(vm)?;
        for item in items {
            surface.draw(item, blend, limit);
        }
        Ok(())
    }

    fn erase(&self, vm: &mut Vm, area: &Rect) -> Outcome<()> {
        let area = area.meet(&self.clip);
        self.surface(vm)?.erase(&area);
        Ok(())
    }

    /// The pen's colour, with its alpha and that of the stroke together.
    fn shade(&self) -> Color {
        let color = self.color.cast_unsigned();
        Color { rgb: color & 0xff_ffff, alpha: ((color >> 24) * self.alpha.cast_unsigned() / 255) as u8 }
    }

    fn where_drawn(&self) -> DrawSurface {
        if self.on_screen { DrawSurface::Screen } else { DrawSurface::Image }
    }

    /// Fills an area given in the pen's coordinates.
    fn fill(&self, vm: &mut Vm, area: Rect, covers: bool) -> Outcome<()> {
        let place = area.moved(self.x, self.y);
        let seen = place.meet(&self.clip);
        if seen.is_empty() {
            return Ok(());
        }
        let color = self.shade();
        if self.rule == CLEAR || color.alpha == 0 {
            return if self.rule == SRC_OVER || !covers { Ok(()) } else { self.erase(vm, &place) };
        }
        let blend = if self.rule == SRC && covers { Blend::Replace } else { Blend::Over };
        let item = Item { drawn: Rc::new(Drawn::Fill { color }), place, seen, opaque: covers && color.alpha == u8::MAX };
        self.put(vm, vec![item], blend)
    }
}

fn area_of(a: &[Value], at: usize) -> Rect {
    Rect::new(a.int(at), a.int(at + 1), a.int(at + 2), a.int(at + 3))
}

fn fill(vm: &mut Vm, a: &[Value], area: Rect, covers: bool) -> Outcome {
    if let Some(stroke) = Stroke::of(vm, a.this())? {
        stroke.fill(vm, area, covers)?;
    }
    Ok(Value::Nothing)
}

fn outline(vm: &mut Vm, a: &[Value], area: Rect) -> Outcome {
    let Rect { x, y, width, height } = area;
    let long = width.saturating_add(1);
    for side in [
        Rect::new(x, y, long, 1),
        Rect::new(x, y.saturating_add(height), long, 1),
        Rect::new(x, y, 1, height),
        Rect::new(x.saturating_add(width), y, 1, height),
    ] {
        fill(vm, a, side, true)?;
    }
    Ok(Value::Nothing)
}

fn clear_rect(vm: &mut Vm, a: &[Value]) -> Outcome {
    let area = area_of(a, 1);
    if let Some(stroke) = Stroke::of(vm, a.this())? {
        stroke.erase(vm, &area.moved(stroke.x, stroke.y))?;
        let background = pen(vm, a.this())?.background;
        let color = if background.is_null() { 0 } else { vm.field_int(background, "value") };
        if color >> 24 & OPAQUE != 0 {
            Stroke { color, rule: SRC, alpha: OPAQUE, ..stroke }.fill(vm, area, true)?;
        }
    }
    Ok(Value::Nothing)
}

/// Where to end a text that may have `most` units, not within a character.
fn text_end(units: &[u16], most: usize) -> usize {
    if units.len() <= most {
        return units.len();
    }
    let is_split = most.checked_sub(1).and_then(|last| units.get(last)).is_some_and(|unit| (0xd800..0xdc00).contains(unit));
    if is_split { most - 1 } else { most }
}

fn draw_text(vm: &mut Vm, a: &[Value], units: &[u16], x: i32, y: i32) -> Outcome {
    let Some(stroke) = Stroke::of(vm, a.this())? else { return Ok(Value::Nothing) };
    let color = stroke.shade();
    if units.is_empty() || color.alpha == 0 || stroke.rule == CLEAR {
        return Ok(Value::Nothing);
    }
    let (start, rest) = units.split_at(text_end(units, vm.limits.drawn_text_units));
    vm.charge(rest.len());
    let text = String::from_utf16_lossy(start);
    let rest = if rest.is_empty() { None } else { Some(text_hash(rest)) };
    let size = font_size(vm, stroke.font);
    let (x, y) = (x.saturating_add(stroke.x), y.saturating_add(stroke.y));
    vm.record.event(vm.now, EventKind::TextDrawn { text: text.clone(), x, y, surface: stroke.where_drawn() });
    let place = Rect::new(x, y.saturating_sub(ascent(size)), text_width(units.len(), size), line_height(size));
    let item = Item { drawn: Rc::new(Drawn::Text { text: text.into(), rest, size, color }), place, seen: place.meet(&stroke.clip), opaque: false };
    stroke.put(vm, vec![item], Blend::Over)?;
    Ok(Value::Nothing)
}

/// The rectangle between two corners, whichever way round they are.
fn corners(a: &[Value], at: usize) -> Rect {
    let (left, right) = (a.int(at).min(a.int(at + 2)), a.int(at).max(a.int(at + 2)));
    let (top, bottom) = (a.int(at + 1).min(a.int(at + 3)), a.int(at + 1).max(a.int(at + 3)));
    Rect::new(left, top, right.saturating_sub(left), bottom.saturating_sub(top))
}

/// Cuts what lies outside the image off the source, and as much off the
/// destination.
fn fitted(from: Rect, to: Rect, image: &Rect) -> (Rect, Rect) {
    let inside = from.meet(image);
    if inside == from || inside.is_empty() {
        return (inside, to);
    }
    let part = |value: i32, size: i32, onto: i32| (i64::from(value) * i64::from(onto) / i64::from(size.max(1))) as i32;
    let left = to.x.saturating_add(part(inside.x - from.x, from.width, to.width));
    let top = to.y.saturating_add(part(inside.y - from.y, from.height, to.height));
    (inside, Rect::new(left, top, part(inside.width, from.width, to.width), part(inside.height, from.height, to.height)))
}

/// Draws a part of an image. `to` is in the pen's coordinates.
fn draw_image(vm: &mut Vm, a: &[Value], from: Option<Rect>, to: impl FnOnce(&Picture) -> Rect) -> Outcome {
    let image = a.at(1);
    if image.is_null() {
        return Ok(Value::Int(1));
    }
    let Some(stroke) = Stroke::of(vm, a.this())? else { return Ok(Value::Int(1)) };
    let source = picture(vm, image)?;
    if source.state == PictureState::Failed {
        return Ok(Value::Int(1));
    }
    let to = to(source).moved(stroke.x, stroke.y);
    let (from, to) = fitted(from.unwrap_or(source.area()), to, &source.area());
    if from.is_empty() || to.is_empty() {
        return Ok(Value::Int(0));
    }
    if stroke.rule == CLEAR || (stroke.rule == SRC && stroke.alpha == 0) {
        stroke.erase(vm, &to)?;
        return Ok(Value::Int(1));
    }
    if stroke.alpha == 0 || to.meet(&stroke.clip).is_empty() {
        return Ok(Value::Int(1));
    }
    let name = source.name.clone();
    let dropped = source.items.dropped();
    let mut items = source.items.taken(&from, &to, &stroke.clip);
    vm.charge(items.len() * 4 + 16);
    if let Some(name) = name {
        // A cut out of a file is one item with that cut as its source.
        if let [only] = items.as_mut_slice()
            && let Drawn::Image { name: own, alpha, .. } = &*only.drawn
            && *own == name
        {
            only.drawn = Rc::new(Drawn::Image { name: name.clone(), source: from, alpha: *alpha });
            only.place = to;
        }
        vm.record.event(vm.now, EventKind::ImageDrawn { name: name.to_string(), source: from, dest: to, surface: stroke.where_drawn() });
    }
    if stroke.alpha < OPAQUE {
        let alpha = u8::try_from(stroke.alpha).unwrap_or(u8::MAX);
        // Pieces of one item go on sharing what they are.
        let mut last: Option<(Rc<Drawn>, Rc<Drawn>)> = None;
        for item in &mut items {
            let faded = match &last {
                Some((from, faded)) if Rc::ptr_eq(from, &item.drawn) => faded.clone(),
                Some(_) | None => Rc::new(item.drawn.faded(alpha)),
            };
            last = Some((std::mem::replace(&mut item.drawn, faded.clone()), faded));
            item.opaque = false;
        }
        items.retain(|item| item.drawn.alpha() != 0);
    }
    if stroke.rule == SRC {
        stroke.erase(vm, &to)?;
    }
    stroke.put(vm, items, Blend::Over)?;
    stroke.surface(vm)?.miss(dropped);
    Ok(Value::Int(1))
}

fn copy_area(vm: &mut Vm, a: &[Value]) -> Outcome {
    let Some(stroke) = Stroke::of(vm, a.this())? else { return Ok(Value::Nothing) };
    let from = area_of(a, 1).moved(stroke.x, stroke.y);
    let to = from.moved(a.int(5), a.int(6));
    let items = stroke.surface(vm)?.taken(&from, &to, &stroke.clip);
    stroke.erase(vm, &to)?;
    stroke.put(vm, items, Blend::Over)?;
    Ok(Value::Nothing)
}

fn clip_to(vm: &mut Vm, a: &[Value], area: Rect) -> Outcome {
    let pen = pen_mut(vm, a.this())?;
    let area = area.moved(pen.x, pen.y);
    pen.clip = Some(match &pen.clip {
        Some(clip) => clip.meet(&area),
        None => area,
    });
    Ok(Value::Nothing)
}

fn clip_bounds(vm: &mut Vm, a: &[Value]) -> Outcome {
    let pen = pen(vm, a.this())?;
    let area = pen.area().moved(pen.x.saturating_neg(), pen.y.saturating_neg());
    boxed_rect(vm, area).map(Value::Ref)
}

fn set_color(vm: &mut Vm, a: &[Value]) -> Outcome {
    if !a.at(1).is_null() {
        pen_mut(vm, a.this())?.color = a.at(1);
    }
    Ok(Value::Nothing)
}

fn set_composite(vm: &mut Vm, a: &[Value]) -> Outcome {
    if a.at(1).is_null() {
        return raise(Exc::IllegalArgument, "null composite");
    }
    pen_mut(vm, a.this())?.composite = a.at(1);
    Ok(Value::Nothing)
}

fn composite(vm: &mut Vm, a: &[Value], class: &str) -> Outcome {
    let composite = pen(vm, a.this())?.composite;
    if !composite.is_null() {
        return Ok(Value::Ref(composite));
    }
    vm.make(class, &[("rule", Value::Int(SRC_OVER)), ("alpha", Value::Float(1.0))]).map(Value::Ref)
}

fn stretch(vm: &mut Vm, a: &[Value]) -> Outcome {
    draw_image(vm, a, None, |_| area_of(a, 2))
}

pub(super) fn draw_whole(vm: &mut Vm, a: &[Value]) -> Outcome {
    draw_image(vm, a, None, |image| Rect::new(a.int(2), a.int(3), image.width, image.height))
}

fn draw_part(vm: &mut Vm, a: &[Value]) -> Outcome {
    draw_image(vm, a, Some(corners(a, 6)), |_| corners(a, 2))
}

fn fill_shape(vm: &mut Vm, a: &[Value]) -> Outcome {
    fill(vm, a, area_of(a, 1), false)
}

fn nothing_drawn(_: &mut Vm, _: &[Value]) -> Outcome {
    Ok(Value::Nothing)
}

const GRAPHICS: &[(&str, &str, NativeFn)] = &[
    ("drawImage", "(Ljava/awt/Image;IIIIIIII", draw_part),
    ("drawImage", "(Ljava/awt/Image;IIII", stretch),
    ("drawImage", "(Ljava/awt/Image;II", draw_whole),
    ("drawString", "(Ljava/lang/String;II)", |vm, a| {
        let units = vm.units(a.at(1))?;
        draw_text(vm, a, &units, a.int(2), a.int(3))
    }),
    ("drawChars", "", |vm, a| {
        let units: Rc<[u16]> = match vm.payload(a.at(1))? {
            Payload::Chars(units) => units.get(super::lang::span(units.len(), a.int(2), a.int(3), Exc::ArrayIndex)?).unwrap_or_default().into(),
            _ => return raise(Exc::NullPointer, ""),
        };
        draw_text(vm, a, &units, a.int(4), a.int(5))
    }),
    ("fillRect", "", |vm, a| fill(vm, a, area_of(a, 1), true)),
    ("fill3DRect", "", |vm, a| fill(vm, a, area_of(a, 1), true)),
    ("fillRoundRect", "", fill_shape),
    ("fillOval", "", fill_shape),
    ("fillArc", "", fill_shape),
    ("fillPolygon", "", nothing_drawn),
    ("clearRect", "", clear_rect),
    ("drawRect", "", |vm, a| outline(vm, a, area_of(a, 1))),
    ("draw3DRect", "", |vm, a| outline(vm, a, area_of(a, 1))),
    ("drawRoundRect", "", |vm, a| outline(vm, a, area_of(a, 1))),
    ("drawOval", "", nothing_drawn),
    ("drawArc", "", nothing_drawn),
    ("drawPolygon", "", nothing_drawn),
    ("drawPolyline", "", nothing_drawn),
    ("drawLine", "", |vm, a| {
        let area = corners(a, 1);
        let straight = area.width == 0 || area.height == 0;
        let area = Rect::new(area.x, area.y, area.width.saturating_add(1), area.height.saturating_add(1));
        if straight { fill(vm, a, area, true) } else { Ok(Value::Nothing) }
    }),
    ("copyArea", "", copy_area),
    ("clipRect", "", |vm, a| clip_to(vm, a, area_of(a, 1))),
    ("setClip", "(IIII)", |vm, a| {
        pen_mut(vm, a.this())?.clip = None;
        clip_to(vm, a, area_of(a, 1))
    }),
    ("setClip", "", |vm, a| {
        pen_mut(vm, a.this())?.clip = None;
        if a.at(1).is_null() {
            return Ok(Value::Nothing);
        }
        let area = rect_of(vm, a.at(1));
        clip_to(vm, a, area)
    }),
    ("getClip", "", clip_bounds),
    ("getClipBounds", "()", clip_bounds),
    ("getClipRect", "", clip_bounds),
    ("getClipBounds", "", |vm, a| {
        let pen = pen(vm, a.this())?;
        let area = pen.area().moved(pen.x.saturating_neg(), pen.y.saturating_neg());
        super::awt::set_rect(vm, a.at(1), area);
        Ok(a.value(1))
    }),
    ("hitClip", "", |vm, a| {
        let pen = pen(vm, a.this())?;
        Ok(Value::of(!pen.area().meet(&area_of(a, 1).moved(pen.x, pen.y)).is_empty()))
    }),
    ("translate", "", |vm, a| {
        let pen = pen_mut(vm, a.this())?;
        pen.x = pen.x.saturating_add(a.int(1));
        pen.y = pen.y.saturating_add(a.int(2));
        Ok(Value::Nothing)
    }),
    ("getColor", "", |vm, a| match pen(vm, a.this())?.color {
        Ref::NULL => vm.make("java/awt/Color", &[("value", Value::Int(-1))]).map(Value::Ref),
        color => Ok(Value::Ref(color)),
    }),
    ("setColor", "", set_color),
    ("setBackground", "", |vm, a| {
        pen_mut(vm, a.this())?.background = a.at(1);
        Ok(Value::Nothing)
    }),
    ("getBackground", "", |vm, a| Ok(Value::Ref(pen(vm, a.this())?.background))),
    ("getFont", "", |vm, a| match pen(vm, a.this())?.font {
        Ref::NULL => super::awt::default_font(vm).map(Value::Ref),
        font => Ok(Value::Ref(font)),
    }),
    ("setFont", "", |vm, a| {
        if !a.at(1).is_null() {
            pen_mut(vm, a.this())?.font = a.at(1);
        }
        Ok(Value::Nothing)
    }),
    ("getFontMetrics", "()", |vm, a| {
        let font = pen(vm, a.this())?.font;
        metrics(vm, font)
    }),
    ("getFontMetrics", "", |vm, a| metrics(vm, a.at(1))),
    ("setComposite", "", set_composite),
    ("getComposite", "", |vm, a| composite(vm, a, "java/awt/AlphaComposite")),
    ("create", "", |vm, a| {
        let copy = pen(vm, a.this())?.clone();
        let copy = new_pen(vm, copy)?;
        if a.len() > 4 {
            let pen = pen_mut(vm, copy)?;
            pen.x = pen.x.saturating_add(a.int(1));
            pen.y = pen.y.saturating_add(a.int(2));
            clip_to(vm, &[Value::Ref(copy)], Rect::new(0, 0, a.int(3), a.int(4)))?;
        }
        Ok(Value::Ref(copy))
    }),
    ("dispose", "", |vm, a| {
        pen_mut(vm, a.this())?.disposed = true;
        Ok(Value::Nothing)
    }),
    ("setPaintMode", "", nothing),
    ("setXORMode", "", nothing),
    ("setRenderingHint", "", nothing),
    ("setStroke", "", nothing),
    ("getDeviceConfiguration", "", |vm, _| vm.single("java/awt/GraphicsConfiguration")),
];

const DVB_GRAPHICS: &[(&str, &str, NativeFn)] = &[
    ("setDVBComposite", "", |vm, a| {
        if !a.at(1).is_null() && !matches!(vm.field_int(a.at(1), "rule"), CLEAR | SRC | SRC_OVER) {
            return raise(Exc::UnsupportedDrawing, "composite rule");
        }
        set_composite(vm, a)
    }),
    ("getDVBComposite", "", |vm, a| composite(vm, a, "org/dvb/ui/DVBAlphaComposite")),
    ("getAvailableCompositeRules", "", |vm, _| super::lang::int_array(vm, &[CLEAR, SRC, SRC_OVER]).map(Value::Ref)),
    ("getBestColorMatch", "", |_, a| Ok(a.value(1))),
    // 32 bits with alpha, as a buffered image names it.
    ("getType", "", |_, _| Ok(Value::Int(2))),
];

// ----- images -----

fn new_image(vm: &mut Vm, class: &str, picture: Picture) -> Outcome {
    vm.grow(picture.items.bytes())?;
    vm.make_with(class, Payload::Picture(Box::new(picture))).map(Value::Ref)
}

pub(super) fn blank_image(vm: &mut Vm, class: &str, width: i32, height: i32) -> Outcome {
    if width <= 0 || height <= 0 {
        return raise(Exc::IllegalArgument, "empty image");
    }
    new_image(vm, class, Picture::blank(width, height))
}

/// A picture of bytes that have no name of their own.
fn unnamed(data: &[u8]) -> Picture {
    let hash = data.iter().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3));
    Picture::file(&format!("image-{hash:016x}"), data)
}

fn load(vm: &mut Vm, source: Ref) -> Outcome<Picture> {
    let is_url = vm.is_instance(source, "java/net/URL");
    let text = if is_url { url_text(vm, source)? } else { vm.text(source)? };
    let data = if is_url { content(vm, source).map(Rc::from) } else { vm.read_file(&text) };
    match data {
        Ok(data) => {
            vm.charge(1000);
            let name = if is_url { url_source(vm, &text) } else { vm.source_name(&text) };
            Ok(Picture::file(&name, &data))
        }
        Err(Flow::Raise(..)) => Ok(Picture::failed()),
        Err(flow) => Err(flow),
    }
}

/// Pixels given as numbers.
fn pixels(vm: &Vm, array: Ref, width: i32, height: i32) -> Picture {
    let mut picture = Picture::blank(width, height);
    let data: Vec<u8> = match vm.payload(array) {
        Ok(Payload::Ints(pixels)) => pixels.iter().flat_map(|pixel| pixel.to_be_bytes()).collect(),
        _ => Vec::new(),
    };
    if data.iter().any(|byte| *byte != 0) {
        let name = unnamed(&data).name.unwrap_or_default();
        let area = picture.area();
        picture.items.draw(
            Item { drawn: Rc::new(Drawn::Image { name, source: area, alpha: u8::MAX }), place: area, seen: area, opaque: false },
            Blend::Over,
            1,
        );
    }
    picture
}

fn create_image(vm: &mut Vm, a: &[Value]) -> Outcome {
    let source = a.at(1);
    if source.is_null() {
        return raise(Exc::NullPointer, "");
    }
    let picture = if vm.is_instance(source, "java/awt/image/ImageProducer") {
        Picture::blank(vm.field_int(source, "width").max(1), vm.field_int(source, "height").max(1))
    } else if let Payload::Bytes(all) = vm.payload(source)? {
        let length = all.len() as i32;
        unnamed(&if a.len() > 3 { bytes_of(vm, source, a.int(2), a.int(3))? } else { bytes_of(vm, source, 0, length)? })
    } else {
        load(vm, source)?
    };
    new_image(vm, "java/awt/Image", picture)
}

/// Images by the address they came from, for `getImage`.
fn cached_image(vm: &mut Vm, a: &[Value]) -> Outcome {
    let Value::Ref(cache) = vm.single("java/util/HashMap")? else { return Ok(NULL) };
    let key = if vm.is_instance(a.at(1), "java/net/URL") { vm.field_ref(a.at(1), "text") } else { a.at(1) };
    if key.is_null() {
        return raise(Exc::NullPointer, "");
    }
    if let Some(image) = super::util::get(vm, cache, key)? {
        return Ok(Value::Ref(image));
    }
    let image = create_image(vm, a)?;
    if let Value::Ref(image) = image {
        super::util::put(vm, cache, key, image)?;
    }
    Ok(image)
}

/// Bits of an image observer: everything is here, or loading failed.
fn check_image(vm: &mut Vm, a: &[Value]) -> Outcome {
    const COMPLETE: i32 = 1 | 2 | 32;
    const ERROR: i32 = 64 | 128;
    if a.at(1).is_null() {
        return raise(Exc::NullPointer, "");
    }
    Ok(Value::Int(if picture(vm, a.at(1))?.state == PictureState::Ready { COMPLETE } else { ERROR }))
}

fn prepare_image(vm: &mut Vm, a: &[Value]) -> Outcome {
    if a.at(1).is_null() {
        return raise(Exc::NullPointer, "");
    }
    Ok(Value::of(picture(vm, a.at(1))?.state == PictureState::Ready))
}

/// A copy of a part of an image, stretched to a size.
fn copied(vm: &mut Vm, r: Ref, from: Rect, width: i32, height: i32) -> Outcome {
    let source = picture(vm, r)?;
    let mut copy = Picture::blank(width, height);
    let area = copy.area();
    for item in source.items.taken(&from, &area, &area) {
        copy.items.draw(item, Blend::Over, usize::MAX);
    }
    copy.items.miss(source.items.dropped());
    let class = if vm.is_instance(r, "org/dvb/ui/DVBBufferedImage") { "org/dvb/ui/DVBBufferedImage" } else { "java/awt/image/BufferedImage" };
    new_image(vm, class, copy)
}

fn size(vm: &mut Vm, a: &[Value], pick: fn(&Picture) -> i32) -> Outcome {
    Ok(Value::Int(pick(picture(vm, a.this())?)))
}

fn set_picture(vm: &mut Vm, a: &[Value]) -> Outcome {
    if a.int(1) <= 0 || a.int(2) <= 0 {
        return raise(Exc::IllegalArgument, "empty image");
    }
    *vm.payload_mut(a.this())? = Payload::Picture(Box::new(Picture::blank(a.int(1), a.int(2))));
    Ok(Value::Nothing)
}

const BUFFERED: &[(&str, &str, NativeFn)] = &[
    ("<init>", "", set_picture),
    ("createGraphics", "", |vm, a| picture_pen(vm, a.this())),
    ("getImage", "", |_, a| Ok(a.value(0))),
    ("getSubimage", "", |vm, a| {
        let part = area_of(a, 1);
        let all = picture(vm, a.this())?.area();
        if part.is_empty() || part.meet(&all) != part {
            return raise(Exc::RasterFormat, "outside the image");
        }
        copied(vm, a.this(), part, part.width, part.height)
    }),
    ("getType", "", |_, _| Ok(Value::Int(2))),
    ("getRGB", "(II)", |_, _| Ok(Value::Int(0))),
    ("getRGB", "", |vm, a| {
        if !a.at(5).is_null() {
            return Ok(a.value(5));
        }
        let size = a.int(7).saturating_mul(a.int(4)).saturating_add(a.int(6));
        vm.new_array(crate::classfile::Kind::Int, size).map(Value::Ref)
    }),
    ("setRGB", "(III)", nothing),
    ("setRGB", "", |vm, a| {
        let part = area_of(a, 1);
        let pixels = pixels(vm, a.at(5), part.width, part.height);
        let limit = vm.limits.surface_items;
        let Payload::Picture(target) = vm.payload_mut(a.this())? else { return Ok(Value::Nothing) };
        target.items.erase(&part);
        for item in pixels.items.taken(&pixels.area(), &part, &target.area()) {
            target.items.draw(item, Blend::Over, limit);
        }
        Ok(Value::Nothing)
    }),
    ("dispose", "", nothing),
    ("flush", "", nothing),
];

fn tracked(vm: &mut Vm, r: Ref) -> Outcome<&mut Vec<Ref>> {
    match vm.payload_mut(r)? {
        Payload::List(images) => Ok(images),
        _ => raise(Exc::IllegalState, "no tracker"),
    }
}

fn any_failed(vm: &mut Vm, r: Ref) -> Outcome<bool> {
    let images = tracked(vm, r)?.clone();
    Ok(images.into_iter().any(|image| picture(vm, image).is_ok_and(|picture| picture.state == PictureState::Failed)))
}

fn tracker_status(vm: &mut Vm, a: &[Value]) -> Outcome {
    Ok(Value::Int(if any_failed(vm, a.this())? { 4 } else { 8 }))
}

pub(super) const IMAGE_CHECKS: &[(&str, &str, NativeFn)] = &[
    ("checkImage", "", check_image),
    ("prepareImage", "", prepare_image),
    ("createImage", "(II)", |vm, a| blank_image(vm, "java/awt/image/BufferedImage", a.int(1), a.int(2))),
    ("createImage", "", create_image),
];

pub(super) const NATIVES: Natives = &[
    ("java/awt/Graphics", GRAPHICS),
    ("org/dvb/ui/DVBGraphics", DVB_GRAPHICS),
    ("org/dvb/ui/TestOpacity", &[("isOpaque", "", no)]),
    (
        "java/awt/Image",
        &[
            ("getWidth", "", |vm, a| size(vm, a, |picture| picture.width)),
            ("getHeight", "", |vm, a| size(vm, a, |picture| picture.height)),
            ("getGraphics", "", |vm, a| picture_pen(vm, a.this())),
            ("getScaledInstance", "", |vm, a| {
                let all = picture(vm, a.this())?.area();
                let (width, height) = match (a.int(1), a.int(2)) {
                    (width, ..0) => (width, (i64::from(width) * i64::from(all.height) / i64::from(all.width.max(1))) as i32),
                    (..0, height) => ((i64::from(height) * i64::from(all.width) / i64::from(all.height.max(1))) as i32, height),
                    size => size,
                };
                copied(vm, a.this(), all, width.max(1), height.max(1))
            }),
            ("getProperty", "", null),
            ("getSource", "", null),
            ("flush", "", nothing),
        ],
    ),
    ("java/awt/image/BufferedImage", BUFFERED),
    ("org/dvb/ui/DVBBufferedImage", BUFFERED),
    (
        "java/awt/image/MemoryImageSource",
        &[("<init>", "", |vm, a| {
            vm.set_field(a.this(), "width", a.value(1));
            vm.set_field(a.this(), "height", a.value(2));
            Ok(Value::Nothing)
        })],
    ),
    ("java/awt/image/PixelGrabber", &[("<init>", "", nothing), ("grabPixels", "", yes), ("getStatus", "", |_, _| Ok(Value::Int(32)))]),
    (
        "java/awt/MediaTracker",
        &[
            ("<init>", "", |vm, a| {
                *vm.payload_mut(a.this())? = Payload::List(Vec::new());
                Ok(Value::Nothing)
            }),
            ("addImage", "", |vm, a| {
                if !a.at(1).is_null() {
                    vm.grow(4)?;
                    tracked(vm, a.this())?.push(a.at(1));
                }
                Ok(Value::Nothing)
            }),
            ("removeImage", "", |vm, a| {
                let image = a.at(1);
                tracked(vm, a.this())?.retain(|other| *other != image);
                Ok(Value::Nothing)
            }),
            ("waitForAll", "", yes),
            ("waitForID", "", yes),
            ("checkAll", "", yes),
            ("checkID", "", yes),
            ("isErrorAny", "", |vm, a| any_failed(vm, a.this()).map(Value::of)),
            ("isErrorID", "", |vm, a| any_failed(vm, a.this()).map(Value::of)),
            ("statusAll", "", tracker_status),
            ("statusID", "", tracker_status),
        ],
    ),
    (
        "java/awt/Toolkit",
        &[
            ("getDefaultToolkit", "", |vm, _| vm.single("java/awt/Toolkit")),
            ("getImage", "", cached_image),
            ("getScreenSize", "", |vm, _| {
                let (width, height) = vm.player.object.size();
                super::awt::dimension(vm, width, height)
            }),
            ("getScreenResolution", "", |_, _| Ok(Value::Int(72))),
            ("getFontMetrics", "", |vm, a| metrics(vm, a.at(1))),
            ("getFontList", "", |vm, _| super::lang::strings(vm, &["Dialog".to_string()]).map(Value::Ref)),
            ("getSystemEventQueue", "", |vm, _| vm.single("java/awt/EventQueue")),
            ("sync", "", nothing),
            ("beep", "", nothing),
        ],
    ),
    ("java/awt/Toolkit", IMAGE_CHECKS),
];

#[cfg(test)]
mod tests {
    use super::{Rect, fitted, text_end};

    #[test]
    fn a_long_text_is_not_cut_within_a_character() {
        let units: Vec<u16> = "ab\u{1f600}c".encode_utf16().collect();
        assert_eq!([0, 1, 2, 3, 4, 5, 6].map(|most| text_end(&units, most)), [0, 1, 2, 2, 4, 5, 5]);
    }

    #[test]
    fn a_source_outside_the_image_is_cut_from_both_sides() {
        let image = Rect::new(0, 0, 100, 100);
        let (from, to) = fitted(Rect::new(50, 0, 100, 100), Rect::new(0, 0, 200, 200), &image);
        assert_eq!((from, to), (Rect::new(50, 0, 50, 100), Rect::new(0, 0, 100, 200)));
        assert!(fitted(Rect::new(200, 0, 10, 10), Rect::new(0, 0, 10, 10), &image).0.is_empty());
    }
}
