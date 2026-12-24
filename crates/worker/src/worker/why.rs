//! Why a disc read ended as it did, typed where it is found. Its text is
//! made here alone, for the log and the report's detail: people read it,
//! nothing decides by it. It names a file by its path in the disc's listing
//! and never by a disc's or a title's own name. What the core decides and
//! translates by is its [`ReadCause`], made here too.
use std::fmt;
use std::io;

use scryer_transcode_command::ReaderKind;
use scryer_transcode_link::log::Level;
use scryer_transcode_link::messages::{PassEnd, PassReport};
use scryer_transcode_link::read_cause::{ReadCause, ReadCauseKind};
use scryer_transcode_link::titles::{TitleOutcome, TitleUnmapped};
use scryer_transcode_optical::reader::titles::ScanRefused;
use scryer_transcode_optical::reader::{Cause, ImageFault};

use super::in_tree::Unresolved;
use crate::client::UploadError;

/// What is wrong with a file a reader ended well without.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fault {
    /// The reader's result does not name it.
    Unnamed,
    /// The reader calls it incomplete.
    Incomplete,
    /// It has no one name in the reader's tree.
    NotFound(Unresolved),
    /// It cannot be opened as a regular file.
    Unopened(io::ErrorKind),
    /// It is this long instead.
    Length(u64),
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unnamed => f.write_str("the reader did not report it"),
            Self::Incomplete => f.write_str("the reader reported it incomplete"),
            Self::NotFound(Unresolved::Missing) => f.write_str("it is not in the reader's folder"),
            Self::NotFound(Unresolved::Ambiguous) => f.write_str("several files have its name in other letter cases"),
            Self::NotFound(Unresolved::Shared) => f.write_str("the file with its name is also another listed file's"),
            Self::NotFound(Unresolved::TooMany) => f.write_str("the reader's folder holds too many entries"),
            Self::NotFound(Unresolved::Unlistable(kind)) => write!(f, "a folder on its way cannot be listed ({kind})"),
            Self::Unopened(kind) => write!(f, "it cannot be opened ({kind})"),
            Self::Length(found) => write!(f, "found {found} bytes"),
        }
    }
}

impl Fault {
    /// Its kind, and with [`Self::Length`] the length found.
    fn cause(self) -> ReadCause {
        let kind = match self {
            Self::Unnamed => ReadCauseKind::FileNotReported,
            Self::Incomplete => ReadCauseKind::FileIncomplete,
            Self::NotFound(Unresolved::Missing) => ReadCauseKind::FileMissing,
            Self::NotFound(Unresolved::Ambiguous) => ReadCauseKind::FileAmbiguous,
            Self::NotFound(Unresolved::Shared) => ReadCauseKind::FileShared,
            Self::NotFound(Unresolved::TooMany) => ReadCauseKind::FolderTooMany,
            Self::NotFound(Unresolved::Unlistable(_)) => ReadCauseKind::FolderUnlistable,
            Self::Unopened(_) => ReadCauseKind::FileUnopened,
            Self::Length(found) => return ReadCause { actual_bytes: Some(found), ..ReadCause::new(ReadCauseKind::FileLength) },
        };
        ReadCause::new(kind)
    }
}

/// The first listed file at fault, and how many are of how many looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AtFault {
    pub index: u32,
    pub path: String,
    pub length: u64,
    pub fault: Fault,
    pub count: usize,
    pub of: usize,
}

