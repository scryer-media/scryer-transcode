//! Stills of a disc's titles, made ahead of its read by the pass that fetches
//! its menu (`disc_menu_clips`): a few frames spread through each title, read
//! from the disc itself, so a person can tell the titles apart before the
//! long read.
//!
//! The core asks for them with `early_previews` in the pass
//! ([`Push::Pass`](crate::messages::Push::Pass)), and only of a worker whose
//! check-in sets [`Optical::early_previews`](crate::checkin::Optical). They
//! come after the menu's pages, and whether or not the disc has a menu that
//! could be drawn. Each still is an upload of its own
//! ([`Target::EarlyPreview`](crate::api::Target::EarlyPreview)), numbered in
//! the order they are made, and is good as soon as it arrives: the pass's
//! report comes after the last. A pass that is stopped for a read leaves what
//! it sent, and what came of the rest is in
//! [`PassReport::early_previews`](crate::messages::PassReport::early_previews).
//! It never decides how the pass ends.
//!
//! # The frame
//!
//! | bytes | what |
//! |---|---|
//! | 4 | the JSON's length, a big-endian u32, at most [`MAX_FACTS_BYTES`] |
//! | that many | the JSON of [`PreviewFacts`] |
//! | the rest | the still: one AVIF image, at most [`MAX_STILL_BYTES`] |
//!
//! The still is not decoded here, only its first box is looked at, so a
//! receiver treats it as untrusted.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// The most titles sampled on one disc: more episodes and extras than anyone
/// tells apart by their pictures, on the discs that have hundreds of titles.
pub const MAX_TITLES: usize = 30;
/// The most stills of one title: enough to know an episode by, few enough
/// that a title takes seconds.
pub const MAX_SAMPLES: usize = 6;
/// The most stills of one pass.
pub const MAX_PREVIEWS: usize = MAX_TITLES * MAX_SAMPLES;
/// How wide a still is, in pixels: as wide as a sheet shows one.
pub const STILL_WIDTH: u32 = 480;
/// The most one still may come to. One this wide is some tens of kilobytes.
pub const MAX_STILL_BYTES: u64 = 512 << 10;
/// The most the JSON of one still's facts may come to.
pub const MAX_FACTS_BYTES: usize = 4 << 10;
/// The most one frame may come to.
pub const MAX_FRAME_BYTES: u64 = 4 + MAX_FACTS_BYTES as u64 + MAX_STILL_BYTES;
/// The most the frames of one pass may come to.
pub const MAX_PREVIEWS_BYTES: u64 = MAX_PREVIEWS as u64 * MAX_FRAME_BYTES;
/// How long a worker works on a disc's early previews at most, from opening
/// the disc to the last upload: [`MAX_PREVIEWS`] at five seconds each. A core
/// that asks for them gives the pass this beside
/// [`MENU_BOUND`](crate::menu_clips::MENU_BOUND).
pub const PREVIEWS_BOUND: Duration = Duration::from_secs(15 * 60);

/// What one still shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PreviewFacts {
    /// The title: a Blu-ray's playlist number, a DVD's title number.
    pub title: u32,
    /// Which part of it, counted from 1, where a playlist of several episodes
    /// is offered in parts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<u32>,
    /// Which of the title's stills this is, counted from 0 in the order they
    /// lie in it.
    pub sample: u32,
    /// How many the title was given; some may be missing.
    pub samples: u32,
    /// Where in the title (or the part) it was asked for. The frame is the
    /// first that could be shown from there, so it may lie a little to
    /// either side.
    pub at_ms: u64,
    /// How long the title (or the part) is.
    pub length_ms: u64,
    /// The chapter the place was picked in, counted from 1: it lies a little
    /// way into it, or at its start from a worker older than that. `None`
    /// where the place was not taken from a chapter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chapter: Option<u32>,
}

impl PreviewFacts {
    pub fn is_valid(&self) -> bool {
        self.sample < self.samples && self.samples as usize <= MAX_SAMPLES && self.at_ms <= self.length_ms && self.part != Some(0) && self.chapter != Some(0)
    }
}

/// One still and what it shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarlyPreview {
    pub facts: PreviewFacts,
    /// One AVIF image.
    pub still: Vec<u8>,
}

/// Why a frame is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EarlyPreviewError {
    FrameTooLong,
    Truncated,
    FactsTooLong,
    FactsMalformed,
    FactsInvalid,
    StillTooLong,
    NotAvif,
}

