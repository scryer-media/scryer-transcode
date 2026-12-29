//! A pass as the core asks for it: typed fields only. Nothing here is an
//! ffmpeg option name, expression or free text; the translator writes all
//! of that. Every enum a newer core may extend has an `Unknown` variant, so
//! an older worker decodes the pass and refuses it with a code instead of
//! failing the push.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::codes::{self, Refusal, no};

/// The container formats a pass may pin its input to (`-f`), by ffmpeg's
/// demuxer names. Pinned, so ffmpeg never probes the source into a
/// demuxer that opens other files or devices.
pub const SOURCE_FORMATS: &[&str] = &["matroska", "mov", "mpegts", "avi", "flv", "asf", "ogg", "mxf", "mpeg"];

/// The most tracks a remux pass may copy. Each names its own stream, and an
/// MPEG-TS source has no more ids than this; a disc's clip has a few dozen.
pub const MAX_REMUX_TRACKS: usize = 8192;

/// Segments a job may have: the link's upload routes name segment numbers
/// below this.
pub const MAX_SEGMENTS: u32 = 1 << 20;
/// Every time (trim, key frame, cut) stays below this many microseconds:
/// 999998 s, under the one-segment-to-the-end cut of 999999 s.
pub const MAX_TIME_US: u64 = 999_998_000_000;
/// The shortest cut interval a pass takes: one second.
pub const MIN_CUT_EVERY_US: u64 = 1_000_000;
/// What libopus takes: channels and bit rate (bits per second).
pub const OPUS_CHANNELS: std::ops::RangeInclusive<u8> = 1..=8;
pub const OPUS_BIT_RATE: std::ops::RangeInclusive<u32> = 6_000..=510_000;
/// SVT-AV1's film grain levels.
pub const MAX_FILM_GRAIN: u8 = 50;
/// Longest track title a pass may set, in bytes.
pub const MAX_TITLE: usize = 256;
/// Most CPU threads a pass may be given.
pub const MAX_THREADS: u16 = 1024;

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
    /// Whether a stream of this container can be named by its id
    /// (`-map 0:i:<id>`): ffmpeg's demuxer sets the id from the container
    /// (the MP4/MOV track ID, the MPEG-TS PID), and it is the id mediaprobe
    /// reports. Matroska's demuxer sets none.
    pub fn addressable_by_id(self) -> bool {
        matches!(self, Self::Mov | Self::Mpegts)
    }

    /// Whether a seek by time lands where a read from the start reaches
    /// that time. Not in an MPEG program stream: a DVD title's timestamps
    /// restart or jump where its cells meet, so the demuxer, which seeks
    /// by the stream's own clock, can land frames away from the title's
    /// playback time; read from the start, ffmpeg evens out those jumps.
    pub fn seeks_by_playback_time(self) -> bool {
        match self {
            Self::Matroska | Self::Mov | Self::Mpegts | Self::Avi | Self::Flv | Self::Asf | Self::Ogg | Self::Mxf => true,
            Self::Mpeg | Self::Unknown => false,
        }
    }

    pub const ALL: [SourceFormat; 9] = [Self::Matroska, Self::Mov, Self::Mpegts, Self::Avi, Self::Flv, Self::Asf, Self::Ogg, Self::Mxf, Self::Mpeg];

    /// ffmpeg's demuxer name; None for `Unknown`.
    pub fn demuxer(self) -> Option<&'static str> {
        Self::ALL.iter().position(|f| *f == self).map(|i| SOURCE_FORMATS[i])
    }

    pub fn from_demuxer(name: &str) -> Option<Self> {
        SOURCE_FORMATS.iter().position(|f| *f == name).map(|i| Self::ALL[i])
    }
}

/// The video encoders a pass may name: AV1, HEVC and H.264. H.264 is
/// always 8-bit 4:2:0 SDR in the High profile: a pass that names an H.264
/// encoder for an HDR picture tone maps it ([`VideoEncode::tonemap`]).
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
    X264,
    H264Vaapi,
    H264Qsv,
    H264Nvenc,
    H264Videotoolbox,
    H264Vulkan,
    H264Amf,
    /// An encoder a newer core knows and this build does not.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    Av1,
    Hevc,
    H264,
}

impl VideoEncoder {
    /// The values [`RateControl::Quality`] takes on the encoder, lowest to
    /// highest as ffmpeg's options bound them; `None` for an encoder with
    /// no such mode here. Lower is better on every encoder but
    /// VideoToolbox. AV1 over VAAPI has none: its value is an ICQ quality
    /// or a quantiser index by the driver's mode, two scales.
    pub fn quality_range(self) -> Option<std::ops::RangeInclusive<u8>> {
        match self {
            Self::Av1Qsv | Self::HevcQsv | Self::HevcVaapi | Self::H264Qsv | Self::H264Vaapi => Some(1..=51),
            Self::HevcAmf | Self::HevcVulkan | Self::H264Amf | Self::H264Vulkan => Some(0..=51),
            Self::Av1Amf | Self::Av1Vulkan => Some(0..=255),
            Self::HevcVideotoolbox | Self::H264Videotoolbox => Some(1..=100),
            _ => None,
        }
    }

    pub const ALL: [VideoEncoder; 21] = [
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
        Self::X264,
        Self::H264Vaapi,
        Self::H264Qsv,
        Self::H264Nvenc,
        Self::H264Videotoolbox,
        Self::H264Vulkan,
        Self::H264Amf,
    ];

    /// The hardware family; None for a software encoder (and `Unknown`).
    pub fn family(self) -> Option<HwFamily> {
        use VideoEncoder::*;
        Some(match self {
            Av1Vaapi | HevcVaapi | H264Vaapi => HwFamily::Vaapi,
            Av1Qsv | HevcQsv | H264Qsv => HwFamily::Qsv,
            Av1Nvenc | HevcNvenc | H264Nvenc => HwFamily::Nvenc,
            HevcVideotoolbox | H264Videotoolbox => HwFamily::Videotoolbox,
            Av1Vulkan | HevcVulkan | H264Vulkan => HwFamily::Vulkan,
            Av1Amf | HevcAmf | H264Amf => HwFamily::Amf,
            SvtAv1 | Aom | X265 | X264 | Unknown => return None,
        })
    }

    pub fn is_software(self) -> bool {
        matches!(self, Self::SvtAv1 | Self::Aom | Self::X265 | Self::X264)
    }

    pub fn codec(self) -> Option<Codec> {
        use VideoEncoder::*;
        match self {
            SvtAv1 | Aom | Av1Vaapi | Av1Qsv | Av1Nvenc | Av1Vulkan | Av1Amf => Some(Codec::Av1),
            X265 | HevcVaapi | HevcQsv | HevcNvenc | HevcVideotoolbox | HevcVulkan | HevcAmf => Some(Codec::Hevc),
            X264 | H264Vaapi | H264Qsv | H264Nvenc | H264Videotoolbox | H264Vulkan | H264Amf => Some(Codec::H264),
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
    /// Drive passes identify their input on the job grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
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
    /// Copy the source's cover pictures (the streams ffmpeg's demuxer marks
    /// as attached pictures: an MP4 `covr` picture, a Matroska attachment
    /// whose media type is an image) into the side stream after the side
    /// tracks and attachments. Needs at least one side track, and Scryer's
    /// ffmpeg build at [`crate::ForkLevel::COVER_ATTACHMENTS`] or above,
    /// which writes a PNG, JPEG, GIF or TIFF cover as a Matroska
    /// attachment; a stock ffmpeg would write it as a one-frame video
    /// track, so the translator refuses the pass there. A cover of another
    /// picture codec stays a video track even on that build: the core asks
    /// for covers only when it knows none is.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub covers: bool,
    /// How many CPU threads the pass's software work may use, 1 to
    /// [`MAX_THREADS`]: decoding, filters, and a libx265, libaom or SVT-AV1
    /// encode. SVT-AV1 is bounded by a level of parallelism, not a thread
    /// count: the count picks the level SVT-AV1 itself picks for that many
    /// cores, so its bound is approximate. None: each library's own choice
    /// for the machine. Hardware encoders take nothing from it. A worker
    /// that does not know this field ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threads: Option<u16>,
    /// What the pass is: a transcode (the default, left out of the JSON)
    /// or a remux.
    #[serde(default, skip_serializing_if = "PassKind::is_transcode")]
    pub kind: PassKind,
    /// An Expert profile's audio arguments: the ffmpeg options that encode
    /// every [`SideTrack::Audio`] track, as [`crate::expert::split`] reads
    /// them from the operator's text. They stand among the side stream's
    /// options before the pass's own per-track options, so a copied track
    /// stays a copy. [`crate::expert::check`] refuses any that reach past
    /// the encode. Empty: the pass has none, and no `Audio` track.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio_arguments: Vec<String>,
    /// The longest an Expert side's encoded output may run, in
    /// microseconds from its first frame or sample: the source's duration
    /// and a margin. The Expert video stops there (`-t` on its output) and
    /// so does each audio track the audio arguments encode (`atrim` after
    /// their filters), whatever the arguments ask, so a filter that pads
    /// without end (`tpad`, `apad`) cannot make the encode endless. Needed
    /// by every pass with Expert arguments; other passes leave it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length_us: Option<u64>,
    /// What a [`PassKind::Compare`] pass knows of its source; set on that
    /// kind only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compare: Option<crate::compare::Compare>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_read: Option<DiscRead>,
    /// The titles a [`PassKind::DiscTitleRead`] pass reads; set on that
    /// kind only. A worker that does not know the field ignores it, and
    /// refuses the kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_read: Option<TitleRead>,
    /// The parts of clips a [`PassKind::DiscRangeRead`] pass reads; set on
    /// that kind only. A worker that does not know the field ignores it, and
    /// refuses the kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_read: Option<RangeRead>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stills: Option<Stills>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_clip: Option<PreviewClip>,
    /// The pictures and page areas a [`PassKind::MenuText`] pass reads; set on that kind
    /// only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub menu_text: Option<crate::menu_text::MenuText>,
}

/// Maximum number of entries in one optical navigation listing.
pub const MAX_DISC_FILES: usize = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReaderKind {
    /// libdvdcss, which a worker has built in: DVDs only, no key file and no
    /// registration.
    DvdCss,
    FreeMkv,
    MakeMkv,
    #[serde(other)]
    Unknown,
}

/// Longest path within a disc, in bytes.
pub const MAX_DISC_PATH: usize = 255;

/// A relative path within a disc, as the worker lists it and the core
/// names it: at most [`MAX_DISC_PATH`] bytes, `/`-separated, with no empty,
/// `.` or `..` part, no part ending in a dot or a space, no part that is a
/// Windows device name, and no `\`, `:` or control character. One rule for
/// the navigation listing and for a read's file list, on every platform.
pub fn valid_disc_path(path: &str) -> bool {
    path.len() <= MAX_DISC_PATH
        && !path.contains(['\\', ':'])
        && !path.chars().any(char::is_control)
        && !path.split('/').any(|s| matches!(s, "" | "." | "..") || s.ends_with(['.', ' ']) || windows_device_name(s))
}

/// A name Windows opens as a device rather than a file: `CON`, `PRN`,
/// `AUX`, `NUL`, `CONIN$`, `CONOUT$`, or `COM`/`LPT` with one digit or a
/// superscript one, two or three, in any case, whatever follows the first
/// dot and with any spaces before it.
fn windows_device_name(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or(part).trim_end_matches(' ').to_ascii_uppercase();
    match stem.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" => true,
        _ => stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|n| matches!(n, "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")),
    }
}

/// A stream file a disc read copies: `BDMV/STREAM/<name>`, or a
/// `VIDEO_TS/<name>.VOB`, compared without case.
pub fn disc_stream_file(path: &str) -> bool {
    if !valid_disc_path(path) {
        return false;
    }
    let path = path.to_ascii_uppercase();
    match path.split_once('/') {
        Some(("BDMV", rest)) => rest.strip_prefix("STREAM/").is_some_and(|leaf| !leaf.contains('/')),
        Some(("VIDEO_TS", leaf)) => !leaf.contains('/') && leaf.ends_with(".VOB"),
        _ => false,
    }
}

/// A relative path within a disc, in the order used by upload indexes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscFile {
    pub path: String,
    pub length: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscRead {
    /// The readers to try, these and no others, in this order. One that the
    /// worker's check-in does not name must not be here. FreeMKV or MakeMKV
    /// alone, or both in either order; of a DVD libdvdcss may come before
    /// them, or be the only one. Each is named once.
    pub readers: Vec<ReaderKind>,
    pub files: Vec<DiscFile>,
}

impl DiscRead {
    /// Whether the files are a DVD's, all of them.
    fn is_dvd(&self) -> bool {
        let of_a_dvd = |file: &DiscFile| file.path.split_once('/').is_some_and(|(top, _)| top.eq_ignore_ascii_case("VIDEO_TS"));
        !self.files.is_empty() && self.files.iter().all(of_a_dvd)
    }
}

/// The most titles one [`TitleRead`] names.
pub const MAX_READ_TITLES: usize = 256;
/// The most clips one title plays: a Blu-ray playlist's play items.
pub const MAX_TITLE_CLIPS: usize = 999;
/// The largest playlist or clip number: five decimal digits.
pub const MAX_DISC_NUMBER: u32 = 99_999;
/// The largest title number of a DVD, whose title table counts from 1.
pub const MAX_DVD_TITLE: u32 = 99;

