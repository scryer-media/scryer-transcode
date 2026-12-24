//! The process that fetches a disc's menu clips: the worker's executable
//! started with [`SUBCOMMAND`], the device, the disc's fingerprint, the file
//! to write, where the start of a decrypted image of the disc may lie, and
//! the library's candidate paths. It writes the frame to a file of its own
//! and says how it ended in one line on standard output: "done", the fault's
//! code, or how much of the disc's start has to be decrypted first.
//! The library may write there too; every other line is ignored. Why a disc
//! did not open goes to standard error, for the log.
//!
//! The files a Blu-ray's Java menu is run from are copied first, as they are,
//! to a second file beside the frame's ([`crate::java_files`]). How that went
//! is a line of its own, said before anything else is tried: the worker has
//! them however the clips end.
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
use scryer_transcode_link::menu_pages::{MenuPagesFault, MenuPagesState};

/// The worker's hidden first argument that starts the helper.
pub const SUBCOMMAND: &str = "menu-clips-helper";

/// MakeMKV's library, by the name its build for this system installs.
pub const LIBRARY: &str = if cfg!(windows) { "libmmbd64.dll" } else { "libmmbd.so.0" };

const DONE: &str = "MENU_CLIPS_DONE";
/// The Java menu's files are copied.
const JAVA_COPIED: &str = "JAVA_MENU_FILES_COPIED";
/// Before a number of bytes.
const NEEDS_IMAGE: &str = "MENU_CLIPS_NEEDS_IMAGE ";

