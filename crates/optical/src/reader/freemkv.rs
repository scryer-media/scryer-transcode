//! FreeMKV through the worker's own helper, `scryer-optical-freemkv`, which
//! links libfreemkv and reports in typed JSON lines
//! ([`scryer_optical_freemkv::wire`]).
//!
//! The helper reports a file as soon as it finds it whole, and the rest when
//! the copy ends. Each whole file is passed on as its line comes; all of
//! them together are the result when the helper ends done.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use scryer_optical_freemkv::wire::{End, Event};
use scryer_transcode_command::ReaderKind;
use scryer_transcode_link::checkin::{DiscFormat, Reader, ReaderMissing};
use scryer_transcode_link::messages::PassEnd;
use tokio_util::sync::CancellationToken;

use super::child::{Ran, Recording, reader_command, run};
use super::{Cause, Copied, Copy, DriveTarget, EventSender, FileResult, Finished, MAX_READER_FILES, ReaderAdapter, ReaderEvent, Suspect};

/// The helper's file name, beside the worker's own executable.
pub const HELPER: &str = if cfg!(windows) { "scryer-optical-freemkv.exe" } else { "scryer-optical-freemkv" };

/// FindVUK's community key file, as every release ships it with the worker
/// (`container/findvuk-fetch.sh`). A build of one's own has none.
pub const SHIPPED_KEYS: &str = "findvuk-keydb.cfg";

/// The most `--keydb` files of the worker's own: the helper takes
/// [`scryer_optical_freemkv::helper::MAX_KEY_FILES`] in all, of which one is
/// [`SHIPPED_KEYS`], and Scryer may hand
/// [`scryer_transcode_link::keys::MAX_KEY_FILES`] more.
pub const MAX_OWN_KEY_FILES: usize = scryer_optical_freemkv::helper::MAX_KEY_FILES - scryer_transcode_link::keys::MAX_KEY_FILES - 1;

#[derive(Debug, Clone)]
pub struct FreeMkv {
    pub helper: PathBuf,
    /// The worker's own `--keydb` files, asked first. Key files are needed
    /// for Blu-ray and UHD, never for a DVD, and never for the reader to be
    /// ready.
    pub keydb: Vec<PathBuf>,
    /// The key files Scryer handed this worker, asked after its own.
    pub handed: HandedKeys,
    /// Where [`SHIPPED_KEYS`] may be. The one that is there is asked last:
    /// of two keys that open the same file the helper takes the one from the
    /// file asked first, so the operator's entries win over it.
    pub shipped: Vec<PathBuf>,
}

impl FreeMkv {
    /// The helper and the shipped key file beside `worker`, the running
    /// worker's executable.
    pub fn beside(worker: &Path, keydb: Vec<PathBuf>, handed: HandedKeys) -> Self {
        Self { helper: worker.with_file_name(HELPER), keydb, handed, shipped: shipped_keys(worker) }
    }

    /// The shipped key file, where there is one.
    fn shipped(&self) -> Option<&PathBuf> {
        self.shipped.iter().find(|k| is_file(k))
    }
}

