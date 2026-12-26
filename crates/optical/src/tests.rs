use super::*;
use crate::navigation::{NavEntry, decode};
use scryer_transcode_link::api::MAX_NAVIGATION_BYTES;
use scryer_transcode_link::checkin::DriveState;
use scryer_transcode_link::navigation_fault::{IoFault, IoFaultKind};
use std::cell::Cell;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("optical-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn tray(&self) -> PathBuf {
        self.0.join("tray")
    }

    fn insert(&self, bytes: &[u8]) {
        let staging = self.0.join("disc");
        fs::create_dir_all(staging.join("BDMV")).unwrap();
        fs::write(staging.join("BDMV/index.bdmv"), bytes).unwrap();
        fs::rename(staging, self.tray()).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn source(inv: &Inventory) -> DriveSource {
    let drive = inv.checkin().drives.pop().unwrap();
    DriveSource { drive: drive.id, generation: drive.generation, fingerprint: None }
}

#[test]
fn insertion_watch_busy_swap_and_eject_preserve_both_media() {
    let fixture = Fixture::new();
    let inv = Inventory::fake(fixture.tray(), None);
    let mut changes = inv.watch();
    assert_eq!(inv.checkin().drives[0].state, DriveState::Empty);
    assert!(!changes.has_changed().unwrap());
    fixture.insert(b"first");
    let old = source(&inv);
    assert!(changes.has_changed().unwrap());
    changes.borrow_and_update();
    assert_eq!(inv.checkin().drives[0].state, DriveState::Ready);
    assert!(!changes.has_changed().unwrap());

    let switched = Cell::new(false);
    let result = inv.navigation(&old, || {
        if inv.checkin().drives[0].state == DriveState::Reading && !switched.replace(true) {
            assert_eq!(inv.eject(&old.drive, old.generation), Err(EjectRefusal::DriveBusy));
            // A second view of a disc being read is a read like any other.
            assert_eq!(decode(&inv.navigation(&old, || false).unwrap()).unwrap().contents(0), Some(b"first".as_slice()));
            assert_eq!(inv.checkin().drives[0].state, DriveState::Reading);
            fs::rename(fixture.tray(), fixture.0.join("first")).unwrap();
            fixture.insert(b"second");
        }
        false
    });
    assert_eq!(result, Err(Unread::new(PassEnd::PassDiscChanged, Fault::OtherDisc)));
    let new = source(&inv);
    assert_ne!(old.generation, new.generation);
    assert_eq!(inv.navigation(&old, || false).map_err(|unread| unread.end), Err(PassEnd::PassDiscChanged));
    assert_eq!(inv.eject(&old.drive, old.generation), Err(EjectRefusal::DiscChanged));
    inv.eject(&new.drive, new.generation).unwrap();
    assert_eq!(inv.checkin().drives[0].state, DriveState::Empty);
    assert_eq!(inv.navigation(&new, || false).map_err(|unread| unread.end), Err(PassEnd::PassDiscRemoved));
    assert_eq!(fs::read(fixture.0.join("first/BDMV/index.bdmv")).unwrap(), b"first");
    assert_eq!(fs::read(fixture.tray().join("BDMV/index.bdmv")).unwrap(), b"second");
}

#[test]
fn sorted_manifest_keeps_navigation_and_omits_stream_bytes() {
    let fixture = Fixture::new();
    fixture.insert(b"index");
    for (path, bytes) in [
        ("BDMV/MovieObject.bdmv", "objects"),
        ("BDMV/PLAYLIST/01.mpls", "playlist"),
        ("BDMV/CLIPINF/01.clpi", "clip"),
        ("BDMV/META/DL/item.xml", "metadata"),
        ("BDMV/STREAM/01.m2ts", "stream"),
        ("BDMV/BDJO/01.bdjo", "java"),
        ("BDMV/BACKUP/index.bdmv", "backup"),
        ("other", "other"),
    ] {
        let path = fixture.tray().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
    let inv = Inventory::fake(fixture.tray(), None);
    let mut disc = source(&inv);
    let mut frame = inv.navigation(&disc, || false).unwrap();
    let nav = decode(&frame).unwrap();
    assert_eq!(nav.entries.len(), 7);
    assert_eq!(nav.entries[0].path, "BDMV/BDJO/01.bdjo");
    assert_eq!(nav.entries[0].length, 4);
    assert_eq!(nav.contents(0), None);
    assert_eq!(nav.contents(1).unwrap(), b"clip");
    assert_eq!(nav.contents(2).unwrap(), b"metadata");
    assert_eq!(nav.contents(3).unwrap(), b"objects");
    assert_eq!(nav.contents(4).unwrap(), b"playlist");
    assert_eq!(nav.entries[5].length, 6);
    assert_eq!(nav.contents(5), None);
    assert_eq!(nav.contents(6).unwrap(), b"index");
    disc.fingerprint = Some(nav.fingerprint);
    assert_eq!(inv.navigation(&disc, || false).unwrap(), frame);
    fs::write(fixture.tray().join("BDMV/index.bdmv"), b"other").unwrap();
    assert_eq!(inv.navigation(&disc, || false).map_err(|unread| unread.end), Err(PassEnd::PassDiscChanged));
    *frame.last_mut().unwrap() ^= 1;
    assert!(decode(&frame).is_err());
}

#[test]
fn dvd_cancellation_releases_the_drive_and_only_information_files_travel() {
    let fixture = Fixture::new();
    let dvd = fixture.tray().join("VIDEO_TS");
    fs::create_dir_all(&dvd).unwrap();
    fs::write(dvd.join("VIDEO_TS.IFO"), b"ifo").unwrap();
    fs::write(dvd.join("VIDEO_TS.BUP"), b"backup").unwrap();
    fs::write(dvd.join("VIDEO_TS.VOB"), b"movie").unwrap();
    let inv = Inventory::fake(fixture.tray(), None);
    let disc = source(&inv);
    assert_eq!(inv.navigation(&disc, || inv.checkin().drives[0].state == DriveState::Reading).map_err(|unread| unread.end), Err(PassEnd::PassCancelled));
    assert_eq!(inv.checkin().drives[0].state, DriveState::Ready);
    let frame = inv.navigation(&disc, || false).unwrap();
    let nav = decode(&frame).unwrap();
    assert_eq!(nav.contents(0).unwrap(), b"backup");
    assert_eq!(nav.contents(1).unwrap(), b"ifo");
    assert_eq!(nav.entries[2].length, 5);
    assert_eq!(nav.contents(2), None);
    fs::rename(fixture.tray(), fixture.0.join("removed")).unwrap();
    assert_eq!(inv.navigation(&disc, || false).map_err(|unread| unread.end), Err(PassEnd::PassDiscRemoved));
}

fn frame(entries: &[NavEntry]) -> Vec<u8> {
    let json = serde_json::to_vec(entries).unwrap();
    let mut frame = (json.len() as u32).to_be_bytes().to_vec();
    frame.extend(json);
    frame
}

#[test]
fn malformed_paths_missing_digests_duplicates_and_trailing_bytes_are_rejected() {
    let entry = |path: &str| NavEntry { path: path.into(), length: 1, blake3: None, unread: None };
    for path in ["BDMV/STREAM/../a", "BDMV/STREAM/a\\b", "BDMV/STREAM/", "/BDMV/STREAM/a", "BDMV/index.bdmv", "VIDEO_TS/file:ads", "unknown"] {
        assert!(decode(&frame(&[entry(path)])).is_err());
    }
    let a = entry("BDMV/STREAM/A");
    let b = entry("BDMV/STREAM/B");
    assert!(decode(&frame(&[b, a.clone()])).is_err());
    assert!(decode(&frame(&[a.clone(), entry("BDMV/STREAM/a")])).is_err());
    let mut trailing = frame(&[a]);
    trailing.push(0);
    assert!(decode(&trailing).is_err());
    assert!(decode(&u32::MAX.to_be_bytes()).is_err());
    assert!(decode(&[]).is_err());
}

#[cfg(unix)]
#[test]
fn fake_volume_refuses_symlinks_and_preserves_their_target() {
    let fixture = Fixture::new();
    fixture.insert(b"index");
    let neighbor = fixture.0.join("neighbor");
    fs::write(&neighbor, b"unrelated").unwrap();
    std::os::unix::fs::symlink(&neighbor, fixture.tray().join("BDMV/MovieObject.bdmv")).unwrap();
    let inv = Inventory::fake(fixture.tray(), None);
    assert_eq!(inv.navigation(&source(&inv), || false).map_err(|unread| unread.end), Err(PassEnd::PassDiscUnreadable));
    assert_eq!(fs::read(neighbor).unwrap(), b"unrelated");
}

/// Files in memory: each path, the length listed for it, and its contents
/// or the error a read of it gives.
struct Listed(Vec<InMemory>);

type InMemory = (&'static str, u64, Result<&'static [u8], i32>);

struct Fails(i32);

impl Read for Fails {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::from_raw_os_error(self.0))
    }
}

