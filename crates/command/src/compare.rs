//! A comparison of a profile's encode with its source: a stretch of the
//! source's video copied as it is into one MP4 file, and that copy encoded
//! with the pass's video into another, so both start on the same frame. A
//! browser plays the two side by side.
//!
//! The copy starts on the source's key frame at or before the pass's seek
//! and runs [`PassSpec::length_us`](crate::PassSpec::length_us); the encode
//! reads the copy, not the source, so it sees exactly the frames the copy
//! shows. Both are MP4 working files, not library outputs.

use serde::{Deserialize, Serialize};

/// The longest stretch a comparison copies, in microseconds.
pub const MAX_COMPARE_US: u64 = 60_000_000;
/// The longest a core lets a comparison run before it cancels the job: a
/// software AV1 encode of a minute of 4K at a slow preset can take many
/// minutes. The worker runs each ffmpeg as it runs a pass's, bounded by
/// the stall limit.
pub const COMPARE_WALL_SECONDS: u64 = 1200;
/// The copy's file name in the pass's folder.
pub const COMPARE_SOURCE_FILE: &str = "source.mp4";
/// The encode's file name in the pass's folder.
pub const COMPARE_ENCODE_FILE: &str = "encode.mp4";

/// The source video's codec, which the copy's MP4 tag follows. Only codecs
/// a browser plays are taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompareCodec {
    H264,
    Hevc,
    Av1,
    Vp9,
    /// A codec a newer core knows and this build does not.
    #[serde(other)]
    Unknown,
}

/// What a comparison pass knows of its source beyond the pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Compare {
    pub source_codec: CompareCodec,
}
