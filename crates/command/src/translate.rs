//! The generic translator: a [`PassSpec`] to one ffmpeg command line.
//!
//! It owns the whole command: the fixed prefix (`-nostdin -n`, the log
//! level, the progress report on standard error), exactly one input behind a pinned demuxer (the worker's loopback
//! URL with `-protocol_whitelist http,tcp`, or a mapped source file with
//! `-protocol_whitelist file`; see [`Input`]), every option, the filter
//! and bitstream filter text and its escaping, the scratch names, and
//! standard output as the last output. Only [`crate::Dialect`] shim points
//! vary by release and OS.

use std::collections::HashMap;

use crate::codes::{self, Refusal, no};
use crate::dialect::Dialect;
use crate::menu_text::{AREAS_PER_RUN, MenuTextRun};
use crate::release::ForkLevel;
use crate::spec::*;
use crate::trial::TrialSpec;

/// The segment list and segment file names in the run's scratch folder.
pub const SEGMENT_LIST: &str = "v.csv";
pub const SEGMENT_PATTERN: &str = "v%04d.mkv";
/// ffmpeg's standard output: the side stream.
pub const STDOUT: &str = "pipe:1";
/// The longest the side stream's muxer holds one stream's packets back to
/// interleave them with the others' (µs). A track that has written nothing
/// for longer than this before the end of a stopped side stream has
/// nothing more held back.
pub const SIDE_INTERLEAVE_DELTA_US: u64 = 10_000_000;
/// What logs show instead of the source URL or path.
pub const SHOWN_SOURCE: &str = "<source>";
/// The protocol prefix of a file input.
pub const FILE_PROTOCOL: &str = "file:";

/// Where ffmpeg reads the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input<'a> {
    /// The loopback URL of this pass's route.
    Link(&'a str),
    /// A file on the worker's host, by its absolute path. ffmpeg is given
    /// `file:<path>`: `url_find_protocol` in `libavformat/avio.c` takes the
    /// scheme from the letters before the first `:`, so the explicit
    /// `file:` makes the file protocol open it whatever the path holds (a
    /// `:` after a name that reads like a scheme, a leading `-`, spaces,
    /// quotes), and `file_open` in `libavformat/file.c` strips exactly that
    /// one prefix before opening the rest verbatim. The argument is the
    /// value of `-i`, never part of a filter or option string. The caller
    /// gives a path without NUL.
    File(&'a str),
}

/// What a pass resolves against on the worker.
pub struct PassContext<'a> {
    /// Where ffmpeg reads the source.
    pub input: Input<'a>,
    /// Proven devices: check-in id to what ffmpeg opens.
    pub devices: &'a HashMap<String, String>,
    /// The filters this ffmpeg lists.
    pub filters: Filters<'a>,
    /// The decoders and encoders this ffmpeg lists, by name. A conversion
    /// of a subtitle to SRT needs its decoder and [`SRT_ENCODER`] listed.
    pub decoders: Codecs<'a>,
    pub encoders: Codecs<'a>,
    /// The fix level of this ffmpeg when it is Scryer's own build; None for
    /// a stock build or one not known. Carried cover pictures and HDR
    /// metadata on `hevc_videotoolbox` need a level.
    pub fork: Option<ForkLevel>,
}

/// The decoder or encoder names an ffmpeg build lists (`-decoders`,
/// `-encoders`), as far as the caller knows them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Codecs<'a> {
    /// Not read: nothing that needs a listed codec is written.
    #[default]
    Unknown,
    Listed(&'a [String]),
}

impl Codecs<'_> {
    /// Whether the build is known to list `name`.
    pub fn lists(&self, name: &str) -> bool {
        matches!(self, Codecs::Listed(l) if l.iter().any(|c| c == name))
    }
}

/// The filters an ffmpeg build lists (`-filters`), as far as the caller
/// knows them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Filters<'a> {
    /// Not read: the pass takes the path that needs no device-side
    /// converter, and no filter is refused.
    #[default]
    Unknown,
    /// The names the listing holds. A filter the pass needs that is not
    /// among them refuses the pass with [`codes::FILTER`].
    Listed(&'a [String]),
}

impl Filters<'_> {
    /// Whether the build has `name`; `None` when not known.
    pub fn has(&self, name: &str) -> Option<bool> {
        match self {
            Filters::Unknown => None,
            Filters::Listed(l) => Some(l.iter().any(|f| f == name)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub argv: Vec<String>,
    /// The argv as logs show it: the source is `<source>` and devices
    /// are their ids.
    pub shown: Vec<String>,
    /// Standard output is the side stream.
    pub stdout: bool,
    /// The segment list ffmpeg appends to as it closes each segment, when
    /// the pass writes segments.
    pub segment_list: Option<&'static str>,
    /// The side stream carries the source's attachments, when it has any.
    pub attachments: bool,
    /// For each argument of [`Self::shown`], what of it an Expert
    /// profile's operator wrote, in place of the pass's own.
    pub written: Vec<Written>,
}

/// What of an argument an Expert profile's operator wrote.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Written {
    /// None of it: the pass's own.
    #[default]
    None,
    /// All of it.
    Whole,
    /// These bytes of it: an operator's filter chain inside the pass's.
    Within(std::ops::Range<usize>),
}

#[derive(Default)]
struct Out {
    argv: Vec<String>,
    shown: Vec<String>,
    written: Vec<Written>,
    /// The names of the filters the command uses, in order.
    used: Vec<String>,
}

impl Out {
    /// A filter chain option: `chain` is one filter per item.
    fn chain(&mut self, o: &str, chain: &[String]) {
        for f in chain {
            let name = f.split('=').next().unwrap_or_default();
            if !self.used.iter().any(|u| u == name) {
                self.used.push(name.to_string());
            }
        }
        self.opt(o, chain.join(","));
    }

    fn push(&mut self, a: impl Into<String>) {
        let a = a.into();
        self.shown.push(a.clone());
        self.argv.push(a);
        self.written.push(Written::None);
    }

    /// An argument an Expert profile's operator wrote.
    fn written(&mut self, a: &str) {
        self.push(a);
        *self.written.last_mut().expect("pushed") = Written::Whole;
    }

    fn all<const N: usize>(&mut self, a: [&str; N]) {
        a.into_iter().for_each(|x| self.push(x));
    }

    fn opt(&mut self, o: &str, v: impl Into<String>) {
        self.push(o);
        self.push(v);
    }

    /// An argument logs show as `shown`.
    fn hidden(&mut self, real: &str, shown: &str) {
        self.argv.push(real.into());
        self.shown.push(shown.into());
        self.written.push(Written::None);
    }
}

/// `s.ss` from centiseconds.
fn centis(cs: u32) -> String {
    format!("{}.{:02}", cs / 100, cs % 100)
}

/// `s.ssssss` from microseconds.
fn micros(us: u64) -> String {
    format!("{}.{:06}", us / 1_000_000, us % 1_000_000)
}

/// A bit rate as ffmpeg reads it: `2M`, `160k` or plain bits.
fn bits(b: u32) -> String {
    if b.is_multiple_of(1_000_000) {
        format!("{}M", b / 1_000_000)
    } else if b.is_multiple_of(1000) {
        format!("{}k", b / 1000)
    } else {
        b.to_string()
    }
}

/// `name=key=value:key=value` with each `,` in a value escaped once for the
/// filter list level. The values the translator writes hold no other
/// character ffmpeg's filter syntax treats specially.
/// The Vorbis channel layout libopus takes for a count (ffmpeg's names).
fn opus_layout(channels: u8) -> &'static str {
    match channels {
        1 => "mono",
        2 => "stereo",
        3 => "3.0",
        4 => "quad",
        5 => "5.0",
        6 => "5.1",
        7 => "6.1",
        _ => "7.1",
    }
}

fn filter(name: &str, opts: &[(&str, String)]) -> String {
    let mut s = name.to_string();
    for (i, (k, v)) in opts.iter().enumerate() {
        s.push(if i == 0 { '=' } else { ':' });
        s.push_str(k);
        s.push('=');
        s.push_str(&v.replace(',', "\\,"));
    }
    s
}

/// The most terms [`sum`] writes in a row.
const SUM_TERMS: usize = 8;

/// The sum of `terms` as an ffmpeg expression whose depth grows with the
/// logarithm of their number. ffmpeg nests `a+b+c` a level per term and
/// refuses an expression a hundred levels deep (`MAX_DEPTH` in its
/// `eval.c`), so more than [`SUM_TERMS`] are summed in halves.
fn sum(terms: &[String]) -> String {
    if terms.len() <= SUM_TERMS {
        return terms.join("+");
    }
    let (first, second) = terms.split_at(terms.len() / 2);
    format!("({})+({})", sum(first), sum(second))
}

/// Leaves out a copied track's packets below `t`. A packet the demuxer
/// gives no pts (a Matroska lace after the first, for one) is judged by its
/// dts: `pts` then reads as NOPTS, the most negative number, and
/// `lt(pts,t)` would drop it wherever it lies.
fn copy_drop(t: i64) -> String {
    filter("noise", &[("drop", format!("if(eq(pts,nopts),lt(dts,{t}),lt(pts,{t}))"))])
}

/// The `asetpts` expression that places the first decoded frame after a
/// seek at its true source sample (its end lies on the packet grid, past
/// the key packet the decoder started at) and moves every later frame by
/// the same offset, so gaps in the source stay where they are. The offset
/// is computed on the first frame and held in variable 0.
fn snap(g: &ResumeGrid) -> String {
    let ResumeGrid { spacing: s, frame: f, key_offset: o } = *g;
    format!("st(0,if(eq(N,0),{s}*round((PTS+S-{f}-({o}))/{s})+({o})+{f}-S-PTS,ld(0)))+PTS")
}

/// The longest timestamp gap or overlap, in seconds, an Opus track's
/// resampler leaves as it is. Past it the resampler writes silence into a
/// gap or drops the overlapping samples, so each sample plays at its
/// source time; below it, timestamp rounding (half a Matroska tick, or the
/// decoder's own smoothing) never inserts or drops a sample.
const OPUS_HARD_COMPENSATION_S: &str = "0.02";

fn x265_speed(s: X265Speed) -> &'static str {
    use X265Speed::*;
    match s {
        Ultrafast => "ultrafast",
        Superfast => "superfast",
        Veryfast => "veryfast",
        Faster => "faster",
        Fast => "fast",
        Medium => "medium",
        Slow => "slow",
        Slower => "slower",
        Veryslow => "veryslow",
        Placebo | Unknown => "placebo",
    }
}

fn x265_tune(t: X265Tune) -> &'static str {
    use X265Tune::*;
    match t {
        Psnr | Unknown => "psnr",
        Ssim => "ssim",
        Grain => "grain",
        Fastdecode => "fastdecode",
        Zerolatency => "zerolatency",
        Animation => "animation",
    }
}

fn x264_tune(t: X264Tune) -> &'static str {
    use X264Tune::*;
    match t {
        Film | Unknown => "film",
        Animation => "animation",
        Grain => "grain",
        Stillimage => "stillimage",
        Psnr => "psnr",
        Ssim => "ssim",
        Fastdecode => "fastdecode",
        Zerolatency => "zerolatency",
    }
}

/// SVT-AV1's `tune` numbers.
fn svt_tune(t: SvtAv1Tune) -> u8 {
    match t {
        SvtAv1Tune::VisualQuality | SvtAv1Tune::Unknown => 0,
        SvtAv1Tune::Psnr => 1,
        SvtAv1Tune::Ssim => 2,
        SvtAv1Tune::MsSsim => 4,
        SvtAv1Tune::FilmGrain => 6,
    }
}

fn svt_tuning(params: &mut Vec<String>, t: &SvtAv1Tuning) {
    let mut set = |name: &str, value: String| params.push(format!("{name}={value}"));
    if let Some(d) = t.film_grain_denoise {
        set("film-grain-denoise", u8::from(d).to_string());
    }
    if let Some(s) = t.sharpness {
        set("sharpness", s.to_string());
    }
    if let Some(b) = t.variance_boost {
        set("enable-variance-boost", "1".into());
        if let Some(s) = b.strength {
            set("variance-boost-strength", s.to_string());
        }
        if let Some(o) = b.octile {
            set("variance-octile", o.to_string());
        }
        if let Some(c) = b.curve {
            let n = match c {
                VarianceCurve::Default | VarianceCurve::Unknown => 0,
                VarianceCurve::LowMediumContrast => 1,
                VarianceCurve::Pq => 3,
            };
            set("variance-boost-curve", n.to_string());
        }
    }
    if let Some(q) = t.quant_matrices {
        set("enable-qm", "1".into());
        set("qm-min", q.min.to_string());
        set("qm-max", q.max.to_string());
        if let Some(c) = q.chroma {
            set("chroma-qm-min", c.min.to_string());
            set("chroma-qm-max", c.max.to_string());
        }
    }
    if let Some(a) = t.ac_bias_tenths {
        set("ac-bias", decimal(a.into(), 10, 1));
    }
    if let Some(q) = t.qp_scale_compress_hundredths {
        set("qp-scale-compress-strength", decimal(q.into(), 100, 2));
    }
    if let Some(n) = t.noise_norm {
        set("noise-norm-strength", n.to_string());
    }
    if let Some(s) = t.sharp_tx {
        set("sharp-tx", u8::from(s).to_string());
    }
    if let Some(b) = t.tx_bias {
        let n = match b {
            TxBias::Off | TxBias::Unknown => 0,
            TxBias::Full => 1,
            TxBias::SizeOnly => 2,
            TxBias::InterpolationOnly => 3,
        };
        set("tx-bias", n.to_string());
    }
    if let Some(c) = t.complex_hvs {
        set("complex-hvs", u8::from(c).to_string());
    }
    if t.ten_bit_decisions {
        set("hbd-mds", "1".into());
    }
    if let Some(f) = t.temporal_filter {
        let n = match f {
            TemporalFilter::Off => 0,
            TemporalFilter::On | TemporalFilter::Unknown => 1,
            TemporalFilter::Adaptive => 2,
        };
        set("enable-tf", n.to_string());
    }
    if let Some(s) = t.tf_strength {
        set("tf-strength", s.to_string());
    }
    if let Some(s) = t.kf_tf_strength {
        set("kf-tf-strength", s.to_string());
    }
    if let Some(q) = t.qm_psnr {
        set("enable-qmpsnr", u8::from(q).to_string());
    }
    if let Some(f) = t.noise_adaptive_filtering {
        let n = match f {
            NoiseAdaptiveFiltering::Off => 0,
            NoiseAdaptiveFiltering::CdefAndRestoration => 1,
            NoiseAdaptiveFiltering::Unknown => 2,
            NoiseAdaptiveFiltering::CdefOnly => 3,
            NoiseAdaptiveFiltering::RestorationOnly => 4,
        };
        set("noise-adaptive-filtering", n.to_string());
    }
    if t.cdef_off {
        set("enable-cdef", "0".into());
    }
    if let Some(s) = t.cdef_scaling {
        set("cdef-scaling", s.to_string());
    }
    if t.restoration_off {
        set("enable-restoration", "0".into());
    }
    if let Some(l) = t.luminance_qp_bias {
        set("luminance-qp-bias", l.to_string());
    }
    if t.max_tx_32 {
        set("max-tx-size", "32".into());
    }
    if t.alt_ssim {
        set("alt-ssim-tuning", "1".into());
    }
    if let Some(n) = t.noise {
        set("noise", n.strength.to_string());
        if let Some(c) = n.chroma {
            set("noise-chroma", c.to_string());
        }
        if n.chroma_from_luma {
            set("noise-chroma-from-luma", "1".into());
        }
        if let Some(s) = n.size {
            set("noise-size", s.to_string());
        }
    }
}

