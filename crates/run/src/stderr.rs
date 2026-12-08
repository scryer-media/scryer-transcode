//! ffmpeg's standard error: its `-progress` report and its log.

use scryer_transcode_command::progress::{Line, ProgressReader};
use scryer_transcode_link::pass::PassWatch;
use tokio::io::{AsyncRead, AsyncReadExt};

/// Most bytes of ffmpeg's log kept for a failed pass's report.
pub const STDERR_KEEP: usize = 16 * 1024;

/// What happens to a line longer than its bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineCut {
    /// It is cut into lines of at most this many bytes.
    Split(usize),
    /// Only its first this many bytes are kept; the rest is dropped.
    Truncate(usize),
}

/// Splits ffmpeg's standard error into lines at `\n` or `\r` (progress
/// lines end in `\r`), bounding each line as its [`LineCut`] says. Empty
/// lines are skipped.
#[derive(Debug)]
pub struct LogLines {
    buf: Vec<u8>,
    cut: LineCut,
    truncated: bool,
}

impl LogLines {
    pub fn new(cut: LineCut) -> Self {
        Self { buf: Vec::new(), cut, truncated: false }
    }

    /// Feed bytes; `each` gets every whole line, and whether it was
    /// truncated.
    pub fn feed(&mut self, data: &[u8], mut each: impl FnMut(&str, bool)) {
        for &b in data {
            if b == b'\n' || b == b'\r' {
                self.flush(&mut each);
                continue;
            }
            match self.cut {
                LineCut::Split(max) => {
                    self.buf.push(b);
                    if self.buf.len() >= max.max(1) {
                        self.flush(&mut each);
                    }
                }
                LineCut::Truncate(max) => {
                    if self.buf.len() < max.max(1) {
                        self.buf.push(b);
                    } else {
                        self.truncated = true;
                    }
                }
            }
        }
    }

    /// The line under way, if any.
    pub fn flush(&mut self, mut each: impl FnMut(&str, bool)) {
        if !self.buf.is_empty() {
            each(&String::from_utf8_lossy(&self.buf), std::mem::take(&mut self.truncated));
            self.buf.clear();
        }
    }
}

/// What standard error carried.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LogStats {
    pub bytes: u64,
    /// Log lines read (progress lines are not counted).
    pub lines: u64,
    /// Log lines longer than the bound, truncated to it.
    pub truncated_lines: u64,
    /// The stream ended with an error rather than at its end.
    pub cut_short: bool,
}

/// Read standard error to its end. `-progress` report lines go to `watch`
/// only; every log line goes to `on_log`, in order, and into the kept
/// tail. Returns what was read and the last [`STDERR_KEEP`] bytes of the
/// log, from a line start ([`tail_from_line`]).
pub async fn read_log<R: AsyncRead + Unpin>(mut stream: R, cut: LineCut, watch: &PassWatch, mut on_log: impl FnMut(&str)) -> (LogStats, String) {
    let mut stats = LogStats::default();
    let mut keep: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; 16 * 1024];
    let mut lines = LogLines::new(cut);
    let mut progress = ProgressReader::default();
    let mut each = |l: &str, truncated: bool| match progress.line(l) {
        Line::Field => {}
        Line::Block(p) => watch.progress(&p),
        Line::Log => {
            stats.lines += 1;
            if truncated {
                stats.truncated_lines += 1;
            }
            keep.extend_from_slice(l.as_bytes());
            keep.push(b'\n');
            if keep.len() > 2 * STDERR_KEEP {
                keep.drain(..keep.len() - STDERR_KEEP);
            }
            on_log(l);
        }
    };
    let mut cut_short = false;
    let mut bytes = 0u64;
    loop {
        match stream.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                bytes = bytes.saturating_add(n as u64);
                lines.feed(&buf[..n], &mut each);
            }
            Err(_) => {
                cut_short = true;
                break;
            }
        }
    }
    lines.flush(&mut each);
    stats.bytes = bytes;
    stats.cut_short = cut_short;
    (stats, tail_from_line(&keep, STDERR_KEEP))
}

