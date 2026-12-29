//! How a look at a disc ended, and what failed in it: made where it fails,
//! so nothing on the way up has to guess.
use std::io;

use scryer_transcode_link::messages::PassEnd;
use scryer_transcode_link::navigation_fault::{IoFault, IoFaultKind, NavigationFault, NavigationFaultKind};

/// The disc or its navigation was not read. The pass ends `end`; `fault` is
/// what failed, absent where the end says it all (a cancel, a refused pass).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unread {
    pub end: PassEnd,
    pub fault: Option<NavigationFault>,
}

impl From<PassEnd> for Unread {
    fn from(end: PassEnd) -> Self {
        Self { end, fault: None }
    }
}

impl Unread {
    pub(crate) fn new(end: PassEnd, kind: NavigationFaultKind) -> Self {
        Self { end, fault: Some(NavigationFault::new(kind)) }
    }

    fn with(mut self, fact: impl FnOnce(NavigationFault) -> NavigationFault) -> Self {
        self.fault = self.fault.map(fact);
        self
    }

    /// At `path`, from the disc's root.
    pub(crate) fn at(self, path: &str) -> Self {
        self.with(|f| f.naming(path))
    }

    /// The file there is listed with `length` bytes.
    pub(crate) fn listed(self, length: u64) -> Self {
        self.with(|f| NavigationFault { length: Some(length), ..f })
    }

    /// In the piece of the file from `offset`.
    pub(crate) fn from_offset(self, offset: u64) -> Self {
        self.with(|f| NavigationFault { offset: Some(offset), ..f })
    }

    pub(crate) fn by(self, error: &io::Error) -> Self {
        self.with(|f| NavigationFault { io: Some(io_fault(error)), ..f })
    }

    /// Found after `earlier`, which came first and so is what is told; the
    /// end stays this one's.
    pub(crate) fn after(self, earlier: Option<NavigationFault>) -> Self {
        Self { end: self.end, fault: earlier.or(self.fault) }
    }
}

/// The system's error as it travels: its kind and its own number.
pub fn io_fault(error: &io::Error) -> IoFault {
    // The kernel's number says nothing of it; the drive was asked.
    #[cfg(any(target_os = "linux", all(test, unix)))]
    if let Some(refused) = crate::linux_sectors::copy_protected(error) {
        return IoFault { kind: IoFaultKind::CopyProtected, code: refused.raw_os_error() };
    }
    let code = error.raw_os_error();
    let kind = code.and_then(drive_kind).unwrap_or_else(|| match error.kind() {
        io::ErrorKind::NotFound => IoFaultKind::NotFound,
        io::ErrorKind::PermissionDenied => IoFaultKind::PermissionDenied,
        io::ErrorKind::ResourceBusy => IoFaultKind::Busy,
        io::ErrorKind::InvalidData => IoFaultKind::InvalidData,
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidFilename => IoFaultKind::InvalidInput,
        io::ErrorKind::UnexpectedEof => IoFaultKind::EndOfFile,
        io::ErrorKind::FileTooLarge => IoFaultKind::TooLarge,
        io::ErrorKind::Unsupported => IoFaultKind::Unsupported,
        io::ErrorKind::TimedOut => IoFaultKind::TimedOut,
        io::ErrorKind::Interrupted => IoFaultKind::Interrupted,
        io::ErrorKind::OutOfMemory => IoFaultKind::OutOfMemory,
        // The standard library's list is open; the code says more.
        _ => IoFaultKind::Other,
    });
    IoFault { kind, code }
}

/// What a drive's own errors mean, which the standard library gives no kind.
#[cfg(unix)]
fn drive_kind(code: i32) -> Option<IoFaultKind> {
    match code {
        libc::EIO => Some(IoFaultKind::DeviceError),
        libc::ENXIO | libc::ENODEV => Some(IoFaultKind::DeviceGone),
        #[cfg(target_os = "linux")]
        libc::ENOMEDIUM => Some(IoFaultKind::NoMedia),
        // A test's stand for a Windows drive: no errno is negative.
        #[cfg(test)]
        ..0 => windows_kind(code),
        _ => None,
    }
}

#[cfg(windows)]
use windows_kind as drive_kind;

#[cfg(not(any(unix, windows)))]
fn drive_kind(_: i32) -> Option<IoFaultKind> {
    None
}

