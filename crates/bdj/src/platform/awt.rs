//! `java.awt` apart from drawing: values, components, focus and events.

use super::draw::{IMAGE_CHECKS, blank_image, inherited, position};
use super::events::EventClass;
use super::events::{
    COMPONENT_ADDED, COMPONENT_HIDDEN, COMPONENT_MOVED, COMPONENT_REMOVED, COMPONENT_RESIZED, COMPONENT_SHOWN, FOCUS_GAINED, FOCUS_LOST, WINDOW_ACTIVATED,
    WINDOW_CLOSED, WINDOW_DEACTIVATED, WINDOW_OPENED,
};
use super::lang::{int_array, object_array, span, value_equals, value_hash};
use super::layout;
use super::{NativeFn, Natives, Statics, no, nothing, null, yes};
use crate::draw::{Component, ListenerKind, ascent, descent, line_height, text_width};
use crate::record::Rect;
use crate::vm::Vm;
use crate::vm::flow::{Exc, Outcome, raise};
use crate::vm::heap::Payload;
use crate::vm::value::{Arguments, Ref, Value};

const DEFAULT_FONT_SIZE: i32 = 12;

/// Rows that read or set one field of the receiver.
macro_rules! get {
    ($field:literal) => {
        |vm: &mut Vm, a: &[Value]| Ok(vm.field(a.this(), $field))
    };
}
macro_rules! set {
    ($field:literal) => {
        |vm: &mut Vm, a: &[Value]| {
            vm.set_field(a.this(), $field, a.value(1));
            Ok(Value::Nothing)
        }
    };
}
pub(super) use {get, set};

/// Sets fields from arguments, the first of which is at `at`.
pub(super) fn set_all(vm: &mut Vm, a: &[Value], at: usize, names: &[&str]) -> Outcome {
    for (offset, name) in names.iter().enumerate() {
        vm.set_field(a.this(), name, a.value(at + offset));
    }
    Ok(Value::Nothing)
}

pub(super) fn dimension(vm: &mut Vm, width: i32, height: i32) -> Outcome {
    vm.make("java/awt/Dimension", &[("width", Value::Int(width)), ("height", Value::Int(height))]).map(Value::Ref)
}

pub(super) fn point(vm: &mut Vm, x: i32, y: i32) -> Outcome {
    vm.make("java/awt/Point", &[("x", Value::Int(x)), ("y", Value::Int(y))]).map(Value::Ref)
}

pub(super) fn boxed_rect(vm: &mut Vm, area: Rect) -> Outcome<Ref> {
    let rect = vm.make("java/awt/Rectangle", &[])?;
    set_rect(vm, rect, area);
    Ok(rect)
}

pub(super) fn set_rect(vm: &mut Vm, r: Ref, area: Rect) {
    for (name, value) in [("x", area.x), ("y", area.y), ("width", area.width), ("height", area.height)] {
        vm.set_field(r, name, Value::Int(value));
    }
}

pub(super) fn rect_of(vm: &Vm, r: Ref) -> Rect {
    Rect::new(vm.field_int(r, "x"), vm.field_int(r, "y"), vm.field_int(r, "width"), vm.field_int(r, "height"))
}

fn rect(a: &[Value], at: usize) -> Rect {
    Rect::new(a.int(at), a.int(at + 1), a.int(at + 2), a.int(at + 3))
}

// ----- colour -----

pub(super) fn color(vm: &mut Vm, value: i32) -> Outcome {
    vm.make("java/awt/Color", &[("value", Value::Int(value))]).map(Value::Ref)
}

fn channel(value: Value) -> Outcome<i32> {
    let channel = match value {
        Value::Float(value) => (value * 255.0 + 0.5) as i32,
        Value::Int(value) => value,
        _ => 0,
    };
    if (0..=255).contains(&channel) { Ok(channel) } else { raise(Exc::IllegalArgument, "colour out of range") }
}

fn channels(vm: &mut Vm, a: &[Value]) -> Outcome {
    let alpha = if a.len() > 4 { channel(a.value(4))? } else { 255 };
    let value = alpha << 24 | channel(a.value(1))? << 16 | channel(a.value(2))? << 8 | channel(a.value(3))?;
    vm.set_field(a.this(), "value", Value::Int(value));
    Ok(Value::Nothing)
}

fn part(vm: &Vm, a: &[Value], shift: u32) -> Outcome {
    Ok(Value::Int(vm.field_int(a.this(), "value") >> shift & 255))
}

fn shaded(vm: &mut Vm, a: &[Value], shade: fn(i32) -> i32) -> Outcome {
    let value = vm.field_int(a.this(), "value");
    let shaded = [16, 8, 0].iter().fold(value >> 24 & 255, |all, shift| all << 8 | shade(value >> shift & 255).clamp(0, 255));
    color(vm, shaded)
}

const COLOR: &[(&str, &str, NativeFn)] = &[
    ("<init>", "(III)", channels),
    ("<init>", "(IIII)", channels),
    ("<init>", "(FFF", channels),
    ("<init>", "(I)", |vm, a| {
        vm.set_field(a.this(), "value", Value::Int(a.int(1) | 0xff << 24));
        Ok(Value::Nothing)
    }),
    ("<init>", "(IZ)", |vm, a| {
        vm.set_field(a.this(), "value", Value::Int(if a.flag(2) { a.int(1) } else { a.int(1) | 0xff << 24 }));
        Ok(Value::Nothing)
    }),
    ("<init>", "(Ljava/awt/Color;)", |vm, a| {
        let value = vm.field(a.at(1), "value");
        vm.set_field(a.this(), "value", value);
        Ok(Value::Nothing)
    }),
    ("getRed", "", |vm, a| part(vm, a, 16)),
    ("getGreen", "", |vm, a| part(vm, a, 8)),
    ("getBlue", "", |vm, a| part(vm, a, 0)),
    ("getAlpha", "", |vm, a| part(vm, a, 24)),
    ("getRGB", "", get!("value")),
    ("brighter", "", |vm, a| shaded(vm, a, |value| (value * 10 / 7).max(3))),
    ("darker", "", |vm, a| shaded(vm, a, |value| value * 7 / 10)),
    ("equals", "", |vm, a| {
        let is_color = vm.is_instance(a.at(1), "java/awt/Color");
        Ok(Value::of(is_color && vm.field_int(a.this(), "value") == vm.field_int(a.at(1), "value")))
    }),
    ("hashCode", "", get!("value")),
    ("toString", "", |vm, a| {
        let value = vm.field_int(a.this(), "value");
        vm.string(&format!("java.awt.Color[r={},g={},b={}]", value >> 16 & 255, value >> 8 & 255, value & 255))
    }),
    ("decode", "", |vm, a| {
        let text = vm.text(a.at(0))?;
        let digits = text.trim_start_matches("0x").trim_start_matches('#');
        match if digits.len() < text.len() { i32::from_str_radix(digits, 16) } else { text.parse() } {
            Ok(value) => color(vm, value | 0xff << 24),
            Err(_) => raise(Exc::NumberFormat, text),
        }
    }),
];

