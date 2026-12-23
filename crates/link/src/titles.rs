//! Disc titles as MakeMKV offers them, and the one rule that matches a
//! core's [`TitleRequest`] to one of them.
//!
//! A `disc_title_scan` pass reports MakeMKV's titles ([`TitleScan`]); a
//! `disc_title_read` pass reads the requested ones, one [`TitleResult`] per
//! request. Both ends run [`map`]: the core on a scan's report, to say
//! before a read which titles this mode can deliver; the worker on its own
//! scan just before it reads. A request maps by its source and its exact
//! clip list, never by runtime, size or a title's place in MakeMKV's list.

use serde::{Deserialize, Serialize};

use scryer_transcode_command::{MAX_DISC_NUMBER, MAX_DVD_TITLE, MAX_READ_TITLES, MAX_TITLE_CLIPS, TitleRequest, TitleSource};

use crate::error::{ErrorKind, LinkError};
use crate::read_cause::ReadCause;

/// Most titles a scan reports. A Blu-ray holds at most 2000 playlists;
/// MakeMKV may add clips of their own, and a scan past this is refused, not
/// cut.
pub const MAX_SCANNED_TITLES: usize = 2000;
/// Most clip numbers a scan reports, all titles together.
pub const MAX_SCANNED_CLIPS: usize = 1 << 16;
/// Largest title number MakeMKV may give.
pub const MAX_MAKEMKV_TITLE: u32 = 99_999;
/// Largest `(n)` part number MakeMKV may put after a playlist's name.
pub const MAX_SOURCE_PART: u32 = 999;

/// Where MakeMKV says one of its titles comes from: a Blu-ray title's source
/// file name, a DVD title's number on the disc.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScannedSource {
    /// `NNNNN.mpls`, or `NNNNN.mpls(part)`: MakeMKV cut one playlist into
    /// several titles of different clips, and numbered the cuts. The part
    /// is information only; matching never reads it.
    Playlist {
        number: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        part: Option<u32>,
    },
    /// `NNNNN.m2ts`: a clip MakeMKV offers as a title of its own.
    Clip { number: u32 },
    /// A DVD title, by its number in the disc's title table.
    Title { number: u32 },
    /// A source name this build cannot read, or one a newer peer names.
    #[serde(other)]
    Unknown,
}

impl ScannedSource {
    /// Whether this is the source a request names.
    fn is(self, source: TitleSource) -> bool {
        match (self, source) {
            (Self::Playlist { number, .. }, TitleSource::Playlist { number: n })
            | (Self::Clip { number }, TitleSource::Clip { number: n })
            | (Self::Title { number }, TitleSource::Title { number: n }) => number == n,
            (
                Self::Playlist { .. } | Self::Clip { .. } | Self::Title { .. } | Self::Unknown,
                TitleSource::Playlist { .. } | TitleSource::Clip { .. } | TitleSource::Title { .. } | TitleSource::Unknown,
            ) => false,
        }
    }

    fn within(self) -> bool {
        match self {
            Self::Playlist { number, part } => number <= MAX_DISC_NUMBER && part.is_none_or(|p| p <= MAX_SOURCE_PART),
            Self::Clip { number } => number <= MAX_DISC_NUMBER,
            Self::Title { number } => (1..=MAX_DVD_TITLE).contains(&number),
            Self::Unknown => true,
        }
    }
}

/// One title of MakeMKV's scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScannedTitle {
    /// MakeMKV's own number for the title: information only, never carried
    /// from one MakeMKV run to another.
    pub index: u32,
    pub source: ScannedSource,
    /// The clip numbers the title plays, in order (for a DVD, its cells by
    /// their place in the title, from 1); `None` when MakeMKV gave
    /// no segment map this build can read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clips: Option<Vec<u32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chapters: Option<u32>,
    /// MakeMKV's estimate of the title's size, in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// MakeMKV named the file it writes the title to, as a plain `.mkv`
    /// file name. A title without one is never read.
    pub named: bool,
}

/// What a `disc_title_scan` pass reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TitleScan {
    /// The title count MakeMKV gave (`TCOUNT`).
    pub count: u32,
    pub titles: Vec<ScannedTitle>,
}

