//! The pass fields a worker reads, by name.
//!
//! A worker that does not know a field ignores it, because unknown JSON
//! fields are skipped: an older worker handed a pass with `bit_depth: ten`
//! encodes at the source's depth and says nothing. So the worker names, in
//! its check-in, every field below that this build reads, and the core
//! sends a pass that sets one of them only to a worker that names it. A
//! worker that names none reads none of them.
//!
//! Every field added to [`crate::spec`] after the first release joins this
//! list. A released name is never renamed or reused.

use crate::spec::{BitDepth, DefaultFlag, Fields, PassKind, PassSpec, RateControl, SideTrack, SvtAv1Tune, Title, Tune, Tuning, VarianceCurve, VideoEncoder};

/// `VideoEncode.bit_depth` other than `source`.
pub const BIT_DEPTH: &str = "bit_depth";
/// `PassSpec.attachments`.
pub const ATTACHMENTS: &str = "attachments";
/// `VideoEncode.stream`: the video stream the pass encodes, by index.
pub const VIDEO_STREAM: &str = "video_stream";

/// `stream_id` on the video or a side track.
pub const STREAM_ID: &str = "stream_id";
/// `SideTrack::Copy.subtitle`.
pub const SUBTITLE: &str = "subtitle";
/// A side track's `title` other than `keep`.
pub const TITLE: &str = "title";
/// A side track's `default` other than `keep`.
pub const DEFAULT: &str = "default";

/// `Source.probe`.
pub const PROBE: &str = "probe";
/// `PassSpec.threads`.
pub const THREADS: &str = "threads";
/// `VideoEncode.cap`.
pub const RATE_CAP: &str = "rate_cap";
/// `RateControl::Quality`.
pub const RATE_QUALITY: &str = "rate_quality";
/// `VideoEncode.crop_even`.
pub const CROP_EVEN: &str = "crop_even";
/// `VideoEncode.scale`.
pub const SCALE: &str = "scale";
/// `PassSpec.covers`.
pub const COVERS: &str = "covers";
/// `VideoEncode.hdr` on `hevc_videotoolbox`.
pub const VIDEOTOOLBOX_HDR: &str = "videotoolbox_hdr";
/// `VideoEncode.dolby_vision`.
pub const DOLBY_VISION: &str = "dolby_vision";
/// `VideoEncode.dolby_vision_dual_layer`.
pub const DOLBY_VISION_DUAL_LAYER: &str = "dolby_vision_dual_layer";

/// `PassSpec.kind` `remux`, with its `lpcm` and `truehd` side tracks.
pub const REMUX: &str = "remux";

/// `VideoEncode.cut_every_us`.
pub const CUT_EVERY: &str = "cut_every";

/// SVT-AV1's `ms_ssim` tune.
pub const MS_SSIM_TUNE: &str = "ms_ssim_tune";
/// `SvtAv1Tuning.film_grain_denoise`.
pub const FILM_GRAIN_DENOISE: &str = "film_grain_denoise";
/// `SvtAv1Tuning.sharpness`.
pub const SHARPNESS: &str = "sharpness";
/// `SvtAv1Tuning.variance_boost`.
pub const VARIANCE_BOOST: &str = "variance_boost";
/// `SvtAv1Tuning.quant_matrices`.
pub const QUANT_MATRICES: &str = "quant_matrices";
/// `SvtAv1Tuning.ac_bias_tenths`.
pub const AC_BIAS: &str = "ac_bias";
/// `X265Tuning.psy_rd_hundredths`.
pub const PSY_RD: &str = "psy_rd";
/// `X265Tuning.psy_rdoq_hundredths`.
pub const PSY_RDOQ: &str = "psy_rdoq";
/// `X265Tuning.aq_mode`.
pub const AQ_MODE: &str = "aq_mode";
/// `X265Tuning.aq_strength_hundredths`.
pub const AQ_STRENGTH: &str = "aq_strength";
/// `X265Tuning.deblock`.
pub const DEBLOCK: &str = "deblock";
/// `X265Tuning.bframes`.
pub const BFRAMES: &str = "bframes";

