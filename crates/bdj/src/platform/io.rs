//! `java.io` and the archives of `java.util.zip` and `java.util.jar`.
//!
//! A file, archive entry or resource is read whole when it is opened, and
//! counted against the heap; streams around it only move a position. What
//! disc code writes goes to storage that lives in memory for the run.

use super::lang::{all_bytes, append, byte_array, bytes_of, object_array, span, strings, units_of};
use super::text::{Encoding, argument_text, by_type, decode_text, encode_text, encoding, printed};
use super::{Natives, Statics, no, nothing, yes};
use crate::classfile::Kind;
use crate::disc::EntryKind;
use crate::jar::{Jar, JarFault};
use crate::limits::LimitKind;
use crate::vm::Vm;
use crate::vm::class::Origin;
use crate::vm::flow::{Exc, Flow, Outcome, raise};
use crate::vm::heap::{CursorSource, Payload, RandomFile};
use crate::vm::value::{Arguments, NULL, Ref, Value};
use std::rc::Rc;

/// How many streams may wrap each other.
const DEEPEST_WRAP: usize = 64;

/// Storage follows every write up to this size, then only `flush` and
/// `close`, so a long log costs no copy per line.
const WRITE_THROUGH: usize = 1 << 16;

pub(super) fn input_stream(vm: &mut Vm, data: Rc<[u8]>) -> Outcome<Ref> {
    vm.make_with("java/io/ByteArrayInputStream", Payload::Input { data, at: 0, mark: 0 })
}

fn is_platform(vm: &Vm, r: Ref) -> bool {
    vm.heap.get(r).is_some_and(|object| matches!(vm.class(object.class).origin, Origin::Platform(_)))
}

fn wrap(vm: &mut Vm, r: Ref, inner: Ref) -> Outcome {
    if inner.is_null() {
        return raise(Exc::NullPointer, "");
    }
    *vm.payload_mut(r)? = Payload::Wrapped(inner);
    Ok(Value::Nothing)
}

/// What a stream leads to: the object with the data itself, or the disc's
/// own stream class that has to be called.
enum End {
    Here(Ref),
    Own(Ref),
    Nowhere,
}

fn end_of(vm: &Vm, mut r: Ref) -> Outcome<End> {
    for _ in 0..DEEPEST_WRAP {
        match vm.payload(r)? {
            Payload::Wrapped(inner) if inner.is_null() => return Ok(End::Nowhere),
            Payload::Wrapped(inner) => {
                r = *inner;
                if !is_platform(vm, r) {
                    return Ok(End::Own(r));
                }
            }
            // An archive read as a stream leads to the entry it is at.
            Payload::Archive(_) if !vm.field_ref(r, "current").is_null() => r = vm.field_ref(r, "current"),
            _ => return Ok(End::Here(r)),
        }
    }
    raise(Exc::Io, "streams wrapped too deeply")
}

// ----- reading bytes -----

/// Up to `max` bytes of a stream, `None` at its end.
fn read_some(vm: &mut Vm, r: Ref, max: usize) -> Outcome<Option<Vec<u8>>> {
    match end_of(vm, r)? {
        End::Here(r) => {
            let taken = match vm.payload_mut(r)? {
                Payload::Input { data, at, .. } => {
                    let part = data.get(*at..).unwrap_or_default();
                    let part = part.get(..max.min(part.len())).unwrap_or_default().to_vec();
                    *at += part.len();
                    part
                }
                Payload::RandomFile(file) => {
                    let part = file.data.get(file.at..).unwrap_or_default();
                    let part = part.get(..max.min(part.len())).unwrap_or_default().to_vec();
                    file.at += part.len();
                    part
                }
                _ => return Ok(None),
            };
            vm.charge(1 + taken.len() / 32);
            Ok(if taken.is_empty() && max > 0 { None } else { Some(taken) })
        }
        End::Own(r) => {
            let size = max.min(8192);
            let array = vm.new_array(Kind::Byte, size as i32)?;
            match vm.call(r, "read", "([BII)I", &[Value::Ref(array), Value::Int(0), Value::Int(size as i32)])? {
                Value::Int(count) if count >= 0 => bytes_of(vm, array, 0, count.min(size as i32)).map(Some),
                _ => Ok(None),
            }
        }
        End::Nowhere => Ok(None),
    }
}

/// Everything left in a stream.
pub(super) fn drain(vm: &mut Vm, r: Ref) -> Outcome<Vec<u8>> {
    if r.is_null() {
        return raise(Exc::NullPointer, "");
    }
    let mut all = Vec::new();
    if is_platform(vm, r) {
        while let Some(part) = read_some(vm, r, usize::MAX)? {
            if part.is_empty() {
                break;
            }
            gather(vm, &mut all, part)?;
        }
        return Ok(all);
    }
    let array = vm.new_array(Kind::Byte, 8192)?;
    while let Value::Int(count @ 0..) = vm.call(r, "read", "([BII)I", &[Value::Ref(array), Value::Int(0), Value::Int(8192)])? {
        if count == 0 {
            break;
        }
        let part = bytes_of(vm, array, 0, count.min(8192))?;
        gather(vm, &mut all, part)?;
    }
    Ok(all)
}

/// Adds a part to what was read of a stream, which may never end.
fn gather(vm: &mut Vm, all: &mut Vec<u8>, part: Vec<u8>) -> Outcome<()> {
    if (all.len() + part.len()) as u64 > vm.limits.file_bytes {
        return Err(LimitKind::FileBytes.into());
    }
    vm.grow(part.len())?;
    all.extend(part);
    Ok(())
}

/// Exactly `count` bytes, or an end-of-file exception.
fn exact(vm: &mut Vm, r: Ref, count: usize) -> Outcome<Vec<u8>> {
    let mut all = Vec::new();
    while all.len() < count {
        match read_some(vm, r, count - all.len())? {
            Some(part) if !part.is_empty() => all.extend(part),
            _ => return raise(Exc::Eof, ""),
        }
    }
    Ok(all)
}

fn number<const N: usize>(vm: &mut Vm, r: Ref) -> Outcome<[u8; N]> {
    let data = exact(vm, r, N)?;
    let mut bytes = [0; N];
    bytes.copy_from_slice(data.get(..N).unwrap_or(&[0; N]));
    Ok(bytes)
}

fn read_one(vm: &mut Vm, a: &[Value]) -> Outcome {
    let byte = read_some(vm, a.this(), 1)?.and_then(|bytes| bytes.first().copied());
    Ok(Value::Int(byte.map(i32::from).unwrap_or(-1)))
}

fn store_bytes(vm: &mut Vm, array: Ref, offset: i32, data: &[u8]) -> Outcome<()> {
    if let Payload::Bytes(place) = vm.payload_mut(array)? {
        let span = span(place.len(), offset, data.len() as i32, Exc::IndexOutOfBounds)?;
        for (to, from) in place.get_mut(span).unwrap_or_default().iter_mut().zip(data) {
            *to = *from as i8;
        }
    }
    Ok(())
}

