//! Parts of a Blu-ray's clips read without the rest of the disc: what the
//! chosen titles play, and nothing else (`disc_range_read`,
//! [`RangeRead`]). The clips are read from the drive and decrypted by
//! MakeMKV's own library.
//!
//! # The files of the read
//!
//! A clip is encrypted by units of [`CLIP_UNIT`](scryer_transcode_command::CLIP_UNIT)
//! bytes, and two titles may play parts of one clip that share a unit. So what
//! is read is [`RangeRead::merged`]: both ends compute it, and each entry is
//! one whole file, named everywhere by its place in that list. The files travel
//! and are kept as those of a whole-disc read are
//! ([`Target::Disc`](crate::api::Target::Disc), [`crate::chunks`],
//! [`crate::kept`]). Byte `at` of a clip lies at `at - offset` of the file that
//! holds it ([`MergedRange::position`]).
//!
//! # What the worker vouches for
//!
//! The pass's report has one [`RangeResult`] per file. A file is
//! [`RangeOutcome::VouchedByReader`] when the drive read every byte of it, the
//! library said of every unit that it decrypted it, every packet of it starts
//! as a transport stream's does, and the library was still at work after the
//! last unit. It stands as a title MakeMKV itself says it saved. Any other
//! outcome says why there is no such file: it was not kept and not sent. The
//! other files of the pass are read all the same.
//!
//! # Skew
//!
//! A worker that can do this says so in its check-in
//! ([`Optical::clip_ranges`](crate::checkin::Optical::clip_ranges)). An older
//! core passes that by and never asks. An older worker announces nothing, so
//! the core does not ask it; it would refuse the pass as one of a kind it does
//! not know.

use serde::{Deserialize, Serialize};

use scryer_transcode_command::{MAX_CLIP_RANGES, MergedRange, RangeRead, disc_stream_file};

use crate::error::{ErrorKind, LinkError};
use crate::navigation_fault::IoFault;

/// What came of one file of a range read. A released code is never renamed or
/// reused.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum RangeOutcome {
    /// Read and decrypted by MakeMKV's library in full.
    VouchedByReader,
    /// The drive could not read part of it.
    DriveReadError,
    /// The library said it could not decrypt a unit of it.
    UnitNotDecrypted,
    /// The library said it decrypted a unit, and what it gave is no transport
    /// stream.
    SyncLost,
    /// The library's own process ended while it was at work on it.
    LibraryEnded,
    /// MakeMKV's library is not installed beside it, or lacks a function.
    LibraryMissing,
    /// MakeMKV's library is there and the system would not load it: it is for
    /// another processor, damaged, or not signed as the system asks.
    LibraryNotLoaded,
    /// The library could not open the disc.
    DiscNotOpened,
    /// The drive holds another disc.
    DiscChanged,
    /// The worker has no MakeMKV registration, by the rule a read goes by.
    NoRegistration,
    /// The disc's file system has no such clip, or not of that length.
    NotOnDisc,
    /// The pass was stopped first: cancelled, or for other work.
    Stopped,
    /// It was not done within the read's time.
    TimedOut,
    /// The worker's scratch has no room for it.
    NoRoom,
    /// The worker could not write it to its scratch.
    NotWritten,
    /// The process that reads the disc did not start, or ended without saying
    /// why.
    HelperFailed,
    /// Its turn did not come: the read ended before it for another cause.
    NotReached,
    /// A code a newer worker sent; never one of [`Self::ALL`]. It vouches for
    /// nothing.
    Unknown(String),
}

impl RangeOutcome {
    /// Every outcome this build knows.
    pub const ALL: &[Self] = &[
        Self::VouchedByReader,
        Self::DriveReadError,
        Self::UnitNotDecrypted,
        Self::SyncLost,
        Self::LibraryEnded,
        Self::LibraryMissing,
        Self::LibraryNotLoaded,
        Self::DiscNotOpened,
        Self::DiscChanged,
        Self::NoRegistration,
        Self::NotOnDisc,
        Self::Stopped,
        Self::TimedOut,
        Self::NoRoom,
        Self::NotWritten,
        Self::HelperFailed,
        Self::NotReached,
    ];

