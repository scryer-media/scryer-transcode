use super::*;
use crate::navigation::{NavEntry, decode};
use scryer_transcode_link::api::MAX_NAVIGATION_BYTES;
use scryer_transcode_link::checkin::DriveState;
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
    assert_eq!(result, Err(PassEnd::PassDiscChanged));
    let new = source(&inv);
    assert_ne!(old.generation, new.generation);
    assert_eq!(inv.navigation(&old, || false), Err(PassEnd::PassDiscChanged));
    assert_eq!(inv.eject(&old.drive, old.generation), Err(EjectRefusal::DiscChanged));
    inv.eject(&new.drive, new.generation).unwrap();
    assert_eq!(inv.checkin().drives[0].state, DriveState::Empty);
    assert_eq!(inv.navigation(&new, || false), Err(PassEnd::PassDiscRemoved));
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
    assert_eq!(inv.navigation(&disc, || false), Err(PassEnd::PassDiscChanged));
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
    assert_eq!(inv.navigation(&disc, || inv.checkin().drives[0].state == DriveState::Reading), Err(PassEnd::PassCancelled));
    assert_eq!(inv.checkin().drives[0].state, DriveState::Ready);
    let frame = inv.navigation(&disc, || false).unwrap();
    let nav = decode(&frame).unwrap();
    assert_eq!(nav.contents(0).unwrap(), b"backup");
    assert_eq!(nav.contents(1).unwrap(), b"ifo");
    assert_eq!(nav.entries[2].length, 5);
    assert_eq!(nav.contents(2), None);
    fs::rename(fixture.tray(), fixture.0.join("removed")).unwrap();
    assert_eq!(inv.navigation(&disc, || false), Err(PassEnd::PassDiscRemoved));
}

fn frame(entries: &[NavEntry]) -> Vec<u8> {
    let json = serde_json::to_vec(entries).unwrap();
    let mut frame = (json.len() as u32).to_be_bytes().to_vec();
    frame.extend(json);
    frame
}

#[test]
fn malformed_paths_missing_digests_duplicates_and_trailing_bytes_are_rejected() {
    let entry = |path: &str| NavEntry { path: path.into(), length: 1, blake3: None };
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
    assert_eq!(inv.navigation(&source(&inv), || false), Err(PassEnd::PassDiscUnreadable));
    assert_eq!(fs::read(neighbor).unwrap(), b"unrelated");
}

#[test]
fn size_and_count_limits_stop_before_content_reads() {
    struct Oversized(usize, u64);
    impl DiscFolder for Oversized {
        fn list(&self, _: &dyn Fn() -> bool) -> Result<Vec<DiscFile>, PassEnd> {
            Ok(vec![DiscFile { path: "BDMV/index.bdmv".into(), length: self.1 }; self.0])
        }
        fn read(&self, _: &str) -> Result<Box<dyn Read>, PassEnd> {
            panic!("out-of-bounds disc")
        }
    }
    for disc in [Oversized(1, MAX_NAVIGATION_BYTES + 1), Oversized(scryer_transcode_command::MAX_DISC_FILES + 1, 0)] {
        assert_eq!(navigation::encode(&disc, None, &|| false), Err(PassEnd::PassDiscTooLarge));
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
    assert_eq!(inv.navigation(&disc, || false), Err(PassEnd::PassDiscUnreadable));
    let files = [DiscFile { path: "BDMV/STREAM/00001.m2ts".into(), length: 1 }];
    let read = DriveSource { fingerprint: Some([0; 32]), ..disc.clone() };
    assert_eq!(inv.prepare_read(&read, &files, || false).err(), Some(PassEnd::PassDiscUnreadable));
    assert_eq!(fs::read(fixture.tray().join("BDMV/index.bdmv")).unwrap(), b"index", "the disc is left as it is");

    // Once it is gone the drive is the worker's again.
    left.kill().unwrap();
    left.wait().unwrap();
    assert_eq!(inv.checkin().drives[0].state, DriveState::Ready);
    assert_eq!(decode(&inv.navigation(&disc, || false).unwrap()).unwrap().contents(0), Some(b"index".as_slice()));
}
