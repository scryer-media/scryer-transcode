//! The worker's command line, run by the `scryer-transcode-worker` binary
//! and by a program that carries the worker inside it ([`run`]).
//!
//! The enrolment string carries a one-time secret, so it is never taken as
//! an argument (arguments are visible in the process list): it is read from
//! a file (`--enrol-file`) or from standard input (`--enrol-file -`).
//!
//! `--link-stdio` is the worker Scryer starts itself over SSH: the link runs
//! on standard input and output, the log goes to standard error, and the
//! worker ends when the stream does. It takes the core's fingerprint
//! (`--core-fingerprint`, public) instead of an enrolment string, and its
//! state folder defaults to [`STDIO_STATE_DIR`] inside the scratch folder.
//!
//! `--control-stdio` is the worker a program on its own machine starts and
//! runs, such as a tray app: that program's requests come on standard input
//! and the answers go out on standard output
//! ([`scryer_transcode_link::control`]). They are pipes only the two
//! processes hold. The worker dials its core as ever, waits to be enrolled
//! instead of ending when it is not, and ends when standard input closes.
//! The two `-stdio` flags are refused together, and `-` for a secret with
//! either.
//!
//! The operator's MakeMKV registration key is a secret too, never an
//! argument: it is read from the environment ([`MAKEMKV_KEY_ENV`], for a
//! container's compose file) or from a file (`--makemkv-key-file FILE|-`;
//! not `-` with `--link-stdio` or `--control-stdio`), and
//! checked ([`MakeMkvKey`]) before anything else starts. It wins over a
//! key Scryer hands. No child process is given the worker's environment.
//!
//! `--config FILE` names a file holding the settings that are no secret
//! ([`crate::config_file`]); without it no file is read. A flag wins over
//! it. A switch can only be turned the way its flag says, so what a file
//! turns on stays on; disc reading has a flag for each way (`--optical`,
//! `--no-optical`), the last one given counts, and with neither it is on
//! where a drive is attached ([`DiscReading`]). Every refusal, of a flag or of the file, is a
//! [`ConfigError`].

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use crate::config::{ControlConfig, DiscReading, OpticalConfig, WorkerConfig};
use crate::config_error::{ConfigError, Conflict, Flag, KeySource, Origin, Secret, Takes};
use crate::config_file::{self, Settings};
use crate::control_pipe;
use crate::discover;
use crate::log_file::LogFile;
use crate::logging::Logger;
use crate::worker::{StartFailure, Worker, cancel_on_signal};
use scryer_transcode_link::checkin::FfmpegSource;
use scryer_transcode_link::enrol::CoreCertificate;
use scryer_transcode_link::exit;
use scryer_transcode_link::keys::MakeMkvKey;
use scryer_transcode_optical::menu_clips::program::{self, Program};
use scryer_transcode_optical::reader::dvdcss;
use scryer_transcode_optical::reader::freemkv::MAX_OWN_KEY_FILES;
use tokio_util::sync::CancellationToken;

pub const USAGE: &str =
    "usage: scryer-transcode-worker --state DIR --scratch DIR [--ffmpeg PATH] [--enrol-file FILE|-] [--core URL|HOST:PORT] [--core-any-certificate]
  [--name NAME] [--scratch-label LABEL] [--scratch-floor-gib N] [--cache-mib N] [--hardware-only] [--no-nice]
  [--log-level error|warn|info|debug|trace] [--log-file NAME] [--image] [--config FILE] [--control-stdio]
  [--optical|--no-optical] [--optical-drive DEVICE] ... [--keydb PATH] ... [--makemkv PATH] [--no-makemkv]
  [--makemkv-registered] [--makemkv-key-file FILE|-] [--optical-keep-menu DIR]
  --config reads the settings from a TOML file; a flag wins over it, and it may hold --state and --scratch
  --core-any-certificate connects over https though this system does not trust the certificate of Scryer's web address,
    such as a self-signed one; it is kept until the worker enrols again
  --log-file writes the log to that file in the state folder's logs folder instead of to standard error
  --optical reads discs, --no-optical does not; with neither, discs are read if a drive is found at the start
  --keydb adds a key file of yours to the one shipped with the worker; your entry for a disc wins
  --makemkv-registered is for macOS only: elsewhere the worker finds MakeMKV's registration itself
  --control-stdio is for a program that starts and runs the worker: it speaks to it on standard input and output
  --optical-keep-menu is a development aid: the files fetched for a disc's menu are also copied to a new folder in DIR
  environment: SCRYER_TRANSCODE_MAKEMKV_KEY, the MakeMKV registration key (or --makemkv-key-file)
  scryer-transcode-worker --link-stdio --core-fingerprint FP --scratch DIR [--state DIR] [--ffmpeg PATH] [...]
  scryer-transcode-worker --version";

/// `--optical-fake-damage PATH=BYTES`: a disc path of the synthetic disc and
/// how many of its leading bytes the fake reader cannot read.
#[cfg(any(test, feature = "optical-fake"))]
fn fake_damage_of(text: &str) -> Result<(String, u64), ConfigError> {
    let wrong = ConfigError::OutOfRange { origin: Origin::Flag(Flag::OpticalFakeDamage), takes: crate::config_error::Takes::FakeDamage };
    match text.rsplit_once('=').map(|(path, bytes)| (path, bytes.parse::<u64>())) {
        Some((path, Ok(bytes))) if bytes > 0 && !path.is_empty() => Ok((path.to_string(), bytes)),
        _ => Err(wrong),
    }
}