    /// The stable code, as it travels on the wire.
    pub fn code(&self) -> &str {
        match self {
            Self::VouchedByReader => "RANGE_VOUCHED_BY_READER",
            Self::DriveReadError => "RANGE_DRIVE_READ_ERROR",
            Self::UnitNotDecrypted => "RANGE_UNIT_NOT_DECRYPTED",
            Self::SyncLost => "RANGE_SYNC_LOST",
            Self::LibraryEnded => "RANGE_LIBRARY_ENDED",
            Self::LibraryMissing => "RANGE_LIBRARY_MISSING",
            Self::LibraryNotLoaded => "RANGE_LIBRARY_NOT_LOADED",
            Self::DiscNotOpened => "RANGE_DISC_NOT_OPENED",
            Self::DiscChanged => "RANGE_DISC_CHANGED",
            Self::NoRegistration => "RANGE_NO_REGISTRATION",
            Self::NotOnDisc => "RANGE_NOT_ON_DISC",
            Self::Stopped => "RANGE_STOPPED",
            Self::TimedOut => "RANGE_TIMED_OUT",
            Self::NoRoom => "RANGE_NO_ROOM",
            Self::NotWritten => "RANGE_NOT_WRITTEN",
            Self::HelperFailed => "RANGE_HELPER_FAILED",
            Self::NotReached => "RANGE_NOT_REACHED",
            Self::Unknown(code) => code,
        }
    }

    pub fn vouched(&self) -> bool {
        *self == Self::VouchedByReader
    }
}

impl From<String> for RangeOutcome {
    fn from(code: String) -> Self {
        Self::ALL.iter().find(|o| o.code() == code).cloned().unwrap_or(Self::Unknown(code))
    }
}

impl From<RangeOutcome> for String {
    fn from(outcome: RangeOutcome) -> Self {
        outcome.code().to_owned()
    }
}

/// What came of one file of the read, named by its place in
/// [`RangeRead::merged`] and by what it is of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RangeResult {
    pub index: u32,
    pub path: String,
    pub offset: u64,
    pub length: u64,
    pub outcome: RangeOutcome,
    /// Where in the clip the worker was when it failed, where that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
    /// With a drive that could not read, or a scratch that could not be
    /// written: the system's error, where it gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub io: Option<IoFault>,
}

impl RangeResult {
    pub fn new(index: u32, range: &MergedRange, outcome: RangeOutcome) -> Self {
        Self { index, path: range.path.clone(), offset: range.offset, length: range.length, outcome, at: None, io: None }
    }

    /// Whether this is of `range`.
    pub fn is_of(&self, range: &MergedRange) -> bool {
        self.path == range.path && self.offset == range.offset && self.length == range.length
    }
}

/// Which files of `read` the results vouch for, in the read's order. A result
/// of another range than the read's own under that index vouches for nothing.
pub fn vouched(read: &RangeRead, results: &[RangeResult]) -> Vec<bool> {
    let files = read.merged().unwrap_or_default();
    let mut vouched = vec![false; files.len()];
    for r in results {
        let at = r.index as usize;
        if let (Some(range), Some(vouched)) = (files.get(at), vouched.get_mut(at)) {
            *vouched = r.outcome.vouched() && r.is_of(range);
        }
    }
    vouched
}

