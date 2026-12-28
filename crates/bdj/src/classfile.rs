//! Class files, versions 45 to 52: the constant pool, fields and methods.
//!
//! Attributes other than `Code`, `ConstantValue` and `Exceptions` tables are
//! skipped. Every collection here is bounded by the file it was read from:
//! an element is only stored once its bytes were read.

use crate::bytes::{Ended, Reader};
use crate::error::ClassFault;
use std::collections::BTreeMap;
use std::rc::Rc;

pub(crate) const ACC_STATIC: u16 = 0x0008;
pub(crate) const ACC_SYNCHRONIZED: u16 = 0x0020;
pub(crate) const ACC_NATIVE: u16 = 0x0100;
pub(crate) const ACC_INTERFACE: u16 = 0x0200;
pub(crate) const ACC_ABSTRACT: u16 = 0x0400;

#[derive(Clone, Debug)]
pub(crate) enum Constant {
    /// Decoded from the class file's own form of UTF-8, which can hold
    /// unpaired surrogates and so is kept as UTF-16 where it is a string.
    Text(Rc<[u16]>),
    Int(i32),
    Float(f32),
    Long(i64),
    Double(f64),
    Class(u16),
    String(u16),
    Member {
        class: u16,
        name_and_type: u16,
    },
    NameAndType {
        name: u16,
        descriptor: u16,
    },
    /// A constant only `invokedynamic` uses, or the second half of a wide one.
    Unused,
}

#[derive(Debug)]
pub(crate) struct Field {
    pub access: u16,
    pub name: Rc<str>,
    pub descriptor: Rc<str>,
    pub constant: Option<u16>,
}

#[derive(Debug)]
pub(crate) struct Method {
    pub access: u16,
    pub name: Rc<str>,
    pub descriptor: Rc<str>,
    pub body: Option<Body>,
}

#[derive(Debug)]
pub(crate) struct Body {
    pub max_stack: u16,
    pub max_locals: u16,
    pub code: Vec<u8>,
    pub handlers: Vec<RawHandler>,
}

/// An exception table row, in byte offsets.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawHandler {
    pub start: u16,
    pub end: u16,
    pub handler: u16,
    pub catch: u16,
}

#[derive(Debug)]
pub(crate) struct ClassFile {
    pub access: u16,
    pub name: Rc<str>,
    pub superclass: Option<Rc<str>>,
    pub interfaces: Vec<Rc<str>>,
    pub fields: Vec<Field>,
    pub methods: Vec<Method>,
    pub pool: Vec<Constant>,
    /// Memory all of it takes, about.
    pub bytes: usize,
}

/// The texts of a constant pool while a class is read. Members share the
/// text of an entry they all name, and a descriptor is checked once.
struct Texts<'a> {
    pool: &'a [Constant],
    known: BTreeMap<u16, Rc<str>>,
    /// Whether an entry is the descriptor of a field, or of a method.
    checked: BTreeMap<(u16, bool), bool>,
}

impl Texts<'_> {
    fn text(&mut self, index: u16) -> Result<Rc<str>, ClassFault> {
        if let Some(text) = self.known.get(&index) {
            return Ok(text.clone());
        }
        let Some(Constant::Text(units)) = self.pool.get(usize::from(index)) else { return Err(ClassFault::PoolIndex) };
        let decoded = text(units);
        self.known.insert(index, decoded.clone());
        Ok(decoded)
    }

    fn class_name(&mut self, index: u16) -> Result<Rc<str>, ClassFault> {
        match self.pool.get(usize::from(index)) {
            Some(Constant::Class(name)) => self.text(*name),
            _ => Err(ClassFault::PoolIndex),
        }
    }

    fn descriptor(&mut self, index: u16, is_method: bool) -> Result<Rc<str>, ClassFault> {
        let descriptor = self.text(index)?;
        let is_good = self
            .checked
            .entry((index, is_method))
            .or_insert_with(|| if is_method { Signature::parse(&descriptor).is_some() } else { value_size(&descriptor).is_some() });
        if *is_good { Ok(descriptor) } else { Err(ClassFault::Descriptor) }
    }

    fn attribute<'a>(&mut self, reader: &mut Reader<'a>) -> Result<(Rc<str>, Reader<'a>), ClassFault> {
        // An attribute whose name is damaged is still skipped by its length.
        let name = self.text(reader.u16()?).unwrap_or_else(|_| "".into());
        let length = reader.u32()? as usize;
        Ok((name, Reader::new(reader.take(length)?)))
    }

    fn bytes(&self) -> usize {
        let units: usize = self.pool.iter().map(|constant| if let Constant::Text(units) = constant { units.len() * 2 } else { 0 }).sum();
        size_of_val(self.pool) + units + self.known.values().map(|text| text.len()).sum::<usize>()
    }
}

