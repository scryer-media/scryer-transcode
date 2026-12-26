//! The layout managers of `java.awt`, and when a container is laid out.
//!
//! A manager is called as disc code would call it, so one that a disc brings
//! or overrides runs in place of the ones here. A container without a
//! manager leaves what it holds where it is.

use super::awt::{component_size, dimension, get, set, set_all, set_bounds};
use super::draw::narrow;
use super::lang::clone_object;
use super::{NativeFn, Natives, nothing};
use crate::draw::{Placing, Side};
use crate::record::Rect;
use crate::vm::Vm;
use crate::vm::flow::{Exc, Outcome, Then, raise};
use crate::vm::heap::Payload;
use crate::vm::value::{Arguments, Ref, Value};

/// How deep containers in containers are asked for their size. One further
/// down has the size it was given.
const DEEPEST: u32 = 64;

const OF_CONTAINER: &str = "(Ljava/awt/Container;)V";

/// The size of a component a layout asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Measure {
    Preferred,
    Minimum,
}

impl Measure {
    fn of_component(self) -> &'static str {
        match self {
            Measure::Preferred => "getPreferredSize",
            Measure::Minimum => "getMinimumSize",
        }
    }

    fn of_layout(self) -> &'static str {
        match self {
            Measure::Preferred => "preferredLayoutSize",
            Measure::Minimum => "minimumLayoutSize",
        }
    }
}

/// A width and a height. Sums of what a disc gives need more than 32 bits.
type Size = (i64, i64);

fn measured(vm: &mut Vm, r: Ref, measure: Measure) -> Outcome<Size> {
    if vm.measuring >= DEEPEST {
        let bounds = vm.component(r)?.bounds;
        return Ok((bounds.width.into(), bounds.height.into()));
    }
    vm.charge(8);
    vm.measuring += 1;
    let answer = vm.call(r, measure.of_component(), "()Ljava/awt/Dimension;", &[]);
    vm.measuring -= 1;
    match answer? {
        Value::Ref(size) if !size.is_null() => Ok((vm.field_int(size, "width").into(), vm.field_int(size, "height").into())),
        _ => raise(Exc::NullPointer, "no size"),
    }
}

/// The part of a container its layout may use.
#[derive(Clone, Copy)]
struct Room {
    left: i64,
    top: i64,
    right: i64,
    bottom: i64,
}

impl Room {
    fn of(vm: &mut Vm, holder: Ref) -> Outcome<Room> {
        let bounds = vm.component(holder)?.bounds;
        let [top, left, bottom, right] = insets(vm, holder)?;
        Ok(Room { left, top, right: i64::from(bounds.width) - right, bottom: i64::from(bounds.height) - bottom })
    }

    fn width(&self) -> i64 {
        self.right - self.left
    }

    fn height(&self) -> i64 {
        self.bottom - self.top
    }
}

/// The insets of a container: top, left, bottom and right. Only disc code
/// has any.
fn insets(vm: &mut Vm, holder: Ref) -> Outcome<[i64; 4]> {
    const INSETS: &str = "()Ljava/awt/Insets;";
    if vm.disc_method(holder, "getInsets", INSETS)?.is_none() {
        return Ok([0; 4]);
    }
    match vm.call(holder, "getInsets", INSETS, &[])? {
        Value::Ref(r) if !r.is_null() => Ok(["top", "left", "bottom", "right"].map(|side| vm.field_int(r, side).into())),
        _ => raise(Exc::NullPointer, "no insets"),
    }
}

/// A size with the insets of a container around it.
fn with_insets(vm: &mut Vm, holder: Ref, (width, height): Size) -> Outcome {
    let [top, left, bottom, right] = insets(vm, holder)?;
    dimension(vm, narrow(width + left + right), narrow(height + top + bottom))
}

fn place(vm: &mut Vm, r: Ref, (x, y): (i64, i64), (width, height): Size) -> Outcome<()> {
    let bounds = Rect::new(narrow(x), narrow(y), narrow(width), narrow(height));
    if vm.disc_method(r, "setBounds", "(IIII)V")?.is_some() {
        vm.call(r, "setBounds", "(IIII)V", &[bounds.x, bounds.y, bounds.width, bounds.height].map(Value::Int))?;
        return Ok(());
    }
    set_bounds(vm, r, bounds).map(|_| ())
}

fn gaps(vm: &Vm, layout: Ref) -> (i64, i64) {
    (vm.field_int(layout, "hgap").into(), vm.field_int(layout, "vgap").into())
}

/// The visible components of a container.
fn seen_in(vm: &mut Vm, holder: Ref) -> Outcome<Vec<Ref>> {
    let children = &vm.component(holder)?.children;
    let seen: Vec<Ref> = children.iter().copied().filter(|child| vm.component(*child).is_ok_and(|child| child.visible)).collect();
    vm.charge(seen.len());
    Ok(seen)
}

// ----- when a container is laid out -----

/// Marks a component and all that holds it as in need of a layout.
pub(super) fn invalidate(vm: &mut Vm, r: Ref) -> Outcome<()> {
    vm.component_mut(r)?.valid = false;
    let mut at = vm.component(r)?.parent;
    while !at.is_null() {
        vm.charge(1);
        let holder = vm.component_mut(at)?;
        if !holder.valid {
            break;
        }
        holder.valid = false;
        at = holder.parent;
    }
    Ok(())
}

/// Lays out a component and what it holds, where something changed since.
pub(super) fn validate(vm: &mut Vm, r: Ref) -> Outcome<()> {
    let mut waiting = vec![r];
    while let Some(r) = waiting.pop() {
        vm.charge(4);
        if vm.component(r)?.valid {
            continue;
        }
        if vm.is_instance(r, "java/awt/Container") {
            vm.call(r, "doLayout", "()V", &[])?;
            waiting.extend(vm.component(r)?.children.iter().rev());
        }
        vm.component_mut(r)?.valid = true;
    }
    Ok(())
}

