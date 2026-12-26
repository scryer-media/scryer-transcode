//! `scryer-transcode-tray`: the desktop app that runs a transcode worker on
//! Windows and macOS for a person without a container.
//!
//! It starts `scryer-transcode-worker` from beside itself as its child, with
//! `--config FILE --control-stdio`, and is no more than a view of it: every
//! setting of the worker is in the worker's file, written by the worker, and
//! the app keeps only its own few ([`profile::Desktop`]). It asks a Scryer to
//! take the worker ([`pairing`]), and what that gives, like a MakeMKV key, goes
//! to the worker over that private pipe and nowhere else.
//!
//! Modes that show nothing, for the installer: `--shutdown` ends the running
//! app and its worker, `--uninstall-cleanup` takes back the start at sign-in
//! and nothing else. Both end with 0 when there is nothing to do.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod app;
mod detected;
mod discovery;
mod engine;
mod page;
mod pairing;
mod policy;
mod profile;
mod status;
mod update;
mod words;

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use scryer_desktop_shell::autostart;
use scryer_desktop_shell::instance::{self, Ask, Shutdown};
use scryer_desktop_shell::locale;
use scryer_desktop_shell::ui::{self, Glyphs, Look, MenuWords, RunError};

use crate::app::{AUTOSTART, Tray};
use crate::engine::{Engine, STOP};
use crate::profile::{Profile, ProfileError, UpdateMode};
use crate::update::Updater;
use crate::words::Locale;

/// The app's name, the same in every language.
pub const TITLE: &str = "Scryer Transcode";
/// Given by the start at sign-in on Windows.
pub const AT_SIGN_IN: &str = "--login-start";

const USAGE: &str = "usage: scryer-transcode-tray [--login-start] [--profile DIR]
  scryer-transcode-tray --shutdown [--profile DIR]
  scryer-transcode-tray --uninstall-cleanup
  scryer-transcode-tray --version
  --profile keeps the settings, state and logs in DIR instead of this account's own place, and starts nothing at sign-in";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Run { at_sign_in: bool },
    Shutdown,
    UninstallCleanup,
    Version,
}

#[derive(Debug)]
enum Failure {
    Usage,
    Profile(ProfileError),
    Io(std::io::Error),
    /// The running app did not end in the time it has.
    StillRunning,
    Autostart(autostart::Error),
    Words(serde_json::Error),
    /// The system gives no random numbers.
    Random,
    Desktop(RunError),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage => f.write_str(USAGE),
            Self::Profile(e) => write!(f, "{e}"),
            Self::Io(e) => write!(f, "{e}"),
            Self::StillRunning => f.write_str("the running app did not end in time"),
            Self::Autostart(e) => write!(f, "{e}"),
            Self::Words(e) => write!(f, "the app's words cannot be read: {e}"),
            Self::Random => f.write_str("the system gives no random numbers"),
            Self::Desktop(e) => write!(f, "{e}"),
        }
    }
}

impl From<ProfileError> for Failure {
    fn from(e: ProfileError) -> Self {
        Self::Profile(e)
    }
}

impl From<std::io::Error> for Failure {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

fn main() -> ExitCode {
    // On Windows an update starts a copy of this program for the installer.
    match update::run_helper() {
        Ok(false) => {}
        Ok(true) => return ExitCode::SUCCESS,
        // The app reads why from the update's journal.
        Err(said) => {
            eprintln!("{said}");
            return ExitCode::FAILURE;
        }
    }
    let parsed = parse(std::env::args_os().skip(1));
    let seen = matches!(parsed, Ok((Mode::Run { .. }, _)));
    match parsed.and_then(|(mode, profile)| act(mode, profile)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            if seen {
                ui::tell(TITLE, &failure.to_string());
            } else {
                eprintln!("{failure}");
            }
            ExitCode::FAILURE
        }
    }
}

fn parse(args: impl Iterator<Item = OsString>) -> Result<(Mode, Option<PathBuf>), Failure> {
    let (mut mode, mut profile) = (None, None);
    let mut args = args;
    while let Some(arg) = args.next() {
        let asked = match arg.to_str() {
            Some(AT_SIGN_IN) => Mode::Run { at_sign_in: true },
            Some("--shutdown") => Mode::Shutdown,
            Some("--uninstall-cleanup") => Mode::UninstallCleanup,
            Some("--version") => Mode::Version,
            Some("--profile") => {
                let dir = args.next().filter(|d| !d.is_empty()).ok_or(Failure::Usage)?;
                if profile.replace(PathBuf::from(dir)).is_some() {
                    return Err(Failure::Usage);
                }
                continue;
            }
            // Finder's process number, on older systems.
            Some(finder) if finder.starts_with("-psn_") => continue,
            Some(_) | None => return Err(Failure::Usage),
        };
        if mode.replace(asked).is_some() {
            return Err(Failure::Usage);
        }
    }
    Ok((mode.unwrap_or(Mode::Run { at_sign_in: false }), profile))
}

