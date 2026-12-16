//! Why ffmpeg stopped a pass, for a stop the next run of the same pass on
//! the same source would hit again. The dialect reads these from ffmpeg's
//! log, in one place ([`crate::Dialect::fault`]); nothing else reads that
//! text. A released code is never renamed or reused.

/// x265 would not open: the pass writes Dolby Vision profile 8.1, which
/// x265 writes only with a mastering display, and the source's first frame
/// carries none.
pub const DOLBY_VISION_NEEDS_MASTERING_DISPLAY: &str = "FFMPEG_DOLBY_VISION_NEEDS_MASTERING_DISPLAY";

pub const ALL: &[&str] = &[DOLBY_VISION_NEEDS_MASTERING_DISPLAY];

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
