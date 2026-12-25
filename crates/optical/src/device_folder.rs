//! A disc's files over its device, read with the disc's own file system
//! reader, for navigation.
use std::cell::RefCell;
use std::io::{self, Read, Seek};
use std::rc::Rc;

use mediaprobe::DiscReader;
use scryer_transcode_command::{DiscFile, MAX_DISC_FILES};
use scryer_transcode_link::messages::PassEnd;
use scryer_transcode_link::navigation_fault::NavigationFaultKind as Fault;

use crate::{DiscFolder, Unread, navigation::contents_required};

// All file handles share a single seekable device on the blocking thread.
// Only the navigation pass may open files. Streams are listing-only.
pub(crate) struct Folder<R>(pub(crate) Rc<RefCell<DiscReader<R>>>);

struct Entry<R> {
    disc: Rc<RefCell<DiscReader<R>>>,
    path: String,
    offset: u64,
}

impl<R: Read + Seek> Read for Entry<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.disc.borrow_mut().read_at(&self.path, self.offset, buf)?;
        self.offset = self.offset.checked_add(n as u64).ok_or(io::ErrorKind::InvalidData)?;
        Ok(n)
    }
}

impl<R: Read + Seek + 'static> DiscFolder for Folder<R> {
    fn list(&self, cancelled: &dyn Fn() -> bool) -> Result<Vec<DiscFile>, Unread> {
        let mut files = Vec::new();
        for (path, length) in self.0.borrow().files() {
            if cancelled() {
                return Err(PassEnd::PassCancelled.into());
            }
            if contents_required(path).is_none() {
                continue;
            }
            if files.len() == MAX_DISC_FILES {
                return Err(Unread::new(PassEnd::PassDiscTooLarge, Fault::TooManyFiles));
            }
            files.push(DiscFile { path: path.to_owned(), length });
        }
        Ok(files)
    }

    fn read(&self, path: &str) -> Result<Box<dyn Read>, Unread> {
        if contents_required(path) != Some(true) {
            return Err(Unread::new(PassEnd::PassRefused, Fault::FileNotNavigation).at(path));
        }
        // The disc's reader lists every name in upper case.
        Ok(Box::new(Entry { disc: self.0.clone(), path: path.to_ascii_uppercase(), offset: 0 }))
    }
}

/// The files the mounted volume lists, under its names, with their contents
/// read from the device. Where the system mounts the disc its navigation was
/// taken from the volume, and the disc's fingerprint covers the letter case
/// of the names there, which the device's reader does not keep.
#[cfg(any(all(windows, target_pointer_width = "64"), test, all(feature = "optical-fake", unix)))]
pub(crate) struct Mounted<R> {
    pub(crate) volume: crate::volume::Tree,
    pub(crate) disc: Folder<R>,
}

#[cfg(any(all(windows, target_pointer_width = "64"), test, all(feature = "optical-fake", unix)))]
impl<R: Read + Seek + 'static> DiscFolder for Mounted<R> {
    fn list(&self, cancelled: &dyn Fn() -> bool) -> Result<Vec<DiscFile>, Unread> {
        self.volume.list(cancelled)
    }

    fn read(&self, path: &str) -> Result<Box<dyn Read>, Unread> {
        self.disc.read(path)
    }
}
