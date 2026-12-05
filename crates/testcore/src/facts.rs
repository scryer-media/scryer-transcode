//! Source facts a pass is composed from. Scryer gets the same facts from its
//! own media analysis; the shapes here are what the composer needs from it.
//!
//! The test core reads them with `mediaprobe` (container and streams) and
//! its own Matroska reader ([`crate::mkv`]: time bases and packets).
//! `mediaprobe` 0.1.0 reads no packets, so packet facts of any other
//! container are not available here: [`SourceFacts::read`] refuses such a
//! source with [`PACKETS_BLOCKED`].

use std::path::Path;

use anyhow::{Context, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::mkv::{self, Mkv};

/// Why packet facts of a source other than Matroska cannot be read.
pub const PACKETS_BLOCKED: &str = "blocked: needs a per-stream packet index (pts, dts, duration, key, discard), time base and start time for MP4/MOV, which mediaprobe 0.1.0 does not give; the test core reads packets of Matroska only";

/// One demuxed packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Packet {
    /// In stream ticks; `None` when the demuxer gives none (a Matroska lace
    /// after the first, without a known duration).
    pub pts: Option<i64>,
    pub key: bool,
    /// A packet decoded for reference but never output (frames an MP4
    /// edit list cuts).
    pub discard: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Video,
    Audio,
    Subtitle,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamFacts {
    /// ffmpeg's stream index.
    pub index: usize,
    pub kind: Kind,
    /// Cover art and the like, not a moving picture.
    pub attached_picture: bool,
    /// ffmpeg's codec name, such as `h264` or `ac3`.
    pub codec: String,
    pub tb_num: i64,
    pub tb_den: i64,
    pub sample_rate: Option<i64>,
    /// Samples the decoder drops at the start (Matroska `CodecDelay`).
    pub initial_padding: i64,
    /// The earliest timestamp, in seconds.
    pub start_s: Option<f64>,
    /// In file order.
    pub packets: Vec<Packet>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceFacts {
    /// The demuxer a pass pins its input to: ffmpeg's name, such as
    /// `matroska` or `mov`.
    pub format: String,
    /// The earliest start of any stream, in seconds: what `-ss` counts from.
    pub start_s: f64,
    pub streams: Vec<StreamFacts>,
}

/// ffmpeg's demuxer name for a `mediaprobe` container name.
pub fn demuxer(container: &str) -> &str {
    match container {
        "matroska" | "webm" | "mkv" => "matroska",
        "mp4" | "mov" | "m4a" | "3gp" => "mov",
        other => other,
    }
}

impl SourceFacts {
    pub fn read(path: &Path) -> anyhow::Result<Self> {
        let d = mediaprobe::probe(path).map_err(|e| anyhow!("mediaprobe {}: {e}", path.display()))?;
        let format = demuxer(d.container_format.as_deref().unwrap_or("")).to_string();
        if format != "matroska" {
            bail!("{} is {format}: {PACKETS_BLOCKED}", path.display());
        }
        let m = Mkv::read(path)?;
        let (tb_num, tb_den) = m.time_base();
        let mut streams = vec![];
        for (index, s) in d.streams.iter().enumerate() {
            let t = m.track_at(index)?;
            let kind = match s.kind {
                mediaprobe::StreamKind::Video => Kind::Video,
                mediaprobe::StreamKind::Audio => Kind::Audio,
                mediaprobe::StreamKind::Subtitle => Kind::Subtitle,
            };
            let expect = match kind {
                Kind::Video => mkv::VIDEO,
                Kind::Audio => mkv::AUDIO,
                Kind::Subtitle => mkv::SUBTITLE,
            };
            if t.kind != expect {
                bail!("stream {index}: mediaprobe reads {kind:?}, the track header type {}", t.kind);
            }
            let sample_rate = s.metadata.sample_rate.map(i64::from).or(t.sample_rate.map(|r| r.round() as i64));
            let initial_padding = match (kind, sample_rate) {
                (Kind::Audio, Some(sr)) => ((t.codec_delay_ns as i128 * sr as i128 + 500_000_000) / 1_000_000_000) as i64,
                _ => 0,
            };
            let packets = m.packets(t.number);
            let start_s = packets.iter().filter_map(|p| p.pts).min().map(|p| p as f64 * tb_num as f64 / tb_den as f64);
            streams.push(StreamFacts {
                index,
                kind,
                attached_picture: s.metadata.disposition.attached_picture == Some(true),
                codec: s.codec.as_ref().map(|c| c.as_str().to_string()).unwrap_or_default(),
                tb_num,
                tb_den,
                sample_rate,
                initial_padding,
                start_s,
                packets,
            });
        }
        let start_s = streams.iter().filter_map(|s| s.start_s).reduce(f64::min).unwrap_or(0.0);
        Ok(SourceFacts { format, start_s, streams })
    }

    /// The first video stream that is not an attached picture.
    pub fn video(&self) -> Option<&StreamFacts> {
        self.streams.iter().find(|s| s.kind == Kind::Video && !s.attached_picture)
    }

    pub fn stream(&self, index: usize) -> Option<&StreamFacts> {
        self.streams.iter().find(|s| s.index == index)
    }

    /// The frame list of the first video stream.
    pub fn frames(&self) -> anyhow::Result<FrameList> {
        let v = self.video().context("no video stream")?;
        Ok(FrameList::new(v, self.start_s, false))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrameList {
    pub codec: String,
    pub tb_num: i64,
    pub tb_den: i64,
    /// The source's start in seconds: what `-ss` counts from.
    pub format_start_s: f64,
    /// Presentation timestamps of the frames the decoder puts out, in stream
    /// ticks, sorted. Discarded packets are left out: they are decoded for
    /// reference but never output, so no segment starts with one.
    pub pts: Vec<i64>,
    /// Key packets' timestamps in ticks, sorted (discarded ones included: a
    /// seek can land on them).
    pub key_pts: Vec<i64>,
}

impl FrameList {
    /// From one stream's packets; `with_discarded` keeps discarded packets
    /// among the output frames.
    pub fn new(s: &StreamFacts, format_start_s: f64, with_discarded: bool) -> Self {
        let mut pts: Vec<i64> = s.packets.iter().filter(|p| with_discarded || !p.discard).filter_map(|p| p.pts).collect();
        pts.sort_unstable();
        let mut key_pts: Vec<i64> = s.packets.iter().filter(|p| p.key).filter_map(|p| p.pts).collect();
        key_pts.sort_unstable();
        Self { codec: s.codec.clone(), tb_num: s.tb_num, tb_den: s.tb_den, format_start_s, pts, key_pts }
    }

    pub fn seconds(&self, ticks: i64) -> f64 {
        ticks as f64 * self.tb_num as f64 / self.tb_den as f64
    }

    /// Key frames in source seconds.
    pub fn key_seconds(&self) -> Vec<f64> {
        self.key_pts.iter().map(|p| self.seconds(*p)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discarded_frames_are_not_output_frames() {
        let p = |pts, key, discard| Packet { pts: Some(pts), key, discard };
        let s = StreamFacts {
            index: 0,
            kind: Kind::Video,
            attached_picture: false,
            codec: "h264".into(),
            tb_num: 1,
            tb_den: 12800,
            sample_rate: None,
            initial_padding: 0,
            start_s: Some(-1.52),
            packets: vec![p(-19456, true, true), p(-18944, false, true), p(0, false, false), p(512, true, false)],
        };
        let f = FrameList::new(&s, -1.52, false);
        assert_eq!(f.pts, vec![0, 512]);
        assert_eq!(f.key_pts, vec![-19456, 512]);
        assert_eq!(FrameList::new(&s, -1.52, true).pts, vec![-19456, -18944, 0, 512]);
    }
}
