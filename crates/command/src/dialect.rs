//! How one ffmpeg release on one OS spells the things that differ between
//! releases and systems.
//!
//! The translator writes everything that is the same everywhere itself and
//! asks the dialect for the rest, through the named shim points of
//! [`Shims`]. A release line is a `Shims` value: [`BASE`] is the spelling
//! of the floor release, and a later line copies it and replaces only the
//! points that changed (`Shims { since: …, forced_idr: …, ..BASE }`), then
//! goes at the end of [`LINES`]. A worker's dialect is the newest line at or
//! below its release; a release newer than every line uses the newest one.
//!
//! The spellings in [`BASE`] were read from ffmpeg's own sources for 8.1
//! and 9.1: the encoder option tables, the hwaccel and log code and the
//! configure checks, cited at each point.

use crate::codes::{self, Refusal, no};
use crate::release::{FFMPEG_FLOOR, FfmpegRelease, Os};
use crate::spec::{HwFamily, VideoEncoder};

/// A hardware decode path: `-hwaccel <name>` and the frame format it hands
/// the encoder (`-hwaccel_output_format`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hwaccel {
    pub name: &'static str,
    pub output_format: &'static str,
}

/// How severe an ffmpeg log line is, as the worker forwards it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Error,
    Warn,
    Debug,
}

/// One release line's spellings. Each field is a shim point.
#[derive(Clone, Copy)]
pub struct Shims {
    /// The first release this line covers.
    pub since: FfmpegRelease,
    /// The ffmpeg encoder name.
    pub encoder_name: fn(VideoEncoder) -> Option<&'static str>,
    /// The encoder option that makes a forced key frame an IDR, where the
    /// encoder has one.
    pub forced_idr: fn(VideoEncoder) -> Option<&'static str>,
    /// The decode path of a hardware family on an OS; None where ffmpeg has
    /// none.
    pub hwaccel: fn(HwFamily, Os) -> Option<Hwaccel>,
    /// The filter that changes the pixel format of a family's decoded
    /// frames on its own device (`<filter>=format=<pixel format>`); None
    /// where the family has no such conversion.
    pub device_format: fn(HwFamily) -> Option<&'static str>,
    /// The device type (`-init_hw_device <type>=…`) of a family whose
    /// encoders take frames on their device only, so frames in memory are
    /// uploaded first; None where the encoders also take frames in memory.
    pub upload_device: fn(HwFamily) -> Option<&'static str>,
    /// The arguments that set ffmpeg's log level and put the level on each
    /// line.
    pub log_level: &'static [&'static str],
    /// One line of ffmpeg's standard error as a level and the text with the
    /// level tag taken out. With `read_failed`, the one place ffmpeg's log
    /// text is read.
    pub classify_log: fn(&str) -> (LogLevel, String),
    /// Whether a classified line says a read of the input failed during
    /// the run. ffmpeg then ends the input as if it were whole and still
    /// exits 0, so this line is the only sign the output is cut short.
    pub read_failed: fn(LogLevel, &str) -> bool,
    /// The [`crate::faults`] code a raw line of standard error names, if
    /// any. An encoder's own lines (x265's) carry no ffmpeg level tag, so
    /// this reads the line as it arrives.
    pub fault: fn(&str) -> Option<&'static str>,
}

/// The ffmpeg encoder names (`libavcodec/allcodecs.c`). ffmpeg has no AV1
/// VideoToolbox encoder, so there is none here either.
fn base_encoder_name(e: VideoEncoder) -> Option<&'static str> {
    use VideoEncoder::*;
    Some(match e {
        SvtAv1 => "libsvtav1",
        Aom => "libaom-av1",
        X265 => "libx265",
        Av1Vaapi => "av1_vaapi",
        HevcVaapi => "hevc_vaapi",
        Av1Qsv => "av1_qsv",
        HevcQsv => "hevc_qsv",
        Av1Nvenc => "av1_nvenc",
        HevcNvenc => "hevc_nvenc",
        HevcVideotoolbox => "hevc_videotoolbox",
        Av1Vulkan => "av1_vulkan",
        HevcVulkan => "hevc_vulkan",
        Av1Amf => "av1_amf",
        HevcAmf => "hevc_amf",
        X264 => "libx264",
        H264Vaapi => "h264_vaapi",
        H264Qsv => "h264_qsv",
        H264Nvenc => "h264_nvenc",
        H264Videotoolbox => "h264_videotoolbox",
        H264Vulkan => "h264_vulkan",
        H264Amf => "h264_amf",
        Unknown => return None,
    })
}

