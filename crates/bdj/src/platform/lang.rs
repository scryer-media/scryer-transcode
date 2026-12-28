//! `java.lang`: objects, classes, boxed values and throwables.

use super::text::{decimal, integer_text, parse_decimal, parse_integer};
use super::{Natives, Statics, no, nothing, null};
use crate::classfile::Kind;
use crate::limits::LimitKind;
use crate::vm::class::{ClassId, Element, LoaderId, Origin, Target};
use crate::vm::flow::{Exc, Flow, Invocation, Outcome, Then, raise};
use crate::vm::heap::Payload;
use crate::vm::value::{Arguments, NULL, Ref, Value};
use crate::vm::{MS, Vm};
use std::rc::Rc;

// ----- helpers other files use -----

/// Milliseconds of a Java call as virtual nanoseconds; negative is refused.
pub(super) fn milliseconds(value: i64) -> Outcome<u64> {
    match u64::try_from(value) {
        Ok(value) => Ok(value.saturating_mul(MS)),
        Err(_) => raise(Exc::IllegalArgument, "negative time"),
    }
}

/// The values of an array of objects.
pub(super) fn elements(vm: &Vm, array: Ref) -> Outcome<Vec<Ref>> {
    match vm.payload(array)? {
        Payload::Refs(items) => Ok(items.clone()),
        _ => raise(Exc::ClassCast, "not an object array"),
    }
}

/// A new array of objects of a platform class.
pub(super) fn object_array(vm: &mut Vm, element: &str, items: Vec<Ref>) -> Outcome<Ref> {
    let class = vm.load(LoaderId(0), element)?;
    vm.array_size(i32::try_from(items.len()).unwrap_or(i32::MAX), size_of::<Ref>())?;
    let class = vm.array_class(class)?;
    vm.allocate(class, Payload::Refs(items))
}

pub(super) fn strings(vm: &mut Vm, items: &[String]) -> Outcome<Ref> {
    let mut texts = Vec::with_capacity(items.len());
    for item in items {
        if let Value::Ref(r) = vm.string(item)? {
            texts.push(r);
        }
    }
    object_array(vm, "java/lang/String", texts)
}

pub(super) fn byte_array(vm: &mut Vm, data: &[u8]) -> Outcome<Ref> {
    let array = vm.new_array(Kind::Byte, i32::try_from(data.len()).unwrap_or(i32::MAX))?;
    if let Payload::Bytes(bytes) = vm.payload_mut(array)? {
        for (to, from) in bytes.iter_mut().zip(data) {
            *to = *from as i8;
        }
    }
    Ok(array)
}

pub(super) fn int_array(vm: &mut Vm, items: &[i32]) -> Outcome<Ref> {
    let array = vm.new_array(Kind::Int, i32::try_from(items.len()).unwrap_or(i32::MAX))?;
    if let Payload::Ints(place) = vm.payload_mut(array)? {
        place.copy_from_slice(items);
    }
    Ok(array)
}

/// A checked part of an array or string.
pub(super) fn span(length: usize, offset: i32, count: i32, exception: Exc) -> Outcome<std::ops::Range<usize>> {
    match (usize::try_from(offset), usize::try_from(count)) {
        (Ok(offset), Ok(count)) if offset.checked_add(count).is_some_and(|end| end <= length) => Ok(offset..offset + count),
        _ => raise(exception, format!("{offset}, {count}")),
    }
}

/// The bytes of part of a `byte[]`.
pub(super) fn bytes_of(vm: &Vm, array: Ref, offset: i32, count: i32) -> Outcome<Vec<u8>> {
    let Payload::Bytes(data) = vm.payload(array)? else { return raise(Exc::ClassCast, "not a byte array") };
    let span = span(data.len(), offset, count, Exc::ArrayIndex)?;
    Ok(data.get(span).unwrap_or_default().iter().map(|byte| *byte as u8).collect())
}

pub(super) fn all_bytes(vm: &Vm, array: Ref) -> Outcome<Vec<u8>> {
    let length = vm.payload(array)?.array_length().unwrap_or(0);
    bytes_of(vm, array, 0, length as i32)
}

pub(super) fn boxed(vm: &mut Vm, class: &str, value: Value) -> Outcome {
    vm.make_with(class, Payload::Boxed(value)).map(Value::Ref)
}

/// The number or character in a boxed value.
pub(super) fn unboxed(vm: &Vm, r: Ref) -> Outcome {
    match vm.payload(r)? {
        Payload::Boxed(value) => Ok(*value),
        _ => raise(Exc::ClassCast, "not a boxed value"),
    }
}

