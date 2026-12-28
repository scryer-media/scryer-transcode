//! Titles, applications, shared objects, registers, storage and the other
//! services of the player.

use super::awt::{get, set, set_all};
use super::lang::{byte_array, milliseconds, object_array, strings, value_equals, value_hash};
use super::playback::{Place, create_player, locator};
use super::util::{cursor, items_of};
use super::{NativeFn, Natives, no, nothing, null, yes};
use crate::error::BdjError;
use crate::files::Mount;
use crate::player::app::{AppStep, NOT_LOADED};
use crate::player::formats::{AppEntry, EntryKind, JavaObject, PlayList, StreamEntry, TitleObject};
use crate::player::{GENERAL_REGISTERS, PLAYER_REGISTERS, Subscriber, Topic, formats};
use crate::record::Refusal;
use crate::vm::flow::{Exc, Flow, Outcome, raise};
use crate::vm::heap::CursorSource;
use crate::vm::thread::{AppId, QueueKind, Role, Work};
use crate::vm::value::{Arguments, NULL, Ref, Value};
use crate::vm::{MS, Vm};
use crate::walk::playlists_of;
use std::rc::Rc;

/// How long a look-up of an unknown shared object waits, so that the other
/// application may still bring it.
const LOOKUP_PATIENCE: u64 = 200 * MS;

/// What the player says is free on its storage.
const FREE_SPACE: i64 = 1 << 30;

const PROTECTION_REGISTER: usize = 104;

fn subscribe(vm: &mut Vm, topic: Topic, listener: Ref) -> Outcome {
    if !listener.is_null() {
        let app = vm.current.app;
        vm.subscribe(Subscriber { app, topic, listener, keys: Vec::new(), exclusive: false })?;
    }
    Ok(Value::Nothing)
}

/// The rows to add and remove listeners of a topic.
macro_rules! topic {
    ($add:literal, $remove:literal, $topic:ident) => {
        &[
            ($add, "", |vm: &mut Vm, a: &[Value]| subscribe(vm, Topic::$topic, a.at(1))),
            ($remove, "", |vm: &mut Vm, a: &[Value]| {
                vm.player.unsubscribe(Topic::$topic, a.at(1));
                Ok(Value::Nothing)
            }),
        ]
    };
}

// ----- titles -----

fn title(vm: &mut Vm, number: i32) -> Outcome<Ref> {
    vm.make("org/bluray/player/Title", &[("number", Value::Int(number))])
}

fn is_title(vm: &Vm, number: i32) -> bool {
    u16::try_from(number).is_ok_and(|number| vm.player.index.object(number).is_some())
}

/// Every title, the first playback last.
fn titles(vm: &mut Vm) -> Outcome<Vec<Ref>> {
    let count = vm.player.index.titles.len() as i32;
    let mut all = Vec::new();
    for number in (0..=count).chain([i32::from(formats::FIRST_PLAY)]) {
        if is_title(vm, number) {
            all.push(title(vm, number)?);
        }
    }
    Ok(all)
}

fn start_title(vm: &mut Vm, service: Ref, restart: bool) -> Outcome {
    let number = vm.field_int(service, "number");
    let Ok(wanted) = u16::try_from(number) else { return raise(Exc::IllegalArgument, "title") };
    if service.is_null() || !is_title(vm, number) {
        return raise(Exc::IllegalArgument, format!("no title {number}"));
    }
    let restart = restart || wanted != vm.player.title;
    vm.request_title(wanted, restart);
    Ok(Value::Nothing)
}

fn start_by_locator(vm: &mut Vm, array: Ref) -> Outcome {
    let Some(first) = super::lang::elements(vm, array)?.first().copied() else { return raise(Exc::IllegalArgument, "no locator") };
    let place = Place::of(vm, first);
    if !is_title(vm, place.title) {
        return raise(Exc::InvalidLocator, format!("no title {}", place.title));
    }
    let service = title(vm, place.title)?;
    start_title(vm, service, false)
}

const TITLE_CONTEXT: &[(&str, &str, NativeFn)] = &[
    ("start", "", |vm, a| start_title(vm, a.at(1), a.flag(2))),
    ("select", "(Ljavax/tv/service/Service;)", |vm, a| start_title(vm, a.at(1), false)),
    ("select", "", |vm, a| start_by_locator(vm, a.at(1))),
    ("stop", "", nothing),
    ("destroy", "", nothing),
    ("getService", "", |vm, _| {
        let number = i32::from(vm.player.title);
        title(vm, number).map(Value::Ref)
    }),
    ("getServiceContentHandlers", "", |vm, _| {
        let id = vm.service_player()?;
        let player = vm.media_player(id)?.object;
        object_array(vm, "javax/tv/service/selection/ServiceContentHandler", vec![player]).map(Value::Ref)
    }),
];