fn x265_tuning(params: &mut Vec<String>, t: &X265Tuning) {
    if let Some(p) = t.psy_rd_hundredths {
        params.push(format!("psy-rd={}", decimal(p.into(), 100, 2)));
    }
    if let Some(p) = t.psy_rdoq_hundredths {
        params.push(format!("psy-rdoq={}", decimal(p.into(), 100, 2)));
    }
    if let Some(m) = t.aq_mode {
        let n = match m {
            X265AqMode::Off => 0,
            X265AqMode::Variance => 1,
            X265AqMode::AutoVariance | X265AqMode::Unknown => 2,
            X265AqMode::AutoVarianceDarkBias => 3,
            X265AqMode::AutoVarianceEdge => 4,
        };
        params.push(format!("aq-mode={n}"));
    }
    if let Some(s) = t.aq_strength_hundredths {
        params.push(format!("aq-strength={}", decimal(s.into(), 100, 2)));
    }
    // The comma form: a colon would end the parameter.
    if let Some(d) = t.deblock {
        params.push(format!("deblock={},{}", d.tc, d.beta));
    }
    if let Some(b) = t.bframes {
        params.push(format!("bframes={b}"));
    }
}

/// `n/d` as a decimal with as many places as `d` has zeros (`d` a power of
/// ten).
fn decimal(n: u64, d: u64, places: usize) -> String {
    format!("{}.{:0places$}", n / d, n % d)
}

/// SVT-AV1 reads the mastering display in floats:
/// `G(x,y)B(x,y)R(x,y)WP(x,y)L(max,min)`.
fn svt_mastering(m: &MasteringDisplay) -> String {
    let c = |p: [u16; 2]| format!("({},{})", decimal(p[0] as u64 * 2, 100_000, 5), decimal(p[1] as u64 * 2, 100_000, 5));
    format!(
        "G{}B{}R{}WP{}L({},{})",
        c(m.green),
        c(m.blue),
        c(m.red),
        c(m.white),
        decimal(m.max_luminance as u64, 10_000, 4),
        decimal(m.min_luminance as u64, 10_000, 4)
    )
}

/// x265 reads it in the stream's own integer units, same order.
fn x265_mastering(m: &MasteringDisplay) -> String {
    let c = |p: [u16; 2]| format!("({},{})", p[0], p[1]);
    format!("G{}B{}R{}WP{}L({},{})", c(m.green), c(m.blue), c(m.red), c(m.white), m.max_luminance, m.min_luminance)
}

/// The tone map, on frames in memory after any scale (`vf_zscale.c` and
/// `vf_tonemap.c`). The first `zscale` reads the source's transfer, BT.2020
/// primaries and matrix (stated, so an untagged source maps too) and makes
/// the picture linear with 1.0 at 100 cd/m²; the second converts its
/// primaries to BT.709 in linear light; `tonemap` maps it; the third makes
/// it BT.709 with limited range, encoded with the inverse of BT.1886's
/// EOTF (zimg's display-referred default), so an SDR display shows the
/// light the tone map made. The operator is Möbius with no
/// desaturation: it keeps the picture linear up to 30 cd/m² and compresses
/// only what is brighter, so neither the shadows are lifted nor the mid
/// tones darkened, and bright saturated colours keep their saturation. The
/// peak is stated: once the first `zscale` has changed the transfer, it
/// drops the frames' colour-dependent side data (mastering display,
/// content light, HDR10+, Dolby Vision), and `tonemap` would then assume
/// 1000 cd/m² for every title. `zscale` leaves the stream-wide copies of
/// the mastering display and content light on the graph's links, which
/// ffmpeg hands the encoder (`decoded_side_data`) and the encoders write
/// into the SDR stream, so `sidedata` deletes both (`f_sidedata.c`
/// removes them from the link as well as the frames).
pub(crate) fn tonemap_chain(t: &Tonemap) -> Vec<String> {
    let transfer = match t.source {
        TonemapSource::Hlg => "arib-std-b67",
        // Refused by `PassSpec::validate`.
        TonemapSource::Pq | TonemapSource::DolbyVisionProfile5 | TonemapSource::Unknown => "smpte2084",
    };
    vec![
        filter(
            "zscale",
            &[
                ("transferin", transfer.into()),
                ("primariesin", "bt2020".into()),
                ("matrixin", "bt2020nc".into()),
                ("transfer", "linear".into()),
                ("npl", "100".into()),
            ],
        ),
        formats(&[LINEAR_FORMAT]),
        filter("zscale", &[("primaries", "bt709".into())]),
        filter("tonemap", &[("tonemap", "mobius".into()), ("desat", "0".into()), ("peak", decimal(t.peak().into(), 100, 2))]),
        filter("zscale", &[("transfer", "bt709".into()), ("matrix", "bt709".into()), ("range", "tv".into())]),
        filter("sidedata", &[("mode", "delete".into()), ("type", "MASTERING_DISPLAY_METADATA".into())]),
        filter("sidedata", &[("mode", "delete".into()), ("type", "CONTENT_LIGHT_LEVEL".into())]),
    ]
}

/// The planar float RGB `tonemap` works in.
const LINEAR_FORMAT: &str = "gbrpf32le";

/// What a tone-mapped picture is tagged: its colour is what the tone map
/// made, whatever the pass states.
const TONEMAPPED: Colour = Colour { primaries: Some(Primaries::Bt709), transfer: Some(Transfer::Bt709), matrix: Some(Matrix::Bt709), range: Some(Range::Tv) };

/// The colour description as `setparams` writes it onto the frames: the
/// encoder and the muxer take theirs from the frames, so the bitstream and
/// the container both carry it. Only what the plan states is set; the rest
/// keeps what the decoder gave. Nothing is converted: ffmpeg's output
/// options (`-colorspace`, `-color_range`) would make the graph convert the
/// pixels to them, and `-color_primaries` and `-color_trc` are overwritten
/// by the frames' own values.
fn colour_params(c: &Colour) -> Option<String> {
    let mut opts = vec![];
    if let Some(p) = c.primaries.and_then(|p| match p {
        Primaries::Bt709 => Some("bt709"),
        Primaries::Bt2020 => Some("bt2020"),
        Primaries::Unknown => None,
    }) {
        opts.push(("color_primaries", p.to_string()));
    }
    if let Some(t) = c.transfer.and_then(|t| match t {
        Transfer::Bt709 => Some("bt709"),
        Transfer::Smpte2084 => Some("smpte2084"),
        Transfer::AribStdB67 => Some("arib-std-b67"),
        Transfer::Unknown => None,
    }) {
        opts.push(("color_trc", t.to_string()));
    }
    if let Some(m) = c.matrix.and_then(|m| match m {
        Matrix::Bt709 => Some("bt709"),
        Matrix::Bt2020Nc => Some("bt2020nc"),
        Matrix::Unknown => None,
    }) {
        opts.push(("colorspace", m.to_string()));
    }
    if let Some(r) = c.range.and_then(|r| match r {
        Range::Tv => Some("tv"),
        Range::Pc => Some("pc"),
        Range::Unknown => None,
    }) {
        opts.push(("range", r.to_string()));
    }
    (!opts.is_empty()).then(|| filter("setparams", &opts))
}

/// Windows reserves these device names in any folder, with any extension.
const WINDOWS_DEVICES: &[&str] = &["con", "prn", "aux", "nul", "conin$", "conout$", "clock$"];

/// `NUL`, `con.mkv`, `COM1` and the like: Windows opens the device.
pub fn is_windows_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end().to_ascii_lowercase();
    WINDOWS_DEVICES.contains(&stem.as_str()) || ((stem.starts_with("com") || stem.starts_with("lpt")) && stem.len() == 4 && stem.as_bytes()[3].is_ascii_digit())
}

/// A plain file name in the run's scratch folder.
pub fn check_scratch_name(name: &str) -> Result<(), Refusal> {
    let ok = !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && !name.ends_with('.')
        && !is_windows_device(name)
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok { Ok(()) } else { no(codes::OUTPUT, format!("scratch name {name:?} is not a plain file name")) }
}

/// A trial of Expert arguments ([`crate::trial`]) as one ffmpeg command
/// line in `dialect`'s spelling, writing `output`, a plain file name in the
/// runner's scratch folder. `filters` is what the ffmpeg lists, as for a
/// pass.
pub fn translate_trial(spec: &TrialSpec, dialect: &Dialect, filters: Filters, output: &str) -> Result<Command, Refusal> {
    use crate::trial::{TRIAL_FRAMES, TRIAL_RATE, TRIAL_SECONDS, TRIAL_SIZE};
    check_scratch_name(output)?;
    let video = !spec.video_arguments.is_empty();
    let audio = !spec.audio_arguments.is_empty();
    if !video && !audio {
        return no(codes::BOUNDS, "a trial needs video or audio arguments");
    }
    let encode = if video {
        crate::expert::check(&spec.video_arguments, crate::expert::Side::Video)?;
        let named = crate::expert::video_encoder(&spec.video_arguments).unwrap_or_default();
        let encoder = dialect
            .encoder_by_name(named)
            .ok_or_else(|| Refusal::new(codes::ENCODER, format!("{named} is not an encoder a pass may name")).with_argument(named))?;
        Some(trial_video(encoder, &spec.video_arguments))
    } else {
        None
    };
    if audio {
        crate::expert::check(&spec.audio_arguments, crate::expert::Side::Audio)?;
    }
    let length_us = u64::from(TRIAL_SECONDS) * 1_000_000;
    let mut out = Out { argv: vec![], shown: vec![], written: vec![], used: vec![] };
    out.all(["-nostdin", "-n"]);
    dialect.log_level().iter().for_each(|a| out.push(*a));
    out.all(crate::progress::PROGRESS_ARGS);
    let frames = encode.as_ref().map(|v| frames(v, dialect, filters));
    if let Some(kind) = frames.as_ref().and_then(|f| f.open) {
        out.push("-init_hw_device");
        out.push(format!("{kind}={DEVICE_NAME}"));
        out.opt("-filter_hw_device", DEVICE_NAME);
    }
    if video {
        out.opt("-f", "lavfi");
        out.opt("-i", format!("testsrc2=size={TRIAL_SIZE}:rate={TRIAL_RATE}:duration={TRIAL_SECONDS}"));
    }
    if audio {
        out.opt("-f", "lavfi");
        out.opt("-i", format!("sine=frequency=440:sample_rate=48000:duration={TRIAL_SECONDS}"));
    }
    if let (Some(v), Some(f)) = (&encode, &frames) {
        out.opt("-map", "0:v:0");
        expert_video(&mut out, v, &spec.video_arguments, &f.steps, Some(length_us));
        // After the operator's options: the trial's own bound.
        out.opt("-frames:v", TRIAL_FRAMES.to_string());
    }
    if audio {
        out.opt("-map", if video { "1:a:0" } else { "0:a:0" });
        expert_audio(&mut out, &spec.audio_arguments, Some(length_us));
    }
    out.opt("-f", "matroska");
    out.push(output);
    Ok(Command { argv: out.argv, shown: out.shown, stdout: false, segment_list: None, attachments: false, written: out.written })
}

/// The video encode a trial's pieces are built from: the operator's
/// arguments, on generated frames read in software.
fn trial_video(encoder: VideoEncoder, args: &[String]) -> VideoEncode {
    VideoEncode {
        encoder,
        stream: None,
        stream_id: None,
        decode: Decode::Software,
        rate: None,
        cap: None,
        preset: None,
        tune: None,
        film_grain: None,
        tuning: None,
        key_interval: None,
        colour: None,
        hdr: None,
        bit_depth: BitDepth::Source,
        trim_us: None,
        key_frames_us: Vec::new(),
        cuts_us: Vec::new(),
        first_segment: 0,
        cut_every_us: None,
        crop_even: false,
        scale: None,
        tonemap: None,
        dolby_vision: false,
        dolby_vision_dual_layer: false,
        fields: None,
        expert: Some(args.to_vec()),
    }
}

