//! The worker's configuration file: TOML, read only when `--config FILE`
//! names it. A flag wins over the file and the file over the default; a
//! repeated flag replaces the file's list.
//!
//! ```toml
//! version = 1
//! name = "box-1"
//! state = "/srv/worker/state"
//! cache_mib = 256
//! ffmpeg = "/opt/ffmpeg/bin/ffmpeg"
//! hardware_only = false
//! nice = true
//! log_level = "info"
//! log_file = "worker.log"
//!
//! [scratch]
//! path = "/srv/worker/scratch"
//! label = "fast-disk"
//! floor_gib = 10
//!
//! [optical]
//! enabled = true
//! drives = []                      # empty: every drive found
//! key_files = ["/srv/worker/keydb.cfg"]
//! makemkv = "/opt/makemkv/makemkvcon"
//! makemkv_registered = false
//! ```
//!
//! Every key but `version` may be left out. Paths are taken as the flags
//! take them: a relative one is relative to the folder the worker is
//! started in, not to the file. The file holds no secret: the enrolment
//! string and the MakeMKV key are refused in it. What starts a worker once
//! or by hand (`--core`, `--enrol-file`, `--image`, `--link-stdio`) is a
//! flag only.
//!
//! The file's size is bounded before it is parsed, which bounds every
//! string and list in it; the parser bounds how deep tables nest.

use std::io::Read;
use std::path::{Path, PathBuf};

use scryer_transcode_link::log::Level;
use scryer_transcode_optical::reader::freemkv::MAX_OWN_KEY_FILES;
use toml::Spanned;
use toml::de::{DeString, DeTable, DeValue};

use crate::config_error::{ConfigError, Key, Origin, Position, Secret, Takes, ValueType};

/// The one version of the file this worker reads.
pub const VERSION: u64 = 1;
/// Largest file read. One with every key and list full is a few KiB.
pub const MAX_CONFIG_FILE: u64 = 64 << 10;
/// Most drives the file names.
pub const MAX_DRIVES: usize = 64;
/// Most characters of an unknown key an error shows.
const SHOWN_KEY: usize = 64;

/// Largest RAM cap one job's cache may be given: 64 GiB.
pub const MAX_CACHE_MIB: u64 = 64 << 10;
/// Largest scratch floor: what fits a count of bytes.
const MAX_FLOOR_GIB: u64 = u64::MAX >> 30;

/// The settings the file and the flags share; `None` where not given.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Settings {
    pub name: Option<String>,
    pub state: Option<PathBuf>,
    pub scratch: Option<PathBuf>,
    pub scratch_label: Option<String>,
    pub scratch_floor_bytes: Option<u64>,
    /// In the cache's 64 KiB units.
    pub cache_units: Option<usize>,
    pub ffmpeg: Option<PathBuf>,
    pub hardware_only: Option<bool>,
    pub nice: Option<bool>,
    pub log_level: Option<Level>,
    /// A file name in the worker's own log folder ([`crate::log_file`]).
    pub log_file: Option<String>,
    pub optical: Option<bool>,
    pub drives: Option<Vec<PathBuf>>,
    pub key_files: Option<Vec<PathBuf>>,
    pub makemkv: Option<PathBuf>,
    pub makemkv_registered: Option<bool>,
}

impl Settings {
    /// These settings, and `under`'s where these say nothing.
    pub fn over(self, under: Self) -> Self {
        Self {
            name: self.name.or(under.name),
            state: self.state.or(under.state),
            scratch: self.scratch.or(under.scratch),
            scratch_label: self.scratch_label.or(under.scratch_label),
            scratch_floor_bytes: self.scratch_floor_bytes.or(under.scratch_floor_bytes),
            cache_units: self.cache_units.or(under.cache_units),
            ffmpeg: self.ffmpeg.or(under.ffmpeg),
            hardware_only: self.hardware_only.or(under.hardware_only),
            nice: self.nice.or(under.nice),
            log_level: self.log_level.or(under.log_level),
            log_file: self.log_file.or(under.log_file),
            optical: self.optical.or(under.optical),
            drives: self.drives.or(under.drives),
            key_files: self.key_files.or(under.key_files),
            makemkv: self.makemkv.or(under.makemkv),
            makemkv_registered: self.makemkv_registered.or(under.makemkv_registered),
        }
    }
}

// What each setting takes, one rule for its flag and its key.

