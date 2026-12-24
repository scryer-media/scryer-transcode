//! A disc's files in memory. A program asks for them in any letter case,
//! and a drive's file list may be in upper case only, so case is not told
//! apart.

use std::collections::BTreeMap;

use scryer_transcode_bdj::{DiscEntry, DiscTree, EntryKind, MemoryDisc, ReadFault};
use scryer_transcode_link::menu_pages::{MenuHasher, MenuPagesKind};

pub struct DiscFiles {
    disc: MemoryDisc,
    menu_hash: [u8; 32],
}

impl DiscFiles {
    /// Each file by its path from the disc's root.
    pub fn of(files: impl IntoIterator<Item = (String, Vec<u8>)>) -> Self {
        // In path order, so that the hash does not hang on theirs.
        let files: BTreeMap<String, Vec<u8>> = files.into_iter().map(|(path, bytes)| (path.to_uppercase(), bytes)).collect();
        let mut hasher = MenuHasher::new(MenuPagesKind::Java);
        let mut disc = MemoryDisc::new();
        for (path, bytes) in files {
            hasher.part(&path, &bytes);
            disc.insert(path, bytes);
        }
        Self { disc, menu_hash: hasher.finish() }
    }

    /// Which menu it is, by every file and its path.
    pub fn menu_hash(&self) -> [u8; 32] {
        self.menu_hash
    }
}

impl DiscTree for DiscFiles {
    fn stat(&self, path: &str) -> Option<EntryKind> {
        self.disc.stat(&path.to_uppercase())
    }

    fn read(&self, path: &str) -> Result<Vec<u8>, ReadFault> {
        self.disc.read(&path.to_uppercase())
    }

    fn list(&self, path: &str) -> Vec<DiscEntry> {
        self.disc.list(&path.to_uppercase())
    }
}
