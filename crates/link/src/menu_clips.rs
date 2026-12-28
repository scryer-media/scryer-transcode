//! A disc's menu clips, fetched by a `disc_menu_clips` pass, and by a read
//! that keeps no copy of the disc's own files: the stream files a disc's menu
//! is drawn from, decrypted, and nothing else of the disc. On a Blu-ray those
//! are clips; on a DVD the menu's own VOB files (`VIDEO_TS.VOB` and
//! `VTS_nn_0.VOB`). Every file the menu opens is brought, for the drawing
//! opens the same ones; one of a DVD's that shows no page is brought empty,
//! which is all the drawing asks of it, and is not read for it.
//!
//! They never travel to the core. The program that reads the drive writes them
//! into the scratch folder of the worker that started it, and tells it of each
//! one; the worker draws the menu from them where they are, sends its finished
//! pages ([`crate::menu_pages`]) and throws them away. They are never files of
//! a read: no read's end verifies them, and a long clip is cut to its first
//! [`MAX_CLIP_BYTES`] ([`fetched_length`]).
//!
//! What is left of this module for a core is [`MenuClipsFault`]: a pass whose
//! menu files could not be fetched says why in
//! [`PassReport::menu_clips`](crate::messages::PassReport::menu_clips).
//! Nothing about a read depends on any of it.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::messages::PassEnd;

/// The most files one menu is drawn from: more than the hundred a DVD has at
/// most, its own and one for each of 99 title sets.
pub const MAX_CLIPS: usize = 128;
/// The most of one Blu-ray clip that is fetched: its graphics are at its
/// start.
pub const MAX_CLIP_BYTES: u64 = 8 << 20;
/// The longest menu file that is fetched. A DVD's own files end at 1 GiB.
pub const MAX_MENU_FILE_BYTES: u64 = 2 << 30;
/// The most a disc's menu files may come to, all together: more than a DVD
/// of two layers holds. They are streamed into scratch and never in memory.
pub const MAX_MENU_FILES_BYTES: u64 = 8 << 30;

/// How long each step of a fetch may take beside the bytes it reads. Nearly
/// all of it is MakeMKV opening the disc, which took under half a minute
/// where it was measured.
pub const FETCH_STEP_BOUND: Duration = Duration::from_secs(180);
/// The steps of a fetch: a look at the disc, an image of its start, and the
/// files out of that.
pub const FETCH_STEPS: u64 = 3;
/// The slowest a drive is given time for: a DVD at its single speed, 11 Mbit
/// a second, in bytes a second.
pub const SLOWEST_DRIVE: u64 = 1_375_000;
/// How long a whole fetch may take, whatever it has to read: the time of a
/// full disc of two layers in a slow drive, and what each of its steps has
/// beside. An hour and 53 minutes. The fetch ends itself by then.
pub const FETCH_BOUND: Duration = Duration::from_secs(FETCH_STEPS * FETCH_STEP_BOUND.as_secs() + MAX_MENU_FILES_BYTES / SLOWEST_DRIVE);
/// How long a fetch that is out of time may take to end by itself, before the
/// worker takes it for stalled.
pub const FETCH_ENDS_BOUND: Duration = Duration::from_secs(300);
/// How long the work on a menu whose files came may take in all: following
/// it, drawing it and reading its words. What a worker has by then is what it
/// sends.
pub const MENU_WORK_BOUND: Duration = Duration::from_secs(30 * 60);
/// The longest a worker takes to fetch a disc's menu and draw it: the three
/// bounds above, 2 hours and 28 minutes. A core that waits for one gives it
/// more: the read of the disc's navigation and the check of the drive before
/// it, and the upload of the pages after it, are not in this.
pub const MENU_BOUND: Duration = Duration::from_secs(FETCH_BOUND.as_secs() + FETCH_ENDS_BOUND.as_secs() + MENU_WORK_BOUND.as_secs());

/// Whether `path` is a Blu-ray stream file.
fn is_clip(path: &str) -> bool {
    crate::navigation::valid_path(path)
        && path.to_ascii_uppercase().strip_prefix("BDMV/STREAM/").is_some_and(|name| !name.contains('/') && name.ends_with(".M2TS"))
}

/// Whether `path` is one of a DVD's menu files: the disc's own
/// (`VIDEO_TS.VOB`) or a title set's (`VTS_nn_0.VOB`). The rest of a title
/// set is its titles.
pub fn is_dvd_menu(path: &str) -> bool {
    let upper = path.to_ascii_uppercase();
    let Some(name) = upper.strip_prefix("VIDEO_TS/") else { return false };
    let set = name.strip_prefix("VTS_").and_then(|rest| rest.strip_suffix("_0.VOB"));
    name == "VIDEO_TS.VOB" || set.is_some_and(|set| set.len() == 2 && set.bytes().all(|b| b.is_ascii_digit()))
}

