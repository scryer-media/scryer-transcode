//! The platform classes disc code sees.
//!
//! `classes.txt` gives the shape of every class: its parent, interfaces and
//! fields. The other files hold the bodies of its members. A member without
//! a body does nothing, returns zero or null and is counted in the record.

mod awt;
mod draw;
mod events;
mod havi;
mod io;
mod lang;
mod layout;
mod math;
mod net;
mod playback;
mod service;
mod system;
mod text;
mod util;

use crate::draw::Component;
use crate::vm::Vm;
use crate::vm::flow::Outcome;
use crate::vm::heap::{Payload, Table};
use crate::vm::value::{NULL, Ref, Value};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::LazyLock;

/// The body of a platform method: the receiver, if any, comes first.
pub(crate) type NativeFn = fn(&mut Vm, &[Value]) -> Outcome;

/// Methods by class: a name, how the descriptor starts, and the body. The
/// first that fits is taken; an empty start fits every overload.
pub(crate) type Natives = &'static [(&'static str, &'static [(&'static str, &'static str, NativeFn)])];

/// Static fields by class, with what makes the value on first use.
pub(crate) type Statics = &'static [(&'static str, &'static [(&'static str, NativeFn)])];

pub(crate) const DISC_ID: &str = "00000000000000000000000000000000";

/// Classes of the player itself. A disc cannot define a class there.
const OWN: &str = "org/bluray/player/";

const PACKAGES: [&str; 10] =
    ["java/", "javax/", "org/bluray/", "org/blurayx/", "org/davic/", "org/dvb/", "org/havi/", "com/aacsla/bluray/", "com/macrovision/bdplus/", OWN];

pub(crate) fn is_platform_name(name: &str) -> bool {
    PACKAGES.iter().any(|package| name.starts_with(package))
}

/// The form of a platform class.
pub(crate) struct Shape {
    /// Empty for `Object` only.
    pub parent: &'static str,
    pub interfaces: Vec<&'static str>,
    pub fields: Vec<(&'static str, &'static str)>,
    pub statics: Vec<(&'static str, NativeFn)>,
    pub interface: bool,
    /// Makes the hidden state of a new object of the class or one below it.
    pub payload: Option<fn() -> Payload>,
    natives: HashMap<&'static str, Vec<(&'static str, NativeFn)>>,
}

impl std::fmt::Debug for Shape {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shape").field("parent", &self.parent).finish_non_exhaustive()
    }
}

impl Shape {
    pub fn native(&self, method: &str, signature: &str) -> Option<NativeFn> {
        self.natives.get(method)?.iter().find(|(start, _)| signature.starts_with(start)).map(|(_, native)| *native)
    }
}

/// The hidden state of the classes that have one.
const PAYLOADS: [(&str, fn() -> Payload); 15] = [
    ("java/lang/Throwable", || Payload::Throwable { message: Ref::NULL, cause: Ref::NULL }),
    ("java/lang/Thread", || Payload::Thread { target: Ref::NULL, name: Ref::NULL, id: None }),
    ("java/lang/String", || Payload::Text(Rc::from([]))),
    ("java/lang/StringBuffer", || Payload::Buffer(Vec::new())),
    ("java/io/StringWriter", || Payload::Buffer(Vec::new())),
    ("java/io/CharArrayWriter", || Payload::Buffer(Vec::new())),
    ("java/io/ByteArrayOutputStream", || Payload::Output { data: Vec::new(), path: None }),
    ("java/util/AbstractList", || Payload::List(Vec::new())),
    ("java/util/AbstractMap", || Payload::Table(Box::default())),
    ("java/util/Hashtable", || Payload::Table(Box::default())),
    ("java/util/HashSet", || Payload::Table(Box::default())),
    ("java/util/TreeMap", || Payload::Table(Box::new(Table { sorted: true, ..Table::default() }))),
    ("java/util/TreeSet", || Payload::Table(Box::new(Table { sorted: true, ..Table::default() }))),
    ("java/util/BitSet", || Payload::Longs(Vec::new())),
    ("java/awt/Component", || Payload::Component(Box::new(Component::new()))),
];

const NATIVES: [Natives; 14] = [
    lang::NATIVES,
    text::NATIVES,
    math::NATIVES,
    system::NATIVES,
    util::NATIVES,
    io::NATIVES,
    net::NATIVES,
    draw::NATIVES,
    awt::NATIVES,
    layout::NATIVES,
    events::NATIVES,
    havi::NATIVES,
    playback::NATIVES,
    service::NATIVES,
];

