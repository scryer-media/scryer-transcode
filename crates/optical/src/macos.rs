//! macOS drives. The I/O registry lists the optical drives, empty ones
//! included; Disk Arbitration reports the discs in them as they appear,
//! change and go, and those callbacks are the change events. The disc is
//! read through the volume the system mounted under `/Volumes`.
//!
//! Each disc belongs to the drive it is in: when it appears, its media
//! object is looked up in the I/O registry by its BSD name and its
//! providers are walked up to the `IOCDBlockStorageDevice` that holds it.
//! With one drive, a disc whose drive could not be found is that drive's;
//! with several, every drive holding no disc it could be found in reports
//! itself unavailable while such a disc is present, and the others work.
//! A disc the registry shows is in no drive, and every disc in and every
//! device that is a file or memory made to look like a drive (a mounted
//! disc image), is no drive's and is never ejected: the device's
//! `Protocol Characteristics` name a `Physical Interconnect` of
//! `Virtual Interface` (`IOStorageProtocolCharacteristics.h`,
//! `kIOPropertyPhysicalInterconnectTypeVirtual`), searched from the device
//! up through its providers (`IORegistryEntrySearchCFProperty`,
//! `kIORegistryIterateParents`, `IOKitLib.h`). A disc whose providers reach
//! the root of the service plane with no drive among them is in none.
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
    /// The registry path of the drive the disc is in, when it was found.
    drive: Option<String>,
}

/// Where a disc was found to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Placed {
    /// In the drive at this registry path.
    In(String),
    /// The registry could not tell.
    NotFound,
    /// In no drive: no drive is among its providers, or the one there is a
    /// file or memory made to look like one.
    NotInDrive,
}

impl From<Option<String>> for Placed {
    fn from(drive: Option<String>) -> Self {
        drive.map_or(Self::NotFound, Self::In)
    }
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
    /// A disc in no drive is not kept.
    pub(crate) fn appeared(&mut self, name: &str, description: Description, placed: impl Into<Placed>) -> bool {
        let drive = match placed.into() {
            Placed::In(drive) => Some(drive),
            Placed::NotFound => None,
            Placed::NotInDrive => return false,
        };
        if !description.optical() || name.is_empty() {
            return false;
        }
        self.serial += 1;
        self.by_name.insert(name.to_owned(), Disc { serial: self.serial, description, drive });
        true
    }

    /// Its description changed: mounted, unmounted or renamed. The drive
    /// found when it appeared stays unless this one found it.
    pub(crate) fn changed(&mut self, name: &str, description: Description, placed: impl Into<Placed>) -> bool {
        let placed = placed.into();
        match self.by_name.get_mut(name) {
            Some(_) if placed == Placed::NotInDrive => self.by_name.remove(name).is_some(),
            Some(disc) if description.optical() => {
                disc.description = description;
                if let Placed::In(drive) = placed {
                    disc.drive = Some(drive);
                }
                true
            }
            Some(_) => self.by_name.remove(name).is_some(),
            None => self.appeared(name, description, placed),
        }
    }

    pub(crate) fn disappeared(&mut self, name: &str) -> bool {
        self.by_name.remove(name).is_some()
    }

    /// The newest disc in the drive at registry path `drive`, of `drives`
    /// drives present.
    fn held(&self, drive: &str, drives: usize) -> Option<(&String, &Disc)> {
        let found = self.by_name.iter().filter(|(_, d)| d.drive.as_deref() == Some(drive)).max_by_key(|(_, d)| d.serial);
        found.or_else(|| (drives == 1).then(|| self.by_name.iter().filter(|(_, d)| d.drive.is_none()).max_by_key(|(_, d)| d.serial)).flatten())
    }

