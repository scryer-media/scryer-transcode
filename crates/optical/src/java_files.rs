//! The files a Blu-ray's Java menu is run from, taken off the disc in one
//! go so that the drive is not needed while it runs.
//!
//! The disc has them unscrambled. The helper that has the drive open
//! ([`crate::menu_clips`]) copies them into one file of its own, a piece at
//! a time: how many there are, then each file's path, length and bytes. The
//! worker reads that file back, and holds at most [`MAX_BYTES`]. A read that
//! left its files in a folder gives them from there ([`JavaFiles::in_folder`]),
//! within the same bounds.

use std::cell::{Cell, RefCell};
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};

use mediaprobe::DiscReader;
use scryer_transcode_link::menu_pages::{MenuPagesFault, NoPage};
use scryer_transcode_link::navigation_fault::{NavigationFault, NavigationFaultKind};

use crate::unread::io_fault;

/// The longest one.
const MAX_FILE_BYTES: u64 = 64 << 20;
/// The most bytes of all of them.
const MAX_BYTES: u64 = 256 << 20;
/// The most files.
const MAX_FILES: usize = 8_192;
/// The longest path, in bytes.
const MAX_PATH: usize = 1_024;
/// The most names looked at in a folder and below it.
const MAX_NAMES: usize = 65_536;
/// The most folders deep a file is looked for.
const MAX_DEPTH: usize = 16;
/// How much is read from the disc at once.
const PIECE: usize = 512 << 10;

/// Whether the file at `path` of a disc is one its Java menu may ask for:
/// the program, its archives and images, and the playlists it starts. Never
/// a clip.
fn is_wanted(path: &str) -> bool {
    if path.len() > MAX_PATH || path.split('/').any(|part| matches!(part, "" | "." | "..")) {
        return false;
    }
    let upper = path.to_ascii_uppercase();
    if upper.split('/').any(|part| part == "BACKUP") {
        return false;
    }
    let Some((top, rest)) = upper.split_once('/') else { return false };
    match (top, rest.split_once('/')) {
        ("CERTIFICATE", _) => true,
        ("BDMV", None) => matches!(rest, "INDEX.BDMV" | "MOVIEOBJECT.BDMV"),
        ("BDMV", Some(("JAR" | "META", _))) => true,
        ("BDMV", Some(("BDJO" | "AUXDATA", name))) => !name.contains('/'),
        ("BDMV", Some(("PLAYLIST", name))) => !name.contains('/') && name.ends_with(".MPLS"),
        ("BDMV", Some(("CLIPINF", name))) => !name.contains('/') && name.ends_with(".CLPI"),
        _ => false,
    }
}

/// Whether the file at `path` starts a Java title.
fn is_program(path: &str) -> bool {
    let path = path.to_ascii_uppercase();
    path.starts_with("BDMV/BDJO/") && path.ends_with(".BDJO")
}

fn fits(count: usize, lengths: impl Iterator<Item = u64>) -> bool {
    let mut left = MAX_BYTES;
    count <= MAX_FILES && { lengths }.all(|length| {
        let is_short = length <= MAX_FILE_BYTES && length <= left;
        left = left.saturating_sub(length);
        is_short
    })
}

/// The file at `path`, `length` long, could not be read; `at` how far it was.
fn unread(path: &str, length: u64, at: Option<u64>, error: &io::Error) -> NoPage {
    let fault = NavigationFault { length: Some(length), offset: at, io: Some(io_fault(error)), ..NavigationFault::new(NavigationFaultKind::FileNotRead) };
    NoPage { fault: MenuPagesFault::FileUnreadable, file: Some(fault.naming(path)) }
}

/// The files of `disc` to copy, from its list alone; `None` when it has no
/// Java menu. More or longer ones than are taken are refused before any is
/// read.
pub(crate) fn listed<R: Read + Seek>(disc: &RefCell<DiscReader<R>>) -> Option<Result<Vec<(String, u64)>, MenuPagesFault>> {
    let disc = disc.borrow();
    let files: Vec<(String, u64)> = disc.files().filter(|(path, _)| is_wanted(path)).map(|(path, length)| (path.to_owned(), length)).collect();
    if !files.iter().any(|(path, _)| is_program(path)) {
        return None;
    }
    Some(if fits(files.len(), files.iter().map(|(_, length)| *length)) { Ok(files) } else { Err(MenuPagesFault::LimitReached) })
}

