//! The MakeMKV registration key: the worker's own
//! (`SCRYER_TRANSCODE_MAKEMKV_KEY` or `--makemkv-key-file`), or the one
//! Scryer hands ([`Push::MakeMkvKey`]).
//!
//! On Linux MakeMKV takes its key from `app_Key` in
//! `$HOME/.MakeMKV/settings.conf`. A key of the worker's goes into a home of
//! the worker's own, `makemkv-home` in its state folder, never into the
//! operator's: `.MakeMKV/settings.conf` holding that one line, written
//! owner-only to `settings.tmp` and renamed. The reader is told which home
//! holds which key ([`KeyHome`]) and picks by precedence: the worker's own
//! key, then a key in the operator's settings, then Scryer's
//! ([`scryer_transcode_optical::reader::makemkv`]). So a key Scryer hands is
//! written only when the worker has none of its own.
//!
//! MakeMKV keeps its own files in that home too (its data cache
//! `_private_data.tar` and `update.conf`); they are left as they are. Only
//! `settings.conf` and `settings.tmp` are removed, by those names: when
//! Scryer withdraws its key, when disc reading is off, and at start-up when
//! no key of the worker's is configured (a key Scryer handed an earlier
//! process is handed again on the next link). Elsewhere than Linux MakeMKV
//! keeps its registration where no file here reaches, so no key is taken
//! and `--makemkv-registered` stands. The key never shows in a log line.

use super::*;
use scryer_transcode_link::checkin::Registration;
use scryer_transcode_link::keys::MakeMkvKey;

/// The worker's MakeMKV home, in its state folder.
pub(super) const HOME_DIR: &str = "makemkv-home";
const CONFIG_DIR: &str = ".MakeMKV";
const SETTINGS: &str = "settings.conf";
/// The name [`crate::fsx::write_private`] writes before the rename. On Unix
/// the removal takes it from `C_NAMES`, which a test holds to this one.
#[cfg(any(not(unix), test))]
const SETTINGS_TMP: &str = "settings.tmp";
/// The same names, as the removal on Unix gives them to the system.
#[cfg(unix)]
const C_NAMES: [&std::ffi::CStr; 4] = [c"makemkv-home", c".MakeMKV", c"settings.conf", c"settings.tmp"];

fn home(state: &Path) -> PathBuf {
    state.join(HOME_DIR)
}