/// Where a disc title comes from, in the disc's own terms: on a Blu-ray a
/// playlist (`BDMV/PLAYLIST/<number>.mpls`) or one clip
/// (`BDMV/STREAM/<number>.m2ts`), by its file number; on a DVD a title, by
/// its number in the disc's title table (`VIDEO_TS/VIDEO_TS.IFO`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TitleSource {
    Playlist {
        number: u32,
    },
    Clip {
        number: u32,
    },
    Title {
        number: u32,
    },
    /// A source a newer peer names that this build does not know.
    #[serde(other)]
    Unknown,
}

/// One title a [`PassKind::DiscTitleRead`] pass reads, as an MKV remux.
/// It is read only when exactly one title of the reader's own scan comes
/// from `source` and plays exactly `clips`; never by its runtime or its
/// place in a list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TitleRequest {
    pub source: TitleSource,
    /// The clip numbers the title plays, in play-item order, repeats
    /// allowed: 1 to [`MAX_TITLE_CLIPS`]. For a [`TitleSource::Clip`],
    /// exactly that clip. The core names a clip source only for a play
    /// item that plays its whole clip. For a [`TitleSource::Title`], the
    /// cells it plays, by their place in the title from 1.
    pub clips: Vec<u32>,
    /// The most bytes the title's MKV may hold; its upload target's cap.
    pub max_bytes: u64,
}

/// A read of chosen titles, each written by the reader as one MKV remux
/// and uploaded as `Target::Title { run, index }` for request `index`. Its
/// reader is MakeMKV, with no fallback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TitleRead {
    pub titles: Vec<TitleRequest>,
}

impl TitleRead {
    /// Whether the read is within its bounds: 1 to [`MAX_READ_TITLES`]
    /// titles, each a known source of a number within
    /// [`MAX_DISC_NUMBER`] (a DVD title's from 1 to [`MAX_DVD_TITLE`]) with 1 to [`MAX_TITLE_CLIPS`] clips within it,
    /// a clip source playing only itself, a cap of 1 byte to [`MAX_TITLE_READ_BYTES`]
    /// and all caps together within it, and no title asked twice.
    pub fn within(&self) -> bool {
        let max_output = MAX_TITLE_READ_BYTES;
        if self.titles.is_empty() || self.titles.len() > MAX_READ_TITLES {
            return false;
        }
        let mut seen = std::collections::HashSet::with_capacity(self.titles.len());
        let mut total = 0u64;
        for t in &self.titles {
            let number_ok = |n: u32| n <= MAX_DISC_NUMBER;
            let source_ok = match t.source {
                TitleSource::Playlist { number } => number_ok(number),
                TitleSource::Clip { number } => number_ok(number) && t.clips == [number],
                TitleSource::Title { number } => (1..=MAX_DVD_TITLE).contains(&number),
                TitleSource::Unknown => false,
            };
            if !source_ok || t.clips.is_empty() || t.clips.len() > MAX_TITLE_CLIPS || !t.clips.iter().all(|&c| number_ok(c)) {
                return false;
            }
            if t.max_bytes == 0 || t.max_bytes > max_output || !seen.insert((t.source, t.clips.as_slice())) {
                return false;
            }
            match total.checked_add(t.max_bytes) {
                Some(sum) if sum <= max_output => total = sum,
                _ => return false,
            }
        }
        true
    }
}

/// The unit a Blu-ray's clips are encrypted by, in bytes: 32 packets of 192.
/// Nothing smaller can be decrypted alone.
pub const CLIP_UNIT: u64 = 6144;
/// The most parts of clips one [`RangeRead`] names: ten titles of the most
/// play items a playlist has.
pub const MAX_CLIP_RANGES: usize = 10_000;

/// `length` bytes from `offset` of one clip of a Blu-ray, as a title plays
/// them. They need not start or end on a [`CLIP_UNIT`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipRange {
    /// The clip as the disc's listing names it, `BDMV/STREAM/<number>.m2ts`.
    pub path: String,
    /// The clip's whole length as the listing has it.
    pub clip_length: u64,
    pub offset: u64,
    pub length: u64,
}

/// A read of parts of a Blu-ray's clips and of nothing else on the disc: what
/// the chosen titles play. The clips are decrypted by MakeMKV's library, a
/// [`CLIP_UNIT`] at a time, so what is read is [`merged`](Self::merged): each
/// of those is one file of the read, and its place there is the file's index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RangeRead {
    pub ranges: Vec<ClipRange>,
}

/// One file of a [`RangeRead`]: whole units of one clip.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MergedRange {
    pub path: String,
    /// Where in the clip the file starts.
    pub offset: u64,
    /// How long the file is.
    pub length: u64,
}

impl MergedRange {
    /// Where byte `at` of the clip at `path` lies in this file.
    pub fn position(&self, path: &str, at: u64) -> Option<u64> {
        at.checked_sub(self.offset).filter(|n| *n < self.length && self.path.eq_ignore_ascii_case(path))
    }
}

/// `BDMV/STREAM/<number>.m2ts`, compared without case, of a number the
/// library can be asked for.
fn clip_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let digits = name.split_once('.').filter(|(_, kind)| kind.eq_ignore_ascii_case("m2ts")).map(|(digits, _)| digits);
    let numbered = digits.is_some_and(|d| d.len() == 5 && d.bytes().all(|b| b.is_ascii_digit()));
    numbered && disc_stream_file(path)
}

impl RangeRead {
    /// The files of the read, in order: by clip, compared without case, then
    /// by where they start. Each range is widened to whole units, and those of
    /// one clip that then touch or overlap are one file. Every byte asked for
    /// lies in exactly one of them. `None` when the read is not within its
    /// bounds: 1 to [`MAX_CLIP_RANGES`] ranges, each of a numbered Blu-ray
    /// clip, not empty and inside the clip once widened, one spelling and one
    /// length to a clip, and at most [`MAX_TITLE_READ_BYTES`] in all.
    pub fn merged(&self) -> Option<Vec<MergedRange>> {
        if self.ranges.is_empty() || self.ranges.len() > MAX_CLIP_RANGES {
            return None;
        }
        let mut clips = std::collections::BTreeMap::<String, (&str, u64, Vec<(u64, u64)>)>::new();
        for r in &self.ranges {
            let start = r.offset - r.offset % CLIP_UNIT;
            let end = r.offset.checked_add(r.length)?.checked_next_multiple_of(CLIP_UNIT)?;
            if !clip_file(&r.path) || r.length == 0 || end > r.clip_length {
                return None;
            }
            let (path, length, parts) = clips.entry(r.path.to_ascii_uppercase()).or_insert_with(|| (&r.path, r.clip_length, Vec::new()));
            if *path != r.path || *length != r.clip_length {
                return None;
            }
            parts.push((start, end));
        }
        let mut files = Vec::new();
        let mut total = 0u64;
        for (path, _, mut parts) in clips.into_values() {
            parts.sort_unstable();
            let mut whole: Vec<(u64, u64)> = Vec::new();
            for (start, end) in parts {
                match whole.last_mut() {
                    Some(last) if start <= last.1 => last.1 = last.1.max(end),
                    _ => whole.push((start, end)),
                }
            }
            for (start, end) in whole {
                total = total.checked_add(end - start).filter(|n| *n <= MAX_TITLE_READ_BYTES)?;
                files.push(MergedRange { path: path.to_owned(), offset: start, length: end - start });
            }
        }
        Some(files)
    }
}

/// The largest output a pass may upload, in bytes (the link's own bound).
pub const MAX_TITLE_READ_BYTES: u64 = 1 << 44;

/// The most frames one [`Stills`] pass takes: a scrub strip, one frame
/// every 2 seconds for the first 4 minutes and the last 2.
pub const MAX_STILL_FRAMES: usize = 180;
/// The most frames one sheet holds.
pub const MAX_SHEET_FRAMES: usize = 60;
/// The narrowest a still may be scaled to, in pixels.
pub const MIN_STILL_WIDTH: u32 = 16;
/// The longest a [`PreviewClip`] runs, in microseconds.
pub const MAX_PREVIEW_CLIP_US: u64 = 60_000_000;
/// The height a preview clip is scaled to.
pub const PREVIEW_CLIP_HEIGHT: u32 = 480;

/// Frames of the source's first video stream at given times, as AVIF.
/// Each time takes the first frame at or after it. Without `tile` the pass
/// takes one frame and writes it alone (a menu background); with it, the
/// frames are laid out in sheets `tile` columns wide, in order, each sheet
/// holding at most [`MAX_SHEET_FRAMES`] (chapter frames, a scrub strip).
/// Sheet `i` uploads as `Target::Still { run, index: i }`. A time that
/// takes the same frame as the time before it, or lies past the source's
/// end, takes none, so the pass then writes fewer frames, and may write
/// fewer sheets, than [`Stills::sheets`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stills {
    /// Frame times in microseconds from the source's start, rising; at most
    /// [`MAX_STILL_FRAMES`].
    pub frames: Vec<u64>,
    /// Number of columns in a sheet, 1 to [`MAX_SHEET_FRAMES`]. Omit for an
    /// individual frame.
    pub tile: Option<u32>,
    /// The width each frame is scaled to, even, [`MIN_STILL_WIDTH`] to
    /// [`MAX_SCALE_SIDE`], its height following the picture's shape. Omit
    /// for the source's own size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// Tone map an HDR source to SDR for the stills.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tonemap: Option<Tonemap>,
}

impl Stills {
    /// A sheet's columns and rows.
    pub fn layout(&self) -> (u32, u32) {
        let columns = self.tile.unwrap_or(1).max(1);
        let frames = self.frames.len().clamp(1, MAX_SHEET_FRAMES) as u32;
        (columns, frames.div_ceil(columns))
    }

    /// How many sheets (or, without `tile`, frames) the pass writes.
    pub fn sheets(&self) -> u32 {
        let (columns, rows) = self.layout();
        (self.frames.len() as u32).div_ceil(columns * rows)
    }
}

/// A stretch of the source as a clip a browser plays: H.264 (libx264)
/// [`PREVIEW_CLIP_HEIGHT`] pixels high, AAC stereo from its first audio
/// stream when it has one, MP4 with the index at the front, no subtitles.
/// It uploads as `Target::Clip { run }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewClip {
    /// Start and duration in microseconds; at most
    /// [`MAX_PREVIEW_CLIP_US`] long.
    pub start: u64,
    pub length: u64,
    /// Tone map an HDR source to SDR for the clip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tonemap: Option<Tonemap>,
}

/// What a pass makes of its source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PassKind {
    /// The pass as [`PassSpec`] describes it.
    #[default]
    Transcode,
    /// The chosen streams of an MPEG-TS source (a Blu-ray clip) or an MPEG
    /// program stream (DVD video objects) copied into one Matroska stream
    /// on standard output, with their own timestamps: no video encode, no
    /// filter, no seek, no attachments or covers. Every stream is named by
    /// its id: the PID in MPEG-TS, and in a program stream the id ffmpeg's
    /// demuxer gives it (the stream id, `0x1e0` for the first video, or for
    /// private stream 1 the substream id: `0x80` AC-3, `0x88` DTS, `0xa0`
    /// LPCM, `0x20` a subpicture). The tracks are [`SideTrack::Copy`] with
    /// a `stream_id` and no drop or subtitle conversion, [`SideTrack::Lpcm`]
    /// (the one conversion, lossless, to FLAC) and, from MPEG-TS only,
    /// [`SideTrack::Truehd`],
    /// which gives two output streams, the TrueHD and then its AC-3 core,
    /// so every later track's output index moves up by one; read the
    /// layout from [`PassSpec::track_outputs`]. The source's chapters and
    /// global metadata are left out; each stream's own metadata is kept.
    Remux,
    /// A comparison ([`crate::compare`]): the source's video from the seek,
    /// [`PassSpec::length_us`] long, copied into one MP4 file, and that copy
    /// encoded with the pass's video into another. Needs a video and
    /// [`PassSpec::compare`]; no side tracks, attachments, covers or audio
    /// arguments, and no trim, key frames or cuts on the video.
    Compare,
    DiscNavigation,
    DiscRead,
    Stills,
    PreviewClip,
    /// The text on a disc menu's button pictures ([`crate::menu_text`]),
    /// told in the pass's report: no upload.
    MenuText,
    /// MakeMKV's scan of the disc's titles, reported as typed facts; no
    /// upload, no data on the spec.
    DiscTitleScan,
    /// The titles [`PassSpec::title_read`] names, each read by MakeMKV as
    /// one MKV remux.
    DiscTitleRead,
    /// The parts of a Blu-ray's clips [`PassSpec::range_read`] names, read
    /// from the disc and decrypted by MakeMKV's library.
    DiscRangeRead,
    /// The clips a Blu-ray's menu is drawn from, decrypted ahead of any read
    /// of the disc and sent as a source for its menu alone, never as files
    /// of a read; no data on the spec.
    DiscMenuClips,
    /// The one Matroska file of a disc title, made from the job's own source
    /// and kept by the worker for the encodes that follow; no data on the
    /// spec, no upload.
    TitleBuild,
    /// A kind a newer core knows and this build does not.
    #[serde(other)]
    Unknown,
}

impl PassKind {
    pub fn is_transcode(&self) -> bool {
        *self == PassKind::Transcode
    }

