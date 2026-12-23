//! Reading chosen titles of a disc, each as one MKV remux: a scan of the
//! reader's own titles ([`TitleReader::scan`]), then one read per title
//! ([`TitleReader::read`]). Only MakeMKV does this ([`super::makemkv`]).
//!
//! The scan is MakeMKV's `info` in robot mode. Of its lines only `TCOUNT:`
//! and these `TINFO:<title>,<attribute>,<code>,"<value>"` attributes are
//! read, and of `CINFO:` the disc's type, as captured from MakeMKV 2.1.0 (attribute numbers from its
//! `apdefs.h`):
//!
//! - 8 chapters, absent for a title with none;
//! - 9 duration, `h:mm:ss`;
//! - 11 size in bytes, MakeMKV's estimate of the MKV;
//! - 16 source file name: `NNNNN.mpls`, `NNNNN.mpls(n)` for a playlist
//!   MakeMKV cut into several titles, or `NNNNN.m2ts` for a clip offered as
//!   a title of its own; absent for a DVD;
//! - 24 original title number: on a DVD ([`DVD_TYPE`]), the title's number
//!   in the disc's own title table, which is its source;
//! - 26 segment map: the clip numbers the title plays, comma-separated,
//!   `a-b` a range; on a DVD, the title's cells by their place from 1;
//! - 27 output file name, `<name>_tNN.mkv`.
//!
//! Everything is bounded: the lines read ([`MAX_SCAN_LINES`]), each line
//! (the child's own line bound), each value read ([`MAX_ATTRIBUTE`]), the
//! titles and clips ([`scryer_transcode_link::titles`]). A scan past a bound
//! ends the pass; nothing is cut silently. Message text is never read.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use scryer_transcode_command::{MAX_DISC_NUMBER, MAX_DVD_TITLE, MAX_TITLE_CLIPS, ReaderKind};
use scryer_transcode_link::checkin::DiscFormat;
use scryer_transcode_link::messages::PassEnd;
use scryer_transcode_link::titles::{
    MAX_MAKEMKV_TITLE, MAX_SCANNED_CLIPS, MAX_SCANNED_TITLES, MAX_SOURCE_PART, ScannedSource, ScannedTitle, TitleOutcome, TitleScan,
};
use tokio_util::sync::CancellationToken;

use super::{Cause, DriveTarget, EventSender};

/// Most lines of a scan's output read; past it the scan is stopped and
/// fails. A disc of 2000 titles with every stream described stays well
/// under it.
pub const MAX_SCAN_LINES: usize = 1 << 20;
/// Longest attribute value read; a longer one is taken as unreadable.
pub const MAX_ATTRIBUTE: usize = 8 * 1024;
/// Longest output file name taken.
pub const MAX_OUTPUT_NAME: usize = 255;

/// The disc's type, `CINFO:<attribute>,<code>,"<text>"`, and its code for a
/// DVD.
const DISC_TYPE: &str = "1";
const DVD_TYPE: &str = "6206";

/// A finished scan: its report, the file each title is written to (by
/// MakeMKV title number, never sent), and the drive as MakeMKV names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scan {
    pub report: TitleScan,
    pub names: BTreeMap<u32, String>,
    pub drive_index: u32,
}

/// How a scan ended, with the reader's standard error for the log.
#[derive(Debug)]
pub struct Scanned {
    pub result: Result<Scan, PassEnd>,
    pub said: String,
    /// What made a failed `result`, where its code alone does not say.
    pub cause: Option<Cause>,
}

/// How one title's read ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TitleEnd {
    /// The MKV the scan named, written in full as far as MakeMKV said.
    Written { path: PathBuf, bytes: u64 },
    /// This title failed; the next may still be read.
    Title(TitleOutcome),
    /// The whole pass ends: cancelled, the reader cannot run, the drive
    /// refused it.
    Pass(PassEnd),
}

/// What one title's read gives.
#[derive(Debug)]
pub struct TitleCopy {
    pub end: TitleEnd,
    /// MakeMKV said it could not check the title's files against the
    /// disc's content hash table.
    pub hashes_unverified: bool,
    pub said: String,
    /// What made a failed `end`, where its code alone does not say.
    pub cause: Option<Cause>,
}

