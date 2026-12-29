//! The raw device (`/dev/rdiskN`) of the disc the system mounted. The block
//! device beside it is the system's own while it is mounted; the raw one is
//! not, and does not go through the system's cache.
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use super::{Taken, disc_length, whole_disk};

/// Its errors are the system's. None is known here to say that the drive
/// refused a read for the disc's protection.
pub(super) type Disc = File;

pub(super) fn disc(device: File) -> Disc {
    device
}

/// `_IOR('d', 24, uint32_t)` (`sys/disk.h`).
const DKIOCGETBLOCKSIZE: libc::c_ulong = 0x4004_6418;
/// `_IOR('d', 25, uint64_t)` (`sys/disk.h`).
const DKIOCGETBLOCKCOUNT: libc::c_ulong = 0x4008_6419;

pub(super) fn raw(device: &Path) -> Option<PathBuf> {
    whole_disk(device).map(|disk| PathBuf::from(format!("/dev/r{disk}")))
}

/// What libdvdcss knows the drive by.
pub(super) fn keyed(device: &Path) -> Option<PathBuf> {
    raw(device)
}

/// The disc's length, which a seek to a device's end does not give.
pub(super) fn length(disc: &File) -> io::Result<u64> {
    let (mut size, mut blocks) = (0u32, 0u64);
    // SAFETY: a live descriptor borrowed for the calls, each of which writes
    // one integer of the width its number states to a place of that width,
    // and keeps no pointer.
    let asked = unsafe {
        libc::ioctl(disc.as_raw_fd(), DKIOCGETBLOCKSIZE, &raw mut size) == 0 && libc::ioctl(disc.as_raw_fd(), DKIOCGETBLOCKCOUNT, &raw mut blocks) == 0
    };
    if !asked {
        return Err(io::Error::last_os_error());
    }
    disc_length(size, blocks)
}

pub(super) fn taken(device: &Path) -> Taken {
    whole_disk(device).and_then(crate::macos::mounted_at).map_or(Taken::NotMounted, Taken::Volume)
}

/// Only this user may read it.
pub(super) fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    options.mode(0o600)
}
