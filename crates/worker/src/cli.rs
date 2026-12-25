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
//! The operator's MakeMKV registration key is a secret too, never an
//! argument: it is read from the environment ([`MAKEMKV_KEY_ENV`], for a
//! container's compose file) or from a file (`--makemkv-key-file FILE|-`;
//! not `-` with `--link-stdio`, whose standard input is the link), and
//! checked ([`MakeMkvKey`]) before anything else starts. It wins over a
//! key Scryer hands. No child process is given the worker's environment.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use crate::config::{OpticalConfig, WorkerConfig};
use crate::discover;
use crate::logging::Logger;
use crate::worker::{StartFailure, Worker, cancel_on_signal};
use scryer_transcode_link::checkin::FfmpegSource;
use scryer_transcode_link::exit;
use scryer_transcode_link::keys::{MAX_MAKEMKV_KEY, MIN_MAKEMKV_KEY, MakeMkvKey};
use scryer_transcode_link::log::Level;
use scryer_transcode_optical::menu_clips::helper;
use scryer_transcode_optical::reader::freemkv::MAX_OWN_KEY_FILES;
use tokio_util::sync::CancellationToken;

pub const USAGE: &str = "usage: scryer-transcode-worker --state DIR --scratch DIR [--ffmpeg PATH] [--enrol-file FILE|-] [--core HOST:PORT]
  [--name NAME] [--scratch-label LABEL] [--scratch-floor-gib N] [--cache-mib N] [--hardware-only] [--no-nice]
  [--log-level error|warn|info|debug|trace] [--image]
  [--optical [--optical-drive DEVICE] ... [--keydb PATH] ... [--makemkv PATH] [--makemkv-registered]
    [--makemkv-key-file FILE|-] [--optical-keep-menu DIR]]
  --optical-keep-menu is a development aid: the files fetched for a disc's menu are also copied to a new folder in DIR
  environment: SCRYER_TRANSCODE_MAKEMKV_KEY, the MakeMKV registration key (or --makemkv-key-file)
  scryer-transcode-worker --link-stdio --core-fingerprint FP --scratch DIR [--state DIR] [--ffmpeg PATH] [...]
  scryer-transcode-worker --version";

