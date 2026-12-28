//! Applications and titles: which xlets run, their life cycle, and the
//! change from one title to another.

use super::Topic;
use super::formats::{AppEntry, Control, JavaObject, TitleObject};
use super::media::{NamedStreams, PlayerId};
use crate::draw::Component;
use crate::error::{BdjError, DiscFileKind};
use crate::files::{BINDING_ROOT, Mount, PERSISTENT_ROOT};
use crate::record::{EventKind, Rect, RunEnd};
use crate::vm::class::{Loader, LoaderId, PathEntry, Target};
use crate::vm::flow::{Exc, Flow, Outcome, Then, raise};
use crate::vm::heap::Payload;
use crate::vm::thread::{AppId, Job, QueueKind, Role, Work};
use crate::vm::value::{Ref, Value};
use crate::vm::{MS, Vm};
use std::rc::Rc;

/// What the player asks of an xlet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AppStep {
    Construct,
    Init,
    Start,
    Pause,
    Destroy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AppState {
    Loaded,
    Paused,
    Started,
    /// The xlet threw while it started. Its threads go on.
    Invalid,
    Destroyed,
}

impl AppState {
    /// The number of `DVBJProxy` and `AppProxy`.
    pub fn code(self) -> i32 {
        match self {
            AppState::Started => 0,
            AppState::Destroyed => 1,
            AppState::Paused => 3,
            AppState::Loaded => 5,
            AppState::Invalid => 6,
        }
    }
}

/// The state number of an application that does not run.
pub(crate) const NOT_LOADED: i32 = 2;

/// A running application. Each start is a new one with its own class loader,
/// which has the same number.
#[derive(Clone, Debug)]
pub(crate) struct App {
    pub id: AppId,
    pub entry: Rc<AppEntry>,
    pub state: AppState,
    pub xlet: Ref,
    pub context: Ref,
    pub scene: Ref,
    pub focus: Ref,
}

/// A title change that waits for the applications it ends.
#[derive(Clone, Debug)]
pub(crate) struct Pending {
    title: u16,
    restart: bool,
    /// Set once the applications were asked to end.
    leaving: Option<Leaving>,
}

#[derive(Clone, Debug)]
struct Leaving {
    object: Rc<JavaObject>,
    until: u64,
}

/// How long an application may take to end.
const GRACE: u64 = 1_000 * MS;

fn is_same(one: &AppEntry, other: &AppEntry) -> bool {
    one.organization == other.organization && one.application == other.application && one.main_class == other.main_class
}

impl Vm {
    pub fn app(&self, id: AppId) -> Option<&App> {
        self.player.apps.iter().find(|app| app.id == id)
    }

    pub fn app_mut(&mut self, id: AppId) -> Option<&mut App> {
        self.player.apps.iter_mut().find(|app| app.id == id)
    }

    /// Whether an application is gone. The player itself never is.
    pub fn is_dropped(&self, id: AppId) -> bool {
        id != AppId(0) && self.app(id).is_none()
    }

    // ----- titles -----

    /// Asks for a title. A later request takes the place of an earlier one.
    pub fn request_title(&mut self, title: u16, restart: bool) {
        self.player.pending = Some(Pending { title, restart, leaving: None });
    }

    pub fn java_object(&mut self, name: &str) -> Result<JavaObject, BdjError> {
        for directory in ["BDMV/BDJO", "BDMV/BACKUP/BDJO"] {
            let path = format!("{directory}/{name}.bdjo");
            let Some(data) = self.read_disc(&path)? else { continue };
            return JavaObject::parse(&data).map_err(|fault| BdjError::MalformedFile { file: DiscFileKind::BdJavaObject, path, fault });
        }
        Err(BdjError::MissingFile { path: format!("BDMV/BDJO/{name}.bdjo") })
    }

