//! A small menu, and what the walk makes of it.

use super::assemble::{ClassBuilder, Code, PUBLIC, disc, op, playlist};
use super::{MAIN, lifecycle};
use crate::disc::MemoryDisc;
use crate::limits::Limits;
use crate::player::keys::RemoteKey::{self, Down, Enter, Left, Right, TopMenu, Up};
use crate::record::Rect;
use crate::walk::{Label, MenuMap, MenuPath, WalkLimits, WalkStop, walk_menu, walk_menu_until};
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

fn keys(path: &MenuPath) -> Vec<RemoteKey> {
    path.keys.iter().map(|key| key.key).collect()
}

#[test]
fn the_walk_finds_every_item() {
    let map = walk(menu(0), WalkLimits::default());
    let found: Vec<_> = map.playlists.iter().map(|list| (list.playlist, keys(&list.paths[0]))).collect();
    assert_eq!(found, [(100, vec![Enter]), (101, vec![Right, Enter]), (102, vec![Left, Enter])], "{map:#?}");
    assert_eq!(map.playlists[0].duration_ns, 3_100_000_000_000);
    assert_eq!(map.unreached, [300]);
    assert_eq!(map.startup, []);
    assert_eq!(map.stopped, None);
    assert_eq!(map.faults, []);
    assert_eq!(map.missing, []);
}

/// The texts of a screen in draw order, and those of its chosen item.
fn texts(map: &MenuMap, screen: usize) -> (Vec<&str>, Vec<&str>) {
    let screen = &map.screens[screen];
    let text = |at: usize| match &screen.labels[at].label {
        Label::Text { text } => &**text,
        Label::Image { name, .. } => name,
        Label::Fill { .. } => "fill",
    };
    ((0..screen.labels.len()).map(text).collect(), screen.highlighted.iter().map(|at| text(*at)).collect())
}

#[test]
fn a_screen_tells_what_it_shows_what_is_chosen_and_where_each_key_leads() {
    let map = walk(menu(0), WalkLimits::default());
    assert_eq!(texts(&map, 0), (vec!["chosen 0", "item 1", "item 2"], vec!["chosen 0"]));
    assert_eq!(texts(&map, 1), (vec!["item 0", "chosen 1", "item 2"], vec!["chosen 1"]));
    assert_eq!(texts(&map, 2), (vec!["item 0", "item 1", "chosen 2"], vec!["chosen 2"]));
    let first = &map.screens[0];
    assert_eq!((first.width, first.height, first.playing), (1920, 1080, None));
    assert_ne!(first.labels[0].place, Rect::default());
    assert_eq!(first.labels[0].seen, first.labels[0].place);
    let leads: Vec<_> = first.steps[..4].iter().map(|step| (step.key, step.plays.len(), step.screen)).collect();
    assert_eq!(leads, [(Right, 0, Some(1)), (Down, 0, Some(0)), (Left, 0, Some(2)), (Up, 0, Some(0))]);
    // The list plays in the menu's own title, and leaves its screen empty.
    let enter = &first.steps[4];
    assert_eq!((enter.key, enter.plays.iter().map(|played| played.playlist).collect::<Vec<_>>()), (Enter, vec![100]));
    let after = &map.screens[enter.screen.expect("a screen")];
    assert_eq!((after.playing, after.labels.len(), after.highlighted.len()), (Some(100), 0, 0));
    assert_eq!(first.steps[5].key, TopMenu);
    assert_eq!(first.steps.len(), 6);
    // A way to a playlist goes over those screens.
    let path: Vec<_> = map.playlists[1].paths[0].keys.iter().map(|key| (key.screen, key.key)).collect();
    assert_eq!(path, [(0, Right), (1, Enter)]);
}

#[test]
fn what_is_kept_of_the_screens_is_bounded() {
    let one = walk(menu(0), WalkLimits { labels: 1, ..WalkLimits::default() });
    assert!(one.screens[..3].iter().all(|screen| (screen.labels.len(), screen.more_labels) == (1, 2)));
    let four = walk(menu(0), WalkLimits { all_labels: 4, ..WalkLimits::default() });
    assert_eq!(four.screens[..3].iter().map(|screen| screen.labels.len()).collect::<Vec<_>>(), [3, 1, 0]);
    let whole = walk(menu(0), WalkLimits::default());
    assert_eq!(whole.playlists, four.playlists);
}

#[test]
fn a_menu_that_sleeps_through_the_first_key_is_walked() {
    let map = walk(menu(1), WalkLimits::default());
    let found: Vec<_> = map.playlists.iter().map(|list| list.playlist).collect();
    assert_eq!(found, [100, 101, 102], "{map:#?}");
    assert_eq!(keys(&map.playlists[0].paths[0]), [Right, Enter]);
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
    assert_eq!((at_start.screens.len(), at_start.untried, at_start.tries), (0, 0, 0));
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
    assert!(map.playlists.iter().all(|list| list.paths.iter().all(|path| !keys(path).contains(&Up) && !keys(path).contains(&Down))));
}
