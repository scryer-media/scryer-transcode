use super::*;
use crate::menu_fixture::{DvdTitle, dvd_title_video, dvd_titles_disc, navigation_frame, wrongly_descrambled};
use crate::navigation::decode;

type Files = Vec<(String, Vec<u8>)>;

/// The video files as read, by listing index. `None`: not here.
struct AsRead(Vec<Option<Vec<u8>>>);

impl VideoFiles for AsRead {
    fn length(&mut self, file: u32) -> Option<u64> {
        self.0.get(file as usize)?.as_ref().map(|bytes| bytes.len() as u64)
    }
    fn read_exact_at(&mut self, file: u32, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let bytes = self.0.get(file as usize).and_then(Option::as_ref).ok_or(io::ErrorKind::NotFound)?;
        let from = offset as usize;
        buf.copy_from_slice(bytes.get(from..from + buf.len()).ok_or(io::ErrorKind::UnexpectedEof)?);
        Ok(())
    }
}

/// Units of 100 sectors. Two titles: the first plays sectors 0 to 799, the
/// second 400 to 999, and none the last 200. The first file ends at 600.
const UNITS: [u32; 12] = [100; 12];

struct Bench {
    disc: Files,
    read: AsRead,
    said: ReaderWord,
    settings: Settings,
}

impl Bench {
    fn new() -> Self {
        Self::of(&[&[(0, 399), (400, 799)], &[(400, 799), (800, 999)]], &[600, 600])
    }

    fn of(titles: &[&[(u32, u32)]], files: &[usize]) -> Self {
        let titles: Vec<DvdTitle<'_>> = titles.iter().map(|cells| DvdTitle { cells, still: false }).collect();
        Self::on(dvd_titles_disc(&titles, &dvd_title_video(&UNITS), files))
    }

    fn on(disc: Files) -> Self {
        let read = AsRead(disc.iter().filter(|(path, _)| path.ends_with(".VOB")).map(|(_, bytes)| Some(bytes.clone())).collect());
        Self { disc, read, said: ReaderWord::CannotTell, settings: Settings::default() }
    }

    fn listed(&self) -> Vec<ListedVideo> {
        let video = self.disc.iter().filter(|(path, _)| path.ends_with(".VOB"));
        video.zip(0..).map(|((path, bytes), index)| ListedVideo { index, path: path.clone(), length: bytes.len() as u64, said: self.said }).collect()
    }

    fn walk_until(&mut self, go: &mut dyn FnMut(Looked) -> Go) -> Result<DiscEvidence, Stopped> {
        let frame = navigation_frame(&self.disc).unwrap();
        let listed = self.listed();
        let evidence = walk(&decode(&frame).unwrap(), &listed, &mut self.read, &self.settings, go)?;
        evidence.validate().unwrap();
        Ok(evidence)
    }

    fn walk(&mut self) -> DiscEvidence {
        self.walk_until(&mut |_| Go::On).unwrap()
    }

    /// The bytes of `sectors` of `file`.
    fn at(&mut self, file: usize, sectors: Range<usize>) -> &mut [u8] {
        &mut self.read.0[file].as_mut().unwrap()[sectors.start * SECTOR..sectors.end * SECTOR]
    }
}

fn verdicts(evidence: &DiscEvidence) -> Vec<TitleVerdict> {
    evidence.titles.iter().map(|t| t.verdict).collect()
}

fn findings(evidence: &DiscEvidence) -> Vec<FileFinding> {
    evidence.files.iter().map(|f| f.finding).collect()
}

fn at(file: u32, sector: u64) -> SectorAt {
    SectorAt { file, sector }
}

#[test]
fn nothing_is_found_on_a_good_title_set() {
    let evidence = Bench::new().walk();
    assert_eq!(verdicts(&evidence), [TitleVerdict::Vouched; 2]);
    assert_eq!(findings(&evidence), [FileFinding::Vouched; 2]);
    for title in &evidence.titles {
        assert!(title.checks.len() == 6 && title.checks.iter().all(|c| c.outcome == CheckOutcome::Passed), "{title:?}");
        assert_eq!((title.bad_sectors, title.faults.len(), title.descramble.failed, title.descramble.unproven), (0, 0, 0, 0));
        assert_eq!(title.walked_sectors, title.expected_sectors);
        assert!(title.descramble.passed > title.expected_sectors / 4);
    }
    assert_eq!(evidence.titles.iter().map(|t| (t.title, t.expected_sectors)).collect::<Vec<_>>(), [(1, 800), (2, 600)]);
    assert_eq!(evidence.files.iter().map(|f| f.played_sectors).collect::<Vec<_>>(), [600, 400]);
}