/// The pass as one ffmpeg command line in `dialect`'s spelling.
pub fn translate(spec: &PassSpec, dialect: &Dialect, ctx: &PassContext) -> Result<Command, Refusal> {
    spec.validate()?;
    if spec.kind.is_drive() || matches!(spec.kind, PassKind::Stills | PassKind::PreviewClip | PassKind::MenuText | PassKind::TitleBuild) {
        return no(codes::SPEC, "this pass needs a dedicated runner");
    }
    if spec.kind == PassKind::Compare {
        return no(codes::SPEC, "a comparison is two commands; see translate_compare");
    }
    translate_to(spec, dialect, ctx, VideoOut::Segments)
}

/// Where a pass's encoded video goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VideoOut<'a> {
    /// Matroska segments in the run's folder, listed in [`SEGMENT_LIST`].
    Segments,
    /// One MP4 file by this name in the run's folder.
    File(&'a str),
}

/// A comparison's two commands, run one after the other in the pass's
/// folder: the copy of the source's stretch, then its encode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareCommands {
    /// Writes [`crate::compare::COMPARE_SOURCE_FILE`] from the source.
    pub copy: Command,
    /// Writes [`crate::compare::COMPARE_ENCODE_FILE`] from the copy.
    pub encode: Command,
}

/// A [`PassKind::Compare`] pass as two commands. `ctx.input` is the source;
/// `copied` is the absolute path the copy is written to (the pass's folder
/// and [`crate::compare::COMPARE_SOURCE_FILE`]), which the encode reads.
/// Both commands run in the pass's folder and write their file there.
/// `bitstream_filters` is the ffmpeg's listing when it was read: the copy
/// names its Annex B filter unless the listing is known not to have it.
pub fn translate_compare(
    spec: &PassSpec,
    dialect: &Dialect,
    ctx: &PassContext,
    copied: &str,
    bitstream_filters: Option<&[String]>,
) -> Result<CompareCommands, Refusal> {
    spec.validate()?;
    if spec.kind != PassKind::Compare {
        return no(codes::SPEC, "not a comparison");
    }
    let v = spec.video.as_ref().expect("validated");
    let source = spec.source.expect("validated comparison");
    let codec = spec.compare.expect("validated").source_codec;
    let length = spec.length_us.expect("validated");
    let mut out = Out { argv: vec![], shown: vec![], written: vec![], used: vec![] };
    out.all(["-nostdin", "-n"]);
    dialect.log_level().iter().for_each(|a| out.push(*a));
    out.all(crate::progress::PROGRESS_ARGS);
    if source.seek_cs > 0 {
        // On the input, with a copy: from the key frame at or before it.
        out.opt("-ss", centis(source.seek_cs));
    }
    if let Some(p) = source.probe {
        out.opt("-analyzeduration", p.duration_us.to_string());
        out.opt("-probesize", p.bytes.to_string());
    }
    out.opt("-f", source.format.demuxer().expect("validated"));
    source_video(&mut out, source, ctx)?;
    source_input(&mut out, ctx.input);
    out.opt("-map", video_map(v));
    out.all(["-an", "-sn", "-dn", "-c:v", "copy"]);
    // A source may carry its parameter sets only in its packets, which
    // Matroska allows and an MP4 header cannot be written without. Through
    // the Annex B filter the muxer finds them and writes the header.
    let annexb = match codec {
        crate::compare::CompareCodec::Hevc => Some("hevc_mp4toannexb"),
        crate::compare::CompareCodec::H264 => Some("h264_mp4toannexb"),
        _ => None,
    };
    if let Some(name) = annexb.filter(|name| bitstream_filters.is_none_or(|l| l.iter().any(|n| n == name))) {
        out.opt("-bsf:v", name);
    }
    if codec == crate::compare::CompareCodec::Hevc {
        // The tag browsers play HEVC under; the MP4 muxer's own is `hev1`.
        out.opt("-tag:v", "hvc1");
    }
    out.opt("-t", micros(length));
    out.opt("-movflags", "+faststart");
    out.opt("-f", "mp4");
    out.push(crate::compare::COMPARE_SOURCE_FILE);
    let copy = Command { argv: out.argv, shown: out.shown, stdout: false, segment_list: None, attachments: false, written: out.written };
    // The encode reads the copy from its first frame: the same frames the
    // copy shows, with the pass's own video settings. The copy's timeline
    // starts again at zero, so an inverse telecine counts its film frames
    // from there. A film rate moves no picture, only its time, and a
    // comparison is of pictures: the copy's own times stay.
    let fields = match v.fields {
        Some(Fields::FilmRate { .. }) => None,
        Some(Fields::InverseTelecine { .. }) => Some(Fields::InverseTelecine { first_frame_us: 0 }),
        Some(Fields::Measure { .. }) => return no(codes::SPEC, "a comparison's fields are measured before it is translated"),
        other => other,
    };
    let from_copy = PassSpec {
        source: Some(Source { format: SourceFormat::Mov, seek_cs: 0, probe: None, video_codec: None }),
        video: Some(VideoEncode { stream: None, stream_id: None, fields, ..v.clone() }),
        tracks: vec![],
        attachments: false,
        covers: false,
        threads: spec.threads,
        kind: PassKind::Transcode,
        audio_arguments: vec![],
        length_us: spec.length_us,
        disc_read: None,
        title_read: None,
        range_read: None,
        stills: None,
        preview_clip: None,
        menu_text: None,
        compare: None,
    };
    from_copy.validate()?;
    let encode = translate_to(&from_copy, dialect, &PassContext { input: Input::File(copied), ..*ctx }, VideoOut::File(crate::compare::COMPARE_ENCODE_FILE))?;
    Ok(CompareCommands { copy, encode })
}

/// `-i` and its protocol whitelist for `input`.
/// The names a [`PassKind::Stills`] pass writes its sheets under, in the
/// run's folder: sheet `i` is `s<i>.avif` (see [`still_file`]).
pub const STILL_PATTERN: &str = "s%d.avif";
/// The file a [`PassKind::PreviewClip`] pass writes in the run's folder.
pub const PREVIEW_CLIP_FILE: &str = "clip.mp4";

/// Sheet `index` of a [`PassKind::Stills`] pass, as [`STILL_PATTERN`]
/// names it.
pub fn still_file(index: u32) -> String {
    format!("s{index}.avif")
}

/// The filters, encoder and muxers every [`PassKind::Stills`] pass needs:
/// a build that lists them all makes previews. Each still or sheet is an
/// AVIF file: libaom-av1 encodes it as a still picture, and `image2` writes
/// a `.avif` name through the `avif` muxer. A pass of several runs (see
/// [`still_runs`]) keeps each run's frames as uncompressed video in
/// Matroska ([`still_part_file`]) and joins them with `concat`.
pub const STILL_FILTERS: [&str; 4] = ["setpts", "select", "tile", "concat"];
pub const STILL_ENCODER: &str = "libaom-av1";
pub const STILL_MUXERS: [&str; 3] = ["image2", "avif", STILL_PART_MUXER];
/// How a run of a stills pass of several keeps its frames for the last
/// run, which lays them out.
pub const STILL_PART_ENCODER: &str = "rawvideo";
pub const STILL_PART_MUXER: &str = "matroska";
/// The longest gap between two still times that one run decodes through.
/// A longer gap ends the run, and the next one seeks again: a run decodes
/// at most this much between two of its stills, plus its pre-roll
/// ([`STILL_RUN_PREROLL_US`]) and its tail. Stills close together (a
/// chapter's frames a second apart) share a run and its one seek.
pub const STILL_RUN_GAP_US: u64 = 10_000_000;
/// What a run decodes past its last time, so that frame is decoded.
const STILL_RUN_TAIL_US: u64 = 1_000_000;
/// How far before its first time a run of a stills pass seeks. The MPEG-TS
/// demuxer (M2TS too) lands on the first key frame at or after the time it
/// is asked for, up to a key frame interval late; the frames between are
/// never decoded. Seeking this much earlier keeps the first frame at or
/// after each time whenever a key frame lies within it: Blu-ray and
/// broadcast streams put one at least every second or two.
pub const STILL_RUN_PREROLL_US: u64 = 3_000_000;
/// How far [`translate_sample`] reads into its piece at most. A piece may
/// start with sound, or with the end of pictures that cannot be decoded, so
/// its first frame may come later than [`STILL_RUN_TAIL_US`]; the piece is a
/// few seconds long.
pub const STILL_SAMPLE_TAIL_US: u64 = 30_000_000;
/// The pre-roll of a stills run's one retry, after its seek landed past its
/// first time: a key frame interval this long or longer is rare (x264's
/// default longest interval is about 10 s).
pub const STILL_RUN_WIDE_PREROLL_US: u64 = 30_000_000;
/// What a stills run that seeks adds to every frame's time when its first
/// decoded frame lies past its first time ([`STILL_RUN_PREROLL_US`]): the
/// run then keeps that one frame, at or past this time, and its progress
/// says so (`out_time_us`). Far past any time a run reaches otherwise.
pub const STILL_RUN_LATE_US: u64 = 1_000_000_000_000;

/// Whether a stills run whose progress last read `out_time_us` landed past
/// its first time ([`STILL_RUN_LATE_US`]).
pub fn still_run_landed_late(out_time_us: Option<i64>) -> bool {
    out_time_us.and_then(|t| u64::try_from(t).ok()).is_some_and(|t| t >= STILL_RUN_LATE_US)
}

/// The runs a [`PassKind::Stills`] pass of `frames` (rising times) takes:
/// ranges of `frames`, in order, a new one wherever a time lies more than
/// [`STILL_RUN_GAP_US`] after the time before it. At most one per frame.
pub fn still_runs(frames: &[u64]) -> Vec<std::ops::Range<usize>> {
    let mut runs = Vec::new();
    let mut first = 0;
    for i in 1..frames.len() {
        if frames[i].saturating_sub(frames[i - 1]) > STILL_RUN_GAP_US {
            runs.push(first..i);
            first = i;
        }
    }
    if !frames.is_empty() {
        runs.push(first..frames.len());
    }
    runs
}

/// The frames run `index` of a stills pass of several runs keeps, in the
/// run's folder, for the run that lays them out.
pub fn still_part_file(index: usize) -> String {
    format!("p{index}.mkv")
}

/// What a [`PassKind::PreviewClip`] pass encodes and writes with.
pub const CLIP_VIDEO_ENCODER: &str = "libx264";
pub const CLIP_AUDIO_ENCODER: &str = "aac";
pub const CLIP_MUXER: &str = "mp4";

/// A [`PassKind::Stills`] or [`PassKind::PreviewClip`] pass as the ffmpeg
/// command lines that make it, in `dialect`'s spelling, run one after the
/// other in the run's folder: the last writes [`STILL_PATTERN`] or
/// [`PREVIEW_CLIP_FILE`]. `ctx.input` is the source. Refused with
/// [`codes::FILTER`], [`codes::ENCODER`] or [`codes::MUXER`] when a
/// listing the caller read lacks what the pass needs; an unread listing
/// refuses nothing.
///
/// Each run that reads the source seeks it once on the input (`-ss`) and
/// decodes from where the seek lands; a stills run seeks
/// [`STILL_RUN_PREROLL_US`] before its first time, and one whose seek lands
/// past that time says so in its progress ([`still_run_landed_late`]) and
/// has a retry ([`translate_preview_retries`]). A clip is one run. A
/// stills pass of a source a seek cannot place
/// ([`SourceFormat::seeks_by_playback_time`]) is one run from the start.
/// Otherwise it reads the source in [`still_runs`]: one run whose times lie
/// close together writes the stills itself; otherwise each run keeps its
/// frames ([`still_part_file`]) and a last run, which reads only those,
/// lays them out and encodes them. So a pass decodes about
/// [`STILL_RUN_GAP_US`] per still at most, whatever the source's length,
/// and runs at most one more time than it has stills
/// ([`crate::spec::MAX_STILL_FRAMES`]). Within a run, the frame each time
/// takes is the first at or after it, as the source's timestamps say.
pub fn translate_preview(spec: &PassSpec, dialect: &Dialect, ctx: &PassContext, muxers: Option<&[String]>) -> Result<Vec<Command>, Refusal> {
    Ok(preview_steps(spec, dialect, ctx, muxers, Attempt::First)?.into_iter().map(|(c, _)| c).collect())
}

/// Each step of [`translate_preview`] again, for its one retry: a stills
/// run that seeks, with [`STILL_RUN_WIDE_PREROLL_US`] and overwriting what
/// the first try wrote; None for a step that is not retried (a run that
/// does not seek, the layout, a clip). The caller retries a run whose
/// progress says it landed late ([`still_run_landed_late`]); one that lands
/// late again ends the pass with [`crate::faults::INPUT_SEEK_LANDED_LATE`].
pub fn translate_preview_retries(spec: &PassSpec, dialect: &Dialect, ctx: &PassContext, muxers: Option<&[String]>) -> Result<Vec<Option<Command>>, Refusal> {
    Ok(preview_steps(spec, dialect, ctx, muxers, Attempt::Wide)?.into_iter().map(|(c, retried)| retried.then_some(c)).collect())
}

/// The still of a [`PassKind::Stills`] pass whose source is a piece cut out of
/// a clip where its video can be decoded from: one frame, the first the piece
/// gives, written to [`still_file`]`(0)` in the run's folder. The same
/// picture [`translate_preview`] makes; only how far it reads differs, for
/// the piece's own length ends the run ([`STILL_SAMPLE_TAIL_US`]). `spec`
/// asks for one frame, at 0, untiled.
pub fn translate_sample(spec: &PassSpec, dialect: &Dialect, ctx: &PassContext, muxers: Option<&[String]>) -> Result<Command, Refusal> {
    if !spec.stills.as_ref().is_some_and(|s| s.frames == [0] && s.tile.is_none()) {
        return no(codes::SPEC, "a sample is one frame, the first");
    }
    match preview_steps(spec, dialect, ctx, muxers, Attempt::Sample)?.pop() {
        Some((command, _)) => Ok(command),
        None => no(codes::SPEC, "a sample is one run"),
    }
}

