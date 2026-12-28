//! `String`, `StringBuffer`, number text and the `java.text` formats.

use super::lang::{append as append_units, boxed, bytes_of, hash_of, is_space, lower, same, span, units_of, upper, value_text};
use super::{Natives, nothing};
use crate::classfile::Kind;
use crate::vm::Vm;
use crate::vm::flow::{Exc, Outcome, raise};
use crate::vm::heap::Payload;
use crate::vm::value::{Arguments, NULL, Ref, Value};
use std::rc::Rc;

/// A decimal as Java writes it, from the shortest digits in `d.ddde±n` form.
pub(super) fn decimal(scientific: &str, is_finite: bool) -> String {
    if !is_finite {
        return match scientific {
            "inf" => "Infinity".to_string(),
            "-inf" => "-Infinity".to_string(),
            _ => "NaN".to_string(),
        };
    }
    let (sign, rest) = scientific.strip_prefix('-').map(|rest| ("-", rest)).unwrap_or(("", scientific));
    let (mantissa, exponent) = rest.split_once('e').unwrap_or((rest, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    if digits == "0" {
        return format!("{sign}0.0");
    }
    let split = |at: usize| {
        let whole: String = digits.chars().chain(std::iter::repeat('0')).take(at).collect();
        let part: String = digits.chars().skip(at).collect();
        format!("{whole}.{}", if part.is_empty() { "0" } else { &part })
    };
    match exponent {
        0..=6 => format!("{sign}{}", split(exponent as usize + 1)),
        -3..=-1 => format!("{sign}0.{}{digits}", "0".repeat((-exponent - 1) as usize)),
        _ => format!("{sign}{}E{exponent}", split(1)),
    }
}

pub(super) fn parse_decimal(text: &str) -> Option<f64> {
    let text = text.trim();
    let text = text.strip_suffix(['f', 'F', 'd', 'D']).unwrap_or(text);
    match text {
        "NaN" => Some(f64::NAN),
        "Infinity" | "+Infinity" => Some(f64::INFINITY),
        "-Infinity" => Some(f64::NEG_INFINITY),
        _ if text.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-')) => text.parse().ok(),
        _ => None,
    }
}

pub(super) fn parse_integer(units: &[u16], radix: i32) -> Option<i64> {
    let text = String::from_utf16(units).ok()?;
    let radix = u32::try_from(radix).ok().filter(|radix| (2..=36).contains(radix))?;
    if text.starts_with('+') {
        return None;
    }
    i64::from_str_radix(&text, radix).ok()
}

pub(super) fn integer_text(value: i64, radix: i32) -> String {
    let radix = u64::try_from(radix).ok().filter(|radix| (2..=36).contains(radix)).unwrap_or(10);
    let mut rest = value.unsigned_abs();
    let mut digits = Vec::new();
    loop {
        digits.push(char::from_digit((rest % radix) as u32, radix as u32).unwrap_or('0'));
        rest /= radix;
        if rest == 0 {
            break;
        }
    }
    if value < 0 {
        digits.push('-');
    }
    digits.iter().rev().collect()
}

// ----- encodings -----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Encoding {
    Latin,
    Ascii,
    Utf8,
    Utf16 { big: bool, marked: bool },
}

pub(super) fn encoding(name: &str) -> Outcome<Encoding> {
    let plain: String = name.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_uppercase()).collect();
    match plain.as_str() {
        "ISO88591" | "88591" | "LATIN1" | "ISO885915" | "CP1252" | "WINDOWS1252" => Ok(Encoding::Latin),
        "ASCII" | "USASCII" => Ok(Encoding::Ascii),
        "UTF8" => Ok(Encoding::Utf8),
        "UTF16BE" | "UNICODEBIGUNMARKED" => Ok(Encoding::Utf16 { big: true, marked: false }),
        "UTF16LE" | "UNICODELITTLEUNMARKED" => Ok(Encoding::Utf16 { big: false, marked: false }),
        "UTF16" | "UNICODE" => Ok(Encoding::Utf16 { big: true, marked: true }),
        _ => raise(Exc::UnsupportedEncoding, name),
    }
}

pub(super) fn decode_text(data: &[u8], encoding: Encoding) -> Vec<u16> {
    match encoding {
        Encoding::Latin => data.iter().map(|byte| u16::from(*byte)).collect(),
        Encoding::Ascii => data.iter().map(|byte| if *byte < 0x80 { u16::from(*byte) } else { 0xfffd }).collect(),
        Encoding::Utf8 => String::from_utf8_lossy(data).encode_utf16().collect(),
        Encoding::Utf16 { big, marked } => {
            let (big, data) = match data {
                [0xfe, 0xff, rest @ ..] if marked => (true, rest),
                [0xff, 0xfe, rest @ ..] if marked => (false, rest),
                _ => (big, data),
            };
            data.as_chunks::<2>().0.iter().map(|pair| if big { u16::from_be_bytes(*pair) } else { u16::from_le_bytes(*pair) }).collect()
        }
    }
}

