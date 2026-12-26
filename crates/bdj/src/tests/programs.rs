use super::assemble::{ABSTRACT, ClassBuilder, Code, INTERFACE, PUBLIC, STATIC, SYNCHRONIZED, disc, jar, op};
use super::{MAIN, SECOND, out, program, run, run_with, told, xlet};
use crate::error::BdjError;
use crate::files::image_resource;
use crate::limits::{LimitKind, Limits};
use crate::record::{EventKind, Refusal, RunEnd};

#[test]
fn arithmetic_follows_java() {
    let mut main = program(|code| {
        out(code, 1, |code| {
            code.int(i32::MAX).int(1).op(op::IADD);
        });
        out(code, 2, |code| {
            code.int(-7).int(2).op(op::IDIV);
        });
        out(code, 3, |code| {
            code.int(-7).int(2).op(op::IREM);
        });
        out(code, 4, |code| {
            code.int(i32::MIN).int(-1).op(op::IDIV);
        });
        out(code, 5, |code| {
            code.int(-8).int(33).op(op::ISHR);
        });
        out(code, 6, |code| {
            code.int(-8).int(28).op(op::IUSHR);
        });
        out(code, 7, |code| {
            code.int(200).op(op::I2B);
        });
        out(code, 8, |code| {
            code.long(1 << 33).long(3).ops(&[op::LMUL, op::L2I]);
        });
        out(code, 9, |code| {
            code.ops(&[op::FCONST_0, op::FCONST_0, op::FDIV, op::F2I]);
        });
        out(code, 10, |code| {
            code.ops(&[op::FCONST_0, op::FCONST_0, op::FDIV, op::FCONST_0, op::FCMPG]);
        });
        out(code, 11, |code| {
            code.ops(&[op::FCONST_0, op::FCONST_0, op::FDIV, op::FCONST_0, op::FCMPL]);
        });
        out(code, 12, |code| {
            code.int(6).int(7).ops(&[op::IMUL, op::INEG]);
        });
    });
    let record = run(&[main.build()]);
    let expected = [(1, i32::MIN), (2, -3), (3, -1), (4, i32::MIN), (5, -4), (6, 15), (7, -56), (8, 0), (9, 0), (10, 1), (11, -1), (12, -42)];
    assert_eq!(told(&record), expected);
    assert_eq!(record.end, RunEnd::Idle);
    assert_eq!(record.missing, []);
}

#[test]
fn objects_inherit_and_interfaces_dispatch() {
    let mut shape = ClassBuilder::new("sample/Shape", "java/lang/Object");
    shape.access(PUBLIC | INTERFACE | ABSTRACT).declare("area", "()I");
    let mut square = ClassBuilder::new("sample/Square", "java/lang/Object");
    square.implements("sample/Shape").field(0, "side", "I").method(PUBLIC, "<init>", "(I)V", |code| {
        code.op(op::ALOAD_0).call(op::SPECIAL, "java/lang/Object", "<init>", "()V");
        code.op(op::ALOAD_0).local(op::ILOAD, 1).field(op::PUTFIELD, "sample/Square", "side", "I").op(op::RETURN);
    });
    square.method(PUBLIC, "area", "()I", |code| {
        code.op(op::ALOAD_0).field(op::GETFIELD, "sample/Square", "side", "I").op(op::DUP).ops(&[op::IMUL, op::IRETURN]);
    });
    let mut framed = ClassBuilder::new("sample/Framed", "sample/Square");
    framed.method(PUBLIC, "<init>", "()V", |code| {
        code.op(op::ALOAD_0).int(5).call(op::SPECIAL, "sample/Square", "<init>", "(I)V").op(op::RETURN);
    });
    framed.method(PUBLIC, "area", "()I", |code| {
        code.op(op::ALOAD_0).call(op::SPECIAL, "sample/Square", "area", "()I");
        // The field is the parent's and is named through the child.
        code.op(op::ALOAD_0).field(op::GETFIELD, "sample/Framed", "side", "I").ops(&[op::IADD, op::IRETURN]);
    });
    let mut main = program(|code| {
        out(code, 1, |code| {
            code.class(op::NEW, "sample/Square").op(op::DUP).int(4).call(op::SPECIAL, "sample/Square", "<init>", "(I)V");
            code.interface("sample/Shape", "area", "()I", 1);
        });
        out(code, 2, |code| {
            code.class(op::NEW, "sample/Framed").op(op::DUP).call(op::SPECIAL, "sample/Framed", "<init>", "()V");
            code.interface("sample/Shape", "area", "()I", 1);
        });
    });
    let record = run(&[main.build(), shape.build(), square.build(), framed.build()]);
    assert_eq!(told(&record), [(1, 16), (2, 30)]);
}

