//! `java.lang.System`, threads, class loaders, digests, and the parts of
//! the platform that are refused: processes, leaving the machine, native
//! code and reflection on members.

use super::io::open_archive;
use super::lang::{all_bytes, byte_array, bytes_of, caller_loader, elements, find_class, milliseconds, resource_stream, resource_url, same};
use super::net::{url_path, url_text};
use super::{NativeFn, Natives, no, nothing, null, yes};
use crate::record::Refusal;
use crate::vm::Vm;
use crate::vm::class::{LoaderId, PathEntry, Target};
use crate::vm::flow::{Exc, Flow, Invocation, Outcome, Then, raise};
use crate::vm::heap::Payload;
use crate::vm::value::{Arguments, NULL, Ref, Value};
use std::rc::Rc;

/// The properties of the player. What is not here is unset.
const PROPERTIES: &[(&str, &str)] = &[
    ("aacs.bluray.mc.capability", "NO"),
    ("aacs.bluray.online.capability", "YES"),
    ("bluray.bindingunit.root", "/binding"),
    ("bluray.event.extension", "YES"),
    ("bluray.jmf.subtitlestyle", "YES"),
    ("bluray.localstorage.level", "5"),
    ("bluray.localstorage.maxlevel", "5"),
    ("bluray.localstorage.name", "HDD"),
    ("bluray.localstorage.removable", "NO"),
    ("bluray.mediaselect", "NO"),
    ("bluray.memory.audio", "8192"),
    ("bluray.memory.audio_plus_img", "139264"),
    ("bluray.memory.font_cache", "4096"),
    ("bluray.memory.images", "131072"),
    ("bluray.memory.java_heap", "32768"),
    ("bluray.network.connected", "YES"),
    ("bluray.p1.version.major", "1"),
    ("bluray.p1.version.micro", "0"),
    ("bluray.p1.version.minor", "1"),
    ("bluray.p2.version.major", "1"),
    ("bluray.p2.version.micro", "0"),
    ("bluray.p2.version.minor", "0"),
    ("bluray.p5.version.major", "1"),
    ("bluray.p5.version.micro", "0"),
    ("bluray.p5.version.minor", "0"),
    ("bluray.prefetchedplaylistloading", "NO"),
    ("bluray.profile.1", "YES"),
    ("bluray.profile.2", "YES"),
    ("bluray.rccapability.holdandrelease", "YES"),
    ("bluray.rccapability.release", "YES"),
    ("bluray.rccapability.repeatonhold", "NO"),
    ("bluray.vfs.root", "/disc"),
    ("bluray.video.autoresume", "NO"),
    ("dvb.persistent.root", "/persistent"),
    ("dvb.returnchannel.timeout", "30"),
    ("file.encoding", "ISO8859_1"),
    ("file.separator", "/"),
    ("havi.implementation.name", "player"),
    ("havi.implementation.vendor", "player"),
    ("havi.implementation.version", "1.1"),
    ("havi.specification.name", "HAVi"),
    ("havi.specification.vendor", "HAVi"),
    ("havi.specification.version", "1.1"),
    ("java.awt.graphicsenv", "player"),
    ("java.specification.name", "Personal Basis Profile"),
    ("java.vendor", "player"),
    ("java.version", "1.4.2"),
    ("java.vm.name", "player"),
    ("java.vm.version", "1"),
    ("line.separator", "\n"),
    ("mhp.eb.version.major", "1"),
    ("mhp.eb.version.micro", "3"),
    ("mhp.eb.version.minor", "0"),
    ("mhp.ia.version.major", "1"),
    ("mhp.ia.version.micro", "3"),
    ("mhp.ia.version.minor", "0"),
    ("mhp.ib.version.major", "1"),
    ("mhp.ib.version.micro", "3"),
    ("mhp.ib.version.minor", "0"),
    ("mhp.profile.enhanced_broadcast", "YES"),
    ("mhp.profile.interactive_broadcast", "YES"),
    ("mhp.profile.internet_access", "YES"),
    ("os.arch", "virtual"),
    ("os.name", "player"),
    ("os.version", "1"),
    ("path.separator", ":"),
    ("user.language", "en"),
    ("user.region", "US"),
];

/// The register that tells what the player can do.
const PROFILE_REGISTER: usize = 31;

