//! The Linux drive backend. Its change events are the kernel's uevents for
//! optical block devices, read from a netlink socket once the worker first
//! watches. Where none arrive (a container outside the host's network
//! namespace, or a socket the worker may not open), the worker's bounded
//! inventory poll, which runs on a blocking thread, still finds insertions
//! and removals.
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileTypeExt;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};

use mediaprobe::DiscReader;
use scryer_transcode_link::checkin::{DiscFormat, DiscKind, Drive, DriveState, MAX_DEVICES};
use scryer_transcode_link::messages::{EjectRefusal, PassEnd};
use scryer_transcode_link::navigation_fault::{NavigationFault, NavigationFaultKind as Fault};
use tokio::sync::watch;

use crate::device_folder::Folder;
use crate::linux::{self, Access, DriveOps, Media, Tray};
use crate::linux_sectors::asking;
use crate::reader::DriveTarget;
use crate::{DiscFolder, DriveBackend, Inventory, Unread};

struct Linux {
    allowed: HashSet<PathBuf>,
    ops: DriveOps,
    changes: watch::Sender<u64>,
    discs: Discs,
    #[cfg(target_os = "linux")]
    listening: std::sync::Once,
}

impl Inventory {
    /// Construction does no I/O. Only the opted-in worker polls this backend.
    /// The worker supplies the device operations: a nonblocking drive-status
    /// check, for containers without a udev database, and the tray.
    pub fn linux(devices: &[PathBuf], ops: DriveOps) -> Self {
        Self::new(Arc::new(Linux {
            ops,
            allowed: devices.iter().cloned().collect(),
            changes: watch::Sender::default(),
            discs: Discs::default(),
            #[cfg(target_os = "linux")]
            listening: std::sync::Once::new(),
        }))
    }
}

/// What a disc itself says of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Said {
    label: Option<String>,
    kind: Option<DiscKind>,
}

/// What was read off the discs themselves, where udev does not say it: what
/// kind of disc it is, and its label in a container without udev's database.
/// Each drive's, with the disc it is of. One entry a drive, at most
/// [`MAX_DEVICES`].
#[derive(Default)]
struct Discs(Mutex<HashMap<String, (u64, Said)>>);

impl Discs {
    /// Give `drive` what its disc was read to say, if it was read. What udev
    /// says goes first.
    fn known(&self, drive: &mut Drive) -> bool {
        if drive.state != DriveState::Ready || drive.disc_kind.is_some() {
            return true;
        }
        let discs = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Some((_, read)) = discs.get(&drive.id).filter(|(generation, _)| *generation == drive.generation) else { return false };
        drive.label = drive.label.take().or_else(|| read.label.clone());
        drive.disc_kind = read.kind.clone();
        true
    }

    /// [`Discs::known`], after one `read` of a disc not read yet. A disc
    /// that would not say is not asked again.
    fn learn(&self, drive: &mut Drive, read: impl FnOnce() -> Option<Said>) {
        if self.known(drive) {
            return;
        }
        let read = read().unwrap_or_default();
        let read = Said { label: read.label.filter(|label| label.len() <= 256), ..read };
        self.0.lock().unwrap_or_else(PoisonError::into_inner).insert(drive.id.clone(), (drive.generation, read));
        self.known(drive);
    }

    fn keep(&self, drives: &[Drive]) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).retain(|id, _| drives.iter().any(|d| d.id == *id));
    }
}

/// Read the disc in `device`: its file system's own tables, and the start of
/// a Blu-ray's index.
fn read_disc<R: io::Read + io::Seek>(device: R) -> Option<Said> {
    let mut disc = DiscReader::open(device, 0).ok()?;
    let kind = crate::disc_kind::of_reader(&mut disc);
    Some(Said { label: disc.volume_label().map(str::to_owned), kind })
}

fn describe(id: String, media: Option<Media>) -> Drive {
    let mut drive = Drive { id, state: DriveState::Unavailable, generation: 0, formats: Vec::new(), label: None, disc_kind: None };
    if let Some(media) = media {
        drive.generation = media.generation;
        drive.label = media.label;
        drive.disc_kind = media.audio_cd.then_some(DiscKind::AudioCd);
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
            (Access::Unavailable, _, _) | (Access::Allowed, None, None) => DriveState::Unavailable,
        };
    }
    drive
}