fn read_array(vm: &mut Vm, a: &[Value]) -> Outcome {
    let length = vm.payload(a.at(1))?.array_length().unwrap_or(0);
    let (offset, count) = if a.len() > 2 { (a.int(2), a.int(3)) } else { (0, length as i32) };
    let count = span(length, offset, count, Exc::IndexOutOfBounds)?.len();
    // A stream class of the disc that only has `read()`.
    if let Payload::None = vm.payload(a.this())? {
        let mut data = Vec::new();
        while data.len() < count {
            match vm.call(a.this(), "read", "()I", &[])? {
                Value::Int(byte @ 0..) => data.push(byte as u8),
                _ => break,
            }
        }
        store_bytes(vm, a.at(1), offset, &data)?;
        return Ok(Value::Int(if data.is_empty() && count > 0 { -1 } else { data.len() as i32 }));
    }
    match read_some(vm, a.this(), count)? {
        Some(data) => {
            store_bytes(vm, a.at(1), offset, &data)?;
            Ok(Value::Int(data.len() as i32))
        }
        None => Ok(Value::Int(-1)),
    }
}

/// The position of a stream over data that is all here.
fn with_input<T>(vm: &mut Vm, r: Ref, change: impl FnOnce(usize, &mut usize, &mut usize) -> T) -> Outcome<Option<T>> {
    let End::Here(r) = end_of(vm, r)? else { return Ok(None) };
    Ok(if let Payload::Input { data, at, mark } = vm.payload_mut(r)? { Some(change(data.len(), at, mark)) } else { None })
}

fn skip(vm: &mut Vm, a: &[Value]) -> Outcome {
    let count = usize::try_from(if let Value::Int(count) = a.value(1) { i64::from(count) } else { a.long(1) }).unwrap_or(0);
    let skipped = match with_input(vm, a.this(), |length, at, _| {
        let step = count.min(length.saturating_sub(*at));
        *at += step;
        step
    })? {
        Some(skipped) => skipped,
        None => {
            let mut left = count;
            while left > 0 {
                match read_some(vm, a.this(), left.min(8192))? {
                    Some(part) if !part.is_empty() => left -= part.len().min(left),
                    _ => break,
                }
            }
            count - left
        }
    };
    Ok(if let Value::Int(_) = a.value(1) { Value::Int(skipped as i32) } else { Value::Long(skipped as i64) })
}

/// Writes out and passes on `flush` or `close`.
fn settle(vm: &mut Vm, r: Ref, name: &str) -> Outcome {
    match end_of(vm, r)? {
        End::Own(r) => vm.call(r, name, "()V", &[]),
        End::Here(r) => {
            let file = match vm.payload(r)? {
                Payload::Output { data, path: Some(path) } => Some((path.clone(), data.clone())),
                Payload::RandomFile(file) if file.writable => Some((file.path.clone(), file.data.clone())),
                _ => None,
            };
            if let Some((path, data)) = file {
                vm.write_file(&path, &data)?;
            }
            Ok(Value::Nothing)
        }
        End::Nowhere => Ok(Value::Nothing),
    }
}

fn close(vm: &mut Vm, a: &[Value]) -> Outcome {
    settle(vm, a.this(), "close")
}

fn flush(vm: &mut Vm, a: &[Value]) -> Outcome {
    settle(vm, a.this(), "flush")
}

const INPUT: &[(&str, &str, super::NativeFn)] = &[
    ("read", "()", read_one),
    ("read", "([B", read_array),
    ("skip", "", skip),
    ("available", "", |vm, a| {
        let left = with_input(vm, a.this(), |length, at, _| length.saturating_sub(*at))?;
        Ok(Value::Int(left.unwrap_or(0) as i32))
    }),
    ("mark", "", |vm, a| {
        with_input(vm, a.this(), |_, at, mark| *mark = *at)?;
        Ok(Value::Nothing)
    }),
    ("reset", "", |vm, a| {
        with_input(vm, a.this(), |_, at, mark| *at = *mark)?;
        Ok(Value::Nothing)
    }),
    ("markSupported", "", yes),
    ("close", "", close),
];

fn read_utf(vm: &mut Vm, a: &[Value]) -> Outcome {
    let length = u16::from_be_bytes(number(vm, a.this())?);
    let data = exact(vm, a.this(), usize::from(length))?;
    let units = decode_text(&data, Encoding::Utf8);
    vm.string_of(units).map(Value::Ref)
}

fn read_line(vm: &mut Vm, a: &[Value]) -> Outcome {
    let mut line = Vec::new();
    loop {
        match read_some(vm, a.this(), 1)?.and_then(|bytes| bytes.first().copied()) {
            Some(b'\n') => break,
            Some(b'\r') => {}
            Some(byte) => append(vm, &mut line, &[u16::from(byte)])?,
            None if line.is_empty() => return Ok(NULL),
            None => break,
        }
    }
    vm.string_of(line).map(Value::Ref)
}

/// `DataInput`, over a stream or a random access file.
const DATA_INPUT: &[(&str, &str, super::NativeFn)] = &[
    ("readBoolean", "", |vm, a| Ok(Value::of(number::<1>(vm, a.this())? != [0]))),
    ("readByte", "", |vm, a| Ok(Value::Int(i32::from(i8::from_be_bytes(number(vm, a.this())?))))),
    ("readUnsignedByte", "", |vm, a| Ok(Value::Int(i32::from(u8::from_be_bytes(number(vm, a.this())?))))),
    ("readShort", "", |vm, a| Ok(Value::Int(i32::from(i16::from_be_bytes(number(vm, a.this())?))))),
    ("readUnsignedShort", "", |vm, a| Ok(Value::Int(i32::from(u16::from_be_bytes(number(vm, a.this())?))))),
    ("readChar", "", |vm, a| Ok(Value::Int(i32::from(u16::from_be_bytes(number(vm, a.this())?))))),
    ("readInt", "", |vm, a| Ok(Value::Int(i32::from_be_bytes(number(vm, a.this())?)))),
    ("readLong", "", |vm, a| Ok(Value::Long(i64::from_be_bytes(number(vm, a.this())?)))),
    ("readFloat", "", |vm, a| Ok(Value::Float(f32::from_be_bytes(number(vm, a.this())?)))),
    ("readDouble", "", |vm, a| Ok(Value::Double(f64::from_be_bytes(number(vm, a.this())?)))),
    ("readFully", "", |vm, a| {
        let length = vm.payload(a.at(1))?.array_length().unwrap_or(0);
        let (offset, count) = if a.len() > 2 { (a.int(2), a.int(3)) } else { (0, length as i32) };
        let count = span(length, offset, count, Exc::IndexOutOfBounds)?.len();
        let data = exact(vm, a.this(), count)?;
        store_bytes(vm, a.at(1), offset, &data)?;
        Ok(Value::Nothing)
    }),
    ("readUTF", "", read_utf),
    ("readLine", "", read_line),
    ("skipBytes", "", skip),
];

// ----- writing bytes -----

