//! A pass as the core asks for it: typed fields only. Nothing here is an
//! ffmpeg option name, expression or free text; the translator writes all
//! of that. Every enum a newer core may extend has an `Unknown` variant, so
//! an older worker decodes the pass and refuses it with a code instead of
//! failing the push.

use serde::{Deserialize, Serialize};

use crate::codes::{self, Refusal, no};

/// The container formats a pass may pin its input to (`-f`), by ffmpeg's
/// demuxer names. Pinned, so ffmpeg never probes the source into a
/// demuxer that opens other files or devices.
pub const SOURCE_FORMATS: &[&str] = &["matroska", "mov", "mpegts", "avi", "flv", "asf", "ogg", "mxf", "mpeg"];

/// Segments a job may have: the link's upload routes name segment numbers
/// below this.
pub const MAX_SEGMENTS: u32 = 1 << 20;
/// Every time (trim, key frame, cut) stays below this many microseconds:
/// 999998 s, under the one-segment-to-the-end cut of 999999 s.
pub const MAX_TIME_US: u64 = 999_998_000_000;
/// What libopus takes: channels and bit rate (bits per second).
pub const OPUS_CHANNELS: std::ops::RangeInclusive<u8> = 1..=8;
pub const OPUS_BIT_RATE: std::ops::RangeInclusive<u32> = 6_000..=510_000;
/// SVT-AV1's film grain levels.
pub const MAX_FILM_GRAIN: u8 = 50;

/// Hardware families the core knows how to compose a pipeline for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HwFamily {
    Vaapi,
    Qsv,
    Nvenc,
    Videotoolbox,
    Vulkan,
    Amf,
    /// A family a newer worker knows and this build does not.
    #[serde(other)]
    Unknown,
}

impl HwFamily {
    pub const ALL: [HwFamily; 6] = [Self::Vaapi, Self::Qsv, Self::Nvenc, Self::Videotoolbox, Self::Vulkan, Self::Amf];

    /// The family of an ffmpeg hardware encoder name (`hevc_vaapi`).
    pub fn of_encoder(name: &str) -> Option<Self> {
        Some(match name.rsplit('_').next()? {
            "vaapi" => Self::Vaapi,
            "qsv" => Self::Qsv,
            "nvenc" => Self::Nvenc,
            "videotoolbox" => Self::Videotoolbox,
            "vulkan" => Self::Vulkan,
            "amf" => Self::Amf,
            _ => return None,
        })
    }
}

/// A source container, by the demuxer a pass pins its input to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceFormat {
    Matroska,
    Mov,
    Mpegts,
    Avi,
    Flv,
    Asf,
    Ogg,
    Mxf,
    Mpeg,
    #[serde(other)]
    Unknown,
}

impl SourceFormat {
    pub const ALL: [SourceFormat; 9] = [Self::Matroska, Self::Mov, Self::Mpegts, Self::Avi, Self::Flv, Self::Asf, Self::Ogg, Self::Mxf, Self::Mpeg];

    /// ffmpeg's demuxer name; None for `Unknown`.
    pub fn demuxer(self) -> Option<&'static str> {
        Self::ALL.iter().position(|f| *f == self).map(|i| SOURCE_FORMATS[i])
    }

    pub fn from_demuxer(name: &str) -> Option<Self> {
        SOURCE_FORMATS.iter().position(|f| *f == name).map(|i| Self::ALL[i])
    }
}

/// The video encoders a pass may name: AV1 and HEVC only. There is no
/// H.264 encoder here, so no pass can ask for one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoEncoder {
    SvtAv1,
    Aom,
    X265,
    Av1Vaapi,
    HevcVaapi,
    Av1Qsv,
    HevcQsv,
    Av1Nvenc,
    HevcNvenc,
    HevcVideotoolbox,
    Av1Vulkan,
    HevcVulkan,
    Av1Amf,
    HevcAmf,
    /// An encoder a newer core knows and this build does not.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    Av1,
    Hevc,
}

