//! What a pass does about the disc's menu once it has its files: draws it,
//! whatever kind it is, and sends the pages, one frame a run
//! ([`Target::MenuPages`]).
//!
//! The disc's navigation is read again from the disc, which takes seconds.
//! The clips are those of a finished read that is kept here, and a Java
//! menu's files those its reader left in its tree. What a read did not leave
//! here is fetched
//! from the disc ([`MenuClipFetcher`](scryer_transcode_optical::menu_clips::MenuClipFetcher)),
//! ahead of any read or for a read that left none of them here: one that is
//! not kept, or one of chosen titles. The fetched files stay where the
//! fetcher streamed them, in the run's folder, are read there and go with it.
//!
//! The drive is given up before the menu is drawn, for another job to take:
//! the job is then held under a key of its own ([`Worker::let_drive_go`]).
//!
//! A protected DVD's menu that libdvdcss does not descramble can take more
//! than an hour to fetch, while MakeMKV writes a decrypted image of the disc's
//! start. When that begins,
//! how far it is every [`IMAGE_LINE_EVERY`] and how it ended is in the log,
//! and the core is told of its bytes.
//!
//! Ahead of a read, the pass may go on to stills of the disc's titles once
//! the menu's part is over ([`super::early_previews`]).
//!
//! Drawing takes minutes and is bounded as a whole ([`MenuTime`]). The core
//! is told every [`NOTICE_EVERY`] that the pass goes on. In a read none of
//! it changes how the read ended: what became of the menu is the report's
//! `menu_pages` alone, and it has pages only when they were sent.
use scryer_transcode_link::menu_clips::{FETCH_BOUND, FETCH_ENDS_BOUND, MenuClipsFault, MenuClipsReason};
use scryer_transcode_link::menu_pages::{DiscLanguage, MenuPagesFault, MenuPagesSource, MenuPagesState, NoPage};
use scryer_transcode_link::navigation_fault::NavigationFault;
use scryer_transcode_menu::disc_pages::Files;
use scryer_transcode_optical::Unread;
use scryer_transcode_optical::java_files::JavaFiles;
use scryer_transcode_optical::menu_clips::{ClipFile, FetchEnd, Fetched, FetchedClip, ImageStep, Scratch, Wanted};
use scryer_transcode_optical::navigation;

use super::menu_pages::{LOG, MenuPagesMade, MenuTime, NoMenuPages};
use super::why::{Clipless, Why, no_page_line};
use super::*;

/// How often the core is told that a pass still works on the menu.
const NOTICE_EVERY: Duration = Duration::from_secs(10);

/// How often the log says how far the image of a protected menu is.
const IMAGE_LINE_EVERY: Duration = Duration::from_secs(30);

/// Files of a disc on this host: each one's path on the disc, where it is
/// and its length there.
type Listed = Vec<(String, PathBuf, u64)>;

/// The files a disc's menu is drawn from.
struct MenuFiles {
    files: Files,
    /// The files a Java menu is run from; `None` when there are none.
    java: Option<Result<JavaFiles, NoPage>>,
    source: MenuPagesSource,
}

/// What a fetch brought.
struct FetchedMenu {
    menu: MenuFiles,
    /// Why the clips did not come. A Java menu may do without them.
    clipless: Option<Clipless>,
}

/// The fetch, and so what it is for, ended so; and why, where the end does
/// not say it all.
type Unfetched = (PassEnd, Option<Why>);

/// What a disc's menu lacks for want of clips that did not come so.
fn without_clips(fault: MenuClipsFault) -> MenuPagesFault {
    match fault {
        MenuClipsFault::NoMenu => MenuPagesFault::NoMenu,
        // Each is met only where a clip has to be decrypted.
        MenuClipsFault::NoRegistration
        | MenuClipsFault::LibraryMissing
        | MenuClipsFault::LibraryNotLoaded
        | MenuClipsFault::DecryptFailed
        | MenuClipsFault::Scrambled => MenuPagesFault::Scrambled,
        MenuClipsFault::NotSupported | MenuClipsFault::ClipNotFound => MenuPagesFault::FileMissing,
        MenuClipsFault::OpenFailed | MenuClipsFault::DiscUnreadable | MenuClipsFault::DriveBusy | MenuClipsFault::Stalled => MenuPagesFault::FileUnreadable,
        MenuClipsFault::TooLarge => MenuPagesFault::LimitReached,
        MenuClipsFault::NoRoom | MenuClipsFault::TimedOut | MenuClipsFault::HelperFailed => MenuPagesFault::Other,
    }
}

