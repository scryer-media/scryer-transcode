//! Events, listeners and the event thread, and what the platform's
//! constructors and factories keep of what they are given.

use super::assemble::{ClassBuilder, Code, PUBLIC, disc, java_object_with, op, playlist, playlist_of, playlist_with};
use super::{MAIN, SECOND, lifecycle, out, program, run, run_with, told};
use crate::limits::Limits;
use crate::machine::{Step, run_script};
use crate::player::keys::RemoteKey;
use crate::record::{EventKind, StreamKind};
use std::rc::Rc;

const IFNULL: u8 = 0xc6;
const KEYS: &str = "(Ljava/awt/event/KeyEvent;)V";
const FOCUS: &str = "(Ljava/awt/event/FocusEvent;)V";
const ANY: &str = "(Ljava/awt/AWTEvent;)V";

/// Tells the number of the event in local 1.
fn tell_id(code: &mut Code, register: i32) {
    out(code, register, |code| {
        code.op(op::ALOAD_1).call(op::VIRTUAL, "java/awt/AWTEvent", "getID", "()I");
    });
}

/// Tells whether the text on the stack is `text`.
fn is_text(code: &mut Code, text: &str) {
    code.text(text).call(op::VIRTUAL, "java/lang/String", "equals", "(Ljava/lang/Object;)Z");
}

pub(super) fn create(code: &mut Code, class: &str) {
    code.class(op::NEW, class).op(op::DUP).call(op::SPECIAL, class, "<init>", "()V");
}

/// A focused component that listens to its keys and takes events itself.
/// It tells 0 from `processEvent`, 1 from `processKeyEvent`, 2 as the
/// listener and 3 from `processFocusEvent`.
fn taker(goes_on: bool) -> ClassBuilder {
    let mut class = ClassBuilder::new(MAIN, "java/awt/Component");
    class.implements("javax/tv/xlet/Xlet").implements("java/awt/event/KeyListener").constructor();
    lifecycle(&mut class);
    class.method(PUBLIC, "startXlet", "()V", |code| {
        code.op(op::ALOAD_0).long(4).call(op::VIRTUAL, MAIN, "enableEvents", "(J)V");
        code.op(op::ALOAD_0).op(op::ALOAD_0).call(op::VIRTUAL, MAIN, "addKeyListener", "(Ljava/awt/event/KeyListener;)V");
        code.call(op::STATIC, "org/havi/ui/HSceneFactory", "getInstance", "()Lorg/havi/ui/HSceneFactory;");
        code.call(op::VIRTUAL, "org/havi/ui/HSceneFactory", "getDefaultHScene", "()Lorg/havi/ui/HScene;").op(op::ALOAD_0);
        code.call(op::VIRTUAL, "org/havi/ui/HScene", "add", "(Ljava/awt/Component;)Ljava/awt/Component;").op(op::POP);
        code.op(op::ALOAD_0).call(op::VIRTUAL, MAIN, "requestFocus", "()V").op(op::RETURN);
    });
    for (register, name, descriptor, goes_on) in [(0, "processEvent", ANY, true), (1, "processKeyEvent", KEYS, goes_on), (3, "processFocusEvent", FOCUS, true)]
    {
        class.method(PUBLIC, name, descriptor, |code| {
            tell_id(code, register);
            if goes_on {
                code.op(op::ALOAD_0).op(op::ALOAD_1).call(op::SPECIAL, "java/awt/Component", name, descriptor);
            }
            code.op(op::RETURN);
        });
    }
    for name in ["keyPressed", "keyTyped", "keyReleased"] {
        class.method(PUBLIC, name, KEYS, |code| {
            tell_id(code, 2);
            code.op(op::RETURN);
        });
    }
    class
}

fn press(class: &mut ClassBuilder) -> Vec<(u16, i32)> {
    let steps = [Step::Wait(SECOND), Step::Press(RemoteKey::Enter), Step::Wait(SECOND)];
    let record = run_script(Rc::new(disc("sample.Main", &[class.build()])), Limits::default(), &steps).expect("a disc that starts");
    assert_eq!(record.missing, []);
    told(&record)
}

#[test]
fn a_component_takes_its_events_before_its_listeners() {
    assert_eq!(press(&mut taker(true)), [(0, 1004), (3, 1004), (0, 401), (1, 401), (2, 401), (0, 400), (1, 400), (2, 400), (0, 402), (1, 402), (2, 402)]);
}

#[test]
fn a_component_that_keeps_its_events_leaves_its_listeners_out() {
    assert_eq!(press(&mut taker(false)), [(0, 1004), (3, 1004), (0, 401), (1, 401), (0, 400), (1, 400), (0, 402), (1, 402)]);
}

#[test]
fn a_chain_calls_each_listener_in_turn() {
    const LISTENER: &str = "Ljava/awt/event/ActionListener;";
    let mut heard = ClassBuilder::new("sample/Heard", "java/lang/Object");
    heard.implements("java/awt/event/ActionListener").field(0, "number", "I");
    heard.method(PUBLIC, "<init>", "(I)V", |code| {
        code.op(op::ALOAD_0).call(op::SPECIAL, "java/lang/Object", "<init>", "()V");
        code.op(op::ALOAD_0).local(op::ILOAD, 1).field(op::PUTFIELD, "sample/Heard", "number", "I").op(op::RETURN);
    });
    heard.method(PUBLIC, "actionPerformed", "(Ljava/awt/event/ActionEvent;)V", |code| {
        out(code, 1, |code| {
            code.op(op::ALOAD_0).field(op::GETFIELD, "sample/Heard", "number", "I");
        });
        code.op(op::RETURN);
    });
    let mut main = program(|code| {
        let change = |code: &mut Code, name: &str, local: u8| {
            code.local(op::ALOAD, 1).local(op::ALOAD, local);
            code.call(op::STATIC, "java/awt/AWTEventMulticaster", name, &format!("({LISTENER}{LISTENER}){LISTENER}")).local(op::ASTORE, 1);
        };
        let fire = |code: &mut Code| {
            code.local(op::ALOAD, 1).class(op::NEW, "java/awt/event/ActionEvent").op(op::DUP).op(op::ALOAD_0).int(1001).text("go");
            code.call(op::SPECIAL, "java/awt/event/ActionEvent", "<init>", "(Ljava/lang/Object;ILjava/lang/String;)V");
            code.interface("java/awt/event/ActionListener", "actionPerformed", "(Ljava/awt/event/ActionEvent;)V", 2);
        };
        for number in 2..=4 {
            code.class(op::NEW, "sample/Heard").op(op::DUP).int(number * 10).call(op::SPECIAL, "sample/Heard", "<init>", "(I)V");
            code.local(op::ASTORE, number as u8);
        }
        // Nothing, and then the first listener alone.
        code.op(0x01).local(op::ASTORE, 1);
        for local in 2..=4 {
            change(code, "add", local);
        }
        fire(code);
        change(code, "remove", 3);
        fire(code);
        change(code, "remove", 2);
        fire(code);
    });
    let record = run(&[main.build(), heard.build()]);
    assert_eq!(told(&record), [(1, 20), (1, 30), (1, 40), (1, 20), (1, 40), (1, 40)]);
    assert_eq!(record.missing, []);
}

