//! The helper's arguments and its run, over the [`Library`] seam.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::wire::{End, Event, Phase};

/// Progress is written at most once per this many bytes, and at the end.
pub const PROGRESS_STEP: u64 = 8 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    /// The drive: the generic SCSI node on Linux, the drive letter on Windows.
    pub device: PathBuf,
    /// An existing, empty folder the tree is written into.
    pub into: PathBuf,
    /// FreeMKV key files, for Blu-ray and UHD, looked up in this order.
    /// Never looked for elsewhere.
    pub keydb: Vec<PathBuf>,
    /// `--parent-pipe`: standard input is a pipe the worker holds while it
    /// waits for this run; the run ends when it closes ([`watch_parent`]).
    pub parent_pipe: bool,
}

/// Key files one run takes: 16 of the worker's own, 16 Scryer hands it and
/// the one shipped with it.
pub const MAX_KEY_FILES: usize = 33;

/// `--device <path> --into <path> [--keydb <path>]... [--parent-pipe]`:
/// the device and the folder once each, any number of key files up to
/// [`MAX_KEY_FILES`], nothing else.
pub fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Args, &'static str> {
    let (mut device, mut into, mut keydb, mut parent_pipe) = (None, None, Vec::new(), false);
    let mut args = args.into_iter();
    while let Some(flag) = args.next() {
        let slot = match flag.to_str() {
            Some("--device") => &mut device,
            Some("--into") => &mut into,
            Some("--parent-pipe") if !parent_pipe => {
                parent_pipe = true;
                continue;
            }
            Some("--keydb") => {
                let value = args.next().filter(|v| !v.is_empty()).ok_or("an argument has no value")?;
                if keydb.len() == MAX_KEY_FILES {
                    return Err("too many key files");
                }
                keydb.push(PathBuf::from(value));
                continue;
            }
            _ => return Err("unknown argument"),
        };
        let value = args.next().filter(|v| !v.is_empty()).ok_or("an argument has no value")?;
        if slot.replace(PathBuf::from(value)).is_some() {
            return Err("an argument is given twice");
        }
    }
    Ok(Args { device: device.ok_or("--device is required")?, into: into.ok_or("--into is required")?, keydb, parent_pipe })
}

/// Read `input` until it closes or fails, then call `gone`, on a thread of
/// its own. With `--parent-pipe` the input is the pipe the worker holds
/// while it waits for the run: the system closes it when the worker ends,
/// however it ends, so a copy never outlives the worker that started it.
pub fn watch_parent(mut input: impl io::Read + Send + 'static, gone: impl FnOnce() + Send + 'static) -> io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name("parent-pipe".into()).spawn(move || {
        let mut buffer = [0u8; 64];
        loop {
            match input.read(&mut buffer) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        gone();
    })
}

/// One file the library wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibFile {
    /// `/`-separated, relative to the output folder.
    pub path: String,
    pub bytes_unreadable: u64,
    pub complete: bool,
}

/// Why the library stopped, with its error code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stopped {
    pub end: End,
    pub code: Option<u16>,
    /// The library's own account of the error, or the run's of what did not
    /// add up, for people: written to
    /// standard error, never into an event, and never read back.
    pub said: Option<String>,
}

impl Stopped {
    /// A stop with no library error behind it.
    pub fn at(end: End) -> Self {
        Self { end, code: None, said: None }
    }
}

/// Where the library reports how the run goes: each step as it begins, and
/// the bytes copied. Cheap to clone; every clone writes to the same output.
///
/// The library gives its files' results only when the whole copy ends, so
/// what is done before that is seen here, in the tree: a file is copied as
/// `<name>.partial` and takes its own name once whole. The tree is looked at
/// ([`Writer::look`]) only when a progress line is due and when more bytes
/// could not be read, on the library's own thread, between two of its writes.
#[derive(Clone)]
pub struct Report(Arc<Mutex<Writer>>);

impl Report {
    /// Over a copy into `tree`, writing to `out`.
    fn new(out: impl Write + Send + 'static, tree: &Path) -> Self {
        Self(Arc::new(Mutex::new(Writer {
            out: Box::new(out),
            error: None,
            written: 0,
            tree: tree.to_path_buf(),
            copying: None,
            unplaced: false,
            reported: HashMap::new(),
            unreadable: 0,
            holed: None,
        })))
    }

