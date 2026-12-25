//! Build a navigation frame without reading the stream files.
//!
//! A file that could not be opened or read does not stop the look at the
//! disc: the rest are read too, each failure is told as it is met, and the
//! navigation stands when every file that failed is one of a DVD's twins
//! whose other was read ([`dvd_twin`]). Everything else ends it at once.
use std::collections::HashSet;
use std::io::{ErrorKind, Read};

use scryer_transcode_command::{DiscFile, MAX_DISC_FILES};
use scryer_transcode_link::api::MAX_OUTPUT_BYTES;
use scryer_transcode_link::messages::PassEnd::{self, PassDiscTooLarge as TooLarge, PassDiscUnreadable as Invalid};
pub use scryer_transcode_link::navigation::*;
use scryer_transcode_link::navigation_fault::{IoFaultKind, NavigationFault, NavigationFaultKind as Fault};

use crate::{DiscFolder, Unread};

/// What a navigation read tells of a file as it goes: one of these for each
/// file with contents, at most [`MAX_DISC_FILES`] of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Noted<'a> {
    /// Its contents were read whole.
    Read { path: &'a str, length: u64 },
    /// It could not be read; the fault names it. The read goes on.
    Unread(&'a NavigationFault),
}

/// [`encode_noting`], telling nothing of the files.
#[cfg(any(target_os = "linux", all(windows, target_pointer_width = "64"), test, all(feature = "optical-fake", unix)))]
pub(crate) fn encode(folder: &dyn DiscFolder, expected: Option<[u8; 32]>, cancelled: &dyn Fn() -> bool) -> Result<Vec<u8>, Unread> {
    encode_noting(folder, expected, cancelled, &|_| {})
}

/// Whether `unread` is of its one file: it could not be opened, or not read
/// to its listed end. Not when the drive or its disc is gone, which every
/// other file would only say again.
fn of_one_file(unread: &Unread) -> bool {
    let Some(fault) = &unread.fault else { return false };
    let drive =
        fault.io.is_some_and(|io| matches!(io.kind, IoFaultKind::DeviceNotReady | IoFaultKind::DeviceGone | IoFaultKind::NoMedia | IoFaultKind::MediaChanged));
    matches!(fault.kind, Fault::FileNotOpened | Fault::FileNotRead | Fault::FileCutShort) && !drive
}

/// Add the contents of `file`, up to the end `end`, to `frame`; their digest.
fn read_whole(folder: &dyn DiscFolder, file: &DiscFile, frame: &mut Vec<u8>, end: usize, cancelled: &dyn Fn() -> bool) -> Result<[u8; 32], Unread> {
    let failed = |end, kind| Unread::new(end, kind).at(&file.path).listed(file.length);
    let mut input = folder.read(&file.path).map_err(|unread| unread.listed(file.length))?;
    let first = frame.len();
    let mut hash = blake3::Hasher::new();
    while frame.len() < end {
        if cancelled() {
            return Err(PassEnd::PassCancelled.into());
        }
        let start = frame.len();
        let offset = (start - first) as u64;
        frame.resize(end.min(start + 64 * 1024), 0);
        input.read_exact(&mut frame[start..]).map_err(|e| {
            if e.kind() == ErrorKind::UnexpectedEof {
                failed(Invalid, Fault::FileCutShort).from_offset(offset)
            } else {
                failed(Invalid, Fault::FileNotRead).from_offset(offset).by(&e)
            }
        })?;
        hash.update(&frame[start..]);
    }
    if input.read(&mut [0]).map_err(|e| failed(Invalid, Fault::FileNotRead).from_offset(file.length).by(&e))? != 0 {
        return Err(failed(PassEnd::PassDiscChanged, Fault::FileLongerThanListed));
    }
    Ok(*hash.finalize().as_bytes())
}

/// The frame of `folder`'s navigation, telling `noted` of each file with
/// contents once it was read or could not be.
pub(crate) fn encode_noting(
    folder: &dyn DiscFolder,
    expected: Option<[u8; 32]>,
    cancelled: &dyn Fn() -> bool,
    noted: &dyn Fn(Noted<'_>),
) -> Result<Vec<u8>, Unread> {
    let mut files = folder.list(cancelled)?;
    if files.is_empty() {
        return Err(Unread::new(Invalid, Fault::NoFiles));
    }
    if files.len() > MAX_DISC_FILES {
        return Err(Unread::new(TooLarge, Fault::TooManyFiles));
    }
    files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    let mut paths = HashSet::new();
    // As many as there are files, and so are the faults kept in them.
    let mut entries = Vec::with_capacity(files.len());
    let mut frame = Vec::new();
    for file in files {
        if cancelled() {
            return Err(PassEnd::PassCancelled.into());
        }
        let failed = |end, kind| Unread::new(end, kind).at(&file.path).listed(file.length);
        if !paths.insert(file.path.to_lowercase()) {
            return Err(failed(Invalid, Fault::NameRepeated));
        }
        if file.length > MAX_OUTPUT_BYTES {
            return Err(failed(Invalid, Fault::FileTooLong));
        }
        let (mut blake3, mut unread) = (None, None);
        if contents_required(&file.path).ok_or_else(|| failed(Invalid, Fault::FileNotNavigation))? {
            let too_large = || failed(TooLarge, Fault::NavigationTooLarge);
            let size = usize::try_from(file.length).map_err(|_| too_large())?;
            let first = frame.len();
            let end = first.checked_add(size).ok_or_else(too_large)?;
            check_frame_size(end.checked_add(4).ok_or_else(too_large)?).map_err(|_| too_large())?;
            match read_whole(folder, &file, &mut frame, end, cancelled) {
                Ok(digest) => {
                    noted(Noted::Read { path: &file.path, length: file.length });
                    blake3 = Some(digest);
                }
                Err(one) => {
                    if !of_one_file(&one) {
                        return Err(one);
                    }
                    if let Some(fault) = &one.fault {
                        noted(Noted::Unread(fault));
                    }
                    frame.truncate(first);
                    unread = one.fault;
                }
            }
        }
        entries.push(NavEntry { path: file.path, length: file.length, blake3, unread });
    }
    let twins = match read_twins(&entries) {
        Ok(twins) => twins,
        // The first that nothing makes up for is what ends the look.
        Err(first) => return Err(Unread { end: Invalid, fault: entries.swap_remove(first).unread }),
    };
    for (unread, twin) in twins {
        entries[unread].blake3 = entries[twin].blake3;
    }
    let manifest = serde_json::to_vec(&entries).map_err(|_| Unread::new(Invalid, Fault::ListingNotEncoded))?;
    check_frame_size(4 + manifest.len() + frame.len()).map_err(|end| Unread::new(end, Fault::NavigationTooLarge))?;
    if let Some(expected) = expected
        && fingerprint(&entries).map_err(|end| Unread::new(end, Fault::ListingNotEncoded))? != expected
    {
        return Err(Unread::new(PassEnd::PassDiscChanged, Fault::FingerprintDiffers));
    }
    let payload = frame.len();
    let prefix = 4 + manifest.len();
    frame.resize(prefix + payload, 0);
    frame.copy_within(..payload, prefix);
    frame[..4].copy_from_slice(&(manifest.len() as u32).to_be_bytes());
    frame[4..prefix].copy_from_slice(&manifest);
    Ok(frame)
}