    /// Carries a title change on. Returns when to look again.
    pub(super) fn advance_title(&mut self) -> Outcome<Option<u64>> {
        let Some(pending) = self.player.pending.clone() else { return Ok(None) };
        let Some(leaving) = &pending.leaving else {
            let index = self.player.index.clone();
            let name = match index.object(pending.title) {
                Some(TitleObject::Java(name)) => name,
                Some(TitleObject::Movie(movie_object)) => {
                    self.record.event(self.now, EventKind::TitleSelected { title: pending.title });
                    self.player.finish(RunEnd::LeftJava { title: pending.title, movie_object: Some(*movie_object) });
                    self.player.pending = None;
                    return Ok(None);
                }
                None => {
                    self.record.event(self.now, EventKind::TitleSelected { title: pending.title });
                    self.player.finish(RunEnd::LeftJava { title: pending.title, movie_object: None });
                    self.player.pending = None;
                    return Ok(None);
                }
            };
            let object = Rc::new(self.java_object(name)?);
            for id in self.leaving(&object, pending.restart) {
                self.post(id, QueueKind::Lifecycle, 0, Work::App(AppStep::Destroy))?;
            }
            let until = self.now.saturating_add(GRACE);
            self.player.pending = Some(Pending { leaving: Some(Leaving { object, until }), ..pending });
            return Ok(Some(self.now + 1));
        };
        let gone = self.leaving(&leaving.object, pending.restart);
        let is_done = gone.iter().all(|id| self.app(*id).is_none_or(|app| app.state == AppState::Destroyed));
        if !is_done && self.now < leaving.until {
            return Ok(Some(leaving.until.min(self.now + 10 * MS)));
        }
        self.player.pending = None;
        for id in gone {
            self.drop_app(id);
        }
        self.enter_title(pending.title, leaving.object.clone())?;
        Ok(None)
    }

    /// The applications that do not live on in the next title.
    fn leaving(&self, next: &JavaObject, restart: bool) -> Vec<AppId> {
        self.player
            .apps
            .iter()
            .filter(|app| (app.entry.title_bound && restart) || !next.apps.iter().any(|entry| is_same(entry, &app.entry)))
            .map(|app| app.id)
            .collect()
    }

    fn enter_title(&mut self, title: u16, object: Rc<JavaObject>) -> Outcome<()> {
        // What the title before played on its own ends with it.
        self.drop_media(AppId(0));
        self.player.title = title;
        self.player.object = object.clone();
        self.player.set_player_register(4, u32::from(title));
        self.player.set_player_register(5, 0xffff);
        self.record.event(self.now, EventKind::TitleSelected { title });
        self.player.screen.clear();
        for app in &mut self.player.apps {
            if let Some(entry) = object.apps.iter().find(|entry| is_same(entry, &app.entry)) {
                app.entry = Rc::new(entry.clone());
            }
        }
        let database = self.single("org/dvb/application/AppsDatabase")?;
        let event = self.make("org/dvb/application/AppsDatabaseEvent", &[("source", database), ("id", Value::Int(0))])?;
        self.notify_topic(Topic::AppsDatabase, "newDatabase", "(Lorg/dvb/application/AppsDatabaseEvent;)V", event)?;
        if object.start_first_playlist
            && let Some(first) = object.playlists.first().copied()
            && self.playlist(first)?.is_some()
        {
            let id: PlayerId = self.service_player()?;
            self.select_playlist(id, first, None, None, NamedStreams::default())?;
            self.start_media(id)?;
        }
        for row in 0..object.apps.len() {
            let Some(entry) = object.apps.get(row) else { break };
            let is_running = self.player.apps.iter().any(|app| is_same(entry, &app.entry));
            if entry.control == Control::AutoStart && !is_running {
                self.launch(Rc::new(entry.clone()))?;
            }
        }
        self.notify_service("javax/tv/service/selection/NormalContentEvent")?;
        if self.player.apps.is_empty() {
            self.player.finish(RunEnd::Finished);
        }
        Ok(())
    }

    // ----- applications -----

    /// The class path of an application: its base JAR, then the entries of
    /// its class path. The first five characters of an entry name a JAR, the
    /// rest a directory in it.
    fn class_path(&mut self, entry: &AppEntry) -> Result<Vec<PathEntry>, BdjError> {
        let mut path: Vec<PathEntry> = Vec::new();
        for part in std::iter::once(entry.base.as_str()).chain(entry.class_path.split(';')) {
            let part = part.replace('\\', "/");
            let part = part.trim().trim_start_matches("./").trim_matches('/');
            let Some((jar_name, inner)) = part.split_at_checked(5) else { continue };
            let inner = inner.trim_start_matches(".jar").trim_matches('/');
            let prefix = if inner.is_empty() { String::new() } else { format!("{inner}/") };
            if path.iter().any(|entry| *entry.name == *jar_name && entry.prefix == prefix) {
                continue;
            }
            if let Some(jar) = self.open_jar(jar_name)? {
                path.push(PathEntry { name: jar_name.into(), jar, prefix });
            }
        }
        Ok(path)
    }