    /// A pass of a drive job: it reads the disc in the drive, never a
    /// file source.
    pub fn is_drive(self) -> bool {
        match self {
            PassKind::DiscNavigation
            | PassKind::DiscRead
            | PassKind::DiscTitleScan
            | PassKind::DiscTitleRead
            | PassKind::DiscRangeRead
            | PassKind::DiscMenuClips => true,
            PassKind::Transcode
            | PassKind::Remux
            | PassKind::Compare
            | PassKind::Stills
            | PassKind::PreviewClip
            | PassKind::MenuText
            | PassKind::TitleBuild
            | PassKind::Unknown => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub format: SourceFormat,
    /// Input seek (`-ss`) in centiseconds; 0 reads from the start. The
    /// source's own timestamps are always kept (`-copyts`).
    #[serde(default)]
    pub seek_cs: u32,
    /// How far ffmpeg reads into the source to learn its streams before
    /// the pass starts. None: ffmpeg's own limits. A stream whose first
    /// packet lies past them (an MPEG-TS audio PID that starts late) has no
    /// parameters, and copying it fails.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<Probe>,
    /// What an MPEG program stream's video is read as (`-c:v` before
    /// `-i`). ffmpeg's program stream demuxer otherwise learns the video's
    /// codec by probing it with the raw video demuxers, which a build may
    /// leave out; a DVD's IFO says which codec it is. Program streams only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_codec: Option<InputVideoCodec>,
}

impl Source {
    /// A format and a codec this worker knows, which go together.
    fn validate(&self) -> Result<(), Refusal> {
        if self.format.demuxer().is_none() {
            return no(codes::FORMAT, "a source format this worker does not know");
        }
        match self.video_codec {
            Some(_) if self.format != SourceFormat::Mpeg => no(codes::FORMAT, "only an MPEG program stream source names its video codec"),
            Some(InputVideoCodec::Unknown) => no(codes::FORMAT, "a source video codec this worker does not know"),
            _ => Ok(()),
        }
    }
}

/// The video codecs a program stream source can be read as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputVideoCodec {
    Mpeg1video,
    Mpeg2video,
    #[serde(other)]
    Unknown,
}

impl InputVideoCodec {
    /// ffmpeg's decoder name, which `-c:v` names; None for `Unknown`.
    pub fn decoder(self) -> Option<&'static str> {
        match self {
            Self::Mpeg1video => Some("mpeg1video"),
            Self::Mpeg2video => Some("mpeg2video"),
            Self::Unknown => None,
        }
    }
}

/// `-analyzeduration` and `-probesize`. ffmpeg stops reading as soon as
/// every stream has its parameters, and holds what it read in memory, so
/// the bytes are bounded by [`MAX_PROBE_BYTES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Probe {
    /// Media time, µs.
    pub duration_us: u64,
    pub bytes: u64,
}

/// An hour of media.
pub const MAX_PROBE_US: u64 = 3_600_000_000;
/// 256 MiB.
pub const MAX_PROBE_BYTES: u64 = 256 << 20;
/// ffmpeg's smallest `-probesize`.
pub const MIN_PROBE_BYTES: u64 = 32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoEncode {
    pub encoder: VideoEncoder,
    /// The source stream encoded, by its index among all the source's
    /// streams. None: the first video stream that is not an attached
    /// picture (cover art).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<u32>,
    /// The source stream encoded, by its container id (see
    /// [`SourceFormat::addressable_by_id`]). Wins over `stream`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_id: Option<u32>,
    #[serde(default)]
    pub decode: Decode,
    #[serde(default)]
    pub rate: Option<RateControl>,
    /// A ceiling on the encoded bit rate, over `rate`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap: Option<RateCap>,
    #[serde(default)]
    pub preset: Option<Preset>,
    #[serde(default)]
    pub tune: Option<Tune>,
    /// SVT-AV1 film grain synthesis level, 1 to [`MAX_FILM_GRAIN`].
    #[serde(default)]
    pub film_grain: Option<u8>,
    /// Content tuning in the encoder's own terms; the kind fits one
    /// encoder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tuning: Option<Tuning>,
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
    /// Cut a segment at the first frame at or after every multiple of this
    /// (µs) from the first frame the pass writes, and force that frame to
    /// be a key frame. Both count from the same frame, so the cut and the
    /// key frame agree whatever the source's start, frame rates or time
    /// base. Set, `key_frames_us` and `cuts_us` stay empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut_every_us: Option<u64>,
    /// Crop the picture to an even width and height before the encoder,
    /// leaving out the last row or column where the source's is odd: x265
    /// refuses a 4:2:0 picture with an odd size. The pixel aspect ratio is
    /// kept, so the picture keeps its shape. Needs the `crop` filter.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub crop_even: bool,
    /// Resize the decoded picture to exactly this size before the encoder,
    /// with the Lanczos scaler, ahead of the format conversion and any
    /// upload to the encoder's device. The colour tags and HDR metadata are
    /// left as they are: nothing but the size changes. Frames decoded in
    /// software only. A worker that does not know this field is not given a
    /// pass that sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<Scale>,
    /// Tone map an HDR picture to SDR before the encoder, after any
    /// [`Self::scale`]: the picture is made linear, mapped to BT.709 and
    /// tagged BT.709 throughout (primaries, transfer, matrix, limited
    /// range), and the source's HDR side data (mastering display, content
    /// light, HDR10+, Dolby Vision) is dropped. The frames are converted in
    /// memory, so a hardware decode hands them over and a hardware encoder
    /// is given them again. The encode is 8 bits unless
    /// [`Self::bit_depth`] asks for ten. With it, `colour` states nothing
    /// but BT.709, and `hdr`, Dolby Vision and Expert arguments are unset.
    /// Needs the `zscale`, `tonemap` and `sidedata` filters. A worker that
    /// does not know this field is not given a pass that sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tonemap: Option<Tonemap>,
    /// Carry the source's Dolby Vision into the encode: the encoder is told
    /// to write it (`-dolbyvision 1`, not its own guess), so a picture it
    /// cannot signal fails the pass instead of losing it. SVT-AV1, libaom
    /// and x265 only, never at 8 bits; x265 only over a VBV (a cap with a
    /// buffer), which its Dolby Vision profiles need for their HRD. A
    /// worker that does not know this field is not given a pass that sets
    /// it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dolby_vision: bool,
    /// The Dolby Vision source is dual layer (profile 7). The encode has no
    /// enhancement layer, so its RPU must say so, which needs Scryer's ffmpeg
    /// at [`crate::ForkLevel::DOLBY_VISION_SINGLE_LAYER`] or above. Only
    /// with [`Self::dolby_vision`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dolby_vision_dual_layer: bool,
    /// An Expert profile's video arguments: the ffmpeg options that encode
    /// the video in place of the typed settings, as
    /// [`crate::expert::split`] reads them from the operator's text. They
    /// name the encoder (`-c:v`), which must be [`Self::encoder`]'s name in
    /// the worker's dialect; a filter chain they set (`-vf`) runs after the
    /// pass's trim and before its upload to the encoder's device. With
    /// them, rate, cap, preset, tune, film grain, tuning, key interval,
    /// colour, HDR, Dolby Vision and cropping stay unset, the bit depth is
    /// the source's, and the video is decoded in software.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expert: Option<Vec<String>>,
    /// How a picture made of fields becomes whole frames, first in the
    /// filter chain, ahead of any crop, scale, tone map or upload. Frames
    /// decoded in software only, and not with Expert arguments. A worker
    /// that does not know this field is not given a pass that sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<Fields>,
}

/// Where an inverse telecine that starts part way reads from, and which of
/// its frames come first ([`telecine_resume`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TelecineResume {
    /// The time it keeps decoded frames from: half a frame before
    /// [`Self::source_frame`], so a frame whose time was rounded early is
    /// kept.
    pub read_from_us: u64,
    /// The first source frame it keeps: the first of the cycle of five
    /// before the one the trim falls in, counted from the source's first
    /// frame. The cycle before gives the field matcher and the decimator
    /// the frames they look back at.
    pub source_frame: u64,
    /// The output frame that source frame's cycle starts: four to a cycle.
    pub output_frame: u64,
}

/// One frame of 30000/1001, in µs, as the times of a cycle are counted.
const NTSC_FRAME_NUM_US: u128 = 1_001_000;
const NTSC_FRAME_DEN: u128 = 30;

/// Where an inverse telecine of a source whose first frame is at
/// `first_frame_us` reads from to make its frames from `trim_us` on. A
/// constant 30000/1001 source's frame `k` is at `first_frame_us + k ·
/// 1001/30000 s`, and decimation keeps 4 frames of each 5 counted from the
/// first, so a run that starts on a cycle's first frame, one cycle early,
/// decides each later cycle as a run from the start does.
pub fn telecine_resume(first_frame_us: u64, trim_us: u64) -> Option<TelecineResume> {
    let since = trim_us.checked_sub(first_frame_us).unwrap_or(0) as u128;
    let cycle = since * NTSC_FRAME_DEN / (5 * NTSC_FRAME_NUM_US);
    let before = cycle.saturating_sub(1);
    let source_frame = before * 5;
    let at = first_frame_us as u128 + source_frame * NTSC_FRAME_NUM_US / NTSC_FRAME_DEN;
    let half = NTSC_FRAME_NUM_US / NTSC_FRAME_DEN / 2;
    Some(TelecineResume {
        read_from_us: u64::try_from(at.saturating_sub(half)).ok()?,
        source_frame: u64::try_from(source_frame).ok()?,
        output_frame: u64::try_from(before * 4).ok()?,
    })
}

/// The furthest a film rate moves a frame, in µs: half of 1001/24000 s,
/// rounded up.
pub const FILM_RATE_REACH_US: u64 = 20_855;

/// What a pass does with a source whose pictures are made of fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Fields {
    /// The worker reads samples of the source first
    /// ([`crate::field_scan`]) and treats it by what they show: a hard
    /// telecine is inverse telecined, interlaced or mixed pictures are
    /// deinterlaced, and progressive pictures are left alone. The pass
    /// then runs as if it had named that treatment. A soft telecine is left
    /// at its own times too, unless `film_rate` is set.
    ///
    /// A pass that does not ask to measure is not measured: with no
    /// treatment named, any source keeps its own frames and times.
    Measure {
        /// The source's duration, which places the samples.
        duration_us: u64,
        /// Give a soft telecine film's rate ([`Fields::FilmRate`]) when
        /// every one of its frames allows it. The worker then reads the
        /// time of every frame of a source its samples show to be one: a
        /// decode of the whole source before the encode's own. What it
        /// found is in the report ([`crate::field_scan::FieldScan`]'s
        /// `film_rate`). A comparison does not ask that read: it keeps the
        /// source's times. A worker that does not know this field is not
        /// given a pass that sets it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        film_rate: bool,
    },
    /// Every frame is deinterlaced into one frame per field (`bwdif`):
    /// 59.94 or 50 frames a second from 29.97 or 25, each at its field's
    /// own time.
    Deinterlace,
    /// A hard telecine back to its film frames: fields are matched into
    /// whole frames (`fieldmatch`), a frame left combed is deinterlaced
    /// (`yadif`), and the repeated frame of each cycle of five is dropped
    /// (`decimate`), giving 24000/1001 frames a second from a constant
    /// 30000/1001. Output frame `n` is at `first_frame_us + n · 1001/24000
    /// s`, counted from the source's first frame, so a resumed pass makes
    /// the same frames at the same times as one that ran from the start.
    InverseTelecine {
        /// The time of the source's first decoded frame, as a pass from
        /// the start reads it.
        first_frame_us: u64,
    },
    /// A soft telecine's film frames at film's rate. The decoder gives the
    /// frames as they are, shown 2 and 3 fields in turn; each goes to the
    /// nearest `first_frame_us + n · 1001/24000 s`, at most half a film
    /// frame from its own time, and the output states 24000/1001. No
    /// picture changes, none is added or dropped, and a resumed pass gives
    /// each frame the time one from the start gives it.
    ///
    /// Named only for a source a measured pass found every frame of to fit
    /// ([`crate::field_scan::FilmTimes`]): this pass does not check again.
    /// A comparison takes it and keeps its copy's own times.
    FilmRate {
        /// The time of the source's first decoded frame, as a pass from
        /// the start reads it.
        first_frame_us: u64,
    },
    /// A treatment a newer core knows and this build does not.
    #[serde(other)]
    Unknown,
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
    /// Constant rate factor (software encoders): x265 and x264 0..=51,
    /// SVT-AV1 and libaom 0..=63.
    Crf { value: u8 },
    /// NVENC constant quality, 0..=63.
    Cq { value: u8 },
    /// Another hardware encoder's constant quality, on its own scale (see
    /// [`VideoEncoder::quality_range`]): Intel QSV's ICQ, VAAPI's quality
    /// (ICQ where the driver has it, else a constant QP), AMF's and
    /// Vulkan's constant QP, and VideoToolbox's quality, which only Apple
    /// silicon takes.
    Quality { value: u8 },
    /// Target bit rate, bits per second.
    Bitrate { bits_per_second: u32 },
    #[serde(other)]
    Unknown,
}

/// Highest [`RateCap::max_kbps`].
pub const MAX_RATE_CAP_KBPS: u32 = 1_000_000;
/// Highest [`RateCap::buffer_kbits`].
pub const MAX_RATE_BUFFER_KBITS: u32 = 4_000_000;

