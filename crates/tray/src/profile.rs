//! Where this app and its worker keep their files, the app's own few
//! settings, and its log.

use std::fmt::{self, Write as _};
use std::hash::{Hash, Hasher};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use scryer_desktop_shell::files;
use scryer_desktop_shell::instance::Identity;
use scryer_transcode_link::version::{ProtocolRange, Semver};
use serde::{Deserialize, Serialize};

const IDENTITY: &str = "media.scryer.transcode";
const FOLDERS: [&str; 2] = ["ScryerMedia", "ScryerTranscode"];
/// The worker's settings file.
pub const WORKER_FILE: &str = "worker.toml";
const DESKTOP_FILE: &str = "desktop.toml";
const LOG_FILE: &str = "tray.log";
const OLD_LOG_FILE: &str = "tray.log.1";
/// The largest `desktop.toml` read; a larger one is not this app's.
const MAX_DESKTOP_FILE: u64 = 64 << 10;
/// The log is started anew at this size, and the one before it kept.
const MAX_LOG: u64 = 1 << 20;

/// What a new worker starts from. Its folders are beside the file, and its
/// name and the rest are its own defaults.
const FIRST_SETTINGS: &str = "\
# The settings of the Scryer transcode worker on this computer. The Settings
# window of Scryer Transcode writes this file.
version = 1
state = \"state\"
log_file = \"worker.log\"

[scratch]
path = \"scratch\"
";

/// Why the app has no folder of its own.
#[derive(Debug)]
pub enum ProfileError {
    /// The system does not say where this account keeps its files.
    NoHome,
    Io(io::Error),
}

impl fmt::Display for ProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoHome => f.write_str("this account has no folder for application data"),
            Self::Io(e) => write!(f, "the app's data folder cannot be used: {e}"),
        }
    }
}

impl std::error::Error for ProfileError {}

impl From<io::Error> for ProfileError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// The app's folder.
#[derive(Debug, Clone)]
pub struct Profile {
    dir: PathBuf,
    own: bool,
}

impl Profile {
    /// This account's, or `dir` where one is given. Nothing is made yet.
    pub fn find(dir: Option<PathBuf>) -> Result<Self, ProfileError> {
        match dir {
            Some(dir) => Ok(Self { dir: std::path::absolute(dir)?, own: false }),
            None => {
                let mut dir = application_data().filter(|d| d.is_absolute()).ok_or(ProfileError::NoHome)?;
                dir.extend(FOLDERS);
                Ok(Self { dir, own: true })
            }
        }
    }

    /// Make the folders, and the worker's settings file where there is none.
    pub fn prepare(&self) -> Result<(), ProfileError> {
        files::private_folder(&self.logs())?;
        let settings = self.dir.join(WORKER_FILE);
        if !settings.try_exists()? {
            files::write_whole(&settings, FIRST_SETTINGS.as_bytes())?;
        }
        Ok(())
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether this is the account's own profile, not one named by a flag.
    /// Only that one is started at sign-in.
    pub fn is_own(&self) -> bool {
        self.own
    }

    /// The worker's log folder, which the app's log shares.
    pub fn logs(&self) -> PathBuf {
        self.dir.join("state").join("logs")
    }

    /// What the web view keeps on Windows.
    pub fn web_data(&self) -> PathBuf {
        self.dir.join("webview")
    }

    /// What an update is fetched to and remembered by.
    pub fn updates(&self) -> PathBuf {
        self.dir.join("updates")
    }

    /// Two profiles are two programs.
    pub fn identity(&self) -> Identity {
        if self.own {
            return Identity(IDENTITY.into());
        }
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        self.dir.hash(&mut hash);
        Identity(format!("{IDENTITY}.{:016x}", hash.finish()))
    }

    pub fn log(&self) -> Log {
        Log { dir: self.logs() }
    }

    /// The app's own settings; the defaults for a file that is not there or
    /// cannot be read.
    pub fn desktop(&self) -> Desktop {
        match files::read_small(&self.dir.join(DESKTOP_FILE), MAX_DESKTOP_FILE) {
            Ok(Some(text)) => Desktop::read(&text),
            Ok(None) | Err(_) => Desktop::default(),
        }
    }

    pub fn save_desktop(&self, desktop: &Desktop) -> io::Result<()> {
        files::write_whole(&self.dir.join(DESKTOP_FILE), desktop.text().as_bytes())
    }
}

#[cfg(windows)]
fn application_data() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
}

#[cfg(not(windows))]
fn application_data() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    Some(if cfg!(target_os = "macos") { home.join("Library/Application Support") } else { home.join(".local/share") })
}

/// What is done about a new version.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateMode {
    Off,
    #[default]
    Notify,
    Automatic,
}

impl UpdateMode {
    const ALL: [Self; 3] = [Self::Off, Self::Notify, Self::Automatic];

    fn code(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Notify => "notify",
            Self::Automatic => "automatic",
        }
    }
}

/// The app's own settings, `desktop.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Desktop {
    pub update: UpdateMode,
    /// The first run is over.
    pub set_up: bool,
    /// The start at sign-in was registered once. After that it is the
    /// person's to turn off in the system's settings, and stays off.
    pub sign_in_set: bool,
    /// The version whose update failed for good: it is not installed again
    /// without someone asking.
    pub refused: Option<Semver>,
    /// The link protocols the Scryer connected to last speaks, for when none
    /// is reached.
    pub scryer: Option<ProtocolRange>,
}

