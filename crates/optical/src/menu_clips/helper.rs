//! The process that fetches a disc's menu clips: the helper program
//! ([`super::program`]) started with [`SUBCOMMAND`], the device, the disc's fingerprint, an empty
//! folder to fetch into, where the start of a decrypted image of the disc may
//! lie, how many bytes the folder may take, the language the menu is to be
//! drawn in, and the library's candidate paths. It streams each file into the folder a piece at a time, under a
//! number, and says how it ended in one line on standard output: "done", the
//! fault's code, or how much of the disc's start has to be decrypted first.
//! The library may write there too; every other line is ignored. Why a disc
//! did not open goes to standard error, for the log.
//!
//! What else it says on standard output is [`Told`]: how much it is to fetch,
//! before it reads any of it, each file it fetched, and what failed, typed,
//! before the end that is for it. The bytes themselves are only ever in the
//! folder.
//!
//! What it fetches is what the menu opens when it is read in that language
//! ([`menu_files`](crate::menu::menu_files)). The drawing reads it the same
//! way over the folder, and finds there every file it opens.
//!
//! The files a Blu-ray's Java menu is run from are copied first, as they are,
//! to a file beside the folder ([`crate::java_files`]). How that went
//! is a line of its own, said before anything else is tried: the worker has
//! them however the clips end.
//!
//! Of a DVD's menu files, one that shows a page comes whole. One that shows
//! none comes empty, and nothing is read for it: the menu is the same over an
//! empty file.
//!
//! A DVD's menu files are read from the disc as they are. Many protected
//! DVDs leave them clear. Where one is scrambled, it is read through libdvdcss
//! from there on (`super::descrambled`), which is part of this program and
//! needs nothing else on the machine. Only where that does not descramble it,
//! the helper says how far into the disc it reaches, and is started again
//! beside MakeMKV's image of that much ([`Overlaid`]): sector for sector the
//! disc, decrypted. This process, and libdvdcss with it, is done with the
//! drive before MakeMKV is started. A drive may hand out scrambled sectors as
//! they are, or refuse them
//! ([`IoFaultKind::CopyProtected`](scryer_transcode_link::navigation_fault::IoFaultKind::CopyProtected)):
//! either way the file is one to decrypt.
//!
//! Whatever the library starts is ended before this process is
//! ([`crate::decrypt::started`]): when the fetch is over, and when its
//! standard input closes, which is how the worker stops it.
use std::ffi::OsString;
use std::process::ExitCode;

use scryer_transcode_link::menu_clips::{MAX_MENU_FILE_BYTES, MenuClipsFault, fetched_length, is_dvd_menu};
use scryer_transcode_link::menu_pages::{MenuPagesFault, MenuPagesState};
use scryer_transcode_link::navigation_fault::NavigationFault;

use super::FetchedClip;

/// The worker's hidden first argument that starts the helper.
pub const SUBCOMMAND: &str = "menu-clips-helper";

/// MakeMKV's library, by the name its build for this system installs.
pub const LIBRARY: &str = super::Install::HERE.library;

const DONE: &str = "MENU_CLIPS_DONE";
/// The Java menu's files are copied.
const JAVA_COPIED: &str = "JAVA_MENU_FILES_COPIED";
/// Before a number of bytes.
const NEEDS_IMAGE: &str = "MENU_CLIPS_NEEDS_IMAGE ";
/// Before a [`NavigationFault`] as JSON.
const FAULT: &str = "MENU_CLIPS_FAULT ";
/// Before a [`NavigationFault`] as JSON.
const JAVA_FAULT: &str = "JAVA_MENU_FILE_FAULT ";
/// Before a [`FetchedClip`] as JSON.
const FETCHED: &str = "MENU_CLIPS_FETCHED ";
/// Before a number of bytes.
const TO_FETCH: &str = "MENU_CLIPS_TO_FETCH ";

/// What the helper says beside how it ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Told {
    /// What failed. The last one said is what its end is for, where that is
    /// no good one.
    Fault(NavigationFault),
    /// The disc's file the copy of the Java menu's files failed for. No end
    /// is for it.
    JavaFault(NavigationFault),
    /// A file is fetched.
    Clip(FetchedClip),
    /// The files fetched and to be fetched come to this many bytes, as far
    /// as is known. More may be said of a Blu-ray's later.
    ToFetch(u64),
}

/// What a line of its output tells, if it tells anything.
pub(super) fn told(line: &str) -> Option<Told> {
    let line = line.trim_end_matches(['\r', '\n']);
    let fault = |json| serde_json::from_str(json).ok().filter(|fault: &NavigationFault| fault.validate().is_ok());
    if let Some(json) = line.strip_prefix(FAULT) {
        return fault(json).map(Told::Fault);
    }
    if let Some(json) = line.strip_prefix(JAVA_FAULT) {
        return fault(json).map(Told::JavaFault);
    }
    if let Some(bytes) = line.strip_prefix(TO_FETCH) {
        return bytes.parse().ok().map(Told::ToFetch);
    }
    let clip: FetchedClip = serde_json::from_str(line.strip_prefix(FETCHED)?).ok()?;
    // Only a file a menu is drawn from, whose name is then a disc's, and as
    // much of it as is fetched, or a DVD's with no page.
    let pageless = clip.length == 0 && is_dvd_menu(&clip.path);
    let whole = clip.length <= MAX_MENU_FILE_BYTES && fetched_length(&clip.path, clip.listed) == Some(clip.length);
    (whole || pageless).then_some(Told::Clip(clip))
}

/// The line [`told`] reads `told` from.
fn told_line(told: &Told) -> Option<String> {
    match told {
        // Its JSON is one line: it has no text but a name that can be shown.
        Told::Fault(fault) => serde_json::to_string(fault).ok().map(|json| format!("{FAULT}{json}")),
        Told::JavaFault(fault) => serde_json::to_string(fault).ok().map(|json| format!("{JAVA_FAULT}{json}")),
        Told::Clip(clip) => serde_json::to_string(clip).ok().map(|json| format!("{FETCHED}{json}")),
        Told::ToFetch(bytes) => Some(format!("{TO_FETCH}{bytes}")),
    }
}

/// How the helper says it ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum End {
    /// The files are in the folder.
    Done,
    Fault(MenuClipsFault),
    /// The DVD's menu is scrambled, and ends this many bytes into the disc.
    NeedsImage(u64),
}

impl From<MenuClipsFault> for End {
    fn from(fault: MenuClipsFault) -> Self {
        Self::Fault(fault)
    }
}

/// The end a line of its output states, if it states one.
pub(super) fn said(line: &str) -> Option<End> {
    let line = line.trim_end_matches(['\r', '\n']);
    if line == DONE {
        return Some(End::Done);
    }
    match line.strip_prefix(NEEDS_IMAGE) {
        Some(bytes) => bytes.parse().ok().map(End::NeedsImage),
        None => MenuClipsFault::from_code(line).map(End::Fault),
    }
}

/// The line [`said`] reads `end` from.
fn line(end: End) -> String {
    match end {
        End::Done => DONE.to_owned(),
        End::Fault(fault) => fault.code().to_owned(),
        End::NeedsImage(bytes) => format!("{NEEDS_IMAGE}{bytes}"),
    }
}

/// How the copy of the Java menu's files went, if a line of its output
/// states it.
pub(super) fn said_java(line: &str) -> Option<Result<(), MenuPagesFault>> {
    let line = line.trim_end_matches(['\r', '\n']);
    if line == JAVA_COPIED {
        return Some(Ok(()));
    }
    match MenuPagesState::from(line.to_owned()) {
        MenuPagesState::Failed(fault) => Some(Err(fault)),
        MenuPagesState::Complete | MenuPagesState::Partial(_) | MenuPagesState::Unknown(_) => None,
    }
}

/// The line [`said_java`] reads `copied` from.
fn java_line(copied: Result<(), MenuPagesFault>) -> String {
    match copied {
        Ok(()) => JAVA_COPIED.to_owned(),
        Err(fault) => MenuPagesState::Failed(fault).code().to_owned(),
    }
}

pub(super) fn hex(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(super) fn from_hex(text: &str) -> Option<[u8; 32]> {
    let mut bytes = [0; 32];
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    for (n, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(2 * n..2 * n + 2)?, 16).ok()?;
    }
    Some(bytes)
}

/// Run the helper with the arguments after [`SUBCOMMAND`].
pub fn main(args: impl Iterator<Item = OsString>) -> ExitCode {
    use crate::decrypt::started;
    let (end, disc, code) = match if started::own() { fetch_to_folder(args) } else { Err(MenuClipsFault::HelperFailed.into()) } {
        Ok(disc) => (End::Done, disc, ExitCode::SUCCESS),
        Err(end) => (end, None, ExitCode::FAILURE),
    };
    // The files are written; closing the disc comes after it is said.
    say(&line(end));
    drop(disc);
    started::end();
    code
}

pub(super) fn say(line: &str) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    // With nobody to tell, there is nothing more to do.
    let _ = writeln!(out, "{line}").and_then(|()| out.flush());
}