/// SVT-AV1's `film_grain` tune.
pub const FILM_GRAIN_TUNE: &str = "film_grain_tune";
/// The `pq` variance boost curve.
pub const PQ_VARIANCE_CURVE: &str = "pq_variance_curve";
/// `QuantMatrices.chroma`.
pub const CHROMA_QUANT_MATRICES: &str = "chroma_quant_matrices";
/// `SvtAv1Tuning.qp_scale_compress_hundredths`.
pub const QP_SCALE_COMPRESS: &str = "qp_scale_compress";
/// `SvtAv1Tuning.noise_norm`.
pub const NOISE_NORM: &str = "noise_norm";
/// `SvtAv1Tuning.sharp_tx`.
pub const SHARP_TX: &str = "sharp_tx";
/// `SvtAv1Tuning.tx_bias`.
pub const TX_BIAS: &str = "tx_bias";
/// `SvtAv1Tuning.complex_hvs`.
pub const COMPLEX_HVS: &str = "complex_hvs";
/// `SvtAv1Tuning.ten_bit_decisions`.
pub const TEN_BIT_DECISIONS: &str = "ten_bit_decisions";
/// `SvtAv1Tuning.temporal_filter`.
pub const TEMPORAL_FILTER: &str = "temporal_filter";
/// `SvtAv1Tuning.tf_strength`.
pub const TF_STRENGTH: &str = "tf_strength";
/// `SvtAv1Tuning.kf_tf_strength`.
pub const KF_TF_STRENGTH: &str = "kf_tf_strength";
/// `SvtAv1Tuning.qm_psnr`.
pub const QM_PSNR: &str = "qm_psnr";
/// `SvtAv1Tuning.noise_adaptive_filtering`.
pub const NOISE_ADAPTIVE_FILTERING: &str = "noise_adaptive_filtering";
/// `SvtAv1Tuning.cdef_scaling`.
pub const CDEF_SCALING: &str = "cdef_scaling";
/// `SvtAv1Tuning.cdef_off`.
pub const CDEF_OFF: &str = "cdef_off";
/// `SvtAv1Tuning.restoration_off`.
pub const RESTORATION_OFF: &str = "restoration_off";
/// `SvtAv1Tuning.luminance_qp_bias`.
pub const LUMINANCE_QP_BIAS: &str = "luminance_qp_bias";
/// `SvtAv1Tuning.max_tx_32`.
pub const MAX_TX_32: &str = "max_tx_thirty_two";
/// `SvtAv1Tuning.alt_ssim`.
pub const ALT_SSIM: &str = "alt_ssim";
/// `SvtAv1Tuning.noise`.
pub const NOISE_SYNTHESIS: &str = "noise_synthesis";

/// `VideoEncode.expert`: an Expert profile's video arguments.
pub const EXPERT_VIDEO: &str = "expert_video";
/// `PassSpec.audio_arguments`, with its `audio` side tracks.
pub const EXPERT_AUDIO: &str = "expert_audio";
/// `PassSpec.length_us`: the bound on an Expert pass's encoded outputs.
pub const EXPERT_LENGTH: &str = "expert_length";

/// `PassSpec.kind` `compare`, with `PassSpec.compare`.
pub const COMPARE: &str = "compare";

/// An H.264 `VideoEncode.encoder`, with the `x264` preset and tune.
pub const H264: &str = "h264";
/// `VideoEncode.tonemap`.
pub const TONEMAP: &str = "tonemap";
/// `VideoEncode.fields`, with the field samples a pass reports
/// (`PassReport.fields`).
pub const FIELDS: &str = "fields";
/// `Fields::FilmRate`, and `Fields::Measure.film_rate` with the outcome a
/// pass reports (`FieldScan.film_rate`).
pub const FILM_RATE: &str = "film_rate";

