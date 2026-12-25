//! Windows: an icon in the notification area owned by a window nobody sees,
//! and a WebView2 in one window that is hidden, not closed.
//!
//! The state is one [`Desk`] both windows point at. It is only ever shared,
//! never borrowed for change across a call that may let messages in, because
//! menus and dialogs run a message loop of their own.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::ptr;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_KEY_EVENT_KIND, COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN, CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2, ICoreWebView2Controller,
    ICoreWebView2EnvironmentOptions,
};
use webview2_com::{
    AcceleratorKeyPressedEventHandler, CoTaskMemPWSTR, CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    NavigationStartingEventHandler, NewWindowRequestedEventHandler, WebMessageReceivedEventHandler,
};
use windows::Win32::Foundation::{HWND as ComHwnd, RECT as ComRect};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree};
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
};
use windows::core::{HSTRING, PCWSTR, PWSTR};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::CreateSolidBrush;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL};
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_SELECT, NOTIFYICON_VERSION_4, NOTIFYICONDATAW,
    Shell_NotifyIconW, ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetClientRect, GetCursorPos,
    GetMessageW, GetSystemMetrics, GetWindowLongPtrW, HMENU, IDC_ARROW, IDOK, IsIconic, IsWindowVisible, KillTimer, LoadCursorW, LoadIconW, MB_DEFBUTTON2,
    MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MB_OKCANCEL, MB_SETFOREGROUND, MESSAGEBOX_STYLE, MF_GRAYED, MF_SEPARATOR, MF_STRING, MINMAXINFO, MSG,
    MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_RESTORE, SW_SHOW, SW_SHOWNORMAL,
    SWP_NOACTIVATE, SWP_NOZORDER, SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu,
    TranslateMessage, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DPICHANGED, WM_ENDSESSION, WM_GETMINMAXINFO, WM_KEYDOWN, WM_LBUTTONUP, WM_QUERYENDSESSION,
    WM_RBUTTONUP, WM_SIZE, WM_TIMER, WNDCLASSW, WNDPROC, WS_OVERLAPPEDWINDOW,
};
use zeroize::{Zeroize, Zeroizing};

use super::{App, Colour, Event, Look, MAX_PAGE_MESSAGE, MenuEntry, Pump, Question, RunError};
use crate::instance::{Ask, Identity};
use crate::wide;

/// Messages of the hidden window.
const TRAY: u32 = WM_APP + 1;
const OPEN: u32 = WM_APP + 2;
const SHUTDOWN: u32 = WM_APP + 3;
const WOKEN: u32 = WM_APP + 4;
const WEBVIEW_FAILED: u32 = WM_APP + 5;

/// The program's icon among its resources.
const ICON: usize = 1;
const TRAY_ICON: u32 = 1;
/// `NIN_KEYSELECT`: the icon chosen by the keyboard.
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
/// The shell may still be starting when the person signs in.
const ICON_RETRY: usize = 1;
const ICON_RETRY_MS: u32 = 1000;
/// The system ends a program that takes longer than this to end.
const SESSION_END: Duration = Duration::from_secs(4);
const KEY_W: u32 = b'W' as u32;

/// The class of the hidden window, by which another start finds it.
pub(crate) fn tray_class(identity: &Identity) -> String {
    format!("{}.Tray", identity.0)
}

pub(crate) fn ask_message(ask: Ask) -> u32 {
    match ask {
        Ask::Open => OPEN,
        Ask::Shutdown => SHUTDOWN,
    }
}

#[derive(Clone)]
pub(super) struct Waker {
    /// The hidden window, as a number: a message to one that is gone is lost.
    window: usize,
    waiting: Arc<AtomicBool>,
}

impl Waker {
    pub(super) fn wake(&self) {
        if !self.waiting.swap(true, Ordering::AcqRel) {
            // SAFETY: posting is allowed from any thread, to any window, and
            // this message carries nothing.
            unsafe { PostMessageW(self.window as HWND, WOKEN, 0, 0) };
        }
    }
}

