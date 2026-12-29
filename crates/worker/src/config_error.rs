//! Why a worker's configuration was refused, from the command line or from
//! its configuration file: one type for both, with one code per cause.
//!
//! An error names the flag or the key, and for a file its line and column.
//! It never holds a value it refused: a value may be a secret given in the
//! wrong place.

use std::fmt;
use std::io;

use scryer_transcode_link::keys::{MAX_MAKEMKV_KEY, MIN_MAKEMKV_KEY};

/// A flag of the worker's command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flag {
    Version,
    Config,
    State,
    Scratch,
    ScratchLabel,
    ScratchFloorGib,
    CacheMib,
    Ffmpeg,
    EnrolFile,
    Core,
    CoreAnyCertificate,
    Name,
    HardwareOnly,
    NoNice,
    LogLevel,
    LogFile,
    Image,
    LinkStdio,
    CoreFingerprint,
    ControlStdio,
    Optical,
    NoOptical,
    OpticalDrive,
    Keydb,
    Makemkv,
    MakemkvRegistered,
    NoMakemkv,
    MakemkvKeyFile,
    OpticalKeepMenu,
    #[cfg(any(test, feature = "optical-fake"))]
    OpticalFake,
    #[cfg(any(test, feature = "optical-fake"))]
    OpticalFakeMakemkv,
    #[cfg(any(test, feature = "optical-fake"))]
    OpticalFakeDamage,
}

impl Flag {
    pub const ALL: &'static [Self] = &[
        Self::Version,
        Self::Config,
        Self::State,
        Self::Scratch,
        Self::ScratchLabel,
        Self::ScratchFloorGib,
        Self::CacheMib,
        Self::Ffmpeg,
        Self::EnrolFile,
        Self::Core,
        Self::CoreAnyCertificate,
        Self::Name,
        Self::HardwareOnly,
        Self::NoNice,
        Self::LogLevel,
        Self::LogFile,
        Self::Image,
        Self::LinkStdio,
        Self::CoreFingerprint,
        Self::ControlStdio,
        Self::Optical,
        Self::NoOptical,
        Self::OpticalDrive,
        Self::Keydb,
        Self::Makemkv,
        Self::MakemkvRegistered,
        Self::NoMakemkv,
        Self::MakemkvKeyFile,
        Self::OpticalKeepMenu,
        #[cfg(any(test, feature = "optical-fake"))]
        Self::OpticalFake,
        #[cfg(any(test, feature = "optical-fake"))]
        Self::OpticalFakeMakemkv,
        #[cfg(any(test, feature = "optical-fake"))]
        Self::OpticalFakeDamage,
    ];

    /// The flag as it is typed.
    pub fn name(self) -> &'static str {
        match self {
            Self::Version => "--version",
            Self::Config => "--config",
            Self::State => "--state",
            Self::Scratch => "--scratch",
            Self::ScratchLabel => "--scratch-label",
            Self::ScratchFloorGib => "--scratch-floor-gib",
            Self::CacheMib => "--cache-mib",
            Self::Ffmpeg => "--ffmpeg",
            Self::EnrolFile => "--enrol-file",
            Self::Core => "--core",
            Self::CoreAnyCertificate => "--core-any-certificate",
            Self::Name => "--name",
            Self::HardwareOnly => "--hardware-only",
            Self::NoNice => "--no-nice",
            Self::LogLevel => "--log-level",
            Self::LogFile => "--log-file",
            Self::Image => "--image",
            Self::LinkStdio => "--link-stdio",
            Self::CoreFingerprint => "--core-fingerprint",
            Self::ControlStdio => "--control-stdio",
            Self::Optical => "--optical",
            Self::NoOptical => "--no-optical",
            Self::OpticalDrive => "--optical-drive",
            Self::Keydb => "--keydb",
            Self::Makemkv => "--makemkv",
            Self::MakemkvRegistered => "--makemkv-registered",
            Self::NoMakemkv => "--no-makemkv",
            Self::MakemkvKeyFile => "--makemkv-key-file",
            Self::OpticalKeepMenu => "--optical-keep-menu",
            #[cfg(any(test, feature = "optical-fake"))]
            Self::OpticalFake => "--optical-fake",
            #[cfg(any(test, feature = "optical-fake"))]
            Self::OpticalFakeMakemkv => "--optical-fake-makemkv",
            #[cfg(any(test, feature = "optical-fake"))]
            Self::OpticalFakeDamage => "--optical-fake-damage",
        }
    }

    /// The flag an argument is; `None` for anything else.
    pub fn of(arg: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|f| f.name() == arg)
    }
}

