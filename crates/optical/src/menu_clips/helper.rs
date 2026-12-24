//! The process that fetches a disc's menu clips: the worker's executable
//! started with [`SUBCOMMAND`], the device, the disc's fingerprint, the file
//! to write, where the start of a decrypted image of the disc may lie, and
//! the library's candidate paths. It writes the frame to a file of its own
//! and says how it ended in one line on standard output: "done", "done
//! without" the Java menu's files and why, the fault's code, or how much of
//! the disc's start has to be decrypted first.
//! The library may write there too; every other line is ignored. Why a disc
//! did not open goes to standard error, for the log.
//!
//! A Blu-ray with a Java menu has the files it is run from in the frame too,
//! read from the disc as they are. A disc whose only menu that is never
//! opens the library.
//!
//! A DVD's menu files are read from the disc as they are. Many protected
//! DVDs leave them clear. Where one is scrambled, the helper says how far
//! into the disc it reaches, and is started again beside MakeMKV's image of
//! that much ([`Overlaid`]): sector for sector the disc, decrypted.
//!
//! Whatever the library starts is ended before this process is
//! ([`crate::decrypt::started`]): when the fetch is over, and when its
//! standard input closes, which is how the worker stops it.
use std::ffi::OsString;
use std::process::ExitCode;

use scryer_transcode_link::menu_clips::MenuClipsFault;

/// The worker's hidden first argument that starts the helper.
pub const SUBCOMMAND: &str = "menu-clips-helper";

/// MakeMKV's library, by the name its build for this system installs.
pub const LIBRARY: &str = if cfg!(windows) { "libmmbd64.dll" } else { "libmmbd.so.0" };

const DONE: &str = "MENU_CLIPS_DONE";
/// Before the code of what was left out.
const DONE_WITHOUT: &str = "MENU_CLIPS_DONE_WITHOUT ";
/// Before a number of bytes.
const NEEDS_IMAGE: &str = "MENU_CLIPS_NEEDS_IMAGE ";

/// How the helper says it ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum End {
    /// The frame is written; `left_out` says why the disc's Java menu files
    /// are not in it.
    Done {
        left_out: Option<MenuClipsFault>,
    },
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
        return Some(End::Done { left_out: None });
    }
    if let Some(code) = line.strip_prefix(DONE_WITHOUT) {
        return MenuClipsFault::from_code(code).filter(|fault| fault.leaves_clips()).map(|fault| End::Done { left_out: Some(fault) });
    }
    match line.strip_prefix(NEEDS_IMAGE) {
        Some(bytes) => bytes.parse().ok().map(End::NeedsImage),
        None => MenuClipsFault::from_code(line).map(End::Fault),
    }
}

/// The line [`said`] reads `end` from.
#[cfg_attr(
    not(any(target_os = "linux", all(windows, target_pointer_width = "64"), test)),
    allow(dead_code, reason = "the helper runs on Linux and 64-bit Windows only")
)]
fn line(end: End) -> String {
    match end {
        End::Done { left_out: None } => DONE.to_owned(),
        End::Done { left_out: Some(fault) } => format!("{DONE_WITHOUT}{}", fault.code()),
        End::Fault(fault) => fault.code().to_owned(),
        End::NeedsImage(bytes) => format!("{NEEDS_IMAGE}{bytes}"),
    }
}

pub(super) fn hex(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg_attr(
    not(any(target_os = "linux", all(windows, target_pointer_width = "64"), test)),
    allow(dead_code, reason = "the helper runs on Linux and 64-bit Windows only")
)]
fn from_hex(text: &str) -> Option<[u8; 32]> {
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
    #[cfg(any(target_os = "linux", all(windows, target_pointer_width = "64")))]
    {
        use crate::decrypt::started;
        let (end, disc, code) = match if started::own() { fetch_to_file(args) } else { Err(MenuClipsFault::HelperFailed.into()) } {
            Ok((left_out, disc)) => (End::Done { left_out }, disc, ExitCode::SUCCESS),
            Err(end) => (end, None, ExitCode::FAILURE),
        };
        // The frame is written; closing the disc comes after it is said.
        say(&line(end));
        drop(disc);
        started::end();
        code
    }
    #[cfg(not(any(target_os = "linux", all(windows, target_pointer_width = "64"))))]
    {
        drop(args);
        say(MenuClipsFault::NotSupported.code());
        ExitCode::FAILURE
    }
}

