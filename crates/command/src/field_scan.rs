//! What a source's pictures are made of, read from samples of it before a
//! pass that asks ([`crate::Fields::Measure`]).
//!
//! A container's field order and a bitstream's picture flags say how
//! pictures were coded, not what they hold: MPEG-2 codes progressive film
//! as interlaced frames, and a hard telecine is coded like any interlaced
//! video. So the samples decide. Each span is [`SPAN_FRAMES`] frames read
//! by ffmpeg's `idet` filter, whose per-frame verdicts `metadata` prints
//! ([`crate::translate_field_scan`]). `idet` weaves each frame's lines with
//! the previous and the next frame's (`vf_idet.c`, `filter()`, `alpha`): a
//! frame is `tff` or `bff` (field ordered) when the weave one way differs
//! more than `intl_thres` (1.04) times the other, which is motion between
//! fields in that order; `progressive` when a weave differs more than
//! `prog_thres` (1.5) times the frame's own line differences (`delta`); and
//! a field is `repeated` when it differs from the same field one frame back
//! by less than a `rep_thres` (3.0) share of the other field's difference
//! (`gamma`). The defaults are used as they are. Field ordered is not
//! combing seen in one frame: a hard telecine under motion reads about 4
//! frames in 5 field ordered, interlaced video every frame, and progressive
//! video none.
//!
//! A span read whole is one of three things:
//!
//! - **quiet**: not telecined, and under [`ORDERED_EVIDENCE_PER_TEN`]
//!   tenths of its frames field ordered. A still or slow picture reads so
//!   whatever the source is, and so does progressive video: a quiet span is
//!   no evidence either way, and the whole-file verdict leaves it out.
//! - **telecined**: repeated fields in at least [`REPEAT_EVIDENCE_PER_TEN`]
//!   tenths of its frames, at least [`CADENCE_SHARE_PER_FIVE`] fifths of
//!   those on the two frame positions of a cycle of five a 3:2 pulldown
//!   repeats on.
//! - **interlaced**: field ordered enough, and not telecined.
//!
//! A span that gave fewer than [`MIN_SPAN_FRAMES`] frames (the source
//! ends, or did not decode there) is unread.
//!
//! [`FIRST_SPANS`] are read first; when fewer than [`MIN_EVIDENCE_SPANS`]
//! of them are telecined or interlaced, [`MORE_SPANS`] are read too. The
//! source is then ([`classify`]):
//!
//! - fewer than [`MIN_READ_SPANS`] spans read: mixed (unknown, so the safe
//!   treatment);
//! - no span with evidence: progressive, or a soft telecine when every
//!   span read keeps the 3:2 pace of film flagged for repeats;
//! - fewer than [`MIN_EVIDENCE_SPANS`] with evidence: mixed when not
//!   every span was read, or when one of them is telecined or at least
//!   [`STRONG_ORDERED_PER_TEN`] tenths field ordered; otherwise
//!   progressive, or a soft telecine as above;
//! - every span with evidence telecined, and every span read at a steady
//!   30000/1001 (no gap, no rate change): a hard telecine;
//! - every span with evidence interlaced: interlaced;
//! - anything else: mixed.
//!
//! A soft telecine is film the decoder gives as it is, its frames shown 2
//! and 3 fields in turn. A pass that asks for film's rate
//! ([`crate::Fields::Measure`]'s `film_rate`) has the time of every frame
//! of such a source read too ([`FilmTimes`]), because samples cannot vouch
//! for the frames between them: a stretch of 30000/1001 video there would
//! be shown at the wrong speed. The source goes to film's rate only when
//! every step is 2 or 3 fields and every frame sits within
//! [`FILM_RATE_BOUND_US`] of its own film frame's time; otherwise it keeps
//! its times, and the scan says why ([`FilmRateOutcome`]). A pass that does
//! not ask gets neither: a soft telecine keeps its times and its rate.
//!
//! Cost: at most [`MAX_SPANS`] spans of [`SPAN_FRAMES`] frames, each a
//! seek and a software decode of that many frames, nothing encoded or
//! written; about 3,600 decoded frames at most. The read of every frame's
//! time is a software decode of the whole source, only for a soft telecine
//! whose pass asks, and ends at the first frame that does not fit.

use std::ops::ControlFlow;

use serde::{Deserialize, Serialize};

use crate::spec::Fields;