/// A key of the configuration file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Version,
    Name,
    State,
    Scratch,
    ScratchPath,
    ScratchLabel,
    ScratchFloorGib,
    CacheMib,
    Ffmpeg,
    HardwareOnly,
    Nice,
    LogLevel,
    LogFile,
    Optical,
    OpticalEnabled,
    OpticalDrives,
    OpticalKeyFiles,
    OpticalMakemkv,
    OpticalMakemkvRegistered,
    OpticalUseMakemkv,
}

impl Key {
    pub const ALL: &'static [Self] = &[
        Self::Version,
        Self::Name,
        Self::State,
        Self::Scratch,
        Self::ScratchPath,
        Self::ScratchLabel,
        Self::ScratchFloorGib,
        Self::CacheMib,
        Self::Ffmpeg,
        Self::HardwareOnly,
        Self::Nice,
        Self::LogLevel,
        Self::LogFile,
        Self::Optical,
        Self::OpticalEnabled,
        Self::OpticalDrives,
        Self::OpticalKeyFiles,
        Self::OpticalMakemkv,
        Self::OpticalMakemkvRegistered,
        Self::OpticalUseMakemkv,
    ];

    /// The key with its table, as TOML writes it dotted.
    pub fn name(self) -> &'static str {
        match self {
            Self::Version => "version",
            Self::Name => "name",
            Self::State => "state",
            Self::Scratch => "scratch",
            Self::ScratchPath => "scratch.path",
            Self::ScratchLabel => "scratch.label",
            Self::ScratchFloorGib => "scratch.floor_gib",
            Self::CacheMib => "cache_mib",
            Self::Ffmpeg => "ffmpeg",
            Self::HardwareOnly => "hardware_only",
            Self::Nice => "nice",
            Self::LogLevel => "log_level",
            Self::LogFile => "log_file",
            Self::Optical => "optical",
            Self::OpticalEnabled => "optical.enabled",
            Self::OpticalDrives => "optical.drives",
            Self::OpticalKeyFiles => "optical.key_files",
            Self::OpticalMakemkv => "optical.makemkv",
            Self::OpticalMakemkvRegistered => "optical.makemkv_registered",
            Self::OpticalUseMakemkv => "optical.use_makemkv",
        }
    }

    /// The key of that dotted name; `None` for any other.
    pub fn of(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|k| k.name() == name)
    }
}

/// A place in the configuration file, both counted from 1; columns count
/// characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    pub line: usize,
    pub column: usize,
}

impl fmt::Display for Position {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}, column {}", self.line, self.column)
    }
}

/// Where a setting was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Flag(Flag),
    File(Key, Position),
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Flag(flag) => f.write_str(flag.name()),
            Self::File(key, at) => write!(f, "configuration file, {at}: {}", key.name()),
        }
    }
}

/// What a setting takes, for the refusal of anything else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Takes {
    /// A whole number from the first to the last, both included.
    Whole(u64, u64),
    /// A name shown to people: the one rule for the worker's name and the
    /// scratch label.
    ShortName,
    /// [`Self::ShortName`], not starting with a dot.
    FileName,
    LogLevel,
    /// Either form of [`scryer_transcode_link::enrol::CoreAddress`].
    CoreAddress,
    /// A path that is not empty.
    Path,
    #[cfg(any(test, feature = "optical-fake"))]
    FakeDamage,
}