pub(super) struct Desk {
    look: Look,
    pump: Pump,
    tray: Cell<HWND>,
    window: Cell<HWND>,
    controller: RefCell<Option<ICoreWebView2Controller>>,
    view: RefCell<Option<ICoreWebView2>>,
    menu: RefCell<Vec<MenuEntry>>,
    menu_open: Cell<bool>,
    tooltip: RefCell<String>,
    icon_added: Cell<bool>,
    /// The shell sends the newer notifications; see [`Desk::tray_event`].
    version4: Cell<bool>,
    /// The message the shell sends when it starts again and forgot the icon.
    taskbar_created: u32,
    woken: Arc<AtomicBool>,
}

pub(super) fn run(look: Look, identity: Identity, app: impl FnOnce(super::Waker) -> Box<dyn App>) -> Result<(), RunError> {
    // SAFETY: this thread owns every COM object made here. A failure shows
    // up as a web view that does not start, which is handled.
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    register_for_restart();
    let desk = Rc::new(Desk {
        tooltip: RefCell::new(look.title.clone()),
        look,
        pump: Pump::default(),
        tray: Cell::new(ptr::null_mut()),
        window: Cell::new(ptr::null_mut()),
        controller: RefCell::default(),
        view: RefCell::default(),
        menu: RefCell::default(),
        menu_open: Cell::new(false),
        icon_added: Cell::new(false),
        version4: Cell::new(false),
        // SAFETY: the name is NUL-ended.
        taskbar_created: unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) },
        woken: Arc::default(),
    });

    let class = tray_class(&identity);
    register_class(&class, Some(tray_proc), None).map_err(RunError::Os)?;
    let name = wide(&class);
    // SAFETY: the class is registered; an ordinary window that is never
    // shown, because the shell only accepts menus from a top-level one.
    let tray =
        unsafe { CreateWindowExW(0, name.as_ptr(), ptr::null(), 0, 0, 0, 0, 0, ptr::null_mut(), ptr::null_mut(), GetModuleHandleW(ptr::null()), ptr::null()) };
    if tray.is_null() {
        return Err(RunError::Os(std::io::Error::last_os_error()));
    }
    desk.tray.set(tray);
    desk.pump.set(app(super::Waker(Waker { window: tray as usize, waiting: desk.woken.clone() })));
    // SAFETY: the pointer stays good until it is taken back below: `desk` is
    // held by this function, which outlives the message loop.
    unsafe { SetWindowLongPtrW(tray, GWLP_USERDATA, Rc::as_ptr(&desk) as isize) };
    desk.add_icon();
    desk.hand(Event::Started { at_sign_in: false });

    let mut message = MSG::default();
    let end = loop {
        // SAFETY: `message` is writable.
        match unsafe { GetMessageW(&mut message, ptr::null_mut(), 0, 0) } {
            0 => break Ok(()),
            -1 => break Err(RunError::Os(std::io::Error::last_os_error())),
            // SAFETY: the message was just filled in.
            _ => unsafe {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            },
        }
    };
    desk.close();
    end
}

/// Started again by Windows after an installer closed it, as at sign-in.
fn register_for_restart() {
    use windows_sys::Win32::System::Recovery::{RESTART_NO_CRASH, RESTART_NO_HANG, RESTART_NO_REBOOT, RegisterApplicationRestart};
    const AT_SIGN_IN: &str = "--login-start";
    // Started with something of its own, such as another folder: that is not
    // for the system to repeat.
    if std::env::args_os().skip(1).any(|a| a != AT_SIGN_IN) {
        return;
    }
    let line = wide(AT_SIGN_IN);
    // SAFETY: the text is NUL-ended.
    unsafe { RegisterApplicationRestart(line.as_ptr(), RESTART_NO_CRASH | RESTART_NO_HANG | RESTART_NO_REBOOT) };
}

fn register_class(name: &str, procedure: WNDPROC, ground: Option<Colour>) -> std::io::Result<()> {
    let name = wide(name);
    // SAFETY: the icon is the program's own resource, which may be missing in
    // a test build, and the arrow the system's.
    let class = unsafe {
        let instance = GetModuleHandleW(ptr::null());
        WNDCLASSW {
            lpfnWndProc: procedure,
            lpszClassName: name.as_ptr(),
            hInstance: instance,
            hIcon: LoadIconW(instance, ICON as *const u16),
            hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
            hbrBackground: ground.map_or(ptr::null_mut(), |c| CreateSolidBrush(colour(c))),
            ..Default::default()
        }
    };
    // SAFETY: the name is NUL-ended and copied; the procedure is a function
    // of this program.
    if unsafe { RegisterClassW(&class) } == 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
}