/// Frames each span reads.
pub const SPAN_FRAMES: u32 = 300;
/// Where the first spans start, in thousandths of the duration. None is at
/// the very start, where logos and black hold no evidence; the first
/// frame's time is read there on its own ([`crate::FieldRead::FirstFrame`]).
pub const FIRST_SPANS: [u32; 6] = [50, 200, 350, 500, 650, 800];
/// Where the further spans start, read when the first are not enough.
pub const MORE_SPANS: [u32; 6] = [125, 275, 425, 575, 725, 875];
/// Most spans a source is read in.
pub const MAX_SPANS: usize = FIRST_SPANS.len() + MORE_SPANS.len();
/// Fewest frames a span must give to count as read.
pub const MIN_SPAN_FRAMES: u32 = 50;
/// A span is evidence of fields when at least this many tenths of its
/// frames are field ordered. Interlaced video under motion reads so in
/// every frame and a hard telecine in about 8 tenths; a span with motion in
/// a tenth of it still counts, while `idet`'s stray verdicts on progressive
/// frames stay under it.
pub const ORDERED_EVIDENCE_PER_TEN: u32 = 1;
/// A telecined span repeats a field in at least this many tenths of its
/// frames: a 3:2 pulldown repeats 2 fields in 5 frames (4 tenths), which
/// `idet` sees only where the picture moves; half of that allows a span
/// with slow stretches. Fewer is a cadence through a small part of the
/// span, as in interlaced video with a short film insert, and is not a
/// pulldown.
pub const REPEAT_EVIDENCE_PER_TEN: u32 = 2;
/// At least this many fifths of a telecined span's repeated fields fall on
/// two positions of the cycle of five: a pulldown repeats the top field on
/// one and the bottom on another, always the same two. Interlaced video
/// repeats a field only on a still picture, and then on no fixed positions.
pub const CADENCE_SHARE_PER_FIVE: u32 = 4;
/// Fewest spans with evidence a verdict other than progressive rests on.
pub const MIN_EVIDENCE_SPANS: usize = 3;
/// An interlaced span is strong evidence when at least this many tenths
/// of its frames are field ordered: interlaced video through much of the
/// span, not a few frames of motion `idet` reads as fields.
pub const STRONG_ORDERED_PER_TEN: u32 = 5;
/// Fewest spans read for any verdict but mixed.
pub const MIN_READ_SPANS: usize = 3;
/// How far a frame may sit from a steady rate's grid and still be on it:
/// a millisecond, the time base of Matroska, of which a frame's time is
/// rounded half away.
pub const STEP_SLACK_US: i64 = 1_000;
/// Most bytes of one span's output that are read.
pub const MAX_SPAN_OUTPUT: usize = 1 << 20;
/// How far from its film frame's time a frame may sit for the source to go
/// to film's rate: 1.2 fields of 60000/1001. A 3:2 cadence keeps within
/// half a field of it and one broken at a join within a field or so; at
/// 1.25 fields, half a film frame, the nearest time is no longer sure to be
/// the frame's own.
pub const FILM_RATE_BOUND_US: i64 = 20_020;
/// The steps of a soft telecine, 2 and 3 fields of 60000/1001, in µs.
const FILM_STEPS_US: [i64; 2] = [33_367, 50_050];
/// Longest line of the print [`FilmTimes`] reads; ffmpeg's are under 80
/// bytes.
const MAX_TIME_LINE: usize = 256;

/// What a source's pictures are, as its samples show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldClass {
    /// No span read showed fields.
    Progressive,
    /// No span read showed fields, and film's 3:2 pace kept by repeat flags: the decoder
    /// gives the film frames as they are.
    SoftTelecine,
    /// Film carried at 30000/1001 by fields repeated in a 3:2 pattern.
    HardTelecine,
    /// Each field its own moment.
    Interlaced,
    /// More than one of the above, or too little seen to tell.
    Mixed,
    /// A class a newer worker knows and this build does not.
    #[serde(other)]
    Unknown,
}

impl FieldClass {
    /// Its name on the wire, for a log.
    pub fn code(self) -> &'static str {
        match self {
            FieldClass::Progressive => "progressive",
            FieldClass::SoftTelecine => "soft_telecine",
            FieldClass::HardTelecine => "hard_telecine",
            FieldClass::Interlaced => "interlaced",
            FieldClass::Mixed => "mixed",
            FieldClass::Unknown => "unknown",
        }
    }

    /// What a pass does with a source of this class. A hard telecine
    /// whose first frame's time is not known is deinterlaced. A soft
    /// telecine's class alone keeps its times: film's rate also takes every
    /// frame's time ([`FieldScan::treatment`]).
    pub fn treatment(self, first_frame_us: Option<u64>) -> Option<Fields> {
        match self {
            FieldClass::Progressive | FieldClass::SoftTelecine => None,
            FieldClass::HardTelecine => match first_frame_us {
                Some(first_frame_us) => Some(Fields::InverseTelecine { first_frame_us }),
                None => Some(Fields::Deinterlace),
            },
            FieldClass::Interlaced | FieldClass::Mixed | FieldClass::Unknown => Some(Fields::Deinterlace),
        }
    }
}

/// What one span shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpanVerdict {
    /// Too few frames.
    Unread,
    /// Too few field-ordered frames and no cadence: nothing to tell by.
    Quiet,
    Telecined,
    Interlaced,
    #[serde(other)]
    Unknown,
}

/// One span's counts, as `idet` gave them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanCounts {
    /// Where the span was read from, in µs.
    pub start_us: u64,
    pub frames: u32,
    /// Frames `idet` judged `tff` or `bff`.
    pub field_ordered: u32,
    /// Frames `idet` judged `progressive`.
    pub progressive: u32,
    /// Frames with a repeated top or bottom field.
    pub repeated: u32,
    /// Repeated-field frames on the two positions of the cycle of five
    /// that hold the most of them.
    pub cadence: u32,
    /// Every frame sits on a steady 30000/1001 grid.
    pub steady_ntsc: bool,
    /// The frames keep film's pace (24000/1001 on average) by uneven
    /// steps: a soft telecine.
    pub film_paced: bool,
    /// The first frame's time, in µs; `None` when it had none or it was
    /// before zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_frame_us: Option<u64>,
    pub verdict: SpanVerdict,
}

/// Whether a soft telecine goes to film's rate ([`Fields::FilmRate`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FilmRateOutcome {
    /// Every frame fits: the pass gave the source film's rate.
    Applied,
    /// The pass kept the source's own times.
    Kept {
        why: KeptTimes,
        /// The frame that decided, counted from 0; `None` when no one
        /// frame did.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frame: Option<u64>,
    },
    /// An outcome a newer worker knows and this build does not.
    #[serde(other)]
    Unknown,
}

/// Why a soft telecine kept its own times.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeptTimes {
    /// The source's first frame has no time to count from.
    NoFirstFrame,
    /// A frame has no time.
    NoTime,
    /// A frame is not 2 or 3 fields after the one before it.
    UnevenStep,
    /// A frame is further than [`FILM_RATE_BOUND_US`] from its film frame's
    /// time.
    OffRate,
    /// ffmpeg gave no frames, or a print of them that does not read.
    Unread,
    /// The read of every frame did not finish within its bound.
    OutOfTime,
    /// The pass is a comparison, which keeps its copy's times.
    Comparison,
    /// A reason a newer worker knows and this build does not.
    #[serde(other)]
    Unknown,
}

