//! Where the layout managers put things, and when they are asked.

use super::assemble::{ClassBuilder, Code, PUBLIC, disc, op};
use super::events::{create, throws};
use super::{MAIN, SECOND, lifecycle, out, program, run, told};
use crate::draw::Drawn;
use crate::limits::Limits;
use crate::machine::Machine;
use crate::record::{Detail, Rect};
use std::rc::Rc;

const CONTAINER: &str = "java/awt/Container";
const BOX: &str = "sample/Box";
const FLOW: &str = "java/awt/FlowLayout";
const BORDER: &str = "java/awt/BorderLayout";
const GRID: &str = "java/awt/GridLayout";
const CARD: &str = "java/awt/CardLayout";
const BAG: &str = "java/awt/GridBagLayout";
const CONSTRAINTS: &str = "java/awt/GridBagConstraints";
const ADD: &str = "(Ljava/awt/Component;)Ljava/awt/Component;";
/// Where the container under test is kept.
const HOLDER: u8 = 1;

fn boxes() -> (String, Vec<u8>) {
    ClassBuilder::new(BOX, "java/awt/Component").constructor().build()
}

/// Leaves a new object of a class made with numbers on the stack.
fn made(code: &mut Code, class: &str, numbers: &[i32]) {
    code.class(op::NEW, class).op(op::DUP);
    for number in numbers {
        code.int(*number);
    }
    code.call(op::SPECIAL, class, "<init>", &format!("({})V", "I".repeat(numbers.len())));
}

fn size(code: &mut Code, local: u8, (width, height): (i32, i32)) {
    code.local(op::ALOAD, local).int(width).int(height).call(op::VIRTUAL, "java/awt/Component", "setSize", "(II)V");
}

/// A container of a size with a layout.
fn holder(code: &mut Code, wide: (i32, i32), layout: &str, numbers: &[i32]) {
    create(code, CONTAINER);
    code.local(op::ASTORE, HOLDER);
    size(code, HOLDER, wide);
    code.local(op::ALOAD, HOLDER);
    made(code, layout, numbers);
    code.call(op::VIRTUAL, CONTAINER, "setLayout", "(Ljava/awt/LayoutManager;)V");
}

/// Puts a box of a size into the container, at a side if one is named.
fn put(code: &mut Code, local: u8, wide: (i32, i32), side: Option<&str>) {
    create(code, BOX);
    code.local(op::ASTORE, local);
    size(code, local, wide);
    code.local(op::ALOAD, HOLDER).local(op::ALOAD, local);
    match side {
        Some(side) => code.text(side).call(op::VIRTUAL, CONTAINER, "add", "(Ljava/awt/Component;Ljava/lang/Object;)V"),
        None => code.call(op::VIRTUAL, CONTAINER, "add", ADD).op(op::POP),
    };
}

fn validate(code: &mut Code) {
    code.local(op::ALOAD, HOLDER).call(op::VIRTUAL, CONTAINER, "validate", "()V");
}

/// Tells the place and size of a component.
fn tell(code: &mut Code, local: u8) {
    for name in ["getX", "getY", "getWidth", "getHeight"] {
        out(code, local.into(), |code| {
            code.local(op::ALOAD, local).call(op::VIRTUAL, "java/awt/Component", name, "()I");
        });
    }
}

/// Tells the size the container would like, in register 0.
fn tell_size(code: &mut Code, name: &str) {
    for side in ["width", "height"] {
        out(code, 0, |code| {
            code.local(op::ALOAD, HOLDER).call(op::VIRTUAL, CONTAINER, name, "()Ljava/awt/Dimension;");
            code.field(op::GETFIELD, "java/awt/Dimension", side, "I");
        });
    }
}

/// Runs a program and puts together what it told of each component.
fn places(write: impl FnOnce(&mut Code), more: &[(String, Vec<u8>)]) -> Vec<(u16, Vec<i32>)> {
    let mut classes = vec![program(write).build(), boxes()];
    classes.extend_from_slice(more);
    let record = run(&classes);
    assert_eq!(record.missing, []);
    told(&record).chunk_by(|one, other| one.0 == other.0).map(|told| (told[0].0, told.iter().map(|(_, value)| *value).collect())).collect()
}

