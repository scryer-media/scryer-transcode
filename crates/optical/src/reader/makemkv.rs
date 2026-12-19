//! MakeMKV: the vendor's `makemkvcon`, unmodified, for Blu-ray and UHD.
//!
//! `makemkvcon backup --decrypt --noscan -r --progress=-same dev:<device> <into>`
//! with `HOME` set to the folder whose `.MakeMKV/settings.conf` was read for
//! the registration. It is run only for a read, only with a registration
//! present; never for a version, a check or a probe.
//!
//! It reports nothing per file and documents no message or exit codes. It
//! can exit 0 after it failed to save a file, or after it skipped every
//! file, so its exit alone decides nothing: a message code recorded in
//! [`MESSAGE_ENDS`] ends the read whatever the exit, as does [`SKIPPED`]
//! for a file the navigation lists, and otherwise the tree it leaves is
//! taken, every file unreadable in a range it cannot tell, for the worker
//! to check against the navigation listing. [`UNVERIFIED`] ends nothing and
//! is carried on the pass. Message text is never read; of a message's
//! fields only its code, and the file a [`SKIPPED`] message names, are.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};

use scryer_transcode_command::ReaderKind;
use scryer_transcode_link::checkin::{DiscFormat, Reader, ReaderMissing};
use scryer_transcode_link::messages::PassEnd;
use tokio_util::sync::CancellationToken;

use super::child::{Ran, Recording, reader_command, run};
use super::{Copied, Copy, DriveTarget, EventSender, FileResult, MAX_READER_FILES, ReaderAdapter, ReaderEvent};

/// Message codes (`MSG:<code>,...`) with a known meaning, and the end each
/// gives the read, from captured runs of MakeMKV 2.1. Where a run gives
/// several, a read error wins over a refused authentication, and that over
/// a hash mismatch: a file it could not read or decrypt also fails the hash
/// check, and a failing drive is no reason to try another reader. Codes
/// seen on runs that ended well (1011 the drive mode, 3007 and 3307 from
/// `info`, 5011 done, 5072 backing up, 5085 the hash table loaded) and the
/// done messages 5070 and 5081, which it also gives after skipping every
/// file, end nothing.
pub const MESSAGE_ENDS: &[(u32, PassEnd)] = &[
    // An error while reading a file at an offset.
    (2003, PassEnd::PassReaderReadError),
    // A count of read errors of one kind.
    (2023, PassEnd::PassReaderReadError),
    // A file it failed to save.
    (5003, PassEnd::PassReaderReadError),
    // The backup finished with files that failed the hash check.
    (5079, PassEnd::PassReaderHashMismatch),
    (5082, PassEnd::PassReaderHashMismatch),
    // The drive would not give the volume id: it has revoked the host
    // certificate MakeMKV authenticates with.
    (3306, PassEnd::PassReaderAuthRefused),
    // The backup failed, with no reason given: seen alone after the start
    // message when the drive would not open, on a run that exited 0.
    (5069, PassEnd::PassReaderFailed),
    (5080, PassEnd::PassReaderFailed),
];

/// A file it skipped, named by the message's first parameter: a read error
/// when the navigation lists that file, or when the file cannot be told.
pub const SKIPPED: u32 = 5094;

/// It could not load the disc's content hash table, so the files it copies
/// are not checked against it.
pub const UNVERIFIED: u32 = 5084;

/// Longest message line whose fields are read.
const MAX_MESSAGE: usize = 64 * 1024;

