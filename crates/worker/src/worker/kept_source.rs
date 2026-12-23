//! A job whose source is what this worker kept of a disc read
//! ([`scryer_transcode_link::kept`]). Such a job runs as any other: its cache
//! asks [`KeptRead`] where another's asks the core, and ffmpeg reads the same
//! loopback route.
//!
//! The read is taken up before the pass makes any room, so nothing the pass or
//! its neighbours need is made by removing it. Passes of several jobs share
//! it; a read of its disc waits until none has it. A pass finds each file by its place in the read and takes it only with the
//! BLAKE3 the core named. Then every chunk is checked against its hash as it
//! is read, so no byte ffmpeg gets is one the disc's reader did not write. What
//! fails that ends the pass [`PassEnd::PassKeptDamaged`] and stays as it is: the
//! next read of the disc finds and replaces it ([`super::reading`]).
//!
//! Nothing here writes: the source is on this disk already, so its cache
//! writes no unit to scratch either ([`crate::cache::CacheBounds::local`]).

use std::collections::VecDeque;
use std::fs::File;

use scryer_transcode_link::chunks::{CHUNK, ChunkMap, chunk_hash, chunk_span};
use scryer_transcode_link::kept::KeptSource;
use tokio::sync::Semaphore;

use super::kept::{KeptCopy, KeptError};
use super::*;
use crate::cache::BoxFuture;
use crate::fsx::read_exact_at;

const LOG: &str = "worker::kept_source";

/// Checked chunks held for the reads that follow: a cache reads a chunk in
/// four parts, at most four of them at once.
const CHUNKS: usize = 3;

/// The files of the source, while a pass has the read.
pub(super) struct OpenFiles {
    pub files: Vec<(Arc<File>, Arc<ChunkMap>)>,
}

/// A chunk: which of the source's files, and which of its chunks.
type ChunkOf = (usize, u32);

/// The source of one job. It answers only while a pass has the read.
pub(super) struct KeptRead {
    source: KeptSource,
    /// Where each range starts in the source.
    starts: Vec<u64>,
    open: Mutex<Option<Arc<OpenFiles>>>,
    /// The chunks read last.
    chunks: Mutex<VecDeque<(ChunkOf, Bytes)>>,
    /// One chunk is read at a time, so reads of one chunk share it.
    reading: Semaphore,
    /// The chunk that failed last and has not been read well since.
    damaged: Mutex<Option<ChunkOf>>,
}

impl KeptRead {
    pub fn new(source: KeptSource) -> Self {
        let mut at = 0u64;
        let starts = source
            .extents
            .iter()
            .map(|e| {
                let start = at;
                at = at.saturating_add(e.length);
                start
            })
            .collect();
        Self { source, starts, open: Mutex::default(), chunks: Mutex::default(), reading: Semaphore::new(1), damaged: Mutex::default() }
    }

    pub fn source(&self) -> &KeptSource {
        &self.source
    }

    pub fn take_open(&self, files: Option<Arc<OpenFiles>>) {
        *self.open.locked() = files;
        self.chunks.locked().clear();
        *self.damaged.locked() = None;
    }

    /// The file, by its place in the source, and the chunk that are damaged
    /// when that can have brought about `end`.
    pub fn damage(&self, end: PassEnd) -> Option<ChunkOf> {
        let brought = matches!(end, PassEnd::PassSourceFailed | PassEnd::PassFfmpegFailed | PassEnd::PassWorkerError | PassEnd::PassStalled);
        self.damaged.locked().filter(|_| brought)
    }

    fn found(&self, of: ChunkOf) -> Option<Bytes> {
        self.chunks.locked().iter().find(|(have, _)| *have == of).map(|(_, data)| data.clone())
    }

