//! A DVD read through libdvdcss, which is compiled into the program from
//! `vendor/`: no library is loaded and none has to be installed. [`Dvd`] is
//! the whole of it that is used.
//!
//! The drive is authenticated when it is opened and the disc's key taken from
//! it. Each title set's key is taken when it is asked for
//! ([`Dvd::seek_to_title`]), and sectors are read descrambled with the one last
//! taken. A disc that is not scrambled is read as it is.
//!
//! The library would take settings from the environment and keep keys in a
//! folder of the user's home. It does neither here: it is told it has no
//! settings and no such folder (`shim.c`). The keys of a disc are held in
//! memory for as long as its [`Dvd`] is, which has all the use there is of
//! them; a key is taken in well under a second, and there is nothing on the
//! disk to keep, protect or clean up.
use std::ffi::{CStr, CString};
use std::marker::PhantomData;
use std::path::Path;
use std::ptr::NonNull;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// A DVD's sector.
pub const SECTOR: usize = 2048;

/// The most sectors read to find a title's key when the drive does not hand
/// it out: 32 MiB. A scrambled title gives it up within a few pictures, and a
/// slow drive has read that much in well under a minute.
const KEY_SEARCH: i32 = 16 << 10;

/// The parts of `dvdcss/dvdcss.h` and `shim.c` that are used.
mod raw {
    use std::ffi::{c_char, c_int, c_void};

    /// `struct dvdcss_s`, which is the library's own.
    #[repr(C)]
    pub(super) struct Handle {
        _opaque: [u8; 0],
    }

    /// `DVDCSS_NOFLAGS`.
    pub(super) const NO_FLAGS: c_int = 0;

    unsafe extern "C" {
        pub(super) fn dvdcss_close(dvdcss: *mut Handle) -> c_int;
        pub(super) fn dvdcss_seek(dvdcss: *mut Handle, block: c_int, flags: c_int) -> c_int;
        pub(super) fn dvdcss_is_scrambled(dvdcss: *mut Handle) -> c_int;
        pub(super) fn dvdcss_error(dvdcss: *mut Handle) -> *const c_char;

        /// `dvdcss_open`, and the system's error when it fails.
        pub(super) fn scryer_dvdcss_open(target: *const c_char, error: *mut c_int) -> *mut Handle;
        /// `dvdcss_read` with `DVDCSS_READ_DECRYPT`, and the system's error
        /// when it fails.
        pub(super) fn scryer_dvdcss_read(dvdcss: *mut Handle, buffer: *mut c_void, blocks: c_int, error: *mut c_int) -> c_int;
        /// `dvdcss_seek` with `DVDCSS_SEEK_KEY`, reading at most `budget`
        /// blocks for the key.
        pub(super) fn scryer_dvdcss_seek_key(dvdcss: *mut Handle, block: c_int, budget: c_int) -> c_int;
    }
}

/// Why a DVD was not read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// The path is empty or holds what the library cannot be given.
    BadPath,
    /// The drive was not opened. The system's error, where it gave one.
    NotOpened { os: Option<i32> },
    /// No disc has a sector of this number.
    OutOfReach { sector: u64 },
    /// The key of the title at this sector was not to be had, from the drive
    /// or from the title: the authentication failed, or its sectors did not
    /// give it up.
    KeyNotFound { sector: u64 },
    /// The place was not found on the disc.
    NotSought { sector: u64 },
    /// The drive did not read the sector. The system's error, where it gave
    /// one.
    NotRead { sector: u64, os: Option<i32> },
}

impl Fault {
    /// Its name, for a log.
    pub const fn code(self) -> &'static str {
        match self {
            Self::BadPath => "DVDCSS_BAD_PATH",
            Self::NotOpened { .. } => "DVDCSS_NOT_OPENED",
            Self::OutOfReach { .. } => "DVDCSS_OUT_OF_REACH",
            Self::KeyNotFound { .. } => "DVDCSS_KEY_NOT_FOUND",
            Self::NotSought { .. } => "DVDCSS_NOT_SOUGHT",
            Self::NotRead { .. } => "DVDCSS_NOT_READ",
        }
    }

    /// The system's error, where there is one.
    pub const fn os(self) -> Option<i32> {
        match self {
            Self::NotOpened { os } | Self::NotRead { os, .. } => os,
            Self::BadPath | Self::OutOfReach { .. } | Self::KeyNotFound { .. } | Self::NotSought { .. } => None,
        }
    }
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())?;
        match self.os() {
            Some(os) => write!(f, " (system error {os})"),
            None => Ok(()),
        }
    }
}

