//! The reference composer for a worker pass: one ffmpeg reads the source
//! once, front to back. The video is encoded into Matroska segments that
//! keep the source's timestamps (`-copyts`); every other kept stream goes,
//! copied or encoded, into one Matroska side stream on standard output. A
//! restart resumes from what the core already holds: closed segments are
//! never encoded again, copied streams resume at a timestamp, Opus at a
//! packet count.
//!
//! Everything here is pure. Scryer composes the same [`PassSpec`]; the
//! worker vets it and writes the command line.

use scryer_transcode_command::{Decode, PassSpec, RateControl, ResumeGrid, Source, SourceFormat, VideoEncode, VideoEncoder};
pub use scryer_transcode_command::{SEGMENT_LIST, SEGMENT_PATTERN};
use serde::{Deserialize, Serialize};

use crate::facts::{FrameList, Kind, Packet, SourceFacts, StreamFacts};

pub mod codes {
    /// The source has no stream the preset needs (no video, or no audio for Opus).
    pub const PASS_SOURCE_STREAMS: &str = "TRANSCODE_PASS_SOURCE_STREAMS";
    /// The Opus resume grid could not be checked against the audio facts.
    pub const PASS_OPUS_GRID: &str = "TRANSCODE_PASS_OPUS_GRID";
    /// The source's container is not one a pass pins its input to.
    pub const PASS_SOURCE_FORMAT: &str = "TRANSCODE_PASS_SOURCE_FORMAT";
    pub const ALL: &[&str] = &[PASS_SOURCE_STREAMS, PASS_OPUS_GRID, PASS_SOURCE_FORMAT];
}

/// Opus packets dropped after a restart (encoder warm-up) before the
/// spliced packets start.
pub const OPUS_PREROLL: u64 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioMode {
    /// Every audio stream copied as is.
    Copy,
    /// The first audio stream re-encoded to stereo Opus; other audio dropped.
    Opus,
    /// Every audio stream copied, plus a stereo Opus track made from the first.
    CopyAndOpus,
}

/// The video encoder's speed and rate settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Quality {
    pub preset: Option<scryer_transcode_command::Preset>,
    pub rate: Option<RateControl>,
}

/// What a pass is asked to make.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preset {
    /// The video encoder, as the core picked it from the worker's check-in.
    pub encoder: VideoEncoder,
    /// Hardware decode on the encoder's device, by proven device id.
    pub decode: Decode,
    pub quality: Quality,
    pub audio: AudioMode,
    /// Copy the video into the side stream instead of encoding it.
    pub video_copy: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SideKind {
    Copy,
    Opus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideTrack {
    pub kind: SideKind,
    pub source_index: usize,
    pub tb_num: i64,
    pub tb_den: i64,
}

/// What the pass produces: encoded video segments (unless the video is
/// copied, as the first side track) and the side tracks, in output order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shape {
    pub video_copy: bool,
    pub side: Vec<SideTrack>,
    /// The demuxer the pass pins its input to, from the probe.
    pub input_format: SourceFormat,
}

impl Shape {
    pub fn from_facts(facts: &SourceFacts, preset: &Preset) -> Result<Shape, (&'static str, String)> {
        let format = facts.format.as_str();
        let Some(input_format) = SourceFormat::from_demuxer(format) else {
            return Err((codes::PASS_SOURCE_FORMAT, format!("source container {format:?} is not one a pass reads")));
        };
        let track = |kind, s: &StreamFacts| SideTrack { kind, source_index: s.index, tb_num: s.tb_num, tb_den: s.tb_den };
        let of = |k: Kind| facts.streams.iter().filter(move |s| s.kind == k);
        let video = facts.video().ok_or((codes::PASS_SOURCE_STREAMS, "no video stream".to_string()))?;
        let mut side = vec![];
        if preset.video_copy {
            side.push(track(SideKind::Copy, video));
        }
        match preset.audio {
            AudioMode::Copy => side.extend(of(Kind::Audio).map(|s| track(SideKind::Copy, s))),
            AudioMode::Opus | AudioMode::CopyAndOpus => {
                let a = of(Kind::Audio).next().ok_or((codes::PASS_SOURCE_STREAMS, "Opus wanted but the source has no audio".to_string()))?;
                if preset.audio == AudioMode::CopyAndOpus {
                    side.extend(of(Kind::Audio).map(|s| track(SideKind::Copy, s)));
                }
                side.push(track(SideKind::Opus, a));
            }
        }
        side.extend(of(Kind::Subtitle).map(|s| track(SideKind::Copy, s)));
        Ok(Shape { video_copy: preset.video_copy, side, input_format })
    }

