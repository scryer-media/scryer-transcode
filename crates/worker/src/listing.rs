//! Readers for ffmpeg's own listings, for the check-in's capabilities.
//!
//! Each reader is tolerant: a line it cannot read is skipped, never an
//! error, and a listing with no table gives an empty list. They read the
//! listing tables, never ffmpeg's log text.

use scryer_transcode_command::VideoEncoder;
use scryer_transcode_link::checkin::{CodecEntry, LibVersion, LibraryVersion, Licence, MediaKind, VideoEncoderDetail};
use scryer_transcode_link::messages::HwFamily;

/// Lines after the first one that starts (after spaces) with `-`s only.
fn after_rule(text: &str) -> impl Iterator<Item = &str> {
    text.lines().skip_while(|l| !is_rule(l)).skip(1)
}

fn is_rule(l: &str) -> bool {
    let t = l.trim();
    t.len() >= 2 && t.bytes().all(|b| b == b'-')
}

/// Name suffixes of ffmpeg's hardware codec wrappers.
const HARDWARE_SUFFIXES: &[&str] =
    &["vaapi", "qsv", "nvenc", "cuvid", "videotoolbox", "vulkan", "amf", "mediacodec", "v4l2m2m", "mmal", "rkmpp", "mf", "d3d12va", "omx", "oh"];

/// The hardware family of a codec name: the encoder families, and CUVID
/// (NVIDIA's decoders) as NVENC's.
pub fn codec_family(name: &str) -> Option<HwFamily> {
    HwFamily::of_encoder(name).or_else(|| name.ends_with("_cuvid").then_some(HwFamily::Nvenc))
}

/// `-decoders` and `-encoders`: lines like ` V....D libsvtav1   SVT-AV1 ...
/// (codec av1)` after the legend.
pub fn codec_entries(text: &str) -> Vec<CodecEntry> {
    after_rule(text)
        .filter_map(|l| {
            let l = l.trim();
            let (flags, rest) = l.split_once(char::is_whitespace)?;
            if flags.is_empty() || !flags.chars().all(|c| "VASDTFXB.".contains(c)) {
                return None;
            }
            let rest = rest.trim_start();
            let (name, description) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            let description = description.trim().to_string();
            let f: Vec<char> = flags.chars().collect();
            let kind = match f[0] {
                'V' => MediaKind::Video,
                'A' => MediaKind::Audio,
                'S' => MediaKind::Subtitle,
                'D' => MediaKind::Data,
                'T' => MediaKind::Attachment,
                _ => MediaKind::Unknown,
            };
            let codec = description
                .strip_suffix(')')
                .and_then(|d| d.rsplit_once("(codec "))
                .map(|(_, c)| c.trim().to_string())
                .filter(|c| !c.is_empty() && !c.contains(char::is_whitespace));
            Some(CodecEntry {
                name: name.to_string(),
                kind,
                frame_threads: f.get(1) == Some(&'F'),
                slice_threads: f.get(2) == Some(&'S'),
                experimental: f.get(3) == Some(&'X'),
                hardware: name.rsplit_once('_').is_some_and(|(_, s)| HARDWARE_SUFFIXES.contains(&s)),
                family: codec_family(name),
                codec,
                description,
            })
        })
        .collect()
}

/// The words after `label` on the line that starts with it.
fn words_after<'a>(text: &'a str, label: &str) -> Vec<&'a str> {
    text.lines().find_map(|l| l.trim_start().strip_prefix(label)).map(|r| r.split_whitespace().collect()).unwrap_or_default()
}

/// The named values listed under the `-profile` option.
fn profiles(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut lines = text.lines().skip_while(|l| !l.trim_start().starts_with("-profile ")).skip(1);
    for l in lines.by_ref() {
        // Values are indented further than options and do not start with `-`.
        let t = l.trim_start();
        if t.is_empty() || t.starts_with('-') || l.len() - t.len() < 4 {
            break;
        }
        if let Some(name) = t.split_whitespace().next()
            && !out.iter().any(|p| p == name)
        {
            out.push(name.to_string());
        }
    }
    out
}

