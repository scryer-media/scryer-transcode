//! What a DVD's video files hold once a reader has written them: every sector
//! the disc's titles play, looked at one by one ([`walk`]), whoever read it.
//!
//! The navigation names the sectors of each title's cells. No other sector
//! counts: a protected disc is full of bad ones that nothing plays.
//!
//! What each check shows, and what it cannot:
//!
//! - Extent: the files reach as far as the cells do. Nothing of what is in
//!   them.
//! - Packs: a sector starts with a program stream pack and is not all zeros.
//!   Only its first 128 bytes are held to the format here, which a scrambled
//!   sector has in the clear too.
//! - Position: a navigation pack carries its own sector number, so a run that
//!   was read from elsewhere, dropped or doubled shows at the next one. A
//!   sector between two of them carries a clock that never runs back, and
//!   nothing else: one swapped for another of about the same clock is not
//!   seen here.
//! - Chain: each navigation pack says where its unit ends; the next must
//!   start there, and the last must end with the cell.
//! - Scrambling control: a sector that says it is scrambled is. One that says
//!   it is not was only handled by something that cleared the mark.
//! - Descrambled ([`shown`]): the only check of the bytes that were scrambled.
//!   A sector passes when what the clear part promises past byte 128 is
//!   there: a packet that starts where the one before it ends, a sound frame
//!   where the packet says one starts, a legal video start code. With the
//!   wrong key those bytes are as good as random, so none of the three is
//!   there but by chance: 1 in 2^24 for a packet's start code, and less with
//!   its number and length, 1 in 2^16 for the shortest sound sync, and about
//!   1 in 8000 for any start code within a sector. A sector that promises
//!   nothing there shows nothing either way, so sectors are judged by the
//!   run ([`RUN`]): a run speaks for its untested sectors only when enough of
//!   it passes. Video without one start code for longer than video can be
//!   ([`GAP`]) fails too.
//!
//! What no check here can show: a wrong byte that still parses, as a flipped
//! bit within a slice or a sound frame, and so no reader's own silent error of
//! that kind; a single wrongly descrambled sector that promises nothing;
//! angles other than a title's first; sectors only a menu plays. Reading the
//! streams to their end needs a decoder.
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::ops::Range;

use scryer_transcode_link::evidence::{
    CheckKind, CheckOutcome, CheckRan, DescrambleTests, DiscEvidence, FaultFound, FileEvidence, FileFinding, MAX_EVIDENCE_FILES, MAX_EVIDENCE_TITLES,
    ReaderWord, SectorAt, SectorFault, TitleEvidence, TitleVerdict, Undecided,
};

use crate::navigation::Navigation;

/// A DVD's sector: one pack.
pub const SECTOR: usize = 2048;
/// The bytes of a sector that are never scrambled.
const CLEAR: usize = 128;
/// Sectors read at once: 1 MiB, which with the pieces of one title set is all
/// the memory a walk takes.
const CHUNK: usize = 512;
/// The media sectors after which a run ends, at the next navigation pack. A
/// unit is half a second to a second, 200 sectors and more of common video.
const RUN: u64 = 64;
/// The sectors of a run that must pass for it to speak for its others. With
/// the wrong key one passes about 1 time in 8000 at most, so four of a run of
/// some hundreds do about 1 time in ten million.
const PLAUSIBLE: u64 = 4;
/// Scrambled bytes of video that must hold a start code. Each row of a picture
/// starts with one, and the largest coded row of a DVD is 25,920 bytes; the
/// only stream on a DVD that may do with one a picture has pictures of at most
/// 40,960.
const GAP: usize = 128 << 10;
/// The most distinct cells looked at in one title set. A program chain has at
/// most 255, and a set of 99 titles of their own some 25,000 in theory; real
/// ones have hundreds.
const MAX_SET_CELLS: usize = 1 << 14;
/// The most title video files of a set, `VTS_nn_1.VOB` to `VTS_nn_9.VOB`.
const SET_FILES: u32 = 9;

/// How the findings become a verdict. The checks themselves know none of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub clean: CleanWalk,
    pub stray: StrayFailures,
    pub reader_count: ReaderCount,
    /// How many sectors of a thousand may lie in runs that speak for nothing.
    pub unproven_per_mille: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self { clean: CleanWalk::default(), stray: StrayFailures::default(), reader_count: ReaderCount::default(), unproven_per_mille: 5 }
    }
}

/// What a title is that no check finds fault with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CleanWalk {
    /// Vouched.
    #[default]
    Enough,
    /// Not vouched until it was decoded too.
    NeedsDecode,
}

/// What a sector is that fails a descramble test in a run that mostly passes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StrayFailures {
    /// Bad.
    #[default]
    Bad,
    /// Not bad: only a run that fails as much as it passes is.
    Ignored,
}

