//! Events, listeners and the event thread, and what the platform's
//! constructors and factories keep of what they are given.

use super::assemble::{ClassBuilder, Code, PUBLIC, disc, java_object_with, op, playlist, playlist_with};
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

fn create(code: &mut Code, class: &str) {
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
fn throws(code: &mut Code, register: i32, class: &str, body: impl FnOnce(&mut Code)) {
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
