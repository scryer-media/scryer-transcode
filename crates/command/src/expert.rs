//! An Expert profile's own ffmpeg arguments.
//!
//! An Expert profile replaces the modelled encoder settings of a side (the
//! video, or the audio) with ffmpeg options its operator writes. The pass
//! still owns everything around them: the one input, the stream mapping,
//! the copied subtitles and attachments, the Matroska outputs, the segment
//! muxer, the progress report and the cuts. Expert arguments are the
//! operator's to get right: [`check`] does not judge whether they make a
//! good encode, only that they leave alone what the pass owns. It refuses:
//!
//! - the options of ffmpeg's own table ([`FFTOOLS`]) named in [`REFUSED`]:
//!   the input, the output and its container, the stream mapping, the
//!   timeline, the process's own settings, files ffmpeg would write or read,
//!   and the devices the pass sets; and every option that prints and exits;
//! - the encoder and the filter chain in any spelling but `-c:v` and `-vf`
//!   for the video, `-c:a` and `-af` for the audio, and a second chain;
//! - the segment muxer's own options ([`SEGMENT_MUXER`]) and the filter
//!   script options ([`FILTER_SCRIPTS`]);
//! - in the audio arguments, metadata that does not name audio streams,
//!   which would rewrite the tracks the pass copies beside them;
//! - a word where an option belongs (an output), and `--`, after which
//!   ffmpeg reads the next word as an output.
//!
//! Every other option of the table passes with the value its arity takes.
//! Any option not in the table is an encoder's or muxer's own (`-crf`,
//! `-preset`, `-x265-params`), takes exactly one value, and passes with its
//! value unread.
//!
//! The arguments are tokens, as [`split`] reads them from the text an
//! operator writes: words split on white space, with single quotes, double
//! quotes and backslashes as a POSIX shell reads them. No shell ever runs
//! them.

use crate::codes::{self, Refusal};

/// Which side the arguments encode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Video,
    Audio,
}

/// The longest text one side's arguments may be written in, in bytes.
pub const MAX_TEXT_BYTES: usize = 32 * 1024;
/// The most tokens one side's arguments may hold.
pub const MAX_ARGUMENTS: usize = 256;
/// The longest token, in bytes.
pub const MAX_ARGUMENT_BYTES: usize = 4096;

/// What follows an option of ffmpeg's own on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arity {
    /// Nothing: a boolean, or a function that takes no argument.
    Flag,
    /// One token.
    Value,
    /// An option that makes ffmpeg print something and exit; it takes the
    /// next token when there is one.
    Exit,
}

use Arity::{Exit, Flag, Value};

