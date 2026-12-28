//! `java.util`: collections, properties, timers and random numbers.
//!
//! Lists are arrays; hash maps keep insertion order, which makes their
//! iteration repeatable; sorted maps are sorted arrays. All of them grow
//! with what disc code puts in and count against the heap limit.

use super::lang::{append, boxed, elements, hash_of, milliseconds, object_array, same, units_of};
use super::text::is_comment;
use super::{Natives, Statics, nothing, null};
use crate::limits::LimitKind;
use crate::vm::Vm;
use crate::vm::flow::{Exc, Outcome, raise};
use crate::vm::heap::{Cursor, CursorSource, Payload, Table, ViewPart};
use crate::vm::thread::{Role, ThreadId};
use crate::vm::value::{Arguments, NULL, Ref, Value};
use std::cmp::Ordering;

// ----- order -----

fn compare(vm: &mut Vm, comparator: Ref, a: Ref, b: Ref) -> Outcome<Ordering> {
    if !comparator.is_null() {
        let order = vm.call(comparator, "compare", "(Ljava/lang/Object;Ljava/lang/Object;)I", &[Value::Ref(a), Value::Ref(b)])?;
        return Ok(if let Value::Int(order) = order { order.cmp(&0) } else { Ordering::Equal });
    }
    if a.is_null() || b.is_null() {
        return raise(Exc::NullPointer, "");
    }
    if let (Payload::Text(x), Payload::Text(y)) = (vm.payload(a)?, vm.payload(b)?) {
        let (order, looked) = (x.cmp(y), x.len().min(y.len()) / 16);
        vm.work(looked)?;
        return Ok(order);
    }
    if !vm.is_instance(a, "java/lang/Comparable") {
        return raise(Exc::ClassCast, vm.class_text(a).replace('/', "."));
    }
    let order = vm.call(a, "compareTo", "(Ljava/lang/Object;)I", &[Value::Ref(b)])?;
    Ok(if let Value::Int(order) = order { order.cmp(&0) } else { Ordering::Equal })
}

/// A stable merge sort whose comparisons may run disc code and throw.
fn sorted(vm: &mut Vm, items: Vec<Ref>, comparator: Ref) -> Outcome<Vec<Ref>> {
    if items.len() < 2 {
        return Ok(items);
    }
    vm.charge(items.len());
    let (left, right) = items.split_at(items.len() / 2);
    let (left, right) = (sorted(vm, left.to_vec(), comparator)?, sorted(vm, right.to_vec(), comparator)?);
    let mut merged = Vec::with_capacity(items.len());
    let (mut left, mut right) = (left.into_iter().peekable(), right.into_iter().peekable());
    while let (Some(a), Some(b)) = (left.peek().copied(), right.peek().copied()) {
        if compare(vm, comparator, b, a)? == Ordering::Less {
            merged.extend(right.next());
        } else {
            merged.extend(left.next());
        }
    }
    merged.extend(left);
    merged.extend(right);
    Ok(merged)
}

// ----- maps -----

fn table(vm: &Vm, map: Ref) -> Outcome<&Table> {
    match vm.payload(map)? {
        Payload::Table(table) => Ok(table),
        _ => raise(Exc::UnsupportedOperation, "not a map"),
    }
}

fn table_mut(vm: &mut Vm, map: Ref) -> Outcome<&mut Table> {
    match vm.payload_mut(map)? {
        Payload::Table(table) => Ok(table),
        _ => raise(Exc::UnsupportedOperation, "not a map"),
    }
}

/// The row of a key in a sorted table, or where it belongs.
fn search(vm: &mut Vm, map: Ref, key: Ref) -> Outcome<Result<usize, usize>> {
    let comparator = table(vm, map)?.comparator;
    let (mut low, mut high) = (0, table(vm, map)?.rows.len());
    if low == high {
        // A first key is still checked for being comparable.
        compare(vm, comparator, key, key)?;
    }
    while low < high {
        let middle = low + (high - low) / 2;
        let Some((other, _)) = table(vm, map)?.rows.get(middle).copied().flatten() else { return Ok(Err(low)) };
        match compare(vm, comparator, key, other)? {
            Ordering::Less => high = middle,
            Ordering::Greater => low = middle + 1,
            Ordering::Equal => return Ok(Ok(middle)),
        }
    }
    Ok(Err(low))
}

fn find(vm: &mut Vm, map: Ref, key: Ref) -> Outcome<Option<usize>> {
    vm.charge(4);
    if table(vm, map)?.sorted {
        return Ok(search(vm, map, key)?.ok());
    }
    let hash = hash_of(vm, key)?;
    // Disc code can give every key the same hash, and change the map while
    // its `equals` runs.
    let mut at = 0;
    while let Some(row) = table(vm, map)?.index.get(&hash).and_then(|rows| rows.get(at)).copied() {
        at += 1;
        vm.work(1)?;
        if let Some((other, _)) = table(vm, map)?.rows.get(row as usize).copied().flatten()
            && same(vm, key, other)?
        {
            return Ok(Some(row as usize));
        }
    }
    Ok(None)
}

pub(super) fn get(vm: &mut Vm, map: Ref, key: Ref) -> Outcome<Option<Ref>> {
    let Some(row) = find(vm, map, key)? else { return Ok(None) };
    Ok(table(vm, map)?.rows.get(row).copied().flatten().map(|(_, value)| value))
}

/// Puts a row in and returns the value it replaces.
pub(super) fn put(vm: &mut Vm, map: Ref, key: Ref, value: Ref) -> Outcome<Option<Ref>> {
    if let Some(row) = find(vm, map, key)? {
        if let Some(Some((_, place))) = table_mut(vm, map)?.rows.get_mut(row) {
            return Ok(Some(std::mem::replace(place, value)));
        }
        return Ok(None);
    }
    vm.grow(48)?;
    if table(vm, map)?.sorted {
        let at = match search(vm, map, key)? {
            Ok(at) | Err(at) => at,
        };
        let moved = table(vm, map)?.rows.len().saturating_sub(at);
        vm.charge(moved / 32);
        let table = table_mut(vm, map)?;
        table.rows.insert(at.min(table.rows.len()), Some((key, value)));
        table.live += 1;
        return Ok(None);
    }
    let hash = hash_of(vm, key)?;
    let table = table_mut(vm, map)?;
    if table.rows.len() > 16 && table.live < table.rows.len() / 2 {
        compact(table);
    }
    let row = table.rows.len() as u32;
    table.rows.push(Some((key, value)));
    table.index.entry(hash).or_default().push(row);
    table.live += 1;
    Ok(None)
}

/// Closes the holes removals left.
fn compact(table: &mut Table) {
    let mut moved = Vec::with_capacity(table.rows.len());
    let mut next = 0u32;
    for row in &table.rows {
        moved.push(next);
        next += u32::from(row.is_some());
    }
    table.rows.retain(Option::is_some);
    for rows in table.index.values_mut() {
        for row in rows.iter_mut() {
            *row = moved.get(*row as usize).copied().unwrap_or(0);
        }
    }
    table.index.retain(|_, rows| !rows.is_empty());
}

fn remove_row(vm: &mut Vm, map: Ref, row: usize) -> Outcome<Option<(Ref, Ref)>> {
    let Some((key, value)) = table(vm, map)?.rows.get(row).copied().flatten() else { return Ok(None) };
    if table(vm, map)?.sorted {
        let moved = table(vm, map)?.rows.len().saturating_sub(row);
        vm.charge(moved / 32);
        let table = table_mut(vm, map)?;
        table.rows.remove(row);
        table.live = table.live.saturating_sub(1);
        return Ok(Some((key, value)));
    }
    let hash = hash_of(vm, key)?;
    let looked = table(vm, map)?.index.get(&hash).map(Vec::len).unwrap_or(0);
    vm.charge(looked / 8);
    let table = table_mut(vm, map)?;
    if let Some(rows) = table.index.get_mut(&hash) {
        rows.retain(|other| *other as usize != row);
    }
    if let Some(place) = table.rows.get_mut(row) {
        *place = None;
    }
    table.live = table.live.saturating_sub(1);
    Ok(Some((key, value)))
}

fn remove_key(vm: &mut Vm, map: Ref, key: Ref) -> Outcome<Option<Ref>> {
    match find(vm, map, key)? {
        Some(row) => Ok(remove_row(vm, map, row)?.map(|(_, value)| value)),
        None => Ok(None),
    }
}

fn clear(vm: &mut Vm, map: Ref) -> Outcome {
    let table = table_mut(vm, map)?;
    table.rows.clear();
    table.index.clear();
    table.live = 0;
    Ok(Value::Nothing)
}

fn rows(vm: &mut Vm, map: Ref) -> Outcome<Vec<(Ref, Ref)>> {
    let rows: Vec<(Ref, Ref)> = table(vm, map)?.rows.iter().flatten().copied().collect();
    vm.charge(rows.len());
    Ok(rows)
}

/// The rows of any map, a disc's own class included.
fn rows_of(vm: &mut Vm, map: Ref) -> Outcome<Vec<(Ref, Ref)>> {
    if let Payload::Table(_) = vm.payload(map)? {
        return rows(vm, map);
    }
    let Value::Ref(entries) = vm.call(map, "entrySet", "()Ljava/util/Set;", &[])? else { return Ok(Vec::new()) };
    let mut found = Vec::new();
    for entry in items_of(vm, entries)? {
        let key = vm.call(entry, "getKey", "()Ljava/lang/Object;", &[])?;
        let value = vm.call(entry, "getValue", "()Ljava/lang/Object;", &[])?;
        if let (Value::Ref(key), Value::Ref(value)) = (key, value) {
            found.push((key, value));
        }
    }
    Ok(found)
}

fn put_all(vm: &mut Vm, map: Ref, other: Ref) -> Outcome {
    for (key, value) in rows_of(vm, other)? {
        put(vm, map, key, value)?;
    }
    Ok(Value::Nothing)
}

fn shown(vm: &mut Vm, map: Ref, part: ViewPart, (key, value): (Ref, Ref)) -> Outcome<Ref> {
    match part {
        ViewPart::Keys => Ok(key),
        ViewPart::Values => Ok(value),
        ViewPart::Entries => vm.make_with("org/bluray/player/Entry", Payload::Entry { map, key, value }),
    }
}

