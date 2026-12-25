//! macOS: a status item, and a `WKWebView` in one window that is hidden, not
//! closed. The app is an accessory: no Dock icon.

use std::cell::{Cell, OnceCell, RefCell};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use block2::{DynBlock, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool, ProtocolObject, Sel};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAccessibility, NSAlert, NSAlertFirstButtonReturn, NSAppearance, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSApplication,
    NSApplicationActivationPolicy, NSApplicationDelegate, NSApplicationTerminateReply, NSAutoresizingMaskOptions, NSBackingStoreType, NSBitmapImageRep,
    NSColor, NSImage, NSMenu, NSMenuDelegate, NSMenuItem, NSModalResponse, NSOpenPanel, NSSquareStatusItemLength, NSStatusBar, NSStatusItem, NSWindow,
    NSWindowDelegate, NSWindowStyleMask, NSWorkspace,
};
use objc2_foundation::{NSArray, NSData, NSDistributedNotificationCenter, NSNotification, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSURL};
use objc2_web_kit::{
    WKNavigationAction, WKNavigationActionPolicy, WKNavigationDelegate, WKScriptMessage, WKScriptMessageHandler, WKUIDelegate, WKUserContentController,
    WKWebView, WKWebViewConfiguration, WKWebsiteDataStore, WKWindowFeatures,
};
use zeroize::Zeroizing;

use super::{App, Colour, Event, Glyphs, Look, MAX_PAGE_MESSAGE, MenuEntry, Pump, Question, RunError};
use crate::instance::{Ask, Identity};

/// The drawing's size in points; the second file has twice the pixels.
const GLYPH_POINTS: f64 = 18.0;
/// `NSModalResponseOK`, a header macro the bindings leave out.
const MODAL_OK: NSModalResponse = 1;
/// The address of a document loaded from text.
const OWN_PAGE: &str = "about:blank";
/// What the page's messages are sent to.
const HANDLER: &str = "app";

/// The name of the notification that carries `ask`.
pub(crate) fn notification(identity: &Identity, ask: Ask) -> Retained<NSString> {
    let word = match ask {
        Ask::Open => "open",
        Ask::Shutdown => "shutdown",
    };
    NSString::from_str(&format!("{}.{word}", identity.0))
}

pub(super) fn run(look: Look, identity: Identity, app: impl FnOnce(super::Waker) -> Box<dyn App>) -> Result<(), RunError> {
    let mtm = MainThreadMarker::new().ok_or(RunError::NotMainThread)?;
    let application = NSApplication::sharedApplication(mtm);
    application.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    // Never released: the application holds its delegate weakly, and a waker
    // on another thread points at it.
    let desk: &'static Desk = Box::leak(Box::new(Desk::new(mtm, look, identity)));
    desk.ivars().pump.set(app(super::Waker(Waker { desk: desk.as_any(), waiting: desk.ivars().woken.clone() })));
    application.setDelegate(Some(ProtocolObject::from_ref(desk)));
    application.run();
    Ok(())
}

pub(super) fn tell(title: &str, text: &str) {
    match MainThreadMarker::new() {
        Some(mtm) => {
            alert(mtm, title, text, &[]);
        }
        None => eprintln!("{title}: {text}"),
    }
}

/// Which button was pressed, from 0. With none given there is an OK.
fn alert(mtm: MainThreadMarker, title: &str, text: &str, buttons: &[&str]) -> isize {
    // An app without a Dock icon is not in front when its menu closes, and
    // the question would open behind the one that is.
    come_forward(mtm);
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(text));
    for button in buttons {
        alert.addButtonWithTitle(&NSString::from_str(button));
    }
    alert.runModal() - NSAlertFirstButtonReturn
}

