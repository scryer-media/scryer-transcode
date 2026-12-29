//! libdvdcss as a disc reader: a DVD copied sector by sector, descrambled,
//! into the same image of the disc MakeMKV writes, whose files are then taken
//! out the same way ([`super::image`]).
//!
//! The library is compiled into the worker, so the reader is ready wherever
//! the worker runs and needs no key file, no registration and no other
//! program. What drives it is the worker's own executable, started again as
//! [`SUBCOMMAND`] on every system: a drive that hangs takes a process with it
//! that can be killed, as with every reader.
//!
//! Every sector written is right as far as a sector can show it
//! (`copying`), so the image can be read while it grows, and the start of
//! one that was cut off is gone on with ([`settle`]). No key leaves the
//! process: the next one takes its keys from the drive again.
//!
//! It never makes do. What it cannot open, descramble or read ends it with
//! one of [`GaveWay`], and the next reader reads the disc from its start.
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use scryer_transcode_command::ReaderKind;
use scryer_transcode_link::checkin::{DiscFormat, Reader, ReaderMissing};
use scryer_transcode_link::messages::PassEnd;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::child::{Ran, Recording, reader_command, run};
use super::image::{IMAGE, ImageFault};
use super::makemkv::{UNPACK_SHARE, taken, unpacked};
use super::{Cause, Copied, Copy, DriveTarget, EventSender, Finished, ReaderAdapter, ReaderEvent};
use crate::menu_clips::device;

mod copying;

use copying::Stopped;
pub use copying::settle;

/// The first argument that makes the worker's executable this reader. The
/// device and the image's path follow.
pub const SUBCOMMAND: &str = "dvd-reader";

/// Why libdvdcss gives way to the next reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "why", rename_all = "snake_case")]
pub enum GaveWay {
    /// The drive could not be opened, or refused the authentication. The
    /// system's error, where it gave one.
    NotOpened { os: Option<i32> },
    /// The key of the files that start at this sector was not to be had.
    KeyNotFound { sector: u64 },
    /// Sectors from this one on were still scrambled.
    StillScrambled { sector: u64 },
    /// Sectors from this one on made no sense, so the key was not theirs.
    KeyWrong { sector: u64 },
    /// The disc's file system does not say where all its video is.
    NotPlaced,
    /// The drive did not read this sector. The system's error, where it gave
    /// one.
    SectorNotRead { sector: u64, os: Option<i32> },
    /// It read the whole disc, and the checks of what the titles play failed.
    /// The worker says so, not the reader.
    ChecksFailed,
}

impl GaveWay {
    /// Its name, for the log.
    pub const fn code(self) -> &'static str {
        match self {
            Self::NotOpened { .. } => "DVDCSS_NOT_OPENED",
            Self::KeyNotFound { .. } => "DVDCSS_KEY_NOT_FOUND",
            Self::StillScrambled { .. } => "DVD_STILL_SCRAMBLED",
            Self::KeyWrong { .. } => "DVD_KEY_WRONG",
            Self::NotPlaced => "DVD_FILES_NOT_PLACED",
            Self::SectorNotRead { .. } => "DVD_SECTOR_NOT_READ",
            Self::ChecksFailed => "DVD_CHECKS_FAILED",
        }
    }

    /// The system's error, where there is one.
    pub const fn os(self) -> Option<i32> {
        match self {
            Self::NotOpened { os } | Self::SectorNotRead { os, .. } => os,
            Self::KeyNotFound { .. } | Self::StillScrambled { .. } | Self::KeyWrong { .. } | Self::NotPlaced | Self::ChecksFailed => None,
        }
    }

    const fn sector(self) -> Option<u64> {
        match self {
            Self::KeyNotFound { sector } | Self::StillScrambled { sector } | Self::KeyWrong { sector } | Self::SectorNotRead { sector, .. } => Some(sector),
            Self::NotOpened { .. } | Self::NotPlaced | Self::ChecksFailed => None,
        }
    }

    /// How the read ends. Each of these lets the next reader try.
    pub const fn end(self) -> PassEnd {
        match self {
            Self::NotOpened { .. } => PassEnd::PassReaderCannotOpen,
            Self::KeyNotFound { .. } => PassEnd::PassReaderKeysMissing,
            Self::StillScrambled { .. } | Self::KeyWrong { .. } | Self::NotPlaced | Self::SectorNotRead { .. } | Self::ChecksFailed => {
                PassEnd::PassReaderFailed
            }
        }
    }
}