/// Tells the layout of a container about a component put into it.
pub(super) fn added(vm: &mut Vm, holder: Ref, child: Ref, constraint: Ref) -> Outcome<()> {
    invalidate(vm, holder)?;
    let layout = vm.component(holder)?.layout;
    if vm.is_instance(layout, "java/awt/LayoutManager2") {
        vm.call(layout, "addLayoutComponent", "(Ljava/awt/Component;Ljava/lang/Object;)V", &[Value::Ref(child), Value::Ref(constraint)])?;
    } else if !layout.is_null() && vm.is_instance(constraint, "java/lang/String") {
        vm.call(layout, "addLayoutComponent", "(Ljava/lang/String;Ljava/awt/Component;)V", &[Value::Ref(constraint), Value::Ref(child)])?;
    }
    Ok(())
}

/// Tells the layout of a container about a component taken out of it.
pub(super) fn removed(vm: &mut Vm, holder: Ref, child: Ref) -> Outcome<()> {
    let layout = vm.component(holder)?.layout;
    if !layout.is_null() {
        vm.call(layout, "removeLayoutComponent", "(Ljava/awt/Component;)V", &[Value::Ref(child)])?;
    }
    // A stack of cards lays out the next one before it returns.
    invalidate(vm, holder)
}

/// A new layout does not know what the container holds already, but for the
/// constraints it was given itself.
pub(super) fn set_layout(vm: &mut Vm, holder: Ref, layout: Ref) -> Outcome<()> {
    let component = vm.component_mut(holder)?;
    if component.layout != layout {
        component.layout = layout;
        let children = component.children.clone();
        vm.charge(children.len());
        for child in children {
            match &mut vm.component_mut(child)?.placing {
                Placing::Unset | Placing::Cell { .. } => {}
                placing @ (Placing::Side(_) | Placing::Card(_)) => *placing = Placing::Unset,
            }
        }
    }
    invalidate(vm, holder)
}

/// The size of a container: its layout knows it.
fn container_size(vm: &mut Vm, a: &[Value], measure: Measure) -> Outcome {
    let layout = vm.component(a.this())?.layout;
    if layout.is_null() {
        return component_size(vm, a);
    }
    Err(vm.tail_call(layout, measure.of_layout(), "(Ljava/awt/Container;)Ljava/awt/Dimension;", &[a.value(0)], Then::Push))
}

fn do_layout(vm: &mut Vm, a: &[Value]) -> Outcome {
    let layout = vm.component(a.this())?.layout;
    if layout.is_null() {
        return Ok(Value::Nothing);
    }
    Err(vm.tail_call(layout, "layoutContainer", OF_CONTAINER, &[a.value(0)], Then::Push))
}

const COMPONENT: &[(&str, &str, NativeFn)] = &[
    ("isValid", "", |vm, a| Ok(Value::of(vm.component(a.this())?.valid))),
    ("validate", "", |vm, a| validate(vm, a.this()).map(|()| Value::Nothing)),
    ("invalidate", "", |vm, a| invalidate(vm, a.this()).map(|()| Value::Nothing)),
    ("doLayout", "", nothing),
];

const CONTAINER: &[(&str, &str, NativeFn)] = &[
    ("doLayout", "", do_layout),
    ("getPreferredSize", "", |vm, a| container_size(vm, a, Measure::Preferred)),
    ("getMinimumSize", "", |vm, a| container_size(vm, a, Measure::Minimum)),
    ("setLayout", "", |vm, a| set_layout(vm, a.this(), a.at(1)).map(|()| Value::Nothing)),
    ("getLayout", "", |vm, a| Ok(Value::Ref(vm.component(a.this())?.layout))),
];

/// Rows that read and set a gap.
macro_rules! gap_rows {
    () => {
        &[("getHgap", "", get!("hgap")), ("setHgap", "", set!("hgap")), ("getVgap", "", get!("vgap")), ("setVgap", "", set!("vgap"))]
    };
}

// ----- in rows -----

/// Where a row that is not full stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Align {
    Left,
    Center,
    Right,
}

impl Align {
    /// The number of `FlowLayout`; text runs from left to right.
    fn of(number: i32) -> Align {
        match number {
            1 => Align::Center,
            2 | 4 => Align::Right,
            _ => Align::Left,
        }
    }
}

fn new_flow(vm: &mut Vm, r: Ref, align: i32, hgap: i32, vgap: i32) -> Outcome {
    set_all(vm, &[Value::Ref(r), Value::Int(align), Value::Int(hgap), Value::Int(vgap)], 1, &["align", "hgap", "vgap"])
}

fn flow_size(vm: &mut Vm, a: &[Value], measure: Measure) -> Outcome {
    let (hgap, vgap) = gaps(vm, a.this());
    let (mut width, mut height) = (0, 0i64);
    for (at, child) in seen_in(vm, a.at(1))?.into_iter().enumerate() {
        let size = measured(vm, child, measure)?;
        width += size.0 + if at > 0 { hgap } else { 0 };
        height = height.max(size.1);
    }
    with_insets(vm, a.at(1), (width + 2 * hgap, height + 2 * vgap))
}

/// One row: each component at half the height that is left over.
fn flow_row(vm: &mut Vm, row: Vec<(Ref, Size)>, left: i64, top: i64, high: i64, hgap: i64) -> Outcome<()> {
    let mut x = left;
    for (child, size) in row {
        place(vm, child, (x, top + (high - size.1) / 2), size)?;
        x += size.0 + hgap;
    }
    Ok(())
}

fn flow(vm: &mut Vm, a: &[Value]) -> Outcome {
    let room = Room::of(vm, a.at(1))?;
    let (hgap, vgap) = gaps(vm, a.this());
    let align = Align::of(vm.field_int(a.this(), "align"));
    let (left, most) = (room.left + hgap, room.width() - 2 * hgap);
    let start = |across: i64| match align {
        Align::Left => left,
        Align::Center => left + (most - across) / 2,
        Align::Right => left + most - across,
    };
    let (mut row, mut across, mut high, mut top) = (Vec::new(), 0, 0i64, room.top + vgap);
    for child in seen_in(vm, a.at(1))? {
        let size = measured(vm, child, Measure::Preferred)?;
        // The gap before a component does not count here, as in Java.
        if across == 0 || across + size.0 <= most {
            across += size.0 + if across > 0 { hgap } else { 0 };
            high = high.max(size.1);
        } else {
            flow_row(vm, std::mem::take(&mut row), start(across), top, high, hgap)?;
            top += high + vgap;
            (across, high) = size;
        }
        row.push((child, size));
    }
    flow_row(vm, row, start(across), top, high, hgap)?;
    Ok(Value::Nothing)
}

