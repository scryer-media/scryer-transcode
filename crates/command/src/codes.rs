//! Why a pass was refused before anything ran. A released code is never
//! renamed or reused; the sentence beside it is for people.

/// A container format other than the source formats.
pub const FORMAT: &str = "GUARD_FORMAT";
/// A scratch name that is not a plain file name in the run's folder.
pub const OUTPUT: &str = "GUARD_OUTPUT";
/// An encoder setting the chosen encoder does not take, or a value outside
/// its range.
pub const ENCODER_PARAMS: &str = "GUARD_ENCODER_PARAMS";
/// A device id this worker did not prove.
pub const DEVICE: &str = "GUARD_DEVICE";
/// Values ffmpeg would read differently than the pass means: times out of
/// order or past the last cut, segment numbers past the link's, a pass with no output.
pub const BOUNDS: &str = "GUARD_BOUNDS";
/// The worker is hardware-only and the pass encodes video in software.
pub const HARDWARE_ONLY: &str = "GUARD_HARDWARE_ONLY";
/// A video encoder this build does not know (a newer core's), or one the
/// worker's ffmpeg dialect has no name for.
pub const ENCODER: &str = "GUARD_ENCODER";
/// The worker's ffmpeg has no dialect: its release is unknown or below the
/// floor, or the worker's OS is not one a dialect covers.
pub const DIALECT: &str = "GUARD_DIALECT";
/// Hardware decode of a family the worker's ffmpeg has no decode path for on
/// this OS.
pub const HWACCEL: &str = "GUARD_HWACCEL";
/// A part of the pass this build does not know: a newer core's video mode,
/// decode kind or side track kind.
pub const SPEC: &str = "GUARD_SPEC";
/// An output bit depth the pass cannot have as asked: 8 bits from a
/// hardware encoder, 8 bits of a picture the pass does not state is SDR
/// (it could be an HDR source cut to 8 bits), or a depth this build does not
/// know.
pub const BIT_DEPTH: &str = "GUARD_BIT_DEPTH";

/// A filter the pass needs that the worker's ffmpeg does not list
/// ([`Refusal::filter`] names it).
pub const FILTER: &str = "GUARD_FILTER";

/// A stream named by its container id in a source whose demuxer gives its
/// streams no such id (Matroska, and every format but MP4/MOV and
/// MPEG-TS); [`Refusal::stream`] names the id.
pub const STREAM_ID: &str = "GUARD_STREAM_ID";

/// A subtitle the pass cannot carry as asked ([`Refusal::stream`] names
/// it): a copy of a codec Matroska does not hold, a conversion to SRT of a
/// codec ffmpeg cannot read as text, or one whose decoder or the SRT
/// encoder this ffmpeg does not list (or whose listing was not read), or a
/// codec or action this build does not know.
pub const SUBTITLE: &str = "GUARD_SUBTITLE";

/// A track title that is empty, longer than the bound or holds a control
/// character ([`Refusal::stream`] names the track's stream).
pub const TITLE: &str = "GUARD_TITLE";

/// A part of the pass only Scryer's own ffmpeg build at a fix level does
/// (see [`crate::ForkLevel`]), on a worker whose ffmpeg is not that build:
/// carried cover pictures, or HDR metadata on `hevc_videotoolbox`.
pub const FFMPEG_BUILD: &str = "GUARD_FFMPEG_BUILD";

/// A remux pass that asks for what a copy cannot do (a source other than
/// MPEG-TS, a video encode, a seek, attachments or covers, a stream not
/// named by id or named twice, a dropped packet, a subtitle conversion, an
/// audio encode other than LPCM to FLAC), or an LPCM or TrueHD track in a
/// pass that is not a remux. [`Refusal::stream`] names the stream when one
/// is at fault.
pub const REMUX: &str = "GUARD_REMUX";

/// An audio conversion whose decoder or encoder this ffmpeg does not list,
/// or whose listing was not read: LPCM to FLAC needs `pcm_bluray` and
/// `flac` ([`Refusal::stream`] names the stream).
pub const AUDIO_CODEC: &str = "GUARD_AUDIO_CODEC";

/// A video encode that must carry the source's Dolby Vision, on an encoder
/// that cannot write it: only SVT-AV1 and libaom are given it, at 10 bits,
/// and the worker's ffmpeg must list the encoder's `dolbyvision` option.
pub const DOLBY_VISION: &str = "GUARD_DOLBY_VISION";

/// An Expert profile's ffmpeg arguments that cannot be read as written
/// (an unclosed quote, an option with no value) or that reach past the
/// side's encode: an input, an output, a container format, a stream map, a
/// filter graph, a cut of the timeline, an option the pass sets itself, an
/// option read from a file, video arguments that name no encoder or copy
/// the video, or video arguments whose encoder is not the pass's
/// ([`Refusal::argument`] names the argument at fault, when one is).
pub const EXPERT_ARGUMENTS: &str = "GUARD_EXPERT_ARGUMENTS";

pub const ALL: &[&str] = &[
    FORMAT,
    OUTPUT,
    ENCODER_PARAMS,
    DEVICE,
    BOUNDS,
    HARDWARE_ONLY,
    ENCODER,
    DIALECT,
    HWACCEL,
    SPEC,
    BIT_DEPTH,
    FILTER,
    STREAM_ID,
    SUBTITLE,
    TITLE,
    FFMPEG_BUILD,
    REMUX,
    AUDIO_CODEC,
    DOLBY_VISION,
    EXPERT_ARGUMENTS,
];

/// A refused pass: one of this module's codes and a sentence for people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: &'static str,
    pub detail: String,
    /// With [`FILTER`]: the filter the build does not list.
    pub filter: Option<String>,
    /// With [`STREAM_ID`], [`SUBTITLE`], [`TITLE`], [`REMUX`] and
    /// [`AUDIO_CODEC`]: the source stream as the pass names it (its id when the pass gives one, else its index).
    pub stream: Option<u32>,
    /// With [`EXPERT_ARGUMENTS`]: the argument at fault, as written.
    pub argument: Option<String>,
}

impl Refusal {
    pub fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Refusal { code, detail: detail.into(), filter: None, stream: None, argument: None }
    }

    pub fn with_argument(mut self, argument: &str) -> Self {
        self.argument = Some(argument.to_string());
        self
    }

    pub fn with_stream(mut self, stream: u32) -> Self {
        self.stream = Some(stream);
        self
    }

    pub fn with_filter(mut self, name: &str) -> Self {
        self.filter = Some(name.to_string());
        self
    }
}

pub(crate) fn no<T>(code: &'static str, detail: impl Into<String>) -> Result<T, Refusal> {
    Err(Refusal::new(code, detail))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_distinct() {
        let mut all = ALL.to_vec();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), ALL.len());
        assert!(all.iter().all(|c| c.starts_with("GUARD_") && c.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')));
    }
}