impl std::error::Error for Fault {}

/// The library keeps some of what it works with for the whole process, while
/// it opens and closes a disc and while it takes a key. Those run one at a
/// time.
fn alone() -> MutexGuard<'static, ()> {
    static LIBRARY: Mutex<()> = Mutex::new(());
    // It guards no data of ours that a panic could have left half done.
    LIBRARY.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the library is given for `path`.
fn target(path: &Path) -> Result<CString, Fault> {
    #[cfg(unix)]
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str());
    #[cfg(not(unix))]
    let bytes = path.to_str().ok_or(Fault::BadPath)?.as_bytes();
    // Given no name it would look for a drive of its own choice.
    if bytes.is_empty() { Err(Fault::BadPath) } else { CString::new(bytes).map_err(|_| Fault::BadPath) }
}

/// A DVD, opened to be read. Dropping it closes the drive.
pub struct Dvd {
    handle: NonNull<raw::Handle>,
    /// The sector read next.
    at: u64,
    /// The library's handle is one thread's.
    _here: PhantomData<*mut ()>,
}

impl Dvd {
    /// Open the drive `path` names: its block device on Linux, its raw device
    /// (`/dev/rdiskN`) on macOS, its letter (`E:`) on Windows. The image of a
    /// disc in a file is read too. Blocks while the drive is authenticated.
    pub fn open(path: &Path) -> Result<Self, Fault> {
        let target = target(path)?;
        let mut error = 0;
        let _alone = alone();
        // SAFETY: a string that ends in a zero and a place for an int, both
        // alive for the call. The library copies the string and keeps neither
        // pointer. Its shared state is this thread's while the lock is held.
        let handle = unsafe { raw::scryer_dvdcss_open(target.as_ptr(), &raw mut error) };
        let handle = NonNull::new(handle).ok_or(Fault::NotOpened { os: (error != 0).then_some(error) })?;
        Ok(Self { handle, at: 0, _here: PhantomData })
    }

    /// Whether the disc is protected. A file is always said to be: only a
    /// drive can tell.
    pub fn is_scrambled(&self) -> bool {
        // SAFETY: the handle is open until `self` is dropped; the call reads
        // one field of it.
        unsafe { raw::dvdcss_is_scrambled(self.handle.as_ptr()) != 0 }
    }

    /// Read next from `sector`, with the key there is.
    pub fn seek(&mut self, sector: u64) -> Result<(), Fault> {
        let block = i32::try_from(sector).map_err(|_| Fault::OutOfReach { sector })?;
        // SAFETY: the handle is open and used by nobody else (`&mut self`).
        let at = unsafe { raw::dvdcss_seek(self.handle.as_ptr(), block, raw::NO_FLAGS) };
        self.sought(at, block, sector, Fault::NotSought { sector })
    }

    /// Read next from `sector`, where a title set's menu or its titles start,
    /// with the key those are scrambled with.
    pub fn seek_to_title(&mut self, sector: u64) -> Result<(), Fault> {
        let block = i32::try_from(sector).map_err(|_| Fault::OutOfReach { sector })?;
        let _alone = alone();
        // SAFETY: the handle is open and used by nobody else (`&mut self`).
        // The bound on the search and what the library shares are this
        // thread's while the lock is held.
        let at = unsafe { raw::scryer_dvdcss_seek_key(self.handle.as_ptr(), block, KEY_SEARCH) };
        self.sought(at, block, sector, Fault::KeyNotFound { sector })
    }

    fn sought(&mut self, at: i32, block: i32, sector: u64, fault: Fault) -> Result<(), Fault> {
        if at != block {
            return Err(fault);
        }
        self.at = sector;
        Ok(())
    }