pub(super) fn write_bytes(vm: &mut Vm, r: Ref, bytes: &[u8]) -> Outcome {
    match end_of(vm, r)? {
        End::Nowhere => Ok(Value::Nothing),
        End::Own(r) => {
            let array = byte_array(vm, bytes)?;
            vm.call(r, "write", "([BII)V", &[Value::Ref(array), Value::Int(0), Value::Int(bytes.len() as i32)])
        }
        End::Here(r) => {
            let limit = vm.limits.file_bytes;
            // A write past the end of a file fills the space up to it.
            let more = match vm.payload(r)? {
                Payload::RandomFile(file) => {
                    let end = file.at.saturating_add(bytes.len());
                    if end as u64 > limit {
                        return Err(LimitKind::FileBytes.into());
                    }
                    end.saturating_sub(file.data.len())
                }
                _ => bytes.len(),
            };
            vm.charge(more.max(bytes.len()) / 16);
            vm.grow(more)?;
            let through = match vm.payload_mut(r)? {
                Payload::Output { data, path } => {
                    data.extend_from_slice(bytes);
                    if data.len() as u64 > limit {
                        return Err(LimitKind::FileBytes.into());
                    }
                    path.is_some() && data.len() <= WRITE_THROUGH
                }
                Payload::RandomFile(file) => {
                    if !file.writable {
                        return raise(Exc::Io, "opened for reading");
                    }
                    let end = file.at.saturating_add(bytes.len());
                    if file.data.len() < end {
                        file.data.resize(end, 0);
                    }
                    if let Some(place) = file.data.get_mut(file.at..end) {
                        place.copy_from_slice(bytes);
                    }
                    file.at = end;
                    file.data.len() <= WRITE_THROUGH
                }
                _ => return Ok(Value::Nothing),
            };
            if through { settle(vm, r, "flush") } else { Ok(Value::Nothing) }
        }
    }
}

fn write_array(vm: &mut Vm, a: &[Value]) -> Outcome {
    let data = if a.len() > 2 { bytes_of(vm, a.at(1), a.int(2), a.int(3))? } else { all_bytes(vm, a.at(1))? };
    // A stream class of the disc that only has `write(int)`.
    if let Payload::None = vm.payload(a.this())?
        && !is_platform(vm, a.this())
    {
        for byte in data {
            vm.call(a.this(), "write", "(I)V", &[Value::Int(i32::from(byte as i8))])?;
        }
        return Ok(Value::Nothing);
    }
    write_bytes(vm, a.this(), &data)
}

const OUTPUT: &[(&str, &str, super::NativeFn)] =
    &[("write", "(I)", |vm, a| write_bytes(vm, a.this(), &[a.int(1) as u8])), ("write", "([B", write_array), ("flush", "", flush), ("close", "", close)];

const DATA_OUTPUT: &[(&str, &str, super::NativeFn)] = &[
    ("writeBoolean", "", |vm, a| write_bytes(vm, a.this(), &[u8::from(a.flag(1))])),
    ("writeByte", "", |vm, a| write_bytes(vm, a.this(), &[a.int(1) as u8])),
    ("writeShort", "", |vm, a| write_bytes(vm, a.this(), &(a.int(1) as u16).to_be_bytes())),
    ("writeChar", "", |vm, a| write_bytes(vm, a.this(), &(a.int(1) as u16).to_be_bytes())),
    ("writeInt", "", |vm, a| write_bytes(vm, a.this(), &a.int(1).to_be_bytes())),
    ("writeLong", "", |vm, a| write_bytes(vm, a.this(), &a.long(1).to_be_bytes())),
    ("writeFloat", "", |vm, a| write_bytes(vm, a.this(), &a.float(1).to_be_bytes())),
    ("writeDouble", "", |vm, a| write_bytes(vm, a.this(), &a.double(1).to_be_bytes())),
    ("writeBytes", "", |vm, a| {
        let data: Vec<u8> = vm.units(a.at(1))?.iter().map(|unit| *unit as u8).collect();
        write_bytes(vm, a.this(), &data)
    }),
    ("writeChars", "", |vm, a| {
        let data: Vec<u8> = vm.units(a.at(1))?.iter().flat_map(|unit| unit.to_be_bytes()).collect();
        write_bytes(vm, a.this(), &data)
    }),
    ("writeUTF", "", |vm, a| {
        let text = encode_text(&vm.units(a.at(1))?, Encoding::Utf8);
        let Ok(length) = u16::try_from(text.len()) else { return raise(Exc::Io, "text too long") };
        let mut data = length.to_be_bytes().to_vec();
        data.extend(text);
        write_bytes(vm, a.this(), &data)
    }),
];

fn wrap_first(vm: &mut Vm, a: &[Value]) -> Outcome {
    wrap(vm, a.this(), a.at(1))
}

pub(super) fn path_text(vm: &Vm, r: Ref) -> Outcome<String> {
    if r.is_null() {
        return raise(Exc::NullPointer, "");
    }
    match vm.payload(r)? {
        Payload::Path(path) => Ok(path.to_string()),
        _ => vm.text(r),
    }
}

fn open_input(vm: &mut Vm, a: &[Value]) -> Outcome {
    let path = path_text(vm, a.at(1))?;
    let data = vm.read_file(&path)?;
    vm.grow(data.len())?;
    *vm.payload_mut(a.this())? = Payload::Input { data, at: 0, mark: 0 };
    Ok(Value::Nothing)
}

/// The state of a stream that writes a file; the file exists from here on.
fn output_file(vm: &mut Vm, path: &str, append: bool) -> Outcome<Payload> {
    let old = if append && vm.stat_file(path).is_some() { vm.read_file(path)?.to_vec() } else { Vec::new() };
    vm.grow(old.len())?;
    vm.write_file(path, &old)?;
    Ok(Payload::Output { data: old, path: Some(vm.absolute(path).into()) })
}

fn open_random(vm: &mut Vm, a: &[Value]) -> Outcome {
    let (path, mode) = (path_text(vm, a.at(1))?, vm.text(a.at(2))?);
    let writable = mode.starts_with("rw");
    let data = if writable && vm.stat_file(&path).is_none() {
        vm.write_file(&path, &[])?;
        Vec::new()
    } else {
        if writable && !vm.may_write(&path) {
            return raise(Exc::Security, path);
        }
        vm.read_file(&path)?.to_vec()
    };
    vm.grow(data.len())?;
    let path = vm.absolute(&path).into();
    *vm.payload_mut(a.this())? = Payload::RandomFile(Box::new(RandomFile { path, data, at: 0, writable }));
    Ok(Value::Nothing)
}

fn random_file(vm: &mut Vm, r: Ref) -> Outcome<&mut RandomFile> {
    match vm.payload_mut(r)? {
        Payload::RandomFile(file) => Ok(file),
        _ => raise(Exc::Io, "closed"),
    }
}

// ----- text streams -----

/// Up to `max` characters of a reader, `None` at its end.
fn read_units(vm: &mut Vm, r: Ref, max: usize) -> Outcome<Option<Vec<u16>>> {
    match end_of(vm, r)? {
        End::Here(r) => {
            let Payload::Characters { data, at, .. } = vm.payload_mut(r)? else { return Ok(None) };
            let part = data.get(*at..).unwrap_or_default();
            let part = part.get(..max.min(part.len())).unwrap_or_default().to_vec();
            *at += part.len();
            vm.charge(part.len() / 16);
            Ok(if part.is_empty() && max > 0 { None } else { Some(part) })
        }
        End::Own(r) => {
            let size = max.min(4096);
            let array = vm.new_array(Kind::Char, size as i32)?;
            match vm.call(r, "read", "([CII)I", &[Value::Ref(array), Value::Int(0), Value::Int(size as i32)])? {
                Value::Int(count @ 0..) => match vm.payload(array)? {
                    Payload::Chars(units) => Ok(units.get(..(count as usize).min(size)).map(<[u16]>::to_vec)),
                    _ => Ok(None),
                },
                _ => Ok(None),
            }
        }
        End::Nowhere => Ok(None),
    }
}