pub(super) fn units_of(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// Adds to text that platform code puts together, which ends at the longest
/// string there can be.
pub(super) fn append(vm: &mut Vm, text: &mut Vec<u16>, more: &[u16]) -> Outcome<()> {
    if text.len().saturating_add(more.len()) > vm.limits.string_units {
        return Err(LimitKind::StringUnits.into());
    }
    vm.work(1 + more.len() / 16)?;
    text.extend_from_slice(more);
    Ok(())
}

pub(super) fn text_hash(units: &[u16]) -> i32 {
    units.iter().fold(0i32, |hash, unit| hash.wrapping_mul(31).wrapping_add(i32::from(*unit)))
}

/// `hashCode` of anything, `null` included.
pub(super) fn hash_of(vm: &mut Vm, r: Ref) -> Outcome<i32> {
    if r.is_null() {
        return Ok(0);
    }
    match vm.payload(r)? {
        Payload::Text(units) => {
            let units = units.clone();
            vm.charge(units.len() / 8);
            Ok(text_hash(&units))
        }
        Payload::Boxed(value) => Ok(value_code(*value)),
        _ => match vm.call(r, "hashCode", "()I", &[])? {
            Value::Int(hash) => Ok(hash),
            _ => Ok(0),
        },
    }
}

fn value_code(value: Value) -> i32 {
    let fold = |bits: u64| (bits ^ (bits >> 32)) as u32 as i32;
    match value {
        Value::Int(value) => value,
        Value::Long(value) => fold(value as u64),
        Value::Float(value) => value.to_bits() as i32,
        Value::Double(value) => fold(value.to_bits()),
        Value::Ref(_) | Value::Nothing | Value::ReturnTo(_) => 0,
    }
}

/// `equals` of anything, `null` included.
pub(super) fn same(vm: &mut Vm, a: Ref, b: Ref) -> Outcome<bool> {
    if a == b {
        return Ok(true);
    }
    if a.is_null() || b.is_null() {
        return Ok(false);
    }
    match (vm.payload(a)?, vm.payload(b)?) {
        (Payload::Text(x), Payload::Text(y)) => {
            let (equal, length) = (x == y, x.len());
            vm.charge(length / 16);
            Ok(equal)
        }
        (Payload::Boxed(x), Payload::Boxed(y)) => Ok(x == y && vm.object(a)?.class == vm.object(b)?.class),
        _ => Ok(vm.call(a, "equals", "(Ljava/lang/Object;)Z", &[Value::Ref(b)])? == Value::Int(1)),
    }
}

/// The fields a platform class gives an object. What a disc's class below it
/// adds is not part of the value.
fn value_fields(vm: &Vm, r: Ref) -> Outcome<Vec<Value>> {
    let object = vm.object(r)?;
    let count = vm.class(vm.platform_ancestor(object.class)).fields.len();
    Ok(object.fields.iter().take(count).copied().collect())
}

/// `equals` of a platform class that is only its fields.
pub(super) fn value_equals(vm: &mut Vm, a: &[Value]) -> Outcome {
    let (left, right) = (a.this(), a.at(1));
    if right.is_null() || vm.object(left)?.class != vm.object(right)?.class {
        return Ok(Value::Int(0));
    }
    let (left, right) = (value_fields(vm, left)?, value_fields(vm, right)?);
    for (x, y) in left.iter().zip(right.iter()) {
        let equal = match (x, y) {
            (Value::Ref(x), Value::Ref(y)) => same(vm, *x, *y)?,
            _ => x == y,
        };
        if !equal {
            return Ok(Value::Int(0));
        }
    }
    Ok(Value::Int(1))
}

pub(super) fn value_hash(vm: &mut Vm, a: &[Value]) -> Outcome {
    let mut hash = 17i32;
    for value in value_fields(vm, a.this())? {
        let one = if let Value::Ref(r) = value { hash_of(vm, r)? } else { value_code(value) };
        hash = hash.wrapping_mul(31).wrapping_add(one);
    }
    Ok(Value::Int(hash))
}

/// The loader of the disc code that is calling.
pub(super) fn caller_loader(vm: &Vm) -> LoaderId {
    vm.current.frames.last().map(|frame| vm.class(frame.class).loader).unwrap_or_default()
}

fn class_of(vm: &Vm, mirror: Ref) -> Outcome<ClassId> {
    match vm.payload(mirror)? {
        Payload::Class(id) => Ok(*id),
        _ => raise(Exc::ClassCast, "not a class"),
    }
}

pub(super) fn find_class(vm: &mut Vm, loader: LoaderId, name: &str) -> Outcome<ClassId> {
    match vm.lookup(loader, &name.replace('.', "/")) {
        Ok(Some(id)) => Ok(id),
        Ok(None) | Err(Flow::Raise(Exc::NoClassDefinition, _)) => raise(Exc::ClassNotFound, name),
        Err(flow) => Err(flow),
    }
}

/// `new` of a class with its constructor without arguments.
fn construct(vm: &mut Vm, class: ClassId) -> Outcome {
    if vm.class(class).is_abstract || vm.class(class).is_interface {
        let name = vm.class(class).text.to_string();
        return raise(Exc::Instantiation, name);
    }
    vm.initialize(class)?;
    let object = vm.instantiate(class)?;
    let (name, descriptor) = (vm.names.intern("<init>"), vm.names.intern("()V"));
    let target = vm.find_method(class, name, descriptor)?;
    if let Target::Nothing = target {
        return Ok(Value::Ref(object));
    }
    Err(Flow::Invoke(Box::new(Invocation { target, arguments: vec![Value::Ref(object)], then: Then::Give(Value::Ref(object)) })))
}

/// The class path entry and file name a resource has.
pub(super) fn find_resource(vm: &mut Vm, loader: LoaderId, name: &str) -> Option<(Rc<str>, Rc<crate::jar::Jar>, String)> {
    let path = vm.loaders.get(loader.0 as usize)?.path.clone();
    vm.charge(500);
    path.into_iter().find_map(|entry| {
        let file = format!("{}{name}", entry.prefix);
        entry.jar.size(&file).is_some().then_some((entry.name, entry.jar, file))
    })
}

/// A resource name as a path below the class path roots.
fn resource_name(vm: &Vm, class: ClassId, name: &str) -> String {
    if let Some(absolute) = name.strip_prefix('/') {
        return absolute.to_string();
    }
    match vm.class(class).text.rsplit_once('/') {
        Some((package, _)) => format!("{package}/{name}"),
        None => name.to_string(),
    }
}

pub(super) fn resource_stream(vm: &mut Vm, loader: LoaderId, name: &str) -> Outcome {
    if name.ends_with(".class") {
        return Ok(NULL);
    }
    let Some((jar_name, jar, file)) = find_resource(vm, loader, name) else { return Ok(NULL) };
    match vm.unpack(&jar, &jar_name, &file)? {
        Some(data) => super::io::input_stream(vm, data.into()).map(Value::Ref),
        None => Ok(NULL),
    }
}

pub(super) fn resource_url(vm: &mut Vm, loader: LoaderId, name: &str) -> Outcome {
    let Some((jar, _, file)) = find_resource(vm, loader, name) else { return Ok(NULL) };
    let text = vm.string(&format!("jar:file:/disc/BDMV/JAR/{jar}.jar!/{file}"))?;
    vm.make("java/net/URL", &[("text", text)]).map(Value::Ref)
}

fn dotted(name: &str) -> String {
    name.replace('/', ".")
}

pub(super) fn clone_object(vm: &mut Vm, a: &[Value]) -> Outcome {
    let object = vm.object(a.this())?.clone();
    if let Some(length) = object.payload.array_length() {
        vm.charge(length / 8);
    } else if !vm.is_instance(a.this(), "java/lang/Cloneable") {
        let name = dotted(&vm.class_text(a.this()));
        return raise(Exc::CloneNotSupported, name);
    }
    let copy = vm.allocate(object.class, object.payload)?;
    vm.object_mut(copy)?.fields = object.fields;
    Ok(Value::Ref(copy))
}

fn object_text(vm: &mut Vm, a: &[Value]) -> Outcome {
    let name = dotted(&vm.class_text(a.this()));
    let hash = match vm.call(a.this(), "hashCode", "()I", &[])? {
        Value::Int(hash) => hash,
        _ => 0,
    };
    vm.string(&format!("{name}@{hash:x}"))
}

// ----- throwables -----

fn throwable_text(vm: &mut Vm, a: &[Value]) -> Outcome {
    let name = dotted(&vm.class_text(a.this()));
    let message = vm.call(a.this(), "getMessage", "()Ljava/lang/String;", &[])?;
    let Value::Ref(message) = message else { return vm.string(&name) };
    if message.is_null() {
        return vm.string(&name);
    }
    let mut text = units_of(&format!("{name}: "));
    text.extend_from_slice(&vm.units(message)?);
    vm.string_of(text).map(Value::Ref)
}

fn set_throwable(vm: &mut Vm, r: Ref, new_message: Option<Ref>, new_cause: Option<Ref>) -> Outcome {
    if let Payload::Throwable { message, cause } = vm.payload_mut(r)? {
        *message = new_message.unwrap_or(*message);
        *cause = new_cause.unwrap_or(*cause);
    }
    Ok(Value::Nothing)
}

fn cause_text(vm: &mut Vm, cause: Ref) -> Outcome<Ref> {
    if cause.is_null() {
        return Ok(Ref::NULL);
    }
    let text = vm.display(cause)?;
    vm.string_of(text)
}

// ----- numbers -----

fn number(vm: &Vm, r: Ref) -> Outcome<f64> {
    Ok(match unboxed(vm, r)? {
        Value::Int(value) => f64::from(value),
        Value::Long(value) => value as f64,
        Value::Float(value) => f64::from(value),
        Value::Double(value) => value,
        Value::Nothing | Value::Ref(_) | Value::ReturnTo(_) => 0.0,
    })
}

fn whole(vm: &Vm, r: Ref) -> Outcome<i64> {
    Ok(match unboxed(vm, r)? {
        Value::Int(value) => i64::from(value),
        Value::Long(value) => value,
        Value::Float(value) => value as i64,
        Value::Double(value) => value as i64,
        Value::Nothing | Value::Ref(_) | Value::ReturnTo(_) => 0,
    })
}

fn boxed_text(vm: &mut Vm, a: &[Value]) -> Outcome {
    let class = vm.class_text(a.this());
    let value = unboxed(vm, a.this())?;
    let text = match value {
        Value::Int(value) if &*class == "java/lang/Boolean" => (value != 0).to_string(),
        Value::Int(value) if &*class == "java/lang/Character" => return vm.string_of(vec![value as u16]).map(Value::Ref),
        value => value_text(value),
    };
    vm.string(&text)
}

/// A number as Java writes it.
pub(super) fn value_text(value: Value) -> String {
    match value {
        Value::Int(value) => value.to_string(),
        Value::Long(value) => value.to_string(),
        Value::Float(value) => decimal(&format!("{value:e}"), value.is_finite()),
        Value::Double(value) => decimal(&format!("{value:e}"), value.is_finite()),
        Value::Nothing | Value::Ref(_) | Value::ReturnTo(_) => String::new(),
    }
}

fn parse(vm: &Vm, text: Ref, radix: i32, low: i64, high: i64) -> Outcome<i64> {
    let units = if text.is_null() { return raise(Exc::NumberFormat, "null") } else { vm.units(text)? };
    match parse_integer(&units, radix) {
        Some(value) if (low..=high).contains(&value) => Ok(value),
        _ => raise(Exc::NumberFormat, format!("For input string: \"{}\"", String::from_utf16_lossy(&units))),
    }
}

fn parse_int(vm: &Vm, text: Ref, radix: i32) -> Outcome<i32> {
    parse(vm, text, radix, i64::from(i32::MIN), i64::from(i32::MAX)).map(|value| value as i32)
}

fn decode(vm: &Vm, text: Ref) -> Outcome<i32> {
    let text = vm.text(text)?;
    let (sign, digits) = if let Some(rest) = text.strip_prefix('-') { ("-", rest) } else { ("", text.as_str()) };
    let (radix, digits) = if let Some(rest) = digits.strip_prefix("0x").or(digits.strip_prefix("0X")).or(digits.strip_prefix('#')) {
        (16, rest)
    } else if digits.len() > 1 && digits.starts_with('0') {
        (8, digits.get(1..).unwrap_or(""))
    } else {
        (10, digits)
    };
    match parse_integer(&units_of(&format!("{sign}{digits}")), radix).map(i32::try_from) {
        Some(Ok(value)) => Ok(value),
        _ => raise(Exc::NumberFormat, text),
    }
}

fn parse_real(vm: &Vm, text: Ref) -> Outcome<f64> {
    if text.is_null() {
        return raise(Exc::NullPointer, "");
    }
    let text = vm.text(text)?;
    match parse_decimal(&text) {
        Some(value) => Ok(value),
        None => raise(Exc::NumberFormat, text),
    }
}

fn is_true(vm: &Vm, text: Ref) -> bool {
    vm.text_or_empty(text).eq_ignore_ascii_case("true")
}

fn boolean(vm: &mut Vm, flag: bool) -> Outcome {
    let class = vm.load(LoaderId(0), "java/lang/Boolean")?;
    let name = vm.names.intern(if flag { "TRUE" } else { "FALSE" });
    if let Some((_, value)) = vm.class(class).statics.iter().find(|(field, _)| *field == name) {
        return Ok(*value);
    }
    let value = boxed(vm, "java/lang/Boolean", Value::of(flag))?;
    vm.class_mut(class).statics.push((name, value));
    Ok(value)
}

fn set_box(vm: &mut Vm, r: Ref, value: Value) -> Outcome {
    *vm.payload_mut(r)? = Payload::Boxed(value);
    Ok(Value::Nothing)
}

fn compare_boxes(vm: &mut Vm, a: &[Value]) -> Outcome {
    let (x, y) = (number(vm, a.this())?, number(vm, a.at(1))?);
    let order = match (unboxed(vm, a.this())?, unboxed(vm, a.at(1))?) {
        (Value::Long(x), Value::Long(y)) => x.cmp(&y),
        _ => x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal),
    };
    Ok(Value::Int(order as i32))
}