/// The state of a window of this module, once it was given one.
///
/// # Safety
/// `window` is one of the two windows made here.
unsafe fn desk<'a>(window: HWND) -> Option<&'a Desk> {
    // SAFETY: the value is null or the pointer `run` or `make_window` set,
    // which stays good until after both windows are destroyed. It is only
    // ever shared.
    unsafe { (GetWindowLongPtrW(window, GWLP_USERDATA) as *const Desk).as_ref() }
}

unsafe extern "system" fn tray_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: only the hidden window has this procedure.
    let Some(desk) = (unsafe { desk(window) }) else {
        // SAFETY: the system's own handling, with what it sent.
        return unsafe { DefWindowProcW(window, message, wparam, lparam) };
    };
    match message {
        TRAY => desk.tray_event(lparam as u32 & 0xFFFF),
        OPEN => desk.hand(Event::Opened),
        SHUTDOWN => desk.hand(Event::MustEnd),
        WOKEN => {
            // Cleared before the program looks, so that what comes after its
            // look wakes it again.
            desk.woken.store(false, Ordering::Release);
            desk.hand(Event::Woken);
        }
        WEBVIEW_FAILED => {
            desk.drop_window();
            desk.hand(Event::WindowFailed);
        }
        WM_TIMER if wparam == ICON_RETRY => desk.add_icon(),
        WM_QUERYENDSESSION => return 1,
        // The session ends, or an installer closes the program. Windows may
        // end the process as soon as this returns.
        WM_ENDSESSION => {
            if wparam != 0 {
                desk.pump.end_now(SESSION_END);
                desk.quit();
            }
        }
        other if other == desk.taskbar_created && other != 0 => {
            desk.icon_added.set(false);
            desk.add_icon();
        }
        // SAFETY: as above.
        _ => return unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
    0
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: only the shown window has this procedure.
    let desk = unsafe { desk(window) };
    match (message, desk) {
        (WM_SIZE, Some(desk)) => {
            let controller = desk.controller.borrow().clone();
            if let Some(controller) = controller {
                // SAFETY: the controller belongs to this window and thread.
                let _ = unsafe { controller.SetBounds(client_rect(window)) };
            }
        }
        (WM_GETMINMAXINFO, Some(desk)) => {
            let (width, height) = scaled(desk.look.least);
            // SAFETY: with this message `lparam` is a `MINMAXINFO` of the
            // system's, writable while it is handled.
            unsafe { (*(lparam as *mut MINMAXINFO)).ptMinTrackSize = POINT { x: width, y: height } };
        }
        (WM_DPICHANGED, _) => {
            // SAFETY: with this message `lparam` is a rectangle of the
            // system's: where the window goes on its new screen.
            unsafe {
                let to = &*(lparam as *const RECT);
                SetWindowPos(window, ptr::null_mut(), to.left, to.top, to.right - to.left, to.bottom - to.top, SWP_NOZORDER | SWP_NOACTIVATE);
            }
        }
        (WM_KEYDOWN, desk) if wparam as u32 == KEY_W && control_is_down() => close(window, desk),
        (WM_CLOSE, desk) => close(window, desk),
        // SAFETY: the system's own handling, with what it sent.
        _ => return unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
    0
}

impl Desk {
    fn hand(&self, event: Event) {
        self.pump.hand(event, self);
    }

    fn icon_data(&self) -> NOTIFYICONDATAW {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.tray.get(),
            uID: TRAY_ICON,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
            uCallbackMessage: TRAY,
            // SAFETY: the program's own icon resource.
            hIcon: unsafe { LoadIconW(GetModuleHandleW(ptr::null()), ICON as *const u16) },
            ..Default::default()
        };
        // The last unit stays the NUL.
        let room = data.szTip.len().saturating_sub(1);
        for (to, unit) in data.szTip.iter_mut().take(room).zip(self.tooltip.borrow().encode_utf16()) {
            *to = unit;
        }
        data
    }

    /// Put the icon up, or try again shortly.
    fn add_icon(&self) {
        let mut data = self.icon_data();
        // SAFETY: `data` is filled in, and the timer belongs to the window.
        unsafe {
            if Shell_NotifyIconW(NIM_ADD, &data) == 0 {
                SetTimer(self.tray.get(), ICON_RETRY, ICON_RETRY_MS, None);
                return;
            }
            KillTimer(self.tray.get(), ICON_RETRY);
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            self.version4.set(Shell_NotifyIconW(NIM_SETVERSION, &data) != 0);
        }
        self.icon_added.set(true);
    }

    /// A newer shell sends each click twice, once under its older name,
    /// which is then passed over.
    fn tray_event(&self, event: u32) {
        match event {
            WM_LBUTTONUP | WM_RBUTTONUP if self.version4.get() => {}
            WM_LBUTTONUP | NIN_SELECT | NIN_KEYSELECT => self.hand(Event::Opened),
            WM_RBUTTONUP | WM_CONTEXTMENU => self.show_menu(),
            _ => {}
        }
    }

    fn show_menu(&self) {
        // The menu lets messages in, another click on the icon among them.
        if self.menu_open.replace(true) {
            return;
        }
        let entries = self.menu.borrow().clone();
        // SAFETY: the menu is made, used and destroyed here, and its words
        // live through each call. The window has to be in front for the menu
        // to close when the person clicks elsewhere.
        let chosen = unsafe {
            let menu = CreatePopupMenu();
            for (at, entry) in entries.iter().enumerate() {
                append(menu, at, entry);
            }
            let mut point = POINT::default();
            GetCursorPos(&mut point);
            SetForegroundWindow(self.tray.get());
            let chosen = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, point.x, point.y, 0, self.tray.get(), ptr::null());
            DestroyMenu(menu);
            chosen
        };
        self.menu_open.set(false);
        // 0 is none; the place of the entry is the command less one.
        let entry = usize::try_from(chosen).ok().and_then(|c| c.checked_sub(1)).and_then(|at| entries.get(at));
        if let Some(MenuEntry::Item { id, .. }) = entry {
            self.hand(Event::Chosen(*id));
        }
    }

    pub(super) fn set_tooltip(&self, text: &str) {
        if *self.tooltip.borrow() == text {
            return;
        }
        *self.tooltip.borrow_mut() = text.to_string();
        if self.icon_added.get() {
            // SAFETY: the data is filled in and names the icon put up above.
            unsafe { Shell_NotifyIconW(NIM_MODIFY, &self.icon_data()) };
        }
    }

    pub(super) fn set_menu(&self, menu: Vec<MenuEntry>) {
        *self.menu.borrow_mut() = menu;
    }

    pub(super) fn show_window(&self) {
        if self.window.get().is_null() && self.make_window().is_err() {
            self.webview_failed();
            return;
        }
        // Until the web view is there the window would be an empty frame;
        // `attach` shows it.
        if self.controller.borrow().is_some() {
            show(self.window.get());
        }
    }

    pub(super) fn window_shown(&self) -> bool {
        // SAFETY: only asks about a window of this program.
        !self.window.get().is_null() && unsafe { IsWindowVisible(self.window.get()) } != 0
    }

    fn webview_failed(&self) {
        // SAFETY: the hidden window is this program's own.
        unsafe { PostMessageW(self.tray.get(), WEBVIEW_FAILED, 0, 0) };
    }

    fn make_window(&self) -> windows::core::Result<()> {
        let dark = apps_are_dark();
        let (ground, words) = if dark { self.look.dark } else { self.look.light };
        let class = format!("{}.Window", self.look.title);
        // The second time, after a web view that did not start, the class is
        // there already.
        let _ = register_class(&class, Some(window_proc), Some(ground));
        let (class, title) = (wide(&class), wide(&self.look.title));
        let (width, height) = scaled(self.look.size);
        // SAFETY: the class is registered and the texts are NUL-ended.
        let window = unsafe {
            let (across, down) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
            let (width, height) = (width.min(across), height.min(down));
            let (x, y) = ((across - width) / 2, (down - height) / 2);
            CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                x,
                y,
                width,
                height,
                ptr::null_mut(),
                ptr::null_mut(),
                GetModuleHandleW(ptr::null()),
                ptr::null(),
            )
        };
        if window.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        dress(window, dark, ground, words);
        // SAFETY: as for the hidden window in `run`: the state outlives both.
        unsafe { SetWindowLongPtrW(window, GWLP_USERDATA, ptr::from_ref(self) as isize) };
        self.window.set(window);
        self.start_webview(window)
    }

    /// Both steps answer later, in this thread's message loop, and find the
    /// state through the window, which may be gone by then.
    fn start_webview(&self, window: HWND) -> windows::core::Result<()> {
        let tray = self.tray.get();
        let failed = move || {
            // SAFETY: a message to a window that is gone is lost.
            unsafe { PostMessageW(tray, WEBVIEW_FAILED, 0, 0) };
        };
        let on_environment = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |result, environment| {
            let (Ok(()), Some(environment)) = (result, environment) else {
                failed();
                return Ok(());
            };
            let on_controller = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |result, controller| {
                // SAFETY: the hidden window outlives every answer, which come
                // from the loop that ends with it.
                let desk = unsafe { desk(tray) };
                match (result, controller, desk) {
                    (Ok(()), Some(controller), Some(desk)) if desk.window.get() == window => {
                        if desk.attach(window, &controller).is_err() {
                            failed();
                        }
                    }
                    _ => failed(),
                }
                Ok(())
            }));
            // SAFETY: called on the thread that owns the window.
            if unsafe { environment.CreateCoreWebView2Controller(ComHwnd(window), &on_controller) }.is_err() {
                failed();
            }
            Ok(())
        }));
        let data = wide(&self.look.web_data);
        // SAFETY: the path is NUL-ended through the call; the handler is
        // counted by WebView2.
        unsafe { CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), PCWSTR(data.as_ptr()), None::<&ICoreWebView2EnvironmentOptions>, &on_environment) }
    }

    /// Put the page in the window and show it.
    fn attach(&self, window: HWND, controller: &ICoreWebView2Controller) -> windows::core::Result<()> {
        let tray = self.tray.get();
        // The page itself is the first navigation; there is no second.
        let loaded = Cell::new(false);
        let on_navigation = NavigationStartingEventHandler::create(Box::new(move |_, arguments| {
            if let Some(arguments) = arguments.filter(|_| loaded.replace(true)) {
                // SAFETY: allowed while the event is handled.
                unsafe { arguments.SetCancel(true) }?;
            }
            Ok(())
        }));
        let on_new_window = NewWindowRequestedEventHandler::create(Box::new(|_, arguments| {
            if let Some(arguments) = arguments {
                // SAFETY: handled, with no window given: none opens.
                unsafe { arguments.SetHandled(true) }?;
            }
            Ok(())
        }));
        let on_message = WebMessageReceivedEventHandler::create(Box::new(move |_, arguments| {
            let Some(arguments) = arguments else { return Ok(()) };
            let mut text = PWSTR::null();
            // SAFETY: on success the text is this function's to free, which
            // `taken` does.
            let text = unsafe {
                arguments.TryGetWebMessageAsString(&mut text)?;
                taken(text)
            };
            // SAFETY: as in `start_webview`.
            if let (Some(text), Some(desk)) = (text, unsafe { desk(tray) }) {
                desk.hand(Event::Page(text));
            }
            Ok(())
        }));
        let on_key = AcceleratorKeyPressedEventHandler::create(Box::new(move |_, arguments| {
            let Some(arguments) = arguments else { return Ok(()) };
            let (mut kind, mut key) = (COREWEBVIEW2_KEY_EVENT_KIND::default(), 0);
            // SAFETY: read, and answered, while the event is handled.
            unsafe {
                arguments.KeyEventKind(&mut kind)?;
                arguments.VirtualKey(&mut key)?;
                if kind == COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN && key == KEY_W && control_is_down() {
                    arguments.SetHandled(true)?;
                    PostMessageW(window, WM_CLOSE, 0, 0);
                }
            }
            Ok(())
        }));
        // SAFETY: the controller was just made for this window, on the thread
        // that owns it; WebView2 counts the handlers. The tokens would take
        // them off again, which never happens.
        let view = unsafe {
            controller.SetBounds(client_rect(window))?;
            controller.SetIsVisible(true)?;
            let view = controller.CoreWebView2()?;
            let settings = view.Settings()?;
            settings.SetAreDevToolsEnabled(false)?;
            settings.SetIsStatusBarEnabled(false)?;
            settings.SetAreHostObjectsAllowed(false)?;
            let mut token = 0;
            view.add_NavigationStarting(&on_navigation, &mut token)?;
            view.add_NewWindowRequested(&on_new_window, &mut token)?;
            view.add_WebMessageReceived(&on_message, &mut token)?;
            controller.add_AcceleratorKeyPressed(&on_key, &mut token)?;
            view.NavigateToString(&HSTRING::from(self.look.page.as_str()))?;
            view
        };
        *self.view.borrow_mut() = Some(view);
        *self.controller.borrow_mut() = Some(controller.clone());
        show(window);
        Ok(())
    }

    pub(super) fn post(&self, json: &str) {
        let view = self.view.borrow().clone();
        if let Some(view) = view {
            // SAFETY: the view belongs to this thread.
            let _ = unsafe { view.PostWebMessageAsJson(&HSTRING::from(json)) };
        }
    }

    /// The window dialogs belong to: the shown one, if it is.
    fn owner(&self) -> HWND {
        if self.window_shown() { self.window.get() } else { ptr::null_mut() }
    }

    pub(super) fn tell(&self, title: &str, text: &str) {
        message_box(self.owner(), title, text, MB_ICONINFORMATION | MB_OK);
    }

    pub(super) fn confirm(&self, question: &Question<'_>) -> bool {
        // Cancel is what a stray Enter chooses.
        message_box(self.owner(), question.title, question.text, MB_ICONWARNING | MB_OKCANCEL | MB_DEFBUTTON2) == IDOK
    }

    pub(super) fn pick_folder(&self, title: &str, start: &Path) -> Option<PathBuf> {
        // SAFETY: all of it on this thread, which has COM started; the name
        // the item gives is freed by its own function.
        unsafe {
            let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            dialog.SetOptions(FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM).ok()?;
            let _ = dialog.SetTitle(&HSTRING::from(title));
            if let Ok(folder) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(start), None) {
                let _ = dialog.SetFolder(&folder);
            }
            dialog.Show(Some(ComHwnd(self.owner()))).ok()?;
            let name = dialog.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = <std::ffi::OsString as std::os::windows::ffi::OsStringExt>::from_wide(name.as_wide());
            CoTaskMemFree(Some(name.0.cast()));
            Some(path.into())
        }
    }

    pub(super) fn open_folder(&self, path: &Path) -> bool {
        // "explore" never runs what the path names.
        shell_execute("explore", path.as_os_str())
    }

    pub(super) fn open_address(&self, address: &'static str) -> bool {
        shell_execute("open", address.as_ref())
    }

    pub(super) fn quit(&self) {
        // SAFETY: ends this thread's loop once it is back in it.
        unsafe { PostQuitMessage(0) };
    }

    fn drop_window(&self) {
        self.view.borrow_mut().take();
        let controller = self.controller.borrow_mut().take();
        if let Some(controller) = controller {
            // SAFETY: the controller belongs to this thread.
            let _ = unsafe { controller.Close() };
        }
        let window = self.window.replace(ptr::null_mut());
        if !window.is_null() {
            // SAFETY: the window is this thread's; it no longer sees the
            // state.
            unsafe {
                SetWindowLongPtrW(window, GWLP_USERDATA, 0);
                DestroyWindow(window);
            }
        }
    }

    /// After the loop: nothing points at the state any more.
    fn close(&self) {
        self.drop_window();
        // SAFETY: the data names this program's icon, and the window is this
        // thread's own.
        unsafe {
            if self.icon_added.get() {
                Shell_NotifyIconW(NIM_DELETE, &self.icon_data());
            }
            SetWindowLongPtrW(self.tray.get(), GWLP_USERDATA, 0);
            DestroyWindow(self.tray.get());
        }
    }
}

