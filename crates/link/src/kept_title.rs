//! A title a worker puts together from what it kept of a disc read, so its
//! encode runs where the disc was read and only encoded pieces are sent.
//!
//! A job whose source is kept ([`crate::kept`]) may carry a [`KeptTitle`]:
//! what the source's ranges are as play items, how each is copied into a
//! Matroska file, and how those files go one after the other. Its passes are
//! then:
//!
//! 1. One of kind `title_build`. The worker makes the title's one Matroska file
//!    in the job's own scratch folder and reports what it is ([`TitleFacts`]):
//!    its size and BLAKE3, and what the core reads of any other source itself
//!    when it plans an encode. No byte of the title is sent.
//! 2. Encodes ([`TitleUse`] in [`Push::Pass`](crate::messages::Push::Pass)).
//!    Each reads that file as any pass reads its source, and names it by its
//!    size and BLAKE3.
//!
//! The file lasts as long as the worker holds the job. A worker that lost it
//! (it restarted, or the job was paused) makes it again before the encode, and
//! encodes nothing unless it is byte for byte the file the core named: pieces
//! of two different files would not join
//! ([`PassTitleChanged`](crate::messages::PassEnd::PassTitleChanged)).
//!
//! # Skew
//!
//! A worker that does this says so in its check-in
//! ([`Optical::title_builds`](crate::checkin::Optical::title_builds)), with the
//! revision of the analysis its facts carry:
//!
//! - An older core passes that by and sends neither `title` nor the pass kind.
//! - An older worker announces nothing, so the core sends it neither. A core
//!   that reads another revision has no use for the facts, and sends neither.

use scryer_transcode_command::{PassKind, PassSpec};
use serde::{Deserialize, Serialize};

use crate::chunks::Hash;
use crate::error::{ErrorKind, LinkError};
use crate::kept::MAX_KEPT_PARTS;

/// The most tracks a title, or the copy of one of its play items, has.
pub const MAX_TITLE_TRACKS: usize = 128;
/// The most chapter marks a title has.
pub const MAX_TITLE_CHAPTERS: usize = 10_000;
/// The longest chapter name, codec id or language, in bytes.
pub const MAX_TITLE_TEXT: usize = 1024;
/// The largest [`TitleFacts::analysis`], in bytes of JSON.
pub const MAX_TITLE_ANALYSIS: usize = 512 * 1024;

/// How a title is put together from the job's kept source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptTitle {
    /// The play items, in order. Their bytes, end to end, are the source.
    pub items: Vec<TitleItem>,
    /// The title's tracks, in the order they are written.
    pub tracks: Vec<TitleTrack>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chapters: Vec<TitleChapter>,
    /// A place in [`Self::tracks`]: the forced subtitle track.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forced_subtitle: Option<u32>,
    /// The title is Dolby Vision in two layers, which are written as one track.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dolby_vision: Option<TitleLayers>,
}

/// One play item: how many bytes of the source it is, and its copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TitleItem {
    pub bytes: u64,
    /// The `remux` pass that copies it into a Matroska file.
    pub copy: PassSpec,
    /// The codec id of each track of that file, in order.
    pub codecs: Vec<String>,
    /// For each of [`KeptTitle::tracks`]: the number, from 1, of the copy's
    /// track that carries it.
    pub tracks: Vec<u32>,
    /// Where the item starts and ends on its clip's 45 kHz clock.
    pub in_45k: u32,
    pub out_45k: u32,
    /// The playlist's connection condition: 1, 5 or 6. Not read for the first.
    pub connection: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TitleTrack {
    /// ISO 639-2, `und` when it is not known.
    pub language: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TitleChapter {
    /// On the title's own 45 kHz timeline.
    pub at_45k: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// The two tracks of a Dolby Vision title that are written as one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TitleLayers {
    /// A place in [`KeptTitle::tracks`]: the video track.
    pub track: u32,
    /// For each play item: the number of the copy's track with the
    /// enhancement layer.
    pub enhancement: Vec<u32>,
}

/// The title's file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TitleFile {
    pub size: u64,
    pub blake3: Hash,
}