/// The state that says there are no pages for `fault`; none for a disc that
/// has no menu.
fn pageless(fault: MenuPagesFault) -> Option<MenuPagesState> {
    (fault != MenuPagesFault::NoMenu).then_some(MenuPagesState::Failed(fault))
}

/// Say in `report` what kept a menu's files from being read, after a read
/// that has nothing of its own to say there.
fn tell_beside(report: &mut PassReport, unread: Option<NavigationFault>) {
    if report.read_cause.is_none() && report.navigation_fault.is_none() {
        report.navigation_fault = unread;
    }
}

/// Whether the disc of `navigation` lists the start of a Java program: its
/// menu may be one.
fn lists_program(navigation: &[u8]) -> bool {
    navigation::decode(navigation).is_ok_and(|nav| {
        nav.entries.iter().any(|entry| {
            let path = entry.path.to_ascii_uppercase();
            path.starts_with("BDMV/BDJO/") && path.ends_with(".BDJO")
        })
    })
}

/// Write the disc's navigation files below `root`, each at its path on the
/// disc, and list the whole disc, as its navigation does. The files of
/// `clips` and of `read` are read where they are, a clip as long as it came:
/// one the menu has no page in is empty. A file that did not come is listed
/// and not there.
fn laid_out(root: &Path, navigation: &[u8], clips: Vec<ClipFile>, read: Listed) -> std::io::Result<Files> {
    let bad = |_| std::io::Error::from(std::io::ErrorKind::InvalidData);
    let navigation = navigation::decode(navigation).map_err(bad)?;
    // As the disc spells them, whatever letter case a clip came under.
    let spelled: HashMap<String, &str> = navigation.entries.iter().map(|entry| (entry.path.to_ascii_uppercase(), entry.path.as_str())).collect();
    for (index, entry) in navigation.entries.iter().enumerate() {
        if let Some(bytes) = navigation.contents(index) {
            let at = root.join(&entry.path);
            at.parent().map_or(Ok(()), std::fs::create_dir_all)?;
            std::fs::write(at, bytes)?;
        }
    }
    let mut here: Listed = clips
        .into_iter()
        .map(|ClipFile { clip, at }| (spelled.get(&clip.path.to_ascii_uppercase()).map_or(clip.path, |path| (*path).to_owned()), at, clip.length))
        .collect();
    here.extend(read);
    let came: Vec<String> = here.iter().map(|(path, ..)| path.clone()).collect();
    // A file read from its twin is as long as that.
    let listed = navigation
        .entries
        .iter()
        .enumerate()
        .map(|(index, entry)| (entry.path.clone(), root.join(&entry.path), navigation.length(index).unwrap_or(entry.length)));
    Ok(Files::arriving(root.to_path_buf(), came).with_kept(listed).with_kept(here))
}

/// The most folders of fetched menus kept in one.
const MAX_KEPT_MENUS: u32 = 1000;