    pub fn copied(&self) -> Vec<bool> {
        self.side.iter().map(|t| t.kind == SideKind::Copy).collect()
    }

    fn opus(&self) -> Option<usize> {
        self.side.iter().position(|t| t.kind == SideKind::Opus)
    }
}

/// What the Opus resume needs to know about the audio stream it encodes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpusFacts {
    pub sample_rate: i64,
    /// Source samples per Opus packet (20 ms).
    pub per_packet: i64,
    /// Where a decoder can resume after a seek; with it the first decoded
    /// frame of every run is placed at its true sample. None: each run
    /// keeps the decoder's timestamps (only for a stream with no
    /// measurable grid).
    pub grid: Option<ResumeGrid>,
    /// The first sample the first run puts out, on the source's timeline:
    /// sample 0 of the Opus track.
    pub first_sample: i64,
}

impl OpusFacts {
    /// From the audio stream's facts and packets.
    pub fn new(facts: &SourceFacts, source_index: usize) -> Result<OpusFacts, (&'static str, String)> {
        let bad = |m: String| (codes::PASS_OPUS_GRID, m);
        let s = facts.stream(source_index).ok_or_else(|| bad("no such stream".into()))?;
        let sr = s.sample_rate.ok_or_else(|| bad("no sample rate".into()))?;
        if sr <= 0 || sr % 50 != 0 {
            return Err(bad(format!("sample rate {sr} is not a whole number of samples per 20 ms")));
        }
        if s.tb_num <= 0 || s.tb_den <= 0 {
            return Err(bad("time base".into()));
        }
        let start = s.start_s.map(|t| (t * sr as f64).round() as i64);
        let (g, first_sample) = grid(&s.packets, sr, s.tb_num, s.tb_den, s.initial_padding, start).map_err(bad)?;
        Ok(OpusFacts { sample_rate: sr, per_packet: sr / 50, grid: Some(g), first_sample })
    }
}

