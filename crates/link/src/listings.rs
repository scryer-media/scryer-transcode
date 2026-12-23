//! What an ffmpeg lists, read into the check-in's [`Ffmpeg`] facts.
//!
//! This is the one reader of ffmpeg's listing text. The worker uses it for
//! its own ffmpeg; any other program that can run ffmpeg somewhere (on this
//! machine, or on another host over SSH) and hand back what it printed uses
//! it too and gets the same facts the worker would report for that binary.
//! Nothing here runs a process, touches the filesystem or needs a runtime.
//!
//! # What a caller does
//!
//! 1. Run [`Query::Version`] (`ffmpeg -hide_banner -version`) and read it
//!    with [`read_version`]. When that gives an error, the facts are
//!    [`Ffmpeg::missing`] and nothing else is run.
//! 2. Run every query in [`LISTINGS`] (in any order, or all at once) and
//!    read each with its own reader: [`read_encoders`], [`read_decoders`],
//!    [`read_hwaccels`], [`read_demuxers`], [`read_muxers`],
//!    [`read_filters`], [`read_bitstream_filters`], [`read_protocols`],
//!    [`read_build_configuration`].
//! 3. Run each query [`encoder_help_queries`] gives for the encoders read
//!    in step 2 and the [`Dialect`] of the host ([`Version::dialect`] with
//!    the host's [`Os`]), and read each with [`read_encoder_help`].
//! 4. Put the results in a [`Listings`] and call [`assemble`].
//!
//! Each query's [`Query::args`] are the arguments after the program name.
//! Only standard output is read; standard error is ffmpeg's log text, which
//! is never classified here. A command that did not start, or ran past the
//! caller's time limit, is passed as `None`. A caller reads at most
//! [`MAX_LISTING`]` + 1` bytes of a command's output: anything longer is
//! [`Unavailable::Oversized`] and is not parsed.
//!
//! # What it does not cover
//!
//! These are the build's listings: what the build was configured with, not
//! what works on the machine. The worker also proves hardware encode and
//! decode paths with probe runs on the machine's own devices (render
//! nodes, GPUs, drivers) and reports them in `Hardware`; those need the
//! local machine and are not part of this module. A remote caller gets the
//! [`Ffmpeg`] facts and the `-hwaccels` names, and no device probes.
//!
//! # Rules
//!
//! Each reader is tolerant: a line it cannot read is skipped, never an
//! error, and a listing with no table gives an empty list. They read the
//! listing tables, never ffmpeg's log text. The software encoders named in
//! [`Ffmpeg::encoders`] come from [`SOFTWARE_VIDEO`] and [`SOFTWARE_AUDIO`]
//! only, and encoder detail is read only for the encoders a pass may name
//! ([`VideoEncoder`]). [`FfmpegCapabilities::encoders`] still records every
//! encoder the build lists, as a fact about the build.

use scryer_transcode_command::{Dialect, FFMPEG_FLOOR, FfmpegRelease, ForkLevel, Os, VideoEncoder};

use crate::checkin::{
    CodecEntry, Ffmpeg, FfmpegBuild, FfmpegCapabilities, FfmpegSource, LibVersion, LibraryVersion, Licence, Listing, MAX_ENCODERS, MAX_TEXT, MediaKind,
    VideoEncoderDetail,
};
use crate::messages::HwFamily;

/// Software video encoders the worker would use, in order.
pub const SOFTWARE_VIDEO: &[&str] = &["libsvtav1", "libx265", "libaom-av1", "libx264"];
/// Software audio encoders the worker would use.
pub const SOFTWARE_AUDIO: &[&str] = &["libopus"];

/// Largest standard output read from one listing. A real build's largest
/// listing is far below this; anything over it is
/// [`Unavailable::Oversized`] and is not parsed.
pub const MAX_LISTING: usize = 16 << 20;

/// One ffmpeg invocation a capability read needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Query {
    Version,
    Encoders,
    Decoders,
    Hwaccels,
    Demuxers,
    Muxers,
    Filters,
    BitstreamFilters,
    Protocols,
    BuildConf,
    /// `-h encoder=<name>` for a video encoder a pass may name, by the
    /// name the host's dialect gives it.
    EncoderHelp(VideoEncoder, &'static str),
}