fn view(vm: &mut Vm, map: Ref, part: ViewPart) -> Outcome {
    let class = if part == ViewPart::Values { "org/bluray/player/CollectionView" } else { "org/bluray/player/SetView" };
    vm.make_with(class, Payload::View { map, part }).map(Value::Ref)
}

fn view_of(vm: &Vm, r: Ref) -> Outcome<(Ref, ViewPart)> {
    match vm.payload(r)? {
        Payload::View { map, part } => Ok((*map, *part)),
        _ => raise(Exc::UnsupportedOperation, ""),
    }
}

fn or_null(value: Option<Ref>) -> Outcome {
    Ok(Value::Ref(value.unwrap_or(Ref::NULL)))
}

/// `Hashtable` takes no null keys or values.
fn no_nulls(a: &[Value]) -> Outcome<()> {
    if a.iter().any(|value| *value == NULL) { raise(Exc::NullPointer, "") } else { Ok(()) }
}

fn edge(vm: &mut Vm, r: Ref, last: bool) -> Outcome {
    let table = table(vm, r)?;
    match if last { table.rows.last() } else { table.rows.first() } {
        Some(Some((key, _))) => Ok(Value::Ref(*key)),
        _ => raise(Exc::NoSuchElement, ""),
    }
}

/// A copy of the rows of a sorted map between two keys.
fn range(vm: &mut Vm, map: Ref, from: Option<Ref>, to: Option<Ref>) -> Outcome {
    let comparator = table(vm, map)?.comparator;
    let mut found = Vec::new();
    for (key, value) in rows(vm, map)? {
        let above = match from {
            Some(from) => compare(vm, comparator, key, from)? != Ordering::Less,
            None => true,
        };
        let below = match to {
            Some(to) => compare(vm, comparator, key, to)? == Ordering::Less,
            None => true,
        };
        if above && below {
            found.push(Some((key, value)));
        }
    }
    let class = vm.object(map)?.class;
    let class = vm.platform_ancestor(class);
    let live = found.len();
    vm.allocate(class, Payload::Table(Box::new(Table { rows: found, live, sorted: true, comparator, ..Table::default() }))).map(Value::Ref)
}

fn sorted_from(vm: &mut Vm, a: &[Value], fill: fn(&mut Vm, Ref, Ref) -> Outcome) -> Outcome {
    if vm.is_instance(a.at(1), "java/util/Comparator") {
        table_mut(vm, a.this())?.comparator = a.at(1);
        return Ok(Value::Nothing);
    }
    fill(vm, a.this(), a.at(1))
}

/// Adds the text of a member of a collection. One that is the collection
/// itself is only named.
fn append_member(vm: &mut Vm, text: &mut Vec<u16>, whole: Ref, member: Ref, itself: &str) -> Outcome<()> {
    if member == whole {
        return append(vm, text, &units_of(itself));
    }
    let shown = vm.display(member)?;
    append(vm, text, &shown)
}

fn map_text(vm: &mut Vm, a: &[Value]) -> Outcome {
    let mut text = units_of("{");
    for (at, (key, value)) in rows(vm, a.this())?.into_iter().enumerate() {
        if at > 0 {
            append(vm, &mut text, &units_of(", "))?;
        }
        append_member(vm, &mut text, a.this(), key, "(this Map)")?;
        append(vm, &mut text, &units_of("="))?;
        append_member(vm, &mut text, a.this(), value, "(this Map)")?;
    }
    append(vm, &mut text, &units_of("}"))?;
    vm.string_of(text).map(Value::Ref)
}

fn map_equals(vm: &mut Vm, a: &[Value]) -> Outcome {
    if !vm.is_instance(a.at(1), "java/util/Map") {
        return Ok(Value::Int(0));
    }
    let other = rows_of(vm, a.at(1))?;
    if other.len() != table(vm, a.this())?.live {
        return Ok(Value::Int(0));
    }
    for (key, value) in other {
        match get(vm, a.this(), key)? {
            Some(mine) if same(vm, mine, value)? => {}
            _ => return Ok(Value::Int(0)),
        }
    }
    Ok(Value::Int(1))
}

const MAP: &[(&str, &str, super::NativeFn)] = &[
    ("<init>", "(Ljava/util/Map;)", |vm, a| put_all(vm, a.this(), a.at(1))),
    ("<init>", "", nothing),
    ("get", "", |vm, a| {
        let value = get(vm, a.this(), a.at(1))?;
        or_null(value)
    }),
    ("put", "", |vm, a| {
        let old = put(vm, a.this(), a.at(1), a.at(2))?;
        or_null(old)
    }),
    ("remove", "", |vm, a| {
        let old = remove_key(vm, a.this(), a.at(1))?;
        or_null(old)
    }),
    ("containsKey", "", |vm, a| Ok(Value::of(find(vm, a.this(), a.at(1))?.is_some()))),
    ("containsValue", "", |vm, a| {
        for (_, value) in rows(vm, a.this())? {
            if same(vm, a.at(1), value)? {
                return Ok(Value::Int(1));
            }
        }
        Ok(Value::Int(0))
    }),
    ("size", "", |vm, a| Ok(Value::Int(table(vm, a.this())?.live as i32))),
    ("isEmpty", "", |vm, a| Ok(Value::of(table(vm, a.this())?.live == 0))),
    ("clear", "", |vm, a| clear(vm, a.this())),
    ("putAll", "", |vm, a| put_all(vm, a.this(), a.at(1))),
    ("keySet", "", |vm, a| view(vm, a.this(), ViewPart::Keys)),
    ("values", "", |vm, a| view(vm, a.this(), ViewPart::Values)),
    ("entrySet", "", |vm, a| view(vm, a.this(), ViewPart::Entries)),
    ("equals", "", map_equals),
    ("hashCode", "", |vm, a| {
        let mut hash = 0i32;
        for (key, value) in rows(vm, a.this())? {
            hash = hash.wrapping_add(hash_of(vm, key)? ^ hash_of(vm, value)?);
        }
        Ok(Value::Int(hash))
    }),
    ("toString", "", map_text),
    ("clone", "", copy_payload),
];

/// `clone` of a collection: the same elements in a new one.
fn copy_payload(vm: &mut Vm, a: &[Value]) -> Outcome {
    let object = vm.object(a.this())?.clone();
    let copy = vm.allocate(object.class, object.payload)?;
    vm.object_mut(copy)?.fields = object.fields;
    Ok(Value::Ref(copy))
}

const SET: &[(&str, &str, super::NativeFn)] = &[
    ("<init>", "(Ljava/util/Collection;)", |vm, a| add_all(vm, a.this(), a.at(1))),
    ("<init>", "", nothing),
    ("add", "", |vm, a| {
        if find(vm, a.this(), a.at(1))?.is_some() {
            return Ok(Value::Int(0));
        }
        put(vm, a.this(), a.at(1), Ref::NULL)?;
        Ok(Value::Int(1))
    }),
    ("remove", "", |vm, a| Ok(Value::of(remove_key(vm, a.this(), a.at(1))?.is_some()))),
    ("contains", "", |vm, a| Ok(Value::of(find(vm, a.this(), a.at(1))?.is_some()))),
    ("size", "", |vm, a| Ok(Value::Int(table(vm, a.this())?.live as i32))),
    ("isEmpty", "", |vm, a| Ok(Value::of(table(vm, a.this())?.live == 0))),
    ("clear", "", |vm, a| clear(vm, a.this())),
    ("iterator", "", |vm, a| cursor(vm, CursorSource::Map(a.this(), ViewPart::Keys), 0)),
    ("clone", "", copy_payload),
];

// ----- lists -----

fn list(vm: &Vm, r: Ref) -> Outcome<&Vec<Ref>> {
    match vm.payload(r)? {
        Payload::List(items) => Ok(items),
        _ => raise(Exc::UnsupportedOperation, "not a list"),
    }
}

fn list_mut(vm: &mut Vm, r: Ref) -> Outcome<&mut Vec<Ref>> {
    match vm.payload_mut(r)? {
        Payload::List(items) => Ok(items),
        _ => raise(Exc::UnsupportedOperation, "not a list"),
    }
}

pub(super) fn new_list(vm: &mut Vm, items: Vec<Ref>) -> Outcome<Ref> {
    vm.make_with("java/util/ArrayList", Payload::List(items))
}

fn out_of_bounds<T>(at: i32) -> Outcome<T> {
    raise(Exc::ArrayIndex, at.to_string())
}

fn item(vm: &Vm, r: Ref, at: i32) -> Outcome<Ref> {
    match usize::try_from(at).ok().and_then(|index| list(vm, r).ok()?.get(index).copied()) {
        Some(item) => Ok(item),
        None => raise(Exc::IndexOutOfBounds, at.to_string()),
    }
}

/// Every element of a collection, a disc's own class included.
pub(super) fn items_of(vm: &mut Vm, collection: Ref) -> Outcome<Vec<Ref>> {
    if collection.is_null() {
        return raise(Exc::NullPointer, "");
    }
    let own = vm.disc_method(collection, "iterator", "()Ljava/util/Iterator;")?.is_some();
    match vm.payload(collection)? {
        Payload::List(items) if !own => {
            let items = items.clone();
            vm.charge(items.len() / 2);
            return Ok(items);
        }
        Payload::Table(_) if !own => return Ok(rows(vm, collection)?.into_iter().map(|(key, _)| key).collect()),
        Payload::View { map, part } if !own => {
            let (map, part) = (*map, *part);
            let mut items = Vec::new();
            for row in rows(vm, map)? {
                items.push(shown(vm, map, part, row)?);
            }
            return Ok(items);
        }
        _ => {}
    }
    let Value::Ref(iterator) = vm.call(collection, "iterator", "()Ljava/util/Iterator;", &[])? else { return Ok(Vec::new()) };
    let mut items = Vec::new();
    while vm.call(iterator, "hasNext", "()Z", &[])? == Value::Int(1) {
        if let Value::Ref(item) = vm.call(iterator, "next", "()Ljava/lang/Object;", &[])? {
            items.push(item);
        }
        if items.len() > vm.limits.array_elements {
            return Err(crate::limits::LimitKind::ArrayElements.into());
        }
    }
    Ok(items)
}

