//! A DVD's title set damaged by arbitrary bytes, in its navigation and in its
//! video, walked sector by sector: it ends, it never panics, its evidence
//! holds together, and no title it vouches for has a sector it did not look
//! at.
#![no_main]
use std::io;

use libfuzzer_sys::fuzz_target;
use scryer_transcode_link::evidence::{ReaderWord, TitleVerdict};
use scryer_transcode_optical::dvd_sectors::{Go, ListedVideo, Settings, VideoFiles, walk};
use scryer_transcode_optical::menu_fixture::{DvdTitle, dvd_title_video, dvd_titles_disc, navigation_frame};
use scryer_transcode_optical::navigation;

struct Disc(Vec<(String, Vec<u8>)>);

impl VideoFiles for Disc {
    fn length(&mut self, file: u32) -> Option<u64> {
        self.0.get(file as usize).map(|(_, bytes)| bytes.len() as u64)
    }
    fn read_exact_at(&mut self, file: u32, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let (_, bytes) = self.0.get(file as usize).ok_or(io::ErrorKind::NotFound)?;
        let rest = usize::try_from(offset).ok().and_then(|at| bytes.get(at..)).ok_or(io::ErrorKind::UnexpectedEof)?;
        buf.copy_from_slice(rest.get(..buf.len()).ok_or(io::ErrorKind::UnexpectedEof)?);
        Ok(())
    }
}

fuzz_target!(|data: &[u8]| {
    let titles = [DvdTitle { cells: &[(0, 9), (10, 29)], still: false }, DvdTitle { cells: &[(10, 39)], still: true }];
    let mut disc = Disc(dvd_titles_disc(&titles, &dvd_title_video(&[10, 5, 15, 10]), &[20, 20]));
    // Each edit: a file, where in it, and what to put there.
    for edit in data.chunks(12) {
        let [file, high, low, bytes @ ..] = edit else { break };
        let count = disc.0.len();
        let (_, contents) = &mut disc.0[usize::from(*file) % count];
        let at = (usize::from(*high) << 8 | usize::from(*low)) * 7 % contents.len();
        contents.iter_mut().skip(at).zip(bytes).for_each(|(to, from)| *to = *from);
    }
    let Some(frame) = navigation_frame(&disc.0) else { return };
    let Ok(navigation) = navigation::decode(&frame) else { return };
    let listed: Vec<ListedVideo> = disc
        .0
        .iter()
        .zip(0..)
        .map(|((path, bytes), index)| ListedVideo { index, path: path.clone(), length: bytes.len() as u64, said: ReaderWord::CannotTell })
        .collect();
    let evidence = walk(&navigation, &listed, &mut disc, &Settings::default(), &mut |_| Go::On).expect("it was not stopped");
    evidence.validate().expect("the evidence holds together");
    for title in evidence.titles.iter().filter(|t| t.verdict == TitleVerdict::Vouched) {
        assert!(title.walked_sectors == title.expected_sectors && title.faults.is_empty());
    }
});
