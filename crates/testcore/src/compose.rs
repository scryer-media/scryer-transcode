//! The reference composer for a worker pass: one ffmpeg reads the source
//! once, front to back. The video is encoded into Matroska segments that
//! keep the source's timestamps (`-copyts`); every other kept stream goes,
//! copied or encoded, into one Matroska side stream on standard output. A
//! restart resumes from what the core already holds: closed segments are
//! never encoded again, copied streams resume at a timestamp, Opus at a
//! packet count.
//!
//! Everything here is pure. Scryer composes the same arguments; the worker
//! only vets and runs them.

use scryer_transcode_link::api::SOURCE_FORMATS;
use scryer_transcode_link::messages::{Arg, Filter, HwFamily};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::facts::{FrameList, ratio};

pub mod codes {
    /// The source has no stream the preset needs (no video, or no audio for Opus).
    pub const PASS_SOURCE_STREAMS: &str = "TRANSCODE_PASS_SOURCE_STREAMS";
    /// The Opus resume grid could not be checked against the audio facts.
    pub const PASS_OPUS_GRID: &str = "TRANSCODE_PASS_OPUS_GRID";
    /// The source's container is not one a pass pins its input to.
    pub const PASS_SOURCE_FORMAT: &str = "TRANSCODE_PASS_SOURCE_FORMAT";
    pub const ALL: &[&str] = &[PASS_SOURCE_STREAMS, PASS_OPUS_GRID, PASS_SOURCE_FORMAT];
}

/// Segment list and segment file names in the pass's scratch.
pub const SEGMENT_LIST: &str = "v.csv";
pub const SEGMENT_PATTERN: &str = "v%04d.mkv";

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

/// What a pass is asked to make.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preset {
    /// The video encoder, as the core picked it from the worker's check-in.
    pub encoder: String,
    /// Hardware decode on the encoder's device: family and proven device id.
    pub decode: Option<(HwFamily, Option<String>)>,
    pub quality: Vec<String>,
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
    /// The demuxer the pass pins its input to (`-f`), from the probe.
    pub input_format: String,
}