fn composite_of(vm: &mut Vm, class: &str, rule: i32, alpha: f32) -> Outcome {
    if !(1..=8).contains(&rule) || !(0.0..=1.0).contains(&alpha) {
        return raise(Exc::IllegalArgument, "composite");
    }
    vm.make(class, &[("rule", Value::Int(rule)), ("alpha", Value::Float(alpha))]).map(Value::Ref)
}

/// The members `AlphaComposite` shares with its older namesake.
macro_rules! composite {
    ($class:literal) => {
        &[
            ("getInstance", "", |vm, a| composite_of(vm, $class, a.int(0), if a.len() > 1 { a.float(1) } else { 1.0 })),
            ("getAlpha", "", get!("alpha")),
            ("getRule", "", get!("rule")),
            ("equals", "", value_equals),
            ("hashCode", "", value_hash),
        ]
    };
}

// ----- fonts -----

pub(super) fn default_font(vm: &mut Vm) -> Outcome<Ref> {
    font(vm, "Dialog", 0, DEFAULT_FONT_SIZE)
}

pub(super) fn font(vm: &mut Vm, name: &str, style: i32, size: i32) -> Outcome<Ref> {
    let name = vm.string(name)?;
    vm.make("java/awt/Font", &[("name", name), ("style", Value::Int(style)), ("size", Value::Int(size))])
}

pub(super) fn font_size(vm: &Vm, font: Ref) -> i32 {
    if font.is_null() { DEFAULT_FONT_SIZE } else { vm.field_int(font, "size") }
}

pub(super) fn metrics(vm: &mut Vm, font: Ref) -> Outcome {
    let font = if font.is_null() { default_font(vm)? } else { font };
    let size = font_size(vm, font);
    vm.make("java/awt/FontMetrics", &[("font", Value::Ref(font)), ("size", Value::Int(size))]).map(Value::Ref)
}

fn derived(vm: &mut Vm, a: &[Value], style: Option<i32>, size: Option<f32>) -> Outcome {
    let style = style.unwrap_or(vm.field_int(a.this(), "style"));
    let size = size.map(|size| size as i32).unwrap_or(vm.field_int(a.this(), "size"));
    let name = vm.field(a.this(), "name");
    vm.make("java/awt/Font", &[("name", name), ("style", Value::Int(style)), ("size", Value::Int(size))]).map(Value::Ref)
}

fn is_style(vm: &Vm, a: &[Value], bit: i32) -> Outcome {
    Ok(Value::of(vm.field_int(a.this(), "style") & bit != 0))
}

const FONT: &[(&str, &str, NativeFn)] = &[
    ("<init>", "", |vm, a| set_all(vm, a, 1, &["name", "style", "size"])),
    ("getName", "", get!("name")),
    ("getFamily", "", get!("name")),
    ("getFontName", "", get!("name")),
    ("getPSName", "", get!("name")),
    ("getSize", "", get!("size")),
    ("getSize2D", "", |vm, a| Ok(Value::Float(vm.field_int(a.this(), "size") as f32))),
    ("getStyle", "", get!("style")),
    ("isPlain", "", |vm, a| Ok(Value::of(vm.field_int(a.this(), "style") == 0))),
    ("isBold", "", |vm, a| is_style(vm, a, 1)),
    ("isItalic", "", |vm, a| is_style(vm, a, 2)),
    ("deriveFont", "(F)", |vm, a| derived(vm, a, None, Some(a.float(1)))),
    ("deriveFont", "(I)", |vm, a| derived(vm, a, Some(a.int(1)), None)),
    ("deriveFont", "(IF)", |vm, a| derived(vm, a, Some(a.int(1)), Some(a.float(2)))),
    ("canDisplay", "", yes),
    ("equals", "", value_equals),
    ("hashCode", "", value_hash),
];

fn measured(vm: &Vm, a: &[Value], measure: fn(i32) -> i32) -> Outcome {
    Ok(Value::Int(measure(vm.field_int(a.this(), "size"))))
}

/// The place of a text of so many units around its base line.
fn text_bounds(vm: &mut Vm, a: &[Value], units: usize) -> Outcome {
    let size = vm.field_int(a.this(), "size");
    boxed_rect(vm, Rect::new(0, ascent(size).saturating_neg(), text_width(units, size), line_height(size))).map(Value::Ref)
}

/// The place of the units from one to before another.
fn part_bounds(vm: &mut Vm, a: &[Value], units: usize) -> Outcome {
    let (start, end) = (a.int(2), a.int(3));
    let part = span(units, start, end.saturating_sub(start), Exc::IndexOutOfBounds)?;
    text_bounds(vm, a, part.len())
}

fn line_metric(vm: &Vm, a: &[Value], measure: fn(i32) -> i32) -> Outcome {
    Ok(Value::Float(measure(vm.field_int(a.this(), "size")) as f32))
}

const LINE_METRICS: &[(&str, &str, NativeFn)] = &[
    ("getAscent", "", |vm, a| line_metric(vm, a, ascent)),
    ("getDescent", "", |vm, a| line_metric(vm, a, descent)),
    ("getHeight", "", |vm, a| line_metric(vm, a, line_height)),
    ("getLeading", "", |_, _| Ok(Value::Float(0.0))),
];