impl DiscFolder for Listed {
    fn list(&self, _: &dyn Fn() -> bool) -> Result<Vec<DiscFile>, Unread> {
        Ok(self.0.iter().map(|(path, length, _)| DiscFile { path: (*path).into(), length: *length }).collect())
    }
    fn read(&self, path: &str) -> Result<Box<dyn Read>, Unread> {
        let (_, _, contents) = self.0.iter().find(|(p, ..)| *p == path).unwrap();
        Ok(match *contents {
            Ok(bytes) => Box::new(bytes),
            Err(code) => Box::new(Fails(code)),
        })
    }
}

/// Each way a listed file can fail, with the end it always had.
#[test]
fn a_navigation_read_says_which_file_failed_and_how() {
    use PassEnd::{PassDiscChanged, PassDiscTooLarge, PassDiscUnreadable};
    use scryer_transcode_link::api::MAX_OUTPUT_BYTES;
    const IFO: &str = "VIDEO_TS/VIDEO_TS.IFO";
    const VOB: &str = "VIDEO_TS/VTS_01_1.VOB";
    // EIO on Unix; the number is what is told on every platform.
    const CODE: i32 = 5;
    let io = unread::io_fault(&std::io::Error::from_raw_os_error(CODE));
    assert_eq!(io.code, Some(CODE));
    let at = |kind, path: &str, length| NavigationFault { length: Some(length), ..NavigationFault::new(kind) }.naming(path);
    let cases: [(Vec<InMemory>, PassEnd, NavigationFault); 8] = [
        (vec![], PassDiscUnreadable, NavigationFault::new(Fault::NoFiles)),
        (vec![(IFO, 3, Err(CODE))], PassDiscUnreadable, NavigationFault { offset: Some(0), io: Some(io), ..at(Fault::FileNotRead, IFO, 3) }),
        (vec![(IFO, 9, Ok(b"ifo"))], PassDiscUnreadable, NavigationFault { offset: Some(0), ..at(Fault::FileCutShort, IFO, 9) }),
        (vec![(IFO, 2, Ok(b"ifo"))], PassDiscChanged, at(Fault::FileLongerThanListed, IFO, 2)),
        (vec![(IFO, 3, Ok(b"ifo")), ("VIDEO_TS/video_ts.ifo", 3, Ok(b"ifo"))], PassDiscUnreadable, at(Fault::NameRepeated, "VIDEO_TS/video_ts.ifo", 3)),
        (vec![(IFO, 3, Ok(b"ifo")), (VOB, MAX_OUTPUT_BYTES + 1, Err(CODE))], PassDiscUnreadable, at(Fault::FileTooLong, VOB, MAX_OUTPUT_BYTES + 1)),
        (vec![(IFO, MAX_NAVIGATION_BYTES, Err(CODE))], PassDiscTooLarge, at(Fault::NavigationTooLarge, IFO, MAX_NAVIGATION_BYTES)),
        (vec![("other", 1, Err(CODE))], PassDiscUnreadable, at(Fault::FileNotNavigation, "other", 1)),
    ];
    for (files, end, fault) in cases {
        assert_eq!(navigation::encode(&Listed(files), None, &|| false), Err(Unread { end, fault: Some(fault) }));
    }
    let good = || Listed(vec![(IFO, 3, Ok(b"ifo")), (VOB, 9, Err(CODE))]);
    let other = navigation::encode(&good(), Some([0; 32]), &|| false);
    assert_eq!(other, Err(Unread::new(PassDiscChanged, Fault::FingerprintDiffers)));
    // Read whole, each file with contents is noted once; a VOB never is.
    let noted = std::cell::RefCell::new(Vec::new());
    let frame = navigation::encode_noting(&good(), None, &|| false, &|file| noted.borrow_mut().push(format!("{file:?}"))).unwrap();
    assert_eq!(noted.into_inner(), [format!("{:?}", Noted::Read { path: IFO, length: 3 })]);
    assert_eq!(navigation::encode(&good(), None, &|| false).unwrap(), frame);
}

