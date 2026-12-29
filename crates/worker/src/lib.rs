//! The transcode worker.

pub mod cache;
pub mod cli;
pub mod client;
pub mod config;
pub mod config_error;
pub mod config_file;
pub mod control_pipe;
mod dial;
pub mod discover;
#[cfg(any(test, feature = "fault-injection"))]
pub mod fault;
pub mod fsx;
pub mod guard;
pub mod log_file;
pub mod logging;
pub mod loopback;
pub mod mapped;
pub mod metrics;
pub mod panicguard;
pub mod peer;
pub mod probe;
pub mod state;
pub mod sysinfo;
pub mod worker;

/// Locks that never pass a panic on. State that outlives a job (the
/// worker's job table, the logger, the loopback's routes, the panic record)
/// is only ever changed in steps that leave it whole, so a panic elsewhere
/// while one of its locks was held leaves it usable; state a panicking pass
/// may have left half-changed (its cache, its route) is dropped with the
/// job instead of being read again.
pub(crate) trait LockExt<T: ?Sized> {
    type Guard<'a>
    where
        Self: 'a;
    fn locked(&self) -> Self::Guard<'_>;
}

impl<T: ?Sized> LockExt<T> for std::sync::Mutex<T> {
    type Guard<'a>
        = std::sync::MutexGuard<'a, T>
    where
        Self: 'a;
    fn locked(&self) -> std::sync::MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// [`LockExt`] for a reader-writer lock.
pub(crate) trait RwLockExt<T: ?Sized> {
    fn read_locked(&self) -> std::sync::RwLockReadGuard<'_, T>;
    fn write_locked(&self) -> std::sync::RwLockWriteGuard<'_, T>;
}

impl<T: ?Sized> RwLockExt<T> for std::sync::RwLock<T> {
    fn read_locked(&self) -> std::sync::RwLockReadGuard<'_, T> {
        self.read().unwrap_or_else(|e| e.into_inner())
    }
    fn write_locked(&self) -> std::sync::RwLockWriteGuard<'_, T> {
        self.write().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
pub(crate) mod testutil {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A fresh, empty folder under the system temporary folder.
    pub fn temp(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!("scryer-tx-test-{tag}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A child process, killed and reaped when dropped, a failing test
    /// included: nothing a test starts outlives it.
    pub struct Reaped(pub std::process::Child);

    impl Reaped {
        /// How the child exited, once it has; `None` when it still runs
        /// after `bound`, a failure bound and never a wait of that length.
        #[cfg(unix)]
        pub fn exited(&mut self, bound: std::time::Duration) -> Option<std::process::ExitStatus> {
            let give_up = std::time::Instant::now() + bound;
            loop {
                match self.0.try_wait().unwrap() {
                    None if std::time::Instant::now() < give_up => std::thread::yield_now(),
                    status => return status,
                }
            }
        }
    }

    impl Drop for Reaped {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}