#[test]
fn work_given_to_the_event_thread_is_done_when_the_call_returns() {
    const QUEUE: &str = "java/awt/EventQueue";
    let work = |name: &str, write: &dyn Fn(&mut Code)| {
        let mut class = ClassBuilder::new(name, "java/lang/Object");
        class.implements("java/lang/Runnable").constructor().method(PUBLIC, "run", "()V", |code| {
            write(code);
            code.op(op::RETURN);
        });
        class.build()
    };
    let hand_over = |code: &mut Code, name: &str| {
        create(code, name);
        code.call(op::STATIC, QUEUE, "invokeAndWait", "(Ljava/lang/Runnable;)V");
    };
    let slow = work("sample/Slow", &|code| {
        code.long(1_000).call(op::STATIC, "java/lang/Thread", "sleep", "(J)V");
        out(code, 1, |code| {
            code.call(op::STATIC, QUEUE, "isDispatchThread", "()Z");
        });
    });
    let failing = work("sample/Failing", &|code| {
        code.int(1).int(0).op(op::IDIV).op(op::POP);
    });
    // From the event thread itself the call is refused, not waited for.
    let inner = work("sample/Inner", &|code| {
        let (start, end, caught) = (code.place(), code.place(), code.place());
        code.here(start);
        hand_over(code, "sample/Slow");
        code.op(op::RETURN).here(end).here(caught).op(op::POP);
        out(code, 4, |code| {
            code.int(1);
        });
        code.handler(start, end, caught, "java/lang/Error");
    });
    let mut main = program(|code| {
        hand_over(code, "sample/Slow");
        out(code, 2, |code| {
            code.int(1);
        });
        hand_over(code, "sample/Inner");
        let (start, end, caught) = (code.place(), code.place(), code.place());
        code.here(start);
        hand_over(code, "sample/Failing");
        code.op(op::RETURN).here(end).here(caught).local(op::ASTORE, 1);
        out(code, 3, |code| {
            code.local(op::ALOAD, 1);
            code.call(op::VIRTUAL, "java/lang/reflect/InvocationTargetException", "getTargetException", "()Ljava/lang/Throwable;");
            code.call(op::VIRTUAL, "java/lang/Object", "getClass", "()Ljava/lang/Class;");
            code.call(op::VIRTUAL, "java/lang/Class", "getName", "()Ljava/lang/String;");
            is_text(code, "java.lang.ArithmeticException");
        });
        code.handler(start, end, caught, "java/lang/reflect/InvocationTargetException");
    });
    let record = run(&[main.build(), slow, failing, inner]);
    assert_eq!(told(&record), [(1, 1), (2, 1), (4, 1), (3, 1)], "{:#?}", record.events);
    assert_eq!(record.missing, []);
}

#[test]
fn havi_components_keep_the_place_they_are_made_with() {
    let classes = [("sample/Box", "org/havi/ui/HComponent", 10), ("sample/Holder", "org/havi/ui/HContainer", 20)];
    let made = classes.map(|(name, parent, _)| {
        let mut class = ClassBuilder::new(name, parent);
        class.method(PUBLIC, "<init>", "()V", |code| {
            code.op(op::ALOAD_0).int(5).int(6).int(70).int(80).call(op::SPECIAL, parent, "<init>", "(IIII)V").op(op::RETURN);
        });
        class.build()
    });
    let mut main = program(|code| {
        for (name, _, first) in classes {
            create(code, name);
            code.local(op::ASTORE, 1);
            for (at, part) in (first..).zip(["getX", "getY", "getWidth", "getHeight"]) {
                out(code, at, |code| {
                    code.local(op::ALOAD, 1).call(op::VIRTUAL, "java/awt/Component", part, "()I");
                });
            }
        }
    });
    let [one, two] = made;
    let record = run(&[main.build(), one, two]);
    assert_eq!(told(&record), [(10, 5), (11, 6), (12, 70), (13, 80), (20, 5), (21, 6), (22, 70), (23, 80)]);
}

#[test]
fn a_font_is_found_by_its_identifier() {
    const FACTORY: &str = "org/dvb/ui/FontFactory";
    let mut main = program(|code| {
        create(code, FACTORY);
        code.local(op::ASTORE, 1);
        let find = |code: &mut Code, id: &str| {
            code.local(op::ALOAD, 1).text(id).call(op::VIRTUAL, FACTORY, "createFont", "(Ljava/lang/String;)Ljava/awt/Font;");
        };
        find(code, "00002");
        code.local(op::ASTORE, 2);
        for (register, part) in [(1, "getSize"), (2, "getStyle")] {
            out(code, register, |code| {
                code.local(op::ALOAD, 2).call(op::VIRTUAL, "java/awt/Font", part, "()I");
            });
        }
        out(code, 3, |code| {
            code.local(op::ALOAD, 2).call(op::VIRTUAL, "java/awt/Font", "getName", "()Ljava/lang/String;");
            is_text(code, "Second");
        });
        // A font that is not there is no error.
        let none = code.place();
        find(code, "00009");
        code.jump(IFNULL, none).op(op::RETURN).here(none);
        out(code, 4, |code| {
            code.int(1);
        });
    });
    let mut disc = disc("sample.Main", &[main.build()]);
    let index = "<fontdirectory><font><name>First</name><filename>00001.otf</filename></font>\
                 <font><name>Second</name><style>BOLD</style><filename>00002.otf</filename></font></fontdirectory>";
    disc.insert("BDMV/AUXDATA/dvb.fontindex", index.as_bytes());
    assert_eq!(told(&run_with(disc, Limits::default())), [(1, 12), (2, 0), (3, 1), (4, 1)]);
}