/// The text WebView2 handed over, unless it is too long. Its copy is wiped
/// and freed.
///
/// # Safety
/// `text` is null or a NUL-ended text the caller owns.
unsafe fn taken(text: PWSTR) -> Option<Zeroizing<String>> {
    if text.is_null() {
        return None;
    }
    // SAFETY: by this function's contract; the units are only written before
    // the free.
    unsafe {
        let units = std::slice::from_raw_parts_mut(text.0, text.len());
        let copy = (units.len() <= MAX_PAGE_MESSAGE).then(|| Zeroizing::new(String::from_utf16_lossy(units)));
        units.zeroize();
        drop(CoTaskMemPWSTR::from(text));
        copy
    }
}

/// # Safety
/// `menu` is a menu of this program.
unsafe fn append(menu: HMENU, at: usize, entry: &MenuEntry) {
    let (flags, text) = match entry {
        MenuEntry::Separator => (MF_SEPARATOR, ""),
        MenuEntry::Text(text) => (MF_STRING | MF_GRAYED, text.as_str()),
        MenuEntry::Item { text, enabled: false, .. } => (MF_STRING | MF_GRAYED, text.as_str()),
        MenuEntry::Item { text, enabled: true, .. } => (MF_STRING, text.as_str()),
    };
    // One `&` would underline the letter after it.
    let text = wide(text.replace('&', "&&"));
    // SAFETY: by this function's contract; the text is NUL-ended.
    unsafe { AppendMenuW(menu, flags, at + 1, text.as_ptr()) };
}

