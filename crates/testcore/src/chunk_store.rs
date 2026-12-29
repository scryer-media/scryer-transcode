//! The core's side of [`scryer_transcode_link::chunks`]: the files of disc
//! reads, received chunk by chunk and kept across runs, jobs and restarts.
//!
//! A read is one folder named by its [`ReadId`]. File `index` of it is
//! `<index>.part` while chunks are missing and `<index>.done` once accepted,
//! beside `<index>.map`, the [`ChunkMap`] of the chunks verified on the disk,
//! and `<index>.said`, what reports said of how well it was read
//! ([`AcceptedFile`]). Nothing else is known of a file, so a store opened again
//! on the same folder answers as the one before it did. The functions block.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use scryer_transcode_link::accept::{ChunkWrite, HeldFile};
use scryer_transcode_link::chunks::{AcceptedFile, ChunkMap, FileSize, Hash, ReadId};
use scryer_transcode_link::{ErrorKind, LinkError, blake3_digest};

/// What became of a chunk that was sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stored {
    /// Written and verified on the disk.
    Written,
    /// Held already with the same hash: nothing was written.
    Held,
}

pub struct ChunkStore {
    root: PathBuf,
    /// One change at a time, and the whole of a finish. A lease admits one
    /// writer per chunk, but the writer of a lease that ended may still be at
    /// work when the next run's begins: it waits here and is then refused.
    turn: Mutex<()>,
}

/// A file with the store's lock held: nothing of it changes until this is
/// dropped.
pub struct Locked<'a> {
    store: &'a ChunkStore,
    read: ReadId,
    index: u32,
    _turn: MutexGuard<'a, ()>,
}

/// The store's own trouble, as the worker hears it: it stops, and keeps what
/// it has.
pub(crate) fn failed(e: io::Error) -> LinkError {
    let kind = match e.kind() {
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => ErrorKind::StoreFull,
        _ => ErrorKind::StoreFailed,
    };
    LinkError::new(kind, format!("the chunk store: {}", e.kind()))
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Cut the file at `path`, when there is one, to `size` bytes. It is longer
/// only by chunks sent before its size was known.
fn cut(path: &Path, size: u64) -> io::Result<()> {
    let file = match OpenOptions::new().write(true).open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        file => file?,
    };
    if file.metadata()?.len() > size {
        file.set_len(size)?;
        file.sync_all()?;
    }
    Ok(())
}