/// Adds the elements of a collection to a list or set.
fn add_all(vm: &mut Vm, r: Ref, other: Ref) -> Outcome {
    let items = items_of(vm, other)?;
    let mut changed = false;
    if let Payload::List(_) = vm.payload(r)? {
        vm.charge(items.len() / 16);
        vm.grow(items.len() * 4)?;
        list_mut(vm, r)?.extend_from_slice(&items);
        return Ok(Value::of(!items.is_empty()));
    }
    for item in items {
        changed |= match vm.payload(r)? {
            Payload::Table(_) => {
                let new = find(vm, r, item)?.is_none();
                if new {
                    put(vm, r, item, Ref::NULL)?;
                }
                new
            }
            _ => vm.call(r, "add", "(Ljava/lang/Object;)Z", &[Value::Ref(item)])? == Value::Int(1),
        };
    }
    Ok(Value::of(changed))
}

fn insert_all(vm: &mut Vm, r: Ref, at: i32, items: Vec<Ref>) -> Outcome {
    let length = list(vm, r)?.len();
    let Some(at) = usize::try_from(at).ok().filter(|at| *at <= length) else { return raise(Exc::IndexOutOfBounds, at.to_string()) };
    vm.grow(items.len() * 4)?;
    vm.charge((length - at) / 32);
    list_mut(vm, r)?.splice(at..at, items);
    Ok(Value::Nothing)
}

fn push(vm: &mut Vm, r: Ref, item: Ref) -> Outcome<()> {
    vm.grow(4)?;
    list_mut(vm, r)?.push(item);
    Ok(())
}

fn take(vm: &mut Vm, r: Ref, at: i32) -> Outcome {
    let item = item(vm, r, at)?;
    let items = list_mut(vm, r)?;
    items.remove(at as usize);
    let moved = items.len() / 32;
    vm.charge(moved);
    Ok(Value::Ref(item))
}

fn position(vm: &mut Vm, r: Ref, wanted: Ref, from: usize, backwards: bool) -> Outcome<Option<usize>> {
    let length = list(vm, r)?.len();
    vm.charge(length / 4);
    let mut at = if backwards { from.min(length.saturating_sub(1)) } else { from };
    while let Some(item) = list(vm, r)?.get(at).copied() {
        if same(vm, wanted, item)? {
            return Ok(Some(at));
        }
        at = match (backwards, at) {
            (true, 0) => break,
            (true, at) => at - 1,
            (false, at) => at + 1,
        };
    }
    Ok(None)
}

fn index_value(at: Option<usize>) -> Outcome {
    Ok(Value::Int(at.map(|at| at as i32).unwrap_or(-1)))
}

fn at_end(vm: &mut Vm, a: &[Value], last: bool) -> Outcome {
    let items = list(vm, a.this())?;
    match if last { items.last() } else { items.first() } {
        Some(item) => Ok(Value::Ref(*item)),
        None => raise(Exc::NoSuchElement, ""),
    }
}

fn take_end(vm: &mut Vm, a: &[Value], last: bool) -> Outcome {
    let length = list(vm, a.this())?.len();
    if length == 0 {
        return raise(Exc::NoSuchElement, "");
    }
    take(vm, a.this(), if last { length as i32 - 1 } else { 0 })
}

fn set_item(vm: &mut Vm, r: Ref, at: i32, new: Ref) -> Outcome {
    let old = item(vm, r, at)?;
    if let Some(place) = list_mut(vm, r)?.get_mut(at as usize) {
        *place = new;
    }
    Ok(Value::Ref(old))
}

fn remove_item(vm: &mut Vm, a: &[Value]) -> Outcome {
    match position(vm, a.this(), a.at(1), 0, false)? {
        Some(at) => take(vm, a.this(), at as i32).map(|_| Value::Int(1)),
        None => Ok(Value::Int(0)),
    }
}

/// Fills the given array when it is long enough, else makes one like it.
fn into_array(vm: &mut Vm, items: Vec<Ref>, target: Ref) -> Outcome {
    if target.is_null() {
        return object_array(vm, "java/lang/Object", items).map(Value::Ref);
    }
    let class = vm.object(target)?.class;
    let Payload::Refs(place) = vm.payload_mut(target)? else { return raise(Exc::ArrayStore, "") };
    if place.len() < items.len() {
        return vm.allocate(class, Payload::Refs(items)).map(Value::Ref);
    }
    for (to, from) in place.iter_mut().zip(items.iter().copied().chain([Ref::NULL])) {
        *to = from;
    }
    Ok(Value::Ref(target))
}

fn collection_text(vm: &mut Vm, a: &[Value]) -> Outcome {
    let mut text = units_of("[");
    for (at, item) in items_of(vm, a.this())?.into_iter().enumerate() {
        if at > 0 {
            append(vm, &mut text, &units_of(", "))?;
        }
        append_member(vm, &mut text, a.this(), item, "(this Collection)")?;
    }
    append(vm, &mut text, &units_of("]"))?;
    vm.string_of(text).map(Value::Ref)
}

/// Removes the elements that are, or are not, in another collection.
fn filter(vm: &mut Vm, a: &[Value], keep: bool) -> Outcome {
    let mut changed = false;
    for item in items_of(vm, a.this())? {
        let inside = vm.call(a.at(1), "contains", "(Ljava/lang/Object;)Z", &[Value::Ref(item)])? == Value::Int(1);
        if inside != keep {
            changed |= vm.call(a.this(), "remove", "(Ljava/lang/Object;)Z", &[Value::Ref(item)])? == Value::Int(1);
        }
    }
    Ok(Value::of(changed))
}

const COLLECTION: &[(&str, &str, super::NativeFn)] = &[
    ("isEmpty", "", |vm, a| Ok(Value::of(vm.call(a.this(), "size", "()I", &[])? == Value::Int(0)))),
    ("size", "", |vm, a| Ok(Value::Int(items_of(vm, a.this())?.len() as i32))),
    ("contains", "", |vm, a| {
        for item in items_of(vm, a.this())? {
            if same(vm, a.at(1), item)? {
                return Ok(Value::Int(1));
            }
        }
        Ok(Value::Int(0))
    }),
    ("containsAll", "", |vm, a| {
        for item in items_of(vm, a.at(1))? {
            if vm.call(a.this(), "contains", "(Ljava/lang/Object;)Z", &[Value::Ref(item)])? != Value::Int(1) {
                return Ok(Value::Int(0));
            }
        }
        Ok(Value::Int(1))
    }),
    ("addAll", "", |vm, a| add_all(vm, a.this(), a.at(1))),
    ("removeAll", "", |vm, a| filter(vm, a, false)),
    ("retainAll", "", |vm, a| filter(vm, a, true)),
    ("remove", "", |vm, a| {
        let Value::Ref(iterator) = vm.call(a.this(), "iterator", "()Ljava/util/Iterator;", &[])? else { return Ok(Value::Int(0)) };
        while vm.call(iterator, "hasNext", "()Z", &[])? == Value::Int(1) {
            if let Value::Ref(item) = vm.call(iterator, "next", "()Ljava/lang/Object;", &[])?
                && same(vm, a.at(1), item)?
            {
                vm.call(iterator, "remove", "()V", &[])?;
                return Ok(Value::Int(1));
            }
        }
        Ok(Value::Int(0))
    }),
    ("toArray", "", |vm, a| {
        let items = items_of(vm, a.this())?;
        into_array(vm, items, a.at(1))
    }),
    ("toString", "", collection_text),
];

const LIST: &[(&str, &str, super::NativeFn)] = &[
    ("<init>", "(Ljava/util/Collection;)", |vm, a| add_all(vm, a.this(), a.at(1)).map(|_| Value::Nothing)),
    ("<init>", "(I", |_, a| if a.int(1) < 0 { raise(Exc::IllegalArgument, "negative size") } else { Ok(Value::Nothing) }),
    ("<init>", "", nothing),
    ("add", "(ILjava", |vm, a| insert_all(vm, a.this(), a.int(1), vec![a.at(2)])),
    ("add", "", |vm, a| push(vm, a.this(), a.at(1)).map(|()| Value::Int(1))),
    ("addAll", "(I", |vm, a| {
        let items = items_of(vm, a.at(2))?;
        let any = !items.is_empty();
        insert_all(vm, a.this(), a.int(1), items)?;
        Ok(Value::of(any))
    }),
    ("addAll", "", |vm, a| add_all(vm, a.this(), a.at(1))),
    ("get", "", |vm, a| item(vm, a.this(), a.int(1)).map(Value::Ref)),
    ("set", "", |vm, a| set_item(vm, a.this(), a.int(1), a.at(2))),
    ("remove", "(I)", |vm, a| take(vm, a.this(), a.int(1))),
    ("remove", "", remove_item),
    ("size", "", |vm, a| Ok(Value::Int(list(vm, a.this())?.len() as i32))),
    ("isEmpty", "", |vm, a| Ok(Value::of(vm.call(a.this(), "size", "()I", &[])? == Value::Int(0)))),
    ("clear", "", |vm, a| {
        list_mut(vm, a.this())?.clear();
        Ok(Value::Nothing)
    }),
    ("contains", "", |vm, a| Ok(Value::of(position(vm, a.this(), a.at(1), 0, false)?.is_some()))),
    ("indexOf", "", |vm, a| {
        let at = position(vm, a.this(), a.at(1), usize::try_from(a.int(2)).unwrap_or(0), false)?;
        index_value(at)
    }),
    ("lastIndexOf", "", |vm, a| {
        let from = if a.len() > 2 { usize::try_from(a.int(2)).unwrap_or(0) } else { usize::MAX };
        let at = position(vm, a.this(), a.at(1), from, true)?;
        index_value(at)
    }),
    ("iterator", "", |vm, a| list_cursor(vm, a.this(), 0)),
    ("listIterator", "", |vm, a| list_cursor(vm, a.this(), a.int(1))),
    ("subList", "", |vm, a| {
        let items = list(vm, a.this())?;
        let span = super::lang::span(items.len(), a.int(1), a.int(2).saturating_sub(a.int(1)), Exc::IndexOutOfBounds)?;
        let items = items.get(span).unwrap_or_default().to_vec();
        new_list(vm, items).map(Value::Ref)
    }),
    ("toArray", "", |vm, a| {
        let items = items_of(vm, a.this())?;
        into_array(vm, items, a.at(1))
    }),
    ("equals", "", |vm, a| {
        if !vm.is_instance(a.at(1), "java/util/List") {
            return Ok(Value::Int(0));
        }
        let (left, right) = (items_of(vm, a.this())?, items_of(vm, a.at(1))?);
        if left.len() != right.len() {
            return Ok(Value::Int(0));
        }
        for (x, y) in left.into_iter().zip(right) {
            if !same(vm, x, y)? {
                return Ok(Value::Int(0));
            }
        }
        Ok(Value::Int(1))
    }),
    ("hashCode", "", |vm, a| {
        let mut hash = 1i32;
        for item in items_of(vm, a.this())? {
            hash = hash.wrapping_mul(31).wrapping_add(hash_of(vm, item)?);
        }
        Ok(Value::Int(hash))
    }),
    ("clone", "", copy_payload),
    ("ensureCapacity", "", nothing),
    ("trimToSize", "", nothing),
];