/// The longest side a scaled picture may have, in pixels: twice 8K.
pub const MAX_SCALE_SIDE: u32 = 16_384;

/// The lowest and highest peak a tone map takes, in cd/m².
pub const MIN_TONEMAP_PEAK_NITS: u16 = 100;
pub const MAX_TONEMAP_PEAK_NITS: u16 = 10_000;
/// The peak a tone map assumes when the pass names none: the nominal peak
/// of an HLG display, and the mastering peak of most PQ titles.
pub const DEFAULT_TONEMAP_PEAK_NITS: u16 = 1000;

/// How an HDR picture is tone mapped to SDR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tonemap {
    /// The source picture's transfer.
    pub source: TonemapSource,
    /// The brightest the source gets, in cd/m²: its MaxCLL, or else its
    /// mastering display's peak. None takes
    /// [`DEFAULT_TONEMAP_PEAK_NITS`]. [`MIN_TONEMAP_PEAK_NITS`] to
    /// [`MAX_TONEMAP_PEAK_NITS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_nits: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TonemapSource {
    /// SMPTE ST 2084, HDR10 and the HDR10 base of Dolby Vision 7 and 8.1.
    Pq,
    /// ARIB STD-B67.
    Hlg,
    /// Dolby Vision profile 5: IPTPQc2 with no HDR10 base, which ffmpeg's
    /// filters cannot map. Always refused; named so the refusal says why.
    DolbyVisionProfile5,
    #[serde(other)]
    Unknown,
}

/// The size a pass resizes its picture to. Both sides are even, as 4:2:0
/// needs, and at most [`MAX_SCALE_SIDE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scale {
    pub width: u32,
    pub height: u32,
}

/// A ceiling on a video pass's bit rate, kept by the encoder's own rate
/// control: x265's VBV, SVT-AV1's capped CRF, libaom's constrained quality
/// and NVENC's maximum rate. Other encoders cannot keep one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RateCap {
    /// The highest bit rate, kilobits per second.
    pub max_kbps: u32,
    /// The rate-control buffer, kilobits. x265 needs one; SVT-AV1 has
    /// none for a capped CRF. None: the encoder's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buffer_kbits: Option<u32>,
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
    /// x264's presets carry x265's names.
    X264 {
        speed: X265Speed,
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
    X264 {
        tune: X264Tune,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SvtAv1Tune {
    /// Subjective quality.
    VisualQuality,
    /// The encoder's tune when the pass names none.
    Psnr,
    /// Constant rate factor only.
    Ssim,
    /// Tuned for MS-SSIM and SSIMULACRA2; constant rate factor only. Sets
    /// sharpness, variance boost strength and curve, and the quantisation
    /// matrices itself.
    MsSsim,
    /// Film grain retention: visual quality, with temporal filtering, CDEF
    /// and loop restoration off, the complex visual model, transform bias
    /// and AC bias 4.0, all set by the tune.
    FilmGrain,
    #[serde(other)]
    Unknown,
}

impl SvtAv1Tune {
    /// The tunes that set sharpness, variance boost strength and curve,
    /// and the quantisation matrices, themselves, over any value the pass
    /// gives.
    fn sets_sharpness(self) -> bool {
        self == Self::MsSsim
    }
}

/// Encoder settings that fit a kind of content, beside the rate, preset
/// and tune. Each kind fits one encoder; a value left out keeps the
/// encoder's own (or its preset's and tune's).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Tuning {
    SvtAv1(SvtAv1Tuning),
    X265(X265Tuning),
    #[serde(other)]
    Unknown,
}

/// Highest SVT-AV1 `sharpness`, either way.
pub const MAX_SVT_SHARPNESS: i8 = 7;
/// Highest SVT-AV1 `ac-bias`, in tenths (8.0).
pub const MAX_SVT_AC_BIAS_TENTHS: u8 = 80;
/// Highest SVT-AV1 quantisation matrix level (the flattest).
pub const MAX_SVT_QM_LEVEL: u8 = 15;
/// Highest SVT-AV1 `qp-scale-compress-strength`, in hundredths (8.0).
pub const MAX_SVT_QP_SCALE_COMPRESS_HUNDREDTHS: u16 = 800;
/// Highest SVT-AV1 `noise-norm-strength`.
pub const MAX_SVT_NOISE_NORM: u8 = 4;
/// Highest SVT-AV1 `tf-strength` and `kf-tf-strength`.
pub const MAX_SVT_TF_STRENGTH: u8 = 4;
/// SVT-AV1 `cdef-scaling` bounds; 15 is 1x.
pub const MIN_SVT_CDEF_SCALING: u8 = 1;
pub const MAX_SVT_CDEF_SCALING: u8 = 30;
/// Highest SVT-AV1 `luminance-qp-bias`.
pub const MAX_SVT_LUMINANCE_QP_BIAS: u8 = 100;
/// Highest SVT-AV1 synthetic noise strength, luma and chroma.
pub const MAX_SVT_NOISE: u8 = 200;
/// Highest SVT-AV1 synthetic noise grain size.
pub const MAX_SVT_NOISE_SIZE: u8 = 13;

/// SVT-AV1 (SVT-AV1-HDR) settings. Its own defaults hold for any left
/// out: sharpness 1, variance boost on (strength 2, octile 5, curve 0, or
/// the PQ curve for a PQ transfer), quantisation matrices on (6 to 10,
/// chroma 8 to 15), AC bias 1.0, sharp transforms on, noise normalisation
/// 1, QP scale compression 1.0, temporal filtering on at strength 1 (key
/// frames 1), CDEF scaling 15.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SvtAv1Tuning {
    /// `film-grain-denoise`: with film grain set, encode the denoised
    /// picture (true) or the source as it is (false, SVT-AV1's default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub film_grain_denoise: Option<bool>,
    /// `sharpness`: below 0 smoother, above 0 sharper, to
    /// [`MAX_SVT_SHARPNESS`] either way. Not with a tune that sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sharpness: Option<i8>,
    /// Variance boost: more quality for flat, low-contrast blocks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variance_boost: Option<VarianceBoost>,
    /// Quantisation matrices on, between these levels. Not with a tune
    /// that sets them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quant_matrices: Option<QuantMatrices>,
    /// `ac-bias` in tenths, to [`MAX_SVT_AC_BIAS_TENTHS`]: how far the
    /// rate-distortion choice favours keeping high-frequency detail. Not
    /// with the film grain tune, which sets 4.0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ac_bias_tenths: Option<u8>,
    /// `qp-scale-compress-strength` in hundredths, to
    /// [`MAX_SVT_QP_SCALE_COMPRESS_HUNDREDTHS`]: a narrower spread of
    /// quality across a mini-GOP's layers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qp_scale_compress_hundredths: Option<u16>,
    /// `noise-norm-strength`, 0 to [`MAX_SVT_NOISE_NORM`]: boosts AC
    /// coefficients to keep fine texture beside flat areas.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub noise_norm: Option<u8>,
    /// `sharp-tx`: the sharp transform optimisations that work with AC
    /// bias.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sharp_tx: Option<bool>,
    /// `tx-bias`: bias transform choice toward sharpness. Not with the
    /// film grain tune, which sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_bias: Option<TxBias>,
    /// `complex-hvs`: the most complex visual model. Not with the film
    /// grain tune, which turns it on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub complex_hvs: Option<bool>,
    /// `hbd-mds=1`: every mode decision at 10 bits. Needs a 10-bit
    /// encode.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ten_bit_decisions: bool,
    /// `enable-tf`. Not with the film grain tune, which turns it off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temporal_filter: Option<TemporalFilter>,
    /// `tf-strength`, 0 to [`MAX_SVT_TF_STRENGTH`], each step twice as
    /// strong. Needs temporal filtering on, not adaptive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tf_strength: Option<u8>,
    /// `kf-tf-strength`, as `tf_strength` for key frames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kf_tf_strength: Option<u8>,
    /// `enable-qmpsnr`: weight the rate-distortion error by the
    /// quantisation matrices. Left out: on for the IQ tune only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qm_psnr: Option<bool>,
    /// `noise-adaptive-filtering`: which loop filters noise detection may
    /// turn off. Left out: the tune's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub noise_adaptive_filtering: Option<NoiseAdaptiveFiltering>,
    /// `cdef-scaling`, [`MIN_SVT_CDEF_SCALING`] to
    /// [`MAX_SVT_CDEF_SCALING`]; 15 is the encoder's strength, lower is
    /// sharper. Needs CDEF on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdef_scaling: Option<u8>,
    /// `enable-cdef=0`. Not with the film grain tune, which does this.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cdef_off: bool,
    /// `enable-restoration=0`. Not with the film grain tune, which does
    /// this.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restoration_off: bool,
    /// `luminance-qp-bias`, 0 to [`MAX_SVT_LUMINANCE_QP_BIAS`]: more
    /// quality for dark frames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub luminance_qp_bias: Option<u8>,
    /// `max-tx-size=32`: no 64-point transforms, which blur fine texture.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub max_tx_32: bool,
    /// `alt-ssim-tuning`: the SSIM tune with the visual quality tune's
    /// psychovisual settings. Only with the SSIM tune.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub alt_ssim: bool,
    /// Grain synthesised from a generated noise table (`noise`), in place
    /// of the film grain level's analysis. Not with film grain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub noise: Option<NoiseSynthesis>,
}

/// `tx-bias`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TxBias {
    Off,
    Full,
    SizeOnly,
    InterpolationOnly,
    #[serde(other)]
    Unknown,
}

/// `enable-tf`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TemporalFilter {
    Off,
    On,
    /// Strength from each block's error, in place of `tf_strength` and
    /// `kf_tf_strength`.
    Adaptive,
    #[serde(other)]
    Unknown,
}

/// `noise-adaptive-filtering`, other than the tune's own (2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoiseAdaptiveFiltering {
    Off,
    CdefAndRestoration,
    CdefOnly,
    RestorationOnly,
    #[serde(other)]
    Unknown,
}

/// `noise`, `noise-chroma`, `noise-chroma-from-luma` and `noise-size`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoiseSynthesis {
    /// 1 to [`MAX_SVT_NOISE`]; 50 is about film grain level 50.
    pub strength: u8,
    /// 0 to [`MAX_SVT_NOISE`]. Left out: about 60% of `strength`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chroma: Option<u8>,
    /// Chroma noise follows the luma plane, so grey pictures get it too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub chroma_from_luma: bool,
    /// Grain size, 0 to [`MAX_SVT_NOISE_SIZE`]. Left out: from the
    /// resolution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct VarianceBoost {
    /// `variance-boost-strength`, 1 (mild) to 4 (aggressive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strength: Option<u8>,
    /// `variance-octile`, 1 to 8: which share of a block's 8x8 parts must
    /// be flat for it to be boosted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub octile: Option<u8>,
    /// Not with a tune that sets it, nor other than `pq` for a PQ
    /// transfer, where the encoder picks the PQ curve itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curve: Option<VarianceCurve>,
}

/// `variance-boost-curve`. The still-picture curve is not offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VarianceCurve {
    Default,
    /// SVT-AV1's alternative curve.
    LowMediumContrast,
    /// The curve for a PQ (HDR) transfer.
    Pq,
    #[serde(other)]
    Unknown,
}

/// `qm-min` and `qm-max`, 0 to [`MAX_SVT_QM_LEVEL`], `min` no higher than
/// `max`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuantMatrices {
    pub min: u8,
    pub max: u8,
    /// `chroma-qm-min` and `chroma-qm-max`, the same way. Left out: 8 to
    /// 15.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chroma: Option<QmLevels>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QmLevels {
    pub min: u8,
    pub max: u8,
}

impl QmLevels {
    fn valid(self) -> bool {
        self.max <= MAX_SVT_QM_LEVEL && self.min <= self.max
    }
}

/// Highest x265 `psy-rd`, in hundredths (5.0).
pub const MAX_X265_PSY_RD_HUNDREDTHS: u16 = 500;
/// Highest x265 `psy-rdoq`, in hundredths (50.0).
pub const MAX_X265_PSY_RDOQ_HUNDREDTHS: u16 = 5000;
/// Highest x265 `aq-strength`, in hundredths (3.0).
pub const MAX_X265_AQ_STRENGTH_HUNDREDTHS: u16 = 300;
/// Highest x265 deblocking offset, either way.
pub const MAX_X265_DEBLOCK: i8 = 6;
/// Most consecutive x265 B-frames.
pub const MAX_X265_BFRAMES: u8 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct X265Tuning {
    /// `psy-rd` in hundredths, to [`MAX_X265_PSY_RD_HUNDREDTHS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub psy_rd_hundredths: Option<u16>,
    /// `psy-rdoq` in hundredths, to [`MAX_X265_PSY_RDOQ_HUNDREDTHS`].
    /// x265 reads it only at the presets that turn on `rdoq-level` (slow
    /// and slower ones).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub psy_rdoq_hundredths: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aq_mode: Option<X265AqMode>,
    /// `aq-strength` in hundredths, to [`MAX_X265_AQ_STRENGTH_HUNDREDTHS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aq_strength_hundredths: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deblock: Option<Deblock>,
    /// `bframes`, to [`MAX_X265_BFRAMES`] and below the preset's lookahead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bframes: Option<u8>,
}

/// x265 `aq-mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum X265AqMode {
    Off,
    Variance,
    AutoVariance,
    /// Auto-variance with a bias to dark scenes.
    AutoVarianceDarkBias,
    /// Variance weighted by edge density.
    AutoVarianceEdge,
    #[serde(other)]
    Unknown,
}

