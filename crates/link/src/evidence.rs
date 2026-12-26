//! What a worker found when it looked at the bytes a whole-disc reader wrote:
//! of a DVD, every sector its titles play. A reader's own word is one input
//! and never the verdict.
//!
//! The evidence of a title is about the sectors its cells play and no other,
//! so a title can be good on a disc whose other sectors are not. A verdict
//! other than [`TitleVerdict::Vouched`] vouches for nothing.
//!
//! Additive: a worker that does not look sends none, and a value this build
//! does not know reads as `Unknown`, which vouches for nothing either.

use serde::{Deserialize, Serialize};

use scryer_transcode_command::{MAX_DISC_FILES, MAX_DVD_TITLE};

use crate::api::MAX_OUTPUT_BYTES;
use crate::error::{ErrorKind, LinkError};

/// Most titles of one disc's evidence: a DVD's title table holds no more.
pub const MAX_EVIDENCE_TITLES: usize = MAX_DVD_TITLE as usize;
/// Most files of one disc's evidence. A DVD has at most ten video files in
/// each of 99 title sets, and the disc's own.
pub const MAX_EVIDENCE_FILES: usize = 1024;
/// Most sectors any count here may name.
const MAX_SECTORS: u64 = MAX_OUTPUT_BYTES / 2048 + 1;

/// What is wrong with a sector. One that has several faults has the first of
/// them here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SectorFault {
    /// The files end before it.
    Missing,
    /// It holds zeros only.
    ZeroFilled,
    /// It does not start with a pack, or its clear part is none a disc has.
    NotAPack,
    /// Its own numbers place it elsewhere on the disc.
    Misplaced,
    /// It says it is still scrambled.
    StillScrambled,
    /// It says it is clear, and what was scrambled holds no such stream.
    DescrambleFailed,
    /// The navigation does not account for it: the unit before it ends
    /// elsewhere, or none starts where one must.
    ChainBroken,
    #[serde(other)]
    Unknown,
}

impl SectorFault {
    /// Every fault a worker of this build reports.
    pub const ALL: [Self; 7] =
        [Self::Missing, Self::ZeroFilled, Self::NotAPack, Self::Misplaced, Self::StillScrambled, Self::DescrambleFailed, Self::ChainBroken];
}

/// A sector of a listed file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectorAt {
    /// The file's index in the pass's listing.
    pub file: u32,
    /// Counted from the file's start.
    pub sector: u64,
}

/// The sectors with one fault, and where the first is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultFound {
    pub kind: SectorFault,
    pub sectors: u64,
    pub first: SectorAt,
}

/// What a check looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckKind {
    /// The files are as long as the title needs.
    Extent,
    /// Each sector is one pack and not filled in.
    Packs,
    /// Each sector is where its own numbers say.
    Position,
    /// The navigation leads through every cell to its end.
    Chain,
    /// No sector says it is scrambled.
    ScramblingControl,
    /// What was scrambled reads as the streams it should be.
    Descrambled,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckOutcome {
    Passed,
    Failed,
    /// It ran and could not tell for too much of the title.
    Undecided,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRan {
    pub check: CheckKind,
    pub outcome: CheckOutcome,
}

/// Sectors by what they show of the descrambling.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DescrambleTests {
    /// They hold what only a rightly descrambled sector holds.
    pub passed: u64,
    pub failed: u64,
    /// They hold nothing that can be tested.
    pub untested: u64,
    /// Sectors in stretches with too few that pass to speak for the rest.
    pub unproven: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleVerdict {
    /// Every sector it plays was looked at and no check failed.
    Vouched,
    /// Sectors are bad, and the evidence says where.
    Damaged,
    /// Sectors are still scrambled or were descrambled wrongly.
    NotDescrambled,
    /// The files end before the title does.
    Incomplete,
    /// The checks cannot tell: see [`TitleEvidence::why`].
    Inconclusive,
    #[serde(other)]
    Unknown,
}

impl TitleVerdict {
    /// Whether a check found the title bad, which another read may mend.
    pub fn failed(self) -> bool {
        match self {
            Self::Damaged | Self::NotDescrambled | Self::Incomplete => true,
            Self::Vouched | Self::Inconclusive | Self::Unknown => false,
        }
    }
}

/// Why the checks cannot tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Undecided {
    /// The disc's navigation could not be read as a DVD's.
    NavigationUnread,
    /// The disc's navigation does not say by itself which cells the title
    /// plays.
    CellsUnknown,
    /// The titles of its set play more cells than are looked at.
    TooManyCells,
    /// A file it plays is not in the pass's listing.
    FileNotListed,
    /// A file it plays is no longer here, or could not be read here.
    FileGone,
    /// Too much of it holds nothing that can be tested.
    TooLittleTested,
    /// The reader missed bytes that the checks did not find.
    ReaderMissedBytes,
    /// The checks took longer than they may.
    OutOfTime,
    /// The checks alone do not vouch, by the worker's setting.
    NeedsDecode,
    #[serde(other)]
    Unknown,
}

