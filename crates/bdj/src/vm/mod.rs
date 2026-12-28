//! The interpreter's state: heap, classes, threads and clock.
//!
//! The whole state is ordinary owned data, so a machine can be copied and
//! both copies continue on their own. Parsed classes, decoded code, disc
//! files and strings are shared between copies.

pub(crate) mod class;
pub(crate) mod flow;
pub(crate) mod heap;
mod interp;
pub(crate) mod names;
mod schedule;
pub(crate) mod thread;
pub(crate) mod value;

use crate::disc::DiscTree;
use crate::error::BdjError;
use crate::files::Files;
use crate::jar::{Jar, JarFault};
use crate::limits::{LimitKind, Limits};
use crate::player::Player;
use crate::record::Recorder;
use class::{Class, ClassId, InitState, Loader, LoaderId, Origin, Target};
use flow::{Exc, Flow, Invocation, Outcome, Then, raise};
use heap::{Heap, Held, Object, Payload};
use names::{Name, Names};
use std::collections::BTreeMap;
use std::rc::Rc;
use thread::{Thread, ThreadId};
use value::{Map, Ref, Value};

/// Calls from platform code into disc code nest on the host's own stack, so
/// their depth is bounded apart from Java's.
const MAX_NESTED_CALLS: u32 = 24;

/// How deep platform code goes into itself on the host's stack: calls that
/// call the platform again, lists in lists, streams around streams. It also
/// bounds how often one call hands over to the next. Disc code nests a
/// handful of these; a container in a container takes two, so this is past
/// the depth at which the layouts stop measuring. A level takes a few KiB of
/// a stack of 2 MiB.
pub(crate) const MAX_NATIVE_DEPTH: u32 = 160;

/// Virtual nanoseconds one instruction takes.
pub(crate) const INSTRUCTION_NS: u64 = 5;

/// `System.currentTimeMillis` at the start of every run.
pub(crate) const EPOCH_MS: i64 = 1_700_000_000_000;

pub(crate) const MS: u64 = 1_000_000;

/// A monitor that is held.
#[derive(Clone, Copy, Debug)]
struct Monitor {
    owner: ThreadId,
    count: u32,
}

#[derive(Clone)]
pub(crate) struct Vm {
    pub limits: Rc<Limits>,
    pub disc: Rc<dyn DiscTree>,
    pub names: Names,
    pub heap: Heap,
    classes: Vec<Class>,
    no_class: Class,
    class_index: Map<(LoaderId, Name), ClassId>,
    linking: Vec<Rc<str>>,
    pub loaders: Vec<Loader>,
    targets: Map<(ClassId, Name, Name), Target>,
    /// Interned strings. They stay for the whole run, like the constants
    /// that made them.
    strings: BTreeMap<Rc<[u16]>, Ref>,
    singles: BTreeMap<&'static str, Ref>,
    /// Every thread but the one running.
    pub threads: BTreeMap<ThreadId, Thread>,
    pub current: Thread,
    next_thread: u32,
    next_wait: u64,
    monitors: Map<Ref, Monitor>,
    pub now: u64,
    pub instructions: u64,
    nested: u32,
    /// How deep platform code is in itself, `nested` calls included.
    depth: u32,
    /// How many containers in containers are being asked for their size.
    pub measuring: u32,
    /// The operand stack bounds of the frame being run.
    low: usize,
    high: usize,
    pub disc_bytes: u64,
    pub files: Files,
    pub player: Player,
    pub record: Recorder,
    pub random: u64,
}

impl Vm {
    pub fn new(disc: Rc<dyn DiscTree>, limits: Limits, player: Player, record: Recorder) -> Self {
        let mut names = Names::default();
        let nameless = names.intern("");
        let no_class = Class {
            name: nameless,
            text: "".into(),
            loader: LoaderId(0),
            superclass: None,
            interfaces: Vec::new(),
            ancestry: Rc::default(),
            origin: Origin::Unknown,
            is_interface: false,
            is_abstract: true,
            init: InitState::Ready,
            statics: Vec::new(),
            fields: Rc::default(),
            pool: Rc::default(),
            codes: Rc::default(),
            mirror: Ref::NULL,
            shared: 0,
        };
        let heap = Heap::new(&limits);
        Vm {
            limits: Rc::new(limits),
            disc,
            names,
            heap,
            // The first slot is never handed out.
            classes: vec![no_class.clone()],
            no_class,
            class_index: Map::default(),
            linking: Vec::new(),
            loaders: vec![Loader::default()],
            targets: Map::default(),
            strings: BTreeMap::new(),
            singles: BTreeMap::new(),
            threads: BTreeMap::new(),
            current: Thread::default(),
            next_thread: 1,
            next_wait: 0,
            monitors: Map::default(),
            now: 0,
            instructions: 0,
            nested: 0,
            depth: 0,
            measuring: 0,
            low: 0,
            high: 0,
            disc_bytes: 0,
            files: Files::default(),
            player,
            record,
            random: 0x9e37_79b9_7f4a_7c15,
        }
    }