/// x265 deblocking offsets, -[`MAX_X265_DEBLOCK`] to [`MAX_X265_DEBLOCK`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deblock {
    pub tc: i8,
    pub beta: i8,
}

impl X265Speed {
    /// x265's lookahead depth at this preset; B-frame runs stay below it.
    pub fn lookahead(self) -> u8 {
        use X265Speed::*;
        match self {
            Ultrafast => 5,
            Superfast => 10,
            Veryfast | Faster | Fast => 15,
            Medium | Unknown => 20,
            Slow => 25,
            Slower | Veryslow => 40,
            Placebo => 60,
        }
    }

    /// Whether the preset turns on `rdoq-level`, which `psy-rdoq` needs.
    pub fn rdoq(self) -> bool {
        matches!(self, X265Speed::Slow | X265Speed::Slower | X265Speed::Veryslow | X265Speed::Placebo)
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum X264Tune {
    Film,
    Animation,
    Grain,
    Stillimage,
    Psnr,
    Ssim,
    Fastdecode,
    Zerolatency,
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

/// HDR10 static metadata: SVT-AV1 and x265 are given these values. On
/// `hevc_videotoolbox` it says the output keeps the source's own: that
/// encoder takes no option for them and writes the mastering display and
/// content light level its frames carry from the source, which only
/// Scryer's ffmpeg build at [`crate::ForkLevel::VIDEOTOOLBOX_HDR`] or
/// above does; the translator refuses it on another build.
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
        /// The source stream, by its index among all the source's streams.
        stream: u32,
        /// The source stream by its container id; wins over `stream`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stream_id: Option<u32>,
        /// Packets before this tick of the stream's time base are left
        /// out: a restart's earlier runs already delivered them.
        #[serde(default)]
        drop_before: Option<i64>,
        /// The stream is a subtitle: its codec, and whether it is copied
        /// or converted to SRT.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subtitle: Option<Subtitle>,
        #[serde(default, skip_serializing_if = "Title::is_keep")]
        title: Title,
        #[serde(default, skip_serializing_if = "DefaultFlag::is_keep")]
        default: DefaultFlag,
    },
    /// A source audio stream encoded to Opus at 48 kHz.
    Opus {
        stream: u32,
        /// The source stream by its container id; wins over `stream`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stream_id: Option<u32>,
        channels: u8,
        bits_per_second: u32,
        /// Where a decoder can start after a seek; with it the first frame
        /// is placed at its true source sample, without it the track keeps
        /// the decoder's timestamps. Either way the track keeps its source
        /// times and gaps.
        #[serde(default)]
        resume: Option<ResumeGrid>,
        /// Source samples before this (on the source's timeline, in the
        /// source's sample rate) are not encoded. A whole number of 20 ms
        /// packets from the track's first sample keeps a restart in step
        /// with the run it continues.
        #[serde(default)]
        trim_samples: Option<i64>,
        /// Encoded packets dropped first (the encoder's warm-up after a
        /// restart).
        #[serde(default)]
        preroll_packets: u32,
        #[serde(default, skip_serializing_if = "Title::is_keep")]
        title: Title,
        #[serde(default, skip_serializing_if = "DefaultFlag::is_keep")]
        default: DefaultFlag,
    },
    /// A remux pass's LPCM audio stream (Blu-ray `pcm_bluray` or DVD
    /// `pcm_dvd`, which Matroska cannot hold as they are), decoded and
    /// encoded losslessly to FLAC.
    Lpcm {
        /// The source stream by its container id.
        stream_id: u32,
        #[serde(default, skip_serializing_if = "Title::is_keep")]
        title: Title,
        #[serde(default, skip_serializing_if = "DefaultFlag::is_keep")]
        default: DefaultFlag,
    },
    /// A remux pass's HDMV TrueHD audio stream. ffmpeg's MPEG-TS demuxer
    /// splits the AC-3 core out of the same PID into a second stream with
    /// the same id, so `0:i:<id>` names both and the track gives two
    /// output streams, in input order: the TrueHD, then its core. Both are
    /// copied; the title and default flag go on the TrueHD, and the core
    /// gets no title and no disposition at all (never the default). The
    /// consumer leaves the core out when it joins the pieces;
    /// [`PassSpec::track_outputs`] says where each stream lands.
    Truehd {
        /// The TrueHD stream by its container id (the PID).
        stream_id: u32,
        #[serde(default, skip_serializing_if = "Title::is_keep")]
        title: Title,
        #[serde(default, skip_serializing_if = "DefaultFlag::is_keep")]
        default: DefaultFlag,
    },
    /// A source audio stream encoded by the pass's
    /// [`PassSpec::audio_arguments`]. Frames keep the decoder's timestamps;
    /// the pass never resumes it from a seek.
    Audio {
        stream: u32,
        /// The source stream by its container id; wins over `stream`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stream_id: Option<u32>,
        #[serde(default, skip_serializing_if = "Title::is_keep")]
        title: Title,
        #[serde(default, skip_serializing_if = "DefaultFlag::is_keep")]
        default: DefaultFlag,
    },
    #[serde(other)]
    Unknown,
}

/// A side track's title in the output.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Title {
    /// The source stream's title, if it has one.
    #[default]
    Keep,
    /// No title.
    Clear,
    /// This title: 1 to [`MAX_TITLE`] bytes, no control characters.
    Set { text: String },
    #[serde(other)]
    Unknown,
}

impl Title {
    pub fn is_keep(&self) -> bool {
        *self == Title::Keep
    }
}

/// A side track's default flag in the output. Only the default flag
/// changes; forced, hearing-impaired and the other flags stay the source's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultFlag {
    /// The source stream's flag.
    #[default]
    Keep,
    Off,
    On,
    #[serde(other)]
    Unknown,
}

impl DefaultFlag {
    pub fn is_keep(&self) -> bool {
        *self == DefaultFlag::Keep
    }
}

/// A subtitle side track: what the source stream holds and what the pass
/// does with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subtitle {
    pub codec: SubtitleCodec,
    pub action: SubtitleAction,
}

/// Subtitle codecs, by mediaprobe's names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleCodec {
    Subrip,
    Ass,
    Webvtt,
    MovText,
    Ttml,
    Text,
    DvdSubtitle,
    HdmvPgsSubtitle,
    HdmvTextSubtitle,
    DvbSubtitle,
    DvbTeletext,
    Eia608,
    AribCaption,
    #[serde(other)]
    Unknown,
}

impl SubtitleCodec {
    /// Whether ffmpeg's Matroska muxer takes the codec as it is
    /// (`ff_mkv_codec_tags` and `mkv_write_track` in libavformat): every
    /// other codec is refused when the header is written.
    pub fn matroska_holds(self) -> bool {
        use SubtitleCodec::*;
        matches!(self, Subrip | Ass | Webvtt | Text | DvdSubtitle | HdmvPgsSubtitle | HdmvTextSubtitle | DvbSubtitle | AribCaption)
    }

    /// The ffmpeg decoder that reads the codec as text, for a conversion
    /// to SRT; None where ffmpeg has none (TTML), or the codec is a
    /// picture (DVD, PGS, DVB) or not one a conversion is written for.
    pub fn text_decoder(self) -> Option<&'static str> {
        use SubtitleCodec::*;
        Some(match self {
            Subrip => "subrip",
            Ass => "ass",
            Webvtt => "webvtt",
            MovText => "mov_text",
            Text => "text",
            Eia608 => "cc_dec",
            DvbTeletext => "libzvbi_teletext",
            Ttml | DvdSubtitle | HdmvPgsSubtitle | HdmvTextSubtitle | DvbSubtitle | AribCaption | Unknown => return None,
        })
    }
}

/// The ffmpeg encoder a conversion to SRT uses.
pub const SRT_ENCODER: &str = "subrip";

/// The ffmpeg decoder and encoder an LPCM track's conversion to FLAC uses:
/// Blu-ray LPCM in MPEG-TS, DVD LPCM in a program stream.
pub const LPCM_DECODER: &str = "pcm_bluray";
pub const DVD_LPCM_DECODER: &str = "pcm_dvd";
pub const FLAC_ENCODER: &str = "flac";

/// The decoder of an LPCM track read from a `format` source.
pub fn lpcm_decoder(format: SourceFormat) -> &'static str {
    if format == SourceFormat::Mpeg { DVD_LPCM_DECODER } else { LPCM_DECODER }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleAction {
    /// Copied as it is: the codec must be one Matroska holds.
    Copy,
    /// Decoded and written as SRT.
    Srt,
    #[serde(other)]
    Unknown,
}

/// The resume grid of an audio stream, in source samples on the source's
/// timeline: key packets lie at `spacing*k + key_offset` and packets are
/// `frame` samples long. Given to every run of a track, the first
/// included, so each places its first frame the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeGrid {
    pub spacing: i64,
    pub frame: i64,
    pub key_offset: i64,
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

/// For each of `tracks`, in order, the indexes of the output streams it
/// gives in the side stream; see [`PassSpec::track_outputs`].
pub(crate) fn track_outputs(tracks: &[SideTrack]) -> impl Iterator<Item = std::ops::Range<u32>> + '_ {
    tracks.iter().scan(0u32, |next, t| {
        let start = *next;
        *next += if matches!(t, SideTrack::Truehd { .. }) { 2 } else { 1 };
        Some(start..*next)
    })
}

impl PassSpec {
    /// The one [`PassKind::TitleBuild`] pass there is.
    pub fn title_build() -> Self {
        Self {
            source: None,
            video: None,
            tracks: Vec::new(),
            attachments: false,
            covers: false,
            threads: None,
            kind: PassKind::TitleBuild,
            audio_arguments: Vec::new(),
            length_us: None,
            compare: None,
            disc_read: None,
            title_read: None,
            range_read: None,
            stills: None,
            preview_clip: None,
            menu_text: None,
        }
    }

    /// The side stream's layout: for each of [`Self::tracks`], in order,
    /// the indexes of the output streams it gives. Every track gives one,
    /// except [`SideTrack::Truehd`], which gives two: the TrueHD, then the
    /// AC-3 core its PID also carries (copied; the consumer leaves it out
    /// when it joins the pieces). Each later track's indexes move up by one
    /// per TrueHD track before it. Attachments and covers, when the pass
    /// copies them, come after the last range.
    pub fn track_outputs(&self) -> Vec<std::ops::Range<u32>> {
        track_outputs(&self.tracks).collect()
    }

    fn validate_optical(&self) -> Result<(), Refusal> {
        if self.video.is_some()
            || !self.tracks.is_empty()
            || self.attachments
            || self.covers
            || self.compare.is_some()
            || self.length_us.is_some()
            || !self.audio_arguments.is_empty()
        {
            return no(codes::SPEC, "disc and preview passes have fixed outputs");
        }
        if let Some(read) = &self.disc_read {
            let (dvd_css, others) = match read.readers.as_slice() {
                [ReaderKind::DvdCss, others @ ..] => (true, others),
                others => (false, others),
            };
            let in_order = match others {
                [ReaderKind::FreeMkv] | [ReaderKind::MakeMkv] => true,
                [ReaderKind::FreeMkv, ReaderKind::MakeMkv] | [ReaderKind::MakeMkv, ReaderKind::FreeMkv] => true,
                [] => dvd_css,
                _ => false,
            };
            // It reads DVDs and nothing else.
            if !in_order || dvd_css && !read.is_dvd() {
                return no(codes::SPEC, "invalid optical reader order");
            }
            if read.files.is_empty() || read.files.len() > MAX_DISC_FILES {
                return no(codes::BOUNDS, "disc file count out of bounds");
            }
            let mut paths = std::collections::HashSet::with_capacity(read.files.len());
            let mut total = 0u64;
            for file in &read.files {
                if !disc_stream_file(&file.path) || !paths.insert(file.path.to_ascii_lowercase()) {
                    return no(codes::SPEC, "invalid or repeated disc stream path");
                }
                let Some(sum) = total.checked_add(file.length) else {
                    return no(codes::BOUNDS, "disc file length overflow");
                };
                total = sum;
            }
        }
        if let Some(read) = &self.title_read
            && !read.within()
        {
            return no(codes::BOUNDS, "disc titles out of bounds, unknown or repeated");
        }
        if let Some(read) = &self.range_read
            && read.merged().is_none()
        {
            return no(codes::BOUNDS, "parts of clips out of bounds");
        }
        if let Some(stills) = &self.stills {
            if stills.frames.is_empty()
                || stills.frames.len() > MAX_STILL_FRAMES
                || stills.frames.iter().any(|t| *t > MAX_TIME_US)
                || stills.frames.windows(2).any(|w| w[0] >= w[1])
                || stills.tile.is_some_and(|cols| !(1..=MAX_SHEET_FRAMES as u32).contains(&cols))
                || (stills.tile.is_none() && stills.frames.len() != 1)
            {
                return no(codes::BOUNDS, "invalid preview frames or tile width");
            }
            let (columns, rows) = stills.layout();
            if (columns * rows) as usize > MAX_SHEET_FRAMES {
                return no(codes::BOUNDS, format!("a sheet of {columns} by {rows} holds more than {MAX_SHEET_FRAMES} frames"));
            }
            if stills.width.is_some_and(|w| w % 2 != 0 || !(MIN_STILL_WIDTH..=MAX_SCALE_SIDE).contains(&w)) {
                return no(codes::BOUNDS, "a still width out of bounds");
            }
            if let Some(t) = stills.tonemap {
                t.validate_source()?;
            }
        }
        if let Some(text) = &self.menu_text {
            if !text.within() {
                return no(codes::BOUNDS, "menu pictures or areas out of bounds");
            }
            for frame in &text.frames {
                if frame.source.seek_cs != 0 || frame.source.probe.is_some() {
                    return no(codes::SPEC, "a menu's clip is read from its start");
                }
                frame.source.validate()?;
            }
            if self.source.is_none_or(|s| s.format != crate::menu_text::Reel::FORMAT) {
                return no(codes::FORMAT, "a menu's pictures come as one reel");
            }
        }
        if let Some(clip) = self.preview_clip {
            if !(1..=MAX_PREVIEW_CLIP_US).contains(&clip.length) || clip.start > MAX_TIME_US - clip.length {
                return no(codes::BOUNDS, "preview clip out of bounds");
            }
            if let Some(t) = clip.tonemap {
                t.validate_source()?;
            }
        }
        Ok(())
    }