/// A panel lays out in rows unless it is made with a layout.
const PANEL: &[(&str, &str, NativeFn)] = &[
    ("<init>", "()", |vm, a| {
        let flow = vm.make("java/awt/FlowLayout", &[("align", Value::Int(1)), ("hgap", Value::Int(5)), ("vgap", Value::Int(5))])?;
        set_layout(vm, a.this(), flow).map(|()| Value::Nothing)
    }),
    ("<init>", "(Ljava/awt/LayoutManager;)", |vm, a| set_layout(vm, a.this(), a.at(1)).map(|()| Value::Nothing)),
];

const FLOW: &[(&str, &str, NativeFn)] = &[
    ("<init>", "()", |vm, a| new_flow(vm, a.this(), 1, 5, 5)),
    ("<init>", "(I)", |vm, a| new_flow(vm, a.this(), a.int(1), 5, 5)),
    ("<init>", "(III)", |vm, a| new_flow(vm, a.this(), a.int(1), a.int(2), a.int(3))),
    ("getAlignment", "", get!("align")),
    ("setAlignment", "", set!("align")),
    ("layoutContainer", "", flow),
    ("preferredLayoutSize", "", |vm, a| flow_size(vm, a, Measure::Preferred)),
    ("minimumLayoutSize", "", |vm, a| flow_size(vm, a, Measure::Minimum)),
    ("addLayoutComponent", "", nothing),
    ("removeLayoutComponent", "", nothing),
];

// ----- at the sides -----

/// The side a constraint of `BorderLayout` names, `None` when it names none.
fn side_named(name: &str) -> Option<Side> {
    Some(match name {
        "North" | "First" => Side::North,
        "South" | "Last" => Side::South,
        "East" | "After" => Side::East,
        "West" | "Before" => Side::West,
        "Center" => Side::Center,
        _ => return None,
    })
}

/// Puts a component at a side. One that was there is not placed any more.
fn put_at(vm: &mut Vm, child: Ref, constraint: Ref) -> Outcome {
    let side = if constraint.is_null() {
        Some(Side::Center)
    } else if vm.is_instance(constraint, "java/lang/String") {
        side_named(&vm.text(constraint)?)
    } else {
        None
    };
    let Some(side) = side else { return raise(Exc::IllegalArgument, "cannot add to layout: unknown constraint") };
    let holder = vm.component(child)?.parent;
    if !holder.is_null() {
        let children = vm.component(holder)?.children.clone();
        vm.charge(children.len());
        for other in children {
            let other = vm.component_mut(other)?;
            if other.placing == Placing::Side(side) {
                other.placing = Placing::Unset;
            }
        }
    }
    vm.component_mut(child)?.placing = Placing::Side(side);
    Ok(Value::Nothing)
}

/// The visible components at the sides, in the order they are placed, which
/// is that of `Side`.
fn at_sides(vm: &mut Vm, holder: Ref) -> Outcome<Vec<(Side, Ref)>> {
    let mut found = Vec::new();
    for child in seen_in(vm, holder)? {
        if let Placing::Side(side) = vm.component(child)?.placing {
            found.push((side, child));
        }
    }
    found.sort_by_key(|(side, _)| *side);
    Ok(found)
}

fn border_size(vm: &mut Vm, a: &[Value], measure: Measure) -> Outcome {
    let (hgap, vgap) = gaps(vm, a.this());
    // Of the row in the middle, and of all.
    let (mut row, mut all) = ((0, 0i64), (0i64, 0));
    for (side, child) in at_sides(vm, a.at(1))? {
        let size = measured(vm, child, measure)?;
        match side {
            Side::North | Side::South => all = (all.0.max(size.0), all.1 + size.1 + vgap),
            Side::East | Side::West => row = (row.0 + size.0 + hgap, row.1.max(size.1)),
            Side::Center => row = (row.0 + size.0, row.1.max(size.1)),
        }
    }
    with_insets(vm, a.at(1), (all.0.max(row.0), all.1 + row.1))
}

fn border(vm: &mut Vm, a: &[Value]) -> Outcome {
    let mut room = Room::of(vm, a.at(1))?;
    let (hgap, vgap) = gaps(vm, a.this());
    for (side, child) in at_sides(vm, a.at(1))? {
        let (width, height) = if side == Side::Center { (0, 0) } else { measured(vm, child, Measure::Preferred)? };
        let (at, size) = match side {
            Side::North => ((room.left, room.top), (room.width(), height)),
            Side::South => ((room.left, room.bottom - height), (room.width(), height)),
            Side::East => ((room.right - width, room.top), (width, room.height())),
            Side::West => ((room.left, room.top), (width, room.height())),
            Side::Center => ((room.left, room.top), (room.width(), room.height())),
        };
        place(vm, child, at, size)?;
        match side {
            Side::North => room.top += height + vgap,
            Side::South => room.bottom -= height + vgap,
            Side::East => room.right -= width + hgap,
            Side::West => room.left += width + hgap,
            Side::Center => {}
        }
    }
    Ok(Value::Nothing)
}

