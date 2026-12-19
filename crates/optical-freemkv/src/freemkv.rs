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
//! order given (libfreemkv asks file sources in that order): each reads
//! its file and keeps its index in this process only. Nothing of that
//! crate's online source, its keydb download or save, or its default key
//! file locations is called. The same sources serve the drive handshake
//! its host certificates from those files. With no key file, or no usable
//! entry for the disc, a disc that needs AACS keys ends
//! [`End::KeysMissing`]: libfreemkv's disc-level key codes, and those that
//! say a held key file has no key a file of this disc needs (no VUK for the
//! disc, no segment key, a stream file no held key opens). A DVD needs no
//! key file.

use std::path::Path;
use std::sync::Arc;

use libfreemkv::error::{
    E_AACS_NO_KEYS, E_AACS_VUK_NOT_IN_KEYDB, E_CSS_NO_DISC_KEY, E_FMTS_KEY_MISSING, E_KEYDB_LOAD, E_NO_DISC_KEY, E_WHOLE_DISC_KEY_MISSING,
};
use libfreemkv::keys::{AcquireOptions, KeyScope, check_decryptable};
use libfreemkv::{Ctx, DeviceTarget, DiscSession, Error, Event, ExtractOptions, Halt, KeySource, KeySourceFactory, KeySpec, ScanOptions};

use freemkv_keysources::KeydbSource;

use crate::helper::{Args, LibFile, Library, Report, Stopped};
use crate::wire::{End, Phase};

pub struct FreeMkv;

impl Library for FreeMkv {
    fn extract(&self, args: &Args, report: &Report) -> Result<Vec<LibFile>, Stopped> {
        let halt = Halt::new();
        let progress = report.clone();
        let events = move |e: &Event<'_>| {
            if let Event::Pass(p) = e {
                progress.progress(p.work_done, p.work_total);
            }
        };
        let ctx = Ctx::new(halt.clone()).with_events(Arc::new(events));
        // One source per key file, each parse shared by the handshake and
        // the key lookup of this run.
        let keydb: Vec<KeydbSource> = args.keydb.iter().map(|k| KeydbSource::new(k)).collect();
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
        report.phase(Phase::Copying);
        let result = disc.extract_tree(reader, &args.into, &ExtractOptions { force: false, keys: Some(&keys) }, &ctx).map_err(|e| stopped(&e, false))?;
        if result.halted {
            return Err(Stopped::at(End::Cancelled));
        }
        Ok(result.files.into_iter().map(|f| LibFile { path: tree_path(&f.path), bytes_unreadable: f.bytes_unreadable, complete: f.complete }).collect())
    }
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
}