const METRICS: &[(&str, &str, NativeFn)] = &[
    ("stringWidth", "", |vm, a| Ok(Value::Int(text_width(vm.units(a.at(1))?.len(), vm.field_int(a.this(), "size"))))),
    ("charWidth", "", |vm, a| Ok(Value::Int(text_width(1, vm.field_int(a.this(), "size"))))),
    ("charsWidth", "", |vm, a| Ok(Value::Int(text_width(a.int(3).max(0) as usize, vm.field_int(a.this(), "size"))))),
    ("bytesWidth", "", |vm, a| Ok(Value::Int(text_width(a.int(3).max(0) as usize, vm.field_int(a.this(), "size"))))),
    ("getAscent", "", |vm, a| measured(vm, a, ascent)),
    ("getMaxAscent", "", |vm, a| measured(vm, a, ascent)),
    ("getDescent", "", |vm, a| measured(vm, a, descent)),
    ("getMaxDescent", "", |vm, a| measured(vm, a, descent)),
    // The same under its misspelt first name.
    ("getMaxDecent", "", |vm, a| measured(vm, a, descent)),
    ("getLeading", "", |_, _| Ok(Value::Int(0))),
    ("getHeight", "", |vm, a| measured(vm, a, line_height)),
    ("getMaxAdvance", "", get!("size")),
    ("getWidths", "", |vm, a| {
        let width = text_width(1, vm.field_int(a.this(), "size"));
        int_array(vm, &[width; 256]).map(Value::Ref)
    }),
    ("getStringBounds", "(Ljava/lang/String;L", |vm, a| {
        let units = vm.units(a.at(1))?.len();
        text_bounds(vm, a, units)
    }),
    ("getStringBounds", "(Ljava/lang/String;I", |vm, a| {
        let units = vm.units(a.at(1))?.len();
        part_bounds(vm, a, units)
    }),
    ("getStringBounds", "([C", |vm, a| {
        let Payload::Chars(units) = vm.payload(a.at(1))? else { return raise(Exc::NullPointer, "") };
        let units = units.len();
        part_bounds(vm, a, units)
    }),
    ("getMaxCharBounds", "", |vm, a| {
        let size = vm.field_int(a.this(), "size");
        boxed_rect(vm, Rect::new(0, ascent(size).saturating_neg(), size, line_height(size))).map(Value::Ref)
    }),
    ("getLineMetrics", "", |vm, a| {
        let size = vm.field(a.this(), "size");
        vm.make("java/awt/font/LineMetrics", &[("size", size)]).map(Value::Ref)
    }),
    ("hasUniformLineMetrics", "", yes),
    ("getFont", "", get!("font")),
];

/// A font named by the disc's font index.
fn is_indexed(vm: &mut Vm, name: &str, style: i32) -> Outcome<bool> {
    let Some(data) = vm.read_disc("BDMV/AUXDATA/dvb.fontindex")? else { return Ok(false) };
    vm.charge(data.len() / 4);
    let text = String::from_utf8_lossy(&data);
    let wanted = match style {
        0 => "PLAIN",
        1 => "BOLD",
        2 => "ITALIC",
        3 => "BOLD_ITALIC",
        _ => return Ok(false),
    };
    let holds = |font: &str, tag: &str, value: &str| {
        font.split(&format!("<{tag}>")).skip(1).any(|rest| rest.split('<').next().is_some_and(|found| found.trim() == value))
    };
    Ok(text.split("<font>").skip(1).any(|font| {
        let has_style = font.contains("<style>");
        holds(font, "name", name) && (holds(font, "style", wanted) || (!has_style && style == 0))
    }))
}

/// The name of the indexed font whose identifier, the first five characters
/// of its file's name, is `id`.
fn name_of_id(vm: &mut Vm, id: &str) -> Outcome<Option<String>> {
    let Some(data) = vm.read_disc("BDMV/AUXDATA/dvb.fontindex")? else { return Ok(None) };
    vm.charge(data.len() / 4);
    let text = String::from_utf8_lossy(&data);
    let holds = |font: &str, tag: &str| Some(font.split_once(&format!("<{tag}>"))?.1.split('<').next()?.trim().to_string());
    // A later font takes the place of an earlier one with its identifier.
    Ok(text.split("<font>").skip(1).fold(None, |found, font| {
        let is_wanted = holds(font, "filename").is_some_and(|file| file.chars().take(5).eq(id.chars()));
        if is_wanted { holds(font, "name").or(found) } else { found }
    }))
}

const FONT_FACTORY: &[(&str, &str, NativeFn)] = &[
    ("<init>", "()", nothing),
    ("<init>", "", |vm, a| {
        let text = super::net::url_text(vm, a.at(1))?;
        super::net::read_url(vm, &text)?;
        *vm.payload_mut(a.this())? = Payload::Path(text.into());
        Ok(Value::Nothing)
    }),
    // The font with an identifier, plain and in the default size.
    ("createFont", "(Ljava/lang/String;)", |vm, a| {
        if a.at(1).is_null() {
            return Ok(Value::Ref(Ref::NULL));
        }
        let id = vm.text(a.at(1))?;
        match name_of_id(vm, &id)? {
            Some(name) => font(vm, &name, 0, DEFAULT_FONT_SIZE).map(Value::Ref),
            None => Ok(Value::Ref(Ref::NULL)),
        }
    }),
    ("createFont", "", |vm, a| {
        if a.at(1).is_null() || a.int(2) & !3 != 0 || a.int(3) <= 0 {
            return raise(Exc::IllegalArgument, "font");
        }
        let name = vm.text(a.at(1))?;
        let of_one_file = matches!(vm.payload(a.this())?, Payload::Path(_));
        if !of_one_file && !is_indexed(vm, &name, a.int(2))? {
            return raise(Exc::FontNotAvailable, name);
        }
        font(vm, &name, a.int(2), a.int(3)).map(Value::Ref)
    }),
];

// ----- components -----

/// Takes a component's pixels off the screen and has what is behind it
/// painted again.
fn uncover(vm: &mut Vm, r: Ref) -> Outcome<()> {
    let place = position(vm, r)?;
    if !place.shown {
        return Ok(());
    }
    let limit = vm.limits.surface_items;
    vm.player.screen.erase(&place.area, limit);
    let holder = vm.component(r)?.parent;
    if !holder.is_null() {
        vm.repaint(holder)?;
    }
    Ok(())
}

fn paint_if_shown(vm: &mut Vm, r: Ref) -> Outcome<()> {
    if position(vm, r)?.shown { vm.repaint(r) } else { Ok(()) }
}

pub(super) fn set_visible(vm: &mut Vm, r: Ref, visible: bool) -> Outcome<()> {
    let is_window = vm.is_instance(r, "org/havi/ui/HScene") || vm.is_instance(r, "java/awt/Window");
    if is_window && visible {
        layout::validate(vm, r)?;
    }
    let component = vm.component(r)?;
    let (was_visible, window) = (component.visible, component.window);
    if was_visible && !visible {
        uncover(vm, r)?;
    }
    vm.component_mut(r)?.visible = visible;
    if visible {
        paint_if_shown(vm, r)?;
    }
    // Showing a scene is news the first time, though it is on the screen
    // from the start.
    if visible == (was_visible && (window.opened || !is_window)) {
        return Ok(());
    }
    let holder = vm.component(r)?.parent;
    if !holder.is_null() {
        layout::invalidate(vm, holder)?;
    }
    vm.tell(r, EventClass::Component, if visible { COMPONENT_SHOWN } else { COMPONENT_HIDDEN })?;
    if !is_window {
        return Ok(());
    }
    if visible && !window.opened {
        vm.component_mut(r)?.window.opened = true;
        vm.tell(r, EventClass::Window, WINDOW_OPENED)?;
    }
    set_active(vm, r, visible)
}