#[test]
fn a_locator_keeps_the_streams_it_names() {
    const LOCATOR: &str = "org/bluray/net/BDLocator";
    let tell = |code: &mut Code, register: i32, part: &str| {
        out(code, register, |code| {
            code.local(op::ALOAD, 1).call(op::VIRTUAL, LOCATOR, part, "()I");
        });
    };
    let mut main = program(|code| {
        code.class(op::NEW, LOCATOR).op(op::DUP).text("bd://1.PLAYLIST:00100.P:3&A1:2").call(op::SPECIAL, LOCATOR, "<init>", "(Ljava/lang/String;)V");
        code.local(op::ASTORE, 1);
        tell(code, 1, "getPrimaryAudioStreamNumber");
        tell(code, 2, "getPGTextStreamNumber");
        tell(code, 3, "getSecondaryVideoStreamNumber");
        tell(code, 4, "getComponentTagsCount");
        code.local(op::ALOAD, 1).int(4).call(op::VIRTUAL, LOCATOR, "setPrimaryAudioStreamNumber", "(I)V");
        out(code, 5, |code| {
            code.local(op::ALOAD, 1).call(op::VIRTUAL, LOCATOR, "toExternalForm", "()Ljava/lang/String;");
            is_text(code, "bd://1.PLAYLIST:00100.A1:4&P:3");
        });
    });
    let record = run(&[main.build()]);
    assert_eq!(told(&record), [(1, 2), (2, 3), (3, -1), (4, 2), (5, 1)]);
    assert_eq!(record.missing, []);
}

const BD_LOCATOR: &str = "org/bluray/net/BDLocator";
const ACONST_NULL: u8 = 0x01;
const AALOAD: u8 = 0x32;
const ARRAY_LENGTH: u8 = 0xbe;

/// Leaves a disc locator read from `text` on the stack.
fn bd_locator(code: &mut Code, text: &str) {
    code.class(op::NEW, BD_LOCATOR).op(op::DUP).text(text).call(op::SPECIAL, BD_LOCATOR, "<init>", "(Ljava/lang/String;)V");
}

/// Tells 1 when `body`, which leaves nothing on the stack, throws `class`
/// and 0 when it does not throw.
pub(super) fn throws(code: &mut Code, register: i32, class: &str, body: impl FnOnce(&mut Code)) {
    let (start, end, handler, after) = (code.place(), code.place(), code.place(), code.place());
    code.here(start);
    body(code);
    code.here(end);
    out(code, register, |code| {
        code.int(0);
    });
    code.jump(op::GOTO, after).here(handler).op(op::POP);
    out(code, register, |code| {
        code.int(1);
    });
    code.here(after).handler(start, end, handler, class);
}

#[test]
fn a_locator_given_by_number_names_an_archive_or_a_sound() {
    let mut main = program(|code| {
        for (at, (title, jar, sound, text)) in [(2, 5, -1, "bd://2.JAR:00005"), (-1, -1, 31, "bd://SOUND:1f")].into_iter().enumerate() {
            let register = 10 * at as i32;
            code.class(op::NEW, BD_LOCATOR).op(op::DUP).op(ACONST_NULL).int(title).int(jar).int(sound);
            code.call(op::SPECIAL, BD_LOCATOR, "<init>", "(Ljava/lang/String;III)V").local(op::ASTORE, 1);
            for (part, name) in [(1, "getJarFileId"), (2, "getSoundId"), (3, "getPlayListId")] {
                out(code, register + part, |code| {
                    code.local(op::ALOAD, 1).call(op::VIRTUAL, BD_LOCATOR, name, "()I");
                });
            }
            out(code, register + 4, |code| {
                code.local(op::ALOAD, 1).call(op::VIRTUAL, BD_LOCATOR, "getUrl", "()Ljava/lang/String;");
                is_text(code, text);
            });
        }
        bd_locator(code, "bd://JAR:00001/a/b");
        code.local(op::ASTORE, 1);
        out(code, 21, |code| {
            code.local(op::ALOAD, 1).call(op::VIRTUAL, BD_LOCATOR, "getPathSegments", "()Ljava/lang/String;");
            is_text(code, "/a/b");
        });
        out(code, 22, |code| {
            code.local(op::ALOAD, 1).call(op::VIRTUAL, BD_LOCATOR, "getUrl", "()Ljava/lang/String;");
            is_text(code, "bd://JAR:00001/a/b");
        });
    });
    let record = run(&[main.build()]);
    assert_eq!(told(&record), [(1, 5), (2, -1), (3, -1), (4, 1), (11, -1), (12, 31), (13, -1), (14, 1), (21, 1), (22, 1)]);
    assert_eq!(record.missing, []);
}

