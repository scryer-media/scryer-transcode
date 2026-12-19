//! The operator's own disc key files, handed from the core to workers with
//! disc reading on, in addition to any key file a worker is given itself.
//!
//! - The core announces the whole set it hands this worker with
//!   [`crate::messages::Push::KeyFiles`]: per file an opaque id, its length
//!   and its BLAKE3. An empty set takes every handed file away. The core
//!   records the set with [`crate::accept::Leases::announce_key_files`];
//!   only an announced file can be fetched, and only within its length.
//! - The worker fetches each file it lacks in chunks of at most
//!   [`KEY_FILE_CHUNK`] bytes (`GET /v1/keys/{id}?offset=&length=`,
//!   [`crate::api::Route::KeyFile`]) and uses it only once its whole length
//!   matches the announced BLAKE3.
//! - The worker answers each announcement with
//!   [`crate::messages::Notice::KeyFilesHeld`]: the ids it holds and uses.
//!
//! A worker that does not know the push ignores it; a core that does not
//! know the notice ignores it, and never sends the push. The bytes are
//! never logged.

use serde::{Deserialize, Serialize};

/// Files in one announcement.
pub const MAX_KEY_FILES: usize = 16;
/// Bytes of one key file.
pub const MAX_KEY_FILE_BYTES: u64 = 256 << 20;
/// Bytes of one fetch.
pub const KEY_FILE_CHUNK: u64 = 4 << 20;

/// One key file as the core announces it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyFile {
    /// The core's opaque id: `[A-Za-z0-9_-]{1,MAX_ID}`. The worker never
    /// uses it as a file name.
    pub id: String,
    /// Bytes, 1 to [`MAX_KEY_FILE_BYTES`].
    pub length: u64,
    /// BLAKE3 of the whole file, 64 lowercase hex digits.
    pub blake3: String,
}

impl KeyFile {
    pub fn new(id: impl Into<String>, data: &[u8]) -> Self {
        Self { id: id.into(), length: data.len() as u64, blake3: blake3::hash(data).to_hex().to_string() }
    }

    /// Whether `data` is this file.
    pub fn matches(&self, data: &[u8]) -> bool {
        data.len() as u64 == self.length && blake3::hash(data).to_hex().as_str() == self.blake3
    }
}

fn is_digest(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// An announcement within its bounds: at most [`MAX_KEY_FILES`], ids valid
/// and distinct, each length within [`MAX_KEY_FILE_BYTES`] and not zero,
/// each digest 64 lowercase hex digits.
pub fn valid_key_files(files: &[KeyFile]) -> bool {
    files.len() <= MAX_KEY_FILES
        && files.iter().enumerate().all(|(i, f)| {
            crate::api::valid_id(&f.id) && (1..=MAX_KEY_FILE_BYTES).contains(&f.length) && is_digest(&f.blake3) && files[..i].iter().all(|g| g.id != f.id)
        })
}

/// The ids a worker reports holding: at most [`MAX_KEY_FILES`], each valid
/// and distinct.
pub fn valid_held(ids: &[String]) -> bool {
    ids.len() <= MAX_KEY_FILES && ids.iter().enumerate().all(|(i, id)| crate::api::valid_id(id) && !ids[..i].contains(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn announcements_hold_their_bounds() {
        let one = KeyFile::new("k1", b"synthetic key file");
        assert!(one.matches(b"synthetic key file"));
        assert!(!one.matches(b"synthetic key filf"));
        assert!(valid_key_files(&[]));
        assert!(valid_key_files(std::slice::from_ref(&one)));
        assert!(!valid_key_files(&[one.clone(), one.clone()]));
        assert!(!valid_key_files(&[KeyFile { length: 0, ..one.clone() }]));
        assert!(!valid_key_files(&[KeyFile { length: MAX_KEY_FILE_BYTES + 1, ..one.clone() }]));
        assert!(!valid_key_files(&[KeyFile { blake3: one.blake3.to_uppercase(), ..one.clone() }]));
        assert!(!valid_key_files(&[KeyFile { id: "../k".into(), ..one.clone() }]));
        let many: Vec<KeyFile> = (0..=MAX_KEY_FILES).map(|i| KeyFile { id: format!("k{i}"), ..one.clone() }).collect();
        assert!(valid_key_files(&many[..MAX_KEY_FILES]));
        assert!(!valid_key_files(&many));
        assert!(valid_held(&["k1".into(), "k2".into()]));
        assert!(!valid_held(&["k1".into(), "k1".into()]));
    }
}
