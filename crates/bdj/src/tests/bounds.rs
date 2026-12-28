//! What disc code can make the platform hold, repeat or nest is bounded.

use super::assemble::{ClassBuilder, Code, PUBLIC, STATIC, disc, jar, op, playlist_with};
use super::events::{create, throws};
use super::{MAIN, SECOND, lifecycle, out, program, run, run_with, told, xlet};
use crate::classfile::ClassFile;
use crate::error::BdjError;
use crate::files::Files;
use crate::jar::Jar;
use crate::limits::{LimitKind, Limits};
use crate::machine::Machine;
use crate::player::formats::{PlayList, PlayListFault};
use crate::record::{Detail, RunEnd, RunRecord};
use crate::vm::class::ClassId;
use crate::vm::heap::{Heap, Held, Object, Payload};
use std::rc::Rc;

const LIST: &str = "java/util/ArrayList";
const ADD: &str = "(Ljava/lang/Object;)Z";
const TEXT: &str = "()Ljava/lang/String;";
const BUFFER: &str = "java/lang/StringBuffer";

fn failed(record: &RunRecord) -> Option<LimitKind> {
    match &record.end {
        RunEnd::Failed(BdjError::Limit { which }) => Some(*which),
        _ => None,
    }
}

/// A program that does `body` again and again, with a count in local 1.
fn repeating(setup: impl Fn(&mut Code), body: impl Fn(&mut Code)) -> ClassBuilder {
    program(|code| {
        setup(code);
        let again = code.place();
        code.int(0).local(op::ISTORE, 1).here(again);
        body(code);
        code.local(op::ILOAD, 1).int(1).op(op::IADD).local(op::ISTORE, 1).jump(op::GOTO, again);
    })
}

/// Whether what a program keeps outside its objects uses up a small heap,
/// long before anything else ends the run.
fn fills_the_heap(mut class: ClassBuilder) {
    let limits = Limits { heap_bytes: 8 << 20, instructions: 400_000_000, ..Limits::default() };
    let record = run_with(disc("sample.Main", &[class.build()]), limits);
    assert_eq!(failed(&record), Some(LimitKind::HeapBytes), "{:?}", record.end);
}

/// Leaves a new text of `start` and the count.
fn numbered(code: &mut Code, start: &str) {
    create(code, BUFFER);
    code.text(start).call(op::VIRTUAL, BUFFER, "append", "(Ljava/lang/String;)Ljava/lang/StringBuffer;");
    code.local(op::ILOAD, 1).call(op::VIRTUAL, BUFFER, "append", "(I)Ljava/lang/StringBuffer;");
    code.call(op::VIRTUAL, BUFFER, "toString", TEXT);
}

/// Adds the list in local `from` to the one in local `to`.
fn put_in(code: &mut Code, to: u8, from: u8) {
    code.local(op::ALOAD, to).local(op::ALOAD, from).call(op::VIRTUAL, LIST, "add", ADD).op(op::POP);
}

fn length(code: &mut Code) {
    code.call(op::VIRTUAL, "java/lang/String", "length", "()I");
}

#[test]
fn a_list_in_itself_has_a_text() {
    let mut main = program(|code| {
        create(code, LIST);
        code.local(op::ASTORE, 2);
        put_in(code, 2, 2);
        out(code, 1, |code| {
            code.local(op::ALOAD, 2).call(op::VIRTUAL, LIST, "toString", TEXT);
            length(code);
        });
    });
    assert_eq!(told(&run(&[main.build()])), [(1, "[(this Collection)]".len() as i32)]);
}

#[test]
fn lists_in_each_other_end_the_run_and_not_the_stack() {
    for (name, descriptor) in [("toString", TEXT), ("hashCode", "()I")] {
        let mut main = program(|code| {
            create(code, LIST);
            code.local(op::ASTORE, 2);
            create(code, LIST);
            code.local(op::ASTORE, 3);
            put_in(code, 2, 3);
            put_in(code, 3, 2);
            code.local(op::ALOAD, 2).call(op::VIRTUAL, LIST, name, descriptor).op(op::POP);
        });
        assert_eq!(failed(&run(&[main.build()])), Some(LimitKind::CallDepth), "{name}");
    }
}