/// Says whether a window or scene is the one in use.
pub(super) fn set_active(vm: &mut Vm, r: Ref, active: bool) -> Outcome<()> {
    if std::mem::replace(&mut vm.component_mut(r)?.window.active, active) != active {
        vm.tell(r, EventClass::Window, if active { WINDOW_ACTIVATED } else { WINDOW_DEACTIVATED })?;
    }
    Ok(())
}

/// Hides a window or scene for good. It counts as new when shown again.
pub(super) fn close(vm: &mut Vm, r: Ref) -> Outcome<()> {
    set_visible(vm, r, false)?;
    if std::mem::take(&mut vm.component_mut(r)?.window.opened) {
        vm.tell(r, EventClass::Window, WINDOW_CLOSED)?;
    }
    Ok(())
}

pub(super) fn set_bounds(vm: &mut Vm, r: Ref, bounds: Rect) -> Outcome {
    let before = vm.component(r)?.bounds;
    if before == bounds {
        return Ok(Value::Nothing);
    }
    // What a scene shows stays when only its size is stated again.
    uncover(vm, r)?;
    let component = vm.component_mut(r)?;
    component.bounds = bounds;
    let holder = component.parent;
    let is_resized = (before.width, before.height) != (bounds.width, bounds.height);
    if is_resized {
        layout::invalidate(vm, r)?;
    } else if !holder.is_null() {
        layout::invalidate(vm, holder)?;
    }
    paint_if_shown(vm, r)?;
    if is_resized {
        vm.tell(r, EventClass::Component, COMPONENT_RESIZED)?;
    }
    if (before.x, before.y) != (bounds.x, bounds.y) {
        vm.tell(r, EventClass::Component, COMPONENT_MOVED)?;
    }
    Ok(Value::Nothing)
}

pub(super) fn request_focus(vm: &mut Vm, r: Ref) -> Outcome<()> {
    let id = vm.app_of(r);
    let Some(app) = vm.app_mut(id) else { return Ok(()) };
    let before = std::mem::replace(&mut app.focus, r);
    vm.player.focused = id;
    if before == r {
        return Ok(());
    }
    if !before.is_null() {
        vm.tell(before, EventClass::Focus, FOCUS_LOST)?;
    }
    vm.tell(r, EventClass::Focus, FOCUS_GAINED)
}

pub(super) fn focus_owner(vm: &Vm, r: Ref) -> Ref {
    vm.app(vm.app_of(r)).map(|app| app.focus).unwrap_or(Ref::NULL)
}

/// The rows to add and remove one kind of listener.
macro_rules! listeners {
    ($add:literal, $remove:literal, $kind:ident) => {
        &[
            ($add, "", |vm: &mut Vm, a: &[Value]| {
                if !a.at(1).is_null() {
                    vm.grow(8)?;
                    vm.component_mut(a.this())?.listen(ListenerKind::$kind, a.at(1));
                }
                Ok(Value::Nothing)
            }),
            ($remove, "", |vm: &mut Vm, a: &[Value]| {
                vm.component_mut(a.this())?.unlisten(ListenerKind::$kind, a.at(1));
                Ok(Value::Nothing)
            }),
        ]
    };
}
pub(super) use listeners;

fn bounds(vm: &Vm, a: &[Value]) -> Outcome<Rect> {
    Ok(vm.component(a.this())?.bounds)
}

pub(super) fn component_size(vm: &mut Vm, a: &[Value]) -> Outcome {
    let bounds = bounds(vm, a)?;
    dimension(vm, bounds.width, bounds.height)
}

fn component_place(vm: &mut Vm, a: &[Value]) -> Outcome {
    let bounds = bounds(vm, a)?;
    point(vm, bounds.x, bounds.y)
}

fn component_bounds(vm: &mut Vm, a: &[Value]) -> Outcome {
    let bounds = bounds(vm, a)?;
    boxed_rect(vm, bounds).map(Value::Ref)
}

fn move_to(vm: &mut Vm, a: &[Value]) -> Outcome {
    let place = bounds(vm, a)?;
    set_bounds(vm, a.this(), Rect { x: a.int(1), y: a.int(2), ..place })
}

fn resize(vm: &mut Vm, a: &[Value]) -> Outcome {
    let place = bounds(vm, a)?;
    set_bounds(vm, a.this(), Rect::new(place.x, place.y, a.int(1), a.int(2)))
}

fn repaint(vm: &mut Vm, a: &[Value]) -> Outcome {
    paint_if_shown(vm, a.this())?;
    Ok(Value::Nothing)
}

fn inherited_value(vm: &Vm, a: &[Value], part: fn(&Component) -> Ref) -> Outcome {
    inherited(vm, a.this(), part).map(Value::Ref)
}

