//! The files disc code sees: the disc itself, an application's own files,
//! and storage that lives in memory for the run.
//!
//! Storage grows with what the disc writes, the names of its files and
//! directories included, and is bounded by `Limits::storage_bytes`. It and
//! the open JARs are counted with the heap as well.

use crate::disc::{DiscTree, EntryKind, normalize};
use crate::error::BdjError;
use crate::jar::Jar;
use crate::limits::{LimitKind, Limits};
use crate::record::Refusal;
use crate::vm::Vm;
use crate::vm::flow::{Exc, Outcome, raise};
use crate::vm::heap::Held;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

pub(crate) const DISC_ROOT: &str = "/disc";
pub(crate) const PERSISTENT_ROOT: &str = "/persistent";
pub(crate) const BINDING_ROOT: &str = "/binding";
const HOME_ROOT: &str = "/home";

/// Between an archive and a file in it, in the name of an image and in a URL.
const IN_ARCHIVE: &str = "!/";

/// Whether a path of the disc is of its streams, which are never read.
fn is_stream(path: &str) -> bool {
    path.to_ascii_uppercase().starts_with("BDMV/STREAM/")
}

/// The size of a file of the disc, `None` when there is none.
fn file_size(disc: &dyn DiscTree, limits: &Limits, path: &str) -> Result<Option<u64>, BdjError> {
    match disc.stat(path) {
        Some(EntryKind::File { size }) if size > limits.file_bytes => Err(BdjError::Limit { which: LimitKind::FileBytes }),
        Some(EntryKind::File { size }) => Ok(Some(size)),
        Some(EntryKind::Directory) | None => Ok(None),
    }
}

/// A file that has a [`file_size`].
fn read_whole(disc: &dyn DiscTree, limits: &Limits, path: &str) -> Result<Vec<u8>, BdjError> {
    let data = disc.read(path).map_err(|_| BdjError::UnreadableFile { path: path.to_string() })?;
    if data.len() as u64 > limits.file_bytes {
        return Err(BdjError::Limit { which: LimitKind::FileBytes });
    }
    Ok(data)
}

/// The name of a file in an archive, both as [`image_resource`] takes them.
pub(crate) fn name_in_archive(archive: &str, entry: &str) -> String {
    format!("{archive}{IN_ARCHIVE}{entry}")
}

/// The bytes of the image file a [`crate::Label::Image`] names, `None` when
/// the disc has no such file: an image the disc's code made up, from bytes or
/// in storage, has a name of its own that leads nowhere.
///
/// Each call for a file in a JAR reads the JAR, so the caller asks once per
/// name. The limits bound the file, the JAR and what is unpacked from it.
pub fn image_resource(disc: &dyn DiscTree, limits: &Limits, name: &str) -> Result<Option<Vec<u8>>, BdjError> {
    if name.starts_with('/') {
        return Ok(None);
    }
    let (file, entry) = match name.split_once(IN_ARCHIVE) {
        Some((archive, entry)) => (archive, Some(entry)),
        None => (name, None),
    };
    let path = normalize(file);
    let path = path.trim_start_matches('/');
    if is_stream(path) || entry.is_some_and(|entry| entry.ends_with(".class")) || file_size(disc, limits, path)?.is_none() {
        return Ok(None);
    }
    let data = read_whole(disc, limits, path)?;
    let Some(entry) = entry else { return Ok(Some(data)) };
    let damaged = |fault| crate::vm::jar_error(path, fault);
    Jar::open(data.into(), limits).map_err(damaged)?.read(entry, limits).transpose().map_err(damaged)
}

/// A JAR whose files show up as a directory.
#[derive(Clone, Debug)]
pub(crate) struct Mount {
    pub jar_name: Rc<str>,
    pub jar: Rc<Jar>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Files {
    written: BTreeMap<String, Rc<[u8]>>,
    directories: BTreeSet<String>,
    /// The files' data and the names.
    bytes: u64,
    /// The part of `bytes` that is names.
    names: u64,
    /// By directory. One per application started and JAR attached.
    mounts: BTreeMap<String, Mount>,
    jars: BTreeMap<String, Rc<Jar>>,
}

/// Where a path leads.
enum Place<'a> {
    Disc(&'a str),
    Storage,
    Mount(&'a Mount, &'a str),
    Root,
    Elsewhere,
}

fn below<'a>(path: &'a str, root: &str) -> Option<&'a str> {
    let rest = path.strip_prefix(root)?;
    if rest.is_empty() { Some("") } else { rest.strip_prefix('/') }
}

