//! What drawing leaves on the screen, pixel for pixel.

use super::assemble::{ClassBuilder, Code, PUBLIC, disc, op};
use super::events::{create, throws};
use super::{MAIN, SECOND, lifecycle, out, program, run, told};
use crate::draw::Drawn;
use crate::limits::Limits;
use crate::machine::Machine;
use crate::record::Detail;
use std::rc::Rc;

const GRAPHICS: &str = "java/awt/Graphics";
const POLYGON: &str = "java/awt/Polygon";
const COLOR: &str = "(Ljava/awt/Color;)V";
const NEW_INTS: [u8; 2] = [0xbc, 10];
const IASTORE: u8 = 0x4f;

/// What is seen of one draw: the thing with its colour, and where.
type Seen = (String, Vec<[i32; 4]>);

/// What a component that covers the screen leaves there.
fn drawn(paint: impl FnOnce(&mut Code)) -> Vec<Seen> {
    let mut class = ClassBuilder::new(MAIN, "java/awt/Component");
    class.implements("javax/tv/xlet/Xlet").constructor();
    lifecycle(&mut class);
    class.method(PUBLIC, "startXlet", "()V", |code| {
        code.op(op::ALOAD_0).int(0).int(0).int(1920).int(1080).call(op::VIRTUAL, MAIN, "setBounds", "(IIII)V");
        code.call(op::STATIC, "org/havi/ui/HSceneFactory", "getInstance", "()Lorg/havi/ui/HSceneFactory;");
        code.call(op::VIRTUAL, "org/havi/ui/HSceneFactory", "getDefaultHScene", "()Lorg/havi/ui/HScene;").op(op::ALOAD_0);
        code.call(op::VIRTUAL, "org/havi/ui/HScene", "add", "(Ljava/awt/Component;)Ljava/awt/Component;").op(op::POP).op(op::RETURN);
    });
    class.method(PUBLIC, "paint", "(Ljava/awt/Graphics;)V", |code| {
        paint(code);
        code.op(op::RETURN);
    });
    let mut disc = disc("sample.Main", &[class.build()]);
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    png.extend([0, 0, 0, 40, 0, 0, 0, 20, 8, 6, 0, 0, 0, 0, 0, 0, 0]);
    disc.insert("BDMV/AUXDATA/b.png", png);
    let mut machine = Machine::start(Rc::new(disc), Limits::default(), Detail::Everything).expect("a disc that starts");
    machine.run_for(SECOND);
    assert_eq!(machine.record().missing, []);
    let items = machine.vm().player.screen.items();
    let look = |drawn: &Drawn| match drawn {
        Drawn::Text { text, color, .. } => format!("{text} {:06x}", color.rgb),
        Drawn::Image { xor, .. } => format!("image {xor:06x}"),
        Drawn::Fill { color } => format!("fill {:06x}", color.rgb),
    };
    items
        .chunk_by(|one, other| one.is_part_of(other))
        .map(|parts| (look(&parts[0].drawn), parts.iter().map(|part| [part.seen.x, part.seen.y, part.seen.width, part.seen.height]).collect()))
        .collect()
}

fn pick(code: &mut Code, rgb: i32) {
    code.op(op::ALOAD_1);
    color(code, rgb);
    code.call(op::VIRTUAL, GRAPHICS, "setColor", COLOR);
}

fn color(code: &mut Code, rgb: i32) {
    code.class(op::NEW, "java/awt/Color").op(op::DUP).int(rgb).call(op::SPECIAL, "java/awt/Color", "<init>", "(I)V");
}

fn xor_with(code: &mut Code, rgb: i32) {
    code.op(op::ALOAD_1);
    color(code, rgb);
    code.call(op::VIRTUAL, GRAPHICS, "setXORMode", COLOR);
}

/// Calls a method of `Graphics` that takes numbers.
fn ints(code: &mut Code, name: &str, numbers: &[i32]) {
    code.op(op::ALOAD_1);
    for number in numbers {
        code.int(*number);
    }
    code.call(op::VIRTUAL, GRAPHICS, name, &format!("({})V", "I".repeat(numbers.len())));
}

/// Leaves an array on the stack.
fn array(code: &mut Code, numbers: &[i32]) {
    code.int(numbers.len() as i32).ops(&NEW_INTS);
    for (at, number) in (0..).zip(numbers) {
        code.op(op::DUP).int(at).int(*number).op(IASTORE);
    }
}

