//! `libmmbd`, the library MakeMKV installs beside `makemkvcon`, loaded when
//! it is needed and by its own published interface. It is never linked or
//! changed, and only the worker image ships it. It runs only in a process of
//! its own ([`crate::menu_clips::program`]), on that process's main thread.
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

use super::{Decryptor, OpenCause, OpenFault, UNIT};

/// `mmbd_output_proc_t`: a message of the library's: the pointer given to
/// `create`, its number with its priority in the high bits, its text and
/// always null.
type Output = extern "C" fn(*mut c_void, u32, *const c_char, *const c_void);

/// The functions used, as `libmmbd.h` declares them.
#[derive(Clone, Copy)]
struct Functions {
    /// The pointer every message is given, what receives the messages, and
    /// further arguments for `makemkvcon`: null, or strings up to a null.
    create: unsafe extern "C" fn(*mut c_void, Output, *const *const c_char) -> *mut c_void,
    open: unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int,
    decrypt: unsafe extern "C" fn(*mut c_void, u32, u64, *mut u8) -> c_int,
    destroy: unsafe extern "C" fn(*mut c_void),
}

/// The first cause among the library's messages. Of several it gives for
/// one failure, the general one comes last.
#[derive(Default)]
struct Heard(Mutex<Option<OpenCause>>);

/// The bits of a message's number that say how grave it is
/// (`MMBD_MESSAGE_FLAG_*`).
const PRIORITY: u32 = 0x7000_0000;

/// Keeps what a message's number says. Its text is for people and is not
/// read.
extern "C" fn hear(heard: *mut c_void, number: u32, _: *const c_char, _: *const c_void) {
    // SAFETY: the pointer given to `create`: a `Heard` its `Mmbd` owns,
    // which is freed only after the context is destroyed, and which any
    // thread may use.
    let heard = unsafe { &*heard.cast_const().cast::<Heard>() };
    if let Some(cause) = OpenCause::of_message(number & !PRIORITY) {
        // Unwinding must not reach the library: a poisoned lock is used on.
        heard.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get_or_insert(cause);
    }
}

/// The library, loaded. It stays loaded until the process ends.
struct Loaded(NonNull<c_void>);

#[cfg(unix)]
impl Loaded {
    fn load(path: &Path) -> Option<Self> {
        use std::os::unix::ffi::OsStrExt;
        let name = CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: a NUL-terminated name. Loading runs the library's
        // initialisers: it is MakeMKV's own, from the folder of the
        // executable the operator installed or the system's library path,
        // and this process exists only to run it.
        NonNull::new(unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) }).map(Self)
    }

    fn find(&self, name: &CStr) -> Option<NonNull<c_void>> {
        // SAFETY: a library loaded and never closed, and a NUL-terminated
        // name.
        NonNull::new(unsafe { libc::dlsym(self.0.as_ptr(), name.as_ptr()) })
    }
}

#[cfg(windows)]
impl Loaded {
    /// Only from a full path: any other would be searched for.
    fn load(path: &Path) -> Option<Self> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::System::LibraryLoader::{LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW, SetDllDirectoryW};
        let mut name: Vec<u16> = path.as_os_str().encode_wide().collect();
        if !path.is_absolute() || name.contains(&0) {
            return None;
        }
        name.push(0);
        // SAFETY: a NUL-terminated empty name, which takes the current
        // directory out of where this process looks for libraries.
        if unsafe { SetDllDirectoryW([0].as_ptr()) } == 0 {
            return None;
        }
        // SAFETY: a NUL-terminated full path and no file handle. What the
        // library needs is looked for in its own folder first. Loading runs
        // its initialisers: it is MakeMKV's own, from the folder of the
        // executable the operator installed, and this process exists only
        // to run it.
        NonNull::new(unsafe { LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH) }).map(Self)
    }

    fn find(&self, name: &CStr) -> Option<NonNull<c_void>> {
        use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
        // SAFETY: a library loaded and never freed, and a NUL-terminated
        // name.
        let function = unsafe { GetProcAddress(self.0.as_ptr(), name.as_ptr().cast()) }?;
        NonNull::new(function as *mut c_void)
    }
}

