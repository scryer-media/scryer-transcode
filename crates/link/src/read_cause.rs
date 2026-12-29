//! Why a disc read did not end done, typed: what made a reader's end
//! ([`crate::messages::ReaderAttempt::cause`]), a title's outcome
//! ([`crate::titles::TitleResult::cause`]) or the end of a pass that tried
//! no reader, a disc's navigation read among them
//! ([`crate::messages::PassReport::read_cause`]).
//!
//! A [`ReadCause`] is a stable code and its facts, each in a field of its
//! own. It names a file by its index in the pass's `disc_read.files` and a
//! title by its index in the pass's `title_read.titles`, never by a path or
//! a name, and holds no text: the report's `detail` is the line for people,
//! and its [`crate::navigation_fault`] what failed in a look at the disc.
//!
//! The field is optional and additive. An older core passes it by; an older
//! worker sends none, and so does any worker whose end code already says all
//! it knows (a cancel, a reader that stalls, a fault of its own).

use serde::de::Deserializer;
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};

use scryer_transcode_command::{MAX_DISC_FILES, MAX_READ_TITLES};

use crate::error::{ErrorKind, LinkError};
use crate::messages::PassEnd;

/// What kind of cause. Each variant names the facts sent with it. "The
/// file" is a listed file of a disc read, or, in a title's cause, the
/// title's MKV. A released code is never renamed or reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReadCauseKind {
    /// The drive's check before any reader started failed: the disc is gone,
    /// changed or unreadable, or the drive did not answer in time, as the
    /// pass's end says.
    DriveCheckFailed,
    /// The drive's navigation read, which no reader takes part in, failed:
    /// the disc is gone, changed or unreadable, or the drive did not answer
    /// in time, as the pass's end says.
    NavigationFailed,
    /// The files the disc's menu is drawn from were not fetched, for what
    /// the report's `menu_clips` says; `exit_status` when the program that
    /// fetches them ended without a word, `expected_bytes` needed and
    /// `actual_bytes` free when the scratch has no room for them.
    MenuClipsFailed,
    /// The scratch folder is short of room: `expected_bytes` needed,
    /// `actual_bytes` free (absent when that cannot be read).
    ScratchRoom,
    /// The scratch folder is short of room to read the disc again beside the
    /// files kept of an earlier read, which stay: `expected_bytes` needed,
    /// `actual_bytes` free (absent when that cannot be read).
    RereadRoom,
    /// The reader's scratch folder could not be cleared or made.
    ScratchFolder,
    /// The reader cannot be used for this disc and was not started; the
    /// attempt's end says what it lacks.
    ReaderNotStarted,
    /// The reader wrote a line past the line bound.
    ReaderOutputOverlong,
    /// The reader's output is out of its form.
    ReaderOutputGarbled,
    /// The reader gave the message `message` (MakeMKV's own number for it).
    ReaderMessage,
    /// The reader said it failed; `error` is its library's code, when it
    /// gave one.
    ReaderError,
    /// The reader exited with `exit_status`.
    ReaderExited,
    /// A signal ended the reader.
    ReaderKilled,
    /// The reader exited well without saying how it ended.
    ReaderNoEnd,
    /// The reader exited well, and its folder is empty, past the bounds or
    /// cannot be listed.
    ReaderNoTree,
    /// The disc image the reader left cannot be read as the disc: no file
    /// system it can be told by, a file of another length than the disc
    /// lists, or bytes that are not there.
    ImageUnreadable,
    /// The files of the disc image the reader left could not be written to
    /// the worker's scratch.
    ImageNotUnpacked,
    /// libdvdcss could not open the disc, or its drive refused it; `error` is
    /// the system's, when it gave one. This cause and the six after it are of
    /// the reader `dvd_css` alone, which then gives way to the next one.
    DvdNotOpened,
    /// A key of the disc's video was not to be had.
    DvdKeyNotFound,
    /// Sectors were still scrambled with the key taken for them.
    DvdStillScrambled,
    /// Sectors made no sense with the key taken for them.
    DvdKeyWrong,
    /// The disc's file system does not say where all its video lies.
    DvdNotPlaced,
    /// The drive did not read a sector; `error` is the system's, when it gave
    /// one.
    DvdSectorNotRead,
    /// Everything was read, and sectors the disc's titles play failed their
    /// check. Nothing of the read was sent.
    DvdChecksFailed,
    /// The title scan ran past its time bound.
    ScanTimedOut,
    /// The title scan has too many lines.
    ScanTooLong,
    /// The title scan has too many titles or clips, or no title count.
    ScanTooMany,
    /// The reader ended well without naming the file in its result: `file`,
    /// `expected_bytes`, `count`, `of`.
    FileNotReported,
    /// The reader called the file incomplete: `file`, `expected_bytes`,
    /// `count`, `of`.
    FileIncomplete,
    /// The file is not in the reader's folder: `file`, `expected_bytes`,
    /// `count`, `of`.
    FileMissing,
    /// Several files in the reader's folder have the file's name in other
    /// letter cases: `file`, `expected_bytes`, `count`, `of`.
    FileAmbiguous,
    /// The one file with the file's name is also another listed file's:
    /// `file`, `expected_bytes`, `count`, `of`.
    FileShared,
    /// The file is not of its length: `file`, `expected_bytes`,
    /// `actual_bytes`, `count`, `of`.
    FileLength,
    /// The file cannot be opened as a regular file: `file`,
    /// `expected_bytes`, `count`, `of`.
    FileUnopened,
    /// The reader's folder holds too many entries to look for the file in:
    /// `file`, `expected_bytes`, `count`, `of`.
    FolderTooMany,
    /// A folder on the way to the file cannot be listed: `file`,
    /// `expected_bytes`, `count`, `of`.
    FolderUnlistable,
    /// The file's upload did not complete: `file` in a disc read, and
    /// `upload`. In a navigation pass, the navigation's upload.
    UploadFailed,
    /// The file was sent and could not be removed from scratch: `file`.
    FileKept,
    /// Another pass still used what was kept of this read
    /// ([`crate::chunks`]) when this one had waited as long as it may.
    KeptInUse,
    /// Everything was sent, `count` files with damage; the report's
    /// `unreadable` lists them.
    Damaged,
    /// Everything was sent and no damage is known, but the reader cannot say
    /// that `count` files or titles were read whole, as MakeMKV cannot of
    /// anything it copies; the report's `unreadable` lists them without a
    /// byte count. The end is [`PassEnd::PassDiscUnreadable`] all the same,
    /// which older cores take a read sent whole by: tell the two apart by
    /// this cause.
    Unvouched,
    /// Two reads of the disc gave other bytes for the same file: the first
    /// such `file`, `count` of `of`. Neither read is to be trusted for it;
    /// the report's `accepted` marks each.
    ReadsDisagree,
    /// Parts of clips were not read ([`crate::clip_ranges`]): `count` of `of`
    /// files of the pass's `range_read`, the first of them `file`; the
    /// report's `ranges` says why of each.
    RangesNotRead,
    /// The disc is no longer the one the job reads, as the attempt's end
    /// says; the reader had ended `before`.
    DiscNotHeld,
    /// Requested titles were not sent: `count` of `of`, the first `title`,
    /// whose own result says why.
    TitleNotSent,
    /// The title maps to no single title of MakeMKV's; the title's
    /// `unmapped` says why.
    TitleNotMapped,
    /// MakeMKV estimates the title at `actual_bytes`, past the
    /// `expected_bytes` asked for at most; it was not read.
    TitleEstimateTooLarge,
    /// The title's MKV is `actual_bytes`, past the `expected_bytes` asked
    /// for at most.
    TitleTooLarge,
    /// The title scan names no file for the title.
    TitleUnnamed,
    /// The reader exited well without writing the title's file.
    TitleNoFile,
    /// A cause a newer worker reports that this build does not know.
    Unknown,
}

