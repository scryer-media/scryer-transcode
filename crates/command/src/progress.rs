//! ffmpeg's `-progress` report, read from its standard error.
//!
//! Every pass command carries `-progress pipe:2` ([`PROGRESS_ARGS`]):
//! ffmpeg then writes, every half second and once at the end, a block of
//! `key=value` lines ending in `progress=continue` or `progress=end`
//! (`print_report` in `fftools/ffmpeg.c`). Its log lines all start with a
//! `[level]` or `[context @ address]` tag (`-loglevel level+info`), and the
//! further lines of a message start with spaces, so a line is a report line
//! only when its key is one `print_report` writes; [`ProgressReader`] tells
//! them apart and gathers each block into a [`Progress`].

/// The options that ask for the report on standard error.
pub const PROGRESS_ARGS: [&str; 2] = ["-progress", "pipe:2"];

/// One report block. A value ffmpeg writes as `N/A`, or a key the block
/// did not carry (`frame` and `fps` come only with a video output), is
/// None.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Progress {
    /// Packets written for the first video output.
    pub frame: Option<u64>,
    pub fps: Option<f32>,
    /// Bytes written to all outputs.
    pub total_size: Option<u64>,
    /// The latest output time, µs. With `-copyts`, counted from the first
    /// timestamp past 1 µs.
    pub out_time_us: Option<i64>,
    pub dup_frames: Option<u64>,
    pub drop_frames: Option<u64>,
    /// Media time over wall time.
    pub speed: Option<f32>,
    /// The last block: ffmpeg finished.
    pub end: bool,
}

impl Progress {
    /// Whether this block shows work done past `before`: more frames, more
    /// bytes or a later output time. A block that only repeats or goes
    /// back is not progress.
    pub fn advanced_from(&self, before: &Progress) -> bool {
        fn up<T: PartialOrd>(now: Option<T>, then: Option<T>) -> bool {
            match (now, then) {
                (Some(n), Some(t)) => n > t,
                (Some(_), None) => true,
                _ => false,
            }
        }
        up(self.frame, before.frame) || up(self.total_size, before.total_size) || up(self.out_time_us, before.out_time_us)
    }
}

/// What one line of standard error was.
#[derive(Debug, Clone, PartialEq)]
pub enum Line {
    /// A log line, or anything else that is not part of the report.
    Log,
    /// A report line inside a block.
    Field,
    /// The line that closes a block, with the block.
    Block(Progress),
}

/// The keys `print_report` writes, besides `stream_<file>_<stream>_q`.
const KEYS: &[&str] = &["frame", "fps", "bitrate", "total_size", "out_time_us", "out_time_ms", "out_time", "dup_frames", "drop_frames", "speed", "progress"];

fn is_key(k: &str) -> bool {
    if KEYS.contains(&k) {
        return true;
    }
    // stream_0_0_q
    let Some(mid) = k.strip_prefix("stream_").and_then(|r| r.strip_suffix("_q")) else { return false };
    let mut parts = mid.split('_');
    let num = |p: Option<&str>| p.is_some_and(|p| !p.is_empty() && p.len() <= 10 && p.bytes().all(|b| b.is_ascii_digit()));
    num(parts.next()) && num(parts.next()) && parts.next().is_none()
}

/// Gathers report lines into blocks.
#[derive(Debug, Default)]
pub struct ProgressReader {
    cur: Progress,
}

impl ProgressReader {
    /// Reads one line (without its line break).
    pub fn line(&mut self, l: &str) -> Line {
        let Some((k, v)) = l.split_once('=') else { return Line::Log };
        if !is_key(k) {
            return Line::Log;
        }
        let v = v.trim();
        let na = v == "N/A";
        match k {
            "frame" => self.cur.frame = v.parse().ok(),
            "fps" => self.cur.fps = v.parse().ok(),
            "total_size" => self.cur.total_size = v.parse().ok(),
            "out_time_us" => self.cur.out_time_us = v.parse().ok(),
            "dup_frames" => self.cur.dup_frames = v.parse().ok(),
            "drop_frames" => self.cur.drop_frames = v.parse().ok(),
            "speed" => self.cur.speed = if na { None } else { v.strip_suffix('x').and_then(|s| s.trim().parse().ok()) },
            "progress" => {
                let mut p = std::mem::take(&mut self.cur);
                p.end = v == "end";
                return Line::Block(p);
            }
            _ => {}
        }
        Line::Field
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A block as ffmpeg 9.1 writes it, with the padded values it prints.
    const BLOCK: &str = "frame=48\nfps=23.97\nstream_0_0_q=28.0\nbitrate=  12.3kbits/s\ntotal_size=4096\nout_time_us=2002000\nout_time_ms=2002000\nout_time=00:00:02.002000\ndup_frames=0\ndrop_frames=0\nspeed=1.02x\nprogress=continue";

    #[test]
    fn a_block_is_read_and_log_lines_are_not() {
        let mut r = ProgressReader::default();
        assert_eq!(r.line("[info] Stream mapping:"), Line::Log);
        assert_eq!(r.line("  Stream #0:0 -> #0:0 (hevc (native) -> av1 (libsvtav1))"), Line::Log);
        assert_eq!(r.line("[libsvtav1 @ 0x1] [warning] frame=3 dropped"), Line::Log);
        assert_eq!(r.line("stream_0_x_q=1"), Line::Log);
        let mut got = None;
        for l in BLOCK.lines() {
            match r.line(l) {
                Line::Block(p) => got = Some(p),
                x => assert_eq!(x, Line::Field, "{l}"),
            }
        }
        let p = got.unwrap();
        assert_eq!((p.frame, p.total_size, p.out_time_us, p.end), (Some(48), Some(4096), Some(2_002_000), false));
        assert_eq!(p.speed, Some(1.02));
        assert_eq!(r.line("out_time_us=N/A"), Line::Field);
        assert_eq!(r.line("speed=N/A"), Line::Field);
        let Line::Block(last) = r.line("progress=end") else { panic!() };
        assert!(last.end && last.out_time_us.is_none() && last.speed.is_none() && last.frame.is_none());
    }

    #[test]
    fn only_more_work_is_progress() {
        let a = Progress { frame: Some(10), total_size: Some(100), out_time_us: Some(5), ..Default::default() };
        assert!(!a.advanced_from(&a));
        assert!(!Progress { frame: Some(9), ..a.clone() }.advanced_from(&a));
        assert!(Progress { out_time_us: Some(6), ..a.clone() }.advanced_from(&a));
        assert!(Progress { total_size: Some(101), ..a.clone() }.advanced_from(&a));
        assert!(!Progress::default().advanced_from(&a));
    }
}
