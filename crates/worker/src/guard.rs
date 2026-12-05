//! The worker's guard. It runs before anything is fetched or executed.
//!
//! The core composes every argv, but the worker does not trust it to be a
//! remote shell: a stolen core key, a core bug or a forged push must not turn
//! the worker into "run anything, read or write anywhere". A pass's argv is
//! held to:
//!
//! - exactly one input: `-f <source format> -i <link input>`, and the worker
//!   adds `-protocol_whitelist http,tcp` before it;
//! - outputs only inside the run's scratch folder (the segment pattern, the
//!   segment list) or standard output as the very last output;
//! - allowlisted options, filters, bitstream filters and encoder parameter
//!   keys; anything not listed is refused;
//! - hardware devices by the id of a device this worker's own probe proved;
//! - every option's value by a closed kind: words, numbers, typed filters;
//! - filters and bitstream filters as typed lists, each option key on a
//!   per-filter list; the worker writes their text, so it never parses
//!   ffmpeg's quoting and cannot disagree with ffmpeg about where a filter
//!   or an option ends.
//!
//! No literal may carry a quote, a backslash or a control character. The
//! reserved option list stays as a second check.

use std::collections::HashMap;

use scryer_transcode_link::api::SOURCE_FORMATS;
use scryer_transcode_link::messages::{Arg, Filter, guard as code, render_filters};

/// Most arguments of a pass and longest single argument.
pub const MAX_ARGS: usize = 4096;
pub const MAX_ARG_LEN: usize = 64 * 1024;
/// Most filters in one chain and options on one filter.
pub const MAX_FILTERS: usize = 32;
pub const MAX_FILTER_OPTIONS: usize = 16;
/// Longest filter expression and longest plain value.
pub const MAX_EXPR_LEN: usize = 1024;
pub const MAX_PLAIN_LEN: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// One of `messages::guard`'s codes.
    pub code: &'static str,
    pub detail: String,
}

fn no<T>(code: &'static str, detail: impl Into<String>) -> Result<T, Refusal> {
    Err(Refusal { code, detail: detail.into() })
}

/// What the guard resolves a pass's typed arguments against.
pub struct PassContext<'a> {
    /// The loopback URL of this pass's route.
    pub link_url: &'a str,
    /// Proven devices: id to device path.
    pub devices: &'a HashMap<String, String>,
    /// The push's segment list name, if the pass writes segments.
    pub segment_list: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub argv: Vec<String>,
    /// The argv as logs show it: the source URL is `<source>`.
    pub shown: Vec<String>,
    /// Standard output is the side stream.
    pub stdout: bool,
}

/// Options that read or write a file named in their value, or change what
/// protocols an input may open or which devices a pass opens. None is on
/// the allowlist; this is a second check.
const DENIED_OPTIONS: &[&str] = &[
    "-filter_script",
    "-filter_complex_script",
    "-filter_complex",
    "-lavfi",
    "-dump_attachment",
    "-attach",
    "-passlogfile",
    "-vstats_file",
    "-vstats",
    "-report",
    "-progress",
    "-sdp_file",
    "-protocol_whitelist",
    "-protocol_blacklist",
    "-init_hw_device",
    "-filter_hw_device",
    "-safe",
    "-y",
    "-n",
    "-headers",
];

/// What an option's value may be. Every kind is a closed set of characters
/// with no path separator, drive form, quote, escape or `%`, or a typed
/// argument the worker resolves; there is no free-text kind.
#[derive(Debug, Clone, Copy)]
enum Val {
    /// The option takes no value.
    Flag,
    /// `-f`: a source format before the input, an output format before an
    /// output.
    Format,
    /// Only [`Arg::LinkInput`].
    Input,
    /// Only [`Arg::Device`] proven by this worker.
    Device,
    /// Only the push's segment list, as [`Arg::Scratch`].
    SegmentList,
    /// [`Arg::Filters`] checked against [`FILTERS`].
    Filters,
    /// [`Arg::Filters`] checked against [`BSFS`].
    Bsfs,
    /// One of these words.
    Enum(&'static [&'static str]),
    /// Decimal seconds or a plain number: `-?[0-9]+(.[0-9]+)?`.
    Number,
    /// Unsigned decimal integer.
    Int,
    /// Signed decimal integer.
    SignedInt,
    /// A bit rate: digits with an optional `.` part and one of `kKmMgG`.
    Rate,
    /// Codec, pixel format and similar names: `[a-z0-9_]`.
    Name,
    /// Encoder settings (`-preset`, `-tune`, `-profile`, `-level`, `-rc`):
    /// `[A-Za-z0-9._-]`.
    Word,
    /// Input 0's stream specifier: `0` then `:`-separated `[a-z0-9]` parts.
    Map,
    /// Comma-separated decimal seconds.
    Times,
    /// Encoder parameters with these keys.
    Params(&'static [&'static str]),
}

const NEGATIVE_TS: &[&str] = &["disabled", "auto", "make_zero", "make_non_negative"];
const FPS_MODES: &[&str] = &["passthrough", "cfr", "vfr", "auto"];
const HWACCELS: &[&str] = &["vaapi", "qsv", "cuda", "videotoolbox", "vulkan", "d3d11va"];
const HWACCEL_FORMATS: &[&str] = &["vaapi", "qsv", "cuda", "videotoolbox_vld", "vulkan", "d3d11"];
const LOG_LEVELS: &[&str] = &["quiet", "panic", "fatal", "error", "warning", "info", "verbose", "debug"];