/// Surface formats of hardware frames: no bit depth of their own.
const HW_FORMATS: &[&str] = &[
    "vaapi",
    "vaapi_vld",
    "qsv",
    "cuda",
    "vdpau",
    "videotoolbox_vld",
    "videotoolbox",
    "vulkan",
    "d3d11",
    "d3d11va_vld",
    "d3d12",
    "dxva2_vld",
    "drm_prime",
    "opencl",
    "mediacodec",
    "mmal",
    "amf",
    "ohcodec",
];

/// Software formats named by their depth.
const NAMED_DEPTH: &[(&str, u8)] = &[
    ("p010", 10),
    ("p012", 12),
    ("p016", 16),
    ("p210", 10),
    ("p212", 12),
    ("p216", 16),
    ("p410", 10),
    ("p412", 12),
    ("p416", 16),
    ("y210", 10),
    ("y212", 12),
    ("y216", 16),
    ("xv30", 10),
    ("xv36", 12),
    ("xv48", 16),
    ("v30x", 10),
    ("x2rgb10", 10),
    ("x2bgr10", 10),
    ("rgb48", 16),
    ("bgr48", 16),
    ("rgba64", 16),
    ("bgra64", 16),
    ("ayuv64", 16),
    ("nv20", 10),
];

const EIGHT_BIT: &[&str] = &[
    "nv12", "nv21", "nv16", "nv24", "nv42", "rgb24", "bgr24", "rgba", "bgra", "argb", "abgr", "rgb0", "bgr0", "0rgb", "0bgr", "yuyv422", "uyvy422", "yvyu422",
    "ayuv", "vuya", "vuyx", "uyva", "pal8",
];

/// The bit depth per component of a pixel format name; `None` for
/// hardware surfaces, float formats and names this reader does not know.
pub fn bit_depth(fmt: &str) -> Option<u8> {
    if HW_FORMATS.contains(&fmt) {
        return None;
    }
    let base = fmt.strip_suffix("le").or_else(|| fmt.strip_suffix("be")).unwrap_or(fmt);
    if let Some((_, d)) = NAMED_DEPTH.iter().find(|(p, _)| base.starts_with(p)) {
        return Some(*d);
    }
    if EIGHT_BIT.contains(&base) {
        return Some(8);
    }
    let digits = |s: &str| -> Option<u8> {
        if s.is_empty() {
            return Some(8);
        }
        s.bytes().all(|b| b.is_ascii_digit()).then(|| s.parse().ok()).flatten().filter(|d| (1..=32).contains(d))
    };
    if let Some(rest) = base.strip_prefix("gray").or_else(|| base.strip_prefix("ya")) {
        return digits(rest);
    }
    if (base.starts_with("yuv") || base.starts_with("gbr"))
        && let Some(i) = base.rfind('p')
    {
        return digits(&base[i + 1..]);
    }
    None
}

/// `-h encoder=<name>`: `None` when ffmpeg printed no `Encoder <name>`
/// header (it does not know the name).
pub fn encoder_help(text: &str, name: &str, encoder: VideoEncoder) -> Option<VideoEncoderDetail> {
    let header = format!("Encoder {name} ");
    text.lines().find(|l| l.starts_with(&header) || l.trim_end() == format!("Encoder {name}:"))?;
    let pixel_formats: Vec<String> = words_after(text, "Supported pixel formats:").into_iter().map(str::to_string).collect();
    let mut bit_depths: Vec<u8> = pixel_formats.iter().filter_map(|f| bit_depth(f)).collect();
    bit_depths.sort_unstable();
    bit_depths.dedup();
    Some(VideoEncoderDetail {
        name: name.to_string(),
        encoder,
        hardware: words_after(text, "General capabilities:").contains(&"hardware"),
        hardware_devices: words_after(text, "Supported hardware devices:").into_iter().map(str::to_string).collect(),
        pixel_formats,
        bit_depths,
        profiles: profiles(text),
    })
}