impl Files {
    fn place<'a>(&'a self, path: &'a str) -> Place<'a> {
        if path == "/" || path == HOME_ROOT {
            return Place::Root;
        }
        if let Some(rest) = below(path, DISC_ROOT) {
            return Place::Disc(rest);
        }
        if below(path, PERSISTENT_ROOT).is_some() || below(path, BINDING_ROOT).is_some() {
            return Place::Storage;
        }
        if below(path, HOME_ROOT).is_some() {
            let end = path.get(HOME_ROOT.len() + 1..).and_then(|rest| rest.find('/')).map(|at| at + HOME_ROOT.len() + 1).unwrap_or(path.len());
            if let Some((root, rest)) = path.get(..end).map(|root| (root, path.get(end + 1..).unwrap_or("")))
                && let Some(mount) = self.mounts.get(root)
            {
                return Place::Mount(mount, rest);
            }
        }
        Place::Elsewhere
    }

    /// Shows the files of a JAR under a new directory and names it.
    pub fn mount(&mut self, name: &str, mount: Mount) -> String {
        let root = format!("{HOME_ROOT}/{name}");
        self.mounts.insert(root.clone(), mount);
        root
    }

    /// Makes a directory and those above it. Each has a name of its own.
    pub fn make_directories(&mut self, path: &str, limits: &Limits) -> Result<(), LimitKind> {
        let mut at = String::new();
        for part in path.split('/').filter(|part| !part.is_empty()) {
            at.push('/');
            at.push_str(part);
            if !self.directories.contains(&at) {
                self.take_name(&at, limits)?;
                self.directories.insert(at.clone());
            }
        }
        Ok(())
    }

    fn take(&mut self, bytes: u64, limits: &Limits) -> Result<(), LimitKind> {
        let bytes = self.bytes.saturating_add(bytes);
        if bytes > limits.storage_bytes {
            return Err(LimitKind::StorageBytes);
        }
        self.bytes = bytes;
        Ok(())
    }

    fn take_name(&mut self, name: &str, limits: &Limits) -> Result<(), LimitKind> {
        let bytes = name_bytes(name);
        self.take(bytes, limits)?;
        self.names += bytes;
        Ok(())
    }

    fn drop_name(&mut self, name: &str) {
        let bytes = name_bytes(name);
        self.bytes = self.bytes.saturating_sub(bytes);
        self.names = self.names.saturating_sub(bytes);
    }

    /// Adds what the files take in memory.
    pub fn count(&self, held: &mut Held) {
        let mounts: usize = self.mounts.iter().map(|(root, _)| root.len() + size_of::<(String, Mount)>()).sum();
        held.own = held.own.saturating_add(self.names).saturating_add(mounts as u64);
        held.shared = held.shared.saturating_add(self.bytes.saturating_sub(self.names));
        for jar in self.jars.values().chain(self.mounts.values().map(|mount| &mount.jar)) {
            held.jars.insert(Rc::as_ptr(jar), jar.bytes() as u64);
        }
    }
}

/// What the name of a file or directory takes, its place in the tree
/// included.
fn name_bytes(name: &str) -> u64 {
    (name.len() + 64) as u64
}

impl Vm {
    /// The absolute form of a path disc code gave.
    pub fn absolute(&self, path: &str) -> String {
        if path.starts_with(['/', '\\']) {
            return normalize(path);
        }
        normalize(&format!("{}/{path}", self.home()))
    }

    /// The directory of the current application's own files.
    pub fn home(&self) -> String {
        format!("{HOME_ROOT}/{}", self.current.app.0)
    }

    /// The name of a file in the record, which [`image_resource`] takes: its
    /// path on the disc, or the JAR's and its path in there. A file that is
    /// not of the disc keeps its absolute path.
    pub fn source_name(&self, path: &str) -> String {
        let path = self.absolute(path);
        match self.files.place(&path) {
            Place::Disc(rest) => rest.to_string(),
            Place::Mount(mount, rest) => name_in_archive(&format!("BDMV/JAR/{}.jar", mount.jar_name), rest),
            Place::Storage | Place::Root | Place::Elsewhere => path,
        }
    }

