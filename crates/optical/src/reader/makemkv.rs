//! MakeMKV: the vendor's `makemkvcon`, unmodified, for Blu-ray and UHD.
//!
//! `makemkvcon backup --decrypt --noscan -r --progress=-same dev:<device> <into>`
//! with `HOME` set to the folder whose `.MakeMKV/settings.conf` was read for
//! the registration. It is run only for a read, only with a registration
//! present; never for a version, a check or a probe.
//!
//! It reports nothing per file and documents no message or exit codes, so
//! the outcome comes from its exit and from the tree it leaves, and every
//! file it writes is unreadable in a range it cannot tell, until a message
//! code recorded in [`MESSAGE_ENDS`] says otherwise.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};

use scryer_transcode_command::ReaderKind;
use scryer_transcode_link::checkin::{DiscFormat, Reader, ReaderMissing};
use scryer_transcode_link::messages::PassEnd;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::child::{Ran, reader_command, run};
use super::{Copied, Copy, DriveTarget, FileResult, ReaderAdapter, ReaderEvent};

/// Message codes (`MSG:<code>,...`) with a known meaning, and the end each
/// gives the read. Filled only from captured runs; until a code is here,
/// MakeMKV's messages decide nothing.
pub const MESSAGE_ENDS: &[(u32, PassEnd)] = &[];

/// The most files and folder levels taken from its output tree.
const MAX_TREE_FILES: usize = 100_000;
const MAX_TREE_DEPTH: usize = 32;

/// The largest settings file read for the registration.
const MAX_SETTINGS: u64 = 256 * 1024;

#[derive(Debug, Clone)]
pub struct MakeMkv {
    /// `--makemkv`.
    pub executable: PathBuf,
    /// The folder holding `.MakeMKV/settings.conf`, given to it as `HOME`.
    pub home: Option<PathBuf>,
    /// `--makemkv-registered`: where the settings file cannot tell (macOS,
    /// Windows), the operator's statement that it is registered.
    pub stated_registered: bool,
}

impl MakeMkv {
    /// Registered: on Linux a non-empty `app_Key` in the settings file,
    /// elsewhere the operator's statement. Reads that file only.
    pub fn registered(&self) -> bool {
        if cfg!(target_os = "linux") { self.home.as_deref().is_some_and(settings_have_key) } else { self.stated_registered }
    }
}

fn settings_have_key(home: &Path) -> bool {
    let mut text = String::new();
    let read = std::fs::File::open(home.join(".MakeMKV").join("settings.conf")).and_then(|f| f.take(MAX_SETTINGS).read_to_string(&mut text));
    read.is_ok() && has_app_key(&text)
}

/// `app_Key = "<key>"` with a non-empty key.
fn has_app_key(settings: &str) -> bool {
    settings.lines().filter_map(|l| l.split_once('=')).any(|(k, v)| k.trim() == "app_Key" && !v.trim().trim_matches('"').trim().is_empty())
}

impl ReaderAdapter for MakeMkv {
    fn kind(&self) -> ReaderKind {
        ReaderKind::MakeMkv
    }

    fn check(&self) -> Reader {
        let missing = if !std::fs::metadata(&self.executable).is_ok_and(|m| m.is_file()) {
            ReaderMissing::Executable
        } else if !self.registered() {
            ReaderMissing::Registration
        } else {
            ReaderMissing::None
        };
        Reader { kind: ReaderKind::MakeMkv, version: None, ready: missing == ReaderMissing::None, missing }
    }

    fn reads(&self, format: DiscFormat) -> bool {
        format == DiscFormat::BluRay
    }

    fn per_file(&self) -> bool {
        false
    }

