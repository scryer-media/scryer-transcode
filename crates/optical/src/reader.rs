//! Disc readers. A reader writes a disc's decrypted file tree (`BDMV` or
//! `VIDEO_TS`) under a folder it is given and reports what it did as typed
//! events and a typed outcome; nothing is ever inferred from its text.
//!
//! An adapter that runs a child process (a helper, a vendor executable)
//! returns a future that starts it, supervises nothing itself and ends when
//! the child has: the worker supervises the future as it supervises ffmpeg,
//! stopping it on a cancel or a stall through the token it was given.
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use scryer_transcode_command::ReaderKind;
use scryer_transcode_link::checkin::{DiscFormat, Reader};
use scryer_transcode_link::messages::PassEnd;
use tokio_util::sync::CancellationToken;

pub(crate) mod child;
pub mod dvdcss;
mod events;
mod finished;
pub mod freemkv;
pub(crate) mod image;
pub mod leftover;
pub mod makemkv;
pub mod titles;

pub use events::{Activity, EventReceiver, EventSender, MAX_READER_FILES, Newest, events};
pub use finished::{Finished, Watched};
pub use image::{ImageFault, placed};

/// A file the disc's navigation lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedFile {
    /// Its path on the disc.
    pub path: String,
    pub length: u64,
}

/// The drive a reader reads. Paths stay on the worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveTarget {
    pub drive: String,
    pub generation: u64,
    /// The block device, mounted volume or drive letter.
    pub device: PathBuf,
    /// The generic SCSI node, where the platform has one (Linux `/dev/sgN`).
    pub generic: Option<PathBuf>,
    /// The listed stream files' bytes, for a reader that counts its
    /// progress in its own units.
    pub listed_bytes: u64,
    /// Every file the disc's navigation lists, for a reader that names a
    /// file it failed, or whose output is taken apart into them.
    pub listed: Vec<ListedFile>,
    /// Where a reader that [resumes](ReaderAdapter::resumes) writes its image
    /// of the disc, in place of its name in the tree: what is there is the
    /// start of it, left by a read of the same disc that was cut off.
    pub image: Option<PathBuf>,
}

/// How long a reader may go without a sign of work before its copy starts:
/// a drive spinning up, and a scan of a damaged disc, can take many minutes
/// before the first byte is copied. From the first copy progress on, the
/// worker's ordinary stall bound applies.
pub const PRE_COPY_STALL: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// What a reader reports while it copies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReaderEvent {
    /// Before its copy starts, the reader showed it is working (opening the
    /// drive, scanning the disc, taking keys). Held to [`PRE_COPY_STALL`];
    /// not sent once the copy has progressed.
    Preparing,
    Progress {
        bytes_done: u64,
        bytes_total: u64,
    },
    /// A file is written in full under its disc path. `bytes_unreadable` is
    /// None when the reader cannot tell.
    FileDone {
        path: String,
        bytes_unreadable: Option<u64>,
    },
    /// The reader said a file may not hold the disc's bytes. It decides
    /// nothing about how the read ends; it says what of a read that fails is
    /// not worth keeping.
    Suspect(Suspect),
}

/// What a reader's word of a fault is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Suspect {
    /// The file it names, by its path in the tree or on the disc.
    File(String),
    /// Whatever it was writing: it named no file.
    Writing,
    /// Any file it wrote, those it was done with included.
    Any,
}

/// A reader's result for one file it wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileResult {
    /// The path within the disc, as the reader names it: untrusted until
    /// matched against the navigation listing.
    pub path: String,
    pub complete: bool,
    /// Bytes it could not read (zero-filled). None when it cannot tell.
    pub bytes_unreadable: Option<u64>,
}

/// How a copy ended. `end` is [`PassEnd::PassDone`] when the reader
/// finished by itself, which alone is not success: the files decide that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Copied {
    pub end: PassEnd,
    pub files: Vec<FileResult>,
    /// The reader said it could not check its files against the disc's
    /// content hash table: information carried on the pass, not a failure.
    pub hashes_unverified: bool,
    /// The end of what the reader wrote to standard error, for the log
    /// only: never read for an outcome. An adapter may add a last line of
    /// its own saying why it ended a read it never started.
    pub said: String,
    /// What made `end`, where the end's code alone does not say.
    pub cause: Option<Cause>,
}