/// Copy `files` of `disc` to `out`.
pub(crate) fn copy<R: Read + Seek>(disc: &RefCell<DiscReader<R>>, files: &[(String, u64)], out: &mut impl Write) -> Result<(), NoPage> {
    let unwritten = |_| MenuPagesFault::Other;
    let mut disc = disc.borrow_mut();
    let mut piece = vec![0; PIECE];
    let count = u32::try_from(files.len()).map_err(|_| MenuPagesFault::LimitReached)?;
    out.write_all(&count.to_le_bytes()).map_err(unwritten)?;
    for (path, length) in files {
        let path_length = u16::try_from(path.len()).map_err(|_| MenuPagesFault::LimitReached)?;
        out.write_all(&path_length.to_le_bytes()).and_then(|()| out.write_all(path.as_bytes())).map_err(unwritten)?;
        out.write_all(&length.to_le_bytes()).map_err(unwritten)?;
        let mut at = 0;
        while at < *length {
            let wanted = usize::try_from(length - at).unwrap_or(usize::MAX).min(PIECE);
            let into = piece.get_mut(..wanted).ok_or(MenuPagesFault::Other)?;
            let read = disc.read_at(path, at, into).map_err(|error| unread(path, *length, Some(at), &error))?;
            let read = into.get(..read).filter(|read| !read.is_empty());
            let read = read.ok_or_else(|| unread(path, *length, Some(at), &io::ErrorKind::UnexpectedEof.into()))?;
            out.write_all(read).map_err(unwritten)?;
            at += read.len() as u64;
        }
    }
    out.flush().map_err(unwritten)?;
    Ok(())
}

/// How many bytes [`copy`] writes for `files`.
fn copied_length(files: &[(String, u64)]) -> u64 {
    // The count, then each one's two lengths, path and bytes.
    files.iter().fold(4, |sum: u64, (path, length)| sum.saturating_add(2 + 8 + path.len() as u64).saturating_add(*length))
}

/// [`copy`] `files` of `disc` to a new file `at`, which `create` makes, and
/// take what it is long off `room`. Refused before the file is made when it
/// is longer than that. A copy that does not come whole is removed again.
pub(crate) fn copy_within<R: Read + Seek>(
    disc: &RefCell<DiscReader<R>>,
    files: &[(String, u64)],
    room: &Cell<u64>,
    at: &Path,
    create: fn(&Path) -> io::Result<File>,
) -> Result<(), NoPage> {
    let left = room.get().checked_sub(copied_length(files)).ok_or(MenuPagesFault::LimitReached)?;
    let file = create(at).map_err(|_| MenuPagesFault::Other)?;
    copy(disc, files, &mut io::BufWriter::new(file)).inspect_err(|_| {
        // Its own, made above; the writer has closed it.
        let _ = std::fs::remove_file(at);
    })?;
    room.set(left);
    Ok(())
}

/// The files of the disc in `root` that its Java menu may ask for: each one's
/// path on the disc, where it is and its length. `QuotaExceeded` when there
/// are more names than are looked at.
fn wanted_in(root: &Path) -> io::Result<Vec<(String, PathBuf, u64)>> {
    let mut left = MAX_NAMES;
    let mut found = Vec::new();
    let mut folders = vec![(String::new(), root.to_path_buf(), 0)];
    while let Some((below, folder, depth)) = folders.pop() {
        for entry in std::fs::read_dir(folder)? {
            left = left.checked_sub(1).ok_or(io::ErrorKind::QuotaExceeded)?;
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else { continue };
            let path = if below.is_empty() { name } else { format!("{below}/{name}") };
            // Not followed: `DirEntry` describes a link itself.
            let kind = entry.metadata()?;
            if kind.is_file() && is_wanted(&path) {
                found.push((path, entry.path(), kind.len()));
            } else if kind.is_dir() && depth < MAX_DEPTH && path.len() <= MAX_PATH {
                folders.push((path, entry.path(), depth + 1));
            }
        }
    }
    found.sort_unstable();
    Ok(found)
}

