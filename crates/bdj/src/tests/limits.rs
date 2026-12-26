//! Every limit ends the run with its own error.

use super::assemble::{ClassBuilder, Code, PUBLIC, STATIC, disc, op};
use super::{MAIN, SECOND, program, run_with, xlet};
use crate::error::BdjError;
use crate::limits::{LimitKind, Limits};
use crate::record::RunEnd;

fn assert_ends(classes: &[(String, Vec<u8>)], limits: Limits, which: LimitKind) {
    let record = run_with(disc("sample.Main", classes), limits);
    assert_eq!(record.end, RunEnd::Failed(BdjError::Limit { which }));
}

/// Repeats without an end.
fn forever(write: impl Fn(&mut Code)) -> ClassBuilder {
    program(|code| {
        let again = code.place();
        code.here(again);
        write(code);
        code.jump(op::GOTO, again);
    })
}

/// Puts an array of `size` bytes into a list that is kept.
fn hoard(size: i32) -> ClassBuilder {
    let mut class = xlet();
    class.field(STATIC, "kept", "Ljava/util/ArrayList;");
    class.method(PUBLIC, "startXlet", "()V", |code| {
        code.class(op::NEW, "java/util/ArrayList").op(op::DUP).call(op::SPECIAL, "java/util/ArrayList", "<init>", "()V");
        code.field(op::PUTSTATIC, MAIN, "kept", "Ljava/util/ArrayList;");
        let again = code.place();
        code.here(again).field(op::GETSTATIC, MAIN, "kept", "Ljava/util/ArrayList;").int(size).ops(&[0xbc, 8]);
        code.call(op::VIRTUAL, "java/util/ArrayList", "add", "(Ljava/lang/Object;)Z").op(op::POP).jump(op::GOTO, again);
    });
    class
}

#[test]
fn instructions() {
    assert_ends(&[forever(|_| {}).build()], Limits { instructions: 1_000_000, ..Limits::default() }, LimitKind::Instructions);
}

#[test]
fn virtual_time() {
    let mut main = forever(|code| {
        code.long(100).call(op::STATIC, "java/lang/Thread", "sleep", "(J)V");
    });
    assert_ends(&[main.build()], Limits { virtual_time_ns: SECOND, ..Limits::default() }, LimitKind::VirtualTime);
}

#[test]
fn heap_bytes_and_objects() {
    assert_ends(&[hoard(10_000).build()], Limits { heap_bytes: 1 << 20, ..Limits::default() }, LimitKind::HeapBytes);
    assert_ends(&[hoard(1).build()], Limits { heap_objects: 5_000, ..Limits::default() }, LimitKind::HeapObjects);
}

#[test]
fn garbage_does_not_count() {
    let mut main = program(|code| {
        let again = code.place();
        code.int(5_000).local(op::ISTORE, 1).here(again).int(10_000).ops(&[0xbc, 8, op::POP]);
        code.local(op::ILOAD, 1).int(1).op(op::ISUB).ops(&[op::DUP]).local(op::ISTORE, 1).jump(op::IF_NE, again);
    });
    // 50 MB in all, none of it kept.
    let record = run_with(disc("sample.Main", &[main.build()]), Limits { heap_bytes: 40 << 20, ..Limits::default() });
    assert_eq!(record.end, RunEnd::Idle);
}

#[test]
fn threads() {
    let mut main = xlet();
    main.implements("java/lang/Runnable");
    main.method(PUBLIC, "run", "()V", |code| {
        code.long(1_000_000).call(op::STATIC, "java/lang/Thread", "sleep", "(J)V").op(op::RETURN);
    });
    main.method(PUBLIC, "startXlet", "()V", |code| {
        let again = code.place();
        code.here(again).class(op::NEW, "java/lang/Thread").op(op::DUP).op(op::ALOAD_0);
        code.call(op::SPECIAL, "java/lang/Thread", "<init>", "(Ljava/lang/Runnable;)V").call(op::VIRTUAL, "java/lang/Thread", "start", "()V");
        code.jump(op::GOTO, again);
    });
    assert_ends(&[main.build()], Limits { threads: 20, ..Limits::default() }, LimitKind::Threads);
}

#[test]
fn call_depth() {
    let mut main = xlet();
    main.method(PUBLIC, "startXlet", "()V", |code| {
        code.op(op::ALOAD_0).call(op::VIRTUAL, MAIN, "startXlet", "()V").op(op::RETURN);
    });
    assert_ends(&[main.build()], Limits { call_depth: 100, ..Limits::default() }, LimitKind::CallDepth);
}