pub(super) fn tell(title: &str, text: &str) {
    message_box(ptr::null_mut(), title, text, MB_ICONWARNING | MB_OK);
}

fn message_box(owner: HWND, title: &str, text: &str, style: MESSAGEBOX_STYLE) -> i32 {
    let (title, text) = (wide(title), wide(text));
    // SAFETY: both texts are NUL-ended through the call.
    unsafe { MessageBoxW(owner, text.as_ptr(), title.as_ptr(), style | MB_SETFOREGROUND) }
}

fn shell_execute(verb: &str, target: &std::ffi::OsStr) -> bool {
    let (verb, target) = (wide(verb), wide(target));
    // SAFETY: both texts are NUL-ended through the call. Above 32 is success.
    unsafe { ShellExecuteW(ptr::null_mut(), verb.as_ptr(), target.as_ptr(), ptr::null(), ptr::null(), SW_SHOWNORMAL) as isize > 32 }
}

fn show(window: HWND) {
    // SAFETY: the window is this thread's own.
    unsafe {
        ShowWindow(window, if IsIconic(window) != 0 { SW_RESTORE } else { SW_SHOW });
        SetForegroundWindow(window);
    }
}

/// The person closed the window: it is only hidden.
fn close(window: HWND, desk: Option<&Desk>) {
    hide(window);
    if let Some(desk) = desk {
        desk.hand(Event::Closed);
    }
}

