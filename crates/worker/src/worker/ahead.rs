//! The large files of a read, sent chunk by chunk while the reader still
//! writes them, so that most of a read is with the core when its reader ends.
//!
//! Only chunks go up here, never the word that a file is whole. Once a file is
//! finished it is taken in, hashed and sent as any other
//! ([`Worker::send_kept`]): the core is asked which chunks it holds, the ones
//! it lacks or holds with other bytes are sent, and only then is it told the
//! file's length and hashes. So nothing of the read rests on this. A chunk
//! sent too soon, or changed by the reader since, costs one more send; a
//! failure here is logged once and what is missing goes at the end; and a read
//! that fails or is cancelled leaves the core parts of files nobody called
//! whole, as an upload cut short does.
//!
//! Which bytes are there is told by the file itself ([`written`]): the chunks
//! below its present length, but never its last one before the reader is done
//! with it ([`Finished`]). A reader may give a file its full length first and
//! its bytes later, so a chunk of a file it is not done with is left alone
//! while its last bytes ([`TAIL`]) are zeroes, which no stream has there.
//!
//! The reader never waits for any of this. Its files stay in the scratch
//! folder until they are taken in, sent or not, so a slow link takes no more
//! room than before. What is in memory is [`UPLOADS_IN_FLIGHT`] chunks.
//!
//! One file is never sent by two at a time ([`Turns`]), and none is touched
//! here once it is sent whole: a later chunk would open the accepted file
//! again.
//!
//! Not sent ahead:
//! - a read that is not kept here: a block of one cannot be sent again with
//!   other bytes;
//! - a read that stays with this worker, of which nothing is sent;
//! - files kept of an earlier read, which went up before the reader started;
//! - files under [`SMALLEST`];
//! - a DVD read whole: its reader writes one image, and the files are taken
//!   out of that once it is there;
//! - a title read to a new file: its length, which every chunk is sent with,
//!   is not known before the reader ends.
use std::collections::{BTreeMap, HashSet};
use std::convert::Infallible;
use std::io;

use scryer_transcode_command::DiscFile;
use scryer_transcode_link::chunks::{CHUNK, ChunkMap, Hash, chunk_count, chunk_hash, chunk_span};
use scryer_transcode_optical::reader::{Activity, Finished, Watched};
use tokio::sync::watch;
use tokio::task::{JoinSet, spawn_blocking};

use super::early::Turns;
use super::in_tree;
use super::*;
use crate::client::{SendError, UPLOADS_IN_FLIGHT, UploadError};
use crate::fsx::read_exact_at;

const LOG: &str = "worker::optical::ahead";

/// The smallest file sent ahead: a smaller one goes up in a moment once it is
/// finished, and a disc has hundreds of them.
const SMALLEST: u64 = 8 * CHUNK;

/// How many bytes at a chunk's end say whether it was written.
const TAIL: usize = 4096;

/// What rings when the reader may have written more.
pub(super) enum Ring {
    /// Its events.
    Events(Activity),
    /// The count of bytes it has read.
    Bytes(watch::Receiver<u64>),
}

impl Ring {
    /// Until it rang since this last returned. Cancel-safe: a ring that was
    /// not returned is still there.
    async fn next(&mut self) {
        match self {
            Self::Events(activity) => activity.next().await,
            Self::Bytes(bytes) => {
                if bytes.changed().await.is_err() {
                    // The reader has ended, and with it soon this.
                    std::future::pending::<()>().await;
                }
            }
        }
    }
}

/// What was sent of each file ahead of its finish, for the pass's count of
/// chunks.
#[derive(Debug, Clone, Default)]
pub(super) struct SentAhead(Arc<Mutex<Counted>>);

#[derive(Debug, Default)]
struct Counted {
    /// Chunks sent, each time one was.
    sent: u64,
    /// By listing index: chunks that went out here, until the core is asked
    /// for them at the file's finish.
    placed: BTreeMap<u32, u64>,
}

impl SentAhead {
    /// A chunk of file `index` goes out. Counted before it does: the read may
    /// end while it is on its way.
    fn goes(&self, index: u32) {
        let mut counted = self.0.locked();
        counted.sent += 1;
        *counted.placed.entry(index).or_default() += 1;
    }

    /// A chunk is with the core that had to be sent `times`.
    fn went(&self, times: u64) {
        self.0.locked().sent += times.saturating_sub(1);
    }