const BORDER: &[(&str, &str, NativeFn)] = &[
    ("<init>", "()", nothing),
    ("<init>", "(II)", |vm, a| set_all(vm, a, 1, &["hgap", "vgap"])),
    ("layoutContainer", "", border),
    ("preferredLayoutSize", "", |vm, a| border_size(vm, a, Measure::Preferred)),
    ("minimumLayoutSize", "", |vm, a| border_size(vm, a, Measure::Minimum)),
    ("addLayoutComponent", "(Ljava/awt/Component;", |vm, a| put_at(vm, a.at(1), a.at(2))),
    ("addLayoutComponent", "(Ljava/lang/String;", |vm, a| put_at(vm, a.at(2), a.at(1))),
    ("removeLayoutComponent", "", |vm, a| {
        vm.component_mut(a.at(1))?.placing = Placing::Unset;
        Ok(Value::Nothing)
    }),
];

// ----- in a grid -----

fn new_grid(vm: &mut Vm, r: Ref, [rows, columns, hgap, vgap]: [i32; 4]) -> Outcome {
    if rows == 0 && columns == 0 {
        return raise(Exc::IllegalArgument, "rows and cols cannot both be zero");
    }
    set_all(vm, &[Value::Ref(r), Value::Int(rows), Value::Int(columns), Value::Int(hgap), Value::Int(vgap)], 1, &["rows", "columns", "hgap", "vgap"])
}

/// Sets the rows or columns. Not both may be left to be counted.
fn set_lines(vm: &mut Vm, a: &[Value], lines: &str, other: &str) -> Outcome {
    if a.int(1) == 0 && vm.field_int(a.this(), other) == 0 {
        return raise(Exc::IllegalArgument, "rows and cols cannot both be zero");
    }
    vm.set_field(a.this(), lines, a.value(1));
    Ok(Value::Nothing)
}

/// How many rows and columns so many components take.
fn grid_lines(vm: &Vm, layout: Ref, count: usize) -> (i64, i64) {
    let (rows, columns) = (i64::from(vm.field_int(layout, "rows")), i64::from(vm.field_int(layout, "columns")).max(1));
    let count = count as i64;
    if rows > 0 { (rows, (count + rows - 1) / rows) } else { ((count + columns - 1) / columns, columns) }
}

fn grid_size(vm: &mut Vm, a: &[Value], measure: Measure) -> Outcome {
    let children = vm.component(a.at(1))?.children.clone();
    let (rows, columns) = grid_lines(vm, a.this(), children.len());
    let (hgap, vgap) = gaps(vm, a.this());
    let (mut width, mut height) = (0i64, 0i64);
    for child in children {
        let size = measured(vm, child, measure)?;
        (width, height) = (width.max(size.0), height.max(size.1));
    }
    let long = |one: i64, lines: i64, gap: i64| (one + gap).saturating_mul(lines).saturating_sub(gap).clamp(i64::from(i32::MIN), i64::from(i32::MAX));
    with_insets(vm, a.at(1), (long(width, columns, hgap), long(height, rows, vgap)))
}

fn grid(vm: &mut Vm, a: &[Value]) -> Outcome {
    let children = vm.component(a.at(1))?.children.clone();
    if children.is_empty() {
        return Ok(Value::Nothing);
    }
    let room = Room::of(vm, a.at(1))?;
    let (rows, columns) = grid_lines(vm, a.this(), children.len());
    let (hgap, vgap) = gaps(vm, a.this());
    // The remainder of the division is left at the right and the bottom.
    let one = |all: i64, lines: i64, gap: i64| all.saturating_sub((lines - 1).saturating_mul(gap)) / lines.max(1);
    let (width, height) = (one(room.width(), columns, hgap), one(room.height(), rows, vgap));
    let start = |first: i64, line: i64, step: i64| first.saturating_add(line.saturating_mul(step));
    for (at, child) in (0i64..).zip(children) {
        let corner = (start(room.left, at % columns.max(1), width + hgap), start(room.top, at / columns.max(1), height + vgap));
        place(vm, child, corner, (width, height))?;
    }
    Ok(Value::Nothing)
}

const GRID: &[(&str, &str, NativeFn)] = &[
    ("<init>", "()", |vm, a| new_grid(vm, a.this(), [1, 0, 0, 0])),
    ("<init>", "(II)", |vm, a| new_grid(vm, a.this(), [a.int(1), a.int(2), 0, 0])),
    ("<init>", "(IIII)", |vm, a| new_grid(vm, a.this(), [a.int(1), a.int(2), a.int(3), a.int(4)])),
    ("getRows", "", get!("rows")),
    ("getColumns", "", get!("columns")),
    ("setRows", "", |vm, a| set_lines(vm, a, "rows", "columns")),
    ("setColumns", "", |vm, a| set_lines(vm, a, "columns", "rows")),
    ("layoutContainer", "", grid),
    ("preferredLayoutSize", "", |vm, a| grid_size(vm, a, Measure::Preferred)),
    ("minimumLayoutSize", "", |vm, a| grid_size(vm, a, Measure::Minimum)),
    ("addLayoutComponent", "", nothing),
    ("removeLayoutComponent", "", nothing),
];

// ----- as cards -----

/// The longest name a card is found by. One with a longer name is still
/// reached in turn.
const LONGEST_NAME: usize = 1_024;

/// How many cards of a container are found by name.
const MOST_NAMED: usize = 1_000;

/// The card to turn to, in the order of what the container holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Turn {
    First,
    Last,
    Next,
    Previous,
}

/// Shows or hides a card, by the disc's own method when it has one.
fn show_or_hide(vm: &mut Vm, card: Ref, visible: bool) -> Outcome<()> {
    vm.call(card, "setVisible", "(Z)V", &[Value::of(visible)]).map(|_| ())
}