pub type ScanFuture = Pin<Box<dyn Future<Output = Scanned> + Send>>;
pub type TitleFuture = Pin<Box<dyn Future<Output = TitleCopy> + Send>>;

/// A reader of chosen titles.
pub trait TitleReader: Send + Sync {
    fn kind(&self) -> ReaderKind;
    /// Whether it reads chosen titles of this format.
    fn reads(&self, format: DiscFormat) -> bool;
    /// Scan the disc's titles. `work` is a fresh folder in the run's
    /// folder the reader may write in.
    fn scan(&self, drive: &DriveTarget, work: &Path, events: EventSender, cancel: CancellationToken) -> ScanFuture;
    /// Read MakeMKV title `title` of a scan into the fresh folder `into`,
    /// expecting the file `name` there; progress is scaled to
    /// `expected_bytes`.
    fn read(
        &self,
        drive: &DriveTarget,
        scan: &Scan,
        title: u32,
        into: &Path,
        expected_bytes: u64,
        events: EventSender,
        cancel: CancellationToken,
    ) -> TitleFuture;
}

/// Why a scan's output cannot be taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanRefused {
    /// More lines than [`MAX_SCAN_LINES`].
    TooLong,
    /// More titles or clips than the bounds, a title number past
    /// [`MAX_MAKEMKV_TITLE`], or a title count that cannot be read.
    TooMany,
}

/// One title's attributes as heard.
#[derive(Debug, Default, Clone)]
struct Heard {
    chapters: Option<u32>,
    duration_ms: Option<u64>,
    bytes: Option<u64>,
    source: Option<ScannedSource>,
    /// The number of the title it came from, read for a DVD only.
    original: Option<u32>,
    clips: Option<Vec<u32>>,
    name: Option<String>,
}

/// A scan's output, line by line.
#[derive(Debug, Default)]
pub struct ScanParse {
    lines: usize,
    count: Option<u32>,
    dvd: bool,
    titles: BTreeMap<u32, Heard>,
    refused: Option<ScanRefused>,
}

impl ScanParse {
    /// Takes in one output line. Returns false once the scan is refused,
    /// so the caller can stop the reader.
    pub fn hear(&mut self, line: &str) -> bool {
        if self.refused.is_some() {
            return false;
        }
        self.lines += 1;
        if self.lines > MAX_SCAN_LINES {
            self.refused = Some(ScanRefused::TooLong);
            return false;
        }
        if let Some(count) = line.trim_end().strip_prefix("TCOUNT:") {
            match count.parse::<u32>() {
                Ok(n) if n as usize <= MAX_SCANNED_TITLES => self.count = Some(n),
                _ => self.refused = Some(ScanRefused::TooMany),
            }
        } else if line.starts_with("CINFO:") {
            let fields = super::makemkv::robot_fields(line, "CINFO:");
            if let Some([DISC_TYPE, code, _text]) = fields.as_ref().map(|f| f.iter().map(String::as_str).collect::<Vec<_>>()).as_deref() {
                self.dvd = *code == DVD_TYPE;
            }
        } else if line.starts_with("TINFO:") {
            self.attribute(line);
        }
        self.refused.is_none()
    }

    fn attribute(&mut self, line: &str) {
        let Some(fields) = super::makemkv::robot_fields(line, "TINFO:") else { return };
        let [title, id, _code, value] = fields.as_slice() else { return };
        let Ok(title) = title.parse::<u32>() else { return };
        if title > MAX_MAKEMKV_TITLE {
            self.refused = Some(ScanRefused::TooMany);
            return;
        }
        let Ok(id) = id.parse::<u32>() else { return };
        if !matches!(id, 8 | 9 | 11 | 16 | 24 | 26 | 27) {
            return;
        }
        if !self.titles.contains_key(&title) && self.titles.len() >= MAX_SCANNED_TITLES {
            self.refused = Some(ScanRefused::TooMany);
            return;
        }
        let heard = self.titles.entry(title).or_default();
        // An overlong value is unreadable: absent.
        let value = (value.len() <= MAX_ATTRIBUTE).then_some(value.as_str());
        match id {
            8 => heard.chapters = value.and_then(|v| v.parse().ok()),
            9 => heard.duration_ms = value.and_then(duration_ms),
            11 => heard.bytes = value.and_then(|v| v.parse().ok()).filter(|&b| b <= scryer_transcode_link::api::MAX_OUTPUT_BYTES),
            16 => heard.source = Some(value.map_or(ScannedSource::Unknown, source)),
            24 => heard.original = value.and_then(title_number),
            26 => heard.clips = value.and_then(clips),
            27 => heard.name = value.filter(|v| output_name(v)).map(str::to_owned),
            _ => {}
        }
    }