#[test]
fn a_locator_that_is_not_valid_is_refused_when_it_is_made() {
    const INVALID: &str = "org/davic/net/InvalidLocatorException";
    let mut main = program(|code| {
        throws(code, 1, INVALID, |code| {
            bd_locator(code, "bd://1.PLAYLIST:00001.LATER:1");
            code.op(op::POP);
        });
        throws(code, 2, INVALID, |code| {
            code.class(op::NEW, BD_LOCATOR).op(op::DUP).op(ACONST_NULL).int(1).int(1).int(1);
            code.call(op::SPECIAL, BD_LOCATOR, "<init>", "(Ljava/lang/String;III)V").op(op::POP);
        });
        throws(code, 3, INVALID, |code| {
            bd_locator(code, "bd://1.PLAYLIST:00001.ITEM:2&A1:3");
            code.op(op::POP);
        });
        throws(code, 4, "javax/tv/locator/MalformedLocatorException", |code| {
            code.call(op::STATIC, "javax/tv/locator/LocatorFactory", "getInstance", "()Ljavax/tv/locator/LocatorFactory;").text("bd:/later");
            code.call(op::VIRTUAL, "javax/tv/locator/LocatorFactory", "createLocator", "(Ljava/lang/String;)Ljavax/tv/locator/Locator;").op(op::POP);
        });
    });
    let record = run(&[main.build()]);
    assert_eq!(told(&record), [(1, 1), (2, 1), (3, 0), (4, 1)]);
}

/// Tells how many playlists title 1 has, then the number, the items and the
/// locator of the last.
fn playlists_of_title(flags: u32, listed: &[&str]) -> Vec<(u16, i32)> {
    const TITLE: &str = "org/bluray/ti/Title";
    const LIST: &str = "org/bluray/ti/PlayList";
    let mut main = program(|code| {
        code.call(op::STATIC, "javax/tv/service/SIManager", "createInstance", "()Ljavax/tv/service/SIManager;");
        bd_locator(code, "bd://1");
        code.call(op::VIRTUAL, "javax/tv/service/SIManager", "getService", "(Ljavax/tv/locator/Locator;)Ljavax/tv/service/Service;").local(op::ASTORE, 1);
        code.local(op::ALOAD, 1).interface(TITLE, "getPlayLists", "()[Lorg/bluray/ti/PlayList;", 1).local(op::ASTORE, 2);
        out(code, 1, |code| {
            code.local(op::ALOAD, 2).op(ARRAY_LENGTH);
        });
        out(code, 2, |code| {
            code.local(op::ALOAD, 1).interface(TITLE, "hasAutoPlayList", "()Z", 1);
        });
        code.local(op::ALOAD, 2).local(op::ALOAD, 2).op(ARRAY_LENGTH).int(1).op(op::ISUB).op(AALOAD).local(op::ASTORE, 3);
        out(code, 3, |code| {
            code.local(op::ALOAD, 3).interface(LIST, "getId", "()I", 1);
        });
        code.local(op::ALOAD, 3).interface(LIST, "getPlayItems", "()[Lorg/bluray/ti/PlayItem;", 1).local(op::ASTORE, 4);
        out(code, 4, |code| {
            code.local(op::ALOAD, 4).op(ARRAY_LENGTH);
        });
        out(code, 5, |code| {
            code.local(op::ALOAD, 4).int(0).op(AALOAD).interface("javax/tv/service/SIElement", "getLocator", "()Ljavax/tv/locator/Locator;", 1);
            code.call(op::VIRTUAL, BD_LOCATOR, "getPlayItemId", "()I");
        });
        out(code, 6, |code| {
            code.local(op::ALOAD, 3).interface(LIST, "getFileName", "()Ljava/lang/String;", 1);
            is_text(code, "00300");
        });
    });
    let mut disc = disc("sample.Main", &[main.build()]);
    disc.insert("BDMV/BDJO/00001.bdjo", java_object_with("sample.Main", flags, listed));
    for number in [100, 200, 300] {
        disc.insert(format!("BDMV/PLAYLIST/{number:05}.mpls"), playlist(60));
    }
    let record = run_with(disc, Limits::default());
    assert_eq!(record.missing, []);
    told(&record)
}

#[test]
fn a_title_tells_the_playlists_it_may_play() {
    assert_eq!(playlists_of_title(1 << 20, &[]), [(1, 3), (2, 0), (3, 300), (4, 1), (5, 0), (6, 1)]);
    assert_eq!(playlists_of_title(1 << 19, &["00100", "00300"]), [(1, 2), (2, 1), (3, 300), (4, 1), (5, 0), (6, 1)]);
}

#[test]
fn a_stream_is_selected_by_the_locator_that_names_it() {
    const CONTROL: &str = "javax/tv/media/MediaSelectControl";
    const INVALID: &str = "javax/tv/locator/InvalidLocatorException";
    let call = |code: &mut Code, name: &str, texts: &[&str]| {
        code.local(op::ALOAD, 2);
        for text in texts {
            bd_locator(code, text);
        }
        code.interface(CONTROL, name, &format!("({})V", "Ljavax/tv/locator/Locator;".repeat(texts.len())), 1 + texts.len() as u8);
    };
    let mut main = program(|code| {
        code.class(op::NEW, "javax/media/MediaLocator").op(op::DUP).text("bd://0.PLAYLIST:00100");
        code.call(op::SPECIAL, "javax/media/MediaLocator", "<init>", "(Ljava/lang/String;)V");
        code.call(op::STATIC, "javax/media/Manager", "createPlayer", "(Ljavax/media/MediaLocator;)Ljavax/media/Player;").local(op::ASTORE, 1);
        code.local(op::ALOAD, 1).interface("javax/media/Player", "start", "()V", 1);
        code.long(1_000).call(op::STATIC, "java/lang/Thread", "sleep", "(J)V");
        code.local(op::ALOAD, 1).text("javax.tv.media.MediaSelectControl");
        code.interface("javax/media/Controller", "getControl", "(Ljava/lang/String;)Ljavax/media/Control;", 2).local(op::ASTORE, 2);
        throws(code, 1, INVALID, |code| call(code, "select", &["bd://0.PLAYLIST:00100.A1:2"]));
        // There is no ninth, it names another playlist, and it names two.
        throws(code, 2, INVALID, |code| call(code, "select", &["bd://0.PLAYLIST:00100.A1:9"]));
        throws(code, 3, INVALID, |code| call(code, "select", &["bd://0.PLAYLIST:00200.A1:1"]));
        throws(code, 4, INVALID, |code| call(code, "select", &["bd://0.PLAYLIST:00100.A1:1&P:1"]));
        throws(code, 5, INVALID, |code| call(code, "replace", &["bd://0.PLAYLIST:00100.A1:1", "bd://0.PLAYLIST:00100.A1:3"]));
        throws(code, 6, INVALID, |code| call(code, "replace", &["bd://0.PLAYLIST:00100.A1:2", "bd://0.PLAYLIST:00100.A1:3"]));
        for (register, name) in [(7, "add"), (8, "remove")] {
            throws(code, register, "javax/tv/service/selection/InvalidServiceComponentException", |code| call(code, name, &["bd://0.PLAYLIST:00100.A1:1"]));
        }
        // The audio and the subtitle.
        out(code, 9, |code| {
            code.local(op::ALOAD, 2).interface(CONTROL, "getCurrentSelection", "()[Ljavax/tv/locator/Locator;", 1).op(ARRAY_LENGTH);
        });
    });
    let mut disc = disc("sample.Main", &[main.build()]);
    disc.insert("BDMV/PLAYLIST/00100.mpls", playlist_with(60, &["eng", "fra", "deu"], &["eng"]));
    let record = run_with(disc, Limits::default());
    assert_eq!(told(&record), [(1, 0), (2, 1), (3, 1), (4, 1), (5, 1), (6, 0), (7, 1), (8, 1), (9, 2)]);
    let audio = record.events.iter().filter_map(|event| match event.kind {
        EventKind::StreamSelected { stream: StreamKind::PrimaryAudio, number, .. } => Some(number),
        _ => None,
    });
    assert_eq!(audio.collect::<Vec<_>>(), [2, 3]);
    assert_eq!(record.missing, []);
}