/// The resume grid of an audio stream: every place a decoder can start
/// after a seek, as `g*k + o` samples; and `P0`.
///
/// Measured from the packet list, never from a table of codecs:
///
/// - `f`: samples per packet, from the span of the timestamped packets; every
///   timestamped packet must sit within one tick of `O + i*f` (packets
///   without a timestamp, such as Matroska laces, still count in `i`).
/// - `O`: where packet 0 starts: `-initial_padding` when the stream has one
///   (exact), else packet 0's own timestamp.
/// - `G`: the spacing of key packets (`f` times the gcd of their index
///   gaps): a decoder resumes only at one. With TrueHD that is the major
///   sync spacing, not the 40-sample unit, which is finer than a
///   millisecond timestamp can place.
/// - `P0`: the first sample the first run put out, which is sample 0 of the
///   Opus track: past the initial padding, and not before the stream's
///   start time (an MP4 edit list's discarded priming).
///
/// After a seek the first decoded frame may be shorter than `f` (the AC-3
/// decoder drops its 256-sample delay again), so its end, not its start,
/// lies on the packet grid: the translator's snap places the frame at
/// `entry + f - S`, where `entry` is the key packet the decoder started at,
/// found from the frame's own (rounded) timestamp.
fn grid(pk: &[Packet], sr: i64, num: i64, den: i64, pad: i64, start: Option<i64>) -> Result<(ResumeGrid, i64), String> {
    // ticks -> samples, rounded half up (as the decoder's pts)
    let to_s = |t: i64| (2 * t * num * sr + den).div_euclid(2 * den);
    let timed: Vec<(i64, i64)> = pk.iter().enumerate().filter_map(|(i, p)| Some((i as i64, to_s(p.pts?)))).collect();
    let (Some(&(i0, s0)), Some(&(i1, s1))) = (timed.first(), timed.last()) else { return Err("no timestamped packets".into()) };
    if i1 <= i0 {
        return Err("too few timestamped packets".into());
    }
    let f = ((s1 - s0) as f64 / (i1 - i0) as f64).round() as i64;
    let o = if pad > 0 { -pad } else { s0 - i0 * f };
    // One whole tick, in samples, plus one for the conversion: some muxers
    // round timestamps to the nearest tick, others (measured with a
    // floor-rounding Matroska fixture) down, so a packet can sit up to a
    // tick early.
    let tol = (sr * num + den - 1).div_euclid(den) + 1;
    if f <= 0 || timed.iter().any(|(i, s)| (s - (o + i * f)).abs() > tol) {
        return Err("the packets are not one frame size apart".into());
    }
    let keys: Vec<i64> = pk.iter().enumerate().filter(|(_, p)| p.key).map(|(i, _)| i as i64).collect();
    let Some(&k0) = keys.first() else { return Err("no key packets".into()) };
    let m = keys.iter().fold(0, |g, k| gcd(g, k - k0));
    let m = if m == 0 { pk.len() as i64 } else { m };
    let g = m * f;
    let og = o + k0.rem_euclid(m) * f;
    if 2 * tol >= g {
        return Err(format!("resume points {g} samples apart are finer than the timestamps place them"));
    }
    let p0 = start.map_or(o + pad, |st| (o + pad).max(st));
    Ok((ResumeGrid { spacing: g, frame: f, key_offset: og }, p0))
}

fn gcd(a: i64, b: i64) -> i64 {
    if b == 0 { a.abs() } else { gcd(b, a % b) }
}

/// Segment boundaries (seconds, source timestamps): halfway between frames
/// `k*n - 1` and `k*n`, floored to 10 µs, plus 3 µs. No boundary leaves a
/// last segment under 60 frames.
pub fn boundaries(frames: &FrameList, per_segment: usize) -> Vec<f64> {
    let t: Vec<f64> = frames.pts.iter().map(|p| frames.seconds(*p)).collect();
    let n = per_segment.max(1);
    let mut out = vec![];
    let mut k = n;
    while k + 60 < t.len() {
        let m = (t[k - 1] + t[k]) / 2.0;
        out.push(((m * 1e6) as i64 / 10 * 10 + 3) as f64 / 1e6);
        k += n;
    }
    out
}

/// Frames in segment `j` (between boundaries j-1 and j): first index, count.
pub fn segment_frames(frames: &FrameList, b: &[f64], j: usize) -> (usize, usize) {
    let lo = if j == 0 { f64::MIN } else { b[j - 1] };
    let hi = b.get(j).copied().unwrap_or(f64::MAX);
    let first = frames.pts.iter().position(|p| frames.seconds(*p) >= lo).unwrap_or(frames.pts.len());
    let n = frames.pts[first..].iter().take_while(|p| frames.seconds(**p) < hi).count();
    (first, n)
}

/// Source seconds of the first frame a pass starting at segment `vj` puts
/// out: the segment muxer counts `-segment_times` from the first packet it
/// is given, not from zero. `frames.pts` holds output frames only, so with
/// an MP4 edit list this is the first frame shown, not the earliest
/// (discarded) one.
pub fn segment_origin(frames: &FrameList, b: &[f64], vj: usize) -> f64 {
    let (first, _) = segment_frames(frames, b, vj);
    frames.pts.get(first).or(frames.pts.last()).map_or(0.0, |p| frames.seconds(*p))
}

