//! Parts of a Blu-ray's clips ([`scryer_transcode_link::clip_ranges`]), read
//! from the disc and decrypted by MakeMKV's own library, without the rest of
//! the disc.
//!
//! They are read as the menu's clips are ([`super::helper`]): by the worker's
//! executable, started again with [`SUBCOMMAND`] and the device, the disc's
//! fingerprint, a folder of its own and the library's candidate paths. What to
//! read is a file the worker put in that folder ([`LIST`]).
//!
//! Each part is written to a file of its own, named by its number, a few
//! hundred units at a time. A part that fails is removed and told of with its
//! cause, and the next one is read; what leaves nothing to go on with (the
//! library is gone, the scratch is full) ends all of it. How much was read is
//! told several times a second ([`SAY_EVERY`]), and at the end how long the
//! drive and the library took of it ([`Speed`]).
//!
//! The library has one call for one unit and none for more, and all of it is
//! on one thread: the drive waits while a piece is decrypted.
//!
//! # Time
//!
//! All bounds are far above what a working drive needs, for ending a read that
//! goes on costs more than waiting. In all [`time_for`]; before the first byte
//! [`PRE_COPY_STALL`], as for any reader; after it [`IMAGE_STALL`] without a
//! byte more, which is several tries of one bad sector.
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::Path;
use std::pin::Pin;
use std::process::ExitCode;
use std::time::Duration;

use scryer_transcode_command::MergedRange;
use scryer_transcode_link::clip_ranges::{RangeOutcome, RangeResult};
use scryer_transcode_link::menu_clips::SLOWEST_DRIVE;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{CLOSE_BOUND, IMAGE_STALL, STOP_BOUND};
use crate::reader::PRE_COPY_STALL;
use crate::reader::child::{Ran, Recording, run_asked_to_end};

/// The worker's hidden first argument that starts the helper.
pub const SUBCOMMAND: &str = "clip-ranges-helper";

/// The folder of the files, in the run's folder. Each one's name is its
/// number ([`RangeFile::index`]).
pub const RANGES_FOLDER: &str = "clip-ranges";

/// What is to be read, in that folder: [`RangeFile`]s as JSON.
const LIST: &str = "list.json";
/// The longest such list: [`scryer_transcode_command::MAX_CLIP_RANGES`] of
/// them take about a quarter of it.
#[cfg_attr(not(any(target_os = "linux", all(windows, target_pointer_width = "64"))), allow(dead_code, reason = "only the helper reads it"))]
const MAX_LIST: u64 = 4 << 20;

/// What a read has beside the time of its bytes: opening the disc and
/// closing it, and a drive that is slow to wake.
const FLOOR: Duration = Duration::from_secs(3600);
/// What each file has beside: a drive's longest seek, many times over.
const A_FILE: Duration = Duration::from_secs(10);

/// How often it is told how much was read.
#[cfg_attr(
    not(any(target_os = "linux", all(windows, target_pointer_width = "64"), all(any(test, feature = "optical-fake"), unix))),
    allow(dead_code, reason = "only the helper tells it")
)]
const SAY_EVERY: Duration = Duration::from_millis(500);

const DONE: &str = "CLIP_RANGES_DONE";
/// Before the bytes read so far.
const READ: &str = "CLIP_RANGES_READ ";
/// Before a [`RangeResult`] as JSON.
const FILE: &str = "CLIP_RANGE ";
/// Before a [`Speed`] as JSON.
const SPEED: &str = "CLIP_RANGES_SPEED ";

/// The longest a read of `files` files with `bytes` in all may take, however
/// slow the drive.
pub fn time_for(files: usize, bytes: u64) -> Duration {
    let files = A_FILE.saturating_mul(u32::try_from(files).unwrap_or(u32::MAX));
    FLOOR.saturating_add(files).saturating_add(Duration::from_secs(bytes / SLOWEST_DRIVE))
}

/// A file to be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RangeFile {
    /// Its place in [`scryer_transcode_command::RangeRead::merged`].
    pub index: u32,
    pub range: MergedRange,
}

/// Who hears of a read as it goes.
pub struct RangeEvents {
    /// The bytes read so far, of all files.
    pub read: watch::Sender<u64>,
    /// Each file once it is over: whole in the folder when it is vouched for.
    /// It needs room for all of them.
    pub files: mpsc::Sender<RangeResult>,
}

/// How fast it went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Speed {
    pub bytes: u64,
    /// From the first file's start to the last one's end, opening the library
    /// included.
    pub millis: u64,
    /// Of it, waiting for the drive.
    pub drive_millis: u64,
    /// Of it, decrypting.
    pub library_millis: u64,
}

