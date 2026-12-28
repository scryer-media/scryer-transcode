//! A disc title this worker puts together from what it kept of a read, and
//! the encodes that read it ([`scryer_transcode_link::kept_title`]).
//!
//! The title is one Matroska file, [`TITLE`], in the job's own folder: each
//! play item is copied by an ordinary remux pass into [`PIECE`] in the run's
//! folder, then appended with the join the core uses for any other title. The
//! file goes with the job's folder, and the piece with the run's; nothing here
//! removes either, and nothing but those two is written.
//!
//! An encode reads the file as a kept read ([`KeptRead`]), so every byte ffmpeg
//! gets was checked against the file's own hashes. It runs only on the file the
//! core named. A file of an earlier process is taken up when it still is that
//! one, else it is made again and compared.
//!
//! The kept read stays claimed while the file is made and while it is encoded:
//! nothing evicts it, and its time is renewed as each pass ends.

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};

use scryer_transcode_link::chunks::ChunkMap;
use scryer_transcode_link::join::{
    AppendPlan, Appender, AudioGrid, ChapterMark, Connection, DolbyVisionLayers, EdgeLimits, GridLimits, InputSource, JoinError, JoinLimits, OutputTrack,
    PhaseFailure, PhaseLimits, PhaseRequest, PlayItem, RangeSource, SeamTolerance, Ticks45k, audio_grid, audio_phase, piece_tracks, track_edges,
};
use scryer_transcode_link::kept::{KeptExtent, KeptSource, KeptSourceFile};
use scryer_transcode_link::kept_title::{KeptTitle, PhaseCheck, PhaseFound, StreamGrid, TitleEdges, TitleFacts, TitleFile, TitleGrid, TitleUse};

use super::kept::KeptCopy;
use super::kept_source::{KeptRead, OpenFiles};
use super::*;
use crate::fsx::private_options;

const LOG: &str = "worker::kept_title";
/// The title's file, in the job's folder.
pub(super) const TITLE: &str = "title.mkv";
/// How far the title's file is, for the appender alone.
const RECORD: &str = "title.rec";
/// The play item being added, in the run's folder.
const PIECE: &str = "piece.mkv";
const IO_BUFFER: usize = 1 << 20;

/// The title of a job, and its file once this process has it.
pub(super) struct TitleWork {
    recipe: KeptTitle,
    made: Mutex<Option<Arc<Made>>>,
    /// The cache of the pass that reads for the title now, or read last.
    reading: Mutex<Option<Arc<JobCache>>>,
}

/// The title's file, open, with its hashes.
struct Made {
    file: Arc<File>,
    map: Arc<ChunkMap>,
    named: TitleFile,
}

impl TitleWork {
    pub fn new(recipe: KeptTitle) -> Self {
        Self { recipe, made: Mutex::default(), reading: Mutex::default() }
    }

    pub fn recipe(&self) -> &KeptTitle {
        &self.recipe
    }

    /// What the last pass read, of the kept files or of the title's.
    pub fn facts(&self) -> scryer_transcode_link::messages::CacheFacts {
        self.reading.locked().as_ref().map(|c| c.facts()).unwrap_or_default()
    }

    /// Close the title's file, so its folder can go.
    pub fn let_go(&self) {
        *self.made.locked() = None;
    }

    fn made(&self) -> Option<Arc<Made>> {
        self.made.locked().clone()
    }
}

/// Where a pass's side stream goes.
#[derive(Default)]
pub(super) enum SideOutput {
    /// To the core.
    #[default]
    Core,
    /// Into a file of a title being made.
    Piece(Piece),
}

pub(super) struct Piece {
    path: PathBuf,
    /// Bytes of the title's source before this play item, and in all.
    before: u64,
    length: u64,
    total: u64,
    /// Why the file could not be written.
    failed: Mutex<Option<io::ErrorKind>>,
}