fn read_error(kind: Fault, error: &io::Error) -> Unread {
    let end = match error.kind() {
        io::ErrorKind::FileTooLarge => PassEnd::PassDiscTooLarge,
        io::ErrorKind::PermissionDenied => PassEnd::PassReaderUnavailable,
        io::ErrorKind::NotFound => PassEnd::PassDiscRemoved,
        _ => PassEnd::PassDiscUnreadable,
    };
    Unread::new(end, kind).by(error)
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
    /// A container sees the host's drives in `/sys` whether or not it was
    /// given one, so only a drive with its device node here counts.
    fn present(&self) -> bool {
        self.devices().any(|d| std::fs::metadata(&d.device).is_ok())
    }

    fn list(&self) -> Vec<Drive> {
        let mut drives = Vec::new();
        for d in self.devices() {
            let mut drive = describe(d.id.clone(), self.media(&d).ok());
            self.discs.learn(&mut drive, || read_disc(asking(File::open(&d.device).ok()?)));
            drives.push(drive);
        }
        self.discs.keep(&drives);
        drives
    }

    fn state(&self, drive: &str) -> Option<Drive> {
        let d = self.devices().find(|d| d.id == drive)?;
        let mut drive = describe(d.id.clone(), self.media(&d).ok());
        // Asked for while a read has the drive, so nothing is read here.
        self.discs.known(&mut drive);
        Some(drive)
    }

    fn watch(&self) -> watch::Receiver<u64> {
        #[cfg(target_os = "linux")]
        self.listening.call_once(|| uevents::listen(self.changes.clone()));
        self.changes.subscribe()
    }

    fn open(&self, drive: &str, generation: u64) -> Result<Box<dyn DiscFolder>, Unread> {
        let device = self.devices().find(|d| d.id == drive).ok_or_else(crate::gone)?;
        let current = describe(device.id.clone(), Some(self.media(&device).map_err(|e| read_error(Fault::MediaNotRead, &e))?));
        if current.state == DriveState::Empty {
            return Err(Unread::new(PassEnd::PassDiscRemoved, Fault::NoDisc));
        }
        if current.generation != generation {
            return Err(Unread::new(PassEnd::PassDiscChanged, Fault::OtherDisc));
        }
        if current.state != DriveState::Ready {
            let fault = NavigationFault { state: Some(current.state), ..NavigationFault::new(Fault::DriveNotReady) };
            return Err(Unread { end: PassEnd::PassReaderUnavailable, fault: Some(fault) });
        }
        let not_opened = |e: io::Error| read_error(Fault::DeviceNotOpened, &e);
        let file = File::open(&device.device).map_err(not_opened)?;
        if !file.metadata().map_err(not_opened)?.file_type().is_block_device() {
            return Err(Unread::new(PassEnd::PassReaderUnavailable, Fault::NotABlockDevice));
        }
        let reader = DiscReader::open(asking(file), 0).map_err(|e| read_error(Fault::FileSystemNotRead, &e));
        // A swap during filesystem traversal can look like a parse failure.
        // The end is then the swap's, and what is told is what failed.
        let failed = || reader.as_ref().err().and_then(|unread| unread.fault.clone());
        let after = self.media(&device).map_err(|e| read_error(Fault::MediaNotRead, &e).after(failed()))?;
        if after.present == Some(false) {
            return Err(Unread::new(PassEnd::PassDiscRemoved, Fault::NoDisc).after(failed()));
        }
        if after.generation != generation {
            return Err(Unread::new(PassEnd::PassDiscChanged, Fault::OtherDisc).after(failed()));
        }
        Ok(Box::new(Folder(Rc::new(RefCell::new(reader?)))))
    }

    fn target(&self, drive: &str, generation: u64) -> Result<DriveTarget, Unread> {
        let device = self.devices().find(|d| d.id == drive).ok_or_else(crate::gone)?;
        let current = describe(device.id.clone(), Some(self.media(&device).map_err(|e| read_error(Fault::MediaNotRead, &e))?));
        crate::disc_end(&current, generation, None)?;
        Ok(DriveTarget { drive: device.id, generation, device: device.device, generic: device.generic, listed_bytes: 0, listed: Vec::new(), image: None })
    }

    fn eject(&self, drive: &str, generation: u64) -> Result<(), EjectRefusal> {
        let device = self.devices().find(|d| d.id == drive).ok_or(EjectRefusal::DriveNotFound)?;
        let current = describe(device.id.clone(), self.media(&device).ok());
        crate::eject_checked(&current, generation, || (self.ops.eject)(&device.device))
    }
}