/// `-demuxers` or `-muxers`: names whose flag column holds `want` (`D` or
/// `E`). The flag column's width is read from the legend (` D.. = ...`).
pub fn format_names(text: &str, want: char) -> Vec<String> {
    let width = text
        .lines()
        .take_while(|l| !is_rule(l))
        .find_map(|l| {
            let t = l.trim_start();
            let (flags, rest) = t.split_once(' ')?;
            (rest.trim_start().starts_with('=') && flags.starts_with('D') && flags.chars().all(|c| c == 'D' || c == '.')).then_some(flags.len())
        })
        .unwrap_or(3);
    after_rule(text)
        .filter_map(|l| {
            let l = l.strip_prefix(' ')?;
            let cut = l.char_indices().nth(width).map_or(l.len(), |(i, _)| i);
            let (flags, rest) = l.split_at(cut);
            if !flags.chars().all(|c| "DEd. ".contains(c)) || !flags.contains(want) {
                return None;
            }
            rest.split_whitespace().next().map(str::to_string)
        })
        .collect()
}

/// `-filters`: ` TS aap  AA->A  Apply ...`.
pub fn filter_names(text: &str) -> Vec<String> {
    after_rule(text)
        .filter_map(|l| {
            let mut t = l.split_whitespace();
            let (_flags, name, io) = (t.next()?, t.next()?, t.next()?);
            io.contains("->").then(|| name.to_string())
        })
        .collect()
}

/// `-bsfs`: one name a line after `Bitstream filters:`.
pub fn bsf_names(text: &str) -> Vec<String> {
    text.lines()
        .skip_while(|l| !l.starts_with("Bitstream filters"))
        .skip(1)
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.contains(char::is_whitespace))
        .map(str::to_string)
        .collect()
}

/// `-protocols`: (input, output) names.
pub fn protocol_names(text: &str) -> (Vec<String>, Vec<String>) {
    let (mut input, mut output) = (Vec::new(), Vec::new());
    let mut into: Option<&mut Vec<String>> = None;
    for l in text.lines() {
        let t = l.trim();
        match t {
            "Input:" => into = Some(&mut input),
            "Output:" => into = Some(&mut output),
            "" => {}
            _ if t.contains(char::is_whitespace) || t.ends_with(':') => {}
            _ => {
                if let Some(v) = into.as_deref_mut() {
                    v.push(t.to_string());
                }
            }
        }
    }
    (input, output)
}

/// Configure options whose value is a path, a tool or a tool's own flags:
/// left out whatever their value.
const DROPPED_OPTIONS: &[&str] = &[
    "--prefix",
    "--bindir",
    "--datadir",
    "--docdir",
    "--libdir",
    "--shlibdir",
    "--incdir",
    "--mandir",
    "--pkgconfigdir",
    "--sysroot",
    "--sysinclude",
    "--cross-prefix",
    "--target-path",
    "--target-exec",
    "--tempprefix",
    "--env",
    "--pkg-config",
    "--pkg-config-flags",
    "--extra-cflags",
    "--extra-cxxflags",
    "--extra-objcflags",
    "--extra-ldflags",
    "--extra-ldexeflags",
    "--extra-ldsoflags",
    "--extra-libs",
    "--host-cflags",
    "--host-cppflags",
    "--host-ldflags",
    "--host-extralibs",
    "--host-ld",
    "--host-cc",
    "--optflags",
    "--nvccflags",
    "--nvcc",
    "--x86asmexe",
    "--valgrind",
    "--doxygen",
    "--ar",
    "--as",
    "--ld",
    "--nm",
    "--ranlib",
    "--strip",
    "--windres",
    "--dep-cc",
    "--objcc",
    "--cxx",
    "--stdc",
    "--stdcxx",
];