    fn copy(&self, drive: &DriveTarget, into: &Path, events: mpsc::UnboundedSender<ReaderEvent>, cancel: CancellationToken) -> Copy {
        // Never started without a registration, by any path.
        if !self.registered() {
            return Box::pin(async { Copied::ended(PassEnd::PassReaderRegistrationRequired) });
        }
        let mut device = OsString::from("dev:");
        device.push(&drive.device);
        let args: Vec<OsString> =
            ["backup", "--decrypt", "--noscan", "-r", "--progress=-same"].into_iter().map(OsString::from).chain([device, into.into()]).collect();
        let env: Vec<(&str, PathBuf)> = self.home.iter().map(|h| ("HOME", h.clone())).collect();
        let cmd = reader_command(&self.executable, &args, &env);
        let (into, listed_bytes) = (into.to_path_buf(), drive.listed_bytes);
        Box::pin(async move {
            let (mut message_end, mut copying) = (None, false);
            let ran = run(cmd, &cancel, |line| {
                // Before the copy progresses, any robot line shows it working.
                if !copying && is_robot(line) {
                    let _ = events.send(ReaderEvent::Preparing);
                }
                if let Some(progress) = progress(line, listed_bytes) {
                    copying |= matches!(progress, ReaderEvent::Progress { bytes_done, .. } if bytes_done > 0);
                    let _ = events.send(progress);
                } else if let Some(end) = message(line) {
                    message_end.get_or_insert(end);
                }
            })
            .await;
            match ran {
                Ran::Cancelled => Copied::ended(PassEnd::PassCancelled),
                Ran::NotStarted => Copied::ended(PassEnd::PassReaderUnavailable),
                Ran::Overlong => Copied::ended(PassEnd::PassReaderFailed),
                Ran::Exited(_) if message_end.is_some() => Copied::ended(message_end.unwrap_or(PassEnd::PassReaderFailed)),
                Ran::Exited(Some(status)) if status.success() => match tokio::task::spawn_blocking(move || tree(&into)).await {
                    Ok(Some(files)) => Copied { end: PassEnd::PassDone, files },
                    _ => Copied::ended(PassEnd::PassReaderFailed),
                },
                Ran::Exited(_) => Copied::ended(PassEnd::PassReaderFailed),
            }
        })
    }
}

/// `PRGV:<current>,<total>,<max>`: `total` of `max` for the whole job,
/// scaled to the listed bytes.
fn progress(line: &str, listed_bytes: u64) -> Option<ReaderEvent> {
    let mut values = line.trim_end().strip_prefix("PRGV:")?.split(',').map(|v| v.parse::<u64>().ok());
    let (_current, total, max) = (values.next()??, values.next()??, values.next()??);
    if values.next().is_some() || max == 0 || total > max {
        return None;
    }
    let done = (u128::from(listed_bytes) * u128::from(total) / u128::from(max)) as u64;
    Some(ReaderEvent::Progress { bytes_done: done, bytes_total: listed_bytes })
}

/// A robot-mode line: a capitalised tag, a colon, then its fields.
fn is_robot(line: &str) -> bool {
    line.split_once(':').is_some_and(|(tag, _)| (3..=4).contains(&tag.len()) && tag.bytes().all(|b| b.is_ascii_uppercase()))
}

/// The end a `MSG:<code>,...` line gives, when its code is recorded.
fn message(line: &str) -> Option<PassEnd> {
    let code: u32 = line.strip_prefix("MSG:")?.split(',').next()?.parse().ok()?;
    MESSAGE_ENDS.iter().find(|(c, _)| *c == code).map(|&(_, end)| end)
}