#[test]
fn a_flow_layout_fills_rows() {
    let flow = |numbers: &'static [i32]| {
        places(
            |code| {
                holder(code, (200, 100), FLOW, numbers);
                put(code, 2, (50, 20), None);
                put(code, 3, (60, 30), None);
                put(code, 4, (100, 10), None);
                tell_size(code, "getPreferredSize");
                validate(code);
                (2..=4).for_each(|local| tell(code, local));
            },
            &[],
        )
    };
    let centred = [(0, vec![230, 40]), (2, vec![42, 10, 50, 20]), (3, vec![97, 5, 60, 30]), (4, vec![50, 40, 100, 10])];
    assert_eq!(flow(&[]), centred);
    let left = [(0, vec![250, 30]), (2, vec![10, 5, 50, 20]), (3, vec![70, 0, 60, 30]), (4, vec![10, 30, 100, 10])];
    assert_eq!(flow(&[0, 10, 0]), left);
    let right = [(0, vec![230, 40]), (2, vec![80, 10, 50, 20]), (3, vec![135, 5, 60, 30]), (4, vec![95, 40, 100, 10])];
    assert_eq!(flow(&[2]), right);
}

#[test]
fn a_border_layout_fills_the_sides_and_then_the_middle() {
    let found = places(
        |code| {
            holder(code, (200, 100), BORDER, &[2, 3]);
            put(code, 2, (50, 60), None);
            put(code, 3, (10, 20), Some("North"));
            put(code, 4, (10, 10), Some("South"));
            put(code, 5, (30, 5), Some("East"));
            put(code, 6, (40, 5), Some("West"));
            tell_size(code, "getPreferredSize");
            validate(code);
            (2..=6).for_each(|local| tell(code, local));
        },
        &[],
    );
    let expected = [
        (0, vec![124, 96]),
        (2, vec![42, 23, 126, 64]),
        (3, vec![0, 0, 200, 20]),
        (4, vec![0, 90, 200, 10]),
        (5, vec![170, 23, 30, 64]),
        (6, vec![0, 23, 40, 64]),
    ];
    assert_eq!(found, expected);
}

#[test]
fn a_border_layout_places_one_component_at_a_side() {
    let found = places(
        |code| {
            holder(code, (200, 100), BORDER, &[]);
            put(code, 2, (10, 10), Some("Center"));
            put(code, 3, (20, 20), Some("Center"));
            throws(code, 7, "java/lang/IllegalArgumentException", |code| put(code, 4, (10, 10), Some("Middle")));
            validate(code);
            (2..=3).for_each(|local| tell(code, local));
        },
        &[],
    );
    assert_eq!(found, [(7, vec![1]), (2, vec![0, 0, 10, 10]), (3, vec![0, 0, 200, 100])]);
}

#[test]
fn a_grid_layout_gives_all_the_same_size() {
    let found = places(
        |code| {
            holder(code, (104, 56), GRID, &[0, 2, 4, 6]);
            put(code, 2, (10, 10), None);
            put(code, 3, (20, 5), None);
            put(code, 4, (5, 30), None);
            tell_size(code, "getPreferredSize");
            validate(code);
            (2..=4).for_each(|local| tell(code, local));
            throws(code, 7, "java/lang/IllegalArgumentException", |code| {
                made(code, GRID, &[0, 0]);
                code.op(op::POP);
            });
            // As many rows and gaps as fit a number.
            holder(code, (104, 56), GRID, &[i32::MAX, i32::MAX, i32::MAX, i32::MAX]);
            put(code, 5, (10, 10), None);
            tell_size(code, "getMinimumSize");
            validate(code);
        },
        &[],
    );
    let expected = [(0, vec![44, 66]), (2, vec![0, 0, 50, 25]), (3, vec![54, 0, 50, 25]), (4, vec![0, 31, 50, 25]), (7, vec![1]), (0, vec![10, i32::MAX])];
    assert_eq!(found, expected);
}

