//! The menu of a Blu-ray or a DVD, from the disc's files on this host to the
//! frame of finished pages ([`scryer_transcode_link::menu_pages`]).
//!
//! The menu is parsed and drawn on a blocking thread
//! ([`scryer_transcode_menu::disc_pages`]), over frames the worker's own
//! ffmpeg decodes. A DVD's commands are run in between
//! ([`scryer_transcode_menu::dvd_walk`]): only that says what its buttons lead
//! to. Then every button's words are read by that ffmpeg, off the buttons'
//! pictures and off the frames. Each phase logs how long it took. The drive is not
//! used: the files are those of the menu fetched ahead, those a read still
//! going on has here already, or a finished read's ([`Files`]).
//!
//! What a pass gives this: the disc's files, the language to show a DVD's
//! menu in, the time left ([`MenuTime`]) and a folder of its own for working
//! files. Those are removed as soon as they are read; the pass removes the
//! folder.
//!
//! Bounds, besides the drawing's and the text pass's own: [`FRAME_BOUND`] a
//! frame and [`FRAMES_BOUND`] for all, [`MAX_EXTENT_BYTES`] of scratch for
//! the sectors of a DVD's clip, and [`REEL_PIXELS`] of pictures held to be
//! read, on top of the drawing's one page.

use std::io::{Read, Seek, SeekFrom, Write};

use mediaprobe::{DiscFolder, DiscFolderEntry, DiscMenu, DiscMenuStatus, DiscMetadata, DiscSelection, ProbeOptions, probe_disc_folder};
use scryer_transcode_command::menu_frames::{FrameMatrix, MenuFrameRead, translate_menu_frame};
use scryer_transcode_command::menu_text::{MAX_MENU_FRAME_MS, MAX_MENU_FRAMES, MAX_MENU_PICTURES, MenuArea, MenuFrame, MenuLanguage, MenuText, Reel, Rgba};
use scryer_transcode_command::{InputVideoCodec, Source, SourceFormat, Stills, Tonemap, TonemapSource, translate_sample};
use scryer_transcode_link::checkin::ProbeFailure;
use scryer_transcode_link::early_previews::{EarlyPreviewFault, STILL_WIDTH};
use scryer_transcode_link::menu_clips::MENU_WORK_BOUND;
use scryer_transcode_link::menu_pages::{MenuPagesFault, MenuPagesSource, MenuPagesState, NoPage};
use scryer_transcode_link::navigation_fault::{IoFault, IoFaultKind, NavigationFault, NavigationFaultKind};
use scryer_transcode_menu::disc_pages::{
    AreasToRead, Clip, DRAWING_BOUND, DiscMenuKind, DiscPages, Encoded, Files, FrameAsk, FrameFault, FrameSource, Stopped, Work as Drawing, make, menu_hash,
};
use scryer_transcode_menu::dvd_walk::{Bound, Outcome, Walked, walk};
use scryer_transcode_menu::{ColourMatrix, MenuRect, Picture};
use scryer_transcode_optical::io_fault;
use scryer_transcode_optical::menu::read_menu;
use scryer_transcode_optical::menu_clips::samples::SampleStream;

use super::*;

pub(super) const LOG: &str = "worker::optical::menu_pages";
/// How long one page's frame, or one early preview's still, may take.
pub(super) const FRAME_BOUND: Duration = Duration::from_secs(30);
/// How long all the pages' frames may take. What is past it is not decoded,
/// and those pages come without their frame.
const FRAMES_BOUND: Duration = Duration::from_secs(300);
/// The most pixels of the pictures waiting for a reel.
const REEL_PIXELS: usize = 4 << 20;
/// The most of a DVD's clip that is copied for ffmpeg to read.
const MAX_EXTENT_BYTES: u64 = 256 << 20;
/// What of it is copied besides what plays up to the frame.
const EXTENT_LEAD_BYTES: u64 = 8 << 20;
/// The highest rate of a DVD's video objects, 10.08 Mb/s, in bytes a
/// millisecond.
const DVD_BYTES_PER_MS: u64 = 1260;

/// The time one pass's menu work has, [`MENU_WORK_BOUND`] from its start.
#[derive(Debug, Clone, Copy)]
pub(super) struct MenuTime {
    by: Instant,
}

impl MenuTime {
    pub(super) fn start() -> Self {
        Self::of(MENU_WORK_BOUND)
    }

    pub(super) fn of(bound: Duration) -> Self {
        Self { by: Instant::now() + bound }
    }

    pub(super) fn left(self) -> Duration {
        self.by.saturating_duration_since(Instant::now())
    }

    /// When following the menu must be done, a parser's work or a Java
    /// program's: half of what is left, so that there is time to draw it.
    pub(super) fn followed_by(self) -> Instant {
        Instant::now() + self.left() / 2
    }

    /// When its words must be read: within `bound`, one text pass's.
    pub(super) fn read_by(self, bound: Duration) -> Instant {
        Instant::now() + bound.min(self.left())
    }
}

/// A menu's finished pages.
pub(super) struct MenuPagesMade {
    pub state: MenuPagesState,
    /// [`scryer_transcode_link::menu_pages::encode`]'s.
    pub frame: Vec<u8>,
}

/// Why there are none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum NoMenuPages {
    /// The menu is a Java program: that is [`Worker::java_pages`]'s.
    Java,
    Fault(NoPage),
}

/// The worker's ffmpeg, as its probes found it.
pub(super) struct Tools {
    ffmpeg: PathBuf,
    devices: HashMap<String, String>,
    release: Option<scryer_transcode_command::FfmpegRelease>,
    fork: Option<scryer_transcode_command::ForkLevel>,
    /// Each listing, when it was read.
    filters: Option<Vec<String>>,
    decoders: Option<Vec<String>>,
    encoders: Option<Vec<String>>,
    muxers: Option<Vec<String>>,
    conversions: Vec<probe::DeviceConversion>,
}