impl std::fmt::Display for Speed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { bytes, millis, drive_millis, library_millis } = *self;
        // Bytes a millisecond are thousands a second.
        let rate = bytes as f64 / millis.max(1) as f64 / 1000.0;
        write!(f, "{bytes} bytes in {millis} ms, {rate:.1} MB/s; {drive_millis} ms of it for the drive, {library_millis} ms for the library")
    }
}

/// How a read ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangesEnd {
    /// What ended it before every file was tried; `None` when all were.
    pub ended: Option<RangeOutcome>,
    pub speed: Option<Speed>,
    /// The end of what the helper wrote to standard error, for the log only.
    pub said: String,
}

impl RangesEnd {
    pub(super) fn of(ended: RangeOutcome) -> Self {
        Self { ended: Some(ended), speed: None, said: String::new() }
    }
}

pub type RangesRead = Pin<Box<dyn Future<Output = RangesEnd> + Send>>;

/// What the helper tells, a line each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Told {
    Read(u64),
    File(RangeResult),
    Speed(Speed),
    /// It is over; what ended it early, if anything did.
    Ended(Option<RangeOutcome>),
}

/// What a line of its output says, if it says anything. The library may
/// write there too.
fn said(line: &str) -> Option<Told> {
    let line = line.trim_end_matches(['\r', '\n']);
    if line == DONE {
        return Some(Told::Ended(None));
    }
    if let Some(bytes) = line.strip_prefix(READ) {
        return bytes.parse().ok().map(Told::Read);
    }
    if let Some(json) = line.strip_prefix(FILE) {
        return serde_json::from_str(json).ok().map(Told::File);
    }
    if let Some(json) = line.strip_prefix(SPEED) {
        return serde_json::from_str(json).ok().map(Told::Speed);
    }
    RangeOutcome::ALL.iter().find(|end| !end.vouched() && end.code() == line).map(|end| Told::Ended(Some(end.clone())))
}

/// The line [`said`] reads `told` from.
#[cfg_attr(
    not(any(target_os = "linux", all(windows, target_pointer_width = "64"), test)),
    allow(dead_code, reason = "the helper runs on Linux and 64-bit Windows only")
)]
fn line(told: &Told) -> Option<String> {
    match told {
        Told::Read(bytes) => Some(format!("{READ}{bytes}")),
        // Its JSON is one line: a clip's name is all the text it has.
        Told::File(result) => serde_json::to_string(result).ok().map(|json| format!("{FILE}{json}")),
        Told::Speed(speed) => serde_json::to_string(speed).ok().map(|json| format!("{SPEED}{json}")),
        Told::Ended(None) => Some(DONE.to_owned()),
        Told::Ended(Some(end)) => Some(end.code().to_owned()),
    }
}

/// The outcome of a file, or of all of them, that could not be written.
fn unwritten(error: &std::io::Error) -> RangeOutcome {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded | ErrorKind::FileTooLarge => RangeOutcome::NoRoom,
        _ => RangeOutcome::NotWritten,
    }
}

/// The bounds of one read.
#[derive(Debug, Clone, Copy)]
pub(super) struct RangeTime {
    /// All of it.
    pub(super) bound: Duration,
    /// Until the first byte.
    pub(super) first: Duration,
    /// Without a byte more.
    pub(super) stall: Duration,
}

impl RangeTime {
    pub(super) fn of(files: &[RangeFile]) -> Self {
        let bytes = files.iter().map(|file| file.range.length).fold(0, u64::saturating_add);
        Self { bound: time_for(files.len(), bytes), first: PRE_COPY_STALL, stall: IMAGE_STALL }
    }
}

