//! The operator's key files Scryer hands this worker
//! ([`scryer_transcode_link::keys`]), kept for FreeMKV beside any of the
//! worker's own.
//!
//! They live in `keys` inside the worker's own scratch folder, a private
//! folder. Each name is built here from the announced id and digest
//! ([`file_name`]); no name from Scryer is ever used. A file is fetched to
//! `<name>.part`, checked against its announced length and BLAKE3, and only
//! then renamed into place, so a file under its final name is one that
//! verified, and one already there is hashed again before its first use in
//! a process. When a set is announced, files under names of this form that
//! the set does not name are removed from this folder; with disc reading
//! off, all of them are, at start-up and at an announcement
//! ([`remove_all`]). Nothing else in it, and nothing outside it, is
//! touched. The bytes are never logged.

use super::*;
use crate::cache::BoxFuture;
use crate::fsx::{private_options, sync_parent};
use scryer_transcode_link::keys::{KEY_FILE_CHUNK, KeyFile};
use tokio::io::AsyncWriteExt;

/// The key file folder inside the worker's scratch folder.
pub(super) const KEYS_ROOT: &str = "keys";
const PREFIX: &str = "kf-";
const SUFFIX: &str = ".cfg";
const PART: &str = ".part";

/// `kf-<32 hex of BLAKE3(id)>-<the file's BLAKE3>.cfg`: the same on every
/// file system, whatever the id's case.
pub(super) fn file_name(f: &KeyFile) -> String {
    let id = blake3::hash(f.id.as_bytes()).to_hex();
    format!("{PREFIX}{}-{}{SUFFIX}", &id[..32], f.blake3)
}

/// Whether `name` is one [`file_name`] builds, or its partial form.
fn ours(name: &str) -> bool {
    let name = name.strip_suffix(PART).unwrap_or(name);
    let hex = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    match name.strip_prefix(PREFIX).and_then(|n| n.strip_suffix(SUFFIX)) {
        Some(core) => core.split_once('-').is_some_and(|(id, digest)| hex(id, 32) && hex(digest, 64)),
        None => false,
    }
}

/// Remove from `dir` every entry under a name of ours that `keep` does
/// not hold. Folders and names of any other form are left as they are.
pub(super) fn prune(dir: &Path, keep: &HashSet<String>) -> std::io::Result<usize> {
    let mut removed = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
        if !ours(&name) || keep.contains(&name) || entry.file_type()?.is_dir() {
            continue;
        }
        match std::fs::remove_file(entry.path()) {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(removed)
}

/// Remove every key file of ours from the key file folder in `scratch`, for
/// a worker with disc reading off: it holds none. A folder that is not a
/// real folder of this user is not entered. How many were removed.
pub(super) fn remove_all(scratch: &Path) -> std::io::Result<usize> {
    let dir = scratch.join(KEYS_ROOT);
    match crate::fsx::check_owned_dir(&dir) {
        Ok(()) => prune(&dir, &HashSet::new()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e),
    }
}

/// Where the bytes of an announced key file come from.
pub(super) trait FetchKeys: Send + Sync {
    fn fetch<'a>(&'a self, id: &'a str, offset: u64, length: u64) -> BoxFuture<'a, anyhow::Result<Bytes>>;
}

impl FetchKeys for Links {
    fn fetch<'a>(&'a self, id: &'a str, offset: u64, length: u64) -> BoxFuture<'a, anyhow::Result<Bytes>> {
        Box::pin(async move {
            let link = self.current().ok_or_else(|| anyhow::anyhow!("no link"))?;
            link.key_file(id, offset, length).await
        })
    }
}

/// Why a file is not held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Missed {
    Fetch,
    Mismatch,
    Write,
    /// The scratch volume would be left under the operator's floor.
    NoRoom,
}

/// Whether the scratch volume takes this many bytes more. Asks the system,
/// so it blocks.
pub(super) type Room = Arc<dyn Fn(u64) -> bool + Send + Sync>;

/// The key file work of this process: one task at a time does it, and what
/// waits is the newest of what was asked for, never a line of it.
#[derive(Default)]
pub(super) struct KeyWork {
    next: Option<KeyTask>,
    running: bool,
}

enum KeyTask {
    /// Bring the folder to this set, announced as this generation.
    Sync { files: Vec<KeyFile>, generation: u64 },
    /// Disc reading is off: remove what an earlier process was handed.
    Clear,
}

