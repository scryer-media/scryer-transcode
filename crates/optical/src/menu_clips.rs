//! The files a disc's menu is drawn from, decrypted straight from the disc
//! before a read has copied them, for the worker to draw the menu from
//! ([`scryer_transcode_link::menu_clips`]).
//!
//! A Blu-ray's clips are decrypted through MakeMKV's own library. The
//! library knows no DVD, whose menu files are often not scrambled at all and
//! are then read as they are. A scrambled one is read through libdvdcss
//! (`descrambled`), which is compiled into the program: it needs neither
//! MakeMKV nor a registration. Where that fails, the file is taken from
//! MakeMKV's image of the disc, the one a read makes: it is written from the
//! disc's start, so it is stopped as soon as it holds the last of them
//! ([`MakeMkv::start_of_image`]) and thrown away after the menu is out.
//! MakeMKV has no argument for how much to write: [`MAX_IMAGE`], the room and
//! the time are checked here. A slow drive may take well over an hour for it,
//! so it has time by its length ([`FetchTime`]), it is stopped before that when
//! it no longer grows ([`IMAGE_STALL`]), and each step of it is told as it
//! happens ([`ImageStep`]).
//!
//! The library starts `makemkvcon` itself and opening the disc can hang, so
//! none of it runs in the worker: another program, the worker's executable
//! started again or, on Linux, one beside it ([`program`]), is started as
//! [`helper`] ([`helper::SUBCOMMAND`]) in a process tree of its own, stopped
//! when its time is up ([`FetchTime`]) and on a stop, and killed when it does
//! not end by itself or the fetch is dropped. The
//! helper opens the device, checks the disc is the one named, finds which
//! clips the menu opens in the language it is to be drawn in
//! ([`crate::menu`]) and loads the library
//! (`crate::decrypt`) only for the first of them, so a disc without such a menu
//! never starts it, and neither does a DVD.
//!
//! The files are streamed into [`CLIPS_FOLDER`] in the run's own folder, a
//! piece at a time, and only their names, lengths and digests come back over
//! the helper's output ([`FetchedClip`]). What a fetch that failed left there
//! is removed at its end, and all of it with the run's folder.
//!
//! Beside a Blu-ray's clips it brings the files its Java menu is run from
//! ([`JavaFiles`]), when it has one, for the worker to run it. The disc has
//! them unscrambled, so they are read as they are: they need neither the
//! library nor a registration, and come whatever became of the clips.
//!
//! After it, and whatever became of it, the same way brings the pieces of the
//! disc's titles that its early previews are made from ([`samples`]), and,
//! for a pass of its own, the parts of clips the chosen titles play
//! ([`ranges`]): those are files of a read, and vouched for by the library.
//!
//! What it fetches for a menu has the bytes a backup of the disc has, and is still
//! never one of a read's files: there is no read yet to give it to, a long
//! clip is cut to its start, and a read's files are only what its own
//! reader wrote and its end verified.
use std::collections::HashSet;
use std::ffi::OsString;
use std::future::Future;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use scryer_transcode_link::checkin::Registration;
use scryer_transcode_link::clip_ranges::RangeOutcome;
use scryer_transcode_link::early_previews::{EarlyPreviewFault, PREVIEWS_BOUND};
use scryer_transcode_link::menu_clips::{FETCH_BOUND, FETCH_STEP_BOUND, MAX_CLIPS, MAX_MENU_FILES_BYTES, MenuClipsFault, SLOWEST_DRIVE};
use scryer_transcode_link::menu_pages::{DiscLanguage, MenuPagesFault, NoPage};
use scryer_transcode_link::messages::PassEnd;
use scryer_transcode_link::navigation_fault::NavigationFault;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::java_files::JavaFiles;
use crate::reader::DriveTarget;
use crate::reader::child::{Ran, Recording, reader_command, run_asked_to_end};
use crate::reader::makemkv::{ImageRun, MakeMkv};

pub(crate) mod descrambled;
pub(crate) mod device;
pub mod helper;
pub mod program;
pub mod ranges;
pub mod samples;

use program::Program;
use ranges::{RANGES_FOLDER, RangeEvents, RangeFile, RangeTime, RangesEnd, RangesRead};
use samples::{SAMPLES_FOLDER, Sampled, SamplesEnd, Sampling, sampled};

/// Whether this system has the helper's own needs of it ([`device`],
/// [`crate::decrypt::started`]): every one MakeMKV is built for does.
const SUPPORTED: bool = cfg!(any(target_os = "linux", target_os = "macos", all(windows, target_pointer_width = "64")));

/// What differs from system to system in how MakeMKV is installed. Nothing
/// else about it does here.
struct Install {
    /// The library's file name.
    library: &'static str,
    /// The library's folder, from the one `makemkvcon` is in.
    folder: &'static str,
    /// The library by name alone, where the system's loader has folders of
    /// its own a package may have put it in.
    searched: &'static [&'static str],
    /// The system's programs, on the search path beside `makemkvcon`.
    programs: &'static [&'static str],
}

impl Install {
    const LINUX: Self = Self { library: "libmmbd.so.0", folder: "../lib", searched: &["libmmbd.so.0"], programs: &["/usr/bin", "/bin"] };
    /// The app bundle: `Contents/MacOS` and `Contents/lib`.
    const MACOS: Self = Self { library: "libmmbd_new.dylib", folder: "../lib", searched: &[], programs: &["/usr/bin", "/bin"] };
    const WINDOWS: Self = Self { library: "libmmbd64.dll", folder: "", searched: &[], programs: &[] };
    /// This system's.
    const HERE: Self = if cfg!(windows) {
        Self::WINDOWS
    } else if cfg!(target_os = "macos") {
        Self::MACOS
    } else {
        Self::LINUX
    };

    /// Where the library may be, by where its `makemkvcon` is: from the
    /// folder that is in, and from the one a link to it leads to, as a
    /// package manager makes. Only from a full path, and none where the
    /// library could not be told the program ([`MAX_PROGRAM_PATH`]).
    fn libraries(&self, makemkvcon: &Path) -> Vec<PathBuf> {
        if makemkvcon.as_os_str().len() > MAX_PROGRAM_PATH {
            return vec![];
        }
        let folder = makemkvcon.parent().filter(|folder| folder.is_absolute());
        let real = |path: &Path| std::fs::canonicalize(path).ok();
        let linked = folder.and_then(|folder| real(makemkvcon).filter(|program| program.parent() != real(folder).as_deref()));
        let linked = linked.as_deref().and_then(Path::parent);
        let beside = folder.into_iter().chain(linked).map(|folder| folder.join(self.folder).join(self.library));
        beside.chain(self.searched.iter().map(PathBuf::from)).collect()
    }
}

/// The variable MakeMKV's library takes the path of the `makemkvcon` it
/// starts from.
const MAKEMKVCON: &str = "MAKEMKVCON";

/// The longest path given in [`MAKEMKVCON`]: the library copies it to a
/// place of about a kilobyte without looking at its length.
const MAX_PROGRAM_PATH: usize = 1000;

/// How long an image may stay as long as it is before it is given up. A drive
/// tries a bad sector for up to a minute or so, and MakeMKV asks for it again
/// a few times; the disc is opened within it too, before there is any image.
pub(crate) const IMAGE_STALL: Duration = Duration::from_secs(10 * 60);

/// How long the helper may take to close the disc once it has said how the
/// fetch ended.
const CLOSE_BOUND: Duration = Duration::from_secs(10);

/// How long a stopped helper may take to end what the library started and
/// itself, before it is killed.
const STOP_BOUND: Duration = Duration::from_secs(8);

/// The folder of the fetched files, in the run's folder. Each file's name is
/// its number ([`FetchedClip::file`]).
const CLIPS_FOLDER: &str = "menu-clips";

/// The helper's copy of the Java menu's files, beside that one.
const JAVA_FILE: &str = "menu-java-files";

/// The helper's argument for a menu in no language of its own.
const ANY_LANGUAGE: &str = "-";

/// The start of a DVD's image, in the run's folder.
const IMAGE_FILE: &str = "menu-image";

/// The furthest into a DVD a scrambled menu may reach to be decrypted ahead
/// of the read: more than a DVD of two layers holds.
const MAX_IMAGE: u64 = MAX_MENU_FILES_BYTES;

/// The time of one fetch.
#[derive(Debug, Clone, Copy)]
struct FetchTime {
    /// What each step has beside its bytes.
    floor: Duration,
    /// When all of it is over.
    by: Instant,
}

impl FetchTime {
    /// From now on.
    fn start(floor: Duration) -> Self {
        Self { floor, by: Instant::now() + FETCH_BOUND }
    }

    /// When a step that began at `from` and reads `bytes` has to be done.
    fn until(self, from: Instant, bytes: u64) -> Instant {
        (from + self.floor + Duration::from_secs(bytes.min(MAX_IMAGE) / SLOWEST_DRIVE)).min(self.by)
    }
}

/// Why a fetch brought nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchEnd {
    Fault(MenuClipsFault),
    /// The pass itself ended: a stop.
    Pass(PassEnd),
}

/// A file that was fetched, as the helper tells of it: one line of JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FetchedClip {
    /// Its name in the folder it was fetched into.
    pub file: u32,
    /// As the disc's navigation lists it.
    pub path: String,
    /// Its length on the disc.
    pub listed: u64,
    /// How much of its start was fetched: none of a DVD's file that the menu
    /// opens and that shows no page.
    pub length: u64,
    /// The BLAKE3 of those bytes.
    pub blake3: [u8; 32],
    /// How many of them came from MakeMKV's decrypted image of the disc, and
    /// not from the disc.
    pub from_image: u64,
    pub millis: u64,
}

/// A fetched file in the run's folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipFile {
    pub clip: FetchedClip,
    /// Where it is.
    pub at: PathBuf,
}

/// What a fetch is for.
#[derive(Clone)]
pub struct Wanted {
    /// The disc's, from its navigation.
    pub fingerprint: [u8; 32],
    /// The language a DVD's menu is to be drawn in: another one's may be in
    /// other files.
    pub language: Option<DiscLanguage>,
    /// Hears of a decrypted image, if one has to be written. It is called on
    /// the runtime and must not wait.
    pub image: Arc<dyn Fn(ImageStep) + Send + Sync>,
    /// Leave a decrypted image that was made in the run's folder, for
    /// [`MenuClipFetcher::sample`]. It goes with the folder.
    pub keep_image: bool,
}

