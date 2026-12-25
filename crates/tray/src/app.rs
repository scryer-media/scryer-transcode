//! The app itself: the menu, the window and what the person asks of them.
//! All on the main thread; the worker is the [`Engine`]'s.

use std::path::{Path, PathBuf};
use std::time::Duration;

use scryer_desktop_shell::autostart::{self, Autostart};
use scryer_desktop_shell::relaunch;
use scryer_desktop_shell::ui::{App, Event, MenuEntry, Question, Shell};
use scryer_transcode_link::checkin::ReaderMissing;
use scryer_transcode_link::control::{FfmpegFacts, MakeMkvFacts, SecretText, WorkerState};
use scryer_transcode_link::enrol::Enrolment;
use zeroize::Zeroize;

use crate::TITLE;
use crate::detected;
use crate::engine::{Command, Edit, Engine, Outcome, STOP, Shown, Snapshot};
use crate::page::{DetectedView, Fact, FromPage, MakemkvView, RoomView, Screen, UpdateView, View, Went};
use crate::policy::{self, Hands, Step};
use crate::profile::{Desktop, Log, Profile, UpdateMode};
use crate::status::Status;
use crate::update::{self, NotHere, Offer, Order, Standing, Trouble, Unseen, Updater};
use crate::words::{Words, fill, size};

pub const AUTOSTART: Autostart = Autostart { name: "ScryerMedia.ScryerTranscode", argument: crate::AT_SIGN_IN };

const MAKEMKV: &str = "https://www.makemkv.com/";
const WEBVIEW2: &str = "https://developer.microsoft.com/microsoft-edge/webview2/";

/// The items of the menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    Pause,
    Resume,
    Settings,
    Logs,
    Updates,
    Quit,
}

impl Choice {
    const ALL: [Self; 6] = [Self::Pause, Self::Resume, Self::Settings, Self::Logs, Self::Updates, Self::Quit];

    fn id(self) -> u32 {
        match self {
            Self::Pause => 1,
            Self::Resume => 2,
            Self::Settings => 3,
            Self::Logs => 4,
            Self::Updates => 5,
            Self::Quit => 6,
        }
    }

    fn of(id: u32) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.id() == id)
    }
}

pub struct Tray {
    engine: Engine,
    updater: Updater,
    update: Standing,
    /// The person asked for the version that was found.
    update_asked: bool,
    /// The step last taken, until another is due.
    step: Step,
    profile: Profile,
    log: Log,
    words: Words,
    desktop: Desktop,
    /// Started at sign-in: nothing is shown but the icon.
    at_sign_in: bool,
    now: Snapshot,
    /// The person asked to connect again, when this many enrolments had gone
    /// well.
    reconnecting: Option<u64>,
    /// An enrolment was asked for on this screen, so how it went is shown.
    enrol_asked: bool,
    /// The first run's folder is being written, when this many changes had
    /// gone well.
    finishing: Option<u64>,
    points_to: Option<String>,
    picked: Option<String>,
    pick: u64,
    scryer_here: bool,
    starts: StartMode,
    /// The page was loaded and says so.
    page_ready: bool,
    quitting: bool,
}

/// What starts this app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartMode {
    SignIn,
    Service,
    Hand,
}

impl StartMode {
    fn now() -> Self {
        if service_mode() {
            return Self::Service;
        }
        match AUTOSTART.state() {
            Ok(autostart::State::On) => Self::SignIn,
            Ok(autostart::State::Off | autostart::State::NeedsApproval | autostart::State::NotAvailable) | Err(_) => Self::Hand,
        }
    }
}

impl Tray {
    pub fn new(engine: Engine, updater: Updater, profile: Profile, words: Words, at_sign_in: bool) -> Self {
        Self {
            now: engine.snapshot(),
            engine,
            update: updater.standing(),
            updater,
            update_asked: false,
            step: Step::Nothing,
            log: profile.log(),
            desktop: profile.desktop(),
            words,
            at_sign_in,
            reconnecting: None,
            enrol_asked: false,
            finishing: None,
            points_to: None,
            picked: None,
            pick: 0,
            scryer_here: scryer_is_here(),
            starts: StartMode::Hand,
            page_ready: false,
            quitting: false,
            profile,
        }
    }