#[test]
fn a_container_without_a_layout_leaves_things_where_they_are() {
    let found = places(
        |code| {
            create(code, CONTAINER);
            code.local(op::ASTORE, HOLDER);
            size(code, HOLDER, (200, 100));
            put(code, 2, (50, 20), None);
            code.local(op::ALOAD, 2).int(7).int(8).call(op::VIRTUAL, "java/awt/Component", "setLocation", "(II)V");
            validate(code);
            tell(code, 2);
            tell_size(code, "getPreferredSize");
        },
        &[],
    );
    assert_eq!(found, [(2, vec![7, 8, 50, 20]), (0, vec![200, 100])]);
}

/// A layout of the disc's own tells 10 when something is put in, 11 when it
/// is taken out, and 12 when it lays out.
#[test]
fn a_layout_of_the_disc_is_asked_only_when_something_changed() {
    const OWN: &str = "sample/Own";
    let mut own = ClassBuilder::new(OWN, "java/lang/Object");
    own.implements("java/awt/LayoutManager2").constructor();
    let methods = [
        (10, "addLayoutComponent", "(Ljava/awt/Component;Ljava/lang/Object;)V"),
        (11, "removeLayoutComponent", "(Ljava/awt/Component;)V"),
        (12, "layoutContainer", "(Ljava/awt/Container;)V"),
    ];
    for (register, name, descriptor) in methods {
        own.method(PUBLIC, name, descriptor, |code| {
            out(code, register, |code| {
                code.int(1);
            });
            code.op(op::RETURN);
        });
    }
    let found = places(
        |code| {
            holder(code, (200, 100), OWN, &[]);
            put(code, 2, (10, 10), None);
            validate(code);
            validate(code);
            out(code, 1, |code| {
                code.local(op::ALOAD, HOLDER).call(op::VIRTUAL, CONTAINER, "isValid", "()Z");
            });
            size(code, 2, (20, 10));
            out(code, 1, |code| {
                code.local(op::ALOAD, HOLDER).call(op::VIRTUAL, CONTAINER, "isValid", "()Z");
            });
            validate(code);
            code.local(op::ALOAD, HOLDER).local(op::ALOAD, 2).call(op::VIRTUAL, CONTAINER, "remove", "(Ljava/awt/Component;)V");
            validate(code);
        },
        &[own.build()],
    );
    assert_eq!(found, [(10, vec![1]), (12, vec![1]), (1, vec![1, 0]), (12, vec![1]), (11, vec![1]), (12, vec![1])]);
}

#[test]
fn containers_that_hold_too_many_others_still_have_a_size() {
    let found = places(
        |code| {
            holder(code, (30, 20), BORDER, &[]);
            code.local(op::ALOAD, HOLDER).local(op::ASTORE, 2);
            for _ in 0..200 {
                code.local(op::ALOAD, HOLDER).local(op::ASTORE, 3);
                holder(code, (30, 20), BORDER, &[]);
                code.local(op::ALOAD, HOLDER).local(op::ALOAD, 3).call(op::VIRTUAL, CONTAINER, "add", ADD).op(op::POP);
            }
            tell_size(code, "getPreferredSize");
            size(code, HOLDER, (300, 200));
            validate(code);
            tell(code, 2);
        },
        &[],
    );
    assert_eq!(found, [(0, vec![30, 20]), (2, vec![0, 0, 300, 200])]);
}

