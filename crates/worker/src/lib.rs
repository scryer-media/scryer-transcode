//! The transcode worker.

pub mod cache;
pub mod child;
pub mod client;
pub mod config;
pub mod discover;
pub mod fsx;
pub mod guard;
pub mod logging;
pub mod loopback;
pub mod peer;
pub mod probe;
pub mod state;
pub mod sysinfo;
pub mod worker;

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

    /// The ffmpeg on `PATH`, for tests that run a real one; `None` skips them.
    pub fn ffmpeg() -> Option<PathBuf> {
        let path = std::env::var_os("PATH")?;
        let name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
        std::env::split_paths(&path).map(|d| d.join(name)).find(|p| p.is_file())
    }
}
