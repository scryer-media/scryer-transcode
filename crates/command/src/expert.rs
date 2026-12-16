//! An Expert profile's own ffmpeg arguments.
//!
//! An Expert profile replaces the modelled encoder settings of a side (the
//! video, or the audio) with ffmpeg options its operator writes. The pass
//! still owns everything around them: the one input, the stream mapping,
//! the copied subtitles and attachments, the Matroska outputs, the progress
//! report and the cuts. So the operator's options may only describe how the
//! side is encoded: [`check`] refuses an input, an output, a container
//! format, a stream map, a filter graph, a cut of the timeline, the global
//! options the pass sets itself, and an option read from a file.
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

/// The most tokens one side's arguments may hold.
pub const MAX_ARGUMENTS: usize = 256;
/// The longest token.
pub const MAX_ARGUMENT_BYTES: usize = 4096;

/// Options that take no value: ffmpeg's boolean options that may appear
/// among an output's options. Every other option takes the token after it.
/// A boolean option is also written `-no<name>`.
const VALUELESS: &[&str] = &[
    "an",
    "vn",
    "sn",
    "dn",
    "shortest",
    "copyts",
    "copytb",
    "start_at_zero",
    "autorotate",
    "autoscale",
    "accurate_seek",
    "seek_timestamp",
    "copypriorss",
    "apad",
    "reinit_filter",
    "fix_sub_duration",
    "fix_sub_duration_heartbeat",
    "bitexact",
    "guess_layout_max",
];

/// Options the pass owns, or that would reach past the encode: refused in
/// either side's arguments. Named without the leading `-` and without a
/// stream specifier.
const REFUSED: &[&str] = &[
    // The input, the outputs and their container.
    "i",
    "f",
    "y",
    "n",
    "map",
    "map_channel",
    "attach",
    "dump_attachment",
    // Filter graphs that name streams of their own.
    "filter_complex",
    "lavfi",
    "filter_complex_script",
    "filter_script",
    // The timeline, which the pass cuts and resumes.
    "ss",
    "sseof",
    "t",
    "to",
    "itsoffset",
    "fs",
    "frames",
    "vframes",
    "aframes",
    "dframes",
    // Global options the pass sets, and its progress report.
    "progress",
    "stats",
    "nostats",
    "stats_period",
    "loglevel",
    "v",
    "report",
    "nostdin",
    "stdin",
    "filter_threads",
    "filter_complex_threads",
    "hide_banner",
    "benchmark",
    "benchmark_all",
    "xerror",
    "abort_on",
    "max_error_rate",
    // Devices and input decoding, which the pass sets up.
    "init_hw_device",
    "filter_hw_device",
    "hwaccel",
    "hwaccel_device",
    "hwaccel_output_format",
    "protocol_whitelist",
    "protocol_blacklist",
];

/// The options that name the video encoder, by their name without the `-`.
const VIDEO_CODEC: &[&str] = &["c:v", "c:v:0", "codec:v", "codec:v:0", "vcodec"];

/// The options that set the video's filter chain.
const VIDEO_FILTER: &[&str] = &["vf", "filter:v", "filter:v:0"];

fn refused(detail: impl Into<String>, argument: &str) -> Refusal {
    Refusal::new(codes::EXPERT_ARGUMENTS, detail).with_argument(argument)
}

/// The tokens of `text`, as a POSIX shell splits words: white space between
/// words, `'…'` taken as written, `"…"` with `\"` and `\\` read as the
/// character, and a backslash outside quotes taking the next character as
/// written. An unclosed quote, a trailing backslash, too many tokens or one
/// too long is refused. Blank text has none.
pub fn split(text: &str) -> Result<Vec<String>, Refusal> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => word.push(c),
                        None => return Err(refused("a single quote is not closed", "'")),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(c @ ('"' | '\\')) => word.push(c),
                            Some(c) => {
                                word.push('\\');
                                word.push(c);
                            }
                            None => return Err(refused("a double quote is not closed", "\"")),
                        },
                        Some(c) => word.push(c),
                        None => return Err(refused("a double quote is not closed", "\"")),
                    }
                }
            }
            '\\' => {
                in_word = true;
                match chars.next() {
                    Some(c) => word.push(c),
                    None => return Err(refused("the arguments end in a backslash", "\\")),
                }
            }
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    if in_word {
        out.push(word);
    }
    if out.len() > MAX_ARGUMENTS {
        return Err(Refusal::new(codes::EXPERT_ARGUMENTS, format!("more than {MAX_ARGUMENTS} arguments")));
    }
    if let Some(long) = out.iter().find(|a| a.len() > MAX_ARGUMENT_BYTES) {
        return Err(refused(format!("an argument longer than {MAX_ARGUMENT_BYTES} bytes"), &long.chars().take(32).collect::<String>()));
    }
    Ok(out)
}