/// How much of the start of the file at `path`, `listed` bytes long on the
/// disc, is fetched; `None` for one no menu is drawn from. The pages of a
/// DVD's menu lie anywhere in its file, so one with a page comes whole or not
/// at all.
pub fn fetched_length(path: &str, listed: u64) -> Option<u64> {
    if is_dvd_menu(path) { Some(listed) } else { is_clip(path).then_some(listed.min(MAX_CLIP_BYTES)) }
}

/// Why a disc's menu clips could not be fetched ahead of its read. A
/// released code is never renamed or reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MenuClipsFault {
    /// The worker has no MakeMKV registration, by the rule a read goes by.
    NoRegistration,
    /// Not available on the worker's system.
    NotSupported,
    /// MakeMKV's library is not installed beside it, or lacks a function.
    LibraryMissing,
    /// MakeMKV's library is there and the system would not load it: it is for
    /// another processor, damaged, or not signed as the system asks.
    LibraryNotLoaded,
    /// The library could not open the disc.
    OpenFailed,
    /// It did not finish in time and was stopped.
    TimedOut,
    /// The decrypted start of the disc stopped growing, and it was stopped.
    Stalled,
    /// The menu could not be followed to its clips, or one it names is not
    /// on the disc.
    ClipNotFound,
    /// The library could not decrypt a clip.
    DecryptFailed,
    /// A DVD's menu file is scrambled, or the drive does not hand it out for
    /// that, and it lies too far into the disc to be decrypted ahead of the
    /// read, or was still so after it.
    Scrambled,
    /// The drive could not read a clip or the disc's file system.
    DiscUnreadable,
    /// A menu file is past [`MAX_MENU_FILE_BYTES`], or all of them are past
    /// [`MAX_MENU_FILES_BYTES`] or [`MAX_CLIPS`].
    TooLarge,
    /// The worker's scratch has no room for them, or for the decrypted start
    /// of the disc they are taken from.
    NoRoom,
    /// The disc's navigation names no menu clip.
    NoMenu,
    /// Something else is using the drive.
    DriveBusy,
    /// The helper process that fetches them did not start or ended early.
    HelperFailed,
}

impl MenuClipsFault {
    /// Every fault this build knows.
    pub const ALL: &[Self] = &[
        Self::NoRegistration,
        Self::NotSupported,
        Self::LibraryMissing,
        Self::LibraryNotLoaded,
        Self::OpenFailed,
        Self::TimedOut,
        Self::Stalled,
        Self::ClipNotFound,
        Self::DecryptFailed,
        Self::Scrambled,
        Self::DiscUnreadable,
        Self::TooLarge,
        Self::NoRoom,
        Self::NoMenu,
        Self::DriveBusy,
        Self::HelperFailed,
    ];

    /// The stable code, as it travels on the wire.
    pub fn code(self) -> &'static str {
        match self {
            Self::NoRegistration => "MENU_CLIPS_NO_REGISTRATION",
            Self::NotSupported => "MENU_CLIPS_NOT_SUPPORTED",
            Self::LibraryMissing => "MENU_CLIPS_LIBRARY_MISSING",
            Self::LibraryNotLoaded => "MENU_CLIPS_LIBRARY_NOT_LOADED",
            Self::OpenFailed => "MENU_CLIPS_OPEN_FAILED",
            Self::TimedOut => "MENU_CLIPS_TIMED_OUT",
            Self::Stalled => "MENU_CLIPS_STALLED",
            Self::ClipNotFound => "MENU_CLIPS_CLIP_NOT_FOUND",
            Self::DecryptFailed => "MENU_CLIPS_DECRYPT_FAILED",
            Self::Scrambled => "MENU_CLIPS_SCRAMBLED",
            Self::DiscUnreadable => "MENU_CLIPS_DISC_UNREADABLE",
            Self::TooLarge => "MENU_CLIPS_TOO_LARGE",
            Self::NoRoom => "MENU_CLIPS_NO_ROOM",
            Self::NoMenu => "MENU_CLIPS_NO_MENU",
            Self::DriveBusy => "MENU_CLIPS_DRIVE_BUSY",
            Self::HelperFailed => "MENU_CLIPS_HELPER_FAILED",
        }
    }

    /// The fault a wire code names; `None` for one this build does not know.
    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|f| f.code() == code)
    }

    /// How a pass that met it ends.
    pub fn end(self) -> PassEnd {
        match self {
            Self::NoRegistration => PassEnd::PassReaderRegistrationRequired,
            Self::NotSupported | Self::LibraryMissing | Self::LibraryNotLoaded => PassEnd::PassReaderUnavailable,
            Self::OpenFailed => PassEnd::PassReaderCannotOpen,
            Self::TooLarge => PassEnd::PassDiscTooLarge,
            Self::NoRoom => PassEnd::PassScratchLow,
            Self::ClipNotFound | Self::DiscUnreadable => PassEnd::PassDiscUnreadable,
            Self::NoMenu | Self::DriveBusy => PassEnd::PassRefused,
            Self::TimedOut | Self::Stalled | Self::DecryptFailed | Self::Scrambled | Self::HelperFailed => PassEnd::PassReaderFailed,
        }
    }
}