fn act(mode: Mode, profile: Option<PathBuf>) -> Result<(), Failure> {
    match mode {
        Mode::Version => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Mode::UninstallCleanup => match AUTOSTART.disable() {
            // Not in an app folder, so nothing was ever registered.
            Ok(()) | Err(autostart::Error::NotAvailable) => Ok(()),
            Err(e) => Err(Failure::Autostart(e)),
        },
        Mode::Shutdown => {
            let profile = Profile::find(profile)?;
            // Never run here, so not running now.
            if !profile.logs().try_exists()? {
                return Ok(());
            }
            match instance::shut_down(&profile.identity(), profile.dir(), STOP + Duration::from_secs(10))? {
                Shutdown::Done => Ok(()),
                Shutdown::StillRunning => Err(Failure::StillRunning),
            }
        }
        Mode::Run { at_sign_in } => run(Profile::find(profile)?, at_sign_in),
    }
}

fn run(profile: Profile, at_sign_in: bool) -> Result<(), Failure> {
    profile.prepare()?;
    let identity = profile.identity();
    let Some(_claim) = instance::claim(&identity, profile.dir())? else {
        if !at_sign_in {
            instance::ask(&identity, Ask::Open);
        }
        return Ok(());
    };
    let locale = Locale::choose(&locale::preferred());
    let words = locale.words().map_err(Failure::Words)?;
    let mut nonce = [0u8; 16];
    aws_lc_rs::rand::fill(&mut nonce).map_err(|_| Failure::Random)?;
    let nonce: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    let worker = std::env::current_exe()?.with_file_name(format!("scryer-transcode-worker{}", std::env::consts::EXE_SUFFIX));

    let look = Look {
        title: TITLE.into(),
        page: page::document(&nonce, locale),
        size: (580, 700),
        least: (440, 420),
        dark: ([0x07, 0x0d, 0x1c], [0xdb, 0xe5, 0xff]),
        light: ([0xf5, 0xf7, 0xfb], [0x16, 0x20, 0x3a]),
        glyphs: Glyphs {
            light: [include_bytes!("../resources/macos/menubar-light.png"), include_bytes!("../resources/macos/menubar-light@2x.png")],
            dark: [include_bytes!("../resources/macos/menubar-dark.png"), include_bytes!("../resources/macos/menubar-dark@2x.png")],
        },
        words: MenuWords {
            quit: words.quit.clone(),
            window: words.window.clone(),
            close: words.close.clone(),
            edit: words.edit.clone(),
            undo: words.undo.clone(),
            redo: words.redo.clone(),
            cut: words.cut.clone(),
            copy: words.copy.clone(),
            paste: words.paste.clone(),
            select_all: words.select_all.clone(),
        },
        web_data: profile.web_data(),
    };
    // The threads need the loop's waker, and the loop starts with the app;
    // so the app is made there, and why it was not is kept here.
    let mut failed = None;
    let start = |waker: ui::Waker| -> std::io::Result<Tray> {
        let (wake, window) = (waker.clone(), waker.clone());
        let looks = profile.desktop().update != UpdateMode::Off;
        let updater = Updater::start(&profile, looks, move || wake.wake())?;
        let engine = Engine::start(worker, &profile, move || waker.wake())?;
        Ok(Tray::new(engine, updater, window, profile, words, at_sign_in))
    };
    let ran = ui::run(look, identity, |waker| match start(waker) {
        Ok(tray) => Box::new(tray),
        Err(e) => {
            failed = Some(e);
            Box::new(Nothing)
        }
    });
    match failed {
        Some(e) => Err(Failure::Io(e)),
        None => ran.map_err(Failure::Desktop),
    }
}

/// The app when it could not start.
struct Nothing;

impl ui::App for Nothing {
    fn event(&mut self, _event: ui::Event, shell: &ui::Shell<'_>) {
        shell.quit();
    }

    fn end_now(&mut self, _limit: Duration) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_is_one_mode_and_perhaps_a_profile() {
        let of = |line: &str| parse(line.split_whitespace().map(OsString::from)).ok();
        assert_eq!(of(""), Some((Mode::Run { at_sign_in: false }, None)));
        assert_eq!(of("--login-start"), Some((Mode::Run { at_sign_in: true }, None)));
        assert_eq!(of("--shutdown --profile a"), Some((Mode::Shutdown, Some("a".into()))));
        assert_eq!(of("--uninstall-cleanup"), Some((Mode::UninstallCleanup, None)));
        assert_eq!(of("-psn_0_1"), Some((Mode::Run { at_sign_in: false }, None)));
        for strange in ["--shutdown --version", "--profile", "--profile a --profile b", "file", "--open"] {
            assert_eq!(of(strange), None, "{strange}");
        }
    }
}
