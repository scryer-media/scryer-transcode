//! What a disc read tells the core of its reader: how far it has read, and
//! that it has ended.
//!
//! The end is told by the reader's own task as it ends, so it does not wait
//! for a file that goes up meanwhile. It is told with the last bytes the reader
//! reported, which may still wait behind that file to be taken: once they are,
//! they say nothing new and are not told. A notice can be lost with its link, and
//! nothing follows the one of the end: it is sent again on the next link
//! while the run lasts.
//!
//! Before a menu can be drawn ahead of any read, MakeMKV may have to write a
//! decrypted image of the disc's start. That has no reader, and is told as a
//! phase of its own ([`ReaderPhase::MenuImage`]) with the image's bytes.
use super::*;
use scryer_transcode_link::messages::ReaderPhase;

/// The control stream's queue of framed notices, while a session is up.
pub(super) type NoticeQueue = Arc<Mutex<Option<mpsc::Sender<Bytes>>>>;

/// Send `n` when the control stream is up and its queue has room.
pub(super) fn send_notice(queue: &Mutex<Option<mpsc::Sender<Bytes>>>, log: &Logger, n: &Notice) {
    let frame = match encode_notice(n) {
        Ok(f) => f,
        Err(e) => return log.warn("worker::link", format!("notice not sent: {e}")),
    };
    let sent = queue.locked().as_ref().is_some_and(|q| q.try_send(frame).is_ok());
    if !sent {
        log.warn("worker::link", "notice not sent: the control stream is down or its queue is full");
    }
}

/// The reader of a job's current run, as the core is told of it.
pub(super) struct ReaderProgress {
    job: String,
    queue: NoticeQueue,
    log: Logger,
    /// Held while a notice is queued, so the core sees them in order.
    told: Mutex<Option<Told>>,
    /// The image being written for the disc's menu.
    image: Mutex<Option<ImageTold>>,
    /// How many readers have begun: the next one's number.
    begun: AtomicU64,
}

/// One reader's start, for its own task to end it by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Begun(u64);

struct Told {
    /// Which start this is.
    begun: Begun,
    run: u32,
    /// The furthest the reader said it has read, of `total`.
    read: u64,
    total: u64,
    phase: ReaderPhase,
    /// The bytes last told while it read, and when.
    notice: Option<(u64, Instant)>,
}

impl Told {
    /// The reader said it has read `read` of `total`.
    fn reach(&mut self, read: u64, total: u64) {
        self.total = total;
        self.read = self.read.max(read).min(total);
    }
}

/// The image a menu is taken from, as it was last told.
#[derive(Clone, Copy)]
struct ImageTold {
    run: u32,
    /// How much there is, of `need`.
    bytes: u64,
    need: u64,
    at: Instant,
}

impl ReaderProgress {
    pub(super) fn new(job: String, queue: NoticeQueue, log: Logger) -> Self {
        Self { job, queue, log, told: Mutex::new(None), image: Mutex::new(None), begun: AtomicU64::new(0) }
    }

    /// A reader of `run` starts, to read `total` bytes. The core is told at
    /// once only when it takes the place of one that ended. A reader of the
    /// same run whose task has not said it ended yet has ended all the same:
    /// it is told as finished first, with what it had read.
    pub(super) fn begin(&self, run: u32, total: u64) -> Begun {
        let mut told = self.told.locked();
        if let Some(t) = told.as_mut().filter(|t| t.run == run && t.phase != ReaderPhase::Finished) {
            t.phase = ReaderPhase::Finished;
            self.send(t);
        }
        let replaces = told.as_ref().is_some_and(|t| t.run == run);
        let begun = Begun(self.begun.fetch_add(1, Ordering::Relaxed));
        let now = told.insert(Told { begun, run, read: 0, total, phase: ReaderPhase::Reading, notice: None });
        if replaces {
            self.send(now);
        }
        begun
    }

    /// The reader said it has read `read` of `total`: told at most every
    /// [`PROGRESS_NOTICE_EVERY_SECS`], and at once when that is all of it.
    /// Taken only after the reader ended, it is not told: its end was.
    pub(super) fn read(&self, read: u64, total: u64) {
        let mut told = self.told.locked();
        let Some(t) = told.as_mut() else { return };
        t.reach(read, total);
        let due = t.phase != ReaderPhase::Finished
            && t.notice.is_none_or(|(before, at)| t.read > before && (t.read == total || at.elapsed() >= Duration::from_secs(PROGRESS_NOTICE_EVERY_SECS)));
        if due {
            self.send(t);
            t.notice = Some((t.read, Instant::now()));
        }
    }

    /// The reader that began as `begun` has ended, however it did. Said
    /// after another has begun, it says nothing of that one. `last` is the
    /// newest progress it reported, as bytes read and their total.
    pub(super) fn finished_of(&self, begun: Begun, last: Option<(u64, u64)>) {
        self.end(last, |t| t.begun == begun);
    }

