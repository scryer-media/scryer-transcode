//! The core's side of [`scryer_transcode_link::chunks`]: the files of disc
//! reads, received chunk by chunk and kept across runs, jobs and restarts.
//!
//! A read is one folder named by its [`ReadId`]. File `index` of it is
//! `<index>.part` while chunks are missing and `<index>.done` once accepted,
//! beside `<index>.map`, the [`ChunkMap`] of the chunks verified on the disk.
//! Nothing else is known of a file, so a store opened again on the same folder
//! answers as the one before it did. The functions block.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use scryer_transcode_link::chunks::{ChunkMap, Hash, ReadId, chunk_hash, chunk_span};
use scryer_transcode_link::{ErrorKind, LinkError};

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
    /// One change at a time. A lease admits one writer per chunk, but the
    /// writer of a lease that ended may still be at work when the next run's
    /// begins, so the store orders them itself.
    turn: Mutex<()>,
}

fn failed(e: io::Error) -> LinkError {
    LinkError::new(ErrorKind::Busy, format!("the chunk store: {}", e.kind()))
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

impl ChunkStore {
    pub fn open(root: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&root)?;
        Ok(Self { root, turn: Mutex::default() })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn file(&self, read: ReadId, index: u32, kind: &str) -> PathBuf {
        self.root.join(read.to_string()).join(format!("{index}.{kind}"))
    }

    /// The chunks of file `index` that are held, when it is of this size.
    pub fn held(&self, read: ReadId, index: u32, size: u64) -> Option<ChunkMap> {
        ChunkMap::decode(&fs::read(self.file(read, index, "map")).ok()?).filter(|m| m.size() == size)
    }

    fn keep(&self, read: ReadId, index: u32, map: &ChunkMap) -> io::Result<()> {
        let tmp = self.file(read, index, "tmp");
        let mut f = File::create(&tmp)?;
        f.write_all(&map.encode())?;
        f.sync_all()?;
        fs::rename(tmp, self.file(read, index, "map"))
    }

    /// Verify `data`, write it, verify it again as the disk has it, and note
    /// it in the map.
    pub fn store(&self, read: ReadId, index: u32, size: u64, chunk: u32, hash: Hash, data: &[u8]) -> Result<Stored, LinkError> {
        let changed = || LinkError::new(ErrorKind::ChunkMismatch, format!("chunk {chunk} is not what its hash says"));
        if chunk_hash(size, chunk, data) != Some(hash) {
            return Err(changed());
        }
        let _turn = self.turn.lock().unwrap();
        let mut map = match self.held(read, index, size) {
            Some(map) => map,
            None => {
                // New, or of another size: the map goes before its bytes do.
                for kind in ["map", "part", "done"] {
                    remove(&self.file(read, index, kind)).map_err(failed)?;
                }
                ChunkMap::new(size).ok_or_else(changed)?
            }
        };
        if map.get(chunk) == Some(hash) {
            return Ok(Stored::Held);
        }
        let mut write = || -> io::Result<bool> {
            let part = self.file(read, index, "part");
            fs::create_dir_all(self.root.join(read.to_string()))?;
            // An accepted file given other bytes is in progress again.
            match fs::rename(self.file(read, index, "done"), &part) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            if map.get(chunk).is_some() {
                map.set(chunk, None);
                self.keep(read, index, &map)?;
            }
            let (offset, _) = chunk_span(size, chunk).ok_or(io::ErrorKind::InvalidInput)?;
            let mut f = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(part)?;
            f.seek(SeekFrom::Start(offset))?;
            f.write_all(data)?;
            f.sync_data()?;
            let mut back = vec![0; data.len()];
            f.seek(SeekFrom::Start(offset))?;
            f.read_exact(&mut back)?;
            if chunk_hash(size, chunk, &back) != Some(hash) {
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

    /// The file's finish was sealed: it is whole, and keeps its map.
    pub fn accept(&self, read: ReadId, index: u32, size: u64) -> io::Result<()> {
        let _turn = self.turn.lock().unwrap();
        let done = self.file(read, index, "done");
        if size == 0 {
            // An empty file has no chunk that would have made it.
            fs::create_dir_all(self.root.join(read.to_string()))?;
            return File::create(done).map(drop);
        }
        match fs::rename(self.file(read, index, "part"), &done) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && done.exists() => Ok(()),
            r => r,
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use scryer_transcode_link::blake3_digest;
    use scryer_transcode_link::chunks::CHUNK;

    #[test]
    fn a_store_opened_again_goes_on_where_it_was() {
        let dir = crate::fixture::temp("chunk-store");
        let read: ReadId = "00000000000000000000000000000001".parse().unwrap();
        let (old, new) = (vec![1; CHUNK as usize + 5], vec![2; CHUNK as usize + 5]);
        let size = old.len() as u64;
        let send = |s: &ChunkStore, file: &[u8], chunk: u32| {
            let (offset, len) = chunk_span(size, chunk).unwrap();
            let data = &file[offset as usize..(offset + len) as usize];
            s.store(read, 0, size, chunk, chunk_hash(size, chunk, data).unwrap(), data)
        };
        let s = ChunkStore::open(dir.clone()).unwrap();
        assert_eq!(send(&s, &old, 1).unwrap(), Stored::Written);
        assert_eq!(s.store(read, 0, size, 0, [0; 32], &old[..CHUNK as usize]).unwrap_err().kind(), ErrorKind::ChunkMismatch);

        let s = ChunkStore::open(dir.clone()).unwrap();
        assert_eq!(s.held(read, 0, size).unwrap().held(), 1);
        assert_eq!(send(&s, &old, 1).unwrap(), Stored::Held);
        assert_eq!(send(&s, &old, 0).unwrap(), Stored::Written);
        assert_eq!(s.held(read, 0, size).unwrap().root(), Some(blake3_digest(&old)));
        s.accept(read, 0, size).unwrap();
        s.accept(read, 0, size).unwrap();
        assert_eq!(s.accepted(read, 0).unwrap(), old);

        // Other bytes reopen it, and the chunk not yet replaced still stands.
        assert_eq!(send(&s, &new, 1).unwrap(), Stored::Written);
        assert!(s.accepted(read, 0).is_err());
        assert_eq!(s.held(read, 0, size).unwrap().held(), 2);
        assert_ne!(s.held(read, 0, size).unwrap().root(), Some(blake3_digest(&new)));
        assert_eq!(send(&s, &new, 0).unwrap(), Stored::Written);
        assert_eq!(s.held(read, 0, size).unwrap().root(), Some(blake3_digest(&new)));
        assert!(s.held(read, 0, size + 1).is_none());

        s.forget(read).unwrap();
        assert!(s.held(read, 0, size).is_none());
        fs::remove_dir_all(dir).unwrap();
    }
}
