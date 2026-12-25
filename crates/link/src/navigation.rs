//! Navigation frame: big-endian u32 JSON length, a path-sorted array of
//! entries, then the contents of the entries that were read, in that order.
//! Stream contents stay on disc.
//!
//! A DVD keeps each of its information files twice, byte for byte: an
//! `.IFO` and its `.BUP` ([`dvd_twin`]). A disc is read when one of the two
//! was read whole. The other's entry then says why it was not
//! ([`NavEntry::unread`]), carries the digest of the one that was, and has
//! no contents of its own in the frame; [`Navigation::contents`] gives those
//! of its twin under its name, so whoever parses the disc finds each file
//! where the disc lists it.
//!
//! The fingerprint is the BLAKE3 digest of the listing's canonical JSON: the
//! path-sorted array of `{"path","length","blake3"}` in that key order,
//! without white space, `blake3` an array of 32 numbers, or `null` for a
//! file listed only. `unread` is never part of it, so a disc has the same
//! fingerprint whichever of two identical twins could be read. Twins that
//! were both read and differ each keep their own digest.
//!
//! The frame has no version. `unread` is left out where a file was read, so
//! the frame of a disc read whole is as it always was; a core that does not
//! know the field refuses a frame that has it.
use std::collections::{HashMap, HashSet};

use crate::api::{MAX_NAVIGATION_BYTES, MAX_OUTPUT_BYTES};
use crate::messages::PassEnd::{self, PassDiscTooLarge as TooLarge, PassDiscUnreadable as Invalid};
use crate::navigation_fault::NavigationFault;
use scryer_transcode_command::MAX_DISC_FILES;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NavEntry {
    pub path: String,
    pub length: u64,
    /// The digest of the file's contents, or of its twin's when it could
    /// not be read; none for a file that is listed only.
    pub blake3: Option<[u8; 32]>,
    /// Why this file could not be read. Its contents are then its twin's: an
    /// `.IFO` with this set is read from the disc's backup copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unread: Option<NavigationFault>,
}

#[derive(Debug)]
pub struct Navigation<'a> {
    pub entries: Vec<NavEntry>,
    pub fingerprint: [u8; 32],
    data: Vec<Option<&'a [u8]>>,
}

impl<'a> Navigation<'a> {
    /// The file's contents, its twin's when it could not be read itself.
    /// None for a listing-only entry or an index beyond the manifest.
    pub fn contents(&self, index: usize) -> Option<&'a [u8]> {
        self.data.get(index).copied().flatten()
    }

    /// How long the file is to whoever reads it here: as long as its
    /// contents, which may be a twin's listed with another length, and as
    /// listed for a file that is listed only. None beyond the manifest.
    pub fn length(&self, index: usize) -> Option<u64> {
        let listed = self.entries.get(index)?.length;
        Some(self.contents(index).map_or(listed, |bytes| bytes.len() as u64))
    }
}

/// The path, in upper case, of the file a DVD keeps as the copy of `path`:
/// the `.BUP` of `VIDEO_TS/VIDEO_TS.IFO` or of a `VIDEO_TS/VTS_nn_0.IFO`,
/// and the other way round. None for any other file. Names differ in letter
/// case between readers, so compare it with a path in upper case.
pub fn dvd_twin(path: &str) -> Option<String> {
    let canonical = path.to_ascii_uppercase();
    let (stem, twin) = match canonical.strip_suffix(".IFO") {
        Some(stem) => (stem, ".BUP"),
        None => (canonical.strip_suffix(".BUP")?, ".IFO"),
    };
    let set = |name: &str| name.strip_prefix("VTS_").and_then(|n| n.strip_suffix("_0")).is_some_and(|n| n.len() == 2 && n.bytes().all(|b| b.is_ascii_digit()));
    let name = stem.strip_prefix("VIDEO_TS/")?;
    (name == "VIDEO_TS" || set(name)).then(|| format!("{stem}{twin}"))
}

/// Where the read twin of each unread entry is, in the order of `entries`:
/// `(unread, twin)`. The error is the first entry that has none: it is not a
/// DVD's twin, the disc lists no other, or that was not read either.
pub fn read_twins(entries: &[NavEntry]) -> Result<Vec<(usize, usize)>, usize> {
    let mut unread = entries.iter().enumerate().filter(|(_, entry)| entry.unread.is_some()).peekable();
    if unread.peek().is_none() {
        return Ok(Vec::new());
    }
    let read = entries.iter().enumerate().filter(|(_, entry)| entry.unread.is_none() && entry.blake3.is_some());
    let read: HashMap<String, usize> = read.map(|(index, entry)| (entry.path.to_ascii_uppercase(), index)).collect();
    unread.map(|(index, entry)| dvd_twin(&entry.path).and_then(|twin| read.get(&twin)).map(|&twin| (index, twin)).ok_or(index)).collect()
}