/// libx265, libx264 and NVENC spell it `forced-idr` (`libx265.c`,
/// `libx264.c`, `nvenc_hevc.c`, `nvenc_h264.c`, `nvenc_av1.c`); QSV and AMF
/// `forced_idr` (`qsvenc.h`, `amfenc_hevc.c`, `amfenc_h264.c`,
/// `amfenc_av1.c`). SVT-AV1 and libaom make every forced key frame a key
/// frame; VAAPI, VideoToolbox and Vulkan have no such option.
fn base_forced_idr(e: VideoEncoder) -> Option<&'static str> {
    use VideoEncoder::*;
    match e {
        X265 | X264 | Av1Nvenc | HevcNvenc | H264Nvenc => Some("-forced-idr"),
        Av1Qsv | HevcQsv | H264Qsv | Av1Amf | HevcAmf | H264Amf => Some("-forced_idr"),
        _ => None,
    }
}

/// D3D11VA is Windows only (configure: `d3d11va_deps`, the
/// `ID3D11VideoDecoder` check against `windows.h d3d11.h`), and AMF decodes
/// through it. VideoToolbox is the macOS framework (configure: the
/// `VideoToolbox/VideoToolbox.h` checks).
fn base_hwaccel(f: HwFamily, os: Os) -> Option<Hwaccel> {
    let h = |name, output_format| Some(Hwaccel { name, output_format });
    match (f, os) {
        (HwFamily::Vaapi, _) => h("vaapi", "vaapi"),
        (HwFamily::Qsv, _) => h("qsv", "qsv"),
        (HwFamily::Nvenc, _) => h("cuda", "cuda"),
        (HwFamily::Vulkan, _) => h("vulkan", "vulkan"),
        (HwFamily::Videotoolbox, Os::Macos) => h("videotoolbox", "videotoolbox_vld"),
        (HwFamily::Amf, Os::Windows) => h("d3d11va", "d3d11"),
        _ => None,
    }
}

/// Each filter's `format` option names the pixel format of the frames it
/// puts out, still on the device: `scale_vaapi` (`vf_scale_vaapi.c`),
/// `vpp_qsv` (`vf_vpp_qsv.c`), `scale_cuda` (`vf_scale_cuda.c`) and
/// `scale_d3d11` (`vf_scale_d3d11.c`, ffmpeg 8.0 on; the frames AMF's
/// D3D11VA decode hands over). `scale_vulkan` converts only from RGB
/// (`scale_vulkan_init`), and `scale_vt` has no format option, so Vulkan
/// and VideoToolbox have none.
fn base_device_format(f: HwFamily) -> Option<&'static str> {
    match f {
        HwFamily::Vaapi => Some("scale_vaapi"),
        HwFamily::Qsv => Some("vpp_qsv"),
        HwFamily::Nvenc => Some("scale_cuda"),
        HwFamily::Amf => Some("scale_d3d11"),
        HwFamily::Videotoolbox | HwFamily::Vulkan | HwFamily::Unknown => None,
    }
}

/// The VAAPI and Vulkan encoders list only their device's frames
/// (`HW_CONFIG_ENCODER_FRAMES` alone in `vaapi_encode.c` and
/// `vulkan_encode.c`, and only that pixel format), and ffmpeg's command
/// line uploads nothing by itself. NVENC, QSV, AMF and VideoToolbox also
/// take frames in memory (`ff_nvenc_pix_fmts`, `qsvenc_*.c`,
/// `ff_amf_pix_fmts`, `hevc_pix_fmts` in `videotoolboxenc.c`, each with
/// P010).
fn base_upload_device(f: HwFamily) -> Option<&'static str> {
    match f {
        HwFamily::Vaapi => Some("vaapi"),
        HwFamily::Vulkan => Some("vulkan"),
        _ => None,
    }
}

/// `-loglevel level+info`: the `level` flag puts `[<level>] ` on the first
/// line of each message (`fftools/opt_common.c` `opt_loglevel`,
/// `libavutil/log.c` `format_line`). Without a leading `+` the flags are
/// set, not added to, so ffmpeg's own collapsing of repeated lines is off
/// and every line arrives; the worker collapses them itself.
const BASE_LOG_LEVEL: &[&str] = &["-loglevel", "level+info"];

