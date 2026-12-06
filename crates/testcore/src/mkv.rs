//! A Matroska reader, so tests can check sources and pass output without an
//! outside tool: track headers, and every block's frames with the
//! timestamps and key flags ffmpeg's Matroska demuxer gives them.
//!
//! What the demuxer does, and this reader repeats: a lace after the first
//! gets a timestamp only when the block's duration is known (a
//! `BlockDuration`, or the track's `DefaultDuration` times the lace count),
//! and only the first lace can be a key packet. Every timestamp is moved
//! back by the track's `CodecDelay` (rounded to the nearest tick), as the
//! demuxer does. TrueHD goes through ffmpeg's
//! MLP parser, which marks key packets by major sync, not by the block flag;
//! a decoder resumes only there.

use std::path::Path;

use anyhow::{Context, anyhow, bail};

use crate::facts::Packet;

/// Matroska track types.
pub const VIDEO: u64 = 1;
pub const AUDIO: u64 = 2;
pub const SUBTITLE: u64 = 17;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Track {
    pub number: u64,
    /// [`VIDEO`], [`AUDIO`], [`SUBTITLE`] or another Matroska track type.
    pub kind: u64,
    pub codec_id: String,
    pub sample_rate: Option<f64>,
    pub channels: Option<u64>,
    pub bit_depth: Option<u64>,
    pub codec_delay_ns: u64,
    pub default_duration_ns: Option<u64>,
    /// Stored picture size.
    pub width: Option<u64>,
    pub height: Option<u64>,
    /// `ProjectionPoseYaw` and `ProjectionPoseRoll`, degrees: ffmpeg writes
    /// a display matrix's rotation and flip here.
    pub pose_yaw: Option<f64>,
    pub pose_roll: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub track: u64,
    /// Cluster timestamp plus the block's offset, in timestamp-scale ticks.
    pub ts: i64,
    /// `BlockDuration`, in ticks.
    pub duration: Option<u64>,
    /// The block's own key flag (`SimpleBlock` flag, or a `BlockGroup`
    /// without a `ReferenceBlock`).
    pub key: bool,
    pub frames: Vec<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Mkv {
    /// Nanoseconds per timestamp tick.
    pub timescale_ns: u64,
    /// In file order: ffmpeg's stream index is the position here.
    pub tracks: Vec<Track>,
    /// In file order.
    pub blocks: Vec<Block>,
}

fn vint(b: &[u8], strip: bool) -> Option<(u64, usize)> {
    let first = *b.first()?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || b.len() < len {
        return None;
    }
    let mut v = if strip { (first as u64) & (0xFF >> len) } else { first as u64 };
    for x in &b[1..len] {
        v = (v << 8) | *x as u64;
    }
    Some((v, len))
}

fn uint(b: &[u8]) -> u64 {
    b.iter().fold(0, |a, x| (a << 8) | *x as u64)
}

fn float(b: &[u8]) -> Option<f64> {
    match b.len() {
        4 => Some(f32::from_be_bytes(b.try_into().ok()?) as f64),
        8 => Some(f64::from_be_bytes(b.try_into().ok()?)),
        _ => None,
    }
}

/// The children of an element: (id, data).
fn children(b: &[u8]) -> Vec<(u64, &[u8])> {
    let mut out = vec![];
    let mut i = 0;
    while i < b.len() {
        let Some((id, il)) = vint(&b[i..], false) else { break };
        let Some((size, sl)) = vint(&b[i + il..], true) else { break };
        let start = i + il + sl;
        // An unknown size (all ones) runs to the end of the parent.
        let end = if size == (1u64 << (7 * sl)) - 1 { b.len() } else { (start.saturating_add(size as usize)).min(b.len()) };
        out.push((id, &b[start..end]));
        i = end;
    }
    out
}

fn track(entry: &[u8]) -> Track {
    let mut t = Track::default();
    for (id, d) in children(entry) {
        match id {
            0xD7 => t.number = uint(d),
            0x83 => t.kind = uint(d),
            0x86 => t.codec_id = String::from_utf8_lossy(d).into_owned(),
            0x56AA => t.codec_delay_ns = uint(d),
            0x23E383 => t.default_duration_ns = Some(uint(d)),
            0xE0 => {
                for (id, d) in children(d) {
                    match id {
                        0xB0 => t.width = Some(uint(d)),
                        0xBA => t.height = Some(uint(d)),
                        0x7670 => {
                            for (id, d) in children(d) {
                                match id {
                                    0x7673 => t.pose_yaw = float(d),
                                    0x7675 => t.pose_roll = float(d),
                                    _ => {}
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            0xE1 => {
                for (id, d) in children(d) {
                    match id {
                        0xB5 => t.sample_rate = float(d),
                        0x9F => t.channels = Some(uint(d)),
                        0x6264 => t.bit_depth = Some(uint(d)),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    t
}

/// One `SimpleBlock` or `Block` body: track, offset, flags, laces.
fn block(data: &[u8], cluster_ts: i64, key: Option<bool>, duration: Option<u64>) -> anyhow::Result<Block> {
    let (track, tl) = vint(data, true).ok_or_else(|| anyhow!("block track"))?;
    let head = data.get(tl..tl + 3).ok_or_else(|| anyhow!("short block"))?;
    let rel = i16::from_be_bytes([head[0], head[1]]) as i64;
    let flags = head[2];
    let mut p = tl + 3;
    let body = |p: usize| data.get(p..).ok_or_else(|| anyhow!("short block"));
    let lacing = (flags >> 1) & 3;
    let frames = if lacing == 0 {
        vec![body(p)?.to_vec()]
    } else {
        let count = *data.get(p).ok_or_else(|| anyhow!("lace count"))? as usize + 1;
        p += 1;
        let mut sizes: Vec<usize> = vec![];
        match lacing {
            // Xiph: each size but the last as a run of 255s plus the rest.
            1 => {
                for _ in 0..count - 1 {
                    let mut n = 0;
                    loop {
                        let x = *data.get(p).ok_or_else(|| anyhow!("xiph lace"))?;
                        p += 1;
                        n += x as usize;
                        if x != 255 {
                            break;
                        }
                    }
                    sizes.push(n);
                }
            }
            // EBML: the first size, then signed differences.
            3 => {
                let (first, l) = vint(body(p)?, true).ok_or_else(|| anyhow!("ebml lace"))?;
                p += l;
                sizes.push(first as usize);
                for _ in 1..count - 1 {
                    let (raw, l) = vint(body(p)?, true).ok_or_else(|| anyhow!("ebml lace"))?;
                    p += l;
                    let bias = (1i64 << (7 * l - 1)) - 1;
                    let n = *sizes.last().unwrap() as i64 + raw as i64 - bias;
                    sizes.push(usize::try_from(n).context("ebml lace size")?);
                }
            }
            // Fixed: equal sizes.
            _ => {
                let rest = body(p)?.len();
                if rest % count != 0 {
                    bail!("fixed lacing of {rest} bytes in {count} frames");
                }
                sizes = vec![rest / count; count - 1];
            }
        }
        let mut frames = vec![];
        for n in sizes {
            frames.push(data.get(p..p + n).ok_or_else(|| anyhow!("lace past the block"))?.to_vec());
            p += n;
        }
        frames.push(body(p)?.to_vec());
        frames
    };
    Ok(Block { track, ts: cluster_ts + rel, duration, key: key.unwrap_or(flags & 0x80 != 0), frames })
}

fn walk(b: &[u8], m: &mut Mkv, cluster_ts: &mut i64) -> anyhow::Result<()> {
    for (id, d) in children(b) {
        match id {
            // Segment, Tracks, Info, Cluster: containers.
            0x18538067 | 0x1654AE6B | 0x1549A966 | 0x1F43B675 => walk(d, m, cluster_ts)?,
            0x2AD7B1 => m.timescale_ns = uint(d),
            0xAE => m.tracks.push(track(d)),
            0xE7 => *cluster_ts = uint(d) as i64,
            0xA3 => m.blocks.push(block(d, *cluster_ts, None, None)?),
            0xA0 => {
                let kids = children(d);
                let referenced = kids.iter().any(|(id, _)| *id == 0xFB);
                let duration = kids.iter().find(|(id, _)| *id == 0x9B).map(|(_, d)| uint(d));
                if let Some((_, body)) = kids.iter().find(|(id, _)| *id == 0xA1) {
                    m.blocks.push(block(body, *cluster_ts, Some(!referenced), duration)?);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// TrueHD access unit with a major sync: bytes 4..8 are `F8 72 6F BA`.
fn truehd_major_sync(unit: &[u8]) -> bool {
    unit.get(4..8) == Some(&[0xF8, 0x72, 0x6F, 0xBA][..])
}

impl Mkv {
    pub fn read(path: &Path) -> anyhow::Result<Mkv> {
        let b = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
        Mkv::parse(&b)
    }

    pub fn parse(b: &[u8]) -> anyhow::Result<Mkv> {
        let mut m = Mkv { timescale_ns: 1_000_000, tracks: vec![], blocks: vec![] };
        let top = children(b);
        if top.first().map(|e| e.0) != Some(0x1A45DFA3) {
            bail!("not an EBML file");
        }
        walk(b, &mut m, &mut 0)?;
        if m.timescale_ns == 0 {
            bail!("zero timestamp scale");
        }
        Ok(m)
    }

    /// The track at ffmpeg stream index `index`.
    pub fn track_at(&self, index: usize) -> anyhow::Result<&Track> {
        self.tracks.get(index).ok_or_else(|| anyhow!("no track at index {index}"))
    }

    /// The time base ffmpeg gives every Matroska stream: the timestamp
    /// scale over a second, reduced.
    pub fn time_base(&self) -> (i64, i64) {
        let (n, d) = (self.timescale_ns as i64, 1_000_000_000i64);
        let g = gcd(n, d);
        (n / g, d / g)
    }

    /// The packets of track `number`, one per frame, as ffmpeg demuxes them.
    pub fn packets(&self, number: u64) -> Vec<Packet> {
        let Some(t) = self.tracks.iter().find(|t| t.number == number) else { return vec![] };
        let truehd = t.codec_id == "A_TRUEHD";
        let delay = ((t.codec_delay_ns + self.timescale_ns / 2) / self.timescale_ns) as i64;
        let mut out = vec![];
        for b in self.blocks.iter().filter(|b| b.track == number) {
            let laces = b.frames.len() as u64;
            let duration = b.duration.or_else(|| t.default_duration_ns.map(|d| d * laces / self.timescale_ns));
            let lace = duration.map(|d| d / laces).filter(|d| *d > 0);
            for (n, f) in b.frames.iter().enumerate() {
                let pts = if n == 0 { Some(b.ts) } else { lace.map(|l| b.ts + (l * n as u64) as i64) }.map(|p| p - delay);
                let key = if truehd { truehd_major_sync(f) } else { n == 0 && b.key };
                out.push(Packet { pts, key, discard: false });
            }
        }
        out
    }
}

fn gcd(a: i64, b: i64) -> i64 {
    if b == 0 { a.abs() } else { gcd(b, a % b) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A laced file as the fixture writer makes it: eight frames a block,
    /// no durations, so laces after the first have no timestamp.
    #[test]
    fn laces_without_a_duration_have_no_timestamp() {
        let dir = crate::fixture::temp("mkv");
        let p = dir.join("l.mkv");
        let mut frames = vec![];
        for i in 0..20u8 {
            // A TrueHD-shaped unit with a major sync on every fourth.
            let mut f = vec![0, 0, 0, 0, 0, 0, 0, 0, i];
            if i.is_multiple_of(4) {
                f[4..8].copy_from_slice(&[0xF8, 0x72, 0x6F, 0xBA]);
            }
            frames.push(f);
        }
        crate::fixture::laced_mkv(&p, "A_TRUEHD", 48000.0, 2, &frames, 40, 8);
        let m = Mkv::read(&p).unwrap();
        assert_eq!((m.tracks.len(), m.time_base()), (1, (1, 1000)));
        assert_eq!(m.blocks.iter().map(|b| b.frames.len()).collect::<Vec<_>>(), [8, 8, 4]);
        let pk = m.packets(1);
        assert_eq!(pk.len(), 20);
        assert_eq!(pk.iter().filter(|p| p.pts.is_some()).count(), 3);
        assert_eq!(pk.iter().map(|p| p.key).collect::<Vec<_>>(), (0..20).map(|i| i % 4 == 0).collect::<Vec<_>>());
        assert_eq!(m.blocks[2].frames[3], frames[19]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ebml_and_xiph_lace_sizes_are_read() {
        // Track 1, offset 0, key, EBML lacing, three frames of 3, 5 and 2 bytes.
        let mut b = vec![0x81, 0, 0, 0x80 | 0x06, 2, 0x83];
        // +2 as a one-byte signed difference: 2 + 63.
        b.push(0x80 | (2 + 63));
        b.extend([1, 1, 1, 2, 2, 2, 2, 2, 3, 3]);
        let blk = block(&b, 100, None, None).unwrap();
        assert_eq!(blk.frames, vec![vec![1; 3], vec![2; 5], vec![3; 2]]);
        assert!(blk.key && blk.ts == 100);
        // Xiph: sizes 256 and 1, then the rest.
        let mut x = vec![0x81, 0, 1, 0x02, 2, 255, 1, 1];
        x.extend(vec![7; 256]);
        x.extend([8, 9, 9]);
        let blk = block(&x, 0, None, None).unwrap();
        assert_eq!(blk.frames.iter().map(Vec::len).collect::<Vec<_>>(), [256, 1, 2]);
        assert!(!blk.key && blk.ts == 1);
    }
}
