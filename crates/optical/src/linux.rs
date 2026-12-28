//! Linux drive inventory. Discovery and media facts read sysfs and the udev
//! database and open no device. Where udev has no record of the media (a
//! container), the backend asks the worker's status check instead, which
//! opens the block device without blocking for the drive-status ioctl; that
//! does not spin the disc.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Only the opaque id belongs in a worker check-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxDrive {
    pub id: String,
    pub device: PathBuf,
    /// Absent when the kernel has no generic SCSI node for the drive.
    pub generic: Option<PathBuf>,
}

/// Enumerate the kernel's optical block devices, including empty drives.
/// Call only when optical discovery is enabled.
pub fn list() -> io::Result<Vec<LinuxDrive>> {
    inventory(Path::new("/sys/block"))
}

pub(crate) fn numbered(name: &OsStr, prefix: &[u8]) -> bool {
    match name.as_bytes().strip_prefix(prefix) {
        Some(n) => !n.is_empty() && n.iter().all(u8::is_ascii_digit),
        None => false,
    }
}

fn generic_node(device: &Path) -> io::Result<Option<PathBuf>> {
    let entries = match fs::read_dir(device.join("scsi_generic")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut node = None;
    for entry in entries {
        let name = entry?.file_name();
        if !numbered(&name, b"sg") {
            continue;
        }
        if node.is_some() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "ambiguous generic SCSI device"));
        }
        node = Some(Path::new("/dev").join(name));
    }
    Ok(node)
}

fn drive_id(target: &Path) -> String {
    // The /sys/block symlink ends in .../H:C:T:L/block/srN. Keep the
    // physical port and channel, target and LUN across host renumbering.
    let address = target.parent().and_then(Path::parent).unwrap_or(target);
    let mut identity = address.to_path_buf();
    let scsi = address.file_name().and_then(OsStr::to_str).and_then(|s| s.split_once(':'));
    if let (Some((host, rest)), Some(port)) = (scsi, address.ancestors().nth(3)) {
        let (channel_target, _) = rest.rsplit_once(':').unwrap_or((rest, ""));
        let suffix = format!("host{host}/target{host}:{channel_target}/{host}:{rest}");
        if address.ends_with(suffix) {
            identity = port.join(rest);
        }
    }
    crate::opaque_id(identity.as_os_str().as_bytes())
}

fn inventory(block: &Path) -> io::Result<Vec<LinuxDrive>> {
    let mut drives = Vec::new();
    for entry in fs::read_dir(block)? {
        let entry = entry?;
        let name = entry.file_name();
        if !numbered(&name, b"sr") {
            continue;
        }
        let target = match fs::read_link(entry.path()) {
            Ok(target) => target,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let device = entry.path().join("device");
        // SCSI peripheral type 5 covers CD, DVD and Blu-ray drives.
        match fs::read_to_string(device.join("type")) {
            Ok(kind) if kind.trim() == "5" => {}
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
        drives.push(LinuxDrive { id: drive_id(&target), device: Path::new("/dev").join(name), generic: generic_node(&device)? });
    }
    drives.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    if drives.windows(2).any(|pair| pair[0].id == pair[1].id) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "ambiguous optical drive identity"));
    }
    Ok(drives)
}

/// Kernel generation, media hints and access rights. No device is opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Media {
    pub generation: u64,
    pub access: Access,
    /// Unknown when udev is unavailable (for example in a container).
    pub present: Option<bool>,
    /// The drive-status check's answer, when udev had none.
    pub tray: Option<Tray>,
    pub blu_ray: bool,
    pub dvd: bool,
    /// A CD of audio tracks and no other.
    pub audio_cd: bool,
    pub label: Option<String>,
}

/// What the drive's own status check reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tray {
    /// No disc, or the tray is open.
    Empty,
    /// A disc is in and the drive is not ready yet.
    Loading,
    Ready,
    /// The check itself failed with an I/O error.
    Faulted,
}

/// The device operations the worker supplies: a status check that does
/// not spin the disc, and opening the tray.
#[derive(Debug, Clone, Copy)]
pub struct DriveOps {
    pub status: fn(&Path) -> Option<Tray>,
    pub eject: fn(&Path) -> io::Result<()>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Allowed,
    Denied,
    Unavailable,
}

fn access_to(path: &Path) -> Access {
    use std::ffi::{CString, c_char, c_int};
    unsafe extern "C" {
        fn access(path: *const c_char, mode: c_int) -> c_int;
    }
    let Ok(name) = CString::new(path.as_os_str().as_bytes()) else {
        return Access::Unavailable;
    };
    // SAFETY: the NUL-terminated path lives through the call. R_OK | W_OK
    // only checks the real user's permissions. A subsequent open can still fail.
    if unsafe { access(name.as_ptr(), 4 | 2) } == 0 {
        Access::Allowed
    } else if io::Error::last_os_error().kind() == io::ErrorKind::PermissionDenied {
        Access::Denied
    } else {
        Access::Unavailable
    }
}