impl Shape {
    pub fn from_probe(probe_json: &str, preset: &Preset) -> Result<Shape, (&'static str, String)> {
        let v: Value = serde_json::from_str(probe_json).map_err(|e| (codes::PASS_SOURCE_STREAMS, e.to_string()))?;
        let streams = v["streams"].as_array().ok_or((codes::PASS_SOURCE_STREAMS, "no streams".to_string()))?;
        // `format_name` lists the demuxer's names ("matroska,webm"); `-f`
        // takes any one of them.
        let format = v["format"]["format_name"].as_str().and_then(|f| f.split(',').next()).unwrap_or("");
        if !SOURCE_FORMATS.contains(&format) {
            return Err((codes::PASS_SOURCE_FORMAT, format!("source container {format:?} is not one a pass reads")));
        }
        let track = |kind, s: &Value| {
            let (n, d) = s["time_base"].as_str().and_then(|t| ratio(t).ok()).unwrap_or((1, 1000));
            SideTrack { kind, source_index: s["index"].as_u64().unwrap_or(0) as usize, tb_num: n, tb_den: d }
        };
        let of = |t: &'static str| streams.iter().filter(move |s| s["codec_type"] == t);
        let video =
            of("video").find(|s| s["disposition"]["attached_pic"].as_i64() != Some(1)).ok_or((codes::PASS_SOURCE_STREAMS, "no video stream".to_string()))?;
        let mut side = vec![];
        if preset.video_copy {
            side.push(track(SideKind::Copy, video));
        }
        match preset.audio {
            AudioMode::Copy => side.extend(of("audio").map(|s| track(SideKind::Copy, s))),
            AudioMode::Opus | AudioMode::CopyAndOpus => {
                let a = of("audio").next().ok_or((codes::PASS_SOURCE_STREAMS, "Opus wanted but the source has no audio".to_string()))?;
                if preset.audio == AudioMode::CopyAndOpus {
                    side.extend(of("audio").map(|s| track(SideKind::Copy, s)));
                }
                side.push(track(SideKind::Opus, a));
            }
        }
        side.extend(of("subtitle").map(|s| track(SideKind::Copy, s)));
        Ok(Shape { video_copy: preset.video_copy, side, input_format: format.to_string() })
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
    /// `asetpts` expression that maps the first decoded frame after a seek to
    /// its true sample position.
    pub snap: String,
}

impl OpusFacts {
    /// From the probe (stream facts) and the stream's packet list
    /// ([`crate::facts::audio_args`]).
    pub fn new(probe_json: &str, audio_json: &str, source_index: usize) -> Result<OpusFacts, (&'static str, String)> {
        let bad = |m: String| (codes::PASS_OPUS_GRID, m);
        let v: Value = serde_json::from_str(probe_json).map_err(|e| bad(e.to_string()))?;
        let s = v["streams"]
            .as_array()
            .and_then(|a| a.iter().find(|s| s["index"].as_u64() == Some(source_index as u64)))
            .ok_or_else(|| bad("no such stream".into()))?;
        let sr: i64 = s["sample_rate"].as_str().and_then(|x| x.parse().ok()).ok_or_else(|| bad("no sample rate".into()))?;
        if sr <= 0 || sr % 50 != 0 {
            return Err(bad(format!("sample rate {sr} is not a whole number of samples per 20 ms")));
        }
        let pad = s["initial_padding"].as_i64().unwrap_or(0);
        let (num, den) = s["time_base"].as_str().and_then(|t| ratio(t).ok()).ok_or_else(|| bad("time base".into()))?;
        let a: Value = serde_json::from_str(audio_json).map_err(|e| bad(e.to_string()))?;
        let pk = a["packets"].as_array().ok_or_else(|| bad("no packets".into()))?;
        let start = crate::facts::num(&s["start_time"]).map(|t| (t * sr as f64).round() as i64);
        let snap = grid(pk, sr, num, den, pad, start).map_err(bad)?;
        Ok(OpusFacts { sample_rate: sr, per_packet: sr / 50, snap })
    }
}

/// The resume grid of an audio stream: every place a decoder can start
/// after a seek, as `g*k + o` samples. Returns the `asetpts` snap.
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
/// lies on the packet grid: the snap places the frame at
/// `entry + f - S`, where `entry` is the key packet the decoder started at,
/// found from the frame's own (rounded) timestamp. The value is computed
/// once, on the first frame (`N` = 0), and held in expression variable 0.
fn grid(pk: &[Value], sr: i64, num: i64, den: i64, pad: i64, start: Option<i64>) -> Result<String, String> {
    // ticks -> samples, rounded half up (as the decoder's pts)
    let to_s = |t: i64| (2 * t * num * sr + den).div_euclid(2 * den);
    let timed: Vec<(i64, i64)> = pk.iter().enumerate().filter_map(|(i, p)| Some((i as i64, to_s(p["pts"].as_i64()?)))).collect();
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
    let keys: Vec<i64> = pk.iter().enumerate().filter(|(_, p)| p["flags"].as_str().is_some_and(|f| f.starts_with('K'))).map(|(i, _)| i as i64).collect();
    let Some(&k0) = keys.first() else { return Err("no key packets".into()) };
    let m = keys.iter().fold(0, |g, k| gcd(g, k - k0));
    let m = if m == 0 { pk.len() as i64 } else { m };
    let g = m * f;
    let og = o + k0.rem_euclid(m) * f;
    if 2 * tol >= g {
        return Err(format!("resume points {g} samples apart are finer than the timestamps place them"));
    }
    let p0 = start.map_or(o + pad, |st| (o + pad).max(st));
    Ok(format!("st(0,if(eq(N,0),{g}*round((PTS+S-{f}-({og}))/{g})+({og})+{f}-S-({p0}),ld(0)))"))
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
#[derive(Debug, Clone, Default)]
pub struct SeekFacts<'a> {
    /// `format.start_time`: what `-ss` counts from.
    pub start_s: f64,
    /// Source video key frames (seconds); empty when unknown.
    pub keys_s: &'a [f64],
    /// The first frame the run's first segment needs (`segment_origin`).
    pub video_from_s: f64,
    /// The pinned demuxer (`Shape::input_format`).
    pub format: &'a str,
}

/// Past a key frame by this much, the input seek lands on it. ffmpeg backs
/// a seek off by 3/23 s for formats without AVFMT_SEEK_TO_PTS. Measured
/// with ffmpeg 8 (key frames at 0/10/20): matroska needs `-ss >= 10.14` to
/// start at 10.0, mov `-ss >= 10.00`. The `-ss` text is floored to 0.01.
const SEEK_PAST_KEY: f64 = 0.145;
/// Demuxers whose landing was measured as above.
const KEY_SEEK_FORMATS: &[&str] = &["matroska", "mov"];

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
            needs.push(((opus_kept - pe) as i64 * o.per_packet) as f64 / o.sample_rate as f64);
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

/// The `noise` drop expression that leaves out a copied track's packets
/// below `ticks`. A packet the demuxer gives no pts (a Matroska lace after
/// the first, for one) is judged by its dts: `pts` then reads as NOPTS,
/// the most negative number, and `lt(pts,X)` would drop it wherever it lies.
pub fn copy_drop(ticks: i64) -> Filter {
    Filter::new("noise").opt("drop", format!("if(eq(pts,nopts),lt(dts,{ticks}),lt(pts,{ticks}))"))
}

fn lit(s: impl Into<String>) -> Arg {
    Arg::Lit(s.into())
}

fn secs6(v: f64) -> String {
    format!("{v:.6}")
}

/// The encoder option that makes a forced key frame an IDR, for the
/// hardware encoders that have one.
fn forced_idr_option(encoder: &str) -> Option<&'static str> {
    if encoder.ends_with("_nvenc") {
        Some("-forced-idr")
    } else if encoder.ends_with("_qsv") || encoder.ends_with("_amf") {
        Some("-forced_idr")
    } else {
        None
    }
}