fn read_text_line(vm: &mut Vm, a: &[Value]) -> Outcome {
    let mut line: Vec<u16> = Vec::new();
    if let End::Here(r) = end_of(vm, a.this())? {
        let Payload::Characters { data, at, .. } = vm.payload_mut(r)? else { return Ok(NULL) };
        let rest = data.get(*at..).unwrap_or_default();
        if rest.is_empty() {
            return Ok(NULL);
        }
        let length = rest.iter().position(|unit| matches!(*unit, 10 | 13)).unwrap_or(rest.len());
        line.extend_from_slice(rest.get(..length).unwrap_or_default());
        let end = if rest.get(length) == Some(&13) && rest.get(length + 1) == Some(&10) { 2 } else { usize::from(length < rest.len()) };
        *at += length + end;
        return vm.string_of(line).map(Value::Ref);
    }
    loop {
        match read_units(vm, a.this(), 1)?.and_then(|units| units.first().copied()) {
            Some(10) => break,
            Some(13) => {}
            Some(unit) => append(vm, &mut line, &[unit])?,
            None if line.is_empty() => return Ok(NULL),
            None => break,
        }
    }
    vm.string_of(line).map(Value::Ref)
}

fn with_characters<T>(vm: &mut Vm, r: Ref, change: impl FnOnce(usize, &mut usize, &mut usize) -> T) -> Outcome<Option<T>> {
    let End::Here(r) = end_of(vm, r)? else { return Ok(None) };
    Ok(if let Payload::Characters { data, at, mark } = vm.payload_mut(r)? { Some(change(data.len(), at, mark)) } else { None })
}

fn set_characters(vm: &mut Vm, r: Ref, units: Vec<u16>) -> Outcome {
    vm.grow(units.len() * 2)?;
    *vm.payload_mut(r)? = Payload::Characters { data: units.into(), at: 0, mark: 0 };
    Ok(Value::Nothing)
}

const READER: &[(&str, &str, super::NativeFn)] = &[
    ("read", "()", |vm, a| {
        let unit = read_units(vm, a.this(), 1)?.and_then(|units| units.first().copied());
        Ok(Value::Int(unit.map(i32::from).unwrap_or(-1)))
    }),
    ("read", "([C", |vm, a| {
        let length = vm.payload(a.at(1))?.array_length().unwrap_or(0);
        let (offset, count) = if a.len() > 2 { (a.int(2), a.int(3)) } else { (0, length as i32) };
        let place = span(length, offset, count, Exc::IndexOutOfBounds)?;
        let Some(units) = read_units(vm, a.this(), place.len())? else { return Ok(Value::Int(-1)) };
        if let Payload::Chars(target) = vm.payload_mut(a.at(1))? {
            for (to, from) in target.get_mut(place).unwrap_or_default().iter_mut().zip(&units) {
                *to = *from;
            }
        }
        Ok(Value::Int(units.len() as i32))
    }),
    ("readLine", "", read_text_line),
    ("ready", "", |vm, a| Ok(Value::of(with_characters(vm, a.this(), |length, at, _| *at < length)?.unwrap_or(true)))),
    ("skip", "", |vm, a| {
        let count = usize::try_from(a.long(1)).unwrap_or(0);
        let skipped = with_characters(vm, a.this(), |length, at, _| {
            let step = count.min(length.saturating_sub(*at));
            *at += step;
            step
        })?;
        Ok(Value::Long(skipped.unwrap_or(0) as i64))
    }),
    ("mark", "", |vm, a| {
        with_characters(vm, a.this(), |_, at, mark| *mark = *at)?;
        Ok(Value::Nothing)
    }),
    ("reset", "", |vm, a| {
        with_characters(vm, a.this(), |_, at, mark| *at = *mark)?;
        Ok(Value::Nothing)
    }),
    ("markSupported", "", yes),
    ("close", "", nothing),
];

fn write_units(vm: &mut Vm, mut r: Ref, units: &[u16]) -> Outcome {
    for _ in 0..DEEPEST_WRAP {
        let inner = match vm.payload(r)? {
            Payload::Buffer(buffer) => {
                if buffer.len() + units.len() > vm.limits.string_units {
                    return Err(LimitKind::StringUnits.into());
                }
                vm.charge(units.len() / 16);
                vm.grow(units.len() * 2)?;
                if let Payload::Buffer(buffer) = vm.payload_mut(r)? {
                    buffer.extend_from_slice(units);
                }
                return Ok(Value::Nothing);
            }
            Payload::Wrapped(inner) => *inner,
            _ => return Ok(Value::Nothing),
        };
        if inner.is_null() || units.is_empty() {
            return Ok(Value::Nothing);
        }
        if vm.is_instance(inner, "java/io/OutputStream") || !is_platform(vm, inner) {
            return write_out(vm, r, inner, units);
        }
        r = inner;
    }
    raise(Exc::Io, "writers wrapped too deeply")
}

/// Passes text from a writer to the stream or the disc's own writer in it.
fn write_out(vm: &mut Vm, r: Ref, inner: Ref, units: &[u16]) -> Outcome {
    if vm.is_instance(inner, "java/io/OutputStream") {
        let encoding = if vm.field_int(r, "utf8") != 0 { Encoding::Utf8 } else { Encoding::Latin };
        // The stream may be the disc's own class.
        return write_through(vm, inner, &encode_text(units, encoding));
    }
    let text = vm.string_of(units)?;
    vm.call(inner, "write", "(Ljava/lang/String;)V", &[Value::Ref(text)])
}

fn write_through(vm: &mut Vm, stream: Ref, data: &[u8]) -> Outcome {
    if is_platform(vm, stream) {
        return write_bytes(vm, stream, data);
    }
    let array = byte_array(vm, data)?;
    vm.call(stream, "write", "([BII)V", &[Value::Ref(array), Value::Int(0), Value::Int(data.len() as i32)])
}

fn write_text(vm: &mut Vm, a: &[Value], letter: char) -> Outcome {
    let units = printed(vm, a, 1, letter)?;
    write_units(vm, a.this(), &units)
}

const WRITER: &[(&str, &str, super::NativeFn)] = &[
    ("write", "(I)", |vm, a| write_units(vm, a.this(), &[a.int(1) as u16])),
    ("write", "([CII)", |vm, a| write_text(vm, a, '#')),
    ("write", "([C)", |vm, a| write_text(vm, a, '[')),
    ("write", "(Ljava/lang/String;II)", |vm, a| {
        let units = vm.units(a.at(1))?;
        let span = span(units.len(), a.int(2), a.int(3), Exc::StringIndex)?;
        write_units(vm, a.this(), units.get(span).unwrap_or_default())
    }),
    ("write", "", |vm, a| {
        if a.at(1).is_null() {
            return raise(Exc::NullPointer, "");
        }
        let units = vm.units(a.at(1))?;
        write_units(vm, a.this(), &units)
    }),
    ("newLine", "", |vm, a| write_units(vm, a.this(), &[10])),
    ("flush", "", flush),
    ("close", "", close),
];