    /// What the drive at registry path `drive` holds, of `drives` drives
    /// present: its newest disc, mounted or still loading. With several
    /// drives, one holding no disc found in it is unavailable while a disc
    /// whose drive was not found is present, since that disc may be its.
    pub(crate) fn medium(&self, drive: &str, drives: usize) -> Medium {
        let Some((name, disc)) = self.held(drive, drives) else {
            let unplaced = drives > 1 && self.by_name.values().any(|d| d.drive.is_none());
            return if unplaced { Medium::Unavailable } else { Medium::Empty };
        };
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

    /// The disk name to eject from the drive at `drive`: its newest disc's.
    pub(crate) fn newest(&self, drive: &str, drives: usize) -> Option<String> {
        self.held(drive, drives).map(|(name, _)| name.clone())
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
pub(crate) use platform::{Mac, mounted_at};

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::{CStr, c_char, c_void};
    use std::io;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::Duration;

    use tokio::sync::watch;

    use super::{Description, Discs, Placed};
    use crate::volume::{Platform, Seen};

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
        fn CFDictionaryGetTypeID() -> usize;
        fn CFStringCreateWithCString(allocator: CFAllocatorRef, s: *const c_char, encoding: u32) -> CFStringRef;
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
        fn IOBSDNameMatching(main_port: u32, options: u32, bsd_name: *const c_char) -> CFDictionaryRef;
        fn IOServiceGetMatchingService(main_port: u32, matching: CFDictionaryRef) -> IoObject;
        fn IORegistryEntryGetParentEntry(entry: IoObject, plane: *const c_char, parent: *mut IoObject) -> KernReturn;
        fn IOObjectConformsTo(object: IoObject, class_name: *const c_char) -> u32;
        fn IORegistryGetRootEntry(main_port: u32) -> IoObject;
        fn IOObjectIsEqualTo(object: IoObject, other: IoObject) -> u32;
        fn IORegistryEntrySearchCFProperty(entry: IoObject, plane: *const c_char, key: CFStringRef, allocator: CFAllocatorRef, options: u32) -> CFTypeRef;
    }

    /// `kIORegistryIterateRecursively | kIORegistryIterateParents`
    /// (`IOKitLib.h`): an entry's own properties first, then its providers'.
    const SEARCH_PROVIDERS: u32 = 0x1 | 0x2;

    /// Whether registry entry `entry` is a device the system made from a
    /// file or memory: its `Protocol Characteristics`, its own or its
    /// nearest provider's, name a `Physical Interconnect` of
    /// `Virtual Interface` (`IOStorageProtocolCharacteristics.h`). Without
    /// the property it is taken to be a drive.
    ///
    /// SAFETY: `entry` is a live registry entry.
    unsafe fn virtual_device(entry: IoObject) -> bool {
        unsafe {
            let key = CFStringCreateWithCString(std::ptr::null(), c"Protocol Characteristics".as_ptr(), UTF8);
            if key.is_null() {
                return false;
            }
            let found = IORegistryEntrySearchCFProperty(entry, c"IOService".as_ptr(), key, std::ptr::null(), SEARCH_PROVIDERS);
            CFRelease(key);
            if found.is_null() {
                return false;
            }
            let mut virtual_device = false;
            if CFGetTypeID(found) == CFDictionaryGetTypeID() {
                let inner = CFStringCreateWithCString(std::ptr::null(), c"Physical Interconnect".as_ptr(), UTF8);
                if !inner.is_null() {
                    virtual_device = string(CFDictionaryGetValue(found, inner)).as_deref() == Some("Virtual Interface");
                    CFRelease(inner);
                }
            }
            CFRelease(found);
            virtual_device
        }
    }

    /// The most providers walked up from a disc to its drive.
    const PROVIDER_DEPTH: usize = 32;

    /// Where the disc with BSD name `name` is: in the drive that is its
    /// media object's nearest `IOCDBlockStorageDevice` provider, or in none
    /// when the walk reaches the root of the plane without one or that
    /// device is virtual ([`virtual_device`]). Reads the registry only.
    fn drive_of(name: &str) -> Placed {
        let Ok(name) = std::ffi::CString::new(name) else { return Placed::NotFound };
        // SAFETY: the matching dictionary is consumed by the lookup; every
        // entry taken is released once, the current one at each step.
        unsafe {
            let matching = IOBSDNameMatching(0, 0, name.as_ptr());
            if matching.is_null() {
                return Placed::NotFound;
            }
            let mut entry = IOServiceGetMatchingService(0, matching);
            let root = IORegistryGetRootEntry(0);
            let placed = 'walk: {
                for _ in 0..PROVIDER_DEPTH {
                    if entry == 0 {
                        break 'walk Placed::NotFound;
                    }
                    // The root of the plane, reached with no drive on the way.
                    if root != 0 && IOObjectIsEqualTo(entry, root) != 0 {
                        break 'walk Placed::NotInDrive;
                    }
                    if IOObjectConformsTo(entry, c"IOCDBlockStorageDevice".as_ptr()) != 0 {
                        break 'walk if virtual_device(entry) {
                            Placed::NotInDrive
                        } else {
                            let mut path = [0 as c_char; 512];
                            (IORegistryEntryGetPath(entry, c"IOService".as_ptr(), path.as_mut_ptr()) == 0)
                                .then(|| CStr::from_ptr(path.as_ptr()).to_string_lossy().into_owned())
                                .into()
                        };
                    }
                    let mut parent: IoObject = 0;
                    let got = IORegistryEntryGetParentEntry(entry, c"IOService".as_ptr(), &mut parent);
                    IOObjectRelease(entry);
                    entry = if got == 0 { parent } else { 0 };
                }
                Placed::NotFound
            };
            if entry != 0 {
                IOObjectRelease(entry);
            }
            if root != 0 {
                IOObjectRelease(root);
            }
            placed
        }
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