    /// What the translator cannot write correctly: kinds this worker does
    /// not know, settings the encoder does not take, contradictory fields,
    /// and values ffmpeg would read differently than the spec means. A pass
    /// that passes this translates for every dialect that has its encoder
    /// and decode path.
    pub fn validate(&self) -> Result<(), Refusal> {
        if self.disc_read.is_some() != (self.kind == PassKind::DiscRead)
            || self.title_read.is_some() != (self.kind == PassKind::DiscTitleRead)
            || self.range_read.is_some() != (self.kind == PassKind::DiscRangeRead)
            || self.stills.is_some() != (self.kind == PassKind::Stills)
            || self.preview_clip.is_some() != (self.kind == PassKind::PreviewClip)
            || self.menu_text.is_some() != (self.kind == PassKind::MenuText)
        {
            return no(codes::SPEC, "pass kind and optical data disagree");
        }
        if self.kind.is_drive() {
            if self.source.is_some() || self.threads.is_some() {
                return no(codes::SPEC, "a drive pass cannot take a file source or encoder threads");
            }
            return self.validate_optical();
        }
        if self.kind == PassKind::TitleBuild {
            return if *self == Self::title_build() { Ok(()) } else { no(codes::SPEC, "a title build carries nothing of a pass") };
        }
        let Some(source) = self.source else {
            return no(codes::SPEC, "missing pass source");
        };
        source.validate()?;
        match self.kind {
            PassKind::Transcode => {
                if let Some(t) = self.tracks.iter().find(|t| matches!(t, SideTrack::Lpcm { .. } | SideTrack::Truehd { .. })) {
                    let stream = t.source_stream().unwrap_or_default();
                    return Err(Refusal::new(codes::REMUX, "LPCM and TrueHD tracks belong to a remux pass").with_stream(stream));
                }
            }
            PassKind::Remux => self.validate_remux(source)?,
            PassKind::Compare => self.validate_compare()?,
            PassKind::Stills | PassKind::PreviewClip | PassKind::MenuText => {
                if source.seek_cs != 0 || source.probe.is_some() || self.threads.is_some_and(|n| !(1..=MAX_THREADS).contains(&n)) {
                    return no(codes::SPEC, "invalid preview source or thread limit");
                }
                return self.validate_optical();
            }
            PassKind::DiscNavigation
            | PassKind::DiscRead
            | PassKind::DiscTitleScan
            | PassKind::DiscTitleRead
            | PassKind::DiscRangeRead
            | PassKind::DiscMenuClips => {
                return no(codes::SPEC, "unexpected drive pass");
            }
            PassKind::TitleBuild => return no(codes::SPEC, "unexpected title build"),
            PassKind::Unknown => return no(codes::SPEC, "a pass kind this worker does not know"),
        }
        if self.compare.is_some() && self.kind != PassKind::Compare {
            return no(codes::SPEC, "comparison facts on a pass that is not a comparison");
        }
        let expert = self.video.as_ref().is_some_and(|v| v.expert.is_some()) || !self.audio_arguments.is_empty();
        if expert && self.length_us.is_none_or(|end| end == 0) {
            return no(codes::BOUNDS, "a pass with Expert arguments needs the longest its outputs may run");
        }
        let expert_audio = self.tracks.iter().find(|t| matches!(t, SideTrack::Audio { .. }));
        match (expert_audio, self.audio_arguments.is_empty()) {
            (Some(t), true) => {
                return Err(Refusal::new(codes::EXPERT_ARGUMENTS, "an audio track encoded by audio arguments the pass does not have")
                    .with_stream(t.source_stream().unwrap_or_default()));
            }
            (None, false) => return no(codes::EXPERT_ARGUMENTS, "audio arguments with no audio track to encode"),
            (Some(t), false) if source.seek_cs > 0 => {
                // Its pieces would join where the encoder restarted.
                return Err(
                    Refusal::new(codes::BOUNDS, "a track encoded by audio arguments is read from the start").with_stream(t.source_stream().unwrap_or_default())
                );
            }
            (Some(_), false) => crate::expert::check(&self.audio_arguments, crate::expert::Side::Audio)?,
            (None, true) => {}
        }
        if self.video.is_none() && self.tracks.is_empty() {
            return no(codes::BOUNDS, "the pass makes no output");
        }
        if let Some(n) = self.threads
            && !(1..=MAX_THREADS).contains(&n)
        {
            return no(codes::BOUNDS, format!("{n} threads is out of bounds"));
        }
        if self.attachments && self.tracks.is_empty() {
            return no(codes::BOUNDS, "attachments travel in the side stream, and the pass has no side tracks");
        }
        if self.covers && self.tracks.is_empty() {
            return no(codes::BOUNDS, "cover pictures travel in the side stream, and the pass has no side tracks");
        }
        if let Some(p) = source.probe
            && (p.duration_us == 0 || p.duration_us > MAX_PROBE_US || !(MIN_PROBE_BYTES..=MAX_PROBE_BYTES).contains(&p.bytes))
        {
            return no(codes::BOUNDS, format!("probe of {}µs and {} bytes is out of bounds", p.duration_us, p.bytes));
        }
        // A remux names a program stream's streams by the ids ffmpeg's
        // demuxer gives them (see `PassKind::Remux`).
        let by_id = source.format.addressable_by_id() || (self.kind == PassKind::Remux && source.format == SourceFormat::Mpeg);
        let ids = self.video.iter().filter_map(|v| v.stream_id).chain(self.tracks.iter().filter_map(SideTrack::stream_id));
        if !by_id && let Some(id) = ids.into_iter().next() {
            return Err(Refusal::new(codes::STREAM_ID, format!("stream id {id}: a {:?} source's streams cannot be named by id", source.format)).with_stream(id));
        }
        if let Some(v) = &self.video {
            v.validate()?;
            self.validate_fields(v, source)?;
        }
        for t in &self.tracks {
            t.validate()?;
        }
        Ok(())
    }

    /// A field treatment's place in the pass: a comparison measures its
    /// source as a job does, and its encode treats the copy, whose timeline
    /// starts again, from its first frame; an inverse telecine that starts
    /// part way reads its source from before the cycle it needs
    /// ([`telecine_resume`]).
    fn validate_fields(&self, v: &VideoEncode, source: Source) -> Result<(), Refusal> {
        match v.fields {
            None => Ok(()),
            // `bwdif` makes the first frame it sees from that frame alone:
            // a run that starts part way reads from before its trim. The
            // seek counts from the source's start and the trim is a source
            // time, so a seek past the trim is refused here and the margin
            // the caller leaves covers a start after zero.
            Some(Fields::Deinterlace) => match v.trim_us {
                Some(trim) if u64::from(source.seek_cs) * 10_000 >= trim => no(codes::BOUNDS, "a deinterlace's seek is not before its trim"),
                _ => Ok(()),
            },
            Some(Fields::Measure { .. }) => Ok(()),
            // A comparison's encode reads its copy from the copy's first
            // frame, with no trim ([`crate::translate_compare`]).
            Some(Fields::InverseTelecine { .. } | Fields::FilmRate { .. }) if self.kind == PassKind::Compare => Ok(()),
            // The trim is on the times the treatment gives: the frame it
            // starts at may come up to half a film frame earlier in the
            // source.
            Some(Fields::FilmRate { first_frame_us }) => match (v.trim_us, source.seek_cs) {
                (_, 0) => Ok(()),
                (None, _) => no(codes::SPEC, "a film rate that seeks starts at a trim"),
                (Some(trim), seek) if trim >= first_frame_us.saturating_add(u64::from(seek) * 10_000).saturating_add(FILM_RATE_REACH_US) => Ok(()),
                _ => no(codes::BOUNDS, "a film rate's seek is not half a film frame before its trim"),
            },
            Some(Fields::InverseTelecine { first_frame_us }) => match (v.trim_us, source.seek_cs) {
                (None, 0) => Ok(()),
                (None, _) => no(codes::SPEC, "an inverse telecine that seeks starts at a trim"),
                // The seek counts from the source's start, which is at or
                // before its first frame; none reads from that start.
                (Some(trim), seek) => match telecine_resume(first_frame_us, trim) {
                    Some(_) if seek == 0 => Ok(()),
                    Some(r) if r.read_from_us >= first_frame_us.saturating_add(u64::from(seek) * 10_000) => Ok(()),
                    _ => no(codes::BOUNDS, "an inverse telecine's seek is after the cycle before its trim"),
                },
            },
            Some(Fields::Unknown) => no(codes::SPEC, "a field treatment this worker does not know"),
        }
    }

    /// What a comparison cannot do: anything but one video, encoded from a
    /// copy of a bounded stretch of the source.
    fn validate_compare(&self) -> Result<(), Refusal> {
        let refuse = |why: &str| no(codes::SPEC, format!("a comparison {why}"));
        let Some(v) = &self.video else {
            return refuse("encodes a video");
        };
        match self.compare.map(|c| c.source_codec) {
            None => return refuse("names its source's codec"),
            Some(crate::compare::CompareCodec::Unknown) => return refuse("copies a source codec this worker knows"),
            Some(_) => {}
        }
        if !self.tracks.is_empty() || !self.audio_arguments.is_empty() || self.attachments || self.covers {
            return refuse("carries the video only");
        }
        if self.length_us.is_none_or(|l| l == 0 || l > crate::compare::MAX_COMPARE_US) {
            return no(codes::BOUNDS, "a comparison is at most a minute long");
        }
        if v.trim_us.is_some() || !v.key_frames_us.is_empty() || !v.cuts_us.is_empty() || v.cut_every_us.is_some() || v.first_segment != 0 {
            return refuse("has no trim, key frames or cuts");
        }
        Ok(())
    }

    /// What a remux pass cannot do: anything but copying streams of an
    /// MPEG-TS source or an MPEG program stream named by id, and LPCM to
    /// FLAC.
    fn validate_remux(&self, source: Source) -> Result<(), Refusal> {
        let refuse = |why: &str| no(codes::REMUX, format!("a remux pass {why}"));
        if !matches!(source.format, SourceFormat::Mpegts | SourceFormat::Mpeg) {
            return refuse("reads an MPEG-TS source or an MPEG program stream only");
        }
        if self.video.is_some() {
            return refuse("encodes no video");
        }
        if source.seek_cs != 0 {
            return refuse("reads its source from the start");
        }
        if self.attachments || self.covers {
            return refuse("carries no attachments or covers");
        }
        if self.tracks.len() > MAX_REMUX_TRACKS {
            return no(codes::BOUNDS, format!("{} tracks in a remux pass, at most {MAX_REMUX_TRACKS}", self.tracks.len()));
        }
        let mut ids = HashSet::new();
        for t in &self.tracks {
            let stream = t.source_stream().unwrap_or_default();
            let why = match t {
                SideTrack::Copy { stream_id: None, .. } => Some("names every stream by its id"),
                SideTrack::Copy { drop_before: Some(_), .. } => Some("drops no packets"),
                SideTrack::Copy { subtitle: Some(Subtitle { action, .. }), .. } if *action != SubtitleAction::Copy => Some("converts no subtitle"),
                SideTrack::Opus { .. } | SideTrack::Audio { .. } => Some("encodes no audio but LPCM to FLAC"),
                // A program stream carries no HDMV TrueHD.
                SideTrack::Truehd { .. } if source.format == SourceFormat::Mpeg => Some("reads TrueHD from MPEG-TS only"),
                SideTrack::Copy { .. } | SideTrack::Lpcm { .. } | SideTrack::Truehd { .. } | SideTrack::Unknown => None,
            };
            if let Some(why) = why {
                return Err(Refusal::new(codes::REMUX, format!("a remux pass {why}")).with_stream(stream));
            }
            if t.stream_id().is_some() && !ids.insert(stream) {
                return Err(Refusal::new(codes::REMUX, "a remux pass copies each stream once").with_stream(stream));
            }
        }
        Ok(())
    }
}

