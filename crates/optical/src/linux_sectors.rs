//! A disc read through Linux's block device, and why a sector of it was not.
//!
//! The kernel gives one error, `EIO`, for whatever a drive answers a read
//! with: a scratched sector, and one the drive will not hand out because it
//! is scrambled and nobody authenticated. So after such an error, and never
//! before one, the drive is asked for that sector itself, with a SCSI READ(10)
//! through the `SG_IO` ioctl of the same open device, and its sense data says
//! which it was ([`Asking`]). A refusal is an error [`crate::unread::io_fault`]
//! gives as copy protection. Any other answer, and none, leaves the error as
//! the kernel gave it.
//!
//! The block device is read through the page cache, whose pages hold two
//! sectors or more: one the drive refuses fails the read of a clear one beside
//! it. The drive hands that one out when it is asked, and it is then given as
//! read.
//!
//! Neither needs more than the device open for reading: the kernel lets anyone
//! who has that send the commands that only read, and READ(10) is one. Without
//! `CAP_SYS_RAWIO` it refuses others, not this.
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;

use crate::dvd_sectors::SECTOR;

/// Why a drive asked for a sector itself did not hand it out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Withheld {
    /// The disc's copy protection covers it.
    CopyProtected,
    /// It failed otherwise: the kernel's error stands.
    Failed,
    /// It was not asked: the kernel takes no such command for this file, or
    /// not from this process.
    NotAsked,
}

/// Asks a drive for the sector of this number.
pub(crate) type Ask<D> = fn(&D, u64, &mut [u8; SECTOR]) -> Result<(), Withheld>;

/// A disc whose drive is asked why, where a read of it fails.
pub(crate) struct Asking<D> {
    disc: D,
    ask: Ask<D>,
    /// The sector last withheld. It is not asked for again.
    last: Option<(u64, Withheld)>,
}

/// The block device `disc`.
pub(crate) fn asking(disc: File) -> Asking<File> {
    Asking::new(disc, read_10)
}

impl<D> Asking<D> {
    pub(crate) fn new(disc: D, ask: Ask<D>) -> Self {
        Self { disc, ask, last: None }
    }
}

impl<D: Read + Seek> Asking<D> {
    /// What the drive gives of the sector the read that ended with `error`
    /// starts in.
    fn asked(&mut self, buf: &mut [u8], error: io::Error) -> io::Result<usize> {
        // A read that fails leaves the place where it was.
        let at = self.disc.stream_position()?;
        let (number, within) = (at / SECTOR as u64, (at % SECTOR as u64) as usize);
        let mut sector = [0; SECTOR];
        let answer = match self.last {
            Some((last, withheld)) if last == number => Err(withheld),
            _ => (self.ask)(&self.disc, number, &mut sector),
        };
        match answer {
            Ok(()) => {
                let read = sector.get(within..).unwrap_or_default().read(buf)?;
                self.disc.seek(SeekFrom::Start(at.saturating_add(read as u64)))?;
                Ok(read)
            }
            Err(withheld) => {
                self.last = Some((number, withheld));
                Err(match withheld {
                    Withheld::CopyProtected => io::Error::new(error.kind(), CopyProtected(error)),
                    Withheld::Failed | Withheld::NotAsked => error,
                })
            }
        }
    }
}

impl<D: Read + Seek> Read for Asking<D> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.disc.read(buf) {
            Err(error) if error.raw_os_error() == Some(libc::EIO) => self.asked(buf, error),
            read => read,
        }
    }
}

impl<D: Seek> Seek for Asking<D> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.disc.seek(to)
    }
}

/// The kernel's error for a read the drive refused for the disc's copy
/// protection.
#[derive(Debug)]
struct CopyProtected(io::Error);

impl std::fmt::Display for CopyProtected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the drive refused a copy-protected sector: {}", self.0)
    }
}

impl std::error::Error for CopyProtected {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// The kernel's error in `error`, if that is one of a refusal.
pub(crate) fn copy_protected(error: &io::Error) -> Option<&io::Error> {
    error.get_ref()?.downcast_ref::<CopyProtected>().map(|refusal| &refusal.0)
}

/// The most sense data taken: a command's own facts are in its first 14
/// bytes.
const SENSE: usize = 64;

/// SAM's CHECK CONDITION status: there is sense data.
const CHECK_CONDITION: u8 = 0x02;

/// How a command ended.
struct Ended<'a> {
    /// The drive's status byte.
    status: u8,
    /// Whether it went to the drive and back without an error of the adapter
    /// or the kernel.
    carried: bool,
    /// Whether all of the sector came.
    whole: bool,
    sense: &'a [u8],
}