/// Which try of a preview's runs [`preview_steps`] writes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Attempt {
    First,
    Wide,
    /// The one run of [`translate_sample`].
    Sample,
}

impl Attempt {
    fn preroll(self) -> u64 {
        match self {
            Self::First | Self::Sample => STILL_RUN_PREROLL_US,
            Self::Wide => STILL_RUN_WIDE_PREROLL_US,
        }
    }

    /// How far past its last time a run reads.
    fn tail(self) -> u64 {
        match self {
            Self::First | Self::Wide => STILL_RUN_TAIL_US,
            Self::Sample => STILL_SAMPLE_TAIL_US,
        }
    }
}

/// A preview's steps for `attempt`, each with whether it is a stills run
/// that seeks on its first try (the runs [`translate_preview_retries`]
/// retries).
fn preview_steps(spec: &PassSpec, dialect: &Dialect, ctx: &PassContext, muxers: Option<&[String]>, attempt: Attempt) -> Result<Vec<(Command, bool)>, Refusal> {
    spec.validate()?;
    let source = spec.source.expect("validated preview");
    let demuxer = source.format.demuxer().ok_or_else(|| Refusal::new(codes::FORMAT, "a source format this worker does not know"))?;
    let (encoders, needed_muxers): (&[&str], &[&str]) = match spec.kind {
        PassKind::Stills => (&[STILL_ENCODER, STILL_PART_ENCODER], &STILL_MUXERS),
        PassKind::PreviewClip => (&[CLIP_VIDEO_ENCODER, CLIP_AUDIO_ENCODER], &[CLIP_MUXER]),
        _ => return no(codes::SPEC, "not a preview"),
    };
    if let Codecs::Listed(_) = ctx.encoders
        && let Some(missing) = encoders.iter().find(|e| !ctx.encoders.lists(e))
    {
        return no(codes::ENCODER, format!("the preview needs the {missing} encoder, which this ffmpeg does not list"));
    }
    if let Some(listed) = muxers
        && let Some(missing) = needed_muxers.iter().find(|m| !listed.iter().any(|n| n == *m))
    {
        return no(codes::MUXER, format!("this ffmpeg has no {missing} muxer, which the preview writes"));
    }
    let head = |out: &mut Out| {
        // A retry writes over its first try's files, in the run's folder.
        out.all(["-nostdin", if attempt == Attempt::Wide { "-y" } else { "-n" }]);
        dialect.log_level().iter().for_each(|a| out.push(*a));
        out.all(crate::progress::PROGRESS_ARGS);
        if let Some(n) = spec.threads {
            out.opt("-filter_threads", n.to_string());
        }
    };
    // The source from `start` for `length`, seeked on the input and
    // decoded: the run's time 0 is the first frame at or after `start`.
    let read = |out: &mut Out, start: u64, length: u64| -> Result<(), Refusal> {
        if start > 0 {
            out.opt("-ss", micros(start));
        }
        out.opt("-t", micros(length));
        out.opt("-f", demuxer);
        if let Some(n) = spec.threads {
            out.opt("-threads", n.to_string());
        }
        source_video(out, source, ctx)?;
        source_input(out, ctx.input);
        // `V`: an attached picture is a video stream too.
        out.opt("-map", "0:V:0");
        Ok(())
    };
    let mut steps = Vec::new();
    if let Some(s) = &spec.stills {
        // A source a seek cannot place is read in one run from its start.
        let seeks = source.format.seeks_by_playback_time();
        let runs = if seeks { still_runs(&s.frames) } else { vec![0..s.frames.len()] };
        let one = runs.len() == 1;
        for (i, run) in runs.iter().enumerate() {
            let times = &s.frames[run.clone()];
            let mut out = Out::default();
            head(&mut out);
            let retried = seeks && times[0] > STILL_RUN_PREROLL_US;
            let from = if seeks { times[0].saturating_sub(attempt.preroll()) } else { 0 };
            read(&mut out, from, times[times.len() - 1] - from + attempt.tail())?;
            out.all(["-an", "-sn", "-dn"]);
            // The first frame at or after each time, once, as the run's
            // times count from where it seeks.
            let picks: Vec<String> = times
                .iter()
                .map(|t| {
                    let at = micros(t - from);
                    format!("gte(t,{at})*not(gte(prev_t,{at}))")
                })
                .collect();
            let mut chain = Vec::new();
            if from > 0 {
                // A seek that landed past the first time moves every frame
                // to STILL_RUN_LATE_US on: the first then takes every time,
                // the run keeps it alone, and its progress shows the move.
                let first = micros(times[0] - from);
                chain.push(filter("setpts", &[("expr", format!("PTS+gt(STARTT,{first})*{}/TB", micros(STILL_RUN_LATE_US)))]));
            }
            chain.push(filter("select", &[("expr", sum(&picks))]));
            chain.extend(s.tonemap.as_ref().map(tonemap_chain).unwrap_or_default());
            // Square pixels at the picture's shape, in full range, which the
            // AVIF records.
            let (w, h) = match s.width {
                Some(w) => (w.to_string(), format!("trunc({w}/dar/2)*2")),
                None => ("trunc(ih*dar/2)*2".to_string(), "ih".to_string()),
            };
            chain.push(filter("scale", &[("w", w), ("h", h), ("out_range", "full".into())]));
            chain.push(formats(&["yuv420p"]));
            if one {
                if s.tile.is_some() {
                    chain.push(tile(s));
                }
                out.chain("-vf", &chain);
                out.all(["-fps_mode", "passthrough"]);
                sheets(&mut out, s);
            } else {
                out.chain("-vf", &chain);
                out.all(["-fps_mode", "passthrough"]);
                out.opt("-frames:v", times.len().to_string());
                out.opt("-c:v", STILL_PART_ENCODER);
                out.opt("-f", STILL_PART_MUXER);
                out.push(still_part_file(i));
            }
            steps.push((out, retried));
        }
        if !one {
            steps.push((layout_out(spec.threads, dialect, s, &(0..runs.len()).collect::<Vec<_>>()), false));
        }
    } else {
        let c = spec.preview_clip.expect("validated preview");
        let mut out = Out::default();
        head(&mut out);
        read(&mut out, c.start, c.length)?;
        out.opt("-map", "0:a:0?");
        out.all(["-sn", "-dn"]);
        let mut chain = c.tonemap.as_ref().map(tonemap_chain).unwrap_or_default();
        let height = crate::spec::PREVIEW_CLIP_HEIGHT;
        chain.push(filter("scale", &[("w", format!("trunc({height}*dar/2)*2")), ("h", height.to_string())]));
        chain.push(formats(&["yuv420p"]));
        out.chain("-vf", &chain);
        out.opt("-c:v", CLIP_VIDEO_ENCODER);
        out.all(["-preset", "veryfast", "-crf", "23"]);
        out.opt("-c:a", CLIP_AUDIO_ENCODER);
        out.all(["-ac", "2", "-b:a", "128k"]);
        out.opt("-movflags", "+faststart");
        out.opt("-f", CLIP_MUXER);
        out.push(PREVIEW_CLIP_FILE);
        steps.push((out, false));
    }
    steps
        .into_iter()
        .map(|(out, retried)| {
            if let Some(missing) = out.used.iter().find(|f| ctx.filters.has(f) == Some(false)) {
                return Err(
                    Refusal::new(codes::FILTER, format!("the preview needs the {missing} filter, which this ffmpeg does not list")).with_filter(missing)
                );
            }
            Ok((Command { argv: out.argv, shown: out.shown, stdout: false, segment_list: None, attachments: false, written: out.written }, retried))
        })
        .collect()
}

/// The last run of a stills pass read in several runs
/// ([`translate_preview`]), for the runs whose parts hold frames: the
/// parts' frames in run order, laid out in sheets and encoded. A run whose
/// times all lie past the source's end keeps no frame, and its part is not
/// a file ffmpeg can open, so the caller leaves it out. `parts` is not
/// empty: a pass whose runs kept nothing found no frame.
pub fn still_layout(spec: &PassSpec, dialect: &Dialect, parts: &[usize]) -> Result<Command, Refusal> {
    let Some(s) = spec.stills.as_ref().filter(|_| spec.kind == PassKind::Stills) else {
        return no(codes::SPEC, "not a stills pass");
    };
    if parts.is_empty() || parts.windows(2).any(|w| w[0] >= w[1]) || parts.iter().any(|p| *p >= still_runs(&s.frames).len()) {
        return no(codes::BOUNDS, "the parts of a stills pass are its runs, rising");
    }
    let out = layout_out(spec.threads, dialect, s, parts);
    Ok(Command { argv: out.argv, shown: out.shown, stdout: false, segment_list: None, attachments: false, written: out.written })
}

fn layout_out(threads: Option<u16>, dialect: &Dialect, s: &crate::spec::Stills, parts: &[usize]) -> Out {
    // Each part is a plain name in the run's own folder; nothing else is
    // read.
    let mut out = Out::default();
    out.all(["-nostdin", "-n"]);
    dialect.log_level().iter().for_each(|a| out.push(*a));
    out.all(crate::progress::PROGRESS_ARGS);
    if let Some(n) = threads {
        out.opt("-filter_threads", n.to_string());
    }
    let mut labels = String::new();
    for (input, part) in parts.iter().enumerate() {
        out.opt("-f", STILL_PART_MUXER);
        out.opt("-protocol_whitelist", "file");
        out.opt("-i", still_part_file(*part));
        labels.push_str(&format!("[{input}:v]"));
    }
    let graph = format!("{labels}{},{}[s]", filter("concat", &[("n", parts.len().to_string()), ("v", "1".into()), ("a", "0".into())]), tile(s));
    out.used.extend(["concat".to_string(), "tile".to_string()]);
    out.opt("-filter_complex", graph);
    out.opt("-map", "[s]");
    out.all(["-fps_mode", "passthrough"]);
    sheets(&mut out, s);
    out
}

/// A stills pass's sheet layout.
fn tile(s: &crate::spec::Stills) -> String {
    let (columns, rows) = s.layout();
    filter("tile", &[("layout", format!("{columns}x{rows}"))])
}

/// The sheets of a stills pass, each one intra frame in its own AVIF file,
/// at a quality near a JPEG's at 3.
///
/// The `avif` muxer writes the file's codec configuration (`av1C`), which a
/// browser needs, from the encoder's global header. ffmpeg asks an encoder
/// for one only when the muxer it opened wants it, and that is `image2`,
/// which does not say so for the `avif` muxer it opens per file: so the
/// command asks. Without it `av1C` is empty and only lenient readers show
/// the picture.
fn sheets(out: &mut Out, s: &crate::spec::Stills) {
    out.opt("-frames:v", s.sheets().to_string());
    out.opt("-c:v", STILL_ENCODER);
    out.all(["-still-picture", "1", "-cpu-used", "6", "-crf", "20"]);
    out.opt("-flags:v", "+global_header");
    out.opt("-f", STILL_MUXERS[0]);
    out.opt("-start_number", "0");
    out.push(STILL_PATTERN);
}

/// Whether a pass first learns which of its streams the source carries
/// ([`translate_presence`]): a remux of an MPEG program stream. A DVD's IFO
/// declares streams the title's bytes need not hold, and ffmpeg's program
/// stream demuxer makes a stream only for what it reads.
pub fn needs_presence(spec: &PassSpec) -> bool {
    spec.kind == PassKind::Remux && spec.source.is_some_and(|s| s.format == SourceFormat::Mpeg)
}

/// The most bytes of ffmpeg's log [`present_streams`] reads.
pub const MAX_PRESENCE_LOG: usize = 256 * 1024;

/// The command that lists the streams ffmpeg finds in a pass's source, read
/// with the pass's own probe limits, demuxer and video codec: ffmpeg opens
/// the input, logs its streams at the `info` level and stops, as it has no
/// output. Read with [`present_streams`]. Only for a pass
/// [`needs_presence`] names.
pub fn translate_presence(spec: &PassSpec, ctx: &PassContext) -> Result<Command, Refusal> {
    spec.validate()?;
    if !needs_presence(spec) {
        return no(codes::SPEC, "only a program stream's remux lists its streams first");
    }
    let source = spec.source.expect("validated");
    let mut out = Out { argv: vec![], shown: vec![], written: vec![], used: vec![] };
    out.all(["-nostdin", "-hide_banner", "-loglevel", "info"]);
    if let Some(p) = source.probe {
        out.opt("-analyzeduration", p.duration_us.to_string());
        out.opt("-probesize", p.bytes.to_string());
    }
    out.opt("-f", source.format.demuxer().expect("validated"));
    source_video(&mut out, source, ctx)?;
    source_input(&mut out, ctx.input);
    Ok(Command { argv: out.argv, shown: out.shown, stdout: false, segment_list: None, attachments: false, written: out.written })
}

/// The filters a field scan ([`translate_field_scan`]) runs.
pub const FIELD_SCAN_FILTERS: [&str; 2] = ["idet", "metadata"];
/// The filters a menu text pass ([`translate_menu_text`]) runs.
pub const MENU_TEXT_FILTERS: [&str; 4] = ["scale", "setpts", "ocr", "metadata"];
/// The filters it also runs to read the areas of a page's frame
/// ([`crate::menu_text::MenuFrame`]).
pub const MENU_FRAME_FILTERS: [&str; 4] = ["bwdif", "trim", "crop", "eq"];
/// The muxer a field scan writes its frames to: nothing is kept.
pub const FIELD_SCAN_MUXER: &str = "null";
/// The encoder a field scan gives the null muxer its frames through:
/// `rawvideo` is in every build and copies the frame, which costs less
/// than the decode.
pub const FIELD_SCAN_ENCODER: &str = "rawvideo";
/// The key each frame is given for its time to be printed under
/// ([`FieldRead::EveryTime`]): `metadata` prints only frames that carry one.
const FRAME_KEY: &str = "scryer.frame";
/// The filters each field treatment runs ([`crate::Fields`]).
pub const DEINTERLACE_FILTERS: [&str; 1] = ["bwdif"];
/// See [`DEINTERLACE_FILTERS`].
pub const INVERSE_TELECINE_FILTERS: [&str; 6] = ["fieldmatch", "yadif", "decimate", "settb", "setpts", "trim"];
/// See [`DEINTERLACE_FILTERS`].
pub const FILM_RATE_FILTERS: [&str; 4] = ["settb", "setpts", "trim", "fps"];