/// Run the helper as `cmd` within `time`. The `files` go to the folder
/// `into`, which is made for it.
pub(super) async fn read(
    cmd: tokio::process::Command,
    recording: Option<Recording>,
    time: RangeTime,
    into: &Path,
    files: Vec<RangeFile>,
    events: RangeEvents,
    cancel: &CancellationToken,
) -> RangesEnd {
    let Ok(list) = serde_json::to_vec(&files) else { return RangesEnd::of(RangeOutcome::HelperFailed) };
    let made = match tokio::fs::create_dir(into).await {
        Ok(()) => tokio::fs::write(into.join(LIST), list).await,
        Err(e) => Err(e),
    };
    if let Err(e) = made {
        return RangesEnd::of(unwritten(&e));
    }
    let mut left: HashMap<u32, MergedRange> = files.into_iter().map(|file| (file.index, file.range)).collect();
    let stop = cancel.child_token();
    let (told, mut ended) = watch::channel(None);
    let mut at = events.read.subscribe();
    let (mut speed, mut astray) = (None, false);
    let (ran, text) = {
        let running = run_asked_to_end(cmd, recording, Some(STOP_BOUND), &stop, |line| match said(line) {
            // Nothing after its end counts.
            Some(_) if told.borrow().is_some() => {}
            Some(Told::Read(bytes)) => {
                events.read.send_if_modified(|read| {
                    let more = bytes > *read;
                    *read = bytes.max(*read);
                    more
                });
            }
            Some(Told::File(result)) => {
                // Only of a file that was asked for, and once.
                let known = left.remove(&result.index).is_some_and(|range| result.is_of(&range));
                astray |= !known || events.files.try_send(result).is_err();
            }
            Some(Told::Speed(told)) => speed = Some(told),
            Some(Told::Ended(end)) => {
                told.send_replace(Some(end));
            }
            None => {}
        });
        tokio::pin!(running);
        let closing = async {
            let mut quiet = Instant::now() + time.first;
            let by = tokio::time::sleep(time.bound);
            tokio::pin!(by);
            loop {
                tokio::select! {
                    ended = async { ended.wait_for(Option::is_some).await.is_ok() } => {
                        if ended {
                            tokio::time::sleep(CLOSE_BOUND).await;
                        }
                        return;
                    }
                    more = at.changed() => {
                        if more.is_err() {
                            return;
                        }
                        quiet = Instant::now() + time.stall;
                    }
                    () = tokio::time::sleep_until(quiet) => return,
                    () = &mut by => return,
                }
            }
        };
        tokio::select! {
            ran = &mut running => ran,
            () = closing => {
                stop.cancel();
                running.await
            }
        }
    };
    let end = told.borrow().clone();
    let ended = match (end, ran) {
        _ if cancel.is_cancelled() => Some(RangeOutcome::Stopped),
        _ if astray => Some(RangeOutcome::HelperFailed),
        // It has told of each.
        (Some(None), _) if !left.is_empty() => Some(RangeOutcome::HelperFailed),
        (Some(end), _) => end,
        (None, Ran::Cancelled) => Some(RangeOutcome::TimedOut),
        (None, Ran::NotStarted | Ran::Overlong | Ran::Exited(_)) => Some(RangeOutcome::HelperFailed),
    };
    RangesEnd { ended, speed, said: text }
}

/// Run the helper with the arguments after [`SUBCOMMAND`].
pub fn main(args: impl Iterator<Item = OsString>) -> ExitCode {
    #[cfg(any(target_os = "linux", all(windows, target_pointer_width = "64")))]
    {
        use crate::decrypt::started;
        let (end, disc) = if started::own() { read_to_folder(args) } else { (Some(RangeOutcome::HelperFailed), None) };
        let code = if end.is_none() { ExitCode::SUCCESS } else { ExitCode::FAILURE };
        tell(&Told::Ended(end));
        // Closing the disc comes after it is said.
        drop(disc);
        started::end();
        code
    }
    #[cfg(not(any(target_os = "linux", all(windows, target_pointer_width = "64"))))]
    {
        drop(args);
        super::helper::say(RangeOutcome::LibraryMissing.code());
        ExitCode::FAILURE
    }
}

#[cfg(any(target_os = "linux", all(windows, target_pointer_width = "64")))]
fn tell(told: &Told) {
    if let Some(line) = line(told) {
        super::helper::say(&line);
    }
}

/// Read into the named folder, giving back what must still be closed.
#[cfg(any(target_os = "linux", all(windows, target_pointer_width = "64")))]
fn read_to_folder(mut args: impl Iterator<Item = OsString>) -> (Option<RangeOutcome>, Option<crate::decrypt::library::Mmbd>) {
    use std::io::Read;
    use std::path::PathBuf;

    use mediaprobe::DiscReader;

    use super::device;
    use crate::decrypt::library::Mmbd;

    let mut asked = || {
        let drive = PathBuf::from(args.next()?);
        let fingerprint = args.next()?.to_str().and_then(super::helper::from_hex)?;
        let into = PathBuf::from(args.next()?);
        let mut list = Vec::new();
        std::fs::File::open(into.join(LIST)).ok()?.take(MAX_LIST).read_to_end(&mut list).ok()?;
        let files: Vec<RangeFile> = serde_json::from_slice(&list).ok()?;
        Some((drive, fingerprint, into, files))
    };
    let Some((drive, fingerprint, into, files)) = asked() else { return (Some(RangeOutcome::HelperFailed), None) };
    let libraries: Vec<PathBuf> = args.map(PathBuf::from).collect();
    let disc = match device::open(&drive).and_then(|disc| DiscReader::open(disc, 0)) {
        Ok(disc) => disc,
        Err(e) => {
            eprintln!("the disc could not be opened: {:?}", crate::unread::io_fault(&e));
            return (Some(RangeOutcome::DriveReadError), None);
        }
    };
    let open = || Mmbd::open(&libraries, &drive).inspect_err(|fault| eprintln!("the library did not open the disc: {fault:?}"));
    // A stop ends the process.
    let out = Out { folder: &into, create: device::create, tell: &tell, stopped: &|| false };
    read_files(disc, fingerprint, &files, |disc| device::navigation(&drive, disc), open, &out)
}