/// What the restart seek is computed from.
#[derive(Debug, Clone)]
pub struct SeekFacts<'a> {
    /// `format.start_time`: what `-ss` counts from.
    pub start_s: f64,
    /// Source video key frames (seconds); empty when unknown.
    pub keys_s: &'a [f64],
    /// The first frame the run's first segment needs (`segment_origin`).
    pub video_from_s: f64,
    /// The pinned demuxer (`Shape::input_format`).
    pub format: SourceFormat,
}

/// Past a key frame by this much, the input seek lands on it. ffmpeg backs
/// a seek off by 3/23 s for formats without AVFMT_SEEK_TO_PTS. Measured
/// with ffmpeg 8 (key frames at 0/10/20): matroska needs `-ss >= 10.14` to
/// start at 10.0, mov `-ss >= 10.00`. The `-ss` text is floored to 0.01.
const SEEK_PAST_KEY: f64 = 0.145;
/// Demuxers whose landing was measured as above.
const KEY_SEEK_FORMATS: &[SourceFormat] = &[SourceFormat::Matroska, SourceFormat::Mov];

/// What one side track of an earlier run delivered, as the core read it
/// from that run's side stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackLedger {
    pub track: u64,
    pub packets: u64,
    /// Packets the core keeps (a copied track: up to its last key packet).
    pub keep: u64,
    /// Matroska timestamp (ms) a restart resumes this copied track from.
    pub resume_ts: Option<i64>,
}

/// Where a run starts, from everything earlier runs left at the core.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Restart {
    /// Input seek (`-ss`), seconds.
    pub ss: f64,
    /// Segments the core holds (0..vj); the run starts with segment vj.
    pub vj: usize,
    /// Per side track: copied packets with a Matroska timestamp below this
    /// (ms) are already held. None: none held.
    pub copy_from_ms: Vec<Option<i64>>,
    /// Opus packets already held.
    pub opus_kept: u64,
}

impl Restart {
    /// The restart after a run that ended early. `prev` is that run's own
    /// start; `ledger` is what its side stream delivered (None when nothing
    /// usable arrived); `vj` is the number of segments the core now holds.
    pub fn after(prev: &Restart, ledger: Option<&[TrackLedger]>, vj: usize, shape: &Shape, opus: Option<&OpusFacts>, seek: &SeekFacts) -> Restart {
        let n = shape.side.len();
        let mut copy_from_ms = vec![None; n];
        let mut opus_kept = prev.opus_kept;
        for (i, t) in shape.side.iter().enumerate() {
            let l = ledger.and_then(|l| l.get(i));
            match t.kind {
                SideKind::Copy => {
                    copy_from_ms[i] = match l {
                        Some(l) if l.keep > 0 => l.resume_ts,
                        _ => prev.copy_from_ms.get(i).copied().flatten(),
                    }
                }
                SideKind::Opus => opus_kept += l.map(|l| l.keep).unwrap_or(0),
            }
        }
        let mut needs: Vec<f64> = copy_from_ms.iter().flatten().map(|ms| *ms as f64 / 1000.0).collect();
        // Any copied track with nothing held needs the start.
        if shape.side.iter().zip(&copy_from_ms).any(|(t, c)| t.kind == SideKind::Copy && c.is_none()) {
            needs.push(0.0);
        }
        if let (Some(_), Some(o)) = (shape.opus(), opus) {
            let pe = OPUS_PREROLL.min(opus_kept);
            needs.push((o.first_sample + (opus_kept - pe) as i64 * o.per_packet) as f64 / o.sample_rate as f64);
        }
        if !shape.video_copy {
            needs.push(if vj > 0 { seek.video_from_s } else { 0.0 });
        }
        let low = needs.into_iter().fold(f64::INFINITY, f64::min);
        let floor2 = |x: f64| ((x * 100.0).floor() / 100.0).max(0.0);
        let keyed = KEY_SEEK_FORMATS.contains(&seek.format);
        let ss = if !low.is_finite() {
            0.0
        } else if let (true, Some(i)) = (keyed, seek.keys_s.iter().rposition(|k| *k <= low + 1e-6)) {
            // Land on the last key frame at or before the earliest need: the
            // decoder has to start there anyway, and nothing earlier is read.
            let kf = seek.keys_s[i];
            let next = seek.keys_s.get(i + 1).copied().unwrap_or(f64::INFINITY);
            if i == 0 { 0.0 } else { floor2((kf + SEEK_PAST_KEY).min((kf + next) / 2.0) - seek.start_s) }
        } else {
            // Key frames unknown or the demuxer not measured: a second early.
            floor2(low - seek.start_s - 1.0)
        };
        Restart { ss, vj, copy_from_ms, opus_kept }
    }

