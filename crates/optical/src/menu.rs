//! Which stream files a disc's menu is drawn from: found by reading the
//! menu itself, with the reader Scryer draws it with, over the disc's
//! navigation files and whatever stream files can be read so far. No other
//! rule decides what is a menu clip, on either way a menu is had before a
//! read is done ([`crate::menu_clips`] and the worker's early upload).
//!
//! The drawing reads the menu again, over the files that were brought. It
//! opens the files that were opened here and no other because both read it
//! with [`read_menu`], in the same language.
//!
//! Of a DVD it reads, for the disc and for each title set that has a title,
//! one language's menu: the first cell of each of its program chains, until
//! that has shown its buttons and their picture, and at most 8 MiB. A file
//! that shows no buttons there has no page, and an empty file in its place
//! gives the same menu.
use std::collections::BTreeSet;
use std::io;

use mediaprobe::{DiscFolder, DiscFolderEntry, DiscMenu, DiscMenuStatus};

use crate::navigation::Navigation;

/// The stream files of the disc, as far as they can be read. A path is the
/// one the navigation lists.
pub trait Streams {
    /// Whether the file can be read now. A menu that opens one that cannot
    /// is not known yet.
    fn ready(&mut self, path: &str) -> bool;
    /// Bytes of a ready file at `offset`; zero past its end.
    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
    /// How much of a file of `listed` bytes there is to read.
    fn readable(&self, listed: u64) -> u64 {
        listed
    }
}

/// What the menu is drawn from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuFiles {
    Found {
        /// Every file the menu opened, in path order: the drawing opens each
        /// of them too. A Blu-ray's are the clips whose graphics are its pages
        /// and buttons.
        clips: Vec<String>,
        /// The clips a page's background picture is taken from that are not
        /// among those.
        backgrounds: Vec<String>,
        /// The clips of `clips` a page's background is taken from. A DVD's
        /// page lies in one file, so of its others nothing is needed but that
        /// they show no page.
        pages: Vec<String>,
    },
    /// The menu opens these files, and they are not ready.
    Needs(Vec<String>),
    /// The disc has no menu that can be drawn: none, or a Java program.
    NoMenu,
    /// Its menu could not be followed to its graphics.
    Unreadable,
}

/// The menu of the disc in `folder`: a DVD's in `language` (two letters)
/// where the disc has it, and else in its own first one.
pub fn read_menu(folder: &mut dyn DiscFolder, language: Option<&str>) -> DiscMenu {
    match language {
        Some(language) => mediaprobe::read_disc_menu_in(folder, language),
        None => mediaprobe::read_disc_menu(folder),
    }
}

/// Read the menu of `navigation` over `streams`, in the `language` it is to
/// be drawn in ([`read_menu`]).
pub fn menu_files(navigation: &Navigation<'_>, streams: &mut dyn Streams, language: Option<&str>) -> MenuFiles {
    let mut disc = Disc { navigation, streams, opened: BTreeSet::new(), needs: BTreeSet::new() };
    let menu = read_menu(&mut disc, language);
    let Disc { opened, needs, .. } = disc;
    if !needs.is_empty() {
        return MenuFiles::Needs(needs.into_iter().collect());
    }
    match menu.status {
        DiscMenuStatus::Available => {
            // A DVD's names the sectors too: `VIDEO_TS/VTS_01_0.VOB#0-99`.
            let file = |clip: &str| clip.split('#').next().unwrap_or_default().to_ascii_uppercase();
            let named: BTreeSet<String> = menu.pages.iter().map(|page| file(&page.background.clip)).collect();
            let backgrounds = navigation
                .entries
                .iter()
                .filter(|e| stream(&e.path) && named.contains(&e.path.to_ascii_uppercase()) && !opened.contains(&e.path))
                .map(|e| e.path.clone())
                .collect();
            let pages = opened.iter().filter(|path| named.contains(&path.to_ascii_uppercase())).cloned().collect();
            MenuFiles::Found { pages, clips: opened.into_iter().collect(), backgrounds }
        }
        DiscMenuStatus::None | DiscMenuStatus::Java => MenuFiles::NoMenu,
        DiscMenuStatus::Unreadable => MenuFiles::Unreadable,
    }
}

