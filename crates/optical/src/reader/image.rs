//! A disc image a reader left, unpacked into the disc's file tree.
//!
//! MakeMKV writes a DVD as one image, sector for sector as on the disc, and so
//! does libdvdcss ([`super::dvdcss`]); the read hands over files. The files are taken out from the image's end
//! towards its start, each from its last chunk to its first, and the image
//! is cut short behind every chunk: the scratch holds the disc once, plus
//! one chunk, never twice. (Where the scratch's file system cannot leave a
//! gap in a file, plus the largest file.) One chunk is held in memory.
//!
//! The image is written from its start on, and each of the disc's files lies
//! in it as on the disc. So once the file system at its start is written,
//! [`placed`] says where the listed files are and will be, and their bytes can
//! be read from the image while the reader still writes it.
//!
//! What the image says is not trusted: only files the disc's navigation
//! lists are taken, under the names it lists, and only at their listed
//! lengths, so neither a name nor a length ever comes from the image.
use std::cell::Cell;
use std::collections::HashMap;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;
use std::rc::Rc;

use mediaprobe::DiscReader;
use scryer_transcode_command::valid_disc_path;

use super::{FileResult, ListedFile};

/// The most copied at once, and held in memory.
const CHUNK: u64 = 8 * 1024 * 1024;

/// The sector a disc is read in: a read may take whole ones.
const SECTOR: u64 = 2048;

/// The image of a DVD, in the folder its files are unpacked into. No file of
/// a disc's own has this name there: those lie under `VIDEO_TS`.
pub(crate) const IMAGE: &str = "disc.image";

/// The longest image whose sectors can be counted. That of one still being
/// written is not known, and no file of it is said to lie past this.
const LONGEST: u64 = (1 << 32) * SECTOR;

/// The file system may say where it begins in the image's last 257 sectors.
/// Those of an image still being written are not there to ask.
const LAST_ASKED: u64 = LONGEST - 257 * SECTOR;

/// Why an image was not unpacked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFault {
    /// It cannot be read as a disc's file system, or past its bounds.
    NotADisc,
    /// A file is of another length than the disc's navigation lists.
    OtherLength,
    /// A file's bytes are not where the image's own listing puts them, or
    /// the image ends before them.
    Incomplete,
    /// The scratch could not be read or written.
    Scratch(ErrorKind),
}

impl std::fmt::Display for ImageFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotADisc => f.write_str("the disc image it wrote cannot be read as a disc"),
            Self::OtherLength => f.write_str("a file in the disc image it wrote is not of its length on the disc"),
            Self::Incomplete => f.write_str("the disc image it wrote does not hold all its files' bytes"),
            Self::Scratch(kind) => write!(f, "the files of the disc image it wrote could not be written to the scratch ({kind})"),
        }
    }
}

/// How unpacking stopped short.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stopped {
    Cancelled,
    Fault(ImageFault),
}

impl From<ImageFault> for Stopped {
    fn from(fault: ImageFault) -> Self {
        Self::Fault(fault)
    }
}

fn scratch(error: io::Error) -> Stopped {
    Stopped::Fault(ImageFault::Scratch(error.kind()))
}

/// The bytes a [`Tracked`] source was asked for since last taken: from the
/// first to past the last. Empty, at the place asked for, when the first
/// read there failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Span {
    pub(crate) start: u64,
    pub(crate) end: u64,
}

/// A source that notes where it is read: the file system reader does not say
/// where a file lies.
pub(crate) struct Tracked<R> {
    inner: R,
    at: u64,
    span: Rc<Cell<Option<Span>>>,
}

impl<R: Seek> Tracked<R> {
    /// `inner`, and where its reads are noted.
    pub(crate) fn new(mut inner: R) -> io::Result<(Self, Rc<Cell<Option<Span>>>)> {
        let at = inner.stream_position()?;
        let span = Rc::new(Cell::new(None));
        Ok((Self { inner, at, span: span.clone() }, span))
    }
}

impl<R: Read> Read for Tracked<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let at = self.at;
        let read = self.inner.read(buf).inspect_err(|_| self.span.set(self.span.get().or(Some(Span { start: at, end: at }))))?;
        if read > 0 {
            let (start, end) = (self.at, self.at.saturating_add(read as u64));
            let span = self.span.get().unwrap_or(Span { start, end });
            self.span.set(Some(Span { start: span.start.min(start), end: span.end.max(end) }));
            self.at = end;
        }
        Ok(read)
    }
}