impl std::fmt::Display for GaveWay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "it gives way to the next reader: {}", self.code())?;
        if let Some(sector) = self.sector() {
            write!(f, " at sector {sector}")?;
        }
        match self.os() {
            Some(os) => write!(f, ", system error {os}"),
            None => Ok(()),
        }
    }
}

/// A line of the reader's output, which the same executable reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Line {
    /// The drive is being opened, or it is open.
    Working,
    /// So many of the disc's sectors are in the image.
    Copied { sectors: u64, of: u64 },
    /// All of them are. This, or one of the next two, is the last line.
    Done,
    GaveWay {
        #[serde(flatten)]
        why: GaveWay,
    },
    /// The image could not be written.
    Scratch { os: Option<i32> },
}

/// The reader libdvdcss is.
pub struct DvdCss {
    executable: PathBuf,
}

impl DvdCss {
    /// Read by `worker`, the running worker's own executable.
    pub fn new(worker: &Path) -> Self {
        Self { executable: worker.to_owned() }
    }
}

impl ReaderAdapter for DvdCss {
    fn kind(&self) -> ReaderKind {
        ReaderKind::DvdCss
    }

    /// Always ready: it is a part of the worker.
    fn check(&self) -> Reader {
        Reader { kind: ReaderKind::DvdCss, version: None, ready: true, missing: ReaderMissing::None, registration: None, title_read: false, key_unused: false }
    }

    fn reads(&self, format: DiscFormat) -> bool {
        match format {
            DiscFormat::Dvd => true,
            DiscFormat::BluRay | DiscFormat::Uhd | DiscFormat::Unknown => false,
        }
    }

    fn per_file(&self) -> bool {
        false
    }

    /// The files are taken out of the image one after another.
    fn finished(&self) -> Finished {
        Finished::NextStarted
    }

    fn image(&self, format: DiscFormat) -> Option<&'static str> {
        self.reads(format).then_some(IMAGE)
    }

    fn resumes(&self) -> bool {
        true
    }

    fn copy(&self, drive: &DriveTarget, into: &Path, events: EventSender, cancel: CancellationToken) -> Copy {
        let (into, listed, listed_bytes) = (into.to_path_buf(), drive.listed.clone(), drive.listed_bytes);
        let image = drive.image.clone().unwrap_or_else(|| into.join(IMAGE));
        let args: [OsString; 3] = [SUBCOMMAND.into(), drive.device.clone().into(), image.clone().into()];
        // It ends itself when this process is gone and the pipe closes.
        let cmd = reader_command(&self.executable, &args, &[], true);
        let recording = Recording::of(&into, &drive.drive);
        Box::pin(async move {
            if let Err(e) = tokio::fs::create_dir_all(&into).await {
                return Copied::because(PassEnd::PassReaderFailed, Cause::Image(ImageFault::Scratch(e.kind())));
            }
            let share = listed_bytes / UNPACK_SHARE;
            let mut lines = Lines { end: None, garbled: false, copying: false, bytes: listed_bytes.saturating_sub(share), total: listed_bytes };
            let (ran, said) = run(cmd, recording, &cancel, |line| lines.take(line, &events)).await;
            let copied = match lines.ended(ran) {
                Err(copied) => copied,
                Ok(()) => {
                    let unpacking = tokio::task::spawn_blocking(move || unpacked(&image, &into, &listed, listed_bytes, share, &events, &cancel));
                    unpacking.await.unwrap_or_else(|_| taken(None))
                }
            };
            Copied { said, ..copied }
        })
    }
}