#[test]
fn lists_as_deep_as_a_disc_would_nest_them_have_a_text() {
    let mut main = program(|code| {
        create(code, LIST);
        code.local(op::ASTORE, 2);
        for _ in 0..12 {
            create(code, LIST);
            code.local(op::ASTORE, 3);
            put_in(code, 3, 2);
            code.local(op::ALOAD, 3).local(op::ASTORE, 2);
        }
        out(code, 1, |code| {
            code.local(op::ALOAD, 2).call(op::VIRTUAL, LIST, "toString", TEXT);
            length(code);
        });
    });
    assert_eq!(told(&run(&[main.build()])), [(1, 26)]);
}

/// The deepest way down: the platform calls disc code, which calls the
/// platform, at every level.
#[test]
fn disc_code_between_platform_calls_does_not_use_up_the_stack() {
    let mut key = ClassBuilder::new("sample/Key", "java/lang/Object");
    key.constructor().field(STATIC, "list", "Ljava/util/ArrayList;");
    key.method(PUBLIC, "hashCode", "()I", |code| {
        code.field(op::GETSTATIC, "sample/Key", "list", "Ljava/util/ArrayList;").call(op::VIRTUAL, LIST, "hashCode", "()I").op(op::IRETURN);
    });
    let mut main = program(|code| {
        create(code, LIST);
        code.op(op::DUP).field(op::PUTSTATIC, "sample/Key", "list", "Ljava/util/ArrayList;").op(op::DUP);
        create(code, "sample/Key");
        code.call(op::VIRTUAL, LIST, "add", ADD).op(op::POP).call(op::VIRTUAL, LIST, "hashCode", "()I").op(op::POP);
    });
    assert_eq!(failed(&run(&[main.build(), key.build()])), Some(LimitKind::CallDepth));
}

#[test]
fn a_value_counts_only_with_its_own_fields() {
    let mut point = ClassBuilder::new("sample/Spot", "java/awt/Point");
    point.constructor().field(PUBLIC, "next", "Ljava/lang/Object;");
    let mut main = program(|code| {
        for local in [2, 3] {
            create(code, "sample/Spot");
            code.local(op::ASTORE, local);
            code.local(op::ALOAD, local).local(op::ALOAD, local).field(op::PUTFIELD, "sample/Spot", "next", "Ljava/lang/Object;");
        }
        code.local(op::ALOAD, 2).call(op::VIRTUAL, "sample/Spot", "hashCode", "()I").op(op::POP);
        out(code, 1, |code| {
            code.local(op::ALOAD, 2).local(op::ALOAD, 3).call(op::VIRTUAL, "sample/Spot", "equals", "(Ljava/lang/Object;)Z");
        });
    });
    assert_eq!(told(&run(&[main.build(), point.build()])), [(1, 1)]);
}

#[test]
fn a_thread_that_runs_itself_ends_the_run() {
    let mut main = program(|code| {
        code.class(op::NEW, "java/lang/Thread").local(op::ASTORE, 2);
        code.local(op::ALOAD, 2).local(op::ALOAD, 2).call(op::SPECIAL, "java/lang/Thread", "<init>", "(Ljava/lang/Runnable;)V");
        code.local(op::ALOAD, 2).call(op::VIRTUAL, "java/lang/Thread", "run", "()V");
    });
    assert_eq!(failed(&run(&[main.build()])), Some(LimitKind::CallDepth));
}

#[test]
fn streams_around_themselves_fail_inside_java() {
    let mut main = program(|code| {
        code.class(op::NEW, "java/io/BufferedWriter").local(op::ASTORE, 2);
        code.local(op::ALOAD, 2).local(op::ALOAD, 2).call(op::SPECIAL, "java/io/BufferedWriter", "<init>", "(Ljava/io/Writer;)V");
        throws(code, 1, "java/io/IOException", |code| {
            code.local(op::ALOAD, 2).int(65).call(op::VIRTUAL, "java/io/BufferedWriter", "write", "(I)V");
            code.local(op::ALOAD, 2).call(op::VIRTUAL, "java/io/BufferedWriter", "flush", "()V");
        });
    });
    assert_eq!(told(&run(&[main.build()])), [(1, 1)]);
}