// ----- iterators -----

pub(super) fn cursor(vm: &mut Vm, source: CursorSource, at: usize) -> Outcome {
    vm.make_with("org/bluray/player/Cursor", Payload::Cursor(Box::new(Cursor { source, at, last: None }))).map(Value::Ref)
}

/// A list class of the disc that keeps its elements itself is walked by its
/// own `get` and `size`.
fn list_cursor(vm: &mut Vm, r: Ref, at: i32) -> Outcome {
    let at = usize::try_from(at).unwrap_or(0);
    if vm.disc_method(r, "get", "(I)Ljava/lang/Object;")?.is_none() {
        return cursor(vm, CursorSource::List(r), at);
    }
    let Value::Int(size) = vm.call(r, "size", "()I", &[])? else { return Ok(NULL) };
    let mut items = Vec::new();
    for index in 0..size {
        if let Value::Ref(item) = vm.call(r, "get", "(I)Ljava/lang/Object;", &[Value::Int(index)])? {
            items.push(item);
        }
        if items.len() > vm.limits.array_elements {
            return Err(LimitKind::ArrayElements.into());
        }
    }
    cursor(vm, CursorSource::Fixed(items), at)
}

fn cursor_of(vm: &Vm, r: Ref) -> Outcome<&Cursor> {
    match vm.payload(r)? {
        Payload::Cursor(cursor) => Ok(cursor),
        _ => raise(Exc::ClassCast, "not an iterator"),
    }
}

/// The next element with its position.
fn peek(vm: &mut Vm, r: Ref) -> Outcome<Option<(usize, Ref)>> {
    let cursor = cursor_of(vm, r)?;
    let from = cursor.at;
    match &cursor.source {
        CursorSource::List(items) => Ok(list(vm, *items)?.get(from).map(|item| (from, *item))),
        CursorSource::Fixed(items) => Ok(items.get(from).map(|item| (from, *item))),
        CursorSource::Map(map, part) => {
            let (map, part) = (*map, *part);
            let rows = &table(vm, map)?.rows;
            let found = rows.iter().enumerate().skip(from).find_map(|(at, row)| row.map(|row| (at, row)));
            let end = found.map(|(at, _)| at).unwrap_or(rows.len());
            vm.work(end.saturating_sub(from) / 4)?;
            match found {
                Some((at, row)) => Ok(Some((at, shown(vm, map, part, row)?))),
                None => Ok(None),
            }
        }
    }
}

fn move_cursor(vm: &mut Vm, r: Ref, to: usize, last: Option<usize>) -> Outcome<()> {
    if let Payload::Cursor(cursor) = vm.payload_mut(r)? {
        cursor.at = to;
        cursor.last = last;
    }
    Ok(())
}

fn has_next(vm: &mut Vm, a: &[Value]) -> Outcome {
    let cursor = cursor_of(vm, a.this())?;
    let from = cursor.at;
    let map = match &cursor.source {
        CursorSource::List(items) => return Ok(Value::of(from < list(vm, *items)?.len())),
        CursorSource::Fixed(items) => return Ok(Value::of(from < items.len())),
        CursorSource::Map(map, _) => *map,
    };
    let rows = &table(vm, map)?.rows;
    let empty = rows.iter().skip(from).take_while(|row| row.is_none()).count();
    let more = from.saturating_add(empty) < rows.len();
    vm.work(empty / 4)?;
    Ok(Value::of(more))
}

fn next(vm: &mut Vm, a: &[Value]) -> Outcome {
    match peek(vm, a.this())? {
        Some((at, item)) => {
            move_cursor(vm, a.this(), at + 1, Some(at))?;
            Ok(Value::Ref(item))
        }
        None => raise(Exc::NoSuchElement, ""),
    }
}

const CURSOR: &[(&str, &str, super::NativeFn)] = &[
    ("hasNext", "", has_next),
    ("hasMoreElements", "", has_next),
    ("next", "", next),
    ("nextElement", "", next),
    ("hasPrevious", "", |vm, a| Ok(Value::of(cursor_of(vm, a.this())?.at > 0))),
    ("previous", "", |vm, a| {
        let Some(at) = cursor_of(vm, a.this())?.at.checked_sub(1) else { return raise(Exc::NoSuchElement, "") };
        move_cursor(vm, a.this(), at, None)?;
        match peek(vm, a.this())? {
            Some((_, item)) => {
                move_cursor(vm, a.this(), at, Some(at))?;
                Ok(Value::Ref(item))
            }
            None => raise(Exc::NoSuchElement, ""),
        }
    }),
    ("nextIndex", "", |vm, a| Ok(Value::Int(cursor_of(vm, a.this())?.at as i32))),
    ("previousIndex", "", |vm, a| Ok(Value::Int(cursor_of(vm, a.this())?.at as i32 - 1))),
    ("remove", "", |vm, a| {
        let cursor = cursor_of(vm, a.this())?.clone();
        let Some(last) = cursor.last else { return raise(Exc::IllegalState, "") };
        let mut shifts = true;
        match cursor.source {
            CursorSource::List(items) => {
                take(vm, items, last as i32)?;
            }
            CursorSource::Map(map, _) => {
                shifts = table(vm, map)?.sorted;
                remove_row(vm, map, last)?;
            }
            CursorSource::Fixed(_) => return raise(Exc::UnsupportedOperation, ""),
        }
        let at = if shifts && last < cursor.at { cursor.at - 1 } else { cursor.at };
        move_cursor(vm, a.this(), at, None)?;
        Ok(Value::Nothing)
    }),
    ("set", "", |vm, a| {
        let cursor = cursor_of(vm, a.this())?.clone();
        match (cursor.source, cursor.last) {
            (CursorSource::List(items), Some(last)) => set_item(vm, items, last as i32, a.at(1)).map(|_| Value::Nothing),
            (CursorSource::List(_), None) => raise(Exc::IllegalState, ""),
            (CursorSource::Map(..) | CursorSource::Fixed(_), _) => raise(Exc::UnsupportedOperation, ""),
        }
    }),
    ("add", "", |vm, a| {
        let cursor = cursor_of(vm, a.this())?.clone();
        match cursor.source {
            CursorSource::List(items) => {
                insert_all(vm, items, cursor.at as i32, vec![a.at(1)])?;
                move_cursor(vm, a.this(), cursor.at + 1, None)?;
                Ok(Value::Nothing)
            }
            CursorSource::Map(..) | CursorSource::Fixed(_) => raise(Exc::UnsupportedOperation, ""),
        }
    }),
];

const VIEW: &[(&str, &str, super::NativeFn)] = &[
    ("iterator", "", |vm, a| {
        let (map, part) = view_of(vm, a.this())?;
        cursor(vm, CursorSource::Map(map, part), 0)
    }),
    ("size", "", |vm, a| {
        let (map, _) = view_of(vm, a.this())?;
        Ok(Value::Int(table(vm, map)?.live as i32))
    }),
    ("contains", "", |vm, a| {
        let (map, part) = view_of(vm, a.this())?;
        match part {
            ViewPart::Keys => Ok(Value::of(find(vm, map, a.at(1))?.is_some())),
            ViewPart::Values => vm.call(map, "containsValue", "(Ljava/lang/Object;)Z", &[a.value(1)]),
            ViewPart::Entries => {
                let Payload::Entry { key, value, .. } = vm.payload(a.at(1))?.clone() else { return Ok(Value::Int(0)) };
                match get(vm, map, key)? {
                    Some(mine) => same(vm, mine, value).map(Value::of),
                    None => Ok(Value::Int(0)),
                }
            }
        }
    }),
    ("clear", "", |vm, a| {
        let (map, _) = view_of(vm, a.this())?;
        clear(vm, map)
    }),
];

// ----- properties -----

/// The value of a name in a `Properties` or the defaults behind it.
pub(super) fn property(vm: &mut Vm, properties: Ref, name: Ref) -> Outcome<Option<Ref>> {
    if name.is_null() {
        return raise(Exc::NullPointer, "");
    }
    let mut at = properties;
    for _ in 0..64 {
        if at.is_null() {
            break;
        }
        if let Some(value) = get(vm, at, name)?
            && matches!(vm.payload(value), Ok(Payload::Text(_)))
        {
            return Ok(Some(value));
        }
        at = vm.field_ref(at, "defaults");
    }
    Ok(None)
}

