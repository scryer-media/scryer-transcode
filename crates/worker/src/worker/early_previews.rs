//! Stills of a disc's titles, made ahead of its read by the pass that fetches
//! its menu, after the menu and whatever became of it
//! ([`scryer_transcode_link::early_previews`]).
//!
//! The fetcher reads a window of a title at each place a still is made
//! ([`scryer_transcode_optical::menu_clips::samples`]) into the run's folder.
//! As each comes, the worker's ffmpeg makes a still of its first picture the
//! way it makes a preview sheet's, and it is sent
//! ([`Target::EarlyPreview`]) before the next one is looked at. The window is
//! removed then, which lets the fetcher read on.
//!
//! The pass holds the drive meanwhile, and only as long as nobody else wants
//! it: a read that does has the core cancel the job, which stops the fetcher
//! and ffmpeg at once. What was sent by then stands. If another job took the
//! drive while the menu was drawn, there are no early previews. None of it
//! changes how the pass ends: what came of it is the report's
//! `early_previews` alone.
use std::collections::HashSet;

use scryer_transcode_link::early_previews::{
    EarlyPreviewFault as Fault, EarlyPreviewsReport, EarlyPreviewsState, MAX_PREVIEWS, MAX_STILL_BYTES, MissingPreview, PREVIEWS_BOUND, encode,
};
use scryer_transcode_link::menu_clips::FETCH_ENDS_BOUND;
use scryer_transcode_link::navigation_fault::NavigationFaultKind;
use scryer_transcode_optical::Unread;
use scryer_transcode_optical::menu_clips::Scratch;
use scryer_transcode_optical::menu_clips::samples::{SAMPLES_FOLDER, SampleStream, Sampled, TakenSample};

use super::menu_pages::{FRAME_BOUND, LOG, Tools, tonemap_of};
use super::*;

/// What a menu pass was asked for beside its files.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct MenuAsked {
    /// The language the menu is to be drawn in.
    pub(super) language: Option<DiscLanguage>,
    /// Make stills of the disc's titles too.
    pub(super) early_previews: bool,
}

/// The folder ffmpeg leaves a still in, in the run's folder.
const STILL_FOLDER: &str = "early-preview-still";

/// What became of the samples.
#[derive(Default)]
struct Made {
    sent: u32,
    titles: HashSet<(u32, Option<u32>)>,
    missing: Vec<MissingPreview>,
    /// What ended it here, and not in the fetcher.
    ended: Option<Fault>,
}

/// What a pass that would have ended so lacks for its early previews.
fn fault_of(end: PassEnd) -> Fault {
    match end {
        PassEnd::PassCancelled => Fault::Stopped,
        PassEnd::PassDiscChanged | PassEnd::PassDiscRemoved => Fault::DiscChanged,
        PassEnd::PassStalled => Fault::TimedOut,
        PassEnd::PassWorkerError => Fault::HelperFailed,
        _ => Fault::DiscUnreadable,
    }
}

impl Worker {
    /// Make and send the early previews of the disc in `source`, once its
    /// menu's part ended with `menu_end`; `dir` is the run's folder.
    pub(super) async fn early_previews(&self, h: &Arc<HeldJob>, run: u32, source: &DriveSource, dir: &Path, menu_end: PassEnd) -> EarlyPreviewsReport {
        let started = Instant::now();
        let report = if h.cancel.is_cancelled() {
            EarlyPreviewsReport::failed(Fault::Stopped)
        } else if matches!(menu_end, PassEnd::PassDiscChanged | PassEnd::PassDiscRemoved) {
            EarlyPreviewsReport::failed(Fault::DiscChanged)
        } else if h.stuck.locked().is_some() || !self.take_drive_back(h) {
            EarlyPreviewsReport::failed(Fault::DriveBusy)
        } else {
            self.said_to_go_on(h, run, self.previews_made(h, run, source, dir)).await.unwrap_or_else(EarlyPreviewsReport::failed)
        };
        let EarlyPreviewsReport { state, cause, sent, titles, missing } = &report;
        let level = if *state == EarlyPreviewsState::Complete { Level::Info } else { Level::Warn };
        let why = cause.as_ref().map_or_else(String::new, |cause| format!(", {} missing: {}", missing.len(), cause.code()));
        let secs = started.elapsed().as_secs();
        self.log.job(level, LOG, &h.job, Some(run), format!("sent {sent} early previews of {titles} titles in {secs} s{why}"));
        report
    }