    pub fn first(shape: &Shape) -> Restart {
        Restart { ss: 0.0, vj: 0, copy_from_ms: vec![None; shape.side.len()], opus_kept: 0 }
    }
}

/// Smallest source tick the Matroska muxer writes as `ms` or later.
pub fn ms_to_ticks(ms: i64, num: i64, den: i64) -> i64 {
    let a = (2 * ms - 1) * den;
    let b = 2000 * num;
    -((-a).div_euclid(b))
}

/// Seconds to whole microseconds, as a pass carries times.
fn micros(s: f64) -> u64 {
    (s * 1e6).round().max(0.0) as u64
}

/// The video of a pass that starts at segment `r.vj`; `None` past the last
/// segment, which starts at the last cut.
fn video_args(preset: &Preset, b: &[f64], origin_s: f64, r: &Restart) -> Option<VideoEncode> {
    let cuts = b.get(r.vj..)?;
    let trim_us = match r.vj.checked_sub(1) {
        Some(cut) => Some(micros(*b.get(cut)?)),
        None => None,
    };
    Some(VideoEncode {
        encoder: preset.encoder,
        stream: None,
        stream_id: None,
        decode: preset.decode.clone(),
        rate: preset.quality.rate,
        cap: None,
        preset: preset.quality.preset,
        tune: None,
        film_grain: None,
        tuning: None,
        key_interval: None,
        colour: None,
        hdr: None,
        bit_depth: scryer_transcode_command::BitDepth::Source,
        trim_us,
        // Key frames are forced at source times; cut times count from the
        // first frame this pass writes (`segment_origin`).
        key_frames_us: b.iter().map(|x| micros(*x)).collect(),
        cuts_us: cuts.iter().map(|x| micros(*x - origin_s)).collect(),
        first_segment: r.vj as u32,
        cut_every_us: None,
        crop_even: false,
        scale: None,
        tonemap: None,
        dolby_vision_dual_layer: false,
        fields: None,
        dolby_vision: false,
        expert: None,
    })
}