#[test]
fn a_stream_that_reads_itself_ends() {
    let mut main = program(|code| {
        code.class(op::NEW, "java/io/BufferedInputStream").local(op::ASTORE, 2);
        code.local(op::ALOAD, 2).local(op::ALOAD, 2).call(op::SPECIAL, "java/io/BufferedInputStream", "<init>", "(Ljava/io/InputStream;)V");
        throws(code, 1, "java/lang/Throwable", |code| {
            code.local(op::ALOAD, 2).call(op::VIRTUAL, "java/io/BufferedInputStream", "read", "()I").op(op::POP);
        });
    });
    let record = run(&[main.build()]);
    assert_eq!(told(&record).len(), 1);
    assert_eq!(record.end, RunEnd::Idle);
}

#[test]
fn a_source_that_is_its_own_locator_ends() {
    let mut main = program(|code| {
        code.class(op::NEW, "javax/media/protocol/URLDataSource").local(op::ASTORE, 2);
        code.local(op::ALOAD, 2).local(op::ALOAD, 2).call(op::VIRTUAL, "javax/media/protocol/DataSource", "setLocator", "(Ljavax/media/MediaLocator;)V");
        throws(code, 1, "java/lang/Throwable", |code| {
            code.local(op::ALOAD, 2)
                .call(op::STATIC, "javax/media/Manager", "createPlayer", "(Ljavax/media/protocol/DataSource;)Ljavax/media/Player;")
                .op(op::POP);
        });
    });
    let record = run(&[main.build()]);
    assert_eq!(told(&record).len(), 1, "{:?}", record.end);
}

#[test]
fn an_array_name_of_arrays_of_objects_is_refused_inside_java() {
    let mut main = program(|code| {
        throws(code, 1, "java/lang/ClassNotFoundException", |code| {
            code.text(&"[L".repeat(20_000)).call(op::STATIC, "java/lang/Class", "forName", "(Ljava/lang/String;)Ljava/lang/Class;").op(op::POP);
        });
    });
    assert_eq!(told(&run(&[main.build()])), [(1, 1)]);
}

#[test]
fn removing_from_a_chain_that_shares_parts_looks_at_each_once() {
    const CHAIN: &str = "java/awt/AWTEventMulticaster";
    const JOIN: &str = "(Ljava/awt/event/ActionListener;Ljava/awt/event/ActionListener;)Ljava/awt/event/ActionListener;";
    let mut main = xlet();
    main.implements("java/awt/event/ActionListener").method(PUBLIC, "actionPerformed", "(Ljava/awt/event/ActionEvent;)V", |code| {
        code.op(op::RETURN);
    });
    main.method(PUBLIC, "startXlet", "()V", |code| {
        code.op(op::ALOAD_0).op(op::ALOAD_0).call(op::STATIC, CHAIN, "add", JOIN).local(op::ASTORE, 2);
        for _ in 0..60 {
            code.local(op::ALOAD, 2).local(op::ALOAD, 2).call(op::STATIC, CHAIN, "add", JOIN).local(op::ASTORE, 2);
        }
        create(code, MAIN);
        code.local(op::ASTORE, 3).local(op::ALOAD, 2).local(op::ALOAD, 3).call(op::STATIC, CHAIN, "remove", JOIN).op(op::POP);
        out(code, 1, |code| {
            code.int(1);
        });
        code.op(op::RETURN);
    });
    let record = run_with(disc("sample.Main", &[main.build()]), Limits { instructions: 1_000_000, ..Limits::default() });
    assert_eq!(told(&record), [(1, 1)], "{:?}", record.end);
}