/// Check a report's range results: at most [`MAX_CLIP_RANGES`], one per file,
/// each of a clip and not empty, and no fault told of a file vouched for.
pub fn validate_results(results: &[RangeResult]) -> Result<(), LinkError> {
    let bad = || Err(LinkError::new(ErrorKind::ReportInvalid, "invalid range results"));
    if results.len() > MAX_CLIP_RANGES {
        return bad();
    }
    let mut seen = std::collections::HashSet::with_capacity(results.len());
    for r in results {
        let end = r.offset.checked_add(r.length);
        if r.index as usize >= MAX_CLIP_RANGES
            || !seen.insert(r.index)
            || !disc_stream_file(&r.path)
            || r.length == 0
            || end.is_none()
            || !crate::messages::is_code(r.outcome.code())
            || r.outcome.vouched() && (r.at.is_some() || r.io.is_some())
        {
            return bad();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::navigation_fault::IoFaultKind;
    use scryer_transcode_command::{CLIP_UNIT, ClipRange};

    fn read() -> RangeRead {
        let part = |clip: u32, start, length| ClipRange { path: format!("BDMV/STREAM/{clip:05}.m2ts"), clip_length: 100 * CLIP_UNIT, offset: start, length };
        RangeRead { ranges: vec![part(1, 0, 10), part(1, 50 * CLIP_UNIT, CLIP_UNIT), part(2, 0, 10)] }
    }

    fn results() -> Vec<RangeResult> {
        (0..).zip(read().merged().unwrap()).map(|(index, range)| RangeResult::new(index, &range, RangeOutcome::VouchedByReader)).collect()
    }

    #[test]
    fn range_outcome_codes_are_distinct_and_travel_both_ways() {
        let codes: std::collections::HashSet<&str> = RangeOutcome::ALL.iter().map(RangeOutcome::code).collect();
        assert_eq!(codes.len(), RangeOutcome::ALL.len());
        for outcome in RangeOutcome::ALL {
            assert!(outcome.code().starts_with("RANGE_") && crate::messages::is_code(outcome.code()));
            let json = serde_json::to_value(outcome).unwrap();
            assert_eq!(json, outcome.code());
            assert_eq!(serde_json::from_value::<RangeOutcome>(json).unwrap(), *outcome);
        }
        let later: RangeOutcome = serde_json::from_value("RANGE_LATER".into()).unwrap();
        assert_eq!(later, RangeOutcome::Unknown("RANGE_LATER".into()));
        assert!(!later.vouched());
        assert_eq!(serde_json::to_value(&later).unwrap(), "RANGE_LATER");
    }

    #[test]
    fn a_range_is_vouched_for_only_by_its_own_result() {
        let mut said = results();
        assert_eq!(vouched(&read(), &said), [true; 3]);
        said[0].outcome = RangeOutcome::SyncLost;
        said[1].offset += CLIP_UNIT;
        assert_eq!(vouched(&read(), &said), [false, false, true]);
        assert_eq!(vouched(&read(), &said[..2]), [false; 3]);
        said[2].outcome = RangeOutcome::Unknown("RANGE_LATER".into());
        assert_eq!(vouched(&read(), &said), [false; 3]);
    }

    #[test]
    fn range_results_are_bounded_and_one_to_a_file() {
        validate_results(&results()).unwrap();
        let bad = |change: &dyn Fn(&mut Vec<RangeResult>)| {
            let mut r = results();
            change(&mut r);
            assert_eq!(validate_results(&r).unwrap_err().kind(), ErrorKind::ReportInvalid);
        };
        bad(&|r| r[1].index = 0);
        bad(&|r| r[1].index = MAX_CLIP_RANGES as u32);
        bad(&|r| r[1].path = "../x".into());
        bad(&|r| r[1].length = 0);
        bad(&|r| r[1].offset = u64::MAX);
        bad(&|r| r[1].at = Some(1));
        bad(&|r| r[1].outcome = RangeOutcome::Unknown("not a code".into()));
        let mut failed = results();
        failed[1].outcome = RangeOutcome::DriveReadError;
        failed[1].at = Some(51 * CLIP_UNIT);
        failed[1].io = Some(IoFault { kind: IoFaultKind::DeviceError, code: Some(5) });
        validate_results(&failed).unwrap();
        assert_eq!(serde_json::from_value::<Vec<RangeResult>>(serde_json::to_value(&failed).unwrap()).unwrap(), failed);
    }
}