/// Whether the event that opened this app says it is a login item. Only
/// known while that event is handled, which is at launch.
fn started_as_login_item() -> bool {
    /// Four letter codes of the event: open application, its property data,
    /// and launched as a login item.
    const OPEN: u32 = u32::from_be_bytes(*b"oapp");
    const DATA: u32 = u32::from_be_bytes(*b"prdt");
    const LOGIN_ITEM: u32 = u32::from_be_bytes(*b"lgit");
    let Some(class) = AnyClass::get(c"NSAppleEventManager") else { return false };
    // SAFETY: the calls take and return what is named here; each object that
    // may be missing is looked at only when it is there.
    unsafe {
        let manager: Option<Retained<AnyObject>> = msg_send![class, sharedAppleEventManager];
        let Some(manager) = manager else { return false };
        let event: Option<Retained<AnyObject>> = msg_send![&*manager, currentAppleEvent];
        let Some(event) = event else { return false };
        let id: u32 = msg_send![&*event, eventID];
        if id != OPEN {
            return false;
        }
        let data: Option<Retained<AnyObject>> = msg_send![&*event, paramDescriptorForKeyword: DATA];
        let Some(data) = data else { return false };
        let how: u32 = msg_send![&*data, enumCodeValue];
        how == LOGIN_ITEM
    }
}

/// Put this app in front.
fn come_forward(mtm: MainThreadMarker) {
    let application = NSApplication::sharedApplication(mtm);
    if application.respondsToSelector(sel!(activate)) {
        application.activate();
    } else {
        // macOS 13, which has only the older call.
        #[allow(deprecated)]
        application.activateIgnoringOtherApps(true);
    }
}

#[derive(Clone)]
pub(super) struct Waker {
    desk: &'static AnyObject,
    waiting: Arc<AtomicBool>,
}

// SAFETY: the object is never released, and the one thing done with it here,
// `performSelectorOnMainThread:`, may be called on any thread.
unsafe impl Send for Waker {}
// SAFETY: as above; the flag is atomic.
unsafe impl Sync for Waker {}

impl Waker {
    pub(super) fn wake(&self) {
        if self.waiting.swap(true, Ordering::AcqRel) {
            return;
        }
        // SAFETY: the selector is this class's own and takes one object,
        // which may be nil. It runs later, on the main thread, in the common
        // modes, so also under an open menu or dialog.
        unsafe {
            let nothing: Option<&AnyObject> = None;
            let _: () = msg_send![self.desk, performSelectorOnMainThread: sel!(woken:), withObject: nothing, waitUntilDone: false];
        }
    }
}

pub(super) struct State {
    look: Look,
    identity: Identity,
    pump: Pump,
    menu: RefCell<Vec<MenuEntry>>,
    status_item: OnceCell<Retained<NSStatusItem>>,
    window: OnceCell<(Retained<NSWindow>, Retained<WKWebView>)>,
    woken: Arc<AtomicBool>,
    /// The program is done; nothing stands in the way of the end.
    done: Cell<bool>,
    /// The system was told to wait for the program.
    held: Cell<bool>,
}