/// The synthetic drive's readers for the manual test switches, or none for
/// its default reader.
///
/// `--optical-fake-damage` alone: one FreeMKV reader that reports those
/// bytes unreadable. `--optical-fake-makemkv`: a disc FreeMKV has no key
/// for, read by a reader that behaves as MakeMKV does: file names in lower
/// case, every file delivered when the copy ends, and no word on how much
/// of a file it could not read, so the read ends unreadable.
#[cfg(any(test, feature = "optical-fake"))]
fn fake_readers(makemkv: bool, damage: Vec<(String, u64)>) -> Option<Vec<crate::config::FakeReader>> {
    use crate::config::{FakeFaults, FakeReader};
    use scryer_transcode_command::ReaderKind;
    use scryer_transcode_link::messages::PassEnd;
    if !makemkv && damage.is_empty() {
        return None;
    }
    let damaged = damage.into_iter().collect();
    let mut free = FakeReader::new(ReaderKind::FreeMkv);
    if !makemkv {
        free.faults.damaged = damaged;
        return Some(vec![free]);
    }
    free.faults.refuse = Some(PassEnd::PassReaderKeysMissing);
    let mut make = FakeReader::new(ReaderKind::MakeMkv);
    make.faults = FakeFaults { damaged, unknown_damage: true, no_file_events: true, lower_case: true, ..FakeFaults::default() };
    Some(vec![free, make])
}

/// The state folder of a `--link-stdio` worker given no `--state`, inside
/// its scratch folder.
const STDIO_STATE_DIR: &str = "scryer-transcode-state";
/// How long the runtime waits for its blocking threads at exit: a read of
/// standard input that never returns does not hold the process.
const RUNTIME_EXIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Longest wait for the local log lines at exit.
const LOCAL_FLUSH: std::time::Duration = std::time::Duration::from_secs(5);
/// Largest enrolment file read.
const MAX_ENROL_FILE: u64 = 4096;
/// The environment variable holding the operator's MakeMKV registration
/// key, the twin of `--makemkv-key-file`.
pub const MAKEMKV_KEY_ENV: &str = "SCRYER_TRANSCODE_MAKEMKV_KEY";
/// Largest MakeMKV key file read: the key and white space around it.
const MAX_MAKEMKV_KEY_FILE: u64 = 4096;

/// How the worker reaches the core.
#[derive(Debug, PartialEq)]
enum Mode {
    /// It dials the core's address.
    Dial,
    /// The link is on standard input and output; the core has this
    /// fingerprint.
    Stdio { core: String },
}

/// The value after `flag`, as the OS gives it.
fn path_after(flag: Flag, it: &mut std::vec::IntoIter<OsString>) -> Result<PathBuf, ConfigError> {
    it.next().map(PathBuf::from).ok_or(ConfigError::FlagValueMissing(flag))
}

/// The value after `flag`, which is text.
fn text_after(flag: Flag, it: &mut std::vec::IntoIter<OsString>) -> Result<String, ConfigError> {
    it.next().ok_or(ConfigError::FlagValueMissing(flag))?.into_string().map_err(|_| ConfigError::FlagNotText(flag))
}

/// ffmpeg's path as it holds in any folder: some of its runs start in a
/// folder of their own. A relative path into a folder is counted from where
/// the worker started, links in it left as they are; a bare name is looked
/// up in `PATH` and stays one. Only a worker whose own folder is gone cannot
/// fix the path; it stays as given and ffmpeg is reported as not found.
fn wherever_run(ffmpeg: PathBuf) -> PathBuf {
    let in_a_folder = ffmpeg.parent().is_some_and(|folder| !folder.as_os_str().is_empty());
    if !in_a_folder || ffmpeg.is_absolute() {
        return ffmpeg;
    }
    std::path::absolute(&ffmpeg).unwrap_or(ffmpeg)
}

/// The refusal of argument `at`. Only what looks like a flag is shown, and
/// of `--flag=value` only the flag: anything else may be a secret.
fn unknown_flag(at: usize, arg: &str) -> ConfigError {
    let name = arg.starts_with("--").then(|| arg.split('=').next().unwrap_or_default().to_string());
    ConfigError::UnknownFlag { at, name }
}