/// A pass over the file `source`, as it is.
fn over(source: Source, kind: PassKind) -> guard::PassSpec {
    guard::PassSpec {
        source: Some(source),
        threads: None,
        video: None,
        tracks: vec![],
        attachments: false,
        covers: false,
        kind,
        audio_arguments: vec![],
        length_us: None,
        disc_read: None,
        title_read: None,
        range_read: None,
        stills: None,
        preview_clip: None,
        menu_text: None,
        compare: None,
    }
}

impl Tools {
    fn context<'a>(&'a self, path: &'a str, filters: Option<&'a [String]>) -> PassContext<'a> {
        PassContext {
            input: Input::File(path),
            devices: &self.devices,
            filters: filters.map_or(Filters::Unknown, Filters::Listed),
            decoders: self.decoders.as_deref().map_or(Codecs::Unknown, Codecs::Listed),
            encoders: self.encoders.as_deref().map_or(Codecs::Unknown, Codecs::Listed),
            fork: self.fork,
        }
    }

    /// One frame of the clip in the file at `path`, its bytes checked for
    /// their number.
    pub(super) async fn frame(&self, path: &Path, read: &MenuFrameRead, stop: &CancellationToken, bound: Duration) -> Result<Vec<u8>, FrameFault> {
        // An argument of ffmpeg's is text.
        let path = path.to_str().ok_or(FrameFault::Unsupported)?;
        let command = translate_menu_frame(read, &self.context(path, self.filters.as_deref()), self.muxers.as_deref()).map_err(|_| FrameFault::Unsupported)?;
        let deadline = tokio::time::Instant::now() + bound;
        // One more than a frame has shows one that is too large.
        let bytes = probe::field_read(&self.ffmpeg, &command.argv, read.length() + 1, None, stop, deadline).await.map_err(|ended| match ended {
            probe::FieldReadStop::Cancelled => FrameFault::Stopped,
            probe::FieldReadStop::OutOfTime => FrameFault::TimedOut,
            probe::FieldReadStop::Failed(_) => FrameFault::NotDecoded,
        })?;
        match bytes.len() {
            0 => Err(FrameFault::NotDecoded),
            length if length == read.length() => Ok(bytes),
            _ => Err(FrameFault::WrongSize),
        }
    }

    /// What the pictures and areas of `text` say, its reel or its clip the
    /// file at `path`.
    pub(super) async fn text(&self, path: &Path, text: MenuText, cancel: &CancellationToken, bound: Duration) -> Result<Vec<PictureText>, Measured> {
        let path = path.to_str().ok_or(Measured::Failed(ProbeFailure::SpawnFailed))?;
        let reel = Source { format: Reel::FORMAT, seek_cs: 0, probe: None, video_codec: None };
        let spec = guard::PassSpec { menu_text: Some(text), ..over(reel, PassKind::MenuText) };
        let dialect = Dialect::for_build(self.release, Platform::this_build().os).map_err(Measured::Refused)?;
        let filters = self.filters.as_ref().map(|listed| probe::pass_filters(listed, &dialect, &spec, &self.conversions));
        read_menu_text(&self.ffmpeg, &spec, &self.context(path, filters.as_deref()), self.muxers.as_deref(), None, cancel, bound).await
    }

    /// The first picture of the piece of a title in the file at `path`, left
    /// in the folder `into` as a preview sheet's still is
    /// ([`scryer_transcode_command::still_file`]`(0)`).
    pub(super) async fn sample(
        &self,
        path: &Path,
        into: &Path,
        stream: SampleStream,
        tonemap: Option<Tonemap>,
        cancel: &CancellationToken,
        by: tokio::time::Instant,
    ) -> Result<(), EarlyPreviewFault> {
        use EarlyPreviewFault as Fault;
        // ffmpeg runs in another folder. An argument of its is text.
        let path = std::path::absolute(path).map_err(|_| Fault::HelperFailed)?;
        let path = path.to_str().ok_or(Fault::HelperFailed)?;
        let (format, video_codec) = match stream {
            SampleStream::Transport => (SourceFormat::Mpegts, None),
            SampleStream::Program => (SourceFormat::Mpeg, Some(InputVideoCodec::Mpeg2video)),
        };
        let stills = Stills { frames: vec![0], tile: None, width: Some(STILL_WIDTH), tonemap };
        let spec = guard::PassSpec { stills: Some(stills), ..over(Source { format, seek_cs: 0, probe: None, video_codec }, PassKind::Stills) };
        let dialect = Dialect::for_build(self.release, Platform::this_build().os).map_err(|_| Fault::NotSupported)?;
        let filters = self.filters.as_ref().map(|listed| probe::pass_filters(listed, &dialect, &spec, &self.conversions));
        let command = translate_sample(&spec, &dialect, &self.context(path, filters.as_deref()), self.muxers.as_deref()).map_err(|_| Fault::NotSupported)?;
        probe::made_in(&self.ffmpeg, &command.argv, into, cancel, by).await.map_err(|ended| match ended {
            probe::FieldReadStop::Cancelled => Fault::Stopped,
            probe::FieldReadStop::OutOfTime => Fault::TimedOut,
            probe::FieldReadStop::Failed(_) => Fault::NotDecoded,
        })
    }
}

/// The disc's files as the parser reads them. Each read counts as progress,
/// and none is made once the pass is stopped or the parser's time is up.
struct Parsed<'a> {
    files: &'a mut Files,
    stop: &'a dyn Fn() -> bool,
    /// The first file that is there and could not be read.
    unread: Option<NavigationFault>,
}

impl Parsed<'_> {
    fn go_on(&self) -> std::io::Result<()> {
        // Not `Interrupted`, which a reader may take as a call to try again.
        if (self.stop)() { Err(std::io::ErrorKind::TimedOut.into()) } else { Ok(()) }
    }
}

impl DiscFolder for Parsed<'_> {
    fn list(&mut self, dir: &str) -> std::io::Result<Vec<DiscFolderEntry>> {
        self.go_on()?;
        Ok(self.files.list(dir)?.into_iter().map(|(name, len)| DiscFolderEntry { name, len }).collect())
    }

    fn read_at(&mut self, file: &str, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        self.go_on()?;
        let read = self.files.read_at(file, offset, buf);
        if let Err(error) = &read
            && error.kind() != std::io::ErrorKind::NotFound
            && self.unread.is_none()
        {
            let fault = NavigationFault { offset: Some(offset), io: Some(io_fault(error)), ..NavigationFault::new(NavigationFaultKind::FileNotRead) };
            self.unread = Some(fault.naming(file));
        }
        read
    }
}