fn get_property(vm: &mut Vm, name: &str) -> Outcome {
    match name {
        "user.dir" => {
            let home = format!("{}/", vm.home());
            return vm.string(&home);
        }
        "bluray.profile.5" => {
            let supported = vm.player.player_register(PROFILE_REGISTER, vm.now).unwrap_or(0) & 0x10 != 0;
            return vm.string(if supported { "YES" } else { "NO" });
        }
        _ => {}
    }
    match PROPERTIES.binary_search_by_key(&name, |(name, _)| name) {
        Ok(at) => vm.string(PROPERTIES.get(at).map(|(_, value)| *value).unwrap_or("")),
        Err(_) => Ok(NULL),
    }
}

/// What a disc set with `setProperty`, kept as one object for the run.
fn property(vm: &mut Vm, a: &[Value]) -> Outcome {
    if a.at(0).is_null() {
        return raise(Exc::NullPointer, "");
    }
    let Value::Ref(set) = vm.single("java/util/Properties")? else { return Ok(NULL) };
    if let Some(value) = super::util::get(vm, set, a.at(0))? {
        return Ok(Value::Ref(value));
    }
    let name = vm.text(a.at(0))?;
    match get_property(vm, &name)? {
        Value::Ref(Ref::NULL) => Ok(a.value(1)).map(|value| if value == Value::Nothing { NULL } else { value }),
        value => Ok(value),
    }
}

fn set_property(vm: &mut Vm, a: &[Value]) -> Outcome {
    let old = property(vm, a.get(..1).unwrap_or_default())?;
    let Value::Ref(set) = vm.single("java/util/Properties")? else { return Ok(NULL) };
    super::util::put(vm, set, a.at(0), a.at(1))?;
    Ok(old)
}

fn array_copy(vm: &mut Vm, a: &[Value]) -> Outcome {
    let (from, to) = (a.at(0), a.at(2));
    if from.is_null() || to.is_null() {
        return raise(Exc::NullPointer, "");
    }
    let (Some(from_length), Some(to_length)) = (vm.payload(from)?.array_length(), vm.payload(to)?.array_length()) else {
        return raise(Exc::ArrayStore, "not an array");
    };
    let source = super::lang::span(from_length, a.int(1), a.int(4), Exc::ArrayIndex)?;
    let target = super::lang::span(to_length, a.int(3), a.int(4), Exc::ArrayIndex)?;
    vm.charge(source.len() / 16);
    /// Copies within one array when both are the same, or between two.
    macro_rules! copy {
        ($($kind:ident),*) => {
            match vm.payload(from)? {
                $(Payload::$kind(items) => {
                    let part = items.get(source).unwrap_or_default().to_vec();
                    match vm.payload_mut(to)? {
                        Payload::$kind(items) => {
                            for (to, from) in items.get_mut(target).unwrap_or_default().iter_mut().zip(part) {
                                *to = from;
                            }
                            Ok(Value::Nothing)
                        }
                        _ => raise(Exc::ArrayStore, "arrays differ"),
                    }
                })*
                _ => raise(Exc::ArrayStore, "not an array"),
            }
        };
    }
    copy!(Bytes, Chars, Shorts, Ints, Longs, Floats, Doubles, Refs)
}

pub(super) fn null_print(vm: &mut Vm, _: &[Value]) -> Outcome {
    vm.make_with("java/io/PrintStream", Payload::Wrapped(Ref::NULL)).map(Value::Ref)
}

fn exit(vm: &mut Vm, _: &[Value]) -> Outcome {
    vm.record.refuse(vm.now, Refusal::Exit);
    raise(Exc::Security, "exit")
}

fn execute(vm: &mut Vm, _: &[Value]) -> Outcome {
    vm.record.refuse(vm.now, Refusal::Process);
    raise(Exc::Security, "exec")
}

fn native_library(vm: &mut Vm, _: &[Value]) -> Outcome {
    vm.record.refuse(vm.now, Refusal::NativeLibrary);
    raise(Exc::Security, "native library")
}

fn security_policy(vm: &mut Vm, _: &[Value]) -> Outcome {
    vm.record.refuse(vm.now, Refusal::SecurityPolicy);
    raise(Exc::Security, "security policy")
}

