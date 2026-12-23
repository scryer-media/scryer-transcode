//! Files of a reader's tree, reached from the tree's own folder one name at
//! a time without following a link at any level: a link the reader left,
//! in a folder or as the file, is refused, never read through or removed
//! through.
//!
//! A reader may write a listed file under its name in another letter case
//! (MakeMKV writes `00001.m2ts` for a disc's `00001.M2TS`), which on a
//! case-sensitive file system is another name. [`resolve`] finds the name
//! each listed file has in the tree, from the tree's own folders, and
//! [`open`] and [`remove`] take that name.

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::path::Path;

use scryer_transcode_command::MAX_DISC_FILES;

/// The most entries read from a tree's folders for one [`resolve`]: twice
/// the files a disc's listing may hold.
const MAX_ENTRIES: usize = 2 * MAX_DISC_FILES;

/// Why a listed file has no one file in the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unresolved {
    /// No entry has its name, in any letter case.
    Missing,
    /// Several entries differ from its name only in letter case, and none
    /// is exact.
    Ambiguous,
    /// The file found for it is also another listed file's.
    Shared,
    /// The folders hold more than [`MAX_ENTRIES`] entries.
    TooMany,
    /// A folder on the way is a link, not a folder, or cannot be read.
    Unlistable(io::ErrorKind),
}

/// The path in `tree` of each of `listed`, in order. Each name on the way
/// is the exact one when the folder has it, otherwise the one entry that
/// differs only in ASCII letter case. Every folder is listed at most once,
/// reached without following a link.
pub(super) fn resolve(tree: &Path, listed: &[&str]) -> Vec<Result<String, Unresolved>> {
    let mut left = MAX_ENTRIES;
    resolve_in(listed, |folder| {
        let folders: Vec<&str> = if folder.is_empty() { Vec::new() } else { folder.split('/').collect() };
        imp::list(tree, &folders, &mut left)
    })
}

/// [`resolve`] over `list`, which gives the entry names of a folder of the
/// tree by its path there (empty: the tree itself).
fn resolve_in(listed: &[&str], mut list: impl FnMut(&str) -> Result<Vec<String>, Unresolved>) -> Vec<Result<String, Unresolved>> {
    /// A folder's entry names by their ASCII lower case.
    type Folder = Result<HashMap<String, Vec<String>>, Unresolved>;
    let mut folders: HashMap<String, Folder> = HashMap::new();
    let mut found: Vec<Result<String, Unresolved>> = Vec::new();
    for path in listed {
        let one = path.split('/').try_fold(String::new(), |at, name| {
            let folder = folders.entry(at.clone()).or_insert_with(|| {
                let mut by_case: HashMap<String, Vec<String>> = HashMap::new();
                for entry in list(&at)? {
                    by_case.entry(entry.to_ascii_lowercase()).or_default().push(entry);
                }
                Ok(by_case)
            });
            let alike = folder.as_ref().map_err(|e| *e)?.get(&name.to_ascii_lowercase()).map_or(&[][..], Vec::as_slice);
            let entry = match alike {
                _ if alike.iter().any(|entry| entry == name) => name,
                [] => return Err(Unresolved::Missing),
                [entry] => entry,
                [_, _, ..] => return Err(Unresolved::Ambiguous),
            };
            Ok(if at.is_empty() { entry.to_owned() } else { format!("{at}/{entry}") })
        });
        found.push(one);
    }
    let mut claims: HashMap<String, usize> = HashMap::new();
    for path in found.iter().flatten() {
        *claims.entry(path.clone()).or_default() += 1;
    }
    found.into_iter().map(|one| one.and_then(|path| if claims.get(&path) == Some(&1) { Ok(path) } else { Err(Unresolved::Shared) })).collect()
}