/// Bring `dir` to the announced `files`: what is not named goes, what is
/// missing is fetched and verified. The files held, in announced order.
/// `verified` holds the names verified in this process: a file already
/// there is hashed once, before it is first used, and fetched again when it
/// does not match.
pub(super) async fn sync(
    dir: &Path,
    files: &[KeyFile],
    fetch: &dyn FetchKeys,
    verified: &Mutex<HashSet<String>>,
    room: &Room,
) -> (Vec<(String, PathBuf)>, Vec<(String, Missed)>) {
    let mut held = Vec::new();
    let mut missed = Vec::new();
    for f in files {
        let name = file_name(f);
        let path = dir.join(&name);
        let present = tokio::fs::symlink_metadata(&path).await.is_ok_and(|m| m.is_file() && m.len() == f.length);
        let checked = present && (verified.locked().contains(&name) || matches_digest(&path, f).await);
        let got = if checked { Ok(()) } else { fetch_one(&path, f, fetch, room).await };
        match got {
            Ok(()) => {
                verified.locked().insert(name);
                held.push((f.id.clone(), path));
            }
            Err(why) => missed.push((f.id.clone(), why)),
        }
    }
    (held, missed)
}

/// Whether the file at `path` is `f`'s length and BLAKE3, read without
/// following a link.
async fn matches_digest(path: &Path, f: &KeyFile) -> bool {
    let (path, length, digest) = (path.to_path_buf(), f.length, f.blake3.clone());
    let hashed = tokio::task::spawn_blocking(move || {
        let meta = std::fs::symlink_metadata(&path)?;
        if !meta.is_file() || meta.len() != length {
            return Ok(None);
        }
        let mut hasher = blake3::Hasher::new();
        std::io::copy(&mut std::io::Read::take(std::fs::File::open(&path)?, length + 1), &mut hasher)?;
        std::io::Result::Ok(Some(hasher.finalize()))
    })
    .await;
    matches!(hashed, Ok(Ok(Some(h))) if h.to_hex().as_str() == digest)
}

async fn fetch_one(path: &Path, f: &KeyFile, fetch: &dyn FetchKeys, room: &Room) -> Result<(), Missed> {
    let mut part = path.as_os_str().to_owned();
    part.push(PART);
    let part = PathBuf::from(part);
    let got = fetch_to(&part, f, fetch, room).await;
    let got = match got {
        Ok(()) => tokio::fs::rename(&part, path).await.map_err(|_| Missed::Write),
        Err(why) => Err(why),
    };
    if got.is_err() {
        let _ = tokio::fs::remove_file(&part).await;
    } else {
        let p = path.to_path_buf();
        let _ = tokio::task::spawn_blocking(move || sync_parent(&p)).await;
    }
    got
}

async fn fetch_to(part: &Path, f: &KeyFile, fetch: &dyn FetchKeys, room: &Room) -> Result<(), Missed> {
    let file = private_options().create(true).truncate(true).open(part).map_err(|_| Missed::Write)?;
    let mut file = tokio::fs::File::from_std(file);
    let mut hasher = blake3::Hasher::new();
    let mut offset = 0;
    while offset < f.length {
        let length = KEY_FILE_CHUNK.min(f.length - offset);
        let asked = room.clone();
        if !tokio::task::spawn_blocking(move || asked(length)).await.unwrap_or(false) {
            return Err(Missed::NoRoom);
        }
        let chunk = fetch.fetch(&f.id, offset, length).await.map_err(|_| Missed::Fetch)?;
        if chunk.len() as u64 != length {
            return Err(Missed::Fetch);
        }
        hasher.update(&chunk);
        file.write_all(&chunk).await.map_err(|_| Missed::Write)?;
        offset += length;
    }
    if hasher.finalize().to_hex().as_str() != f.blake3 {
        return Err(Missed::Mismatch);
    }
    file.sync_all().await.map_err(|_| Missed::Write)
}

/// How many times a set's missing files are fetched again after the first
/// try, each on a later link to the core.
pub(super) const KEY_RETRIES: u32 = 5;

/// The last set Scryer announced and how far this worker got with it.
pub(super) struct KeySet {
    files: Vec<KeyFile>,
    /// The ids held, in announced order; `None` until the first sync ends.
    held: Option<Vec<String>>,
    /// Syncs that ended with a file missing.
    failed: u32,
    /// Links that came up since the last sync.
    links: u32,
}

