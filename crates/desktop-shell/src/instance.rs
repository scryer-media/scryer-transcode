//! One running program per person, and what a second start asks of it.
//!
//! The system lets go of the claim however the program ends, a crash
//! included. The ask is a fixed word, never data: any program of the same
//! person can send it, and gets no more than its window shown or the program
//! ended, which that person can do anyway.

use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

/// Which program: its reverse-DNS name, with anything more that keeps two
/// apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity(pub String);

/// What is asked of the running program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    /// Show the window.
    Open,
    /// End the child, then the program.
    Shutdown,
}

/// The claim: held for as long as this value is.
#[derive(Debug)]
pub struct Claim(#[allow(dead_code, reason = "held, never read")] native::Held);

/// Claim to be the one running program; `None` while another is. `dir` is a
/// folder of the program's own.
pub fn claim(identity: &Identity, dir: &Path) -> io::Result<Option<Claim>> {
    Ok(native::claim(identity, dir)?.map(Claim))
}

/// Ask the running program. Nothing says whether it heard.
pub fn ask(identity: &Identity, ask: Ask) {
    native::ask(identity, ask);
}

/// How a shutdown went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shutdown {
    /// No program runs any more, or none did.
    Done,
    /// It still runs after the time it was given.
    StillRunning,
}