fn reflection(vm: &mut Vm, _: &[Value]) -> Outcome {
    vm.record.refuse(vm.now, Refusal::Reflection);
    raise(Exc::Security, "reflection")
}

// ----- threads -----

fn new_thread(vm: &mut Vm, r: Ref, target: Ref, name: Ref) -> Outcome {
    let name = if name.is_null() {
        let text = vm.string(&format!("Thread-{}", vm.threads.len()))?;
        if let Value::Ref(name) = text { name } else { Ref::NULL }
    } else {
        name
    };
    *vm.payload_mut(r)? = Payload::Thread { target, name, id: None };
    Ok(Value::Nothing)
}

fn thread_id(vm: &Vm, r: Ref) -> Outcome<Option<crate::vm::thread::ThreadId>> {
    match vm.payload(r)? {
        Payload::Thread { id, .. } => Ok(*id),
        _ => Ok(None),
    }
}

fn start(vm: &mut Vm, a: &[Value]) -> Outcome {
    let Payload::Thread { target, id, .. } = vm.payload(a.this())? else { return Ok(Value::Nothing) };
    let (target, id) = (*target, *id);
    if id.is_some() {
        return raise(Exc::IllegalThreadState, "");
    }
    let started = vm.start_thread(a.this(), target)?;
    if let Payload::Thread { id, .. } = vm.payload_mut(a.this())? {
        // A thread without a body has ended already.
        *id = Some(started.unwrap_or_default());
    }
    Ok(Value::Nothing)
}

fn join(vm: &mut Vm, a: &[Value]) -> Outcome {
    let time = if a.len() > 1 { milliseconds(a.long(1))? } else { 0 };
    match thread_id(vm, a.this())? {
        Some(id) if vm.is_alive(id) => vm.join(id, time),
        _ => Ok(Value::Nothing),
    }
}

const THREAD: &[(&str, &str, NativeFn)] = &[
    ("<init>", "()", |vm, a| new_thread(vm, a.this(), Ref::NULL, Ref::NULL)),
    ("<init>", "(Ljava/lang/String;)", |vm, a| new_thread(vm, a.this(), Ref::NULL, a.at(1))),
    ("<init>", "(Ljava/lang/Runnable;", |vm, a| new_thread(vm, a.this(), a.at(1), a.at(2))),
    ("<init>", "(Ljava/lang/ThreadGroup;Ljava/lang/Runnable;", |vm, a| new_thread(vm, a.this(), a.at(2), a.at(3))),
    ("<init>", "(Ljava/lang/ThreadGroup;", |vm, a| new_thread(vm, a.this(), Ref::NULL, a.at(2))),
    ("run", "", |vm, a| match vm.payload(a.this())? {
        Payload::Thread { target, .. } if !target.is_null() => {
            let target = *target;
            Err(vm.tail_call(target, "run", "()V", &[], Then::Push))
        }
        _ => Ok(Value::Nothing),
    }),
    ("start", "", start),
    ("currentThread", "", |vm, _| vm.current_thread().map(Value::Ref)),
    ("sleep", "", |vm, a| {
        let time = milliseconds(a.long(0))?;
        vm.sleep(time)
    }),
    ("yield", "", |vm, _| vm.sleep(0)),
    ("interrupt", "", |vm, a| {
        if let Some(id) = thread_id(vm, a.this())? {
            vm.interrupt(id);
        }
        Ok(Value::Nothing)
    }),
    ("interrupted", "", |vm, _| Ok(Value::of(std::mem::take(&mut vm.current.interrupted)))),
    ("isInterrupted", "", |vm, a| {
        let id = thread_id(vm, a.this())?;
        Ok(Value::of(id.and_then(|id| vm.thread_mut(id)).is_some_and(|thread| thread.interrupted)))
    }),
    ("isAlive", "", |vm, a| Ok(Value::of(thread_id(vm, a.this())?.is_some_and(|id| vm.is_alive(id))))),
    ("join", "", join),
    ("getName", "", |vm, a| Ok(if let Payload::Thread { name, .. } = vm.payload(a.this())? { Value::Ref(*name) } else { NULL })),
    ("setName", "", |vm, a| {
        if let Payload::Thread { name, .. } = vm.payload_mut(a.this())? {
            *name = a.at(1);
        }
        Ok(Value::Nothing)
    }),
    ("toString", "", |vm, a| {
        let name = if let Payload::Thread { name, .. } = vm.payload(a.this())? { *name } else { Ref::NULL };
        let text = format!("Thread[{}]", vm.text_or_empty(name));
        vm.string(&text)
    }),
    ("setDaemon", "", nothing),
    ("isDaemon", "", no),
    ("setPriority", "", nothing),
    ("getPriority", "", |_, _| Ok(Value::Int(5))),
    ("getThreadGroup", "", |vm, _| vm.single("java/lang/ThreadGroup")),
    ("activeCount", "", |vm, _| Ok(Value::Int(vm.threads.len() as i32 + 1))),
    ("holdsLock", "", yes),
    ("checkAccess", "", nothing),
    ("dumpStack", "", nothing),
    ("getContextClassLoader", "", |vm, _| vm.single("org/dvb/lang/DVBClassLoader")),
    ("setContextClassLoader", "", nothing),
];