    /// Register the start at sign-in, once ever.
    fn start_at_sign_in(&mut self) {
        if self.desktop.sign_in_set || !self.profile.is_own() || service_mode() {
            return;
        }
        match AUTOSTART.enable() {
            Ok(()) => {
                self.desktop.sign_in_set = true;
                self.save_desktop();
            }
            // Not started from an app folder: another start may be.
            Err(autostart::Error::NotAvailable) => {}
            Err(error) => self.log.line(format_args!("the start at sign-in was not registered: {error}")),
        }
    }

    fn save_desktop(&self) {
        if let Err(error) = self.profile.save_desktop(&self.desktop) {
            self.log.line(format_args!("the app's settings were not saved: {error}"));
        }
    }

    fn screen(&self) -> Screen {
        if self.reconnecting.is_some() || (!self.desktop.set_up && !self.now.connected_once()) {
            Screen::Connect
        } else if self.desktop.set_up {
            Screen::Settings
        } else {
            Screen::Scratch
        }
    }

    /// Something changed at the worker.
    fn follow(&mut self) {
        self.now = self.engine.snapshot();
        if self.reconnecting.is_some_and(|before| self.now.enrolled > before) {
            self.reconnecting = None;
        }
        if self.finishing.is_some_and(|before| self.now.saved > before) {
            self.finishing = None;
            self.desktop.set_up = true;
            self.save_desktop();
            // A job that came in meanwhile is not stopped for it; the window
            // then offers the restart.
            if self.now.restart_needed && self.now.jobs() == 0 && self.now.status != Status::Updating {
                self.engine.ask(Command::Restart);
            }
        }
    }

    /// Take in how the update stands, and do what is due.
    fn follow_update(&mut self, shell: &Shell<'_>) {
        if let Some(range) = policy::scryer(&self.desktop, &self.now) {
            self.desktop.scryer = Some(range);
            self.save_desktop();
        }
        let standing = self.updater.standing();
        if standing != self.update {
            if let Standing::Failed { version, why, .. } = &standing {
                self.update_asked = false;
                if let Some(version) = policy::refused(&self.desktop, version, *why) {
                    self.desktop.refused = Some(version);
                    self.save_desktop();
                }
            }
            self.update = standing;
        }
        // The new version is good once its worker answers.
        if matches!(self.update, Standing::Unproven(_)) && self.now.worker_version == Some(update::own_version()) {
            self.updater.order(Order::Proven);
        }
        if self.quitting {
            return;
        }
        let step = Step::next(&self.update, Hands::of(&self.now), &self.desktop, self.update_asked);
        if step == self.step {
            return;
        }
        let taken = match &step {
            Step::Nothing => true,
            Step::Fetch => self.updater.order(Order::Fetch),
            Step::Install => self.updater.order(Order::Install),
            Step::Drain => self.engine.ask(Command::Drain),
            Step::MakeWay => self.engine.ask(Command::MakeWay),
            Step::TakeJobs => self.engine.ask(Command::TakeJobs),
            Step::Restart => self.engine.ask(Command::Restart),
            Step::Relaunch(bundle) => {
                self.relaunch(bundle, shell);
                true
            }
        };
        // What was not taken is due again the next time.
        self.step = if taken { step } else { Step::Nothing };
    }

    /// Have the new version started once this one ended.
    fn relaunch(&mut self, bundle: &Path, shell: &Shell<'_>) {
        let args: &[&str] = if shell.window_shown() { &[] } else { &[crate::AT_SIGN_IN] };
        match relaunch::after_exit(bundle, args) {
            Ok(()) => self.quit(shell, false),
            Err(error) => {
                // The window says to open the app again; until then the new
                // worker works for this version of the app.
                self.log.line(format_args!("the new version was not started: {error}"));
                self.ask(Command::Restart);
            }
        }
    }