/// The last `max` bytes of `keep`, starting after the first line break in
/// them when the cut lands inside a line, so the tail never opens with a
/// partial line (or half a UTF-8 character).
pub fn tail_from_line(keep: &[u8], max: usize) -> String {
    let mut from = keep.len().saturating_sub(max);
    if from > 0
        && let Some(nl) = keep[from - 1..].iter().position(|&b| b == b'\n' || b == b'\r')
    {
        from += nl;
    }
    String::from_utf8_lossy(&keep[from..]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(cut: LineCut, chunks: &[&[u8]]) -> Vec<(String, bool)> {
        let mut l = LogLines::new(cut);
        let mut out = Vec::new();
        for c in chunks {
            l.feed(c, |s, t| out.push((s.to_string(), t)));
        }
        l.flush(|s, t| out.push((s.to_string(), t)));
        out
    }

    #[test]
    fn lines_split_on_both_ends_and_skip_empty_ones() {
        let out = split(LineCut::Split(4096), &[b"one\ntwo\rthr", b"ee\n", b"\r\n\nlast"]);
        let names: Vec<&str> = out.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(names, vec!["one", "two", "three", "last"]);
    }

    #[test]
    fn a_long_line_is_split_or_truncated_as_asked() {
        let long = vec![b'a'; 10];
        let out = split(LineCut::Split(4), &[&long, b"\nb\n"]);
        assert_eq!(out, vec![("aaaa".into(), false), ("aaaa".into(), false), ("aa".into(), false), ("b".into(), false)]);
        let out = split(LineCut::Truncate(4), &[&long, b"\nb\n"]);
        assert_eq!(out, vec![("aaaa".into(), true), ("b".into(), false)]);
    }

    #[test]
    fn the_tail_starts_at_a_line() {
        assert_eq!(tail_from_line(b"first line\nsecond\nthird", 10), "third");
        assert_eq!(tail_from_line(b"first line\nsecond\nthird", 12), "second\nthird", "a cut on a line start keeps that line");
        assert_eq!(tail_from_line(b"abc\ndef", 4), "def", "a cut right after a break keeps the next line");
        assert_eq!(tail_from_line(b"short\nx", 100), "short\nx");
        assert_eq!(tail_from_line("é\r1".as_bytes(), 3), "1");
    }

    /// Progress goes to the watch only; log lines reach the caller, the
    /// tail and the counts; a stream cut by an error says so.
    #[tokio::test]
    async fn progress_goes_to_the_watch_and_log_lines_to_the_caller() {
        struct Failing(Option<&'static [u8]>);
        impl AsyncRead for Failing {
            fn poll_read(
                mut self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(match self.0.take() {
                    Some(b) => {
                        buf.put_slice(b);
                        Ok(())
                    }
                    None => Err(std::io::Error::other("cut")),
                })
            }
        }
        let text: &[u8] = b"[info] Stream mapping:\nout_time_us=2000000\nprogress=continue\n[error] boom";
        let watch = PassWatch::default();
        let mut seen = Vec::new();
        let (stats, tail) = read_log(Failing(Some(text)), LineCut::Truncate(64), &watch, |l| seen.push(l.to_string())).await;
        assert_eq!(seen, vec!["[info] Stream mapping:", "[error] boom"]);
        assert_eq!(tail, "[info] Stream mapping:\n[error] boom\n");
        assert_eq!(stats, LogStats { bytes: text.len() as u64, lines: 2, truncated_lines: 0, cut_short: true });
        assert_eq!(watch.furthest().out_time_us, Some(2_000_000));
    }

    /// The kept tail is bounded however much is read.
    #[tokio::test]
    async fn the_kept_tail_is_bounded() {
        let mut text = Vec::new();
        for i in 0..10_000 {
            text.extend_from_slice(format!("line {i}\n").as_bytes());
        }
        let watch = PassWatch::default();
        let (stats, tail) = read_log(&text[..], LineCut::Split(4096), &watch, |_| {}).await;
        assert_eq!(stats.lines, 10_000);
        assert!(tail.len() <= STDERR_KEEP);
        assert!(tail.starts_with("line ") && tail.ends_with("line 9999\n"));
    }
}