// ----- class loaders -----

/// The loader of the application that is calling. Every loader a disc makes
/// adds its archives to that application's class path.
fn app_loader(vm: &Vm) -> LoaderId {
    let loader = caller_loader(vm);
    if loader == LoaderId::default() { LoaderId(vm.current.app.0) } else { loader }
}

pub(super) fn add_archive(vm: &mut Vm, path: &str) -> Outcome<()> {
    let path = vm.absolute(path);
    let jar = open_archive(vm, &path)?;
    let name = path.rsplit('/').next().unwrap_or("").trim_end_matches(".jar").to_string();
    let loader = app_loader(vm);
    let Some(found) = vm.loaders.get(loader.0 as usize) else { return Ok(()) };
    let entries = found.path.len();
    if found.path.iter().any(|entry| *entry.name == *name || Rc::ptr_eq(&entry.jar, &jar)) {
        return Ok(());
    }
    vm.work(entries)?;
    vm.grow(size_of::<PathEntry>() + name.len())?;
    if let Some(loader) = vm.loaders.get_mut(loader.0 as usize) {
        loader.path.push(PathEntry { name: name.into(), jar, prefix: String::new() });
    }
    Ok(())
}

fn new_loader(vm: &mut Vm, urls: Ref) -> Outcome<()> {
    if urls.is_null() {
        return raise(Exc::NullPointer, "");
    }
    for url in elements(vm, urls)? {
        let text = url_text(vm, url)?;
        let Some(path) = url_path(&text) else { continue };
        // A URL that leads nowhere only fails when a class is wanted.
        match add_archive(vm, path) {
            Ok(()) | Err(Flow::Raise(..)) => {}
            Err(flow) => return Err(flow),
        }
    }
    Ok(())
}

fn load_class(vm: &mut Vm, a: &[Value]) -> Outcome {
    let name = vm.text(a.at(1))?;
    let loader = app_loader(vm);
    let class = find_class(vm, loader, &name)?;
    vm.mirror(class).map(Value::Ref)
}

const LOADER: &[(&str, &str, NativeFn)] = &[
    ("loadClass", "", load_class),
    ("findClass", "", load_class),
    ("getParent", "", null),
    ("getSystemClassLoader", "", |vm, _| vm.single("org/dvb/lang/DVBClassLoader")),
    ("getResource", "", |vm, a| {
        let (name, loader) = (vm.text(a.at(1))?, app_loader(vm));
        resource_url(vm, loader, &name)
    }),
    ("getResourceAsStream", "", |vm, a| {
        let (name, loader) = (vm.text(a.at(1))?, app_loader(vm));
        resource_stream(vm, loader, &name)
    }),
    ("defineClass", "", security_policy),
];

// ----- references -----

const REFERENCE: &[(&str, &str, NativeFn)] = &[
    ("<init>", "", |vm, a| {
        vm.set_field(a.this(), "referent", a.value(1));
        Ok(Value::Nothing)
    }),
    ("get", "", |vm, a| Ok(vm.field(a.this(), "referent"))),
    ("clear", "", |vm, a| {
        vm.set_field(a.this(), "referent", NULL);
        Ok(Value::Nothing)
    }),
    ("enqueue", "", no),
    ("isEnqueued", "", no),
];