    /// Why the output so far cannot be taken.
    pub fn refused(&self) -> Option<ScanRefused> {
        self.refused
    }

    /// The scan, once the reader exited well; `drive_index` is the drive as
    /// MakeMKV named it.
    pub fn finish(self, drive_index: u32) -> Result<Scan, ScanRefused> {
        if let Some(why) = self.refused {
            return Err(why);
        }
        let Some(count) = self.count else { return Err(ScanRefused::TooMany) };
        let dvd = self.dvd;
        let mut names = BTreeMap::new();
        let mut titles = Vec::with_capacity(self.titles.len());
        let mut total = 0usize;
        for (index, h) in self.titles {
            total += h.clips.as_ref().map_or(0, Vec::len);
            if total > MAX_SCANNED_CLIPS {
                return Err(ScanRefused::TooMany);
            }
            let named = h.name.is_some();
            if let Some(name) = h.name {
                names.insert(index, name);
            }
            let numbered = || h.original.filter(|_| dvd).map(|number| ScannedSource::Title { number });
            titles.push(ScannedTitle {
                index,
                source: h.source.or_else(numbered).unwrap_or(ScannedSource::Unknown),
                clips: h.clips,
                duration_ms: h.duration_ms,
                chapters: h.chapters,
                bytes: h.bytes,
                named,
            });
        }
        let report = TitleScan { count, titles };
        report.validate().map_err(|_| ScanRefused::TooMany)?;
        Ok(Scan { report, names, drive_index })
    }
}

/// `h:mm:ss` in milliseconds.
fn duration_ms(v: &str) -> Option<u64> {
    let mut parts = v.split(':');
    let (h, m, s) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || m.len() != 2 || s.len() != 2 {
        return None;
    }
    let digits = |p: &str| (!p.is_empty() && p.len() <= 4 && p.bytes().all(|b| b.is_ascii_digit())).then(|| p.parse::<u64>().ok()).flatten();
    let (h, m, s) = (digits(h)?, digits(m)?, digits(s)?);
    (m < 60 && s < 60).then_some(((h * 60 + m) * 60 + s) * 1000)
}

/// A DVD title's number, as MakeMKV writes it (`01`).
fn title_number(v: &str) -> Option<u32> {
    let digits = !v.is_empty() && v.len() <= 2 && v.bytes().all(|b| b.is_ascii_digit());
    digits.then(|| v.parse().ok()).flatten().filter(|n| (1..=MAX_DVD_TITLE).contains(n))
}

/// A five-digit disc file number.
fn file_number(digits: &str) -> Option<u32> {
    (digits.len() == 5 && digits.bytes().all(|b| b.is_ascii_digit())).then(|| digits.parse().ok()).flatten()
}

/// The source a title's source file name names.
fn source(name: &str) -> ScannedSource {
    if let Some(rest) = name.strip_suffix(".m2ts") {
        return file_number(rest).map_or(ScannedSource::Unknown, |number| ScannedSource::Clip { number });
    }
    let Some((stem, after)) = name.split_once(".mpls") else { return ScannedSource::Unknown };
    let Some(number) = file_number(stem) else { return ScannedSource::Unknown };
    if after.is_empty() {
        return ScannedSource::Playlist { number, part: None };
    }
    let part = after.strip_prefix('(').and_then(|p| p.strip_suffix(')')).filter(|p| !p.is_empty() && p.len() <= 3 && p.bytes().all(|b| b.is_ascii_digit()));
    match part.and_then(|p| p.parse::<u32>().ok()).filter(|&p| p <= MAX_SOURCE_PART) {
        Some(part) => ScannedSource::Playlist { number, part: Some(part) },
        None => ScannedSource::Unknown,
    }
}

