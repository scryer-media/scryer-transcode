//! A small menu, and what the walk makes of it.

use super::assemble::{ClassBuilder, Code, PUBLIC, disc, op, playlist, playlist_with};
use super::{MAIN, lifecycle};
use crate::disc::MemoryDisc;
use crate::limits::Limits;
use crate::player::keys::RemoteKey::{self, Down, Enter, Left, Right, TopMenu, Up};
use crate::record::{KeySelected, Rect, StreamChoice};
use crate::walk::{KeyLed, KeyWait, Label, Labelled, MenuMap, MenuPath, MenuStep, Played, Untried, WalkLimits, WalkStop, walk_menu, walk_menu_until};
use std::cell::Cell;
use std::rc::Rc;

const ITEMS: i32 = 3;

/// A row of items. Left and right choose, enter plays playlist 100 and up.
/// The first `asleep` keys do nothing but are counted.
pub(crate) fn menu(asleep: i32) -> MemoryDisc {
    menu_after(asleep, |_| {})
}

/// The parts of the menu a test can write itself.
struct Parts<'a> {
    asleep: i32,
    /// Milliseconds from the start in which keys are ignored.
    deaf: i32,
    /// Before the menu shows.
    first: &'a dyn Fn(&mut Code),
    /// Instead of the texts. Item `ILOAD 2` is 100 pixels below the last.
    paint: Option<&'a dyn Fn(&mut Code)>,
    /// Instead of playing the item's own playlist.
    play: Option<&'a dyn Fn(&mut Code)>,
    /// After enter started a playlist.
    after: &'a dyn Fn(&mut Code),
}

const PLAIN: Parts = Parts { asleep: 0, deaf: 0, first: &|_| {}, paint: None, play: None, after: &|_| {} };

/// Plays the locator that is on top of the stack.
fn play(code: &mut Code) {
    code.local(op::ASTORE, 4).class(op::NEW, "javax/media/MediaLocator").op(op::DUP).local(op::ALOAD, 4);
    code.call(op::SPECIAL, "javax/media/MediaLocator", "<init>", "(Ljava/lang/String;)V");
    code.call(op::STATIC, "javax/media/Manager", "createPlayer", "(Ljavax/media/MediaLocator;)Ljavax/media/Player;");
    code.interface("javax/media/Player", "start", "()V", 1);
}

/// The menu, shown when `first` is done.
fn menu_after(asleep: i32, first: impl Fn(&mut Code)) -> MemoryDisc {
    menu_of(Parts { asleep, first: &first, ..PLAIN })
}

fn sleep(code: &mut Code, ms: i64) {
    code.long(ms).call(op::STATIC, "java/lang/Thread", "sleep", "(J)V");
}

/// Clears the screen and draws `background`, then `chosen` or `plain` for
/// each item, whose number is in local 2.
fn items(code: &mut Code, background: impl Fn(&mut Code), chosen: impl Fn(&mut Code), plain: impl Fn(&mut Code)) {
    let (again, other, next, end) = (code.place(), code.place(), code.place(), code.place());
    code.op(op::ALOAD_1).ops(&[0x03, 0x03]).int(1920).int(1080).call(op::VIRTUAL, "java/awt/Graphics", "clearRect", "(IIII)V");
    background(code);
    code.int(0).local(op::ISTORE, 2);
    code.here(again).local(op::ILOAD, 2).int(ITEMS).jump(op::IF_ICMPGE, end);
    code.local(op::ILOAD, 2).op(op::ALOAD_0).field(op::GETFIELD, MAIN, "chosen", "I").jump(op::IF_ICMPNE, other);
    chosen(code);
    code.jump(op::GOTO, next).here(other);
    plain(code);
    code.here(next).local(op::ILOAD, 2).int(1).op(op::IADD).local(op::ISTORE, 2).jump(op::GOTO, again);
    code.here(end).op(op::RETURN);
}

