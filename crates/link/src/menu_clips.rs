//! A disc's menu clips, fetched ahead of a read by a `disc_menu_clips` pass:
//! the stream files a disc's menu is drawn from, decrypted, and nothing else
//! of the disc. On a Blu-ray those are clips; on a DVD the menu's own VOB
//! files (`VIDEO_TS.VOB` and `VTS_nn_0.VOB`), of which only those with a page
//! to draw are brought.
//!
//! A Blu-ray whose menu is a Java program (BD-J) has no pictures of it in its
//! clips. When a disc has any `BDMV/BDJO/*.bdjo`, the frame also carries what
//! that program is run from ([`is_java_menu_file`]): the program, its data and
//! the disc's navigation. They lie unscrambled on the disc and are sent as
//! they are, each whole. A disc without menu clips may bring only these. They
//! are all there or none is: when they are over their bounds or one cannot be
//! read, the clips still come, and the report of a pass that is done says why
//! the rest did not ([`MenuClipsFault::leaves_clips`]). A worker that brings
//! them says so in its check-in
//! ([`Optical::java_menu`](crate::checkin::Optical::java_menu)); nothing in the
//! pass asks for them.
//!
//! All of these are a source to make a menu from and are never files of a
//! read: they come before there is one, no read's end verifies them, and a
//! long clip is cut to its first [`MAX_CLIP_BYTES`] ([`fetched_length`]). So
//! they have an upload target of their own
//! ([`Target::MenuClips`](crate::api::Target::MenuClips)), are checked against
//! the BLAKE3 of what was sent and no other, and are thrown away once the read
//! has delivered the disc's own files.
//!
//! The frame is a big-endian u32 JSON length, a path-sorted array of
//! [`ClipEntry`], then each file's bytes in that order.
//!
//! A core pushes the pass only to a worker whose check-in sets
//! [`Optical::menu_clips`](crate::checkin::Optical::menu_clips); an older
//! worker would refuse the kind. A pass that brought nothing says why in
//! [`PassReport::menu_clips`](crate::messages::PassReport::menu_clips).
//! Nothing about a read depends on any of it.

use serde::{Deserialize, Serialize};

use crate::api::MAX_OUTPUT_BYTES;
use crate::messages::PassEnd::{self, PassDiscTooLarge as TooLarge, PassDiscUnreadable as Invalid};

/// The most clips one menu is drawn from.
pub const MAX_CLIPS: usize = 64;
/// The most of one Blu-ray clip that is fetched: its graphics are at its
/// start.
pub const MAX_CLIP_BYTES: u64 = 8 << 20;
/// The most clips the menu's reader looks for graphics in. Those of a disc's
/// episodes can be among them, so each may be longer than is fetched.
const SEARCHED_CLIPS: u64 = 16;
/// The most bytes of clips in a frame: every clip searched. A DVD's menu
/// files have the same room, all together.
pub const MAX_CLIPS_BYTES: u64 = SEARCHED_CLIPS * MAX_CLIP_BYTES;
/// The longest file of a Java menu that is brought. Discs have some of a few
/// megabytes; this only bounds what a broken or hostile disc may claim.
pub const MAX_JAVA_FILE_BYTES: u64 = 64 << 20;
/// The most bytes of a frame's Java menu files, all together, counted apart
/// from [`MAX_CLIPS_BYTES`].
pub const MAX_JAVA_BYTES: u64 = 256 << 20;
/// The most Java menu files in a frame, counted apart from [`MAX_CLIPS`].
pub const MAX_JAVA_FILES: usize = 8_192;
/// The longest list of a frame. An entry takes well under a kilobyte: its
/// path is at most [`scryer_transcode_command::MAX_DISC_PATH`] bytes.
const MAX_LIST_BYTES: usize = (MAX_CLIPS + MAX_JAVA_FILES) * 1024;
/// The largest frame: the clips, the Java menu's files, and their list.
pub const MAX_MENU_CLIPS_BYTES: u64 = MAX_CLIPS_BYTES + MAX_JAVA_BYTES + MAX_LIST_BYTES as u64 + 4;