#[test]
fn exceptions_reach_the_first_handler_that_fits() {
    let mut main = xlet();
    main.method(STATIC, "fail", "()V", |code| {
        let (start, end, handler) = (code.place(), code.place(), code.place());
        code.here(start).int(1).int(0).op(op::IDIV).op(op::POP).here(end).op(op::RETURN);
        code.here(handler).op(op::ATHROW);
        code.handler(start, end, handler, "java/io/IOException");
    });
    main.method(PUBLIC, "startXlet", "()V", |code| {
        let (start, end, wrong, right) = (code.place(), code.place(), code.place(), code.place());
        code.here(start).call(op::STATIC, MAIN, "fail", "()V").here(end).op(op::RETURN);
        code.here(wrong).op(op::POP);
        out(code, 1, |code| {
            code.int(1);
        });
        code.op(op::RETURN).here(right);
        code.op(op::POP);
        out(code, 2, |code| {
            code.int(2);
        });
        code.op(op::RETURN);
        code.handler(start, end, wrong, "java/lang/NullPointerException").handler(start, end, right, "java/lang/ArithmeticException");
    });
    let record = run(&[main.build()]);
    assert_eq!(told(&record), [(2, 2)]);
}

#[test]
fn an_uncaught_exception_is_part_of_the_record() {
    let mut main = program(|code| {
        code.class(op::NEW, "java/lang/IllegalStateException").op(op::DUP).text("no menu");
        code.call(op::SPECIAL, "java/lang/IllegalStateException", "<init>", "(Ljava/lang/String;)V").op(op::ATHROW);
    });
    let record = run(&[main.build()]);
    let found = record.events.iter().any(|event| match &event.kind {
        EventKind::UncaughtException { class, message } => class == "java/lang/IllegalStateException" && message.contains("no menu"),
        _ => false,
    });
    assert!(found, "{:?}", record.events);
    assert!(!matches!(record.end, RunEnd::Failed(_)), "{:?}", record.end);
}

#[test]
fn a_class_is_initialized_once_and_on_first_use() {
    let mut holder = ClassBuilder::new("sample/Holder", "java/lang/Object");
    holder.field(STATIC, "value", "I").method(STATIC, "<clinit>", "()V", |code| {
        out(code, 1, |code| {
            code.int(1);
        });
        code.int(9).field(op::PUTSTATIC, "sample/Holder", "value", "I").op(op::RETURN);
    });
    let mut main = program(|code| {
        out(code, 2, |code| {
            code.int(2);
        });
        for register in [3, 4] {
            out(code, register, |code| {
                code.field(op::GETSTATIC, "sample/Holder", "value", "I");
            });
        }
    });
    let record = run(&[main.build(), holder.build()]);
    assert_eq!(told(&record), [(2, 2), (1, 1), (3, 9), (4, 9)]);
}