impl std::fmt::Display for EarlyPreviewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::FrameTooLong => "the frame is too long",
            Self::Truncated => "the frame ends early",
            Self::FactsTooLong => "the facts are too long",
            Self::FactsMalformed => "the facts are malformed",
            Self::FactsInvalid => "the facts are out of their bounds",
            Self::StillTooLong => "the still is too long",
            Self::NotAvif => "the still is no AVIF image",
        })
    }
}

impl std::error::Error for EarlyPreviewError {}

/// Whether `file` starts as an AVIF image does: with a file type box that
/// names the brand. The box is read within its own length and 256 bytes.
fn is_avif(file: &[u8]) -> bool {
    let Some((length, rest)) = file.split_first_chunk::<4>() else { return false };
    let Some(brands) = (u32::from_be_bytes(*length) as usize).checked_sub(4).filter(|n| *n <= 256).and_then(|n| rest.get(..n)) else {
        return false;
    };
    let Some(brands) = brands.strip_prefix(b"ftyp") else { return false };
    // The major brand, its version, then the brands it is also good for.
    brands.as_chunks::<4>().0.iter().enumerate().any(|(at, brand)| at != 1 && brand == b"avif")
}

fn check(facts: &PreviewFacts, still: &[u8]) -> Result<(), EarlyPreviewError> {
    if !facts.is_valid() {
        return Err(EarlyPreviewError::FactsInvalid);
    }
    if still.len() as u64 > MAX_STILL_BYTES {
        return Err(EarlyPreviewError::StillTooLong);
    }
    if is_avif(still) { Ok(()) } else { Err(EarlyPreviewError::NotAvif) }
}

/// The frame of `still`. What [`decode`] refuses does not encode.
pub fn encode(facts: &PreviewFacts, still: &[u8]) -> Result<Vec<u8>, EarlyPreviewError> {
    check(facts, still)?;
    let json = serde_json::to_vec(facts).map_err(|_| EarlyPreviewError::FactsMalformed)?;
    if json.len() > MAX_FACTS_BYTES {
        return Err(EarlyPreviewError::FactsTooLong);
    }
    let length = u32::try_from(json.len()).map_err(|_| EarlyPreviewError::FactsTooLong)?;
    let mut frame = Vec::with_capacity(4 + json.len() + still.len());
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(&json);
    frame.extend_from_slice(still);
    Ok(frame)
}

/// The still in `frame` and what it shows, checked. Fields a build does not
/// know are read past.
pub fn decode(frame: &[u8]) -> Result<EarlyPreview, EarlyPreviewError> {
    if frame.len() as u64 > MAX_FRAME_BYTES {
        return Err(EarlyPreviewError::FrameTooLong);
    }
    let (length, rest) = frame.split_first_chunk::<4>().ok_or(EarlyPreviewError::Truncated)?;
    let length = u32::from_be_bytes(*length) as usize;
    if length > MAX_FACTS_BYTES {
        return Err(EarlyPreviewError::FactsTooLong);
    }
    let (json, still) = rest.split_at_checked(length).ok_or(EarlyPreviewError::Truncated)?;
    let facts: PreviewFacts = serde_json::from_slice(json).map_err(|_| EarlyPreviewError::FactsMalformed)?;
    check(&facts, still)?;
    Ok(EarlyPreview { facts, still: still.to_vec() })
}

/// Why a still, or all of them, did not come. A released code is never
/// renamed or reused.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum EarlyPreviewFault {
    /// The pass was stopped, most often for a read that wants the drive.
    Stopped,
    /// Not available on the worker's system.
    NotSupported,
    /// The worker has no MakeMKV registration, by the rule a read goes by.
    NoRegistration,
    /// MakeMKV's library is not installed beside it, or lacks a function.
    LibraryMissing,
    /// MakeMKV's library is there and the system would not load it: it is for
    /// another processor, damaged, or not signed as the system asks.
    LibraryNotLoaded,
    /// The library could not open the disc.
    DiscNotOpened,
    /// The disc's file system or its navigation could not be read.
    DiscUnreadable,
    /// The drive holds another disc by now, or none.
    DiscChanged,
    /// Something else is using the drive.
    DriveBusy,
    /// The disc's navigation names no title that plays.
    NoTitles,
    /// The disc has more titles than [`MAX_TITLES`]; those past it were left.
    TitleLimit,
    /// The title is on a DVD and scrambled: its clear bytes exist only after
    /// the read.
    Scrambled,
    /// The navigation does not say where in the title's clip the place lies.
    NoAccessPoint,
    /// The title's clip is not on the disc, or ends before the place.
    ClipNotFound,
    /// The drive could not read the clip there.
    ClipUnreadable,
    /// The library could not decrypt the clip there.
    DecryptFailed,
    /// What was read there gave no frame.
    NotDecoded,
    /// The still is longer than [`MAX_STILL_BYTES`].
    TooLarge,
    /// The worker's scratch has no room.
    NoRoom,
    /// [`PREVIEWS_BOUND`] was up.
    TimedOut,
    /// The helper process that reads the disc did not start or ended early.
    HelperFailed,
    /// The still did not reach the core.
    UploadFailed,
    /// A code a newer worker sent; never one of [`Self::ALL`].
    Unknown(String),
}