/// What one read of [`translate_field_scan`] takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldRead {
    /// The source's first frame, unseeked, as a pass from the start reads
    /// it: its time is the one an inverse telecine counts from.
    FirstFrame,
    /// [`crate::field_scan::SPAN_FRAMES`] frames from `start_us`.
    Span { start_us: u64 },
    /// The time of every frame of the source, unseeked, for
    /// [`crate::field_scan::FilmTimes`]: a decode of the whole source, with
    /// no `idet`.
    EveryTime,
}

/// The command that reads a pass's video for its fields
/// ([`crate::field_scan`]), as `read` says: frames decoded in software through `idet`, whose verdicts `metadata`
/// prints to standard output; the frames go to the null muxer. Input
/// options and timestamps are the pass's own (`-copyts`), so the first
/// frame's time is the one the pass sees. Read with
/// [`crate::field_scan::read_span`], or for [`FieldRead::EveryTime`], whose
/// frames `idet` does not judge, with [`crate::field_scan::FilmTimes`].
/// Only for a pass that asks to measure.
pub fn translate_field_scan(spec: &PassSpec, ctx: &PassContext, muxers: Option<&[String]>, read: FieldRead) -> Result<Command, Refusal> {
    spec.validate()?;
    let Some(v) = spec.video.as_ref().filter(|v| matches!(v.fields, Some(Fields::Measure { .. }))) else {
        return no(codes::SPEC, "only a pass that measures its fields reads them first");
    };
    let source = spec.source.expect("validated");
    let demuxer = source.format.demuxer().ok_or_else(|| Refusal::new(codes::FORMAT, "a source format this worker does not know"))?;
    if let Some(missing) = FIELD_SCAN_FILTERS.iter().find(|f| ctx.filters.has(f) == Some(false)) {
        return Err(Refusal::new(codes::FILTER, format!("reading the source's fields needs the {missing} filter, which this ffmpeg does not list"))
            .with_filter(missing));
    }
    if muxers.is_some_and(|m| !m.iter().any(|n| n == FIELD_SCAN_MUXER)) {
        return no(codes::MUXER, format!("this ffmpeg has no {FIELD_SCAN_MUXER} muxer, which reading the source's fields writes to"));
    }
    let mut out = Out { argv: vec![], shown: vec![], written: vec![], used: vec![] };
    out.all(["-nostdin", "-hide_banner", "-loglevel", "error"]);
    if let Some(p) = source.probe {
        out.opt("-analyzeduration", p.duration_us.to_string());
        out.opt("-probesize", p.bytes.to_string());
    }
    out.push("-copyts");
    if let FieldRead::Span { start_us } = read {
        out.opt("-ss", micros(start_us));
    }
    out.opt("-f", demuxer);
    source_video(&mut out, source, ctx)?;
    source_input(&mut out, ctx.input);
    out.opt("-map", video_map(v));
    out.all(["-an", "-sn", "-dn", "-fps_mode", "passthrough"]);
    let frames = match read {
        FieldRead::FirstFrame => Some(1),
        FieldRead::Span { .. } => Some(crate::field_scan::SPAN_FRAMES),
        FieldRead::EveryTime => None,
    };
    if let Some(frames) = frames {
        out.opt("-frames:v", frames.to_string());
    }
    // `pipe\:1`: the colon escaped once for the option and once for the
    // filter list.
    const PRINT: &str = "metadata=mode=print:file=pipe\\\\:1";
    match read {
        FieldRead::FirstFrame | FieldRead::Span { .. } => out.chain("-vf", &["idet".to_string(), PRINT.to_string()]),
        FieldRead::EveryTime => out.chain("-vf", &[format!("metadata=mode=add:key={FRAME_KEY}:value=1"), format!("{PRINT}:key={FRAME_KEY}")]),
    }
    // The null muxer takes any encoder's packets.
    out.opt("-c:v", FIELD_SCAN_ENCODER);
    out.opt("-f", FIELD_SCAN_MUXER);
    out.push("-");
    Ok(Command { argv: out.argv, shown: out.shown, stdout: false, segment_list: None, attachments: false, written: out.written })
}

/// The commands that read a [`PassKind::MenuText`] pass's pictures and
/// areas: the reel's frames in one run, then each page frame's areas, at
/// most [`crate::menu_text::AREAS_PER_RUN`] to a run. Each picture is
/// doubled and read as one block of text, printed for
/// [`crate::menu_text::MenuTextRun::read`] under a timestamp that is its
/// place among the pass's texts, with how sure of each word Tesseract is. A
/// block and not a single line: told it
/// holds a line, Tesseract invents letters for an empty picture. The
/// character whitelist is emptied, since the filter's own allows ASCII
/// alone.
///
/// An area is cut from the page's frame, brought to square pixels at about
/// three times a DVD's lines (a disc's lettering is often only 20 lines
/// tall) with its contrast raised, since the words lie on artwork. A frame
/// flagged interlaced is deinterlaced first. The areas of a run are
/// outputs of their own over one decoded frame, so the clip is read once.
///
/// Refused with [`codes::FILTER`], naming the filter, when this ffmpeg
/// lacks one.
pub fn translate_menu_text(spec: &PassSpec, ctx: &PassContext, muxers: Option<&[String]>) -> Result<Vec<MenuTextRun>, Refusal> {
    spec.validate()?;
    let Some(text) = &spec.menu_text else {
        return no(codes::SPEC, "not a menu text pass");
    };
    let frames: &[&str] = if text.frames.is_empty() { &[] } else { &MENU_FRAME_FILTERS };
    if let Some(missing) = MENU_TEXT_FILTERS.iter().chain(frames).find(|f| ctx.filters.has(f) == Some(false)) {
        return Err(
            Refusal::new(codes::FILTER, format!("reading a menu's text needs the {missing} filter, which this ffmpeg does not list")).with_filter(missing)
        );
    }
    if muxers.is_some_and(|m| !m.iter().any(|n| n == FIELD_SCAN_MUXER)) {
        return no(codes::MUXER, format!("this ffmpeg has no {FIELD_SCAN_MUXER} muxer, which reading a menu's text writes to"));
    }
    let start = |source: Source, at: u64| {
        let mut out = Out { argv: vec![], shown: vec![], written: vec![], used: vec![] };
        out.all(["-nostdin", "-hide_banner", "-loglevel", "error"]);
        if at > 0 {
            out.opt("-skip_initial_bytes", at.to_string());
        }
        out.opt("-f", source.format.demuxer().expect("validated"));
        source_video(&mut out, source, ctx)?;
        source_input(&mut out, ctx.input);
        Ok::<_, Refusal>(out)
    };
    let output = |out: &mut Out, frames: u16, mut chain: Vec<String>| {
        out.all(["-map", "0:v:0", "-an", "-sn", "-dn", "-fps_mode", "passthrough"]);
        out.opt("-frames:v", frames.to_string());
        // The colons of `pipe:1` are escaped as in `translate_field_scan`.
        chain.extend([format!("ocr=language={}:whitelist=:psm=6", text.language.tesseract()), "metadata=mode=print:file=pipe\\\\:1".to_string()]);
        out.chain("-vf", &chain);
        out.opt("-c:v", FIELD_SCAN_ENCODER);
        out.opt("-f", FIELD_SCAN_MUXER);
        out.push("-");
    };
    let run = |out: Out, first, count, frame| MenuTextRun {
        command: Command { argv: out.argv, shown: out.shown, stdout: false, segment_list: None, attachments: false, written: out.written },
        first,
        count,
        frame,
    };
    let mut runs = Vec::new();
    if text.pictures > 0 {
        let mut out = start(spec.source.expect("validated"), text.reel_at)?;
        output(&mut out, text.pictures, vec!["scale=w=iw*2:h=ih*2:flags=lanczos".into(), "setpts=N".into()]);
        runs.push(run(out, 0, usize::from(text.pictures), false));
    }
    let mut first = usize::from(text.pictures);
    for frame in &text.frames {
        let (width, height) = (frame.width, frame.height);
        let larger = if height <= 576 { 3 } else { 2 };
        for areas in frame.areas.chunks(AREAS_PER_RUN) {
            let mut out = start(frame.source, frame.at)?;
            for (n, a) in areas.iter().enumerate() {
                output(
                    &mut out,
                    1,
                    vec![
                        "bwdif=mode=send_frame:deint=interlaced".into(),
                        format!("trim=start={}.{:03}", frame.time_ms / 1000, frame.time_ms % 1000),
                        "trim=end_frame=1".into(),
                        format!("crop=w=iw*{}/{width}:h=ih*{}/{height}:x=iw*{}/{width}:y=ih*{}/{height}:exact=1", a.width, a.height, a.x, a.y),
                        format!("scale=w=iw*sar*{larger}:h=ih*{larger}:flags=lanczos"),
                        "eq=contrast=1.6".into(),
                        format!("setpts={}", first + n),
                    ],
                );
            }
            runs.push(run(out, first, areas.len(), true));
            first += areas.len();
        }
    }
    Ok(runs)
}

/// The stream ids of input 0 in the log of [`translate_presence`]'s
/// command, in the order ffmpeg lists them: the `[0x1e0]` of each
/// `Stream #0:N[0x1e0]: ...` line. Only the first [`MAX_PRESENCE_LOG`]
/// bytes are read; a line that does not parse names nothing.
pub fn present_streams(log: &[u8]) -> Vec<u32> {
    let log = &log[..log.len().min(MAX_PRESENCE_LOG)];
    let mut ids = Vec::new();
    for line in log.split(|b| *b == b'\n') {
        let Ok(line) = std::str::from_utf8(line) else {
            continue;
        };
        let Some(rest) = line.trim_start().strip_prefix("Stream #0:") else {
            continue;
        };
        let Some((_, rest)) = rest.split_once("[0x") else {
            continue;
        };
        let Some((hex, _)) = rest.split_once(']') else {
            continue;
        };
        if let Ok(id) = u32::from_str_radix(hex, 16)
            && !ids.contains(&id)
        {
            ids.push(id);
        }
    }
    ids
}

/// `spec` with the tracks named by an id that `present` does not hold left
/// out, and the ids of the tracks kept, in spec order: what the pass
/// carries.
pub fn keep_present(spec: &PassSpec, present: &[u32]) -> (PassSpec, Vec<u32>) {
    let mut kept = spec.clone();
    kept.tracks.retain(|t| t.stream_id().is_none_or(|id| present.contains(&id)));
    let carried = kept.tracks.iter().filter_map(SideTrack::stream_id).collect();
    (kept, carried)
}

/// `-c:v` of a program stream source that names its video codec, which
/// must be among the listed decoders: forcing it is what lets ffmpeg read
/// the video without probing it.
fn source_video(out: &mut Out, source: Source, ctx: &PassContext) -> Result<(), Refusal> {
    let Some(codec) = source.video_codec else {
        return Ok(());
    };
    let name = codec.decoder().expect("validated");
    if !ctx.decoders.lists(name) {
        let known = if ctx.decoders == Codecs::Unknown { "whose listing was not read" } else { "which this ffmpeg does not list" };
        return no(codes::VIDEO_DECODER, format!("reading the program stream's video needs the {name} decoder, {known}"));
    }
    out.opt("-c:v", name);
    Ok(())
}

fn source_input(out: &mut Out, input: Input) {
    match input {
        Input::Link(url) => {
            out.opt("-protocol_whitelist", "http,tcp");
            out.push("-i");
            out.hidden(url, SHOWN_SOURCE);
        }
        Input::File(path) => {
            out.opt("-protocol_whitelist", "file");
            out.push("-i");
            out.hidden(&format!("{FILE_PROTOCOL}{path}"), SHOWN_SOURCE);
        }
    }
}

/// The `-map` of a pass's video. `V`, not `v`: an attached picture (cover
/// art) is a video stream too.
fn video_map(v: &VideoEncode) -> String {
    match (v.stream_id, v.stream) {
        (Some(id), _) => format!("0:i:{id}"),
        (None, Some(s)) => format!("0:{s}"),
        (None, None) => "0:V:0".to_string(),
    }
}

