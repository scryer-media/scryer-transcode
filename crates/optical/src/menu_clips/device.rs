//! What the helper needs of the system it runs on: the drive opened to be
//! read, the disc's navigation as the worker took it, and files of its own
//! to write and read again.
#[cfg(any(all(windows, target_pointer_width = "64"), test))]
use std::io::{self, Read, Seek, SeekFrom};
#[cfg(any(all(windows, target_pointer_width = "64"), test))]
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
pub(super) use linux::*;
#[cfg(all(windows, target_pointer_width = "64"))]
pub(super) use windows::*;

/// A disc's sector: what a raw volume is read in whole numbers of.
#[cfg(any(all(windows, target_pointer_width = "64"), test))]
const SECTOR: usize = 2048;

/// The most read from the device at once.
#[cfg(any(all(windows, target_pointer_width = "64"), test))]
const MOST: usize = 32 * SECTOR;

/// The name a drive letter's volume is opened by to be read raw; `None` for
/// what is no drive letter (`E:`).
#[cfg(any(all(windows, target_pointer_width = "64"), test))]
fn raw_volume(device: &Path) -> Option<PathBuf> {
    let (letter, rest) = device.to_str()?.split_at_checked(1)?;
    (rest == ":" && letter.bytes().all(|b| b.is_ascii_alphabetic())).then(|| PathBuf::from(format!(r"\\.\{letter}:")))
}

/// A device that is read only in whole sectors, at whole sectors and into
/// memory aligned to them, given out at any place and length. No sector is
/// read that holds none of the bytes asked for: one the drive cannot read
/// must not fail a read beside it.
#[cfg(any(all(windows, target_pointer_width = "64"), test))]
pub(super) struct Aligned<D> {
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

#[cfg(any(all(windows, target_pointer_width = "64"), test))]
impl<D: Read + Seek> Aligned<D> {
    /// `disc`, of `length` bytes.
    pub(super) fn new(disc: D, length: u64) -> Self {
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

#[cfg(any(all(windows, target_pointer_width = "64"), test))]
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

#[cfg(any(all(windows, target_pointer_width = "64"), test))]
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

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Path;

    use crate::device_folder::Folder;

    /// The drive's block device, which is read at any place and length.
    pub(in super::super) fn open(device: &Path) -> io::Result<File> {
        File::open(device)
    }

    /// The worker reads the navigation from the device too.
    pub(in super::super) fn navigation<R>(_: &Path, disc: Folder<R>) -> Folder<R> {
        disc
    }

    /// A new file only this user may read.
    pub(in super::super) fn create(path: &Path) -> io::Result<File> {
        OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(path)
    }
}

#[cfg(all(windows, target_pointer_width = "64"))]
mod windows {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};

    use windows_sys::Win32::System::IO::DeviceIoControl;

    use super::{Aligned, raw_volume};
    use crate::device_folder::{Folder, Mounted};
    use crate::volume::Tree;

    const FILE_SHARE_READ_WRITE: u32 = 0x1 | 0x2;
    /// `CTL_CODE(IOCTL_DISK_BASE, 0x17, METHOD_BUFFERED, FILE_READ_ACCESS)`.
    const IOCTL_DISK_GET_LENGTH_INFO: u32 = 0x0007_405C;

    /// The drive letter's raw volume, beside the system's own use of it.
    pub(in super::super) fn open(device: &Path) -> io::Result<Aligned<File>> {
        let volume = raw_volume(device).ok_or(io::ErrorKind::InvalidInput)?;
        let volume = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ_WRITE).open(volume)?;
        let length = length(&volume)?;
        Ok(Aligned::new(volume, length))
    }

    /// The volume's length, which a seek to its end does not give.
    fn length(volume: &File) -> io::Result<u64> {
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

    /// The worker reads the navigation from the mounted volume.
    pub(in super::super) fn navigation<R>(device: &Path, disc: Folder<R>) -> Mounted<R> {
        let mut root = device.as_os_str().to_owned();
        root.push("\\");
        Mounted { volume: Tree { root: PathBuf::from(root) }, disc }
    }

    /// A new file nobody else opens while it is open here. It lies in the
    /// run's folder, whose access it has.
    pub(in super::super) fn create(path: &Path) -> io::Result<File> {
        OpenOptions::new().read(true).write(true).create_new(true).share_mode(0).open(path)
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