/// The errors a drive and its file system answer with: Win32's
/// (`winerror.h`), and the copy protection ones Windows has no Win32 error
/// for, which come as the `HRESULT` or the `NTSTATUS` itself.
#[cfg(any(windows, test))]
pub(crate) fn windows_kind(code: i32) -> Option<IoFaultKind> {
    match code {
        // ERROR_NOT_READY
        21 => Some(IoFaultKind::DeviceNotReady),
        // ERROR_CRC, ERROR_SEEK, ERROR_SECTOR_NOT_FOUND, ERROR_READ_FAULT,
        // ERROR_GEN_FAILURE, ERROR_IO_DEVICE
        23 | 25 | 27 | 30 | 31 | 1117 => Some(IoFaultKind::DeviceError),
        // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION
        32 | 33 => Some(IoFaultKind::Busy),
        // ERROR_DEV_NOT_EXIST, ERROR_NO_SUCH_DEVICE,
        // ERROR_DEVICE_NOT_CONNECTED
        55 | 433 | 1167 => Some(IoFaultKind::DeviceGone),
        // ERROR_UNRECOGNIZED_VOLUME, ERROR_FILE_CORRUPT, ERROR_DISK_CORRUPT
        1005 | 1392 | 1393 => Some(IoFaultKind::InvalidData),
        // ERROR_WRONG_DISK, ERROR_FILE_INVALID, ERROR_MEDIA_CHANGED
        34 | 1006 | 1110 => Some(IoFaultKind::MediaChanged),
        // ERROR_NO_MEDIA_IN_DRIVE
        1112 => Some(IoFaultKind::NoMedia),
        _ => match code.cast_unsigned() {
            // STG_E_STATUS_COPY_PROTECTION_FAILURE,
            // STG_E_CSS_AUTHENTICATION_FAILURE, STG_E_CSS_KEY_NOT_PRESENT,
            // STG_E_CSS_KEY_NOT_ESTABLISHED, STG_E_CSS_SCRAMBLED_SECTOR,
            // STG_E_CSS_REGION_MISMATCH, STG_E_RESETS_EXHAUSTED
            0x8003_0305..=0x8003_030b => Some(IoFaultKind::CopyProtected),
            // STATUS_COPY_PROTECTION_FAILURE and, in the same order, the
            // STATUS_CSS_ ones to STATUS_CSS_RESETS_EXHAUSTED
            0xc000_0305..=0xc000_030b => Some(IoFaultKind::CopyProtected),
            _ => None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_system_error_keeps_its_number_beside_its_kind() {
        let of = |kind: io::ErrorKind| io_fault(&kind.into());
        assert_eq!(of(io::ErrorKind::PermissionDenied), IoFault { kind: IoFaultKind::PermissionDenied, code: None });
        assert_eq!(of(io::ErrorKind::BrokenPipe), IoFault { kind: IoFaultKind::Other, code: None });
        #[cfg(unix)]
        for (code, kind) in [
            (libc::EIO, IoFaultKind::DeviceError),
            (libc::ENXIO, IoFaultKind::DeviceGone),
            (libc::EACCES, IoFaultKind::PermissionDenied),
            (libc::EPIPE, IoFaultKind::Other),
        ] {
            assert_eq!(io_fault(&io::Error::from_raw_os_error(code)), IoFault { kind, code: Some(code) });
        }
        for (code, kind) in [
            (21, Some(IoFaultKind::DeviceNotReady)),
            (23, Some(IoFaultKind::DeviceError)),
            (32, Some(IoFaultKind::Busy)),
            (1110, Some(IoFaultKind::MediaChanged)),
            (1112, Some(IoFaultKind::NoMedia)),
            (1117, Some(IoFaultKind::DeviceError)),
            (1167, Some(IoFaultKind::DeviceGone)),
            (-2147286263, Some(IoFaultKind::CopyProtected)),
            (0xc000_0309_u32.cast_signed(), Some(IoFaultKind::CopyProtected)),
            (0x8003_0304_u32.cast_signed(), None),
            (0xc000_030c_u32.cast_signed(), None),
            (5, None),
        ] {
            assert_eq!(windows_kind(code), kind, "{code}");
        }
    }

    #[test]
    fn what_failed_first_is_told_and_the_later_end_stands() {
        let read = Unread::new(PassEnd::PassDiscUnreadable, NavigationFaultKind::FileNotRead).at("VIDEO_TS/VIDEO_TS.IFO");
        let gone = || Unread::new(PassEnd::PassDiscRemoved, NavigationFaultKind::DriveGone);
        assert_eq!(gone().after(read.fault.clone()), Unread { end: PassEnd::PassDiscRemoved, fault: read.fault });
        assert_eq!(gone().after(None), gone());
    }
}