#[cfg(any(target_os = "linux", all(windows, target_pointer_width = "64"), all(any(test, feature = "optical-fake"), unix)))]
pub(super) use reading::*;

#[cfg(any(target_os = "linux", all(windows, target_pointer_width = "64"), all(any(test, feature = "optical-fake"), unix)))]
mod reading {
    use std::cell::RefCell;
    use std::fs::File;
    use std::io::{self, Read, Seek, Write};
    use std::rc::Rc;
    use std::time::Instant;

    use mediaprobe::DiscReader;
    use scryer_transcode_link::messages::PassEnd;
    use scryer_transcode_link::navigation_fault::IoFault;

    use super::*;
    use crate::DiscFolder;
    use crate::decrypt::{Decrypting, Decryptor, OpenFault, RangeFault, UNIT};
    use crate::device_folder::Folder;
    use crate::navigation;
    use crate::unread::io_fault;

    /// How much is asked of the disc before a stop, the scratch and the time
    /// are looked at again: 1.5 MiB.
    const STEP: u64 = 256 * UNIT as u64;

    /// Where a read puts its files, and who hears of it.
    pub(crate) struct Out<'a> {
        pub(crate) folder: &'a Path,
        /// Makes a new file, to be written.
        pub(crate) create: fn(&Path) -> io::Result<File>,
        pub(crate) tell: &'a dyn Fn(&Told),
        pub(crate) stopped: &'a dyn Fn() -> bool,
    }

    /// Why a file was not read.
    struct Failed {
        outcome: RangeOutcome,
        at: Option<u64>,
        io: Option<IoFault>,
    }

    impl Failed {
        fn of(outcome: RangeOutcome) -> Self {
            Self { outcome, at: None, io: None }
        }

        fn unwritten(error: &io::Error) -> Self {
            Self { io: Some(io_fault(error)), ..Self::of(unwritten(error)) }
        }

        /// Whether no other file can be read either.
        fn ends_all(&self) -> bool {
            match self.outcome {
                RangeOutcome::DriveReadError | RangeOutcome::UnitNotDecrypted | RangeOutcome::SyncLost | RangeOutcome::NotOnDisc => false,
                RangeOutcome::VouchedByReader
                | RangeOutcome::LibraryEnded
                | RangeOutcome::LibraryMissing
                | RangeOutcome::DiscNotOpened
                | RangeOutcome::DiscChanged
                | RangeOutcome::NoRegistration
                | RangeOutcome::Stopped
                | RangeOutcome::TimedOut
                | RangeOutcome::NoRoom
                | RangeOutcome::NotWritten
                | RangeOutcome::HelperFailed
                | RangeOutcome::NotReached
                | RangeOutcome::Unknown(_) => true,
            }
        }
    }

    impl From<RangeFault> for Failed {
        fn from(fault: RangeFault) -> Self {
            match fault {
                RangeFault::NotOnDisc | RangeFault::NotWholeUnits => Self::of(RangeOutcome::NotOnDisc),
                RangeFault::DiscUnreadable(drive) => Self { outcome: RangeOutcome::DriveReadError, at: Some(drive.at), io: drive.io },
                RangeFault::Open(OpenFault::LibraryMissing) => Self::of(RangeOutcome::LibraryMissing),
                RangeFault::Open(OpenFault::NotOpened(_)) => Self::of(RangeOutcome::DiscNotOpened),
                RangeFault::DecryptFailed { at } => Self { at: Some(at), ..Self::of(RangeOutcome::UnitNotDecrypted) },
                RangeFault::SyncLost { at } => Self { at: Some(at), ..Self::of(RangeOutcome::SyncLost) },
                RangeFault::HelperEnded => Self::of(RangeOutcome::LibraryEnded),
            }
        }
    }

    /// The bytes read, and when that was last told.
    struct Count<'a> {
        bytes: u64,
        told: Option<Instant>,
        tell: &'a dyn Fn(&Told),
    }

    impl Count<'_> {
        fn more(&mut self, bytes: u64) {
            self.bytes += bytes;
            if self.told.is_none_or(|told| told.elapsed() >= SAY_EVERY) {
                self.say();
            }
        }

        fn say(&mut self) {
            (self.tell)(&Told::Read(self.bytes));
            self.told = Some(Instant::now());
        }
    }

    /// Read `files` of `disc`, which must be the one with this `fingerprint`,
    /// into the folder of `out`; what ended it before all were tried, and the
    /// opened decryptor, for the caller to close. `open` is called at most
    /// once. `navigation_of` is the folder the disc's navigation is taken from,
    /// as for the menu's clips.
    pub(crate) fn read_files<R: Read + Seek + 'static, F: DiscFolder, D: Decryptor>(
        disc: DiscReader<R>,
        fingerprint: [u8; 32],
        files: &[RangeFile],
        navigation_of: impl FnOnce(Folder<R>) -> F,
        open: impl FnMut() -> Result<D, OpenFault>,
        out: &Out<'_>,
    ) -> (Option<RangeOutcome>, Option<D>) {
        let disc = Rc::new(RefCell::new(disc));
        let frame = match navigation::encode(&navigation_of(Folder(disc.clone())), Some(fingerprint), out.stopped) {
            Ok(frame) => frame,
            Err(unread) => {
                let outcome = match unread.end {
                    PassEnd::PassDiscChanged => RangeOutcome::DiscChanged,
                    PassEnd::PassCancelled => RangeOutcome::Stopped,
                    _ => RangeOutcome::DriveReadError,
                };
                return (Some(outcome), None);
            }
        };
        let Ok(navigation) = navigation::decode(&frame) else { return (Some(RangeOutcome::DriveReadError), None) };
        let streams = navigation.entries.iter().filter(|entry| scryer_transcode_command::disc_stream_file(&entry.path));
        let listed: HashMap<String, (String, u64)> = streams.map(|entry| (entry.path.to_ascii_uppercase(), (entry.path.clone(), entry.length))).collect();
        let mut disc = Decrypting::new(disc, listed.values().cloned().collect(), open);
        let (mut count, started) = (Count { bytes: 0, told: None, tell: out.tell }, Instant::now());
        let mut ended = None;
        for RangeFile { index, range } in files {
            let at = out.folder.join(index.to_string());
            let mut result = RangeResult::new(*index, range, RangeOutcome::VouchedByReader);
            // The clip by the name the disc has it by.
            let read = match listed.get(&range.path.to_ascii_uppercase()) {
                Some((path, _)) => copy(&mut disc, path, range, &at, &mut count, out),
                None => Err(Failed::of(RangeOutcome::NotOnDisc)),
            };
            if let Err(failed) = read {
                if failed.ends_all() {
                    ended = Some(failed.outcome.clone());
                }
                (result.outcome, result.at, result.io) = (failed.outcome, failed.at, failed.io);
            }
            (out.tell)(&Told::File(result));
            if ended.is_some() {
                break;
            }
        }
        count.say();
        let (spent, millis) = (disc.spent(), |time: Duration| u64::try_from(time.as_millis()).unwrap_or(u64::MAX));
        (out.tell)(&Told::Speed(Speed {
            bytes: count.bytes,
            millis: millis(started.elapsed()),
            drive_millis: millis(spent.drive),
            library_millis: millis(spent.library),
        }));
        (ended, disc.into_decryptor())
    }

    /// Write `range` of the clip the disc has as `path` to a new file `to`.
    /// There is none after a failure.
    fn copy<R: Read + Seek, D: Decryptor, O: FnMut() -> Result<D, OpenFault>>(
        disc: &mut Decrypting<R, D, O>,
        path: &str,
        range: &MergedRange,
        to: &Path,
        count: &mut Count<'_>,
        out: &Out<'_>,
    ) -> Result<(), Failed> {
        let end = range.offset.checked_add(range.length).ok_or(Failed::of(RangeOutcome::NotOnDisc))?;
        let mut file = (out.create)(to).map_err(|e| Failed::unwritten(&e))?;
        let mut read = || {
            let mut at = range.offset;
            while at < end {
                if (out.stopped)() {
                    return Err(Failed::of(RangeOutcome::Stopped));
                }
                let next = end.min(at.saturating_add(STEP));
                let mut written = Ok(());
                disc.range(path, at..next, |piece| {
                    if written.is_ok() {
                        written = file.write_all(piece);
                        count.more(piece.len() as u64);
                    }
                })?;
                written.map_err(|e| Failed { at: Some(at), ..Failed::unwritten(&e) })?;
                at = next;
            }
            Ok(())
        };
        let read = read();
        drop(file);
        if read.is_err() {
            // Its own, made above. What cannot be removed goes with the run's
            // folder.
            let _ = std::fs::remove_file(to);
        }
        read
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::fs::File;
    use std::io::{self, Cursor};
    use std::ops::Range;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use mediaprobe::DiscReader;
    use scryer_transcode_command::{ClipRange, RangeRead};
    use scryer_transcode_link::navigation_fault::IoFaultKind;

    use super::*;
    use crate::decrypt::{Decryptor, OpenFault, UNIT};
    use crate::device_folder::Folder;
    use crate::iso_fixture::iso;
    use crate::menu_fixture::{TITLE_UNITS, numbered_clip, titles_disc};
    use crate::navigation;

    const U: u64 = UNIT as u64;
    const CLIP: &str = "BDMV/STREAM/00020.m2ts";
    const OTHER: &str = "BDMV/STREAM/00021.m2ts";
    const CLIP_UNITS: usize = 720 * TITLE_UNITS;

    /// Clear clips, but for what each field breaks at a unit of clip 20.
    #[derive(Clone, Default)]
    struct Stand {
        refuses: Option<u64>,
        zeroes: Option<u64>,
        ends: Option<u64>,
        ended: bool,
        given: Rc<RefCell<Vec<(u32, u64)>>>,
    }

    impl Decryptor for Stand {
        fn decrypt(&mut self, clip: u32, offset: u64, unit: &mut [u8; UNIT]) -> bool {
            self.given.borrow_mut().push((clip, offset / U));
            let at = |broken: Option<u64>| clip == 20 && broken == Some(offset / U);
            if at(self.zeroes) {
                unit.fill(0);
            }
            self.ended |= at(self.ends);
            !at(self.refuses)
        }

        fn alive(&mut self) -> bool {
            !self.ended
        }
    }

    struct Into(PathBuf);

    impl Into {
        fn new() -> Self {
            static MADE: AtomicU32 = AtomicU32::new(0);
            let at = std::env::temp_dir().join(format!("scryer-txc-ranges-{}-{}", std::process::id(), MADE.fetch_add(1, Ordering::Relaxed)));
            let _ = std::fs::remove_dir_all(&at);
            std::fs::create_dir(&at).unwrap();
            std::fs::write(at.join("neighbour"), b"kept").unwrap();
            Self(at)
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<_> = std::fs::read_dir(&self.0).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
            names.sort();
            names
        }
    }

    impl Drop for Into {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn create(path: &Path) -> io::Result<File> {
        std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(path)
    }

    /// The request for the bytes `of` of a clip.
    fn part(path: &str, of: Range<u64>) -> ClipRange {
        ClipRange { path: path.into(), clip_length: CLIP_UNITS as u64 * U, offset: of.start, length: of.end - of.start }
    }

    fn files(parts: Vec<ClipRange>) -> Vec<RangeFile> {
        let merged = RangeRead { ranges: parts }.merged().unwrap();
        (0..).zip(merged).map(|(index, range)| RangeFile { index, range }).collect()
    }

    struct Came {
        ended: Option<RangeOutcome>,
        told: Vec<Told>,
        given: Vec<(u32, u64)>,
        into: Into,
    }

    impl Came {
        fn results(&self) -> Vec<(RangeOutcome, Option<u64>)> {
            let results = self.told.iter().filter_map(|told| match told {
                Told::File(result) => Some((result.outcome.clone(), result.at)),
                Told::Read(_) | Told::Speed(_) | Told::Ended(_) => None,
            });
            results.collect()
        }
    }

    fn read_with(files: &[RangeFile], open: Result<Stand, OpenFault>, create: fn(&Path) -> io::Result<File>, stopped: &dyn Fn() -> bool) -> Came {
        let image = iso(&titles_disc());
        let disc = || DiscReader::open(Cursor::new(image.clone()), 0).unwrap();
        let frame = navigation::encode(&Folder(Rc::new(RefCell::new(disc()))), None, &|| false).unwrap();
        let fingerprint = navigation::decode(&frame).unwrap().fingerprint;
        let (into, told) = (Into::new(), RefCell::new(Vec::new()));
        let tell = |line: &Told| told.borrow_mut().push(line.clone());
        let given = open.as_ref().map(|stand| stand.given.clone()).unwrap_or_default();
        let (ended, _) = read_files(disc(), fingerprint, files, |disc| disc, || open.clone(), &Out { folder: &into.0, create, tell: &tell, stopped });
        let given = given.borrow().clone();
        Came { ended, told: told.into_inner(), given, into }
    }

    fn read(files: &[RangeFile], stand: Stand) -> Came {
        read_with(files, Ok(stand), create, &|| false)
    }

    #[test]
    fn one_play_item_reads_the_units_it_lies_in_and_no_other() {
        let files = files(vec![part(CLIP, 300 * U + 192..305 * U + 7)]);
        let came = read(&files, Stand::default());
        assert_eq!(came.ended, None);
        assert_eq!(came.results(), [(RangeOutcome::VouchedByReader, None)]);
        assert_eq!(came.given, (300..306).map(|unit| (20, unit)).collect::<Vec<_>>());
        let bytes = std::fs::read(came.into.0.join("0")).unwrap();
        let clip = numbered_clip(CLIP_UNITS);
        assert_eq!(bytes, clip[300 * UNIT..306 * UNIT]);
        // The item's first byte, by the mapping both ends go by.
        let at = files[0].range.position(CLIP, 300 * U + 192).unwrap() as usize;
        assert_eq!(bytes[at..at + 192], clip[300 * UNIT + 192..300 * UNIT + 384]);
        let read = came.told.iter().filter_map(|told| if let Told::Read(bytes) = told { Some(*bytes) } else { None });
        assert_eq!(read.last(), Some(6 * U));
        assert!(matches!(came.told.last(), Some(Told::Speed(speed)) if speed.bytes == 6 * U));
    }

    #[test]
    fn neighbouring_episodes_share_a_file_and_no_unit_is_read_twice() {
        let files = files(vec![part(CLIP, 10 * U..15 * U + 100), part(CLIP, 15 * U + 100..700 * U), part(OTHER, 0..1)]);
        assert_eq!(files.len(), 2);
        let came = read(&files, Stand::default());
        assert_eq!(came.results(), [(RangeOutcome::VouchedByReader, None), (RangeOutcome::VouchedByReader, None)]);
        assert_eq!(came.given, (10..700).map(|unit| (20, unit)).chain([(21, 0)]).collect::<Vec<_>>());
        assert_eq!(std::fs::read(came.into.0.join("0")).unwrap(), numbered_clip(CLIP_UNITS)[10 * UNIT..700 * UNIT]);
    }

    #[test]
    fn a_failed_unit_costs_its_own_file_and_the_others_are_read() {
        let files = files(vec![part(CLIP, 0..400 * U), part(CLIP, 500 * U..501 * U), part(OTHER, 0..U)]);
        let vouched = || (RangeOutcome::VouchedByReader, None);
        for (stand, outcome) in [
            (Stand { refuses: Some(300), ..Stand::default() }, RangeOutcome::UnitNotDecrypted),
            (Stand { zeroes: Some(300), ..Stand::default() }, RangeOutcome::SyncLost),
        ] {
            let came = read(&files, stand);
            assert_eq!(came.ended, None);
            assert_eq!(came.results(), [(outcome, Some(300 * U)), vouched(), vouched()]);
            assert_eq!(came.into.names(), ["1", "2", "neighbour"]);
        }
    }

    #[test]
    fn what_leaves_nothing_to_read_with_ends_all_of_it() {
        let files = files(vec![part(CLIP, 0..U), part(CLIP, 500 * U..501 * U), part(OTHER, 0..U)]);
        let ends = |came: Came, outcome: RangeOutcome, before: usize| {
            assert_eq!(came.ended, Some(outcome.clone()));
            let mut expected = vec![RangeOutcome::VouchedByReader; before];
            expected.push(outcome);
            assert_eq!(came.results().into_iter().map(|(outcome, _)| outcome).collect::<Vec<_>>(), expected);
            let names: Vec<String> = (0..before).map(|n| n.to_string()).chain(["neighbour".into()]).collect();
            assert_eq!(came.into.names(), names);
        };
        // Its units came back as if they were good.
        ends(read(&files, Stand { ends: Some(500), ..Stand::default() }), RangeOutcome::LibraryEnded, 1);
        ends(read_with(&files, Err(OpenFault::LibraryMissing), create, &|| false), RangeOutcome::LibraryMissing, 0);
        ends(read_with(&files, Err(OpenFault::NotOpened(None)), create, &|| false), RangeOutcome::DiscNotOpened, 0);
        let full = |path: &Path| if path.ends_with("1") { Err(io::ErrorKind::StorageFull.into()) } else { create(path) };
        ends(read_with(&files, Ok(Stand::default()), full, &|| false), RangeOutcome::NoRoom, 1);
        let denied = |_: &Path| Err(io::ErrorKind::PermissionDenied.into());
        ends(read_with(&files, Ok(Stand::default()), denied, &|| false), RangeOutcome::NotWritten, 0);
    }

    #[test]
    fn a_stop_ends_a_file_in_its_middle() {
        let looks = Cell::new(0);
        // The disc's own files are looked at first.
        let stopped = || {
            looks.set(looks.get() + 1);
            looks.get() > 1000
        };
        let files = files(vec![part(CLIP, 0..CLIP_UNITS as u64 * U)]);
        let quiet = read_with(&files, Ok(Stand::default()), create, &stopped);
        assert_eq!(quiet.ended, None, "1000 looks are enough for all of it");
        let before = looks.get();
        looks.set(1001 - before + 1);
        let came = read_with(&files, Ok(Stand::default()), create, &stopped);
        assert_eq!(came.ended, Some(RangeOutcome::Stopped));
        assert_eq!(came.into.names(), ["neighbour"]);
        assert!(!came.given.is_empty());
    }

    #[test]
    fn another_disc_and_a_clip_it_does_not_have_are_not_read() {
        let file = |path: &str| RangeFile { index: 0, range: MergedRange { path: path.into(), offset: 0, length: U } };
        let came = read(&[file("BDMV/STREAM/00077.m2ts")], Stand::default());
        assert_eq!((came.ended.clone(), came.results()), (None, vec![(RangeOutcome::NotOnDisc, None)]));
        let past = RangeFile { index: 0, range: MergedRange { path: CLIP.into(), offset: CLIP_UNITS as u64 * U, length: U } };
        assert_eq!(read(&[past], Stand::default()).results(), [(RangeOutcome::NotOnDisc, None)]);

        let (into, image) = (Into::new(), iso(&titles_disc()));
        let disc = DiscReader::open(Cursor::new(image), 0).unwrap();
        let out = Out { folder: &into.0, create, tell: &|_| panic!("nothing was read"), stopped: &|| false };
        let (ended, _) = read_files(disc, [7; 32], &[file(CLIP)], |disc| disc, || Ok(Stand::default()), &out);
        assert_eq!(ended, Some(RangeOutcome::DiscChanged));
    }

    #[test]
    fn what_the_helper_tells_is_read_back() {
        let range = MergedRange { path: CLIP.into(), offset: U, length: U };
        let mut failed = RangeResult::new(3, &range, RangeOutcome::DriveReadError);
        (failed.at, failed.io) = (Some(U), Some(crate::unread::io_fault(&io::ErrorKind::TimedOut.into())));
        assert_ne!(failed.io.as_ref().map(|io| &io.kind), Some(&IoFaultKind::Unknown));
        let mut lines = vec![
            Told::Read(7),
            Told::File(failed),
            Told::File(RangeResult::new(0, &range, RangeOutcome::VouchedByReader)),
            Told::Speed(Speed { bytes: 6144, millis: 3, drive_millis: 2, library_millis: 1 }),
            Told::Ended(None),
        ];
        lines.extend(RangeOutcome::ALL.iter().filter(|end| !end.vouched()).map(|end| Told::Ended(Some(end.clone()))));
        for told in lines {
            assert_eq!(said(&line(&told).unwrap()), Some(told));
        }
        // That a file is good is said of the file only.
        for noise in ["RANGE_VOUCHED_BY_READER", "RANGE_LATER", "CLIP_RANGES_READ -1", "CLIP_RANGE {}", ""] {
            assert_eq!(said(noise), None, "{noise}");
        }
    }

    #[test]
    fn a_read_has_time_for_its_bytes() {
        assert_eq!(time_for(0, 0), Duration::from_secs(3600));
        assert_eq!(time_for(6, SLOWEST_DRIVE * 100), Duration::from_secs(3600 + 60 + 100));
        assert!(time_for(usize::MAX, u64::MAX) > Duration::from_secs(u64::MAX / SLOWEST_DRIVE));
        let speed = Speed { bytes: 36_000_000, millis: 2000, drive_millis: 1500, library_millis: 400 };
        assert_eq!(speed.to_string(), "36000000 bytes in 2000 ms, 18.0 MB/s; 1500 ms of it for the drive, 400 ms for the library");
    }
}
