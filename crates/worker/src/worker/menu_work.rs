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
//! not kept, or one of chosen titles.
//!
//! The drive is given up before the menu is drawn, for another job to take:
//! the job is then held under a key of its own ([`Worker::let_drive_go`]).
//!
//! Drawing takes minutes and is bounded as a whole ([`MenuTime`]). The core
//! is told every [`NOTICE_EVERY`] that the pass goes on. In a read none of
//! it changes how the read ended: what became of the menu is the report's
//! `menu_pages` alone, and it has pages only when they were sent.
use scryer_transcode_link::menu_clips::{self, MenuClipsFault, MenuClipsReason};
use scryer_transcode_link::menu_pages::{DiscLanguage, MenuPagesFault, MenuPagesSource, MenuPagesState};
use scryer_transcode_menu::disc_pages::Files;
use scryer_transcode_optical::java_files::JavaFiles;
use scryer_transcode_optical::menu_clips::{FetchEnd, Fetched};
use scryer_transcode_optical::navigation;
use scryer_transcode_optical::reader::PRE_COPY_STALL;

use super::menu_pages::{LOG, MenuPagesMade, MenuTime, NoMenuPages};
use super::why::Why;
use super::*;

/// How often the core is told that a pass still works on the menu.
const NOTICE_EVERY: Duration = Duration::from_secs(10);

/// Files of a disc on this host: each one's path on the disc, where it is
/// and its length there.
type Listed = Vec<(String, PathBuf, u64)>;

/// The files a disc's menu is drawn from.
struct MenuFiles {
    files: Files,
    /// The files a Java menu is run from; `None` when there are none.
    java: Option<Result<JavaFiles, MenuPagesFault>>,
    source: MenuPagesSource,
}

/// What a fetch brought.
struct FetchedMenu {
    menu: MenuFiles,
    /// Why the clips did not come. A Java menu may do without them.
    clipless: Option<MenuClipsFault>,
}

/// The fetch, and so what it is for, ended so; and why, where the end does
/// not say it all.
type Unfetched = (PassEnd, Option<Why>);

/// What a disc's menu lacks for want of clips that did not come so.
fn without_clips(fault: MenuClipsFault) -> MenuPagesFault {
    match fault {
        MenuClipsFault::NoMenu => MenuPagesFault::NoMenu,
        // Each is met only where a clip has to be decrypted.
        MenuClipsFault::NoRegistration | MenuClipsFault::LibraryMissing | MenuClipsFault::DecryptFailed | MenuClipsFault::Scrambled => {
            MenuPagesFault::Scrambled
        }
        MenuClipsFault::NotSupported | MenuClipsFault::ClipNotFound => MenuPagesFault::FileMissing,
        MenuClipsFault::OpenFailed | MenuClipsFault::DiscUnreadable | MenuClipsFault::DriveBusy => MenuPagesFault::FileUnreadable,
        MenuClipsFault::TooLarge => MenuPagesFault::LimitReached,
        MenuClipsFault::TimedOut | MenuClipsFault::HelperFailed => MenuPagesFault::Other,
    }
}