#[test]
fn a_component_a_layout_sized_is_drawn_when_the_scene_shows() {
    const SCENE: &str = "org/havi/ui/HScene";
    let mut class = ClassBuilder::new(MAIN, "java/awt/Component");
    class.implements("javax/tv/xlet/Xlet").constructor();
    lifecycle(&mut class);
    class.method(PUBLIC, "startXlet", "()V", |code| {
        code.call(op::STATIC, "org/havi/ui/HSceneFactory", "getInstance", "()Lorg/havi/ui/HSceneFactory;");
        code.call(op::VIRTUAL, "org/havi/ui/HSceneFactory", "getDefaultHScene", "()Lorg/havi/ui/HScene;").local(op::ASTORE, 1);
        code.local(op::ALOAD, 1);
        made(code, GRID, &[1, 2]);
        code.call(op::VIRTUAL, SCENE, "setLayout", "(Ljava/awt/LayoutManager;)V");
        create(code, BOX);
        code.local(op::ASTORE, 2);
        for local in [2, 0] {
            code.local(op::ALOAD, 1).local(op::ALOAD, local).call(op::VIRTUAL, SCENE, "add", ADD).op(op::POP);
        }
        code.local(op::ALOAD, 1).int(1).call(op::VIRTUAL, SCENE, "setVisible", "(Z)V").op(op::RETURN);
    });
    class.method(PUBLIC, "paint", "(Ljava/awt/Graphics;)V", |code| {
        code.op(op::ALOAD_1).int(0).int(0).int(5_000).int(5_000).call(op::VIRTUAL, "java/awt/Graphics", "fillRect", "(IIII)V").op(op::RETURN);
    });
    let mut machine =
        Machine::start(Rc::new(disc("sample.Main", &[class.build(), boxes()])), Limits::default(), Detail::Everything).expect("a disc that starts");
    machine.run_for(SECOND);
    assert_eq!(machine.record().missing, []);
    let items = machine.vm().player.screen.items();
    let fills: Vec<Rect> = items.iter().filter(|item| matches!(&*item.drawn, Drawn::Fill { .. })).map(|item| item.seen).collect();
    assert_eq!(fills, [Rect::new(960, 0, 960, 1080)]);
}

#[test]
fn a_panel_fills_rows_unless_it_is_made_with_a_layout() {
    const PANEL: &str = "java/awt/Panel";
    let found = places(
        |code| {
            create(code, PANEL);
            code.local(op::ASTORE, HOLDER);
            size(code, HOLDER, (200, 100));
            put(code, 2, (50, 20), None);
            validate(code);
            tell(code, 2);
            code.class(op::NEW, PANEL).op(op::DUP);
            made(code, BORDER, &[]);
            code.call(op::SPECIAL, PANEL, "<init>", "(Ljava/awt/LayoutManager;)V").local(op::ASTORE, HOLDER);
            size(code, HOLDER, (200, 100));
            put(code, 3, (50, 20), None);
            validate(code);
            tell(code, 3);
            // A container of HAVi has no layout of its own.
            create(code, "org/havi/ui/HContainer");
            code.local(op::ASTORE, HOLDER);
            size(code, HOLDER, (200, 100));
            put(code, 4, (50, 20), None);
            validate(code);
            tell(code, 4);
        },
        &[],
    );
    assert_eq!(found, [(2, vec![75, 5, 50, 20]), (3, vec![0, 0, 200, 100]), (4, vec![0, 0, 50, 20])]);
}

/// Leaves the layout of the container on the stack.
fn layout(code: &mut Code) {
    code.local(op::ALOAD, HOLDER).call(op::VIRTUAL, CONTAINER, "getLayout", "()Ljava/awt/LayoutManager;");
}

/// Turns the cards of the container.
fn turn(code: &mut Code, name: &str) {
    layout(code);
    code.local(op::ALOAD, HOLDER).call(op::VIRTUAL, CARD, name, "(Ljava/awt/Container;)V");
}

fn show(code: &mut Code, name: &str) {
    layout(code);
    code.local(op::ALOAD, HOLDER).text(name).call(op::VIRTUAL, CARD, "show", "(Ljava/awt/Container;Ljava/lang/String;)V");
}

/// Tells which components are visible.
fn tell_visible(code: &mut Code, register: i32, locals: &[u8]) {
    for local in locals {
        out(code, register, |code| {
            code.local(op::ALOAD, *local).call(op::VIRTUAL, "java/awt/Component", "isVisible", "()Z");
        });
    }
}

