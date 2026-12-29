//! A DVD's sectors read from its drive, descrambled where they are scrambled:
//! what lies between the device and the disc's files.
//!
//! Sectors are read from the device as they are, so a disc that is not
//! protected costs nothing more, and neither does the part of a protected one
//! that is clear. The first sector of a video file that comes scrambled, or
//! that the drive does not hand out, has the disc opened through libdvdcss
//! ([`scryer_dvdcss_sys`]). From then on that file, and those with the same
//! key, are read through it.
//!
//! A disc has a key for its own menu, one for each title set's menu and one for
//! each set's titles ([`Group`]). It is taken where the first file of them
//! starts, which the disc's file system says.
//!
//! What cannot be descrambled comes as the device gives it, scrambled or as the
//! drive's error, and whoever reads it finds that out as if nothing had been
//! tried. [`Note`] says what was, for the log.
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::rc::Rc;

use mediaprobe::DiscReader;
use scryer_dvdcss_sys::{Dvd, Fault};
use scryer_transcode_command::disc_stream_file;
use scryer_transcode_link::checkin::DiscFormat;

use super::device::Aligned;
use crate::dvd_sectors::{SECTOR, implausible, is_scrambled};
use crate::reader::format_of;
use crate::reader::image::Tracked;

const _: () = assert!(SECTOR == scryer_dvdcss_sys::SECTOR);

/// How many keys may be missing before none is asked for any more: looking for
/// one in vain takes a while.
const MOST_KEYLESS: u32 = 2;

/// Whether `disc` is a DVD by its video files.
pub(super) fn is_dvd<R: Read + Seek>(disc: &DiscReader<R>) -> bool {
    format_of(disc.files().map(|(path, _)| path).filter(|path| disc_stream_file(path))) == DiscFormat::Dvd
}

/// What descrambles a disc's sectors.
pub(crate) trait Keyed {
    /// Whether the disc is protected.
    fn is_scrambled(&self) -> bool;
    /// Take the key for what starts at `sector`.
    fn take_key(&mut self, sector: u64) -> Result<(), Fault>;
    /// Read into `sectors` from `sector` on, with the key last taken; how many.
    fn read(&mut self, sector: u64, sectors: &mut [[u8; SECTOR]]) -> Result<usize, Fault>;
    /// What it says went wrong last, for a log.
    fn said(&self) -> String;
}

impl Keyed for Dvd {
    fn is_scrambled(&self) -> bool {
        Self::is_scrambled(self)
    }

    fn take_key(&mut self, sector: u64) -> Result<(), Fault> {
        self.seek_to_title(sector)
    }

    fn read(&mut self, sector: u64, sectors: &mut [[u8; SECTOR]]) -> Result<usize, Fault> {
        self.seek(sector)?;
        Self::read(self, sectors)
    }

    fn said(&self) -> String {
        Self::said(self)
    }
}

/// Opens the disc through libdvdcss.
pub(crate) type Library = Box<dyn FnMut() -> Result<Box<dyn Keyed>, Fault>>;

/// The files one key is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Group {
    /// The disc's own menu.
    DiscMenu,
    /// The menu of a title set.
    Menu(u8),
    /// The titles of a set, in one file or several.
    Titles(u8),
}

impl Group {
    /// Of the file at `path`, as a disc's listing has it.
    fn of(path: &str) -> Option<Self> {
        let name = path.strip_prefix("VIDEO_TS/")?.strip_suffix(".VOB")?;
        if name == "VIDEO_TS" {
            return Some(Self::DiscMenu);
        }
        let (set, part) = name.strip_prefix("VTS_")?.split_once('_')?;
        let number = |text: &str| text.parse::<u8>().ok();
        Some(if number(part)? == 0 { Self::Menu(number(set)?) } else { Self::Titles(number(set)?) })
    }
}