/// How MakeMKV's decrypted image of a DVD's start comes along.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageStep {
    /// It is asked for, of `need` bytes, because `file` is scrambled and ends
    /// there.
    Started { need: u64, file: Option<String> },
    /// This much of it is written, told several times a second.
    Written { bytes: u64, need: u64 },
    /// It is over.
    Ended { bytes: u64, need: u64, took: Duration, exit: ImageExit },
}

/// How MakeMKV's writing of an image ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageExit {
    /// It was stopped once the image held what is needed.
    Enough,
    /// It ended by itself, with this status where it has one.
    Exited(Option<i32>),
    /// It could not be started.
    NotStarted,
    /// It did not name the drive.
    NoDrive,
    /// It wrote a line longer than any it has.
    Overlong,
    /// The pass was stopped.
    Cancelled,
    /// It was stopped with its time up.
    TimedOut,
    /// It was stopped after [`IMAGE_STALL`] without a byte more.
    Stalled,
}

impl std::fmt::Display for ImageExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Enough => f.write_str("stopped with enough of it"),
            Self::Exited(Some(status)) => write!(f, "exit status {status}"),
            Self::Exited(None) => f.write_str("ended by a signal"),
            Self::NotStarted => f.write_str("not started"),
            Self::NoDrive => f.write_str("no such drive for it"),
            Self::Overlong => f.write_str("stopped for a line too long"),
            Self::Cancelled => f.write_str("stopped with the pass"),
            Self::TimedOut => f.write_str("stopped with its time up"),
            Self::Stalled => f.write_str("stopped for not growing"),
        }
    }
}

/// Where a fetch may write.
#[derive(Debug, Clone)]
pub struct Scratch {
    /// The run's own folder.
    pub dir: PathBuf,
    /// The most bytes it may put there.
    pub room: u64,
}

/// The room a fetch lacked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoRoom {
    /// The bytes it needs, as far as was known.
    pub need: u64,
    /// The bytes it had.
    pub free: u64,
}

/// What was told of a fetch, beside how it ended.
#[derive(Debug, Default)]
pub struct Told {
    /// With a fault: what failed, where it was in a look at the disc. With
    /// one met after the helper had asked for a decrypted image, what made
    /// it ask.
    pub fault: Option<NavigationFault>,
    /// The status the helper exited with, when it ended without saying how.
    pub exit: Option<i32>,
    /// With [`MenuClipsFault::NoRoom`]: how much is missing.
    pub room: Option<NoRoom>,
    /// Each file fetched, at most [`MAX_CLIPS`].
    pub clips: Vec<FetchedClip>,
}

/// How a fetch ended.
#[derive(Debug)]
pub struct Fetched {
    /// The files, in the run's folder and whole.
    pub result: Result<Vec<ClipFile>, FetchEnd>,
    /// The files the disc's Java menu is run from, or why they were not
    /// read, however the clips ended. `None` when the disc is not known to
    /// have such a menu.
    pub java: Option<Result<JavaFiles, NoPage>>,
    /// What was told of it on the way.
    pub told: Told,
    /// The end of what the helper wrote to standard error, for the log only.
    pub said: String,
}

impl Fetched {
    fn ended(end: FetchEnd) -> Self {
        Self { result: Err(end), java: None, told: Told::default(), said: String::new() }
    }

    fn fault(fault: MenuClipsFault) -> Self {
        Self::ended(FetchEnd::Fault(fault))
    }
}

pub type Fetch = Pin<Box<dyn Future<Output = Fetched> + Send>>;

/// Fetches the menu clips of the disc in a drive.
pub trait MenuClipFetcher: Send + Sync {
    /// Ends within [`FETCH_BOUND`] and what stopping takes, and soon after
    /// `cancel`.
    fn fetch(&self, drive: &DriveTarget, wanted: Wanted, scratch: Scratch, cancel: CancellationToken) -> Fetch;

    /// Read the samples of the titles of the disc with this `fingerprint`,
    /// telling of each through `found` as it comes. It ends within
    /// [`PREVIEWS_BOUND`] and what stopping takes, and soon after `cancel`;
    /// `found` is dropped then. `scratch` is the folder a fetch had before it,
    /// if there was one.
    fn sample(&self, drive: &DriveTarget, fingerprint: [u8; 32], scratch: Scratch, found: mpsc::Sender<Sampled>, cancel: CancellationToken) -> Sampling;

    /// Whether this can read parts of clips: MakeMKV's library is here and
    /// may be used.
    fn reads_ranges(&self) -> bool;

    /// Read `files` of the disc with this `fingerprint` into
    /// [`RANGES_FOLDER`] in `scratch`, telling of each through `events`. It ends
    /// within [`ranges::time_for`] them and what stopping takes, and soon after
    /// `cancel`; `events` is dropped then.
    fn read_ranges(
        &self,
        drive: &DriveTarget,
        fingerprint: [u8; 32],
        files: Vec<RangeFile>,
        scratch: Scratch,
        events: RangeEvents,
        cancel: CancellationToken,
    ) -> RangesRead;
}

/// [`MenuClipFetcher`] with the installed MakeMKV and the helper.
#[derive(Clone)]
pub struct LibraryFetcher {
    makemkv: Arc<MakeMkv>,
    /// The program that loads the library.
    program: PathBuf,
}

impl MenuClipFetcher for LibraryFetcher {
    fn fetch(&self, drive: &DriveTarget, wanted: Wanted, scratch: Scratch, cancel: CancellationToken) -> Fetch {
        self.fetch_on(SUPPORTED, FETCH_STEP_BOUND, drive, wanted, scratch, cancel)
    }

    fn sample(&self, drive: &DriveTarget, fingerprint: [u8; 32], scratch: Scratch, found: mpsc::Sender<Sampled>, cancel: CancellationToken) -> Sampling {
        self.sample_on(SUPPORTED, PREVIEWS_BOUND, drive, fingerprint, scratch, (found, cancel))
    }

    fn reads_ranges(&self) -> bool {
        self.reads_ranges_on(SUPPORTED)
    }

    fn read_ranges(
        &self,
        drive: &DriveTarget,
        fingerprint: [u8; 32],
        files: Vec<RangeFile>,
        scratch: Scratch,
        events: RangeEvents,
        cancel: CancellationToken,
    ) -> RangesRead {
        self.read_ranges_on(SUPPORTED, RangeTime::of(&files), drive, fingerprint, (files, scratch), (events, cancel))
    }
}

impl LibraryFetcher {
    /// With this system's helper, by `worker`, the running worker's
    /// executable ([`Program`]).
    pub fn beside(worker: &Path, makemkv: Arc<MakeMkv>) -> Self {
        Self { makemkv, program: Program::HERE.path(worker) }
    }

