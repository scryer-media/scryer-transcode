//! Reading what a pass's segment muxer writes: the segment list
//! ([`crate::SEGMENT_LIST`], csv) and the segment file names
//! ([`crate::SEGMENT_PATTERN`]).

use crate::spec::MAX_SEGMENTS;

/// A video segment's number from its file name (`v0003.mkv` -> 3); None for
/// a name the pattern does not make or a number past [`MAX_SEGMENTS`].
pub fn segment_index(name: &str) -> Option<u32> {
    let digits = name.strip_prefix('v')?.strip_suffix(".mkv")?;
    if digits.is_empty() || digits.len() > 10 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|n| *n < MAX_SEGMENTS)
}

/// The names on the complete lines of the segment list (`name,start,end`),
/// in order: each is a segment ffmpeg has closed. A last line without its
/// line break is still being written and is left for the next look.
pub fn closed_segments(csv: &str) -> Vec<&str> {
    let complete = match csv.rfind('\n') {
        Some(i) => &csv[..i],
        None => return vec![],
    };
    complete.lines().filter_map(|l| l.split(',').next()).filter(|n| !n.is_empty()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_names_and_lists() {
        assert_eq!(segment_index("v0003.mkv"), Some(3));
        assert_eq!(segment_index("v.mkv"), None);
        assert_eq!(segment_index("x0003.mkv"), None);
        assert_eq!(segment_index("v99999999999.mkv"), None);
        assert_eq!(closed_segments("v0000.mkv,0,6\nv0001.mkv,6,12\nv0002.mk"), vec!["v0000.mkv", "v0001.mkv"]);
        assert!(closed_segments("v0000.mkv,0,6").is_empty());
    }
}
