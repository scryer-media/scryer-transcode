//! A system MakeMKV is not built for: no device is named.
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use super::Taken;

pub(super) type Disc = File;

pub(super) fn disc(device: File) -> Disc {
    device
}

pub(super) fn raw(_: &Path) -> Option<PathBuf> {
    None
}

/// What libdvdcss knows the drive by.
pub(super) fn keyed(_: &Path) -> Option<PathBuf> {
    None
}

pub(super) fn length(_: &File) -> io::Result<u64> {
    Err(io::ErrorKind::Unsupported.into())
}

pub(super) fn taken(_: &Path) -> Taken {
    Taken::NotMounted
}

pub(super) fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    options
}
