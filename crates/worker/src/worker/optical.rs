//! Drive access and navigation stay independent of encoder health.
use super::why::{Why, unread_line};
use super::*;
use crate::client::UploadError;
use crate::config::{DiscReading, OpticalConfig};
use scryer_transcode_link::checkin::{DiscFormat, Drive, DriveState, Optical};
use scryer_transcode_optical::menu_clips::{LibraryFetcher, MenuClipFetcher};
use scryer_transcode_optical::reader::freemkv::HandedKeys;
use scryer_transcode_optical::reader::makemkv::{KeyHome, MakeMkv};
use scryer_transcode_optical::{Noted, Unread};

/// The drive's status, by the cdrom driver's status ioctl on the block
/// device opened without blocking, so the disc does not spin up.
#[cfg(target_os = "linux")]
fn tray_status(device: &std::path::Path) -> Option<scryer_transcode_optical::linux::Tray> {
    use scryer_transcode_optical::linux::Tray;
    use std::os::fd::AsRawFd;

    // Linux cdrom.h.
    const CDROM_DRIVE_STATUS: u32 = 0x5326;
    const CDSL_CURRENT: libc::c_ulong = 0x7fff_ffff;
    let file = open_drive(device)?;
    // SAFETY: the live descriptor is borrowed for a status-only ioctl
    // whose third argument is a slot number, never a pointer.
    match unsafe { libc::ioctl(file.as_raw_fd(), CDROM_DRIVE_STATUS as _, CDSL_CURRENT) } {
        1 | 2 => Some(Tray::Empty), // CDS_NO_DISC or CDS_TRAY_OPEN
        3 => Some(Tray::Loading),   // CDS_DRIVE_NOT_READY
        4 => Some(Tray::Ready),     // CDS_DISC_OK
        -1 if std::io::Error::last_os_error().raw_os_error() == Some(libc::EIO) => Some(Tray::Faulted),
        _ => None,
    }
}