#[test]
fn classes() {
    let mut classes = Vec::new();
    let mut main = program(|code| {
        for number in 0..40 {
            let name = format!("sample/Part{number}");
            code.class(op::NEW, &name).op(op::POP);
        }
    });
    classes.push(main.build());
    for number in 0..40 {
        classes.push(ClassBuilder::new(&format!("sample/Part{number}"), "java/lang/Object").constructor().build());
    }
    assert_ends(&classes, Limits { classes: 30, ..Limits::default() }, LimitKind::Classes);
}

#[test]
fn array_elements() {
    let mut main = program(|code| {
        code.int(1_001).ops(&[0xbc, 10, op::POP]);
    });
    assert_ends(&[main.build()], Limits { array_elements: 1_000, ..Limits::default() }, LimitKind::ArrayElements);
}

#[test]
fn string_units() {
    let mut main = xlet();
    main.method(PUBLIC, "startXlet", "()V", |code| {
        code.class(op::NEW, "java/lang/StringBuffer").op(op::DUP).call(op::SPECIAL, "java/lang/StringBuffer", "<init>", "()V");
        let again = code.place();
        code.here(again).text("some more text").call(op::VIRTUAL, "java/lang/StringBuffer", "append", "(Ljava/lang/String;)Ljava/lang/StringBuffer;");
        code.jump(op::GOTO, again);
    });
    assert_ends(&[main.build()], Limits { string_units: 10_000, ..Limits::default() }, LimitKind::StringUnits);
}

#[test]
fn files_and_archives() {
    let classes = [program(|_| {}).build()];
    assert_ends(&classes, Limits { jar_entries: 0, ..Limits::default() }, LimitKind::JarEntries);
    assert_ends(&classes, Limits { jar_entry_bytes: 10, ..Limits::default() }, LimitKind::JarEntryBytes);
    assert_ends(&classes, Limits { file_bytes: 300, ..Limits::default() }, LimitKind::FileBytes);
    assert_ends(&classes, Limits { disc_bytes: 400, ..Limits::default() }, LimitKind::DiscBytes);
}

#[test]
fn storage_bytes() {
    let mut main = program(|code| {
        code.class(op::NEW, "java/io/FileOutputStream").op(op::DUP);
        code.class(op::NEW, "java/lang/StringBuffer").op(op::DUP).call(op::SPECIAL, "java/lang/StringBuffer", "<init>", "()V");
        code.text("dvb.persistent.root").call(op::STATIC, "java/lang/System", "getProperty", "(Ljava/lang/String;)Ljava/lang/String;");
        code.call(op::VIRTUAL, "java/lang/StringBuffer", "append", "(Ljava/lang/String;)Ljava/lang/StringBuffer;");
        code.text("/7fff0001/4001/log").call(op::VIRTUAL, "java/lang/StringBuffer", "append", "(Ljava/lang/String;)Ljava/lang/StringBuffer;");
        code.call(op::VIRTUAL, "java/lang/StringBuffer", "toString", "()Ljava/lang/String;");
        code.call(op::SPECIAL, "java/io/FileOutputStream", "<init>", "(Ljava/lang/String;)V");
        let again = code.place();
        code.here(again).op(op::DUP).int(1_000).ops(&[0xbc, 8]).call(op::VIRTUAL, "java/io/FileOutputStream", "write", "([B)V");
        code.op(op::DUP).call(op::VIRTUAL, "java/io/FileOutputStream", "flush", "()V");
        code.jump(op::GOTO, again);
    });
    assert_ends(&[main.build()], Limits { storage_bytes: 100_000, instructions: 100_000_000, ..Limits::default() }, LimitKind::StorageBytes);
}

#[test]
fn events() {
    let mut main = xlet();
    main.method(PUBLIC, "startXlet", "()V", |code| {
        code.int(0).local(op::ISTORE, 1);
        let again = code.place();
        code.here(again).int(1).local(op::ILOAD, 1).call(op::STATIC, MAIN, "out", "(II)V");
        code.local(op::ILOAD, 1).int(1).op(op::IADD).local(op::ISTORE, 1).jump(op::GOTO, again);
    });
    assert_ends(&[main.build()], Limits { events: 100, ..Limits::default() }, LimitKind::Events);
}