impl fmt::Display for Takes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Whole(least, most) => write!(f, "a whole number from {least} to {most}"),
            Self::ShortName => f.write_str("up to 64 letters, digits, '.', '-' or '_'"),
            Self::FileName => f.write_str("a file name, not a path: up to 64 letters, digits, '.', '-' or '_', not starting with '.'"),
            Self::LogLevel => f.write_str("error, warn, info, debug or trace"),
            Self::CoreAddress => f.write_str("http[s]://host[:port][/path] or host:port"),
            Self::Path => f.write_str("a path"),
            #[cfg(any(test, feature = "optical-fake"))]
            Self::FakeDamage => f.write_str("DISC_PATH=BYTES, bytes from 1"),
        }
    }
}

/// The type of value a key of the file holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueType {
    Text,
    TextList,
    Whole,
    Bool,
    Table,
}

impl ValueType {
    fn name(self) -> &'static str {
        match self {
            Self::Text => "text in quotes",
            Self::TextList => "a list of texts in quotes",
            Self::Whole => "a whole number",
            Self::Bool => "true or false",
            Self::Table => "a table",
        }
    }
}

/// A secret, which the file never holds and no argument ever carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Secret {
    Enrolment,
    MakemkvKey,
}

/// Where the MakeMKV key was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    Environment,
    File,
}

/// Settings that cannot go together, or one that needs another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conflict {
    /// `--link-stdio` is started by a core with everything on its command
    /// line: it reads no configuration file.
    StdioWithConfig,
    StdioWithEnrolment,
    StdioWithoutFingerprint,
    FingerprintWithoutStdio,
    /// Standard input carries the link.
    StdioKeyFromStdin,
    /// Both take the standard streams.
    ControlWithLinkStdio,
    /// Standard input carries the control channel; `Flag` would read it.
    ControlStdinTaken(Flag),
    /// The MakeMKV key in the environment and in a file.
    KeyGivenTwice,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// An argument that is no flag: which one, counted from 1, and its name
    /// when it looks like a flag (only what is before a `=`).
    UnknownFlag {
        at: usize,
        name: Option<String>,
    },
    /// The flag is the last argument and takes a value.
    FlagValueMissing(Flag),
    /// The flag's value is not text.
    FlagNotText(Flag),
    /// `--state` or `--scratch` is given nowhere.
    FolderMissing,
    Conflict(Conflict),
    /// The value is of the right type and not one the setting takes.
    OutOfRange {
        origin: Origin,
        takes: Takes,
    },
    /// More values than the setting takes.
    TooMany {
        origin: Origin,
        most: usize,
    },
    /// The file holding a secret (not the configuration file) could not be
    /// read.
    SecretUnreadable {
        secret: Secret,
        kind: io::ErrorKind,
    },
    /// What was read is no MakeMKV key.
    KeyInvalid(KeySource),
    /// The configuration file could not be read.
    Unreadable(io::ErrorKind),
    /// The configuration file is larger than the limit, in bytes.
    TooLarge(u64),
    /// Not TOML, or not UTF-8.
    Syntax(Position),
    /// `key` is dotted with its table, cleaned and cut.
    UnknownKey {
        key: String,
        at: Position,
    },
    WrongType {
        key: Key,
        at: Position,
        wanted: ValueType,
    },
    SecretInFile {
        secret: Secret,
        at: Position,
    },
    /// No `version`, or one this worker does not read (`at` says where).
    Version {
        at: Option<Position>,
    },
}