/// ffmpeg's own command-line options, as `fftools/ffmpeg_opt.c`
/// (`options[]`) and `fftools/opt_common.h` (`CMDUTILS_COMMON_OPTIONS`)
/// define them in Scryer's ffmpeg n9.1-scryer.4, the version the worker
/// image ships. ffmpeg matches an option by this name, alone or followed
/// by `:` and a stream specifier (`find_option` in `cmdutils.c`); a name it
/// does not find is an encoder's, muxer's or other library's own option
/// and takes one value (`opt_default`). A `Flag` is also written
/// `-no<name>`. The table gives each option's arity, so an option and its
/// value pair as ffmpeg pairs them; [`REFUSED`] says which are refused.
const FFTOOLS: &[(&str, Arity)] = &[
    // The input, a group separator rather than an option (`groups` in ffmpeg_opt.c).
    ("i", Value),
    ("L", Exit),
    ("license", Exit),
    ("h", Exit),
    ("?", Exit),
    ("help", Exit),
    ("-help", Exit),
    ("version", Exit),
    ("buildconf", Exit),
    ("formats", Exit),
    ("muxers", Exit),
    ("demuxers", Exit),
    ("devices", Exit),
    ("codecs", Exit),
    ("decoders", Exit),
    ("encoders", Exit),
    ("bsfs", Exit),
    ("protocols", Exit),
    ("filters", Exit),
    ("pix_fmts", Exit),
    ("layouts", Exit),
    ("sample_fmts", Exit),
    ("dispositions", Exit),
    ("colors", Exit),
    ("loglevel", Value),
    ("v", Value),
    ("report", Flag),
    ("max_alloc", Value),
    ("cpuflags", Value),
    ("cpucount", Value),
    ("hide_banner", Flag),
    ("f", Value),
    ("y", Flag),
    ("n", Flag),
    ("ignore_unknown", Flag),
    ("copy_unknown", Flag),
    ("recast_media", Flag),
    ("c", Value),
    ("codec", Value),
    ("pre", Value),
    ("map", Value),
    ("map_metadata", Value),
    ("map_chapters", Value),
    ("t", Value),
    ("to", Value),
    ("fs", Value),
    ("ss", Value),
    ("sseof", Value),
    ("seek_timestamp", Value),
    ("accurate_seek", Flag),
    ("isync", Value),
    ("itsoffset", Value),
    ("itsscale", Value),
    ("timestamp", Value),
    ("metadata", Value),
    ("keep_metadata", Value),
    ("program", Value),
    ("stream_group", Value),
    ("dframes", Value),
    ("benchmark", Flag),
    ("benchmark_all", Flag),
    ("progress", Value),
    ("stdin", Flag),
    ("timelimit", Value),
    ("dump", Flag),
    ("hex", Flag),
    ("re", Flag),
    ("readrate", Value),
    ("readrate_initial_burst", Value),
    ("readrate_catchup", Value),
    ("target", Value),
    ("frame_drop_threshold", Value),
    ("copyts", Flag),
    ("start_at_zero", Flag),
    ("copytb", Value),
    ("shortest", Flag),
    ("shortest_buf_duration", Value),
    ("bitexact", Flag),
    ("dts_delta_threshold", Value),
    ("dts_error_threshold", Value),
    ("xerror", Flag),
    ("abort_on", Value),
    ("copyinkf", Flag),
    ("copypriorss", Value),
    ("frames", Value),
    ("tag", Value),
    ("q", Value),
    ("qscale", Value),
    ("profile", Value),
    ("filter", Value),
    ("filter_threads", Value),
    ("filter_buffered_frames", Value),
    ("reinit_filter", Value),
    ("drop_changed", Value),
    ("filter_complex", Value),
    ("filter_complex_threads", Value),
    ("lavfi", Value),
    ("print_graphs", Flag),
    ("print_graphs_file", Value),
    ("print_graphs_format", Value),
    ("auto_conversion_filters", Flag),
    ("stats", Flag),
    ("stats_period", Value),
    ("attach", Value),
    ("dump_attachment", Value),
    ("stream_loop", Value),
    ("debug_ts", Flag),
    ("max_error_rate", Value),
    ("discard", Value),
    ("disposition", Value),
    ("thread_queue_size", Value),
    ("find_stream_info", Flag),
    ("bits_per_raw_sample", Value),
    ("stats_enc_pre", Value),
    ("stats_enc_post", Value),
    ("stats_mux_pre", Value),
    ("stats_enc_pre_fmt", Value),
    ("stats_enc_post_fmt", Value),
    ("stats_mux_pre_fmt", Value),
    ("reinit_opts", Value),
    ("vframes", Value),
    ("r", Value),
    ("fpsmax", Value),
    ("s", Value),
    ("aspect", Value),
    ("stereo3d", Value),
    ("pix_fmt", Value),
    ("display_rotation", Value),
    ("display_hflip", Flag),
    ("display_vflip", Flag),
    ("mastering_display", Value),
    ("content_light", Value),
    ("vn", Flag),
    ("rc_override", Value),
    ("vcodec", Value),
    ("timecode", Value),
    ("pass", Value),
    ("passlogfile", Value),
    ("vstats", Flag),
    ("vstats_file", Value),
    ("vstats_version", Value),
    ("vf", Value),
    ("intra_matrix", Value),
    ("inter_matrix", Value),
    ("chroma_intra_matrix", Value),
    ("vtag", Value),
    ("fps_mode", Value),
    ("force_fps", Flag),
    ("streamid", Value),
    ("force_key_frames", Value),
    ("b", Value),
    ("hwaccel", Value),
    ("hwaccel_device", Value),
    ("hwaccel_output_format", Value),
    ("hwaccels", Exit),
    ("autorotate", Flag),
    ("autoscale", Flag),
    ("apply_cropping", Value),
    ("fix_sub_duration_heartbeat", Flag),
    ("aframes", Value),
    ("aq", Value),
    ("ar", Value),
    ("ac", Value),
    ("an", Flag),
    ("acodec", Value),
    ("ab", Value),
    ("apad", Value),
    ("atag", Value),
    ("sample_fmt", Value),
    ("channel_layout", Value),
    ("ch_layout", Value),
    ("af", Value),
    ("guess_layout_max", Value),
    ("sn", Flag),
    ("scodec", Value),
    ("stag", Value),
    ("fix_sub_duration", Flag),
    ("canvas_size", Value),
    ("muxdelay", Value),
    ("muxpreload", Value),
    ("sdp_file", Value),
    ("time_base", Value),
    ("enc_time_base", Value),
    ("bsf", Value),
    ("apre", Value),
    ("vpre", Value),
    ("spre", Value),
    ("fpre", Value),
    ("max_muxing_queue_size", Value),
    ("muxing_queue_data_threshold", Value),
    ("dcodec", Value),
    ("dn", Flag),
    ("vaapi_device", Value),
    ("qsv_device", Value),
    ("init_hw_device", Value),
    ("filter_hw_device", Value),
    ("sources", Exit),
    ("sinks", Exit),
];

/// The options of [`FFTOOLS`] an Expert side may not use, because they
/// reach what the pass owns. An option that prints something and exits is
/// refused by its arity ([`Arity::Exit`]). Every other option of the table
/// passes: whether it makes a good encode is the operator's to judge.
const REFUSED: &[&str] = &[
    // The one input and the output: its container, and `-target`, which
    // chooses a container and its codecs.
    "i",
    "f",
    "target",
    // The streams, metadata and chapters the pass maps, and attachments.
    "map",
    "map_metadata",
    "map_chapters",
    "an",
    "vn",
    "sn",
    "dn",
    "attach",
    "dump_attachment",
    "ignore_unknown",
    "copy_unknown",
    "recast_media",
    // Filter graphs beside the one chain, and the filter threads the pass sets.
    "filter_complex",
    "filter_complex_threads",
    "lavfi",
    "filter_threads",
    "filter_buffered_frames",
    "auto_conversion_filters",
    // The timeline: cuts, resume and the Test limit are the pass's, and
    // `-apad` pads the audio without end.
    "ss",
    "sseof",
    "t",
    "to",
    "fs",
    "frames",
    "vframes",
    "aframes",
    "dframes",
    "itsoffset",
    "itsscale",
    "shortest",
    "shortest_buf_duration",
    "apad",
    "copyts",
    "start_at_zero",
    "copytb",
    "copyinkf",
    "copypriorss",
    "force_key_frames",
    // The process: overwriting, input, progress, logging, limits and errors.
    "y",
    "n",
    "stdin",
    "progress",
    "stats",
    "stats_period",
    "loglevel",
    "v",
    "report",
    "hide_banner",
    "benchmark",
    "benchmark_all",
    "timelimit",
    "max_alloc",
    "cpuflags",
    "cpucount",
    "dump",
    "hex",
    "debug_ts",
    "xerror",
    "abort_on",
    "max_error_rate",
    "dts_delta_threshold",
    "dts_error_threshold",
    "frame_drop_threshold",
    // Files written or read beside the encode, and preset files.
    "vstats",
    "vstats_file",
    "vstats_version",
    "pass",
    "passlogfile",
    "sdp_file",
    "stats_enc_pre",
    "stats_enc_post",
    "stats_mux_pre",
    "stats_enc_pre_fmt",
    "stats_enc_post_fmt",
    "stats_mux_pre_fmt",
    "print_graphs",
    "print_graphs_file",
    "print_graphs_format",
    "pre",
    "fpre",
    "vpre",
    "apre",
    "spre",
    // Devices the pass sets.
    "init_hw_device",
    "filter_hw_device",
    "vaapi_device",
    "qsv_device",
    "hwaccel",
    "hwaccel_device",
    "hwaccel_output_format",
];