impl fmt::Display for Group {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DiscMenu => f.write_str("the disc's menu"),
            Self::Menu(set) => write!(f, "the menu of title set {set}"),
            Self::Titles(set) => write!(f, "the titles of set {set}"),
        }
    }
}

/// Why something is not descrambled here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GaveUp {
    /// The disc's file system did not say where its video files are.
    NoPlaces,
    /// The drive says the disc is not protected.
    NotProtected,
    /// It could not be opened, a key was not to be had or a sector not read.
    Library(Fault),
    /// The sectors were still scrambled.
    StillScrambled,
    /// The sectors made no sense, so the key was not theirs.
    WrongKey,
}

impl GaveUp {
    /// Its name, for the log.
    const fn code(self) -> &'static str {
        match self {
            Self::NoPlaces => "DVD_FILES_NOT_PLACED",
            Self::NotProtected => "DVD_NOT_PROTECTED",
            Self::Library(fault) => fault.code(),
            Self::StillScrambled => "DVD_STILL_SCRAMBLED",
            Self::WrongKey => "DVD_KEY_WRONG",
        }
    }
}

/// What happened, for the log. There are a few for a disc at most.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Note {
    /// The disc was opened through libdvdcss.
    Opened { scrambled: bool },
    /// The first key was taken, and what it is for reads as it should.
    Descrambled(Group),
    /// Of these files, or of the disc where none are named, nothing more is
    /// descrambled.
    GaveUp { group: Option<Group>, why: GaveUp, said: String },
    /// A sector was not read through the library, the first such. It is
    /// read as the device gives it, and the next ones are tried again.
    NotRead { group: Group, fault: Fault },
}

/// Say `note` in the log, which takes this program's standard error.
pub(super) fn log(note: &Note) {
    match note {
        Note::Opened { scrambled: true } => eprintln!("the DVD is opened through libdvdcss: it is scrambled"),
        Note::Opened { scrambled: false } => eprintln!("the DVD is opened through libdvdcss: it is not scrambled"),
        Note::Descrambled(group) => eprintln!("libdvdcss descrambles {group}"),
        Note::GaveUp { group, why, said } => {
            let of = group.map_or_else(|| "the DVD".to_owned(), |group| group.to_string());
            let os = match why {
                GaveUp::Library(fault) => fault.os().map(|os| format!(", system error {os}")).unwrap_or_default(),
                GaveUp::NoPlaces | GaveUp::NotProtected | GaveUp::StillScrambled | GaveUp::WrongKey => String::new(),
            };
            let said = if said.is_empty() { String::new() } else { format!(": {said}") };
            eprintln!("libdvdcss does not descramble {of}, which is read as the drive gives it: {}{os}{said}", why.code());
        }
        Note::NotRead { group, fault } => eprintln!("libdvdcss did not read a sector of {group}: {fault}"),
    }
}

/// A video file on the disc.
pub(crate) struct Placed {
    pub(crate) group: Group,
    /// Its sectors.
    pub(crate) sectors: Range<u64>,
    /// Where the key of its group is taken.
    pub(crate) key: u64,
}

/// Where a DVD's video files are.
pub(crate) struct Places {
    pub(crate) files: Vec<Placed>,
    /// Whether there is video that is not among them: in a file of several
    /// pieces, or under a name no key goes with.
    pub(crate) left_out: bool,
}

/// Reads, until it is told to be `quiet`: then every read fails, and nothing
/// is asked of the drive.
struct Quiet<R> {
    inner: R,
    quiet: Rc<Cell<bool>>,
}

impl<R: Read> Read for Quiet<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.quiet.get() { Err(io::ErrorKind::Unsupported.into()) } else { self.inner.read(buf) }
    }
}

impl<R: Seek> Seek for Quiet<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.inner.seek(to)
    }
}