#[test]
fn threads_wait_and_wake_on_the_virtual_clock() {
    let mut main = xlet();
    main.implements("java/lang/Runnable").field(0, "done", "I");
    main.method(PUBLIC, "run", "()V", |code| {
        code.long(700).call(op::STATIC, "java/lang/Thread", "sleep", "(J)V");
        code.op(op::ALOAD_0).call(op::VIRTUAL, MAIN, "finish", "()V").op(op::RETURN);
    });
    main.method(PUBLIC | SYNCHRONIZED, "finish", "()V", |code| {
        code.op(op::ALOAD_0).int(1).field(op::PUTFIELD, MAIN, "done", "I");
        code.op(op::ALOAD_0).call(op::VIRTUAL, "java/lang/Object", "notifyAll", "()V").op(op::RETURN);
    });
    main.method(PUBLIC, "startXlet", "()V", |code| {
        code.call(op::STATIC, "java/lang/System", "currentTimeMillis", "()J").local(op::LSTORE, 1);
        code.class(op::NEW, "java/lang/Thread").op(op::DUP).op(op::ALOAD_0).call(op::SPECIAL, "java/lang/Thread", "<init>", "(Ljava/lang/Runnable;)V");
        code.call(op::VIRTUAL, "java/lang/Thread", "start", "()V");
        code.op(op::ALOAD_0).op(op::MONITOR_ENTER);
        let (again, done) = (code.place(), code.place());
        code.here(again).op(op::ALOAD_0).field(op::GETFIELD, MAIN, "done", "I").jump(op::IF_NE, done);
        code.op(op::ALOAD_0).call(op::VIRTUAL, "java/lang/Object", "wait", "()V").jump(op::GOTO, again);
        code.here(done).op(op::ALOAD_0).op(op::MONITOR_EXIT);
        out(code, 1, |code| {
            code.call(op::STATIC, "java/lang/System", "currentTimeMillis", "()J").local(op::LLOAD, 1).ops(&[op::LSUB, op::L2I]);
        });
        code.op(op::RETURN);
    });
    let classes = [main.build()];
    let record = run(&classes);
    let told = told(&record);
    let [(1, waited)] = told[..] else { panic!("{told:?} {:?}", record.events) };
    assert!((700..=720).contains(&waited), "{waited}");
    assert_eq!(record.usage.virtual_time_ns, 10 * SECOND);
    // The same program gives the same record.
    assert_eq!(run(&classes), record);
}

#[test]
fn a_socket_is_refused_inside_java() {
    let mut main = program(|code| {
        let (start, end, handler, after) = (code.place(), code.place(), code.place(), code.place());
        code.here(start).class(op::NEW, "java/net/Socket").op(op::DUP).text("host.invalid").int(80);
        code.call(op::SPECIAL, "java/net/Socket", "<init>", "(Ljava/lang/String;I)V").op(op::POP).here(end).jump(op::GOTO, after);
        code.here(handler).op(op::POP);
        out(code, 1, |code| {
            code.int(1);
        });
        code.here(after).handler(start, end, handler, "java/io/IOException");
    });
    let record = run(&[main.build()]);
    assert_eq!(told(&record), [(1, 1)]);
    assert_eq!(record.refused, [(Refusal::Network, 1)]);
}

#[test]
fn a_file_outside_the_disc_is_refused_inside_java() {
    let mut main = program(|code| {
        for (register, path) in [(1, "/etc/hosts"), (2, "/disc/../../etc/hosts"), (3, "../../../../etc/hosts")] {
            let (start, end, handler, after) = (code.place(), code.place(), code.place(), code.place());
            code.here(start).class(op::NEW, "java/io/FileInputStream").op(op::DUP).text(path);
            code.call(op::SPECIAL, "java/io/FileInputStream", "<init>", "(Ljava/lang/String;)V").op(op::POP).here(end).jump(op::GOTO, after);
            code.here(handler).op(op::POP);
            out(code, register, |code| {
                code.int(1);
            });
            code.here(after).handler(start, end, handler, "java/lang/SecurityException");
        }
    });
    let record = run(&[main.build()]);
    assert_eq!(told(&record), [(1, 1), (2, 1), (3, 1)]);
    assert_eq!(record.refused, [(Refusal::FileOutsideDisc, 3)]);
}

#[test]
fn a_damaged_class_is_an_error_and_never_a_panic() {
    let mut main = program(|code| {
        out(code, 1, |code| {
            code.int(6).int(7).op(op::IMUL);
        });
        code.text("text").call(op::VIRTUAL, "java/lang/String", "length", "()I").op(op::POP);
    });
    let (name, data) = main.build();
    let limits = crate::Limits { instructions: 2_000_000, ..crate::Limits::default() };
    let run = |data: Vec<u8>| super::run_with(super::disc("sample.Main", &[(name.clone(), data)]), limits.clone());
    assert_eq!(told(&run(data.clone())), [(1, 42)]);
    // The last two bytes count attributes nobody reads.
    for length in 0..data.len() - 2 {
        assert_eq!(told(&run(data[..length].to_vec())), [], "cut at {length}");
    }
    // Each of these comes back with some record, whatever it says.
    for at in 0..data.len() {
        for change in [0x01, 0x80, 0xff] {
            let mut data = data.clone();
            data[at] ^= change;
            run(data);
        }
    }
}