#[test]
fn removing_from_a_long_chain_fits_the_stack() {
    const CHAIN: &str = "java/awt/AWTEventMulticaster";
    const JOIN: &str = "(Ljava/awt/event/ActionListener;Ljava/awt/event/ActionListener;)Ljava/awt/event/ActionListener;";
    let mut main = xlet();
    main.implements("java/awt/event/ActionListener").method(PUBLIC, "startXlet", "()V", |code| {
        let again = code.place();
        code.int(1_200).local(op::ISTORE, 1).op(op::ALOAD_0).local(op::ASTORE, 2).here(again);
        code.local(op::ALOAD, 2).op(op::ALOAD_0).call(op::STATIC, CHAIN, "add", JOIN).local(op::ASTORE, 2);
        code.local(op::ILOAD, 1).int(1).op(op::ISUB).op(op::DUP).local(op::ISTORE, 1).jump(op::IF_NE, again);
        code.local(op::ALOAD, 2).op(op::ALOAD_0).call(op::STATIC, CHAIN, "remove", JOIN).op(op::POP);
        out(code, 1, |code| {
            code.int(1);
        });
        code.op(op::RETURN);
    });
    assert_eq!(told(&run(&[main.build()])), [(1, 1)]);
}

#[test]
fn containers_in_each_other_are_painted_once() {
    let mut main = ClassBuilder::new(MAIN, "java/awt/Container");
    main.implements("javax/tv/xlet/Xlet").implements("java/lang/Cloneable").constructor();
    lifecycle(&mut main);
    let into = |code: &mut Code, class: &str| {
        code.call(op::VIRTUAL, class, "add", "(Ljava/awt/Component;)Ljava/awt/Component;").op(op::POP);
    };
    main.method(PUBLIC, "startXlet", "()V", |code| {
        code.op(op::ALOAD_0).int(0).int(0).int(100).int(100).call(op::VIRTUAL, MAIN, "setBounds", "(IIII)V");
        create(code, "java/awt/Container");
        code.local(op::ASTORE, 2).op(op::ALOAD_0).local(op::ALOAD, 2);
        into(code, MAIN);
        // The copy still holds the child, which now holds the copy.
        code.op(op::ALOAD_0).call(op::VIRTUAL, "java/lang/Object", "clone", "()Ljava/lang/Object;").local(op::ASTORE, 3);
        code.local(op::ALOAD, 2).local(op::ALOAD, 3);
        into(code, "java/awt/Container");
        code.call(op::STATIC, "org/havi/ui/HSceneFactory", "getInstance", "()Lorg/havi/ui/HSceneFactory;");
        code.call(op::VIRTUAL, "org/havi/ui/HSceneFactory", "getDefaultHScene", "()Lorg/havi/ui/HScene;").local(op::ASTORE, 4);
        code.local(op::ALOAD, 4).op(op::ALOAD_0);
        into(code, "org/havi/ui/HScene");
        code.local(op::ALOAD, 4).int(1).call(op::VIRTUAL, "org/havi/ui/HScene", "setVisible", "(Z)V");
        code.local(op::ALOAD, 4).call(op::VIRTUAL, "org/havi/ui/HScene", "repaint", "()V");
        out(code, 1, |code| {
            code.int(1);
        });
        code.op(op::RETURN);
    });
    let record = run_with(disc("sample.Main", &[main.build()]), Limits { instructions: 50_000_000, ..Limits::default() });
    assert_eq!(told(&record), [(1, 1)], "{:?}", record.end);
}

#[test]
fn texts_are_built_no_longer_than_the_limit() {
    let limits = || Limits { string_units: 10_000, ..Limits::default() };
    let hundred = "a".repeat(100);
    let mut replaced = program(|code| {
        code.text(&"a".repeat(1_000)).text("a").text(&hundred);
        code.call(op::VIRTUAL, "java/lang/String", "replaceAll", "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;").op(op::POP);
    });
    let mut listed = program(|code| {
        create(code, LIST);
        code.local(op::ASTORE, 2);
        for _ in 0..200 {
            code.local(op::ALOAD, 2).text(&hundred).call(op::VIRTUAL, LIST, "add", ADD).op(op::POP);
        }
        code.local(op::ALOAD, 2).call(op::VIRTUAL, LIST, "toString", TEXT).op(op::POP);
    });
    let mut filled = program(|code| {
        code.text(&"{0}".repeat(500)).int(1).class(0xbd, "java/lang/Object").op(op::DUP).int(0).text(&hundred).op(0x53);
        code.call(op::STATIC, "java/text/MessageFormat", "format", "(Ljava/lang/String;[Ljava/lang/Object;)Ljava/lang/String;").op(op::POP);
    });
    for class in [&mut replaced, &mut listed, &mut filled] {
        assert_eq!(failed(&run_with(disc("sample.Main", &[class.build()]), limits())), Some(LimitKind::StringUnits));
    }
}