/// Whether the state folder is there, checked as the start-up check of the
/// state folder requires: a real folder of this user, closed to everyone
/// else. Nothing is written or removed in a state folder that is not.
fn checked_state(state: &Path) -> std::io::Result<bool> {
    match crate::fsx::check_private_dir(state) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Write `key` as the one setting of the worker's MakeMKV home in `state`,
/// both folders private; the home. A missing state folder is made private
/// first; an existing one must already be ([`checked_state`]).
pub(super) fn write(state: &Path, key: &MakeMkvKey) -> std::io::Result<PathBuf> {
    // On Windows the state folder's protected DACL is applied again, as the
    // state check at start-up does.
    if !checked_state(state)? || cfg!(windows) {
        crate::fsx::private_dir(state)?;
    }
    let home = home(state);
    crate::fsx::private_dir(&home)?;
    let config = home.join(CONFIG_DIR);
    crate::fsx::private_dir(&config)?;
    crate::fsx::write_private(&config.join(SETTINGS), &key.settings_file())?;
    Ok(home)
}

/// Remove the key from the worker's MakeMKV home in `state`: its settings
/// file and a partial one, by those names. The state folder, the home and
/// its `.MakeMKV` must each be a real folder of this user closed to other
/// users, or nothing is removed. Whether a settings file was there.
///
/// On Unix each folder is opened from the one before without following a
/// link and checked on the handle, and the files are removed relative to
/// the last: a folder swapped for a link after a check is never followed.
#[cfg(unix)]
pub(super) fn remove(state: &Path) -> std::io::Result<bool> {
    use crate::fsx::HeldDir;
    let [home, config, settings, partial] = C_NAMES;
    let config = match HeldDir::open(state).and_then(|s| s.open_dir(home)).and_then(|h| h.open_dir(config)) {
        Ok(config) => config,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let mut removed = false;
    for name in [settings, partial] {
        match config.remove_file(name) {
            Ok(()) => removed |= name == settings,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    if removed {
        config.sync()?;
    }
    Ok(removed)
}

/// [`remove`] where no folder handle is held: each folder is checked by
/// path, then the files are removed by path.
#[cfg(not(unix))]
pub(super) fn remove(state: &Path) -> std::io::Result<bool> {
    if !checked_state(state)? {
        return Ok(false);
    }
    let home = home(state);
    let config = home.join(CONFIG_DIR);
    for dir in [&home, &config] {
        match crate::fsx::check_private_dir(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        }
    }
    let mut removed = false;
    for name in [SETTINGS, SETTINGS_TMP] {
        match std::fs::remove_file(config.join(name)) {
            Ok(()) => removed |= name == SETTINGS,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    if removed {
        crate::fsx::sync_parent(&config.join(SETTINGS))?;
    }
    Ok(removed)
}

/// How a blocking task of the key files ended without a result, for the
/// log: never its panic message, which could quote anything.
fn task_end(e: &tokio::task::JoinError) -> &'static str {
    if e.is_panic() { "its task panicked" } else { "its task was cancelled" }
}

impl Worker {
    /// At start-up: with disc reading on, on Linux, the worker's own key is
    /// written to its MakeMKV home; otherwise any key an earlier process
    /// left there is removed.
    pub(super) async fn settle_makemkv_key(&self) {
        let own = self.cfg.optical.makemkv_key.clone();
        if let Some(key) = &own {
            self.log.add_secret(key.expose());
        }
        let on = self.inventory.is_some();
        let takes = self.cfg.optical.makemkv_takes_key();
        if on && own.is_some() && !takes {
            self.log.warn("worker::makemkv", "a MakeMKV key is taken on Linux only; on this platform register MakeMKV itself and pass --makemkv-registered");
        }
        let state = self.cfg.state.clone();
        let own = own.filter(|_| on && takes);
        let wrote = own.is_some();
        let done = tokio::task::spawn_blocking(move || match own {
            Some(key) => write(&state, &key).map(Some),
            None => remove(&state).map(|removed| removed.then(|| state.join(HOME_DIR))),
        })
        .await;
        match done {
            Ok(Ok(Some(home))) if wrote => {
                self.makemkv_keyed.set(Some((home, Registration::Worker)));
                self.log.info("worker::makemkv", "MakeMKV is registered with the worker's own key");
            }
            Ok(Ok(Some(_))) => self.log.info("worker::makemkv", "removed the MakeMKV key an earlier run of the worker held"),
            Ok(Ok(None)) => {}
            Ok(Err(e)) if wrote => self.log.error("worker::makemkv", format!("the worker's own MakeMKV key could not be written: {e}")),
            Ok(Err(e)) => self.log.warn("worker::makemkv", format!("the MakeMKV key an earlier run held could not be removed: {e}")),
            // Nothing was recorded as written: the reader uses no key home.
            Err(e) => self.log.error("worker::makemkv", format!("the MakeMKV key files could not be settled: {}", task_end(&e))),
        }
    }

    /// [`Push::MakeMkvKey`]: Scryer's key, written only with disc reading on,
    /// on Linux, and when the worker has no key of its own; or, with none,
    /// the one it handed before removed.
    /// A MakeMKV key push, from the control stream: checked, then kept as
    /// the one pending ([`Worker::makemkv_pending`]) for the job queue to
    /// take. It never waits on the queue, so a withdrawal is never dropped.
    pub(super) fn hold_makemkv_key(&self, key: Option<MakeMkvKey>, att: &Bytes) {
        let push = Push::MakeMkvKey { key };
        if let Err(e) = scryer_transcode_link::messages::validate_push(&push, att) {
            return self.log.warn("worker::job", format!("a malformed push was refused: {e}"));
        }
        let Push::MakeMkvKey { key } = push else { return };
        *self.makemkv_pending.locked() = Some(key);
        self.makemkv_key_now.notify_one();
    }

    /// Takes the pending MakeMKV key push, if any.
    pub(super) async fn take_pending_makemkv_key(&self) {
        let pending = self.makemkv_pending.locked().take();
        if let Some(key) = pending {
            self.take_makemkv_key(key).await;
        }
    }

    pub(super) async fn take_makemkv_key(&self, key: Option<MakeMkvKey>) {
        if self.inventory.is_none() {
            self.log.debug("worker::makemkv", "a MakeMKV key was handed while disc reading is off; it is not taken");
        } else if !self.cfg.optical.makemkv_takes_key() {
            self.log.debug("worker::makemkv", "a MakeMKV key was handed; on this platform none is taken");
            return;
        } else if self.cfg.optical.makemkv_key.is_some() {
            self.log.debug("worker::makemkv", "a MakeMKV key was handed; the worker's own wins and it is not taken");
            return;
        }
        let key = key.filter(|_| self.inventory.is_some());
        // The reader stops using the old key before its file goes.
        if key.is_none() {
            self.makemkv_keyed.set(None);
        }
        // One registration with the log per key held: the new one's before
        // the old one's ends, so a key handed again stays redacted.
        if let Some(k) = &key {
            self.log.add_secret(k.expose());
        }
        let previous = std::mem::replace(&mut *self.makemkv_handed.locked(), key.clone());
        if let Some(old) = previous {
            self.log.forget_secret(old.expose());
        }
        let state = self.cfg.state.clone();
        let given = key.is_some();
        let done = tokio::task::spawn_blocking(move || match key {
            Some(key) => write(&state, &key).map(|home| (Some(home), false)),
            None => remove(&state).map(|removed| (None, removed)),
        })
        .await;
        match done {
            Ok(Ok((Some(home), _))) => {
                self.makemkv_keyed.set(Some((home, Registration::Core)));
                self.log.info("worker::makemkv", "MakeMKV takes the key Scryer handed");
            }
            Ok(Ok((None, true))) => self.log.info("worker::makemkv", "the MakeMKV key Scryer handed is removed"),
            Ok(Ok((None, false))) => {}
            Ok(Err(e)) if given => {
                self.makemkv_keyed.set(None);
                self.log.warn("worker::makemkv", format!("the MakeMKV key Scryer handed could not be written: {e}"));
            }
            Ok(Err(e)) => self.log.warn("worker::makemkv", format!("the MakeMKV key Scryer handed could not be removed: {e}")),
            // Whether the file was written cannot be told: the reader is
            // given no key home until the next key is taken.
            Err(e) => {
                self.makemkv_keyed.set(None);
                let what = if given { "written" } else { "removed" };
                self.log.error("worker::makemkv", format!("the MakeMKV key Scryer handed could not be {what}: {}", task_end(&e)));
            }
        }
        // The check-in says where the registration now comes from.
        self.refresh_drives.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYNTHETIC: &str = "T-synthetic-fixture-key";

    fn key() -> MakeMkvKey {
        MakeMkvKey::parse(SYNTHETIC).unwrap()
    }

    /// The worker's log at Debug, local lines and the ring both.
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>, Option<Logger>);

    impl std::io::Write for Captured {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.locked().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Captured {
        fn logger() -> (Logger, Self) {
            let out = Self::default();
            let log = Logger::new(Level::Debug, Some(Box::new(out.clone())));
            log.set_core_level(Level::Debug);
            (log.clone(), Self(out.0, Some(log)))
        }

        fn text(&self) -> String {
            let log = self.1.as_ref().unwrap();
            assert!(log.flush_local(Duration::from_secs(30)));
            let local = String::from_utf8_lossy(&self.0.locked()).into_owned();
            format!("{local}\n{}", serde_json::to_string(&log.peek_batch()).unwrap())
        }
    }

    impl Captured {
        /// `key` never reached a log line: not as itself, and not
        /// replaced by the redactor either, so its absence does not rest on
        /// the redactor.
        fn never_logged(&self, key: &str) {
            let text = self.text();
            assert!(!text.contains(key), "the key was logged");
            assert!(!text.contains(scryer_transcode_link::log::REDACTED), "a line carried a secret the redactor replaced");
        }
    }

    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    #[test]
    fn the_key_is_written_owner_only_and_removed_by_its_names_alone() {
        let dir = crate::testutil::temp("makemkv-key-files");
        let state = dir.join("state");
        assert!(!remove(&state).unwrap(), "no state folder, nothing to do");
        crate::fsx::private_dir(&state).unwrap();
        assert!(!remove(&state).unwrap(), "no home, nothing to do");
        let home = write(&state, &key()).unwrap();
        assert_eq!(home, state.join(HOME_DIR));
        let settings = home.join(CONFIG_DIR).join(SETTINGS);
        assert_eq!(std::fs::read(&settings).unwrap(), format!("app_Key = \"{SYNTHETIC}\"\n").into_bytes());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&settings).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(std::fs::metadata(home.join(CONFIG_DIR)).unwrap().permissions().mode() & 0o077, 0);
            assert_eq!(std::fs::metadata(&home).unwrap().permissions().mode() & 0o077, 0);
        }
        // Written again over itself, nothing else left behind.
        write(&state, &key()).unwrap();
        assert_eq!(listing(&home.join(CONFIG_DIR)), [SETTINGS]);
        // MakeMKV's own files, and the operator's beside the state folder,
        // stay; a partial settings file goes with the key.
        let neighbours = ["_private_data.tar", "settings.conf.bak", "update.conf"];
        for n in neighbours {
            std::fs::write(home.join(CONFIG_DIR).join(n), b"makemkv").unwrap();
        }
        std::fs::write(home.join(CONFIG_DIR).join(SETTINGS_TMP), b"partial").unwrap();
        std::fs::write(home.join(SETTINGS), b"not ours").unwrap();
        std::fs::write(state.join(SETTINGS), b"not ours").unwrap();
        assert!(remove(&state).unwrap());
        assert_eq!(listing(&home.join(CONFIG_DIR)), neighbours);
        assert!(home.join(SETTINGS).exists() && state.join(SETTINGS).exists());
        assert!(!remove(&state).unwrap(), "already gone");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A state folder that is not there yet is made private before the key
    /// goes into it; one that is there and open to other users is neither
    /// written to nor cleaned, and keeps its mode.
    #[cfg(unix)]
    #[test]
    fn the_key_goes_only_into_a_private_state_folder() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;
        let dir = crate::testutil::temp("makemkv-key-state");
        let state = dir.join("state");
        write(&state, &key()).unwrap();
        assert_eq!(mode(&state), 0o700);
        crate::fsx::check_private_dir(&state).unwrap();

        let open = dir.join("open");
        std::fs::create_dir_all(open.join(HOME_DIR).join(CONFIG_DIR)).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(open.join(HOME_DIR).join(CONFIG_DIR).join(SETTINGS), b"left").unwrap();
        assert_eq!(write(&open, &key()).unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(remove(&open).unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(std::fs::read(open.join(HOME_DIR).join(CONFIG_DIR).join(SETTINGS)).unwrap(), b"left");
        assert_eq!(mode(&open), 0o755, "an open state folder is refused, never tightened");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_home_that_is_a_link_is_not_entered() {
        let state = crate::testutil::temp("makemkv-key-link").join("state");
        crate::fsx::private_dir(&state).unwrap();
        let elsewhere = crate::testutil::temp("makemkv-key-elsewhere");
        std::fs::create_dir_all(elsewhere.join(CONFIG_DIR)).unwrap();
        std::fs::write(elsewhere.join(CONFIG_DIR).join(SETTINGS), b"app_Key = \"T-operator-fixture\"\n").unwrap();
        std::os::unix::fs::symlink(&elsewhere, state.join(HOME_DIR)).unwrap();
        assert!(remove(&state).is_err());
        assert!(write(&state, &key()).is_err());
        assert_eq!(std::fs::read(elsewhere.join(CONFIG_DIR).join(SETTINGS)).unwrap(), b"app_Key = \"T-operator-fixture\"\n");
        let _ = std::fs::remove_dir_all(state.parent().unwrap());
        let _ = std::fs::remove_dir_all(elsewhere);
    }

    #[cfg(unix)]
    #[test]
    fn the_removal_names_the_same_files() {
        let names: Vec<&str> = C_NAMES.iter().map(|c| c.to_str().unwrap()).collect();
        assert_eq!(names, [HOME_DIR, CONFIG_DIR, SETTINGS, SETTINGS_TMP]);
    }

    /// A home or `.MakeMKV` open to other users, or a link in place of
    /// either, stops the removal: nothing goes, inside or at a link's
    /// target. A settings file that is a link goes as a link; its target
    /// stays. A settings name that is a folder is an error, and its
    /// neighbours stay.
    #[cfg(unix)]
    #[test]
    fn the_removal_needs_private_folders_and_follows_no_link() {
        use std::os::unix::fs::PermissionsExt;
        let set = |p: &Path, mode: u32| std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
        let dir = crate::testutil::temp("makemkv-key-remove");
        let state = dir.join("state");
        let home = state.join(HOME_DIR);
        let config = home.join(CONFIG_DIR);
        for open in [&home, &config] {
            write(&state, &key()).unwrap();
            set(open, 0o755);
            assert_eq!(remove(&state).unwrap_err().kind(), std::io::ErrorKind::PermissionDenied, "{open:?}");
            assert!(config.join(SETTINGS).exists(), "{open:?}");
            set(open, 0o700);
        }

        // `.MakeMKV` a link to the operator's: refused, theirs untouched.
        let operator = dir.join("operator");
        std::fs::create_dir_all(operator.join(CONFIG_DIR)).unwrap();
        set(&operator, 0o700);
        set(&operator.join(CONFIG_DIR), 0o700);
        std::fs::write(operator.join(CONFIG_DIR).join(SETTINGS), b"app_Key = \"T-operator-fixture\"\n").unwrap();
        std::fs::remove_dir_all(&config).unwrap();
        std::os::unix::fs::symlink(operator.join(CONFIG_DIR), &config).unwrap();
        assert_eq!(remove(&state).unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
        assert!(operator.join(CONFIG_DIR).join(SETTINGS).exists());
        std::fs::remove_file(&config).unwrap();

        // The settings file a link: the link goes, never its target.
        crate::fsx::private_dir(&config).unwrap();
        std::os::unix::fs::symlink(operator.join(CONFIG_DIR).join(SETTINGS), config.join(SETTINGS)).unwrap();
        assert!(remove(&state).unwrap());
        assert!(std::fs::symlink_metadata(config.join(SETTINGS)).is_err());
        assert_eq!(std::fs::read(operator.join(CONFIG_DIR).join(SETTINGS)).unwrap(), b"app_Key = \"T-operator-fixture\"\n");

        // A folder where the settings file goes: an error; nothing else goes.
        std::fs::create_dir(config.join(SETTINGS)).unwrap();
        std::fs::write(config.join(SETTINGS).join("inside"), b"x").unwrap();
        std::fs::write(config.join("update.conf"), b"makemkv").unwrap();
        assert!(remove(&state).is_err());
        assert!(config.join(SETTINGS).join("inside").exists() && config.join("update.conf").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A worker with disc reading on over a synthetic drive, its MakeMKV at
    /// a path that need not exist, and its own key if `own`; whether this
    /// platform's MakeMKV takes a key is `linux`.
    async fn worker(name: &str, own: bool, optical: bool, linux: bool) -> (PathBuf, Arc<Worker>, CancellationToken, Captured) {
        let dir = crate::testutil::temp(name);
        let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), dir.join("missing-ffmpeg"));
        cfg.optical.makemkv_takes_key_here = Some(linux);
        cfg.optical.enabled = optical;
        cfg.optical.fake = Some(dir.join("slot"));
        cfg.optical.makemkv = Some(dir.join("makemkvcon"));
        cfg.optical.makemkv_key = own.then(key);
        let (log, captured) = Captured::logger();
        let stop = CancellationToken::new();
        let worker = Worker::new(cfg, log, stop.clone()).await.unwrap();
        (dir, worker, stop, captured)
    }

    fn settings(dir: &Path) -> PathBuf {
        dir.join("state").join(HOME_DIR).join(CONFIG_DIR).join(SETTINGS)
    }

    #[tokio::test]
    async fn the_cores_key_is_written_only_without_one_of_the_workers_and_withdrawn() {
        tokio::time::timeout(Duration::from_secs(60), async {
            for linux in [true, false] {
                let (dir, w, stop, captured) = worker("makemkv-key-core", false, true, linux).await;
                w.take_makemkv_key(Some(key())).await;
                if linux {
                    assert_eq!(w.makemkv_keyed.get(), Some((dir.join("state").join(HOME_DIR), Registration::Core)));
                    assert!(settings(&dir).exists());
                } else {
                    assert_eq!(w.makemkv_keyed.get(), None);
                    assert!(!settings(&dir).exists(), "elsewhere no key is written");
                }
                w.take_makemkv_key(None).await;
                assert_eq!(w.makemkv_keyed.get(), None);
                assert!(!settings(&dir).exists(), "a withdrawn key is removed");
                captured.never_logged(SYNTHETIC);
                stop.cancel();
                let _ = std::fs::remove_dir_all(dir);

                // The worker's own key wins: Scryer's is never written.
                let (dir, w, stop, captured) = worker("makemkv-key-own", true, true, linux).await;
                let own = if linux { Some((dir.join("state").join(HOME_DIR), Registration::Worker)) } else { None };
                assert_eq!(w.makemkv_keyed.get(), own);
                let other = MakeMkvKey::parse("T-synthetic-fixture-other").unwrap();
                w.take_makemkv_key(Some(other)).await;
                w.take_makemkv_key(None).await;
                assert_eq!(w.makemkv_keyed.get(), own);
                if linux {
                    assert_eq!(std::fs::read_to_string(settings(&dir)).unwrap(), format!("app_Key = \"{SYNTHETIC}\"\n"));
                } else {
                    assert!(!settings(&dir).exists(), "elsewhere no key is written");
                }
                captured.never_logged("synthetic-fixture");
                stop.cancel();
                let _ = std::fs::remove_dir_all(dir);
            }
        })
        .await
        .expect("the key was taken");
    }

    /// A key Scryer hands that equals another secret the log holds, then
    /// replaced or handed again, leaves that secret redacted.
    /// A withdrawal pushed while the job queue is full is not dropped: it
    /// waits in its own slot, the latest push winning, and the job queue
    /// takes it.
    #[tokio::test]
    async fn a_withdrawal_is_taken_even_when_the_job_queue_is_full() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let (dir, w, stop, captured) = worker("makemkv-key-full-queue", false, true, true).await;
            w.take_makemkv_key(Some(key())).await;
            assert!(settings(&dir).exists());
            while w.queue.try_send((Push::Retain { jobs: Vec::new() }, Bytes::new())).is_ok() {}
            w.on_push(Push::MakeMkvKey { key: Some(MakeMkvKey::parse("T-synthetic-fixture-other").unwrap()) }, Bytes::new());
            w.on_push(Push::MakeMkvKey { key: None }, Bytes::new());
            assert!(!captured.text().contains("a push was dropped"));
            assert!(matches!(*w.makemkv_pending.locked(), Some(None)), "the latest push wins");
            // A malformed one is refused and leaves the pending one.
            w.on_push(Push::MakeMkvKey { key: Some(key()) }, Bytes::from_static(b"x"));
            assert!(matches!(*w.makemkv_pending.locked(), Some(None)));

            let rx = w.queue_rx.locked().take().unwrap();
            let jobs = w.clone();
            let queue = tokio::spawn(async move { jobs.job_queue(rx).await });
            while settings(&dir).exists() || w.makemkv_pending.locked().is_some() {
                tokio::task::yield_now().await;
            }
            assert_eq!(w.makemkv_keyed.get(), None);
            stop.cancel();
            queue.await.unwrap();
            let _ = std::fs::remove_dir_all(dir);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_handed_key_never_unregisters_another_secret() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let (dir, w, stop, captured) = worker("makemkv-key-shared", false, true, true).await;
            let enrolment = "T-synthetic-enrolment-fixture";
            w.log.add_secret(enrolment);
            let same = MakeMkvKey::parse(enrolment).unwrap();
            w.take_makemkv_key(Some(same.clone())).await;
            w.take_makemkv_key(Some(same)).await;
            w.take_makemkv_key(Some(key())).await;
            w.take_makemkv_key(None).await;
            w.log.info("worker::link", format!("dialling with {enrolment}"));
            assert!(!captured.text().contains(enrolment), "the other secret was logged");
            stop.cancel();
            let _ = std::fs::remove_dir_all(dir);
        })
        .await
        .expect("the keys were taken");
    }

    /// A first start with a key of the worker's own and no state folder yet:
    /// the key is written, and the state folder it made passes the start-up
    /// check that follows.
    #[tokio::test]
    async fn a_first_start_with_its_own_key_leaves_a_state_folder_the_start_accepts() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let (dir, w, stop, _captured) = worker("makemkv-key-first-start", true, true, true).await;
            assert_eq!(w.makemkv_keyed.get(), Some((dir.join("state").join(HOME_DIR), Registration::Worker)));
            assert!(settings(&dir).exists());
            let saved = crate::state::load(&dir.join("state")).expect("the state folder is private");
            assert!(saved.is_none(), "nothing saved yet");
            crate::state::save_key(&dir.join("state"), &scryer_transcode_link::Identity::generate()).unwrap();
            assert!(crate::state::load(&dir.join("state")).unwrap().is_some());
            stop.cancel();
            let _ = std::fs::remove_dir_all(dir);
        })
        .await
        .expect("the start settled");
    }

    #[tokio::test]
    async fn with_disc_reading_off_no_key_is_taken_and_one_left_before_goes() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let dir = crate::testutil::temp("makemkv-key-off");
            let state = dir.join("state");
            write(&state, &key()).unwrap();
            let neighbour = state.join(HOME_DIR).join(CONFIG_DIR).join("update.conf");
            std::fs::write(&neighbour, b"makemkv").unwrap();
            let mut cfg = WorkerConfig::new(state.clone(), dir.join("scratch"), dir.join("missing-ffmpeg"));
            cfg.optical.makemkv_key = Some(key());
            let stop = CancellationToken::new();
            let w = Worker::new(cfg, Logger::quiet(), stop.clone()).await.unwrap();
            assert!(!settings(&dir).exists(), "an earlier key goes with disc reading off");
            assert!(neighbour.exists());
            w.take_makemkv_key(Some(key())).await;
            assert!(!settings(&dir).exists() && w.makemkv_keyed.get().is_none());
            stop.cancel();
            let _ = std::fs::remove_dir_all(dir);
        })
        .await
        .expect("nothing was taken");
    }

    #[tokio::test]
    async fn at_start_a_key_scryer_handed_an_earlier_run_goes() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let dir = crate::testutil::temp("makemkv-key-restart");
            write(&dir.join("state"), &key()).unwrap();
            let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), dir.join("missing-ffmpeg"));
            cfg.optical.enabled = true;
            cfg.optical.fake = Some(dir.join("slot"));
            let stop = CancellationToken::new();
            let w = Worker::new(cfg, Logger::quiet(), stop.clone()).await.unwrap();
            assert!(!settings(&dir).exists(), "handed again on the next link");
            assert!(w.makemkv_keyed.get().is_none());
            stop.cancel();
            let _ = std::fs::remove_dir_all(dir);
        })
        .await
        .expect("the start settled");
    }

    #[test]
    fn the_worker_config_never_shows_the_key() {
        let mut cfg = WorkerConfig::new(PathBuf::from("s"), PathBuf::from("t"), PathBuf::from("f"));
        cfg.optical.makemkv_key = Some(key());
        assert!(!format!("{cfg:?}").contains(SYNTHETIC));
    }
}