/// Leaves the top of an item on the stack, and `down` more pixels.
fn top(code: &mut Code, down: i32) {
    code.local(op::ILOAD, 2).int(100).op(op::IMUL).int(100 + down).op(op::IADD);
}

fn draw(code: &mut Code, text: &str) {
    code.op(op::ALOAD_1).text(text).int(100);
    top(code, 0);
    code.call(op::VIRTUAL, "java/awt/Graphics", "drawString", "(Ljava/lang/String;II)V");
}

fn pick(code: &mut Code, color: &str) {
    code.op(op::ALOAD_1).field(op::GETSTATIC, "java/awt/Color", color, "Ljava/awt/Color;");
    code.call(op::VIRTUAL, "java/awt/Graphics", "setColor", "(Ljava/awt/Color;)V");
}

/// Fills an area at an item.
fn fill(code: &mut Code, down: i32, width: i32, height: i32) {
    code.op(op::ALOAD_1).int(100);
    top(code, down);
    code.int(width).int(height).call(op::VIRTUAL, "java/awt/Graphics", "fillRect", "(IIII)V");
}

/// Sets how much of what is drawn next shows, in halves.
fn show_halves(code: &mut Code, halves: i32) {
    const I2F: u8 = 0x86;
    code.op(op::ALOAD_1).int(3).int(halves).op(I2F).int(2).op(I2F).op(op::FDIV);
    code.call(op::STATIC, "java/awt/AlphaComposite", "getInstance", "(IF)Ljava/awt/AlphaComposite;");
    code.call(op::VIRTUAL, "java/awt/Graphics2D", "setComposite", "(Ljava/awt/Composite;)V");
}

/// Leaves `text` and the number of the chosen item on the stack.
fn ending_in_chosen(code: &mut Code, text: &str) {
    code.class(op::NEW, "java/lang/StringBuffer").op(op::DUP).text(text);
    code.call(op::SPECIAL, "java/lang/StringBuffer", "<init>", "(Ljava/lang/String;)V");
    code.op(op::ALOAD_0).field(op::GETFIELD, MAIN, "chosen", "I").call(op::VIRTUAL, "java/lang/StringBuffer", "append", "(I)Ljava/lang/StringBuffer;");
    code.call(op::VIRTUAL, "java/lang/StringBuffer", "toString", "()Ljava/lang/String;");
}

