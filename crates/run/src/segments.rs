//! Taking the segments ffmpeg closes while it runs.
//!
//! ffmpeg says nothing when it closes a segment; it adds the segment's name
//! to its segment list. The list is read every poll and once more at once
//! when ffmpeg has exited, and each new name is checked and handed to the
//! [`SegmentSite`], which takes the segment (uploads it, moves it into
//! place) and removes it from where ffmpeg wrote it.

use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::anyhow;
use scryer_transcode_command::segments::{closed_segments, segment_index};
use scryer_transcode_command::translate::check_scratch_name;
use scryer_transcode_link::pass::PassWatch;
use tokio_util::sync::CancellationToken;

/// Why a segment could not be taken, and the result of taking one, for a
/// [`SegmentSite`] outside this workspace.
pub use anyhow::{Error as TakeError, Result as TakeResult};

/// Where a pass's ffmpeg writes its segments, and what taking one means.
pub trait SegmentSite: Sync {
    /// The segment list's text as it stands; empty while there is none.
    fn read_list(&self, list: &str) -> impl Future<Output = String> + Send;

    /// `waiting` segments are closed and not yet taken. Called before they
    /// are taken, at every look; always 0 for a pass that writes none.
    fn closed_waiting(&self, waiting: usize) {
        let _ = waiting;
    }

    /// Take the closed segment `name` (`index` in the pass): keep it where
    /// the caller wants it and remove it from where ffmpeg wrote it.
    /// Returns its size in bytes. An error stops the pass.
    fn take(&self, index: u32, name: &str) -> impl Future<Output = anyhow::Result<u64>> + Send;

    /// The bytes the pass holds in its run folder now and, when `free` is
    /// asked for, the scratch's free bytes (`None` when they cannot be
    /// read).
    fn measure(&self, free: bool) -> impl Future<Output = (u64, Option<u64>)> + Send;

    /// The scratch has fewer than `need` bytes free and the pass is about to
    /// be stopped for it. A site that keeps things on the scratch it can do
    /// without gives up as few of them as are needed, and returns the bytes
    /// free after that; `None`: it has nothing to give up.
    fn make_room(&self, need: u64) -> impl Future<Output = Option<u64>> + Send {
        let _ = need;
        std::future::ready(None)
    }
}

/// How segments are watched.
#[derive(Clone, Copy, Debug)]
pub struct SegmentWatch<'a> {
    /// The segment list's name in the run folder; `None` when the pass
    /// writes no segments.
    pub list: Option<&'a str>,
    /// How often the list and the scratch are looked at while ffmpeg runs.
    pub poll: Duration,
    /// Below this many free bytes in the scratch, once the site has made what
    /// room it can, the pass is stopped (0: no floor).
    pub floor_bytes: u64,
}

/// Take each segment ffmpeg has closed, in the list's order, until ffmpeg
/// has exited (`watch.exited`, woken by `watch.exit`) and the list was read
/// once more, or the pass was aborted. After each look, and every poll while
/// a segment is being taken, the run folder's size goes to
/// `watch.scratch_now` and `watch.peak_scratch`; while ffmpeg runs, a
/// scratch below the floor that [`SegmentSite::make_room`] does not bring
/// back above it sets `watch.scratch_low` and cancels `abort`. A take under
/// way is dropped then: the pass is over, and its run folder goes with it.
/// A name outside the run folder or one that is not a segment is an error;
/// so is a failed [`SegmentSite::take`].
pub async fn watch_segments<S: SegmentSite>(site: &S, how: SegmentWatch<'_>, watch: &PassWatch, abort: &CancellationToken) -> anyhow::Result<()> {
    let mut done = 0usize;
    loop {
        let last = watch.exited.load(Ordering::SeqCst);
        if let Some(list) = how.list {
            let csv = site.read_list(list).await;
            let closed = closed_segments(&csv);
            site.closed_waiting(closed.len().saturating_sub(done));
            for name in closed.into_iter().skip(done) {
                check_scratch_name(name).map_err(|r| anyhow!("the segment list names a file outside the run folder ({})", r.code))?;
                let index = segment_index(name).ok_or_else(|| anyhow!("the segment list names a file that is not a segment"))?;
                let size = tokio::select! {
                    biased;
                    taken = site.take(index, name) => taken?,
                    () = room_runs_out(site, how, watch, abort) => return Ok(()),
                };
                watch.segments_up.fetch_add(size, Ordering::Relaxed);
                done += 1;
            }
        } else {
            site.closed_waiting(0);
        }
        look_at_room(site, how, watch, abort, last).await;
        if last || abort.is_cancelled() {
            return Ok(());
        }
        tokio::select! {
            _ = tokio::time::sleep(how.poll) => {}
            _ = watch.exit.notified() => {}
        }
    }
}