impl ReadCauseKind {
    /// Every kind this build knows, `Unknown` last.
    pub const ALL: &[ReadCauseKind] = &[
        Self::DriveCheckFailed,
        Self::NavigationFailed,
        Self::MenuClipsFailed,
        Self::ScratchRoom,
        Self::RereadRoom,
        Self::ScratchFolder,
        Self::ReaderNotStarted,
        Self::ReaderOutputOverlong,
        Self::ReaderOutputGarbled,
        Self::ReaderMessage,
        Self::ReaderError,
        Self::ReaderExited,
        Self::ReaderKilled,
        Self::ReaderNoEnd,
        Self::ReaderNoTree,
        Self::ImageUnreadable,
        Self::ImageNotUnpacked,
        Self::DvdNotOpened,
        Self::DvdKeyNotFound,
        Self::DvdStillScrambled,
        Self::DvdKeyWrong,
        Self::DvdNotPlaced,
        Self::DvdSectorNotRead,
        Self::DvdChecksFailed,
        Self::ScanTimedOut,
        Self::ScanTooLong,
        Self::ScanTooMany,
        Self::FileNotReported,
        Self::FileIncomplete,
        Self::FileMissing,
        Self::FileAmbiguous,
        Self::FileShared,
        Self::FileLength,
        Self::FileUnopened,
        Self::FolderTooMany,
        Self::FolderUnlistable,
        Self::UploadFailed,
        Self::FileKept,
        Self::KeptInUse,
        Self::Damaged,
        Self::Unvouched,
        Self::ReadsDisagree,
        Self::RangesNotRead,
        Self::DiscNotHeld,
        Self::TitleNotSent,
        Self::TitleNotMapped,
        Self::TitleEstimateTooLarge,
        Self::TitleTooLarge,
        Self::TitleUnnamed,
        Self::TitleNoFile,
        Self::Unknown,
    ];