pub(crate) fn short_name(v: &str, origin: Origin) -> Result<String, ConfigError> {
    let ok = !v.is_empty() && v.len() <= 64 && v.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b));
    if ok { Ok(v.to_string()) } else { Err(ConfigError::OutOfRange { origin, takes: Takes::ShortName }) }
}

pub(crate) fn file_name(v: &str, origin: Origin) -> Result<String, ConfigError> {
    let wrong = ConfigError::OutOfRange { origin, takes: Takes::FileName };
    if v.starts_with('.') { Err(wrong) } else { short_name(v, origin).map_err(|_| wrong) }
}

/// `None` stands for a number that is negative or too large to hold.
pub(crate) fn cache_units(mib: Option<u64>, origin: Origin) -> Result<usize, ConfigError> {
    mib.filter(|m| (1..=MAX_CACHE_MIB).contains(m))
        .and_then(|m| usize::try_from(m * 16).ok())
        .ok_or(ConfigError::OutOfRange { origin, takes: Takes::Whole(1, MAX_CACHE_MIB) })
}

/// As [`cache_units`].
pub(crate) fn floor_bytes(gib: Option<u64>, origin: Origin) -> Result<u64, ConfigError> {
    gib.and_then(|g| g.checked_mul(1 << 30)).ok_or(ConfigError::OutOfRange { origin, takes: Takes::Whole(0, MAX_FLOOR_GIB) })
}

pub(crate) fn log_level(v: &str, origin: Origin) -> Result<Level, ConfigError> {
    match v {
        "error" => Ok(Level::Error),
        "warn" => Ok(Level::Warn),
        "info" => Ok(Level::Info),
        "debug" => Ok(Level::Debug),
        "trace" => Ok(Level::Trace),
        _ => Err(ConfigError::OutOfRange { origin, takes: Takes::LogLevel }),
    }
}

/// Read the file at `path`. Blocking.
pub fn read(path: &Path) -> Result<Settings, ConfigError> {
    let mut data = Vec::new();
    std::fs::File::open(path).and_then(|f| f.take(MAX_CONFIG_FILE + 1).read_to_end(&mut data)).map_err(|e| ConfigError::Unreadable(e.kind()))?;
    parse(&data)
}

/// The settings `data`, a whole file, holds.
pub fn parse(data: &[u8]) -> Result<Settings, ConfigError> {
    if data.len() as u64 > MAX_CONFIG_FILE {
        return Err(ConfigError::TooLarge(MAX_CONFIG_FILE));
    }
    let text = std::str::from_utf8(data).map_err(|e| ConfigError::Syntax(position(data, e.valid_up_to())))?;
    // A byte order mark, as some Windows editors write, is no text.
    let start = if text.starts_with('\u{feff}') { '\u{feff}'.len_utf8() } else { 0 };
    let body = &text[start..];
    let file = File { data: body.as_bytes() };
    let table = DeTable::parse(body).map_err(|e| ConfigError::Syntax(file.at(e.span().map_or(body.len(), |s| s.start))))?;
    let table = table.get_ref();
    // The version first: a later one may hold keys this worker would call
    // unknown.
    match table.get("version") {
        None => return Err(ConfigError::Version { at: None }),
        Some(v) => {
            let found = file.whole(Key::Version, v)?;
            if found != Some(VERSION) {
                return Err(ConfigError::Version { at: Some(file.at(v.span().start)) });
            }
        }
    }
    let mut out = Settings::default();
    file.table(None, table, &mut out)?;
    Ok(out)
}

/// The place of byte `index` of `data`.
fn position(data: &[u8], index: usize) -> Position {
    let before = &data[..index.min(data.len())];
    let line_start = before.iter().rposition(|b| *b == b'\n').map_or(0, |n| n + 1);
    Position {
        line: before.iter().filter(|b| **b == b'\n').count() + 1,
        // Characters: every byte but a continuation byte starts one.
        column: before[line_start..].iter().filter(|b| **b & 0xC0 != 0x80).count() + 1,
    }
}

/// A secret's name, wherever in the file it is.
fn secret(name: &str) -> Option<Secret> {
    match name {
        "enrol" | "enrol_file" | "enrolment" | "enrolment_file" | "token" => Some(Secret::Enrolment),
        "makemkv_key" | "makemkv_key_file" => Some(Secret::MakemkvKey),
        _ => None,
    }
}

struct File<'a> {
    data: &'a [u8],
}