/// The Java object of a title; `None` for a title without a readable one.
fn title_object(vm: &mut Vm, title: Ref) -> Outcome<Option<Rc<JavaObject>>> {
    let Ok(number) = u16::try_from(vm.field_int(title, "number")) else { return Ok(None) };
    if number == vm.player.title {
        return Ok(Some(vm.player.object.clone()));
    }
    let index = vm.player.index.clone();
    let Some(TitleObject::Java(name)) = index.object(number) else { return Ok(None) };
    match vm.java_object(name) {
        Ok(object) => Ok(Some(Rc::new(object))),
        Err(BdjError::MissingFile { .. } | BdjError::MalformedFile { .. }) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// The playlists a title may play: all of the disc, or those it lists.
fn title_playlists(vm: &mut Vm, a: &[Value]) -> Outcome {
    let numbers: Vec<u32> = match title_object(vm, a.this())? {
        Some(object) if object.every_playlist => playlists_of(&*vm.disc).into_iter().collect(),
        Some(object) => object.playlists.clone(),
        None => Vec::new(),
    };
    let mut playlists = Vec::with_capacity(numbers.len());
    for number in numbers {
        let Ok(number) = i32::try_from(number) else { continue };
        playlists.push(vm.make("org/bluray/player/PlayList", &[("number", Value::Int(number))])?);
    }
    object_array(vm, "org/bluray/ti/PlayList", playlists).map(Value::Ref)
}

/// The items of a playlist; none when it cannot be read.
/// A playlist by its number, `None` when it is absent or cannot be read.
fn known_playlist(vm: &mut Vm, number: i32) -> Outcome<Option<Rc<PlayList>>> {
    match u32::try_from(number).map(|number| vm.playlist(number)) {
        Ok(Ok(list)) => Ok(list),
        Ok(Err(Flow::Fail(error))) if matches!(*error, BdjError::MalformedFile { .. }) => Ok(None),
        Ok(Err(flow)) => Err(flow),
        Err(_) => Ok(None),
    }
}

fn play_items(vm: &mut Vm, a: &[Value]) -> Outcome {
    let number = vm.field_int(a.this(), "number");
    let list = known_playlist(vm, number)?;
    let count = list.map_or(0, |list| list.items.len());
    let mut items = Vec::with_capacity(count);
    for (item, _) in (0..).zip(0..count) {
        items.push(vm.make("org/bluray/player/PlayItem", &[("playlist", Value::Int(number)), ("item", Value::Int(item))])?);
    }
    object_array(vm, "org/bluray/ti/PlayItem", items).map(Value::Ref)
}

const PLAY_LIST: &[(&str, &str, NativeFn)] = &[
    ("getId", "", get!("number")),
    ("getFileName", "", |vm, a| {
        let number = vm.field_int(a.this(), "number");
        vm.string(&format!("{number:05}"))
    }),
    ("getPlayItems", "", play_items),
    ("getLocator", "", |vm, a| {
        let place = Place { title: i32::from(vm.player.title), playlist: vm.field_int(a.this(), "number"), ..Place::NOWHERE };
        locator(vm, place)
    }),
    ("getServiceInformationType", "", null),
    ("getUpdateTime", "", null),
];

/// The constant of a stream's coding, by the number the format gives it.
fn coding_constant(coding: u8) -> Option<(&'static str, &'static str)> {
    let name = match coding {
        0x01 => "MPEG1_VIDEO",
        0x02 => "MPEG2_VIDEO",
        0x1b => "MPEG4_AVC_VIDEO",
        0x20 => return Some(("org/blurayx/s3d/ti/StereoscopicCodingType", "MPEG4_MVC_VIDEO")),
        0xea => "SMPTE_VC1_VIDEO",
        0x03 => "MPEG1_AUDIO",
        0x04 => "MPEG2_AUDIO",
        0x80 => "LPCM_AUDIO",
        0x81 => "DOLBY_AC3_AUDIO",
        0x82 => "DTS_AUDIO",
        0x83 => "DOLBY_LOSSLESS_AUDIO",
        0x84 | 0xa1 => "DOLBY_DIGITAL_PLUS_AUDIO",
        0x85 => "DTS_HD_AUDIO_EXCEPT_XLL",
        0x86 => "DTS_HD_AUDIO_XLL",
        0xa2 => "DTS_HD_AUDIO_LBR",
        0x90 => "PRESENTATION_GRAPHICS",
        0x91 => "INTERACTIVE_GRAPHICS",
        0x92 => "TEXT_SUBTITLE",
        _ => return None,
    };
    Some(("org/bluray/ti/CodingType", name))
}

/// One stream of an item as disc code sees it.
fn component(vm: &mut Vm, place: Place, entry: &StreamEntry) -> Outcome<Ref> {
    let number = i32::from(entry.number);
    let (kind, tagged) = match entry.kind {
        EntryKind::Video => ("VIDEO", Some(Place { video: number, ..place })),
        EntryKind::Audio => ("AUDIO", Some(Place { audio: number, ..place })),
        EntryKind::Subtitle => ("SUBTITLES", Some(Place { subtitle: number, ..place })),
        // A locator cannot name one.
        EntryKind::Menu => ("DATA", None),
        EntryKind::SecondaryVideo => ("VIDEO", Some(Place { secondary_video: number, ..place })),
        EntryKind::SecondaryAudio => ("AUDIO", Some(Place { secondary_audio: number, ..place })),
    };
    let kind = vm.named_constant("javax/tv/service/navigation/StreamType", kind)?;
    let coding = match coding_constant(entry.coding) {
        Some((class, name)) => vm.named_constant(class, name)?,
        None => NULL,
    };
    let locator = match tagged {
        Some(place) => locator(vm, place)?,
        None => NULL,
    };
    let language = vm.string(&entry.language)?;
    let fields = [("locator", locator), ("language", language), ("type", kind), ("coding", coding), ("number", Value::Int(number))];
    vm.make("org/bluray/player/TitleComponent", &fields)
}

/// The streams of an item. Those of a second picture come last.
fn components(vm: &mut Vm, a: &[Value]) -> Outcome {
    let (playlist, item) = (vm.field_int(a.this(), "playlist"), vm.field_int(a.this(), "item"));
    let list = known_playlist(vm, playlist)?;
    let entries = usize::try_from(item).ok().and_then(|item| list.as_ref()?.items.get(item));
    let mut entries: Vec<&StreamEntry> = entries.map(|item| item.entries.iter().collect()).unwrap_or_default();
    entries.sort_by_key(|entry| entry.kind);
    let place = Place { title: i32::from(vm.player.title), playlist, item, ..Place::NOWHERE };
    let mut all = Vec::with_capacity(entries.len());
    for entry in entries {
        all.push(component(vm, place, entry)?);
    }
    object_array(vm, "javax/tv/service/navigation/ServiceComponent", all).map(Value::Ref)
}

const TITLE_COMPONENT: &[(&str, &str, NativeFn)] = &[
    ("getName", "", |vm, a| {
        let locator = vm.field_ref(a.this(), "locator");
        Ok(if locator.is_null() { NULL } else { vm.field(locator, "text") })
    }),
    ("getLocator", "", get!("locator")),
    ("getAssociatedLanguage", "", get!("language")),
    ("getStreamType", "", get!("type")),
    ("getCodingType", "", get!("coding")),
    ("getStreamNumber", "", get!("number")),
    ("getSubPathId", "", no),
    ("getService", "", |vm, _| {
        let number = i32::from(vm.player.title);
        title(vm, number).map(Value::Ref)
    }),
    ("getServiceInformationType", "", null),
    ("getUpdateTime", "", null),
];

const PLAY_ITEM: &[(&str, &str, NativeFn)] = &[
    ("getLocator", "", |vm, a| {
        let (playlist, item) = (vm.field_int(a.this(), "playlist"), vm.field_int(a.this(), "item"));
        locator(vm, Place { title: i32::from(vm.player.title), playlist, item, ..Place::NOWHERE })
    }),
    ("getComponents", "", components),
    ("getServiceInformationType", "", null),
    ("getUpdateTime", "", null),
];

const TITLE: &[(&str, &str, NativeFn)] = &[
    ("getName", "", |vm, a| {
        let number = vm.field_int(a.this(), "number");
        vm.string(&format!("Title {number}"))
    }),
    ("getLocator", "", |vm, a| {
        let title = vm.field_int(a.this(), "number");
        locator(vm, Place { title, ..Place::NOWHERE })
    }),
    ("hasMultipleInstances", "", no),
    ("getServiceType", "", null),
    ("retrieveDetails", "", null),
    ("getTitleInformation", "", null),
    ("getPlayLists", "", title_playlists),
    ("hasAutoPlayList", "", |vm, a| Ok(Value::of(title_object(vm, a.this())?.is_some_and(|object| object.start_first_playlist)))),
    ("equals", "", value_equals),
    ("hashCode", "", value_hash),
];

// ----- applications -----

/// The row of the application table an identity object names.
fn entry_named(vm: &Vm, id: Ref) -> Option<AppEntry> {
    let organization = vm.field_int(id, "organization") as u32;
    let application = vm.field_int(id, "application");
    vm.player.object.apps.iter().find(|entry| entry.organization == organization && i32::from(entry.application) == application).cloned()
}

fn running(vm: &Vm, id: Ref) -> Option<AppId> {
    let organization = vm.field_int(id, "organization") as u32;
    let application = vm.field_int(id, "application");
    vm.player.apps.iter().find(|app| app.entry.organization == organization && i32::from(app.entry.application) == application).map(|app| app.id)
}

fn table(vm: &Vm) -> Vec<AppEntry> {
    vm.player.object.apps.clone()
}

/// The applications of the title a filter lets through.
fn filtered(vm: &mut Vm, filter: Ref, class: &str) -> Outcome {
    let mut found = Vec::new();
    for entry in table(vm) {
        let id = vm.app_identity("org/dvb/application/AppID", &entry)?;
        if !filter.is_null() && vm.call(filter, "accept", "(Lorg/dvb/application/AppID;)Z", &[Value::Ref(id)])? == Value::Int(0) {
            continue;
        }
        found.push(vm.app_identity(class, &entry)?);
    }
    cursor(vm, CursorSource::Fixed(found), 0)
}

fn identity(vm: &mut Vm, id: Ref, class: &str) -> Outcome {
    if id.is_null() {
        return Ok(NULL);
    }
    match entry_named(vm, id) {
        Some(entry) => vm.app_identity(class, &entry).map(Value::Ref),
        None => Ok(NULL),
    }
}

fn step(vm: &mut Vm, proxy: Ref, step: AppStep) -> Outcome {
    match running(vm, proxy) {
        Some(app) => vm.post(app, QueueKind::Lifecycle, 0, Work::App(step))?,
        None => match step {
            AppStep::Construct | AppStep::Init | AppStep::Start => {
                if let Some(entry) = entry_named(vm, proxy) {
                    vm.launch(Rc::new(entry))?;
                }
            }
            AppStep::Pause | AppStep::Destroy => {}
        },
    }
    Ok(Value::Nothing)
}

const APP_PROXY: &[(&str, &str, NativeFn)] = &[
    ("getState", "", |vm, a| {
        let state = running(vm, a.this()).and_then(|id| vm.app(id)).map(|app| app.state.code());
        Ok(Value::Int(state.unwrap_or(NOT_LOADED)))
    }),
    ("start", "", |vm, a| step(vm, a.this(), AppStep::Start)),
    ("resume", "", |vm, a| step(vm, a.this(), AppStep::Start)),
    ("pause", "", |vm, a| step(vm, a.this(), AppStep::Pause)),
    ("stop", "", |vm, a| step(vm, a.this(), AppStep::Destroy)),
    ("load", "", nothing),
    ("init", "", nothing),
];

fn app_name(vm: &mut Vm, a: &[Value]) -> Outcome {
    let entry = entry_named(vm, a.this());
    let wanted = if a.len() > 1 { vm.text_or_empty(a.at(1)) } else { String::new() };
    let names = entry.map(|entry| entry.names).unwrap_or_default();
    let name = names.iter().find(|(language, _)| *language == wanted).or(names.first()).map(|(_, name)| name.clone());
    match name {
        Some(name) => vm.string(&name),
        None => Ok(NULL),
    }
}

const APP_ATTRIBUTES: &[(&str, &str, NativeFn)] = &[
    ("getIdentifier", "", |vm, a| identity(vm, a.this(), "org/dvb/application/AppID")),
    ("getName", "", app_name),
    ("getNames", "", |vm, a| {
        let names = entry_named(vm, a.this()).map(|entry| entry.names).unwrap_or_default();
        let mut rows = Vec::new();
        for (language, name) in names {
            rows.push(strings(vm, &[language, name])?);
        }
        object_array(vm, "[Ljava/lang/String;", rows).map(Value::Ref)
    }),
    ("getPriority", "", |vm, a| Ok(Value::Int(entry_named(vm, a.this()).map(|entry| i32::from(entry.priority)).unwrap_or(0)))),
    ("getType", "", |_, _| Ok(Value::Int(1))),
    ("getProfiles", "", |vm, _| strings(vm, &[]).map(Value::Ref)),
    ("getVersions", "", null),
    ("getIsServiceBound", "", |vm, a| Ok(Value::of(entry_named(vm, a.this()).is_some_and(|entry| entry.title_bound)))),
    ("isStartable", "", yes),
    ("isVisible", "", yes),
    ("getAppIcon", "", null),
    ("getServiceLocator", "", |vm, _| {
        let title = i32::from(vm.player.title);
        locator(vm, Place { title, ..Place::NOWHERE })
    }),
    ("getProperty", "", null),
];

fn context_app(vm: &Vm, context: Ref) -> AppId {
    AppId(vm.field_int(context, "app").max(0) as u32)
}

fn arguments(vm: &mut Vm, app: AppId) -> Outcome {
    let arguments = vm.app(app).map(|app| app.entry.arguments.clone()).unwrap_or_default();
    strings(vm, &arguments).map(Value::Ref)
}

const XLET_CONTEXT: &[(&str, &str, NativeFn)] = &[
    ("getXletProperty", "", |vm, a| {
        let app = context_app(vm, a.this());
        if a.at(1).is_null() {
            return raise(Exc::NullPointer, "");
        }
        let Some(entry) = vm.app(app).map(|app| app.entry.clone()) else { return Ok(NULL) };
        match vm.text(a.at(1))?.as_str() {
            "javax.tv.xlet.args" | "javax.tv.xlet.XletContext.ARGS" | "javax.microedition.xlet.XletContext.ARGS" => arguments(vm, app),
            "dvb.org.id" => vm.string(&format!("{:x}", entry.organization)),
            "dvb.app.id" => vm.string(&format!("{:x}", entry.application)),
            "org.dvb.application.appid" => vm.app_identity("org/dvb/application/AppID", &entry).map(Value::Ref),
            _ => Ok(NULL),
        }
    }),
    ("notifyDestroyed", "", |vm, a| {
        let app = context_app(vm, a.this());
        vm.app_ended(app).map(|()| Value::Nothing)
    }),
    ("notifyPaused", "", |vm, a| {
        let app = context_app(vm, a.this());
        vm.set_app_state(app, crate::player::app::AppState::Paused).map(|()| Value::Nothing)
    }),
    ("resumeRequest", "", |vm, a| {
        let app = context_app(vm, a.this());
        vm.post(app, QueueKind::Lifecycle, 0, Work::App(AppStep::Start))?;
        Ok(Value::Nothing)
    }),
    ("getContainer", "", |vm, a| {
        let app = context_app(vm, a.this());
        vm.scene_of(app).map(Value::Ref)
    }),
    ("getClassLoader", "", |vm, _| vm.single("org/dvb/lang/DVBClassLoader")),
];

// ----- shared objects -----

fn own_name(vm: &Vm, context: Ref, name: &str) -> Outcome<(AppId, String)> {
    let app = if context.is_null() { vm.current.app } else { context_app(vm, context) };
    match vm.app(app) {
        Some(found) => Ok((app, format!("/{:x}/{:x}/{name}", found.entry.organization, found.entry.application))),
        None => raise(Exc::IllegalArgument, "context"),
    }
}

fn whole_name(vm: &Vm, context: Ref, name: &str) -> Outcome<String> {
    let Some(rest) = name.strip_prefix('/') else { return own_name(vm, context, name).map(|(_, name)| name) };
    let mut parts = rest.splitn(3, '/');
    let mut hex = || parts.next().and_then(|part| u32::from_str_radix(part, 16).ok());
    match (hex(), hex()) {
        (Some(organization), Some(application)) => Ok(format!("/{organization:x}/{application:x}/{}", parts.next().unwrap_or(""))),
        _ => raise(Exc::IllegalArgument, name),
    }
}

fn bind(vm: &mut Vm, a: &[Value], again: bool) -> Outcome {
    if a.at(1).is_null() || a.at(2).is_null() {
        return raise(Exc::NullPointer, "");
    }
    let name = vm.text(a.at(1))?;
    let (app, name) = own_name(vm, a.at(0), &name)?;
    if !again && vm.player.bindings.contains_key(&name) {
        return raise(Exc::AlreadyBound, name);
    }
    vm.grow(crate::player::binding_bytes(&name))?;
    vm.player.bindings.insert(name, (app, a.at(2)));
    Ok(Value::Nothing)
}

const REGISTRY: &[(&str, &str, NativeFn)] = &[
    ("bind", "", |vm, a| bind(vm, a, false)),
    ("rebind", "", |vm, a| bind(vm, a, true)),
    ("unbind", "", |vm, a| {
        let name = vm.text(a.at(1))?;
        let (_, name) = own_name(vm, a.at(0), &name)?;
        match vm.player.bindings.remove(&name) {
            Some(_) => Ok(Value::Nothing),
            None => raise(Exc::NotBound, &name),
        }
    }),
    ("lookup", "", |vm, a| {
        let name = vm.text(a.at(1))?;
        let name = whole_name(vm, a.at(0), &name)?;
        match vm.player.bindings.get(&name) {
            Some((_, object)) => Ok(Value::Ref(*object)),
            None => vm.raise_later(LOOKUP_PATIENCE, Exc::NotBound, &name),
        }
    }),
    ("list", "", |vm, _| {
        let names: Vec<String> = vm.player.bindings.keys().cloned().collect();
        strings(vm, &names).map(Value::Ref)
    }),
];

/// The registry of the older package is an object that looks things up for
/// one context.
const REGISTRY_OBJECT: &[(&str, &str, NativeFn)] = &[
    ("getRegistry", "", |vm, _| vm.single("javax/microedition/xlet/ixc/IxcRegistry")),
    ("bind", "", |vm, a| bind(vm, &[NULL, a.value(1), a.value(2)], false)),
    ("rebind", "", |vm, a| bind(vm, &[NULL, a.value(1), a.value(2)], true)),
    ("unbind", "", |vm, a| {
        let name = vm.text(a.at(1))?;
        let (_, name) = own_name(vm, Ref::NULL, &name)?;
        match vm.player.bindings.remove(&name) {
            Some(_) => Ok(Value::Nothing),
            None => raise(Exc::NotBound, &name),
        }
    }),
    ("lookup", "", |vm, a| {
        let name = vm.text(a.at(1))?;
        let name = whole_name(vm, Ref::NULL, &name)?;
        match vm.player.bindings.get(&name) {
            Some((_, object)) => Ok(Value::Ref(*object)),
            None => vm.raise_later(LOOKUP_PATIENCE, Exc::NotBound, &name),
        }
    }),
    ("list", "", |vm, _| {
        let names: Vec<String> = vm.player.bindings.keys().cloned().collect();
        strings(vm, &names).map(Value::Ref)
    }),
];

// ----- registers -----

fn index(a: &[Value], count: usize) -> Outcome<usize> {
    match usize::try_from(a.int(1)) {
        Ok(register) if register < count => Ok(register),
        _ => raise(Exc::IllegalArgument, format!("no register {}", a.int(1))),
    }
}

const REGISTERS: &[(&str, &str, NativeFn)] = &[
    ("getInstance", "", |vm, _| vm.single("org/bluray/system/RegisterAccess")),
    ("getPSR", "", |vm, a| {
        let register = index(a, PLAYER_REGISTERS)?;
        let now = vm.now;
        Ok(Value::Int(vm.player.player_register(register, now).unwrap_or(0) as i32))
    }),
    ("getGPR", "", |vm, a| {
        let register = index(a, GENERAL_REGISTERS)?;
        Ok(Value::Int(vm.player.general_register(register).unwrap_or(0)))
    }),
    ("setGPR", "", |vm, a| {
        let register = index(a, GENERAL_REGISTERS)?;
        if vm.player.set_general_register(register, a.int(2)) {
            let kind = crate::record::EventKind::RegisterWritten { register: crate::record::Register::General(register as u16), value: a.int(2) };
            vm.record.event(vm.now, kind);
        }
        Ok(Value::Nothing)
    }),
];

// ----- timers -----

fn alarm_listeners(vm: &mut Vm, timer: Ref) -> Outcome<Ref> {
    let listeners = vm.field_ref(timer, "listeners");
    if !listeners.is_null() {
        return Ok(listeners);
    }
    let listeners = super::util::new_list(vm, Vec::new())?;
    vm.set_field(timer, "listeners", Value::Ref(listeners));
    Ok(listeners)
}

fn schedule_alarm(vm: &mut Vm, a: &[Value]) -> Outcome {
    let (timer, spec) = (a.this(), a.at(1));
    if spec.is_null() {
        return raise(Exc::NullPointer, "");
    }
    let length = vm.field_long(spec, "time");
    let delay = if vm.field_int(spec, "absolute") != 0 { length.saturating_sub(vm.time_ms()) } else { length };
    let delay = milliseconds(delay.max(0))?;
    let period = if vm.field_int(spec, "repeat") != 0 { delay.max(MS) } else { 0 };
    let task = vm.make("org/bluray/player/AlarmTask", &[("timer", Value::Ref(timer)), ("spec", Value::Ref(spec))])?;
    vm.set_field(spec, "task", Value::Ref(task));
    let id = vm.spawn(vm.current.app, Role::Timer, Ref::NULL)?;
    vm.add_timer(id, delay, period, task)?;
    Ok(Value::Ref(spec))
}

const PREFERENCE_NAMES: [&str; 9] = [
    "User Language",
    "Parental Rating",
    "User Name",
    "User Address",
    "User @",
    "Country Code",
    "Default Font Size",
    "User Audio Language",
    "User Subtitle Language",
];

/// Where preferences written by the disc are kept.
fn store(vm: &mut Vm) -> Outcome<Ref> {
    match vm.single("java/util/Hashtable")? {
        Value::Ref(store) => Ok(store),
        _ => Ok(Ref::NULL),
    }
}

/// `count` zero bytes, for identifiers the player does not have.
fn zero_bytes(vm: &mut Vm, _: &[Value]) -> Outcome {
    byte_array(vm, &[0; 16]).map(Value::Ref)
}

fn copy_failed(_: &mut Vm, _: &[Value]) -> Outcome {
    raise(Exc::ManagedCopy, "not supported")
}

const PERMISSIONS: &[(&str, &str, NativeFn)] = &[
    ("<init>", "", nothing),
    ("setPermissions", "", nothing),
    ("hasReadWorldAccessRight", "", yes),
    ("hasWriteWorldAccessRight", "", no),
    ("hasReadOrganisationAccessRight", "", yes),
    ("hasWriteOrganisationAccessRight", "", yes),
    ("hasReadApplicationAccessRight", "", yes),
    ("hasWriteApplicationAccessRight", "", yes),
];

pub(super) const NATIVES: Natives = &[
    (
        "javax/tv/service/SIManager",
        &[
            ("createInstance", "", |vm, _| vm.single("javax/tv/service/SIManager")),
            ("getService", "", |vm, a| {
                let place = Place::of(vm, a.at(1));
                if !is_title(vm, place.title) {
                    return raise(Exc::InvalidLocator, format!("no title {}", place.title));
                }
                title(vm, place.title).map(Value::Ref)
            }),
            ("filterServices", "", |vm, _| vm.make("org/bluray/player/ServiceList", &[]).map(Value::Ref)),
            ("getPreferredLanguage", "", null),
            ("setPreferredLanguage", "", nothing),
            ("getSupportedDimensions", "", |vm, _| strings(vm, &[]).map(Value::Ref)),
        ],
    ),
    (
        "org/bluray/player/ServiceList",
        &[
            ("size", "", |vm, _| Ok(Value::Int(titles(vm)?.len() as i32))),
            ("getService", "", |vm, a| match usize::try_from(a.int(1)).ok().and_then(|at| titles(vm).ok()?.get(at).copied()) {
                Some(title) => Ok(Value::Ref(title)),
                None => raise(Exc::IndexOutOfBounds, ""),
            }),
            ("createServiceIterator", "", |vm, _| vm.make("org/bluray/player/ServiceIterator", &[]).map(Value::Ref)),
            ("filterServices", "", |_, a| Ok(a.value(0))),
            ("sortByName", "", |_, a| Ok(a.value(0))),
            ("sortByNumber", "", |_, a| Ok(a.value(0))),
            ("contains", "", |vm, a| {
                let number = vm.field_int(a.at(1), "number");
                Ok(Value::of(!a.at(1).is_null() && is_title(vm, number)))
            }),
        ],
    ),
    (
        "org/bluray/player/ServiceIterator",
        &[
            ("hasNext", "", |vm, a| Ok(Value::of(titles(vm)?.len() as i32 > vm.field_int(a.this(), "at")))),
            ("nextService", "", |vm, a| {
                let at = vm.field_int(a.this(), "at");
                match usize::try_from(at).ok().and_then(|at| titles(vm).ok()?.get(at).copied()) {
                    Some(title) => {
                        vm.set_field(a.this(), "at", Value::Int(at.saturating_add(1)));
                        Ok(Value::Ref(title))
                    }
                    None => raise(Exc::NoSuchElement, ""),
                }
            }),
            ("toBeginning", "", |vm, a| {
                vm.set_field(a.this(), "at", Value::Int(0));
                Ok(Value::Nothing)
            }),
        ],
    ),
    (
        "javax/tv/service/selection/ServiceContextFactory",
        &[
            ("getInstance", "", |vm, _| vm.single("javax/tv/service/selection/ServiceContextFactory")),
            ("getServiceContext", "", |vm, _| vm.single("org/bluray/player/ServiceContext")),
            ("createServiceContext", "", |vm, _| vm.single("org/bluray/player/ServiceContext")),
            ("getServiceContexts", "", |vm, _| {
                let Value::Ref(only) = vm.single("org/bluray/player/ServiceContext")? else { return Ok(NULL) };
                object_array(vm, "javax/tv/service/selection/ServiceContext", vec![only]).map(Value::Ref)
            }),
        ],
    ),
    ("org/bluray/player/ServiceContext", TITLE_CONTEXT),
    ("org/bluray/player/ServiceContext", topic!("addListener", "removeListener", Service)),
    ("javax/tv/service/selection/ServiceContextEvent", &[("getServiceContext", "", get!("source")), ("getReason", "", get!("reason"))]),
    ("org/bluray/player/Title", TITLE),
    ("org/bluray/player/PlayList", PLAY_LIST),
    ("org/bluray/player/PlayItem", PLAY_ITEM),
    ("org/bluray/player/TitleComponent", TITLE_COMPONENT),
    (
        "org/bluray/ti/DiscManager",
        &[
            ("getDiscManager", "", |vm, _| vm.single("org/bluray/ti/DiscManager")),
            ("getCurrentDisc", "", |vm, _| vm.single("org/bluray/ti/Disc")),
            ("expectNextDisc", "", nothing),
        ],
    ),
    ("org/bluray/ti/DiscManager", topic!("addDiscStatusEventListener", "removeDiscStatusEventListener", Disc)),
    (
        "org/bluray/ti/Disc",
        &[
            ("getId", "", |vm, _| vm.string(super::DISC_ID)),
            ("getTitles", "", |vm, _| {
                let titles = titles(vm)?;
                object_array(vm, "org/bluray/ti/Title", titles).map(Value::Ref)
            }),
            ("getTitleInformation", "", null),
        ],
    ),
    ("org/bluray/player/XletContext", XLET_CONTEXT),
    (
        "javax/tv/graphics/TVContainer",
        &[("getRootContainer", "", |vm, a| {
            if a.at(0).is_null() {
                return raise(Exc::NullPointer, "");
            }
            let app = context_app(vm, a.at(0));
            vm.scene_of(app).map(Value::Ref)
        })],
    ),
    (
        "org/dvb/application/AppID",
        &[
            ("<init>", "", |vm, a| set_all(vm, a, 1, &["organization", "application"])),
            ("getOID", "", get!("organization")),
            ("getAID", "", get!("application")),
            ("toString", "", |vm, a| {
                let (organization, application) = (vm.field_int(a.this(), "organization"), vm.field_int(a.this(), "application"));
                vm.string(&format!("{organization:x}{application:04x}"))
            }),
            ("equals", "", value_equals),
            ("hashCode", "", value_hash),
        ],
    ),
    (
        "org/dvb/application/AppsDatabase",
        &[
            ("getAppsDatabase", "", |vm, _| vm.single("org/dvb/application/AppsDatabase")),
            ("size", "", |vm, _| Ok(Value::Int(vm.player.object.apps.len() as i32))),
            ("getAppIDs", "", |vm, a| filtered(vm, a.at(1), "org/dvb/application/AppID")),
            ("getAppAttributes", "(Lorg/dvb/application/AppID;)", |vm, a| identity(vm, a.at(1), "org/bluray/player/AppAttributes")),
            ("getAppAttributes", "", |vm, a| filtered(vm, a.at(1), "org/bluray/player/AppAttributes")),
            ("getAppProxy", "", |vm, a| identity(vm, a.at(1), "org/bluray/player/AppProxy")),
        ],
    ),
    ("org/dvb/application/AppsDatabase", topic!("addListener", "removeListener", AppsDatabase)),
    ("org/dvb/application/AppsDatabaseFilter", &[("<init>", "", nothing), ("accept", "", yes)]),
    ("org/dvb/application/CurrentServiceFilter", &[("<init>", "", nothing), ("accept", "", |vm, a| Ok(Value::of(entry_named(vm, a.at(1)).is_some())))]),
    ("org/dvb/application/RunningApplicationsFilter", &[("<init>", "", nothing), ("accept", "", |vm, a| Ok(Value::of(running(vm, a.at(1)).is_some())))]),
    ("org/dvb/application/AppsDatabaseEvent", &[("getEventId", "", get!("id")), ("getAppID", "", get!("app"))]),
    (
        "org/dvb/application/AppStateChangeEvent",
        &[
            ("getFromState", "", get!("from")),
            ("getToState", "", get!("to")),
            ("hasFailed", "", get!("failed")),
            ("getAppID", "", |vm, a| {
                let proxy = vm.field_ref(a.this(), "source");
                identity(vm, proxy, "org/dvb/application/AppID")
            }),
        ],
    ),
    ("org/bluray/player/AppProxy", APP_PROXY),
    ("org/bluray/player/AppProxy", topic!("addAppStateChangeEventListener", "removeAppStateChangeEventListener", AppState)),
    ("org/bluray/player/AppAttributes", APP_ATTRIBUTES),
    ("org/dvb/io/ixc/IxcRegistry", REGISTRY),
    ("javax/microedition/xlet/ixc/IxcRegistry", REGISTRY_OBJECT),
    ("org/bluray/system/RegisterAccess", REGISTERS),
    (
        "org/bluray/storage/StorageManager",
        &[
            ("getInstance", "", |vm, _| vm.single("org/bluray/storage/StorageManager")),
            ("getBindingunitDataAreaInfo", "", |vm, _| vm.single("org/bluray/storage/DataAreaInfo")),
            ("getPersistentStorageAreaInfo", "", |vm, _| vm.single("org/bluray/storage/DataAreaInfo")),
        ],
    ),
    ("org/bluray/storage/DataAreaInfo", &[("getFreeSpace", "", |_, _| Ok(Value::Long(FREE_SPACE))), ("getUsedSize", "", |_, _| Ok(Value::Long(0)))]),
    (
        "org/bluray/vfs/VFSManager",
        &[
            ("getInstance", "", |vm, _| vm.single("org/bluray/vfs/VFSManager")),
            ("requestUpdating", "", |vm, _| {
                vm.record.refuse(vm.now, Refusal::DiscUpdate);
                raise(Exc::PreparingFailed, "not supported")
            }),
            ("isEnabledClip", "", yes),
            ("enableClip", "", yes),
            ("disableClip", "", no),
            ("getState", "", |_, _| Ok(Value::Int(1))),
        ],
    ),
    (
        "org/dvb/dsmcc/ServiceDomain",
        &[
            ("<init>", "", nothing),
            ("attach", "(Lorg/davic/net/Locator;)", |vm, a| {
                let jar = Place::of(vm, a.at(1)).jar;
                let name = format!("{jar:05}");
                match if jar < 0 { None } else { vm.open_jar(&name)? } {
                    Some(jar) => {
                        let mount = vm.files.mount(&format!("mount-{name}"), Mount { jar_name: name.as_str().into(), jar });
                        let mount = vm.string(&mount)?;
                        vm.set_field(a.this(), "mount", mount);
                        Ok(Value::Nothing)
                    }
                    None => raise(Exc::FileNotFound, name),
                }
            }),
            ("detach", "", |vm, a| {
                vm.set_field(a.this(), "mount", NULL);
                Ok(Value::Nothing)
            }),
            ("isAttached", "", |vm, a| Ok(Value::of(!vm.field_ref(a.this(), "mount").is_null()))),
            ("getMountPoint", "", |vm, a| {
                let mount = vm.text_or_empty(vm.field_ref(a.this(), "mount"));
                if mount.is_empty() { Ok(NULL) } else { super::io::new_file(vm, &mount).map(Value::Ref) }
            }),
            ("getURL", "", null),
        ],
    ),
    (
        "org/dvb/dsmcc/DSMCCObject",
        &[
            ("isLoaded", "", yes),
            ("synchronousLoad", "", nothing),
            ("unload", "", nothing),
            ("setRetrievalMode", "", nothing),
            ("asynchronousLoad", "", |vm, a| {
                let event = vm.make("org/dvb/dsmcc/SuccessEvent", &[("source", a.value(0))])?;
                vm.notify_listener(a.at(1), QueueKind::Callback, 0, "receiveEvent", "(Lorg/dvb/dsmcc/AsynchronousLoadingEvent;)V", event)?;
                Ok(Value::Nothing)
            }),
        ],
    ),
    ("org/dvb/io/persistent/FileAccessPermissions", PERMISSIONS),
    (
        "org/dvb/io/persistent/FileAttributes",
        &[
            ("<init>", "", nothing),
            ("getFileAttributes", "", |vm, _| vm.make("org/dvb/io/persistent/FileAttributes", &[]).map(Value::Ref)),
            ("setFileAttributes", "", nothing),
            ("setPermissions", "", nothing),
            ("getPermissions", "", |vm, _| vm.make("org/dvb/io/persistent/FileAccessPermissions", &[]).map(Value::Ref)),
            ("setExpirationDate", "", nothing),
            ("getExpirationDate", "", null),
            ("setPriority", "", nothing),
            ("getPriority", "", |_, _| Ok(Value::Int(1))),
        ],
    ),
    (
        "javax/tv/util/TVTimer",
        &[
            ("<init>", "", nothing),
            ("getTimer", "", |vm, _| vm.single("javax/tv/util/TVTimer")),
            ("scheduleTimerSpec", "", schedule_alarm),
            ("deschedule", "", |vm, a| {
                let task = vm.field_ref(a.at(1), "task");
                if !task.is_null() {
                    vm.cancel_task(task);
                }
                Ok(Value::Nothing)
            }),
            ("getMinRepeatInterval", "", |_, _| Ok(Value::Long(40))),
            ("getGranularity", "", |_, _| Ok(Value::Long(10))),
        ],
    ),
    (
        "javax/tv/util/TVTimerSpec",
        &[
            ("<init>", "", nothing),
            ("setAbsolute", "", set!("absolute")),
            ("isAbsolute", "", get!("absolute")),
            ("setRepeat", "", set!("repeat")),
            ("isRepeat", "", get!("repeat")),
            ("setRegular", "", set!("regular")),
            ("isRegular", "", get!("regular")),
            ("setTime", "", set!("time")),
            ("getTime", "", get!("time")),
            ("setAbsoluteTime", "", |vm, a| alarm_at(vm, a, true)),
            ("setDelayTime", "", |vm, a| alarm_at(vm, a, false)),
            ("addTVTimerWentOffListener", "", |vm, a| {
                let Value::Ref(timer) = vm.single("javax/tv/util/TVTimer")? else { return Ok(Value::Nothing) };
                let listeners = alarm_listeners(vm, timer)?;
                // A listener hears its own specification only.
                for part in [a.value(0), a.value(1)] {
                    vm.call(listeners, "add", "(Ljava/lang/Object;)Z", &[part])?;
                }
                Ok(Value::Nothing)
            }),
            ("removeTVTimerWentOffListener", "", |vm, a| {
                let Value::Ref(timer) = vm.single("javax/tv/util/TVTimer")? else { return Ok(Value::Nothing) };
                let listeners = alarm_listeners(vm, timer)?;
                let kept: Vec<Ref> = items_of(vm, listeners)?.chunks(2).filter(|pair| *pair != [a.this(), a.at(1)]).flatten().copied().collect();
                let kept = super::util::new_list(vm, kept)?;
                vm.set_field(timer, "listeners", Value::Ref(kept));
                Ok(Value::Nothing)
            }),
        ],
    ),
    (
        "org/bluray/player/AlarmTask",
        &[("run", "", |vm, a| {
            let (timer, spec) = (vm.field_ref(a.this(), "timer"), vm.field_ref(a.this(), "spec"));
            let listeners = alarm_listeners(vm, timer)?;
            let event = vm.make("javax/tv/util/TVTimerWentOffEvent", &[("source", Value::Ref(timer)), ("spec", Value::Ref(spec))])?;
            for pair in items_of(vm, listeners)?.chunks(2) {
                if let [of, listener] = pair
                    && *of == spec
                {
                    vm.notify_listener(*listener, QueueKind::Callback, 0, "timerWentOff", "(Ljavax/tv/util/TVTimerWentOffEvent;)V", event)?;
                }
            }
            Ok(Value::Nothing)
        })],
    ),
    ("javax/tv/util/TVTimerWentOffEvent", &[("getTimerSpec", "", get!("spec"))]),
    (
        "org/dvb/user/UserPreferenceManager",
        &[
            ("getInstance", "", |vm, _| vm.single("org/dvb/user/UserPreferenceManager")),
            ("read", "", |vm, a| {
                let store = store(vm)?;
                let name = vm.field_ref(a.at(1), "name");
                let value = super::util::get(vm, store, name)?.unwrap_or(Ref::NULL);
                vm.set_field(a.at(1), "value", Value::Ref(value));
                Ok(Value::Nothing)
            }),
            ("write", "", |vm, a| {
                let store = store(vm)?;
                let (name, value) = (vm.field_ref(a.at(1), "name"), vm.field_ref(a.at(1), "value"));
                if !value.is_null() {
                    super::util::put(vm, store, name, value)?;
                }
                Ok(Value::Nothing)
            }),
            ("addUserPreferenceChangeListener", "", nothing),
            ("removeUserPreferenceChangeListener", "", nothing),
        ],
    ),
    (
        "org/dvb/user/GeneralPreference",
        &[("<init>", "", |vm, a| {
            let name = vm.text(a.at(1))?;
            if !PREFERENCE_NAMES.iter().any(|known| known.eq_ignore_ascii_case(&name)) {
                return raise(Exc::IllegalArgument, name);
            }
            vm.set_field(a.this(), "name", a.value(1));
            Ok(Value::Nothing)
        })],
    ),
    (
        "org/dvb/user/Preference",
        &[
            ("<init>", "()", nothing),
            ("<init>", "(Ljava/lang/String;Ljava/lang/String;)", |vm, a| set_all(vm, a, 1, &["name", "value"])),
            ("getName", "", get!("name")),
            ("getMostFavourite", "", get!("value")),
            ("getFavourites", "", |vm, a| {
                let value = vm.field_ref(a.this(), "value");
                let values = if value.is_null() { Vec::new() } else { vec![value] };
                object_array(vm, "java/lang/String", values).map(Value::Ref)
            }),
            ("hasValue", "", |vm, a| Ok(Value::of(!vm.field_ref(a.this(), "value").is_null()))),
            ("add", "(Ljava/lang/String;)", set!("value")),
            ("setMostFavourite", "", set!("value")),
            ("removeAll", "", |vm, a| {
                vm.set_field(a.this(), "value", NULL);
                Ok(Value::Nothing)
            }),
        ],
    ),
    ("org/dvb/user/Facility", &[("<init>", "", nothing)]),
    ("org/dvb/test/DVBTest", &[("log", "", nothing), ("prompt", "", no), ("terminate", "", nothing)]),
    ("com/aacsla/bluray/mc/ManagedCopy", &[("getInstance", "", copy_failed)]),
    ("com/aacsla/bluray/online/DeviceAttribute", &[("<init>", "", nothing), ("getDeviceBindingID", "", zero_bytes)]),
    ("com/aacsla/bluray/online/MediaAttribute", &[("<init>", "", nothing), ("getPMSN", "", zero_bytes), ("getVolumeID", "", zero_bytes)]),
    ("com/aacsla/bluray/online/ContentAttribute", &[("<init>", "", nothing), ("getContentCertID", "", zero_bytes)]),
    (
        "com/aacsla/bluray/online/EnablePermission",
        &[("<init>", "", nothing), ("checkPermission", "", no), ("getNonce", "", zero_bytes), ("setPermission", "", no)],
    ),
    (
        "com/macrovision/bdplus/MVComm",
        &[
            ("initXlet", "", |vm, _| vm.single("com/macrovision/bdplus/MVComm")),
            ("createPlayer", "", |vm, a| {
                let source = if a.at(0).is_null() || vm.is_instance(a.at(0), "com/macrovision/bdplus/MVComm") { a.at(1) } else { a.at(0) };
                let id = create_player(vm, source)?;
                Ok(Value::Ref(vm.media_player(id)?.object))
            }),
            ("destroyPlayer", "", nothing),
            ("startXlet", "", nothing),
            ("pauseXlet", "", nothing),
            ("destroyXlet", "", nothing),
        ],
    ),
    (
        "org/bluray/bdplus/Status",
        &[
            ("getInstance", "", |vm, _| vm.single("org/bluray/bdplus/Status")),
            ("get", "", |vm, _| {
                let now = vm.now;
                Ok(Value::Int(vm.player.player_register(PROTECTION_REGISTER, now).unwrap_or(0) as i32))
            }),
            ("set", "", |vm, a| {
                vm.player.set_player_register(PROTECTION_REGISTER, a.int(1) as u32);
                Ok(Value::Nothing)
            }),
            ("send", "", |vm, a| {
                vm.player.set_player_register(PROTECTION_REGISTER - 1, a.int(1) as u32);
                Ok(Value::Nothing)
            }),
            ("addListener", "", nothing),
            ("removeListener", "", nothing),
        ],
    ),
    ("org/bluray/player/Principal", &[("getName", "", get!("name")), ("equals", "", value_equals), ("hashCode", "", value_hash)]),
];

fn alarm_at(vm: &mut Vm, a: &[Value], absolute: bool) -> Outcome {
    vm.set_field(a.this(), "absolute", Value::of(absolute));
    vm.set_field(a.this(), "repeat", Value::Int(0));
    vm.set_field(a.this(), "time", a.value(1));
    Ok(Value::Nothing)
}