define_class!(
    // SAFETY: `NSObject` asks nothing of a subclass. The class is confined to
    // the main thread, on which AppKit and WebKit call it, and has no `Drop`.
    #[unsafe(super(objc2_foundation::NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "DesktopShellDesk"]
    #[ivars = State]
    pub(super) struct Desk;

    impl Desk {
        #[unsafe(method(chosen:))]
        fn chosen(&self, sender: Option<&NSMenuItem>) {
            if let Some(id) = sender.and_then(|item| u32::try_from(item.tag()).ok()) {
                self.hand(Event::Chosen(id));
            }
        }

        #[unsafe(method(quitAsked:))]
        fn quit_asked(&self, _sender: Option<&AnyObject>) {
            self.hand(Event::QuitAsked);
        }

        #[unsafe(method(woken:))]
        fn woken(&self, _nothing: Option<&AnyObject>) {
            // Cleared before the program looks, so that what comes after its
            // look wakes it again.
            self.ivars().woken.store(false, Ordering::Release);
            self.hand(Event::Woken);
        }

        #[unsafe(method(askedToOpen:))]
        fn asked_to_open(&self, _notification: &NSNotification) {
            self.hand(Event::Opened);
        }

        #[unsafe(method(askedToEnd:))]
        fn asked_to_end(&self, _notification: &NSNotification) {
            self.hand(Event::MustEnd);
        }
    }

    unsafe impl NSObjectProtocol for Desk {}

    unsafe impl NSMenuDelegate for Desk {
        /// Before the menu is laid out: write it as it is now.
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, menu: &NSMenu) {
            self.fill(menu);
        }
    }

    unsafe impl NSApplicationDelegate for Desk {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, _notification: &NSNotification) {
            self.install_main_menu();
            self.install_status_item();
            self.listen();
            self.hand(Event::Started { at_sign_in: started_as_login_item() });
        }

        /// Quit from the system: signing out, shutting down. The system is
        /// asked to wait until the program says it is done.
        #[unsafe(method(applicationShouldTerminate:))]
        fn should_terminate(&self, _sender: &NSApplication) -> NSApplicationTerminateReply {
            if !self.ivars().done.get() {
                self.hand(Event::MustEnd);
            }
            if self.ivars().done.get() {
                return NSApplicationTerminateReply::TerminateNow;
            }
            self.ivars().held.set(true);
            NSApplicationTerminateReply::TerminateLater
        }

        #[unsafe(method(applicationShouldTerminateAfterLastWindowClosed:))]
        fn should_terminate_after_last_window(&self, _sender: &NSApplication) -> bool {
            false
        }

        /// The app was opened again while it runs.
        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn should_handle_reopen(&self, _sender: &NSApplication, _visible: bool) -> bool {
            self.hand(Event::Opened);
            true
        }
    }

    unsafe impl NSWindowDelegate for Desk {
        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, sender: &NSWindow) -> bool {
            sender.orderOut(None);
            self.hand(Event::Closed);
            false
        }
    }

    unsafe impl WKNavigationDelegate for Desk {
        #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
        fn decide_policy(&self, _view: &WKWebView, action: &WKNavigationAction, decide: &DynBlock<dyn Fn(WKNavigationActionPolicy)>) {
            // SAFETY: the action's own properties, on the thread WebKit
            // called this on.
            let address = unsafe { action.request().URL() }.and_then(|url| url.absoluteString());
            let own = address.is_some_and(|a| a.isEqualToString(&NSString::from_str(OWN_PAGE)));
            decide.call((if own { WKNavigationActionPolicy::Allow } else { WKNavigationActionPolicy::Cancel },));
        }
    }

    unsafe impl WKUIDelegate for Desk {
        #[unsafe(method_id(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:))]
        fn create_web_view(
            &self,
            _view: &WKWebView,
            _configuration: &WKWebViewConfiguration,
            _action: &WKNavigationAction,
            _features: &WKWindowFeatures,
        ) -> Option<Retained<WKWebView>> {
            None
        }
    }

    unsafe impl WKScriptMessageHandler for Desk {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn did_receive(&self, _controller: &WKUserContentController, message: &WKScriptMessage) {
            // SAFETY: the message's own property, on the thread WebKit called
            // this on.
            let body = unsafe { message.body() };
            let Some(text) = body.downcast_ref::<NSString>().filter(|t| t.length() <= MAX_PAGE_MESSAGE) else { return };
            self.hand(Event::Page(Zeroizing::new(text.to_string())));
        }
    }
);

