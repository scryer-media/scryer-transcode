//! FreeMKV through the worker's own helper, `scryer-optical-freemkv`, which
//! links libfreemkv and reports in typed JSON lines
//! ([`scryer_optical_freemkv::wire`]).
//!
//! The library gives each file's result when the copy ends, not as each
//! file finishes, so the files are taken when the helper ends.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use scryer_optical_freemkv::wire::{End, Event};
use scryer_transcode_command::ReaderKind;
use scryer_transcode_link::checkin::{DiscFormat, Reader, ReaderMissing};
use scryer_transcode_link::messages::PassEnd;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::child::{Ran, reader_command, run};
use super::{Copied, Copy, DriveTarget, FileResult, ReaderAdapter, ReaderEvent};

/// The helper's file name, beside the worker's own executable.
pub const HELPER: &str = if cfg!(windows) { "scryer-optical-freemkv.exe" } else { "scryer-optical-freemkv" };

#[derive(Debug, Clone)]
pub struct FreeMkv {
    pub helper: PathBuf,
    /// The worker's own `--keydb` files, asked first. Key files are needed
    /// for Blu-ray and UHD, never for a DVD, and never for the reader to be
    /// ready.
    pub keydb: Vec<PathBuf>,
    /// The key files Scryer handed this worker, asked after its own.
    pub handed: HandedKeys,
}

impl FreeMkv {
    /// The helper beside `worker`, the running worker's executable.
    pub fn beside(worker: &Path, keydb: Vec<PathBuf>, handed: HandedKeys) -> Self {
        Self { helper: worker.with_file_name(HELPER), keydb, handed }
    }
}

/// The key files Scryer handed this worker, verified, in the order it
/// announced them. The worker replaces the list after each announcement;
/// a read takes the list as it is when the read starts.
#[derive(Debug, Clone, Default)]
pub struct HandedKeys(Arc<Mutex<Vec<PathBuf>>>);

impl HandedKeys {
    pub fn set(&self, files: Vec<PathBuf>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = files;
    }

    pub fn get(&self) -> Vec<PathBuf> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl ReaderAdapter for FreeMkv {
    fn kind(&self) -> ReaderKind {
        ReaderKind::FreeMkv
    }

    /// Ready when the helper is there. Having no key file at all, of its
    /// own or handed, is reported, but leaves it ready: a DVD needs none,
    /// and a disc it has no key for ends `PASS_READER_KEYS_MISSING`.
    fn check(&self) -> Reader {
        let missing = if !is_file(&self.helper) {
            ReaderMissing::Executable
        } else if self.handed.get().is_empty() && !self.keydb.iter().any(|k| is_file(k)) {
            ReaderMissing::Keys
        } else {
            ReaderMissing::None
        };
        Reader { kind: ReaderKind::FreeMkv, version: None, ready: missing != ReaderMissing::Executable, missing }
    }

    fn reads(&self, format: DiscFormat) -> bool {
        matches!(format, DiscFormat::BluRay | DiscFormat::Dvd)
    }

    fn per_file(&self) -> bool {
        false
    }

    fn copy(&self, drive: &DriveTarget, into: &Path, events: mpsc::UnboundedSender<ReaderEvent>, cancel: CancellationToken) -> Copy {
        // Linux names the drive by its generic SCSI node.
        let device = drive.generic.clone().unwrap_or_else(|| drive.device.clone());
        let mut args: Vec<OsString> = vec!["--device".into(), device.into(), "--into".into(), into.into()];
        // Only paths go on the command line: the worker's own first, then
        // the handed ones.
        for keydb in self.keydb.iter().cloned().chain(self.handed.get()) {
            args.extend(["--keydb".into(), keydb.into()]);
        }
        let cmd = reader_command(&self.helper, &args, &[]);
        Box::pin(async move {
            let mut lines = Lines::default();
            let ran = run(cmd, &cancel, |line| lines.take(line, &events)).await;
            lines.copied(ran)
        })
    }
}

fn is_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file())
}

/// What the helper has said so far.
#[derive(Default)]
struct Lines {
    files: Vec<FileResult>,
    end: Option<End>,
    /// A line that is not an event, or one after the end.
    garbled: bool,
    /// The copy has reported progress.
    copying: bool,
}

impl Lines {
    fn take(&mut self, line: &str, events: &mpsc::UnboundedSender<ReaderEvent>) {
        let event = Event::parse(line);
        // Before the copy progresses, every well-formed line shows the
        // helper working: its phase lines bound the quiet of opening,
        // scanning and keys.
        if event.is_some() && !self.copying && self.end.is_none() {
            let _ = events.send(ReaderEvent::Preparing);
        }
        match event {
            _ if self.end.is_some() => self.garbled = true,
            Some(Event::Phase { .. }) => {}
            Some(Event::Progress { done, total }) => {
                self.copying |= done > 0;
                let _ = events.send(ReaderEvent::Progress { bytes_done: done, bytes_total: total });
            }
            Some(Event::File { path, bytes_unreadable, complete }) => {
                self.files.push(FileResult { path, complete, bytes_unreadable: Some(bytes_unreadable) });
            }
            Some(Event::End { end, .. }) => self.end = Some(end),
            None => self.garbled = true,
        }
    }