const COMPONENT: &[(&str, &str, NativeFn)] = &[
    ("<init>", "()", nothing),
    ("setBounds", "(IIII)", |vm, a| set_bounds(vm, a.this(), rect(a, 1))),
    ("setBounds", "", |vm, a| {
        let area = rect_of(vm, a.at(1));
        set_bounds(vm, a.this(), area)
    }),
    ("reshape", "", |vm, a| set_bounds(vm, a.this(), rect(a, 1))),
    ("setLocation", "(II)", move_to),
    ("move", "", move_to),
    ("setLocation", "", |vm, a| {
        let (x, y) = (vm.field(a.at(1), "x"), vm.field(a.at(1), "y"));
        move_to(vm, &[a.value(0), x, y])
    }),
    ("setSize", "(II)", resize),
    ("resize", "(II)", resize),
    ("setSize", "", |vm, a| {
        let (width, height) = (vm.field(a.at(1), "width"), vm.field(a.at(1), "height"));
        resize(vm, &[a.value(0), width, height])
    }),
    ("getBounds", "()", component_bounds),
    ("getBounds", "", |vm, a| {
        let bounds = bounds(vm, a)?;
        set_rect(vm, a.at(1), bounds);
        Ok(a.value(1))
    }),
    ("bounds", "", component_bounds),
    ("getLocation", "", component_place),
    ("getLocationOnScreen", "", |vm, a| {
        let place = position(vm, a.this())?;
        point(vm, place.x, place.y)
    }),
    ("getSize", "", component_size),
    ("size", "", component_size),
    ("getPreferredSize", "", component_size),
    ("getMinimumSize", "", component_size),
    ("getMaximumSize", "", component_size),
    ("getX", "", |vm, a| Ok(Value::Int(bounds(vm, a)?.x))),
    ("getY", "", |vm, a| Ok(Value::Int(bounds(vm, a)?.y))),
    ("getWidth", "", |vm, a| Ok(Value::Int(bounds(vm, a)?.width))),
    ("getHeight", "", |vm, a| Ok(Value::Int(bounds(vm, a)?.height))),
    ("contains", "(II)", |vm, a| {
        let bounds = bounds(vm, a)?;
        Ok(Value::of((0..bounds.width).contains(&a.int(1)) && (0..bounds.height).contains(&a.int(2))))
    }),
    ("setVisible", "", |vm, a| set_visible(vm, a.this(), a.flag(1)).map(|()| Value::Nothing)),
    ("show", "", |vm, a| set_visible(vm, a.this(), true).map(|()| Value::Nothing)),
    ("hide", "", |vm, a| set_visible(vm, a.this(), false).map(|()| Value::Nothing)),
    ("isVisible", "", |vm, a| Ok(Value::of(vm.component(a.this())?.visible))),
    ("isShowing", "", |vm, a| Ok(Value::of(position(vm, a.this())?.shown))),
    ("isDisplayable", "", yes),
    ("setEnabled", "", |vm, a| {
        vm.component_mut(a.this())?.enabled = a.flag(1);
        Ok(Value::Nothing)
    }),
    ("isEnabled", "", |vm, a| Ok(Value::of(vm.component(a.this())?.enabled))),
    ("getParent", "", |vm, a| Ok(Value::Ref(vm.component(a.this())?.parent))),
    ("getFont", "", |vm, a| match inherited(vm, a.this(), |component| component.font)? {
        Ref::NULL => default_font(vm).map(Value::Ref),
        font => Ok(Value::Ref(font)),
    }),
    ("setFont", "", |vm, a| {
        vm.component_mut(a.this())?.font = a.at(1);
        Ok(Value::Nothing)
    }),
    ("getForeground", "", |vm, a| inherited_value(vm, a, |component| component.foreground)),
    ("setForeground", "", |vm, a| {
        vm.component_mut(a.this())?.foreground = a.at(1);
        Ok(Value::Nothing)
    }),
    ("getBackground", "", |vm, a| inherited_value(vm, a, |component| component.background)),
    ("setBackground", "", |vm, a| {
        vm.component_mut(a.this())?.background = a.at(1);
        Ok(Value::Nothing)
    }),
    ("getCursor", "", |vm, a| Ok(Value::Ref(vm.component(a.this())?.cursor))),
    ("setCursor", "", |vm, a| {
        vm.component_mut(a.this())?.cursor = a.at(1);
        Ok(Value::Nothing)
    }),
    ("getName", "", |vm, a| Ok(Value::Ref(vm.component(a.this())?.name))),
    ("setName", "", |vm, a| {
        vm.component_mut(a.this())?.name = a.at(1);
        Ok(Value::Nothing)
    }),
    ("getGraphics", "", |vm, a| vm.component_pen(a.this()).map(Value::Ref)),
    ("getFontMetrics", "", |vm, a| metrics(vm, a.at(1))),
    ("getToolkit", "", |vm, _| vm.single("java/awt/Toolkit")),
    ("getTreeLock", "", |vm, _| vm.single("java/awt/Toolkit")),
    ("repaint", "", repaint),
    ("paint", "", nothing),
    ("paintAll", "", nothing),
    // The default `update` only paints.
    ("update", "", |vm, a| vm.call(a.this(), "paint", "(Ljava/awt/Graphics;)V", &[a.value(1)])),
    ("requestFocus", "", |vm, a| request_focus(vm, a.this()).map(|()| Value::Nothing)),
    ("requestFocusInWindow", "", |vm, a| request_focus(vm, a.this()).map(|()| Value::Int(1))),
    ("hasFocus", "", |vm, a| Ok(Value::of(focus_owner(vm, a.this()) == a.this()))),
    ("isFocusOwner", "", |vm, a| Ok(Value::of(focus_owner(vm, a.this()) == a.this()))),
    ("isFocusTraversable", "", yes),
    ("isFocusable", "", yes),
    ("setFocusable", "", nothing),
    ("setFocusTraversalKeysEnabled", "", nothing),
    ("transferFocus", "", nothing),
    ("dispatchEvent", "", |vm, a| super::events::dispatch(vm, a.at(1))),
    ("enableInputMethods", "", nothing),
    ("addNotify", "", nothing),
    ("removeNotify", "", nothing),
    ("isLightweight", "", yes),
    ("isOpaque", "", no),
    ("isDoubleBuffered", "", no),
    ("imageUpdate", "", no),
    ("getPeer", "", null),
];

/// Refuses to put a component into what it holds itself.
fn refuse_loop(vm: &mut Vm, holder: Ref, child: Ref) -> Outcome<()> {
    let mut above = holder;
    while !above.is_null() {
        if above == child {
            return raise(Exc::IllegalArgument, "adding a parent to itself");
        }
        vm.charge(4);
        above = vm.component(above)?.parent;
    }
    Ok(())
}

/// Puts a component into a holder, whose layout gets the constraint.
fn put_in(vm: &mut Vm, holder: Ref, child: Ref, at: i32, constraint: Ref) -> Outcome {
    if child.is_null() {
        return raise(Exc::NullPointer, "");
    }
    refuse_loop(vm, holder, child)?;
    take_out(vm, child)?;
    // What the disc does when it hears of that may have moved either.
    refuse_loop(vm, holder, child)?;
    if !vm.component(child)?.parent.is_null() {
        return raise(Exc::IllegalArgument, "the component was put elsewhere");
    }
    vm.grow(4)?;
    let children = &mut vm.component_mut(holder)?.children;
    match usize::try_from(at) {
        Ok(at) if at <= children.len() => children.insert(at, child),
        Ok(_) => return raise(Exc::IllegalArgument, "illegal position"),
        Err(_) => children.push(child),
    }
    vm.component_mut(child)?.parent = holder;
    layout::added(vm, holder, child, constraint)?;
    paint_if_shown(vm, child)?;
    vm.tell_container(holder, COMPONENT_ADDED, child)?;
    Ok(Value::Ref(child))
}

fn take_out(vm: &mut Vm, child: Ref) -> Outcome<()> {
    let holder = vm.component(child)?.parent;
    if holder.is_null() {
        return Ok(());
    }
    uncover(vm, child)?;
    layout::removed(vm, holder, child)?;
    if vm.component(child)?.parent != holder {
        // A layout of the disc put it elsewhere.
        return Ok(());
    }
    vm.component_mut(holder)?.children.retain(|other| *other != child);
    vm.component_mut(child)?.parent = Ref::NULL;
    vm.tell_container(holder, COMPONENT_REMOVED, child)
}