/// What bytes are that the reader says it missed and no check found.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReaderCount {
    /// Missed: the title is not vouched for.
    #[default]
    Stands,
    /// Good.
    WalkDecides,
}

/// Whether listed file `path` is one a DVD's titles play: a set's title video,
/// not its menu's.
pub fn is_title_video(path: &str) -> bool {
    let upper = path.to_ascii_uppercase();
    let set = upper.strip_prefix("VIDEO_TS/VTS_").and_then(|rest| rest.strip_suffix(".VOB"));
    matches!(set.map(str::as_bytes), Some([a, b, b'_', b'1'..=b'9']) if a.is_ascii_digit() && b.is_ascii_digit())
}

/// A video file of the pass's listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedVideo {
    pub index: u32,
    pub path: String,
    pub length: u64,
    pub said: ReaderWord,
}

/// The files as the reader left them, by listing index.
pub trait VideoFiles {
    /// `None` when the file is not here.
    fn length(&mut self, file: u32) -> Option<u64>;
    fn read_exact_at(&mut self, file: u32, offset: u64, buf: &mut [u8]) -> io::Result<()>;
}

/// Whether to go on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Go {
    On,
    /// End here with the evidence so far, which vouches for nothing it did
    /// not reach.
    OutOfTime,
    /// End without any.
    Stop,
}

/// How a walk goes on, each time it asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Looked {
    /// Bytes read since it asked last.
    pub read: u64,
    /// Bytes of the listed files that the titles play, each once: all there
    /// are to look at. What is not there is never read, so a walk may end
    /// short of them.
    pub of: u64,
}

/// The walk was told to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stopped;

/// Look at every sector of `files` that a title of the disc plays, as its
/// `navigation` says. `go` is asked after each piece.
pub fn walk(
    navigation: &Navigation<'_>,
    listed: &[ListedVideo],
    files: &mut dyn VideoFiles,
    settings: &Settings,
    go: &mut dyn FnMut(Looked) -> Go,
) -> Result<DiscEvidence, Stopped> {
    let Some(titles) = titles(navigation).filter(|titles| !titles.is_empty()) else {
        return Ok(DiscEvidence::nothing(Undecided::NavigationUnread));
    };
    let listed = &listed[..listed.len().min(MAX_EVIDENCE_FILES)];
    let mut in_file: BTreeMap<u32, InFile> = BTreeMap::new();
    let mut evidence: Vec<TitleEvidence> = Vec::new();
    // A title whose cells are not known may play anything.
    let mut unknown = false;
    let sets: BTreeSet<u8> = titles.iter().filter_map(|t| t.set).collect();
    let mut to_walk = Vec::new();
    for set in sets {
        let of_set: Vec<&Title> = titles.iter().filter(|t| t.set == Some(set)).collect();
        let walker = Walker::new(video_files(set, listed, files), settings);
        let cells: BTreeSet<Cell> = of_set.iter().flat_map(|t| t.cells.iter().copied()).collect();
        if cells.len() > MAX_SET_CELLS {
            unknown = true;
            evidence.extend(of_set.iter().map(|t| t.undecided(Undecided::TooManyCells)));
            continue;
        }
        to_walk.push((of_set, walker, pieces(&cells)));
    }
    let sectors = to_walk.iter().map(|(_, walker, pieces)| walker.listed(pieces)).fold(0, u64::saturating_add);
    let of = sectors.saturating_mul(SECTOR as u64);
    let mut go = |read| go(Looked { read, of });
    let mut on = true;
    let mut buffer = vec![0; CHUNK * SECTOR];
    for (of_set, mut walker, mut pieces) in to_walk {
        for piece in &mut pieces {
            if on {
                on = walker.walk(piece, files, &mut buffer, &mut go)?;
            }
        }
        for title in of_set {
            evidence.push(walker.evidence(title, &pieces, &mut in_file));
        }
        walker.played(&pieces, &mut in_file);
    }
    for title in titles.iter().filter(|t| t.set.is_none()) {
        unknown = true;
        evidence.push(title.undecided(Undecided::CellsUnknown));
    }
    evidence.sort_by_key(|t| t.title);
    let files = listed.iter().map(|file| in_file.remove(&file.index).unwrap_or_default().evidence(file, files.length(file.index), unknown)).collect();
    Ok(DiscEvidence { why: None, titles: evidence, files, reread: None })
}

/// First and last sector of a cell, counted over its set's title video files
/// as one.
type Cell = (u32, u32);

/// A title of the disc's title table.
#[derive(Debug, PartialEq, Eq)]
struct Title {
    number: u32,
    aliases: Vec<u32>,
    /// `None` when the navigation does not tell its cells.
    set: Option<u8>,
    cells: Vec<Cell>,
}

