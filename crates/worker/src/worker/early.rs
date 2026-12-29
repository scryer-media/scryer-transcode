//! The files a disc's menu is drawn from, sent while the reader still copies
//! the rest ([`Resume::menu_first`](scryer_transcode_link::chunks::Resume)):
//! the menu shows minutes into a read that takes hours.
//!
//! Which files those are is found by reading the menu itself
//! ([`menu_files`]) over the disc's navigation and the files the reader is
//! done with so far. When it is done with one is the reader's own rule
//! ([`Finished`]): a file of its full length may still have bytes to come.
//!
//! Nothing else of the read rests on this. A file sent here is not counted
//! as accepted, stays where the reader put it, and is taken in, hashed and
//! sent like any other once the reader has ended; the core then asks only for
//! the chunks that differ, usually none. A failure here is logged and costs
//! the read nothing, and all of it stops when the reader ends.
//!
//! A reader that reports each file it is done with has the read take that one
//! in and send it at once, beside this. The two never send one file at the same
//! time ([`Turns`]): each would find that the core holds none of it, and all of
//! it would go up twice. Whoever comes second asks once the first is done, and
//! then nothing is missing.
//!
//! A file kept of an earlier read of the disc went up before this reader
//! started, and stands whatever this one makes of it ([`super::read`]). The
//! menu is read over the kept bytes, never over the new copy, and it is not
//! sent here: a chunk of the new copy would open the accepted file again.
//!
//! A large file may be on its way in parts already, as its reader writes it
//! ([`super::ahead`]). Whoever sends it whole says so with its turn, and from
//! then on no part of it is sent there.
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::fs::File;
use std::io;

use scryer_transcode_command::DiscFile;
use scryer_transcode_optical::menu::{MenuFiles, Streams, menu_files};
use scryer_transcode_optical::navigation;
use scryer_transcode_optical::reader::{Activity, Finished, Watched};
use tokio::sync::watch;
use tokio::task::spawn_blocking;

use super::in_tree;
use super::kept::{KeptCopy, hash_open};
use super::*;
use crate::client::{Tally, UploadError};
use crate::fsx::read_exact_at;

const LOG: &str = "worker::optical::menu";

/// The listing indexes of the files the menu is known to need, in the order
/// they were found: the ones to send first when the reader ends before they
/// went up.
pub(super) type MenuOrder = Arc<Mutex<Vec<u32>>>;

/// Whose turn it is to send a file. At most three files are sent at a time:
/// one by the read, one of the menu's, and one as it is written.
#[derive(Clone, Default)]
pub(super) struct Turns(Arc<watch::Sender<Sent>>);

/// By listing index.
#[derive(Default)]
struct Sent {
    /// The files being sent now.
    now: Vec<u32>,
    /// Those that were, are or wait to be sent whole.
    whole: HashSet<u32>,
}

/// The turn to send one file, over when this is dropped.
pub(super) struct Turn {
    sending: Turns,
    index: u32,
}

impl Turns {
    /// The turn to send file `index` whole, unless it is being sent.
    pub fn free(&self, index: u32) -> Option<Turn> {
        self.take(index, |sent| {
            sent.whole.insert(index);
            true
        })
    }

    /// The turn to send parts of file `index` ahead of its finish, unless it
    /// is being sent or somebody is to send it whole.
    pub fn ahead(&self, index: u32) -> Option<Turn> {
        self.take(index, |sent| !sent.whole.contains(&index))
    }

    /// Somebody sent file `index` whole, or waits to: parts of it are not to
    /// be sent any more.
    pub fn left_whole(&self, index: u32) -> bool {
        self.0.borrow().whole.contains(&index)
    }

    fn take(&self, index: u32, may: impl FnOnce(&mut Sent) -> bool) -> Option<Turn> {
        let mut taken = false;
        self.0.send_if_modified(|sent| {
            taken = may(sent) && !sent.now.contains(&index);
            if taken {
                sent.now.push(index);
            }
            taken
        });
        taken.then(|| Turn { sending: self.clone(), index })
    }