    /// Chunks sent, each time one was.
    pub fn sent(&self) -> u64 {
        self.0.locked().sent
    }

    /// Of the `held` chunks of file `index` that the core had at its finish,
    /// those it did not get here.
    pub fn held_before(&self, index: u32, held: u64) -> u64 {
        held.saturating_sub(self.0.locked().placed.remove(&index).unwrap_or_default())
    }
}

/// One file as its reader writes it.
struct Growing {
    index: u32,
    path: String,
    length: u64,
    chunks: u32,
    /// Every chunk below this was sent, or was with the core.
    next: u32,
    /// What the core held of it when its first chunk was to go.
    held: Option<ChunkMap>,
}

/// How the files show what is written of them.
enum Shows {
    /// As the reader of a whole disc does, among all the disc's files.
    Reader { rule: Finished, watched: Watched, listed: Vec<String> },
    /// By their length alone: whoever is told that one is finished takes it
    /// out of the folder.
    Length,
}

/// The files of a read that are sent while they are written.
pub(super) struct Ahead {
    folder: PathBuf,
    shows: Shows,
    files: Vec<Growing>,
    turns: Turns,
    sent: SentAhead,
}

/// The chunks of a file from its next one up to `through` look written.
struct Ready {
    /// Where the file is in [`Ahead::files`].
    at: usize,
    /// Its name in the folder now.
    name: String,
    through: u32,
    finished: bool,
}

/// How many of the leading chunks of a file of `listed` bytes are written when
/// it has `length` now: every whole one, but the file's last chunk only once
/// the reader has `finished` it.
fn written(length: u64, listed: u64, finished: bool) -> u32 {
    let all = chunk_count(listed).unwrap_or(0);
    if finished {
        return if length == listed { all } else { 0 };
    }
    // One longer than listed is not the file the pass is to send.
    if length > listed {
        return 0;
    }
    u32::try_from(length / CHUNK).unwrap_or(u32::MAX).min(all.saturating_sub(1))
}

/// Whether a chunk that ends so was written: a file given its length before
/// its bytes is zeroes there.
fn ends_written(tail: &[u8]) -> bool {
    tail.iter().any(|byte| *byte != 0)
}

impl Growing {
    fn new(index: u32, path: String, length: u64) -> Option<Self> {
        let chunks = chunk_count(length).filter(|_| length >= SMALLEST)?;
        Some(Self { index, path, length, chunks, next: 0, held: None })
    }

    /// How far the file `name` of `folder` is written, when that is past what
    /// was sent.
    fn ready(&self, folder: &Path, name: &str, finished: bool) -> io::Result<Option<u32>> {
        let (file, length) = in_tree::open(folder, name)?;
        let through = written(length, self.length, finished);
        if through <= self.next {
            return Ok(None);
        }
        if finished {
            return Ok(Some(through));
        }
        let Some((offset, len)) = chunk_span(self.length, self.next) else { return Ok(None) };
        let mut tail = [0; TAIL];
        let from = (offset + len).saturating_sub(TAIL as u64);
        read_exact_at(&file, &mut tail, from)?;
        Ok(ends_written(&tail).then_some(through))
    }
}

/// Chunk `index` of the file `name`, with its hash, unless it is not written
/// yet. The file is open no longer than this. Blocks.
fn load(folder: &Path, name: &str, size: u64, index: u32, finished: bool) -> io::Result<Option<(Hash, Vec<u8>)>> {
    let Some((offset, len)) = chunk_span(size, index) else { return Ok(None) };
    let (file, _) = in_tree::open(folder, name)?;
    let mut data = vec![0; len as usize];
    read_exact_at(&file, &mut data, offset)?;
    if !finished && !ends_written(&data[data.len().saturating_sub(TAIL)..]) {
        return Ok(None);
    }
    Ok(chunk_hash(size, index, &data).map(|hash| (hash, data)))
}

impl Ahead {
    /// Of a reader that shows by `rule` how far it is with the disc's `files`
    /// in `tree`: all but those the core has already, `earlier`.
    pub fn of_disc(rule: Finished, files: &[DiscFile], tree: PathBuf, earlier: &HashSet<u32>, turns: Turns, sent: SentAhead) -> Self {
        let growing = (0..).zip(files).filter(|(index, _)| !earlier.contains(index));
        Self {
            folder: tree,
            shows: Shows::Reader { rule, watched: Watched::new(rule), listed: files.iter().map(|f| f.path.clone()).collect() },
            files: growing.filter_map(|(index, f)| Growing::new(index, f.path.clone(), f.length)).collect(),
            turns,
            sent,
        }
    }

