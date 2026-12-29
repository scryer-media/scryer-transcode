//! The block device, which the worker reads the navigation from too, and as it
//! does: the drive is asked why a read failed ([`crate::linux_sectors`]).
use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use super::Taken;
use crate::linux_sectors::{Asking, asking};

pub(super) type Disc = Asking<File>;

pub(super) fn disc(device: File) -> Disc {
    asking(device)
}

pub(super) fn raw(device: &Path) -> Option<PathBuf> {
    Some(device.to_owned())
}

/// What libdvdcss knows the drive by.
pub(super) fn keyed(device: &Path) -> Option<PathBuf> {
    Some(device.to_owned())
}

pub(super) fn length(mut disc: &File) -> io::Result<u64> {
    disc.seek(SeekFrom::End(0))
}

pub(super) fn taken(_: &Path) -> Taken {
    Taken::Device
}

/// Only this user may read it.
pub(super) fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    options.mode(0o600)
}