/// Tells what a component and a scene hear of their own changes: 1 as the
/// listener of the component, 2 of the scene, and 3 of its window.
#[test]
fn listeners_hear_what_happens_to_components_and_windows() {
    const SCENE: &str = "org/havi/ui/HScene";
    const COMPONENT: &str = "java/awt/Component";
    const COMPONENT_EVENT: &str = "(Ljava/awt/event/ComponentEvent;)V";
    const WINDOW_EVENT: &str = "(Ljava/awt/event/WindowEvent;)V";
    let mut heard = ClassBuilder::new("sample/Heard", "java/lang/Object");
    heard.implements("java/awt/event/ComponentListener").implements("java/awt/event/WindowListener").field(0, "number", "I");
    heard.method(PUBLIC, "<init>", "(I)V", |code| {
        code.op(op::ALOAD_0).call(op::SPECIAL, "java/lang/Object", "<init>", "()V");
        code.op(op::ALOAD_0).local(op::ILOAD, 1).field(op::PUTFIELD, "sample/Heard", "number", "I").op(op::RETURN);
    });
    let component = ["componentMoved", "componentResized", "componentShown", "componentHidden"].map(|name| (name, COMPONENT_EVENT));
    let window = ["windowOpened", "windowClosed", "windowActivated", "windowDeactivated"].map(|name| (name, WINDOW_EVENT));
    for (name, descriptor) in component.into_iter().chain(window) {
        heard.method(PUBLIC, name, descriptor, |code| {
            if descriptor == COMPONENT_EVENT {
                code.op(op::ALOAD_0).field(op::GETFIELD, "sample/Heard", "number", "I");
            } else {
                code.int(3);
            }
            code.op(op::ALOAD_1).call(op::VIRTUAL, "java/awt/AWTEvent", "getID", "()I").call(op::STATIC, MAIN, "out", "(II)V").op(op::RETURN);
        });
    }
    let mut plain = ClassBuilder::new("sample/Box", COMPONENT);
    plain.constructor();
    let listen = |code: &mut Code, local: u8, number: i32, name: &str, listener: &str| {
        code.local(op::ALOAD, local).class(op::NEW, "sample/Heard").op(op::DUP).int(number).call(op::SPECIAL, "sample/Heard", "<init>", "(I)V");
        code.call(op::VIRTUAL, COMPONENT, name, &format!("(L{listener};)V"));
    };
    let ints = |code: &mut Code, local: u8, name: &str, descriptor: &str, numbers: &[i32]| {
        code.local(op::ALOAD, local);
        for number in numbers {
            code.int(*number);
        }
        code.call(op::VIRTUAL, if local == 1 { COMPONENT } else { SCENE }, name, descriptor);
        // Time for the listeners.
        code.long(100).call(op::STATIC, "java/lang/Thread", "sleep", "(J)V");
    };
    let mut main = program(|code| {
        create(code, "sample/Box");
        code.local(op::ASTORE, 1);
        listen(code, 1, 1, "addComponentListener", "java/awt/event/ComponentListener");
        for bounds in [[0, 0, 10, 10], [0, 0, 10, 10], [5, 5, 10, 10], [1, 1, 20, 20]] {
            ints(code, 1, "setBounds", "(IIII)V", &bounds);
        }
        for visible in [1, 0, 0, 1] {
            ints(code, 1, "setVisible", "(Z)V", &[visible]);
        }
        code.call(op::STATIC, "org/havi/ui/HSceneFactory", "getInstance", "()Lorg/havi/ui/HSceneFactory;");
        code.call(op::VIRTUAL, "org/havi/ui/HSceneFactory", "getDefaultHScene", "()Lorg/havi/ui/HScene;").local(op::ASTORE, 2);
        listen(code, 2, 2, "addComponentListener", "java/awt/event/ComponentListener");
        code.local(op::ALOAD, 2).class(op::NEW, "sample/Heard").op(op::DUP).int(3).call(op::SPECIAL, "sample/Heard", "<init>", "(I)V");
        code.call(op::VIRTUAL, SCENE, "addWindowListener", "(Ljava/awt/event/WindowListener;)V");
        for visible in [1, 1, 0, 1] {
            ints(code, 2, "setVisible", "(Z)V", &[visible]);
        }
        ints(code, 2, "setActive", "(Z)V", &[0]);
        ints(code, 2, "dispose", "()V", &[]);
    });
    let record = run(&[main.build(), heard.build(), plain.build()]);
    assert_eq!(record.missing, []);
    let (resized, moved, shown, hidden) = (101, 100, 102, 103);
    let component = [(1, resized), (1, moved), (1, resized), (1, moved), (1, hidden), (1, shown)];
    let scene = [(2, shown), (3, 200), (3, 205), (2, hidden), (3, 206), (2, shown), (3, 205), (3, 206), (2, hidden), (3, 202)];
    assert_eq!(told(&record), [component.as_slice(), &scene].concat());
}