/// Text a print stream or writer gets.
fn print_units(vm: &mut Vm, r: Ref, units: &[u16]) -> Outcome {
    if vm.is_instance(r, "java/io/OutputStream") { write_bytes(vm, r, &encode_text(units, Encoding::Latin)) } else { write_units(vm, r, units) }
}

/// Whether what is printed goes nowhere, so nothing needs to be built.
fn is_silent(vm: &Vm, r: Ref) -> bool {
    matches!(vm.payload(r), Ok(Payload::Wrapped(inner)) if inner.is_null())
}

fn print(vm: &mut Vm, a: &[Value], letter: char) -> Outcome {
    if is_silent(vm, a.this()) {
        return Ok(Value::Nothing);
    }
    let units = argument_text(vm, a.value(1), if letter == '#' { '[' } else { letter })?;
    print_units(vm, a.this(), &units)
}

fn print_line(vm: &mut Vm, a: &[Value], letter: char) -> Outcome {
    if is_silent(vm, a.this()) {
        return Ok(Value::Nothing);
    }
    let mut units = if a.len() > 1 { argument_text(vm, a.value(1), if letter == '#' { '[' } else { letter })?.to_vec() } else { Vec::new() };
    units.push(10);
    print_units(vm, a.this(), &units)
}

const PRINT: [(&str, &str, super::NativeFn); 5] = by_type!("print", print);
const PRINT_LINE: [(&str, &str, super::NativeFn); 5] = by_type!("println", print_line);

fn open_writer(vm: &mut Vm, a: &[Value]) -> Outcome {
    let path = path_text(vm, a.at(1))?;
    let state = output_file(vm, &path, a.flag(2))?;
    let stream = vm.make_with("java/io/FileOutputStream", state)?;
    wrap(vm, a.this(), stream)
}

// ----- File -----

/// A path as `File` keeps it: single separators and none at the end.
fn tidy(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.replace('\\', "/").chars() {
        if c != '/' || !out.ends_with('/') {
            out.push(c);
        }
    }
    if out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    out
}

pub(super) fn new_file(vm: &mut Vm, path: &str) -> Outcome<Ref> {
    vm.make_with("java/io/File", Payload::Path(tidy(path).into()))
}

fn set_path(vm: &mut Vm, r: Ref, path: &str) -> Outcome {
    *vm.payload_mut(r)? = Payload::Path(tidy(path).into());
    Ok(Value::Nothing)
}

fn parent(path: &str) -> Option<String> {
    match path.rsplit_once('/') {
        Some(("", "")) | None => None,
        Some(("", _)) => Some("/".to_string()),
        Some((parent, _)) => Some(parent.to_string()),
    }
}

fn listed(vm: &mut Vm, a: &[Value]) -> Outcome<Option<Vec<String>>> {
    let path = path_text(vm, a.this())?;
    let Some(names) = vm.list_files(&path) else { return Ok(None) };
    if a.at(1).is_null() {
        return Ok(Some(names));
    }
    let mut kept = Vec::new();
    for name in names {
        let accepted = if vm.is_instance(a.at(1), "java/io/FilenameFilter") {
            let text = vm.string(&name)?;
            vm.call(a.at(1), "accept", "(Ljava/io/File;Ljava/lang/String;)Z", &[a.value(0), text])?
        } else {
            let file = new_file(vm, &format!("{path}/{name}"))?;
            vm.call(a.at(1), "accept", "(Ljava/io/File;)Z", &[Value::Ref(file)])?
        };
        if accepted == Value::Int(1) {
            kept.push(name);
        }
    }
    Ok(Some(kept))
}

fn is_kind(vm: &mut Vm, a: &[Value], directory: bool) -> Outcome {
    let path = path_text(vm, a.this())?;
    Ok(Value::of(match vm.stat_file(&path) {
        Some(EntryKind::Directory) => directory,
        Some(EntryKind::File { .. }) => !directory,
        None => false,
    }))
}

fn exists(vm: &mut Vm, a: &[Value]) -> Outcome {
    let path = path_text(vm, a.this())?;
    Ok(Value::of(vm.stat_file(&path).is_some()))
}

fn absolute(vm: &mut Vm, a: &[Value]) -> Outcome {
    let path = path_text(vm, a.this())?;
    let path = vm.absolute(&path);
    vm.string(&path)
}