fn unit_char(value: i32) -> char {
    char::from_u32(value as u32 & 0xffff).unwrap_or('\u{fffd}')
}

pub(super) fn is_space(value: i32) -> bool {
    matches!(value, 9..=13 | 28..=32) || (unit_char(value).is_whitespace() && !matches!(value, 0xa0 | 0x2007 | 0x202f | 0x85))
}

/// Case is changed only where one character stays one character.
pub(super) fn upper(unit: u16) -> u16 {
    let mut change = unit_char(i32::from(unit)).to_uppercase();
    match (change.next(), change.next()) {
        (Some(one), None) if unit < 0xd800 || unit > 0xdfff => u16::try_from(u32::from(one)).unwrap_or(unit),
        _ => unit,
    }
}

pub(super) fn lower(unit: u16) -> u16 {
    let mut change = unit_char(i32::from(unit)).to_lowercase();
    match (change.next(), change.next()) {
        (Some(one), None) if unit < 0xd800 || unit > 0xdfff => u16::try_from(u32::from(one)).unwrap_or(unit),
        _ => unit,
    }
}

fn digit(value: i32, radix: i32) -> i32 {
    match u32::try_from(radix) {
        Ok(radix @ 2..=36) => unit_char(value).to_digit(radix).map(|digit| digit as i32).unwrap_or(-1),
        _ => -1,
    }
}

