//! Starting this program when the person signs in: a value of their own Run
//! key on Windows, the app's login item on macOS. Nothing here needs an
//! administrator, and no other account is touched.

/// Whether the program starts at sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    On,
    Off,
    /// It is registered, and the person has to allow it in the system's
    /// settings.
    NeedsApproval,
    /// This program cannot be registered: on macOS, one that is not run from
    /// its app folder.
    NotAvailable,
}

/// Why the registration could not be read or changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    NotAvailable,
    /// The registry's error code.
    Registry(u32),
    /// The code of the system's login item service.
    Service(isize),
    /// This program's own path could not be read.
    OwnPath,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAvailable => f.write_str("this program cannot be started at sign-in from where it is"),
            Self::Registry(code) => write!(f, "the registry answered with error {code}"),
            Self::Service(code) => write!(f, "the login item service answered with error {code}"),
            Self::OwnPath => f.write_str("the path of this program could not be read"),
        }
    }
}

impl std::error::Error for Error {}

/// The registration of this program.
#[derive(Debug, Clone, Copy)]
pub struct Autostart {
    /// The Run key's value on Windows; the app itself is the name on macOS.
    pub name: &'static str,
    /// The argument that tells a start at sign-in from one by the person
    /// (Windows only: macOS passes none).
    pub argument: &'static str,
}

#[cfg(target_os = "macos")]
mod native {
    use super::{Autostart, Error, State};
    use objc2::msg_send;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2_foundation::NSError;

    #[link(name = "ServiceManagement", kind = "framework")]
    unsafe extern "C" {}

    /// `SMAppServiceStatus`.
    const NOT_REGISTERED: isize = 0;
    const ENABLED: isize = 1;
    const REQUIRES_APPROVAL: isize = 2;
    const NOT_FOUND: isize = 3;

    /// The running app's own login item (macOS 13 and later).
    fn service() -> Option<Retained<AnyObject>> {
        crate::relaunch::app_bundle()?;
        let class = AnyClass::get(c"SMAppService")?;
        // SAFETY: `+[SMAppService mainAppService]` takes nothing and returns
        // an object that may be used on any thread.
        unsafe { msg_send![class, mainAppService] }
    }

    impl Autostart {
        pub fn state(&self) -> Result<State, Error> {
            let Some(service) = service() else { return Ok(State::NotAvailable) };
            // SAFETY: `-[SMAppService status]` returns an `NSInteger` enum.
            let status: isize = unsafe { msg_send![&service, status] };
            Ok(match status {
                ENABLED => State::On,
                REQUIRES_APPROVAL => State::NeedsApproval,
                NOT_REGISTERED | NOT_FOUND => State::Off,
                _ => State::NotAvailable,
            })
        }

        pub fn enable(&self) -> Result<(), Error> {
            let service = service().ok_or(Error::NotAvailable)?;
            // SAFETY: the method takes an `NSError **` and returns a `BOOL`,
            // which is what this form of `msg_send!` calls for.
            let done: Result<(), Retained<NSError>> = unsafe { msg_send![&service, registerAndReturnError: _] };
            done.map_err(|e| Error::Service(e.code()))
        }

        pub fn disable(&self) -> Result<(), Error> {
            if self.state()? == State::Off {
                return Ok(());
            }
            let service = service().ok_or(Error::NotAvailable)?;
            // SAFETY: as in `enable`.
            let done: Result<(), Retained<NSError>> = unsafe { msg_send![&service, unregisterAndReturnError: _] };
            done.map_err(|e| Error::Service(e.code()))
        }
    }
}

#[cfg(windows)]
mod native {
    use super::{Autostart, Error, State};
    use std::ptr;

    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SAM_FLAGS, REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegQueryValueExW,
        RegSetValueExW,
    };

    const RUN: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";

    struct Key(HKEY);

    impl Key {
        fn open(access: REG_SAM_FLAGS) -> Result<Self, Error> {
            let (mut key, path): (HKEY, _) = (ptr::null_mut(), crate::wide(RUN));
            // SAFETY: the path is NUL-ended and `key` writable; the class,
            // the security and the disposition may be null.
            let status = unsafe { RegCreateKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, ptr::null(), 0, access, ptr::null(), &mut key, ptr::null_mut()) };
            ok(status).map(|()| Self(key))
        }
    }

    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: the key is this value's own and closed once.
            unsafe { RegCloseKey(self.0) };
        }
    }

    fn ok(status: u32) -> Result<(), Error> {
        if status == ERROR_SUCCESS { Ok(()) } else { Err(Error::Registry(status)) }
    }

    impl Autostart {
        pub fn state(&self) -> Result<State, Error> {
            let key = Key::open(KEY_QUERY_VALUE)?;
            let name = crate::wide(self.name);
            // SAFETY: the name is NUL-ended, and only whether the value is
            // there is asked, so every output may be null.
            let status = unsafe { RegQueryValueExW(key.0, name.as_ptr(), ptr::null(), ptr::null_mut(), ptr::null_mut(), ptr::null_mut()) };
            match status {
                ERROR_FILE_NOT_FOUND => Ok(State::Off),
                status => ok(status).map(|()| State::On),
            }
        }

        pub fn enable(&self) -> Result<(), Error> {
            let exe = std::env::current_exe().map_err(|_| Error::OwnPath)?;
            let mut command = std::ffi::OsString::from("\"");
            command.push(&exe);
            command.push("\" ");
            command.push(self.argument);
            let (name, command) = (crate::wide(self.name), crate::wide(command));
            let size = u32::try_from(size_of_val(command.as_slice())).map_err(|_| Error::OwnPath)?;
            let key = Key::open(KEY_SET_VALUE)?;
            // SAFETY: the name and the text are NUL-ended, and `size` counts
            // the text's bytes with its NUL.
            ok(unsafe { RegSetValueExW(key.0, name.as_ptr(), 0, REG_SZ, command.as_ptr().cast(), size) })
        }

        pub fn disable(&self) -> Result<(), Error> {
            let key = Key::open(KEY_SET_VALUE)?;
            let name = crate::wide(self.name);
            // SAFETY: the name is NUL-ended.
            match unsafe { RegDeleteValueW(key.0, name.as_ptr()) } {
                ERROR_FILE_NOT_FOUND => Ok(()),
                status => ok(status),
            }
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
impl Autostart {
    pub fn state(&self) -> Result<State, Error> {
        Ok(State::NotAvailable)
    }

    pub fn enable(&self) -> Result<(), Error> {
        Err(Error::NotAvailable)
    }

    pub fn disable(&self) -> Result<(), Error> {
        Err(Error::NotAvailable)
    }
}
