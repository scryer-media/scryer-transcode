//! The disc's files as a folder on this host, and the clip a page is drawn
//! over among them.

use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use scryer_transcode_command::{InputVideoCodec, Source, SourceFormat, disc_stream_file};

/// The longest listing of one folder that is read.
const MAX_ENTRIES: usize = 16_384;
/// A DVD sector.
const SECTOR: u64 = 2048;

/// The clip a page names: a whole file, or sectors of a DVD's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clip<'a> {
    /// The file, by its path on the disc.
    pub file: &'a str,
    /// The clip's first byte in the file.
    pub at: u64,
    /// How many bytes it has; `None` for all there are.
    pub length: Option<u64>,
}

impl<'a> Clip<'a> {
    /// The clip of the disc reader's name for it: `BDMV/STREAM/00002.m2ts`,
    /// or `VIDEO_TS/VTS_01_0.VOB#0-99` for the sectors 0 to 99. `None` when
    /// it names no stream file of a disc.
    pub fn of(name: &'a str) -> Option<Self> {
        let (file, sectors) = match name.split_once('#') {
            Some((file, sectors)) => (file, Some(sectors)),
            None => (name, None),
        };
        if !disc_stream_file(file) {
            return None;
        }
        let Some(sectors) = sectors else { return Some(Self { file, at: 0, length: None }) };
        let (first, last) = sectors.split_once('-')?;
        let (first, last) = (first.parse::<u32>().ok()?, last.parse::<u32>().ok()?);
        let sectors = u64::from(last.checked_sub(first)?) + 1;
        Some(Self { file, at: u64::from(first) * SECTOR, length: Some(sectors * SECTOR) })
    }

    /// What ffmpeg reads it as. A DVD's names its codec, so that its video is
    /// read without being probed.
    pub fn source(&self) -> Source {
        let dvd = self.file.get(..9).is_some_and(|folder| folder.eq_ignore_ascii_case("VIDEO_TS/"));
        let (format, video_codec) = if dvd { (SourceFormat::Mpeg, Some(InputVideoCodec::Mpeg2video)) } else { (SourceFormat::Mpegts, None) };
        Source { format, seek_cs: 0, probe: None, video_codec }
    }
}

/// A disc's files under a folder: those of its menu fetched ahead, those of
/// a read that still goes on, or a finished read's. Links are not followed,
/// and no path leads out of the folder but to a file the caller named
/// ([`Self::with_kept`]).
#[derive(Debug)]
pub struct Files {
    root: PathBuf,
    /// The stream files that are here whole, in upper case; `None` when all
    /// that are in the folder are.
    whole: Option<BTreeSet<String>>,
    /// Stream files that were asked for and are not here whole.
    missed: BTreeSet<String>,
    /// Files of the disc kept elsewhere: by their path in upper case, the
    /// path as the disc gives it, where they are and their length.
    kept: HashMap<String, (String, PathBuf, u64)>,
    listed: HashMap<PathBuf, Listing>,
    /// The folders asked for, by their path in upper case, `kept` included.
    merged: HashMap<String, Listing>,
    open: Option<(String, File)>,
}

/// The names in one folder, and a file's length.
type Listing = Vec<(String, Option<u64>)>;

impl Files {
    /// The files of `root`, the folder that holds `BDMV` or `VIDEO_TS`, all
    /// of them whole.
    pub fn at(root: PathBuf) -> Self {
        Self { root, whole: None, missed: BTreeSet::new(), kept: HashMap::new(), listed: HashMap::new(), merged: HashMap::new(), open: None }
    }

    /// With files of the disc that are elsewhere on this host: each one's
    /// path on the disc, where it is and its length. They stand for whatever
    /// the folder has under the same path.
    pub fn with_kept(mut self, kept: impl IntoIterator<Item = (String, PathBuf, u64)>) -> Self {
        self.kept.extend(kept.into_iter().map(|(path, at, length)| (path.to_ascii_uppercase(), (path, at, length))));
        self
    }

    /// The files of a read that still goes on. Of the stream files only
    /// `whole` can be read; the others are listed, and asking for one is
    /// noted ([`Self::missed`]).
    pub fn arriving(root: PathBuf, whole: impl IntoIterator<Item = String>) -> Self {
        let whole = whole.into_iter().map(|path| path.to_ascii_uppercase()).collect();
        Self { whole: Some(whole), ..Self::at(root) }
    }

