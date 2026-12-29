//! The way a reader's events reach the read, within a bound whatever the
//! reader writes and however long the read is busy uploading.
//!
//! Progress and signs of work are coalesced: only the newest progress and
//! whether a sign came wait to be taken. File events wait in order, at most
//! [`MAX_READER_FILES`] of them: a reader names each file once, and one
//! naming more files than a disc can have is past what is kept. What it
//! suspects is taken before all of them, each file once, so that whoever
//! looks at the tree on its progress has heard of a fault that came first;
//! past that many files, any file is suspect.

use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{Notify, watch};

use super::{ReaderEvent, Suspect};

/// The most files a reader's events and results are taken for, the bound
/// of a disc's listing.
pub const MAX_READER_FILES: usize = scryer_transcode_command::MAX_DISC_FILES;

#[derive(Default)]
struct Waiting {
    preparing: bool,
    progress: Option<ReaderEvent>,
    /// The bytes of the newest progress sent, taken or not.
    newest: Option<(u64, u64)>,
    files: VecDeque<ReaderEvent>,
    suspects: Suspects,
}

#[derive(Default)]
struct Suspects {
    any: bool,
    writing: bool,
    /// Those waiting to be taken, and all named so far.
    files: VecDeque<String>,
    named: BTreeSet<String>,
}

impl Suspects {
    fn add(&mut self, suspect: Suspect) {
        match suspect {
            Suspect::Any => self.any = true,
            Suspect::Writing => self.writing = true,
            Suspect::File(path) if self.named.contains(&path) => {}
            Suspect::File(_) if self.named.len() == MAX_READER_FILES => self.any = true,
            Suspect::File(path) => {
                self.named.insert(path.clone());
                self.files.push_back(path);
            }
        }
    }

    fn take(&mut self) -> Option<ReaderEvent> {
        let suspect = if std::mem::take(&mut self.any) {
            Suspect::Any
        } else if std::mem::take(&mut self.writing) {
            Suspect::Writing
        } else {
            Suspect::File(self.files.pop_front()?)
        };
        Some(ReaderEvent::Suspect(suspect))
    }
}

#[derive(Default)]
struct Shared {
    waiting: Mutex<Waiting>,
    ready: Notify,
    /// Rung with every event, for [`Activity`].
    activity: watch::Sender<()>,
    senders: AtomicUsize,
    /// Every event sent, for a test of what a reader sends.
    #[cfg(test)]
    sent: Mutex<Vec<ReaderEvent>>,
}

impl Shared {
    fn waiting(&self) -> std::sync::MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A reader's side. Sending never waits.
pub struct EventSender(Arc<Shared>);

/// The read's side.
pub struct EventReceiver(Arc<Shared>);

/// Rings whenever the reader sent anything, for whoever waits beside the
/// [`EventReceiver`], which may be busy with an event for long. Each has one
/// of its own.
pub struct Activity {
    rung: watch::Receiver<()>,
    /// Keeps the sender of `rung`.
    _shared: Arc<Shared>,
}

impl Activity {
    /// Until an event was sent since this last returned, or since it was made.
    /// Cancel-safe.
    pub async fn next(&mut self) {
        // Never an error: the sender is there as long as this.
        let _ = self.rung.changed().await;
    }
}

/// The newest progress a reader sent, for its own task to say how far it had
/// read as it ends: the [`EventReceiver`] may be busy, with that progress
/// still waiting.
pub struct Newest(Arc<Shared>);

impl Newest {
    /// The bytes done and their total, taken by the read already or not.
    pub fn progress(&self) -> Option<(u64, u64)> {
        self.0.waiting().newest
    }
}

/// A new pair.
pub fn events() -> (EventSender, EventReceiver) {
    let shared = Arc::new(Shared { senders: AtomicUsize::new(1), ..Shared::default() });
    (EventSender(shared.clone()), EventReceiver(shared))
}

impl EventSender {
    pub fn send(&self, event: ReaderEvent) {
        #[cfg(test)]
        self.0.sent.lock().unwrap().push(event.clone());
        let mut w = self.0.waiting();
        match event {
            ReaderEvent::Preparing => w.preparing = true,
            ReaderEvent::Progress { bytes_done, bytes_total } => {
                w.newest = Some((bytes_done, bytes_total));
                w.progress = Some(event);
            }
            file @ ReaderEvent::FileDone { .. } if w.files.len() < MAX_READER_FILES => w.files.push_back(file),
            ReaderEvent::FileDone { .. } => {}
            ReaderEvent::Suspect(suspect) => w.suspects.add(suspect),
        }
        drop(w);
        self.0.ready.notify_one();
        self.0.activity.send_replace(());
    }
}

impl Clone for EventSender {
    fn clone(&self) -> Self {
        self.0.senders.fetch_add(1, Ordering::SeqCst);
        Self(self.0.clone())
    }
}

impl Drop for EventSender {
    fn drop(&mut self) {
        if self.0.senders.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.ready.notify_one();
        }
    }
}

impl EventReceiver {
    pub fn activity(&self) -> Activity {
        Activity { rung: self.0.activity.subscribe(), _shared: self.0.clone() }
    }