impl Piece {
    /// Write `out` to the file, to its end or until `stop`.
    pub async fn write(&self, out: &mut (impl tokio::io::AsyncRead + Unpin), watch: &PassWatch, stop: &CancellationToken) -> anyhow::Result<u64> {
        let kept = |e: io::Error| {
            *self.failed.locked() = Some(e.kind());
            anyhow::Error::new(e).context("writing a play item's copy")
        };
        let file = private_options().create(true).truncate(true).open(&self.path).map_err(kept)?;
        let mut file = tokio::io::BufWriter::with_capacity(IO_BUFFER, tokio::fs::File::from_std(file));
        let mut chunk = vec![0u8; UNIT as usize];
        let mut written = 0u64;
        loop {
            let n = tokio::select! {
                n = out.read(&mut chunk) => n?,
                _ = stop.cancelled() => bail!("stopped"),
            };
            if n == 0 {
                break;
            }
            file.write_all(&chunk[..n]).await.map_err(kept)?;
            written += n as u64;
            watch.side_bytes.fetch_add(n as u64, Ordering::Relaxed);
        }
        file.flush().await.map_err(kept)?;
        Ok(written)
    }

    /// How much of the title's source is read once `served` bytes of this play
    /// item are, and all of it. A demuxer may read a part twice.
    pub fn progress(&self, served: u64) -> (u64, u64) {
        ((self.before + served.min(self.length)).min(self.total), self.total)
    }
}

/// A file the join reads, until `stop`; `steps` counts its reads.
struct Watched {
    path: PathBuf,
    steps: Arc<AtomicU64>,
    stop: CancellationToken,
}

struct WatchedRead<'a> {
    file: File,
    of: &'a Watched,
}

impl Read for WatchedRead<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.of.stop.is_cancelled() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        self.of.steps.fetch_add(1, Ordering::Relaxed);
        self.file.read(buf)
    }
}

impl Seek for WatchedRead<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.file.seek(to)
    }
}

impl Watched {
    fn at(&self, offset: u64) -> io::Result<BufReader<WatchedRead<'_>>> {
        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(offset))?;
        Ok(BufReader::with_capacity(IO_BUFFER, WatchedRead { file, of: self }))
    }
}

impl InputSource for Watched {
    fn open(&self) -> io::Result<Box<dyn Read + '_>> {
        Ok(Box::new(self.at(0)?))
    }
}

/// A [`Watched`] file of a known length.
struct Ranged(Watched, u64);

impl RangeSource for Ranged {
    fn length(&self) -> u64 {
        self.1
    }

    fn open_at(&self, offset: u64) -> io::Result<Box<dyn Read + '_>> {
        Ok(Box::new(self.0.at(offset)?))
    }
}