pub(super) fn empty(vm: &mut Vm, holder: Ref) -> Outcome<()> {
    for child in vm.component(holder)?.children.clone() {
        if vm.component(child)?.parent == holder {
            take_out(vm, child)?;
        }
    }
    Ok(())
}

fn child(vm: &Vm, holder: Ref, at: i32) -> Outcome<Ref> {
    match usize::try_from(at).ok().and_then(|at| vm.component(holder).ok()?.children.get(at).copied()) {
        Some(child) => Ok(child),
        None => raise(Exc::ArrayIndex, format!("no such child: {at}")),
    }
}

pub(super) fn child_at(vm: &Vm, r: Ref, x: i32, y: i32) -> Outcome<Ref> {
    for child in &vm.component(r)?.children {
        let component = vm.component(*child)?;
        if component.visible && !component.bounds.meet(&Rect::new(x, y, 1, 1)).is_empty() {
            return Ok(*child);
        }
    }
    Ok(r)
}

const CONTAINER: &[(&str, &str, NativeFn)] = &[
    ("<init>", "()", nothing),
    ("add", "(Ljava/awt/Component;)", |vm, a| put_in(vm, a.this(), a.at(1), -1, Ref::NULL)),
    ("add", "(Ljava/awt/Component;I)", |vm, a| put_in(vm, a.this(), a.at(1), a.int(2), Ref::NULL)),
    ("add", "(Ljava/lang/String;Ljava/awt/Component;)", |vm, a| put_in(vm, a.this(), a.at(2), -1, a.at(1))),
    ("add", "(Ljava/awt/Component;Ljava/lang/Object;)", |vm, a| {
        put_in(vm, a.this(), a.at(1), -1, a.at(2))?;
        Ok(Value::Nothing)
    }),
    ("add", "(Ljava/awt/Component;Ljava/lang/Object;I)", |vm, a| {
        put_in(vm, a.this(), a.at(1), a.int(3), a.at(2))?;
        Ok(Value::Nothing)
    }),
    ("remove", "(I)", |vm, a| {
        let child = child(vm, a.this(), a.int(1))?;
        take_out(vm, child).map(|()| Value::Nothing)
    }),
    ("remove", "", |vm, a| {
        if !a.at(1).is_null() && vm.component(a.at(1))?.parent == a.this() {
            take_out(vm, a.at(1))?;
        }
        Ok(Value::Nothing)
    }),
    ("removeAll", "", |vm, a| empty(vm, a.this()).map(|()| Value::Nothing)),
    ("getComponent", "", |vm, a| child(vm, a.this(), a.int(1)).map(Value::Ref)),
    ("getComponentCount", "", |vm, a| Ok(Value::Int(vm.component(a.this())?.children.len() as i32))),
    ("getComponents", "", |vm, a| {
        let children = vm.component(a.this())?.children.clone();
        object_array(vm, "java/awt/Component", children).map(Value::Ref)
    }),
    ("getComponentAt", "(II)", |vm, a| child_at(vm, a.this(), a.int(1), a.int(2)).map(Value::Ref)),
    ("isAncestorOf", "", |vm, a| {
        let mut at = a.at(1);
        while !at.is_null() {
            at = vm.component(at)?.parent;
            vm.charge(4);
            if at == a.this() {
                return Ok(Value::Int(1));
            }
        }
        Ok(Value::Int(0))
    }),
    ("getInsets", "", |vm, _| vm.make("java/awt/Insets", &[]).map(Value::Ref)),
    ("paintComponents", "", nothing),
];

/// Constructors that take a place.
const PLACED: &[(&str, &str, NativeFn)] = &[("<init>", "()", nothing), ("<init>", "(IIII)", |vm, a| set_bounds(vm, a.this(), rect(a, 1)))];

const WINDOW: &[(&str, &str, NativeFn)] = &[
    ("<init>", "", |vm, a| {
        let border = vm.make("java/awt/BorderLayout", &[])?;
        layout::set_layout(vm, a.this(), border).map(|()| Value::Nothing)
    }),
    ("pack", "", |vm, a| {
        let Value::Ref(size) = vm.call(a.this(), "getPreferredSize", "()Ljava/awt/Dimension;", &[])? else { return Ok(Value::Nothing) };
        let (place, size) = (bounds(vm, a)?, rect_of(vm, size));
        set_bounds(vm, a.this(), Rect::new(place.x, place.y, size.width, size.height))?;
        layout::validate(vm, a.this()).map(|()| Value::Nothing)
    }),
    ("toFront", "", nothing),
    ("toBack", "", nothing),
    ("dispose", "", |vm, a| close(vm, a.this()).map(|()| Value::Nothing)),
    ("getFocusOwner", "", |vm, a| Ok(Value::Ref(focus_owner(vm, a.this())))),
];

pub(super) const KEY_EVENT: &[(&str, &str, NativeFn)] = &[
    ("<init>", "", |vm, a| set_all(vm, a, 1, &["source", "id", "when", "modifiers", "code", "character"])),
    ("getKeyChar", "", get!("character")),
    ("getKeyCode", "", get!("code")),
    ("setKeyCode", "", set!("code")),
    ("setKeyChar", "", set!("character")),
    ("setModifiers", "", set!("modifiers")),
    ("isActionKey", "", |vm, a| Ok(Value::of(matches!(vm.field_int(a.this(), "code"), 33..=40)))),
    ("getKeyText", "", |vm, a| vm.string(&format!("{}", a.int(0)))),
];

fn has_modifier(vm: &Vm, a: &[Value], bit: i32) -> Outcome {
    Ok(Value::of(vm.field_int(a.this(), "modifiers") & bit != 0))
}