/// Every option the core may send (judged by its name before any `:stream`
/// specifier) and what its value may be.
const ALLOWED_OPTIONS: &[(&str, Val)] = &[
    // input, seeking, timestamps
    ("-i", Val::Input),
    ("-f", Val::Format),
    ("-ss", Val::Number),
    ("-t", Val::Number),
    ("-to", Val::Number),
    ("-itsoffset", Val::Number),
    ("-copyts", Val::Flag),
    ("-start_at_zero", Val::Flag),
    ("-noaccurate_seek", Val::Flag),
    ("-accurate_seek", Val::Flag),
    ("-avoid_negative_ts", Val::Enum(NEGATIVE_TS)),
    ("-fps_mode", Val::Enum(FPS_MODES)),
    // hardware decode
    ("-hwaccel", Val::Enum(HWACCELS)),
    ("-hwaccel_device", Val::Device),
    ("-hwaccel_output_format", Val::Enum(HWACCEL_FORMATS)),
    ("-threads", Val::Int),
    // stream selection and metadata
    ("-map", Val::Map),
    ("-map_chapters", Val::SignedInt),
    ("-map_metadata", Val::SignedInt),
    ("-an", Val::Flag),
    ("-sn", Val::Flag),
    ("-dn", Val::Flag),
    ("-vn", Val::Flag),
    ("-frames", Val::Int),
    // codecs, filters, encoder settings
    ("-c", Val::Name),
    ("-codec", Val::Name),
    ("-vf", Val::Filters),
    ("-af", Val::Filters),
    ("-filter", Val::Filters),
    ("-bsf", Val::Bsfs),
    ("-ac", Val::Int),
    ("-ar", Val::Int),
    ("-b", Val::Rate),
    ("-maxrate", Val::Rate),
    ("-bufsize", Val::Rate),
    ("-pix_fmt", Val::Name),
    ("-profile", Val::Word),
    ("-level", Val::Word),
    ("-tune", Val::Word),
    ("-strict", Val::Word),
    ("-crf", Val::Number),
    ("-cq", Val::Number),
    ("-preset", Val::Word),
    ("-g", Val::Int),
    ("-keyint_min", Val::Int),
    ("-cpu-used", Val::SignedInt),
    ("-row-mt", Val::Int),
    ("-rc_mode", Val::Word),
    ("-global_quality", Val::Number),
    ("-rc", Val::Word),
    ("-qp", Val::Number),
    ("-q", Val::Number),
    ("-force_key_frames", Val::Times),
    // A forced key frame is an IDR (nvenc; qsv and amf).
    ("-forced-idr", Val::Enum(&["0", "1"])),
    ("-forced_idr", Val::Enum(&["0", "1"])),
    ("-svtav1-params", Val::Params(SVTAV1_KEYS)),
    ("-x265-params", Val::Params(X26X_KEYS)),
    ("-x264-params", Val::Params(X26X_KEYS)),
    // the segment muxer
    ("-segment_times", Val::Times),
    ("-segment_start_number", Val::Int),
    ("-segment_format", Val::Enum(&["matroska"])),
    ("-segment_list", Val::SegmentList),
    ("-segment_list_type", Val::Enum(&["csv"])),
    ("-reset_timestamps", Val::Enum(&["0", "1"])),
    // logging
    ("-v", Val::Enum(LOG_LEVELS)),
    ("-loglevel", Val::Enum(LOG_LEVELS)),
    ("-xerror", Val::Flag),
    ("-nostats", Val::Flag),
    ("-stats_period", Val::Number),
];

/// Formats a pass writes. A source format that is not here is never an
/// output format, and one of these that is not a source format is never the
/// input format.
const OUTPUT_FORMATS: &[&str] = &["matroska", "segment"];

/// What a filter or bitstream filter option's value may be.
#[derive(Debug, Clone, Copy)]
enum OptVal {
    /// Decimal seconds: `[0-9]+(.[0-9]+)?`.
    Seconds,
    /// Unsigned decimal integer.
    Int,
    /// An ffmpeg expression over [`EXPR_WORDS`]: see [`check_expr`].
    Expr,
}

/// Filters a pass may use and, per filter, the option keys it may set. The
/// keys are the ones the composer uses; an option not listed (any that reads
/// or writes a file among them) cannot be reached. Positional values are not
/// accepted for any filter.
const FILTERS: &[(&str, &[(&str, OptVal)])] = &[
    ("trim", &[("start", OptVal::Seconds)]),
    ("asetpts", &[("expr", OptVal::Expr)]),
    ("atrim", &[("start_pts", OptVal::Int)]),
    ("aresample", &[("sample_rate", OptVal::Int)]),
];

/// Bitstream filters and their keys, as for [`FILTERS`].
const BSFS: &[(&str, &[(&str, OptVal)])] = &[("noise", &[("drop", OptVal::Expr)])];

/// Names an expression may use: the variables and functions of the
/// composer's `asetpts` and `noise` expressions. None of ffmpeg's expression
/// functions reads anything but numbers.
const EXPR_WORDS: &[&str] = &[
    // asetpts
    "N", "S", "PTS", "STARTPTS", // noise
    "n", "pts", "dts", "nopts", // functions
    "st", "ld", "if", "eq", "lt", "lte", "gt", "gte", "round", "floor", "ceil", "trunc", "min", "max", "abs",
];