    /// The stable code, as it travels on the wire.
    pub fn code(self) -> &'static str {
        match self {
            Self::DriveCheckFailed => "READ_DRIVE_CHECK_FAILED",
            Self::NavigationFailed => "READ_NAVIGATION_FAILED",
            Self::MenuClipsFailed => "READ_MENU_CLIPS_FAILED",
            Self::RereadRoom => "READ_REREAD_ROOM",
            Self::ScratchRoom => "READ_SCRATCH_ROOM",
            Self::ScratchFolder => "READ_SCRATCH_FOLDER",
            Self::ReaderNotStarted => "READ_READER_NOT_STARTED",
            Self::ReaderOutputOverlong => "READ_READER_OUTPUT_OVERLONG",
            Self::ReaderOutputGarbled => "READ_READER_OUTPUT_GARBLED",
            Self::ReaderMessage => "READ_READER_MESSAGE",
            Self::ReaderError => "READ_READER_ERROR",
            Self::ReaderExited => "READ_READER_EXITED",
            Self::ReaderKilled => "READ_READER_KILLED",
            Self::ReaderNoEnd => "READ_READER_NO_END",
            Self::ReaderNoTree => "READ_READER_NO_TREE",
            Self::ImageUnreadable => "READ_IMAGE_UNREADABLE",
            Self::ImageNotUnpacked => "READ_IMAGE_NOT_UNPACKED",
            Self::DvdNotOpened => "READ_DVD_NOT_OPENED",
            Self::DvdKeyNotFound => "READ_DVD_KEY_NOT_FOUND",
            Self::DvdStillScrambled => "READ_DVD_STILL_SCRAMBLED",
            Self::DvdKeyWrong => "READ_DVD_KEY_WRONG",
            Self::DvdNotPlaced => "READ_DVD_NOT_PLACED",
            Self::DvdSectorNotRead => "READ_DVD_SECTOR_NOT_READ",
            Self::DvdChecksFailed => "READ_DVD_CHECKS_FAILED",
            Self::ScanTimedOut => "READ_SCAN_TIMED_OUT",
            Self::ScanTooLong => "READ_SCAN_TOO_LONG",
            Self::ScanTooMany => "READ_SCAN_TOO_MANY",
            Self::FileNotReported => "READ_FILE_NOT_REPORTED",
            Self::FileIncomplete => "READ_FILE_INCOMPLETE",
            Self::FileMissing => "READ_FILE_MISSING",
            Self::FileAmbiguous => "READ_FILE_AMBIGUOUS",
            Self::FileShared => "READ_FILE_SHARED",
            Self::FileLength => "READ_FILE_LENGTH",
            Self::FileUnopened => "READ_FILE_UNOPENED",
            Self::FolderTooMany => "READ_FOLDER_TOO_MANY",
            Self::FolderUnlistable => "READ_FOLDER_UNLISTABLE",
            Self::UploadFailed => "READ_UPLOAD_FAILED",
            Self::FileKept => "READ_FILE_KEPT",
            Self::KeptInUse => "READ_KEPT_IN_USE",
            Self::Damaged => "READ_DAMAGED",
            Self::Unvouched => "READ_UNVOUCHED",
            Self::ReadsDisagree => "READ_READS_DISAGREE",
            Self::RangesNotRead => "READ_RANGES_NOT_READ",
            Self::DiscNotHeld => "READ_DISC_NOT_HELD",
            Self::TitleNotSent => "READ_TITLE_NOT_SENT",
            Self::TitleNotMapped => "READ_TITLE_NOT_MAPPED",
            Self::TitleEstimateTooLarge => "READ_TITLE_ESTIMATE_TOO_LARGE",
            Self::TitleTooLarge => "READ_TITLE_TOO_LARGE",
            Self::TitleUnnamed => "READ_TITLE_UNNAMED",
            Self::TitleNoFile => "READ_TITLE_NO_FILE",
            Self::Unknown => "UNKNOWN",
        }
    }

    /// The kind a wire code names; [`Self::Unknown`] for one this build does
    /// not know.
    pub fn from_code(code: &str) -> Self {
        Self::ALL.iter().copied().find(|k| k.code() == code).unwrap_or(Self::Unknown)
    }
}