impl Title {
    fn undecided(&self, why: Undecided) -> TitleEvidence {
        TitleEvidence {
            title: self.number,
            aliases: self.aliases.clone(),
            verdict: TitleVerdict::Inconclusive,
            why: Some(why),
            checks: Vec::new(),
            expected_sectors: 0,
            walked_sectors: 0,
            bad_sectors: 0,
            faults: Vec::new(),
            descramble: DescrambleTests::default(),
        }
    }
}

/// The titles of the disc, at most 99, as mediaprobe reads its navigation.
fn titles(navigation: &Navigation<'_>) -> Option<Vec<Title>> {
    let disc = crate::menu::probe_navigation(navigation)?;
    let number = |id: &String| id.parse::<u32>().ok();
    let title = |title: mediaprobe::DiscTitle| {
        let cell = |segment: &mediaprobe::DiscSegment| Some((title_set(&segment.path)?, segment.dvd_cell.map(|cell| (cell.first_sector, cell.last_sector))?));
        // All of its cells, or none.
        let cells: Vec<(u8, Cell)> = title.segments.iter().map(cell).collect::<Option<_>>().unwrap_or_default();
        let set = cells.first().map(|(set, _)| *set).filter(|set| cells.iter().all(|(s, (first, last))| s == set && first <= last));
        let cells = if set.is_some() { cells.into_iter().map(|(_, cell)| cell).collect() } else { Vec::new() };
        Some(Title { number: number(&title.id)?, aliases: title.aliases.iter().filter_map(number).collect(), set, cells })
    };
    if disc.titles.len() > MAX_EVIDENCE_TITLES {
        return None;
    }
    disc.titles.into_iter().map(title).collect()
}

/// The title set of a cell's clip, `VIDEO_TS/VTS_nn_TITLE.VOB#first-last`.
pub(crate) fn title_set(clip: &str) -> Option<u8> {
    clip.strip_prefix("VIDEO_TS/VTS_")?.get(..2)?.parse().ok()
}

/// One title video file of a set.
struct Video {
    file: u32,
    /// Its first sector within the set.
    first: u64,
    /// Sectors by the disc's listing.
    sectors: u64,
    /// Whole sectors here; `None` when the file is not here.
    found: Option<u64>,
    said: ReaderWord,
}

impl Video {
    fn sectors(&self) -> Range<u64> {
        self.first..self.first + self.sectors
    }
}

/// The set's title video files in order, up to the first that is not listed.
fn video_files(set: u8, listed: &[ListedVideo], files: &mut dyn VideoFiles) -> Vec<Video> {
    let mut videos: Vec<Video> = Vec::new();
    for n in 1..=SET_FILES {
        let path = format!("VIDEO_TS/VTS_{set:02}_{n}.VOB");
        let Some(file) = listed.iter().find(|file| file.path.eq_ignore_ascii_case(&path)) else { break };
        videos.push(Video {
            file: file.index,
            first: videos.last().map_or(0, |v| v.sectors().end),
            sectors: file.length.div_ceil(SECTOR as u64),
            found: files.length(file.index).map(|length| length / SECTOR as u64),
            said: file.said,
        });
    }
    videos
}

/// Sectors that the same cells play, and what was found in them.
#[derive(Debug, Default)]
struct Piece {
    first: u64,
    last: u64,
    /// Sectors that were there to look at.
    walked: u64,
    /// All of it was looked at, or found missing.
    done: bool,
    /// A file of it is not listed.
    unlisted: bool,
    /// A file of it is not here, or could not be read here.
    gone: bool,
    /// Sectors by fault, and the first with it.
    faults: BTreeMap<SectorFault, (u64, u64)>,
    tests: DescrambleTests,
}

impl Piece {
    fn sectors(&self) -> u64 {
        self.last - self.first + 1
    }
}

/// `cells` cut where any of them starts or ends, in order: at most twice as
/// many pieces, and no sector in two.
fn pieces(cells: &BTreeSet<Cell>) -> Vec<Piece> {
    let mut starts: Vec<u64> = cells.iter().map(|(first, _)| u64::from(*first)).collect();
    let mut ends: Vec<u64> = cells.iter().map(|(_, last)| u64::from(*last) + 1).collect();
    starts.sort_unstable();
    ends.sort_unstable();
    let cuts: BTreeSet<u64> = starts.iter().chain(&ends).copied().collect();
    let up_to = |sorted: &[u64], at: u64| sorted.partition_point(|cut| *cut <= at);
    let played = |(from, to): (&u64, &u64)| (up_to(&starts, *from) > up_to(&ends, *from)).then(|| Piece { first: *from, last: to - 1, ..Piece::default() });
    cuts.iter().zip(cuts.iter().skip(1)).filter_map(played).collect()
}

/// Where the walk is in the chain of units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unit {
    /// A navigation pack must come now.
    Due,
    /// Within a unit that ends with this sector.
    Open { end: u64 },
    /// Within one whose navigation pack belongs elsewhere.
    Misplaced,
    /// None accounts for what comes until the next navigation pack.
    Lost,
}

