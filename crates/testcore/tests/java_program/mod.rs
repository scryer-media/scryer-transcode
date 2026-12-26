//! A disc whose menu is a small Java program, assembled here: three filled
//! areas in a column. Up and down choose, enter hides them and plays
//! playlist 100, 101 or 102.

#[allow(dead_code, reason = "the interpreter's tests use the rest")]
#[path = "../../../bdj/src/tests/assemble.rs"]
mod assemble;

use assemble::{ClassBuilder, Code, PUBLIC, op, playlist};

const MAIN: &str = "sample/Main";
const ITEMS: i32 = 3;

/// The program's disc, each file by its path.
pub fn disc() -> Vec<(String, Vec<u8>)> {
    let mut disc = assemble::disc("sample.Main", &[program()]);
    for number in 100..100 + ITEMS as u32 {
        disc.insert(format!("BDMV/PLAYLIST/{number:05}.mpls"), playlist(3_000 + number));
    }
    disc.0
}

fn program() -> (String, Vec<u8>) {
    let mut class = ClassBuilder::new(MAIN, "java/awt/Component");
    class.implements("javax/tv/xlet/Xlet").implements("java/awt/event/KeyListener").constructor();
    class.field(0, "chosen", "I");
    let nothing = |code: &mut Code<'_>| {
        code.op(op::RETURN);
    };
    class.method(PUBLIC, "initXlet", "(Ljavax/tv/xlet/XletContext;)V", nothing);
    class.method(PUBLIC, "pauseXlet", "()V", nothing).method(PUBLIC, "destroyXlet", "(Z)V", nothing);
    for name in ["keyReleased", "keyTyped"] {
        class.method(PUBLIC, name, "(Ljava/awt/event/KeyEvent;)V", nothing);
    }
    class.method(PUBLIC, "startXlet", "()V", |code| {
        code.op(op::ALOAD_0).ops(&[0x03, 0x03]).int(1920).int(1080).call(op::VIRTUAL, MAIN, "setBounds", "(IIII)V");
        code.op(op::ALOAD_0).op(op::ALOAD_0).call(op::VIRTUAL, MAIN, "addKeyListener", "(Ljava/awt/event/KeyListener;)V");
        code.call(op::STATIC, "org/havi/ui/HSceneFactory", "getInstance", "()Lorg/havi/ui/HSceneFactory;");
        code.call(op::VIRTUAL, "org/havi/ui/HSceneFactory", "getDefaultHScene", "()Lorg/havi/ui/HScene;").op(op::DUP).op(op::ALOAD_0);
        code.call(op::VIRTUAL, "org/havi/ui/HScene", "add", "(Ljava/awt/Component;)Ljava/awt/Component;").op(op::POP);
        code.int(1).call(op::VIRTUAL, "org/havi/ui/HScene", "setVisible", "(Z)V");
        code.op(op::ALOAD_0).call(op::VIRTUAL, MAIN, "requestFocus", "()V").op(op::RETURN);
    });
    class.method(PUBLIC, "paint", "(Ljava/awt/Graphics;)V", paint);
    class.method(PUBLIC, "keyPressed", "(Ljava/awt/event/KeyEvent;)V", pressed);
    class.build()
}

/// A dark ground, and each item in the colour of a chosen one or another.
fn paint(code: &mut Code<'_>) {
    let fill = |code: &mut Code<'_>, colour: &str, area: &dyn Fn(&mut Code<'_>)| {
        code.op(op::ALOAD_1).field(op::GETSTATIC, "java/awt/Color", colour, "Ljava/awt/Color;");
        code.call(op::VIRTUAL, "java/awt/Graphics", "setColor", "(Ljava/awt/Color;)V").op(op::ALOAD_1);
        area(code);
        code.call(op::VIRTUAL, "java/awt/Graphics", "fillRect", "(IIII)V");
    };
    let item = |code: &mut Code<'_>| {
        code.int(100).local(op::ILOAD, 2).int(1).op(op::IADD).int(100).op(op::IMUL).int(300).int(50);
    };
    let (again, other, next, end) = (code.place(), code.place(), code.place(), code.place());
    fill(code, "black", &|code| {
        code.int(0).int(0).int(1920).int(1080);
    });
    code.int(0).local(op::ISTORE, 2);
    code.here(again).local(op::ILOAD, 2).int(ITEMS).jump(op::IF_ICMPGE, end);
    code.local(op::ILOAD, 2).op(op::ALOAD_0).field(op::GETFIELD, MAIN, "chosen", "I").jump(op::IF_ICMPNE, other);
    fill(code, "red", &item);
    code.jump(op::GOTO, next).here(other);
    fill(code, "blue", &item);
    code.here(next).local(op::ILOAD, 2).int(1).op(op::IADD).local(op::ISTORE, 2).jump(op::GOTO, again);
    code.here(end).op(op::RETURN);
}

fn pressed(code: &mut Code<'_>) {
    let (not_down, not_up, end) = (code.place(), code.place(), code.place());
    let choose = |code: &mut Code<'_>, by: i32| {
        code.op(op::ALOAD_0).op(op::ALOAD_0).field(op::GETFIELD, MAIN, "chosen", "I").int(by).op(op::IADD);
        code.field(op::PUTFIELD, MAIN, "chosen", "I").op(op::ALOAD_0).call(op::VIRTUAL, MAIN, "repaint", "()V").op(op::RETURN);
    };
    let chosen = |code: &mut Code<'_>| {
        code.op(op::ALOAD_0).field(op::GETFIELD, MAIN, "chosen", "I");
    };
    code.op(op::ALOAD_1).call(op::VIRTUAL, "java/awt/event/KeyEvent", "getKeyCode", "()I").local(op::ISTORE, 2);
    code.local(op::ILOAD, 2).int(40).jump(op::IF_ICMPNE, not_down);
    chosen(code);
    code.int(ITEMS - 1).jump(op::IF_ICMPGE, end);
    choose(code, 1);
    code.here(not_down).local(op::ILOAD, 2).int(38).jump(op::IF_ICMPNE, not_up);
    code.int(0);
    chosen(code);
    code.jump(op::IF_ICMPGE, end);
    choose(code, -1);
    code.here(not_up).local(op::ILOAD, 2).int(10).jump(op::IF_ICMPNE, end);
    code.op(op::ALOAD_0).int(0).call(op::VIRTUAL, MAIN, "setVisible", "(Z)V");
    code.class(op::NEW, "javax/media/MediaLocator").op(op::DUP);
    code.class(op::NEW, "java/lang/StringBuffer").op(op::DUP).text("bd://0.PLAYLIST:0010");
    code.call(op::SPECIAL, "java/lang/StringBuffer", "<init>", "(Ljava/lang/String;)V");
    chosen(code);
    code.call(op::VIRTUAL, "java/lang/StringBuffer", "append", "(I)Ljava/lang/StringBuffer;");
    code.call(op::VIRTUAL, "java/lang/StringBuffer", "toString", "()Ljava/lang/String;");
    code.call(op::SPECIAL, "javax/media/MediaLocator", "<init>", "(Ljava/lang/String;)V");
    code.call(op::STATIC, "javax/media/Manager", "createPlayer", "(Ljavax/media/MediaLocator;)Ljavax/media/Player;");
    code.interface("javax/media/Player", "start", "()V", 1);
    code.here(end).op(op::RETURN);
}