/// Splits a properties line into its name and value, escapes resolved.
fn property_line(line: &[u16]) -> (Vec<u16>, Vec<u16>) {
    let space = |unit: u16| matches!(unit, 0x20 | 0x09 | 0x0c);
    let (mut name, mut value) = (Vec::new(), Vec::new());
    let mut units = line.iter().copied().skip_while(|unit| space(*unit)).peekable();
    let mut in_name = true;
    while let Some(unit) = units.next() {
        let target = if in_name { &mut name } else { &mut value };
        if unit == u16::from(b'\\') {
            match units.next() {
                Some(0x75) => {
                    let code = (0..4)
                        .filter_map(|_| units.next_if(|unit| *unit < 0x80))
                        .fold(0u16, |code, unit| code.wrapping_shl(4) | char::from(unit as u8).to_digit(16).unwrap_or(0) as u16);
                    target.push(code);
                }
                Some(0x74) => target.push(9),
                Some(0x6e) => target.push(10),
                Some(0x72) => target.push(13),
                Some(0x66) => target.push(12),
                Some(other) => target.push(other),
                None => {}
            }
        } else if in_name && (space(unit) || matches!(unit, 0x3d | 0x3a)) {
            in_name = false;
            let mut separator = !space(unit);
            while let Some(next) = units.peek().copied() {
                if space(next) || (!separator && matches!(next, 0x3d | 0x3a)) {
                    separator |= !space(next);
                    units.next();
                } else {
                    break;
                }
            }
        } else {
            target.push(unit);
        }
    }
    (name, value)
}

fn load_properties(vm: &mut Vm, a: &[Value]) -> Outcome {
    let data = super::io::drain(vm, a.at(1))?;
    vm.charge(data.len() / 2);
    let mut line: Vec<u16> = Vec::new();
    for part in data.split(|byte| matches!(byte, b'\n' | b'\r')) {
        let part: Vec<u16> = part.iter().map(|byte| u16::from(*byte)).collect();
        let slashes = part.iter().rev().take_while(|unit| **unit == u16::from(b'\\')).count();
        if line.is_empty() && is_comment(&part) {
            continue;
        }
        line.extend(part.iter().copied().skip_while(|unit| matches!(unit, 0x20 | 0x09 | 0x0c)));
        if slashes % 2 == 1 {
            line.pop();
            continue;
        }
        let (name, value) = property_line(&std::mem::take(&mut line));
        let (name, value) = (vm.string_of(name)?, vm.string_of(value)?);
        put(vm, a.this(), name, value)?;
    }
    Ok(Value::Nothing)
}

fn store_properties(vm: &mut Vm, a: &[Value]) -> Outcome {
    let mut out = String::new();
    if !a.at(2).is_null() {
        out.push_str(&format!("#{}\n", vm.text(a.at(2))?));
    }
    let escape = |text: String, name: bool| {
        let mut escaped = String::new();
        for (at, unit) in text.encode_utf16().enumerate() {
            match unit {
                0x5c => escaped.push_str("\\\\"),
                0x0a => escaped.push_str("\\n"),
                0x0d => escaped.push_str("\\r"),
                0x09 => escaped.push_str("\\t"),
                0x20 if name || at == 0 => escaped.push_str("\\ "),
                0x3d | 0x3a | 0x23 | 0x21 => escaped.extend(['\\', char::from(unit as u8)]),
                0x20..=0x7e => escaped.push(char::from(unit as u8)),
                _ => escaped.push_str(&format!("\\u{unit:04X}")),
            }
        }
        escaped
    };
    for (name, value) in rows(vm, a.this())? {
        let (name, value) = (vm.text_or_empty(name), vm.text_or_empty(value));
        vm.work((name.len() + value.len()) / 2)?;
        out.push_str(&format!("{}={}\n", escape(name, true), escape(value, false)));
        if out.len() > vm.limits.string_units {
            return Err(LimitKind::StringUnits.into());
        }
    }
    let data = super::lang::byte_array(vm, out.as_bytes())?;
    vm.call(a.at(1), "write", "([B)V", &[Value::Ref(data)])?;
    Ok(Value::Nothing)
}

// ----- timers -----

fn timer_of(vm: &Vm, r: Ref) -> Outcome<ThreadId> {
    match vm.payload(r)? {
        Payload::Timer(id) => Ok(*id),
        _ => raise(Exc::IllegalState, "timer"),
    }
}

fn schedule(vm: &mut Vm, a: &[Value], delay: i64, period: i64) -> Outcome {
    if a.at(1).is_null() {
        return raise(Exc::NullPointer, "");
    }
    let (delay, period) = (milliseconds(delay)?, milliseconds(period)?);
    let id = timer_of(vm, a.this())?;
    if !vm.is_alive(id) {
        return raise(Exc::IllegalState, "timer cancelled");
    }
    vm.add_timer(id, delay, period, a.at(1))?;
    Ok(Value::Nothing)
}

fn from_now(vm: &Vm, date: Ref) -> i64 {
    vm.field_long(date, "time").saturating_sub(vm.time_ms()).max(0)
}

// ----- random numbers -----

const MULTIPLIER: i64 = 0x5_DEEC_E66D;
const MASK: i64 = (1 << 48) - 1;

fn next_bits(vm: &mut Vm, r: Ref, bits: u32) -> i32 {
    let seed = vm.field_long(r, "seed").wrapping_mul(MULTIPLIER).wrapping_add(0xb) & MASK;
    vm.set_field(r, "seed", Value::Long(seed));
    (seed >> (48 - bits)) as i32
}

fn set_seed(vm: &mut Vm, r: Ref, seed: i64) -> Outcome {
    vm.set_field(r, "seed", Value::Long((seed ^ MULTIPLIER) & MASK));
    Ok(Value::Nothing)
}

fn next_below(vm: &mut Vm, r: Ref, bound: i32) -> Outcome {
    if bound <= 0 {
        return raise(Exc::IllegalArgument, "bound must be positive");
    }
    if bound.count_ones() == 1 {
        return Ok(Value::Int(((i64::from(bound) * i64::from(next_bits(vm, r, 31))) >> 31) as i32));
    }
    loop {
        let bits = next_bits(vm, r, 31);
        let value = bits % bound;
        if bits.checked_sub(value).and_then(|low| low.checked_add(bound - 1)).is_some() {
            return Ok(Value::Int(value));
        }
    }
}

// ----- bit sets -----

fn bits(vm: &mut Vm, r: Ref) -> Outcome<&mut Vec<i64>> {
    match vm.payload_mut(r)? {
        Payload::Longs(words) => Ok(words),
        _ => raise(Exc::ClassCast, "not a bit set"),
    }
}

fn set_bit(vm: &mut Vm, r: Ref, at: i32, on: bool) -> Outcome<()> {
    let Ok(at) = usize::try_from(at) else { return raise(Exc::IndexOutOfBounds, at.to_string()) };
    let old = bits(vm, r)?.len();
    if on && at / 64 >= old {
        let added = at / 64 + 1 - old;
        vm.charge(added / 4);
        vm.grow(added * 8)?;
        bits(vm, r)?.resize(at / 64 + 1, 0);
    }
    if let Some(word) = bits(vm, r)?.get_mut(at / 64) {
        let mask = 1i64 << (at % 64);
        *word = if on { *word | mask } else { *word & !mask };
    }
    Ok(())
}

fn bit(vm: &mut Vm, r: Ref, at: i32) -> Outcome<bool> {
    let Ok(at) = usize::try_from(at) else { return raise(Exc::IndexOutOfBounds, at.to_string()) };
    Ok(bits(vm, r)?.get(at / 64).is_some_and(|word| word >> (at % 64) & 1 == 1))
}

fn combine(vm: &mut Vm, a: &[Value], merge: fn(i64, i64) -> i64) -> Outcome {
    let other = counted_bits(vm, a.at(1))?.clone();
    let old = counted_bits(vm, a.this())?.len();
    vm.grow(other.len().saturating_sub(old) * 8)?;
    let own = bits(vm, a.this())?;
    if own.len() < other.len() {
        own.resize(other.len(), 0);
    }
    for (at, word) in own.iter_mut().enumerate() {
        *word = merge(*word, other.get(at).copied().unwrap_or(0));
    }
    Ok(Value::Nothing)
}

fn next_bit(vm: &mut Vm, a: &[Value], on: bool) -> Outcome {
    let from = a.int(1).max(0) as usize;
    let words = bits(vm, a.this())?;
    let found = words.iter().enumerate().skip(from / 64).find_map(|(at, word)| {
        let wanted = if on { *word } else { !*word };
        let wanted = if at == from / 64 { wanted & (-1i64 << (from % 64)) } else { wanted };
        (wanted != 0).then(|| at * 64 + wanted.trailing_zeros() as usize)
    });
    let end = words.len() * 64;
    vm.work(found.unwrap_or(end).saturating_sub(from) / 256)?;
    Ok(match found {
        Some(at) => bit_count(at),
        None if on => Value::Int(-1),
        None => bit_count(end.max(from)),
    })
}

/// The words of a set for a look at all of them.
fn counted_bits(vm: &mut Vm, r: Ref) -> Outcome<&Vec<i64>> {
    let words = bits(vm, r)?.len();
    vm.work(words / 4)?;
    Ok(bits(vm, r)?)
}

fn bit_count(bits: usize) -> Value {
    Value::Int(i32::try_from(bits).unwrap_or(i32::MAX))
}

// ----- dates -----

/// Year, month from 1 and day of a count of days since 1970.
fn civil(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day = days.rem_euclid(146_097);
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let (month_day, month) = (day - (153 * month + 2) / 5 + 1, if month < 10 { month + 3 } else { month - 9 });
    (year + era * 400 + i64::from(month <= 2), month, month_day)
}

fn calendar_field(time: i64, field: i32) -> i64 {
    let (days, rest) = (time.div_euclid(86_400_000), time.rem_euclid(86_400_000));
    let (year, month, day) = civil(days);
    match field {
        0 => 1,
        1 => year,
        2 => month - 1,
        5 => day,
        7 => (days + 4).rem_euclid(7) + 1,
        9 => i64::from(rest >= 43_200_000),
        10 => rest / 3_600_000 % 12,
        11 => rest / 3_600_000,
        12 => rest / 60_000 % 60,
        13 => rest / 1000 % 60,
        14 => rest % 1000,
        _ => 0,
    }
}

// ----- arrays -----

