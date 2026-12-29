//! What the helper needs of the system it runs on: the drive opened to be
//! read, the disc's navigation as the worker took it, and files of its own
//! to write and read again.
//!
//! What is a system's own is only what names the device to be read, tells its
//! length, reads it and tells where its volume is mounted ([`system`]).
use std::cell::Cell;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use scryer_dvdcss_sys::{Dvd, Fault};
use scryer_transcode_command::DiscFile;
use scryer_transcode_link::messages::PassEnd;
use scryer_transcode_link::navigation_fault::NavigationFaultKind;

use super::descrambled::{Descrambled, Keyed, Library, log};
use crate::device_folder::{Folder, Mounted};
use crate::volume::Tree;
use crate::{DiscFolder, Unread};

#[cfg_attr(target_os = "linux", path = "device/linux.rs")]
#[cfg_attr(target_os = "macos", path = "device/macos.rs")]
#[cfg_attr(all(windows, target_pointer_width = "64"), path = "device/windows.rs")]
#[cfg_attr(not(any(target_os = "linux", target_os = "macos", all(windows, target_pointer_width = "64"))), path = "device/other.rs")]
mod system;

/// The drive's device, only to be read, beside the system's own use of it.
pub(super) fn open(device: &Path) -> io::Result<Aligned<system::Disc>> {
    opened(device).map(|(disc, length)| Aligned::new(disc, length))
}

/// [`open`], and the disc's length: every sector of it as the drive gives it.
pub(crate) fn whole(device: &Path) -> io::Result<(Aligned<impl Read + Seek>, u64)> {
    opened(device).map(|(disc, length)| (Aligned::new(disc, length), length))
}

/// Opens the disc in the drive `device` names through libdvdcss.
pub(crate) fn library(device: &Path) -> Library {
    let name = system::keyed(device);
    Box::new(move || {
        let dvd = Dvd::open(name.as_deref().ok_or(Fault::BadPath)?)?;
        Ok(Box::new(dvd) as Box<dyn Keyed>)
    })
}

fn opened(device: &Path) -> io::Result<(system::Disc, u64)> {
    let disc = File::open(system::raw(device).ok_or(io::ErrorKind::InvalidInput)?)?;
    let length = system::length(&disc)?;
    Ok((system::disc(disc), length))
}

/// [`open`], where a protected DVD's scrambled sectors come descrambled once
/// what is given beside it is set: it says that the disc is a DVD.
pub(super) fn open_descrambled(device: &Path) -> io::Result<(Aligned<Descrambled<system::Disc>>, Rc<Cell<bool>>)> {
    let (disc, length) = opened(device)?;
    let dvd = Rc::new(Cell::new(false));
    let disc = Descrambled::new(disc, length, dvd.clone(), library(device), Box::new(log));
    Ok((Aligned::new(disc, length), dvd))
}

/// Where the worker took a disc's navigation from.
#[allow(dead_code, reason = "a system has one or two of these")]
enum Taken {
    /// The device itself.
    Device,
    /// The volume the system mounted here.
    Volume(PathBuf),
    /// A volume, and it is not mounted now: the disc is out, or something
    /// took it.
    NotMounted,
}

/// The disc's navigation from where the worker took it.
pub(super) enum Navigated<R> {
    Device(Folder<R>),
    Volume(Mounted<R>),
    NotMounted,
}

/// To be asked for before the library is loaded, which may take the disc
/// from the system.
pub(super) fn navigation<R>(device: &Path, disc: Folder<R>) -> Navigated<R> {
    match system::taken(device) {
        Taken::Device => Navigated::Device(disc),
        Taken::Volume(root) => Navigated::Volume(Mounted { volume: Tree { root }, disc }),
        Taken::NotMounted => Navigated::NotMounted,
    }
}