    pub fn stat_file(&mut self, path: &str) -> Option<EntryKind> {
        let path = self.absolute(path);
        let found = match self.files.place(&path) {
            Place::Root => Some(EntryKind::Directory),
            Place::Disc(rest) => self.disc.stat(rest),
            Place::Storage => match self.files.written.get(&path) {
                Some(data) => Some(EntryKind::File { size: data.len() as u64 }),
                None if self.files.directories.contains(&path) || path == PERSISTENT_ROOT || path == BINDING_ROOT => Some(EntryKind::Directory),
                None => None,
            },
            Place::Mount(_, "") => Some(EntryKind::Directory),
            Place::Mount(mount, rest) => match mount.jar.size(rest).filter(|_| !rest.ends_with(".class")) {
                Some(size) => Some(EntryKind::File { size }),
                None => mount.jar.names(&format!("{rest}/")).next().map(|_| EntryKind::Directory),
            },
            Place::Elsewhere => {
                self.record.refuse(self.now, Refusal::FileOutsideDisc);
                None
            }
        };
        self.charge(500);
        found
    }

    pub fn read_file(&mut self, path: &str) -> Outcome<Rc<[u8]>> {
        let path = self.absolute(path);
        self.charge(2_000);
        let mounted = match self.files.place(&path) {
            Place::Root => return raise(Exc::FileNotFound, path),
            Place::Disc(rest) => {
                let rest = rest.to_string();
                if is_stream(&rest) {
                    self.record.refuse(self.now, Refusal::StreamFile);
                    return raise(Exc::FileNotFound, path);
                }
                return match self.read_disc(&rest)? {
                    Some(data) => Ok(data),
                    None => raise(Exc::FileNotFound, path),
                };
            }
            Place::Storage => {
                return match self.files.written.get(&path) {
                    Some(data) => Ok(data.clone()),
                    None => raise(Exc::FileNotFound, path),
                };
            }
            Place::Mount(mount, rest) => (mount.clone(), rest.to_string()),
            Place::Elsewhere => {
                self.record.refuse(self.now, Refusal::FileOutsideDisc);
                return raise(Exc::Security, path);
            }
        };
        let (mount, entry) = mounted;
        match self.unpack(&mount.jar, &mount.jar_name, &entry)? {
            Some(data) if !entry.ends_with(".class") => Ok(data.into()),
            _ => raise(Exc::FileNotFound, path),
        }
    }

    /// A file of the disc tree, `None` when there is none.
    pub fn read_disc(&mut self, path: &str) -> Result<Option<Rc<[u8]>>, BdjError> {
        let Some(size) = file_size(&*self.disc, &self.limits, path)? else { return Ok(None) };
        self.take_disc_bytes(size)?;
        let data = read_whole(&*self.disc, &self.limits, path)?;
        self.charge(data.len() / 256);
        Ok(Some(data.into()))
    }

    /// A JAR of `BDMV/JAR` by its five characters. Opened JARs are kept for
    /// the run; their number is bounded by the files on the disc.
    pub fn open_jar(&mut self, name: &str) -> Result<Option<Rc<Jar>>, BdjError> {
        if let Some(jar) = self.files.jars.get(name) {
            return Ok(Some(jar.clone()));
        }
        let path = format!("BDMV/JAR/{name}.jar");
        let Some(data) = self.read_disc(&path)? else { return Ok(None) };
        let jar = Rc::new(Jar::open(data, &self.limits).map_err(|fault| crate::vm::jar_error(&path, fault))?);
        self.heap.grow_shared(jar.bytes() as u64, &self.limits).map_err(|which| BdjError::Limit { which })?;
        self.files.jars.insert(name.to_string(), jar.clone());
        Ok(Some(jar))
    }