impl LinuxDrive {
    pub fn media(&self) -> io::Result<Media> {
        let name = self.device.file_name().filter(|name| numbered(name, b"sr")).ok_or(io::ErrorKind::InvalidInput)?;
        let root = Path::new("/sys/block").join(name);
        let generation = fs::read_to_string(root.join("diskseq"))?.trim().parse().map_err(|_| io::ErrorKind::InvalidData)?;
        let dev = fs::read_to_string(root.join("dev"))?;
        let dev = dev.trim();
        if !dev.bytes().all(|b| b.is_ascii_digit() || b == b':') {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let access = match access_to(&self.device) {
            Access::Allowed => self.generic.as_deref().map_or(Access::Unavailable, access_to),
            other => other,
        };
        let mut media = Media { generation, access, present: None, tray: None, label: None, blu_ray: false, dvd: false, audio_cd: false };
        // A drive can report a nonzero sector count while empty. Only use
        // the kernel change sequence and the media-specific udev properties.
        if let Ok(file) = fs::File::open(format!("/run/udev/data/b{dev}")) {
            use std::io::Read;
            let mut record = Vec::new();
            const LIMIT: u64 = 128 * 1024;
            if file.take(LIMIT + 1).read_to_end(&mut record).is_ok() && record.len() as u64 <= LIMIT {
                media.properties(&String::from_utf8_lossy(&record));
            }
        }
        Ok(media)
    }
}

impl Media {
    fn properties(&mut self, record: &str) {
        let mut identified = false;
        let mut present = false;
        let (mut audio, mut data) = (false, false);
        let mut label = None;
        for line in record.lines() {
            match line {
                "E:ID_CDROM=1" => identified = true,
                "E:ID_CDROM_MEDIA=1" => present = true,
                _ if line.starts_with("E:ID_CDROM_MEDIA_BD") && line.ends_with("=1") => self.blu_ray = true,
                _ if line.starts_with("E:ID_CDROM_MEDIA_DVD") && line.ends_with("=1") => self.dvd = true,
                // udev writes neither for a count of none.
                _ if line.starts_with("E:ID_CDROM_MEDIA_TRACK_COUNT_AUDIO=") => audio = true,
                _ if line.starts_with("E:ID_CDROM_MEDIA_TRACK_COUNT_DATA=") => data = true,
                _ => {
                    if let Some(value) = line.strip_prefix("E:ID_FS_LABEL=")
                        && !value.is_empty()
                        && value.len() <= 256
                        && !value.chars().any(char::is_control)
                    {
                        label = Some(value.to_owned());
                    }
                }
            }
        }
        self.present = identified.then_some(present);
        self.label = label.filter(|_| self.present == Some(true));
        self.blu_ray &= self.present == Some(true);
        self.dvd &= self.present == Some(true);
        self.audio_cd = self.present == Some(true) && audio && !data;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn media_is_independent_of_drive_capabilities_and_permissions() {
        let mut media = Media { generation: 42, access: Access::Denied, present: None, tray: None, label: None, blu_ray: false, dvd: false, audio_cd: false };
        media.properties("E:ID_CDROM=1\nE:ID_CDROM_BD=1\nE:ID_FS_LABEL=old");
        assert_eq!(media.present, Some(false));
        assert!(!media.blu_ray);
        assert!(media.label.is_none());
        media.properties("E:ID_CDROM=1\nE:ID_CDROM_MEDIA=1\nE:ID_CDROM_MEDIA_BD=1\nE:ID_FS_LABEL=TEST");
        assert_eq!(media.present, Some(true));
        assert_eq!(media.label.as_deref(), Some("TEST"));
        assert!(media.blu_ray && !media.dvd);
        assert_eq!(media.access, Access::Denied);
        for (tracks, audio) in [("AUDIO=12", true), ("AUDIO=12\nE:ID_CDROM_MEDIA_TRACK_COUNT_DATA=1", false), ("DATA=1", false)] {
            media.properties(&format!("E:ID_CDROM=1\nE:ID_CDROM_MEDIA=1\nE:ID_CDROM_MEDIA_TRACK_COUNT_{tracks}"));
            assert_eq!(media.audio_cd, audio, "{tracks}");
        }
        media.properties("E:ID_CDROM=1");
        assert!(!media.blu_ray && media.label.is_none());
    }

    #[test]
    fn id_tracks_port_and_lun_across_kernel_renumbering() {
        let id = drive_id(Path::new("../devices/usb1/host4/target4:0:0/4:0:0:0/block/sr0"));
        for (port, lun, same) in [("usb1", 0, true), ("usb2", 0, false), ("usb1", 1, false)] {
            let path = format!("../devices/{port}/host9/target9:0:0/9:0:0:{lun}/block/sr5");
            assert_eq!(id == drive_id(Path::new(&path)), same);
        }
        assert_eq!(id.len(), 16);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn sysfs_pairs_generic_by_device_and_keeps_drives_without_one() {
        let root = std::env::temp_dir().join(format!("optical-sysfs-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let block = root.join("block");
        fs::create_dir(&block).unwrap();
        for (name, kind) in [("sr0", "5"), ("sr11", "5"), ("sr2", "0"), ("sda", "5"), ("srX", "5")] {
            let target = root.join(name).join("block").join(name);
            let device = target.join("device");
            fs::create_dir_all(&device).unwrap();
            fs::write(device.join("type"), format!("{kind}\n")).unwrap();
            symlink(target, block.join(name)).unwrap();
        }
        symlink(root.join("removed"), block.join("sr3")).unwrap();
        let generic = block.join("sr11/device/scsi_generic");
        fs::create_dir_all(generic.join("sg7")).unwrap();
        fs::create_dir(generic.join("sg-other")).unwrap();
        let drives = inventory(&block).unwrap();
        assert_eq!(drives.len(), 2);
        assert!(drives[0].id < drives[1].id);
        assert!(drives.iter().any(|d| d.device == Path::new("/dev/sr0") && d.generic.is_none()));
        assert!(drives.iter().any(|d| d.device == Path::new("/dev/sr11") && d.generic.as_deref() == Some(Path::new("/dev/sg7"))));
        fs::create_dir(generic.join("sg9")).unwrap();
        assert_eq!(inventory(&block).unwrap_err().kind(), io::ErrorKind::InvalidData);
        fs::remove_dir_all(root).unwrap();
    }
}
