//! The files a disc's menu is drawn from, decrypted straight from the disc
//! before a read has copied them, for Scryer to draw the menu from
//! ([`scryer_transcode_link::menu_clips`]).
//!
//! A Blu-ray's clips are decrypted through MakeMKV's own library. The
//! library knows no DVD, whose menu files are often not scrambled at all and
//! are then read as they are. A scrambled one is taken from MakeMKV's image
//! of the disc, the one a read makes: it is written from the disc's start,
//! where the menus are, so it is stopped as soon as it holds them
//! ([`MakeMkv::start_of_image`]) and thrown away after the menu is out.
//!
//! The library starts `makemkvcon` itself and opening the disc can hang, so
//! none of it runs in the worker: the worker's executable is started again
//! as [`helper`] ([`helper::SUBCOMMAND`]) in a process tree of its own,
//! stopped at [`FETCH_BOUND`] and on a stop, and killed when it does not end
//! by itself or the fetch is dropped. The
//! helper opens the device, checks the disc is the one named, finds which
//! clips the menu opens ([`crate::menu`]) and loads the library
//! (`crate::decrypt`) only for the first of them, so a disc without such a menu
//! never starts it, and neither does a DVD.
//!
//! Beside a Blu-ray's clips it brings the files its Java menu is run from
//! ([`JavaFiles`]), when it has one, for the worker to run it. The disc has
//! them unscrambled, so they are read as they are: they need neither the
//! library nor a registration, and come whatever became of the clips.
//!
//! What it fetches has the bytes a backup of the disc has, and is still
//! never one of a read's files: there is no read yet to give it to, a long
//! clip is cut to its start, and a read's files are only what its own
//! reader wrote and its end verified.
use std::ffi::OsString;
use std::future::Future;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use scryer_transcode_link::checkin::Registration;
use scryer_transcode_link::menu_pages::MenuPagesFault;
use scryer_transcode_link::menu_clips::{MAX_MENU_CLIPS_BYTES, MenuClipsFault, decode};
use scryer_transcode_link::messages::PassEnd;
use tokio_util::sync::CancellationToken;

use crate::java_files::JavaFiles;
use crate::reader::DriveTarget;
use crate::reader::child::{Ran, Recording, reader_command, run_asked_to_end};
use crate::reader::makemkv::MakeMkv;

#[cfg(any(target_os = "linux", all(windows, target_pointer_width = "64"), test))]
mod device;
pub mod helper;

/// Whether the helper runs on this system.
const SUPPORTED: bool = cfg!(any(target_os = "linux", all(windows, target_pointer_width = "64")));

/// How long a fetch may take. Nearly all of it is the library opening the
/// disc, which took under half a minute where it was measured.
pub const FETCH_BOUND: Duration = Duration::from_secs(180);

/// How long the helper may take to close the disc once it has said how the
/// fetch ended.
const CLOSE_BOUND: Duration = Duration::from_secs(10);

/// How long a stopped helper may take to end what the library started and
/// itself, before it is killed.
const STOP_BOUND: Duration = Duration::from_secs(8);

/// The helper's own file in the run's folder.
const FRAME_FILE: &str = "menu-clips";

/// Its copy of the Java menu's files, beside that one.
const JAVA_FILE: &str = "menu-java-files";

/// The start of a DVD's image, in the run's folder.
const IMAGE_FILE: &str = "menu-image";

/// The furthest into a DVD a scrambled menu may reach to be decrypted ahead
/// of the read: MakeMKV writes some 2.5 MB of a disc a second, and its image
/// up to there takes the scratch. A menu further in waits for the read.
const MAX_IMAGE: u64 = 256 << 20;

/// Why a fetch brought nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchEnd {
    Fault(MenuClipsFault),
    /// The pass itself ended: a stop.
    Pass(PassEnd),
}

/// How a fetch ended.
#[derive(Debug)]
pub struct Fetched {
    /// The frame of the clips ([`scryer_transcode_link::menu_clips::encode`]).
    pub result: Result<Vec<u8>, FetchEnd>,
    /// The files the disc's Java menu is run from, or why they were not
    /// read, however the clips ended. `None` when the disc is not known to
    /// have such a menu.
    pub java: Option<Result<JavaFiles, MenuPagesFault>>,
    /// The end of what the helper wrote to standard error, for the log only.
    pub said: String,
}

impl Fetched {
    fn ended(end: FetchEnd) -> Self {
        Self { result: Err(end), java: None, said: String::new() }
    }