    /// The offer the person may take, where there is one.
    fn offer(&self) -> Option<&Offer> {
        let offer = match &self.update {
            Standing::Found(offer) | Standing::Ready(offer) | Standing::Failed { offer: Some(offer), .. } => offer,
            Standing::NotHere(_)
            | Standing::Unknown
            | Standing::Checking
            | Standing::CheckFailed(_)
            | Standing::Newest
            | Standing::NoInstaller(_)
            | Standing::Fetching(_)
            | Standing::Installing(_)
            | Standing::Swapped(_)
            | Standing::Unproven(_)
            | Standing::AfterReboot(_)
            | Standing::Failed { offer: None, .. } => return None,
        };
        offer.fits(self.desktop.scryer).then_some(offer)
    }

    /// The person pressed the one thing there is to press about updates.
    fn update_pressed(&mut self, shell: &Shell<'_>) {
        let order = if self.offer().is_some() {
            self.update_asked = true;
            if matches!(self.update, Standing::Failed { .. }) { Some(Order::Fetch) } else { None }
        } else {
            Some(Order::Check)
        };
        if order.is_some_and(|order| !self.updater.order(order)) {
            self.log.line(format_args!("a request to the updater was dropped"));
        }
        self.follow_update(shell);
    }

    fn update_view(&self) -> UpdateView {
        let w = &self.words;
        let check = Some(w.check_updates.clone());
        let plain = |text: String| UpdateView { text: Some(text), ..UpdateView::default() };
        let at = |text: &str, version: &dyn std::fmt::Display| fill(text, "version", &version.to_string());
        let install = |offer: &Offer| Some(if self.now.jobs() > 0 { w.after_job.clone() } else { at(&w.update_to, &offer.version) });
        let offered = |offer: &Offer| {
            if !offer.fits(self.desktop.scryer) {
                UpdateView { button: check.clone(), ..plain(at(&w.held, &offer.version)) }
            } else if policy::wanted(offer, &self.desktop, self.update_asked) {
                plain(w.waiting.clone())
            } else {
                UpdateView { button: install(offer), ..plain(at(&w.available, &offer.version)) }
            }
        };
        match &self.update {
            Standing::NotHere(why) => {
                let text = match why {
                    NotHere::NotInstalled => &w.only_installed,
                    NotHere::Elsewhere => &w.update_elsewhere,
                    NotHere::Folder => &w.move_app,
                };
                UpdateView { releases: *why != NotHere::Elsewhere, ..plain(text.clone()) }
            }
            Standing::Unknown => UpdateView { button: check, ..UpdateView::default() },
            Standing::Checking => plain(w.checking.clone()),
            Standing::CheckFailed(why) => {
                let why = match why {
                    Unseen::Unreachable => &w.check_unreachable,
                    Unseen::Unsigned => &w.check_unsigned,
                    Unseen::Strange => &w.check_strange,
                };
                UpdateView { failed: true, button: check, ..plain(format!("{} {why}", w.check_failed)) }
            }
            Standing::Newest => UpdateView { button: check, ..plain(w.up_to_date.clone()) },
            Standing::NoInstaller(version) => UpdateView { button: check, releases: true, ..plain(at(&w.no_installer, version)) },
            Standing::Found(offer) | Standing::Ready(offer) => offered(offer),
            Standing::Fetching(_) => plain(w.downloading.clone()),
            Standing::Installing(_) => plain(w.installing.clone()),
            Standing::Swapped(_) => plain(w.update_reopen.clone()),
            // Its worker does not come up: the version before it is a
            // person's to choose, for what this one wrote may be new to it.
            Standing::Unproven(version) => match self.now.status {
                Status::Stopped(_) | Status::Restarting { .. } | Status::Incompatible => {
                    UpdateView { failed: true, releases: true, ..plain(at(&w.update_no_worker, version)) }
                }
                _ => UpdateView::default(),
            },
            Standing::AfterReboot(version) => plain(at(&w.update_reboot, version)),
            Standing::Failed { offer, why, .. } => {
                let said = match why {
                    Trouble::NoSpace => &w.update_no_space,
                    Trouble::Download => &w.update_download,
                    Trouble::Mismatch => &w.update_mismatch,
                    Trouble::Folder => &w.update_folder,
                    Trouble::Swap => &w.update_swap,
                    Trouble::Broken => &w.update_broken,
                    Trouble::Installer => &w.update_installer,
                    Trouble::NotInstalled => &w.update_not_installed,
                };
                UpdateView {
                    failed: true,
                    button: if offer.is_some() { Some(w.try_again.clone()) } else { check },
                    releases: true,
                    ..plain(format!("{} {said}", fill(&w.update_failed, "code", why.code())))
                }
            }
        }
    }