impl<R: Read + Seek + 'static> Navigated<R> {
    fn folder(&self) -> Result<&dyn DiscFolder, Unread> {
        match self {
            Self::Device(folder) => Ok(folder),
            Self::Volume(volume) => Ok(volume),
            Self::NotMounted => Err(Unread::new(PassEnd::PassDiscUnreadable, NavigationFaultKind::VolumeNotMounted)),
        }
    }
}

impl<R: Read + Seek + 'static> DiscFolder for Navigated<R> {
    fn list(&self, cancelled: &dyn Fn() -> bool) -> Result<Vec<DiscFile>, Unread> {
        self.folder()?.list(cancelled)
    }

    fn read(&self, path: &str) -> Result<Box<dyn Read>, Unread> {
        self.folder()?.read(path)
    }
}

/// A new file nobody else reads. It lies in a folder of the worker's own.
pub(crate) fn create(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    system::private(options.read(true).write(true).create_new(true)).open(path)
}

/// A disc's sector: what a raw volume is read in whole numbers of.
const SECTOR: usize = 2048;

/// The most read from the device at once.
const MOST: usize = 32 * SECTOR;

/// The name a drive letter's volume is opened by to be read raw; `None` for
/// what is no drive letter (`E:`).
#[cfg(any(all(windows, target_pointer_width = "64"), test))]
fn raw_volume(device: &Path) -> Option<PathBuf> {
    let (letter, rest) = device.to_str()?.split_at_checked(1)?;
    (rest == ":" && letter.bytes().all(|b| b.is_ascii_alphabetic())).then(|| PathBuf::from(format!(r"\\.\{letter}:")))
}

/// The name of the disk `/dev/diskN` is (`diskN`); `None` for what is no
/// whole disk's device.
#[cfg(any(target_os = "macos", test))]
fn whole_disk(device: &Path) -> Option<&str> {
    let name = device.to_str()?.strip_prefix("/dev/")?;
    let number = name.strip_prefix("disk")?;
    (!number.is_empty() && number.len() <= 9 && number.bytes().all(|b| b.is_ascii_digit())).then_some(name)
}

/// The length of a disc of `blocks` blocks of `size` bytes, which must be
/// read in whole sectors.
#[cfg(any(target_os = "macos", test))]
fn disc_length(size: u32, blocks: u64) -> io::Result<u64> {
    let whole = size != 0 && (SECTOR as u64).is_multiple_of(size.into());
    whole.then(|| blocks.checked_mul(size.into())).flatten().ok_or_else(|| io::ErrorKind::InvalidData.into())
}

/// A device that is read only in whole sectors, at whole sectors and into
/// memory aligned to them, given out at any place and length. No sector is
/// read that holds none of the bytes asked for: one the drive cannot read
/// must not fail a read beside it.
pub(crate) struct Aligned<D> {
    disc: D,
    /// The device's length, of whole sectors.
    length: u64,
    at: u64,
    /// [`MOST`] bytes from its first aligned one on.
    buffer: Vec<u8>,
    /// Where on the device the sectors in the buffer start, and how many of
    /// its bytes they are.
    held: (u64, usize),
}

impl<D: Read + Seek> Aligned<D> {
    /// `disc`, of `length` bytes.
    pub(crate) fn new(disc: D, length: u64) -> Self {
        Self { disc, length: length - length % SECTOR as u64, at: 0, buffer: vec![0; MOST + SECTOR], held: (0, 0) }
    }

    /// The bytes held from the place read next on; empty when it is not.
    fn left(&self) -> &[u8] {
        let (start, length) = self.held;
        let first = self.buffer.as_ptr().align_offset(SECTOR);
        let held = self.buffer.get(first..).and_then(|sectors| sectors.get(..length));
        let from = self.at.checked_sub(start).and_then(|from| usize::try_from(from).ok());
        held.zip(from).and_then(|(held, from)| held.get(from..)).unwrap_or_default()
    }