#[test]
fn a_font_measures_text_as_it_is_drawn() {
    const METRICS: &str = "java/awt/FontMetrics";
    const D2I: u8 = 0x8e;
    const IALOAD: u8 = 0x2e;
    let mut main = program(|code| {
        code.call(op::STATIC, "java/awt/Toolkit", "getDefaultToolkit", "()Ljava/awt/Toolkit;");
        code.class(op::NEW, "java/awt/Font").op(op::DUP).text("Dialog").int(0).int(20).call(op::SPECIAL, "java/awt/Font", "<init>", "(Ljava/lang/String;II)V");
        code.call(op::VIRTUAL, "java/awt/Toolkit", "getFontMetrics", "(Ljava/awt/Font;)Ljava/awt/FontMetrics;").local(op::ASTORE, 1);
        for name in ["getAscent", "getDescent", "getHeight", "getLeading", "getMaxAdvance", "getMaxDecent"] {
            out(code, 1, |code| {
                code.local(op::ALOAD, 1).call(op::VIRTUAL, METRICS, name, "()I");
            });
        }
        code.local(op::ALOAD, 1).text("Play").op(0x01);
        code.call(op::VIRTUAL, METRICS, "getStringBounds", "(Ljava/lang/String;Ljava/awt/Graphics;)Ljava/awt/geom/Rectangle2D;").local(op::ASTORE, 2);
        for name in ["getX", "getY", "getWidth", "getHeight"] {
            out(code, 2, |code| {
                code.local(op::ALOAD, 2).call(op::VIRTUAL, "java/awt/geom/Rectangle2D", name, "()D").op(D2I);
            });
        }
        let part = |code: &mut Code, start: i32, end: i32| {
            code.local(op::ALOAD, 1).text("Play").int(start).int(end).op(0x01);
            code.call(op::VIRTUAL, METRICS, "getStringBounds", "(Ljava/lang/String;IILjava/awt/Graphics;)Ljava/awt/geom/Rectangle2D;");
            code.call(op::VIRTUAL, "java/awt/geom/Rectangle2D", "getWidth", "()D").op(D2I);
        };
        out(code, 3, |code| part(code, 1, 4));
        throws(code, 4, "java/lang/IndexOutOfBoundsException", |code| {
            part(code, 1, 5);
            code.op(op::POP);
        });
        code.local(op::ALOAD, 1).call(op::VIRTUAL, METRICS, "getWidths", "()[I").local(op::ASTORE, 3);
        out(code, 5, |code| {
            code.local(op::ALOAD, 3).op(ARRAY_LENGTH);
        });
        out(code, 5, |code| {
            code.local(op::ALOAD, 3).int(65).op(IALOAD);
        });
        out(code, 6, |code| {
            code.local(op::ALOAD, 1).text("Play").op(0x01);
            code.call(op::VIRTUAL, METRICS, "getLineMetrics", "(Ljava/lang/String;Ljava/awt/Graphics;)Ljava/awt/font/LineMetrics;");
            code.call(op::VIRTUAL, "java/awt/font/LineMetrics", "getAscent", "()F").op(op::F2I);
        });
    });
    let record = run(&[main.build()]);
    assert_eq!(record.missing, []);
    let own = [18, 6, 24, 0, 20, 6].map(|value| (1, value));
    let bounds = [0, -18, 40, 24].map(|value| (2, value));
    assert_eq!(told(&record), [own.as_slice(), &bounds, &[(3, 30), (4, 1), (5, 256), (5, 10), (6, 18)]].concat());
}

/// One stream of each kind, the last for the subtitles of a second picture.
fn playlist_of_all_kinds() -> Vec<u8> {
    let mut item = vec![0; 32 + 4];
    item.extend([1; 7]);
    item.extend([0; 5]);
    // Each has an empty entry, and then its coding with what goes with it.
    item.extend([0, 2, 0x1b, 0x62]);
    item.extend(*b"\0\x05\x81\x31eng");
    item.extend(*b"\0\x04\x90fra");
    item.extend(*b"\0\x04\x90xxx");
    item.extend(*b"\0\x04\x91deu");
    item.extend(*b"\0\x05\xa2\x31ita");
    item.extend([1, 0, 1, 0]);
    item.extend([0, 2, 0x02, 0x62]);
    item.extend([1, 0, 1, 0, 0, 0]);
    playlist_of(60, item)
}