/// The listings read after `-version`, in the order the worker reads them.
pub const LISTINGS: [Query; 9] = [
    Query::Encoders,
    Query::Decoders,
    Query::Hwaccels,
    Query::Demuxers,
    Query::Muxers,
    Query::Filters,
    Query::BitstreamFilters,
    Query::Protocols,
    Query::BuildConf,
];

impl Query {
    /// The arguments after the program name.
    pub fn args(&self) -> Vec<String> {
        let flag = match self {
            Query::Version => "-version",
            Query::Encoders => "-encoders",
            Query::Decoders => "-decoders",
            Query::Hwaccels => "-hwaccels",
            Query::Demuxers => "-demuxers",
            Query::Muxers => "-muxers",
            Query::Filters => "-filters",
            Query::BitstreamFilters => "-bsfs",
            Query::Protocols => "-protocols",
            Query::BuildConf => "-buildconf",
            Query::EncoderHelp(_, name) => return vec!["-hide_banner".into(), "-h".into(), format!("encoder={name}")],
        };
        vec!["-hide_banner".into(), flag.into()]
    }
}

/// What one invocation printed and how it exited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Output<'a> {
    /// It exited with status zero.
    pub success: bool,
    /// Its standard output, up to [`MAX_LISTING`]` + 1` bytes.
    pub stdout: &'a [u8],
}

/// Why a listing could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unavailable {
    /// It did not start, or ran past the caller's time limit.
    NotRun,
    /// It exited with a non-zero status.
    Failed,
    /// It printed more than [`MAX_LISTING`] bytes.
    Oversized,
}

/// What a listing gives, or why it gives nothing.
pub type Read<T> = Result<T, Unavailable>;

/// The text of a listing that ran, exited zero and fits the bound.
fn text(out: Option<Output<'_>>) -> Read<String> {
    let out = out.ok_or(Unavailable::NotRun)?;
    if out.stdout.len() > MAX_LISTING {
        return Err(Unavailable::Oversized);
    }
    if !out.success {
        return Err(Unavailable::Failed);
    }
    Ok(String::from_utf8_lossy(out.stdout).into_owned())
}

/// What `-version` printed. A non-zero exit still counts as having run:
/// its output is read, and the facts say ffmpeg was not found working.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    success: bool,
    text: String,
}

/// `-version`: an error when it did not run or printed too much.
pub fn read_version(out: Option<Output<'_>>) -> Read<Version> {
    let out = out.ok_or(Unavailable::NotRun)?;
    if out.stdout.len() > MAX_LISTING {
        return Err(Unavailable::Oversized);
    }
    Ok(Version { success: out.success, text: String::from_utf8_lossy(out.stdout).into_owned() })
}

impl Version {
    /// ffmpeg's version line, cut to at most [`MAX_TEXT`] bytes on a
    /// character boundary.
    fn line(&self) -> &str {
        let line = self.text.lines().next().unwrap_or_default();
        let mut end = line.len().min(MAX_TEXT);
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        &line[..end]
    }

    /// It exited with status zero.
    pub fn success(&self) -> bool {
        self.success
    }

    /// The release read from the version line; `None` when unknown.
    pub fn release(&self) -> Option<FfmpegRelease> {
        FfmpegRelease::from_version_line(self.line())
    }

    /// The fix level read from the version line when the build is
    /// Scryer's own; `None` otherwise.
    pub fn fork(&self) -> Option<ForkLevel> {
        ForkLevel::from_version_line(self.line())
    }

    /// How passes and encoder names are spelled for this build on `os`: a
    /// release older than the floor, or an unknown one, is spelled as the
    /// floor. `None` for an OS no dialect covers.
    pub fn dialect(&self, os: Os) -> Option<Dialect> {
        Dialect::for_build(Some(self.release().filter(|r| r.meets_floor()).unwrap_or(FFMPEG_FLOOR)), os).ok()
    }
}