/// Measure the run folder and, unless ffmpeg has `exited`, the scratch: one
/// below the floor that the site cannot bring back above it stops the pass.
/// `false` when it did.
async fn look_at_room<S: SegmentSite>(site: &S, how: SegmentWatch<'_>, watch: &PassWatch, abort: &CancellationToken, exited: bool) -> bool {
    let (now, mut free) = site.measure(how.floor_bytes > 0 && !exited).await;
    watch.scratch_now.store(now, Ordering::Relaxed);
    watch.peak_scratch.fetch_max(now, Ordering::Relaxed);
    let low = |free: Option<u64>| free.is_some_and(|f| f < how.floor_bytes);
    if low(free) {
        free = site.make_room(how.floor_bytes).await.or(free);
    }
    if low(free) {
        watch.scratch_low.store(true, Ordering::SeqCst);
        abort.cancel();
        return false;
    }
    true
}

/// Look at the room every poll, until there is too little and the pass was
/// stopped for it.
async fn room_runs_out<S: SegmentSite>(site: &S, how: SegmentWatch<'_>, watch: &PassWatch, abort: &CancellationToken) {
    loop {
        tokio::time::sleep(how.poll).await;
        if !look_at_room(site, how, watch, abort, watch.exited.load(Ordering::SeqCst)).await {
            return;
        }
    }
}