impl Desk {
    fn new(mtm: MainThreadMarker, look: Look, identity: Identity) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(State {
            look,
            identity,
            pump: Pump::default(),
            menu: RefCell::default(),
            status_item: OnceCell::new(),
            window: OnceCell::new(),
            woken: Arc::default(),
            done: Cell::new(false),
            held: Cell::new(false),
        });
        // SAFETY: `init` of `NSObject` asks for nothing more.
        unsafe { msg_send![super(this), init] }
    }

    fn hand(&self, event: Event) {
        self.ivars().pump.hand(event, self);
    }

    fn as_any(&self) -> &AnyObject {
        // SAFETY: every Objective-C object is an `AnyObject`.
        unsafe { &*std::ptr::from_ref(self).cast::<c_void>().cast::<AnyObject>() }
    }

    fn listen(&self) {
        let center = NSDistributedNotificationCenter::defaultCenter();
        for (ask, selector) in [(Ask::Open, sel!(askedToOpen:)), (Ask::Shutdown, sel!(askedToEnd:))] {
            let name = notification(&self.ivars().identity, ask);
            // SAFETY: the selectors are this class's own and take the
            // notification; the observer is never released.
            unsafe { center.addObserver_selector_name_object(self.as_any(), selector, Some(&name), None) };
        }
    }

    fn install_status_item(&self) {
        let mtm = self.mtm();
        let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSSquareStatusItemLength);
        if let Some(button) = item.button(mtm) {
            match glyph(&self.ivars().look.glyphs) {
                Some(image) => button.setImage(Some(&image)),
                None => button.setTitle(&NSString::from_str(&self.ivars().look.title)),
            }
            let name = NSString::from_str(&self.ivars().look.title);
            button.setToolTip(Some(&name));
            button.setAccessibilityTitle(Some(&name));
        }
        let menu = NSMenu::new(mtm);
        menu.setDelegate(Some(ProtocolObject::from_ref(self)));
        // This menu has no first responder to ask what is enabled.
        menu.setAutoenablesItems(false);
        item.setMenu(Some(&menu));
        let _ = self.ivars().status_item.set(item);
    }

    fn fill(&self, menu: &NSMenu) {
        let mtm = self.mtm();
        menu.removeAllItems();
        for entry in self.ivars().menu.borrow().iter() {
            let item = match entry {
                MenuEntry::Separator => NSMenuItem::separatorItem(mtm),
                MenuEntry::Text(text) => {
                    let item = menu_item(mtm, text, None, "");
                    item.setEnabled(false);
                    item
                }
                MenuEntry::Item { id, text, enabled } => {
                    let item = menu_item(mtm, text, Some(sel!(chosen:)), "");
                    item.setTag(*id as isize);
                    item.setEnabled(*enabled);
                    // SAFETY: the target is this object, which is never
                    // released, and has the item's selector.
                    unsafe { item.setTarget(Some(self.as_any())) };
                    item
                }
            };
            menu.addItem(&item);
        }
    }

    /// Shown while the window is in front, and what the editing keys go
    /// through: without it Paste does nothing in the page.
    fn install_main_menu(&self) {
        let (mtm, look) = (self.mtm(), &self.ivars().look);
        let words = &look.words;
        let bar = NSMenu::new(mtm);
        let sub = |title: &str, items: &[Retained<NSMenuItem>]| {
            let menu = NSMenu::new(mtm);
            menu.setTitle(&NSString::from_str(title));
            for item in items {
                menu.addItem(item);
            }
            let holder = menu_item(mtm, title, None, "");
            holder.setSubmenu(Some(&menu));
            bar.addItem(&holder);
        };
        let quit = menu_item(mtm, &words.quit, Some(sel!(quitAsked:)), "q");
        // SAFETY: as in `fill`.
        unsafe { quit.setTarget(Some(self.as_any())) };
        sub(&look.title, &[quit]);
        sub(&words.window, &[menu_item(mtm, &words.close, Some(sel!(performClose:)), "w")]);
        // No target: the web view, which has the focus, answers. An upper
        // case key is the key with Shift.
        sub(
            &words.edit,
            &[
                menu_item(mtm, &words.undo, Some(sel!(undo:)), "z"),
                menu_item(mtm, &words.redo, Some(sel!(redo:)), "Z"),
                NSMenuItem::separatorItem(mtm),
                menu_item(mtm, &words.cut, Some(sel!(cut:)), "x"),
                menu_item(mtm, &words.copy, Some(sel!(copy:)), "c"),
                menu_item(mtm, &words.paste, Some(sel!(paste:)), "v"),
                menu_item(mtm, &words.select_all, Some(sel!(selectAll:)), "a"),
            ],
        );
        NSApplication::sharedApplication(mtm).setMainMenu(Some(&bar));
    }

    /// The window, made on first use, with the page in it.
    fn window(&self) -> &(Retained<NSWindow>, Retained<WKWebView>) {
        self.ivars().window.get_or_init(|| {
            let (mtm, look) = (self.mtm(), &self.ivars().look);
            let size = |(w, h): (u32, u32)| NSSize::new(f64::from(w), f64::from(h));
            let frame = NSRect::new(NSPoint::new(0.0, 0.0), size(look.size));
            let style = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Miniaturizable | NSWindowStyleMask::Resizable;
            // SAFETY: made and used on the main thread, and owned here.
            let window =
                unsafe { NSWindow::initWithContentRect_styleMask_backing_defer(NSWindow::alloc(mtm), frame, style, NSBackingStoreType::Buffered, false) };
            // SAFETY: this object owns the window, so AppKit must not release
            // it when it closes.
            unsafe { window.setReleasedWhenClosed(false) };
            window.setTitle(&NSString::from_str(&look.title));
            window.setMinSize(size(look.least));
            window.center();
            window.setDelegate(Some(ProtocolObject::from_ref(self)));
            window.setTitlebarAppearsTransparent(true);
            let dark = is_dark(&NSApplication::sharedApplication(mtm).effectiveAppearance());
            let ground = colour(if dark { look.dark.0 } else { look.light.0 });
            window.setBackgroundColor(Some(&ground));

            // SAFETY: all of it is made and used on the main thread; the
            // delegates are this object, which is never released.
            let view = unsafe {
                let configuration = WKWebViewConfiguration::new(mtm);
                configuration.setWebsiteDataStore(&WKWebsiteDataStore::nonPersistentDataStore(mtm));
                configuration.userContentController().addScriptMessageHandler_name(ProtocolObject::from_ref(self), &NSString::from_str(HANDLER));
                let view = WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), frame, &configuration);
                view.setNavigationDelegate(Some(ProtocolObject::from_ref(self)));
                view.setUIDelegate(Some(ProtocolObject::from_ref(self)));
                // Seen until the page is drawn, and past its ends.
                view.setUnderPageBackgroundColor(Some(&ground));
                view.loadHTMLString_baseURL(&NSString::from_str(&look.page), None);
                view
            };
            view.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
            window.setContentView(Some(&view));
            (window, view)
        })
    }

    pub(super) fn set_tooltip(&self, text: &str) {
        if let Some(button) = self.ivars().status_item.get().and_then(|item| item.button(self.mtm())) {
            button.setToolTip(Some(&NSString::from_str(text)));
        }
    }

    pub(super) fn set_menu(&self, menu: Vec<MenuEntry>) {
        *self.ivars().menu.borrow_mut() = menu;
    }

    pub(super) fn show_window(&self) {
        let (window, _) = self.window();
        window.makeKeyAndOrderFront(None);
        come_forward(self.mtm());
        // The system may leave the app in front that was, and the window
        // asked for would open behind it.
        window.orderFrontRegardless();
    }

    pub(super) fn window_shown(&self) -> bool {
        self.ivars().window.get().is_some_and(|(window, _)| window.isVisible() || window.isMiniaturized())
    }

    pub(super) fn post(&self, json: &str) {
        if let Some((_, view)) = self.ivars().window.get() {
            let call = NSString::from_str(&format!("receive({json})"));
            // SAFETY: called on the main thread; nobody asks for the result.
            unsafe { view.evaluateJavaScript_completionHandler(&call, None) };
        }
    }

    pub(super) fn tell(&self, title: &str, text: &str) {
        alert(self.mtm(), title, text, &[]);
    }

    pub(super) fn confirm(&self, question: &Question<'_>) -> bool {
        alert(self.mtm(), question.title, question.text, &[question.yes, question.no]) == 0
    }

    pub(super) fn pick_folder(&self, title: &str, start: &Path) -> Option<PathBuf> {
        come_forward(self.mtm());
        let panel = NSOpenPanel::openPanel(self.mtm());
        panel.setCanChooseFiles(false);
        panel.setCanChooseDirectories(true);
        panel.setCanCreateDirectories(true);
        panel.setAllowsMultipleSelection(false);
        panel.setMessage(Some(&NSString::from_str(title)));
        panel.setDirectoryURL(Some(&file_url(start)));
        if panel.runModal() != MODAL_OK {
            return None;
        }
        panel.URLs().firstObject()?.path().map(|path| PathBuf::from(path.to_string()))
    }

    pub(super) fn open_folder(&self, path: &Path) -> bool {
        NSWorkspace::sharedWorkspace().openURL(&file_url(path))
    }

    pub(super) fn open_address(&self, address: &'static str) -> bool {
        NSURL::URLWithString(&NSString::from_str(address)).is_some_and(|url| NSWorkspace::sharedWorkspace().openURL(&url))
    }

    pub(super) fn quit(&self) {
        self.ivars().done.set(true);
        let application = NSApplication::sharedApplication(self.mtm());
        if self.ivars().held.get() {
            application.replyToApplicationShouldTerminate(true);
        } else {
            application.terminate(None);
        }
    }
}