/// `-buildconf`: the configure flags, one per line under `configuration:`.
/// Flags that may carry a path are left out: every option in
/// [`DROPPED_OPTIONS`], and any other `--name=value` whose value is not a
/// plain token (letters, digits, `._+-,`). Feature flags stay.
pub fn configure_flags(text: &str) -> Vec<String> {
    text.lines()
        .skip_while(|l| l.trim() != "configuration:")
        .skip(1)
        .map(str::trim)
        .filter(|f| f.starts_with("--"))
        .filter(|f| {
            let (name, value) = f.split_once('=').unwrap_or((f, ""));
            let plain = |s: &str| s.chars().all(|c| c.is_ascii_alphanumeric() || "._+-,".contains(c));
            !DROPPED_OPTIONS.contains(&name) && plain(name) && plain(value)
        })
        .map(str::to_string)
        .collect()
}

/// The licence ffmpeg's configure gives these flags.
pub fn licence(flags: &[String]) -> Licence {
    let has = |f: &str| flags.iter().any(|x| x == f);
    match (has("--enable-nonfree"), has("--enable-gpl"), has("--enable-version3")) {
        (true, _, _) => Licence::Nonfree,
        (false, true, true) => Licence::Gpl3OrLater,
        (false, true, false) => Licence::Gpl2OrLater,
        (false, false, true) => Licence::Lgpl3OrLater,
        (false, false, false) => Licence::Lgpl21OrLater,
    }
}

fn lib_version(s: &str) -> Option<LibVersion> {
    let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    let mut p = s.split('.').map(|n| n.parse::<u32>().ok());
    let v = LibVersion { major: p.next()??, minor: p.next()??, micro: p.next()?? };
    p.next().is_none().then_some(v)
}

/// `-version`: the library lines (`libavcodec 62. 28.101 / 62. 28.101`)
/// and the `built with` line.
pub fn version_info(text: &str) -> (Vec<LibraryVersion>, Option<String>) {
    let libraries = text
        .lines()
        .filter_map(|l| {
            let (name, rest) = l.trim().split_once(char::is_whitespace)?;
            if !name.starts_with("lib") || !name.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return None;
            }
            let (built, linked) = rest.split_once('/').unwrap_or((rest, ""));
            let built = lib_version(built)?;
            Some(LibraryVersion { name: name.to_string(), built: Some(built), linked: lib_version(linked) })
        })
        .collect();
    let compiler = text.lines().find_map(|l| l.strip_prefix("built with ")).map(|c| c.trim().to_string()).filter(|c| !c.is_empty());
    (libraries, compiler)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Shaped exactly like ffmpeg 8.1's listings (synthetic subsets).
    const DECODERS: &str = "Decoders:
 V..... = Video
 A..... = Audio
 S..... = Subtitle
 .F.... = Frame-level multithreading
 ..S... = Slice-level multithreading
 ...X.. = Codec is experimental
 ....B. = Supports draw_horiz_band
 .....D = Supports direct rendering method 1
 ------
 V....D 012v                 Uncompressed 4:2:2 10-bit
 VFS..D h264                 H.264 / AVC / MPEG-4 AVC / MPEG-4 part 10
 V..... h264_cuvid           Nvidia CUVID H264 decoder (codec h264)
 V....D av1_qsv              AV1 video (Intel Quick Sync Video acceleration) (codec av1)
 V....D libdav1d             dav1d AV1 decoder by VideoLAN (codec av1)
 A....D aac                  AAC (Advanced Audio Coding)
 A..X.D adpcm_strange        Something experimental
 S..... ass                  ASS (Advanced SubStation Alpha) subtitle (codec ass)
 D..... bin_data             binary data
 T..... ttf                  TrueType font
not a codec line
 V....D
