//! Why ffmpeg stopped a pass, for a stop the next run of the same pass on
//! the same source would hit again. The dialect reads these from ffmpeg's
//! log, in one place ([`crate::Dialect::fault`]); nothing else reads that
//! text. A released code is never renamed or reused.

/// x265 would not open: the pass writes Dolby Vision profile 8.1, which
/// x265 writes only with a mastering display, and the source's first frame
/// carries none.
pub const DOLBY_VISION_NEEDS_MASTERING_DISPLAY: &str = "FFMPEG_DOLBY_VISION_NEEDS_MASTERING_DISPLAY";

/// ffmpeg could not seek its input to where the pass starts. It goes on
/// from wherever the input is, so what it writes would start at the wrong
/// time; the pass fails instead.
pub const INPUT_SEEK_FAILED: &str = "FFMPEG_INPUT_SEEK_FAILED";

/// A stills run's seek landed past the first time it was to keep, twice:
/// once with the run's usual pre-roll and once with the wider one. The
/// frames before the landing were never decoded, so the still it would
/// keep is not the one asked for; the pass fails instead. The worker reads
/// this from the run's progress, not from ffmpeg's log.
pub const INPUT_SEEK_LANDED_LATE: &str = "FFMPEG_INPUT_SEEK_LANDED_LATE";

pub const ALL: &[&str] = &[DOLBY_VISION_NEEDS_MASTERING_DISPLAY, INPUT_SEEK_FAILED, INPUT_SEEK_LANDED_LATE];

#[cfg(test)]
mod tests {
    #[test]
    fn codes_are_distinct_and_prefixed() {
        let mut all = super::ALL.to_vec();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), super::ALL.len());
        assert!(super::ALL.iter().all(|c| c.starts_with("FFMPEG_")));
    }
}
