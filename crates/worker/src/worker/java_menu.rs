//! A Blu-ray's Java menu, from its files to the frame of pages: run and
//! drawn on a blocking thread ([`scryer_transcode_menu::java`]), its items'
//! pictures read by the worker's ffmpeg like any menu's. The disc is not
//! needed for any of it.

use std::rc::Rc;

use scryer_transcode_command::menu_text::{MenuLanguage, Reel};
use scryer_transcode_link::menu_pages::{MenuPagesFault, MenuPagesSource, NoPage};
use scryer_transcode_menu::java::{DRAWING_BOUND, DiscFiles, Ended as MenuEnded, Made, Work as Drawing, make, walk};
use scryer_transcode_optical::java_files::JavaFiles;

use super::menu_pages::{LOG, MenuPagesMade, MenuTime, Waiting};
use super::*;

struct Drawn {
    made: Made,
    menu_hash: [u8; 32],
    reels: Vec<Waiting>,
    /// Reels the folder did not take.
    unwritten: usize,
    screens: usize,
}

/// Run the menu and draw it. The pictures to read are left in `dir`.
fn drawn(files: JavaFiles, dir: &Path, time: MenuTime, stop: &dyn Fn() -> bool) -> Result<Drawn, MenuEnded> {
    let disc = Rc::new(DiscFiles::of(files.into_files()));
    let menu_hash = disc.menu_hash();
    let by = time.followed_by();
    let map = walk(disc.clone(), stop, &|| Instant::now() >= by)?;
    let started = Instant::now();
    let (mut reels, mut unwritten) = (Vec::new(), 0);
    let mut reel = |reel: Reel, numbers| {
        let file = dir.join(format!("menu-reel-{}", reels.len()));
        if std::fs::write(&file, &reel.data).is_ok() {
            // Neither the disc nor the pass says which language it is in.
            reels.push(Waiting { file, text: reel.menu_text(MenuLanguage::default()), numbers });
        } else {
            let _ = std::fs::remove_file(&file);
            unwritten += 1;
        }
    };
    let work = Drawing { stop, clock: &|| started.elapsed(), bound: DRAWING_BOUND.min(time.left()), reel: &mut reel };
    let made = make(&map, &*disc, work)?;
    Ok(Drawn { made, menu_hash, reels, unwritten, screens: map.screens.len() })
}

impl Worker {
    /// The finished pages of the Java menu in `files`, or why there are
    /// none. `dir` is a folder of the run's for working files. An error ends
    /// the pass.
    pub(super) async fn java_pages(
        &self,
        h: &HeldJob,
        run: u32,
        dir: &Path,
        files: JavaFiles,
        source: MenuPagesSource,
        time: MenuTime,
    ) -> Result<Result<MenuPagesMade, NoPage>, PassEnd> {
        // The menu's program and the drawing look at their stop all along;
        // each look counts as progress.
        let steps = Arc::new(AtomicU64::new(0));
        let (counted, folder) = (steps.clone(), dir.to_path_buf());
        let work = Work::blocking(move |stop| {
            let stop = || {
                counted.fetch_add(1, Ordering::Relaxed);
                stop.is_cancelled()
            };
            drawn(files, &folder, time, &stop)
        });
        let ended = self.supervise_work(h, "the disc's Java menu", work, &CancellationToken::new(), None, || [steps.load(Ordering::Relaxed), 0]).await;
        let Drawn { mut made, menu_hash, reels, unwritten, screens } = match ended {
            Ok(Ok(drawn)) => drawn,
            Ok(Err(MenuEnded::Stopped)) => return Err(PassEnd::PassCancelled),
            Ok(Err(MenuEnded::Fault(why))) => return Ok(Err(why)),
            // The disc's read is none the worse for it, unless it still runs.
            Err(end) if end == PassEnd::PassCancelled || h.stuck.locked().is_some() => return Err(end),
            Err(_) => return Ok(Err(MenuPagesFault::Other.into())),
        };
        let (pages, pictures) = (made.pages().len(), made.pictures().len());
        self.log.job(Level::Info, LOG, &h.job, Some(run), format!("the disc's Java menu has {screens} screens: {pages} pages, {pictures} pictures"));
        let (undrawn, unencoded) = (made.images.total(), made.unencoded);
        if undrawn > 0 || unencoded > 0 || unwritten > 0 {
            let detail = format!("{undrawn} of its images could not be drawn, {unencoded} pictures not encoded, {unwritten} not kept to be read");
            self.log.job(Level::Warn, LOG, &h.job, Some(run), format!("the disc's Java menu is missing something: {detail}"));
        }
        let unplaced: Vec<String> = made.unplaced().map(|(why, count)| format!("{count} {why:?}")).collect();
        if !unplaced.is_empty() {
            let detail = unplaced.join(", ");
            self.log.job(Level::Info, LOG, &h.job, Some(run), format!("items of the disc's Java menu that play something and have no known place: {detail}"));
        }
        let deadline = time.read_by(self.cfg.timeouts.menu_text);
        self.read_menu_reels(h, run, &self.tools(), reels, deadline, |number, text| made.read(number, text)).await?;
        let frame = tokio::task::spawn_blocking(move || made.frame(source, menu_hash)).await.map_err(|_| PassEnd::PassWorkerError)?;
        Ok(frame.map(|(state, frame)| MenuPagesMade { state, frame }).map_err(|error| {
            self.log.job(Level::Warn, LOG, &h.job, Some(run), format!("the disc's Java menu does not fit a frame: {error}"));
            MenuPagesFault::Other.into()
        }))
    }
}