fn menu_of(parts: Parts) -> MemoryDisc {
    let Parts { asleep, deaf, first, paint, play: own, after } = parts;
    let mut class = ClassBuilder::new(MAIN, "java/awt/Component");
    class.implements("javax/tv/xlet/Xlet").implements("java/awt/event/KeyListener").constructor();
    class.field(0, "chosen", "I").field(0, "keys", "I").field(0, "started", "J");
    lifecycle(&mut class);
    class.method(PUBLIC, "startXlet", "()V", |code| {
        code.op(op::ALOAD_0).call(op::STATIC, "java/lang/System", "currentTimeMillis", "()J").field(op::PUTFIELD, MAIN, "started", "J");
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
        if let Some(paint) = paint {
            return paint(code);
        }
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
        let hears = code.place();
        code.call(op::STATIC, "java/lang/System", "currentTimeMillis", "()J").op(op::ALOAD_0).field(op::GETFIELD, MAIN, "started", "J");
        code.op(op::LSUB).op(op::L2I).int(deaf).op(op::ISUB).jump(op::IF_GE, hears).op(op::RETURN).here(hears);
        code.op(op::ALOAD_0).op(op::DUP).field(op::GETFIELD, MAIN, "keys", "I").int(1).op(op::IADD).field(op::PUTFIELD, MAIN, "keys", "I");
        code.op(op::ALOAD_0).field(op::GETFIELD, MAIN, "keys", "I").int(asleep).op(op::ISUB).int(1).op(op::ISUB).jump(op::IF_GE, awake).op(op::RETURN);
        code.here(awake).op(op::ALOAD_1).call(op::VIRTUAL, "java/awt/event/KeyEvent", "getKeyCode", "()I").local(op::ISTORE, 2);
        code.local(op::ILOAD, 2).int(39).jump(op::IF_ICMPNE, not_right).int(1).local(op::ISTORE, 3).jump(op::GOTO, move_on);
        code.here(not_right).local(op::ILOAD, 2).int(37).jump(op::IF_ICMPNE, not_left).int(ITEMS - 1).local(op::ISTORE, 3);
        code.here(move_on).op(op::ALOAD_0).op(op::ALOAD_0).field(op::GETFIELD, MAIN, "chosen", "I").local(op::ILOAD, 3).op(op::IADD).int(ITEMS);
        code.op(op::IREM).field(op::PUTFIELD, MAIN, "chosen", "I").op(op::ALOAD_0).call(op::VIRTUAL, MAIN, "repaint", "()V").op(op::RETURN);
        code.here(not_left).local(op::ILOAD, 2).int(10).jump(op::IF_ICMPNE, end);
        code.op(op::ALOAD_0).int(0).call(op::VIRTUAL, MAIN, "setVisible", "(Z)V");
        if let Some(own) = own {
            own(code);
        } else {
            ending_in_chosen(code, "bd://0.PLAYLIST:0010");
            play(code);
        }
        after(code);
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
        Label::Text { text, .. } => &**text,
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
    assert_eq!(first.labels[0].seen, [first.labels[0].place]);
    let leads: Vec<_> = first.steps[..4].iter().map(|step| (step.key, step.plays.len(), step.led)).collect();
    assert_eq!(leads, [(Right, 0, KeyLed::Screen(1)), (Down, 0, KeyLed::Stayed), (Left, 0, KeyLed::Screen(2)), (Up, 0, KeyLed::Stayed)]);
    // The list plays in the menu's own title, and leaves its screen empty.
    let enter = &first.steps[4];
    assert_eq!((enter.key, enter.plays.iter().map(|played| played.playlist).collect::<Vec<_>>()), (Enter, vec![100]));
    let KeyLed::Screen(after) = enter.led else { panic!("{enter:?}") };
    let after = &map.screens[after];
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
    // What lies on top stays, and a screen known in part says nothing about
    // the chosen item, neither its own nor that of a screen next to it.
    assert_eq!((texts(&one, 0), texts(&one, 2)), ((vec!["item 2"], vec![]), (vec!["chosen 2"], vec![])));
    assert_eq!(texts(&four, 0), (vec!["chosen 0", "item 1", "item 2"], vec![]));
    let few = walk(menu(0), WalkLimits { label_bytes: 40, ..WalkLimits::default() });
    assert_eq!(few.screens[..3].iter().map(|screen| (screen.labels.len(), screen.more_labels)).collect::<Vec<_>>(), [(1, 2), (1, 2), (0, 3)]);
    assert_eq!(whole.playlists, few.playlists);
}

/// Follows every path over the steps of the screens, and checks that a
/// screen plays the item it shows as chosen.
fn assert_steps_tell_the_paths(map: &MenuMap) {
    for list in &map.playlists {
        for path in &list.paths {
            let mut at = 0;
            let mut last: Option<&MenuStep> = None;
            for key in &path.keys {
                assert_eq!(key.screen, at, "{path:?} {map:#?}");
                let step = map.screens[at].steps.iter().find(|step| (step.key, step.wait) == (key.key, key.wait));
                let step = step.unwrap_or_else(|| panic!("no step for {key:?} {map:#?}"));
                match step.led {
                    KeyLed::Screen(to) | KeyLed::Woke(to) => at = to,
                    KeyLed::Stayed | KeyLed::Playback | KeyLed::OtherTitle(_) | KeyLed::Ended | KeyLed::Unrecorded | KeyLed::Cancelled => {}
                }
                last = Some(step);
            }
            assert!(last.is_some_and(|step| step.plays.iter().any(|played| played.playlist == list.playlist)), "{path:?}");
        }
    }
    for (number, screen) in map.screens.iter().enumerate() {
        let chosen = texts(map, number).0.into_iter().find_map(|text| text.strip_prefix("chosen ")?.parse::<u32>().ok());
        if let (Some(chosen), Some(enter)) = (chosen, screen.steps.iter().find(|step| step.key == Enter))
            && let Some(played) = enter.plays.first()
        {
            assert_eq!(played.playlist, 100 + chosen, "screen {number} {map:#?}");
        }
    }
}

#[test]
fn the_steps_reproduce_every_path() {
    for disc in [menu(0), menu(1), menu_of(Parts { deaf: 20_000, ..PLAIN })] {
        assert_steps_tell_the_paths(&walk(disc, WalkLimits::default()));
    }
}

#[test]
fn a_menu_that_is_deaf_at_first_is_the_same_without_kept_runs() {
    let kept = walk(menu_of(Parts { deaf: 20_000, ..PLAIN }), WalkLimits::default());
    let replayed = walk(menu_of(Parts { deaf: 20_000, ..PLAIN }), WalkLimits { snapshot_bytes: 0, ..WalkLimits::default() });
    assert_steps_tell_the_paths(&replayed);
    assert_eq!(kept.playlists.iter().map(|list| list.playlist).collect::<Vec<_>>(), [100, 101, 102], "{kept:#?}");
    assert_eq!((&kept.playlists, &kept.screens), (&replayed.playlists, &replayed.screens));
    assert_eq!(replayed.faults, []);
    // The late key also moved the menu on.
    let woken = &kept.screens[0].steps[0];
    assert_eq!((woken.key, woken.wait, woken.led), (Right, KeyWait::Long, KeyLed::Screen(1)));
    // Back on the first item, which takes keys by now.
    let KeyLed::Screen(back) = kept.screens[1].steps[2].led else { panic!("{kept:#?}") };
    assert_ne!(back, 0);
    assert_eq!((&kept.screens[back].labels, kept.screens[back].steps[4].plays[0].playlist), (&kept.screens[0].labels, 100));
}

/// How a screen's things look, apart from where they are.
fn looks(labels: &[Labelled], which: &[usize]) -> Vec<Label> {
    which.iter().map(|at| labels[*at].label.clone()).collect()
}

/// The menu painted by `paint`, once it is known to have every item.
fn painted(paint: &dyn Fn(&mut Code), limits: &Limits) -> MenuMap {
    let mut disc = menu_of(Parts { paint: Some(paint), ..PLAIN });
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    png.extend([0, 0, 0, 40, 0, 0, 0, 20, 8, 6, 0, 0, 0, 0, 0, 0, 0]);
    disc.insert("BDMV/AUXDATA/b.png", png);
    let map = walk_menu(Rc::new(disc), limits.clone(), &WalkLimits::default()).expect("a disc with a menu");
    assert_eq!(map.playlists.iter().map(|list| list.playlist).collect::<Vec<_>>(), [100, 101, 102], "{map:#?}");
    map
}

#[test]
fn an_item_chosen_by_its_colour_alone_is_found() {
    let paint = |code: &mut Code| {
        let item = |color: &'static str| {
            move |code: &mut Code| {
                pick(code, color);
                draw(code, "item");
            }
        };
        items(code, |_| {}, item("red"), item("white"));
    };
    let first = &painted(&paint, &Limits::default()).screens[0];
    assert_eq!(first.highlighted, [0]);
    let Label::Text { text, is_cut, size, color, alpha } = &first.labels[0].label else { panic!("{first:#?}") };
    assert_eq!((&**text, *is_cut, *size > 0, *color, *alpha), ("item", false, true, 0xff_0000, 255));
}

#[test]
fn an_item_chosen_by_its_alpha_alone_is_found() {
    let fills = |code: &mut Code| {
        let item = |halves: i32| {
            move |code: &mut Code| {
                show_halves(code, halves);
                fill(code, 10, 50, 20);
            }
        };
        items(code, |code| draw(code_at_start(code), "title"), item(2), item(1));
    };
    let first = &painted(&fills, &Limits::default()).screens[0];
    assert_eq!(looks(&first.labels, &first.highlighted), [Label::Fill { color: 0xff_ffff, alpha: 255 }]);
    assert_eq!(looks(&first.labels, &[2]), [Label::Fill { color: 0xff_ffff, alpha: 127 }]);

    let images = |code: &mut Code| {
        let item = |halves: i32| {
            move |code: &mut Code| {
                show_halves(code, halves);
                code.op(op::ALOAD_1).call(op::STATIC, "java/awt/Toolkit", "getDefaultToolkit", "()Ljava/awt/Toolkit;").text("/disc/BDMV/AUXDATA/b.png");
                code.call(op::VIRTUAL, "java/awt/Toolkit", "getImage", "(Ljava/lang/String;)Ljava/awt/Image;").int(100);
                top(code, 0);
                code.op(0x01).call(op::VIRTUAL, "java/awt/Graphics", "drawImage", "(Ljava/awt/Image;IILjava/awt/image/ImageObserver;)Z").op(op::POP);
            }
        };
        items(code, |_| {}, item(2), item(1));
    };
    let first = &painted(&images, &Limits::default()).screens[0];
    let source = Rect { x: 0, y: 0, width: 40, height: 20 };
    assert_eq!(looks(&first.labels, &first.highlighted), [Label::Image { name: "BDMV/AUXDATA/b.png".into(), source, alpha: 255, xor: 0 }]);
    assert_eq!(looks(&first.labels, &[1]), [Label::Image { name: "BDMV/AUXDATA/b.png".into(), source, alpha: 127, xor: 0 }]);
    assert_eq!(first.labels[0].place, Rect { x: 100, y: 100, width: 40, height: 20 });
}

/// Item 0, for what is drawn before the items.
fn code_at_start<'a, 'b>(code: &'a mut Code<'b>) -> &'a mut Code<'b> {
    code.int(0).local(op::ISTORE, 2)
}

#[test]
fn a_line_of_one_pixel_makes_another_screen() {
    let paint = |code: &mut Code| {
        let chosen = |code: &mut Code| {
            draw(code, "item");
            fill(code, 11, 50, 1);
        };
        items(code, |_| {}, chosen, |code| draw(code, "item"));
    };
    let first = &painted(&paint, &Limits::default()).screens[0];
    let line = Rect { x: 100, y: 111, width: 50, height: 1 };
    let chosen: Vec<_> = first.highlighted.iter().map(|at| (first.labels[*at].place, first.labels[*at].seen.clone())).collect();
    assert_eq!(chosen, [(line, vec![line])]);
}

#[test]
fn a_background_in_many_parts_is_one_label() {
    let paint = |code: &mut Code| {
        let background = |code: &mut Code| {
            pick(code, "blue");
            code.op(op::ALOAD_1).ops(&[0x03, 0x03]).int(1920).int(1080).call(op::VIRTUAL, "java/awt/Graphics", "fillRect", "(IIII)V");
            pick(code, "white");
        };
        let item = |text: &'static str| {
            move |code: &mut Code| {
                fill(code, 10, 50, 20);
                draw(code, text);
            }
        };
        items(code, background, item("chosen"), item("item"));
    };
    let first = &painted(&paint, &Limits::default()).screens[0];
    assert_eq!((first.labels.len(), first.more_labels), (7, 0), "{first:#?}");
    let background = &first.labels[0];
    assert_eq!((&background.label, background.place), (&Label::Fill { color: 0xff, alpha: 255 }, Rect { x: 0, y: 0, width: 1920, height: 1080 }));
    assert!(background.seen.len() > 3);
    let area: i32 = background.seen.iter().map(|part| part.width * part.height).sum();
    assert_eq!(area, 1920 * 1080 - 3 * 50 * 20);
}