#[test]
fn cards_show_one_at_a_time() {
    let found = places(
        |code| {
            holder(code, (200, 100), CARD, &[10, 5]);
            put(code, 2, (50, 20), Some("one"));
            put(code, 3, (60, 10), Some("two"));
            put(code, 4, (20, 70), Some("three"));
            tell_size(code, "getPreferredSize");
            tell_size(code, "getMinimumSize");
            validate(code);
            (2..=4).for_each(|local| tell(code, local));
            tell_visible(code, 10, &[2, 3, 4]);
            for (register, name) in (11..).zip(["next", "last", "next", "previous", "first"]) {
                turn(code, name);
                tell_visible(code, register, &[2, 3, 4]);
            }
            tell(code, 3);
            show(code, "three");
            tell_visible(code, 16, &[2, 3, 4]);
            tell(code, 4);
            show(code, "four");
            tell_visible(code, 17, &[2, 3, 4]);
            // What is taken out makes way for the next.
            code.local(op::ALOAD, HOLDER).local(op::ALOAD, 4).call(op::VIRTUAL, CONTAINER, "remove", "(Ljava/awt/Component;)V");
            tell_visible(code, 18, &[2, 3]);
        },
        &[],
    );
    let room = vec![10, 5, 180, 90];
    let expected = [
        (0, vec![80, 80, 80, 80]),
        (2, room.clone()),
        (3, vec![0, 0, 60, 10]),
        (4, vec![0, 0, 20, 70]),
        (10, vec![1, 0, 0]),
        (11, vec![0, 1, 0]),
        (12, vec![0, 0, 1]),
        (13, vec![1, 0, 0]),
        (14, vec![0, 0, 1]),
        (15, vec![1, 0, 0]),
        (3, room.clone()),
        (16, vec![0, 0, 1]),
        (4, room),
        (17, vec![0, 0, 1]),
        (18, vec![1, 0]),
    ];
    assert_eq!(found, expected);
}

#[test]
fn a_card_is_found_by_the_last_that_took_its_name() {
    let long = "n".repeat(1_025);
    let found = places(
        |code| {
            holder(code, (200, 100), CARD, &[]);
            put(code, 2, (10, 10), Some("same"));
            put(code, 3, (10, 10), Some("same"));
            put(code, 4, (10, 10), Some(&long));
            put(code, 5, (10, 10), Some(&long[1..]));
            show(code, "same");
            tell_visible(code, 10, &[2, 3, 4, 5]);
            // A name that is too long names nothing.
            show(code, &long);
            tell_visible(code, 11, &[2, 3, 4, 5]);
            turn(code, "next");
            tell_visible(code, 12, &[2, 3, 4, 5]);
            show(code, &long[1..]);
            tell_visible(code, 13, &[2, 3, 4, 5]);
            throws(code, 14, "java/lang/IllegalArgumentException", |code| {
                layout(code);
                create(code, CONTAINER);
                code.call(op::VIRTUAL, CARD, "next", "(Ljava/awt/Container;)V");
            });
            throws(code, 15, "java/lang/IllegalArgumentException", |code| {
                code.local(op::ALOAD, HOLDER);
                create(code, BOX);
                code.local(op::ALOAD, 2).call(op::VIRTUAL, CONTAINER, "add", "(Ljava/awt/Component;Ljava/lang/Object;)V");
            });
        },
        &[],
    );
    let expected = [(10, vec![0, 1, 0, 0]), (11, vec![0, 1, 0, 0]), (12, vec![0, 0, 1, 0]), (13, vec![0, 0, 0, 1]), (14, vec![1]), (15, vec![1])];
    assert_eq!(found, expected);
}

#[test]
fn a_thousand_cards_are_found_by_name() {
    let found = places(
        |code| {
            holder(code, (200, 100), CARD, &[]);
            code.int(0).local(op::ISTORE, 2);
            let (start, end) = (code.place(), code.place());
            code.here(start).local(op::ILOAD, 2).int(1_001).jump(op::IF_ICMPGE, end).local(op::ALOAD, HOLDER);
            create(code, BOX);
            code.local(op::ILOAD, 2).call(op::STATIC, "java/lang/String", "valueOf", "(I)Ljava/lang/String;");
            code.call(op::VIRTUAL, CONTAINER, "add", "(Ljava/awt/Component;Ljava/lang/Object;)V");
            code.local(op::ILOAD, 2).int(1).op(op::IADD).local(op::ISTORE, 2).jump(op::GOTO, start).here(end);
            for (register, name) in [(10, "999"), (11, "1000")] {
                show(code, name);
                for at in [999, 1_000] {
                    out(code, register, |code| {
                        code.local(op::ALOAD, HOLDER).int(at).call(op::VIRTUAL, CONTAINER, "getComponent", "(I)Ljava/awt/Component;");
                        code.call(op::VIRTUAL, "java/awt/Component", "isVisible", "()Z");
                    });
                }
            }
        },
        &[],
    );
    assert_eq!(found, [(10, vec![1, 0]), (11, vec![1, 0])]);
}