/// Where the video files of `disc` are. One in several pieces is left out.
/// Only the file system is read.
pub(crate) fn placed(disc: impl Read + Seek) -> io::Result<Places> {
    let quiet = Rc::new(Cell::new(false));
    let (disc, span) = Tracked::new(Quiet { inner: disc, quiet: quiet.clone() })?;
    let mut disc = DiscReader::open(disc, 0)?;
    let video = disc.files().filter(|(path, length)| *length > 0 && (disc_stream_file(path) || Group::of(path).is_some()));
    let video: Vec<(String, u64)> = video.map(|(path, length)| (path.to_owned(), length)).collect();
    quiet.set(true);
    let mut at = |path: &str, offset| {
        span.set(None);
        // It fails, and where it would have read is noted.
        let _ = disc.read_at(path, offset, &mut [0]);
        span.get().map(|span| span.start)
    };
    let sector = SECTOR as u64;
    let mut keys = HashMap::new();
    let mut places = Places { files: Vec::new(), left_out: false };
    // In the order of their names, so the first of a set's titles comes first.
    for (path, length) in video {
        let start = at(&path, 0).filter(|start| start.is_multiple_of(sector));
        let (Some(group), Some(start)) = (Group::of(&path), start) else {
            places.left_out = true;
            continue;
        };
        let key = *keys.entry(group).or_insert(start / sector);
        if at(&path, length - 1).and_then(|last| last.checked_sub(start)) == Some(length - 1) {
            places.files.push(Placed { group, sectors: start / sector..start.saturating_add(length).div_ceil(sector), key });
        } else {
            places.left_out = true;
        }
    }
    Ok(places)
}

/// How far it is with the library.
enum State {
    /// Nothing scrambled was met.
    Unasked,
    /// Something was, and where the files are is known.
    Mapped(Vec<Placed>),
    Open(Open),
    /// It is of no use for this disc. The drive is closed again.
    Off,
}

struct Open {
    library: Box<dyn Keyed>,
    files: Vec<Placed>,
    /// Whose key it has.
    current: Option<Group>,
    /// What was read with its key, and what is not to be tried again.
    good: HashSet<Group>,
    failed: HashSet<Group>,
    keyless: u32,
    /// Whether a sector that was not read is told of.
    told: bool,
}

/// What came of a read through the library.
enum Through {
    /// So many bytes were read.
    Read(usize),
    /// None, and the buffer is as it was.
    Untouched,
    /// None, and the buffer may hold anything.
    Spoilt,
}

/// A device that is read in whole sectors at whole sectors
/// ([`Aligned`]), with a DVD's descrambled.
pub(super) struct Descrambled<D> {
    disc: D,
    length: u64,
    at: u64,
    /// Whether the disc is a DVD. Until it is known to be one the device is
    /// read as it is.
    dvd: Rc<Cell<bool>>,
    library: Library,
    note: Box<dyn Fn(&Note)>,
    state: State,
}

impl<D: Read + Seek> Descrambled<D> {
    /// `disc`, of `length` bytes. `library` is called once at most.
    pub(super) fn new(disc: D, length: u64, dvd: Rc<Cell<bool>>, library: Library, note: Box<dyn Fn(&Note)>) -> Self {
        Self { disc, length, at: 0, dvd, library, note, state: State::Unasked }
    }

    /// Read as the device gives it.
    fn direct(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.disc.seek(SeekFrom::Start(self.at))?;
        self.disc.read(buf)
    }

    /// Give the library up for the whole disc.
    fn off(&mut self, why: GaveUp) -> Through {
        self.state = State::Off;
        (self.note)(&Note::GaveUp { group: None, why, said: String::new() });
        Through::Untouched
    }

    /// Whether `sector` is of a file whose key was good.
    fn is_keyed(&self, sector: u64) -> bool {
        let State::Open(open) = &self.state else { return false };
        open.files.iter().find(|file| file.sectors.contains(&sector)).is_some_and(|file| open.good.contains(&file.group))
    }