/// Options outside [`FFTOOLS`] that read a filter graph from a file.
const FILTER_SCRIPTS: &[&str] = &["filter_script", "filter_complex_script"];

/// Options that, in audio arguments, must name audio streams: the side
/// stream also carries the subtitles and other tracks the pass copies.
/// `-metadata:s:a…` and `-keep_metadata:a…`.
const STREAM_SCOPED: &[&str] = &["metadata", "keep_metadata"];

/// The segment muxer's own options, which would move or rename the cuts
/// the pass makes or change the list it reads back. Also every option
/// whose name starts with `segment_`.
const SEGMENT_MUXER: &[&str] = &["strftime", "break_non_keyframes", "reset_timestamps", "initial_offset", "increment_tc", "write_empty_segments"];

/// The spellings of an encoder choice.
const CODEC_NAMES: &[&str] = &["c", "codec", "vcodec", "acodec", "scodec", "dcodec"];
/// The spellings of a filter chain.
const FILTER_NAMES: &[&str] = &["filter", "vf", "af"];

impl Side {
    fn codec(self) -> &'static str {
        match self {
            Side::Video => "c:v",
            Side::Audio => "c:a",
        }
    }

    fn filter(self) -> &'static str {
        match self {
            Side::Video => "vf",
            Side::Audio => "af",
        }
    }
}

fn refusal(code: &'static str, detail: impl Into<String>, argument: &str) -> Refusal {
    Refusal::new(code, detail).with_argument(argument)
}

fn too_long(detail: String) -> Refusal {
    Refusal::new(codes::EXPERT_TOO_LONG, detail)
}

/// The tokens of `text`, as a POSIX shell splits words: white space
/// between words; `'…'` taken as written; `"…"` with `\` before `$`, `` ` ``,
/// `"`, `\` or a line break read as that character (a line break so escaped
/// is dropped) and before anything else kept; and outside quotes a
/// backslash taking the next character as written, or dropped together
/// with a line break after it, which joins the lines. Nothing is expanded:
/// `$` and `#` are characters. Text longer than [`MAX_TEXT_BYTES`], a NUL,
/// an unclosed quote, a trailing backslash, more than [`MAX_ARGUMENTS`]
/// tokens or one longer than [`MAX_ARGUMENT_BYTES`] is refused. Blank text
/// has none.
pub fn split(text: &str) -> Result<Vec<String>, Refusal> {
    if text.len() > MAX_TEXT_BYTES {
        return Err(too_long(format!("arguments longer than {MAX_TEXT_BYTES} bytes")));
    }
    if text.contains('\0') {
        return Err(refusal(codes::EXPERT_TEXT, "arguments holding a NUL character", "\0"));
    }
    let mut out: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = text.chars();
    // Ends the word being read, if one is.
    let end = |out: &mut Vec<String>, word: &mut String, in_word: &mut bool| -> Result<(), Refusal> {
        if *in_word {
            if out.len() == MAX_ARGUMENTS {
                return Err(too_long(format!("more than {MAX_ARGUMENTS} arguments")));
            }
            out.push(std::mem::take(word));
            *in_word = false;
        }
        Ok(())
    };
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => end(&mut out, &mut word, &mut in_word)?,
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => word.push(c),
                        None => return Err(refusal(codes::EXPERT_TEXT, "a single quote is not closed", "'")),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some('\n') => {}
                            Some(c @ ('"' | '\\' | '$' | '`')) => word.push(c),
                            Some(c) => {
                                word.push('\\');
                                word.push(c);
                            }
                            None => return Err(refusal(codes::EXPERT_TEXT, "a double quote is not closed", "\"")),
                        },
                        Some(c) => word.push(c),
                        None => return Err(refusal(codes::EXPERT_TEXT, "a double quote is not closed", "\"")),
                    }
                }
            }
            '\\' => match chars.next() {
                // A line continuation: neither starts nor ends a word.
                Some('\n') => {}
                Some(c) => {
                    in_word = true;
                    word.push(c);
                }
                None => return Err(refusal(codes::EXPERT_TEXT, "the arguments end in a backslash", "\\")),
            },
            c => {
                in_word = true;
                word.push(c);
            }
        }
        if word.len() > MAX_ARGUMENT_BYTES {
            return Err(refusal(
                codes::EXPERT_TOO_LONG,
                format!("an argument longer than {MAX_ARGUMENT_BYTES} bytes"),
                &word.chars().take(32).collect::<String>(),
            ));
        }
    }
    end(&mut out, &mut word, &mut in_word)?;
    Ok(out)
}

/// What kind of option a token names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// One of [`FFTOOLS`], by its table name.
    Fftools(&'static str),
    /// `-no<name>` of a [`FFTOOLS`] flag: the flag, turned off.
    Negated(&'static str),
    /// An encoder's, muxer's or other library's own option.
    Private,
}

/// One option of the arguments, with its value when it takes one.
#[derive(Debug, Clone, Copy)]
struct Opt<'a> {
    /// The token as written, `-` included.
    token: &'a str,
    /// The name without the `-`, its stream specifier included (`b:a:0`).
    name: &'a str,
    kind: Kind,
    value: Option<&'a str>,
}