impl AtFault {
    /// From each looked-at file's fault, in listing order.
    pub fn first<'a>(files: impl IntoIterator<Item = (u32, &'a str, u64, Option<Fault>)>) -> Option<Self> {
        let (mut first, mut of) = (None::<Self>, 0);
        for (index, path, length, fault) in files {
            of += 1;
            match (&mut first, fault) {
                (Some(first), Some(_)) => first.count += 1,
                (None, Some(fault)) => first = Some(Self { index, path: path.to_owned(), length, fault, count: 1, of: 0 }),
                (_, None) => {}
            }
        }
        first.map(|first| Self { of, ..first })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Why {
    /// The reader itself ended so.
    Reader(Cause),
    /// The drive's check before any reader ended so.
    DriveCheck { end: PassEnd },
    /// The drive's navigation read ended so.
    Navigation { end: PassEnd },
    /// The navigation was read; its upload did not complete.
    NavigationUpload(UploadError),
    /// The menu clips were fetched; their upload did not complete.
    MenuClipsUpload(UploadError),
    /// The reader was not started: it cannot be used for this disc.
    NotStarted,
    /// The reader ended well, and listed files are not as they must be.
    Files(AtFault),
    /// The scratch folder is short of room; `free` when it could be asked.
    Room { need: u64, free: Option<u64> },
    /// It is short of room for the whole disc again beside the `kept` bytes
    /// of an earlier read, which stay.
    RereadRoom { need: u64, free: Option<u64>, kept: u64 },
    /// The run's folder for the reader could not be made empty.
    Folder(io::ErrorKind),
    /// Another pass used the kept read for as long as this one waited.
    KeptInUse,
    /// The upload of a listed file did not complete.
    Upload { index: u32, error: UploadError },
    /// A sent file could not be removed from the reader's folder.
    Kept { index: u32, path: String, kind: io::ErrorKind },
    /// Every file went up, `known` of them with this many unreadable bytes
    /// in all, `unknown` with damage the reader cannot rule out or place.
    Damage { known: usize, bytes: u64, unknown: usize },
    /// Every file went up and MakeMKV said no more of `count` of them: it
    /// never vouches for a file it copied. Not a fault of the disc's, which
    /// the pass's end alone cannot say.
    Unvouched { count: usize },
    /// Another read of the disc gave other bytes for `count` of `of` files,
    /// the first of them `index`.
    ReadsDisagree { index: u32, count: usize, of: usize },
    /// The disc is not the job's any more; the reader had ended `before`.
    Disc { before: PassEnd },
    /// The title's MKV is, or by MakeMKV's estimate would be, over the cap.
    TooLarge { bytes: u64, max: u64, estimate: bool },
    /// The request maps to no single title of MakeMKV's.
    Unmapped(TitleUnmapped),
    /// The title's MKV is not as the reader's end said.
    Mkv(Fault),
    /// The title's MKV was read; its upload did not complete.
    MkvUpload(UploadError),
}

impl fmt::Display for Why {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reader(cause) => cause.fmt(f),
            Self::DriveCheck { end } => write!(f, "the drive's check ended {}: no reader was started", end.code()),
            Self::Navigation { end } => write!(f, "the drive's navigation read ended {}", end.code()),
            Self::NavigationUpload(error) => write!(f, "the disc's navigation was read but could not be sent: {error}"),
            Self::MenuClipsUpload(error) => write!(f, "the disc's menu clips were fetched but could not be sent: {error}"),
            Self::NotStarted => f.write_str("it cannot be used for this disc and was not started"),
            Self::Files(a) => write!(f, "{} of {} listed files not as listed, first {} of {} bytes: {}", a.count, a.of, a.path, a.length, a.fault),
            Self::Room { need, free: Some(free) } => write!(f, "the scratch folder has {free} bytes free and the read needs {need}"),
            Self::Room { need, free: None } => write!(f, "the scratch folder's free space cannot be read and the read needs {need} bytes"),
            Self::RereadRoom { need, free, kept } => {
                let free = free.map_or("an unknown number of".to_owned(), |free| free.to_string());
                write!(f, "the scratch folder has {free} bytes free and reading the disc again needs {need} beside the {kept} kept of it")
            }
            Self::Folder(kind) => write!(f, "the reader's folder could not be cleared ({kind})"),
            Self::KeptInUse => f.write_str("another pass still uses what was kept of this read"),
            Self::Upload { index, error } => write!(f, "listed file {index} could not be sent: {error}"),
            Self::Kept { path, kind, .. } => write!(f, "{path} was sent but could not be removed from scratch ({kind})"),
            Self::Damage { known, bytes, unknown } => {
                write!(f, "every file was sent; {known} with {bytes} unreadable bytes, {unknown} that the reader cannot vouch for")
            }
            Self::Unvouched { count } => write!(f, "every file was sent; MakeMKV cannot vouch for {count} of them"),
            Self::ReadsDisagree { index, count, of } => {
                write!(f, "every file was sent; two reads of the disc gave other bytes for {count} of {of} files, first listed file {index}")
            }
            Self::Disc { before } => write!(f, "the disc is no longer the one this job reads; the reader had ended {}", before.code()),
            Self::TooLarge { bytes, max, estimate: true } => write!(f, "MakeMKV estimates {bytes} bytes and at most {max} were asked for"),
            Self::TooLarge { bytes, max, estimate: false } => write!(f, "its MKV is {bytes} bytes and at most {max} were asked for"),
            Self::Unmapped(why) => f.write_str(match why {
                TitleUnmapped::NotListed => "MakeMKV lists no title from its playlist",
                TitleUnmapped::ClipNotOffered => "MakeMKV offers no title of its clip alone",
                TitleUnmapped::ListedMoreThanOnce => "several of MakeMKV's titles match it",
                TitleUnmapped::ClipsDiffer => "MakeMKV's titles from its source play other clips",
                TitleUnmapped::ClipsUnknown => "a MakeMKV title from its source has no clip list this worker can read",
                TitleUnmapped::OutputUnnamed => "MakeMKV names no output file for it",
                TitleUnmapped::Unknown => "it maps to no title of MakeMKV's",
            }),
            Self::Mkv(fault) => write!(f, "its MKV is not as MakeMKV left it: {fault}"),
            Self::MkvUpload(error) => write!(f, "its MKV could not be sent: {error}"),
        }
    }
}