impl From<Ended> for ClassFault {
    fn from(_: Ended) -> Self {
        ClassFault::Truncated
    }
}

fn decode_text(bytes: &[u8]) -> Rc<[u16]> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut rest = bytes.iter().copied();
    while let Some(first) = rest.next() {
        let unit = match first {
            0xc0..=0xdf => u16::from(first & 0x1f) << 6 | u16::from(rest.next().unwrap_or(0) & 0x3f),
            0xe0..=0xef => u16::from(first & 0x0f) << 12 | u16::from(rest.next().unwrap_or(0) & 0x3f) << 6 | u16::from(rest.next().unwrap_or(0) & 0x3f),
            byte => u16::from(byte),
        };
        out.push(unit);
    }
    out.into()
}

pub(crate) fn text(units: &[u16]) -> Rc<str> {
    String::from_utf16_lossy(units).into()
}

impl ClassFile {
    pub fn parse(data: &[u8]) -> Result<ClassFile, ClassFault> {
        let mut reader = Reader::new(data);
        if reader.u32()? != 0xcafe_babe {
            return Err(ClassFault::Signature);
        }
        reader.skip(2)?;
        if !(45..=52).contains(&reader.u16()?) {
            return Err(ClassFault::Version);
        }
        let pool = parse_pool(&mut reader)?;
        let mut texts = Texts { pool: &pool, known: BTreeMap::new(), checked: BTreeMap::new() };
        let access = reader.u16()?;
        let name = texts.class_name(reader.u16()?)?;
        let superclass = match reader.u16()? {
            0 => None,
            index => Some(texts.class_name(index)?),
        };
        let mut interfaces = Vec::new();
        for _ in 0..reader.u16()? {
            interfaces.push(texts.class_name(reader.u16()?)?);
        }
        let mut fields = Vec::new();
        for _ in 0..reader.u16()? {
            let (access, name, index) = (reader.u16()?, texts.text(reader.u16()?)?, reader.u16()?);
            texts.text(index)?;
            let mut constant = None;
            for _ in 0..reader.u16()? {
                let (attribute, mut body) = texts.attribute(&mut reader)?;
                if &*attribute == "ConstantValue" {
                    constant = Some(body.u16()?);
                }
            }
            fields.push(Field { access, name, descriptor: texts.descriptor(index, false)?, constant });
        }
        let mut methods = Vec::new();
        for _ in 0..reader.u16()? {
            let (access, name, index) = (reader.u16()?, texts.text(reader.u16()?)?, reader.u16()?);
            texts.text(index)?;
            let mut body = None;
            for _ in 0..reader.u16()? {
                let (attribute, mut data) = texts.attribute(&mut reader)?;
                if &*attribute == "Code" && body.is_none() {
                    body = Some(parse_body(&mut data)?);
                }
            }
            methods.push(Method { access, name, descriptor: texts.descriptor(index, true)?, body });
        }
        let bodies: usize = methods.iter().filter_map(|method| method.body.as_ref()).map(|body| body.code.len() + size_of_val(&*body.handlers)).sum();
        let bytes = texts.bytes() + size_of_val(&*fields) + size_of_val(&*methods) + bodies;
        Ok(ClassFile { access, name, superclass, interfaces, fields, methods, pool, bytes })
    }

    pub fn constant(&self, index: u16) -> Option<&Constant> {
        self.pool.get(usize::from(index))
    }

    pub fn text_units(&self, index: u16) -> Result<Rc<[u16]>, ClassFault> {
        match self.constant(index) {
            Some(Constant::Text(units)) => Ok(units.clone()),
            _ => Err(ClassFault::PoolIndex),
        }
    }

    fn text(&self, index: u16) -> Result<Rc<str>, ClassFault> {
        self.text_units(index).map(|units| text(&units))
    }

    pub fn class_name(&self, index: u16) -> Result<Rc<str>, ClassFault> {
        match self.constant(index) {
            Some(Constant::Class(name)) => self.text(*name),
            _ => Err(ClassFault::PoolIndex),
        }
    }