fn fftools(name: &str) -> Option<(&'static str, Arity)> {
    FFTOOLS.iter().find(|(n, _)| *n == name).copied()
}

fn is_refused(name: &str, arity: Arity) -> bool {
    arity == Exit || REFUSED.contains(&name)
}

/// Whether a stream specifier selects audio streams only: `a`, `a:…`.
fn selects_audio(specifier: Option<&str>) -> bool {
    specifier.is_some_and(|s| s == "a" || s.starts_with("a:"))
}

/// The options of `args`, read as ffmpeg's `split_commandline` reads them,
/// each checked as it is read so the first fault is the one reported.
fn walk(args: &[String], side: Side) -> Result<Vec<Opt<'_>>, Refusal> {
    if args.len() > MAX_ARGUMENTS {
        return Err(too_long(format!("more than {MAX_ARGUMENTS} arguments")));
    }
    if let Some(long) = args.iter().find(|a| a.len() > MAX_ARGUMENT_BYTES) {
        return Err(refusal(codes::EXPERT_TOO_LONG, format!("an argument longer than {MAX_ARGUMENT_BYTES} bytes"), &long.chars().take(32).collect::<String>()));
    }
    if args.iter().any(|a| a.contains('\0')) {
        return Err(refusal(codes::EXPERT_TEXT, "an argument holding a NUL character", "\0"));
    }
    let mut out = Vec::new();
    let mut filters = 0;
    let mut tokens = args.iter();
    while let Some(token) = tokens.next() {
        let token = token.as_str();
        // ffmpeg reads a token that is not `-` and a name as an output.
        let Some(name) = token.strip_prefix('-').filter(|n| !n.is_empty()) else {
            return Err(refusal(codes::EXPERT_WORD, "a word that is not an option or its value; the output is Scryer's", token));
        };
        if name.starts_with('-') {
            // `--` makes ffmpeg read the next word as an output.
            return Err(refusal(codes::EXPERT_OPTION, "an option ffmpeg does not take from Scryer's arguments", token));
        }
        if name.starts_with('/') {
            return Err(refusal(codes::EXPERT_OPTION, "an option whose value is read from a file", token));
        }
        if name.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
            return Err(refusal(codes::EXPERT_WORD, "a number where an option belongs", token));
        }
        let base = name.split(':').next().unwrap_or(name);
        let (kind, arity) = match fftools(base) {
            Some((n, arity)) => (Kind::Fftools(n), arity),
            None => match base.strip_prefix("no").and_then(fftools) {
                Some((n, Flag)) => (Kind::Negated(n), Flag),
                Some(_) => {
                    // ffmpeg reads `-no` only before a flag.
                    return Err(refusal(codes::EXPERT_OPTION, "an option ffmpeg does not take from Scryer's arguments", token));
                }
                None => (Kind::Private, Value),
            },
        };
        match kind {
            Kind::Fftools(n) if CODEC_NAMES.contains(&n) => {
                if name != side.codec() {
                    return Err(refusal(codes::EXPERT_SPELLING, "name the encoder as the accepted spelling", token).with_accepted(match side {
                        Side::Video => "-c:v",
                        Side::Audio => "-c:a",
                    }));
                }
            }
            Kind::Fftools(n) if FILTER_NAMES.contains(&n) => {
                if name != side.filter() {
                    return Err(refusal(codes::EXPERT_SPELLING, "set the filter chain as the accepted spelling", token).with_accepted(match side {
                        Side::Video => "-vf",
                        Side::Audio => "-af",
                    }));
                }
                filters += 1;
                if filters > 1 {
                    return Err(refusal(codes::EXPERT_FILTERS, "more than one filter chain", token));
                }
            }
            Kind::Fftools(n) | Kind::Negated(n) => {
                if is_refused(n, arity) {
                    return Err(refusal(codes::EXPERT_OPTION, "an option Scryer sets itself, or that reaches past the encode", token));
                }
                if side == Side::Audio && STREAM_SCOPED.contains(&n) {
                    let specifier = name.split_once(':').map(|(_, s)| s);
                    let audio = match n {
                        // `-metadata:s:<stream specifier>`.
                        "metadata" => selects_audio(specifier.and_then(|s| s.strip_prefix("s:"))),
                        _ => selects_audio(specifier),
                    };
                    if !audio {
                        return Err(refusal(codes::EXPERT_STREAMS, "an option of the audio arguments that does not name audio streams", token));
                    }
                }
            }
            Kind::Private => {
                if base.starts_with("segment_") || SEGMENT_MUXER.contains(&base) {
                    return Err(refusal(codes::EXPERT_OPTION, "an option of the segment muxer, which is Scryer's", token));
                }
                if FILTER_SCRIPTS.contains(&base) {
                    return Err(refusal(codes::EXPERT_OPTION, "an option whose value is read from a file", token));
                }
            }
        }
        let value = match arity {
            Flag => None,
            Value => match tokens.next() {
                Some(v) => Some(v.as_str()),
                None => return Err(refusal(codes::EXPERT_NO_VALUE, "an option with no value after it", token)),
            },
            // Refused above: every `Exit` option is.
            Exit => tokens.next().map(String::as_str),
        };
        out.push(Opt { token, name, kind, value });
    }
    Ok(out)
}

/// Refuses arguments that reach past the side's encode (see the module
/// documentation). The video side must name its encoder, and neither side
/// may name a copy: blank arguments copy the side.
pub fn check(args: &[String], side: Side) -> Result<(), Refusal> {
    let options = walk(args, side)?;
    let encoder = options.iter().filter(|o| o.name == side.codec()).filter_map(|o| o.value).last();
    match (side, encoder) {
        (Side::Video, None) => Err(Refusal::new(codes::EXPERT_ENCODER, "the video arguments name no encoder (-c:v)")),
        (_, Some("copy")) => Err(refusal(codes::EXPERT_ENCODER, "the arguments copy the stream; leave them blank to copy it", "copy")),
        _ => Ok(()),
    }
}