    /// Chunk `of`, checked against its hash.
    async fn chunk(&self, of: ChunkOf) -> anyhow::Result<Bytes> {
        if let Some(data) = self.found(of) {
            return Ok(data);
        }
        let _one = self.reading.acquire().await?;
        if let Some(data) = self.found(of) {
            return Ok(data);
        }
        let open = self.open.locked().clone().context("no pass has the kept read")?;
        let (file, map) = open.files.get(of.0).cloned().context("no such file")?;
        let read = tokio::task::spawn_blocking(move || -> std::io::Result<Option<Vec<u8>>> {
            let (at, length) = chunk_span(map.size(), of.1).ok_or(std::io::ErrorKind::InvalidInput)?;
            let mut data = vec![0; length.min(CHUNK) as usize];
            read_exact_at(&file, &mut data, at)?;
            Ok(map.get(of.1).filter(|&hash| chunk_hash(map.size(), of.1, &data) == Some(hash)).map(|_| data))
        })
        .await?;
        let mut damaged = self.damaged.locked();
        match read {
            Ok(Some(data)) => {
                damaged.take_if(|bad| *bad == of);
                drop(damaged);
                let data = Bytes::from(data);
                let mut chunks = self.chunks.locked();
                if chunks.len() >= CHUNKS {
                    chunks.pop_front();
                }
                chunks.push_back((of, data.clone()));
                Ok(data)
            }
            Ok(None) => {
                *damaged = Some(of);
                bail!("a kept file does not have the bytes it was kept with")
            }
            Err(e) => {
                *damaged = Some(of);
                Err(anyhow::Error::new(e).context("a kept file cannot be read"))
            }
        }
    }

    /// `length` bytes from `offset` of the source.
    async fn bytes(&self, offset: u64, length: u64) -> anyhow::Result<Bytes> {
        let mut out = Vec::with_capacity(usize::try_from(length)?);
        let (mut at, mut left) = (offset, length);
        while left > 0 {
            // The last range that starts at or before `at`.
            let n = self.starts.partition_point(|&start| start <= at).checked_sub(1).context("before the source")?;
            let (start, extent) = self.starts.get(n).zip(self.source.extents.get(n)).context("outside the source")?;
            let into = at - start;
            let in_extent = extent.length.checked_sub(into).filter(|&n| n > 0).context("past the source")?;
            let in_file = extent.offset + into;
            let data = self.chunk((extent.file as usize, u32::try_from(in_file / CHUNK)?)).await?;
            // Copied, so what the cache keeps does not hold a whole chunk.
            let from = usize::try_from(in_file % CHUNK)?;
            let part = data.get(from..).filter(|p| !p.is_empty()).context("past the file")?;
            let take = usize::try_from(in_extent.min(left))?.min(part.len());
            out.extend_from_slice(&part[..take]);
            at += take as u64;
            left -= take as u64;
        }
        Ok(out.into())
    }
}

impl SourceRead for KeptRead {
    fn read<'a>(&'a self, _handle: &'a str, offset: u64, length: u64) -> BoxFuture<'a, anyhow::Result<Bytes>> {
        Box::pin(self.bytes(offset, length))
    }
}

/// Why the kept read is not this job's source.
enum Unfit {
    /// A file is not kept.
    Gone,
    /// A file has other bytes, or cannot be opened.
    Damaged,
}

/// The files of `source` in `copy`, each with the bytes the core named.
fn open_files(copy: &KeptCopy, source: &KeptSource) -> Result<OpenFiles, (u32, Unfit)> {
    let open = |f: &scryer_transcode_link::kept::KeptSourceFile| {
        let kept = copy.files().get(&f.index).filter(|k| !k.sent).ok_or((f.index, Unfit::Gone))?;
        if kept.size != f.size || kept.map.root() != Some(f.blake3) {
            return Err((f.index, Unfit::Damaged));
        }
        let file = KeptCopy::data(copy.dir(), f.index).map_err(|e| {
            let why = if e.kind() == std::io::ErrorKind::NotFound { Unfit::Gone } else { Unfit::Damaged };
            (f.index, why)
        })?;
        Ok((Arc::new(file), kept.map.clone()))
    };
    Ok(OpenFiles { files: source.files.iter().map(open).collect::<Result<_, _>>()? })
}