/// The file that holds a page's clip and nothing else: the disc's own, or
/// one at `copy` with the clip's sectors, as far as the frame at `time_ms`
/// needs. ffmpeg would read on past the sectors into another clip.
struct ClipFile {
    path: PathBuf,
    copied: bool,
}

impl ClipFile {
    fn of(files: &mut Files, clip: &Clip<'_>, time_ms: u32, copy: PathBuf, stop: &dyn Fn() -> bool) -> Result<Self, FrameFault> {
        let whole = files.file(clip.file).map_err(|_| FrameFault::ClipMissing)?;
        let Some(length) = clip.length else { return Ok(Self { path: whole, copied: false }) };
        let mut from = std::fs::File::open(whole).map_err(|_| FrameFault::ClipMissing)?;
        let there = from.metadata().map_err(|_| FrameFault::ClipMissing)?.len();
        if clip.at.checked_add(length).is_none_or(|end| end > there) {
            return Err(FrameFault::ClipMissing);
        }
        let mut left = length.min(EXTENT_LEAD_BYTES + u64::from(time_ms.min(MAX_MENU_FRAME_MS)) * DVD_BYTES_PER_MS).min(MAX_EXTENT_BYTES);
        from.seek(SeekFrom::Start(clip.at)).map_err(|_| FrameFault::ClipMissing)?;
        // From here the copy is removed whatever comes of it.
        let made = Self { path: copy, copied: true };
        let mut to = std::fs::File::create(&made.path).map_err(|_| FrameFault::NotDecoded)?;
        let mut block = vec![0; 1 << 20];
        while left > 0 {
            if stop() {
                return Err(FrameFault::Stopped);
            }
            let size = usize::try_from(left).map_or(block.len(), |left| left.min(block.len()));
            let read = from.read(&mut block[..size]).map_err(|_| FrameFault::ClipMissing)?;
            if read == 0 {
                return Err(FrameFault::ClipMissing);
            }
            to.write_all(&block[..read]).map_err(|_| FrameFault::NotDecoded)?;
            left -= read as u64;
        }
        Ok(made)
    }
}

impl Drop for ClipFile {
    fn drop(&mut self) {
        if self.copied {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// The frames of the pages, decoded by the worker's ffmpeg from a blocking
/// thread.
struct Decoder<'a> {
    tools: &'a Tools,
    files: &'a mut Files,
    dir: &'a Path,
    /// The disc is an Ultra HD one, whose clips may be HDR.
    uhd: bool,
    /// How each clip that was looked at is mapped to SDR.
    tonemaps: HashMap<String, Option<TonemapSource>>,
    runtime: tokio::runtime::Handle,
    token: &'a CancellationToken,
    stop: &'a dyn Fn() -> bool,
    /// What is left of [`FRAMES_BOUND`].
    left: Duration,
    /// How many were asked for.
    asked: usize,
}

impl Decoder<'_> {
    /// The mapping the video of the clip `name`, at `path`, needs. A menu
    /// of an Ultra HD disc may well be SDR.
    fn tonemap(&mut self, name: &str, path: &Path) -> Option<Tonemap> {
        if !self.uhd {
            return None;
        }
        if !self.tonemaps.contains_key(name) {
            self.tonemaps.insert(name.to_owned(), transfer(path));
        }
        self.tonemaps.get(name).copied().flatten().map(|source| Tonemap { source, peak_nits: None })
    }
}

/// How the video in the file at `path` is mapped to SDR, if it has to be.
pub(super) fn tonemap_of(path: &Path) -> Option<Tonemap> {
    transfer(path).map(|source| Tonemap { source, peak_nits: None })
}

/// The HDR transfer of the video in the file at `path`; none when it has
/// none, or does not say.
fn transfer(path: &Path) -> Option<TonemapSource> {
    let found = mediaprobe::probe(path).ok()?;
    let hdr = &found.selected_video()?.metadata.hdr;
    let is = |known: Option<bool>| known == Some(true);
    if is(hdr.hlg) {
        Some(TonemapSource::Hlg)
    } else if is(hdr.pq) || is(hdr.hdr10) || is(hdr.hdr10plus) {
        Some(TonemapSource::Pq)
    } else {
        None
    }
}

impl FrameSource for Decoder<'_> {
    fn frame(&mut self, ask: &FrameAsk<'_>) -> Result<Picture, FrameFault> {
        if self.left.is_zero() {
            return Err(FrameFault::TimedOut);
        }
        self.asked += 1;
        let started = Instant::now();
        let clip = Clip::of(ask.clip).ok_or(FrameFault::ClipName)?;
        let file = ClipFile::of(self.files, &clip, ask.time_ms, self.dir.join("menu-clip"), self.stop)?;
        let read = MenuFrameRead {
            source: clip.source(),
            time_ms: ask.time_ms,
            width: ask.width,
            height: ask.height,
            matrix: match ask.matrix {
                ColourMatrix::Bt601 => FrameMatrix::Bt601,
                ColourMatrix::Bt709 => FrameMatrix::Bt709,
            },
            tonemap: self.tonemap(clip.file, &file.path),
        };
        let frame = self.runtime.block_on(self.tools.frame(&file.path, &read, self.token, FRAME_BOUND.min(self.left)));
        self.left = self.left.saturating_sub(started.elapsed());
        Ok(Picture { width: ask.width, height: ask.height, rgba: frame? })
    }
}

/// Pictures waiting in the run's folder to be read.
pub(super) struct Waiting {
    pub file: PathBuf,
    pub text: MenuText,
    /// The number of each picture, as its drawing gave it.
    pub numbers: Vec<usize>,
}

