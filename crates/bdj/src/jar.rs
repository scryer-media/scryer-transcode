//! JAR files: the central directory of a ZIP archive, and entries unpacked
//! one at a time when a class or resource is asked for.
//!
//! The archive's own bytes are the only thing kept; the entry map grows with
//! the entries the directory lists, bounded by [`crate::Limits`].

use crate::bytes::{Ended, Reader};
use crate::error::FileFault;
use crate::limits::{LimitKind, Limits};
use std::collections::BTreeMap;
use std::rc::Rc;

#[derive(Debug)]
pub(crate) struct Jar {
    data: Rc<[u8]>,
    entries: BTreeMap<String, Entry>,
    /// Memory all of it takes, about.
    bytes: usize,
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    method: u16,
    packed: usize,
    unpacked: usize,
    header: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JarFault {
    File(FileFault),
    Limit(LimitKind),
}

impl From<Ended> for JarFault {
    fn from(_: Ended) -> Self {
        JarFault::File(FileFault::Truncated)
    }
}

const END_RECORD: [u8; 4] = *b"PK\x05\x06";
const DIRECTORY_ENTRY: u32 = 0x0201_4b50;
const LOCAL_HEADER: u32 = 0x0403_4b50;
/// The end record is 22 bytes and a comment of up to 65,535.
const END_SEARCH: usize = 22 + 65_535;

impl Jar {
    pub fn open(data: Rc<[u8]>, limits: &Limits) -> Result<Jar, JarFault> {
        let from = data.len().saturating_sub(END_SEARCH);
        let tail = data.get(from..).unwrap_or_default();
        let end = tail.windows(4).rposition(|window| window == END_RECORD).ok_or(JarFault::File(FileFault::Signature))?;
        let mut record = Reader::at(&data, from + end)?;
        record.skip(10)?;
        let count = usize::from(record.u16_le()?);
        record.skip(4)?;
        let directory = record.u32_le()? as usize;
        if count > limits.jar_entries {
            return Err(JarFault::Limit(LimitKind::JarEntries));
        }
        let mut reader = Reader::at(&data, directory).map_err(|_| JarFault::File(FileFault::OutOfRange))?;
        let mut entries = BTreeMap::new();
        for _ in 0..count {
            if reader.u32_le()? != DIRECTORY_ENTRY {
                return Err(JarFault::File(FileFault::Signature));
            }
            reader.skip(6)?;
            let method = reader.u16_le()?;
            reader.skip(8)?;
            let packed = reader.u32_le()? as usize;
            let unpacked = reader.u32_le()? as usize;
            let (name, extra, comment) = (reader.u16_le()?, reader.u16_le()?, reader.u16_le()?);
            reader.skip(8)?;
            let header = reader.u32_le()? as usize;
            let name = String::from_utf8_lossy(reader.take(usize::from(name))?).into_owned();
            reader.skip(usize::from(extra) + usize::from(comment))?;
            if !name.ends_with('/') {
                entries.insert(name, Entry { method, packed, unpacked, header });
            }
        }
        let names: usize = entries.keys().map(|name: &String| name.len()).sum();
        let bytes = data.len() + names + entries.len() * size_of::<(String, Entry)>();
        Ok(Jar { data, entries, bytes })
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn size(&self, name: &str) -> Option<u64> {
        self.entries.get(name).map(|entry| entry.unpacked as u64)
    }

    /// The names that start with a prefix, in order.
    pub fn names<'a>(&'a self, prefix: &'a str) -> impl Iterator<Item = &'a str> {
        self.entries.range(prefix.to_string()..).map(|(name, _)| name.as_str()).take_while(move |name| name.starts_with(prefix))
    }

    pub fn read(&self, name: &str, limits: &Limits) -> Option<Result<Vec<u8>, JarFault>> {
        self.entries.get(name).map(|entry| self.unpack(*entry, limits))
    }

    fn unpack(&self, entry: Entry, limits: &Limits) -> Result<Vec<u8>, JarFault> {
        if entry.unpacked as u64 > limits.jar_entry_bytes {
            return Err(JarFault::Limit(LimitKind::JarEntryBytes));
        }
        let mut reader = Reader::at(&self.data, entry.header)?;
        if reader.u32_le()? != LOCAL_HEADER {
            return Err(JarFault::File(FileFault::Signature));
        }
        reader.skip(22)?;
        let (name, extra) = (reader.u16_le()?, reader.u16_le()?);
        reader.skip(usize::from(name) + usize::from(extra))?;
        let packed = reader.take(entry.packed)?;
        match entry.method {
            0 => Ok(packed.to_vec()),
            8 => miniz_oxide::inflate::decompress_to_vec_with_limit(packed, entry.unpacked).map_err(|_| JarFault::File(FileFault::Inflate)),
            _ => Err(JarFault::File(FileFault::Unsupported)),
        }
    }
}