/// Encoder parameter keys (`-svtav1-params`, `-x265-params`, `-x264-params`).
/// None of them takes a file name.
const SVTAV1_KEYS: &[&str] = &[
    "tune",
    "film-grain",
    "film-grain-denoise",
    "enable-overlays",
    "scd",
    "keyint",
    "enable-tf",
    "enable-qm",
    "qm-min",
    "qm-max",
    "variance-boost-strength",
    "enable-variance-boost",
    "variance-octile",
    "sharpness",
    "lp",
    "fast-decode",
    "irefresh-type",
    "lookahead",
    "aq-mode",
    "enable-dlf",
    "color-primaries",
    "transfer-characteristics",
    "matrix-coefficients",
    "color-range",
    "chroma-sample-position",
    "mastering-display",
    "content-light",
    "enable-hdr",
    "crf",
    "preset",
    "input-depth",
    "tile-rows",
    "tile-columns",
    "pin",
    "frame-luma-bias",
    "enable-cdef",
    "enable-restoration",
    "hierarchical-levels",
    "pred-struct",
];
const X26X_KEYS: &[&str] = &[
    "crf",
    "preset",
    "tune",
    "keyint",
    "min-keyint",
    "scenecut",
    "open-gop",
    "no-open-gop",
    "bframes",
    "aq-mode",
    "aq-strength",
    "psy-rd",
    "psy-rdoq",
    "sao",
    "no-sao",
    "deblock",
    "rd",
    "ref",
    "pools",
    "frame-threads",
    "threads",
    "hdr10",
    "hdr10-opt",
    "repeat-headers",
    "colorprim",
    "transfer",
    "colormatrix",
    "range",
    "master-display",
    "max-cll",
    "chromaloc",
    "log-level",
    "info",
    "no-info",
    "profile",
    "level-idc",
    "high-tier",
    "vbv-maxrate",
    "vbv-bufsize",
    "strong-intra-smoothing",
    "no-strong-intra-smoothing",
    "rc-lookahead",
    "lookahead-slices",
    "limit-sao",
    "selective-sao",
    "subme",
    "me",
    "merange",
    "b-adapt",
    "weightb",
    "weightp",
    "cbqpoffs",
    "crqpoffs",
    "qcomp",
    "nr-intra",
    "nr-inter",
    "fades",
    "hist-scenecut",
    "force-flush",
];

/// `-name` and its `:stream` specifier, if any.
fn option_name(text: &str) -> &str {
    text.split(':').next().unwrap_or(text)
}

fn option_kind(text: &str) -> Option<Val> {
    let name = option_name(text);
    let spec = &text[name.len()..];
    // A stream specifier is `:`-separated `[a-z0-9]` parts.
    if !spec.is_empty() && (spec.len() > 32 || !spec[1..].split(':').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())))
    {
        return None;
    }
    ALLOWED_OPTIONS.iter().find(|(n, _)| *n == name).map(|(_, v)| *v)
}

/// Resolve a pass's arguments. Refuses anything outside the rules above.
pub fn resolve_pass(args: &[Arg], ctx: &PassContext) -> Result<Resolved, Refusal> {
    if args.len() > MAX_ARGS {
        return no(code::BOUNDS, format!("{} arguments", args.len()));
    }
    let mut argv = vec!["-nostdin".to_string(), "-n".to_string()];
    let mut shown = argv.clone();
    // The option whose value comes next.
    let mut pending: Option<(&str, Val)> = None;
    // The `-f` value not yet consumed by the input or an output.
    let mut format: Option<&str> = None;
    let mut inputs = 0;
    let mut outputs = 0;
    let mut stdout = false;
    let mut segment_list_seen = false;
    for (ai, arg) in args.iter().enumerate() {
        if let Some((opt, kind)) = pending.take() {
            let text = value(opt, kind, arg, ctx, &mut format, &mut segment_list_seen)?;
            if matches!(kind, Val::Input) {
                if inputs > 0 || outputs > 0 {
                    return no(code::INPUT, "the link input is the one input, before every output");
                }
                if format.take().is_none_or(|f| !SOURCE_FORMATS.contains(&f)) {
                    return no(code::INPUT, "the link input must be pinned to a source format with -f");
                }
                check_loopback_url(ctx.link_url)?;
                let at = argv.len() - 1;
                for v in ["-protocol_whitelist", "http,tcp"].into_iter().rev() {
                    argv.insert(at, v.into());
                    shown.insert(at, v.into());
                }
                argv.push(ctx.link_url.to_string());
                shown.push("<source>".into());
                inputs += 1;
                continue;
            }
            shown.push(match arg {
                Arg::Device(id) => id.clone(),
                _ => text.clone(),
            });
            argv.push(text);
            continue;
        }
        match arg {
            Arg::Lit(text) => {
                check_literal(text)?;
                if !text.starts_with('-') || text.len() < 2 {
                    return no(code::OUTPUT, format!("positional {text:?}: outputs are scratch names or standard output"));
                }
                if text.starts_with("-/") {
                    return no(code::OPTION, format!("option {text:?} reads its value from a file"));
                }
                if DENIED_OPTIONS.contains(&option_name(text)) {
                    return no(code::OPTION, format!("option {text:?} is reserved for the worker"));
                }
                let Some(kind) = option_kind(text) else {
                    return no(code::OPTION, format!("option {text:?} is not one the worker runs"));
                };
                if !matches!(kind, Val::Flag) {
                    pending = Some((text.as_str(), kind));
                }
                argv.push(text.clone());
                shown.push(text.clone());
            }
            Arg::Scratch(name) => {
                if inputs == 0 {
                    return no(code::OUTPUT, "an output before the input");
                }
                // The muxer is always named: the extension never picks one.
                match format.take() {
                    Some("segment") => check_segment_pattern(name)?,
                    Some("matroska") => check_scratch_name(name)?,
                    _ => return no(code::OUTPUT, "every output follows -f with an output format"),
                }
                outputs += 1;
                argv.push(name.clone());
                shown.push(name.clone());
            }
            Arg::Stdout => {
                if ai + 1 != args.len() || inputs == 0 || format.take() != Some("matroska") {
                    return no(code::OUTPUT, "standard output is only the last output, as matroska");
                }
                argv.push("pipe:1".into());
                shown.push("pipe:1".into());
                stdout = true;
                outputs += 1;
            }
            Arg::Device(id) => return no(code::DEVICE, format!("device {id:?} outside -hwaccel_device")),
            Arg::LinkInput => return no(code::INPUT, "the link input is the one input, after -i"),
            Arg::Filters(_) => return no(code::FILTER, "a filter list outside -vf, -af, -filter or -bsf"),
        }
    }
    if pending.is_some() {
        return no(code::OPTION, "the last option has no value");
    }
    if format.is_some() {
        return no(code::OUTPUT, "a format with no output after it");
    }
    if inputs != 1 {
        return no(code::INPUT, "a pass has exactly one input, the link input");
    }
    if outputs == 0 {
        return no(code::OUTPUT, "a pass has no output");
    }
    let segments = args.windows(2).any(|w| w[0] == Arg::Lit("-f".into()) && w[1] == Arg::Lit("segment".into()));
    if segments != ctx.segment_list.is_some() || segments != segment_list_seen {
        return no(code::OUTPUT, "a segment output and the push's segment list go together");
    }
    Ok(Resolved { argv, shown, stdout })
}