    /// Of files written one after another in `folder`, each named by its
    /// number, with their lengths.
    pub fn of_numbered(files: impl Iterator<Item = (u32, u64)>, folder: PathBuf, turns: Turns, sent: SentAhead) -> Self {
        let files = files.filter_map(|(index, length)| Growing::new(index, index.to_string(), length)).collect();
        Self { folder, shows: Shows::Length, files, turns, sent }
    }

    /// The first file with a chunk to send. Blocks.
    fn look(&mut self) -> Option<Ready> {
        match &mut self.shows {
            Shows::Reader { rule, watched, listed } => {
                let own: Vec<&str> = listed.iter().map(String::as_str).collect();
                let present = in_tree::resolve(&self.folder, &own);
                watched.look(present.iter().zip(&own).filter(|(found, _)| found.is_ok()).map(|(_, path)| (*path).to_owned()));
                let growing: Vec<String> = self.files.iter().map(|f| rule.growing(&f.path)).collect();
                let growing = in_tree::resolve(&self.folder, &growing.iter().map(String::as_str).collect::<Vec<_>>());
                self.files.iter().enumerate().zip(growing).find_map(|((at, file), growing)| {
                    let own = present.get(file.index as usize).and_then(|found| found.as_ref().ok());
                    let finished = own.is_some() && watched.finished(&file.path);
                    let name = if finished { own?.clone() } else { growing.ok()? };
                    let through = file.ready(&self.folder, &name, finished).ok()??;
                    Some(Ready { at, name, through, finished })
                })
            }
            Shows::Length => self.files.iter().enumerate().find_map(|(at, file)| {
                let through = file.ready(&self.folder, &file.path, false).ok()??;
                Some(Ready { at, name: file.path.clone(), through, finished: false })
            }),
        }
    }
}

impl Worker {
    /// Send what the reader has written of `ahead`'s files, `ring` telling of
    /// more. Never returns: the read drops it when the reader ends, and with
    /// it the sends that are under way, which are its own tasks.
    pub(super) async fn send_ahead(&self, h: &HeldJob, run: u32, ahead: Ahead, ring: Ring) -> Infallible {
        if let Err(why) = self.sent_ahead(h, run, ahead, ring).await
            && !h.cancel.is_cancelled()
        {
            let said = format!("no more is sent while the reader runs: {why}; the rest goes up once it has ended");
            self.log.job(Level::Warn, LOG, &h.job, Some(run), said);
        }
        std::future::pending().await
    }

    /// Until every file was sent as far as it is sent here.
    async fn sent_ahead(&self, h: &HeldJob, run: u32, mut ahead: Ahead, mut ring: Ring) -> Result<(), UploadError> {
        let stop = h.cancel.child_token();
        let _stopped = stop.clone().drop_guard();
        while !ahead.files.is_empty() {
            let looked = spawn_blocking(move || {
                let ready = ahead.look();
                (ahead, ready)
            });
            let (back, ready) = looked.await.map_err(|_| UploadError::block(0, SendError::Internal))?;
            ahead = back;
            match ready {
                Some(ready) => self.sent_as_written(h, run, &mut ahead, ready, &stop).await?,
                None => ring.next().await,
            }
        }
        Ok(())
    }

