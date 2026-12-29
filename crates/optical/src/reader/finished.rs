//! Which files of a tree a reader is still writing are finished. A file's
//! length alone never says so: a reader may write a file's last bytes before
//! it is done with the ones before them.

use std::collections::HashMap;

/// How a reader shows, in the tree it writes, that it is done with a file. A
/// file short of its listed length never is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finished {
    /// It writes a file under another name and gives it its own once done.
    Renamed,
    /// It writes a file in place, one stream file after another: it is done
    /// with one once it has started the next.
    NextStarted,
}

/// What a reader that renames its files adds to the name of one it still
/// writes: FreeMKV's library does.
const PARTIAL: &str = ".partial";

impl Finished {
    /// The name the file `path` has in the tree while it is written.
    pub fn growing(self, path: &str) -> String {
        match self {
            Self::Renamed => format!("{path}{PARTIAL}"),
            Self::NextStarted => path.to_owned(),
        }
    }
}

/// The stream files seen so far in a tree, over successive looks at it.
#[derive(Debug)]
pub struct Watched {
    rule: Finished,
    looks: u64,
    /// By upper-case path: the look each was first seen in.
    seen: HashMap<String, u64>,
    /// The last look that found a new file.
    newest: u64,
}

impl Watched {
    pub fn new(rule: Finished) -> Self {
        Self { rule, looks: 0, seen: HashMap::new(), newest: 0 }
    }

    /// Take in one listing of the tree's stream files under their own names.
    pub fn look(&mut self, present: impl IntoIterator<Item = String>) {
        self.looks += 1;
        for path in present {
            let (looks, newest) = (self.looks, &mut self.newest);
            self.seen.entry(path.to_ascii_uppercase()).or_insert_with(|| {
                *newest = looks;
                looks
            });
        }
    }

    /// Whether the reader is done with `path`, if it also has its listed
    /// length. Files first seen in the same look are not told apart, so none
    /// of them is finished before a later look finds a new one.
    pub fn finished(&self, path: &str) -> bool {
        self.seen.get(&path.to_ascii_uppercase()).is_some_and(|&first| match self.rule {
            Finished::Renamed => true,
            Finished::NextStarted => first < self.newest,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(files: &[&str]) -> Vec<String> {
        files.iter().map(|path| (*path).to_owned()).collect()
    }

    #[test]
    fn a_file_written_in_place_is_finished_only_once_the_next_has_started() {
        let mut w = Watched::new(Finished::NextStarted);
        w.look(files(&["a"]));
        w.look(files(&["a"]));
        assert!(!w.finished("A"), "no look alone says so");
        w.look(files(&["a", "b", "c"]));
        assert!(w.finished("A"));
        // Which of these two came last cannot be told.
        assert!(!w.finished("b") && !w.finished("c"));
        w.look(files(&["a", "b", "c", "d"]));
        assert!(w.finished("b") && w.finished("c") && !w.finished("d"));
        assert!(!w.finished("e"));
    }

    #[test]
    fn a_renamed_file_is_finished_at_once() {
        let mut w = Watched::new(Finished::Renamed);
        w.look(files(&["a"]));
        assert!(w.finished("a") && !w.finished("b"));
    }
}
