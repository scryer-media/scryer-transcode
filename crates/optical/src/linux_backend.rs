//! The Linux drive backend. It has no change events of its own: its
//! [`DriveBackend::watch`] never fires, and the worker finds insertions and
//! removals by its bounded inventory poll, which runs on a blocking thread.
use std::cell::RefCell;
use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Seek};
use std::os::unix::fs::FileTypeExt;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use mediaprobe::DiscReader;
use scryer_transcode_command::{DiscFile, MAX_DISC_FILES};
use scryer_transcode_link::checkin::{DiscFormat, Drive, DriveState, MAX_DEVICES};
use scryer_transcode_link::messages::PassEnd;
use tokio::sync::watch;

use crate::linux::{self, Access, DriveOps, Media, Tray};
use crate::reader::DriveTarget;
use crate::{DiscFolder, DriveBackend, Inventory, navigation::contents_required};

struct Linux {
    allowed: HashSet<PathBuf>,
    ops: DriveOps,
    changes: watch::Sender<u64>,
}

impl Inventory {
    /// Construction does no I/O. Only the opted-in worker polls this backend.
    /// The worker supplies the device operations: a nonblocking drive-status
    /// check, for containers without a udev database, and the tray.
    pub fn linux(devices: &[PathBuf], ops: DriveOps) -> Self {
        Self::new(Arc::new(Linux { ops, allowed: devices.iter().cloned().collect(), changes: watch::Sender::default() }))
    }
}

fn describe(id: String, media: Option<Media>) -> Drive {
    let mut drive = Drive { id, state: DriveState::Unavailable, generation: 0, formats: Vec::new(), label: None };
    if let Some(media) = media {
        drive.generation = media.generation;
        drive.label = media.label;
        if media.blu_ray {
            drive.formats.push(DiscFormat::BluRay);
        }
        if media.dvd {
            drive.formats.push(DiscFormat::Dvd);
        }
        drive.state = match (media.access, media.present, media.tray) {
            (Access::Denied, _, _) => DriveState::PermissionDenied,
            (Access::Allowed, Some(false), _) | (Access::Allowed, None, Some(Tray::Empty)) => DriveState::Empty,
            (Access::Allowed, Some(true), _) | (Access::Allowed, None, Some(Tray::Ready)) => DriveState::Ready,
            (Access::Allowed, None, Some(Tray::Loading)) => DriveState::Loading,
            (Access::Allowed, None, Some(Tray::Faulted)) => DriveState::Faulted,
            _ => DriveState::Unavailable,
        };
    }
    drive
}

// All file handles share a single seekable device on the blocking thread.
// Only the navigation pass may open files. Streams are listing-only.
struct Folder<R>(Rc<RefCell<DiscReader<R>>>);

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
    fn list(&self, cancelled: &dyn Fn() -> bool) -> Result<Vec<DiscFile>, PassEnd> {
        let mut files = Vec::new();
        for (path, length) in self.0.borrow().files() {
            if cancelled() {
                return Err(PassEnd::PassCancelled);
            }
            if contents_required(path).is_none() {
                continue;
            }
            if files.len() == MAX_DISC_FILES {
                return Err(PassEnd::PassDiscTooLarge);
            }
            files.push(DiscFile { path: path.to_owned(), length });
        }
        Ok(files)
    }

    fn read(&self, path: &str) -> Result<Box<dyn Read>, PassEnd> {
        if contents_required(path) != Some(true) {
            return Err(PassEnd::PassRefused);
        }
        Ok(Box::new(Entry { disc: self.0.clone(), path: path.to_owned(), offset: 0 }))
    }
}

fn read_error(error: io::Error) -> PassEnd {
    match error.kind() {
        io::ErrorKind::FileTooLarge => PassEnd::PassDiscTooLarge,
        io::ErrorKind::PermissionDenied => PassEnd::PassReaderUnavailable,
        io::ErrorKind::NotFound => PassEnd::PassDiscRemoved,
        _ => PassEnd::PassDiscUnreadable,
    }
}

impl Linux {
    fn media(&self, device: &linux::LinuxDrive) -> io::Result<Media> {
        let mut media = device.media()?;
        if media.access == Access::Allowed && media.present.is_none() {
            media.tray = (self.ops.status)(&device.device);
        }
        Ok(media)
    }

    fn devices(&self) -> impl Iterator<Item = linux::LinuxDrive> + '_ {
        linux::list().unwrap_or_default().into_iter().filter(|d| self.allowed.is_empty() || self.allowed.contains(&d.device)).take(MAX_DEVICES)
    }
}