/// Takes in a card. It is hidden when there are others, and takes the place
/// of one with the same name, which can then be reached only in turn.
fn put_card(vm: &mut Vm, child: Ref, constraint: Ref) -> Outcome {
    let name = if constraint.is_null() {
        vm.string("")?
    } else if vm.is_instance(constraint, "java/lang/String") {
        Value::Ref(constraint)
    } else {
        return raise(Exc::IllegalArgument, "cannot add to layout: constraint must be a string");
    };
    let Value::Ref(name) = name else { return Ok(Value::Nothing) };
    let text = vm.units(name)?;
    let holder = vm.component(child)?.parent;
    let children = if holder.is_null() { Vec::new() } else { vm.component(holder)?.children.clone() };
    let mut others = 0;
    for other in children {
        let Placing::Card(held) = vm.component(other)?.placing else { continue };
        if other == child {
            continue;
        }
        others += 1;
        if has_name(vm, held, &text)? {
            vm.component_mut(other)?.placing = Placing::Unset;
        }
    }
    let is_found = text.len() <= LONGEST_NAME && others < MOST_NAMED;
    vm.component_mut(child)?.placing = Placing::Card(if is_found { name } else { Ref::NULL });
    if others > 0 {
        show_or_hide(vm, child, false)?;
    }
    Ok(Value::Nothing)
}

fn has_name(vm: &mut Vm, held: Ref, name: &[u16]) -> Outcome<bool> {
    vm.charge(1);
    if held.is_null() {
        return Ok(false);
    }
    let held = vm.units(held)?;
    vm.charge(held.len() / 64);
    Ok(*held == *name)
}

/// The components of a container this layout is the layout of, and which of
/// them is shown.
fn stack(vm: &mut Vm, layout: Ref, holder: Ref) -> Outcome<(Vec<Ref>, Option<usize>)> {
    let component = vm.component(holder)?;
    if component.layout != layout {
        return raise(Exc::IllegalArgument, "wrong parent for CardLayout");
    }
    let children = component.children.clone();
    vm.charge(children.len());
    let shown = children.iter().position(|child| vm.component(*child).is_ok_and(|child| child.visible));
    Ok((children, shown))
}

/// Shows a card in place of the one that is shown.
fn reveal(vm: &mut Vm, holder: Ref, before: Option<Ref>, card: Ref) -> Outcome<()> {
    if let Some(before) = before {
        show_or_hide(vm, before, false)?;
    }
    show_or_hide(vm, card, true)?;
    vm.call(holder, "validate", "()V", &[]).map(|_| ())
}

fn turn(vm: &mut Vm, layout: Ref, holder: Ref, turn: Turn) -> Outcome {
    let (children, shown) = stack(vm, layout, holder)?;
    let last = children.len().saturating_sub(1);
    let at = match (turn, shown) {
        (Turn::Last, _) => last,
        (Turn::First, _) | (Turn::Next | Turn::Previous, None) => 0,
        (Turn::Next, Some(at)) if at >= last => 0,
        (Turn::Next, Some(at)) => at + 1,
        (Turn::Previous, Some(at)) => at.checked_sub(1).unwrap_or(last),
    };
    if let Some(card) = children.get(at) {
        reveal(vm, holder, shown.and_then(|at| children.get(at).copied()), *card)?;
    }
    Ok(Value::Nothing)
}

/// Shows the card with a name. A name no card has changes nothing.
fn show_named(vm: &mut Vm, a: &[Value]) -> Outcome {
    let (children, shown) = stack(vm, a.this(), a.at(1))?;
    if a.at(2).is_null() {
        return Ok(Value::Nothing);
    }
    let name = vm.units(a.at(2))?;
    for child in &children {
        let Placing::Card(held) = vm.component(*child)?.placing else { continue };
        if has_name(vm, held, &name)? {
            if !vm.component(*child)?.visible {
                reveal(vm, a.at(1), shown.and_then(|at| children.get(at).copied()), *child)?;
            }
            break;
        }
    }
    Ok(Value::Nothing)
}

/// Forgets a card. When it was the one shown, the next one is.
fn forget_card(vm: &mut Vm, a: &[Value]) -> Outcome {
    let card = vm.component_mut(a.at(1))?;
    let (holder, is_shown) = (card.parent, card.visible);
    let Placing::Card(_) = card.placing else { return Ok(Value::Nothing) };
    card.placing = Placing::Unset;
    if is_shown && !holder.is_null() && vm.component(holder)?.layout == a.this() {
        turn(vm, a.this(), holder, Turn::Next)?;
    }
    Ok(Value::Nothing)
}

/// The size that is enough for each card, the hidden ones too.
fn cards_size(vm: &mut Vm, a: &[Value], measure: Measure) -> Outcome {
    let (hgap, vgap) = gaps(vm, a.this());
    let (mut width, mut height) = (0i64, 0i64);
    for child in vm.component(a.at(1))?.children.clone() {
        let size = measured(vm, child, measure)?;
        (width, height) = (width.max(size.0), height.max(size.1));
    }
    with_insets(vm, a.at(1), (width + 2 * hgap, height + 2 * vgap))
}

/// The card that is shown gets all the room. The others get theirs when
/// they are shown.
fn cards(vm: &mut Vm, a: &[Value]) -> Outcome {
    let room = Room::of(vm, a.at(1))?;
    let (hgap, vgap) = gaps(vm, a.this());
    for child in seen_in(vm, a.at(1))? {
        place(vm, child, (room.left + hgap, room.top + vgap), (room.width() - 2 * hgap, room.height() - 2 * vgap))?;
    }
    Ok(Value::Nothing)
}

const CARDS: &[(&str, &str, NativeFn)] = &[
    ("<init>", "()", nothing),
    ("<init>", "(II)", |vm, a| set_all(vm, a, 1, &["hgap", "vgap"])),
    ("first", "", |vm, a| turn(vm, a.this(), a.at(1), Turn::First)),
    ("last", "", |vm, a| turn(vm, a.this(), a.at(1), Turn::Last)),
    ("next", "", |vm, a| turn(vm, a.this(), a.at(1), Turn::Next)),
    ("previous", "", |vm, a| turn(vm, a.this(), a.at(1), Turn::Previous)),
    ("show", "", show_named),
    ("layoutContainer", "", cards),
    ("preferredLayoutSize", "", |vm, a| cards_size(vm, a, Measure::Preferred)),
    ("minimumLayoutSize", "", |vm, a| cards_size(vm, a, Measure::Minimum)),
    ("addLayoutComponent", "(Ljava/awt/Component;", |vm, a| put_card(vm, a.at(1), a.at(2))),
    ("addLayoutComponent", "(Ljava/lang/String;", |vm, a| put_card(vm, a.at(2), a.at(1))),
    ("removeLayoutComponent", "", forget_card),
];

