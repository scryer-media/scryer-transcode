//! The worker's log in a file, in place of standard error, for a worker
//! that nobody reads the standard error of (`--log-file NAME`).
//!
//! The file is `NAME` in the folder [`LOG_DIR`] of the worker's private
//! state folder, never a path of the operator's choosing: a mistyped path
//! can then neither append to nor replace a file the worker did not make.
//! When a line would take the file past [`MAX_LOG_FILE`] it becomes
//! `NAME.1`, `NAME.1` becomes `NAME.2` and so on; the one after
//! [`KEPT_LOG_FILES`] is replaced. No other name is touched. Together they
//! take at most `MAX_LOG_FILE * (KEPT_LOG_FILES + 1)` bytes.
//!
//! What is written is what standard error would have had: the lines of the
//! one logger ([`crate::logging`]), cleaned there.

use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::fsx::{check_private_dir, private_dir, private_options};

/// The folder of log files inside the state folder.
pub const LOG_DIR: &str = "logs";
/// Largest log file.
pub const MAX_LOG_FILE: u64 = 4 << 20;
/// Older log files kept beside the current one.
pub const KEPT_LOG_FILES: u32 = 3;

/// A log file that replaces itself when full. A line that cannot be
/// written to it goes to standard error, as does every line after it.
pub struct LogFile {
    path: PathBuf,
    max: u64,
    /// `None` once writing failed.
    file: Option<Open>,
}

struct Open {
    file: File,
    len: u64,
}

impl LogFile {
    /// Open the log `name` in the state folder `state`, going on where an
    /// earlier process stopped. The state folder is held to the rule the
    /// worker's key is: one open to other users is refused, not changed.
    /// Blocking.
    pub fn open(state: &Path, name: &str) -> io::Result<Self> {
        Self::with_max(state, name, MAX_LOG_FILE)
    }

    fn with_max(state: &Path, name: &str, max: u64) -> io::Result<Self> {
        match check_private_dir(state) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => private_dir(state)?,
            r => r?,
        }
        let dir = state.join(LOG_DIR);
        private_dir(&dir)?;
        let path = dir.join(name);
        let file = Some(open(&path)?);
        Ok(Self { path, max, file })
    }

    /// The name of the `n`th older file; the current one for 0.
    fn older(&self, n: u32) -> PathBuf {
        if n == 0 {
            return self.path.clone();
        }
        let mut name = self.path.as_os_str().to_owned();
        name.push(format!(".{n}"));
        PathBuf::from(name)
    }

    /// Move every file on by one name, the oldest replaced, and start a new
    /// one.
    fn rotate(&mut self) -> io::Result<()> {
        // Closed first: Windows renames no file held open without sharing.
        self.file = None;
        for n in (0..KEPT_LOG_FILES).rev() {
            match std::fs::rename(self.older(n), self.older(n + 1)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        self.file = Some(open(&self.path)?);
        Ok(())
    }

    fn append(&mut self, line: &[u8]) -> io::Result<()> {
        let len = line.len() as u64;
        if self.file.as_ref().is_some_and(|f| f.len > 0 && f.len.saturating_add(len) > self.max) {
            self.rotate()?;
        }
        let f = self.file.as_mut().ok_or_else(|| io::Error::from(io::ErrorKind::NotConnected))?;
        f.file.write_all(line)?;
        f.len = f.len.saturating_add(len);
        Ok(())
    }
}

/// Open or create `path` to append to. Never through a link, and only a
/// plain file.
fn open(path: &Path) -> io::Result<Open> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if !m.is_file() => return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the log file is not a file")),
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let file = private_options().append(true).create(true).open(path)?;
    let len = file.metadata()?.len();
    Ok(Open { file, len })
}