/// The fingerprint of the disc with the listing `entries`, in path order, as
/// the module defines it.
pub fn fingerprint(entries: &[NavEntry]) -> Result<[u8; 32], PassEnd> {
    #[derive(Serialize)]
    struct Identity<'a> {
        path: &'a str,
        length: u64,
        blake3: Option<[u8; 32]>,
    }
    let mut hash = blake3::Hasher::new();
    let listing = entries.iter().map(|NavEntry { path, length, blake3, unread: _ }| Identity { path, length: *length, blake3: *blake3 });
    serde::Serializer::collect_seq(&mut serde_json::Serializer::new(&mut hash), listing).map_err(|_| Invalid)?;
    Ok(*hash.finalize().as_bytes())
}

/// The disc path rule, shared with a read's file list.
pub use scryer_transcode_command::valid_disc_path as valid_path;

/// Some(true) includes the bytes, Some(false) includes only name and
/// length. Nothing outside the navigation contract is uploaded.
pub fn contents_required(path: &str) -> Option<bool> {
    if !valid_path(path) {
        return None;
    }
    let canonical = path.to_ascii_uppercase();
    let (folder, rest) = canonical.split_once('/')?;
    match folder {
        "VIDEO_TS" if !rest.contains('/') => Some(rest.ends_with(".IFO") || rest.ends_with(".BUP")),
        "BDMV" if matches!(rest, "INDEX.BDMV" | "MOVIEOBJECT.BDMV") => Some(true),
        "BDMV" => match rest.split_once('/')? {
            ("META", _) => Some(true),
            ("PLAYLIST" | "CLIPINF", leaf) if !leaf.contains('/') => Some(true),
            ("BDJO" | "STREAM", leaf) if !leaf.contains('/') => Some(false),
            _ => None,
        },
        _ => None,
    }
}

pub fn check_frame_size(size: usize) -> Result<(), PassEnd> {
    if size as u64 > MAX_NAVIGATION_BYTES { Err(TooLarge) } else { Ok(()) }
}

// Bound the array while decoding, before allocating a Vec proportional
// to the peer's chosen count.
struct Entries;

impl<'de> serde::de::Visitor<'de> for Entries {
    type Value = Result<Vec<NavEntry>, PassEnd>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("disc manifest")
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut entries = Vec::new();
        while let Some(entry) = seq.next_element::<NavEntry>()? {
            if entries.len() == MAX_DISC_FILES {
                return Ok(Err(TooLarge));
            }
            entries.push(entry);
        }
        Ok(Ok(entries))
    }
}

/// Verify framing, manifest, file boundaries, per-file digests and the twin
/// of each unread file before
/// exposing any slices. The caller must still treat all metadata as untrusted.
pub fn decode(frame: &[u8]) -> Result<Navigation<'_>, PassEnd> {
    check_frame_size(frame.len())?;
    let (header, frame) = frame.split_first_chunk::<4>().ok_or(Invalid)?;
    let (manifest, mut payload) = frame.split_at_checked(u32::from_be_bytes(*header) as usize).ok_or(Invalid)?;
    let mut json = serde_json::Deserializer::from_slice(manifest);
    let entries = serde::Deserializer::deserialize_seq(&mut json, Entries).map_err(|_| Invalid)??;
    json.end().map_err(|_| Invalid)?;
    if entries.is_empty() {
        return Err(Invalid);
    }
    let mut paths = HashSet::new();
    let mut previous = "";
    let mut data = Vec::with_capacity(entries.len());
    for entry in &entries {
        if contents_required(&entry.path) != Some(entry.blake3.is_some())
            || entry.path.as_str() <= previous
            || !paths.insert(entry.path.to_lowercase())
            || entry.length > MAX_OUTPUT_BYTES
        {
            return Err(Invalid);
        }
        previous = &entry.path;
        if let Some(fault) = &entry.unread {
            fault.validate().map_err(|_| Invalid)?;
            data.push(None);
        } else if let Some(expected) = entry.blake3 {
            let (bytes, remaining) = payload.split_at_checked(usize::try_from(entry.length).map_err(|_| TooLarge)?).ok_or(Invalid)?;
            if *blake3::hash(bytes).as_bytes() != expected {
                return Err(Invalid);
            }
            data.push(Some(bytes));
            payload = remaining;
        } else {
            data.push(None);
        }
    }
    if !payload.is_empty() {
        return Err(Invalid);
    }
    for (unread, twin) in read_twins(&entries).map_err(|_| Invalid)? {
        if entries[unread].blake3 != entries[twin].blake3 {
            return Err(Invalid);
        }
        data[unread] = data[twin];
    }
    let fingerprint = fingerprint(&entries)?;
    Ok(Navigation { entries, fingerprint, data })
}