pub(super) fn encode_text(units: &[u16], encoding: Encoding) -> Vec<u8> {
    match encoding {
        Encoding::Latin => units.iter().map(|unit| u8::try_from(*unit).unwrap_or(b'?')).collect(),
        Encoding::Ascii => units.iter().map(|unit| if *unit < 0x80 { *unit as u8 } else { b'?' }).collect(),
        Encoding::Utf8 => String::from_utf16_lossy(units).into_bytes(),
        Encoding::Utf16 { big, marked } => {
            let mark = if marked { &[0xfeff][..] } else { &[] };
            mark.iter().chain(units).flat_map(|unit| if big { unit.to_be_bytes() } else { unit.to_le_bytes() }).collect()
        }
    }
}

fn named_encoding(vm: &Vm, name: Ref) -> Outcome<Encoding> {
    if name.is_null() {
        return raise(Exc::NullPointer, "");
    }
    encoding(&vm.text(name)?)
}

// ----- String -----

/// A string a call needs; `null` throws.
fn wanted(vm: &Vm, r: Ref) -> Outcome<Rc<[u16]>> {
    if r.is_null() { raise(Exc::NullPointer, "") } else { vm.units(r) }
}

fn set_text(vm: &mut Vm, r: Ref, units: Vec<u16>) -> Outcome {
    if units.len() > vm.limits.string_units {
        return Err(crate::limits::LimitKind::StringUnits.into());
    }
    vm.grow(units.len() * 2)?;
    *vm.payload_mut(r)? = Payload::Text(units.into());
    Ok(Value::Nothing)
}

fn part(vm: &mut Vm, units: &[u16], from: i32, to: i32) -> Outcome {
    match (usize::try_from(from), usize::try_from(to)) {
        (Ok(from), Ok(to)) if from <= to && to <= units.len() => vm.string_of(units.get(from..to).unwrap_or_default()).map(Value::Ref),
        _ => raise(Exc::StringIndex, format!("{from}, {to}")),
    }
}

fn find(vm: &mut Vm, text: &[u16], wanted: &[u16], from: i32) -> i32 {
    let from = usize::try_from(from).unwrap_or(0);
    vm.charge((text.len() + wanted.len()) / 8);
    if wanted.is_empty() {
        return from.min(text.len()) as i32;
    }
    occurrence(text.get(from..).unwrap_or_default(), wanted, false).map(|at| (from + at) as i32).unwrap_or(-1)
}

/// Where text first, or last, has other text in it. It looks at each
/// character once, however much of the text nearly matches.
fn occurrence(text: &[u16], wanted: &[u16], last: bool) -> Option<usize> {
    if wanted.is_empty() || wanted.len() > text.len() {
        return None;
    }
    // For each start of `wanted`, how long a shorter start also ends there.
    let mut back: Vec<u32> = Vec::new();
    let step = |back: &[u32], mut matched: usize, unit: u16| {
        while matched > 0 && wanted.get(matched) != Some(&unit) {
            matched = back.get(matched - 1).map(|shorter| *shorter as usize).unwrap_or(0);
        }
        matched + usize::from(wanted.get(matched) == Some(&unit))
    };
    let mut matched = 0;
    for (at, unit) in wanted.iter().enumerate() {
        if at > 0 {
            matched = step(&back, matched, *unit);
        }
        back.push(matched as u32);
    }
    let (mut matched, mut found) = (0, None);
    for (at, unit) in text.iter().enumerate() {
        matched = step(&back, matched, *unit);
        if matched == wanted.len() {
            found = Some(at + 1 - matched);
            if !last {
                break;
            }
        }
    }
    found
}

fn find_last(vm: &mut Vm, text: &[u16], wanted: &[u16], from: i32) -> i32 {
    vm.charge((text.len() + wanted.len()) / 8);
    let Ok(from) = usize::try_from(from) else { return -1 };
    if wanted.is_empty() {
        return from.min(text.len()) as i32;
    }
    let end = from.saturating_add(wanted.len()).min(text.len());
    occurrence(text.get(..end).unwrap_or_default(), wanted, true).map(|at| at as i32).unwrap_or(-1)
}

/// What `indexOf` looks for: a character or a string.
fn sought(vm: &Vm, value: Value) -> Outcome<Vec<u16>> {
    match value {
        Value::Int(unit) => Ok(vec![unit as u16]),
        Value::Ref(r) => Ok(wanted(vm, r)?.to_vec()),
        _ => Ok(Vec::new()),
    }
}

fn region(vm: &mut Vm, a: &[Value], fold: bool, base: usize) -> Outcome {
    let (text, other) = (vm.units(a.this())?, wanted(vm, a.at(base + 1))?);
    let slice = |units: &[u16], from: i32, length: i32| units.get(span(units.len(), from, length, Exc::StringIndex).ok()?).map(<[u16]>::to_vec);
    let length = a.int(base + 3);
    if length <= 0 {
        return Ok(Value::of(a.int(base) >= 0 && a.int(base + 2) >= 0));
    }
    vm.charge(text.len().min(length as usize) / 16);
    let (left, right) = (slice(&text, a.int(base), length), slice(&other, a.int(base + 2), length));
    Ok(Value::of(match (left, right) {
        (Some(left), Some(right)) => left.iter().zip(&right).all(|(x, y)| x == y || (fold && lower(*x) == lower(*y))),
        _ => false,
    }))
}