impl Functions {
    /// From the first of `candidates` that loads and has all of them. One
    /// whose file is there and does not load is told apart from none.
    fn load(candidates: &[PathBuf]) -> Result<Self, OpenFault> {
        let mut fault = OpenFault::LibraryMissing;
        let functions = candidates.iter().find_map(|path| {
            let Some(library) = Loaded::load(path) else {
                // A bare name is looked for by the system, so there is no
                // file of that name to speak of.
                if path.is_absolute() && path.is_file() {
                    fault = OpenFault::LibraryNotLoaded;
                }
                return None;
            };
            let find = |name| library.find(name);
            let (create, open) = (find(c"mmbd_create_context")?, find(c"mmbd_open")?);
            let (decrypt, destroy) = (find(c"mmbd_decrypt_unit")?, find(c"mmbd_destroy_context")?);
            // SAFETY: each address is a function the library exports under
            // the name its header declares with exactly this signature, and
            // stays valid because the library is never unloaded. A function
            // pointer is as wide as a data pointer on every Unix and on
            // Windows.
            Some(unsafe {
                Self {
                    create: std::mem::transmute::<NonNull<c_void>, unsafe extern "C" fn(*mut c_void, Output, *const *const c_char) -> *mut c_void>(create),
                    open: std::mem::transmute::<NonNull<c_void>, unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int>(open),
                    decrypt: std::mem::transmute::<NonNull<c_void>, unsafe extern "C" fn(*mut c_void, u32, u64, *mut u8) -> c_int>(decrypt),
                    destroy: std::mem::transmute::<NonNull<c_void>, unsafe extern "C" fn(*mut c_void)>(destroy),
                }
            })
        });
        functions.ok_or(fault)
    }
}

/// A disc open in the library; closed when dropped.
pub(crate) struct Mmbd {
    functions: Functions,
    context: NonNull<c_void>,
    /// What [`hear`] writes to while the context exists.
    heard: Arc<Heard>,
    watch: super::started::Watch,
}

impl Mmbd {
    /// Open the disc in `device`. Blocks for as long as the library does.
    pub(crate) fn open(candidates: &[PathBuf], device: &Path) -> Result<Self, OpenFault> {
        Self::open_with(Functions::load(candidates)?, device)
    }

    fn open_with(functions: Functions, device: &Path) -> Result<Self, OpenFault> {
        let device = CString::new(device.as_os_str().as_encoded_bytes()).map_err(|_| OpenFault::NotOpened(None))?;
        let heard = Arc::<Heard>::default();
        // SAFETY: the callback's pointer is to a value on the heap that the
        // `Mmbd` below keeps until after the context is destroyed, and is
        // only shared; the library takes null for no further arguments.
        let context = unsafe { (functions.create)(Arc::as_ptr(&heard).cast_mut().cast(), hear, std::ptr::null()) };
        let mut disc = Self { functions, context: NonNull::new(context).ok_or(OpenFault::NotOpened(None))?, heard, watch: super::started::Watch::begin() };
        // SAFETY: a context made above and not yet destroyed, and a
        // NUL-terminated path that outlives the call.
        if unsafe { (functions.open)(disc.context.as_ptr(), device.as_ptr()) } != 0 {
            let cause = *disc.heard.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            return Err(OpenFault::NotOpened(cause));
        }
        disc.watch = super::started::Watch::begin();
        Ok(disc)
    }
}

impl Decryptor for Mmbd {
    fn decrypt(&mut self, clip: u32, offset: u64, unit: &mut [u8; UNIT]) -> bool {
        // SAFETY: a context with a disc open in it, used from this one
        // thread and borrowed for the call; the buffer is exactly the 6144
        // bytes the function reads and writes, and is not kept.
        unsafe { (self.functions.decrypt)(self.context.as_ptr(), clip, offset, unit.as_mut_ptr()) == 0 }
    }

    fn alive(&mut self) -> bool {
        self.watch.alive()
    }
}

