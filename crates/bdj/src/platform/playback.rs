//! `javax.media` and the controls of a playlist: what disc code uses to
//! choose and play a playlist.

use super::awt::{boxed_rect, dimension, get, set, set_all};
use super::lang::{int_array, object_array, strings, value_equals, value_hash};
use super::net::url_text;
use super::{NativeFn, Natives, Statics, no, nothing, null, yes};
use crate::player::media::{ControlRole, PlayState, PlayerId, Watch};
use crate::record::{Rect, StreamKind};
use crate::vm::flow::{Exc, Outcome, raise};
use crate::vm::heap::Payload;
use crate::vm::value::{Arguments, NULL, Ref, Value};
use crate::vm::{MS, Vm};

const UNBOUNDED: i64 = i64::MAX;
const UNKNOWN: i64 = i64::MAX - 1;

pub(super) fn time(vm: &mut Vm, ns: i64) -> Outcome {
    vm.make("javax/media/Time", &[("ns", Value::Long(ns))]).map(Value::Ref)
}

fn duration(vm: &mut Vm, ns: u64) -> Outcome {
    time(vm, i64::try_from(ns).unwrap_or(UNKNOWN))
}

// ----- locators -----

/// What a disc locator points at; -1 for the parts it leaves out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Place {
    pub title: i32,
    pub playlist: i32,
    pub item: i32,
    pub mark: i32,
    pub jar: i32,
    pub sound: i32,
}

impl Place {
    pub const NOWHERE: Place = Place { title: -1, playlist: -1, item: -1, mark: -1, jar: -1, sound: -1 };

    /// Reads `bd://<title>.PLAYLIST:<n>.ITEM:<n>.MARK:<n>` and its kin.
    pub fn parse(text: &str) -> Option<Place> {
        let rest = text.strip_prefix("bd:")?.trim_start_matches('/');
        let mut place = Place::NOWHERE;
        for part in rest.split(['.', '&']) {
            let Some((name, number)) = part.split_once(':') else {
                if part.len() <= 8 && !part.is_empty() {
                    place.title = i32::from_str_radix(part.trim_start_matches("0x"), 16).ok()?;
                }
                continue;
            };
            let slot = match name {
                "PLAYLIST" => &mut place.playlist,
                "ITEM" => &mut place.item,
                "MARK" => &mut place.mark,
                "JAR" => &mut place.jar,
                "SOUND" => &mut place.sound,
                // Stream choices and other additions.
                _ => continue,
            };
            *slot = number.parse().ok()?;
        }
        Some(place)
    }

    fn text(&self) -> String {
        let mut text = "bd://".to_string();
        if self.title >= 0 {
            text.push_str(&format!("{:x}", self.title));
        }
        let mut add = |part: String| {
            if !text.ends_with('/') {
                text.push('.');
            }
            text.push_str(&part);
        };
        for (name, value, digits) in
            [("JAR", self.jar, 5), ("SOUND", self.sound, 2), ("PLAYLIST", self.playlist, 5), ("ITEM", self.item, 1), ("MARK", self.mark, 1)]
        {
            if value >= 0 {
                add(format!("{name}:{value:0digits$}"));
            }
        }
        text
    }