#[test]
fn an_item_lists_its_streams() {
    const PART: &str = "org/bluray/ti/TitleComponent";
    const KIND: &str = "javax/tv/service/navigation/StreamType";
    const CODING: &str = "org/bluray/ti/CodingType";
    let expected = [
        ("VIDEO", "MPEG4_AVC_VIDEO", "", "bd://0.PLAYLIST:00100.ITEM:00000.V1:1"),
        ("AUDIO", "DOLBY_AC3_AUDIO", "eng", "bd://0.PLAYLIST:00100.ITEM:00000.A1:1"),
        ("SUBTITLES", "PRESENTATION_GRAPHICS", "fra", "bd://0.PLAYLIST:00100.ITEM:00000.P:1"),
        ("DATA", "INTERACTIVE_GRAPHICS", "deu", ""),
        ("VIDEO", "MPEG2_VIDEO", "", "bd://0.PLAYLIST:00100.ITEM:00000.V2:1"),
        ("AUDIO", "DTS_HD_AUDIO_LBR", "ita", "bd://0.PLAYLIST:00100.ITEM:00000.A2:1"),
    ];
    let mut main = program(|code| {
        code.call(op::STATIC, "javax/tv/service/SIManager", "createInstance", "()Ljavax/tv/service/SIManager;");
        bd_locator(code, "bd://1");
        code.call(op::VIRTUAL, "javax/tv/service/SIManager", "getService", "(Ljavax/tv/locator/Locator;)Ljavax/tv/service/Service;");
        code.interface("org/bluray/ti/Title", "getPlayLists", "()[Lorg/bluray/ti/PlayList;", 1).int(0).op(AALOAD);
        code.interface("org/bluray/ti/PlayList", "getPlayItems", "()[Lorg/bluray/ti/PlayItem;", 1).int(0).op(AALOAD);
        code.interface("org/bluray/ti/PlayItem", "getComponents", "()[Ljavax/tv/service/navigation/ServiceComponent;", 1).local(op::ASTORE, 1);
        out(code, 0, |code| {
            code.local(op::ALOAD, 1).op(ARRAY_LENGTH);
        });
        // Whether two things on the stack are the same.
        let same = |code: &mut Code| {
            const IF_ACMPNE: u8 = 0xa6;
            let (other, end) = (code.place(), code.place());
            code.jump(IF_ACMPNE, other).int(1).jump(op::GOTO, end).here(other).int(0).here(end);
        };
        for (at, (kind, coding, language, name)) in (0..).zip(expected) {
            let part = |code: &mut Code| {
                code.local(op::ALOAD, 1).int(at).op(AALOAD);
            };
            out(code, at + 1, |code| {
                part(code);
                code.interface(PART, "getStreamNumber", "()I", 1);
            });
            out(code, at + 1, |code| {
                part(code);
                code.interface(PART, "getStreamType", &format!("()L{KIND};"), 1).field(op::GETSTATIC, KIND, kind, &format!("L{KIND};"));
                same(code);
            });
            out(code, at + 1, |code| {
                part(code);
                code.interface(PART, "getCodingType", &format!("()L{CODING};"), 1).field(op::GETSTATIC, CODING, coding, &format!("L{CODING};"));
                same(code);
            });
            out(code, at + 1, |code| {
                part(code);
                code.interface(PART, "getAssociatedLanguage", "()Ljava/lang/String;", 1);
                is_text(code, language);
            });
            out(code, at + 1, |code| {
                part(code);
                code.interface(PART, "getName", "()Ljava/lang/String;", 1);
                if name.is_empty() {
                    code.op(0x01);
                    same(code);
                } else {
                    is_text(code, name);
                }
            });
        }
    });
    let mut disc = disc("sample.Main", &[main.build()]);
    disc.insert("BDMV/PLAYLIST/00100.mpls", playlist_of_all_kinds());
    let record = run_with(disc, Limits::default());
    assert_eq!(record.missing, []);
    let parts = (1..=6).flat_map(|register| [(register, 1); 5]);
    assert_eq!(told(&record), [(0, 6)].into_iter().chain(parts).collect::<Vec<_>>());
}

#[test]
fn a_locator_has_a_disc_only_when_it_names_one() {
    let mut main = program(|code| {
        for (register, text) in [(1, "bd://1"), (2, "bd://0123456789abcdef0123456789abcdef.1")] {
            out(code, register, |code| {
                let (none, end) = (code.place(), code.place());
                bd_locator(code, text);
                code.call(op::VIRTUAL, BD_LOCATOR, "getDiscId", "()Ljava/lang/String;").op(op::DUP).jump(IFNULL, none);
                is_text(code, "0123456789abcdef0123456789abcdef");
                code.jump(op::GOTO, end).here(none).op(op::POP).int(-1).here(end);
            });
        }
    });
    let record = run(&[main.build()]);
    assert_eq!(record.missing, []);
    assert_eq!(told(&record), [(1, -1), (2, 1)]);
}

/// A class that tells the numbers of its events of one kind in register 1
/// and then goes on, and a listener that tells them in register 2.
fn processor(parent: &str, owner: &str, name: &str, event: &str, listener: &str, heard: &[&str]) -> [(String, Vec<u8>); 2] {
    let descriptor = format!("(L{event};)V");
    let mut own = ClassBuilder::new("sample/Own", parent);
    own.constructor().method(PUBLIC, name, &descriptor, |code| {
        tell_id(code, 1);
        code.op(op::ALOAD_0).op(op::ALOAD_1).call(op::SPECIAL, owner, name, &descriptor).op(op::RETURN);
    });
    let mut listens = ClassBuilder::new("sample/Heard", "java/lang/Object");
    listens.implements(listener).constructor();
    for name in heard {
        listens.method(PUBLIC, name, &descriptor, |code| {
            tell_id(code, 2);
            code.op(op::RETURN);
        });
    }
    [own.build(), listens.build()]
}

#[test]
fn a_window_takes_its_events_before_its_listeners() {
    const WINDOW: &str = "java/awt/Window";
    let heard = ["windowOpened", "windowClosed", "windowActivated", "windowDeactivated"];
    let [own, listens] = processor("java/awt/Frame", WINDOW, "processWindowEvent", "java/awt/event/WindowEvent", "java/awt/event/WindowListener", &heard);
    let show = |code: &mut Code| {
        code.local(op::ALOAD, 1).int(1).call(op::VIRTUAL, WINDOW, "setVisible", "(Z)V");
        code.local(op::ALOAD, 1).call(op::VIRTUAL, WINDOW, "dispose", "()V");
        // Time for the listeners.
        code.long(100).call(op::STATIC, "java/lang/Thread", "sleep", "(J)V");
    };
    let mut main = program(|code| {
        // It hears nothing until there is a listener or it asks.
        create(code, "sample/Own");
        code.local(op::ASTORE, 1);
        show(code);
        out(code, 3, |code| {
            code.int(0);
        });
        code.local(op::ALOAD, 1);
        create(code, "sample/Heard");
        code.call(op::VIRTUAL, WINDOW, "addWindowListener", "(Ljava/awt/event/WindowListener;)V");
        show(code);
        create(code, "sample/Own");
        code.local(op::ASTORE, 1).local(op::ALOAD, 1).long(0x40).call(op::VIRTUAL, WINDOW, "enableEvents", "(J)V");
        out(code, 3, |code| {
            code.int(1);
        });
        show(code);
    });
    let record = run(&[main.build(), own, listens]);
    assert_eq!(record.missing, []);
    let both = [200, 205, 206, 202].into_iter().flat_map(|id| [(1, id), (2, id)]);
    let alone = [200, 205, 206, 202].map(|id| (1, id));
    assert_eq!(told(&record), [(3, 0)].into_iter().chain(both).chain([(3, 1)]).chain(alone).collect::<Vec<_>>());
}

