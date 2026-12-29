//! The [`Library`] seam over libfreemkv.
//!
//! One drive session: open the drive named by `--device`, scan the disc,
//! take its keys for the whole disc, check they decrypt it, and extract the
//! decrypted tree into `--into` (`Disc::extract_tree`). Nothing else of the
//! library is called: no update check, no profile sharing, no network
//! source or sink.
//!
//! Keys: libfreemkv reads no key file itself. The helper's key sources are
//! freemkv-keysources' `KeydbSource`, one over each `--keydb` file in the
//! order given (libfreemkv asks file sources in that order, and of two keys
//! that open the same file takes the one it was given first, so an earlier
//! file's entry for a disc wins over a later one's): each reads
//! its file and keeps its index in this process only. Nothing of that
//! crate's online source, its keydb download or save, or its default key
//! file locations is called. The same sources serve the drive handshake
//! its host certificates from those files. With no key file, or no usable
//! entry for the disc, a disc that needs AACS keys ends
//! [`End::KeysMissing`]: libfreemkv's disc-level key codes, and those that
//! say a held key file has no key a file of this disc needs (no VUK for the
//! disc, no segment key, a stream file no held key opens). A DVD needs no
//! key file.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use libfreemkv::error::{
    E_AACS_NO_KEYS, E_AACS_VUK_NOT_IN_KEYDB, E_CSS_NO_DISC_KEY, E_FMTS_KEY_MISSING, E_KEYDB_LOAD, E_NO_DISC_KEY, E_WHOLE_DISC_KEY_MISSING,
};
use libfreemkv::keys::{AcquireOptions, KeyScope, check_decryptable};
use libfreemkv::sector::bus_removal::UnmappedStreamFile;
use libfreemkv::{Ctx, DeviceTarget, DiscSession, Error, Event, ExtractOptions, Halt, KeySource, KeySourceFactory, KeySpec, ScanOptions, SectorSource};

use freemkv_keysources::KeydbSource;

use crate::helper::{Args, LibFile, Library, Report, Stopped};
use crate::wire::{End, Phase};

pub struct FreeMkv;

impl Library for FreeMkv {
    fn extract(&self, args: &Args, report: &Report) -> Result<Vec<LibFile>, Stopped> {
        let halt = Halt::new();
        let (progress, tree) = (report.clone(), args.into.clone());
        let events = move |e: &Event<'_>| {
            if let Event::Pass(p) = e {
                progress.unreadable(p.bytes_unreadable_total, &tree);
                progress.progress(p.work_done, p.work_total);
            }
        };
        let ctx = Ctx::new(halt.clone()).with_events(Arc::new(events));
        // One source per key file, each parse shared by the handshake and
        // the key lookup of this run.
        let keydb = key_sources(&args.keydb);
        let source = |k: &KeydbSource| Box::new(k.clone()) as Box<dyn KeySource>;
        let spec = KeySpec { key_sources: keydb.iter().map(source).collect(), ..KeySpec::default() };
        report.phase(Phase::Opening);
        let mut session = DiscSession::open_with(DeviceTarget::Path(args.device.clone()), spec, &halt).map_err(|e| stopped(&e, true))?;
        report.phase(Phase::Scanning);
        session.scan_with(ScanOptions::default()).map_err(|e| stopped(&e, false))?;
        report.phase(Phase::Keys);
        let sources: KeySourceFactory = Arc::new(move || keydb.iter().map(source).collect());
        let keys = session.acquire_keys(KeyScope::WholeDisc, &sources, AcquireOptions::default(), &ctx).map_err(|e| stopped(&e, false))?.keys;
        let disc = session.take_disc().ok_or(Stopped::at(End::Failed))?;
        check_decryptable(&disc, false, Some(&keys), &KeyScope::WholeDisc).map_err(|e| stopped(&e, false))?;
        let reader = session.source_mut().ok_or(Stopped::at(End::CannotOpen))?;
        let mut reader = Capped { inner: reader, max: max_read_sectors(&args.device) };
        report.phase(Phase::Copying);
        let result = disc.extract_tree(&mut reader, &args.into, &ExtractOptions { force: false, keys: Some(&keys) }, &ctx).map_err(|e| stopped(&e, false))?;
        if result.halted {
            return Err(Stopped::at(End::Cancelled));
        }
        Ok(result.files.into_iter().map(|f| LibFile { path: tree_path(&f.path), bytes_unreadable: f.bytes_unreadable, complete: f.complete }).collect())
    }
}