impl ConfigError {
    /// Every code, in the order of the variants.
    pub const CODES: &'static [&'static str] = &[
        "WORKER_CONFIG_UNKNOWN_FLAG",
        "WORKER_CONFIG_FLAG_VALUE_MISSING",
        "WORKER_CONFIG_FLAG_NOT_TEXT",
        "WORKER_CONFIG_FOLDER_MISSING",
        "WORKER_CONFIG_CONFLICT",
        "WORKER_CONFIG_OUT_OF_RANGE",
        "WORKER_CONFIG_TOO_MANY",
        "WORKER_CONFIG_SECRET_UNREADABLE",
        "WORKER_CONFIG_KEY_INVALID",
        "WORKER_CONFIG_UNREADABLE",
        "WORKER_CONFIG_TOO_LARGE",
        "WORKER_CONFIG_SYNTAX",
        "WORKER_CONFIG_UNKNOWN_KEY",
        "WORKER_CONFIG_WRONG_TYPE",
        "WORKER_CONFIG_SECRET_IN_FILE",
        "WORKER_CONFIG_VERSION",
    ];

    /// The code of this cause. A released code is never renamed or reused.
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnknownFlag { .. } => "WORKER_CONFIG_UNKNOWN_FLAG",
            Self::FlagValueMissing(_) => "WORKER_CONFIG_FLAG_VALUE_MISSING",
            Self::FlagNotText(_) => "WORKER_CONFIG_FLAG_NOT_TEXT",
            Self::FolderMissing => "WORKER_CONFIG_FOLDER_MISSING",
            Self::Conflict(_) => "WORKER_CONFIG_CONFLICT",
            Self::OutOfRange { .. } => "WORKER_CONFIG_OUT_OF_RANGE",
            Self::TooMany { .. } => "WORKER_CONFIG_TOO_MANY",
            Self::SecretUnreadable { .. } => "WORKER_CONFIG_SECRET_UNREADABLE",
            Self::KeyInvalid(_) => "WORKER_CONFIG_KEY_INVALID",
            Self::Unreadable(_) => "WORKER_CONFIG_UNREADABLE",
            Self::TooLarge(_) => "WORKER_CONFIG_TOO_LARGE",
            Self::Syntax(_) => "WORKER_CONFIG_SYNTAX",
            Self::UnknownKey { .. } => "WORKER_CONFIG_UNKNOWN_KEY",
            Self::WrongType { .. } => "WORKER_CONFIG_WRONG_TYPE",
            Self::SecretInFile { .. } => "WORKER_CONFIG_SECRET_IN_FILE",
            Self::Version { .. } => "WORKER_CONFIG_VERSION",
        }
    }
}