/// The configuration, whether ffmpeg is still to be found (none given; its
/// path is empty until then), and how the core is reached. `None` for
/// `--version`. Paths are taken as the OS gives them; every other argument
/// and value is text. `env_key` is [`MAKEMKV_KEY_ENV`] as the process was
/// given it. Reads the files the arguments name, the configuration file
/// first and the secrets last.
fn parse(args: Vec<OsString>, env_key: Option<OsString>) -> Result<Option<(WorkerConfig, bool, Mode)>, ConfigError> {
    let given = args.len();
    let mut it = args.into_iter();
    let mut flags = Settings::default();
    let mut config = None;
    let mut core_certificate = CoreCertificate::Trusted;
    let (mut core, mut enrol_file, mut image, mut keep_menu) = (None, None, false, None);
    let (mut stdio, mut core_fingerprint, mut control) = (false, None, false);
    let mut key_file: Option<String> = None;
    #[cfg(any(test, feature = "optical-fake"))]
    let (mut fake, mut fake_makemkv, mut fake_damage) = (None, false, Vec::new());
    while let Some(arg) = it.next() {
        let at = given - it.len();
        let arg = arg.into_string().map_err(|_| ConfigError::UnknownFlag { at, name: None })?;
        let flag = Flag::of(&arg).ok_or_else(|| unknown_flag(at, &arg))?;
        let origin = Origin::Flag(flag);
        match flag {
            Flag::Version => return Ok(None),
            Flag::Config => config = Some(path_after(flag, &mut it)?),
            Flag::State => flags.state = Some(path_after(flag, &mut it)?),
            Flag::Scratch => flags.scratch = Some(path_after(flag, &mut it)?),
            Flag::ScratchLabel => flags.scratch_label = Some(config_file::short_name(&text_after(flag, &mut it)?, origin)?),
            Flag::ScratchFloorGib => flags.scratch_floor_bytes = Some(config_file::floor_bytes(text_after(flag, &mut it)?.parse().ok(), origin)?),
            Flag::CacheMib => flags.cache_units = Some(config_file::cache_units(text_after(flag, &mut it)?.parse().ok(), origin)?),
            Flag::Ffmpeg => flags.ffmpeg = Some(path_after(flag, &mut it)?),
            Flag::EnrolFile => enrol_file = Some(text_after(flag, &mut it)?),
            Flag::Core => core = Some(text_after(flag, &mut it)?.parse().map_err(|_| ConfigError::OutOfRange { origin, takes: Takes::CoreAddress })?),
            Flag::CoreAnyCertificate => core_certificate = CoreCertificate::Any,
            Flag::Name => flags.name = Some(config_file::short_name(&text_after(flag, &mut it)?, origin)?),
            Flag::HardwareOnly => flags.hardware_only = Some(true),
            Flag::NoNice => flags.nice = Some(false),
            Flag::LogLevel => flags.log_level = Some(config_file::log_level(&text_after(flag, &mut it)?, origin)?),
            Flag::LogFile => flags.log_file = Some(config_file::file_name(&text_after(flag, &mut it)?, origin)?),
            Flag::Image => image = true,
            Flag::LinkStdio => stdio = true,
            Flag::ControlStdio => control = true,
            Flag::CoreFingerprint => core_fingerprint = Some(text_after(flag, &mut it)?),
            Flag::Optical => flags.optical = Some(true),
            Flag::NoOptical => flags.optical = Some(false),
            Flag::OpticalDrive => flags.drives.get_or_insert_default().push(path_after(flag, &mut it)?),
            Flag::Keydb => {
                let files = flags.key_files.get_or_insert_default();
                // The FreeMKV helper takes so many in all, Scryer's included.
                if files.len() == MAX_OWN_KEY_FILES {
                    return Err(ConfigError::TooMany { origin, most: MAX_OWN_KEY_FILES });
                }
                files.push(path_after(flag, &mut it)?);
            }
            Flag::Makemkv => flags.makemkv = Some(path_after(flag, &mut it)?),
            Flag::MakemkvRegistered => flags.makemkv_registered = Some(true),
            Flag::NoMakemkv => flags.use_makemkv = Some(false),
            Flag::MakemkvKeyFile => key_file = Some(text_after(flag, &mut it)?),
            Flag::OpticalKeepMenu => keep_menu = Some(path_after(flag, &mut it)?),
            #[cfg(any(test, feature = "optical-fake"))]
            Flag::OpticalFake => fake = Some(path_after(flag, &mut it)?),
            #[cfg(any(test, feature = "optical-fake"))]
            Flag::OpticalFakeMakemkv => fake_makemkv = true,
            #[cfg(any(test, feature = "optical-fake"))]
            Flag::OpticalFakeDamage => fake_damage.push(fake_damage_of(&text_after(flag, &mut it)?)?),
        }
    }
    let refused = |c| Err(ConfigError::Conflict(c));
    if control {
        if stdio {
            return refused(Conflict::ControlWithLinkStdio);
        }
        for (flag, file) in [(Flag::EnrolFile, &enrol_file), (Flag::MakemkvKeyFile, &key_file)] {
            if file.as_deref() == Some("-") {
                return refused(Conflict::ControlStdinTaken(flag));
            }
        }
    }
    let mode = match (stdio, core_fingerprint) {
        (true, _) if config.is_some() => return refused(Conflict::StdioWithConfig),
        (true, Some(fingerprint)) if !fingerprint.trim().is_empty() => {
            if enrol_file.is_some() || core.is_some() || !core_certificate.is_trusted() {
                return refused(Conflict::StdioWithEnrolment);
            }
            Mode::Stdio { core: fingerprint.trim().to_string() }
        }
        (true, _) => return refused(Conflict::StdioWithoutFingerprint),
        (false, Some(_)) => return refused(Conflict::FingerprintWithoutStdio),
        (false, None) => Mode::Dial,
    };
    let control = control.then(|| ControlConfig { config_file: config.clone(), flags: flags.clone() });
    let s = match config {
        Some(file) => flags.over(config_file::read(&file)?),
        None => flags,
    };
    // Read once the mode is known: a stdio worker's standard input is the link.
    let mut makemkv_key = None;
    if let Some(file) = key_file {
        if file == "-" && matches!(mode, Mode::Stdio { .. }) {
            return refused(Conflict::StdioKeyFromStdin);
        }
        makemkv_key = Some(read_makemkv_key(&file)?);
    }
    let state = match (s.state, &s.scratch, &mode) {
        (Some(state), _, _) => Some(state),
        (None, Some(scratch), Mode::Stdio { .. }) => Some(scratch.join(STDIO_STATE_DIR)),
        (None, _, _) => None,
    };
    let (Some(state), Some(scratch)) = (state, s.scratch) else { return Err(ConfigError::FolderMissing) };
    // The variable's text is zeroed once read ([`MakeMkvKey::take`]),
    // taken or not. Text that is not UTF-8 is no key and is dropped as is.
    match env_key.map(OsString::into_string) {
        Some(text) if makemkv_key.is_some() => {
            drop(text.map(MakeMkvKey::take));
            return refused(Conflict::KeyGivenTwice);
        }
        // An empty variable, as a compose file leaves an unset one, is none.
        Some(Ok(text)) if text.is_empty() => {}
        Some(Ok(text)) => makemkv_key = Some(MakeMkvKey::take(text).ok_or(ConfigError::KeyInvalid(KeySource::Environment))?),
        Some(Err(_)) => return Err(ConfigError::KeyInvalid(KeySource::Environment)),
        None => {}
    }
    let search = s.ffmpeg.is_none();
    let mut cfg = WorkerConfig::new(state, scratch, s.ffmpeg.map(wherever_run).unwrap_or_default());
    if image {
        cfg = cfg.image();
    }
    cfg.optical = OpticalConfig {
        reading: DiscReading::of(s.optical),
        drives: s.drives.unwrap_or_default(),
        keydb: s.key_files.unwrap_or_default(),
        makemkv: s.makemkv,
        no_makemkv: s.use_makemkv == Some(false),
        makemkv_registered: s.makemkv_registered.unwrap_or(false),
        makemkv_key,
        keep_menu,
        ..OpticalConfig::default()
    };
    #[cfg(any(test, feature = "optical-fake"))]
    {
        cfg.optical.fake = fake;
        cfg.optical.fake_readers = fake_readers(fake_makemkv, fake_damage);
    }
    cfg.core = core;
    cfg.core_certificate = core_certificate;
    cfg.name = s.name;
    cfg.scratch_label = s.scratch_label;
    cfg.scratch_floor_bytes = s.scratch_floor_bytes.unwrap_or(cfg.scratch_floor_bytes);
    cfg.cache_units = s.cache_units.unwrap_or(cfg.cache_units);
    cfg.hardware_only = s.hardware_only.unwrap_or(cfg.hardware_only);
    cfg.nice = s.nice.unwrap_or(cfg.nice);
    cfg.local_log_level = s.log_level.unwrap_or(cfg.local_log_level);
    cfg.log_file = s.log_file;
    cfg.control = control;
    cfg.enrol = enrol_file.map(|f| read_enrolment(&f)).transpose()?;
    Ok(Some((cfg, search, mode)))
}