/// Collects the pictures to read and leaves them in the run's folder a reel
/// at a time.
struct Reels {
    dir: PathBuf,
    waiting: Vec<(usize, Picture)>,
    pixels: usize,
    reels: Vec<Waiting>,
    /// Pictures that were taken, at most [`MAX_MENU_PICTURES`], and half as
    /// many of buttons that lead to no title.
    taken: usize,
    /// Pictures past that, or that the folder did not take.
    unread: usize,
}

impl Reels {
    fn new(dir: &Path) -> Self {
        Self { dir: dir.to_path_buf(), waiting: Vec::new(), pixels: 0, reels: Vec::new(), taken: 0, unread: 0 }
    }

    fn take(&mut self, number: usize, picture: &Picture, of_title: bool) {
        if self.taken >= if of_title { MAX_MENU_PICTURES } else { MAX_MENU_PICTURES / 2 } {
            self.unread += 1;
            return;
        }
        let pixels = usize::from(picture.width) * usize::from(picture.height);
        if self.pixels + pixels > REEL_PIXELS {
            self.flush();
        }
        self.taken += 1;
        self.pixels += pixels;
        self.waiting.push((number, picture.clone()));
    }

    fn flush(&mut self) {
        self.pixels = 0;
        let waiting = std::mem::take(&mut self.waiting);
        let pictures = waiting.iter().map(|(_, picture)| Rgba { width: picture.width.into(), height: picture.height.into(), pixels: &picture.rgba });
        // What is blank or too large to be a line of text has no frame.
        let Some(reel) = Reel::of(pictures) else { return };
        let file = self.dir.join(format!("menu-reel-{}", self.reels.len()));
        if std::fs::write(&file, &reel.data).is_err() {
            let _ = std::fs::remove_file(&file);
            self.unread += reel.frames.len();
            return;
        }
        let numbers = reel.frames.iter().filter_map(|at| waiting.get(*at)).map(|(number, _)| *number).collect();
        self.reels.push(Waiting { file, text: reel.menu_text(MenuLanguage::default()), numbers });
    }
}

struct Drawn {
    pages: DiscPages,
    pictures: Encoded,
    menu_hash: [u8; 32],
    reels: Vec<Waiting>,
    unread: usize,
    files: Files,
    took: Took,
}

/// How long the phases of a drawing took, and on what.
struct Took {
    parsing: Duration,
    /// Running a DVD's commands; `None` for the walk of a disc whose titles
    /// could not be read.
    walk: Option<(Duration, Option<Walked>)>,
    frames: (usize, Duration),
    /// The rest of the drawing: the pages, and their pictures as WebP.
    pictures: Duration,
}

impl Took {
    /// A line for each bound that ended the running of its commands.
    fn cuts(&self) -> Vec<String> {
        let Some((_, Some(walked))) = &self.walk else { return vec![] };
        let line = |(bound, unsettled): (&Bound, &usize)| {
            let bound = match bound {
                Bound::Visits => "the most pages and titles it looks at",
                Bound::Ways => "the most ways between pages it looks at",
                Bound::Steps => "the most commands it runs",
                Bound::RunSteps => "the most commands it runs for one button",
                Bound::Reading => "the most it reads of the disc",
                Bound::Stopped => "its time, or a cancel",
            };
            format!("running the menu's commands met a bound: {bound}; {unsettled} of {} buttons have no outcome for it", walked.buttons.len())
        };
        walked.cuts.iter().map(line).collect()
    }

    /// A line for each phase.
    fn lines(&self) -> Vec<String> {
        let mut lines = vec![format!("the disc's menu was parsed in {:.1?}", self.parsing)];
        match &self.walk {
            Some((took, Some(walked))) => {
                let settled = walked.buttons.values().filter(|outcome| matches!(outcome, Outcome::Reached(_))).count();
                let (buttons, visits) = (walked.buttons.len(), walked.visits);
                lines.push(format!("its commands were run in {took:.1?}: {visits} pages and titles came up; {settled} of {buttons} buttons have one outcome"));
            }
            Some((took, None)) => lines.push(format!("its commands were not run: the disc's titles could not be read, in {took:.1?}")),
            None => {}
        }
        let (count, took) = self.frames;
        lines.push(format!("{count} frames were asked of its video in {took:.1?}"));
        lines.push(format!("its pictures were drawn and encoded in {:.1?}", self.pictures));
        lines
    }
}

/// The menu's pages can not be drawn, or the pass was stopped.
#[derive(Debug, PartialEq, Eq)]
enum Undrawn {
    Stopped,
    None(NoMenuPages),
}

/// What a drawing is told.
struct Asked {
    dir: PathBuf,
    /// The two-letter code of the language to show the menu in, where the
    /// disc has it.
    language: Option<String>,
    time: MenuTime,
}