// ----- digests -----

/// The message with its padding, in blocks of 64 bytes.
fn padded(data: &[u8], big_endian: bool) -> Vec<u8> {
    let bits = (data.len() as u64).wrapping_mul(8);
    let mut padded = data.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend(if big_endian { bits.to_be_bytes() } else { bits.to_le_bytes() });
    padded
}

fn words(block: &[u8], big_endian: bool) -> impl Iterator<Item = u32> {
    block.as_chunks::<4>().0.iter().map(move |bytes| if big_endian { u32::from_be_bytes(*bytes) } else { u32::from_le_bytes(*bytes) })
}

fn md5(data: &[u8]) -> Vec<u8> {
    const TURNS: [[u32; 4]; 4] = [[7, 12, 17, 22], [5, 9, 14, 20], [4, 11, 16, 23], [6, 10, 15, 21]];
    let mut state = [0x6745_2301u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    for block in padded(data, false).as_chunks::<64>().0 {
        let block: Vec<u32> = words(block, false).collect();
        let [mut a, mut b, mut c, mut d] = state;
        for step in 0..64usize {
            let (mix, at) = match step / 16 {
                0 => (b & c | !b & d, step),
                1 => (d & b | !d & c, 5 * step + 1),
                2 => (b ^ c ^ d, 3 * step + 5),
                _ => (c ^ (b | !d), 7 * step),
            };
            let constant = ((step as f64 + 1.0).sin().abs() * 4_294_967_296.0) as u32;
            let word = block.get(at % 16).copied().unwrap_or(0);
            let turn = TURNS.get(step / 16).and_then(|turns| turns.get(step % 4)).copied().unwrap_or(0);
            let sum = a.wrapping_add(mix).wrapping_add(constant).wrapping_add(word);
            (a, d, c, b) = (d, c, b, b.wrapping_add(sum.rotate_left(turn)));
        }
        for (part, value) in state.iter_mut().zip([a, b, c, d]) {
            *part = part.wrapping_add(value);
        }
    }
    state.iter().flat_map(|part| part.to_le_bytes()).collect()
}

fn sha1(data: &[u8]) -> Vec<u8> {
    let mut state = [0x6745_2301u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476, 0xc3d2_e1f0];
    for block in padded(data, true).as_chunks::<64>().0 {
        let mut schedule: Vec<u32> = words(block, true).collect();
        for at in 16..80 {
            let word = [3, 8, 14, 16].iter().fold(0, |word, back| word ^ schedule.get(at - back).copied().unwrap_or(0));
            schedule.push(word.rotate_left(1));
        }
        let [mut a, mut b, mut c, mut d, mut e] = state;
        for (step, word) in schedule.iter().enumerate() {
            let (mix, constant) = match step / 20 {
                0 => (b & c | !b & d, 0x5a82_7999u32),
                1 => (b ^ c ^ d, 0x6ed9_eba1),
                2 => (b & c | b & d | c & d, 0x8f1b_bcdc),
                _ => (b ^ c ^ d, 0xca62_c1d6),
            };
            let sum = a.rotate_left(5).wrapping_add(mix).wrapping_add(e).wrapping_add(constant).wrapping_add(*word);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, sum);
        }
        for (part, value) in state.iter_mut().zip([a, b, c, d, e]) {
            *part = part.wrapping_add(value);
        }
    }
    state.iter().flat_map(|part| part.to_be_bytes()).collect()
}

fn digest(vm: &mut Vm, r: Ref) -> Outcome {
    let output = vm.field_ref(r, "output");
    let algorithm = vm.text_or_empty(vm.field_ref(r, "algorithm"));
    let data = if let Payload::Output { data, .. } = vm.payload_mut(output)? { std::mem::take(data) } else { Vec::new() };
    vm.charge(data.len());
    let bytes = if algorithm == "MD5" { md5(&data) } else { sha1(&data) };
    byte_array(vm, &bytes).map(Value::Ref)
}

fn update(vm: &mut Vm, a: &[Value]) -> Outcome {
    let data = match a.value(1) {
        Value::Int(byte) => vec![byte as u8],
        _ if a.len() > 2 => bytes_of(vm, a.at(1), a.int(2), a.int(3))?,
        _ => all_bytes(vm, a.at(1))?,
    };
    let output = vm.field_ref(a.this(), "output");
    super::io::write_bytes(vm, output, &data)
}