fn fold_equal(left: &[u16], right: &[u16]) -> bool {
    left.len() == right.len() && left.iter().zip(right).all(|(x, y)| x == y || lower(*x) == lower(*y))
}

fn compare(left: &[u16], right: &[u16]) -> i32 {
    match left.iter().zip(right).find(|(x, y)| x != y) {
        Some((x, y)) => i32::from(*x) - i32::from(*y),
        None => left.len() as i32 - right.len() as i32,
    }
}

/// The text of one argument of `valueOf`, `append`, `insert` or `print`,
/// by the type its descriptor names.
pub(super) fn argument_text(vm: &mut Vm, value: Value, letter: char) -> Outcome<Rc<[u16]>> {
    Ok(match (letter, value) {
        ('C', Value::Int(unit)) => Rc::from([unit as u16]),
        ('Z', Value::Int(flag)) => units_of(if flag != 0 { "true" } else { "false" }).into(),
        ('[', Value::Ref(array)) => match vm.payload(array)? {
            Payload::Chars(units) => units.as_slice().into(),
            _ => vm.display(array)?,
        },
        (_, Value::Ref(r)) => vm.display(r)?,
        (_, value) => units_of(&value_text(value)).into(),
    })
}

/// Builds the bodies of a method that exists for every printable type.
macro_rules! by_type {
    ($name:literal, $body:ident) => {
        [
            ($name, "(C", |vm, a| $body(vm, a, 'C')),
            ($name, "(Z", |vm, a| $body(vm, a, 'Z')),
            ($name, "([CII", |vm, a| $body(vm, a, '#')),
            ($name, "([C", |vm, a| $body(vm, a, '[')),
            ($name, "", |vm, a| $body(vm, a, 'L')),
        ]
    };
}
pub(super) use by_type;

/// The characters of a `(char[], int, int)` call or one printable value.
pub(super) fn printed(vm: &mut Vm, a: &[Value], at: usize, letter: char) -> Outcome<Rc<[u16]>> {
    if letter != '#' {
        return argument_text(vm, a.value(at), letter);
    }
    let Payload::Chars(units) = vm.payload(a.at(at))? else { return raise(Exc::ClassCast, "not a char array") };
    let span = span(units.len(), a.int(at + 1), a.int(at + 2), Exc::StringIndex)?;
    Ok(units.get(span).unwrap_or_default().into())
}

fn value_of(vm: &mut Vm, a: &[Value], letter: char) -> Outcome {
    let text = printed(vm, a, 0, letter)?;
    vm.string_of(text).map(Value::Ref)
}

const VALUE_OF: [(&str, &str, super::NativeFn); 5] = by_type!("valueOf", value_of);
const APPEND: [(&str, &str, super::NativeFn); 5] = by_type!("append", append);

fn text_from_bytes(vm: &mut Vm, a: &[Value], span: Option<(i32, i32)>, name: Option<usize>) -> Outcome {
    let encoding = match name {
        Some(at) => named_encoding(vm, a.at(at))?,
        None => Encoding::Latin,
    };
    let data = match span {
        Some((offset, count)) => match bytes_of(vm, a.at(1), offset, count) {
            Err(crate::vm::flow::Flow::Raise(Exc::ArrayIndex, text)) => return raise(Exc::StringIndex, text),
            other => other?,
        },
        None => super::lang::all_bytes(vm, a.at(1))?,
    };
    vm.charge(data.len() / 8);
    set_text(vm, a.this(), decode_text(&data, encoding))
}

fn split(vm: &mut Vm, a: &[Value]) -> Outcome {
    // Only plain separators are understood, which is what menus use.
    let (text, separator) = (vm.text(a.this())?, vm.text(a.at(1))?);
    let plain: String = separator.replace('\\', "").chars().filter(|c| !matches!(c, '[' | ']')).collect();
    let mut parts: Vec<&str> = if plain.is_empty() {
        text.char_indices().filter_map(|(at, c)| text.get(at..at + c.len_utf8())).collect()
    } else {
        text.split(plain.as_str()).collect()
    };
    while parts.last().is_some_and(|part| part.is_empty()) && parts.len() > 1 {
        parts.pop();
    }
    vm.work(text.len() / 4)?;
    let mut texts = Vec::new();
    for part in parts {
        texts.extend(match vm.string(part)? {
            Value::Ref(r) => Some(r),
            _ => None,
        });
    }
    super::lang::object_array(vm, "java/lang/String", texts).map(Value::Ref)
}

fn change_case(vm: &mut Vm, r: Ref, change: fn(u16) -> u16) -> Outcome {
    let units: Vec<u16> = vm.units(r)?.iter().map(|unit| change(*unit)).collect();
    vm.string_of(units).map(Value::Ref)
}

fn char_array(vm: &mut Vm, units: &[u16]) -> Outcome {
    let array = vm.new_array(Kind::Char, units.len() as i32)?;
    if let Payload::Chars(place) = vm.payload_mut(array)? {
        place.copy_from_slice(units);
    }
    Ok(Value::Ref(array))
}

