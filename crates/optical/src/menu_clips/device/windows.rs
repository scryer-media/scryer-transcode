//! The drive letter's raw volume.
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use windows_sys::Win32::System::IO::DeviceIoControl;

use super::Taken;

/// Its errors say why the drive refused a read ([`crate::unread`]).
pub(super) type Disc = File;

pub(super) fn disc(device: File) -> Disc {
    device
}

/// `CTL_CODE(IOCTL_DISK_BASE, 0x17, METHOD_BUFFERED, FILE_READ_ACCESS)`.
const IOCTL_DISK_GET_LENGTH_INFO: u32 = 0x0007_405C;

pub(super) fn raw(device: &Path) -> Option<PathBuf> {
    super::raw_volume(device)
}

/// What libdvdcss knows the drive by.
pub(super) fn keyed(device: &Path) -> Option<PathBuf> {
    super::raw_volume(device).map(|_| device.to_owned())
}

/// The volume's length, which a seek to its end does not give.
pub(super) fn length(volume: &File) -> io::Result<u64> {
    let (mut length, mut returned) = ([0u8; 8], 0u32);
    // SAFETY: a live handle borrowed for the call, no input, and an
    // output buffer of the stated size; the call is synchronous.
    let ok = unsafe {
        DeviceIoControl(
            volume.as_raw_handle(),
            IOCTL_DISK_GET_LENGTH_INFO,
            std::ptr::null(),
            0,
            length.as_mut_ptr().cast(),
            length.len() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if returned as usize != length.len() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(u64::from_ne_bytes(length))
}

pub(super) fn taken(device: &Path) -> Taken {
    let mut root = device.as_os_str().to_owned();
    root.push("\\");
    Taken::Volume(PathBuf::from(root))
}

/// Nobody else opens it while it is open here. The run's folder has the
/// access it is given.
pub(super) fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    options.share_mode(0)
}