/// Sectors judged together.
#[derive(Debug, Default)]
struct Run {
    media: u64,
    passed: u64,
    failed: u64,
    first_failed: u64,
}

/// Video since its last start code.
#[derive(Debug, Default)]
struct Gap {
    bytes: usize,
    sectors: u64,
    first: u64,
}

struct Walker<'a> {
    videos: Vec<Video>,
    settings: &'a Settings,
    unit: Unit,
    /// The clock of the unit's last sector and how that sector starts.
    before: Option<(u64, [u8; 2 * CLEAR])>,
    run: Run,
    /// A run of this piece spoke for its sectors, and none failed.
    proven: bool,
    gap: Gap,
    /// Bad sectors and the first of them, by file.
    bad: BTreeMap<u32, (u64, u64)>,
}

impl<'a> Walker<'a> {
    fn new(videos: Vec<Video>, settings: &'a Settings) -> Self {
        Self { videos, settings, unit: Unit::Due, before: None, run: Run::default(), proven: false, gap: Gap::default(), bad: BTreeMap::new() }
    }

    /// Sectors of the set's listed files in `pieces`.
    fn listed(&self, pieces: &[Piece]) -> u64 {
        self.videos.iter().flat_map(|video| pieces.iter().map(|piece| overlap(&video.sectors(), piece))).fold(0, u64::saturating_add)
    }

    /// Look at `piece`. `false` when it is out of time.
    fn walk(&mut self, piece: &mut Piece, files: &mut dyn VideoFiles, buffer: &mut [u8], go: &mut dyn FnMut(u64) -> Go) -> Result<bool, Stopped> {
        (self.unit, self.before, self.run, self.proven, self.gap) = (Unit::Due, None, Run::default(), false, Gap::default());
        let mut at = piece.first;
        while at <= piece.last {
            let Some(video) = self.videos.iter().find(|v| v.sectors().contains(&at)) else {
                piece.unlisted = true;
                break;
            };
            let (file, within, left) = (video.file, at - video.first, (video.sectors().end - at).min(piece.last - at + 1));
            if within == 0 {
                // What is found is laid to one file.
                self.gap = Gap::default();
            }
            let Some(found) = video.found else {
                piece.gone = true;
                (at, self.unit) = (at + left, Unit::Lost);
                continue;
            };
            let here = found.saturating_sub(within).min(left).min(CHUNK as u64);
            if here == 0 {
                self.bad(piece, SectorFault::Missing, at, left);
                (at, self.unit) = (at + left, Unit::Lost);
                continue;
            }
            // At most the buffer's length, by `CHUNK`.
            let bytes = usize::try_from(here).unwrap_or(CHUNK).saturating_mul(SECTOR).min(buffer.len());
            let read = &mut buffer[..bytes];
            if files.read_exact_at(file, within * SECTOR as u64, read).is_err() {
                piece.gone = true;
                (at, self.unit) = (at + here, Unit::Lost);
                continue;
            }
            for (sector, pack) in (at..).zip(read.as_chunks::<SECTOR>().0) {
                self.judge(piece, sector, pack);
            }
            piece.walked += here;
            at += here;
            match go(bytes as u64) {
                Go::On => {}
                Go::Stop => return Err(Stopped),
                Go::OutOfTime if at > piece.last => {
                    self.end_piece(piece);
                    return Ok(false);
                }
                Go::OutOfTime => {
                    self.end_run(piece, true);
                    return Ok(false);
                }
            }
        }
        self.end_piece(piece);
        Ok(true)
    }

    fn end_piece(&mut self, piece: &mut Piece) {
        self.end_run(piece, true);
        piece.done = !piece.unlisted && !piece.gone;
    }

    /// `count` sectors from `at` have `fault`.
    fn bad(&mut self, piece: &mut Piece, fault: SectorFault, at: u64, count: u64) {
        let found = piece.faults.entry(fault).or_insert((0, at));
        *found = (found.0 + count, found.1.min(at));
        if let Some(video) = self.videos.iter().find(|v| v.sectors().contains(&at)) {
            let bad = self.bad.entry(video.file).or_insert((0, at - video.first));
            *bad = (bad.0 + count, bad.1.min(at - video.first));
        }
    }