impl Why {
    /// The cause as it travels: its kind and facts, no path and no text.
    pub fn cause(&self) -> ReadCause {
        let of = ReadCause::new;
        match self {
            Self::Reader(cause) => match *cause {
                Cause::Overlong => of(ReadCauseKind::ReaderOutputOverlong),
                Cause::Garbled => of(ReadCauseKind::ReaderOutputGarbled),
                Cause::Message(code) => ReadCause { message: Some(code), ..of(ReadCauseKind::ReaderMessage) },
                Cause::Said(code) => ReadCause { error: code.map(u32::from), ..of(ReadCauseKind::ReaderError) },
                Cause::Exited(Some(status)) => ReadCause { exit_status: Some(status), ..of(ReadCauseKind::ReaderExited) },
                Cause::Exited(None) => of(ReadCauseKind::ReaderKilled),
                Cause::NoEnd => of(ReadCauseKind::ReaderNoEnd),
                Cause::NoTree => of(ReadCauseKind::ReaderNoTree),
                Cause::Image(ImageFault::NotADisc | ImageFault::OtherLength | ImageFault::Incomplete) => of(ReadCauseKind::ImageUnreadable),
                Cause::Image(ImageFault::Scratch(_)) => of(ReadCauseKind::ImageNotUnpacked),
                Cause::TimedOut => of(ReadCauseKind::ScanTimedOut),
                Cause::Scan(ScanRefused::TooLong) => of(ReadCauseKind::ScanTooLong),
                Cause::Scan(ScanRefused::TooMany) => of(ReadCauseKind::ScanTooMany),
                Cause::Unnamed => of(ReadCauseKind::TitleUnnamed),
                Cause::NoFile => of(ReadCauseKind::TitleNoFile),
            },
            Self::DriveCheck { .. } => of(ReadCauseKind::DriveCheckFailed),
            Self::Navigation { .. } => of(ReadCauseKind::NavigationFailed),
            Self::NavigationUpload(error) | Self::MenuClipsUpload(error) | Self::MkvUpload(error) => {
                ReadCause { upload: Some(error.fault()), ..of(ReadCauseKind::UploadFailed) }
            }
            Self::NotStarted => of(ReadCauseKind::ReaderNotStarted),
            Self::Files(a) => {
                ReadCause { file: Some(a.index), count: Some(counted(a.count)), of: Some(counted(a.of)), expected_bytes: Some(a.length), ..a.fault.cause() }
            }
            Self::Room { need, free } => ReadCause { expected_bytes: Some(*need), actual_bytes: *free, ..of(ReadCauseKind::ScratchRoom) },
            Self::RereadRoom { need, free, .. } => ReadCause { expected_bytes: Some(*need), actual_bytes: *free, ..of(ReadCauseKind::RereadRoom) },
            Self::Folder(_) => of(ReadCauseKind::ScratchFolder),
            Self::KeptInUse => of(ReadCauseKind::KeptInUse),
            Self::Upload { index, error } => ReadCause { file: Some(*index), upload: Some(error.fault()), ..of(ReadCauseKind::UploadFailed) },
            Self::Kept { index, .. } => ReadCause { file: Some(*index), ..of(ReadCauseKind::FileKept) },
            Self::Damage { known, unknown, .. } => ReadCause { count: Some(counted(known.saturating_add(*unknown))), ..of(ReadCauseKind::Damaged) },
            Self::Unvouched { count } => ReadCause { count: Some(counted(*count)), ..of(ReadCauseKind::Damaged) },
            Self::ReadsDisagree { index, count, of: all } => {
                ReadCause { file: Some(*index), count: Some(counted(*count)), of: Some(counted(*all)), ..of(ReadCauseKind::ReadsDisagree) }
            }
            Self::Disc { before } => ReadCause { before: Some(*before), ..of(ReadCauseKind::DiscNotHeld) },
            Self::TooLarge { bytes, max, estimate } => {
                let kind = if *estimate { ReadCauseKind::TitleEstimateTooLarge } else { ReadCauseKind::TitleTooLarge };
                ReadCause { expected_bytes: Some(*max), actual_bytes: Some(*bytes), ..of(kind) }
            }
            Self::Unmapped(_) => of(ReadCauseKind::TitleNotMapped),
            Self::Mkv(fault) => fault.cause(),
        }
    }