impl RateCap {
    fn validate(self, e: VideoEncoder, rate: Option<RateControl>) -> Result<(), Refusal> {
        if !(1..=MAX_RATE_CAP_KBPS).contains(&self.max_kbps) || self.buffer_kbits.is_some_and(|b| !(1..=MAX_RATE_BUFFER_KBITS).contains(&b)) {
            return no(codes::BOUNDS, format!("a rate cap of {} kbps with a {:?} kbit buffer is out of bounds", self.max_kbps, self.buffer_kbits));
        }
        let crf = matches!(rate, Some(RateControl::Crf { .. }));
        match e {
            VideoEncoder::X265 | VideoEncoder::X264 if self.buffer_kbits.is_none() => return params("x265 and x264 keep a rate cap only with a buffer"),
            VideoEncoder::X265 | VideoEncoder::X264 => {}
            VideoEncoder::SvtAv1 if !crf => return params("SVT-AV1 caps a constant rate factor only"),
            VideoEncoder::SvtAv1 if self.buffer_kbits.is_some() => return params("SVT-AV1 has no buffer for a capped constant rate factor"),
            VideoEncoder::SvtAv1 => {}
            // The cap is libaom's target rate in constrained quality mode.
            VideoEncoder::Aom if !crf => return params("libaom caps a constant rate factor only"),
            VideoEncoder::Aom => {}
            _ if e.family() == Some(HwFamily::Nvenc) => {}
            _ => return params("the encoder cannot keep a rate cap"),
        }
        if let Some(RateControl::Bitrate { bits_per_second }) = rate
            && u64::from(bits_per_second) > u64::from(self.max_kbps) * 1000
        {
            return params("the target bit rate is above the rate cap");
        }
        Ok(())
    }
}

impl SvtAv1Tuning {
    /// Refuses values out of SVT-AV1-HDR's bounds, and values a tune or
    /// another setting would override without a word.
    fn validate(self, v: &VideoEncode) -> Result<(), Refusal> {
        let tune = match v.tune {
            Some(Tune::SvtAv1 { metric }) => metric,
            _ => SvtAv1Tune::Psnr,
        };
        let grain_tune = tune == SvtAv1Tune::FilmGrain;
        if self.alt_ssim && tune != SvtAv1Tune::Ssim {
            return params("alternative SSIM tuning acts only with the SSIM tune");
        }
        let sets_sharpness = tune.sets_sharpness();
        if self.film_grain_denoise.is_some() && v.film_grain.is_none() {
            return params("film grain denoise needs film grain");
        }
        if let Some(s) = self.sharpness {
            if !(-MAX_SVT_SHARPNESS..=MAX_SVT_SHARPNESS).contains(&s) {
                return params("SVT-AV1 sharpness is -7 to 7");
            }
            if sets_sharpness {
                return params("the SVT-AV1 tune sets sharpness itself");
            }
        }
        if let Some(b) = self.variance_boost {
            if b.strength.is_some_and(|s| !(1..=4).contains(&s)) {
                return params("variance boost strength is 1 to 4");
            }
            if b.octile.is_some_and(|o| !(1..=8).contains(&o)) {
                return params("variance octile is 1 to 8");
            }
            if b.curve == Some(VarianceCurve::Unknown) {
                return params("a variance boost curve this worker does not know");
            }
            if sets_sharpness && (b.strength.is_some() || b.curve.is_some()) {
                return params("the SVT-AV1 tune sets variance boost strength and curve itself");
            }
            let pq = v.colour.and_then(|c| c.transfer) == Some(Transfer::Smpte2084);
            if pq && b.curve.is_some_and(|c| c != VarianceCurve::Pq) {
                return params("SVT-AV1 uses the PQ variance boost curve for a PQ transfer");
            }
        }
        if let Some(q) = self.quant_matrices {
            if sets_sharpness {
                return params("the SVT-AV1 tune sets the quantisation matrices itself");
            }
            let luma = QmLevels { min: q.min, max: q.max };
            if !luma.valid() || q.chroma.is_some_and(|c| !c.valid()) {
                return params("quantisation matrix levels are 0 to 15, the lowest first");
            }
            let flat = QmLevels { min: MAX_SVT_QM_LEVEL, max: MAX_SVT_QM_LEVEL };
            if luma == flat && q.chroma == Some(flat) {
                return params("quantisation matrices all at level 15 turn them off");
            }
        }
        if let Some(a) = self.ac_bias_tenths {
            if a > MAX_SVT_AC_BIAS_TENTHS {
                return params("SVT-AV1 AC bias is 0.0 to 8.0");
            }
            if grain_tune {
                return params("the film grain tune sets AC bias itself");
            }
        }
        if self.qp_scale_compress_hundredths.is_some_and(|q| q > MAX_SVT_QP_SCALE_COMPRESS_HUNDREDTHS) {
            return params("SVT-AV1 QP scale compression is 0.00 to 8.00");
        }
        if self.noise_norm.is_some_and(|n| n > MAX_SVT_NOISE_NORM) {
            return params("SVT-AV1 noise normalisation is 0 to 4");
        }
        if let Some(t) = self.tx_bias {
            if t == TxBias::Unknown {
                return params("a transform bias this worker does not know");
            }
            if grain_tune {
                return params("the film grain tune sets transform bias itself");
            }
        }
        if self.complex_hvs.is_some() && grain_tune {
            return params("the film grain tune sets the visual model itself");
        }
        if self.ten_bit_decisions && v.bit_depth != BitDepth::Ten {
            // SVT-AV1 refuses 10-bit mode decision for an 8-bit encode.
            return params("10-bit mode decision needs a 10-bit encode");
        }
        let filter = self.temporal_filter.unwrap_or(TemporalFilter::On);
        if filter == TemporalFilter::Unknown {
            return params("a temporal filter mode this worker does not know");
        }
        if grain_tune && self.temporal_filter.is_some() {
            return params("the film grain tune turns temporal filtering off itself");
        }
        let strengths = [self.tf_strength, self.kf_tf_strength];
        if strengths.iter().flatten().any(|&s| s > MAX_SVT_TF_STRENGTH) {
            return params("SVT-AV1 temporal filter strength is 0 to 4");
        }
        if strengths.iter().any(Option::is_some) && (grain_tune || filter != TemporalFilter::On) {
            return params("temporal filter strength needs temporal filtering on, not adaptive");
        }
        if self.noise_adaptive_filtering == Some(NoiseAdaptiveFiltering::Unknown) {
            return params("a noise-adaptive filtering mode this worker does not know");
        }
        if let Some(s) = self.cdef_scaling {
            if !(MIN_SVT_CDEF_SCALING..=MAX_SVT_CDEF_SCALING).contains(&s) {
                return params("SVT-AV1 CDEF scaling is 1 to 30");
            }
            if self.cdef_off || grain_tune {
                return params("CDEF scaling needs CDEF on");
            }
        }
        if (self.cdef_off || self.restoration_off) && grain_tune {
            return params("the film grain tune turns CDEF and loop restoration off itself");
        }
        if self.luminance_qp_bias.is_some_and(|l| l > MAX_SVT_LUMINANCE_QP_BIAS) {
            return params("SVT-AV1 luminance QP bias is 0 to 100");
        }
        if let Some(n) = self.noise {
            if n.strength == 0 || n.strength > MAX_SVT_NOISE || n.chroma.is_some_and(|c| c > MAX_SVT_NOISE) {
                return params("SVT-AV1 noise strength is 1 to 200, chroma 0 to 200");
            }
            if n.size.is_some_and(|s| s > MAX_SVT_NOISE_SIZE) {
                return params("SVT-AV1 noise size is 0 to 13");
            }
            if n.chroma_from_luma && n.chroma == Some(0) {
                return params("chroma noise from luma with no chroma noise");
            }
            if v.film_grain.is_some() {
                // The encoder drops the film grain level for the noise.
                return params("synthetic noise replaces film grain; set one");
            }
        }
        Ok(())
    }
}

impl X265Tuning {
    fn validate(self, preset: Option<Preset>, tune: Option<Tune>) -> Result<(), Refusal> {
        let tune = match tune {
            Some(Tune::X265 { tune }) => Some(tune),
            _ => None,
        };
        let speed = match preset {
            Some(Preset::X265 { speed }) => speed,
            _ => X265Speed::Medium,
        };
        let psy = self.psy_rd_hundredths.is_some() || self.psy_rdoq_hundredths.is_some();
        let aq = self.aq_mode.is_some() || self.aq_strength_hundredths.is_some();
        if self.psy_rd_hundredths.is_some_and(|p| p > MAX_X265_PSY_RD_HUNDREDTHS) {
            return params("x265 psy-rd is 0.00 to 5.00");
        }
        if let Some(p) = self.psy_rdoq_hundredths {
            if p > MAX_X265_PSY_RDOQ_HUNDREDTHS {
                return params("x265 psy-rdoq is 0.00 to 50.00");
            }
            if !speed.rdoq() {
                return params("x265 psy-rdoq acts only at the slow presets and slower");
            }
        }
        // The psnr and ssim tunes turn psy off; the grain tune sets its own
        // psy and aq, and its guide warns that changing them strobes grain.
        if psy && matches!(tune, Some(X265Tune::Psnr | X265Tune::Ssim | X265Tune::Grain)) {
            return params("x265's psnr, ssim and grain tunes set psy themselves");
        }
        if aq && tune == Some(X265Tune::Grain) {
            return params("x265's grain tune sets adaptive quantisation itself");
        }
        if self.aq_mode == Some(X265AqMode::Unknown) {
            return params("an x265 aq mode this worker does not know");
        }
        if let Some(s) = self.aq_strength_hundredths {
            if s > MAX_X265_AQ_STRENGTH_HUNDREDTHS {
                return params("x265 aq-strength is 0.00 to 3.00");
            }
            if self.aq_mode == Some(X265AqMode::Off) {
                return params("x265 aq-strength with adaptive quantisation off");
            }
        }
        if let Some(d) = self.deblock
            && (!(-MAX_X265_DEBLOCK..=MAX_X265_DEBLOCK).contains(&d.tc) || !(-MAX_X265_DEBLOCK..=MAX_X265_DEBLOCK).contains(&d.beta))
        {
            return params("x265 deblocking offsets are -6 to 6");
        }
        if let Some(b) = self.bframes {
            // The zerolatency tune has no lookahead.
            let lookahead = if tune == Some(X265Tune::Zerolatency) { 0 } else { speed.lookahead() };
            if b > MAX_X265_BFRAMES || (b > 0 && b >= lookahead) {
                return params("x265 B-frames are 0 to 16 and below the preset's lookahead");
            }
        }
        Ok(())
    }
}

impl Tonemap {
    /// The peak the tone map assumes, in cd/m².
    pub fn peak(self) -> u16 {
        self.peak_nits.unwrap_or(DEFAULT_TONEMAP_PEAK_NITS)
    }

    /// What a tone map refuses whatever it is applied to: a source it
    /// cannot map, and a peak out of bounds.
    fn validate_source(self) -> Result<(), Refusal> {
        match self.source {
            TonemapSource::Pq | TonemapSource::Hlg => {}
            TonemapSource::DolbyVisionProfile5 => return no(codes::TONEMAP, "Dolby Vision profile 5 has no HDR10 base to tone map"),
            TonemapSource::Unknown => return no(codes::TONEMAP, "a tone map source this worker does not know"),
        }
        if let Some(p) = self.peak_nits
            && !(MIN_TONEMAP_PEAK_NITS..=MAX_TONEMAP_PEAK_NITS).contains(&p)
        {
            return no(codes::BOUNDS, format!("a tone map peak of {p} cd/m² is out of bounds"));
        }
        Ok(())
    }

    fn validate(self, v: &VideoEncode) -> Result<(), Refusal> {
        self.validate_source()?;
        if v.hdr.is_some() || v.dolby_vision || v.dolby_vision_dual_layer {
            return no(codes::TONEMAP, "a tone-mapped picture is SDR: no HDR metadata or Dolby Vision");
        }
        if let Some(c) = v.colour {
            let bt709 = c.primaries.is_none_or(|p| p == Primaries::Bt709)
                && c.transfer.is_none_or(|t| t == Transfer::Bt709)
                && c.matrix.is_none_or(|m| m == Matrix::Bt709)
                && c.range.is_none_or(|r| r == Range::Tv);
            if !bt709 {
                return no(codes::TONEMAP, "a tone-mapped picture is BT.709 with limited range");
            }
        }
        Ok(())
    }
}

impl VideoEncode {
    /// What an SDR-only encoder (H.264) refuses: 10 bits, and, with no
    /// tone map, anything the pass states is HDR.
    fn validate_sdr_only(&self) -> Result<(), Refusal> {
        if self.bit_depth == BitDepth::Ten {
            return no(codes::SDR_ONLY, "H.264 is encoded at 8 bits");
        }
        if self.tonemap.is_some() {
            return Ok(());
        }
        let c = self.colour.unwrap_or_default();
        let hdr_colour = matches!(c.transfer, Some(Transfer::Smpte2084 | Transfer::AribStdB67))
            || c.primaries == Some(Primaries::Bt2020)
            || c.matrix == Some(Matrix::Bt2020Nc);
        if hdr_colour || self.hdr.is_some() || self.dolby_vision || self.dolby_vision_dual_layer {
            return no(codes::SDR_ONLY, "H.264 is SDR: an HDR picture needs a tone map");
        }
        Ok(())
    }