/// An encode of a title the worker made: the file it reads, and what the
/// core took to be true of it when it wrote the pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TitleUse {
    pub file: TitleFile,
    /// Checked before ffmpeg starts. Any that does not hold ends the pass
    /// [`PassAudioPhase`](crate::messages::PassEnd::PassAudioPhase) with what
    /// was found for each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub phases: Vec<PhaseCheck>,
}

/// The packets an audio stream's decoder can start at, in samples at
/// `sample_rate` on the file's timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TitleGrid {
    pub sample_rate: i64,
    /// Key packets lie at `spacing * k + key_offset`.
    pub spacing: i64,
    pub key_offset: i64,
    /// Samples per packet.
    pub frame: i64,
    /// The first sample an encode of the stream puts out.
    pub first_sample: i64,
}

/// A pass that seeks takes the decoder of `stream` to start on `key_offset`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseCheck {
    pub stream: u32,
    /// Where the pass seeks, and where the stream's kept part ends, in ms.
    pub seek_ms: i64,
    pub seam_ms: i64,
    pub grid: TitleGrid,
    pub key_offset: i64,
}

/// What a worker found for a [`PhaseCheck`], in the same order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "found", rename_all = "snake_case")]
pub enum PhaseFound {
    /// The decoder starts here.
    At { key_offset: i64 },
    /// It would start on either side of a break: seek before this.
    SeekBefore { ms: i64 },
    /// The file names no place to seek to.
    NoCues,
    /// No one phase holds from the seek to the seam.
    Broken,
    /// The file could not be read.
    Unreadable,
    /// Something a newer worker says.
    #[serde(other)]
    Unknown,
}

/// What a worker says of the title it made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TitleFacts {
    pub file: TitleFile,
    /// mediaprobe's `AnalysisDetails` of the file, of the revision the
    /// check-in named.
    pub analysis: serde_json::Value,
    /// Where each track starts and ends, as its blocks say; only what the
    /// file's head and tail settle.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edges: Vec<TitleEdges>,
    /// The audio streams that have a grid.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grids: Vec<StreamGrid>,
}

/// One track's first and last block, in ns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TitleEdges {
    /// The Matroska track number.
    pub track: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_ns: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_key_ns: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_ns: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamGrid {
    pub stream: u32,
    pub grid: TitleGrid,
}

fn text(s: &str) -> bool {
    !s.is_empty() && s.len() <= MAX_TITLE_TEXT && crate::text::is_clean(s)
}

impl KeptTitle {
    /// Whether this is a title of a source `size` bytes long.
    pub fn valid_for(&self, size: u64) -> bool {
        let tracks = self.tracks.len();
        (1..=MAX_KEPT_PARTS).contains(&self.items.len())
            && (1..=MAX_TITLE_TRACKS).contains(&tracks)
            && self.items.iter().try_fold(0u64, |total, item| total.checked_add(item.bytes)) == Some(size)
            && self.items.iter().all(|item| item.valid(tracks))
            && self.tracks.iter().all(|t| text(&t.language))
            && self.chapters.len() <= MAX_TITLE_CHAPTERS
            && self.chapters.iter().all(|c| c.name.as_deref().is_none_or(text))
            && self.chapters.windows(2).all(|w| w[0].at_45k < w[1].at_45k)
            && self.forced_subtitle.is_none_or(|t| (t as usize) < tracks)
            && self.dolby_vision.as_ref().is_none_or(|layers| {
                (layers.track as usize) < tracks
                    && layers.enhancement.len() == self.items.len()
                    && self.items.iter().zip(&layers.enhancement).all(|(item, &n)| item.has(n) && !item.tracks.contains(&n))
            })
    }
}

impl TitleItem {
    fn has(&self, number: u32) -> bool {
        (1..=self.codecs.len()).contains(&(number as usize))
    }

    fn valid(&self, tracks: usize) -> bool {
        self.bytes > 0
            && self.in_45k < self.out_45k
            && matches!(self.connection, 1 | 5 | 6)
            && self.copy.kind == PassKind::Remux
            && self.copy.validate().is_ok()
            && self.codecs.len() <= MAX_TITLE_TRACKS
            && self.codecs.iter().all(|c| text(c))
            && self.tracks.len() == tracks
            && self.tracks.iter().all(|&n| self.has(n))
    }
}

