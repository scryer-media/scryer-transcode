//! A small menu, and what the walk makes of it.

use super::assemble::{ClassBuilder, Code, PUBLIC, disc, op, playlist};
use super::{MAIN, lifecycle};
use crate::disc::MemoryDisc;
use crate::limits::Limits;
use crate::player::keys::RemoteKey::{Down, Enter, Left, Right, Up};
use crate::record::Rect;
use crate::walk::{Label, MenuMap, WalkLimits, WalkStop, walk_menu, walk_menu_until};
use std::cell::Cell;
use std::rc::Rc;

const ITEMS: i32 = 3;

/// A row of items. Left and right choose, enter plays playlist 100 and up.
/// The first `asleep` keys do nothing but are counted.
fn menu(asleep: i32) -> MemoryDisc {
    menu_after(asleep, |_| {})
}

/// Plays the locator that is on top of the stack.
fn play(code: &mut Code) {
    code.local(op::ASTORE, 4).class(op::NEW, "javax/media/MediaLocator").op(op::DUP).local(op::ALOAD, 4);
    code.call(op::SPECIAL, "javax/media/MediaLocator", "<init>", "(Ljava/lang/String;)V");
    code.call(op::STATIC, "javax/media/Manager", "createPlayer", "(Ljavax/media/MediaLocator;)Ljavax/media/Player;");
    code.interface("javax/media/Player", "start", "()V", 1);
}