/// Where the constraints are kept.
const CELL: u8 = 12;

/// Makes the constraints for the components to come.
fn new_cell(code: &mut Code) {
    create(code, CONSTRAINTS);
    code.local(op::ASTORE, CELL);
}

/// Sets fields of the constraints; those of weights have whole numbers.
fn cell(code: &mut Code, fields: &[(&str, i32)]) {
    const I2D: u8 = 0x87;
    for (name, value) in fields {
        code.local(op::ALOAD, CELL).int(*value);
        if name.starts_with("weight") {
            code.op(I2D).field(op::PUTFIELD, CONSTRAINTS, name, "D");
        } else {
            code.field(op::PUTFIELD, CONSTRAINTS, name, "I");
        }
    }
}

/// Puts a box of a size into the container with the constraints.
fn put_cell(code: &mut Code, local: u8, wide: (i32, i32)) {
    create(code, BOX);
    code.local(op::ASTORE, local);
    size(code, local, wide);
    code.local(op::ALOAD, HOLDER).local(op::ALOAD, local).local(op::ALOAD, CELL);
    code.call(op::VIRTUAL, CONTAINER, "add", "(Ljava/awt/Component;Ljava/lang/Object;)V");
}

#[test]
fn a_grid_bag_places_what_names_its_cells() {
    let found = places(
        |code| {
            holder(code, (200, 100), BAG, &[]);
            new_cell(code);
            cell(code, &[("gridx", 0), ("gridy", 0)]);
            put_cell(code, 2, (50, 20));
            cell(code, &[("gridx", 1)]);
            put_cell(code, 3, (30, 40));
            cell(code, &[("gridx", 0), ("gridy", 1), ("gridwidth", 2), ("fill", 2)]);
            put_cell(code, 4, (60, 10));
            tell_size(code, "getPreferredSize");
            validate(code);
            (2..=4).for_each(|local| tell(code, local));
        },
        &[],
    );
    assert_eq!(found, [(0, vec![80, 50]), (2, vec![60, 35, 50, 20]), (3, vec![110, 25, 30, 40]), (4, vec![60, 65, 80, 10])]);
}

#[test]
fn a_grid_bag_goes_on_where_the_last_component_ended() {
    let found = places(
        |code| {
            holder(code, (200, 100), BAG, &[]);
            new_cell(code);
            cell(code, &[("fill", 1), ("weightx", 1)]);
            put_cell(code, 2, (10, 10));
            put_cell(code, 3, (20, 10));
            // The rest of the row, and then a row of its own.
            cell(code, &[("gridwidth", 0)]);
            put_cell(code, 4, (10, 10));
            cell(code, &[("weightx", 0)]);
            put_cell(code, 5, (10, 20));
            // All but the last column, and the last.
            cell(code, &[("gridwidth", -1)]);
            put_cell(code, 6, (30, 10));
            cell(code, &[("gridwidth", 0)]);
            put_cell(code, 7, (10, 10));
            tell_size(code, "getPreferredSize");
            validate(code);
            (2..=7).for_each(|local| tell(code, local));
        },
        &[],
    );
    let expected = [
        (0, vec![40, 40]),
        (2, vec![0, 30, 63, 10]),
        (3, vec![63, 30, 73, 10]),
        (4, vec![136, 30, 63, 10]),
        (5, vec![0, 40, 199, 20]),
        (6, vec![0, 60, 136, 10]),
        (7, vec![136, 60, 63, 10]),
    ];
    assert_eq!(found, expected);
}