    /// The outcome: the helper's own end, and only with a clean exit and
    /// well-formed output is it done.
    fn copied(self, ran: Ran) -> Copied {
        let exited_clean = match ran {
            Ran::Cancelled => return Copied::ended(PassEnd::PassCancelled),
            Ran::NotStarted => return Copied::ended(PassEnd::PassReaderUnavailable),
            Ran::Overlong => return Copied::ended(PassEnd::PassReaderFailed),
            Ran::Exited(status) => status.is_some_and(|s| s.success()),
        };
        if self.garbled {
            return Copied::ended(PassEnd::PassReaderFailed);
        }
        let end = match self.end {
            Some(End::Done) if exited_clean => return Copied { end: PassEnd::PassDone, files: self.files },
            Some(End::Cancelled) => PassEnd::PassCancelled,
            Some(End::CannotOpen) => PassEnd::PassReaderCannotOpen,
            Some(End::KeysMissing) => PassEnd::PassReaderKeysMissing,
            Some(End::Done | End::Usage | End::Failed) | None => PassEnd::PassReaderFailed,
        };
        Copied::ended(end)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::reader::test_support::{stand_in, target};
    use scryer_optical_freemkv::wire::Phase;

    fn adapter(helper: PathBuf, keydb: Option<PathBuf>) -> FreeMkv {
        FreeMkv { helper, keydb: keydb.into_iter().collect(), handed: HandedKeys::default() }
    }

    /// Run the adapter over a stand-in helper printing `out` and exiting
    /// `status`; the events it sent and its result.
    async fn copy(name: &str, out: &[Event], status: i32) -> (Vec<ReaderEvent>, Copied, PathBuf) {
        let lines: String = out.iter().map(Event::line).collect();
        let (dir, helper) = stand_in(name, &format!("printf '%s' '{lines}'\necho \"$@\" > \"$0.args\"\nexit {status}\n"));
        let into = dir.join("tree");
        std::fs::create_dir_all(&into).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let reader = adapter(helper.clone(), Some(dir.join("keydb.cfg")));
        reader.handed.set(vec![dir.join("handed-1.cfg"), dir.join("handed-2.cfg")]);
        let copied = reader.copy(&target(), &into, tx, CancellationToken::new()).await;
        let mut events = Vec::new();
        while let Ok(e) = rx.try_recv() {
            events.push(e);
        }
        (events, copied, helper)
    }

    #[tokio::test]
    async fn the_helper_is_given_typed_arguments_and_its_results_are_taken() {
        let out = [
            Event::Phase { phase: Phase::Opening },
            Event::Phase { phase: Phase::Scanning },
            Event::Progress { done: 0, total: 8_192 },
            Event::Progress { done: 4_096, total: 8_192 },
            Event::Progress { done: 8_192, total: 8_192 },
            Event::File { path: "BDMV/STREAM/00001.m2ts".into(), bytes_unreadable: 0, complete: true },
            Event::File { path: "BDMV/STREAM/00002.m2ts".into(), bytes_unreadable: 6_144, complete: true },
            Event::End { end: End::Done, code: None },
        ];
        let (events, copied, helper) = copy("freemkv-done", &out, 0).await;
        // Every line before the copy progresses is a sign of work; after it,
        // only progress counts.
        assert_eq!(
            events,
            [
                ReaderEvent::Preparing,
                ReaderEvent::Preparing,
                ReaderEvent::Preparing,
                ReaderEvent::Progress { bytes_done: 0, bytes_total: 8_192 },
                ReaderEvent::Preparing,
                ReaderEvent::Progress { bytes_done: 4_096, bytes_total: 8_192 },
                ReaderEvent::Progress { bytes_done: 8_192, bytes_total: 8_192 },
            ]
        );
        assert_eq!(copied.end, PassEnd::PassDone);
        assert_eq!(
            copied.files,
            [
                FileResult { path: "BDMV/STREAM/00001.m2ts".into(), complete: true, bytes_unreadable: Some(0) },
                FileResult { path: "BDMV/STREAM/00002.m2ts".into(), complete: true, bytes_unreadable: Some(6_144) },
            ]
        );
        let args = std::fs::read_to_string(helper.with_extension("sh.args")).unwrap();
        let dir = helper.parent().unwrap();
        assert_eq!(
            args.trim_end(),
            format!(
                "--device /dev/sg-synthetic-fixture --into {} --keydb {} --keydb {} --keydb {}",
                dir.join("tree").display(),
                dir.join("keydb.cfg").display(),
                dir.join("handed-1.cfg").display(),
                dir.join("handed-2.cfg").display()
            ),
            "the worker's own key file first, then the handed ones in order"
        );
    }

    #[tokio::test]
    async fn the_helper_s_own_end_is_typed_and_a_clean_exit_alone_is_not_success() {
        let cases = [
            (vec![Event::End { end: End::KeysMissing, code: Some(7000) }], 1, PassEnd::PassReaderKeysMissing),
            (vec![Event::End { end: End::CannotOpen, code: None }], 1, PassEnd::PassReaderCannotOpen),
            (vec![Event::End { end: End::Failed, code: Some(1) }], 1, PassEnd::PassReaderFailed),
            (vec![Event::End { end: End::Cancelled, code: None }], 1, PassEnd::PassCancelled),
            // Done, but the process failed.
            (vec![Event::End { end: End::Done, code: None }], 1, PassEnd::PassReaderFailed),
            // A clean exit with no end line.
            (vec![Event::Progress { done: 1, total: 2 }], 0, PassEnd::PassReaderFailed),
            // A line after the end.
            (vec![Event::End { end: End::Done, code: None }, Event::Progress { done: 1, total: 2 }], 0, PassEnd::PassReaderFailed),
        ];
        for (i, (out, status, end)) in cases.into_iter().enumerate() {
            let (_, copied, _) = copy(&format!("freemkv-end-{i}"), &out, status).await;
            assert_eq!(copied.end, end, "case {i}");
            assert!(copied.files.is_empty());
        }
    }

    #[tokio::test]
    async fn a_missing_helper_is_unavailable_and_a_garbled_or_overlong_line_fails() {
        let (dir, _) = stand_in("freemkv-missing", "exit 0\n");
        let (tx, _rx) = mpsc::unbounded_channel();
        let missing = adapter(dir.join("absent"), None);
        assert_eq!(missing.check().missing, ReaderMissing::Executable);
        assert_eq!(missing.copy(&target(), &dir, tx.clone(), CancellationToken::new()).await.end, PassEnd::PassReaderUnavailable);

        let (_, garbled) = stand_in("freemkv-garbled", "echo 'E1234 something went wrong'\nexit 0\n");
        assert_eq!(adapter(garbled, None).copy(&target(), &dir, tx.clone(), CancellationToken::new()).await.end, PassEnd::PassReaderFailed);

        let (_, long) = stand_in("freemkv-long", &format!("head -c {} /dev/zero | tr '\\0' x\nexit 0\n", MAX_LINE_TEST));
        assert_eq!(adapter(long, None).copy(&target(), &dir, tx, CancellationToken::new()).await.end, PassEnd::PassReaderFailed);
    }

    const MAX_LINE_TEST: usize = super::super::child::MAX_LINE + 2;

    #[tokio::test]
    async fn a_cancel_stops_the_helper_s_process_group() {
        let (dir, helper) = stand_in("freemkv-cancel", "sleep 600 &\necho $! > \"$0.child\"\nwait\n");
        let (tx, _rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let copying = tokio::spawn(adapter(helper.clone(), None).copy(&target(), &dir, tx, cancel.clone()));
        let pid_file = helper.with_extension("sh.child");
        // Wait for the grandchild to be started, then stop.
        let pid = loop {
            if let Some(pid) = std::fs::read_to_string(&pid_file).ok().and_then(|s| s.trim().parse::<i32>().ok()) {
                break pid;
            }
            tokio::task::yield_now().await;
        };
        cancel.cancel();
        assert_eq!(copying.await.unwrap().end, PassEnd::PassCancelled);
        // The grandchild goes with the group. The kill is delivered
        // asynchronously, so wait for it to be gone: no such process, or a
        // zombie waiting to be reaped. The bound only fails the test.
        let gone = async {
            // SAFETY: signal 0 only checks that the process exists.
            while unsafe { libc::kill(pid, 0) } == 0 && !is_zombie(pid) {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(60), gone).await.expect("the helper's child outlived the stop");
    }

    fn is_zombie(pid: i32) -> bool {
        std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim_start().starts_with('Z'))
            .unwrap_or(true)
    }

    #[test]
    fn no_key_file_leaves_the_reader_ready() {
        let (dir, helper) = stand_in("freemkv-check", "exit 0\n");
        for no_keys in [adapter(helper.clone(), None).check(), adapter(helper.clone(), Some(dir.join("absent.cfg"))).check()] {
            assert_eq!((no_keys.ready, no_keys.missing), (true, ReaderMissing::Keys));
        }
        std::fs::write(dir.join("keydb.cfg"), b"").unwrap();
        let keys = adapter(helper.clone(), Some(dir.join("keydb.cfg"))).check();
        assert_eq!((keys.ready, keys.missing), (true, ReaderMissing::None));
        let handed = adapter(helper.clone(), None);
        handed.handed.set(vec![dir.join("handed.cfg")]);
        assert_eq!((handed.check().ready, handed.check().missing), (true, ReaderMissing::None), "a handed key file alone is enough");
        // The check never ran it.
        assert!(!helper.with_extension("sh.args").exists());
    }
}