/// Copy the disc's navigation files and `clips` into a new folder of `into`,
/// each at its path on the disc, and give that folder's name. Nothing that is
/// there is written over. A clip no page is in is left out. `stop` is asked
/// before each file.
fn kept_menu(into: &Path, navigation: &[u8], clips: &[ClipFile], stop: impl Fn() -> bool) -> std::io::Result<String> {
    use std::io::{Error, ErrorKind};
    let navigation = navigation::decode(navigation).map_err(|_| Error::from(ErrorKind::InvalidData))?;
    std::fs::create_dir_all(into)?;
    let mut names = (1..=MAX_KEPT_MENUS).map(|n| format!("menu-{n}"));
    let (name, root) = loop {
        let name = names.next().ok_or(ErrorKind::AlreadyExists)?;
        let root = into.join(&name);
        match std::fs::create_dir(&root) {
            Ok(()) => break (name, root),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    };
    let place = |path: &str| -> std::io::Result<PathBuf> {
        if stop() {
            return Err(ErrorKind::Interrupted.into());
        }
        let plain = Path::new(path).components().all(|part| matches!(part, std::path::Component::Normal(_)));
        let at = plain.then(|| root.join(path)).ok_or(ErrorKind::InvalidData)?;
        at.parent().map_or(Ok(()), std::fs::create_dir_all)?;
        Ok(at)
    };
    for (index, entry) in navigation.entries.iter().enumerate() {
        if let Some(bytes) = navigation.contents(index) {
            std::fs::write(place(&entry.path)?, bytes)?;
        }
    }
    for ClipFile { clip, at } in clips.iter().filter(|file| file.clip.length > 0) {
        std::fs::copy(at, place(&clip.path)?)?;
    }
    Ok(name)
}

/// The files of `read`, when every one of them is `kept` in `folder`, whole.
fn finished(folder: &Path, read: &scryer_transcode_command::DiscRead, kept: &HashSet<u32>) -> Option<Listed> {
    (0..)
        .zip(&read.files)
        .map(|(index, file)| {
            let at = kept.contains(&index).then(|| super::kept::data_path(folder, index))?;
            let found = std::fs::symlink_metadata(&at).ok()?;
            (found.is_file() && found.len() == file.length).then(|| (file.path.clone(), at, file.length))
        })
        .collect()
}

/// Whether the read of `report` brought all it was to bring, however well
/// it was read.
fn brought_all(reading: Option<&Reading>, report: &PassReport) -> bool {
    match report.end {
        PassEnd::PassDone => true,
        PassEnd::PassDiscUnreadable => reading.map_or(!report.unreadable.is_empty(), |r| r.accepted().len() == r.of()),
        _ => false,
    }
}

impl Worker {
    /// The disc's menu, ahead of any read, and then the early previews of its
    /// titles when they are asked for, whatever became of the menu. The pass
    /// ends as the menu's part did, unless it was stopped.
    pub(super) async fn menu_ahead(&self, h: &Arc<HeldJob>, run: u32, source: &DriveSource, asked: MenuAsked, dir: &Path, report: &mut PassReport) -> PassEnd {
        let end = self.menu_sent(h, run, source, asked, dir, report).await;
        if !asked.early_previews {
            return end;
        }
        report.early_previews = Some(self.early_previews(h, run, source, dir, end).await);
        if h.cancel.is_cancelled() { PassEnd::PassCancelled } else { end }
    }

    /// Fetch the files the disc's menu is drawn from, draw it and send its
    /// pages, ahead of any read. The pass is done when the files or the
    /// pages came; its report says what did not.
    async fn menu_sent(&self, h: &Arc<HeldJob>, run: u32, source: &DriveSource, asked: MenuAsked, dir: &Path, report: &mut PassReport) -> PassEnd {
        let FetchedMenu { menu, clipless } = match self.fetch_menu(h, run, source, dir, asked).await {
            Ok(fetched) => fetched,
            Err((end, why)) => {
                if let Some(why) = why {
                    self.ended_without_reader(h, run, LOG, end, why, report);
                }
                return end;
            }
        };
        report.menu_clips = clipless.as_ref().map(|clipless| MenuClipsReason::Known(clipless.fault));
        self.let_drive_go(h);
        let missing = match self.menu_made(h, run, dir, menu, asked.language).await {
            Err(end) => return end,
            Ok(Ok(MenuPagesMade { state, frame })) => {
                let (length, started) = (frame.len(), Instant::now());
                let end = self.send_frame(h, run, LOG, Target::MenuPages { run }, Bytes::from(frame), Why::MenuPagesUpload, report).await;
                if end == PassEnd::PassDone {
                    self.pages_sent(h, run, length, started);
                }
                report.menu_pages = Some(if end == PassEnd::PassDone { state } else { MenuPagesState::Failed(MenuPagesFault::Other) });
                if end != PassEnd::PassDone {
                    return end;
                }
                None
            }
            Ok(Err(why)) => Some(why),
        };
        if h.stuck.locked().is_none() {
            self.take_drive_back(h);
        }
        let Some(why) = missing else {
            if let Some(clipless) = clipless {
                self.log.job(Level::Info, LOG, &h.job, Some(run), clipless.to_string());
            }
            return PassEnd::PassDone;
        };
        // Without the clips, theirs is the fault, unless a Java menu that
        // does without them has its own.
        let of_clips = clipless.as_ref().filter(|_| why.fault == MenuPagesFault::FileMissing);
        let why = of_clips.map_or(why, |clipless| without_clips(clipless.fault).into());
        let fault = why.fault;
        report.menu_pages = pageless(fault);
        self.log.job(Level::Warn, LOG, &h.job, Some(run), no_page_line(&why));
        // Files that came and show no menu: a clip pass is for a disc that
        // has one.
        match clipless.or_else(|| (fault == MenuPagesFault::NoMenu).then(|| Clipless::new(MenuClipsFault::NoMenu))) {
            Some(clipless) => {
                let fault = clipless.fault;
                report.menu_clips = Some(MenuClipsReason::Known(fault));
                let why = Why::MenuClips(clipless);
                self.log_why(h, run, LOG, why.level(), why.to_string(), report);
                report.read_cause = Some(why.cause());
                report.navigation_fault = why.navigation_fault().cloned();
                fault.end()
            }
            None => {
                tell_beside(report, why.file);
                PassEnd::PassDone
            }
        }
    }

    /// Draw the menu of the disc a pass has read and send its pages: from
    /// the read's files, when they are kept here, or from the disc's own.
    /// Nothing here changes how the read ended.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn menu_after_read(
        &self,
        h: &Arc<HeldJob>,
        run: u32,
        source: &DriveSource,
        spec: &PassSpec,
        language: Option<DiscLanguage>,
        dir: &Path,
        reading: Option<&Reading>,
        report: &mut PassReport,
    ) {
        let draws = self.facts.locked().optical.as_ref().is_some_and(|optical| optical.menu_pages);
        if !draws || !brought_all(reading, report) || h.cancel.is_cancelled() {
            return;
        }
        let no_page = |why: &NoPage| {
            let state = pageless(why.fault);
            if state.is_some() {
                self.log.job(Level::Warn, LOG, &h.job, Some(run), no_page_line(why));
            }
            state
        };
        let listed = match (&spec.disc_read, reading) {
            (Some(read), Some(reading)) => {
                let (folder, read) = (reading.dir().to_path_buf(), read.clone());
                let kept = reading.files().into_iter().map(|(index, _)| index).collect();
                tokio::task::spawn_blocking(move || finished(&folder, &read, &kept)).await.ok().flatten()
            }
            _ => None,
        };
        let menu = match self.menu_read(h, run, source, dir, listed, language).await {
            Ok(FetchedMenu { menu: MenuFiles { java: None, .. }, clipless: Some(clipless) }) => {
                report.menu_pages = no_page(&without_clips(clipless.fault).into());
                // A disc without a menu is no trouble.
                if report.menu_pages.is_some() {
                    self.log.job(Level::Warn, LOG, &h.job, Some(run), clipless.to_string());
                    tell_beside(report, clipless.unread);
                }
                return;
            }
            Ok(fetched) => fetched.menu,
            Err((PassEnd::PassCancelled, _)) => return,
            Err((end, why)) => {
                let line = why.as_ref().map_or_else(|| end.code().to_owned(), Why::to_string);
                self.log.job(Level::Warn, LOG, &h.job, Some(run), format!("the files of the disc's menu were not fetched: {line}"));
                report.menu_pages = no_page(&MenuPagesFault::FileUnreadable.into());
                tell_beside(report, why.and_then(|why| why.navigation_fault().cloned()));
                return;
            }
        };
        self.let_drive_go(h);
        let made = self.menu_made(h, run, dir, menu, language).await;
        report.menu_pages = match made {
            Ok(Ok(MenuPagesMade { state, frame })) => {
                let (length, started) = (frame.len(), Instant::now());
                match self.upload_bytes(h, Target::MenuPages { run }, Bytes::from(frame)).await {
                    Ok(()) => {
                        self.pages_sent(h, run, length, started);
                        Some(state)
                    }
                    Err(_) if h.cancel.is_cancelled() => None,
                    Err(error) => {
                        self.log.job(Level::Warn, LOG, &h.job, Some(run), Why::MenuPagesUpload(error).to_string());
                        no_page(&MenuPagesFault::Other.into())
                    }
                }
            }
            Ok(Err(why)) => {
                let state = no_page(&why);
                if state.is_some() {
                    tell_beside(report, why.file);
                }
                state
            }
            Err(PassEnd::PassCancelled) => None,
            Err(_) => no_page(&MenuPagesFault::Other.into()),
        };
        if h.stuck.locked().is_none() {
            self.take_drive_back(h);
        }
    }

    fn pages_sent(&self, h: &HeldJob, run: u32, length: usize, started: Instant) {
        self.log.job(Level::Debug, LOG, &h.job, Some(run), format!("the pages of the disc's menu were sent in {:.1?}: {length} bytes", started.elapsed()));
    }

    /// The finished pages of the menu in `menu`, whatever kind it is, or why
    /// there are none. The core is told meanwhile that the pass goes on. An
    /// error is a cancel, or work that could not be stopped.
    async fn menu_made(
        &self,
        h: &HeldJob,
        run: u32,
        dir: &Path,
        menu: MenuFiles,
        language: Option<DiscLanguage>,
    ) -> Result<Result<MenuPagesMade, NoPage>, PassEnd> {
        self.said_to_go_on(h, run, self.menu_drawn(h, run, dir.join("menu"), menu, language)).await
    }

    /// Do `work`, telling the core meanwhile that the pass goes on.
    pub(super) async fn said_to_go_on<T>(&self, h: &HeldJob, run: u32, work: impl Future<Output = T>) -> T {
        tokio::pin!(work);
        let mut notices = tokio::time::interval(NOTICE_EVERY);
        notices.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                done = &mut work => return done,
                _ = notices.tick() => h.reader.working(run),
            }
        }
    }

    async fn menu_drawn(
        &self,
        h: &HeldJob,
        run: u32,
        folder: PathBuf,
        menu: MenuFiles,
        language: Option<DiscLanguage>,
    ) -> Result<Result<MenuPagesMade, NoPage>, PassEnd> {
        #[cfg(any(test, feature = "fault-injection"))]
        if let Some(started) = crate::fault::held_menu(&h.job) {
            started.notify_one();
            h.cancel.cancelled().await;
        }
        let time = MenuTime::start();
        let MenuFiles { files, java, source } = menu;
        let made = folder.clone();
        let made = tokio::task::spawn_blocking(move || private_dir(&made)).await;
        if !matches!(made, Ok(Ok(()))) {
            self.log.job(Level::Warn, LOG, &h.job, Some(run), "the folder the disc's menu is drawn in could not be made");
            return Ok(Err(MenuPagesFault::Other.into()));
        }
        match self.menu_pages(h, run, &folder, files, source, language.map(String::from), time).await? {
            Ok(made) => return Ok(Ok(made)),
            Err(NoMenuPages::Fault(why)) => return Ok(Err(why)),
            Err(NoMenuPages::Java) => {}
        }
        match java {
            Some(Ok(files)) => self.java_pages(h, run, &folder, files, source, time).await,
            Some(Err(why)) => Ok(Err(why)),
            None => Ok(Err(MenuPagesFault::FileMissing.into())),
        }
    }

    /// The files the menu of a disc that was read is drawn from: `listed`,
    /// all of the read's, when they are here, and else what a fetch brings.
    async fn menu_read(
        &self,
        h: &HeldJob,
        run: u32,
        source: &DriveSource,
        dir: &Path,
        listed: Option<Listed>,
        language: Option<DiscLanguage>,
    ) -> Result<FetchedMenu, Unfetched> {
        let navigation = self.fetch_navigation(h, run, source, dir).await?;
        // The image of a read's disc has no use after its menu.
        let asked = MenuAsked { language, early_previews: false };
        let fetches = self.inventory.as_ref().and_then(Inventory::menu_clips).is_some();
        let Some(listed) = listed else {
            if fetches {
                return self.fetch_clips(h, run, source, dir, navigation, asked).await;
            }
            let menu = self.menu_files(dir, navigation, vec![], vec![], None, MenuPagesSource::FetchedAhead).await?;
            return Ok(FetchedMenu { menu, clipless: Some(Clipless::new(MenuClipsFault::NotSupported)) });
        };
        let java = if lists_program(&navigation) {
            let tree = dir.join(super::read::TREE);
            let left = tokio::task::spawn_blocking(move || JavaFiles::in_folder(&tree)).await.ok().flatten();
            if fetches && !matches!(left, Some(Ok(_))) {
                return self.fetch_clips(h, run, source, dir, navigation, asked).await;
            }
            left
        } else {
            None
        };
        let menu = self.menu_files(dir, navigation, vec![], listed, java, MenuPagesSource::FinishedRead).await?;
        Ok(FetchedMenu { menu, clipless: None })
    }

    /// Bring the files the disc's menu is drawn from into the run's folder:
    /// its navigation, and by the fetcher its clips and the files of a Java
    /// menu.
    async fn fetch_menu(&self, h: &HeldJob, run: u32, source: &DriveSource, dir: &Path, asked: MenuAsked) -> Result<FetchedMenu, Unfetched> {
        let navigation = self.fetch_navigation(h, run, source, dir).await?;
        self.fetch_clips(h, run, source, dir, navigation, asked).await
    }

    /// The disc's navigation frame; and the run's folder is made.
    async fn fetch_navigation(&self, h: &HeldJob, run: u32, source: &DriveSource, dir: &Path) -> Result<Vec<u8>, Unfetched> {
        let inv = self.inventory.clone().ok_or((PassEnd::PassReaderUnavailable, None))?;
        // Each look at the stop counts as progress.
        let steps = Arc::new(AtomicU64::new(0));
        let (of, counted, noted) = (source.clone(), steps.clone(), self.navigation_noted(h, run, LOG));
        let work = Work::blocking(move |stop| {
            let looked = || {
                counted.fetch_add(1, Ordering::Relaxed);
                stop.is_cancelled()
            };
            inv.navigation_noting(&of, looked, noted)
        });
        let read = self.supervise_work(h, "the drive's navigation read", work, &CancellationToken::new(), None, || [steps.load(Ordering::Relaxed), 0]).await;
        let navigation = read.map_err(Unread::from).flatten().map_err(|unread| (unread.end, Some(Why::Navigation(unread))))?;
        let folder = dir.to_path_buf();
        match tokio::task::spawn_blocking(move || private_dir(&folder)).await {
            Ok(Ok(())) => Ok(navigation),
            Ok(Err(e)) => Err((PassEnd::PassScratchLow, Some(Why::Folder(e.kind())))),
            Err(_) => Err((PassEnd::PassWorkerError, None)),
        }
    }

    /// Says how MakeMKV's image for the menu of `run` comes along: to the log
    /// as it begins, every [`IMAGE_LINE_EVERY`] and as it ends, and its bytes
    /// to the core.
    fn image_told(&self, h: &HeldJob, run: u32) -> Arc<dyn Fn(ImageStep) + Send + Sync> {
        let (log, job, progress) = (self.log.clone(), h.job.clone(), h.reader.clone());
        let last = Mutex::new(Instant::now());
        Arc::new(move |step| {
            let line = match step {
                ImageStep::Started { need, file } => {
                    progress.image(run, 0, need);
                    *last.locked() = Instant::now();
                    let file = file.map_or_else(String::new, |file| format!(" for {file}"));
                    format!("the disc's menu is protected: MakeMKV starts on an image of the disc's first {need} bytes{file}")
                }
                ImageStep::Written { bytes, need } => {
                    progress.image(run, bytes, need);
                    let mut last = last.locked();
                    if last.elapsed() < IMAGE_LINE_EVERY {
                        return;
                    }
                    *last = Instant::now();
                    format!("MakeMKV's image for the disc's menu has {bytes} of {need} bytes")
                }
                ImageStep::Ended { bytes, need, took, exit } => {
                    progress.image_over(bytes);
                    format!("MakeMKV's image for the disc's menu is over with {bytes} of {need} bytes after {} s: {exit}", took.as_secs())
                }
            };
            log.job(Level::Info, LOG, &job, Some(run), line);
        })
    }

    /// What the fetcher brings, beside the disc's navigation.
    async fn fetch_clips(
        &self,
        h: &HeldJob,
        run: u32,
        source: &DriveSource,
        dir: &Path,
        navigation: Vec<u8>,
        asked: MenuAsked,
    ) -> Result<FetchedMenu, Unfetched> {
        let inv = self.inventory.clone().ok_or((PassEnd::PassReaderUnavailable, None))?;
        let (Some(fetcher), Some(fingerprint)) = (inv.menu_clips(), source.fingerprint) else { return Err((PassEnd::PassRefused, None)) };
        let of = source.clone();
        let work = Work::blocking(move |_| inv.prepare_menu_clips(&of));
        let ready = self.supervise_work(h, "the drive's check before its menu clips", work, &CancellationToken::new(), None, || [0, 0]).await;
        let target = ready.map_err(Unread::from).flatten().map_err(|unread| (unread.end, Some(Why::DriveCheck(unread))))?;
        // Its files, MakeMKV's image and its record are written in the run's
        // folder, and leave the scratch its floor.
        let (scratch, floor) = (dir.to_path_buf(), self.cfg.scratch_floor_bytes);
        let free = tokio::task::spawn_blocking(move || sysinfo::disk_space(&scratch)).await.map_err(|_| (PassEnd::PassWorkerError, None))?;
        let (_, free) = free.ok_or((PassEnd::PassScratchLow, Some(Why::Room { need: floor, free: None })))?;
        let wanted = Wanted { fingerprint, language: asked.language, image: self.image_told(h, run), keep_image: asked.early_previews };
        let scratch = Scratch { dir: dir.to_path_buf(), room: free.saturating_sub(floor) };
        let work = Work::task(|stop| fetcher.fetch(&target, wanted, scratch, stop));
        // The fetch has a bound of its own, below this one.
        let (abort, quiet) = (CancellationToken::new(), Some(FETCH_BOUND + FETCH_ENDS_BOUND));
        let fetch = self.supervise_work(h, "the fetch of the disc's menu clips", work, &abort, quiet, || [0, 0]);
        let fetched = self.said_to_go_on(h, run, fetch).await;
        let Fetched { result, java, told, said } = fetched.map_err(|end| (end, None))?;
        for line in super::read::said_lines(&said) {
            self.log.job(Level::Info, LOG, &h.job, Some(run), line);
        }
        if self.log.enabled(Level::Debug) {
            for FetchedClip { path, listed, length, from_image, millis, .. } in &told.clips {
                let line = if *length == 0 {
                    format!("{path}, {listed} bytes, shows no page and was not fetched")
                } else {
                    format!("fetched {path}, {length} bytes in {millis} ms, {from_image} of them from the decrypted image")
                };
                self.log.job(Level::Debug, LOG, &h.job, Some(run), line);
            }
        }
        let (clips, clipless) = match result {
            Ok(files) => (files, None),
            Err(FetchEnd::Pass(end)) => return Err((end, None)),
            Err(FetchEnd::Fault(fault)) => {
                // Told beside the fault, which stays the end: a drive may
                // count one insertion more with nobody at it.
                let looked = match &self.inventory {
                    Some(inv) => self.same_disc(h, inv, source).await,
                    None => Ok(Ok(())),
                };
                if let Err(PassEnd::PassCancelled) = looked {
                    return Err((PassEnd::PassCancelled, None));
                }
                let changed = matches!(looked, Ok(Err(PassEnd::PassDiscChanged)));
                (vec![], Some(Clipless { unread: told.fault, exit: told.exit, room: told.room, ..Clipless::new(fault) }.reinserted(changed)))
            }
        };
        let (navigation, clips) = match &self.cfg.optical.keep_menu {
            Some(into) if clipless.is_none() => self.keep_menu(h, run, into.clone(), navigation, clips).await?,
            _ => (navigation, clips),
        };
        let menu = self.menu_files(dir, navigation, clips, vec![], java, MenuPagesSource::FetchedAhead).await?;
        Ok(FetchedMenu { menu, clipless })
    }

    /// Copy what was fetched into the folder `--optical-keep-menu` names. How
    /// that goes changes nothing for the menu.
    async fn keep_menu(&self, h: &HeldJob, run: u32, into: PathBuf, navigation: Vec<u8>, clips: Vec<ClipFile>) -> Result<(Vec<u8>, Vec<ClipFile>), Unfetched> {
        let cancel = h.cancel.clone();
        let copy = tokio::task::spawn_blocking(move || {
            let kept = kept_menu(&into, &navigation, &clips, || cancel.is_cancelled());
            (navigation, clips, kept)
        });
        let Ok((navigation, clips, kept)) = self.said_to_go_on(h, run, copy).await else { return Err((PassEnd::PassWorkerError, None)) };
        // The log goes to the core, which is not told the folder's path.
        let line = match kept {
            Ok(name) => format!("--optical-keep-menu is set, a development aid: the disc's menu files were also copied to {name} in its folder"),
            Err(e) => format!("--optical-keep-menu is set, a development aid: the disc's menu files could not be copied to its folder: {:?}", e.kind()),
        };
        self.log.job(Level::Warn, LOG, &h.job, Some(run), line);
        Ok((navigation, clips))
    }

    async fn menu_files(
        &self,
        dir: &Path,
        navigation: Vec<u8>,
        clips: Vec<ClipFile>,
        read: Listed,
        java: Option<Result<JavaFiles, NoPage>>,
        source: MenuPagesSource,
    ) -> Result<MenuFiles, Unfetched> {
        let root = dir.join("disc");
        match tokio::task::spawn_blocking(move || laid_out(&root, &navigation, clips, read)).await {
            Ok(Ok(files)) => Ok(MenuFiles { files, java, source }),
            Ok(Err(e)) => Err((PassEnd::PassScratchLow, Some(Why::Folder(e.kind())))),
            Err(_) => Err((PassEnd::PassWorkerError, None)),
        }
    }

    /// The pass of `h` needs its drive no more: another job may have it. `h`
    /// is held on under a key of its own. Work that lingers may still use the
    /// drive: it is kept then.
    fn let_drive_go(&self, h: &Arc<HeldJob>) {
        let JobSource::Drive(source) = &h.source else { return };
        if h.stuck.locked().is_some() {
            return;
        }
        if self.held.locked().rekey(h, menu_key(&h.job), &drive_key(&source.drive)) {
            self.drives_changed();
        }
    }

    /// Hold the drive of `h` for it again. `false` when another job has it,
    /// or `h` is no longer held.
    pub(super) fn take_drive_back(&self, h: &Arc<HeldJob>) -> bool {
        let JobSource::Drive(source) = &h.source else { return true };
        let mut held = self.held.locked();
        let key = drive_key(&source.drive);
        if held.by_resource.get(&key).is_some_and(|holder| Arc::ptr_eq(holder, h)) {
            return true;
        }
        let taken = !held.by_resource.contains_key(&key) && held.rekey(h, key, &menu_key(&h.job));
        drop(held);
        if taken {
            self.drives_changed();
        }
        taken
    }

    /// The job `job` of `source`, not cancelled, that gave its drive up for
    /// its menu's sake: a push of it again changes nothing.
    pub(super) fn drawing_menu_of(&self, job: &str, source: &DriveSource) -> Option<Arc<HeldJob>> {
        let held = self.held.locked();
        let holder = held.by_resource.get(&menu_key(job))?;
        let same = matches!(&holder.source, JobSource::Drive(current) if current == source);
        (same && !holder.cancel.is_cancelled()).then(|| holder.clone())
    }
}