#[test]
fn a_run_of_zeros_is_found_where_it_is() {
    let mut bench = Bench::new();
    bench.at(0, 250..260).fill(0);
    let evidence = bench.walk();
    // Only the first title plays it.
    assert_eq!(verdicts(&evidence), [TitleVerdict::Damaged, TitleVerdict::Vouched]);
    assert_eq!(evidence.titles[0].faults, [FaultFound { kind: SectorFault::ZeroFilled, sectors: 10, first: at(0, 250) }]);
    assert_eq!(findings(&evidence), [FileFinding::Bad, FileFinding::Vouched]);
    assert_eq!((evidence.files[0].bad_sectors, evidence.files[0].first_bad), (10, Some(250)));
}

#[test]
fn bytes_that_are_no_pack_are_found() {
    let mut bench = Bench::new();
    bench.at(1, 20..23).fill(0x5a);
    let evidence = bench.walk();
    assert_eq!(verdicts(&evidence), [TitleVerdict::Damaged; 2]);
    assert_eq!(evidence.titles[1].faults, [FaultFound { kind: SectorFault::NotAPack, sectors: 3, first: at(1, 20) }]);
}

#[test]
fn sectors_in_the_wrong_place_are_found() {
    // Two whole units, each where the other belongs.
    let mut bench = Bench::new();
    let (one, other) = (bench.at(0, 100..200).to_vec(), bench.at(0, 200..300).to_vec());
    bench.at(0, 100..200).copy_from_slice(&other);
    bench.at(0, 200..300).copy_from_slice(&one);
    let evidence = bench.walk();
    assert_eq!(verdicts(&evidence), [TitleVerdict::Damaged, TitleVerdict::Vouched]);
    assert_eq!(evidence.titles[0].faults, [FaultFound { kind: SectorFault::Misplaced, sectors: 200, first: at(0, 100) }]);

    // A run of a unit that repeats what came before it.
    let mut bench = Bench::new();
    let before = bench.at(0, 110..120).to_vec();
    bench.at(0, 120..130).copy_from_slice(&before);
    let evidence = bench.walk();
    assert_eq!(evidence.titles[0].faults, [FaultFound { kind: SectorFault::Misplaced, sectors: 10, first: at(0, 120) }]);

    // One sector dropped, and all after it one early.
    let mut bench = Bench::new();
    let after = bench.at(0, 51..600).to_vec();
    bench.at(0, 50..599).copy_from_slice(&after);
    let evidence = bench.walk();
    assert_eq!(verdicts(&evidence), [TitleVerdict::Damaged; 2]);
    let first = evidence.titles[0].faults.iter().find(|f| f.kind == SectorFault::Misplaced).unwrap().first;
    assert_eq!(first, at(0, 99));
}

#[test]
fn a_unit_that_does_not_end_where_it_says_breaks_the_chain() {
    let mut bench = Bench::new();
    bench.at(0, 100..101)[0x40f..0x413].copy_from_slice(&50_u32.to_be_bytes());
    let evidence = bench.walk();
    assert_eq!(evidence.titles[0].faults, [FaultFound { kind: SectorFault::ChainBroken, sectors: 49, first: at(0, 151) }]);
    // One that ends past its cell.
    let mut bench = Bench::new();
    bench.at(0, 300..301)[0x40f..0x413].copy_from_slice(&150_u32.to_be_bytes());
    let evidence = bench.walk();
    assert_eq!(evidence.titles[0].faults, [FaultFound { kind: SectorFault::ChainBroken, sectors: 1, first: at(0, 300) }]);
}

#[test]
fn sectors_that_are_still_scrambled_are_found() {
    let mut bench = Bench::new();
    let run = wrongly_descrambled(bench.at(0, 100..200), true);
    bench.at(0, 100..200).copy_from_slice(&run);
    let evidence = bench.walk();
    assert_eq!(verdicts(&evidence), [TitleVerdict::NotDescrambled, TitleVerdict::Vouched]);
    // The navigation pack of a scrambled unit is clear.
    assert_eq!(evidence.titles[0].faults, [FaultFound { kind: SectorFault::StillScrambled, sectors: 99, first: at(0, 101) }]);
}

