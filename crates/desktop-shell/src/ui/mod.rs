//! The icon beside the clock, its menu, the one window and its page, and the
//! loop that hands what happens to the program, one [`Event`] at a time.
//!
//! Everything here runs on the main thread. A question or a folder dialog
//! lets the system hand over more while the program is still busy with an
//! event; those wait in [`Pump`] until it is done, so an [`App`] is never
//! entered twice. Another thread reaches the loop through a [`Waker`], and
//! nothing here polls.
//!
//! The page is one document the program carries. The window shows nothing
//! else: every other navigation and every second window is refused. The page
//! sends text by `window.webkit.messageHandlers.app.postMessage` (macOS) or
//! `window.chrome.webview.postMessage` (Windows), and is sent JSON as a call
//! of its `receive` (macOS) or as a `message` event (Windows).

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::Duration;

use zeroize::Zeroizing;

use crate::instance::Identity;

#[cfg(target_os = "macos")]
pub(crate) mod macos;
#[cfg(target_os = "macos")]
use macos as native;
#[cfg(windows)]
pub(crate) mod windows;
#[cfg(windows)]
use windows as native;
#[cfg(not(any(target_os = "macos", windows)))]
mod none;
#[cfg(not(any(target_os = "macos", windows)))]
use none as native;

/// The most text taken from the page at once; more is dropped.
pub const MAX_PAGE_MESSAGE: usize = 256 << 10;
/// Events that wait while the program is busy. What the page sends and the
/// menu says beyond it is dropped; the rest comes up at most once each.
const MAX_WAITING: usize = 64;

/// What happened.
#[derive(Debug)]
pub enum Event {
    /// The loop runs and the icon is asked for. `at_sign_in` where macOS says
    /// it started this as a login item; Windows passes an argument instead.
    Started { at_sign_in: bool },
    /// The person opened the program: the icon on Windows, a second start,
    /// or its app on macOS.
    Opened,
    /// An item of the menu, by its number.
    Chosen(u32),
    /// The page sent this text. It may hold a secret.
    Page(Zeroizing<String>),
    /// [`Waker::wake`] was called since the last one.
    Woken,
    /// The person closed the window; the program runs on.
    Closed,
    /// The person asked to quit by the keyboard.
    QuitAsked,
    /// The program is told to end, by the system or by a `shut_down` of
    /// another start of it: finish and call [`Shell::quit`], asking nothing.
    MustEnd,
    /// The window cannot show a page: there is no web view on this machine.
    WindowFailed,
}

impl Event {
    /// Whether a second one says nothing the first did not.
    fn once(&self) -> bool {
        match self {
            Self::Started { .. } | Self::Opened | Self::Woken | Self::Closed | Self::QuitAsked | Self::MustEnd | Self::WindowFailed => true,
            Self::Chosen(_) | Self::Page(_) => false,
        }
    }
}

/// The program.
pub trait App {
    fn event(&mut self, event: Event, shell: &Shell<'_>);

    /// The session ends and the system waits no longer than `limit`: finish
    /// within it and return.
    fn end_now(&mut self, limit: Duration);
}

/// One line of the menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuEntry {
    Item {
        id: u32,
        text: String,
        enabled: bool,
    },
    /// Words that cannot be chosen.
    Text(String),
    Separator,
}

/// Red, green, blue.
pub type Colour = [u8; 3];

/// How the program looks.
pub struct Look {
    /// The window's title and the name of the icon.
    pub title: String,
    /// The whole page.
    pub page: String,
    /// The window's size, and the least it may have.
    pub size: (u32, u32),
    pub least: (u32, u32),
    /// The window's own ground and words, dark and light.
    pub dark: (Colour, Colour),
    pub light: (Colour, Colour),
    pub glyphs: Glyphs,
    pub words: MenuWords,
    /// A folder of the program's own for what the web view keeps (Windows).
    pub web_data: PathBuf,
}