/// The video encoder the arguments name (`-c:v`), the last one when they
/// name it more than once, as ffmpeg takes it. None when they name none,
/// or [`check`] refuses them.
pub fn video_encoder(args: &[String]) -> Option<&str> {
    walk(args, Side::Video).ok()?.into_iter().filter(|o| o.name == "c:v").filter_map(|o| o.value).last()
}

/// The video arguments split into the filter chain they set (`-vf`) and
/// every other option, in order. Arguments [`check`] refuses have none.
pub(crate) fn video_filter(args: &[String]) -> (Option<&str>, Vec<&str>) {
    side_filter(args, Side::Video, "vf")
}

/// The audio arguments split into the filter chain they set (`-af`) and
/// every other option, in order. Arguments [`check`] refuses have none.
pub(crate) fn audio_filter(args: &[String]) -> (Option<&str>, Vec<&str>) {
    side_filter(args, Side::Audio, "af")
}

fn side_filter<'a>(args: &'a [String], side: Side, name: &'static str) -> (Option<&'a str>, Vec<&'a str>) {
    let Ok(options) = walk(args, side) else {
        return (None, Vec::new());
    };
    let mut filter = None;
    let mut rest = Vec::new();
    for o in options {
        if o.kind == Kind::Fftools(name) {
            filter = o.value;
            continue;
        }
        rest.push(o.token);
        rest.extend(o.value);
    }
    (filter, rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|a| a.to_string()).collect()
    }

    /// The code and argument `check` refuses `args` with.
    fn refused(args: &[&str], side: Side) -> (&'static str, Option<String>) {
        let r = check(&s(args), side).unwrap_err();
        (r.code, r.argument)
    }

    fn refused_text(text: &str, side: Side) -> (&'static str, Option<String>) {
        refused(&split(text).unwrap().iter().map(String::as_str).collect::<Vec<_>>(), side)
    }

    fn arg(a: &str) -> Option<String> {
        Some(a.to_string())
    }

    #[test]
    fn text_splits_as_a_shell_splits_words() {
        assert_eq!(split("").unwrap(), Vec::<String>::new());
        assert_eq!(split("  \n ").unwrap(), Vec::<String>::new());
        assert_eq!(split("-c:v libx265  -crf 20\n-preset slow").unwrap(), s(&["-c:v", "libx265", "-crf", "20", "-preset", "slow"]));
        assert_eq!(
            split(r#"-x265-params 'aq-mode=3:psy-rd=2.0' -metadata "title=A \"B\" \\ C""#).unwrap(),
            s(&["-x265-params", "aq-mode=3:psy-rd=2.0", "-metadata", r#"title=A "B" \ C"#])
        );
        assert_eq!(split(r"a\ b c''d").unwrap(), s(&["a b", "cd"]));
        assert_eq!(split("''").unwrap(), s(&[""]));
        assert_eq!(split(r#""a\nb""#).unwrap(), s(&[r"a\nb"]));
        // Nothing is expanded.
        assert_eq!(split("$HOME #x `y`").unwrap(), s(&["$HOME", "#x", "`y`"]));
        for bad in ["'open", "\"open", "end\\"] {
            assert_eq!(split(bad).unwrap_err().code, codes::EXPERT_TEXT, "{bad}");
        }
        assert_eq!(split("a\0b").unwrap_err().code, codes::EXPERT_TEXT);
    }

    #[test]
    fn a_backslash_before_a_line_break_joins_the_lines() {
        // The way a long command is written across lines.
        assert_eq!(split("-crf 20 \\\n-preset slow").unwrap(), s(&["-crf", "20", "-preset", "slow"]));
        assert_eq!(split("-c:v lib\\\nx265").unwrap(), s(&["-c:v", "libx265"]));
        assert_eq!(split("\\\n").unwrap(), Vec::<String>::new());
        // In double quotes too; and there `\$`, `` \` ``, `\"` and `\\`
        // are the character, any other `\` is kept.
        assert_eq!(split("\"a\\\nb\"").unwrap(), s(&["ab"]));
        assert_eq!(split(r#""\$x \`y\` \"z\" \\ \n""#).unwrap(), s(&[r#"$x `y` "z" \ \n"#]));
        // In single quotes nothing is special.
        assert_eq!(split("'a\\\nb'").unwrap(), s(&["a\\\nb"]));
        check(&split("-c:v libx265 -crf 20 \\\n-preset slow").unwrap(), Side::Video).unwrap();
    }

    #[test]
    fn the_text_and_its_tokens_are_bounded_before_they_are_read_whole() {
        assert_eq!(split(&" ".repeat(MAX_TEXT_BYTES + 1)).unwrap_err().code, codes::EXPERT_TOO_LONG);
        assert_eq!(split(&"-a ".repeat(MAX_ARGUMENTS)).unwrap().len(), MAX_ARGUMENTS);
        assert_eq!(split(&"-a ".repeat(MAX_ARGUMENTS + 1)).unwrap_err().code, codes::EXPERT_TOO_LONG);
        assert_eq!(split(&"x".repeat(MAX_ARGUMENT_BYTES)).unwrap().len(), 1);
        let long = split(&"x".repeat(MAX_ARGUMENT_BYTES + 1)).unwrap_err();
        assert_eq!((long.code, long.argument.map(|a| a.len())), (codes::EXPERT_TOO_LONG, Some(32)));
        // Tokens handed over already split are bounded the same way.
        assert_eq!(check(&vec!["-a".to_string(); MAX_ARGUMENTS + 1], Side::Audio).unwrap_err().code, codes::EXPERT_TOO_LONG);
        assert_eq!(check(&s(&["-c:a", &"x".repeat(MAX_ARGUMENT_BYTES + 1)]), Side::Audio).unwrap_err().code, codes::EXPERT_TOO_LONG);
        assert_eq!(check(&s(&["-c:a", "lib\0opus"]), Side::Audio).unwrap_err().code, codes::EXPERT_TEXT);
    }

    #[test]
    fn the_video_encoder_is_the_last_one_named() {
        assert_eq!(video_encoder(&s(&["-c:v", "libx265", "-crf", "20"])), Some("libx265"));
        assert_eq!(video_encoder(&s(&["-c:v", "libx265", "-c:v", "libsvtav1"])), Some("libsvtav1"));
        assert_eq!(video_encoder(&s(&["-crf", "20"])), None);
        // Another spelling is refused, so names none.
        assert_eq!(video_encoder(&s(&["-c:v", "libx265", "-vcodec", "libx264"])), None);
        assert_eq!(video_encoder(&s(&["-c:a", "libopus"])), None);
    }

    #[test]
    fn encode_settings_pass_with_their_values_unread() {
        check(
            &s(&["-c:v", "libsvtav1", "-crf", "30", "-preset", "4", "-svtav1-params", "tune=0", "-g", "-1", "-pix_fmt", "yuv420p10le", "-vf", "scale=-2:1080"]),
            Side::Video,
        )
        .unwrap();
        check(&s(&["-c:v", "libx265", "-x265-params", "csv=/tmp/x.csv", "-b:v", "8M", "-r", "24000/1001", "-noautoscale", "-tag:v", "hvc1"]), Side::Video)
            .unwrap();
        check(&s(&["-c:a", "libopus", "-b:a", "128k", "-ac", "2", "-af", "loudnorm", "-ab", "96k", "-metadata:s:a:0", "title=Stereo"]), Side::Audio).unwrap();
        check(&s(&["-c:a", "libopus", "-keep_metadata:a", "title"]), Side::Audio).unwrap();
        // Audio arguments need not name an encoder.
        check(&s(&["-b:a", "128k"]), Side::Audio).unwrap();
        check(&[], Side::Audio).unwrap();
    }

    #[test]
    fn a_word_where_an_option_belongs_is_an_output() {
        assert_eq!(refused(&["-c:v", "libx265", "out.mkv"], Side::Video), (codes::EXPERT_WORD, arg("out.mkv")));
        assert_eq!(refused(&["-b:a", "96k", "out.opus"], Side::Audio), (codes::EXPERT_WORD, arg("out.opus")));
        assert_eq!(refused(&["-c:v", "libx265", "-"], Side::Video), (codes::EXPERT_WORD, arg("-")));
        assert_eq!(refused(&["-c:v", "libx265", "-1"], Side::Video), (codes::EXPERT_WORD, arg("-1")));
        assert_eq!(refused(&["-c:v", "libx265", "-crf"], Side::Video), (codes::EXPERT_NO_VALUE, arg("-crf")));
    }

    #[test]
    fn a_double_dash_and_names_starting_with_a_dash_are_refused() {
        // ffmpeg reads the word after `--` as one more output.
        assert_eq!(refused_text("-c:v libx265 -- /any/writable/dir/x.mkv", Side::Video), (codes::EXPERT_OPTION, arg("--")));
        assert_eq!(refused(&["-c:a", "libopus", "--", "-"], Side::Audio), (codes::EXPERT_OPTION, arg("--")));
        assert_eq!(refused(&["-c:v", "libx265", "--help"], Side::Video), (codes::EXPERT_OPTION, arg("--help")));
        assert_eq!(refused(&["-c:v", "libx265", "---x", "1"], Side::Video), (codes::EXPERT_OPTION, arg("---x")));
    }

    #[test]
    fn options_that_write_files_or_urls_are_refused() {
        assert_eq!(refused_text("-c:v libx265 -vstats_file /path/to/scryer.db", Side::Video), (codes::EXPERT_OPTION, arg("-vstats_file")));
        assert_eq!(refused_text("-c:v libx265 -stats_enc_post tcp://host:9000", Side::Video), (codes::EXPERT_OPTION, arg("-stats_enc_post")));
        for option in [
            "-vstats",
            "-vstats_version",
            "-passlogfile",
            "-pass",
            "-sdp_file",
            "-stats_enc_pre",
            "-stats_mux_pre",
            "-stats_enc_pre_fmt",
            "-print_graphs",
            "-print_graphs_file",
            "-report",
            "-progress",
            "-dump",
            "-hex",
            "-debug_ts",
            "-attach",
            "-dump_attachment:t",
        ] {
            assert_eq!(refused(&["-c:v", "libx265", option, "x"], Side::Video), (codes::EXPERT_OPTION, arg(option)), "{option}");
        }
    }

    #[test]
    fn options_read_from_a_file_are_refused() {
        assert_eq!(refused(&["-c:v", "libx265", "-/vf", "graph.txt"], Side::Video), (codes::EXPERT_OPTION, arg("-/vf")));
        for option in ["-fpre", "-vpre", "-apre", "-spre", "-pre", "-pre:v"] {
            assert_eq!(refused(&["-c:v", "libx265", option, "slow"], Side::Video), (codes::EXPERT_OPTION, arg(option)), "{option}");
        }
    }

    #[test]
    fn the_input_outputs_and_timeline_are_the_pass_s() {
        for (args, argument) in [
            (vec!["-c:v", "libx265", "-i", "x.mkv"], "-i"),
            (vec!["-c:v", "libx265", "-i:0", "x.mkv"], "-i:0"),
            (vec!["-c:v", "libx265", "-f", "mp4"], "-f"),
            (vec!["-c:v", "libx265", "-map", "0:v"], "-map"),
            (vec!["-c:v", "libx265", "-filter_complex", "[0:v]null"], "-filter_complex"),
            (vec!["-c:v", "libx265", "-lavfi", "null"], "-lavfi"),
            (vec!["-c:v", "libx265", "-t", "10"], "-t"),
            (vec!["-c:v", "libx265", "-ss:v", "10"], "-ss:v"),
            (vec!["-c:v", "libx265", "-frames:v", "100"], "-frames:v"),
            (vec!["-c:v", "libx265", "-force_key_frames", "expr:1"], "-force_key_frames"),
            (vec!["-c:v", "libx265", "-filter_threads", "4"], "-filter_threads"),
            (vec!["-c:v", "libx265", "-y"], "-y"),
            (vec!["-c:v", "libx265", "-nostdin"], "-nostdin"),
            (vec!["-c:v", "libx265", "-loglevel", "debug"], "-loglevel"),
            (vec!["-c:v", "libx265", "-h"], "-h"),
            (vec!["-c:v", "libx265", "-init_hw_device", "vaapi=x:/dev/dri/renderD128"], "-init_hw_device"),
            (vec!["-c:v", "libx265", "-target", "pal-dvd"], "-target"),
        ] {
            assert_eq!(refused(&args, Side::Video), (codes::EXPERT_OPTION, arg(argument)), "{args:?}");
        }
        // `-no` only before a flag; before another option ffmpeg fails.
        assert_eq!(refused(&["-c:v", "libx265", "-nomap", "0"], Side::Video), (codes::EXPERT_OPTION, arg("-nomap")));
    }

    #[test]
    fn a_flag_is_read_as_ffmpeg_reads_it() {
        // `-copyinkf` takes no value, so `-report` is an option of its own.
        assert_eq!(refused_text("-c:v libx265 -copyinkf -report -crf 20", Side::Video), (codes::EXPERT_OPTION, arg("-copyinkf")));
        // A flag that is allowed takes no value: `x` is a stray word.
        assert_eq!(refused(&["-c:v", "libx265", "-bitexact", "x"], Side::Video), (codes::EXPERT_WORD, arg("x")));
        // `-apad` takes a value, and is refused for padding without end.
        assert_eq!(refused(&["-c:a", "libopus", "-apad", "pad_dur=2"], Side::Audio), (codes::EXPERT_OPTION, arg("-apad")));
    }

    #[test]
    fn the_encoder_and_filter_chain_have_one_spelling_each() {
        let video = |args: &[&str]| {
            let r = check(&s(args), Side::Video).unwrap_err();
            (r.code, r.argument, r.accepted)
        };
        let audio = |args: &[&str]| {
            let r = check(&s(args), Side::Audio).unwrap_err();
            (r.code, r.argument, r.accepted)
        };
        assert_eq!(video(&["-c:v", "libx265", "-c", "libx264"]), (codes::EXPERT_SPELLING, arg("-c"), Some("-c:v")));
        assert_eq!(video(&["-c:v", "libx265", "-filter", "scale=1280:-2"]), (codes::EXPERT_SPELLING, arg("-filter"), Some("-vf")));
        assert_eq!(video(&["-c", "copy"]), (codes::EXPERT_SPELLING, arg("-c"), Some("-c:v")));
        for option in ["-codec", "-vcodec", "-codec:v", "-c:V", "-c:v:0", "-c:0", "-c:a", "-acodec", "-scodec", "-dcodec"] {
            assert_eq!(video(&[option, "libx265"]), (codes::EXPERT_SPELLING, arg(option), Some("-c:v")), "{option}");
        }
        for option in ["-filter:v", "-filter:V", "-filter:0", "-vf:0", "-af"] {
            assert_eq!(video(&["-c:v", "libx265", option, "null"]), (codes::EXPERT_SPELLING, arg(option), Some("-vf")), "{option}");
        }
        for option in ["-c", "-codec:a", "-acodec", "-c:a:0", "-c:v"] {
            assert_eq!(audio(&[option, "libopus"]), (codes::EXPERT_SPELLING, arg(option), Some("-c:a")), "{option}");
        }
        for option in ["-filter:a", "-vf", "-af:0"] {
            assert_eq!(audio(&["-c:a", "libopus", option, "volume=2"]), (codes::EXPERT_SPELLING, arg(option), Some("-af")), "{option}");
        }
        assert_eq!(refused(&["-c:v", "libx265", "-vf", "scale=1280:-2", "-vf", "null"], Side::Video), (codes::EXPERT_FILTERS, arg("-vf")));
        assert_eq!(refused(&["-c:a", "libopus", "-af", "volume=2", "-af", "null"], Side::Audio), (codes::EXPERT_FILTERS, arg("-af")));
    }

    #[test]
    fn neither_side_names_a_copy_and_the_video_names_its_encoder() {
        assert_eq!(refused(&["-c:v", "copy"], Side::Video), (codes::EXPERT_ENCODER, arg("copy")));
        assert_eq!(refused(&["-c:a", "copy"], Side::Audio), (codes::EXPERT_ENCODER, arg("copy")));
        assert_eq!(refused(&["-crf", "20"], Side::Video), (codes::EXPERT_ENCODER, None));
    }

    #[test]
    fn neither_side_drops_or_remaps_the_pass_s_streams() {
        assert_eq!(refused(&["-c:a", "libopus", "-sn"], Side::Audio), (codes::EXPERT_OPTION, arg("-sn")));
        for option in ["-an", "-vn", "-sn", "-dn"] {
            assert_eq!(refused(&["-c:v", "libx265", option], Side::Video), (codes::EXPERT_OPTION, arg(option)), "{option}");
            assert_eq!(refused(&["-c:a", "libopus", option], Side::Audio), (codes::EXPERT_OPTION, arg(option)), "{option}");
        }
        for option in ["-map_metadata", "-map_chapters"] {
            assert_eq!(refused(&["-c:a", "libopus", option, "-1"], Side::Audio), (codes::EXPERT_OPTION, arg(option)), "{option}");
            assert_eq!(refused(&["-c:v", "libx265", option, "-1"], Side::Video), (codes::EXPERT_OPTION, arg(option)), "{option}");
        }
    }

    #[test]
    fn audio_arguments_touch_only_audio_streams() {
        for option in ["-metadata", "-metadata:s:s:0", "-metadata:g", "-metadata:s", "-keep_metadata", "-keep_metadata:s"] {
            assert_eq!(refused(&["-c:a", "libopus", option, "x"], Side::Audio), (codes::EXPERT_STREAMS, arg(option)), "{option}");
        }
        // The video output holds only the video, so the video side may.
        check(&s(&["-c:v", "libx265", "-metadata", "title=x", "-disposition", "0"]), Side::Video).unwrap();
    }

    #[test]
    fn an_option_that_only_shapes_the_encode_passes_on_either_side() {
        // Whether these make a good encode is the operator's to judge.
        check(&s(&["-c:a", "libopus", "-r", "24", "-pix_fmt", "yuv420p"]), Side::Audio).unwrap();
        check(&s(&["-c:v", "libx265", "-ar", "48000", "-ab", "96k"]), Side::Video).unwrap();
        check(&s(&["-c:a", "libopus", "-disposition:a:1", "default", "-tag:a", "Opus", "-atag", "Opus", "-bsf:a", "null"]), Side::Audio).unwrap();
        check(
            &s(&[
                "-c:v",
                "libx265",
                "-time_base",
                "1/1000",
                "-enc_time_base",
                "demux",
                "-streamid",
                "0:1",
                "-display_rotation",
                "90",
                "-nodisplay_hflip",
                "-mastering_display",
                "x",
                "-reinit_filter",
                "0",
                "-stream_loop",
                "1",
                "-discard",
                "none",
                "-bitexact",
                "-muxdelay",
                "0",
            ]),
            Side::Video,
        )
        .unwrap();
        // Each still takes the value its arity says, so pairing stays exact:
        // `-autorotate` is a flag, and `x` after it is a stray word.
        assert_eq!(refused(&["-c:v", "libx265", "-autorotate", "x"], Side::Video), (codes::EXPERT_WORD, arg("x")));
    }

    #[test]
    fn printing_options_and_filter_scripts_are_refused() {
        for option in ["-version", "-hwaccels", "-encoders", "-L", "-sources"] {
            assert_eq!(refused(&["-c:v", "libx265", option], Side::Video), (codes::EXPERT_OPTION, arg(option)), "{option}");
        }
        for option in ["-filter_script", "-filter_complex_script", "-filter_script:v"] {
            assert_eq!(refused(&["-c:v", "libx265", option, "graph.txt"], Side::Video), (codes::EXPERT_OPTION, arg(option)), "{option}");
        }
        for option in ["-hwaccel", "-vaapi_device", "-shortest", "-copyts", "-sseof", "-ignore_unknown"] {
            let args = if fftools(option.trim_start_matches('-')).map(|(_, a)| a) == Some(Flag) {
                vec!["-c:v", "libx265", option]
            } else {
                vec!["-c:v", "libx265", option, "x"]
            };
            assert_eq!(refused(&args, Side::Video), (codes::EXPERT_OPTION, arg(option)), "{option}");
        }
    }

    #[test]
    fn the_segment_muxer_is_the_pass_s() {
        for (option, value) in [
            ("-segment_list_entry_prefix", "../../"),
            ("-segment_wrap", "1"),
            ("-segment_format", "mp4"),
            ("-strftime", "1"),
            ("-break_non_keyframes", "1"),
            ("-reset_timestamps", "1"),
            ("-initial_offset", "1"),
            ("-increment_tc", "1"),
            ("-write_empty_segments", "1"),
        ] {
            assert_eq!(refused(&["-c:v", "libx265", option, value], Side::Video), (codes::EXPERT_OPTION, arg(option)), "{option}");
        }
    }

    #[test]
    fn the_filter_chain_is_taken_apart_from_the_other_options() {
        let args = s(&["-c:v", "libx265", "-vf", "hqdn3d=2", "-crf", "20", "-noautoscale"]);
        assert_eq!(video_filter(&args), (Some("hqdn3d=2"), vec!["-c:v", "libx265", "-crf", "20", "-noautoscale"]));
        assert_eq!(video_filter(&s(&["-c:v", "libx265"])), (None, vec!["-c:v", "libx265"]));
    }

    #[test]
    fn the_option_table_names_each_option_once_and_refuses_only_what_it_holds() {
        let mut names: Vec<_> = FFTOOLS.iter().map(|(n, _)| *n).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), FFTOOLS.len());
        let mut refused_names = REFUSED.to_vec();
        refused_names.sort();
        refused_names.dedup();
        assert_eq!(refused_names.len(), REFUSED.len());
        for name in REFUSED {
            assert!(fftools(name).is_some(), "{name} is not one of ffmpeg's options");
        }
        for name in FILTER_SCRIPTS {
            assert!(fftools(name).is_none(), "{name}");
        }
        for name in STREAM_SCOPED {
            assert!(fftools(name).is_some_and(|(n, arity)| !is_refused(n, arity)), "{name}");
        }
        // Spot checks against ffmpeg_opt.c.
        assert_eq!(fftools("copyinkf"), Some(("copyinkf", Flag)));
        assert_eq!(fftools("apad"), Some(("apad", Value)));
        assert_eq!(fftools("vstats"), Some(("vstats", Flag)));
        assert_eq!(fftools("report"), Some(("report", Flag)));
        assert_eq!(fftools("version"), Some(("version", Exit)));
        assert_eq!(fftools("crf"), None);
    }
}