/// The most folder levels taken from its output tree; the most files is
/// [`MAX_READER_FILES`].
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

    fn copy(&self, drive: &DriveTarget, into: &Path, events: EventSender, cancel: CancellationToken) -> Copy {
        // Never started without a registration, by any path.
        if !self.registered() {
            return Box::pin(async { Copied::ended(PassEnd::PassReaderRegistrationRequired) });
        }
        let mut device = OsString::from("dev:");
        device.push(&drive.device);
        let args: Vec<OsString> =
            ["backup", "--decrypt", "--noscan", "-r", "--progress=-same"].into_iter().map(OsString::from).chain([device, into.into()]).collect();
        let env: Vec<(&str, PathBuf)> = self.home.iter().map(|h| ("HOME", h.clone())).collect();
        let cmd = reader_command(&self.executable, &args, &env, false);
        let recording = Recording::of(into, &drive.drive);
        let (into, listed_bytes, listed) = (into.to_path_buf(), drive.listed_bytes, drive.listed.clone());
        Box::pin(async move {
            let (mut said, mut copying) = (Said::default(), false);
            let (ran, stderr) = run(cmd, recording, &cancel, |line| {
                // Before the copy progresses, any robot line shows it working.
                if !copying && is_robot(line) {
                    events.send(ReaderEvent::Preparing);
                }
                if let Some(progress) = progress(line, listed_bytes) {
                    copying |= matches!(progress, ReaderEvent::Progress { bytes_done, .. } if bytes_done > 0);
                    events.send(progress);
                } else {
                    said.hear(line, &listed);
                }
            })
            .await;
            let copied = match ran {
                Ran::Cancelled => Copied::ended(PassEnd::PassCancelled),
                Ran::NotStarted => Copied::ended(PassEnd::PassReaderUnavailable),
                Ran::Overlong => Copied::ended(PassEnd::PassReaderFailed),
                Ran::Exited(_) if said.end.is_some() => Copied::ended(said.end.unwrap_or(PassEnd::PassReaderFailed)),
                Ran::Exited(Some(status)) if status.success() => match tokio::task::spawn_blocking(move || tree(&into)).await {
                    // An empty tree is no copy, whatever the exit status says.
                    Ok(Some(files)) if !files.is_empty() => Copied { hashes_unverified: said.hashes_unverified, ..Copied::done(files) },
                    _ => Copied::ended(PassEnd::PassReaderFailed),
                },
                Ran::Exited(_) => Copied::ended(PassEnd::PassReaderFailed),
            };
            Copied { said: stderr, ..copied }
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

/// What the read's messages have said so far.
#[derive(Debug, Default, PartialEq, Eq)]
struct Said {
    end: Option<PassEnd>,
    hashes_unverified: bool,
}

impl Said {
    /// Takes in one output line; `listed` is the navigation's files.
    fn hear(&mut self, line: &str, listed: &[String]) {
        let Some(code) = code(line) else { return };
        let end = match code {
            UNVERIFIED => {
                self.hashes_unverified = true;
                None
            }
            SKIPPED => {
                let named = fields(line).and_then(|mut fields| (fields.len() > 5).then(|| fields.swap_remove(5)));
                let listed_file = |name: &str| {
                    let name = name.trim_start_matches('/');
                    listed.iter().any(|path| path.eq_ignore_ascii_case(name))
                };
                named.is_none_or(|name| listed_file(&name)).then_some(PassEnd::PassReaderReadError)
            }
            _ => message(line),
        };
        if let Some(end) = end
            && rank(end) > self.end.map_or(0, rank)
        {
            self.end = Some(end);
        }
    }
}

/// Which of two message ends wins.
fn rank(end: PassEnd) -> u8 {
    match end {
        PassEnd::PassReaderReadError => 3,
        PassEnd::PassReaderAuthRefused => 2,
        _ => 1,
    }
}

/// The code of a `MSG:<code>,...` line.
fn code(line: &str) -> Option<u32> {
    line.strip_prefix("MSG:")?.split(',').next()?.parse().ok()
}

/// The end a `MSG:<code>,...` line gives, when its code is recorded.
fn message(line: &str) -> Option<PassEnd> {
    let code = code(line)?;
    MESSAGE_ENDS.iter().find(|(c, _)| *c == code).map(|&(_, end)| end)
}

/// The comma-separated fields of a `MSG:` line: code, flags, count, the
/// message, its format, then its parameters. A field may be quoted, with a
/// quote inside written `\"` or `""`. None when malformed or overlong.
fn fields(line: &str) -> Option<Vec<String>> {
    let rest = line.trim_end_matches(['\r', '\n']).strip_prefix("MSG:")?;
    if rest.len() > MAX_MESSAGE {
        return None;
    }
    let (mut fields, mut field, mut chars) = (Vec::new(), String::new(), rest.chars().peekable());
    loop {
        if chars.peek() == Some(&'"') {
            chars.next();
            loop {
                match chars.next()? {
                    '\\' => field.push(chars.next()?),
                    '"' if chars.peek() == Some(&'"') => {
                        chars.next();
                        field.push('"');
                    }
                    '"' => break,
                    c => field.push(c),
                }
            }
        }
        match chars.next() {
            None => {
                fields.push(field);
                return Some(fields);
            }
            Some(',') => fields.push(std::mem::take(&mut field)),
            Some(c) => field.push(c),
        }
    }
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
                if files.len() == MAX_READER_FILES {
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
        let (tx, rx) = crate::reader::events();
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
        assert_eq!(
            rx.sent(),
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
        let (tx, _rx) = crate::reader::events();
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

    /// The robot lines of a captured run that exited 0 although a stream
    /// file failed to read and was left out of the tree (texts shortened).
    const FAILED_RUN: &str = "\
MSG:1011,0,1,\"Using LibreDrive mode\",\"%1\",\"x\"
MSG:5085,0,0,\"Loaded content hash table, will verify integrity of M2TS files.\",\"%1\",\"x\"
MSG:5072,0,1,\"Backing up disc into folder\",\"%1\",\"x\"
PRGV:100,32768,65536
MSG:2003,0,3,\"Error occurred while reading\",\"%1\",\"x\"
MSG:5003,16777216,2,\"Failed to save title\",\"%1\",\"x\"
MSG:2023,131072,3,\"Encountered 8 errors of type 'Read Error'\",\"%1\",\"x\"
MSG:5079,128,1,\"Backup done but 1 files failed hash check\",\"%1\",\"x\"
MSG:5082,1028,1,\"Backup done but 1 files failed hash check.\",\"%1\",\"x\"
";

    /// A stand-in that prints `lines`, writes the second stream only and
    /// exits 0.
    fn stand_in_printing(name: &str, lines: &str) -> (PathBuf, PathBuf) {
        let script =
            format!("for into; do :; done\ncat <<'EOF'\n{lines}EOF\nmkdir -p \"$into/BDMV/STREAM\"\nprintf 'abc' > \"$into/BDMV/STREAM/00002.m2ts\"\nexit 0\n");
        stand_in(name, &script)
    }

    async fn copy_printing(name: &str, lines: &str) -> Copied {
        let (dir, exe) = stand_in_printing(name, lines);
        let into = dir.join("tree");
        std::fs::create_dir_all(&into).unwrap();
        let adapter = MakeMkv { executable: exe, home: Some(registered_home(&dir)), stated_registered: true };
        let (tx, _rx) = crate::reader::events();
        adapter.copy(&target(), &into, tx, CancellationToken::new()).await
    }

    #[tokio::test]
    async fn a_clean_exit_after_a_failed_file_ends_by_its_message_codes() {
        // Read errors win over the hash check they cause, and no tree goes up.
        let copied = copy_printing("makemkv-read-error", FAILED_RUN).await;
        assert_eq!(copied, Copied::ended(PassEnd::PassReaderReadError));
        // A hash mismatch alone is its own end.
        let hash_only: String = FAILED_RUN.lines().filter(|l| !l.starts_with("MSG:2") && !l.starts_with("MSG:5003")).map(|l| format!("{l}\n")).collect();
        assert_eq!(copy_printing("makemkv-hash", &hash_only).await, Copied::ended(PassEnd::PassReaderHashMismatch));
        // Codes of a good run end nothing: the tree is taken for the worker
        // to check against the listing.
        let good = "MSG:3007,0,0,\"x\",\"%1\",\"x\"\nMSG:3307,0,0,\"x\",\"%1\",\"x\"\nMSG:5011,0,0,\"Operation successfully completed\",\"%1\",\"x\"\n";
        let copied = copy_printing("makemkv-good", good).await;
        assert_eq!(copied.end, PassEnd::PassDone);
        assert_eq!(copied.files, [FileResult { path: "BDMV/STREAM/00002.m2ts".into(), complete: true, bytes_unreadable: None }]);
    }

    #[test]
    fn message_ends_are_read_by_code_only() {
        assert_eq!(message("MSG:5003,0,0,\"Operation successfully completed\""), Some(PassEnd::PassReaderReadError));
        assert_eq!(message("MSG:5011,0,0,\"Failed to save title\""), None);
        assert_eq!(message("MSG:5079x,0,0"), None);
        let codes: Vec<u32> = MESSAGE_ENDS.iter().map(|(c, _)| *c).collect();
        assert_eq!(codes, [2003, 2023, 5003, 5079, 5082, 3306, 5069, 5080]);
    }

    #[test]
    fn robot_lines_are_parsed_strictly() {
        assert_eq!(progress("PRGV:5,16384,65536\n", 1 << 30), Some(ReaderEvent::Progress { bytes_done: 1 << 28, bytes_total: 1 << 30 }));
        for line in ["PRGV:1,2", "PRGV:1,3,2", "PRGV:1,2,0", "PRGV:a,b,c", "PRGV:1,2,3,4", "PRGC:1,2,3"] {
            assert_eq!(progress(line, 100), None, "{line}");
        }
        assert!(is_robot("MSG:5010,0,0") && is_robot("PRGV:1,2,3") && !is_robot("libmkv: note") && !is_robot("no colon"));
        assert_eq!(message("MSG:5010,0,0,\"Failed to open disc\",\"\""), None);
    }

    /// The robot lines of a captured run on a failing drive that exited 0
    /// and said the backup was done after skipping every file (texts
    /// shortened, each code once).
    const SKIPPED_RUN: &str = "\
MSG:1005,0,1,\"MakeMKV started\",\"%1\",\"x\"
MSG:1011,0,1,\"Using LibreDrive mode\",\"%1\",\"x\"
MSG:1012,0,1,\"udf: node fe/efe failed!\",\"%1\",\"x\"
MSG:3338,0,1,\"Downloading latest HK\",\"%1\",\"x\"
MSG:2003,0,3,\"Error while reading the drive\",\"%1\",\"x\"
MSG:2004,0,3,\"Error while issuing a command\",\"%1\",\"x\"
MSG:3306,0,1,\"Can't read AACS VID from disc\",\"%1\",\"x\"
MSG:5072,0,1,\"Backing up disc into folder\",\"%1\",\"x\"
MSG:5084,0,1,\"Failed to load content hash table\",\"%1\",\"x\"
MSG:5094,0,1,\"File \\\"/BDMV/index.bdmv\\\" was skipped\",\"File \\\"%1\\\" was skipped\",\"/BDMV/index.bdmv\"
MSG:5070,0,1,\"Backup done\",\"%1\",\"x\"
MSG:5081,0,1,\"Backup done.\",\"%1\",\"x\"
";

    fn heard(lines: &str) -> Said {
        let listed = target().listed;
        let mut said = Said::default();
        for line in lines.lines() {
            said.hear(line, &listed);
        }
        said
    }

    fn only(lines: &str, codes: &[&str]) -> String {
        lines.lines().filter(|l| codes.iter().any(|c| l.starts_with(&format!("MSG:{c},")))).map(|l| format!("{l}\n")).collect()
    }

    #[tokio::test]
    async fn a_failing_drive_that_skipped_every_file_ends_in_a_read_error_and_nothing_goes_up() {
        assert_eq!(copy_printing("makemkv-skipped", SKIPPED_RUN).await, Copied::ended(PassEnd::PassReaderReadError));
        // Each failure alone.
        assert_eq!(heard(&only(SKIPPED_RUN, &["5094", "5070"])).end, Some(PassEnd::PassReaderReadError));
        assert_eq!(heard(&only(SKIPPED_RUN, &["3306", "5070"])).end, Some(PassEnd::PassReaderAuthRefused));
        // A read error wins over the refused authentication.
        assert_eq!(heard(&only(SKIPPED_RUN, &["3306", "2003"])).end, Some(PassEnd::PassReaderReadError));
        // The refused authentication wins over the hash check it causes,
        // in either order.
        let hash = "MSG:5079,128,1,\"x\",\"%1\",\"x\"\n";
        assert_eq!(heard(&format!("{hash}{}", only(SKIPPED_RUN, &["3306"]))).end, Some(PassEnd::PassReaderAuthRefused));
        assert_eq!(heard(&format!("{}{hash}", only(SKIPPED_RUN, &["3306"]))).end, Some(PassEnd::PassReaderAuthRefused));
        // The other codes of the run end nothing.
        assert_eq!(heard(&only(SKIPPED_RUN, &["1005", "1011", "1012", "3338", "2004", "5072", "5070", "5081"])), Said::default());
    }

    #[test]
    fn a_skipped_file_fails_the_read_when_the_navigation_lists_it() {
        let skipped = |name: &str| format!("MSG:5094,0,1,\"File skipped\",\"File %1 skipped\",\"{name}\"");
        assert_eq!(heard(&skipped("/bdmv/STREAM/00001.M2TS")).end, Some(PassEnd::PassReaderReadError));
        // A file the navigation does not list is not the read's.
        assert_eq!(heard(&skipped("/MAKEMKV/discattd.dat")).end, None);
        // A file it does not name could be any.
        assert_eq!(heard("MSG:5094,0,1,\"File skipped\"").end, Some(PassEnd::PassReaderReadError));
        assert_eq!(heard("MSG:5094,0,1,\"unterminated,\"%1\",\"/MAKEMKV/x").end, Some(PassEnd::PassReaderReadError));
    }

    #[test]
    fn message_fields_are_split_by_their_quoting() {
        assert_eq!(
            fields("MSG:5094,0,1,\"File \\\"a,b\\\" was skipped\",\"\"\"%1\"\"\",/x\r\n").unwrap(),
            ["5094", "0", "1", "File \"a,b\" was skipped", "\"%1\"", "/x"]
        );
        assert_eq!(fields("MSG:1,2"), Some(vec!["1".into(), "2".into()]));
        assert_eq!(fields("MSG:1,\"open"), None);
        assert_eq!(fields(&format!("MSG:1,{}", "x".repeat(MAX_MESSAGE))), None);
        assert_eq!(fields("PRGV:1,2,3"), None);
    }

    #[tokio::test]
    async fn a_tree_it_could_not_check_against_the_hash_table_goes_up_marked_unverified() {
        let copied = copy_printing("makemkv-unverified", "MSG:5084,0,1,\"Failed to load content hash table\",\"%1\",\"x\"\n").await;
        assert_eq!(copied.end, PassEnd::PassDone);
        assert!(copied.hashes_unverified);
        assert!(!copy_printing("makemkv-verified", "MSG:5085,0,0,\"x\",\"%1\",\"x\"\n").await.hashes_unverified);
    }

    /// The robot lines of a captured run that exited 0 with no tree when
    /// the drive would not open (texts shortened).
    const FAILED_OPEN_RUN: &str = "\
MSG:1005,0,1,\"MakeMKV started\",\"%1\",\"x\"
MSG:5069,0,1,\"Backup failed\",\"%1\",\"x\"
MSG:5080,0,1,\"Backup failed.\",\"%1\",\"x\"
";

    #[tokio::test]
    async fn a_failed_backup_that_exits_cleanly_is_a_reader_failure_never_a_copy() {
        // Its messages end it, even beside a tree.
        assert_eq!(copy_printing("makemkv-backup-failed", FAILED_OPEN_RUN).await, Copied::ended(PassEnd::PassReaderFailed));
        assert_eq!(heard(&only(FAILED_OPEN_RUN, &["5069"])).end, Some(PassEnd::PassReaderFailed));
        assert_eq!(heard(&only(FAILED_OPEN_RUN, &["5080"])).end, Some(PassEnd::PassReaderFailed));
        assert_eq!(heard(&only(FAILED_OPEN_RUN, &["1005"])), Said::default());
        // A read error it gives too still wins.
        assert_eq!(heard(&format!("{}{FAILED_OPEN_RUN}", only(FAILED_RUN, &["2003"]))).end, Some(PassEnd::PassReaderReadError));
        // With no message at all, an empty or missing tree is no copy.
        for (name, body) in [("makemkv-empty-tree", "for into; do :; done\nmkdir -p \"$into\"\nexit 0\n"), ("makemkv-no-tree", "exit 0\n")] {
            let (dir, exe) = stand_in(name, body);
            let into = dir.join("tree");
            let adapter = MakeMkv { executable: exe, home: Some(registered_home(&dir)), stated_registered: true };
            let (tx, _rx) = crate::reader::events();
            assert_eq!(adapter.copy(&target(), &into, tx, CancellationToken::new()).await, Copied::ended(PassEnd::PassReaderFailed), "{name}");
        }
    }
}