/// One file of the frame: a clip, or a file of a Java menu.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClipEntry {
    /// Its path as the disc's navigation lists it.
    pub path: String,
    /// Its length on the disc.
    pub listed: u64,
    /// How much of its start the frame carries.
    pub length: u64,
    /// The BLAKE3 of those bytes.
    pub blake3: [u8; 32],
}

/// The files of a verified frame.
#[derive(Debug)]
pub struct MenuClips<'a> {
    clips: Vec<(ClipEntry, &'a [u8])>,
}

impl<'a> MenuClips<'a> {
    /// Each clip and each Java menu file ([`is_java_menu_file`]) with its
    /// bytes, in path order.
    pub fn iter(&self) -> impl Iterator<Item = (&ClipEntry, &'a [u8])> {
        self.clips.iter().map(|(entry, bytes)| (entry, *bytes))
    }
}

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

/// Whether `path` is a file a Blu-ray's Java menu is run from, compared
/// without case: `BDMV/index.bdmv`, `BDMV/MovieObject.bdmv`, `BDMV/BDJO/*`,
/// `BDMV/JAR/**`, `BDMV/PLAYLIST/*.mpls`, `BDMV/CLIPINF/*.clpi`,
/// `BDMV/AUXDATA/*`, `BDMV/META/**` and `CERTIFICATE/**`, and nothing in a
/// `BACKUP` folder.
pub fn is_java_menu_file(path: &str) -> bool {
    if !crate::navigation::valid_path(path) {
        return false;
    }
    let upper = path.to_ascii_uppercase();
    if upper.split('/').any(|part| part == "BACKUP") {
        return false;
    }
    let Some((top, rest)) = upper.split_once('/') else { return false };
    match (top, rest.split_once('/')) {
        ("CERTIFICATE", _) => true,
        ("BDMV", None) => matches!(rest, "INDEX.BDMV" | "MOVIEOBJECT.BDMV"),
        ("BDMV", Some(("JAR" | "META", _))) => true,
        ("BDMV", Some(("BDJO" | "AUXDATA", name))) => !name.contains('/'),
        ("BDMV", Some(("PLAYLIST", name))) => !name.contains('/') && name.ends_with(".MPLS"),
        ("BDMV", Some(("CLIPINF", name))) => !name.contains('/') && name.ends_with(".CLPI"),
        _ => false,
    }
}

/// Whether a frame has room for Java menu files of these lengths.
pub fn java_files_fit(lengths: impl IntoIterator<Item = u64>) -> bool {
    let (mut files, mut bytes) = (0_usize, 0_u64);
    lengths.into_iter().all(|length| {
        files = files.saturating_add(1);
        bytes = bytes.saturating_add(length);
        files <= MAX_JAVA_FILES && length <= MAX_JAVA_FILE_BYTES && bytes <= MAX_JAVA_BYTES
    })
}

/// How much of the start of the file at `path`, `listed` bytes long on the
/// disc, is fetched; `None` for one no menu is made from. The pages of a
/// DVD's menu lie anywhere in its file, so that comes whole or not at all,
/// and so does a file of a Java menu.
pub fn fetched_length(path: &str, listed: u64) -> Option<u64> {
    if is_dvd_menu(path) || is_java_menu_file(path) { Some(listed) } else { is_clip(path).then_some(listed.min(MAX_CLIP_BYTES)) }
}

/// The frame of `clips` and Java menu files: path, length on the disc, and
/// the bytes fetched.
/// Refused when it would not decode.
pub fn encode(clips: &[(String, u64, Vec<u8>)]) -> Result<Vec<u8>, PassEnd> {
    let mut sorted: Vec<&(String, u64, Vec<u8>)> = clips.iter().collect();
    sorted.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let entries: Vec<ClipEntry> = sorted
        .iter()
        .map(|(path, listed, bytes)| ClipEntry { path: path.clone(), listed: *listed, length: bytes.len() as u64, blake3: crate::blake3_digest(bytes) })
        .collect();
    check(&entries)?;
    let manifest = serde_json::to_vec(&entries).map_err(|_| Invalid)?;
    let header = u32::try_from(manifest.len()).map_err(|_| TooLarge)?;
    let size = sorted.iter().map(|(_, _, bytes)| bytes.len()).sum::<usize>() + 4 + manifest.len();
    if manifest.len() > MAX_LIST_BYTES || size as u64 > MAX_MENU_CLIPS_BYTES {
        return Err(TooLarge);
    }
    let mut frame = Vec::with_capacity(size);
    frame.extend_from_slice(&header.to_be_bytes());
    frame.extend_from_slice(&manifest);
    for (_, _, bytes) in sorted {
        frame.extend_from_slice(bytes);
    }
    Ok(frame)
}