    fn redraw(&self, shell: &Shell<'_>) {
        let said = self.now.status.said(&self.words);
        shell.set_tooltip(&format!("{TITLE}\n{}", said.text));
        shell.set_menu(self.menu());
        if self.page_ready && shell.window_shown() {
            self.show(shell, false);
        }
    }

    fn menu(&self) -> Vec<MenuEntry> {
        let w = &self.words;
        let said = self.now.status.said(w);
        let item = |choice: Choice, text: &str, enabled| MenuEntry::Item { id: choice.id(), text: text.to_string(), enabled };
        let running = self.now.worker.is_some() && !self.quitting;
        let pause = if self.now.paused() { item(Choice::Resume, &w.resume, running) } else { item(Choice::Pause, &w.pause, running) };
        // While something is under way it says what, and cannot be pressed.
        let updates = match (&self.update, self.update_view()) {
            (Standing::NotHere(_), _) => item(Choice::Updates, &w.check_updates, !self.quitting),
            (_, UpdateView { button: Some(button), .. }) => item(Choice::Updates, &button, !self.quitting),
            (_, UpdateView { text: Some(text), .. }) => MenuEntry::Text(text),
            (_, UpdateView { button: None, text: None, .. }) => item(Choice::Updates, &w.check_updates, false),
        };
        let mut menu = vec![MenuEntry::Text(said.text)];
        menu.extend(said.detail.map(MenuEntry::Text));
        menu.extend([
            MenuEntry::Separator,
            pause,
            item(Choice::Settings, &w.settings, !self.quitting),
            item(Choice::Logs, &w.open_logs, true),
            updates,
            MenuEntry::Separator,
            item(Choice::Quit, &w.quit, !self.quitting),
        ]);
        menu
    }

    fn show(&self, shell: &Shell<'_>, with_words: bool) {
        match serde_json::to_string(&self.view(with_words)) {
            Ok(json) => shell.post(&json),
            Err(error) => self.log.line(format_args!("the page was not updated: {error}")),
        }
    }