    /// Send the chunks that are `ready`, for as long as nobody is to send the
    /// file whole.
    async fn sent_as_written(&self, h: &HeldJob, run: u32, ahead: &mut Ahead, ready: Ready, stop: &CancellationToken) -> Result<(), UploadError> {
        let Ready { at, name, through, finished } = ready;
        let Ahead { folder, files, turns, sent, .. } = ahead;
        let Some(file) = files.get_mut(at) else { return Ok(()) };
        let (index, size) = (file.index, file.length);
        let Some(_turn) = turns.ahead(index) else {
            files.remove(at);
            return Ok(());
        };
        let (target, limit) = (Target::Disc { run, index }, self.cfg.timeouts.pass_stall);
        #[cfg(any(test, feature = "fault-injection"))]
        let limit = crate::fault::patience(&h.job).unwrap_or(limit);
        if file.held.is_none() {
            // Of an earlier upload that was cut short.
            file.held = Some(self.links.held_chunks(&h.job, target, size, stop, limit).await?);
            self.log.job(Level::Debug, LOG, &h.job, Some(run), format!("file {index} goes up while the reader writes it"));
        }
        // Dropped with this, it ends every send in it.
        let mut puts = JoinSet::new();
        let mut more = true;
        loop {
            while more && puts.len() < UPLOADS_IN_FLIGHT && file.next < through && !turns.left_whole(index) {
                let (folder, name, next) = (folder.clone(), name.clone(), file.next);
                let loaded = spawn_blocking(move || load(&folder, &name, size, next, finished));
                let (hash, data) = match loaded.await.map_err(|_| UploadError::block(0, SendError::Internal))? {
                    Ok(Some(chunk)) => chunk,
                    // Not there yet, or the file has another name by now: the
                    // next look says.
                    Ok(None) => {
                        more = false;
                        continue;
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        more = false;
                        continue;
                    }
                    Err(e) => return Err(UploadError::block(u64::from(next) * CHUNK, SendError::Source(e.kind()))),
                };
                file.next += 1;
                if file.held.as_ref().and_then(|held| held.get(next)) == Some(hash) {
                    continue;
                }
                let (links, job, stop) = (self.links.clone(), h.job.clone(), stop.clone());
                sent.goes(index);
                puts.spawn(async move { links.upload_chunk(&job, target, size, next, hash, Bytes::from(data), &stop, limit).await });
            }
            match puts.join_next().await {
                None => break,
                Some(put) => sent.went(put.map_err(|_| UploadError::block(0, SendError::Internal))??),
            }
        }
        if file.next >= file.chunks {
            files.remove(at);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use scryer_transcode_link::api::Route;

    use super::*;
    use crate::worker::lifecycle_tests::{answer, link_pair, worker};

    const LISTED: u64 = 10 * CHUNK + 7;

    #[test]
    fn only_whole_chunks_below_a_growing_file_s_length_are_written() {
        assert_eq!(written(0, LISTED, false), 0);
        assert_eq!(written(CHUNK - 1, LISTED, false), 0);
        assert_eq!(written(3 * CHUNK + 1, LISTED, false), 3);
        // The last chunk waits for the reader's end of the file, whole or not.
        assert_eq!(written(LISTED, LISTED, false), 10);
        assert_eq!(written(10 * CHUNK, 10 * CHUNK, false), 9);
        assert_eq!(written(LISTED, LISTED, true), 11);
        assert_eq!(written(LISTED + 1, LISTED, false), 0);
        assert_eq!(written(LISTED - 1, LISTED, true), 0);
    }

    #[test]
    fn a_small_file_is_not_sent_ahead() {
        assert!(Growing::new(0, "a".into(), SMALLEST - 1).is_none());
        assert!(Growing::new(0, "a".into(), SMALLEST).is_some());
    }

    #[test]
    fn chunks_sent_ahead_are_not_counted_as_held_before() {
        let sent = SentAhead::default();
        sent.goes(1);
        sent.goes(1);
        sent.went(2);
        sent.goes(2);
        sent.went(1);
        assert_eq!(sent.sent(), 4);
        assert_eq!(sent.held_before(1, 5), 3);
        assert_eq!(sent.held_before(1, 5), 5, "asked for once");
        // The core lost what it got here.
        assert_eq!(sent.held_before(2, 0), 0);
    }

    /// Of a file given its full length first, the chunks that are zeroes to
    /// their end wait; and the file is found under the name it has while it
    /// is written.
    #[test]
    fn a_file_is_ready_as_far_as_its_bytes_are_there() {
        let dir = std::env::temp_dir().join(format!("scryer-worker-ahead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("BDMV/STREAM")).unwrap();
        let path = "BDMV/STREAM/00001.m2ts";
        let files = [DiscFile { path: path.into(), length: LISTED }];
        let new = |rule| Ahead::of_disc(rule, &files, dir.clone(), &HashSet::new(), Turns::default(), SentAhead::default());
        let grown = |name: &str, bytes: &[u8]| {
            let at = dir.join(name);
            std::fs::write(&at, bytes).unwrap();
            // Sparse.
            std::fs::OpenOptions::new().write(true).open(at).unwrap().set_len(LISTED).unwrap();
        };

        let mut in_place = new(Finished::NextStarted);
        assert!(in_place.look().is_none(), "nothing is there");
        grown(path, &[]);
        assert!(in_place.look().is_none());
        grown(path, &vec![7; CHUNK as usize]);
        let ready = in_place.look().expect("its first chunk");
        assert_eq!((ready.at, ready.through, ready.finished, ready.name.as_str()), (0, 10, false, path));
        assert!(load(&dir, path, LISTED, 0, false).unwrap().is_some());
        assert!(load(&dir, path, LISTED, 1, false).unwrap().is_none(), "zeroes");
        in_place.files[0].next = 1;
        assert!(in_place.look().is_none());

        std::fs::remove_file(dir.join(path)).unwrap();
        let mut renamed = new(Finished::Renamed);
        let partial = format!("{path}.partial");
        grown(&partial, &vec![7; CHUNK as usize]);
        assert_eq!(renamed.look().expect("its first chunk").name, partial);
        std::fs::rename(dir.join(&partial), dir.join(path)).unwrap();
        let ready = renamed.look().expect("all of it");
        assert_eq!((ready.through, ready.finished, ready.name.as_str()), (11, true, path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The part of a clip that is being written goes up as far as it is
    /// there, more of it with each word of the reader, and its last chunk not
    /// at all.
    #[tokio::test]
    async fn a_part_of_a_clip_goes_up_as_it_grows() {
        let (worker, _notices, stop, dir) = worker("ahead-ranges", |_| {}).await;
        let h = worker.hold_drive("slot", "disc");
        let (link, mut asked) = link_pair().await;
        worker.links.set(Some(link));
        let folder = dir.join("parts");
        std::fs::create_dir_all(&folder).unwrap();
        let (read, ring) = watch::channel(0);
        let written = |chunks: u64| {
            std::fs::write(folder.join("3"), vec![7; (chunks * CHUNK) as usize + 1]).unwrap();
            read.send_replace(chunks * CHUNK);
        };
        written(2);
        let sent = SentAhead::default();
        let ahead = Ahead::of_numbered([(2, SMALLEST - 1), (3, SMALLEST)].into_iter(), folder.clone(), Turns::default(), sent.clone());
        let sending = worker.send_ahead(&h, 1, ahead, Ring::Bytes(ring));
        let core = async {
            // Bodies are taken side by side: they share the connection's room.
            let (mut chunks, mut bodies) = (Vec::new(), JoinSet::new());
            while chunks.len() < SMALLEST.div_ceil(CHUNK) as usize - 1 {
                let (request, mut to) = tokio::select! {
                    Some(index) = bodies.join_next() => {
                        chunks.push(index.unwrap());
                        if chunks.len() == 2 {
                            chunks.sort_unstable();
                            assert_eq!(chunks, [0, 1], "what was there");
                            written(SMALLEST / CHUNK - 1);
                        }
                        continue;
                    }
                    request = asked.recv() => request.expect("the link is up"),
                };
                let path = request.uri().path_and_query().unwrap().as_str();
                match Route::parse(request.method().as_str(), path).unwrap() {
                    Route::HeldChunks { target: Target::Disc { run: 1, index: 3 }, size: SMALLEST, count, .. } => {
                        // None.
                        let mut body = to.send_response(http::Response::new(()), false).unwrap();
                        body.send_data(vec![0; count.div_ceil(8) as usize].into(), true).unwrap();
                    }
                    Route::UploadChunk { target: Target::Disc { run: 1, index: 3 }, size: SMALLEST, index, .. } => {
                        let mut body = request.into_body();
                        bodies.spawn(async move {
                            while let Some(data) = body.data().await {
                                let _ = body.flow_control().release_capacity(data.unwrap().len());
                            }
                            answer(to, 204);
                            index
                        });
                    }
                    other => panic!("{other:?}"),
                }
            }
            chunks.sort_unstable();
            chunks
        };
        let chunks = tokio::select! {
            chunks = core => chunks,
            never = sending => match never {},
        };
        assert_eq!(chunks, [0, 1, 2, 3, 4, 5, 6]);
        assert_eq!(sent.sent(), 7);
        stop.cancel();
        let _ = std::fs::remove_dir_all(dir);
    }
}