    /// A step has begun.
    pub fn phase(&self, phase: Phase) {
        self.lock().write(&Event::Phase { phase });
    }

    /// Bytes copied so far of `total`, written at most once per
    /// [`PROGRESS_STEP`] and when the copy reaches its total, after the
    /// result of a file found done. [`unreadable`](Self::unreadable) is told
    /// first of the same bytes.
    pub fn progress(&self, done: u64, total: u64) {
        let mut w = self.lock();
        if done >= w.written.saturating_add(PROGRESS_STEP) || (done == total && done > w.written) {
            w.written = done;
            w.look(0);
            w.write(&Event::Progress { done, total });
        }
    }

    /// Bytes so far that could not be read, called while the file that holds
    /// the last of them is copied. A file is named once.
    pub fn unreadable(&self, total: u64) {
        let mut w = self.lock();
        let more = total.saturating_sub(w.unreadable);
        if more == 0 {
            return;
        }
        w.unreadable = total;
        w.look(more);
        let path = w.copying.as_ref().map(|c| c.path.clone());
        if path.is_some() && path == w.holed {
            return;
        }
        w.holed.clone_from(&path);
        w.write(&Event::Unreadable { path });
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Writer> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// What the library adds to the name of the file it is copying.
const PARTIAL: &str = ".partial";

/// The one file of `tree` being copied, by its own name, `/`-separated.
fn being_copied(tree: &Path) -> Option<String> {
    let (mut folders, mut found) = (vec![(tree.to_path_buf(), String::new())], None);
    while let Some((folder, prefix)) = folders.pop() {
        for entry in std::fs::read_dir(folder).ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name().into_string().ok()?;
            let path = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
            if entry.file_type().ok()?.is_dir() {
                folders.push((entry.path(), path));
            } else if let Some(own) = path.strip_suffix(PARTIAL)
                && found.replace(own.to_owned()).is_some()
            {
                return None;
            }
        }
    }
    found
}

/// The root folders whose files keep neither their names nor their place for
/// certain until the copy ends: the library then renames a decrypted disc's
/// `AACS` to `SCAA`, and may drop a file of it.
const RENAMED_AT_THE_END: [&str; 2] = ["AACS", "SCAA"];

/// Whether the file at `path` of the tree is, once whole, as the library's
/// final result names it. A name past ASCII may be listed in another form
/// than it was written in, as some file systems do.
fn settled(path: &str) -> bool {
    let root = path.split('/').next().unwrap_or_default();
    path.is_ascii() && !RENAMED_AT_THE_END.iter().any(|name| root.eq_ignore_ascii_case(name))
}

/// What the helper needs of libfreemkv: copy the disc in `args.device` to a
/// decrypted tree under `args.into`, reporting its steps and progress, and
/// give each file's result.
pub trait Library {
    fn extract(&self, args: &Args, report: &Report) -> Result<Vec<LibFile>, Stopped>;
}

/// Run one copy, writing its events to `out` and what the library said of
/// an error that stopped it to `err`. Returns the end it wrote. A copy whose
/// final results contradict a file already reported ends [`End::Failed`].
pub fn run(library: &dyn Library, args: &Args, out: impl Write + Send + 'static, mut err: impl Write) -> io::Result<End> {
    let report = Report::new(out, &args.into);
    let extracted = library.extract(args, &report);
    let mut w = report.lock();
    let (files, stopped) = match extracted.and_then(|files| w.unreported(files)) {
        Ok(files) => (files, Stopped::at(End::Done)),
        Err(stopped) => (Vec::new(), stopped),
    };
    // For people only; the outcome is the end event's.
    if let Some(said) = &stopped.said {
        let _ = writeln!(err, "{said}").and_then(|()| err.flush());
    }
    for file in files {
        w.write(&Event::File { path: file.path, bytes_unreadable: file.bytes_unreadable, complete: file.complete });
    }
    w.write(&Event::End { end: stopped.end, code: stopped.code });
    match w.error.take() {
        Some(e) => Err(e),
        None => Ok(stopped.end),
    }
}

/// Refuse the arguments: the one `End` line a run without a copy writes.
pub fn refuse(mut out: impl Write) -> io::Result<()> {
    out.write_all(Event::End { end: End::Usage, code: None }.line().as_bytes())?;
    out.flush()
}

struct Writer {
    out: Box<dyn Write + Send>,
    error: Option<io::Error>,
    written: u64,
    /// The folder copied into.
    tree: PathBuf,
    /// The file being copied when the tree was last looked at.
    copying: Option<Copying>,
    /// Bytes that could not be read were met while no file was found being
    /// copied: they may be of the one found next.
    unplaced: bool,
    /// The files reported while the copy went on, with their unreadable
    /// bytes: at most one a progress line, and one a file of the disc.
    reported: HashMap<String, u64>,
    /// Bytes that could not be read, and the last file named for them.
    unreadable: u64,
    holed: Option<String>,
}

/// The file being copied.
struct Copying {
    path: String,
    /// Its bytes that could not be read; `None` when some were met that may
    /// be its own or another file's.
    unreadable: Option<u64>,
}

impl Writer {
    /// Look which file is being copied now that `more` bytes could not be
    /// read, and report the one before it, if it is done.
    ///
    /// One probe while that file is the same; the tree is walked only when it
    /// is not, or none was found. Files copied whole between two looks are
    /// not seen, and wait for the library's results, as does each file whose
    /// unreadable bytes are not certain: the library tells of the last ones
    /// of a file only with the first bytes of the next, so bytes that come
    /// with the change of file may be of either.
    fn look(&mut self, more: u64) {
        if let Some(c) = &mut self.copying
            && self.tree.join(format!("{}{PARTIAL}", c.path)).is_file()
        {
            c.unreadable = c.unreadable.and_then(|bytes| bytes.checked_add(more));
            return;
        }
        let next = being_copied(&self.tree);
        if let Some(Copying { path, unreadable: Some(bytes_unreadable) }) = self.copying.take()
            && more == 0
            && settled(&path)
            // Gone without its own name, it was given up, not finished.
            && self.tree.join(&path).is_file()
        {
            self.write(&Event::File { path: path.clone(), bytes_unreadable, complete: true });
            self.reported.insert(path, bytes_unreadable);
        }
        let certain = more == 0 && !self.unplaced;
        self.unplaced = next.is_none() && !certain;
        self.copying = next.map(|path| Copying { path, unreadable: certain.then_some(0) });
    }

