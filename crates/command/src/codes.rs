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
/// carried cover pictures, or HDR metadata on `hevc_videotoolbox`. Also a
/// whole pass of disc and menu work, which only that build at
/// [`crate::ForkLevel::DISC_AND_MENU_WORK`] does.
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

/// A program stream source whose video is read as a codec this ffmpeg
/// lists no decoder for, or whose decoder listing was not read: a DVD's
/// MPEG-2 video needs `mpeg2video`, its MPEG-1 video `mpeg1video`.
pub const VIDEO_DECODER: &str = "GUARD_VIDEO_DECODER";

/// A video encode that must carry the source's Dolby Vision, on an encoder
/// that cannot write it: only SVT-AV1 and libaom are given it, at 10 bits,
/// and the worker's ffmpeg must list the encoder's `dolbyvision` option.
pub const DOLBY_VISION: &str = "GUARD_DOLBY_VISION";

/// An Expert profile's ffmpeg arguments that do not fit the pass they are
/// given to: video arguments whose encoder is not the pass's, arguments
/// beside the typed settings or a hardware decode, or audio arguments with
/// no audio track to encode (or an audio track with none). The arguments'
/// own faults have the `GUARD_EXPERT_*` codes below; [`Refusal::argument`]
/// names the argument at fault, when one is.
pub const EXPERT_ARGUMENTS: &str = "GUARD_EXPERT_ARGUMENTS";
/// Expert text that cannot be read: an unclosed quote, a trailing
/// backslash, a NUL character.
pub const EXPERT_TEXT: &str = "GUARD_EXPERT_TEXT";
/// Expert arguments past the bounds of [`crate::expert`]: text longer than
/// `MAX_TEXT_BYTES`, more than `MAX_ARGUMENTS` arguments, or one longer
/// than `MAX_ARGUMENT_BYTES`.
pub const EXPERT_TOO_LONG: &str = "GUARD_EXPERT_TOO_LONG";
/// A word where an option belongs, which ffmpeg would take as one more
/// output file.
pub const EXPERT_WORD: &str = "GUARD_EXPERT_WORD";
/// An option Expert arguments may not set: one of ffmpeg's own that the
/// pass sets or that reaches past the encode, `--` or another name that
/// starts with `-`, an option read from a file (`-/name`), or an option of
/// the segment muxer.
pub const EXPERT_OPTION: &str = "GUARD_EXPERT_OPTION";
/// An option with no value after it.
pub const EXPERT_NO_VALUE: &str = "GUARD_EXPERT_NO_VALUE";
/// The encoder or the filter chain set in a spelling other than the one
/// accepted: `-c:v` and `-vf` in video arguments, `-c:a` and `-af` in audio
/// arguments. [`Refusal::accepted`] gives the accepted spelling.
pub const EXPERT_SPELLING: &str = "GUARD_EXPERT_SPELLING";
/// More than one filter chain.
pub const EXPERT_FILTERS: &str = "GUARD_EXPERT_FILTERS";
/// An option of the audio arguments that must name audio streams
/// (`-metadata:s:a`, `-keep_metadata:a`) and does not.
pub const EXPERT_STREAMS: &str = "GUARD_EXPERT_STREAMS";
/// Video arguments that name no encoder, or arguments that copy the
/// stream instead of encoding it.
pub const EXPERT_ENCODER: &str = "GUARD_EXPERT_ENCODER";

/// A comparison on an ffmpeg whose muxer listing has no `mp4`: both of a
/// comparison's files are MP4.
pub const MUXER: &str = "GUARD_MUXER";

/// A tone map the pass cannot make: a source with no HDR10 base (Dolby
/// Vision profile 5) or one this build does not know, or a tone map beside
/// HDR metadata, Dolby Vision or a colour other than BT.709. A build
/// without the filters is [`FILTER`].
pub const TONEMAP: &str = "GUARD_TONEMAP";

/// An encoder that writes SDR only (H.264) asked for more: 10 bits, HDR
/// metadata, Dolby Vision, or a PQ, HLG or BT.2020 picture with no tone
/// map.
pub const SDR_ONLY: &str = "GUARD_SDR_ONLY";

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
    VIDEO_DECODER,
    DOLBY_VISION,
    EXPERT_ARGUMENTS,
    EXPERT_TEXT,
    EXPERT_TOO_LONG,
    EXPERT_WORD,
    EXPERT_OPTION,
    EXPERT_NO_VALUE,
    EXPERT_SPELLING,
    EXPERT_FILTERS,
    EXPERT_STREAMS,
    EXPERT_ENCODER,
    MUXER,
    TONEMAP,
    SDR_ONLY,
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
    /// With [`EXPERT_ARGUMENTS`] and the `EXPERT_*` codes: the argument at
    /// fault, as written.
    pub argument: Option<String>,
    /// With [`EXPERT_SPELLING`]: the spelling the arguments must use.
    pub accepted: Option<&'static str>,
}

impl Refusal {
    pub fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Refusal { code, detail: detail.into(), filter: None, stream: None, argument: None, accepted: None }
    }

    pub fn with_argument(mut self, argument: &str) -> Self {
        self.argument = Some(argument.to_string());
        self
    }

    pub fn with_accepted(mut self, spelling: &'static str) -> Self {
        self.accepted = Some(spelling);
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