/// What an adapter saw that ended its reader: for the log and the report's
/// text, never for an outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// It wrote a line past the line bound.
    Overlong,
    /// It wrote lines out of its form, or named more than
    /// [`MAX_READER_FILES`] files.
    Garbled,
    /// It gave the recorded message `code`.
    Message(u32),
    /// It said it failed, with its library's error code when it had one.
    Said(Option<u16>),
    /// It exited with a failure; `None` when a signal ended it.
    Exited(Option<i32>),
    /// It exited well without saying how it ended.
    NoEnd,
    /// It exited well, and its tree is empty, past the bounds or cannot be
    /// listed.
    NoTree,
    /// The disc image it wrote could not be taken apart into files.
    Image(ImageFault),
    /// The scan ran past its time bound.
    TimedOut,
    /// The scan's output cannot be taken.
    Scan(titles::ScanRefused),
    /// The scan gave the title no output file name.
    Unnamed,
    /// It exited well without the title's file.
    NoFile,
    /// libdvdcss gives way to the next reader.
    GaveWay(dvdcss::GaveWay),
}

impl std::fmt::Display for Cause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Overlong => f.write_str("it wrote a line past the line bound"),
            Self::Garbled => f.write_str("its output could not be read"),
            Self::Message(code) => write!(f, "it gave message {code}"),
            Self::Said(Some(code)) => write!(f, "it said it failed with error {code}"),
            Self::Said(None) => f.write_str("it said it failed"),
            Self::Exited(Some(status)) => write!(f, "it exited with status {status}"),
            Self::Exited(None) => f.write_str("a signal ended it"),
            Self::NoEnd => f.write_str("it exited without saying how it ended"),
            Self::NoTree => f.write_str("it exited well but its folder is empty or cannot be listed"),
            Self::Image(fault) => fault.fmt(f),
            Self::TimedOut => f.write_str("it ran past its time bound"),
            Self::Scan(titles::ScanRefused::TooLong) => f.write_str("its title scan has too many lines"),
            Self::Scan(titles::ScanRefused::TooMany) => f.write_str("its title scan has too many titles or clips, or no title count"),
            Self::Unnamed => f.write_str("its title scan names no file for the title"),
            Self::NoFile => f.write_str("it exited well without writing the title's file"),
            Self::GaveWay(why) => why.fmt(f),
        }
    }
}

impl Copied {
    pub fn ended(end: PassEnd) -> Self {
        Self { end, files: Vec::new(), hashes_unverified: false, said: String::new(), cause: None }
    }

    /// Ended `end` for `cause`.
    pub fn because(end: PassEnd, cause: Cause) -> Self {
        Self { cause: Some(cause), ..Self::ended(end) }
    }

    /// Ended by itself with `files`.
    pub fn done(files: Vec<FileResult>) -> Self {
        Self { end: PassEnd::PassDone, files, hashes_unverified: false, said: String::new(), cause: None }
    }
}

pub type Copy = Pin<Box<dyn Future<Output = Copied> + Send>>;

pub trait ReaderAdapter: Send + Sync {
    fn kind(&self) -> ReaderKind;

    /// Installed and has what it needs (key file, registration). Reads files
    /// only; it never executes a reader. Whether it can open a given disc is
    /// learned from the read itself.
    fn check(&self) -> Reader;

    /// Whether it is used for a disc of this format at all.
    fn reads(&self, format: DiscFormat) -> bool;

    /// Whether it reports [`ReaderEvent::FileDone`]. Without that, its files
    /// are taken when it ends.
    fn per_file(&self) -> bool;

    /// How the tree shows that it is done with a file while it still copies.
    fn finished(&self) -> Finished;

    /// The name in the tree of the image it writes of a disc of this format,
    /// from the image's start on, before it takes the files out of that. `None`
    /// when it writes the files themselves.
    fn image(&self, format: DiscFormat) -> Option<&'static str>;

    /// Whether it goes on with the image it wrote before it was cut off, given
    /// one at [`DriveTarget::image`].
    fn resumes(&self) -> bool {
        false
    }

    /// Write the disc's file tree under `into`, emitting events, until done
    /// or `cancel` is cancelled.
    fn copy(&self, drive: &DriveTarget, into: &Path, events: EventSender, cancel: CancellationToken) -> Copy;
}

/// The format of a disc from its stream listing.
pub fn format_of<'a>(paths: impl IntoIterator<Item = &'a str>) -> DiscFormat {
    let mut format = DiscFormat::Unknown;
    for path in paths {
        let top = path.split('/').next().unwrap_or_default();
        let this = if top.eq_ignore_ascii_case("BDMV") {
            DiscFormat::BluRay
        } else if top.eq_ignore_ascii_case("VIDEO_TS") {
            DiscFormat::Dvd
        } else {
            return DiscFormat::Unknown;
        };
        if format != DiscFormat::Unknown && format != this {
            return DiscFormat::Unknown;
        }
        format = this;
    }
    format
}

