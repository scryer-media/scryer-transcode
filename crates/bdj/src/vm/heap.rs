//! The Java heap: a table of objects collected by mark and sweep.
//!
//! The table grows with the objects alive and is bounded by
//! `Limits::heap_objects`; the bytes behind the objects are estimated and
//! bounded by `Limits::heap_bytes`, together with what the machine holds
//! outside the objects ([`Held`]). Slots are reused after a collection; the
//! table itself does not shrink during a run.

use super::class::ClassId;
use super::thread::ThreadId;
use super::value::{Map, Ref, Value};
use crate::draw::{Component, Pen, Picture};
use crate::jar::Jar;
use crate::limits::{LimitKind, Limits};
use crate::player::media::{ControlRole, PlayerId};
use std::collections::BTreeMap;
use std::rc::Rc;

#[derive(Clone, Debug)]
pub(crate) struct Object {
    pub class: ClassId,
    pub fields: Box<[Value]>,
    pub payload: Payload,
}

/// Which part of a map a view shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ViewPart {
    Keys,
    Values,
    Entries,
}

/// What a platform object holds besides its fields.
#[derive(Clone, Debug, Default)]
pub(crate) enum Payload {
    #[default]
    None,
    /// `byte[]` and `boolean[]`.
    Bytes(Vec<i8>),
    Chars(Vec<u16>),
    Shorts(Vec<i16>),
    Ints(Vec<i32>),
    Longs(Vec<i64>),
    Floats(Vec<f32>),
    Doubles(Vec<f64>),
    Refs(Vec<Ref>),
    Text(Rc<[u16]>),
    Buffer(Vec<u16>),
    Boxed(Value),
    Class(ClassId),
    List(Vec<Ref>),
    Table(Box<Table>),
    View {
        map: Ref,
        part: ViewPart,
    },
    Cursor(Box<Cursor>),
    Entry {
        map: Ref,
        key: Ref,
        value: Ref,
    },
    Throwable {
        message: Ref,
        cause: Ref,
    },
    Thread {
        target: Ref,
        name: Ref,
        id: Option<ThreadId>,
    },
    Timer(ThreadId),
    Path(Rc<str>),
    Input {
        data: Rc<[u8]>,
        at: usize,
        mark: usize,
    },
    Output {
        data: Vec<u8>,
        path: Option<Rc<str>>,
    },
    RandomFile(Box<RandomFile>),
    /// A stream, reader or writer around another one.
    Wrapped(Ref),
    Characters {
        data: Rc<[u16]>,
        at: usize,
        mark: usize,
    },
    Archive(Rc<Jar>),
    Component(Box<Component>),
    Picture(Box<Picture>),
    Pen(Box<Pen>),
    Player(PlayerId),
    Control {
        player: PlayerId,
        role: ControlRole,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct RandomFile {
    pub path: Rc<str>,
    pub data: Vec<u8>,
    pub at: usize,
    pub writable: bool,
}

/// An iterator. It walks its list or map in place, so removal through it and
/// changes under it behave as in Java, without the concurrent-change check.
#[derive(Clone, Debug)]
pub(crate) struct Cursor {
    pub source: CursorSource,
    pub at: usize,
    /// The position last handed out, for `remove` and `set`.
    pub last: Option<usize>,
}

#[derive(Clone, Debug)]
pub(crate) enum CursorSource {
    List(Ref),
    Map(Ref, ViewPart),
    Fixed(Vec<Ref>),
}

/// The rows of a map or set. A hash table keeps insertion order with holes
/// left by removals; a sorted table keeps its rows in order without holes.
#[derive(Clone, Debug, Default)]
pub(crate) struct Table {
    pub rows: Vec<Option<(Ref, Ref)>>,
    pub index: Map<i32, Vec<u32>>,
    pub live: usize,
    pub sorted: bool,
    pub comparator: Ref,
}

impl Payload {
    /// The length of a Java array, `None` for anything else.
    pub fn array_length(&self) -> Option<usize> {
        Some(match self {
            Payload::Bytes(v) => v.len(),
            Payload::Chars(v) => v.len(),
            Payload::Shorts(v) => v.len(),
            Payload::Ints(v) => v.len(),
            Payload::Longs(v) => v.len(),
            Payload::Floats(v) => v.len(),
            Payload::Doubles(v) => v.len(),
            Payload::Refs(v) => v.len(),
            _ => return None,
        })
    }

    /// Memory it holds, room kept for more included.
    pub fn bytes(&self) -> u64 {
        let size = match self {
            Payload::Bytes(v) => v.len(),
            Payload::Chars(v) => v.len() * 2,
            Payload::Buffer(v) => v.capacity() * 2,
            Payload::Shorts(v) => v.len() * 2,
            Payload::Ints(v) => v.len() * 4,
            Payload::Longs(v) => v.len() * 8,
            Payload::Floats(v) => v.len() * 4,
            Payload::Doubles(v) => v.len() * 8,
            Payload::Refs(v) => v.len() * 4,
            Payload::List(v) => v.capacity() * 4,
            Payload::Text(v) => v.len() * 2,
            Payload::Table(table) => 64 + table.rows.capacity() * 16 + table.index.capacity() * 72,
            Payload::Cursor(cursor) => 48 + if let CursorSource::Fixed(v) = &cursor.source { v.capacity() * 4 } else { 0 },
            Payload::Input { data, .. } => data.len(),
            Payload::Characters { data, .. } => data.len() * 2,
            Payload::Output { data, path } => data.capacity() + path.as_ref().map_or(0, |path| path.len()),
            Payload::RandomFile(file) => 48 + file.path.len() + file.data.capacity(),
            Payload::Component(component) => 216 + component.children.capacity() * 4 + component.listeners.capacity() * 8,
            Payload::Picture(picture) => 80 + picture.name.as_ref().map_or(0, |name| name.len()) + picture.items.bytes(),
            Payload::Pen(_) => 88,
            Payload::Path(path) => path.len(),
            Payload::None
            | Payload::Boxed(_)
            | Payload::Class(_)
            | Payload::View { .. }
            | Payload::Entry { .. }
            | Payload::Throwable { .. }
            | Payload::Thread { .. }
            | Payload::Timer(_)
            | Payload::Wrapped(_)
            | Payload::Archive(_)
            | Payload::Player(_)
            | Payload::Control { .. } => 0,
        };
        size as u64
    }

    fn trace(&self, visit: &mut Vec<Ref>) {
        match self {
            Payload::Refs(v) | Payload::List(v) => visit.extend(v),
            Payload::Boxed(Value::Ref(r)) | Payload::Wrapped(r) => visit.push(*r),
            Payload::Table(table) => {
                visit.push(table.comparator);
                for (key, value) in table.rows.iter().flatten() {
                    visit.push(*key);
                    visit.push(*value);
                }
            }
            Payload::View { map, .. } => visit.push(*map),
            Payload::Cursor(cursor) => match &cursor.source {
                CursorSource::List(r) | CursorSource::Map(r, _) => visit.push(*r),
                CursorSource::Fixed(v) => visit.extend(v),
            },
            Payload::Entry { map, key, value } => visit.extend([*map, *key, *value]),
            Payload::Throwable { message, cause } => visit.extend([*message, *cause]),
            Payload::Thread { target, name, .. } => visit.extend([*target, *name]),
            Payload::Component(component) => component.trace(visit),
            Payload::Pen(pen) => visit.extend([pen.target, pen.color, pen.font, pen.composite, pen.background]),
            Payload::None
            | Payload::Bytes(_)
            | Payload::Chars(_)
            | Payload::Shorts(_)
            | Payload::Ints(_)
            | Payload::Longs(_)
            | Payload::Floats(_)
            | Payload::Doubles(_)
            | Payload::Text(_)
            | Payload::Buffer(_)
            | Payload::Boxed(_)
            | Payload::Class(_)
            | Payload::Timer(_)
            | Payload::Path(_)
            | Payload::Input { .. }
            | Payload::Output { .. }
            | Payload::RandomFile(_)
            | Payload::Characters { .. }
            | Payload::Archive(_)
            | Payload::Picture(_)
            | Payload::Player(_)
            | Payload::Control { .. } => {}
        }
    }
}

impl Object {
    fn bytes(&self) -> u64 {
        64 + self.fields.len() as u64 * 16 + self.payload.bytes()
    }
}

/// A collection starts when this many bytes were added since the last one,
/// or as many as were live then, whichever is more.
const COLLECT_FROM: u64 = 48 << 20;

/// Memory a machine holds outside its objects: thread stacks, queued calls,
/// classes and names, files, and what the player keeps.
#[derive(Clone, Debug, Default)]
pub(crate) struct Held {
    /// What each copy of the machine has for itself.
    pub own: u64,
    /// What its copies share.
    pub shared: u64,
    /// The JARs open anywhere, each once. Copies share them too.
    pub jars: Jars,
}

/// The size of each JAR, by where it is.
pub(crate) type Jars = BTreeMap<*const Jar, u64>;

#[derive(Clone, Debug, Default)]
pub(crate) struct Heap {
    slots: Vec<Option<Object>>,
    free: Vec<u32>,
    live: u64,
    /// The objects and what is held outside them.
    bytes: u64,
    /// The part of `bytes` that copies of the machine share.
    shared: u64,
    /// The byte count that asks for a collection.
    trigger: u64,
    /// The object count that does.
    object_trigger: u64,
    pub collections: u64,
    pub peak_bytes: u64,
}

impl Heap {
    pub fn new(limits: &Limits) -> Self {
        // Slot 0 is `null`.
        Heap { slots: vec![None], trigger: COLLECT_FROM.min(limits.heap_bytes / 2), object_trigger: limits.heap_objects / 2, ..Heap::default() }
    }

    pub fn get(&self, r: Ref) -> Option<&Object> {
        self.slots.get(r.0 as usize)?.as_ref()
    }

    pub fn get_mut(&mut self, r: Ref) -> Option<&mut Object> {
        self.slots.get_mut(r.0 as usize)?.as_mut()
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// What one more copy of the machine takes.
    pub fn copied_bytes(&self) -> u64 {
        self.bytes.saturating_sub(self.shared)
    }

    pub fn wants_collection(&self) -> bool {
        self.bytes > self.trigger || self.live > self.object_trigger
    }

    pub fn insert(&mut self, object: Object, limits: &Limits) -> Result<Ref, LimitKind> {
        self.grow(object.bytes(), limits)?;
        if self.live >= limits.heap_objects {
            return Err(LimitKind::HeapObjects);
        }
        self.live += 1;
        if let Some(index) = self.free.pop()
            && let Some(slot) = self.slots.get_mut(index as usize)
        {
            *slot = Some(object);
            return Ok(Ref(index));
        }
        let index = u32::try_from(self.slots.len()).map_err(|_| LimitKind::HeapObjects)?;
        self.slots.push(Some(object));
        Ok(Ref(index))
    }

    /// Counts bytes added to an object that already exists, or held outside
    /// the objects. The next collection counts them again.
    pub fn grow(&mut self, bytes: u64, limits: &Limits) -> Result<(), LimitKind> {
        self.bytes = self.bytes.saturating_add(bytes);
        self.peak_bytes = self.peak_bytes.max(self.bytes);
        if self.bytes > limits.heap_bytes { Err(LimitKind::HeapBytes) } else { Ok(()) }
    }

    /// Counts bytes held outside the objects that copies of the machine share.
    pub fn grow_shared(&mut self, bytes: u64, limits: &Limits) -> Result<(), LimitKind> {
        self.shared = self.shared.saturating_add(bytes);
        self.grow(bytes, limits)
    }

    /// Drops every object the roots do not reach, and counts anew what is
    /// left and what is held outside the objects.
    pub fn collect(&mut self, mut pending: Vec<Ref>, mut held: Held, limits: &Limits) {
        let mut marked = vec![false; self.slots.len()];
        while let Some(r) = pending.pop() {
            let index = r.0 as usize;
            match (marked.get_mut(index), self.slots.get(index)) {
                (Some(mark), Some(Some(object))) if !*mark => {
                    *mark = true;
                    pending.extend(object.fields.iter().filter_map(|value| if let Value::Ref(r) = value { Some(*r) } else { None }));
                    object.payload.trace(&mut pending);
                }
                _ => {}
            }
        }
        self.free.clear();
        self.live = 0;
        self.bytes = 0;
        for (index, (slot, mark)) in self.slots.iter_mut().zip(&marked).enumerate().skip(1) {
            match slot {
                Some(object) if *mark => {
                    self.live += 1;
                    self.bytes = self.bytes.saturating_add(object.bytes());
                    if let Payload::Archive(jar) = &object.payload {
                        held.jars.insert(Rc::as_ptr(jar), jar.bytes() as u64);
                    }
                }
                _ => {
                    *slot = None;
                    self.free.push(index as u32);
                }
            }
        }
        self.shared = held.jars.values().fold(held.shared, |sum, bytes| sum.saturating_add(*bytes));
        self.bytes = self.bytes.saturating_add(held.own).saturating_add(self.shared);
        // Closer to a limit collections come more often, so that garbage is
        // never what reaches it.
        self.trigger = self.bytes.saturating_mul(2).max(COLLECT_FROM).min(self.bytes.saturating_add(limits.heap_bytes.saturating_sub(self.bytes) / 2));
        self.object_trigger = self.live + limits.heap_objects.saturating_sub(self.live) / 2;
        self.collections += 1;
    }
}