/// The menu, shown when `first` is done.
fn menu_after(asleep: i32, first: impl FnOnce(&mut Code)) -> MemoryDisc {
    let mut class = ClassBuilder::new(MAIN, "java/awt/Component");
    class.implements("javax/tv/xlet/Xlet").implements("java/awt/event/KeyListener").constructor();
    class.field(0, "chosen", "I").field(0, "keys", "I");
    lifecycle(&mut class);
    class.method(PUBLIC, "startXlet", "()V", |code| {
        first(code);
        code.op(op::ALOAD_0).ops(&[0x03, 0x03]).int(1920).int(1080).call(op::VIRTUAL, MAIN, "setBounds", "(IIII)V");
        code.op(op::ALOAD_0).op(op::ALOAD_0).call(op::VIRTUAL, MAIN, "addKeyListener", "(Ljava/awt/event/KeyListener;)V");
        code.call(op::STATIC, "org/havi/ui/HSceneFactory", "getInstance", "()Lorg/havi/ui/HSceneFactory;");
        code.call(op::VIRTUAL, "org/havi/ui/HSceneFactory", "getDefaultHScene", "()Lorg/havi/ui/HScene;").op(op::DUP).op(op::ALOAD_0);
        code.call(op::VIRTUAL, "org/havi/ui/HScene", "add", "(Ljava/awt/Component;)Ljava/awt/Component;").op(op::POP);
        code.int(1).call(op::VIRTUAL, "org/havi/ui/HScene", "setVisible", "(Z)V");
        code.op(op::ALOAD_0).call(op::VIRTUAL, MAIN, "requestFocus", "()V").op(op::RETURN);
    });
    class.method(PUBLIC, "paint", "(Ljava/awt/Graphics;)V", |code| {
        let (again, plain, end, draw) = (code.place(), code.place(), code.place(), code.place());
        code.op(op::ALOAD_1).ops(&[0x03, 0x03]).int(1920).int(1080).call(op::VIRTUAL, "java/awt/Graphics", "clearRect", "(IIII)V");
        code.int(0).local(op::ISTORE, 2);
        code.here(again).local(op::ILOAD, 2).int(ITEMS).jump(op::IF_ICMPGE, end);
        code.op(op::ALOAD_1).class(op::NEW, "java/lang/StringBuffer").op(op::DUP);
        code.local(op::ILOAD, 2).op(op::ALOAD_0).field(op::GETFIELD, MAIN, "chosen", "I").jump(op::IF_ICMPNE, plain);
        code.text("chosen ").jump(op::GOTO, draw).here(plain).text("item ").here(draw);
        code.call(op::SPECIAL, "java/lang/StringBuffer", "<init>", "(Ljava/lang/String;)V");
        code.local(op::ILOAD, 2).call(op::VIRTUAL, "java/lang/StringBuffer", "append", "(I)Ljava/lang/StringBuffer;");
        code.call(op::VIRTUAL, "java/lang/StringBuffer", "toString", "()Ljava/lang/String;");
        code.int(100).local(op::ILOAD, 2).int(1).op(op::IADD).int(100).op(op::IMUL);
        code.call(op::VIRTUAL, "java/awt/Graphics", "drawString", "(Ljava/lang/String;II)V");
        code.local(op::ILOAD, 2).int(1).op(op::IADD).local(op::ISTORE, 2).jump(op::GOTO, again);
        code.here(end).op(op::RETURN);
    });
    for name in ["keyReleased", "keyTyped"] {
        class.method(PUBLIC, name, "(Ljava/awt/event/KeyEvent;)V", |code| {
            code.op(op::RETURN);
        });
    }
    class.method(PUBLIC, "keyPressed", "(Ljava/awt/event/KeyEvent;)V", |code| {
        let (awake, not_right, not_left, move_on, end) = (code.place(), code.place(), code.place(), code.place(), code.place());
        code.op(op::ALOAD_0).op(op::DUP).field(op::GETFIELD, MAIN, "keys", "I").int(1).op(op::IADD).field(op::PUTFIELD, MAIN, "keys", "I");
        code.op(op::ALOAD_0).field(op::GETFIELD, MAIN, "keys", "I").int(asleep).op(op::ISUB).int(1).op(op::ISUB).jump(op::IF_GE, awake).op(op::RETURN);
        code.here(awake).op(op::ALOAD_1).call(op::VIRTUAL, "java/awt/event/KeyEvent", "getKeyCode", "()I").local(op::ISTORE, 2);
        code.local(op::ILOAD, 2).int(39).jump(op::IF_ICMPNE, not_right).int(1).local(op::ISTORE, 3).jump(op::GOTO, move_on);
        code.here(not_right).local(op::ILOAD, 2).int(37).jump(op::IF_ICMPNE, not_left).int(ITEMS - 1).local(op::ISTORE, 3);
        code.here(move_on).op(op::ALOAD_0).op(op::ALOAD_0).field(op::GETFIELD, MAIN, "chosen", "I").local(op::ILOAD, 3).op(op::IADD).int(ITEMS);
        code.op(op::IREM).field(op::PUTFIELD, MAIN, "chosen", "I").op(op::ALOAD_0).call(op::VIRTUAL, MAIN, "repaint", "()V").op(op::RETURN);
        code.here(not_left).local(op::ILOAD, 2).int(10).jump(op::IF_ICMPNE, end);
        code.op(op::ALOAD_0).int(0).call(op::VIRTUAL, MAIN, "setVisible", "(Z)V");
        code.class(op::NEW, "java/lang/StringBuffer").op(op::DUP).text("bd://0.PLAYLIST:0010");
        code.call(op::SPECIAL, "java/lang/StringBuffer", "<init>", "(Ljava/lang/String;)V");
        code.op(op::ALOAD_0).field(op::GETFIELD, MAIN, "chosen", "I").call(op::VIRTUAL, "java/lang/StringBuffer", "append", "(I)Ljava/lang/StringBuffer;");
        code.call(op::VIRTUAL, "java/lang/StringBuffer", "toString", "()Ljava/lang/String;");
        play(code);
        code.here(end).op(op::RETURN);
    });
    let mut disc = disc("sample.Main", &[class.build()]);
    for number in [100, 101, 102, 300] {
        disc.insert(format!("BDMV/PLAYLIST/{number:05}.mpls"), playlist(3_000 + number));
    }
    disc
}

fn walk(disc: MemoryDisc, limits: WalkLimits) -> MenuMap {
    walk_menu(Rc::new(disc), Limits::default(), &limits).expect("a disc with a menu")
}

#[test]
fn the_walk_finds_every_item() {
    let map = walk(menu(0), WalkLimits::default());
    let found: Vec<_> = map.playlists.iter().map(|list| (list.playlist, list.paths[0].keys.clone())).collect();
    assert_eq!(found, [(100, vec![Enter]), (101, vec![Right, Enter]), (102, vec![Left, Enter])], "{map:#?}");
    assert_eq!(map.playlists[0].duration_ns, 3_100_000_000_000);
    assert_eq!(map.unreached, [300]);
    assert_eq!(map.startup, []);
    assert_eq!(map.stopped, None);
    assert_eq!(map.faults, []);
    assert_eq!(map.missing, []);
}