#[test]
fn things_dropped_from_a_full_surface_are_counted() {
    let map = walk_menu(Rc::new(menu(0)), Limits { surface_items: 2, ..Limits::default() }, &WalkLimits::default()).expect("a disc with a menu");
    let first = &map.screens[0];
    assert_eq!((texts(&map, 0), first.more_labels), ((vec!["item 1", "item 2"], vec![]), 1));
}

#[test]
fn a_long_text_is_cut_and_still_tells_screens_apart() {
    let map = walk_menu(Rc::new(menu(0)), Limits { drawn_text_units: 4, ..Limits::default() }, &WalkLimits::default()).expect("a disc with a menu");
    assert_eq!(map.playlists.iter().map(|list| list.playlist).collect::<Vec<_>>(), [100, 101, 102]);
    let cut = |label: &Labelled| match &label.label {
        Label::Text { text, is_cut: true, .. } => text.clone(),
        other => panic!("{other:?}"),
    };
    let texts: Vec<Rc<str>> = map.screens[..3].iter().flat_map(|screen| screen.labels.iter().map(cut)).collect();
    assert_eq!(texts[..3].iter().map(|text| &**text).collect::<Vec<_>>(), ["chos", "item", "item"]);
    // One text is held once.
    assert!(texts.iter().all(|text| texts.iter().all(|other| (text == other) == Rc::ptr_eq(text, other))));
}