/// The files, each by its path on the disc, whose letter case is the file
/// list's.
#[derive(Clone)]
pub struct JavaFiles(Vec<(String, Vec<u8>)>);

impl std::fmt::Debug for JavaFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "JavaFiles({})", self.0.len())
    }
}

impl JavaFiles {
    pub fn into_files(self) -> Vec<(String, Vec<u8>)> {
        self.0
    }

    /// The files in `root`, the folder that holds `BDMV`; `None` when it has
    /// no Java menu. Links are not followed. It blocks on the filesystem.
    pub fn in_folder(root: &Path) -> Option<Result<Self, NoPage>> {
        match wanted_in(root) {
            Ok(found) => Self::of(found),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) if e.kind() == io::ErrorKind::QuotaExceeded => Some(Err(MenuPagesFault::LimitReached.into())),
            Err(_) => Some(Err(MenuPagesFault::FileUnreadable.into())),
        }
    }

    fn of(found: Vec<(String, PathBuf, u64)>) -> Option<Result<Self, NoPage>> {
        if !found.iter().any(|(path, ..)| is_program(path)) {
            return None;
        }
        if !fits(found.len(), found.iter().map(|(.., length)| *length)) {
            return Some(Err(MenuPagesFault::LimitReached.into()));
        }
        let read = |(path, at, length): (String, PathBuf, u64)| {
            let mut bytes = Vec::new();
            let whole = std::fs::File::open(at).and_then(|file| file.take(length).read_to_end(&mut bytes));
            match whole {
                Ok(read) if read as u64 == length => Ok((path, bytes)),
                Ok(_) => Err(unread(&path, length, None, &io::ErrorKind::UnexpectedEof.into())),
                Err(error) => Err(unread(&path, length, None, &error)),
            }
        };
        let files: Result<Vec<_>, NoPage> = found.into_iter().map(read).collect();
        Some(files.map(Self))
    }

    /// What [`copy`] wrote.
    pub(crate) fn read(mut from: impl Read) -> io::Result<Self> {
        fn number<const N: usize>(from: &mut impl Read) -> io::Result<[u8; N]> {
            let mut bytes = [0; N];
            from.read_exact(&mut bytes)?;
            Ok(bytes)
        }
        let bad = || io::Error::from(io::ErrorKind::InvalidData);
        let count = u32::from_le_bytes(number(&mut from)?);
        let mut files = Vec::new();
        let mut left = MAX_BYTES;
        for _ in 0..count {
            let mut path = vec![0; usize::from(u16::from_le_bytes(number(&mut from)?))];
            from.read_exact(&mut path)?;
            let path = String::from_utf8(path).ok().filter(|path| is_wanted(path)).ok_or_else(bad)?;
            let length = u64::from_le_bytes(number(&mut from)?);
            if files.len() >= MAX_FILES || length > left.min(MAX_FILE_BYTES) {
                return Err(bad());
            }
            left -= length;
            let mut bytes = Vec::new();
            from.by_ref().take(length).read_to_end(&mut bytes)?;
            if bytes.len() as u64 != length {
                return Err(bad());
            }
            files.push((path, bytes));
        }
        if from.read(&mut [0])? > 0 {
            return Err(bad());
        }
        Ok(Self(files))
    }

    /// Files made up for a test.
    #[cfg(any(test, feature = "optical-fake"))]
    pub fn synthetic(files: Vec<(String, Vec<u8>)>) -> Self {
        Self(files)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_menus_files_are_told_from_the_discs_others() {
        for path in
            ["BDMV/index.bdmv", "BDMV/BDJO/00000.bdjo", "BDMV/JAR/00000.jar", "BDMV/JAR/00000/a/b.png", "bdmv/playlist/00001.mpls", "CERTIFICATE/id.bdmv"]
        {
            assert!(is_wanted(path), "{path}");
        }
        for path in ["BDMV/STREAM/00001.m2ts", "BDMV/BACKUP/index.bdmv", "BDMV/JAR/../x", "BDMV/JAR//x", "BDMV/PLAYLIST/a/00001.mpls", "index.bdmv", "AACS/x"] {
            assert!(!is_wanted(path), "{path}");
        }
        assert!(!is_wanted(&format!("BDMV/JAR/{}", "x".repeat(MAX_PATH))));
    }

    #[test]
    fn the_bounds_are_on_each_and_on_all() {
        assert!(fits(4, [MAX_FILE_BYTES; 4].into_iter()));
        assert!(!fits(1, std::iter::once(MAX_FILE_BYTES + 1)));
        assert!(!fits(5, [MAX_FILE_BYTES, MAX_FILE_BYTES, MAX_FILE_BYTES, MAX_FILE_BYTES, 1].into_iter()));
        assert!(!fits(MAX_FILES + 1, std::iter::empty()));
    }

    #[test]
    fn a_folder_gives_the_menus_files_and_no_other() {
        let folder = std::env::temp_dir().join(format!("java-folder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        assert!(JavaFiles::in_folder(&folder).is_none(), "no folder");
        let put = |path: &str, bytes: &[u8]| {
            let at = folder.join(path);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(at, bytes).unwrap();
        };
        put("BDMV/index.bdmv", b"index");
        put("BDMV/STREAM/00001.m2ts", b"clip");
        assert!(JavaFiles::in_folder(&folder).is_none(), "no Java menu");
        put("BDMV/BDJO/00001.bdjo", b"object");
        put("BDMV/JAR/00001.jar", b"program");
        let files = JavaFiles::in_folder(&folder).unwrap().unwrap().into_files();
        let expected = [("BDMV/BDJO/00001.bdjo", "object"), ("BDMV/JAR/00001.jar", "program"), ("BDMV/index.bdmv", "index")];
        assert_eq!(files, expected.map(|(path, bytes)| (path.to_owned(), bytes.as_bytes().to_vec())));
        std::fs::File::create(folder.join("BDMV/JAR/00002.jar")).unwrap().set_len(MAX_FILE_BYTES + 1).unwrap();
        assert_eq!(JavaFiles::in_folder(&folder).unwrap().unwrap_err(), MenuPagesFault::LimitReached.into());
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_copy_is_made_only_within_the_room_and_takes_its_length_off_it() {
        let mut image = crate::menu_fixture::java_files();
        image.extend([("BDMV/BDJO/00000.bdjo", b"object".to_vec()), ("BDMV/JAR/00000.jar", vec![7; 600_000])]);
        let disc = RefCell::new(DiscReader::open(io::Cursor::new(crate::iso_fixture::iso(&image)), 0).unwrap());
        let files = listed(&disc).unwrap().unwrap();
        let folder = std::env::temp_dir().join(format!("java-room-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir(&folder).unwrap();
        let at = folder.join("copy");
        let create: fn(&Path) -> io::Result<File> = |path| std::fs::OpenOptions::new().write(true).create_new(true).open(path);
        let need = copied_length(&files);

        let room = Cell::new(need - 1);
        assert_eq!(copy_within(&disc, &files, &room, &at, create), Err(MenuPagesFault::LimitReached.into()));
        assert!(!at.exists() && room.get() == need - 1);

        // A file that ends before its listed length.
        let mut long = files.clone();
        long[0].1 += 1;
        let room = Cell::new(need + 9);
        assert!(copy_within(&disc, &long, &room, &at, create).is_err());
        assert!(!at.exists() && room.get() == need + 9, "what was written of it is gone");

        copy_within(&disc, &files, &room, &at, create).unwrap();
        assert_eq!((std::fs::metadata(&at).unwrap().len(), room.get()), (need, 9));
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_copy_that_is_not_whole_is_refused() {
        let mut whole = 1_u32.to_le_bytes().to_vec();
        whole.extend(15_u16.to_le_bytes());
        whole.extend(b"BDMV/index.bdmv");
        whole.extend(3_u64.to_le_bytes());
        whole.extend(b"abc");
        assert_eq!(JavaFiles::read(&*whole).unwrap().into_files(), [("BDMV/index.bdmv".to_owned(), b"abc".to_vec())]);
        for cut in 0..whole.len() {
            assert!(JavaFiles::read(&whole[..cut]).is_err(), "{cut}");
        }
        let long = [&*whole, &[0]].concat();
        assert!(JavaFiles::read(&*long).is_err());
        let mut huge = whole.clone();
        huge[21..29].fill(0xff);
        assert!(JavaFiles::read(&*huge).is_err());
    }
}