impl TitleScan {
    pub fn validate(&self) -> Result<(), LinkError> {
        let bad = |what: &str| Err(LinkError::new(ErrorKind::ReportInvalid, format!("title scan: {what}")));
        if self.titles.len() > MAX_SCANNED_TITLES || self.count as usize > MAX_SCANNED_TITLES {
            return bad("too many titles");
        }
        let mut seen = std::collections::HashSet::with_capacity(self.titles.len());
        let mut clips = 0usize;
        for t in &self.titles {
            if t.index > MAX_MAKEMKV_TITLE || !seen.insert(t.index) || !t.source.within() {
                return bad("title number or source");
            }
            if let Some(c) = &t.clips {
                clips += c.len();
                if c.is_empty() || c.len() > MAX_TITLE_CLIPS || c.iter().any(|&n| n > MAX_DISC_NUMBER) || clips > MAX_SCANNED_CLIPS {
                    return bad("clips");
                }
            }
            if t.bytes.is_some_and(|b| b > crate::api::MAX_OUTPUT_BYTES) {
                return bad("size");
            }
        }
        Ok(())
    }
}

/// Why a requested title cannot be read in this mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleUnmapped {
    /// MakeMKV lists no title from that playlist, or not that DVD title: filtered out, merged into
    /// another or dropped as a duplicate of one.
    NotListed,
    /// MakeMKV offers no title of that clip alone (a play item of a
    /// playlist MakeMKV lists).
    ClipNotOffered,
    /// More than one of MakeMKV's titles comes from that source and plays
    /// exactly those clips.
    ListedMoreThanOnce,
    /// MakeMKV's titles from that source play other clips (MakeMKV cut the
    /// playlist differently, or reads only part of it).
    ClipsDiffer,
    /// A title from that source has no segment map this build can read, so
    /// its clips cannot be compared.
    ClipsUnknown,
    /// The one matching title has no output file name.
    OutputUnnamed,
    /// A reason a newer peer gives that this build does not know.
    #[serde(other)]
    Unknown,
}

/// How one requested title of a `disc_title_read` pass ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleOutcome {
    /// Read, and its MKV went up in full.
    Done,
    /// Not read: it maps to no single MakeMKV title ([`TitleResult::unmapped`]).
    NotMapped,
    /// Not read, or not sent: MakeMKV's size estimate or its MKV is larger
    /// than the request's `max_bytes`.
    TooLarge,
    /// MakeMKV said it could not read part of the title.
    ReadError,
    /// MakeMKV found a file of the title that failed the disc's content hash.
    HashMismatch,
    /// MakeMKV failed without saying why, or wrote no MKV.
    Failed,
    /// Not run: the pass ended before this title's turn.
    Skipped,
    /// An outcome a newer worker reports that this build does not know.
    #[serde(other)]
    Unknown,
}

/// One requested title's result, in request order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TitleResult {
    /// The request's index in the pass's `title_read.titles`.
    pub index: u32,
    pub outcome: TitleOutcome,
    /// With [`TitleOutcome::NotMapped`]: why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unmapped: Option<TitleUnmapped>,
    /// With [`TitleOutcome::Done`]: the bytes uploaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// The MakeMKV title the request mapped to, for people.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub makemkv_title: Option<u32>,
    /// Why the title was not sent, where known; `None` with
    /// [`TitleOutcome::Done`] and from a worker that does not report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<ReadCause>,
}

/// Check a report's title results: at most [`MAX_READ_TITLES`], one per
/// request index, a reason exactly when not mapped, sizes within bounds.
pub fn validate_results(results: &[TitleResult]) -> Result<(), LinkError> {
    let bad = || Err(LinkError::new(ErrorKind::ReportInvalid, "invalid title results"));
    if results.len() > MAX_READ_TITLES {
        return bad();
    }
    let mut seen = std::collections::HashSet::with_capacity(results.len());
    for r in results {
        if r.index as usize >= MAX_READ_TITLES || !seen.insert(r.index) {
            return bad();
        }
        if r.unmapped.is_some() != (r.outcome == TitleOutcome::NotMapped) {
            return bad();
        }
        if r.bytes.is_some_and(|b| b > crate::api::MAX_OUTPUT_BYTES) || r.makemkv_title.is_some_and(|t| t > MAX_MAKEMKV_TITLE) {
            return bad();
        }
        if let Some(cause) = &r.cause {
            cause.validate()?;
        }
    }
    Ok(())
}