impl VideoEncoder {
    pub const ALL: [VideoEncoder; 14] = [
        Self::SvtAv1,
        Self::Aom,
        Self::X265,
        Self::Av1Vaapi,
        Self::HevcVaapi,
        Self::Av1Qsv,
        Self::HevcQsv,
        Self::Av1Nvenc,
        Self::HevcNvenc,
        Self::HevcVideotoolbox,
        Self::Av1Vulkan,
        Self::HevcVulkan,
        Self::Av1Amf,
        Self::HevcAmf,
    ];

    /// The hardware family; None for a software encoder (and `Unknown`).
    pub fn family(self) -> Option<HwFamily> {
        use VideoEncoder::*;
        Some(match self {
            Av1Vaapi | HevcVaapi => HwFamily::Vaapi,
            Av1Qsv | HevcQsv => HwFamily::Qsv,
            Av1Nvenc | HevcNvenc => HwFamily::Nvenc,
            HevcVideotoolbox => HwFamily::Videotoolbox,
            Av1Vulkan | HevcVulkan => HwFamily::Vulkan,
            Av1Amf | HevcAmf => HwFamily::Amf,
            SvtAv1 | Aom | X265 | Unknown => return None,
        })
    }

    pub fn is_software(self) -> bool {
        matches!(self, Self::SvtAv1 | Self::Aom | Self::X265)
    }

    pub fn codec(self) -> Option<Codec> {
        use VideoEncoder::*;
        match self {
            SvtAv1 | Aom | Av1Vaapi | Av1Qsv | Av1Nvenc | Av1Vulkan | Av1Amf => Some(Codec::Av1),
            X265 | HevcVaapi | HevcQsv | HevcNvenc | HevcVideotoolbox | HevcVulkan | HevcAmf => Some(Codec::Hevc),
            Unknown => None,
        }
    }
}

/// The whole pass: one ffmpeg reads the source once, from the seek on. An
/// encoded video goes into Matroska segments in the run's scratch; the side
/// tracks, in order, go into one Matroska stream on standard output. A video
/// that is copied, not encoded, travels as a side track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassSpec {
    pub source: Source,
    #[serde(default)]
    pub video: Option<VideoEncode>,
    #[serde(default)]
    pub tracks: Vec<SideTrack>,
    /// Copy the source's attachment streams (fonts and other files a
    /// Matroska source carries) into the side stream after the side tracks.
    /// Needs at least one side track. Pictures a demuxer exposes as attached
    /// pictures are video streams, not attachments, and are not carried by
    /// this.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub attachments: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub format: SourceFormat,
    /// Input seek (`-ss`) in centiseconds; 0 reads from the start. The
    /// source's own timestamps are always kept (`-copyts`).
    #[serde(default)]
    pub seek_cs: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoEncode {
    pub encoder: VideoEncoder,
    /// The source stream encoded, by its index among all the source's
    /// streams. None: the first video stream that is not an attached
    /// picture (cover art).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<u32>,
    #[serde(default)]
    pub decode: Decode,
    #[serde(default)]
    pub rate: Option<RateControl>,
    #[serde(default)]
    pub preset: Option<Preset>,
    #[serde(default)]
    pub tune: Option<Tune>,
    /// SVT-AV1 film grain synthesis level, 1 to [`MAX_FILM_GRAIN`].
    #[serde(default)]
    pub film_grain: Option<u8>,
    /// Most frames between key frames.
    #[serde(default)]
    pub key_interval: Option<u32>,
    #[serde(default)]
    pub colour: Option<Colour>,
    #[serde(default)]
    pub hdr: Option<Hdr>,
    /// The bit depth of the encoded picture. A worker that does not know
    /// this field ignores it and encodes at the source's depth.
    #[serde(default)]
    pub bit_depth: BitDepth,
    /// Frames before this source time (µs) are not encoded: the segments
    /// before it are already held.
    #[serde(default)]
    pub trim_us: Option<u64>,
    /// Source times (µs) forced to be key frames, rising.
    #[serde(default)]
    pub key_frames_us: Vec<u64>,
    /// Segment cut times (µs), counted from the first frame the pass
    /// writes, rising. Empty: one segment to the end.
    #[serde(default)]
    pub cuts_us: Vec<u64>,
    /// The number of the pass's first segment.
    #[serde(default)]
    pub first_segment: u32,
}

