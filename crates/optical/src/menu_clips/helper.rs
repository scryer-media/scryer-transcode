//! The process that fetches a disc's menu clips: the worker's executable
//! started with [`SUBCOMMAND`], the device, the disc's fingerprint, the file
//! to write and the library's candidate paths. It writes the frame to a file
//! of its own and says how it ended in one line on standard output: "done"
//! or the fault's code. The library may write there too; every other line
//! is ignored. Why a disc did not open goes to standard error, for the log.
//!
//! Whatever the library starts is ended before this process is
//! ([`crate::decrypt::started`]): when the fetch is over, and when its
//! standard input closes, which is how the worker stops it.
use std::ffi::OsString;
use std::process::ExitCode;

use scryer_transcode_link::menu_clips::MenuClipsFault;

/// The worker's hidden first argument that starts the helper.
pub const SUBCOMMAND: &str = "menu-clips-helper";

/// MakeMKV's library, by the name its Linux build installs.
pub const LIBRARY: &str = "libmmbd.so.0";

const DONE: &str = "MENU_CLIPS_DONE";

/// How the helper says it ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum End {
    Done,
    Fault(MenuClipsFault),
}

/// The end a line of its output states, if it states one.
pub(super) fn said(line: &str) -> Option<End> {
    let line = line.trim_end_matches(['\r', '\n']);
    if line == DONE { Some(End::Done) } else { MenuClipsFault::from_code(line).map(End::Fault) }
}

pub(super) fn hex(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code, reason = "the helper runs on Linux only"))]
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
    #[cfg(target_os = "linux")]
    {
        use crate::decrypt::started;
        let (line, disc, code) = match if started::own() { linux::fetch_to_file(args) } else { Err(MenuClipsFault::HelperFailed) } {
            Ok(disc) => (DONE, disc, ExitCode::SUCCESS),
            Err(fault) => (fault.code(), None, ExitCode::FAILURE),
        };
        // The frame is written; closing the disc comes after it is said.
        say(line);
        drop(disc);
        started::end();
        code
    }
    #[cfg(not(target_os = "linux"))]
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

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::PathBuf;

    use mediaprobe::DiscReader;

    use super::*;
    use crate::decrypt::library::Mmbd;

    /// Fetch to the named file, giving back what must still be closed.
    pub(super) fn fetch_to_file(mut args: impl Iterator<Item = OsString>) -> Result<Option<Mmbd>, MenuClipsFault> {
        let mut next = || args.next().ok_or(MenuClipsFault::HelperFailed);
        let device = PathBuf::from(next()?);
        let fingerprint = next()?.to_str().and_then(from_hex).ok_or(MenuClipsFault::HelperFailed)?;
        let into = PathBuf::from(next()?);
        let libraries: Vec<PathBuf> = args.map(PathBuf::from).collect();
        let disc = std::fs::File::open(&device).and_then(|file| DiscReader::open(file, 0)).map_err(|_| MenuClipsFault::DiscUnreadable)?;
        let (frame, library) =
            fetch(disc, fingerprint, || Mmbd::open(&libraries, &device).inspect_err(|fault| eprintln!("the library did not open the disc: {fault:?}")))?;
        let written = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&into).and_then(|mut file| file.write_all(&frame));
        written.map_err(|_| MenuClipsFault::HelperFailed)?;
        Ok(library)
    }
}

#[cfg(any(target_os = "linux", all(test, unix)))]
pub(super) use fetching::*;

#[cfg(any(target_os = "linux", all(test, unix)))]
mod fetching {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::io::{self, Read, Seek};
    use std::rc::Rc;

    use mediaprobe::DiscReader;
    use scryer_transcode_link::checkin::DiscFormat;
    use scryer_transcode_link::menu_clips::{MAX_CLIP_BYTES, MAX_CLIPS, MAX_MENU_CLIPS_BYTES, MenuClipsFault, encode};
    use scryer_transcode_link::messages::PassEnd;