fn say(line: &str) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    // With nobody to tell, there is nothing more to do.
    let _ = writeln!(out, "{line}").and_then(|()| out.flush());
}

/// Fetch to the named file, giving back why the disc's Java menu files are
/// not in it, and what must still be closed.
#[cfg(any(target_os = "linux", all(windows, target_pointer_width = "64")))]
fn fetch_to_file(mut args: impl Iterator<Item = OsString>) -> Result<(Option<MenuClipsFault>, Option<crate::decrypt::library::Mmbd>), End> {
    use std::io::Write;
    use std::path::PathBuf;

    use mediaprobe::DiscReader;

    use super::device;
    use crate::decrypt::library::Mmbd;
    use crate::reader::image::Tracked;

    let mut next = || args.next().ok_or(MenuClipsFault::HelperFailed);
    let drive = PathBuf::from(next()?);
    let fingerprint = next()?.to_str().and_then(from_hex).ok_or(MenuClipsFault::HelperFailed)?;
    let into = PathBuf::from(next()?);
    let image = std::fs::File::open(next()?).ok();
    let libraries: Vec<PathBuf> = args.map(PathBuf::from).collect();
    let imaged = image.is_some();
    let opened = device::open(&drive).and_then(|disc| Tracked::new(Overlaid::new(disc, image)?));
    let (disc, span) = opened.map_err(|_| MenuClipsFault::DiscUnreadable)?;
    let disc = DiscReader::open(disc, 0).map_err(|_| MenuClipsFault::DiscUnreadable)?;
    let open = || Mmbd::open(&libraries, &drive).inspect_err(|fault| eprintln!("the library did not open the disc: {fault:?}"));
    let Brought { frame, left_out, library } = fetch(disc, &span, fingerprint, |disc| device::navigation(&drive, disc), open).map_err(|end| match end {
        // What the image holds is decrypted, and there is no other way.
        End::NeedsImage(_) if imaged => End::Fault(MenuClipsFault::Scrambled),
        end => end,
    })?;
    let written = device::create(&into).and_then(|mut file| file.write_all(&frame));
    written.map_err(|_| MenuClipsFault::HelperFailed)?;
    Ok((left_out, library))
}

#[cfg(any(target_os = "linux", all(windows, target_pointer_width = "64"), all(test, unix)))]
pub(super) use fetching::*;

#[cfg(any(target_os = "linux", all(windows, target_pointer_width = "64"), all(test, unix)))]
mod fetching {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::io::{self, Read, Seek, SeekFrom};
    use std::rc::Rc;

    use mediaprobe::DiscReader;
    use scryer_transcode_link::checkin::DiscFormat;
    use scryer_transcode_link::menu_clips::{
        MAX_CLIP_BYTES, MAX_CLIPS, MAX_CLIPS_BYTES, MenuClipsFault, encode, fetched_length, is_java_menu_file, java_files_fit,
    };
    use scryer_transcode_link::messages::PassEnd;

    use super::End;
    use crate::DiscFolder;
    use crate::decrypt::{Decrypting, Decryptor, OpenFault, RangeFault, UNIT};
    use crate::device_folder::Folder;
    use crate::menu::{MenuFiles, Streams, menu_files};
    use crate::navigation;
    use crate::reader::format_of;
    use crate::reader::image::Span;

    /// A DVD's sector, and the pack that fills one.
    const SECTOR: usize = 2048;

    /// The disc, with what `image` holds of its start in place of its own
    /// sectors. The image's length is not trusted to be of whole sectors.
    pub(crate) struct Overlaid<D, I> {
        disc: D,
        image: Option<I>,
        /// How much of the disc's start is read from the image.
        held: u64,
        at: u64,
    }

    impl<D: Seek, I: Seek> Overlaid<D, I> {
        pub(crate) fn new(mut disc: D, mut image: Option<I>) -> io::Result<Self> {
            let at = disc.stream_position()?;
            let held = image.as_mut().map(|image| image.seek(SeekFrom::End(0))).transpose()?.unwrap_or(0);
            Ok(Self { disc, image, held: held - held % SECTOR as u64, at })
        }
    }