/// What the reader has said so far.
struct Lines {
    end: Option<Line>,
    /// A line out of its form, or one after the end.
    garbled: bool,
    copying: bool,
    /// What the whole copy counts as, of the `total`.
    bytes: u64,
    total: u64,
}

impl Lines {
    fn take(&mut self, line: &str, events: &EventSender) {
        let Ok(line) = serde_json::from_str::<Line>(line) else {
            self.garbled = true;
            return;
        };
        self.garbled |= self.end.is_some();
        if !self.copying {
            events.send(ReaderEvent::Preparing);
        }
        match line {
            Line::Working => {}
            Line::Copied { sectors, of } => {
                self.copying |= sectors > 0;
                let done = u128::from(self.bytes) * u128::from(sectors.min(of)) / u128::from(of.max(1));
                events.send(ReaderEvent::Progress { bytes_done: u64::try_from(done).unwrap_or(self.bytes), bytes_total: self.total });
            }
            Line::Done | Line::GaveWay { .. } | Line::Scratch { .. } => self.end = Some(line),
        }
    }

    /// Nothing when the image is whole: it said so and exited well.
    fn ended(self, ran: Ran) -> Result<(), Copied> {
        let status = match ran {
            Ran::Cancelled => return Err(Copied::ended(PassEnd::PassCancelled)),
            Ran::NotStarted => return Err(Copied::ended(PassEnd::PassReaderUnavailable)),
            Ran::Overlong => return Err(Copied::because(PassEnd::PassReaderFailed, Cause::Overlong)),
            Ran::Exited(status) => status,
        };
        let clean = status.is_some_and(|s| s.success());
        let failed = Cause::Exited(status.and_then(|s| s.code()));
        let cause = match self.end {
            _ if self.garbled => Cause::Garbled,
            Some(Line::Done) if clean => return Ok(()),
            Some(Line::GaveWay { why }) => return Err(Copied::because(why.end(), Cause::GaveWay(why))),
            Some(Line::Scratch { os }) => Cause::Image(ImageFault::Scratch(os.map_or(io::ErrorKind::Other, |os| io::Error::from_raw_os_error(os).kind()))),
            Some(Line::Done | Line::Working | Line::Copied { .. }) => failed,
            None if clean => Cause::NoEnd,
            None => failed,
        };
        Err(Copied::because(PassEnd::PassReaderFailed, cause))
    }
}

/// Be the reader when the first of `args`, the arguments after the program's
/// name, is [`SUBCOMMAND`]. `None`, with `args` as they were, when it is not.
pub fn main(args: &mut std::iter::Peekable<impl Iterator<Item = OsString>>) -> Option<ExitCode> {
    args.next_if(|first| first == SUBCOMMAND)?;
    let (Some(device), Some(image), None) = (args.next(), args.next(), args.next()) else {
        eprintln!("{SUBCOMMAND} takes a device and the path of an image");
        return Some(ExitCode::from(2));
    };
    // The worker holds the other end: when that closes, nobody waits for
    // the disc any more. What is written is whole sectors but for the last,
    // which the next read looks at.
    std::thread::spawn(|| {
        let _ = io::copy(&mut io::stdin(), &mut io::sink());
        std::process::exit(1);
    });
    say(Line::Working);
    let (end, code) = match read(Path::new(&device), Path::new(&image)) {
        Ok(()) => (Line::Done, ExitCode::SUCCESS),
        Err(Stopped::GaveWay(why)) => (Line::GaveWay { why }, ExitCode::FAILURE),
        Err(Stopped::Scratch(e)) => (Line::Scratch { os: e.raw_os_error() }, ExitCode::FAILURE),
    };
    say(end);
    Some(code)
}

fn read(device: &Path, image: &Path) -> Result<(), Stopped> {
    let (disc, length) = device::whole(device).map_err(|e| GaveWay::NotOpened { os: e.raw_os_error() })?;
    let file = copying::open(image).map_err(Stopped::Scratch)?;
    copying::copy(disc, length, &mut device::library(device), file, |sectors, of| say(Line::Copied { sectors, of }))
}