/// Checks the value of `opt` and returns the text ffmpeg gets for it.
fn value<'a>(opt: &str, kind: Val, arg: &'a Arg, ctx: &PassContext, format: &mut Option<&'a str>, segment_list_seen: &mut bool) -> Result<String, Refusal> {
    match (kind, arg) {
        (Val::Input, Arg::LinkInput) => Ok(String::new()),
        (Val::Input, _) => no(code::INPUT, "an input must be the link input"),
        (Val::Device, Arg::Device(id)) => match ctx.devices.get(id) {
            Some(path) => Ok(path.clone()),
            None => no(code::DEVICE, format!("device {id:?} was not proven by this worker")),
        },
        (Val::Device, _) => no(code::DEVICE, format!("{opt} takes only a device this worker proved")),
        (Val::SegmentList, Arg::Scratch(name)) => {
            if ctx.segment_list != Some(name.as_str()) {
                return no(code::OUTPUT, "the segment list must be the push's segment list");
            }
            check_scratch_name(name)?;
            *segment_list_seen = true;
            Ok(name.clone())
        }
        (Val::SegmentList, _) => no(code::OUTPUT, "the segment list is the push's scratch name"),
        (Val::Filters, Arg::Filters(fs)) => check_filters(fs, FILTERS, code::FILTER),
        (Val::Filters, _) => no(code::FILTER, format!("{opt} takes a typed filter list")),
        (Val::Bsfs, Arg::Filters(fs)) => check_filters(fs, BSFS, code::BSF),
        (Val::Bsfs, _) => no(code::BSF, format!("{opt} takes a typed bitstream filter list")),
        (_, Arg::Lit(v)) => {
            check_literal(v)?;
            check_plain(opt, kind, v)?;
            if matches!(kind, Val::Format) {
                *format = Some(v.as_str());
            }
            Ok(v.clone())
        }
        _ => no(code::OPTION, format!("{opt} is missing its value")),
    }
}

/// A literal value by its option's kind.
fn check_plain(opt: &str, kind: Val, v: &str) -> Result<(), Refusal> {
    let bad = |c| no(c, format!("{opt} value {v:?} is not one the worker runs"));
    let ok = match kind {
        Val::Format => {
            if !SOURCE_FORMATS.contains(&v) && !OUTPUT_FORMATS.contains(&v) {
                return bad(code::FORMAT);
            }
            true
        }
        Val::Enum(words) => words.contains(&v),
        Val::Number => is_number(v.strip_prefix('-').unwrap_or(v)),
        Val::Int => is_int(v),
        Val::SignedInt => is_int(v.strip_prefix('-').unwrap_or(v)),
        Val::Rate => {
            let n = v.strip_suffix(['k', 'K', 'm', 'M', 'g', 'G']).unwrap_or(v);
            is_number(n)
        }
        Val::Name => is_word(v, |b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
        Val::Word => is_word(v, |b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')),
        Val::Map => v == "0" || v.strip_prefix("0:").is_some_and(|r| r.split(':').all(|p| is_word(p, |b| b.is_ascii_lowercase() || b.is_ascii_digit()))),
        Val::Times => v.len() <= MAX_ARG_LEN && v.split(',').all(is_number),
        Val::Params(keys) => return check_params(v, keys),
        Val::Flag | Val::Input | Val::Device | Val::SegmentList | Val::Filters | Val::Bsfs => false,
    };
    if ok { Ok(()) } else { bad(if matches!(kind, Val::Format) { code::FORMAT } else { code::OPTION }) }
}

fn is_word(v: &str, ok: impl Fn(u8) -> bool) -> bool {
    !v.is_empty() && v.len() <= MAX_PLAIN_LEN && v.bytes().all(ok)
}

fn is_int(v: &str) -> bool {
    is_word(v, |b| b.is_ascii_digit()) && v.len() <= 20
}

fn is_number(v: &str) -> bool {
    match v.split_once('.') {
        Some((a, b)) => is_int(a) && is_int(b),
        None => is_int(v),
    }
}

/// Checks a typed filter list against `table` and returns the text the
/// worker writes for it.
fn check_filters(fs: &[Filter], table: &[(&str, &[(&str, OptVal)])], c: &'static str) -> Result<String, Refusal> {
    if fs.is_empty() || fs.len() > MAX_FILTERS {
        return no(c, format!("{} filters", fs.len()));
    }
    for f in fs {
        let Some((_, keys)) = table.iter().find(|(n, _)| *n == f.name) else {
            return no(c, format!("filter {:?} is not one the worker runs", f.name));
        };
        if f.options.len() > MAX_FILTER_OPTIONS {
            return no(c, format!("filter {:?} has {} options", f.name, f.options.len()));
        }
        for o in &f.options {
            let Some((_, kind)) = keys.iter().find(|(k, _)| *k == o.key) else {
                return no(c, format!("{}: option {:?} is not one the worker sets", f.name, o.key));
            };
            let ok = match kind {
                OptVal::Seconds => is_number(&o.value),
                OptVal::Int => is_int(&o.value),
                OptVal::Expr => check_expr(&o.value),
            };
            if !ok {
                return no(c, format!("{}: {} value {:?} is not plain", f.name, o.key, o.value));
            }
        }
    }
    Ok(render_filters(fs))
}

/// An expression: [`EXPR_WORDS`], decimal numbers, parentheses, commas and
/// `+ - * /`. No spaces, quotes, escapes, `:`, `=` or anything else ffmpeg's
/// parsers split on besides the comma, which the worker escapes itself.
fn check_expr(e: &str) -> bool {
    if e.is_empty() || e.len() > MAX_EXPR_LEN {
        return false;
    }
    let mut word = String::new();
    for c in e.chars().chain(std::iter::once(')')) {
        if c.is_ascii_alphabetic() || c == '_' || (c.is_ascii_digit() && !word.is_empty()) {
            word.push(c);
            continue;
        }
        if !word.is_empty() {
            if !EXPR_WORDS.contains(&word.as_str()) {
                return false;
            }
            word.clear();
        }
        if !(c.is_ascii_digit() || matches!(c, '(' | ')' | ',' | '.' | '+' | '-' | '*' | '/')) {
            return false;
        }
    }
    true
}

/// `key=value:key=value` with listed keys and plain values. The values
/// carry no quote or escape, so this split is the one ffmpeg makes.
fn check_params(v: &str, keys: &[&str]) -> Result<(), Refusal> {
    for kv in v.split(':') {
        let (k, val) = kv.split_once('=').unwrap_or((kv, ""));
        if !keys.contains(&k) {
            return no(code::ENCODER_PARAMS, format!("encoder parameter {k:?} is not on the list"));
        }
        if is_windows_device(val) || !val.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ',' | '_' | '+' | '-' | '(' | ')')) {
            return no(code::ENCODER_PARAMS, format!("encoder parameter {k:?} has a value that is not plain"));
        }
    }
    Ok(())
}

