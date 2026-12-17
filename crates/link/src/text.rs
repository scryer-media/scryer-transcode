//! Text a peer sends that can end up in a log line or on a screen.
//!
//! Control characters (C0, DEL, C1), format characters (Unicode category
//! Cf: bidirectional embedding, override, isolate and marks, zero-width
//! characters, the byte order mark, invisible operators and tag
//! characters), and the line and paragraph separators (Zl, Zp) can forge
//! log lines, hide text or reorder what a reader sees.
//!
//! Two classes:
//! - Names (a worker name, the handshake's name): every control, Cf, Zl and
//!   Zp character is refused ([`is_clean_name`]).
//! - Message text (log messages and fields, report detail lines, OS and
//!   ffmpeg facts): the same, except that U+200C ZERO WIDTH NON-JOINER and
//!   U+200D ZERO WIDTH JOINER stay, because scripts and emoji sequences
//!   need them to render correctly ([`is_clean`]).
//!
//! The sending side replaces them ([`scrub`], [`scrub_name`]); the
//! accepting side refuses text that still holds one with
//! `LINK_TEXT_UNPRINTABLE`.

/// What a character that may not appear is replaced with.
pub const REPLACEMENT: char = '\u{FFFD}';

/// Unicode general category Cf (format), as of Unicode 16.
fn format_char(c: char) -> bool {
    matches!(c,
        '\u{00AD}'
        | '\u{0600}'..='\u{0605}'
        | '\u{061C}'
        | '\u{06DD}'
        | '\u{070F}'
        | '\u{0890}'..='\u{0891}'
        | '\u{08E2}'
        | '\u{180E}'
        | '\u{200B}'..='\u{200F}'
        | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{2064}'
        | '\u{2066}'..='\u{206F}'
        | '\u{FEFF}'
        | '\u{FFF9}'..='\u{FFFB}'
        | '\u{110BD}'
        | '\u{110CD}'
        | '\u{13430}'..='\u{1343F}'
        | '\u{1BCA0}'..='\u{1BCA3}'
        | '\u{1D173}'..='\u{1D17A}'
        | '\u{E0001}'
        | '\u{E0020}'..='\u{E007F}')
}

fn unprintable_name(c: char) -> bool {
    c.is_control() || format_char(c) || matches!(c, '\u{2028}' | '\u{2029}')
}

fn unprintable(c: char) -> bool {
    unprintable_name(c) && !matches!(c, '\u{200C}' | '\u{200D}')
}

/// No character that may not appear in a peer's message text.
pub fn is_clean(s: &str) -> bool {
    !s.chars().any(unprintable)
}

/// No character that may not appear in a name.
pub fn is_clean_name(s: &str) -> bool {
    !s.chars().any(unprintable_name)
}

fn replace(s: &mut String, bad: fn(char) -> bool) {
    if !s.chars().any(bad) {
        return;
    }
    *s = s
        .chars()
        .map(|c| {
            if c == '\t' {
                ' '
            } else if bad(c) {
                REPLACEMENT
            } else {
                c
            }
        })
        .collect();
}

/// Replace every character [`is_clean`] refuses with [`REPLACEMENT`] (a tab
/// with a space). The result can be longer than `s`: cut it to its bound
/// afterwards.
pub fn scrub(s: &mut String) {
    replace(s, unprintable);
}

/// [`scrub`] for names: also replaces the zero-width joiners.
pub fn scrub_name(s: &mut String) {
    replace(s, unprintable_name);
}

/// [`scrub`] each line of `s`, keeping the line breaks (`\n`).
pub fn scrub_lines(s: &mut String) {
    if s.split('\n').all(is_clean) {
        return;
    }
    *s = s
        .split('\n')
        .map(|l| {
            let mut l = l.to_string();
            scrub(&mut l);
            l
        })
        .collect::<Vec<_>>()
        .join("\n");
}

/// Whether each line of `s` is [`is_clean`].
pub fn is_clean_lines(s: &str) -> bool {
    s.split('\n').all(is_clean)
}

/// Cut `s` to at most `max` bytes at a character boundary.
pub fn cut(s: &mut String, max: usize) {
    let mut n = max.min(s.len());
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    s.truncate(n);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forged_lines_and_reordering_are_caught_and_replaced() {
        for bad in [
            "a\nb",
            "a\rb",
            "\x1b[31mred",
            "x\u{7f}",
            "x\u{85}y",
            "evil\u{202E}txt.exe",
            "a\u{2066}b",
            "a\u{2028}b",
            "nul\0",
            "zero\u{200B}width",
            "bom\u{FEFF}",
            "tag\u{E0041}",
            "soft\u{00AD}hyphen",
            "word\u{2060}joiner",
        ] {
            assert!(!is_clean(bad), "{bad:?}");
            assert!(!is_clean_name(bad), "{bad:?}");
            let mut s = bad.to_string();
            scrub(&mut s);
            assert!(is_clean(&s), "{s:?}");
        }
        for good in ["Fixture Worker", "Größe 4K · HDR", "工作站", "a-b_c.d (2)"] {
            assert!(is_clean(good) && is_clean_name(good));
            let mut s = good.to_string();
            scrub(&mut s);
            assert_eq!(s, good);
        }
        let mut t = "a\tb".to_string();
        scrub(&mut t);
        assert_eq!(t, "a b");
    }

    /// Joiners render scripts and emoji in messages; a name refuses them.
    #[test]
    fn joiners_stay_in_messages_and_leave_names() {
        let s = "\u{1F468}\u{200D}\u{1F4BB} \u{0915}\u{094D}\u{200C}\u{0937}";
        assert!(is_clean(s));
        assert!(!is_clean_name(s));
        let mut n = s.to_string();
        scrub_name(&mut n);
        assert!(is_clean_name(&n));
    }

    #[test]
    fn cut_keeps_whole_characters() {
        let mut s = "ab工".to_string();
        cut(&mut s, 4);
        assert_eq!(s, "ab");
    }
}