/// `--optical-fake-damage PATH=BYTES`: a disc path of the synthetic disc and
/// how many of its leading bytes the fake reader cannot read.
#[cfg(any(test, feature = "optical-fake"))]
fn fake_damage_of(text: &str) -> Result<(String, u64), String> {
    let wrong = || "--optical-fake-damage takes DISC_PATH=BYTES, bytes from 1".to_string();
    let (path, bytes) = text.rsplit_once('=').ok_or_else(wrong)?;
    match bytes.parse::<u64>() {
        Ok(bytes) if bytes > 0 && !path.is_empty() => Ok((path.to_string(), bytes)),
        _ => Err(wrong()),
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

/// Largest RAM cap one job's cache may be given: 64 GiB.
const MAX_CACHE_MIB: u64 = 64 << 10;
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

/// The configuration, whether ffmpeg is still to be found (no `--ffmpeg`;
/// its path is empty until then), and how the core is reached.
/// Paths are taken as the OS gives them; every other argument and value is
/// text. `env_key` is [`MAKEMKV_KEY_ENV`] as the process was given it.
fn parse(args: Vec<OsString>, env_key: Option<OsString>) -> Result<Option<(WorkerConfig, bool, Mode)>, String> {
    let mut it = args.into_iter();
    let (mut state, mut scratch, mut ffmpeg) = (None, None, None);
    let mut optical = OpticalConfig::default();
    let (mut stdio, mut core_fingerprint) = (false, None);
    let mut key_file: Option<String> = None;
    #[cfg(any(test, feature = "optical-fake"))]
    let (mut fake_makemkv, mut fake_damage) = (false, Vec::new());
    let mut rest: Vec<(String, Option<String>)> = Vec::new();
    while let Some(a) = it.next() {
        let a = a.into_string().map_err(|a| format!("unknown argument {a:?}"))?;
        let path = |it: &mut std::vec::IntoIter<OsString>| it.next().map(PathBuf::from).ok_or_else(|| format!("{a} needs a value"));
        let value =
            |it: &mut std::vec::IntoIter<OsString>| it.next().ok_or_else(|| format!("{a} needs a value"))?.into_string().map_err(|_| format!("{a} takes text"));
        match a.as_str() {
            "--version" => return Ok(None),
            "--state" => state = Some(path(&mut it)?),
            "--scratch" => scratch = Some(path(&mut it)?),
            "--ffmpeg" => ffmpeg = Some(path(&mut it)?),
            "--optical" => optical.enabled = true,
            "--optical-drive" => optical.drives.push(path(&mut it)?),
            "--keydb" => {
                // The FreeMKV helper takes so many in all, Scryer's included.
                if optical.keydb.len() == MAX_OWN_KEY_FILES {
                    return Err(format!("--keydb is given at most {MAX_OWN_KEY_FILES} times"));
                }
                optical.keydb.push(path(&mut it)?);
            }
            "--makemkv" => optical.makemkv = Some(path(&mut it)?),
            "--makemkv-registered" => optical.makemkv_registered = true,
            "--makemkv-key-file" => key_file = Some(value(&mut it)?),
            "--optical-keep-menu" => optical.keep_menu = Some(path(&mut it)?),
            #[cfg(any(test, feature = "optical-fake"))]
            "--optical-fake" => optical.fake = Some(path(&mut it)?),
            #[cfg(any(test, feature = "optical-fake"))]
            "--optical-fake-makemkv" => fake_makemkv = true,
            #[cfg(any(test, feature = "optical-fake"))]
            "--optical-fake-damage" => fake_damage.push(fake_damage_of(&value(&mut it)?)?),
            "--link-stdio" => stdio = true,
            "--core-fingerprint" => core_fingerprint = Some(value(&mut it)?),
            "--hardware-only" | "--no-nice" | "--image" => rest.push((a, None)),
            "--enrol-file" | "--core" | "--name" | "--scratch-label" | "--scratch-floor-gib" | "--cache-mib" | "--log-level" => {
                let v = value(&mut it)?;
                rest.push((a, Some(v)));
            }
            _ => return Err(format!("unknown argument {a:?}")),
        }
    }
    #[cfg(any(test, feature = "optical-fake"))]
    {
        optical.fake_readers = fake_readers(fake_makemkv, fake_damage);
    }
    let mode = match (stdio, core_fingerprint) {
        (true, Some(core)) if !core.trim().is_empty() => {
            if rest.iter().any(|(k, _)| k == "--enrol-file" || k == "--core") {
                return Err("--link-stdio takes no --enrol-file or --core".into());
            }
            Mode::Stdio { core: core.trim().to_string() }
        }
        (true, _) => return Err("--link-stdio needs --core-fingerprint".into()),
        (false, Some(_)) => return Err("--core-fingerprint is for --link-stdio".into()),
        (false, None) => Mode::Dial,
    };
    // Read once the mode is known: a stdio worker's standard input is the link.
    if let Some(file) = key_file {
        if file == "-" && matches!(mode, Mode::Stdio { .. }) {
            return Err("--link-stdio takes no --makemkv-key-file -: standard input carries the link".into());
        }
        optical.makemkv_key = Some(read_makemkv_key(&file)?);
    }
    let state = match (state, &scratch, &mode) {
        (Some(state), _, _) => Some(state),
        (None, Some(scratch), Mode::Stdio { .. }) => Some(scratch.join(STDIO_STATE_DIR)),
        (None, _, _) => None,
    };
    let (Some(state), Some(scratch)) = (state, scratch) else { return Err("--state and --scratch are required".into()) };
    // The variable's text is zeroed once read ([`MakeMkvKey::take`]),
    // taken or not. Text that is not UTF-8 is no key and is dropped as is.
    match env_key.map(OsString::into_string) {
        Some(text) if optical.makemkv_key.is_some() => {
            drop(text.map(MakeMkvKey::take));
            return Err(format!("the MakeMKV key is given both in {MAKEMKV_KEY_ENV} and by --makemkv-key-file"));
        }
        // An empty variable, as a compose file leaves an unset one, is none.
        Some(Ok(text)) if text.is_empty() => {}
        Some(Ok(text)) => optical.makemkv_key = Some(MakeMkvKey::take(text).ok_or_else(|| not_a_key(MAKEMKV_KEY_ENV))?),
        Some(Err(_)) => return Err(not_a_key(MAKEMKV_KEY_ENV)),
        None => {}
    }
    let search = ffmpeg.is_none();
    let mut cfg = WorkerConfig::new(state, scratch, ffmpeg.unwrap_or_default());
    cfg.optical = optical;
    for (k, v) in rest {
        let v = v.unwrap_or_default();
        let num = |v: &str| v.parse::<u64>().map_err(|_| format!("{k} takes a whole number"));
        match k.as_str() {
            "--hardware-only" => cfg.hardware_only = true,
            "--no-nice" => cfg.nice = false,
            "--image" => cfg = cfg.image(),
            "--core" => cfg.core = Some(v),
            "--name" => cfg.name = Some(short_name(&v, "--name")?),
            "--scratch-label" => cfg.scratch_label = Some(short_name(&v, "--scratch-label")?),
            "--scratch-floor-gib" => cfg.scratch_floor_bytes = num(&v)?.checked_mul(1 << 30).ok_or("--scratch-floor-gib is too large")?,
            "--cache-mib" => {
                let mib = num(&v)?;
                if mib == 0 || mib > MAX_CACHE_MIB {
                    return Err(format!("--cache-mib takes 1 to {MAX_CACHE_MIB}"));
                }
                cfg.cache_units = (mib * 16) as usize;
            }
            "--log-level" => {
                cfg.local_log_level = match v.as_str() {
                    "error" => Level::Error,
                    "warn" => Level::Warn,
                    "info" => Level::Info,
                    "debug" => Level::Debug,
                    "trace" => Level::Trace,
                    _ => return Err("--log-level takes error, warn, info, debug or trace".into()),
                }
            }
            "--enrol-file" => cfg.enrol = Some(read_enrolment(&v)?),
            _ => unreachable!("listed above"),
        }
    }
    Ok(Some((cfg, search, mode)))
}

fn short_name(v: &str, what: &str) -> Result<String, String> {
    let ok = !v.is_empty() && v.len() <= 64 && v.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b));
    if ok { Ok(v.to_string()) } else { Err(format!("{what} takes up to 64 letters, digits, '.', '-' or '_'")) }
}