/// The worker builds this URL itself; check it anyway, so a bug can never
/// point ffmpeg off the machine.
fn check_loopback_url(url: &str) -> Result<(), Refusal> {
    let bad = || no(code::INPUT, "the link input is not a plain loopback URL");
    let Some(rest) = url.strip_prefix("http://127.0.0.1:") else { return bad() };
    let Some((port, path)) = rest.split_once('/') else { return bad() };
    let ok = port.parse::<u16>().is_ok_and(|p| p != 0) && path.strip_prefix("s/").is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit()));
    if ok { Ok(()) } else { bad() }
}

/// Windows reserves these device names in any folder, with any extension.
const WINDOWS_DEVICES: &[&str] = &["con", "prn", "aux", "nul", "conin$", "conout$", "clock$"];

/// `NUL`, `con.mkv`, `COM1` and the like: Windows opens the device.
fn is_windows_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end().to_ascii_lowercase();
    WINDOWS_DEVICES.contains(&stem.as_str()) || ((stem.starts_with("com") || stem.starts_with("lpt")) && stem.len() == 4 && stem.as_bytes()[3].is_ascii_digit())
}

pub fn check_scratch_name(name: &str) -> Result<(), Refusal> {
    let device = is_windows_device(name);
    let ok = !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && !name.ends_with('.')
        && !device
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok { Ok(()) } else { no(code::OUTPUT, format!("scratch name {name:?} is not a plain file name")) }
}

/// A segment muxer output: a plain scratch name with exactly one `%0Nd`
/// (N a single digit) and no other `%`.
fn check_segment_pattern(name: &str) -> Result<(), Refusal> {
    let bad = || no(code::OUTPUT, format!("segment pattern {name:?} is not a plain numbered file name"));
    let Some(at) = name.find('%') else { return bad() };
    let b = &name.as_bytes()[at..];
    if b.len() < 4 || b[1] != b'0' || !b[2].is_ascii_digit() || b[3] != b'd' {
        return bad();
    }
    let plain = format!("{}0{}", &name[..at], &name[at + 4..]);
    if plain.contains('%') || check_scratch_name(&plain).is_err() {
        return bad();
    }
    Ok(())
}