const RECTANGLE: &[(&str, &str, NativeFn)] = &[
    ("<init>", "()", nothing),
    ("<init>", "(IIII)", |vm, a| set_all(vm, a, 1, &["x", "y", "width", "height"])),
    ("<init>", "(II)", |vm, a| set_all(vm, a, 1, &["width", "height"])),
    ("<init>", "(Ljava/awt/Rectangle;)", |vm, a| {
        let area = rect_of(vm, a.at(1));
        set_rect(vm, a.this(), area);
        Ok(Value::Nothing)
    }),
    ("<init>", "(Ljava/awt/Dimension;)", |vm, a| {
        let area = rect_of(vm, a.at(1));
        set_rect(vm, a.this(), area);
        Ok(Value::Nothing)
    }),
    ("<init>", "(Ljava/awt/Point;Ljava/awt/Dimension;)", |vm, a| {
        let (place, size) = (rect_of(vm, a.at(1)), rect_of(vm, a.at(2)));
        set_rect(vm, a.this(), Rect { x: place.x, y: place.y, ..size });
        Ok(Value::Nothing)
    }),
    ("getBounds", "", |vm, a| {
        let area = rect_of(vm, a.this());
        boxed_rect(vm, area).map(Value::Ref)
    }),
    ("setBounds", "(IIII)", |vm, a| set_all(vm, a, 1, &["x", "y", "width", "height"])),
    ("setBounds", "", |vm, a| {
        let area = rect_of(vm, a.at(1));
        set_rect(vm, a.this(), area);
        Ok(Value::Nothing)
    }),
    ("setLocation", "(II)", |vm, a| set_all(vm, a, 1, &["x", "y"])),
    ("setSize", "(II)", |vm, a| set_all(vm, a, 1, &["width", "height"])),
    ("translate", "", |vm, a| {
        let area = rect_of(vm, a.this()).moved(a.int(1), a.int(2));
        set_rect(vm, a.this(), area);
        Ok(Value::Nothing)
    }),
    ("grow", "", |vm, a| {
        let area = rect_of(vm, a.this());
        let (h, v) = (a.int(1), a.int(2));
        let grown = Rect {
            x: area.x.saturating_sub(h),
            y: area.y.saturating_sub(v),
            width: area.width.saturating_add(h.saturating_mul(2)),
            height: area.height.saturating_add(v.saturating_mul(2)),
        };
        set_rect(vm, a.this(), grown);
        Ok(Value::Nothing)
    }),
    ("getLocation", "", |vm, a| {
        let area = rect_of(vm, a.this());
        point(vm, area.x, area.y)
    }),
    ("getSize", "", |vm, a| {
        let area = rect_of(vm, a.this());
        dimension(vm, area.width, area.height)
    }),
    ("getX", "", |vm, a| Ok(Value::Double(rect_of(vm, a.this()).x.into()))),
    ("getY", "", |vm, a| Ok(Value::Double(rect_of(vm, a.this()).y.into()))),
    ("getWidth", "", |vm, a| Ok(Value::Double(rect_of(vm, a.this()).width.into()))),
    ("getHeight", "", |vm, a| Ok(Value::Double(rect_of(vm, a.this()).height.into()))),
    ("isEmpty", "", |vm, a| Ok(Value::of(rect_of(vm, a.this()).is_empty()))),
    ("contains", "(II)", |vm, a| Ok(Value::of(!rect_of(vm, a.this()).meet(&Rect::new(a.int(1), a.int(2), 1, 1)).is_empty()))),
    ("inside", "(II)", |vm, a| Ok(Value::of(!rect_of(vm, a.this()).meet(&Rect::new(a.int(1), a.int(2), 1, 1)).is_empty()))),
    ("contains", "(Ljava/awt/Point;)", |vm, a| {
        let place = rect_of(vm, a.at(1));
        Ok(Value::of(!rect_of(vm, a.this()).meet(&Rect::new(place.x, place.y, 1, 1)).is_empty()))
    }),
    ("contains", "(Ljava/awt/Rectangle;)", |vm, a| {
        let other = rect_of(vm, a.at(1));
        Ok(Value::of(!other.is_empty() && rect_of(vm, a.this()).meet(&other) == other))
    }),
    ("intersects", "", |vm, a| Ok(Value::of(!rect_of(vm, a.this()).meet(&rect_of(vm, a.at(1))).is_empty()))),
    ("intersection", "", |vm, a| {
        let area = rect_of(vm, a.this()).meet(&rect_of(vm, a.at(1)));
        boxed_rect(vm, area).map(Value::Ref)
    }),
    ("union", "", |vm, a| {
        let (one, two) = (rect_of(vm, a.this()), rect_of(vm, a.at(1)));
        let (x, y) = (one.x.min(two.x), one.y.min(two.y));
        let (right, bottom) = (one.right().max(two.right()), one.bottom().max(two.bottom()));
        boxed_rect(vm, Rect::new(x, y, right.saturating_sub(x), bottom.saturating_sub(y))).map(Value::Ref)
    }),
    ("equals", "", value_equals),
    ("hashCode", "", value_hash),
    ("clone", "", |vm, a| {
        let area = rect_of(vm, a.this());
        boxed_rect(vm, area).map(Value::Ref)
    }),
];