#[test]
fn a_path_tells_what_was_shown_and_what_was_chosen() {
    let map = walk(menu(0), WalkLimits::default());
    let path = &map.playlists[1].paths[0];
    let texts: Vec<_> = path
        .labels
        .iter()
        .map(|labelled| match &labelled.label {
            Label::Text { text } => text.as_str(),
            Label::Image { name, .. } => name.as_str(),
        })
        .collect();
    assert_eq!(texts, ["item 0", "chosen 1", "item 2"]);
    assert!(path.highlighted.iter().any(|labelled| labelled.label == Label::Text { text: "chosen 1".into() }), "{:?}", path.highlighted);
    assert!(!path.highlighted.iter().any(|labelled| labelled.label == Label::Text { text: "item 0".into() }), "{:?}", path.highlighted);
    assert_ne!(path.labels[0].place, Rect::default());
}

#[test]
fn a_menu_that_sleeps_through_the_first_key_is_walked() {
    let map = walk(menu(1), WalkLimits::default());
    let found: Vec<_> = map.playlists.iter().map(|list| list.playlist).collect();
    assert_eq!(found, [100, 101, 102], "{map:#?}");
    assert_eq!(map.playlists[0].paths[0].keys, [Right, Enter]);
}

#[test]
fn a_menu_that_shows_late_over_a_long_loop_is_not_taken_for_a_film() {
    let disc = menu_after(0, |code| {
        code.text("bd://0.PLAYLIST:00300");
        play(code);
        code.long(20_000).call(op::STATIC, "java/lang/Thread", "sleep", "(J)V");
    });
    let map = walk(disc, WalkLimits::default());
    let found: Vec<_> = map.playlists.iter().map(|list| list.playlist).collect();
    assert_eq!(found, [100, 101, 102], "{map:#?}");
    assert_eq!(map.startup, [300]);
}

#[test]
fn without_kept_runs_the_walk_finds_the_same() {
    let kept = walk(menu(0), WalkLimits::default());
    let replayed = walk(menu(0), WalkLimits { snapshot_bytes: 0, ..WalkLimits::default() });
    assert_eq!(kept.playlists, replayed.playlists);
    assert_eq!(kept.screens, replayed.screens);
    assert!(replayed.usage.instructions > kept.usage.instructions);
}

/// The walk, told to stop when it asks for the `last` time, and how often it
/// asked.
fn walk_until(last: usize) -> (MenuMap, usize) {
    let asked = Cell::new(0);
    let stop = || {
        asked.set(asked.get() + 1);
        asked.get() >= last
    };
    let map = walk_menu_until(Rc::new(menu(0)), Limits::default(), &WalkLimits::default(), &stop).expect("a disc with a menu");
    (map, asked.get())
}

#[test]
fn a_cancelled_walk_ends_at_once_with_what_it_has() {
    let (whole, asked) = walk_until(usize::MAX);
    assert_eq!(whole, walk(menu(0), WalkLimits::default()));
    for last in [1, asked / 4, asked / 2, asked] {
        let (map, asked) = walk_until(last);
        assert_eq!(map.stopped, Some(WalkStop::Cancelled));
        assert_eq!(asked, last);
        assert!(map.usage.instructions <= whole.usage.instructions);
        assert!(map.playlists.iter().all(|list| whole.playlists.iter().any(|other| other.playlist == list.playlist)));
        assert_eq!(map.background, whole.background);
    }
    let (at_start, _) = walk_until(1);
    assert_eq!((at_start.screens, at_start.untried, at_start.tries), (0, 0, 0));
    let (halfway, _) = walk_until(asked / 2);
    assert!(halfway.untried > 0, "{halfway:#?}");
    assert!(!halfway.playlists.is_empty(), "{halfway:#?}");
}

#[test]
fn a_walk_says_why_it_stopped() {
    assert_eq!(walk(menu(0), WalkLimits { depth: 1, ..WalkLimits::default() }).stopped, Some(WalkStop::Depth));
    assert_eq!(walk(menu(0), WalkLimits { screens: 1, ..WalkLimits::default() }).stopped, Some(WalkStop::Screens));
    assert_eq!(walk(menu(0), WalkLimits { instructions: 1, ..WalkLimits::default() }).stopped, Some(WalkStop::Instructions));
    // Keys with no meaning on the screen change nothing.
    let map = walk(menu(0), WalkLimits::default());
    assert!(map.playlists.iter().all(|list| list.paths.iter().all(|path| !path.keys.contains(&Up) && !path.keys.contains(&Down))));
}