    /// The class, name and descriptor of a field or method constant.
    pub fn member_ref(&self, index: u16) -> Result<(Rc<str>, Rc<str>, Rc<str>), ClassFault> {
        let Some(Constant::Member { class, name_and_type }) = self.constant(index) else { return Err(ClassFault::PoolIndex) };
        let Some(Constant::NameAndType { name, descriptor }) = self.constant(*name_and_type) else { return Err(ClassFault::PoolIndex) };
        Ok((self.class_name(*class)?, self.text(*name)?, self.text(*descriptor)?))
    }
}

fn parse_pool(reader: &mut Reader<'_>) -> Result<Vec<Constant>, ClassFault> {
    let count = usize::from(reader.u16()?);
    let mut pool = vec![Constant::Unused];
    while pool.len() < count {
        let mut wide = false;
        let constant = match reader.u8()? {
            1 => {
                let length = usize::from(reader.u16()?);
                Constant::Text(decode_text(reader.take(length)?))
            }
            3 => Constant::Int(reader.u32()? as i32),
            4 => Constant::Float(f32::from_bits(reader.u32()?)),
            5 => {
                wide = true;
                Constant::Long(reader.u64()? as i64)
            }
            6 => {
                wide = true;
                Constant::Double(f64::from_bits(reader.u64()?))
            }
            7 => Constant::Class(reader.u16()?),
            8 => Constant::String(reader.u16()?),
            9..=11 => Constant::Member { class: reader.u16()?, name_and_type: reader.u16()? },
            12 => Constant::NameAndType { name: reader.u16()?, descriptor: reader.u16()? },
            15 => {
                reader.skip(3)?;
                Constant::Unused
            }
            16 => {
                reader.skip(2)?;
                Constant::Unused
            }
            18 => {
                reader.skip(4)?;
                Constant::Unused
            }
            _ => return Err(ClassFault::PoolTag),
        };
        pool.push(constant);
        if wide {
            pool.push(Constant::Unused);
        }
    }
    Ok(pool)
}

fn parse_body(reader: &mut Reader<'_>) -> Result<Body, ClassFault> {
    let (max_stack, max_locals) = (reader.u16()?, reader.u16()?);
    let length = reader.u32()? as usize;
    let code = reader.take(length)?.to_vec();
    let mut handlers = Vec::new();
    for _ in 0..reader.u16()? {
        handlers.push(RawHandler { start: reader.u16()?, end: reader.u16()?, handler: reader.u16()?, catch: reader.u16()? });
    }
    Ok(Body { max_stack, max_locals, code, handlers })
}

/// The type a descriptor letter stands for, as the interpreter keeps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
    Boolean,
    Byte,
    Char,
    Short,
    Int,
    Long,
    Float,
    Double,
    Reference,
}

impl Kind {
    fn of(letter: u8) -> Option<Kind> {
        Some(match letter {
            b'Z' => Kind::Boolean,
            b'B' => Kind::Byte,
            b'C' => Kind::Char,
            b'S' => Kind::Short,
            b'I' => Kind::Int,
            b'J' => Kind::Long,
            b'F' => Kind::Float,
            b'D' => Kind::Double,
            b'L' | b'[' => Kind::Reference,
            _ => return None,
        })
    }
}

/// The length in bytes of the one field type a text starts with.
fn value_size(descriptor: &str) -> Option<usize> {
    let bytes = descriptor.as_bytes();
    let dimensions = bytes.iter().take_while(|byte| **byte == b'[').count();
    if dimensions > 255 {
        return None;
    }
    match bytes.get(dimensions)? {
        b'L' => bytes.iter().position(|byte| *byte == b';').map(|end| end + 1),
        letter => Kind::of(*letter).map(|_| dimensions + 1),
    }
}

pub(crate) fn field_kind(descriptor: &str) -> Kind {
    descriptor.bytes().next().and_then(Kind::of).unwrap_or(Kind::Reference)
}

/// A method descriptor taken apart. `result` is `None` for `void`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Signature {
    pub arguments: Vec<Kind>,
    pub result: Option<Kind>,
}

impl Signature {
    pub fn parse(descriptor: &str) -> Option<Signature> {
        let (inside, result) = descriptor.strip_prefix('(')?.split_once(')')?;
        let mut arguments = Vec::new();
        let mut rest = inside;
        while !rest.is_empty() {
            let size = value_size(rest)?;
            arguments.push(field_kind(rest));
            rest = rest.get(size..)?;
        }
        if arguments.len() > 255 {
            return None;
        }
        let result = if result == "V" { None } else { value_size(result).filter(|size| *size == result.len()).map(|_| Some(field_kind(result)))? };
        Some(Signature { arguments, result })
    }
}