/// One source over each key file, in the order given.
fn key_sources(keydb: &[PathBuf]) -> Vec<KeydbSource> {
    keydb.iter().map(|k| KeydbSource::new(k)).collect()
}

/// The libfreemkv codes that mean the key files held open nothing this
/// disc needs: another reader, or another key file, may still read it.
const KEYS_MISSING: &[u16] =
    &[E_AACS_NO_KEYS, E_NO_DISC_KEY, E_CSS_NO_DISC_KEY, E_KEYDB_LOAD, E_AACS_VUK_NOT_IN_KEYDB, E_FMTS_KEY_MISSING, E_WHOLE_DISC_KEY_MISSING];

/// The end for a library error, from its type and code only, with the
/// library's account of it for people.
fn stopped(e: &Error, opening: bool) -> Stopped {
    let code = Some(e.code());
    let end = match e {
        Error::Halted => End::Cancelled,
        Error::DeviceNotFound { .. }
        | Error::DevicePermission { .. }
        | Error::DeviceNotReady { .. }
        | Error::DeviceLocked { .. }
        | Error::UnsupportedDrive { .. }
        | Error::UnsupportedPlatform { .. } => End::CannotOpen,
        _ if KEYS_MISSING.contains(&e.code()) => End::KeysMissing,
        _ if opening => End::CannotOpen,
        _ => End::Failed,
    };
    Stopped { end, code, said: Some(format!("libfreemkv: {e} ({e:?})")) }
}

/// The most sectors one read of the drive may ask for. On Linux the
/// library's SCSI transport issues a read of up to 1 MiB whatever the
/// drive's host allows, and the kernel refuses one past the queue's
/// `max_hw_sectors_kb` (`EINVAL`, ending the copy with code 5000). A USB
/// drive commonly allows 120 KiB. The library's own probe of that limit
/// sizes its scan reads but not the copy's, so the copy's reads are cut
/// to it here. Elsewhere that probe does not apply, and reads stay as the
/// library sizes them.
fn max_read_sectors(device: &Path) -> u16 {
    if cfg!(target_os = "linux") { libfreemkv::disc::detect_max_batch_sectors(&device.to_string_lossy()) } else { u16::MAX }
}

/// A sector source whose reads ask the source beneath for at most `max`
/// sectors at a time, in order, each at its own address.
struct Capped<'a> {
    inner: &'a mut dyn SectorSource,
    max: u16,
}

impl Capped<'_> {
    fn read(
        &mut self,
        lba: u32,
        count: u16,
        buf: &mut [u8],
        mut read: impl FnMut(&mut dyn SectorSource, u32, u16, &mut [u8]) -> Result<usize, Error>,
    ) -> Result<usize, Error> {
        let max = self.max.max(1);
        if count <= max {
            return read(&mut *self.inner, lba, count, buf);
        }
        // As the library's own chunked read: the whole range is checked
        // once, and a chunk's error names that chunk's address.
        if buf.len() < count as usize * SECTOR || lba.checked_add(u32::from(count) - 1).is_none() {
            return Err(Error::DiscRead { sector: u64::from(lba), status: None, sense: None });
        }
        let (mut done, mut total) = (0u16, 0usize);
        while done < count {
            let chunk = (count - done).min(max);
            let at = done as usize * SECTOR;
            let n = read(&mut *self.inner, lba + u32::from(done), chunk, &mut buf[at..at + chunk as usize * SECTOR])?;
            total += n;
            if n < chunk as usize * SECTOR {
                break;
            }
            done += chunk;
        }
        Ok(total)
    }
}

const SECTOR: usize = 2048;

