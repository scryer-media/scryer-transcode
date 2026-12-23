//! Build a navigation frame without reading the stream files.
use std::collections::HashSet;
use std::io::Read;

use scryer_transcode_command::MAX_DISC_FILES;
use scryer_transcode_link::api::MAX_OUTPUT_BYTES;
use scryer_transcode_link::messages::PassEnd::{self, PassDiscTooLarge as TooLarge, PassDiscUnreadable as Invalid};
pub use scryer_transcode_link::navigation::*;

use crate::DiscFolder;

pub(crate) fn encode(folder: &dyn DiscFolder, expected: Option<[u8; 32]>, cancelled: &dyn Fn() -> bool) -> Result<Vec<u8>, PassEnd> {
    let mut files = folder.list(cancelled)?;
    if files.is_empty() {
        return Err(Invalid);
    }
    if files.len() > MAX_DISC_FILES {
        return Err(TooLarge);
    }
    files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    let mut paths = HashSet::new();
    let mut entries = Vec::with_capacity(files.len());
    let mut frame = Vec::new();
    for file in files {
        if cancelled() {
            return Err(PassEnd::PassCancelled);
        }
        if !paths.insert(file.path.to_lowercase()) || file.length > MAX_OUTPUT_BYTES {
            return Err(Invalid);
        }
        let blake3 = if contents_required(&file.path).ok_or(Invalid)? {
            let size = usize::try_from(file.length).map_err(|_| TooLarge)?;
            let end = frame.len().checked_add(size).ok_or(TooLarge)?;
            check_frame_size(end.checked_add(4).ok_or(TooLarge)?)?;
            let mut input = folder.read(&file.path)?;
            let mut hash = blake3::Hasher::new();
            while frame.len() < end {
                if cancelled() {
                    return Err(PassEnd::PassCancelled);
                }
                let start = frame.len();
                frame.resize(end.min(start + 64 * 1024), 0);
                input.read_exact(&mut frame[start..]).map_err(|_| Invalid)?;
                hash.update(&frame[start..]);
            }
            if input.read(&mut [0]).map_err(|_| Invalid)? != 0 {
                return Err(PassEnd::PassDiscChanged);
            }
            Some(*hash.finalize().as_bytes())
        } else {
            None
        };
        entries.push(NavEntry { path: file.path, length: file.length, blake3 });
    }
    let manifest = serde_json::to_vec(&entries).map_err(|_| Invalid)?;
    check_frame_size(4 + manifest.len() + frame.len())?;
    if expected.is_some_and(|hash| hash != *blake3::hash(&manifest).as_bytes()) {
        return Err(PassEnd::PassDiscChanged);
    }
    let payload = frame.len();
    let prefix = 4 + manifest.len();
    frame.resize(prefix + payload, 0);
    frame.copy_within(..payload, prefix);
    frame[..4].copy_from_slice(&(manifest.len() as u32).to_be_bytes());
    frame[4..prefix].copy_from_slice(&manifest);
    Ok(frame)
}