fn corners(code: &mut Code, name: &str, across: &[i32], down: &[i32]) {
    code.op(op::ALOAD_1);
    array(code, across);
    array(code, down);
    code.int(across.len() as i32).call(op::VIRTUAL, GRAPHICS, name, "([I[II)V");
}

/// A blue button with the white word "Play", which is at 20, 32 and 40 by
/// 24 pixels.
fn button(code: &mut Code) {
    pick(code, 0x00_00ff);
    ints(code, "fillRect", &[0, 0, 200, 100]);
    pick(code, 0xff_ffff);
    code.op(op::ALOAD_1).class(op::NEW, "java/awt/Font").op(op::DUP).text("Dialog").int(0).int(20);
    code.call(op::SPECIAL, "java/awt/Font", "<init>", "(Ljava/lang/String;II)V").call(op::VIRTUAL, GRAPHICS, "setFont", "(Ljava/awt/Font;)V");
    word(code, "Play");
}

fn word(code: &mut Code, text: &str) {
    code.op(op::ALOAD_1).text(text).int(20).int(50).call(op::VIRTUAL, GRAPHICS, "drawString", "(Ljava/lang/String;II)V");
}

fn seen(look: &str, areas: &[[i32; 4]]) -> Seen {
    (look.into(), areas.to_vec())
}

const BUTTON: [i32; 4] = [0, 0, 200, 100];
const WORD: [i32; 4] = [20, 32, 40, 24];
/// The button without the part a highlight covers, and that part.
const AROUND: [[i32; 4]; 4] = [[0, 0, 200, 20], [0, 60, 200, 40], [0, 20, 10, 40], [110, 20, 90, 40]];
const LIT: [i32; 4] = [10, 20, 100, 40];

#[test]
fn an_xor_highlight_flips_colours_and_keeps_the_label() {
    let highlight = |code: &mut Code| ints(code, "fillRect", &LIT);
    let screen = drawn(|code| {
        button(code);
        pick(code, 0xff_ff00);
        xor_with(code, 0);
        highlight(code);
    });
    assert_eq!(screen, [seen("fill 0000ff", &AROUND), seen("fill ffffff", &[LIT]), seen("Play 0000ff", &[WORD])]);
    // Drawn once more it is gone.
    let screen = drawn(|code| {
        button(code);
        pick(code, 0xff_ff00);
        xor_with(code, 0);
        highlight(code);
        highlight(code);
    });
    assert_eq!(screen, [seen("fill 0000ff", &[BUTTON]), seen("Play ffffff", &[WORD])]);
}

#[test]
fn paint_mode_covers_again_what_is_below() {
    let screen = drawn(|code| {
        button(code);
        xor_with(code, 0);
        code.op(op::ALOAD_1).call(op::VIRTUAL, GRAPHICS, "setPaintMode", "()V");
        pick(code, 0xff_0000);
        ints(code, "fillRect", &LIT);
    });
    assert_eq!(screen, [seen("fill 0000ff", &AROUND), seen("fill ff0000", &[LIT])]);
}

#[test]
fn an_xor_text_has_the_flipped_colour_of_what_is_below_it() {
    let written = |times: usize| {
        drawn(|code| {
            button(code);
            pick(code, 0xff_ff00);
            xor_with(code, 0);
            for _ in 0..times {
                word(code, "Stop");
            }
        })
    };
    let below = [seen("fill 0000ff", &[BUTTON]), seen("Play ffffff", &[WORD])];
    assert_eq!(written(1), [below[0].clone(), below[1].clone(), seen("Stop ffffff", &[WORD])]);
    assert_eq!(written(2), below);
    // There is nothing to flip on an empty screen.
    let empty = drawn(|code| {
        xor_with(code, 0);
        word(code, "Stop");
        ints(code, "fillRect", &LIT);
    });
    assert_eq!(empty, []);
}