/// Parse the menu of `files` and draw it. It counts on `steps` as it goes,
/// and looks at `token` as often.
fn drawn(
    mut files: Files,
    asked: &Asked,
    tools: &Tools,
    runtime: tokio::runtime::Handle,
    token: &CancellationToken,
    steps: &AtomicU64,
) -> Result<Drawn, Undrawn> {
    let stop = || {
        steps.fetch_add(1, Ordering::Relaxed);
        token.is_cancelled()
    };
    let by = asked.time.followed_by();
    let late = || Instant::now() >= by;
    let halt = || stop() || late();
    let parsing = Instant::now();
    let mut folder = Parsed { files: &mut files, stop: &halt, unread: None };
    let (mut menu, disc) = parsed(&mut folder, asked.language.as_deref());
    let (unread, parsing) = (folder.unread, parsing.elapsed());
    if stop() {
        return Err(Undrawn::Stopped);
    }
    let fault = |fault: MenuPagesFault| Err(Undrawn::None(NoMenuPages::Fault(fault.into())));
    let of_file = |fault, file| Err(Undrawn::None(NoMenuPages::Fault(NoPage { fault, file: Some(file) })));
    match menu.status {
        DiscMenuStatus::Unreadable if late() => return fault(MenuPagesFault::LimitReached),
        DiscMenuStatus::Available if menu.pages.is_empty() => return fault(MenuPagesFault::NoPage),
        DiscMenuStatus::Available => {}
        DiscMenuStatus::None => return fault(MenuPagesFault::NoMenu),
        DiscMenuStatus::Java => return Err(Undrawn::None(NoMenuPages::Java)),
        DiscMenuStatus::Unreadable => {
            // The first it asked for ended the parse.
            if let Some(path) = files.missed().first() {
                let io = Some(IoFault { kind: IoFaultKind::NotFound, code: None });
                return of_file(MenuPagesFault::FileMissing, NavigationFault { io, ..NavigationFault::new(NavigationFaultKind::FileNotOpened) }.naming(path));
            }
            return unread.map_or_else(|| fault(MenuPagesFault::MenuMalformed), |file| of_file(MenuPagesFault::FileUnreadable, file));
        }
    }
    let hash = menu_hash(&menu, |menu, into| Ok(serde_json::to_writer(into, menu)?));
    let Ok(menu_hash) = hash else { return fault(MenuPagesFault::Other) };
    // The hash is of the menu as it was read: a walk may end early.
    let walk = (DiscMenuKind::of(&menu) == DiscMenuKind::Dvd).then(|| {
        let started = Instant::now();
        let mut folder = Parsed { files: &mut files, stop: &halt, unread: None };
        let walked = walk(&menu, asked.language.as_deref(), &mut |file, offset, buf| folder.read_at(file, offset, buf), &halt);
        (started.elapsed(), walked)
    });
    let walked = walk.as_ref().and_then(|(_, walked)| walked.as_ref());
    if let Some(walked) = walked {
        walked.amend(&mut menu);
    }
    let languages = playlist_languages(disc.as_ref());
    let uhd = disc.is_some_and(|disc| disc.disc_type == "uhd_bluray");
    let (mut pictures, mut reels) = (Encoded::default(), Reels::new(&asked.dir));
    let started = Instant::now();
    let mut frames =
        Decoder { tools, files: &mut files, dir: &asked.dir, uhd, tonemaps: HashMap::new(), runtime, token, stop: &stop, left: FRAMES_BOUND, asked: 0 };
    let mut pages = make(
        &menu,
        Drawing {
            stop: &stop,
            clock: &|| started.elapsed(),
            bound: DRAWING_BOUND.min(asked.time.left()),
            language: &|playlist| languages.get(&playlist).cloned(),
            frames: &mut frames,
            pictures: &mut pictures,
            read: &mut |number, picture, of_title| reels.take(number, picture, of_title),
        },
    )
    .map_err(|Stopped| Undrawn::Stopped)?;
    let (frames, drawing) = ((frames.asked, FRAMES_BOUND.saturating_sub(frames.left)), started.elapsed());
    if let Some(walked) = walked {
        pages.walked(walked);
    }
    reels.flush();
    if pages.pages.is_empty() {
        return fault(MenuPagesFault::NoPage);
    }
    let language =
        pages.language(|page| page.buttons.iter().any(|button| button.leads_to_title())).map_or(MenuLanguage::default(), |code| MenuLanguage::from_code(&code));
    reels.reels.iter_mut().for_each(|reel| reel.text.language = language);
    let took = Took { parsing, walk, frames, pictures: drawing.saturating_sub(frames.1) };
    Ok(Drawn { pages, pictures, menu_hash, reels: reels.reels, unread: reels.unread, files, took })
}

/// The disc's menu, and what the disc says of its titles.
fn parsed(folder: &mut Parsed<'_>, language: Option<&str>) -> (DiscMenu, Option<DiscMetadata>) {
    let menu = read_menu(folder, language);
    let disc = match menu.status {
        DiscMenuStatus::Available => probe_disc_folder(folder, DiscSelection::default(), &ProbeOptions::default()).disc,
        DiscMenuStatus::None | DiscMenuStatus::Java | DiscMenuStatus::Unreadable => None,
    };
    (menu, disc)
}

/// The language of each Blu-ray playlist's menu graphics: the first one its
/// stream table names.
fn playlist_languages(disc: Option<&DiscMetadata>) -> HashMap<u32, String> {
    let titles = disc.map_or(&[][..], |disc| &disc.titles);
    let language = |title: &mediaprobe::DiscTitle| title.stream_tables.iter().flat_map(|table| &table.menus).find_map(|menu| menu.language.clone());
    titles.iter().filter_map(|title| Some((title.id.parse().ok()?, language(title)?))).collect()
}

/// A page whose frame is read for words, and the areas that are.
#[derive(Debug, PartialEq)]
struct FrameWords {
    page: usize,
    areas: Vec<MenuRect>,
}

/// The frames to read once `taken` pictures are: at most [`MAX_MENU_FRAMES`],
/// and [`MAX_MENU_PICTURES`] pictures and areas together. Those of the buttons
/// themselves go first, and of these the pages' with a button that leads to a
/// title. What is around a page's buttons is read whole or not at all: what
/// one button's areas say is told from the others'.
fn frames_to_read(pages: &DiscPages, taken: usize) -> Vec<FrameWords> {
    let mut left = MAX_MENU_PICTURES.saturating_sub(taken);
    let framed = pages.pages.iter().enumerate().filter(|(_, page)| page.clip.is_some());
    let (first, then): (Vec<_>, Vec<_>) = framed.partition(|(_, page)| page.buttons.iter().any(|button| button.leads_to_title()));
    let mut found = Vec::new();
    for (page, _) in first.into_iter().chain(then) {
        let AreasToRead { own: mut areas, around } = pages.areas_to_read(page);
        areas.truncate(left);
        if !areas.is_empty() && found.len() < MAX_MENU_FRAMES {
            left -= areas.len();
            found.push((FrameWords { page, areas }, around));
        }
    }
    let with_around = |(mut words, around): (FrameWords, Vec<MenuRect>)| {
        if around.len() <= left {
            left -= around.len();
            words.areas.extend(around);
        }
        words
    };
    found.into_iter().map(with_around).collect()
}