    /// Read `sectors` from `sector` on through the library.
    fn through(&mut self, sector: u64, sectors: &mut [[u8; SECTOR]]) -> Through {
        if matches!(self.state, State::Unasked) {
            match placed(Aligned::new(&mut self.disc, self.length)) {
                Ok(places) if !places.files.is_empty() => self.state = State::Mapped(places.files),
                Ok(_) | Err(_) => return self.off(GaveUp::NoPlaces),
            }
        }
        if let State::Mapped(files) = &mut self.state {
            if !files.iter().any(|file| file.sectors.contains(&sector)) {
                return Through::Untouched;
            }
            let files = std::mem::take(files);
            let library = match (self.library)() {
                Ok(library) => library,
                Err(fault) => return self.off(GaveUp::Library(fault)),
            };
            let scrambled = library.is_scrambled();
            (self.note)(&Note::Opened { scrambled });
            if !scrambled {
                return self.off(GaveUp::NotProtected);
            }
            self.state = State::Open(Open { library, files, current: None, good: HashSet::new(), failed: HashSet::new(), keyless: 0, told: false });
        }
        let State::Open(open) = &mut self.state else { return Through::Untouched };
        let Some(file) = open.files.iter().find(|file| file.sectors.contains(&sector)) else { return Through::Untouched };
        let group = file.group;
        if open.failed.contains(&group) {
            return Through::Untouched;
        }
        if open.current != Some(group) {
            open.current = None;
            if let Err(fault) = open.library.take_key(file.key) {
                open.failed.insert(group);
                open.keyless += 1;
                (self.note)(&Note::GaveUp { group: Some(group), why: GaveUp::Library(fault), said: open.library.said() });
                if open.keyless >= MOST_KEYLESS {
                    return self.off(GaveUp::Library(fault));
                }
                return Through::Untouched;
            }
            open.current = Some(group);
        }
        // Not into the next file, which has a key of its own.
        let most = usize::try_from(file.sectors.end - sector).unwrap_or(usize::MAX).min(sectors.len());
        let Some(sectors) = sectors.get_mut(..most) else { return Through::Untouched };
        let read = match open.library.read(sector, sectors) {
            Ok(0) => return Through::Spoilt,
            Ok(read) => read,
            Err(fault) => {
                // The disc's fault as likely as the key's: the device says.
                if !std::mem::replace(&mut open.told, true) {
                    (self.note)(&Note::NotRead { group, fault });
                }
                return Through::Spoilt;
            }
        };
        let got = sectors.get(..read).unwrap_or_default();
        let why = match (got.iter().any(is_scrambled), implausible(got)) {
            (true, _) => GaveUp::StillScrambled,
            (false, true) => GaveUp::WrongKey,
            (false, false) => {
                if open.good.is_empty() {
                    (self.note)(&Note::Descrambled(group));
                }
                open.good.insert(group);
                return Through::Read(read * SECTOR);
            }
        };
        open.failed.insert(group);
        open.good.remove(&group);
        (self.note)(&Note::GaveUp { group: Some(group), why, said: String::new() });
        Through::Spoilt
    }

    /// As much as the device gives, or the library where that does not do.
    fn give(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let sector = self.at / SECTOR as u64;
        let whole = self.at.is_multiple_of(SECTOR as u64) && buf.len().is_multiple_of(SECTOR);
        if !self.dvd.get() || !whole || matches!(self.state, State::Off) {
            return self.direct(buf);
        }
        if self.is_keyed(sector) {
            return match self.through(sector, buf.as_chunks_mut().0) {
                Through::Read(read) => Ok(read),
                Through::Untouched | Through::Spoilt => self.direct(buf),
            };
        }
        let direct = self.direct(buf);
        let clear = direct.as_ref().is_ok_and(|read| !buf.get(..*read).unwrap_or_default().as_chunks().0.iter().any(is_scrambled));
        if clear {
            return direct;
        }
        match self.through(sector, buf.as_chunks_mut().0) {
            Through::Read(read) => Ok(read),
            Through::Untouched => direct,
            Through::Spoilt => self.direct(buf),
        }
    }
}