/// The option a token names, without its `-`; None for a value (a token
/// that does not start with `-`, or a negative number).
fn option_name(token: &str) -> Option<&str> {
    let name = token.strip_prefix('-')?;
    if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
        return None;
    }
    Some(name)
}

/// The option's name without a stream specifier (`b:a:0` is `b`).
fn base_name(name: &str) -> &str {
    name.split(':').next().unwrap_or(name)
}

fn takes_value(name: &str) -> bool {
    let base = base_name(name);
    let plain = |n: &str| VALUELESS.contains(&n);
    !(plain(base) || base.strip_prefix("no").is_some_and(plain))
}

/// The options and their values, in order: `(name, value)`, the value None
/// for an option that takes none. Refuses a token where an option belongs
/// (an output path) and an option with no value after it.
fn options(args: &[String]) -> Result<Vec<(&str, Option<&str>)>, Refusal> {
    let mut out = Vec::new();
    let mut tokens = args.iter();
    while let Some(token) = tokens.next() {
        let Some(name) = option_name(token) else {
            return Err(refused("a word that is not an option or its value; the output is Scryer's", token));
        };
        if !takes_value(name) {
            out.push((name, None));
            continue;
        }
        match tokens.next() {
            Some(value) => out.push((name, Some(value.as_str()))),
            None => return Err(refused("an option with no value after it", token)),
        }
    }
    Ok(out)
}

/// Refuses arguments that reach past the side's encode (see the module
/// documentation). The video side must name its encoder, and not as a copy.
pub fn check(args: &[String], side: Side) -> Result<(), Refusal> {
    if args.len() > MAX_ARGUMENTS {
        return Err(Refusal::new(codes::EXPERT_ARGUMENTS, format!("more than {MAX_ARGUMENTS} arguments")));
    }
    if args.iter().any(|a| a.len() > MAX_ARGUMENT_BYTES || a.contains('\0')) {
        return Err(Refusal::new(codes::EXPERT_ARGUMENTS, format!("an argument longer than {MAX_ARGUMENT_BYTES} bytes or holding NUL")));
    }
    let options = options(args)?;
    for (name, _) in &options {
        // `-/name` reads the option's value from a file.
        if name.starts_with('/') {
            return Err(refused("an option whose value is read from a file", &format!("-{name}")));
        }
        let base = base_name(name);
        if REFUSED.contains(&base) || base.strip_prefix("no").is_some_and(|n| REFUSED.contains(&n)) {
            return Err(refused("an option Scryer sets itself, or that reaches past the encode", &format!("-{name}")));
        }
    }
    if side == Side::Video {
        let filters = options.iter().filter(|(n, _)| VIDEO_FILTER.contains(n)).count();
        if filters > 1 {
            return Err(refused("more than one video filter chain", "-vf"));
        }
        match video_encoder(args) {
            None => return Err(Refusal::new(codes::EXPERT_ARGUMENTS, "the video arguments name no encoder (-c:v)")),
            Some("copy") => return Err(refused("the video arguments copy the video; leave them blank to copy it", "copy")),
            Some(_) => {}
        }
    }
    Ok(())
}

/// The video encoder the arguments name (`-c:v`, `-codec:v`, `-vcodec`),
/// the last one when they name it more than once, as ffmpeg takes it.
/// None when they name none, or are not well formed.
pub fn video_encoder(args: &[String]) -> Option<&str> {
    options(args).ok()?.into_iter().filter(|(n, _)| VIDEO_CODEC.contains(n)).filter_map(|(_, v)| v).last()
}