/// The pass's arguments and its segment list name (None when the video is
/// copied into the side stream).
pub fn pass_args(preset: &Preset, shape: &Shape, b: &[f64], origin_s: f64, r: &Restart, opus: Option<&OpusFacts>) -> (Vec<Arg>, Option<String>) {
    let mut a = vec![lit("-copyts"), lit("-noaccurate_seek")];
    if r.ss > 0.0 {
        a.extend([lit("-ss"), lit(format!("{:.2}", r.ss))]);
    }
    if !shape.video_copy
        && let Some((family, device)) = &preset.decode
        && let Some((accel, out)) = family.hwaccel()
    {
        a.extend([lit("-hwaccel"), lit(accel)]);
        if let Some(d) = device {
            a.extend([lit("-hwaccel_device"), Arg::Device(d.clone())]);
        }
        a.extend([lit("-hwaccel_output_format"), lit(out)]);
    }
    // Pin the demuxer: ffmpeg must not probe the source into another one.
    a.extend([lit("-f"), lit(&shape.input_format), lit("-i"), Arg::LinkInput]);
    let mut list = None;
    if !shape.video_copy {
        a.extend(["-map", "0:v:0", "-an", "-sn", "-dn", "-fps_mode", "passthrough"].map(lit));
        if r.vj > 0 {
            a.extend([lit("-vf"), Arg::Filters(vec![Filter::new("trim").opt("start", secs6(b[r.vj - 1]))])]);
        }
        a.extend([lit("-c:v"), lit(&preset.encoder)]);
        a.extend(preset.quality.iter().cloned().map(Arg::Lit));
        let all: Vec<String> = b.iter().map(|x| secs6(*x)).collect();
        // Key frames are forced at source times; cut times count from the
        // first frame this pass writes (`segment_origin`).
        let rest: Vec<String> = b[r.vj.min(b.len())..].iter().map(|x| secs6(*x - origin_s)).collect();
        if !all.is_empty() {
            a.extend([lit("-force_key_frames"), lit(all.join(","))]);
            // Hardware encoders force a plain I frame unless told to make it
            // an IDR, and the segment muxer cuts only on IDRs.
            if let Some(o) = forced_idr_option(&preset.encoder) {
                a.extend([lit(o), lit("1")]);
            }
        }
        a.extend([
            // Without this the muxer shifts B-frame timestamps so the first
            // dts is not negative, and each segment moves by the reorder delay.
            lit("-avoid_negative_ts"),
            lit("disabled"),
            lit("-f"),
            lit("segment"),
            lit("-segment_times"),
            // No boundary left: one segment to the end.
            lit(if rest.is_empty() { "999999".to_string() } else { rest.join(",") }),
            lit("-segment_start_number"),
            lit(r.vj.to_string()),
            lit("-segment_format"),
            lit("matroska"),
            lit("-segment_list"),
            Arg::Scratch(SEGMENT_LIST.into()),
            lit("-segment_list_type"),
            lit("csv"),
            Arg::Scratch(SEGMENT_PATTERN.into()),
        ]);
        list = Some(SEGMENT_LIST.to_string());
    }
    for t in &shape.side {
        a.extend([lit("-map"), lit(format!("0:{}", t.source_index))]);
    }
    for (oi, t) in shape.side.iter().enumerate() {
        match t.kind {
            SideKind::Copy => {
                a.extend([lit(format!("-c:{oi}")), lit("copy")]);
                if let Some(ms) = r.copy_from_ms.get(oi).copied().flatten() {
                    a.extend([lit(format!("-bsf:{oi}")), Arg::Filters(vec![copy_drop(ms_to_ticks(ms, t.tb_num, t.tb_den))])]);
                }
            }
            SideKind::Opus => {
                let (snap, xin, pdrop) = match opus {
                    Some(o) if r.opus_kept > 0 => {
                        let pe = OPUS_PREROLL.min(r.opus_kept);
                        (o.snap.clone(), Some((r.opus_kept - pe) as i64 * o.per_packet), pe)
                    }
                    _ => ("0".to_string(), None, 0),
                };
                let mut f = vec![Filter::new("asetpts").opt("expr", format!("{snap}+N"))];
                if let Some(x) = xin {
                    f.push(Filter::new("atrim").opt("start_pts", x.to_string()));
                }
                f.push(Filter::new("aresample").opt("sample_rate", "48000"));
                a.extend([
                    lit(format!("-filter:{oi}")),
                    Arg::Filters(f),
                    lit(format!("-ac:{oi}")),
                    lit("2"),
                    lit(format!("-c:{oi}")),
                    lit("libopus"),
                    lit(format!("-b:{oi}")),
                    lit("160k"),
                ]);
                if pdrop > 0 {
                    // Counted in packets the encoder puts out, which all
                    // carry timestamps: no NOPTS hazard here.
                    a.extend([lit(format!("-bsf:{oi}")), Arg::Filters(vec![Filter::new("noise").opt("drop", format!("lt(n,{pdrop})"))])]);
                }
            }
        }
    }
    a.extend(["-strict", "experimental", "-avoid_negative_ts", "disabled", "-f", "matroska"].map(lit));
    a.push(Arg::Stdout);
    (a, list)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packets(list: &[(Option<i64>, bool)]) -> Vec<Value> {
        list.iter().map(|(pts, key)| serde_json::json!({"pts": pts, "flags": if *key { "K__" } else { "___" }})).collect()
    }

    #[test]
    fn the_resume_grid_is_measured_from_the_packets() {
        // Laced 40-sample units in a 1/1000 time base: one timestamp per
        // block of eight, floored to the millisecond, a key every sixteen.
        let laced: Vec<_> = (0..4800i64).map(|i| (if i % 8 == 0 { Some(i * 40 / 48) } else { None }, i % 16 == 0)).collect();
        let snap = grid(&packets(&laced), 48000, 1, 1000, 0, Some(0)).unwrap();
        assert!(snap.contains("640*round((PTS+S-40-(0))/640)"), "{snap}");
        // A key on every 40-sample unit: finer than a millisecond can place.
        let every: Vec<_> = (0..4800i64).map(|i| (Some(i * 40 / 48), true)).collect();
        assert!(grid(&packets(&every), 48000, 1, 1000, 0, Some(0)).unwrap_err().contains("finer"));
        // Packets of varying size have no grid.
        let ragged: Vec<_> = (0..100i64).map(|i| (Some(i * 32 + (i % 3) * 7), true)).collect();
        assert!(grid(&packets(&ragged), 48000, 1, 1000, 0, Some(0)).is_err());
        assert!(grid(&packets(&[(None, true), (None, false)]), 48000, 1, 1000, 0, None).is_err());
    }
}