    pub fn launch(&mut self, entry: Rc<AppEntry>) -> Outcome<AppId> {
        self.charge(100_000);
        let path = self.class_path(&entry)?;
        let id = AppId(self.loaders.len() as u32);
        if let Some(base) = path.first() {
            let mount = Mount { jar_name: base.name.clone(), jar: base.jar.clone() };
            self.files.mount(&id.0.to_string(), mount);
        }
        self.loaders.push(Loader { path });
        for root in [PERSISTENT_ROOT, BINDING_ROOT] {
            self.files.make_directories(&format!("{root}/{:x}/{:x}", entry.organization, entry.application), &self.limits)?;
            self.files.make_directories(&format!("{root}/{:x}/{}", entry.organization, crate::platform::DISC_ID), &self.limits)?;
        }
        let context = self.make("org/bluray/player/XletContext", &[("app", Value::Int(id.0 as i32))])?;
        self.player.apps.push(App { id, entry, state: AppState::Loaded, xlet: Ref::NULL, context, scene: Ref::NULL, focus: Ref::NULL });
        for step in [AppStep::Construct, AppStep::Init, AppStep::Start] {
            self.post(id, QueueKind::Lifecycle, 0, Work::App(step))?;
        }
        Ok(id)
    }

    /// Takes an application away with everything it added to the player.
    fn drop_app(&mut self, id: AppId) {
        self.drop_threads(id);
        self.drop_media(id);
        self.player.bindings.retain(|_, (app, _)| *app != id);
        self.player.subscribers.retain(|subscriber| subscriber.app != id);
        if let Some(area) = self.app(id).and_then(|app| self.component(app.scene).ok()).map(|scene| scene.bounds) {
            self.player.screen.erase(&area, self.limits.surface_items);
        }
        self.player.apps.retain(|app| app.id != id);
    }

    /// The scene of an application, made when first asked for.
    pub fn scene_of(&mut self, id: AppId) -> Outcome<Ref> {
        if let Some(app) = self.app(id)
            && !app.scene.is_null()
        {
            return Ok(app.scene);
        }
        let (width, height) = self.player.object.size();
        let scene =
            self.make_with("org/havi/ui/HScene", Payload::Component(Box::new(Component { bounds: Rect::new(0, 0, width, height), ..Component::new() })))?;
        if self.app(self.player.focused).is_none() {
            self.player.focused = id;
        }
        if let Some(app) = self.app_mut(id) {
            app.scene = scene;
        }
        Ok(scene)
    }

    /// Runs a step of an application. True when frames were set up; the step
    /// ends with them.
    pub fn app_step(&mut self, id: AppId, step: AppStep) -> Outcome<bool> {
        let Some(app) = self.app(id) else { return Ok(false) };
        let (state, xlet, context, entry) = (app.state, app.xlet, app.context, app.entry.clone());
        let is_micro = self.is_instance(xlet, "javax/microedition/xlet/Xlet");
        match step {
            AppStep::Construct => self.construct(id, &entry.main_class),
            AppStep::Init if state == AppState::Loaded && !xlet.is_null() => {
                let descriptor = if is_micro { "(Ljavax/microedition/xlet/XletContext;)V" } else { "(Ljavax/tv/xlet/XletContext;)V" };
                self.start_call(xlet, "initXlet", descriptor, &[Value::Ref(context)])
            }
            AppStep::Start if state == AppState::Paused => self.start_call(xlet, "startXlet", "()V", &[]),
            AppStep::Pause if state == AppState::Started => self.start_call(xlet, "pauseXlet", "()V", &[]),
            AppStep::Destroy if state != AppState::Destroyed && !xlet.is_null() => self.start_call(xlet, "destroyXlet", "(Z)V", &[Value::Int(1)]),
            AppStep::Init | AppStep::Start | AppStep::Pause | AppStep::Destroy => Ok(false),
        }
    }