impl Ended<'_> {
    fn answer(&self) -> Result<(), Withheld> {
        match self.status {
            0 if self.carried && self.whole => Ok(()),
            CHECK_CONDITION if Sense::of(self.sense).is_some_and(Sense::is_copy_protection) => Err(Withheld::CopyProtected),
            _ => Err(Withheld::Failed),
        }
    }
}

/// What SPC calls the sense key, the additional sense code and its
/// qualifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Sense {
    key: u8,
    asc: u8,
    ascq: u8,
}

impl Sense {
    /// Of a command that just ended, from its sense data in the fixed or the
    /// descriptor format. `None` for what is cut short, in no known format,
    /// or of an earlier command (a deferred error).
    fn of(data: &[u8]) -> Option<Self> {
        let byte = |n: usize| data.get(n).copied();
        match byte(0)? & 0x7f {
            0x70 => {
                // The bytes after the eighth that are the drive's.
                let additional = usize::from(byte(7)?);
                (additional >= 6).then_some(Self { key: byte(2)? & 0xf, asc: byte(12)?, ascq: byte(13)? })
            }
            0x72 => Some(Self { key: byte(1)? & 0xf, asc: byte(2)?, ascq: byte(3)? }),
            _ => None,
        }
    }

    /// ILLEGAL REQUEST with one of MMC's answers for a disc's protection:
    /// COPY PROTECTION KEY EXCHANGE FAILURE with AUTHENTICATION FAILURE, KEY
    /// NOT PRESENT, KEY NOT ESTABLISHED, READ OF SCRAMBLED SECTOR WITHOUT
    /// AUTHENTICATION, MEDIA REGION CODE IS MISMATCHED TO LOGICAL UNIT REGION,
    /// and DRIVE REGION MUST BE PERMANENT/REGION RESET COUNT ERROR. The
    /// qualifiers after them are of binding nonces, which no read is refused
    /// for.
    fn is_copy_protection(self) -> bool {
        matches!(self, Self { key: 0x5, asc: 0x6f, ascq: 0x00..=0x05 })
    }
}

/// `struct sg_io_hdr` (`scsi/sg.h`).
#[repr(C)]
struct SgIoHdr {
    interface_id: libc::c_int,
    dxfer_direction: libc::c_int,
    cmd_len: libc::c_uchar,
    mx_sb_len: libc::c_uchar,
    iovec_count: libc::c_ushort,
    dxfer_len: libc::c_uint,
    dxferp: *mut libc::c_void,
    cmdp: *mut libc::c_uchar,
    sbp: *mut libc::c_uchar,
    timeout: libc::c_uint,
    flags: libc::c_uint,
    pack_id: libc::c_int,
    usr_ptr: *mut libc::c_void,
    status: libc::c_uchar,
    masked_status: libc::c_uchar,
    msg_status: libc::c_uchar,
    sb_len_wr: libc::c_uchar,
    host_status: libc::c_ushort,
    driver_status: libc::c_ushort,
    resid: libc::c_int,
    duration: libc::c_uint,
    info: libc::c_uint,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<SgIoHdr>() == 88);

/// `scsi/sg.h`.
const SG_IO: u32 = 0x2285;
/// `scsi/sg.h`.
const SG_DXFER_FROM_DEV: libc::c_int = -3;
/// The time the kernel gives a disc drive's read of its own (`SR_TIMEOUT`).
/// A command that runs out of it has its drive reset, so no less.
const TIMEOUT_MILLIS: libc::c_uint = 30_000;

/// READ(10) of one block, which a disc's sector is.
fn read_10_command(number: u64) -> Option<[u8; 10]> {
    let [a, b, c, d] = u32::try_from(number).ok()?.to_be_bytes();
    Some([0x28, 0, a, b, c, d, 0, 0, 1, 0])
}