#[test]
fn a_run_descrambled_with_the_wrong_key_is_found() {
    let mut bench = Bench::new();
    let run = wrongly_descrambled(bench.at(0, 100..300), false);
    bench.at(0, 100..300).copy_from_slice(&run);
    let evidence = bench.walk();
    assert_eq!(verdicts(&evidence), [TitleVerdict::NotDescrambled, TitleVerdict::Vouched]);
    let [fault] = evidence.titles[0].faults[..] else { panic!("{evidence:?}") };
    assert!(fault.kind == SectorFault::DescrambleFailed && fault.first.sector < 110 && fault.sectors > 100, "{fault:?}");
    assert_eq!(evidence.files[1].finding, FileFinding::Vouched);
}

/// The sound around it is good, and nothing else says so than that it has no row.
#[test]
fn video_without_a_row_is_found() {
    let mut bench = Bench::new();
    for sector in 100..200 {
        let pack = bench.at(0, sector..sector + 1);
        if pack[17] == 0xe0 {
            pack[128..].fill(0x5b);
        }
    }
    assert_eq!(verdicts(&bench.walk()), [TitleVerdict::NotDescrambled, TitleVerdict::Vouched]);
}

#[test]
fn what_no_title_plays_fails_none() {
    let mut bench = Bench::new();
    bench.at(1, 400..600).fill(0);
    let evidence = bench.walk();
    assert_eq!(verdicts(&evidence), [TitleVerdict::Vouched; 2]);
    assert_eq!(findings(&evidence), [FileFinding::Vouched; 2]);
    // A whole file of it.
    let mut bench = Bench::of(&[&[(0, 599)]], &[600, 600]);
    bench.at(1, 0..600).fill(0);
    let evidence = bench.walk();
    assert_eq!((verdicts(&evidence), findings(&evidence)), (vec![TitleVerdict::Vouched], vec![FileFinding::Vouched, FileFinding::NotPlayed]));
}

#[test]
fn a_file_that_ends_early_or_is_not_here_is_told_apart() {
    let mut bench = Bench::new();
    bench.read.0[1].as_mut().unwrap().truncate(300 * SECTOR);
    let evidence = bench.walk();
    assert_eq!(verdicts(&evidence), [TitleVerdict::Vouched, TitleVerdict::Incomplete]);
    assert_eq!(evidence.titles[1].faults, [FaultFound { kind: SectorFault::Missing, sectors: 100, first: at(1, 300) }]);
    assert_eq!((evidence.titles[1].expected_sectors, evidence.titles[1].walked_sectors), (600, 500));

    let mut bench = Bench::of(&[&[(0, 399)], &[(600, 999)]], &[600, 600]);
    bench.read.0[1] = None;
    let evidence = bench.walk();
    assert_eq!(verdicts(&evidence), [TitleVerdict::Vouched, TitleVerdict::Inconclusive]);
    assert_eq!(evidence.titles[1].why, Some(Undecided::FileGone));
    assert_eq!(findings(&evidence), [FileFinding::Vouched, FileFinding::Undecided]);
}

/// A title that waits on a still names its cells all the same.
#[test]
fn a_title_with_a_still_cell_is_judged() {
    let titles = [DvdTitle { cells: &[(0, 399), (400, 1199)], still: true }];
    let mut bench = Bench::on(dvd_titles_disc(&titles, &dvd_title_video(&UNITS), &[1200]));
    assert_eq!(verdicts(&bench.walk()), [TitleVerdict::Vouched]);
    bench.at(0, 1000..1001).fill(0);
    assert_eq!(verdicts(&bench.walk()), [TitleVerdict::Damaged]);
}

#[test]
fn the_settings_and_the_readers_word_decide_what_a_clean_walk_is() {
    let why = |change: &dyn Fn(&mut Bench)| {
        let mut bench = Bench::new();
        change(&mut bench);
        let evidence = bench.walk();
        (evidence.titles[0].verdict, evidence.titles[0].why)
    };
    assert_eq!(why(&|b| b.settings.clean = CleanWalk::NeedsDecode), (TitleVerdict::Inconclusive, Some(Undecided::NeedsDecode)));
    assert_eq!(why(&|b| b.said = ReaderWord::Whole), (TitleVerdict::Vouched, None));
    let missed = ReaderWord::Missed { bytes: 2048 };
    assert_eq!(why(&|b| b.said = missed), (TitleVerdict::Inconclusive, Some(Undecided::ReaderMissedBytes)));
    assert_eq!(why(&|b| (b.said, b.settings.reader_count) = (missed, ReaderCount::WalkDecides)), (TitleVerdict::Vouched, None));
    // One sound frame that is not where its packet says.
    let stray = |b: &mut Bench| b.at(0, 104..105)[539] ^= 0xff;
    assert_eq!(why(&stray), (TitleVerdict::NotDescrambled, None));
    let ignored = |b: &mut Bench| {
        stray(b);
        b.settings.stray = StrayFailures::Ignored;
    };
    assert_eq!(why(&ignored), (TitleVerdict::Vouched, None));
}