/// How work on the title's file failed.
enum Failed {
    Join(JoinError),
    /// The play item's copy does not hold the tracks the core said it would.
    Tracks {
        found: Vec<String>,
    },
    Io(&'static str, io::Error),
    Analysis(mediaprobe::ProbeError),
    Facts(&'static str),
}

impl From<JoinError> for Failed {
    fn from(e: JoinError) -> Self {
        Self::Join(e)
    }
}

impl Failed {
    /// The end it brings, its code when the end has one, and the words.
    fn end(self) -> (PassEnd, Option<&'static str>, String) {
        let io_end = |kind| if kind == io::ErrorKind::StorageFull { PassEnd::PassTitleNoRoom } else { PassEnd::PassWorkerError };
        match self {
            // The scratch failed, not the title.
            Self::Join(e @ (JoinError::OutputUnwritable { kind } | JoinError::AppendRecordIo { kind } | JoinError::InputUnreadable { kind, .. })) => {
                (io_end(kind), None, format!("adding a play item to the title: {e}"))
            }
            Self::Join(e) => (PassEnd::PassTitleJoinFailed, Some(e.reason()), format!("adding a play item to the title: {e}")),
            Self::Tracks { found } => (
                PassEnd::PassTitleJoinFailed,
                Some(scryer_transcode_link::join::reasons::TRANSCODE_JOIN_APPEND_TRACK_MISMATCH),
                format!("a play item's copy holds the tracks {found:?}, which are not those asked for"),
            ),
            Self::Io(what, e) => (io_end(e.kind()), None, format!("{what} failed ({})", e.kind())),
            Self::Analysis(e) => (PassEnd::PassWorkerError, None, format!("the title's file could not be analysed: {e}")),
            Self::Facts(what) => (PassEnd::PassWorkerError, None, what.to_string()),
        }
    }
}

/// The join's plan for `title`.
fn append_plan(title: &KeptTitle) -> Result<(AppendPlan, Option<DolbyVisionLayers>), Failed> {
    let items = title.items.iter().enumerate().map(|(index, item)| {
        let connection = if index == 0 { Some(Connection::Cut) } else { Connection::from_condition(item.connection) };
        Ok(PlayItem {
            in_time: Ticks45k(u64::from(item.in_45k)),
            out_time: Ticks45k(u64::from(item.out_45k)),
            connection: connection.ok_or(Failed::Facts("a play item has no connection this worker knows"))?,
            tracks: item.tracks.iter().map(|&n| Some(u64::from(n))).collect(),
        })
    });
    let plan = AppendPlan {
        items: items.collect::<Result<_, Failed>>()?,
        tracks: title.tracks.iter().map(|t| OutputTrack { language: t.language.clone(), codec_private: None }).collect(),
        chapters: title.chapters.iter().map(|c| ChapterMark { at: Ticks45k(c.at_45k), name: c.name.clone() }).collect(),
        forced_subtitle: title.forced_subtitle.map(|t| t as usize),
        title: None,
        tolerance: SeamTolerance::default(),
        limits: JoinLimits::default(),
    };
    let layers = title
        .dolby_vision
        .as_ref()
        .map(|l| DolbyVisionLayers { track: l.track as usize, enhancement_layer: l.enhancement.iter().map(|&n| u64::from(n)).collect() });
    Ok((plan, layers))
}

/// The part of `source` from byte `start` on, `length` long, as a source.
fn part(source: &KeptSource, start: u64, length: u64) -> KeptSource {
    let end = start + length;
    let mut at = 0u64;
    let mut extents = Vec::new();
    for e in &source.extents {
        let (from, to) = (at.max(start), (at + e.length).min(end));
        if from < to {
            extents.push(KeptExtent { file: e.file, offset: e.offset + (from - at), length: to - from });
        }
        at += e.length;
    }
    KeptSource { read: source.read, files: source.files.clone(), extents }
}

fn wire_grid(g: AudioGrid) -> TitleGrid {
    TitleGrid { sample_rate: g.sample_rate, spacing: g.spacing, key_offset: g.key_offset, frame: g.frame, first_sample: g.first_sample }
}

fn join_grid(g: TitleGrid) -> AudioGrid {
    AudioGrid { sample_rate: g.sample_rate, spacing: g.spacing, key_offset: g.key_offset, frame: g.frame, first_sample: g.first_sample }
}

fn found(file: &Watched, check: &PhaseCheck) -> PhaseFound {
    let Ok(mut read) = file.at(0) else { return PhaseFound::Unreadable };
    let ask = PhaseRequest { index: check.stream as usize, seek_ms: check.seek_ms, seam_ms: check.seam_ms, grid: join_grid(check.grid) };
    match audio_phase(&mut read, &ask, &JoinLimits::default(), &PhaseLimits::default()) {
        Ok(key_offset) => PhaseFound::At { key_offset },
        Err(PhaseFailure::SeekEarlier { before_ms }) => PhaseFound::SeekBefore { ms: before_ms },
        Err(PhaseFailure::NoCues) => PhaseFound::NoCues,
        Err(PhaseFailure::Unreadable(_)) => PhaseFound::Unreadable,
        Err(PhaseFailure::NoSuchTrack | PhaseFailure::SmallBreak | PhaseFailure::NoKey | PhaseFailure::TooFar) => PhaseFound::Broken,
    }
}

/// What the core reads itself of any other source it plans an encode of.
fn read_facts(file: Watched, named: TitleFile, tracks: usize) -> Result<TitleFacts, Failed> {
    let details = mediaprobe::probe(&file.path).map_err(Failed::Analysis)?;
    file.steps.fetch_add(1, Ordering::Relaxed);
    let analysis = serde_json::to_value(details).map_err(|_| Failed::Facts("the title's analysis could not be written"))?;
    let grids = (0..tracks as u32)
        .filter_map(|stream| {
            let grid = audio_grid(file.at(0).ok()?, stream as usize, &JoinLimits::default(), &GridLimits::default()).ok()?;
            Some(StreamGrid { stream, grid: wire_grid(grid) })
        })
        .collect();
    let numbers: Vec<u64> = (1..=tracks as u64).collect();
    let edges = track_edges(&Ranged(file, named.size), &numbers, &JoinLimits::default(), &EdgeLimits::default())
        .map_err(|e| Failed::Io("reading the title's edges", e))?;
    let scale = i64::try_from(edges.timestamp_scale).unwrap_or(i64::MAX);
    let ns = |of: &BTreeMap<u64, i64>, track| of.get(&track).map(|ticks: &i64| ticks.saturating_mul(scale));
    let edges = numbers
        .iter()
        .map(|&track| TitleEdges { track, first_ns: ns(&edges.first, track), first_key_ns: ns(&edges.first_key, track), last_ns: ns(&edges.last, track) })
        .collect();
    let facts = TitleFacts { file: named, analysis, edges, grids };
    facts.validate().map_err(|_| Failed::Facts("the title's facts are out of bounds"))?;
    Ok(facts)
}

type Appending = Appender<File, File>;

impl Worker {
    /// Run a pass of a job whose title this worker makes: make its file, or
    /// encode from it.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_title_pass(
        self: &Arc<Self>,
        h: &Arc<HeldJob>,
        run: u32,
        spec: &PassSpec,
        uses: Option<TitleUse>,
        title: &TitleWork,
        read: &KeptRead,
        dir: &Path,
        report: &mut PassReport,
    ) {
        *title.reading.locked() = None;
        match (spec.kind, uses) {
            (PassKind::TitleBuild, None) => {
                let made = match title.made() {
                    Some(made) => made,
                    None => match self.make_from_kept(h, run, title, read, dir, report).await {
                        Some(made) => made,
                        None => return,
                    },
                };
                let (named, tracks) = (made.named, title.recipe.tracks.len());
                let path = self.job_dir(&h.job).join(TITLE);
                let facts = self.title_work(h, run, "reading the title's facts", report, move |file| read_facts(file, named, tracks), path).await;
                let Some(facts) = facts else { return };
                self.log.job(Level::Info, LOG, &h.job, Some(run), format!("the title's file is made: {} bytes", named.size));
                report.title = Some(facts);
                report.end = PassEnd::PassDone;
            }
            (PassKind::Transcode, Some(uses)) => self.encode_title(h, run, spec, &uses, title, read, dir, report).await,
            _ => {
                report.end = PassEnd::PassRefused;
                report.guard = Some(guard::codes::SPEC.into());
                report.detail = "not a pass of a title this worker makes".into();
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn encode_title(
        self: &Arc<Self>,
        h: &Arc<HeldJob>,
        run: u32,
        spec: &PassSpec,
        uses: &TitleUse,
        title: &TitleWork,
        read: &KeptRead,
        dir: &Path,
        report: &mut PassReport,
    ) {
        let path = self.job_dir(&h.job).join(TITLE);
        let mut made = title.made();
        if made.is_none() {
            let Some(left) = self.take_up_title(h, run, &path, uses.file, report).await else { return };
            made = left;
        }
        // Held while the title is encoded, so its time is renewed; the encode
        // needs none of it once the title's file is there.
        let claim = match &made {
            Some(_) => match self.kept.open_kept(read.source().read, Duration::ZERO, &h.cancel).await {
                Ok(copy) => copy,
                Err(_) if h.cancel.is_cancelled() => {
                    report.end = PassEnd::PassCancelled;
                    return;
                }
                Err(_) => None,
            },
            None => {
                let Some(new) = self.make_from_kept(h, run, title, read, dir, report).await else { return };
                made = Some(new);
                self.kept.open_kept(read.source().read, Duration::ZERO, &h.cancel).await.ok().flatten()
            }
        };
        if let Some(made) = made {
            *title.made.locked() = Some(made.clone());
            self.encode_made(h, run, (spec, uses), title, read.source().read, &made, path, dir, report).await;
        }
        if let Some(copy) = claim {
            let _ = tokio::task::spawn_blocking(move || copy.close(false, false)).await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn encode_made(
        self: &Arc<Self>,
        h: &Arc<HeldJob>,
        run: u32,
        (spec, uses): (&PassSpec, &TitleUse),
        title: &TitleWork,
        id: scryer_transcode_link::chunks::ReadId,
        made: &Made,
        path: PathBuf,
        dir: &Path,
        report: &mut PassReport,
    ) {
        if made.named != uses.file {
            let why = format!("the title's file is {} bytes and not the one the core named, of {} bytes", made.named.size, uses.file.size);
            return self.title_failed(h, run, (PassEnd::PassTitleChanged, None, why), report);
        }
        if !uses.phases.is_empty() {
            let checks = uses.phases.clone();
            let all = move |file: Watched| Ok(checks.iter().map(|check| found(&file, check)).collect::<Vec<_>>());
            let Some(phases) = self.title_work(h, run, "reading where the title's audio starts", report, all, path).await else { return };
            if uses.phases.iter().zip(&phases).any(|(check, found)| *found != PhaseFound::At { key_offset: check.key_offset }) {
                report.phases = phases;
                return self.title_failed(h, run, (PassEnd::PassAudioPhase, None, "the title's audio does not start where the pass took it to".into()), report);
            }
        }
        let named = made.named;
        let source = KeptSource {
            read: id,
            files: vec![KeptSourceFile { index: 0, size: named.size, blake3: named.blake3 }],
            extents: vec![KeptExtent { file: 0, offset: 0, length: named.size }],
        };
        let files = Arc::new(OpenFiles { files: vec![(made.file.clone(), made.map.clone())] });
        let damaged = self.run_part(h, run, spec, title, (source, named.size), files, SideOutput::Core, dir, report).await;
        if let Some((_, chunk)) = damaged {
            // Made again by the next pass.
            *title.made.locked() = None;
            self.title_failed(h, run, (PassEnd::PassSourceFailed, None, format!("the title's file is damaged at chunk {chunk}")), report);
        }
    }

    /// The file an earlier process left, when it is the one the core named.
    /// `None`: the pass has ended.
    async fn take_up_title(&self, h: &HeldJob, run: u32, path: &Path, named: TitleFile, report: &mut PassReport) -> Option<Option<Arc<Made>>> {
        let same_size = {
            let path = path.to_path_buf();
            tokio::task::spawn_blocking(move || std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() == named.size)).await.unwrap_or(false)
        };
        if !same_size {
            return Some(None);
        }
        let made = self.title_work(h, run, "checking the title's file", report, |file| hashed(&file), path.to_path_buf()).await?;
        Some((made.named == named).then(|| Arc::new(made)))
    }

    /// Make the title's file from the kept read, which is claimed for as long.
    /// `None`: the pass has ended.
    async fn make_from_kept(
        self: &Arc<Self>,
        h: &Arc<HeldJob>,
        run: u32,
        title: &TitleWork,
        read: &KeptRead,
        dir: &Path,
        report: &mut PassReport,
    ) -> Option<Arc<Made>> {
        let (copy, files) = self.take_kept(h, run, read, report).await?;
        let made = self.make_title(h, run, title, read.source(), &files, dir, report).await.map(Arc::new);
        drop(files);
        close(copy).await;
        title.made.locked().clone_from(&made);
        made
    }

    #[allow(clippy::too_many_arguments)]
    async fn make_title(
        self: &Arc<Self>,
        h: &Arc<HeldJob>,
        run: u32,
        title: &TitleWork,
        source: &KeptSource,
        files: &Arc<OpenFiles>,
        dir: &Path,
        report: &mut PassReport,
    ) -> Option<Made> {
        let recipe = &title.recipe;
        let total: u64 = recipe.items.iter().map(|i| i.bytes).sum();
        let largest = recipe.items.iter().map(|i| i.bytes).max().unwrap_or(0);
        let folder = self.job_dir(&h.job);
        let path = folder.join(TITLE);
        let plan = append_plan(recipe);
        let (record, run_dir) = (folder.join(RECORD), dir.to_path_buf());
        // Emptied first: what was made of it before is not room it needs.
        let open = move |out: Watched| -> Result<Appending, Failed> {
            let (plan, layers) = plan?;
            let io = |e| Failed::Io("making the title's file", e);
            private_dir(&folder).map_err(io)?;
            private_dir(&run_dir).map_err(io)?;
            let new = |path: &Path| private_options().read(true).create(true).truncate(true).open(path).map_err(io);
            Ok(Appender::open_layered(plan, layers, new(&out.path)?, new(&record)?)?)
        };
        let mut appender = self.title_work(h, run, "making the title's file", report, open, path.clone()).await?;
        // Each play item's copy, and the title, is no larger than its source.
        let need = total.saturating_add(largest).saturating_add(self.cfg.scratch_floor_bytes);
        if let Err((end, why)) = self.room(need).await {
            let end = if end == PassEnd::PassScratchLow { PassEnd::PassTitleNoRoom } else { end };
            let why = why.map_or_else(|| "the room for the title's file could not be found out".to_string(), |w| w.to_string());
            self.title_failed(h, run, (end, None, why), report);
            return None;
        }
        let mut before = 0u64;
        for item in &recipe.items {
            let piece = dir.join(PIECE);
            let side = SideOutput::Piece(Piece { path: piece.clone(), before, length: item.bytes, total, failed: Mutex::default() });
            let item_source = (part(source, before, item.bytes), item.bytes);
            if let Some((file, chunk)) = self.run_part(h, run, &item.copy, title, item_source, files.clone(), side, dir, report).await {
                let index = source.files.get(file).map_or(0, |f| f.index);
                return self.no_kept_source(h, run, PassEnd::PassKeptDamaged, format!("kept file {index} is damaged at chunk {chunk}"), report);
            }
            if report.end != PassEnd::PassDone {
                return None;
            }
            let codecs = item.codecs.clone();
            let add = move |piece: Watched| -> Result<Appending, Failed> {
                check_tracks(&piece, &codecs)?;
                appender.append(&piece)?;
                Ok(appender)
            };
            appender = self.title_work(h, run, "adding a play item to the title", report, add, piece).await?;
            before += item.bytes;
        }
        let finish = move |file: Watched| {
            appender.finish()?;
            hashed(&file)
        };
        self.title_work(h, run, "finishing the title's file", report, finish, path).await
    }

    /// Run `spec` on part of a title's source, or on its file, as any pass
    /// runs. The chunk that brought its end, when a kept file is damaged.
    #[allow(clippy::too_many_arguments)]
    async fn run_part(
        self: &Arc<Self>,
        h: &Arc<HeldJob>,
        run: u32,
        spec: &PassSpec,
        title: &TitleWork,
        (source, size): (KeptSource, u64),
        files: Arc<OpenFiles>,
        side: SideOutput,
        dir: &Path,
        report: &mut PassReport,
    ) -> Option<(usize, u32)> {
        let read = Arc::new(KeptRead::new(source));
        read.take_open(Some(files));
        let bounds = CacheBounds {
            cap_units: self.cfg.cache_units,
            slice_units: DEFAULT_SLICE_UNITS.max(1),
            data_wait: self.cfg.timeouts.data_wait,
            local: true,
            floor_bytes: self.cfg.scratch_floor_bytes,
        };
        let cache = JobCache::new(&h.job, "title", size, bounds, self.spill_dir(&h.job), read.clone(), self.log.clone());
        *title.reading.locked() = Some(cache.clone());
        let part = Arc::new(HeldJob {
            job: h.job.clone(),
            source: JobSource::Kept { cache: cache.clone(), read: read.clone(), title: None },
            cancel: h.cancel.clone(),
            run: watch::channel(Some(run)).0,
            mapped_failed: AtomicBool::new(false),
            reader: h.reader.clone(),
            stuck: Mutex::new(None),
            replaced: None,
            side,
        });
        self.run_file_pass(&part, run, spec, None, dir, report).await;
        let stuck = part.stuck.locked().take();
        if let Some(stuck) = stuck {
            h.linger(stuck);
        }
        cache.close(true);
        if let (SideOutput::Piece(piece), PassEnd::PassUploadFailed) = (&part.side, report.end) {
            let kind = piece.failed.locked().take();
            report.end = if kind == Some(io::ErrorKind::StorageFull) { PassEnd::PassTitleNoRoom } else { PassEnd::PassWorkerError };
        }
        let damaged = read.damage(report.end);
        read.take_open(None);
        damaged
    }

    /// Run `work` with the title's file, or a play item's, supervised as a pass
    /// is. `None`: it failed or was stopped, and the pass has ended.
    async fn title_work<T: Send + 'static>(
        &self,
        h: &HeldJob,
        run: u32,
        what: &str,
        report: &mut PassReport,
        work: impl FnOnce(Watched) -> Result<T, Failed> + Send + 'static,
        path: PathBuf,
    ) -> Option<T> {
        let steps = Arc::new(AtomicU64::new(0));
        let counted = steps.clone();
        let work = Work::blocking(move |stop| work(Watched { path, steps: counted, stop: stop.clone() }));
        match self.supervise_work(h, what, work, &CancellationToken::new(), None, || [steps.load(Ordering::Relaxed), 0]).await {
            Ok(Ok(done)) => Some(done),
            Ok(Err(failed)) => {
                self.title_failed(h, run, failed.end(), report);
                None
            }
            Err(end) => {
                self.title_failed(h, run, (end, None, format!("{what} was stopped")), report);
                None
            }
        }
    }

    fn title_failed(&self, h: &HeldJob, run: u32, (end, fault, why): (PassEnd, Option<&'static str>, String), report: &mut PassReport) {
        let _: Option<()> = self.no_kept_source(h, run, end, why, report);
        report.fault = fault.map(Into::into);
    }
}

async fn close(copy: KeptCopy) {
    let _ = tokio::task::spawn_blocking(move || copy.close(false, false)).await;
}

/// The title's file as it is now, with the hashes of its chunks.
fn hashed(file: &Watched) -> Result<Made, Failed> {
    let io = |e| Failed::Io("reading the title's file", e);
    let open = File::open(&file.path).map_err(io)?;
    let size = open.metadata().map_err(io)?.len();
    let step = || {
        file.steps.fetch_add(1, Ordering::Relaxed);
        file.stop.is_cancelled()
    };
    let (map, _) = kept::hash_file(&open, size, step).map_err(io)?;
    let blake3 = map.root().ok_or(Failed::Facts("the title's file has no hash"))?;
    Ok(Made { file: Arc::new(open), map: Arc::new(map), named: TitleFile { size, blake3 } })
}

/// The copy holds the tracks the core expects of it.
fn check_tracks(piece: &Watched, codecs: &[String]) -> Result<(), Failed> {
    let mut found = piece_tracks(piece, &JoinLimits::default())?;
    found.sort_by_key(|t| t.number);
    let numbered = found.iter().zip(1u64..).all(|(t, n)| t.number == n);
    if !numbered || !found.iter().map(|t| &t.codec_id).eq(codecs) {
        return Err(Failed::Tracks { found: found.into_iter().map(|t| t.codec_id).collect() });
    }
    Ok(())
}