    /// The turn to send file `index` whole, once nobody else sends it.
    pub async fn wait(&self, index: u32) -> Turn {
        let mut changes = self.0.subscribe();
        loop {
            if let Some(turn) = self.free(index) {
                return turn;
            }
            // Never an error: the sender is `self`'s.
            let _ = changes.wait_for(|sent| !sent.now.contains(&index)).await;
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.sending.0.send_modify(|sent| sent.now.retain(|index| *index != self.index));
    }
}

/// The menu of the disc being read, as far as its files are there.
pub(super) struct MenuFirst {
    navigation: Arc<Vec<u8>>,
    files: Vec<DiscFile>,
    /// The reader's tree, and the folder finished files are taken in to.
    tree: PathBuf,
    kept: PathBuf,
    watched: Watched,
    /// The wanted files the reader is done with, by listed path.
    open: HashMap<String, Arc<File>>,
    /// A wanted file is whole by its length alone.
    held_back: Option<String>,
    order: MenuOrder,
    turns: Turns,
    /// The listing indexes of the files kept of an earlier read.
    earlier: HashSet<u32>,
}

impl MenuFirst {
    pub fn new(rule: Finished, navigation: Arc<Vec<u8>>, files: &[DiscFile], tree: PathBuf, kept: PathBuf) -> Self {
        let (files, watched) = (files.to_vec(), Watched::new(rule));
        Self {
            navigation,
            files,
            tree,
            kept,
            watched,
            open: HashMap::new(),
            held_back: None,
            order: MenuOrder::default(),
            turns: Turns::default(),
            earlier: HashSet::new(),
        }
    }

    /// With these files kept of an earlier read, which the core has.
    pub fn beside(self, earlier: HashSet<u32>) -> Self {
        Self { earlier, ..self }
    }

    /// Those of `paths` that this read is to send.
    fn unsent(&self, mut paths: Vec<String>) -> Vec<String> {
        paths.retain(|path| self.index(path).is_none_or(|index| !self.earlier.contains(&(index as u32))));
        paths
    }

    pub fn order(&self) -> MenuOrder {
        self.order.clone()
    }

    pub fn turns(&self) -> Turns {
        self.turns.clone()
    }

    fn index(&self, path: &str) -> Option<usize> {
        self.files.iter().position(|f| f.path == path)
    }

    fn has(&self, wanted: &[String]) -> bool {
        wanted.iter().all(|path| self.open.contains_key(path))
    }

    /// Look at the reader's tree once and open those of `wanted` it is now
    /// done with. Blocks.
    fn look(&mut self, wanted: &[String]) {
        let listed: Vec<&str> = self.files.iter().map(|f| f.path.as_str()).collect();
        let present = in_tree::resolve(&self.tree, &listed);
        self.watched.look(present.iter().zip(&listed).filter(|(found, _)| found.is_ok()).map(|(_, path)| (*path).to_owned()));
        for path in wanted {
            if self.open.contains_key(path) {
                continue;
            }
            let Some(index) = self.index(path) else { continue };
            let length = self.files[index].length;
            let whole = |opened: io::Result<File>| opened.ok().filter(|f| f.metadata().is_ok_and(|m| m.len() == length));
            // One its reader reported is taken out of the tree at once, and
            // one of an earlier read is only ever there.
            let opened = whole(KeptCopy::data(&self.kept, index as u32)).map(|file| (file, true)).or_else(|| {
                if self.earlier.contains(&(index as u32)) {
                    return None;
                }
                let found = present.get(index)?.as_ref().ok()?;
                Some((whole(in_tree::open(&self.tree, found).map(|(file, _)| file))?, self.watched.finished(path)))
            });
            match opened {
                Some((file, true)) => {
                    self.open.insert(path.clone(), Arc::new(file));
                }
                Some((_, false)) => self.held_back = Some(path.clone()),
                None => {}
            }
        }
    }