/// The MakeMKV key in the file at `path`, or on standard input for `-`.
fn read_makemkv_key(path: &str) -> Result<MakeMkvKey, ConfigError> {
    let r = if path == "-" {
        MakeMkvKey::read(std::io::stdin(), MAX_MAKEMKV_KEY_FILE)
    } else {
        std::fs::File::open(path).and_then(|f| MakeMkvKey::read(f, MAX_MAKEMKV_KEY_FILE))
    };
    r.map_err(|e| ConfigError::SecretUnreadable { secret: Secret::MakemkvKey, kind: e.kind() })?.ok_or(ConfigError::KeyInvalid(KeySource::File))
}

fn read_enrolment(path: &str) -> Result<String, ConfigError> {
    use std::io::Read;
    let mut s = String::new();
    let r = if path == "-" {
        std::io::stdin().take(MAX_ENROL_FILE).read_to_string(&mut s)
    } else {
        std::fs::File::open(path).and_then(|f| f.take(MAX_ENROL_FILE).read_to_string(&mut s))
    };
    r.map_err(|e| ConfigError::SecretUnreadable { secret: Secret::Enrolment, kind: e.kind() })?;
    Ok(s.trim().to_string())
}

/// Run the worker with `args`, the arguments after the program's name, on a
/// runtime of its own, and return how it ended: `0`, or a code from
/// [`scryer_transcode_link::exit`]. Blocks until the worker ends; call it
/// from a process's `main`, never from inside an async runtime.
///
/// Where the worker is its own MakeMKV helper ([`Program::Worker`]) and the
/// first argument is one of the helper's ([`program::main`]), this process is
/// not a worker but the helper one started, and ends with the fetch it was
/// given. So it is on every system where the first argument is that of the
/// reader of DVDs ([`dvdcss::SUBCOMMAND`]), which is always this executable.
pub fn run(args: impl IntoIterator<Item = OsString>) -> ExitCode {
    let mut args = args.into_iter().peekable();
    if let Some(ended) = dvdcss::main(&mut args) {
        return ended;
    }
    if Program::HERE == Program::Worker
        && let Some(ended) = program::main(&mut args)
    {
        return ended;
    }
    // MAKEMKV_KEY_ENV stays in the process environment: removing it is
    // sound only while no other thread reads the environment, which a
    // program carrying the worker cannot promise, and would not erase the
    // bytes the process was started with. No child is given the worker's
    // environment.
    let (mut cfg, search, mode) = match parse(args.collect(), std::env::var_os(MAKEMKV_KEY_ENV)) {
        Ok(Some(c)) => c,
        Ok(None) => {
            println!("scryer-transcode-worker {} (link protocol {})", env!("CARGO_PKG_VERSION"), scryer_transcode_link::version::PROTOCOL_VERSION);
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("{}: {e}\n{USAGE}", e.code());
            return ExitCode::from(exit::USAGE);
        }
    };
    // Opened before anything is logged; a file that cannot be is said on
    // standard error, the one place left.
    let log = match cfg.log_file.as_deref().map(|name| LogFile::open(&cfg.state, name)) {
        None => Logger::stderr(cfg.local_log_level),
        Some(Ok(file)) => Logger::file(cfg.local_log_level, file),
        Some(Err(e)) => {
            eprintln!("could not open the log file in the state folder: {:?}", e.kind());
            return ExitCode::from(StartFailure::StateUnusable.exit_code());
        }
    };
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("could not start the runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let code = rt.block_on(async move {
        let shutdown = CancellationToken::new();
        cancel_on_signal(shutdown.clone());
        if search {
            let search = discover::discover().await;
            // Only Scryer's own places are searched.
            (cfg.ffmpeg, cfg.ffmpeg_source) = (search.path(), FfmpegSource::Bundled);
            match search.found() {
                Some(path) => log.info("worker::ffmpeg", format!("using {}", path.display())),
                None => log.warn("worker::ffmpeg", search.nothing_found()),
            }
        }
        let controlled = cfg.control.is_some();
        let ran = match Worker::new(cfg, log.clone(), shutdown.clone()).await {
            Ok(worker) => match &mode {
                Mode::Dial if controlled => match control_pipe::read_stdin() {
                    Ok(requests) => worker.run_controlled(requests, tokio::io::stdout()).await,
                    Err(e) => Err(e.into()),
                },
                Mode::Dial => worker.run().await,
                Mode::Stdio { core } => worker.run_on(tokio::io::join(tokio::io::stdin(), tokio::io::stdout()), core).await,
            },
            Err(e) => Err(e),
        };
        let code = match ran {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                log.error("worker", format!("{e:#}"));
                ExitCode::from(StartFailure::exit_code_of(&e))
            }
        };
        // The local log lines written before the process ends.
        let l = log.clone();
        let _ = tokio::task::spawn_blocking(move || l.flush_local(LOCAL_FLUSH)).await;
        code
    });
    rt.shutdown_timeout(RUNTIME_EXIT);
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_error::Takes;

    fn parse_(a: Vec<OsString>) -> Result<Option<(WorkerConfig, bool, Mode)>, ConfigError> {
        parse(a, None)
    }

    fn args(s: &str) -> Vec<OsString> {
        s.split_whitespace().map(OsString::from).collect()
    }

    #[test]
    fn a_controlled_worker_keeps_its_file_and_flags_and_shares_no_stream() {
        let (c, _, mode) = parse_(args("--state s --scratch t --control-stdio")).unwrap().unwrap();
        assert_eq!(mode, Mode::Dial);
        let control = c.control.unwrap();
        assert_eq!((control.config_file, control.flags.state), (None, Some(PathBuf::from("s"))));
        assert!(parse_(args("--state s --scratch t")).unwrap().unwrap().0.control.is_none());
        let (dir, _) = with_file("control", "version = 1\nname = 'box'\n[scratch]\npath = 't'\n");
        let file = dir.join("worker.toml");
        let mut given = args("--state s --control-stdio --config");
        given.push(file.clone().into_os_string());
        let (c, _, _) = parse_(given).unwrap().unwrap();
        let control = c.control.unwrap();
        assert_eq!((control.config_file, control.flags.name, c.name), (Some(file), None, Some("box".into())));
        let _ = std::fs::remove_dir_all(dir);

        for (with, conflict) in [
            ("--link-stdio --core-fingerprint ab", Conflict::ControlWithLinkStdio),
            ("--enrol-file -", Conflict::ControlStdinTaken(Flag::EnrolFile)),
            ("--makemkv-key-file -", Conflict::ControlStdinTaken(Flag::MakemkvKeyFile)),
        ] {
            let e = parse_(args(&format!("--state s --scratch t --control-stdio {with}"))).unwrap_err();
            assert_eq!(e, ConfigError::Conflict(conflict), "{with}");
        }
    }

    #[test]
    fn disc_reading_is_chosen_or_left_to_the_worker_and_accepts_multiple_devices() {
        let (c, _, _) = parse_(args("--state s --scratch t --optical-drive a")).unwrap().unwrap();
        assert_eq!(c.optical.reading, DiscReading::WhereADriveIs);
        for (flags, reading) in [("--no-optical", DiscReading::Off), ("--optical --no-optical", DiscReading::Off), ("--no-optical --optical", DiscReading::On)]
        {
            let (c, _, _) = parse_(args(&format!("--state s --scratch t {flags}"))).unwrap().unwrap();
            assert_eq!(c.optical.reading, reading, "{flags}");
        }
        let (c, _, _) = parse_(args("--state s --scratch t --optical --optical-drive a --optical-drive b")).unwrap().unwrap();
        assert_eq!(c.optical.reading, DiscReading::On);
        assert_eq!(c.optical.drives, [PathBuf::from("a"), PathBuf::from("b")]);
        assert!(parse_(args("--state s --scratch t --optical-drive")).is_err());
        assert!(c.optical.keydb.is_empty() && c.optical.makemkv.is_none() && !c.optical.makemkv_registered && !c.optical.no_makemkv);
        let (c, _, _) =
            parse_(args("--state s --scratch t --optical --keydb keys/keydb.cfg --keydb keys/more.cfg --makemkv bin/makemkvcon --makemkv-registered"))
                .unwrap()
                .unwrap();
        assert_eq!(c.optical.keydb, [PathBuf::from("keys/keydb.cfg"), PathBuf::from("keys/more.cfg")]);
        assert_eq!(c.optical.makemkv, Some(PathBuf::from("bin/makemkvcon")));
        assert!(c.optical.makemkv_registered);
        assert_eq!(c.optical.keep_menu, None);
        let (c, _, _) = parse_(args("--state s --scratch t --optical --optical-keep-menu kept")).unwrap().unwrap();
        assert_eq!(c.optical.keep_menu, Some(PathBuf::from("kept")));
        for missing in ["--keydb", "--makemkv", "--optical-keep-menu"] {
            assert!(parse_(args(&format!("--state s --scratch t --optical {missing}"))).is_err(), "{missing}");
        }
        // Room is kept for every key file Scryer may hand.
        let keys = |n: usize| (0..n).map(|i| format!(" --keydb k{i}.cfg")).collect::<String>();
        let (c, _, _) = parse_(args(&format!("--state s --scratch t --optical{}", keys(MAX_OWN_KEY_FILES)))).unwrap().unwrap();
        assert_eq!(c.optical.keydb.len(), MAX_OWN_KEY_FILES);
        assert_eq!(
            parse_(args(&format!("--state s --scratch t --optical{}", keys(MAX_OWN_KEY_FILES + 1)))).err(),
            Some(ConfigError::TooMany { origin: Origin::Flag(Flag::Keydb), most: MAX_OWN_KEY_FILES })
        );
        let (c, _, _) = parse_(args("--state s --scratch t --optical-fake fixture")).unwrap().unwrap();
        assert_eq!(c.optical.reading, DiscReading::WhereADriveIs);
        assert_eq!(c.optical.fake, Some(PathBuf::from("fixture")));
        assert!(c.optical.fake_readers.is_none());
    }

    #[test]
    fn the_fake_drive_switches_choose_its_readers() {
        use scryer_transcode_command::ReaderKind;
        use scryer_transcode_link::messages::PassEnd;
        let fake = "--state s --scratch t --optical-fake fixture";
        let (c, _, _) = parse_(args(&format!("{fake} --optical-fake-damage BDMV/STREAM/00001.m2ts=4096"))).unwrap().unwrap();
        let readers = c.optical.fake_readers.unwrap();
        assert_eq!(readers.iter().map(|r| r.kind).collect::<Vec<_>>(), [ReaderKind::FreeMkv]);
        assert_eq!(readers[0].faults.damaged.get("BDMV/STREAM/00001.m2ts"), Some(&4096));
        assert!(!readers[0].faults.unknown_damage);

        let (c, _, _) = parse_(args(&format!("{fake} --optical-fake-makemkv"))).unwrap().unwrap();
        let readers = c.optical.fake_readers.unwrap();
        assert_eq!(readers.iter().map(|r| r.kind).collect::<Vec<_>>(), [ReaderKind::FreeMkv, ReaderKind::MakeMkv]);
        assert_eq!(readers[0].faults.refuse, Some(PassEnd::PassReaderKeysMissing));
        let make = &readers[1].faults;
        assert!(make.unknown_damage && make.no_file_events && make.lower_case && make.refuse.is_none());

        for wrong in ["a", "a=", "=4", "a=0", "a=x"] {
            assert!(parse_(args(&format!("{fake} --optical-fake-damage {wrong}"))).is_err(), "{wrong}");
        }
        assert!(parse_(args(&format!("{fake} --optical-fake-damage"))).is_err());
    }

    /// ffmpeg also runs in folders of the worker's own, so a path into a
    /// folder is fixed to where the worker started, from the flag and from
    /// the file alike. A bare name is still looked up in `PATH`.
    #[test]
    fn an_ffmpeg_in_a_folder_is_the_same_one_wherever_it_runs() {
        let here = std::env::current_dir().unwrap();
        let elsewhere = std::path::absolute("/opt/ff/ffmpeg").unwrap();
        for (given, run) in [
            ("./bin/ffmpeg", here.join("bin/ffmpeg")),
            ("bin/ffmpeg", here.join("bin/ffmpeg")),
            ("./ffmpeg", here.join("ffmpeg")),
            ("ffmpeg", PathBuf::from("ffmpeg")),
            (elsewhere.to_str().unwrap(), elsewhere.clone()),
        ] {
            let (c, search, _) = parse_(args(&format!("--state s --scratch t --ffmpeg {given}"))).unwrap().unwrap();
            assert_eq!((c.ffmpeg, search), (run.clone(), false), "--ffmpeg {given}");
            let (dir, from_file) = with_file("ffmpeg-path", &format!("version = 1\nstate = 's'\nffmpeg = '{given}'\n[scratch]\npath = 't'\n"));
            let (c, search, _) = parse_(from_file).unwrap().unwrap();
            assert_eq!((c.ffmpeg, search), (run, false), "ffmpeg = '{given}'");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn the_command_line_is_bounded() {
        let (c, search, mode) = parse_(args("--state s --scratch t --cache-mib 64 --hardware-only --image --name box-1")).unwrap().unwrap();
        assert_eq!(mode, Mode::Dial);
        assert!(search && c.ffmpeg.as_os_str().is_empty(), "no --ffmpeg: the worker looks for its own");
        assert_eq!(c.cache_units, 1024);
        assert!(c.hardware_only && c.launcher_image);
        assert_eq!(c.name.as_deref(), Some("box-1"));
        let (c, search, _) = parse_(args("--state s --scratch t --ffmpeg /opt/ff/ffmpeg")).unwrap().unwrap();
        assert!(!search, "an operator's path wins");
        assert_eq!((c.ffmpeg, c.ffmpeg_source), (std::path::absolute("/opt/ff/ffmpeg").unwrap(), FfmpegSource::Operator));
        assert!(parse_(args("--state s")).is_err());
        assert!(parse_(args("--state s --scratch t --cache-mib 0")).is_err());
        assert!(parse_(args("--state s --scratch t --name has/slash")).is_err());
        assert!(parse_(args("--state s --scratch t --enrol scryer-tx1")).is_err(), "the enrolment string is never an argument");
        assert!(parse_(args("--version")).unwrap().is_none());
    }

    #[test]
    fn the_core_is_a_web_address_or_a_host_and_port() {
        for (given, kept) in [("https://media.example/scryer/", "https://media.example/scryer"), ("nas:7975", "nas:7975")] {
            let (c, _, _) = parse_(args(&format!("--state s --scratch t --core {given}"))).unwrap().unwrap();
            assert_eq!(c.core.unwrap().to_string(), kept);
        }
        for bad in ["nas", "ftp://nas", "http://user@nas"] {
            let e = parse_(args(&format!("--state s --scratch t --core {bad}"))).unwrap_err();
            assert_eq!(e, ConfigError::OutOfRange { origin: Origin::Flag(Flag::Core), takes: Takes::CoreAddress }, "{bad}");
        }
    }

    /// On the command line, and after the image's own arguments.
    #[test]
    fn any_certificate_is_taken_only_with_its_flag() {
        for start in ["--state s --scratch t", "--image --state s --scratch t --core https://nas"] {
            let certificate = |more: &str| parse_(args(&format!("{start}{more}"))).unwrap().unwrap().0.core_certificate;
            assert_eq!(certificate(""), CoreCertificate::Trusted);
            assert_eq!(certificate(" --core-any-certificate"), CoreCertificate::Any);
        }
        let e = parse_(args("--link-stdio --core-fingerprint abc --scratch t --core-any-certificate")).unwrap_err();
        assert_eq!(e, ConfigError::Conflict(Conflict::StdioWithEnrolment));
    }

    #[test]
    fn a_stdio_worker_takes_the_core_fingerprint_and_keeps_its_state_in_the_scratch() {
        let (c, _, mode) = parse_(args("--link-stdio --core-fingerprint abc --scratch /srv/scratch")).unwrap().unwrap();
        assert_eq!(mode, Mode::Stdio { core: "abc".into() });
        assert_eq!(c.state, PathBuf::from("/srv/scratch").join(STDIO_STATE_DIR));
        let (c, _, _) = parse_(args("--link-stdio --core-fingerprint abc --scratch t --state s")).unwrap().unwrap();
        assert_eq!(c.state, PathBuf::from("s"));
        assert!(parse_(args("--link-stdio --scratch t")).is_err(), "no core fingerprint");
        assert!(parse_(args("--link-stdio --core-fingerprint abc --scratch t --core h:1")).is_err());
        assert!(parse_(args("--core-fingerprint abc --state s --scratch t")).is_err());
    }

    #[test]
    fn a_stdio_worker_takes_the_choice_of_disc_reading_too() {
        let (c, _, mode) = parse_(args("--link-stdio --core-fingerprint abc --scratch t")).unwrap().unwrap();
        assert_eq!(mode, Mode::Stdio { core: "abc".into() });
        assert_eq!(c.optical.reading, DiscReading::WhereADriveIs);
        let (c, _, _) = parse_(args("--link-stdio --core-fingerprint abc --scratch t --no-optical")).unwrap().unwrap();
        assert_eq!(c.optical.reading, DiscReading::Off);
        let (c, _, mode) = parse_(args("--link-stdio --core-fingerprint abc --scratch t --optical")).unwrap().unwrap();
        assert_eq!(mode, Mode::Stdio { core: "abc".into() });
        assert_eq!(c.optical.reading, DiscReading::On);
        assert!(c.optical.drives.is_empty() && c.optical.keydb.is_empty() && c.optical.makemkv.is_none());
    }

    #[test]
    fn the_makemkv_key_comes_from_the_environment_or_a_file_and_is_checked() {
        const KEY: &str = "T-synthetic-fixture-key";
        let dir = crate::testutil::temp("cli-makemkv-key");
        let file = dir.join("makemkv.key");
        std::fs::write(&file, format!("{KEY}\n")).unwrap();
        let base = "--state s --scratch t --optical";
        let (c, _, _) = parse_(args(base)).unwrap().unwrap();
        assert!(c.optical.makemkv_key.is_none());
        let (c, _, _) = parse(args(base), Some(KEY.into())).unwrap().unwrap();
        assert_eq!(c.optical.makemkv_key.unwrap().expose(), KEY);
        let (c, _, _) = parse(args(base), Some("".into())).unwrap().unwrap();
        assert!(c.optical.makemkv_key.is_none(), "an empty variable is none");
        let mut a = args(&format!("{base} --makemkv-key-file"));
        a.push(file.clone().into());
        let (c, _, _) = parse(a.clone(), None).unwrap().unwrap();
        assert_eq!(c.optical.makemkv_key.unwrap().expose(), KEY);
        assert!(parse(a, Some(KEY.into())).is_err(), "given twice");
        // A key out of bounds is refused, and the refusal does not quote it.
        let bad = "T-synthetic fixture";
        let e = parse(args(base), Some(bad.into())).unwrap_err();
        assert_eq!(e, ConfigError::KeyInvalid(KeySource::Environment));
        let e = e.to_string();
        assert!(e.contains(MAKEMKV_KEY_ENV) && !e.contains("synthetic"), "{e}");
        std::fs::write(&file, "T-synthetic\"fixture").unwrap();
        let mut a = args(&format!("{base} --makemkv-key-file"));
        a.push(file.clone().into());
        let e = parse(a, None).unwrap_err();
        assert_eq!(e, ConfigError::KeyInvalid(KeySource::File));
        let e = e.to_string();
        assert!(e.contains("--makemkv-key-file") && !e.contains("synthetic"), "{e}");
        std::fs::write(&file, "T".repeat(MAX_MAKEMKV_KEY_FILE as usize + 10)).unwrap();
        let mut a = args(&format!("{base} --makemkv-key-file"));
        a.push(file.clone().into());
        assert!(parse(a, None).is_err(), "an oversized file");
        // A key past the limit is refused, never cut to the part before it.
        let at = MAX_MAKEMKV_KEY_FILE as usize - KEY.len();
        std::fs::write(&file, format!("{}{KEY}", " ".repeat(at))).unwrap();
        let mut a = args(&format!("{base} --makemkv-key-file"));
        a.push(file.clone().into());
        assert_eq!(parse(a, None).unwrap().unwrap().0.optical.makemkv_key.unwrap().expose(), KEY, "a key that ends at the limit");
        std::fs::write(&file, format!("{}{KEY}", " ".repeat(at + 4))).unwrap();
        let mut a = args(&format!("{base} --makemkv-key-file"));
        a.push(file.into());
        let e = parse(a, None).unwrap_err();
        assert_eq!(e, ConfigError::SecretUnreadable { secret: Secret::MakemkvKey, kind: std::io::ErrorKind::FileTooLarge });
        assert!(parse_(args(&format!("{base} --makemkv-key {KEY}"))).is_err(), "the key is never an argument");
        // A stdio worker's standard input is the link: refused before any read.
        let e = parse_(args("--link-stdio --core-fingerprint abc --scratch t --optical --makemkv-key-file -")).unwrap_err();
        assert_eq!(e, ConfigError::Conflict(Conflict::StdioKeyFromStdin));
        assert!(parse_(args(&format!("{base} --makemkv-key-file"))).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A folder with a configuration file holding `text`, and the arguments
    /// that name it.
    fn with_file(tag: &str, text: &str) -> (PathBuf, Vec<OsString>) {
        let dir = crate::testutil::temp(tag);
        let file = dir.join("worker.toml");
        std::fs::write(&file, text).unwrap();
        (dir, vec!["--config".into(), file.into()])
    }

    /// Every key gives what its flag gives, and is not the default.
    #[test]
    fn every_key_of_the_file_is_its_flag() {
        for (flag, key) in [
            ("--name box-1", "name = 'box-1'"),
            ("--state elsewhere", "state = 'elsewhere'"),
            ("--scratch elsewhere", "scratch.path = 'elsewhere'"),
            ("--scratch-label fast", "scratch.label = 'fast'"),
            ("--scratch-floor-gib 7", "scratch.floor_gib = 7"),
            ("--cache-mib 64", "cache_mib = 64"),
            ("--ffmpeg /opt/ff/ffmpeg", "ffmpeg = '/opt/ff/ffmpeg'"),
            ("--hardware-only", "hardware_only = true"),
            ("--no-nice", "nice = false"),
            ("--log-level error", "log_level = 'error'"),
            ("--log-level warn", "log_level = 'warn'"),
            ("--log-level debug", "log_level = 'debug'"),
            ("--log-level trace", "log_level = 'trace'"),
            ("--log-file worker.log", "log_file = 'worker.log'"),
            ("--optical", "optical.enabled = true"),
            ("--no-optical", "optical.enabled = false"),
            ("--optical-drive a --optical-drive b", "optical.drives = ['a', 'b']"),
            ("--keydb a.cfg --keydb b.cfg", "optical.key_files = ['a.cfg', 'b.cfg']"),
            ("--makemkv bin/makemkvcon", "optical.makemkv = 'bin/makemkvcon'"),
            ("--makemkv-registered", "optical.makemkv_registered = true"),
            ("--no-makemkv", "optical.use_makemkv = false"),
        ] {
            // The two required folders, unless they are what is tested.
            let folders = |skip: &str| ["--state s", "--scratch t"].into_iter().filter(|f| f.split(' ').next() != Some(skip)).collect::<Vec<_>>().join(" ");
            let base = folders(flag.split(' ').next().unwrap());
            let by_flag = parse_(args(&format!("{base} {flag}"))).unwrap().unwrap();
            let (dir, mut a) = with_file("cli-config-key", &format!("version = 1\n{key}\n"));
            a.extend(args(&base));
            let by_file = parse_(a).unwrap().unwrap();
            assert_eq!(format!("{by_file:?}"), format!("{by_flag:?}"), "{flag}");
            let default = parse_(args("--state s --scratch t")).unwrap().unwrap();
            assert_ne!(format!("{by_file:?}"), format!("{default:?}"), "{flag}");
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_flag_wins_over_the_file_and_the_file_over_the_default() {
        let text = "version = 1
name = 'from-file'
cache_mib = 32
state = 's'
log_level = 'debug'
[scratch]
path = 't'
label = 'kept'
[optical]
drives = ['a', 'b']
key_files = ['a.cfg', 'b.cfg']
";
        let (dir, mut a) = with_file("cli-config-order", text);
        let (c, search, mode) = parse_(a.clone()).unwrap().unwrap();
        assert!(search && mode == Mode::Dial, "the file alone starts a worker");
        assert_eq!((c.state, c.scratch), (PathBuf::from("s"), PathBuf::from("t")));
        assert_eq!((c.name.as_deref(), c.cache_units), (Some("from-file"), 512));
        assert!(c.nice && c.optical.reading == DiscReading::WhereADriveIs, "what the file does not say is the default");
        // Wherever on the line the file is named.
        a.splice(0..0, args("--name by-flag --optical-drive c"));
        a.extend(args("--cache-mib 1 --keydb c.cfg --scratch u"));
        let (c, _, _) = parse_(a).unwrap().unwrap();
        assert_eq!((c.name.as_deref(), c.cache_units, c.scratch), (Some("by-flag"), 16, PathBuf::from("u")));
        assert_eq!(c.optical.drives, [PathBuf::from("c")], "a repeated flag replaces the list");
        assert_eq!(c.optical.keydb, [PathBuf::from("c.cfg")]);
        assert_eq!((c.scratch_label.as_deref(), c.local_log_level), (Some("kept"), scryer_transcode_link::log::Level::Debug));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A file written when disc reading was off unless switched on, and
    /// MakeMKV's registration was stated by hand: what it says is kept.
    #[test]
    fn an_older_file_keeps_what_it_says() {
        for (enabled, reading) in [(true, DiscReading::On), (false, DiscReading::Off)] {
            for registered in [true, false] {
                let text = format!("version = 1\nstate = 's'\nscratch.path = 't'\n[optical]\nenabled = {enabled}\nmakemkv_registered = {registered}\n");
                let (dir, a) = with_file("cli-config-older", &text);
                let (c, _, _) = parse_(a).unwrap().unwrap();
                assert_eq!((c.optical.reading, c.optical.makemkv_registered, c.optical.no_makemkv), (reading, registered, false));
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[test]
    fn a_stdio_worker_reads_no_configuration_file() {
        // Refused before the file is looked at: there is none.
        let e = parse_(args("--link-stdio --core-fingerprint abc --scratch t --config nowhere.toml")).unwrap_err();
        assert_eq!(e, ConfigError::Conflict(Conflict::StdioWithConfig));
        assert_eq!(parse_(args("--config nowhere-synthetic.toml")).unwrap_err(), ConfigError::Unreadable(std::io::ErrorKind::NotFound));
        assert_eq!(parse_(args("--config")).unwrap_err(), ConfigError::FlagValueMissing(Flag::Config));
        let (dir, a) = with_file("cli-config-empty", "version = 1\n");
        assert_eq!(parse_(a).unwrap_err(), ConfigError::FolderMissing);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_refused_argument_is_typed_and_quotes_no_value() {
        let base = "--state s --scratch t";
        let refused = |more: &str| parse_(args(&format!("{base} {more}"))).unwrap_err();
        assert_eq!(refused("--nmae"), ConfigError::UnknownFlag { at: 5, name: Some("--nmae".into()) });
        assert_eq!(refused("--makemkv-key=synthetic"), ConfigError::UnknownFlag { at: 5, name: Some("--makemkv-key".into()) });
        assert_eq!(refused("--optical synthetic"), ConfigError::UnknownFlag { at: 6, name: None });
        let e = refused("--name synthetic/value");
        assert_eq!(e, ConfigError::OutOfRange { origin: Origin::Flag(Flag::Name), takes: Takes::ShortName });
        assert!(!format!("{e} {e:?}").contains("synthetic"));
        assert_eq!(refused("--cache-mib many"), ConfigError::OutOfRange { origin: Origin::Flag(Flag::CacheMib), takes: Takes::Whole(1, 65536) });
        assert_eq!(refused("--log-file ../x").code(), "WORKER_CONFIG_OUT_OF_RANGE");
        assert_eq!(parse_(args("--state s")).unwrap_err(), ConfigError::FolderMissing);
        assert_eq!(parse_(args("--link-stdio --scratch t")).unwrap_err(), ConfigError::Conflict(Conflict::StdioWithoutFingerprint));
    }

    #[cfg(unix)]
    #[test]
    fn paths_need_not_be_text() {
        use std::os::unix::ffi::OsStringExt;
        let odd = OsString::from_vec(b"/srv/scr\xffatch".to_vec());
        let mut a = args("--link-stdio --core-fingerprint abc --scratch");
        a.push(odd.clone());
        let (c, _, _) = parse_(a).unwrap().unwrap();
        assert_eq!(c.scratch, PathBuf::from(&odd));
        let mut a = args("--state s --scratch t --name");
        a.push(odd);
        assert!(parse_(a).is_err(), "a name is text");
    }
}