const NUMBER: &[(&str, &str, super::NativeFn)] = &[
    ("intValue", "", |vm, a| {
        let value = unboxed(vm, a.this())?;
        Ok(Value::Int(match value {
            Value::Float(value) => value as i32,
            Value::Double(value) => value as i32,
            _ => whole(vm, a.this())? as i32,
        }))
    }),
    ("longValue", "", |vm, a| whole(vm, a.this()).map(Value::Long)),
    ("floatValue", "", |vm, a| Ok(Value::Float(if let Value::Float(value) = unboxed(vm, a.this())? { value } else { number(vm, a.this())? as f32 }))),
    ("doubleValue", "", |vm, a| number(vm, a.this()).map(Value::Double)),
    ("byteValue", "", |vm, a| Ok(Value::Int(i32::from(whole(vm, a.this())? as i8)))),
    ("shortValue", "", |vm, a| Ok(Value::Int(i32::from(whole(vm, a.this())? as i16)))),
    ("toString", "()", boxed_text),
    ("hashCode", "", |vm, a| Ok(Value::Int(value_code(unboxed(vm, a.this())?)))),
    ("equals", "", |vm, a| {
        let equal = match vm.heap.get(a.at(1)).map(|object| (&object.payload, object.class)) {
            Some((Payload::Boxed(value), class)) => *value == unboxed(vm, a.this())? && class == vm.object(a.this())?.class,
            _ => false,
        };
        Ok(Value::of(equal))
    }),
    ("compareTo", "", compare_boxes),
];

