//! Runs a job's work as its own tokio task, so a panic in it ends that task
//! only: the panic unwinds to the task's edge, the worker process goes on,
//! and the caller gets an [`Outcome::Panicked`] with the panic's message and
//! where it happened. No state is caught mid-change here: the task's own
//! values are dropped by the unwind, and what it shared is reached through
//! its own locks.
//!
//! [`install_hook`] adds a panic hook (keeping the one before it) that
//! records the message and location of a panic in a guarded task, keyed by
//! the task, for [`run`] to collect.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Mutex, Once, OnceLock};

use scryer_transcode_link::park::cut;

/// Longest panic message kept, in bytes.
pub const MAX_PANIC_TEXT: usize = 4096;
/// Most panics recorded and not yet collected.
const MAX_RECORDED: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanicInfo {
    pub message: String,
    /// `file:line:column`, when known.
    pub location: Option<String>,
}

impl PanicInfo {
    /// One line for a log record or a park report.
    pub fn describe(&self) -> String {
        match &self.location {
            Some(l) => format!("panicked at {l}: {}", self.message),
            None => format!("panicked: {}", self.message),
        }
    }
}

#[derive(Debug)]
pub enum Outcome<T> {
    Done(T),
    Panicked(PanicInfo),
    /// The task was aborted before it finished.
    Cancelled,
}

tokio::task_local! {
    static GUARDED: ();
}

static INSTALL: Once = Once::new();

fn recorded() -> &'static Mutex<HashMap<tokio::task::Id, PanicInfo>> {
    static R: OnceLock<Mutex<HashMap<tokio::task::Id, PanicInfo>>> = OnceLock::new();
    R.get_or_init(Default::default)
}

/// Add the recording panic hook once per process; the hook in place before
/// it still runs after it.
pub fn install_hook() {
    INSTALL.call_once(|| {
        let before = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if GUARDED.try_with(|_| ()).is_ok()
                && let Some(id) = tokio::task::try_id()
            {
                // What `PanicHookInfo::payload_as_str` (Rust 1.91) reads;
                // the worker builds on 1.89.
                let p = info.payload();
                let text = p.downcast_ref::<&str>().copied().or_else(|| p.downcast_ref::<String>().map(String::as_str));
                let message = cut(text.unwrap_or("a panic with no message"), MAX_PANIC_TEXT).to_string();
                let location = info.location().map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()));
                let mut r = recorded().lock().unwrap_or_else(|e| e.into_inner());
                if r.len() < MAX_RECORDED {
                    r.insert(id, PanicInfo { message, location });
                }
            }
            before(info);
        }));
    });
}

/// Aborts the task when the caller stops waiting for it.
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Run `work` as its own task and wait for it.
pub async fn run<F>(work: F) -> Outcome<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    install_hook();
    let task = tokio::spawn(GUARDED.scope((), work));
    let id = task.id();
    let _abort = AbortOnDrop(task.abort_handle());
    match task.await {
        Ok(v) => Outcome::Done(v),
        Err(e) if e.is_panic() => {
            crate::metrics::m::panics().inc();
            let hooked = recorded().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            Outcome::Panicked(hooked.unwrap_or_else(|| {
                let p = e.into_panic();
                let message = p
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| p.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "a panic with no message".into());
                PanicInfo { message: cut(&message, MAX_PANIC_TEXT).to_string(), location: None }
            }))
        }
        Err(_) => Outcome::Cancelled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LockExt;
    use std::time::Duration;

    /// A panic in the work becomes an outcome with its message and place,
    /// and the caller (and the process) goes on.
    #[tokio::test]
    async fn a_panic_becomes_an_outcome_and_the_caller_goes_on() {
        let out = run(async {
            let v: Vec<u8> = Vec::new();
            if v.is_empty() {
                panic!("the pass found no {}", "stream");
            }
            1
        })
        .await;
        let Outcome::Panicked(p) = out else { panic!("{out:?}") };
        assert_eq!(p.message, "the pass found no stream");
        assert!(p.location.as_deref().is_some_and(|l| l.contains("panicguard.rs")), "{p:?}");
        assert!(p.describe().contains("the pass found no stream"));
        assert!(matches!(run(async { 7 }).await, Outcome::Done(7)), "still working after a panic");
        assert!(recorded().locked().is_empty(), "collected");
    }

    #[tokio::test]
    async fn long_messages_are_cut_and_aborted_work_is_cancelled() {
        let Outcome::Panicked(p) = run(async { panic!("{}", "x".repeat(MAX_PANIC_TEXT * 2)) }).await else { panic!() };
        assert_eq!(p.message.len(), MAX_PANIC_TEXT);
        // Dropping the wait aborts the work: its values are dropped.
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let mut work = Box::pin(run(async move {
            let _held = tx;
            std::future::pending::<()>().await
        }));
        tokio::select! {
            biased;
            _ = &mut work => panic!("pending work ended"),
            _ = tokio::task::yield_now() => {}
        }
        drop(work);
        assert!(tokio::time::timeout(Duration::from_secs(60), rx).await.expect("aborted").is_err());
        // A panic outside a guarded task is left to the hook before ours.
        let plain = tokio::spawn(async { panic!("unguarded") }).await;
        assert!(plain.is_err());
        assert!(recorded().locked().is_empty());
    }
}