    fn view(&self, with_words: bool) -> View<'_> {
        let (w, now) = (&self.words, &self.now);
        let went = |outcome: &Outcome| Went {
            busy: *outcome == Outcome::Busy,
            done: *outcome == Outcome::Done,
            failed: match outcome {
                Outcome::Failed(why) => Some(why.said(w)),
                Outcome::None | Outcome::Busy | Outcome::Done => None,
            },
        };
        let key = now.worker.as_ref().and_then(|s| s.makemkv_key);
        let makemkv = now.worker.as_ref().and_then(|s| s.optical.as_ref()).and_then(|o| o.makemkv.as_ref());
        View {
            words: with_words.then_some(w),
            screen: self.screen(),
            first: !self.desktop.set_up,
            status: now.status.said(w),
            try_again: match now.status {
                Status::Stopped(_) | Status::Restarting { .. } | Status::ScratchInUse => !self.quitting,
                Status::Starting
                | Status::Probing
                | Status::NotConnected
                | Status::Connecting { .. }
                | Status::Ready
                | Status::Working { .. }
                | Status::Paused(_)
                | Status::Draining
                | Status::Drained
                | Status::Attention(_)
                | Status::Refused(_)
                | Status::Stopping
                | Status::Updating
                | Status::Incompatible
                | Status::Unknown => false,
            },
            points_to: self.points_to.clone(),
            enrol: if self.enrol_asked { went(&now.enrol) } else { Went::default() },
            scryer_here: self.scryer_here,
            settings: now.settings.as_ref().map(|s| Shown::of(s, self.profile.dir())),
            reading: now.settings_read,
            save: went(&now.save),
            restart_needed: now.restart_needed,
            picked: self.picked.clone(),
            pick: self.pick,
            room: now
                .room
                .as_ref()
                .and_then(|room| Some(RoomView { folder: room.folder.to_str()?.to_string(), text: fill(&w.free, "size", &size(room.free?)) })),
            makemkv: makemkv.map(|facts| self.makemkv(facts)),
            key: went(&now.key),
            key_taken: key.is_some_and(|k| k.taken),
            key_held: key.is_some_and(|k| k.held),
            update_mode: self.desktop.update,
            update: self.update_view(),
            detected: self.detected(),
            hardware_hint: now.worker.as_ref().and_then(|s| s.detected.as_ref()).map(|found| detected::hardware_hint(found, w)),
            about: self.about(),
        }
    }

    fn makemkv(&self, facts: &MakeMkvFacts) -> MakemkvView {
        let w = &self.words;
        let found = facts.missing != ReaderMissing::Executable;
        let mut text = match (&facts.version, found) {
            (_, false) => w.not_found.clone(),
            (Some(version), true) => fill(&w.found_version, "version", version),
            (None, true) => w.found.clone(),
        };
        let more = match facts.missing {
            ReaderMissing::Registration => Some(&w.makemkv_unregistered),
            ReaderMissing::None | ReaderMissing::Keys | ReaderMissing::Executable | ReaderMissing::Unknown => facts.key_unused.then_some(&w.key_unused),
        };
        if let Some(more) = more {
            text.push_str(". ");
            text.push_str(more);
        }
        MakemkvView { found, text }
    }

    fn about(&self) -> Vec<Fact> {
        let w = &self.words;
        let mut facts = Vec::new();
        let mut fact = |name: &str, value: String| facts.push(Fact { name: name.to_string(), value });
        if let Some(core) = self.now.worker.as_ref().filter(|s| s.connected).and_then(|s| s.core.as_ref()) {
            fact(&w.connected_to, core.address.clone());
        }
        let starts = match self.starts {
            StartMode::SignIn => &w.at_sign_in,
            StartMode::Service => &w.as_service,
            StartMode::Hand => &w.by_hand,
        };
        fact(&w.starts, starts.clone());
        fact(TITLE, env!("CARGO_PKG_VERSION").into());
        if let Some(version) = &self.now.worker_version {
            fact(&w.worker, version.to_string());
        }
        facts
    }

    fn detected(&self) -> DetectedView {
        let w = &self.words;
        let Some(worker) = &self.now.worker else {
            let starting = matches!(self.now.status, Status::Starting);
            return DetectedView::Nothing(if starting { &w.starting } else { &w.no_worker }.clone());
        };
        let Some(found) = &worker.detected else {
            let looking = matches!(worker.state, WorkerState::Starting | WorkerState::Probing);
            return DetectedView::Nothing(if looking { &w.probing } else { &w.not_told }.clone());
        };
        let mut facts = detected::facts(found, w);
        let mut fact = |name: &str, value: String| facts.push(Fact { name: name.to_string(), value });
        if let Some(ffmpeg) = &worker.ffmpeg {
            fact("ffmpeg", self.ffmpeg(ffmpeg));
        }
        match &worker.optical {
            Some(optical) => {
                let drives: Vec<&str> = optical.drives.iter().map(|d| d.id.as_str()).collect();
                fact(&w.drives, if drives.is_empty() { w.none_found.clone() } else { drives.join(", ") });
                if let Some(makemkv) = &optical.makemkv {
                    fact("MakeMKV", self.makemkv(makemkv).text);
                }
            }
            None => {
                let off = self.now.settings.as_ref().is_some_and(|s| s.optical_enabled != Some(true));
                fact(&w.drives, if off { &w.discs_off } else { &w.not_checked }.clone());
            }
        }
        DetectedView::Found(facts)
    }

    fn ffmpeg(&self, facts: &FfmpegFacts) -> String {
        if !facts.found {
            return self.words.not_found.clone();
        }
        let version = match (facts.release, &facts.version) {
            (Some(release), _) => format!("{}.{}", release.major, release.minor),
            (None, Some(line)) => line.clone(),
            (None, None) => self.words.found.clone(),
        };
        if facts.fork.is_some() { format!("{version} ({})", self.words.bundled) } else { version }
    }

    /// Ask the engine; what it has no room for is said to have failed.
    fn ask(&self, command: Command) {
        if !self.engine.ask(command) {
            self.log.line(format_args!("a request was dropped: too many are waiting"));
        }
    }

    /// Whether the jobs that run may be stopped; there may be none.
    fn may_stop(&self, shell: &Shell<'_>, text: &str, yes: &str) -> bool {
        self.now.jobs() == 0 || shell.confirm(&Question { title: TITLE, text, yes, no: &self.words.cancel })
    }

    fn quit(&mut self, shell: &Shell<'_>, asking: bool) {
        if self.quitting || (asking && !self.may_stop(shell, &self.words.quit_question, &self.words.quit)) {
            return;
        }
        self.quitting = true;
        self.ask(Command::Quit { within: STOP });
    }

    fn chosen(&mut self, choice: Choice, shell: &Shell<'_>) {
        match choice {
            Choice::Pause => self.ask(Command::Pause(true)),
            Choice::Resume => self.ask(Command::Pause(false)),
            Choice::Settings => self.open(shell),
            Choice::Logs => {
                if !shell.open_folder(&self.profile.logs()) {
                    self.log.line(format_args!("the log folder was not opened"));
                }
            }
            Choice::Updates => {
                // The window is where the answer is read.
                if self.offer().is_none() {
                    self.open(shell);
                }
                if !matches!(self.update, Standing::NotHere(_)) {
                    self.update_pressed(shell);
                }
            }
            Choice::Quit => self.quit(shell, true),
        }
    }

    fn open(&mut self, shell: &Shell<'_>) {
        shell.show_window();
        if self.page_ready {
            self.starts = StartMode::now();
            self.show(shell, false);
        }
    }

    fn page(&mut self, text: &str, shell: &Shell<'_>) {
        let Ok(message) = serde_json::from_str::<FromPage>(text) else {
            // Its text may hold a secret, and so may the error.
            self.log.line(format_args!("the page sent something that is not understood"));
            return;
        };
        match message {
            FromPage::Ready => {
                self.page_ready = true;
                self.starts = StartMode::now();
                self.show(shell, true);
                return;
            }
            FromPage::Look { text } => self.points_to = address_of(&text),
            FromPage::Enrol { text } => {
                self.points_to = None;
                self.enrol_asked = true;
                self.ask(Command::Enrol(text));
            }
            FromPage::Pick { from } => {
                let chosen = shell.pick_folder(&self.words.scratch_title, Path::new(&from));
                // A name that is not text could not be written in the file.
                if let Some(folder) = chosen.as_deref().and_then(Path::to_str) {
                    self.picked = Some(folder.to_string());
                    self.pick += 1;
                    self.ask(Command::Look(PathBuf::from(folder)));
                }
            }
            FromPage::Finish { scratch } => {
                self.finishing = Some(self.now.saved);
                self.ask(Command::Save(Edit::Scratch(scratch)));
            }
            FromPage::Save { settings } => {
                // Before the file was read the page has only the folder to
                // give; the rest of what it sends is no setting of anyone.
                let edit = if self.now.settings.is_some() { Edit::All(settings) } else { Edit::Scratch(settings.scratch) };
                self.ask(Command::Save(edit));
            }
            FromPage::Restart => {
                // The worker stays away while the app is replaced.
                if self.now.status != Status::Updating && self.may_stop(shell, &self.words.restart_question, &self.words.restart) {
                    self.ask(Command::Restart);
                }
            }
            FromPage::Reconnect => {
                self.reconnecting = Some(self.now.enrolled);
                self.enrol_asked = false;
            }
            FromPage::Back => {
                self.reconnecting = None;
                self.points_to = None;
            }
            FromPage::SaveKey { key } => self.ask(Command::MakemkvKey(Some(key))),
            FromPage::RemoveKey => self.ask(Command::MakemkvKey(None)),
            FromPage::UpdateMode { mode } => {
                self.desktop.update = mode;
                self.save_desktop();
                if mode == UpdateMode::Off {
                    self.update_asked = false;
                }
                if !self.updater.looks_by_itself(mode != UpdateMode::Off) {
                    self.log.line(format_args!("a request to the updater was dropped"));
                }
                self.follow_update(shell);
            }
            FromPage::Update => self.update_pressed(shell),
            FromPage::Releases => {
                shell.open_address(update::RELEASES);
            }
            FromPage::GetMakemkv => {
                shell.open_address(MAKEMKV);
            }
        }
        self.show(shell, false);
    }
}