/// Match each request to the one scanned title that comes from its source
/// and plays exactly its clips, in request order: the MakeMKV title number,
/// or why there is none. Never by runtime, size or position.
///
/// Several titles from one playlist (MakeMKV's `(n)` cuts) are not a
/// duplicate when their clips differ; only the one with the request's
/// clips is a candidate.
pub fn map(requests: &[TitleRequest], scan: &[ScannedTitle]) -> Vec<Result<u32, TitleUnmapped>> {
    requests.iter().map(|r| map_one(r, scan)).collect()
}

fn map_one(request: &TitleRequest, scan: &[ScannedTitle]) -> Result<u32, TitleUnmapped> {
    let mut from_source = scan.iter().filter(|t| t.source.is(request.source)).peekable();
    if from_source.peek().is_none() {
        return Err(match request.source {
            TitleSource::Clip { .. } => TitleUnmapped::ClipNotOffered,
            TitleSource::Playlist { .. } | TitleSource::Title { .. } | TitleSource::Unknown => TitleUnmapped::NotListed,
        });
    }
    let mut found: Option<&ScannedTitle> = None;
    let mut unknown_clips = false;
    for t in from_source {
        match &t.clips {
            Some(c) if *c == request.clips => {
                if found.is_some() {
                    return Err(TitleUnmapped::ListedMoreThanOnce);
                }
                found = Some(t);
            }
            Some(_) => {}
            None => unknown_clips = true,
        }
    }
    match found {
        // A title whose clips cannot be read might be the same one again.
        Some(_) if unknown_clips => Err(TitleUnmapped::ClipsUnknown),
        Some(t) if t.named => Ok(t.index),
        Some(_) => Err(TitleUnmapped::OutputUnnamed),
        None if unknown_clips => Err(TitleUnmapped::ClipsUnknown),
        None => Err(TitleUnmapped::ClipsDiffer),
    }
}