const FILE: &[(&str, &str, super::NativeFn)] = &[
    ("<init>", "(Ljava/lang/String;)", |vm, a| {
        let path = path_text(vm, a.at(1))?;
        set_path(vm, a.this(), &path)
    }),
    ("<init>", "", |vm, a| {
        let name = path_text(vm, a.at(2))?;
        let path = if a.at(1).is_null() { name } else { format!("{}/{name}", path_text(vm, a.at(1))?) };
        set_path(vm, a.this(), &path)
    }),
    ("getName", "", |vm, a| {
        let path = path_text(vm, a.this())?;
        vm.string(path.rsplit('/').next().unwrap_or(""))
    }),
    ("getPath", "", |vm, a| {
        let path = path_text(vm, a.this())?;
        vm.string(&path)
    }),
    ("toString", "", |vm, a| {
        let path = path_text(vm, a.this())?;
        vm.string(&path)
    }),
    ("getAbsolutePath", "", absolute),
    ("getCanonicalPath", "", absolute),
    ("getAbsoluteFile", "", |vm, a| {
        let path = path_text(vm, a.this())?;
        let path = vm.absolute(&path);
        new_file(vm, &path).map(Value::Ref)
    }),
    ("getCanonicalFile", "", |vm, a| {
        let path = path_text(vm, a.this())?;
        let path = vm.absolute(&path);
        new_file(vm, &path).map(Value::Ref)
    }),
    ("getParent", "", |vm, a| match parent(&path_text(vm, a.this())?) {
        Some(parent) => vm.string(&parent),
        None => Ok(NULL),
    }),
    ("getParentFile", "", |vm, a| match parent(&path_text(vm, a.this())?) {
        Some(parent) => new_file(vm, &parent).map(Value::Ref),
        None => Ok(NULL),
    }),
    ("isAbsolute", "", |vm, a| Ok(Value::of(path_text(vm, a.this())?.starts_with('/')))),
    ("exists", "", exists),
    ("canRead", "", exists),
    ("canWrite", "", |vm, a| Ok(Value::of(vm.may_write(&path_text(vm, a.this())?)))),
    ("isHidden", "", no),
    ("isFile", "", |vm, a| is_kind(vm, a, false)),
    ("isDirectory", "", |vm, a| is_kind(vm, a, true)),
    ("length", "", |vm, a| {
        let path = path_text(vm, a.this())?;
        Ok(Value::Long(match vm.stat_file(&path) {
            Some(EntryKind::File { size }) => size as i64,
            Some(EntryKind::Directory) | None => 0,
        }))
    }),
    ("lastModified", "", |vm, a| Ok(Value::Long(if exists(vm, a)? == Value::Int(1) { crate::vm::EPOCH_MS } else { 0 }))),
    ("setLastModified", "", yes),
    ("setReadOnly", "", yes),
    ("list", "", |vm, a| match listed(vm, a)? {
        Some(names) => strings(vm, &names).map(Value::Ref),
        None => Ok(NULL),
    }),
    ("listFiles", "", |vm, a| {
        let Some(names) = listed(vm, a)? else { return Ok(NULL) };
        let path = path_text(vm, a.this())?;
        let mut files = Vec::with_capacity(names.len());
        for name in names {
            files.push(new_file(vm, &format!("{path}/{name}"))?);
        }
        object_array(vm, "java/io/File", files).map(Value::Ref)
    }),
    ("mkdir", "", |vm, a| {
        let path = path_text(vm, a.this())?;
        vm.make_directory(&path, false).map(Value::of)
    }),
    ("mkdirs", "", |vm, a| {
        let path = path_text(vm, a.this())?;
        vm.make_directory(&path, true).map(Value::of)
    }),
    ("delete", "", |vm, a| {
        let path = path_text(vm, a.this())?;
        vm.delete_file(&path).map(Value::of)
    }),
    ("deleteOnExit", "", nothing),
    ("createNewFile", "", |vm, a| {
        let path = path_text(vm, a.this())?;
        if vm.stat_file(&path).is_some() {
            return Ok(Value::Int(0));
        }
        match vm.write_file(&path, &[]) {
            Err(Flow::Raise(Exc::FileNotFound, message)) => raise(Exc::Io, message),
            other => other.map(|()| Value::Int(1)),
        }
    }),
    ("renameTo", "", |vm, a| {
        let (from, to) = (path_text(vm, a.this())?, path_text(vm, a.at(1))?);
        vm.rename_file(&from, &to).map(Value::of)
    }),
    ("equals", "", |vm, a| {
        Ok(Value::of(match (vm.payload(a.this())?, vm.payload(a.at(1))) {
            (Payload::Path(x), Ok(Payload::Path(y))) => x == y,
            _ => false,
        }))
    }),
    ("hashCode", "", |vm, a| Ok(Value::Int(super::lang::text_hash(&units_of(&path_text(vm, a.this())?)) ^ 1_234_321))),
    ("compareTo", "", |vm, a| Ok(Value::Int(path_text(vm, a.this())?.cmp(&path_text(vm, a.at(1))?) as i32))),
    ("toURL", "", |vm, a| {
        let path = path_text(vm, a.this())?;
        let slash = if vm.stat_file(&path) == Some(EntryKind::Directory) { "/" } else { "" };
        let text = vm.string(&format!("file:{}{slash}", vm.absolute(&path)))?;
        vm.make("java/net/URL", &[("text", text)]).map(Value::Ref)
    }),
];

// ----- archives -----

fn jar_fault(name: &str, fault: JarFault) -> Flow {
    match fault {
        JarFault::File(_) => Flow::Raise(Exc::Io, name.to_string()),
        JarFault::Limit(which) => which.into(),
    }
}

/// Opens the archive at a path. JARs of the disc are opened once.
pub(super) fn open_archive(vm: &mut Vm, path: &str) -> Outcome<Rc<Jar>> {
    let path = vm.absolute(path);
    let stem = path.strip_prefix("/disc/BDMV/JAR/").and_then(|name| name.strip_suffix(".jar")).filter(|stem| !stem.contains('/'));
    if let Some(stem) = stem {
        let stem = stem.to_string();
        return match vm.open_jar(&stem)? {
            Some(jar) => Ok(jar),
            None => raise(Exc::FileNotFound, path),
        };
    }
    let data = vm.read_file(&path)?;
    index_archive(vm, data, &path)
}

/// Reads the list of an archive that is not one of the disc's.
fn index_archive(vm: &mut Vm, data: Rc<[u8]>, name: &str) -> Outcome<Rc<Jar>> {
    let jar = Jar::open(data, &vm.limits).map_err(|fault| jar_fault(name, fault))?;
    vm.charge(usize::try_from(jar.bytes() / 64).unwrap_or(usize::MAX));
    vm.heap.grow_shared(jar.bytes() as u64, &vm.limits)?;
    Ok(Rc::new(jar))
}

fn archive(vm: &Vm, r: Ref) -> Outcome<Rc<Jar>> {
    match vm.payload(r)? {
        Payload::Archive(jar) => Ok(jar.clone()),
        _ => raise(Exc::IllegalState, "zip file closed"),
    }
}

/// A whole archive entry, class files excepted.
pub(super) fn entry_data(vm: &mut Vm, jar: &Rc<Jar>, name: &str) -> Outcome<Option<Rc<[u8]>>> {
    if name.ends_with(".class") {
        return Ok(None);
    }
    match vm.unpack(jar, "", name) {
        Ok(data) => Ok(data.map(Into::into)),
        Err(Flow::Fail(error)) if !matches!(*error, crate::error::BdjError::Limit { .. }) => raise(Exc::Io, name),
        Err(flow) => Err(flow),
    }
}

fn new_entry(vm: &mut Vm, class: &str, jar: &Jar, name: &str) -> Outcome<Ref> {
    let size = Value::Long(jar.size(name).unwrap_or(0) as i64);
    let name = vm.string(name)?;
    vm.make(class, &[("name", name), ("size", size)])
}

fn find_entry(vm: &mut Vm, a: &[Value], class: &str) -> Outcome {
    let jar = archive(vm, a.this())?;
    let name = vm.text(a.at(1))?;
    match [name.clone(), format!("{name}/")].iter().find(|name| jar.size(name).is_some()) {
        Some(name) => new_entry(vm, class, &jar, name).map(Value::Ref),
        None => Ok(NULL),
    }
}

fn all_entries(vm: &mut Vm, jar: &Rc<Jar>, class: &str) -> Outcome {
    let names: Vec<String> = jar.names("").map(str::to_string).collect();
    vm.charge(names.len() * 8);
    let mut entries = Vec::with_capacity(names.len());
    for name in &names {
        entries.push(new_entry(vm, class, jar, name)?);
    }
    super::util::cursor(vm, CursorSource::Fixed(entries), 0)
}

/// Unpacks a whole compressed stream, whose size the entry limit bounds.
fn inflate(vm: &mut Vm, data: &[u8], zlib: bool) -> Outcome<Vec<u8>> {
    let room = vm.limits.heap_bytes.saturating_sub(vm.heap.bytes());
    let limit = usize::try_from(vm.limits.jar_entry_bytes.min(room)).unwrap_or(usize::MAX);
    let unpacked = if zlib {
        miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(data, limit)
    } else {
        miniz_oxide::inflate::decompress_to_vec_with_limit(data, limit)
    };
    match unpacked {
        Ok(data) => {
            vm.charge(data.len() / 64);
            vm.grow(data.len())?;
            Ok(data)
        }
        Err(error) if error.status == miniz_oxide::inflate::TINFLStatus::HasMoreOutput => {
            Err(if room < vm.limits.jar_entry_bytes { LimitKind::HeapBytes } else { LimitKind::JarEntryBytes }.into())
        }
        Err(_) => raise(Exc::Io, "bad compressed data"),
    }
}

