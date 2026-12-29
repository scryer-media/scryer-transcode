//! A DVD copied sector by sector into an image, descrambled.
//!
//! The disc's file system says where its video files are, the same map the
//! early menu is read with (`crate::menu_clips::descrambled`). The sectors of
//! a file are read through libdvdcss with the key of the file's group, taken
//! when the copy comes to it; all others as the drive gives them. A disc that
//! is not protected is read without a key throughout.
//!
//! [`BLOCK`] sectors are held at once, whatever the disc's length. A block of
//! video is written only once none of it is scrambled any more and it reads as
//! video does, so what is in the image is right, but for its last sector while
//! that is being written.
//!
//! The image is synced to the disk every [`SYNCED`] bytes, before anything
//! is written after them. So once the system went down in the middle, only what
//! lies past the last such place may be missing, and a file system gives that
//! back as zeros ([`settle`]).
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use super::GaveWay;
use crate::dvd_sectors::{SECTOR, implausible, is_scrambled};
use crate::menu_clips::descrambled::{Group, Keyed, Library, Places, placed};
use crate::menu_clips::device;

/// The most sectors read at once: 64 KiB.
const BLOCK: usize = 32;

/// Where the image is synced: 32 MiB.
const SYNCED: u64 = 32 << 20;
const SYNCED_SECTORS: u64 = SYNCED / SECTOR as u64;

/// After so many sectors it is said how far the copy is: every MiB.
const TOLD: u64 = 512;

/// The disc's volume descriptor, which tells one disc from another.
const VOLUME: u64 = 16;

/// Why the copy stopped short.
#[derive(Debug)]
pub(super) enum Stopped {
    GaveWay(GaveWay),
    /// The image could not be written.
    Scratch(io::Error),
}

impl From<GaveWay> for Stopped {
    fn from(why: GaveWay) -> Self {
        Self::GaveWay(why)
    }
}

