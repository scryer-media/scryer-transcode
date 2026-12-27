//! Windows drives: the drive letters of type CD-ROM. Each poll asks the
//! drive for its media change count (`IOCTL_STORAGE_CHECK_VERIFY2` on a
//! handle opened for attributes only), which does not spin the disc and
//! changes with every insertion. There is no change notification: the
//! worker's bounded inventory poll finds insertions. The disc is read
//! through its mounted drive letter, and a reader is given that letter.
//!
//! A drive letter of type CD-ROM that a file or memory stands behind (a
//! mounted disc image) is no drive and is not listed: the device
//! descriptor (`IOCTL_STORAGE_QUERY_PROPERTY`, `StorageDeviceProperty`)
//! names a `STORAGE_BUS_TYPE` of `BusTypeVirtual` or
//! `BusTypeFileBackedVirtual`. A drive that does not answer stays listed.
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

/// `STORAGE_BUS_TYPE` values (`ntddstor.h`) of a device a file or memory
/// stands behind.
const BUS_TYPE_VIRTUAL: u32 = 0xE;
const BUS_TYPE_FILE_BACKED_VIRTUAL: u32 = 0xF;
/// Where `BusType` sits in a `STORAGE_DEVICE_DESCRIPTOR`: after `Version`,
/// `Size`, four one-byte fields and four offsets.
const BUS_TYPE_AT: usize = 28;

/// Whether a `STORAGE_DEVICE_DESCRIPTOR` of `returned` bytes describes a
/// device a file or memory stands behind; None when it is too short to say.
pub(crate) fn virtual_bus(descriptor: &[u8], returned: usize) -> Option<bool> {
    let bus = descriptor.get(BUS_TYPE_AT..BUS_TYPE_AT + 4).filter(|_| returned >= BUS_TYPE_AT + 4)?;
    let bus = u32::from_ne_bytes(bus.try_into().ok()?);
    Some(matches!(bus, BUS_TYPE_VIRTUAL | BUS_TYPE_FILE_BACKED_VIRTUAL))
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

    use super::{letters, medium, virtual_bus};
    use crate::volume::{Platform, Seen};

    const DRIVE_CDROM: u32 = 5;
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ_WRITE: u32 = 0x1 | 0x2;
    const OPEN_EXISTING: u32 = 3;
    const IOCTL_STORAGE_CHECK_VERIFY2: u32 = 0x002D_0800;
    const IOCTL_STORAGE_EJECT_MEDIA: u32 = 0x002D_4808;
    /// `CTL_CODE(IOCTL_STORAGE_BASE, 0x500, METHOD_BUFFERED, FILE_ANY_ACCESS)`.
    const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;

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
            self.control_with(code, &[], out)
        }

        fn control_with(&self, code: u32, input: &[u8], out: &mut [u8]) -> Result<u32, u32> {
            let mut returned = 0u32;
            let input_ptr = if input.is_empty() { std::ptr::null() } else { input.as_ptr().cast() };
            // SAFETY: a live handle, and input and output buffers of the
            // stated sizes; the call is synchronous.
            let ok = unsafe {
                DeviceIoControl(self.0, code, input_ptr, input.len() as u32, out.as_mut_ptr().cast(), out.len() as u32, &mut returned, std::ptr::null_mut())
            };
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

    /// Whether a file or memory stands behind the drive, from its device
    /// descriptor's bus type. A drive that cannot be asked is taken to be
    /// one.
    fn virtual_drive(letter: char) -> bool {
        let Ok(device) = Device::open(letter, FILE_READ_ATTRIBUTES) else { return false };
        // STORAGE_PROPERTY_QUERY: PropertyId StorageDeviceProperty (0),
        // QueryType PropertyStandardQuery (0), one byte of parameters,
        // padded to the structure's alignment.
        let query = [0u8; 12];
        let mut descriptor = [0u8; 256];
        device.control_with(IOCTL_STORAGE_QUERY_PROPERTY, &query, &mut descriptor).ok().and_then(|n| virtual_bus(&descriptor, n as usize)).unwrap_or(false)
    }

    pub(crate) struct Win;

    /// The letters of the optical drives. Asks nothing of a medium.
    fn optical_letters() -> impl Iterator<Item = char> {
        // SAFETY: no arguments; returns a bit mask.
        let mask = unsafe { GetLogicalDrives() };
        letters(mask)
            .into_iter()
            // SAFETY: a NUL-terminated root path.
            .filter(|l| unsafe { GetDriveTypeW(wide(&format!("{l}:\\")).as_ptr()) } == DRIVE_CDROM)
            .filter(|&l| !virtual_drive(l))
    }

    impl Platform for Win {
        fn attached(&self) -> Vec<Option<String>> {
            optical_letters().map(|l| Some(format!("{l}:"))).collect()
        }

        fn drives(&self) -> Vec<Seen> {
            optical_letters()
                .map(|l| {
                    let check = check(l);
                    let io = check.err().map(|code| crate::unread::io_fault(&io::Error::from_raw_os_error(code as i32)));
                    Seen { key: format!("{l}:"), name: Some(format!("{l}:")), medium: medium(l, check), io }
                })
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

    #[test]
    fn a_drive_a_file_or_memory_stands_behind_is_told_by_its_bus_type() {
        let descriptor = |bus: u32| {
            let mut d = [0u8; 40];
            d[BUS_TYPE_AT..BUS_TYPE_AT + 4].copy_from_slice(&bus.to_ne_bytes());
            d
        };
        // Atapi, Sata, Usb, Sas: drives.
        for bus in [0x2, 0xB, 0x7, 0xA] {
            assert_eq!(virtual_bus(&descriptor(bus), 40), Some(false), "{bus:#x}");
        }
        assert_eq!(virtual_bus(&descriptor(BUS_TYPE_VIRTUAL), 40), Some(true));
        assert_eq!(virtual_bus(&descriptor(BUS_TYPE_FILE_BACKED_VIRTUAL), 40), Some(true));
        // A short answer says nothing.
        assert_eq!(virtual_bus(&descriptor(BUS_TYPE_VIRTUAL), BUS_TYPE_AT + 3), None);
        assert_eq!(virtual_bus(&[0u8; 8], 8), None);
    }
}