#[test]
fn a_container_tells_what_is_put_in_and_taken_out_at_once() {
    const CONTAINER: &str = "java/awt/Container";
    const EVENT: &str = "java/awt/event/ContainerEvent";
    const LISTENER: &str = "java/awt/event/ContainerListener";
    let [own, listens] = processor(CONTAINER, CONTAINER, "processContainerEvent", EVENT, LISTENER, &["componentAdded", "componentRemoved"]);
    // Tells the widths of the container and the component.
    let mut looks = ClassBuilder::new("sample/Looks", "java/lang/Object");
    looks.implements(LISTENER).constructor();
    for name in ["componentAdded", "componentRemoved"] {
        looks.method(PUBLIC, name, "(Ljava/awt/event/ContainerEvent;)V", |code| {
            for (getter, class) in [("getContainer", CONTAINER), ("getChild", "java/awt/Component")] {
                out(code, 4, |code| {
                    code.op(op::ALOAD_1).call(op::VIRTUAL, EVENT, getter, &format!("()L{class};")).call(op::VIRTUAL, "java/awt/Component", "getWidth", "()I");
                });
            }
            code.op(op::RETURN);
        });
    }
    let mut plain = ClassBuilder::new("sample/Box", "java/awt/Component");
    plain.constructor();
    let listen = |code: &mut Code, local: u8, class: &str| {
        code.local(op::ALOAD, local);
        create(code, class);
        code.call(op::VIRTUAL, CONTAINER, "addContainerListener", "(Ljava/awt/event/ContainerListener;)V");
    };
    let mark = |code: &mut Code, number: i32| {
        out(code, 3, |code| {
            code.int(number);
        });
    };
    let mut main = program(|code| {
        for (local, class) in [(1, "sample/Own"), (2, CONTAINER), (3, "sample/Box")] {
            create(code, class);
            code.local(op::ASTORE, local).local(op::ALOAD, local).int(i32::from(local) * 10).int(1);
            code.call(op::VIRTUAL, "java/awt/Component", "setSize", "(II)V");
        }
        let add = |code: &mut Code, holder: u8| {
            code.local(op::ALOAD, holder).local(op::ALOAD, 3);
            code.call(op::VIRTUAL, CONTAINER, "add", "(Ljava/awt/Component;)Ljava/awt/Component;").op(op::POP);
        };
        add(code, 1);
        mark(code, 0);
        listen(code, 1, "sample/Heard");
        listen(code, 2, "sample/Looks");
        // Out of the one and into the other.
        add(code, 2);
        mark(code, 1);
        add(code, 1);
        mark(code, 2);
        code.local(op::ALOAD, 1).call(op::VIRTUAL, CONTAINER, "removeAll", "()V");
        mark(code, 3);
        create(code, "sample/Own");
        code.local(op::ASTORE, 1).local(op::ALOAD, 1).long(0x2).call(op::VIRTUAL, CONTAINER, "enableEvents", "(J)V");
        add(code, 1);
        mark(code, 4);
    });
    let record = run(&[main.build(), own, listens, looks.build(), plain.build()]);
    assert_eq!(record.missing, []);
    let (added, removed) = (300, 301);
    let expected: [&[(u16, i32)]; 4] = [
        &[(3, 0), (1, removed), (2, removed), (4, 20), (4, 30), (3, 1)],
        &[(4, 20), (4, 30), (1, added), (2, added), (3, 2)],
        &[(1, removed), (2, removed), (3, 3)],
        &[(1, added), (3, 4)],
    ];
    assert_eq!(told(&record), expected.concat());
}

/// A listener that puts a component somewhere else while it is moved does
/// not leave it in two containers.
#[test]
fn a_component_moved_by_a_listener_is_in_one_container() {
    const CONTAINER: &str = "java/awt/Container";
    const ADD: &str = "(Ljava/awt/Component;)Ljava/awt/Component;";
    let mut moves = ClassBuilder::new("sample/Moves", CONTAINER);
    moves.implements("java/awt/event/ContainerListener").constructor();
    moves.method(PUBLIC, "componentAdded", "(Ljava/awt/event/ContainerEvent;)V", |code| {
        code.op(op::RETURN);
    });
    moves.method(PUBLIC, "componentRemoved", "(Ljava/awt/event/ContainerEvent;)V", |code| {
        code.op(op::ALOAD_0).op(op::ALOAD_1).call(op::VIRTUAL, "java/awt/event/ContainerEvent", "getChild", "()Ljava/awt/Component;");
        code.call(op::VIRTUAL, CONTAINER, "add", ADD).op(op::POP).op(op::RETURN);
    });
    let mut main = program(|code| {
        for (local, class) in [(1, CONTAINER), (2, CONTAINER), (3, "sample/Moves"), (4, CONTAINER)] {
            create(code, class);
            code.local(op::ASTORE, local);
        }
        code.local(op::ALOAD, 1).local(op::ALOAD, 4).call(op::VIRTUAL, CONTAINER, "add", ADD).op(op::POP);
        code.local(op::ALOAD, 1).local(op::ALOAD, 3).call(op::VIRTUAL, CONTAINER, "addContainerListener", "(Ljava/awt/event/ContainerListener;)V");
        throws(code, 5, "java/lang/IllegalArgumentException", |code| {
            code.local(op::ALOAD, 2).local(op::ALOAD, 4).call(op::VIRTUAL, CONTAINER, "add", ADD).op(op::POP);
        });
        for local in 1..=3 {
            out(code, local.into(), |code| {
                code.local(op::ALOAD, local).call(op::VIRTUAL, CONTAINER, "getComponentCount", "()I");
            });
        }
    });
    let record = run(&[main.build(), moves.build()]);
    assert_eq!(record.missing, []);
    assert_eq!(told(&record), [(5, 1), (1, 0), (2, 0), (3, 1)]);
}