impl TitleUse {
    /// Whether a pass of `spec` can carry this.
    pub fn valid_for(&self, spec: &PassSpec) -> bool {
        spec.kind == PassKind::Transcode && self.file.size > 0 && self.phases.len() <= MAX_TITLE_TRACKS && self.phases.iter().all(|p| p.grid.valid())
    }
}

impl TitleGrid {
    fn valid(&self) -> bool {
        self.sample_rate > 0 && self.spacing > 0 && self.frame > 0
    }
}

impl TitleFacts {
    /// # Errors
    ///
    /// `ReportInvalid` when a part is past its bound.
    pub fn validate(&self) -> Result<(), LinkError> {
        let bad = |what: &str| Err(LinkError::new(ErrorKind::ReportInvalid, what.to_string()));
        if self.file.size == 0 || !self.analysis.is_object() {
            return bad("a title with no file or analysis");
        }
        if self.edges.len() > MAX_TITLE_TRACKS || self.grids.len() > MAX_TITLE_TRACKS || !self.grids.iter().all(|g| g.grid.valid()) {
            return bad("a title's tracks are out of bounds");
        }
        if serde_json::to_vec(&self.analysis).map_or(true, |json| json.len() > MAX_TITLE_ANALYSIS) {
            return bad("a title's analysis is too large");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kept::{KeptExtent, KeptSource, KeptSourceFile};
    use crate::messages::{PassEnd, Push, validate_push};

    fn copy() -> PassSpec {
        serde_json::from_str(r#"{"kind":"remux","source":{"format":"mpegts","seek_cs":0,"probe":{"duration_us":1000000,"bytes":1048576}},"tracks":[{"kind":"copy","stream":0,"stream_id":4113}]}"#)
            .unwrap()
    }

    fn encode() -> PassSpec {
        serde_json::from_str(r#"{"source":{"format":"matroska","seek_cs":0},"tracks":[{"kind":"copy","stream":0}]}"#).unwrap()
    }

    fn item(bytes: u64) -> TitleItem {
        TitleItem {
            bytes,
            copy: copy(),
            codecs: vec!["V_MPEGH/ISO/HEVC".into(), "A_AC3".into(), "V_MPEGH/ISO/HEVC".into()],
            tracks: vec![1, 2],
            in_45k: 0,
            out_45k: 45_000,
            connection: 1,
        }
    }

    fn title() -> KeptTitle {
        let track = |language: &str| TitleTrack { language: language.into() };
        KeptTitle {
            items: vec![item(3), item(4)],
            tracks: vec![track("und"), track("eng")],
            chapters: vec![TitleChapter { at_45k: 0, name: None }, TitleChapter { at_45k: 45_000, name: Some("Two".into()) }],
            forced_subtitle: None,
            dolby_vision: Some(TitleLayers { track: 0, enhancement: vec![3, 3] }),
        }
    }

    fn job(title: Option<KeptTitle>, kept: bool) -> Push {
        Push::Job {
            job: "j".into(),
            handle: "h".into(),
            size: 7,
            prefetch: vec![],
            slice_units: None,
            resource: None,
            drive: None,
            kept: kept.then(|| KeptSource {
                read: "00112233445566778899aabbccddeeff".parse().unwrap(),
                files: vec![KeptSourceFile { index: 0, size: 7, blake3: [1; 32] }],
                extents: vec![KeptExtent { file: 0, offset: 0, length: 7 }],
            }),
            title: title.map(Box::new),
        }
    }

    fn grid() -> TitleGrid {
        TitleGrid { sample_rate: 48_000, spacing: 1536, key_offset: 0, frame: 1536, first_sample: 0 }
    }

    fn pass(spec: PassSpec, title: Option<TitleUse>) -> Push {
        Push::Pass {
            menu_language: None,
            early_previews: false,
            job: "j".into(),
            run: 2,
            spec: Box::new(spec),
            keep_from: None,
            mapped: None,
            resume: None,
            title,
        }
    }

    fn uses() -> TitleUse {
        let check = PhaseCheck { stream: 1, seek_ms: 4000, seam_ms: 5000, grid: grid(), key_offset: 0 };
        TitleUse { file: TitleFile { size: 9, blake3: [3; 32] }, phases: vec![check] }
    }

    #[test]
    fn a_title_goes_with_the_kept_source_it_is_made_of() {
        let push = job(Some(title()), true);
        validate_push(&push, &[]).unwrap();
        let json = serde_json::to_vec(&push).unwrap();
        assert_eq!(serde_json::from_slice::<Push>(&json).unwrap(), push);
        assert!(validate_push(&job(Some(title()), false), &[]).is_err());
        let mut bad = vec![title(); 12];
        bad[0].items[1].bytes = 5;
        bad[1].items[0].tracks = vec![1];
        bad[2].items[0].tracks = vec![1, 4];
        bad[3].items[0].tracks = vec![0, 2];
        bad[4].items[0].connection = 2;
        bad[5].items[0].copy = encode();
        bad[6].items[0].out_45k = 0;
        bad[7].dolby_vision = Some(TitleLayers { track: 0, enhancement: vec![3] });
        bad[8].dolby_vision = Some(TitleLayers { track: 0, enhancement: vec![3, 2] });
        bad[9].forced_subtitle = Some(2);
        bad[10].chapters[1].at_45k = 0;
        bad[11].tracks.clear();
        copy().validate().unwrap();
        for (at, bad) in bad.into_iter().enumerate() {
            assert!(validate_push(&job(Some(bad), true), &[]).is_err(), "{at}");
        }
    }

    #[test]
    fn an_encode_names_the_file_it_reads_and_a_build_names_none() {
        for good in [pass(encode(), Some(uses())), pass(PassSpec::title_build(), None)] {
            validate_push(&good, &[]).unwrap();
            let json = serde_json::to_vec(&good).unwrap();
            assert_eq!(serde_json::from_slice::<Push>(&json).unwrap(), good);
        }
        for bad in [pass(PassSpec::title_build(), Some(uses())), pass(copy(), Some(uses()))] {
            assert!(validate_push(&bad, &[]).is_err());
        }
        let mut no_rate = uses();
        no_rate.phases[0].grid.sample_rate = 0;
        assert!(validate_push(&pass(encode(), Some(no_rate)), &[]).is_err());
    }

    /// Neither side sends a peer from before this anything it does not know.
    #[test]
    fn a_message_without_a_title_is_as_it_was() {
        for push in [job(None, true), pass(encode(), None)] {
            assert!(serde_json::to_value(&push).unwrap().get("title").is_none());
        }
        // What a worker from before this makes of the pass kind, were it sent.
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum OldKind {
            Remux,
            #[serde(other)]
            Unknown,
        }
        let kind = serde_json::to_value(PassSpec::title_build()).unwrap()["kind"].take();
        assert_eq!(kind, "title_build");
        assert!(matches!(serde_json::from_value::<OldKind>(kind).unwrap(), OldKind::Unknown));
        assert!(matches!(serde_json::from_value::<OldKind>("remux".into()).unwrap(), OldKind::Remux));
        let newer = serde_json::from_str::<PhaseFound>(r#"{"found":"something_new","ms":3}"#).unwrap();
        assert_eq!(newer, PhaseFound::Unknown);
        assert_eq!(serde_json::from_str::<PassEnd>(r#""PASS_SOMETHING_NEW""#).unwrap(), PassEnd::Unknown);
    }

    #[test]
    fn facts_are_bounded() {
        let good = TitleFacts {
            file: TitleFile { size: 9, blake3: [3; 32] },
            analysis: serde_json::json!({"duration": 1}),
            edges: vec![TitleEdges { track: 1, first_ns: Some(0), first_key_ns: None, last_ns: None }],
            grids: vec![StreamGrid { stream: 1, grid: grid() }],
        };
        good.validate().unwrap();
        let json = serde_json::to_vec(&good).unwrap();
        assert_eq!(serde_json::from_slice::<TitleFacts>(&json).unwrap(), good);
        let mut bad = vec![good; 5];
        bad[0].file.size = 0;
        bad[1].analysis = serde_json::Value::Null;
        bad[2].analysis = serde_json::json!({"a": "a".repeat(MAX_TITLE_ANALYSIS)});
        bad[3].edges = vec![bad[3].edges[0]; MAX_TITLE_TRACKS + 1];
        bad[4].grids[0].grid.spacing = 0;
        for (at, bad) in bad.iter().enumerate() {
            assert!(bad.validate().is_err(), "{at}");
        }
    }
}