/// What each item of the menu, from the first on, plays with.
fn choices(play: &dyn Fn(&mut Code)) -> Vec<(u32, StreamChoice)> {
    entered(menu_of(Parts { play: Some(play), ..PLAIN })).into_iter().map(|played| (played.playlist, played.choice)).collect()
}

/// What enter played on each of the three items.
fn entered(disc: MemoryDisc) -> Vec<Played> {
    let map = walk(disc, WalkLimits::default());
    let enters = map.screens[..3].iter().map(|screen| screen.steps.iter().find(|step| step.key == Enter).expect("enter was pressed"));
    enters.flat_map(|step| step.plays.clone()).collect()
}

/// What each item selected, and the audio and subtitle in force with it.
fn selected(disc: MemoryDisc) -> Vec<(KeySelected, Option<u32>, Option<u32>)> {
    let mut found: Vec<_> = entered(disc).into_iter().map(|played| (played.selected, played.choice.audio, played.choice.subtitle)).collect();
    found.sort_by_key(|(selected, audio, _)| (selected.audio, *audio));
    found
}

#[test]
fn a_play_tells_what_the_disc_selected_and_not_what_the_player_picked() {
    // 0 names no stream, so the player picks the first for that item.
    let mut disc = menu_of(Parts {
        play: Some(&|code| {
            ending_in_chosen(code, "bd://0.PLAYLIST:00100.A1:");
            play(code);
        }),
        ..PLAIN
    });
    disc.insert("BDMV/PLAYLIST/00100.mpls", playlist_with(3_000, &["eng", "fra", "deu"], &["eng"]));
    let of = |audio| KeySelected { audio, ..KeySelected::default() };
    assert_eq!(selected(disc), [(of(None), Some(1), Some(1)), (of(Some(1)), Some(1), Some(1)), (of(Some(2)), Some(2), Some(1))]);
}