#[test]
fn deep_calls_count_with_their_locals() {
    let mut main = xlet();
    main.method(PUBLIC, "startXlet", "()V", |code| {
        code.op(op::ALOAD_0).call(op::VIRTUAL, MAIN, "startXlet", "()V").op(op::RETURN);
    });
    let record = run_with(disc("sample.Main", &[main.build()]), Limits { heap_bytes: 2 << 20, ..Limits::default() });
    assert_eq!(failed(&record), Some(LimitKind::HeapBytes));
}

#[test]
fn queued_calls_count() {
    let mut main = xlet();
    // The first call never returns, so the rest wait.
    main.implements("java/lang/Runnable").method(PUBLIC, "run", "()V", |code| {
        let again = code.place();
        code.here(again).long(1_000_000).call(op::STATIC, "java/lang/Thread", "sleep", "(J)V").jump(op::GOTO, again);
    });
    main.method(PUBLIC, "startXlet", "()V", |code| {
        let again = code.place();
        code.here(again).op(op::ALOAD_0).call(op::STATIC, "java/awt/EventQueue", "invokeLater", "(Ljava/lang/Runnable;)V").jump(op::GOTO, again);
    });
    fills_the_heap(main);
}

#[test]
fn names_a_disc_asks_for_count() {
    let long = format!("[Ljava.{}", "x".repeat(500));
    fills_the_heap(repeating(
        |_| {},
        |code| {
            let (start, end, handler, after) = (code.place(), code.place(), code.place(), code.place());
            code.here(start);
            create(code, BUFFER);
            code.text(&long).call(op::VIRTUAL, BUFFER, "append", "(Ljava/lang/String;)Ljava/lang/StringBuffer;");
            code.local(op::ILOAD, 1).call(op::VIRTUAL, BUFFER, "append", "(I)Ljava/lang/StringBuffer;");
            code.text(";").call(op::VIRTUAL, BUFFER, "append", "(Ljava/lang/String;)Ljava/lang/StringBuffer;");
            code.call(op::VIRTUAL, BUFFER, "toString", TEXT);
            code.call(op::STATIC, "java/lang/Class", "forName", "(Ljava/lang/String;)Ljava/lang/Class;").op(op::POP);
            code.here(end).jump(op::GOTO, after).here(handler).op(op::POP).here(after);
            code.handler(start, end, handler, "java/lang/ClassNotFoundException");
        },
    ));
}

#[test]
fn bound_names_count() {
    let long = "x".repeat(500);
    let mut main = repeating(
        |_| {},
        |code| {
            code.op(op::ALOAD_0).field(op::GETFIELD, MAIN, "none", "Ljavax/tv/xlet/XletContext;");
            numbered(code, &long);
            code.op(op::ALOAD_0).call(op::STATIC, "org/dvb/io/ixc/IxcRegistry", "rebind", "(Ljavax/tv/xlet/XletContext;Ljava/lang/String;Ljava/rmi/Remote;)V");
        },
    );
    main.field(PUBLIC, "none", "Ljavax/tv/xlet/XletContext;");
    fills_the_heap(main);
}

#[test]
fn a_hole_in_a_written_file_counts_as_written() {
    let mut main = program(|code| {
        code.class(op::NEW, "java/io/RandomAccessFile").op(op::DUP);
        create(code, BUFFER);
        code.text("dvb.persistent.root").call(op::STATIC, "java/lang/System", "getProperty", "(Ljava/lang/String;)Ljava/lang/String;");
        code.call(op::VIRTUAL, BUFFER, "append", "(Ljava/lang/String;)Ljava/lang/StringBuffer;");
        code.text("/7fff0001/4001/log").call(op::VIRTUAL, BUFFER, "append", "(Ljava/lang/String;)Ljava/lang/StringBuffer;");
        code.call(op::VIRTUAL, BUFFER, "toString", TEXT).text("rw");
        code.call(op::SPECIAL, "java/io/RandomAccessFile", "<init>", "(Ljava/lang/String;Ljava/lang/String;)V").local(op::ASTORE, 2);
        code.local(op::ALOAD, 2).long(50 << 20).call(op::VIRTUAL, "java/io/RandomAccessFile", "seek", "(J)V");
        code.local(op::ALOAD, 2).int(1).call(op::VIRTUAL, "java/io/RandomAccessFile", "write", "(I)V");
    });
    let record = run_with(disc("sample.Main", &[main.build()]), Limits { heap_bytes: 8 << 20, ..Limits::default() });
    assert_eq!(failed(&record), Some(LimitKind::HeapBytes), "{:?}", record.end);
}