fn check(entries: &[ClipEntry]) -> Result<(), PassEnd> {
    let (java, clips): (Vec<&ClipEntry>, Vec<&ClipEntry>) = entries.iter().partition(|e| is_java_menu_file(&e.path));
    let clip_bytes = clips.iter().fold(0_u64, |sum, e| sum.saturating_add(e.length));
    if clips.len() > MAX_CLIPS || clip_bytes > MAX_CLIPS_BYTES || !java_files_fit(java.iter().map(|e| e.length)) {
        return Err(TooLarge);
    }
    if entries.is_empty()
        || entries.iter().any(|e| e.listed > MAX_OUTPUT_BYTES || fetched_length(&e.path, e.listed) != Some(e.length))
        || entries.windows(2).any(|pair| pair[0].path >= pair[1].path)
    {
        return Err(Invalid);
    }
    let mut names = std::collections::HashSet::new();
    if entries.iter().all(|e| names.insert(e.path.to_ascii_uppercase())) { Ok(()) } else { Err(Invalid) }
}

/// Verify the framing, the manifest, each file's bounds and its digest
/// before any byte is given out.
pub fn decode(frame: &[u8]) -> Result<MenuClips<'_>, PassEnd> {
    if frame.len() as u64 > MAX_MENU_CLIPS_BYTES {
        return Err(TooLarge);
    }
    let (header, rest) = frame.split_first_chunk::<4>().ok_or(Invalid)?;
    let (manifest, mut payload) = rest.split_at_checked(u32::from_be_bytes(*header) as usize).ok_or(Invalid)?;
    // An entry takes well under this, so the array is bounded before it is
    // decoded.
    if manifest.len() > MAX_LIST_BYTES {
        return Err(TooLarge);
    }
    let entries: Vec<ClipEntry> = serde_json::from_slice(manifest).map_err(|_| Invalid)?;
    check(&entries)?;
    let mut clips = Vec::with_capacity(entries.len());
    for entry in entries {
        let (bytes, remaining) = payload.split_at_checked(usize::try_from(entry.length).map_err(|_| TooLarge)?).ok_or(Invalid)?;
        if crate::blake3_digest(bytes) != entry.blake3 {
            return Err(Invalid);
        }
        clips.push((entry, bytes));
        payload = remaining;
    }
    if payload.is_empty() { Ok(MenuClips { clips }) } else { Err(Invalid) }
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
    /// The library could not open the disc.
    OpenFailed,
    /// It did not finish in time and was stopped.
    TimedOut,
    /// The menu could not be followed to its clips, or one it names is not
    /// on the disc.
    ClipNotFound,
    /// The library could not decrypt a clip.
    DecryptFailed,
    /// A DVD's menu file is scrambled and lies too far into the disc to be
    /// decrypted ahead of the read, or was still scrambled after it.
    Scrambled,
    /// The drive could not read a clip or the disc's file system.
    DiscUnreadable,
    /// The clips are larger than a fetch may bring.
    TooLarge,
    /// The disc's navigation names no menu clip, and it has no Java menu.
    NoMenu,
    /// Something else is using the drive.
    DriveBusy,
    /// The helper process that fetches them did not start or ended early.
    HelperFailed,
    /// The disc's Java menu files are more, or larger, than a frame has room
    /// for ([`java_files_fit`]).
    JavaTooLarge,
    /// The drive could not read one of the disc's Java menu files.
    JavaUnreadable,
}

impl MenuClipsFault {
    /// Every fault this build knows.
    pub const ALL: &[Self] = &[
        Self::NoRegistration,
        Self::NotSupported,
        Self::LibraryMissing,
        Self::OpenFailed,
        Self::TimedOut,
        Self::ClipNotFound,
        Self::DecryptFailed,
        Self::Scrambled,
        Self::DiscUnreadable,
        Self::TooLarge,
        Self::NoMenu,
        Self::DriveBusy,
        Self::HelperFailed,
        Self::JavaTooLarge,
        Self::JavaUnreadable,
    ];