/// The menu bar's drawing on macOS, as PNG files of 18 and 36 pixels, for a
/// light and a dark menu bar. Windows takes the program's icon, resource 1.
pub struct Glyphs {
    pub light: [&'static [u8]; 2],
    pub dark: [&'static [u8]; 2],
}

/// The words of the menu macOS shows for an app in front. It is also what
/// makes the editing keys work in the page.
pub struct MenuWords {
    pub quit: String,
    pub window: String,
    pub close: String,
    pub edit: String,
    pub undo: String,
    pub redo: String,
    pub cut: String,
    pub copy: String,
    pub paste: String,
    pub select_all: String,
}

/// A yes or no question. Windows writes its own words on the buttons, so the
/// text has to be clear without them.
pub struct Question<'a> {
    pub title: &'a str,
    pub text: &'a str,
    pub yes: &'a str,
    pub no: &'a str,
}

/// Why the loop did not start.
#[derive(Debug)]
pub enum RunError {
    /// This platform has no desktop here.
    NoDesktop,
    /// It has to be called on the main thread.
    NotMainThread,
    /// The system refused the hidden window that owns the icon.
    Os(std::io::Error),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoDesktop => f.write_str("there is no desktop support on this platform"),
            Self::NotMainThread => f.write_str("the desktop loop has to run on the main thread"),
            Self::Os(e) => write!(f, "the desktop loop did not start: {e}"),
        }
    }
}

impl std::error::Error for RunError {}

/// Run the program until it calls [`Shell::quit`]. On macOS the process ends
/// there and this does not return.
pub fn run(look: Look, identity: Identity, app: impl FnOnce(Waker) -> Box<dyn App>) -> Result<(), RunError> {
    native::run(look, identity, app)
}

/// Say something in a dialog, before the loop runs.
pub fn tell(title: &str, text: &str) {
    native::tell(title, text);
}

/// What the program may ask of the platform while it handles an event.
pub struct Shell<'a>(&'a native::Desk);

impl Shell<'_> {
    /// The words shown over the icon.
    pub fn set_tooltip(&self, text: &str) {
        self.0.set_tooltip(text);
    }

    /// The menu from the next time it opens.
    pub fn set_menu(&self, menu: Vec<MenuEntry>) {
        self.0.set_menu(menu);
    }

    /// Show the window in front, making it the first time.
    pub fn show_window(&self) {
        self.0.show_window();
    }

    /// Whether the window is on screen, and so what the page shows matters.
    pub fn window_shown(&self) -> bool {
        self.0.window_shown()
    }

    /// Send the page one JSON value. Lost while the page is not loaded.
    pub fn post(&self, json: &str) {
        self.0.post(json);
    }

    pub fn tell(&self, title: &str, text: &str) {
        self.0.tell(title, text);
    }

    pub fn confirm(&self, question: &Question<'_>) -> bool {
        self.0.confirm(question)
    }

    /// Let the person choose a folder, from `start` where that exists.
    pub fn pick_folder(&self, title: &str, start: &Path) -> Option<PathBuf> {
        self.0.pick_folder(title, start)
    }

    /// Show a folder in the system's file browser; false where it would not.
    pub fn open_folder(&self, path: &Path) -> bool {
        self.0.open_folder(path)
    }

    /// Open an address in the person's browser.
    pub fn open_address(&self, address: &'static str) -> bool {
        self.0.open_address(address)
    }

    /// End the loop.
    pub fn quit(&self) {
        self.0.quit();
    }
}

/// Reaches the loop from any thread. It holds nothing of the program and may
/// outlive the loop.
#[derive(Clone)]
pub struct Waker(native::Waker);

impl Waker {
    /// Have the program handed [`Event::Woken`].
    pub fn wake(&self) {
        self.0.wake();
    }
}

/// Hands events to the program one at a time, in order.
#[derive(Default)]
struct Pump {
    app: RefCell<Option<Box<dyn App>>>,
    waiting: RefCell<VecDeque<Event>>,
}

impl Pump {
    fn set(&self, app: Box<dyn App>) {
        *self.app.borrow_mut() = Some(app);
    }

    /// Hand over `event`, and all that came up meanwhile. While the program
    /// is busy, which is further up this same stack, it only waits.
    fn hand(&self, event: Event, desk: &native::Desk) {
        {
            let mut waiting = self.waiting.borrow_mut();
            let kind = std::mem::discriminant(&event);
            let said = event.once() && waiting.iter().any(|w| std::mem::discriminant(w) == kind);
            if !said && (event.once() || waiting.len() < MAX_WAITING) {
                waiting.push_back(event);
            }
        }
        let Ok(mut app) = self.app.try_borrow_mut() else { return };
        let Some(app) = app.as_mut() else { return };
        loop {
            let next = self.waiting.borrow_mut().pop_front();
            let Some(event) = next else { return };
            app.event(event, &Shell(desk));
        }
    }

    /// [`App::end_now`], unless the program is busy with an event.
    #[cfg_attr(not(windows), allow(dead_code, reason = "macOS waits for the program instead"))]
    fn end_now(&self, limit: Duration) {
        if let Ok(mut app) = self.app.try_borrow_mut()
            && let Some(app) = app.as_mut()
        {
            app.end_now(limit);
        }
    }
}