impl<D: Read + Seek> Read for Descrambled<D> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.give(buf)?;
        self.at = self.at.saturating_add(read as u64);
        Ok(read)
    }
}

impl<D: Read + Seek> Seek for Descrambled<D> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let at = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::Current(by) => self.at.checked_add_signed(by),
            SeekFrom::End(by) => self.length.checked_add_signed(by),
        };
        self.at = at.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.at)
    }
}

/// What stands in for the library and for the drive in this crate's tests.
#[cfg(test)]
pub(crate) mod stand {
    use super::*;
    use std::cell::RefCell;

    #[cfg(unix)]
    pub(crate) const FILES: [&str; 5] =
        ["VIDEO_TS/VIDEO_TS.VOB", "VIDEO_TS/VTS_01_0.VOB", "VIDEO_TS/VTS_01_1.VOB", "VIDEO_TS/VTS_01_2.VOB", "VIDEO_TS/VTS_02_1.VOB"];

    /// A DVD of [`FILES`], 40 sectors each: as it is when it is clear, and
    /// with its video scrambled.
    #[cfg(unix)]
    pub(crate) fn discs() -> (Vec<u8>, Vec<u8>) {
        let video = crate::menu_fixture::dvd_title_video(&[10; 20]);
        let disc = |video: &[u8]| {
            let mut files = vec![("VIDEO_TS/VIDEO_TS.IFO", vec![0; SECTOR])];
            files.extend(FILES.iter().zip(video.chunks(40 * SECTOR)).map(|(path, bytes)| (*path, bytes.to_vec())));
            crate::iso_fixture::iso(&files)
        };
        (disc(&video), disc(&crate::menu_fixture::scrambled(&video)))
    }