/// Every regular file under `into`, as unreadable in an unknown range:
/// MakeMKV says nothing per file. Links are not followed. None past the
/// bounds or on a read error.
fn tree(into: &Path) -> Option<Vec<FileResult>> {
    let mut files = Vec::new();
    let mut folders = vec![(into.to_path_buf(), String::new(), 0)];
    while let Some((folder, prefix, depth)) = folders.pop() {
        for entry in std::fs::read_dir(&folder).ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name().into_string().ok()?;
            let path = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
            let kind = entry.file_type().ok()?;
            if kind.is_dir() {
                if depth + 1 >= MAX_TREE_DEPTH {
                    return None;
                }
                folders.push((entry.path(), path, depth + 1));
            } else if kind.is_file() {
                if files.len() == MAX_TREE_FILES {
                    return None;
                }
                files.push(FileResult { path, complete: true, bytes_unreadable: None });
            }
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Some(files)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::reader::test_support::{stand_in, target};

    fn registered_home(dir: &Path) -> PathBuf {
        let home = dir.join("home");
        std::fs::create_dir_all(home.join(".MakeMKV")).unwrap();
        std::fs::write(home.join(".MakeMKV/settings.conf"), "app_DestinationType = \"2\"\napp_Key = \"T-synthetic-fixture\"\n").unwrap();
        home
    }

    /// A stand-in `makemkvcon` that records its arguments and `HOME`,
    /// prints robot lines and writes a tree into its last argument.
    fn stand_in_makemkv(name: &str, status: i32) -> (PathBuf, PathBuf) {
        let script = format!(
            "printf '%s\\n' \"$@\" > \"$0.args\"\nprintf '%s\\n' \"$HOME\" > \"$0.home\"\nenv > \"$0.env\"\n\
             for into; do :; done\n\
             echo 'MSG:5085,0,0,\"Loaded content hash table\",\"%1\",\"x\"'\n\
             echo 'PRGV:0,0,65536'\necho 'PRGV:100,32768,65536'\necho 'PRGV:200,65536,65536'\n\
             mkdir -p \"$into/BDMV/STREAM\" \"$into/CERTIFICATE\"\n\
             printf 'abc' > \"$into/BDMV/STREAM/00001.m2ts\"\nprintf 'navigation' > \"$into/BDMV/index.bdmv\"\n\
             ln -s /etc/passwd \"$into/BDMV/STREAM/link.m2ts\"\n\
             exit {status}\n"
        );
        stand_in(name, &script)
    }

    #[tokio::test]
    async fn a_finished_read_marks_every_file_unreadable_in_an_unknown_range() {
        let (dir, exe) = stand_in_makemkv("makemkv-done", 0);
        let into = dir.join("tree");
        std::fs::create_dir_all(&into).unwrap();
        let home = registered_home(&dir);
        let adapter = MakeMkv { executable: exe.clone(), home: Some(home.clone()), stated_registered: true };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let copied = adapter.copy(&target(), &into, tx, CancellationToken::new()).await;
        assert_eq!(copied.end, PassEnd::PassDone);
        // Listed or not, every regular file; the link is not one.
        assert_eq!(
            copied.files,
            [
                FileResult { path: "BDMV/STREAM/00001.m2ts".into(), complete: true, bytes_unreadable: None },
                FileResult { path: "BDMV/index.bdmv".into(), complete: true, bytes_unreadable: None },
            ]
        );
        let mut progress = Vec::new();
        while let Ok(e) = rx.try_recv() {
            progress.push(e);
        }
        assert_eq!(
            progress,
            [
                ReaderEvent::Preparing,
                ReaderEvent::Preparing,
                ReaderEvent::Progress { bytes_done: 0, bytes_total: 8_192 },
                ReaderEvent::Preparing,
                ReaderEvent::Progress { bytes_done: 4_096, bytes_total: 8_192 },
                ReaderEvent::Progress { bytes_done: 8_192, bytes_total: 8_192 },
            ]
        );
        let args = std::fs::read_to_string(exe.with_extension("sh.args")).unwrap();
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            ["backup", "--decrypt", "--noscan", "-r", "--progress=-same", "dev:/dev/sr-synthetic-fixture", into.to_str().unwrap()]
        );
        assert_eq!(std::fs::read_to_string(exe.with_extension("sh.home")).unwrap().trim_end(), home.to_str().unwrap());
        // A minimal environment: HOME and what the shell sets itself.
        let env = std::fs::read_to_string(exe.with_extension("sh.env")).unwrap();
        for line in env.lines() {
            let key = line.split('=').next().unwrap();
            assert!(["HOME", "PWD", "SHLVL", "_", "OLDPWD"].contains(&key), "{line}");
        }
    }

    #[tokio::test]
    async fn a_failed_exit_or_a_cancel_is_typed_and_no_registration_never_starts_it() {
        let (dir, exe) = stand_in_makemkv("makemkv-failed", 3);
        let home = registered_home(&dir);
        let (tx, _rx) = mpsc::unbounded_channel();
        let adapter = MakeMkv { executable: exe.clone(), home: Some(home.clone()), stated_registered: true };
        assert_eq!(adapter.copy(&target(), &dir.join("tree"), tx.clone(), CancellationToken::new()).await.end, PassEnd::PassReaderFailed);

        let cancel = CancellationToken::new();
        cancel.cancel();
        assert_eq!(adapter.copy(&target(), &dir.join("tree"), tx.clone(), cancel).await.end, PassEnd::PassCancelled);

        let (dir, exe) = stand_in_makemkv("makemkv-unregistered", 0);
        let unregistered = MakeMkv { executable: exe.clone(), home: Some(dir.join("empty-home")), stated_registered: cfg!(target_os = "linux") };
        assert_eq!(unregistered.check().missing, ReaderMissing::Registration);
        assert!(!unregistered.check().ready);
        assert_eq!(unregistered.copy(&target(), &dir.join("tree"), tx, CancellationToken::new()).await.end, PassEnd::PassReaderRegistrationRequired);
        assert!(!exe.with_extension("sh.args").exists(), "MakeMKV ran without a registration");
    }

    #[test]
    fn the_check_reads_files_only() {
        let (dir, exe) = stand_in_makemkv("makemkv-check", 0);
        let home = registered_home(&dir);
        let adapter = MakeMkv { executable: exe.clone(), home: Some(home), stated_registered: true };
        assert_eq!((adapter.check().ready, adapter.check().missing), (true, ReaderMissing::None));
        assert!(!adapter.reads(DiscFormat::Dvd) && adapter.reads(DiscFormat::BluRay));
        let missing = MakeMkv { executable: dir.join("absent"), home: None, stated_registered: true };
        assert_eq!(missing.check().missing, ReaderMissing::Executable);
        assert!(!exe.with_extension("sh.args").exists(), "a check ran MakeMKV");
    }

    #[test]
    fn registration_is_a_non_empty_app_key() {
        assert!(has_app_key("app_Key = \"T-synthetic-fixture\"\n"));
        assert!(has_app_key("x = 1\napp_Key=T-synthetic-fixture\n"));
        for settings in ["", "app_Key = \"\"\n", "app_Key =   \n", "app_KeyOld = \"T-synthetic-fixture\"\n", "# app_Key\n"] {
            assert!(!has_app_key(settings), "{settings:?}");
        }
    }

    #[test]
    fn robot_lines_are_parsed_strictly_and_the_message_table_is_empty() {
        assert_eq!(progress("PRGV:5,16384,65536\n", 1 << 30), Some(ReaderEvent::Progress { bytes_done: 1 << 28, bytes_total: 1 << 30 }));
        for line in ["PRGV:1,2", "PRGV:1,3,2", "PRGV:1,2,0", "PRGV:a,b,c", "PRGV:1,2,3,4", "PRGC:1,2,3"] {
            assert_eq!(progress(line, 100), None, "{line}");
        }
        assert!(MESSAGE_ENDS.is_empty());
        assert!(is_robot("MSG:5010,0,0") && is_robot("PRGV:1,2,3") && !is_robot("libmkv: note") && !is_robot("no colon"));
        assert_eq!(message("MSG:5010,0,0,\"Failed to open disc\",\"\""), None);
    }
}