#[test]
fn a_walk_ends_when_told_and_vouches_for_nothing_it_did_not_reach() {
    assert_eq!(Bench::new().walk_until(&mut |_| Go::Stop), Err(Stopped));
    let evidence = Bench::new().walk_until(&mut |_| Go::OutOfTime).unwrap();
    assert_eq!(evidence.titles.iter().map(|t| (t.verdict, t.why)).collect::<Vec<_>>(), [(TitleVerdict::Inconclusive, Some(Undecided::OutOfTime)); 2]);
    let mut read = 0;
    Bench::new()
        .walk_until(&mut |looked| {
            // It says from the first how much there is.
            assert_eq!(looked.of, 1000 * SECTOR as u64);
            read += looked.read;
            Go::On
        })
        .unwrap();
    // Each sector once, though two titles play some of them.
    assert_eq!(read, 1000 * SECTOR as u64);
}

#[test]
fn a_disc_whose_navigation_says_nothing_is_not_judged() {
    let mut bench = Bench::new();
    bench.disc[0].1.fill(0);
    bench.disc[1].1.fill(0);
    let evidence = bench.walk();
    assert_eq!((evidence.why, evidence.titles.len(), evidence.files.len()), (Some(Undecided::NavigationUnread), 0, 0));
}

/// How many sectors of wrongly descrambled video pass, and how long a walk
/// takes. Run with output shown to read the numbers.
#[test]
fn hardly_a_sector_descrambled_with_the_wrong_key_passes() {
    let units = [200_u32; 160];
    let good = dvd_title_video(&units);
    let wrong = wrongly_descrambled(&good, false);
    let count = |bytes: &[u8]| {
        let mut counts = [0_u32; 3];
        for pack in bytes.as_chunks::<SECTOR>().0.iter().filter(|pack| numbers(pack).is_none()) {
            counts[match shown(pack).unwrap() {
                Shown::Passed { .. } => 0,
                Shown::Failed => 1,
                Shown::Nothing { .. } => 2,
            }] += 1;
        }
        counts
    };
    let ([right, no, _], [passed, failed, nothing]) = (count(&good), count(&wrong));
    println!("wrong key: {passed} of {} sectors pass, {failed} fail, {nothing} show nothing", passed + failed + nothing);
    assert_eq!(no, 0);
    assert!(right > 10_000 && failed > 3_000 && passed < 32);

    let cells: Vec<(u32, u32)> = vec![(0, 31_999)];
    let mut bench = Bench::on(dvd_titles_disc(&[DvdTitle { cells: &cells, still: false }], &good, &[32_000]));
    let start = std::time::Instant::now();
    assert_eq!(verdicts(&bench.walk()), [TitleVerdict::Vouched]);
    let per_gib = start.elapsed().as_secs_f64() * (1 << 30) as f64 / good.len() as f64;
    println!("walk: {per_gib:.2} s for each GiB, unoptimised: {}", cfg!(debug_assertions));
    bench.read.0[0] = Some(wrong);
    let evidence = bench.walk();
    println!("wrong key throughout: {:?} of {}", evidence.titles[0].faults, evidence.titles[0].expected_sectors);
    assert_eq!(verdicts(&evidence), [TitleVerdict::NotDescrambled]);
    assert!(evidence.titles[0].bad_sectors > 25_000);
}

#[test]
fn a_sets_title_video_is_told_from_its_menus() {
    for title in ["VIDEO_TS/VTS_01_1.VOB", "video_ts/vts_99_9.vob"] {
        assert!(is_title_video(title), "{title}");
    }
    for other in ["VIDEO_TS/VTS_01_0.VOB", "VIDEO_TS/VIDEO_TS.VOB", "VIDEO_TS/VTS_01_1.IFO", "VIDEO_TS/VTS_01_10.VOB", "BDMV/STREAM/00001.M2TS", ""] {
        assert!(!is_title_video(other), "{other}");
    }
}