    fn judge(&mut self, piece: &mut Piece, at: u64, pack: &[u8; SECTOR]) {
        if matches!(self.unit, Unit::Open { end } if at > end) {
            self.unit = Unit::Due;
        }
        let broken = if pack[..4] == [0; 4] && pack.iter().all(|b| *b == 0) {
            Some(SectorFault::ZeroFilled)
        } else if pack[..4] != [0, 0, 1, 0xba] || pack[4] >> 6 != 1 {
            Some(SectorFault::NotAPack)
        } else {
            None
        };
        if broken.is_none()
            && let Some(numbers) = numbers(pack)
        {
            return self.navigation(piece, at, pack, numbers);
        }
        let shown = shown(pack);
        let fault = match (broken, self.unit) {
            (Some(broken), _) => broken,
            _ if is_scrambled(pack) => SectorFault::StillScrambled,
            (None, Unit::Due | Unit::Lost) => SectorFault::ChainBroken,
            (None, Unit::Misplaced) => SectorFault::Misplaced,
            (None, Unit::Open { .. }) => match shown {
                None => SectorFault::NotAPack,
                Some(_) if self.runs_back(pack) => SectorFault::Misplaced,
                Some(shown) => return self.shown(piece, at, shown),
            },
        };
        if self.unit == Unit::Due {
            self.unit = Unit::Lost;
        }
        self.bad(piece, fault, at, 1);
    }

    /// The navigation pack at `at` with these `numbers`.
    fn navigation(&mut self, piece: &mut Piece, at: u64, pack: &[u8; SECTOR], numbers: Numbers) {
        self.end_run(piece, false);
        if u64::from(numbers.presentation) != at || u64::from(numbers.search) != at {
            self.unit = Unit::Misplaced;
            return self.bad(piece, SectorFault::Misplaced, at, 1);
        }
        let early = matches!(self.unit, Unit::Open { .. });
        let end = at + u64::from(numbers.unit_end);
        self.unit = Unit::Open { end: end.min(piece.last) };
        self.before = None;
        self.runs_back(pack);
        if early || end > piece.last {
            self.bad(piece, SectorFault::ChainBroken, at, 1);
        }
    }

    /// Whether the clock of `pack` runs back within its unit, or `pack` is the
    /// one before it again.
    fn runs_back(&mut self, pack: &[u8; SECTOR]) -> bool {
        let mut start = [0; 2 * CLEAR];
        start.copy_from_slice(&pack[..2 * CLEAR]);
        let clock = clock(pack);
        let back = self.before.is_some_and(|(before, last)| clock < before || clock == before && start == last);
        if !back {
            self.before = Some((clock, start));
        }
        back
    }

    /// Count what the sector at `at` has `shown`.
    fn shown(&mut self, piece: &mut Piece, at: u64, shown: Shown) {
        self.run.media += 1;
        match shown {
            Shown::Passed { codes } => {
                self.run.passed += 1;
                piece.tests.passed += 1;
                // Good sound says nothing of the video around it.
                if codes {
                    self.gap = Gap::default();
                }
            }
            Shown::Failed => {
                if self.run.failed == 0 {
                    self.run.first_failed = at;
                }
                self.run.failed += 1;
                piece.tests.failed += 1;
                match self.settings.stray {
                    StrayFailures::Bad => self.bad(piece, SectorFault::DescrambleFailed, at, 1),
                    // When its run ends.
                    StrayFailures::Ignored => {}
                }
            }
            Shown::Nothing { video } => {
                piece.tests.untested += 1;
                if video == 0 {
                    return;
                }
                if self.gap.sectors == 0 {
                    self.gap.first = at;
                }
                self.gap.bytes += video;
                self.gap.sectors += 1;
                if self.gap.bytes > GAP {
                    let gap = std::mem::take(&mut self.gap);
                    piece.tests.untested -= gap.sectors;
                    piece.tests.failed += gap.sectors;
                    self.bad(piece, SectorFault::DescrambleFailed, gap.first, gap.sectors);
                }
            }
        }
    }

    /// End the run when it is long enough, or when it is the piece's `last`.
    fn end_run(&mut self, piece: &mut Piece, last: bool) {
        if self.run.media < RUN && !last {
            return;
        }
        let run = std::mem::take(&mut self.run);
        let wrong = run.failed > 0 && run.failed >= run.passed;
        match self.settings.stray {
            StrayFailures::Ignored if wrong => self.bad(piece, SectorFault::DescrambleFailed, run.first_failed, run.failed),
            StrayFailures::Ignored | StrayFailures::Bad => {}
        }
        // What is left over at the end goes with the run before it.
        let proven = !wrong && run.passed >= PLAUSIBLE || run.failed == 0 && run.media < RUN && self.proven;
        if !proven {
            piece.tests.unproven += run.media;
        }
        self.proven = proven && run.failed == 0;
    }