fn fill(vm: &mut Vm, a: &[Value]) -> Outcome {
    let length = vm.payload(a.this())?.array_length().unwrap_or(0);
    let (span, value) = if a.len() > 2 {
        (super::lang::span(length, a.int(1), a.int(2).saturating_sub(a.int(1)), Exc::ArrayIndex)?, a.value(3))
    } else {
        (0..length, a.value(1))
    };
    vm.charge(span.len() / 8);
    macro_rules! put {
        ($items:expr, $value:expr) => {
            if let Some(part) = $items.get_mut(span) {
                part.fill($value);
            }
        };
    }
    match (vm.payload_mut(a.this())?, value) {
        (Payload::Bytes(items), Value::Int(value)) => put!(items, value as i8),
        (Payload::Chars(items), Value::Int(value)) => put!(items, value as u16),
        (Payload::Shorts(items), Value::Int(value)) => put!(items, value as i16),
        (Payload::Ints(items), Value::Int(value)) => put!(items, value),
        (Payload::Longs(items), Value::Long(value)) => put!(items, value),
        (Payload::Floats(items), Value::Float(value)) => put!(items, value),
        (Payload::Doubles(items), Value::Double(value)) => put!(items, value),
        (Payload::Refs(items), Value::Ref(value)) => put!(items, value),
        _ => return raise(Exc::NullPointer, ""),
    }
    Ok(Value::Nothing)
}

fn arrays_equal(vm: &mut Vm, a: &[Value]) -> Outcome {
    if a.at(0) == a.at(1) {
        return Ok(Value::Int(1));
    }
    if a.at(0).is_null() || a.at(1).is_null() {
        return Ok(Value::Int(0));
    }
    let length = vm.payload(a.at(0))?.array_length().unwrap_or(0);
    vm.charge(length / 16);
    let equal = match (vm.payload(a.at(0))?, vm.payload(a.at(1))?) {
        (Payload::Bytes(x), Payload::Bytes(y)) => x == y,
        (Payload::Chars(x), Payload::Chars(y)) => x == y,
        (Payload::Shorts(x), Payload::Shorts(y)) => x == y,
        (Payload::Ints(x), Payload::Ints(y)) => x == y,
        (Payload::Longs(x), Payload::Longs(y)) => x == y,
        (Payload::Floats(x), Payload::Floats(y)) => x == y,
        (Payload::Doubles(x), Payload::Doubles(y)) => x == y,
        (Payload::Refs(x), Payload::Refs(y)) => {
            let (x, y) = (x.clone(), y.clone());
            if x.len() != y.len() {
                return Ok(Value::Int(0));
            }
            for (x, y) in x.into_iter().zip(y) {
                if !same(vm, x, y)? {
                    return Ok(Value::Int(0));
                }
            }
            true
        }
        _ => false,
    };
    Ok(Value::of(equal))
}

fn sort_array(vm: &mut Vm, a: &[Value]) -> Outcome {
    let length = vm.payload(a.at(0))?.array_length().unwrap_or(0);
    let is_part = matches!(a.value(1), Value::Int(_));
    let span = if is_part { super::lang::span(length, a.int(1), a.int(2).saturating_sub(a.int(1)), Exc::ArrayIndex)? } else { 0..length };
    vm.charge(span.len() * 2);
    let comparator = if is_part { a.at(3) } else { a.at(1) };
    if let Payload::Refs(items) = vm.payload(a.at(0))? {
        let items = items.get(span.clone()).unwrap_or_default().to_vec();
        let items = sorted(vm, items, comparator)?;
        if let Payload::Refs(place) = vm.payload_mut(a.at(0))?
            && let Some(place) = place.get_mut(span)
        {
            place.copy_from_slice(&items);
        }
        return Ok(Value::Nothing);
    }
    macro_rules! sort {
        ($items:expr) => {
            if let Some(part) = $items.get_mut(span) {
                part.sort_unstable();
            }
        };
    }
    match vm.payload_mut(a.at(0))? {
        Payload::Bytes(items) => sort!(items),
        Payload::Chars(items) => sort!(items),
        Payload::Shorts(items) => sort!(items),
        Payload::Ints(items) => sort!(items),
        Payload::Longs(items) => sort!(items),
        Payload::Floats(items) => {
            if let Some(part) = items.get_mut(span) {
                part.sort_by(f32::total_cmp);
            }
        }
        Payload::Doubles(items) => {
            if let Some(part) = items.get_mut(span) {
                part.sort_by(f64::total_cmp);
            }
        }
        _ => return raise(Exc::NullPointer, ""),
    }
    Ok(Value::Nothing)
}

/// The position as Java gives it: negative when the value is not there.
fn found(result: Result<usize, usize>) -> Outcome {
    Ok(Value::Int(match result {
        Ok(at) => at as i32,
        Err(at) => -(at as i32) - 1,
    }))
}

fn binary_search(vm: &mut Vm, a: &[Value]) -> Outcome {
    vm.charge(8);
    let items = match (vm.payload(a.at(0))?, a.value(1)) {
        (Payload::Ints(items), Value::Int(value)) => return found(items.binary_search(&value)),
        (Payload::Chars(items), Value::Int(value)) => return found(items.binary_search(&(value as u16))),
        (Payload::Bytes(items), Value::Int(value)) => return found(items.binary_search(&(value as i8))),
        (Payload::Shorts(items), Value::Int(value)) => return found(items.binary_search(&(value as i16))),
        (Payload::Longs(items), Value::Long(value)) => return found(items.binary_search(&value)),
        (Payload::Refs(items) | Payload::List(items), _) => items.clone(),
        _ => return raise(Exc::NullPointer, ""),
    };
    let (mut low, mut high) = (0, items.len());
    while low < high {
        let middle = low + (high - low) / 2;
        let Some(item) = items.get(middle) else { break };
        match compare(vm, a.at(2), *item, a.at(1))? {
            Ordering::Less => low = middle + 1,
            Ordering::Greater => high = middle,
            Ordering::Equal => return found(Ok(middle)),
        }
    }
    found(Err(low))
}

fn same_object(_: &mut Vm, a: &[Value]) -> Outcome {
    Ok(a.value(0))
}

