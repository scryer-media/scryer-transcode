//! A transcode pass in Scryer's own terms, and its translation to ffmpeg.
//!
//! The core never speaks ffmpeg. It sends a [`PassSpec`]: typed fields for
//! the source, the video (copied, or encoded with one of a closed set of AV1
//! and HEVC encoders and typed settings) and the side tracks. No field holds
//! an ffmpeg option name, expression text or free text, except an Expert
//! profile's own arguments for its video or audio encode, which
//! [`expert::check`] bounds to that encode.
//!
//! The worker turns the spec into a command line with [`translate`]. The
//! generic translator owns the whole command: its fixed prefix, the one
//! input (the loopback, or a mapped source file), every option, the filter
//! and bitstream filter text and its escaping, the scratch names and
//! standard output as the last output.
//! Where ffmpeg releases or operating systems spell something differently,
//! the translator asks the [`Dialect`] for the spelling; a dialect is the
//! base spelling plus named shims (see [`dialect`]). Supporting a new ffmpeg
//! release means adding one shim entry, never a change to the spec or to the
//! translator.
//!
//! Pure: no IO and no runtime.

pub mod codes;
pub mod compare;
pub mod dialect;
pub mod expert;
pub mod faults;
pub mod field_scan;
pub mod fields;
pub mod menu_frames;
pub mod menu_text;
pub mod progress;
pub mod release;
pub mod segments;
pub mod spec;
pub mod translate;
pub mod trial;

pub use codes::Refusal;
pub use dialect::{Dialect, Hwaccel, LogLevel, Shims};
pub use release::{FFMPEG_FLOOR, FfmpegRelease, ForkLevel, Os};
pub use spec::*;
pub use translate::{
    CLIP_AUDIO_ENCODER, CLIP_MUXER, CLIP_VIDEO_ENCODER, Codecs, Command, CompareCommands, DEINTERLACE_FILTERS, FIELD_SCAN_FILTERS, FIELD_SCAN_MUXER,
    FILM_RATE_FILTERS, FieldRead, Filters, INVERSE_TELECINE_FILTERS, Input, MAX_PRESENCE_LOG, MENU_FRAME_FILTERS, MENU_TEXT_FILTERS, NVENC_QUALITY,
    PREVIEW_CLIP_FILE, PassContext, SEGMENT_LIST, SEGMENT_PATTERN, SHOWN_SOURCE, STDOUT, STILL_ENCODER, STILL_FILTERS, STILL_MUXERS, STILL_PART_ENCODER,
    STILL_PART_MUXER, STILL_PATTERN, STILL_RUN_GAP_US, STILL_RUN_LATE_US, STILL_RUN_PREROLL_US, STILL_RUN_WIDE_PREROLL_US, STILL_SAMPLE_TAIL_US, Written,
    check_scratch_name, constant_quality_args, keep_present, needs_presence, present_streams, still_file, still_layout, still_part_file, still_run_landed_late,
    still_runs, translate, translate_compare, translate_field_scan, translate_menu_text, translate_presence, translate_preview, translate_preview_retries,
    translate_sample, translate_trial,
};
pub use trial::{TrialEnd, TrialSpec};