#[test]
fn an_xor_image_is_flipped_with_what_is_below_it() {
    let shown = |times: usize| {
        drawn(|code| {
            pick(code, 0x00_00ff);
            ints(code, "fillRect", &BUTTON);
            xor_with(code, 0xff_00ff);
            for _ in 0..times {
                code.op(op::ALOAD_1).call(op::STATIC, "java/awt/Toolkit", "getDefaultToolkit", "()Ljava/awt/Toolkit;").text("/disc/BDMV/AUXDATA/b.png");
                code.call(op::VIRTUAL, "java/awt/Toolkit", "getImage", "(Ljava/lang/String;)Ljava/awt/Image;").int(10).int(10);
                code.op(0x01).call(op::VIRTUAL, GRAPHICS, "drawImage", "(Ljava/awt/Image;IILjava/awt/image/ImageObserver;)Z").op(op::POP);
            }
        })
    };
    let below = seen("fill 0000ff", &[BUTTON]);
    assert_eq!(shown(1), [below.clone(), seen("image ff0000", &[[10, 10, 40, 20]])]);
    assert_eq!(shown(2), [below]);
}

#[test]
fn a_highlight_flipped_beside_the_screen_is_shown() {
    const IMAGE: &str = "java/awt/image/BufferedImage";
    let screen = drawn(|code| {
        code.class(op::NEW, IMAGE).op(op::DUP).int(100).int(50).int(2).call(op::SPECIAL, IMAGE, "<init>", "(III)V").local(op::ASTORE, 2);
        code.op(op::ALOAD_1).local(op::ASTORE, 3);
        code.local(op::ALOAD, 2).call(op::VIRTUAL, IMAGE, "getGraphics", "()Ljava/awt/Graphics;").local(op::ASTORE, 1);
        pick(code, 0x00_00ff);
        ints(code, "fillRect", &[0, 0, 100, 50]);
        pick(code, 0xff_ff00);
        xor_with(code, 0);
        ints(code, "fillRect", &[0, 0, 100, 10]);
        code.local(op::ALOAD, 3).local(op::ALOAD, 2).int(300).int(200).op(0x01);
        code.call(op::VIRTUAL, GRAPHICS, "drawImage", "(Ljava/awt/Image;IILjava/awt/image/ImageObserver;)Z").op(op::POP);
    });
    assert_eq!(screen, [seen("fill 0000ff", &[[300, 210, 100, 40]]), seen("fill ffffff", &[[300, 200, 100, 10]])]);
}

fn white(areas: &[[i32; 4]]) -> [Seen; 1] {
    [seen("fill ffffff", areas)]
}

/// Draws one white thing.
fn one(draw: impl FnOnce(&mut Code)) -> Vec<Seen> {
    drawn(|code| {
        pick(code, 0xff_ffff);
        draw(code);
    })
}

#[test]
fn lines_of_any_slope_are_drawn() {
    assert_eq!(one(|code| ints(code, "drawLine", &[10, 10, 15, 12])), white(&[[10, 10, 2, 1], [12, 11, 2, 1], [14, 12, 2, 1]]));
    assert_eq!(one(|code| ints(code, "drawLine", &[15, 10, 10, 12])), white(&[[14, 10, 2, 1], [12, 11, 2, 1], [10, 12, 2, 1]]));
    assert_eq!(one(|code| ints(code, "drawLine", &[10, 10, 10, 19])), white(&[[10, 10, 1, 10]]));
    assert_eq!(one(|code| corners(code, "drawPolyline", &[10, 13, 13], &[10, 10, 12])), white(&[[10, 10, 4, 1], [13, 11, 1, 2]]));
}

#[test]
fn polygons_are_filled_and_outlined() {
    let steps = [[10, 10, 4, 1], [10, 11, 3, 1], [10, 12, 2, 1], [10, 13, 1, 1]];
    assert_eq!(one(|code| corners(code, "fillPolygon", &[10, 15, 10], &[10, 10, 15])), white(&steps));
    let object = one(|code| {
        code.op(op::ALOAD_1).class(op::NEW, POLYGON).op(op::DUP);
        array(code, &[10, 15, 10]);
        array(code, &[10, 10, 15]);
        code.int(3).call(op::SPECIAL, POLYGON, "<init>", "([I[II)V").call(op::VIRTUAL, GRAPHICS, "fillPolygon", "(Ljava/awt/Polygon;)V");
    });
    assert_eq!(object, white(&steps));
    // A square, whose last side is not given.
    let outline = [[10, 10, 6, 1], [10, 11, 1, 4], [15, 11, 1, 4], [10, 15, 6, 1]];
    assert_eq!(one(|code| corners(code, "drawPolygon", &[10, 15, 15, 10], &[10, 10, 15, 15])), white(&outline));
}

