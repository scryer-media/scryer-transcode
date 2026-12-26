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