fn file_url(path: &Path) -> Retained<NSURL> {
    NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()))
}

fn menu_item(mtm: MainThreadMarker, title: &str, action: Option<Sel>, key: &str) -> Retained<NSMenuItem> {
    let (title, key) = (NSString::from_str(title), NSString::from_str(key));
    // SAFETY: an action takes its sender, as every one named here does; one
    // that nothing answers to does nothing.
    unsafe { NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &title, action, &key) }
}

/// Drawn for the menu bar's own appearance each time that changes.
fn glyph(glyphs: &Glyphs) -> Option<Retained<NSImage>> {
    let size = NSSize::new(GLYPH_POINTS, GLYPH_POINTS);
    let variant = |files: &[&[u8]; 2]| {
        let image = NSImage::initWithSize(NSImage::alloc(), size);
        for file in files {
            let pixels = NSBitmapImageRep::imageRepWithData(&NSData::with_bytes(file))?;
            pixels.setSize(size);
            image.addRepresentation(&pixels);
        }
        Some(image)
    };
    let (light, dark) = (variant(&glyphs.light)?, variant(&glyphs.dark)?);
    let draw = RcBlock::new(move |rect: NSRect| {
        let chosen = if is_dark(&NSAppearance::currentDrawingAppearance()) { &dark } else { &light };
        chosen.drawInRect(rect);
        Bool::YES
    });
    Some(NSImage::imageWithSize_flipped_drawingHandler(size, false, &draw))
}

fn is_dark(appearance: &NSAppearance) -> bool {
    // SAFETY: the two names are constants of AppKit.
    let (light, dark) = unsafe { (NSAppearanceNameAqua, NSAppearanceNameDarkAqua) };
    let best = appearance.bestMatchFromAppearancesWithNames(&NSArray::from_slice(&[light, dark]));
    best.is_some_and(|name| name.isEqualToString(dark))
}

fn colour(rgb: Colour) -> Retained<NSColor> {
    let [r, g, b] = rgb.map(|part| f64::from(part) / 255.0);
    NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, 1.0)
}