/// The start of a PNG, up to the size, and a mark to tell it by.
fn png(mark: u8) -> Vec<u8> {
    let mut file = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    file.extend([0, 0, 0, 4, 0, 0, 0, 4, 8, 6, 0, 0, 0, 0, 0, 0, mark]);
    file
}

#[test]
fn a_recorded_image_name_leads_to_the_file() {
    /// Draws the image a source on the stack leads to.
    fn draw(code: &mut Code, descriptor: &str, source: impl FnOnce(&mut Code)) {
        code.class(op::NEW, "java/awt/image/BufferedImage").op(op::DUP).int(8).int(8).int(2);
        code.call(op::SPECIAL, "java/awt/image/BufferedImage", "<init>", "(III)V");
        code.call(op::VIRTUAL, "java/awt/image/BufferedImage", "createGraphics", "()Ljava/awt/Graphics2D;");
        code.call(op::STATIC, "java/awt/Toolkit", "getDefaultToolkit", "()Ljava/awt/Toolkit;");
        source(code);
        code.call(op::VIRTUAL, "java/awt/Toolkit", "createImage", descriptor).int(0).int(0).op(0x01);
        code.call(op::VIRTUAL, "java/awt/Graphics", "drawImage", "(Ljava/awt/Image;IILjava/awt/image/ImageObserver;)Z").op(op::POP);
    }
    let main = program(|code| {
        for path in ["/disc/BDMV/JAR/00000/../00000/a.png", "/disc/BDMV/AUXDATA/b.png", "menu/c.png"] {
            draw(code, "(Ljava/lang/String;)Ljava/awt/Image;", |code| {
                code.text(path);
            });
        }
        for address in ["file://localhost/disc/BDMV/AUXDATA/b.png", "jar:file:/disc/BDMV/JAR/00001.jar!/menu/c.png"] {
            draw(code, "(Ljava/net/URL;)Ljava/awt/Image;", |code| {
                code.class(op::NEW, "java/net/URL").op(op::DUP).text(address);
                code.call(op::SPECIAL, "java/net/URL", "<init>", "(Ljava/lang/String;)V");
            });
        }
    })
    .build();
    let mut disc = disc("sample.Main", &[]);
    disc.insert("BDMV/JAR/00001.jar", jar(&[(format!("{}.class", main.0), main.1), ("menu/c.png".to_string(), png(3))]));
    disc.insert("BDMV/JAR/00000/a.png", png(1));
    disc.insert("BDMV/AUXDATA/b.png", png(2));
    disc.insert("BDMV/STREAM/d.png", png(4));

    let record = run_with(disc.clone(), Limits::default());
    let names: Vec<&str> =
        record.events.iter().filter_map(|event| if let EventKind::ImageDrawn { name, .. } = &event.kind { Some(name.as_str()) } else { None }).collect();
    let (beside, data, inside) = ("BDMV/JAR/00000/a.png", "BDMV/AUXDATA/b.png", "BDMV/JAR/00001.jar!/menu/c.png");
    assert_eq!(names, [beside, data, inside, data, inside], "{record:#?}");

    let limits = Limits::default();
    for (name, mark) in [(beside, 1), (data, 2), (inside, 3)] {
        assert_eq!(image_resource(&disc, &limits, name), Ok(Some(png(mark))), "{name}");
    }
    for name in [
        "",
        "BDMV/AUXDATA",
        "BDMV/AUXDATA/none.png",
        "BDMV/JAR/00001.jar!/none.png",
        "BDMV/JAR/00001.jar!/sample/Main.class",
        "BDMV/JAR/00009.jar!/menu/c.png",
        "BDMV/STREAM/d.png",
        "BDMV/AUXDATA/../STREAM/d.png",
        "/persistent/a.png",
        "image-0123456789abcdef",
    ] {
        assert_eq!(image_resource(&disc, &limits, name), Ok(None), "{name}");
    }
    let small = Limits { file_bytes: 8, ..Limits::default() };
    assert_eq!(image_resource(&disc, &small, data), Err(BdjError::Limit { which: LimitKind::FileBytes }));
    let small = Limits { jar_entry_bytes: 8, ..Limits::default() };
    assert_eq!(image_resource(&disc, &small, inside), Err(BdjError::Limit { which: LimitKind::JarEntryBytes }));
    assert!(matches!(image_resource(&disc, &limits, "BDMV/AUXDATA/b.png!/c.png"), Err(BdjError::MalformedFile { .. })));
}