/// No stream file is here.
struct NoStreams;

impl Streams for NoStreams {
    fn ready(&mut self, _: &str) -> bool {
        false
    }
    fn read_at(&mut self, _: &str, _: u64, _: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::NotFound.into())
    }
}

/// The disc's titles as its `navigation` alone tells them, whatever its
/// stream files hold. `None` when it is no disc mediaprobe knows.
pub(crate) fn probe_navigation(navigation: &Navigation<'_>) -> Option<mediaprobe::DiscMetadata> {
    let mut disc = Disc { navigation, streams: &mut NoStreams, opened: BTreeSet::new(), needs: BTreeSet::new() };
    mediaprobe::probe_disc_folder(&mut disc, mediaprobe::DiscSelection::default(), &mediaprobe::ProbeOptions::default()).disc
}

fn stream(path: &str) -> bool {
    scryer_transcode_command::disc_stream_file(path)
}

/// The disc as mediaprobe's folder: navigation files from the frame, stream
/// files from `streams`, noting which of those it opened.
struct Disc<'a, 'f> {
    navigation: &'a Navigation<'f>,
    streams: &'a mut dyn Streams,
    opened: BTreeSet<String>,
    needs: BTreeSet<String>,
}

impl DiscFolder for Disc<'_, '_> {
    fn list(&mut self, dir: &str) -> io::Result<Vec<DiscFolderEntry>> {
        let mut folders = BTreeSet::new();
        let mut entries = Vec::new();
        for (index, entry) in self.navigation.entries.iter().enumerate() {
            let rest = if dir.is_empty() {
                entry.path.as_str()
            } else {
                match entry.path.strip_prefix(dir).and_then(|rest| rest.strip_prefix('/')) {
                    Some(rest) => rest,
                    None => continue,
                }
            };
            match rest.split_once('/') {
                Some((folder, _)) => {
                    folders.insert(folder);
                }
                None => {
                    let len = if stream(&entry.path) { Some(self.streams.readable(entry.length)) } else { self.navigation.length(index) };
                    entries.push(DiscFolderEntry { name: rest.to_owned(), len });
                }
            }
        }
        entries.extend(folders.into_iter().map(|name| DiscFolderEntry { name: name.to_owned(), len: None }));
        Ok(entries)
    }