    /// Counts work done outside bytecode as instructions.
    pub fn charge(&mut self, work: usize) {
        self.instructions = self.instructions.saturating_add(work as u64);
    }

    /// Counts work of a platform loop whose length disc code chooses, and
    /// ends it when the instructions are used up.
    pub fn work(&mut self, work: usize) -> Outcome<()> {
        self.charge(work);
        if self.instructions > self.limits.instructions { Err(LimitKind::Instructions.into()) } else { Ok(()) }
    }

    /// Runs one more level of platform code that may reach itself again.
    pub fn deeper<T>(&mut self, level: impl FnOnce(&mut Vm) -> Outcome<T>) -> Outcome<T> {
        if self.depth >= MAX_NATIVE_DEPTH {
            return Err(LimitKind::CallDepth.into());
        }
        self.depth += 1;
        let result = level(self);
        self.depth -= 1;
        result
    }

    pub fn time_ms(&self) -> i64 {
        EPOCH_MS + (self.now / MS) as i64
    }

    pub fn linked_classes(&self) -> usize {
        self.classes.len()
    }

    // ----- objects -----

    pub fn object(&self, r: Ref) -> Outcome<&Object> {
        self.heap.get(r).ok_or_else(|| Flow::Raise(Exc::NullPointer, String::new()))
    }

    pub fn object_mut(&mut self, r: Ref) -> Outcome<&mut Object> {
        self.heap.get_mut(r).ok_or_else(|| Flow::Raise(Exc::NullPointer, String::new()))
    }

    pub fn payload(&self, r: Ref) -> Outcome<&Payload> {
        self.object(r).map(|object| &object.payload)
    }

    pub fn payload_mut(&mut self, r: Ref) -> Outcome<&mut Payload> {
        self.object_mut(r).map(|object| &mut object.payload)
    }

    pub fn grow(&mut self, bytes: usize) -> Outcome<()> {
        Ok(self.heap.grow(bytes as u64, &self.limits)?)
    }

    /// Whether an object is of the platform class itself and not of one
    /// below it.
    pub fn is_exactly(&self, r: Ref, class: &str) -> bool {
        self.heap.get(r).is_some_and(|object| &*self.class(object.class).text == class)
    }

    pub fn is_instance(&self, r: Ref, class: &str) -> bool {
        match (self.heap.get(r), self.names.find(class)) {
            (Some(object), Some(name)) => self.is_subclass(object.class, name),
            _ => false,
        }
    }

    pub fn class_text(&self, r: Ref) -> Rc<str> {
        self.heap.get(r).map(|object| self.class(object.class).text.clone()).unwrap_or_else(|| "null".into())
    }

    /// Where a platform class keeps a field. A disc class that extends it
    /// may have a field of the same name, so only the platform part counts.
    fn slot(&self, r: Ref, field: &str) -> Option<usize> {
        let object = self.heap.get(r)?;
        let name = self.names.find(field)?;
        self.class(self.platform_ancestor(object.class)).fields.iter().rposition(|(other, _)| *other == name)
    }

    /// A platform field by name; `Nothing` when the object has none.
    pub fn field(&self, r: Ref, field: &str) -> Value {
        self.slot(r, field).and_then(|slot| self.heap.get(r)?.fields.get(slot).copied()).unwrap_or_default()
    }

    pub fn field_int(&self, r: Ref, field: &str) -> i32 {
        if let Value::Int(value) = self.field(r, field) { value } else { 0 }
    }

    pub fn field_long(&self, r: Ref, field: &str) -> i64 {
        if let Value::Long(value) = self.field(r, field) { value } else { 0 }
    }

    pub fn field_float(&self, r: Ref, field: &str) -> f32 {
        if let Value::Float(value) = self.field(r, field) { value } else { 0.0 }
    }

    pub fn field_ref(&self, r: Ref, field: &str) -> Ref {
        if let Value::Ref(value) = self.field(r, field) { value } else { Ref::NULL }
    }

    pub fn set_field(&mut self, r: Ref, field: &str, value: Value) {
        if let Some(slot) = self.slot(r, field)
            && let Some(place) = self.heap.get_mut(r).and_then(|object| object.fields.get_mut(slot))
        {
            *place = value;
        }
    }

