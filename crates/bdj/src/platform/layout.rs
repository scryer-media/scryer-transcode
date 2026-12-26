//! The layout managers of `java.awt`, and when a container is laid out.
//!
//! A manager is called as disc code would call it, so one that a disc brings
//! or overrides runs in place of the ones here. A container without a
//! manager leaves what it holds where it is.

use super::awt::{component_size, dimension, get, set, set_all, set_bounds};
use super::draw::narrow;
use super::{NativeFn, Natives, nothing};
use crate::draw::Side;
use crate::record::Rect;
use crate::vm::Vm;
use crate::vm::flow::{Exc, Outcome, Then, raise};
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
    invalidate(vm, holder)?;
    let layout = vm.component(holder)?.layout;
    if !layout.is_null() {
        vm.call(layout, "removeLayoutComponent", "(Ljava/awt/Component;)V", &[Value::Ref(child)])?;
    }
    Ok(())
}

/// A new layout does not know what the container holds already.
pub(super) fn set_layout(vm: &mut Vm, holder: Ref, layout: Ref) -> Outcome<()> {
    let component = vm.component_mut(holder)?;
    if component.layout != layout {
        component.layout = layout;
        let children = component.children.clone();
        vm.charge(children.len());
        for child in children {
            vm.component_mut(child)?.side = None;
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
            if other.side == Some(side) {
                other.side = None;
            }
        }
    }
    vm.component_mut(child)?.side = Some(side);
    Ok(Value::Nothing)
}

/// The visible components at the sides, in the order they are placed, which
/// is that of `Side`.
fn at_sides(vm: &mut Vm, holder: Ref) -> Outcome<Vec<(Side, Ref)>> {
    let mut found = Vec::new();
    for child in seen_in(vm, holder)? {
        found.extend(vm.component(child)?.side.map(|side| (side, child)));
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
        vm.component_mut(a.at(1))?.side = None;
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

pub(super) const NATIVES: Natives = &[
    ("java/awt/Component", COMPONENT),
    ("java/awt/Container", CONTAINER),
    ("java/awt/FlowLayout", FLOW),
    ("java/awt/FlowLayout", gap_rows!()),
    ("java/awt/BorderLayout", BORDER),
    ("java/awt/BorderLayout", gap_rows!()),
    ("java/awt/GridLayout", GRID),
    ("java/awt/GridLayout", gap_rows!()),
];