impl KeySet {
    /// Whether a link coming up now should fetch the missing files again:
    /// the 1st, 2nd, 4th, 8th and 16th link after the first failure, then
    /// never, until Scryer announces a set again.
    fn due(&self) -> bool {
        let missing = self.held.as_ref().is_some_and(|h| h.len() < self.files.len());
        missing && (1..=KEY_RETRIES).contains(&self.failed) && self.links >= 1 << (self.failed - 1)
    }
}

impl Worker {
    /// The ids held of the last set announced, for the check-in.
    pub(super) fn key_files_held(&self) -> Option<Vec<String>> {
        self.key_set.locked().as_ref().and_then(|k| k.held.clone())
    }

    /// [`Push::KeyFiles`]: only with disc reading on. The newest set wins;
    /// one still being fetched is finished first, and one waiting for that
    /// is dropped.
    pub(super) fn take_key_files(self: &Arc<Self>, files: Vec<KeyFile>) {
        if self.inventory.is_none() {
            self.log.debug("worker::keys", "key files were announced while disc reading is off; none are taken");
            return self.remove_key_files_while_off();
        }
        // Until the new set is synced, the check-in names what is still
        // held of the old one and the new one names too.
        let mut set = self.key_set.locked();
        let held = set.take().and_then(|k| k.held).map(|h| h.into_iter().filter(|id| files.iter().any(|f| &f.id == id)).collect());
        *set = Some(KeySet { files: files.clone(), held, failed: 0, links: 0 });
        // Under the lock, so a retry of the old set cannot come after it.
        self.sync_key_files(files);
    }

    /// With disc reading off the worker holds no key file, and its
    /// check-in says so (`optical_off`): remove any an earlier process with
    /// disc reading on left, by the names this worker builds.
    pub(super) fn remove_key_files_while_off(self: &Arc<Self>) {
        let mut work = self.key_work.locked();
        work.next = Some(KeyTask::Clear);
        self.run_key_work(&mut work);
    }

    async fn clear_key_files(&self) {
        let scratch = self.cfg.scratch.clone();
        match tokio::task::spawn_blocking(move || remove_all(&scratch)).await {
            Ok(Ok(0)) | Err(_) => {}
            Ok(Ok(n)) => self.log.info("worker::keys", format!("disc reading is off: removed {n} key files Scryer handed earlier")),
            Ok(Err(e)) => self.log.warn("worker::keys", format!("disc reading is off, and the key file folder could not be cleared: {e}")),
        }
    }

    /// Start the task that does the key file work, unless it runs: then it
    /// takes what waits when it is done with what it does. It ends when
    /// nothing waits, or at shutdown; a partial file it leaves then goes at
    /// the next sync.
    fn run_key_work(self: &Arc<Self>, work: &mut KeyWork) {
        if std::mem::replace(&mut work.running, true) {
            return;
        }
        let me = self.clone();
        tokio::spawn(async move {
            loop {
                let task = {
                    let mut work = me.key_work.locked();
                    let next = work.next.take().filter(|_| !me.shutdown.is_cancelled());
                    let Some(task) = next else {
                        work.running = false;
                        return;
                    };
                    task
                };
                let done = async {
                    match task {
                        KeyTask::Sync { files, generation } => me.sync_key_set(files, generation).await,
                        KeyTask::Clear => me.clear_key_files().await,
                    }
                };
                tokio::select! {
                    () = done => {}
                    _ = me.shutdown.cancelled() => {}
                }
            }
        });
    }

    /// At each link to the core: fetch again what the last set is missing,
    /// when [`KeySet::due`]. Nothing runs between links.
    pub(super) fn retry_key_files(self: &Arc<Self>) {
        let mut set = self.key_set.locked();
        let Some(k) = set.as_mut() else { return };
        k.links = k.links.saturating_add(1);
        if !k.due() {
            return;
        }
        k.links = 0;
        self.log.debug("worker::keys", "fetching the missing key files again");
        self.sync_key_files(k.files.clone());
    }

    /// Sync to `files` next, in place of any set still waiting.
    fn sync_key_files(self: &Arc<Self>, files: Vec<KeyFile>) {
        let mut work = self.key_work.locked();
        let generation = self.key_generation.fetch_add(1, Ordering::SeqCst) + 1;
        work.next = Some(KeyTask::Sync { files, generation });
        self.run_key_work(&mut work);
    }

    /// Whether the scratch volume stays above the operator's floor with this
    /// many bytes more. One whose free space cannot be told takes them.
    fn key_room(&self) -> Room {
        let (scratch, floor) = (self.cfg.scratch.clone(), self.cfg.scratch_floor_bytes);
        Arc::new(move |need| sysinfo::disk_space(&scratch).is_none_or(|(_, free)| free >= floor.saturating_add(need)))
    }