impl File<'_> {
    fn at(&self, index: usize) -> Position {
        position(self.data, index)
    }

    /// The keys of one table, in the order of the file, so an error is the
    /// first one a reader meets.
    fn table(&self, inside: Option<Key>, table: &DeTable<'_>, out: &mut Settings) -> Result<(), ConfigError> {
        let mut entries: Vec<(&Spanned<DeString<'_>>, &Spanned<DeValue<'_>>)> = table.iter().collect();
        entries.sort_by_key(|(k, _)| k.span().start);
        for (name, value) in entries {
            let at = self.at(name.span().start);
            let bare: &str = name.get_ref();
            if let Some(secret) = secret(bare) {
                return Err(ConfigError::SecretInFile { secret, at });
            }
            let dotted = match inside {
                Some(parent) => format!("{}.{bare}", parent.name()),
                None => bare.to_string(),
            };
            // A quoted key holding a dot is not the key of a table.
            let Some(key) = Key::of(&dotted).filter(|_| !bare.contains('.')) else {
                return Err(ConfigError::UnknownKey { key: dotted.chars().take(SHOWN_KEY).collect(), at });
            };
            self.setting(key, value, out)?;
        }
        Ok(())
    }

    fn setting(&self, key: Key, v: &Spanned<DeValue<'_>>, out: &mut Settings) -> Result<(), ConfigError> {
        let origin = Origin::File(key, self.at(v.span().start));
        match key {
            // Read before every other key.
            Key::Version => {}
            Key::Scratch | Key::Optical => match v.get_ref() {
                DeValue::Table(t) => self.table(Some(key), t, out)?,
                _ => return Err(self.wrong(key, v, ValueType::Table)),
            },
            Key::Name => out.name = Some(short_name(self.text(key, v)?, origin)?),
            Key::State => out.state = Some(self.path(key, v)?),
            Key::ScratchPath => out.scratch = Some(self.path(key, v)?),
            Key::ScratchLabel => out.scratch_label = Some(short_name(self.text(key, v)?, origin)?),
            Key::ScratchFloorGib => out.scratch_floor_bytes = Some(floor_bytes(self.whole(key, v)?, origin)?),
            Key::CacheMib => out.cache_units = Some(cache_units(self.whole(key, v)?, origin)?),
            Key::Ffmpeg => out.ffmpeg = Some(self.path(key, v)?),
            Key::HardwareOnly => out.hardware_only = Some(self.boolean(key, v)?),
            Key::Nice => out.nice = Some(self.boolean(key, v)?),
            Key::LogLevel => out.log_level = Some(log_level(self.text(key, v)?, origin)?),
            Key::LogFile => out.log_file = Some(file_name(self.text(key, v)?, origin)?),
            Key::OpticalEnabled => out.optical = Some(self.boolean(key, v)?),
            Key::OpticalDrives => out.drives = Some(self.paths(key, v, MAX_DRIVES)?),
            Key::OpticalKeyFiles => out.key_files = Some(self.paths(key, v, MAX_OWN_KEY_FILES)?),
            Key::OpticalMakemkv => out.makemkv = Some(self.path(key, v)?),
            Key::OpticalMakemkvRegistered => out.makemkv_registered = Some(self.boolean(key, v)?),
        }
        Ok(())
    }

    fn wrong(&self, key: Key, v: &Spanned<DeValue<'_>>, wanted: ValueType) -> ConfigError {
        ConfigError::WrongType { key, at: self.at(v.span().start), wanted }
    }

    fn text<'v>(&self, key: Key, v: &'v Spanned<DeValue<'_>>) -> Result<&'v str, ConfigError> {
        v.get_ref().as_str().ok_or_else(|| self.wrong(key, v, ValueType::Text))
    }

    fn boolean(&self, key: Key, v: &Spanned<DeValue<'_>>) -> Result<bool, ConfigError> {
        v.get_ref().as_bool().ok_or_else(|| self.wrong(key, v, ValueType::Bool))
    }

    /// A whole number; `None` for one that is negative or too large.
    fn whole(&self, key: Key, v: &Spanned<DeValue<'_>>) -> Result<Option<u64>, ConfigError> {
        let n = v.get_ref().as_integer().ok_or_else(|| self.wrong(key, v, ValueType::Whole))?;
        Ok(u64::from_str_radix(n.as_str(), n.radix()).ok())
    }

    fn path(&self, key: Key, v: &Spanned<DeValue<'_>>) -> Result<PathBuf, ConfigError> {
        self.one_path(key, v, self.text(key, v)?)
    }

    fn one_path(&self, key: Key, v: &Spanned<DeValue<'_>>, text: &str) -> Result<PathBuf, ConfigError> {
        if text.is_empty() {
            return Err(ConfigError::OutOfRange { origin: Origin::File(key, self.at(v.span().start)), takes: Takes::Path });
        }
        Ok(PathBuf::from(text))
    }

    fn paths(&self, key: Key, v: &Spanned<DeValue<'_>>, most: usize) -> Result<Vec<PathBuf>, ConfigError> {
        let DeValue::Array(list) = v.get_ref() else { return Err(self.wrong(key, v, ValueType::TextList)) };
        if list.len() > most {
            return Err(ConfigError::TooMany { origin: Origin::File(key, self.at(v.span().start)), most });
        }
        list.iter()
            .map(|one| {
                let text = one.get_ref().as_str().ok_or_else(|| self.wrong(key, one, ValueType::TextList))?;
                self.one_path(key, one, text)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(line: usize, column: usize) -> Position {
        Position { line, column }
    }

    fn refused(text: &str) -> ConfigError {
        parse(text.as_bytes()).unwrap_err()
    }

    #[test]
    fn a_file_with_only_its_version_sets_nothing() {
        assert_eq!(parse(b"version = 1\n"), Ok(Settings::default()));
        assert_eq!(parse("\u{feff}version = 1\r\n".as_bytes()), Ok(Settings::default()), "a byte order mark and CRLF");
        assert_eq!(parse(b"version = 1\n[scratch]\n[optical]\n"), Ok(Settings::default()));
    }

    #[test]
    fn the_version_is_required_and_read_before_any_other_key() {
        assert_eq!(refused(""), ConfigError::Version { at: None });
        assert_eq!(refused("name = 'box'\n"), ConfigError::Version { at: None });
        assert_eq!(refused("later = 1\nversion = 2\n"), ConfigError::Version { at: Some(at(2, 11)) });
        assert_eq!(refused("version = -1\n"), ConfigError::Version { at: Some(at(1, 11)) });
        assert_eq!(refused("version = '1'\n"), ConfigError::WrongType { key: Key::Version, at: at(1, 11), wanted: ValueType::Whole });
    }

    #[test]
    fn an_unknown_key_is_named_with_its_place_and_never_its_value() {
        let e = refused("version = 1\nnmae = 'synthetic-value'\n");
        assert_eq!(e, ConfigError::UnknownKey { key: "nmae".into(), at: at(2, 1) });
        assert!(!format!("{e} {e:?}").contains("synthetic-value"));
        assert_eq!(refused("version = 1\n[scratch]\n  pth = 'x'\n"), ConfigError::UnknownKey { key: "scratch.pth".into(), at: at(3, 3) });
        assert_eq!(refused("version = 1\nscratch.pth = 'x'\n"), ConfigError::UnknownKey { key: "scratch.pth".into(), at: at(2, 9) });
        assert_eq!(refused("version = 1\n'scratch.path' = 'x'\n"), ConfigError::UnknownKey { key: "scratch.path".into(), at: at(2, 1) });
        // The first in the file, not the first of the alphabet.
        assert_eq!(refused("version = 1\nzz = 1\naa = 1\n"), ConfigError::UnknownKey { key: "zz".into(), at: at(2, 1) });
        let long = refused(&format!("version = 1\n{} = 1\n", "k".repeat(500)));
        assert_eq!(long, ConfigError::UnknownKey { key: "k".repeat(SHOWN_KEY), at: at(2, 1) });
    }

    #[test]
    fn a_secret_is_refused_wherever_it_is_and_never_quoted() {
        for (line, secret) in [
            ("enrol = 'synthetic-secret'", Secret::Enrolment),
            ("enrol_file = 'synthetic-secret'", Secret::Enrolment),
            ("scratch.token = 'synthetic-secret'", Secret::Enrolment),
            ("makemkv_key = 'synthetic-secret'", Secret::MakemkvKey),
            ("optical.makemkv_key = 'synthetic-secret'", Secret::MakemkvKey),
            ("optical.makemkv_key_file = 'synthetic-secret'", Secret::MakemkvKey),
        ] {
            let e = refused(&format!("version = 1\n{line}\n"));
            assert!(matches!(e, ConfigError::SecretInFile { secret: s, at: Position { line: 2, .. } } if s == secret), "{line}: {e:?}");
            assert!(!format!("{e} {e:?}").contains("synthetic-secret"), "{e}");
        }
    }

    #[test]
    fn a_value_of_the_wrong_type_or_out_of_range_names_its_key_and_place() {
        let range = |key, l, c, takes| ConfigError::OutOfRange { origin: Origin::File(key, at(l, c)), takes };
        for (line, column, key, takes) in [
            ("cache_mib = 0", 13, Key::CacheMib, Takes::Whole(1, MAX_CACHE_MIB)),
            ("cache_mib = 65537", 13, Key::CacheMib, Takes::Whole(1, MAX_CACHE_MIB)),
            ("cache_mib = -4", 13, Key::CacheMib, Takes::Whole(1, MAX_CACHE_MIB)),
            ("scratch.floor_gib = 17179869184", 21, Key::ScratchFloorGib, Takes::Whole(0, MAX_FLOOR_GIB)),
            ("name = 'has/slash'", 8, Key::Name, Takes::ShortName),
            ("log_level = 'loud'", 13, Key::LogLevel, Takes::LogLevel),
            ("log_file = '../elsewhere'", 12, Key::LogFile, Takes::FileName),
            ("log_file = '..'", 12, Key::LogFile, Takes::FileName),
            ("state = ''", 9, Key::State, Takes::Path),
        ] {
            assert_eq!(refused(&format!("version = 1\n{line}\n")), range(key, 2, column, takes), "{line}");
        }
        for (line, column, key, wanted) in [
            ("name = 1", 8, Key::Name, ValueType::Text),
            ("nice = 'yes'", 8, Key::Nice, ValueType::Bool),
            ("cache_mib = 1.5", 13, Key::CacheMib, ValueType::Whole),
            ("scratch = 'x'", 11, Key::Scratch, ValueType::Table),
            ("optical.drives = 'x'", 18, Key::OpticalDrives, ValueType::TextList),
            ("optical.drives = ['x', 2]", 24, Key::OpticalDrives, ValueType::TextList),
        ] {
            assert_eq!(refused(&format!("version = 1\n{line}\n")), ConfigError::WrongType { key, at: at(2, column), wanted }, "{line}");
        }
        for (key, most) in [("drives", MAX_DRIVES), ("key_files", MAX_OWN_KEY_FILES)] {
            let list = |n: usize| format!("version = 1\noptical.{key} = [{}]\n", "'x',".repeat(n));
            assert!(parse(list(most).as_bytes()).is_ok(), "{key}");
            assert!(matches!(refused(&list(most + 1)), ConfigError::TooMany { most: m, .. } if m == most), "{key}");
        }
    }

    #[test]
    fn a_syntax_error_says_where_and_not_what() {
        let e = refused("version = 1\nname = synthetic-value\n");
        assert!(matches!(e, ConfigError::Syntax(Position { line: 2, .. })), "{e:?}");
        assert!(!format!("{e} {e:?}").contains("synthetic"), "{e}");
        assert!(matches!(refused("version = 1\nname = 'a'\nname = 'b'\n"), ConfigError::Syntax(Position { line: 3, .. })), "a key given twice");
        assert_eq!(parse(b"version = 1\nname = '\xff'\n"), Err(ConfigError::Syntax(at(2, 9))), "not UTF-8");
        // Tables nested past the parser's bound are refused, not followed.
        assert!(parse(format!("version = 1\na = {}{}\n", "[".repeat(5000), "]".repeat(5000)).as_bytes()).is_err());
    }

    #[test]
    fn a_file_past_the_limit_is_refused_before_it_is_parsed() {
        let dir = crate::testutil::temp("config-file-size");
        let path = dir.join("worker.toml");
        let mut text = String::from("version = 1\n#");
        text.push_str(&"x".repeat(MAX_CONFIG_FILE as usize - text.len()));
        std::fs::write(&path, &text).unwrap();
        assert_eq!(read(&path), Ok(Settings::default()), "a file that ends at the limit");
        text.push('=');
        std::fs::write(&path, &text).unwrap();
        assert_eq!(read(&path), Err(ConfigError::TooLarge(MAX_CONFIG_FILE)));
        assert_eq!(read(&dir.join("absent.toml")), Err(ConfigError::Unreadable(std::io::ErrorKind::NotFound)));
        let _ = std::fs::remove_dir_all(dir);
    }
}