impl Serialize for ReadCauseKind {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.code())
    }
}

impl<'de> Deserialize<'de> for ReadCauseKind {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d).map(|code| Self::from_code(&code))
    }
}

/// The request of an upload that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UploadStage {
    #[serde(rename = "UPLOAD_BLOCK")]
    Block,
    /// Every block was accepted.
    #[serde(rename = "UPLOAD_FINISH")]
    Finish,
    /// Asking which chunks of a file the core holds ([`crate::chunks`]).
    #[serde(rename = "UPLOAD_ASK")]
    Ask,
    /// A stage this build does not know.
    #[serde(rename = "UNKNOWN", other)]
    Unknown,
}

/// How an upload's request failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UploadFaultKind {
    /// The core refused it for good: `status`, `reason`.
    #[serde(rename = "UPLOAD_REFUSED")]
    Refused,
    /// The core still could not take it when the worker stopped trying:
    /// `status`, `reason`.
    #[serde(rename = "UPLOAD_BUSY")]
    Busy,
    /// The core did not answer in time.
    #[serde(rename = "UPLOAD_TIMED_OUT")]
    TimedOut,
    /// The connection failed: `reason` is the link's own code.
    #[serde(rename = "UPLOAD_CONNECTION_FAILED")]
    ConnectionFailed,
    /// The worker could not read what it was sending.
    #[serde(rename = "UPLOAD_SOURCE_UNREADABLE")]
    SourceUnreadable,
    /// What the worker kept to send is no longer what it read from the disc.
    #[serde(rename = "UPLOAD_SOURCE_DAMAGED")]
    SourceDamaged,
    /// The worker stopped sending.
    #[serde(rename = "UPLOAD_STOPPED")]
    Stopped,
    /// A fault of the worker's own.
    #[serde(rename = "UPLOAD_WORKER_FAILED")]
    WorkerFailed,
    /// A fault this build does not know.
    #[serde(rename = "UNKNOWN", other)]
    Unknown,
}

/// Where and how an upload failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadFault {
    pub stage: UploadStage,
    pub kind: UploadFaultKind,
    /// The HTTP status the core answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// The link's code; absent when there was none or it is not known.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "link_code")]
    pub reason: Option<ErrorKind>,
}

/// An [`ErrorKind`] as its code; one this build does not know reads as none.
mod link_code {
    use super::*;

