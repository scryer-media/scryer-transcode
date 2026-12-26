//! What failed in a look at a disc's navigation, typed: the navigation
//! read itself, the drive's checks before a disc read, a title pass or a
//! fetch of menu clips, which read the navigation too, that fetch itself, and
//! the drawing of the menu, where it failed for one of the disc's files
//! ([`crate::messages::PassReport::navigation_fault`]).
//!
//! A [`NavigationFault`] is a stable code, which names the operation that
//! failed, and its facts, each in a field of its own. Beside it the
//! report's [`crate::read_cause::ReadCause`] says which step of the pass it
//! was in, and the pass's end is what is decided by. It also says why one
//! of two copies of a file was not read, in a navigation that was
//! ([`crate::navigation::NavEntry::unread`]).
//!
//! The field is optional and additive. An older core passes it by; an older
//! worker sends none, and so does any worker whose end code already says all
//! it knows (a cancel, a stall).

use serde::de::Deserializer;
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};

use scryer_transcode_command::MAX_DISC_PATH;

use crate::checkin::DriveState;
use crate::error::{ErrorKind, LinkError};
use crate::text;

/// An enum that travels as one stable code a variant. A released code is
/// never renamed or reused; one this build does not know reads as `Unknown`.
macro_rules! coded {
    ($(#[$meta:meta])* $name:ident { $($(#[$doc:meta])* $variant:ident = $code:literal,)+ }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name {
            $($(#[$doc])* $variant,)+
            /// One a newer worker reports that this build does not know.
            Unknown,
        }

        impl $name {
            /// Every one this build knows, `Unknown` last.
            pub const ALL: &[Self] = &[$(Self::$variant,)+ Self::Unknown];

            /// The stable code, as it travels on the wire.
            pub fn code(self) -> &'static str {
                match self {
                    $(Self::$variant => $code,)+
                    Self::Unknown => "UNKNOWN",
                }
            }

            /// The one a wire code names; [`Self::Unknown`] for one this
            /// build does not know.
            pub fn from_code(code: &str) -> Self {
                Self::ALL.iter().copied().find(|k| k.code() == code).unwrap_or(Self::Unknown)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(self.code())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                String::deserialize(d).map(|code| Self::from_code(&code))
            }
        }
    };
}

coded! {
    /// What failed. Each variant names the facts sent with it.
    NavigationFaultKind {
        /// The worker no longer has the drive.
        DriveGone = "NAV_DRIVE_GONE",
        /// A reader an earlier worker process left running holds the drive.
        DriveHeld = "NAV_DRIVE_HELD",
        /// The drive holds no disc: `io` when the system's answer said so.
        NoDisc = "NAV_NO_DISC",
        /// The disc in the drive was inserted after the one the job names.
        OtherDisc = "NAV_OTHER_DISC",
        /// The drive is not ready to be read: `state`, `io` when the system
        /// said why.
        DriveNotReady = "NAV_DRIVE_NOT_READY",
        /// The drive is ready and the system has not mounted its disc.
        VolumeNotMounted = "NAV_VOLUME_NOT_MOUNTED",
        /// The drive's media facts could not be read: `io`.
        MediaNotRead = "NAV_MEDIA_NOT_READ",
        /// The drive's device could not be opened: `io`.
        DeviceNotOpened = "NAV_DEVICE_NOT_OPENED",
        /// The drive's device is not a block device.
        NotABlockDevice = "NAV_NOT_A_BLOCK_DEVICE",
        /// The disc's file system could not be read from the device: `io`.
        FileSystemNotRead = "NAV_FILE_SYSTEM_NOT_READ",
        /// A folder could not be opened to be listed: `file`, absent for the
        /// disc's root, and `io`; `state` when the drive's check found it.
        FolderNotListed = "NAV_FOLDER_NOT_LISTED",
        /// A folder's listing failed on the way: `file`, absent for the
        /// disc's root, and `io`.
        ListingCutShort = "NAV_LISTING_CUT_SHORT",
        /// A name in the folder `file` is not Unicode.
        NameNotUnicode = "NAV_NAME_NOT_UNICODE",
        /// The name rules refuse `file`
        /// ([`crate::navigation::valid_path`]), which is given as far as it
        /// can be shown.
        NameRefused = "NAV_NAME_REFUSED",
        /// `file` is a link.
        LinkRefused = "NAV_LINK_REFUSED",
        /// What `file` is could not be read: `io`.
        EntryNotRead = "NAV_ENTRY_NOT_READ",
        /// `file` is neither a folder nor a regular file.
        NotARegularFile = "NAV_NOT_A_REGULAR_FILE",
        /// The length of `file` could not be read: `io`.
        LengthNotRead = "NAV_LENGTH_NOT_READ",
        /// The disc has more folders to list than a listing may have.
        TooManyFolders = "NAV_TOO_MANY_FOLDERS",
        /// The disc has more files than a listing may have.
        TooManyFiles = "NAV_TOO_MANY_FILES",
        /// The disc lists no file of a Blu-ray's or a DVD's.
        NoFiles = "NAV_NO_FILES",
        /// Another file has the name of `file`, but for letter case.
        NameRepeated = "NAV_NAME_REPEATED",
        /// `file` is listed with `length` bytes, more than any file may
        /// have. It may be a stream, whose contents are not read.
        FileTooLong = "NAV_FILE_TOO_LONG",
        /// The navigation is larger than its frame may be, at `file` of
        /// `length` bytes; both absent when it is the listing itself.
        NavigationTooLarge = "NAV_NAVIGATION_TOO_LARGE",
        /// `file` is not one whose contents navigation reads.
        FileNotNavigation = "NAV_FILE_NOT_NAVIGATION",
        /// `file` could not be opened: `length`, `io`.
        FileNotOpened = "NAV_FILE_NOT_OPENED",
        /// `file`, of `length` bytes, could not be read somewhere in the
        /// piece from `offset`: `io`.
        FileNotRead = "NAV_FILE_NOT_READ",
        /// `file` ended before its `length` bytes, in the piece from
        /// `offset`.
        FileCutShort = "NAV_FILE_CUT_SHORT",
        /// `file` goes on past its `length` bytes.
        FileLongerThanListed = "NAV_FILE_LONGER_THAN_LISTED",
        /// `file` is not in its format, as far as the disc's Java menu needs
        /// it.
        FileMalformed = "NAV_FILE_MALFORMED",
        /// The listing could not be encoded.
        ListingNotEncoded = "NAV_LISTING_NOT_ENCODED",
        /// The disc's fingerprint is not the one the job names.
        FingerprintDiffers = "NAV_FINGERPRINT_DIFFERS",
        /// The stream files are not the ones the pass lists.
        StreamsDiffer = "NAV_STREAMS_DIFFER",
        /// The navigation that was read does not decode.
        FrameNotDecoded = "NAV_FRAME_NOT_DECODED",
        /// `file`, of `length` bytes, is past what a fetch of a disc's menu
        /// clips may bring ([`crate::menu_clips::MAX_MENU_FILE_BYTES`]), alone
        /// or with those before it
        /// ([`crate::menu_clips::MAX_MENU_FILES_BYTES`]).
        MenuFileTooLarge = "NAV_MENU_FILE_TOO_LARGE",
    }
}

coded! {
    /// How an operation of the system failed. The number it gave, where it
    /// gave one, is [`IoFault::code`].
    IoFaultKind {
        NotFound = "IO_NOT_FOUND",
        PermissionDenied = "IO_PERMISSION_DENIED",
        /// Another program has it open or locked.
        Busy = "IO_BUSY",
        /// The device could not do it: a sector that does not read, a
        /// failed transfer.
        DeviceError = "IO_DEVICE_ERROR",
        /// The drive would not hand out what the disc's copy protection
        /// covers.
        CopyProtected = "IO_COPY_PROTECTED",
        /// The device is not ready.
        DeviceNotReady = "IO_DEVICE_NOT_READY",
        DeviceGone = "IO_DEVICE_GONE",
        NoMedia = "IO_NO_MEDIA",
        /// The disc was changed since it was last looked at.
        MediaChanged = "IO_MEDIA_CHANGED",
        /// What was read is not in its form.
        InvalidData = "IO_INVALID_DATA",
        InvalidInput = "IO_INVALID_INPUT",
        /// It ended too early.
        EndOfFile = "IO_END_OF_FILE",
        TooLarge = "IO_TOO_LARGE",
        Unsupported = "IO_UNSUPPORTED",
        TimedOut = "IO_TIMED_OUT",
        Interrupted = "IO_INTERRUPTED",
        OutOfMemory = "IO_OUT_OF_MEMORY",
        /// None of these; the code says more.
        Other = "IO_OTHER",
    }
}

/// An operation of the system that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IoFault {
    pub kind: IoFaultKind,
    /// The system's own number: `errno` on Linux and macOS, the Win32 error
    /// on Windows, or the `HRESULT` or `NTSTATUS` it gave instead, which are
    /// negative here. Absent when the worker found the fault itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<i32>,
}