fn copy_chars(vm: &mut Vm, a: &[Value]) -> Outcome {
    vm.charge(usize::try_from(a.int(2).saturating_sub(a.int(1))).unwrap_or(0) / 16);
    let units = vm.units(a.this())?;
    let from = span(units.len(), a.int(1), a.int(2).saturating_sub(a.int(1)), Exc::StringIndex)?;
    let Payload::Chars(target) = vm.payload_mut(a.at(3))? else { return raise(Exc::ArrayStore, "") };
    let to = span(target.len(), a.int(4), from.len() as i32, Exc::ArrayIndex)?;
    if let (Some(to), Some(from)) = (target.get_mut(to), units.get(from)) {
        to.copy_from_slice(from);
    }
    Ok(Value::Nothing)
}

fn unit_at(vm: &Vm, r: Ref, at: i32) -> Outcome {
    let found = usize::try_from(at).ok().and_then(|index| match vm.heap.get(r).map(|object| &object.payload) {
        Some(Payload::Text(units)) => units.get(index).copied(),
        Some(Payload::Buffer(units)) => units.get(index).copied(),
        _ => None,
    });
    match found {
        Some(unit) => Ok(Value::Int(i32::from(unit))),
        None => raise(Exc::StringIndex, at.to_string()),
    }
}

fn length(vm: &mut Vm, a: &[Value]) -> Outcome {
    Ok(Value::Int(match vm.payload(a.this())? {
        Payload::Text(units) => units.len() as i32,
        Payload::Buffer(units) => units.len() as i32,
        _ => 0,
    }))
}

fn sub_text(vm: &mut Vm, a: &[Value]) -> Outcome {
    let units = vm.units(a.this())?;
    let to = if a.len() > 2 { a.int(2) } else { units.len() as i32 };
    part(vm, &units, a.int(1), to)
}

// ----- StringBuffer -----

/// Changes a `StringBuffer` and returns it.
fn edit(vm: &mut Vm, a: &[Value], change: impl FnOnce(&mut Vec<u16>) -> Outcome<()>) -> Outcome {
    let limit = vm.limits.string_units;
    let Payload::Buffer(units) = vm.payload_mut(a.this())? else { return raise(Exc::ClassCast, "not a buffer") };
    let before = units.len();
    change(units)?;
    let after = units.len();
    if after > limit {
        return Err(crate::limits::LimitKind::StringUnits.into());
    }
    vm.grow(after.saturating_sub(before) * 2)?;
    vm.charge(after.abs_diff(before) / 16);
    Ok(a.value(0))
}

/// Counts the move of what follows a place in a `StringBuffer`.
fn shift(vm: &mut Vm, r: Ref) -> Outcome<()> {
    let length = if let Payload::Buffer(units) = vm.payload(r)? { units.len() } else { 0 };
    vm.work(length / 64)
}

fn append(vm: &mut Vm, a: &[Value], letter: char) -> Outcome {
    let text = printed(vm, a, 1, letter)?;
    edit(vm, a, |units| {
        units.extend_from_slice(&text);
        Ok(())
    })
}

fn insert(vm: &mut Vm, a: &[Value], letter: char) -> Outcome {
    let text = argument_text(vm, a.value(2), letter)?;
    let at = a.int(1);
    shift(vm, a.this())?;
    edit(vm, a, |units| {
        let at = span(units.len(), at, 0, Exc::StringIndex)?.start;
        units.splice(at..at, text.iter().copied());
        Ok(())
    })
}

/// A range whose end may lie past the text, as in `delete` and `replace`.
fn loose(length: usize, from: i32, to: i32) -> Outcome<std::ops::Range<usize>> {
    let to = to.min(length as i32);
    span(length, from, to.saturating_sub(from), Exc::StringIndex)
}

// ----- formats -----

/// `DecimalFormat` patterns: how many digits a number has at least, whether
/// it is grouped, and the plain text around it.
fn format_number(value: f64, pattern: &str, fraction: Option<usize>) -> String {
    let is_digit = |c: char| matches!(c, '0' | '#' | ',' | '.');
    let pattern = pattern.split(';').next().unwrap_or("");
    let start = pattern.find(is_digit).unwrap_or(pattern.len());
    let end = pattern.rfind(is_digit).map(|at| at + 1).unwrap_or(start);
    let body = pattern.get(start..end).unwrap_or("");
    let (whole, part) = body.split_once('.').unwrap_or((body, ""));
    // No number has more digits before the point.
    let at_least = whole.chars().filter(|c| *c == '0').count().min(309);
    let most = fraction.unwrap_or(part.chars().filter(|c| matches!(c, '0' | '#')).count()).min(32);
    let least = part.chars().filter(|c| *c == '0').count();
    let text = format!("{:.most$}", value.abs());
    let (digits, decimals) = text.split_once('.').unwrap_or((&text, ""));
    let mut digits = format!("{digits:0>at_least$}");
    if let Some(comma) = whole.rfind(',') {
        let size = (whole.len() - comma - 1).max(1);
        let count = digits.len();
        digits = digits.chars().enumerate().flat_map(|(at, c)| (at > 0 && (count - at) % size == 0).then_some(',').into_iter().chain(Some(c))).collect();
    }
    let mut decimals = decimals.to_string();
    while decimals.len() > least && decimals.ends_with('0') {
        decimals.pop();
    }
    let point = if decimals.is_empty() { "" } else { "." };
    let sign = if value < 0.0 { "-" } else { "" };
    format!("{}{sign}{digits}{point}{decimals}{}", pattern.get(..start).unwrap_or(""), pattern.get(end..).unwrap_or(""))
}