impl EarlyPreviewFault {
    /// Every fault this build knows.
    pub const ALL: &[Self] = &[
        Self::Stopped,
        Self::NotSupported,
        Self::NoRegistration,
        Self::LibraryMissing,
        Self::LibraryNotLoaded,
        Self::DiscNotOpened,
        Self::DiscUnreadable,
        Self::DiscChanged,
        Self::DriveBusy,
        Self::NoTitles,
        Self::TitleLimit,
        Self::Scrambled,
        Self::NoAccessPoint,
        Self::ClipNotFound,
        Self::ClipUnreadable,
        Self::DecryptFailed,
        Self::NotDecoded,
        Self::TooLarge,
        Self::NoRoom,
        Self::TimedOut,
        Self::HelperFailed,
        Self::UploadFailed,
    ];

    /// The stable code, as it travels on the wire.
    pub fn code(&self) -> &str {
        match self {
            Self::Stopped => "EARLY_PREVIEW_STOPPED",
            Self::NotSupported => "EARLY_PREVIEW_NOT_SUPPORTED",
            Self::NoRegistration => "EARLY_PREVIEW_NO_REGISTRATION",
            Self::LibraryMissing => "EARLY_PREVIEW_LIBRARY_MISSING",
            Self::LibraryNotLoaded => "EARLY_PREVIEW_LIBRARY_NOT_LOADED",
            Self::DiscNotOpened => "EARLY_PREVIEW_DISC_NOT_OPENED",
            Self::DiscUnreadable => "EARLY_PREVIEW_DISC_UNREADABLE",
            Self::DiscChanged => "EARLY_PREVIEW_DISC_CHANGED",
            Self::DriveBusy => "EARLY_PREVIEW_DRIVE_BUSY",
            Self::NoTitles => "EARLY_PREVIEW_NO_TITLES",
            Self::TitleLimit => "EARLY_PREVIEW_TITLE_LIMIT",
            Self::Scrambled => "EARLY_PREVIEW_SCRAMBLED",
            Self::NoAccessPoint => "EARLY_PREVIEW_NO_ACCESS_POINT",
            Self::ClipNotFound => "EARLY_PREVIEW_CLIP_NOT_FOUND",
            Self::ClipUnreadable => "EARLY_PREVIEW_CLIP_UNREADABLE",
            Self::DecryptFailed => "EARLY_PREVIEW_DECRYPT_FAILED",
            Self::NotDecoded => "EARLY_PREVIEW_NOT_DECODED",
            Self::TooLarge => "EARLY_PREVIEW_TOO_LARGE",
            Self::NoRoom => "EARLY_PREVIEW_NO_ROOM",
            Self::TimedOut => "EARLY_PREVIEW_TIMED_OUT",
            Self::HelperFailed => "EARLY_PREVIEW_HELPER_FAILED",
            Self::UploadFailed => "EARLY_PREVIEW_UPLOAD_FAILED",
            Self::Unknown(code) => code,
        }
    }
}

impl From<String> for EarlyPreviewFault {
    fn from(code: String) -> Self {
        Self::ALL.iter().find(|f| f.code() == code).cloned().unwrap_or(Self::Unknown(code))
    }
}

impl From<EarlyPreviewFault> for String {
    fn from(fault: EarlyPreviewFault) -> Self {
        fault.code().to_owned()
    }
}

/// What came of a disc's early previews. A released code is never renamed or
/// reused.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum EarlyPreviewsState {
    /// Every still of every title was sent.
    Complete,
    /// Some were sent, and are good.
    Partial,
    /// None was sent.
    Failed,
    /// A code a newer worker sent; never one of [`Self::ALL`].
    Unknown(String),
}

impl EarlyPreviewsState {
    pub const ALL: &[Self] = &[Self::Complete, Self::Partial, Self::Failed];

    /// The stable code, as it travels on the wire.
    pub fn code(&self) -> &str {
        match self {
            Self::Complete => "EARLY_PREVIEWS_COMPLETE",
            Self::Partial => "EARLY_PREVIEWS_PARTIAL",
            Self::Failed => "EARLY_PREVIEWS_FAILED",
            Self::Unknown(code) => code,
        }
    }
}