/// One title of the disc.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TitleEvidence {
    /// Its number in the disc's title table.
    pub title: u32,
    /// Numbers of titles that play exactly the same.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<u32>,
    pub verdict: TitleVerdict,
    /// With [`TitleVerdict::Inconclusive`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<Undecided>,
    /// The checks that ran, in no order that means anything.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<CheckRan>,
    /// Sectors its cells play, each counted once.
    pub expected_sectors: u64,
    /// Those that were there to look at.
    pub walked_sectors: u64,
    pub bad_sectors: u64,
    /// At most one of each kind.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub faults: Vec<FaultFound>,
    #[serde(default)]
    pub descramble: DescrambleTests,
}

/// What a reader said of a file it wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReaderWord {
    /// It read every byte.
    Whole,
    /// It could not read this many bytes.
    Missed { bytes: u64 },
    /// It cannot tell.
    CannotTell,
    #[serde(other)]
    Unknown,
}

/// What the evidence makes of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileFinding {
    /// Every sector of it a title plays is good.
    Vouched,
    /// Sectors of it that a title plays are bad.
    Bad,
    /// No title plays any of it; nothing was looked at.
    NotPlayed,
    /// Its reader's own word stands.
    Undecided,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEvidence {
    /// Its index in the pass's listing.
    pub file: u32,
    /// Its length by the disc's own listing.
    pub expected_bytes: u64,
    /// Its length here; `None` when it is not here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub found_bytes: Option<u64>,
    pub said: ReaderWord,
    pub finding: FileFinding,
    /// Sectors of it that a title plays.
    pub played_sectors: u64,
    pub bad_sectors: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_bad: Option<u64>,
}

/// What came of reading the disc once more after a check failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reread {
    /// The bad files came out the same. The evidence is of both.
    Same,
    /// At least one came out otherwise and took the first one's place. The
    /// evidence is of the new ones.
    Replaced,
    /// The scratch folder had no room for it. The evidence is of the first
    /// read, as with [`Self::ReaderFailed`] and [`Self::NotKept`].
    NoRoom,
    /// The reader did not finish it.
    ReaderFailed,
    /// The pass keeps nothing to compare a second read with.
    NotKept,
    #[serde(other)]
    Unknown,
}

/// The evidence of one whole-disc read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscEvidence {
    /// Why nothing at all could be looked at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<Undecided>,
    /// Every title of the disc.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub titles: Vec<TitleEvidence>,
    /// Every video file of the pass's listing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FileEvidence>,
    /// Set when a check failed on the first read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reread: Option<Reread>,
}

impl DiscEvidence {
    /// Evidence of a disc of which nothing could be looked at.
    pub fn nothing(why: Undecided) -> Self {
        Self { why: Some(why), ..Self::default() }
    }

    /// A check failed for one of the titles.
    pub fn failed(&self) -> bool {
        self.titles.iter().any(|t| t.verdict.failed())
    }

    /// The evidence of title `number`, by its own number or one it goes by too.
    pub fn title(&self, number: u32) -> Option<&TitleEvidence> {
        self.titles.iter().find(|t| t.title == number || t.aliases.contains(&number))
    }