/// A title's `max_bytes` from MakeMKV's size estimate: the estimate, a
/// thirty-second more and 64 MiB for the container, within the link's
/// largest output. One sample MKV came out about 5% below its estimate;
/// the margin is for titles that come out above it.
pub fn title_cap(estimate: u64) -> u64 {
    estimate.saturating_add(estimate / 32).saturating_add(64 << 20).min(crate::api::MAX_OUTPUT_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playlist(number: u32, clips: &[u32]) -> TitleRequest {
        TitleRequest { source: TitleSource::Playlist { number }, clips: clips.to_vec(), max_bytes: 1 << 30 }
    }

    fn clip(number: u32) -> TitleRequest {
        TitleRequest { source: TitleSource::Clip { number }, clips: vec![number], max_bytes: 1 << 30 }
    }

    fn scanned(index: u32, source: ScannedSource, clips: Option<&[u32]>) -> ScannedTitle {
        ScannedTitle { index, source, clips: clips.map(<[u32]>::to_vec), duration_ms: None, chapters: None, bytes: None, named: true }
    }

    fn pl(number: u32, part: Option<u32>) -> ScannedSource {
        ScannedSource::Playlist { number, part }
    }

    /// The shape of a captured scan (synthetic numbers): one playlist cut
    /// into three titles, a playlist of six clips, clips offered alone.
    fn scan() -> Vec<ScannedTitle> {
        vec![
            scanned(0, pl(8, None), Some(&[7, 8, 9, 19, 10])),
            scanned(1, pl(8, Some(1)), Some(&[20, 22])),
            scanned(2, pl(8, Some(3)), Some(&[24, 25, 26])),
            scanned(5, pl(1, None), Some(&[13, 14, 15, 16, 17, 18])),
            scanned(6, ScannedSource::Clip { number: 4 }, Some(&[4])),
            scanned(10, ScannedSource::Clip { number: 23 }, Some(&[23])),
        ]
    }

    #[test]
    fn a_request_maps_by_source_and_exact_clips() {
        let got = map(&[playlist(1, &[13, 14, 15, 16, 17, 18]), playlist(8, &[24, 25, 26]), playlist(8, &[7, 8, 9, 19, 10]), clip(23)], &scan());
        assert_eq!(got, [Ok(5), Ok(2), Ok(0), Ok(10)]);
    }

    #[test]
    fn every_refusal_has_its_reason() {
        let s = scan();
        // The whole cut playlist: MakeMKV offers no title of those clips.
        let whole: Vec<u32> = (7..=29).collect();
        assert_eq!(map(&[playlist(8, &whole)], &s), [Err(TitleUnmapped::ClipsDiffer)]);
        // Clips in another order are other clips.
        assert_eq!(map(&[playlist(1, &[18, 17, 16, 15, 14, 13])], &s), [Err(TitleUnmapped::ClipsDiffer)]);
        // No title from the playlist at all.
        assert_eq!(map(&[playlist(2, &[1])], &s), [Err(TitleUnmapped::NotListed)]);
        // An item of the six-clip playlist: its clip is not a title alone.
        assert_eq!(map(&[clip(15)], &s), [Err(TitleUnmapped::ClipNotOffered)]);
        // Listed twice with the same clips.
        let mut twice = s.clone();
        twice.push(scanned(11, pl(1, Some(2)), Some(&[13, 14, 15, 16, 17, 18])));
        assert_eq!(map(&[playlist(1, &[13, 14, 15, 16, 17, 18])], &twice), [Err(TitleUnmapped::ListedMoreThanOnce)]);
        // A segment map that could not be read, with or without a match.
        let mut unknown = s.clone();
        unknown.push(scanned(12, pl(1, Some(5)), None));
        assert_eq!(map(&[playlist(1, &[13, 14, 15, 16, 17, 18])], &unknown), [Err(TitleUnmapped::ClipsUnknown)]);
        assert_eq!(map(&[playlist(3, &[1])], &[scanned(0, pl(3, None), None)]), [Err(TitleUnmapped::ClipsUnknown)]);
        // No output name.
        let mut unnamed = s.clone();
        unnamed[3].named = false;
        assert_eq!(map(&[playlist(1, &[13, 14, 15, 16, 17, 18])], &unnamed), [Err(TitleUnmapped::OutputUnnamed)]);
        // A request of a source this build does not know.
        assert_eq!(map(&[TitleRequest { source: TitleSource::Unknown, clips: vec![1], max_bytes: 1 }], &s), [Err(TitleUnmapped::NotListed)]);
    }

    #[test]
    fn a_clip_offered_alone_maps_either_way_round() {
        // Where MakeMKV does offer a play item's clip as its own title.
        let s = vec![scanned(0, pl(1, None), Some(&[13, 14])), scanned(1, ScannedSource::Clip { number: 14 }, Some(&[14]))];
        assert_eq!(map(&[clip(14), clip(13), playlist(1, &[13, 14])], &s), [Ok(1), Err(TitleUnmapped::ClipNotOffered), Ok(0)]);
    }

    /// A DVD's titles go by the disc's own numbers, whatever place MakeMKV
    /// lists them in, and never by a playlist's or clip's of that number.
    #[test]
    fn a_dvd_title_maps_by_its_number_and_cells() {
        let dvd = |number, cells: &[u32]| TitleRequest { source: TitleSource::Title { number }, clips: cells.to_vec(), max_bytes: 1 << 30 };
        let s = vec![
            scanned(0, ScannedSource::Title { number: 1 }, Some(&[1, 2, 3])),
            scanned(1, ScannedSource::Title { number: 4 }, Some(&[1])),
            scanned(2, pl(2, None), Some(&[1])),
        ];
        assert_eq!(
            map(&[dvd(4, &[1]), dvd(1, &[1, 2, 3]), dvd(1, &[1, 2]), dvd(2, &[1])], &s),
            [Ok(1), Ok(0), Err(TitleUnmapped::ClipsDiffer), Err(TitleUnmapped::NotListed)]
        );
        for (number, within) in [(0, false), (1, true), (99, true), (100, false)] {
            let scan = TitleScan { count: 1, titles: vec![scanned(0, ScannedSource::Title { number }, None)] };
            assert_eq!(scan.validate().is_ok(), within, "{number}");
        }
        assert_eq!(serde_json::to_value(ScannedSource::Title { number: 4 }).unwrap(), serde_json::json!({"kind": "title", "number": 4}));
    }

    #[test]
    fn wire_names_are_stable_and_unknowns_decode() {
        let outcomes = [
            (TitleOutcome::Done, "done"),
            (TitleOutcome::NotMapped, "not_mapped"),
            (TitleOutcome::TooLarge, "too_large"),
            (TitleOutcome::ReadError, "read_error"),
            (TitleOutcome::HashMismatch, "hash_mismatch"),
            (TitleOutcome::Failed, "failed"),
            (TitleOutcome::Skipped, "skipped"),
        ];
        for (o, w) in outcomes {
            assert_eq!(serde_json::to_value(o).unwrap(), w);
        }
        let reasons = [
            (TitleUnmapped::NotListed, "not_listed"),
            (TitleUnmapped::ClipNotOffered, "clip_not_offered"),
            (TitleUnmapped::ListedMoreThanOnce, "listed_more_than_once"),
            (TitleUnmapped::ClipsDiffer, "clips_differ"),
            (TitleUnmapped::ClipsUnknown, "clips_unknown"),
            (TitleUnmapped::OutputUnnamed, "output_unnamed"),
        ];
        for (r, w) in reasons {
            assert_eq!(serde_json::to_value(r).unwrap(), w);
        }
        assert_eq!(serde_json::from_str::<TitleOutcome>(r#""later""#).unwrap(), TitleOutcome::Unknown);
        assert_eq!(serde_json::from_str::<TitleUnmapped>(r#""later""#).unwrap(), TitleUnmapped::Unknown);
        let t = scanned(1, pl(8, Some(3)), Some(&[24, 25]));
        let json = serde_json::to_value(&t).unwrap();
        assert_eq!(json["source"], serde_json::json!({"kind": "playlist", "number": 8, "part": 3}));
        assert_eq!(serde_json::from_value::<ScannedTitle>(json).unwrap(), t);
        let later: ScannedTitle = serde_json::from_str(r#"{"index":1,"source":{"kind":"later"},"named":true}"#).unwrap();
        assert_eq!(later.source, ScannedSource::Unknown);
    }

    #[test]
    fn scans_and_results_are_bounded() {
        let ok = TitleScan { count: 6, titles: scan() };
        assert!(ok.validate().is_ok());
        let mut many = ok.clone();
        many.titles = (0..=MAX_SCANNED_TITLES as u32).map(|i| scanned(i, pl(i % 1000, None), Some(&[1]))).collect();
        assert!(many.validate().is_err());
        let mut repeated = ok.clone();
        repeated.titles[1].index = 0;
        assert!(repeated.validate().is_err());
        let mut long = ok.clone();
        long.titles[0].clips = Some(vec![1; MAX_TITLE_CLIPS + 1]);
        assert!(long.validate().is_err());
        let mut total = ok.clone();
        total.titles = (0..80).map(|i| scanned(i, pl(i, None), Some(&[1; 900]))).collect();
        assert!(total.validate().is_err(), "past the clip total");
        let mut empty = ok.clone();
        empty.titles[0].clips = Some(Vec::new());
        assert!(empty.validate().is_err());
        let mut big = ok;
        big.titles[0].source = pl(100_000, None);
        assert!(big.validate().is_err());

        let done = |index| TitleResult { index, outcome: TitleOutcome::Done, unmapped: None, bytes: Some(1), makemkv_title: Some(0), cause: None };
        assert!(validate_results(&[done(0), done(1)]).is_ok());
        assert!(validate_results(&[done(0), done(0)]).is_err());
        let past = ReadCause { title: Some(MAX_READ_TITLES as u32), ..ReadCause::new(crate::read_cause::ReadCauseKind::ReaderExited) };
        assert!(validate_results(&[TitleResult { outcome: TitleOutcome::Failed, cause: Some(past), ..done(0) }]).is_err(), "a cause past its bounds");
        assert!(validate_results(&[done(MAX_READ_TITLES as u32)]).is_err());
        let unmapped = TitleResult { index: 0, outcome: TitleOutcome::NotMapped, unmapped: None, bytes: None, makemkv_title: None, cause: None };
        assert!(validate_results(&[unmapped.clone()]).is_err(), "not mapped needs a reason");
        assert!(validate_results(&[TitleResult { unmapped: Some(TitleUnmapped::NotListed), ..unmapped }]).is_ok());
        assert!(validate_results(&[TitleResult { unmapped: Some(TitleUnmapped::NotListed), ..done(0) }]).is_err());
    }

    #[test]
    fn the_cap_leaves_room_and_stays_in_bounds() {
        assert_eq!(scryer_transcode_command::MAX_TITLE_READ_BYTES, crate::api::MAX_OUTPUT_BYTES);
        assert_eq!(title_cap(0), 64 << 20);
        assert_eq!(title_cap(32 << 30), (33 << 30) + (64 << 20));
        assert_eq!(title_cap(u64::MAX), crate::api::MAX_OUTPUT_BYTES);
    }
}