/// [`PassReport::menu_clips`](crate::messages::PassReport::menu_clips): a
/// fault this build knows, or the code of one it does not, kept as sent. On
/// the wire it is the code alone.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum MenuClipsReason {
    Known(MenuClipsFault),
    /// A code a newer worker sent; never one of [`MenuClipsFault::ALL`].
    Unknown(String),
}

impl MenuClipsReason {
    /// The code, as it travels on the wire.
    pub fn code(&self) -> &str {
        match self {
            Self::Known(fault) => fault.code(),
            Self::Unknown(code) => code,
        }
    }
}

impl From<String> for MenuClipsReason {
    fn from(code: String) -> Self {
        MenuClipsFault::from_code(&code).map_or(Self::Unknown(code), Self::Known)
    }
}

impl From<MenuClipsReason> for String {
    fn from(reason: MenuClipsReason) -> Self {
        reason.code().to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A core sizes its deadline by these.
    #[test]
    fn the_longest_a_menu_takes_is_all_its_bounds() {
        assert_eq!([FETCH_BOUND, FETCH_ENDS_BOUND, MENU_WORK_BOUND, MENU_BOUND].map(|bound| bound.as_secs()), [6787, 300, 1800, 8887]);
    }

    /// A DVD's menu files, and none of its titles', come whole; of a
    /// Blu-ray's clips the start.
    #[test]
    fn how_much_of_a_file_is_fetched_goes_by_its_path() {
        let long = MAX_CLIP_BYTES + 6144;
        for path in ["VIDEO_TS/VIDEO_TS.VOB", "VIDEO_TS/VTS_01_0.VOB", "video_ts/vts_99_0.vob"] {
            assert_eq!((fetched_length(path, long), fetched_length(path, 1)), (Some(long), Some(1)), "{path}");
        }
        for path in ["BDMV/STREAM/00001.m2ts", "BDMV/STREAM/00003.M2TS"] {
            assert_eq!((fetched_length(path, long), fetched_length(path, 1)), (Some(MAX_CLIP_BYTES), Some(1)), "{path}");
        }
        for path in [
            "VIDEO_TS/VTS_01_1.VOB",
            "VIDEO_TS/VTS_1_0.VOB",
            "VIDEO_TS/VTS_0a_0.VOB",
            "VIDEO_TS/VIDEO_TS.IFO",
            "VTS_01_0.VOB",
            "VIDEO_TS/a/VTS_01_0.VOB",
            "BDMV/index.bdmv",
            "BDMV/STREAM/SSIF/00001.ssif",
            "../BDMV/STREAM/00001.m2ts",
            "BDMV/STREAM/a/b.m2ts",
        ] {
            assert_eq!(fetched_length(path, 1), None, "{path}");
        }
    }

    #[test]
    fn every_fault_has_its_own_code_and_comes_back_from_it() {
        let mut codes = std::collections::HashSet::new();
        for &fault in MenuClipsFault::ALL {
            assert!(codes.insert(fault.code()) && fault.code().starts_with("MENU_CLIPS_"));
            assert_eq!(MenuClipsReason::from(fault.code().to_owned()), MenuClipsReason::Known(fault));
            assert_ne!(fault.end(), PassEnd::PassDone);
        }
        let newer = MenuClipsReason::from("MENU_CLIPS_SOMETHING_NEW".to_owned());
        assert_eq!(newer, MenuClipsReason::Unknown("MENU_CLIPS_SOMETHING_NEW".into()));
        assert_eq!(serde_json::to_string(&newer).unwrap(), "\"MENU_CLIPS_SOMETHING_NEW\"");
    }
}