impl Worker {
    pub(super) fn tools(&self) -> Tools {
        let f = self.facts.locked();
        let ffmpeg = f.probed.ffmpeg.as_ref().filter(|x| x.found);
        let read = |listing: Listing| ffmpeg.filter(|x| !x.capabilities.unavailable.contains(&listing));
        let names = |codecs: &[checkin::CodecEntry]| codecs.iter().map(|codec| codec.name.clone()).collect::<Vec<_>>();
        Tools {
            ffmpeg: self.cfg.ffmpeg.clone(),
            devices: f.probed.proven.clone(),
            release: ffmpeg.and_then(|x| x.release),
            fork: ffmpeg.and_then(|x| x.fork),
            filters: read(Listing::Filters).map(|x| x.capabilities.filters.clone()),
            decoders: read(Listing::Decoders).map(|x| names(&x.capabilities.decoders)),
            encoders: read(Listing::Encoders).map(|x| names(&x.capabilities.encoders)),
            muxers: read(Listing::Muxers).map(|x| x.capabilities.muxers.clone()),
            conversions: f.probed.conversions.clone(),
        }
    }

    /// The finished pages of the menu in `files`, in `language` (two
    /// letters) where the disc has it and else in the disc's own first one;
    /// or why there are none. `dir` is a folder of the run's for working
    /// files. An error ends the pass.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn menu_pages(
        &self,
        h: &HeldJob,
        run: u32,
        dir: &Path,
        files: Files,
        source: MenuPagesSource,
        language: Option<String>,
        time: MenuTime,
    ) -> Result<Result<MenuPagesMade, NoMenuPages>, PassEnd> {
        let tools = Arc::new(self.tools());
        let steps = Arc::new(AtomicU64::new(0));
        let (counted, with, runtime) = (steps.clone(), tools.clone(), tokio::runtime::Handle::current());
        let asked = Asked { dir: dir.to_path_buf(), language, time };
        let work = Work::blocking(move |stop| drawn(files, &asked, &with, runtime, stop, &counted));
        let ended = self.supervise_work(h, "the disc's menu", work, &CancellationToken::new(), None, || [steps.load(Ordering::Relaxed), 0]).await;
        let Drawn { mut pages, pictures, menu_hash, reels, unread, files, took } = match ended {
            Ok(Ok(drawn)) => drawn,
            Ok(Err(Undrawn::Stopped)) => return Err(PassEnd::PassCancelled),
            Ok(Err(Undrawn::None(why))) => return Ok(Err(why)),
            // The disc's read is none the worse for it, unless it still runs.
            Err(end) if end == PassEnd::PassCancelled || h.stuck.locked().is_some() => return Err(end),
            Err(_) => return Ok(Err(NoMenuPages::Fault(MenuPagesFault::Other.into()))),
        };
        let phase = |line: String| self.log.job(Level::Debug, LOG, &h.job, Some(run), line);
        took.lines().into_iter().for_each(phase);
        took.cuts().into_iter().for_each(|line| self.log.job(Level::Warn, LOG, &h.job, Some(run), line));
        let count = pages.pages.len();
        self.log.job(Level::Info, LOG, &h.job, Some(run), format!("the disc's menu has {count} pages, {} pictures", pictures.0.len()));
        if !pages.missing.is_nothing() || unread > 0 {
            let detail = format!("{:?}; {unread} pictures not kept to be read", pages.missing);
            self.log.job(Level::Warn, LOG, &h.job, Some(run), format!("the disc's menu is missing something: {detail}"));
        }
        let started = Instant::now();
        // Every picture and area is read within the bound of one text pass.
        let deadline = time.read_by(self.cfg.timeouts.menu_text);
        let taken = reels.iter().map(|reel| reel.numbers.len()).sum();
        self.read_menu_reels(h, run, &tools, reels, deadline, |number, text| pages.read_picture(number, &text)).await?;
        self.read_menu_areas(h, run, &tools, dir, files, taken, deadline, &mut pages).await?;
        phase(format!("the words of the disc's menu were read in {:.1?}", started.elapsed()));
        let started = Instant::now();
        let state = pages.state();
        let frame = tokio::task::spawn_blocking(move || pages.frame(&pictures, source, menu_hash)).await.map_err(|_| PassEnd::PassWorkerError)?;
        Ok(match frame {
            Ok(frame) => {
                phase(format!("the pages of the disc's menu were put together in {:.1?}: {} bytes", started.elapsed(), frame.len()));
                Ok(MenuPagesMade { state, frame })
            }
            Err(error) => {
                self.log.job(Level::Warn, LOG, &h.job, Some(run), format!("the disc's menu does not fit a frame: {error}"));
                Err(NoMenuPages::Fault(MenuPagesFault::Other.into()))
            }
        })
    }

    /// Read the pictures of `reels` and tell `said` of each. What a failed read leaves is said to
    /// have failed; what the deadline leaves is not attempted.
    pub(super) async fn read_menu_reels(
        &self,
        h: &HeldJob,
        run: u32,
        tools: &Tools,
        reels: Vec<Waiting>,
        deadline: Instant,
        mut said: impl FnMut(usize, PictureText),
    ) -> Result<(), PassEnd> {
        for Waiting { file, text, numbers } in reels {
            let left = deadline.saturating_duration_since(Instant::now());
            let read = if left.is_zero() { Err(Measured::OutOfTime) } else { tools.text(&file, text, &h.cancel, left).await };
            let _ = tokio::fs::remove_file(&file).await;
            let texts = self.menu_texts(h, run, read, numbers.len())?;
            numbers.into_iter().zip(texts).for_each(|(number, text)| said(number, text));
        }
        Ok(())
    }

    /// Read the areas of the pages' frames that may hold the words of
    /// buttons whose own pictures have none.
    #[allow(clippy::too_many_arguments)]
    async fn read_menu_areas(
        &self,
        h: &HeldJob,
        run: u32,
        tools: &Tools,
        dir: &Path,
        mut files: Files,
        taken: usize,
        deadline: Instant,
        pages: &mut DiscPages,
    ) -> Result<(), PassEnd> {
        let language = pages.language(|page| page.buttons.iter().any(|button| button.leads_to_title()));
        let language = language.map_or(MenuLanguage::default(), |code| MenuLanguage::from_code(&code));
        for FrameWords { page: at, areas } in frames_to_read(pages, taken) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                self.menu_texts(h, run, Err(Measured::OutOfTime), areas.len())?;
                continue;
            }
            let Some(page) = pages.pages.get(at) else { continue };
            let Some((name, time_ms)) = page.clip.clone().filter(|(_, time)| *time <= MAX_MENU_FRAME_MS) else { continue };
            let Some(source) = Clip::of(&name).map(|clip| clip.source()) else { continue };
            let (width, height) = (page.width, page.height);
            let (copy, stop) = (dir.join("menu-clip"), h.cancel.clone());
            let opened = tokio::task::spawn_blocking(move || {
                let clip = Clip::of(&name).ok_or(FrameFault::ClipName);
                let file = clip.and_then(|clip| ClipFile::of(&mut files, &clip, time_ms, copy, &|| stop.is_cancelled()));
                (file, files)
            });
            let (file, given_back) = opened.await.map_err(|_| PassEnd::PassWorkerError)?;
            files = given_back;
            let read = match &file {
                Ok(file) => {
                    let areas = areas.iter().map(|area| MenuArea { x: area.x, y: area.y, width: area.width, height: area.height }).collect();
                    let frame = MenuFrame { at: 0, source, time_ms, width, height, areas };
                    tools.text(&file.path, MenuText { pictures: 0, reel_at: 0, language, frames: vec![frame] }, &h.cancel, left).await
                }
                Err(FrameFault::Stopped) => Err(Measured::Cancelled),
                // The page has no frame either, and says so.
                Err(_) => continue,
            };
            let texts = self.menu_texts(h, run, read, areas.len())?;
            areas.iter().zip(texts).for_each(|(area, text)| pages.read_area(at, *area, &text));
        }
        Ok(())
    }

    /// What `read` says of `count` pictures or areas; nothing for those that
    /// were not attempted. An error when the pass was cancelled.
    fn menu_texts(&self, h: &HeldJob, run: u32, read: Result<Vec<PictureText>, Measured>, count: usize) -> Result<Vec<PictureText>, PassEnd> {
        match read {
            Ok(texts) => Ok(texts),
            Err(Measured::Cancelled) => Err(PassEnd::PassCancelled),
            Err(Measured::OutOfTime | Measured::Refused(_)) => {
                self.log.job(Level::Warn, LOG, &h.job, Some(run), format!("{count} of the menu's readings were not made"));
                Ok(Vec::new())
            }
            Err(Measured::Failed(_)) => {
                self.log.job(Level::Warn, LOG, &h.job, Some(run), format!("{count} of the menu's readings failed"));
                Ok(vec![PictureText::Failed; count])
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use scryer_transcode_menu::disc_pages::{Chain, DiscButton, DiscPage, Missing, Reading, StillFrame, WordsPlace};
    use scryer_transcode_menu::dvd_walk::{Aspect, Shape};
    use scryer_transcode_menu::{MenuTarget, disc_pages};
    use scryer_transcode_optical::menu_fixture::{DVD_MENU, MENU_CLIP, dvd_menu_disc, menu_disc};

    use super::*;

    /// A folder of the test's own, removed when it ends.
    struct Folder(PathBuf);

    impl Folder {
        fn with(name: &str, files: &[(&'static str, Vec<u8>)]) -> Self {
            let folder = Self(std::env::temp_dir().join(format!("scryer-menu-pages-{name}-{}", std::process::id())));
            for (path, data) in files {
                let path = folder.0.join("disc").join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, data).unwrap();
            }
            folder
        }

        fn disc(&self) -> PathBuf {
            self.0.join("disc")
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// An ffmpeg that is not there: every frame fails.
    fn no_ffmpeg() -> Tools {
        Tools {
            ffmpeg: PathBuf::from("/no/such/ffmpeg"),
            devices: HashMap::new(),
            release: None,
            fork: None,
            filters: None,
            decoders: Some(vec!["mpeg2video".into()]),
            encoders: None,
            muxers: None,
            conversions: vec![],
        }
    }

    async fn draw(folder: &Folder, files: Files, token: CancellationToken) -> Result<Drawn, Undrawn> {
        let (asked, runtime) = (Asked { dir: folder.0.clone(), language: None, time: MenuTime::start() }, tokio::runtime::Handle::current());
        tokio::task::spawn_blocking(move || drawn(files, &asked, &no_ffmpeg(), runtime, &token, &AtomicU64::new(0))).await.unwrap()
    }

    #[tokio::test]
    async fn a_menu_is_drawn_without_its_frames_when_ffmpeg_gives_none() {
        for (name, files) in [("bluray", menu_disc(40, 1)), ("dvd", dvd_menu_disc(40, 1))] {
            let folder = Folder::with(name, &files);
            let drawn = draw(&folder, Files::at(folder.disc()), CancellationToken::new()).await.unwrap();
            assert!(!drawn.pages.pages.is_empty(), "{name}");
            for page in &drawn.pages.pages {
                assert!(matches!(page.frame, StillFrame::Failed(FrameFault::NotDecoded)), "{name}: {:?}", page.frame);
                assert!(page.still.is_some(), "{name}");
            }
            // A DVD's commands are run, and its pages have a shape.
            let shape = (name == "dvd").then_some(Shape { aspect: Aspect::Standard, fit: None });
            assert!(drawn.pages.pages.iter().all(|page| page.shape == shape), "{name}");
            assert_eq!(drawn.took.lines().len(), if name == "dvd" { 4 } else { 3 }, "{name}");
            assert_eq!(drawn.took.cuts(), [""; 0], "{name}");
            assert_eq!(drawn.pages.missing.graphics, 0, "{name}");
            let led = drawn.pages.pages.iter().flat_map(|page| &page.buttons).any(|button| button.leads_to_title());
            assert!(led, "{name}");
            assert_eq!(drawn.pages.frame(&drawn.pictures, MenuPagesSource::FinishedRead, drawn.menu_hash).err(), None, "{name}");
            assert!(!folder.0.join("menu-clip").exists(), "{name}: the copied sectors are gone");
        }
    }

    #[tokio::test]
    async fn a_menu_whose_clip_has_not_arrived_is_missing_a_file() {
        let folder = Folder::with("arriving", &menu_disc(40, 1));
        let undrawn = draw(&folder, Files::arriving(folder.disc(), []), CancellationToken::new()).await.err();
        let Some(Undrawn::None(NoMenuPages::Fault(NoPage { fault: MenuPagesFault::FileMissing, file: Some(file) }))) = undrawn else { panic!("{undrawn:?}") };
        assert_eq!((file.kind, file.file.as_deref()), (NavigationFaultKind::FileNotOpened, Some(MENU_CLIP)));
        let here = Files::arriving(folder.disc(), [MENU_CLIP.to_ascii_lowercase()]);
        assert!(draw(&folder, here, CancellationToken::new()).await.is_ok());
        let stopped = CancellationToken::new();
        stopped.cancel();
        assert_eq!(draw(&folder, Files::at(folder.disc()), stopped).await.err(), Some(Undrawn::Stopped));
    }

    #[test]
    fn only_a_clips_own_sectors_are_copied() {
        let data: Vec<u8> = (0..4_u8).flat_map(|sector| [sector; 2048]).collect();
        let folder = Folder::with("sectors", &[(DVD_MENU, data)]);
        let mut files = Files::at(folder.disc());
        let mut copied = |name: &str| {
            let clip = Clip::of(name).unwrap();
            ClipFile::of(&mut files, &clip, 0, folder.0.join("menu-clip"), &|| false).map(|file| std::fs::read(&file.path).unwrap())
        };
        assert_eq!(copied(&format!("{DVD_MENU}#1-2")).unwrap(), [[1; 2048], [2; 2048]].concat());
        assert_eq!(copied(&format!("{DVD_MENU}#3-4")), Err(FrameFault::ClipMissing), "past the file's end");
        assert_eq!(copied("VIDEO_TS/VTS_09_0.VOB"), Err(FrameFault::ClipMissing));
        assert!(!folder.0.join("menu-clip").exists());
    }

    #[test]
    fn pictures_are_left_to_be_read_up_to_the_bound() {
        let folder = Folder::with("reels", &[("BDMV/index.bdmv", vec![])]);
        let mut lettering = vec![0; 32 * 16 * 4];
        lettering.chunks_exact_mut(4).step_by(3).for_each(|pixel| pixel.copy_from_slice(&[255; 4]));
        let picture = Picture { width: 32, height: 16, rgba: lettering };
        let blank = Picture { rgba: vec![0; 32 * 16 * 4], ..picture.clone() };
        let mut reels = Reels::new(&folder.0);
        reels.take(7, &blank, true);
        (0..MAX_MENU_PICTURES).for_each(|number| reels.take(10 + number, &picture, true));
        reels.flush();
        assert_eq!(reels.unread, 1);
        let numbers: Vec<usize> = reels.reels.iter().flat_map(|reel| reel.numbers.clone()).collect();
        assert_eq!((numbers.first(), numbers.len()), (Some(&10), MAX_MENU_PICTURES - 1), "not the blank one");
        assert!(reels.reels.iter().all(|reel| reel.file.exists()));
        // Buttons that lead to no title leave room for those that do.
        let mut reels = Reels::new(&folder.0);
        (0..MAX_MENU_PICTURES).for_each(|number| reels.take(number, &picture, false));
        assert_eq!((reels.taken, reels.unread), (MAX_MENU_PICTURES / 2, MAX_MENU_PICTURES / 2));
        reels.take(0, &picture, true);
        assert_eq!(reels.taken, MAX_MENU_PICTURES / 2 + 1);
    }

    /// Every button's own place is read before anything around one, those of
    /// pages that lead to titles first.
    #[test]
    fn buttons_are_read_before_what_is_around_them() {
        let area = |at: usize| MenuRect { x: at as u16, y: 1, width: 1, height: 1 };
        // Each button has its own area and two beside it.
        let page = |id: u8, count: usize, kind| {
            let button = |at: usize| {
                let places = [WordsPlace::OnButton, WordsPlace::Left, WordsPlace::Right];
                let readings = places.into_iter().zip([0, 1000, 2000]).map(|(place, from)| Reading { place, area: area(from + at), text: None }).collect();
                let targets = vec![MenuTarget { kind, number: Some(1), ..MenuTarget::default() }];
                DiscButton { id: at as u16, auto_action: false, area: Some(area(at)), normal: None, chosen: None, targets, ran: None, readings }
            };
            DiscPage {
                id,
                width: 720,
                height: 480,
                playlist: None,
                titles: vec![],
                chain: Some(Chain { title_set: 1, number: id.into() }),
                shape: None,
                pop_up: false,
                passes_on: false,
                language: None,
                clip: Some((format!("{DVD_MENU}#0-1"), 0)),
                still: None,
                frame: StillFrame::Shown,
                buttons: (0..count).map(button).collect(),
            }
        };
        let (to_page, to_title) = (mediaprobe::MenuTargetKind::Page, mediaprobe::MenuTargetKind::Title);
        let pages = |pages| DiscPages { kind: disc_pages::DiscMenuKind::Dvd, pages, missing: Missing::default() };
        let read = |pages: &DiscPages, taken| frames_to_read(pages, taken).into_iter().map(|words| (words.page, words.areas.len())).collect::<Vec<_>>();
        let few = pages(vec![page(0, 2, to_page), page(1, 3, to_title)]);
        assert_eq!(read(&few, 0), [(1, 9), (0, 6)], "all there is, a button of either kind");
        assert_eq!(read(&few, MAX_MENU_PICTURES - 9), [(1, 3), (0, 6)], "what is around the first has no room");
        assert_eq!(read(&few, MAX_MENU_PICTURES - 4), [(1, 3), (0, 1)]);
        assert!(read(&few, MAX_MENU_PICTURES).is_empty());
        let many = pages((0..=MAX_MENU_FRAMES as u8).map(|id| page(id, 1, to_page)).collect());
        assert_eq!(read(&many, 0).len(), MAX_MENU_FRAMES);
    }
}