/// Every literal, option or value: bounded, and nothing that names a
/// location or carries ffmpeg's quoting.
fn check_literal(text: &str) -> Result<(), Refusal> {
    if text.len() > MAX_ARG_LEN {
        return no(code::BOUNDS, "an argument is too long");
    }
    if text.contains(['\'', '"', '\\', '\0']) || text.chars().any(|c| c.is_control()) {
        return no(code::LOCATION, format!("literal {text:?} carries a quote, an escape or a control character"));
    }
    if !text.starts_with('-') && is_windows_device(text) {
        return no(code::LOCATION, format!("literal {text:?} is a Windows device name"));
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("://") || lower.contains("..") || text.starts_with('/') || text.starts_with('~') {
        return no(code::LOCATION, format!("literal {text:?} names a location"));
    }
    // `proto:` prefixes (`file:`, `pipe:`, `concat:`) reach a protocol even
    // without `//`; Windows drive letters (`C:`) name a location. Options
    // carry `:` before their stream specifier, and values that may hold a
    // `:` (stream specifiers, encoder parameters) are checked by kind.
    if !text.starts_with('-')
        && let Some((scheme, _)) = text.split_once(':')
        && !scheme.is_empty()
        && scheme.chars().all(|c| c.is_ascii_alphabetic() || c == '_' || c == '+')
    {
        return no(code::LOCATION, format!("literal {text:?} looks like a protocol reference"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use scryer_transcode_link::messages::FilterOption;

    fn lit(s: &str) -> Arg {
        Arg::Lit(s.into())
    }

    const URL: &str = "http://127.0.0.1:41234/s/3f9a0c";
    const DROP: &str = "if(eq(pts,nopts),lt(dts,1200),lt(pts,1200))";
    const SNAP: &str = "st(0,if(eq(N,0),1536*round((PTS+S-1536-(-256))/1536)+(-256)+1536-S-(0),ld(0)))+N";

    fn devices() -> HashMap<String, String> {
        HashMap::from([("gpu0".to_string(), "/dev/dri/renderD128".to_string())])
    }

    fn resolve(args: Vec<Arg>, list: Option<&str>) -> Result<Resolved, Refusal> {
        let d = devices();
        resolve_pass(&args, &PassContext { link_url: URL, devices: &d, segment_list: list })
    }

    fn filters(fs: &[Filter]) -> Arg {
        Arg::Filters(fs.to_vec())
    }

    /// A pass as the reference composer builds it.
    fn pass() -> Vec<Arg> {
        vec![
            lit("-copyts"),
            lit("-hwaccel"),
            lit("vaapi"),
            lit("-hwaccel_device"),
            Arg::Device("gpu0".into()),
            lit("-ss"),
            lit("12.5"),
            lit("-f"),
            lit("matroska"),
            lit("-i"),
            Arg::LinkInput,
            lit("-map"),
            lit("0:v:0"),
            lit("-vf"),
            filters(&[Filter::new("trim").opt("start", "12.5")]),
            lit("-c:v"),
            lit("libsvtav1"),
            lit("-svtav1-params"),
            lit("tune=0:film-grain=8:mastering-display=G(0.265,0.69)WP(0.3127,0.329)L(1000,0.0001)"),
            lit("-force_key_frames"),
            lit("12.5,14.5"),
            lit("-avoid_negative_ts"),
            lit("disabled"),
            lit("-f"),
            lit("segment"),
            lit("-segment_times"),
            lit("14.5"),
            lit("-segment_format"),
            lit("matroska"),
            lit("-segment_list"),
            Arg::Scratch("v.csv".into()),
            lit("-segment_list_type"),
            lit("csv"),
            Arg::Scratch("v%04d.mkv".into()),
            lit("-map"),
            lit("0:1"),
            lit("-c:1"),
            lit("copy"),
            lit("-bsf:1"),
            filters(&[Filter::new("noise").opt("drop", DROP)]),
            lit("-filter:2"),
            filters(&[
                Filter::new("asetpts").opt("expr", SNAP),
                Filter::new("atrim").opt("start_pts", "3"),
                Filter::new("aresample").opt("sample_rate", "48000"),
            ]),
            lit("-strict"),
            lit("experimental"),
            lit("-avoid_negative_ts"),
            lit("disabled"),
            lit("-f"),
            lit("matroska"),
            Arg::Stdout,
        ]
    }

    #[test]
    fn a_composed_pass_resolves_and_logs_without_the_url() {
        let r = resolve(pass(), Some("v.csv")).unwrap();
        assert_eq!(&r.argv[..2], ["-nostdin", "-n"]);
        let i = r.argv.iter().position(|a| a == "-i").unwrap();
        assert_eq!(&r.argv[i - 2..i], ["-protocol_whitelist", "http,tcp"]);
        assert_eq!(r.argv[i + 1], URL);
        assert_eq!(r.shown[i + 1], "<source>");
        assert!(!r.shown.iter().any(|a| a.contains("127.0.0.1")));
        assert!(r.argv.contains(&"/dev/dri/renderD128".to_string()) && r.shown.contains(&"gpu0".to_string()));
        assert_eq!(r.argv.last().unwrap(), "pipe:1");
        assert!(r.stdout);
        // The worker writes the filter text, escaping each comma once.
        let after = |o: &str| r.argv[r.argv.iter().position(|a| a == o).unwrap() + 1].clone();
        assert_eq!(after("-vf"), "trim=start=12.5");
        assert_eq!(after("-bsf:1"), "noise=drop=if(eq(pts\\,nopts)\\,lt(dts\\,1200)\\,lt(pts\\,1200))");
        assert_eq!(after("-filter:2"), format!("asetpts=expr={},atrim=start_pts=3,aresample=sample_rate=48000", SNAP.replace(',', "\\,")));
    }

    fn with(edit: impl FnOnce(&mut Vec<Arg>)) -> Vec<Arg> {
        let mut a = pass();
        edit(&mut a);
        a
    }

    fn at(a: &[Arg], s: &str) -> usize {
        a.iter().position(|x| *x == lit(s)).unwrap()
    }

    /// Replaces the value after option `o`.
    fn set(o: &'static str, v: Arg) -> Vec<Arg> {
        with(|a| {
            let i = at(a, o);
            a[i + 1] = v;
        })
    }

    fn code_of(args: Vec<Arg>) -> Result<(), &'static str> {
        resolve(args, Some("v.csv")).map(drop).map_err(|r| r.code)
    }

    #[test]
    fn everything_outside_the_rules_is_refused_with_its_code() {
        let cases: Vec<(Vec<Arg>, &str)> = vec![
            (with(|a| a.insert(0, lit("-metadata"))), code::OPTION),
            (with(|a| a.insert(0, lit("-y"))), code::OPTION),
            (with(|a| a.insert(0, lit("-dump_attachment:t"))), code::OPTION),
            (with(|a| a.insert(0, lit("-/vf"))), code::OPTION),
            (with(|a| a.insert(0, lit("-headers"))), code::OPTION),
            (with(|a| a.insert(0, lit("-c:m:key"))), code::OPTION),
            // The lavfi input device is not a source format; source filters
            // in a filter graph are not reachable either (`-lavfi` is
            // ffmpeg's alias for `-filter_complex`).
            (with(|a| a.splice(0..0, [lit("-f"), lit("lavfi"), lit("-i"), lit("anullsrc")]).for_each(drop)), code::FORMAT),
            (with(|a| a.splice(0..0, [lit("-filter_complex"), lit("anullsrc")]).for_each(drop)), code::OPTION),
            (with(|a| a.splice(0..0, [lit("-lavfi"), lit("anullsrc")]).for_each(drop)), code::OPTION),
            (with(|a| a.splice(0..0, [lit("-filter_complex_script"), lit("g.txt")]).for_each(drop)), code::OPTION),
            (set("-f", lit("hls")), code::FORMAT),
            (set("-f", lit("concat")), code::FORMAT),
            (with(|a| a.splice(7..9, []).for_each(drop)), code::INPUT),
            (with(|a| a.splice(11..11, [lit("-f"), lit("matroska"), lit("-i"), Arg::LinkInput]).for_each(drop)), code::INPUT),
            (with(|a| a.insert(11, lit("/etc/passwd"))), code::LOCATION),
            (with(|a| a.insert(11, lit("file:o.mkv"))), code::LOCATION),
            (with(|a| a.insert(11, lit("C:out.mkv"))), code::LOCATION),
            (with(|a| a.insert(11, lit("o.mkv"))), code::OUTPUT),
            (with(|a| a.splice(11..11, [lit("-f"), lit("matroska"), Arg::Scratch("../o.mkv".into())]).for_each(drop)), code::OUTPUT),
            (with(|a| a.insert(11, Arg::Stdout)), code::OUTPUT),
            (with(|a| a[33] = Arg::Scratch("v%s.mkv".into())), code::OUTPUT),
            (with(|a| a[33] = Arg::Scratch("v%04d%04d.mkv".into())), code::OUTPUT),
            (with(|a| a[30] = Arg::Scratch("other.csv".into())), code::OUTPUT),
            (set("-vf", lit("trim=start=1")), code::FILTER),
            (set("-vf", filters(&[Filter::new("movie").opt("filename", "x.mkv")])), code::FILTER),
            (set("-vf", filters(&[Filter::new("drawtext").opt("textfile", "x")])), code::FILTER),
            (set("-vf", filters(&[Filter::new("geq").opt("lum", "1")])), code::FILTER),
            (set("-vf", filters(&[])), code::FILTER),
            (set("-vf", filters(&[Filter::new("trim").opt("end", "3")])), code::FILTER),
            (set("-vf", filters(&[Filter::new("trim").opt("start", "1:2")])), code::FILTER),
            (set("-bsf:1", lit("noise=drop=lt(n\\,5)")), code::BSF),
            (set("-bsf:1", filters(&[Filter::new("dump_extra")])), code::BSF),
            (set("-bsf:1", filters(&[Filter::new("noise").opt("amount", "9")])), code::BSF),
            (set("-bsf:1", filters(&[Filter::new("noise").opt("drop", "lt(pts;1)")])), code::BSF),
            (set("-bsf:1", filters(&[Filter::new("noise").opt("drop", "lt(pts:1)")])), code::BSF),
            (set("-bsf:1", filters(&[Filter::new("noise").opt("drop", "system(1)")])), code::BSF),
            (set("-svtav1-params", lit("fgs-table=grain.tbl")), code::ENCODER_PARAMS),
            (set("-svtav1-params", lit("stat-x=1")), code::ENCODER_PARAMS),
            (set("-svtav1-params", lit("tune=0 1")), code::ENCODER_PARAMS),
            (set("-hwaccel_device", Arg::Device("gpu1".into())), code::DEVICE),
            (with(|a| a.insert(0, Arg::Device("gpu0".into()))), code::DEVICE),
            (with(|a| a.truncate(a.len() - 1)), code::OUTPUT),
            (with(|a| a.push(lit("-an"))), code::OUTPUT),
            (set("-c:v", lit("lib/x")), code::OPTION),
            (set("-ss", lit("1:30")), code::OPTION),
            (set("-map", lit("1:0")), code::OPTION),
            (set("-avoid_negative_ts", lit("x")), code::OPTION),
            (set("-force_key_frames", lit("expr:gte(t,1)")), code::LOCATION),
            (set("-force_key_frames", lit("source")), code::OPTION),
        ];
        for (args, want) in cases {
            let shown = format!("{args:?}");
            assert_eq!(code_of(args), Err(want), "{shown}");
        }
        // The segment output and the push's list go together.
        assert_eq!(resolve(pass(), None).unwrap_err().code, code::OUTPUT);
        let plain = with(|a| {
            let s = at(a, "segment");
            a.splice(s - 1..s + 10, [lit("-f"), lit("matroska"), Arg::Scratch("o.mkv".into())]).for_each(drop);
        });
        assert!(resolve(plain.clone(), None).is_ok());
        assert_eq!(resolve(plain, Some("v.csv")).unwrap_err().code, code::OUTPUT);
        let big = vec![lit("-an"); MAX_ARGS + 1];
        assert_eq!(resolve(big, None).unwrap_err().code, code::BOUNDS);
    }

    /// ffmpeg's tokenizer takes no escape
    /// inside single quotes, so this text is two filters to ffmpeg, the second
    /// writing a file. Neither as text nor as a typed value is it accepted.
    #[test]
    fn a_quoted_escape_cannot_split_a_filter_chain() {
        let text = "aresample='\\'48000,firequalizer=dumpfile=/abs/path";
        assert_eq!(code_of(set("-filter:2", lit(text))), Err(code::FILTER));
        assert_eq!(check_literal(text).unwrap_err().code, code::LOCATION);
        let f = Filter {
            name: "aresample".into(),
            options: vec![FilterOption { key: "sample_rate".into(), value: "'\\'48000,firequalizer=dumpfile=/abs/path".into() }],
        };
        assert_eq!(code_of(set("-filter:2", filters(&[f]))), Err(code::FILTER));
        // Quotes and backslashes are refused in every literal.
        for bad in ["'x'", "a\\,b", "\"x\""] {
            assert_eq!(code_of(set("-strict", lit(bad))).err(), Some(code::LOCATION), "{bad}");
            assert_eq!(code_of(set("-svtav1-params", lit(bad))).err(), Some(code::LOCATION), "{bad}");
        }
    }

    /// Option keys are listed per filter: one that reads or writes a file is
    /// unreachable, whatever the filter.
    #[test]
    fn file_options_are_not_on_any_filter_list() {
        let keys = ["dumpfile", "stats_file", "model", "result", "custom_shader_path", "lut", "filename", "file", "/sample_rate", "/expr"];
        for name in ["aresample", "asetpts", "atrim", "trim", "libplacebo", "firequalizer", "arnndn", "vmafmotion"] {
            for k in keys {
                let f = Filter::new(name).opt(k, "1");
                assert_eq!(code_of(set("-filter:2", filters(&[f]))), Err(code::FILTER), "{name} {k}");
            }
        }
        for (k, v) in [("custom_shader_path", "shader.glsl"), ("lut", "grade.cube"), ("w", "1920")] {
            let f = Filter::new("libplacebo").opt(k, v);
            assert_eq!(code_of(set("-vf", filters(&[f]))), Err(code::FILTER), "libplacebo {k}");
        }
    }

    /// A literal after `-hwaccel_device` is refused: only device ids the
    /// worker proved are accepted.
    #[test]
    fn hardware_devices_are_only_proven_ids() {
        for v in ["/dev/dri/renderD129", "renderD128", "0", "vaapi:/dev/dri/renderD128"] {
            assert_eq!(code_of(set("-hwaccel_device", lit(v))), Err(code::DEVICE), "{v}");
        }
        for o in ["-init_hw_device", "-filter_hw_device"] {
            assert_eq!(code_of(with(|a| a.splice(0..0, [lit(o), lit("vaapi=g:/dev/dri/renderD128")]).for_each(drop))), Err(code::OPTION));
            assert_eq!(code_of(with(|a| a.splice(0..0, [lit(o), Arg::Device("gpu0".into())]).for_each(drop))), Err(code::OPTION));
        }
    }

    #[test]
    fn every_output_names_an_output_format() {
        // The matroska side stream without its -f.
        let n = pass().len();
        assert_eq!(code_of(with(|a| a.splice(n - 3..n - 1, []).for_each(drop))), Err(code::OUTPUT));
        // A source-only format as an output; the segment muxer as the input.
        assert_eq!(code_of(with(|a| a[n - 2] = lit("mov"))), Err(code::OUTPUT));
        assert_eq!(code_of(with(|a| a[8] = lit("segment"))), Err(code::INPUT));
        // A plain scratch output without -f: the extension would pick the muxer.
        let plain = with(|a| {
            let s = at(a, "segment");
            a.splice(s - 1..s + 10, [Arg::Scratch("o.mkv".into())]).for_each(drop);
        });
        assert_eq!(resolve(plain, None).unwrap_err().code, code::OUTPUT);
        // The segment format before a plain scratch name, and matroska before
        // a pattern, are refused too.
        assert_eq!(code_of(with(|a| a[24] = lit("matroska"))), Err(code::OUTPUT));
    }

    /// Windows path forms in every position the guard checks.
    #[test]
    fn windows_locations_are_refused_everywhere() {
        let forms = [
            "C:\\x.mkv",
            "C:x.mkv",
            "c:/x.mkv",
            "\\\\host\\share\\x.mkv",
            "\\\\?\\C:\\x.mkv",
            "\\\\.\\NUL",
            "//host/share/x",
            "NUL",
            "CON",
            "COM1",
            "nul.mkv",
            "con.csv",
            "COM9.mkv",
            "LPT1",
            "aux",
            "conin$",
        ];
        for f in forms {
            // A positional literal, an option value, an encoder parameter value.
            assert!(code_of(with(|a| a.insert(11, lit(f)))).is_err(), "positional {f}");
            assert!(code_of(set("-strict", lit(f))).is_err(), "value {f}");
            assert!(code_of(set("-c:v", lit(f))).is_err(), "codec {f}");
            assert!(code_of(set("-svtav1-params", lit(&format!("tune={f}")))).is_err(), "param {f}");
            // Scratch outputs, the segment pattern and the segment list.
            let n = pass().len();
            assert_eq!(code_of(with(|a| a.splice(n - 1..n, [Arg::Scratch(f.into())]).for_each(drop))), Err(code::OUTPUT), "output {f}");
            assert_eq!(code_of(with(|a| a[33] = Arg::Scratch(format!("{f}.%04d")))), Err(code::OUTPUT), "pattern {f}");
            let d = devices();
            let r = resolve_pass(&with(|a| a[30] = Arg::Scratch(f.into())), &PassContext { link_url: URL, devices: &d, segment_list: Some(f) });
            assert_eq!(r.map(drop).map_err(|r| r.code), Err(code::OUTPUT), "list {f}");
            // A filter value and a device id.
            assert!(code_of(set("-vf", filters(&[Filter::new("trim").opt("start", f)]))).is_err(), "filter {f}");
            assert_eq!(code_of(set("-hwaccel_device", Arg::Device(f.into()))), Err(code::DEVICE), "device {f}");
            assert!(check_scratch_name(f).is_err(), "{f}");
        }
        assert!(check_scratch_name("con1.mkv").is_ok() && check_scratch_name("com10.mkv").is_ok());
        // A trailing dot is dropped by Windows; scratch names may not end in one.
        assert!(check_scratch_name("x.mkv.").is_err());
    }

    #[test]
    fn the_url_must_be_the_workers_own_loopback_route() {
        let d = devices();
        for bad in ["http://203.0.113.9:80/s/ab", "http://127.0.0.1:0/s/ab", "http://127.0.0.1:80", "file:///etc/passwd", "http://127.0.0.1:80/s/../x"] {
            let r = resolve_pass(&pass(), &PassContext { link_url: bad, devices: &d, segment_list: Some("v.csv") });
            assert_eq!(r.unwrap_err().code, code::INPUT, "{bad}");
        }
    }
}