/// The bytes of the plain files directly in `dir`; 0 when it cannot be
/// read. Blocking: call it off the async runtime.
pub fn dir_bytes(dir: &std::path::Path) -> u64 {
    std::fs::read_dir(dir).map(|rd| rd.flatten().filter_map(|e| e.metadata().ok()).filter(|m| m.is_file()).map(|m| m.len()).sum()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A site whose list, takes and space are scripted.
    #[derive(Default)]
    struct Script {
        list: Mutex<String>,
        taken: Mutex<Vec<(u32, String)>>,
        waiting: Mutex<Vec<usize>>,
        free: Option<u64>,
        /// The bytes free once it has made room, when it can.
        makes: Option<u64>,
        asked_room: Mutex<Vec<u64>>,
        asked_free: Mutex<Vec<bool>>,
        fail_take: bool,
        /// A take waits here until it is let through.
        gate: Option<tokio::sync::Semaphore>,
    }

    impl SegmentSite for Script {
        async fn read_list(&self, list: &str) -> String {
            assert_eq!(list, "v.csv");
            self.list.lock().unwrap().clone()
        }
        fn closed_waiting(&self, waiting: usize) {
            self.waiting.lock().unwrap().push(waiting);
        }
        async fn take(&self, index: u32, name: &str) -> anyhow::Result<u64> {
            if self.fail_take {
                anyhow::bail!("refused");
            }
            if let Some(gate) = &self.gate {
                gate.acquire().await.unwrap().forget();
            }
            self.taken.lock().unwrap().push((index, name.to_string()));
            Ok(100 + u64::from(index))
        }
        async fn measure(&self, free: bool) -> (u64, Option<u64>) {
            self.asked_free.lock().unwrap().push(free);
            (7, if free { self.free } else { None })
        }
        async fn make_room(&self, need: u64) -> Option<u64> {
            self.asked_room.lock().unwrap().push(need);
            self.makes
        }
    }

    const HOW: SegmentWatch<'static> = SegmentWatch { list: Some("v.csv"), poll: Duration::from_secs(3600), floor_bytes: 10 };

    /// Once ffmpeg has exited the list is read once more and every closed
    /// segment is taken once, in order; the free space is not asked for.
    #[tokio::test]
    async fn after_the_exit_every_closed_segment_is_taken_once() {
        let site = Script { list: Mutex::new("v0000.mkv,0,1\nv0001.mkv,1,2\n".into()), free: Some(5), ..Default::default() };
        let watch = PassWatch::default();
        watch.exited.store(true, Ordering::SeqCst);
        watch_segments(&site, HOW, &watch, &CancellationToken::new()).await.unwrap();
        assert_eq!(*site.taken.lock().unwrap(), vec![(0, "v0000.mkv".into()), (1, "v0001.mkv".into())]);
        assert_eq!(*site.waiting.lock().unwrap(), vec![2]);
        assert_eq!(*site.asked_free.lock().unwrap(), vec![false]);
        assert_eq!(watch.segments_up.load(Ordering::Relaxed), 201);
        assert_eq!((watch.scratch_now.load(Ordering::Relaxed), watch.peak_scratch.load(Ordering::Relaxed)), (7, 7));
        assert!(!watch.scratch_low.load(Ordering::SeqCst));
    }

    /// While ffmpeg runs, a scratch below the floor stops the pass.
    #[tokio::test]
    async fn a_scratch_below_the_floor_aborts_the_pass() {
        let site = Script { free: Some(9), ..Default::default() };
        let (watch, abort) = (PassWatch::default(), CancellationToken::new());
        watch_segments(&site, HOW, &watch, &abort).await.unwrap();
        assert!(abort.is_cancelled());
        assert!(watch.scratch_low.load(Ordering::SeqCst));
        assert_eq!(*site.asked_free.lock().unwrap(), vec![true]);
    }

    /// A site that can make the room is asked for it before the pass is
    /// stopped, and only when the scratch is below the floor.
    #[tokio::test]
    async fn a_site_makes_room_before_the_pass_is_stopped() {
        // Free, free once room was made, asked for, stopped.
        for (free, makes, asked, low) in [(9, Some(10), vec![10], false), (9, Some(9), vec![10], true), (9, None, vec![10], true), (10, Some(0), vec![], false)]
        {
            let site = Script { free: Some(free), makes, ..Default::default() };
            let (watch, abort) = (PassWatch::default(), CancellationToken::new());
            // The first look is with ffmpeg running, the next after its exit.
            let exit = async {
                while site.waiting.lock().unwrap().is_empty() && !abort.is_cancelled() {
                    tokio::task::yield_now().await;
                }
                watch.exited.store(true, Ordering::SeqCst);
                watch.exit.notify_one();
            };
            let (r, ()) =
                tokio::time::timeout(Duration::from_secs(60), async { tokio::join!(watch_segments(&site, HOW, &watch, &abort), exit) }).await.unwrap();
            r.unwrap();
            assert_eq!(*site.asked_room.lock().unwrap(), asked, "{free} {makes:?}");
            assert_eq!((watch.scratch_low.load(Ordering::SeqCst), abort.is_cancelled()), (low, low), "{free} {makes:?}");
        }
    }

    /// A segment that takes long to go up does not keep the scratch from
    /// being looked at: room is made for it meanwhile, and the pass stops
    /// when there is none to make.
    #[tokio::test(start_paused = true)]
    async fn a_pending_take_does_not_keep_the_scratch_from_being_looked_at() {
        let list = || Mutex::new("v0000.mkv,0,1\n".to_owned());
        let gate = || Some(tokio::sync::Semaphore::new(0));

        let site = Script { list: list(), free: Some(9), gate: gate(), ..Default::default() };
        let (watch, abort) = (PassWatch::default(), CancellationToken::new());
        // Only a failure bound: paused time gets there when nothing else is due.
        let bound = HOW.poll * 100;
        tokio::time::timeout(bound, watch_segments(&site, HOW, &watch, &abort)).await.expect("the pending take is given up").unwrap();
        assert!(watch.scratch_low.load(Ordering::SeqCst) && abort.is_cancelled());
        assert_eq!(*site.asked_room.lock().unwrap(), [HOW.floor_bytes]);
        assert!(site.taken.lock().unwrap().is_empty());
        assert_eq!(watch.peak_scratch.load(Ordering::Relaxed), 7);

        let site = Script { list: list(), free: Some(9), makes: Some(10), gate: gate(), ..Default::default() };
        let (watch, abort) = (PassWatch::default(), CancellationToken::new());
        let let_through = async {
            while site.asked_room.lock().unwrap().len() < 2 {
                tokio::time::sleep(HOW.poll).await;
            }
            watch.exited.store(true, Ordering::SeqCst);
            watch.exit.notify_one();
            site.gate.as_ref().unwrap().add_permits(1);
        };
        let (watched, ()) =
            tokio::time::timeout(bound, async { tokio::join!(watch_segments(&site, HOW, &watch, &abort), let_through) }).await.expect("the take ends");
        watched.unwrap();
        assert!(!watch.scratch_low.load(Ordering::SeqCst) && !abort.is_cancelled());
        assert_eq!(*site.taken.lock().unwrap(), [(0, "v0000.mkv".to_owned())]);
    }

    /// A segment taken at one look is not taken again at the next, and the
    /// exit wakes the watch at once.
    #[tokio::test]
    async fn a_segment_is_taken_once_across_looks() {
        let site = Script { list: Mutex::new("v0000.mkv,0,1\n".into()), free: Some(100), ..Default::default() };
        let (watch, abort) = (PassWatch::default(), CancellationToken::new());
        let run = watch_segments(&site, HOW, &watch, &abort);
        let drive = async {
            // Wait for the first look to have taken the first segment.
            while site.taken.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
            site.list.lock().unwrap().push_str("v0001.mkv,1,2\n");
            watch.exited.store(true, Ordering::SeqCst);
            watch.exit.notify_one();
        };
        let (r, ()) = tokio::time::timeout(Duration::from_secs(60), async { tokio::join!(run, drive) }).await.expect("the exit ends the watch");
        r.unwrap();
        assert_eq!(*site.taken.lock().unwrap(), vec![(0, "v0000.mkv".into()), (1, "v0001.mkv".into())]);
    }

    /// A pass that writes no segments never has one waiting, and the site is
    /// told so: what it holds until a segment is confirmed can go.
    #[tokio::test]
    async fn a_pass_without_segments_has_none_waiting() {
        let (site, watch) = (Script::default(), PassWatch::default());
        watch.exited.store(true, Ordering::SeqCst);
        watch_segments(&site, SegmentWatch { list: None, ..HOW }, &watch, &CancellationToken::new()).await.unwrap();
        assert_eq!(*site.waiting.lock().unwrap(), vec![0]);
    }

    #[tokio::test]
    async fn bad_names_and_failed_takes_are_errors() {
        let watch = PassWatch::default();
        watch.exited.store(true, Ordering::SeqCst);
        for list in ["../v0000.mkv,0,1\n", "notes.txt,0,1\n"] {
            let site = Script { list: Mutex::new(list.into()), ..Default::default() };
            assert!(watch_segments(&site, HOW, &watch, &CancellationToken::new()).await.is_err(), "{list}");
            assert!(site.taken.lock().unwrap().is_empty());
        }
        let site = Script { list: Mutex::new("v0000.mkv,0,1\n".into()), fail_take: true, ..Default::default() };
        assert!(watch_segments(&site, HOW, &watch, &CancellationToken::new()).await.is_err());
    }
}