impl KeptTimes {
    /// Its name on the wire, for a log.
    pub fn code(self) -> &'static str {
        match self {
            KeptTimes::NoFirstFrame => "no_first_frame",
            KeptTimes::NoTime => "no_time",
            KeptTimes::UnevenStep => "uneven_step",
            KeptTimes::OffRate => "off_rate",
            KeptTimes::Unread => "unread",
            KeptTimes::OutOfTime => "out_of_time",
            KeptTimes::Comparison => "comparison",
            KeptTimes::Unknown => "unknown",
        }
    }
}

impl FilmRateOutcome {
    /// Kept, by no one frame.
    pub fn kept(why: KeptTimes) -> FilmRateOutcome {
        FilmRateOutcome::Kept { why, frame: None }
    }
}

/// The check that every frame of a soft telecine fits film's rate, fed the
/// print of [`crate::FieldRead::EveryTime`] as it arrives. It holds one
/// line and the last frame's time, whatever the source's length.
#[derive(Debug)]
pub struct FilmTimes {
    first_us: i64,
    last_us: Option<i64>,
    frames: u64,
    line: Vec<u8>,
    kept: Option<FilmRateOutcome>,
}

impl FilmTimes {
    /// For a source whose first frame is at `first_frame_us`.
    pub fn new(first_frame_us: u64) -> FilmTimes {
        let (first_us, kept) = match i64::try_from(first_frame_us) {
            Ok(t) => (t, None),
            Err(_) => (0, Some(FilmRateOutcome::kept(KeptTimes::NoFirstFrame))),
        };
        FilmTimes { first_us, last_us: None, frames: 0, line: Vec::new(), kept }
    }

    /// The next bytes of the print. Breaks once a frame does not fit:
    /// nothing after it changes the outcome.
    pub fn push(&mut self, print: &[u8]) -> ControlFlow<()> {
        for part in print.split_inclusive(|b| *b == b'\n') {
            if self.kept.is_some() {
                break;
            }
            let (text, ends) = match part.strip_suffix(b"\n") {
                Some(text) => (text, true),
                None => (part, false),
            };
            if self.line.len() + text.len() > MAX_TIME_LINE {
                self.kept = Some(FilmRateOutcome::kept(KeptTimes::Unread));
                break;
            }
            self.line.extend_from_slice(text);
            if ends {
                self.end_line();
            }
        }
        if self.kept.is_some() { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
    }

    /// How many frames were read, the one that did not fit among them.
    pub fn frames(&self) -> u64 {
        match self.kept {
            Some(FilmRateOutcome::Kept { frame: Some(at), .. }) => at.saturating_add(1),
            _ => self.frames,
        }
    }

    /// The outcome, once the whole print was pushed.
    pub fn finish(mut self) -> FilmRateOutcome {
        self.end_line();
        match self.kept {
            Some(kept) => kept,
            None if self.frames == 0 => FilmRateOutcome::kept(KeptTimes::Unread),
            None => FilmRateOutcome::Applied,
        }
    }

    fn end_line(&mut self) {
        // A line of the print is a frame's or its key's.
        if self.kept.is_none() && self.line.starts_with(b"frame:") {
            let at = std::str::from_utf8(&self.line).ok().and_then(printed_time);
            match self.misfit(at) {
                Some(why) => self.kept = Some(FilmRateOutcome::Kept { why, frame: Some(self.frames) }),
                None => {
                    self.last_us = at;
                    self.frames += 1;
                }
            }
        }
        self.line.clear();
    }

    /// What keeps the next frame, at `at`, from film's rate.
    fn misfit(&self, at: Option<i64>) -> Option<KeptTimes> {
        let Some(at) = at else {
            return Some(KeptTimes::NoTime);
        };
        if let Some(last) = self.last_us {
            let step = i128::from(at) - i128::from(last);
            if !FILM_STEPS_US.iter().any(|s| (step - i128::from(*s)).abs() <= i128::from(STEP_SLACK_US)) {
                return Some(KeptTimes::UnevenStep);
            }
        }
        // 24 times the frame's distance from its film frame's time.
        let off = (i128::from(at) - i128::from(self.first_us)) * 24 - i128::from(self.frames) * 1_001_000;
        (off.abs() > i128::from(FILM_RATE_BOUND_US) * 24).then_some(KeptTimes::OffRate)
    }
}

/// What the samples of a source showed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldScan {
    pub class: FieldClass,
    /// The time of the source's first frame, read at its start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_frame_us: Option<u64>,
    /// Each span read, in the order read; at most [`MAX_SPANS`].
    pub spans: Vec<SpanCounts>,
    /// For a soft telecine whose pass asked for film's rate: whether it got
    /// it. `None` for any other class, and for a pass that did not ask.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub film_rate: Option<FilmRateOutcome>,
}

impl FieldScan {
    /// The scan from its spans, film's rate not asked for.
    pub fn of(first_frame_us: Option<u64>, spans: Vec<SpanCounts>) -> FieldScan {
        FieldScan { class: classify(&spans), first_frame_us, spans, film_rate: None }
    }

    /// The treatment the pass takes: its class's, and film's rate for a
    /// soft telecine every frame of which was found to fit it.
    pub fn treatment(&self) -> Option<Fields> {
        match (self.class, self.film_rate, self.first_frame_us) {
            (FieldClass::SoftTelecine, Some(FilmRateOutcome::Applied), Some(first_frame_us)) => Some(Fields::FilmRate { first_frame_us }),
            _ => self.class.treatment(self.first_frame_us),
        }
    }

    /// `spec` with its video's measuring replaced by the treatment the
    /// samples show.
    pub fn resolve(&self, spec: &crate::PassSpec) -> crate::PassSpec {
        let mut resolved = spec.clone();
        if let Some(v) = resolved.video.as_mut() {
            v.fields = self.treatment();
        }
        resolved
    }
}

/// Where each span starts, in µs: [`FIRST_SPANS`], or with `more`
/// [`MORE_SPANS`].
pub fn span_starts(duration_us: u64, more: bool) -> Vec<u64> {
    let at = if more { &MORE_SPANS } else { &FIRST_SPANS };
    at.iter().map(|m| (duration_us as u128 * *m as u128 / 1000) as u64).collect()
}