impl From<String> for EarlyPreviewsState {
    fn from(code: String) -> Self {
        Self::ALL.iter().find(|s| s.code() == code).cloned().unwrap_or(Self::Unknown(code))
    }
}

impl From<EarlyPreviewsState> for String {
    fn from(state: EarlyPreviewsState) -> Self {
        state.code().to_owned()
    }
}

/// A still that was meant to be made and did not come.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MissingPreview {
    pub title: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<u32>,
    pub sample: u32,
    pub fault: EarlyPreviewFault,
}

/// What a pass reports of a disc's early previews.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EarlyPreviewsReport {
    pub state: EarlyPreviewsState,
    /// Why not all of them came: what ended the work, or else why the first
    /// of `missing` did not. `None` when they did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<EarlyPreviewFault>,
    /// The stills sent.
    pub sent: u32,
    /// The titles, or parts of them, that were given stills.
    pub titles: u32,
    /// The stills tried that did not come. One the work ended before is not
    /// here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<MissingPreview>,
}

impl EarlyPreviewsReport {
    /// One without a still, for `cause`.
    pub fn failed(cause: EarlyPreviewFault) -> Self {
        Self { state: EarlyPreviewsState::Failed, cause: Some(cause), sent: 0, titles: 0, missing: Vec::new() }
    }

    /// What `sent` stills of `titles` titles come to, with those `missing`
    /// and what `ended` the work before all of it was done.
    pub fn of(sent: u32, titles: u32, missing: Vec<MissingPreview>, ended: Option<EarlyPreviewFault>) -> Self {
        let cause = ended.or_else(|| missing.first().map(|m| m.fault.clone())).or_else(|| (sent == 0).then_some(EarlyPreviewFault::NoTitles));
        let state = match (&cause, sent) {
            (None, _) => EarlyPreviewsState::Complete,
            (Some(_), 0) => EarlyPreviewsState::Failed,
            (Some(_), _) => EarlyPreviewsState::Partial,
        };
        Self { state, cause, sent, titles, missing }
    }

