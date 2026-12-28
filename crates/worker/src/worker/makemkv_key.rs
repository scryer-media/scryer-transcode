//! The MakeMKV registration key: the worker's own
//! (`SCRYER_TRANSCODE_MAKEMKV_KEY` or `--makemkv-key-file`, or the one the
//! program that runs it gave over the control channel), or the one Scryer
//! hands ([`Push::MakeMkvKey`]).
//!
//! A key from the control channel is kept in the worker's state folder
//! ([`OWN`], owner-only) and read again by a worker started with a control
//! channel. A key the worker is started with wins over it. Letting it go
//! empties that file.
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
//! the worker has no key of its own (a key Scryer handed an earlier
//! process is handed again on the next link).
//!
//! On Windows MakeMKV takes its key from the string value `app_Key` under
//! `HKEY_CURRENT_USER\\Software\\MakeMKV`, the registry of the account it
//! runs as. No variable moves it as `HOME` does on Linux, so there is no
//! private place: the value is the one the account's own MakeMKV uses. The
//! worker therefore only ever writes, updates or removes a value it wrote
//! itself ([`RegistryKey`]). It keeps the BLAKE3 of what it writes in its
//! state folder ([`RECORD`]), noted before the value is written so a stop
//! between the two leaves nothing unowned. A value that matches is its own.
//! Any other is the operator's: it stays as it is, MakeMKV is used as they
//! registered it, and the check-in says a held key was not applied
//! ([`scryer_transcode_link::checkin::Reader::key_unused`]). A value that
//! is there and is no key, empty or not text, stays too. The record is
//! emptied once the value is no longer the worker's. The key a worker holds
//! is applied at start-up and when Scryer hands one, not when the operator
//! later removes theirs. No other value there is read or written. Reading
//! the value and writing it are two steps: a registration made between them
//! is not seen.
//!
//! So a key is all MakeMKV needs on either: it counts as registered while
//! one is there, and nobody has to say so. Told not to use MakeMKV
//! (`--no-makemkv`), the worker gives it no key and takes back one of its
//! own.
//!
//! On macOS where MakeMKV keeps its key has not been checked, so none is
//! taken and `--makemkv-registered` stands. The key never shows in a log line.

use super::*;
use scryer_transcode_link::checkin::Registration;
use scryer_transcode_link::control::RefusalCode;
use scryer_transcode_link::keys::MakeMkvKey;
use scryer_transcode_optical::reader::makemkv::{KeyRegistry, Registered};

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

/// A state folder ready to be written: made private when missing, and
/// refused when open to others.
fn ready_state(state: &Path) -> std::io::Result<()> {
    // On Windows the state folder's protected DACL is applied again, as the
    // state check at start-up does.
    if !checked_state(state)? || cfg!(windows) {
        crate::fsx::private_dir(state)?;
    }
    Ok(())
}

/// Write `key` as the one setting of the worker's MakeMKV home in `state`,
/// both folders private; the home. A missing state folder is made private
/// first; an existing one must already be ([`checked_state`]).
pub(super) fn write(state: &Path, key: &MakeMkvKey) -> std::io::Result<PathBuf> {
    ready_state(state)?;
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

/// The key the program that runs the worker gave, in the state folder. A
/// file that is missing, empty or no key is none.
const OWN: &str = "makemkv-key";
/// Bytes read of it: more than any key.
const MAX_OWN: u64 = 1024;

fn read_own(state: &Path) -> std::io::Result<Option<MakeMkvKey>> {
    if !checked_state(state)? {
        return Ok(None);
    }
    match std::fs::File::open(state.join(OWN)) {
        Ok(f) => MakeMkvKey::read(f, MAX_OWN),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Keep `key`, or none; nothing is made to keep none.
fn save_own(state: &Path, key: Option<&MakeMkvKey>) -> std::io::Result<()> {
    if key.is_none() && read_own(state)?.is_none() {
        return Ok(());
    }
    ready_state(state)?;
    crate::fsx::write_private(&state.join(OWN), key.map_or(&[], |k| k.expose().as_bytes()))
}

/// Where the key MakeMKV takes goes on this platform; each build makes one
/// of them.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub(crate) enum KeyPlace {
    /// The settings file of a home of the worker's own (Linux).
    Home,
    /// The account's registry (Windows).
    Registry(Arc<dyn KeyStore>),
    /// No key is taken (macOS).
    Nowhere,
}

/// The value MakeMKV reads its key from. The key itself never comes out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) enum Value {
    Absent,
    /// The BLAKE3 of the text there.
    Key(blake3::Hash),
    /// Something that is no key: empty, not text, or longer than any key.
    NoKey,
}

/// Why the registry refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) enum StoreError {
    /// The registry key or its value is not there.
    Missing,
    AccessDenied,
    /// Any other cause, by the system's code.
    Os(u32),
}

/// `app_Key`, and nothing else of MakeMKV's settings.
pub(crate) trait KeyStore: std::fmt::Debug + Send + Sync {
    /// The value; one that is missing is [`Value::Absent`], never an error.
    fn read(&self) -> Result<Value, StoreError>;
    /// Set the value, making the registry key that holds it if missing.
    fn write(&self, key: &MakeMkvKey) -> Result<(), StoreError>;
    /// Remove the value, and only it.
    fn remove(&self) -> Result<(), StoreError>;
}