    impl<D: Read + Seek, I: Read + Seek> Read for Overlaid<D, I> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let read = match &mut self.image {
                Some(image) if self.at < self.held => {
                    let n = usize::try_from(self.held - self.at).unwrap_or(usize::MAX).min(buf.len());
                    image.seek(SeekFrom::Start(self.at))?;
                    image.read(&mut buf[..n])?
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

    /// Whether any pack of a DVD's `sectors` is scrambled: a packet of video,
    /// sound or subpictures whose scrambling bits are set. The navigation
    /// packs of a scrambled file are clear.
    fn scrambled(sectors: &[u8]) -> bool {
        sectors.as_chunks::<SECTOR>().0.iter().any(|pack| {
            let kind = pack[17];
            pack[..4] == [0, 0, 1, 0xba] && pack[14..17] == [0, 0, 1] && (kind == 0xbd || (0xc0..=0xef).contains(&kind)) && pack[20] & 0x30 != 0
        })
    }

    /// How a fetch that met it ended.
    fn fault_of(fault: RangeFault) -> MenuClipsFault {
        match fault {
            RangeFault::NotOnDisc => MenuClipsFault::ClipNotFound,
            // A disc's own clips are of whole units.
            RangeFault::NotWholeUnits | RangeFault::DiscUnreadable => MenuClipsFault::DiscUnreadable,
            RangeFault::Open(OpenFault::LibraryMissing) => MenuClipsFault::LibraryMissing,
            RangeFault::Open(OpenFault::NotOpened(_)) => MenuClipsFault::OpenFailed,
            RangeFault::DecryptFailed => MenuClipsFault::DecryptFailed,
            RangeFault::HelperEnded => MenuClipsFault::HelperFailed,
        }
    }

    /// What a fetch brought.
    pub(crate) struct Brought<D> {
        pub(crate) frame: Vec<u8>,
        /// Why the disc's Java menu files are not in the frame.
        pub(crate) left_out: Option<MenuClipsFault>,
        /// The opened decryptor, for the caller to close.
        pub(crate) library: Option<D>,
    }

    /// The files the Java menu of `disc` is run from, as the disc has them;
    /// none when it has no such menu. The disc reader's list answers which
    /// there are and how long, so a set over its bounds is refused before
    /// any is read.
    fn java_files<R: Read + Seek>(disc: &RefCell<DiscReader<R>>) -> Result<Vec<(String, u64, Vec<u8>)>, MenuClipsFault> {
        let mut disc = disc.borrow_mut();
        let listed: Vec<(String, u64)> = disc.files().filter(|(path, _)| is_java_menu_file(path)).map(|(path, length)| (path.to_owned(), length)).collect();
        // The reader lists every name in upper case.
        if !listed.iter().any(|(path, _)| path.starts_with("BDMV/BDJO/") && path.ends_with(".BDJO")) {
            return Ok(Vec::new());
        }
        if !java_files_fit(listed.iter().map(|&(_, length)| length)) {
            return Err(MenuClipsFault::JavaTooLarge);
        }
        let mut piece = vec![0; 256 * SECTOR];
        let mut files = Vec::with_capacity(listed.len());
        for (path, length) in listed {
            let mut bytes = Vec::new();
            while (bytes.len() as u64) < length {
                let wanted = usize::try_from(length - bytes.len() as u64).unwrap_or(usize::MAX).min(piece.len());
                let into = piece.get_mut(..wanted).ok_or(MenuClipsFault::JavaUnreadable)?;
                let read = disc.read_at(&path, bytes.len() as u64, into).map_err(|_| MenuClipsFault::JavaUnreadable)?;
                match into.get(..read) {
                    Some(read) if !read.is_empty() => bytes.extend_from_slice(read),
                    _ => return Err(MenuClipsFault::JavaUnreadable),
                }
            }
            files.push((path, length, bytes));
        }
        Ok(files)
    }

    /// Fetch the menu's clips from `disc`, which must be the one with
    /// `fingerprint`, and beside a Blu-ray's the files its Java menu is run
    /// from. A disc with those needs no menu clip.
    /// `open` is called at most once, for the first clip of a Blu-ray: a
    /// DVD's menu is read as the disc has it. `span` is where `disc` was
    /// read. `navigation_of` is the folder the disc's navigation is taken
    /// from, over `disc`: as the worker took it, for the fingerprint to be
    /// the same.
    pub(crate) fn fetch<R: Read + Seek + 'static, F: DiscFolder, D: Decryptor>(
        disc: DiscReader<R>,
        span: &Cell<Option<Span>>,
        fingerprint: [u8; 32],
        navigation_of: impl FnOnce(Folder<R>) -> F,
        open: impl FnMut() -> Result<D, OpenFault>,
    ) -> Result<Brought<D>, End> {
        let disc = Rc::new(RefCell::new(disc));
        let frame = navigation::encode(&navigation_of(Folder(disc.clone())), Some(fingerprint), &|| false).map_err(|end| match end {
            PassEnd::PassDiscTooLarge => MenuClipsFault::TooLarge,
            _ => MenuClipsFault::DiscUnreadable,
        })?;
        let nav = navigation::decode(&frame).map_err(|_| MenuClipsFault::DiscUnreadable)?;
        let listed: HashMap<&str, u64> =
            nav.entries.iter().filter(|e| scryer_transcode_command::disc_stream_file(&e.path)).map(|e| (e.path.as_str(), e.length)).collect();
        let dvd = match format_of(listed.keys().copied()) {
            DiscFormat::BluRay | DiscFormat::Uhd => false,
            DiscFormat::Dvd => true,
            DiscFormat::Unknown => return Err(MenuClipsFault::NoMenu.into()),
        };
        let listed = listed.into_iter().map(|(path, length)| (path.to_owned(), length)).collect();
        let mut clips = Clips { dvd, disc: Decrypting::new(disc.clone(), listed, open), got: HashMap::new(), bytes: 0, fault: None };
        let found = menu_files(&nav, &mut clips);
        if let Some(fault) = clips.fault {
            return Err(fault.into());
        }
        // Why there is no clip to bring: a fault, unless the disc's Java
        // menu files are brought.
        let (backgrounds, pages, clipless) = match found {
            MenuFiles::Found { backgrounds, pages, .. } => (backgrounds, pages, None),
            MenuFiles::NoMenu => (Default::default(), Default::default(), Some(MenuClipsFault::NoMenu)),
            MenuFiles::Needs(_) | MenuFiles::Unreadable => (Default::default(), Default::default(), Some(MenuClipsFault::ClipNotFound)),
        };
        if dvd {
            // Which files those are is known from the navigation packs, which
            // are never scrambled. Only they are brought.
            let mut reach = 0;
            for path in pages {
                match clips.clip(&path) {
                    Ok(()) => {}
                    Err(MenuClipsFault::Scrambled) => {
                        reach = reach.max(clips.end(&path, span)?);
                        clips.fault = None;
                    }
                    Err(fault) => return Err(fault.into()),
                }
            }
            if reach > 0 {
                return Err(End::NeedsImage(reach));
            }
        }
        // A page's background is a video. It is worth having only whole,
        // and the menu is drawn without it.
        for path in backgrounds {
            if clips.disc.listed(&path).is_some_and(|length| length <= MAX_CLIP_BYTES && clips.fits(length)) {
                let _ = clips.clip(&path);
            }
        }
        let mut got: Vec<(String, u64, Vec<u8>)> = clips
            .got
            .into_iter()
            .map(|(path, bytes)| {
                let listed = clips.disc.listed(&path).unwrap_or_default();
                (path, listed, bytes)
            })
            .collect();
        let (java, left_out) = match if dvd { Ok(Vec::new()) } else { java_files(&disc) } {
            Ok(files) => (files, None),
            Err(fault) => (Vec::new(), Some(fault)),
        };
        if let Some(fault) = clipless {
            if java.is_empty() {
                return Err(left_out.unwrap_or(fault).into());
            }
            // What was read before the menu turned out to have no clip.
            got.clear();
        }
        got.extend(java);
        let frame = encode(&got).map_err(|end| if end == PassEnd::PassDiscTooLarge { MenuClipsFault::TooLarge } else { MenuClipsFault::DiscUnreadable })?;
        Ok(Brought { frame, left_out, library: clips.disc.into_decryptor() })
    }