/// The key a job that reads `drive` is held under.
pub(super) fn drive_key(drive: &str) -> String {
    format!("drive:{drive}")
}

/// The key such a job is held under while its menu is drawn without the
/// drive.
fn menu_key(job: &str) -> String {
    format!("menu:{job}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::lifecycle_tests::{gated, worker};

    /// Work of the pass that has not ended may still use the drive: it is
    /// not given up for the menu to be drawn.
    #[tokio::test]
    async fn a_drive_that_lingering_work_uses_is_not_given_up() {
        let (worker, _notices, stop, dir) = worker("menu-drive", |_| ()).await;
        let h = worker.hold_drive("slot", "disc");
        let (open, stuck) = gated("the look at the disc");
        h.linger(stuck);
        worker.let_drive_go(&h);
        assert_eq!(worker.held.locked().by_resource.keys().collect::<Vec<_>>(), [&drive_key("slot")]);
        let stuck = h.stuck.locked().take().unwrap();
        open.send(()).unwrap();
        stuck.ended.await;
        worker.let_drive_go(&h);
        assert_eq!(worker.held.locked().by_resource.keys().collect::<Vec<_>>(), [&menu_key("disc")]);
        stop.cancel();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_disc_without_a_menu_is_no_failure_of_its_pages() {
        assert_eq!(pageless(MenuPagesFault::NoMenu), None);
        assert_eq!(pageless(MenuPagesFault::NoPage), Some(MenuPagesState::Failed(MenuPagesFault::NoPage)));
        let none: Vec<_> = MenuClipsFault::ALL.iter().filter(|fault| without_clips(**fault) == MenuPagesFault::NoMenu).collect();
        assert_eq!(none, [&MenuClipsFault::NoMenu]);
    }
}