#[test]
fn a_stream_the_item_does_not_have_was_not_selected() {
    let mut disc = menu_of(Parts {
        play: Some(&|code| {
            ending_in_chosen(code, "bd://0.PLAYLIST:00100.A1:1");
            play(code);
        }),
        ..PLAIN
    });
    disc.insert("BDMV/PLAYLIST/00100.mpls", playlist_with(3_000, &["eng"], &[]));
    assert_eq!(selected(disc), [(KeySelected::default(), Some(1), None); 3]);
}

#[test]
fn what_was_in_force_when_the_key_was_pressed_was_not_selected_by_it() {
    let disc = menu_of(Parts {
        first: &|code| {
            code.text("bd://0.PLAYLIST:00300.A1:11&P:3");
            play(code);
        },
        play: Some(&|code| {
            ending_in_chosen(code, "bd://0.PLAYLIST:00100.P:3&A1:1");
            play(code);
        }),
        ..PLAIN
    });
    let of = |audio| KeySelected { audio, ..KeySelected::default() };
    assert_eq!(selected(disc), [(of(None), Some(11), Some(3)), (of(Some(10)), Some(10), Some(3)), (of(Some(12)), Some(12), Some(3))]);
}

#[test]
fn items_that_differ_only_in_language_play_with_different_streams() {
    let found = choices(&|code| {
        ending_in_chosen(code, "bd://0.PLAYLIST:00100.P:3&A1:1");
        play(code);
    });
    let with = |audio| (100, StreamChoice { audio: Some(audio), subtitle: Some(3), ..StreamChoice::default() });
    // The walk finds the last item, to the left, after the second.
    let mut audio: Vec<_> = found;
    audio.sort_by_key(|(_, choice)| choice.audio);
    assert_eq!(audio, [with(10), with(11), with(12)]);
}