    /// The disc's clips, each read and decrypted whole, up to
    /// [`fetched_length`], when the menu first opens it. A DVD's are read
    /// where the menu looks, and whole once its pages are known.
    struct Clips<R, D, O> {
        dvd: bool,
        disc: Decrypting<R, D, O>,
        got: HashMap<String, Vec<u8>>,
        bytes: u64,
        /// The first fault met. Nothing is read after it.
        fault: Option<MenuClipsFault>,
    }

    impl<R: Read + Seek, D: Decryptor, O: FnMut() -> Result<D, OpenFault>> Clips<R, D, O> {
        /// Whether `length` more bytes of a clip still fit a frame.
        fn fits(&self, length: u64) -> bool {
            self.got.len() < MAX_CLIPS && self.bytes.saturating_add(length) <= MAX_CLIPS_BYTES
        }

        /// Where on the disc the file at `path` ends.
        fn end(&self, path: &str, span: &Cell<Option<Span>>) -> Result<u64, MenuClipsFault> {
            let last = self.disc.listed(path).and_then(|listed| listed.checked_sub(1)).ok_or(MenuClipsFault::ClipNotFound)?;
            span.set(None);
            self.disc.read(path, last - last % SECTOR as u64, &mut [0; 1]).map_err(fault_of)?;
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
            let bytes = self.read(path).inspect_err(|fault| self.fault = Some(*fault))?;
            self.bytes += bytes.len() as u64;
            self.got.insert(path.to_owned(), bytes);
            Ok(())
        }