pub(super) const NATIVES: Natives = &[
    ("java/util/AbstractCollection", COLLECTION),
    ("java/util/AbstractList", LIST),
    ("java/util/AbstractMap", MAP),
    (
        "java/util/Hashtable",
        &[
            ("get", "", |vm, a| {
                no_nulls(a)?;
                let value = get(vm, a.this(), a.at(1))?;
                or_null(value)
            }),
            ("put", "", |vm, a| {
                no_nulls(a)?;
                let old = put(vm, a.this(), a.at(1), a.at(2))?;
                or_null(old)
            }),
            ("contains", "", |vm, a| vm.call(a.this(), "containsValue", "(Ljava/lang/Object;)Z", &[a.value(1)])),
            ("keys", "", |vm, a| cursor(vm, CursorSource::Map(a.this(), ViewPart::Keys), 0)),
            ("elements", "", |vm, a| cursor(vm, CursorSource::Map(a.this(), ViewPart::Values), 0)),
            ("rehash", "", nothing),
        ],
    ),
    ("java/util/Dictionary", MAP),
    (
        "java/util/TreeMap",
        &[
            ("<init>", "()", nothing),
            ("<init>", "", |vm, a| sorted_from(vm, a, put_all)),
            ("firstKey", "", |vm, a| edge(vm, a.this(), false)),
            ("lastKey", "", |vm, a| edge(vm, a.this(), true)),
            ("headMap", "", |vm, a| range(vm, a.this(), None, Some(a.at(1)))),
            ("tailMap", "", |vm, a| range(vm, a.this(), Some(a.at(1)), None)),
            ("subMap", "", |vm, a| range(vm, a.this(), Some(a.at(1)), Some(a.at(2)))),
            ("comparator", "", |vm, a| Ok(Value::Ref(table(vm, a.this())?.comparator))),
        ],
    ),
    ("java/util/HashSet", SET),
    (
        "java/util/TreeSet",
        &[
            ("<init>", "()", nothing),
            ("<init>", "", |vm, a| sorted_from(vm, a, add_all)),
            ("first", "", |vm, a| edge(vm, a.this(), false)),
            ("last", "", |vm, a| edge(vm, a.this(), true)),
            ("headSet", "", |vm, a| range(vm, a.this(), None, Some(a.at(1)))),
            ("tailSet", "", |vm, a| range(vm, a.this(), Some(a.at(1)), None)),
            ("subSet", "", |vm, a| range(vm, a.this(), Some(a.at(1)), Some(a.at(2)))),
        ],
    ),
    ("java/util/TreeSet", SET),
    (
        "java/util/AbstractSet",
        &[
            ("equals", "", |vm, a| {
                if !vm.is_instance(a.at(1), "java/util/Set") {
                    return Ok(Value::Int(0));
                }
                let items = items_of(vm, a.at(1))?;
                if vm.call(a.this(), "size", "()I", &[])? != Value::Int(items.len() as i32) {
                    return Ok(Value::Int(0));
                }
                vm.call(a.this(), "containsAll", "(Ljava/util/Collection;)Z", &[a.value(1)])
            }),
            ("hashCode", "", |vm, a| {
                let mut hash = 0i32;
                for item in items_of(vm, a.this())? {
                    hash = hash.wrapping_add(hash_of(vm, item)?);
                }
                Ok(Value::Int(hash))
            }),
        ],
    ),
    ("org/bluray/player/SetView", VIEW),
    ("org/bluray/player/CollectionView", VIEW),
    ("org/bluray/player/Cursor", CURSOR),
    (
        "org/bluray/player/Entry",
        &[
            ("getKey", "", |vm, a| if let Payload::Entry { key, .. } = vm.payload(a.this())? { Ok(Value::Ref(*key)) } else { Ok(NULL) }),
            ("getValue", "", |vm, a| if let Payload::Entry { value, .. } = vm.payload(a.this())? { Ok(Value::Ref(*value)) } else { Ok(NULL) }),
            ("setValue", "", |vm, a| {
                let Payload::Entry { map, key, value } = vm.payload_mut(a.this())? else { return Ok(NULL) };
                let (map, key, old) = (*map, *key, std::mem::replace(value, a.at(1)));
                put(vm, map, key, a.at(1))?;
                Ok(Value::Ref(old))
            }),
            ("equals", "", |vm, a| {
                let (Payload::Entry { key, value, .. }, Payload::Entry { key: other_key, value: other_value, .. }) =
                    (vm.payload(a.this())?.clone(), vm.payload(a.at(1)).cloned().unwrap_or_default())
                else {
                    return Ok(Value::Int(0));
                };
                Ok(Value::of(same(vm, key, other_key)? && same(vm, value, other_value)?))
            }),
            ("hashCode", "", |vm, a| {
                let Payload::Entry { key, value, .. } = vm.payload(a.this())?.clone() else { return Ok(Value::Int(0)) };
                Ok(Value::Int(hash_of(vm, key)? ^ hash_of(vm, value)?))
            }),
            ("toString", "", |vm, a| {
                let Payload::Entry { key, value, .. } = vm.payload(a.this())?.clone() else { return Ok(NULL) };
                let mut text = vm.display(key)?.to_vec();
                append(vm, &mut text, &units_of("="))?;
                let value = vm.display(value)?;
                append(vm, &mut text, &value)?;
                vm.string_of(text).map(Value::Ref)
            }),
        ],
    ),
    (
        "java/util/Vector",
        &[
            ("addElement", "", |vm, a| push(vm, a.this(), a.at(1)).map(|()| Value::Nothing)),
            ("elementAt", "", |vm, a| match item(vm, a.this(), a.int(1)) {
                Ok(item) => Ok(Value::Ref(item)),
                Err(_) => out_of_bounds(a.int(1)),
            }),
            ("firstElement", "", |vm, a| at_end(vm, a, false)),
            ("lastElement", "", |vm, a| at_end(vm, a, true)),
            ("elements", "", |vm, a| cursor(vm, CursorSource::List(a.this()), 0)),
            ("insertElementAt", "", |vm, a| insert_all(vm, a.this(), a.int(2), vec![a.at(1)])),
            ("removeElement", "", remove_item),
            ("removeElementAt", "", |vm, a| match take(vm, a.this(), a.int(1)) {
                Ok(_) => Ok(Value::Nothing),
                Err(_) => out_of_bounds(a.int(1)),
            }),
            ("removeAllElements", "", |vm, a| {
                list_mut(vm, a.this())?.clear();
                Ok(Value::Nothing)
            }),
            ("setElementAt", "", |vm, a| set_item(vm, a.this(), a.int(2), a.at(1)).map(|_| Value::Nothing)),
            ("setSize", "", |vm, a| {
                let size = vm.array_size(a.int(1), size_of::<Ref>())?;
                let more = size.saturating_sub(list(vm, a.this())?.len());
                vm.charge(more / 16);
                vm.grow(more * size_of::<Ref>())?;
                list_mut(vm, a.this())?.resize(size, Ref::NULL);
                Ok(Value::Nothing)
            }),
            ("capacity", "", |vm, a| Ok(Value::Int(list(vm, a.this())?.len() as i32))),
            ("copyInto", "", |vm, a| {
                let items = list(vm, a.this())?.clone();
                match vm.payload_mut(a.at(1))? {
                    Payload::Refs(place) if place.len() >= items.len() => {
                        for (to, from) in place.iter_mut().zip(items) {
                            *to = from;
                        }
                        Ok(Value::Nothing)
                    }
                    _ => out_of_bounds(items.len() as i32),
                }
            }),
        ],
    ),
    (
        "java/util/Stack",
        &[
            ("push", "", |vm, a| push(vm, a.this(), a.at(1)).map(|()| a.value(1))),
            ("pop", "", |vm, a| {
                let Some(item) = list_mut(vm, a.this())?.pop() else { return raise(Exc::EmptyStack, "") };
                Ok(Value::Ref(item))
            }),
            ("peek", "", |vm, a| {
                let Some(item) = list(vm, a.this())?.last() else { return raise(Exc::EmptyStack, "") };
                Ok(Value::Ref(*item))
            }),
            ("empty", "", |vm, a| Ok(Value::of(list(vm, a.this())?.is_empty()))),
            ("search", "", |vm, a| {
                let length = list(vm, a.this())?.len();
                let at = position(vm, a.this(), a.at(1), usize::MAX, true)?;
                Ok(Value::Int(at.map(|at| (length - at) as i32).unwrap_or(-1)))
            }),
        ],
    ),
    (
        "java/util/LinkedList",
        &[
            ("addFirst", "", |vm, a| insert_all(vm, a.this(), 0, vec![a.at(1)])),
            ("addLast", "", |vm, a| push(vm, a.this(), a.at(1)).map(|()| Value::Nothing)),
            ("getFirst", "", |vm, a| at_end(vm, a, false)),
            ("getLast", "", |vm, a| at_end(vm, a, true)),
            ("removeFirst", "", |vm, a| take_end(vm, a, false)),
            ("removeLast", "", |vm, a| take_end(vm, a, true)),
        ],
    ),
    (
        "java/util/Collections",
        &[
            ("sort", "", |vm, a| {
                let items = items_of(vm, a.at(0))?;
                let items = sorted(vm, items, a.at(1))?;
                *list_mut(vm, a.at(0))? = items;
                Ok(Value::Nothing)
            }),
            ("reverse", "", |vm, a| {
                list_mut(vm, a.at(0))?.reverse();
                Ok(Value::Nothing)
            }),
            ("swap", "", |vm, a| {
                let old = item(vm, a.at(0), a.int(1))?;
                let Value::Ref(other) = set_item(vm, a.at(0), a.int(2), old)? else { return Ok(Value::Nothing) };
                set_item(vm, a.at(0), a.int(1), other)?;
                Ok(Value::Nothing)
            }),
            ("shuffle", "", |vm, a| {
                for at in (1..list(vm, a.at(0))?.len()).rev() {
                    let other = super::math::random(vm) as usize % (at + 1);
                    list_mut(vm, a.at(0))?.swap(at, other);
                }
                Ok(Value::Nothing)
            }),
            ("binarySearch", "", binary_search),
            ("enumeration", "", |vm, a| {
                let items = items_of(vm, a.at(0))?;
                cursor(vm, CursorSource::Fixed(items), 0)
            }),
            ("singleton", "", |vm, a| {
                let set = vm.make("java/util/HashSet", &[])?;
                put(vm, set, a.at(0), Ref::NULL)?;
                Ok(Value::Ref(set))
            }),
            ("singletonList", "", |vm, a| new_list(vm, vec![a.at(0)]).map(Value::Ref)),
            ("synchronizedList", "", same_object),
            ("synchronizedMap", "", same_object),
            ("synchronizedSet", "", same_object),
            ("synchronizedCollection", "", same_object),
            ("synchronizedSortedMap", "", same_object),
            ("unmodifiableList", "", same_object),
            ("unmodifiableMap", "", same_object),
            ("unmodifiableSet", "", same_object),
            ("unmodifiableCollection", "", same_object),
            ("max", "", |vm, a| {
                let items = items_of(vm, a.at(0))?;
                let items = sorted(vm, items, a.at(1))?;
                items.last().map(|item| Ok(Value::Ref(*item))).unwrap_or_else(|| raise(Exc::NoSuchElement, ""))
            }),
            ("min", "", |vm, a| {
                let items = items_of(vm, a.at(0))?;
                let items = sorted(vm, items, a.at(1))?;
                items.first().map(|item| Ok(Value::Ref(*item))).unwrap_or_else(|| raise(Exc::NoSuchElement, ""))
            }),
        ],
    ),
    (
        "java/util/Arrays",
        &[
            ("asList", "", |vm, a| {
                let items = elements(vm, a.at(0))?;
                new_list(vm, items).map(Value::Ref)
            }),
            ("fill", "", fill),
            ("equals", "", arrays_equal),
            ("sort", "", sort_array),
            ("binarySearch", "", binary_search),
        ],
    ),
    (
        "java/util/Properties",
        &[
            ("<init>", "(Ljava/util/Properties;)", |vm, a| {
                vm.set_field(a.this(), "defaults", a.value(1));
                Ok(Value::Nothing)
            }),
            ("<init>", "", nothing),
            ("getProperty", "", |vm, a| {
                let value = property(vm, a.this(), a.at(1))?;
                Ok(Value::Ref(value.unwrap_or(a.at(2))))
            }),
            ("setProperty", "", |vm, a| {
                no_nulls(a)?;
                let old = put(vm, a.this(), a.at(1), a.at(2))?;
                or_null(old)
            }),
            ("load", "", load_properties),
            ("store", "", store_properties),
            ("save", "", store_properties),
            ("list", "", nothing),
            ("propertyNames", "", |vm, a| {
                let mut names: Vec<Ref> = rows(vm, a.this())?.into_iter().map(|(name, _)| name).collect();
                let defaults = vm.field_ref(a.this(), "defaults");
                if !defaults.is_null() {
                    for (name, _) in rows(vm, defaults)? {
                        if find(vm, a.this(), name)?.is_none() {
                            names.push(name);
                        }
                    }
                }
                cursor(vm, CursorSource::Fixed(names), 0)
            }),
        ],
    ),
    (
        "java/util/Timer",
        &[
            ("<init>", "", |vm, a| {
                let id = vm.spawn(vm.current.app, Role::Timer, Ref::NULL)?;
                *vm.payload_mut(a.this())? = Payload::Timer(id);
                Ok(Value::Nothing)
            }),
            ("schedule", "(Ljava/util/TimerTask;Ljava/util/Date;", |vm, a| schedule(vm, a, from_now(vm, a.at(2)), a.long(3))),
            ("schedule", "", |vm, a| schedule(vm, a, a.long(2), a.long(3))),
            ("scheduleAtFixedRate", "(Ljava/util/TimerTask;Ljava/util/Date;", |vm, a| schedule(vm, a, from_now(vm, a.at(2)), a.long(3))),
            ("scheduleAtFixedRate", "", |vm, a| schedule(vm, a, a.long(2), a.long(3))),
            ("cancel", "", |vm, a| {
                let id = timer_of(vm, a.this())?;
                if let Some(thread) = vm.thread_mut(id) {
                    thread.timers.clear();
                }
                vm.threads.remove(&id);
                Ok(Value::Nothing)
            }),
        ],
    ),
    (
        "java/util/TimerTask",
        &[("cancel", "", |vm, a| Ok(Value::of(vm.cancel_task(a.this())))), ("scheduledExecutionTime", "", |vm, _| Ok(Value::Long(vm.time_ms())))],
    ),
    (
        "java/util/Random",
        &[
            ("<init>", "()", |vm, a| {
                let seed = super::math::random(vm) as i64;
                set_seed(vm, a.this(), seed)
            }),
            ("<init>", "(J)", |vm, a| set_seed(vm, a.this(), a.long(1))),
            ("<init>", "", |vm, a| {
                let seed = super::math::random(vm) as i64;
                set_seed(vm, a.this(), seed)
            }),
            ("setSeed", "(J)", |vm, a| set_seed(vm, a.this(), a.long(1))),
            ("setSeed", "", nothing),
            ("nextInt", "()", |vm, a| Ok(Value::Int(next_bits(vm, a.this(), 32)))),
            ("nextInt", "", |vm, a| next_below(vm, a.this(), a.int(1))),
            ("nextLong", "", |vm, a| {
                let high = i64::from(next_bits(vm, a.this(), 32));
                Ok(Value::Long((high << 32).wrapping_add(i64::from(next_bits(vm, a.this(), 32)))))
            }),
            ("nextBoolean", "", |vm, a| Ok(Value::of(next_bits(vm, a.this(), 1) != 0))),
            ("nextFloat", "", |vm, a| Ok(Value::Float(next_bits(vm, a.this(), 24) as f32 / (1u32 << 24) as f32))),
            ("nextDouble", "", |vm, a| {
                let high = i64::from(next_bits(vm, a.this(), 26)) << 27;
                Ok(Value::Double((high + i64::from(next_bits(vm, a.this(), 27))) as f64 / (1u64 << 53) as f64))
            }),
            ("nextBytes", "", |vm, a| {
                let length = vm.payload(a.at(1))?.array_length().unwrap_or(0);
                let data: Vec<i8> = (0..length).map(|_| next_bits(vm, a.this(), 8) as i8).collect();
                vm.charge(length);
                *vm.payload_mut(a.at(1))? = Payload::Bytes(data);
                Ok(Value::Nothing)
            }),
        ],
    ),
    (
        "java/util/BitSet",
        &[
            ("<init>", "", nothing),
            ("get", "", |vm, a| bit(vm, a.this(), a.int(1)).map(Value::of)),
            ("set", "(I)", |vm, a| set_bit(vm, a.this(), a.int(1), true).map(|()| Value::Nothing)),
            ("set", "(IZ)", |vm, a| set_bit(vm, a.this(), a.int(1), a.flag(2)).map(|()| Value::Nothing)),
            ("clear", "(I)", |vm, a| set_bit(vm, a.this(), a.int(1), false).map(|()| Value::Nothing)),
            ("clear", "()", |vm, a| {
                bits(vm, a.this())?.clear();
                Ok(Value::Nothing)
            }),
            ("cardinality", "", |vm, a| Ok(bit_count(counted_bits(vm, a.this())?.iter().map(|word| word.count_ones() as usize).sum()))),
            ("isEmpty", "", |vm, a| Ok(Value::of(counted_bits(vm, a.this())?.iter().all(|word| *word == 0)))),
            ("length", "", |vm, a| {
                let words = counted_bits(vm, a.this())?;
                let top = words.iter().enumerate().rev().find(|(_, word)| **word != 0).map(|(at, word)| at * 64 + 64 - word.leading_zeros() as usize);
                Ok(bit_count(top.unwrap_or(0)))
            }),
            ("size", "", |vm, a| Ok(bit_count(bits(vm, a.this())?.len() * 64))),
            ("nextSetBit", "", |vm, a| next_bit(vm, a, true)),
            ("nextClearBit", "", |vm, a| next_bit(vm, a, false)),
            ("or", "", |vm, a| combine(vm, a, |x, y| x | y)),
            ("and", "", |vm, a| combine(vm, a, |x, y| x & y)),
            ("xor", "", |vm, a| combine(vm, a, |x, y| x ^ y)),
            ("andNot", "", |vm, a| combine(vm, a, |x, y| x & !y)),
        ],
    ),
    (
        "java/util/Date",
        &[
            ("<init>", "()", |vm, a| {
                vm.set_field(a.this(), "time", Value::Long(vm.time_ms()));
                Ok(Value::Nothing)
            }),
            ("<init>", "(J)", set_time),
            ("getTime", "", |vm, a| Ok(vm.field(a.this(), "time"))),
            ("setTime", "", set_time),
            ("before", "", |vm, a| Ok(Value::of(vm.field_long(a.this(), "time") < vm.field_long(a.at(1), "time")))),
            ("after", "", |vm, a| Ok(Value::of(vm.field_long(a.this(), "time") > vm.field_long(a.at(1), "time")))),
            ("compareTo", "", |vm, a| Ok(Value::Int(vm.field_long(a.this(), "time").cmp(&vm.field_long(a.at(1), "time")) as i32))),
            ("equals", "", super::lang::value_equals),
            ("hashCode", "", super::lang::value_hash),
        ],
    ),
    (
        "java/util/Calendar",
        &[
            ("getInstance", "", |vm, _| {
                let time = Value::Long(vm.time_ms());
                vm.make("java/util/GregorianCalendar", &[("time", time)]).map(Value::Ref)
            }),
            ("get", "", |vm, a| Ok(Value::Int(calendar_field(vm.field_long(a.this(), "time"), a.int(1)) as i32))),
            ("getTime", "", |vm, a| {
                let time = vm.field(a.this(), "time");
                vm.make("java/util/Date", &[("time", time)]).map(Value::Ref)
            }),
            ("setTime", "", |vm, a| {
                let time = vm.field(a.at(1), "time");
                vm.set_field(a.this(), "time", time);
                Ok(Value::Nothing)
            }),
            ("getTimeInMillis", "", |vm, a| Ok(vm.field(a.this(), "time"))),
            ("setTimeInMillis", "", set_time),
            ("setTimeZone", "", nothing),
        ],
    ),
    (
        "java/util/GregorianCalendar",
        &[("<init>", "()", |vm, a| {
            vm.set_field(a.this(), "time", Value::Long(vm.time_ms()));
            Ok(Value::Nothing)
        })],
    ),
    (
        "java/util/TimeZone",
        &[
            ("getDefault", "", |vm, _| vm.single("java/util/TimeZone")),
            ("getTimeZone", "", |vm, _| vm.single("java/util/TimeZone")),
            ("setDefault", "", nothing),
        ],
    ),
    (
        "java/util/Locale",
        &[
            ("<init>", "", |vm, a| {
                vm.set_field(a.this(), "language", a.value(1));
                vm.set_field(a.this(), "country", if a.len() > 2 { a.value(2) } else { NULL });
                Ok(Value::Nothing)
            }),
            ("getDefault", "", default_locale),
            ("getLanguage", "", |vm, a| locale_part(vm, a.this(), "language")),
            ("getCountry", "", |vm, a| locale_part(vm, a.this(), "country")),
            ("toString", "", |vm, a| {
                let (language, country) = (vm.text_or_empty(vm.field_ref(a.this(), "language")), vm.text_or_empty(vm.field_ref(a.this(), "country")));
                vm.string(&if country.is_empty() { language } else { format!("{language}_{country}") })
            }),
            ("equals", "", super::lang::value_equals),
            ("hashCode", "", super::lang::value_hash),
        ],
    ),
    (
        "java/util/EventObject",
        &[
            ("<init>", "", |vm, a| {
                if a.at(1).is_null() {
                    return raise(Exc::IllegalArgument, "null source");
                }
                vm.set_field(a.this(), "source", a.value(1));
                Ok(Value::Nothing)
            }),
            ("getSource", "", |vm, a| Ok(vm.field(a.this(), "source"))),
            ("toString", "", |vm, a| {
                let source = vm.field_ref(a.this(), "source");
                let source = String::from_utf16_lossy(&vm.display(source)?);
                let name = vm.class_text(a.this()).replace('/', ".");
                vm.string(&format!("{name}[source={source}]"))
            }),
        ],
    ),
    ("java/util/ResourceBundle", &[("getString", "", null)]),
    (
        "java/lang/ThreadLocal",
        &[
            ("get", "", |vm, a| {
                if vm.field_int(a.this(), "set") == 0 {
                    let value = vm.call(a.this(), "initialValue", "()Ljava/lang/Object;", &[])?;
                    vm.set_field(a.this(), "value", value);
                    vm.set_field(a.this(), "set", Value::Int(1));
                }
                Ok(vm.field(a.this(), "value"))
            }),
            ("initialValue", "", null),
            ("set", "", |vm, a| {
                vm.set_field(a.this(), "value", a.value(1));
                vm.set_field(a.this(), "set", Value::Int(1));
                Ok(Value::Nothing)
            }),
        ],
    ),
];