#[test]
fn a_choice_made_while_the_playlist_plays_is_kept() {
    let choose = |code: &mut Code| {
        code.class(op::NEW, "javax/media/MediaLocator").op(op::DUP).text("bd://0.PLAYLIST:00100");
        code.call(op::SPECIAL, "javax/media/MediaLocator", "<init>", "(Ljava/lang/String;)V");
        code.call(op::STATIC, "javax/media/Manager", "createPlayer", "(Ljavax/media/MediaLocator;)Ljavax/media/Player;").local(op::ASTORE, 4);
        code.local(op::ALOAD, 4).interface("javax/media/Player", "start", "()V", 1);
        sleep(code, 1_000);
        code.local(op::ALOAD, 4).text("org.bluray.media.AngleControl");
        code.interface("javax/media/Controller", "getControl", "(Ljava/lang/String;)Ljavax/media/Control;", 2);
        code.op(op::ALOAD_0).field(op::GETFIELD, MAIN, "chosen", "I").int(1).op(op::IADD);
        code.interface("org/bluray/media/AngleControl", "selectAngle", "(I)V", 2);
    };
    let found = entered(menu_of(Parts { play: Some(&choose), ..PLAIN }));
    let mut angles: Vec<_> = found.into_iter().map(|played| (played.choice.angle, played.selected.angle)).collect();
    angles.sort_unstable();
    assert_eq!(angles, [(1, None), (2, Some(2)), (3, Some(3))]);
}

/// Goes on to playlist 300 three seconds after an item's own.
fn go_on(code: &mut Code) {
    sleep(code, 3_000);
    code.text("bd://0.PLAYLIST:00300");
    play(code);
}

#[test]
fn what_one_key_plays_is_bounded_and_counted() {
    let limits = WalkLimits { plays_per_step: 1, ..WalkLimits::default() };
    let map = walk(menu_of(Parts { after: &go_on, ..PLAIN }), limits);
    let enter = &map.screens[0].steps[4];
    assert_eq!((enter.plays.iter().map(|played| played.playlist).collect::<Vec<_>>(), enter.more_plays), (vec![100], 1), "{map:#?}");
    let after = map.playlists.iter().find(|list| list.playlist == 300).expect("the second playlist");
    assert_eq!((after.paths.len(), after.more_paths > 0, &map.unreached), (0, true, &vec![]));
    let whole = walk(menu_of(Parts { after: &go_on, ..PLAIN }), WalkLimits::default());
    assert_eq!(whole.screens[0].steps[4].plays.iter().map(|played| played.playlist).collect::<Vec<_>>(), [100, 300]);
    assert_eq!(whole.background, []);
}

