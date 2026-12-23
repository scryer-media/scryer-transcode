//! What the worker's ffmpeg says it has, for the check-in.
//!
//! The worker reads these from the ffmpeg binary's own listings (`-decoders`,
//! `-encoders`, `-h encoder=<name>`, `-demuxers`, `-muxers`, `-filters`,
//! `-bsfs`, `-protocols`, `-buildconf`, `-version`) at start and at each
//! recheck. They are what the build lists, not what works on this machine:
//! the hardware probes in [`crate::checkin::Hardware`] say what works.
//!
//! Every field defaults and every enum decodes an unknown value to
//! `Unknown`, so older and newer workers and cores read each other's
//! check-ins. A listing that could not be read leaves its section empty and
//! is named in [`FfmpegCapabilities::unavailable`].
//!
//! Privacy: no paths. Configure flags that carry a path or a tool's own
//! flags (`--prefix`, `--extra-cflags`, ...) are left out by the worker.

use serde::{Deserialize, Serialize};

use crate::messages::HwFamily;
use scryer_transcode_command::VideoEncoder;

/// What a codec carries, from the first flag letter of `-decoders` and
/// `-encoders` (`V`, `A`, `S`, `D`, `T`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Video,
    Audio,
    Subtitle,
    Data,
    Attachment,
    #[default]
    #[serde(other)]
    Unknown,
}

/// One decoder or encoder ffmpeg lists.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodecEntry {
    /// ffmpeg's name for it (`libsvtav1`, `hevc_vaapi`, `h264`).
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub kind: MediaKind,
    /// `F`: frame-level multithreading.
    #[serde(default)]
    pub frame_threads: bool,
    /// `S`: slice-level multithreading.
    #[serde(default)]
    pub slice_threads: bool,
    /// `X`: ffmpeg marks it experimental.
    #[serde(default)]
    pub experimental: bool,
    /// A hardware wrapper, read from the name's suffix (`_vaapi`, `_qsv`,
    /// `_nvenc`, `_cuvid`, `_videotoolbox`, `_vulkan`, `_amf`, ...).
    #[serde(default)]
    pub hardware: bool,
    /// The hardware family, when it is one the worker can drive.
    #[serde(default)]
    pub family: Option<HwFamily>,
    /// The codec it implements when ffmpeg names it apart from the decoder
    /// or encoder (`(codec av1)` in the listing).
    #[serde(default)]
    pub codec: Option<String>,
    /// ffmpeg's description, for people.
    #[serde(default)]
    pub description: String,
}

fn unknown_encoder() -> VideoEncoder {
    VideoEncoder::Unknown
}

/// What `-h encoder=<name>` says of a video encoder a pass may name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoEncoderDetail {
    /// ffmpeg's name for it.
    #[serde(default)]
    pub name: String,
    #[serde(default = "unknown_encoder")]
    pub encoder: VideoEncoder,
    /// ffmpeg lists `hardware` among its general capabilities.
    #[serde(default)]
    pub hardware: bool,
    /// `Supported hardware devices:` (`vaapi`, `cuda`, ...).
    #[serde(default)]
    pub hardware_devices: Vec<String>,
    /// `Supported pixel formats:`, as listed.
    #[serde(default)]
    pub pixel_formats: Vec<String>,
    /// Bit depths of the listed software pixel formats, ascending
    /// (`[8, 10]`). Hardware surface formats (`vaapi`, `cuda`) have no
    /// depth of their own and add none.
    #[serde(default)]
    pub bit_depths: Vec<u8>,
    /// The named values of its `-profile` option (`main`, `main10`), when
    /// it lists them.
    #[serde(default)]
    pub profiles: Vec<String>,
    /// It lists a `-dolbyvision` option: the encoder writes Dolby Vision
    /// when a pass turns it on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dolby_vision: bool,
}

/// The licence the build is under, from its configure flags, the way
/// ffmpeg's configure decides it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Licence {
    /// No `--enable-gpl`, `--enable-version3` or `--enable-nonfree`.
    Lgpl21OrLater,
    /// `--enable-version3`.
    Lgpl3OrLater,
    /// `--enable-gpl`.
    Gpl2OrLater,
    /// `--enable-gpl --enable-version3`.
    Gpl3OrLater,
    /// `--enable-nonfree`: the build may not be redistributed.
    Nonfree,
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibVersion {
    #[serde(default)]
    pub major: u32,
    #[serde(default)]
    pub minor: u32,
    #[serde(default)]
    pub micro: u32,
}