    /// The stable code, as it travels on the wire.
    pub fn code(self) -> &'static str {
        match self {
            Self::NoRegistration => "MENU_CLIPS_NO_REGISTRATION",
            Self::NotSupported => "MENU_CLIPS_NOT_SUPPORTED",
            Self::LibraryMissing => "MENU_CLIPS_LIBRARY_MISSING",
            Self::OpenFailed => "MENU_CLIPS_OPEN_FAILED",
            Self::TimedOut => "MENU_CLIPS_TIMED_OUT",
            Self::ClipNotFound => "MENU_CLIPS_CLIP_NOT_FOUND",
            Self::DecryptFailed => "MENU_CLIPS_DECRYPT_FAILED",
            Self::Scrambled => "MENU_CLIPS_SCRAMBLED",
            Self::DiscUnreadable => "MENU_CLIPS_DISC_UNREADABLE",
            Self::TooLarge => "MENU_CLIPS_TOO_LARGE",
            Self::NoMenu => "MENU_CLIPS_NO_MENU",
            Self::DriveBusy => "MENU_CLIPS_DRIVE_BUSY",
            Self::HelperFailed => "MENU_CLIPS_HELPER_FAILED",
            Self::JavaTooLarge => "MENU_CLIPS_JAVA_TOO_LARGE",
            Self::JavaUnreadable => "MENU_CLIPS_JAVA_UNREADABLE",
        }
    }

    /// The fault a wire code names; `None` for one this build does not know.
    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|f| f.code() == code)
    }

    /// Whether it kept only the Java menu's files from coming, so that a
    /// pass whose menu has clips is still done and reports it beside them.
    pub fn leaves_clips(self) -> bool {
        match self {
            Self::JavaTooLarge | Self::JavaUnreadable => true,
            Self::NoRegistration
            | Self::NotSupported
            | Self::LibraryMissing
            | Self::OpenFailed
            | Self::TimedOut
            | Self::ClipNotFound
            | Self::DecryptFailed
            | Self::Scrambled
            | Self::DiscUnreadable
            | Self::TooLarge
            | Self::NoMenu
            | Self::DriveBusy
            | Self::HelperFailed => false,
        }
    }

    /// How a pass that brought nothing because of it ends.
    pub fn end(self) -> PassEnd {
        match self {
            Self::NoRegistration => PassEnd::PassReaderRegistrationRequired,
            Self::NotSupported | Self::LibraryMissing => PassEnd::PassReaderUnavailable,
            Self::OpenFailed => PassEnd::PassReaderCannotOpen,
            Self::TooLarge | Self::JavaTooLarge => PassEnd::PassDiscTooLarge,
            Self::ClipNotFound | Self::DiscUnreadable | Self::JavaUnreadable => PassEnd::PassDiscUnreadable,
            Self::NoMenu | Self::DriveBusy => PassEnd::PassRefused,
            Self::TimedOut | Self::DecryptFailed | Self::Scrambled | Self::HelperFailed => PassEnd::PassReaderFailed,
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

    /// Whether a pass that is done may report it: what it did bring is good.
    /// A newer worker may leave out what this build does not know.
    pub fn leaves_clips(&self) -> bool {
        match self {
            Self::Known(fault) => fault.leaves_clips(),
            Self::Unknown(_) => true,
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

    fn clip(name: &str, bytes: &[u8]) -> (String, u64, Vec<u8>) {
        (format!("BDMV/STREAM/{name}"), bytes.len() as u64, bytes.to_vec())
    }

    #[test]
    fn a_frame_gives_back_its_clips_in_path_order() {
        let frame = encode(&[clip("00020.m2ts", b"second"), clip("00003.M2TS", b"first")]).unwrap();
        let clips = decode(&frame).unwrap();
        let seen: Vec<_> = clips.iter().map(|(e, b)| (e.path.as_str(), e.listed, b)).collect();
        assert_eq!(seen, [("BDMV/STREAM/00003.M2TS", 5, &b"first"[..]), ("BDMV/STREAM/00020.m2ts", 6, b"second")]);
    }

    #[test]
    fn a_long_clip_is_its_start_and_says_its_length_on_the_disc() {
        let start = vec![7u8; MAX_CLIP_BYTES as usize];
        let long = ("BDMV/STREAM/00001.m2ts".to_owned(), MAX_CLIP_BYTES + 6144, start.clone());
        let frame = encode(std::slice::from_ref(&long)).unwrap();
        let clips = decode(&frame).unwrap();
        let (entry, bytes) = clips.iter().next().unwrap();
        assert_eq!((entry.listed, entry.length, bytes.len()), (MAX_CLIP_BYTES + 6144, MAX_CLIP_BYTES, start.len()));
        // Any other cut is refused.
        assert_eq!(encode(&[(long.0, long.1, vec![7; 6144])]), Err(Invalid));
    }

    #[test]
    fn a_frame_that_is_not_what_was_sent_is_refused() {
        let good = encode(&[clip("00001.m2ts", b"clip")]).unwrap();
        for cut in 0..good.len() {
            assert!(decode(&good[..cut]).is_err(), "cut at {cut}");
        }
        for at in 0..good.len() {
            let mut bad = good.clone();
            bad[at] ^= 0x20;
            // The one change a frame may survive is the letter case of a path.
            if let Ok(clips) = decode(&bad) {
                let (entry, bytes) = clips.iter().next().unwrap();
                assert!(entry.path.eq_ignore_ascii_case("BDMV/STREAM/00001.m2ts") && bytes == b"clip", "byte {at}");
            }
        }
        let mut longer = good.clone();
        longer.push(0);
        assert_eq!(decode(&longer).err(), Some(Invalid));
        // A length far past the frame is not believed.
        assert_eq!(decode(&u32::MAX.to_be_bytes()).err(), Some(Invalid));
    }

    /// A DVD's menu files, and none of its titles', come whole at any size
    /// the frame has room for.
    #[test]
    fn a_dvds_menu_files_come_whole() {
        let long = MAX_CLIP_BYTES + 2048;
        let of = |path: &str, listed: u64, sent: u64| encode(&[(path.to_owned(), listed, vec![1; sent as usize])]).map(|_| ());
        for path in ["VIDEO_TS/VIDEO_TS.VOB", "VIDEO_TS/VTS_01_0.VOB", "video_ts/vts_99_0.vob"] {
            assert_eq!(of(path, long, long), Ok(()), "{path}");
            assert_eq!(of(path, long, MAX_CLIP_BYTES), Err(Invalid), "{path} cut");
        }
        for path in
            ["VIDEO_TS/VTS_01_1.VOB", "VIDEO_TS/VTS_1_0.VOB", "VIDEO_TS/VTS_0a_0.VOB", "VIDEO_TS/VIDEO_TS.IFO", "VTS_01_0.VOB", "VIDEO_TS/a/VTS_01_0.VOB"]
        {
            assert_eq!(of(path, 1, 1), Err(Invalid), "{path}");
        }
        let much = MAX_CLIPS_BYTES + 1;
        assert_eq!(of("VIDEO_TS/VTS_01_0.VOB", much, much), Err(TooLarge));
    }

    #[test]
    fn only_stream_files_each_once_and_not_too_many() {
        for path in ["BDMV/STREAM/00001.clpi", "BDMV/STREAM/SSIF/00001.ssif", "../BDMV/STREAM/00001.m2ts", "VIDEO_TS/VTS_01_1.VOB", "BDMV/STREAM/a/b.m2ts"] {
            assert_eq!(encode(&[(path.to_owned(), 1, vec![1])]), Err(Invalid), "{path}");
        }
        assert_eq!(encode(&[clip("a.m2ts", b"1"), clip("A.M2TS", b"1")]), Err(Invalid));
        assert_eq!(encode(&[]), Err(Invalid));
        let many: Vec<_> = (0..=MAX_CLIPS).map(|i| clip(&format!("{i:05}.m2ts"), b"1")).collect();
        assert_eq!(encode(&many), Err(TooLarge));
    }

    #[test]
    fn a_java_menu_file_is_one_of_those_the_program_runs_from() {
        for path in [
            "BDMV/index.bdmv",
            "BDMV/INDEX.BDMV",
            "bdmv/movieobject.bdmv",
            "BDMV/BDJO/00000.bdjo",
            "BDMV/JAR/00000.jar",
            "BDMV/JAR/00000/deep/x.png",
            "BDMV/PLAYLIST/00001.mpls",
            "BDMV/CLIPINF/00001.CLPI",
            "BDMV/AUXDATA/sound.bdmv",
            "BDMV/META/DL/bdmt_eng.xml",
            "CERTIFICATE/id.bdmv",
            "CERTIFICATE/a/b.crt",
        ] {
            assert!(is_java_menu_file(path), "{path}");
        }
        for path in [
            "BDMV/STREAM/00001.m2ts",
            "BDMV/other.bdmv",
            "BDMV/JAR",
            "BDMV/BDJO/a/00000.bdjo",
            "BDMV/AUXDATA/a/b.otf",
            "BDMV/PLAYLIST/00001.txt",
            "BDMV/PLAYLIST/a/00001.mpls",
            "BDMV/CLIPINF/00001.mpls",
            "BDMV/BACKUP/index.bdmv",
            "BDMV/BACKUP/BDJO/00000.bdjo",
            "CERTIFICATE/BACKUP/id.bdmv",
            "CERTIFICATE/backup/id.bdmv",
            "CERTIFICATE",
            "ANY!/x",
            "AACS/Unit_Key_RO.inf",
            "/BDMV/index.bdmv",
            "BDMV/JAR/../STREAM/00001.m2ts",
            "BDMV/JAR//x.png",
            "VIDEO_TS/VIDEO_TS.IFO",
        ] {
            assert!(!is_java_menu_file(path), "{path}");
        }
    }

    #[test]
    fn java_menu_files_ride_whole_beside_the_clips_or_alone() {
        let java = |path: &str, bytes: &[u8]| (path.to_owned(), bytes.len() as u64, bytes.to_vec());
        let files = [java("BDMV/JAR/00000.jar", b"program"), java("BDMV/BDJO/00000.bdjo", b""), clip("00001.m2ts", b"clip")];
        let frame = encode(&files).unwrap();
        let seen: Vec<_> = decode(&frame).unwrap().iter().map(|(e, b)| (e.path.clone(), e.listed, b.to_vec())).collect();
        assert_eq!(seen, [files[1].clone(), files[0].clone(), files[2].clone()]);
        let alone = encode(&files[..2]).unwrap();
        assert_eq!(decode(&alone).unwrap().iter().count(), 2);
        // Never cut.
        assert_eq!(encode(&[("BDMV/JAR/00000.jar".into(), MAX_CLIP_BYTES + 1, vec![0; MAX_CLIP_BYTES as usize])]), Err(Invalid));
    }

    #[test]
    fn java_menu_files_have_bounds_of_their_own() {
        assert!(java_files_fit([MAX_JAVA_FILE_BYTES; 4]));
        assert!(!java_files_fit([MAX_JAVA_FILE_BYTES + 1]));
        assert!(!java_files_fit([MAX_JAVA_FILE_BYTES, MAX_JAVA_FILE_BYTES, MAX_JAVA_FILE_BYTES, MAX_JAVA_FILE_BYTES, 1]));
        assert!(!java_files_fit([u64::MAX, u64::MAX]));
        // As many as may come, at their longest paths, beside every clip.
        let long = "x".repeat(scryer_transcode_command::MAX_DISC_PATH - "BDMV/JAR/00000/".len());
        let mut files: Vec<_> = (0..MAX_JAVA_FILES).map(|n| (format!("BDMV/JAR/{n:05}/{long}"), 1, vec![1])).collect();
        files.extend((0..MAX_CLIPS).map(|n| clip(&format!("{n:05}.m2ts"), b"1")));
        let frame = encode(&files).unwrap();
        assert_eq!(decode(&frame).unwrap().iter().count(), MAX_JAVA_FILES + MAX_CLIPS);
        files.push(("BDMV/index.bdmv".into(), 1, vec![1]));
        assert_eq!(encode(&files), Err(TooLarge));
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