    fn fault(fault: MenuClipsFault) -> Self {
        Self::ended(FetchEnd::Fault(fault))
    }
}

pub type Fetch = Pin<Box<dyn Future<Output = Fetched> + Send>>;

/// Fetches the menu clips of the disc in a drive.
pub trait MenuClipFetcher: Send + Sync {
    /// `fingerprint` is the disc's, from its navigation; `dir` is the run's
    /// own folder. Ends soon after `cancel`.
    fn fetch(&self, drive: &DriveTarget, fingerprint: [u8; 32], dir: &Path, cancel: CancellationToken) -> Fetch;
}

/// [`MenuClipFetcher`] with the installed MakeMKV and the helper.
#[derive(Clone)]
pub struct LibraryFetcher {
    pub makemkv: Arc<MakeMkv>,
    /// The running worker's own executable.
    pub worker: PathBuf,
}

impl MenuClipFetcher for LibraryFetcher {
    fn fetch(&self, drive: &DriveTarget, fingerprint: [u8; 32], dir: &Path, cancel: CancellationToken) -> Fetch {
        self.fetch_on(SUPPORTED, FETCH_BOUND, drive, fingerprint, dir, cancel)
    }
}

impl LibraryFetcher {
    fn fetch_on(&self, supported: bool, bound: Duration, drive: &DriveTarget, fingerprint: [u8; 32], dir: &Path, cancel: CancellationToken) -> Fetch {
        if !supported {
            return Box::pin(async { Fetched::fault(MenuClipsFault::NotSupported) });
        }
        // The rule a read goes by, and the home it would run with.
        let (home, source) = self.makemkv.registration();
        let registered = source != Registration::None;
        let (into, image) = (dir.join(FRAME_FILE), dir.join(IMAGE_FILE));
        let folder = self.makemkv.executable.parent().map(Path::to_path_buf).unwrap_or_default();
        let mut args: Vec<OsString> = vec![helper::SUBCOMMAND.into(), drive.device.clone().into(), helper::hex(&fingerprint).into()];
        args.extend([into.clone().into(), image.clone().into()]);
        // Without a registration the library is not offered, and is missed
        // only where a clip has to be decrypted.
        if registered {
            args.extend(libraries(&folder).into_iter().map(OsString::from));
        }
        // The library starts `makemkvcon` by name, beside the one a read runs.
        let system: &[&str] = if cfg!(windows) { &[] } else { &["/usr/bin", "/bin"] };
        let path = std::env::join_paths(std::iter::once(folder.as_path()).chain(system.iter().map(Path::new))).unwrap_or_default();
        let env: Vec<(&'static str, PathBuf)> = home.into_iter().map(|h| ("HOME", h)).chain([("PATH", PathBuf::from(path))]).collect();
        let (makemkv, worker, drive) = (self.makemkv.clone(), self.worker.clone(), drive.clone());
        Box::pin(async move {
            let help = || helped(reader_command(&worker, &args, &env, true), Recording::of(&into, &drive.drive), bound, &into, &cancel);
            let (mut result, mut java, mut said) = help().await;
            if let Err(Unfetched::NeedsImage(reach)) = result {
                let (started, more) = if reach > MAX_IMAGE {
                    (Err(FetchEnd::Fault(MenuClipsFault::Scrambled)), String::new())
                } else if registered {
                    makemkv.start_of_image(&drive, &image, reach, bound, &cancel).await
                } else {
                    (Err(FetchEnd::Fault(MenuClipsFault::NoRegistration)), String::new())
                };
                said.push_str(&more);
                result = match started {
                    Ok(()) => {
                        let (result, again, more) = help().await;
                        said.push_str(&more);
                        java = java.or(again);
                        result
                    }
                    Err(end) => Err(Unfetched::Ended(end)),
                };
                let _ = tokio::fs::remove_file(&image).await;
            }
            let result = result.map_err(|end| match end {
                Unfetched::Ended(FetchEnd::Fault(MenuClipsFault::LibraryMissing)) if !registered => FetchEnd::Fault(MenuClipsFault::NoRegistration),
                Unfetched::Ended(end) => end,
                Unfetched::NeedsImage(_) => FetchEnd::Fault(MenuClipsFault::Scrambled),
            });
            Fetched { result, java, said }
        })
    }
}

/// Where MakeMKV's library may be, its `makemkvcon` being in `folder`. On
/// Windows both lie together, and the library is loaded from nowhere else.
fn libraries(folder: &Path) -> Vec<PathBuf> {
    if cfg!(windows) { vec![folder.join(helper::LIBRARY)] } else { vec![folder.join("../lib").join(helper::LIBRARY), helper::LIBRARY.into()] }
}

/// Why one run of the helper brought nothing.
enum Unfetched {
    Ended(FetchEnd),
    /// It has to run again beside the start of the disc's image, of at
    /// least this many bytes.
    NeedsImage(u64),
}

/// Run the helper as `cmd` within `bound`: the frame it left at `into`, the
/// Java menu's files it left beside it, and the end of what it wrote to
/// standard error.
async fn helped(
    cmd: tokio::process::Command,
    recording: Option<Recording>,
    bound: Duration,
    into: &Path,
    cancel: &CancellationToken,
) -> (Result<Vec<u8>, Unfetched>, Option<Result<JavaFiles, MenuPagesFault>>, String) {
    let stop = cancel.child_token();
    let (told, mut ended) = tokio::sync::watch::channel(None);
    let copied = std::sync::OnceLock::new();
    let (ran, said) = {
        let running = run_asked_to_end(cmd, recording, Some(STOP_BOUND), &stop, |line| {
            if told.borrow().is_none()
                && let Some(end) = helper::said(line)
            {
                told.send_replace(Some(end));
            }
            if let Some(java) = helper::said_java(line) {
                // The first is kept.
                let _ = copied.set(java);
            }
        });
        tokio::pin!(running);
        let closing = async {
            let heard = ended.wait_for(Option::is_some);
            if tokio::time::timeout(bound, heard).await.is_ok_and(|heard| heard.is_ok()) {
                tokio::time::sleep(CLOSE_BOUND).await;
            }
        };
        tokio::select! {
            ran = &mut running => ran,
            () = closing => {
                stop.cancel();
                running.await
            }
        }
    };
    let end = *told.borrow();
    let fault = |fault| Err(Unfetched::Ended(FetchEnd::Fault(fault)));
    let result = match (end, ran) {
        _ if cancel.is_cancelled() => Err(Unfetched::Ended(FetchEnd::Pass(PassEnd::PassCancelled))),
        (Some(helper::End::Done), _) => {
            let into = into.to_path_buf();
            let frame = tokio::task::spawn_blocking(move || taken(&into)).await.ok().flatten();
            frame.map_or_else(|| fault(MenuClipsFault::HelperFailed), Ok)
        }
        (Some(helper::End::Fault(end)), _) => fault(end),
        (Some(helper::End::NeedsImage(reach)), _) => Err(Unfetched::NeedsImage(reach)),
        (None, Ran::Cancelled) => fault(MenuClipsFault::TimedOut),
        (None, Ran::NotStarted | Ran::Overlong | Ran::Exited(_)) => fault(MenuClipsFault::HelperFailed),
    };
    let java = match copied.into_inner() {
        None => None,
        Some(Err(fault)) => Some(Err(fault)),
        Some(Ok(())) => {
            let path = into.with_file_name(JAVA_FILE);
            let read = tokio::task::spawn_blocking(move || java_taken(&path)).await.ok().flatten();
            Some(read.ok_or(MenuPagesFault::Other))
        }
    };
    (result, java, said)
}

/// The helper's copy of the Java menu's files, removed from the run's
/// folder; `None` when it is not one.
fn java_taken(path: &Path) -> Option<JavaFiles> {
    let files = JavaFiles::read(std::io::BufReader::new(std::fs::File::open(path).ok()?)).ok();
    let _ = std::fs::remove_file(path);
    files
}

/// The helper's frame, removed from the run's folder; `None` when it is not
/// one.
fn taken(path: &Path) -> Option<Vec<u8>> {
    let mut frame = Vec::new();
    std::fs::File::open(path).ok()?.take(MAX_MENU_CLIPS_BYTES + 1).read_to_end(&mut frame).ok()?;
    let _ = std::fs::remove_file(path);
    decode(&frame).ok()?;
    Some(frame)
}

#[cfg(any(test, feature = "optical-fake"))]
pub use fake::FakeMenuClips;

#[cfg(any(test, feature = "optical-fake"))]
mod fake {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::FakeGate;