/// Where the next spans of a source `duration_us` long start, given those
/// read so far: [`FIRST_SPANS`] first, then [`MORE_SPANS`] when the first
/// are not [`settled`], then none.
pub fn next_spans(duration_us: u64, read: &[SpanCounts]) -> Vec<u64> {
    if read.is_empty() {
        span_starts(duration_us, false)
    } else if read.len() == FIRST_SPANS.len() && !settled(read) {
        span_starts(duration_us, true)
    } else {
        Vec::new()
    }
}

/// Whether the first spans are enough, or [`MORE_SPANS`] are read.
pub fn settled(spans: &[SpanCounts]) -> bool {
    evidence(spans) >= MIN_EVIDENCE_SPANS
}

fn evidence(spans: &[SpanCounts]) -> usize {
    spans.iter().filter(|s| matches!(s.verdict, SpanVerdict::Telecined | SpanVerdict::Interlaced)).count()
}

/// The source's class from its spans; see the module's notes.
pub fn classify(spans: &[SpanCounts]) -> FieldClass {
    let read: Vec<&SpanCounts> = spans.iter().filter(|s| s.verdict != SpanVerdict::Unread).collect();
    if read.len() < MIN_READ_SPANS {
        return FieldClass::Mixed;
    }
    let mut telecined = 0;
    let mut interlaced = 0;
    for s in &read {
        match s.verdict {
            SpanVerdict::Telecined => telecined += 1,
            SpanVerdict::Interlaced => interlaced += 1,
            SpanVerdict::Quiet => {}
            // Unread spans were left out above; a verdict this build does
            // not know is not something to trust.
            SpanVerdict::Unread | SpanVerdict::Unknown => return FieldClass::Mixed,
        }
    }
    let evidence = telecined + interlaced;
    if evidence == 0 {
        return if read.iter().all(|s| s.film_paced) { FieldClass::SoftTelecine } else { FieldClass::Progressive };
    }
    if evidence < MIN_EVIDENCE_SPANS {
        // Every span read and still little evidence: a strong span (a
        // telecine, or interlaced through much of it) is real fields in
        // an otherwise still source; weak ones alone are not grounds to
        // treat the whole source.
        let strong = read.iter().any(|s| {
            s.verdict == SpanVerdict::Telecined || (s.verdict == SpanVerdict::Interlaced && s.field_ordered * 10 >= s.frames * STRONG_ORDERED_PER_TEN)
        });
        if spans.len() < MAX_SPANS || strong {
            return FieldClass::Mixed;
        }
        return if read.iter().all(|s| s.film_paced) { FieldClass::SoftTelecine } else { FieldClass::Progressive };
    }
    if interlaced == 0 && read.iter().all(|s| s.steady_ntsc) {
        return FieldClass::HardTelecine;
    }
    if telecined == 0 {
        return FieldClass::Interlaced;
    }
    FieldClass::Mixed
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Single {
    Ordered,
    Progressive,
    Undetermined,
}

#[derive(Debug, Clone, Copy, Default)]
struct Frame {
    pts_us: Option<i64>,
    single: Option<Single>,
    repeated: bool,
}

/// One span's counts from the `metadata` filter's print of `idet`'s
/// verdicts ([`crate::translate_field_scan`]'s standard output): a
/// `frame:N pts:P pts_time:T` line per frame, then its `key=value` lines.
/// Only the first [`MAX_SPAN_OUTPUT`] bytes and [`SPAN_FRAMES`] frames are
/// read; a line that does not parse adds nothing.
pub fn read_span(start_us: u64, out: &[u8]) -> SpanCounts {
    let out = &out[..out.len().min(MAX_SPAN_OUTPUT)];
    let mut frames: Vec<Frame> = Vec::new();
    for line in out.split(|b| *b == b'\n') {
        let Ok(line) = std::str::from_utf8(line) else {
            continue;
        };
        let line = line.trim();
        if line.starts_with("frame:") {
            if frames.len() >= SPAN_FRAMES as usize {
                break;
            }
            frames.push(Frame { pts_us: printed_time(line), ..Frame::default() });
            continue;
        }
        let Some(frame) = frames.last_mut() else {
            continue;
        };
        if let Some(v) = line.strip_prefix("lavfi.idet.single.current_frame=") {
            frame.single = match v {
                "tff" | "bff" => Some(Single::Ordered),
                "progressive" => Some(Single::Progressive),
                "undetermined" => Some(Single::Undetermined),
                _ => None,
            };
        } else if let Some(v) = line.strip_prefix("lavfi.idet.repeated.current_frame=") {
            frame.repeated = matches!(v, "top" | "bottom");
        }
    }
    count(start_us, &frames)
}

fn count(start_us: u64, frames: &[Frame]) -> SpanCounts {
    let n = frames.len() as u32;
    let field_ordered = frames.iter().filter(|f| f.single == Some(Single::Ordered)).count() as u32;
    let progressive = frames.iter().filter(|f| f.single == Some(Single::Progressive)).count() as u32;
    let mut at = [0u32; 5];
    for (i, f) in frames.iter().enumerate() {
        if f.repeated {
            at[i % 5] += 1;
        }
    }
    let repeated: u32 = at.iter().sum();
    at.sort_unstable_by(|a, b| b.cmp(a));
    let cadence = at[0] + at[1];
    let times: Option<Vec<i64>> = frames.iter().map(|f| f.pts_us).collect();
    let (steady_ntsc, film_paced) = match times.as_deref() {
        Some(t) if t.len() >= 2 => (on_grid(t, 1_001_000, 30), film_pace(t)),
        _ => (false, false),
    };
    let first_frame_us = frames.first().and_then(|f| f.pts_us).and_then(|t| u64::try_from(t).ok());
    let verdict = if n < MIN_SPAN_FRAMES {
        SpanVerdict::Unread
    } else if repeated * 10 >= n * REPEAT_EVIDENCE_PER_TEN && cadence * 5 >= repeated * CADENCE_SHARE_PER_FIVE {
        SpanVerdict::Telecined
    } else if field_ordered * 10 < n * ORDERED_EVIDENCE_PER_TEN {
        SpanVerdict::Quiet
    } else {
        SpanVerdict::Interlaced
    };
    SpanCounts { start_us, frames: n, field_ordered, progressive, repeated, cadence, steady_ntsc, film_paced, first_frame_us, verdict }
}

/// Every time sits within [`STEP_SLACK_US`] of `t[0] + k · num/den` µs.
fn on_grid(t: &[i64], num: i64, den: i64) -> bool {
    t.iter().enumerate().all(|(k, x)| {
        let expect = t[0] as i128 + (k as i128 * num as i128 * 2 + den as i128) / (den as i128 * 2);
        (*x as i128 - expect).abs() <= STEP_SLACK_US as i128
    })
}

/// Film's pace on average (within 1% of 1001/24000 s a frame), by steps
/// that are not all one frame of it.
fn film_pace(t: &[i64]) -> bool {
    let steps = (t.len() - 1) as i128;
    let span = (t[t.len() - 1] - t[0]) as i128;
    let film = 1_001_000_i128 * steps; // 24 × the span film would take
    let paced = (span * 24 - film).abs() * 100 <= film;
    paced && !on_grid(t, 1_001_000, 24)
}

/// The time a `frame:` line of `metadata`'s print gives, in µs.
fn printed_time(line: &str) -> Option<i64> {
    line.split_whitespace().find_map(|w| w.strip_prefix("pts_time:")).and_then(seconds_to_us)
}

/// `12.345678` seconds as µs; `None` for `NOPTS` or text that is not a
/// decimal.
fn seconds_to_us(s: &str) -> Option<i64> {
    let (neg, s) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    let (whole, frac) = s.split_once('.').unwrap_or((s, ""));
    if whole.is_empty() || !whole.bytes().all(|b| b.is_ascii_digit()) || !frac.bytes().all(|b| b.is_ascii_digit()) || whole.len() > 12 {
        return None;
    }
    let mut us: i64 = whole.parse::<i64>().ok()?.checked_mul(1_000_000)?;
    let mut scale = 100_000;
    for b in frac.bytes().take(6) {
        us += (b - b'0') as i64 * scale;
        scale /= 10;
    }
    Some(if neg { -us } else { us })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A span's print: one frame per entry of `singles` (`t`, `b`, `p`,
    /// `u`), repeated fields where `repeats` says, at `step` µs from
    /// `first`.
    fn print(first: i64, step: impl Fn(usize) -> i64, singles: &str, repeats: &str) -> Vec<u8> {
        let mut s = String::new();
        let mut t = first;
        for (i, c) in singles.chars().enumerate() {
            let single = match c {
                't' => "tff",
                'b' => "bff",
                'p' => "progressive",
                _ => "undetermined",
            };
            let rep = match repeats.chars().nth(i) {
                Some('T') => "top",
                Some('B') => "bottom",
                _ => "neither",
            };
            s += &format!("frame:{i}    pts:{t}   pts_time:{}.{:06}\n", t / 1_000_000, t % 1_000_000);
            s += &format!("lavfi.idet.repeated.current_frame={rep}\nlavfi.idet.single.current_frame={single}\nlavfi.idet.single.tff=0.00\n");
            t += step(i);
        }
        s.into_bytes()
    }

    fn ntsc(i: usize) -> i64 {
        // 33366.67 µs, as times rounded to the µs fall.
        if i % 3 == 2 { 33_367 } else { 33_366 }
    }

    fn telecined(frames: usize) -> (String, String) {
        // A 3:2 pulldown under motion as `idet` reads one: 4 frames of 5
        // field ordered, a top field repeated on frame 2 and a bottom one on
        // frame 4.
        let singles: String = (0..frames).map(|i| if i % 5 == 0 { 'p' } else { 't' }).collect();
        let repeats: String = (0..frames)
            .map(|i| {
                if i % 5 == 2 {
                    'T'
                } else if i % 5 == 4 {
                    'B'
                } else {
                    '-'
                }
            })
            .collect();
        (singles, repeats)
    }

    fn span(start: u64, singles: &str, repeats: &str) -> SpanCounts {
        read_span(start, &print(start as i64, ntsc, singles, repeats))
    }

    fn quiet(start: u64) -> SpanCounts {
        span(start, &"p".repeat(300), "")
    }

    fn interlaced(start: u64) -> SpanCounts {
        span(start, &"t".repeat(300), "")
    }

    fn pulldown(start: u64) -> SpanCounts {
        let (s, r) = telecined(300);
        span(start, &s, &r)
    }

    #[test]
    fn a_span_is_read_into_counts() {
        let (s, r) = telecined(300);
        let c = read_span(0, &print(5_000, ntsc, &s, &r));
        assert_eq!(c.frames, 300);
        assert_eq!(c.field_ordered, 240);
        assert_eq!(c.progressive, 60);
        assert_eq!(c.repeated, 120);
        assert_eq!(c.cadence, 120);
        assert!(c.steady_ntsc);
        assert!(!c.film_paced);
        assert_eq!(c.first_frame_us, Some(5_000));
        assert_eq!(c.verdict, SpanVerdict::Telecined);
    }

    #[test]
    fn spans_are_judged_by_field_order_repeats_and_cadence() {
        assert_eq!(quiet(0).verdict, SpanVerdict::Quiet);
        assert_eq!(interlaced(0).verdict, SpanVerdict::Interlaced);
        // 29 field-ordered frames in 300 is under a tenth: quiet.
        let few: String = (0..300).map(|i| if i < 29 { 't' } else { 'p' }).collect();
        assert_eq!(span(0, &few, "").verdict, SpanVerdict::Quiet);
        // Repeats off any cadence, field ordered: interlaced.
        let singles = "t".repeat(100) + &"p".repeat(200);
        let scattered: String = (0..300).map(|i| if i % 7 == 0 { 'T' } else { '-' }).collect();
        assert_eq!(span(0, &singles, &scattered).verdict, SpanVerdict::Interlaced);
        // The cadence decides, however many frames are field ordered.
        let (_, r) = telecined(300);
        assert_eq!(span(0, &"t".repeat(300), &r).verdict, SpanVerdict::Telecined);
        assert_eq!(span(0, &"p".repeat(300), &r).verdict, SpanVerdict::Telecined);
        // Fewer than fifty frames: unread.
        assert_eq!(span(0, &"t".repeat(49), "").verdict, SpanVerdict::Unread);
    }

    #[test]
    fn a_soft_telecine_keeps_films_pace_by_uneven_steps() {
        // 3:2 flags: steps of 2 and 3 fields, 33.4 and 50.1 ms.
        let soft = read_span(0, &print(0, |i| if i % 2 == 0 { 33_367 } else { 50_050 }, &"p".repeat(240), ""));
        assert!(soft.film_paced);
        assert!(!soft.steady_ntsc);
        // Progressive 24000/1001 is film's pace in even steps.
        let even = read_span(0, &print(0, |i| if i % 3 == 0 { 41_708 } else { 41_709 }, &"p".repeat(240), ""));
        assert!(!even.film_paced);
    }

    #[test]
    fn a_gap_breaks_the_steady_rate() {
        let (s, r) = telecined(300);
        let gap = read_span(0, &print(0, |i| if i == 150 { 100_000 } else { ntsc(i) }, &s, &r));
        assert_eq!(gap.verdict, SpanVerdict::Telecined);
        assert!(!gap.steady_ntsc);
    }

    #[test]
    fn telecined_film_with_a_still_stretch_stays_a_hard_telecine() {
        let spans = vec![quiet(0), pulldown(1), quiet(2), pulldown(3), pulldown(4), pulldown(5)];
        assert!(settled(&spans));
        let scan = FieldScan::of(Some(0), spans);
        assert_eq!(scan.class, FieldClass::HardTelecine);
        assert_eq!(scan.first_frame_us, Some(0));
        assert_eq!(scan.treatment(), Some(Fields::InverseTelecine { first_frame_us: 0 }));
    }

    #[test]
    fn interlaced_video_with_a_still_stretch_stays_interlaced() {
        let spans = vec![interlaced(0), quiet(1), quiet(2), interlaced(3), interlaced(4), interlaced(5)];
        assert_eq!(classify(&spans), FieldClass::Interlaced);
        assert_eq!(FieldClass::Interlaced.treatment(Some(0)), Some(Fields::Deinterlace));
    }

    #[test]
    fn telecine_beside_interlaced_video_is_mixed() {
        let spans = vec![pulldown(0), interlaced(1), pulldown(2), interlaced(3), pulldown(4), quiet(5)];
        assert_eq!(classify(&spans), FieldClass::Mixed);
        assert_eq!(FieldClass::Mixed.treatment(Some(0)), Some(Fields::Deinterlace));
    }

    #[test]
    fn a_telecine_with_a_rate_change_anywhere_is_mixed() {
        let soft = read_span(9, &print(0, |i| if i % 2 == 0 { 33_367 } else { 50_050 }, &"p".repeat(240), ""));
        let spans = vec![pulldown(0), pulldown(1), pulldown(2), soft];
        assert_eq!(classify(&spans), FieldClass::Mixed);
    }

    #[test]
    fn too_little_evidence_is_read_further_and_then_mixed() {
        let first = vec![pulldown(0), quiet(1), quiet(2), quiet(3), quiet(4), pulldown(5)];
        assert!(!settled(&first));
        assert_eq!(classify(&first), FieldClass::Mixed);
        let mut all = first.clone();
        all.push(pulldown(6));
        all.extend((7..12).map(|i| quiet(i)));
        assert!(settled(&all));
        assert_eq!(classify(&all), FieldClass::HardTelecine);
    }

    /// A span of `frames` frames, `ordered` of them field ordered and
    /// `progressive` progressive, the rest undetermined, no repeats.
    fn counted(start: u64, ordered: usize, progressive: usize) -> SpanCounts {
        let singles = "t".repeat(ordered) + &"p".repeat(progressive) + &"u".repeat(300 - ordered - progressive);
        span(start, &singles, "")
    }

    #[test]
    fn weak_evidence_across_every_span_is_progressive() {
        // A real source read whole: one span of twelve a seventh field
        // ordered, the rest quiet.
        let counts = [(0, 150), (0, 170), (0, 226), (0, 269), (0, 96), (0, 258), (1, 146), (0, 125), (1, 212), (43, 190), (0, 99), (0, 182)];
        let spans: Vec<SpanCounts> = counts.iter().enumerate().map(|(i, (o, p))| counted(i as u64, *o, *p)).collect();
        assert_eq!(spans[9].verdict, SpanVerdict::Interlaced);
        assert_eq!(spans.iter().filter(|s| s.verdict == SpanVerdict::Interlaced).count(), 1);
        assert_eq!(classify(&spans), FieldClass::Progressive);
        assert_eq!(FieldClass::Progressive.treatment(Some(0)), None);
        // The first six alone are not every span: mixed until the rest are read.
        let mut first: Vec<SpanCounts> = spans[..6].to_vec();
        first[5] = counted(5, 43, 190);
        assert!(!settled(&first));
        assert_eq!(classify(&first), FieldClass::Mixed);
        // Two weak spans in film's pace: a soft telecine.
        let soft = |i: u64, ordered: usize| {
            let singles = "t".repeat(ordered) + &"p".repeat(240 - ordered);
            read_span(i, &print(0, |j| if j % 2 == 0 { 33_367 } else { 50_050 }, &singles, ""))
        };
        let spans: Vec<SpanCounts> = (0..12).map(|i| soft(i, if i == 3 || i == 8 { 40 } else { 0 })).collect();
        assert_eq!(spans.iter().filter(|s| s.verdict == SpanVerdict::Interlaced).count(), 2);
        assert_eq!(classify(&spans), FieldClass::SoftTelecine);
    }

    #[test]
    fn a_strong_span_across_every_span_stays_mixed() {
        // One span of interlaced video, field ordered through half of it,
        // in an otherwise still source.
        let mut spans: Vec<SpanCounts> = (0..12).map(quiet).collect();
        spans[4] = counted(4, 150, 100);
        assert_eq!(spans[4].verdict, SpanVerdict::Interlaced);
        assert_eq!(classify(&spans), FieldClass::Mixed);
        // Just under half is weak.
        spans[4] = counted(4, 149, 100);
        assert_eq!(classify(&spans), FieldClass::Progressive);
        // One telecined span is strong whatever its share.
        spans[4] = pulldown(4);
        assert_eq!(classify(&spans), FieldClass::Mixed);
        // Two weak spans beside a strong one stay mixed.
        spans[1] = counted(1, 40, 100);
        spans[7] = counted(7, 40, 100);
        assert_eq!(classify(&spans), FieldClass::Mixed);
    }

    #[test]
    fn no_fields_anywhere_is_progressive_or_a_soft_telecine() {
        let spans: Vec<SpanCounts> = (0..6).map(quiet).collect();
        assert_eq!(classify(&spans), FieldClass::Progressive);
        assert_eq!(FieldClass::Progressive.treatment(Some(0)), None);
        let soft: Vec<SpanCounts> = (0..6).map(|i| read_span(i, &print(0, |j| if j % 2 == 0 { 33_367 } else { 50_050 }, &"p".repeat(240), ""))).collect();
        assert_eq!(classify(&soft), FieldClass::SoftTelecine);
        assert_eq!(FieldClass::SoftTelecine.treatment(Some(0)), None);
    }

    /// The print of every frame's time: `step` fields to each next frame,
    /// each time rounded to the millisecond as Matroska rounds it.
    fn times(first_us: i64, frames: usize, fields: impl Fn(usize) -> i64) -> String {
        let mut out = String::new();
        let mut at = 0;
        for i in 0..frames {
            let us = first_us + (at * 1_001_000 + 30) / 60;
            let ms = (us + 500) / 1000;
            out += &format!("frame:{i:<4} pts:{ms:<7} pts_time:{}.{:03}\nscryer.frame=1\n", ms / 1000, ms % 1000);
            at += fields(i);
        }
        out
    }

    fn film_rate(first_us: u64, print: &str) -> FilmRateOutcome {
        let mut whole = FilmTimes::new(first_us);
        let _ = whole.push(print.as_bytes());
        let whole = whole.finish();
        // However the bytes arrive.
        let mut split = FilmTimes::new(first_us);
        for b in print.as_bytes().chunks(7) {
            if split.push(b).is_break() {
                break;
            }
        }
        assert_eq!(split.finish(), whole);
        whole
    }

    /// The frame that did not fit was read too.
    #[test]
    fn the_frames_read_are_counted_to_the_one_that_did_not_fit() {
        for (held, want) in [(None, 50), (Some(20), 22)] {
            let mut read = FilmTimes::new(0);
            let _ = read.push(times(0, 50, |i| if held == Some(i) { 5 } else { cadence(i) }).as_bytes());
            assert_eq!(read.frames(), want);
        }
    }

    #[test]
    fn a_log_names_classes_and_reasons_as_the_wire_does() {
        use FieldClass::{HardTelecine, Interlaced, Mixed, Progressive, SoftTelecine};
        use KeptTimes::{Comparison, NoFirstFrame, NoTime, OffRate, OutOfTime, UnevenStep, Unread};
        for class in [Progressive, SoftTelecine, HardTelecine, Interlaced, Mixed, FieldClass::Unknown] {
            assert_eq!(serde_json::to_value(class).unwrap(), class.code());
        }
        for why in [NoFirstFrame, NoTime, UnevenStep, OffRate, Unread, OutOfTime, Comparison, KeptTimes::Unknown] {
            assert_eq!(serde_json::to_value(why).unwrap(), why.code());
        }
    }

    fn cadence(i: usize) -> i64 {
        if i % 2 == 0 { 2 } else { 3 }
    }

    #[test]
    fn a_soft_telecine_fits_films_rate_throughout_and_across_a_join() {
        // Three hours: no drift takes a frame off its film frame.
        assert_eq!(film_rate(1_500_000, &times(1_500_000, 260_000, cadence)), FilmRateOutcome::Applied);
        // The cadence starts again at a join: 3 fields twice running.
        let joined = |i: usize| if i < 100 { cadence(i) } else { cadence(i + 1) };
        assert_eq!(film_rate(0, &times(0, 5_000, joined)), FilmRateOutcome::Applied);
    }

    #[test]
    fn any_frame_that_does_not_fit_keeps_the_sources_times() {
        let kept = |why, frame| FilmRateOutcome::Kept { why, frame: Some(frame) };
        // 30000/1001 video after the film: 2 fields a frame. Each falls half
        // a field behind; the third past the film is out of the bound.
        let hybrid = |i: usize| if i < 1_000 { cadence(i) } else { 2 };
        assert_eq!(film_rate(0, &times(0, 2_000, hybrid)), kept(KeptTimes::OffRate, 1_003));
        // One frame in a long source held for 4 fields, and a gap.
        for fields in [1, 4, 5, 600] {
            let held = |i: usize| if i == 4_321 { fields } else { cadence(i) };
            assert_eq!(film_rate(0, &times(0, 9_000, held)), kept(KeptTimes::UnevenStep, 4_322), "{fields} fields");
        }
        // Film already in even steps is not one a decoder shows 2 and 3
        // fields in turn.
        let even: String = (0..10).map(|i| format!("frame:{i} pts:0 pts_time:{:.6}\n", i as f64 * 1.001 / 24.0)).collect();
        assert_eq!(film_rate(0, &even), kept(KeptTimes::UnevenStep, 1));
        // A frame with no time.
        let untimed = times(0, 10, cadence) + "frame:10   pts:NOPTS   pts_time:NOPTS\nscryer.frame=1\n";
        assert_eq!(film_rate(0, &untimed), kept(KeptTimes::NoTime, 10));
        // The first frame is not where the source's first frame was read.
        assert_eq!(film_rate(0, &times(40_000, 10, cadence)), kept(KeptTimes::OffRate, 0));
        // Nothing read, and a print that is not one.
        assert_eq!(film_rate(0, ""), FilmRateOutcome::kept(KeptTimes::Unread));
        assert_eq!(film_rate(0, &"x".repeat(10_000)), FilmRateOutcome::kept(KeptTimes::Unread));
    }

    #[test]
    fn a_frame_at_the_bound_fits_and_one_past_it_does_not() {
        // Two steps of 2 fields: frame 2 is due 83,416.7 µs after the
        // source's first frame.
        let print =
            |at: i64| -> String { [at, at + 33_367, at + 66_733].iter().enumerate().map(|(i, t)| format!("frame:{i} pts:0 pts_time:0.{t:06}\n")).collect() };
        // From 3,336 µs early it is 20,019.7 µs early; from 3,337, 20,020.7.
        assert_eq!(film_rate(10_000, &print(6_664)), FilmRateOutcome::Applied);
        assert_eq!(film_rate(10_000, &print(6_663)), FilmRateOutcome::Kept { why: KeptTimes::OffRate, frame: Some(2) });
    }

    #[test]
    fn a_soft_telecine_goes_to_films_rate_only_when_its_frames_were_found_to_fit() {
        let soft: Vec<SpanCounts> = (0..6).map(|i| read_span(i, &print(0, |j| if j % 2 == 0 { 33_367 } else { 50_050 }, &"p".repeat(240), ""))).collect();
        let mut scan = FieldScan::of(Some(1_500_000), soft);
        assert_eq!((scan.class, scan.treatment()), (FieldClass::SoftTelecine, None));
        for kept in [FilmRateOutcome::kept(KeptTimes::OutOfTime), FilmRateOutcome::Unknown] {
            scan.film_rate = Some(kept);
            assert_eq!(scan.treatment(), None, "{kept:?}");
        }
        scan.film_rate = Some(FilmRateOutcome::Applied);
        assert_eq!(scan.treatment(), Some(Fields::FilmRate { first_frame_us: 1_500_000 }));
        // No other class takes it.
        scan.class = FieldClass::Interlaced;
        assert_eq!(scan.treatment(), Some(Fields::Deinterlace));
    }

    #[test]
    fn the_film_rates_wire_forms_are_additive_and_newer_ones_read() {
        // A pass that does not ask is written as it always was, and an older
        // core's reads as not asking.
        let plain = r#"{"kind":"measure","duration_us":9}"#;
        assert_eq!(serde_json::to_string(&Fields::Measure { duration_us: 9, film_rate: false }).unwrap(), plain);
        assert_eq!(serde_json::from_str::<Fields>(plain).unwrap(), Fields::Measure { duration_us: 9, film_rate: false });
        let asks = Fields::Measure { duration_us: 9, film_rate: true };
        assert_eq!(serde_json::to_string(&asks).unwrap(), r#"{"kind":"measure","duration_us":9,"film_rate":true}"#);
        assert_eq!(serde_json::to_string(&Fields::FilmRate { first_frame_us: 5 }).unwrap(), r#"{"kind":"film_rate","first_frame_us":5}"#);
        // The report's outcome, written only when there is one.
        let mut scan = FieldScan::of(None, vec![]);
        assert!(!serde_json::to_string(&scan).unwrap().contains("film_rate"));
        scan.film_rate = Some(FilmRateOutcome::Kept { why: KeptTimes::OffRate, frame: Some(7) });
        let text = serde_json::to_string(&scan).unwrap();
        assert!(text.contains(r#""film_rate":{"kind":"kept","why":"off_rate","frame":7}"#), "{text}");
        assert_eq!(serde_json::from_str::<FieldScan>(&text).unwrap(), scan);
        assert_eq!(serde_json::from_str::<FilmRateOutcome>(r#"{"kind":"later","more":1}"#).unwrap(), FilmRateOutcome::Unknown);
        assert_eq!(
            serde_json::from_str::<FilmRateOutcome>(r#"{"kind":"kept","why":"later"}"#).unwrap(),
            FilmRateOutcome::Kept { why: KeptTimes::Unknown, frame: None }
        );
    }

    #[test]
    fn too_few_spans_read_is_mixed() {
        let unread = span(3, &"t".repeat(10), "");
        assert_eq!(classify(&[interlaced(0), interlaced(1), unread]), FieldClass::Mixed);
    }

    #[test]
    fn a_hard_telecine_without_a_first_frame_is_deinterlaced() {
        assert_eq!(FieldClass::HardTelecine.treatment(None), Some(Fields::Deinterlace));
    }

    #[test]
    fn span_starts_keep_off_the_start() {
        assert_eq!(span_starts(1_000_000_000, false), vec![50_000_000, 200_000_000, 350_000_000, 500_000_000, 650_000_000, 800_000_000]);
        assert_eq!(span_starts(1_000_000_000, true)[0], 125_000_000);
    }

    #[test]
    fn times_parse_to_microseconds() {
        assert_eq!(seconds_to_us("0"), Some(0));
        assert_eq!(seconds_to_us("12.5"), Some(12_500_000));
        assert_eq!(seconds_to_us("0.033367"), Some(33_367));
        assert_eq!(seconds_to_us("-0.5"), Some(-500_000));
        assert_eq!(seconds_to_us("NOPTS"), None);
        assert_eq!(seconds_to_us(""), None);
    }

    #[test]
    fn output_past_its_bounds_is_not_read() {
        let (s, r) = telecined(400);
        let c = read_span(0, &print(0, ntsc, &s, &r));
        assert_eq!(c.frames, SPAN_FRAMES);
    }
}