    fn fields(&self) -> [(&'static str, Value); 6] {
        [
            ("title", Value::Int(self.title)),
            ("playlist", Value::Int(self.playlist)),
            ("item", Value::Int(self.item)),
            ("mark", Value::Int(self.mark)),
            ("jar", Value::Int(self.jar)),
            ("sound", Value::Int(self.sound)),
        ]
    }

    /// The place of a `BDLocator`.
    pub fn of(vm: &Vm, r: Ref) -> Place {
        let part = |name| vm.field_int(r, name);
        Place { title: part("title"), playlist: part("playlist"), item: part("item"), mark: part("mark"), jar: part("jar"), sound: part("sound") }
    }
}

pub(super) fn locator(vm: &mut Vm, place: Place) -> Outcome {
    let text = vm.string(&place.text())?;
    let mut fields = place.fields().to_vec();
    fields.push(("text", text));
    vm.make("org/bluray/net/BDLocator", &fields).map(Value::Ref)
}

fn set_locator(vm: &mut Vm, r: Ref, place: Place, text: &str) -> Outcome {
    let text = vm.string(text)?;
    vm.set_field(r, "text", text);
    for (name, value) in place.fields() {
        vm.set_field(r, name, value);
    }
    Ok(Value::Nothing)
}

/// Part of a place given by number: anything out of range is refused.
fn numbered(vm: &mut Vm, a: &[Value]) -> Outcome {
    let part = |at: usize| if at < a.len() { a.int(at) } else { -1 };
    let place = Place { title: part(2), playlist: part(3), item: part(4), mark: part(5), ..Place::NOWHERE };
    if place.playlist > 99_999 {
        return raise(Exc::InvalidLocator, "playlist");
    }
    set_locator(vm, a.this(), place, &place.text())
}

const BD_LOCATOR: &[(&str, &str, NativeFn)] = &[
    ("<init>", "(Ljava/lang/String;)", |vm, a| {
        let text = vm.text(a.at(1))?;
        match Place::parse(&text) {
            Some(place) => set_locator(vm, a.this(), place, &text),
            None => raise(Exc::InvalidLocator, text),
        }
    }),
    ("<init>", "(Ljava/lang/String;II", numbered),
    ("getTitleNumber", "", get!("title")),
    ("getPlayListId", "", get!("playlist")),
    ("getPlayItemId", "", get!("item")),
    ("getMarkId", "", get!("mark")),
    ("getJarFileId", "", get!("jar")),
    ("getSoundId", "", get!("sound")),
    ("getDiscId", "", |vm, _| vm.string(super::DISC_ID)),
    ("isPlayListItem", "", |vm, a| Ok(Value::of(vm.field_int(a.this(), "playlist") >= 0))),
    ("isJarFileItem", "", |vm, a| Ok(Value::of(vm.field_int(a.this(), "jar") >= 0))),
    ("isSoundItem", "", |vm, a| Ok(Value::of(vm.field_int(a.this(), "sound") >= 0))),
    ("getComponentTags", "", |vm, _| strings(vm, &[]).map(Value::Ref)),
    ("getPathSegments", "", |vm, _| strings(vm, &[]).map(Value::Ref)),
];

const LOCATOR: &[(&str, &str, NativeFn)] = &[
    ("<init>", "", set!("text")),
    ("toString", "", get!("text")),
    ("toExternalForm", "", get!("text")),
    ("hasMultipleTransformations", "", no),
    ("equals", "", |vm, a| {
        let is_locator = vm.is_instance(a.at(1), "org/davic/net/Locator");
        Ok(Value::of(is_locator && vm.text_or_empty(vm.field_ref(a.this(), "text")) == vm.text_or_empty(vm.field_ref(a.at(1), "text"))))
    }),
    ("hashCode", "", value_hash),
];

/// The text of a media locator, disc locator, URL or data source.
fn locator_text(vm: &Vm, r: Ref) -> Outcome<String> {
    if r.is_null() {
        return raise(Exc::NullPointer, "");
    }
    if vm.is_instance(r, "java/net/URL") {
        return url_text(vm, r);
    }
    if vm.is_instance(r, "javax/media/protocol/DataSource") {
        return locator_text(vm, vm.field_ref(r, "locator"));
    }
    Ok(vm.text_or_empty(vm.field_ref(r, "text")))
}

/// Makes a player for what a locator names.
pub(super) fn create_player(vm: &mut Vm, source: Ref) -> Outcome<PlayerId> {
    let text = locator_text(vm, source)?;
    let Some(place) = Place::parse(&text) else { return raise(Exc::NoPlayer, text) };
    let app = vm.current.app;
    let Ok(playlist) = u32::try_from(place.playlist) else { return vm.create_player(app, false) };
    if vm.playlist(playlist)?.is_none() {
        return raise(Exc::NoPlayer, text);
    }
    let id = vm.create_player(app, true)?;
    vm.select_playlist(id, playlist, u32::try_from(place.item).ok(), u32::try_from(place.mark).ok())?;
    Ok(id)
}

// ----- players -----

fn player_object(vm: &mut Vm, id: PlayerId) -> Outcome {
    Ok(Value::Ref(vm.media_player(id)?.object))
}

fn position(vm: &mut Vm, r: Ref) -> Outcome<u64> {
    let id = vm.player_of(r)?;
    let now = vm.now;
    Ok(vm.media_player(id)?.position(now))
}

/// Runs an action on the player behind the receiver.
macro_rules! act {
    ($method:ident) => {
        |vm: &mut Vm, a: &[Value]| {
            let id = vm.player_of(a.this())?;
            vm.$method(id)?;
            Ok(Value::Nothing)
        }
    };
}

fn find_control(vm: &mut Vm, a: &[Value]) -> Outcome {
    let id = vm.player_of(a.this())?;
    let name = vm.text(a.at(1))?.replace('.', "/");
    if !vm.media_player(id)?.plays_lists {
        return Ok(NULL);
    }
    for role in ControlRole::ALL {
        let control = vm.control(id, role)?;
        if vm.is_instance(control, &name) {
            return Ok(Value::Ref(control));
        }
    }
    Ok(NULL)
}

fn all_controls(vm: &mut Vm, a: &[Value]) -> Outcome {
    let id = vm.player_of(a.this())?;
    let mut controls = Vec::new();
    if vm.media_player(id)?.plays_lists {
        for role in ControlRole::ALL {
            controls.push(vm.control(id, role)?);
        }
    }
    object_array(vm, "javax/media/Control", controls).map(Value::Ref)
}

const CONTROLLER: &[(&str, &str, NativeFn)] = &[
    ("realize", "", |vm, a| {
        let id = vm.player_of(a.this())?;
        vm.prepare(id, PlayState::Realized).map(|()| Value::Nothing)
    }),
    ("prefetch", "", |vm, a| {
        let id = vm.player_of(a.this())?;
        vm.prepare(id, PlayState::Prefetched).map(|()| Value::Nothing)
    }),
    ("deallocate", "", act!(deallocate_media)),
    ("close", "", act!(close_media)),
    ("getState", "", |vm, a| {
        let id = vm.player_of(a.this())?;
        Ok(Value::Int(vm.media_player(id)?.state.code()))
    }),
    ("getTargetState", "", |vm, a| {
        let id = vm.player_of(a.this())?;
        Ok(Value::Int(vm.media_player(id)?.state.code()))
    }),
    ("getStartLatency", "", |vm, _| duration(vm, 100 * MS)),
    ("getControl", "", find_control),
    ("getControls", "", all_controls),
    ("addControllerListener", "", |vm, a| {
        let (id, listener) = (vm.player_of(a.this())?, a.at(1));
        if listener.is_null() {
            return raise(Exc::NullPointer, "");
        }
        let listeners = &mut vm.media_player(id)?.listeners;
        listeners.retain(|other| *other != listener);
        listeners.push(listener);
        Ok(Value::Nothing)
    }),
    ("removeControllerListener", "", |vm, a| {
        let (id, listener) = (vm.player_of(a.this())?, a.at(1));
        vm.media_player(id)?.listeners.retain(|other| *other != listener);
        Ok(Value::Nothing)
    }),
];

const CLOCK: &[(&str, &str, NativeFn)] = &[
    ("syncStart", "", act!(start_media)),
    ("stop", "", act!(stop_media)),
    ("getMediaNanoseconds", "", |vm, a| Ok(Value::Long(position(vm, a.this())? as i64))),
    ("getMediaTime", "", |vm, a| {
        let position = position(vm, a.this())?;
        duration(vm, position)
    }),
    ("setMediaTime", "", |vm, a| {
        let id = vm.player_of(a.this())?;
        if a.at(1).is_null() {
            return raise(Exc::NullPointer, "");
        }
        let ns = vm.field_long(a.at(1), "ns").max(0) as u64;
        vm.seek(id, ns).map(|()| Value::Nothing)
    }),
    ("getRate", "", |vm, a| {
        let id = vm.player_of(a.this())?;
        Ok(Value::Float(vm.media_player(id)?.rate))
    }),
    ("setRate", "", |vm, a| {
        let id = vm.player_of(a.this())?;
        vm.set_media_rate(id, a.float(1)).map(Value::Float)
    }),
    ("setStopTime", "", |vm, a| {
        let id = vm.player_of(a.this())?;
        let ns = vm.field_long(a.at(1), "ns");
        let at = if a.at(1).is_null() || ns >= UNKNOWN || ns < 0 { None } else { Some(ns as u64) };
        vm.set_stop_time(id, at).map(|()| Value::Nothing)
    }),
    ("getStopTime", "", |vm, a| {
        let id = vm.player_of(a.this())?;
        let at = vm.media_player(id)?.stop_at;
        time(vm, at.map(|at| at as i64).unwrap_or(UNBOUNDED))
    }),
    ("getTimeBase", "", |vm, _| vm.single("org/bluray/player/PlayerClock")),
    ("setTimeBase", "", nothing),
    ("getSyncTime", "", |vm, a| {
        let position = position(vm, a.this())?;
        duration(vm, position)
    }),
    ("mapToTimeBase", "", |_, a| Ok(a.value(1))),
];

const PLAYER: &[(&str, &str, NativeFn)] = &[
    ("start", "", act!(start_media)),
    ("getVisualComponent", "", null),
    ("getControlPanelComponent", "", null),
    ("getGainControl", "", |vm, a| {
        let id = vm.player_of(a.this())?;
        vm.control(id, ControlRole::PrimaryGain).map(Value::Ref)
    }),
    ("addController", "", nothing),
    ("removeController", "", nothing),
    ("setSource", "", nothing),
];

// ----- controls -----

fn watch(vm: &mut Vm, a: &[Value], watch: Watch, add: bool) -> Outcome {
    let (id, listener) = (vm.player_of(a.this())?, a.at(1));
    if listener.is_null() {
        return Ok(Value::Nothing);
    }
    let watchers = &mut vm.media_player(id)?.watchers;
    watchers.retain(|other| *other != (watch, listener));
    if add {
        watchers.push((watch, listener));
    }
    Ok(Value::Nothing)
}

fn stream_of(vm: &Vm, r: Ref) -> Outcome<StreamKind> {
    match vm.payload(r)? {
        Payload::Control { role, .. } => Ok(match role {
            ControlRole::Subtitling => StreamKind::Subtitle,
            ControlRole::SecondaryAudio => StreamKind::SecondaryAudio,
            ControlRole::Overlay => StreamKind::SecondaryVideo,
            ControlRole::PlayListChange
            | ControlRole::Playback
            | ControlRole::PrimaryAudio
            | ControlRole::Angle
            | ControlRole::PrimaryGain
            | ControlRole::MaskTable
            | ControlRole::Panning
            | ControlRole::VideoSize
            | ControlRole::MediaSelect
            | ControlRole::SecondaryGain
            | ControlRole::AlignedSubtitle
            | ControlRole::OffsetSequence => StreamKind::PrimaryAudio,
        }),
        _ => raise(Exc::IllegalState, "not a control"),
    }
}

/// The languages of the streams of a kind in the item being played.
fn languages(vm: &mut Vm, r: Ref) -> Outcome<Vec<String>> {
    let (id, stream) = (vm.player_of(r)?, stream_of(vm, r)?);
    let player = vm.media_player(id)?;
    let Some(selected) = &player.selected else { return Ok(Vec::new()) };
    let item = selected.list.items.get(player.item.unwrap_or(0));
    Ok(item
        .map(|item| match stream {
            StreamKind::PrimaryAudio => item.audio.clone(),
            StreamKind::Subtitle => item.subtitles.clone(),
            StreamKind::SecondaryAudio => vec![String::new(); usize::from(item.secondary_audio)],
            StreamKind::SecondaryVideo => vec![String::new(); usize::from(item.secondary_video)],
        })
        .unwrap_or_default())
}

fn select_language(vm: &mut Vm, a: &[Value]) -> Outcome {
    let wanted = vm.text(a.at(1))?;
    let Some(at) = languages(vm, a.this())?.iter().position(|language| *language == wanted) else {
        return raise(Exc::StreamNotAvailable, wanted);
    };
    let (id, stream) = (vm.player_of(a.this())?, stream_of(vm, a.this())?);
    vm.select_stream(id, stream, at as i32 + 1).map(|()| Value::Nothing)
}

const STREAM_NUMBER: &[(&str, &str, NativeFn)] = &[
    ("getCurrentStreamNumber", "", |vm, a| {
        let stream = stream_of(vm, a.this())?;
        Ok(Value::Int(vm.player.stream(stream) as i32))
    }),
    ("listAvailableStreamNumbers", "", |vm, a| {
        let numbers: Vec<i32> = (1..=languages(vm, a.this())?.len() as i32).collect();
        int_array(vm, &numbers).map(Value::Ref)
    }),
    ("selectStreamNumber", "", |vm, a| {
        let (id, stream) = (vm.player_of(a.this())?, stream_of(vm, a.this())?);
        vm.select_stream(id, stream, a.int(1)).map(|()| Value::Nothing)
    }),
];

const LANGUAGE: &[(&str, &str, NativeFn)] = &[
    ("listAvailableLanguages", "", |vm, a| {
        let languages = languages(vm, a.this())?;
        strings(vm, &languages).map(Value::Ref)
    }),
    ("getCurrentLanguage", "", |vm, a| {
        let stream = stream_of(vm, a.this())?;
        let at = (vm.player.stream(stream) as usize).wrapping_sub(1);
        match languages(vm, a.this())?.get(at) {
            Some(language) => vm.string(language),
            None => vm.string(""),
        }
    }),
    ("selectLanguage", "", select_language),
    ("selectDefaultLanguage", "", |vm, _| vm.string("eng")),
];

const GAIN: &[(&str, &str, NativeFn)] = &[
    ("getMute", "", |vm, a| {
        let id = vm.player_of(a.this())?;
        Ok(Value::of(vm.media_player(id)?.muted))
    }),
    ("setMute", "", |vm, a| {
        let id = vm.player_of(a.this())?;
        vm.media_player(id)?.muted = a.flag(1);
        Ok(Value::Nothing)
    }),
    ("getLevel", "", |vm, a| {
        let id = vm.player_of(a.this())?;
        Ok(Value::Float(vm.media_player(id)?.level))
    }),
    ("setLevel", "", |vm, a| {
        let id = vm.player_of(a.this())?;
        let level = a.float(1).clamp(0.0, 1.0);
        vm.media_player(id)?.level = level;
        Ok(Value::Float(level))
    }),
    ("getDB", "", |vm, a| {
        let id = vm.player_of(a.this())?;
        let level = f64::from(vm.media_player(id)?.level.max(0.0001));
        Ok(Value::Float((level.log10() * 20.0) as f32))
    }),
    ("setDB", "", |vm, a| {
        let id = vm.player_of(a.this())?;
        vm.media_player(id)?.level = (10f64.powf(f64::from(a.float(1)) / 20.0) as f32).clamp(0.0, 1.0);
        Ok(a.value(1))
    }),
    ("addGainChangeListener", "", nothing),
    ("removeGainChangeListener", "", nothing),
];

fn video_size(vm: &mut Vm, _: &[Value]) -> Outcome {
    let full = Rect::new(0, 0, 1920, 1080);
    let (source, destination) = (boxed_rect(vm, full)?, boxed_rect(vm, full)?);
    vm.make("javax/tv/media/AWTVideoSize", &[("source", Value::Ref(source)), ("destination", Value::Ref(destination))]).map(Value::Ref)
}

fn current_playlist(vm: &mut Vm, r: Ref) -> Outcome {
    let id = vm.player_of(r)?;
    let title = i32::from(vm.player.title);
    let player = vm.media_player(id)?;
    let Some(selected) = &player.selected else { return Ok(NULL) };
    let part = |value: Option<u32>| value.map(|value| value as i32).unwrap_or(-1);
    let place = Place { title, playlist: selected.number as i32, item: part(selected.play_item), mark: part(selected.mark), ..Place::NOWHERE };
    locator(vm, place)
}

fn skip_marks(vm: &mut Vm, a: &[Value], forward: bool) -> Outcome {
    const ENTRY: i32 = 1;
    let id = vm.player_of(a.this())?;
    vm.skip_marks(id, a.int(1) == ENTRY, forward).map(Value::of)
}

fn set_source(vm: &mut Vm, a: &[Value]) -> Outcome {
    vm.set_field(a.this(), "source", a.value(1));
    Ok(Value::Nothing)
}

/// How far the player of an event is.
fn event_time(vm: &mut Vm, a: &[Value]) -> Outcome {
    let source = vm.field_ref(a.this(), "source");
    let position = if source.is_null() { 0 } else { position(vm, source)? };
    duration(vm, position)
}

fn event_state(vm: &mut Vm, a: &[Value]) -> Outcome {
    let source = vm.field_ref(a.this(), "source");
    if source.is_null() {
        return Ok(Value::Int(PlayState::Prefetched.code()));
    }
    let id = vm.player_of(source)?;
    Ok(Value::Int(vm.media_player(id)?.state.code()))
}

pub(super) const NATIVES: Natives = &[
    (
        "javax/media/Time",
        &[
            ("<init>", "(J)", |vm, a| {
                vm.set_field(a.this(), "ns", a.value(1));
                Ok(Value::Nothing)
            }),
            ("<init>", "(D)", |vm, a| {
                vm.set_field(a.this(), "ns", Value::Long((a.double(1) * 1e9) as i64));
                Ok(Value::Nothing)
            }),
            ("getNanoseconds", "", get!("ns")),
            ("getSeconds", "", |vm, a| Ok(Value::Double(vm.field_long(a.this(), "ns") as f64 / 1e9))),
            ("secondsToNanoseconds", "", |_, a| Ok(Value::Long((a.double(1) * 1e9) as i64))),
            ("equals", "", value_equals),
            ("hashCode", "", value_hash),
        ],
    ),
    (
        "javax/media/MediaLocator",
        &[
            ("<init>", "(Ljava/lang/String;)", set!("text")),
            ("<init>", "", |vm, a| {
                let text = locator_text(vm, a.at(1))?;
                let text = vm.string(&text)?;
                vm.set_field(a.this(), "text", text);
                Ok(Value::Nothing)
            }),
            ("toString", "", get!("text")),
            ("toExternalForm", "", get!("text")),
            ("getProtocol", "", |vm, a| {
                let text = locator_text(vm, a.this())?;
                vm.string(text.split(':').next().unwrap_or(""))
            }),
            ("getRemainder", "", |vm, a| {
                let text = locator_text(vm, a.this())?;
                vm.string(text.split_once(':').map(|(_, rest)| rest).unwrap_or(""))
            }),
        ],
    ),
    ("org/davic/net/Locator", LOCATOR),
    ("org/bluray/net/BDLocator", BD_LOCATOR),
    (
        "javax/tv/locator/LocatorFactory",
        &[
            ("getInstance", "", |vm, _| vm.single("javax/tv/locator/LocatorFactory")),
            ("createLocator", "", |vm, a| {
                let text = vm.text(a.at(1))?;
                match Place::parse(&text) {
                    Some(place) => locator(vm, place),
                    None => vm.make("org/davic/net/Locator", &[("text", a.value(1))]).map(Value::Ref),
                }
            }),
            ("transformLocator", "", |vm, a| object_array(vm, "javax/tv/locator/Locator", vec![a.at(1)]).map(Value::Ref)),
        ],
    ),
    (
        "javax/media/Manager",
        &[
            ("createPlayer", "", |vm, a| {
                let id = create_player(vm, a.at(0))?;
                player_object(vm, id)
            }),
            ("createDataSource", "", |vm, a| {
                let text = locator_text(vm, a.at(0))?;
                let text = vm.string(&text)?;
                let locator = vm.make("javax/media/MediaLocator", &[("text", text)])?;
                vm.make("javax/media/protocol/DataSource", &[("locator", Value::Ref(locator))]).map(Value::Ref)
            }),
            ("getSystemTimeBase", "", |vm, _| vm.single("org/bluray/player/PlayerClock")),
        ],
    ),
    (
        "javax/media/protocol/DataSource",
        &[
            ("<init>", "()", nothing),
            ("<init>", "", set!("locator")),
            ("getLocator", "", get!("locator")),
            ("setLocator", "", set!("locator")),
            ("connect", "", nothing),
            ("disconnect", "", nothing),
            ("start", "", nothing),
            ("stop", "", nothing),
        ],
    ),
    (
        "org/bluray/player/PlayerClock",
        &[
            ("getNanoseconds", "", |vm, _| Ok(Value::Long(vm.now as i64))),
            ("getTime", "", |vm, _| {
                let now = vm.now;
                duration(vm, now)
            }),
        ],
    ),
    ("javax/media/Player", PLAYER),
    ("javax/media/Controller", CONTROLLER),
    ("javax/media/Clock", CLOCK),
    (
        "javax/media/Duration",
        &[("getDuration", "", |vm, a| {
            let id = vm.player_of(a.this())?;
            let player = vm.media_player(id)?;
            if player.selected.is_none() {
                return time(vm, UNKNOWN);
            }
            let length = player.duration();
            duration(vm, length)
        })],
    ),
    (
        "javax/tv/service/selection/ServiceMediaHandler",
        &[("getServiceContentLocators", "", |vm, a| {
            let current = match current_playlist(vm, a.this())? {
                Value::Ref(locator) if !locator.is_null() => vec![locator],
                _ => Vec::new(),
            };
            object_array(vm, "javax/tv/locator/Locator", current).map(Value::Ref)
        })],
    ),
    ("javax/media/Control", &[("getControlComponent", "", null)]),
    (
        "org/bluray/media/PlayListChangeControl",
        &[
            ("getCurrentPlayList", "", |vm, a| current_playlist(vm, a.this())),
            ("selectPlayList", "", |vm, a| {
                if a.at(1).is_null() {
                    return raise(Exc::NullPointer, "");
                }
                let (id, place) = (vm.player_of(a.this())?, Place::of(vm, a.at(1)));
                let Ok(playlist) = u32::try_from(place.playlist) else { return raise(Exc::InvalidPlayList, "no playlist") };
                if vm.playlist(playlist)?.is_none() {
                    return raise(Exc::InvalidPlayList, format!("{playlist:05}"));
                }
                vm.select_playlist(id, playlist, u32::try_from(place.item).ok(), u32::try_from(place.mark).ok())?;
                Ok(Value::Nothing)
            }),
        ],
    ),
    (
        "org/bluray/media/PlaybackControl",
        &[
            ("addPlaybackControlListener", "", |vm, a| watch(vm, a, Watch::Playback, true)),
            ("removePlaybackControlListener", "", |vm, a| watch(vm, a, Watch::Playback, false)),
            ("skipToMark", "", |vm, a| {
                let id = vm.player_of(a.this())?;
                vm.skip_to_mark(id, a.int(1)).map(|()| Value::Nothing)
            }),
            ("skipToPlayItem", "", |vm, a| {
                let id = vm.player_of(a.this())?;
                vm.skip_to_item(id, a.int(1)).map(|()| Value::Nothing)
            }),
            ("skipToNextMark", "", |vm, a| skip_marks(vm, a, true)),
            ("skipToPreviousMark", "", |vm, a| skip_marks(vm, a, false)),
        ],
    ),
    ("org/bluray/media/StreamNumberControl", STREAM_NUMBER),
    ("org/davic/media/LanguageControl", LANGUAGE),
    (
        "org/davic/media/SubtitlingLanguageControl",
        &[
            ("isSubtitlingOn", "", |vm, _| Ok(Value::of(vm.player.subtitles_shown()))),
            ("setSubtitling", "", |vm, a| {
                let id = vm.player_of(a.this())?;
                vm.show_subtitles(id, a.flag(1)).map(Value::of)
            }),
        ],
    ),
    (
        "org/dvb/media/SubtitlingEventControl",
        &[
            ("addSubtitleListener", "", |vm, a| watch(vm, a, Watch::Subtitle, true)),
            ("removeSubtitleListener", "", |vm, a| watch(vm, a, Watch::Subtitle, false)),
        ],
    ),
    (
        "org/bluray/media/SubtitlingControl",
        &[
            ("isPipSubtitleMode", "", no),
            ("setPipSubtitleMode", "", no),
            ("getSubtitleStyle", "", null),
            ("setSubtitleStyle", "", nothing),
            ("setSubtitlePosition", "", nothing),
        ],
    ),
    (
        "org/bluray/media/AngleControl",
        &[
            ("addAngleChangeListener", "", |vm, a| watch(vm, a, Watch::Angle, true)),
            ("removeAngleChangeListener", "", |vm, a| watch(vm, a, Watch::Angle, false)),
            ("getAvailableAngles", "", |vm, a| {
                let id = vm.player_of(a.this())?;
                let player = vm.media_player(id)?;
                let item = player.selected.as_ref().and_then(|selected| selected.list.items.get(player.item.unwrap_or(0)));
                Ok(Value::Int(item.map(|item| i32::from(item.angles)).unwrap_or(1)))
            }),
            ("getCurrentAngle", "", |vm, _| Ok(Value::Int(vm.player.player_register(3, vm.now).unwrap_or(1) as i32))),
            ("selectAngle", "", |vm, a| {
                let id = vm.player_of(a.this())?;
                vm.select_angle(id, a.int(1)).map(|()| Value::Nothing)
            }),
        ],
    ),
    ("javax/media/GainControl", GAIN),
    (
        "org/bluray/media/PanningControl",
        &[
            ("setFrontRear", "", nothing),
            ("setLeftRight", "", nothing),
            ("getFrontRear", "", |_, _| Ok(Value::Float(0.0))),
            ("getLeftRight", "", |_, _| Ok(Value::Float(0.0))),
            ("setPosition", "", nothing),
        ],
    ),
    (
        "org/bluray/media/PiPControl",
        &[
            ("getDisplay", "", no),
            ("setDisplay", "", nothing),
            ("getFullScreen", "", no),
            ("setFullScreen", "", nothing),
            ("getPiPPosition", "", null),
            ("addPiPStatusListener", "", nothing),
            ("removePiPStatusListener", "", nothing),
        ],
    ),
    ("org/bluray/media/AsynchronousPiPControl", &[("start", "", nothing), ("stop", "", nothing)]),
    (
        "org/bluray/media/UOMaskTableControl",
        &[
            ("addUOMaskTableEventListener", "", |vm, a| watch(vm, a, Watch::MaskTable, true)),
            ("removeUOMaskTableEventListener", "", |vm, a| watch(vm, a, Watch::MaskTable, false)),
            ("getMaskedUOTable", "", |vm, _| vm.new_array(crate::classfile::Kind::Boolean, 64).map(Value::Ref)),
        ],
    ),
    (
        "javax/tv/media/MediaSelectControl",
        &[
            ("addMediaSelectListener", "", |vm, a| watch(vm, a, Watch::MediaSelect, true)),
            ("removeMediaSelectListener", "", |vm, a| watch(vm, a, Watch::MediaSelect, false)),
            ("getCurrentSelection", "", |vm, a| {
                let current = match current_playlist(vm, a.this())? {
                    Value::Ref(locator) if !locator.is_null() => vec![locator],
                    _ => Vec::new(),
                };
                object_array(vm, "javax/tv/locator/Locator", current).map(Value::Ref)
            }),
        ],
    ),
    (
        "javax/tv/media/AWTVideoSizeControl",
        &[
            ("getSourceVideoSize", "", |vm, _| dimension(vm, 1920, 1080)),
            ("getSize", "", video_size),
            ("getDefaultSize", "", video_size),
            ("setSize", "", yes),
            ("checkSize", "", |_, a| Ok(a.value(1))),
        ],
    ),
    (
        "javax/tv/media/AWTVideoSize",
        &[
            ("<init>", "", |vm, a| set_all(vm, a, 1, &["source", "destination"])),
            ("getSource", "", get!("source")),
            ("getDestination", "", get!("destination")),
            ("getXScale", "", |_, _| Ok(Value::Float(1.0))),
            ("getYScale", "", |_, _| Ok(Value::Float(1.0))),
        ],
    ),
    (
        "org/blurayx/s3d/media/GraphicsOffsetSequenceControl",
        &[
            ("addOffsetSequenceChangeListener", "", |vm, a| watch(vm, a, Watch::OffsetSequence, true)),
            ("removeOffsetSequenceChangeListener", "", |vm, a| watch(vm, a, Watch::OffsetSequence, false)),
            ("setSequenceId", "", |vm, a| {
                let id = vm.player_of(a.this())?;
                vm.select_offset_sequence(id, a.int(1)).map(|()| Value::Nothing)
            }),
            ("getSequenceId", "", no),
        ],
    ),
    (
        "org/blurayx/s3d/media/AlignedSubtitleControl",
        &[("addAlignedSubtitleChangeListener", "", nothing), ("removeAlignedSubtitleChangeListener", "", nothing)],
    ),
    // ----- events -----
    ("javax/media/ControllerEvent", &[("<init>", "", set_source), ("getSourceController", "", get!("source"))]),
    ("javax/media/TransitionEvent", &[("getPreviousState", "", event_state), ("getCurrentState", "", event_state), ("getTargetState", "", event_state)]),
    ("javax/media/StopEvent", &[("getMediaTime", "", event_time)]),
    ("javax/media/StartEvent", &[("getMediaTime", "", event_time), ("getTimeBaseTime", "", event_time)]),
    ("javax/media/RateChangeEvent", &[("getRate", "", get!("rate"))]),
    ("javax/media/DurationUpdateEvent", &[("<init>", "", |vm, a| set_all(vm, a, 1, &["source", "duration"])), ("getDuration", "", get!("duration"))]),
    ("org/davic/media/MediaTimePositionChangedEvent", &[("getMediaTime", "", event_time)]),
    ("org/bluray/media/PlaybackMarkEvent", &[("getMark", "", get!("n"))]),
    ("org/bluray/media/PlaybackPlayItemEvent", &[("getPlayItem", "", get!("n"))]),
    ("org/bluray/media/AngleChangeEvent", &[("getAngle", "", get!("n"))]),
    ("org/bluray/media/UOMaskedEvent", &[("getUOMaskPosition", "", get!("n"))]),
    ("org/blurayx/s3d/media/GraphicsOffsetSequenceChangeEvent", &[("getOffsetSequenceId", "", get!("n"))]),
    ("org/bluray/ti/CodingType", &[("<init>", "", set!("name")), ("toString", "", get!("name")), ("equals", "", value_equals), ("hashCode", "", value_hash)]),
];

fn coding(vm: &mut Vm, class: &str, name: &str) -> Outcome {
    let name = vm.string(name)?;
    vm.make(class, &[("name", name)]).map(Value::Ref)
}

macro_rules! codings {
    ($class:literal: $($name:literal)*) => {
        &[$(($name, |vm, _| coding(vm, $class, $name)),)*]
    };
}

pub(super) const STATICS: Statics = &[
    ("javax/media/Clock", &[("RESET", |vm, _| time(vm, UNBOUNDED))]),
    ("javax/media/Duration", &[("DURATION_UNBOUNDED", |vm, _| time(vm, UNBOUNDED)), ("DURATION_UNKNOWN", |vm, _| time(vm, UNKNOWN))]),
    (
        "org/bluray/ti/CodingType",
        codings!("org/bluray/ti/CodingType":
            "MPEG1_VIDEO" "MPEG2_VIDEO" "MPEG4_AVC_VIDEO" "SMPTE_VC1_VIDEO" "MPEG1_AUDIO" "MPEG2_AUDIO" "LPCM_AUDIO" "DOLBY_AC3_AUDIO"
            "DTS_AUDIO" "DOLBY_LOSSLESS_AUDIO" "DOLBY_DIGITAL_PLUS_AUDIO" "DTS_HD_AUDIO" "DTS_HD_AUDIO_EXCEPT_XLL" "DTS_HD_AUDIO_XLL"
            "DTS_HD_AUDIO_LBR" "PRESENTATION_GRAPHICS" "INTERACTIVE_GRAPHICS" "TEXT_SUBTITLE"),
    ),
    ("org/blurayx/s3d/ti/StereoscopicCodingType", codings!("org/blurayx/s3d/ti/StereoscopicCodingType": "MPEG4_MVC_VIDEO")),
];

#[cfg(test)]
mod tests {
    use super::Place;

    #[test]
    fn locators_are_read_and_written_alike() {
        let place = Place::parse("bd://1.PLAYLIST:00123.ITEM:2.MARK:3").expect("a locator");
        assert_eq!((place.title, place.playlist, place.item, place.mark), (1, 123, 2, 3));
        assert_eq!(place.text(), "bd://1.PLAYLIST:00123.ITEM:2.MARK:3");
        assert_eq!(Place::parse("bd://PLAYLIST:00020").map(|place| place.playlist), Some(20));
        assert_eq!(Place::parse("bd://JAR:00001").map(|place| (place.jar, place.text())), Some((1, "bd://JAR:00001".to_string())));
        assert_eq!(Place::parse("http://example.invalid/"), None);
        assert_eq!(Place::parse("bd://zz.PLAYLIST:1"), None);
        assert_eq!(Place::parse("bd://1.PLAYLIST:99999999999"), None);
    }
}
