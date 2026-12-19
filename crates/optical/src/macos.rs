//! macOS drives. The I/O registry lists the optical drives, empty ones
//! included; Disk Arbitration reports the discs in them as they appear,
//! change and go, and those callbacks are the change events. The disc is
//! read through the volume the system mounted under `/Volumes`. One drive
//! is supported, so every disc Disk Arbitration reports belongs to it.
//!
//! The worker never mounts, and unmounts only to eject: an eject request,
//! once the inventory has checked the drive is ready, holds the disc the
//! caller saw and no job holds the drive, asks Disk Arbitration to unmount
//! that disc's own volumes, then to eject it. Nothing else unmounts.
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;

use scryer_transcode_link::checkin::DiscFormat;

use crate::volume::Medium;

/// One disc Disk Arbitration reports, from its description.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Description {
    /// The media's I/O class: `IOCDMedia`, `IODVDMedia` or `IOBDMedia`.
    pub kind: Option<String>,
    pub whole: bool,
    pub volume: Option<PathBuf>,
    pub label: Option<String>,
}

impl Description {
    fn optical(&self) -> bool {
        self.whole && matches!(self.kind.as_deref(), Some("IOCDMedia" | "IODVDMedia" | "IOBDMedia"))
    }

    fn formats(&self) -> Vec<DiscFormat> {
        match self.kind.as_deref() {
            Some("IOBDMedia") => vec![DiscFormat::BluRay],
            Some("IODVDMedia") => vec![DiscFormat::Dvd],
            _ => Vec::new(),
        }
    }
}

struct Disc {
    serial: u64,
    description: Description,
}

/// The discs present, kept from Disk Arbitration's callbacks. In memory.
#[derive(Default)]
pub(crate) struct Discs {
    serial: u64,
    by_name: HashMap<String, Disc>,
}

impl Discs {
    /// A disk appeared: a new optical disc gets a new serial. Returns
    /// whether the drive's state may have changed.
    pub(crate) fn appeared(&mut self, name: &str, description: Description) -> bool {
        if !description.optical() || name.is_empty() {
            return false;
        }
        self.serial += 1;
        self.by_name.insert(name.to_owned(), Disc { serial: self.serial, description });
        true
    }

    /// Its description changed: mounted, unmounted or renamed.
    pub(crate) fn changed(&mut self, name: &str, description: Description) -> bool {
        match self.by_name.get_mut(name) {
            Some(disc) if description.optical() => {
                disc.description = description;
                true
            }
            Some(_) => self.by_name.remove(name).is_some(),
            None => self.appeared(name, description),
        }
    }

    pub(crate) fn disappeared(&mut self, name: &str) -> bool {
        self.by_name.remove(name).is_some()
    }

    /// What the one drive holds: the newest disc, mounted or still loading.
    pub(crate) fn medium(&self) -> Medium {
        let Some((name, disc)) = self.by_name.iter().max_by_key(|(_, d)| d.serial) else { return Medium::Empty };
        match &disc.description.volume {
            Some(root) => Medium::Mounted {
                insertion: disc.serial,
                root: root.clone(),
                device: PathBuf::from(format!("/dev/{name}")),
                formats: Some(disc.description.formats()),
                label: disc.description.label.clone(),
            },
            None => Medium::Loading,
        }
    }

    /// The disk name to eject: the newest disc's.
    pub(crate) fn newest(&self) -> Option<String> {
        self.by_name.iter().max_by_key(|(_, d)| d.serial).map(|(name, _)| name.clone())
    }
}

const DA_RETURN_BUSY: u32 = 0xF8DA_0002;
const DA_RETURN_EXCLUSIVE_ACCESS: u32 = 0xF8DA_0004;
const DA_RETURN_NOT_FOUND: u32 = 0xF8DA_0006;
const DA_RETURN_NOT_MOUNTED: u32 = 0xF8DA_0007;
const DA_RETURN_NOT_PERMITTED: u32 = 0xF8DA_0008;
const DA_RETURN_NOT_PRIVILEGED: u32 = 0xF8DA_0009;