/// Every field this build reads.
pub const ALL: &[&str] = &[
    BIT_DEPTH,
    ATTACHMENTS,
    VIDEO_STREAM,
    STREAM_ID,
    SUBTITLE,
    TITLE,
    DEFAULT,
    PROBE,
    THREADS,
    RATE_CAP,
    RATE_QUALITY,
    CROP_EVEN,
    SCALE,
    COVERS,
    VIDEOTOOLBOX_HDR,
    DOLBY_VISION,
    DOLBY_VISION_DUAL_LAYER,
    REMUX,
    CUT_EVERY,
    MS_SSIM_TUNE,
    FILM_GRAIN_DENOISE,
    SHARPNESS,
    VARIANCE_BOOST,
    QUANT_MATRICES,
    AC_BIAS,
    PSY_RD,
    PSY_RDOQ,
    AQ_MODE,
    AQ_STRENGTH,
    DEBLOCK,
    BFRAMES,
    FILM_GRAIN_TUNE,
    PQ_VARIANCE_CURVE,
    CHROMA_QUANT_MATRICES,
    QP_SCALE_COMPRESS,
    NOISE_NORM,
    SHARP_TX,
    TX_BIAS,
    COMPLEX_HVS,
    TEN_BIT_DECISIONS,
    TEMPORAL_FILTER,
    TF_STRENGTH,
    KF_TF_STRENGTH,
    QM_PSNR,
    NOISE_ADAPTIVE_FILTERING,
    CDEF_SCALING,
    CDEF_OFF,
    RESTORATION_OFF,
    LUMINANCE_QP_BIAS,
    MAX_TX_32,
    ALT_SSIM,
    NOISE_SYNTHESIS,
    EXPERT_VIDEO,
    EXPERT_AUDIO,
    EXPERT_LENGTH,
    COMPARE,
    H264,
    TONEMAP,
    FIELDS,
    FILM_RATE,
];

/// A field of [`ALL`], typed: what the core holds of a worker's check-in once
/// it has read the names. Each variant is the constant of the same name.
macro_rules! typed {
    ($($variant:ident => $name:ident,)*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum Field {
            $($variant,)*
        }

        impl Field {
            /// Every field this build reads, in the order of [`ALL`].
            pub const ALL: &[Self] = &[$(Self::$variant,)*];

            /// The name the field travels by.
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)*
                }
            }
        }
    };
}

typed! {
    BitDepth => BIT_DEPTH,
    Attachments => ATTACHMENTS,
    VideoStream => VIDEO_STREAM,
    StreamId => STREAM_ID,
    Subtitle => SUBTITLE,
    Title => TITLE,
    Default => DEFAULT,
    Probe => PROBE,
    Threads => THREADS,
    RateCap => RATE_CAP,
    RateQuality => RATE_QUALITY,
    CropEven => CROP_EVEN,
    Scale => SCALE,
    Covers => COVERS,
    VideotoolboxHdr => VIDEOTOOLBOX_HDR,
    DolbyVision => DOLBY_VISION,
    DolbyVisionDualLayer => DOLBY_VISION_DUAL_LAYER,
    Remux => REMUX,
    CutEvery => CUT_EVERY,
    MsSsimTune => MS_SSIM_TUNE,
    FilmGrainDenoise => FILM_GRAIN_DENOISE,
    Sharpness => SHARPNESS,
    VarianceBoost => VARIANCE_BOOST,
    QuantMatrices => QUANT_MATRICES,
    AcBias => AC_BIAS,
    PsyRd => PSY_RD,
    PsyRdoq => PSY_RDOQ,
    AqMode => AQ_MODE,
    AqStrength => AQ_STRENGTH,
    Deblock => DEBLOCK,
    Bframes => BFRAMES,
    FilmGrainTune => FILM_GRAIN_TUNE,
    PqVarianceCurve => PQ_VARIANCE_CURVE,
    ChromaQuantMatrices => CHROMA_QUANT_MATRICES,
    QpScaleCompress => QP_SCALE_COMPRESS,
    NoiseNorm => NOISE_NORM,
    SharpTx => SHARP_TX,
    TxBias => TX_BIAS,
    ComplexHvs => COMPLEX_HVS,
    TenBitDecisions => TEN_BIT_DECISIONS,
    TemporalFilter => TEMPORAL_FILTER,
    TfStrength => TF_STRENGTH,
    KfTfStrength => KF_TF_STRENGTH,
    QmPsnr => QM_PSNR,
    NoiseAdaptiveFiltering => NOISE_ADAPTIVE_FILTERING,
    CdefScaling => CDEF_SCALING,
    CdefOff => CDEF_OFF,
    RestorationOff => RESTORATION_OFF,
    LuminanceQpBias => LUMINANCE_QP_BIAS,
    MaxTx32 => MAX_TX_32,
    AltSsim => ALT_SSIM,
    NoiseSynthesis => NOISE_SYNTHESIS,
    ExpertVideo => EXPERT_VIDEO,
    ExpertAudio => EXPERT_AUDIO,
    ExpertLength => EXPERT_LENGTH,
    Compare => COMPARE,
    H264 => H264,
    Tonemap => TONEMAP,
    Fields => FIELDS,
    FilmRate => FILM_RATE,
}