    fn end(&self, last: Option<(u64, u64)>, which: impl FnOnce(&Told) -> bool) {
        let mut told = self.told.locked();
        if let Some(t) = told.as_mut().filter(|t| t.phase != ReaderPhase::Finished && which(t)) {
            if let Some((read, total)) = last {
                t.reach(read, total);
            }
            t.phase = ReaderPhase::Finished;
            self.send(t);
        }
    }

    /// The image the menu of `run` is taken from has `bytes` of the `need`
    /// it has to have: told at once when it begins, and then at most every
    /// [`PROGRESS_NOTICE_EVERY_SECS`].
    pub(super) fn image(&self, run: u32, bytes: u64, need: u64) {
        let mut image = self.image.locked();
        let bytes = bytes.min(need);
        let same = image.as_ref().filter(|told| told.run == run && told.need == need);
        let due = same.is_none_or(|told| told.at.elapsed() >= Duration::from_secs(PROGRESS_NOTICE_EVERY_SECS));
        let at = same.filter(|_| !due).map_or_else(Instant::now, |told| told.at);
        let now = image.insert(ImageTold { run, bytes, need, at });
        if due {
            self.send_image(now);
        }
    }

    /// The image is over, with `bytes`: told once, and nothing after it is
    /// told as the image.
    pub(super) fn image_over(&self, bytes: u64) {
        if let Some(told) = self.image.locked().take() {
            self.send_image(&ImageTold { bytes: bytes.min(told.need), ..told });
        }
    }

    fn send_image(&self, told: &ImageTold) {
        let notice = Notice::PassProgress {
            job: self.job.clone(),
            run: told.run,
            encoded_us: 0,
            read_bytes: Some(told.bytes),
            total_bytes: Some(told.need),
            reader_phase: Some(ReaderPhase::MenuImage),
        };
        send_notice(&self.queue, &self.log, &notice);
    }

    /// The current reader has ended, however it did, with `last` as in
    /// [`Self::finished_of`].
    pub(super) fn finished(&self, last: Option<(u64, u64)>) {
        self.end(last, |_| true);
    }

    /// A new link is up: tell it of `run`'s reader when that has ended.
    pub(super) fn tell_finished_again(&self, run: u32) {
        let told = self.told.locked();
        if let Some(t) = told.as_ref().filter(|t| t.run == run && t.phase == ReaderPhase::Finished) {
            self.send(t);
        }
    }

    /// Work of `run` with no reader goes on, a disc's menu being fetched or
    /// drawn: the core is told that the pass runs, with how far the menu's
    /// image is while one is written, and else with what the run's reader
    /// last had read. Nothing is told while no session is up.
    pub(super) fn working(&self, run: u32) {
        if self.queue.locked().is_none() {
            return;
        }
        if let Some(told) = self.image.locked().as_ref().filter(|told| told.run == run) {
            return self.send_image(told);
        }
        let told = self.told.locked();
        if let Some(t) = told.as_ref().filter(|t| t.run == run) {
            return self.send(t);
        }
        let (read_bytes, total_bytes, reader_phase) = (None, None, None);
        let notice = Notice::PassProgress { job: self.job.clone(), run, encoded_us: 0, read_bytes, total_bytes, reader_phase };
        send_notice(&self.queue, &self.log, &notice);
    }