/// STG_E_CSS_SCRAMBLED_SECTOR, as Windows gives it for a file it will not
/// open.
pub(crate) const SCRAMBLED: i32 = -2147286263;

/// A disc in memory of which the system does not open the files `refused`,
/// with the error Windows gives for a scrambled sector.
pub(crate) struct Protected {
    pub files: Vec<(&'static str, Vec<u8>)>,
    pub refused: Vec<&'static str>,
}

/// The fault of a file of [`Protected`] listed with `length` bytes.
fn scrambled(path: &str, length: Option<u64>) -> NavigationFault {
    let io = Some(IoFault { kind: IoFaultKind::CopyProtected, code: Some(SCRAMBLED) });
    NavigationFault { io, length, ..NavigationFault::new(Fault::FileNotOpened) }.naming(path)
}

impl DiscFolder for Protected {
    fn list(&self, _: &dyn Fn() -> bool) -> Result<Vec<DiscFile>, Unread> {
        Ok(self.files.iter().map(|(path, bytes)| DiscFile { path: (*path).into(), length: bytes.len() as u64 }).collect())
    }
    fn read(&self, path: &str) -> Result<Box<dyn Read>, Unread> {
        if self.refused.contains(&path) {
            assert_eq!(unread::windows_kind(SCRAMBLED), Some(IoFaultKind::CopyProtected));
            return Err(Unread { end: PassEnd::PassDiscUnreadable, fault: Some(scrambled(path, None)) });
        }
        let (_, bytes) = self.files.iter().find(|(p, _)| *p == path).unwrap();
        Ok(Box::new(std::io::Cursor::new(bytes.clone())))
    }
}

const DVD: [&str; 5] = ["VIDEO_TS/VIDEO_TS.BUP", "VIDEO_TS/VIDEO_TS.IFO", "VIDEO_TS/VTS_01_0.BUP", "VIDEO_TS/VTS_01_0.IFO", "VIDEO_TS/VTS_01_1.VOB"];

/// A DVD whose twins are the same, and which does not open `refused`.
fn protected(refused: &[&'static str]) -> Protected {
    let contents = [&b"disc"[..], b"disc", b"title set", b"title set", b"movie"];
    Protected { files: DVD.into_iter().zip(contents.map(<[u8]>::to_vec)).collect(), refused: refused.to_vec() }
}

/// A disc is the same disc whichever of two twins its drive opens, and each
/// file has its contents.
#[test]
fn a_file_that_cannot_be_opened_is_read_from_its_twin() {
    let [vmg_bup, vmg_ifo, vts_bup, vts_ifo, _] = DVD;
    let whole = navigation::encode(&protected(&[]), None, &|| false).unwrap();
    let whole = decode(&whole).unwrap();
    // Read whole, the fingerprint is that of the listing's own bytes.
    let listing = serde_json::to_vec(&whole.entries).unwrap();
    assert!(!String::from_utf8(listing.clone()).unwrap().contains("unread"));
    assert_eq!(whole.fingerprint, *blake3::hash(&listing).as_bytes());
    for refused in [&[vts_bup][..], &[vts_ifo], &[vmg_ifo, vts_bup], &[vmg_bup, vts_ifo]] {
        let disc = protected(refused);
        let noted = std::cell::RefCell::new(Vec::new());
        let frame = navigation::encode_noting(&disc, Some(whole.fingerprint), &|| false, &|file| noted.borrow_mut().push(format!("{file:?}"))).unwrap();
        let nav = decode(&frame).unwrap();
        assert_eq!(nav.fingerprint, whole.fingerprint, "{refused:?}");
        let mut told = Vec::new();
        for (index, (entry, was)) in nav.entries.iter().zip(&whole.entries).enumerate() {
            let fault = refused.contains(&entry.path.as_str()).then(|| scrambled(&entry.path, Some(entry.length)));
            assert_eq!(entry.unread, fault);
            assert_eq!((&entry.path, entry.length, entry.blake3), (&was.path, was.length, was.blake3));
            assert_eq!(nav.contents(index), whole.contents(index), "{}", entry.path);
            assert_eq!(nav.length(index), Some(entry.length));
            match &fault {
                Some(fault) => told.push(format!("{:?}", Noted::Unread(fault))),
                None if entry.blake3.is_some() => told.push(format!("{:?}", Noted::Read { path: &entry.path, length: entry.length })),
                None => {}
            }
        }
        // Every file after the one that failed was read too.
        assert_eq!(noted.into_inner(), told);
    }
    // Twins listed with other lengths: the file is as long as what is given.
    let mut disc = protected(&[vts_ifo]);
    disc.files[2].1 = b"a longer title set".to_vec();
    let frame = navigation::encode(&disc, None, &|| false).unwrap();
    let nav = decode(&frame).unwrap();
    assert_eq!((nav.entries[3].length, nav.length(3), nav.contents(3)), (9, Some(18), Some(&b"a longer title set"[..])));
    assert_eq!(nav.length(5), None);
}

#[test]
fn a_file_without_a_read_twin_ends_the_navigation_after_every_file_is_tried() {
    let [vmg_bup, _, vts_bup, vts_ifo, _] = DVD;
    let ended = |disc: &dyn DiscFolder| {
        let unread = std::cell::RefCell::new(Vec::new());
        let end = navigation::encode_noting(disc, None, &|| false, &|file| {
            if let Noted::Unread(fault) = file {
                unread.borrow_mut().push(fault.file.clone().unwrap());
            }
        });
        (end, unread.into_inner())
    };
    // Neither of the title set's: told of all three, and ended by the first
    // that has no other.
    let fault = Some(scrambled(vts_bup, Some(9)));
    let end = PassEnd::PassDiscUnreadable;
    assert_eq!(ended(&protected(&[vmg_bup, vts_bup, vts_ifo])), (Err(Unread { end, fault }), vec![vmg_bup.into(), vts_bup.into(), vts_ifo.into()]));
    // A file that has no twin, and one whose twin the disc does not list.
    let (index, playlist) = ("BDMV/index.bdmv", "BDMV/PLAYLIST/00001.mpls");
    for (files, path) in [(vec![(playlist, vec![1]), (index, vec![2])], index), (vec![("VIDEO_TS/VTS_02_0.BUP", vec![1])], "VIDEO_TS/VTS_02_0.BUP")] {
        let disc = Protected { files, refused: vec![path] };
        assert_eq!(ended(&disc), (Err(Unread { end, fault: Some(scrambled(path, Some(1))) }), vec![path.into()]));
    }
    // What ends every read is not of one file.
    struct Pulled;
    impl DiscFolder for Pulled {
        fn list(&self, cancelled: &dyn Fn() -> bool) -> Result<Vec<DiscFile>, Unread> {
            protected(&[]).list(cancelled)
        }
        fn read(&self, path: &str) -> Result<Box<dyn Read>, Unread> {
            let io = Some(IoFault { kind: IoFaultKind::NoMedia, code: None });
            Err(Unread { end: PassEnd::PassDiscUnreadable, fault: Some(NavigationFault { io, ..scrambled(path, None) }) })
        }
    }
    let (end, unread) = ended(&Pulled);
    assert_eq!((end.unwrap_err().fault.unwrap().file.as_deref(), unread), (Some(vmg_bup), vec![]));
}

#[test]
fn only_the_unread_twin_of_a_read_file_is_taken() {
    let digest = Some(*blake3::hash(b"x").as_bytes());
    let entry = |path: &str, unread: bool| NavEntry { path: path.into(), length: 1, blake3: digest, unread: unread.then(|| scrambled(path, Some(1))) };
    let sent = |entries: &[NavEntry], payload: &[u8]| {
        let mut frame = frame(entries);
        frame.extend(payload);
        decode(&frame).map(|nav| nav.entries.len())
    };
    let (bup, ifo) = ("VIDEO_TS/VTS_01_0.BUP", "VIDEO_TS/vts_01_0.ifo");
    assert_eq!(sent(&[entry(bup, true), entry(ifo, false)], b"x"), Ok(2));
    let refused: [(Vec<NavEntry>, &[u8]); 7] = [
        // Its contents came all the same.
        (vec![entry(bup, true), entry(ifo, false)], b"xx"),
        (vec![entry(bup, true), entry(ifo, true)], b""),
        (vec![entry(bup, true)], b""),
        (vec![entry(bup, true), entry("VIDEO_TS/VTS_02_0.IFO", false)], b"x"),
        (vec![NavEntry { blake3: Some([0; 32]), ..entry(bup, true) }, entry(ifo, false)], b"x"),
        (vec![NavEntry { blake3: None, ..entry(bup, true) }, entry(ifo, false)], b"x"),
        (vec![entry("VIDEO_TS/VTS_01_1.BUP", true), entry("VIDEO_TS/VTS_01_1.IFO", false)], b"x"),
    ];
    for (entries, payload) in refused {
        assert_eq!(sent(&entries, payload), Err(PassEnd::PassDiscUnreadable), "{entries:?}");
    }
    let vob = NavEntry { blake3: None, ..entry("VIDEO_TS/VTS_01_1.VOB", true) };
    assert!(sent(&[vob], b"").is_err());
}

/// What the mounted volume's listing and files can fail with.
#[cfg(unix)]
#[test]
fn a_mounted_volume_says_what_it_could_not_list_or_open() {
    use std::os::unix::ffi::OsStrExt;
    let fixture = Fixture::new();
    let video = fixture.tray().join("VIDEO_TS");
    fs::create_dir_all(&video).unwrap();
    let (ifo, vob) = (video.join("VIDEO_TS.IFO"), video.join("VTS_01_1.VOB"));
    fs::write(&ifo, b"ifo").unwrap();
    fs::write(&vob, b"movie").unwrap();
    let inv = Inventory::fake(fixture.tray(), None);
    let failed = || {
        let unread = inv.navigation(&source(&inv), || false).unwrap_err();
        assert_eq!(unread.end, PassEnd::PassDiscUnreadable);
        unread.fault.unwrap()
    };
    let named = |kind, path: &str| NavigationFault::new(kind).naming(path);

    // A name the rules refuse ends it wherever it lies on the disc.
    let refused = fixture.tray().join("bad:name");
    fs::write(&refused, b"").unwrap();
    assert_eq!(failed(), named(Fault::NameRefused, "bad:name"));
    fs::remove_file(refused).unwrap();
    let link = fixture.tray().join("link");
    std::os::unix::fs::symlink(&ifo, &link).unwrap();
    assert_eq!(failed(), named(Fault::LinkRefused, "link"));
    fs::remove_file(link).unwrap();
    let socket = std::os::unix::net::UnixListener::bind(video.join("A.IFO"));
    // A temporary folder may lie too deep for a socket's name.
    if socket.is_ok() {
        assert_eq!(failed(), named(Fault::NotARegularFile, "VIDEO_TS/A.IFO"));
        fs::remove_file(video.join("A.IFO")).unwrap();
    }
    // Not every file system takes such a name.
    let odd = video.join(std::ffi::OsStr::from_bytes(b"\xff.IFO"));
    if fs::write(&odd, b"").is_ok() {
        assert_eq!(failed(), named(Fault::NameNotUnicode, "VIDEO_TS"));
        fs::remove_file(odd).unwrap();
    }

    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &std::path::Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    // The movie's file is never opened, so it may be anything.
    mode(&vob, 0o000);
    assert!(inv.navigation(&source(&inv), || false).is_ok());
    mode(&ifo, 0o000);
    // Root can read anything; the rest is only meaningful otherwise.
    if fs::File::open(&ifo).is_err() {
        let fault = failed();
        assert_eq!((fault.kind, fault.file.as_deref(), fault.length), (Fault::FileNotOpened, Some("VIDEO_TS/VIDEO_TS.IFO"), Some(3)));
        let io = fault.io.unwrap();
        assert!(io.kind == scryer_transcode_link::navigation_fault::IoFaultKind::PermissionDenied && io.code.is_some());
        mode(&video, 0o000);
        let fault = failed();
        assert_eq!((fault.kind, fault.file.as_deref()), (Fault::FolderNotListed, Some("VIDEO_TS")));
        mode(&video, 0o755);
    }
    mode(&ifo, 0o644);
    mode(&vob, 0o644);
}

/// The drive's state decides the end; what is told is the read that failed.
#[test]
fn a_disc_taken_out_ends_removed_and_keeps_the_fault_of_the_read() {
    let fixture = Fixture::new();
    fixture.insert(b"index");
    let inv = Inventory::fake(fixture.tray(), None);
    let disc = source(&inv);
    let looks = Cell::new(0);
    let unread = inv
        .navigation(&disc, || {
            looks.set(looks.get() + 1);
            // The first look is before the drive is opened; at the next the
            // listing of the root is under way.
            if looks.get() == 2 {
                fs::rename(fixture.tray(), fixture.0.join("out")).unwrap();
            }
            false
        })
        .unwrap_err();
    assert_eq!(unread.end, PassEnd::PassDiscRemoved);
    let fault = unread.fault.unwrap();
    assert_eq!((fault.kind, fault.file.as_deref()), (Fault::FolderNotListed, Some("BDMV")));
    assert!(fault.io.is_some());
    assert_eq!(inv.navigation(&disc, || false), Err(Unread::new(PassEnd::PassDiscRemoved, Fault::NoDisc)));
    assert_eq!(Inventory::default().navigation(&disc, || false), Err(gone()));
}

#[test]
fn size_and_count_limits_stop_before_content_reads() {
    struct Oversized(usize, u64);
    impl DiscFolder for Oversized {
        fn list(&self, _: &dyn Fn() -> bool) -> Result<Vec<DiscFile>, Unread> {
            Ok(vec![DiscFile { path: "BDMV/index.bdmv".into(), length: self.1 }; self.0])
        }
        fn read(&self, _: &str) -> Result<Box<dyn Read>, Unread> {
            panic!("out-of-bounds disc")
        }
    }
    for disc in [Oversized(1, MAX_NAVIGATION_BYTES + 1), Oversized(scryer_transcode_command::MAX_DISC_FILES + 1, 0)] {
        assert_eq!(navigation::encode(&disc, None, &|| false).map_err(|unread| unread.end), Err(PassEnd::PassDiscTooLarge));
    }
}

#[cfg(unix)]
#[test]
fn a_drive_a_left_reader_holds_is_unavailable_until_that_reader_is_gone() {
    use std::os::unix::process::CommandExt;
    let fixture = Fixture::new();
    fixture.insert(b"index");
    let inv = Inventory::fake(fixture.tray(), None);
    let disc = source(&inv);
    // A process standing for a reader an earlier worker left, which leads
    // its own group, recorded as reading this drive.
    let mut left = std::process::Command::new("sleep");
    left.arg("600").stdin(std::process::Stdio::null()).process_group(0);
    let mut left = left.spawn().unwrap();
    let record = fixture.0.join(reader::leftover::RECORD);
    assert!(reader::leftover::record(&record, left.id(), &disc.drive).unwrap());
    let recorded = reader::leftover::read_record(&record).unwrap();
    inv.hold_for_left_readers(vec![recorded.clone(), reader::leftover::Recorded { drive: "other".into(), ..recorded }]);

    assert_eq!(inv.checkin().drives[0].state, DriveState::Unavailable);
    assert_eq!(inv.eject(&disc.drive, disc.generation), Err(EjectRefusal::DriveBusy));
    assert_eq!(inv.navigation(&disc, || false).map_err(|unread| unread.end), Err(PassEnd::PassDiscUnreadable));
    let files = [DiscFile { path: "BDMV/STREAM/00001.m2ts".into(), length: 1 }];
    let read = DriveSource { fingerprint: Some([0; 32]), ..disc.clone() };
    assert_eq!(inv.prepare_read(&read, &files, || false, |_| {}).err(), Some(held()));
    assert_eq!(fs::read(fixture.tray().join("BDMV/index.bdmv")).unwrap(), b"index", "the disc is left as it is");

    // Once it is gone the drive is the worker's again.
    left.kill().unwrap();
    left.wait().unwrap();
    assert_eq!(inv.checkin().drives[0].state, DriveState::Ready);
    assert_eq!(decode(&inv.navigation(&disc, || false).unwrap()).unwrap().contents(0), Some(b"index".as_slice()));
}
