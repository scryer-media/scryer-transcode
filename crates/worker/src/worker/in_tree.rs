//! Files of a reader's tree, reached from the tree's own folder one name at
//! a time without following a link at any level: a link the reader left,
//! in a folder or as the file, is refused, never read through or removed
//! through. Paths are a listing's own (`BDMV/STREAM/00001.m2ts`).

use std::fs::File;
use std::io;
use std::path::Path;

/// The names of `path`, refused when it is empty or names `.` or `..`.
fn names(path: &str) -> io::Result<Vec<&str>> {
    let names: Vec<&str> = path.split('/').collect();
    if names.iter().any(|n| n.is_empty() || *n == "." || *n == "..") {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    Ok(names)
}

/// Open listed file `path` of `tree` for reading, with its length. Every
/// folder on the way and the file itself are refused when a link, and the
/// file when not a regular one.
pub(super) fn open(tree: &Path, path: &str) -> io::Result<(File, u64)> {
    imp::open(tree, &names(path)?)
}

/// The length of listed file `path` of `tree`, when it is a regular file
/// reached without a link.
pub(super) fn length(tree: &Path, path: &str) -> Option<u64> {
    open(tree, path).ok().map(|(_, length)| length)
}

/// Remove listed file `path` of `tree`, reached without a link; a link
/// itself is not removed.
pub(super) fn remove(tree: &Path, path: &str) -> io::Result<()> {
    imp::remove(tree, &names(path)?)
}

#[cfg(unix)]
mod imp {
    use std::ffi::CString;
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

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

    pub(super) fn remove(tree: &Path, names: &[&str]) -> io::Result<()> {
        let (last, folders) = names.split_last().ok_or(io::ErrorKind::InvalidInput)?;
        let at = parent(tree, folders)?;
        let name = c(last.as_bytes())?;
        // SAFETY: a NUL-terminated name and a descriptor this process holds.
        // `unlinkat` never follows the last name: a link is what it removes.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatat(at.as_raw_fd(), name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if st.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        if unsafe { libc::unlinkat(at.as_raw_fd(), name.as_ptr(), 0) } != 0 {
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
    use std::path::Path;

    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_NAME_NORMALIZED,
        FILE_READ_ATTRIBUTES, FileDispositionInfo, GetFinalPathNameByHandleW, SetFileInformationByHandle, VOLUME_NAME_DOS,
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
        }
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
        }
        assert_eq!(std::fs::read(dir.join("outside/STREAM/00001.m2ts")).unwrap(), b"outside");
        assert_eq!(std::fs::read(dir.join("outside/index.bdmv")).unwrap(), b"outside");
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