/// A fault and its facts; [`NavigationFaultKind`] says which facts go with
/// which kind. A fact is absent when it does not apply or is not known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavigationFault {
    pub kind: NavigationFaultKind,
    /// The file or folder, by its path from the disc's root, at most
    /// [`MAX_DISC_PATH`] bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// The file's length as listed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length: Option<u64>,
    /// Where in the file the piece starts that was being read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub io: Option<IoFault>,
    /// What the drive reported instead of ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<DriveState>,
}

impl NavigationFault {
    /// `kind` with no facts.
    pub const fn new(kind: NavigationFaultKind) -> Self {
        Self { kind, file: None, length: None, offset: None, io: None, state: None }
    }

    /// The fault, naming `path`: cleaned and cut to what may travel, as a
    /// refused name may be anything. The disc's root (an empty path) is not
    /// named.
    pub fn naming(mut self, path: &str) -> Self {
        // Cut first too, so no more than this is looked at.
        let mut file = path.to_owned();
        text::cut(&mut file, MAX_DISC_PATH);
        text::scrub(&mut file);
        text::cut(&mut file, MAX_DISC_PATH);
        self.file = Some(file).filter(|f| !f.is_empty());
        self
    }

    /// The file is named within its bound and can be shown.
    pub fn validate(&self) -> Result<(), LinkError> {
        if self.file.as_ref().is_some_and(|f| f.is_empty() || f.len() > MAX_DISC_PATH) {
            return Err(LinkError::new(ErrorKind::ReportInvalid, "invalid navigation fault"));
        }
        if !self.file.as_deref().is_none_or(text::is_clean) {
            return Err(LinkError::new(ErrorKind::TextUnprintable, "navigation fault file"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn navigation_fault_codes_are_distinct_and_read_back() {
        let kinds: HashSet<&str> = NavigationFaultKind::ALL.iter().map(|k| k.code()).collect();
        assert_eq!(kinds.len(), NavigationFaultKind::ALL.len());
        for &kind in NavigationFaultKind::ALL {
            assert_eq!(serde_json::to_value(kind).unwrap(), kind.code());
            assert_eq!(serde_json::from_value::<NavigationFaultKind>(kind.code().into()).unwrap(), kind);
            assert!(kind == NavigationFaultKind::Unknown || kind.code().starts_with("NAV_"), "{}", kind.code());
        }
        let kinds: HashSet<&str> = IoFaultKind::ALL.iter().map(|k| k.code()).collect();
        assert_eq!(kinds.len(), IoFaultKind::ALL.len());
        for &kind in IoFaultKind::ALL {
            assert_eq!(serde_json::to_value(kind).unwrap(), kind.code());
            assert_eq!(serde_json::from_value::<IoFaultKind>(kind.code().into()).unwrap(), kind);
            assert!(kind == IoFaultKind::Unknown || kind.code().starts_with("IO_"), "{}", kind.code());
        }
    }

    #[test]
    fn a_navigation_fault_travels_with_only_the_facts_it_has() {
        let fault = NavigationFault {
            length: Some(12288),
            offset: Some(0),
            io: Some(IoFault { kind: IoFaultKind::DeviceError, code: Some(1117) }),
            ..NavigationFault::new(NavigationFaultKind::FileNotRead)
        }
        .naming("VIDEO_TS/VTS_01_0.IFO");
        let json = serde_json::json!({
            "kind": "NAV_FILE_NOT_READ",
            "file": "VIDEO_TS/VTS_01_0.IFO",
            "length": 12288,
            "offset": 0,
            "io": {"kind": "IO_DEVICE_ERROR", "code": 1117},
        });
        assert_eq!(serde_json::to_value(&fault).unwrap(), json);
        assert_eq!(serde_json::from_value::<NavigationFault>(json).unwrap(), fault);
        assert!(fault.validate().is_ok());
        let bare = NavigationFault::new(NavigationFaultKind::DriveGone);
        assert_eq!(serde_json::to_value(bare).unwrap(), serde_json::json!({"kind": "NAV_DRIVE_GONE"}));
        let newer = r#"{"kind":"NAV_NEW","file":"A","new_fact":[1],"io":{"kind":"IO_NEW","code":-7},"state":"new_state"}"#;
        let read: NavigationFault = serde_json::from_str(newer).unwrap();
        let io = Some(IoFault { kind: IoFaultKind::Unknown, code: Some(-7) });
        assert_eq!(read, NavigationFault { io, state: Some(DriveState::Unknown), ..NavigationFault::new(NavigationFaultKind::Unknown) }.naming("A"));
    }

    #[test]
    fn a_name_from_the_disc_is_bounded_and_can_be_shown() {
        let fault = || NavigationFault::new(NavigationFaultKind::NameRefused);
        assert_eq!(fault().naming("").file, None);
        for name in ["VIDEO_TS/a\nb\u{202e}c".to_owned(), "\u{1b}".repeat(4000), "é".repeat(4000)] {
            let named = fault().naming(&name);
            assert!(named.file.as_ref().unwrap().len() <= MAX_DISC_PATH);
            assert!(named.validate().is_ok());
        }
        for (file, kind) in
            [(String::new(), ErrorKind::ReportInvalid), ("a".repeat(MAX_DISC_PATH + 1), ErrorKind::ReportInvalid), ("a\nb".into(), ErrorKind::TextUnprintable)]
        {
            assert_eq!(NavigationFault { file: Some(file), ..fault() }.validate().unwrap_err().kind(), kind);
        }
    }
}