    pub fn is_valid(&self) -> bool {
        let is_code = crate::messages::is_code;
        let agrees = match self.state {
            EarlyPreviewsState::Complete => self.cause.is_none() && self.missing.is_empty() && self.sent > 0,
            EarlyPreviewsState::Partial => self.cause.is_some() && self.sent > 0,
            EarlyPreviewsState::Failed => self.cause.is_some() && self.sent == 0,
            EarlyPreviewsState::Unknown(_) => true,
        };
        agrees
            && is_code(self.state.code())
            && self.cause.as_ref().is_none_or(|c| is_code(c.code()))
            && self.titles as usize <= MAX_TITLES
            && (self.sent as usize).saturating_add(self.missing.len()) <= MAX_PREVIEWS
            && self.missing.iter().all(|m| is_code(m.fault.code()) && (m.sample as usize) < MAX_SAMPLES && m.part != Some(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn avif() -> Vec<u8> {
        let mut file = 24u32.to_be_bytes().to_vec();
        file.extend_from_slice(b"ftypavif\0\0\0\0mif1avif");
        file.extend_from_slice(b"and the rest");
        file
    }

    fn facts() -> PreviewFacts {
        PreviewFacts { title: 1, part: Some(2), sample: 0, samples: 6, at_ms: 60_000, length_ms: 1_400_000, chapter: Some(3) }
    }

    #[test]
    fn a_still_comes_back_as_it_was_sent() {
        for facts in [facts(), PreviewFacts { part: None, chapter: None, ..facts() }] {
            let frame = encode(&facts, &avif()).unwrap();
            assert_eq!(decode(&frame).unwrap(), EarlyPreview { facts, still: avif() });
        }
    }

    /// A field of a newer worker is read past.
    #[test]
    fn a_newer_fact_is_read_past() {
        let mut json = serde_json::to_value(facts()).unwrap();
        json["later"] = "x".into();
        let json = serde_json::to_vec(&json).unwrap();
        let frame = [&(json.len() as u32).to_be_bytes()[..], &json, &avif()].concat();
        assert_eq!(decode(&frame).unwrap().facts, facts());
    }

    #[test]
    fn a_frame_out_of_its_bounds_is_refused_by_both_ends() {
        let long = [avif(), vec![0; MAX_STILL_BYTES as usize]].concat();
        for (facts, still, error) in [
            (PreviewFacts { sample: 6, ..facts() }, avif(), EarlyPreviewError::FactsInvalid),
            (PreviewFacts { samples: 7, ..facts() }, avif(), EarlyPreviewError::FactsInvalid),
            (PreviewFacts { at_ms: 1_400_001, ..facts() }, avif(), EarlyPreviewError::FactsInvalid),
            (PreviewFacts { part: Some(0), ..facts() }, avif(), EarlyPreviewError::FactsInvalid),
            (PreviewFacts { chapter: Some(0), ..facts() }, avif(), EarlyPreviewError::FactsInvalid),
            (facts(), long, EarlyPreviewError::StillTooLong),
            (facts(), b"RIFF\0\0\0\0WEBP".to_vec(), EarlyPreviewError::NotAvif),
            (facts(), vec![], EarlyPreviewError::NotAvif),
        ] {
            assert_eq!(encode(&facts, &still), Err(error));
            let json = serde_json::to_vec(&facts).unwrap();
            let frame = [&(json.len() as u32).to_be_bytes()[..], &json, &still].concat();
            assert_eq!(decode(&frame), Err(error));
        }
        let frame = encode(&facts(), &avif()).unwrap();
        for end in [0, 3, 10] {
            assert_eq!(decode(&frame[..end]), Err(EarlyPreviewError::Truncated), "{end}");
        }
        assert_eq!(decode(&u32::MAX.to_be_bytes()), Err(EarlyPreviewError::FactsTooLong));
        assert_eq!(decode(b"\0\0\0\x02[]"), Err(EarlyPreviewError::FactsMalformed));
        assert_eq!(decode(&vec![0; MAX_FRAME_BYTES as usize + 1]), Err(EarlyPreviewError::FrameTooLong));
    }

    #[test]
    fn every_code_is_its_own_and_comes_back_from_it() {
        let mut codes = std::collections::HashSet::new();
        for fault in EarlyPreviewFault::ALL {
            assert!(codes.insert(fault.code()) && fault.code().starts_with("EARLY_PREVIEW_") && crate::messages::is_code(fault.code()));
            assert_eq!(&EarlyPreviewFault::from(fault.code().to_owned()), fault);
        }
        for state in EarlyPreviewsState::ALL {
            assert!(codes.insert(state.code()) && state.code().starts_with("EARLY_PREVIEWS_") && crate::messages::is_code(state.code()));
            assert_eq!(&EarlyPreviewsState::from(state.code().to_owned()), state);
        }
        let newer = EarlyPreviewFault::from("EARLY_PREVIEW_LATER".to_owned());
        assert_eq!(newer, EarlyPreviewFault::Unknown("EARLY_PREVIEW_LATER".into()));
        assert_eq!(serde_json::to_string(&newer).unwrap(), "\"EARLY_PREVIEW_LATER\"");
        let newer = EarlyPreviewsState::from("EARLY_PREVIEWS_LATER".to_owned());
        assert_eq!(newer, EarlyPreviewsState::Unknown("EARLY_PREVIEWS_LATER".into()));
        assert_eq!(serde_json::to_string(&newer).unwrap(), "\"EARLY_PREVIEWS_LATER\"");
    }

    #[test]
    fn a_reports_state_follows_from_what_came() {
        let missing = |fault| vec![MissingPreview { title: 1, part: None, sample: 2, fault }];
        let of = |sent, missing, ended| {
            let report = EarlyPreviewsReport::of(sent, 1, missing, ended);
            assert!(report.is_valid(), "{report:?}");
            (report.state, report.cause)
        };
        use EarlyPreviewFault::{ClipUnreadable, NoTitles, Stopped};
        assert_eq!(of(6, vec![], None), (EarlyPreviewsState::Complete, None));
        assert_eq!(of(5, missing(ClipUnreadable), None), (EarlyPreviewsState::Partial, Some(ClipUnreadable)));
        assert_eq!(of(5, missing(ClipUnreadable), Some(Stopped)), (EarlyPreviewsState::Partial, Some(Stopped)));
        assert_eq!(of(0, missing(ClipUnreadable), None), (EarlyPreviewsState::Failed, Some(ClipUnreadable)));
        assert_eq!(of(0, vec![], None), (EarlyPreviewsState::Failed, Some(NoTitles)));
        assert!(EarlyPreviewsReport::failed(Stopped).is_valid());
    }

    /// The most a pass can send: 180 stills, 91 MB, in a quarter of an hour.
    #[test]
    fn the_bounds_are_these() {
        assert_eq!((MAX_PREVIEWS, MAX_PREVIEWS_BYTES, PREVIEWS_BOUND.as_secs()), (180, 95_109_840, 900));
    }
}