// ----- in the cells of a grid bag -----

/// The most columns and the most rows. What reaches past them keeps the
/// bounds it has, and counts for nothing in the sizes.
const MOST_LINES: usize = 512;

/// The end of the cells a component stands at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stand {
    Start,
    Middle,
    End,
}

impl Stand {
    /// The numbers of `GridBagConstraints.anchor`, across and down; text
    /// runs from left to right.
    fn of(anchor: i32) -> Option<(Stand, Stand)> {
        Some(match anchor {
            10 => (Stand::Middle, Stand::Middle),
            11 | 19 => (Stand::Middle, Stand::Start),
            12 | 24 => (Stand::End, Stand::Start),
            13 | 22 => (Stand::End, Stand::Middle),
            14 | 26 => (Stand::End, Stand::End),
            15 | 20 => (Stand::Middle, Stand::End),
            16 | 25 => (Stand::Start, Stand::End),
            17 | 21 => (Stand::Start, Stand::Middle),
            18 | 23 => (Stand::Start, Stand::Start),
            _ => return None,
        })
    }

    fn shift(self, spare: i64) -> i64 {
        match self {
            Stand::Start => 0,
            Stand::Middle => spare / 2,
            Stand::End => spare,
        }
    }
}

/// What the constraints say of one direction, as the disc gave it.
#[derive(Clone, Copy)]
struct Want {
    /// The cell; negative for one that follows from the component before.
    at: i64,
    /// How many cells; 0 for all that are left, -1 for all but the last.
    span: i64,
    weight: f64,
    /// The insets.
    before: i64,
    after: i64,
    /// Added to the size of the component.
    pad: i64,
    fills: bool,
}

#[derive(Clone, Copy)]
struct Cell {
    across: Want,
    down: Want,
    anchor: i32,
}

impl Cell {
    /// What a layout knows of a component; that of new constraints when it
    /// was given none.
    fn of(vm: &Vm, layout: Ref, child: Ref) -> Outcome<Cell> {
        let constraints = match vm.component(child)?.placing {
            Placing::Cell { layout: known, constraints } if known == layout => constraints,
            Placing::Unset | Placing::Side(_) | Placing::Card(_) | Placing::Cell { .. } => {
                let want = Want { at: -1, span: 1, weight: 0.0, before: 0, after: 0, pad: 0, fills: false };
                return Ok(Cell { across: want, down: want, anchor: 10 });
            }
        };
        let int = |name: &str| vm.field_int(constraints, name);
        let weight = |name: &str| if let Value::Double(weight) = vm.field(constraints, name) { weight } else { 0.0 };
        let inset = |name: &str| i64::from(vm.field_int(vm.field_ref(constraints, "insets"), name));
        let (fills_width, fills_height) = match int("fill") {
            1 => (true, true),
            2 => (true, false),
            3 => (false, true),
            _ => (false, false),
        };
        let across = Want {
            at: int("gridx").into(),
            span: int("gridwidth").into(),
            weight: weight("weightx"),
            before: inset("left"),
            after: inset("right"),
            pad: int("ipadx").into(),
            fills: fills_width,
        };
        let down = Want {
            at: int("gridy").into(),
            span: int("gridheight").into(),
            weight: weight("weighty"),
            before: inset("top"),
            after: inset("bottom"),
            pad: int("ipady").into(),
            fills: fills_height,
        };
        Ok(Cell { across, down, anchor: int("anchor") })
    }
}

/// Cells next to each other in one direction, all of them on the grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Span {
    at: usize,
    cells: usize,
}

impl Span {
    /// `None` when the grid does not have them all.
    fn new(at: i64, cells: i64) -> Option<Span> {
        let (at, cells) = (usize::try_from(at).ok()?, usize::try_from(cells).ok()?);
        (at.checked_add(cells)? <= MOST_LINES).then_some(Span { at, cells })
    }

    fn end(self) -> usize {
        self.at + self.cells
    }

    fn of<T>(self, lines: &mut [T]) -> &mut [T] {
        lines.get_mut(self.at..self.end()).unwrap_or_default()
    }
}

/// Where a component without a cell of its own goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Run {
    Start,
    Row(i64),
    Column(i64),
}

/// Gives each component its cells, in the order they were added.
struct Walk {
    run: Run,
    /// The first free column of each row, and the first free row of each
    /// column.
    right: Vec<i64>,
    below: Vec<i64>,
}

impl Walk {
    fn new() -> Walk {
        Walk { run: Run::Start, right: vec![0; MOST_LINES], below: vec![0; MOST_LINES] }
    }

    /// The first line past all that is there already.
    fn past(taken: &mut [i64], at: i64, cells: i64) -> Option<i64> {
        Some(Span::new(at, cells)?.of(taken).iter().copied().max().unwrap_or(0))
    }

    /// The columns and rows of a component. `whole` is the size of the grid,
    /// once it is known; until then a span up to its end counts as one cell.
    fn next(&mut self, cell: &Cell, whole: Option<(usize, usize)>) -> Option<(Span, Span)> {
        let cells = |span: i64, all: Option<usize>, at: i64| match all {
            _ if span > 0 => span,
            Some(all) => (span + all as i64 - at).max(1),
            None => 1,
        };
        let (columns, rows) = (whole.map(|whole| whole.0), whole.map(|whole| whole.1));
        let (mut x, mut y) = (cell.across.at, cell.down.at);
        if x < 0 && y < 0 {
            match self.run {
                Run::Start => y = 0,
                Run::Row(row) => y = row,
                Run::Column(column) => x = column,
            }
        }
        if x < 0 {
            x = (Walk::past(&mut self.right, y, cells(cell.down.span, rows, y))? - x - 1).max(0);
        } else if y < 0 {
            y = (Walk::past(&mut self.below, x, cells(cell.across.span, columns, x))? - y - 1).max(0);
        }
        let across = Span::new(x, cells(cell.across.span, columns, x))?;
        let down = Span::new(y, cells(cell.down.span, rows, y))?;
        across.of(&mut self.below).fill(down.end() as i64);
        down.of(&mut self.right).fill(across.end() as i64);
        match (cell.across.span, cell.down.span, self.run) {
            (0, 0, _) => self.run = Run::Start,
            (_, 0, Run::Start | Run::Column(_)) => self.run = Run::Column(across.end() as i64),
            (0, _, Run::Start | Run::Row(_)) => self.run = Run::Row(down.end() as i64),
            _ => {}
        }
        Some((across, down))
    }
}

