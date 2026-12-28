//! What kind of disc is in a drive, from its file tree: the names at its top
//! and the first bytes of a Blu-ray's index. No title data is read and no
//! command is sent to the drive. Each backend looks once per inserted disc
//! and keeps the answer; what cannot be looked at gives none.
//!
//! The names are the disc's own and are only compared, never followed out of
//! it or shown.
use std::io;

use scryer_transcode_link::checkin::DiscKind;

/// The two files that say a disc has a DVD's video: the disc's own
/// information and its copy.
const DVD_INFORMATION: [&str; 2] = ["VIDEO_TS.IFO", "VIDEO_TS.BUP"];

/// How a Blu-ray's index starts, with the version of the format.
type IndexStart = [u8; 8];
const UHD_INDEX: IndexStart = *b"INDX0300";

/// The kind of a disc whose Blu-ray index starts so; none when it is no index.
fn of_index(start: IndexStart) -> Option<DiscKind> {
    if start == UHD_INDEX {
        return Some(DiscKind::UhdBlurayVideo);
    }
    start.starts_with(b"INDX").then_some(DiscKind::BlurayVideo)
}

/// The first bytes `read` gives, which may take several reads.
fn index_start(mut read: impl FnMut(usize, &mut [u8]) -> io::Result<usize>) -> Option<IndexStart> {
    let mut start = IndexStart::default();
    let mut filled = 0;
    while let Some(rest) = start.get_mut(filled..).filter(|rest| !rest.is_empty()) {
        match read(filled, rest) {
            Ok(0) => return None,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    Some(start)
}

/// The kind of the disc `reader` has the file tree of.
#[cfg(any(target_os = "linux", all(test, unix)))]
pub(crate) fn of_reader<R: io::Read + io::Seek>(disc: &mut mediaprobe::DiscReader<R>) -> Option<DiscKind> {
    // The reader lists every name in upper case.
    const INDEX: &str = "BDMV/INDEX.BDMV";
    let (mut bluray, mut dvd) = (false, false);
    for (path, _) in disc.files() {
        bluray |= path == INDEX;
        dvd |= path.strip_prefix("VIDEO_TS/").is_some_and(|name| DVD_INFORMATION.contains(&name));
    }
    if bluray {
        return of_index(index_start(|at, rest| disc.read_at(INDEX, at as u64, rest))?);
    }
    Some(if dvd { DiscKind::DvdVideo } else { DiscKind::Other })
}

pub(crate) use mounted::look;

#[cfg_attr(not(any(target_os = "macos", windows, test, feature = "optical-fake")), allow(dead_code, reason = "only reached where the system mounts the disc"))]
mod mounted {
    use std::ffi::OsStr;
    use std::fs::{self, DirEntry, File};
    use std::io::{self, Read};
    use std::path::{Path, PathBuf};

    use scryer_transcode_link::checkin::{DiscFormat, DiscKind};

    use super::{DVD_INFORMATION, index_start, of_index};

    /// The most names of one folder looked at. A video disc has a handful.
    const MAX_NAMES: usize = 4096;

    /// What one look at a mounted disc's top told.
    #[derive(Debug, Default, PartialEq, Eq)]
    pub(crate) struct Look {
        /// By its folders, for a platform with no facts of the media.
        pub(crate) formats: Vec<DiscFormat>,
        pub(crate) kind: Option<DiscKind>,
    }

    fn is(name: &OsStr, wanted: &str) -> bool {
        name.eq_ignore_ascii_case(wanted)
    }

    /// Give `each` the entries of `folder`. Whether that was all of them.
    fn entries(folder: &Path, mut each: impl FnMut(&DirEntry)) -> io::Result<bool> {
        for (n, entry) in fs::read_dir(folder)?.enumerate() {
            if n == MAX_NAMES {
                return Ok(false);
            }
            each(&entry?);
        }
        Ok(true)
    }

    /// The file of `folder` that goes by one of `names`, if it has one.
    fn file_named(folder: &Path, names: &[&str]) -> io::Result<Option<PathBuf>> {
        let mut found = None;
        entries(folder, |entry| {
            if names.iter().any(|name| is(&entry.file_name(), name)) && entry.file_type().is_ok_and(|kind| kind.is_file()) {
                found = Some(entry.path());
            }
        })?;
        Ok(found)
    }

    /// Look at the disc mounted at `root`: its top folder, and in it one
    /// more folder of a video disc.
    pub(crate) fn look(root: &Path) -> Look {
        let (mut bluray, mut dvd) = (None, None);
        let (mut names, mut tracks, mut contents) = (0_usize, 0_usize, false);
        let all = entries(root, |entry| {
            let name = entry.file_name();
            names += 1;
            // macOS shows an audio CD as a folder with its table of
            // contents, Windows as one of nothing but its tracks.
            contents |= is(&name, ".TOC.plist");
            tracks += usize::from(Path::new(&name).extension().is_some_and(|extension| is(extension, "cda")));
            let folder = if is(&name, "BDMV") {
                &mut bluray
            } else if is(&name, "VIDEO_TS") {
                &mut dvd
            } else {
                return;
            };
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                *folder = Some(entry.path());
            }
        });
        let mut formats = Vec::new();
        formats.extend(bluray.is_some().then_some(DiscFormat::BluRay));
        formats.extend(dvd.is_some().then_some(DiscFormat::Dvd));
        let kind = || -> io::Result<Option<DiscKind>> {
            let all = all?;
            if let Some(index) = bluray.map(|folder| file_named(&folder, &["index.bdmv"])).transpose()?.flatten() {
                let mut index = File::open(index)?;
                return Ok(index_start(|_, rest| index.read(rest)).and_then(of_index));
            }
            if dvd.map(|folder| file_named(&folder, &DVD_INFORMATION)).transpose()?.flatten().is_some() {
                return Ok(Some(DiscKind::DvdVideo));
            }
            if contents || (all && names > 0 && tracks == names) {
                return Ok(Some(DiscKind::AudioCd));
            }
            Ok(all.then_some(DiscKind::Other))
        };
        Look { formats, kind: kind().ok().flatten() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Files = &'static [(&'static str, &'static [u8])];

    /// The kinds a look at the mounted disc and one at its device agree on.
    const DISCS: &[(&str, Files, Option<DiscKind>)] = &[
        ("blu-ray", &[("BDMV/index.bdmv", b"INDX0200 and more"), ("BDMV/STREAM/00001.m2ts", b"clip")], Some(DiscKind::BlurayVideo)),
        ("uhd", &[("BDMV/index.bdmv", b"INDX0300")], Some(DiscKind::UhdBlurayVideo)),
        ("both", &[("BDMV/index.bdmv", b"INDX0300"), ("VIDEO_TS/VIDEO_TS.IFO", b"ifo")], Some(DiscKind::UhdBlurayVideo)),
        ("dvd", &[("VIDEO_TS/VIDEO_TS.IFO", b"ifo")], Some(DiscKind::DvdVideo)),
        ("dvd-copy", &[("VIDEO_TS/VIDEO_TS.BUP", b"ifo")], Some(DiscKind::DvdVideo)),
        ("data", &[("notes/VIDEO_TS.IFO", b"ifo"), ("backup.tar", b"tar")], Some(DiscKind::Other)),
        ("no-information", &[("VIDEO_TS/README.TXT", b"text")], Some(DiscKind::Other)),
        ("no-index", &[("BDMV/index.bdmv", b"other bytes")], None),
        ("short-index", &[("BDMV/index.bdmv", b"INDX")], None),
    ];

    fn on_disk(name: &str, files: Files) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("scryer-txc-kind-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        for (path, bytes) in files {
            std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            std::fs::write(root.join(path), bytes).unwrap();
        }
        root
    }

    #[test]
    fn a_mounted_discs_kind_is_told_by_what_is_on_it() {
        let audio: [(&str, Files); 2] =
            [("audio-macos", &[(".TOC.plist", b"toc"), ("1 Track.aiff", b"")]), ("audio-windows", &[("Track01.cda", b""), ("Track02.cda", b"")])];
        let audio = audio.into_iter().map(|(name, files)| (name, files, Some(DiscKind::AudioCd)));
        let some_tracks: (&str, Files, _) = ("some-tracks", &[("Track01.cda", b""), ("notes.txt", b"")], Some(DiscKind::Other));
        for (name, files, kind) in DISCS.iter().cloned().chain(audio).chain([some_tracks]) {
            let root = on_disk(name, files);
            assert_eq!(look(&root).kind, kind, "{name}");
            std::fs::remove_dir_all(root).unwrap();
        }
        let gone = std::env::temp_dir().join(format!("scryer-txc-kind-gone-{}", std::process::id()));
        assert_eq!(look(&gone).kind, None);
    }

    #[cfg(unix)]
    #[test]
    fn a_discs_kind_is_told_the_same_from_its_device() {
        for (name, files, kind) in DISCS {
            let files: Vec<_> = files.iter().map(|(path, bytes)| (*path, bytes.to_vec())).collect();
            let mut disc = mediaprobe::DiscReader::open(io::Cursor::new(crate::iso_fixture::iso(&files)), 0).unwrap();
            assert_eq!(of_reader(&mut disc), *kind, "{name}");
        }
    }
}
