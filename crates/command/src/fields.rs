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

use crate::spec::{BitDepth, DefaultFlag, PassSpec, SideTrack, SvtAv1Tune, Title, Tune, Tuning, VideoEncoder};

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
/// `VideoEncode.pad_even`.
pub const PAD_EVEN: &str = "pad_even";
/// `PassSpec.covers`.
pub const COVERS: &str = "covers";
/// `VideoEncode.hdr` on `hevc_videotoolbox`.
pub const VIDEOTOOLBOX_HDR: &str = "videotoolbox_hdr";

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
    PAD_EVEN,
    COVERS,
    VIDEOTOOLBOX_HDR,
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
];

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
        if self.source.probe.is_some() {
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
        if self.video.as_ref().is_some_and(|v| v.pad_even) {
            add(PAD_EVEN);
        }
        if self.covers {
            add(COVERS);
        }
        if self.video.as_ref().is_some_and(|v| v.encoder == VideoEncoder::HevcVideotoolbox && v.hdr.is_some()) {
            add(VIDEOTOOLBOX_HDR);
        }
        if let Some(v) = &self.video {
            if v.tune == Some(Tune::SvtAv1 { metric: SvtAv1Tune::MsSsim }) {
                add(MS_SSIM_TUNE);
            }
            match &v.tuning {
                Some(Tuning::SvtAv1(t)) => {
                    let set = [
                        (t.film_grain_denoise.is_some(), FILM_GRAIN_DENOISE),
                        (t.sharpness.is_some(), SHARPNESS),
                        (t.variance_boost.is_some(), VARIANCE_BOOST),
                        (t.quant_matrices.is_some(), QUANT_MATRICES),
                        (t.ac_bias_tenths.is_some(), AC_BIAS),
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
            let (SideTrack::Copy { stream_id, title, default, .. } | SideTrack::Opus { stream_id, title, default, .. }) = t else { continue };
            if stream_id.is_some() {
                add(STREAM_ID);
            }
            if *title != Title::Keep {
                add(TITLE);
            }
            if *default != DefaultFlag::Keep {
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
        assert!(ALL.iter().all(|f| !f.is_empty() && f.len() <= MAX_NAME && f.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')));
    }

    #[test]
    fn a_pass_names_the_fields_it_sets_and_a_worker_without_the_list_reads_none() {
        let mut p = PassSpec {
            threads: None,
            source: Source { format: SourceFormat::Matroska, seek_cs: 0, probe: None },
            video: None,
            tracks: vec![SideTrack::copy(1)],
            attachments: false,
            covers: false,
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
            pad_even: false,
        };
        let pass = |video: &VideoEncode| PassSpec {
            threads: None,
            source: Source { format: SourceFormat::Matroska, seek_cs: 0, probe: None },
            video: Some(video.clone()),
            tracks: vec![],
            attachments: false,
            covers: false,
        };
        assert!(pass(&video).fields_used().is_empty());
        video.cap = Some(RateCap { max_kbps: 8_000, buffer_kbits: Some(16_000) });
        assert_eq!(pass(&video).fields_used(), vec![RATE_CAP]);
    }

    #[test]
    fn covers_and_videotoolbox_hdr_are_named_and_hdr_elsewhere_is_not() {
        let mut p = PassSpec {
            threads: None,
            source: Source { format: SourceFormat::Mov, seek_cs: 0, probe: None },
            video: None,
            tracks: vec![SideTrack::copy(1)],
            attachments: false,
            covers: true,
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
                pad_even: false,
            });
            assert_eq!(p.fields_used(), named, "{encoder:?}");
        }
    }
}