    async fn previews_made(&self, h: &Arc<HeldJob>, run: u32, source: &DriveSource, dir: &Path) -> Result<EarlyPreviewsReport, Fault> {
        let by = tokio::time::Instant::now() + PREVIEWS_BOUND;
        let inv = self.inventory.clone().ok_or(Fault::NotSupported)?;
        let (Some(fetcher), Some(fingerprint)) = (inv.menu_clips(), source.fingerprint) else { return Err(Fault::NotSupported) };
        let of = source.clone();
        let work = Work::blocking(move |_| inv.prepare_menu_clips(&of));
        let ready = self.supervise_work(h, "the drive's check before its early previews", work, &CancellationToken::new(), None, || [0, 0]).await;
        let target = ready.map_err(Unread::from).flatten().map_err(|unread| match unread.fault {
            Some(fault) if fault.kind == NavigationFaultKind::DriveHeld => Fault::DriveBusy,
            _ => fault_of(unread.end),
        })?;
        // The menu's part may have ended before it made the run's folder.
        let folder = dir.to_path_buf();
        let free = tokio::task::spawn_blocking(move || private_dir(&folder).ok().and_then(|()| sysinfo::disk_space(&folder)));
        let (_, free) = free.await.map_err(|_| Fault::HelperFailed)?.ok_or(Fault::NoRoom)?;
        let scratch = Scratch { dir: dir.to_path_buf(), room: free.saturating_sub(self.cfg.scratch_floor_bytes) };

        let (found, heard) = tokio::sync::mpsc::channel(MAX_PREVIEWS);
        let work = Work::task(move |stop| fetcher.sample(&target, fingerprint, scratch, found, stop));
        // Its own bound is below this one.
        let (abort, quiet, stop) = (CancellationToken::new(), Some(PREVIEWS_BOUND + FETCH_ENDS_BOUND), h.cancel.child_token());
        let sampling = async {
            let end = self.supervise_work(h, "the read of the disc's early previews", work, &abort, quiet, || [0, 0]).await;
            if end.is_err() {
                // It may still hold on to `found`.
                stop.cancel();
            }
            end
        };
        let (end, made) = tokio::join!(sampling, self.samples_sent(h, run, dir, heard, (&stop, &abort), by));
        let ended = match end {
            Ok(end) => {
                for line in super::read::said_lines(&end.said) {
                    self.log.job(Level::Info, LOG, &h.job, Some(run), line);
                }
                end.ended
            }
            Err(end) => Some(fault_of(end)),
        };
        let ended = if h.cancel.is_cancelled() { Some(Fault::Stopped) } else { made.ended.or(ended) };
        Ok(EarlyPreviewsReport::of(made.sent, made.titles.len() as u32, made.missing, ended))
    }

    /// Make a still of each sample `heard` of and send it, until there are no
    /// more or `stop`. An upload that fails, or that is not through `by`
    /// then, ends it, and by `abort` the reading.
    async fn samples_sent(
        &self,
        h: &HeldJob,
        run: u32,
        dir: &Path,
        mut heard: tokio::sync::mpsc::Receiver<Sampled>,
        (stop, abort): (&CancellationToken, &CancellationToken),
        by: tokio::time::Instant,
    ) -> Made {
        let (tools, mut made) = (self.tools(), Made::default());
        loop {
            let sampled = tokio::select! {
                biased;
                () = stop.cancelled() => break,
                sampled = heard.recv() => sampled,
            };
            let taken = match sampled {
                None => break,
                Some(Sampled::Missing(missing)) => {
                    made.titles.insert((missing.title, missing.part));
                    made.missing.push(missing);
                    continue;
                }
                Some(Sampled::Taken(taken)) => taken,
            };
            let facts = taken.facts;
            made.titles.insert((facts.title, facts.part));
            let still = tools.still_of(dir, &taken, stop, by).await;
            // Gone, it makes room for another.
            let _ = tokio::fs::remove_file(dir.join(SAMPLES_FOLDER).join(taken.file.to_string())).await;
            let frame = still.and_then(|still| encode(&facts, &still).map_err(|_| Fault::NotDecoded));
            let frame = match frame {
                Ok(frame) => frame,
                Err(Fault::Stopped) => break,
                Err(fault) => {
                    made.missing.push(MissingPreview { title: facts.title, part: facts.part, sample: facts.sample, fault });
                    continue;
                }
            };
            if let Err(fault) = self.preview_sent(h, Target::EarlyPreview { run, index: made.sent }, Bytes::from(frame), by).await {
                made.ended = Some(fault);
                abort.cancel();
                break;
            }
            made.sent += 1;
        }
        made
    }