/// `app_Key` in the registry of the account the worker runs as.
#[cfg(windows)]
#[derive(Debug)]
pub(crate) struct AccountRegistry;

#[cfg(windows)]
mod account {
    use super::{AccountRegistry, KeyStore, MakeMkvKey, StoreError, Value};
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RRF_NOEXPAND, RRF_RT_ANY, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW};
    use windows_sys::w;
    use zeroize::Zeroizing;

    const KEY: windows_sys::core::PCWSTR = w!("Software\\MakeMKV");
    const NAME: windows_sys::core::PCWSTR = w!("app_Key");
    /// Characters read of the value; a longer one is no key.
    const MAX_VALUE: usize = 1024;

    fn done(rc: u32) -> Result<(), StoreError> {
        match rc {
            ERROR_SUCCESS => Ok(()),
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Err(StoreError::Missing),
            ERROR_ACCESS_DENIED => Err(StoreError::AccessDenied),
            other => Err(StoreError::Os(other)),
        }
    }

    impl KeyStore for AccountRegistry {
        fn read(&self) -> Result<Value, StoreError> {
            let mut buf = Zeroizing::new(vec![0u16; MAX_VALUE]);
            let mut len = (MAX_VALUE * 2) as u32;
            let mut kind = 0;
            // SAFETY: the key and value names are NUL-terminated constants;
            // `buf` holds `len` bytes, and `kind` and `len` outlive the call.
            let rc = unsafe { RegGetValueW(HKEY_CURRENT_USER, KEY, NAME, RRF_RT_ANY | RRF_NOEXPAND, &mut kind, buf.as_mut_ptr().cast(), &mut len) };
            match done(rc) {
                Ok(()) => {}
                Err(StoreError::Missing) => return Ok(Value::Absent),
                Err(StoreError::Os(ERROR_MORE_DATA)) => return Ok(Value::NoKey),
                Err(e) => return Err(e),
            }
            if kind != REG_SZ {
                return Ok(Value::NoKey);
            }
            let text = buf.get(..len as usize / 2).unwrap_or_default().split(|&c| c == 0).next().unwrap_or_default();
            // Sized once for any text of this length, so it is never moved.
            let mut utf8 = Zeroizing::new(String::with_capacity(MAX_VALUE * 3));
            for c in char::decode_utf16(text.iter().copied()) {
                let Ok(c) = c else { return Ok(Value::NoKey) };
                utf8.push(c);
            }
            Ok(if utf8.trim().is_empty() { Value::NoKey } else { Value::Key(blake3::hash(utf8.as_bytes())) })
        }

        fn write(&self, key: &MakeMkvKey) -> Result<(), StoreError> {
            let mut text = Zeroizing::new(Vec::with_capacity(key.expose().len() + 1));
            text.extend(key.expose().encode_utf16());
            text.push(0u16);
            // A key is at most a few hundred characters.
            let bytes = (text.len() * 2) as u32;
            // SAFETY: the names are NUL-terminated constants; `text` holds
            // `bytes` bytes, its terminating NUL included.
            done(unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, KEY, NAME, REG_SZ, text.as_ptr().cast(), bytes) })
        }

        fn remove(&self) -> Result<(), StoreError> {
            // SAFETY: the names are NUL-terminated constants.
            done(unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, KEY, NAME) })
        }
    }
}

/// Why a key could not be given to MakeMKV or taken back.
#[derive(Debug)]
pub(crate) enum KeyError {
    /// The worker's state folder, or the settings file in it.
    State(std::io::Error),
    Registry(StoreError),
}

impl From<std::io::Error> for KeyError {
    fn from(e: std::io::Error) -> Self {
        Self::State(e)
    }
}

impl From<StoreError> for KeyError {
    fn from(e: StoreError) -> Self {
        Self::Registry(e)
    }
}

impl std::fmt::Display for KeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::State(e) => e.fmt(f),
            Self::Registry(StoreError::Missing) => f.write_str("MakeMKV's settings are not in this account's registry"),
            Self::Registry(StoreError::AccessDenied) => f.write_str("this account may not change MakeMKV's settings in the registry"),
            Self::Registry(StoreError::Os(code)) => write!(f, "the registry answered with system error {code}"),
        }
    }
}

/// The digests of the keys the worker wrote to the registry, in its state
/// folder, one a line: the last one's, and for the time a new one takes its
/// place that one's too. Emptied, never deleted.
const RECORD: &str = "makemkv-registry.blake3";
const MAX_RECORDED: usize = 2;
/// Bytes read of the record: more than it ever holds.
const MAX_RECORD: u64 = 256;

/// What became of a key given to [`put`].
#[derive(Debug, PartialEq, Eq)]
enum Put {
    /// In the settings file of this home of the worker's own.
    Home(PathBuf),
    Registry,
    /// The operator's own registration is there and stays; not applied.
    OperatorsOwn,
    /// A value that is no key is there and stays; not applied.
    NoKeyThere,
}

