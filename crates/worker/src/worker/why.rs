//! Why a disc read ended as it did, typed where it is found. Its text is
//! made here alone, for the log and the report's detail: people read it,
//! nothing decides by it. It names a file by its path in the disc's listing
//! and never by a disc's or a title's own name.
use std::fmt;
use std::io;

use scryer_transcode_command::ReaderKind;
use scryer_transcode_link::messages::PassEnd;
use scryer_transcode_link::titles::{TitleOutcome, TitleUnmapped};
use scryer_transcode_optical::reader::Cause;

use super::in_tree::Unresolved;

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

/// The first listed file at fault, and how many are of how many looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AtFault {
    pub path: String,
    pub length: u64,
    pub fault: Fault,
    pub count: usize,
    pub of: usize,
}

impl AtFault {
    /// From each looked-at file's fault, in listing order.
    pub fn first<'a>(files: impl IntoIterator<Item = (&'a str, u64, Option<Fault>)>) -> Option<Self> {
        let (mut first, mut of) = (None::<Self>, 0);
        for (path, length, fault) in files {
            of += 1;
            match (&mut first, fault) {
                (Some(first), Some(_)) => first.count += 1,
                (None, Some(fault)) => first = Some(Self { path: path.to_owned(), length, fault, count: 1, of: 0 }),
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
    /// The reader was not started: it cannot be used for this disc.
    NotStarted,
    /// The reader ended well, and listed files are not as they must be.
    Files(AtFault),
    /// The scratch folder is short of room; `free` when it could be asked.
    Room { need: u64, free: Option<u64> },
    /// The run's folder for the reader could not be made empty.
    Folder(io::ErrorKind),
    /// The upload of a listed file did not complete.
    Upload { path: String },
    /// A sent file could not be removed from the reader's folder.
    Kept { path: String, kind: io::ErrorKind },
    /// Every file went up, `known` of them with this many unreadable bytes
    /// in all, `unknown` with damage the reader cannot rule out or place.
    Damage { known: usize, bytes: u64, unknown: usize },
    /// The disc is not the job's any more; the reader had ended `before`.
    Disc { before: PassEnd },
    /// The title's MKV is, or by MakeMKV's estimate would be, over the cap.
    TooLarge { bytes: u64, max: u64, estimate: bool },
    /// The request maps to no single title of MakeMKV's.
    Unmapped(TitleUnmapped),
    /// The title's MKV is not as the reader's end said.
    Mkv(Fault),
    /// The title's MKV was read; its upload did not complete.
    MkvUpload,
}

impl fmt::Display for Why {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reader(cause) => cause.fmt(f),
            Self::NotStarted => f.write_str("it cannot be used for this disc and was not started"),
            Self::Files(a) => write!(f, "{} of {} listed files not as listed, first {} of {} bytes: {}", a.count, a.of, a.path, a.length, a.fault),
            Self::Room { need, free: Some(free) } => write!(f, "the scratch folder has {free} bytes free and the read needs {need}"),
            Self::Room { need, free: None } => write!(f, "the scratch folder's free space cannot be read and the read needs {need} bytes"),
            Self::Folder(kind) => write!(f, "the reader's folder could not be cleared ({kind})"),
            Self::Upload { path } => write!(f, "{path} could not be sent"),
            Self::Kept { path, kind } => write!(f, "{path} was sent but could not be removed from scratch ({kind})"),
            Self::Damage { known, bytes, unknown } => {
                write!(f, "every file was sent; {known} with {bytes} unreadable bytes, {unknown} that the reader cannot vouch for")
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
            Self::MkvUpload => f.write_str("its MKV could not be sent"),
        }
    }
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
    let mut line = format!("{name} ended {}", end.code());
    if let Some(why) = why {
        line.push_str(&format!(": {why}"));
    }
    if let Some(Read { done, of }) = read {
        line.push_str(&format!("; it reported {done} of {of} bytes read"));
    }
    line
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

    #[test]
    fn the_first_file_at_fault_is_named_with_both_lengths_and_a_count() {
        let files = [
            ("BDMV/STREAM/00001.M2TS", 100, None),
            ("BDMV/STREAM/00002.M2TS", 200, Some(Fault::Length(150))),
            ("BDMV/STREAM/00003.M2TS", 300, Some(Fault::NotFound(Unresolved::Missing))),
        ];
        let at = AtFault::first(files).unwrap();
        assert_eq!((at.path.as_str(), at.length, at.fault, at.count, at.of), ("BDMV/STREAM/00002.M2TS", 200, Fault::Length(150), 2, 3));
        assert_eq!(
            reader_line(ReaderKind::MakeMkv, PassEnd::PassReaderFailed, Some(&Why::Files(at)), Some(Read { done: 600, of: 600 })),
            "MakeMKV ended PASS_READER_FAILED: 2 of 3 listed files not as listed, first BDMV/STREAM/00002.M2TS of 200 bytes: found 150 bytes; \
             it reported 600 of 600 bytes read"
        );
        assert_eq!(AtFault::first([("BDMV/STREAM/00001.M2TS", 100, None)]), None);
    }

    #[test]
    fn the_first_title_not_sent_is_told_with_its_reason_and_a_count() {
        let mut first = None;
        Unsent::add(&mut first, 1, TitleOutcome::TooLarge, Some(Why::TooLarge { bytes: 9, max: 8, estimate: false }));
        Unsent::add(&mut first, 2, TitleOutcome::Failed, Some(Why::Reader(Cause::Exited(Some(1)))));
        assert_eq!(first.unwrap().line(4), "2 of 4 titles not sent, first request 1: it is too large: its MKV is 9 bytes and at most 8 were asked for");
    }
}