/// The state that says there are no pages for `fault`; none for a disc that
/// has no menu.
fn pageless(fault: MenuPagesFault) -> Option<MenuPagesState> {
    (fault != MenuPagesFault::NoMenu).then_some(MenuPagesState::Failed(fault))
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

/// Write what was fetched of the disc below `root`, each file at its path on
/// the disc, for ffmpeg to read; and list the whole disc, as its navigation
/// does. The files of `read` are where they are. A file that did not come is
/// listed and not there.
fn laid_out(root: &Path, navigation: &[u8], clips: Option<&[u8]>, read: Listed) -> std::io::Result<Files> {
    let bad = |_| std::io::Error::from(std::io::ErrorKind::InvalidData);
    let put = |path: &str, bytes: &[u8]| {
        let at = root.join(path);
        at.parent().map_or(Ok(()), std::fs::create_dir_all)?;
        std::fs::write(at, bytes)
    };
    let navigation = navigation::decode(navigation).map_err(bad)?;
    // As the disc spells them, whatever letter case a clip came under.
    let spelled: HashMap<String, &str> = navigation.entries.iter().map(|entry| (entry.path.to_ascii_uppercase(), entry.path.as_str())).collect();
    for (index, entry) in navigation.entries.iter().enumerate() {
        if let Some(bytes) = navigation.contents(index) {
            put(&entry.path, bytes)?;
        }
    }
    let mut came: Vec<String> = read.iter().map(|(path, ..)| path.clone()).collect();
    if let Some(clips) = clips {
        for (entry, bytes) in menu_clips::decode(clips).map_err(bad)?.iter() {
            put(spelled.get(&entry.path.to_ascii_uppercase()).copied().unwrap_or(&entry.path), bytes)?;
            came.push(entry.path.clone());
        }
    }
    let listed = navigation.entries.iter().map(|entry| (entry.path.clone(), root.join(&entry.path), entry.length));
    Ok(Files::arriving(root.to_path_buf(), came).with_kept(listed).with_kept(read))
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
    /// Fetch the files the disc's menu is drawn from, draw it and send its
    /// pages, ahead of any read. The pass is done when the files or the
    /// pages came; its report says what did not.
    pub(super) async fn menu_ahead(
        &self,
        h: &Arc<HeldJob>,
        run: u32,
        source: &DriveSource,
        language: Option<DiscLanguage>,
        dir: &Path,
        report: &mut PassReport,
    ) -> PassEnd {
        let FetchedMenu { menu, clipless } = match self.fetch_menu(h, run, source, dir).await {
            Ok(fetched) => fetched,
            Err((end, why)) => {
                if let Some(why) = why {
                    self.ended_without_reader(h, run, LOG, end, why, report);
                }
                return end;
            }
        };
        report.menu_clips = clipless.map(MenuClipsReason::Known);
        self.let_drive_go(h);
        let missing = match self.menu_made(h, run, dir, menu, language).await {
            Err(end) => return end,
            Ok(Ok(MenuPagesMade { state, frame })) => {
                let end = self.send_frame(h, run, LOG, Target::MenuPages { run }, Bytes::from(frame), Why::MenuPagesUpload, report).await;
                report.menu_pages = Some(if end == PassEnd::PassDone { state } else { MenuPagesState::Failed(MenuPagesFault::Other) });
                if end != PassEnd::PassDone {
                    return end;
                }
                None
            }
            Ok(Err(fault)) => Some(fault),
        };
        if h.stuck.locked().is_none() {
            self.take_drive_back(h);
        }
        let Some(fault) = missing else {
            if let Some(fault) = clipless {
                self.log.job(Level::Info, LOG, &h.job, Some(run), format!("the disc's menu clips were not fetched: {}", fault.code()));
            }
            return PassEnd::PassDone;
        };
        // Without the clips, theirs is the fault, unless a Java menu that
        // does without them has its own.
        let fault = clipless.filter(|_| fault == MenuPagesFault::FileMissing).map_or(fault, without_clips);
        report.menu_pages = pageless(fault);
        self.log.job(Level::Warn, LOG, &h.job, Some(run), format!("the disc's menu gave no page: {}", MenuPagesState::Failed(fault).code()));
        // Files that came and show no menu: a clip pass is for a disc that
        // has one.
        match clipless.or((fault == MenuPagesFault::NoMenu).then_some(MenuClipsFault::NoMenu)) {
            Some(fault) => {
                report.menu_clips = Some(MenuClipsReason::Known(fault));
                self.log_why(h, run, LOG, Level::Warn, format!("the disc's menu clips were not fetched: {}", fault.code()), report);
                fault.end()
            }
            None => PassEnd::PassDone,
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
        let no_page = |fault: MenuPagesFault| {
            if let Some(state) = pageless(fault) {
                self.log.job(Level::Warn, LOG, &h.job, Some(run), format!("the disc's menu gave no page: {}", state.code()));
            }
            pageless(fault)
        };
        let listed = match (&spec.disc_read, reading) {
            (Some(read), Some(reading)) => {
                let (folder, read) = (reading.dir().to_path_buf(), read.clone());
                let kept = reading.files().into_iter().map(|(index, _)| index).collect();
                tokio::task::spawn_blocking(move || finished(&folder, &read, &kept)).await.ok().flatten()
            }
            _ => None,
        };
        let menu = match self.menu_read(h, run, source, dir, listed).await {
            Ok(FetchedMenu { menu: MenuFiles { java: None, .. }, clipless: Some(fault) }) => {
                report.menu_pages = no_page(without_clips(fault));
                return;
            }
            Ok(fetched) => fetched.menu,
            Err((PassEnd::PassCancelled, _)) => return,
            Err((end, why)) => {
                let why = why.map_or_else(|| end.code().to_owned(), |why| why.to_string());
                self.log.job(Level::Warn, LOG, &h.job, Some(run), format!("the files of the disc's menu were not fetched: {why}"));
                report.menu_pages = no_page(MenuPagesFault::FileUnreadable);
                return;
            }
        };
        self.let_drive_go(h);
        let made = self.menu_made(h, run, dir, menu, language).await;
        report.menu_pages = match made {
            Ok(Ok(MenuPagesMade { state, frame })) => match self.upload_bytes(h, Target::MenuPages { run }, Bytes::from(frame)).await {
                Ok(()) => Some(state),
                Err(_) if h.cancel.is_cancelled() => None,
                Err(error) => {
                    self.log.job(Level::Warn, LOG, &h.job, Some(run), Why::MenuPagesUpload(error).to_string());
                    no_page(MenuPagesFault::Other)
                }
            },
            Ok(Err(fault)) => no_page(fault),
            Err(PassEnd::PassCancelled) => None,
            Err(_) => no_page(MenuPagesFault::Other),
        };
        if h.stuck.locked().is_none() {
            self.take_drive_back(h);
        }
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
    ) -> Result<Result<MenuPagesMade, MenuPagesFault>, PassEnd> {
        let work = self.menu_drawn(h, run, dir.join("menu"), menu, language);
        tokio::pin!(work);
        let mut notices = tokio::time::interval(NOTICE_EVERY);
        notices.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                made = &mut work => return made,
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
    ) -> Result<Result<MenuPagesMade, MenuPagesFault>, PassEnd> {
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
            return Ok(Err(MenuPagesFault::Other));
        }
        match self.menu_pages(h, run, &folder, files, source, language.map(String::from), time).await? {
            Ok(made) => return Ok(Ok(made)),
            Err(NoMenuPages::Fault(fault)) => return Ok(Err(fault)),
            Err(NoMenuPages::Java) => {}
        }
        match java {
            Some(Ok(files)) => self.java_pages(h, run, &folder, files, source, time).await,
            Some(Err(fault)) => Ok(Err(fault)),
            None => Ok(Err(MenuPagesFault::FileMissing)),
        }
    }

    /// The files the menu of a disc that was read is drawn from: `listed`,
    /// all of the read's, when they are here, and else what a fetch brings.
    async fn menu_read(&self, h: &HeldJob, run: u32, source: &DriveSource, dir: &Path, listed: Option<Listed>) -> Result<FetchedMenu, Unfetched> {
        let navigation = self.fetch_navigation(h, source, dir).await?;
        let fetches = self.inventory.as_ref().and_then(Inventory::menu_clips).is_some();
        let Some(listed) = listed else {
            if fetches {
                return self.fetch_clips(h, run, source, dir, navigation).await;
            }
            let menu = self.menu_files(dir, navigation, None, vec![], None, MenuPagesSource::FetchedAhead).await?;
            return Ok(FetchedMenu { menu, clipless: Some(MenuClipsFault::NotSupported) });
        };
        let java = if lists_program(&navigation) {
            let tree = dir.join(super::read::TREE);
            let left = tokio::task::spawn_blocking(move || JavaFiles::in_folder(&tree)).await.ok().flatten();
            if fetches && !matches!(left, Some(Ok(_))) {
                return self.fetch_clips(h, run, source, dir, navigation).await;
            }
            left
        } else {
            None
        };
        let menu = self.menu_files(dir, navigation, None, listed, java, MenuPagesSource::FinishedRead).await?;
        Ok(FetchedMenu { menu, clipless: None })
    }

    /// Bring the files the disc's menu is drawn from into the run's folder:
    /// its navigation, and by the fetcher its clips and the files of a Java
    /// menu.
    async fn fetch_menu(&self, h: &HeldJob, run: u32, source: &DriveSource, dir: &Path) -> Result<FetchedMenu, Unfetched> {
        let navigation = self.fetch_navigation(h, source, dir).await?;
        self.fetch_clips(h, run, source, dir, navigation).await
    }

    /// The disc's navigation frame; and the run's folder is made.
    async fn fetch_navigation(&self, h: &HeldJob, source: &DriveSource, dir: &Path) -> Result<Vec<u8>, Unfetched> {
        let inv = self.inventory.clone().ok_or((PassEnd::PassReaderUnavailable, None))?;
        // Each look at the stop counts as progress.
        let steps = Arc::new(AtomicU64::new(0));
        let (of, counted) = (source.clone(), steps.clone());
        let work = Work::blocking(move |stop| {
            inv.navigation(&of, || {
                counted.fetch_add(1, Ordering::Relaxed);
                stop.is_cancelled()
            })
        });
        let read = self.supervise_work(h, "the drive's navigation read", work, &CancellationToken::new(), None, || [steps.load(Ordering::Relaxed), 0]).await;
        let navigation = read.flatten().map_err(|end| (end, Some(Why::Navigation { end })))?;
        let folder = dir.to_path_buf();
        match tokio::task::spawn_blocking(move || private_dir(&folder)).await {
            Ok(Ok(())) => Ok(navigation),
            Ok(Err(e)) => Err((PassEnd::PassScratchLow, Some(Why::Folder(e.kind())))),
            Err(_) => Err((PassEnd::PassWorkerError, None)),
        }
    }

    /// What the fetcher brings, beside the disc's navigation.
    async fn fetch_clips(&self, h: &HeldJob, run: u32, source: &DriveSource, dir: &Path, navigation: Vec<u8>) -> Result<FetchedMenu, Unfetched> {
        let inv = self.inventory.clone().ok_or((PassEnd::PassReaderUnavailable, None))?;
        let (Some(fetcher), Some(fingerprint)) = (inv.menu_clips(), source.fingerprint) else { return Err((PassEnd::PassRefused, None)) };
        let of = source.clone();
        let work = Work::blocking(move |_| inv.prepare_menu_clips(&of));
        let ready = self.supervise_work(h, "the drive's check before its menu clips", work, &CancellationToken::new(), None, || [0, 0]).await;
        let target = ready.flatten().map_err(|end| (end, Some(Why::DriveCheck { end })))?;
        // The helper's frame and its record are written in the run's folder.
        // The fetch has a bound of its own, far below this one.
        let work = Work::task(|stop| fetcher.fetch(&target, fingerprint, dir, stop));
        let fetched = self.supervise_work(h, "the fetch of the disc's menu clips", work, &CancellationToken::new(), Some(PRE_COPY_STALL), || [0, 0]).await;
        let Fetched { result, java, said } = fetched.map_err(|end| (end, None))?;
        for line in super::read::said_lines(&said) {
            self.log.job(Level::Info, LOG, &h.job, Some(run), line);
        }
        let (clips, clipless) = match result {
            Ok(frame) => (Some(frame), None),
            Err(FetchEnd::Pass(end)) => return Err((end, None)),
            Err(FetchEnd::Fault(fault)) => (None, Some(fault)),
        };
        let menu = self.menu_files(dir, navigation, clips, vec![], java, MenuPagesSource::FetchedAhead).await?;
        Ok(FetchedMenu { menu, clipless })
    }

    async fn menu_files(
        &self,
        dir: &Path,
        navigation: Vec<u8>,
        clips: Option<Vec<u8>>,
        read: Listed,
        java: Option<Result<JavaFiles, MenuPagesFault>>,
        source: MenuPagesSource,
    ) -> Result<MenuFiles, Unfetched> {
        let root = dir.join("disc");
        match tokio::task::spawn_blocking(move || laid_out(&root, &navigation, clips.as_deref(), read)).await {
            Ok(Ok(files)) => Ok(MenuFiles { files, java, source }),
            Ok(Err(e)) => Err((PassEnd::PassScratchLow, Some(Why::Folder(e.kind())))),
            Err(_) => Err((PassEnd::PassWorkerError, None)),
        }
    }

    /// The pass of `h` needs its drive no more: another job may have it. `h`
    /// is held on under a key of its own.
    fn let_drive_go(&self, h: &Arc<HeldJob>) {
        let JobSource::Drive(source) = &h.source else { return };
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

    #[test]
    fn a_disc_without_a_menu_is_no_failure_of_its_pages() {
        assert_eq!(pageless(MenuPagesFault::NoMenu), None);
        assert_eq!(pageless(MenuPagesFault::NoPage), Some(MenuPagesState::Failed(MenuPagesFault::NoPage)));
        let none: Vec<_> = MenuClipsFault::ALL.iter().filter(|fault| without_clips(**fault) == MenuPagesFault::NoMenu).collect();
        assert_eq!(none, [&MenuClipsFault::NoMenu]);
    }
}