impl Worker {
    /// Run pass `run` of `h` with what is kept as its source: take the read
    /// up, run the pass as any other, and leave the read for the next one, its
    /// time renewed.
    pub(super) async fn run_kept_pass(self: &Arc<Self>, h: &Arc<HeldJob>, run: u32, spec: &PassSpec, read: &KeptRead, dir: &Path, report: &mut PassReport) {
        let Some((copy, files)) = self.take_kept(h, run, read, report).await else { return };
        read.take_open(Some(files));
        self.run_file_pass(h, run, spec, None, dir, report).await;
        if let Some((file, chunk)) = read.damage(report.end) {
            let index = read.source.files.get(file).map_or(0, |f| f.index);
            let _: Option<()> = self.no_kept_source(h, run, PassEnd::PassKeptDamaged, format!("kept file {index} is damaged at chunk {chunk}"), report);
        }
        read.take_open(None);
        let _ = tokio::task::spawn_blocking(move || copy.close(false, false)).await;
    }

    /// Take up the kept read and open the files of `read`'s source in it.
    /// `None`: the pass has ended. Whoever has the copy closes it.
    pub(super) async fn take_kept(&self, h: &HeldJob, run: u32, read: &KeptRead, report: &mut PassReport) -> Option<(KeptCopy, Arc<OpenFiles>)> {
        let copy = match self.kept.open_kept(read.source.read, self.cfg.timeouts.pass_stall, &h.cancel).await {
            Ok(Some(copy)) => copy,
            Err(KeptError::Stopped) => {
                report.end = PassEnd::PassCancelled;
                return None;
            }
            Ok(None) => return self.no_kept_source(h, run, PassEnd::PassKeptGone, "the read is not kept here any more".into(), report),
            Err(KeptError::InUse) => {
                return self.no_kept_source(h, run, PassEnd::PassStalled, "the disc was read for as long as this pass waited".into(), report);
            }
            Err(KeptError::Scratch(kind)) => {
                return self.no_kept_source(h, run, PassEnd::PassWorkerError, format!("the read's folder failed ({kind})"), report);
            }
            Err(KeptError::TaskFailed) => return self.no_kept_source(h, run, PassEnd::PassWorkerError, "the read could not be opened".into(), report),
        };
        let source = read.source.clone();
        let opened = tokio::task::spawn_blocking(move || {
            let opened = open_files(&copy, &source);
            if opened.is_err() {
                copy.close(false, false);
                return (None, opened);
            }
            (Some(copy), opened)
        });
        match opened.await {
            Ok((Some(copy), Ok(files))) => Some((copy, Arc::new(files))),
            Ok((_, Err((index, Unfit::Gone)))) => self.no_kept_source(h, run, PassEnd::PassKeptGone, format!("kept file {index} is not here any more"), report),
            Ok((_, Err((index, Unfit::Damaged)))) => {
                self.no_kept_source(h, run, PassEnd::PassKeptDamaged, format!("kept file {index} is not the one the job names"), report)
            }
            Ok((None, Ok(_))) | Err(_) => self.no_kept_source(h, run, PassEnd::PassWorkerError, "the read could not be opened".into(), report),
        }
    }

    /// End the pass for `why`. `None`, for a caller that has nothing then.
    pub(super) fn no_kept_source<T>(&self, h: &HeldJob, run: u32, end: PassEnd, why: String, report: &mut PassReport) -> Option<T> {
        self.log.job(Level::Warn, LOG, &h.job, Some(run), &*why);
        report.end = end;
        if !report.detail.is_empty() && !report.detail.ends_with('\n') {
            report.detail.push('\n');
        }
        report.detail.push_str(&why);
        report.detail.push('\n');
        None
    }
}