fn format(vm: &mut Vm, a: &[Value]) -> Outcome {
    let value = match a.value(1) {
        Value::Long(value) => value as f64,
        Value::Double(value) => value,
        Value::Ref(r) => match vm.call(r, "doubleValue", "()D", &[])? {
            Value::Double(value) => value,
            _ => 0.0,
        },
        _ => 0.0,
    };
    let pattern = vm.field_ref(a.this(), "pattern");
    let pattern = if pattern.is_null() { "#,##0.###".to_string() } else { vm.text(pattern)? };
    let fraction = usize::try_from(vm.field_int(a.this(), "fraction") - 1).ok();
    vm.string(&format_number(value, &pattern, fraction))
}

/// Text with every occurrence of other text in it replaced.
fn replaced(vm: &mut Vm, text: &str, old: &str, new: &str) -> Outcome<Vec<u16>> {
    let new = units_of(new);
    let mut out = Vec::new();
    let mut from = 0;
    vm.charge(text.len() / 8);
    for (at, found) in text.match_indices(old) {
        append_units(vm, &mut out, &units_of(text.get(from..at).unwrap_or("")))?;
        append_units(vm, &mut out, &new)?;
        from = at + found.len();
    }
    append_units(vm, &mut out, &units_of(text.get(from..).unwrap_or("")))?;
    Ok(out)
}

/// `MessageFormat` with plain `{n}` places.
fn format_message(vm: &mut Vm, pattern: &str, arguments: Ref) -> Outcome {
    let items = super::lang::elements(vm, arguments)?;
    let mut out: Vec<u16> = Vec::new();
    let mut rest = pattern;
    while let Some((before, after)) = rest.split_once('{') {
        append_units(vm, &mut out, &units_of(before))?;
        let Some((place, tail)) = after.split_once('}') else {
            rest = after;
            break;
        };
        let index = place.split(',').next().and_then(|index| index.trim().parse::<usize>().ok());
        if let Some(item) = index.and_then(|index| items.get(index)) {
            let shown = vm.display(*item)?;
            append_units(vm, &mut out, &shown)?;
        }
        rest = tail;
    }
    append_units(vm, &mut out, &units_of(rest))?;
    vm.string(&String::from_utf16_lossy(&out).replace("''", "'"))
}