fn say(line: Line) {
    // With nobody to tell, there is nothing more to do.
    if let Ok(line) = serde_json::to_string(&line) {
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{line}").and_then(|()| out.flush());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [GaveWay; 7] = [
        GaveWay::NotOpened { os: Some(13) },
        GaveWay::KeyNotFound { sector: 7 },
        GaveWay::StillScrambled { sector: 7 },
        GaveWay::KeyWrong { sector: 7 },
        GaveWay::NotPlaced,
        GaveWay::SectorNotRead { sector: 7, os: None },
        GaveWay::ChecksFailed,
    ];

    #[test]
    fn each_cause_has_its_code_and_lets_the_next_reader_try() {
        let codes: std::collections::HashSet<_> = ALL.iter().map(|why| why.code()).collect();
        assert_eq!(codes.len(), ALL.len());
        assert!(ALL.iter().all(|why| super::super::falls_back(why.end())));
        assert_eq!(ALL[0].to_string(), "it gives way to the next reader: DVDCSS_NOT_OPENED, system error 13");
        assert_eq!(ALL[5].to_string(), "it gives way to the next reader: DVD_SECTOR_NOT_READ at sector 7");
    }

    #[test]
    fn it_reads_dvds_alone_and_is_always_ready() {
        let reader = DvdCss::new(Path::new("/synthetic/worker"));
        for (format, reads) in [(DiscFormat::Dvd, true), (DiscFormat::BluRay, false), (DiscFormat::Uhd, false), (DiscFormat::Unknown, false)] {
            assert_eq!((reader.reads(format), reader.image(format).is_some()), (reads, reads));
        }
        let check = reader.check();
        assert_eq!((check.kind, check.ready, check.missing, check.registration), (ReaderKind::DvdCss, true, ReaderMissing::None, None));
    }

    #[test]
    fn a_line_reads_back() {
        let lines = [Line::Working, Line::Copied { sectors: 1, of: 2 }, Line::Done, Line::Scratch { os: Some(28) }];
        for line in lines.into_iter().chain(ALL.map(|why| Line::GaveWay { why })) {
            assert_eq!(serde_json::from_str::<Line>(&serde_json::to_string(&line).unwrap()).unwrap(), line);
        }
    }

    #[test]
    fn other_arguments_are_left_for_the_worker() {
        let mut args = ["--version", "--state"].map(OsString::from).into_iter().peekable();
        assert!(main(&mut args).is_none());
        assert_eq!(args.collect::<Vec<_>>(), ["--version", "--state"]);
    }
}

#[cfg(all(test, unix))]
mod run_tests {
    use super::*;
    use crate::menu_clips::descrambled::stand::{FILES, discs};
    use crate::reader::test_support::{stand_in, target};
    use crate::reader::{EventReceiver, ListedFile};

    /// Run the adapter over a stand-in that prints `lines` after it did what
    /// `body` says, with the image to write as `$3`.
    async fn copy(name: &str, body: &str, lines: &[Line], status: i32, own: bool) -> (EventReceiver, Copied, PathBuf) {
        let lines: String = lines.iter().map(|line| serde_json::to_string(line).unwrap() + "\n").collect();
        let (dir, executable) = stand_in(name, &format!("{body}\nprintf '%s' '{lines}'\necho \"$1 $2 $3\" > \"$0.args\"\nexit {status}\n"));
        let mut listed = vec![ListedFile { path: "VIDEO_TS/VIDEO_TS.IFO".into(), length: 2048 }];
        listed.extend(FILES.map(|path| ListedFile { path: path.into(), length: 40 * 2048 }));
        let image = own.then(|| dir.join("kept.part"));
        let drive = DriveTarget { listed_bytes: 6400, listed, image, ..target() };
        let (tx, rx) = crate::reader::events();
        let copied = DvdCss::new(&executable).copy(&drive, &dir.join("tree"), tx, CancellationToken::new()).await;
        (rx, copied, dir)
    }