/// Each write is one whole line of the logger's.
impl Write for LogFile {
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        if self.file.is_some()
            && let Err(e) = self.append(line)
        {
            self.file = None;
            let _ = writeln!(io::stderr(), "{} Error worker::logging: the log file cannot be written, logging here: {:?}", crate::logging::now_ms(), e.kind());
        }
        if self.file.is_none() {
            io::stderr().write_all(line)?;
        }
        Ok(line.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.file {
            Some(f) => f.file.flush(),
            None => io::stderr().flush(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(dir: &Path, name: &str) -> Option<String> {
        std::fs::read_to_string(dir.join(name)).ok()
    }

    #[test]
    fn a_full_log_moves_on_by_one_name_and_only_its_own_files_are_replaced() {
        let state = crate::testutil::temp("log-file").join("state");
        let mut log = LogFile::with_max(&state, "worker.log", 10).unwrap();
        let dir = state.join(LOG_DIR);
        // Neighbours whose names are near the log's own.
        let neighbours = ["worker.log.4", "worker.log.old", "worker.log.1.txt", "other.log", "other.log.1"];
        for n in neighbours {
            std::fs::write(dir.join(n), n).unwrap();
        }
        std::fs::write(state.join("worker.key"), "kept").unwrap();
        for n in 0..7 {
            log.write_all(format!("line {n}\n").as_bytes()).unwrap();
        }
        // Seven bytes a line, ten a file: one line in each.
        assert_eq!(read(&dir, "worker.log").as_deref(), Some("line 6\n"));
        for (name, line) in [("worker.log.1", "line 5\n"), ("worker.log.2", "line 4\n"), ("worker.log.3", "line 3\n")] {
            assert_eq!(read(&dir, name).as_deref(), Some(line), "{name}");
        }
        for n in neighbours {
            assert_eq!(read(&dir, n).as_deref(), Some(n), "a neighbour is left alone");
        }
        assert_eq!(read(&state, "worker.key").as_deref(), Some("kept"));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 4 + neighbours.len());
        // A line longer than a file has one to itself.
        log.write_all(b"a line longer than the limit\n").unwrap();
        assert_eq!(read(&dir, "worker.log").as_deref(), Some("a line longer than the limit\n"));
        let _ = std::fs::remove_dir_all(state);
    }

    #[test]
    fn a_later_process_goes_on_in_the_same_file() {
        let state = crate::testutil::temp("log-file-again").join("state");
        LogFile::with_max(&state, "worker.log", 14).unwrap().write_all(b"line 0\n").unwrap();
        let mut log = LogFile::with_max(&state, "worker.log", 14).unwrap();
        log.write_all(b"line 1\n").unwrap();
        assert_eq!(read(&state.join(LOG_DIR), "worker.log").as_deref(), Some("line 0\nline 1\n"));
        log.write_all(b"line 2\n").unwrap();
        assert_eq!(read(&state.join(LOG_DIR), "worker.log").as_deref(), Some("line 2\n"), "what was there counts");
        let _ = std::fs::remove_dir_all(state);
    }

    #[test]
    fn a_rotation_that_fails_stops_the_file_and_not_the_log() {
        let state = crate::testutil::temp("log-file-stuck").join("state");
        let mut log = LogFile::with_max(&state, "worker.log", 10).unwrap();
        let dir = state.join(LOG_DIR);
        // A folder holding a file where the first older file goes: nothing
        // can take its name, and it survives.
        for n in 1..=KEPT_LOG_FILES {
            std::fs::create_dir(dir.join(format!("worker.log.{n}"))).unwrap();
            std::fs::write(dir.join(format!("worker.log.{n}")).join("kept"), "kept").unwrap();
        }
        log.write_all(b"line 0\n").unwrap();
        for n in 1..4 {
            log.write_all(format!("line {n}\n").as_bytes()).unwrap();
        }
        assert_eq!(read(&dir, "worker.log").as_deref(), Some("line 0\n"));
        for n in 1..=KEPT_LOG_FILES {
            assert_eq!(read(&dir.join(format!("worker.log.{n}")), "kept").as_deref(), Some("kept"));
        }
        let _ = std::fs::remove_dir_all(state);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_the_logs_place_and_an_open_state_folder_are_refused() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let base = crate::testutil::temp("log-file-link");
        let state = base.join("state");
        private_dir(&state).unwrap();
        private_dir(&state.join(LOG_DIR)).unwrap();
        let other = base.join("not-ours");
        std::fs::write(&other, "kept").unwrap();
        symlink(&other, state.join(LOG_DIR).join("worker.log")).unwrap();
        assert!(LogFile::open(&state, "worker.log").is_err());
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "kept");
        let open = base.join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(LogFile::open(&open, "worker.log").is_err());
        assert_eq!(std::fs::metadata(&open).unwrap().permissions().mode() & 0o777, 0o755, "refused, not changed");
        assert!(!open.join(LOG_DIR).exists());
        let _ = std::fs::remove_dir_all(base);
    }
}