    /// What Expert video arguments leave out: every typed setting of the
    /// encode, and the decode on the device.
    fn validate_expert(&self, args: &[String]) -> Result<(), Refusal> {
        crate::expert::check(args, crate::expert::Side::Video)?;
        let typed = self.rate.is_some()
            || self.cap.is_some()
            || self.preset.is_some()
            || self.tune.is_some()
            || self.film_grain.is_some()
            || self.tuning.is_some()
            || self.key_interval.is_some()
            || self.colour.is_some()
            || self.hdr.is_some()
            || self.bit_depth != BitDepth::Source
            || self.crop_even
            || self.scale.is_some()
            || self.tonemap.is_some()
            || self.dolby_vision
            || self.dolby_vision_dual_layer;
        if typed {
            return no(codes::EXPERT_ARGUMENTS, "Expert video arguments stand in for every typed encoder setting");
        }
        if !matches!(self.decode, Decode::Software) {
            return no(codes::EXPERT_ARGUMENTS, "Expert video arguments are given frames decoded in software");
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), Refusal> {
        let e = self.encoder;
        if e == VideoEncoder::Unknown {
            return no(codes::ENCODER, "a video encoder this worker does not know");
        }
        if let Some(args) = &self.expert {
            self.validate_expert(args)?;
        }
        if let Some(f) = self.fields {
            match f {
                Fields::Measure { duration_us, .. } if duration_us == 0 || duration_us >= MAX_TIME_US => {
                    return no(codes::BOUNDS, "the source's duration for its field samples is out of bounds");
                }
                Fields::InverseTelecine { first_frame_us } | Fields::FilmRate { first_frame_us } if first_frame_us >= MAX_TIME_US => {
                    return no(codes::BOUNDS, "the source's first frame time is out of bounds");
                }
                Fields::Measure { .. } | Fields::Deinterlace | Fields::InverseTelecine { .. } | Fields::FilmRate { .. } => {}
                Fields::Unknown => return no(codes::SPEC, "a field treatment this worker does not know"),
            }
            if self.expert.is_some() {
                return no(codes::SPEC, "a field treatment is not combined with Expert arguments");
            }
            if !matches!(self.decode, Decode::Software) {
                // The field filters run on frames in memory.
                return params("a field treatment needs frames decoded in software");
            }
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
        if self.crop_even && !e.is_software() {
            // Cropping runs on frames in memory, which only a software
            // encoder takes.
            return params("cropping to an even size needs a software encoder");
        }
        if let Some(Scale { width, height }) = self.scale {
            let fits = |side: u32| side > 0 && side % 2 == 0 && side <= MAX_SCALE_SIDE;
            if !fits(width) || !fits(height) {
                return no(codes::BOUNDS, format!("a scale to {width}x{height} is out of bounds"));
            }
            if !matches!(self.decode, Decode::Software) {
                // The scaler runs on frames in memory.
                return params("scaling needs frames decoded in software");
            }
        }
        match self.rate {
            None => {}
            Some(RateControl::Crf { value }) => {
                let max = match e {
                    VideoEncoder::X265 | VideoEncoder::X264 => 51,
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
                if e == VideoEncoder::H264Nvenc && value > 51 {
                    return params("H.264 NVENC's constant quality is 0 to 51");
                }
            }
            Some(RateControl::Quality { value }) => match e.quality_range() {
                Some(range) if range.contains(&value) => {}
                Some(_) => return params("the constant quality is out of the encoder's range"),
                None => return params("the encoder has no constant quality mode here"),
            },
            Some(RateControl::Bitrate { bits_per_second }) => {
                // ffmpeg reads 0 as "the encoder's default", not a rate.
                if bits_per_second == 0 {
                    return params("a video bit rate of 0");
                }
            }
            Some(RateControl::Unknown) => return params("a rate control this worker does not know"),
        }
        if let Some(cap) = self.cap {
            cap.validate(e, self.rate)?;
        }
        match self.preset {
            None => {}
            Some(Preset::SvtAv1 { level }) if e == VideoEncoder::SvtAv1 && level <= 13 => {}
            Some(Preset::Aom { cpu_used }) if e == VideoEncoder::Aom && cpu_used <= 8 => {}
            Some(Preset::X265 { speed }) if e == VideoEncoder::X265 && speed != X265Speed::Unknown => {}
            Some(Preset::X264 { speed }) if e == VideoEncoder::X264 && speed != X265Speed::Unknown => {}
            Some(Preset::Nvenc { level }) if e.family() == Some(HwFamily::Nvenc) && (1..=7).contains(&level) => {}
            Some(_) => return params("a preset the encoder does not take"),
        }
        match self.tune {
            None => {}
            // SVT-AV1 refuses its SSIM tunes in a bit rate mode.
            Some(Tune::SvtAv1 { metric: SvtAv1Tune::Ssim | SvtAv1Tune::MsSsim })
                if e == VideoEncoder::SvtAv1 && matches!(self.rate, Some(RateControl::Bitrate { .. })) =>
            {
                return params("SVT-AV1's SSIM tunes need a constant rate factor");
            }
            Some(Tune::SvtAv1 { metric }) if e == VideoEncoder::SvtAv1 && metric != SvtAv1Tune::Unknown => {}
            Some(Tune::X265 { tune }) if e == VideoEncoder::X265 && tune != X265Tune::Unknown => {}
            Some(Tune::X264 { tune }) if e == VideoEncoder::X264 && tune != X264Tune::Unknown => {}
            Some(_) => return params("a tune the encoder does not take"),
        }
        if let Some(g) = self.film_grain
            && (e != VideoEncoder::SvtAv1 || g == 0 || g > MAX_FILM_GRAIN)
        {
            return params("film grain is SVT-AV1's, 1 to 50");
        }
        match self.tuning {
            None => {}
            Some(Tuning::SvtAv1(t)) if e == VideoEncoder::SvtAv1 => t.validate(self)?,
            Some(Tuning::X265(t)) if e == VideoEncoder::X265 => t.validate(self.preset, self.tune)?,
            Some(_) => return params("a tuning the encoder does not take"),
        }
        if let Some(c) = self.colour
            && (c.primaries == Some(Primaries::Unknown)
                || c.transfer == Some(Transfer::Unknown)
                || c.matrix == Some(Matrix::Unknown)
                || c.range == Some(Range::Unknown))
        {
            return params("a colour value this worker does not know");
        }
        if let Some(t) = self.tonemap {
            t.validate(self)?;
        }
        if e.codec() == Some(Codec::H264) {
            self.validate_sdr_only()?;
        }
        if let Some(h) = self.hdr {
            if !matches!(e, VideoEncoder::SvtAv1 | VideoEncoder::X265 | VideoEncoder::HevcVideotoolbox) {
                return params("HDR metadata is set on SVT-AV1, x265 and hevc_videotoolbox only");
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
            // A tone-mapped picture is SDR, and H.264 is 8 bits whatever
            // the depth says.
            BitDepth::Eight if self.tonemap.is_some() || e.codec() == Some(Codec::H264) => {}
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
        if self.dolby_vision_dual_layer && !self.dolby_vision {
            return no(codes::DOLBY_VISION, "a dual-layer source is named only for a Dolby Vision encode");
        }
        if self.dolby_vision {
            if !matches!(e, VideoEncoder::SvtAv1 | VideoEncoder::Aom | VideoEncoder::X265) {
                return no(codes::DOLBY_VISION, "Dolby Vision is written by SVT-AV1, libaom and x265 only");
            }
            // ffmpeg signals Dolby Vision on AV1 and HEVC only for a 10-bit
            // 4:2:0 picture.
            if self.bit_depth == BitDepth::Eight {
                return no(codes::DOLBY_VISION, "Dolby Vision needs a 10-bit picture");
            }
            // x265 refuses its Dolby Vision profiles without VBV settings.
            if e == VideoEncoder::X265 && self.cap.is_none_or(|c| c.buffer_kbits.is_none()) {
                return no(codes::DOLBY_VISION, "x265 writes Dolby Vision only over a VBV: a maximum rate and a buffer");
            }
        }
        if self.trim_us.is_some_and(|t| t >= MAX_TIME_US) {
            return no(codes::BOUNDS, "the trim is past the bound");
        }
        rising(&self.key_frames_us, "key frame times")?;
        rising(&self.cuts_us, "cut times")?;
        if let Some(every) = self.cut_every_us {
            if !(MIN_CUT_EVERY_US..MAX_TIME_US).contains(&every) {
                return no(codes::BOUNDS, "the cut interval is out of bounds");
            }
            if !self.key_frames_us.is_empty() || !self.cuts_us.is_empty() {
                return no(codes::BOUNDS, "a cut interval goes with no key frame or cut times");
            }
        }
        if self.first_segment >= MAX_SEGMENTS || self.first_segment as u64 + self.cuts_us.len() as u64 >= MAX_SEGMENTS as u64 {
            return no(codes::BOUNDS, "segment numbers past the bound");
        }
        Ok(())
    }
}

fn check_title(t: &Title, stream: u32) -> Result<(), Refusal> {
    let bad = match t {
        Title::Keep | Title::Clear => return Ok(()),
        Title::Set { text } => text.is_empty() || text.len() > MAX_TITLE || text.chars().any(char::is_control),
        Title::Unknown => true,
    };
    if bad {
        return Err(Refusal::new(codes::TITLE, format!("a track title must be 1 to {MAX_TITLE} bytes with no control characters")).with_stream(stream));
    }
    Ok(())
}

impl SideTrack {
    /// A plain copy of stream `stream`: no id, drop, subtitle handling,
    /// title or flag change.
    pub fn copy(stream: u32) -> Self {
        SideTrack::Copy { stream, stream_id: None, drop_before: None, subtitle: None, title: Title::Keep, default: DefaultFlag::Keep }
    }

    /// The source stream as the pass names it: its id when it has one,
    /// else its index. None for `Unknown`.
    pub fn source_stream(&self) -> Option<u32> {
        match self {
            SideTrack::Copy { stream, stream_id, .. } | SideTrack::Opus { stream, stream_id, .. } | SideTrack::Audio { stream, stream_id, .. } => {
                Some(stream_id.unwrap_or(*stream))
            }
            SideTrack::Lpcm { stream_id, .. } | SideTrack::Truehd { stream_id, .. } => Some(*stream_id),
            SideTrack::Unknown => None,
        }
    }

    pub fn stream_id(&self) -> Option<u32> {
        match self {
            SideTrack::Copy { stream_id, .. } | SideTrack::Opus { stream_id, .. } | SideTrack::Audio { stream_id, .. } => *stream_id,
            SideTrack::Lpcm { stream_id, .. } | SideTrack::Truehd { stream_id, .. } => Some(*stream_id),
            SideTrack::Unknown => None,
        }
    }

    /// The track's title and default flag; None for `Unknown`.
    pub fn labels(&self) -> Option<(&Title, DefaultFlag)> {
        match self {
            SideTrack::Copy { title, default, .. }
            | SideTrack::Opus { title, default, .. }
            | SideTrack::Audio { title, default, .. }
            | SideTrack::Lpcm { title, default, .. }
            | SideTrack::Truehd { title, default, .. } => Some((title, *default)),
            SideTrack::Unknown => None,
        }
    }

    fn validate(&self) -> Result<(), Refusal> {
        let named = self.source_stream().unwrap_or_default();
        match self {
            SideTrack::Copy { subtitle, title, default, .. } => {
                check_title(title, named)?;
                if *default == DefaultFlag::Unknown {
                    return no(codes::SPEC, "a default flag this worker does not know");
                }
                if let Some(s) = subtitle {
                    s.validate(named)?;
                }
            }
            SideTrack::Opus { channels, bits_per_second, resume, title, default, .. } => {
                check_title(title, named)?;
                if *default == DefaultFlag::Unknown {
                    return no(codes::SPEC, "a default flag this worker does not know");
                }
                if !OPUS_CHANNELS.contains(channels) || !OPUS_BIT_RATE.contains(bits_per_second) {
                    return params("channels or a bit rate libopus does not take");
                }
                // The snap divides by the spacing and steps by the frame.
                if resume.is_some_and(|g| g.spacing <= 0 || g.frame <= 0) {
                    return no(codes::BOUNDS, "an Opus resume grid with no spacing or frame");
                }
            }
            SideTrack::Audio { title, default, .. } | SideTrack::Lpcm { title, default, .. } | SideTrack::Truehd { title, default, .. } => {
                check_title(title, named)?;
                if *default == DefaultFlag::Unknown {
                    return no(codes::SPEC, "a default flag this worker does not know");
                }
            }
            SideTrack::Unknown => return no(codes::SPEC, "a side track kind this worker does not know"),
        }
        Ok(())
    }
}

impl Subtitle {
    /// What needs no listing: a copy Matroska holds, or a conversion from a
    /// codec ffmpeg can read as text. Whether this ffmpeg lists the decoder
    /// and the SRT encoder is the translator's to check.
    fn validate(&self, stream: u32) -> Result<(), Refusal> {
        let refuse = |why: String| Err(Refusal::new(codes::SUBTITLE, why).with_stream(stream));
        if self.codec == SubtitleCodec::Unknown {
            return refuse("a subtitle codec this worker does not know".into());
        }
        match self.action {
            SubtitleAction::Copy if !self.codec.matroska_holds() => refuse(format!("Matroska cannot hold {:?} subtitles as they are", self.codec)),
            SubtitleAction::Copy => Ok(()),
            SubtitleAction::Srt if self.codec.text_decoder().is_none() => refuse(format!("{:?} subtitles cannot be read as text", self.codec)),
            SubtitleAction::Srt => Ok(()),
            SubtitleAction::Unknown => refuse("a subtitle action this worker does not know".into()),
        }
    }
}