    /// The folder of the installed MakeMKV's programs, the library's paths to
    /// offer the helper, whether there is a registration, and the helper's
    /// environment: the home a read would run with.
    fn installed(&self) -> (Vec<PathBuf>, bool, Vec<(&'static str, PathBuf)>) {
        // The rule a read goes by.
        let (home, source) = self.makemkv.registration();
        let registered = source != Registration::None;
        let folder = self.makemkv.executable.parent().map(Path::to_path_buf).unwrap_or_default();
        // Without a registration the library is not offered, and is missed
        // only where a clip has to be decrypted.
        let offered = if registered { Install::HERE.libraries(&self.makemkv.executable) } else { vec![] };
        // The library starts `makemkvcon` itself: the one a read runs, by its
        // variable, and by its name where that is all that is known of it.
        let named = self.makemkv.executable.is_absolute().then(|| (MAKEMKVCON, self.makemkv.executable.clone()));
        let path = std::env::join_paths(std::iter::once(folder.as_path()).chain(Install::HERE.programs.iter().map(Path::new))).unwrap_or_default();
        let env = home.into_iter().map(|h| ("HOME", h)).chain([("PATH", PathBuf::from(path))]).chain(named).collect();
        (offered, registered, env)
    }

    /// The helper and the library are looked for, the library where MakeMKV's
    /// own build puts it, by file metadata only. One that only the system's loader finds is not
    /// announced.
    fn reads_ranges_on(&self, supported: bool) -> bool {
        supported && self.program.is_file() && self.installed().0.iter().any(|library| library.is_absolute() && library.is_file())
    }

    fn read_ranges_on(
        &self,
        supported: bool,
        time: RangeTime,
        drive: &DriveTarget,
        fingerprint: [u8; 32],
        (files, scratch): (Vec<RangeFile>, Scratch),
        (events, cancel): (RangeEvents, CancellationToken),
    ) -> RangesRead {
        let (offered, registered, env) = self.installed();
        let need = files.iter().map(|file| file.range.length).fold(0, u64::saturating_add);
        let refused = if !supported {
            Some(RangeOutcome::LibraryMissing)
        } else if !registered {
            Some(RangeOutcome::NoRegistration)
        } else if need > scratch.room {
            Some(RangeOutcome::NoRoom)
        } else {
            None
        };
        if let Some(outcome) = refused {
            return Box::pin(async move { RangesEnd::of(outcome) });
        }
        let into = scratch.dir.join(RANGES_FOLDER);
        let first: [OsString; 4] = [ranges::SUBCOMMAND.into(), drive.device.clone().into(), helper::hex(&fingerprint).into(), into.clone().into()];
        let args: Vec<OsString> = first.into_iter().chain(offered.into_iter().map(OsString::from)).collect();
        let (program, drive) = (self.program.clone(), drive.drive.clone());
        Box::pin(async move {
            if cancel.is_cancelled() {
                return RangesEnd::of(RangeOutcome::Stopped);
            }
            ranges::read(reader_command(&program, &args, &env, true), Recording::of(&into, &drive), time, &into, files, events, &cancel).await
        })
    }

    fn sample_on(
        &self,
        supported: bool,
        bound: Duration,
        drive: &DriveTarget,
        fingerprint: [u8; 32],
        scratch: Scratch,
        (found, cancel): (mpsc::Sender<Sampled>, CancellationToken),
    ) -> Sampling {
        if !supported {
            return Box::pin(async { SamplesEnd::of(EarlyPreviewFault::NotSupported) });
        }
        let (offered, registered, env) = self.installed();
        let into = scratch.dir.join(SAMPLES_FOLDER);
        let image = scratch.dir.join(IMAGE_FILE);
        let first: [OsString; 6] = [
            samples::SUBCOMMAND.into(),
            drive.device.clone().into(),
            helper::hex(&fingerprint).into(),
            into.clone().into(),
            image.into(),
            scratch.room.to_string().into(),
        ];
        let args: Vec<OsString> = first.into_iter().chain(offered.into_iter().map(OsString::from)).collect();
        let (program, drive) = (self.program.clone(), drive.drive.clone());
        Box::pin(async move {
            if cancel.is_cancelled() {
                return SamplesEnd::of(EarlyPreviewFault::Stopped);
            }
            let mut end = sampled(reader_command(&program, &args, &env, true), Recording::of(&into, &drive), bound, &into, found, &cancel).await;
            if end.ended == Some(EarlyPreviewFault::LibraryMissing) && !registered {
                end.ended = Some(EarlyPreviewFault::NoRegistration);
            }
            end
        })
    }

    fn fetch_on(&self, supported: bool, floor: Duration, drive: &DriveTarget, wanted: Wanted, scratch: Scratch, cancel: CancellationToken) -> Fetch {
        if !supported {
            return Box::pin(async { Fetched::fault(MenuClipsFault::NotSupported) });
        }
        let (offered, registered, env) = self.installed();
        let Scratch { dir, room } = scratch;
        let (into, image) = (dir.join(CLIPS_FOLDER), dir.join(IMAGE_FILE));
        let Wanted { fingerprint, language, image: step, keep_image } = wanted;
        let language = OsString::from(language.map_or(ANY_LANGUAGE.to_owned(), String::from));
        let first: [OsString; 5] =
            [helper::SUBCOMMAND.into(), drive.device.clone().into(), helper::hex(&fingerprint).into(), into.clone().into(), image.clone().into()];
        let args = move |room: u64| -> Vec<OsString> {
            let offered = offered.iter().map(OsString::from);
            first.iter().cloned().chain([OsString::from(room.to_string()), language.clone()]).chain(offered).collect()
        };
        let (makemkv, program, drive) = (self.makemkv.clone(), self.program.clone(), drive.clone());
        Box::pin(async move {
            let time = FetchTime::start(floor);
            let help = |room| helped(reader_command(&program, &args(room), &env, true), Recording::of(&into, &drive.drive), time, &into, &cancel);
            let Helped { mut result, mut java, mut told, mut to_fetch, mut said } = help(room).await;
            // What the image takes of the room beside the files.
            let mut imaged = 0;
            if let Err(Unfetched::NeedsImage(reach)) = result {
                imaged = reach;
                let unstarted = |fault| (Err(FetchEnd::Fault(fault)), String::new());
                let (started, more) = if reach > MAX_IMAGE {
                    unstarted(MenuClipsFault::Scrambled)
                } else if !registered {
                    unstarted(MenuClipsFault::NoRegistration)
                } else if reach.saturating_add(to_fetch) > room {
                    unstarted(MenuClipsFault::NoRoom)
                } else {
                    let now = Instant::now();
                    step(ImageStep::Started { need: reach, file: told.fault.as_ref().and_then(|fault| fault.file.clone()) });
                    let written = |bytes| step(ImageStep::Written { bytes, need: reach });
                    let ImageRun { result, exit, said } =
                        makemkv.start_of_image(&drive, &image, reach, (time.until(now, reach) - now, IMAGE_STALL), &written, &cancel).await;
                    let bytes = tokio::fs::metadata(&image).await.map_or(0, |image| image.len());
                    step(ImageStep::Ended { bytes, need: reach, took: now.elapsed(), exit });
                    (result, said)
                };
                said.push_str(&more);
                // Without all of it, it is of no use to the samples either.
                let kept = keep_image && started.is_ok();
                result = match started {
                    Ok(()) => {
                        imaged = tokio::fs::metadata(&image).await.map_or(reach, |image| image.len());
                        let again = help(room.saturating_sub(imaged)).await;
                        said.push_str(&again.said);
                        java = java.or(again.java);
                        (told, to_fetch) = (again.told, again.to_fetch);
                        again.result
                    }
                    Err(end) => Err(Unfetched::Ended(end)),
                };
                if !kept {
                    let _ = tokio::fs::remove_file(&image).await;
                }
            }
            let result = result.map_err(|end| match end {
                Unfetched::Ended(FetchEnd::Fault(MenuClipsFault::LibraryMissing)) if !registered => FetchEnd::Fault(MenuClipsFault::NoRegistration),
                Unfetched::Ended(end) => end,
                Unfetched::NeedsImage(_) => FetchEnd::Fault(MenuClipsFault::Scrambled),
            });
            if matches!(result, Err(FetchEnd::Fault(MenuClipsFault::NoRoom))) {
                told.room = Some(NoRoom { need: imaged.saturating_add(to_fetch), free: room });
            }
            Fetched { result, java, told, said }
        })
    }
}

/// Why one run of the helper brought nothing.
enum Unfetched {
    Ended(FetchEnd),
    /// It has to run again beside the start of the disc's image, of at
    /// least this many bytes.
    NeedsImage(u64),
}

/// What one run of the helper brought.
struct Helped {
    /// The files it left.
    result: Result<Vec<ClipFile>, Unfetched>,
    /// The Java menu's files it left beside them.
    java: Option<Result<JavaFiles, NoPage>>,
    told: Told,
    /// How many bytes of files it said it was to fetch.
    to_fetch: u64,
    /// The end of what it wrote to standard error.
    said: String,
}

/// Run the helper as `cmd` within `time`, its files to be left in the folder
/// `into`, which is made for it and is gone again unless they are good.
async fn helped(cmd: tokio::process::Command, recording: Option<Recording>, time: FetchTime, into: &Path, cancel: &CancellationToken) -> Helped {
    // Not there: a run before this one removed its own.
    if tokio::fs::create_dir(into).await.is_err() {
        let result = Err(Unfetched::Ended(FetchEnd::Fault(MenuClipsFault::HelperFailed)));
        return Helped { result, java: None, told: Told::default(), to_fetch: 0, said: String::new() };
    }
    let stop = cancel.child_token();
    let (told, mut ended) = tokio::sync::watch::channel(None);
    let (planned, mut plan) = tokio::sync::watch::channel(0_u64);
    let mut overfull = false;
    let copied = std::sync::OnceLock::new();
    let mut java_file = None;
    let mut heard = Told::default();
    let (ran, said) = {
        let running = run_asked_to_end(cmd, recording, Some(STOP_BOUND), &stop, |line| {
            if told.borrow().is_none()
                && let Some(end) = helper::said(line)
            {
                told.send_replace(Some(end));
            }
            if let Some(java) = helper::said_java(line) {
                // The first is kept.
                let _ = copied.set(java);
            }
            match helper::told(line) {
                // The last is what its end is for.
                Some(helper::Told::Fault(fault)) => heard.fault = Some(fault),
                Some(helper::Told::JavaFault(fault)) => java_file = Some(fault),
                Some(helper::Told::Clip(clip)) if heard.clips.len() < MAX_CLIPS => heard.clips.push(clip),
                Some(helper::Told::Clip(_)) => overfull = true,
                Some(helper::Told::ToFetch(bytes)) => {
                    planned.send_if_modified(|most| {
                        let more = bytes > *most;
                        *most = bytes.max(*most);
                        more
                    });
                }
                None => {}
            }
        });
        tokio::pin!(running);
        let closing = async {
            let started = Instant::now();
            loop {
                // More to read is more time.
                let by = time.until(started, *plan.borrow_and_update());
                tokio::select! {
                    heard = async { ended.wait_for(Option::is_some).await.is_ok() } => {
                        if heard {
                            tokio::time::sleep(CLOSE_BOUND).await;
                        }
                        return;
                    }
                    more = plan.changed() => {
                        if more.is_err() {
                            return;
                        }
                    }
                    () = tokio::time::sleep_until(by) => return,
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
    let end = *told.borrow();
    if !matches!(end, Some(helper::End::Fault(_) | helper::End::NeedsImage(_))) {
        heard.fault = None;
    }
    if let (None, Ran::Exited(Some(status))) = (end, &ran) {
        heard.exit = status.code();
    }
    let fault = |fault| Err(Unfetched::Ended(FetchEnd::Fault(fault)));
    let result = match (end, ran) {
        _ if cancel.is_cancelled() => Err(Unfetched::Ended(FetchEnd::Pass(PassEnd::PassCancelled))),
        (Some(helper::End::Done), _) => {
            let (into, clips, stop) = (into.to_path_buf(), heard.clips.clone(), cancel.clone());
            let files = tokio::task::spawn_blocking(move || taken(&into, clips, &stop)).await.ok().flatten().filter(|_| !overfull);
            match files {
                Some(files) => Ok(files),
                None if cancel.is_cancelled() => Err(Unfetched::Ended(FetchEnd::Pass(PassEnd::PassCancelled))),
                None => fault(MenuClipsFault::HelperFailed),
            }
        }
        (Some(helper::End::Fault(end)), _) => fault(end),
        (Some(helper::End::NeedsImage(reach)), _) => Err(Unfetched::NeedsImage(reach)),
        (None, Ran::Cancelled) => fault(MenuClipsFault::TimedOut),
        (None, Ran::NotStarted | Ran::Overlong | Ran::Exited(_)) => fault(MenuClipsFault::HelperFailed),
    };
    if result.is_err() {
        // Its own, made above. What cannot be removed now goes with the run's
        // folder.
        let _ = tokio::fs::remove_dir_all(into).await;
    }
    let java = match copied.into_inner() {
        None => None,
        Some(Err(fault)) => Some(Err(NoPage { fault, file: java_file })),
        Some(Ok(())) => {
            let path = into.with_file_name(JAVA_FILE);
            let read = tokio::task::spawn_blocking(move || java_taken(&path)).await.ok().flatten();
            Some(read.ok_or(MenuPagesFault::Other.into()))
        }
    };
    let to_fetch = *planned.borrow();
    Helped { result, java, told: heard, to_fetch, said }
}

/// The helper's copy of the Java menu's files, removed from the run's
/// folder; `None` when it is not one.
fn java_taken(path: &Path) -> Option<JavaFiles> {
    let files = JavaFiles::read(std::io::BufReader::new(std::fs::File::open(path).ok()?)).ok();
    let _ = std::fs::remove_file(path);
    files
}

/// The helper's files `clips` in `folder`, when they are one good fetch and
/// each is there as it was told; `None` when not, or once `stop` is
/// cancelled.
fn taken(folder: &Path, clips: Vec<FetchedClip>, stop: &CancellationToken) -> Option<Vec<ClipFile>> {
    let (mut files, mut paths) = (HashSet::new(), HashSet::new());
    let apart = clips.iter().all(|clip| files.insert(clip.file) && paths.insert(clip.path.to_ascii_uppercase()));
    let bytes = clips.iter().try_fold(0_u64, |bytes, clip| bytes.checked_add(clip.length))?;
    if clips.is_empty() || !apart || bytes > MAX_MENU_FILES_BYTES {
        return None;
    }
    let taken = clips.into_iter().map(|clip| {
        let at = folder.join(clip.file.to_string());
        let found = std::fs::symlink_metadata(&at).ok()?;
        let whole = found.is_file() && found.len() == clip.length && digest(&at, stop)? == clip.blake3;
        whole.then_some(ClipFile { clip, at })
    });
    taken.collect()
}

/// The BLAKE3 of the file at `path`, read a piece at a time; `None` when it
/// cannot be read or `stop` is cancelled.
fn digest(path: &Path, stop: &CancellationToken) -> Option<[u8; 32]> {
    let mut file = std::fs::File::open(path).ok()?;
    let (mut hash, mut piece) = (blake3::Hasher::new(), vec![0; 1 << 20]);
    loop {
        if stop.is_cancelled() {
            return None;
        }
        match file.read(&mut piece) {
            Ok(0) => return Some(*hash.finalize().as_bytes()),
            Ok(n) => {
                hash.update(&piece[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
}

#[cfg(any(test, feature = "optical-fake"))]
pub use fake::{FakeDisc, FakeMenuClips, FakeRanges};

#[cfg(any(test, feature = "optical-fake"))]
mod fake {
    use std::sync::atomic::{AtomicU64, Ordering};

    use scryer_transcode_link::menu_clips::fetched_length;

    use super::*;
    use crate::FakeGate;

    /// The test fetcher: gives the named files of the synthetic drive's
    /// folder, or a fault.
    #[derive(Debug, Clone, Default)]
    pub struct FakeMenuClips {
        pub clips: Vec<String>,
        pub fault: Option<MenuClipsFault>,
        /// Told beside the fault.
        pub told: Option<NavigationFault>,
        /// Given beside the clips or the fault.
        pub java: Option<Result<JavaFiles, NoPage>>,
        /// Fetch as the helper does, from an image of the drive's folder, in
        /// place of `clips`.
        pub disc: Option<FakeDisc>,
        /// Rung and waited for before it ends.
        pub gate: Option<FakeGate>,
        /// How many fetches were started.
        pub runs: Arc<AtomicU64>,
        /// Rung once this many samples were told of, and then waited for.
        pub sample_gate: Option<(usize, FakeGate)>,
        /// Reads parts of clips, which it cannot without.
        pub ranges: Option<FakeRanges>,
    }

    /// How the test fetcher reads parts of clips: by the helper's own code,
    /// from an image of the drive's folder with its clips clear.
    #[derive(Debug, Clone, Default)]
    pub struct FakeRanges {
        /// The units it says it could not decrypt, by clip and place.
        pub refused: Vec<(u32, u64)>,
        /// Rung once this many files were told of, and then waited for.
        pub gate: Option<(usize, FakeGate)>,
        /// Every unit it was given, by clip and place.
        pub given: Arc<std::sync::Mutex<Vec<(u32, u64)>>>,
    }

    /// How a synthetic disc has its menu.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FakeDisc {
        Clear,
        /// A DVD's scrambled: MakeMKV's image has it clear.
        Protected,
    }

    impl MenuClipFetcher for FakeMenuClips {
        fn fetch(&self, drive: &DriveTarget, wanted: Wanted, scratch: Scratch, cancel: CancellationToken) -> Fetch {
            let into = scratch.dir.join(CLIPS_FOLDER);
            // The real one writes its files there.
            if std::fs::create_dir(&into).is_err() {
                return Box::pin(async { Fetched::fault(MenuClipsFault::HelperFailed) });
            }
            self.runs.fetch_add(1, Ordering::SeqCst);
            let (fake, root) = (self.clone(), drive.device.clone());
            Box::pin(async move {
                let fetched = fake.fetched(&root, wanted, &into, scratch.room, &cancel).await;
                if fetched.result.is_err() {
                    let _ = std::fs::remove_dir_all(&into);
                }
                fetched
            })
        }

        /// From an image of the drive's folder, by the helper's own code.
        fn sample(&self, drive: &DriveTarget, fingerprint: [u8; 32], scratch: Scratch, found: mpsc::Sender<Sampled>, cancel: CancellationToken) -> Sampling {
            #[cfg(unix)]
            {
                let (gate, root, into) = (self.sample_gate.clone(), drive.device.clone(), scratch.dir.join(SAMPLES_FOLDER));
                let on = tokio::runtime::Handle::current();
                Box::pin(async move {
                    let read = tokio::task::spawn_blocking(move || {
                        let told = std::cell::Cell::new(0);
                        let tell = |sampled: &Sampled| {
                            let _ = found.try_send(sampled.clone());
                            told.set(told.get() + 1);
                            if let Some((after, gate)) = &gate
                                && told.get() == *after
                            {
                                gate.reached.notify_one();
                                on.block_on(async {
                                    tokio::select! {
                                        () = cancel.cancelled() => {}
                                        () = gate.open.notified() => {}
                                    }
                                });
                            }
                        };
                        super::fake_disc::sampled(&root, fingerprint, &into, scratch.room, &tell, &|| cancel.is_cancelled())
                    });
                    match read.await {
                        Ok(end) => SamplesEnd { ended: end.err(), said: String::new() },
                        Err(_) => SamplesEnd::of(EarlyPreviewFault::HelperFailed),
                    }
                })
            }
            #[cfg(not(unix))]
            {
                drop((drive.clone(), fingerprint, scratch, found, cancel));
                Box::pin(async { SamplesEnd::of(EarlyPreviewFault::NotSupported) })
            }
        }

        fn reads_ranges(&self) -> bool {
            self.ranges.is_some()
        }

        fn read_ranges(
            &self,
            drive: &DriveTarget,
            fingerprint: [u8; 32],
            files: Vec<RangeFile>,
            scratch: Scratch,
            events: RangeEvents,
            cancel: CancellationToken,
        ) -> RangesRead {
            #[cfg(unix)]
            {
                use super::ranges::Told as Line;
                let Some(fake) = self.ranges.clone() else { return Box::pin(async { RangesEnd::of(RangeOutcome::LibraryMissing) }) };
                let (root, into) = (drive.device.clone(), scratch.dir.join(RANGES_FOLDER));
                let on = tokio::runtime::Handle::current();
                Box::pin(async move {
                    let read = tokio::task::spawn_blocking(move || {
                        let (told, speed) = (std::cell::Cell::new(0), std::cell::Cell::new(None));
                        let tell = |line: &Line| match line {
                            Line::Read(bytes) => {
                                events.read.send_replace(*bytes);
                            }
                            Line::Speed(of) => speed.set(Some(*of)),
                            Line::Ended(_) => {}
                            Line::File(result) => {
                                let _ = events.files.try_send(result.clone());
                                told.set(told.get() + 1);
                                if let Some((after, gate)) = &fake.gate
                                    && told.get() == *after
                                {
                                    gate.reached.notify_one();
                                    on.block_on(async {
                                        tokio::select! {
                                            () = cancel.cancelled() => {}
                                            () = gate.open.notified() => {}
                                        }
                                    });
                                }
                            }
                        };
                        let ended = super::fake_disc::ranges(&root, fingerprint, &files, &into, &fake, &tell, &|| cancel.is_cancelled());
                        RangesEnd { ended, speed: speed.get(), said: String::new() }
                    });
                    read.await.unwrap_or_else(|_| RangesEnd::of(RangeOutcome::HelperFailed))
                })
            }
            #[cfg(not(unix))]
            {
                drop((drive.clone(), fingerprint, files, scratch, events, cancel));
                Box::pin(async { RangesEnd::of(RangeOutcome::LibraryMissing) })
            }
        }
    }

    impl FakeMenuClips {
        async fn fetched(self, root: &Path, wanted: Wanted, into: &Path, room: u64, cancel: &CancellationToken) -> Fetched {
            if let Some(gate) = &self.gate {
                // Stopped here, it has a part of a file.
                let _ = std::fs::write(into.join("0"), b"part");
                gate.reached.notify_one();
                tokio::select! {
                    () = cancel.cancelled() => return Fetched::ended(FetchEnd::Pass(PassEnd::PassCancelled)),
                    () = gate.open.notified() => {}
                }
            }
            if let Some(fault) = self.fault {
                return Fetched { java: self.java, told: Told { fault: self.told, ..Told::default() }, ..Fetched::fault(fault) };
            }
            #[cfg(unix)]
            if let Some(disc) = self.disc {
                let (root, into, stop) = (root.to_path_buf(), into.to_path_buf(), cancel.clone());
                let read = tokio::task::spawn_blocking(move || super::fake_disc::fetched(disc, &root, &wanted, &into, room, &stop)).await;
                let fetched = read.unwrap_or_else(|_| Fetched::fault(MenuClipsFault::HelperFailed));
                return Fetched { java: self.java, ..fetched };
            }
            // Its image is made with what only a Unix build has.
            #[cfg(not(unix))]
            if self.disc.is_some() {
                drop(wanted);
                return Fetched::fault(MenuClipsFault::NotSupported);
            }
            let clips: Option<Vec<FetchedClip>> = (0..).zip(self.clips).map(|(file, path)| copied(root, into, file, path, cancel)).collect();
            let Some(clips) = clips else { return Fetched { java: self.java, ..Fetched::fault(MenuClipsFault::ClipNotFound) } };
            let need = clips.iter().map(|clip| clip.length).sum();
            if need > room {
                let told = Told { room: Some(NoRoom { need, free: room }), ..Told::default() };
                return Fetched { java: self.java, told, ..Fetched::fault(MenuClipsFault::NoRoom) };
            }
            let result = taken(into, clips, cancel).ok_or(FetchEnd::Fault(MenuClipsFault::ClipNotFound));
            Fetched { result, java: self.java, told: Told::default(), said: String::new() }
        }
    }

    /// The start of the file `path` of the folder `root` copied to `into` as
    /// number `file`.
    fn copied(root: &Path, into: &Path, file: u32, path: String, cancel: &CancellationToken) -> Option<FetchedClip> {
        let from = std::fs::File::open(root.join(&path)).ok()?;
        let listed = from.metadata().ok()?.len();
        let length = fetched_length(&path, listed)?;
        let at = into.join(file.to_string());
        std::io::copy(&mut from.take(length), &mut std::fs::File::create(&at).ok()?).ok()?;
        Some(FetchedClip { file, path, listed, length, blake3: digest(&at, cancel)?, from_image: 0, millis: 0 })
    }
}

/// A fetch from a synthetic disc, by the helper's own code. It panics where
/// the fixture is not one.
#[cfg(all(any(test, feature = "optical-fake"), unix))]
mod fake_disc {
    use std::cell::RefCell;
    use std::io::Cursor;

    use mediaprobe::DiscReader;
    use scryer_transcode_link::menu_clips::is_dvd_menu;

    use super::helper::{Asked, End, Out, Overlaid, Told as Line, fetch};
    use super::*;
    use crate::decrypt::{Decryptor, OpenFault, UNIT};
    use crate::device_folder::Mounted;
    use crate::iso_fixture::iso;
    use crate::menu_fixture::scrambled;
    use crate::reader::image::Tracked;
    use crate::volume::Tree;

    /// A Blu-ray's clips lie clear in the image.
    struct Clear;

    impl Decryptor for Clear {
        fn decrypt(&mut self, _: u32, _: u64, _: &mut [u8; UNIT]) -> bool {
            true
        }

        fn alive(&mut self) -> bool {
            true
        }
    }

    /// [`Clear`], but for the units it refuses; it notes each it is given.
    struct Noting(FakeRanges);

    impl Decryptor for Noting {
        fn decrypt(&mut self, clip: u32, offset: u64, _: &mut [u8; UNIT]) -> bool {
            self.0.given.lock().unwrap().push((clip, offset));
            !self.0.refused.contains(&(clip, offset))
        }

        fn alive(&mut self) -> bool {
            true
        }
    }

    /// Read `files` of the disc in the folder `root` into `into`.
    pub(super) fn ranges(
        root: &Path,
        fingerprint: [u8; 32],
        files: &[RangeFile],
        into: &Path,
        fake: &FakeRanges,
        tell: &dyn Fn(&ranges::Told),
        stopped: &dyn Fn() -> bool,
    ) -> Option<RangeOutcome> {
        let mut found = Vec::new();
        self::files(root, "", &mut found);
        found.sort();
        let found: Vec<_> = found.iter().map(|(path, bytes)| (path.as_str(), bytes.clone())).collect();
        std::fs::create_dir(into).unwrap();
        let create = |path: &Path| std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(path);
        let (end, _) = ranges::read_files(
            DiscReader::open(Cursor::new(iso(&found)), 0).unwrap(),
            fingerprint,
            files,
            |disc| Mounted { volume: Tree { root: root.to_path_buf() }, disc },
            || -> Result<Noting, OpenFault> { Ok(Noting(fake.clone())) },
            &ranges::Out { folder: into, create, tell, stopped },
        );
        end
    }

    /// The files below `folder`, which is `path` on the disc.
    fn files(folder: &Path, path: &str, into: &mut Vec<(String, Vec<u8>)>) {
        for entry in std::fs::read_dir(folder).unwrap().map(Result::unwrap) {
            let name = entry.file_name().into_string().unwrap();
            let path = if path.is_empty() { name } else { format!("{path}/{name}") };
            if entry.file_type().unwrap().is_dir() {
                files(&entry.path(), &path, into);
            } else {
                into.push((path, std::fs::read(entry.path()).unwrap()));
            }
        }
    }

    /// Sample the disc in the folder `root`, its titles clear, into `into`.
    pub(super) fn sampled(
        root: &Path,
        fingerprint: [u8; 32],
        into: &Path,
        room: u64,
        tell: &dyn Fn(&Sampled),
        stopped: &dyn Fn() -> bool,
    ) -> Result<(), EarlyPreviewFault> {
        let mut found = Vec::new();
        files(root, "", &mut found);
        found.sort();
        let found: Vec<_> = found.iter().map(|(path, bytes)| (path.as_str(), bytes.clone())).collect();
        std::fs::create_dir(into).unwrap();
        let disc = Overlaid::new(Cursor::new(iso(&found)), None::<Cursor<Vec<u8>>>).unwrap();
        let create = |path: &Path| std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(path);
        let (end, _) = samples::sample(
            DiscReader::open(disc, 0).unwrap(),
            fingerprint,
            |disc| Mounted { volume: Tree { root: root.to_path_buf() }, disc },
            || -> Result<Clear, OpenFault> { Ok(Clear) },
            &samples::Out { folder: into, room, create, tell, stopped },
        );
        end
    }

    pub(super) fn fetched(disc: FakeDisc, root: &Path, wanted: &Wanted, into: &Path, room: u64, stop: &CancellationToken) -> Fetched {
        let mut found = Vec::new();
        files(root, "", &mut found);
        found.sort();
        let image = |menu: fn(&[u8]) -> Vec<u8>| {
            let files: Vec<_> = found.iter().map(|(path, bytes)| (path.as_str(), if is_dvd_menu(path) { menu(bytes) } else { bytes.clone() })).collect();
            iso(&files)
        };
        let clear = image(<[u8]>::to_vec);
        let drive = match disc {
            FakeDisc::Clear => clear.clone(),
            FakeDisc::Protected => image(scrambled),
        };
        let language = wanted.language.map(String::from);
        let run = |held: Option<&[u8]>| {
            let source = Overlaid::new(Cursor::new(drive.clone()), held.map(|held| Cursor::new(held.to_vec()))).unwrap();
            let given = source.given.clone();
            let (source, span) = Tracked::new(source).unwrap();
            let told = RefCell::new(Vec::new());
            let tell = |line: Line| told.borrow_mut().push(line);
            let create = |path: &Path| std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(path);
            let end = fetch(
                DiscReader::open(source, 0).unwrap(),
                (&span, &given),
                Asked { fingerprint: wanted.fingerprint, language: language.as_deref() },
                |disc| Mounted { volume: Tree { root: root.to_path_buf() }, disc },
                || -> Result<Clear, OpenFault> { Ok(Clear) },
                |_| {},
                &Out { folder: into, room: room.into(), create, tell: &tell },
            );
            (end.map(|_| ()), told.into_inner())
        };
        let (mut end, mut lines) = run(None);
        if let Err(End::NeedsImage(need)) = end {
            let file = lines.iter().rev().find_map(|line| match line {
                Line::Fault(fault) => fault.file.clone(),
                Line::JavaFault(_) | Line::Clip(_) | Line::ToFetch(_) => None,
            });
            (wanted.image)(ImageStep::Started { need, file });
            (wanted.image)(ImageStep::Written { bytes: need / 2, need });
            (wanted.image)(ImageStep::Ended { bytes: need, need, took: Duration::ZERO, exit: ImageExit::Enough });
            // The first run's files go with it.
            std::fs::remove_dir_all(into).unwrap();
            std::fs::create_dir(into).unwrap();
            (end, lines) = run(clear.get(..usize::try_from(need).unwrap()));
        }
        let mut told = Told::default();
        for line in lines {
            match line {
                Line::Clip(clip) => told.clips.push(clip),
                Line::Fault(fault) => told.fault = Some(fault),
                Line::JavaFault(_) | Line::ToFetch(_) => {}
            }
        }
        let result = match end {
            Ok(()) => taken(into, told.clips.clone(), stop).ok_or(MenuClipsFault::HelperFailed),
            Err(End::Fault(fault)) => Err(fault),
            Err(End::Done | End::NeedsImage(_)) => Err(MenuClipsFault::Scrambled),
        };
        Fetched { result: result.map_err(FetchEnd::Fault), java: None, told, said: String::new() }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::reader::makemkv::KeyHome;
    use crate::reader::test_support::{stand_in, target};
    use scryer_transcode_link::navigation_fault::NavigationFaultKind;

    fn fetcher(dir: &Path, worker: PathBuf) -> LibraryFetcher {
        let settings = dir.join("home/.MakeMKV");
        std::fs::create_dir_all(&settings).unwrap();
        std::fs::write(settings.join("settings.conf"), "app_Key = \"synthetic-fixture\"\n").unwrap();
        let makemkv = MakeMkv { executable: dir.join("bin/makemkvcon"), home: Some(dir.join("home")), stated_registered: true, keyed: KeyHome::default() };
        LibraryFetcher { makemkv: Arc::new(makemkv), program: worker }
    }

    /// The disc a stand-in is asked for, with nobody told of an image.
    fn wanted() -> Wanted {
        Wanted { fingerprint: [7; 32], language: None, image: Arc::new(|_| {}), keep_image: false }
    }

    /// The run's folder `dir`, with `room`.
    fn scratch(dir: &Path, room: u64) -> Scratch {
        Scratch { dir: dir.to_path_buf(), room }
    }

    const ROOM: u64 = 1 << 40;

    /// The file at `path` that a stand-in's helper fetched as number `file`:
    /// all of `bytes`.
    fn clip(file: u32, path: &str, bytes: &[u8]) -> FetchedClip {
        let length = bytes.len() as u64;
        FetchedClip { file, path: path.into(), listed: length, length, blake3: *blake3::hash(bytes).as_bytes(), from_image: 0, millis: 7 }
    }

    /// The line of a script that tells of `clip`.
    fn tells(clip: &FetchedClip) -> String {
        format!("echo 'MENU_CLIPS_FETCHED {}'\n", serde_json::to_string(clip).unwrap())
    }

    /// A script that fetches four bytes of a DVD's menu, and what comes of
    /// it in the run's folder `dir`.
    fn menu_script() -> String {
        format!("printf menu > \"$4/0\"\n{}echo MENU_CLIPS_DONE\n", tells(&clip(0, "VIDEO_TS/VTS_01_0.VOB", b"menu")))
    }

    fn menu_file(dir: &Path) -> Vec<ClipFile> {
        vec![ClipFile { clip: clip(0, "VIDEO_TS/VTS_01_0.VOB", b"menu"), at: dir.join("menu-clips/0") }]
    }

    /// The names in the folder `dir`.
    fn names(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect()
    }

    async fn fetch(name: &str, body: &str, floor: Duration) -> (Fetched, PathBuf) {
        let (dir, worker) = stand_in(name, body);
        let run = dir.join("run");
        std::fs::create_dir_all(&run).unwrap();
        let fetched = fetcher(&dir, worker).fetch_on(true, floor, &target(), wanted(), scratch(&run, ROOM), CancellationToken::new()).await;
        (fetched, dir)
    }

    const LONG: Duration = Duration::from_secs(600);

    #[tokio::test]
    async fn the_helpers_files_are_taken_where_it_wrote_them() {
        let clips = [clip(0, "BDMV/STREAM/00001.m2ts", b"clip"), clip(2, "BDMV/STREAM/00002.m2ts", b"second")];
        let body = format!(
            "printf '%s\\n' \"$@\" \"$HOME\" \"$PATH\" \"${{MAKEMKVCON-}}\" > \"$0.args\"\nprintf clip > \"$4/0\"\nprintf second > \"$4/2\"\necho noise\n{}{}echo MENU_CLIPS_DONE\n",
            tells(&clips[0]),
            tells(&clips[1])
        );
        let (fetched, dir) = fetch("menu-done", &body, LONG).await;
        let into = dir.join("run/menu-clips");
        assert_eq!(fetched.result.unwrap(), clips.map(|clip| ClipFile { at: into.join(clip.file.to_string()), clip }));
        assert_eq!(names(&dir.join("run")), ["menu-clips"], "its record is gone");
        let args = std::fs::read_to_string(dir.join("menu-done.sh.args")).unwrap();
        let bin = dir.join("bin").display().to_string();
        let mut expected = vec![
            helper::SUBCOMMAND.to_owned(),
            "/dev/sr-synthetic-fixture".into(),
            "07".repeat(32),
            dir.join("run/menu-clips").display().to_string(),
            dir.join("run/menu-image").display().to_string(),
            ROOM.to_string(),
            "-".into(),
        ];
        expected.push(format!("{bin}/../lib/{}", helper::LIBRARY));
        expected.extend(Install::HERE.searched.iter().map(|name| name.to_string()));
        expected.extend([dir.join("home").display().to_string(), format!("{bin}:/usr/bin:/bin"), format!("{bin}/makemkvcon")]);
        assert_eq!(args.lines().collect::<Vec<_>>(), expected);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Whatever became of the clips.
    #[tokio::test]
    async fn the_java_menus_files_are_taken_beside_any_end() {
        // One file, "BDMV/index.bdmv", of three bytes.
        let copy = "\\001\\000\\000\\000\\017\\000BDMV/index.bdmv\\003\\000\\000\\000\\000\\000\\000\\000abc";
        let java = |copy: &str, line: &str, end: &str| format!("printf '{copy}' > \"$(dirname \"$4\")/menu-java-files\"\necho {line}\necho {end}\n");
        for (name, body, expected) in [
            ("menu-java", java(copy, "JAVA_MENU_FILES_COPIED", "MENU_CLIPS_NO_MENU"), Ok(vec![("BDMV/index.bdmv".to_owned(), b"abc".to_vec())])),
            ("menu-java-cut", java("\\001", "JAVA_MENU_FILES_COPIED", "MENU_CLIPS_NO_MENU"), Err(MenuPagesFault::Other.into())),
            ("menu-java-long", "echo MENU_PAGES_FAILED_LIMIT_REACHED\necho MENU_CLIPS_NO_MENU\n".into(), Err(MenuPagesFault::LimitReached.into())),
            (
                "menu-java-unread",
                "echo 'JAVA_MENU_FILE_FAULT {\"kind\":\"NAV_FILE_NOT_READ\",\"file\":\"BDMV/JAR/00000.JAR\"}'\necho MENU_PAGES_FAILED_FILE_UNREADABLE\necho MENU_CLIPS_NO_MENU\n".into(),
                Err(NoPage {
                    fault: MenuPagesFault::FileUnreadable,
                    file: Some(NavigationFault::new(NavigationFaultKind::FileNotRead).naming("BDMV/JAR/00000.JAR")),
                }),
            ),
        ] {
            let (fetched, dir) = fetch(name, &body, LONG).await;
            assert_eq!(fetched.result, Err(FetchEnd::Fault(MenuClipsFault::NoMenu)), "{name}");
            assert_eq!(fetched.told.fault, None, "{name}: the clips have none");
            assert_eq!(fetched.java.unwrap().map(JavaFiles::into_files), expected, "{name}");
            assert_eq!(std::fs::read_dir(dir.join("run")).unwrap().count(), 0, "{name}: the copy is gone");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn every_other_end_of_the_helper_is_a_fault() {
        let told = tells(&clip(0, "BDMV/STREAM/00001.m2ts", b"clip"));
        let twin = tells(&clip(1, "BDMV/STREAM/00001.M2TS", b"clip"));
        let many: String =
            (0..=MAX_CLIPS as u32).map(|n| format!("printf clip > \"$4/{n}\"\n{}", tells(&clip(n, &format!("BDMV/STREAM/{n:05}.m2ts"), b"clip")))).collect();
        let done = |body: &str| format!("{body}echo MENU_CLIPS_DONE\n");
        let bad = MenuClipsFault::HelperFailed;
        for (name, body, fault) in [
            ("menu-fault", "printf part > \"$4/0\"\necho MENU_CLIPS_OPEN_FAILED\nexit 1\n".to_owned(), MenuClipsFault::OpenFailed),
            ("menu-silent", "echo MENU_CLIPS_FROM_ANOTHER_BUILD\n".into(), bad),
            ("menu-nothing", done(""), bad),
            ("menu-no-file", done(&told), bad),
            ("menu-other-bytes", done(&format!("printf clop > \"$4/0\"\n{told}")), bad),
            ("menu-more-bytes", done(&format!("printf clips > \"$4/0\"\n{told}")), bad),
            ("menu-no-bytes-of-its-own", done(&format!("printf clip > \"$4/clip\"\nln -s clip \"$4/0\"\n{told}")), bad),
            ("menu-one-number", done(&format!("printf clip > \"$4/0\"\n{told}{told}")), bad),
            ("menu-one-path", done(&format!("printf clip > \"$4/0\"\nprintf clip > \"$4/1\"\n{told}{twin}")), bad),
            ("menu-too-many", done(&many), bad),
        ] {
            let (fetched, dir) = fetch(name, &body, LONG).await;
            assert_eq!(fetched.result, Err(FetchEnd::Fault(fault)), "{name}");
            assert_eq!(names(&dir.join("run")), [] as [String; 0], "{name}: nothing is left");
            std::fs::remove_dir_all(dir).unwrap();
        }
        // One that never ends is killed at the bound.
        let (fetched, dir) = fetch("menu-hangs", "exec sleep 100000\n", Duration::from_millis(1)).await;
        assert_eq!(fetched.result, Err(FetchEnd::Fault(MenuClipsFault::TimedOut)));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Beside its end: the last fault it told of, or the status it exited
    /// with when it said none, and each file it fetched.
    #[tokio::test]
    async fn what_the_helper_tells_comes_with_its_end() {
        use scryer_transcode_link::navigation_fault::NavigationFaultKind as Kind;
        let fault = |kind: Kind| format!("echo 'MENU_CLIPS_FAULT {{\"kind\":\"{}\",\"file\":\"VIDEO_TS/VIDEO_TS.VOB\"}}'\n", kind.code());
        let (first, last) = (fault(Kind::FileCutShort), fault(Kind::FileNotRead));
        let expected = clip(0, "VIDEO_TS/VTS_01_0.VOB", b"menu");
        let clip = tells(&expected);
        for (name, body, kind, exit, clips) in [
            ("menu-told", format!("{first}{clip}{last}echo MENU_CLIPS_DISC_UNREADABLE\nexit 1\n"), Some(Kind::FileNotRead), None, 1),
            // Not known to be why.
            ("menu-told-died", format!("{last}exit 7\n"), None, Some(7), 0),
            // Told of more than a menu has.
            ("menu-told-more", format!("{}echo MENU_CLIPS_NO_MENU\n", clip.repeat(MAX_CLIPS + 1)), None, None, MAX_CLIPS),
        ] {
            let (fetched, dir) = fetch(name, &body, LONG).await;
            let told = fetched.told;
            assert_eq!((told.fault.map(|fault| fault.kind), told.exit, told.clips.len()), (kind, exit, clips), "{name}");
            assert!(told.clips.iter().all(|clip| *clip == expected), "{name}");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn a_stopped_helper_ends_what_it_started_before_it_is_killed() {
        let (dir, worker) = stand_in("menu-stopped", "echo ready\ncat > /dev/null\n: > \"$0.ended\"\n");
        let stop = CancellationToken::new();
        let cmd = reader_command(&worker, &[], &[], true);
        let (ran, _) = run_asked_to_end(cmd, None, Some(LONG), &stop, |line| {
            if line.trim_end() == "ready" {
                stop.cancel();
            }
        })
        .await;
        assert!(matches!(ran, Ran::Cancelled), "{ran:?}");
        assert!(dir.join("menu-stopped.sh.ended").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// What it had fetched is gone, and nothing beside it.
    #[tokio::test]
    async fn a_fetch_stopped_in_a_file_leaves_none_of_it() {
        let (dir, worker) = stand_in("menu-partial", "printf part > \"$4/0\"\necho MENU_CLIPS_TO_FETCH 4096\n: > \"$0.begun\"\ncat > /dev/null\n");
        let run = dir.join("run");
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(run.join("neighbour"), b"kept").unwrap();
        let stop = CancellationToken::new();
        let fetch = fetcher(&dir, worker).fetch_on(true, LONG, &target(), wanted(), scratch(&run, ROOM), stop.clone());
        let begun = async {
            while !dir.join("menu-partial.sh.begun").exists() {
                tokio::task::yield_now().await;
            }
            stop.cancel();
        };
        let (fetched, ()) = tokio::time::timeout(LONG, async { tokio::join!(fetch, begun) }).await.expect("the fetch is stopped");
        assert_eq!(fetched.result, Err(FetchEnd::Pass(PassEnd::PassCancelled)));
        assert_eq!(names(&run), ["neighbour"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Sample with a helper that runs `body`; the run's folder is `run`.
    async fn sample(name: &str, body: &str, bound: Duration) -> (SamplesEnd, usize) {
        let (dir, worker) = stand_in(name, body);
        let run = dir.join("run");
        std::fs::create_dir_all(&run).unwrap();
        let (found, mut heard) = mpsc::channel(samples::MAX_SAMPLED);
        let end = fetcher(&dir, worker).sample_on(true, bound, &target(), [7; 32], scratch(&run, ROOM), (found, CancellationToken::new())).await;
        let mut count = 0;
        while heard.recv().await.is_some() {
            count += 1;
        }
        std::fs::remove_dir_all(dir).unwrap();
        (end, count)
    }

    const MISSING: &str = "echo 'EARLY_PREVIEW_SAMPLE {\"missing\":{\"title\":1,\"sample\":0,\"fault\":\"EARLY_PREVIEW_CLIP_UNREADABLE\"}}'\n";

    #[tokio::test]
    async fn a_sampling_ends_as_the_helper_says() {
        use EarlyPreviewFault as Fault;
        let many = MISSING.repeat(samples::MAX_SAMPLED + 1);
        for (name, body, bound, ended) in [
            (
                "samples-done",
                format!("test \"$1 $2 $6\" = \"early-previews-helper /dev/sr-synthetic-fixture {ROOM}\" && test -d \"$4\" && echo EARLY_PREVIEWS_DONE\n"),
                LONG,
                None,
            ),
            ("samples-limit", "echo EARLY_PREVIEW_TITLE_LIMIT\n".into(), LONG, Some(Fault::TitleLimit)),
            ("samples-died", "exit 9\n".into(), LONG, Some(Fault::HelperFailed)),
            ("samples-late", "cat > /dev/null\n".into(), Duration::ZERO, Some(Fault::TimedOut)),
            ("samples-many", format!("{many}echo EARLY_PREVIEWS_DONE\n"), LONG, Some(Fault::HelperFailed)),
        ] {
            assert_eq!(sample(name, &body, bound).await.0.ended, ended, "{name}");
        }
    }

    /// The helper waits for its end; what it told of before is there.
    #[tokio::test]
    async fn a_stopped_sampling_keeps_what_was_told() {
        let (dir, worker) = stand_in("samples-stopped", &format!("{MISSING}cat > /dev/null\n"));
        let run = dir.join("run");
        std::fs::create_dir_all(&run).unwrap();
        let ((found, mut heard), stop) = (mpsc::channel(4), CancellationToken::new());
        let sampling = fetcher(&dir, worker).sample_on(true, LONG, &target(), [7; 32], scratch(&run, ROOM), (found, stop.clone()));
        let hearing = async {
            let first = heard.recv().await;
            stop.cancel();
            (first, heard.recv().await)
        };
        let (end, (first, second)) = tokio::time::timeout(LONG, async { tokio::join!(sampling, hearing) }).await.expect("the sampling is stopped");
        assert_eq!(end.ended, Some(EarlyPreviewFault::Stopped));
        assert!(matches!(first, Some(Sampled::Missing(_))) && second.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Two files of six units, as a helper is asked for them.
    fn range_files() -> Vec<RangeFile> {
        let range = |offset| scryer_transcode_command::MergedRange { path: "BDMV/STREAM/00001.m2ts".into(), offset, length: 4 };
        (0..2).map(|index| RangeFile { index, range: range(u64::from(index) * 100) }).collect()
    }

    /// The line of a script that tells of file `index`.
    fn tells_range(index: u32, outcome: RangeOutcome) -> String {
        let range = &range_files()[(index % 2) as usize].range;
        let result = scryer_transcode_link::clip_ranges::RangeResult::new(index, range, outcome);
        format!("echo 'CLIP_RANGE {}'\n", serde_json::to_string(&result).unwrap())
    }

    /// Read [`range_files`] with a helper that runs `body`: the end, how many
    /// bytes were told of, and the files told of.
    async fn ranges_by(name: &str, body: &str, time: RangeTime, stop: CancellationToken) -> (RangesEnd, u64, Vec<u32>) {
        let (dir, worker) = stand_in(name, body);
        let run = dir.join("run");
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(run.join("neighbour"), b"kept").unwrap();
        let (read, told) = tokio::sync::watch::channel(0);
        let (files, mut heard) = mpsc::channel(2);
        let events = RangeEvents { read, files };
        let end = fetcher(&dir, worker).read_ranges_on(true, time, &target(), [7; 32], (range_files(), scratch(&run, 8)), (events, stop)).await;
        let mut files = Vec::new();
        while let Some(result) = heard.recv().await {
            files.push(result.index);
        }
        let mut left = names(&run);
        left.sort();
        assert_eq!(left, ["clip-ranges", "neighbour"], "{name}: its record is gone and nothing else is");
        std::fs::remove_dir_all(dir).unwrap();
        (end, *told.borrow(), files)
    }

    const LONG_READ: RangeTime = RangeTime { bound: LONG, first: LONG, stall: LONG };

    #[tokio::test]
    async fn a_read_of_ranges_ends_as_the_helper_says() {
        use RangeOutcome as Of;
        let both = [tells_range(0, Of::VouchedByReader), tells_range(1, Of::SyncLost)].concat();
        // Until it is asked to stop.
        let hangs = "cat > /dev/null\n";
        let now = Duration::from_millis(1);
        for (name, body, time, ended, files) in [
            (
                "ranges-done",
                format!(
                    "test \"$1 $2\" = \"clip-ranges-helper /dev/sr-synthetic-fixture\" && grep -q 00001.m2ts \"$4/list.json\" || exit 1\n{both}echo CLIP_RANGES_READ 8\necho CLIP_RANGES_READ 4\necho CLIP_RANGES_DONE\n"
                ),
                LONG_READ,
                None,
                vec![0, 1],
            ),
            ("ranges-one-untold", format!("{}echo CLIP_RANGES_DONE\n", tells_range(0, Of::VouchedByReader)), LONG_READ, Some(Of::HelperFailed), vec![0]),
            (
                "ranges-not-asked",
                format!("{both}{}echo CLIP_RANGES_DONE\n", tells_range(2, Of::VouchedByReader)),
                LONG_READ,
                Some(Of::HelperFailed),
                vec![0, 1],
            ),
            ("ranges-twice", format!("{both}{both}echo CLIP_RANGES_DONE\n"), LONG_READ, Some(Of::HelperFailed), vec![0, 1]),
            ("ranges-ended", format!("{}echo RANGE_LIBRARY_ENDED\n", tells_range(0, Of::LibraryEnded)), LONG_READ, Some(Of::LibraryEnded), vec![0]),
            ("ranges-died", "exit 9\n".into(), LONG_READ, Some(Of::HelperFailed), vec![]),
            ("ranges-never-begun", hangs.into(), RangeTime { first: now, ..LONG_READ }, Some(Of::TimedOut), vec![]),
            ("ranges-stalled", format!("echo CLIP_RANGES_READ 1\n{hangs}"), RangeTime { stall: now, ..LONG_READ }, Some(Of::TimedOut), vec![]),
            ("ranges-too-long", hangs.into(), RangeTime { bound: now, ..LONG_READ }, Some(Of::TimedOut), vec![]),
        ] {
            let (end, read, told) = ranges_by(name, &body, time, CancellationToken::new()).await;
            assert_eq!((end.ended, told), (ended, files), "{name}");
            if name == "ranges-done" {
                assert_eq!(read, 8, "what was read does not go back");
            }
        }
    }

    #[tokio::test]
    async fn a_read_of_ranges_that_cannot_be_is_not_begun() {
        let (dir, worker) = stand_in("ranges-refused", "touch \"$0.ran\"\n");
        let with = fetcher(&dir, worker);
        let without =
            LibraryFetcher { makemkv: Arc::new(MakeMkv { home: None, stated_registered: false, ..(*with.makemkv).clone() }), program: with.program.clone() };
        let stopped = CancellationToken::new();
        stopped.cancel();
        for (by, supported, room, stop, ended) in [
            (&with, false, 8, CancellationToken::new(), RangeOutcome::LibraryMissing),
            (&without, true, 8, CancellationToken::new(), RangeOutcome::NoRegistration),
            (&with, true, 7, CancellationToken::new(), RangeOutcome::NoRoom),
            (&with, true, 8, stopped, RangeOutcome::Stopped),
        ] {
            let events = RangeEvents { read: tokio::sync::watch::channel(0).0, files: mpsc::channel(2).0 };
            let end = by.read_ranges_on(supported, LONG_READ, &target(), [7; 32], (range_files(), scratch(&dir, room)), (events, stop)).await;
            assert_eq!(end, RangesEnd::of(ended));
        }
        assert!(!dir.join("ranges-refused.sh.ran").exists() && !dir.join("clip-ranges").exists());

        // It is announced with the library in its place only.
        assert!(!with.reads_ranges_on(true));
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::create_dir_all(dir.join("lib")).unwrap();
        std::fs::write(dir.join("lib").join(helper::LIBRARY), b"library").unwrap();
        assert!(with.reads_ranges_on(true));
        assert!(!with.reads_ranges_on(false) && !without.reads_ranges_on(true));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_library_is_looked_for_where_each_system_has_it() {
        let paths = |install: Install, program: &str| install.libraries(Path::new(program)).iter().map(|path| path.display().to_string()).collect::<Vec<_>>();
        assert_eq!(paths(Install::LINUX, "/synthetic/bin/makemkvcon"), ["/synthetic/bin/../lib/libmmbd.so.0", "libmmbd.so.0"]);
        assert_eq!(paths(Install::WINDOWS, "/synthetic/makemkvcon64.exe"), ["/synthetic/libmmbd64.dll"]);
        assert_eq!(
            paths(Install::MACOS, "/synthetic/MakeMKV.app/Contents/MacOS/makemkvcon"),
            ["/synthetic/MakeMKV.app/Contents/MacOS/../lib/libmmbd_new.dylib"]
        );
        // A program known by its name only has no folder to look beside.
        for program in ["makemkvcon", ""] {
            assert_eq!(paths(Install::LINUX, program), ["libmmbd.so.0"]);
            assert_eq!(paths(Install::MACOS, program), Vec::<String>::new());
        }
        // The library could not take this one's path.
        let long = format!("/{}/makemkvcon", "x".repeat(MAX_PROGRAM_PATH));
        for install in [Install::LINUX, Install::MACOS, Install::WINDOWS] {
            assert_eq!(paths(install, &long), Vec::<String>::new());
        }
    }

    /// The bundle's library is found and announced beside the program in it,
    /// and through a link to that program from elsewhere.
    #[cfg(unix)]
    #[test]
    fn an_app_bundles_library_is_found_through_a_link_to_its_program() {
        let (dir, _) = stand_in("menu-bundle", "");
        let (contents, elsewhere) = (dir.join("MakeMKV.app/Contents"), dir.join("elsewhere"));
        for folder in [contents.join("MacOS"), contents.join("lib"), elsewhere.clone()] {
            std::fs::create_dir_all(folder).unwrap();
        }
        let (program, library) = (contents.join("MacOS/makemkvcon"), contents.join("lib").join(Install::MACOS.library));
        std::fs::write(&program, b"program").unwrap();
        let link = elsewhere.join("makemkvcon");
        std::os::unix::fs::symlink(&program, &link).unwrap();
        let found = |program: &Path| Install::MACOS.libraries(program).into_iter().find(|library| library.is_file());
        assert_eq!([found(&program), found(&link)], [None, None], "there is none yet");
        std::fs::write(&library, b"library").unwrap();
        for program in [&program, &link] {
            assert_eq!(std::fs::canonicalize(found(program).unwrap()).unwrap(), std::fs::canonicalize(&library).unwrap());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A floor, and the bytes at a slow drive's rate, within the whole.
    #[tokio::test]
    async fn a_step_of_a_fetch_has_time_for_its_bytes() {
        let time = FetchTime::start(FETCH_STEP_BOUND);
        let from = time.by - FETCH_BOUND;
        let secs = |bytes| (time.until(from, bytes) - from).as_secs();
        assert_eq!([0, SLOWEST_DRIVE * 100, 256 << 20].map(secs), [180, 280, 375]);
        // Most of a disc of two layers, more than an hour; a full one.
        assert_eq!([5_451_659_264, MAX_IMAGE, u64::MAX].map(secs), [4144, 6427, 6427]);
        // The three steps of a full disc end within the whole.
        assert_eq!(FETCH_BOUND, FETCH_STEP_BOUND * 2 + (time.until(from, MAX_IMAGE) - from));
        let late = time.by - Duration::from_secs(60);
        assert_eq!(time.until(late, MAX_IMAGE), time.by);
        assert_eq!(time.until(time.by, 0), time.by, "no step has time after the last");
    }

    #[tokio::test]
    async fn only_a_menu_to_decrypt_needs_a_registration() {
        for (name, body, expected) in [
            ("menu-free", format!("[ $# = 7 ] || exit 1\n{}", menu_script()), Ok(())),
            ("menu-library", "echo MENU_CLIPS_LIBRARY_MISSING\n".into(), Err(FetchEnd::Fault(MenuClipsFault::NoRegistration))),
            ("menu-image", "echo MENU_CLIPS_NEEDS_IMAGE 2048\n".into(), Err(FetchEnd::Fault(MenuClipsFault::NoRegistration))),
            ("menu-far", "echo MENU_CLIPS_NEEDS_IMAGE 8589934593\n".into(), Err(FetchEnd::Fault(MenuClipsFault::Scrambled))),
        ] {
            let (dir, worker) = stand_in(name, &body);
            let with = fetcher(&dir, worker);
            let makemkv = MakeMkv { home: None, stated_registered: false, ..(*with.makemkv).clone() };
            let without = LibraryFetcher { makemkv: Arc::new(makemkv), ..with };
            let fetched = without.fetch_on(true, LONG, &target(), wanted(), scratch(&dir, ROOM), CancellationToken::new()).await;
            assert_eq!(fetched.result, expected.map(|()| menu_file(&dir)), "{name}");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// The helper finds the menu scrambled, and once MakeMKV has written
    /// that much of the image, which it would go on writing, finds it there.
    #[tokio::test]
    async fn a_scrambled_dvd_menu_is_taken_from_the_start_of_makemkvs_image() {
        const LISTING: &str = "echo 'DRV:0,2,999,12,\"DRIVE\",\"DISC\",\"/dev/sr-synthetic-fixture\"'\n";
        // The first run leaves a file it had begun; the second is told what
        // room the image left.
        let helper = format!(
            "[ -e \"$5\" ] || {{ printf part > \"$4/0\"; echo MENU_CLIPS_TO_FETCH 4; echo 'MENU_CLIPS_FAULT {{\"kind\":\"NAV_FILE_NOT_READ\",\"file\":\"VIDEO_TS/VTS_01_0.VOB\"}}'; echo MENU_CLIPS_NEEDS_IMAGE 4096; exit 1; }}\n[ $(wc -c < \"$5\") -ge 4096 ] || exit 1\n[ -e \"$4/0\" ] && exit 1\n[ $(($6 + $(wc -c < \"$5\"))) = 5004 ] || {{ echo MENU_CLIPS_TO_FETCH 4; echo MENU_CLIPS_NO_ROOM; exit 1; }}\n{}",
            menu_script()
        );
        let write = "head -c 5000 /dev/zero > \"$into\"\n";
        let fault = |fault| Err(FetchEnd::Fault(fault));
        for (name, backup, room, expected) in [
            ("menu-goes-on", format!("{write}echo 'PRGV:1,1,65536'\nexec sleep 100000\n"), 5004, Ok(())),
            ("menu-short-disc", format!("{write}exit 0\n"), 5004, Ok(())),
            ("menu-too-short", "head -c 4095 /dev/zero > \"$into\"\nexit 0\n".into(), 5004, fault(MenuClipsFault::DecryptFailed)),
            ("menu-not-opened", "exit 1\n".into(), 5004, fault(MenuClipsFault::DecryptFailed)),
            // MakeMKV is not started for an image there is no room for.
            ("menu-no-room", format!("{write}: > \"$0.ran\"\n"), 4099, fault(MenuClipsFault::NoRoom)),
            // Its image took more than was asked of it.
            ("menu-no-room-left", format!("{write}exit 0\n"), 5003, fault(MenuClipsFault::NoRoom)),
        ] {
            let (dir, worker) = stand_in(name, &helper);
            let (bin, makemkvcon) =
                stand_in(&format!("{name}-bin"), &format!("case \"$*\" in *disc:9999*) {LISTING}exit 0;; esac\nfor into; do :; done\n{backup}"));
            let mut fetcher = fetcher(&dir, worker);
            fetcher.makemkv = Arc::new(MakeMkv { executable: makemkvcon, ..(*fetcher.makemkv).clone() });
            let run = dir.join("run");
            std::fs::create_dir_all(&run).unwrap();
            let steps = Arc::new(std::sync::Mutex::new(Vec::new()));
            let hears = steps.clone();
            let wanted = Wanted { image: Arc::new(move |step| hears.lock().unwrap().push(step)), ..wanted() };
            let fetched = fetcher.fetch_on(true, LONG, &target(), wanted, scratch(&run, room), CancellationToken::new()).await;
            let steps = steps.lock().unwrap().clone();
            let ended = match name {
                "menu-no-room" => None,
                "menu-goes-on" => Some((5000, ImageExit::Enough)),
                "menu-too-short" => Some((4095, ImageExit::Exited(Some(0)))),
                "menu-not-opened" => Some((0, ImageExit::Exited(Some(1)))),
                // It had enough as it ended.
                _ => Some((5000, ImageExit::Enough)),
            };
            if let Some((bytes, exit)) = ended {
                let [ImageStep::Started { need: 4096, file }, written @ .., ImageStep::Ended { bytes: last, need: 4096, exit: why, .. }] = &steps[..] else {
                    panic!("{name}: {steps:?}")
                };
                assert_eq!((file.as_deref(), *last, *why), (Some("VIDEO_TS/VTS_01_0.VOB"), bytes, exit), "{name}");
                assert!(written.iter().all(|step| matches!(step, ImageStep::Written { need: 4096, .. })), "{name}: {written:?}");
            } else {
                assert_eq!(steps, [], "{name}");
            }
            let left: &[&str] = if expected.is_ok() { &["menu-clips"] } else { &[] };
            assert_eq!(names(&run), left, "{name}: the image is gone");
            let lacked = match name {
                "menu-no-room" => Some(NoRoom { need: 4100, free: 4099 }),
                "menu-no-room-left" => Some(NoRoom { need: 5004, free: 5003 }),
                _ => None,
            };
            assert_eq!(fetched.told.room, lacked, "{name}");
            assert_eq!(fetched.result, expected.map(|()| menu_file(&run)), "{name}");
            assert!(!bin.join(format!("{name}-bin.sh.ran")).exists(), "{name}");
            std::fs::remove_dir_all(dir).unwrap();
            std::fs::remove_dir_all(bin).unwrap();
        }
    }

    #[tokio::test]
    async fn nothing_is_started_where_it_is_not_supported_or_stopped() {
        let (dir, worker) = stand_in("menu-unstarted", "touch \"$0.ran\"\n");
        let with = fetcher(&dir, worker);
        let run = |f: LibraryFetcher, supported| {
            let dir = dir.clone();
            async move { f.fetch_on(supported, LONG, &target(), wanted(), scratch(&dir, ROOM), CancellationToken::new()).await.result }
        };
        assert_eq!(run(with.clone(), false).await, Err(FetchEnd::Fault(MenuClipsFault::NotSupported)));
        let makemkv = MakeMkv { home: None, stated_registered: false, ..(*with.makemkv).clone() };
        let without = LibraryFetcher { makemkv: Arc::new(makemkv), ..with.clone() };
        assert_eq!(run(without, true).await, Err(FetchEnd::Fault(MenuClipsFault::HelperFailed)), "the helper is run: not every menu has to be decrypted");
        std::fs::remove_file(dir.join("menu-unstarted.sh.ran")).unwrap();
        let stopped = CancellationToken::new();
        stopped.cancel();
        assert_eq!(with.fetch_on(true, LONG, &target(), wanted(), scratch(&dir, ROOM), stopped).await.result, Err(FetchEnd::Pass(PassEnd::PassCancelled)));
        assert!(!dir.join("menu-unstarted.sh.ran").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_missing_helper_is_told_of_as_one_that_failed() {
        let (dir, program) = stand_in("menu-no-helper", "exit 0\n");
        let with = fetcher(&dir, program);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::create_dir_all(dir.join("lib")).unwrap();
        std::fs::write(dir.join("lib").join(Install::HERE.library), "a stand-in library").unwrap();
        assert!(with.reads_ranges_on(true));
        let gone = LibraryFetcher { program: dir.join("scryer-optical-makemkv"), ..with };
        assert!(!gone.reads_ranges_on(true));

        let fetched = gone.fetch_on(true, LONG, &target(), wanted(), scratch(&dir, ROOM), CancellationToken::new()).await;
        assert_eq!(fetched.result, Err(FetchEnd::Fault(MenuClipsFault::HelperFailed)));
        let (found, _) = mpsc::channel(1);
        let end = gone.sample_on(true, LONG, &target(), [7; 32], scratch(&dir, ROOM), (found, CancellationToken::new())).await;
        assert_eq!(end.ended, Some(EarlyPreviewFault::HelperFailed));
        let events = RangeEvents { read: tokio::sync::watch::channel(0).0, files: mpsc::channel(2).0 };
        let end = gone.read_ranges_on(true, LONG_READ, &target(), [7; 32], (range_files(), scratch(&dir, 8)), (events, CancellationToken::new())).await;
        assert_eq!(end.ended, Some(RangeOutcome::HelperFailed));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
