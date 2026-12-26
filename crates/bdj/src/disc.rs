//! How a run reads the disc: a trait the caller implements.
//!
//! Paths are relative to the disc root, use `/` and never start with one or
//! hold `.` or `..`: the interpreter resolves those itself, so a path from
//! disc code cannot name a file outside the tree.
//!
//! Names are asked for as the disc's own files and code spell them, such as
//! `BDMV/index.bdmv`, and a disc is read without regard to case. A tree whose
//! names have another case than that, such as one listed in upper case, has to
//! find them without regard to case.

use std::collections::BTreeMap;
use std::rc::Rc;

/// One entry of a directory listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscEntry {
    pub name: String,
    pub kind: EntryKind,
}

/// What a disc path is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    File { size: u64 },
    Directory,
}

/// A disc file that exists but could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadFault;

/// The files of a disc, without its streams.
///
/// `BDMV/STREAM` may be listed by [`DiscTree::list`] with names and sizes;
/// [`DiscTree::read`] is never called for a file in it.
pub trait DiscTree {
    /// What the path is, `None` when nothing is there.
    fn stat(&self, path: &str) -> Option<EntryKind>;
    /// The whole file. Called only for a path whose `stat` gave a file of an
    /// allowed size.
    fn read(&self, path: &str) -> Result<Vec<u8>, ReadFault>;
    /// The entries of a directory, in any order; empty when there is none.
    fn list(&self, path: &str) -> Vec<DiscEntry>;
}

/// A disc held in memory. Its size is what the caller put in.
#[derive(Clone, Debug, Default)]
pub struct MemoryDisc {
    files: BTreeMap<String, Rc<[u8]>>,
}

impl MemoryDisc {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds or replaces a file at a path relative to the root.
    pub fn insert(&mut self, path: impl Into<String>, data: impl Into<Rc<[u8]>>) {
        self.files.insert(path.into(), data.into());
    }
}

impl DiscTree for MemoryDisc {
    fn stat(&self, path: &str) -> Option<EntryKind> {
        if let Some(data) = self.files.get(path) {
            return Some(EntryKind::File { size: data.len() as u64 });
        }
        if path.is_empty() {
            return Some(EntryKind::Directory);
        }
        let prefix = format!("{path}/");
        self.files.range(prefix.clone()..).next().filter(|(name, _)| name.starts_with(&prefix)).map(|_| EntryKind::Directory)
    }

    fn read(&self, path: &str) -> Result<Vec<u8>, ReadFault> {
        self.files.get(path).map(|data| data.to_vec()).ok_or(ReadFault)
    }

    fn list(&self, path: &str) -> Vec<DiscEntry> {
        let prefix = if path.is_empty() { String::new() } else { format!("{path}/") };
        let mut entries: Vec<DiscEntry> = Vec::new();
        for (name, data) in self.files.range(prefix.clone()..).take_while(|(name, _)| name.starts_with(&prefix)) {
            let rest = name.get(prefix.len()..).unwrap_or_default();
            let entry = match rest.split_once('/') {
                Some((directory, _)) => DiscEntry { name: directory.to_string(), kind: EntryKind::Directory },
                None => DiscEntry { name: rest.to_string(), kind: EntryKind::File { size: data.len() as u64 } },
            };
            // Files of one directory are neighbours in the map.
            if entries.last() != Some(&entry) {
                entries.push(entry);
            }
        }
        entries
    }
}

/// Resolves `.`, `..`, doubled and backward separators. The result starts
/// with `/` and never climbs above it.
pub(crate) fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    let mut out = String::with_capacity(path.len() + 1);
    for part in &parts {
        out.push('/');
        out.push_str(part);
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}