#[test]
fn long_loops_of_the_platform_count_as_work() {
    let mut looking = program(|code| {
        create(code, "java/util/BitSet");
        code.local(op::ASTORE, 2).local(op::ALOAD, 2).int(4_000_000).call(op::VIRTUAL, "java/util/BitSet", "set", "(I)V");
        let again = code.place();
        code.int(200).local(op::ISTORE, 1).here(again);
        code.local(op::ALOAD, 2).int(0).call(op::VIRTUAL, "java/util/BitSet", "nextSetBit", "(I)I").op(op::POP);
        code.local(op::ILOAD, 1).int(1).op(op::ISUB).op(op::DUP).local(op::ISTORE, 1).jump(op::IF_NE, again);
    });
    let record = run(&[looking.build()]);
    // 62,500 words a look; the loop itself is some ten instructions.
    assert_eq!(record.end, RunEnd::Idle);
    assert!(record.usage.instructions > 200 * 1_000, "{}", record.usage.instructions);
}

#[test]
fn playlists_no_file_can_have_are_not_remembered() {
    let mut main = program(|_| {});
    let mut machine = Machine::start(Rc::new(disc("sample.Main", &[main.build()])), Limits::default(), Detail::Everything).expect("a disc that starts");
    machine.run_for(SECOND);
    let kept = |machine: &Machine| {
        let mut held = Held::default();
        machine.vm().player.count(&mut held);
        held.own + held.shared
    };
    let before = kept(&machine);
    for number in 100_000..101_000 {
        assert_eq!(machine.playlist_duration(number), 0);
    }
    assert_eq!(kept(&machine), before);
}

#[test]
fn room_kept_for_more_counts() {
    assert!(Payload::List(Vec::with_capacity(1_000)).bytes() >= 4_000);
    assert!(Payload::Buffer(Vec::with_capacity(1_000)).bytes() >= 2_000);
}

#[test]
fn a_collection_counts_what_is_held_outside_and_each_archive_once() {
    let limits = Limits::default();
    let mut heap = Heap::new(&limits);
    let opened = Rc::new(Jar::open(jar(&[("a".to_string(), vec![0; 5_000])]).into(), &limits).expect("a JAR"));
    let mut archive = || heap.insert(Object { class: ClassId(0), fields: Box::default(), payload: Payload::Archive(opened.clone()) }, &limits).expect("room");
    let roots = vec![archive(), archive()];
    heap.collect(roots.clone(), Held::default(), &limits);
    let (all, copied) = (heap.bytes(), heap.copied_bytes());
    assert!((5_000..10_000).contains(&all), "{all}");
    assert!(copied < 5_000, "{copied}");
    heap.collect(roots, Held { own: 700, shared: 300, ..Held::default() }, &limits);
    assert_eq!((heap.bytes(), heap.copied_bytes()), (all + 1_000, copied + 700));
}

#[test]
fn a_class_keeps_each_text_once() {
    let mut class = ClassBuilder::new("sample/Many", "java/lang/Object");
    for _ in 0..3 {
        class.field(STATIC, "aName", "Ljava/lang/Object;");
    }
    let read = ClassFile::parse(&class.build().1).expect("a class");
    assert!(read.fields.windows(2).all(|two| Rc::ptr_eq(&two[0].name, &two[1].name)));
}

