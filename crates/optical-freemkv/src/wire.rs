//! What the helper writes: one JSON object per line on standard output.

use serde::{Deserialize, Serialize};

/// The longest line the helper writes. The worker refuses a longer one.
pub const MAX_LINE: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
pub enum Event {
    /// A step of the run has begun. Written at each step boundary, so the
    /// worker sees the helper working before its copy reports progress.
    Phase { phase: Phase },
    /// Bytes copied (good and unreadable together) of the disc's total.
    Progress { done: u64, total: u64 },
    /// The copy met bytes it could not read and wrote zeroes for them, in the
    /// file at `path` within the tree; `None` when it cannot tell which.
    /// Once a file, while it is copied.
    Unreadable {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    /// One file's result, once a file: while the copy goes on for one found
    /// whole, under the name it keeps, and after the copy has ended for the
    /// rest. `path` is the file's path within the tree, `/`-separated. A file
    /// with unreadable bytes was written in full with those ranges
    /// zero-filled. One reported before the end stands whatever the end is.
    File { path: String, bytes_unreadable: u64, complete: bool },
    /// The last line. `code` is the library's error code when it had one.
    End {
        end: End,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<u16>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Opening the drive.
    Opening,
    /// Scanning the disc.
    Scanning,
    /// Taking the disc's keys.
    Keys,
    /// Copying the tree.
    Copying,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum End {
    /// The copy ran to its end. The `File` lines say what it is worth.
    Done,
    Cancelled,
    /// The drive could not be opened or used.
    CannotOpen,
    /// The disc needs keys the helper does not have.
    KeysMissing,
    /// The arguments were refused.
    Usage,
    Failed,
}

impl Event {
    /// The event as one line, newline included.
    pub fn line(&self) -> String {
        let mut line = serde_json::to_string(self).expect("an event serializes");
        line.push('\n');
        line
    }

    pub fn parse(line: &str) -> Option<Self> {
        serde_json::from_str(line.trim_end()).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_round_trip() {
        let events = [
            Event::Phase { phase: Phase::Opening },
            Event::Phase { phase: Phase::Keys },
            Event::Progress { done: 6_144, total: 1 << 40 },
            Event::Unreadable { path: Some("BDMV/STREAM/00001.m2ts".into()) },
            Event::Unreadable { path: None },
            Event::File { path: "BDMV/STREAM/00001.m2ts".into(), bytes_unreadable: 2_048, complete: true },
            Event::File { path: "BDMV/STREAM/00002.m2ts".into(), bytes_unreadable: 0, complete: false },
            Event::End { end: End::Done, code: None },
            Event::End { end: End::KeysMissing, code: Some(7000) },
        ];
        for event in events {
            let line = event.line();
            assert!(line.ends_with('\n') && !line[..line.len() - 1].contains('\n'));
            assert_eq!(Event::parse(&line), Some(event));
        }
        assert_eq!(Event::End { end: End::Done, code: None }.line(), "{\"event\":\"end\",\"end\":\"done\"}\n");
        assert_eq!(Event::Phase { phase: Phase::Scanning }.line(), "{\"event\":\"phase\",\"phase\":\"scanning\"}\n");
    }

    #[test]
    fn an_unknown_or_malformed_line_is_not_an_event() {
        for line in [
            "",
            "{}",
            "not json",
            "{\"event\":\"file\",\"path\":\"a\"}",
            "{\"event\":\"end\",\"end\":\"maybe\"}",
            "{\"event\":\"phase\",\"phase\":\"updating\"}",
            "{\"event\":\"progress\",\"done\":1,\"total\":2,\"extra\":3}",
        ] {
            assert_eq!(Event::parse(line), None, "{line}");
        }
    }
}