/// `-encoders`.
pub fn read_encoders(out: Option<Output<'_>>) -> Read<Vec<CodecEntry>> {
    text(out).map(|t| codec_entries(&t))
}

/// `-decoders`.
pub fn read_decoders(out: Option<Output<'_>>) -> Read<Vec<CodecEntry>> {
    text(out).map(|t| codec_entries(&t))
}

/// `-hwaccels`: the hardware decode methods the build has.
pub fn read_hwaccels(out: Option<Output<'_>>) -> Read<Vec<String>> {
    text(out).map(|t| hwaccel_list(&t))
}

/// `-demuxers`.
pub fn read_demuxers(out: Option<Output<'_>>) -> Read<Vec<String>> {
    text(out).map(|t| format_names(&t, 'D'))
}

/// `-muxers`.
pub fn read_muxers(out: Option<Output<'_>>) -> Read<Vec<String>> {
    text(out).map(|t| format_names(&t, 'E'))
}

/// `-filters`.
pub fn read_filters(out: Option<Output<'_>>) -> Read<Vec<String>> {
    text(out).map(|t| filter_names(&t))
}

/// `-bsfs`.
pub fn read_bitstream_filters(out: Option<Output<'_>>) -> Read<Vec<String>> {
    text(out).map(|t| bsf_names(&t))
}

/// `-protocols`: (input, output) names.
pub fn read_protocols(out: Option<Output<'_>>) -> Read<(Vec<String>, Vec<String>)> {
    text(out).map(|t| protocol_names(&t))
}

/// `-buildconf`: the configure flags, without those that may carry a path.
pub fn read_build_configuration(out: Option<Output<'_>>) -> Read<Vec<String>> {
    text(out).map(|t| configure_flags(&t))
}

/// The `-h encoder=<name>` queries: one for each video encoder a pass may
/// name whose name `encoders` (the `-encoders` listing) holds, in
/// [`VideoEncoder::ALL`]'s order. None without a dialect.
pub fn encoder_help_queries(dialect: Option<&Dialect>, encoders: &[CodecEntry]) -> Vec<Query> {
    let Some(d) = dialect else { return vec![] };
    VideoEncoder::ALL
        .into_iter()
        .filter_map(|e| d.encoder_name(e).map(|n| (e, n)))
        .filter(|(_, n)| encoders.iter().any(|c| c.name == *n))
        .map(|(e, n)| Query::EncoderHelp(e, n))
        .collect()
}

/// `-h encoder=<name>` for a query from [`encoder_help_queries`]:
/// `Ok(None)` when ffmpeg printed no help for that name, or when `query`
/// is not an encoder help query.
pub fn read_encoder_help(query: Query, out: Option<Output<'_>>) -> Read<Option<VideoEncoderDetail>> {
    let Query::EncoderHelp(encoder, name) = query else { return Ok(None) };
    text(out).map(|t| encoder_help(&t, name, encoder))
}

/// What each listing read gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listings {
    pub encoders: Read<Vec<CodecEntry>>,
    pub decoders: Read<Vec<CodecEntry>>,
    pub hwaccels: Read<Vec<String>>,
    pub demuxers: Read<Vec<String>>,
    pub muxers: Read<Vec<String>>,
    pub filters: Read<Vec<String>>,
    pub bitstream_filters: Read<Vec<String>>,
    pub protocols: Read<(Vec<String>, Vec<String>)>,
    pub build_configuration: Read<Vec<String>>,
    /// One result per query [`encoder_help_queries`] gave, in any order.
    pub encoder_help: Vec<Read<Option<VideoEncoderDetail>>>,
}

/// The ffmpeg facts and the `-hwaccels` names. The worker reports the
/// names in its hardware facts, and only when `ffmpeg.found`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assembled {
    pub ffmpeg: Ffmpeg,
    pub hwaccels: Vec<String>,
}

/// A listing's value, or its empty default with the listing named as
/// unavailable.
fn or_unavailable<T: Default>(r: Read<T>, what: Listing, unavailable: &mut Vec<Listing>) -> T {
    r.unwrap_or_else(|_| {
        unavailable.push(what);
        T::default()
    })
}