fn set_time(vm: &mut Vm, a: &[Value]) -> Outcome {
    vm.set_field(a.this(), "time", a.value(1));
    Ok(Value::Nothing)
}

fn default_locale(vm: &mut Vm, _: &[Value]) -> Outcome {
    let (language, country) = (vm.string("en")?, vm.string("US")?);
    vm.make("java/util/Locale", &[("language", language), ("country", country)]).map(Value::Ref)
}

fn locale_part(vm: &mut Vm, r: Ref, part: &str) -> Outcome {
    match vm.field_ref(r, part) {
        text if text.is_null() => vm.string(""),
        text => Ok(Value::Ref(text)),
    }
}

/// A boxed integer.
pub(super) fn integer(vm: &mut Vm, value: i32) -> Outcome<Ref> {
    match boxed(vm, "java/lang/Integer", Value::Int(value))? {
        Value::Ref(r) => Ok(r),
        _ => Ok(Ref::NULL),
    }
}

pub(super) const STATICS: Statics = &[
    (
        "java/util/Collections",
        &[
            ("EMPTY_LIST", |vm, _| new_list(vm, Vec::new()).map(Value::Ref)),
            ("EMPTY_SET", |vm, _| vm.make("java/util/HashSet", &[]).map(Value::Ref)),
            ("EMPTY_MAP", |vm, _| vm.make("java/util/HashMap", &[]).map(Value::Ref)),
        ],
    ),
    ("java/util/Locale", &[("ENGLISH", default_locale), ("US", default_locale)]),
];