    fn send(&self, t: &Told) {
        let notice = Notice::PassProgress {
            job: self.job.clone(),
            run: t.run,
            encoded_us: 0,
            read_bytes: Some(t.read),
            total_bytes: Some(t.total),
            reader_phase: Some(t.phase),
        };
        send_notice(&self.queue, &self.log, &notice);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scryer_transcode_link::messages::NoticeReader;

    fn rig() -> (ReaderProgress, mpsc::Receiver<Bytes>) {
        let (tx, rx) = mpsc::channel(8);
        (ReaderProgress::new("j".into(), Arc::new(Mutex::new(Some(tx))), Logger::quiet()), rx)
    }

    /// Every notice sent so far, as its bytes and the reader's phase.
    fn said(rx: &mut mpsc::Receiver<Bytes>) -> Vec<(u64, u64, ReaderPhase)> {
        let mut reader = NoticeReader::default();
        while let Ok(frame) = rx.try_recv() {
            reader.feed(&frame);
        }
        std::iter::from_fn(|| reader.next_notice().unwrap())
            .map(|n| match n {
                Notice::PassProgress { read_bytes: Some(read), total_bytes: Some(total), reader_phase: Some(phase), .. } => (read, total, phase),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    /// A reader that ends short of its total is told as ended, once, with
    /// what it had read.
    #[test]
    fn a_reader_that_ends_short_is_told_as_finished() {
        use ReaderPhase::*;
        let (p, mut rx) = rig();
        p.begin(1, 100);
        assert_eq!(said(&mut rx), [], "nothing is read yet");
        p.read(10, 100);
        // Not due for a notice of its own.
        p.read(97, 100);
        p.finished(None);
        p.finished(None);
        assert_eq!(said(&mut rx), [(10, 100, Reading), (97, 100, Finished)]);
        // One that said nothing of its progress, and one that said too much.
        p.begin(2, 100);
        p.finished(None);
        p.begin(3, 100);
        p.read(120, 100);
        p.finished(None);
        assert_eq!(said(&mut rx), [(0, 100, Finished), (100, 100, Reading), (100, 100, Finished)]);
    }

    /// Progress that still waits when the reader ends is told with its end,
    /// and not as a second end once it is taken.
    #[test]
    fn progress_taken_after_the_end_is_told_with_the_end_and_once() {
        use ReaderPhase::*;
        let (p, mut rx) = rig();
        let begun = p.begin(1, 25);
        p.finished_of(begun, Some((22, 35)));
        p.read(22, 35);
        assert_eq!(said(&mut rx), [(22, 35, Finished)]);
        p.begin(1, 25);
        p.read(30, 35);
        assert_eq!(said(&mut rx), [(0, 25, Reading), (30, 35, Reading)]);
    }

    #[test]
    fn the_next_reader_of_a_run_is_reading_again() {
        use ReaderPhase::*;
        let (p, mut rx) = rig();
        p.begin(1, 100);
        p.finished(None);
        p.begin(1, 100);
        assert_eq!(said(&mut rx), [(0, 100, Finished), (0, 100, Reading)]);
    }

    /// A reader's task that says it ended only after the next reader began
    /// ends its own reader and not the next.
    #[test]
    fn an_end_said_late_does_not_end_the_next_reader() {
        use ReaderPhase::*;
        let (p, mut rx) = rig();
        let first = p.begin(1, 100);
        p.read(10, 100);
        let second = p.begin(1, 120);
        p.finished_of(first, None);
        p.read(50, 120);
        assert_eq!(said(&mut rx), [(10, 100, Reading), (10, 100, Finished), (0, 120, Reading), (50, 120, Reading)]);
        p.finished_of(second, None);
        assert_eq!(said(&mut rx), [(50, 120, Finished)]);
    }

    /// Work past the reader tells of the run again and changes nothing.
    #[test]
    fn work_past_the_reader_is_told_as_the_run_going_on() {
        let (p, mut rx) = rig();
        p.begin(1, 100);
        p.read(100, 100);
        p.finished(None);
        p.working(1);
        let finished = (100, 100, ReaderPhase::Finished);
        assert_eq!(said(&mut rx), [(100, 100, ReaderPhase::Reading), finished, finished]);
        // A run with no reader has no numbers to tell.
        p.working(2);
        let mut reader = NoticeReader::default();
        reader.feed(&rx.try_recv().unwrap());
        let bare = Notice::PassProgress { job: "j".into(), run: 2, encoded_us: 0, read_bytes: None, total_bytes: None, reader_phase: None };
        assert_eq!(reader.next_notice().unwrap(), Some(bare));
        *p.queue.locked() = None;
        p.working(1);
        assert!(rx.try_recv().is_err());
    }

    /// The bytes of a menu's image are told as its own phase, bounded in
    /// rate and by what is needed, until it is over.
    #[test]
    fn a_menus_image_is_told_as_a_phase_of_its_own() {
        use ReaderPhase::*;
        let (p, mut rx) = rig();
        p.image(1, 0, 100);
        // Not due for a notice of its own.
        p.image(1, 40, 100);
        assert_eq!(said(&mut rx), [(0, 100, MenuImage)]);
        p.working(1);
        assert_eq!(said(&mut rx), [(40, 100, MenuImage)]);
        p.image_over(130);
        p.image_over(130);
        assert_eq!(said(&mut rx), [(100, 100, MenuImage)]);
        // A reader of the run is told as one again.
        p.begin(1, 50);
        p.working(1);
        assert_eq!(said(&mut rx), [(0, 50, Reading)]);
    }

    /// The end that was told to no link is told to the next one, for the run
    /// it is of and no other.
    #[test]
    fn an_end_no_link_heard_is_told_to_the_next() {
        let (p, _) = rig();
        *p.queue.locked() = None;
        p.begin(1, 100);
        p.read(97, 100);
        p.tell_finished_again(1);
        p.finished(None);
        let (tx, mut rx) = mpsc::channel(8);
        *p.queue.locked() = Some(tx);
        p.tell_finished_again(2);
        assert_eq!(said(&mut rx), []);
        p.tell_finished_again(1);
        assert_eq!(said(&mut rx), [(97, 100, ReaderPhase::Finished)]);
    }
}