/// The refusal of a MakeMKV key out of bounds. Never quotes the value.
fn not_a_key(source: &str) -> String {
    format!("{source} does not hold a MakeMKV key: {MIN_MAKEMKV_KEY} to {MAX_MAKEMKV_KEY} letters, digits, '-', '_', '@', '.', '+', '/' or '='")
}

/// The MakeMKV key in the file at `path`, or on standard input for `-`.
fn read_makemkv_key(path: &str) -> Result<MakeMkvKey, String> {
    let r = if path == "-" {
        MakeMkvKey::read(std::io::stdin(), MAX_MAKEMKV_KEY_FILE)
    } else {
        std::fs::File::open(path).and_then(|f| MakeMkvKey::read(f, MAX_MAKEMKV_KEY_FILE))
    };
    r.map_err(|e| format!("could not read the MakeMKV key file: {:?}", e.kind()))?.ok_or_else(|| not_a_key("--makemkv-key-file"))
}

fn read_enrolment(path: &str) -> Result<String, String> {
    use std::io::Read;
    let mut s = String::new();
    let r = if path == "-" {
        std::io::stdin().take(MAX_ENROL_FILE).read_to_string(&mut s)
    } else {
        std::fs::File::open(path).and_then(|f| f.take(MAX_ENROL_FILE).read_to_string(&mut s))
    };
    r.map_err(|e| format!("could not read the enrolment string: {:?}", e.kind()))?;
    Ok(s.trim().to_string())
}