/// [`translate`] of a validated pass, its video going to `to`.
fn translate_to(spec: &PassSpec, dialect: &Dialect, ctx: &PassContext, to: VideoOut) -> Result<Command, Refusal> {
    let source = spec.source.expect("validated file pass");
    if spec.video.as_ref().is_some_and(|v| matches!(v.fields, Some(Fields::Measure { .. }))) {
        // The worker reads the samples and names the treatment first.
        return no(codes::SPEC, "a pass that measures its fields is translated with the treatment they show");
    }
    if spec.covers && !ForkLevel::COVER_ATTACHMENTS.reached_by(ctx.fork) {
        // A stock ffmpeg writes a copied cover as a one-frame video track.
        return no(codes::FFMPEG_BUILD, format!("carrying cover pictures needs Scryer's ffmpeg at fix level {}", ForkLevel::COVER_ATTACHMENTS));
    }
    if spec.video.as_ref().is_some_and(|v| v.encoder == VideoEncoder::HevcVideotoolbox && v.hdr.is_some()) && !ForkLevel::VIDEOTOOLBOX_HDR.reached_by(ctx.fork)
    {
        return no(codes::FFMPEG_BUILD, format!("HDR metadata on hevc_videotoolbox needs Scryer's ffmpeg at fix level {}", ForkLevel::VIDEOTOOLBOX_HDR));
    }
    if spec.video.as_ref().is_some_and(|v| v.dolby_vision_dual_layer) && !ForkLevel::DOLBY_VISION_SINGLE_LAYER.reached_by(ctx.fork) {
        // Below it the RPUs ask for an enhancement layer the encode lacks.
        return no(
            codes::FFMPEG_BUILD,
            format!("Dolby Vision from a dual-layer source needs Scryer's ffmpeg at fix level {}", ForkLevel::DOLBY_VISION_SINGLE_LAYER),
        );
    }
    if spec.tracks.iter().any(|t| matches!(t, SideTrack::Lpcm { .. })) && !ForkLevel::LPCM_TO_FLAC.reached_by(ctx.fork) {
        return no(codes::FFMPEG_BUILD, format!("converting LPCM to FLAC needs Scryer's ffmpeg at fix level {}", ForkLevel::LPCM_TO_FLAC));
    }
    let mut out = Out { argv: vec![], shown: vec![], written: vec![], used: vec![] };
    out.all(["-nostdin", "-n"]);
    dialect.log_level().iter().for_each(|a| out.push(*a));
    out.all(crate::progress::PROGRESS_ARGS);
    if let Some(n) = spec.threads {
        out.opt("-filter_threads", n.to_string());
    }
    out.all(["-copyts", "-noaccurate_seek"]);
    if source.seek_cs > 0 {
        out.opt("-ss", centis(source.seek_cs));
    }
    let encoder = match &spec.video {
        Some(v) => Some(dialect.encoder_name(v.encoder).ok_or_else(|| Refusal::new(codes::ENCODER, "an encoder this worker's ffmpeg has no name for"))?),
        None => None,
    };
    if let (Some(args), Some(name)) = (spec.video.as_ref().and_then(|v| v.expert.as_ref()), encoder) {
        let named = crate::expert::video_encoder(args).unwrap_or_default();
        if named != name {
            return Err(
                Refusal::new(codes::EXPERT_ARGUMENTS, format!("the video arguments name {named}, and the pass encodes with {name}")).with_argument(named)
            );
        }
    }
    let frames = spec.video.as_ref().map(|v| {
        let mut f = frames(v, dialect, ctx.filters);
        // Last, on the frames the encoder takes. A build without the
        // filter gets no colour step: the frames keep the decoder's
        // description, which is the source's wherever ffmpeg reads it as
        // the plan does.
        if ctx.filters.has("setparams") != Some(false) {
            let colour = if v.tonemap.is_some() { Some(&TONEMAPPED) } else { v.colour.as_ref() };
            f.steps.extend(colour.and_then(colour_params));
        }
        f
    });
    if let (Some(v), Some(f)) = (&spec.video, &frames) {
        let accel = match &v.decode {
            Decode::Hardware { device } => {
                let family = v.encoder.family().ok_or_else(|| Refusal::new(codes::ENCODER_PARAMS, "hardware decode needs a hardware encoder"))?;
                let accel = dialect
                    .hwaccel(family)
                    .ok_or_else(|| Refusal::new(codes::HWACCEL, format!("no {family:?} decode path in this worker's ffmpeg on this OS")))?;
                let device = match device {
                    Some(id) => Some((
                        id.as_str(),
                        ctx.devices.get(id).ok_or_else(|| Refusal::new(codes::DEVICE, format!("device {id:?} is not one this worker proved")))?.as_str(),
                    )),
                    None => None,
                };
                Some((accel, device))
            }
            _ => None,
        };
        let decode_device = accel.and_then(|(_, d)| d);
        if let Some(kind) = f.open {
            // One device for decode, filters and encoder: the decoder's
            // when it has one.
            out.push("-init_hw_device");
            match decode_device {
                Some((id, path)) => out.hidden(&format!("{kind}={DEVICE_NAME}:{path}"), &format!("{kind}={DEVICE_NAME}:{id}")),
                None => out.push(format!("{kind}={DEVICE_NAME}")),
            }
            out.opt("-filter_hw_device", DEVICE_NAME);
        }
        if let Some((accel, _)) = accel {
            out.opt("-hwaccel", accel.name);
            if f.open.is_some() {
                out.opt("-hwaccel_device", DEVICE_NAME);
            } else if let Some((id, path)) = decode_device {
                out.push("-hwaccel_device");
                out.hidden(path, id);
            }
            if !f.download {
                out.opt("-hwaccel_output_format", accel.output_format);
            }
        }
    }
    if spec.video.is_some() {
        // Keep the stored orientation and carry the display matrix to the
        // output. ffmpeg would otherwise turn the picture in software
        // frames only: hardware frames on the device keep it and the
        // matrix, so segments of one title would differ in shape by the
        // decode path of the pass that made them.
        out.push("-noautorotate");
    }
    if let Some(p) = source.probe {
        out.opt("-analyzeduration", p.duration_us.to_string());
        out.opt("-probesize", p.bytes.to_string());
    }
    if let Some(n) = spec.threads {
        // An input option: the decoders' threads.
        out.opt("-threads", n.to_string());
    }
    if spec.kind == PassKind::Remux {
        // A remux reads a byte range of a disc clip, so the PES cut by
        // either end of the range is routinely partial. The demuxer marks
        // the one it can measure (a PES whose length does not match) as
        // corrupt, and the partial PES at the start never reaches it.
        // Dropping corrupt packets leaves the cut edges out, and any
        // dropped packet inside the item's window shows to the join as a
        // missing frame, which it refuses. With them gone, any decode
        // error is real lost audio (LPCM is the one stream a remux
        // decodes): a rate of 0 fails the pass at the first one, where
        // ffmpeg otherwise drops the frame and exits 0. `-xerror` is not
        // used: it also stops on the corrupt edge packets and on the
        // muxer's timestamp warnings. A program stream (a DVD's video
        // objects) stamps a PES only where a picture starts in it, and its
        // B-pictures carry no PTS at all; the Matroska muxer refuses a
        // packet without one, so the demuxer fills them in from the DTS.
        if source.format == SourceFormat::Mpeg {
            out.opt("-fflags", "+discardcorrupt+genpts");
        } else {
            out.opt("-fflags", "+discardcorrupt");
        }
        out.opt("-max_error_rate", "0");
    }
    // Pin the demuxer: ffmpeg must not probe the source into another one.
    let demuxer = source.format.demuxer().expect("validated");
    out.opt("-f", demuxer);
    source_video(&mut out, source, ctx)?;
    source_input(&mut out, ctx.input);
    let mut segment_list = None;
    if let (Some(v), Some(name), Some(f)) = (&spec.video, encoder, &frames) {
        video(&mut out, v, name, &f.steps, dialect, spec.threads, spec.length_us, to);
        segment_list = (to == VideoOut::Segments).then_some(SEGMENT_LIST);
    }
    for t in &spec.tracks {
        if let SideTrack::Copy { subtitle: Some(Subtitle { codec, action: SubtitleAction::Srt }), .. } = t {
            let stream = t.source_stream().unwrap_or_default();
            let decoder = codec.text_decoder().expect("validated");
            for (listing, name, what) in [(ctx.decoders, decoder, "decoder"), (ctx.encoders, SRT_ENCODER, "encoder")] {
                if !listing.lists(name) {
                    let known = if listing == Codecs::Unknown { "whose listing was not read" } else { "which this ffmpeg does not list" };
                    return Err(
                        Refusal::new(codes::SUBTITLE, format!("converting {codec:?} subtitles to SRT needs the {name} {what}, {known}")).with_stream(stream)
                    );
                }
            }
        }
        if let SideTrack::Lpcm { stream_id, .. } = t {
            for (listing, name, what) in [(ctx.decoders, lpcm_decoder(source.format), "decoder"), (ctx.encoders, FLAC_ENCODER, "encoder")] {
                if !listing.lists(name) {
                    let known = if listing == Codecs::Unknown { "whose listing was not read" } else { "which this ffmpeg does not list" };
                    return Err(Refusal::new(codes::AUDIO_CODEC, format!("converting LPCM to FLAC needs the {name} {what}, {known}")).with_stream(*stream_id));
                }
            }
        }
    }
    let stdout = !spec.tracks.is_empty();
    if stdout {
        side(&mut out, spec);
    }
    if let Some(missing) = out.used.iter().find(|f| ctx.filters.has(f) == Some(false)) {
        return Err(Refusal::new(codes::FILTER, format!("the pass needs the {missing} filter, which this ffmpeg does not list")).with_filter(missing));
    }
    Ok(Command { argv: out.argv, shown: out.shown, stdout, segment_list, attachments: stdout && (spec.attachments || spec.covers), written: out.written })
}

/// The name of the device a pass opens itself (`-init_hw_device`).
pub const DEVICE_NAME: &str = "tx";

/// The 10-bit semi-planar 4:2:0 format every hardware family encodes from.
const P010: &str = "p010le";
/// Its 8-bit counterpart.
const NV12: &str = "nv12";
/// What a software encoder is handed at each depth: planar 4:2:0, whatever
/// the source's chroma, so the output plays everywhere. At the source's
/// depth ffmpeg's negotiation picks the one closer to the source.
const SOFTWARE_TEN: &[&str] = &["yuv420p10le"];
const SOFTWARE_EIGHT: &[&str] = &["yuv420p"];
const SOFTWARE_SOURCE: &[&str] = &["yuv420p", "yuv420p10le"];

/// How the decoded frames reach the encoder.
struct Frames {
    /// Open a device of this type as [`DEVICE_NAME`] for the filters'
    /// upload (and the decoder, when it decodes in hardware).
    open: Option<&'static str>,
    /// The hardware decoder hands its frames over in memory (no
    /// `-hwaccel_output_format`).
    download: bool,
    /// Filter steps after the trim.
    steps: Vec<String>,
}

/// `format=pix_fmts=a|b`: the frames are converted to the first of the
/// formats the next step takes that is closest to what comes in.
fn formats(list: &[&str]) -> String {
    filter("format", &[("pix_fmts", list.join("|"))])
}

/// The frame path of a pass's video at its bit depth. Software encoders
/// convert in memory. A hardware family converts on its device where it
/// can; where it cannot, its decoder hands the frames over in memory, they
/// are converted there and uploaded again (by `hwupload`, or by the encoder
/// itself where it takes frames in memory). VAAPI and Vulkan encoders take
/// only frames on their device, so a pass decoding in software uploads to
/// them at any depth. [`PassSpec::validate`] has refused 8 bits for every
/// hardware encoder but H.264's and a tone map's, and a depth this build
/// does not know.
///
/// H.264 is given 8-bit frames whatever the source's depth. A tone map
/// runs in memory, so a hardware decoder hands its frames over and they are
/// uploaded again after it; its picture is 8 bits unless the pass asks for
/// ten.
///
/// A family's device-side converter is used only when `filters` lists it;
/// otherwise (or when the listing is not known) the frames take the path
/// through memory, which needs only `format` and, for families whose
/// encoder takes device frames only, `hwupload`.
fn frames(v: &VideoEncode, dialect: &Dialect, filters: Filters) -> Frames {
    let plain = Frames { open: None, download: false, steps: vec![] };
    // Frames of a known depth: H.264's and a tone map's are 8 bits
    // unless ten is asked for (validation refuses ten for H.264).
    let eight = v.encoder.codec() == Some(Codec::H264) || v.tonemap.is_some();
    let Some(family) = v.encoder.family() else {
        if v.expert.is_some() {
            // The operator's arguments choose the software encoder's
            // format (`-pix_fmt`).
            return plain;
        }
        return match v.bit_depth {
            BitDepth::Ten => Frames { steps: vec![formats(SOFTWARE_TEN)], ..plain },
            BitDepth::Eight => Frames { steps: vec![formats(SOFTWARE_EIGHT)], ..plain },
            BitDepth::Source if eight => Frames { steps: vec![formats(SOFTWARE_EIGHT)], ..plain },
            BitDepth::Source => Frames { steps: vec![formats(SOFTWARE_SOURCE)], ..plain },
            BitDepth::Unknown => plain,
        };
    };
    let ten = v.bit_depth == BitDepth::Ten;
    let to = if ten { P010 } else { NV12 };
    let upload = dialect.upload_device(family);
    let in_memory = |steps: &mut Vec<String>| steps.extend(upload.map(|_| "hwupload".to_string()));
    if v.tonemap.is_some() {
        let mut steps = vec![formats(&[to])];
        in_memory(&mut steps);
        return Frames { open: upload, download: matches!(v.decode, Decode::Hardware { .. }), steps };
    }
    match (&v.decode, upload) {
        (Decode::Hardware { .. }, _) if !ten && !eight => plain,
        (Decode::Hardware { .. }, _) => match dialect.device_format(family).filter(|f| filters.has(f) == Some(true)) {
            Some(on_device) => Frames { steps: vec![filter(on_device, &[("format", to.into())])], ..plain },
            None => {
                let mut steps = vec![formats(&[to])];
                in_memory(&mut steps);
                Frames { open: upload, download: true, steps }
            }
        },
        (_, Some(kind)) => {
            let list: &[&str] = if ten {
                &[P010]
            } else if eight {
                &[NV12]
            } else {
                &[NV12, P010]
            };
            Frames { open: Some(kind), steps: vec![formats(list), "hwupload".into()], ..plain }
        }
        (_, None) if ten || eight => Frames { steps: vec![formats(&[to])], ..plain },
        (_, None) => plain,
    }
}