impl DriveBackend for Linux {
    fn list(&self) -> Vec<Drive> {
        self.devices().map(|d| describe(d.id.clone(), self.media(&d).ok())).collect()
    }

    fn state(&self, drive: &str) -> Option<Drive> {
        let d = self.devices().find(|d| d.id == drive)?;
        Some(describe(d.id.clone(), self.media(&d).ok()))
    }

    fn watch(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    fn open(&self, drive: &str, generation: u64) -> Result<Box<dyn DiscFolder>, PassEnd> {
        let device = self.devices().find(|d| d.id == drive).ok_or(PassEnd::PassDiscRemoved)?;
        let current = describe(device.id.clone(), Some(self.media(&device).map_err(read_error)?));
        if current.state == DriveState::Empty {
            return Err(PassEnd::PassDiscRemoved);
        }
        if current.generation != generation {
            return Err(PassEnd::PassDiscChanged);
        }
        if current.state != DriveState::Ready {
            return Err(PassEnd::PassReaderUnavailable);
        }
        let file = File::open(&device.device).map_err(read_error)?;
        if !file.metadata().map_err(read_error)?.file_type().is_block_device() {
            return Err(PassEnd::PassReaderUnavailable);
        }
        let reader = DiscReader::open(file, 0);
        // A swap during filesystem traversal can look like a parse failure.
        let after = self.media(&device).map_err(read_error)?;
        if after.present == Some(false) {
            return Err(PassEnd::PassDiscRemoved);
        }
        if after.generation != generation {
            return Err(PassEnd::PassDiscChanged);
        }
        Ok(Box::new(Folder(Rc::new(RefCell::new(reader.map_err(read_error)?)))))
    }

    fn target(&self, drive: &str, generation: u64) -> Result<DriveTarget, PassEnd> {
        let device = self.devices().find(|d| d.id == drive).ok_or(PassEnd::PassDiscRemoved)?;
        let current = describe(device.id.clone(), Some(self.media(&device).map_err(read_error)?));
        crate::disc_end(&current, generation)?;
        Ok(DriveTarget { drive: device.id, generation, device: device.device, generic: device.generic, listed_bytes: 0 })
    }

    fn eject(&self, drive: &str, generation: u64) -> Result<(), &'static str> {
        let device = self.devices().find(|d| d.id == drive).ok_or("OPTICAL_DRIVE_NOT_FOUND")?;
        let current = describe(device.id.clone(), self.media(&device).ok());
        eject_checked(&current, generation, || (self.ops.eject)(&device.device))
    }
}

