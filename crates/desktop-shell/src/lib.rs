//! What a small desktop program needs of its platform: an icon beside the
//! clock with a menu, one window showing a page the program carries, one
//! child process it runs, one instance per person, and a start at sign-in.
//!
//! Nothing here names a product. [`ui`] holds the event loop and the window,
//! [`child`] the child process, [`instance`] the one running program,
//! [`autostart`] the start at sign-in, [`relaunch`] the start of a program
//! that was replaced on disk, [`files`] small files and free space and
//! [`locale`] the languages the person reads.
//!
//! macOS and Windows are the platforms it is for. Elsewhere it compiles, so
//! that the workspace does, and [`ui::run`] says that there is no desktop.

pub mod autostart;
pub mod child;
pub mod files;
pub mod instance;
pub mod locale;
pub mod relaunch;
pub mod ui;

/// A NUL-ended UTF-16 copy of `text`.
#[cfg(windows)]
pub(crate) fn wide(text: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    text.as_ref().encode_wide().chain(Some(0)).collect()
}