/// Ask the running program to end, and wait up to `wait` for it.
pub fn shut_down(identity: &Identity, dir: &Path, wait: Duration) -> io::Result<Shutdown> {
    let until = Instant::now() + wait;
    let mut asked: Option<Instant> = None;
    loop {
        if claim(identity, dir)?.is_some() {
            return Ok(Shutdown::Done);
        }
        if Instant::now() >= until {
            return Ok(Shutdown::StillRunning);
        }
        // Asked again now and then: a program that is only starting does not
        // hear yet.
        if asked.is_none_or(|at| at.elapsed() >= Duration::from_secs(2)) {
            ask(identity, Ask::Shutdown);
            asked = Some(Instant::now());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(unix)]
mod native {
    use super::{Ask, Identity};
    use std::fs::{File, OpenOptions, TryLockError};
    use std::io;
    use std::path::Path;

    pub(super) type Held = File;

    /// The lock's file, in the program's own folder.
    const LOCK: &str = "tray.lock";

    pub(super) fn claim(_identity: &Identity, dir: &Path) -> io::Result<Option<Held>> {
        let file = OpenOptions::new().write(true).create(true).truncate(false).open(dir.join(LOCK))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn ask(identity: &Identity, ask: Ask) {
        use objc2_foundation::NSDistributedNotificationCenter;
        let name = crate::ui::macos::notification(identity, ask);
        // SAFETY: the notification carries no object for the other process to
        // decode.
        unsafe {
            // At once: an app that is not in front would get it only later.
            NSDistributedNotificationCenter::defaultCenter().postNotificationName_object_userInfo_deliverImmediately(&name, None, None, true)
        };
    }

    #[cfg(not(target_os = "macos"))]
    pub(super) fn ask(_identity: &Identity, _ask: Ask) {}
}

#[cfg(windows)]
mod native {
    use super::{Ask, Identity};
    use std::fs::{File, OpenOptions, TryLockError};
    use std::io;
    use std::path::Path;
    use std::ptr;

    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
    use windows_sys::Win32::Security::{
        EqualSid, GetTokenInformation, IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, TOKEN_QUERY, TOKEN_USER, TokenUser,
        WinBuiltinAdministratorsSid, WinLocalSystemSid,
    };
    use windows_sys::Win32::System::Threading::{CreateMutexW, GetCurrentProcess, OpenProcessToken};
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW};

    /// The lock's file, in the program's own folder. Only this person writes
    /// there, so nobody else can hold it.
    const LOCK: &str = "tray.lock";

    #[derive(Debug)]
    pub(super) struct Held {
        #[allow(dead_code, reason = "held, never read")]
        lock: File,
        /// Seen by a version of the program that knows no lock.
        #[allow(dead_code, reason = "held, never read")]
        mutex: Option<Mutex>,
    }

    #[derive(Debug)]
    struct Mutex(HANDLE);

    impl Drop for Mutex {
        fn drop(&mut self) {
            // SAFETY: the handle is this value's own and closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    impl Mutex {
        /// Whether this person, the administrators or the system made it.
        /// Its name can be told by anyone signed in, and be taken first.
        fn is_trusted(&self) -> bool {
            let mut owner: PSID = ptr::null_mut();
            let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
            // SAFETY: the handle is open; the owner lies in the descriptor,
            // which is freed once, after the last use of either.
            unsafe {
                let got = GetSecurityInfo(
                    self.0,
                    SE_KERNEL_OBJECT,
                    OWNER_SECURITY_INFORMATION,
                    &mut owner,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &mut descriptor,
                );
                if got != 0 {
                    return false;
                }
                let trusted = !owner.is_null()
                    && (IsWellKnownSid(owner, WinLocalSystemSid) != 0 || IsWellKnownSid(owner, WinBuiltinAdministratorsSid) != 0 || is_this_person(owner));
                LocalFree(descriptor.cast());
                trusted
            }
        }
    }

    /// Whether `sid` is the account this program runs as.
    ///
    /// # Safety
    /// `sid` must point to a valid SID.
    unsafe fn is_this_person(sid: PSID) -> bool {
        // SAFETY: valid out-pointers, and a buffer of the length asked for,
        // aligned for what is read from it; the token is closed once.
        unsafe {
            let mut token: HANDLE = ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return false;
            }
            let mut length = 0u32;
            GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut length);
            let mut user = vec![0u64; (length as usize).div_ceil(8).max(1)];
            let got = GetTokenInformation(token, TokenUser, user.as_mut_ptr().cast(), (user.len() * 8) as u32, &mut length);
            CloseHandle(token);
            got != 0 && EqualSid(sid, (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid) != 0
        }
    }

    /// Names of every session, so one person signed in twice runs one
    /// program; their account is in the name, so another person's differs.
    fn mutex_name(identity: &Identity, domain: &str, user: &str) -> String {
        let account: String = format!("{domain}\\{user}").encode_utf16().map(|unit| format!("{unit:04X}")).collect();
        format!("Global\\{}.{account}", identity.0)
    }

    fn own_name(identity: &Identity) -> Vec<u16> {
        let of = |name| std::env::var(name).unwrap_or_default();
        crate::wide(mutex_name(identity, &of("USERDOMAIN"), &of("USERNAME")))
    }

    /// The lock decides. The mutex is held beside it for a version of the
    /// program that knows only that, and one such a version holds counts;
    /// one that cannot be opened, or is another account's, does not.
    pub(super) fn claim(identity: &Identity, dir: &Path) -> io::Result<Option<Held>> {
        let lock = OpenOptions::new().write(true).create(true).truncate(false).open(dir.join(LOCK))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(e)) => return Err(e),
        }
        let name = own_name(identity);
        // SAFETY: the name is NUL-ended; the default security may be null.
        let handle = unsafe { CreateMutexW(ptr::null(), 0, name.as_ptr()) };
        // SAFETY: reads the result of the call above, on the same thread.
        let error = unsafe { GetLastError() };
        let mutex = (!handle.is_null()).then(|| Mutex(handle));
        if error == ERROR_ALREADY_EXISTS && mutex.as_ref().is_some_and(Mutex::is_trusted) {
            return Ok(None);
        }
        Ok(Some(Held { lock, mutex }))
    }

    pub(super) fn ask(identity: &Identity, ask: Ask) {
        let class = crate::wide(crate::ui::windows::tray_class(identity));
        // SAFETY: the class name is NUL-ended; no title is asked for.
        let window = unsafe { FindWindowW(class.as_ptr(), ptr::null()) };
        if !window.is_null() {
            // SAFETY: the message carries no pointer, whoever gets it.
            unsafe { PostMessageW(window, crate::ui::windows::ask_message(ask), 0, 0) };
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_name_is_one_accounts_and_one_programs() {
            let (a, b) = (Identity("org.example.a".into()), Identity("org.example.b".into()));
            assert_eq!(mutex_name(&a, "D", "u"), "Global\\org.example.a.0044005C0075");
            assert_ne!(mutex_name(&a, "D", "u"), mutex_name(&a, "D", "v"));
            assert_ne!(mutex_name(&a, "D", "u"), mutex_name(&b, "D", "u"));
        }

        /// A mutex under the program's name that lets nobody open it, as
        /// another account's would be, stops no claim. One this person made,
        /// as an older version of the program does, does.
        #[test]
        fn only_a_mutex_of_the_same_persons_counts_as_the_program_running() {
            use windows_sys::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
            use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;

            let dir = std::env::temp_dir().join(format!("desktop-shell-mutex-{}", std::process::id()));
            crate::files::private_folder(&dir).unwrap();
            let identity = |what: &str| Identity(format!("org.example.shell-test-{what}-{}", std::process::id()));

            let closed = identity("closed");
            let nobody = crate::wide("D:");
            let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
            // SAFETY: the text is NUL-ended and the out-pointer valid.
            let made = unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(nobody.as_ptr(), SDDL_REVISION_1, &mut descriptor, ptr::null_mut()) };
            assert_ne!(made, 0);
            let security = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: descriptor, bInheritHandle: 0 };
            // SAFETY: the name is NUL-ended; the descriptor outlives the call.
            let taken = unsafe { CreateMutexW(&security, 0, own_name(&closed).as_ptr()) };
            assert!(!taken.is_null());
            let taken = Mutex(taken);
            assert!(claim(&closed, &dir).unwrap().is_some());
            drop(taken);
            // SAFETY: allocated above and freed once.
            unsafe { LocalFree(descriptor.cast()) };

            let older = identity("older");
            // SAFETY: the name is NUL-ended; the default security may be null.
            let running = Mutex(unsafe { CreateMutexW(ptr::null(), 0, own_name(&older).as_ptr()) });
            assert!(!running.0.is_null() && running.is_trusted());
            assert!(claim(&older, &dir).unwrap().is_none());
            drop(running);
            assert!(claim(&older, &dir).unwrap().is_some());
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;

    #[test]
    fn one_program_holds_the_claim_until_it_lets_go() {
        let dir = std::env::temp_dir().join(format!("desktop-shell-instance-{}", std::process::id()));
        crate::files::private_folder(&dir).unwrap();
        let identity = Identity("org.example.shell-test".into());
        let held = claim(&identity, &dir).unwrap().expect("the first");
        assert!(claim(&identity, &dir).unwrap().is_none());
        drop(held);
        assert_eq!(shut_down(&identity, &dir, Duration::from_secs(60)).unwrap(), Shutdown::Done);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