    use crate::decrypt::{Decrypting, Decryptor, OpenFault, RangeFault, UNIT};
    use crate::linux_backend::Folder;
    use crate::menu::{MenuFiles, Streams, menu_files};
    use crate::navigation;
    use crate::reader::format_of;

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

    /// Fetch the menu's clips from `disc`, which must be the one with
    /// `fingerprint`, and the opened decryptor, for the caller to close.
    /// `open` is called at most once, for the first clip.
    pub(crate) fn fetch<R: Read + Seek + 'static, D: Decryptor>(
        disc: DiscReader<R>,
        fingerprint: [u8; 32],
        open: impl FnMut() -> Result<D, OpenFault>,
    ) -> Result<(Vec<u8>, Option<D>), MenuClipsFault> {
        let disc = Rc::new(RefCell::new(disc));
        let frame = navigation::encode(&Folder(disc.clone()), Some(fingerprint), &|| false).map_err(|end| match end {
            PassEnd::PassDiscTooLarge => MenuClipsFault::TooLarge,
            _ => MenuClipsFault::DiscUnreadable,
        })?;
        let nav = navigation::decode(&frame).map_err(|_| MenuClipsFault::DiscUnreadable)?;
        let listed: HashMap<&str, u64> =
            nav.entries.iter().filter(|e| scryer_transcode_command::disc_stream_file(&e.path)).map(|e| (e.path.as_str(), e.length)).collect();
        if format_of(listed.keys().copied()) != DiscFormat::BluRay {
            return Err(MenuClipsFault::NotBluRay);
        }
        let listed = listed.into_iter().map(|(path, length)| (path.to_owned(), length)).collect();
        let mut clips = Clips { disc: Decrypting::new(disc, listed, open), got: HashMap::new(), bytes: 0, fault: None };
        let found = menu_files(&nav, &mut clips);
        if let Some(fault) = clips.fault {
            return Err(fault);
        }
        let backgrounds = match found {
            MenuFiles::Found { backgrounds, .. } => backgrounds,
            MenuFiles::NoMenu => return Err(MenuClipsFault::NoMenu),
            MenuFiles::Needs(_) | MenuFiles::Unreadable => return Err(MenuClipsFault::ClipNotFound),
        };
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
        Ok((frame, clips.disc.into_decryptor()))
    }

    /// The disc's clips, each read and decrypted whole, up to
    /// [`MAX_CLIP_BYTES`], when the menu first opens it.
    struct Clips<R, D, O> {
        disc: Decrypting<R, D, O>,
        got: HashMap<String, Vec<u8>>,
        bytes: u64,
        /// The first fault met. Nothing is read after it.
        fault: Option<MenuClipsFault>,
    }

    impl<R: Read + Seek, D: Decryptor, O: FnMut() -> Result<D, OpenFault>> Clips<R, D, O> {
        /// Whether a clip of `length` still fits a frame.
        fn fits(&self, length: u64) -> bool {
            // The manifest takes some of the frame.
            self.got.len() < MAX_CLIPS && self.bytes + length.min(MAX_CLIP_BYTES) <= MAX_MENU_CLIPS_BYTES - (1 << 20)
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
            if !self.fits(listed) {
                return Err(MenuClipsFault::TooLarge);
            }
            let wanted = listed.min(MAX_CLIP_BYTES);
            let mut bytes = Vec::new();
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
            self.clip(path).map_err(|_| io::ErrorKind::InvalidData)?;
            let bytes = self.got.get(path).ok_or(io::ErrorKind::NotFound)?;
            let rest = usize::try_from(offset).ok().and_then(|at| bytes.get(at..)).unwrap_or_default();
            let n = rest.len().min(buf.len());
            buf[..n].copy_from_slice(&rest[..n]);
            Ok(n)
        }

        fn readable(&self, listed: u64) -> u64 {
            listed.min(MAX_CLIP_BYTES)
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::decrypt::{Decryptor, OpenFault, UNIT};
    use crate::iso_fixture::iso;
    use crate::linux_backend::Folder;
    use crate::menu_fixture::{EPISODE_CLIP, MENU_CLIP, java_files, menu_clip, menu_disc};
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
    fn fetched(files: &[(&'static str, Vec<u8>)], stand: impl Fn() -> Result<Stand, OpenFault>) -> (Result<Vec<(String, Vec<u8>)>, MenuClipsFault>, u32) {
        let image = image(files);
        let opened = Cell::new(0);
        let print = fingerprint(&image);
        let got = fetch(open(image), print, || {
            opened.set(opened.get() + 1);
            stand()
        });
        let clips = got.map(|(frame, _)| decode(&frame).unwrap().iter().map(|(e, b)| (e.path.clone(), b.to_vec())).collect());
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

    #[test]
    fn each_failure_is_its_own_fault() {
        let disc = menu_disc(300, 1);
        for (open, fault) in [(OpenFault::LibraryMissing, MenuClipsFault::LibraryMissing), (OpenFault::NotOpened(None), MenuClipsFault::OpenFailed)] {
            assert_eq!(fetched(&disc, || Err(open)), (Err(fault), 1));
        }
        assert_eq!(fetched(&disc, || Ok(Stand { ended: true, ..good()? })).0, Err(MenuClipsFault::HelperFailed));
        assert_eq!(fetched(&disc, || Ok(Stand { fails: true, ..good()? })).0, Err(MenuClipsFault::DecryptFailed));
        // Said to be decrypted, and not a transport stream.
        assert_eq!(fetched(&disc, || Ok(Stand { wrong: true, ..good()? })).0, Err(MenuClipsFault::DecryptFailed));
        // No library is opened for a disc with nothing to fetch.
        assert_eq!(fetched(&java_files(), good), (Err(MenuClipsFault::NoMenu), 0));
        assert_eq!(fetched(&[("VIDEO_TS/VTS_01_1.VOB", vec![0; 2048])], good), (Err(MenuClipsFault::NotBluRay), 0));
        let mut cut = disc.clone();
        cut[1].1.truncate(12);
        assert_eq!(fetched(&cut, good), (Err(MenuClipsFault::ClipNotFound), 0));
        // Another disc than the one asked for.
        let other = fetch(open(image(&disc)), [0; 32], good);
        assert_eq!(other.err(), Some(MenuClipsFault::DiscUnreadable));
    }

    #[test]
    fn an_image_cut_short_or_lying_about_its_lengths_is_refused_without_reading_past_it() {
        let whole = image(&menu_disc(300, 1));
        let print = fingerprint(&whole);
        for keep in (0..whole.len()).step_by(2048) {
            if let Ok(disc) = DiscReader::open(Cursor::new(whole[..keep].to_vec()), 0) {
                // What it can still give is the menu's clip, whole.
                if let Ok((frame, _)) = fetch(disc, print, good) {
                    assert_eq!(decode(&frame).unwrap().iter().next().unwrap().1, menu_clip(300));
                }
            }
        }
        // Every byte of the directories, set to its largest.
        for at in 16 * 2048..23 * 2048 {
            let mut bad = whole.clone();
            bad[at] = 0xff;
            if let Ok(disc) = DiscReader::open(Cursor::new(bad), 0) {
                let _ = fetch(disc, print, good);
            }
        }
    }

    #[test]
    fn the_helper_says_one_end() {
        assert_eq!(said("MENU_CLIPS_DONE\n"), Some(End::Done));
        for &fault in MenuClipsFault::ALL {
            assert_eq!(said(fault.code()), Some(End::Fault(fault)));
        }
        assert_eq!(said("Using LibreDrive mode"), None);
        let print = std::array::from_fn(|n| n as u8 * 7);
        assert_eq!(from_hex(&hex(&print)), Some(print));
        assert_eq!(from_hex(&"é".repeat(32)), None);
        assert_eq!(from_hex(&"g".repeat(64)), None);
    }
}