#[cfg(test)]
mod tests {
    use scryer_transcode_link::kept::{KeptExtent, KeptSourceFile};

    use super::*;

    fn data(length: u64, seed: u64) -> Vec<u8> {
        (0..length).map(|i| ((i + seed) % 251) as u8 ^ (i / CHUNK) as u8).collect()
    }

    /// A read of `files`, open, whose source is `extents` of them.
    fn read_of(tag: &str, files: &[Vec<u8>], extents: Vec<KeptExtent>) -> (KeptRead, PathBuf) {
        let dir = std::env::temp_dir().join(format!("scryer-worker-kept-source-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut open = Vec::new();
        let mut named = Vec::new();
        for (index, data) in files.iter().enumerate() {
            let path = dir.join(index.to_string());
            std::fs::write(&path, data).unwrap();
            let file = File::open(&path).unwrap();
            let (map, _) = kept::hash_open(&file, data.len() as u64, &CancellationToken::new()).unwrap();
            named.push(KeptSourceFile { index: index as u32, size: data.len() as u64, blake3: map.root().unwrap() });
            open.push((Arc::new(file), Arc::new(map)));
        }
        let source = KeptSource { read: format!("{:032x}", 1).parse().unwrap(), files: named, extents };
        assert!(source.size().is_some());
        let read = KeptRead::new(source);
        read.take_open(Some(Arc::new(OpenFiles { files: open })));
        (read, dir)
    }

    #[tokio::test]
    async fn the_source_is_its_ranges_end_to_end() {
        let files = [data(CHUNK + 100, 3), data(2 * CHUNK + 7, 90)];
        let extents = vec![
            KeptExtent { file: 1, offset: CHUNK - 10, length: 20 },
            KeptExtent { file: 0, offset: 5, length: CHUNK + 90 },
            KeptExtent { file: 1, offset: 2 * CHUNK, length: 7 },
        ];
        let c = CHUNK as usize;
        let whole = [&files[1][c - 10..c + 10], &files[0][5..c + 95], &files[1][2 * c..]].concat();
        let (read, dir) = read_of("ranges", &files, extents);
        let size = whole.len() as u64;
        assert_eq!(read.read("h", 0, size).await.unwrap(), whole);
        for (at, length) in [(0, 1), (9, 3), (19, 2), (CHUNK - 3, 40), (size - 8, 8)] {
            let want = &whole[at as usize..(at + length) as usize];
            assert_eq!(read.read("h", at, length).await.unwrap(), want, "{length} at {at}");
        }
        assert!(read.read("h", size - 1, 2).await.is_err(), "past the end");
        read.take_open(None);
        assert!(read.read("h", 0, 1).await.is_err(), "no pass has the read");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_chunk_that_changed_is_never_served_and_is_noted_until_it_reads_well() {
        let files = [data(2 * CHUNK, 1)];
        let (read, dir) = read_of("changed", &files, vec![KeptExtent { file: 0, offset: 0, length: 2 * CHUNK }]);
        let mut changed = files[0].clone();
        changed[CHUNK as usize + 9] ^= 1;
        std::fs::write(dir.join("0"), &changed).unwrap();
        assert_eq!(read.read("h", 0, 8).await.unwrap(), files[0][..8]);
        assert!(read.read("h", CHUNK, 4).await.is_err());
        assert_eq!(*read.damaged.locked(), Some((0, 1)));
        assert_eq!(read.read("h", 8, 8).await.unwrap(), files[0][8..16]);
        assert_eq!(*read.damaged.locked(), Some((0, 1)), "another chunk settles nothing");
        std::fs::write(dir.join("0"), &files[0]).unwrap();
        assert_eq!(read.read("h", CHUNK, 4).await.unwrap(), files[0][CHUNK as usize..CHUNK as usize + 4]);
        assert_eq!(*read.damaged.locked(), None);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