/// Run the worker with `args`, the arguments after the program's name, on a
/// runtime of its own, and return how it ended: `0`, or a code from
/// [`scryer_transcode_link::exit`]. Blocks until the worker ends; call it
/// from a process's `main`, never from inside an async runtime.
///
/// With [`helper::SUBCOMMAND`] as the first argument this process is not a
/// worker but the helper one started, and ends with the fetch it was given.
pub fn run(args: impl IntoIterator<Item = OsString>) -> ExitCode {
    let mut args = args.into_iter().peekable();
    if args.next_if(|first| first == helper::SUBCOMMAND).is_some() {
        return helper::main(args);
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
            eprintln!("{e}\n{USAGE}");
            return ExitCode::from(exit::USAGE);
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
        let log = Logger::stderr(cfg.local_log_level);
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
        let ran = match Worker::new(cfg, log.clone(), shutdown.clone()).await {
            Ok(worker) => match &mode {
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

    fn parse_(a: Vec<OsString>) -> Result<Option<(WorkerConfig, bool, Mode)>, String> {
        parse(a, None)
    }

    fn args(s: &str) -> Vec<OsString> {
        s.split_whitespace().map(OsString::from).collect()
    }

    #[test]
    fn optical_requires_an_explicit_switch_and_accepts_multiple_devices() {
        let (c, _, _) = parse_(args("--state s --scratch t --optical-drive a")).unwrap().unwrap();
        assert!(!c.optical.enabled);
        let (c, _, _) = parse_(args("--state s --scratch t --optical --optical-drive a --optical-drive b")).unwrap().unwrap();
        assert!(c.optical.enabled);
        assert_eq!(c.optical.drives, [PathBuf::from("a"), PathBuf::from("b")]);
        assert!(parse_(args("--state s --scratch t --optical-drive")).is_err());
        assert!(c.optical.keydb.is_empty() && c.optical.makemkv.is_none() && !c.optical.makemkv_registered);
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
            Some(format!("--keydb is given at most {MAX_OWN_KEY_FILES} times"))
        );
        let (c, _, _) = parse_(args("--state s --scratch t --optical-fake fixture")).unwrap().unwrap();
        assert!(!c.optical.enabled);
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
        assert_eq!((c.ffmpeg, c.ffmpeg_source), (PathBuf::from("/opt/ff/ffmpeg"), FfmpegSource::Operator));
        assert!(parse_(args("--state s")).is_err());
        assert!(parse_(args("--state s --scratch t --cache-mib 0")).is_err());
        assert!(parse_(args("--state s --scratch t --name has/slash")).is_err());
        assert!(parse_(args("--state s --scratch t --enrol scryer-tx1")).is_err(), "the enrolment string is never an argument");
        assert!(parse_(args("--version")).unwrap().is_none());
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
    fn a_stdio_worker_reads_discs_only_when_switched_on() {
        let (c, _, mode) = parse_(args("--link-stdio --core-fingerprint abc --scratch t")).unwrap().unwrap();
        assert_eq!(mode, Mode::Stdio { core: "abc".into() });
        assert!(!c.optical.enabled);
        let (c, _, mode) = parse_(args("--link-stdio --core-fingerprint abc --scratch t --optical")).unwrap().unwrap();
        assert_eq!(mode, Mode::Stdio { core: "abc".into() });
        assert!(c.optical.enabled);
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
        assert!(e.contains(MAKEMKV_KEY_ENV) && !e.contains("synthetic"), "{e}");
        std::fs::write(&file, "T-synthetic\"fixture").unwrap();
        let mut a = args(&format!("{base} --makemkv-key-file"));
        a.push(file.clone().into());
        let e = parse(a, None).unwrap_err();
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
        assert!(e.contains("FileTooLarge") && !e.contains("synthetic"), "{e}");
        assert!(parse_(args(&format!("{base} --makemkv-key {KEY}"))).is_err(), "the key is never an argument");
        // A stdio worker's standard input is the link: refused before any read.
        let e = parse_(args("--link-stdio --core-fingerprint abc --scratch t --optical --makemkv-key-file -")).unwrap_err();
        assert!(e.contains("--link-stdio") && e.contains("--makemkv-key-file"), "{e}");
        assert!(parse_(args(&format!("{base} --makemkv-key-file"))).is_err());
        let _ = std::fs::remove_dir_all(dir);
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