/// The compressed part of a gzip file.
fn gzip_body(data: &[u8]) -> Option<&[u8]> {
    let [0x1f, 0x8b, 8, flags, _, _, _, _, _, _, rest @ ..] = data else { return None };
    let mut rest = rest;
    if flags & 4 != 0 {
        let [low, high, tail @ ..] = rest else { return None };
        rest = tail.get(usize::from(u16::from_le_bytes([*low, *high]))..)?;
    }
    for flag in [8, 16] {
        if flags & flag != 0 {
            rest = rest.get(rest.iter().position(|byte| *byte == 0)? + 1..)?;
        }
    }
    if flags & 2 != 0 { rest.get(2..) } else { Some(rest) }
}

fn next_entry(vm: &mut Vm, a: &[Value]) -> Outcome {
    let entries = vm.field_ref(a.this(), "entries");
    let jar = archive(vm, a.this())?;
    if entries.is_null() || vm.call(entries, "hasNext", "()Z", &[])? != Value::Int(1) {
        vm.set_field(a.this(), "current", NULL);
        return Ok(NULL);
    }
    let entry = vm.call(entries, "next", "()Ljava/lang/Object;", &[])?;
    let Value::Ref(r) = entry else { return Ok(NULL) };
    let name = vm.text(vm.field_ref(r, "name"))?;
    let data = entry_data(vm, &jar, &name)?.unwrap_or_default();
    let stream = input_stream(vm, data)?;
    vm.set_field(a.this(), "current", Value::Ref(stream));
    Ok(entry)
}

const ENTRY_CLASS: &str = "java/util/jar/JarEntry";