#[test]
fn a_loop_that_starts_before_its_menu_shows_is_background_too() {
    let after = |code: &mut Code| {
        go_on(code);
        sleep(code, 3_000);
        code.op(op::ALOAD_0).int(1).call(op::VIRTUAL, MAIN, "setVisible", "(Z)V");
    };
    let map = walk(menu_of(Parts { after: &after, ..PLAIN }), WalkLimits::default());
    let enter = &map.screens[0].steps[4];
    assert_eq!(enter.plays.iter().map(|played| played.playlist).collect::<Vec<_>>(), [100, 300], "{map:#?}");
    let KeyLed::Screen(back) = enter.led else { panic!("{enter:?}") };
    assert_eq!((map.screens[back].playing, map.screens[back].labels.len()), (Some(300), 3));
    assert_eq!((&map.background, &map.startup), (&vec![300], &vec![]));
}

#[test]
fn a_step_tells_a_film_and_a_title_that_is_not_java() {
    let mut disc = menu(0);
    // The top menu becomes title 0 of a movie object, and the menu runs in
    // title 1.
    let mut index = super::assemble::index();
    index[94] = 0x40;
    disc.insert("BDMV/index.bdmv", index);
    let map = walk(disc, WalkLimits::default());
    let steps = &map.screens[0].steps;
    assert_eq!((map.screens[0].title, steps[4].plays[0].playlist, steps[4].led), (1, 100, KeyLed::Playback), "{map:#?}");
    assert_eq!((steps[5].key, steps[5].led), (TopMenu, KeyLed::OtherTitle(0)));
    assert_eq!(map.other_titles, [0]);
}

#[test]
fn a_menu_that_sleeps_through_the_first_key_is_walked() {
    let map = walk(menu(1), WalkLimits::default());
    let found: Vec<_> = map.playlists.iter().map(|list| list.playlist).collect();
    assert_eq!(found, [100, 101, 102], "{map:#?}");
    assert_eq!(keys(&map.playlists[0].paths[0]), [Right, Enter]);
    // Awake it is a screen of its own, which shows the same.
    let asleep = &map.screens[0];
    let KeyLed::Woke(awake) = asleep.steps[0].led else { panic!("{map:#?}") };
    let awake = &map.screens[awake];
    assert_eq!((asleep.steps[0].wait, &asleep.labels, &asleep.highlighted), (KeyWait::Long, &awake.labels, &awake.highlighted));
    assert_eq!((awake.highlighted.as_slice(), awake.steps[4].plays[0].playlist), ([0].as_slice(), 100));
    assert!(asleep.steps[1..5].iter().all(|step| step.led == KeyLed::Stayed && step.plays.is_empty()));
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
        assert!(map.screens.iter().all(|screen| screen.highlighted.is_empty()));
        assert_eq!(map.untried, map.screens.iter().filter(|screen| screen.untried == Some(Untried::Cancelled)).count());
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
    let shallow = walk(menu(0), WalkLimits { depth: 1, ..WalkLimits::default() });
    assert_eq!((shallow.screens[0].untried, shallow.screens[0].steps[0].led), (None, KeyLed::Screen(1)));
    assert_eq!((shallow.screens[1].untried, shallow.screens[1].steps.len()), (Some(Untried::Depth), 0));
    assert_eq!(shallow.untried, shallow.screens.len() - 1);
    let single = walk(menu(0), WalkLimits { screens: 1, ..WalkLimits::default() });
    assert_eq!((single.screens.len(), single.screens[0].steps[0].led, single.untried), (1, KeyLed::Unrecorded, 0));
    let early = walk(menu(0), WalkLimits { instructions: 1, ..WalkLimits::default() });
    assert_eq!((early.screens[0].untried, early.untried), (Some(Untried::Instructions), 1));
    // Keys with no meaning on the screen change nothing.
    let map = walk(menu(0), WalkLimits::default());
    assert!(map.playlists.iter().all(|list| list.paths.iter().all(|path| !keys(path).contains(&Up) && !keys(path).contains(&Down))));
}