#[test]
fn a_grid_bag_runs_down_a_column() {
    let found = places(
        |code| {
            holder(code, (100, 100), BAG, &[]);
            new_cell(code);
            cell(code, &[("gridx", 0), ("weighty", 1), ("fill", 3)]);
            put_cell(code, 2, (10, 10));
            cell(code, &[("weighty", 3)]);
            put_cell(code, 3, (10, 10));
            // A column beside them from the top to the end.
            cell(code, &[("gridx", 1), ("gridheight", 0), ("weighty", 0)]);
            put_cell(code, 4, (10, 10));
            validate(code);
            (2..=4).for_each(|local| tell(code, local));
        },
        &[],
    );
    assert_eq!(found, [(2, vec![40, 0, 10, 30]), (3, vec![40, 30, 10, 70]), (4, vec![50, 0, 10, 100])]);
}

#[test]
fn a_grid_bag_keeps_room_around_a_component_and_puts_it_at_a_side() {
    let one = |fields: &'static [(&'static str, i32)]| {
        move |code: &mut Code| {
            holder(code, (100, 100), BAG, &[]);
            new_cell(code);
            cell(code, &[("weightx", 1), ("weighty", 1), ("ipadx", 6), ("ipady", 8)]);
            code.local(op::ALOAD, CELL);
            made(code, "java/awt/Insets", &[1, 2, 3, 4]);
            code.field(op::PUTFIELD, CONSTRAINTS, "insets", "Ljava/awt/Insets;");
            cell(code, fields);
            put_cell(code, 2, (20, 10));
        }
    };
    let sides: [(&[(&str, i32)], [i32; 4]); 12] = [
        (&[], [36, 40, 26, 18]),
        (&[("anchor", 10)], [36, 40, 26, 18]),
        (&[("anchor", 11)], [36, 1, 26, 18]),
        (&[("anchor", 12)], [70, 1, 26, 18]),
        (&[("anchor", 13)], [70, 40, 26, 18]),
        (&[("anchor", 14)], [70, 79, 26, 18]),
        (&[("anchor", 15)], [36, 79, 26, 18]),
        (&[("anchor", 16)], [2, 79, 26, 18]),
        (&[("anchor", 17)], [2, 40, 26, 18]),
        (&[("anchor", 18)], [2, 1, 26, 18]),
        (&[("anchor", 13), ("fill", 3)], [70, 1, 26, 96]),
        (&[("anchor", 13), ("fill", 2)], [2, 40, 94, 18]),
    ];
    for (fields, expected) in sides {
        let found = places(
            |code| {
                one(fields)(code);
                tell_size(code, "getPreferredSize");
                validate(code);
                tell(code, 2);
            },
            &[],
        );
        assert_eq!(found, [(0, vec![32, 22]), (2, expected.to_vec())], "{fields:?}");
    }
    let found = places(
        |code| {
            one(&[("anchor", 99)])(code);
            throws(code, 7, "java/lang/IllegalArgumentException", validate);
        },
        &[],
    );
    assert_eq!(found, [(7, vec![1])]);
}

#[test]
fn a_grid_bag_leaves_what_is_past_its_last_cell() {
    let found = places(
        |code| {
            holder(code, (200, 100), BAG, &[]);
            let far: [(u8, &[(&str, i32)]); 5] = [
                (2, &[("gridx", 512), ("gridy", 0)]),
                (3, &[("gridx", 0), ("gridy", i32::MAX), ("gridheight", i32::MAX)]),
                (4, &[("gridx", 0), ("gridy", 0), ("gridheight", 1), ("gridwidth", 513)]),
                (5, &[("gridx", i32::MIN), ("gridwidth", 1)]),
                (6, &[("gridx", 511), ("gridy", 511), ("ipadx", i32::MAX)]),
            ];
            new_cell(code);
            for (local, fields) in far {
                cell(code, fields);
                put_cell(code, local, (30, 30));
                code.local(op::ALOAD, local).int(7).int(8).call(op::VIRTUAL, "java/awt/Component", "setLocation", "(II)V");
            }
            tell_size(code, "getPreferredSize");
            cell(code, &[("ipadx", 0)]);
            layout(code);
            code.local(op::ALOAD, 6).local(op::ALOAD, CELL).call(op::VIRTUAL, BAG, "setConstraints", "(Ljava/awt/Component;Ljava/awt/GridBagConstraints;)V");
            validate(code);
            (2..=6).for_each(|local| tell(code, local));
        },
        &[],
    );
    let there = vec![7, 8, 30, 30];
    let expected = [(0, vec![i32::MAX, 30]), (2, there.clone()), (3, there.clone()), (4, there.clone()), (5, there), (6, vec![85, 35, 30, 30])];
    assert_eq!(found, expected);
}