    /// Read into `sectors` from the place sought, descrambled with the key last
    /// taken, and tell how many were: fewer at the end of the disc, none past
    /// it. Seek again after an error. A sector there is no key for comes as the
    /// disc has it.
    pub fn read(&mut self, sectors: &mut [[u8; SECTOR]]) -> Result<usize, Fault> {
        // A longer one is read in part. No sector's place overflows either.
        let blocks = i32::try_from(sectors.len()).unwrap_or(i32::MAX).min(1 << 16);
        if blocks == 0 {
            return Ok(0);
        }
        let mut error = 0;
        // SAFETY: the handle is open and used by nobody else (`&mut self`).
        // The buffer is alive, borrowed for the call alone, and has at least
        // `blocks` blocks of the library's 2048 bytes, the most it writes; the
        // int is alive too. Neither pointer is kept.
        let read = unsafe { raw::scryer_dvdcss_read(self.handle.as_ptr(), sectors.as_mut_ptr().cast(), blocks, &raw mut error) };
        let read = usize::try_from(read).map_err(|_| Fault::NotRead { sector: self.at, os: (error != 0).then_some(error) })?;
        let read = read.min(sectors.len());
        self.at = self.at.saturating_add(read as u64);
        Ok(read)
    }

    /// The last thing the library said went wrong, for a log and nothing else.
    pub fn said(&self) -> String {
        // SAFETY: the handle is open; the library gives a string constant of
        // its own, which ends in a zero and lives as long as the program.
        let text = unsafe { raw::dvdcss_error(self.handle.as_ptr()) };
        if text.is_null() {
            return String::new();
        }
        // SAFETY: as above, and it is not null.
        unsafe { CStr::from_ptr(text) }.to_string_lossy().into_owned()
    }
}