    /// Those of the library's final results not reported yet. One reported
    /// that they do not name, or not as it was reported, stops the run: the
    /// worker was told something of it that is not so.
    fn unreported(&mut self, files: Vec<LibFile>) -> Result<Vec<LibFile>, Stopped> {
        let contradicted =
            |path: &str| Stopped { said: Some(format!("the result of {path:?} is not as it was reported during the copy")), ..Stopped::at(End::Failed) };
        let mut reported = std::mem::take(&mut self.reported);
        let mut rest = Vec::new();
        for file in files {
            match reported.remove(&file.path) {
                None => rest.push(file),
                Some(bytes) if file.complete && file.bytes_unreadable == bytes => {}
                Some(_) => return Err(contradicted(&file.path)),
            }
        }
        match reported.keys().next() {
            None => Ok(rest),
            Some(path) => Err(contradicted(path)),
        }
    }

    /// Each line is flushed as it is written. After a write error nothing
    /// more is written; the run reports the error at its end.
    fn write(&mut self, event: &Event) {
        if self.error.is_some() {
            return;
        }
        let line = event.line();
        if let Err(e) = self.out.write_all(line.as_bytes()).and_then(|()| self.out.flush()) {
            self.error = Some(e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A shared buffer the run writes into.
    #[derive(Clone, Default)]
    struct Out(Arc<Mutex<Vec<u8>>>);

    impl Write for Out {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Out {
        fn events(&self) -> Vec<Event> {
            let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
            text.lines().map(|l| Event::parse(l).unwrap_or_else(|| panic!("not an event: {l}"))).collect()
        }
    }

    /// Writes each file in full, the unreadable ones as zeros, as the
    /// library does with a range it cannot read: under its partial name, two
    /// halves with a report after each, then renamed. As the library does,
    /// it renames `AACS` when it is done.
    #[derive(Default)]
    struct FakeLibrary {
        files: Vec<(&'static str, u64, bool)>,
        stop: Option<Stopped>,
        /// Changes the final results.
        amend: Option<fn(&mut Vec<LibFile>)>,
    }

    impl Library for FakeLibrary {
        fn extract(&self, args: &Args, report: &Report) -> Result<Vec<LibFile>, Stopped> {
            for phase in [Phase::Opening, Phase::Scanning, Phase::Keys, Phase::Copying] {
                report.phase(phase);
            }
            let total = self.files.iter().map(|f| f.1).sum();
            let (mut done, mut lost) = (0, 0);
            let mut results = Vec::new();
            for &(path, length, unreadable) in &self.files {
                let file = args.into.join(path);
                let partial = args.into.join(format!("{path}{PARTIAL}"));
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                let half = length / 2;
                // The second half alone is unreadable.
                fs::write(&partial, vec![0x47; half as usize]).unwrap();
                done += half;
                report.unreadable(lost);
                report.progress(done, total);
                let byte = if unreadable { 0 } else { 0x47 };
                fs::OpenOptions::new().append(true).open(&partial).unwrap().write_all(&vec![byte; (length - half) as usize]).unwrap();
                done += length - half;
                let missed = if unreadable { length - half } else { 0 };
                lost += missed;
                report.unreadable(lost);
                report.progress(done, total);
                fs::rename(&partial, &file).unwrap();
                results.push(LibFile { path: path.into(), bytes_unreadable: missed, complete: true });
            }
            if self.stop.is_none() && args.into.join("AACS").is_dir() {
                fs::rename(args.into.join("AACS"), args.into.join("SCAA")).unwrap();
                for file in &mut results {
                    if let Some(rest) = file.path.strip_prefix("AACS/") {
                        file.path = format!("SCAA/{rest}");
                    }
                }
            }
            if let Some(amend) = self.amend {
                amend(&mut results);
            }
            match &self.stop {
                Some(stopped) => Err(stopped.clone()),
                None => Ok(results),
            }
        }
    }

    fn args(into: &Path) -> Args {
        Args { device: "/dev/sg-synthetic-fixture".into(), into: into.to_path_buf(), keydb: vec![], parent_pipe: false }
    }

    #[test]
    fn a_zero_filled_file_is_reported_damaged_though_full_length() {
        let dir = std::env::temp_dir().join(format!("scryer-optical-freemkv-{}-damaged", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let library = FakeLibrary {
            files: vec![("BDMV/STREAM/00001.m2ts", 4 * PROGRESS_STEP, false), ("BDMV/STREAM/00002.m2ts", 6_144, true)],
            ..FakeLibrary::default()
        };
        let out = Out::default();
        let err = Out::default();
        assert_eq!(run(&library, &args(&dir), out.clone(), err.clone()).unwrap(), End::Done);
        let damaged = dir.join("BDMV/STREAM/00002.m2ts");
        assert_eq!(fs::metadata(&damaged).unwrap().len(), 6_144);
        assert!(fs::read(&damaged).unwrap()[3_072..].iter().all(|&b| b == 0));
        let total = 4 * PROGRESS_STEP + 6_144;
        assert_eq!(
            out.events(),
            [
                Event::Phase { phase: Phase::Opening },
                Event::Phase { phase: Phase::Scanning },
                Event::Phase { phase: Phase::Keys },
                Event::Phase { phase: Phase::Copying },
                Event::Progress { done: 2 * PROGRESS_STEP, total },
                Event::Progress { done: 4 * PROGRESS_STEP, total },
                // The first look since the change of file is for bytes that
                // may be of either, so neither result is told before the end.
                Event::Unreadable { path: Some("BDMV/STREAM/00002.m2ts".into()) },
                Event::Progress { done: total, total },
                Event::File { path: "BDMV/STREAM/00001.m2ts".into(), bytes_unreadable: 0, complete: true },
                Event::File { path: "BDMV/STREAM/00002.m2ts".into(), bytes_unreadable: 3_072, complete: true },
                Event::End { end: End::Done, code: None },
            ]
        );
        assert!(err.0.lock().unwrap().is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_with_unreadable_bytes_is_named_once_while_it_is_copied() {
        let dir = std::env::temp_dir().join(format!("scryer-optical-freemkv-{}-named", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("BDMV/STREAM")).unwrap();
        let out = Out::default();
        let report = Report::new(out.clone(), &dir);
        let partial = |name: &str| dir.join(format!("BDMV/STREAM/{name}.partial"));
        fs::write(partial("00001.m2ts"), b"a").unwrap();
        for total in [0, 2_048, 2_048, 4_096] {
            report.unreadable(total);
        }
        fs::rename(partial("00001.m2ts"), dir.join("BDMV/STREAM/00001.m2ts")).unwrap();
        fs::write(partial("00002.m2ts"), b"b").unwrap();
        report.unreadable(4_096);
        report.unreadable(6_144);
        fs::remove_file(partial("00002.m2ts")).unwrap();
        report.unreadable(8_192);
        let named = |path: Option<&str>| Event::Unreadable { path: path.map(str::to_owned) };
        assert_eq!(out.events(), [named(Some("BDMV/STREAM/00001.m2ts")), named(Some("BDMV/STREAM/00002.m2ts")), named(None)]);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// An empty folder of the test's own.
    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("scryer-optical-freemkv-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn whole(path: &str, bytes_unreadable: u64) -> Event {
        Event::File { path: path.into(), bytes_unreadable, complete: true }
    }

    #[test]
    fn a_file_is_reported_once_it_is_done_and_before_the_next_one_s_progress() {
        const S: u64 = PROGRESS_STEP;
        let dir = folder("early");
        let library = FakeLibrary {
            files: vec![
                ("AACS/synthetic.inf", 2 * S, false),
                ("BDMV/STREAM/00001.m2ts", 2 * S, false),
                ("BDMV/STREAM/00002.m2ts", 2 * S, true),
                ("BDMV/STREAM/00003.m2ts", 2 * S, false),
            ],
            ..FakeLibrary::default()
        };
        let out = Out::default();
        assert_eq!(run(&library, &args(&dir), out.clone(), Out::default()).unwrap(), End::Done);
        let progress = |steps: u64| Event::Progress { done: steps * S, total: 8 * S };
        assert_eq!(
            out.events()[4..],
            [
                progress(1),
                progress(2),
                // Of the folder renamed at the end nothing is told here.
                progress(3),
                progress(4),
                whole("BDMV/STREAM/00001.m2ts", 0),
                progress(5),
                Event::Unreadable { path: Some("BDMV/STREAM/00002.m2ts".into()) },
                progress(6),
                whole("BDMV/STREAM/00002.m2ts", S),
                progress(7),
                progress(8),
                whole("SCAA/synthetic.inf", 0),
                whole("BDMV/STREAM/00003.m2ts", 0),
                Event::End { end: End::Done, code: None },
            ]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_final_result_that_contradicts_a_reported_file_fails_the_run() {
        let amendments: [fn(&mut Vec<LibFile>); 3] =
            [|files| files[0].bytes_unreadable = 2_048, |files| files[0].complete = false, |files| drop(files.remove(0))];
        for (i, amend) in amendments.into_iter().enumerate() {
            let dir = folder(&format!("contradicted-{i}"));
            let library = FakeLibrary {
                files: vec![("BDMV/STREAM/00001.m2ts", 2 * PROGRESS_STEP, false), ("BDMV/STREAM/00002.m2ts", 2 * PROGRESS_STEP, false)],
                amend: Some(amend),
                ..FakeLibrary::default()
            };
            let (out, err) = (Out::default(), Out::default());
            assert_eq!(run(&library, &args(&dir), out.clone(), err.clone()).unwrap(), End::Failed, "case {i}");
            let events = out.events();
            let files: Vec<_> = events.iter().filter(|e| matches!(e, Event::File { .. })).collect();
            assert_eq!(files, [&whole("BDMV/STREAM/00001.m2ts", 0)], "case {i}");
            assert_eq!(events.last(), Some(&Event::End { end: End::Failed, code: None }), "case {i}");
            assert!(!err.0.lock().unwrap().is_empty());
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn a_stopped_copy_reports_only_the_files_it_finished() {
        let dir = folder("cancelled");
        fs::create_dir_all(dir.join("BDMV")).unwrap();
        let out = Out::default();
        let report = Report::new(out.clone(), &dir);
        let partial = |name: &str| dir.join(format!("BDMV/{name}{PARTIAL}"));
        let progress = |steps: u64| Event::Progress { done: steps * PROGRESS_STEP, total: 9 * PROGRESS_STEP };
        let copied = |steps: u64| report.progress(steps * PROGRESS_STEP, 9 * PROGRESS_STEP);
        fs::write(partial("a"), b"a").unwrap();
        copied(1);
        // Short of a progress step the tree is not looked at.
        fs::rename(partial("a"), dir.join("BDMV/a")).unwrap();
        fs::write(partial("b"), b"b").unwrap();
        report.progress(PROGRESS_STEP + 1, 9 * PROGRESS_STEP);
        assert_eq!(out.events(), [progress(1)]);
        copied(2);
        // Taken away unfinished, it never got its own name.
        fs::remove_file(partial("b")).unwrap();
        copied(3);
        assert_eq!(out.events(), [progress(1), whole("BDMV/a", 0), progress(2), progress(3)]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_stopped_copy_ends_with_its_reason_and_no_file_results() {
        let dir = std::env::temp_dir().join(format!("scryer-optical-freemkv-{}-stopped", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let stop = Stopped { end: End::KeysMissing, code: Some(7000), said: Some("E7000: synthetic".into()) };
        let library = FakeLibrary { files: vec![("BDMV/STREAM/00001.m2ts", 2_048, false)], stop: Some(stop), ..FakeLibrary::default() };
        let (out, err) = (Out::default(), Out::default());
        assert_eq!(run(&library, &args(&dir), out.clone(), err.clone()).unwrap(), End::KeysMissing);
        assert_eq!(out.events()[4..], [Event::Progress { done: 2_048, total: 2_048 }, Event::End { end: End::KeysMissing, code: Some(7000) }]);
        // What the library said goes to standard error alone.
        assert_eq!(*err.0.lock().unwrap(), b"E7000: synthetic\n");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn arguments_are_typed_and_given_once() {
        let os = |a: &[&str]| a.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(
            parse_args(os(&["--device", "/dev/sg1", "--keydb", "/own/keydb.cfg", "--into", "/scratch/tree", "--keydb", "/scratch/keys/kf.cfg"])),
            Ok(Args {
                device: "/dev/sg1".into(),
                into: "/scratch/tree".into(),
                keydb: vec!["/own/keydb.cfg".into(), "/scratch/keys/kf.cfg".into()],
                parent_pipe: false
            }),
            "key files repeat, in order"
        );
        assert_eq!(parse_args(os(&["--into", "t", "--device", "d"])), Ok(Args { device: "d".into(), into: "t".into(), keydb: vec![], parent_pipe: false }));
        assert!(parse_args(os(&["--parent-pipe", "--into", "t", "--device", "d"])).unwrap().parent_pipe);
        let mut many = os(&["--device", "d", "--into", "t"]);
        many.extend((0..=MAX_KEY_FILES).flat_map(|i| [OsString::from("--keydb"), OsString::from(format!("k{i}"))]));
        assert_eq!(parse_args(many), Err("too many key files"));
        for bad in [
            &["--device", "d"][..],
            &["--into", "t"],
            &["--device", "d", "--into"],
            &["--device", "d", "--into", "t", "--device", "e"],
            &["--device", "d", "--into", "t", "--update"],
            &["--device", "", "--into", "t"],
            &["--device", "d", "--into", "t", "--keydb"],
            &["--device", "d", "--into", "t", "--keydb", ""],
            &["--device", "d", "--into", "t", "--parent-pipe", "--parent-pipe"],
        ] {
            assert!(parse_args(os(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_run_ends_when_the_parent_pipe_closes() {
        let (tx, rx) = std::sync::mpsc::channel();
        let (mut writer, reader) = pipe();
        let watching = watch_parent(reader, move || tx.send(()).unwrap()).unwrap();
        // Whatever the worker writes is read past; only the close counts.
        writer.write_all(b"still here").unwrap();
        writer.flush().unwrap();
        assert!(rx.try_recv().is_err());
        drop(writer);
        rx.recv().unwrap();
        watching.join().unwrap();
    }

    /// A pipe: its write end and its read end.
    fn pipe() -> (std::io::PipeWriter, std::io::PipeReader) {
        let (reader, writer) = std::io::pipe().unwrap();
        (writer, reader)
    }

    #[test]
    fn a_refusal_is_one_end_line() {
        let out = Out::default();
        refuse(out.clone()).unwrap();
        assert_eq!(out.events(), [Event::End { end: End::Usage, code: None }]);
    }
}