    #[tokio::test]
    async fn a_whole_image_is_taken_apart_into_the_disc_s_files() {
        let (clear, _) = discs();
        for own in [false, true] {
            let name = format!("dvdcss-done-{own}");
            let (source, _) = stand_in(&format!("{name}-source"), "");
            std::fs::write(source.join("disc.iso"), &clear).unwrap();
            let lines = [Line::Working, Line::Copied { sectors: 0, of: 2 }, Line::Copied { sectors: 1, of: 2 }, Line::Copied { sectors: 2, of: 2 }, Line::Done];
            let body = format!("cp '{}' \"$3\"", source.join("disc.iso").display());
            let (events, copied, dir) = copy(&name, &body, &lines, 0, own).await;
            assert_eq!((copied.end, copied.cause), (PassEnd::PassDone, None));
            assert_eq!(copied.files.len(), FILES.len() + 1);
            let image = if own { dir.join("kept.part") } else { dir.join("tree").join(IMAGE) };
            assert_eq!(
                std::fs::read_to_string(dir.join(format!("{name}.sh.args"))).unwrap().trim_end(),
                format!("{SUBCOMMAND} /dev/sr-synthetic-fixture {}", image.display())
            );
            assert!(!image.exists(), "its files are taken out of it");
            let at = clear.windows(4).position(|w| w == [0, 0, 1, 0xba]).unwrap();
            assert!(std::fs::read(dir.join("tree").join(FILES[0])).unwrap() == clear[at..at + 40 * 2048]);
            // The image is all but a sixty-fourth of the work.
            let progress = |bytes_done| ReaderEvent::Progress { bytes_done, bytes_total: 6400 };
            let sent = events.sent();
            assert_eq!(sent[..5], [ReaderEvent::Preparing, ReaderEvent::Preparing, progress(0), ReaderEvent::Preparing, progress(3150)]);
            assert_eq!((&sent[5], sent.last()), (&progress(6300), Some(&progress(6400))));
        }
    }

    #[tokio::test]
    async fn each_way_it_ends_is_typed() {
        let mut cases: Vec<_> = ALL_CAUSES.map(|why| (vec![Line::Working, Line::GaveWay { why }], 1, why.end(), Cause::GaveWay(why))).to_vec();
        let failed = PassEnd::PassReaderFailed;
        cases.extend([
            (vec![Line::Scratch { os: Some(libc::ENOSPC) }], 1, failed, Cause::Image(ImageFault::Scratch(io::ErrorKind::StorageFull))),
            (vec![Line::Done], 1, failed, Cause::Exited(Some(1))),
            (vec![Line::Working], 0, failed, Cause::NoEnd),
            (vec![Line::Done, Line::Working], 0, failed, Cause::Garbled),
            // It said it is whole, and there is no image.
            (vec![Line::Done], 0, failed, Cause::NoTree),
        ]);
        for (i, (lines, status, end, cause)) in cases.into_iter().enumerate() {
            let (_, copied, _) = copy(&format!("dvdcss-end-{i}"), "", &lines, status, false).await;
            assert_eq!((copied.end, copied.cause), (end, Some(cause)), "case {i}");
            assert!(copied.files.is_empty());
        }
        let (_, copied, _) = copy("dvdcss-garbled", "echo 'no line of ours'; echo 'the library said' >&2", &[Line::Done], 0, false).await;
        assert_eq!((copied.cause, copied.said.as_str()), (Some(Cause::Garbled), "the library said\n"));
    }

    const ALL_CAUSES: [GaveWay; 6] = [
        GaveWay::NotOpened { os: None },
        GaveWay::KeyNotFound { sector: 1 },
        GaveWay::StillScrambled { sector: 1 },
        GaveWay::KeyWrong { sector: 1 },
        GaveWay::NotPlaced,
        GaveWay::SectorNotRead { sector: 1, os: Some(5) },
    ];
}