#[allow(clippy::too_many_arguments)]
fn video(out: &mut Out, v: &VideoEncode, name: &str, steps: &[String], dialect: &Dialect, threads: Option<u16>, length_us: Option<u64>, to: VideoOut) {
    out.opt("-map", video_map(v));
    // Frames keep their timestamps, in the demuxer's time base: the default,
    // `1/frame rate`, rounds a mixed-rate or late-starting source's frames
    // onto one tick. Encoders still read the frame rate for rate control.
    out.all(["-an", "-sn", "-dn", "-fps_mode", "passthrough", "-enc_time_base:v", "demux"]);
    if let Some(args) = &v.expert {
        expert_video(out, v, args, steps, length_us);
        video_output(out, v, dialect, to);
        return;
    }
    let mut chain = field_chain(v);
    if v.crop_even {
        // Before the format conversion, on the decoded picture: the last
        // row or column goes, nothing is resampled and the pixel aspect
        // ratio stays; a no-op where both sides are already even.
        chain.push(filter("crop", &[("w", "floor(iw/2)*2".into()), ("h", "floor(ih/2)*2".into()), ("x", "0".into()), ("y", "0".into())]));
    }
    if let Some(Scale { width, height }) = v.scale {
        // On the decoded picture, before the format conversion and any
        // upload: only the size changes, the colour tags stay.
        chain.push(filter("scale", &[("w", width.to_string()), ("h", height.to_string()), ("flags", "lanczos".into())]));
    }
    if let Some(t) = &v.tonemap {
        // After the scale: a downscale leaves the tone map fewer pixels.
        chain.extend(tonemap_chain(t));
    }
    chain.extend_from_slice(steps);
    if !chain.is_empty() {
        out.chain("-vf", &chain);
    }
    out.opt("-c:v", name);
    match v.preset {
        Some(Preset::SvtAv1 { level }) => out.opt("-preset", level.to_string()),
        Some(Preset::Aom { cpu_used }) => out.opt("-cpu-used", cpu_used.to_string()),
        Some(Preset::X265 { speed }) => out.opt("-preset", x265_speed(speed)),
        Some(Preset::Nvenc { level }) => out.opt("-preset", format!("p{level}")),
        Some(Preset::X264 { speed }) => out.opt("-preset", x265_speed(speed)),
        Some(Preset::Unknown) | None => {}
    }
    match v.rate {
        Some(RateControl::Crf { value }) => out.opt("-crf", value.to_string()),
        Some(RateControl::Cq { value }) => out.opt("-cq", value.to_string()),
        Some(RateControl::Quality { value }) => quality(out, v.encoder, value),
        Some(RateControl::Bitrate { bits_per_second }) => out.opt("-b:v", bits(bits_per_second)),
        Some(RateControl::Unknown) | None => {}
    }
    if let Some(cap) = v.cap {
        // libaom reads its target rate as the ceiling in constrained
        // quality mode; the others take ffmpeg's maximum rate (x265 as its
        // VBV, SVT-AV1 as a capped CRF).
        let rate = if v.encoder == VideoEncoder::Aom { "-b:v" } else { "-maxrate" };
        out.opt(rate, format!("{}k", cap.max_kbps));
        if let Some(b) = cap.buffer_kbits {
            out.opt("-bufsize", format!("{b}k"));
        }
    }
    match v.tune {
        Some(Tune::X265 { tune }) => out.opt("-tune", x265_tune(tune)),
        Some(Tune::X264 { tune }) => out.opt("-tune", x264_tune(tune)),
        _ => {}
    }
    if v.encoder.codec() == Some(Codec::H264) {
        // Every H.264 encoder names it `high`; without it some pick Main
        // or Baseline, and none picks High 10.
        out.opt("-profile:v", "high");
    }
    if let Some(g) = v.key_interval {
        out.opt("-g", g.to_string());
    }
    let mut params = vec![];
    let hdr = v.hdr.unwrap_or_default();
    match v.encoder {
        VideoEncoder::SvtAv1 => {
            if let Some(n) = threads {
                params.push(format!("lp={}", svt_level_of_parallelism(n)));
            }
            if let Some(Tune::SvtAv1 { metric }) = v.tune {
                params.push(format!("tune={}", svt_tune(metric)));
            }
            if let Some(g) = v.film_grain {
                params.push(format!("film-grain={g}"));
            }
            if let Some(Tuning::SvtAv1(t)) = &v.tuning {
                svt_tuning(&mut params, t);
            }
            if let Some(m) = &hdr.mastering {
                params.push(format!("mastering-display={}", svt_mastering(m)));
            }
            if let Some(c) = hdr.content_light {
                params.push(format!("content-light={},{}", c.max_cll, c.max_fall));
            }
            if !params.is_empty() {
                out.opt("-svtav1-params", params.join(":"));
            }
        }
        VideoEncoder::X265 => {
            // ffmpeg's wrapper would take `-threads` as the frame thread
            // count; the pool is the bound, and the frame threads follow
            // x265's own rule for that many cores.
            if let Some(n) = threads {
                params.push(format!("pools={n}"));
                params.push(format!("frame-threads={}", x265_frame_threads(n)));
            }
            if let Some(Tuning::X265(t)) = &v.tuning {
                x265_tuning(&mut params, t);
            }
            if let Some(m) = &hdr.mastering {
                params.push(format!("master-display={}", x265_mastering(m)));
            }
            if let Some(c) = hdr.content_light {
                params.push(format!("max-cll={},{}", c.max_cll, c.max_fall));
            }
            if !params.is_empty() {
                out.opt("-x265-params", params.join(":"));
            }
        }
        VideoEncoder::Aom | VideoEncoder::X264 => {
            if let Some(n) = threads {
                out.opt("-threads", n.to_string());
            }
        }
        VideoEncoder::HevcNvenc | VideoEncoder::Av1Nvenc | VideoEncoder::H264Nvenc => {
            out.all(NVENC_QUALITY);
        }
        _ => {}
    }
    if v.dolby_vision {
        // On, not ffmpeg's automatic choice: a picture the encoder cannot
        // signal stops the pass instead of being written without it.
        out.opt("-dolbyvision", "1");
    }
    video_output(out, v, dialect, to);
}

/// The video's output: segments, or one MP4 file.
fn video_output(out: &mut Out, v: &VideoEncode, dialect: &Dialect, to: VideoOut) {
    match to {
        VideoOut::Segments => segment_output(out, v, dialect),
        VideoOut::File(name) => {
            if v.encoder.codec() == Some(Codec::Hevc) {
                // The tag browsers play HEVC under; the MP4 muxer's own is
                // `hev1`.
                out.opt("-tag:v", "hvc1");
            }
            out.opt("-movflags", "+faststart");
            out.opt("-f", "mp4");
            out.push(name);
        }
    }
}

/// The time base film frames are timed in: one (1001/24000 s) is
/// [`FILM_FRAME_TICKS`] of it, so every output time is exact.
const FILM_TIME_BASE: &str = "1/240000";
const FILM_FRAME_TICKS: u64 = 10_010;
/// Film's frame rate, as the `fps` filter takes it.
const FILM_RATE: &str = "24000/1001";

/// A time in [`FILM_TIME_BASE`], rounded.
fn film_ticks(us: u64) -> u128 {
    (us as u128 * 6 + 12) / 25
}

/// The start of the chain: the field treatment, then the pass's trim.
///
/// - Without one, the trim alone.
/// - Deinterlace: `bwdif` makes a frame of each field (`send_field`) of
///   every frame (`deint=all`; a frame's interlaced flag is not trusted),
///   the field order from each frame (`parity=auto`). The trim comes after
///   it, so the first frame kept had its real neighbours (`bwdif` makes the
///   first frame it sees from that frame alone, and a pass seeks before its
///   trim); `bwdif` keeps the
///   source's timeline (a second field at the mean of its frame's time and
///   the next one's), so the trim's time is the pass's.
/// - Inverse telecine: `fieldmatch` (every frame checked for combing,
///   `combmatch=full`) weaves fields into film frames and flags any it
///   cannot; `yadif` deinterlaces only those (`deint=interlaced`); and
///   `decimate` drops the repeated frame of each five: the chain
///   `doc/filters.texi` gives for `fieldmatch`. Not `bwdif`: it deinterlaces
///   the first flagged frame it meets from that field alone and every later
///   one from its neighbours (`vf_bwdif.c`, `filter_slice`, the
///   `YADIF_FIELD_END` state), and flagged frames are rare here, so a run
///   that starts part way would make a frame the run from the start makes
///   otherwise. `yadif` keeps no such state. The decimator's own output times
///   are counted from the first frame it sees, so they are replaced: output
///   frame `n` is at the source's first frame plus `n` film frames
///   ([`crate::Fields::InverseTelecine`]). A run that starts part way first
///   keeps frames from the cycle before the trim's ([`telecine_resume`]),
///   counts its output frames on from that cycle's first, and trims at the
///   end.
/// - Film rate, for a soft telecine: the decoder already gives the film
///   frames, 2 and 3 fields apart. Each goes to the nearest film frame time
///   counted from the source's first frame, which depends on its own time
///   alone, so a run that starts part way gives it the same one. The trim
///   follows, on those times. The rate is then stated by `fps`: `-r` is
///   refused beside `-fps_mode passthrough`, and `setpts` alone leaves the
///   source's 30000/1001 on the stream. `fps` counts slots from zero and
///   fills one with no frame, so it is given each frame on the slot after
///   the last, counted from the first kept (the check that chose the
///   treatment found every slot with its one frame), and the first frame's
///   time is put back after it. That count also gives `fps` its end: a last
///   frame shown for longer is not repeated.
///
/// A pass that names no treatment and does not ask to measure, or whose
/// measure did not ask for the film rate, keeps a soft telecine's own times
/// and its 30000/1001.
fn field_chain(v: &VideoEncode) -> Vec<String> {
    let trim = |t: u64| filter("trim", &[("start", micros(t))]);
    match v.fields {
        None | Some(Fields::Measure { .. } | Fields::Unknown) => v.trim_us.map(trim).into_iter().collect(),
        Some(Fields::Deinterlace) => {
            let mut chain = vec![filter("bwdif", &[("mode", "send_field".into()), ("parity", "auto".into()), ("deint", "all".into())])];
            chain.extend(v.trim_us.map(trim));
            chain
        }
        Some(Fields::InverseTelecine { first_frame_us }) => {
            let resume = v.trim_us.and_then(|t| telecine_resume(first_frame_us, t));
            let mut chain: Vec<String> = resume.map(|r| trim(r.read_from_us)).into_iter().collect();
            chain.push(filter("fieldmatch", &[("order", "auto".into()), ("combmatch", "full".into())]));
            chain.push(filter("yadif", &[("mode", "send_frame".into()), ("parity", "auto".into()), ("deint", "interlaced".into())]));
            chain.push("decimate".to_string());
            chain.push(filter("settb", &[("expr", FILM_TIME_BASE.into())]));
            let first = film_ticks(first_frame_us);
            let from = resume.map_or(0, |r| r.output_frame);
            chain.push(filter("setpts", &[("expr", format!("{first}+(N+{from})*{FILM_FRAME_TICKS}"))]));
            chain.extend(v.trim_us.map(trim));
            chain
        }
        Some(Fields::FilmRate { first_frame_us }) => {
            let first = film_ticks(first_frame_us);
            let base = || filter("settb", &[("expr", FILM_TIME_BASE.into())]);
            let times = |expr: String| filter("setpts", &[("expr", expr)]);
            let mut chain = vec![base(), times(format!("{first}+round((PTS-{first})/{FILM_FRAME_TICKS})*{FILM_FRAME_TICKS}"))];
            chain.extend(v.trim_us.map(trim));
            chain.push(times(format!("if(N,PREV_OUTPTS+{FILM_FRAME_TICKS},PTS-{first})")));
            chain.push(filter("fps", &[("fps", FILM_RATE.into())]));
            chain.push(base());
            chain.push(times(format!("PTS+{first}")));
            chain
        }
    }
}

/// An Expert video: the pass's trim, the operator's filter chain and the
/// upload to the encoder's device in one `-vf`, then the operator's other
/// options, which name the encoder. The pass's key frames and segments come
/// after them, so the operator's options cannot move a cut.
fn expert_video(out: &mut Out, v: &VideoEncode, args: &[String], steps: &[String], length_us: Option<u64>) {
    let (written, rest) = crate::expert::video_filter(args);
    let before: Vec<String> = v.trim_us.map(|t| filter("trim", &[("start", micros(t))])).into_iter().collect();
    for f in before.iter().chain(steps) {
        let name = f.split('=').next().unwrap_or_default();
        if !out.used.iter().any(|u| u == name) {
            out.used.push(name.to_string());
        }
    }
    let mut value = before.join(",");
    let mut within = None;
    let mut ends = None;
    if let Some(w) = written.filter(|w| !w.is_empty()) {
        if !value.is_empty() {
            link_into(&mut value, leading_label(w));
        }
        within = Some(value.len()..value.len() + w.len());
        value.push_str(w);
        ends = trailing_label(w);
    }
    if !steps.is_empty() {
        if !value.is_empty() {
            link_after(&mut value, ends);
        }
        value.push_str(&steps.join(","));
    }
    if !value.is_empty() {
        out.push("-vf");
        let whole = within.as_ref().is_some_and(|r| r.start == 0 && r.end == value.len());
        out.push(value);
        if let Some(r) = within {
            *out.written.last_mut().expect("pushed") = if whole { Written::Whole } else { Written::Within(r) };
        }
    }
    for a in rest {
        out.written(a);
    }
    // After the operator's options: the pass's bound, whatever they ask.
    // ffmpeg counts it from the output's first frame.
    if let Some(length) = length_us {
        out.opt("-t", micros(length));
    }
}

/// The one link label an operator's filter chain starts with (`[in]` of
/// `[in]scale=…`), if it starts with exactly one.
fn leading_label(chain: &str) -> Option<&str> {
    let t = chain.trim_start();
    let end = t.strip_prefix('[')?.find(']')? + 2;
    if t[end..].trim_start().starts_with('[') {
        return None;
    }
    Some(&t[..end])
}

/// The one link label an operator's filter chain ends with (`[out]` of
/// `…volume=2[out]`), if it ends with exactly one.
fn trailing_label(chain: &str) -> Option<&str> {
    let t = chain.trim_end();
    let start = t.strip_suffix(']')?.rfind('[')?;
    if t[..start].trim_end().ends_with(']') {
        return None;
    }
    Some(&t[start..])
}