pub(super) const NATIVES: Natives = &[
    ("java/lang/String", &VALUE_OF),
    (
        "java/lang/String",
        &[
            ("<init>", "()", nothing),
            ("<init>", "([B)", |vm, a| text_from_bytes(vm, a, None, None)),
            ("<init>", "([BII)", |vm, a| text_from_bytes(vm, a, Some((a.int(2), a.int(3))), None)),
            ("<init>", "([BIILjava", |vm, a| text_from_bytes(vm, a, Some((a.int(2), a.int(3))), Some(4))),
            ("<init>", "([BLjava", |vm, a| text_from_bytes(vm, a, None, Some(2))),
            ("<init>", "([CII)", |vm, a| {
                let text = printed(vm, a, 1, '#')?;
                set_text(vm, a.this(), text.to_vec())
            }),
            ("<init>", "", |vm, a| {
                if a.at(1).is_null() {
                    return raise(Exc::NullPointer, "");
                }
                let text = argument_text(vm, a.value(1), '[')?;
                set_text(vm, a.this(), text.to_vec())
            }),
            ("copyValueOf", "", |vm, a| value_of(vm, a, if a.len() > 1 { '#' } else { '[' })),
            ("length", "", length),
            ("charAt", "", |vm, a| unit_at(vm, a.this(), a.int(1))),
            ("equals", "", |vm, a| Ok(Value::of(matches!(vm.heap.get(a.at(1)).map(|o| &o.payload), Some(Payload::Text(_))) && same(vm, a.this(), a.at(1))?))),
            ("equalsIgnoreCase", "", |vm, a| {
                if a.at(1).is_null() {
                    return Ok(Value::Int(0));
                }
                let (left, right) = (vm.units(a.this())?, vm.units(a.at(1))?);
                vm.charge(left.len().min(right.len()) / 16);
                Ok(Value::of(fold_equal(&left, &right)))
            }),
            ("hashCode", "", |vm, a| hash_of(vm, a.this()).map(Value::Int)),
            ("toString", "", |_, a| Ok(a.value(0))),
            ("intern", "", |vm, a| {
                let units = vm.units(a.this())?;
                vm.intern_units(units).map(Value::Ref)
            }),
            ("compareTo", "", |vm, a| {
                let (left, right) = (vm.units(a.this())?, wanted(vm, a.at(1))?);
                vm.charge(left.len().min(right.len()) / 16);
                Ok(Value::Int(compare(&left, &right)))
            }),
            ("compareToIgnoreCase", "", |vm, a| {
                let fold = |units: &[u16]| units.iter().map(|unit| lower(*unit)).collect::<Vec<_>>();
                let (left, right) = (fold(&vm.units(a.this())?), fold(&*wanted(vm, a.at(1))?));
                vm.charge((left.len() + right.len()) / 16);
                Ok(Value::Int(compare(&left, &right)))
            }),
            ("indexOf", "", |vm, a| {
                let (text, sought) = (vm.units(a.this())?, sought(vm, a.value(1))?);
                Ok(Value::Int(find(vm, &text, &sought, a.int(2))))
            }),
            ("lastIndexOf", "", |vm, a| {
                let (text, sought) = (vm.units(a.this())?, sought(vm, a.value(1))?);
                Ok(Value::Int(find_last(vm, &text, &sought, if a.len() > 2 { a.int(2) } else { i32::MAX })))
            }),
            ("startsWith", "", |vm, a| {
                let (text, start) = (vm.units(a.this())?, wanted(vm, a.at(1))?);
                vm.charge(start.len() / 16);
                Ok(Value::of(usize::try_from(a.int(2)).ok().and_then(|from| text.get(from..)).is_some_and(|rest| rest.starts_with(&start))))
            }),
            ("endsWith", "", |vm, a| {
                let (text, end) = (vm.units(a.this())?, wanted(vm, a.at(1))?);
                vm.charge(end.len() / 16);
                Ok(Value::of(text.ends_with(&end)))
            }),
            ("regionMatches", "(Z", |vm, a| region(vm, a, a.flag(1), 2)),
            ("regionMatches", "", |vm, a| region(vm, a, false, 1)),
            ("substring", "", sub_text),
            ("subSequence", "", sub_text),
            ("concat", "", |vm, a| {
                let mut text = vm.units(a.this())?.to_vec();
                text.extend_from_slice(&*wanted(vm, a.at(1))?);
                vm.string_of(text).map(Value::Ref)
            }),
            ("replace", "(CC)", |vm, a| {
                let (old, new) = (a.int(1) as u16, a.int(2) as u16);
                let units: Vec<u16> = vm.units(a.this())?.iter().map(|unit| if *unit == old { new } else { *unit }).collect();
                vm.string_of(units).map(Value::Ref)
            }),
            ("replaceAll", "", |vm, a| {
                let (text, old, new) = (vm.text(a.this())?, vm.text(a.at(1))?.replace('\\', ""), vm.text(a.at(2))?);
                let text = replaced(vm, &text, &old, &new)?;
                vm.string_of(text).map(Value::Ref)
            }),
            ("split", "", split),
            ("toLowerCase", "", |vm, a| change_case(vm, a.this(), lower)),
            ("toUpperCase", "", |vm, a| change_case(vm, a.this(), upper)),
            ("trim", "", |vm, a| {
                let units = vm.units(a.this())?;
                vm.charge(units.len() / 16);
                let start = units.iter().position(|unit| *unit > 32).unwrap_or(units.len());
                let end = units.iter().rposition(|unit| *unit > 32).map(|at| at + 1).unwrap_or(start);
                vm.string_of(units.get(start..end).unwrap_or_default()).map(Value::Ref)
            }),
            ("toCharArray", "", |vm, a| {
                let units = vm.units(a.this())?;
                char_array(vm, &units)
            }),
            ("getChars", "", copy_chars),
            ("getBytes", "()", |vm, a| {
                let data = encode_text(&vm.units(a.this())?, Encoding::Latin);
                super::lang::byte_array(vm, &data).map(Value::Ref)
            }),
            ("getBytes", "(Ljava", |vm, a| {
                let encoding = named_encoding(vm, a.at(1))?;
                let data = encode_text(&vm.units(a.this())?, encoding);
                super::lang::byte_array(vm, &data).map(Value::Ref)
            }),
        ],
    ),
    ("java/lang/StringBuffer", &APPEND),
    (
        "java/lang/StringBuffer",
        &[
            ("<init>", "()", nothing),
            ("<init>", "(I)", |_, a| if a.int(1) < 0 { raise(Exc::NegativeArraySize, "") } else { Ok(Value::Nothing) }),
            ("<init>", "", |vm, a| {
                let text = wanted(vm, a.at(1))?;
                edit(vm, a, |units| {
                    units.extend_from_slice(&text);
                    Ok(())
                })?;
                Ok(Value::Nothing)
            }),
            ("insert", "(IC", |vm, a| insert(vm, a, 'C')),
            ("insert", "(IZ", |vm, a| insert(vm, a, 'Z')),
            ("insert", "(I[C)", |vm, a| insert(vm, a, '[')),
            ("insert", "", |vm, a| insert(vm, a, 'L')),
            ("length", "", length),
            ("capacity", "", length),
            ("ensureCapacity", "", nothing),
            ("setLength", "", |vm, a| {
                let Ok(size) = usize::try_from(a.int(1)) else { return raise(Exc::StringIndex, "") };
                if size > vm.limits.string_units {
                    return Err(crate::limits::LimitKind::StringUnits.into());
                }
                edit(vm, a, |units| {
                    units.resize(size, 0);
                    Ok(())
                })?;
                Ok(Value::Nothing)
            }),
            ("charAt", "", |vm, a| unit_at(vm, a.this(), a.int(1))),
            ("setCharAt", "", |vm, a| {
                edit(vm, a, |units| match usize::try_from(a.int(1)).ok().and_then(|at| units.get_mut(at)) {
                    Some(place) => {
                        *place = a.int(2) as u16;
                        Ok(())
                    }
                    None => raise(Exc::StringIndex, ""),
                })?;
                Ok(Value::Nothing)
            }),
            ("delete", "", |vm, a| {
                shift(vm, a.this())?;
                edit(vm, a, |units| {
                    let range = loose(units.len(), a.int(1), a.int(2))?;
                    units.drain(range);
                    Ok(())
                })
            }),
            ("deleteCharAt", "", |vm, a| {
                shift(vm, a.this())?;
                edit(vm, a, |units| {
                    let range = span(units.len(), a.int(1), 1, Exc::StringIndex)?;
                    units.drain(range);
                    Ok(())
                })
            }),
            ("replace", "", |vm, a| {
                let text = wanted(vm, a.at(3))?;
                shift(vm, a.this())?;
                edit(vm, a, |units| {
                    let range = loose(units.len(), a.int(1), a.int(2))?;
                    units.splice(range, text.iter().copied());
                    Ok(())
                })
            }),
            ("reverse", "", |vm, a| {
                shift(vm, a.this())?;
                edit(vm, a, |units| {
                    units.reverse();
                    Ok(())
                })
            }),
            ("indexOf", "", |vm, a| {
                let (text, sought) = (vm.units(a.this())?, sought(vm, a.value(1))?);
                Ok(Value::Int(find(vm, &text, &sought, a.int(2))))
            }),
            ("lastIndexOf", "", |vm, a| {
                let (text, sought) = (vm.units(a.this())?, sought(vm, a.value(1))?);
                Ok(Value::Int(find_last(vm, &text, &sought, if a.len() > 2 { a.int(2) } else { i32::MAX })))
            }),
            ("substring", "", sub_text),
            ("getChars", "", copy_chars),
            ("toString", "", |vm, a| {
                let units = vm.units(a.this())?;
                vm.string_of(units).map(Value::Ref)
            }),
        ],
    ),
    (
        "java/util/StringTokenizer",
        &[
            ("<init>", "", |vm, a| {
                wanted(vm, a.at(1))?;
                let separators = if a.len() > 2 { a.value(2) } else { vm.string(" \t\n\r\u{c}")? };
                vm.set_field(a.this(), "text", a.value(1));
                vm.set_field(a.this(), "separators", separators);
                vm.set_field(a.this(), "returns", Value::of(a.flag(3)));
                Ok(Value::Nothing)
            }),
            ("hasMoreTokens", "", has_token),
            ("hasMoreElements", "", has_token),
            ("nextToken", "()", next_token),
            ("nextElement", "", next_token),
            ("nextToken", "", |vm, a| {
                vm.set_field(a.this(), "separators", a.value(1));
                next_token(vm, a)
            }),
            ("countTokens", "", |vm, a| {
                let mut at = vm.field_int(a.this(), "at") as usize;
                let mut count = 0;
                let tokens = tokens(vm, a.this())?;
                while let Some(range) = tokens.next(at) {
                    at = range.end;
                    count += 1;
                }
                vm.charge(tokens.text.len() / 4);
                Ok(Value::Int(count))
            }),
        ],
    ),
    (
        "java/text/DecimalFormat",
        &[
            ("<init>", "()", nothing),
            ("<init>", "", set_pattern),
            ("applyPattern", "", set_pattern),
            ("toPattern", "", |vm, a| Ok(vm.field(a.this(), "pattern"))),
        ],
    ),
    (
        "java/text/NumberFormat",
        &[
            ("getInstance", "", |vm, _| vm.make("java/text/DecimalFormat", &[]).map(Value::Ref)),
            ("getNumberInstance", "", |vm, _| vm.make("java/text/DecimalFormat", &[]).map(Value::Ref)),
            ("getIntegerInstance", "", |vm, _| {
                let pattern = vm.string("#,##0")?;
                vm.make("java/text/DecimalFormat", &[("pattern", pattern)]).map(Value::Ref)
            }),
            ("format", "", format),
            ("setMaximumFractionDigits", "", |vm, a| {
                vm.set_field(a.this(), "fraction", Value::Int(a.int(1).clamp(0, 32) + 1));
                Ok(Value::Nothing)
            }),
            ("setMinimumFractionDigits", "", nothing),
            ("setGroupingUsed", "", nothing),
            ("parse", "", |vm, a| {
                let text = vm.text(a.at(1))?;
                match parse_decimal(&text) {
                    Some(value) if value.fract() == 0.0 => boxed(vm, "java/lang/Long", Value::Long(value as i64)),
                    Some(value) => boxed(vm, "java/lang/Double", Value::Double(value)),
                    None => {
                        let message = vm.string(&text)?;
                        let r = vm.make("java/text/ParseException", &[])?;
                        if let (Payload::Throwable { message: place, .. }, Value::Ref(message)) = (vm.payload_mut(r)?, message) {
                            *place = message;
                        }
                        Err(crate::vm::flow::Flow::Throw(r))
                    }
                }
            }),
        ],
    ),
    (
        "java/text/MessageFormat",
        &[
            ("<init>", "", set_pattern),
            ("format", "(Ljava/lang/String;", |vm, a| {
                let pattern = vm.text(a.at(0))?;
                format_message(vm, &pattern, a.at(1))
            }),
        ],
    ),
    ("java/text/SimpleDateFormat", &[("<init>", "", set_pattern), ("format", "", |vm, _| vm.string(""))]),
];