    fn read_at(&mut self, file: &str, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if stream(file) {
            if !self.streams.ready(file) {
                self.needs.insert(file.to_owned());
                return Err(io::ErrorKind::NotFound.into());
            }
            if !self.opened.contains(file) {
                self.opened.insert(file.to_owned());
            }
            return self.streams.read_at(file, offset, buf);
        }
        // Path order, as the frame's manifest is.
        let at = self.navigation.entries.binary_search_by(|e| e.path.as_str().cmp(file)).map_err(|_| io::ErrorKind::NotFound)?;
        let contents = self.navigation.contents(at).ok_or(io::ErrorKind::NotFound)?;
        let rest = usize::try_from(offset).ok().and_then(|at| contents.get(at..)).unwrap_or_default();
        let n = rest.len().min(buf.len());
        buf[..n].copy_from_slice(&rest[..n]);
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::menu_fixture::{DVD_MENU, EPISODE_CLIP, MENU_CLIP, dvd_menu_disc, java_files, menu_disc};
    use crate::navigation::{decode, encode};
    use scryer_transcode_command::DiscFile;
    use scryer_transcode_link::messages::PassEnd;
    use std::collections::HashMap;
    use std::io::Read;

    struct Memory(Vec<(&'static str, Vec<u8>)>);

    impl crate::DiscFolder for Memory {
        fn list(&self, _: &dyn Fn() -> bool) -> Result<Vec<DiscFile>, crate::Unread> {
            Ok(self.0.iter().map(|(path, bytes)| DiscFile { path: (*path).to_owned(), length: bytes.len() as u64 }).collect())
        }
        fn read(&self, path: &str) -> Result<Box<dyn Read>, crate::Unread> {
            let bytes = self.0.iter().find(|(p, _)| *p == path).ok_or(PassEnd::PassDiscUnreadable)?.1.clone();
            Ok(Box::new(io::Cursor::new(bytes)))
        }
    }

    struct Ready(HashMap<&'static str, Vec<u8>>);

    impl Streams for Ready {
        fn ready(&mut self, path: &str) -> bool {
            self.0.contains_key(path)
        }
        fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
            let bytes = &self.0[path];
            let rest = bytes.get(offset as usize..).unwrap_or_default();
            let n = rest.len().min(buf.len());
            buf[..n].copy_from_slice(&rest[..n]);
            Ok(n)
        }
    }

    fn found(files: Vec<(&'static str, Vec<u8>)>, ready: &[&str]) -> MenuFiles {
        let frame = encode(&Memory(files.clone()), None, &|| false).unwrap();
        let mut streams = Ready(files.into_iter().filter(|(path, _)| ready.contains(path)).collect());
        menu_files(&decode(&frame).unwrap(), &mut streams, None)
    }

    #[test]
    fn the_menu_names_its_clip_and_no_episode() {
        let disc = || menu_disc(100, 4);
        assert_eq!(found(disc(), &[]), MenuFiles::Needs(vec![MENU_CLIP.into()]));
        assert_eq!(found(disc(), &[EPISODE_CLIP]), MenuFiles::Needs(vec![MENU_CLIP.into()]));
        // The episode is not ready, and the menu does not ask for it.
        assert_eq!(found(disc(), &[MENU_CLIP]), MenuFiles::Found { clips: vec![MENU_CLIP.into()], backgrounds: vec![], pages: vec![MENU_CLIP.into()] });
    }

    #[test]
    fn a_dvds_menu_is_the_file_its_pages_are_in() {
        let (vmg, disc) = ("VIDEO_TS/VIDEO_TS.VOB", || dvd_menu_disc(100, 1));
        assert_eq!(found(disc(), &[]), MenuFiles::Needs(vec![vmg.into()]));
        let clips = vec![vmg.into(), DVD_MENU.into()];
        assert_eq!(found(disc(), &[vmg, DVD_MENU]), MenuFiles::Found { clips, backgrounds: vec![], pages: vec![DVD_MENU.into()] });
    }

    /// Whichever of its information files the drive does not open, the menu
    /// is read from the other of the two.
    #[test]
    fn a_dvds_menu_is_read_from_the_backup_of_an_information_file() {
        let (vmg, set) = ("VIDEO_TS/VIDEO_TS.IFO", "VIDEO_TS/VTS_01_0.IFO");
        let menu = |refused: Vec<&'static str>| {
            let mut files = dvd_menu_disc(100, 1);
            for (ifo, bup) in [(vmg, "VIDEO_TS/VIDEO_TS.BUP"), (set, "VIDEO_TS/VTS_01_0.BUP")] {
                let bytes = files.iter().find(|(path, _)| *path == ifo).unwrap().1.clone();
                files.push((bup, bytes));
            }
            let disc = crate::tests::Protected { files: files.clone(), refused };
            let mut streams = Ready(files.into_iter().filter(|(path, _)| stream(path)).collect());
            menu_files(&decode(&encode(&disc, None, &|| false).unwrap()).unwrap(), &mut streams, None)
        };
        let whole = menu(vec![]);
        assert!(matches!(&whole, MenuFiles::Found { pages, .. } if *pages == [DVD_MENU]));
        for refused in [vec![vmg, set], vec!["VIDEO_TS/VIDEO_TS.BUP", set]] {
            assert_eq!(menu(refused), whole);
        }
    }

    #[test]
    fn a_java_menu_and_no_menu_open_nothing() {
        assert_eq!(found(java_files(), &[]), MenuFiles::NoMenu);
        assert_eq!(found(vec![("BDMV/STREAM/00001.m2ts", vec![0; 6144])], &[]), MenuFiles::NoMenu);
    }

    #[test]
    fn a_menu_without_its_graphics_is_unreadable_or_none() {
        let mut disc = menu_disc(100, 1);
        disc[1].1.truncate(12);
        assert_eq!(found(disc, &[MENU_CLIP]), MenuFiles::Unreadable);
    }
}