#[test]
fn round_shapes_are_filled_and_outlined() {
    assert_eq!(one(|code| ints(code, "fillOval", &[10, 10, 4, 4])), white(&[[11, 10, 2, 1], [10, 11, 4, 2], [11, 13, 2, 1]]));
    // As in Java, an outline is a pixel larger than what is filled.
    assert_eq!(one(|code| ints(code, "drawOval", &[10, 10, 5, 5])), white(&[[11, 10, 4, 1], [10, 11, 1, 4], [15, 11, 1, 4], [11, 15, 4, 1]]));
    assert_eq!(one(|code| ints(code, "fillArc", &[10, 10, 4, 4, 0, 90])), white(&[[12, 10, 1, 1], [12, 11, 2, 1]]));
    assert_eq!(one(|code| ints(code, "fillRoundRect", &[10, 10, 8, 5, 4, 4])), white(&[[11, 10, 6, 1], [10, 11, 8, 3], [11, 14, 6, 1]]));
    let outline = [[11, 10, 6, 1], [10, 11, 1, 3], [17, 11, 1, 3], [11, 14, 6, 1]];
    assert_eq!(one(|code| ints(code, "drawRoundRect", &[10, 10, 7, 4, 4, 4])), white(&outline));
}

#[test]
fn shapes_end_at_the_clip_and_at_the_screen() {
    let clipped = one(|code| {
        ints(code, "clipRect", &[10, 10, 2, 100]);
        ints(code, "fillOval", &[10, 10, 4, 4]);
    });
    assert_eq!(clipped, white(&[[11, 10, 1, 1], [10, 11, 2, 2], [11, 13, 1, 1]]));
    let huge = one(|code| ints(code, "fillOval", &[-1_000_000, -1_000_000, 2_000_000, 2_000_000]));
    assert_eq!(huge, white(&[[0, 0, 1920, 1080]]));
    let far = one(|code| ints(code, "drawLine", &[-2_000_000_000, 5, 2_000_000_000, 5]));
    assert_eq!(far, white(&[[0, 5, 1920, 1]]));
}

#[test]
fn a_polygon_knows_its_points() {
    const HOLDS: &str = "(II)Z";
    let mut main = program(|code| {
        create(code, POLYGON);
        code.local(op::ASTORE, 1);
        for (x, y) in [(0, 0), (10, 0), (10, 10), (5, 20), (0, 10)] {
            code.local(op::ALOAD, 1).int(x).int(y).call(op::VIRTUAL, POLYGON, "addPoint", "(II)V");
        }
        code.local(op::ALOAD, 1).int(100).int(200).call(op::VIRTUAL, POLYGON, "translate", "(II)V");
        out(code, 1, |code| {
            code.local(op::ALOAD, 1).field(op::GETFIELD, POLYGON, "npoints", "I");
        });
        for (x, y) in [(105, 205), (105, 215), (100, 215)] {
            out(code, 2, |code| {
                code.local(op::ALOAD, 1).int(x).int(y).call(op::VIRTUAL, POLYGON, "contains", HOLDS);
            });
        }
        code.local(op::ALOAD, 1).call(op::VIRTUAL, POLYGON, "getBounds", "()Ljava/awt/Rectangle;").local(op::ASTORE, 2);
        for field in ["x", "y", "width", "height"] {
            out(code, 3, |code| {
                code.local(op::ALOAD, 2).field(op::GETFIELD, "java/awt/Rectangle", field, "I");
            });
        }
        // A number of points the arrays do not hold.
        code.local(op::ALOAD, 1).int(i32::MAX).field(op::PUTFIELD, POLYGON, "npoints", "I");
        throws(code, 4, "java/lang/ArrayIndexOutOfBoundsException", |code| {
            code.local(op::ALOAD, 1).int(1).int(1).call(op::VIRTUAL, POLYGON, "addPoint", "(II)V");
        });
    });
    let record = run(&[main.build()]);
    assert_eq!(record.missing, []);
    assert_eq!(told(&record), [(1, 5), (2, 1), (2, 1), (2, 0), (3, 100), (3, 200), (3, 10), (3, 20), (4, 1)]);
}