/// End `value`, Scryer's own filters, so that the operator's chain that
/// comes next reads them: through the chain's input label when it starts
/// with one (a comma would leave that label and Scryer's output both
/// unlinked), else with a comma.
fn link_into(value: &mut String, label: Option<&str>) {
    match label {
        Some(l) => {
            value.push_str(l);
            value.push(';');
        }
        None => value.push(','),
    }
}

/// Follow the operator's chain in `value` with Scryer's own filters, read
/// through the output label it ends with, if any, else after a comma.
fn link_after(value: &mut String, label: Option<&str>) {
    match label {
        Some(l) => {
            value.push(';');
            value.push_str(l);
        }
        None => value.push(','),
    }
}

/// An Expert profile's audio options, which encode every audio track of the
/// side stream (each is encoded: a copied audio track would refuse the
/// filter). The operator's `-af` chain goes last, with the pass's bound
/// after it: `atrim` counts from each track's first sample, so a padding
/// filter cannot make the audio endless. Not `-t`: under `-copyts` ffmpeg
/// would cut the side stream's copied tracks on the source's own
/// timestamps, which need not start near zero.
fn expert_audio(out: &mut Out, args: &[String], length_us: Option<u64>) {
    let (written, rest) = crate::expert::audio_filter(args);
    for a in rest {
        out.written(a);
    }
    let bound = length_us.map(|length| filter("atrim", &[("duration", micros(length))]));
    let mut value = String::new();
    let mut within = None;
    let mut ends = None;
    if let Some(w) = written.filter(|w| !w.is_empty()) {
        within = Some(0..w.len());
        value.push_str(w);
        ends = trailing_label(w);
    }
    if let Some(bound) = bound {
        if !value.is_empty() {
            link_after(&mut value, ends);
        }
        value.push_str(&bound);
        if !out.used.iter().any(|u| u == "atrim") {
            out.used.push("atrim".to_string());
        }
    }
    if value.is_empty() {
        return;
    }
    out.push("-af");
    let whole = within.as_ref().is_some_and(|r| r.end == value.len());
    out.push(value);
    if let Some(r) = within {
        *out.written.last_mut().expect("pushed") = if whole { Written::Whole } else { Written::Within(r) };
    }
}

/// The forced key frames and the segment muxer every encoded video ends
/// with.
fn segment_output(out: &mut Out, v: &VideoEncode, dialect: &Dialect) {
    if let Some(every) = v.cut_every_us {
        // `t` counts from the first frame the encoder is given: the frame
        // the segment muxer counts its cuts from.
        out.opt("-force_key_frames", format!("expr:gte(t,n_forced*{})", micros(every)));
        if let Some(o) = dialect.forced_idr(v.encoder) {
            out.opt(o, "1");
        }
    } else if !v.key_frames_us.is_empty() {
        out.opt("-force_key_frames", v.key_frames_us.iter().map(|t| micros(*t)).collect::<Vec<_>>().join(","));
        // Hardware encoders and libx265 force a plain I frame unless told to
        // make it an IDR, and the segment muxer cuts only on IDRs.
        if let Some(o) = dialect.forced_idr(v.encoder) {
            out.opt(o, "1");
        }
    }
    // Without this the muxer shifts B-frame timestamps so the first dts is
    // not negative, and each segment moves by the reorder delay.
    out.opt("-avoid_negative_ts", "disabled");
    out.opt("-f", "segment");
    // No cut left: one segment to the end.
    if let Some(every) = v.cut_every_us {
        out.opt("-segment_time", micros(every));
    } else {
        let cuts = if v.cuts_us.is_empty() { "999999".to_string() } else { v.cuts_us.iter().map(|t| micros(*t)).collect::<Vec<_>>().join(",") };
        out.opt("-segment_times", cuts);
    }
    out.opt("-segment_start_number", v.first_segment.to_string());
    out.opt("-segment_format", "matroska");
    out.opt("-segment_list", SEGMENT_LIST);
    out.opt("-segment_list_type", "csv");
    out.push(SEGMENT_PATTERN);
}

/// The options every NVENC pass takes, both off by default in ffmpeg's
/// wrapper: lookahead lets rate control and the frame types see 32 frames
/// ahead (the wrapper trims it to its surfaces), and spatial AQ spends bits
/// where flat areas would show blocks. The wrapper refuses to open where
/// the GPU lacks lookahead, so the worker's encode probe passes them too.
/// Temporal AQ stays off: the wrapper refuses it on GPUs without it, and
/// more of them lack it.
pub const NVENC_QUALITY: [&str; 4] = ["-rc-lookahead", "32", "-spatial-aq", "1"];

/// A hardware encoder's constant quality, as its ffmpeg wrapper takes it.
/// QSV takes `global_quality` without a maximum rate as ICQ (`qsvenc.c`);
/// VAAPI tries ICQ and then a constant QP of the same value
/// (`vaapi_encode.c`); AMF and Vulkan take a constant QP per frame type;
/// VideoToolbox takes `-q:v` as its quality, a hundredth each.
fn quality(out: &mut Out, encoder: VideoEncoder, value: u8) {
    let v = value.to_string();
    match encoder {
        VideoEncoder::Av1Qsv | VideoEncoder::HevcQsv | VideoEncoder::HevcVaapi | VideoEncoder::H264Qsv | VideoEncoder::H264Vaapi => {
            out.opt("-global_quality", v)
        }
        VideoEncoder::HevcAmf => out.all(["-rc", "cqp", "-qp_i", &v, "-qp_p", &v]),
        VideoEncoder::Av1Amf | VideoEncoder::H264Amf => out.all(["-rc", "cqp", "-qp_i", &v, "-qp_p", &v, "-qp_b", &v]),
        VideoEncoder::HevcVulkan | VideoEncoder::Av1Vulkan | VideoEncoder::H264Vulkan => out.all(["-rc_mode", "cqp", "-qp", &v]),
        VideoEncoder::HevcVideotoolbox | VideoEncoder::H264Videotoolbox => out.opt("-q:v", v),
        // Refused by `PassSpec::validate`.
        _ => {}
    }
}

/// The options that put `encoder` in its constant-quality mode at `value`,
/// as a pass writes them: [`RateControl::Quality`] on the encoders with a
/// [`VideoEncoder::quality_range`], and [`RateControl::Cq`] (`-cq`) on
/// NVENC. None for any other encoder.
pub fn constant_quality_args(encoder: VideoEncoder, value: u8) -> Option<Vec<String>> {
    if encoder.family() == Some(HwFamily::Nvenc) {
        return Some(vec!["-cq".into(), value.to_string()]);
    }
    encoder.quality_range()?;
    let mut out = Out { argv: vec![], shown: vec![], written: vec![], used: vec![] };
    quality(&mut out, encoder, value);
    Some(out.argv)
}

/// The frame threads x265 picks for itself on `cores` cores.
fn x265_frame_threads(cores: u16) -> u16 {
    match cores {
        32.. => 5,
        16..=31 => 4,
        8..=15 => 3,
        4..=7 => 2,
        _ => 1,
    }
}

/// The level of parallelism SVT-AV1 picks for itself on `cores` cores
/// (`get_default_level_of_parallelism` in SVT-AV1 4.3.0's `enc_handle.c`):
/// up to 1, 2, 5, 11 and 23 cores take levels 1 to 5, and more take 6.
/// Monotonic and never below 1; a count between two boundaries rounds down
/// to the lower level.
fn svt_level_of_parallelism(cores: u16) -> u8 {
    match cores {
        24.. => 6,
        12..=23 => 5,
        6..=11 => 4,
        3..=5 => 3,
        2 => 2,
        _ => 1,
    }
}

/// The side stream's options, after the video's.
///
/// A pass that sets no track's disposition still writes one that changes
/// nothing (`+0` on the first track). ffmpeg otherwise flags the first
/// track of each kind default when the source flags none of it
/// (`set_dispositions` in its `ffmpeg_mux_init.c`), and one disposition set
/// by hand turns that off for the whole output: the flags are the source's
/// and the pass's, never ffmpeg's guess.
fn side(out: &mut Out, spec: &PassSpec) {
    let (tracks, attachments, covers, remux) = (&spec.tracks[..], spec.attachments, spec.covers, spec.kind == PassKind::Remux);
    for t in tracks {
        let Some(named) = t.source_stream() else { continue };
        out.opt("-map", if t.stream_id().is_some() { format!("0:i:{named}") } else { format!("0:{named}") });
    }
    // Before the pass's own codec options, which name each copied track
    // and so win over the operator's (`-c:a`) for it: the last option that
    // matches a stream is the one ffmpeg takes.
    if !spec.audio_arguments.is_empty() {
        expert_audio(out, &spec.audio_arguments, spec.length_us);
    }
    if remux {
        // The joined file gets its chapters and title from Scryer; each
        // stream's own metadata (its language) stays.
        out.opt("-map_metadata:g", "-1");
        out.opt("-map_chapters", "-1");
    }
    // After the tracks, so the side tracks keep their output indexes; `?`
    // lets a source with no attachments through.
    if attachments {
        out.opt("-map", "0:t?");
        out.opt("-c:t", "copy");
    }
    if covers {
        // ffmpeg's demuxers give covers as attached-picture video streams,
        // never as attachments, so `0:t` takes none. Copied (the `copy`
        // video codec: every other side video is copied too), Scryer's
        // build writes each one as a Matroska attachment in the header.
        out.opt("-map", "0:disp:attached_pic?");
        out.opt("-c:v", "copy");
    }
    let mut disposition_set = spec.audio_arguments.iter().any(|a| a == "-disposition" || a.starts_with("-disposition:"));
    // A TrueHD track's map gives two output streams (see
    // `PassSpec::track_outputs`), so each track's options name its own
    // first output stream.
    for (t, outputs) in tracks.iter().zip(track_outputs(tracks)) {
        let i = outputs.start;
        match t {
            SideTrack::Copy { drop_before, subtitle, .. } => {
                let srt = matches!(subtitle, Some(Subtitle { action: SubtitleAction::Srt, .. }));
                out.opt(&format!("-c:{i}"), if srt { SRT_ENCODER } else { "copy" });
                if let Some(t) = drop_before {
                    out.opt(&format!("-bsf:{i}"), copy_drop(*t));
                }
            }
            SideTrack::Opus { channels, bits_per_second, resume, trim_samples, preroll_packets, .. } => {
                // Frames keep their source timestamps, as the video and the
                // copied tracks do; without a grid the track starts where
                // the decoder's first frame does.
                let mut chain = Vec::new();
                if let Some(g) = resume {
                    chain.push(filter("asetpts", &[("expr", snap(g))]));
                }
                // At the source's rate (no rate is named, and the graph keeps
                // the input's), `async=1` turns on hard compensation only (no
                // stretching), and with no `first_pts` the first frame keeps
                // its time. Past the first frame the resampler counts
                // samples, so its times are exact where the decoder's carry
                // the container's rounding.
                chain.push(filter("aresample", &[("async", "1".into()), ("min_hard_comp", OPUS_HARD_COMPENSATION_S.into())]));
                // On those exact times, so the cut falls on the source
                // sample it names. Cut before the rate changes, on a whole
                // number of 20 ms packets from where the track starts, the
                // resampler restarts in the phase the run it continues had.
                if let Some(x) = trim_samples {
                    chain.push(filter("atrim", &[("start_pts", x.to_string())]));
                }
                chain.push(filter("aresample", &[("sample_rate", "48000".into())]));
                // libopus takes only the Vorbis layout for a count; `-ac`
                // alone gives ffmpeg's default layout, which it refuses for
                // three and four channels.
                chain.push(filter("aformat", &[("channel_layouts", opus_layout(*channels).into())]));
                out.chain(&format!("-filter:{i}"), &chain);
                out.opt(&format!("-c:{i}"), "libopus");
                if *channels > 2 {
                    // The wrapper's default (-1) misplaces five and seven
                    // channels; family 1 reorders into Vorbis order itself.
                    out.opt(&format!("-mapping_family:{i}"), "1");
                }
                out.opt(&format!("-b:{i}"), bits(*bits_per_second));
                if *preroll_packets > 0 {
                    // Counted in packets the encoder puts out, which all
                    // carry timestamps: no NOPTS hazard here.
                    out.opt(&format!("-bsf:{i}"), filter("noise", &[("drop", format!("lt(n,{preroll_packets})"))]));
                }
            }
            SideTrack::Lpcm { .. } => out.opt(&format!("-c:{i}"), FLAC_ENCODER),
            // Encoded as the operator's audio arguments say.
            SideTrack::Audio { .. } => {}
            SideTrack::Truehd { .. } => {
                out.opt(&format!("-c:{i}"), "copy");
                // The AC-3 core, copied for the join to leave out: never
                // the default, and no title.
                let core = i + 1;
                out.opt(&format!("-c:{core}"), "copy");
                out.opt(&format!("-disposition:{core}"), "0");
                disposition_set = true;
            }
            SideTrack::Unknown => {}
        }
        let Some((title, default)) = t.labels() else { continue };
        match title {
            Title::Clear => out.opt(&format!("-metadata:s:{i}"), "title="),
            Title::Set { text } => out.opt(&format!("-metadata:s:{i}"), format!("title={text}")),
            Title::Keep | Title::Unknown => {}
        }
        // Relative: only the default flag changes, forced and the others stay.
        let flag = match default {
            DefaultFlag::Off => "-default",
            DefaultFlag::On => "+default",
            DefaultFlag::Keep | DefaultFlag::Unknown => continue,
        };
        out.opt(&format!("-disposition:{i}"), flag);
        disposition_set = true;
    }
    if !disposition_set && !tracks.is_empty() {
        out.opt("-disposition:0", "+0");
    }
    out.all(["-strict", "experimental", "-avoid_negative_ts", "disabled"]);
    out.opt("-max_interleave_delta", SIDE_INTERLEAVE_DELTA_US.to_string());
    out.all(["-f", "matroska"]);
    out.push(STDOUT);
}