/// The key the worker keeps in the account's registry ([`KeyStore`]).
#[derive(Debug)]
pub(crate) struct RegistryKey {
    state: PathBuf,
    store: Arc<dyn KeyStore>,
    now: Mutex<Now>,
}

/// What is known without reading the record again.
#[derive(Debug, Default)]
struct Now {
    /// Whose key the worker holds for MakeMKV, applied or not.
    held: Option<Registration>,
    /// The record. At most [`MAX_RECORDED`].
    written: Vec<blake3::Hash>,
}

impl RegistryKey {
    pub(crate) fn new(state: PathBuf, store: Arc<dyn KeyStore>) -> Self {
        Self { state, store, now: Mutex::default() }
    }

    fn set(&self, held: Option<Registration>, written: &[blake3::Hash]) {
        *self.now.locked() = Now { held, written: written.to_vec() };
    }

    /// The record; a line that is no digest proves nothing and is left out.
    fn recorded(&self) -> std::io::Result<Vec<blake3::Hash>> {
        use std::io::Read;
        if !checked_state(&self.state)? {
            return Ok(Vec::new());
        }
        let mut text = Vec::new();
        match std::fs::File::open(self.state.join(RECORD)) {
            Ok(f) => f.take(MAX_RECORD).read_to_end(&mut text)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        Ok(text.split(|&b| b == b'\n').filter_map(|line| blake3::Hash::from_hex(line).ok()).take(MAX_RECORDED).collect())
    }

    /// Replace the record, `from` what it held; nothing is written when it
    /// stays the same.
    fn record(&self, from: &[blake3::Hash], to: &[blake3::Hash]) -> std::io::Result<()> {
        if from == to {
            return Ok(());
        }
        ready_state(&self.state)?;
        let text: String = to.iter().map(|d| format!("{}\n", d.to_hex())).collect();
        crate::fsx::write_private(&self.state.join(RECORD), text.as_bytes())
    }

    /// Give MakeMKV `key`, `source`'s, unless a value the worker did not
    /// write is there.
    fn apply(&self, key: &MakeMkvKey, source: Registration) -> Result<Put, KeyError> {
        let recorded = self.recorded()?;
        self.set(None, &recorded);
        let new = blake3::hash(key.expose().as_bytes());
        let old = match self.store.read()? {
            Value::Absent => None,
            Value::Key(there) if recorded.contains(&there) => Some(there),
            foreign @ (Value::Key(_) | Value::NoKey) => {
                self.set(Some(source), &[]);
                self.record(&recorded, &[])?;
                return Ok(if foreign == Value::NoKey { Put::NoKeyThere } else { Put::OperatorsOwn });
            }
        };
        if old != Some(new) {
            // Both are the worker's until the value is known to be the new.
            let both: Vec<_> = old.into_iter().chain([new]).collect();
            self.record(&recorded, &both)?;
            self.set(None, &both);
            self.store.write(key)?;
            self.set(Some(source), &[new]);
            self.record(&both, &[new])?;
        } else {
            self.set(Some(source), &[new]);
            self.record(&recorded, &[new])?;
        }
        Ok(Put::Registry)
    }

    /// Take the worker's key out of the registry, if the value there is one
    /// it wrote; whether one was. With nothing recorded the registry is not
    /// looked at.
    fn withdraw(&self) -> Result<bool, KeyError> {
        self.set(None, &[]);
        let recorded = self.recorded()?;
        if recorded.is_empty() {
            return Ok(false);
        }
        self.set(None, &recorded);
        let own = match self.store.read()? {
            Value::Key(there) => recorded.contains(&there),
            Value::Absent | Value::NoKey => false,
        };
        if own {
            match self.store.remove() {
                Ok(()) | Err(StoreError::Missing) => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.set(None, &[]);
        self.record(&recorded, &[])?;
        Ok(own)
    }
}

impl KeyRegistry for RegistryKey {
    fn registered(&self) -> Registered {
        let now = self.now.locked();
        match self.store.read() {
            // One it wrote and holds no longer, where it could not be
            // removed, is no registration to read with.
            Ok(Value::Key(there)) if now.written.contains(&there) => Registered { source: now.held.unwrap_or(Registration::None), key_unused: false },
            Ok(Value::Key(_)) => Registered { source: Registration::Worker, key_unused: now.held.is_some() },
            // A refusal is logged where the key is applied or withdrawn.
            Ok(Value::Absent | Value::NoKey) | Err(_) => Registered { source: Registration::None, key_unused: false },
        }
    }
}

/// Give MakeMKV `key`, `source`'s: into the registry where it takes it from
/// there, or the worker's MakeMKV home.
fn put(registry: Option<&RegistryKey>, state: &Path, key: &MakeMkvKey, source: Registration) -> Result<Put, KeyError> {
    match registry {
        Some(registry) => registry.apply(key, source),
        None => Ok(Put::Home(write(state, key)?)),
    }
}

/// Take back whatever key the worker wrote; whether there was one.
fn take_back(registry: Option<&RegistryKey>, state: &Path) -> Result<bool, KeyError> {
    let home = remove(state);
    let value = registry.map_or(Ok(false), RegistryKey::withdraw)?;
    Ok(home? || value)
}

/// How a blocking task of the key files ended without a result, for the
/// log: never its panic message, which could quote anything.
fn task_end(e: &tokio::task::JoinError) -> &'static str {
    if e.is_panic() { "its task panicked" } else { "its task was cancelled" }
}

impl Worker {
    /// Whether a key is of use: discs are read, and with MakeMKV.
    fn uses_makemkv(&self) -> bool {
        self.inventory.is_some() && !self.cfg.optical.no_makemkv
    }

    /// At start-up: with disc reading on, where a key is taken, MakeMKV is
    /// given the worker's own; otherwise any key an earlier process gave it
    /// is taken back.
    pub(super) async fn settle_makemkv_key(&self) {
        if self.cfg.control.is_some() && self.cfg.optical.makemkv_key.is_none() {
            let state = self.cfg.state.clone();
            match tokio::task::spawn_blocking(move || read_own(&state)).await {
                Ok(Ok(key)) => *self.makemkv_own.locked() = key,
                Ok(Err(e)) => self.log.warn("worker::makemkv", format!("the MakeMKV key given on this machine could not be read: {e}")),
                Err(e) => self.log.error("worker::makemkv", format!("the MakeMKV key given on this machine could not be read: {}", task_end(&e))),
            }
        }
        if let Some(key) = &*self.makemkv_own.locked() {
            self.log.add_secret(key.expose());
        }
        self.give_own_makemkv_key().await;
    }

    /// Give MakeMKV the worker's own key where it can, or take back what an
    /// earlier process gave it.
    async fn give_own_makemkv_key(&self) {
        let own = self.makemkv_own.locked().clone();
        let on = self.uses_makemkv();
        let takes = self.cfg.optical.makemkv_takes_key();
        if on && own.is_some() && !takes {
            self.log.warn(
                "worker::makemkv",
                "a MakeMKV key is taken on Linux and Windows only; on this platform register MakeMKV itself and pass --makemkv-registered",
            );
        }
        let state = self.cfg.state.clone();
        let own = own.filter(|_| on && takes);
        let wrote = own.is_some();
        let registry = self.makemkv_registry.clone();
        let done = tokio::task::spawn_blocking(move || match own {
            Some(key) => put(registry.as_deref(), &state, &key, Registration::Worker).map(Ok),
            None => take_back(registry.as_deref(), &state).map(Err),
        })
        .await;
        match done {
            Ok(Ok(Ok(put))) => {
                match put {
                    Put::Home(home) => self.makemkv_keyed.set(Some((home, Registration::Worker))),
                    Put::Registry => {}
                    Put::OperatorsOwn | Put::NoKeyThere => return self.key_not_applied(&put, "the worker's own key"),
                }
                self.log.info("worker::makemkv", "MakeMKV is registered with the worker's own key");
            }
            Ok(Ok(Err(true))) => self.log.info("worker::makemkv", "removed the MakeMKV key an earlier run of the worker held"),
            Ok(Ok(Err(false))) => {}
            Ok(Err(e)) if wrote => self.log.error("worker::makemkv", format!("the worker's own MakeMKV key could not be written: {e}")),
            Ok(Err(e)) => self.log.warn("worker::makemkv", format!("the MakeMKV key an earlier run held could not be removed: {e}")),
            // Nothing was recorded as written: the reader uses no key home.
            Err(e) => self.log.error("worker::makemkv", format!("the MakeMKV key files could not be settled: {}", task_end(&e))),
        }
    }

    /// The key the program that runs the worker gave, or none any more:
    /// kept, then given to MakeMKV or taken back. With none of its own the
    /// worker takes the one Scryer handed, if it did.
    pub(super) async fn own_makemkv_key(&self, key: Option<MakeMkvKey>) -> Result<(), RefusalCode> {
        if self.cfg.optical.makemkv_key.is_some() {
            return Err(RefusalCode::MakemkvKeyConfigured);
        }
        if key.is_some() && !self.cfg.optical.makemkv_takes_key() {
            return Err(RefusalCode::MakemkvKeyNotTaken);
        }
        let _one = self.makemkv_settling.lock().await;
        if let Some(k) = &key {
            self.log.add_secret(k.expose());
        }
        let (state, kept) = (self.cfg.state.clone(), key.clone());
        let saved = tokio::task::spawn_blocking(move || save_own(&state, kept.as_ref())).await;
        let failed = match saved {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(e.to_string()),
            Err(e) => Some(task_end(&e).to_string()),
        };
        if let Some(why) = failed {
            self.log.error("worker::makemkv", format!("the MakeMKV key given on this machine could not be kept: {why}"));
            if let Some(k) = &key {
                self.log.forget_secret(k.expose());
            }
            return Err(RefusalCode::StateUnusable);
        }
        let given = key.is_some();
        self.log.info("worker::makemkv", if given { "a MakeMKV key was given on this machine" } else { "the MakeMKV key given on this machine is let go" });
        let previous = std::mem::replace(&mut *self.makemkv_own.locked(), key);
        if !given {
            self.makemkv_keyed.set(None);
        }
        let handed = self.makemkv_handed.locked().clone().filter(|_| !given);
        match handed {
            Some(handed) => self.settle_handed_makemkv_key(Some(handed)).await,
            None => self.give_own_makemkv_key().await,
        }
        if let Some(old) = previous {
            self.log.forget_secret(old.expose());
        }
        self.refresh_drives.notify_one();
        Ok(())
    }

    /// Whether a key is of use here, and whether the worker holds one.
    pub(super) fn makemkv_key_facts(&self) -> scryer_transcode_link::control::MakeMkvKeyFacts {
        scryer_transcode_link::control::MakeMkvKeyFacts { taken: self.cfg.optical.makemkv_takes_key(), held: self.makemkv_own.locked().is_some() }
    }

    /// Say that a key held for MakeMKV was not applied, and why.
    fn key_not_applied(&self, put: &Put, whose: &str) {
        match put {
            Put::OperatorsOwn => {
                self.log.info("worker::makemkv", format!("MakeMKV is registered by the operator in this account; that registration is used and {whose} is not applied"))
            }
            Put::NoKeyThere => self.log.warn(
                "worker::makemkv",
                format!("MakeMKV's settings in this account hold an app_Key that is empty or no key, not written by the worker; it is left and {whose} is not applied"),
            ),
            Put::Home(_) | Put::Registry => {}
        }
    }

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

    /// [`Push::MakeMkvKey`]: Scryer's key, given to MakeMKV only with disc
    /// reading on, where a key is taken, and when the worker has none of its
    /// own; or, with none, the one it handed before taken back.
    pub(super) async fn take_makemkv_key(&self, key: Option<MakeMkvKey>) {
        let _one = self.makemkv_settling.lock().await;
        self.settle_handed_makemkv_key(key).await;
    }

    /// [`Worker::take_makemkv_key`], with `makemkv_settling` held.
    async fn settle_handed_makemkv_key(&self, key: Option<MakeMkvKey>) {
        if !self.uses_makemkv() {
            self.log.debug("worker::makemkv", "a MakeMKV key was handed while disc reading or MakeMKV is off; it is not taken");
        } else if !self.cfg.optical.makemkv_takes_key() {
            self.log.debug("worker::makemkv", "a MakeMKV key was handed; on this platform none is taken");
            return;
        } else if self.makemkv_own.locked().is_some() {
            self.log.debug("worker::makemkv", "a MakeMKV key was handed; the worker's own wins and it is not taken");
            return;
        }
        let key = key.filter(|_| self.uses_makemkv());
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
        let registry = self.makemkv_registry.clone();
        let done = tokio::task::spawn_blocking(move || match key {
            Some(key) => put(registry.as_deref(), &state, &key, Registration::Core).map(Ok),
            None => take_back(registry.as_deref(), &state).map(Err),
        })
        .await;
        match done {
            Ok(Ok(Ok(put @ (Put::OperatorsOwn | Put::NoKeyThere)))) => self.key_not_applied(&put, "the key Scryer handed"),
            Ok(Ok(Ok(put))) => {
                if let Put::Home(home) = put {
                    self.makemkv_keyed.set(Some((home, Registration::Core)));
                }
                self.log.info("worker::makemkv", "MakeMKV takes the key Scryer handed");
            }
            Ok(Ok(Err(true))) => self.log.info("worker::makemkv", "the MakeMKV key Scryer handed is removed"),
            Ok(Ok(Err(false))) => {}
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
    use crate::config::DiscReading;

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
        cfg.optical.reading = DiscReading::of(Some(optical));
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
            while w.queue.try_send(Queued { push: Push::Retain { jobs: Vec::new() }, att: Bytes::new(), _room: None }).is_ok() {}
            w.on_push(Push::MakeMkvKey { key: Some(MakeMkvKey::parse("T-synthetic-fixture-other").unwrap()) }, Bytes::new(), 0);
            w.on_push(Push::MakeMkvKey { key: None }, Bytes::new(), 0);
            assert!(!captured.text().contains("a push was dropped"));
            assert!(matches!(*w.makemkv_pending.locked(), Some(None)), "the latest push wins");
            // A malformed one is refused and leaves the pending one.
            w.on_push(Push::MakeMkvKey { key: Some(key()) }, Bytes::from_static(b"x"), 1);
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
            cfg.optical.reading = DiscReading::On;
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

    const OPERATORS: &str = "T-synthetic-fixture-operators";

    /// The registry's `app_Key`, in memory: its text, or `None` for a value
    /// that is not text.
    #[derive(Debug, Default)]
    struct FakeStore {
        value: Mutex<Option<Option<String>>>,
        refuses: Mutex<Option<StoreError>>,
        changes: AtomicU64,
    }

    impl FakeStore {
        fn holding(text: &str) -> Arc<Self> {
            let store = Self::default();
            store.set(text);
            Arc::new(store)
        }

        fn set(&self, text: &str) {
            *self.value.locked() = Some(Some(text.into()));
        }

        fn text(&self) -> Option<String> {
            self.value.locked().clone().flatten()
        }

        fn changes(&self) -> u64 {
            self.changes.load(Ordering::Relaxed)
        }

        fn change(&self, to: Option<Option<String>>) -> Result<(), StoreError> {
            if let Some(e) = *self.refuses.locked() {
                return Err(e);
            }
            self.changes.fetch_add(1, Ordering::Relaxed);
            *self.value.locked() = to;
            Ok(())
        }
    }

    impl KeyStore for FakeStore {
        fn read(&self) -> Result<Value, StoreError> {
            Ok(match &*self.value.locked() {
                None => Value::Absent,
                Some(Some(text)) if !text.is_empty() => Value::Key(blake3::hash(text.as_bytes())),
                Some(_) => Value::NoKey,
            })
        }

        fn write(&self, key: &MakeMkvKey) -> Result<(), StoreError> {
            self.change(Some(Some(key.expose().into())))
        }

        fn remove(&self) -> Result<(), StoreError> {
            self.change(None)
        }
    }

    fn registry(name: &str, store: &Arc<FakeStore>) -> (PathBuf, RegistryKey) {
        let dir = crate::testutil::temp(name);
        (dir.clone(), RegistryKey::new(dir.join("state"), store.clone()))
    }

    fn other() -> MakeMkvKey {
        MakeMkvKey::parse("T-synthetic-fixture-other").unwrap()
    }

    const NOTHING: Registered = Registered { source: Registration::None, key_unused: false };

    #[test]
    fn the_registry_takes_updates_and_gives_back_the_workers_own_key() {
        let store = Arc::new(FakeStore::default());
        let (dir, r) = registry("makemkv-registry-own", &store);
        assert_eq!(r.registered(), NOTHING);
        assert!(!r.withdraw().unwrap());
        assert!(!dir.join("state").exists(), "nothing written with nothing to do");
        assert_eq!(r.apply(&key(), Registration::Core).unwrap(), Put::Registry);
        assert_eq!(store.text().as_deref(), Some(SYNTHETIC));
        assert_eq!(r.registered(), Registered { source: Registration::Core, key_unused: false });
        // The record holds the digest and never the key.
        let record = std::fs::read_to_string(dir.join("state").join(RECORD)).unwrap();
        assert_eq!(record, format!("{}\n", blake3::hash(SYNTHETIC.as_bytes()).to_hex()));
        // The same key again changes nothing.
        assert_eq!(r.apply(&key(), Registration::Core).unwrap(), Put::Registry);
        assert_eq!(store.changes(), 1);
        // A later process knows it for its own, and updates it.
        let r = RegistryKey::new(dir.join("state"), store.clone());
        assert_eq!(r.apply(&other(), Registration::Worker).unwrap(), Put::Registry);
        assert_eq!(store.text().as_deref(), Some(other().expose()));
        assert_eq!(r.registered(), Registered { source: Registration::Worker, key_unused: false });
        assert_eq!(r.recorded().unwrap(), [blake3::hash(other().expose().as_bytes())]);
        assert!(r.withdraw().unwrap());
        assert_eq!((store.text(), r.registered()), (None, NOTHING));
        assert!(!r.withdraw().unwrap(), "already gone");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_registration_the_worker_did_not_write_is_left_and_said() {
        let store = FakeStore::holding(OPERATORS);
        let (dir, r) = registry("makemkv-registry-foreign", &store);
        // No key held: theirs is used, nothing is kept out.
        assert!(!r.withdraw().unwrap());
        assert_eq!(r.registered(), Registered { source: Registration::Worker, key_unused: false });
        for source in [Registration::Worker, Registration::Core] {
            assert_eq!(r.apply(&key(), source).unwrap(), Put::OperatorsOwn);
            assert_eq!(r.registered(), Registered { source: Registration::Worker, key_unused: true });
        }
        assert!(!r.withdraw().unwrap());
        assert_eq!(r.registered(), Registered { source: Registration::Worker, key_unused: false });
        // The very key the worker holds, entered by them, is theirs too.
        store.set(SYNTHETIC);
        assert_eq!(r.apply(&key(), Registration::Worker).unwrap(), Put::OperatorsOwn);
        // A value that is no key stays as well, and registers nothing.
        for no_key in [Some(String::new()), None] {
            *store.value.locked() = Some(no_key.clone());
            assert_eq!(r.apply(&key(), Registration::Worker).unwrap(), Put::NoKeyThere);
            assert_eq!(r.registered(), NOTHING);
            assert!(!r.withdraw().unwrap());
            assert_eq!(*store.value.locked(), Some(no_key));
        }
        assert_eq!(store.changes(), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_value_changed_after_the_worker_wrote_it_is_no_longer_its_own() {
        for withdraw in [true, false] {
            let store = Arc::new(FakeStore::default());
            let (dir, r) = registry("makemkv-registry-changed", &store);
            r.apply(&key(), Registration::Core).unwrap();
            store.set(OPERATORS);
            assert_eq!(r.registered(), Registered { source: Registration::Worker, key_unused: true });
            if withdraw {
                assert!(!r.withdraw().unwrap());
            } else {
                assert_eq!(r.apply(&other(), Registration::Core).unwrap(), Put::OperatorsOwn);
            }
            assert_eq!((store.text().as_deref(), store.changes()), (Some(OPERATORS), 1));
            // The record is spent: the old key, entered by them, is theirs.
            store.set(SYNTHETIC);
            assert!(!r.withdraw().unwrap());
            assert_eq!(store.text().as_deref(), Some(SYNTHETIC));
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_refusal_of_the_registry_is_typed_and_the_key_stays_the_workers() {
        let store = Arc::new(FakeStore::default());
        let (dir, r) = registry("makemkv-registry-denied", &store);
        let refuse = |e| *store.refuses.locked() = e;
        refuse(Some(StoreError::AccessDenied));
        assert!(matches!(r.apply(&key(), Registration::Worker), Err(KeyError::Registry(StoreError::AccessDenied))));
        assert_eq!(r.registered(), NOTHING);
        refuse(Some(StoreError::Os(1018)));
        let e = r.apply(&key(), Registration::Worker).unwrap_err();
        assert!(e.to_string().contains("1018") && !e.to_string().contains(SYNTHETIC));
        refuse(None);
        r.apply(&key(), Registration::Worker).unwrap();
        // An update refused: the old key stays the worker's, to take back.
        refuse(Some(StoreError::AccessDenied));
        assert!(r.apply(&other(), Registration::Worker).is_err());
        assert_eq!(r.registered(), NOTHING);
        assert!(matches!(r.withdraw(), Err(KeyError::Registry(StoreError::AccessDenied))));
        assert_eq!(store.text().as_deref(), Some(SYNTHETIC));
        refuse(None);
        assert!(r.withdraw().unwrap());
        assert_eq!(store.text(), None);
        // One that went between the look and the removal is gone, not an error.
        r.apply(&key(), Registration::Worker).unwrap();
        refuse(Some(StoreError::Missing));
        assert!(r.withdraw().unwrap());
        assert!(r.recorded().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The worker over a registry: its own key at start-up, one Scryer hands
    /// and withdraws, the operator's left alone, and what a start without a
    /// key or with disc reading off takes back.
    #[tokio::test]
    async fn a_worker_gives_and_takes_back_its_key_in_the_registry() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let dir = crate::testutil::temp("makemkv-registry-worker");
            let start = async |store: &Arc<FakeStore>, own: bool, optical: bool| {
                let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), dir.join("missing-ffmpeg"));
                cfg.optical.makemkv_registry_here = Some(store.clone());
                cfg.optical.reading = DiscReading::of(Some(optical));
                cfg.optical.fake = Some(dir.join("slot"));
                cfg.optical.makemkv_key = own.then(key);
                let (log, captured) = Captured::logger();
                let stop = CancellationToken::new();
                (Worker::new(cfg, log, stop.clone()).await.unwrap(), stop.drop_guard(), captured)
            };
            let said = |w: &Worker| w.makemkv_keyed.registry().unwrap().registered();

            let store = Arc::new(FakeStore::default());
            let (w, stop, captured) = start(&store, false, true).await;
            w.take_makemkv_key(Some(key())).await;
            assert_eq!((store.text().as_deref(), said(&w).source), (Some(SYNTHETIC), Registration::Core));
            assert!(!settings(&dir).exists() && w.makemkv_keyed.get().is_none(), "no key home here");
            w.take_makemkv_key(None).await;
            assert_eq!((store.text(), said(&w)), (None, NOTHING));
            // Left by a process that ended, then taken back at the start.
            w.take_makemkv_key(Some(key())).await;
            captured.never_logged(SYNTHETIC);
            drop((w, stop));
            for optical in [true, false] {
                let (w, stop, _) = start(&store, false, optical).await;
                assert_eq!(store.text(), None);
                drop((w, stop));
                let (w, stop, _) = start(&store, true, true).await;
                assert_eq!((store.text().as_deref(), said(&w).source), (Some(SYNTHETIC), Registration::Worker));
                drop((w, stop));
            }

            let theirs = FakeStore::holding(OPERATORS);
            for own in [true, false] {
                let (w, stop, captured) = start(&theirs, own, true).await;
                assert_eq!(said(&w), Registered { source: Registration::Worker, key_unused: own });
                w.take_makemkv_key(Some(other())).await;
                assert_eq!(said(&w), Registered { source: Registration::Worker, key_unused: true });
                w.take_makemkv_key(None).await;
                assert_eq!((theirs.text().as_deref(), theirs.changes()), (Some(OPERATORS), 0));
                assert!(captured.text().contains("registered by the operator"));
                captured.never_logged("synthetic-fixture");
                drop((w, stop));
            }
            let _ = std::fs::remove_dir_all(&dir);
        })
        .await
        .expect("the keys were settled");
    }

    /// Told not to use MakeMKV, a worker applies neither its own key nor one
    /// Scryer hands, takes back what an earlier start applied, and leaves
    /// the operator's registration.
    #[tokio::test]
    async fn without_makemkv_no_key_is_given_to_it() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let dir = crate::testutil::temp("makemkv-not-wanted");
            let start = async |store: &Arc<FakeStore>, no_makemkv: bool| {
                let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), dir.join("missing-ffmpeg"));
                cfg.optical.makemkv_registry_here = Some(store.clone());
                cfg.optical.reading = DiscReading::On;
                cfg.optical.no_makemkv = no_makemkv;
                cfg.optical.fake = Some(dir.join("slot"));
                cfg.optical.makemkv_key = Some(key());
                let stop = CancellationToken::new();
                (Worker::new(cfg, Logger::quiet(), stop.clone()).await.unwrap(), stop.drop_guard())
            };
            let store = Arc::new(FakeStore::default());
            drop(start(&store, false).await);
            assert_eq!(store.text().as_deref(), Some(SYNTHETIC), "a key alone registers MakeMKV");
            let (w, stop) = start(&store, true).await;
            assert_eq!(store.text(), None);
            w.take_makemkv_key(Some(other())).await;
            assert_eq!(store.text(), None);
            drop((w, stop));
            let theirs = FakeStore::holding(OPERATORS);
            drop(start(&theirs, true).await);
            assert_eq!((theirs.text().as_deref(), theirs.changes()), (Some(OPERATORS), 0));
            let _ = std::fs::remove_dir_all(&dir);
        })
        .await
        .expect("the keys were settled");
    }

    /// A key given over the control channel: applied at once as the worker's
    /// own, kept over a restart, and let go again. Never over the operator's
    /// registration, and only by a worker started with no key and a channel.
    #[tokio::test]
    async fn a_key_given_on_this_machine_is_kept_and_let_go() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let dir = crate::testutil::temp("makemkv-key-channel");
            let start = async |store: &Arc<FakeStore>, own: bool, channel: bool| {
                let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), dir.join("missing-ffmpeg"));
                cfg.optical.makemkv_registry_here = Some(store.clone());
                cfg.optical.reading = DiscReading::On;
                cfg.optical.fake = Some(dir.join("slot"));
                cfg.optical.makemkv_key = own.then(other);
                cfg.control = channel.then(Default::default);
                let (log, captured) = Captured::logger();
                let stop = CancellationToken::new();
                (Worker::new(cfg, log, stop.clone()).await.unwrap(), stop.drop_guard(), captured)
            };
            let kept = dir.join("state").join(OWN);
            let store = Arc::new(FakeStore::default());
            let (w, stop, captured) = start(&store, false, true).await;
            w.own_makemkv_key(None).await.unwrap();
            assert!(!kept.exists(), "nothing is made to keep none");
            w.take_makemkv_key(Some(other())).await;
            w.own_makemkv_key(Some(key())).await.unwrap();
            assert_eq!(store.text().as_deref(), Some(SYNTHETIC));
            assert_eq!(w.makemkv_key_facts(), scryer_transcode_link::control::MakeMkvKeyFacts { taken: true, held: true });
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(std::fs::metadata(&kept).unwrap().permissions().mode() & 0o777, 0o600);
            }
            captured.never_logged(SYNTHETIC);
            drop((w, stop));

            let (w, stop, _) = start(&store, true, true).await;
            assert_eq!(store.text().as_deref(), Some(other().expose()), "the key it is started with wins");
            assert_eq!(w.own_makemkv_key(Some(key())).await, Err(RefusalCode::MakemkvKeyConfigured));
            drop((w, stop));
            let (w, stop, _) = start(&store, false, false).await;
            assert_eq!(store.text(), None, "without a channel the kept key is not used");
            drop((w, stop));

            let (w, stop, _) = start(&store, false, true).await;
            assert_eq!(store.text().as_deref(), Some(SYNTHETIC), "kept over a restart");
            w.own_makemkv_key(None).await.unwrap();
            assert_eq!((store.text(), w.makemkv_key_facts().held), (None, false));
            assert_eq!(std::fs::read(&kept).unwrap(), b"");
            // The one Scryer handed meanwhile takes over.
            w.take_makemkv_key(Some(other())).await;
            assert_eq!(store.text().as_deref(), Some(other().expose()));
            drop((w, stop));

            let theirs = FakeStore::holding(OPERATORS);
            let (w, stop, _) = start(&theirs, false, true).await;
            w.own_makemkv_key(Some(key())).await.unwrap();
            assert_eq!((theirs.text().as_deref(), theirs.changes()), (Some(OPERATORS), 0));
            assert!(w.makemkv_keyed.registry().unwrap().registered().key_unused);
            drop((w, stop));
            let _ = std::fs::remove_dir_all(&dir);
        })
        .await
        .expect("the keys were settled");
    }

    #[test]
    fn the_worker_config_never_shows_the_key() {
        let mut cfg = WorkerConfig::new(PathBuf::from("s"), PathBuf::from("t"), PathBuf::from("f"));
        cfg.optical.makemkv_key = Some(key());
        assert!(!format!("{cfg:?}").contains(SYNTHETIC));
    }
}