/// Make the names in `dir` as they are now survive a crash.
#[cfg(unix)]
fn sync_names(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Windows has no such sync: NTFS journals its names in order.
#[cfg(not(unix))]
fn sync_names(_dir: &Path) -> io::Result<()> {
    Ok(())
}

impl ChunkStore {
    pub fn open(root: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&root)?;
        Ok(Self { root, turn: Mutex::default() })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn folder(&self, read: ReadId) -> PathBuf {
        self.root.join(read.to_string())
    }

    fn file(&self, read: ReadId, index: u32, kind: &str) -> PathBuf {
        self.folder(read).join(format!("{index}.{kind}"))
    }

    /// The chunks of file `index` that are held, when it is of this size or
    /// the size is not known on one side. Only a map that is not there, is no
    /// map or is of another size says that none are; one that cannot be read
    /// is an error.
    pub fn held(&self, read: ReadId, index: u32, size: FileSize) -> Result<Option<ChunkMap>, LinkError> {
        Ok(self.kept(read, index)?.and_then(|map| map.stated(size)))
    }

    /// The map of file `index` as it was last kept.
    fn kept(&self, read: ReadId, index: u32) -> Result<Option<ChunkMap>, LinkError> {
        match fs::read(self.file(read, index, "map")) {
            Ok(bytes) => Ok(ChunkMap::decode(&bytes)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(failed(e)),
        }
    }

    /// Keep `map`: once this returns, a crash leaves this map and not the one
    /// before it, so the bytes it no longer names may be overwritten.
    fn keep(&self, read: ReadId, index: u32, map: &ChunkMap) -> io::Result<()> {
        self.replace(read, index, "map", &map.encode())
    }

    fn replace(&self, read: ReadId, index: u32, kind: &str, data: &[u8]) -> io::Result<()> {
        let tmp = self.file(read, index, "tmp");
        let mut f = File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        fs::rename(tmp, self.file(read, index, kind))?;
        sync_names(&self.folder(read))
    }

    /// The BLAKE3 file `index` was accepted by, when it is accepted.
    fn accepted_by(&self, read: ReadId, index: u32) -> io::Result<Option<Hash>> {
        let done = match fs::metadata(self.file(read, index, "done")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            r => r?,
        };
        if done.len() == 0 {
            return Ok(Some(blake3_digest(&[])));
        }
        Ok(ChunkMap::decode(&fs::read(self.file(read, index, "map"))?).and_then(|m| m.root()))
    }

    /// Store what a report says of the files of `read` it was sent for, before
    /// it is answered. It counts for a file accepted by the same BLAKE3, and is
    /// joined to what was said of those bytes before.
    pub fn note(&self, read: ReadId, said: &[AcceptedFile]) -> Result<(), LinkError> {
        let _turn = self.turn.lock().unwrap();
        for new in said {
            if self.accepted_by(read, new.index).map_err(failed)? != Some(new.blake3) {
                continue;
            }
            let earlier = self.record(read, new.index).map_err(failed)?;
            let joined = earlier.map_or(*new, |earlier| new.after(&earlier));
            if earlier != Some(joined) {
                let json = serde_json::to_vec(&joined).map_err(|e| failed(e.into()))?;
                self.replace(read, new.index, "said", &json).map_err(failed)?;
            }
        }
        Ok(())
    }

    fn record(&self, read: ReadId, index: u32) -> io::Result<Option<AcceptedFile>> {
        match fs::read(self.file(read, index, "said")) {
            Ok(json) => Ok(serde_json::from_slice(&json).ok()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// How well accepted file `index` was read. `None`: it is not accepted, or
    /// nobody said, and it is not to be taken for a good one.
    pub fn said(&self, read: ReadId, index: u32) -> io::Result<Option<AcceptedFile>> {
        let accepted = self.accepted_by(read, index)?;
        Ok(self.record(read, index)?.filter(|said| Some(said.blake3) == accepted))
    }

    /// An accepted file whose bytes the run that now holds the read is about
    /// to replace is in progress again. The one way back from accepted.
    fn reopen(&self, read: ReadId, index: u32) -> io::Result<()> {
        match fs::rename(self.file(read, index, "done"), self.file(read, index, "part")) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Verify `data`, write it, verify it again as the disk has it, and note
    /// it in the map. `admitted` is the chunk's leave to be written, which
    /// counts only if it still stands once the store's lock is held.
    #[allow(clippy::too_many_arguments)]
    pub fn store(&self, admitted: &ChunkWrite, read: ReadId, index: u32, size: FileSize, chunk: u32, hash: Hash, data: &[u8]) -> Result<Stored, LinkError> {
        let changed = || LinkError::new(ErrorKind::ChunkMismatch, format!("chunk {chunk} is not what its hash says"));
        if size.hash(chunk, data) != Some(hash) {
            return Err(changed());
        }
        let _turn = self.turn.lock().unwrap();
        admitted.stands()?;
        let kept = self.kept(read, index)?;
        let mut stated_anew = kept.as_ref().is_some_and(|map| map.size() != size);
        let mut map = match kept.and_then(|map| map.stated(size)) {
            Some(map) => map,
            None => {
                // New, or of another size: the map goes before its bytes do.
                for kind in ["map", "part", "done"] {
                    remove(&self.file(read, index, kind)).map_err(failed)?;
                }
                stated_anew = false;
                ChunkMap::of(size).ok_or_else(changed)?
            }
        };
        if map.get(chunk) == Some(hash) {
            return Ok(Stored::Held);
        }
        let mut write = || -> io::Result<bool> {
            if !self.folder(read).is_dir() {
                fs::create_dir_all(self.folder(read))?;
                sync_names(&self.root)?;
            }
            self.reopen(read, index)?;
            // The map kept names neither the chunk nor, once it is of another
            // size, what this one may overwrite.
            if stated_anew || map.get(chunk).is_some() {
                map.set(chunk, None);
                self.keep(read, index, &map)?;
            }
            let (offset, _) = size.span(chunk).ok_or(io::ErrorKind::InvalidInput)?;
            let mut f = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(self.file(read, index, "part"))?;
            f.seek(SeekFrom::Start(offset))?;
            f.write_all(data)?;
            f.sync_data()?;
            let mut back = vec![0; data.len()];
            f.seek(SeekFrom::Start(offset))?;
            f.read_exact(&mut back)?;
            if size.hash(chunk, &back) != Some(hash) {
                return Ok(false);
            }
            map.set(chunk, Some(hash));
            self.keep(read, index, &map)?;
            Ok(true)
        };
        match write().map_err(failed)? {
            true => Ok(Stored::Written),
            false => Err(changed()),
        }
    }

    /// File `index` for its finish, locked against every writer.
    pub fn lock(&self, read: ReadId, index: u32) -> Locked<'_> {
        Locked { store: self, read, index, _turn: self.turn.lock().unwrap() }
    }

    /// An accepted file.
    pub fn accepted(&self, read: ReadId, index: u32) -> io::Result<Vec<u8>> {
        fs::read(self.file(read, index, "done"))
    }

    /// Drop everything held of `read`: its import is over.
    pub fn forget(&self, read: ReadId) -> io::Result<()> {
        let _turn = self.turn.lock().unwrap();
        match fs::remove_dir_all(self.root.join(read.to_string())) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

impl HeldFile for Locked<'_> {
    fn map(&self) -> Result<Option<ChunkMap>, LinkError> {
        self.store.kept(self.read, self.index)
    }

    /// Its name says so, and it keeps its map. A crash that undoes the rename
    /// leaves a whole file in progress, whose next finish is accepted.
    fn accept(self, whole: &ChunkMap) -> Result<(), LinkError> {
        let FileSize::Known(size) = whole.size() else { return Err(failed(io::ErrorKind::InvalidInput.into())) };
        let done = self.store.file(self.read, self.index, "done");
        if size == 0 {
            // An empty file has no chunk that would have made it.
            fs::create_dir_all(self.store.folder(self.read)).map_err(failed)?;
            return File::create(done).map(drop).map_err(failed);
        }
        if self.map()?.as_ref() != Some(whole) {
            self.store.keep(self.read, self.index, whole).map_err(failed)?;
        }
        let part = self.store.file(self.read, self.index, "part");
        cut(&part, size).map_err(failed)?;
        match fs::rename(part, &done) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && done.exists() => Ok(()),
            r => r.map_err(failed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scryer_transcode_command::ReaderKind;
    use scryer_transcode_link::accept::{Authorized, JobGrant, Leases, UploadLimits};
    use scryer_transcode_link::api::{Route, Target};
    use scryer_transcode_link::chunks::{CHUNK, FileDamage, chunk_hash, chunk_span};
    use scryer_transcode_link::messages::UploadFinish;

    const W: &str = "worker-a";

    /// A store and the leases that admit its writers, for one file.
    struct Core {
        dir: PathBuf,
        store: ChunkStore,
        leases: Leases,
        read: ReadId,
        size: u64,
        /// The file is a title, whose size comes with its finish. It may be
        /// of `size` at most.
        title: bool,
    }

    impl Core {
        fn new(tag: &str, size: u64) -> Self {
            Self::of(tag, size, false)
        }

        fn of(tag: &str, size: u64, title: bool) -> Self {
            let dir = crate::fixture::temp(tag);
            let read = "00000000000000000000000000000001".parse().unwrap();
            let core = Self { store: ChunkStore::open(dir.clone()).unwrap(), dir, leases: Leases::new(UploadLimits::default()), read, size, title };
            core.run();
            core
        }

        /// The next run's lease: the one before it ends.
        fn run(&self) {
            self.leases.end(W, "job");
            self.leases.grant(W, JobGrant { job: "job".into(), handle: String::new(), size: 0, output_budget: self.size });
            let titles = serde_json::json!({"kind": "disc_title_read", "title_read": {"titles": [{"source": {"kind": "playlist", "number": 1}, "clips": [1], "max_bytes": self.size}]}});
            let files = serde_json::json!({"kind": "disc_read", "disc_read": {"readers": ["free_mkv"], "files": [{"path": "BDMV/STREAM/00001.m2ts", "length": self.size}]}});
            let spec = serde_json::from_value(if self.title { titles } else { files }).unwrap();
            let reader = serde_json::json!({"kind": "make_mkv", "ready": true, "missing": "none", "title_read": true});
            let optical = scryer_transcode_link::checkin::Optical {
                resume_reads: true,
                contract: scryer_transcode_link::checkin::OPTICAL_CONTRACT,
                readers: vec![serde_json::from_value(reader).unwrap()],
                drives: vec![],
                menu_clips: false,
                menu_pages: false,
                early_previews: false,
                hold_reads: false,
                clip_ranges: false,
                title_builds: None,
            };
            let ffmpeg = scryer_transcode_link::checkin::Ffmpeg {
                found: true,
                fork: Some(scryer_transcode_command::ForkLevel::DISC_AND_MENU_WORK),
                ..scryer_transcode_link::checkin::Ffmpeg::missing(scryer_transcode_link::checkin::FfmpegSource::Bundled)
            };
            assert!(self.leases.allow_resumed_read(W, "job", 0, &spec, &optical, &ffmpeg));
        }

        fn target(&self) -> Target {
            match self.title {
                true => Target::Title { run: 0, index: 0 },
                false => Target::Disc { run: 0, index: 0 },
            }
        }

        fn admit(&self, chunk: u32) -> ChunkWrite {
            let route = Route::UploadChunk { job: "job".into(), target: self.target(), size: FileSize::Known(self.size), index: chunk };
            let Authorized::UploadChunk { file, .. } = self.leases.authorize(W, route).unwrap() else { panic!() };
            self.leases.admit_chunk(&file, chunk, chunk_span(self.size, chunk).unwrap().1).unwrap()
        }

        fn write(&self, admitted: &ChunkWrite, file: &[u8], chunk: u32) -> Result<Stored, LinkError> {
            let (offset, len) = chunk_span(self.size, chunk).unwrap();
            let data = &file[offset as usize..(offset + len) as usize];
            self.store.store(admitted, self.read, 0, FileSize::Known(self.size), chunk, chunk_hash(self.size, chunk, data).unwrap(), data)
        }

        fn send(&self, file: &[u8], chunk: u32) -> Result<Stored, LinkError> {
            self.write(&self.admit(chunk), file, chunk)
        }

        fn finish<'a, F: HeldFile>(&'a self, file: &[u8], lock: impl FnOnce(Locked<'a>) -> F) -> Result<(), LinkError> {
            let Authorized::FinishChunks { upload } = self.leases.authorize(W, Route::UploadFinish { job: "job".into(), target: self.target() }).unwrap()
            else {
                panic!()
            };
            let fin = UploadFinish { size: self.size, crc: 0, blake3: Some(blake3_digest(file)) };
            self.leases.accept_chunks(&upload, &fin, || Ok(lock(self.store.lock(self.read, 0))))
        }

        /// Send chunk `chunk` of title `file` as of a file of `size`.
        fn send_as(&self, file: &[u8], size: FileSize, chunk: u32) -> Result<Stored, LinkError> {
            let route = Route::UploadChunk { job: "job".into(), target: self.target(), size, index: chunk };
            let Authorized::UploadChunk { file: lease, .. } = self.leases.authorize(W, route).unwrap() else { panic!() };
            let (offset, len) = size.span(chunk).unwrap();
            let data = &file[offset as usize..(offset + len) as usize];
            let admitted = self.leases.admit_chunk(&lease, chunk, len).unwrap();
            self.store.store(&admitted, self.read, 0, size, chunk, size.hash(chunk, data).unwrap(), data)
        }

        /// Finish title `file` by its own size.
        fn finish_title(&self, file: &[u8]) -> Result<(), LinkError> {
            let route = Route::UploadFinish { job: "job".into(), target: self.target() };
            let Authorized::FinishChunks { upload } = self.leases.authorize(W, route).unwrap() else { panic!() };
            let fin = UploadFinish { size: file.len() as u64, crc: 0, blake3: Some(blake3_digest(file)) };
            self.leases.accept_chunks(&upload, &fin, || Ok(self.store.lock(self.read, 0)))
        }

        fn held(&self) -> Option<ChunkMap> {
            self.store.held(self.read, 0, FileSize::Known(self.size)).unwrap()
        }

        fn end(self) {
            fs::remove_dir_all(self.dir).unwrap();
        }
    }

    #[test]
    fn what_was_said_of_a_file_stays_with_its_bytes() {
        let (old, new) = (vec![1; 100], vec![2; 100]);
        let mut c = Core::new("chunk-said", 100);
        let good = |file: &[u8]| AcceptedFile {
            index: 0,
            blake3: blake3_digest(file),
            reader: ReaderKind::FreeMkv,
            unreadable: None,
            hashes_unverified: false,
            provisional: false,
            reads_disagree: false,
        };
        let bad = AcceptedFile { unreadable: Some(FileDamage { bytes: Some(5) }), ..good(&old) };
        let said = |c: &Core| c.store.said(c.read, 0).unwrap();
        c.send(&old, 0).unwrap();
        c.store.note(c.read, &[bad]).unwrap();
        c.finish(&old, |f| f).unwrap();
        assert_eq!(said(&c), None, "said before it was accepted");
        // An older worker says nothing: the file is accepted and unknown.
        c.store.note(c.read, &[]).unwrap();
        assert_eq!(said(&c), None);
        c.store.note(c.read, &[bad, AcceptedFile { index: 1, ..bad }, good(&new)]).unwrap();
        assert_eq!((said(&c), c.store.said(c.read, 1).unwrap()), (Some(bad), None));
        c.store = ChunkStore::open(c.dir.clone()).unwrap();
        c.store.note(c.read, &[good(&old)]).unwrap();
        assert_eq!(said(&c), Some(bad), "damage is not taken back");
        // Other bytes: nothing said of them yet.
        c.run();
        c.send(&new, 0).unwrap();
        assert_eq!(said(&c), None, "in progress again");
        c.finish(&new, |f| f).unwrap();
        assert_eq!(said(&c), None);
        c.store.note(c.read, &[good(&new)]).unwrap();
        assert_eq!(said(&c), Some(good(&new)));
        c.end();
    }

    #[test]
    fn a_store_opened_again_goes_on_where_it_was() {
        let (old, new) = (vec![1; CHUNK as usize + 5], vec![2; CHUNK as usize + 5]);
        let mut c = Core::new("chunk-store", old.len() as u64);
        assert_eq!(c.send(&old, 1).unwrap(), Stored::Written);
        let bad = c.store.store(&c.admit(0), c.read, 0, FileSize::Known(c.size), 0, [0; 32], &old[..CHUNK as usize]);
        assert_eq!(bad.unwrap_err().kind(), ErrorKind::ChunkMismatch);

        c.store = ChunkStore::open(c.dir.clone()).unwrap();
        assert_eq!(c.held().unwrap().held(), 1);
        assert_eq!(c.send(&old, 1).unwrap(), Stored::Held);
        assert_eq!(c.send(&old, 0).unwrap(), Stored::Written);
        c.finish(&old, |f| f).unwrap();
        assert_eq!(c.store.accepted(c.read, 0).unwrap(), old);

        // The next run finishes it again, and other bytes of its own reopen
        // it; the chunk not yet replaced still stands.
        c.run();
        c.finish(&old, |f| f).unwrap();
        c.run();
        assert_eq!(c.send(&new, 1).unwrap(), Stored::Written);
        assert!(c.store.accepted(c.read, 0).is_err());
        assert_eq!(c.held().unwrap().held(), 2);
        assert_eq!(c.finish(&new, |f| f).unwrap_err().kind(), ErrorKind::UploadMismatch);
        assert_eq!(c.send(&new, 0).unwrap(), Stored::Written);
        c.finish(&new, |f| f).unwrap();
        assert!(c.store.held(c.read, 0, FileSize::Known(c.size + 1)).unwrap().is_none());

        c.store.forget(c.read).unwrap();
        assert!(c.held().is_none());
        c.end();
    }

    /// Whole chunks of a title are held before its size is known, by a store
    /// opened again too; its last chunk settles the size, and the finish takes
    /// it. The same bytes sent again change nothing; others open it again.
    #[test]
    fn a_title_is_kept_before_its_size_is_known() {
        let title: Vec<u8> = (0..2 * CHUNK + 5).map(|i| (1 + i / CHUNK * 31 + i % 13) as u8).collect();
        let size = FileSize::Known(title.len() as u64);
        let mut c = Core::of("chunk-open", 6 * CHUNK, true);
        assert_eq!(c.send_as(&title, FileSize::Open, 0).unwrap(), Stored::Written);
        c.store = ChunkStore::open(c.dir.clone()).unwrap();
        c.run();
        assert_eq!(c.send_as(&title, FileSize::Open, 0).unwrap(), Stored::Held);
        assert_eq!(c.send_as(&title, FileSize::Open, 1).unwrap(), Stored::Written);
        assert_eq!(c.finish_title(&title).unwrap_err().kind(), ErrorKind::UploadIncomplete);
        assert_eq!(c.store.held(c.read, 0, size).unwrap().unwrap().held(), 2, "asked by the size it turned out to have");
        assert_eq!(c.send_as(&title, size, 0).unwrap(), Stored::Held);
        assert_eq!(c.send_as(&title, size, 2).unwrap(), Stored::Written);
        c.finish_title(&title).unwrap();
        assert_eq!(c.store.accepted(c.read, 0).unwrap(), title);

        c.run();
        assert_eq!(c.send_as(&title, FileSize::Open, 1).unwrap(), Stored::Held);
        assert_eq!(c.store.accepted(c.read, 0).unwrap(), title, "still accepted");
        let mut other = title.clone();
        other[0] ^= 1;
        assert_eq!(c.send_as(&other, FileSize::Open, 0).unwrap(), Stored::Written);
        assert!(c.store.accepted(c.read, 0).is_err(), "in progress again");
        assert_eq!(c.finish_title(&title).unwrap_err().kind(), ErrorKind::UploadIncomplete, "its last chunk went with its size");
        assert_eq!(c.send_as(&other, size, 2).unwrap(), Stored::Written);
        assert_eq!(c.finish_title(&title).unwrap_err().kind(), ErrorKind::UploadMismatch);
        c.finish_title(&other).unwrap();
        assert_eq!(c.store.accepted(c.read, 0).unwrap(), other);
        c.end();
    }

    /// A title that ends with a whole chunk is finished without one that says
    /// its size, and one shorter than what was sent of it is cut, also when a
    /// crash came after its map was settled and before that.
    #[test]
    fn a_title_is_cut_to_the_size_it_turns_out_to_have() {
        let long: Vec<u8> = (0..4 * CHUNK).map(|i| (1 + i / CHUNK * 31 + i % 13) as u8).collect();
        let title = &long[..2 * CHUNK as usize];
        for crashed in [false, true] {
            let c = Core::of("chunk-cut", 6 * CHUNK, true);
            for chunk in 0..4 {
                assert_eq!(c.send_as(&long, FileSize::Open, chunk).unwrap(), Stored::Written);
            }
            if crashed {
                let settled = c.store.held(c.read, 0, FileSize::Known(title.len() as u64)).unwrap().unwrap();
                c.store.keep(c.read, 0, &settled).unwrap();
            }
            c.finish_title(title).unwrap();
            assert_eq!(c.store.accepted(c.read, 0).unwrap(), title);
            c.end();
        }
    }

    /// A writer admitted under a lease that has ended changes nothing,
    /// whether it comes to the file while the next run's finish is between
    /// its map and its acceptance or after it.
    #[test]
    fn a_writer_of_an_ended_lease_cannot_change_an_accepted_file() {
        /// Lets the late writer go once the map was read.
        struct Between<'a>(Locked<'a>, std::sync::mpsc::Sender<()>);
        impl HeldFile for Between<'_> {
            fn map(&self) -> Result<Option<ChunkMap>, LinkError> {
                let map = self.0.map();
                self.1.send(()).unwrap();
                map
            }
            fn accept(self, whole: &ChunkMap) -> Result<(), LinkError> {
                self.0.accept(whole)
            }
        }
        let (file, other) = (vec![1; CHUNK as usize + 5], vec![2; CHUNK as usize + 5]);
        let c = &Core::new("late-writer", file.len() as u64);
        c.send(&file, 0).unwrap();
        c.send(&file, 1).unwrap();
        let (during, after) = (c.admit(0), c.admit(1));
        c.run();
        let (going, gate) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            s.spawn(move || {
                gate.recv_timeout(std::time::Duration::from_secs(60)).unwrap();
                assert_eq!(c.write(&during, &other, 0).unwrap_err().kind(), ErrorKind::LeaseUnknown);
                assert_eq!(c.write(&after, &other, 1).unwrap_err().kind(), ErrorKind::LeaseUnknown);
            });
            c.finish(&file, |f| Between(f, going)).unwrap();
        });
        assert_eq!(c.store.accepted(c.read, 0).unwrap(), file);
        assert_eq!(c.held().unwrap().root(), Some(blake3_digest(&file)));
        fs::remove_dir_all(&c.dir).unwrap();
    }

    /// A map that cannot be read is not a map that is not there.
    #[test]
    fn a_map_that_cannot_be_read_loses_nothing() {
        let file = vec![1; 9];
        let c = Core::new("unreadable-map", file.len() as u64);
        c.send(&file, 0).unwrap();
        c.finish(&file, |f| f).unwrap();
        c.run();
        // A folder where the map is: every read of it fails.
        let map = c.store.file(c.read, 0, "map");
        fs::rename(&map, c.dir.join("aside")).unwrap();
        fs::create_dir(&map).unwrap();
        assert_eq!(c.store.held(c.read, 0, FileSize::Known(c.size)).unwrap_err().kind(), ErrorKind::StoreFailed);
        assert_eq!(c.send(&file, 0).unwrap_err().kind(), ErrorKind::StoreFailed);
        assert_eq!(c.finish(&file, |f| f).unwrap_err().kind(), ErrorKind::StoreFailed);
        assert_eq!(c.store.accepted(c.read, 0).unwrap(), file);
        fs::remove_dir(&map).unwrap();
        fs::rename(c.dir.join("aside"), &map).unwrap();
        c.finish(&file, |f| f).unwrap();
        c.end();
    }

    #[test]
    fn a_full_disk_is_told_from_a_broken_one() {
        for (io, kind) in [
            (io::ErrorKind::StorageFull, ErrorKind::StoreFull),
            (io::ErrorKind::QuotaExceeded, ErrorKind::StoreFull),
            (io::ErrorKind::PermissionDenied, ErrorKind::StoreFailed),
            (io::ErrorKind::Other, ErrorKind::StoreFailed),
        ] {
            assert_eq!(failed(io.into()).kind(), kind);
        }
    }
}