impl<R: Seek> Seek for Tracked<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.at = self.inner.seek(to)?;
        Ok(self.at)
    }
}

/// One file to take.
struct Taken<'a> {
    /// Its name in the image's own listing.
    name: String,
    listed: &'a ListedFile,
    /// Where it lies in one piece; `None` for a file in several.
    whole: Option<Span>,
}

/// Fill `buf` from `offset` of the image's file `name`.
fn fill<R: Read + Seek>(disc: &mut DiscReader<R>, name: &str, mut offset: u64, buf: &mut [u8]) -> Result<(), Stopped> {
    let mut filled = 0;
    while filled < buf.len() {
        match disc.read_at(name, offset, &mut buf[filled..]) {
            Ok(0) => return Err(ImageFault::Incomplete.into()),
            Ok(read) => {
                filled += read;
                offset = offset.saturating_add(read as u64);
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if matches!(e.kind(), ErrorKind::UnexpectedEof | ErrorKind::InvalidData | ErrorKind::NotFound) => {
                return Err(ImageFault::Incomplete.into());
            }
            Err(e) => return Err(scratch(e)),
        }
    }
    Ok(())
}

/// The first `written` bytes of an image as the start of a longest one. What
/// is not written yet cannot be read, but for the sectors at the end that are
/// asked for another copy of what its start says: they say nothing.
struct Unfinished<R> {
    inner: R,
    at: u64,
    written: u64,
}

impl<R: Read + Seek> Read for Unfinished<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let read = if self.at >= LAST_ASKED {
            buf.fill(0);
            buf.len()
        } else {
            let there = self.written.saturating_sub(self.at).min(buf.len() as u64) as usize;
            self.inner.seek(SeekFrom::Start(self.at))?;
            match self.inner.read(&mut buf[..there])? {
                0 => return Err(ErrorKind::UnexpectedEof.into()),
                read => read,
            }
        };
        self.at = self.at.saturating_add(read as u64);
        Ok(read)
    }
}

impl<R> Seek for Unfinished<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let at = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::End(by) => LONGEST.checked_add_signed(by),
            SeekFrom::Current(by) => self.at.checked_add_signed(by),
        };
        self.at = at.ok_or(ErrorKind::InvalidInput)?;
        Ok(self.at)
    }
}

/// Where each of the `listed` files lies in `image`, of which `written` bytes
/// are there so far; of a file in several pieces, and of an empty one, `None`.
///
/// `None` for all when the image does not say yet: its file system is not all
/// written, or it lacks one of them or gives it another length. Only the file
/// system is read, within the bounds of its reader. Blocks.
pub fn placed(image: impl Read + Seek, written: u64, listed: &[ListedFile]) -> Option<Vec<Option<Range<u64>>>> {
    let (source, span) = Tracked::new(Unfinished { inner: image, at: 0, written }).ok()?;
    let mut disc = DiscReader::open(source, LONGEST).ok()?;
    let lengths: HashMap<&str, u64> = disc.files().collect();
    let names: Vec<String> = listed.iter().map(|f| f.path.to_ascii_uppercase()).collect();
    if names.iter().zip(listed).any(|(name, f)| lengths.get(name.as_str()) != Some(&f.length)) {
        return None;
    }
    drop(lengths);
    // Asked for one byte of it: where that is read, there or not.
    let mut at = |name: &str, offset| {
        span.set(None);
        let _ = disc.read_at(name, offset, &mut [0]);
        span.get().map(|s| s.start)
    };
    let places = names.iter().zip(listed).map(|(name, f)| {
        let last = f.length.checked_sub(1)?;
        let (start, end) = (at(name, 0)?, at(name, last)?);
        (end.checked_sub(start) == Some(last)).then(|| start..end + 1)
    });
    Some(places.collect())
}