/// The video arguments split into the filter chain they set (`-vf`) and
/// every other option, in order.
pub(crate) fn video_filter(args: &[String]) -> (Option<&str>, Vec<&str>) {
    let mut filter = None;
    let mut rest = Vec::new();
    let mut tokens = args.iter();
    while let Some(token) = tokens.next() {
        let name = option_name(token);
        let value = name.filter(|n| takes_value(n)).and_then(|_| tokens.next());
        if name.is_some_and(|n| VIDEO_FILTER.contains(&n)) {
            filter = value.map(String::as_str);
            continue;
        }
        rest.push(token.as_str());
        rest.extend(value.map(String::as_str));
    }
    (filter, rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|a| a.to_string()).collect()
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
        for bad in ["'open", "\"open", "end\\"] {
            assert_eq!(split(bad).unwrap_err().code, codes::EXPERT_ARGUMENTS, "{bad}");
        }
        assert!(split(&"-a ".repeat(MAX_ARGUMENTS + 1)).is_err());
        assert!(split(&"x".repeat(MAX_ARGUMENT_BYTES + 1)).is_err());
    }

    #[test]
    fn the_video_encoder_is_the_last_one_named() {
        assert_eq!(video_encoder(&s(&["-c:v", "libx265", "-crf", "20"])), Some("libx265"));
        assert_eq!(video_encoder(&s(&["-vcodec", "libx265", "-codec:v", "libsvtav1"])), Some("libsvtav1"));
        assert_eq!(video_encoder(&s(&["-c:v:0", "hevc_nvenc"])), Some("hevc_nvenc"));
        assert_eq!(video_encoder(&s(&["-crf", "20"])), None);
        // `-c:a` names the audio encoder, not the video's.
        assert_eq!(video_encoder(&s(&["-c:a", "libopus"])), None);
    }

    #[test]
    fn arguments_that_reach_past_the_encode_are_refused() {
        let ok = s(&["-c:v", "libsvtav1", "-crf", "30", "-preset", "4", "-svtav1-params", "tune=0", "-g", "-1", "-an", "-pix_fmt", "yuv420p10le"]);
        check(&ok, Side::Video).unwrap();
        check(&s(&["-c:a", "libopus", "-b:a", "128k", "-ac", "2", "-af", "loudnorm"]), Side::Audio).unwrap();
        check(&[], Side::Audio).unwrap();
        for (args, argument) in [
            (vec!["-c:v", "libx265", "-i", "x.mkv"], "-i"),
            (vec!["-c:v", "libx265", "-f", "mp4"], "-f"),
            (vec!["-c:v", "libx265", "out.mkv"], "out.mkv"),
            (vec!["-c:v", "libx265", "-crf"], "-crf"),
            (vec!["-c:v", "libx265", "-map", "0:v"], "-map"),
            (vec!["-c:v", "libx265", "-filter_complex", "[0:v]null"], "-filter_complex"),
            (vec!["-c:v", "libx265", "-t", "10"], "-t"),
            (vec!["-c:v", "libx265", "-ss:v", "10"], "-ss:v"),
            (vec!["-c:v", "libx265", "-y"], "-y"),
            (vec!["-c:v", "libx265", "-progress", "pipe:2"], "-progress"),
            (vec!["-c:v", "libx265", "-/vf", "graph.txt"], "-/vf"),
            (vec!["-c:v", "libx265", "-vf", "scale=1280:-2", "-filter:v", "null"], "-vf"),
            (vec!["-c:v", "copy"], "copy"),
        ] {
            let refusal = check(&s(&args), Side::Video).unwrap_err();
            assert_eq!(refusal.code, codes::EXPERT_ARGUMENTS, "{args:?}");
            assert_eq!(refusal.argument.as_deref(), Some(argument), "{args:?}");
        }
        let none = check(&s(&["-crf", "20"]), Side::Video).unwrap_err();
        assert_eq!((none.code, none.argument), (codes::EXPERT_ARGUMENTS, None));
        assert_eq!(check(&s(&["-b:a", "96k", "out.opus"]), Side::Audio).unwrap_err().argument.as_deref(), Some("out.opus"));
    }

    #[test]
    fn value_less_options_take_no_value_and_negative_numbers_are_values() {
        check(&s(&["-c:v", "libx265", "-an", "-sn", "-noautorotate", "-g", "-1", "-crf", "18"]), Side::Video).unwrap();
        // `-an` takes no value, so `x` is a stray word.
        assert!(check(&s(&["-c:v", "libx265", "-an", "x"]), Side::Video).is_err());
    }

    #[test]
    fn the_filter_chain_is_taken_apart_from_the_other_options() {
        let args = s(&["-c:v", "libx265", "-vf", "hqdn3d=2", "-crf", "20", "-an"]);
        assert_eq!(video_filter(&args), (Some("hqdn3d=2"), vec!["-c:v", "libx265", "-crf", "20", "-an"]));
        assert_eq!(video_filter(&s(&["-c:v", "libx265"])), (None, vec!["-c:v", "libx265"]));
    }
}