    /// Makes the xlet. The static initializers come first; the step then
    /// runs again, as it left no xlet.
    fn construct(&mut self, id: AppId, main_class: &str) -> Outcome<bool> {
        let name = main_class.trim_end_matches(".class").replace('.', "/");
        let class = match self.load(LoaderId(id.0), &name) {
            Err(Flow::Raise(Exc::NoClassDefinition, message)) => return raise(Exc::ClassNotFound, message),
            other => other?,
        };
        match self.initialize(class) {
            Err(Flow::Retry) => return Ok(true),
            other => other?,
        }
        let xlet = self.instantiate(class)?;
        let (name, descriptor) = (self.names.intern("<init>"), self.names.intern("()V"));
        let target = self.find_method(class, name, descriptor)?;
        if let Target::Java { class, method } = target {
            self.push_frame(class, method, &[Value::Ref(xlet)], Then::Push)?;
            if let Some(app) = self.app_mut(id) {
                app.xlet = xlet;
            }
            return Ok(true);
        }
        if let Some(app) = self.app_mut(id) {
            app.xlet = xlet;
        }
        Ok(false)
    }

    pub fn app_step_done(&mut self, id: AppId, step: AppStep, exception: Option<Ref>) -> Outcome<()> {
        if let Some(exception) = exception {
            self.record_exception(exception);
        }
        let Some(app) = self.app(id) else { return Ok(()) };
        let (before, has_xlet) = (app.state, !app.xlet.is_null());
        let after = match (step, exception) {
            (AppStep::Construct, None) if !has_xlet => {
                self.current.jobs.push_front(Job { due: self.now, work: Work::App(AppStep::Construct) });
                return Ok(());
            }
            (AppStep::Construct, None) => before,
            (AppStep::Construct | AppStep::Init | AppStep::Start, Some(_)) => AppState::Invalid,
            (AppStep::Init, None) if before == AppState::Loaded => AppState::Paused,
            (AppStep::Start, None) if before == AppState::Paused => AppState::Started,
            (AppStep::Pause, None) if before == AppState::Started => AppState::Paused,
            (AppStep::Init | AppStep::Start | AppStep::Pause, None) | (AppStep::Pause, Some(_)) => before,
            (AppStep::Destroy, _) => AppState::Destroyed,
        };
        if after == before {
            return Ok(());
        }
        self.set_app_state(id, after)?;
        if after == AppState::Invalid {
            let is_alive = self
                .threads
                .values()
                .any(|thread| thread.app == id && (thread.role == Role::Java || (thread.role == Role::Timer && !thread.timers.is_empty())));
            if !is_alive && self.player.apps.len() == 1 && self.player.pending.is_none() {
                let end = match exception {
                    Some(exception) => {
                        let message =
                            if let Payload::Throwable { message, .. } = self.payload(exception)? { self.text_or_empty(*message) } else { String::new() };
                        RunEnd::UncaughtException { class: self.class_text(exception).to_string(), message }
                    }
                    None => RunEnd::Finished,
                };
                self.player.finish(end);
            }
        }
        Ok(())
    }

    pub fn set_app_state(&mut self, id: AppId, after: AppState) -> Outcome<()> {
        let Some(app) = self.app_mut(id) else { return Ok(()) };
        let before = std::mem::replace(&mut app.state, after);
        let entry = app.entry.clone();
        let proxy = self.app_identity("org/bluray/player/AppProxy", &entry)?;
        let event = self.make(
            "org/dvb/application/AppStateChangeEvent",
            &[
                ("source", Value::Ref(proxy)),
                ("from", Value::Int(before.code())),
                ("to", Value::Int(after.code())),
                ("failed", Value::of(after == AppState::Invalid)),
            ],
        )?;
        self.notify_topic(Topic::AppState, "stateChange", "(Lorg/dvb/application/AppStateChangeEvent;)V", event)
    }

    /// An object that names a row of the application table.
    pub fn app_identity(&mut self, class: &str, entry: &AppEntry) -> Outcome<Ref> {
        self.make(class, &[("organization", Value::Int(entry.organization as i32)), ("application", Value::Int(i32::from(entry.application)))])
    }

    /// The application says it is done.
    pub fn app_ended(&mut self, id: AppId) -> Outcome<()> {
        self.set_app_state(id, AppState::Destroyed)?;
        self.drop_app(id);
        if self.player.apps.is_empty() && self.player.pending.is_none() {
            self.player.finish(RunEnd::Finished);
        }
        Ok(())
    }
}