        fn read(&mut self, path: &str) -> Result<Vec<u8>, MenuClipsFault> {
            let listed = self.disc.listed(path).ok_or(MenuClipsFault::ClipNotFound)?;
            let wanted = fetched_length(path, listed).ok_or(MenuClipsFault::ClipNotFound)?;
            if !self.fits(wanted) {
                return Err(MenuClipsFault::TooLarge);
            }
            let mut bytes = Vec::new();
            if self.dvd {
                let mut piece = vec![0; 256 * SECTOR];
                while (bytes.len() as u64) < wanted {
                    let n = usize::try_from(wanted - bytes.len() as u64).unwrap_or(usize::MAX).min(piece.len());
                    self.disc.read(path, bytes.len() as u64, &mut piece[..n]).map_err(fault_of)?;
                    if scrambled(&piece[..n]) {
                        return Err(MenuClipsFault::Scrambled);
                    }
                    bytes.extend_from_slice(&piece[..n]);
                }
                return Ok(bytes);
            }
            // Whole units, so a clip cut to its start is still decrypted.
            let whole = wanted.next_multiple_of(UNIT as u64);
            self.disc.range(path, 0..whole, |piece| bytes.extend_from_slice(piece)).map_err(fault_of)?;
            bytes.truncate(usize::try_from(wanted).map_err(|_| MenuClipsFault::TooLarge)?);
            Ok(bytes)
        }
    }

    impl<R: Read + Seek, D: Decryptor, O: FnMut() -> Result<D, OpenFault>> Streams for Clips<R, D, O> {
        fn ready(&mut self, _: &str) -> bool {
            true
        }

        fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
            if self.dvd {
                let left = self.disc.listed(path).unwrap_or_default().saturating_sub(offset);
                let n = usize::try_from(left).unwrap_or(usize::MAX).min(buf.len());
                self.disc.read(path, offset, &mut buf[..n]).map_err(|fault| {
                    self.fault = Some(fault_of(fault));
                    io::ErrorKind::InvalidData
                })?;
                return Ok(n);
            }
            self.clip(path).map_err(|_| io::ErrorKind::InvalidData)?;
            let bytes = self.got.get(path).ok_or(io::ErrorKind::NotFound)?;
            let rest = usize::try_from(offset).ok().and_then(|at| bytes.get(at..)).unwrap_or_default();
            let n = rest.len().min(buf.len());
            buf[..n].copy_from_slice(&rest[..n]);
            Ok(n)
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
    use crate::menu_fixture::{DVD_MENU, EPISODE_CLIP, MENU_CLIP, dvd_menu, dvd_menu_disc, java_files, menu_clip, menu_disc};
    use crate::reader::image::Tracked;
    use mediaprobe::DiscReader;
    use scryer_transcode_link::menu_clips::{MAX_JAVA_FILE_BYTES, decode, is_java_menu_file};
    use std::cell::{Cell, RefCell};
    use std::io::Cursor;
    use std::rc::Rc;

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
        let folder = Folder(Rc::new(RefCell::new(open(image.to_vec()))));
        let frame = crate::navigation::encode(&folder, None, &|| false).unwrap();
        crate::navigation::decode(&frame).unwrap().fingerprint
    }

