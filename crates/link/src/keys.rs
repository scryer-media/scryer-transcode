//! The operator's own disc key files, handed from the core to workers with
//! disc reading on, in addition to any key file a worker is given itself
//! or ships with.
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
//!
//! The operator's MakeMKV registration key ([`MakeMkvKey`]) is handed the
//! same way, whole, in [`crate::messages::Push::MakeMkvKey`]: given, or
//! withdrawn with no key. A worker's own key wins over it. The worker
//! answers with no notice: its check-in says where the registration its
//! MakeMKV reader uses comes from ([`crate::checkin::Registration`]), and a
//! core sends the push only to a worker whose MakeMKV reader says that.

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

/// Shortest MakeMKV registration key taken: the shortest secret the log
/// redacts ([`crate::log::MIN_SECRET`]), so a key taken is never logged.
pub const MIN_MAKEMKV_KEY: usize = crate::log::MIN_SECRET;
/// Longest MakeMKV registration key taken.
pub const MAX_MAKEMKV_KEY: usize = 128;

/// A MakeMKV registration key: the operator's, configured on the worker, or
/// the one the core hands with [`crate::messages::Push::MakeMkvKey`].
///
/// [`MIN_MAKEMKV_KEY`] to [`MAX_MAKEMKV_KEY`] bytes of ASCII letters,
/// digits and `-_@.+/=`, so it is written into MakeMKV's settings file
/// with no quoting to escape. It travels as a JSON string; a received one
/// is checked ([`MakeMkvKey::is_valid`]) before any use. Its text never
/// shows in `Debug`, and is zeroed when dropped.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MakeMkvKey(String);

impl MakeMkvKey {
    /// The key in `text`, surrounding white space removed; None when it is
    /// not within the bounds above.
    pub fn parse(text: &str) -> Option<Self> {
        let key = Self(text.trim().to_string());
        key.is_valid().then_some(key)
    }

    /// [`MakeMkvKey::parse`] of text given whole, such as an environment
    /// variable's; the text is zeroed after, key or not.
    pub fn take(text: String) -> Option<Self> {
        let text = zeroize::Zeroizing::new(text);
        Self::parse(&text)
    }

    /// The key `from` holds, at most `limit` bytes in all; None when it is
    /// not a key, and [`std::io::ErrorKind::FileTooLarge`] when there is
    /// more: a longer file is refused, never cut. Read into one buffer,
    /// sized once so it is never moved, and zeroed after.
    pub fn read(mut from: impl std::io::Read, limit: u64) -> std::io::Result<Option<Self>> {
        // One byte past the limit tells a longer file from one at it.
        let size = usize::try_from(limit).ok().and_then(|l| l.checked_add(1)).ok_or(std::io::ErrorKind::InvalidInput)?;
        let mut buf = zeroize::Zeroizing::new(vec![0u8; size]);
        let mut n = 0;
        while let Some(rest) = buf.get_mut(n..).filter(|rest| !rest.is_empty()) {
            match from.read(rest) {
                Ok(0) => break,
                Ok(got) => n = n.saturating_add(got).min(size),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        if n == size {
            return Err(std::io::ErrorKind::FileTooLarge.into());
        }
        Ok(buf.get(..n).and_then(|text| std::str::from_utf8(text).ok()).and_then(Self::parse))
    }

    pub fn is_valid(&self) -> bool {
        let k = self.0.as_bytes();
        (MIN_MAKEMKV_KEY..=MAX_MAKEMKV_KEY).contains(&k.len()) && k.iter().all(|b| b.is_ascii_alphanumeric() || b"-_@.+/=".contains(b))
    }

    /// The key's text, for the one place that gives it to MakeMKV.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// A MakeMKV settings file holding only this key: `app_Key = "<key>"`,
    /// in memory that is zeroed after.
    pub fn settings_file(&self) -> zeroize::Zeroizing<Vec<u8>> {
        let mut text = zeroize::Zeroizing::new(Vec::with_capacity(self.0.len() + 13));
        text.extend_from_slice(b"app_Key = \"");
        text.extend_from_slice(self.0.as_bytes());
        text.extend_from_slice(b"\"\n");
        text
    }
}

impl std::fmt::Debug for MakeMkvKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MakeMkvKey(<redacted>)")
    }
}

impl Drop for MakeMkvKey {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.0);
    }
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

    #[test]
    fn a_makemkv_key_is_bounded_and_never_shown() {
        let key = MakeMkvKey::parse("  T-synthetic-fixture_@.+/=\n").unwrap();
        assert_eq!(key.expose(), "T-synthetic-fixture_@.+/=");
        assert_eq!(&key.settings_file()[..], b"app_Key = \"T-synthetic-fixture_@.+/=\"\n");
        assert_eq!(format!("{key:?}"), "MakeMkvKey(<redacted>)");
        assert!(!format!("{:?}", Some(key.clone())).contains("synthetic"));
        assert_eq!(serde_json::to_string(&key).unwrap(), "\"T-synthetic-fixture_@.+/=\"");
        assert!(MakeMkvKey::parse(&"T".repeat(MAX_MAKEMKV_KEY)).is_some());
        // Every key taken is long enough for the log to redact it.
        assert_eq!(MIN_MAKEMKV_KEY, crate::log::MIN_SECRET);
        assert!(MakeMkvKey::parse(&"T".repeat(MIN_MAKEMKV_KEY)).is_some());
        for bad in [
            "".to_string(),
            "T-x".into(),
            "T".repeat(MIN_MAKEMKV_KEY - 1),
            "T".repeat(MAX_MAKEMKV_KEY + 1),
            "T-synthetic fixture".into(),
            "T-synthetic\"fixture".into(),
            "T-synthetic\\fixture".into(),
            "T-synthetic\nfixture".into(),
            "T-synthetic'fixture".into(),
            "T-synthétique-fixture".into(),
        ] {
            assert!(MakeMkvKey::parse(&bad).is_none(), "{bad:?}");
        }
        assert_eq!(MakeMkvKey::take(" T-synthetic-fixture\n".to_string()).map(|k| k.expose().to_string()).as_deref(), Some("T-synthetic-fixture"));
        assert!(MakeMkvKey::take("T-x".to_string()).is_none());
        // A key read whole, never cut: a longer source is refused.
        let read = |text: &[u8]| MakeMkvKey::read(text, 64).map(|k| k.map(|k| k.expose().to_string()));
        assert_eq!(read(b"  T-synthetic-fixture\n").unwrap().as_deref(), Some("T-synthetic-fixture"));
        let at_limit = format!("{}T-synthetic", " ".repeat(64 - 11));
        assert_eq!(read(at_limit.as_bytes()).unwrap().as_deref(), Some("T-synthetic"));
        let past = format!("{}T-synthetic-fixture", " ".repeat(64 - 11));
        assert_eq!(read(past.as_bytes()).unwrap_err().kind(), std::io::ErrorKind::FileTooLarge);
        assert_eq!(read(b"T-synthetic\xff").unwrap(), None);
        // A received key is checked before use.
        let received: MakeMkvKey = serde_json::from_str("\"T-synthetic\\\"fixture\"").unwrap();
        assert!(!received.is_valid());
    }
}