/// Whether `end` lets the next reader try the same disc. A drive that
/// refused one reader's authentication may still let another take the
/// keys (FreeMKV opens a Blu-ray with key files, not with the vendor's
/// host certificate), and nothing says the disc is damaged. A drive one
/// reader could not name in its own terms is still a drive another reader
/// can address by its device. A registration is MakeMKV's own need.
pub fn falls_back(end: PassEnd) -> bool {
    match end {
        PassEnd::PassReaderUnavailable
        | PassEnd::PassReaderKeysMissing
        | PassEnd::PassReaderRegistrationRequired
        | PassEnd::PassReaderCannotOpen
        | PassEnd::PassReaderFailed
        | PassEnd::PassReaderAuthRefused
        | PassEnd::PassReaderDriveUnresolved => true,
        // The disc is damaged, gone or another.
        PassEnd::PassReaderReadError | PassEnd::PassReaderHashMismatch | PassEnd::PassDiscUnreadable | PassEnd::PassDiscRemoved | PassEnd::PassDiscChanged => {
            false
        }
        // Not an end of the reader's own, or of no whole-disc read.
        PassEnd::PassDone
        | PassEnd::PassRefused
        | PassEnd::PassFfmpegFailed
        | PassEnd::PassStalled
        | PassEnd::PassUploadFailed
        | PassEnd::PassWorkerError
        | PassEnd::PassSourceFailed
        | PassEnd::PassScratchLow
        | PassEnd::PassCancelled
        | PassEnd::PassWorkerPanicked
        | PassEnd::PassNotHeld
        | PassEnd::PassStopTimedOut
        | PassEnd::PassDiscTooLarge
        | PassEnd::PassFieldScanTimedOut
        | PassEnd::PassMenuTextTimedOut
        | PassEnd::PassTitleNotMapped
        | PassEnd::PassTitleTooLarge
        | PassEnd::PassKeptGone
        | PassEnd::PassKeptDamaged
        | PassEnd::PassTitleChanged
        | PassEnd::PassTitleNoRoom
        | PassEnd::PassTitleJoinFailed
        | PassEnd::PassAudioPhase
        | PassEnd::Unknown => false,
    }
}

#[cfg(all(test, unix))]
pub(crate) mod test_support {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use super::{DriveTarget, ListedFile};

    /// A stand-in reader executable, `<dir>/<name>.sh`, running `body`.
    pub(crate) fn stand_in(name: &str, body: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("scryer-txc-reader-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{name}.sh"));
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        (dir, path)
    }

    pub(crate) fn target() -> DriveTarget {
        DriveTarget {
            drive: "sr0".into(),
            generation: 1,
            device: "/dev/sr-synthetic-fixture".into(),
            generic: Some("/dev/sg-synthetic-fixture".into()),
            listed_bytes: 8_192,
            listed: vec![ListedFile { path: "BDMV/index.bdmv".into(), length: 10 }, ListedFile { path: "BDMV/STREAM/00001.m2ts".into(), length: 8_192 }],
            image: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disc_is_one_format_or_unknown() {
        assert_eq!(format_of(["BDMV/STREAM/00001.m2ts", "bdmv/STREAM/00002.m2ts"]), DiscFormat::BluRay);
        assert_eq!(format_of(["VIDEO_TS/VTS_01_1.VOB"]), DiscFormat::Dvd);
        assert_eq!(format_of(["BDMV/STREAM/00001.m2ts", "VIDEO_TS/VTS_01_1.VOB"]), DiscFormat::Unknown);
        assert_eq!(format_of(["OTHER/x"]), DiscFormat::Unknown);
        assert_eq!(format_of([]), DiscFormat::Unknown);
    }

    #[test]
    fn only_a_reader_failure_falls_back() {
        for end in [
            PassEnd::PassReaderUnavailable,
            PassEnd::PassReaderKeysMissing,
            PassEnd::PassReaderRegistrationRequired,
            PassEnd::PassReaderCannotOpen,
            PassEnd::PassReaderFailed,
            PassEnd::PassReaderAuthRefused,
            PassEnd::PassReaderDriveUnresolved,
        ] {
            assert!(falls_back(end));
        }
        for end in [
            PassEnd::PassDone,
            PassEnd::PassDiscChanged,
            PassEnd::PassDiscRemoved,
            PassEnd::PassDiscUnreadable,
            PassEnd::PassReaderReadError,
            PassEnd::PassReaderHashMismatch,
            PassEnd::PassCancelled,
            PassEnd::PassStalled,
            PassEnd::PassUploadFailed,
        ] {
            assert!(!falls_back(end));
        }
    }
}