/// The two Disk Arbitration requests an eject makes, each on one whole
/// disk by its BSD name, answering 0 or the dissenter's status.
pub(crate) trait Arbitration {
    /// Unmount every volume of the whole disk.
    fn unmount_whole(&self, name: &str) -> u32;
    fn eject(&self, name: &str) -> u32;
}

/// Eject the drive's disc: its volumes unmounted first, then the disc
/// ejected. `name` is the disc's whole disk as Disk Arbitration reported
/// it, never a name from a request. A disc with nothing mounted goes
/// straight to the eject; an unmount refused stops there.
pub(crate) fn unmount_and_eject(da: &impl Arbitration, name: Option<String>) -> io::Result<()> {
    let name = name.ok_or(io::ErrorKind::NotFound)?;
    match da.unmount_whole(&name) {
        0 | DA_RETURN_NOT_MOUNTED => {}
        status => return Err(eject_error(status)),
    }
    match da.eject(&name) {
        0 => Ok(()),
        status => Err(eject_error(status)),
    }
}

fn eject_error(status: u32) -> io::Error {
    match status {
        DA_RETURN_BUSY | DA_RETURN_EXCLUSIVE_ACCESS => io::ErrorKind::ResourceBusy.into(),
        DA_RETURN_NOT_PERMITTED | DA_RETURN_NOT_PRIVILEGED => io::ErrorKind::PermissionDenied.into(),
        DA_RETURN_NOT_FOUND => io::ErrorKind::NotFound.into(),
        _ => io::Error::other("the disc was not ejected"),
    }
}