/// Where a release puts [`SHIPPED_KEYS`]: beside the worker, or in the macOS
/// app, whose `Contents/MacOS` may hold programs only, in
/// `Contents/Resources`.
fn shipped_keys(worker: &Path) -> Vec<PathBuf> {
    let mut places = vec![worker.with_file_name(SHIPPED_KEYS)];
    if cfg!(target_os = "macos")
        && let Some(contents) = worker.parent().filter(|folder| folder.ends_with("Contents/MacOS")).and_then(Path::parent)
    {
        places.push(contents.join("Resources").join(SHIPPED_KEYS));
    }
    places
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
    /// own, handed or shipped, is reported, but leaves it ready: a DVD needs
    /// none, and a disc it has no key for ends `PASS_READER_KEYS_MISSING`.
    fn check(&self) -> Reader {
        let missing = if !is_file(&self.helper) {
            ReaderMissing::Executable
        } else if self.handed.get().is_empty() && !self.keydb.iter().any(|k| is_file(k)) && self.shipped().is_none() {
            ReaderMissing::Keys
        } else {
            ReaderMissing::None
        };
        Reader {
            kind: ReaderKind::FreeMkv,
            version: None,
            ready: missing != ReaderMissing::Executable,
            missing,
            registration: None,
            title_read: false,
            key_unused: false,
        }
    }

    fn reads(&self, format: DiscFormat) -> bool {
        matches!(format, DiscFormat::BluRay | DiscFormat::Dvd)
    }

    fn per_file(&self) -> bool {
        true
    }

    /// The library writes `<name>.partial` and renames it once whole.
    fn finished(&self) -> Finished {
        Finished::Renamed
    }

    fn image(&self, _format: DiscFormat) -> Option<&'static str> {
        None
    }

    fn copy(&self, drive: &DriveTarget, into: &Path, events: EventSender, cancel: CancellationToken) -> Copy {
        // Linux names the drive by its generic SCSI node.
        let device = drive.generic.clone().unwrap_or_else(|| drive.device.clone());
        // It ends itself when this process is gone and the pipe closes.
        let mut args: Vec<OsString> = vec!["--device".into(), device.into(), "--into".into(), into.into(), "--parent-pipe".into()];
        // Only paths go on the command line: the worker's own first, then
        // the handed ones, then the shipped one.
        for keydb in self.keydb.iter().cloned().chain(self.handed.get()).chain(self.shipped().cloned()) {
            args.extend(["--keydb".into(), keydb.into()]);
        }
        let cmd = reader_command(&self.helper, &args, &[], true);
        let recording = Recording::of(into, &drive.drive);
        Box::pin(async move {
            let mut lines = Lines::default();
            let (ran, said) = run(cmd, recording, &cancel, |line| lines.take(line, &events)).await;
            Copied { said, ..lines.copied(ran) }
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
    /// The library's error code its end line gave.
    code: Option<u16>,
    /// A line that is not an event, one after the end, or a file past
    /// [`MAX_READER_FILES`].
    garbled: bool,
    /// The copy has reported progress.
    copying: bool,
}

impl Lines {
    fn take(&mut self, line: &str, events: &EventSender) {
        let event = Event::parse(line);
        // Before the copy progresses, every well-formed line shows the
        // helper working: its phase lines bound the quiet of opening,
        // scanning and keys.
        if event.is_some() && !self.copying && self.end.is_none() {
            events.send(ReaderEvent::Preparing);
        }
        match event {
            _ if self.end.is_some() => self.garbled = true,
            Some(Event::Phase { .. }) => {}
            Some(Event::Progress { done, total }) => {
                self.copying |= done > 0;
                events.send(ReaderEvent::Progress { bytes_done: done, bytes_total: total });
            }
            Some(Event::Unreadable { path }) => events.send(ReaderEvent::Suspect(path.map_or(Suspect::Writing, Suspect::File))),
            Some(Event::File { .. }) if self.files.len() == MAX_READER_FILES => self.garbled = true,
            Some(Event::File { path, bytes_unreadable, complete }) => {
                // Nothing is taken on the word of a helper whose output
                // cannot be read.
                if complete && !self.garbled {
                    events.send(ReaderEvent::FileDone { path: path.clone(), bytes_unreadable: Some(bytes_unreadable) });
                }
                self.files.push(FileResult { path, complete, bytes_unreadable: Some(bytes_unreadable) });
            }
            Some(Event::End { end, code }) => (self.end, self.code) = (Some(end), code),
            None => self.garbled = true,
        }
    }

    /// The outcome: the helper's own end, and only with a clean exit and
    /// well-formed output is it done.
    fn copied(self, ran: Ran) -> Copied {
        let exited = match ran {
            Ran::Cancelled => return Copied::ended(PassEnd::PassCancelled),
            Ran::NotStarted => return Copied::ended(PassEnd::PassReaderUnavailable),
            Ran::Overlong => return Copied::because(PassEnd::PassReaderFailed, Cause::Overlong),
            Ran::Exited(status) => status,
        };
        if self.garbled {
            return Copied::because(PassEnd::PassReaderFailed, Cause::Garbled);
        }
        let exited_clean = exited.is_some_and(|s| s.success());
        let failed = Cause::Exited(exited.and_then(|s| s.code()));
        let (end, cause) = match self.end {
            Some(End::Done) if exited_clean => return Copied::done(self.files),
            Some(End::Cancelled) => return Copied::ended(PassEnd::PassCancelled),
            Some(End::CannotOpen) => (PassEnd::PassReaderCannotOpen, Cause::Said(self.code)),
            Some(End::KeysMissing) => (PassEnd::PassReaderKeysMissing, Cause::Said(self.code)),
            // It refused how it was started: a helper this worker cannot
            // use, so another reader may be tried.
            Some(End::Usage) => (PassEnd::PassReaderUnavailable, Cause::Said(self.code)),
            Some(End::Failed) => (PassEnd::PassReaderFailed, Cause::Said(self.code)),
            None if exited_clean => (PassEnd::PassReaderFailed, Cause::NoEnd),
            Some(End::Done) | None => (PassEnd::PassReaderFailed, failed),
        };
        Copied::because(end, cause)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::reader::EventReceiver;
    use crate::reader::test_support::{stand_in, target};
    use scryer_optical_freemkv::wire::Phase;
    use std::io::Read;

    fn adapter(helper: PathBuf, keydb: Option<PathBuf>) -> FreeMkv {
        FreeMkv { helper, keydb: keydb.into_iter().collect(), handed: HandedKeys::default(), shipped: Vec::new() }
    }

    /// Run the adapter over a stand-in helper printing `out` and exiting
    /// `status`; what it sent and its result.
    async fn copy(name: &str, out: &[Event], status: i32) -> (EventReceiver, Copied, PathBuf) {
        let lines: String = out.iter().map(Event::line).collect();
        let (dir, helper) = stand_in(name, &format!("printf '%s' '{lines}'\necho \"$@\" > \"$0.args\"\nexit {status}\n"));
        let into = dir.join("tree");
        std::fs::create_dir_all(&into).unwrap();
        let (tx, rx) = crate::reader::events();
        let reader = adapter(helper.clone(), Some(dir.join("keydb.cfg")));
        reader.handed.set(vec![dir.join("handed-1.cfg"), dir.join("handed-2.cfg")]);
        let copied = reader.copy(&target(), &into, tx, CancellationToken::new()).await;
        (rx, copied, helper)
    }

    /// A pipe the stand-in's background process holds open for writing
    /// (`3>"$0.fifo"`): reading it to its end returns when that process
    /// has gone, whoever reaps it, with no pid to look up.
    fn fifo(helper: &Path) -> PathBuf {
        let path = helper.with_extension("sh.fifo");
        let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        path
    }

    /// Open the pipe once the process has, then wait for it to close.
    fn opened(fifo: PathBuf) -> (std::fs::File, tokio::sync::oneshot::Receiver<()>) {
        let file = std::fs::File::open(fifo).unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut reading = file.try_clone().unwrap();
        std::thread::spawn(move || {
            let _ = reading.read_to_end(&mut Vec::new());
            let _ = tx.send(());
        });
        (file, rx)
    }

    /// The bound only fails the test.
    async fn closes(closed: tokio::sync::oneshot::Receiver<()>, what: &str) {
        tokio::time::timeout(std::time::Duration::from_secs(60), closed).await.unwrap_or_else(|_| panic!("{what}")).unwrap();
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
            events.sent(),
            [
                ReaderEvent::Preparing,
                ReaderEvent::Preparing,
                ReaderEvent::Preparing,
                ReaderEvent::Progress { bytes_done: 0, bytes_total: 8_192 },
                ReaderEvent::Preparing,
                ReaderEvent::Progress { bytes_done: 4_096, bytes_total: 8_192 },
                ReaderEvent::Progress { bytes_done: 8_192, bytes_total: 8_192 },
                ReaderEvent::FileDone { path: "BDMV/STREAM/00001.m2ts".into(), bytes_unreadable: Some(0) },
                ReaderEvent::FileDone { path: "BDMV/STREAM/00002.m2ts".into(), bytes_unreadable: Some(6_144) },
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
                "--device /dev/sg-synthetic-fixture --into {} --parent-pipe --keydb {} --keydb {} --keydb {}",
                dir.join("tree").display(),
                dir.join("keydb.cfg").display(),
                dir.join("handed-1.cfg").display(),
                dir.join("handed-2.cfg").display()
            ),
            "the worker's own key file first, then the handed ones in order"
        );
        assert!(!dir.join(crate::reader::leftover::RECORD).exists(), "the record goes with the helper");
    }

    #[tokio::test]
    async fn the_helper_s_own_end_is_typed_and_a_clean_exit_alone_is_not_success() {
        let cases = [
            (vec![Event::End { end: End::KeysMissing, code: Some(7000) }], 1, PassEnd::PassReaderKeysMissing, Some(Cause::Said(Some(7000)))),
            (vec![Event::End { end: End::CannotOpen, code: None }], 1, PassEnd::PassReaderCannotOpen, Some(Cause::Said(None))),
            (vec![Event::End { end: End::Failed, code: Some(1) }], 1, PassEnd::PassReaderFailed, Some(Cause::Said(Some(1)))),
            (vec![Event::End { end: End::Cancelled, code: None }], 1, PassEnd::PassCancelled, None),
            // It refused its arguments: this helper cannot be used here.
            (vec![Event::End { end: End::Usage, code: None }], 2, PassEnd::PassReaderUnavailable, Some(Cause::Said(None))),
            // Done, but the process failed.
            (vec![Event::End { end: End::Done, code: None }], 1, PassEnd::PassReaderFailed, Some(Cause::Exited(Some(1)))),
            // A clean exit with no end line.
            (vec![Event::Progress { done: 1, total: 2 }], 0, PassEnd::PassReaderFailed, Some(Cause::NoEnd)),
            // A line after the end.
            (vec![Event::End { end: End::Done, code: None }, Event::Progress { done: 1, total: 2 }], 0, PassEnd::PassReaderFailed, Some(Cause::Garbled)),
        ];
        for (i, (out, status, end, cause)) in cases.into_iter().enumerate() {
            let (_, copied, _) = copy(&format!("freemkv-end-{i}"), &out, status).await;
            assert_eq!((copied.end, copied.cause), (end, cause), "case {i}");
            assert!(copied.files.is_empty());
        }
    }

    #[tokio::test]
    async fn what_the_helper_writes_to_standard_error_is_kept_for_the_log_alone() {
        let end = Event::End { end: End::Failed, code: Some(5000) }.line();
        let (dir, helper) = stand_in("freemkv-said", &format!("printf '%s' '{end}'\necho 'libfreemkv: E5000: 22' >&2\nexit 1\n"));
        let into = dir.join("tree");
        std::fs::create_dir_all(&into).unwrap();
        let copied = adapter(helper, None).copy(&target(), &into, crate::reader::events().0, CancellationToken::new()).await;
        assert_eq!((copied.end, copied.said.as_str()), (PassEnd::PassReaderFailed, "libfreemkv: E5000: 22\n"));

        // However much it writes, only the end is kept, and it never blocks.
        let (_, helper) =
            stand_in("freemkv-said-long", &format!("head -c 1000000 /dev/zero | tr '\\0' x >&2\necho ' last' >&2\nprintf '%s' '{end}'\nexit 1\n"));
        let copied = adapter(helper, None).copy(&target(), &into, crate::reader::events().0, CancellationToken::new()).await;
        assert_eq!(copied.end, PassEnd::PassReaderFailed);
        assert_eq!(copied.said.len(), super::super::child::MAX_SAID);
        assert!(copied.said.ends_with("xxx last\n"), "{}", &copied.said[copied.said.len() - 20..]);
    }

    #[test]
    fn a_whole_file_is_passed_on_as_its_line_comes() {
        let (tx, mut rx) = crate::reader::events();
        let mut lines = Lines::default();
        let file = |path: &str, complete| Event::File { path: path.into(), bytes_unreadable: 2_048, complete }.line();
        lines.take(&Event::Progress { done: 1, total: 8_192 }.line(), &tx);
        while rx.try_recv().is_some() {}
        lines.take(&file("BDMV/STREAM/00001.m2ts", true), &tx);
        assert_eq!(rx.try_recv(), Some(ReaderEvent::FileDone { path: "BDMV/STREAM/00001.m2ts".into(), bytes_unreadable: Some(2_048) }));
        // One that is not whole is only a result.
        lines.take(&file("BDMV/STREAM/00002.m2ts", false), &tx);
        assert_eq!(rx.try_recv(), None);
        assert_eq!(lines.files.iter().map(|f| f.complete).collect::<Vec<_>>(), [true, false]);
        // Nor is any passed on once the output is garbled.
        lines.take("not an event", &tx);
        lines.take(&file("BDMV/STREAM/00003.m2ts", true), &tx);
        assert_eq!(rx.try_recv(), None);
    }

    #[test]
    fn a_helper_naming_more_files_than_a_disc_can_have_fails() {
        let (tx, _rx) = crate::reader::events();
        let mut lines = Lines::default();
        for n in 0..=MAX_READER_FILES {
            lines.take(&Event::File { path: format!("BDMV/STREAM/{n:06}.m2ts"), bytes_unreadable: 0, complete: true }.line(), &tx);
        }
        lines.take(&Event::End { end: End::Done, code: None }.line(), &tx);
        assert_eq!(lines.files.len(), MAX_READER_FILES);
        let copied = lines.copied(Ran::Exited(std::process::Command::new("true").status().ok()));
        assert_eq!(copied.end, PassEnd::PassReaderFailed);
    }

    #[tokio::test]
    async fn a_missing_helper_is_unavailable_and_a_garbled_or_overlong_line_fails() {
        let (dir, _) = stand_in("freemkv-missing", "exit 0\n");
        let into = dir.join("tree");
        let missing = adapter(dir.join("absent"), None);
        assert_eq!(missing.check().missing, ReaderMissing::Executable);
        assert_eq!(missing.copy(&target(), &into, crate::reader::events().0, CancellationToken::new()).await.end, PassEnd::PassReaderUnavailable);

        let (_, garbled) = stand_in("freemkv-garbled", "echo 'E1234 something went wrong'\nexit 0\n");
        let end = adapter(garbled, None).copy(&target(), &into, crate::reader::events().0, CancellationToken::new()).await.end;
        assert_eq!(end, PassEnd::PassReaderFailed);

        let (_, long) = stand_in("freemkv-long", &format!("head -c {} /dev/zero | tr '\\0' x\nexit 0\n", MAX_LINE_TEST));
        let end = adapter(long, None).copy(&target(), &into, crate::reader::events().0, CancellationToken::new()).await.end;
        assert_eq!(end, PassEnd::PassReaderFailed);
    }

    const MAX_LINE_TEST: usize = super::super::child::MAX_LINE + 2;

    /// A stand-in helper that starts a process of its own holding the pipe,
    /// then runs `rest`.
    fn starting_a_child(name: &str, rest: &str) -> (PathBuf, PathBuf, PathBuf) {
        // The record is there before anything is started; the helper goes
        // on once its process holds the pipe.
        let script = format!(
            "until [ -e \"$(dirname \"$0\")/{record}\" ]; do :; done\n\
             (: > \"$0.up\"; exec sleep 600) >/dev/null 3>\"$0.fifo\" &\n\
             until [ -e \"$0.up\" ]; do :; done\n{rest}",
            record = crate::reader::leftover::RECORD
        );
        let (dir, helper) = stand_in(name, &script);
        let pipe = fifo(&helper);
        let into = dir.join("tree");
        std::fs::create_dir_all(&into).unwrap();
        (helper, pipe, into)
    }

    #[tokio::test]
    async fn a_cancel_stops_the_helper_s_process_group() {
        let (helper, pipe, into) = starting_a_child("freemkv-cancel", "wait\n");
        let cancel = CancellationToken::new();
        let copying = tokio::spawn(adapter(helper.clone(), None).copy(&target(), &into, crate::reader::events().0, cancel.clone()));
        let (_held, closed) = tokio::task::spawn_blocking(move || opened(pipe)).await.unwrap();
        // While it runs, its run folder records it.
        let record = into.parent().unwrap().join(crate::reader::leftover::RECORD);
        assert!(crate::reader::leftover::read_record(&record).is_some_and(|r| r.drive == "sr0"));
        cancel.cancel();
        assert_eq!(copying.await.unwrap().end, PassEnd::PassCancelled);
        closes(closed, "the helper's child outlived the stop").await;
        assert!(!record.exists());
    }

    #[tokio::test]
    async fn what_the_helper_started_is_ended_when_it_exits() {
        let out = Event::End { end: End::Done, code: None }.line();
        let (helper, pipe, into) = starting_a_child("freemkv-exit", &format!("printf '%s' '{out}'\nexit 0\n"));
        let copying = tokio::spawn(adapter(helper, None).copy(&target(), &into, crate::reader::events().0, CancellationToken::new()));
        let (_held, closed) = tokio::task::spawn_blocking(move || opened(pipe)).await.unwrap();
        assert_eq!(copying.await.unwrap().end, PassEnd::PassDone);
        closes(closed, "the helper's child outlived the helper").await;
    }

    #[tokio::test]
    async fn a_dropped_read_ends_the_helper_s_tree() {
        let (helper, pipe, into) = starting_a_child("freemkv-drop", "wait\n");
        let copying = tokio::spawn(adapter(helper, None).copy(&target(), &into, crate::reader::events().0, CancellationToken::new()));
        let (_held, closed) = tokio::task::spawn_blocking(move || opened(pipe)).await.unwrap();
        copying.abort();
        let _ = copying.await;
        closes(closed, "the helper's child outlived the dropped read").await;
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

    /// The key files a read by `reader` gives the helper, in order.
    async fn key_files_given(dir: &Path, reader: &FreeMkv) -> Vec<PathBuf> {
        let into = dir.join("tree");
        std::fs::create_dir_all(&into).unwrap();
        let copied = reader.copy(&target(), &into, crate::reader::events().0, CancellationToken::new()).await;
        assert_eq!(copied.end, PassEnd::PassDone);
        let args = std::fs::read_to_string(dir.join("args")).unwrap();
        let args: Vec<&str> = args.lines().collect();
        args.windows(2).filter(|pair| pair[0] == "--keydb").map(|pair| PathBuf::from(pair[1])).collect()
    }

    /// A release folder: a helper that writes its arguments to `args`, and
    /// the adapter found beside the worker there.
    fn release(name: &str, keydb: Vec<PathBuf>) -> (PathBuf, FreeMkv) {
        let done = Event::End { end: End::Done, code: None }.line();
        let (dir, helper) = stand_in(name, &format!("printf '%s\\n' \"$@\" > \"$(dirname \"$0\")/args\"\nprintf '%s' '{done}'\n"));
        std::fs::rename(helper, dir.join(HELPER)).unwrap();
        let reader = FreeMkv::beside(&dir.join("scryer-transcode-worker"), keydb, HandedKeys::default());
        (dir, reader)
    }

    #[tokio::test]
    async fn the_shipped_key_file_is_found_beside_the_worker_and_asked_last() {
        let (dir, mut reader) = release("freemkv-shipped", Vec::new());
        // A build without it behaves as one with no key file.
        assert_eq!((reader.check().ready, reader.check().missing), (true, ReaderMissing::Keys));
        assert!(key_files_given(&dir, &reader).await.is_empty());
        // A folder of its name is no key file.
        let shipped = dir.join(SHIPPED_KEYS);
        std::fs::create_dir(&shipped).unwrap();
        assert_eq!(reader.check().missing, ReaderMissing::Keys);
        std::fs::remove_dir(&shipped).unwrap();

        std::fs::write(&shipped, b"; synthetic key file\n").unwrap();
        assert_eq!((reader.check().ready, reader.check().missing), (true, ReaderMissing::None), "nothing else is needed");
        assert_eq!(key_files_given(&dir, &reader).await, [shipped.clone()]);

        // The operator's files, the worker's own and the handed, come first.
        reader.keydb = vec![dir.join("own.cfg")];
        reader.handed.set(vec![dir.join("handed-1.cfg"), dir.join("handed-2.cfg")]);
        let wanted = [dir.join("own.cfg"), dir.join("handed-1.cfg"), dir.join("handed-2.cfg"), shipped];
        assert_eq!(key_files_given(&dir, &reader).await, wanted);
    }

    #[test]
    fn every_key_file_there_may_be_fits_the_helper_s_arguments() {
        let most = MAX_OWN_KEY_FILES + scryer_transcode_link::keys::MAX_KEY_FILES + 1;
        let mut args: Vec<OsString> = ["--device", "d", "--into", "t"].map(OsString::from).to_vec();
        args.extend((0..most).flat_map(|i| [OsString::from("--keydb"), format!("k{i}.cfg").into()]));
        assert_eq!(scryer_optical_freemkv::helper::parse_args(args).unwrap().keydb.len(), most);
        assert_eq!(MAX_OWN_KEY_FILES, 16);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_app_s_shipped_key_file_is_in_its_resources() {
        let (dir, helper) = stand_in("freemkv-app", "exit 0\n");
        let contents = dir.join("Synthetic.app/Contents");
        for folder in ["MacOS", "Resources"] {
            std::fs::create_dir_all(contents.join(folder)).unwrap();
        }
        std::fs::rename(helper, contents.join("MacOS").join(HELPER)).unwrap();
        let reader = FreeMkv::beside(&contents.join("MacOS/scryer-transcode-worker"), Vec::new(), HandedKeys::default());
        assert_eq!(reader.check().missing, ReaderMissing::Keys);
        let shipped = contents.join("Resources").join(SHIPPED_KEYS);
        std::fs::write(&shipped, b"; synthetic key file\n").unwrap();
        assert_eq!((reader.check().missing, reader.shipped()), (ReaderMissing::None, Some(&shipped)));
        // A worker outside an app does not look there.
        assert_eq!(shipped_keys(&dir.join("bin/scryer-transcode-worker")), [dir.join("bin").join(SHIPPED_KEYS)]);
    }
}