#[test]
fn names_of_directories_count_as_stored() {
    let mut files = Files::default();
    let limits = Limits { storage_bytes: 10_000, ..Limits::default() };
    let made = (0..1_000).find_map(|at| files.make_directories(&format!("/persistent/{at}"), &limits).err());
    assert_eq!(made, Some(LimitKind::StorageBytes));
    let mut held = Held::default();
    files.count(&mut held);
    assert!(held.own > 5_000 && held.own <= 10_000, "{}", held.own);
}

#[test]
fn a_playlist_is_read_only_into_the_room_there_is() {
    let data = playlist_with(60, &["eng"; 200], &["fra"; 200]);
    let whole = PlayList::parse(&data, u64::MAX).expect("a playlist");
    assert_eq!(PlayList::parse(&data, whole.bytes()).as_ref(), Ok(&whole));
    assert_eq!(PlayList::parse(&data, whole.bytes() / 4), Err(PlayListFault::TooLarge));
}

/// What the player of a program holds once it ran.
fn player_holds(class: &mut ClassBuilder) -> u64 {
    let mut machine = Machine::start(Rc::new(disc("sample.Main", &[class.build()])), Limits::default(), Detail::Everything).expect("a disc that starts");
    machine.run_for(SECOND);
    let mut held = Held::default();
    machine.vm().player.count(&mut held);
    held.own + held.shared
}

#[test]
fn listeners_count_with_the_keys_they_ask_for() {
    const EVENTS: &str = "org/dvb/event/UserEventRepository";
    let listening = |keys: bool| {
        let mut main = program(|code| {
            code.class(op::NEW, EVENTS).op(op::DUP).text("keys").call(op::SPECIAL, EVENTS, "<init>", "(Ljava/lang/String;)V").local(op::ASTORE, 2);
            if keys {
                code.local(op::ALOAD, 2).call(op::VIRTUAL, EVENTS, "addAllNumericKeys", "()V");
            }
            code.call(op::STATIC, "org/dvb/event/EventManager", "getInstance", "()Lorg/dvb/event/EventManager;");
            code.op(op::ALOAD_0).local(op::ALOAD, 2);
            code.call(
                op::VIRTUAL,
                "org/dvb/event/EventManager",
                "addUserEventListener",
                "(Lorg/dvb/event/UserEventListener;Lorg/dvb/event/UserEventRepository;)V",
            );
        });
        main.implements("org/dvb/event/UserEventListener");
        player_holds(&mut main)
    };
    // Ten keys, pressed and released.
    assert!(listening(true) >= listening(false) + 80);
}

#[test]
fn closed_players_count() {
    let closing = |times: usize| {
        player_holds(&mut program(|code| {
            for _ in 0..times {
                code.class(op::NEW, "javax/media/MediaLocator").op(op::DUP).text("bd://SOUND:01");
                code.call(op::SPECIAL, "javax/media/MediaLocator", "<init>", "(Ljava/lang/String;)V");
                code.call(op::STATIC, "javax/media/Manager", "createPlayer", "(Ljavax/media/MediaLocator;)Ljavax/media/Player;");
                code.interface("javax/media/Player", "close", "()V", 1);
            }
        }))
    };
    assert!(closing(100) >= closing(1) + 5_000);
}

#[test]
fn a_jar_is_on_the_class_path_once_however_it_is_named() {
    const LOADER: &str = "java/net/URLClassLoader";
    let mut main = program(|code| {
        for address in [
            "file:/disc/BDMV/JAR/00001.jar",
            "file:/disc/BDMV/./JAR/00001.jar",
            "file:/disc/BDMV/AUXDATA/../JAR/00001.jar",
            "file://localhost/disc/BDMV/JAR/00001.jar",
        ] {
            code.class(op::NEW, LOADER).op(op::DUP).int(1).class(0xbd, "java/net/URL").op(op::DUP).int(0);
            code.class(op::NEW, "java/net/URL").op(op::DUP).text(address).call(op::SPECIAL, "java/net/URL", "<init>", "(Ljava/lang/String;)V").op(0x53);
            code.call(op::SPECIAL, LOADER, "<init>", "([Ljava/net/URL;)V");
        }
        out(code, 1, |code| {
            code.int(1);
        });
    });
    let mut machine = Machine::start(Rc::new(disc("sample.Main", &[main.build()])), Limits::default(), Detail::Everything).expect("a disc that starts");
    machine.run_for(SECOND);
    assert_eq!(told(&machine.record()), [(1, 1)]);
    let on_path = |loader: &crate::vm::class::Loader| loader.path.iter().filter(|entry| entry.name.contains("00001")).count();
    assert!(machine.vm().loaders.iter().all(|loader| on_path(loader) <= 1));
    assert!(machine.vm().loaders.iter().any(|loader| on_path(loader) == 1));
}