/// Fetch into the named folder, giving back what must still be closed.
fn fetch_to_folder(mut args: impl Iterator<Item = OsString>) -> Result<Option<crate::decrypt::library::Mmbd>, End> {
    use std::cell::{Cell, RefCell};
    use std::path::PathBuf;

    use mediaprobe::DiscReader;

    use super::descrambled::is_dvd;
    use super::device;
    use crate::decrypt::library::Mmbd;
    use crate::java_files;
    use crate::reader::image::Tracked;
    use crate::unread::io_fault;
    use scryer_transcode_link::menu_pages::{DiscLanguage, NoPage};
    use scryer_transcode_link::navigation_fault::NavigationFaultKind;

    let tell = |told: Told| {
        if let Some(line) = told_line(&told) {
            say(&line);
        }
    };
    let unreadable = |kind| {
        move |error: std::io::Error| {
            tell(Told::Fault(NavigationFault { io: Some(io_fault(&error)), ..NavigationFault::new(kind) }));
            MenuClipsFault::DiscUnreadable
        }
    };
    let mut next = || args.next().ok_or(MenuClipsFault::HelperFailed);
    let drive = PathBuf::from(next()?);
    let fingerprint = next()?.to_str().and_then(from_hex).ok_or(MenuClipsFault::HelperFailed)?;
    let into = PathBuf::from(next()?);
    let image = std::fs::File::open(next()?).ok();
    let room = next()?.to_str().and_then(|bytes| bytes.parse().ok()).ok_or(MenuClipsFault::HelperFailed)?;
    let language = match next()?.to_str().ok_or(MenuClipsFault::HelperFailed)? {
        super::ANY_LANGUAGE => None,
        code => Some(DiscLanguage::new(code).ok_or(MenuClipsFault::HelperFailed)?.to_string()),
    };
    let libraries: Vec<PathBuf> = args.map(PathBuf::from).collect();
    let imaged = image.is_some();
    let opened = device::open_descrambled(&drive).and_then(|(disc, dvd)| {
        let disc = Overlaid::new(disc, image)?;
        let given = disc.given.clone();
        Tracked::new(disc).map(|(disc, span)| (disc, span, given, dvd))
    });
    let (disc, span, given, dvd) = opened.map_err(unreadable(NavigationFaultKind::DeviceNotOpened))?;
    let disc = DiscReader::open(disc, 0).map_err(unreadable(NavigationFaultKind::FileSystemNotRead))?;
    dvd.set(is_dvd(&disc));
    let open = || Mmbd::open(&libraries, &drive).inspect_err(|fault| eprintln!("the library did not open the disc: {fault:?}"));
    let out = Out { folder: &into, room: Cell::new(room), create: device::create, tell: &tell };
    let java = |disc: &RefCell<DiscReader<_>>| {
        let Some(listed) = java_files::listed(disc) else { return };
        let copied = listed
            .map_err(NoPage::from)
            .and_then(|files| java_files::copy_within(disc, &files, &out.room, &into.with_file_name(super::JAVA_FILE), device::create));
        say(&java_line(copied.map_err(|NoPage { fault, file }| {
            if let Some(file) = file {
                tell(Told::JavaFault(file));
            }
            fault
        })));
    };
    let asked = Asked { fingerprint, language: language.as_deref() };
    fetch(disc, (&span, &given), asked, |disc| device::navigation(&drive, disc), open, java, &out).map_err(|end| match end {
        // What the image holds is decrypted, and there is no other way.
        End::NeedsImage(_) if imaged => End::Fault(MenuClipsFault::Scrambled),
        end => end,
    })
}

pub(super) use fetching::*;

mod fetching {
    use std::cell::{Cell, RefCell};
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::fs::File;
    use std::io::{self, Read, Seek, SeekFrom, Write};
    use std::path::Path;
    use std::rc::Rc;
    use std::time::Instant;

    use mediaprobe::DiscReader;
    use scryer_transcode_link::checkin::DiscFormat;
    use scryer_transcode_link::menu_clips::{MAX_CLIP_BYTES, MAX_CLIPS, MAX_MENU_FILE_BYTES, MAX_MENU_FILES_BYTES, MenuClipsFault, fetched_length};
    use scryer_transcode_link::messages::PassEnd;
    use scryer_transcode_link::navigation_fault::{IoFault, IoFaultKind, NavigationFault, NavigationFaultKind};

    use super::{End, FetchedClip, Told};
    use crate::DiscFolder;
    use crate::decrypt::{Decrypting, Decryptor, DriveFault, OpenFault, RangeFault, UNIT};
    use crate::device_folder::Folder;
    use crate::dvd_sectors::{SECTOR, is_scrambled, navigation_pack};
    use crate::menu::{MenuFiles, Streams, menu_files};
    use crate::navigation;
    use crate::reader::format_of;
    use crate::reader::image::Span;

    /// The most sectors a drive may refuse while a DVD's menu is looked for:
    /// 128 MiB of cells that show no button. [`super::super::FETCH_STEP_BOUND`]
    /// bounds the time.
    const MAX_REFUSED: u32 = 64 << 10;

    /// The disc, with what `image` holds of its start in place of its own
    /// sectors. The image's length is not trusted to be of whole sectors.
    pub(crate) struct Overlaid<D, I> {
        disc: D,
        image: Option<I>,
        /// How much of the disc's start is read from the image.
        held: u64,
        at: u64,
        /// How many bytes were read from the image.
        pub(crate) given: Rc<Cell<u64>>,
    }

    impl<D: Seek, I: Seek> Overlaid<D, I> {
        pub(crate) fn new(mut disc: D, mut image: Option<I>) -> io::Result<Self> {
            let at = disc.stream_position()?;
            let held = image.as_mut().map(|image| image.seek(SeekFrom::End(0))).transpose()?.unwrap_or(0);
            Ok(Self { disc, image, held: held - held % SECTOR as u64, at, given: Rc::default() })
        }
    }