    pub fn validate(&self) -> Result<(), LinkError> {
        let bad = |what: &str| Err(LinkError::new(ErrorKind::ReportInvalid, format!("disc evidence: {what}")));
        if self.titles.len() > MAX_EVIDENCE_TITLES || self.files.len() > MAX_EVIDENCE_FILES {
            return bad("too many entries");
        }
        let listed = |file: u32| (file as usize) < MAX_DISC_FILES;
        let mut numbers = std::collections::HashSet::new();
        for t in &self.titles {
            if t.aliases.len() > MAX_EVIDENCE_TITLES {
                return bad("too many aliases");
            }
            for number in std::iter::once(&t.title).chain(&t.aliases) {
                if !(1..=MAX_DVD_TITLE).contains(number) || !numbers.insert(*number) {
                    return bad("title number");
                }
            }
            if t.checks.len() > 16 || t.faults.len() > 16 {
                return bad("too many checks or faults");
            }
            let within = t.expected_sectors <= MAX_SECTORS && t.walked_sectors <= t.expected_sectors && t.bad_sectors <= t.expected_sectors;
            let found = t.faults.iter().all(|f| listed(f.first.file) && f.first.sector <= MAX_SECTORS && (1..=t.bad_sectors).contains(&f.sectors));
            if !within || !found {
                return bad("sectors");
            }
            // What says a title is good must not carry what says it is not.
            if t.verdict == TitleVerdict::Vouched
                && (t.bad_sectors > 0 || !t.faults.is_empty() || t.walked_sectors != t.expected_sectors || t.expected_sectors == 0)
            {
                return bad("a vouched title with faults");
            }
        }
        let mut files = std::collections::HashSet::new();
        for f in &self.files {
            let said = match f.said {
                ReaderWord::Missed { bytes } => bytes <= MAX_OUTPUT_BYTES,
                ReaderWord::Whole | ReaderWord::CannotTell | ReaderWord::Unknown => true,
            };
            if !listed(f.file) || !files.insert(f.file) || !said || f.expected_bytes > MAX_OUTPUT_BYTES || f.found_bytes.is_some_and(|b| b > MAX_OUTPUT_BYTES) {
                return bad("file");
            }
            if f.played_sectors > MAX_SECTORS || f.bad_sectors > f.played_sectors || (f.finding == FileFinding::Vouched && f.bad_sectors > 0) {
                return bad("file sectors");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn title(title: u32) -> TitleEvidence {
        TitleEvidence {
            title,
            aliases: vec![],
            verdict: TitleVerdict::Vouched,
            why: None,
            checks: vec![CheckRan { check: CheckKind::Extent, outcome: CheckOutcome::Passed }],
            expected_sectors: 10,
            walked_sectors: 10,
            bad_sectors: 0,
            faults: vec![],
            descramble: DescrambleTests::default(),
        }
    }

    fn file(file: u32) -> FileEvidence {
        FileEvidence {
            file,
            expected_bytes: 20480,
            found_bytes: Some(20480),
            said: ReaderWord::CannotTell,
            finding: FileFinding::Vouched,
            played_sectors: 10,
            bad_sectors: 0,
            first_bad: None,
        }
    }

    #[test]
    fn evidence_reads_back_and_a_newer_peers_words_vouch_for_nothing() {
        let evidence = DiscEvidence { titles: vec![title(1)], files: vec![file(0)], reread: Some(Reread::Replaced), why: None };
        evidence.validate().unwrap();
        let json = serde_json::to_string(&evidence).unwrap();
        assert_eq!(serde_json::from_str::<DiscEvidence>(&json).unwrap(), evidence);
        let newer = json.replace("\"vouched\"", "\"blessed\"").replace("\"cannot_tell\"", "\"guessed\"").replace("\"replaced\"", "\"mended\"");
        let newer: DiscEvidence = serde_json::from_str(&newer).unwrap();
        newer.validate().unwrap();
        assert_eq!((newer.titles[0].verdict, newer.files[0].finding, newer.files[0].said), (TitleVerdict::Unknown, FileFinding::Unknown, ReaderWord::Unknown));
        assert_eq!(newer.reread, Some(Reread::Unknown));
        let missed = serde_json::to_string(&ReaderWord::Missed { bytes: 5 }).unwrap();
        assert_eq!(
            (missed.as_str(), serde_json::from_str::<ReaderWord>(&missed).unwrap()),
            (r#"{"kind":"missed","bytes":5}"#, ReaderWord::Missed { bytes: 5 })
        );
    }

    #[test]
    fn evidence_that_contradicts_itself_or_its_bounds_is_refused() {
        let good = DiscEvidence { titles: vec![title(1), title(2)], files: vec![file(0), file(1)], ..DiscEvidence::default() };
        good.validate().unwrap();
        let fault = FaultFound { kind: SectorFault::ZeroFilled, sectors: 1, first: SectorAt { file: 0, sector: 3 } };
        let edits: [fn(&mut DiscEvidence, FaultFound); 9] = [
            |e, _| e.titles[1].title = 1,
            |e, _| e.titles[1].aliases = vec![1],
            |e, _| e.titles[0].title = 100,
            |e, _| e.titles[0].walked_sectors = 9,
            |e, _| e.titles[0].bad_sectors = 1,
            |e, fault| e.titles[0].faults = vec![fault],
            |e, _| e.files[1].file = 0,
            |e, _| e.files[0].bad_sectors = 1,
            |e, _| e.titles = (1..=100).map(title).collect(),
        ];
        for (n, edit) in edits.into_iter().enumerate() {
            let mut evidence = good.clone();
            edit(&mut evidence, fault);
            assert_eq!(evidence.validate().unwrap_err().kind(), ErrorKind::ReportInvalid, "{n}");
        }
    }

    #[test]
    fn the_largest_evidence_takes_less_than_half_of_a_reports_spare_room() {
        let fault = |kind| FaultFound { kind, sectors: 1 << 30, first: SectorAt { file: 99_999, sector: 1 << 30 } };
        let title = |n| TitleEvidence {
            verdict: TitleVerdict::NotDescrambled,
            why: Some(Undecided::NavigationUnread),
            checks: vec![CheckRan { check: CheckKind::ScramblingControl, outcome: CheckOutcome::Undecided }; 6],
            expected_sectors: 1 << 30,
            walked_sectors: 1 << 30,
            bad_sectors: 1 << 30,
            faults: SectorFault::ALL.map(fault).to_vec(),
            descramble: DescrambleTests { passed: 1 << 30, failed: 1 << 30, untested: 1 << 30, unproven: 1 << 30 },
            ..title(n)
        };
        let file = |n| FileEvidence { said: ReaderWord::Missed { bytes: 1 << 40 }, played_sectors: 1 << 30, first_bad: Some(1 << 30), ..file(n) };
        let evidence =
            DiscEvidence { titles: (1..=99).map(title).collect(), files: (0..MAX_EVIDENCE_FILES as u32).map(file).collect(), ..DiscEvidence::default() };
        evidence.validate().unwrap();
        assert!(serde_json::to_vec(&evidence).unwrap().len() < 1 << 19);
    }
}