    /// The names in a directory, `None` when it is no directory.
    pub fn list_files(&mut self, path: &str) -> Option<Vec<String>> {
        let path = self.absolute(path);
        if self.stat_file(&path) != Some(EntryKind::Directory) {
            return None;
        }
        let names: Vec<String> = match self.files.place(&path) {
            Place::Root | Place::Elsewhere => Vec::new(),
            Place::Disc(rest) => self.disc.list(rest).into_iter().map(|entry| entry.name).collect(),
            Place::Storage => {
                let stored = self.files.written.len() + self.files.directories.len();
                self.instructions = self.instructions.saturating_add(stored as u64);
                let prefix = format!("{path}/");
                let inside = |other: &String| other.strip_prefix(&prefix).and_then(|rest| rest.split('/').next()).map(str::to_string);
                let names: BTreeSet<String> = self.files.written.keys().chain(&self.files.directories).filter_map(inside).collect();
                names.into_iter().collect()
            }
            Place::Mount(mount, rest) => {
                let prefix = if rest.is_empty() { String::new() } else { format!("{rest}/") };
                let names: BTreeSet<String> = mount
                    .jar
                    .names(&prefix)
                    .filter(|name| !name.ends_with(".class"))
                    .filter_map(|name| name.get(prefix.len()..)?.split('/').next().map(str::to_string))
                    .collect();
                names.into_iter().filter(|name| !name.is_empty()).collect()
            }
        };
        self.charge(names.len() * 8);
        Some(names)
    }

    fn writable(&mut self, path: &str) -> Outcome<String> {
        let path = self.absolute(path);
        if let Place::Storage = self.files.place(&path) {
            return Ok(path);
        }
        self.record.refuse(self.now, Refusal::FileWrite);
        raise(Exc::Security, path)
    }

    pub fn write_file(&mut self, path: &str, data: &[u8]) -> Outcome<()> {
        let path = self.writable(path)?;
        let parent = path.rsplit_once('/').map(|(parent, _)| parent).unwrap_or("/").to_string();
        if self.stat_file(&parent) != Some(EntryKind::Directory) || self.files.directories.contains(&path) {
            return raise(Exc::FileNotFound, path);
        }
        match self.files.written.get(&path).map(|data| data.len() as u64) {
            Some(old) => self.files.bytes = self.files.bytes.saturating_sub(old),
            None => {
                self.files.take_name(&path, &self.limits)?;
                self.grow(path.len() + 64)?;
            }
        }
        self.files.take(data.len() as u64, &self.limits)?;
        self.heap.grow_shared(data.len() as u64, &self.limits)?;
        self.charge(data.len() / 64);
        self.files.written.insert(path, data.into());
        Ok(())
    }

    /// Whether the directory is new.
    pub fn make_directory(&mut self, path: &str, parents: bool) -> Outcome<bool> {
        let path = self.writable(path)?;
        if self.stat_file(&path).is_some() {
            return Ok(false);
        }
        let parent = path.rsplit_once('/').map(|(parent, _)| parent).unwrap_or("/").to_string();
        if !parents && self.stat_file(&parent) != Some(EntryKind::Directory) {
            return Ok(false);
        }
        let before = self.files.names;
        self.files.make_directories(&path, &self.limits)?;
        let names = self.files.names.saturating_sub(before) as usize;
        self.charge(names / 16);
        self.grow(names)?;
        Ok(true)
    }

    pub fn delete_file(&mut self, path: &str) -> Outcome<bool> {
        let path = self.writable(path)?;
        if let Some(data) = self.files.written.remove(&path) {
            self.files.bytes = self.files.bytes.saturating_sub(data.len() as u64);
            self.files.drop_name(&path);
            return Ok(true);
        }
        let empty = self.list_files(&path).is_some_and(|names| names.is_empty());
        let is_gone = empty && self.files.directories.remove(&path);
        if is_gone {
            self.files.drop_name(&path);
        }
        Ok(is_gone)
    }

    pub fn rename_file(&mut self, from: &str, to: &str) -> Outcome<bool> {
        let (from, to) = (self.writable(from)?, self.writable(to)?);
        let Some(data) = self.files.written.get(&from).cloned() else { return Ok(false) };
        if self.stat_file(&to).is_some() {
            return Ok(false);
        }
        self.write_file(&to, &data)?;
        self.delete_file(&from)
    }

    pub fn may_write(&self, path: &str) -> bool {
        let path = self.absolute(path);
        matches!(self.files.place(&path), Place::Storage)
    }
}