/// The tags `get_level_str` in `libavutil/log.c` writes.
fn level_of(tag: &str) -> Option<LogLevel> {
    Some(match tag {
        "panic" | "fatal" | "error" => LogLevel::Error,
        "warning" => LogLevel::Warn,
        "info" | "verbose" | "debug" | "trace" => LogLevel::Debug,
        _ => return None,
    })
}

/// A line is `[<parent> @ <ptr>] [<context> @ <ptr>] [<level>] text`, each
/// part optional (`format_line`). The level tag is found among the leading
/// bracket groups only; a line without one (the rest of a message, a
/// progress line) is Debug.
fn base_classify_log(line: &str) -> (LogLevel, String) {
    let mut at = 0;
    while let Some(rest) = line[at..].strip_prefix('[') {
        let Some(end) = rest.find("] ") else { break };
        let tag = &rest[..end];
        let next = at + 1 + end + 2;
        if let Some(level) = level_of(tag) {
            return (level, format!("{}{}", &line[..at], &line[next..]));
        }
        if !tag.contains(" @ ") {
            break;
        }
        at = next;
    }
    (LogLevel::Debug, line.to_string())
}

/// `input_thread` in `fftools/ffmpeg_demux.c` logs this at error level
/// when `av_read_frame` fails with anything but end of file, then (without
/// `-xerror`) treats the input as ended and exits 0. The line follows the
/// demuxer's context tag (`[in#0/matroska @ 0x...] `).
const DEMUX_READ_ERROR: &str = "Error during demuxing: ";

fn base_read_failed(level: LogLevel, text: &str) -> bool {
    level == LogLevel::Error && text.contains(DEMUX_READ_ERROR)
}

/// x265's own log line (`x265 [error]: ` then the message, x265 4.x) when
/// it opens a Dolby Vision 8.1 encode with no mastering display. ffmpeg's libx265 hands x265 the first
/// frame's mastering display, so a source without one ends here, at open,
/// however often the pass runs.
const X265_DOLBY_VISION_NO_MASTERING: (&str, &str) = ("x265 [error]: Dolby Vision profile - ", " requires Mastering display color volume information");

/// `seek_to_start` in `fftools/ffmpeg_demux.c` logs this at warning level,
/// in the input's context (`[in#0/mpegts @ 0x...] `), when an input `-ss`
/// cannot seek; it then reads on from where the input is.
const INPUT_SEEK_FAILED: &str = "could not seek to position ";

fn base_fault(line: &str) -> Option<&'static str> {
    let line = line.trim_end();
    let (start, end) = X265_DOLBY_VISION_NO_MASTERING;
    if line.starts_with(start) && line.ends_with(end) {
        return Some(crate::faults::DOLBY_VISION_NEEDS_MASTERING_DISPLAY);
    }
    let (level, text) = base_classify_log(line);
    let seek_failed = level == LogLevel::Warn
        && text
            .strip_prefix("[in#")
            .and_then(|rest| rest.split_once("] "))
            .is_some_and(|(context, said)| context.contains(" @ ") && said.starts_with(INPUT_SEEK_FAILED));
    seek_failed.then_some(crate::faults::INPUT_SEEK_FAILED)
}

/// ffmpeg 8.1, the floor; 9.1 spells everything the same.
pub const BASE: Shims = Shims {
    since: FFMPEG_FLOOR,
    encoder_name: base_encoder_name,
    forced_idr: base_forced_idr,
    hwaccel: base_hwaccel,
    device_format: base_device_format,
    upload_device: base_upload_device,
    log_level: BASE_LOG_LEVEL,
    classify_log: base_classify_log,
    read_failed: base_read_failed,
    fault: base_fault,
};

/// Every release line, oldest first.
pub const LINES: &[Shims] = &[BASE];

/// The spelling for one worker's ffmpeg and OS.
#[derive(Clone, Copy)]
pub struct Dialect {
    pub release: FfmpegRelease,
    pub os: Os,
    shims: &'static Shims,
}

impl std::fmt::Debug for Dialect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Dialect(ffmpeg {} on {:?}, line {})", self.release, self.os, self.shims.since)
    }
}