/// How the helper says it ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum End {
    /// The frame is written.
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
#[cfg_attr(
    not(any(target_os = "linux", all(windows, target_pointer_width = "64"), test)),
    allow(dead_code, reason = "the helper runs on Linux and 64-bit Windows only")
)]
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
#[cfg_attr(
    not(any(target_os = "linux", all(windows, target_pointer_width = "64"), test)),
    allow(dead_code, reason = "the helper runs on Linux and 64-bit Windows only")
)]
fn java_line(copied: Result<(), MenuPagesFault>) -> String {
    match copied {
        Ok(()) => JAVA_COPIED.to_owned(),
        Err(fault) => MenuPagesState::Failed(fault).code().to_owned(),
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
            Ok(disc) => (End::Done, disc, ExitCode::SUCCESS),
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

/// Fetch to the named file, giving back what must still be closed.
#[cfg(any(target_os = "linux", all(windows, target_pointer_width = "64")))]
fn fetch_to_file(mut args: impl Iterator<Item = OsString>) -> Result<Option<crate::decrypt::library::Mmbd>, End> {
    use std::cell::RefCell;
    use std::io::Write;
    use std::path::PathBuf;

    use mediaprobe::DiscReader;

    use super::device;
    use crate::decrypt::library::Mmbd;
    use crate::java_files;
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
    let java = |disc: &RefCell<DiscReader<_>>| {
        let Some(listed) = java_files::listed(disc) else { return };
        say(&java_line(listed.and_then(|files| {
            let file = device::create(&into.with_file_name(super::JAVA_FILE)).map_err(|_| MenuPagesFault::Other)?;
            java_files::copy(disc, &files, &mut std::io::BufWriter::new(file))
        })));
    };
    let Brought { frame, library } = fetch(disc, &span, fingerprint, |disc| device::navigation(&drive, disc), open, java).map_err(|end| match end {
        // What the image holds is decrypted, and there is no other way.
        End::NeedsImage(_) if imaged => End::Fault(MenuClipsFault::Scrambled),
        end => end,
    })?;
    let written = device::create(&into).and_then(|mut file| file.write_all(&frame));
    written.map_err(|_| MenuClipsFault::HelperFailed)?;
    Ok(library)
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
    use scryer_transcode_link::menu_clips::{MAX_CLIP_BYTES, MAX_CLIPS, MAX_MENU_CLIPS_BYTES, MenuClipsFault, encode, fetched_length};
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

    /// The most bytes of clips in a frame, beside its header.
    const MAX_CLIPS_BYTES: u64 = MAX_MENU_CLIPS_BYTES - (1 << 20);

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
        /// The opened decryptor, for the caller to close.
        pub(crate) library: Option<D>,
    }

    /// Fetch the menu's clips from `disc`, which must be the one with
    /// `fingerprint`. `java` is given a Blu-ray's disc once that is known,
    /// before its clips are looked for, to copy what its Java menu needs.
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
        java: impl FnOnce(&RefCell<DiscReader<R>>),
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
        if !dvd {
            java(&disc);
        }
        let mut clips = Clips { dvd, disc: Decrypting::new(disc.clone(), listed, open), got: HashMap::new(), bytes: 0, fault: None };
        let found = menu_files(&nav, &mut clips);
        if let Some(fault) = clips.fault {
            return Err(fault.into());
        }
        let (backgrounds, pages) = match found {
            MenuFiles::Found { backgrounds, pages, .. } => (backgrounds, pages),
            MenuFiles::NoMenu => return Err(MenuClipsFault::NoMenu.into()),
            MenuFiles::Needs(_) | MenuFiles::Unreadable => return Err(MenuClipsFault::ClipNotFound.into()),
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
        let got: Vec<(String, u64, Vec<u8>)> = clips
            .got
            .into_iter()
            .map(|(path, bytes)| {
                let listed = clips.disc.listed(&path).unwrap_or_default();
                (path, listed, bytes)
            })
            .collect();
        let frame = encode(&got).map_err(|end| if end == PassEnd::PassDiscTooLarge { MenuClipsFault::TooLarge } else { MenuClipsFault::DiscUnreadable })?;
        Ok(Brought { frame, library: clips.disc.into_decryptor() })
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
    use crate::java_files::{self, JavaFiles};
    use crate::menu_fixture::{self, DVD_MENU, EPISODE_CLIP, MENU_CLIP, dvd_menu, dvd_menu_disc, menu_clip, menu_disc};
    use crate::reader::image::Tracked;
    use mediaprobe::DiscReader;
    use scryer_transcode_link::menu_clips::decode;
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
            |_| {},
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
            let Brought { frame, .. } = fetch(open(image(files)), &Cell::new(None), print, mounted, good, |_| {})?;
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
        assert_eq!(fetched(&menu_fixture::java_files(), good), (Err(MenuClipsFault::NoMenu.into()), 0));
        assert_eq!(fetched(&[("VIDEO_TS/VTS_01_1.VOB", vec![0; 2048])], good), (Err(MenuClipsFault::NoMenu.into()), 0));
        let mut cut = disc.clone();
        cut[1].1.truncate(12);
        assert_eq!(fetched(&cut, good), (Err(MenuClipsFault::ClipNotFound.into()), 0));
        // Another disc than the one asked for.
        let other = fetch(open(image(&disc)), &Cell::new(None), [0; 32], |disc| disc, good, |_| panic!("another disc's files"));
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
    fn copied(files: &[(&'static str, Vec<u8>)]) -> (Result<(), End>, Option<Result<Vec<(String, Vec<u8>)>, MenuPagesFault>>) {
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
        let clips = fetch(open(image), &Cell::new(None), print, |disc| disc, good, java).map(|_| ());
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
        assert_eq!(copied(&disc), (Ok(()), Some(Err(MenuPagesFault::LimitReached))));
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
        let Brought { frame, .. } = fetch(DiscReader::open(source, 0).unwrap(), &span, print, |disc| disc, never, |_| panic!("a DVD has no Java menu"))?;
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
                if let Ok(Brought { frame, .. }) = fetch(disc, &Cell::new(None), print, |disc| disc, good, |_| {}) {
                    assert_eq!(decode(&frame).unwrap().iter().next().unwrap().1, menu_clip(300));
                }
            }
        }
        // Every byte of the directories, set to its largest.
        for at in 16 * 2048..23 * 2048 {
            let mut bad = whole.clone();
            bad[at] = 0xff;
            if let Ok(disc) = DiscReader::open(Cursor::new(bad), 0) {
                let _ = fetch(disc, &Cell::new(None), print, |disc| disc, good, |_| {});
            }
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