/// The check-in's ffmpeg facts from what `-version` and each listing gave.
/// A listing that could not be read leaves its section empty and is named
/// in [`FfmpegCapabilities::unavailable`].
pub fn assemble(source: FfmpegSource, version: &Version, listings: Listings) -> Assembled {
    let l = listings;
    let u = &mut Vec::new();
    let encoders = or_unavailable(l.encoders, Listing::Encoders, u);
    let decoders = or_unavailable(l.decoders, Listing::Decoders, u);
    let hwaccels = or_unavailable(l.hwaccels, Listing::Hwaccels, u);
    let demuxers = or_unavailable(l.demuxers, Listing::Demuxers, u);
    let muxers = or_unavailable(l.muxers, Listing::Muxers, u);
    let filters = or_unavailable(l.filters, Listing::Filters, u);
    let bitstream_filters = or_unavailable(l.bitstream_filters, Listing::BitstreamFilters, u);
    let (input_protocols, output_protocols) = or_unavailable(l.protocols, Listing::Protocols, u);
    let configuration = l.build_configuration.ok();
    if configuration.is_none() {
        u.push(Listing::BuildConf);
    }
    let mut video_encoders = Vec::new();
    let mut help_failed = false;
    for r in l.encoder_help {
        match r {
            Ok(Some(d)) => video_encoders.push(d),
            Ok(None) => {}
            Err(_) => help_failed = true,
        }
    }
    video_encoders.sort_by_key(|d| VideoEncoder::ALL.iter().position(|e| *e == d.encoder));
    if help_failed {
        u.push(Listing::EncoderHelp);
    }
    let (libraries, compiler) = version_info(&version.text);
    let build = FfmpegBuild {
        licence: configuration.as_deref().map_or(Default::default(), licence),
        configuration: configuration.unwrap_or_default(),
        libraries,
        compiler,
    };
    let mut offered: Vec<String> =
        SOFTWARE_VIDEO.iter().chain(SOFTWARE_AUDIO).filter(|e| encoders.iter().any(|c| c.name == **e)).map(|e| e.to_string()).collect();
    offered.truncate(MAX_ENCODERS);
    let line = version.line();
    let ffmpeg = Ffmpeg {
        found: version.success,
        version: (!line.is_empty()).then(|| line.to_string()),
        release: version.release(),
        fork: version.fork(),
        source,
        encoders: offered,
        capabilities: FfmpegCapabilities {
            decoders,
            encoders,
            video_encoders,
            demuxers,
            muxers,
            filters,
            bitstream_filters,
            input_protocols,
            output_protocols,
            build,
            unavailable: std::mem::take(u),
        },
    };
    Assembled { ffmpeg, hwaccels }
}

/// `-hwaccels` output.
fn hwaccel_list(text: &str) -> Vec<String> {
    text.lines().skip_while(|l| !l.starts_with("Hardware acceleration methods")).skip(1).map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect()
}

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
fn codec_family(name: &str) -> Option<HwFamily> {
    HwFamily::of_encoder(name).or_else(|| name.ends_with("_cuvid").then_some(HwFamily::Nvenc))
}