    /// A new object of a platform class with some fields set.
    pub fn make(&mut self, class: &str, fields: &[(&str, Value)]) -> Outcome<Ref> {
        let class = self.load(LoaderId(0), class)?;
        let r = self.instantiate(class)?;
        for (field, value) in fields {
            self.set_field(r, field, *value);
        }
        Ok(r)
    }

    pub fn make_with(&mut self, class: &str, payload: Payload) -> Outcome<Ref> {
        let class = self.load(LoaderId(0), class)?;
        self.allocate(class, payload)
    }

    /// The one object of a platform class that has only one.
    pub fn single(&mut self, class: &'static str) -> Outcome<Value> {
        if let Some(r) = self.singles.get(class) {
            return Ok(Value::Ref(*r));
        }
        let r = self.make(class, &[])?;
        self.singles.insert(class, r);
        Ok(Value::Ref(r))
    }

    // ----- strings -----

    pub fn string_of(&mut self, units: impl Into<Rc<[u16]>>) -> Outcome<Ref> {
        let units = units.into();
        if units.len() > self.limits.string_units {
            return Err(LimitKind::StringUnits.into());
        }
        self.charge(units.len() / 16);
        self.make_with("java/lang/String", Payload::Text(units))
    }

    pub fn string(&mut self, text: &str) -> Outcome<Value> {
        let units: Vec<u16> = text.encode_utf16().collect();
        self.string_of(units).map(Value::Ref)
    }

    pub fn intern_units(&mut self, units: Rc<[u16]>) -> Outcome<Ref> {
        if let Some(r) = self.strings.get(&units) {
            return Ok(*r);
        }
        let r = self.string_of(units.clone())?;
        self.grow(size_of::<(Rc<[u16]>, Ref)>())?;
        self.strings.insert(units, r);
        Ok(r)
    }

    pub fn units(&self, r: Ref) -> Outcome<Rc<[u16]>> {
        match self.payload(r)? {
            Payload::Text(units) => Ok(units.clone()),
            Payload::Buffer(units) => Ok(units.as_slice().into()),
            _ => raise(Exc::ClassCast, "not a string"),
        }
    }

    pub fn text(&self, r: Ref) -> Outcome<String> {
        self.units(r).map(|units| String::from_utf16_lossy(&units))
    }

    /// The text of a string that may be null or something else.
    pub fn text_or_empty(&self, r: Ref) -> String {
        self.text(r).unwrap_or_default()
    }

    pub fn throwable(&mut self, exception: Exc, message: &str) -> Outcome<Ref> {
        let r = self.make(exception.class(), &[])?;
        if !message.is_empty() {
            let text = self.string(message)?;
            if let (Payload::Throwable { message, .. }, Value::Ref(text)) = (self.payload_mut(r)?, text) {
                *message = text;
            }
        }
        Ok(r)
    }

    // ----- disc files -----

    /// Counts bytes read from the disc, before they are read.
    pub fn take_disc_bytes(&mut self, bytes: u64) -> Result<(), BdjError> {
        self.disc_bytes = self.disc_bytes.saturating_add(bytes);
        if self.disc_bytes > self.limits.disc_bytes {
            return Err(BdjError::Limit { which: LimitKind::DiscBytes });
        }
        Ok(())
    }

    /// One entry of a JAR, `None` when the JAR has no such entry.
    pub fn unpack(&mut self, jar: &Rc<Jar>, jar_name: &str, entry: &str) -> Outcome<Option<Vec<u8>>> {
        let Some(size) = jar.size(entry) else { return Ok(None) };
        self.take_disc_bytes(size.min(self.limits.jar_entry_bytes))?;
        match jar.read(entry, &self.limits) {
            None => Ok(None),
            Some(Ok(data)) => {
                self.charge(data.len() / 64);
                Ok(Some(data))
            }
            Some(Err(fault)) => Err(jar_error(jar_name, fault).into()),
        }
    }

    // ----- calls into disc code -----

    /// Runs a method of an object from inside a platform call and waits for
    /// its result. The thread cannot give up the processor meanwhile.
    pub fn call(&mut self, receiver: Ref, name: &str, descriptor: &str, arguments: &[Value]) -> Outcome {
        let class = self.object(receiver)?.class;
        let (name, descriptor) = (self.names.intern(name), self.names.intern(descriptor));
        let mut target = self.find_method(class, name, descriptor)?;
        let mut all = Vec::with_capacity(arguments.len() + 1);
        all.push(Value::Ref(receiver));
        all.extend_from_slice(arguments);
        let mut given = None;
        for _ in 0..MAX_NATIVE_DEPTH {
            match self.run_target(target, &all) {
                // A platform method that hands over to another one.
                Err(Flow::Invoke(invocation)) => {
                    let Invocation { target: next, arguments, then } = *invocation;
                    if let Then::Give(value) = then {
                        given = given.or(Some(value));
                    }
                    (target, all) = (next, arguments);
                }
                result => return result.map(|value| given.unwrap_or(value)),
            }
        }
        Err(LimitKind::CallDepth.into())
    }