/// Whether a kernel uevent is about an optical block device: a block
/// device named `srN`, added, removed or changed (a disc in or out).
fn optical_event(message: &[u8]) -> bool {
    let mut fields = message.split(|&b| b == 0);
    // The header is `<action>@<devpath>`; the fields follow it.
    if !fields.next().is_some_and(|header| header.contains(&b'@')) {
        return false;
    }
    let (mut block, mut optical) = (false, false);
    for field in fields {
        match field {
            b"SUBSYSTEM=block" => block = true,
            _ => {
                if let Some(name) = field.strip_prefix(b"DEVNAME=") {
                    let name = name.rsplit(|&b| b == b'/').next().unwrap_or(name);
                    optical = linux::numbered(std::ffi::OsStr::from_bytes(name), b"sr");
                }
            }
        }
    }
    block && optical
}

#[cfg(target_os = "linux")]
mod uevents {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    use tokio::sync::watch;

    /// The kernel's own uevent group; udev's rebroadcasts are another.
    const KERNEL_GROUP: u32 = 1;
    /// Longer messages are cut short by the kernel's own limit of 8 KiB.
    const MESSAGE: usize = 8 * 1024;

    fn socket() -> Option<OwnedFd> {
        // SAFETY: plain socket calls on a descriptor this function owns;
        // the address is zeroed, then filled as the kernel expects.
        unsafe {
            let fd = libc::socket(libc::AF_NETLINK, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, libc::NETLINK_KOBJECT_UEVENT);
            if fd < 0 {
                return None;
            }
            let fd = OwnedFd::from_raw_fd(fd);
            let mut address: libc::sockaddr_nl = std::mem::zeroed();
            address.nl_family = libc::AF_NETLINK as libc::sa_family_t;
            address.nl_groups = KERNEL_GROUP;
            let size = std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t;
            (libc::bind(fd.as_raw_fd(), (&raw const address).cast(), size) == 0).then_some(fd)
        }
    }