/// The names of `path`, refused when it is empty or names `.` or `..`.
fn names(path: &str) -> io::Result<Vec<&str>> {
    let names: Vec<&str> = path.split('/').collect();
    if names.iter().any(|n| n.is_empty() || *n == "." || *n == "..") {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    Ok(names)
}

/// Open file `path` of `tree` for reading, with its length. Every
/// folder on the way and the file itself are refused when a link, and the
/// file when not a regular one.
pub(super) fn open(tree: &Path, path: &str) -> io::Result<(File, u64)> {
    imp::open(tree, &names(path)?)
}

/// The length of file `path` of `tree`, when it is a regular file
/// reached without a link.
#[cfg(test)]
pub(super) fn length(tree: &Path, path: &str) -> Option<u64> {
    open(tree, path).ok().map(|(_, length)| length)
}

/// Remove file `path` of `tree`, reached without a link; a link
/// itself is not removed.
pub(super) fn remove(tree: &Path, path: &str) -> io::Result<()> {
    imp::remove(tree, &names(path)?)
}

/// Move file `path` of `tree`, reached without a link, to `to` on the same
/// volume; a link itself is not moved. Whoever opens `to` checks what it is.
pub(super) fn move_to(tree: &Path, path: &str, to: &Path) -> io::Result<()> {
    imp::move_to(tree, &names(path)?, to)
}

#[cfg(unix)]
mod imp {
    use std::ffi::{CStr, CString};
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr::NonNull;

    use super::Unresolved;

    /// An open folder being listed.
    struct Listing(NonNull<libc::DIR>);

    impl Listing {
        fn new(folder: OwnedFd) -> io::Result<Self> {
            // SAFETY: a folder's descriptor this process holds.
            let dir = NonNull::new(unsafe { libc::fdopendir(folder.as_raw_fd()) }).ok_or_else(io::Error::last_os_error)?;
            // The stream owns the descriptor from here and closes it.
            let _ = folder.into_raw_fd();
            Ok(Self(dir))
        }

        /// The next entry's name as bytes, or None at the end.
        fn next(&mut self) -> io::Result<Option<Vec<u8>>> {
            // The end and an error both give null; only an error sets errno.
            // SAFETY: this thread's own errno.
            unsafe {
                #[cfg(target_os = "macos")]
                let errno = libc::__error();
                #[cfg(not(target_os = "macos"))]
                let errno = libc::__errno_location();
                *errno = 0;
            }
            // SAFETY: a stream this value owns, read by one caller at a time.
            let entry = unsafe { libc::readdir(self.0.as_ptr()) };
            if entry.is_null() {
                let e = io::Error::last_os_error();
                return if e.raw_os_error() == Some(0) { Ok(None) } else { Err(e) };
            }
            // SAFETY: an entry of the stream, valid until its next read, its
            // name NUL-terminated and copied here.
            let name = unsafe { CStr::from_ptr((&raw const (*entry).d_name).cast()) };
            Ok(Some(name.to_bytes().to_vec()))
        }
    }

    impl Drop for Listing {
        fn drop(&mut self) {
            // SAFETY: the stream this value owns, closed once.
            unsafe { libc::closedir(self.0.as_ptr()) };
        }
    }

    /// The names in folder `folders` of `tree`, reached without following a
    /// link, each entry taken from `left`. A name that is not UTF-8 is no
    /// listed file's and is left out.
    pub(super) fn list(tree: &Path, folders: &[&str], left: &mut usize) -> Result<Vec<String>, Unresolved> {
        let unlistable = |e: io::Error| Unresolved::Unlistable(e.kind());
        let mut listing = parent(tree, folders).and_then(Listing::new).map_err(unlistable)?;
        let mut names = Vec::new();
        while let Some(name) = listing.next().map_err(unlistable)? {
            if matches!(name.as_slice(), b"." | b"..") {
                continue;
            }
            *left = left.checked_sub(1).ok_or(Unresolved::TooMany)?;
            names.extend(String::from_utf8(name));
        }
        Ok(names)
    }

    fn c(name: &[u8]) -> io::Result<CString> {
        CString::new(name).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
    }

    fn openat(at: libc::c_int, name: &CString, flags: libc::c_int) -> io::Result<OwnedFd> {
        // SAFETY: a NUL-terminated name and a descriptor this process holds.
        let fd = unsafe { libc::openat(at, name.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a descriptor just opened, owned by nothing else.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// The folder holding the last name, each level opened without
    /// following a link.
    fn parent(tree: &Path, folders: &[&str]) -> io::Result<OwnedFd> {
        let mut at = openat(libc::AT_FDCWD, &c(tree.as_os_str().as_bytes())?, libc::O_RDONLY | libc::O_DIRECTORY)?;
        for folder in folders {
            at = openat(at.as_raw_fd(), &c(folder.as_bytes())?, libc::O_RDONLY | libc::O_DIRECTORY)?;
        }
        Ok(at)
    }

    pub(super) fn open(tree: &Path, names: &[&str]) -> io::Result<(File, u64)> {
        let (last, folders) = names.split_last().ok_or(io::ErrorKind::InvalidInput)?;
        let at = parent(tree, folders)?;
        // Non-blocking, so a pipe left in the tree is not waited on.
        let file = File::from(openat(at.as_raw_fd(), &c(last.as_bytes())?, libc::O_RDONLY | libc::O_NONBLOCK)?);
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        Ok((file, meta.len()))
    }

    /// The folder and last name of a regular file of the tree; a link is
    /// none.
    fn regular(tree: &Path, names: &[&str]) -> io::Result<(OwnedFd, CString)> {
        let (last, folders) = names.split_last().ok_or(io::ErrorKind::InvalidInput)?;
        let at = parent(tree, folders)?;
        let name = c(last.as_bytes())?;
        // SAFETY: a NUL-terminated name, a descriptor this process holds and
        // a record to fill, for which all zeroes is a valid value.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatat(at.as_raw_fd(), name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if st.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        Ok((at, name))
    }

    pub(super) fn remove(tree: &Path, names: &[&str]) -> io::Result<()> {
        let (at, name) = regular(tree, names)?;
        // SAFETY: a NUL-terminated name and a descriptor this process holds.
        // `unlinkat` never follows the last name: a link is what it removes.
        if unsafe { libc::unlinkat(at.as_raw_fd(), name.as_ptr(), 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn move_to(tree: &Path, names: &[&str], to: &Path) -> io::Result<()> {
        let (at, name) = regular(tree, names)?;
        let to = c(to.as_os_str().as_bytes())?;
        // SAFETY: NUL-terminated names and a descriptor this process holds.
        // `renameat` never follows the last name: a link is what it moves.
        if unsafe { libc::renameat(at.as_raw_fd(), name.as_ptr(), libc::AT_FDCWD, to.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(windows)]
mod imp {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};

    use super::Unresolved;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY,
        FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, FileDispositionInfo, GetFinalPathNameByHandleW,
        SetFileInformationByHandle, VOLUME_NAME_DOS,
    };

    fn refused() -> io::Error {
        io::Error::from(io::ErrorKind::InvalidInput)
    }

    /// Where an open handle's file is, as the system resolved every level
    /// of the path it was opened by, links included.
    fn final_path(file: &File) -> io::Result<String> {
        let mut buffer = vec![0_u16; 512];
        loop {
            // SAFETY: a handle this process holds, and a buffer of the length
            // passed.
            let written =
                unsafe { GetFinalPathNameByHandleW(file.as_raw_handle(), buffer.as_mut_ptr(), buffer.len() as u32, FILE_NAME_NORMALIZED | VOLUME_NAME_DOS) }
                    as usize;
            if written == 0 {
                return Err(io::Error::last_os_error());
            }
            if written < buffer.len() {
                buffer.truncate(written);
                let path = std::ffi::OsString::from_wide(&buffer);
                return Ok(path.to_string_lossy().trim_end_matches('\\').to_uppercase());
            }
            // Too short: `written` is the length it needs. No path is longer
            // than the system's own limit.
            if written > 1 << 16 {
                return Err(refused());
            }
            buffer.resize(written, 0);
        }
    }

    /// File `names` of `tree`, opened with `options` and checked on the
    /// handle, not the path: neither the tree nor the file is a link (a
    /// reparse point: symbolic link or junction), the file is a regular
    /// one, and it is where the names say inside the tree. A link at any
    /// folder level resolves elsewhere, so the opened file's own path,
    /// which the system resolves from the handle, does not match; nothing
    /// that changes a folder after the open matters, since the handle is
    /// what is read or removed.
    fn within(tree: &Path, names: &[&str], options: &mut OpenOptions) -> io::Result<File> {
        let (path, expected) = place(tree, names)?;
        // The last name is opened as it is, never through a link.
        let file = options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(&path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(refused());
        }
        if final_path(&file)? != expected {
            return Err(refused());
        }
        Ok(file)
    }

    /// The names in folder `folders` of `tree`, each entry taken from
    /// `left`. The folder is checked on its handle as [`within`] checks a
    /// file, and that handle, which shares no deletion, keeps the folder in
    /// place while it is listed by its path. A name that is not Unicode is
    /// no listed file's and is left out.
    pub(super) fn list(tree: &Path, folders: &[&str], left: &mut usize) -> Result<Vec<String>, Unresolved> {
        let unlistable = |e: io::Error| Unresolved::Unlistable(e.kind());
        let (path, _held) = folder(tree, folders).map_err(unlistable)?;
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&path).map_err(unlistable)? {
            let entry = entry.map_err(unlistable)?;
            *left = left.checked_sub(1).ok_or(Unresolved::TooMany)?;
            names.extend(entry.file_name().into_string());
        }
        Ok(names)
    }

    fn folder(tree: &Path, folders: &[&str]) -> io::Result<(PathBuf, File)> {
        let (path, expected) = place(tree, folders)?;
        let held = OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(&path)?;
        let meta = held.metadata()?;
        if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || final_path(&held)? != expected {
            return Err(refused());
        }
        Ok((path, held))
    }

    /// The path of `names` in `tree`, and where the system must resolve it
    /// to; refused when the tree is a link.
    fn place(tree: &Path, names: &[&str]) -> io::Result<(PathBuf, String)> {
        let root = OpenOptions::new().access_mode(FILE_READ_ATTRIBUTES).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS).open(tree)?;
        let meta = root.metadata()?;
        if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(refused());
        }
        let mut path = tree.to_path_buf();
        let mut expected = final_path(&root)?;
        for name in names {
            path.push(name);
            expected.push('\\');
            expected.push_str(&name.to_uppercase());
        }
        Ok((path, expected))
    }

    pub(super) fn open(tree: &Path, names: &[&str]) -> io::Result<(File, u64)> {
        let file = within(tree, names, OpenOptions::new().read(true))?;
        let length = file.metadata()?.len();
        Ok((file, length))
    }

    pub(super) fn remove(tree: &Path, names: &[&str]) -> io::Result<()> {
        let file = within(tree, names, OpenOptions::new().access_mode(DELETE | FILE_READ_ATTRIBUTES))?;
        let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: a handle this process holds, opened with delete access, and
        // a disposition record of the size passed. The file opened and
        // checked is the one removed, when the handle closes.
        let set = unsafe {
            SetFileInformationByHandle(file.as_raw_handle(), FileDispositionInfo, (&raw const disposition).cast(), size_of::<FILE_DISPOSITION_INFO>() as u32)
        };
        if set == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn move_to(tree: &Path, names: &[&str], to: &Path) -> io::Result<()> {
        // The checked file is held open, shared for its move, while its name
        // changes.
        let _held = within(tree, names, OpenOptions::new().access_mode(FILE_READ_ATTRIBUTES))?;
        std::fs::rename(place(tree, names)?.0, to)
    }
}

#[cfg(test)]
mod resolve_tests {
    use super::*;

    /// [`resolve_in`] over a tree given as its file paths, so letter case
    /// counts whatever the host's file system does with it.
    fn over(files: &[&str], listed: &[&str]) -> Vec<Result<String, Unresolved>> {
        let mut asked = Vec::new();
        resolve_in(listed, |folder| {
            assert!(!asked.contains(&folder.to_owned()), "{folder} listed twice");
            asked.push(folder.to_owned());
            let inside = files.iter().filter_map(|f| if folder.is_empty() { Some(*f) } else { f.strip_prefix(folder)?.strip_prefix('/') });
            let mut names: Vec<String> = inside.filter_map(|f| f.split('/').next()).map(str::to_owned).collect();
            names.sort();
            names.dedup();
            Ok(names)
        })
    }

    fn ok(path: &str) -> Result<String, Unresolved> {
        Ok(path.to_owned())
    }

    #[test]
    fn a_listed_file_is_found_under_the_name_the_reader_wrote() {
        let written = ["BDMV/STREAM/00001.m2ts", "BDMV/STREAM/00002.M2TS", "BDMV/STREAM/00003.m2ts", "BDMV/index.bdmv"];
        // MakeMKV's lower-case names for an upper-case listing, an exact
        // name, and one not written at all.
        assert_eq!(
            over(&written, &["BDMV/STREAM/00001.M2TS", "BDMV/STREAM/00002.M2TS", "BDMV/STREAM/00004.M2TS", "BDMV/INDEX.BDMV"]),
            [ok("BDMV/STREAM/00001.m2ts"), ok("BDMV/STREAM/00002.M2TS"), Err(Unresolved::Missing), ok("BDMV/index.bdmv")]
        );
        // Folders too, at every level.
        assert_eq!(over(&["bdmv/Stream/ssif/00001.ssif"], &["BDMV/STREAM/SSIF/00001.SSIF"]), [ok("bdmv/Stream/ssif/00001.ssif")]);
        assert_eq!(over(&["BDMV/index.bdmv"], &["VIDEO_TS/VTS_01_1.VOB"]), [Err(Unresolved::Missing)]);
    }

    #[test]
    fn an_exact_name_wins_and_a_doubtful_one_is_refused() {
        let twice = ["S/a.m2ts", "S/A.m2ts"];
        assert_eq!(over(&twice, &["S/a.m2ts", "S/A.m2ts"]), [ok("S/a.m2ts"), ok("S/A.m2ts")]);
        // Two files differing only in case for one listed name.
        assert_eq!(over(&twice, &["S/A.M2TS"]), [Err(Unresolved::Ambiguous)]);
        assert_eq!(over(&["s/1", "S/2"], &["S/1", "S/2"]), [Err(Unresolved::Missing), ok("S/2")]);
        // One file for two listed names, one of them exact or neither.
        assert_eq!(over(&["S/a.m2ts"], &["S/a.m2ts", "S/A.M2TS"]), [Err(Unresolved::Shared), Err(Unresolved::Shared)]);
        assert_eq!(over(&["S/a.m2ts", "S/b"], &["S/A.m2ts", "S/A.M2TS", "S/B"]), [Err(Unresolved::Shared), Err(Unresolved::Shared), ok("S/b")]);
    }

    #[test]
    fn only_ascii_letters_are_matched_across_case() {
        assert_eq!(over(&["S/\u{e9}.m2ts"], &["S/\u{e9}.M2TS", "S/\u{c9}.M2TS"]), [ok("S/\u{e9}.m2ts"), Err(Unresolved::Missing)]);
        // The Kelvin sign lower-cases to `k` outside ASCII.
        assert_eq!(over(&["S/k"], &["S/\u{212a}"]), [Err(Unresolved::Missing)]);
    }

    #[test]
    fn a_folder_that_cannot_be_listed_refuses_its_files_only() {
        let found = resolve_in(&["A/1", "B/1", "A/2"], |folder| match folder {
            "" => Ok(vec!["a".into(), "b".into()]),
            "a" => Err(Unresolved::TooMany),
            _ => Ok(vec!["1".into()]),
        });
        assert_eq!(found, [Err(Unresolved::TooMany), ok("b/1"), Err(Unresolved::TooMany)]);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Read;

    fn tree(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("scryer-worker-in-tree-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("tree/BDMV/STREAM")).unwrap();
        dir
    }

    #[test]
    fn a_listed_file_is_read_and_removed_and_its_neighbour_stays() {
        let dir = tree("plain");
        let t = dir.join("tree");
        std::fs::write(t.join("BDMV/STREAM/00001.m2ts"), b"stream").unwrap();
        std::fs::write(t.join("BDMV/STREAM/00002.m2ts"), b"neighbour").unwrap();
        let (mut file, length) = open(&t, "BDMV/STREAM/00001.m2ts").unwrap();
        let mut got = String::new();
        file.read_to_string(&mut got).unwrap();
        assert_eq!((got.as_str(), length), ("stream", 6));
        remove(&t, "BDMV/STREAM/00001.m2ts").unwrap();
        assert!(!t.join("BDMV/STREAM/00001.m2ts").exists());
        assert_eq!(std::fs::read(t.join("BDMV/STREAM/00002.m2ts")).unwrap(), b"neighbour");
        for bad in ["", "BDMV//STREAM", "BDMV/../BDMV/STREAM/00002.m2ts", "./BDMV/STREAM/00002.m2ts", "BDMV/STREAM"] {
            assert!(open(&t, bad).is_err(), "{bad}");
            assert!(remove(&t, bad).is_err(), "{bad}");
            assert!(move_to(&t, bad, &dir.join("moved")).is_err(), "{bad}");
        }
        move_to(&t, "BDMV/STREAM/00002.m2ts", &dir.join("moved")).unwrap();
        assert!(!t.join("BDMV/STREAM/00002.m2ts").exists());
        assert_eq!(std::fs::read(dir.join("moved")).unwrap(), b"neighbour");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_trees_own_folders_are_listed_within_the_bound() {
        let dir = tree("resolve");
        let t = dir.join("tree");
        std::fs::write(t.join("BDMV/STREAM/00001.m2ts"), b"stream").unwrap();
        std::fs::write(t.join("BDMV/index.bdmv"), b"index").unwrap();
        let listed = ["BDMV/STREAM/00001.M2TS", "BDMV/STREAM/00002.M2TS", "BDMV/INDEX.BDMV", "CERTIFICATE/ID.BDMV"];
        let found = resolve(&t, &listed);
        assert_eq!(found, [Ok("BDMV/STREAM/00001.m2ts".to_owned()), Err(Unresolved::Missing), Ok("BDMV/index.bdmv".to_owned()), Err(Unresolved::Missing)]);
        assert_eq!(length(&t, found[0].as_ref().unwrap()), Some(6));
        // `BDMV` holds two entries.
        assert_eq!(imp::list(&t, &["BDMV"], &mut 2).unwrap().len(), 2);
        assert_eq!(imp::list(&t, &["BDMV"], &mut 1), Err(Unresolved::TooMany));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_link_at_any_level_is_never_followed_or_removed_through() {
        let dir = tree("links");
        let t = dir.join("tree");
        // Outside the tree, where a link would lead.
        std::fs::create_dir_all(dir.join("outside/STREAM")).unwrap();
        std::fs::write(dir.join("outside/STREAM/00001.m2ts"), b"outside").unwrap();
        std::fs::write(dir.join("outside/index.bdmv"), b"outside").unwrap();
        // A linked folder, and a linked file.
        std::fs::remove_dir(t.join("BDMV/STREAM")).unwrap();
        std::os::unix::fs::symlink(dir.join("outside/STREAM"), t.join("BDMV/STREAM")).unwrap();
        std::os::unix::fs::symlink(dir.join("outside/index.bdmv"), t.join("BDMV/index.bdmv")).unwrap();
        for path in ["BDMV/STREAM/00001.m2ts", "BDMV/index.bdmv"] {
            assert!(open(&t, path).is_err(), "{path}");
            assert_eq!(length(&t, path), None, "{path}");
            assert!(remove(&t, path).is_err(), "{path}");
            assert!(move_to(&t, path, &dir.join("moved")).is_err(), "{path}");
        }
        assert_eq!(std::fs::read(dir.join("outside/STREAM/00001.m2ts")).unwrap(), b"outside");
        assert_eq!(std::fs::read(dir.join("outside/index.bdmv")).unwrap(), b"outside");
        // Nor is a linked folder listed; a linked file is named, not opened.
        assert!(matches!(resolve(&t, &["BDMV/stream/00001.M2TS"])[..], [Err(Unresolved::Unlistable(_))]));
        assert_eq!(resolve(&t, &["BDMV/INDEX.BDMV"]), [Ok("BDMV/index.bdmv".to_owned())]);
        assert!(t.join("BDMV/index.bdmv").symlink_metadata().is_ok(), "the link itself is left for the run folder's removal");
        // A pipe is not a file, and is not waited on.
        let fifo = std::ffi::CString::new(t.join("BDMV/fifo").into_os_string().into_encoded_bytes()).unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(open(&t, "BDMV/fifo").is_err());
        assert!(remove(&t, "BDMV/fifo").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