/// Take the `listed` files out of the image `image` into `into`, under their
/// listed paths, and remove the image. `moved` hears how many of how many
/// bytes are out after each chunk. A listed file the image lacks is left
/// out; that is for whoever checks the tree against the listing. After an
/// error the image is as far as it was cut, and the caller's to discard.
pub(crate) fn unpack(
    image: &Path,
    into: &Path,
    listed: &[ListedFile],
    mut moved: impl FnMut(u64, u64),
    cancelled: impl Fn() -> bool,
) -> Result<Vec<FileResult>, Stopped> {
    let file = std::fs::OpenOptions::new().read(true).write(true).open(image).map_err(scratch)?;
    let cut = file.try_clone().map_err(scratch)?;
    let (source, span) = Tracked::new(file).map_err(scratch)?;
    let mut disc = DiscReader::open(source, 0).map_err(|_| ImageFault::NotADisc)?;
    let mut taken = {
        let by_name: HashMap<String, &ListedFile> = listed.iter().filter(|f| valid_disc_path(&f.path)).map(|f| (f.path.to_ascii_uppercase(), f)).collect();
        let mut taken = Vec::new();
        for (name, length) in disc.files() {
            let Some(listed) = by_name.get(name) else { continue };
            if listed.length != length {
                return Err(ImageFault::OtherLength.into());
            }
            taken.push(Taken { name: name.to_owned(), listed, whole: None });
        }
        taken
    };
    for file in &mut taken {
        let Some(last) = file.listed.length.checked_sub(1) else { continue };
        let mut at = |offset| {
            span.set(None);
            fill(&mut disc, &file.name, offset, &mut [0]).map(|()| span.get().map(|s| s.start))
        };
        let (first, end) = (at(0)?, at(last)?);
        file.whole = first.zip(end).filter(|(first, end)| end.checked_sub(*first) == Some(last)).map(|(start, end)| Span { start, end: end + 1 });
    }
    // Files in pieces go first, while nothing has been cut; then from the
    // image's end to its start, so what is behind a file is already out.
    taken.sort_by_key(|f| (f.whole.is_some(), std::cmp::Reverse(f.whole.map_or(0, |s| s.end))));
    let total = taken.iter().fold(0u64, |sum, f| sum.saturating_add(f.listed.length));
    let mut out = 0u64;
    let mut buf = Vec::new();
    for (index, file) in taken.iter().enumerate() {
        // Nothing below this is cut while a file still to come reaches it.
        let keep = taken.get(index + 1).and_then(|next| next.whole).map_or(0, |next| next.end);
        let to = into.join(&file.listed.path);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent).map_err(scratch)?;
        }
        let mut writer = std::fs::OpenOptions::new().write(true).create_new(true).open(&to).map_err(scratch)?;
        let mut end = file.listed.length;
        while end > 0 {
            if cancelled() {
                return Err(Stopped::Cancelled);
            }
            let start = (end - 1) / CHUNK * CHUNK;
            // At most CHUNK, so it fits.
            buf.resize((end - start) as usize, 0);
            span.set(None);
            fill(&mut disc, &file.name, start, &mut buf)?;
            if let Some(whole) = file.whole {
                // Its middle lies between its ends, or a cut has already
                // taken what this chunk was read from.
                let (from, to) = (whole.start + start, whole.start + end);
                let read = span.get().is_some_and(|s| s.start.saturating_add(SECTOR) > from && s.end < to.saturating_add(SECTOR));
                if !read {
                    return Err(ImageFault::Incomplete.into());
                }
            }
            writer.seek(SeekFrom::Start(start)).map_err(scratch)?;
            writer.write_all(&buf).map_err(scratch)?;
            if let Some(whole) = file.whole {
                cut.set_len(keep.max(whole.start + start)).map_err(scratch)?;
            }
            out = out.saturating_add(end - start);
            moved(out, total);
            end = start;
        }
    }
    drop((disc, cut));
    std::fs::remove_file(image).map_err(scratch)?;
    let mut files: Vec<FileResult> = taken.iter().map(|f| FileResult { path: f.listed.path.clone(), complete: true, bytes_unreadable: None }).collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::iso_fixture::iso;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("scryer-txc-image-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn listed(files: &[(&str, u64)]) -> Vec<ListedFile> {
        files.iter().map(|(path, length)| ListedFile { path: (*path).into(), length: *length }).collect()
    }

    /// Bytes that tell their own place.
    fn bytes(salt: u8, length: usize) -> Vec<u8> {
        (0..length).map(|i| (i / 251) as u8 ^ (i % 251) as u8 ^ salt).collect()
    }

    fn plain(image: &Path, into: &Path, listed: &[ListedFile]) -> Result<Vec<FileResult>, Stopped> {
        unpack(image, into, listed, |_, _| {}, || false)
    }

    /// The directory record of `name`, for a test to change.
    fn record(image: &[u8], name: &str) -> usize {
        let name = format!("{name};1");
        image.windows(name.len()).position(|w| w == name.as_bytes()).unwrap() - 33
    }

    fn set32(image: &mut [u8], at: usize, value: u32) {
        image[at..at + 4].copy_from_slice(&value.to_le_bytes());
        image[at + 4..at + 8].copy_from_slice(&value.to_be_bytes());
    }

    #[test]
    fn the_listed_files_come_out_and_the_image_goes() {
        let dir = dir("good");
        let (image, into) = (dir.join("image"), dir.join("tree"));
        let (first, second) = (bytes(1, 2 * CHUNK as usize + 700), bytes(2, 5_000));
        std::fs::write(
            &image,
            iso(&[
                ("VIDEO_TS/VIDEO_TS.IFO", b"synthetic".to_vec()),
                ("VIDEO_TS/VTS_01_1.VOB", first.clone()),
                ("VIDEO_TS/VTS_01_2.VOB", second.clone()),
                ("VIDEO_TS/EMPTY.VOB", Vec::new()),
                ("AUTORUN.INF", b"not listed".to_vec()),
            ]),
        )
        .unwrap();
        let mut heard = Vec::new();
        let whole = std::fs::metadata(&image).unwrap().len();
        let mut left = whole;
        // One listed file the image lacks, one in other letter case.
        let list = listed(&[
            ("VIDEO_TS/VIDEO_TS.IFO", 9),
            ("VIDEO_TS/vts_01_1.vob", first.len() as u64),
            ("VIDEO_TS/VTS_01_2.VOB", 5_000),
            ("VIDEO_TS/EMPTY.VOB", 0),
            ("VIDEO_TS/VTS_09_1.VOB", 7),
        ]);
        let files = unpack(
            &image,
            &into,
            &list,
            |done, of| {
                let now = std::fs::metadata(&image).unwrap().len();
                assert!(now <= left, "the image only gets shorter");
                assert!(now + done <= whole + CHUNK, "the scratch never holds the disc twice");
                left = now;
                heard.push((done, of));
            },
            || false,
        )
        .unwrap();
        assert_eq!(
            files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(),
            ["VIDEO_TS/EMPTY.VOB", "VIDEO_TS/VIDEO_TS.IFO", "VIDEO_TS/VTS_01_2.VOB", "VIDEO_TS/vts_01_1.vob"]
        );
        assert!(files.iter().all(|f| f.complete && f.bytes_unreadable.is_none()));
        assert_eq!(std::fs::read(into.join("VIDEO_TS/vts_01_1.vob")).unwrap(), first);
        assert_eq!(std::fs::read(into.join("VIDEO_TS/VTS_01_2.VOB")).unwrap(), second);
        assert_eq!(std::fs::read(into.join("VIDEO_TS/VIDEO_TS.IFO")).unwrap(), b"synthetic");
        assert_eq!(std::fs::read(into.join("VIDEO_TS/EMPTY.VOB")).unwrap(), b"");
        assert!(!image.exists() && !into.join("AUTORUN.INF").exists());
        let total = first.len() as u64 + 5_009;
        assert!(heard.windows(2).all(|w| w[0].0 < w[1].0) && heard.last() == Some(&(total, total)), "{heard:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Where the files lie is told as soon as the file system is written, long
    /// before they are, and not before that.
    #[test]
    fn files_are_placed_once_the_file_system_is_written() {
        let (first, second) = (bytes(1, 300 * 2048 + 700), bytes(2, 5_000));
        let image = iso(&[("VIDEO_TS/VTS_01_1.VOB", first.clone()), ("VIDEO_TS/VTS_01_2.VOB", second.clone()), ("VIDEO_TS/EMPTY.VOB", vec![])]);
        let list = listed(&[("VIDEO_TS/VTS_01_2.VOB", 5_000), ("VIDEO_TS/vts_01_1.vob", first.len() as u64), ("VIDEO_TS/EMPTY.VOB", 0)]);
        let placed = |written: usize, list: &[ListedFile]| placed(io::Cursor::new(&image[..written]), written as u64, list);
        let whole = placed(image.len(), &list).expect("all of it is there");
        let taken = |place: &Option<Range<u64>>| place.clone().map(|p| image[p.start as usize..p.end as usize].to_vec());
        assert_eq!(whole.iter().map(taken).collect::<Vec<_>>(), [Some(second), Some(first), None]);
        // Descriptors, two folders, and what is asked at sector 256.
        for written in [0, 1, 17 * 2048, 19 * 2048, 20 * 2048 - 1, 256 * 2048] {
            assert_eq!(placed(written, &list), None, "{written} bytes");
        }
        assert_eq!(placed(257 * 2048, &list), Some(whole), "before the first file is all there");
        for other in [("VIDEO_TS/VTS_01_2.VOB", 4_999), ("VIDEO_TS/VTS_09_1.VOB", 7)] {
            assert_eq!(placed(image.len(), &listed(&[other])), None);
        }
        let zeroes = vec![0; 300 * 2048];
        assert_eq!(super::placed(io::Cursor::new(&zeroes), zeroes.len() as u64, &list), None);
    }

    /// Two files over the same sectors, as some discs list them, both come
    /// out whole: the image is not cut below a file still to come.
    #[test]
    fn files_that_share_sectors_both_come_out() {
        let dir = dir("shared");
        let (image, into) = (dir.join("image"), dir.join("tree"));
        let (a, b) = (bytes(1, 6 * 2048), bytes(2, 3 * 2048));
        let mut disc = iso(&[("VIDEO_TS/VTS_01_1.VOB", a.clone()), ("VIDEO_TS/VTS_02_1.VOB", b)]);
        // The second starts two sectors into the first.
        let (first, second) = (record(&disc, "VTS_01_1.VOB"), record(&disc, "VTS_02_1.VOB"));
        let sector = u32::from_le_bytes(disc[first + 2..first + 6].try_into().unwrap());
        set32(&mut disc, second + 2, sector + 2);
        std::fs::write(&image, disc).unwrap();
        let list = listed(&[("VIDEO_TS/VTS_01_1.VOB", 6 * 2048), ("VIDEO_TS/VTS_02_1.VOB", 3 * 2048)]);
        assert_eq!(plain(&image, &into, &list).unwrap().len(), 2);
        assert_eq!(std::fs::read(into.join("VIDEO_TS/VTS_01_1.VOB")).unwrap(), a);
        assert_eq!(std::fs::read(into.join("VIDEO_TS/VTS_02_1.VOB")).unwrap(), a[2 * 2048..5 * 2048]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_image_that_is_not_the_disc_is_refused() {
        let dir = dir("refused");
        let (image, into) = (dir.join("image"), dir.join("tree"));
        let disc = iso(&[("VIDEO_TS/VTS_01_1.VOB", bytes(1, 9_000))]);
        let list = listed(&[("VIDEO_TS/VTS_01_1.VOB", 9_000)]);
        let refused = |bytes: &[u8], list: &[ListedFile]| {
            let _ = std::fs::remove_dir_all(&into);
            std::fs::write(&image, bytes).unwrap();
            plain(&image, &into, list).unwrap_err()
        };
        // Cut short, empty, and no disc at all.
        assert_eq!(refused(&disc[..disc.len() - 4 * 2048], &list), ImageFault::NotADisc.into());
        assert_eq!(refused(b"", &list), ImageFault::NotADisc.into());
        assert_eq!(refused(&vec![7; 64 * 2048], &list), ImageFault::NotADisc.into());
        // Longer or shorter than the disc lists it.
        for length in [8_999, 9_001] {
            assert_eq!(refused(&disc, &listed(&[("VIDEO_TS/VTS_01_1.VOB", length)])), ImageFault::OtherLength.into());
        }
        assert!(!into.exists(), "nothing is written before the lengths are checked");
        // A file already there is not written over.
        std::fs::create_dir_all(into.join("VIDEO_TS")).unwrap();
        std::fs::write(into.join("VIDEO_TS/VTS_01_1.VOB"), b"held").unwrap();
        assert_eq!(plain(&image, &into, &list).unwrap_err(), ImageFault::Scratch(ErrorKind::AlreadyExists).into());
        assert_eq!(std::fs::read(into.join("VIDEO_TS/VTS_01_1.VOB")).unwrap(), b"held");
        assert_eq!(unpack(&image, &dir.join("other"), &list, |_, _| {}, || true).unwrap_err(), Stopped::Cancelled);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// No name of the image's own reaches the scratch, and a listed name
    /// that is no plain disc path is not taken either.
    #[test]
    fn names_come_from_the_listing_alone() {
        let dir = dir("names");
        let (image, into) = (dir.join("image"), dir.join("tree"));
        let mut disc = iso(&[("VIDEO_TS/UP_VTS.VOB", b"sample".to_vec())]);
        let at = record(&disc, "UP_VTS.VOB") + 33;
        disc[at..at + 3].copy_from_slice(b"../");
        std::fs::write(&image, disc).unwrap();
        let list = listed(&[("VIDEO_TS/../VTS.VOB", 6), ("VIDEO_TS/UP_VTS.VOB", 6)]);
        // Refused as a disc, or nothing taken; never written.
        assert!(plain(&image, &into, &list).is_ok_and(|files| files.is_empty()) || !into.exists());
        assert!(!dir.join("VTS.VOB").exists() && !into.join("VTS.VOB").exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