    /// Read the menu over the files that are open. Blocks.
    fn read(&mut self) -> MenuFiles {
        let frame = self.navigation.clone();
        let Ok(navigation) = navigation::decode(&frame) else { return MenuFiles::Unreadable };
        let found = menu_files(&navigation, self, None);
        let (MenuFiles::Found { clips: named, .. } | MenuFiles::Needs(named)) = &found else { return found };
        let mut order = self.order.locked();
        for index in named.iter().filter_map(|path| self.index(path)).map(|index| index as u32) {
            if !order.contains(&index) {
                order.push(index);
            }
        }
        drop(order);
        found
    }
}

impl Streams for MenuFirst {
    fn ready(&mut self, path: &str) -> bool {
        self.open.contains_key(path)
    }

    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let (Some(file), Some(index)) = (self.open.get(path), self.index(path)) else { return Err(io::ErrorKind::NotFound.into()) };
        let left = self.files[index].length.saturating_sub(offset);
        let n = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        read_exact_at(file, &mut buf[..n], offset)?;
        Ok(n)
    }
}

impl Worker {
    /// Send the menu's files as the reader finishes them, `activity` ringing
    /// when it did something. Never returns: the read drops it when the
    /// reader ends, with whatever it is sending.
    pub(super) async fn send_menu_first(self: &Arc<Self>, h: &HeldJob, run: u32, menu: MenuFirst, activity: Activity) -> Infallible {
        self.find_and_send(h, run, menu, activity).await;
        std::future::pending().await
    }

    /// `None` when a task failed or a file did not go up.
    async fn find_and_send(self: &Arc<Self>, h: &HeldJob, run: u32, mut menu: MenuFirst, mut activity: Activity) -> Option<()> {
        let stop = h.cancel.child_token();
        let _stopped = stop.clone().drop_guard();
        let mut wanted = Vec::new();
        let (clips, backgrounds) = loop {
            menu = self.finished(h, run, menu, &wanted, &mut activity).await?;
            let (read, found) = spawn_blocking(move || {
                let found = menu.read();
                (menu, found)
            })
            .await
            .ok()?;
            menu = read;
            match found {
                MenuFiles::Needs(paths) => wanted = paths,
                MenuFiles::Found { clips, backgrounds, .. } => break (menu.unsent(clips), menu.unsent(backgrounds)),
                // Said to the core by the navigation it has, or drawn from
                // the whole disc when it is there.
                MenuFiles::NoMenu | MenuFiles::Unreadable => return None,
            }
        };
        let mut tally = Tally::default();
        for path in &clips {
            self.send_early(h, run, &menu, path, &stop, &mut tally).await?;
        }
        if !clips.is_empty() {
            self.log.job(Level::Info, LOG, &h.job, Some(run), format!("sent the {} files of the disc's menu while the reader copies the rest", clips.len()));
        }
        // The pictures behind the menu, each when it is there.
        for path in backgrounds {
            menu = self.finished(h, run, menu, std::slice::from_ref(&path), &mut activity).await?;
            self.send_early(h, run, &menu, &path, &stop, &mut tally).await?;
        }
        Some(())
    }

    /// Until the reader is done with every one of `wanted`.
    async fn finished(&self, h: &HeldJob, run: u32, mut menu: MenuFirst, wanted: &[String], activity: &mut Activity) -> Option<MenuFirst> {
        while !menu.has(wanted) {
            activity.next().await;
            let paths = wanted.to_vec();
            let before = menu.held_back.clone();
            menu = spawn_blocking(move || {
                menu.look(&paths);
                menu
            })
            .await
            .ok()?;
            if let Some(path) = menu.held_back.as_ref().filter(|path| before.as_ref() != Some(*path)) {
                self.log.job(Level::Debug, LOG, &h.job, Some(run), format!("{path} has its full length; it is sent once the reader has started another file"));
            }
        }
        Some(menu)
    }

    /// The turn to send file `index` whole, once nobody else is sending it or
    /// parts of it.
    pub(super) async fn turn_to_send(&self, h: &HeldJob, run: u32, turns: &Turns, index: u32) -> Turn {
        if let Some(turn) = turns.free(index) {
            return turn;
        }
        self.log.job(Level::Debug, LOG, &h.job, Some(run), format!("file {index} is being sent already; what the core lacks of it goes after that"));
        turns.wait(index).await
    }

