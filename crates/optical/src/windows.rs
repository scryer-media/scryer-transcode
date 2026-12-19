//! Windows drives: the drive letters of type CD-ROM. Each poll asks the
//! drive for its media change count (`IOCTL_STORAGE_CHECK_VERIFY2` on a
//! handle opened for attributes only), which does not spin the disc and
//! changes with every insertion. There is no change notification: the
//! worker's bounded inventory poll finds insertions. The disc is read
//! through its mounted drive letter, and a reader is given that letter.
use std::path::PathBuf;

use crate::volume::Medium;

const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_PATH_NOT_FOUND: u32 = 3;
const ERROR_ACCESS_DENIED: u32 = 5;
const ERROR_NOT_READY: u32 = 21;
const ERROR_CRC: u32 = 23;
const ERROR_MEDIA_CHANGED: u32 = 1110;
const ERROR_NO_MEDIA_IN_DRIVE: u32 = 1112;
const ERROR_IO_DEVICE: u32 = 1117;

/// The drive letters set in a `GetLogicalDrives` mask.
pub(crate) fn letters(mask: u32) -> Vec<char> {
    (0..26u8).filter(|bit| mask & (1 << bit) != 0).map(|bit| char::from(b'A' + bit)).collect()
}

/// What the media check's answer means for the drive.
pub(crate) fn medium(letter: char, check: Result<u32, u32>) -> Medium {
    match check {
        Ok(count) => Medium::Mounted {
            insertion: u64::from(count),
            root: PathBuf::from(format!("{letter}:\\")),
            device: PathBuf::from(format!("{letter}:")),
            formats: None,
            label: None,
        },
        Err(ERROR_NOT_READY | ERROR_NO_MEDIA_IN_DRIVE) => Medium::Empty,
        // The disc was just changed: the next poll reads its count.
        Err(ERROR_MEDIA_CHANGED) => Medium::Loading,
        Err(ERROR_ACCESS_DENIED) => Medium::PermissionDenied,
        Err(ERROR_IO_DEVICE | ERROR_CRC) => Medium::Faulted,
        Err(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) | Err(_) => Medium::Unavailable,
    }
}

#[cfg(windows)]
pub(crate) use platform::Win;

#[cfg(windows)]
mod platform {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW};
    use windows_sys::Win32::System::IO::DeviceIoControl;

    use super::{letters, medium};
    use crate::volume::{Platform, Seen};

    const DRIVE_CDROM: u32 = 5;
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ_WRITE: u32 = 0x1 | 0x2;
    const OPEN_EXISTING: u32 = 3;
    const IOCTL_STORAGE_CHECK_VERIFY2: u32 = 0x002D_0800;
    const IOCTL_STORAGE_EJECT_MEDIA: u32 = 0x002D_4808;

    fn wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s).encode_wide().chain([0]).collect()
    }

    /// The drive's device, opened with `access` and shared; closed on drop.
    struct Device(HANDLE);

    impl Device {
        fn open(letter: char, access: u32) -> Result<Self, u32> {
            let name = wide(&format!("\\\\.\\{letter}:"));
            // SAFETY: a NUL-terminated name and no security attributes or
            // template; the handle is checked and owned.
            let h = unsafe { CreateFileW(name.as_ptr(), access, FILE_SHARE_READ_WRITE, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut()) };
            if h == INVALID_HANDLE_VALUE {
                // SAFETY: reads this thread's last error.
                return Err(unsafe { GetLastError() });
            }
            Ok(Self(h))
        }

        fn control(&self, code: u32, out: &mut [u8]) -> Result<u32, u32> {
            let mut returned = 0u32;
            // SAFETY: a live handle, no input, and an output buffer of the
            // stated size; the call is synchronous.
            let ok =
                unsafe { DeviceIoControl(self.0, code, std::ptr::null(), 0, out.as_mut_ptr().cast(), out.len() as u32, &mut returned, std::ptr::null_mut()) };
            if ok == 0 {
                // SAFETY: reads this thread's last error.
                return Err(unsafe { GetLastError() });
            }
            Ok(returned)
        }
    }

    impl Drop for Device {
        fn drop(&mut self) {
            // SAFETY: the handle is owned and closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// The media change count, without spinning the disc.
    fn check(letter: char) -> Result<u32, u32> {
        let device = Device::open(letter, FILE_READ_ATTRIBUTES)?;
        let mut count = [0u8; 4];
        match device.control(IOCTL_STORAGE_CHECK_VERIFY2, &mut count)? {
            4 => Ok(u32::from_ne_bytes(count)),
            // A drive that keeps no count: one insertion, told apart from
            // the next by the empty drive between them.
            _ => Ok(0),
        }
    }

    pub(crate) struct Win;

    impl Platform for Win {
        fn drives(&self) -> Vec<Seen> {
            // SAFETY: no arguments; returns a bit mask.
            let mask = unsafe { GetLogicalDrives() };
            letters(mask)
                .into_iter()
                // SAFETY: a NUL-terminated root path.
                .filter(|l| unsafe { GetDriveTypeW(wide(&format!("{l}:\\")).as_ptr()) } == DRIVE_CDROM)
                .map(|l| Seen { key: format!("{l}:"), name: Some(format!("{l}:")), medium: medium(l, check(l)) })
                .collect()
        }

        fn label(&self, root: &Path) -> Option<String> {
            let root = wide(&root.to_string_lossy());
            let mut name = [0u16; 261];
            // SAFETY: a NUL-terminated root and a name buffer of the stated
            // size; every other output is optional and not asked for.
            let ok = unsafe {
                GetVolumeInformationW(
                    root.as_ptr(),
                    name.as_mut_ptr(),
                    name.len() as u32,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    0,
                )
            };
            let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            (ok != 0).then(|| String::from_utf16_lossy(&name[..end]))
        }

        fn eject(&self, key: &str) -> io::Result<()> {
            let letter = key.chars().next().filter(char::is_ascii_alphabetic).ok_or(io::ErrorKind::NotFound)?;
            let code = |e: u32| match e {
                5 => io::ErrorKind::PermissionDenied.into(),
                32 | 170 => io::ErrorKind::ResourceBusy.into(),
                2 | 3 => io::ErrorKind::NotFound.into(),
                e => io::Error::from_raw_os_error(e as i32),
            };
            let device = Device::open(letter, GENERIC_READ).map_err(code)?;
            device.control(IOCTL_STORAGE_EJECT_MEDIA, &mut []).map(drop).map_err(code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_come_from_the_mask_and_the_check_decides_the_state() {
        assert_eq!(letters(0), Vec::<char>::new());
        assert_eq!(letters(1 << 25 | 0b1101), ['A', 'C', 'D', 'Z']);
        let Medium::Mounted { insertion, root, device, .. } = medium('E', Ok(9)) else { panic!("mounted") };
        assert_eq!((insertion, root, device), (9, PathBuf::from("E:\\"), PathBuf::from("E:")));
        for (error, expected) in [
            (ERROR_NOT_READY, Medium::Empty),
            (ERROR_NO_MEDIA_IN_DRIVE, Medium::Empty),
            (ERROR_MEDIA_CHANGED, Medium::Loading),
            (ERROR_ACCESS_DENIED, Medium::PermissionDenied),
            (ERROR_IO_DEVICE, Medium::Faulted),
            (ERROR_CRC, Medium::Faulted),
            (ERROR_FILE_NOT_FOUND, Medium::Unavailable),
            (87, Medium::Unavailable),
        ] {
            assert_eq!(medium('E', Err(error)), expected);
        }
    }
}
