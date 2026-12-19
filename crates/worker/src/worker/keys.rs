//! The operator's key files Scryer hands this worker
//! ([`scryer_transcode_link::keys`]), kept for FreeMKV beside any of the
//! worker's own.
//!
//! They live in `keys` inside the worker's own scratch folder, a private
//! folder. Each name is built here from the announced id and digest
//! ([`file_name`]); no name from Scryer is ever used. A file is fetched to
//! `<name>.part`, checked against its announced length and BLAKE3, and only
//! then renamed into place, so a file under its final name is one that
//! verified. When a set is announced, files under names of this form that
//! the set does not name are removed from this folder; nothing else in it,
//! and nothing outside it, is touched. The bytes are never logged.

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
}

/// Bring `dir` to the announced `files`: what is not named goes, what is
/// missing is fetched and verified. The files held, in announced order.
pub(super) async fn sync(dir: &Path, files: &[KeyFile], fetch: &dyn FetchKeys) -> (Vec<(String, PathBuf)>, Vec<(String, Missed)>) {
    let mut held = Vec::new();
    let mut missed = Vec::new();
    for f in files {
        let path = dir.join(file_name(f));
        // A file under its final name verified when it was written.
        let present = tokio::fs::symlink_metadata(&path).await.is_ok_and(|m| m.is_file() && m.len() == f.length);
        let got = if present { Ok(()) } else { fetch_one(&path, f, fetch).await };
        match got {
            Ok(()) => held.push((f.id.clone(), path)),
            Err(why) => missed.push((f.id.clone(), why)),
        }
    }
    (held, missed)
}

async fn fetch_one(path: &Path, f: &KeyFile, fetch: &dyn FetchKeys) -> Result<(), Missed> {
    let mut part = path.as_os_str().to_owned();
    part.push(PART);
    let part = PathBuf::from(part);
    let got = fetch_to(&part, f, fetch).await;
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

async fn fetch_to(part: &Path, f: &KeyFile, fetch: &dyn FetchKeys) -> Result<(), Missed> {
    let file = private_options().create(true).truncate(true).open(part).map_err(|_| Missed::Write)?;
    let mut file = tokio::fs::File::from_std(file);
    let mut hasher = blake3::Hasher::new();
    let mut offset = 0;
    while offset < f.length {
        let length = KEY_FILE_CHUNK.min(f.length - offset);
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

impl Worker {
    /// [`Push::KeyFiles`]: only with disc reading on. The newest set wins;
    /// one still being fetched is finished first.
    pub(super) fn take_key_files(self: &Arc<Self>, files: Vec<KeyFile>) {
        if self.inventory.is_none() {
            return self.log.debug("worker::keys", "key files were announced while disc reading is off; ignored");
        }
        let generation = self.key_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let me = self.clone();
        tokio::spawn(async move {
            let _one = me.key_sync.lock().await;
            if me.key_generation.load(Ordering::SeqCst) != generation {
                return;
            }
            let dir = me.cfg.scratch.join(KEYS_ROOT);
            let keep: HashSet<String> = files.iter().map(file_name).collect();
            let prepared = {
                let dir = dir.clone();
                tokio::task::spawn_blocking(move || private_dir(&dir).and_then(|()| prune(&dir, &keep))).await
            };
            match prepared {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => return me.log.warn("worker::keys", format!("the key file folder is not usable: {e}")),
                Err(_) => return,
            }
            let (held, missed) = sync(&dir, &files, &*me.links).await;
            for (_, why) in &missed {
                me.log.warn("worker::keys", format!("a key file Scryer handed was not taken: {why:?}"));
            }
            me.log.info("worker::keys", format!("holds {} of the {} key files Scryer handed", held.len(), files.len()));
            me.handed_keys.set(held.iter().map(|(_, p)| p.clone()).collect());
            me.notify(Notice::KeyFilesHeld { ids: held.into_iter().map(|(id, _)| id).collect() });
        });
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
        let (held, missed) = sync(&dir, &announced, &served).await;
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
        let (again, _) = sync(&dir, &announced, &served).await;
        assert_eq!(again, held);
        assert_eq!(served.fetches.load(Ordering::SeqCst), 4);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_corrupt_transfer_is_refused_and_leaves_nothing() {
        let dir = crate::testutil::temp("keys-corrupt");
        let (served, announced) = served(&[("k-1", b"synthetic key file one".to_vec()), ("k-2", b"synthetic key file two".to_vec())], &["k-1"]);
        let (held, missed) = sync(&dir, &announced, &served).await;
        assert_eq!(missed, [("k-1".to_string(), Missed::Mismatch)]);
        assert_eq!(held.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["k-2"]);
        assert_eq!(listing(&dir), [file_name(&announced[1])], "no partial or unverified file is left");
        let _ = std::fs::remove_dir_all(dir);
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
    fn names_come_from_the_worker_never_from_the_id() {
        let f = KeyFile::new("Weird-ID_1", b"x");
        let name = file_name(&f);
        assert!(ours(&name) && ours(&format!("{name}.part")));
        assert!(!name.contains("Weird"));
        assert_ne!(name, file_name(&KeyFile::new("weird-id_1", b"x")), "ids that differ in case get different names");
        assert!(!ours("kf-.cfg") && !ours(&name.replace(".cfg", ".txt")));
    }
}