impl Desktop {
    /// Each value that is not there or not understood is its default.
    fn read(text: &str) -> Self {
        let Ok(table) = text.parse::<toml::Table>() else { return Self::default() };
        let flag = |name: &str| table.get(name).and_then(toml::Value::as_bool).unwrap_or_default();
        let number = |name: &str| table.get(name).and_then(toml::Value::as_integer).and_then(|n| u32::try_from(n).ok());
        let update = table.get("update").and_then(toml::Value::as_str);
        Self {
            update: update.and_then(|u| UpdateMode::ALL.into_iter().find(|m| m.code() == u)).unwrap_or_default(),
            set_up: flag("set_up"),
            sign_in_set: flag("sign_in_set"),
            refused: table.get("update_failed").and_then(toml::Value::as_str).and_then(Semver::parse),
            scryer: number("scryer_link").zip(number("scryer_link_min")).map(|(current, min)| ProtocolRange { current, min }).filter(|r| r.is_valid()),
        }
    }

    fn text(&self) -> String {
        let mut text = format!("version = 1\nupdate = \"{}\"\nset_up = {}\nsign_in_set = {}\n", self.update.code(), self.set_up, self.sign_in_set);
        // A version is of letters, digits, dots and dashes. Writing to a
        // string does not fail.
        if let Some(version) = &self.refused {
            let _ = writeln!(text, "update_failed = \"{version}\"");
        }
        if let Some(range) = self.scryer {
            let _ = writeln!(text, "scryer_link = {}\nscryer_link_min = {}", range.current, range.min);
        }
        text
    }
}

/// The app's log: what it did, never what it was told.
#[derive(Debug, Clone)]
pub struct Log {
    dir: PathBuf,
}

impl Log {
    /// Add a line. A log that cannot be written stops nothing.
    pub fn line(&self, text: fmt::Arguments<'_>) {
        let path = self.dir.join(LOG_FILE);
        if std::fs::metadata(&path).is_ok_and(|m| m.len() >= MAX_LOG) {
            let _ = std::fs::rename(&path, self.dir.join(OLD_LOG_FILE));
        }
        let mut line = stamp(SystemTime::now());
        let _ = writeln!(line, " {text}");
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = file.write_all(line.as_bytes());
        }
    }
}

/// `2026-01-02T03:04:05Z`.
fn stamp(at: SystemTime) -> String {
    let seconds = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    // Days counted from 1 March of year 0, so that a leap day ends a year;
    // 400 years are 146,097 days.
    let day = days + 719_468;
    let (era, of_era) = (day / 146_097, day % 146_097);
    let year_of_era = (of_era - of_era / 1_460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month = (5 * of_year + 2) / 153;
    let date = of_year - (153 * month + 2) / 5 + 1;
    let (month, turn) = if month < 10 { (month + 3, 0) } else { (month - 9, 1) };
    let year = year_of_era + era * 400 + turn;
    format!("{year:04}-{month:02}-{date:02}T{:02}:{:02}:{:02}Z", rest / 3600, rest / 60 % 60, rest % 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn the_apps_settings_are_read_back_and_a_strange_value_is_the_default() {
        let desktop = Desktop {
            update: UpdateMode::Automatic,
            set_up: true,
            sign_in_set: true,
            refused: Semver::parse("1.2.3-rc.1"),
            scryer: Some(ProtocolRange { current: 4, min: 2 }),
        };
        assert_eq!(Desktop::read(&desktop.text()), desktop);
        assert_eq!(Desktop::read("update = \"hourly\"\nset_up = true\n"), Desktop { set_up: true, ..Desktop::default() });
        assert_eq!(Desktop::read("not = [toml"), Desktop::default());
        assert_eq!(Desktop::read("update_failed = \"new\"\nscryer_link = 1\nscryer_link_min = 2\n"), Desktop::default());
        for mode in UpdateMode::ALL {
            assert_eq!(Desktop::read(&Desktop { update: mode, ..Desktop::default() }.text()).update, mode);
        }
    }

    #[test]
    fn a_new_profile_has_its_files_and_keeps_those_it_has() {
        let dir = std::env::temp_dir().join(format!("tray-profile-{}", std::process::id()));
        let profile = Profile::find(Some(dir.clone())).unwrap();
        profile.prepare().unwrap();
        assert_eq!(std::fs::read_to_string(dir.join(WORKER_FILE)).unwrap(), FIRST_SETTINGS);
        FIRST_SETTINGS.parse::<toml::Table>().unwrap();
        std::fs::write(dir.join(WORKER_FILE), "version = 1\n").unwrap();
        profile.prepare().unwrap();
        assert_eq!(std::fs::read_to_string(dir.join(WORKER_FILE)).unwrap(), "version = 1\n");
        profile.log().line(format_args!("one"));
        profile.log().line(format_args!("two"));
        assert_eq!(std::fs::read_to_string(profile.logs().join(LOG_FILE)).unwrap().lines().count(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn two_profiles_are_two_programs() {
        let of = |p: &str| Profile::find(Some(p.into())).unwrap().identity();
        assert_eq!(of("/a"), of("/a"));
        assert_ne!(of("/a"), of("/b"));
    }

    #[test]
    fn a_time_is_written_as_its_date() {
        let at = |s| stamp(UNIX_EPOCH + Duration::from_secs(s));
        assert_eq!(at(0), "1970-01-01T00:00:00Z");
        assert_eq!(at(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(at(1_798_761_599), "2026-12-31T23:59:59Z");
    }
}
