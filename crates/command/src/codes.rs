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

/// An Opus track of seven channels. ffmpeg's libopus wrapper (8.1 and 9.1)
/// puts three of a 6.1 layout's channels in the wrong place: the centre
/// plays from the left side, the back centre from the centre and the left
/// side from the back centre. Six channels (the back centre split into
/// the two back channels) or eight are written correctly.
pub const OPUS_CHANNELS: &str = "GUARD_OPUS_CHANNELS";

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
    OPUS_CHANNELS,
];

/// A refused pass: one of this module's codes and a sentence for people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: &'static str,
    pub detail: String,
    /// With [`FILTER`]: the filter the build does not list.
    pub filter: Option<String>,
    /// With [`STREAM_ID`], [`SUBTITLE`] and [`TITLE`]: the source stream as
    /// the pass names it (its id when the pass gives one, else its index).
    pub stream: Option<u32>,
}

impl Refusal {
    pub fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Refusal { code, detail: detail.into(), filter: None, stream: None }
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