    /// How loud the log is about it: a read that sent everything is no
    /// trouble.
    pub fn level(&self) -> Level {
        if matches!(self, Self::Unvouched { .. }) { Level::Info } else { Level::Warn }
    }
}

/// A count of files or titles, which a pass's own bounds keep far below
/// the largest `u32`.
fn counted(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// How far a reader got: the listed bytes it said it had read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Read {
    pub done: u64,
    pub of: u64,
}

/// One line for a reader's end.
pub(super) fn reader_line(reader: ReaderKind, end: PassEnd, why: Option<&Why>, read: Option<Read>) -> String {
    let name = match reader {
        ReaderKind::FreeMkv => "FreeMKV",
        ReaderKind::MakeMkv => "MakeMKV",
        ReaderKind::Unknown => "a reader",
    };
    let mut line = match why {
        // Its code would call a disc unreadable that was read whole.
        Some(why @ Why::Unvouched { .. }) => format!("{name} ended: {why}"),
        Some(why) => format!("{name} ended {}: {why}", end.code()),
        None => format!("{name} ended {}", end.code()),
    };
    if let Some(Read { done, of }) = read {
        line.push_str(&format!("; it reported {done} of {of} bytes read"));
    }
    line
}

/// Whether the pass of `report` sent every file and is not done only for
/// MakeMKV, which vouches for none it copied ([`Why::Unvouched`]).
pub(super) fn only_unvouched(report: &PassReport) -> bool {
    let cause = report.read_cause.as_ref().or_else(|| report.tried.last().and_then(|tried| tried.cause.as_ref()));
    report.end == PassEnd::PassDiscUnreadable
        && report.reader == Some(ReaderKind::MakeMkv)
        && cause.is_some_and(|cause| cause.kind == ReadCauseKind::Damaged)
        && report.unreadable.iter().all(|file| file.bytes.is_none())
}

/// The titles not sent: the first, why, and how many of how many.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Unsent {
    pub index: u32,
    pub outcome: TitleOutcome,
    pub why: Option<Why>,
    pub count: usize,
}