    pub fn serialize<S: Serializer>(kind: &Option<ErrorKind>, s: S) -> Result<S::Ok, S::Error> {
        kind.map(ErrorKind::code).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<ErrorKind>, D::Error> {
        Ok(Option::<String>::deserialize(d)?.and_then(|code| ErrorKind::from_code(&code)))
    }
}

/// A cause and its facts; [`ReadCauseKind`] says which facts go with which
/// kind. A fact is absent when it does not apply or is not known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadCause {
    pub kind: ReadCauseKind,
    /// A listed file's index in the pass's `disc_read.files`, or a file's in
    /// what its `range_read` merges to: the first one affected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<u32>,
    /// A request's index in the pass's `title_read.titles`: the first one
    /// affected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<u32>,
    /// How many files or titles are affected, of the `of` looked at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub of: Option<u32>,
    /// The length listed, the room needed or the most asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_bytes: Option<u64>,
    /// The length, room or size found instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_bytes: Option<u64>,
    /// The reader's own number for the message it gave.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<u32>,
    /// The error code of the reader's library.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_status: Option<i32>,
    /// How the reader had ended before the disc was found not to be held.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<PassEnd>,
    /// Where and how the upload failed. With another kind than
    /// `READ_UPLOAD_FAILED`: how an upload had failed before the reader ended
    /// for the cause named here, and was not made good.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload: Option<UploadFault>,
}

impl ReadCause {
    /// `kind` with no facts.
    pub const fn new(kind: ReadCauseKind) -> Self {
        Self {
            kind,
            file: None,
            title: None,
            count: None,
            of: None,
            expected_bytes: None,
            actual_bytes: None,
            message: None,
            error: None,
            exit_status: None,
            before: None,
            upload: None,
        }
    }