const DIGEST: &[(&str, &str, NativeFn)] = &[
    ("getInstance", "", |vm, a| {
        let algorithm = match vm.text(a.at(0))?.to_ascii_uppercase().as_str() {
            "MD5" => "MD5",
            "SHA" | "SHA1" | "SHA-1" => "SHA-1",
            other => return raise(Exc::NoSuchAlgorithm, other),
        };
        let algorithm = vm.string(algorithm)?;
        let output = vm.make_with("java/io/ByteArrayOutputStream", Payload::Output { data: Vec::new(), path: None })?;
        vm.make("java/security/MessageDigest", &[("output", Value::Ref(output)), ("algorithm", algorithm)]).map(Value::Ref)
    }),
    ("update", "", update),
    ("digest", "([B)", |vm, a| {
        update(vm, a)?;
        digest(vm, a.this())
    }),
    ("digest", "", |vm, a| digest(vm, a.this())),
    ("reset", "", |vm, a| {
        let output = vm.field_ref(a.this(), "output");
        if let Payload::Output { data, .. } = vm.payload_mut(output)? {
            data.clear();
        }
        Ok(Value::Nothing)
    }),
    ("getAlgorithm", "", |vm, a| Ok(vm.field(a.this(), "algorithm"))),
    ("getDigestLength", "", |vm, a| Ok(Value::Int(if vm.text_or_empty(vm.field_ref(a.this(), "algorithm")) == "MD5" { 16 } else { 20 }))),
    ("isEqual", "", |vm, a| Ok(Value::of(all_bytes(vm, a.at(0))? == all_bytes(vm, a.at(1))?))),
];

/// Runs the action in place of the call.
fn privileged(vm: &mut Vm, a: &[Value]) -> Outcome {
    if a.at(0).is_null() {
        return raise(Exc::NullPointer, "");
    }
    let class = vm.object(a.at(0))?.class;
    let (name, descriptor) = (vm.names.intern("run"), vm.names.intern("()Ljava/lang/Object;"));
    match vm.find_method(class, name, descriptor)? {
        Target::Nothing => Ok(NULL),
        target => Err(Flow::Invoke(Box::new(Invocation { target, arguments: vec![a.value(0)], then: Then::Push }))),
    }
}