/// `-decoders` and `-encoders`: lines like ` V....D libsvtav1   SVT-AV1 ...
/// (codec av1)` after the legend.
fn codec_entries(text: &str) -> Vec<CodecEntry> {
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

/// Whether the help lists `option` (`-dolbyvision`) among the encoder's
/// options: a line that starts with it, then its type.
fn lists_option(text: &str, option: &str) -> bool {
    text.lines().any(|l| l.trim_start().split_whitespace().next() == Some(option))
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
fn bit_depth(fmt: &str) -> Option<u8> {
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
fn encoder_help(text: &str, name: &str, encoder: VideoEncoder) -> Option<VideoEncoderDetail> {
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
        dolby_vision: lists_option(text, "-dolbyvision"),
    })
}

/// `-demuxers` or `-muxers`: names whose flag column holds `want` (`D` or
/// `E`). The flag column's width is read from the legend (` D.. = ...`).
fn format_names(text: &str, want: char) -> Vec<String> {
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

/// `-filters`: ` TS aap  AA->A  Apply ...`. A row is known by its pads:
/// releases before 8.1 print no line of dashes after the legend.
fn filter_names(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| {
            let mut t = l.split_whitespace();
            let (_flags, name, io) = (t.next()?, t.next()?, t.next()?);
            io.contains("->").then(|| name.to_string())
        })
        .collect()
}

/// `-bsfs`: one name a line after `Bitstream filters:`.
fn bsf_names(text: &str) -> Vec<String> {
    text.lines()
        .skip_while(|l| !l.starts_with("Bitstream filters"))
        .skip(1)
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.contains(char::is_whitespace))
        .map(str::to_string)
        .collect()
}