pub(super) const NATIVES: Natives = &[
    (
        "java/lang/Object",
        &[
            ("equals", "", |_, a| Ok(Value::of(a.this() == a.at(1)))),
            ("hashCode", "", |_, a| Ok(Value::Int(a.this().0.wrapping_mul(0x9e37_79b1) as i32 & 0x7fff_ffff))),
            ("toString", "", object_text),
            ("getClass", "", |vm, a| {
                let class = vm.object(a.this())?.class;
                vm.mirror(class).map(Value::Ref)
            }),
            ("clone", "", clone_object),
            ("notify", "", |vm, a| vm.notify(a.this(), false)),
            ("notifyAll", "", |vm, a| vm.notify(a.this(), true)),
            ("wait", "()", |vm, a| vm.wait(a.this(), 0)),
            ("wait", "", |vm, a| {
                let time = milliseconds(a.long(1))?.saturating_add(u64::try_from(a.int(2)).unwrap_or(0));
                vm.wait(a.this(), time)
            }),
            ("finalize", "", nothing),
        ],
    ),
    ("java/lang/Number", NUMBER),
    (
        "java/lang/Integer",
        &[
            ("<init>", "(I)", |vm, a| set_box(vm, a.this(), a.value(1))),
            ("<init>", "(Ljava/lang/String;)", |vm, a| {
                let value = parse_int(vm, a.at(1), 10)?;
                set_box(vm, a.this(), Value::Int(value))
            }),
            ("parseInt", "(Ljava/lang/String;)", |vm, a| parse_int(vm, a.at(0), 10).map(Value::Int)),
            ("parseInt", "(Ljava/lang/String;I)", |vm, a| parse_int(vm, a.at(0), a.int(1)).map(Value::Int)),
            ("valueOf", "(Ljava/lang/String;)", |vm, a| {
                let value = parse_int(vm, a.at(0), 10)?;
                boxed(vm, "java/lang/Integer", Value::Int(value))
            }),
            ("valueOf", "(Ljava/lang/String;I)", |vm, a| {
                let value = parse_int(vm, a.at(0), a.int(1))?;
                boxed(vm, "java/lang/Integer", Value::Int(value))
            }),
            ("valueOf", "(I)", |vm, a| boxed(vm, "java/lang/Integer", a.value(0))),
            ("decode", "", |vm, a| {
                let value = decode(vm, a.at(0))?;
                boxed(vm, "java/lang/Integer", Value::Int(value))
            }),
            ("toString", "(II)", |vm, a| vm.string(&integer_text(i64::from(a.int(0)), a.int(1)))),
            ("toString", "(I)", |vm, a| vm.string(&a.int(0).to_string())),
            ("toHexString", "", |vm, a| vm.string(&format!("{:x}", a.int(0)))),
            ("toBinaryString", "", |vm, a| vm.string(&format!("{:b}", a.int(0)))),
            ("toOctalString", "", |vm, a| vm.string(&format!("{:o}", a.int(0)))),
        ],
    ),
    (
        "java/lang/Long",
        &[
            ("<init>", "(J)", |vm, a| set_box(vm, a.this(), a.value(1))),
            ("<init>", "(Ljava/lang/String;)", |vm, a| {
                let value = parse(vm, a.at(1), 10, i64::MIN, i64::MAX)?;
                set_box(vm, a.this(), Value::Long(value))
            }),
            ("parseLong", "(Ljava/lang/String;)", |vm, a| parse(vm, a.at(0), 10, i64::MIN, i64::MAX).map(Value::Long)),
            ("parseLong", "(Ljava/lang/String;I)", |vm, a| parse(vm, a.at(0), a.int(1), i64::MIN, i64::MAX).map(Value::Long)),
            ("valueOf", "(Ljava/lang/String;)", |vm, a| {
                let value = parse(vm, a.at(0), 10, i64::MIN, i64::MAX)?;
                boxed(vm, "java/lang/Long", Value::Long(value))
            }),
            ("valueOf", "(J)", |vm, a| boxed(vm, "java/lang/Long", a.value(0))),
            ("toString", "(JI)", |vm, a| vm.string(&integer_text(a.long(0), a.int(1)))),
            ("toString", "(J)", |vm, a| vm.string(&a.long(0).to_string())),
            ("toHexString", "", |vm, a| vm.string(&format!("{:x}", a.long(0)))),
            ("toBinaryString", "", |vm, a| vm.string(&format!("{:b}", a.long(0)))),
        ],
    ),
    (
        "java/lang/Short",
        &[
            ("<init>", "(S)", |vm, a| set_box(vm, a.this(), a.value(1))),
            ("parseShort", "(Ljava/lang/String;)", |vm, a| parse(vm, a.at(0), 10, -32768, 32767).map(|value| Value::Int(value as i32))),
            ("parseShort", "", |vm, a| parse(vm, a.at(0), a.int(1), -32768, 32767).map(|value| Value::Int(value as i32))),
        ],
    ),
    (
        "java/lang/Byte",
        &[
            ("<init>", "(B)", |vm, a| set_box(vm, a.this(), a.value(1))),
            ("parseByte", "(Ljava/lang/String;)", |vm, a| parse(vm, a.at(0), 10, -128, 127).map(|value| Value::Int(value as i32))),
            ("parseByte", "", |vm, a| parse(vm, a.at(0), a.int(1), -128, 127).map(|value| Value::Int(value as i32))),
        ],
    ),
    (
        "java/lang/Float",
        &[
            ("<init>", "(F)", |vm, a| set_box(vm, a.this(), a.value(1))),
            ("<init>", "(D)", |vm, a| set_box(vm, a.this(), Value::Float(a.double(1) as f32))),
            ("<init>", "", |vm, a| {
                let value = parse_real(vm, a.at(1))?;
                set_box(vm, a.this(), Value::Float(value as f32))
            }),
            ("parseFloat", "", |vm, a| parse_real(vm, a.at(0)).map(|value| Value::Float(value as f32))),
            ("valueOf", "(Ljava", |vm, a| {
                let value = parse_real(vm, a.at(0))?;
                boxed(vm, "java/lang/Float", Value::Float(value as f32))
            }),
            ("toString", "(F)", |vm, a| vm.string(&value_text(a.value(0)))),
            ("isNaN", "(F)", |_, a| Ok(Value::of(a.float(0).is_nan()))),
            ("floatToIntBits", "", |_, a| Ok(Value::Int(if a.float(0).is_nan() { 0x7fc0_0000 } else { a.float(0).to_bits() as i32 }))),
            ("intBitsToFloat", "", |_, a| Ok(Value::Float(f32::from_bits(a.int(0) as u32)))),
        ],
    ),
    (
        "java/lang/Double",
        &[
            ("<init>", "(D)", |vm, a| set_box(vm, a.this(), a.value(1))),
            ("<init>", "", |vm, a| {
                let value = parse_real(vm, a.at(1))?;
                set_box(vm, a.this(), Value::Double(value))
            }),
            ("parseDouble", "", |vm, a| parse_real(vm, a.at(0)).map(Value::Double)),
            ("valueOf", "(Ljava", |vm, a| {
                let value = parse_real(vm, a.at(0))?;
                boxed(vm, "java/lang/Double", Value::Double(value))
            }),
            ("toString", "(D)", |vm, a| vm.string(&value_text(a.value(0)))),
            ("isNaN", "(D)", |_, a| Ok(Value::of(a.double(0).is_nan()))),
            ("doubleToLongBits", "", |_, a| Ok(Value::Long(if a.double(0).is_nan() { 0x7ff8_0000_0000_0000 } else { a.double(0).to_bits() as i64 }))),
            ("longBitsToDouble", "", |_, a| Ok(Value::Double(f64::from_bits(a.long(0) as u64)))),
        ],
    ),
    (
        "java/lang/Boolean",
        &[
            ("<init>", "(Z)", |vm, a| set_box(vm, a.this(), a.value(1))),
            ("<init>", "", |vm, a| {
                let value = is_true(vm, a.at(1));
                set_box(vm, a.this(), Value::of(value))
            }),
            ("booleanValue", "", |vm, a| unboxed(vm, a.this())),
            ("valueOf", "(Z)", |vm, a| boolean(vm, a.flag(0))),
            ("valueOf", "", |vm, a| {
                let value = is_true(vm, a.at(0));
                boolean(vm, value)
            }),
            ("toString", "(Z)", |vm, a| vm.string(if a.flag(0) { "true" } else { "false" })),
            ("toString", "()", boxed_text),
            ("hashCode", "", |vm, a| Ok(Value::Int(if unboxed(vm, a.this())? == Value::Int(1) { 1231 } else { 1237 }))),
            ("equals", "", |vm, a| same(vm, a.this(), a.at(1)).map(Value::of)),
            ("getBoolean", "", no),
        ],
    ),
    (
        "java/lang/Character",
        &[
            ("<init>", "(C)", |vm, a| set_box(vm, a.this(), a.value(1))),
            ("charValue", "", |vm, a| unboxed(vm, a.this())),
            ("toString", "()", boxed_text),
            ("toString", "(C)", |vm, a| vm.string_of(vec![a.int(0) as u16]).map(Value::Ref)),
            ("hashCode", "", |vm, a| unboxed(vm, a.this())),
            ("equals", "", |vm, a| same(vm, a.this(), a.at(1)).map(Value::of)),
            ("compareTo", "", compare_boxes),
            ("isWhitespace", "", |_, a| Ok(Value::of(is_space(a.int(0))))),
            ("isSpaceChar", "", |_, a| Ok(Value::of(matches!(a.int(0), 32 | 0xa0 | 0x2000..=0x200a | 0x2028 | 0x2029 | 0x202f | 0x3000)))),
            ("isDigit", "", |_, a| Ok(Value::of(unit_char(a.int(0)).is_ascii_digit()))),
            ("isLetter", "", |_, a| Ok(Value::of(unit_char(a.int(0)).is_alphabetic()))),
            ("isLetterOrDigit", "", |_, a| Ok(Value::of(unit_char(a.int(0)).is_alphanumeric()))),
            ("isUpperCase", "", |_, a| Ok(Value::of(unit_char(a.int(0)).is_uppercase()))),
            ("isLowerCase", "", |_, a| Ok(Value::of(unit_char(a.int(0)).is_lowercase()))),
            ("isISOControl", "", |_, a| Ok(Value::of(matches!(a.int(0), 0..=0x1f | 0x7f..=0x9f)))),
            ("toUpperCase", "", |_, a| Ok(Value::Int(i32::from(upper(a.int(0) as u16))))),
            ("toLowerCase", "", |_, a| Ok(Value::Int(i32::from(lower(a.int(0) as u16))))),
            ("digit", "", |_, a| Ok(Value::Int(digit(a.int(0), a.int(1))))),
            ("getNumericValue", "", |_, a| Ok(Value::Int(digit(a.int(0), 36)))),
            ("forDigit", "", |_, a| {
                let radix = u32::try_from(a.int(1)).ok().filter(|radix| (2..=36).contains(radix));
                Ok(Value::Int(radix.and_then(|radix| char::from_digit(a.int(0) as u32, radix)).map(|c| c as i32).unwrap_or(0)))
            }),
        ],
    ),
    (
        "java/lang/Throwable",
        &[
            ("<init>", "()", nothing),
            ("<init>", "(Ljava/lang/String;Ljava/lang/Throwable;)", |vm, a| set_throwable(vm, a.this(), Some(a.at(1)), Some(a.at(2)))),
            ("<init>", "(Ljava/lang/String;", |vm, a| set_throwable(vm, a.this(), Some(a.at(1)), None)),
            ("<init>", "(Ljava/lang/Throwable;", |vm, a| {
                let text = cause_text(vm, a.at(1))?;
                set_throwable(vm, a.this(), Some(text), Some(a.at(1)))
            }),
            ("<init>", "", nothing),
            ("getMessage", "", |vm, a| Ok(if let Payload::Throwable { message, .. } = vm.payload(a.this())? { Value::Ref(*message) } else { NULL })),
            ("getLocalizedMessage", "", |vm, a| vm.call(a.this(), "getMessage", "()Ljava/lang/String;", &[])),
            ("getCause", "", |vm, a| Ok(if let Payload::Throwable { cause, .. } = vm.payload(a.this())? { Value::Ref(*cause) } else { NULL })),
            ("initCause", "", |vm, a| {
                set_throwable(vm, a.this(), None, Some(a.at(1)))?;
                Ok(a.value(0))
            }),
            ("toString", "", throwable_text),
            ("printStackTrace", "()", nothing),
            ("printStackTrace", "", |vm, a| {
                let Value::Ref(text) = throwable_text(vm, a)? else { return Ok(Value::Nothing) };
                vm.call(a.at(1), "println", "(Ljava/lang/String;)V", &[Value::Ref(text)])
            }),
            ("fillInStackTrace", "", |_, a| Ok(a.value(0))),
            ("getStackTrace", "", |vm, _| object_array(vm, "java/lang/StackTraceElement", Vec::new()).map(Value::Ref)),
            ("setStackTrace", "", nothing),
        ],
    ),
    ("java/lang/reflect/InvocationTargetException", &[("getTargetException", "", |vm, a| vm.call(a.this(), "getCause", "()Ljava/lang/Throwable;", &[]))]),
    ("java/lang/ClassNotFoundException", &[("getException", "", |vm, a| vm.call(a.this(), "getCause", "()Ljava/lang/Throwable;", &[]))]),
    (
        "java/lang/Class",
        &[
            ("getName", "", |vm, a| {
                let id = class_of(vm, a.this())?;
                let name = dotted(&vm.class(id).text);
                vm.string(&name)
            }),
            ("toString", "", |vm, a| {
                let id = class_of(vm, a.this())?;
                let word = if vm.class(id).is_interface { "interface" } else { "class" };
                let name = format!("{word} {}", dotted(&vm.class(id).text));
                vm.string(&name)
            }),
            ("forName", "", |vm, a| {
                if a.at(0).is_null() {
                    return raise(Exc::NullPointer, "");
                }
                let name = vm.text(a.at(0))?;
                let class = find_class(vm, caller_loader(vm), &name)?;
                if a.len() == 1 || a.flag(1) {
                    vm.initialize(class)?;
                }
                vm.mirror(class).map(Value::Ref)
            }),
            ("newInstance", "", |vm, a| {
                let class = class_of(vm, a.this())?;
                construct(vm, class)
            }),
            ("isInstance", "", |vm, a| {
                let class = class_of(vm, a.this())?;
                let name = vm.class(class).name;
                Ok(Value::of(vm.heap.get(a.at(1)).is_some_and(|object| vm.is_subclass(object.class, name))))
            }),
            ("isAssignableFrom", "", |vm, a| {
                let (class, other) = (class_of(vm, a.this())?, class_of(vm, a.at(1))?);
                Ok(Value::of(vm.is_subclass(other, vm.class(class).name)))
            }),
            ("isInterface", "", |vm, a| Ok(Value::of(vm.class(class_of(vm, a.this())?).is_interface))),
            ("isArray", "", |vm, a| Ok(Value::of(matches!(vm.class(class_of(vm, a.this())?).origin, Origin::Array(_))))),
            ("isPrimitive", "", |vm, a| Ok(Value::of(matches!(vm.class(class_of(vm, a.this())?).origin, Origin::Primitive)))),
            ("getSuperclass", "", |vm, a| {
                let class = class_of(vm, a.this())?;
                match vm.class(class).superclass {
                    Some(parent) if !vm.class(class).is_interface => vm.mirror(parent).map(Value::Ref),
                    _ => Ok(NULL),
                }
            }),
            ("getInterfaces", "", |vm, a| {
                let class = class_of(vm, a.this())?;
                let mut mirrors = Vec::new();
                for interface in vm.class(class).interfaces.clone() {
                    mirrors.push(vm.mirror(interface)?);
                }
                object_array(vm, "java/lang/Class", mirrors).map(Value::Ref)
            }),
            ("getComponentType", "", |vm, a| {
                let class = class_of(vm, a.this())?;
                match vm.class(class).origin {
                    Origin::Array(Element::Class(element)) => vm.mirror(element).map(Value::Ref),
                    Origin::Array(Element::Primitive(kind)) => vm.primitive_mirror(kind).map(Value::Ref),
                    _ => Ok(NULL),
                }
            }),
            ("getResourceAsStream", "", |vm, a| {
                let class = class_of(vm, a.this())?;
                let name = vm.text(a.at(1))?;
                let name = resource_name(vm, class, &name);
                let loader = vm.class(class).loader;
                resource_stream(vm, loader, &name)
            }),
            ("getResource", "", |vm, a| {
                let class = class_of(vm, a.this())?;
                let name = vm.text(a.at(1))?;
                let name = resource_name(vm, class, &name);
                let loader = vm.class(class).loader;
                resource_url(vm, loader, &name)
            }),
            ("getClassLoader", "", |vm, _| vm.single("org/dvb/lang/DVBClassLoader")),
            ("desiredAssertionStatus", "", no),
            ("getPackage", "", null),
            ("getSigners", "", null),
            ("getProtectionDomain", "", null),
        ],
    ),
];