    /// Where the volume of the disk `name` (`disk4`) is mounted now, as Disk
    /// Arbitration has it; `None` when it is not, or there is no such disk.
    /// For a process that asks once and keeps no session.
    pub(crate) fn mounted_at(name: &str) -> Option<PathBuf> {
        let name = std::ffi::CString::new(name).ok()?;
        // SAFETY: plain framework calls with a NUL-terminated name; the
        // session and the disk are this function's own, checked, live while
        // they are used and released once.
        unsafe {
            let session = DASessionCreate(std::ptr::null());
            if session.is_null() {
                return None;
            }
            let disk = DADiskCreateFromBSDName(std::ptr::null(), session, name.as_ptr());
            let volume = if disk.is_null() {
                None
            } else {
                let volume = describe(disk).volume;
                CFRelease(disk);
                volume
            };
            CFRelease(session);
            volume
        }
    }

    extern "C" fn appeared(disk: DADiskRef, context: *mut c_void) {
        // SAFETY: the callback's disk and the leaked context.
        let (shared, name, description) = unsafe { (shared(context), name(disk), describe(disk)) };
        let Some(name) = name else { return };
        let placed = if description.optical() { drive_of(&name) } else { Placed::NotFound };
        let changed = shared.discs().appeared(&name, description, placed);
        shared.ring(changed);
    }