fn set_pattern(vm: &mut Vm, a: &[Value]) -> Outcome {
    vm.set_field(a.this(), "pattern", if a.len() > 1 { a.value(1) } else { NULL });
    Ok(Value::Nothing)
}

/// What a tokenizer splits, and where.
struct Tokens {
    text: Rc<[u16]>,
    /// In order, each once.
    separators: Vec<u16>,
    returns: bool,
}

fn tokens(vm: &mut Vm, r: Ref) -> Outcome<Tokens> {
    let text = wanted(vm, vm.field_ref(r, "text"))?;
    let mut separators = wanted(vm, vm.field_ref(r, "separators"))?.to_vec();
    vm.work(separators.len())?;
    separators.sort_unstable();
    separators.dedup();
    Ok(Tokens { text, separators, returns: vm.field_int(r, "returns") != 0 })
}

impl Tokens {
    fn splits(&self, unit: u16) -> bool {
        self.separators.binary_search(&unit).is_ok()
    }

    /// The next token at or after a place, without its separators.
    fn next(&self, at: usize) -> Option<std::ops::Range<usize>> {
        let mut start = at;
        if !self.returns {
            while self.text.get(start).is_some_and(|unit| self.splits(*unit)) {
                start += 1;
            }
        }
        let rest = self.text.get(start..).unwrap_or_default();
        if rest.is_empty() {
            return None;
        }
        let length = match rest.iter().position(|unit| self.splits(*unit)) {
            Some(0) => 1,
            Some(length) => length,
            None => rest.len(),
        };
        Some(start..start + length)
    }
}