/// The columns or the rows of a grid.
struct Lines {
    /// How many there are. There is room for `MOST_LINES`.
    count: usize,
    sizes: Vec<i64>,
    weights: Vec<f64>,
}

impl Lines {
    /// So many lines, or as many as the fields of the layout give sizes to.
    fn new(vm: &Vm, layout: Ref, count: usize, sizes: &str, weights: &str) -> Lines {
        let mut lines = Lines { count, sizes: vec![0; MOST_LINES], weights: vec![0.0; MOST_LINES] };
        if let Ok(Payload::Ints(given)) = vm.payload(vm.field_ref(layout, sizes)) {
            lines.count = lines.count.max(given.len().min(MOST_LINES));
            lines.sizes.iter_mut().zip(given).for_each(|(size, given)| *size = i64::from(*given));
        }
        if let Ok(Payload::Doubles(given)) = vm.payload(vm.field_ref(layout, weights)) {
            lines.weights.iter_mut().zip(given).for_each(|(weight, given)| *weight = *given);
        }
        lines
    }

    fn total(&self) -> i64 {
        self.sizes.iter().take(self.count).sum()
    }

    /// Makes the lines of a component as heavy and as wide as it asks for,
    /// more of it where the weight is.
    fn fit(&mut self, span: Span, weight: f64, size: i64) {
        let (weights, sizes) = (span.of(&mut self.weights), span.of(&mut self.sizes));
        let mut heavier = weights.iter().fold(weight, |left, weight| left - weight);
        if heavier > 0.0 {
            let mut all: f64 = weights.iter().sum();
            if all > 0.0 {
                for weight in weights.iter_mut() {
                    let (before, more) = (*weight, *weight * heavier / all);
                    *weight += more;
                    heavier -= more;
                    all -= before;
                }
            }
            if let Some(last) = weights.last_mut() {
                *last += heavier;
            }
        }
        let mut wider = size - sizes.iter().sum::<i64>();
        if wider > 0 {
            let mut all: f64 = weights.iter().sum();
            if all > 0.0 {
                for (size, weight) in sizes.iter_mut().zip(weights.iter()) {
                    let more = i64::from((weight * wider as f64 / all) as i32);
                    *size += more;
                    wider -= more;
                    all -= weight;
                }
            }
            if let Some(last) = sizes.last_mut() {
                *last += wider;
            }
        }
    }

    /// Shares out the room that is left or missing by weight. What is left
    /// then is half of it before the first line.
    fn fill(&mut self, room: i64) -> i64 {
        let spare = room - self.total();
        let all: f64 = self.weights.iter().take(self.count).sum();
        if spare != 0 && all > 0.0 {
            for (size, weight) in self.sizes.iter_mut().zip(&self.weights).take(self.count) {
                let more = i64::from((spare as f64 * weight / all) as i32);
                *size = (*size + more).max(0);
            }
        }
        (room - self.total()) / 2
    }

    /// Where a component stands in its lines, and how long it is.
    fn stand(&self, first: i64, span: Span, want: &Want, own: i64, stand: Stand) -> (i64, i64) {
        let start: i64 = self.sizes.iter().take(span.at).sum();
        let all: i64 = self.sizes.iter().skip(span.at).take(span.cells).sum();
        let room = all - want.before - want.after;
        let own = own + want.pad;
        let (spare, size) = if !want.fills && room > own { (room - own, own) } else { (0, room) };
        let at = first + start + want.before + stand.shift(spare);
        // Nothing starts outside of the container.
        if at < 0 { (0, size + at) } else { (at, size) }
    }
}

/// A component with its cells.
struct Bagged {
    child: Ref,
    cell: Cell,
    across: Span,
    down: Span,
    size: Size,
}

/// The cells of the visible components and the sizes of the lines.
fn bag(vm: &mut Vm, layout: Ref, holder: Ref, measure: Measure) -> Outcome<(Vec<Bagged>, Lines, Lines)> {
    let mut walk = Walk::new();
    let mut found = Vec::new();
    let (mut width, mut height) = (0, 0);
    for child in seen_in(vm, holder)? {
        let cell = Cell::of(vm, layout, child)?;
        if let Some((across, down)) = walk.next(&cell, None) {
            vm.charge(across.cells + down.cells);
            (width, height) = (width.max(across.end()), height.max(down.end()));
            found.push((child, cell));
        }
    }
    let mut columns = Lines::new(vm, layout, width, "columnWidths", "columnWeights");
    let mut rows = Lines::new(vm, layout, height, "rowHeights", "rowWeights");
    let mut walk = Walk::new();
    let mut bagged = Vec::new();
    for (child, cell) in found {
        let Some((across, down)) = walk.next(&cell, Some((columns.count, rows.count))) else { continue };
        let size = measured(vm, child, measure)?;
        vm.charge(4 * (across.cells + down.cells));
        bagged.push(Bagged { child, cell, across, down, size });
    }
    // The components of the fewest cells say first what they need.
    bagged.sort_by_key(|one| one.across.cells);
    for Bagged { cell: Cell { across: want, .. }, across, size, .. } in &bagged {
        columns.fit(*across, want.weight, size.0 + want.pad + want.before + want.after);
    }
    bagged.sort_by_key(|one| one.down.cells);
    for Bagged { cell: Cell { down: want, .. }, down, size, .. } in &bagged {
        rows.fit(*down, want.weight, size.1 + want.pad + want.before + want.after);
    }
    Ok((bagged, columns, rows))
}