    pub fn newest(&self) -> Newest {
        Newest(self.0.clone())
    }

    /// Every event sent so far, in order, coalesced or not.
    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code, reason = "the reader tests that read it run on unix"))]
    pub(crate) fn sent(&self) -> Vec<ReaderEvent> {
        self.0.sent.lock().unwrap().clone()
    }

    /// The next event waiting, if any: what is suspect, a sign of work, then
    /// the newest progress, then the files in order.
    pub fn try_recv(&mut self) -> Option<ReaderEvent> {
        let mut w = self.0.waiting();
        if let Some(suspect) = w.suspects.take() {
            return Some(suspect);
        }
        if std::mem::take(&mut w.preparing) {
            return Some(ReaderEvent::Preparing);
        }
        w.progress.take().or_else(|| w.files.pop_front())
    }

    /// The next event, or None once every sender is gone and nothing waits.
    pub async fn recv(&mut self) -> Option<ReaderEvent> {
        loop {
            let shared = self.0.clone();
            let ready = shared.ready.notified();
            if let Some(event) = self.try_recv() {
                return Some(event);
            }
            if self.0.senders.load(Ordering::SeqCst) == 0 {
                return self.try_recv();
            }
            ready.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(n: usize) -> ReaderEvent {
        ReaderEvent::FileDone { path: format!("BDMV/STREAM/{n:05}.m2ts"), bytes_unreadable: None }
    }

    #[tokio::test]
    async fn progress_and_signs_of_work_are_coalesced_and_files_keep_their_order() {
        let (tx, mut rx) = events();
        for n in 0..10_000u64 {
            tx.send(ReaderEvent::Preparing);
            tx.send(ReaderEvent::Progress { bytes_done: n, bytes_total: 10_000 });
        }
        tx.send(file(1));
        tx.send(file(2));
        tx.send(ReaderEvent::Progress { bytes_done: 10_000, bytes_total: 10_000 });
        drop(tx);
        let mut got = Vec::new();
        while let Some(e) = rx.recv().await {
            got.push(e);
        }
        assert_eq!(got, [ReaderEvent::Preparing, ReaderEvent::Progress { bytes_done: 10_000, bytes_total: 10_000 }, file(1), file(2)]);
    }

    #[test]
    fn the_newest_progress_is_known_whether_it_was_taken_or_not() {
        let (tx, mut rx) = events();
        let newest = rx.newest();
        assert_eq!(newest.progress(), None);
        tx.send(ReaderEvent::Progress { bytes_done: 1, bytes_total: 3 });
        assert_eq!(newest.progress(), Some((1, 3)));
        assert!(rx.try_recv().is_some());
        assert_eq!(newest.progress(), Some((1, 3)));
        tx.send(ReaderEvent::Progress { bytes_done: 2, bytes_total: 3 });
        tx.send(file(1));
        drop(tx);
        assert_eq!(newest.progress(), Some((2, 3)));
    }

    #[tokio::test]
    async fn file_events_past_a_disc_s_bound_are_not_kept() {
        let (tx, mut rx) = events();
        for n in 0..=MAX_READER_FILES {
            tx.send(file(n));
        }
        let other = tx.clone();
        drop(tx);
        drop(other);
        let mut count = 0;
        while let Some(e) = rx.recv().await {
            assert_eq!(e, file(count));
            count += 1;
        }
        assert_eq!(count, MAX_READER_FILES);
    }

    #[tokio::test]
    async fn what_is_suspect_comes_first_and_each_file_once() {
        let (tx, mut rx) = events();
        tx.send(ReaderEvent::Progress { bytes_done: 1, bytes_total: 2 });
        for _ in 0..3 {
            tx.send(ReaderEvent::Suspect(Suspect::File("a".into())));
            tx.send(ReaderEvent::Suspect(Suspect::Writing));
        }
        let suspect = |s| Some(ReaderEvent::Suspect(s));
        assert_eq!(rx.try_recv(), suspect(Suspect::Writing));
        assert_eq!(rx.try_recv(), suspect(Suspect::File("a".into())));
        assert_eq!(rx.try_recv(), Some(ReaderEvent::Progress { bytes_done: 1, bytes_total: 2 }));
        assert_eq!(rx.try_recv(), None);
        for n in 0..=MAX_READER_FILES {
            tx.send(ReaderEvent::Suspect(Suspect::File(n.to_string())));
        }
        assert_eq!(rx.try_recv(), suspect(Suspect::Any));
    }

    #[tokio::test]
    async fn everyone_who_waits_for_activity_hears_of_it() {
        let (tx, rx) = events();
        let (mut one, mut other) = (rx.activity(), rx.activity());
        tx.send(file(1));
        one.next().await;
        // Not taken from it by the first.
        other.next().await;
    }

    #[tokio::test]
    async fn a_receiver_waits_for_the_next_event() {
        let (tx, mut rx) = events();
        let waiting = tokio::spawn(async move { rx.recv().await });
        tokio::task::yield_now().await;
        tx.send(file(7));
        assert_eq!(waiting.await.unwrap(), Some(file(7)));
    }
}
