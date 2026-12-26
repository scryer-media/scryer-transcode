//! Small files this program owns, and the room on a disk.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;

/// Replace `path` with `bytes`, or leave it as it was: written beside it,
/// synced, then renamed. Only this account may read it.
pub fn write_whole(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let mut temporary = name.to_os_string();
    temporary.push(".new");
    let temporary = path.with_file_name(temporary);
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, path)?;
    // The rename itself is on disk once its folder is.
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

/// The text of a file of at most `most` bytes; `None` where there is none.
pub fn read_small(path: &Path, most: u64) -> io::Result<Option<String>> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut text = String::new();
    if file.take(most.saturating_add(1)).read_to_string(&mut text)? as u64 > most {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    Ok(Some(text))
}

/// Make `path` and what leads to it, for this account only where this
/// makes it.
pub fn private_folder(path: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// Bytes free to this account where `path` is or, while it is not made yet,
/// where it would be. May wait on a network share.
pub fn free_space(path: &Path) -> io::Result<u64> {
    let mut at = path;
    loop {
        match free_at(at) {
            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => match at.parent() {
                Some(up) if !up.as_os_str().is_empty() => at = up,
                _ => return Err(e),
            },
            done => return done,
        }
    }
}

#[cfg(unix)]
fn free_at(path: &Path) -> io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: `statvfs` is plain numbers, for which all zero is a value.
    let mut facts: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `name` is NUL-ended and `facts` writable, both for the call.
    if unsafe { libc::statvfs(name.as_ptr(), &mut facts) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // The fields' widths differ by platform.
    #[allow(clippy::unnecessary_cast)]
    Ok((facts.f_bavail as u64).saturating_mul(facts.f_frsize as u64))
}

#[cfg(windows)]
fn free_at(path: &Path) -> io::Result<u64> {
    let name = crate::wide(path);
    let mut free = 0u64;
    // SAFETY: `name` is NUL-ended, `free` writable, and the two totals not
    // asked for may be null.
    let got = unsafe { windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(name.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) };
    if got == 0 { Err(io::Error::last_os_error()) } else { Ok(free) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_small_file_is_replaced_whole_and_read_within_its_bound() {
        let dir = std::env::temp_dir().join(format!("desktop-shell-files-{}", std::process::id()));
        private_folder(&dir).unwrap();
        let file = dir.join("settings");
        assert_eq!(read_small(&file, 10).unwrap(), None);
        write_whole(&file, b"one").unwrap();
        write_whole(&file, b"two").unwrap();
        assert_eq!(read_small(&file, 3).unwrap().as_deref(), Some("two"));
        assert_eq!(read_small(&file, 2).unwrap_err().kind(), io::ErrorKind::FileTooLarge);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temporary file is left");
        assert!(free_space(&dir.join("not/made/yet")).unwrap() > 0);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