/// Make the image at `path`, which a read that was cut off left, the start of
/// one that can be gone on with, and tell how long that is: 0 when there is
/// none. Called before anything reads it. A last sector that was not
/// written whole is cut off, and so is all past the last place it was synced
/// when a sector there is all zeros: the disc may have such sectors, and then
/// they are only read again.
pub fn settle(path: &Path) -> io::Result<u64> {
    match std::fs::symlink_metadata(path) {
        Ok(at) if at.file_type().is_file() => {}
        Ok(_) => return Err(io::ErrorKind::InvalidInput.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    }
    let mut image = OpenOptions::new().read(true).write(true).open(path)?;
    let length = image.metadata()?.len();
    let mut whole = length - length % SECTOR as u64;
    // What lies before this was synced before a byte after it was written.
    let synced = whole.saturating_sub(1) / SYNCED * SYNCED;
    image.seek(SeekFrom::Start(synced))?;
    let mut block = [[0; SECTOR]; BLOCK];
    let mut at = synced;
    while at < whole {
        let sectors = ((whole - at) / SECTOR as u64).min(BLOCK as u64) as usize;
        let block = block.get_mut(..sectors).unwrap_or_default();
        image.read_exact(block.as_flattened_mut())?;
        if block.iter().any(|sector| sector.iter().all(|b| *b == 0)) {
            whole = synced;
        }
        at += (sectors * SECTOR) as u64;
    }
    if whole < length {
        image.set_len(whole)?;
        image.sync_all()?;
    }
    Ok(whole)
}

/// The image at `path`, a new one or the start of one ([`settle`]).
pub(super) fn open(path: &Path) -> io::Result<File> {
    match device::create(path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => OpenOptions::new().read(true).write(true).open(path),
        new => new,
    }
}

/// Fill `sectors` from `sector` of `disc` on.
fn raw(disc: &mut (impl Read + Seek), sector: u64, sectors: &mut [[u8; SECTOR]]) -> io::Result<()> {
    disc.seek(SeekFrom::Start(sector * SECTOR as u64))?;
    disc.read_exact(sectors.as_flattened_mut())
}

/// Fill `sectors` from `sector` on through the library; the system's error
/// when that failed.
fn keyed(library: &mut dyn Keyed, mut sector: u64, mut sectors: &mut [[u8; SECTOR]]) -> Result<(), Option<i32>> {
    while !sectors.is_empty() {
        let read = match library.read(sector, sectors) {
            Ok(0) => return Err(None),
            Ok(read) => read.min(sectors.len()),
            Err(fault) => return Err(fault.os()),
        };
        sector += read as u64;
        sectors = sectors.get_mut(read..).unwrap_or_default();
    }
    Ok(())
}

/// What has a sector, and so how it is read.
#[derive(Clone, Copy)]
enum Run {
    /// A video file whose group's key is taken at `key`.
    Video { group: Group, key: u64 },
    /// Everything else.
    Other,
}

/// What lies at `sector`, and the sector it ends before.
fn run_at(places: &Places, sector: u64, of: u64) -> (Run, u64) {
    if let Some(file) = places.files.iter().find(|file| file.sectors.contains(&sector)) {
        return (Run::Video { group: file.group, key: file.key }, file.sectors.end.min(of));
    }
    let next = places.files.iter().map(|file| file.sectors.start).filter(|start| *start > sector).min();
    (Run::Other, next.unwrap_or(of).min(of))
}

/// How much of the disc `image` has the start of, in sectors. One that is not
/// the start of this disc is emptied.
fn start(disc: &mut (impl Read + Seek), of: u64, image: &mut File) -> Result<u64, Stopped> {
    let length = image.metadata().map_err(Stopped::Scratch)?.len();
    let there = length / SECTOR as u64;
    let mut same = there > VOLUME && there <= of;
    if same {
        let (mut here, mut on_disc) = ([[0; SECTOR]; 1], [[0; SECTOR]; 1]);
        raw(image, VOLUME, &mut here).map_err(Stopped::Scratch)?;
        raw(disc, VOLUME, &mut on_disc).map_err(|e| GaveWay::SectorNotRead { sector: VOLUME, os: e.raw_os_error() })?;
        same = here == on_disc;
    }
    let from = if same { there } else { 0 };
    image.set_len(from * SECTOR as u64).and_then(|()| image.seek(SeekFrom::End(0))).map_err(Stopped::Scratch)?;
    Ok(from)
}

/// Copy `disc`, of `length` bytes, into `image`, going on where that ends.
/// `library` is called once at most. `tell` hears how many of how many
/// sectors the image holds.
pub(super) fn copy<D: Read + Seek>(mut disc: D, length: u64, library: &mut Library, mut image: File, mut tell: impl FnMut(u64, u64)) -> Result<(), Stopped> {
    let of = length / SECTOR as u64;
    let mut at = start(&mut disc, of, &mut image)?;
    tell(at, of);
    if at == of && of > 0 {
        return Ok(());
    }
    let places = placed(&mut disc).map_err(|_| GaveWay::NotPlaced)?;
    if places.files.is_empty() {
        return Err(GaveWay::NotPlaced.into());
    }
    let mut library = library().map_err(|fault| GaveWay::NotOpened { os: fault.os() })?;
    let protected = library.is_scrambled();
    if protected && places.left_out {
        return Err(GaveWay::NotPlaced.into());
    }
    let mut block = [[0; SECTOR]; BLOCK];
    let mut current = None;
    let mut told = at;
    while at < of {
        let (run, end) = run_at(&places, at, of);
        // What is written after a place it is synced at waits for that.
        let synced = (at / SYNCED_SECTORS + 1) * SYNCED_SECTORS;
        let sectors = end.min(synced).saturating_sub(at).clamp(1, BLOCK as u64) as usize;
        let block = block.get_mut(..sectors).unwrap_or_default();
        if let Run::Video { group, key } = run
            && protected
            && current != Some(group)
        {
            library.take_key(key).map_err(|_| {
                let said = library.said();
                if !said.is_empty() {
                    eprintln!("libdvdcss found no key for {group}: {said}");
                }
                GaveWay::KeyNotFound { sector: key }
            })?;
            current = Some(group);
        }
        let mut read = |sector, sectors: &mut [[u8; SECTOR]]| match run {
            Run::Video { .. } if protected => keyed(library.as_mut(), sector, sectors),
            Run::Video { .. } | Run::Other => raw(&mut disc, sector, sectors).map_err(|e| e.raw_os_error()),
        };
        if read(at, block).is_err() {
            // One bad sector fails all that are read with it: which it is, or
            // that there is none this time, is seen one by one.
            for (sector, one) in (at..).zip(block.chunks_mut(1)) {
                read(sector, one).map_err(|os| GaveWay::SectorNotRead { sector, os })?;
            }
        }
        if let Run::Video { .. } = run {
            if let Some(n) = block.iter().position(is_scrambled) {
                return Err(GaveWay::StillScrambled { sector: at + n as u64 }.into());
            }
            if protected && implausible(block) {
                return Err(GaveWay::KeyWrong { sector: at }.into());
            }
        }
        image.write_all(block.as_flattened()).map_err(Stopped::Scratch)?;
        at += sectors as u64;
        if at.is_multiple_of(SYNCED_SECTORS) {
            image.sync_data().map_err(Stopped::Scratch)?;
        }
        if at - told >= TOLD || at == of {
            tell(at, of);
            told = at;
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::cell::Cell;
    use std::io::Cursor;
    use std::path::PathBuf;
    use std::rc::Rc;

    use super::*;
    use crate::menu_clips::descrambled::stand::{Asked, Does, FILES, discs, library};

    /// A folder of a test's own, gone when dropped.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let at = std::env::temp_dir().join(format!("scryer-dvdcss-copy-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&at);
            std::fs::create_dir_all(&at).unwrap();
            Self(at)
        }

        fn image(&self) -> PathBuf {
            self.0.join("image.part")
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A drive that does not read one sector, so many times.
    struct Bad<'a> {
        disc: Cursor<&'a [u8]>,
        sector: u64,
        times: Rc<Cell<u32>>,
    }

    impl Read for Bad<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let (from, to) = (self.disc.position(), self.disc.position() + buf.len() as u64);
            let bad = self.sector * SECTOR as u64;
            if (from..to).contains(&bad) && self.times.get() > 0 {
                self.times.set(self.times.get() - 1);
                return Err(io::Error::from_raw_os_error(5));
            }
            self.disc.read(buf)
        }
    }

    impl Seek for Bad<'_> {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.disc.seek(to)
        }
    }

    /// Copy `disc` into the image at `path`; what came of it, and what was
    /// asked of the library.
    fn copied(disc: &[u8], clear: &[u8], does: Does, path: &Path) -> (Result<(), GaveWay>, Rc<Asked>) {
        let asked = Rc::<Asked>::default();
        let ended = run(Cursor::new(disc), disc.len() as u64, &mut library(disc, clear, does, &asked), path);
        (ended, asked)
    }

    fn run(disc: impl Read + Seek, length: u64, library: &mut Library, path: &Path) -> Result<(), GaveWay> {
        let mut last = None;
        let ended = copy(disc, length, library, open(path).unwrap(), |at, of| {
            assert!(last.is_none_or(|last| last < at), "it only grows");
            assert_eq!(of, length / SECTOR as u64);
            // What is told of is there to be read.
            assert!(std::fs::metadata(path).unwrap().len() >= at * SECTOR as u64);
            last = Some(at);
        });
        ended.map_err(|stopped| match stopped {
            Stopped::GaveWay(why) => why,
            Stopped::Scratch(e) => panic!("{e}"),
        })
    }

    /// Where each of [`FILES`] starts.
    fn starts(disc: &[u8]) -> Vec<u64> {
        placed(Cursor::new(disc)).unwrap().files.iter().map(|file| file.sectors.start).collect()
    }

    #[test]
    fn a_clear_disc_comes_out_as_it_is_without_a_key() {
        let (clear, _) = discs();
        let folder = Folder::new("clear");
        let (ended, asked) = copied(&clear, &clear, Does::SayClear, &folder.image());
        assert_eq!(ended, Ok(()));
        assert!(std::fs::read(folder.image()).unwrap() == clear);
        assert_eq!((asked.opened.get(), asked.keys.borrow().len(), asked.reads.get()), (1, 0, 0));
    }

    #[test]
    fn a_scrambled_disc_comes_out_clear_with_each_key_taken_where_its_files_start() {
        let (clear, disc) = discs();
        let folder = Folder::new("scrambled");
        let (ended, asked) = copied(&disc, &clear, Does::Right, &folder.image());
        assert_eq!(ended, Ok(()));
        assert!(std::fs::read(folder.image()).unwrap() == clear);
        let at = starts(&disc);
        // The second file of a set's titles has the first one's.
        assert_eq!(*asked.keys.borrow(), [at[0], at[1], at[2], at[4]]);
    }

    #[test]
    fn what_it_cannot_do_is_typed_and_nothing_scrambled_is_written() {
        let (clear, disc) = discs();
        let first = starts(&disc)[0];
        // The first video is a navigation pack, which is never scrambled.
        let scrambled = disc.as_chunks().0.iter().position(is_scrambled).unwrap() as u64;
        for (does, why) in [
            (Does::NotOpen, GaveWay::NotOpened { os: Some(13) }),
            (Does::FindNoKey, GaveWay::KeyNotFound { sector: first }),
            (Does::Nothing, GaveWay::StillScrambled { sector: scrambled }),
            (Does::Garble, GaveWay::KeyWrong { sector: first }),
            (Does::FailToRead, GaveWay::SectorNotRead { sector: first, os: Some(5) }),
            // The drive says that it is not protected, and it is.
            (Does::SayClear, GaveWay::StillScrambled { sector: scrambled }),
        ] {
            let folder = Folder::new(&format!("{does:?}"));
            let (ended, _) = copied(&disc, &clear, does, &folder.image());
            assert_eq!(ended, Err(why), "{does:?}");
            let left = std::fs::read(folder.image()).unwrap();
            assert!(left.len() <= first as usize * SECTOR && clear.starts_with(&left), "{does:?}");
        }
    }

    #[test]
    fn a_disc_that_does_not_say_where_all_its_video_is_is_given_up() {
        let video = vec![1; SECTOR];
        let named = crate::iso_fixture::iso(&[(FILES[2], video.clone()), ("VIDEO_TS/VTS_AA_1.VOB", video)]);
        let none = crate::iso_fixture::iso(&[("VIDEO_TS/VIDEO_TS.IFO", vec![1])]);
        for (name, disc) in [("named", named), ("none", none), ("noise", vec![7; 40 * SECTOR])] {
            let folder = Folder::new(name);
            assert_eq!(copied(&disc, &disc, Does::Right, &folder.image()).0, Err(GaveWay::NotPlaced), "{name}");
        }
    }

    #[test]
    fn a_sector_the_drive_does_not_read_ends_it_and_is_not_filled_in() {
        let (clear, disc) = discs();
        // The information file's, which is read without a key.
        let sector = starts(&disc)[0] - 1;
        // Read once more it comes: with its block, alone, and never.
        for (times, ended) in [(1, Ok(())), (2, Err(GaveWay::SectorNotRead { sector, os: Some(5) }))] {
            let folder = Folder::new(&format!("bad-{times}"));
            let asked = Rc::<Asked>::default();
            let bad = Bad { disc: Cursor::new(&disc), sector, times: Rc::new(Cell::new(times)) };
            assert_eq!(run(bad, disc.len() as u64, &mut library(&disc, &clear, Does::Right, &asked), &folder.image()), ended);
            let left = std::fs::read(folder.image()).unwrap();
            assert!(clear.starts_with(&left));
            assert_eq!(left.len() == clear.len(), ended.is_ok());
        }
    }

    /// Wherever it was cut off, a sector's middle included.
    #[test]
    fn a_copy_that_was_cut_off_is_gone_on_with() {
        let (clear, disc) = discs();
        let at = starts(&disc);
        let folder = Folder::new("resumed");
        let sectors = clear.len() / SECTOR;
        for cut in [0, 5, 17, at[0] as usize, at[2] as usize - 1, at[3] as usize + 7, at[4] as usize + 39, sectors] {
            for more in [0, 100] {
                let there = (cut * SECTOR + more).min(clear.len());
                std::fs::write(folder.image(), &clear[..there]).unwrap();
                let (ended, asked) = copied(&disc, &clear, Does::Right, &folder.image());
                assert_eq!(ended, Ok(()), "{cut} {more}");
                assert!(std::fs::read(folder.image()).unwrap() == clear, "{cut} {more}");
                let keys = asked.keys.borrow();
                let from = if cut < 17 { 0 } else { cut as u64 };
                // The key of the file it is in the middle of is taken again,
                // where its group starts.
                let groups = [(at[0], at[0] + 40), (at[1], at[1] + 40), (at[2], at[3] + 40), (at[4], at[4] + 40)];
                assert_eq!(*keys, groups.iter().filter(|(_, end)| *end > from).map(|(key, _)| *key).collect::<Vec<_>>(), "{cut} {more}");
            }
        }
    }

    #[test]
    fn what_is_not_the_start_of_this_disc_is_not_gone_on_with() {
        let (clear, disc) = discs();
        let folder = Folder::new("another");
        let mut another = clear.clone();
        another[16 * SECTOR + 40] ^= 1;
        let longer = [clear.clone(), vec![9; SECTOR]].concat();
        for there in [another, longer] {
            std::fs::write(folder.image(), &there).unwrap();
            assert_eq!(copied(&disc, &clear, Does::Right, &folder.image()).0, Ok(()));
            assert!(std::fs::read(folder.image()).unwrap() == clear);
        }
    }

    #[test]
    fn an_image_is_cut_to_what_is_known_to_be_written() {
        let folder = Folder::new("settled");
        let path = folder.image();
        assert_eq!(settle(&path).unwrap(), 0, "there is none");
        assert!(!path.exists());
        // Part of a sector.
        std::fs::write(&path, vec![1; 5 * SECTOR + 7]).unwrap();
        assert_eq!(settle(&path).unwrap(), 5 * SECTOR as u64);
        assert_eq!(settle(&path).unwrap(), 5 * SECTOR as u64, "it is settled");
        // Zeros before the last place it was synced are the disc's own, and
        // after it they may be what a system that went down left.
        let synced = SYNCED as usize;
        let mut image = vec![1; synced + 3 * SECTOR];
        image[4 * SECTOR..5 * SECTOR].fill(0);
        std::fs::write(&path, &image).unwrap();
        assert_eq!(settle(&path).unwrap(), image.len() as u64);
        image[synced + SECTOR..synced + 2 * SECTOR].fill(0);
        std::fs::write(&path, &image).unwrap();
        assert_eq!(settle(&path).unwrap(), SYNCED);
        // Up to that place it was all written before it was synced, which may
        // not have come to pass.
        assert_eq!(settle(&path).unwrap(), 0);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        // What is no file is left alone.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(settle(&path).is_err() && path.is_dir());
    }
}