/// The operator's text, without the code.
impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownFlag { at, name: Some(name) } => write!(f, "unknown argument {name:?} (argument {at})"),
            Self::UnknownFlag { at, name: None } => write!(f, "argument {at} is not a flag"),
            Self::FlagValueMissing(flag) => write!(f, "{} needs a value", flag.name()),
            Self::FlagNotText(flag) => write!(f, "{} takes text", flag.name()),
            Self::FolderMissing => f.write_str("--state and --scratch are required, on the command line or in the configuration file"),
            Self::Conflict(c) => f.write_str(match c {
                Conflict::ControlStdinTaken(flag) => {
                    return write!(f, "--control-stdio takes no {} -: standard input carries the control channel", flag.name());
                }
                Conflict::ControlWithLinkStdio => "--control-stdio and --link-stdio both take the standard streams",
                Conflict::StdioWithConfig => "--link-stdio takes no --config",
                Conflict::StdioWithEnrolment => "--link-stdio takes no --enrol-file, --core or --core-any-certificate",
                Conflict::StdioWithoutFingerprint => "--link-stdio needs --core-fingerprint",
                Conflict::FingerprintWithoutStdio => "--core-fingerprint is for --link-stdio",
                Conflict::StdioKeyFromStdin => "--link-stdio takes no --makemkv-key-file -: standard input carries the link",
                Conflict::KeyGivenTwice => "the MakeMKV key is given both in SCRYER_TRANSCODE_MAKEMKV_KEY and by --makemkv-key-file",
            }),
            Self::OutOfRange { origin, takes } => write!(f, "{origin} takes {takes}"),
            Self::TooMany { origin, most } => write!(f, "{origin} takes at most {most} values"),
            Self::SecretUnreadable { secret, kind } => {
                let what = match secret {
                    Secret::Enrolment => "enrolment string",
                    Secret::MakemkvKey => "MakeMKV key file",
                };
                write!(f, "could not read the {what}: {kind:?}")
            }
            Self::KeyInvalid(source) => {
                let source = match source {
                    KeySource::Environment => crate::cli::MAKEMKV_KEY_ENV,
                    KeySource::File => Flag::MakemkvKeyFile.name(),
                };
                write!(f, "{source} does not hold a MakeMKV key: {MIN_MAKEMKV_KEY} to {MAX_MAKEMKV_KEY} letters, digits, '-', '_', '@', '.', '+', '/' or '='")
            }
            Self::Unreadable(kind) => write!(f, "could not read the configuration file: {kind:?}"),
            Self::TooLarge(most) => write!(f, "the configuration file is larger than {most} bytes"),
            Self::Syntax(at) => write!(f, "configuration file, {at}: this is not valid TOML"),
            Self::UnknownKey { key, at } => write!(f, "configuration file, {at}: unknown key {key:?}"),
            Self::WrongType { key, at, wanted } => write!(f, "configuration file, {at}: {} takes {}", key.name(), wanted.name()),
            Self::SecretInFile { secret, at } => match secret {
                Secret::Enrolment => write!(f, "configuration file, {at}: the enrolment string is a secret and is never read from here; use --enrol-file"),
                Secret::MakemkvKey => {
                    write!(
                        f,
                        "configuration file, {at}: the MakeMKV key is a secret and is never read from here; use --makemkv-key-file or {}",
                        crate::cli::MAKEMKV_KEY_ENV
                    )
                }
            },
            Self::Version { at: Some(at) } => write!(f, "configuration file, {at}: this worker reads version {} only", crate::config_file::VERSION),
            Self::Version { at: None } => write!(f, "the configuration file has no version; it starts with: version = {}", crate::config_file::VERSION),
        }
    }
}

impl std::error::Error for ConfigError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_cause_has_its_own_code() {
        let at = Position { line: 1, column: 1 };
        let origin = Origin::Flag(Flag::Name);
        let each = [
            ConfigError::UnknownFlag { at: 1, name: None },
            ConfigError::FlagValueMissing(Flag::Name),
            ConfigError::FlagNotText(Flag::Name),
            ConfigError::FolderMissing,
            ConfigError::Conflict(Conflict::StdioWithConfig),
            ConfigError::OutOfRange { origin, takes: Takes::ShortName },
            ConfigError::TooMany { origin, most: 1 },
            ConfigError::SecretUnreadable { secret: Secret::Enrolment, kind: io::ErrorKind::NotFound },
            ConfigError::KeyInvalid(KeySource::File),
            ConfigError::Unreadable(io::ErrorKind::NotFound),
            ConfigError::TooLarge(1),
            ConfigError::Syntax(at),
            ConfigError::UnknownKey { key: "x".into(), at },
            ConfigError::WrongType { key: Key::Name, at, wanted: ValueType::Text },
            ConfigError::SecretInFile { secret: Secret::MakemkvKey, at },
            ConfigError::Version { at: None },
        ];
        assert_eq!(each.iter().map(ConfigError::code).collect::<Vec<_>>(), ConfigError::CODES);
        let distinct: std::collections::HashSet<_> = ConfigError::CODES.iter().collect();
        assert_eq!(distinct.len(), ConfigError::CODES.len());
        for code in ConfigError::CODES {
            assert!(code.starts_with("WORKER_CONFIG_") && code.bytes().all(|b| b.is_ascii_uppercase() || b == b'_'), "{code}");
        }
    }

    #[test]
    fn flags_and_keys_convert_both_ways() {
        for f in Flag::ALL {
            assert_eq!(Flag::of(f.name()), Some(*f));
        }
        for k in Key::ALL {
            assert_eq!(Key::of(k.name()), Some(*k));
        }
        assert_eq!(Flag::of("--nothing-of-ours"), None);
        assert_eq!(Key::of("nothing_of_ours"), None);
    }
}