impl Drop for Dvd {
    fn drop(&mut self) {
        let _alone = alone();
        // SAFETY: the handle is open, closed only here, and not used after.
        // What the library shares is this thread's while the lock is held.
        unsafe { raw::dvdcss_close(self.handle.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A file of `sectors`, gone when dropped.
    struct Image(PathBuf);

    impl Image {
        fn new(sectors: &[[u8; SECTOR]]) -> Self {
            static MADE: AtomicU32 = AtomicU32::new(0);
            let name = format!("scryer-dvdcss-{}-{}.iso", std::process::id(), MADE.fetch_add(1, Ordering::Relaxed));
            let at = std::env::temp_dir().join(name);
            std::fs::write(&at, sectors.as_flattened()).unwrap();
            Self(at)
        }
    }

    impl Drop for Image {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// A sector of the file system: no pack.
    fn plain(number: u8) -> [u8; SECTOR] {
        [number.wrapping_add(1); SECTOR]
    }

    /// A clear pack of video, or one that says it is scrambled.
    fn pack(number: u8, scrambled: bool) -> [u8; SECTOR] {
        let mut pack = [number; SECTOR];
        pack[..14].copy_from_slice(&[0, 0, 1, 0xba, 0x44, 0, 4, 0, 4, 1, 1, 0x89, 0xc3, 0xf8]);
        pack[14..21].copy_from_slice(&[0, 0, 1, 0xe0, 0x07, 0xec, if scrambled { 0x91 } else { 0x81 }]);
        pack
    }

    /// Four sectors of the file system, and a title of four from the fifth on.
    fn disc(scrambled: bool) -> Vec<[u8; SECTOR]> {
        (0..4).map(plain).chain((4..8).map(|n| pack(n, scrambled))).chain([plain(8)]).collect()
    }

    #[test]
    fn a_clear_disc_is_read_as_it_is_with_and_without_a_key() {
        let disc = disc(false);
        let image = Image::new(&disc);
        let mut dvd = Dvd::open(&image.0).unwrap();
        assert!(dvd.is_scrambled(), "nobody can tell of a file");
        let mut read = [[0; SECTOR]; 3];
        assert_eq!(dvd.read(&mut read), Ok(3));
        assert!(read == disc[..3]);
        // On from there, back, and into the title by its key.
        assert_eq!(dvd.read(&mut read[..1]), Ok(1));
        assert!(read[0] == disc[3]);
        assert_eq!(dvd.seek(2), Ok(()));
        assert_eq!(dvd.read(&mut read), Ok(3));
        assert!(read == disc[2..5]);
        for _ in 0..2 {
            assert_eq!(dvd.seek_to_title(4), Ok(()));
            assert_eq!(dvd.read(&mut read), Ok(3));
            assert!(read == disc[4..7]);
        }
    }

    #[test]
    fn a_read_ends_with_the_disc() {
        let disc = disc(false);
        let image = Image::new(&disc);
        let mut dvd = Dvd::open(&image.0).unwrap();
        let mut read = [[0xee; SECTOR]; 4];
        assert_eq!(dvd.seek(7), Ok(()));
        assert_eq!(dvd.read(&mut read), Ok(2));
        assert!(read[..2] == disc[7..] && read[2..] == [[0xee; SECTOR]; 2]);
        assert_eq!(dvd.read(&mut read), Ok(0));
        assert_eq!(dvd.read(&mut []), Ok(0));
        assert_eq!(dvd.seek(0), Ok(()));
        assert_eq!(dvd.read(&mut read[..1]), Ok(1));
        assert!(read[0] == disc[0]);
    }

    /// Too few of them, and no pattern to find a key by: the search ends with
    /// the title, and says so.
    #[test]
    fn a_scrambled_title_that_gives_no_key_up_is_its_own_fault() {
        let disc = disc(true);
        let image = Image::new(&disc);
        let mut dvd = Dvd::open(&image.0).unwrap();
        assert_eq!(dvd.seek_to_title(4), Err(Fault::KeyNotFound { sector: 4 }));
        assert!(!dvd.said().is_empty());
        // The disc is still read, and its scrambled sectors come as they are.
        let mut read = [[0; SECTOR]; 2];
        assert_eq!(dvd.seek(3), Ok(()));
        assert_eq!(dvd.read(&mut read), Ok(2));
        assert!(read == disc[3..5]);
    }

    #[test]
    fn what_cannot_be_opened_or_reached_says_why() {
        let missing = std::env::temp_dir().join(format!("scryer-dvdcss-{}-none", std::process::id()));
        assert!(matches!(Dvd::open(&missing).err(), Some(Fault::NotOpened { os: Some(_) })));
        assert_eq!(Dvd::open(Path::new("")).err(), Some(Fault::BadPath));
        assert_eq!(Dvd::open(Path::new("a\0b")).err(), Some(Fault::BadPath));
        let image = Image::new(&disc(false));
        let mut dvd = Dvd::open(&image.0).unwrap();
        let sector = 1 << 31;
        assert_eq!(dvd.seek(sector), Err(Fault::OutOfReach { sector }));
        assert_eq!(dvd.seek_to_title(sector), Err(Fault::OutOfReach { sector }));
        assert_eq!(dvd.seek_to_title(100), Err(Fault::KeyNotFound { sector: 100 }), "past the end there is nothing to take one from");
    }

    /// A drive that fails a read is told from one at its end.
    #[cfg(unix)]
    #[test]
    fn a_failed_read_says_where_and_how() {
        // A folder is opened and not read.
        let mut dvd = Dvd::open(&std::env::temp_dir()).unwrap();
        assert!(matches!(dvd.read(&mut [[0; SECTOR]; 1]), Err(Fault::NotRead { sector: 0, os: Some(_) })));
    }

    /// Whatever the environment says and wherever the home is, no key is kept:
    /// the library is told that its folder is off.
    #[test]
    fn no_key_is_written_anywhere() {
        let folder = std::env::temp_dir().join(format!("scryer-dvdcss-{}-home", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir(&folder).unwrap();
        let image = Image::new(&disc(false));
        // Another process, whose environment is its own to set.
        let ran = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::a_clear_disc_is_read_as_it_is_with_and_without_a_key"])
            .env("HOME", &folder)
            .env("DVDCSS_CACHE", folder.join("keys"))
            .env("DVDCSS_VERBOSE", "2")
            .env("DVDCSS_METHOD", "none-such")
            .output()
            .unwrap();
        assert!(ran.status.success(), "a method the library does not know would fail the open");
        let said = String::from_utf8_lossy(&ran.stderr).into_owned() + &String::from_utf8_lossy(&ran.stdout);
        assert!(!said.contains("libdvdcss"), "{said}");
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
        drop(image);
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