    async fn sync_key_set(&self, files: Vec<KeyFile>, generation: u64) {
        let dir = self.cfg.scratch.join(KEYS_ROOT);
        let keep: HashSet<String> = files.iter().map(file_name).collect();
        let prepared = {
            let dir = dir.clone();
            tokio::task::spawn_blocking(move || private_dir(&dir).and_then(|()| prune(&dir, &keep))).await
        };
        let (held, missed) = match prepared {
            Ok(Ok(_)) => sync(&dir, &files, &*self.links, &self.key_verified, &self.key_room()).await,
            Ok(Err(e)) => {
                self.log.warn("worker::keys", format!("the key file folder is not usable: {e}"));
                (Vec::new(), files.iter().map(|f| (f.id.clone(), Missed::Write)).collect())
            }
            Err(_) => return,
        };
        for (_, why) in &missed {
            self.log.warn("worker::keys", format!("a key file Scryer handed was not taken: {why:?}"));
        }
        self.log.info("worker::keys", format!("holds {} of the {} key files Scryer handed", held.len(), files.len()));
        let ids: Vec<String> = held.iter().map(|(id, _)| id.clone()).collect();
        if let Some(k) = self.key_set.locked().as_mut()
            && self.key_generation.load(Ordering::SeqCst) == generation
        {
            k.held = Some(ids.clone());
            k.failed = if missed.is_empty() { 0 } else { k.failed.saturating_add(1) };
        }
        self.handed_keys.set(held.into_iter().map(|(_, p)| p).collect());
        self.notify(Notice::KeyFilesHeld { ids });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// Serves `files` by id, corrupting one byte of the ids in `corrupt`,
    /// and counts the fetches.
    struct Served {
        files: HashMap<String, Vec<u8>>,
        corrupt: HashSet<String>,
        fetches: AtomicUsize,
    }

    impl FetchKeys for Served {
        fn fetch<'a>(&'a self, id: &'a str, offset: u64, length: u64) -> BoxFuture<'a, anyhow::Result<Bytes>> {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            let mut part = self.files[id][offset as usize..(offset + length) as usize].to_vec();
            if self.corrupt.contains(id) && offset == 0 {
                part[0] ^= 1;
            }
            Box::pin(async move { Ok(Bytes::from(part)) })
        }
    }

    fn served(files: &[(&str, Vec<u8>)], corrupt: &[&str]) -> (Served, Vec<KeyFile>) {
        let announced = files.iter().map(|(id, data)| KeyFile::new(*id, data)).collect();
        let files = files.iter().map(|(id, d)| (id.to_string(), d.clone())).collect();
        (Served { files, corrupt: corrupt.iter().map(|s| s.to_string()).collect(), fetches: AtomicUsize::new(0) }, announced)
    }

    /// A volume with room for everything.
    fn roomy() -> Room {
        Arc::new(|_| true)
    }

    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn announced_files_are_fetched_in_chunks_verified_and_kept() {
        let dir = crate::testutil::temp("keys-fetch");
        // Larger than one chunk, so it takes three fetches.
        let big: Vec<u8> = (0..(2 * KEY_FILE_CHUNK + 5)).map(|i| (i % 251) as u8).collect();
        let (served, announced) = served(&[("k-1", b"synthetic key file one".to_vec()), ("k-2", big.clone())], &[]);
        let (held, missed) = sync(&dir, &announced, &served, &Mutex::default(), &roomy()).await;
        assert!(missed.is_empty());
        assert_eq!(held.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["k-1", "k-2"]);
        assert_eq!(served.fetches.load(Ordering::SeqCst), 4);
        assert_eq!(std::fs::read(&held[1].1).unwrap(), big);
        assert_eq!(listing(&dir), {
            let mut names: Vec<String> = announced.iter().map(file_name).collect();
            names.sort();
            names
        });
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&held[0].1).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // Held files are not fetched again.
        let (again, _) = sync(&dir, &announced, &served, &Mutex::default(), &roomy()).await;
        assert_eq!(again, held);
        assert_eq!(served.fetches.load(Ordering::SeqCst), 4);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_corrupt_transfer_is_refused_and_leaves_nothing() {
        let dir = crate::testutil::temp("keys-corrupt");
        let (served, announced) = served(&[("k-1", b"synthetic key file one".to_vec()), ("k-2", b"synthetic key file two".to_vec())], &["k-1"]);
        let (held, missed) = sync(&dir, &announced, &served, &Mutex::default(), &roomy()).await;
        assert_eq!(missed, [("k-1".to_string(), Missed::Mismatch)]);
        assert_eq!(held.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["k-2"]);
        assert_eq!(listing(&dir), [file_name(&announced[1])], "no partial or unverified file is left");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_file_that_would_go_under_the_floor_is_dropped_part_way() {
        let dir = crate::testutil::temp("keys-floor");
        let big = vec![7u8; 2 * KEY_FILE_CHUNK as usize + 5];
        let (served, announced) = served(&[("k-1", big), ("k-2", b"small".to_vec())], &[]);
        // Room for one chunk and the small file.
        let left = Mutex::new(KEY_FILE_CHUNK + 5);
        let room: Room = Arc::new(move |need| {
            let mut left = left.locked();
            let fits = need <= *left;
            if fits {
                *left -= need;
            }
            fits
        });
        let (held, missed) = sync(&dir, &announced, &served, &Mutex::default(), &room).await;
        assert_eq!(missed, [("k-1".to_string(), Missed::NoRoom)]);
        assert_eq!(held.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["k-2"]);
        assert_eq!(served.fetches.load(Ordering::SeqCst), 2, "nothing is fetched that cannot be kept");
        assert_eq!(listing(&dir), [file_name(&announced[1])], "the partial file is gone");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sets_announced_while_one_is_fetched_leave_only_the_newest_waiting() {
        use crate::worker::lifecycle_tests::{answer, link_pair, worker};
        const BOUND: Duration = Duration::from_secs(120);
        let (worker, mut notices, stop, dir) = worker("keys-newest", |cfg| cfg.scratch_floor_bytes = 0).await;
        // Disc reading is off here: let the clearing at the start end.
        let idle = async {
            while worker.key_work.locked().running {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(BOUND, idle).await.unwrap();
        let (link, mut asked) = link_pair().await;
        worker.links.set(Some(link));
        let set = |n: u32| vec![KeyFile::new(format!("k-{n}"), b"x")];
        worker.sync_key_files(set(0));
        let (first, respond) = tokio::time::timeout(BOUND, asked.recv()).await.unwrap().unwrap();
        assert!(first.uri().path().contains("k-0"), "{}", first.uri());
        for n in 1..=500 {
            worker.sync_key_files(set(n));
        }
        {
            let work = worker.key_work.locked();
            assert!(work.running && matches!(&work.next, Some(KeyTask::Sync { files, .. }) if *files == set(500)));
        }
        answer(respond, 404);
        let (last, respond) = tokio::time::timeout(BOUND, asked.recv()).await.unwrap().unwrap();
        assert!(last.uri().path().contains("k-500"), "{}", last.uri());
        answer(respond, 404);
        for _ in 0..2 {
            tokio::time::timeout(BOUND, notices.recv()).await.unwrap().unwrap();
        }
        tokio::time::timeout(BOUND, async {
            while worker.key_work.locked().running {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(asked.try_recv().is_err() && notices.try_recv().is_err());
        stop.cancel();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_file_already_there_is_hashed_once_before_use_and_fetched_again_when_wrong() {
        let dir = crate::testutil::temp("keys-reverify");
        let (served, announced) = served(&[("k-1", b"synthetic key file one".to_vec())], &[]);
        let path = dir.join(file_name(&announced[0]));
        // Left by an earlier process: the right name and length, other bytes.
        std::fs::write(&path, b"synthetic key file ONE").unwrap();
        let verified = Mutex::default();
        let (held, missed) = sync(&dir, &announced, &served, &verified, &roomy()).await;
        assert!(missed.is_empty());
        assert_eq!(held[0].1, path);
        assert_eq!(std::fs::read(&path).unwrap(), b"synthetic key file one", "fetched again");
        assert_eq!(served.fetches.load(Ordering::SeqCst), 1);
        // A process that starts again checks it once, and fetches nothing.
        let verified = Mutex::default();
        sync(&dir, &announced, &served, &verified, &roomy()).await;
        assert_eq!(served.fetches.load(Ordering::SeqCst), 1);
        // Once verified in this process, it is not read again.
        std::fs::write(&path, b"synthetic key file TWO").unwrap();
        sync(&dir, &announced, &served, &verified, &roomy()).await;
        assert_eq!(served.fetches.load(Ordering::SeqCst), 1);
        assert_eq!(std::fs::read(&path).unwrap(), b"synthetic key file TWO");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn with_disc_reading_off_every_key_file_of_ours_goes_and_nothing_else() {
        let scratch = crate::testutil::temp("keys-off");
        assert_eq!(remove_all(&scratch).unwrap(), 0, "no folder, nothing to do");
        let dir = scratch.join(KEYS_ROOT);
        std::fs::create_dir(&dir).unwrap();
        let ours = [KeyFile::new("k-1", b"one"), KeyFile::new("k-2", b"two")];
        for f in &ours {
            std::fs::write(dir.join(file_name(f)), b"x").unwrap();
        }
        std::fs::write(dir.join(format!("{}.part", file_name(&ours[0]))), b"x").unwrap();
        let neighbours = ["keydb.cfg", "kf-short-name.cfg"];
        for n in neighbours {
            std::fs::write(dir.join(n), b"operator").unwrap();
        }
        std::fs::write(scratch.join(file_name(&ours[0])), b"outside the folder").unwrap();
        assert_eq!(remove_all(&scratch).unwrap(), 3);
        assert_eq!(listing(&dir), neighbours);
        assert!(scratch.join(file_name(&ours[0])).exists());
        // A key folder that is a link is not entered.
        #[cfg(unix)]
        {
            let other = crate::testutil::temp("keys-off-other");
            std::fs::write(other.join(file_name(&ours[0])), b"x").unwrap();
            std::fs::remove_dir_all(&dir).unwrap();
            std::os::unix::fs::symlink(&other, &dir).unwrap();
            assert!(remove_all(&scratch).is_err());
            assert!(other.join(file_name(&ours[0])).exists());
            let _ = std::fs::remove_dir_all(other);
        }
        let _ = std::fs::remove_dir_all(scratch);
    }

    #[test]
    fn removing_unannounced_files_leaves_their_neighbours() {
        let dir = crate::testutil::temp("keys-prune");
        let kept = KeyFile::new("k-1", b"one");
        let gone = KeyFile::new("k-2", b"two");
        std::fs::write(dir.join(file_name(&kept)), b"one").unwrap();
        std::fs::write(dir.join(file_name(&gone)), b"two").unwrap();
        std::fs::write(dir.join(format!("{}.part", file_name(&gone))), b"t").unwrap();
        // Neighbours: names of another form, a near miss, and a folder
        // under a name of ours.
        let near = file_name(&gone).replacen("-", "-0", 2);
        let neighbours = ["keydb.cfg", "notes.txt", "kf-short-name.cfg", near.as_str()];
        for n in neighbours {
            std::fs::write(dir.join(n), b"operator").unwrap();
        }
        let folder = file_name(&KeyFile::new("k-3", b"three"));
        std::fs::create_dir(dir.join(&folder)).unwrap();
        let removed = prune(&dir, &HashSet::from([file_name(&kept)])).unwrap();
        assert_eq!(removed, 2);
        let mut expected: Vec<String> = neighbours.iter().map(|n| n.to_string()).chain([file_name(&kept), folder]).collect();
        expected.sort();
        assert_eq!(listing(&dir), expected);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_files_are_retried_on_the_1st_2nd_4th_8th_and_16th_link() {
        let files = vec![KeyFile::new("k-1", b"one"), KeyFile::new("k-2", b"two")];
        let mut k = KeySet { files, held: Some(vec!["k-1".into()]), failed: 1, links: 0 };
        let mut retried_at = Vec::new();
        for link in 1..=64u32 {
            k.links += 1;
            if k.due() {
                retried_at.push(link);
                k.links = 0;
                k.failed += 1;
            }
        }
        assert_eq!(retried_at, [1, 3, 7, 15, 31], "each wait twice the one before, five retries in all");
        k.held = Some(vec!["k-1".into(), "k-2".into()]);
        k.failed = 1;
        k.links = 8;
        assert!(!k.due(), "nothing missing, nothing fetched");
        k.held = None;
        assert!(!k.due(), "a first sync still under way is not retried");
        k.held = Some(Vec::new());
        k.failed = 0;
        assert!(!k.due(), "a new set not yet synced is not retried");
    }

    #[test]
    fn names_come_from_the_worker_never_from_the_id() {
        let f = KeyFile::new("Weird-ID_1", b"x");
        let name = file_name(&f);
        assert!(ours(&name) && ours(&format!("{name}.part")));
        assert!(!name.contains("Weird"));
        assert_ne!(name, file_name(&KeyFile::new("weird-id_1", b"x")), "ids that differ in case get different names");
        assert!(!ours("kf-.cfg") && !ours(&name.replace(".cfg", ".txt")));
    }
}
