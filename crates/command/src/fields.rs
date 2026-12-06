//! The pass fields a worker reads, by name.
//!
//! A worker that does not know a field ignores it, because unknown JSON
//! fields are skipped: an older worker handed a pass with `bit_depth: ten`
//! encodes at the source's depth and says nothing. So the worker names, in
//! its check-in, every field below that this build reads, and the core
//! sends a pass that sets one of them only to a worker that names it. A
//! worker that names none reads none of them.
//!
//! Every field added to [`crate::spec`] after the first release joins this
//! list. A released name is never renamed or reused.

use crate::spec::{BitDepth, PassSpec};

/// `VideoEncode.bit_depth` other than `source`.
pub const BIT_DEPTH: &str = "bit_depth";
/// `PassSpec.attachments`.
pub const ATTACHMENTS: &str = "attachments";
/// `VideoEncode.stream`: the video stream the pass encodes, by index.
pub const VIDEO_STREAM: &str = "video_stream";

/// Every field this build reads.
pub const ALL: &[&str] = &[BIT_DEPTH, ATTACHMENTS, VIDEO_STREAM];

/// Longest field name; the check-in bounds what it carries by this.
pub const MAX_NAME: usize = 64;

impl PassSpec {
    /// The listed fields this pass sets: a worker must name each of them
    /// before the core gives it the pass.
    pub fn fields_used(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if let Some(v) = &self.video {
            if v.bit_depth != BitDepth::Source {
                out.push(BIT_DEPTH);
            }
            if v.stream.is_some() {
                out.push(VIDEO_STREAM);
            }
        }
        if self.attachments {
            out.push(ATTACHMENTS);
        }
        out
    }

    /// The fields this pass sets that `read` (a worker's check-in list)
    /// does not name.
    pub fn fields_unread<S: AsRef<str>>(&self, read: &[S]) -> Vec<&'static str> {
        self.fields_used().into_iter().filter(|f| !read.iter().any(|r| r.as_ref() == *f)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::*;

    #[test]
    fn names_are_distinct_short_snake_case() {
        let mut all = ALL.to_vec();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), ALL.len());
        assert!(ALL.iter().all(|f| !f.is_empty() && f.len() <= MAX_NAME && f.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')));
    }

    #[test]
    fn a_pass_names_the_fields_it_sets_and_a_worker_without_the_list_reads_none() {
        let mut p = PassSpec {
            source: Source { format: SourceFormat::Matroska, seek_cs: 0 },
            video: None,
            tracks: vec![SideTrack::Copy { stream: 1, drop_before: None }],
            attachments: false,
        };
        assert!(p.fields_used().is_empty());
        p.attachments = true;
        assert_eq!(p.fields_unread::<&str>(&[]), vec![ATTACHMENTS]);
        assert!(p.fields_unread(ALL).is_empty());
    }
}