    /// The evidence of `title`, whose cells are among `pieces`; the files that
    /// a title with no verdict plays are noted `in_file`.
    fn evidence(&self, title: &Title, pieces: &[Piece], in_file: &mut BTreeMap<u32, InFile>) -> TitleEvidence {
        let mut e = title.undecided(Undecided::CellsUnknown);
        let mut found: BTreeMap<SectorFault, (u64, u64)> = BTreeMap::new();
        let (mut unlisted, mut gone, mut done) = (false, false, true);
        let mut plays: BTreeSet<u32> = BTreeSet::new();
        // Those with a run that speaks for nothing.
        let mut untold: BTreeSet<u32> = BTreeSet::new();
        for piece in played_by(&title.cells, pieces) {
            e.expected_sectors += piece.sectors();
            e.walked_sectors += piece.walked;
            (unlisted, gone, done) = (unlisted || piece.unlisted, gone || piece.gone, done && piece.done);
            e.descramble.passed += piece.tests.passed;
            e.descramble.failed += piece.tests.failed;
            e.descramble.untested += piece.tests.untested;
            e.descramble.unproven += piece.tests.unproven;
            for (fault, (count, first)) in &piece.faults {
                let all = found.entry(*fault).or_insert((0, *first));
                *all = (all.0 + count, all.1.min(*first));
            }
            let files = self.videos.iter().filter(|v| overlap(&v.sectors(), piece) > 0).map(|v| v.file);
            if piece.tests.unproven > 0 {
                untold.extend(files.clone());
            }
            plays.extend(files);
        }
        e.bad_sectors = found.values().map(|(count, _)| count).sum();
        let at = |sector: u64| self.videos.iter().find(|v| v.sectors().contains(&sector)).map(|v| SectorAt { file: v.file, sector: sector - v.first });
        e.faults = found.iter().filter_map(|(kind, (sectors, first))| Some(FaultFound { kind: *kind, sectors: *sectors, first: at(*first)? })).collect();
        let unproven = e.descramble.unproven.saturating_mul(1000) > e.expected_sectors.saturating_mul(self.settings.unproven_per_mille);
        let missed = |v: &Video| match v.said {
            ReaderWord::Missed { bytes } => self.bad.get(&v.file).map_or(0, |(count, _)| count * SECTOR as u64) < bytes,
            ReaderWord::Whole | ReaderWord::CannotTell | ReaderWord::Unknown => false,
        };
        let reader_missed = match self.settings.reader_count {
            ReaderCount::Stands => self.videos.iter().filter(|v| plays.contains(&v.file)).any(missed),
            ReaderCount::WalkDecides => false,
        };
        let undecided = if unlisted {
            Some(Undecided::FileNotListed)
        } else if gone {
            Some(Undecided::FileGone)
        } else if !done {
            Some(Undecided::OutOfTime)
        } else if unproven {
            Some(Undecided::TooLittleTested)
        } else if reader_missed {
            Some(Undecided::ReaderMissedBytes)
        } else {
            match self.settings.clean {
                CleanWalk::Enough => None,
                CleanWalk::NeedsDecode => Some(Undecided::NeedsDecode),
            }
        };
        let not_judged = match undecided {
            None => None,
            Some(Undecided::TooLittleTested) => Some(&untold),
            Some(_) => Some(&plays),
        };
        for file in not_judged.into_iter().flatten() {
            in_file.entry(*file).or_default().undecided = true;
        }
        let has = |faults: &[SectorFault]| faults.iter().any(|fault| found.contains_key(fault));
        (e.verdict, e.why) = if has(&[SectorFault::Missing]) {
            (TitleVerdict::Incomplete, None)
        } else if has(&[SectorFault::StillScrambled, SectorFault::DescrambleFailed]) {
            (TitleVerdict::NotDescrambled, None)
        } else if !found.is_empty() {
            (TitleVerdict::Damaged, None)
        } else {
            (if undecided.is_some() { TitleVerdict::Inconclusive } else { TitleVerdict::Vouched }, undecided)
        };
        // A check that did not reach every sector has passed for none.
        let failed = |faults: &[SectorFault]| match (has(faults), done) {
            (true, _) => CheckOutcome::Failed,
            (false, true) => CheckOutcome::Passed,
            (false, false) => CheckOutcome::Undecided,
        };
        let mut ran = |check, outcome| e.checks.push(CheckRan { check, outcome });
        ran(CheckKind::Extent, failed(&[SectorFault::Missing]));
        if e.walked_sectors > 0 {
            ran(CheckKind::Packs, failed(&[SectorFault::ZeroFilled, SectorFault::NotAPack]));
            ran(CheckKind::Position, failed(&[SectorFault::Misplaced]));
            ran(CheckKind::Chain, failed(&[SectorFault::ChainBroken]));
            ran(CheckKind::ScramblingControl, failed(&[SectorFault::StillScrambled]));
            ran(
                CheckKind::Descrambled,
                match failed(&[SectorFault::DescrambleFailed]) {
                    CheckOutcome::Passed if unproven => CheckOutcome::Undecided,
                    outcome => outcome,
                },
            );
        }
        e
    }

    /// Note how much of each file `pieces` play, and what of it is bad.
    fn played(&self, pieces: &[Piece], in_file: &mut BTreeMap<u32, InFile>) {
        for video in &self.videos {
            let noted = in_file.entry(video.file).or_default();
            noted.played = pieces.iter().map(|piece| overlap(&video.sectors(), piece)).sum();
            noted.whole = noted.played == video.sectors;
            noted.bad = self.bad.get(&video.file).copied();
        }
    }
}