pub(super) const STATICS: Statics = &[
    ("java/lang/Boolean", &[("TRUE", |vm, _| boxed(vm, "java/lang/Boolean", Value::Int(1))), ("FALSE", |vm, _| boxed(vm, "java/lang/Boolean", Value::Int(0)))]),
    ("java/lang/Integer", &[("TYPE", |vm, _| vm.primitive_mirror(Kind::Int).map(Value::Ref))]),
    ("java/lang/Long", &[("TYPE", |vm, _| vm.primitive_mirror(Kind::Long).map(Value::Ref))]),
    ("java/lang/Short", &[("TYPE", |vm, _| vm.primitive_mirror(Kind::Short).map(Value::Ref))]),
    ("java/lang/Byte", &[("TYPE", |vm, _| vm.primitive_mirror(Kind::Byte).map(Value::Ref))]),
    ("java/lang/Character", &[("TYPE", |vm, _| vm.primitive_mirror(Kind::Char).map(Value::Ref))]),
    ("java/lang/Float", &[("TYPE", |vm, _| vm.primitive_mirror(Kind::Float).map(Value::Ref))]),
    ("java/lang/Double", &[("TYPE", |vm, _| vm.primitive_mirror(Kind::Double).map(Value::Ref))]),
    (
        "java/lang/System",
        &[("out", super::system::null_print), ("err", super::system::null_print), ("in", |vm, _| super::io::input_stream(vm, Rc::from([])).map(Value::Ref))],
    ),
];