impl SectorSource for Capped<'_> {
    fn capacity_sectors(&self) -> u32 {
        self.inner.capacity_sectors()
    }

    fn read_sectors(&mut self, lba: u32, count: u16, buf: &mut [u8], recovery: bool) -> Result<usize, Error> {
        self.read(lba, count, buf, |s, lba, count, buf| s.read_sectors(lba, count, buf, recovery))
    }

    fn read_sectors_fua(&mut self, lba: u32, count: u16, buf: &mut [u8], recovery: bool, fua: bool) -> Result<usize, Error> {
        self.read(lba, count, buf, |s, lba, count, buf| s.read_sectors_fua(lba, count, buf, recovery, fua))
    }

    fn set_speed(&mut self, kbs: u16) {
        self.inner.set_speed(kbs);
    }

    fn set_unit_base(&mut self, lba: u32) {
        self.inner.set_unit_base(lba);
    }

    fn unmapped_stream_files(&self) -> &[UnmappedStreamFile] {
        self.inner.unmapped_stream_files()
    }

    fn random_access(&self) -> bool {
        self.inner.random_access()
    }
}

/// A host-relative path as the worker names tree paths.
fn tree_path(path: &Path) -> String {
    path.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use libfreemkv::aacs::types::Vid;
    use libfreemkv::keysource::ResolveCtx;

    // Synthetic values only: patterned bytes, no real disc or key.
    const HASH: &str = "0x0101010101010101010101010101010101010101";

    struct Disc(&'static str);

    impl ResolveCtx for Disc {
        fn disc_hash(&self) -> &str {
            self.0
        }
        fn title(&self) -> Option<&str> {
            None
        }
        fn vid(&self) -> Option<Vid> {
            None
        }
        fn mkb(&self) -> Result<&[u8], Error> {
            Ok(&[])
        }
        fn enc_title_keys(&self) -> Result<&[[u8; 16]], Error> {
            Ok(&[])
        }
        fn samples(&self, _n: usize) -> Result<Vec<Vec<u8>>, Error> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn a_disc_no_held_key_opens_ends_keys_missing_with_its_code() {
        // As a run against a key file with no entry for the disc reported:
        // phases opening, scanning, keys, then failed with 7032.
        for (error, code) in [(Error::WholeDiscKeyMissing, 7032), (Error::AacsVukNotInKeydb, 7019), (Error::FmtsKeyMissing, 7026), (Error::AacsNoKeys, 7000)] {
            for opening in [false, true] {
                let s = stopped(&error, opening);
                assert_eq!((s.end, s.code), (End::KeysMissing, Some(code)), "{error:?}");
            }
        }
        // A key file that cannot be read is no missing key.
        assert_eq!(stopped(&Error::AacsKeyFileUnreadable, false).end, End::Failed);
    }

    #[test]
    fn an_error_s_account_is_kept_for_people() {
        let e = Error::IoError { source: std::io::Error::from_raw_os_error(22) };
        let s = stopped(&e, false);
        assert_eq!((s.end, s.code), (End::Failed, Some(5000)));
        let said = s.said.unwrap();
        assert!(said.starts_with("libfreemkv: E5000: 22 (IoError"), "{said}");
    }

    /// Records each read; sector `n` reads as bytes of `n % 251`.
    #[derive(Default)]
    struct Drive {
        reads: Vec<(u32, u16, bool)>,
        short_at: Option<u32>,
    }

    impl SectorSource for Drive {
        fn capacity_sectors(&self) -> u32 {
            4_000
        }

        fn read_sectors(&mut self, lba: u32, count: u16, buf: &mut [u8], _recovery: bool) -> Result<usize, Error> {
            self.read_sectors_fua(lba, count, buf, false, false)
        }

        fn read_sectors_fua(&mut self, lba: u32, count: u16, buf: &mut [u8], _recovery: bool, fua: bool) -> Result<usize, Error> {
            self.reads.push((lba, count, fua));
            let count = match self.short_at {
                Some(at) if (lba..lba + u32::from(count)).contains(&at) => (at - lba) as usize,
                _ => count as usize,
            };
            for (i, s) in buf[..count * SECTOR].chunks_mut(SECTOR).enumerate() {
                s.fill(((lba as usize + i) % 251) as u8);
            }
            Ok(count * SECTOR)
        }

        fn random_access(&self) -> bool {
            false
        }
    }

    fn sectors_from(lba: u32, buf: &[u8]) -> bool {
        buf.chunks(SECTOR).enumerate().all(|(i, s)| s.iter().all(|&b| b == ((lba as usize + i) % 251) as u8))
    }

    #[test]
    fn a_read_past_the_drive_s_limit_is_cut_into_reads_it_takes() {
        let mut drive = Drive::default();
        let mut capped = Capped { inner: &mut drive, max: 60 };
        let mut buf = vec![0u8; 150 * SECTOR];
        assert_eq!(capped.read_sectors_fua(1_000, 150, &mut buf, true, true).unwrap(), 150 * SECTOR);
        assert!(sectors_from(1_000, &buf));
        assert_eq!(capped.read_sectors(2_000, 60, &mut buf, false).unwrap(), 60 * SECTOR);
        assert_eq!((capped.capacity_sectors(), capped.random_access()), (4_000, false));
        assert_eq!(drive.reads, [(1_000, 60, true), (1_060, 60, true), (1_120, 30, true), (2_000, 60, false)]);
    }

    #[test]
    fn a_short_chunk_ends_the_read_with_what_came() {
        let mut drive = Drive { short_at: Some(1_070), ..Drive::default() };
        let mut capped = Capped { inner: &mut drive, max: 60 };
        let mut buf = vec![0u8; 150 * SECTOR];
        assert_eq!(capped.read_sectors(1_000, 150, &mut buf, false).unwrap(), 70 * SECTOR);
        assert!(sectors_from(1_000, &buf[..70 * SECTOR]));
        assert_eq!(drive.reads, [(1_000, 60, false), (1_060, 60, false)]);
        // A buffer short of the range is refused before any read.
        let mut drive = Drive::default();
        let mut capped = Capped { inner: &mut drive, max: 60 };
        assert!(matches!(capped.read_sectors(0, 150, &mut buf[..100 * SECTOR], false), Err(Error::DiscRead { sector: 0, .. })));
        assert!(drive.reads.is_empty());
    }

    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    #[test]
    fn the_key_file_given_is_read_for_the_disc_and_nothing_is_written() {
        let dir = std::env::temp_dir().join(format!("scryer-optical-freemkv-{}-keydb", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("keydb.cfg");
        let key = "A0".repeat(16);
        std::fs::write(&path, format!("; synthetic fixture\n{HASH} = SYNTHETIC_TITLE | U | 1-0x{key}\n")).unwrap();
        let source = KeydbSource::new(&path);

        let found = source.resolve_unit_keys(&Disc(HASH)).unwrap();
        assert!(found.matched);
        assert_eq!(found.keys.iter().map(|k| (k.idx, k.key)).collect::<Vec<_>>(), [(0, [0xA0; 16])]);

        let missed = source.resolve_unit_keys(&Disc("0x0202020202020202020202020202020202020202")).unwrap();
        assert!(!missed.matched && missed.keys.is_empty());
        assert_eq!(listing(&dir), ["keydb.cfg"]);

        // A missing file is a miss, and nothing is created for it.
        std::fs::remove_file(&path).unwrap();
        assert!(KeydbSource::new(&path).resolve_unit_keys(&Disc(HASH)).unwrap().keys.is_empty());
        assert!(listing(&dir).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_disc_in_two_key_files_is_answered_by_the_earlier_one_first() {
        const OTHER: &str = "0x0202020202020202020202020202020202020202";
        let dir = std::env::temp_dir().join(format!("scryer-optical-freemkv-{}-two-keydb", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let row = |hash: &str, key: &str| format!("{hash} = SYNTHETIC_TITLE | U | 1-0x{}\r\n", key.repeat(16));
        let (operator, shipped) = (dir.join("operator.cfg"), dir.join("shipped.cfg"));
        std::fs::write(&operator, row(HASH, "A0")).unwrap();
        std::fs::write(&shipped, row(HASH, "B0") + &row(OTHER, "C0")).unwrap();
        // The keys in the order libfreemkv gets them.
        let given = |disc: &'static str| -> Vec<[u8; 16]> {
            let sources = key_sources(&[operator.clone(), shipped.clone()]);
            sources.iter().flat_map(|s| s.resolve_unit_keys(&Disc(disc)).unwrap().keys).map(|k| k.key).collect()
        };
        assert_eq!(given(HASH), [[0xA0; 16], [0xB0; 16]]);
        assert_eq!(given(OTHER), [[0xC0; 16]], "a disc the operator's file lacks");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