/// `-protocols`: (input, output) names.
fn protocol_names(text: &str) -> (Vec<String>, Vec<String>) {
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
fn configure_flags(text: &str) -> Vec<String> {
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
fn licence(flags: &[String]) -> Licence {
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
fn version_info(text: &str) -> (Vec<LibraryVersion>, Option<String>) {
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
        assert!(s.dolby_vision, "SVT-AV1 lists -dolbyvision");
        let v = encoder_help(VT_HELP, "hevc_videotoolbox", VideoEncoder::HevcVideotoolbox).unwrap();
        assert!(v.hardware && !v.dolby_vision);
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

    /// What releases 6 to 9 print around each table: the legends grow and
    /// lose columns, the line of dashes changes length and, for filters,
    /// comes only with 8.1. The names are read from each.
    #[test]
    fn every_release_shape_of_a_table_reads() {
        const TWO: &str = " D. = Demuxing supported\n .E = Muxing supported\n";
        const THREE: &str = " D.. = Demuxing supported\n .E. = Muxing supported\n ..d = Is a device\n";
        let formats = [
            ("6", format!("File formats:\n{TWO} --\n D  aa              Audible AA\n  E avif            AVIF\n DE matroska        Matroska\n")),
            ("7 to 9", format!("Formats:\n{THREE} ---\n D   aa              Audible AA\n  E  avif            AVIF\n DE  matroska        Matroska\n")),
            ("a longer rule", format!("Formats:\n{THREE} ------\n D   aa              Audible AA\n  E  avif            AVIF\n DE  matroska        Matroska\n")),
        ];
        for (release, text) in &formats {
            assert_eq!(read_muxers(ok(text.as_bytes())).unwrap(), ["avif", "matroska"], "{release}");
            assert_eq!(read_demuxers(ok(text.as_bytes())).unwrap(), ["aa", "matroska"], "{release}");
        }

        const PADS: &str =
            "  A = Audio input/output\n  V = Video input/output\n  N = Dynamic number and/or type of input/output\n  | = Source or sink filter\n";
        const WITH_COMMANDS: &str = "  T.. = Timeline support\n  .S. = Slice threading\n  ..C = Command support\n";
        const WITHOUT: &str = "  T. = Timeline support\n  .S = Slice threading\n";
        let filters = [
            ("6 and 7", format!("Filters:\n{WITH_COMMANDS}{PADS} TSC scale             V->V       Scale.\n ... buffer            |->V       Buffer.\n")),
            ("8.0", format!("Filters:\n{WITHOUT}{PADS} TS scale             V->V       Scale.\n .. buffer            |->V       Buffer.\n")),
            ("8.1 and 9", format!("Filters:\n{WITHOUT}{PADS}  ------\n TS scale             V->V       Scale.\n .. buffer            |->V       Buffer.\n")),
        ];
        for (release, text) in &filters {
            assert_eq!(read_filters(ok(text.as_bytes())).unwrap(), ["scale", "buffer"], "{release}");
        }

        for rule in [" ------", " -------", " ---"] {
            let codecs = format!(
                "Encoders:\n V..... = Video\n .....D = Supports direct rendering method 1\n{rule}\n V....D libaom-av1           libaom AV1 (codec av1)\n"
            );
            let names: Vec<String> = read_encoders(ok(codecs.as_bytes())).unwrap().into_iter().map(|e| e.name).collect();
            assert_eq!(names, ["libaom-av1"], "{rule}");
        }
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

    #[test]
    fn hwaccel_listing_reads() {
        assert_eq!(hwaccel_list("Hardware acceleration methods:\nvaapi\ncuda\n\n"), vec!["vaapi", "cuda"]);
        let out = Output { success: true, stdout: b"Hardware acceleration methods:\nvideotoolbox\n" };
        assert_eq!(read_hwaccels(Some(out)), Ok(vec!["videotoolbox".to_string()]));
    }

    fn ok(stdout: &[u8]) -> Option<Output<'_>> {
        Some(Output { success: true, stdout })
    }

    const VERSION: &str = "ffmpeg version 8.1.1 Copyright (c) 2000-2026 the FFmpeg developers
built with gcc 14.2.0 (Debian 14.2.0-19)
libavutil      60. 26.101 / 60. 26.101
";

    /// Every listing read, none failed.
    fn all_read(encoders: Read<Vec<CodecEntry>>, encoder_help: Vec<Read<Option<VideoEncoderDetail>>>) -> Listings {
        Listings {
            encoders,
            decoders: Ok(vec![]),
            hwaccels: Ok(vec![]),
            demuxers: Ok(vec![]),
            muxers: Ok(vec![]),
            filters: Ok(vec![]),
            bitstream_filters: Ok(vec![]),
            protocols: Ok((vec![], vec![])),
            build_configuration: Ok(vec![]),
            encoder_help,
        }
    }

    #[test]
    fn each_query_names_its_arguments() {
        let args: Vec<String> = LISTINGS.iter().map(|q| q.args().join(" ")).collect();
        assert_eq!(
            args,
            [
                "-hide_banner -encoders",
                "-hide_banner -decoders",
                "-hide_banner -hwaccels",
                "-hide_banner -demuxers",
                "-hide_banner -muxers",
                "-hide_banner -filters",
                "-hide_banner -bsfs",
                "-hide_banner -protocols",
                "-hide_banner -buildconf"
            ]
        );
        assert_eq!(Query::Version.args(), ["-hide_banner", "-version"]);
        assert_eq!(Query::EncoderHelp(VideoEncoder::SvtAv1, "libsvtav1").args(), ["-hide_banner", "-h", "encoder=libsvtav1"]);
    }

    #[test]
    fn h264_encoders_are_offered_and_their_rgb_variant_is_not() {
        let listing = "Encoders:
 V..... = Video
 ------
 V....D libx264              libx264 H.264 / AVC / MPEG-4 AVC / MPEG-4 part 10 (codec h264)
 V....D libx264rgb           libx264 H.264 / AVC / MPEG-4 AVC / MPEG-4 part 10 RGB (codec h264)
 V....D h264_nvenc           NVIDIA NVENC H.264 encoder (codec h264)
 V....D h264_vaapi           H.264/AVC (VAAPI) (codec h264)
 V....D h264_qsv             H.264 / AVC (Intel Quick Sync Video acceleration) (codec h264)
 V....D h264_videotoolbox    VideoToolbox H.264 Encoder (codec h264)
 V....D h264_vulkan          H.264/AVC (Vulkan) (codec h264)
 V....D h264_amf             AMD AMF H.264 Encoder (codec h264)
 V....D libsvtav1            SVT-AV1(Scalable Video Technology for AV1) encoder (codec av1)
";
        let version = read_version(ok(VERSION.as_bytes())).unwrap();
        let encoders = read_encoders(ok(listing.as_bytes())).unwrap();
        use VideoEncoder::*;
        for os in [Os::Linux, Os::Macos, Os::Windows] {
            let dialect = version.dialect(os).expect("a dialect for 8.1");
            let queries = encoder_help_queries(Some(&dialect), &encoders);
            assert_eq!(
                queries,
                [
                    Query::EncoderHelp(SvtAv1, "libsvtav1"),
                    Query::EncoderHelp(X264, "libx264"),
                    Query::EncoderHelp(H264Vaapi, "h264_vaapi"),
                    Query::EncoderHelp(H264Qsv, "h264_qsv"),
                    Query::EncoderHelp(H264Nvenc, "h264_nvenc"),
                    Query::EncoderHelp(H264Videotoolbox, "h264_videotoolbox"),
                    Query::EncoderHelp(H264Vulkan, "h264_vulkan"),
                    Query::EncoderHelp(H264Amf, "h264_amf"),
                ],
                "{os:?}"
            );
        }
        let a = assemble(FfmpegSource::Operator, &version, all_read(Ok(encoders), vec![]));
        assert_eq!(a.ffmpeg.encoders, ["libsvtav1", "libx264"]);
    }

    #[test]
    fn an_oversized_listing_is_unavailable_not_parsed() {
        let mut big = b"Hardware acceleration methods:\n".to_vec();
        big.resize(MAX_LISTING, b'a');
        assert!(read_hwaccels(ok(&big)).is_ok(), "a listing at the bound is read");
        big.push(b'\n');
        assert_eq!(read_hwaccels(ok(&big)), Err(Unavailable::Oversized));
        assert_eq!(read_encoders(Some(Output { success: false, stdout: &big })), Err(Unavailable::Oversized));
        assert_eq!(read_version(ok(&big)), Err(Unavailable::Oversized));
        assert_eq!(read_filters(None), Err(Unavailable::NotRun));
        assert_eq!(read_filters(Some(Output { success: false, stdout: b"" })), Err(Unavailable::Failed));
        let version = read_version(ok(VERSION.as_bytes())).unwrap();
        let mut l = all_read(read_encoders(ok(&big)), vec![]);
        l.filters = read_filters(None);
        l.build_configuration = Err(Unavailable::Failed);
        let caps = assemble(FfmpegSource::Operator, &version, l).ffmpeg.capabilities;
        assert_eq!(caps.unavailable, [Listing::Encoders, Listing::Filters, Listing::BuildConf]);
        assert!(caps.encoders.is_empty());
    }

    /// Previews are made by a build that lists `setpts`, `select`, `tile`, `concat`,
    /// `libaom-av1`, `rawvideo`, `image2`, `avif` and `matroska`, and by no
    /// other.
    #[test]
    fn previews_follow_the_listed_components() {
        let version = read_version(ok(VERSION.as_bytes())).unwrap();
        let filters = "Filters:\n  T.. = Timeline support\n  ------\n .. setpts            V->V       Set PTS for the output video frame.\n TS select            V->N       Select video frames to pass in output.\n .. tile              V->V       Tile several successive frames together.\n .. concat            N->N       Concatenate audio and video streams.\n .. scale             V->V       Scale the input video size.\n";
        let encoders = "Encoders:\n ------\n V....D libaom-av1           libaom AV1 (codec av1)\n V....D libx264              libx264 H.264 (codec h264)\n V..... rawvideo             raw video\n";
        let muxers = "File formats:\n D. = Demuxing supported\n .E = Muxing supported\n --\n  E avif            AVIF\n  E image2          image2 sequence\n DE matroska        Matroska\n";
        let caps = |filters: &str, encoders: &str, muxers: &str| {
            let mut l = all_read(read_encoders(ok(encoders.as_bytes())), vec![]);
            l.filters = read_filters(ok(filters.as_bytes()));
            l.muxers = read_muxers(ok(muxers.as_bytes()));
            assemble(FfmpegSource::Operator, &version, l).ffmpeg.capabilities
        };
        assert!(caps(filters, encoders, muxers).makes_previews());
        assert!(!caps(&filters.replace(" tile ", " tilex "), encoders, muxers).makes_previews());
        assert!(!caps(&filters.replace(" select ", " aselect "), encoders, muxers).makes_previews());
        assert!(!caps(filters, &encoders.replace(" libaom-av1 ", " libsvtav1 "), muxers).makes_previews());
        assert!(!caps(filters, encoders, &muxers.replace(" image2 ", " image2pipe ")).makes_previews());
        assert!(!caps(filters, encoders, &muxers.replace(" avif ", " mov ")).makes_previews());
        assert!(!caps(&filters.replace(" concat ", " aconcat "), encoders, muxers).makes_previews());
        assert!(!caps(&filters.replace(" setpts ", " asetpts "), encoders, muxers).makes_previews());
        assert!(!caps(filters, &encoders.replace(" rawvideo ", " v210 "), muxers).makes_previews());
        assert!(!caps(filters, encoders, &muxers.replace(" matroska ", " webm ")).makes_previews());
        let mut unread = all_read(read_encoders(ok(encoders.as_bytes())), vec![]);
        unread.filters = read_filters(None);
        unread.muxers = read_muxers(ok(muxers.as_bytes()));
        assert!(!assemble(FfmpegSource::Operator, &version, unread).ffmpeg.capabilities.makes_previews());
    }

    #[test]
    fn the_version_facts_follow_the_version_listing() {
        let v = read_version(ok(VERSION.as_bytes())).unwrap();
        let a = assemble(FfmpegSource::Path, &v, all_read(Ok(vec![]), vec![Err(Unavailable::NotRun), Ok(None)]));
        let f = &a.ffmpeg;
        assert!(f.found);
        assert_eq!(f.version.as_deref(), Some("ffmpeg version 8.1.1 Copyright (c) 2000-2026 the FFmpeg developers"));
        assert_eq!(f.release, Some(FfmpegRelease { major: 8, minor: 1 }));
        assert_eq!(f.fork, None, "a stock build has no fix level");
        let fork = read_version(ok(b"ffmpeg version n9.1-scryer.2-scryer Copyright (c) 2000-2026 the FFmpeg developers\n")).unwrap();
        let ff = assemble(FfmpegSource::Bundled, &fork, all_read(Ok(vec![]), vec![])).ffmpeg;
        assert_eq!((ff.release, ff.fork), (Some(FfmpegRelease { major: 9, minor: 1 }), Some(ForkLevel(2))));
        assert_eq!((f.source, f.capabilities.build.compiler.as_deref()), (FfmpegSource::Path, Some("gcc 14.2.0 (Debian 14.2.0-19)")));
        assert_eq!(f.capabilities.unavailable, [Listing::EncoderHelp]);
        // A non-zero exit still ran: read, but not found working.
        let failed = read_version(Some(Output { success: false, stdout: VERSION.as_bytes() })).unwrap();
        assert!(!assemble(FfmpegSource::Path, &failed, all_read(Ok(vec![]), vec![])).ffmpeg.found);
        assert_eq!(read_version(None), Err(Unavailable::NotRun));
        // A long version line is cut on a character boundary.
        let long = format!("ffmpeg version 8.1 {}\n", "é".repeat(MAX_TEXT));
        let v = read_version(ok(long.as_bytes())).unwrap();
        let line = assemble(FfmpegSource::Path, &v, all_read(Ok(vec![]), vec![])).ffmpeg.version.unwrap();
        assert!(line.len() <= MAX_TEXT && line.len() >= MAX_TEXT - 1, "{}", line.len());
        assert_eq!(v.release(), Some(FfmpegRelease { major: 8, minor: 1 }));
    }

    #[test]
    fn encoder_detail_keeps_the_pass_encoder_order() {
        let version = read_version(ok(VERSION.as_bytes())).unwrap();
        let x265 = encoder_help("Encoder libx265 [x]:\n", "libx265", VideoEncoder::X265).unwrap();
        let svt = encoder_help("Encoder libsvtav1 [x]:\n", "libsvtav1", VideoEncoder::SvtAv1).unwrap();
        let a = assemble(FfmpegSource::Path, &version, all_read(Ok(vec![]), vec![Ok(Some(x265)), Ok(Some(svt))]));
        let names: Vec<&str> = a.ffmpeg.capabilities.video_encoders.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["libsvtav1", "libx265"]);
        assert!(a.ffmpeg.capabilities.unavailable.is_empty());
    }
}