/// How many of `sectors` are in `piece`.
fn overlap(sectors: &Range<u64>, piece: &Piece) -> u64 {
    sectors.end.min(piece.last + 1).saturating_sub(sectors.start.max(piece.first))
}

/// The `pieces` that `cells` are made of, each once.
fn played_by<'p>(cells: &[Cell], pieces: &'p [Piece]) -> Vec<&'p Piece> {
    let mut cells: Vec<(u64, u64)> = cells.iter().map(|(first, last)| (u64::from(*first), u64::from(*last))).collect();
    cells.sort_unstable();
    let (mut cells, mut reach) = (cells.into_iter().peekable(), None::<u64>);
    let mut played = Vec::new();
    for piece in pieces {
        // The furthest any cell goes that started by here. Every piece is
        // whole within a cell or outside it.
        while let Some((_, last)) = cells.next_if(|(first, _)| *first <= piece.first) {
            reach = reach.max(Some(last));
        }
        if reach.is_some_and(|last| piece.first <= last) {
            played.push(piece);
        }
    }
    played
}

/// What the titles say of a file.
#[derive(Debug, Default)]
struct InFile {
    played: u64,
    /// Titles play all of it.
    whole: bool,
    /// Bad sectors, and the first.
    bad: Option<(u64, u64)>,
    /// A title that plays it could not be judged.
    undecided: bool,
}

impl InFile {
    /// `unknown`: some title may play what no other does.
    fn evidence(self, file: &ListedVideo, found: Option<u64>, unknown: bool) -> FileEvidence {
        let name = file.path.to_ascii_uppercase();
        let menu = name == "VIDEO_TS/VIDEO_TS.VOB" || name.ends_with("_0.VOB");
        let finding = if self.bad.is_some() {
            FileFinding::Bad
        } else if self.undecided || unknown && !self.whole && !menu || !name.ends_with(".VOB") {
            FileFinding::Undecided
        } else if self.played > 0 {
            FileFinding::Vouched
        } else {
            FileFinding::NotPlayed
        };
        FileEvidence {
            file: file.index,
            expected_bytes: file.length,
            found_bytes: found,
            said: file.said,
            finding,
            played_sectors: self.played,
            // A stretch of bad sectors is laid to the file it starts in.
            bad_sectors: self.bad.map_or(0, |(count, _)| count.min(self.played)),
            first_bad: self.bad.map(|(_, first)| first),
        }
    }
}

/// Whether a DVD's `pack` is scrambled: a packet of video, sound or
/// subpictures whose scrambling bits are set. The navigation packs of a
/// scrambled file are clear.
pub(crate) fn is_scrambled(pack: &[u8; SECTOR]) -> bool {
    let kind = pack[17];
    pack[..4] == [0, 0, 1, 0xba] && pack[14..17] == [0, 0, 1] && (kind == 0xbd || (0xc0..=0xef).contains(&kind)) && pack[20] & 0x30 != 0
}

/// The presentation control data of `sector`, a DVD's navigation pack in the
/// one form a disc has it.
pub(crate) fn navigation_pack(sector: &[u8]) -> Option<&[u8]> {
    // The pack, its system header and the packet the data is in.
    let at = |from: usize, bytes: &[u8]| sector.get(from..from + bytes.len()) == Some(bytes);
    let pack = at(0, &[0, 0, 1, 0xba]) && sector.get(4).is_some_and(|b| b >> 6 == 1) && sector.get(13).is_some_and(|b| b & 7 == 0);
    (pack && at(14, &[0, 0, 1, 0xbb, 0, 18]) && at(0x26, &[0, 0, 1, 0xbf, 0x03, 0xd4, 0])).then(|| sector.get(0x2d..)).flatten()
}

/// What a navigation pack says of itself.
struct Numbers {
    /// Its own sector, by its presentation data and by its search data.
    presentation: u32,
    search: u32,
    /// The last sector of its unit, from its own.
    unit_end: u32,
}

fn numbers(pack: &[u8; SECTOR]) -> Option<Numbers> {
    let word = |at: usize| pack.get(at..at + 4).and_then(|b| b.try_into().ok()).map(u32::from_be_bytes);
    navigation_pack(pack)?;
    // The packet with the search data is where the first one ends.
    (pack[0x400..0x407] == [0, 0, 1, 0xbf, 0x03, 0xfa, 1]).then_some(())?;
    Some(Numbers { presentation: word(0x2d)?, search: word(0x40b)?, unit_end: word(0x40f)? })
}

/// The system clock reference of `pack`, in 27 MHz.
fn clock(pack: &[u8; SECTOR]) -> u64 {
    let b = |at: usize, mask: u8| u64::from(pack[at] & mask);
    let base = (b(4, 0x38) << 27) | (b(4, 3) << 28) | (b(5, 0xff) << 20) | (b(6, 0xf8) << 12) | (b(6, 3) << 13) | (b(7, 0xff) << 5) | (b(8, 0xf8) >> 3);
    base * 300 + ((b(8, 3) << 7) | (b(9, 0xfe) >> 1))
}