fn bag_size(vm: &mut Vm, a: &[Value], measure: Measure) -> Outcome {
    let (_, columns, rows) = bag(vm, a.this(), a.at(1), measure)?;
    with_insets(vm, a.at(1), (columns.total(), rows.total()))
}

fn lay_out_bag(vm: &mut Vm, a: &[Value]) -> Outcome {
    let room = Room::of(vm, a.at(1))?;
    let (mut bagged, mut columns, mut rows) = bag(vm, a.this(), a.at(1), Measure::Preferred)?;
    if room.width() < columns.total() || room.height() < rows.total() {
        (bagged, columns, rows) = bag(vm, a.this(), a.at(1), Measure::Minimum)?;
    }
    let left = room.left + columns.fill(room.width());
    let top = room.top + rows.fill(room.height());
    for Bagged { child, cell, across, down, size } in bagged {
        let Some((beside, above)) = Stand::of(cell.anchor) else { return raise(Exc::IllegalArgument, "illegal anchor value") };
        vm.charge(across.end() + down.end());
        let (x, width) = columns.stand(left, across, &cell.across, size.0, beside);
        let (y, height) = rows.stand(top, down, &cell.down, size.1, above);
        if width <= 0 || height <= 0 {
            place(vm, child, (0, 0), (0, 0))?;
        } else {
            place(vm, child, (x, y), (width, height))?;
        }
    }
    Ok(Value::Nothing)
}

/// Keeps a copy of the constraints: a disc uses one object for all its
/// components.
fn constrain(vm: &mut Vm, layout: Ref, child: Ref, constraints: Ref) -> Outcome {
    let copy = vm.call(constraints, "clone", "()Ljava/lang/Object;", &[])?;
    match copy {
        Value::Ref(copy) if vm.is_instance(copy, "java/awt/GridBagConstraints") => {
            vm.component_mut(child)?.placing = Placing::Cell { layout, constraints: copy };
            Ok(Value::Nothing)
        }
        _ => raise(Exc::ClassCast, "not a GridBagConstraints"),
    }
}

/// A copy of the constraints of a component. One without any gets those of
/// new constraints.
fn constraints_of(vm: &mut Vm, a: &[Value]) -> Outcome {
    if let Placing::Cell { layout, constraints } = vm.component(a.at(1))?.placing
        && layout == a.this()
    {
        return vm.call(constraints, "clone", "()Ljava/lang/Object;", &[]);
    }
    let new = vm.make("java/awt/GridBagConstraints", &[])?;
    new_constraints(vm, &[Value::Ref(new)])?;
    constrain(vm, a.this(), a.at(1), new)?;
    Ok(Value::Ref(new))
}

const GRID_BAG: &[(&str, &str, NativeFn)] = &[
    ("<init>", "", nothing),
    ("setConstraints", "", |vm, a| constrain(vm, a.this(), a.at(1), a.at(2))),
    ("getConstraints", "", constraints_of),
    ("layoutContainer", "", lay_out_bag),
    ("preferredLayoutSize", "", |vm, a| bag_size(vm, a, Measure::Preferred)),
    ("minimumLayoutSize", "", |vm, a| bag_size(vm, a, Measure::Minimum)),
    ("addLayoutComponent", "(Ljava/awt/Component;", |vm, a| {
        if a.at(2).is_null() {
            // It may have been given its constraints before.
            Ok(Value::Nothing)
        } else if vm.is_instance(a.at(2), "java/awt/GridBagConstraints") {
            constrain(vm, a.this(), a.at(1), a.at(2))
        } else {
            raise(Exc::IllegalArgument, "cannot add to layout: constraints must be a GridBagConstraint")
        }
    }),
    ("addLayoutComponent", "", nothing),
    ("removeLayoutComponent", "", |vm, a| {
        let component = vm.component_mut(a.at(1))?;
        if matches!(component.placing, Placing::Cell { layout, .. } if layout == a.this()) {
            component.placing = Placing::Unset;
        }
        Ok(Value::Nothing)
    }),
];

fn new_constraints(vm: &mut Vm, a: &[Value]) -> Outcome {
    let insets = vm.make("java/awt/Insets", &[])?;
    for (name, number) in [("gridx", -1), ("gridy", -1), ("gridwidth", 1), ("gridheight", 1), ("anchor", 10)] {
        vm.set_field(a.this(), name, Value::Int(number));
    }
    vm.set_field(a.this(), "insets", Value::Ref(insets));
    Ok(Value::Nothing)
}

const CONSTRAINTS: &[(&str, &str, NativeFn)] = &[
    ("<init>", "()", new_constraints),
    ("<init>", "", |vm, a| {
        set_all(vm, a, 1, &["gridx", "gridy", "gridwidth", "gridheight", "weightx", "weighty", "anchor", "fill", "insets", "ipadx", "ipady"])
    }),
    ("clone", "", |vm, a| {
        let copy = clone_object(vm, a)?;
        // The insets are copied too. As in Java there must be some.
        let insets = vm.call(vm.field_ref(a.this(), "insets"), "clone", "()Ljava/lang/Object;", &[])?;
        if let Value::Ref(copy) = copy {
            vm.set_field(copy, "insets", insets);
        }
        Ok(copy)
    }),
];

pub(super) const NATIVES: Natives = &[
    ("java/awt/Component", COMPONENT),
    ("java/awt/Container", CONTAINER),
    ("java/awt/Panel", PANEL),
    ("java/awt/FlowLayout", FLOW),
    ("java/awt/FlowLayout", gap_rows!()),
    ("java/awt/BorderLayout", BORDER),
    ("java/awt/BorderLayout", gap_rows!()),
    ("java/awt/GridLayout", GRID),
    ("java/awt/GridLayout", gap_rows!()),
    ("java/awt/CardLayout", CARDS),
    ("java/awt/CardLayout", gap_rows!()),
    ("java/awt/GridBagLayout", GRID_BAG),
    ("java/awt/GridBagConstraints", CONSTRAINTS),
];