#[test]
fn an_archive_that_is_its_own_entry_ends() {
    const ZIP: &str = "java/util/zip/ZipInputStream";
    let mut main = program(|code| {
        code.class(op::NEW, ZIP).op(op::DUP).class(op::NEW, "java/io/FileInputStream").op(op::DUP).text("/disc/BDMV/JAR/00001.jar");
        code.call(op::SPECIAL, "java/io/FileInputStream", "<init>", "(Ljava/lang/String;)V");
        code.call(op::SPECIAL, ZIP, "<init>", "(Ljava/io/InputStream;)V").local(op::ASTORE, 2);
        code.local(op::ALOAD, 2).local(op::ALOAD, 2).field(op::PUTFIELD, ZIP, "current", "Ljava/io/InputStream;");
        throws(code, 1, "java/lang/Throwable", |code| {
            code.local(op::ALOAD, 2).call(op::VIRTUAL, ZIP, "read", "()I").op(op::POP);
        });
    });
    let record = run(&[main.build()]);
    assert_eq!(told(&record).len(), 1, "{:?}", record.end);
}

#[test]
fn an_unpacked_stream_counts() {
    const UNPACK: &str = "java/util/zip/InflaterInputStream";
    let mut main = program(|code| {
        code.class(op::NEW, UNPACK).op(op::DUP).class(op::NEW, "java/io/FileInputStream").op(op::DUP).text("/disc/BDMV/AUXDATA/packed");
        code.call(op::SPECIAL, "java/io/FileInputStream", "<init>", "(Ljava/lang/String;)V");
        code.call(op::SPECIAL, UNPACK, "<init>", "(Ljava/io/InputStream;)V").op(op::POP);
    });
    let mut disc = disc("sample.Main", &[main.build()]);
    disc.insert("BDMV/AUXDATA/packed", miniz_oxide::deflate::compress_to_vec_zlib(&vec![0; 20 << 20], 1));
    assert_eq!(failed(&run_with(disc, Limits { heap_bytes: 8 << 20, ..Limits::default() })), Some(LimitKind::HeapBytes));
}

#[test]
fn searches_and_pixels_count_as_work() {
    let long = "ab".repeat(20_000);
    let mut searched = program(|code| {
        code.text(&long).text("abc").call(op::VIRTUAL, "java/lang/String", "indexOf", "(Ljava/lang/String;)I").op(op::POP);
        code.class(op::NEW, "java/util/StringTokenizer").op(op::DUP).text(&long).text("b");
        code.call(op::SPECIAL, "java/util/StringTokenizer", "<init>", "(Ljava/lang/String;Ljava/lang/String;)V").local(op::ASTORE, 2);
        out(code, 1, |code| {
            code.local(op::ALOAD, 2).call(op::VIRTUAL, "java/util/StringTokenizer", "countTokens", "()I");
        });
    });
    let record = run(&[searched.build()]);
    assert_eq!(told(&record), [(1, 20_000)]);
    let pixels = |width: i32| {
        let mut set = program(|code| {
            const IMAGE: &str = "java/awt/image/BufferedImage";
            code.class(op::NEW, IMAGE).op(op::DUP).int(1_000).int(1_000).int(2).call(op::SPECIAL, IMAGE, "<init>", "(III)V");
            code.int(0).int(0).int(width).int(width).int(1_000_000).ops(&[0xbc, 10]).int(0).int(1_000);
            code.call(op::VIRTUAL, IMAGE, "setRGB", "(IIII[III)V");
        });
        run(&[set.build()]).usage.instructions
    };
    // One pixel of a large array costs far less than all of it.
    assert!(pixels(1_000) - pixels(1) > 900_000);
}