/// A segment map: clip numbers, comma-separated, `a-b` a rising range.
/// None when any part cannot be read or it is past [`MAX_TITLE_CLIPS`].
fn clips(map: &str) -> Option<Vec<u32>> {
    let number = |p: &str| {
        let p = p.trim();
        (!p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit())).then(|| p.parse::<u32>().ok()).flatten().filter(|&n| n <= MAX_DISC_NUMBER)
    };
    let mut out = Vec::new();
    for part in map.split(',') {
        match part.split_once('-') {
            Some((a, b)) => {
                let (a, b) = (number(a)?, number(b)?);
                if b < a || (b - a) as usize >= MAX_TITLE_CLIPS {
                    return None;
                }
                out.extend(a..=b);
            }
            None => out.push(number(part)?),
        }
        if out.len() > MAX_TITLE_CLIPS {
            return None;
        }
    }
    (!out.is_empty()).then_some(out)
}

/// A plain `.mkv` file name: no folder, no leading dot, printable, within
/// [`MAX_OUTPUT_NAME`].
fn output_name(name: &str) -> bool {
    name.len() <= MAX_OUTPUT_NAME
        && name.len() > ".mkv".len()
        && name.ends_with(".mkv")
        && !name.starts_with('.')
        && name.chars().all(|c| !c.is_control() && c != '/' && c != '\\' && c != ':')
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The shape of a captured `info` run of MakeMKV 2.1.0 (attributes 8,
    /// 9, 11, 16, 26 and 27 as it printed them), with synthetic names and
    /// numbers, and lines the scan does not read.
    pub(crate) const CAPTURED_SHAPE: &str = r#"MSG:1005,0,1,"MakeMKV started","%1 started","MakeMKV"
DRV:0,2,999,12,"SYNTHETIC DRIVE","SYNTHETIC_DISC","/dev/sr-synthetic-fixture"
MSG:3307,0,2,"File 00008.mpls was added as title #0","File %1 was added as title #%2","00008.mpls","0"
TCOUNT:5
CINFO:1,6209,"Blu-ray disc"
CINFO:2,0,"SYNTHETIC_DISC"
TINFO:0,2,0,"SYNTHETIC_DISC"
TINFO:0,8,0,"5"
TINFO:0,9,0,"0:02:05"
TINFO:0,11,0,"611371008"
TINFO:0,16,0,"00008.mpls"
TINFO:0,26,0,"7,8,9,19,10"
TINFO:0,27,0,"SYNTH_t00.mkv"
SINFO:0,0,1,6201,"Video"
TINFO:1,8,0,"2"
TINFO:1,9,0,"0:01:41"
TINFO:1,11,0,"403126272"
TINFO:1,16,0,"00008.mpls(1)"
TINFO:1,26,0,"20,22"
TINFO:1,27,0,"SYNTH_t01.mkv"
TINFO:2,9,0,"0:05:03"
TINFO:2,11,0,"1484568576"
TINFO:2,16,0,"00008.mpls(3)"
TINFO:2,26,0,"24,25,26"
TINFO:5,8,0,"29"
TINFO:5,9,0,"2:22:12"
TINFO:5,11,0,"46258397184"
TINFO:5,16,0,"00001.mpls"
TINFO:5,26,0,"13,14,15,16,17,18"
TINFO:5,27,0,"SYNTH_t05.mkv"
TINFO:6,9,0,"0:00:10"
TINFO:6,11,0,"6051840"
TINFO:6,16,0,"00004.m2ts"
TINFO:6,26,0,"4"
TINFO:6,27,0,"SYNTH_t06.mkv"
MSG:5011,0,0,"Operation successfully completed","Operation successfully completed"
"#;

    pub(crate) fn parsed(text: &str) -> Result<Scan, ScanRefused> {
        let mut p = ScanParse::default();
        for line in text.lines() {
            p.hear(line);
        }
        p.finish(3)
    }

    #[test]
    fn the_captured_shape_reads_as_typed_titles() {
        let scan = parsed(CAPTURED_SHAPE).unwrap();
        assert_eq!(scan.drive_index, 3);
        assert_eq!(scan.report.count, 5);
        let t = &scan.report.titles;
        assert_eq!(t.iter().map(|t| t.index).collect::<Vec<_>>(), [0, 1, 2, 5, 6]);
        assert_eq!(
            t[0],
            ScannedTitle {
                index: 0,
                source: ScannedSource::Playlist { number: 8, part: None },
                clips: Some(vec![7, 8, 9, 19, 10]),
                duration_ms: Some(125_000),
                chapters: Some(5),
                bytes: Some(611_371_008),
                named: true,
            }
        );
        assert_eq!(t[1].source, ScannedSource::Playlist { number: 8, part: Some(1) });
        assert_eq!((t[2].chapters, t[2].named), (None, false), "no chapters, no output name");
        assert_eq!(t[3].duration_ms, Some(8_532_000));
        assert_eq!(t[4].source, ScannedSource::Clip { number: 4 });
        assert_eq!(scan.names.get(&5).map(String::as_str), Some("SYNTH_t05.mkv"));
        assert!(!scan.names.contains_key(&2));
    }

    /// The shape of a captured `info` run over a DVD: no source file, the
    /// disc's own title number instead, titles left out, cells as ranges.
    pub(crate) const CAPTURED_DVD: &str = r#"MSG:1005,0,1,"MakeMKV started","%1 started","MakeMKV"
MSG:3028,0,3,"Title #1 was added (6 cell(s), 0:24:00)","Title #%1 was added (%2 cell(s), %3)","1","6","0:24:00"
TCOUNT:3
CINFO:1,6206,"DVD disc"
CINFO:2,0,"SYNTHETIC_DISC"
TINFO:0,8,0,"6"
TINFO:0,9,0,"0:24:00"
TINFO:0,11,0,"1073741824"
TINFO:0,24,0,"01"
TINFO:0,25,0,"3"
TINFO:0,26,0,"1-3,4,5-6"
TINFO:0,27,0,"B1_t00.mkv"
TINFO:0,49,0,"B1"
TINFO:1,24,0,"04"
TINFO:1,26,0,"1"
TINFO:1,27,0,"C1_t01.mkv"
TINFO:2,24,0,"1 or 2"
TINFO:2,26,0,"1"
TINFO:2,27,0,"C2_t02.mkv"
"#;

    #[test]
    fn a_dvds_titles_go_by_the_discs_own_numbers() {
        let scan = parsed(CAPTURED_DVD).unwrap();
        let t = &scan.report.titles;
        assert_eq!((t[0].source, t[0].clips.as_deref()), (ScannedSource::Title { number: 1 }, Some(&[1, 2, 3, 4, 5, 6][..])));
        assert_eq!((t[1].source, t[1].clips.as_deref()), (ScannedSource::Title { number: 4 }, Some(&[1][..])), "not its place in the list");
        assert_eq!(t[2].source, ScannedSource::Unknown, "a number that cannot be read is no number");
        // On no other disc is that number a source, and a named file is one.
        let other = parsed(&CAPTURED_DVD.replace("6206", "6209")).unwrap();
        assert!(other.report.titles.iter().all(|t| t.source == ScannedSource::Unknown));
        let named = parsed(&format!("{CAPTURED_DVD}TINFO:0,16,0,\"00001.mpls\"\n")).unwrap();
        assert_eq!(named.report.titles[0].source, ScannedSource::Playlist { number: 1, part: None });
        for bad in ["", "0", "00", "100", "1a", "+1"] {
            assert_eq!(title_number(bad), None, "{bad}");
        }
    }

    #[test]
    fn values_are_read_strictly() {
        assert_eq!(duration_ms("0:00:10"), Some(10_000));
        for bad in ["", "1:2:03", "0:60:00", "0:00:60", "1:00", "a:00:00", "1:00:00:00", "-1:00:00"] {
            assert_eq!(duration_ms(bad), None, "{bad}");
        }
        assert_eq!(source("00001.mpls"), ScannedSource::Playlist { number: 1, part: None });
        assert_eq!(source("00008.mpls(12)"), ScannedSource::Playlist { number: 8, part: Some(12) });
        assert_eq!(source("00023.m2ts"), ScannedSource::Clip { number: 23 });
        for bad in
            ["1.mpls", "000001.mpls", "00001.mpls(", "00001.mpls()", "00001.mpls(1000)", "00001.mpls(1)x", "00001.MPLS", "a0001.m2ts", "00001.m2ts(1)", "x"]
        {
            assert_eq!(source(bad), ScannedSource::Unknown, "{bad}");
        }
        assert_eq!(clips("7,8,9,19,10"), Some(vec![7, 8, 9, 19, 10]));
        assert_eq!(clips("4"), Some(vec![4]));
        assert_eq!(clips("1-3,9"), Some(vec![1, 2, 3, 9]));
        assert_eq!(clips("13,13"), Some(vec![13, 13]), "a clip played twice");
        for bad in ["", "1,,2", "3-1", "a", "1-", "100000", "0-999"] {
            assert_eq!(clips(bad), None, "{bad}");
        }
        assert!(clips(&vec!["1"; MAX_TITLE_CLIPS + 1].join(",")).is_none());
        assert!(output_name("SYNTH_t00.mkv"));
        for bad in ["", ".mkv", ".hidden.mkv", "a/b.mkv", "a\\b.mkv", "c:x.mkv", "a.mkv\n", "a.avi", &format!("{}.mkv", "a".repeat(252))] {
            assert!(!output_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_scan_past_its_bounds_is_refused_not_cut() {
        // Too many titles.
        let mut many = String::from("TCOUNT:1\n");
        for i in 0..=MAX_SCANNED_TITLES {
            many.push_str(&format!("TINFO:{i},16,0,\"00001.mpls\"\n"));
        }
        assert_eq!(parsed(&many).unwrap_err(), ScanRefused::TooMany);
        // A count past the bound, a title number past MakeMKV's, no count.
        assert_eq!(parsed("TCOUNT:2001\n").unwrap_err(), ScanRefused::TooMany);
        assert_eq!(parsed("TCOUNT:1\nTINFO:100000,16,0,\"00001.mpls\"\n").unwrap_err(), ScanRefused::TooMany);
        assert_eq!(parsed("TINFO:0,16,0,\"00001.mpls\"\n").unwrap_err(), ScanRefused::TooMany);
        // Too many clips, all titles together.
        let map = vec!["1"; MAX_TITLE_CLIPS].join(",");
        let mut clips = String::from("TCOUNT:70\n");
        for i in 0..70 {
            clips.push_str(&format!("TINFO:{i},26,0,\"{map}\"\n"));
        }
        assert_eq!(parsed(&clips).unwrap_err(), ScanRefused::TooMany);
        // Too many lines: the parse says to stop at once.
        let mut p = ScanParse::default();
        for _ in 0..MAX_SCAN_LINES {
            assert!(p.hear("SINFO:0,0,1,6201,\"Video\""));
        }
        assert!(!p.hear("TCOUNT:0"));
        assert!(!p.hear("TCOUNT:0"));
        assert_eq!(p.finish(0).unwrap_err(), ScanRefused::TooLong);
        // An overlong value is unreadable, not taken.
        let long = format!("TCOUNT:1\nTINFO:0,27,0,\"{}.mkv\"\nTINFO:0,26,0,\"1,{}\"\n", "a".repeat(MAX_ATTRIBUTE), "2,".repeat(MAX_ATTRIBUTE));
        let scan = parsed(&long).unwrap();
        assert_eq!((scan.report.titles[0].named, scan.report.titles[0].clips.as_ref()), (false, None));
        // Lines that are not robot lines, or malformed ones, are passed by.
        let scan = parsed("TCOUNT:0\nTINFO:x,16,0,\"00001.mpls\"\nTINFO:0,16\nnoise\n").unwrap();
        assert!(scan.report.titles.is_empty());
    }
}