pub(super) const NATIVES: Natives = &[
    (
        "java/lang/System",
        &[
            ("getProperty", "", property),
            ("setProperty", "", set_property),
            ("getProperties", "", |vm, _| vm.single("java/util/Properties")),
            ("currentTimeMillis", "", |vm, _| Ok(Value::Long(vm.time_ms()))),
            ("nanoTime", "", |vm, _| Ok(Value::Long(vm.now as i64))),
            ("arraycopy", "", array_copy),
            ("identityHashCode", "", |_, a| Ok(Value::Int(a.at(0).0 as i32))),
            ("gc", "", nothing),
            ("runFinalization", "", nothing),
            ("getenv", "", null),
            ("getSecurityManager", "", null),
            ("setSecurityManager", "", security_policy),
            ("setOut", "", nothing),
            ("setErr", "", nothing),
            ("exit", "", exit),
            ("loadLibrary", "", native_library),
            ("load", "", native_library),
        ],
    ),
    (
        "java/lang/Runtime",
        &[
            ("getRuntime", "", |vm, _| vm.single("java/lang/Runtime")),
            ("totalMemory", "", |_, _| Ok(Value::Long(32 << 20))),
            ("maxMemory", "", |_, _| Ok(Value::Long(32 << 20))),
            ("freeMemory", "", |_, _| Ok(Value::Long(16 << 20))),
            ("availableProcessors", "", |_, _| Ok(Value::Int(1))),
            ("gc", "", nothing),
            ("runFinalization", "", nothing),
            ("exit", "", exit),
            ("halt", "", exit),
            ("exec", "", execute),
            ("loadLibrary", "", native_library),
            ("load", "", native_library),
        ],
    ),
    ("java/lang/Thread", THREAD),
    (
        "java/lang/ThreadGroup",
        &[
            ("<init>", "", |vm, a| {
                vm.set_field(a.this(), "name", a.value(a.len().saturating_sub(1)));
                Ok(Value::Nothing)
            }),
            ("getName", "", |vm, a| Ok(vm.field(a.this(), "name"))),
            ("getParent", "", null),
            ("activeCount", "", |vm, _| Ok(Value::Int(vm.threads.len() as i32 + 1))),
            ("enumerate", "", |_, _| Ok(Value::Int(0))),
            ("getMaxPriority", "", |_, _| Ok(Value::Int(10))),
            ("setMaxPriority", "", nothing),
            ("setDaemon", "", nothing),
            ("isDaemon", "", no),
            ("interrupt", "", nothing),
            ("checkAccess", "", nothing),
        ],
    ),
    ("java/lang/SecurityManager", &[("checkPermission", "", nothing)]),
    ("java/lang/ClassLoader", LOADER),
    (
        "java/net/URLClassLoader",
        &[
            ("<init>", "", |vm, a| new_loader(vm, a.at(1)).map(|()| Value::Nothing)),
            ("newInstance", "", |vm, a| {
                new_loader(vm, a.at(0))?;
                vm.make("java/net/URLClassLoader", &[]).map(Value::Ref)
            }),
        ],
    ),
    (
        "org/dvb/lang/DVBClassLoader",
        &[
            ("<init>", "", |vm, a| new_loader(vm, a.at(1)).map(|()| Value::Nothing)),
            ("newInstance", "", |vm, a| {
                new_loader(vm, a.at(0))?;
                vm.make("org/dvb/lang/DVBClassLoader", &[]).map(Value::Ref)
            }),
        ],
    ),
    (
        "java/lang/reflect/Array",
        &[
            ("getLength", "", |vm, a| match vm.payload(a.at(0))?.array_length() {
                Some(length) => Ok(Value::Int(length as i32)),
                None => raise(Exc::IllegalArgument, "not an array"),
            }),
            ("newInstance", "(Ljava/lang/Class;I)", |vm, a| {
                let Payload::Class(element) = vm.payload(a.at(0))? else { return raise(Exc::NullPointer, "") };
                let element = *element;
                vm.new_object_array(element, a.int(1)).map(Value::Ref)
            }),
            ("get", "(", reflection),
        ],
    ),
    ("java/lang/reflect/Method", &[("invoke", "", reflection)]),
    ("java/lang/reflect/Constructor", &[("newInstance", "", reflection)]),
    ("java/lang/reflect/Field", &[("get", "", reflection), ("set", "", reflection)]),
    ("java/lang/ref/Reference", REFERENCE),
    ("java/security/AccessController", &[("doPrivileged", "", privileged), ("checkPermission", "", nothing), ("getContext", "", null)]),
    ("java/security/MessageDigest", DIGEST),
    ("java/security/SecureRandom", &[("getInstance", "", |vm, _| vm.single("java/security/SecureRandom")), ("getAlgorithm", "", |vm, _| vm.string("PRNG"))]),
    (
        "java/security/Permission",
        &[
            ("<init>", "", nothing),
            ("getName", "", |vm, _| vm.string("")),
            ("getActions", "", |vm, _| vm.string("")),
            ("implies", "", no),
            ("equals", "", |vm, a| same(vm, a.this(), a.at(1)).map(Value::of)),
        ],
    ),
    ("java/security/KeyStore", &[("getInstance", "", |_, _| raise(Exc::NoSuchAlgorithm, "key store"))]),
    ("java/security/Signature", &[("getInstance", "", |_, _| raise(Exc::NoSuchAlgorithm, "signature"))]),
    ("java/security/Security", &[("getProperty", "", null), ("getProviders", "", null), ("addProvider", "", security_policy)]),
];

#[cfg(test)]
mod tests {
    use super::{PROPERTIES, md5, sha1};

    fn hex(data: &[u8]) -> String {
        data.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn digests_match_their_published_values() {
        assert_eq!(hex(&md5(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(hex(&md5(b"")), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(hex(&sha1(b"abc")), "a9993e364706816aba3e25717850c26c9cd0d89d");
    }

    #[test]
    fn properties_are_in_order() {
        assert!(PROPERTIES.is_sorted_by_key(|(name, _)| name));
    }
}