";

    const ENCODERS: &str = "Encoders:
 V..... = Video
 A..... = Audio
 S..... = Subtitle
 .F.... = Frame-level multithreading
 ..S... = Slice-level multithreading
 ...X.. = Codec is experimental
 ....B. = Supports draw_horiz_band
 .....D = Supports direct rendering method 1
 ------
 V....D libsvtav1            SVT-AV1(Scalable Video Technology for AV1) encoder (codec av1)
 V....D libx264              libx264 H.264 / AVC / MPEG-4 AVC / MPEG-4 part 10 (codec h264)
 V....D hevc_vaapi           H.265/HEVC (VAAPI) (codec hevc)
 V....D hevc_videotoolbox    VideoToolbox H.265 Encoder (codec hevc)
 A....D libopus              libopus Opus (codec opus)
";

    #[test]
    fn codec_listings_read_into_typed_entries() {
        let d = codec_entries(DECODERS);
        assert_eq!(d.len(), 10, "{d:#?}");
        let h264 = &d[1];
        assert_eq!((h264.name.as_str(), h264.kind, h264.frame_threads, h264.slice_threads, h264.hardware), ("h264", MediaKind::Video, true, true, false));
        assert_eq!(h264.codec, None);
        assert_eq!(h264.description, "H.264 / AVC / MPEG-4 AVC / MPEG-4 part 10");
        assert_eq!((d[2].hardware, d[2].family, d[2].codec.as_deref()), (true, Some(HwFamily::Nvenc), Some("h264")));
        assert_eq!((d[3].hardware, d[3].family), (true, Some(HwFamily::Qsv)));
        assert_eq!((d[4].hardware, d[4].family, d[4].codec.as_deref()), (false, None, Some("av1")));
        assert!(d[6].experimental && d[6].kind == MediaKind::Audio);
        assert_eq!([d[7].kind, d[8].kind, d[9].kind], [MediaKind::Subtitle, MediaKind::Data, MediaKind::Attachment]);
        let e = codec_entries(ENCODERS);
        assert_eq!(e.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["libsvtav1", "libx264", "hevc_vaapi", "hevc_videotoolbox", "libopus"]);
        assert_eq!((e[2].family, e[3].family), (Some(HwFamily::Vaapi), Some(HwFamily::Videotoolbox)));
        assert!(codec_entries("no table here").is_empty());
    }

    const SVT_HELP: &str = "Encoder libsvtav1 [SVT-AV1(Scalable Video Technology for AV1) encoder]:
    General capabilities: delay threads
    Threading capabilities: other
    Supported pixel formats: yuv420p yuv420p10le
libsvtav1 AVOptions:
  -preset            <int>        E..V....... Encoding preset (from -2 to 13) (default -2)
  -crf               <int>        E..V....... Constant Rate Factor value (from 0 to 63) (default 0)
  -dolbyvision       <boolean>    E..V....... Enable Dolby Vision RPU coding (default auto)
     auto                         E..V.......

";

    const VT_HELP: &str = "Encoder hevc_videotoolbox [VideoToolbox H.265 Encoder]:
    General capabilities: dr1 delay hardware
    Threading capabilities: none
    Supported hardware devices: videotoolbox
    Supported pixel formats: videotoolbox_vld nv12 yuv420p bgra ayuv p010le p210le
hevc_videotoolbox AVOptions:
  -profile           <int>        E..V....... Profile (from -99 to INT_MAX) (default -99)
     main            1            E..V....... Main Profile
     main10          2            E..V....... Main10 Profile
     main42210       4            E..V....... Main 4:2:2 10 Profile
     rext            4            E..V....... Main 4:2:2 10 Profile
  -alpha_quality     <double>     E..V....... Compression quality for the alpha channel (from 0 to 1) (default 0)
";

    const VAAPI_HELP: &str = "Encoder hevc_vaapi [H.265/HEVC (VAAPI)]:
    General capabilities: dr1 delay hardware
    Threading capabilities: none
    Supported hardware devices: vaapi
    Supported pixel formats: vaapi
hevc_vaapi AVOptions:
  -profile           <int>        E..V....... Set profile (general_profile_idc) (from -99 to 255) (default -99)
     main            1            E..V.......
     main10          2            E..V.......
     rext            4            E..V.......
  -tier              <int>        E..V....... Set tier (general_tier_flag) (from 0 to 1) (default main)