    /// Send one early preview, at the latest `by`. An upload that is dropped
    /// then leaves the core a part it was never told is whole.
    async fn preview_sent(&self, h: &HeldJob, target: Target, frame: Bytes, by: tokio::time::Instant) -> Result<(), Fault> {
        match tokio::time::timeout_at(by, self.upload_bytes(h, target, frame)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(Fault::UploadFailed),
            Err(_) => Err(Fault::TimedOut),
        }
    }
}

impl Tools {
    /// The still of the window `taken`, in the run's folder `dir`.
    async fn still_of(&self, dir: &Path, taken: &TakenSample, stop: &CancellationToken, by: tokio::time::Instant) -> Result<Vec<u8>, Fault> {
        let (window, folder) = (dir.join(SAMPLES_FOLDER).join(taken.file.to_string()), dir.join(STILL_FOLDER));
        let (at, length, into, transport) = (window.clone(), taken.length, folder.clone(), taken.stream == SampleStream::Transport);
        let looked = tokio::task::spawn_blocking(move || {
            let found = std::fs::symlink_metadata(&at).ok()?;
            private_dir(&into).ok()?;
            // Only a Blu-ray's may be HDR.
            (found.is_file() && found.len() == length).then(|| if transport { tonemap_of(&at) } else { None })
        });
        let tonemap = looked.await.ok().flatten().ok_or(Fault::HelperFailed)?;
        let by = by.min(tokio::time::Instant::now() + FRAME_BOUND);
        let made = self.sample(&window, &folder, taken.stream, tonemap, stop, by).await;
        let still = folder.join(scryer_transcode_command::still_file(0));
        let read = tokio::task::spawn_blocking(move || {
            let still = made.and_then(|()| {
                let found = std::fs::symlink_metadata(&still).map_err(|_| Fault::NotDecoded)?;
                if found.len() > MAX_STILL_BYTES {
                    return Err(Fault::TooLarge);
                }
                std::fs::read(&still).map_err(|_| Fault::NotDecoded)
            });
            // The next one's is made anew.
            let _ = std::fs::remove_dir_all(&folder);
            still
        });
        read.await.map_err(|_| Fault::NotDecoded)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::lifecycle_tests::{answer, link_pair, worker};

    /// A preview whose upload the core never confirms ends when the time of
    /// the previews is over, not when the pass would stall.
    #[tokio::test(start_paused = true)]
    async fn an_unconfirmed_preview_ends_with_the_time_of_the_previews() {
        const LEFT: Duration = Duration::from_secs(5);
        let (worker, _notices, stop, dir) = worker("preview-late", |cfg| cfg.timeouts.pass_stall = Duration::from_secs(3600)).await;
        let h = worker.hold_drive("slot", "disc");
        let (link, mut asked) = link_pair().await;
        worker.links.set(Some(link));
        let core = async {
            let (_, block) = asked.recv().await.unwrap();
            answer(block, 204);
            // The finish is held, and never answered.
            asked.recv().await.unwrap()
        };
        let begun = tokio::time::Instant::now();
        let target = Target::EarlyPreview { run: 1, index: 0 };
        let (sent, _held) = tokio::join!(worker.preview_sent(&h, target, Bytes::from_static(b"a still"), begun + LEFT), core);
        assert_eq!(sent, Err(Fault::TimedOut));
        assert!(begun.elapsed() < LEFT + Duration::from_secs(1), "{:?}", begun.elapsed());
        assert!(!h.cancel.is_cancelled(), "the pass goes on");
        stop.cancel();
        let _ = std::fs::remove_dir_all(dir);
    }
}