    /// Indices and counts are within what a pass can list.
    pub fn validate(&self) -> Result<(), LinkError> {
        let past = |n: Option<u32>, max: usize| n.is_some_and(|n| n as usize > max);
        if self.file.is_some_and(|n| n as usize >= MAX_DISC_FILES)
            || self.title.is_some_and(|n| n as usize >= MAX_READ_TITLES)
            || past(self.count, MAX_DISC_FILES)
            || past(self.of, MAX_DISC_FILES)
            || matches!((self.count, self.of), (Some(count), Some(of)) if count > of)
        {
            return Err(LinkError::new(ErrorKind::ReportInvalid, "invalid read cause"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_distinct_and_read_back() {
        let codes: std::collections::HashSet<&str> = ReadCauseKind::ALL.iter().map(|k| k.code()).collect();
        assert_eq!(codes.len(), ReadCauseKind::ALL.len());
        for &kind in ReadCauseKind::ALL {
            let code = kind.code();
            assert_eq!(ReadCauseKind::from_code(code), kind);
            assert_eq!(serde_json::to_value(kind).unwrap(), code);
            assert_eq!(serde_json::from_value::<ReadCauseKind>(code.into()).unwrap(), kind);
            assert!(code.bytes().all(|b| b.is_ascii_uppercase() || b == b'_'));
            assert!(kind == ReadCauseKind::Unknown || code.starts_with("READ_"), "{code}");
        }
        assert_eq!(ReadCauseKind::ALL.last(), Some(&ReadCauseKind::Unknown));
    }

    #[test]
    fn a_cause_travels_with_only_the_facts_it_has() {
        let short = ReadCause {
            file: Some(1),
            count: Some(1),
            of: Some(2),
            expected_bytes: Some(13),
            actual_bytes: Some(12),
            ..ReadCause::new(ReadCauseKind::FileLength)
        };
        let json = serde_json::to_value(short).unwrap();
        assert_eq!(json, serde_json::json!({"kind": "READ_FILE_LENGTH", "file": 1, "count": 1, "of": 2, "expected_bytes": 13, "actual_bytes": 12}));
        assert_eq!(serde_json::from_value::<ReadCause>(json).unwrap(), short);
        let all = ReadCause {
            kind: ReadCauseKind::ReaderExited,
            file: Some(0),
            title: Some(0),
            count: Some(1),
            of: Some(1),
            expected_bytes: Some(u64::MAX),
            actual_bytes: Some(u64::MAX),
            message: Some(u32::MAX),
            error: Some(7000),
            exit_status: Some(-1),
            before: Some(PassEnd::PassReaderFailed),
            upload: Some(UploadFault {
                stage: UploadStage::Finish,
                kind: UploadFaultKind::Refused,
                status: Some(409),
                reason: Some(ErrorKind::UploadMismatch),
            }),
        };
        assert_eq!(serde_json::from_slice::<ReadCause>(&serde_json::to_vec(&all).unwrap()).unwrap(), all);
        assert_eq!(serde_json::to_value(ReadCause::new(ReadCauseKind::ReaderKilled)).unwrap(), serde_json::json!({"kind": "READ_READER_KILLED"}));
    }

    #[test]
    fn a_newer_workers_cause_keeps_the_facts_this_build_knows() {
        let newer = r#"{"kind":"READ_NEW_CONDITION","file":3,"new_fact":{"a":1},"before":"PASS_NEW_END"}"#;
        let read: ReadCause = serde_json::from_str(newer).unwrap();
        assert_eq!(read, ReadCause { file: Some(3), before: Some(PassEnd::Unknown), ..ReadCause::new(ReadCauseKind::Unknown) });
    }

    #[test]
    fn an_upload_fault_travels_as_codes_and_reads_what_it_does_not_know() {
        use UploadFaultKind as Kind;
        let fault = |kind| UploadFault { stage: UploadStage::Block, kind, status: None, reason: None };
        for (kind, code) in [
            (Kind::Refused, "UPLOAD_REFUSED"),
            (Kind::Busy, "UPLOAD_BUSY"),
            (Kind::TimedOut, "UPLOAD_TIMED_OUT"),
            (Kind::ConnectionFailed, "UPLOAD_CONNECTION_FAILED"),
            (Kind::SourceUnreadable, "UPLOAD_SOURCE_UNREADABLE"),
            (Kind::SourceDamaged, "UPLOAD_SOURCE_DAMAGED"),
            (Kind::Stopped, "UPLOAD_STOPPED"),
            (Kind::WorkerFailed, "UPLOAD_WORKER_FAILED"),
        ] {
            let json = serde_json::json!({"stage": "UPLOAD_BLOCK", "kind": code});
            assert_eq!(serde_json::to_value(fault(kind)).unwrap(), json);
            assert_eq!(serde_json::from_value::<UploadFault>(json).unwrap(), fault(kind));
        }
        let busy = UploadFault { stage: UploadStage::Finish, kind: Kind::Busy, status: Some(503), reason: Some(ErrorKind::Busy) };
        let json = serde_json::json!({"stage": "UPLOAD_FINISH", "kind": "UPLOAD_BUSY", "status": 503, "reason": "LINK_BUSY"});
        assert_eq!(serde_json::to_value(busy).unwrap(), json);
        assert_eq!(serde_json::from_value::<UploadFault>(json).unwrap(), busy);
        assert_eq!(serde_json::to_value(UploadStage::Ask).unwrap(), "UPLOAD_ASK");
        assert_eq!(serde_json::from_str::<UploadStage>(r#""UPLOAD_ASK""#).unwrap(), UploadStage::Ask);
        let newer = r#"{"stage":"UPLOAD_NEW","kind":"UPLOAD_NEW","status":418,"reason":"LINK_NEW"}"#;
        let read: UploadFault = serde_json::from_str(newer).unwrap();
        assert_eq!(read, UploadFault { stage: UploadStage::Unknown, kind: Kind::Unknown, status: Some(418), reason: None });
    }

    #[test]
    fn indices_and_counts_are_bounded() {
        let cause = ReadCause::new(ReadCauseKind::FileMissing);
        let (files, titles) = (MAX_DISC_FILES as u32, MAX_READ_TITLES as u32);
        assert!(ReadCause { file: Some(files - 1), title: Some(titles - 1), count: Some(files), of: Some(files), ..cause }.validate().is_ok());
        for bad in [
            ReadCause { file: Some(files), ..cause },
            ReadCause { title: Some(titles), ..cause },
            ReadCause { count: Some(files + 1), ..cause },
            ReadCause { of: Some(files + 1), ..cause },
            ReadCause { count: Some(2), of: Some(1), ..cause },
        ] {
            assert_eq!(bad.validate().unwrap_err().kind(), ErrorKind::ReportInvalid);
        }
    }
}