pub(super) const NATIVES: Natives = &[
    ("java/awt/Color", COLOR),
    ("java/awt/AlphaComposite", composite!("java/awt/AlphaComposite")),
    ("org/dvb/ui/DVBAlphaComposite", composite!("org/dvb/ui/DVBAlphaComposite")),
    ("java/awt/Font", FONT),
    ("java/awt/FontMetrics", METRICS),
    ("java/awt/font/LineMetrics", LINE_METRICS),
    ("org/dvb/ui/FontFactory", FONT_FACTORY),
    ("java/awt/Component", COMPONENT),
    ("java/awt/Component", IMAGE_CHECKS),
    ("java/awt/Component", listeners!("addKeyListener", "removeKeyListener", Key)),
    ("java/awt/Component", listeners!("addFocusListener", "removeFocusListener", Focus)),
    ("java/awt/Component", listeners!("addComponentListener", "removeComponentListener", Component)),
    ("java/awt/Component", listeners!("addMouseListener", "removeMouseListener", Mouse)),
    ("java/awt/Component", listeners!("addMouseMotionListener", "removeMouseMotionListener", Mouse)),
    ("java/awt/Container", CONTAINER),
    ("java/awt/Container", listeners!("addContainerListener", "removeContainerListener", Container)),
    ("org/havi/ui/HComponent", PLACED),
    ("org/havi/ui/HContainer", PLACED),
    ("java/awt/Window", WINDOW),
    ("java/awt/Window", listeners!("addWindowListener", "removeWindowListener", Window)),
    ("java/awt/Rectangle", RECTANGLE),
    (
        "java/awt/Dimension",
        &[
            ("<init>", "()", nothing),
            ("<init>", "(II)", |vm, a| set_all(vm, a, 1, &["width", "height"])),
            ("<init>", "", |vm, a| {
                let size = rect_of(vm, a.at(1));
                set_all(vm, &[a.value(0), Value::Int(size.width), Value::Int(size.height)], 1, &["width", "height"])
            }),
            ("setSize", "(II)", |vm, a| set_all(vm, a, 1, &["width", "height"])),
            ("getSize", "", |vm, a| {
                let size = rect_of(vm, a.this());
                dimension(vm, size.width, size.height)
            }),
            ("getWidth", "", |vm, a| Ok(Value::Double(vm.field_int(a.this(), "width").into()))),
            ("getHeight", "", |vm, a| Ok(Value::Double(vm.field_int(a.this(), "height").into()))),
            ("equals", "", value_equals),
            ("hashCode", "", value_hash),
        ],
    ),
    (
        "java/awt/Point",
        &[
            ("<init>", "()", nothing),
            ("<init>", "(II)", |vm, a| set_all(vm, a, 1, &["x", "y"])),
            ("<init>", "", |vm, a| {
                let place = rect_of(vm, a.at(1));
                set_all(vm, &[a.value(0), Value::Int(place.x), Value::Int(place.y)], 1, &["x", "y"])
            }),
            ("setLocation", "(II)", |vm, a| set_all(vm, a, 1, &["x", "y"])),
            ("move", "", |vm, a| set_all(vm, a, 1, &["x", "y"])),
            ("translate", "", |vm, a| {
                let place = rect_of(vm, a.this()).moved(a.int(1), a.int(2));
                set_all(vm, &[a.value(0), Value::Int(place.x), Value::Int(place.y)], 1, &["x", "y"])
            }),
            ("equals", "", value_equals),
            ("hashCode", "", value_hash),
        ],
    ),
    ("java/awt/Insets", &[("<init>", "", |vm, a| set_all(vm, a, 1, &["top", "left", "bottom", "right"])), ("equals", "", value_equals)]),
    ("java/awt/Cursor", &[("<init>", "", set!("kind")), ("getType", "", get!("kind")), ("getDefaultCursor", "", |vm, _| vm.single("java/awt/Cursor"))]),
    (
        "java/awt/GraphicsEnvironment",
        &[
            ("getLocalGraphicsEnvironment", "", |vm, _| vm.single("java/awt/GraphicsEnvironment")),
            ("getAvailableFontFamilyNames", "", |vm, _| super::lang::strings(vm, &["Dialog".to_string()]).map(Value::Ref)),
        ],
    ),
    (
        "java/awt/GraphicsConfiguration",
        &[
            ("createCompatibleImage", "", |vm, a| blank_image(vm, "java/awt/image/BufferedImage", a.int(1), a.int(2))),
            ("getBounds", "", |vm, _| {
                let (width, height) = vm.player.object.size();
                boxed_rect(vm, Rect::new(0, 0, width, height)).map(Value::Ref)
            }),
        ],
    ),
    ("java/awt/AWTEvent", &[("<init>", "(Ljava/lang/Object;I)", |vm, a| set_all(vm, a, 1, &["source", "id"])), ("getID", "", get!("id"))]),
    ("java/awt/event/ComponentEvent", &[("<init>", "", |vm, a| set_all(vm, a, 1, &["source", "id"])), ("getComponent", "", get!("source"))]),
    (
        "java/awt/event/ContainerEvent",
        &[("<init>", "", |vm, a| set_all(vm, a, 1, &["source", "id", "child"])), ("getContainer", "", get!("source")), ("getChild", "", get!("child"))],
    ),
    ("java/awt/event/WindowEvent", &[("getWindow", "", get!("source"))]),
    (
        "java/awt/event/InputEvent",
        &[
            ("consume", "", |vm, a| {
                vm.set_field(a.this(), "consumed", Value::Int(1));
                Ok(Value::Nothing)
            }),
            ("isConsumed", "", get!("consumed")),
            ("getModifiers", "", get!("modifiers")),
            ("getWhen", "", get!("when")),
            ("isShiftDown", "", |vm, a| has_modifier(vm, a, 1)),
            ("isControlDown", "", |vm, a| has_modifier(vm, a, 2)),
            ("isMetaDown", "", |vm, a| has_modifier(vm, a, 4)),
            ("isAltDown", "", |vm, a| has_modifier(vm, a, 8)),
        ],
    ),
    ("java/awt/event/KeyEvent", KEY_EVENT),
    (
        "java/awt/event/MouseEvent",
        &[
            ("<init>", "", |vm, a| set_all(vm, a, 1, &["source", "id", "when", "modifiers", "x", "y"])),
            ("getX", "", get!("x")),
            ("getY", "", get!("y")),
            ("getPoint", "", |vm, a| {
                let place = rect_of(vm, a.this());
                point(vm, place.x, place.y)
            }),
            ("getClickCount", "", |_, _| Ok(Value::Int(1))),
            ("isPopupTrigger", "", no),
        ],
    ),
    (
        "java/awt/event/ActionEvent",
        &[
            ("<init>", "", |vm, a| set_all(vm, a, 1, &["source", "id", "command"])),
            ("getActionCommand", "", get!("command")),
            ("getModifiers", "", |_, _| Ok(Value::Int(0))),
        ],
    ),
];

macro_rules! colors {
    ($($name:literal, $upper:literal: $value:literal;)*) => {
        &[$(($name, |vm: &mut Vm, _: &[Value]| color(vm, $value | 0xff << 24)), ($upper, |vm: &mut Vm, _: &[Value]| color(vm, $value | 0xff << 24)),)*]
    };
}

fn fixed_composite(vm: &mut Vm, class: &str, rule: i32) -> Outcome {
    composite_of(vm, class, rule, 1.0)
}

macro_rules! composites {
    ($class:literal) => {
        &[
            ("Clear", |vm, _| fixed_composite(vm, $class, 1)),
            ("Src", |vm, _| fixed_composite(vm, $class, 2)),
            ("SrcOver", |vm, _| fixed_composite(vm, $class, 3)),
            ("DstOver", |vm, _| fixed_composite(vm, $class, 4)),
            ("SrcIn", |vm, _| fixed_composite(vm, $class, 5)),
            ("DstIn", |vm, _| fixed_composite(vm, $class, 6)),
            ("SrcOut", |vm, _| fixed_composite(vm, $class, 7)),
            ("DstOut", |vm, _| fixed_composite(vm, $class, 8)),
        ]
    };
}

pub(super) const STATICS: Statics = &[
    (
        "java/awt/Color",
        colors! {
            "black", "BLACK": 0x00_0000;
            "blue", "BLUE": 0x00_00ff;
            "cyan", "CYAN": 0x00_ffff;
            "darkGray", "DARK_GRAY": 0x40_4040;
            "gray", "GRAY": 0x80_8080;
            "green", "GREEN": 0x00_ff00;
            "lightGray", "LIGHT_GRAY": 0xc0_c0c0;
            "magenta", "MAGENTA": 0xff_00ff;
            "orange", "ORANGE": 0xff_c800;
            "pink", "PINK": 0xff_afaf;
            "red", "RED": 0xff_0000;
            "white", "WHITE": 0xff_ffff;
            "yellow", "YELLOW": 0xff_ff00;
        },
    ),
    ("java/awt/AlphaComposite", composites!("java/awt/AlphaComposite")),
    ("org/dvb/ui/DVBAlphaComposite", composites!("org/dvb/ui/DVBAlphaComposite")),
];