/// The token a tokenizer is at.
fn token(vm: &mut Vm, r: Ref) -> Outcome<Option<std::ops::Range<usize>>> {
    let at = vm.field_int(r, "at") as usize;
    let tokens = tokens(vm, r)?;
    let token = tokens.next(at);
    let end = token.as_ref().map(|range| range.end).unwrap_or(tokens.text.len());
    vm.work(end.saturating_sub(at) / 4)?;
    Ok(token)
}

fn has_token(vm: &mut Vm, a: &[Value]) -> Outcome {
    Ok(Value::of(token(vm, a.this())?.is_some()))
}

fn next_token(vm: &mut Vm, a: &[Value]) -> Outcome {
    let Some(range) = token(vm, a.this())? else { return raise(Exc::NoSuchElement, "") };
    vm.set_field(a.this(), "at", Value::Int(range.end as i32));
    let text = vm.units(vm.field_ref(a.this(), "text"))?;
    vm.string_of(text.get(range).unwrap_or_default()).map(Value::Ref)
}

/// Whether a line of a properties file is empty or a comment.
pub(super) fn is_comment(line: &[u16]) -> bool {
    line.iter().find(|unit| !is_space(i32::from(**unit))).is_none_or(|unit| matches!(*unit, 0x23 | 0x21))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_is_found_where_it_first_and_last_is() {
        let units = |text: &str| text.encode_utf16().collect::<Vec<u16>>();
        for (text, wanted) in [("aabaabaaab", "aab"), ("aaaa", "aa"), ("abcabcabd", "abcabd"), ("abab", "bb"), ("ab", "abc"), ("xaaaxaab", "aaab")] {
            let (text, wanted) = (units(text), units(wanted));
            let starts: Vec<usize> = (0..text.len()).filter(|at| text[*at..].starts_with(&wanted)).collect();
            assert_eq!(occurrence(&text, &wanted, false), starts.first().copied());
            assert_eq!(occurrence(&text, &wanted, true), starts.last().copied());
        }
    }

    #[test]
    fn numbers_read_as_in_java() {
        let text = |value: f64| value_text(Value::Double(value));
        assert_eq!(text(0.0), "0.0");
        assert_eq!(text(-1.5), "-1.5");
        assert_eq!(text(100.0), "100.0");
        assert_eq!(text(0.001), "0.001");
        assert_eq!(text(0.0001), "1.0E-4");
        assert_eq!(text(12345678.0), "1.2345678E7");
        assert_eq!(text(f64::NAN), "NaN");
        assert_eq!(value_text(Value::Float(0.1)), "0.1");
        assert_eq!(integer_text(-255, 16), "-ff");
    }

    #[test]
    fn number_patterns_pad_and_group() {
        assert_eq!(format_number(7.0, "00000", None), "00007");
        assert_eq!(format_number(1234567.0, "#,##0", None), "1,234,567");
        assert_eq!(format_number(1.5, "0.00", None), "1.50");
        assert_eq!(format_number(-3.0, "#,##0.###", None), "-3");
    }
}