/// Ask the drive `disc` is open on for a sector.
fn read_10(disc: &File, number: u64, sector: &mut [u8; SECTOR]) -> Result<(), Withheld> {
    let mut command = read_10_command(number).ok_or(Withheld::NotAsked)?;
    let mut sense = [0u8; SENSE];
    let mut io = SgIoHdr {
        interface_id: libc::c_int::from(b'S'),
        dxfer_direction: SG_DXFER_FROM_DEV,
        cmd_len: command.len() as libc::c_uchar,
        mx_sb_len: SENSE as libc::c_uchar,
        iovec_count: 0,
        dxfer_len: SECTOR as libc::c_uint,
        dxferp: sector.as_mut_ptr().cast(),
        cmdp: command.as_mut_ptr(),
        sbp: sense.as_mut_ptr(),
        timeout: TIMEOUT_MILLIS,
        flags: 0,
        pack_id: 0,
        usr_ptr: std::ptr::null_mut(),
        status: 0,
        masked_status: 0,
        msg_status: 0,
        sb_len_wr: 0,
        host_status: 0,
        driver_status: 0,
        resid: 0,
        duration: 0,
        info: 0,
    };
    // SAFETY: a live descriptor borrowed for the call, and a header laid out
    // as the kernel's, whose three pointers are to live buffers of the lengths
    // beside them, which nothing else uses meanwhile. The call is synchronous,
    // writes no more than those lengths and keeps no pointer. A file that is
    // no such device refuses the request and touches none of them.
    if unsafe { libc::ioctl(disc.as_raw_fd(), SG_IO as _, &raw mut io) } != 0 {
        return Err(Withheld::NotAsked);
    }
    let ended = Ended {
        status: io.status,
        carried: io.host_status == 0 && io.driver_status == 0,
        whole: io.resid == 0,
        sense: sense.get(..usize::from(io.sb_len_wr)).unwrap_or(&sense),
    };
    ended.answer()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unread::io_fault;
    use scryer_transcode_link::navigation_fault::{IoFault, IoFaultKind};
    use std::cell::{Cell, RefCell};

    fn fixed(key: u8, asc: u8, ascq: u8) -> Vec<u8> {
        let mut data = vec![0; 18];
        // With its information field said to be valid, and the bits beside
        // the key set.
        (data[0], data[2], data[7], data[12], data[13]) = (0xf0, 0xe0 | key, 10, asc, ascq);
        data
    }

    fn descriptor(key: u8, asc: u8, ascq: u8) -> Vec<u8> {
        vec![0x72, key, asc, ascq, 0, 0, 0, 0]
    }

    fn checked(sense: &[u8]) -> Result<(), Withheld> {
        Ended { status: CHECK_CONDITION, carried: true, whole: false, sense }.answer()
    }

    #[test]
    fn a_refusal_for_copy_protection_is_told_from_every_other_answer() {
        for format in [fixed, descriptor] {
            for ascq in 0..=0xff {
                let answer = if ascq <= 5 { Withheld::CopyProtected } else { Withheld::Failed };
                assert_eq!(checked(&format(5, 0x6f, ascq)), Err(answer), "{ascq:#x}");
            }
            // An unrecovered read error, a block past the end, no disc, and
            // the protection's code with another key.
            for (key, asc, ascq) in [(3, 0x11, 0), (5, 0x21, 0), (2, 0x3a, 0), (3, 0x6f, 3), (0, 0, 0)] {
                assert_eq!(checked(&format(key, asc, ascq)), Err(Withheld::Failed), "{key:#x} {asc:#x} {ascq:#x}");
            }
        }
    }

    #[test]
    fn sense_data_cut_short_or_of_no_format_says_nothing() {
        for (whole, needed) in [(fixed(5, 0x6f, 3), 14), (descriptor(5, 0x6f, 3), 4)] {
            for length in 0..=whole.len() {
                assert_eq!(Sense::of(&whole[..length]).is_some(), length >= needed, "{length}");
            }
        }
        // The drive's own length ends before the code.
        let mut short = fixed(5, 0x6f, 3);
        short[7] = 5;
        assert_eq!(Sense::of(&short), None);
        // Every first byte there is, over bytes that would be a refusal:
        // only a current error's two are read.
        for first in 0..=u8::MAX {
            for mut data in [fixed(5, 0x6f, 3), descriptor(5, 0x6f, 3), vec![0xff; SENSE], vec![0; SENSE]] {
                data[0] = first;
                assert_eq!(Sense::of(&data).is_some(), matches!(first & 0x7f, 0x72) || (first & 0x7f == 0x70 && data[7] >= 6), "{first:#x}");
            }
        }
    }

    #[test]
    fn a_sector_is_handed_out_only_whole_and_without_an_error() {
        let ended = |status, carried, whole| Ended { status, carried, whole, sense: &[] }.answer();
        assert_eq!(ended(0, true, true), Ok(()));
        for (status, carried, whole) in [(0, false, true), (0, true, false), (CHECK_CONDITION, true, true), (0x08, true, true)] {
            assert_eq!(ended(status, carried, whole), Err(Withheld::Failed), "{status} {carried} {whole}");
        }
    }

    #[test]
    fn one_block_is_asked_for_by_its_number() {
        assert_eq!(read_10_command(0x0102_0304), Some([0x28, 0, 1, 2, 3, 4, 0, 0, 1, 0]));
        assert_eq!(read_10_command(1 << 32), None);
    }

    /// The system refuses the ioctl, as it does where it is not permitted.
    #[test]
    fn a_file_is_no_drive_to_ask() {
        let file = File::open(std::env::current_exe().unwrap()).unwrap();
        assert_eq!(read_10(&file, 0, &mut [0; SECTOR]), Err(Withheld::NotAsked));
    }

    /// How many sectors a page holds.
    const PAGE: u64 = 2;

    /// Sectors of their own number each, read a page at a time as Linux does:
    /// one that is withheld fails the read of its page.
    struct Paged {
        sectors: u64,
        withheld: Vec<(u64, Withheld)>,
        at: Cell<u64>,
        asked: RefCell<Vec<u64>>,
    }

    impl Paged {
        fn new(withheld: &[(u64, Withheld)]) -> Asking<Self> {
            let disc = Self { sectors: 8, withheld: withheld.to_vec(), at: Cell::new(0), asked: RefCell::default() };
            Asking::new(disc, |disc, number, sector| {
                disc.asked.borrow_mut().push(number);
                match disc.withheld.iter().find(|(withheld, _)| *withheld == number) {
                    Some((_, withheld)) => Err(*withheld),
                    None => {
                        sector.fill(number as u8);
                        Ok(())
                    }
                }
            })
        }
    }

    impl Read for Paged {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut read = 0;
            while read < buf.len() && self.at.get() < self.sectors * SECTOR as u64 {
                let number = self.at.get() / SECTOR as u64;
                if self.withheld.iter().any(|(withheld, _)| withheld / PAGE == number / PAGE) {
                    // As the kernel, which gives what came before.
                    return if read == 0 { Err(io::Error::from_raw_os_error(libc::EIO)) } else { Ok(read) };
                }
                buf[read] = number as u8;
                read += 1;
                self.at.set(self.at.get() + 1);
            }
            Ok(read)
        }
    }

    impl Seek for Paged {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            let at = match to {
                SeekFrom::Start(at) => at,
                SeekFrom::Current(by) => self.at.get().checked_add_signed(by).unwrap(),
                SeekFrom::End(_) => panic!("nobody asks for the end"),
            };
            self.at.set(at);
            Ok(at)
        }
    }

    const EIO: Option<i32> = Some(libc::EIO);

    #[test]
    fn a_refused_sector_is_copy_protected_and_a_clear_one_in_its_page_is_read() {
        let mut disc = Paged::new(&[(3, Withheld::CopyProtected)]);
        let mut read = Vec::new();
        let error = disc.read_to_end(&mut read).unwrap_err();
        assert_eq!(io_fault(&error), IoFault { kind: IoFaultKind::CopyProtected, code: EIO });
        let clear: Vec<u8> = (0..3).flat_map(|number| [number; SECTOR]).collect();
        assert!(read == clear);
        assert_eq!(*disc.disc.asked.borrow(), [2, 3]);
        // The clear one from within, and what is after them.
        for (at, wanted) in [(2 * SECTOR + 2040, 8), (4 * SECTOR, 4 * SECTOR)] {
            disc.seek(SeekFrom::Start(at as u64)).unwrap();
            let mut piece = vec![0xff; wanted];
            disc.read_exact(&mut piece).unwrap();
            assert!(piece.iter().zip(at..).all(|(&byte, at)| usize::from(byte) == at / SECTOR), "{at}");
        }
    }

    #[test]
    fn a_failing_sector_is_asked_for_once() {
        let mut disc = Paged::new(&[(0, Withheld::CopyProtected), (4, Withheld::Failed)]);
        for number in [0, 0, 4, 4] {
            disc.seek(SeekFrom::Start(number * SECTOR as u64 + 5)).unwrap();
            assert!(disc.read(&mut [0; 16]).is_err());
        }
        assert_eq!(*disc.disc.asked.borrow(), [0, 4]);
        disc.seek(SeekFrom::Start(6 * SECTOR as u64)).unwrap();
        disc.read_exact(&mut [0; 2 * SECTOR]).unwrap();
        assert_eq!(disc.disc.asked.borrow().len(), 2, "a read that does not fail asks for nothing");
    }

    #[test]
    fn a_drive_that_failed_otherwise_or_was_not_asked_leaves_the_kernels_error() {
        for withheld in [Withheld::Failed, Withheld::NotAsked] {
            let mut disc = Paged::new(&[(0, withheld)]);
            for _ in 0..2 {
                let error = disc.read(&mut [0; 16]).unwrap_err();
                assert_eq!(error.raw_os_error(), EIO);
                assert_eq!(io_fault(&error), IoFault { kind: IoFaultKind::DeviceError, code: EIO });
            }
        }
    }
}