    /// The stream files that were asked for and are not here whole.
    pub fn missed(&self) -> &BTreeSet<String> {
        &self.missed
    }

    /// What is directly in the folder `dir`, sorted by name: each name, and
    /// a file's length. The disc's root is the empty path.
    pub fn list(&mut self, dir: &str) -> io::Result<Vec<(String, Option<u64>)>> {
        if self.kept.is_empty() {
            let folder = self.resolve(dir)?;
            return self.entries(&folder).cloned();
        }
        let dir = dir.trim_matches('/');
        let key = dir.to_ascii_uppercase();
        if let Some(found) = self.merged.get(&key) {
            return Ok(found.clone());
        }
        let here = self.resolve(dir).and_then(|folder| self.entries(&folder).cloned());
        let mut all: HashMap<String, (String, Option<u64>)> = HashMap::new();
        for (path, (name, _, length)) in &self.kept {
            let below = if key.is_empty() { Some(path.as_str()) } else { path.strip_prefix(&key).and_then(|rest| rest.strip_prefix('/')) };
            let Some(below) = below else { continue };
            // The two spellings differ in letter case alone.
            let Some(spelled) = name.get(name.len() - below.len()..) else { continue };
            let (first, length) = spelled.split_once('/').map_or((spelled, Some(*length)), |(folder, _)| (folder, None));
            all.insert(first.to_ascii_uppercase(), (first.to_owned(), length));
        }
        match here {
            Ok(entries) => {
                for (name, length) in entries {
                    all.entry(name.to_ascii_uppercase()).or_insert((name, length));
                }
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound || all.is_empty() => return Err(e),
            Err(_) => {}
        }
        let mut entries: Listing = all.into_values().collect();
        entries.sort_unstable();
        self.merged.insert(key, entries.clone());
        Ok(entries)
    }

    /// Read from `file` at `offset`; zero bytes past its end.
    pub fn read_at(&mut self, file: &str, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if self.open.as_ref().is_none_or(|(name, _)| name != file) {
            let path = self.file(file)?;
            self.open = Some((file.to_owned(), File::open(path)?));
        }
        let Some((_, open)) = &mut self.open else { return Err(io::ErrorKind::NotFound.into()) };
        open.seek(SeekFrom::Start(offset))?;
        open.read(buf)
    }

    /// Where the file `path` of the disc is on this host. Letter case does
    /// not count: a disc names its files in either.
    pub fn file(&mut self, path: &str) -> io::Result<PathBuf> {
        if disc_stream_file(path) && self.whole.as_ref().is_some_and(|whole| !whole.contains(&path.to_ascii_uppercase())) {
            self.missed.insert(path.to_owned());
            return Err(io::ErrorKind::NotFound.into());
        }
        if let Some((_, at, _)) = self.kept.get(&path.to_ascii_uppercase()) {
            return Ok(at.clone());
        }
        let found = self.resolve(path)?;
        // The listing left links out, so this is the file itself.
        if std::fs::symlink_metadata(&found)?.is_file() { Ok(found) } else { Err(io::ErrorKind::NotFound.into()) }
    }

    /// Follow `path` a name at a time, each one a name its folder lists.
    fn resolve(&mut self, path: &str) -> io::Result<PathBuf> {
        let mut at = self.root.clone();
        for part in path.split('/').filter(|part| !part.is_empty()) {
            let entries = self.entries(&at)?;
            let exact = entries.iter().find(|(name, _)| name == part);
            let found = exact.or_else(|| entries.iter().find(|(name, _)| name.eq_ignore_ascii_case(part)));
            let name = found.map(|(name, _)| name.clone()).ok_or(io::ErrorKind::NotFound)?;
            at.push(name);
        }
        Ok(at)
    }

    fn entries(&mut self, folder: &Path) -> io::Result<&Listing> {
        if !self.listed.contains_key(folder) {
            let mut entries = Vec::new();
            for entry in std::fs::read_dir(folder)?.take(MAX_ENTRIES) {
                let entry = entry?;
                let Ok(name) = entry.file_name().into_string() else { continue };
                // Not followed: `DirEntry` describes a link itself.
                let found = entry.metadata()?;
                if found.is_dir() {
                    entries.push((name, None));
                } else if found.is_file() {
                    entries.push((name, Some(found.len())));
                }
            }
            entries.sort_unstable();
            self.listed.insert(folder.to_path_buf(), entries);
        }
        self.listed.get(folder).ok_or_else(|| io::ErrorKind::NotFound.into())
    }
}