    /// The clips fetched, and how often the library was opened.
    fn fetched(files: &[(&'static str, Vec<u8>)], stand: impl Fn() -> Result<Stand, OpenFault>) -> (Result<Vec<(String, Vec<u8>)>, End>, u32) {
        let image = image(files);
        let opened = Cell::new(0);
        let print = fingerprint(&image);
        let got = fetch(
            open(image),
            &Cell::new(None),
            print,
            |disc| disc,
            || {
                opened.set(opened.get() + 1);
                stand()
            },
        );
        if let Ok(got) = &got {
            assert_eq!(got.library.is_some(), opened.get() > 0, "the caller closes what was opened");
        }
        let clips = got.map(|got| decode(&got.frame).unwrap().iter().map(|(e, b)| (e.path.clone(), b.to_vec())).collect());
        (clips, opened.get())
    }

    fn good() -> Result<Stand, OpenFault> {
        Ok(Stand { fails: false, wrong: false, ended: false })
    }

    #[test]
    fn only_the_menus_clip_is_fetched_decrypted() {
        let disc = menu_disc(300, 3);
        assert!(disc.iter().any(|(path, _)| *path == EPISODE_CLIP));
        let (clips, opened) = fetched(&disc, good);
        // The disc reader lists every name in upper case.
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
            let Brought { frame, .. } = fetch(open(image(files)), &Cell::new(None), print, mounted, good)?;
            Ok(decode(&frame).unwrap().iter().map(|(e, b)| (e.path.clone(), b.to_vec())).collect())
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
        for (open, fault) in [(OpenFault::LibraryMissing, MenuClipsFault::LibraryMissing), (OpenFault::NotOpened(None), MenuClipsFault::OpenFailed)] {
            assert_eq!(fetched(&disc, || Err(open)), (Err(fault.into()), 1));
        }
        assert_eq!(fetched(&disc, || Ok(Stand { ended: true, ..good()? })).0, Err(MenuClipsFault::HelperFailed.into()));
        assert_eq!(fetched(&disc, || Ok(Stand { fails: true, ..good()? })).0, Err(MenuClipsFault::DecryptFailed.into()));
        // Said to be decrypted, and not a transport stream.
        assert_eq!(fetched(&disc, || Ok(Stand { wrong: true, ..good()? })).0, Err(MenuClipsFault::DecryptFailed.into()));
        // No library is opened for a disc with nothing to fetch.
        let mut no_program = java_files();
        no_program.retain(|(path, _)| !path.starts_with("BDMV/BDJO/"));
        assert_eq!(fetched(&no_program, good), (Err(MenuClipsFault::NoMenu.into()), 0));
        assert_eq!(fetched(&[("VIDEO_TS/VTS_01_1.VOB", vec![0; 2048])], good), (Err(MenuClipsFault::NoMenu.into()), 0));
        let mut cut = disc.clone();
        cut[1].1.truncate(12);
        assert_eq!(fetched(&cut, good), (Err(MenuClipsFault::ClipNotFound.into()), 0));
        // Another disc than the one asked for.
        let other = fetch(open(image(&disc)), &Cell::new(None), [0; 32], |disc| disc, good);
        assert_eq!(other.err(), Some(MenuClipsFault::DiscUnreadable.into()));
    }

    fn java_disc() -> Vec<(&'static str, Vec<u8>)> {
        let mut disc = java_files();
        disc.extend([
            ("BDMV/BDJO/00000.bdjo", b"object".to_vec()),
            ("BDMV/JAR/00000.jar", vec![7; 600_000]),
            ("BDMV/AUXDATA/sound.bdmv", Vec::new()),
            ("CERTIFICATE/id.bdmv", b"id".to_vec()),
            ("BDMV/BACKUP/BDJO/00000.bdjo", b"object".to_vec()),
        ]);
        disc
    }

    fn java_of(disc: &[(&'static str, Vec<u8>)]) -> Vec<(String, Vec<u8>)> {
        let mut java: Vec<_> =
            disc.iter().filter(|(path, _)| is_java_menu_file(path)).map(|(path, bytes)| (path.to_ascii_uppercase(), bytes.clone())).collect();
        java.sort();
        java
    }

    #[test]
    fn a_java_menus_files_come_as_the_disc_has_them_without_the_library() {
        let disc = java_disc();
        let java = java_of(&disc);
        assert!(java.iter().any(|(path, _)| path == "BDMV/INDEX.BDMV") && java.iter().all(|(path, _)| !path.contains("BACKUP")));
        assert_eq!(fetched(&disc, || Err(OpenFault::LibraryMissing)), (Ok(java), 0));
    }

    #[test]
    fn a_java_menus_files_come_beside_the_clips_of_a_disc_with_both() {
        let mut disc = menu_disc(300, 1);
        disc.push(("BDMV/BDJO/00000.bdjo", b"object".to_vec()));
        let mut expected = java_of(&disc);
        expected.push((MENU_CLIP.to_ascii_uppercase(), menu_clip(300)));
        expected.sort();
        assert_eq!(fetched(&disc, good), (Ok(expected), 1));
    }

    /// Over their bounds none comes, and the clips still do.
    #[test]
    fn java_menu_files_over_a_bound_leave_the_clips() {
        let huge = ("BDMV/JAR/00000.jar", vec![0; MAX_JAVA_FILE_BYTES as usize + 1]);
        let run = |disc: &[(&'static str, Vec<u8>)]| {
            let image = image(disc);
            let print = fingerprint(&image);
            fetch(open(image), &Cell::new(None), print, |disc| disc, good)
        };
        let mut both = menu_disc(300, 1);
        both.extend([("BDMV/BDJO/00000.bdjo", b"object".to_vec()), huge.clone()]);
        let got = run(&both).map_err(|end| format!("{end:?}")).unwrap();
        assert_eq!(got.left_out, Some(MenuClipsFault::JavaTooLarge));
        assert_eq!(decode(&got.frame).unwrap().iter().map(|(e, _)| e.path.clone()).collect::<Vec<_>>(), [MENU_CLIP.to_ascii_uppercase()]);
        let mut alone = java_files();
        alone.extend([("BDMV/BDJO/00000.bdjo", b"object".to_vec()), huge]);
        assert_eq!(run(&alone).err(), Some(MenuClipsFault::JavaTooLarge.into()));
    }

    /// `clear` as a protected DVD has it: past its first 128 bytes, every
    /// pack of the picture is scrambled.
    fn scramble(clear: &[u8]) -> Vec<u8> {
        let mut bytes = clear.to_vec();
        for pack in bytes.as_chunks_mut::<2048>().0.iter_mut().filter(|pack| pack[17] == 0xbd) {
            pack[20] |= 0x10;
            pack[128..].iter_mut().for_each(|b| *b ^= 0x5a);
        }
        bytes
    }

    fn dvd(menu: impl Fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
        let mut files = dvd_menu_disc(100, 4);
        files.iter_mut().filter(|(path, _)| *path == DVD_MENU).for_each(|(_, bytes)| *bytes = menu(bytes));
        iso(&files)
    }

    /// The menu of `disc`, the start of whose decrypted image is `held`.
    fn dvd_fetched(disc: &[u8], held: Option<&[u8]>) -> Result<Vec<(String, Vec<u8>)>, End> {
        let print = fingerprint(disc);
        let source = Overlaid::new(Cursor::new(disc.to_vec()), held.map(|held| Cursor::new(held.to_vec()))).unwrap();
        let (source, span) = Tracked::new(source).unwrap();
        let never = || -> Result<Stand, OpenFault> { panic!("the library is for Blu-rays") };
        let Brought { frame, .. } = fetch(DiscReader::open(source, 0).unwrap(), &span, print, |disc| disc, never)?;
        Ok(decode(&frame).unwrap().iter().map(|(e, b)| (e.path.clone(), b.to_vec())).collect())
    }

    #[test]
    fn a_dvds_clear_menu_file_is_brought_whole_and_no_other() {
        assert_eq!(dvd_fetched(&dvd(<[u8]>::to_vec), None), Ok(vec![(DVD_MENU.to_owned(), dvd_menu(100))]));
    }

    #[test]
    fn a_dvds_scrambled_menu_is_read_from_the_decrypted_start_of_the_disc() {
        let (clear, disc) = (dvd(<[u8]>::to_vec), dvd(scramble));
        let at = |image: &[u8], wanted: &[u8]| image.windows(wanted.len()).position(|w| w == wanted).unwrap();
        let end = at(&clear, &dvd_menu(100)) + dvd_menu(100).len();
        assert_eq!(dvd_fetched(&disc, None), Err(End::NeedsImage(end as u64)));
        // All of it, with what a write in progress left after it, or not.
        for held in [end, end + 1, end + 2048] {
            assert_eq!(dvd_fetched(&disc, Some(&clear[..held])), Ok(vec![(DVD_MENU.to_owned(), dvd_menu(100))]), "{held}");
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

    #[test]
    fn a_dvds_menu_that_does_not_fit_or_is_not_there_is_a_fault() {
        let long = |menu: &[u8]| [menu, &vec![0; 129 << 20]].concat();
        assert_eq!(dvd_fetched(&dvd(long), None), Err(MenuClipsFault::TooLarge.into()));
        assert_eq!(dvd_fetched(&dvd(|_| Vec::new()), None), Err(MenuClipsFault::NoMenu.into()));
    }

    #[test]
    fn an_image_cut_short_or_lying_about_its_lengths_is_refused_without_reading_past_it() {
        let whole = image(&menu_disc(300, 1));
        let print = fingerprint(&whole);
        for keep in (0..whole.len()).step_by(2048) {
            if let Ok(disc) = DiscReader::open(Cursor::new(whole[..keep].to_vec()), 0) {
                // What it can still give is the menu's clip, whole.
                if let Ok(Brought { frame, .. }) = fetch(disc, &Cell::new(None), print, |disc| disc, good) {
                    assert_eq!(decode(&frame).unwrap().iter().next().unwrap().1, menu_clip(300));
                }
            }
        }
        // Every byte of the directories, set to its largest.
        for at in 16 * 2048..23 * 2048 {
            let mut bad = whole.clone();
            bad[at] = 0xff;
            if let Ok(disc) = DiscReader::open(Cursor::new(bad), 0) {
                let _ = fetch(disc, &Cell::new(None), print, |disc| disc, good);
            }
        }
    }

    #[test]
    fn the_helper_says_one_end() {
        assert_eq!(said("MENU_CLIPS_DONE\n"), Some(End::Done { left_out: None }));
        let done = [None, Some(MenuClipsFault::JavaTooLarge), Some(MenuClipsFault::JavaUnreadable)].map(|left_out| End::Done { left_out });
        let ends = MenuClipsFault::ALL.iter().map(|&fault| End::Fault(fault)).chain(done).chain([End::NeedsImage(0), End::NeedsImage(u64::MAX)]);
        for end in ends {
            assert_eq!(said(&line(end)), Some(end));
        }
        assert_eq!(said("MENU_CLIPS_NEEDS_IMAGE many"), None);
        assert_eq!(said("MENU_CLIPS_DONE_WITHOUT MENU_CLIPS_TIMED_OUT"), None, "nothing came");
        assert_eq!(said("Using LibreDrive mode"), None);
        let print = std::array::from_fn(|n| n as u8 * 7);
        assert_eq!(from_hex(&hex(&print)), Some(print));
        assert_eq!(from_hex(&"é".repeat(32)), None);
        assert_eq!(from_hex(&"g".repeat(64)), None);
    }
}