/// The bit depth of the encoded picture. Chroma subsampling is not part of
/// it: see the translator for what each encoder path does with a 4:2:2 or
/// 4:4:4 source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BitDepth {
    /// The source's own depth: the pass converts nothing.
    #[default]
    Source,
    /// 8 bits. Software encoders only, and only for a picture the pass
    /// states is SDR: `colour.transfer` is BT.709 and there is no HDR
    /// metadata. Anything else could be an HDR picture cut to 8 bits.
    Eight,
    /// 10 bits, from any source depth and with every encoder.
    Ten,
    /// A depth a newer core knows and this build does not.
    #[serde(other)]
    Unknown,
}

/// Where decoding runs. Hardware decode uses the encoder's own family, on
/// the encoder's device.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Decode {
    #[default]
    Software,
    Hardware {
        /// A device id from the worker's check-in; None lets the family pick
        /// its default device.
        #[serde(default)]
        device: Option<String>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RateControl {
    /// Constant rate factor (software encoders): x265 0..=51, SVT-AV1 and
    /// libaom 0..=63.
    Crf { value: u8 },
    /// NVENC constant quality, 0..=63.
    Cq { value: u8 },
    /// Target bit rate, bits per second.
    Bitrate { bits_per_second: u32 },
    #[serde(other)]
    Unknown,
}

/// A speed preset in the encoder's own scale; each kind fits one encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Preset {
    /// SVT-AV1 preset, 0 (slowest) to 13.
    SvtAv1 {
        level: u8,
    },
    /// libaom `cpu-used`, 0 (slowest) to 8.
    Aom {
        cpu_used: u8,
    },
    X265 {
        speed: X265Speed,
    },
    /// NVENC `p1` (fastest) to `p7`.
    Nvenc {
        level: u8,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum X265Speed {
    Ultrafast,
    Superfast,
    Veryfast,
    Faster,
    Fast,
    Medium,
    Slow,
    Slower,
    Veryslow,
    Placebo,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Tune {
    SvtAv1 {
        metric: SvtAv1Tune,
    },
    X265 {
        tune: X265Tune,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SvtAv1Tune {
    VisualQuality,
    Psnr,
    Ssim,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum X265Tune {
    Psnr,
    Ssim,
    Grain,
    Fastdecode,
    Zerolatency,
    Animation,
    #[serde(other)]
    Unknown,
}

/// Colour description written into the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Colour {
    #[serde(default)]
    pub primaries: Option<Primaries>,
    #[serde(default)]
    pub transfer: Option<Transfer>,
    #[serde(default)]
    pub matrix: Option<Matrix>,
    #[serde(default)]
    pub range: Option<Range>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Primaries {
    Bt709,
    Bt2020,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transfer {
    Bt709,
    /// PQ.
    Smpte2084,
    /// HLG.
    AribStdB67,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Matrix {
    Bt709,
    Bt2020Nc,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Range {
    /// Limited.
    Tv,
    /// Full.
    Pc,
    #[serde(other)]
    Unknown,
}

/// HDR10 static metadata (software encoders only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Hdr {
    #[serde(default)]
    pub mastering: Option<MasteringDisplay>,
    #[serde(default)]
    pub content_light: Option<ContentLight>,
}

/// Chromaticities in 1/50000, luminance in 1/10000 cd/m² (the units of the
/// HEVC and AV1 metadata).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MasteringDisplay {
    pub red: [u16; 2],
    pub green: [u16; 2],
    pub blue: [u16; 2],
    pub white: [u16; 2],
    pub max_luminance: u32,
    pub min_luminance: u32,
}

/// cd/m².
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentLight {
    pub max_cll: u16,
    pub max_fall: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SideTrack {
    /// A source stream copied as is.
    Copy {
        stream: u32,
        /// Packets before this tick of the stream's time base are left
        /// out: a restart's earlier runs already delivered them.
        #[serde(default)]
        drop_before: Option<i64>,
    },
    /// A source audio stream encoded to Opus at 48 kHz.
    Opus {
        stream: u32,
        channels: u8,
        bits_per_second: u32,
        /// Where a decoder can start after a seek; with it the first frame
        /// is placed at its true sample, without it the track starts at 0.
        #[serde(default)]
        resume: Option<ResumeGrid>,
        /// Samples before this (on the resumed timeline) are not encoded.
        #[serde(default)]
        trim_samples: Option<i64>,
        /// Encoded packets dropped first (the encoder's warm-up after a
        /// restart).
        #[serde(default)]
        preroll_packets: u32,
    },
    #[serde(other)]
    Unknown,
}

/// The resume grid of an audio stream, in samples: key packets lie at
/// `spacing*k + key_offset`, packets are `frame` samples long, and
/// `first_sample` is sample 0 of the Opus track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeGrid {
    pub spacing: i64,
    pub frame: i64,
    pub key_offset: i64,
    pub first_sample: i64,
}

/// The segment muxer and forced key frames take rising times, and a time
/// at or past the one-segment-to-the-end cut would end the last segment.
fn rising(v: &[u64], what: &str) -> Result<(), Refusal> {
    if v.windows(2).any(|w| w[0] >= w[1]) || v.last().is_some_and(|t| *t >= MAX_TIME_US) {
        return no(codes::BOUNDS, format!("{what} must rise and stay below {MAX_TIME_US} µs"));
    }
    Ok(())
}

fn params(what: &str) -> Result<(), Refusal> {
    no(codes::ENCODER_PARAMS, what.to_string())
}

impl PassSpec {
    /// What the translator cannot write correctly: kinds this worker does
    /// not know, settings the encoder does not take, contradictory fields,
    /// and values ffmpeg would read differently than the spec means. A pass
    /// that passes this translates for every dialect that has its encoder
    /// and decode path.
    pub fn validate(&self) -> Result<(), Refusal> {
        if self.source.format.demuxer().is_none() {
            return no(codes::FORMAT, "a source format this worker does not know");
        }
        if self.video.is_none() && self.tracks.is_empty() {
            return no(codes::BOUNDS, "the pass makes no output");
        }
        if self.attachments && self.tracks.is_empty() {
            return no(codes::BOUNDS, "attachments travel in the side stream, and the pass has no side tracks");
        }
        if let Some(v) = &self.video {
            v.validate()?;
        }
        for t in &self.tracks {
            t.validate()?;
        }
        Ok(())
    }
}

impl VideoEncode {
    fn validate(&self) -> Result<(), Refusal> {
        let e = self.encoder;
        if e == VideoEncoder::Unknown {
            return no(codes::ENCODER, "a video encoder this worker does not know");
        }
        match &self.decode {
            Decode::Software => {}
            Decode::Hardware { .. } => {
                if e.is_software() {
                    return params("hardware decode needs a hardware encoder");
                }
            }
            Decode::Unknown => return no(codes::SPEC, "a decode kind this worker does not know"),
        }
        match self.rate {
            None => {}
            Some(RateControl::Crf { value }) => {
                let max = match e {
                    VideoEncoder::X265 => 51,
                    VideoEncoder::SvtAv1 | VideoEncoder::Aom => 63,
                    _ => return params("a constant rate factor needs a software encoder"),
                };
                if value > max {
                    return params("the constant rate factor is out of range");
                }
            }
            Some(RateControl::Cq { value }) => {
                if e.family() != Some(HwFamily::Nvenc) || value > 63 {
                    return params("constant quality is NVENC's, 0 to 63");
                }
            }
            Some(RateControl::Bitrate { bits_per_second }) => {
                // ffmpeg reads 0 as "the encoder's default", not a rate.
                if bits_per_second == 0 {
                    return params("a video bit rate of 0");
                }
            }
            Some(RateControl::Unknown) => return params("a rate control this worker does not know"),
        }
        match self.preset {
            None => {}
            Some(Preset::SvtAv1 { level }) if e == VideoEncoder::SvtAv1 && level <= 13 => {}
            Some(Preset::Aom { cpu_used }) if e == VideoEncoder::Aom && cpu_used <= 8 => {}
            Some(Preset::X265 { speed }) if e == VideoEncoder::X265 && speed != X265Speed::Unknown => {}
            Some(Preset::Nvenc { level }) if e.family() == Some(HwFamily::Nvenc) && (1..=7).contains(&level) => {}
            Some(_) => return params("a preset the encoder does not take"),
        }
        match self.tune {
            None => {}
            Some(Tune::SvtAv1 { metric }) if e == VideoEncoder::SvtAv1 && metric != SvtAv1Tune::Unknown => {}
            Some(Tune::X265 { tune }) if e == VideoEncoder::X265 && tune != X265Tune::Unknown => {}
            Some(_) => return params("a tune the encoder does not take"),
        }
        if let Some(g) = self.film_grain
            && (e != VideoEncoder::SvtAv1 || g == 0 || g > MAX_FILM_GRAIN)
        {
            return params("film grain is SVT-AV1's, 1 to 50");
        }
        if let Some(c) = self.colour
            && (c.primaries == Some(Primaries::Unknown)
                || c.transfer == Some(Transfer::Unknown)
                || c.matrix == Some(Matrix::Unknown)
                || c.range == Some(Range::Unknown))
        {
            return params("a colour value this worker does not know");
        }
        if let Some(h) = self.hdr {
            if !matches!(e, VideoEncoder::SvtAv1 | VideoEncoder::X265) {
                return params("HDR metadata is set on SVT-AV1 and x265 only");
            }
            if let Some(m) = h.mastering {
                let chroma = [m.red, m.green, m.blue, m.white].iter().flatten().all(|c| *c <= 50000);
                if !chroma || m.max_luminance == 0 || m.max_luminance > 100_000_000 || m.min_luminance >= m.max_luminance {
                    return params("the mastering display is out of range");
                }
            }
        }
        match self.bit_depth {
            BitDepth::Source | BitDepth::Ten => {}
            BitDepth::Eight => {
                if !e.is_software() {
                    return no(codes::BIT_DEPTH, "8-bit output is made by software encoders only");
                }
                let sdr = self.colour.and_then(|c| c.transfer) == Some(Transfer::Bt709) && self.hdr.is_none();
                if !sdr {
                    return no(codes::BIT_DEPTH, "8-bit output needs a picture the pass states is SDR: transfer BT.709 and no HDR metadata");
                }
            }
            BitDepth::Unknown => return no(codes::BIT_DEPTH, "a bit depth this worker does not know"),
        }
        if self.trim_us.is_some_and(|t| t >= MAX_TIME_US) {
            return no(codes::BOUNDS, "the trim is past the bound");
        }
        rising(&self.key_frames_us, "key frame times")?;
        rising(&self.cuts_us, "cut times")?;
        if self.first_segment >= MAX_SEGMENTS || self.first_segment as u64 + self.cuts_us.len() as u64 >= MAX_SEGMENTS as u64 {
            return no(codes::BOUNDS, "segment numbers past the bound");
        }
        Ok(())
    }
}

impl SideTrack {
    fn validate(&self) -> Result<(), Refusal> {
        match self {
            SideTrack::Copy { .. } => {}
            SideTrack::Opus { channels, bits_per_second, resume, .. } => {
                if !OPUS_CHANNELS.contains(channels) || !OPUS_BIT_RATE.contains(bits_per_second) {
                    return params("channels or a bit rate libopus does not take");
                }
                // The snap divides by the spacing and steps by the frame.
                if resume.is_some_and(|g| g.spacing <= 0 || g.frame <= 0) {
                    return no(codes::BOUNDS, "an Opus resume grid with no spacing or frame");
                }
            }
            SideTrack::Unknown => return no(codes::SPEC, "a side track kind this worker does not know"),
        }
        Ok(())
    }
}