impl Field {
    /// The field a check-in names; `None` for a name this build does not
    /// know, which a newer worker may send.
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|field| field.name() == name)
    }
}

/// Longest field name; the check-in bounds what it carries by this.
pub const MAX_NAME: usize = 64;

impl PassSpec {
    /// The listed fields this pass sets: a worker must name each of them
    /// before the core gives it the pass.
    pub fn fields_used(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if let Some(v) = &self.video {
            if v.bit_depth != BitDepth::Source {
                out.push(BIT_DEPTH);
            }
            if v.stream.is_some() {
                out.push(VIDEO_STREAM);
            }
        }
        if self.attachments {
            out.push(ATTACHMENTS);
        }
        let mut add = |f| {
            if !out.contains(&f) {
                out.push(f);
            }
        };
        if self.source.is_some_and(|s| s.probe.is_some()) {
            add(PROBE);
        }
        if self.threads.is_some() {
            add(THREADS);
        }
        if self.video.as_ref().is_some_and(|v| v.stream_id.is_some()) {
            add(STREAM_ID);
        }
        if self.video.as_ref().is_some_and(|v| v.cap.is_some()) {
            add(RATE_CAP);
        }
        if self.video.as_ref().is_some_and(|v| matches!(v.rate, Some(RateControl::Quality { .. }))) {
            add(RATE_QUALITY);
        }
        if self.video.as_ref().is_some_and(|v| v.crop_even) {
            add(CROP_EVEN);
        }
        if self.video.as_ref().is_some_and(|v| v.scale.is_some()) {
            add(SCALE);
        }
        if self.video.as_ref().is_some_and(|v| v.encoder.codec() == Some(crate::spec::Codec::H264)) {
            add(H264);
        }
        if self.video.as_ref().is_some_and(|v| v.tonemap.is_some()) {
            add(TONEMAP);
        }
        if self.video.as_ref().is_some_and(|v| v.fields.is_some()) {
            add(FIELDS);
        }
        if self.video.as_ref().is_some_and(|v| matches!(v.fields, Some(Fields::FilmRate { .. } | Fields::Measure { film_rate: true, .. }))) {
            add(FILM_RATE);
        }
        if self.covers {
            add(COVERS);
        }
        if self.video.as_ref().is_some_and(|v| v.encoder == VideoEncoder::HevcVideotoolbox && v.hdr.is_some()) {
            add(VIDEOTOOLBOX_HDR);
        }
        if self.video.as_ref().is_some_and(|v| v.dolby_vision) {
            add(DOLBY_VISION);
        }
        if self.video.as_ref().is_some_and(|v| v.dolby_vision_dual_layer) {
            add(DOLBY_VISION_DUAL_LAYER);
        }
        if self.kind == PassKind::Remux {
            add(REMUX);
        }
        if self.kind == PassKind::Compare {
            add(COMPARE);
        }
        if self.video.as_ref().is_some_and(|v| v.cut_every_us.is_some()) {
            add(CUT_EVERY);
        }
        if self.video.as_ref().is_some_and(|v| v.expert.is_some()) {
            add(EXPERT_VIDEO);
        }
        if !self.audio_arguments.is_empty() || self.tracks.iter().any(|t| matches!(t, SideTrack::Audio { .. })) {
            add(EXPERT_AUDIO);
        }
        // A comparison's length is part of [`COMPARE`].
        if self.length_us.is_some() && self.kind != PassKind::Compare {
            add(EXPERT_LENGTH);
        }
        if let Some(v) = &self.video {
            if v.tune == Some(Tune::SvtAv1 { metric: SvtAv1Tune::MsSsim }) {
                add(MS_SSIM_TUNE);
            }
            if v.tune == Some(Tune::SvtAv1 { metric: SvtAv1Tune::FilmGrain }) {
                add(FILM_GRAIN_TUNE);
            }
            match &v.tuning {
                Some(Tuning::SvtAv1(t)) => {
                    let set = [
                        (t.film_grain_denoise.is_some(), FILM_GRAIN_DENOISE),
                        (t.sharpness.is_some(), SHARPNESS),
                        (t.variance_boost.is_some(), VARIANCE_BOOST),
                        (t.quant_matrices.is_some(), QUANT_MATRICES),
                        (t.ac_bias_tenths.is_some(), AC_BIAS),
                        (t.variance_boost.is_some_and(|b| b.curve == Some(VarianceCurve::Pq)), PQ_VARIANCE_CURVE),
                        (t.quant_matrices.is_some_and(|q| q.chroma.is_some()), CHROMA_QUANT_MATRICES),
                        (t.qp_scale_compress_hundredths.is_some(), QP_SCALE_COMPRESS),
                        (t.noise_norm.is_some(), NOISE_NORM),
                        (t.sharp_tx.is_some(), SHARP_TX),
                        (t.tx_bias.is_some(), TX_BIAS),
                        (t.complex_hvs.is_some(), COMPLEX_HVS),
                        (t.ten_bit_decisions, TEN_BIT_DECISIONS),
                        (t.temporal_filter.is_some(), TEMPORAL_FILTER),
                        (t.tf_strength.is_some(), TF_STRENGTH),
                        (t.kf_tf_strength.is_some(), KF_TF_STRENGTH),
                        (t.qm_psnr.is_some(), QM_PSNR),
                        (t.noise_adaptive_filtering.is_some(), NOISE_ADAPTIVE_FILTERING),
                        (t.cdef_scaling.is_some(), CDEF_SCALING),
                        (t.cdef_off, CDEF_OFF),
                        (t.restoration_off, RESTORATION_OFF),
                        (t.luminance_qp_bias.is_some(), LUMINANCE_QP_BIAS),
                        (t.max_tx_32, MAX_TX_32),
                        (t.alt_ssim, ALT_SSIM),
                        (t.noise.is_some(), NOISE_SYNTHESIS),
                    ];
                    set.into_iter().filter(|(on, _)| *on).for_each(|(_, f)| add(f));
                }
                Some(Tuning::X265(t)) => {
                    let set = [
                        (t.psy_rd_hundredths.is_some(), PSY_RD),
                        (t.psy_rdoq_hundredths.is_some(), PSY_RDOQ),
                        (t.aq_mode.is_some(), AQ_MODE),
                        (t.aq_strength_hundredths.is_some(), AQ_STRENGTH),
                        (t.deblock.is_some(), DEBLOCK),
                        (t.bframes.is_some(), BFRAMES),
                    ];
                    set.into_iter().filter(|(on, _)| *on).for_each(|(_, f)| add(f));
                }
                None | Some(Tuning::Unknown) => {}
            }
        }
        for t in &self.tracks {
            let Some((title, default)) = t.labels() else { continue };
            if t.stream_id().is_some() {
                add(STREAM_ID);
            }
            if *title != Title::Keep {
                add(TITLE);
            }
            if default != DefaultFlag::Keep {
                add(DEFAULT);
            }
            if matches!(t, SideTrack::Copy { subtitle: Some(_), .. }) {
                add(SUBTITLE);
            }
        }
        out
    }