#[cfg(target_os = "macos")]
pub(crate) use platform::Mac;

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::{CStr, c_char, c_void};
    use std::io;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::Duration;

    use tokio::sync::watch;

    use super::{Description, Discs};
    use crate::volume::{Medium, Platform, Seen};

    type CFTypeRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFAllocatorRef = *const c_void;
    type CFRunLoopRef = *const c_void;
    type CFIndex = isize;
    type DASessionRef = *const c_void;
    type DADiskRef = *const c_void;
    type DADissenterRef = *const c_void;
    type DAReturn = i32;
    type IoObject = u32;
    type KernReturn = i32;

    const UTF8: u32 = 0x0800_0100;
    /// `kDADiskUnmountOptionWhole`: every volume of the whole disk.
    const DA_UNMOUNT_WHOLE: u32 = 0x0000_0001;
    /// What a request reports when the system never answers it.
    const DA_RETURN_NO_ANSWER: u32 = 0xF8DA_0001;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFRunLoopDefaultMode: CFStringRef;
        fn CFRunLoopGetCurrent() -> CFRunLoopRef;
        fn CFRunLoopRun();
        fn CFRelease(cf: CFTypeRef);
        fn CFGetTypeID(cf: CFTypeRef) -> usize;
        fn CFStringGetTypeID() -> usize;
        fn CFURLGetTypeID() -> usize;
        fn CFBooleanGetTypeID() -> usize;
        fn CFBooleanGetValue(b: CFTypeRef) -> u8;
        fn CFDictionaryGetValue(dict: CFDictionaryRef, key: CFTypeRef) -> CFTypeRef;
        fn CFStringGetCString(s: CFStringRef, buffer: *mut c_char, size: CFIndex, encoding: u32) -> u8;
        fn CFURLGetFileSystemRepresentation(url: CFTypeRef, resolve: u8, buffer: *mut u8, size: CFIndex) -> u8;
    }

    #[link(name = "DiskArbitration", kind = "framework")]
    unsafe extern "C" {
        static kDADiskDescriptionMediaKindKey: CFStringRef;
        static kDADiskDescriptionMediaWholeKey: CFStringRef;
        static kDADiskDescriptionVolumePathKey: CFStringRef;
        static kDADiskDescriptionVolumeNameKey: CFStringRef;
        fn DASessionCreate(allocator: CFAllocatorRef) -> DASessionRef;
        fn DASessionScheduleWithRunLoop(session: DASessionRef, run_loop: CFRunLoopRef, mode: CFStringRef);
        fn DARegisterDiskAppearedCallback(
            session: DASessionRef,
            filter: CFDictionaryRef,
            callback: extern "C" fn(DADiskRef, *mut c_void),
            context: *mut c_void,
        );
        fn DARegisterDiskDisappearedCallback(
            session: DASessionRef,
            filter: CFDictionaryRef,
            callback: extern "C" fn(DADiskRef, *mut c_void),
            context: *mut c_void,
        );
        fn DARegisterDiskDescriptionChangedCallback(
            session: DASessionRef,
            filter: CFDictionaryRef,
            watch: CFTypeRef,
            callback: extern "C" fn(DADiskRef, CFTypeRef, *mut c_void),
            context: *mut c_void,
        );
        fn DADiskCopyDescription(disk: DADiskRef) -> CFDictionaryRef;
        fn DADiskGetBSDName(disk: DADiskRef) -> *const c_char;
        fn DADiskCreateFromBSDName(allocator: CFAllocatorRef, session: DASessionRef, name: *const c_char) -> DADiskRef;
        fn DADiskEject(disk: DADiskRef, options: u32, callback: extern "C" fn(DADiskRef, DADissenterRef, *mut c_void), context: *mut c_void);
        fn DADiskUnmount(disk: DADiskRef, options: u32, callback: extern "C" fn(DADiskRef, DADissenterRef, *mut c_void), context: *mut c_void);
        fn DADissenterGetStatus(dissenter: DADissenterRef) -> DAReturn;
    }

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOServiceMatching(name: *const c_char) -> CFDictionaryRef;
        fn IOServiceGetMatchingServices(main_port: u32, matching: CFDictionaryRef, existing: *mut IoObject) -> KernReturn;
        fn IOIteratorNext(iterator: IoObject) -> IoObject;
        fn IORegistryEntryGetPath(entry: IoObject, plane: *const c_char, path: *mut c_char) -> KernReturn;
        fn IOObjectRelease(object: IoObject) -> KernReturn;
    }

    /// What the Disk Arbitration thread shares.
    struct Shared {
        discs: Mutex<Discs>,
        changes: watch::Sender<u64>,
        /// The session, for ejects, as an integer so it can be shared.
        session: OnceLock<usize>,
    }

    impl Shared {
        fn discs(&self) -> std::sync::MutexGuard<'_, Discs> {
            self.discs.lock().unwrap_or_else(|e| e.into_inner())
        }

        fn ring(&self, changed: bool) {
            if changed {
                self.changes.send_modify(|rev| *rev = rev.wrapping_add(1));
            }
        }
    }

    /// The macOS platform. Disk Arbitration starts on the first poll.
    pub(crate) struct Mac {
        shared: Arc<Shared>,
        started: OnceLock<()>,
    }

    impl Mac {
        pub(crate) fn new(changes: watch::Sender<u64>) -> Self {
            Self { shared: Arc::new(Shared { discs: Mutex::default(), changes, session: OnceLock::new() }), started: OnceLock::new() }
        }

        fn start(&self) {
            self.started.get_or_init(|| {
                let shared = self.shared.clone();
                // The thread runs Disk Arbitration's callbacks for the
                // worker's life; it does nothing between them.
                let _ = std::thread::Builder::new().name("optical-disk-arbitration".into()).spawn(move || run(shared));
            });
        }
    }

    fn run(shared: Arc<Shared>) {
        // Leaked on purpose: the callbacks hold it for the thread's life.
        let context = Arc::into_raw(shared.clone()) as *mut c_void;
        // SAFETY: plain framework calls on this thread's run loop. The
        // session is never released; it lives as long as the process.
        unsafe {
            let session = DASessionCreate(std::ptr::null());
            if session.is_null() {
                return;
            }
            let _ = shared.session.set(session as usize);
            DARegisterDiskAppearedCallback(session, std::ptr::null(), appeared, context);
            DARegisterDiskDisappearedCallback(session, std::ptr::null(), disappeared, context);
            DARegisterDiskDescriptionChangedCallback(session, std::ptr::null(), std::ptr::null(), changed, context);
            DASessionScheduleWithRunLoop(session, CFRunLoopGetCurrent(), kCFRunLoopDefaultMode);
            CFRunLoopRun();
        }
    }

    /// The context back as the shared state, without taking ownership.
    ///
    /// SAFETY: `context` is the pointer `run` leaked, never freed.
    unsafe fn shared<'a>(context: *mut c_void) -> &'a Shared {
        unsafe { &*(context as *const Shared) }
    }

    /// SAFETY: `disk` is a live disk for the duration of the callback.
    unsafe fn name(disk: DADiskRef) -> Option<String> {
        let name = unsafe { DADiskGetBSDName(disk) };
        (!name.is_null()).then(|| unsafe { CStr::from_ptr(name) }.to_string_lossy().into_owned())
    }

    /// SAFETY: `value` is null or a live CF object.
    unsafe fn string(value: CFTypeRef) -> Option<String> {
        if value.is_null() || unsafe { CFGetTypeID(value) != CFStringGetTypeID() } {
            return None;
        }
        let mut buffer = [0 as c_char; 1024];
        (unsafe { CFStringGetCString(value, buffer.as_mut_ptr(), buffer.len() as CFIndex, UTF8) } != 0)
            .then(|| unsafe { CStr::from_ptr(buffer.as_ptr()) }.to_string_lossy().into_owned())
    }

    /// SAFETY: `disk` is a live disk for the duration of the callback.
    unsafe fn describe(disk: DADiskRef) -> Description {
        let dict = unsafe { DADiskCopyDescription(disk) };
        if dict.is_null() {
            return Description::default();
        }
        // SAFETY: `dict` is a live dictionary until the release below; the
        // values it returns are borrowed from it.
        let description = unsafe {
            let get = |key: CFStringRef| CFDictionaryGetValue(dict, key);
            let whole = get(kDADiskDescriptionMediaWholeKey);
            let url = get(kDADiskDescriptionVolumePathKey);
            let volume = (!url.is_null() && CFGetTypeID(url) == CFURLGetTypeID()).then(|| {
                let mut buffer = [0u8; 1024];
                (CFURLGetFileSystemRepresentation(url, 1, buffer.as_mut_ptr(), buffer.len() as CFIndex) != 0)
                    .then(|| CStr::from_ptr(buffer.as_ptr().cast()).to_string_lossy().into_owned())
            });
            Description {
                kind: string(get(kDADiskDescriptionMediaKindKey)),
                whole: !whole.is_null() && CFGetTypeID(whole) == CFBooleanGetTypeID() && CFBooleanGetValue(whole) != 0,
                volume: volume.flatten().map(PathBuf::from),
                label: string(get(kDADiskDescriptionVolumeNameKey)),
            }
        };
        unsafe { CFRelease(dict) };
        description
    }

    extern "C" fn appeared(disk: DADiskRef, context: *mut c_void) {
        // SAFETY: the callback's disk and the leaked context.
        let (shared, name, description) = unsafe { (shared(context), name(disk), describe(disk)) };
        let Some(name) = name else { return };
        let changed = shared.discs().appeared(&name, description);
        shared.ring(changed);
    }

    extern "C" fn changed(disk: DADiskRef, _keys: CFTypeRef, context: *mut c_void) {
        // SAFETY: as in `appeared`.
        let (shared, name, description) = unsafe { (shared(context), name(disk), describe(disk)) };
        let Some(name) = name else { return };
        let changed = shared.discs().changed(&name, description);
        shared.ring(changed);
    }

    extern "C" fn disappeared(disk: DADiskRef, context: *mut c_void) {
        // SAFETY: as in `appeared`.
        let (shared, name) = unsafe { (shared(context), name(disk)) };
        let Some(name) = name else { return };
        let changed = shared.discs().disappeared(&name);
        shared.ring(changed);
    }

    /// The optical drives in the I/O registry, by their registry paths.
    /// Reads the registry only.
    fn drives() -> Vec<String> {
        let mut found = Vec::new();
        // SAFETY: the matching dictionary is consumed by the lookup; every
        // object from the iterator, and the iterator, is released.
        unsafe {
            let matching = IOServiceMatching(c"IOCDBlockStorageDevice".as_ptr());
            if matching.is_null() {
                return found;
            }
            let mut iterator: IoObject = 0;
            if IOServiceGetMatchingServices(0, matching, &mut iterator) != 0 {
                return found;
            }
            loop {
                let entry = IOIteratorNext(iterator);
                if entry == 0 {
                    break;
                }
                let mut path = [0 as c_char; 512];
                if IORegistryEntryGetPath(entry, c"IOService".as_ptr(), path.as_mut_ptr()) == 0 {
                    found.push(CStr::from_ptr(path.as_ptr()).to_string_lossy().into_owned());
                }
                IOObjectRelease(entry);
            }
            IOObjectRelease(iterator);
        }
        found.sort();
        found
    }

    extern "C" fn answered(_disk: DADiskRef, dissenter: DADissenterRef, context: *mut c_void) {
        // SAFETY: `context` is the boxed sender `request` made, taken once
        // here; the dissenter is null or live during the callback.
        let done = unsafe { Box::from_raw(context as *mut mpsc::Sender<u32>) };
        let status = if dissenter.is_null() { 0 } else { unsafe { DADissenterGetStatus(dissenter) as u32 } };
        let _ = done.send(status);
    }

    type Request = unsafe extern "C" fn(DADiskRef, u32, extern "C" fn(DADiskRef, DADissenterRef, *mut c_void), *mut c_void);

    /// Disk Arbitration on the session the callbacks run on.
    struct Session(usize);

    impl Session {
        /// One request on the whole disk `name`, waiting for its answer.
        fn request(&self, name: &str, call: Request, options: u32) -> u32 {
            let Ok(name) = std::ffi::CString::new(name) else { return DA_RETURN_NO_ANSWER };
            let (done, result) = mpsc::channel::<u32>();
            // SAFETY: the session lives for the process; the disk object is
            // released after the request; the callback takes the sender.
            unsafe {
                let disk = DADiskCreateFromBSDName(std::ptr::null(), self.0 as DASessionRef, name.as_ptr());
                if disk.is_null() {
                    return super::DA_RETURN_NOT_FOUND;
                }
                call(disk, options, answered, Box::into_raw(Box::new(done)) as *mut c_void);
                CFRelease(disk);
            }
            // The answer comes on the Disk Arbitration thread. Failure bound
            // only: a request the system never answers is reported as failed.
            result.recv_timeout(Duration::from_secs(120)).unwrap_or(DA_RETURN_NO_ANSWER)
        }
    }

    impl super::Arbitration for Session {
        fn unmount_whole(&self, name: &str) -> u32 {
            self.request(name, DADiskUnmount, DA_UNMOUNT_WHOLE)
        }

        fn eject(&self, name: &str) -> u32 {
            self.request(name, DADiskEject, 0)
        }
    }

    impl Platform for Mac {
        fn drives(&self) -> Vec<Seen> {
            self.start();
            let medium = self.shared.discs().medium();
            let drives = drives();
            let one = drives.len() == 1;
            drives.into_iter().map(|key| Seen { key, name: None, medium: if one { medium.clone() } else { Medium::Unavailable } }).collect()
        }

        fn eject(&self, _key: &str) -> io::Result<()> {
            let session = Session(*self.shared.session.get().ok_or(io::ErrorKind::NotFound)?);
            let name = self.shared.discs().newest();
            super::unmount_and_eject(&session, name)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disc(kind: &str, volume: Option<&str>) -> Description {
        Description { kind: Some(kind.into()), whole: true, volume: volume.map(PathBuf::from), label: Some("SYNTHETIC".into()) }
    }

    #[test]
    fn discs_follow_disk_arbitration_and_each_insertion_is_new() {
        let mut discs = Discs::default();
        assert_eq!(discs.medium(), Medium::Empty);
        // Not an optical disc, or a partition of one: not the drive's.
        assert!(!discs.appeared("disk2", disc("IOMedia", Some("/Volumes/Other"))));
        assert!(!discs.appeared("disk3s1", Description { whole: false, ..disc("IOBDMedia", None) }));
        assert_eq!(discs.medium(), Medium::Empty);

        assert!(discs.appeared("disk4", disc("IOBDMedia", None)));
        assert_eq!(discs.medium(), Medium::Loading, "not mounted yet");
        assert!(discs.changed("disk4", disc("IOBDMedia", Some("/Volumes/SYNTHETIC"))));
        let Medium::Mounted { insertion, root, device, formats, label } = discs.medium() else { panic!("mounted") };
        assert_eq!(root, PathBuf::from("/Volumes/SYNTHETIC"));
        assert_eq!(device, PathBuf::from("/dev/disk4"));
        assert_eq!(formats, Some(vec![DiscFormat::BluRay]));
        assert_eq!(label.as_deref(), Some("SYNTHETIC"));
        assert_eq!(discs.newest().as_deref(), Some("disk4"));

        assert!(discs.disappeared("disk4"));
        assert!(!discs.disappeared("disk4"));
        assert_eq!(discs.medium(), Medium::Empty);
        assert!(discs.appeared("disk4", disc("IODVDMedia", Some("/Volumes/SYNTHETIC"))));
        let Medium::Mounted { insertion: again, formats, .. } = discs.medium() else { panic!("mounted") };
        assert!(again > insertion, "the same name again is a new insertion");
        assert_eq!(formats, Some(vec![DiscFormat::Dvd]));
        // A description that stops being an optical disc drops it.
        assert!(discs.changed("disk4", disc("IOMedia", None)));
        assert_eq!(discs.medium(), Medium::Empty);
    }

    /// Records each request and answers from a script; touches nothing.
    #[derive(Default)]
    struct Script {
        unmount: u32,
        eject: u32,
        calls: std::sync::Mutex<Vec<String>>,
    }

    impl Arbitration for Script {
        fn unmount_whole(&self, name: &str) -> u32 {
            self.calls.lock().unwrap().push(format!("unmount {name}"));
            self.unmount
        }
        fn eject(&self, name: &str) -> u32 {
            self.calls.lock().unwrap().push(format!("eject {name}"));
            self.eject
        }
    }

    #[test]
    fn an_eject_unmounts_the_drives_own_disc_first_and_stops_if_refused() {
        let calls = |s: &Script| std::mem::take(&mut *s.calls.lock().unwrap());
        let mut discs = Discs::default();
        // Another disk is never the one named.
        discs.appeared("disk2", disc("IOMedia", Some("/Volumes/Other")));
        let ok = Script::default();
        assert_eq!(unmount_and_eject(&ok, discs.newest()).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert!(calls(&ok).is_empty());

        discs.appeared("disk4", disc("IOBDMedia", Some("/Volumes/SYNTHETIC")));
        unmount_and_eject(&ok, discs.newest()).unwrap();
        assert_eq!(calls(&ok), ["unmount disk4", "eject disk4"]);

        // Nothing mounted: straight on to the eject.
        let unmounted = Script { unmount: DA_RETURN_NOT_MOUNTED, ..Default::default() };
        unmount_and_eject(&unmounted, discs.newest()).unwrap();
        assert_eq!(calls(&unmounted), ["unmount disk4", "eject disk4"]);

        // Another program holds the volume: no eject is asked for.
        let busy = Script { unmount: DA_RETURN_BUSY, ..Default::default() };
        assert_eq!(unmount_and_eject(&busy, discs.newest()).unwrap_err().kind(), io::ErrorKind::ResourceBusy);
        assert_eq!(calls(&busy), ["unmount disk4"]);
        let denied = Script { unmount: DA_RETURN_NOT_PRIVILEGED, ..Default::default() };
        assert_eq!(unmount_and_eject(&denied, discs.newest()).unwrap_err().kind(), io::ErrorKind::PermissionDenied);

        // Unmounted but the eject is refused.
        let stuck = Script { eject: DA_RETURN_EXCLUSIVE_ACCESS, ..Default::default() };
        assert_eq!(unmount_and_eject(&stuck, discs.newest()).unwrap_err().kind(), io::ErrorKind::ResourceBusy);
        assert_eq!(calls(&stuck), ["unmount disk4", "eject disk4"]);
        let lost = Script { eject: 0xF8DA_0001, ..Default::default() };
        assert_eq!(unmount_and_eject(&lost, discs.newest()).unwrap_err().kind(), io::ErrorKind::Other);
    }
}