/// What a sector shows of its scrambled part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shown {
    /// All that its clear part promises is there, and video start codes if
    /// `codes`.
    Passed {
        codes: bool,
    },
    Failed,
    /// It promises nothing there. How much of that is video.
    Nothing {
        video: usize,
    },
}

/// Whether `sectors`, said to be descrambled, are not what they promise to be:
/// they were with a wrong key, or were never scrambled the way they said. With
/// the right one most that can tell pass, and with a wrong one hardly any.
pub(crate) fn implausible(sectors: &[[u8; SECTOR]]) -> bool {
    /// Fewer that fail may be the disc's own.
    const FEWEST: u32 = 3;
    let (mut failed, mut passed) = (0u32, 0u32);
    for sector in sectors {
        match shown(sector) {
            Some(Shown::Failed) => failed += 1,
            Some(Shown::Passed { .. }) => passed += 1,
            Some(Shown::Nothing { .. }) | None => {}
        }
    }
    failed >= FEWEST && failed > passed
}

/// Read the packets of `pack`. `None` when its clear part is wrong already.
///
/// A packet past the clear part starts where the length of the one before it
/// says. Sound says in the clear where its first frame starts. Video holds
/// start codes, and none that is reserved or a system stream's.
fn shown(pack: &[u8; SECTOR]) -> Option<Shown> {
    let (mut passed, mut failed, mut codes, mut video) = (false, false, false, 0);
    let mut at = 14 + usize::from(pack[13] & 7);
    while at + 6 <= SECTOR {
        let id = pack[at + 3];
        let next = at + 6 + usize::from(u16::from_be_bytes([pack[at + 4], pack[at + 5]]));
        let ends = id == 0xb9;
        let legal = pack[at..at + 3] == [0, 0, 1] && (ends || id >= 0xbb && next <= SECTOR);
        if !legal {
            if at + 6 <= CLEAR {
                return None;
            }
            failed = true;
            break;
        }
        passed |= at >= CLEAR;
        if ends {
            break;
        }
        // The packet's own header, of the form with flags and a length.
        let body = at + 9;
        if (id == 0xbd || (0xe0..=0xef).contains(&id)) && body <= next.min(CLEAR) && pack[at + 6] >> 6 == 2 {
            let from = body + usize::from(pack[at + 8]);
            if from > next {
                return None;
            }
            if id == 0xbd {
                match sound_starts(pack, from, next) {
                    Some(true) => passed = true,
                    Some(false) => failed = true,
                    None => {}
                }
            } else {
                let scrambled = &pack[from.max(CLEAR).min(next)..next];
                video += scrambled.len();
                for code in start_codes(scrambled) {
                    match code {
                        0x00..=0xaf | 0xb2..=0xb5 | 0xb7 | 0xb8 => codes = true,
                        0xb0 | 0xb1 | 0xb6 | 0xb9..=0xff => failed = true,
                    }
                }
            }
        }
        at = next;
    }
    Some(match (failed, passed || codes) {
        (true, _) => Shown::Failed,
        (false, true) => Shown::Passed { codes },
        (false, false) => Shown::Nothing { video },
    })
}

/// Whether a frame starts where the sound packet with its data from `from` to
/// `to` says its first does. `None` when it says none, says so past the clear
/// part, says one there, or is of a kind whose frames have no mark.
fn sound_starts(pack: &[u8; SECTOR], from: usize, to: usize) -> Option<bool> {
    if from + 4 > to.min(CLEAR) {
        return None;
    }
    let sync: &[u8] = match pack[from] {
        0x80..=0x87 => &[0x0b, 0x77],
        0x88..=0x8f => &[0x7f, 0xfe, 0x80, 0x01],
        _ => return None,
    };
    let pointer = usize::from(u16::from_be_bytes([pack[from + 2], pack[from + 3]]));
    // Counted from the pointer's own last byte.
    let frame = from + 3 + pointer;
    (pointer > 0 && frame >= CLEAR && frame + sync.len() <= to).then(|| pack[frame..].starts_with(sync))
}

/// The number of each start code that is whole in `bytes`.
fn start_codes(bytes: &[u8]) -> impl Iterator<Item = u8> {
    let mut at = 0;
    std::iter::from_fn(move || {
        while let Some(&[a, b, c, code]) = bytes.get(at..at + 4) {
            // The third byte of a start code is a one, and the two before it
            // are zeros: past any other there is none until after it.
            match c {
                0 => at += 1,
                1 if a == 0 && b == 0 => {
                    at += 4;
                    return Some(code);
                }
                _ => at += 3,
            }
        }
        None
    })
}

#[cfg(test)]
mod tests;