    /// Ring `changes` for each optical uevent, on a thread that waits in
    /// the kernel between them. Without a socket, nothing runs.
    pub(super) fn listen(changes: watch::Sender<u64>) {
        let Some(fd) = socket() else { return };
        let _ = std::thread::Builder::new().name("optical-uevents".into()).spawn(move || {
            let mut buffer = vec![0u8; MESSAGE];
            loop {
                // SAFETY: receives into a buffer of the stated size; the
                // sender's address is written into a zeroed sockaddr_nl.
                let (n, sender) = unsafe {
                    let mut from: libc::sockaddr_nl = std::mem::zeroed();
                    let mut size = std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t;
                    let n = libc::recvfrom(fd.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len(), libc::MSG_TRUNC, (&raw mut from).cast(), &mut size);
                    (n, from.nl_pid)
                };
                if n < 0 {
                    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    // A full receive queue (ENOBUFS) lost events: ring once
                    // so the inventory looks again, and go on.
                    if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOBUFS) {
                        changes.send_modify(|rev| *rev = rev.wrapping_add(1));
                        continue;
                    }
                    return;
                }
                let n = n as usize;
                // Only the kernel's own messages, whole.
                if sender != 0 || n > buffer.len() {
                    continue;
                }
                if super::optical_event(&buffer[..n]) {
                    changes.send_modify(|rev| *rev = rev.wrapping_add(1));
                }
            }
        });
    }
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
        assert_eq!(folder.list(&|| true), Err(PassEnd::PassCancelled.into()));
        for path in [stream, unrelated, "../BDMV/INDEX.BDMV"] {
            assert_eq!(folder.read(path).err(), Some(Unread::new(PassEnd::PassRefused, Fault::FileNotNavigation).at(path)));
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
        assert_eq!(crate::navigation::encode(&folder, Some([0; 32]), &|| false), Err(Unread::new(PassEnd::PassDiscChanged, Fault::FingerprintDiffers)));
    }

    #[test]
    fn a_device_error_keeps_its_end_and_says_what_failed() {
        use scryer_transcode_link::navigation_fault::IoFaultKind;
        for (code, end, kind) in [
            (libc::EACCES, PassEnd::PassReaderUnavailable, IoFaultKind::PermissionDenied),
            (libc::ENOENT, PassEnd::PassDiscRemoved, IoFaultKind::NotFound),
            (libc::EIO, PassEnd::PassDiscUnreadable, IoFaultKind::DeviceError),
        ] {
            let unread = read_error(Fault::DeviceNotOpened, &io::Error::from_raw_os_error(code));
            let fault = unread.fault.unwrap();
            assert_eq!((unread.end, fault.kind), (end, Fault::DeviceNotOpened));
            assert_eq!(fault.io.map(|io| (io.kind, io.code)), Some((kind, Some(code))));
        }
    }

    #[test]
    fn only_kernel_events_for_optical_block_devices_count() {
        let event = |fields: &[&str]| fields.join("\0").into_bytes();
        let sr = event(&[
            "change@/devices/synthetic/block/sr0",
            "ACTION=change",
            "DEVPATH=/devices/synthetic/block/sr0",
            "SUBSYSTEM=block",
            "DEVNAME=sr0",
            "DISK_MEDIA_CHANGE=1",
        ]);
        assert!(optical_event(&sr));
        assert!(optical_event(&event(&["add@/devices/synthetic/block/sr12", "SUBSYSTEM=block", "DEVNAME=/dev/sr12"])));
        assert!(optical_event(&event(&["remove@/devices/synthetic/block/sr1", "SUBSYSTEM=block", "DEVNAME=sr1"])));
        for other in [
            event(&["change@/devices/synthetic/block/sda", "SUBSYSTEM=block", "DEVNAME=sda"]),
            event(&["add@/devices/synthetic/scsi_generic/sg0", "SUBSYSTEM=scsi_generic", "DEVNAME=sg0"]),
            event(&["change@/devices/synthetic/block/sr0", "SUBSYSTEM=bdi", "DEVNAME=sr0"]),
            event(&["change@/devices/synthetic/block/srx", "SUBSYSTEM=block", "DEVNAME=srx"]),
            // udev's own rebroadcast format, and a header-less message.
            b"libudev\0\xfe\xed\xca\xfeSUBSYSTEM=block\0DEVNAME=sr0".to_vec(),
            event(&["SUBSYSTEM=block", "DEVNAME=sr0"]),
            Vec::new(),
        ] {
            assert!(!optical_event(&other), "{:?}", String::from_utf8_lossy(&other));
        }
    }

    #[test]
    fn checkin_keeps_media_facts_separate_from_access() {
        let mut media =
            Media { generation: 4, access: Access::Allowed, present: Some(false), tray: None, label: None, dvd: false, blu_ray: false, audio_cd: false };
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
    fn what_udev_does_not_say_is_read_once_from_each_disc() {
        let drive = |state, generation, label: Option<&str>| Drive {
            id: "drive".into(),
            state,
            generation,
            formats: vec![],
            label: label.map(Into::into),
            disc_kind: None,
        };
        let (discs, reads) = (Discs::default(), Cell::new(0));
        let learn = |mut drive: Drive, label: Option<&str>, kind: Option<DiscKind>| {
            discs.learn(&mut drive, || {
                reads.set(reads.get() + 1);
                Some(Said { label: label.map(Into::into), kind })
            });
            (drive.label, drive.disc_kind)
        };
        let dvd = Some(DiscKind::DvdVideo);
        // Nothing is read of a drive with no disc ready, or of an audio CD.
        assert_eq!(learn(drive(DriveState::Loading, 1, None), Some("SYNTHETIC"), dvd.clone()), (None, None));
        let audio = Drive { disc_kind: Some(DiscKind::AudioCd), ..drive(DriveState::Ready, 1, None) };
        assert_eq!(learn(audio, Some("SYNTHETIC"), dvd.clone()), (None, Some(DiscKind::AudioCd)));
        assert_eq!(reads.get(), 0);
        for (generation, label, expected, read) in
            [(1, Some("ONE"), Some("ONE"), 1), (1, Some("OTHER"), Some("ONE"), 1), (2, None, None, 2), (2, Some("TWO"), None, 2)]
        {
            assert_eq!(learn(drive(DriveState::Ready, generation, None), label, dvd.clone()), (expected.map(Into::into), dvd.clone()));
            assert_eq!(reads.get(), read);
        }
        assert_eq!(learn(drive(DriveState::Ready, 3, None), Some(&"x".repeat(257)), None), (None, None));
        assert_eq!(learn(drive(DriveState::Ready, 3, None), Some("THREE"), dvd.clone()), (None, None), "one that would not say is not asked again");
        // udev's label stays, and the kind is read all the same.
        for _ in 0..2 {
            assert_eq!(learn(drive(DriveState::Ready, 4, Some("UDEV")), Some("FOUR"), dvd.clone()), (Some("UDEV".into()), dvd.clone()));
            assert_eq!(reads.get(), 4);
        }
        let (mut same, mut next) = (drive(DriveState::Ready, 4, None), drive(DriveState::Ready, 5, None));
        assert!(discs.known(&mut same) && !discs.known(&mut next));
        assert_eq!((same.label.as_deref(), same.disc_kind, next.label, next.disc_kind), (Some("FOUR"), dvd, None, None));
        discs.keep(&[]);
        assert!(!discs.known(&mut drive(DriveState::Ready, 4, None)));
    }

    #[test]
    fn a_disc_says_its_kind_from_the_device() {
        let bytes = crate::iso_fixture::iso(&[("BDMV/INDEX.BDMV", b"INDX0300".to_vec()), ("BDMV/STREAM/00001.M2TS", vec![7; 4096])]);
        assert_eq!(read_disc(io::Cursor::new(bytes)).unwrap().kind, Some(DiscKind::UhdBlurayVideo));
        assert_eq!(read_disc(io::Cursor::new(vec![0; 1 << 20])), None, "no file system");
        let media = Media { generation: 4, access: Access::Allowed, present: Some(true), tray: None, label: None, dvd: false, blu_ray: false, audio_cd: true };
        assert_eq!(describe("drive".into(), Some(media)).disc_kind, Some(DiscKind::AudioCd));
    }

    #[test]
    fn the_status_check_reports_loading_and_faulted_drives() {
        let mut media = Media { generation: 1, access: Access::Allowed, present: None, tray: None, label: None, dvd: false, blu_ray: false, audio_cd: false };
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
        let drive = |state, generation| Drive { id: "drive".into(), state, generation, formats: vec![], label: None, disc_kind: None };
        let opened = Cell::new(0);
        let open = |r: io::Result<()>| {
            opened.set(opened.get() + 1);
            r
        };
        assert_eq!(crate::eject_checked(&drive(DriveState::Ready, 3), 3, || open(Ok(()))), Ok(()));
        assert_eq!(opened.get(), 1);
        for (state, generation, code) in [
            (DriveState::Empty, 3, EjectRefusal::DiscRemoved),
            (DriveState::Ready, 2, EjectRefusal::DiscChanged),
            (DriveState::PermissionDenied, 3, EjectRefusal::DrivePermissionDenied),
            (DriveState::Loading, 3, EjectRefusal::DiscUnreadable),
            (DriveState::Faulted, 3, EjectRefusal::DiscUnreadable),
            (DriveState::Unavailable, 3, EjectRefusal::DiscUnreadable),
        ] {
            assert_eq!(crate::eject_checked(&drive(state, 3), generation, || open(Ok(()))), Err(code));
        }
        assert_eq!(opened.get(), 1, "a refused eject never touches the tray");
        for (kind, code) in [
            (io::ErrorKind::ResourceBusy, EjectRefusal::DriveBusy),
            (io::ErrorKind::PermissionDenied, EjectRefusal::DrivePermissionDenied),
            (io::ErrorKind::NotFound, EjectRefusal::DriveNotFound),
        ] {
            assert_eq!(crate::eject_checked(&drive(DriveState::Ready, 3), 3, || open(Err(kind.into()))), Err(code));
        }
    }
}