";

    #[test]
    fn encoder_help_gives_formats_depths_and_profiles() {
        let s = encoder_help(SVT_HELP, "libsvtav1", VideoEncoder::SvtAv1).unwrap();
        assert_eq!(s.pixel_formats, ["yuv420p", "yuv420p10le"]);
        assert_eq!(s.bit_depths, [8, 10]);
        assert!(!s.hardware && s.hardware_devices.is_empty() && s.profiles.is_empty());
        let v = encoder_help(VT_HELP, "hevc_videotoolbox", VideoEncoder::HevcVideotoolbox).unwrap();
        assert!(v.hardware);
        assert_eq!(v.hardware_devices, ["videotoolbox"]);
        assert_eq!(v.bit_depths, [8, 10]);
        assert_eq!(v.profiles, ["main", "main10", "main42210", "rext"]);
        let va = encoder_help(VAAPI_HELP, "hevc_vaapi", VideoEncoder::HevcVaapi).unwrap();
        assert!(va.bit_depths.is_empty(), "a hardware surface has no depth of its own");
        assert_eq!(va.profiles, ["main", "main10", "rext"]);
        assert_eq!(encoder_help("Codec 'nope' is not recognized by FFmpeg.\n", "nope", VideoEncoder::Unknown), None);
        assert_eq!(encoder_help(SVT_HELP, "libx265", VideoEncoder::X265), None, "another encoder's help");
    }

    #[test]
    fn bit_depths_follow_the_format_names() {
        let cases = [
            ("yuv420p", Some(8)),
            ("yuvj444p", Some(8)),
            ("yuv420p10le", Some(10)),
            ("yuv444p12be", Some(12)),
            ("gbrp", Some(8)),
            ("gbrap16le", Some(16)),
            ("gray", Some(8)),
            ("gray10le", Some(10)),
            ("ya16be", Some(16)),
            ("nv12", Some(8)),
            ("p010le", Some(10)),
            ("p016le", Some(16)),
            ("x2rgb10le", Some(10)),
            ("rgb48le", Some(16)),
            ("bgra", Some(8)),
            ("cuda", None),
            ("qsv", None),
            ("grayf32le", None),
            ("mystery", None),
        ];
        for (f, d) in cases {
            assert_eq!(bit_depth(f), d, "{f}");
        }
    }

    #[test]
    fn format_listings_read_names_by_column() {
        let demuxers = "Formats:
 D.. = Demuxing supported
 .E. = Muxing supported
 ..d = Is a device
 ---
 D   3dostr          3DO STR
 D   matroska,webm   Matroska / WebM
 D   mov,mp4,m4a,3gp,3g2,mj2 QuickTime / MOV
 D d lavfi           Libavfilter virtual input device
";
        assert_eq!(format_names(demuxers, 'D'), ["3dostr", "matroska,webm", "mov,mp4,m4a,3gp,3g2,mj2", "lavfi"]);
        let muxers = "Formats:
 D.. = Demuxing supported
 .E. = Muxing supported
 ..d = Is a device
 ---
  E  3g2             3GP2 (3GPP2 file format)
  E  matroska        Matroska
 DE  ffmetadata      FFmpeg metadata in text
";
        assert_eq!(format_names(muxers, 'E'), ["3g2", "matroska", "ffmetadata"]);
        assert_eq!(format_names(muxers, 'D'), ["ffmetadata"]);
        // A two-column legend, as older releases print it.
        let older = "File formats:\n D. = Demuxing supported\n .E = Muxing supported\n --\n D  aa              Audible AA\n  E adts            ADTS AAC\n";
        assert_eq!(format_names(older, 'D'), ["aa"]);
        assert_eq!(format_names(older, 'E'), ["adts"]);
    }

    #[test]
    fn filters_bsfs_and_protocols_read() {
        let filters = "Filters:
  T.. = Timeline support
  .S. = Slice threading
  A = Audio input/output
  V = Video input/output
  N = Dynamic number and/or type of input/output
  | = Source or sink filter
  ------
 TS aap               AA->A      Apply Affine Projection algorithm to first audio stream.
 .. buffer            |->V       Buffer video frames, and make them accessible to the filterchain.
 T. scale_vaapi       V->V       Scale to/from VAAPI surfaces.
 .. amovie            |->N       Read audio from a movie source.
";
        assert_eq!(filter_names(filters), ["aap", "buffer", "scale_vaapi", "amovie"]);
        assert_eq!(bsf_names("Bitstream filters:\naac_adtstoasc\nav1_frame_merge\n\n"), ["aac_adtstoasc", "av1_frame_merge"]);
        let protocols = "Supported file protocols:\nInput:\n  async\n  file\n  pipe\nOutput:\n  file\n  pipe\n  tee\n";
        assert_eq!(protocol_names(protocols), (vec!["async".into(), "file".into(), "pipe".into()], vec!["file".into(), "pipe".into(), "tee".into()]));
    }

    #[test]
    fn configure_flags_keep_features_and_drop_paths() {
        let buildconf = "
  configuration:
    --prefix=/opt/homebrew/Cellar/ffmpeg/8.1.1
    --enable-shared
    --enable-gpl
    --enable-version3
    --cc=clang
    --cc=/usr/local/bin/gcc-14
    --host-cflags=
    --extra-cflags='-I/opt/include -O2'
    --extra-ldflags=-L/opt/lib
    --extra-version=1ubuntu2
    --arch=x86_64
    --target-os=linux
    --toolchain=hardened
    --pkg-config-flags=--static
    --libdir=/usr/lib/x86_64-linux-gnu
    --enable-libsvtav1
    --disable-ffprobe
    --enable-vaapi
";
        let f = configure_flags(buildconf);
        assert_eq!(
            f,
            [
                "--enable-shared",
                "--enable-gpl",
                "--enable-version3",
                "--cc=clang",
                "--extra-version=1ubuntu2",
                "--arch=x86_64",
                "--target-os=linux",
                "--toolchain=hardened",
                "--enable-libsvtav1",
                "--disable-ffprobe",
                "--enable-vaapi"
            ]
        );
        assert!(f.iter().all(|x| !x.contains('/')));
        assert_eq!(licence(&f), Licence::Gpl3OrLater);
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(licence(&s(&["--enable-gpl"])), Licence::Gpl2OrLater);
        assert_eq!(licence(&s(&["--enable-version3"])), Licence::Lgpl3OrLater);
        assert_eq!(licence(&s(&["--enable-gpl", "--enable-nonfree"])), Licence::Nonfree);
        assert_eq!(licence(&[]), Licence::Lgpl21OrLater);
        assert!(configure_flags("no configuration here").is_empty());
    }

    #[test]
    fn version_lines_give_libraries_and_compiler() {
        let v = "ffmpeg version 8.1.1 Copyright (c) 2000-2026 the FFmpeg developers
built with gcc 14.2.0 (Debian 14.2.0-19)
configuration: --prefix=/usr --enable-gpl
libavutil      60. 26.101 / 60. 26.101
libavcodec     62. 28.101 / 62. 29.100
libpostproc    59.  1.100
libfoo         not a version
";
        let (libs, compiler) = version_info(v);
        assert_eq!(compiler.as_deref(), Some("gcc 14.2.0 (Debian 14.2.0-19)"));
        assert_eq!(libs.len(), 3);
        assert_eq!(libs[1].name, "libavcodec");
        assert_eq!(libs[1].built, Some(LibVersion { major: 62, minor: 28, micro: 101 }));
        assert_eq!(libs[1].linked, Some(LibVersion { major: 62, minor: 29, micro: 100 }));
        assert_eq!((libs[2].name.as_str(), libs[2].linked), ("libpostproc", None));
    }
}