/// One `-version` library line: `libavcodec 62. 28.101 / 62. 28.101`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryVersion {
    /// `libavcodec`, `libavformat`, ...
    #[serde(default)]
    pub name: String,
    /// The version ffmpeg was built against.
    #[serde(default)]
    pub built: Option<LibVersion>,
    /// The version loaded at run time.
    #[serde(default)]
    pub linked: Option<LibVersion>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FfmpegBuild {
    /// `-buildconf`, one flag per entry, without the flags that carry a
    /// path or a tool's own flags.
    #[serde(default)]
    pub configuration: Vec<String>,
    #[serde(default)]
    pub libraries: Vec<LibraryVersion>,
    #[serde(default)]
    pub licence: Licence,
    /// The `built with` line (`gcc 14.2.0 (Debian 14.2.0-19)`).
    #[serde(default)]
    pub compiler: Option<String>,
}

/// A listing the worker could not read from ffmpeg (it failed to start,
/// exited non-zero or ran past its time limit).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Listing {
    Decoders,
    Encoders,
    /// `-h encoder=<name>` for at least one video encoder.
    EncoderHelp,
    Hwaccels,
    Demuxers,
    Muxers,
    Filters,
    BitstreamFilters,
    Protocols,
    BuildConf,
    #[serde(other)]
    Unknown,
}

/// What the worker's ffmpeg lists. Sent in the check-in, never in a
/// heartbeat.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FfmpegCapabilities {
    #[serde(default)]
    pub decoders: Vec<CodecEntry>,
    #[serde(default)]
    pub encoders: Vec<CodecEntry>,
    /// Detail for each video encoder a pass may name that ffmpeg lists.
    #[serde(default)]
    pub video_encoders: Vec<VideoEncoderDetail>,
    /// Demuxer and muxer names as listed (`matroska,webm`, `mov,mp4,...`).
    #[serde(default)]
    pub demuxers: Vec<String>,
    #[serde(default)]
    pub muxers: Vec<String>,
    #[serde(default)]
    pub filters: Vec<String>,
    #[serde(default)]
    pub bitstream_filters: Vec<String>,
    #[serde(default)]
    pub input_protocols: Vec<String>,
    #[serde(default)]
    pub output_protocols: Vec<String>,
    #[serde(default)]
    pub build: FfmpegBuild,
    /// Listings that could not be read; their sections are empty.
    #[serde(default)]
    pub unavailable: Vec<Listing>,
}

impl FfmpegCapabilities {
    /// Whether this build makes previews: it lists the filters, the
    /// encoders and the muxers every stills pass needs. A listing that was
    /// not read lists nothing. A clip needs more, which its pass checks.
    pub fn makes_previews(&self) -> bool {
        use scryer_transcode_command::{STILL_ENCODER, STILL_FILTERS, STILL_MUXERS, STILL_PART_ENCODER};
        STILL_FILTERS.iter().all(|f| self.filters.iter().any(|n| n == f))
            && [STILL_ENCODER, STILL_PART_ENCODER].iter().all(|c| self.encoders.iter().any(|e| e.name == *c))
            && STILL_MUXERS.iter().all(|m| self.muxers.iter().any(|n| n == m))
    }

    /// Whether this build reads a menu's text: it lists the filters and the
    /// muxer that pass needs. The caller also asks whether it is Scryer's
    /// own build, whose `ocr` filter has the language data and the option
    /// the pass sets.
    pub fn reads_menu_text(&self) -> bool {
        scryer_transcode_command::MENU_TEXT_FILTERS.iter().all(|f| self.filters.iter().any(|n| n == f))
            && self.muxers.iter().any(|n| n == scryer_transcode_command::FIELD_SCAN_MUXER)
    }

    /// Whether it also reads words painted into a page's video
    /// (`MenuText::frames`): it lists the filters that takes as well.
    pub fn reads_menu_frames(&self) -> bool {
        self.reads_menu_text() && scryer_transcode_command::MENU_FRAME_FILTERS.iter().all(|f| self.filters.iter().any(|n| n == f))
    }

    /// Make the free text fit for display: what ffmpeg prints is not ours
    /// to refuse, so it is cleaned before it is sent.
    pub fn scrub(&mut self) {
        let clean = |s: &mut String| crate::text::scrub(s);
        for c in self.decoders.iter_mut().chain(self.encoders.iter_mut()) {
            clean(&mut c.name);
            clean(&mut c.description);
            if let Some(x) = &mut c.codec {
                clean(x)
            }
        }
        for e in &mut self.video_encoders {
            clean(&mut e.name);
            e.hardware_devices.iter_mut().chain(e.pixel_formats.iter_mut()).chain(e.profiles.iter_mut()).for_each(clean);
        }
        let b = &mut self.build;
        b.configuration.iter_mut().for_each(clean);
        b.libraries.iter_mut().for_each(|l| clean(&mut l.name));
        if let Some(x) = &mut b.compiler {
            clean(x)
        }
        self.demuxers
            .iter_mut()
            .chain(self.muxers.iter_mut())
            .chain(self.filters.iter_mut())
            .chain(self.bitstream_filters.iter_mut())
            .chain(self.input_protocols.iter_mut())
            .chain(self.output_protocols.iter_mut())
            .for_each(clean);
    }
}