/// The pass, as the core sends it to the worker; `None` where the video is
/// encoded and the core holds every segment of it already, of which there is
/// one more than cuts in `b`.
pub fn pass_args(preset: &Preset, shape: &Shape, b: &[f64], origin_s: f64, r: &Restart, opus: Option<&OpusFacts>) -> Option<PassSpec> {
    let video = if shape.video_copy { None } else { Some(video_args(preset, b, origin_s, r)?) };
    let tracks = shape
        .side
        .iter()
        .enumerate()
        .map(|(oi, t)| {
            let stream = t.source_index as u32;
            match t.kind {
                SideKind::Copy => scryer_transcode_command::SideTrack::Copy {
                    stream,
                    stream_id: None,
                    drop_before: r.copy_from_ms.get(oi).copied().flatten().map(|ms| ms_to_ticks(ms, t.tb_num, t.tb_den)),
                    subtitle: None,
                    title: Default::default(),
                    default: Default::default(),
                },
                SideKind::Opus => {
                    let (resume, trim_samples, preroll) = match opus {
                        // The trim is on the source's timeline, counted
                        // from the Opus track's first sample: a whole number
                        // of 20 ms packets, so the resampler restarts in the
                        // phase the first run had there.
                        Some(o) if r.opus_kept > 0 => {
                            let pe = OPUS_PREROLL.min(r.opus_kept);
                            (o.grid, Some(o.first_sample + (r.opus_kept - pe) as i64 * o.per_packet), pe as u32)
                        }
                        Some(o) => (o.grid, None, 0),
                        None => (None, None, 0),
                    };
                    scryer_transcode_command::SideTrack::Opus {
                        stream,
                        channels: 2,
                        bits_per_second: 160_000,
                        resume,
                        trim_samples,
                        preroll_packets: preroll,
                        stream_id: None,
                        title: Default::default(),
                        default: Default::default(),
                    }
                }
            }
        })
        .collect();
    Some(PassSpec {
        threads: None,
        source: Some(Source { format: shape.input_format, seek_cs: (r.ss * 100.0).round() as u32, probe: None, video_codec: None }),
        disc_read: None,
        title_read: None,
        range_read: None,
        stills: None,
        preview_clip: None,
        menu_text: None,
        video,
        tracks,
        attachments: false,
        covers: false,
        kind: Default::default(),
        audio_arguments: Vec::new(),
        length_us: None,
        compare: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packets(list: &[(Option<i64>, bool)]) -> Vec<Packet> {
        list.iter().map(|(pts, key)| Packet { pts: *pts, key: *key, discard: false }).collect()
    }

    /// A restart may start at any segment up to the last, which has no cut
    /// after it; past that no video is left, with cuts and without.
    #[test]
    fn a_restart_past_the_last_segment_has_no_video_left() {
        let preset = Preset { encoder: VideoEncoder::X265, decode: Decode::Software, quality: Quality::default(), audio: AudioMode::Copy, video_copy: false };
        let shape = |video_copy| Shape { video_copy, side: vec![], input_format: SourceFormat::Matroska };
        let pass = |video_copy, b: &[f64], vj| pass_args(&preset, &shape(video_copy), b, 0.0, &Restart { vj, ..Restart::first(&shape(video_copy)) }, None);
        let video = |b: &[f64], vj| pass(false, b, vj).map(|p| p.video.map(|v| (v.first_segment, v.trim_us, v.cuts_us)).unwrap());
        let cuts = [2.0, 4.0];
        assert_eq!(video(&cuts, 0), Some((0, None, vec![2_000_000, 4_000_000])));
        assert_eq!(video(&cuts, 1), Some((1, Some(2_000_000), vec![4_000_000])));
        assert_eq!(video(&cuts, 2), Some((2, Some(4_000_000), vec![])));
        assert_eq!(video(&cuts, 3), None);
        assert_eq!(video(&cuts, 4), None);
        assert_eq!(video(&[], 0), Some((0, None, vec![])));
        assert_eq!(video(&[], 1), None);
        // Copied video has no segments.
        assert_eq!(pass(true, &[], 1).map(|p| p.video.is_none()), Some(true));
    }

    #[test]
    fn the_resume_grid_is_measured_from_the_packets() {
        // Laced 40-sample units in a 1/1000 time base: one timestamp per
        // block of eight, floored to the millisecond, a key every sixteen.
        let laced: Vec<_> = (0..4800i64).map(|i| (if i % 8 == 0 { Some(i * 40 / 48) } else { None }, i % 16 == 0)).collect();
        let g = grid(&packets(&laced), 48000, 1, 1000, 0, Some(0)).unwrap();
        assert_eq!(g, (ResumeGrid { spacing: 640, frame: 40, key_offset: 0 }, 0));
        // A key on every 40-sample unit: finer than a millisecond can place.
        let every: Vec<_> = (0..4800i64).map(|i| (Some(i * 40 / 48), true)).collect();
        assert!(grid(&packets(&every), 48000, 1, 1000, 0, Some(0)).unwrap_err().contains("finer"));
        // Packets of varying size have no grid.
        let ragged: Vec<_> = (0..100i64).map(|i| (Some(i * 32 + (i % 3) * 7), true)).collect();
        assert!(grid(&packets(&ragged), 48000, 1, 1000, 0, Some(0)).is_err());
        assert!(grid(&packets(&[(None, true), (None, false)]), 48000, 1, 1000, 0, None).is_err());
    }
}