    /// What the library does wrong.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Does {
        Right,
        NotOpen,
        SayClear,
        FindNoKey,
        /// The sectors come as the disc has them.
        Nothing,
        /// Every one comes as noise after its clear part.
        Garble,
        FailToRead,
    }

    /// What was asked of the library.
    #[derive(Debug, Default)]
    pub(crate) struct Asked {
        pub(crate) opened: Cell<u32>,
        pub(crate) keys: RefCell<Vec<u64>>,
        pub(crate) reads: Cell<u32>,
        pub(in crate::menu_clips) notes: RefCell<Vec<Note>>,
    }

    impl Asked {
        /// Why each group, or the disc, was given up.
        pub(in crate::menu_clips) fn gave_up(&self) -> Vec<(Option<Group>, GaveUp)> {
            let gave_up = |note: &Note| match note {
                Note::GaveUp { group, why, .. } => Some((*group, *why)),
                Note::Opened { .. } | Note::Descrambled(_) | Note::NotRead { .. } => None,
            };
            self.notes.borrow().iter().filter_map(gave_up).collect()
        }
    }

    struct Stand {
        does: Does,
        disc: Vec<u8>,
        clear: Vec<u8>,
        asked: Rc<Asked>,
        keyed: bool,
    }

    impl Keyed for Stand {
        fn is_scrambled(&self) -> bool {
            self.does != Does::SayClear
        }

        fn take_key(&mut self, sector: u64) -> Result<(), Fault> {
            self.asked.keys.borrow_mut().push(sector);
            self.keyed = self.does != Does::FindNoKey;
            if self.keyed { Ok(()) } else { Err(Fault::KeyNotFound { sector }) }
        }

        fn read(&mut self, sector: u64, sectors: &mut [[u8; SECTOR]]) -> Result<usize, Fault> {
            assert!(self.keyed, "no key was taken");
            self.asked.reads.set(self.asked.reads.get() + 1);
            let of = match self.does {
                Does::FailToRead => return Err(Fault::NotRead { sector, os: Some(5) }),
                Does::Nothing => &self.disc,
                _ => &self.clear,
            };
            let from = &of.as_chunks::<SECTOR>().0[sector as usize..];
            let read = from.len().min(sectors.len());
            sectors[..read].copy_from_slice(&from[..read]);
            if self.does == Does::Garble {
                sectors[..read].iter_mut().for_each(|sector| sector[128..].iter_mut().for_each(|b| *b ^= 0x5a));
            }
            Ok(read)
        }

        fn said(&self) -> String {
            String::new()
        }
    }

    /// A library that `does` that with `disc`, which is `clear` once
    /// descrambled. What is asked of it is noted in `asked`.
    pub(crate) fn library(disc: &[u8], clear: &[u8], does: Does, asked: &Rc<Asked>) -> Library {
        let (disc, clear, of) = (disc.to_vec(), clear.to_vec(), asked.clone());
        Box::new(move || {
            of.opened.set(of.opened.get() + 1);
            if does == Does::NotOpen {
                return Err(Fault::NotOpened { os: Some(13) });
            }
            Ok(Box::new(Stand { does, disc: disc.clone(), clear: clear.clone(), asked: of.clone(), keyed: false }) as Box<dyn Keyed>)
        })
    }

    /// The drive `inner`, known to hold a DVD: `disc`, which is `clear` once
    /// descrambled by a library that `does` that.
    pub(in crate::menu_clips) fn drive<D: Read + Seek>(inner: D, disc: &[u8], clear: &[u8], does: Does) -> (Aligned<Descrambled<D>>, Rc<Asked>) {
        let asked = Rc::<Asked>::default();
        let (length, of) = (disc.len() as u64, asked.clone());
        let library = library(disc, clear, does, &asked);
        let note = move |note: &Note| of.notes.borrow_mut().push(note.clone());
        let layer = Descrambled::new(inner, length, Rc::new(Cell::new(true)), library, Box::new(note));
        (Aligned::new(layer, length), asked)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::Cursor;

    use super::stand::{Does, FILES, discs, drive};
    use super::*;
    use crate::iso_fixture::iso;

    /// Where the file at `path` starts, in sectors, by the disc's own words.
    fn start(disc: &[u8], path: &str) -> u64 {
        let files = placed(Cursor::new(disc)).unwrap().files;
        files[FILES.iter().position(|file| *file == path).unwrap()].sectors.start
    }

    fn file<R: Read + Seek>(disc: &mut DiscReader<R>, path: &str) -> Vec<u8> {
        let mut bytes = vec![0; 40 * SECTOR];
        let mut at = 0;
        while at < bytes.len() {
            at += disc.read_at(path, at as u64, &mut bytes[at..]).unwrap();
        }
        bytes
    }

    #[test]
    fn a_file_belongs_to_the_key_of_its_set() {
        assert_eq!(FILES.map(Group::of), [Group::DiscMenu, Group::Menu(1), Group::Titles(1), Group::Titles(1), Group::Titles(2)].map(Some));
        for other in ["VIDEO_TS/VTS_01_0.IFO", "VIDEO_TS/VTS_AA_1.VOB", "VTS_01_1.VOB", "BDMV/STREAM/00001.M2TS"] {
            assert_eq!(Group::of(other), None, "{other}");
        }
    }

    /// What the file system reader looks at to open a disc is all: it may look
    /// for a descriptor at the disc's end, where this one has video.
    #[test]
    fn the_files_are_placed_without_reading_one_of_them() {
        /// Notes where it is read.
        struct Noting<'a> {
            disc: Cursor<&'a [u8]>,
            read: Rc<std::cell::RefCell<Vec<u64>>>,
        }
        impl Read for Noting<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.read.borrow_mut().push(self.disc.position());
                self.disc.read(buf)
            }
        }
        impl Seek for Noting<'_> {
            fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
                self.disc.seek(to)
            }
        }
        let (clear, _) = discs();
        let noting = || {
            let read = Rc::<std::cell::RefCell<Vec<u64>>>::default();
            (Aligned::new(Noting { disc: Cursor::new(&clear), read: read.clone() }, clear.len() as u64), read)
        };
        let (disc, opening) = noting();
        DiscReader::open(disc, 0).unwrap();
        let (disc, placing) = noting();
        let Places { files, left_out } = placed(disc).unwrap();
        assert!(!left_out);
        assert_eq!(placing, opening);
        assert_eq!(files.iter().map(|file| file.group).collect::<Vec<_>>(), FILES.map(|path| Group::of(path).unwrap()));
        assert!(files.iter().all(|file| file.sectors.end - file.sectors.start == 40));
        assert!(files.iter().all(|file| clear[file.sectors.start as usize * SECTOR..].starts_with(&[0, 0, 1, 0xba])));
        // The second file of a set's titles has the first one's key.
        assert_eq!(files[3].key, files[2].sectors.start);
        assert!([0, 1, 2, 4].iter().all(|n| files[*n].key == files[*n].sectors.start));
    }

    /// Whoever copies the whole disc must know of video it has no key for.
    #[test]
    fn video_under_a_name_no_key_goes_with_is_told_of() {
        let of = |files: &[(&str, Vec<u8>)]| placed(Cursor::new(iso(files))).unwrap();
        let places = of(&[(FILES[2], vec![1; SECTOR]), ("VIDEO_TS/VTS_AA_1.VOB", vec![1; SECTOR])]);
        assert_eq!((places.files.len(), places.left_out), (1, true));
        // What is empty, or no video, is nothing to have a key for.
        let places = of(&[(FILES[2], vec![1; SECTOR]), (FILES[0], vec![]), ("VIDEO_TS/VTS_01_0.IFO", vec![1])]);
        assert_eq!((places.files.len(), places.left_out), (1, false));
    }

    #[test]
    fn only_a_dvd_is_one() {
        let of = |files: &[(&str, Vec<u8>)]| is_dvd(&DiscReader::open(Cursor::new(iso(files)), 0).unwrap());
        assert!(of(&[("VIDEO_TS/VTS_01_1.VOB", vec![1])]));
        assert!(!of(&[("BDMV/STREAM/00001.m2ts", vec![1])]));
        assert!(!of(&[("BDMV/STREAM/00001.m2ts", vec![1]), ("VIDEO_TS/VTS_01_1.VOB", vec![1])]));
        assert!(!of(&[("readme.txt", vec![1])]));
    }

    #[test]
    fn each_file_is_descrambled_with_the_key_of_its_set() {
        let (clear, disc) = discs();
        let (drive, asked) = drive(Cursor::new(disc.clone()), &disc, &clear, Does::Right);
        let mut reader = DiscReader::open(drive, 0).unwrap();
        let mut plain = DiscReader::open(Cursor::new(clear), 0).unwrap();
        for path in FILES {
            assert!(file(&mut reader, path) == file(&mut plain, path), "{path}");
        }
        assert_eq!(asked.opened.get(), 1);
        assert_eq!(*asked.keys.borrow(), [FILES[0], FILES[1], FILES[2], FILES[4]].map(|path| start(&disc, path)));
        assert_eq!(*asked.notes.borrow(), [Note::Opened { scrambled: true }, Note::Descrambled(Group::DiscMenu)]);
    }

    #[test]
    fn a_clear_disc_never_comes_to_the_library() {
        let (clear, _) = discs();
        let (drive, asked) = drive(Cursor::new(clear.clone()), &clear, &clear, Does::Right);
        let mut reader = DiscReader::open(drive, 0).unwrap();
        let mut plain = DiscReader::open(Cursor::new(clear), 0).unwrap();
        for path in FILES {
            assert!(file(&mut reader, path) == file(&mut plain, path), "{path}");
        }
        assert_eq!((asked.opened.get(), asked.notes.borrow().len()), (0, 0));
    }

    /// A Blu-ray, or a disc not known yet: whatever its sectors look like.
    #[test]
    fn what_is_no_dvd_is_read_as_it_is() {
        let (_, disc) = discs();
        let library = || -> Result<Box<dyn Keyed>, Fault> { panic!("the library is for DVDs") };
        let layer = Descrambled::new(Cursor::new(disc.clone()), disc.len() as u64, Rc::default(), Box::new(library), Box::new(|_| panic!("nothing happens")));
        let mut read = Vec::new();
        Aligned::new(layer, disc.len() as u64).read_to_end(&mut read).unwrap();
        assert!(read == disc);
    }

    #[test]
    fn what_the_library_cannot_do_comes_as_the_disc_has_it() {
        let (clear, disc) = discs();
        let not_opened = GaveUp::Library(Fault::NotOpened { os: Some(13) });
        let no_key = |path| GaveUp::Library(Fault::KeyNotFound { sector: start(&disc, path) });
        let groups = [Group::DiscMenu, Group::Menu(1), Group::Titles(1), Group::Titles(2)];
        for (does, gave_up) in [
            (Does::NotOpen, vec![(None, not_opened)]),
            (Does::SayClear, vec![(None, GaveUp::NotProtected)]),
            // After the second one no more are looked for.
            (Does::FindNoKey, vec![(Some(groups[0]), no_key(FILES[0])), (Some(groups[1]), no_key(FILES[1])), (None, no_key(FILES[1]))]),
            (Does::Nothing, groups.map(|group| (Some(group), GaveUp::StillScrambled)).to_vec()),
            (Does::Garble, groups.map(|group| (Some(group), GaveUp::WrongKey)).to_vec()),
            (Does::FailToRead, vec![]),
        ] {
            let (drive, asked) = drive(Cursor::new(disc.clone()), &disc, &clear, does);
            let mut reader = DiscReader::open(drive, 0).unwrap();
            let mut plain = DiscReader::open(Cursor::new(disc.clone()), 0).unwrap();
            for path in FILES {
                assert!(file(&mut reader, path) == file(&mut plain, path), "{does:?} {path}");
            }
            assert_eq!(asked.opened.get(), 1, "{does:?}");
            assert_eq!(asked.gave_up(), gave_up, "{does:?}");
        }
    }

    /// A sector the drive refuses is as good as a scrambled one, and one that
    /// is no video's stays an error.
    #[test]
    fn what_the_drive_refuses_is_read_through_the_library() {
        struct Refusing {
            disc: Cursor<Vec<u8>>,
            /// The sector that is read by nobody.
            bad: u64,
        }
        impl Read for Refusing {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let from = self.disc.position() / SECTOR as u64;
                let read = self.disc.read(buf)?;
                let bad = (from..from + (read / SECTOR) as u64).contains(&self.bad);
                if bad || buf[..read].as_chunks().0.iter().any(is_scrambled) { Err(io::ErrorKind::PermissionDenied.into()) } else { Ok(read) }
            }
        }
        impl Seek for Refusing {
            fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
                self.disc.seek(to)
            }
        }
        let (clear, disc) = discs();
        let bad = disc.len() as u64 / SECTOR as u64;
        let (drive, _) = drive(Refusing { disc: Cursor::new(disc.clone()), bad }, &disc, &clear, Does::Right);
        let mut reader = DiscReader::open(drive, 0).unwrap();
        let mut plain = DiscReader::open(Cursor::new(clear.clone()), 0).unwrap();
        assert!(file(&mut reader, FILES[2]) == file(&mut plain, FILES[2]));

        // The information file is the one before the video.
        let bad = start(&disc, FILES[0]) - 1;
        let refusing = Refusing { disc: Cursor::new(disc.clone()), bad };
        let (mut drive, asked) = super::stand::drive(refusing, &disc, &clear, Does::Right);
        drive.seek(SeekFrom::Start(bad * SECTOR as u64)).unwrap();
        assert_eq!(drive.read(&mut [0; SECTOR]).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(asked.opened.get(), 0);
    }
}
