//! A job whose source is what its worker kept of a disc read, so a disc's
//! titles are made without the disc's files leaving the machine that read it.
//!
//! The read is made with [`Resume::hold`](crate::chunks::Resume::hold): the
//! worker keeps every file and sends none, and its report names each one it
//! has whole ([`PassReport::accepted`](crate::messages::PassReport::accepted)),
//! by its BLAKE3. The core then gives the same worker jobs whose source is byte
//! ranges of those files ([`KeptSource`]). Everything else of such a job is as
//! of any other: its passes, its pieces and their acceptance.
//!
//! What the core knows of these bytes is what the worker said of them. It binds
//! a job to them by naming each file's BLAKE3: a worker that holds other bytes
//! under the same read refuses the pass, and one whose disk damaged them since
//! ends it, because every chunk is checked against its hash as it is read.
//!
//! # Skew
//!
//! A worker that can do both says so in its check-in
//! ([`Optical::hold_reads`](crate::checkin::Optical::hold_reads)):
//!
//! - An older core passes the capability by and sends neither `hold` nor a
//!   kept source.
//! - An older worker announces nothing, so the core sends it neither, and has
//!   the disc's files sent as before. It would take a held read for one to
//!   send, and ask the core for a source the core does not have.
//!
//! # Until when
//!
//! A kept source lives by the rules of any read a worker keeps
//! ([`crate::chunks`], "What each end keeps, and until when"). A pass that uses
//! it renews its time, and no pass takes it from under another. The core
//! releases the read when nothing of its import needs it any more.

use serde::{Deserialize, Serialize};

use crate::chunks::{Hash, MAX_CHUNKED_FILE, ReadId};

/// The most files, and the most ranges, one source names.
pub const MAX_KEPT_PARTS: usize = 10_000;

/// The source of a job: `extents` one after the other, of files the worker
/// kept of `read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptSource {
    pub read: ReadId,
    /// The files the ranges are of.
    pub files: Vec<KeptSourceFile>,
    pub extents: Vec<KeptExtent>,
}

/// A file as the read's report named it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptSourceFile {
    /// Its place in the read's request.
    pub index: u32,
    pub size: u64,
    pub blake3: Hash,
}

/// `length` bytes from `offset` of `files[file]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptExtent {
    /// A place in [`KeptSource::files`].
    pub file: u32,
    pub offset: u64,
    pub length: u64,
}

impl KeptSource {
    /// How long the source is; `None` when it is not one: no range, too many
    /// parts, an empty range, one outside its file, a file named twice or
    /// larger than any kept one.
    pub fn size(&self) -> Option<u64> {
        let parts = 1..=MAX_KEPT_PARTS;
        if !parts.contains(&self.files.len()) || !parts.contains(&self.extents.len()) {
            return None;
        }
        let mut indexes: Vec<u32> = self.files.iter().map(|f| f.index).collect();
        indexes.sort_unstable();
        if indexes.windows(2).any(|w| w[0] == w[1]) || self.files.iter().any(|f| f.size > MAX_CHUNKED_FILE) {
            return None;
        }
        self.extents.iter().try_fold(0u64, |total, e| {
            let file = self.files.get(usize::try_from(e.file).ok()?)?;
            let end = e.offset.checked_add(e.length)?;
            if e.length == 0 || end > file.size { None } else { total.checked_add(e.length) }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> KeptSource {
        KeptSource {
            read: "00112233445566778899aabbccddeeff".parse().unwrap(),
            files: vec![KeptSourceFile { index: 4, size: 100, blake3: [1; 32] }, KeptSourceFile { index: 2, size: 50, blake3: [2; 32] }],
            extents: vec![KeptExtent { file: 1, offset: 0, length: 50 }, KeptExtent { file: 0, offset: 10, length: 90 }],
        }
    }

    #[test]
    fn a_source_is_as_long_as_its_ranges() {
        assert_eq!(source().size(), Some(140));
        let json = serde_json::to_vec(&source()).unwrap();
        assert_eq!(serde_json::from_slice::<KeptSource>(&json).unwrap(), source());
    }

    #[test]
    fn what_is_no_source_has_no_size() {
        let not = |change: &dyn Fn(&mut KeptSource)| {
            let mut s = source();
            change(&mut s);
            assert_eq!(s.size(), None, "{s:?}");
        };
        not(&|s| s.files.clear());
        not(&|s| s.extents.clear());
        not(&|s| s.files[1].index = 4);
        not(&|s| s.files[0].size = MAX_CHUNKED_FILE + 1);
        not(&|s| s.extents[0].file = 2);
        not(&|s| s.extents[0].length = 0);
        not(&|s| s.extents[0].offset = 1);
        not(&|s| s.extents[1].offset = u64::MAX);
        not(&|s| s.extents = vec![s.extents[0]; MAX_KEPT_PARTS + 1]);
    }
}