    async fn send_early(self: &Arc<Self>, h: &HeldJob, run: u32, menu: &MenuFirst, path: &str, stop: &CancellationToken, tally: &mut Tally) -> Option<()> {
        let index = menu.index(path)?;
        let (file, length) = (menu.open.get(path)?.clone(), menu.files[index].length);
        let (data, stopped) = (file.clone(), stop.clone());
        let hashed = spawn_blocking(move || hash_open(&data, length, &stopped)).await.ok()?;
        let unsent = |why: String| self.log.job(Level::Warn, LOG, &h.job, Some(run), format!("{path} could not be sent ahead of the read: {why}"));
        let (map, crc) = match hashed {
            Ok(hashed) => hashed,
            Err(e) => {
                unsent(format!("it cannot be read ({})", e.kind()));
                return None;
            }
        };
        let _turn = self.turn_to_send(h, run, &menu.turns, index as u32).await;
        let (target, limit) = (Target::Disc { run, index: index as u32 }, self.cfg.timeouts.pass_stall);
        let sent: Result<(), UploadError> = self.links.upload_chunks(&h.job, target, Some(file), Arc::new(map), crc, tally, stop, limit).await;
        if let Err(e) = &sent {
            unsent(e.to_string());
        }
        sent.ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn one_file_is_sent_by_one_at_a_time_and_others_beside_it() {
        let turns = Turns::default();
        let first = turns.wait(1).await;
        let _other = turns.free(2).expect("another file");
        assert!(turns.free(1).is_none());
        let waiting = turns.wait(1);
        tokio::pin!(waiting);
        tokio::select! {
            biased;
            _ = &mut waiting => panic!("two send the same file"),
            _ = std::future::ready(()) => {}
        }
        drop(first);
        let _second = waiting.await;
        assert!(turns.free(1).is_none());
    }

    #[test]
    fn no_part_of_a_file_is_sent_once_somebody_is_to_send_it_whole() {
        let turns = Turns::default();
        let part = turns.ahead(1).expect("nobody sends it");
        assert!(!turns.left_whole(1));
        assert!(turns.free(1).is_none(), "parts of it are on their way");
        assert!(turns.left_whole(1));
        drop(part);
        assert!(turns.ahead(1).is_none(), "the one that waits goes next");
        drop(turns.free(1).expect("no part is on its way"));
        assert!(turns.ahead(1).is_none(), "it was sent whole");
        assert!(turns.ahead(2).is_some());
    }

    /// Of a file kept of an earlier read, the reader's new copy is never
    /// opened, not even when the kept one cannot be; any other file is taken
    /// from the tree once the reader is done with it.
    #[test]
    fn a_kept_file_is_read_from_where_it_is_kept_alone() {
        let dir = std::env::temp_dir().join(format!("scryer-worker-early-{}", std::process::id()));
        let (tree, kept) = (dir.join("tree"), dir.join("kept"));
        std::fs::create_dir_all(tree.join("BDMV/STREAM")).unwrap();
        std::fs::create_dir_all(&kept).unwrap();
        let paths: Vec<String> = (0..3).map(|n| format!("BDMV/STREAM/{n:05}.m2ts")).collect();
        let files: Vec<DiscFile> = paths.iter().map(|path| DiscFile { path: path.clone(), length: 3 }).collect();
        for path in &paths {
            std::fs::write(tree.join(path), b"new").unwrap();
        }
        std::fs::write(kept.join("f0"), b"old").unwrap();
        let mut menu = MenuFirst::new(Finished::Renamed, Arc::default(), &files, tree, kept).beside(HashSet::from([0, 1]));
        menu.look(&paths);
        let mut read = |path: &str| {
            let mut buf = [0; 3];
            menu.read_at(path, 0, &mut buf).map(|_| buf)
        };
        assert_eq!(read(&paths[0]).unwrap(), *b"old");
        assert_eq!(read(&paths[1]).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(read(&paths[2]).unwrap(), *b"new");
        assert_eq!(menu.unsent(paths.clone()), paths[2..]);
        drop(menu);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