/// Open the tray only for a ready drive holding the disc the caller saw.
fn eject_checked(current: &Drive, generation: u64, eject: impl FnOnce() -> io::Result<()>) -> Result<(), &'static str> {
    match current.state {
        DriveState::Empty => return Err("OPTICAL_DISC_REMOVED"),
        DriveState::PermissionDenied => return Err("OPTICAL_DRIVE_PERMISSION_DENIED"),
        _ => {}
    }
    if current.generation != generation {
        return Err("OPTICAL_DISC_CHANGED");
    }
    if current.state != DriveState::Ready {
        return Err("OPTICAL_DISC_UNREADABLE");
    }
    eject().map_err(|e| match e.kind() {
        // Mounted or locked by another program.
        io::ErrorKind::ResourceBusy => "OPTICAL_DRIVE_BUSY",
        io::ErrorKind::PermissionDenied => "OPTICAL_DRIVE_PERMISSION_DENIED",
        _ => "OPTICAL_DRIVE_NOT_FOUND",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn native_navigation_reads_metadata_and_never_opens_streams() {
        let index = "BDMV/INDEX.BDMV";
        let stream = "BDMV/STREAM/00001.M2TS";
        let unrelated = "OTHER/FILE.BIN";
        let bytes = crate::iso_fixture::iso(&[(index, b"INDX0200".to_vec()), (stream, vec![7; 4096]), (unrelated, vec![1])]);
        let disc = DiscReader::open(io::Cursor::new(bytes), 0).unwrap();
        let folder = Folder(Rc::new(RefCell::new(disc)));
        assert_eq!(folder.list(&|| true), Err(PassEnd::PassCancelled));
        for path in [stream, unrelated, "../BDMV/INDEX.BDMV"] {
            assert!(matches!(folder.read(path), Err(PassEnd::PassRefused)));
        }
        let mut first = folder.read(index).unwrap();
        let mut prefix = [0; 4];
        first.read_exact(&mut prefix).unwrap();
        assert_eq!(&prefix, b"INDX");
        let frame = crate::navigation::encode(&folder, None, &|| false).unwrap();
        let nav = crate::navigation::decode(&frame).unwrap();
        assert_eq!(nav.entries.len(), 2);
        assert_eq!(nav.contents(0), Some(b"INDX0200".as_slice()));
        assert_eq!(nav.entries[1].path, stream);
        assert_eq!(nav.entries[1].length, 4096);
        assert!(nav.contents(1).is_none());
        first.read_exact(&mut prefix).unwrap();
        assert_eq!(&prefix, b"0200");
        assert_eq!(first.read(&mut prefix).unwrap(), 0);
        assert_eq!(crate::navigation::encode(&folder, Some([0; 32]), &|| false), Err(PassEnd::PassDiscChanged));
    }

    #[test]
    fn checkin_keeps_media_facts_separate_from_access() {
        let mut media = Media { generation: 4, access: Access::Allowed, present: Some(false), tray: None, label: None, dvd: false, blu_ray: false };
        assert_eq!(describe("drive".into(), Some(media.clone())).state, DriveState::Empty);
        media.generation += 1;
        media.present = Some(true);
        assert_eq!(describe("drive".into(), Some(media.clone())).state, DriveState::Ready);
        media.access = Access::Denied;
        media.blu_ray = true;
        media.label = Some("FIXTURE".into());
        let drive = describe("drive".into(), Some(media));
        assert_eq!(drive.generation, 5);
        assert_eq!(drive.label.as_deref(), Some("FIXTURE"));
        assert_eq!(drive.formats, [DiscFormat::BluRay]);
        assert_eq!(drive.state, DriveState::PermissionDenied);
    }

    #[test]
    fn the_status_check_reports_loading_and_faulted_drives() {
        let mut media = Media { generation: 1, access: Access::Allowed, present: None, tray: None, label: None, dvd: false, blu_ray: false };
        for (tray, state) in [
            (None, DriveState::Unavailable),
            (Some(Tray::Empty), DriveState::Empty),
            (Some(Tray::Loading), DriveState::Loading),
            (Some(Tray::Ready), DriveState::Ready),
            (Some(Tray::Faulted), DriveState::Faulted),
        ] {
            media.tray = tray;
            assert_eq!(describe("drive".into(), Some(media.clone())).state, state);
        }
        // udev's answer, when there is one, decides.
        media.present = Some(true);
        assert_eq!(describe("drive".into(), Some(media.clone())).state, DriveState::Ready);
        media.access = Access::Denied;
        assert_eq!(describe("drive".into(), Some(media)).state, DriveState::PermissionDenied);
    }

    #[test]
    fn the_tray_opens_only_for_the_ready_disc_the_caller_saw() {
        let drive = |state, generation| Drive { id: "drive".into(), state, generation, formats: vec![], label: None };
        let opened = Cell::new(0);
        let open = |r: io::Result<()>| {
            opened.set(opened.get() + 1);
            r
        };
        assert_eq!(eject_checked(&drive(DriveState::Ready, 3), 3, || open(Ok(()))), Ok(()));
        assert_eq!(opened.get(), 1);
        for (state, generation, code) in [
            (DriveState::Empty, 3, "OPTICAL_DISC_REMOVED"),
            (DriveState::Ready, 2, "OPTICAL_DISC_CHANGED"),
            (DriveState::PermissionDenied, 3, "OPTICAL_DRIVE_PERMISSION_DENIED"),
            (DriveState::Loading, 3, "OPTICAL_DISC_UNREADABLE"),
            (DriveState::Faulted, 3, "OPTICAL_DISC_UNREADABLE"),
            (DriveState::Unavailable, 3, "OPTICAL_DISC_UNREADABLE"),
        ] {
            assert_eq!(eject_checked(&drive(state, 3), generation, || open(Ok(()))), Err(code));
        }
        assert_eq!(opened.get(), 1, "a refused eject never touches the tray");
        for (kind, code) in [
            (io::ErrorKind::ResourceBusy, "OPTICAL_DRIVE_BUSY"),
            (io::ErrorKind::PermissionDenied, "OPTICAL_DRIVE_PERMISSION_DENIED"),
            (io::ErrorKind::NotFound, "OPTICAL_DRIVE_NOT_FOUND"),
        ] {
            assert_eq!(eject_checked(&drive(DriveState::Ready, 3), 3, || open(Err(kind.into()))), Err(code));
        }
    }
}