#[test]
fn a_grid_bag_copies_the_constraints_it_is_given() {
    const CONSTRAIN: &str = "(Ljava/awt/Component;Ljava/awt/GridBagConstraints;)V";
    const NEW_ARRAY: u8 = 0xbc;
    const IASTORE: u8 = 0x4f;
    let found = places(
        |code| {
            holder(code, (200, 100), BAG, &[]);
            create(code, BOX);
            code.local(op::ASTORE, 2);
            size(code, 2, (20, 10));
            new_cell(code);
            cell(code, &[("gridx", 1)]);
            // Before the component is in the container.
            layout(code);
            code.local(op::ALOAD, 2).local(op::ALOAD, CELL).call(op::VIRTUAL, BAG, "setConstraints", CONSTRAIN);
            code.local(op::ALOAD, HOLDER).local(op::ALOAD, 2).call(op::VIRTUAL, CONTAINER, "add", ADD).op(op::POP);
            cell(code, &[("gridx", 5)]);
            layout(code);
            code.int(2).ops(&[NEW_ARRAY, 10]).op(op::DUP).int(0).int(40).op(IASTORE).op(op::DUP).int(1).int(10).op(IASTORE);
            code.field(op::PUTFIELD, BAG, "columnWidths", "[I");
            validate(code);
            tell(code, 2);
            for name in ["gridx", "gridwidth", "anchor"] {
                out(code, 10, |code| {
                    layout(code);
                    code.local(op::ALOAD, 2).call(op::VIRTUAL, BAG, "getConstraints", "(Ljava/awt/Component;)Ljava/awt/GridBagConstraints;");
                    code.field(op::GETFIELD, CONSTRAINTS, name, "I");
                });
            }
            throws(code, 11, "java/lang/IllegalArgumentException", |code| put(code, 3, (10, 10), Some("Center")));
        },
        &[],
    );
    assert_eq!(found, [(2, vec![110, 45, 20, 10]), (10, vec![1, 1, 10]), (11, vec![1])]);
}

#[test]
fn a_grid_bag_without_the_room_uses_the_least_sizes() {
    const BENDY: &str = "sample/Bendy";
    let mut bendy = ClassBuilder::new(BENDY, "java/awt/Component");
    bendy.constructor();
    for (name, wide) in [("getPreferredSize", 50), ("getMinimumSize", 10)] {
        bendy.method(PUBLIC, name, "()Ljava/awt/Dimension;", |code| {
            const ARETURN: u8 = 0xb0;
            made(code, "java/awt/Dimension", &[wide, 10]);
            code.op(ARETURN);
        });
    }
    let found = places(
        |code| {
            for (local, wide) in [(2, 60), (3, 30)] {
                holder(code, (wide, 10), BAG, &[]);
                create(code, BENDY);
                code.local(op::ASTORE, local).local(op::ALOAD, HOLDER).local(op::ALOAD, local);
                code.call(op::VIRTUAL, CONTAINER, "add", ADD).op(op::POP);
                validate(code);
                tell(code, local);
            }
            // Wider than the container, it still starts inside.
            holder(code, (10, 10), BAG, &[]);
            put(code, 4, (20, 10), None);
            validate(code);
            tell(code, 4);
        },
        &[bendy.build()],
    );
    assert_eq!(found, [(2, vec![5, 0, 50, 10]), (3, vec![10, 0, 10, 10]), (4, vec![0, 0, 15, 10])]);
}