/// Open the tray, by the cdrom driver's eject ioctl.
#[cfg(target_os = "linux")]
fn open_tray(device: &std::path::Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;

    const CDROMEJECT: u32 = 0x5309;
    let file = open_drive(device).ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
    // SAFETY: the live descriptor is borrowed for an ioctl that takes no
    // argument.
    if unsafe { libc::ioctl(file.as_raw_fd(), CDROMEJECT as _) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// The block device, read-only and without blocking, never through a link.
#[cfg(target_os = "linux")]
fn open_drive(device: &std::path::Path) -> Option<std::fs::File> {
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};

    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(device).ok()?;
    file.metadata().ok()?.file_type().is_block_device().then_some(file)
}

/// `inventory` where `reading` was chosen, or was left to the worker and a
/// drive is attached now; otherwise none, so no disc is read until the next
/// start. No disc is looked at.
pub(super) async fn where_wanted(reading: DiscReading, inventory: Option<Inventory>, log: &Logger) -> Option<Inventory> {
    let inventory = inventory?;
    match reading {
        DiscReading::On => return Some(inventory),
        DiscReading::Off => return None,
        DiscReading::WhereADriveIs => {}
    }
    let looked = inventory.clone();
    match tokio::task::spawn_blocking(move || looked.has_drive()).await {
        Ok(true) => {
            log.info("worker::optical", "this machine has an optical drive: disc reading is on");
            Some(inventory)
        }
        Ok(false) => {
            log.info("worker::optical", "no optical drive found: disc reading is off until the next start");
            None
        }
        Err(e) => {
            log.warn("worker::optical", format!("whether there is an optical drive could not be told; disc reading is off: {e}"));
            None
        }
    }
}

/// The drives and readers of `config`; none where discs are not to be read.
pub(super) fn inventory(config: &OpticalConfig, handed: &HandedKeys, keyed: &KeyHome) -> Option<Inventory> {
    match config.reading {
        DiscReading::Off => return None,
        DiscReading::On | DiscReading::WhereADriveIs => {}
    }
    #[cfg(any(test, feature = "optical-fake"))]
    if let Some(root) = &config.fake {
        if !config.drives.is_empty() && !config.drives.contains(root) {
            return Some(Inventory::default());
        }
        let titles = config
            .fake_title_reader
            .clone()
            .filter(|_| !config.no_makemkv)
            .map(|m| Arc::new(m) as Arc<dyn scryer_transcode_optical::reader::titles::TitleReader>);
        let fake = Inventory::fake(root.clone(), config.fake_gate.clone()).with_title_reader(titles);
        let menu_clips = config.fake_menu_clips.clone().map(|m| Arc::new(m) as Arc<dyn MenuClipFetcher>);
        let fake = fake.with_menu_clips(menu_clips);
        return Some(match &config.fake_readers {
            Some(readers) => {
                let readers = readers.iter().map(|r| Arc::new(r.clone()) as Arc<dyn scryer_transcode_optical::reader::ReaderAdapter>);
                fake.with_readers(readers.filter(|r| !config.no_makemkv || r.kind() != scryer_transcode_command::ReaderKind::MakeMkv).collect())
            }
            None => fake,
        });
    }
    #[cfg(target_os = "linux")]
    let native = Inventory::linux(&config.drives, scryer_transcode_optical::linux::DriveOps { status: tray_status, eject: open_tray });
    #[cfg(target_os = "macos")]
    let native = Inventory::macos(&config.drives);
    #[cfg(windows)]
    let native = Inventory::windows(&config.drives);
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let native = Inventory::default();
    // makemkvcon is looked for once, at start-up, by file metadata only.
    let makemkv = config.makemkv.clone().unwrap_or_else(crate::discover::makemkv);
    let worker = std::env::current_exe().ok();
    let (readers, makemkv) = readers(config, worker.as_deref(), handed, keyed, makemkv);
    // The menu's files are read, through MakeMKV's library where they have
    // to be, by the helper: this executable, started again, or on Linux the
    // program beside it.
    let menu_clips = worker.map(|worker| Arc::new(LibraryFetcher::beside(&worker, makemkv.clone())) as Arc<dyn MenuClipFetcher>);
    let titles = (!config.no_makemkv).then_some(makemkv);
    Some(
        native
            .with_readers(readers)
            .with_title_reader(titles.map(|m| m as Arc<dyn scryer_transcode_optical::reader::titles::TitleReader>))
            .with_menu_clips(menu_clips),
    )
}

/// The real readers: libdvdcss, which is this executable started again and
/// reads DVDs only, FreeMKV's helper beside the worker's executable, with
/// the worker's own key files, those Scryer hands it and the one shipped
/// beside the worker, and MakeMKV at
/// `makemkv`, named by `--makemkv` or found ([`crate::discover::makemkv`]),
/// with the worker's MakeMKV home once a key is written there; a missing
/// one is reported missing. Neither is started here. MakeMKV is the reader
/// of chosen titles too. Where the operator wants no MakeMKV it is no reader,
/// and the adapter returned, which a menu's fetch goes by, has no
/// registration, so its library is not used either.
fn readers(
    config: &OpticalConfig,
    worker: Option<&std::path::Path>,
    handed: &HandedKeys,
    keyed: &KeyHome,
    makemkv: std::path::PathBuf,
) -> (Vec<Arc<dyn scryer_transcode_optical::reader::ReaderAdapter>>, Arc<MakeMkv>) {
    use scryer_transcode_optical::reader::dvdcss::DvdCss;
    use scryer_transcode_optical::reader::freemkv::FreeMkv;
    let mut readers: Vec<Arc<dyn scryer_transcode_optical::reader::ReaderAdapter>> = Vec::new();
    if let Some(worker) = worker {
        readers.push(Arc::new(DvdCss::new(worker)));
        readers.push(Arc::new(FreeMkv::beside(worker, config.keydb.clone(), handed.clone())));
    }
    if config.no_makemkv {
        return (readers, Arc::new(MakeMkv { executable: makemkv, home: None, stated_registered: false, keyed: KeyHome::default() }));
    }
    // HOME is the worker's own: the settings file read for the
    // registration is the one MakeMKV is then given.
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let makemkv = Arc::new(MakeMkv { executable: makemkv, home, stated_registered: config.makemkv_registered, keyed: keyed.clone() });
    readers.push(makemkv.clone());
    (readers, makemkv)
}

/// The most files of one navigation read that are told as unread, each on a
/// line of its own: all a DVD can have, the disc's two and two for each of
/// its 99 title sets.
const MAX_UNREAD_LINES: usize = 200;

fn holds_disc(drive: &Drive) -> bool {
    match drive.state {
        DriveState::Ready | DriveState::Reading => true,
        DriveState::Empty | DriveState::Loading | DriveState::PermissionDenied | DriveState::Unavailable | DriveState::Faulted | DriveState::Unknown => false,
    }
}

/// Whether `drive` has a disc that it did not have `before`: a disc's
/// generation is its insertion's.
fn inserted(before: Option<&Optical>, drive: &Drive) -> bool {
    let had = before.is_some_and(|b| b.drives.iter().any(|d| d.id == drive.id && d.generation == drive.generation && holds_disc(d)));
    holds_disc(drive) && !had
}

/// The disc in `drive`, for the log: its label is bounded and shown as text
/// where the drive is looked at.
fn insertion_line(drive: &Drive) -> String {
    let formats: Vec<&str> = drive
        .formats
        .iter()
        .map(|format| match format {
            DiscFormat::BluRay => "Blu-ray",
            DiscFormat::Uhd => "UHD Blu-ray",
            DiscFormat::Dvd => "DVD",
            DiscFormat::Unknown => "a format this worker does not know",
        })
        .collect();
    let formats = if formats.is_empty() { "unknown".to_owned() } else { formats.join(", ") };
    // The label is left out: it usually names the film.
    format!("disc inserted: drive {}, generation {}, format {formats}", drive.id, drive.generation)
}

impl Worker {
    pub(super) async fn refresh_inventory(&self, inventory: &Inventory) {
        let inv = inventory.clone();
        let Ok(current) = tokio::task::spawn_blocking(move || inv.checkin()).await else {
            self.log.warn("worker::optical", "drive inventory failed");
            return;
        };
        let mut facts = self.facts.locked();
        if facts.optical.as_ref() != Some(&current) {
            let before = facts.optical.replace(current.clone());
            drop(facts);
            self.drives_changed();
            for drive in current.drives.iter().filter(|drive| inserted(before.as_ref(), drive)) {
                self.log.info("worker::optical", insertion_line(drive));
            }
        }
    }

    /// The first look at the drives, before the first dial, so that the
    /// first check-in has them. One that takes too long, as while macOS
    /// waits for the person to allow it, is not waited for: the worker
    /// dials, and [`Worker::watch_drives`] looks again.
    pub(super) async fn first_look(&self, inventory: &Inventory) {
        let looked = tokio::select! {
            looked = tokio::time::timeout(self.cfg.timeouts.first_look, self.refresh_inventory(inventory)) => looked,
            _ = self.shutdown.cancelled() => return,
        };
        if looked.is_err() {
            self.log.warn("worker::optical", "the drives have not answered yet; the worker goes on without them until they do");
        }
    }

    pub(super) fn drives_changed(&self) {
        self.rev.fetch_add(1, Ordering::SeqCst);
        self.facts_changed.notify_one();
        self.control.changed();
    }

    /// The drives read once at the start, unless they already were, then
    /// again on each change, on demand and at the poll interval.
    pub(super) async fn watch_drives(&self, inv: Inventory) {
        let mut events = inv.watch();
        if self.facts.locked().optical.is_none() {
            self.refresh_inventory(&inv).await;
        }
        loop {
            tokio::select! {
                _ = self.shutdown.cancelled() => break,
                _ = self.refresh_drives.notified() => {}
                _ = tokio::time::sleep(self.cfg.intervals.drive_poll) => {}
                result = events.changed() => if result.is_err() { break },
            }
            self.refresh_inventory(&inv).await;
        }
    }

    pub(super) fn drive_status(&self, optical: Option<Optical>) -> Option<Optical> {
        let mut optical = optical?;
        let jobs = self.held.locked();
        for drive in &mut optical.drives {
            if drive.state == DriveState::Ready && jobs.by_resource.contains_key(&super::menu_work::drive_key(&drive.id)) {
                drive.state = DriveState::Reading;
            }
        }
        Some(optical)
    }

    pub(super) async fn eject(&self, drive: String, generation: u64) -> Result<(), EjectRefusal> {
        let inv = self.inventory.clone().ok_or(EjectRefusal::Disabled)?;
        if self.held.locked().by_resource.contains_key(&super::menu_work::drive_key(&drive)) {
            return Err(EjectRefusal::DriveBusy);
        }
        let result = tokio::task::spawn_blocking(move || inv.eject(&drive, generation)).await.map_err(|_| EjectRefusal::DriveNotFound)?;
        self.refresh_drives.notify_one();
        result
    }

    pub(super) async fn navigate(&self, h: &HeldJob, source: DriveSource, run: u32, report: &mut PassReport) -> PassEnd {
        const LOG: &str = "worker::optical::navigation";
        let Some(inv) = self.inventory.clone() else { return PassEnd::PassReaderUnavailable };
        // The read looks at its stop between chunks; each look counts as
        // progress, so a read blocked on the device stalls.
        let steps = Arc::new(AtomicU64::new(0));
        let (counted, noted) = (steps.clone(), self.navigation_noted(h, run, LOG));
        let work = Work::blocking(move |stop| {
            let looked = || {
                counted.fetch_add(1, Ordering::Relaxed);
                stop.is_cancelled()
            };
            inv.navigation_noting(&source, looked, noted)
        });
        let read = self.supervise_work(h, "the drive's navigation read", work, &CancellationToken::new(), None, || [steps.load(Ordering::Relaxed), 0]).await;
        let data = match read.map_err(Unread::from).flatten() {
            Ok(bytes) => Bytes::from(bytes),
            Err(unread) => {
                let end = unread.end;
                self.ended_without_reader(h, run, LOG, end, Why::Navigation(unread), report);
                return end;
            }
        };
        self.send_frame(h, run, LOG, Target::Navigation { run }, data, Why::NavigationUpload, report).await
    }

    /// One line for each file with contents of a navigation read: at debug
    /// level for one read whole, a warning for one that could not be read,
    /// of which at most [`MAX_UNREAD_LINES`] are told.
    pub(super) fn navigation_noted(&self, h: &HeldJob, run: u32, target: &'static str) -> impl Fn(Noted<'_>) + Send + 'static {
        let (log, job) = (self.log.clone(), h.job.clone());
        let unread = std::cell::Cell::new(0_usize);
        move |noted| match noted {
            Noted::Read { path, length } => {
                if log.enabled(Level::Debug) {
                    log.job(Level::Debug, target, &job, Some(run), format!("read {path}, {length} bytes"));
                }
            }
            Noted::Unread(fault) => {
                let told = unread.get();
                if told < MAX_UNREAD_LINES {
                    log.job(Level::Warn, target, &job, Some(run), unread_line(fault));
                } else if told == MAX_UNREAD_LINES {
                    log.job(Level::Warn, target, &job, Some(run), "more files could not be read, each not told");
                }
                unread.set(told.saturating_add(1));
            }
        }
    }

    /// Send `data`, the whole of what a pass made, as `target`.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn send_frame(
        &self,
        h: &HeldJob,
        run: u32,
        log: &'static str,
        target: Target,
        data: Bytes,
        why: impl FnOnce(UploadError) -> Why,
        report: &mut PassReport,
    ) -> PassEnd {
        if h.cancel.is_cancelled() {
            return PassEnd::PassCancelled;
        }
        match self.upload_bytes(h, target, data).await {
            Ok(()) => PassEnd::PassDone,
            Err(_) if h.cancel.is_cancelled() => PassEnd::PassCancelled,
            Err(error) => {
                let end = PassEnd::PassUploadFailed;
                self.ended_without_reader(h, run, log, end, why(error), report);
                end
            }
        }
    }

    // Navigation and menu pages are already bounded and in memory.
    // Reuse slices directly, without creating a second copy in scratch.
    pub(super) async fn upload_bytes(&self, h: &HeldJob, target: Target, data: Bytes) -> Result<(), UploadError> {
        let limit = self.cfg.timeouts.pass_stall.max(Duration::from_secs(1));
        let mut crc = crc64(&[]);
        for start in (0..data.len()).step_by(UPLOAD_BLOCK) {
            let chunk = data.slice(start..(start + UPLOAD_BLOCK).min(data.len()));
            let block_crc = crc64(&chunk);
            crc = crc_turbo::checksum_combine(crc_turbo::CrcAlgorithm::Crc64Nvme, crc, block_crc, chunk.len() as u64);
            let block = Block { offset: start as u64, data: chunk, crc: block_crc };
            self.links.put_block(&h.job, target, block, &h.cancel, limit).await?;
        }
        self.links.finish(&h.job, target, data.len() as u64, crc, &h.cancel, limit).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    /// Every path under `root` with its length and last write, so a write
    /// anywhere below it shows.
    fn tree(root: &Path) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
        let mut out = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(dir) = pending.pop() {
            let meta = std::fs::symlink_metadata(&dir).unwrap();
            out.push((dir.clone(), meta.len(), meta.modified().unwrap()));
            if meta.is_dir() {
                for entry in std::fs::read_dir(&dir).unwrap() {
                    pending.push(entry.unwrap().path());
                }
            }
        }
        out.sort();
        out
    }

    /// A stand-in reader executable that leaves `ran` behind when started.
    #[cfg(unix)]
    fn marking(dir: &Path, name: &str) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let (exe, ran) = (dir.join(name), dir.join(format!("{name}.ran")));
        std::fs::write(&exe, format!("#!/bin/sh\ntouch '{}'\n", ran.display())).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        (exe, ran)
    }

    #[cfg(unix)]
    #[test]
    fn with_disc_reading_off_no_reader_exists_and_checks_never_start_one() {
        let dir = crate::testutil::temp("readers");
        let (makemkv, makemkv_ran) = marking(&dir, "makemkvcon");
        let (_, helper_ran) = marking(&dir, scryer_transcode_optical::reader::freemkv::HELPER);
        // No key file: FreeMKV is still there and ready.
        let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), dir.join("missing-ffmpeg"));
        cfg.optical.makemkv = Some(makemkv.clone());
        cfg.optical.makemkv_registered = true;
        // Off: no inventory, so no adapter that could start anything.
        assert!(inventory(&cfg.optical, &HandedKeys::default(), &KeyHome::default()).is_none());
        // On: every reader, from the worker's arguments and its own folder.
        let worker = dir.join("scryer-transcode-worker");
        let (found, titles) = readers(&cfg.optical, Some(&worker), &HandedKeys::default(), &KeyHome::default(), makemkv.clone());
        use scryer_transcode_command::ReaderKind;
        assert_eq!(found.iter().map(|r| r.kind()).collect::<Vec<_>>(), [ReaderKind::DvdCss, ReaderKind::FreeMkv, ReaderKind::MakeMkv]);
        // MakeMKV alone reads chosen titles.
        assert_eq!(scryer_transcode_optical::reader::titles::TitleReader::kind(&*titles), ReaderKind::MakeMkv);
        for reader in &found {
            assert_eq!(reader.check().version, None);
        }
        let ready = found[0].check();
        assert!(ready.ready && ready.missing == scryer_transcode_link::checkin::ReaderMissing::None, "libdvdcss needs nothing");
        assert!(found[1].check().ready, "the helper beside the worker, with no key file");
        assert_eq!(found[1].check().missing, scryer_transcode_link::checkin::ReaderMissing::Keys);
        // The key file a release ships beside the worker is enough.
        std::fs::write(dir.join(scryer_transcode_optical::reader::freemkv::SHIPPED_KEYS), b"; synthetic key file\n").unwrap();
        assert_eq!(found[1].check().missing, scryer_transcode_link::checkin::ReaderMissing::None);
        assert!(!makemkv_ran.exists() && !helper_ran.exists(), "a check started a reader");
        // No makemkvcon found: MakeMKV is listed, missing its executable.
        let (absent, _) = readers(&cfg.optical, Some(&worker), &HandedKeys::default(), &KeyHome::default(), dir.join("absent").join("makemkvcon"));
        assert_eq!(absent[2].check().missing, scryer_transcode_link::checkin::ReaderMissing::Executable);
        assert!(!absent[2].check().ready);
        assert!(absent[0].check().ready, "libdvdcss needs no other program");
    }

    #[cfg(unix)]
    #[test]
    fn a_managed_worker_finds_the_helper_in_its_own_folder_and_nowhere_else() {
        use scryer_transcode_optical::reader::freemkv::HELPER;
        let dir = crate::testutil::temp("managed-layout");
        let install = dir.join("managed-transcode-worker").join("scryer-transcode-worker-0.0.0");
        let elsewhere = dir.join("bin");
        std::fs::create_dir_all(&install).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let worker = install.join("scryer-transcode-worker");
        let (_, elsewhere_ran) = marking(&elsewhere, HELPER);
        let cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), dir.join("missing-ffmpeg"));
        let makemkv = dir.join("absent").join("makemkvcon");
        // A helper only in another folder (as on PATH) is not used.
        let (found, _) = readers(&cfg.optical, Some(&worker), &HandedKeys::default(), &KeyHome::default(), makemkv.clone());
        assert_eq!(found[1].check().missing, scryer_transcode_link::checkin::ReaderMissing::Executable);
        assert!(!found[1].check().ready);
        // The helper the release puts beside the worker is.
        let (_, beside_ran) = marking(&install, HELPER);
        let (found, _) = readers(&cfg.optical, Some(&worker), &HandedKeys::default(), &KeyHome::default(), makemkv);
        assert!(found[1].check().ready, "the helper beside the managed worker");
        assert!(!beside_ran.exists() && !elsewhere_ran.exists(), "a check started a reader");
    }

    #[tokio::test]
    async fn left_to_the_worker_discs_are_read_where_a_drive_is() {
        use DiscReading::{Off, On, WhereADriveIs};
        for (reading, drive, on) in
            [(On, true, true), (On, false, true), (Off, true, false), (Off, false, false), (WhereADriveIs, true, true), (WhereADriveIs, false, false)]
        {
            let dir = crate::testutil::temp("disc-reading-choice");
            let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), dir.join("missing-ffmpeg"));
            cfg.optical.reading = reading;
            // An empty drive, or no drive.
            cfg.optical.fake = Some(if drive { dir.join("slot") } else { dir.join("no-drive").join("slot") });
            let stop = CancellationToken::new();
            let worker = Worker::new(cfg, Logger::quiet(), stop.clone()).await.unwrap();
            assert_eq!(worker.inventory.is_some(), on, "{reading:?}, drive: {drive}");
            assert_eq!(worker.checkin().await.optical_off, !on, "{reading:?}, drive: {drive}");
            stop.cancel();
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn makemkv_that_is_not_wanted_is_no_reader_and_nothing_overrides_that() {
        use scryer_transcode_command::ReaderKind;
        let dir = crate::testutil::temp("no-makemkv");
        let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), dir.join("missing-ffmpeg"));
        cfg.optical.makemkv_registered = true;
        let keyed = KeyHome::default();
        keyed.set(Some((dir.clone(), scryer_transcode_link::checkin::Registration::Core)));
        for no_makemkv in [false, true] {
            cfg.optical.no_makemkv = no_makemkv;
            let (found, makemkv) = readers(&cfg.optical, Some(&dir.join("worker")), &HandedKeys::default(), &keyed, dir.join("makemkvcon"));
            let kinds: Vec<_> = found.iter().map(|r| r.kind()).collect();
            let all = [ReaderKind::DvdCss, ReaderKind::FreeMkv, ReaderKind::MakeMkv];
            assert_eq!(kinds, if no_makemkv { &all[..2] } else { &all[..] });
            if no_makemkv {
                assert!(!makemkv.registered(), "its library is not used for a menu either");
            }
        }
        // Nor does the check-in name it.
        cfg.optical.reading = DiscReading::On;
        cfg.optical.fake = Some(dir.join("slot"));
        cfg.optical.fake_readers = Some([ReaderKind::FreeMkv, ReaderKind::MakeMkv].map(crate::config::FakeReader::new).to_vec());
        let said = inventory(&cfg.optical, &HandedKeys::default(), &keyed).unwrap().checkin();
        assert_eq!(said.readers.iter().map(|r| r.kind).collect::<Vec<_>>(), [ReaderKind::FreeMkv]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn optical_requires_both_opt_in_and_an_allowed_drive_and_idle_checks_are_quiet() {
        let dir = crate::testutil::temp("inventory");
        let slot = dir.join("slot");
        let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), dir.join("missing-ffmpeg"));
        cfg.optical.fake = Some(slot.clone());
        assert!(inventory(&cfg.optical, &HandedKeys::default(), &KeyHome::default()).is_none());
        cfg.optical.reading = DiscReading::On;
        cfg.optical.drives.push(dir.join("other"));
        assert!(inventory(&cfg.optical, &HandedKeys::default(), &KeyHome::default()).unwrap().checkin().drives.is_empty());
        cfg.optical.drives.push(slot.clone());
        let stop = CancellationToken::new();
        tokio::time::timeout(Duration::from_secs(60), async {
            let worker = Worker::new(cfg, Logger::quiet(), stop.clone()).await.unwrap();
            let inv = worker.inventory.as_ref().unwrap();
            // The drives are first read when the worker runs, not when it
            // is made.
            worker.refresh_inventory(inv).await;
            let before = worker.checkin().await;
            let initial = tree(&dir);
            for _ in 0..5 {
                worker.refresh_inventory(inv).await;
            }
            let after = worker.checkin().await;
            assert_eq!(before.rev, after.rev);
            assert_eq!(before.optical, after.optical);
            assert_eq!(after.optical.unwrap().drives[0].state, DriveState::Empty);
            assert_eq!(tree(&dir), initial, "an idle drive check wrote nothing");
            assert!(!worker.cfg.state.exists());
            assert!(!slot.exists());
            stop.cancel();
        })
        .await
        .expect("idle drive refresh");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A disc is read only with Scryer's own ffmpeg at the level that work
    /// needs, and ejected with any.
    #[tokio::test]
    async fn a_drive_job_needs_scryers_ffmpeg_and_an_eject_does_not() {
        use scryer_transcode_command::ForkLevel;
        use scryer_transcode_link::checkin::FfmpegSource;
        use scryer_transcode_link::messages::NoticeReader;

        let dir = crate::testutil::temp("drive-build");
        let slot = dir.join("slot");
        std::fs::create_dir_all(slot.join("BDMV")).unwrap();
        let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), dir.join("missing-ffmpeg"));
        cfg.optical.reading = DiscReading::On;
        cfg.optical.fake = Some(slot);
        let stop = CancellationToken::new();
        tokio::time::timeout(Duration::from_secs(60), async {
            let worker = Worker::new(cfg, Logger::quiet(), stop.clone()).await.unwrap();
            let (tx, mut rx) = mpsc::channel(8);
            *worker.notices.locked() = Some(tx);
            let mut notices = NoticeReader::default();
            let inv = worker.inventory.clone().unwrap();
            worker.refresh_inventory(&inv).await;
            let drive = worker.facts.locked().optical.as_ref().unwrap().drives[0].clone();
            assert_eq!(drive.state, DriveState::Ready);
            let source = DriveSource { drive: drive.id.clone(), generation: drive.generation, fingerprint: None };
            let job = |name: &str| Push::Job {
                title: None,
                kept: None,
                job: name.into(),
                resource: Some(super::super::menu_work::drive_key(&source.drive)),
                handle: String::new(),
                size: 0,
                prefetch: vec![],
                slice_units: None,
                drive: Some(source.clone()),
            };
            let of = |fork: Option<u32>| Ffmpeg { found: true, fork: fork.map(ForkLevel), ..Ffmpeg::missing(FfmpegSource::Path) };
            let level = ForkLevel::DISC_AND_MENU_WORK.0;
            for (name, ffmpeg, reason) in [
                ("probing", None, JobRefusal::ResourceUnavailable),
                ("outside", Some(of(None)), JobRefusal::FfmpegBuild),
                ("older", Some(of(Some(level - 1))), JobRefusal::FfmpegBuild),
            ] {
                worker.facts.locked().probed.ffmpeg = ffmpeg;
                worker.on_job_push(job(name), Bytes::new()).await;
                notices.feed(&rx.recv().await.unwrap());
                assert_eq!(notices.next_notice().unwrap(), Some(Notice::JobRefused { job: name.into(), reason, held: None }));
            }
            worker.on_job_push(Push::Eject { drive: drive.id.clone(), generation: drive.generation, request: "out".into() }, Bytes::new()).await;
            notices.feed(&rx.recv().await.unwrap());
            assert!(matches!(notices.next_notice().unwrap(), Some(Notice::Ejected { request, ok: true, .. }) if request == "out"));
            worker.refresh_inventory(&inv).await;
            worker.facts.locked().probed.ffmpeg = Some(of(Some(level)));
            worker.on_job_push(job("taken"), Bytes::new()).await;
            assert!(worker.held.locked().job("taken").is_some());
            stop.cancel();
        })
        .await
        .expect("each push was answered");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A navigation read that fails says what failed once in the log and
    /// typed in the report; one that works says at debug level what it read.
    #[tokio::test]
    async fn a_failed_navigation_read_says_what_failed_in_the_log_and_the_report() {
        use scryer_transcode_link::navigation_fault::{NavigationFault, NavigationFaultKind};
        use scryer_transcode_link::read_cause::{ReadCause, ReadCauseKind};

        let dir = crate::testutil::temp("navigation-fault");
        let slot = dir.join("slot");
        let video = slot.join("VIDEO_TS");
        std::fs::create_dir_all(&video).unwrap();
        std::fs::write(video.join("VIDEO_TS.IFO"), b"ifo").unwrap();
        std::fs::write(video.join("VTS_01_1.VOB"), b"movie").unwrap();
        // Windows makes a name like this only at a verbatim path, which its
        // canonical ones are; a colon would name a stream of another file.
        let refused = std::fs::canonicalize(&video).unwrap().join("bad.");
        std::fs::write(&refused, b"").unwrap();
        let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), dir.join("missing-ffmpeg"));
        cfg.optical.reading = DiscReading::On;
        cfg.optical.fake = Some(slot);
        let stop = CancellationToken::new();
        let log = Logger::quiet();
        log.set_core_level(Level::Debug);
        tokio::time::timeout(Duration::from_secs(60), async {
            let worker = Worker::new(cfg, log.clone(), stop.clone()).await.unwrap();
            let inv = worker.inventory.clone().unwrap();
            worker.refresh_inventory(&inv).await;
            let drive = worker.facts.locked().optical.as_ref().unwrap().drives[0].clone();
            let source = DriveSource { drive: drive.id.clone(), generation: drive.generation, fingerprint: None };
            worker.hold("drive:slot", "nav".into(), JobSource::Drive(source.clone()));
            let h = worker.held.locked().job("nav").unwrap();
            let lines = || {
                let of_job = |r: &scryer_transcode_link::log::Record| (r.job.as_deref(), r.run) == (Some("nav"), Some(1));
                log.peek_batch().records.into_iter().filter(of_job).map(|r| (r.level, r.message)).collect::<Vec<_>>()
            };

            let mut report = unfinished(PassEnd::PassCancelled);
            let end = worker.navigate(&h, source.clone(), 1, &mut report).await;
            assert_eq!(end, PassEnd::PassDiscUnreadable);
            let line = "the drive's navigation read ended PASS_DISC_UNREADABLE: a name is refused, VIDEO_TS/bad. (NAV_NAME_REFUSED)";
            assert_eq!(lines().into_iter().filter(|(level, _)| *level == Level::Warn).collect::<Vec<_>>(), [(Level::Warn, line.to_owned())]);
            assert_eq!(report.detail, line);
            assert_eq!(report.read_cause, Some(ReadCause::new(ReadCauseKind::NavigationFailed)));
            assert_eq!(report.navigation_fault, Some(NavigationFault::new(NavigationFaultKind::NameRefused).naming("VIDEO_TS/bad.")));

            std::fs::remove_file(refused).unwrap();
            let noted = worker.navigation_noted(&h, 1, "worker::optical::navigation");
            assert!(inv.navigation_noting(&source, || false, noted).is_ok());
            let read: Vec<_> = lines().into_iter().filter(|(_, line)| line.starts_with("read ")).collect();
            assert_eq!(read, [(Level::Debug, "read VIDEO_TS/VIDEO_TS.IFO, 3 bytes".to_owned())]);

            // The disc was told of once, when the drive was first looked at.
            worker.refresh_inventory(&inv).await;
            let inserted = || log.peek_batch().records.into_iter().filter(|r| r.message.starts_with("disc inserted")).map(|r| (r.level, r.message));
            assert_eq!(inserted().collect::<Vec<_>>(), [(Level::Info, insertion_line(&drive))]);
            stop.cancel();
        })
        .await
        .expect("the navigation read ended");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_disc_is_inserted_once_for_each_generation() {
        let drive = |state, generation| Drive {
            id: "slot".into(),
            state,
            generation,
            formats: vec![DiscFormat::Dvd],
            label: Some("SYNTHETIC".into()),
            disc_kind: None,
        };
        let had = |drive| Optical { drives: vec![drive], ..Inventory::default().checkin() };
        let ready = drive(DriveState::Ready, 2);
        assert!(inserted(None, &ready));
        for (before, is) in [(DriveState::Empty, true), (DriveState::Loading, true), (DriveState::Ready, false), (DriveState::Reading, false)] {
            assert_eq!(inserted(Some(&had(drive(before, 2))), &ready), is, "{before:?}");
        }
        assert!(inserted(Some(&had(drive(DriveState::Ready, 1))), &ready));
        assert!(!inserted(None, &drive(DriveState::Empty, 2)));
        assert_eq!(insertion_line(&ready), "disc inserted: drive slot, generation 2, format DVD");
    }

    /// A line for each file that could not be read, up to the bound; and
    /// none of them ends a read whose other twin is there.
    #[cfg(unix)]
    #[tokio::test]
    async fn each_unread_file_of_a_disc_is_logged() {
        use scryer_transcode_link::navigation_fault::{NavigationFault, NavigationFaultKind};
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::testutil::temp("navigation-twins");
        let slot = dir.join("slot");
        let video = slot.join("VIDEO_TS");
        std::fs::create_dir_all(&video).unwrap();
        let names = ["VIDEO_TS.BUP", "VIDEO_TS.IFO", "VTS_01_0.BUP", "VTS_01_0.IFO"];
        for name in names {
            std::fs::write(video.join(name), b"ifo").unwrap();
        }
        let refuse = |name: &str| std::fs::set_permissions(video.join(name), std::fs::Permissions::from_mode(0o000)).unwrap();
        refuse(names[0]);
        refuse(names[3]);
        let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), dir.join("missing-ffmpeg"));
        cfg.optical.reading = DiscReading::On;
        cfg.optical.fake = Some(slot);
        let stop = CancellationToken::new();
        let log = Logger::quiet();
        tokio::time::timeout(Duration::from_secs(60), async {
            let worker = Worker::new(cfg, log.clone(), stop.clone()).await.unwrap();
            let inv = worker.inventory.clone().unwrap();
            worker.refresh_inventory(&inv).await;
            let drive = worker.facts.locked().optical.as_ref().unwrap().drives[0].clone();
            let source = DriveSource { drive: drive.id.clone(), generation: drive.generation, fingerprint: None };
            worker.hold("drive:slot", "nav".into(), JobSource::Drive(source.clone()));
            let h = worker.held.locked().job("nav").unwrap();
            let warned = |run| {
                let of_run = move |r: &scryer_transcode_link::log::Record| r.level == Level::Warn && r.run == Some(run);
                log.peek_batch().records.into_iter().filter(of_run).map(|r| r.message).collect::<Vec<_>>()
            };
            // Root opens anything; there is nothing to see then.
            if std::fs::File::open(video.join(names[0])).is_err() {
                let line = |name: &str| format!("the drive's navigation read goes on: a file could not be opened, VIDEO_TS/{name} of 3 bytes (NAV_FILE_NOT_OPENED, IO_PERMISSION_DENIED {})", libc::EACCES);
                let noted = worker.navigation_noted(&h, 1, "worker::optical::navigation");
                assert!(inv.navigation_noting(&source, || false, noted).is_ok());
                assert_eq!(warned(1), [line(names[0]), line(names[3])]);

                refuse(names[2]);
                let mut report = unfinished(PassEnd::PassCancelled);
                assert_eq!(worker.navigate(&h, source.clone(), 2, &mut report).await, PassEnd::PassDiscUnreadable);
                assert_eq!(warned(2), [line(names[0]), line(names[2]), line(names[3]), report.detail.clone()]);
                assert_eq!(report.navigation_fault.unwrap().file.as_deref(), Some("VIDEO_TS/VTS_01_0.BUP"));
            }
            let noted = worker.navigation_noted(&h, 3, "worker::optical::navigation");
            for _ in 0..MAX_UNREAD_LINES + 5 {
                noted(Noted::Unread(&NavigationFault::new(NavigationFaultKind::FileNotRead)));
            }
            assert_eq!(warned(3).len(), MAX_UNREAD_LINES + 1);
            stop.cancel();
        })
        .await
        .expect("the navigation reads ended");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A drive read blocked on the device stalls, and the drive stays held
    /// until the read has ended.
    #[tokio::test]
    async fn a_blocked_drive_read_stalls_and_holds_its_drive_until_it_ends() {
        let dir = crate::testutil::temp("drive-stall");
        let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), dir.join("missing-ffmpeg"));
        cfg.timeouts.pass_stall = Duration::from_millis(50);
        cfg.timeouts.stop_wait = Duration::from_millis(10);
        let stop = CancellationToken::new();
        tokio::time::timeout(Duration::from_secs(60), async {
            let worker = Worker::new(cfg, Logger::quiet(), stop.clone()).await.unwrap();
            let source = DriveSource { drive: "slot".into(), generation: 1, fingerprint: None };
            worker.hold("drive:slot", "nav".into(), JobSource::Drive(source));
            let h = worker.held.locked().job("nav").unwrap();
            let (release, blocked) = std::sync::mpsc::channel::<()>();
            let work = Work::blocking(move |_| blocked.recv().is_ok());
            let end = worker.supervise_work(&h, "the drive read", work, &CancellationToken::new(), None, || [0, 0]).await;
            assert_eq!(end, Err(PassEnd::PassStopTimedOut));
            let stuck = h.stuck.locked().take().expect("the read is held");
            assert_eq!(stuck.what, "the drive read");
            release.send(()).unwrap();
            stuck.ended.await;
            stop.cancel();
        })
        .await
        .expect("the stalled read was held and ended");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn the_drive_poll_finds_an_inserted_disc_by_itself() {
        let dir = crate::testutil::temp("drive-poll");
        let slot = dir.join("slot");
        let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), dir.join("missing-ffmpeg"));
        cfg.optical.reading = DiscReading::On;
        cfg.optical.fake = Some(slot.clone());
        cfg.intervals.drive_poll = Duration::from_millis(10);
        let stop = CancellationToken::new();
        tokio::time::timeout(Duration::from_secs(60), async {
            let worker = Worker::new(cfg, Logger::quiet(), stop.clone()).await.unwrap();
            let inv = worker.inventory.clone().unwrap();
            worker.refresh_inventory(&inv).await;
            let state = |w: &Worker| w.facts.locked().optical.as_ref().map(|o| o.drives[0].state);
            assert_eq!(state(&worker), Some(DriveState::Empty));
            let watcher = tokio::spawn({
                let worker = worker.clone();
                async move { worker.watch_drives(inv).await }
            });
            std::fs::create_dir_all(slot.join("BDMV")).unwrap();
            // Nothing but the poll looks at the drive: the change is the
            // watcher's own.
            while state(&worker) != Some(DriveState::Ready) {
                worker.facts_changed.notified().await;
            }
            stop.cancel();
            watcher.await.unwrap();
        })
        .await
        .expect("the poll saw the disc");
        let _ = std::fs::remove_dir_all(dir);
    }
}