    extern "C" fn changed(disk: DADiskRef, _keys: CFTypeRef, context: *mut c_void) {
        // SAFETY: as in `appeared`.
        let (shared, name, description) = unsafe { (shared(context), name(disk), describe(disk)) };
        let Some(name) = name else { return };
        let known = shared.discs().by_name.get(&name).is_some_and(|d| d.drive.is_some());
        let placed = if description.optical() && !known { drive_of(&name) } else { Placed::NotFound };
        let changed = shared.discs().changed(&name, description, placed);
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
                // A disc image is no drive.
                if !virtual_device(entry) && IORegistryEntryGetPath(entry, c"IOService".as_ptr(), path.as_mut_ptr()) == 0 {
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
        /// The I/O registry alone: Disk Arbitration is not started.
        fn attached(&self) -> Vec<Option<String>> {
            drives().into_iter().map(|_| None).collect()
        }

        fn drives(&self) -> Vec<Seen> {
            self.start();
            let drives = drives();
            let discs = self.shared.discs();
            drives.iter().map(|key| Seen { key: key.clone(), name: None, medium: discs.medium(key, drives.len()), io: None }).collect()
        }

        fn eject(&self, key: &str) -> io::Result<()> {
            let session = Session(*self.shared.session.get().ok_or(io::ErrorKind::NotFound)?);
            let name = self.shared.discs().newest(key, drives().len());
            super::unmount_and_eject(&session, name)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A drive's registry path.
    const D: &str = "IOService:/synthetic/drive-1";

    fn disc(kind: &str, volume: Option<&str>) -> Description {
        Description { kind: Some(kind.into()), whole: true, volume: volume.map(PathBuf::from), label: Some("SYNTHETIC".into()) }
    }

    #[test]
    fn discs_follow_disk_arbitration_and_each_insertion_is_new() {
        let mut discs = Discs::default();
        assert_eq!(discs.medium(D, 1), Medium::Empty);
        // Not an optical disc, or a partition of one: not the drive's.
        assert!(!discs.appeared("disk2", disc("IOMedia", Some("/Volumes/Other")), None));
        assert!(!discs.appeared("disk3s1", Description { whole: false, ..disc("IOBDMedia", None) }, None));
        assert_eq!(discs.medium(D, 1), Medium::Empty);

        assert!(discs.appeared("disk4", disc("IOBDMedia", None), None));
        assert_eq!(discs.medium(D, 1), Medium::Loading, "not mounted yet");
        assert!(discs.changed("disk4", disc("IOBDMedia", Some("/Volumes/SYNTHETIC")), None));
        let Medium::Mounted { insertion, root, device, formats, label } = discs.medium(D, 1) else { panic!("mounted") };
        assert_eq!(root, PathBuf::from("/Volumes/SYNTHETIC"));
        assert_eq!(device, PathBuf::from("/dev/disk4"));
        assert_eq!(formats, Some(vec![DiscFormat::BluRay]));
        assert_eq!(label.as_deref(), Some("SYNTHETIC"));
        assert_eq!(discs.newest(D, 1).as_deref(), Some("disk4"));

        assert!(discs.disappeared("disk4"));
        assert!(!discs.disappeared("disk4"));
        assert_eq!(discs.medium(D, 1), Medium::Empty);
        assert!(discs.appeared("disk4", disc("IODVDMedia", Some("/Volumes/SYNTHETIC")), None));
        let Medium::Mounted { insertion: again, formats, .. } = discs.medium(D, 1) else { panic!("mounted") };
        assert!(again > insertion, "the same name again is a new insertion");
        assert_eq!(formats, Some(vec![DiscFormat::Dvd]));
        // A description that stops being an optical disc drops it.
        assert!(discs.changed("disk4", disc("IOMedia", None), None));
        assert_eq!(discs.medium(D, 1), Medium::Empty);
    }

    #[test]
    fn each_disc_belongs_to_the_drive_it_was_found_in() {
        const E: &str = "IOService:/synthetic/drive-2";
        let mut discs = Discs::default();
        assert!(discs.appeared("disk4", disc("IOBDMedia", Some("/Volumes/ONE")), Some(D.into())));
        assert!(discs.appeared("disk5", disc("IODVDMedia", Some("/Volumes/TWO")), Some(E.into())));
        let device = |m: Medium| match m {
            Medium::Mounted { device, .. } => device,
            other => panic!("{other:?}"),
        };
        assert_eq!(device(discs.medium(D, 2)), PathBuf::from("/dev/disk4"));
        assert_eq!(device(discs.medium(E, 2)), PathBuf::from("/dev/disk5"));
        assert_eq!(discs.newest(E, 2).as_deref(), Some("disk5"), "an eject takes that drive's own disc");
        assert_eq!(discs.medium("IOService:/synthetic/drive-3", 3), Medium::Empty);
        // A description change keeps the drive found before.
        assert!(discs.changed("disk5", disc("IODVDMedia", None), None));
        assert_eq!(discs.medium(E, 2), Medium::Loading);

        // A disc whose drive was not found: with one drive it is that one's;
        // with several, the drives that hold none found in them cannot say,
        // and the one that does still works.
        assert!(discs.disappeared("disk5"));
        assert!(discs.appeared("disk6", disc("IOBDMedia", Some("/Volumes/THREE")), None));
        assert_eq!(device(discs.medium(D, 2)), PathBuf::from("/dev/disk4"));
        assert_eq!(discs.medium(E, 2), Medium::Unavailable);
        assert_eq!(discs.newest(E, 2), None);
        let mut alone = Discs::default();
        alone.appeared("disk6", disc("IOBDMedia", Some("/Volumes/THREE")), None);
        assert_eq!(device(alone.medium(D, 1)), PathBuf::from("/dev/disk6"));
        assert_eq!(alone.newest(D, 1).as_deref(), Some("disk6"));
    }

    #[test]
    fn a_disc_in_no_drive_is_never_a_drive_s_and_never_ejected() {
        // One drive, empty, and a mounted disc image of the same media
        // class: the image is not that drive's disc.
        let mut discs = Discs::default();
        assert!(!discs.appeared("disk7", disc("IODVDMedia", Some("/Volumes/IMAGE")), Placed::NotInDrive));
        assert_eq!(discs.medium(D, 1), Medium::Empty);
        assert_eq!(discs.newest(D, 1), None);
        // With several drives it leaves none of them unavailable.
        assert_eq!(discs.medium(D, 2), Medium::Empty);
        // A disc found in no drive when its description changes goes.
        assert!(discs.appeared("disk8", disc("IOBDMedia", Some("/Volumes/LATER")), None));
        assert_eq!(discs.newest(D, 1).as_deref(), Some("disk8"));
        assert!(discs.changed("disk8", disc("IOBDMedia", Some("/Volumes/LATER")), Placed::NotInDrive));
        assert_eq!(discs.newest(D, 1), None);
        // The drive's own disc is still its own.
        assert!(discs.appeared("disk9", disc("IOBDMedia", Some("/Volumes/REAL")), Placed::In(D.into())));
        assert!(!discs.appeared("disk10", disc("IOBDMedia", Some("/Volumes/IMAGE")), Placed::NotInDrive));
        assert_eq!(discs.newest(D, 1).as_deref(), Some("disk9"));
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
        discs.appeared("disk2", disc("IOMedia", Some("/Volumes/Other")), None);
        let ok = Script::default();
        assert_eq!(unmount_and_eject(&ok, discs.newest(D, 1)).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert!(calls(&ok).is_empty());

        discs.appeared("disk4", disc("IOBDMedia", Some("/Volumes/SYNTHETIC")), None);
        unmount_and_eject(&ok, discs.newest(D, 1)).unwrap();
        assert_eq!(calls(&ok), ["unmount disk4", "eject disk4"]);

        // Nothing mounted: straight on to the eject.
        let unmounted = Script { unmount: DA_RETURN_NOT_MOUNTED, ..Default::default() };
        unmount_and_eject(&unmounted, discs.newest(D, 1)).unwrap();
        assert_eq!(calls(&unmounted), ["unmount disk4", "eject disk4"]);

        // Another program holds the volume: no eject is asked for.
        let busy = Script { unmount: DA_RETURN_BUSY, ..Default::default() };
        assert_eq!(unmount_and_eject(&busy, discs.newest(D, 1)).unwrap_err().kind(), io::ErrorKind::ResourceBusy);
        assert_eq!(calls(&busy), ["unmount disk4"]);
        let denied = Script { unmount: DA_RETURN_NOT_PRIVILEGED, ..Default::default() };
        assert_eq!(unmount_and_eject(&denied, discs.newest(D, 1)).unwrap_err().kind(), io::ErrorKind::PermissionDenied);

        // Unmounted but the eject is refused.
        let stuck = Script { eject: DA_RETURN_EXCLUSIVE_ACCESS, ..Default::default() };
        assert_eq!(unmount_and_eject(&stuck, discs.newest(D, 1)).unwrap_err().kind(), io::ErrorKind::ResourceBusy);
        assert_eq!(calls(&stuck), ["unmount disk4", "eject disk4"]);
        let lost = Script { eject: 0xF8DA_0001, ..Default::default() };
        assert_eq!(unmount_and_eject(&lost, discs.newest(D, 1)).unwrap_err().kind(), io::ErrorKind::Other);
    }
}