fn hide(window: HWND) {
    // SAFETY: as above.
    unsafe { ShowWindow(window, SW_HIDE) };
}

fn control_is_down() -> bool {
    // SAFETY: only reads the state of a key; its high bit is "down".
    unsafe { GetKeyState(i32::from(VK_CONTROL)) < 0 }
}

/// A size in the pixels of the main screen.
fn scaled((width, height): (u32, u32)) -> (i32, i32) {
    // SAFETY: only reads a number.
    let dpi = unsafe { GetDpiForSystem() };
    let scale = |n: u32| i32::try_from(n.saturating_mul(dpi) / 96).unwrap_or(i32::MAX);
    (scale(width), scale(height))
}

fn client_rect(window: HWND) -> ComRect {
    let mut rect = RECT::default();
    // SAFETY: `rect` is writable.
    unsafe { GetClientRect(window, &mut rect) };
    ComRect { left: 0, top: 0, right: rect.right, bottom: rect.bottom }
}

fn colour([r, g, b]: Colour) -> u32 {
    u32::from_le_bytes([r, g, b, 0])
}

/// The caption in the page's colours. Windows 10 refuses some of it and
/// keeps its own.
fn dress(window: HWND, dark: bool, ground: Colour, words: Colour) {
    let attributes = [
        (DWMWA_USE_IMMERSIVE_DARK_MODE, u32::from(dark)),
        (DWMWA_CAPTION_COLOR, colour(ground)),
        (DWMWA_TEXT_COLOR, colour(words)),
        (DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND as u32),
    ];
    for (attribute, value) in attributes {
        // SAFETY: each of these attributes is four bytes, which are copied.
        unsafe { DwmSetWindowAttribute(window, attribute as u32, (&raw const value).cast(), size_of::<u32>() as u32) };
    }
}

/// Whether apps are dark, which the page follows too. Unsaid is light.
fn apps_are_dark() -> bool {
    let (key, name) = (wide("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"), wide("AppsUseLightTheme"));
    let (mut light, mut size) = (1u32, size_of::<u32>() as u32);
    // SAFETY: the texts are NUL-ended, and `light` is the `size` bytes given.
    let got = unsafe { RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_DWORD, ptr::null_mut(), (&raw mut light).cast(), &mut size) };
    got == 0 && light == 0
}