impl App for Tray {
    fn event(&mut self, event: Event, shell: &Shell<'_>) {
        match event {
            Event::Started { at_sign_in } => {
                self.start_at_sign_in();
                self.redraw(shell);
                if !(self.at_sign_in || at_sign_in) {
                    self.open(shell);
                }
            }
            Event::Opened => self.open(shell),
            Event::Chosen(id) => {
                if let Some(choice) = Choice::of(id) {
                    self.chosen(choice, shell);
                    self.redraw(shell);
                }
            }
            Event::Page(text) => self.page(&text, shell),
            Event::Woken => {
                self.follow();
                self.follow_update(shell);
                self.redraw(shell);
                if self.now.over && self.quitting {
                    shell.quit();
                }
            }
            Event::QuitAsked => {
                self.quit(shell, true);
                self.redraw(shell);
            }
            Event::MustEnd => {
                self.quit(shell, false);
                self.redraw(shell);
            }
            Event::WindowFailed => {
                if shell.confirm(&Question { title: TITLE, text: &self.words.webview_question, yes: &self.words.open, no: &self.words.cancel }) {
                    shell.open_address(WEBVIEW2);
                }
            }
        }
    }

    fn end_now(&mut self, limit: Duration) {
        self.quitting = true;
        self.engine.end(limit.saturating_sub(Duration::from_secs(1)));
    }
}