    /// The fields this pass sets that `read` (a worker's check-in list)
    /// does not name.
    pub fn fields_unread<S: AsRef<str>>(&self, read: &[S]) -> Vec<&'static str> {
        self.fields_used().into_iter().filter(|f| !read.iter().any(|r| r.as_ref() == *f)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::*;

    #[test]
    fn names_are_distinct_short_snake_case() {
        let mut all = ALL.to_vec();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), ALL.len());
        assert!(ALL.iter().all(|f| !f.is_empty() && f.len() <= MAX_NAME && f.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')));
    }

    #[test]
    fn a_pass_names_the_fields_it_sets_and_a_worker_without_the_list_reads_none() {
        let mut p = PassSpec {
            threads: None,
            source: Some(Source { format: SourceFormat::Matroska, seek_cs: 0, probe: None, video_codec: None }),
            video: None,
            tracks: vec![SideTrack::copy(1)],
            attachments: false,
            covers: false,
            kind: Default::default(),
            audio_arguments: Vec::new(),
            length_us: None,
            disc_read: None,
            title_read: None,
            range_read: None,
            stills: None,
            preview_clip: None,
            menu_text: None,
            compare: None,
        };
        assert!(p.fields_used().is_empty());
        p.attachments = true;
        assert_eq!(p.fields_unread::<&str>(&[]), vec![ATTACHMENTS]);
        assert!(p.fields_unread(ALL).is_empty());
        p.tracks = vec![
            SideTrack::Copy {
                stream: 2,
                stream_id: Some(3),
                drop_before: None,
                subtitle: Some(Subtitle { codec: SubtitleCodec::MovText, action: SubtitleAction::Srt }),
                title: Title::Clear,
                default: DefaultFlag::Keep,
            },
            SideTrack::Copy { stream: 3, stream_id: Some(4), drop_before: None, subtitle: None, title: Title::Keep, default: DefaultFlag::Off },
        ];
        assert_eq!(p.fields_used(), vec![ATTACHMENTS, STREAM_ID, TITLE, SUBTITLE, DEFAULT]);
        p.threads = Some(4);
        assert_eq!(p.fields_unread(&[ATTACHMENTS, STREAM_ID, TITLE, SUBTITLE, DEFAULT]), vec![THREADS]);
    }

    #[test]
    fn a_capped_pass_names_the_rate_cap() {
        let mut video = VideoEncode {
            encoder: VideoEncoder::X265,
            stream: None,
            stream_id: None,
            decode: Decode::Software,
            rate: Some(RateControl::Crf { value: 20 }),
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
            key_frames_us: vec![],
            cuts_us: vec![],
            first_segment: 0,
            cut_every_us: None,
            crop_even: false,
            scale: None,
            tonemap: None,
            dolby_vision_dual_layer: false,
            fields: None,
            dolby_vision: false,
            expert: None,
        };
        let pass = |video: &VideoEncode| PassSpec {
            threads: None,
            source: Some(Source { format: SourceFormat::Matroska, seek_cs: 0, probe: None, video_codec: None }),
            video: Some(video.clone()),
            tracks: vec![],
            attachments: false,
            covers: false,
            kind: Default::default(),
            audio_arguments: Vec::new(),
            length_us: None,
            disc_read: None,
            title_read: None,
            range_read: None,
            stills: None,
            preview_clip: None,
            menu_text: None,
            compare: None,
        };
        assert!(pass(&video).fields_used().is_empty());
        video.cap = Some(RateCap { max_kbps: 8_000, buffer_kbits: Some(16_000) });
        assert_eq!(pass(&video).fields_used(), vec![RATE_CAP]);
    }

    #[test]
    fn covers_and_videotoolbox_hdr_are_named_and_hdr_elsewhere_is_not() {
        let mut p = PassSpec {
            threads: None,
            source: Some(Source { format: SourceFormat::Mov, seek_cs: 0, probe: None, video_codec: None }),
            video: None,
            tracks: vec![SideTrack::copy(1)],
            attachments: false,
            covers: true,
            kind: Default::default(),
            audio_arguments: Vec::new(),
            length_us: None,
            disc_read: None,
            title_read: None,
            range_read: None,
            stills: None,
            preview_clip: None,
            menu_text: None,
            compare: None,
        };
        assert_eq!(p.fields_used(), vec![COVERS]);
        assert_eq!(p.fields_unread(&[ATTACHMENTS]), vec![COVERS]);
        p.covers = false;
        let hdr = Hdr { mastering: None, content_light: Some(ContentLight { max_cll: 1000, max_fall: 400 }) };
        for (encoder, named) in [(VideoEncoder::HevcVideotoolbox, vec![VIDEOTOOLBOX_HDR]), (VideoEncoder::X265, vec![]), (VideoEncoder::SvtAv1, vec![])] {
            p.video = Some(VideoEncode {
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
                hdr: Some(hdr),
                bit_depth: BitDepth::Source,
                trim_us: None,
                key_frames_us: vec![],
                cuts_us: vec![],
                first_segment: 0,
                cut_every_us: None,
                crop_even: false,
                scale: None,
                tonemap: None,
                dolby_vision_dual_layer: false,
                fields: None,
                dolby_vision: false,
                expert: None,
            });
            assert_eq!(p.fields_used(), named, "{encoder:?}");
        }
        if let Some(v) = p.video.as_mut() {
            v.dolby_vision = true;
        }
        assert_eq!(p.fields_used(), vec![DOLBY_VISION]);
        assert_eq!(p.fields_unread(&[VIDEOTOOLBOX_HDR]), vec![DOLBY_VISION]);
    }
}

#[cfg(test)]
mod typed_tests {
    use super::{ALL, Field};

    #[test]
    fn every_name_is_a_field_and_no_other_is() {
        let names: Vec<&str> = Field::ALL.iter().map(|field| field.name()).collect();
        assert_eq!(names, ALL);
        for (field, name) in Field::ALL.iter().zip(ALL) {
            assert_eq!(Field::named(name), Some(*field));
        }
        assert_eq!(Field::named("sao"), None);
        assert_eq!(Field::named(""), None);
    }
}