impl Dialect {
    /// The dialect of a worker's ffmpeg. An unknown release, one below the
    /// floor, or an OS no line covers has none.
    pub fn for_build(release: Option<FfmpegRelease>, os: Os) -> Result<Dialect, Refusal> {
        let Some(release) = release else { return no(codes::DIALECT, "the worker's ffmpeg release is unknown") };
        if os == Os::Unknown {
            return no(codes::DIALECT, "the worker's OS is not one a dialect covers");
        }
        match LINES.iter().rev().find(|l| l.since <= release) {
            Some(shims) => Ok(Dialect { release, os, shims }),
            None => no(codes::DIALECT, format!("ffmpeg {release} is below the floor {FFMPEG_FLOOR}")),
        }
    }

    /// The release line in use.
    pub fn line(&self) -> FfmpegRelease {
        self.shims.since
    }

    pub fn encoder_name(&self, e: VideoEncoder) -> Option<&'static str> {
        (self.shims.encoder_name)(e)
    }

    /// The encoder an ffmpeg encoder name stands for, if it is one a pass may
    /// name.
    pub fn encoder_by_name(&self, name: &str) -> Option<VideoEncoder> {
        VideoEncoder::ALL.into_iter().find(|e| self.encoder_name(*e) == Some(name))
    }

    pub fn forced_idr(&self, e: VideoEncoder) -> Option<&'static str> {
        (self.shims.forced_idr)(e)
    }

    pub fn hwaccel(&self, f: HwFamily) -> Option<Hwaccel> {
        (self.shims.hwaccel)(f, self.os)
    }

    pub fn device_format(&self, f: HwFamily) -> Option<&'static str> {
        (self.shims.device_format)(f)
    }

    pub fn upload_device(&self, f: HwFamily) -> Option<&'static str> {
        (self.shims.upload_device)(f)
    }

    pub fn log_level(&self) -> &'static [&'static str] {
        self.shims.log_level
    }

    pub fn classify_log(&self, line: &str) -> (LogLevel, String) {
        (self.shims.classify_log)(line)
    }

    /// Whether a line [`Self::classify_log`] classified says a read of the
    /// input failed during the run.
    pub fn read_failed(&self, level: LogLevel, text: &str) -> bool {
        (self.shims.read_failed)(level, text)
    }

    /// The [`crate::faults`] code a raw line of ffmpeg's standard error
    /// names, if any.
    pub fn fault(&self, line: &str) -> Option<&'static str> {
        (self.shims.fault)(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const V81: FfmpegRelease = FfmpegRelease { major: 8, minor: 1 };
    const V91: FfmpegRelease = FfmpegRelease { major: 9, minor: 1 };

    #[test]
    fn a_dialect_needs_a_known_release_at_the_floor_and_a_known_os() {
        for os in [Os::Linux, Os::Macos, Os::Windows] {
            for r in [V81, V91, FfmpegRelease { major: 8, minor: 2 }, FfmpegRelease { major: 12, minor: 0 }] {
                assert_eq!(Dialect::for_build(Some(r), os).unwrap().line(), V81, "{r} {os:?}");
            }
            for r in [Some(FfmpegRelease { major: 8, minor: 0 }), Some(FfmpegRelease { major: 7, minor: 1 }), None] {
                assert_eq!(Dialect::for_build(r, os).unwrap_err().code, codes::DIALECT);
            }
        }
        assert_eq!(Dialect::for_build(Some(V91), Os::Unknown).unwrap_err().code, codes::DIALECT);
    }

    /// Lines are oldest first and the first is the floor, so every release
    /// at or above the floor has exactly one line.
    #[test]
    fn release_lines_are_ordered_from_the_floor() {
        assert_eq!(LINES[0].since, FFMPEG_FLOOR);
        assert!(LINES.windows(2).all(|w| w[0].since < w[1].since));
    }

    #[test]
    fn every_encoder_has_one_name() {
        let d = Dialect::for_build(Some(V91), Os::Linux).unwrap();
        let names: Vec<&str> = VideoEncoder::ALL.iter().map(|e| d.encoder_name(*e).unwrap()).collect();
        let mut sorted = names.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), names.len());
        for (e, n) in VideoEncoder::ALL.iter().zip(&names) {
            assert_eq!(d.encoder_by_name(n), Some(*e));
            assert_eq!(HwFamily::of_encoder(n), e.family(), "{n}");
        }
        assert_eq!(d.encoder_name(VideoEncoder::Unknown), None);
        assert_eq!(d.encoder_by_name("libx264rgb"), None);
    }

    /// The OS shim point: AMF decodes through D3D11VA, which ffmpeg builds on
    /// Windows only; VideoToolbox exists on macOS only. The other families
    /// keep one spelling everywhere.
    #[test]
    fn hardware_decode_follows_the_os() {
        let on = |os| Dialect::for_build(Some(V81), os).unwrap();
        assert_eq!(on(Os::Windows).hwaccel(HwFamily::Amf), Some(Hwaccel { name: "d3d11va", output_format: "d3d11" }));
        assert_eq!(on(Os::Linux).hwaccel(HwFamily::Amf), None);
        assert_eq!(on(Os::Macos).hwaccel(HwFamily::Amf), None);
        assert_eq!(on(Os::Macos).hwaccel(HwFamily::Videotoolbox), Some(Hwaccel { name: "videotoolbox", output_format: "videotoolbox_vld" }));
        assert_eq!(on(Os::Linux).hwaccel(HwFamily::Videotoolbox), None);
        assert_eq!(on(Os::Windows).hwaccel(HwFamily::Videotoolbox), None);
        for os in [Os::Linux, Os::Macos, Os::Windows] {
            assert_eq!(on(os).hwaccel(HwFamily::Nvenc), Some(Hwaccel { name: "cuda", output_format: "cuda" }));
            assert_eq!(on(os).hwaccel(HwFamily::Unknown), None);
        }
    }

    #[test]
    fn forced_idr_is_spelt_per_encoder() {
        let d = Dialect::for_build(Some(V81), Os::Linux).unwrap();
        use VideoEncoder::*;
        for (e, want) in [
            (X265, Some("-forced-idr")),
            (HevcNvenc, Some("-forced-idr")),
            (Av1Nvenc, Some("-forced-idr")),
            (HevcQsv, Some("-forced_idr")),
            (Av1Qsv, Some("-forced_idr")),
            (HevcAmf, Some("-forced_idr")),
            (Av1Amf, Some("-forced_idr")),
            (SvtAv1, None),
            (Aom, None),
            (HevcVaapi, None),
            (HevcVideotoolbox, None),
            (HevcVulkan, None),
            (X264, Some("-forced-idr")),
            (H264Nvenc, Some("-forced-idr")),
            (H264Qsv, Some("-forced_idr")),
            (H264Amf, Some("-forced_idr")),
            (H264Vaapi, None),
            (H264Videotoolbox, None),
            (H264Vulkan, None),
        ] {
            assert_eq!(d.forced_idr(e), want, "{e:?}");
        }
    }

    /// Lines as ffmpeg writes them with `-loglevel level+info` (no colour:
    /// standard error is a pipe).
    #[test]
    fn log_lines_are_classified_by_their_level_tag() {
        let d = Dialect::for_build(Some(V91), Os::Linux).unwrap();
        assert_eq!(d.log_level(), ["-loglevel", "level+info"]);
        for (line, level, text) in [
            ("[fatal] Error opening input files: Invalid data", LogLevel::Error, "Error opening input files: Invalid data"),
            ("[panic] Assertion failed", LogLevel::Error, "Assertion failed"),
            ("[error] Conversion failed!", LogLevel::Error, "Conversion failed!"),
            ("[libx265 @ 0x7f8e4c000b80] [warning] VBV underflow", LogLevel::Warn, "[libx265 @ 0x7f8e4c000b80] VBV underflow"),
            (
                "[vost#0:0/libx265 @ 0x6000] [enc:libx265 @ 0x6001] [error] Error while opening encoder",
                LogLevel::Error,
                "[vost#0:0/libx265 @ 0x6000] [enc:libx265 @ 0x6001] Error while opening encoder",
            ),
            ("[hevc @ 0x1] [warning] [warning] doubled", LogLevel::Warn, "[hevc @ 0x1] [warning] doubled"),
            ("[info] Stream mapping:", LogLevel::Debug, "Stream mapping:"),
            ("[matroska,webm @ 0x55] [verbose] Opening input", LogLevel::Debug, "[matroska,webm @ 0x55] Opening input"),
            ("[debug] probing", LogLevel::Debug, "probing"),
            ("[info] frame=  240 fps= 60 q=28.0 size=N/A", LogLevel::Debug, "frame=  240 fps= 60 q=28.0 size=N/A"),
            ("  Stream #0:0 -> #0:0 (hevc (native) -> av1 (libsvtav1))", LogLevel::Debug, "  Stream #0:0 -> #0:0 (hevc (native) -> av1 (libsvtav1))"),
            ("[out#0/matroska @ 0x2] text with [error] later", LogLevel::Debug, "[out#0/matroska @ 0x2] text with [error] later"),
            ("[notalevel] [error] after a tag that is not a context", LogLevel::Debug, "[notalevel] [error] after a tag that is not a context"),
            ("[error]no space", LogLevel::Debug, "[error]no space"),
            ("[warning] ", LogLevel::Warn, ""),
            ("", LogLevel::Debug, ""),
            ("[", LogLevel::Debug, "["),
        ] {
            assert_eq!(d.classify_log(line), (level, text.to_string()), "{line:?}");
        }
    }

    /// ffmpeg's line for a failed input read, as it arrives; not the same
    /// words at a lower level, and not other errors.
    #[test]
    fn a_failed_input_read_is_recognised() {
        for v in [V81, V91] {
            let d = Dialect::for_build(Some(v), Os::Linux).unwrap();
            let read = |line: &str| {
                let (level, text) = d.classify_log(line);
                d.read_failed(level, &text)
            };
            assert!(read("[in#0/matroska @ 0x6000] [error] Error during demuxing: Input/output error"));
            assert!(read("[in#0/mov @ 0x1] [error] Error during demuxing: Operation timed out"));
            assert!(!read("[in#0/matroska @ 0x6000] [warning] Error during demuxing: Input/output error"));
            assert!(!read("[in#0/matroska @ 0x6000] [verbose] EOF while reading input"));
            assert!(!read("[fatal] Error opening input files: Invalid data"));
            assert!(!read("Error during demuxing: Input/output error"), "an untagged line is debug");
        }
    }

    /// x265's own refusal of Dolby Vision 8.1 without a mastering display,
    /// as it arrives on ffmpeg's standard error; not other x265 errors and
    /// not ffmpeg's own line that follows it.
    /// ffmpeg's line for an input `-ss` it could not carry out, as it
    /// arrives; not the same words at another level or from another context.
    #[test]
    fn a_failed_input_seek_is_a_fault() {
        for v in [V81, V91] {
            let d = Dialect::for_build(Some(v), Os::Linux).unwrap();
            assert_eq!(d.fault("[in#0/mpegts @ 0x579942a54d00] [warning] could not seek to position 4799.000"), Some(crate::faults::INPUT_SEEK_FAILED));
            assert_eq!(d.fault("[in#1/mpeg @ 0x1] [warning] could not seek to position 12.500\r"), Some(crate::faults::INPUT_SEEK_FAILED));
            assert_eq!(d.fault("[in#0/mpegts @ 0x1] [info] could not seek to position 4799.000"), None);
            assert_eq!(d.fault("[out#0/mp4 @ 0x1] [warning] could not seek to position 1.000"), None);
            assert_eq!(d.fault("[warning] could not seek to position 1.000"), None);
            assert_eq!(d.fault("[in#0/mpegts @ 0x1] [warning] Could not find codec parameters for stream 5"), None);
        }
    }

    #[test]
    fn x265_refusing_dolby_vision_without_a_mastering_display_is_a_fault() {
        for v in [V81, V91] {
            let d = Dialect::for_build(Some(v), Os::Linux).unwrap();
            assert_eq!(
                d.fault("x265 [error]: Dolby Vision profile - 8.1 requires Mastering display color volume information"),
                Some(crate::faults::DOLBY_VISION_NEEDS_MASTERING_DISPLAY)
            );
            assert_eq!(
                d.fault("x265 [error]: Dolby Vision profile - 8.1 requires Mastering display color volume information\r"),
                Some(crate::faults::DOLBY_VISION_NEEDS_MASTERING_DISPLAY)
            );
            assert_eq!(d.fault("x265 [error]: Dolby Vision requires VBV settings to enable HRD"), None);
            assert_eq!(d.fault("x265 [warning]: Turning on repeat-headers for HDR compatibility"), None);
            assert_eq!(d.fault("[libx265 @ 0x7c4ac58000] [error] Cannot open libx265 encoder."), None);
            assert_eq!(
                d.fault("[in#0/matroska @ 0x1] [error] Dolby Vision profile - 8.1 requires Mastering display color volume information"),
                None,
                "only x265's own line"
            );
        }
    }
}