pub(super) const NATIVES: Natives = &[
    ("java/io/InputStream", INPUT),
    (
        "java/io/ByteArrayInputStream",
        &[("<init>", "", |vm, a| {
            let data = if a.len() > 2 {
                let length = vm.payload(a.at(1))?.array_length().unwrap_or(0) as i32;
                bytes_of(vm, a.at(1), a.int(2), a.int(3).min(length.saturating_sub(a.int(2))))?
            } else {
                all_bytes(vm, a.at(1))?
            };
            vm.grow(data.len())?;
            *vm.payload_mut(a.this())? = Payload::Input { data: data.into(), at: 0, mark: 0 };
            Ok(Value::Nothing)
        })],
    ),
    ("java/io/FileInputStream", &[("<init>", "", open_input)]),
    (
        "java/io/FilterInputStream",
        &[("<init>", "", |vm, a| {
            *vm.payload_mut(a.this())? = Payload::Wrapped(a.at(1));
            Ok(Value::Nothing)
        })],
    ),
    ("java/io/DataInputStream", DATA_INPUT),
    ("java/io/ObjectInputStream", &[("<init>", "", wrap_first)]),
    ("java/io/ObjectInputStream", DATA_INPUT),
    ("java/io/OutputStream", OUTPUT),
    (
        "java/io/ByteArrayOutputStream",
        &[
            ("<init>", "", nothing),
            ("toByteArray", "", |vm, a| {
                let Payload::Output { data, .. } = vm.payload(a.this())? else { return Ok(NULL) };
                let data = data.clone();
                byte_array(vm, &data).map(Value::Ref)
            }),
            ("size", "", |vm, a| Ok(Value::Int(if let Payload::Output { data, .. } = vm.payload(a.this())? { data.len() as i32 } else { 0 }))),
            ("reset", "", |vm, a| {
                if let Payload::Output { data, .. } = vm.payload_mut(a.this())? {
                    data.clear();
                }
                Ok(Value::Nothing)
            }),
            ("toString", "", |vm, a| {
                let encoding = if a.at(1).is_null() { Encoding::Latin } else { encoding(&vm.text(a.at(1))?)? };
                let Payload::Output { data, .. } = vm.payload(a.this())? else { return Ok(NULL) };
                let units = decode_text(data, encoding);
                vm.string_of(units).map(Value::Ref)
            }),
            ("writeTo", "", |vm, a| {
                let Payload::Output { data, .. } = vm.payload(a.this())? else { return Ok(Value::Nothing) };
                let data = data.clone();
                write_through(vm, a.at(1), &data)
            }),
        ],
    ),
    (
        "java/io/FileOutputStream",
        &[("<init>", "", |vm, a| {
            let path = path_text(vm, a.at(1))?;
            let state = output_file(vm, &path, a.flag(2))?;
            *vm.payload_mut(a.this())? = state;
            Ok(Value::Nothing)
        })],
    ),
    (
        "java/io/FilterOutputStream",
        &[("<init>", "", |vm, a| {
            *vm.payload_mut(a.this())? = Payload::Wrapped(a.at(1));
            Ok(Value::Nothing)
        })],
    ),
    ("java/io/DataOutputStream", DATA_OUTPUT),
    ("java/io/ObjectOutputStream", &[("<init>", "", wrap_first)]),
    ("java/io/ObjectOutputStream", DATA_OUTPUT),
    ("java/io/PrintStream", &PRINT),
    ("java/io/PrintStream", &PRINT_LINE),
    ("java/io/PrintStream", &[("checkError", "", no)]),
    (
        "java/io/RandomAccessFile",
        &[
            ("<init>", "", open_random),
            ("read", "()", read_one),
            ("read", "([B", read_array),
            ("write", "(I)", |vm, a| write_bytes(vm, a.this(), &[a.int(1) as u8])),
            ("write", "([B", write_array),
            ("seek", "", |vm, a| {
                let Ok(at) = usize::try_from(a.long(1)) else { return raise(Exc::Io, "negative position") };
                random_file(vm, a.this())?.at = at;
                Ok(Value::Nothing)
            }),
            ("getFilePointer", "", |vm, a| Ok(Value::Long(random_file(vm, a.this())?.at as i64))),
            ("length", "", |vm, a| Ok(Value::Long(random_file(vm, a.this())?.data.len() as i64))),
            ("setLength", "", |vm, a| {
                let size = usize::try_from(a.long(1)).unwrap_or(0);
                if size as u64 > vm.limits.file_bytes {
                    return Err(LimitKind::FileBytes.into());
                }
                let more = size.saturating_sub(random_file(vm, a.this())?.data.len());
                vm.charge(more / 16);
                vm.grow(more)?;
                let file = random_file(vm, a.this())?;
                file.data.resize(size, 0);
                file.at = file.at.min(size);
                Ok(Value::Nothing)
            }),
            ("close", "", close),
        ],
    ),
    ("java/io/RandomAccessFile", DATA_INPUT),
    ("java/io/RandomAccessFile", DATA_OUTPUT),
    ("java/io/Reader", READER),
    (
        "java/io/InputStreamReader",
        &[("<init>", "", |vm, a| {
            let encoding = if a.at(2).is_null() { Encoding::Latin } else { encoding(&vm.text(a.at(2))?)? };
            let data = drain(vm, a.at(1))?;
            set_characters(vm, a.this(), decode_text(&data, encoding))
        })],
    ),
    (
        "java/io/FileReader",
        &[("<init>", "", |vm, a| {
            let path = path_text(vm, a.at(1))?;
            let data = vm.read_file(&path)?;
            set_characters(vm, a.this(), decode_text(&data, Encoding::Latin))
        })],
    ),
    ("java/io/BufferedReader", &[("<init>", "", wrap_first)]),
    (
        "java/io/StringReader",
        &[("<init>", "", |vm, a| {
            let units = vm.units(a.at(1))?.to_vec();
            set_characters(vm, a.this(), units)
        })],
    ),
    (
        "java/io/CharArrayReader",
        &[("<init>", "", |vm, a| {
            let units = argument_text(vm, a.value(1), '[')?.to_vec();
            set_characters(vm, a.this(), units)
        })],
    ),
    ("java/io/Writer", WRITER),
    (
        "java/io/StringWriter",
        &[
            ("<init>", "", nothing),
            ("toString", "", |vm, a| {
                let units = vm.units(a.this())?;
                vm.string_of(units).map(Value::Ref)
            }),
            ("getBuffer", "", |vm, a| {
                let units = vm.units(a.this())?.to_vec();
                vm.make_with("java/lang/StringBuffer", Payload::Buffer(units)).map(Value::Ref)
            }),
        ],
    ),
    (
        "java/io/CharArrayWriter",
        &[
            ("<init>", "", nothing),
            ("toString", "", |vm, a| {
                let units = vm.units(a.this())?;
                vm.string_of(units).map(Value::Ref)
            }),
        ],
    ),
    (
        "java/io/OutputStreamWriter",
        &[("<init>", "", |vm, a| {
            let encoding = if a.at(2).is_null() { Encoding::Latin } else { encoding(&vm.text(a.at(2))?)? };
            vm.set_field(a.this(), "utf8", Value::of(encoding == Encoding::Utf8));
            wrap(vm, a.this(), a.at(1))
        })],
    ),
    ("java/io/FileWriter", &[("<init>", "", open_writer)]),
    ("java/io/BufferedWriter", &[("<init>", "", wrap_first)]),
    ("java/io/PrintWriter", &[("<init>", "", wrap_first), ("checkError", "", no)]),
    ("java/io/PrintWriter", &PRINT),
    ("java/io/PrintWriter", &PRINT_LINE),
    ("java/io/File", FILE),
    (
        "java/util/zip/ZipFile",
        &[
            ("<init>", "", |vm, a| {
                let path = path_text(vm, a.at(1))?;
                let jar = open_archive(vm, &path)?;
                *vm.payload_mut(a.this())? = Payload::Archive(jar);
                Ok(Value::Nothing)
            }),
            ("entries", "", |vm, a| {
                let jar = archive(vm, a.this())?;
                all_entries(vm, &jar, ENTRY_CLASS)
            }),
            ("size", "", |vm, a| Ok(Value::Int(archive(vm, a.this())?.names("").count() as i32))),
            ("getEntry", "", |vm, a| find_entry(vm, a, ENTRY_CLASS)),
            ("getInputStream", "", |vm, a| {
                let jar = archive(vm, a.this())?;
                let name = vm.text(vm.field_ref(a.at(1), "name"))?;
                match entry_data(vm, &jar, &name)? {
                    Some(data) => input_stream(vm, data).map(Value::Ref),
                    None => Ok(NULL),
                }
            }),
            ("close", "", nothing),
        ],
    ),
    ("java/util/jar/JarFile", &[("getJarEntry", "", |vm, a| find_entry(vm, a, ENTRY_CLASS)), ("getManifest", "", super::null)]),
    (
        "java/util/zip/ZipEntry",
        &[
            ("<init>", "", |vm, a| {
                let is_text = matches!(vm.payload(a.at(1))?, Payload::Text(_));
                let name = if is_text { a.value(1) } else { vm.field(a.at(1), "name") };
                vm.set_field(a.this(), "name", name);
                Ok(Value::Nothing)
            }),
            ("getName", "", |vm, a| Ok(vm.field(a.this(), "name"))),
            ("toString", "", |vm, a| Ok(vm.field(a.this(), "name"))),
            ("getSize", "", |vm, a| Ok(vm.field(a.this(), "size"))),
            ("isDirectory", "", |vm, a| Ok(Value::of(vm.text(vm.field_ref(a.this(), "name"))?.ends_with('/')))),
        ],
    ),
    (
        "java/util/zip/ZipInputStream",
        &[
            ("<init>", "", |vm, a| {
                let data = drain(vm, a.at(1))?;
                let jar = index_archive(vm, data.into(), "zip")?;
                let entries = all_entries(vm, &jar, ENTRY_CLASS)?;
                *vm.payload_mut(a.this())? = Payload::Archive(jar);
                vm.set_field(a.this(), "entries", entries);
                Ok(Value::Nothing)
            }),
            ("getNextEntry", "", next_entry),
            ("closeEntry", "", |vm, a| {
                vm.set_field(a.this(), "current", NULL);
                Ok(Value::Nothing)
            }),
        ],
    ),
    (
        "java/util/zip/GZIPInputStream",
        &[("<init>", "", |vm, a| {
            let data = drain(vm, a.at(1))?;
            let Some(body) = gzip_body(&data) else { return raise(Exc::Io, "not in GZIP format") };
            let data = inflate(vm, body, false)?;
            *vm.payload_mut(a.this())? = Payload::Input { data: data.into(), at: 0, mark: 0 };
            Ok(Value::Nothing)
        })],
    ),
    (
        "java/util/zip/InflaterInputStream",
        &[("<init>", "", |vm, a| {
            let data = drain(vm, a.at(1))?;
            let data = inflate(vm, &data, true)?;
            *vm.payload_mut(a.this())? = Payload::Input { data: data.into(), at: 0, mark: 0 };
            Ok(Value::Nothing)
        })],
    ),
    (
        "java/util/zip/CRC32",
        &[
            ("update", "(I)", |vm, a| update_crc(vm, a.this(), &[a.int(1) as u8])),
            ("update", "", |vm, a| {
                let data = if a.len() > 2 { bytes_of(vm, a.at(1), a.int(2), a.int(3))? } else { all_bytes(vm, a.at(1))? };
                update_crc(vm, a.this(), &data)
            }),
            ("getValue", "", |vm, a| Ok(vm.field(a.this(), "value"))),
            ("reset", "", |vm, a| {
                vm.set_field(a.this(), "value", Value::Long(0));
                Ok(Value::Nothing)
            }),
        ],
    ),
];

fn update_crc(vm: &mut Vm, r: Ref, data: &[u8]) -> Outcome {
    vm.charge(data.len());
    let mut crc = !(vm.field_long(r, "value") as u32);
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 { crc >> 1 ^ 0xedb8_8320 } else { crc >> 1 };
        }
    }
    vm.set_field(r, "value", Value::Long(i64::from(!crc)));
    Ok(Value::Nothing)
}

pub(super) const STATICS: Statics = &[(
    "java/io/File",
    &[
        ("separator", |vm, _| vm.string("/")),
        ("separatorChar", |_, _| Ok(Value::Int(0x2f))),
        ("pathSeparator", |vm, _| vm.string(":")),
        ("pathSeparatorChar", |_, _| Ok(Value::Int(0x3a))),
    ],
)];