    /// The test fetcher: gives the named files of the synthetic drive's
    /// folder, or a fault.
    #[derive(Debug, Clone, Default)]
    pub struct FakeMenuClips {
        pub clips: Vec<String>,
        pub fault: Option<MenuClipsFault>,
        /// Given beside the clips or the fault.
        pub java: Option<Result<JavaFiles, MenuPagesFault>>,
        /// Rung and waited for before it ends.
        pub gate: Option<FakeGate>,
        /// How many fetches were started.
        pub runs: Arc<AtomicU64>,
    }

    impl MenuClipFetcher for FakeMenuClips {
        fn fetch(&self, drive: &DriveTarget, _: [u8; 32], dir: &Path, cancel: CancellationToken) -> Fetch {
            // The real one writes its frame there.
            if !dir.is_dir() {
                return Box::pin(async { Fetched::fault(MenuClipsFault::HelperFailed) });
            }
            self.runs.fetch_add(1, Ordering::SeqCst);
            let (fake, root) = (self.clone(), drive.device.clone());
            Box::pin(async move {
                if let Some(gate) = &fake.gate {
                    gate.reached.notify_one();
                    tokio::select! {
                        () = cancel.cancelled() => return Fetched::ended(FetchEnd::Pass(PassEnd::PassCancelled)),
                        () = gate.open.notified() => {}
                    }
                }
                if let Some(fault) = fake.fault {
                    return Fetched { java: fake.java, ..Fetched::fault(fault) };
                }
                let clips: Option<Vec<(String, u64, Vec<u8>)>> =
                    fake.clips.into_iter().map(|path| std::fs::read(root.join(&path)).ok().map(|bytes| (path, bytes.len() as u64, bytes))).collect();
                let frame = clips.and_then(|clips| scryer_transcode_link::menu_clips::encode(&clips).ok());
                Fetched { result: frame.ok_or(FetchEnd::Fault(MenuClipsFault::ClipNotFound)), java: fake.java, said: String::new() }
            })
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::reader::makemkv::KeyHome;
    use crate::reader::test_support::{stand_in, target};

    fn fetcher(dir: &Path, worker: PathBuf) -> LibraryFetcher {
        let settings = dir.join("home/.MakeMKV");
        std::fs::create_dir_all(&settings).unwrap();
        std::fs::write(settings.join("settings.conf"), "app_Key = \"synthetic-fixture\"\n").unwrap();
        let makemkv = MakeMkv { executable: dir.join("bin/makemkvcon"), home: Some(dir.join("home")), stated_registered: true, keyed: KeyHome::default() };
        LibraryFetcher { makemkv: Arc::new(makemkv), worker }
    }

    async fn fetch(name: &str, body: &str, bound: Duration) -> (Fetched, PathBuf) {
        let (dir, worker) = stand_in(name, body);
        let run = dir.join("run");
        std::fs::create_dir_all(&run).unwrap();
        let fetched = fetcher(&dir, worker).fetch_on(true, bound, &target(), [7; 32], &run, CancellationToken::new()).await;
        (fetched, dir)
    }

    const LONG: Duration = Duration::from_secs(600);

    #[tokio::test]
    async fn the_helpers_frame_is_taken_and_removed() {
        let frame = scryer_transcode_link::menu_clips::encode(&[("BDMV/STREAM/00001.m2ts".into(), 4, b"clip".to_vec())]).unwrap();
        let bytes: String = frame.iter().map(|b| format!("\\{b:03o}")).collect();
        let body = format!("printf '%s\\n' \"$@\" \"$HOME\" \"$PATH\" > \"$0.args\"\nprintf '{bytes}' > \"$4\"\necho noise\necho MENU_CLIPS_DONE\n");
        let (fetched, dir) = fetch("menu-done", &body, LONG).await;
        assert_eq!(fetched.result.unwrap(), frame);
        assert_eq!(std::fs::read_dir(dir.join("run")).unwrap().count(), 0, "its frame and its record are gone");
        let args = std::fs::read_to_string(dir.join("menu-done.sh.args")).unwrap();
        let bin = dir.join("bin").display().to_string();
        let expected = [
            helper::SUBCOMMAND.to_owned(),
            "/dev/sr-synthetic-fixture".into(),
            "07".repeat(32),
            dir.join("run/menu-clips").display().to_string(),
            dir.join("run/menu-image").display().to_string(),
            format!("{bin}/../lib/libmmbd.so.0"),
            "libmmbd.so.0".into(),
            dir.join("home").display().to_string(),
            format!("{bin}:/usr/bin:/bin"),
        ];
        assert_eq!(args.lines().collect::<Vec<_>>(), expected);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Whatever became of the clips.
    #[tokio::test]
    async fn the_java_menus_files_are_taken_beside_any_end() {
        // One file, "BDMV/index.bdmv", of three bytes.
        let copy = "\\001\\000\\000\\000\\017\\000BDMV/index.bdmv\\003\\000\\000\\000\\000\\000\\000\\000abc";
        let java = |copy: &str, line: &str, end: &str| format!("printf '{copy}' > \"$(dirname \"$4\")/menu-java-files\"\necho {line}\necho {end}\n");
        for (name, body, expected) in [
            ("menu-java", java(copy, "JAVA_MENU_FILES_COPIED", "MENU_CLIPS_NO_MENU"), Ok(vec![("BDMV/index.bdmv".to_owned(), b"abc".to_vec())])),
            ("menu-java-cut", java("\\001", "JAVA_MENU_FILES_COPIED", "MENU_CLIPS_NO_MENU"), Err(MenuPagesFault::Other)),
            ("menu-java-long", "echo MENU_PAGES_FAILED_LIMIT_REACHED\necho MENU_CLIPS_NO_MENU\n".into(), Err(MenuPagesFault::LimitReached)),
        ] {
            let (fetched, dir) = fetch(name, &body, LONG).await;
            assert_eq!(fetched.result, Err(FetchEnd::Fault(MenuClipsFault::NoMenu)), "{name}");
            assert_eq!(fetched.java.unwrap().map(JavaFiles::into_files), expected, "{name}");
            assert_eq!(std::fs::read_dir(dir.join("run")).unwrap().count(), 0, "{name}: the copy is gone");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn every_other_end_of_the_helper_is_a_fault() {
        for (name, body, fault) in [
            ("menu-fault", "echo MENU_CLIPS_OPEN_FAILED\nexit 1\n", MenuClipsFault::OpenFailed),
            ("menu-silent", "echo MENU_CLIPS_FROM_ANOTHER_BUILD\n", MenuClipsFault::HelperFailed),
            ("menu-noframe", "echo MENU_CLIPS_DONE\n", MenuClipsFault::HelperFailed),
            ("menu-badframe", "echo bad > \"$4\"\necho MENU_CLIPS_DONE\n", MenuClipsFault::HelperFailed),
        ] {
            let (fetched, dir) = fetch(name, body, LONG).await;
            assert_eq!(fetched.result, Err(FetchEnd::Fault(fault)), "{name}");
            std::fs::remove_dir_all(dir).unwrap();
        }
        // One that never ends is killed at the bound.
        let (fetched, dir) = fetch("menu-hangs", "exec sleep 100000\n", Duration::from_millis(1)).await;
        assert_eq!(fetched.result, Err(FetchEnd::Fault(MenuClipsFault::TimedOut)));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_stopped_helper_ends_what_it_started_before_it_is_killed() {
        let (dir, worker) = stand_in("menu-stopped", "echo ready\ncat > /dev/null\n: > \"$0.ended\"\n");
        let stop = CancellationToken::new();
        let cmd = reader_command(&worker, &[], &[], true);
        let (ran, _) = run_asked_to_end(cmd, None, Some(LONG), &stop, |line| {
            if line.trim_end() == "ready" {
                stop.cancel();
            }
        })
        .await;
        assert!(matches!(ran, Ran::Cancelled), "{ran:?}");
        assert!(dir.join("menu-stopped.sh.ended").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn only_a_menu_to_decrypt_needs_a_registration() {
        let frame = scryer_transcode_link::menu_clips::encode(&[("VIDEO_TS/VTS_01_0.VOB".into(), 4, b"menu".to_vec())]).unwrap();
        let bytes: String = frame.iter().map(|b| format!("\\{b:03o}")).collect();
        for (name, body, expected) in [
            ("menu-free", format!("[ $# = 5 ] || exit 1\nprintf '{bytes}' > \"$4\"\necho MENU_CLIPS_DONE\n"), Ok(frame)),
            ("menu-library", "echo MENU_CLIPS_LIBRARY_MISSING\n".into(), Err(FetchEnd::Fault(MenuClipsFault::NoRegistration))),
            ("menu-image", "echo MENU_CLIPS_NEEDS_IMAGE 2048\n".into(), Err(FetchEnd::Fault(MenuClipsFault::NoRegistration))),
            ("menu-far", "echo MENU_CLIPS_NEEDS_IMAGE 268435457\n".into(), Err(FetchEnd::Fault(MenuClipsFault::Scrambled))),
        ] {
            let (dir, worker) = stand_in(name, &body);
            let with = fetcher(&dir, worker);
            let makemkv = MakeMkv { home: None, stated_registered: false, ..(*with.makemkv).clone() };
            let without = LibraryFetcher { makemkv: Arc::new(makemkv), ..with };
            assert_eq!(without.fetch_on(true, LONG, &target(), [7; 32], &dir, CancellationToken::new()).await.result, expected, "{name}");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// The helper finds the menu scrambled, and once MakeMKV has written
    /// that much of the image, which it would go on writing, finds it there.
    #[tokio::test]
    async fn a_scrambled_dvd_menu_is_taken_from_the_start_of_makemkvs_image() {
        const LISTING: &str = "echo 'DRV:0,2,999,12,\"DRIVE\",\"DISC\",\"/dev/sr-synthetic-fixture\"'\n";
        let frame = scryer_transcode_link::menu_clips::encode(&[("VIDEO_TS/VTS_01_0.VOB".into(), 4, b"menu".to_vec())]).unwrap();
        let bytes: String = frame.iter().map(|b| format!("\\{b:03o}")).collect();
        let helper = format!(
            "[ -e \"$5\" ] || {{ echo MENU_CLIPS_NEEDS_IMAGE 4096; exit 1; }}\n[ $(wc -c < \"$5\") -ge 4096 ] || exit 1\nprintf '{bytes}' > \"$4\"\necho MENU_CLIPS_DONE\n"
        );
        let write = "head -c 5000 /dev/zero > \"$into\"\n";
        for (name, backup, expected) in [
            ("menu-goes-on", format!("{write}echo 'PRGV:1,1,65536'\nexec sleep 100000\n"), Ok(frame.clone())),
            ("menu-short-disc", format!("{write}exit 0\n"), Ok(frame.clone())),
            ("menu-too-short", "head -c 4095 /dev/zero > \"$into\"\nexit 0\n".into(), Err(FetchEnd::Fault(MenuClipsFault::DecryptFailed))),
            ("menu-not-opened", "exit 1\n".into(), Err(FetchEnd::Fault(MenuClipsFault::DecryptFailed))),
        ] {
            let (dir, worker) = stand_in(name, &helper);
            let (bin, makemkvcon) =
                stand_in(&format!("{name}-bin"), &format!("case \"$*\" in *disc:9999*) {LISTING}exit 0;; esac\nfor into; do :; done\n{backup}"));
            let mut fetcher = fetcher(&dir, worker);
            fetcher.makemkv = Arc::new(MakeMkv { executable: makemkvcon, ..(*fetcher.makemkv).clone() });
            let run = dir.join("run");
            std::fs::create_dir_all(&run).unwrap();
            let fetched = fetcher.fetch_on(true, LONG, &target(), [7; 32], &run, CancellationToken::new()).await;
            assert_eq!(fetched.result, expected, "{name}");
            assert_eq!(std::fs::read_dir(run).unwrap().count(), 0, "{name}: the image is gone");
            std::fs::remove_dir_all(dir).unwrap();
            std::fs::remove_dir_all(bin).unwrap();
        }
    }

    #[tokio::test]
    async fn nothing_is_started_where_it_is_not_supported_or_stopped() {
        let (dir, worker) = stand_in("menu-unstarted", "touch \"$0.ran\"\n");
        let with = fetcher(&dir, worker);
        let run = |f: LibraryFetcher, supported| {
            let dir = dir.clone();
            async move { f.fetch_on(supported, LONG, &target(), [7; 32], &dir, CancellationToken::new()).await.result }
        };
        assert_eq!(run(with.clone(), false).await, Err(FetchEnd::Fault(MenuClipsFault::NotSupported)));
        let makemkv = MakeMkv { home: None, stated_registered: false, ..(*with.makemkv).clone() };
        let without = LibraryFetcher { makemkv: Arc::new(makemkv), ..with.clone() };
        assert_eq!(run(without, true).await, Err(FetchEnd::Fault(MenuClipsFault::HelperFailed)), "the helper is run: not every menu has to be decrypted");
        std::fs::remove_file(dir.join("menu-unstarted.sh.ran")).unwrap();
        let stopped = CancellationToken::new();
        stopped.cancel();
        assert_eq!(with.fetch_on(true, LONG, &target(), [7; 32], &dir, stopped).await.result, Err(FetchEnd::Pass(PassEnd::PassCancelled)));
        assert!(!dir.join("menu-unstarted.sh.ran").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