const STATICS: [Statics; 6] = [lang::STATICS, util::STATICS, io::STATICS, awt::STATICS, havi::STATICS, playback::STATICS];

/// A row is `name < parent : interfaces | field:descriptor ...`; an `@`
/// marks an interface, and a class without a parent extends `Object`.
fn parse(row: &'static str) -> (&'static str, Shape) {
    let (head, fields) = row.split_once(" | ").unwrap_or((row, ""));
    let (head, interfaces) = head.split_once(" : ").unwrap_or((head, ""));
    let (name, parent) = head.split_once(" < ").unwrap_or((head, "java/lang/Object"));
    let interface = name.starts_with('@');
    let name = name.trim_start_matches('@').trim();
    let shape = Shape {
        parent: if name == "java/lang/Object" { "" } else { parent.trim() },
        interfaces: interfaces.split_whitespace().collect(),
        fields: fields.split_whitespace().filter_map(|field| field.split_once(':')).collect(),
        statics: Vec::new(),
        interface,
        payload: PAYLOADS.iter().find(|(class, _)| *class == name).map(|(_, make)| *make),
        natives: HashMap::new(),
    };
    (name, shape)
}

static SHAPES: LazyLock<HashMap<&'static str, Shape>> = LazyLock::new(|| {
    let mut shapes: HashMap<&'static str, Shape> = include_str!("classes.txt").lines().filter(|line| !line.is_empty()).map(parse).collect();
    for (class, members) in NATIVES.iter().flat_map(|natives| natives.iter()) {
        if let Some(shape) = shapes.get_mut(class) {
            for (name, start, native) in *members {
                shape.natives.entry(name).or_default().push((start, *native));
            }
        }
    }
    for (class, members) in STATICS.iter().flat_map(|statics| statics.iter()) {
        if let Some(shape) = shapes.get_mut(class) {
            shape.statics.extend_from_slice(members);
        }
    }
    shapes
});

pub(crate) fn shape(name: &str) -> Option<&'static Shape> {
    SHAPES.get(name)
}

// ----- bodies many members share -----

fn nothing(_: &mut Vm, _: &[Value]) -> Outcome {
    Ok(Value::Nothing)
}

fn null(_: &mut Vm, _: &[Value]) -> Outcome {
    Ok(NULL)
}

fn yes(_: &mut Vm, _: &[Value]) -> Outcome {
    Ok(Value::Int(1))
}

fn no(_: &mut Vm, _: &[Value]) -> Outcome {
    Ok(Value::Int(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_row_names_known_classes() {
        for (name, shape) in SHAPES.iter() {
            assert!(is_platform_name(name), "{name}");
            for other in shape.interfaces.iter().chain(std::iter::once(&shape.parent)).filter(|other| !other.is_empty()) {
                assert!(super::shape(other).is_some(), "{name} names {other}");
            }
            for interface in &shape.interfaces {
                assert!(super::shape(interface).is_some_and(|shape| shape.interface), "{name} implements {interface}");
            }
            assert!(!super::shape(shape.parent).is_some_and(|shape| shape.interface), "{name}");
        }
    }

    #[test]
    fn every_member_belongs_to_a_known_class() {
        for (class, members) in NATIVES.iter().flat_map(|natives| natives.iter()) {
            assert!(shape(class).is_some(), "{class}");
            for (at, (name, start, _)) in members.iter().enumerate() {
                assert!(start.is_empty() || start.starts_with('('), "{class}.{name}{start}");
                let hidden = members.iter().take(at).any(|(other, before, _)| other == name && start.starts_with(before));
                assert!(!hidden, "{class}.{name}{start} is never reached");
            }
        }
        for (class, _) in STATICS.iter().flat_map(|statics| statics.iter()) {
            assert!(shape(class).is_some(), "{class}");
        }
        for (class, _) in PAYLOADS {
            assert!(shape(class).is_some(), "{class}");
        }
    }

    #[test]
    fn every_exception_of_the_machine_is_described() {
        for exception in crate::vm::flow::Exc::ALL {
            assert!(shape(exception.class()).is_some(), "{exception:?}");
        }
    }
}
