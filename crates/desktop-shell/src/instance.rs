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
    use std::io;
    use std::path::Path;
    use std::ptr;

    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW};

    #[derive(Debug)]
    pub(super) struct Held(HANDLE);

    impl Drop for Held {
        fn drop(&mut self) {
            // SAFETY: the handle is this value's own and closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// Names of every session, so one person signed in twice runs one
    /// program; their account is in the name, so another person's differs.
    fn mutex_name(identity: &Identity, domain: &str, user: &str) -> String {
        let account: String = format!("{domain}\\{user}").encode_utf16().map(|unit| format!("{unit:04X}")).collect();
        format!("Global\\{}.{account}", identity.0)
    }

    pub(super) fn claim(identity: &Identity, _dir: &Path) -> io::Result<Option<Held>> {
        let of = |name| std::env::var(name).unwrap_or_default();
        let name = crate::wide(mutex_name(identity, &of("USERDOMAIN"), &of("USERNAME")));
        // SAFETY: the name is NUL-ended; the default security may be null.
        let handle = unsafe { CreateMutexW(ptr::null(), 0, name.as_ptr()) };
        // SAFETY: reads the result of the call above, on the same thread.
        let error = unsafe { GetLastError() };
        if handle.is_null() {
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        let held = Held(handle);
        Ok((error != ERROR_ALREADY_EXISTS).then_some(held))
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
    }
}

#[cfg(all(test, unix))]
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