/// The address in a connection string, for the person to see before the
/// string is used.
fn address_of(text: &SecretText) -> Option<String> {
    let mut enrolment = Enrolment::parse(text.expose())?;
    enrolment.token.zeroize();
    Some(enrolment.address)
}

/// Scryer's own app, which brings and runs its own worker.
fn scryer_is_here() -> bool {
    let at = if cfg!(target_os = "macos") {
        Some(PathBuf::from("/Applications/Scryer.app"))
    } else if cfg!(windows) {
        std::env::var_os("ProgramFiles").map(|p| Path::new(&p).join("Scryer Media").join("Scryer").join("scryer.exe"))
    } else {
        None
    };
    at.is_some_and(|p| p.exists())
}

/// The installer set this machine up to run the worker as a system service.
fn service_mode() -> bool {
    // There is no such mode yet.
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_item_of_the_menu_has_its_own_number() {
        for choice in Choice::ALL {
            assert_eq!(Choice::of(choice.id()), Some(choice));
        }
        assert_eq!(Choice::of(0), None);
    }

    #[test]
    fn only_a_whole_connection_string_points_somewhere() {
        let string = Enrolment { address: "scryer.example:4500".into(), fingerprint: "ab".repeat(32), token: "t0".into() }.encode();
        assert_eq!(address_of(&SecretText::new(string.clone())).as_deref(), Some("scryer.example:4500"));
        assert_eq!(address_of(&SecretText::new(string.replace("scryer-tx1", "other"))), None);
    }
}