    /// Hold the sectors of the next `wanted` bytes, or the first of them.
    fn hold(&mut self, wanted: usize) -> io::Result<()> {
        self.held = (0, 0);
        let within = self.at % SECTOR as u64;
        let start = self.at - within;
        let sectors = (within as usize).saturating_add(wanted).min(MOST).next_multiple_of(SECTOR);
        let length = usize::try_from(self.length.saturating_sub(start)).unwrap_or(usize::MAX).min(sectors);
        let first = self.buffer.as_ptr().align_offset(SECTOR);
        let into = self.buffer.get_mut(first..).and_then(|sectors| sectors.get_mut(..length)).ok_or(io::ErrorKind::InvalidInput)?;
        self.disc.seek(SeekFrom::Start(start))?;
        let read = self.disc.read(into)?;
        self.held = (start, read - read % SECTOR);
        Ok(())
    }
}

impl<D: Read + Seek> Read for Aligned<D> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.at >= self.length {
            return Ok(0);
        }
        if self.left().is_empty() {
            self.hold(buf.len())?;
        }
        let read = self.left().read(buf)?;
        self.at = self.at.saturating_add(read as u64);
        Ok(read)
    }
}

impl<D> Seek for Aligned<D> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let at = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::Current(by) => self.at.checked_add_signed(by),
            SeekFrom::End(by) => self.length.checked_add_signed(by),
        };
        self.at = at.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drive_letter_names_its_raw_volume_and_nothing_else_does() {
        assert_eq!(raw_volume(Path::new("E:")), Some(PathBuf::from(r"\\.\E:")));
        for other in ["", "E", ":", "E:\\", "EE:", "1:", "é:", r"\\.\E:", "/dev/sr0"] {
            assert_eq!(raw_volume(Path::new(other)), None, "{other}");
        }
    }

    #[test]
    fn only_a_whole_disks_device_names_a_disk() {
        for (device, disk) in [("/dev/disk4", "disk4"), ("/dev/disk12", "disk12")] {
            assert_eq!(whole_disk(Path::new(device)), Some(disk));
        }
        for other in
            ["", "disk4", "/dev/disk", "/dev/disk4s1", "/dev/rdisk4", "/dev/disk4/../disk0", "/dev/disk-4", "/dev/disk٤", "/dev/sr0", "/dev/disk1234567890"]
        {
            assert_eq!(whole_disk(Path::new(other)), None, "{other}");
        }
    }

    #[test]
    fn a_disc_is_as_long_as_its_blocks() {
        assert_eq!(disc_length(2048, 12_219_392).unwrap(), 25_025_314_816);
        assert_eq!(disc_length(512, 8).unwrap(), 4096);
        // What cannot be read in whole sectors, and what no disc is.
        for (size, blocks) in [(0, 1), (2352, 1), (4096, 1), (2048, u64::MAX)] {
            assert_eq!(disc_length(size, blocks).unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
    }

    /// No disk has this number, so nothing is opened.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_disc_that_is_not_there_is_told_by_its_cause() {
        use crate::unread::io_fault;
        use scryer_transcode_link::navigation_fault::IoFaultKind;
        use std::{cell::RefCell, rc::Rc};

        let absent = Path::new("/dev/disk999999999");
        assert_eq!(open(absent).err().map(|e| io_fault(&e).kind), Some(IoFaultKind::NotFound));
        assert_eq!(open(Path::new("/dev/disk4s1")).err().map(|e| io_fault(&e).kind), Some(IoFaultKind::InvalidInput));
        // Its volume is not taken for an empty disc.
        let image = crate::iso_fixture::iso(&[("BDMV/index.bdmv", b"index".to_vec())]);
        let disc = mediaprobe::DiscReader::open(io::Cursor::new(image), 0).unwrap();
        let volume = navigation(absent, Folder(Rc::new(RefCell::new(disc))));
        let unread = volume.list(&|| false).unwrap_err();
        assert_eq!(unread.fault.map(|fault| fault.kind), Some(NavigationFaultKind::VolumeNotMounted));
        assert!(volume.read("BDMV/index.bdmv").is_err());
        // A file is no disc: the system says so, and it is not given a length.
        let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
        assert!(system::length(&file).is_err());
    }

    /// A raw volume: it refuses what is not of whole sectors.
    struct Raw {
        bytes: Vec<u8>,
        at: u64,
        /// A sector that cannot be read.
        bad: Option<u64>,
        reads: u32,
    }

    impl Read for &mut Raw {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            assert!(self.at.is_multiple_of(SECTOR as u64) && buf.len().is_multiple_of(SECTOR) && !buf.is_empty());
            assert_eq!(buf.as_ptr().align_offset(SECTOR), 0);
            assert!(self.at + buf.len() as u64 <= self.bytes.len() as u64, "past the end");
            self.reads += 1;
            let sectors = self.at / SECTOR as u64..(self.at + buf.len() as u64) / SECTOR as u64;
            if self.bad.is_some_and(|bad| sectors.contains(&bad)) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            buf.copy_from_slice(&self.bytes[self.at as usize..][..buf.len()]);
            Ok(buf.len())
        }
    }

    impl Seek for &mut Raw {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            let SeekFrom::Start(at) = to else { panic!("a raw volume knows no end") };
            self.at = at;
            Ok(at)
        }
    }

    const LENGTH: usize = 40 * SECTOR;

    fn raw(bad: Option<u64>) -> Raw {
        Raw { bytes: (0..LENGTH).map(|n| (n / 251) as u8 ^ (n % 251) as u8).collect(), at: 0, bad, reads: 0 }
    }

    #[test]
    fn any_range_is_read_in_whole_sectors() {
        let whole = raw(None).bytes;
        let mut raw = raw(None);
        let mut disc = Aligned::new(&mut raw, LENGTH as u64 + 7);
        assert_eq!(disc.seek(SeekFrom::End(0)).unwrap(), LENGTH as u64);
        assert_eq!(disc.read(&mut [0; 1]).unwrap(), 0);
        for (from, length) in [(0, 1), (1, 2047), (2047, 2), (4096, 2048), (5000, MOST), (3, LENGTH - 3), (LENGTH - 1, 1), (0, LENGTH)] {
            let mut got = vec![0; length];
            disc.seek(SeekFrom::Start(from as u64)).unwrap();
            disc.read_exact(&mut got).unwrap();
            assert!(got == whole[from..from + length], "{from} {length}");
            assert_eq!(disc.stream_position().unwrap(), (from + length) as u64);
        }
        // What lies past the end is not there.
        disc.seek(SeekFrom::End(-3)).unwrap();
        let mut rest = Vec::new();
        disc.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, whole[LENGTH - 3..]);
        assert!(disc.seek(SeekFrom::Current(-(LENGTH as i64) - 1)).is_err());
    }

    #[test]
    fn a_sector_is_read_once_for_the_small_reads_in_it() {
        let mut raw = raw(None);
        let mut disc = Aligned::new(&mut raw, LENGTH as u64);
        for _ in 0..SECTOR / 16 {
            disc.read_exact(&mut [0; 16]).unwrap();
        }
        assert_eq!(raw.reads, 1);
    }

    #[test]
    fn a_sector_that_cannot_be_read_fails_only_the_reads_of_it() {
        let mut raw = raw(Some(3));
        let mut disc = Aligned::new(&mut raw, LENGTH as u64);
        let mut read = |from: usize, length: usize| {
            disc.seek(SeekFrom::Start(from as u64)).unwrap();
            disc.read_exact(&mut vec![0; length]).is_ok()
        };
        assert!(read(0, 3 * SECTOR));
        assert!(!read(3 * SECTOR + 5, 1));
        assert!(read(4 * SECTOR, 1));
        assert!(!read(2 * SECTOR, SECTOR + 1));
    }
}