    impl<D: Read + Seek, I: Read + Seek> Read for Overlaid<D, I> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let read = match &mut self.image {
                Some(image) if self.at < self.held => {
                    let n = usize::try_from(self.held - self.at).unwrap_or(usize::MAX).min(buf.len());
                    image.seek(SeekFrom::Start(self.at))?;
                    let read = image.read(&mut buf[..n])?;
                    self.given.set(self.given.get().saturating_add(read as u64));
                    read
                }
                _ => {
                    self.disc.seek(SeekFrom::Start(self.at))?;
                    self.disc.read(buf)?
                }
            };
            self.at = self.at.saturating_add(read as u64);
            Ok(read)
        }
    }

    impl<D: Seek, I> Seek for Overlaid<D, I> {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.at = match to {
                SeekFrom::Current(by) => self.at.checked_add_signed(by).ok_or(io::ErrorKind::InvalidInput)?,
                to => self.disc.seek(to)?,
            };
            Ok(self.at)
        }
    }

    /// Whether a navigation pack's `data` highlights buttons. The menu's
    /// reader takes every such one for a page; one not seen here costs reads
    /// and no page.
    fn highlighted(data: &[u8]) -> bool {
        let byte = |n: usize| data.get(n).copied().unwrap_or_default();
        byte(0x61) & 3 != 0 && byte(0x71) != 0
    }

    /// What is known of a DVD's file the drive refused sectors of. Nothing
    /// more is asked for while pages are looked for.
    enum Settled {
        /// It shows a page.
        Page,
        /// Not even its navigation packs were handed out, the first sector
        /// refused so: it may show pages, and an image has to say.
        Blind(DriveFault),
    }

    /// Whether the drive would not hand out what the disc's protection
    /// covers.
    pub(crate) fn refused(fault: &RangeFault) -> bool {
        matches!(fault, RangeFault::DiscUnreadable(DriveFault { io: Some(IoFault { kind: IoFaultKind::CopyProtected, .. }), .. }))
    }

    /// How a fetch that met it ended.
    fn fault_of(fault: RangeFault) -> MenuClipsFault {
        match fault {
            RangeFault::NotOnDisc => MenuClipsFault::ClipNotFound,
            // A disc's own clips are of whole units.
            RangeFault::NotWholeUnits | RangeFault::DiscUnreadable(_) => MenuClipsFault::DiscUnreadable,
            RangeFault::Open(OpenFault::LibraryMissing) => MenuClipsFault::LibraryMissing,
            RangeFault::Open(OpenFault::LibraryNotLoaded) => MenuClipsFault::LibraryNotLoaded,
            RangeFault::Open(OpenFault::NotOpened(_)) => MenuClipsFault::OpenFailed,
            RangeFault::DecryptFailed { .. } | RangeFault::SyncLost { .. } => MenuClipsFault::DecryptFailed,
            RangeFault::HelperEnded => MenuClipsFault::HelperFailed,
        }
    }

    /// How a fetch that could not write a file ended.
    pub(crate) fn not_written(error: io::Error) -> MenuClipsFault {
        match error.kind() {
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded | io::ErrorKind::FileTooLarge => MenuClipsFault::NoRoom,
            _ => MenuClipsFault::HelperFailed,
        }
    }

    /// What a fetch is for.
    #[derive(Clone, Copy)]
    pub(crate) struct Asked<'a> {
        /// The disc's.
        pub(crate) fingerprint: [u8; 32],
        /// The one the menu is to be drawn in, two letters.
        pub(crate) language: Option<&'a str>,
    }

    /// Where a fetch puts what it brings, and who hears of it.
    pub(crate) struct Out<'a> {
        /// An empty folder of its own.
        pub(crate) folder: &'a Path,
        /// The most bytes it may put there. What the copy of the Java menu's
        /// files takes beside the folder is off it.
        pub(crate) room: Cell<u64>,
        /// Makes a new file, to be written and read.
        pub(crate) create: fn(&Path) -> io::Result<File>,
        /// Hears of each file fetched and of each fault; the last of those
        /// is what an end that is no good one is for, if any is.
        pub(crate) tell: &'a dyn Fn(Told),
    }

    /// Fetch the menu's clips from `disc`, which must be the one `asked` for,
    /// into the folder of `out`, and give back the opened decryptor, for the
    /// caller to close. `java` is given a Blu-ray's disc once that is known,
    /// before its clips are looked for, to copy what its Java menu needs.
    /// `open` is called at most once, for the first clip of a Blu-ray: a
    /// DVD's menu is read as `disc` gives it. `span` is where `disc` was
    /// read, and `given` how much of that an image gave. `navigation_of` is
    /// the folder the disc's navigation is taken from, over `disc`: as the
    /// worker took it, for the fingerprint to be the same.
    pub(crate) fn fetch<R: Read + Seek + 'static, F: DiscFolder, D: Decryptor>(
        disc: DiscReader<R>,
        (span, given): (&Cell<Option<Span>>, &Cell<u64>),
        asked: Asked<'_>,
        navigation_of: impl FnOnce(Folder<R>) -> F,
        open: impl FnMut() -> Result<D, OpenFault>,
        java: impl FnOnce(&RefCell<DiscReader<R>>),
        out: &Out<'_>,
    ) -> Result<Option<D>, End> {
        let tell = out.tell;
        let disc = Rc::new(RefCell::new(disc));
        let frame = navigation::encode(&navigation_of(Folder(disc.clone())), Some(asked.fingerprint), &|| false).map_err(|unread| {
            if let Some(fault) = unread.fault {
                tell(Told::Fault(fault));
            }
            match unread.end {
                PassEnd::PassDiscTooLarge => MenuClipsFault::TooLarge,
                _ => MenuClipsFault::DiscUnreadable,
            }
        })?;
        let nav = navigation::decode(&frame).map_err(|_| {
            tell(Told::Fault(NavigationFault::new(NavigationFaultKind::FrameNotDecoded)));
            MenuClipsFault::DiscUnreadable
        })?;
        let listed: HashMap<&str, u64> =
            nav.entries.iter().filter(|e| scryer_transcode_command::disc_stream_file(&e.path)).map(|e| (e.path.as_str(), e.length)).collect();
        let dvd = match format_of(listed.keys().copied()) {
            DiscFormat::BluRay | DiscFormat::Uhd => false,
            DiscFormat::Dvd => true,
            DiscFormat::Unknown => return Err(MenuClipsFault::NoMenu.into()),
        };
        let listed = listed.into_iter().map(|(path, length)| (path.to_owned(), length)).collect();
        if !dvd {
            java(&disc);
        }
        let mut clips = Clips {
            dvd,
            disc: Decrypting::new(disc.clone(), listed, open),
            given,
            out,
            files: 0,
            got: HashMap::new(),
            bytes: 0,
            told: 0,
            fault: None,
            packed: HashSet::new(),
            settled: BTreeMap::new(),
            refused: 0,
        };
        let found = menu_files(&nav, &mut clips, asked.language);
        if let Some(fault) = clips.fault {
            return Err(fault.into());
        }
        let blind = clips.settled.iter().find_map(|(path, settled)| match settled {
            Settled::Blind(fault) => Some((path, *fault)),
            Settled::Page => None,
        });
        if let Some((path, fault)) = blind {
            // Which pages there are is not known, and is not guessed at.
            let fault = clips.failed(path, RangeFault::DiscUnreadable(fault));
            let mut reach = Reach::default();
            for path in clips.settled.keys() {
                reach.take(path, clips.end(path, span)?);
            }
            reach.name(&clips, path);
            return Err(if reach.end > 0 { End::NeedsImage(reach.end) } else { fault.into() });
        }
        let (opened, backgrounds, pages) = match found {
            MenuFiles::Found { clips, backgrounds, pages } => (clips, backgrounds, pages),
            MenuFiles::NoMenu => return Err(MenuClipsFault::NoMenu.into()),
            MenuFiles::Needs(_) | MenuFiles::Unreadable => return Err(MenuClipsFault::ClipNotFound.into()),
        };
        if dvd {
            // Which files have a page is known from the navigation packs,
            // which are never scrambled. Only those are read, and all of them
            // have to fit before any is.
            let pages: Vec<String> = pages.into_iter().collect();
            clips.plan(&pages)?;
            let mut reach = Reach::default();
            let mut last = "";
            for path in &pages {
                match clips.clip(path) {
                    Ok(()) => {}
                    Err(MenuClipsFault::Scrambled) => {
                        reach.take(path, clips.end(path, span)?);
                        last = path;
                        clips.fault = None;
                    }
                    Err(fault) => return Err(fault.into()),
                }
            }
            if reach.end > 0 {
                reach.name(&clips, last);
                return Err(End::NeedsImage(reach.end));
            }
            for path in opened.iter().filter(|path| !pages.contains(path)) {
                clips.pageless(path)?;
            }
        }
        // A page's background is a video. It is worth having only whole,
        // and the menu is drawn without it.
        for path in backgrounds {
            if clips.disc.listed(&path).is_some_and(|length| length <= MAX_CLIP_BYTES && clips.fits(length)) {
                let _ = clips.clip(&path);
            }
        }
        Ok(clips.disc.into_decryptor())
    }

    /// How much of a disc's start has to be decrypted.
    #[derive(Default)]
    struct Reach {
        /// Where the file furthest into the disc ends.
        end: u64,
        path: String,
    }

    impl Reach {
        fn take(&mut self, path: &str, end: u64) {
            if end > self.end {
                *self = Self { end, path: path.to_owned() };
            }
        }

        /// Tell of the file it is for, unless that is `last`, which was the
        /// last one told of.
        fn name<R: Read + Seek, D: Decryptor, O: FnMut() -> Result<D, OpenFault>>(&self, clips: &Clips<'_, R, D, O>, last: &str) {
            if self.end > 0 && self.path != last {
                clips.tell_of(&self.path, NavigationFaultKind::FileNotRead, None, Some(IoFault { kind: IoFaultKind::CopyProtected, code: None }));
            }
        }
    }

    /// A file being fetched.
    struct Written {
        file: File,
        length: u64,
        hash: blake3::Hasher,
    }

    impl Written {
        fn put(&mut self, piece: &[u8]) -> Result<(), MenuClipsFault> {
            self.file.write_all(piece).map_err(not_written)?;
            self.hash.update(piece);
            self.length = self.length.saturating_add(piece.len() as u64);
            Ok(())
        }
    }

    /// The disc's clips, each read, decrypted and written to its file, up to
    /// [`fetched_length`], when the menu first opens it, and read back from
    /// there. A DVD's are read where the menu looks, and whole once its pages
    /// are known.
    struct Clips<'a, R, D, O> {
        dvd: bool,
        disc: Decrypting<R, D, O>,
        /// How many bytes an image of the disc gave.
        given: &'a Cell<u64>,
        out: &'a Out<'a>,
        /// How many files were begun: each one's name is its number.
        files: u32,
        /// Those that are whole, at most [`MAX_CLIPS`], open.
        got: HashMap<String, File>,
        /// Their bytes.
        bytes: u64,
        /// The most that was told is to be fetched.
        told: u64,
        /// The first fault met. Nothing is read after it.
        fault: Option<MenuClipsFault>,
        /// A DVD's files that gave a navigation pack.
        packed: HashSet<String>,
        settled: BTreeMap<String, Settled>,
        /// How many sectors the drive refused while pages were looked for.
        refused: u32,
    }

    impl<R: Read + Seek, D: Decryptor, O: FnMut() -> Result<D, OpenFault>> Clips<'_, R, D, O> {
        /// Tell of `kind` in the file at `path`.
        fn tell_of(&self, path: &str, kind: NavigationFaultKind, offset: Option<u64>, io: Option<IoFault>) {
            let fault = NavigationFault { length: self.disc.listed(path), offset, io, ..NavigationFault::new(kind) };
            (self.out.tell)(Told::Fault(fault.naming(path)));
        }

        /// Tell of `fault` in the file at `path`: how the fetch ends for it.
        fn failed(&self, path: &str, fault: RangeFault) -> MenuClipsFault {
            use NavigationFaultKind as Kind;
            match fault {
                RangeFault::NotOnDisc => self.tell_of(path, Kind::FileNotOpened, None, Some(IoFault { kind: IoFaultKind::NotFound, code: None })),
                RangeFault::DiscUnreadable(DriveFault { at, io: None }) => self.tell_of(path, Kind::FileCutShort, Some(at), None),
                RangeFault::DiscUnreadable(DriveFault { at, io }) => self.tell_of(path, Kind::FileNotRead, Some(at), io),
                RangeFault::NotWholeUnits | RangeFault::DecryptFailed { .. } | RangeFault::SyncLost { .. } => self.tell_of(path, Kind::FileNotRead, None, None),
                // The library's own, and no file's.
                RangeFault::Open(_) | RangeFault::HelperEnded => {}
            }
            if self.dvd && refused(&fault) { MenuClipsFault::Scrambled } else { fault_of(fault) }
        }

        /// The sectors of a DVD's file from `offset` as far as the drive
        /// hands them out, up to a page's highlight, and zeros for the rest,
        /// which are no pack. For finding the files with a page and nothing
        /// else: such a file is then read whole, which the same sectors fail.
        fn clear_sectors(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<(), MenuClipsFault> {
            buf.fill(0);
            let mut first = None;
            for (n, sector) in buf.chunks_mut(SECTOR).enumerate() {
                match self.disc.read(path, offset.saturating_add((n * SECTOR) as u64), sector) {
                    Ok(()) => {
                        let Some(data) = navigation_pack(sector) else { continue };
                        self.packed.insert(path.to_owned());
                        if highlighted(data) {
                            self.settled.insert(path.to_owned(), Settled::Page);
                            return Ok(());
                        }
                    }
                    Err(RangeFault::DiscUnreadable(fault)) if refused(&RangeFault::DiscUnreadable(fault)) && self.refused < MAX_REFUSED => {
                        self.refused += 1;
                        first.get_or_insert(fault);
                        sector.fill(0);
                    }
                    Err(fault) => return Err(self.failed(path, fault)),
                }
            }
            // A cell, where the first look at a file is, starts with a pack.
            if let (Some(fault), false) = (first, self.packed.contains(path)) {
                self.settled.insert(path.to_owned(), Settled::Blind(fault));
            }
            Ok(())
        }

        /// Whether a clip of `length` bytes may still be fetched.
        fn fits(&self, length: u64) -> bool {
            self.got.len() < MAX_CLIPS && self.bytes.saturating_add(length) <= MAX_MENU_FILES_BYTES.min(self.out.room.get())
        }

        /// Make sure, by their listed lengths, that the files at `paths` may
        /// be fetched beside those that were, and tell how much that is.
        fn plan(&mut self, paths: &[String]) -> Result<(), MenuClipsFault> {
            let (mut files, mut bytes) = (self.got.len(), self.bytes);
            for path in paths.iter().filter(|path| !self.got.contains_key(*path)) {
                let length = self.wanted(path)?;
                (files, bytes) = (files.saturating_add(1), bytes.saturating_add(length));
                if files > MAX_CLIPS || length > MAX_MENU_FILE_BYTES || bytes > MAX_MENU_FILES_BYTES {
                    self.tell_of(path, NavigationFaultKind::MenuFileTooLarge, None, None);
                    return Err(MenuClipsFault::TooLarge);
                }
            }
            if bytes > self.told {
                self.told = bytes;
                (self.out.tell)(Told::ToFetch(bytes));
            }
            if bytes > self.out.room.get() { Err(MenuClipsFault::NoRoom) } else { Ok(()) }
        }

        /// How much of the file at `path` is fetched.
        fn wanted(&self, path: &str) -> Result<u64, MenuClipsFault> {
            let wanted = self.disc.listed(path).and_then(|listed| fetched_length(path, listed));
            wanted.ok_or_else(|| self.failed(path, RangeFault::NotOnDisc))
        }

        /// Where on the disc the file at `path` ends.
        fn end(&self, path: &str, span: &Cell<Option<Span>>) -> Result<u64, MenuClipsFault> {
            let last = self.disc.listed(path).and_then(|listed| listed.checked_sub(1)).ok_or(MenuClipsFault::ClipNotFound)?;
            span.set(None);
            match self.disc.read(path, last - last % SECTOR as u64, &mut [0; 1]) {
                Ok(()) => {}
                // Where it was asked for is noted all the same.
                Err(fault) if refused(&fault) => {}
                Err(fault) => return Err(self.failed(path, fault)),
            }
            let end = span.get().ok_or(MenuClipsFault::DiscUnreadable)?.start;
            Ok(end.saturating_add(SECTOR as u64))
        }

        fn clip(&mut self, path: &str) -> Result<(), MenuClipsFault> {
            if self.got.contains_key(path) {
                return Ok(());
            }
            if let Some(fault) = self.fault {
                return Err(fault);
            }
            let fetched = self.fetched(path);
            self.fault = fetched.err();
            fetched
        }

        /// Bring an empty file for the DVD's at `path`, which the menu opens
        /// and finds no page in.
        fn pageless(&mut self, path: &str) -> Result<(), MenuClipsFault> {
            let listed = self.disc.listed(path).ok_or_else(|| self.failed(path, RangeFault::NotOnDisc))?;
            let (file, _) = self.begun()?;
            (self.out.tell)(Told::Clip(FetchedClip {
                file,
                path: path.to_owned(),
                listed,
                length: 0,
                blake3: *blake3::hash(&[]).as_bytes(),
                from_image: 0,
                millis: 0,
            }));
            Ok(())
        }

        /// A new file, under the next number.
        fn begun(&mut self) -> Result<(u32, File), MenuClipsFault> {
            let number = self.files;
            self.files = number.saturating_add(1);
            Ok((number, (self.out.create)(&self.out.folder.join(number.to_string())).map_err(not_written)?))
        }

        /// Fetch the file at `path` into one of its own, which is removed
        /// again when it does not come whole.
        fn fetched(&mut self, path: &str) -> Result<(), MenuClipsFault> {
            self.plan(&[path.to_owned()])?;
            let (started, before) = (Instant::now(), self.given.get());
            let (number, file) = self.begun()?;
            let at = self.out.folder.join(number.to_string());
            let Written { file, length, hash } = self.read(path, file).inspect_err(|_| {
                // Its own, made above; `read` has closed it.
                let _ = std::fs::remove_file(&at);
            })?;
            (self.out.tell)(Told::Clip(FetchedClip {
                file: number,
                path: path.to_owned(),
                listed: self.disc.listed(path).unwrap_or(length),
                length,
                blake3: *hash.finalize().as_bytes(),
                // The file system reader may read more than it was asked for.
                from_image: self.given.get().saturating_sub(before).min(length),
                millis: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            }));
            self.bytes = self.bytes.saturating_add(length);
            self.got.insert(path.to_owned(), file);
            Ok(())
        }

        fn read(&mut self, path: &str, file: File) -> Result<Written, MenuClipsFault> {
            let wanted = self.wanted(path)?;
            let mut to = Written { file, length: 0, hash: blake3::Hasher::new() };
            if self.dvd {
                let mut piece = vec![0; 256 * SECTOR];
                while to.length < wanted {
                    let (at, n) = (to.length, usize::try_from(wanted - to.length).unwrap_or(usize::MAX).min(piece.len()));
                    self.disc.read(path, at, &mut piece[..n]).map_err(|fault| self.failed(path, fault))?;
                    if piece[..n].as_chunks().0.iter().any(is_scrambled) {
                        let io = IoFault { kind: IoFaultKind::CopyProtected, code: None };
                        self.tell_of(path, NavigationFaultKind::FileNotRead, Some(at), Some(io));
                        return Err(MenuClipsFault::Scrambled);
                    }
                    to.put(&piece[..n])?;
                }
                return Ok(to);
            }
            // Whole units, so a clip cut to its start is still decrypted.
            let whole = wanted.next_multiple_of(UNIT as u64);
            let mut written = Ok(());
            let read = self.disc.range(path, 0..whole, |piece| {
                let left = usize::try_from(wanted - to.length).unwrap_or(usize::MAX).min(piece.len());
                if written.is_ok() {
                    written = to.put(&piece[..left]);
                }
            });
            read.map_err(|fault| self.failed(path, fault))?;
            written.map(|()| to)
        }
    }

    impl<R: Read + Seek, D: Decryptor, O: FnMut() -> Result<D, OpenFault>> Streams for Clips<'_, R, D, O> {
        fn ready(&mut self, _: &str) -> bool {
            true
        }

        fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
            if self.dvd {
                let left = self.disc.listed(path).unwrap_or_default().saturating_sub(offset);
                let n = usize::try_from(left).unwrap_or(usize::MAX).min(buf.len());
                if self.fault.is_some() {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                if self.settled.contains_key(path) {
                    buf[..n].fill(0);
                    return Ok(n);
                }
                let read = match self.disc.read(path, offset, &mut buf[..n]) {
                    Ok(()) => {
                        if !self.packed.contains(path) && buf[..n].chunks(SECTOR).any(|sector| navigation_pack(sector).is_some()) {
                            self.packed.insert(path.to_owned());
                        }
                        Ok(())
                    }
                    Err(fault) if refused(&fault) => self.clear_sectors(path, offset, &mut buf[..n]),
                    Err(fault) => Err(self.failed(path, fault)),
                };
                read.map_err(|fault| {
                    self.fault = Some(fault);
                    io::ErrorKind::InvalidData
                })?;
                return Ok(n);
            }
            self.clip(path).map_err(|_| io::ErrorKind::InvalidData)?;
            let file = self.got.get_mut(path).ok_or(io::ErrorKind::NotFound)?;
            file.seek(SeekFrom::Start(offset))?;
            file.read(buf)
        }

        fn readable(&self, listed: u64) -> u64 {
            if self.dvd { listed } else { listed.min(MAX_CLIP_BYTES) }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::decrypt::{Decryptor, OpenFault, UNIT};
    use crate::device_folder::{Folder, Mounted};
    use crate::iso_fixture::iso;
    use crate::java_files::{self, JavaFiles};
    use crate::linux_sectors::{Ask, Asking, Withheld};
    use crate::menu::read_menu;
    use crate::menu_clips::descrambled::{self, stand::Does};
    use crate::menu_fixture::{self, DVD_MENU, EPISODE_CLIP, MENU_CLIP, dvd_menu, dvd_menu_disc, long_menu_clip, menu_clip, menu_disc, scrambled};
    use crate::reader::image::Tracked;
    use crate::tests::SCRAMBLED;
    use mediaprobe::DiscReader;
    use scryer_transcode_link::menu_clips::MAX_CLIP_BYTES;
    use scryer_transcode_link::menu_pages::NoPage;
    use scryer_transcode_link::navigation_fault::{IoFault, IoFaultKind, NavigationFaultKind};
    use std::cell::{Cell, RefCell};
    use std::io::{self, Cursor, Read, Seek, SeekFrom};
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// The disc's own cipher: every byte of a unit after its first sixteen
    /// is changed by the clip's number and the unit's place.
    struct Stand {
        fails: bool,
        wrong: bool,
        ended: bool,
    }

    fn cipher(clip: u32, offset: u64, unit: &mut [u8; UNIT]) {
        let key = 0x5a ^ clip as u8 ^ (offset / UNIT as u64) as u8;
        unit[16..].iter_mut().for_each(|b| *b ^= key);
    }

    impl Decryptor for Stand {
        fn decrypt(&mut self, clip: u32, offset: u64, unit: &mut [u8; UNIT]) -> bool {
            cipher(clip + u32::from(self.wrong), offset, unit);
            !self.fails
        }

        fn alive(&mut self) -> bool {
            !self.ended
        }
    }

    fn image(files: &[(&'static str, Vec<u8>)]) -> Vec<u8> {
        let mut files = files.to_vec();
        for (path, bytes) in &mut files {
            if let Some(clip) = path.strip_prefix("BDMV/STREAM/").and_then(|name| name.get(..5)).and_then(|n| n.parse().ok()) {
                for (n, unit) in bytes.as_chunks_mut::<UNIT>().0.iter_mut().enumerate() {
                    cipher(clip, (n * UNIT) as u64, unit);
                }
            }
        }
        iso(&files)
    }

    fn open(image: Vec<u8>) -> DiscReader<Cursor<Vec<u8>>> {
        DiscReader::open(Cursor::new(image), 0).unwrap()
    }

    fn fingerprint(image: &[u8]) -> [u8; 32] {
        fingerprint_of(open(image.to_vec()))
    }

    fn fingerprint_of<R: Read + Seek + 'static>(disc: DiscReader<R>) -> [u8; 32] {
        let folder = Folder(Rc::new(RefCell::new(disc)));
        let frame = crate::navigation::encode(&folder, None, &|| false).unwrap();
        crate::navigation::decode(&frame).unwrap().fingerprint
    }

    /// A folder to fetch into, gone when dropped.
    struct Into(PathBuf);

    impl Into {
        fn new() -> Self {
            static MADE: AtomicU32 = AtomicU32::new(0);
            let name = format!("scryer-txc-menu-into-{}-{}", std::process::id(), MADE.fetch_add(1, Ordering::Relaxed));
            let at = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&at);
            std::fs::create_dir(&at).unwrap();
            Self(at)
        }

        fn out<'a>(&'a self, room: u64, tell: &'a dyn Fn(Told)) -> Out<'a> {
            let create = |path: &Path| std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(path);
            Out { folder: &self.0, room: Cell::new(room), create, tell }
        }

        /// The files `told` names, each as it was told, and no other there.
        fn brought(&self, told: &[Told]) -> Vec<(String, Vec<u8>)> {
            let files = told.iter().filter_map(|told| match told {
                Told::Clip(clip) => {
                    let bytes = std::fs::read(self.0.join(clip.file.to_string())).unwrap();
                    assert_eq!((clip.length, clip.blake3), (bytes.len() as u64, *blake3::hash(&bytes).as_bytes()));
                    Some((clip.path.clone(), bytes))
                }
                Told::Fault(_) | Told::JavaFault(_) | Told::ToFetch(_) => None,
            });
            let files: Vec<_> = files.collect();
            assert_eq!(self.names().len(), files.len());
            files
        }

        fn names(&self) -> Vec<PathBuf> {
            std::fs::read_dir(&self.0).unwrap().map(|entry| entry.unwrap().path()).collect()
        }
    }

    impl Drop for Into {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The clips fetched, and how often the library was opened.
    fn fetched(files: &[(&'static str, Vec<u8>)], stand: impl Fn() -> Result<Stand, OpenFault>) -> (Result<Vec<(String, Vec<u8>)>, End>, u32) {
        let image = image(files);
        let opened = Cell::new(0);
        let print = fingerprint(&image);
        let (into, told) = (Into::new(), RefCell::new(Vec::new()));
        let tell = |line: Told| told.borrow_mut().push(line);
        let got = fetch(
            open(image),
            (&Cell::new(None), &Cell::new(0)),
            of(print),
            |disc| disc,
            || {
                opened.set(opened.get() + 1);
                stand()
            },
            |_| {},
            &into.out(u64::MAX, &tell),
        );
        if let Ok(library) = &got {
            assert_eq!(library.is_some(), opened.get() > 0, "the caller closes what was opened");
        }
        (got.map(|_| into.brought(&told.borrow())), opened.get())
    }

    /// The disc with `fingerprint`, its menu in no language asked for.
    fn of(fingerprint: [u8; 32]) -> Asked<'static> {
        Asked { fingerprint, language: None }
    }

    fn good() -> Result<Stand, OpenFault> {
        Ok(Stand { fails: false, wrong: false, ended: false })
    }

    #[test]
    fn only_the_menus_clip_is_fetched_decrypted() {
        let disc = menu_disc(300, 3);
        assert!(disc.iter().any(|(path, _)| *path == EPISODE_CLIP));
        let (clips, opened) = fetched(&disc, good);
        // No clip, and no backup. The disc reader lists every name in upper
        // case.
        assert_eq!(clips.unwrap(), [(MENU_CLIP.to_ascii_uppercase(), menu_clip(300))]);
        assert_eq!(opened, 1);
    }

    /// The navigation was taken from the mounted volume, whose names keep
    /// their letter case.
    #[test]
    fn a_mounted_discs_clip_is_fetched_under_the_volumes_name() {
        let files = menu_disc(300, 3);
        let root = std::env::temp_dir().join(format!("scryer-txc-menu-mounted-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (path, bytes) in &files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        let volume = || crate::volume::Tree { root: root.clone() };
        let navigation = crate::navigation::encode(&volume(), None, &|| false).unwrap();
        let print = crate::navigation::decode(&navigation).unwrap().fingerprint;
        let fetched = |files: &[(&'static str, Vec<u8>)]| -> Result<Vec<(String, Vec<u8>)>, End> {
            let mounted = |disc| Mounted { volume: volume(), disc };
            let (into, told) = (Into::new(), RefCell::new(Vec::new()));
            let tell = |line: Told| told.borrow_mut().push(line);
            let nowhere = (&Cell::new(None), &Cell::new(0));
            fetch(open(image(files)), nowhere, of(print), mounted, good, |_| {}, &into.out(u64::MAX, &tell))?;
            Ok(into.brought(&told.borrow()))
        };
        assert_eq!(fetched(&files), Ok(vec![(MENU_CLIP.to_owned(), menu_clip(300))]));
        // The contents are the device's: another disc is seen.
        let mut other = files.clone();
        *other[1].1.last_mut().unwrap() ^= 1;
        assert_eq!(fetched(&other), Err(MenuClipsFault::DiscUnreadable.into()));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn each_failure_is_its_own_fault() {
        let disc = menu_disc(300, 1);
        for (open, fault) in [
            (OpenFault::LibraryMissing, MenuClipsFault::LibraryMissing),
            (OpenFault::LibraryNotLoaded, MenuClipsFault::LibraryNotLoaded),
            (OpenFault::NotOpened(None), MenuClipsFault::OpenFailed),
        ] {
            assert_eq!(fetched(&disc, || Err(open)), (Err(fault.into()), 1));
        }
        assert_eq!(fetched(&disc, || Ok(Stand { ended: true, ..good()? })).0, Err(MenuClipsFault::HelperFailed.into()));
        assert_eq!(fetched(&disc, || Ok(Stand { fails: true, ..good()? })).0, Err(MenuClipsFault::DecryptFailed.into()));
        // Said to be decrypted, and not a transport stream.
        assert_eq!(fetched(&disc, || Ok(Stand { wrong: true, ..good()? })).0, Err(MenuClipsFault::DecryptFailed.into()));
        // No library is opened for a disc with nothing to fetch.
        assert_eq!(fetched(&menu_fixture::java_files(), good), (Err(MenuClipsFault::NoMenu.into()), 0));
        assert_eq!(fetched(&[("VIDEO_TS/VTS_01_1.VOB", vec![0; 2048])], good), (Err(MenuClipsFault::NoMenu.into()), 0));
        let mut cut = disc.clone();
        cut[1].1.truncate(12);
        assert_eq!(fetched(&cut, good), (Err(MenuClipsFault::ClipNotFound.into()), 0));
        // Another disc than the one asked for.
        let (into, nowhere) = (Into::new(), (&Cell::new(None), &Cell::new(0)));
        let java = |_: &RefCell<DiscReader<_>>| panic!("another disc's files");
        let other = fetch(open(image(&disc)), nowhere, of([0; 32]), |disc| disc, good, java, &into.out(u64::MAX, &|_| {}));
        assert_eq!(other.err(), Some(MenuClipsFault::DiscUnreadable.into()));
    }

    fn java_disc() -> Vec<(&'static str, Vec<u8>)> {
        let mut disc = menu_fixture::java_files();
        disc.extend([
            ("BDMV/BDJO/00000.bdjo", b"object".to_vec()),
            ("BDMV/JAR/00000.jar", vec![7; 600_000]),
            ("BDMV/AUXDATA/sound.bdmv", Vec::new()),
            ("CERTIFICATE/id.bdmv", b"id".to_vec()),
            ("BDMV/BACKUP/BDJO/00000.bdjo", b"object".to_vec()),
        ]);
        disc
    }

    /// How the clips and the copy of the Java menu's files ended.
    fn copied(files: &[(&'static str, Vec<u8>)]) -> (Result<(), End>, Option<Result<Vec<(String, Vec<u8>)>, NoPage>>) {
        let image = image(files);
        let print = fingerprint(&image);
        let mut copied = None;
        let java = |disc: &RefCell<DiscReader<_>>| {
            copied = java_files::listed(disc).map(|listed| {
                let mut out = Vec::new();
                java_files::copy(disc, &listed?, &mut out)?;
                Ok(JavaFiles::read(&*out).unwrap().into_files())
            });
        };
        let (into, nowhere) = (Into::new(), (&Cell::new(None), &Cell::new(0)));
        let clips = fetch(open(image), nowhere, of(print), |disc| disc, good, java, &into.out(u64::MAX, &|_| {})).map(|_| ());
        (clips, copied)
    }

    #[test]
    fn a_java_menus_files_are_copied_whether_or_not_the_disc_has_clips() {
        let disc = java_disc();
        let (clips, java) = copied(&disc);
        assert_eq!(clips, Err(MenuClipsFault::NoMenu.into()));
        let mut java = java.unwrap().unwrap();
        java.sort();
        // The disc reader lists every name in upper case.
        let mut expected: Vec<_> = disc
            .iter()
            .filter(|(path, _)| !path.contains("BACKUP") && !path.contains("STREAM"))
            .map(|(path, bytes)| (path.to_ascii_uppercase(), bytes.clone()))
            .collect();
        expected.sort();
        assert_eq!(java, expected);

        let mut both = menu_disc(300, 1);
        assert_eq!(copied(&both), (Ok(()), None), "a disc without a Java menu");
        both.push(("BDMV/BDJO/00000.bdjo", b"object".to_vec()));
        let (clips, java) = copied(&both);
        let paths: Vec<_> = java.unwrap().unwrap().into_iter().map(|(path, _)| path).collect();
        assert_eq!(clips, Ok(()));
        assert!(paths.iter().any(|path| path == "BDMV/BDJO/00000.BDJO") && paths.iter().all(|path| !path.contains("STREAM")), "{paths:?}");
    }

    #[test]
    fn java_menu_files_over_a_bound_leave_the_clips() {
        let mut disc = menu_disc(300, 1);
        disc.extend([("BDMV/BDJO/00000.bdjo", b"object".to_vec()), ("BDMV/JAR/00000.jar", vec![0; (64 << 20) + 1])]);
        assert_eq!(copied(&disc), (Ok(()), Some(Err(MenuPagesFault::LimitReached.into()))));
    }

    fn dvd(menu: impl Fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
        let mut files = dvd_menu_disc(100, 4);
        files.iter_mut().filter(|(path, _)| *path == DVD_MENU).for_each(|(_, bytes)| *bytes = menu(bytes));
        iso(&files)
    }

    /// The menu of `disc`, the start of whose decrypted image is `held`.
    fn dvd_fetched(disc: &[u8], held: Option<&[u8]>) -> Result<Vec<(String, Vec<u8>)>, End> {
        drive_fetched(disc, held, |_| None, u64::MAX).0
    }

    /// A drive with `disc`. A read that touches a sector `refuses` has an
    /// error for fails with it whole.
    struct Drive<F> {
        disc: Cursor<Vec<u8>>,
        refuses: F,
    }

    impl<F: Fn(&[u8]) -> Option<i32>> Read for Drive<F> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let (disc, at) = (self.disc.get_ref(), self.disc.position() as usize);
            let sectors = disc.get(at - at % 2048..(at + buf.len()).next_multiple_of(2048).min(disc.len())).unwrap_or_default();
            match sectors.chunks(2048).find_map(&self.refuses) {
                Some(code) => Err(io::Error::from_raw_os_error(code)),
                None => self.disc.read(buf),
            }
        }
    }

    impl<F> Seek for Drive<F> {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.disc.seek(to)
        }
    }

    type Fetched = (Result<Vec<(String, Vec<u8>)>, End>, Vec<Told>);

    /// The menu of `disc` from a drive that `refuses` sectors, into a folder
    /// with `room`, and what was told of it.
    fn drive_fetched(disc: &[u8], held: Option<&[u8]>, refuses: fn(&[u8]) -> Option<i32>, room: u64) -> Fetched {
        asked_fetched(disc, held, refuses, room, None)
    }

    /// [`drive_fetched`], the menu in `language`.
    fn asked_fetched(disc: &[u8], held: Option<&[u8]>, refuses: fn(&[u8]) -> Option<i32>, room: u64, language: Option<&str>) -> Fetched {
        source_fetched(disc, Drive { disc: Cursor::new(disc.to_vec()), refuses }, held, room, language)
    }

    /// [`asked_fetched`], from `drive`, which has `disc` in it.
    fn source_fetched<R: Read + Seek + 'static>(disc: &[u8], drive: R, held: Option<&[u8]>, room: u64, language: Option<&str>) -> Fetched {
        let print = fingerprint(disc);
        let source = Overlaid::new(drive, held.map(|held| Cursor::new(held.to_vec()))).unwrap();
        let given = source.given.clone();
        let (source, span) = Tracked::new(source).unwrap();
        let never = || -> Result<Stand, OpenFault> { panic!("the library is for Blu-rays") };
        let told = RefCell::new(Vec::new());
        let tell = |line: Told| told.borrow_mut().push(line);
        let java = |_: &RefCell<DiscReader<_>>| panic!("a DVD has no Java menu");
        let into = Into::new();
        let fetched = fetch(
            DiscReader::open(source, 0).unwrap(),
            (&span, &given),
            Asked { fingerprint: print, language },
            |disc| disc,
            never,
            java,
            &into.out(room, &tell),
        );
        let told = told.into_inner();
        let clips = fetched.map(|library| {
            assert!(library.is_none());
            into.brought(&told)
        });
        if matches!(clips, Err(End::Fault(_))) {
            assert_eq!(into.names(), [] as [PathBuf; 0], "no part of a file is left");
        }
        (clips, told)
    }

    /// The last fault told.
    fn why(told: &[Told]) -> Option<&NavigationFault> {
        told.iter().rev().find_map(|told| match told {
            Told::Fault(fault) => Some(fault),
            Told::JavaFault(_) | Told::Clip(_) | Told::ToFetch(_) => None,
        })
    }

    /// Whether `sector` is a pack [`scrambled`] scrambled.
    fn is_scrambled(sector: &[u8]) -> bool {
        sector[..4] == [0, 0, 1, 0xba] && sector[17] == 0xbd && sector[20] & 0x30 != 0
    }

    const DISC_MENU: &str = "VIDEO_TS/VIDEO_TS.VOB";

    /// What is brought of [`dvd`]: its page's file, and the one its menu
    /// opens for nothing, empty.
    fn dvd_files() -> Vec<(String, Vec<u8>)> {
        vec![(DVD_MENU.to_owned(), dvd_menu(100)), (DISC_MENU.to_owned(), Vec::new())]
    }

    #[test]
    fn a_dvds_clear_menu_file_is_brought_whole_and_one_without_a_page_empty() {
        let (clips, told) = drive_fetched(&dvd(<[u8]>::to_vec), None, |_| None, u64::MAX);
        assert_eq!(clips, Ok(dvd_files()));
        let [Told::ToFetch(_), Told::Clip(_), Told::Clip(pageless)] = &told[..] else { panic!("{told:?}") };
        assert_eq!((pageless.listed, pageless.length), (2048, 0));
    }

    /// `disc` with, of its stream files, those `brought` alone, as long as
    /// they came. It lists the others and panics when one is read.
    struct Brought {
        disc: Vec<(String, Vec<u8>)>,
        brought: Vec<(String, Vec<u8>)>,
    }

    /// The menu of `disc` in `language`, read from what was `brought`, or
    /// from all of it.
    fn read_from(disc: &[(&'static str, Vec<u8>)], brought: Option<Vec<(String, Vec<u8>)>>, language: Option<&str>) -> mediaprobe::DiscMenu {
        // The disc reader lists every name in upper case.
        let disc: Vec<_> = disc.iter().map(|(path, bytes)| (path.to_ascii_uppercase(), bytes.clone())).collect();
        let brought = brought.unwrap_or_else(|| disc.clone());
        read_menu(&mut Brought { disc, brought }, language)
    }

    impl mediaprobe::DiscFolder for Brought {
        fn list(&mut self, dir: &str) -> io::Result<Vec<mediaprobe::DiscFolderEntry>> {
            let inside = |path: &str| {
                let rest = if dir.is_empty() { Some(path) } else { path.strip_prefix(dir).and_then(|rest| rest.strip_prefix('/')) };
                rest.map(|rest| rest.split_once('/').map_or((rest.to_owned(), true), |(folder, _)| (folder.to_owned(), false)))
            };
            let entries: std::collections::BTreeMap<String, Option<u64>> = self
                .disc
                .iter()
                .filter_map(|(path, bytes)| {
                    let brought = self.brought.iter().find(|(brought, _)| brought == path);
                    let length = brought.map_or(bytes.len(), |(_, bytes)| bytes.len()) as u64;
                    inside(path).map(|(name, is_file)| (name, is_file.then_some(length)))
                })
                .collect();
            Ok(entries.into_iter().map(|(name, len)| mediaprobe::DiscFolderEntry { name, len }).collect())
        }

        fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
            let is_stream = scryer_transcode_command::disc_stream_file(path);
            let files = if is_stream { &self.brought } else { &self.disc };
            let (_, bytes) = files.iter().find(|(file, _)| file == path).unwrap_or_else(|| panic!("{path} was not brought"));
            let rest = bytes.get(offset as usize..).unwrap_or_default();
            let n = rest.len().min(buf.len());
            buf[..n].copy_from_slice(&rest[..n]);
            Ok(n)
        }
    }

    /// The drawing opens no file that was not brought, and reads from those
    /// the menu the whole disc has: on a DVD whose menu opens a file with no
    /// page, clear and protected, in either of its languages, and on a
    /// Blu-ray, a clip longer than is fetched included.
    #[test]
    fn a_menu_is_read_from_what_was_brought_alone() {
        let files = dvd_menu_disc(100, 4);
        let (clear, disc) = (dvd(<[u8]>::to_vec), dvd(scrambled));
        for language in [None, Some("fr"), Some("de")] {
            let asks = |disc: &[u8], held: Option<&[u8]>| asked_fetched(disc, held, |_| None, u64::MAX, language).0;
            let whole = read_from(&files, None, language);
            assert_eq!(whole.status, mediaprobe::DiscMenuStatus::Available);
            assert_eq!(read_from(&files, Some(asks(&clear, None).unwrap()), language), whole, "{language:?}: clear");
            let Err(End::NeedsImage(reach)) = asks(&disc, None) else { panic!("{language:?}: not scrambled") };
            let brought = asks(&disc, clear.get(..reach as usize)).unwrap();
            assert_eq!(read_from(&files, Some(brought), language), whole, "{language:?}: protected");
        }
        for units in [1, MAX_CLIP_BYTES as usize / UNIT + 100] {
            let mut files = menu_disc(300, 1);
            files.iter_mut().filter(|(path, _)| *path == MENU_CLIP).for_each(|(_, bytes)| *bytes = long_menu_clip(300, units));
            let whole = read_from(&files, None, None);
            assert_eq!(whole.status, mediaprobe::DiscMenuStatus::Available);
            assert_eq!(read_from(&files, Some(fetched(&files, good).0.unwrap()), None), whole, "{units}");
        }
    }

    #[test]
    fn a_dvds_scrambled_menu_is_read_from_the_decrypted_start_of_the_disc() {
        let (clear, disc) = (dvd(<[u8]>::to_vec), dvd(scrambled));
        let at = |image: &[u8], wanted: &[u8]| image.windows(wanted.len()).position(|w| w == wanted).unwrap();
        let end = at(&clear, &dvd_menu(100)) + dvd_menu(100).len();
        assert_eq!(dvd_fetched(&disc, None), Err(End::NeedsImage(end as u64)));
        // All of it, with what a write in progress left after it, or not.
        for held in [end, end + 1, end + 2048] {
            assert_eq!(dvd_fetched(&disc, Some(&clear[..held])), Ok(dvd_files()), "{held}");
        }
        for held in [0, 1, 2048, end - 1] {
            assert_eq!(dvd_fetched(&disc, Some(&clear[..held])), Err(End::NeedsImage(end as u64)), "{held}");
        }
        // An image of another disc is not this one's.
        let mut other = clear.clone();
        let information = at(&other, b"DVDVIDEO-VTS");
        other[information + 100] ^= 1;
        assert_eq!(dvd_fetched(&disc, Some(&other)), Err(MenuClipsFault::DiscUnreadable.into()));
    }

    /// A drive that gives no scrambled sector is not a disc that cannot be
    /// read: its clear navigation packs name the file, and MakeMKV's image
    /// has the rest.
    #[test]
    fn a_dvds_menu_whose_scrambled_sectors_the_drive_refuses_is_read_from_the_image() {
        let (clear, disc) = (dvd(<[u8]>::to_vec), dvd(scrambled));
        let menu = dvd_menu(100);
        let end = clear.windows(menu.len()).position(|w| w == menu).unwrap() + menu.len();
        let refuses = |sector: &[u8]| is_scrambled(sector).then_some(SCRAMBLED);
        let (clips, told) = drive_fetched(&disc, None, refuses, u64::MAX);
        assert_eq!(clips, Err(End::NeedsImage(end as u64)));
        let fault = why(&told).unwrap();
        assert_eq!((fault.kind, fault.file.as_deref(), fault.length), (NavigationFaultKind::FileNotRead, Some(DVD_MENU), Some(menu.len() as u64)));
        assert_eq!(fault.offset, Some(0));
        assert_eq!(fault.io, Some(IoFault { kind: IoFaultKind::CopyProtected, code: Some(SCRAMBLED) }));
        let (clips, told) = drive_fetched(&disc, Some(&clear[..end]), refuses, u64::MAX);
        assert_eq!(clips, Ok(dvd_files()));
        assert_eq!(why(&told), None);
        let [Told::ToFetch(bytes), Told::Clip(clip), Told::Clip(_)] = &told[..] else { panic!("{told:?}") };
        let whole = menu.len() as u64;
        assert_eq!((*bytes, clip.path.as_str(), clip.listed, clip.length, clip.from_image), (whole, DVD_MENU, whole, whole, whole));
        // Beside an image that ends before it, it is still refused.
        assert_eq!(drive_fetched(&disc, Some(&clear[..end - 1]), refuses, u64::MAX).0, Err(End::NeedsImage(end as u64)));
    }

    /// Such a disc is not one without a menu.
    #[test]
    fn a_dvds_menu_whose_navigation_packs_the_drive_refuses_too_is_read_from_the_image() {
        let (clear, disc) = (dvd(<[u8]>::to_vec), dvd(scrambled));
        let menu = dvd_menu(100);
        let end = clear.windows(menu.len()).position(|w| w == menu).unwrap() + menu.len();
        let refuses = |sector: &[u8]| (sector[..4] == [0, 0, 1, 0xba]).then_some(SCRAMBLED);
        let (clips, told) = drive_fetched(&disc, None, refuses, u64::MAX);
        assert_eq!(clips, Err(End::NeedsImage(end as u64)));
        let fault = why(&told).unwrap();
        // The one the image has to go as far as, after the first by name
        // that showed nothing.
        assert_eq!((fault.kind, fault.file.as_deref()), (NavigationFaultKind::FileNotRead, Some(DVD_MENU)));
        let first = told.iter().find_map(|told| if let Told::Fault(fault) = told { Some(fault) } else { None }).unwrap();
        assert_eq!((first.file.as_deref(), first.offset), (Some(DISC_MENU), Some(0)));
        assert_eq!(first.io, Some(IoFault { kind: IoFaultKind::CopyProtected, code: Some(SCRAMBLED) }));
        assert_eq!(drive_fetched(&disc, Some(&clear[..end]), refuses, u64::MAX).0, Ok(dvd_files()));
    }

    type Refuses = fn(&[u8]) -> Option<i32>;

    /// The menu of `disc` from a drive on Linux, where a scrambled sector
    /// fails a read as any bad one does, and the drive answers `ask` why.
    fn linux_fetched(disc: &[u8], held: Option<&[u8]>, ask: Ask<Drive<Refuses>>) -> Fetched {
        let refuses: Refuses = |sector| is_scrambled(sector).then_some(libc::EIO);
        source_fetched(disc, Asking::new(Drive { disc: Cursor::new(disc.to_vec()), refuses }, ask), held, u64::MAX, None)
    }

    /// The menu of the scrambled `disc`, whose library `does` that, from a
    /// drive that hands scrambled sectors out or refuses them.
    fn library_fetched(disc: &[u8], held: Option<&[u8]>, refuses: bool, does: Does) -> (Fetched, Rc<descrambled::stand::Asked>) {
        let refusing: Refuses = |sector| is_scrambled(sector).then_some(libc::EIO);
        let giving: Refuses = |_| None;
        let drive = Drive { disc: Cursor::new(disc.to_vec()), refuses: if refuses { refusing } else { giving } };
        let ask: Ask<Drive<Refuses>> = |drive, number, sector| {
            sector.copy_from_slice(&drive.disc.get_ref()[number as usize * 2048..][..2048]);
            if is_scrambled(sector) { Err(Withheld::CopyProtected) } else { Ok(()) }
        };
        let (drive, asked) = descrambled::stand::drive(Asking::new(drive, ask), disc, &dvd(<[u8]>::to_vec), does);
        (source_fetched(disc, drive, held, u64::MAX, None), asked)
    }

    #[test]
    fn a_dvds_scrambled_menu_is_read_through_the_library_and_needs_no_image() {
        let disc = dvd(scrambled);
        let menu = disc.windows(dvd_menu(100).len()).position(|w| w == scrambled(&dvd_menu(100))).unwrap() / 2048;
        for refuses in [false, true] {
            let ((clips, told), asked) = library_fetched(&disc, None, refuses, Does::Right);
            assert_eq!(clips, Ok(dvd_files()), "{refuses}");
            assert_eq!(why(&told), None);
            assert!(told.iter().all(|told| !matches!(told, Told::Clip(clip) if clip.from_image > 0)));
            // Once, and with the key of the title set's menu.
            assert_eq!((asked.opened.get(), &*asked.keys.borrow()), (1, &vec![menu as u64]));
        }
    }

    #[test]
    fn a_dvds_clear_menu_does_not_come_to_the_library() {
        let ((clips, _), asked) = library_fetched(&dvd(<[u8]>::to_vec), None, false, Does::Right);
        assert_eq!((clips, asked.opened.get()), (Ok(dvd_files()), 0));
    }

    /// The end and the fault are those of a program without the library, and
    /// so is what the image then gives.
    #[test]
    fn a_dvds_menu_the_library_cannot_descramble_is_read_from_the_image() {
        let (clear, disc) = (dvd(<[u8]>::to_vec), dvd(scrambled));
        let menu = dvd_menu(100);
        let end = clear.windows(menu.len()).position(|w| w == menu).unwrap() + menu.len();
        let (without, without_told) = dvd_library_less(&disc);
        assert_eq!(without, Err(End::NeedsImage(end as u64)));
        for does in [Does::NotOpen, Does::SayClear, Does::FindNoKey, Does::Nothing, Does::FailToRead] {
            let ((clips, told), asked) = library_fetched(&disc, None, false, does);
            assert_eq!((&clips, &told), (&without, &without_told), "{does:?}");
            assert_eq!(asked.opened.get(), 1);
            let ((clips, told), _) = library_fetched(&disc, None, true, does);
            assert_eq!(clips, without, "{does:?}");
            assert_eq!(why(&told).and_then(|fault| fault.io).map(|io| io.kind), Some(IoFaultKind::CopyProtected), "{does:?}");
            let ((clips, _), asked) = library_fetched(&disc, Some(&clear[..end]), true, does);
            assert_eq!((clips, asked.opened.get()), (Ok(dvd_files()), 0), "{does:?}");
        }
    }

    fn dvd_library_less(disc: &[u8]) -> Fetched {
        drive_fetched(disc, None, |_| None, u64::MAX)
    }

    #[test]
    fn a_dvds_menu_linux_only_says_the_drive_failed_to_read_is_read_from_the_image() {
        let (clear, disc) = (dvd(<[u8]>::to_vec), dvd(scrambled));
        let menu = dvd_menu(100);
        let end = clear.windows(menu.len()).position(|w| w == menu).unwrap() + menu.len();
        let ask: Ask<Drive<Refuses>> = |drive, number, sector| {
            sector.copy_from_slice(&drive.disc.get_ref()[number as usize * 2048..][..2048]);
            if is_scrambled(sector) { Err(Withheld::CopyProtected) } else { Ok(()) }
        };
        let (clips, told) = linux_fetched(&disc, None, ask);
        assert_eq!(clips, Err(End::NeedsImage(end as u64)));
        let fault = why(&told).unwrap();
        assert_eq!((fault.kind, fault.file.as_deref()), (NavigationFaultKind::FileNotRead, Some(DVD_MENU)));
        let first = scrambled(&menu).chunks(2048).position(is_scrambled).unwrap() * 2048;
        assert_eq!(fault.offset, Some(first as u64), "the clear sectors before it are read");
        assert_eq!(fault.io, Some(IoFault { kind: IoFaultKind::CopyProtected, code: Some(libc::EIO) }));
        assert_eq!(linux_fetched(&disc, Some(&clear[..end]), ask).0, Ok(dvd_files()));
    }

    #[test]
    fn a_dvds_menu_whose_drive_says_no_more_or_is_not_asked_is_unreadable() {
        let disc = dvd(scrambled);
        let asks: [Ask<Drive<Refuses>>; 2] = [|_, _, _| Err(Withheld::NotAsked), |_, _, _| Err(Withheld::Failed)];
        for ask in asks {
            let (clips, told) = linux_fetched(&disc, None, ask);
            assert_eq!(clips, Err(MenuClipsFault::DiscUnreadable.into()));
            assert_eq!(why(&told).unwrap().io, Some(IoFault { kind: IoFaultKind::DeviceError, code: Some(libc::EIO) }));
        }
    }

    #[test]
    fn a_dvds_menu_the_drive_fails_to_read_says_where_and_how() {
        let disc = dvd(scrambled);
        let (clips, told) = drive_fetched(&disc, None, |sector| is_scrambled(sector).then_some(libc::EIO), u64::MAX);
        assert_eq!(clips, Err(MenuClipsFault::DiscUnreadable.into()));
        let fault = why(&told).unwrap();
        assert_eq!((fault.kind, fault.file.as_deref(), fault.offset), (NavigationFaultKind::FileNotRead, Some(DVD_MENU), Some(0)));
        assert_eq!(fault.io, Some(IoFault { kind: IoFaultKind::DeviceError, code: Some(libc::EIO) }));
        // Scrambled bytes that were given out name their file too.
        let (_, told) = drive_fetched(&disc, None, |_| None, u64::MAX);
        assert_eq!(why(&told).unwrap().io, Some(IoFault { kind: IoFaultKind::CopyProtected, code: None }));
    }

    /// Streamed a piece at a time, however long it is: here longer than a
    /// fetch once brought at all.
    #[test]
    fn a_dvds_long_menu_file_comes_whole() {
        let long = |menu: &[u8]| [menu, &vec![0; 129 << 20]].concat();
        let (clips, told) = drive_fetched(&dvd(long), None, |_| None, u64::MAX);
        let [(path, bytes), (_, pageless)] = &clips.unwrap()[..] else { panic!("{told:?}") };
        assert!(path == DVD_MENU && pageless.is_empty() && *bytes == long(&dvd_menu(100)));
        assert_eq!(told.first(), Some(&Told::ToFetch(bytes.len() as u64)));
    }

    /// A disc that goes on in zeros to `length` bytes, which nothing holds.
    #[derive(Clone)]
    struct Longer {
        disc: Vec<u8>,
        length: u64,
        at: u64,
    }

    impl Read for Longer {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(usize::try_from(self.length.saturating_sub(self.at)).unwrap());
            for (byte, at) in buf[..n].iter_mut().zip(self.at as usize..) {
                *byte = self.disc.get(at).copied().unwrap_or(0);
            }
            self.at += n as u64;
            Ok(n)
        }
    }

    impl Seek for Longer {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.at = match to {
                SeekFrom::Start(at) => at,
                SeekFrom::Current(by) => self.at.checked_add_signed(by).unwrap(),
                SeekFrom::End(by) => self.length.checked_add_signed(by).unwrap(),
            };
            Ok(self.at)
        }
    }

    /// Both are found by the disc's listing, before the file is read.
    #[test]
    fn a_dvds_menu_past_the_bound_or_the_room_is_refused_unread() {
        let mut disc = dvd(<[u8]>::to_vec);
        let menu = dvd_menu(100).len() as u64;
        let refuses = |sector: &[u8]| is_scrambled(sector).then_some(libc::EIO);
        let (clips, told) = drive_fetched(&disc, None, |_| None, menu - 1);
        assert_eq!((clips, &told[..]), (Err(MenuClipsFault::NoRoom.into()), &[Told::ToFetch(menu)][..]));
        assert!(drive_fetched(&disc, None, refuses, menu).0.is_ok(), "exactly enough");
        // Its length in its folder's record, before its name.
        let name = b"VTS_01_0.VOB;1";
        let at = disc.windows(name.len()).position(|w| w == name).unwrap() - 33 + 10;
        let length = u32::try_from(MAX_MENU_FILE_BYTES + 2048).unwrap();
        disc[at..at + 4].copy_from_slice(&length.to_le_bytes());
        disc[at + 4..at + 8].copy_from_slice(&length.to_be_bytes());
        let disc = Longer { disc, length: 3 << 30, at: 0 };
        let open = || DiscReader::open(disc.clone(), 0).unwrap();
        let (into, told) = (Into::new(), RefCell::new(Vec::new()));
        let tell = |line: Told| told.borrow_mut().push(line);
        let nowhere = (&Cell::new(None), &Cell::new(0));
        let fetched = fetch(open(), nowhere, of(fingerprint_of(open())), |disc| disc, good, |_| {}, &into.out(u64::MAX, &tell));
        assert_eq!(fetched.err(), Some(MenuClipsFault::TooLarge.into()));
        assert_eq!(into.names(), [] as [PathBuf; 0]);
        let told = told.into_inner();
        let fault = why(&told).unwrap();
        assert_eq!((fault.kind, fault.file.as_deref(), fault.length), (NavigationFaultKind::MenuFileTooLarge, Some(DVD_MENU), Some(length.into())));
    }

    #[test]
    fn a_dvd_whose_menu_file_is_empty_has_no_menu() {
        assert_eq!(dvd_fetched(&dvd(|_| Vec::new()), None), Err(MenuClipsFault::NoMenu.into()));
    }

    #[test]
    fn an_image_cut_short_or_lying_about_its_lengths_is_refused_without_reading_past_it() {
        let whole = image(&menu_disc(300, 1));
        let print = fingerprint(&whole);
        for keep in (0..whole.len()).step_by(2048) {
            if let Ok(disc) = DiscReader::open(Cursor::new(whole[..keep].to_vec()), 0) {
                // What it can still give is the menu's clip, whole.
                let (into, told) = (Into::new(), RefCell::new(Vec::new()));
                let tell = |line: Told| told.borrow_mut().push(line);
                if fetch(disc, (&Cell::new(None), &Cell::new(0)), of(print), |disc| disc, good, |_| {}, &into.out(u64::MAX, &tell)).is_ok() {
                    assert_eq!(into.brought(&told.borrow())[0].1, menu_clip(300));
                }
            }
        }
        // Every byte of the directories, set to its largest.
        for at in 16 * 2048..23 * 2048 {
            let mut bad = whole.clone();
            bad[at] = 0xff;
            if let Ok(disc) = DiscReader::open(Cursor::new(bad), 0) {
                let into = Into::new();
                let _ = fetch(disc, (&Cell::new(None), &Cell::new(0)), of(print), |disc| disc, good, |_| {}, &into.out(u64::MAX, &|_| {}));
            }
        }
    }

    #[test]
    fn what_the_helper_tells_is_read_back() {
        let io = Some(IoFault { kind: IoFaultKind::CopyProtected, code: Some(SCRAMBLED) });
        let fault = NavigationFault { offset: Some(131_072), io, ..NavigationFault::new(NavigationFaultKind::FileNotRead) }.naming("VIDEO_TS/a\nb.VOB");
        let clip =
            |path: &str, listed, length| Told::Clip(FetchedClip { file: 1, path: path.into(), listed, length, blake3: [7; 32], from_image: 0, millis: 40 });
        let long = MAX_MENU_FILE_BYTES;
        let pageless = clip(DISC_MENU, 4096, 0);
        for tells in [
            Told::Fault(fault.clone()),
            Told::JavaFault(fault),
            Told::ToFetch(4096),
            pageless,
            clip(DVD_MENU, long, long),
            clip(MENU_CLIP, long, MAX_CLIP_BYTES),
        ] {
            let line = told_line(&tells).unwrap();
            assert!(!line.contains('\n'), "{line}");
            assert_eq!((said(&line), said_java(&line)), (None, None), "{line}");
            assert_eq!(told(&format!("{line}\r\n")), Some(tells));
        }
        for line in [
            "MENU_CLIPS_DONE",
            "MENU_CLIPS_FAULT",
            "MENU_CLIPS_FAULT {}",
            "MENU_CLIPS_FAULT {\"kind\":\"NAV_FILE_NOT_READ\",\"file\":\"\"}",
            "MENU_CLIPS_FETCHED {}",
            "MENU_CLIPS_FETCHED 1 2 VIDEO_TS/VIDEO_TS.VOB",
            "MENU_CLIPS_TO_FETCH",
            "MENU_CLIPS_TO_FETCH -1",
        ] {
            assert_eq!(told(line), None, "{line}");
        }
        // No menu's file, one too long, and one not as much as is fetched.
        for tells in [
            clip("VIDEO_TS/VTS_01_1.VOB", 1, 1),
            clip("../VIDEO_TS.VOB", 1, 1),
            clip(DVD_MENU, long + 1, long + 1),
            clip(DVD_MENU, 4096, 2048),
            clip(MENU_CLIP, long, long),
            clip(MENU_CLIP, 4096, 0),
        ] {
            assert_eq!(told(&told_line(&tells).unwrap()), None, "{tells:?}");
        }
    }

    #[test]
    fn the_helper_says_one_end() {
        assert_eq!(said("MENU_CLIPS_DONE\n"), Some(End::Done));
        let ends = MenuClipsFault::ALL.iter().map(|&fault| End::Fault(fault)).chain([End::Done, End::NeedsImage(0), End::NeedsImage(u64::MAX)]);
        for end in ends {
            assert_eq!(said(&line(end)), Some(end));
            assert_eq!(said_java(&line(end)), None);
        }
        for copied in [Ok(()), Err(MenuPagesFault::LimitReached), Err(MenuPagesFault::FileUnreadable), Err(MenuPagesFault::Other)] {
            assert_eq!(said_java(&format!("{}\n", java_line(copied))), Some(copied));
            assert_eq!(said(&java_line(copied)), None);
        }
        assert_eq!(said("MENU_CLIPS_NEEDS_IMAGE many"), None);
        assert_eq!(said("Using LibreDrive mode"), None);
        let print = std::array::from_fn(|n| n as u8 * 7);
        assert_eq!(from_hex(&hex(&print)), Some(print));
        assert_eq!(from_hex(&"é".repeat(32)), None);
        assert_eq!(from_hex(&"g".repeat(64)), None);
    }
}
