//! Navigation frame: big-endian u32 JSON length, a path-sorted array of
//! entries, then the contents of the entries with digests in that order.
//! The fingerprint covers the exact JSON bytes. Stream contents stay on disc.
use std::collections::HashSet;

use crate::api::{MAX_NAVIGATION_BYTES, MAX_OUTPUT_BYTES};
use crate::messages::PassEnd::{self, PassDiscTooLarge as TooLarge, PassDiscUnreadable as Invalid};
use scryer_transcode_command::MAX_DISC_FILES;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NavEntry {
    pub path: String,
    pub length: u64,
    pub blake3: Option<[u8; 32]>,
}

#[derive(Debug)]
pub struct Navigation<'a> {
    pub entries: Vec<NavEntry>,
    pub fingerprint: [u8; 32],
    data: Vec<Option<&'a [u8]>>,
}

impl<'a> Navigation<'a> {
    /// None for a listing-only entry or an index beyond the manifest.
    pub fn contents(&self, index: usize) -> Option<&'a [u8]> {
        self.data.get(index).copied().flatten()
    }
}

pub fn valid_path(path: &str) -> bool {
    path.len() <= 255
        && !path.contains(['\\', ':'])
        && !path.chars().any(char::is_control)
        && !path.split('/').any(|s| matches!(s, "" | "." | "..") || s.ends_with(['.', ' ']))
}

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

/// Verify framing, manifest, file boundaries and per-file digests before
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
        if let Some(expected) = entry.blake3 {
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
    Ok(Navigation { entries, fingerprint: *blake3::hash(manifest).as_bytes(), data })
}