impl Unsent {
    /// Counts one more title not sent into `first`.
    pub fn add(first: &mut Option<Self>, index: u32, outcome: TitleOutcome, why: Option<Why>) {
        match first {
            Some(first) => first.count += 1,
            None => *first = Some(Self { index, outcome, why, count: 1 }),
        }
    }

    /// The attempt's cause: the first title's index and the count. Why each
    /// was not sent travels on its own result.
    pub fn cause(&self, of: usize) -> ReadCause {
        ReadCause { title: Some(self.index), count: Some(counted(self.count)), of: Some(counted(of)), ..ReadCause::new(ReadCauseKind::TitleNotSent) }
    }

    pub fn line(&self, of: usize) -> String {
        let outcome = match self.outcome {
            TitleOutcome::Done => "was sent",
            TitleOutcome::NotMapped => "was not found",
            TitleOutcome::TooLarge => "is too large",
            TitleOutcome::ReadError => "had a read error",
            TitleOutcome::HashMismatch => "failed the disc's content hash",
            TitleOutcome::Failed => "failed",
            TitleOutcome::Skipped => "was not finished",
            TitleOutcome::Unknown => "ended in a way this worker does not know",
        };
        let mut line = format!("{} of {of} titles not sent, first request {}: it {outcome}", self.count, self.index);
        if let Some(why) = &self.why {
            line.push_str(&format!(": {why}"));
        }
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{Refusal, SendError, Sending};
    use scryer_transcode_link::error::ErrorKind;
    use scryer_transcode_link::read_cause::{UploadFault, UploadFaultKind, UploadStage};

    #[test]
    fn the_first_file_at_fault_is_named_with_both_lengths_and_a_count() {
        let files = [
            (4, "BDMV/STREAM/00001.M2TS", 100, None),
            (5, "BDMV/STREAM/00002.M2TS", 200, Some(Fault::Length(150))),
            (6, "BDMV/STREAM/00003.M2TS", 300, Some(Fault::NotFound(Unresolved::Missing))),
        ];
        let at = AtFault::first(files).unwrap();
        assert_eq!((at.path.as_str(), at.length, at.fault, at.count, at.of), ("BDMV/STREAM/00002.M2TS", 200, Fault::Length(150), 2, 3));
        assert_eq!(
            reader_line(ReaderKind::MakeMkv, PassEnd::PassReaderFailed, Some(&Why::Files(at)), Some(Read { done: 600, of: 600 })),
            "MakeMKV ended PASS_READER_FAILED: 2 of 3 listed files not as listed, first BDMV/STREAM/00002.M2TS of 200 bytes: found 150 bytes; \
             it reported 600 of 600 bytes read"
        );
        let of = ReadCause::new;
        let listed = |fault, kind| {
            let at = AtFault { index: 5, path: "BDMV/STREAM/00002.M2TS".into(), length: 200, fault, count: 2, of: 3 };
            assert_eq!(Why::Files(at).cause(), ReadCause { file: Some(5), expected_bytes: Some(200), count: Some(2), of: Some(3), ..kind });
        };
        listed(Fault::Length(150), ReadCause { actual_bytes: Some(150), ..of(ReadCauseKind::FileLength) });
        listed(Fault::Unnamed, of(ReadCauseKind::FileNotReported));
        listed(Fault::Incomplete, of(ReadCauseKind::FileIncomplete));
        listed(Fault::Unopened(io::ErrorKind::NotFound), of(ReadCauseKind::FileUnopened));
        listed(Fault::NotFound(Unresolved::Missing), of(ReadCauseKind::FileMissing));
        listed(Fault::NotFound(Unresolved::Ambiguous), of(ReadCauseKind::FileAmbiguous));
        listed(Fault::NotFound(Unresolved::Shared), of(ReadCauseKind::FileShared));
        listed(Fault::NotFound(Unresolved::TooMany), of(ReadCauseKind::FolderTooMany));
        listed(Fault::NotFound(Unresolved::Unlistable(io::ErrorKind::Other)), of(ReadCauseKind::FolderUnlistable));
        assert_eq!(AtFault::first([(0, "BDMV/STREAM/00001.M2TS", 100, None)]), None);
    }

    #[test]
    fn every_other_cause_travels_with_its_facts_and_no_text() {
        let of = ReadCause::new;
        let path = || "BDMV/STREAM/00001.M2TS".to_owned();
        let refusal = Refusal { status: 409, reason: Some(ErrorKind::UploadMismatch) };
        let refused = UploadError { sending: Sending::Finish(9), error: SendError::Refused(refusal) };
        let late = UploadError { sending: Sending::Block(4), error: SendError::TimedOut };
        let mismatch = UploadFault { stage: UploadStage::Finish, kind: UploadFaultKind::Refused, status: Some(409), reason: Some(ErrorKind::UploadMismatch) };
        let timed_out = UploadFault { stage: UploadStage::Block, kind: UploadFaultKind::TimedOut, status: None, reason: None };
        for (why, cause) in [
            (Why::Reader(Cause::Overlong), of(ReadCauseKind::ReaderOutputOverlong)),
            (Why::Reader(Cause::Garbled), of(ReadCauseKind::ReaderOutputGarbled)),
            (Why::Reader(Cause::Message(2003)), ReadCause { message: Some(2003), ..of(ReadCauseKind::ReaderMessage) }),
            (Why::Reader(Cause::Said(Some(7000))), ReadCause { error: Some(7000), ..of(ReadCauseKind::ReaderError) }),
            (Why::Reader(Cause::Said(None)), of(ReadCauseKind::ReaderError)),
            (Why::Reader(Cause::Exited(Some(7))), ReadCause { exit_status: Some(7), ..of(ReadCauseKind::ReaderExited) }),
            (Why::Reader(Cause::Exited(None)), of(ReadCauseKind::ReaderKilled)),
            (Why::Reader(Cause::NoEnd), of(ReadCauseKind::ReaderNoEnd)),
            (Why::Reader(Cause::NoTree), of(ReadCauseKind::ReaderNoTree)),
            (Why::Reader(Cause::Image(ImageFault::Incomplete)), of(ReadCauseKind::ImageUnreadable)),
            (Why::Reader(Cause::Image(ImageFault::Scratch(std::io::ErrorKind::StorageFull))), of(ReadCauseKind::ImageNotUnpacked)),
            (Why::Reader(Cause::TimedOut), of(ReadCauseKind::ScanTimedOut)),
            (Why::Reader(Cause::Scan(ScanRefused::TooLong)), of(ReadCauseKind::ScanTooLong)),
            (Why::Reader(Cause::Scan(ScanRefused::TooMany)), of(ReadCauseKind::ScanTooMany)),
            (Why::Reader(Cause::Unnamed), of(ReadCauseKind::TitleUnnamed)),
            (Why::Reader(Cause::NoFile), of(ReadCauseKind::TitleNoFile)),
            (Why::DriveCheck { end: PassEnd::PassDiscChanged }, of(ReadCauseKind::DriveCheckFailed)),
            (Why::DriveCheck { end: PassEnd::PassStalled }, of(ReadCauseKind::DriveCheckFailed)),
            (Why::Navigation { end: PassEnd::PassStopTimedOut }, of(ReadCauseKind::NavigationFailed)),
            (Why::NavigationUpload(late), ReadCause { upload: Some(timed_out), ..of(ReadCauseKind::UploadFailed) }),
            (Why::NotStarted, of(ReadCauseKind::ReaderNotStarted)),
            (Why::Room { need: 9, free: Some(3) }, ReadCause { expected_bytes: Some(9), actual_bytes: Some(3), ..of(ReadCauseKind::ScratchRoom) }),
            (Why::Room { need: 9, free: None }, ReadCause { expected_bytes: Some(9), ..of(ReadCauseKind::ScratchRoom) }),
            (
                Why::RereadRoom { need: 9, free: Some(3), kept: 4 },
                ReadCause { expected_bytes: Some(9), actual_bytes: Some(3), ..of(ReadCauseKind::RereadRoom) },
            ),
            (Why::ReadsDisagree { index: 2, count: 1, of: 3 }, ReadCause { file: Some(2), count: Some(1), of: Some(3), ..of(ReadCauseKind::ReadsDisagree) }),
            (Why::Folder(io::ErrorKind::PermissionDenied), of(ReadCauseKind::ScratchFolder)),
            (Why::KeptInUse, of(ReadCauseKind::KeptInUse)),
            (Why::Upload { index: 2, error: refused }, ReadCause { file: Some(2), upload: Some(mismatch), ..of(ReadCauseKind::UploadFailed) }),
            (Why::Kept { index: 2, path: path(), kind: io::ErrorKind::Other }, ReadCause { file: Some(2), ..of(ReadCauseKind::FileKept) }),
            (Why::Damage { known: 1, bytes: 4096, unknown: 2 }, ReadCause { count: Some(3), ..of(ReadCauseKind::Damaged) }),
            (Why::Unvouched { count: 2 }, ReadCause { count: Some(2), ..of(ReadCauseKind::Damaged) }),
            (Why::Disc { before: PassEnd::PassReaderFailed }, ReadCause { before: Some(PassEnd::PassReaderFailed), ..of(ReadCauseKind::DiscNotHeld) }),
            (
                Why::TooLarge { bytes: 9, max: 8, estimate: true },
                ReadCause { expected_bytes: Some(8), actual_bytes: Some(9), ..of(ReadCauseKind::TitleEstimateTooLarge) },
            ),
            (
                Why::TooLarge { bytes: 9, max: 8, estimate: false },
                ReadCause { expected_bytes: Some(8), actual_bytes: Some(9), ..of(ReadCauseKind::TitleTooLarge) },
            ),
            (Why::Unmapped(TitleUnmapped::NotListed), of(ReadCauseKind::TitleNotMapped)),
            (Why::Mkv(Fault::Length(5)), ReadCause { actual_bytes: Some(5), ..of(ReadCauseKind::FileLength) }),
            (Why::MkvUpload(refused), ReadCause { upload: Some(mismatch), ..of(ReadCauseKind::UploadFailed) }),
        ] {
            assert_eq!(why.cause(), cause, "{why:?}");
            assert!(why.cause().validate().is_ok());
        }
    }

    /// A read that sent everything is not called unreadable; one with bytes
    /// that could not be read still is.
    #[test]
    fn a_read_only_not_vouched_for_is_not_called_unreadable() {
        let line = |why: Why| (why.level(), reader_line(ReaderKind::MakeMkv, PassEnd::PassDiscUnreadable, Some(&why), Some(Read { done: 600, of: 600 })));
        assert_eq!(
            line(Why::Unvouched { count: 1 }),
            (Level::Info, "MakeMKV ended: every file was sent; MakeMKV cannot vouch for 1 of them; it reported 600 of 600 bytes read".into())
        );
        let (level, damaged) = line(Why::Damage { known: 1, bytes: 4096, unknown: 0 });
        assert_eq!(level, Level::Warn);
        assert!(damaged.starts_with("MakeMKV ended PASS_DISC_UNREADABLE: "), "{damaged}");
    }

    #[test]
    fn the_first_title_not_sent_is_told_with_its_reason_and_a_count() {
        let mut first = None;
        Unsent::add(&mut first, 1, TitleOutcome::TooLarge, Some(Why::TooLarge { bytes: 9, max: 8, estimate: false }));
        Unsent::add(&mut first, 2, TitleOutcome::Failed, Some(Why::Reader(Cause::Exited(Some(1)))));
        let first = first.unwrap();
        assert_eq!(first.cause(4), ReadCause { title: Some(1), count: Some(2), of: Some(4), ..ReadCause::new(ReadCauseKind::TitleNotSent) });
        assert_eq!(first.line(4), "2 of 4 titles not sent, first request 1: it is too large: its MKV is 9 bytes and at most 8 were asked for");
    }
}