    /// Calls a method without a result on each object in turn, from a
    /// platform call that does nothing else. The last one runs in place of
    /// that call and may wait; those before it cannot.
    pub fn call_each(&mut self, receivers: &[Ref], name: &str, descriptor: &str, argument: Value) -> Outcome {
        let Some((last, before)) = receivers.split_last() else { return Ok(Value::Nothing) };
        // The whole call runs again when a synchronized method must wait for
        // its monitor, so that is found out before the first one runs.
        for receiver in receivers {
            self.await_monitor(*receiver, name, descriptor)?;
        }
        for receiver in before {
            self.call(*receiver, name, descriptor, &[argument])?;
        }
        Err(self.tail_call(*last, name, descriptor, &[argument], Then::Push))
    }

    pub fn run_target(&mut self, target: Target, arguments: &[Value]) -> Outcome {
        match target {
            Target::Java { class, method } => {
                if self.nested >= MAX_NESTED_CALLS {
                    return Err(LimitKind::CallDepth.into());
                }
                let bounds = (self.low, self.high);
                let floor = self.current.frames.len();
                self.push_frame(class, method, arguments, Then::Push)?;
                self.nested += 1;
                let result = self.deeper(|vm| vm.run_nested(floor));
                self.nested -= 1;
                (self.low, self.high) = bounds;
                result
            }
            Target::Native(native) => self.deeper(|vm| native(vm, arguments)),
            Target::Missing { class, name, descriptor } => self.missing_member(class, name, descriptor),
            Target::Nothing => Ok(Value::Nothing),
        }
    }

    pub(crate) fn missing_member(&mut self, class: ClassId, name: Name, descriptor: Name) -> Outcome {
        let member = format!("{}{}", self.names.text(name), self.names.text(descriptor));
        let class = self.class(class).text.clone();
        self.record.missing(&class, &member);
        Ok(self.signature(descriptor)?.result.map(class::default_value).unwrap_or_default())
    }

    /// The Java `toString` of a value, `null` included.
    pub fn display(&mut self, r: Ref) -> Outcome<Rc<[u16]>> {
        if r.is_null() {
            return Ok("null".encode_utf16().collect::<Vec<_>>().into());
        }
        if let Payload::Text(units) = self.payload(r)? {
            return Ok(units.clone());
        }
        match self.call(r, "toString", "()Ljava/lang/String;", &[])? {
            Value::Ref(text) if !text.is_null() => self.units(text),
            _ => Ok("null".encode_utf16().collect::<Vec<_>>().into()),
        }
    }

    // ----- collection -----

    /// What the machine holds outside its objects.
    fn held(&self) -> Held {
        let mut held = self.classes_held();
        let tables = self.strings.len() * size_of::<(Rc<[u16]>, Ref)>() + self.monitors.capacity() * size_of::<(Ref, Monitor)>();
        held.own = self.threads.values().fold(held.own + tables as u64, |sum, thread| sum.saturating_add(thread.bytes()));
        held.own = held.own.saturating_add(self.current.bytes()).saturating_add(self.record.bytes());
        self.files.count(&mut held);
        self.player.count(&mut held);
        held
    }

    fn collect(&mut self) {
        let mut roots: Vec<Ref> = Vec::new();
        roots.extend(self.strings.values());
        roots.extend(self.singles.values());
        for class in &self.classes {
            roots.push(class.mirror);
            roots.extend(class.statics.iter().filter_map(|(_, value)| if let Value::Ref(r) = value { Some(*r) } else { None }));
        }
        self.current.trace(&mut roots);
        for thread in self.threads.values() {
            thread.trace(&mut roots);
        }
        self.player.trace(&mut roots);
        self.charge(self.heap.bytes() as usize / 256);
        let held = self.held();
        self.heap.collect(roots, held, &self.limits);
    }
}

pub(crate) fn jar_error(name: &str, fault: JarFault) -> BdjError {
    match fault {
        JarFault::File(fault) => BdjError::MalformedFile { file: crate::error::DiscFileKind::Jar, path: name.to_string(), fault },
        JarFault::Limit(which) => BdjError::Limit { which },
    }
}