impl Drop for Mmbd {
    fn drop(&mut self) {
        // SAFETY: the context this value owns, destroyed once and not used
        // after. `heard`, which it may still write to here, is dropped after
        // this returns.
        unsafe { (self.functions.destroy)(self.context.as_ptr()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering::SeqCst};

    /// What the stand-in library was asked, in its context.
    #[derive(Default)]
    struct Log {
        destroyed: AtomicU32,
    }

    static LOG: Log = Log { destroyed: AtomicU32::new(0) };

    unsafe extern "C" fn create(pass: *mut c_void, output: Output, arguments: *const *const c_char) -> *mut c_void {
        assert!(arguments.is_null() && !pass.is_null());
        output(pass, 1005, c"opening".as_ptr(), std::ptr::null());
        for number in [0x2000_0000 | 5042, 5010] {
            output(pass, number, c"no".as_ptr(), std::ptr::null());
        }
        (&raw const LOG).cast_mut().cast()
    }

    unsafe extern "C" fn no_context(_: *mut c_void, _: Output, _: *const *const c_char) -> *mut c_void {
        std::ptr::null_mut()
    }

    unsafe extern "C" fn open(context: *mut c_void, device: *const c_char) -> c_int {
        assert_eq!(context.cast_const().cast(), &raw const LOG);
        // SAFETY: the test's caller passes a NUL-terminated path.
        c_int::from(unsafe { CStr::from_ptr(device) } != c"/dev/sr-synthetic-fixture")
    }

    unsafe extern "C" fn decrypt(_: *mut c_void, clip: u32, offset: u64, unit: *mut u8) -> c_int {
        // SAFETY: the caller's buffer of one unit.
        let unit = unsafe { std::slice::from_raw_parts_mut(unit, UNIT) };
        unit[0] = clip as u8;
        unit[UNIT - 1] = (offset / UNIT as u64) as u8;
        c_int::from(clip == 9)
    }

    unsafe extern "C" fn destroy(_: *mut c_void) {
        LOG.destroyed.fetch_add(1, SeqCst);
    }

    #[test]
    fn a_disc_is_opened_decrypted_unit_by_unit_and_closed_once() {
        let functions = Functions { create, open, decrypt, destroy };
        let mut disc = Mmbd::open_with(functions, Path::new("/dev/sr-synthetic-fixture")).ok().unwrap();
        let mut unit = [0; UNIT];
        assert!(disc.decrypt(4, 3 * UNIT as u64, &mut unit));
        assert_eq!((unit[0], unit[1], unit[UNIT - 1]), (4, 0, 3));
        assert!(!disc.decrypt(9, 0, &mut unit));
        assert_eq!(LOG.destroyed.load(SeqCst), 0);
        drop(disc);
        assert_eq!(LOG.destroyed.load(SeqCst), 1);
        // A disc it cannot open still has its context destroyed.
        assert_eq!(Mmbd::open_with(functions, Path::new("/dev/other")).err(), Some(OpenFault::NotOpened(Some(OpenCause::NoUsableDrive))));
        assert_eq!(LOG.destroyed.load(SeqCst), 2);
        let none = Functions { create: no_context, ..functions };
        assert_eq!(Mmbd::open_with(none, Path::new("/dev/sr-synthetic-fixture")).err(), Some(OpenFault::NotOpened(None)));
        assert_eq!(LOG.destroyed.load(SeqCst), 2);
    }

    #[test]
    fn a_library_that_is_absent_or_another_one_is_missing() {
        let system = if cfg!(target_os = "macos") {
            "/usr/lib/libSystem.B.dylib"
        } else if cfg!(windows) {
            r"C:\Windows\System32\kernel32.dll"
        } else {
            "libc.so.6"
        };
        for candidates in [vec![], vec![PathBuf::from("/synthetic/libmmbd.so.0")], vec![PathBuf::from(system)]] {
            assert_eq!(Mmbd::open(&candidates, Path::new("/dev/sr-synthetic-fixture")).err(), Some(OpenFault::LibraryMissing));
        }
    }

    #[test]
    fn a_library_that_is_there_and_does_not_load_is_not_a_missing_one() {
        let dir = std::env::temp_dir().join(format!("scryer-transcode-unloadable-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (absent, unloadable) = (dir.join("absent"), dir.join("unloadable"));
        std::fs::write(&unloadable, b"no library").unwrap();
        let open = |candidates: &[PathBuf]| Mmbd::open(candidates, Path::new("/dev/sr-synthetic-fixture")).err();
        assert_eq!(open(std::slice::from_ref(&unloadable)), Some(OpenFault::LibraryNotLoaded));
        // Whatever else was looked for before and after it.
        assert_eq!(open(&[absent.clone(), unloadable, absent.clone()]), Some(OpenFault::LibraryNotLoaded));
        assert_eq!(open(&[absent]), Some(OpenFault::LibraryMissing));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Loads MakeMKV's own library where it is installed and looks its
    /// functions up. None is called: the first of them starts `makemkvcon`.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_installed_library_has_the_functions_used() {
        let library = PathBuf::from("/Applications/MakeMKV.app/Contents/lib").join(crate::menu_clips::helper::LIBRARY);
        if !library.is_file() {
            eprintln!("skipped: MakeMKV is not installed");
            return;
        }
        assert_eq!(Functions::load(&[library]).err(), None);
    }
}
