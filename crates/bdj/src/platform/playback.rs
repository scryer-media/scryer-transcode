//! `javax.media` and the controls of a playlist: what disc code uses to
//! choose and play a playlist.

use super::awt::{boxed_rect, dimension, get, set, set_all};
use super::lang::{elements, int_array, object_array, strings, value_equals, value_hash};
use super::net::url_text;
use super::{NativeFn, Natives, Statics, no, nothing, null, yes};
use crate::player::media::{ControlRole, NamedStreams, PlayState, PlayerId, Watch};
use crate::record::{Rect, StreamKind};
use crate::vm::flow::{Exc, Outcome, raise};
use crate::vm::heap::Payload;
use crate::vm::value::{Arguments, NULL, Ref, Value};
use crate::vm::{MAX_NATIVE_DEPTH, MS, Vm};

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
    pub audio: i32,
    pub secondary_audio: i32,
    pub video: i32,
    pub secondary_video: i32,
    pub subtitle: i32,
}

impl Place {
    pub const NOWHERE: Place =
        Place { title: -1, playlist: -1, item: -1, mark: -1, jar: -1, sound: -1, audio: -1, secondary_audio: -1, video: -1, secondary_video: -1, subtitle: -1 };

    /// The part a stream's tag names, `None` for any other tag.
    fn tagged(&mut self, tag: &str) -> Option<&mut i32> {
        match tag {
            "A1" => Some(&mut self.audio),
            "A2" => Some(&mut self.secondary_audio),
            "V1" => Some(&mut self.video),
            "V2" => Some(&mut self.secondary_video),
            "P" => Some(&mut self.subtitle),
            _ => None,
        }
    }

    /// The tags of the streams named, in the order given.
    fn tags(&self, order: [&'static str; 5]) -> Vec<String> {
        let mut place = *self;
        order.iter().filter_map(|tag| place.tagged(tag).filter(|number| **number > 0).map(|number| format!("{tag}:{number}"))).collect()
    }

    /// The streams to select with the playlist. There is one main picture,
    /// so its number changes nothing.
    fn streams(&self) -> NamedStreams {
        let named = |number: i32| u32::try_from(number).ok().filter(|number| *number > 0);
        NamedStreams {
            audio: named(self.audio),
            subtitle: named(self.subtitle),
            secondary_audio: named(self.secondary_audio),
            secondary_video: named(self.secondary_video),
        }
    }

    /// Reads `bd://<title>.PLAYLIST:<n>.ITEM:<n>.MARK:<n>` and its kin.
    pub fn parse(text: &str) -> Option<Place> {
        Address::parse(text).map(|address| address.place)
    }

    /// The place, `None` when a number is out of range or it names both an
    /// archive and a sound.
    fn checked(self) -> Option<Place> {
        let is_within = |number: i32, last: i32| (-1..=last).contains(&number);
        let is_valid = is_title_number(self.title)
            && is_within(self.playlist, LAST_PLAYLIST)
            && is_within(self.item, LAST_ITEM)
            && is_within(self.mark, LAST_ITEM)
            && is_within(self.jar, LAST_JAR)
            && is_within(self.sound, LAST_SOUND)
            && (self.jar < 0 || self.sound < 0);
        is_valid.then_some(self)
    }

    fn fields(&self) -> [(&'static str, Value); 11] {
        [
            ("title", Value::Int(self.title)),
            ("playlist", Value::Int(self.playlist)),
            ("item", Value::Int(self.item)),
            ("mark", Value::Int(self.mark)),
            ("jar", Value::Int(self.jar)),
            ("sound", Value::Int(self.sound)),
            ("audio", Value::Int(self.audio)),
            ("secondaryAudio", Value::Int(self.secondary_audio)),
            ("video", Value::Int(self.video)),
            ("secondaryVideo", Value::Int(self.secondary_video)),
            ("subtitle", Value::Int(self.subtitle)),
        ]
    }

    /// The place of a `BDLocator`.
    pub fn of(vm: &Vm, r: Ref) -> Place {
        let part = |name| vm.field_int(r, name);
        Place {
            title: part("title"),
            playlist: part("playlist"),
            item: part("item"),
            mark: part("mark"),
            jar: part("jar"),
            sound: part("sound"),
            audio: part("audio"),
            secondary_audio: part("secondaryAudio"),
            video: part("video"),
            secondary_video: part("secondaryVideo"),
            subtitle: part("subtitle"),
        }
    }
}

const LAST_PLAYLIST: i32 = 1_999;
const LAST_ITEM: i32 = 998;
const LAST_JAR: i32 = 99_999;
const LAST_SOUND: i32 = 127;

/// -1 is no title, and the last two are the one to resume and the first
/// playback.
fn is_title_number(number: i32) -> bool {
    (-1..=999).contains(&number) || matches!(number, 65_534 | 65_535)
}

fn is_disc_id(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// All a disc locator says: its place, and the parts that are text.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Address {
    place: Place,
    disc: Option<String>,
    /// What follows the number of an archive.
    segments: Option<String>,
}

impl Address {
    fn at(place: Place) -> Address {
        Address { place, disc: None, segments: None }
    }

    /// Reads a locator; `None` when any part of it is not known, is out of
    /// range or is out of place. An archive and a sound are named alone.
    fn parse(text: &str) -> Option<Address> {
        let rest = text.strip_prefix("bd://")?;
        let mut address = Address::at(Place::NOWHERE);
        if let Some(archive) = rest.strip_prefix("JAR:") {
            let (number, segments) = archive.split_at_checked(5)?;
            address.place.jar = number.parse().ok()?;
            address.segments = (!segments.is_empty()).then(|| segments.to_string());
        } else if let Some(number) = rest.strip_prefix("SOUND:") {
            address.place.sound = i32::from_str_radix(number, 16).ok()?;
        } else {
            address.read_playlist(rest)?;
        }
        address.place = address.place.checked()?;
        Some(address)
    }

    /// Reads parts divided by dots, and by `&` from a stream's tag on. Where
    /// one of the two is not found the other divides, except in front of the
    /// first part.
    fn read_playlist(&mut self, text: &str) -> Option<()> {
        let mut is_after_tag = false;
        let mut found = text.split_once('.');
        let mut left = text;
        loop {
            let (part, next) = found.map_or((left, None), |(part, next)| (part, Some(next)));
            is_after_tag |= self.read_part(part)?;
            let Some(next) = next else { return Some(()) };
            left = next;
            is_after_tag &= next.contains('&');
            let first = if is_after_tag { '&' } else { '.' };
            found = next.split_once(first).or_else(|| next.split_once('&'));
        }
    }

    /// Reads one part and tells whether it is a stream's tag.
    fn read_part(&mut self, part: &str) -> Option<bool> {
        let place = &mut self.place;
        if place.playlist < 0 {
            if is_disc_id(part) {
                self.disc = Some(part.to_string());
            } else if part.len() <= 4 {
                place.title = i32::from_str_radix(part, 16).ok()?;
            } else {
                place.playlist = part.strip_prefix("PLAYLIST:")?.parse().ok()?;
            }
            return Some(false);
        }
        let (name, number) = part.split_once(':')?;
        let number: i32 = number.parse().ok()?;
        match name {
            "ITEM" => place.item = number,
            "MARK" => place.mark = number,
            _ => {
                *place.tagged(name)? = Some(number).filter(|number| *number >= 0)?;
                return Some(true);
            }
        }
        Some(false)
    }

    fn text(&self) -> String {
        let place = &self.place;
        let mut parts: Vec<String> = self.disc.iter().cloned().collect();
        if place.title >= 0 {
            parts.push(format!("{:x}", place.title));
        }
        if place.jar >= 0 {
            parts.push(format!("JAR:{:05}{}", place.jar, self.segments.as_deref().unwrap_or_default()));
        } else if place.playlist >= 0 {
            for (name, number) in [("PLAYLIST", place.playlist), ("ITEM", place.item), ("MARK", place.mark)] {
                if number >= 0 {
                    parts.push(format!("{name}:{number:05}"));
                }
            }
            let tags = place.tags(["A1", "A2", "V1", "V2", "P"]);
            if !tags.is_empty() {
                parts.push(tags.join("&"));
            }
        } else if place.sound >= 0 {
            parts.push(format!("SOUND:{:x}", place.sound));
        }
        format!("bd://{}", parts.join("."))
    }

    /// The address of a `BDLocator`.
    fn of(vm: &Vm, r: Ref) -> Outcome<Address> {
        let part = |name| {
            let text = vm.field_ref(r, name);
            if text.is_null() { Ok(None) } else { vm.text(text).map(Some) }
        };
        Ok(Address { place: Place::of(vm, r), disc: part("disc")?, segments: part("segments")? })
    }
}

pub(super) fn locator(vm: &mut Vm, place: Place) -> Outcome {
    let address = Address::at(place);
    new_locator(vm, &address, &address.text())
}

fn new_locator(vm: &mut Vm, address: &Address, text: &str) -> Outcome {
    let r = vm.make("org/bluray/net/BDLocator", &[])?;
    set_locator(vm, r, address, text)?;
    Ok(Value::Ref(r))
}

fn set_locator(vm: &mut Vm, r: Ref, address: &Address, text: &str) -> Outcome {
    for (name, part) in [("text", Some(text)), ("disc", address.disc.as_deref()), ("segments", address.segments.as_deref())] {
        let part = match part {
            Some(part) => vm.string(part)?,
            None => NULL,
        };
        vm.set_field(r, name, part);
    }
    for (name, value) in address.place.fields() {
        vm.set_field(r, name, value);
    }
    Ok(Value::Nothing)
}

/// A locator given by the disc's id and the numbers in `place`.
fn numbered(vm: &mut Vm, a: &[Value], place: Place) -> Outcome {
    let disc = if a.at(1).is_null() { None } else { Some(vm.text(a.at(1))?) };
    if disc.as_deref().is_some_and(|disc| !is_disc_id(disc)) {
        return raise(Exc::InvalidDiscLocator, "disc");
    }
    let Some(place) = place.checked() else { return raise(Exc::InvalidDiscLocator, format!("{place:?}")) };
    let address = Address { place, disc, segments: None };
    set_locator(vm, a.this(), &address, &address.text())
}

/// A locator given by number, with the streams of a playlist as tags.
fn numbered_with_tags(vm: &mut Vm, a: &[Value]) -> Outcome {
    let mut place = Place { title: a.int(2), playlist: a.int(3), item: a.int(4), mark: a.int(5), ..Place::NOWHERE };
    if !a.at(6).is_null() {
        for tag in elements(vm, a.at(6))? {
            let text = vm.text(tag)?;
            let named = text.split_once(':').and_then(|(name, number)| Some((place.tagged(name)?, number.parse().ok()?)));
            let Some((slot, number)) = named else { return raise(Exc::InvalidDiscLocator, text) };
            *slot = number;
        }
    }
    numbered(vm, a, place)
}

/// Changes one number of a locator, and its text with it.
macro_rules! renumber {
    ($field:literal) => {
        |vm: &mut Vm, a: &[Value]| {
            if a.int(1) >= 0 && a.int(1) != vm.field_int(a.this(), $field) {
                vm.set_field(a.this(), $field, a.value(1));
                let text = Address::of(vm, a.this())?.text();
                let text = vm.string(&text)?;
                vm.set_field(a.this(), "text", text);
            }
            Ok(Value::Nothing)
        }
    };
}

/// The tags of a playlist's locator.
fn component_tags(vm: &Vm, r: Ref) -> Vec<String> {
    let place = Place::of(vm, r);
    if place.playlist >= 0 { place.tags(["V1", "A1", "V2", "A2", "P"]) } else { Vec::new() }
}

const BD_LOCATOR: &[(&str, &str, NativeFn)] = &[
    ("<init>", "(Ljava/lang/String;)", |vm, a| {
        let text = vm.text(a.at(1))?;
        match Address::parse(&text) {
            Some(address) => set_locator(vm, a.this(), &address, &text),
            None => raise(Exc::InvalidDiscLocator, text),
        }
    }),
    ("<init>", "(Ljava/lang/String;II)", |vm, a| numbered(vm, a, Place { title: a.int(2), playlist: a.int(3), ..Place::NOWHERE })),
    ("<init>", "(Ljava/lang/String;III)", |vm, a| numbered(vm, a, Place { title: a.int(2), jar: a.int(3), sound: a.int(4), ..Place::NOWHERE })),
    ("<init>", "(Ljava/lang/String;IIII[", numbered_with_tags),
    ("getTitleNumber", "", get!("title")),
    ("getPlayListId", "", get!("playlist")),
    ("getPlayItemId", "", get!("item")),
    ("getMarkId", "", get!("mark")),
    ("getJarFileId", "", get!("jar")),
    ("getSoundId", "", get!("sound")),
    ("getDiscId", "", get!("disc")),
    ("isPlayListItem", "", |vm, a| Ok(Value::of(vm.field_int(a.this(), "playlist") >= 0))),
    ("isJarFileItem", "", |vm, a| Ok(Value::of(vm.field_int(a.this(), "jar") >= 0))),
    ("isSoundItem", "", |vm, a| Ok(Value::of(vm.field_int(a.this(), "sound") >= 0))),
    ("getPrimaryAudioStreamNumber", "", get!("audio")),
    ("getSecondaryAudioStreamNumber", "", get!("secondaryAudio")),
    ("getPrimaryVideoStreamNumber", "", get!("video")),
    ("getSecondaryVideoStreamNumber", "", get!("secondaryVideo")),
    ("getPGTextStreamNumber", "", get!("subtitle")),
    ("setPlayListId", "", renumber!("playlist")),
    ("setPlayItemId", "", renumber!("item")),
    ("setMarkId", "", renumber!("mark")),
    ("setPrimaryAudioStreamNumber", "", renumber!("audio")),
    ("setSecondaryAudioStreamNumber", "", renumber!("secondaryAudio")),
    ("setPrimaryVideoStreamNumber", "", renumber!("video")),
    ("setSecondaryVideoStreamNumber", "", renumber!("secondaryVideo")),
    ("setPGTextStreamNumber", "", renumber!("subtitle")),
    ("getComponentTagsCount", "", |vm, a| Ok(Value::Int(component_tags(vm, a.this()).len() as i32))),
    ("getComponentTags", "", |vm, a| {
        let tags = component_tags(vm, a.this());
        strings(vm, &tags).map(Value::Ref)
    }),
    ("getPathSegments", "", get!("segments")),
    ("getUrl", "", |vm, a| {
        let text = Address::of(vm, a.this())?.text();
        vm.string(&text)
    }),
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
fn locator_text(vm: &Vm, mut r: Ref) -> Outcome<String> {
    // The locator of a data source can be a data source, or itself.
    for _ in 0..MAX_NATIVE_DEPTH {
        if r.is_null() {
            return raise(Exc::NullPointer, "");
        }
        if vm.is_instance(r, "java/net/URL") {
            return url_text(vm, r);
        }
        if !vm.is_instance(r, "javax/media/protocol/DataSource") {
            return Ok(vm.text_or_empty(vm.field_ref(r, "text")));
        }
        r = vm.field_ref(r, "locator");
    }
    raise(Exc::IllegalArgument, "locator")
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
    vm.select_playlist(id, playlist, u32::try_from(place.item).ok(), u32::try_from(place.mark).ok(), place.streams())?;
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
        let known = vm.media_player(id)?.listeners.len();
        vm.work(known / 4)?;
        vm.grow(size_of::<Ref>())?;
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
    let known = vm.media_player(id)?.watchers.len();
    vm.work(known / 4)?;
    if add {
        vm.grow(size_of::<(Watch, Ref)>())?;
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

/// The one stream a locator names for the item being played.
struct NamedComponent {
    /// `None` for the main picture, of which there is one.
    stream: Option<StreamKind>,
    number: i32,
}

fn component(vm: &mut Vm, control: Ref, r: Ref) -> Outcome<NamedComponent> {
    let id = vm.player_of(control)?;
    if !vm.is_instance(r, "org/bluray/net/BDLocator") || component_tags(vm, r).len() != 1 {
        return raise(Exc::InvalidLocator, "not one stream");
    }
    let place = Place::of(vm, r);
    let player = vm.media_player(id)?;
    let is_current = player.state >= PlayState::Prefetched
        && player.selected.as_ref().is_some_and(|selected| {
            let item = player.item.map_or(selected.play_item.unwrap_or(0) as i32, |item| item as i32);
            place.playlist == selected.number as i32 && (place.item == -1 || place.item == item)
        });
    if !is_current {
        return raise(Exc::InvalidLocator, "not what plays");
    }
    let named = [
        (None, place.video),
        (Some(StreamKind::PrimaryAudio), place.audio),
        (Some(StreamKind::SecondaryVideo), place.secondary_video),
        (Some(StreamKind::SecondaryAudio), place.secondary_audio),
        (Some(StreamKind::Subtitle), place.subtitle),
    ];
    match named.into_iter().find(|(_, number)| *number > 0) {
        Some((stream, number)) => Ok(NamedComponent { stream, number }),
        None => raise(Exc::InvalidLocator, "no stream"),
    }
}

fn select_component(vm: &mut Vm, control: Ref, r: Ref) -> Outcome {
    let NamedComponent { stream, number } = component(vm, control, r)?;
    let Some(stream) = stream else { return Ok(Value::Nothing) };
    let id = vm.player_of(control)?;
    if vm.select_component(id, stream, number)? { Ok(Value::Nothing) } else { raise(Exc::InvalidLocator, "no such stream") }
}

/// The player and the second picture's stream a call names.
fn second_picture(vm: &mut Vm, a: &[Value]) -> Outcome<(PlayerId, i32)> {
    let named = component(vm, a.this(), a.at(1))?;
    if named.stream != Some(StreamKind::SecondaryVideo) {
        return raise(Exc::InvalidServiceComponent, "not a second picture");
    }
    Ok((vm.player_of(a.this())?, named.number))
}

/// One locator for each stream selected for the playlist.
fn current_selection(vm: &mut Vm, a: &[Value]) -> Outcome {
    let id = vm.player_of(a.this())?;
    let (title, choice) = (i32::from(vm.player.title), vm.player.choice());
    let player = vm.media_player(id)?;
    let mut places = Vec::new();
    if let Some(selected) = &player.selected {
        // The choice in force is another playlist's until this one is entered.
        let named = match player.item {
            Some(_) => NamedStreams {
                audio: choice.audio,
                subtitle: choice.subtitle,
                secondary_audio: choice.secondary_audio,
                secondary_video: choice.secondary_video,
            },
            None => selected.streams,
        };
        let part = |number: Option<u32>| number.map_or(-1, |number| number as i32);
        let place = Place { title, playlist: selected.number as i32, item: part(selected.play_item), mark: part(selected.mark), ..Place::NOWHERE };
        places.extend(named.audio.map(|_| Place { audio: part(named.audio), ..place }));
        places.extend(named.secondary_video.map(|_| Place { secondary_video: part(named.secondary_video), ..place }));
        places.extend(named.secondary_audio.map(|_| Place { secondary_audio: part(named.secondary_audio), ..place }));
        places.extend(named.subtitle.map(|_| Place { subtitle: part(named.subtitle), ..place }));
    }
    let mut locators = Vec::with_capacity(places.len());
    for place in places {
        if let Value::Ref(locator) = locator(vm, place)? {
            locators.push(locator);
        }
    }
    object_array(vm, "javax/tv/locator/Locator", locators).map(Value::Ref)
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
                match Address::parse(&text) {
                    Some(address) => new_locator(vm, &address, &text),
                    None if text.starts_with("bd:/") => raise(Exc::MalformedLocator, text),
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
                let id = vm.player_of(a.this())?;
                let place = if vm.is_instance(a.at(1), "org/bluray/ti/PlayList") {
                    Place { playlist: vm.field_int(a.at(1), "number"), ..Place::NOWHERE }
                } else {
                    Place::of(vm, a.at(1))
                };
                let Ok(playlist) = u32::try_from(place.playlist) else { return raise(Exc::InvalidPlayList, "no playlist") };
                if vm.playlist(playlist)?.is_none() {
                    return raise(Exc::InvalidPlayList, format!("{playlist:05}"));
                }
                vm.select_playlist(id, playlist, u32::try_from(place.item).ok(), u32::try_from(place.mark).ok(), place.streams())?;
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
            ("getCurrentSelection", "", current_selection),
            ("select", "([", |vm, a| {
                for locator in elements(vm, a.at(1))? {
                    select_component(vm, a.this(), locator)?;
                }
                Ok(Value::Nothing)
            }),
            ("select", "", |vm, a| select_component(vm, a.this(), a.at(1))),
            ("add", "", |vm, a| {
                let (id, number) = second_picture(vm, a)?;
                let stream = StreamKind::SecondaryVideo;
                if stream.chosen(vm.player.stream(stream)).is_some() {
                    return raise(Exc::InsufficientResources, "a second picture plays");
                }
                vm.select_component(id, stream, number).map(|_| Value::Nothing)
            }),
            ("remove", "", |vm, a| {
                // There is no second picture to stop.
                let (_, number) = second_picture(vm, a)?;
                if vm.player.stream(StreamKind::SecondaryVideo) as i32 == number { Ok(Value::Nothing) } else { raise(Exc::InvalidLocator, "not selected") }
            }),
            ("replace", "", |vm, a| {
                let (from, to) = (component(vm, a.this(), a.at(1))?, component(vm, a.this(), a.at(2))?);
                let in_force = from.stream.map_or(1, |stream| vm.player.stream(stream) as i32);
                if from.stream != to.stream || from.number != in_force {
                    return raise(Exc::InvalidLocator, "not selected");
                }
                select_component(vm, a.this(), a.at(2))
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
    ("javax/tv/service/navigation/StreamType", &[("<init>", "", set!("name")), ("toString", "", get!("name"))]),
    ("org/bluray/ti/CodingType", &[("<init>", "", set!("name")), ("toString", "", get!("name")), ("equals", "", value_equals), ("hashCode", "", value_hash)]),
];

/// A constant of a class of names.
fn named(vm: &mut Vm, class: &str, name: &str) -> Outcome {
    let name = vm.string(name)?;
    vm.make(class, &[("name", name)]).map(Value::Ref)
}

macro_rules! constants {
    ($class:literal: $($name:literal)*) => {
        &[$(($name, |vm, _| named(vm, $class, $name)),)*]
    };
}

pub(super) const STATICS: Statics = &[
    ("javax/media/Clock", &[("RESET", |vm, _| time(vm, UNBOUNDED))]),
    ("javax/media/Duration", &[("DURATION_UNBOUNDED", |vm, _| time(vm, UNBOUNDED)), ("DURATION_UNKNOWN", |vm, _| time(vm, UNKNOWN))]),
    (
        "org/bluray/ti/CodingType",
        constants!("org/bluray/ti/CodingType":
            "MPEG1_VIDEO" "MPEG2_VIDEO" "MPEG4_AVC_VIDEO" "SMPTE_VC1_VIDEO" "MPEG1_AUDIO" "MPEG2_AUDIO" "LPCM_AUDIO" "DOLBY_AC3_AUDIO"
            "DTS_AUDIO" "DOLBY_LOSSLESS_AUDIO" "DOLBY_DIGITAL_PLUS_AUDIO" "DTS_HD_AUDIO" "DTS_HD_AUDIO_EXCEPT_XLL" "DTS_HD_AUDIO_XLL"
            "DTS_HD_AUDIO_LBR" "PRESENTATION_GRAPHICS" "INTERACTIVE_GRAPHICS" "TEXT_SUBTITLE"),
    ),
    ("javax/tv/service/navigation/StreamType", constants!("javax/tv/service/navigation/StreamType": "VIDEO" "AUDIO" "SUBTITLES" "DATA" "SECTIONS" "UNKNOWN")),
    ("org/blurayx/s3d/ti/StereoscopicCodingType", constants!("org/blurayx/s3d/ti/StereoscopicCodingType": "MPEG4_MVC_VIDEO")),
];

#[cfg(test)]
mod tests {
    use super::{Address, Place};

    #[test]
    fn locators_are_read_and_written_alike() {
        let address = Address::parse("bd://3e.PLAYLIST:00123.ITEM:2.MARK:3").expect("a locator");
        let place = address.place;
        assert_eq!((place.title, place.playlist, place.item, place.mark), (62, 123, 2, 3));
        assert_eq!(address.text(), "bd://3e.PLAYLIST:00123.ITEM:00002.MARK:00003");
        let disc = "0123456789abcdef0123456789ABCDEF";
        for text in [
            &format!("bd://{disc}.1.PLAYLIST:00001.A1:2&V1:1&P:3"),
            &format!("bd://{disc}.PLAYLIST:00001"),
            "bd://ffff.PLAYLIST:00001.MARK:00004",
            "bd://JAR:00001/a/b.c",
            "bd://SOUND:1f",
            "bd://7",
        ] {
            assert_eq!(Address::parse(text).map(|address| address.text()).as_deref(), Some(text));
        }
        assert_eq!(Place::parse("bd://PLAYLIST:00020").map(|place| place.playlist), Some(20));
        assert_eq!(Place::parse("bd://1.PLAYLIST:00001&A1:2").map(|place| (place.playlist, place.audio)), Some((1, 2)));
        assert_eq!(Place::parse("bd://PLAYLIST:00001&A1:2"), None);
        assert_eq!(Place::parse("bd://1.PLAYLIST:00001.A1:2&MARK:3&P:4").map(|place| (place.mark, place.subtitle)), Some((3, 4)));
        assert_eq!(Place::parse("bd://1.PLAYLIST:00001.ITEM:1&A1:2").map(|place| (place.item, place.audio)), Some((1, 2)));
    }

    #[test]
    fn a_locator_with_a_part_not_known_or_out_of_range_is_none() {
        for text in [
            "http://example.invalid/",
            "bd:/1",
            "bd://",
            "bd://1.",
            "bd://zz.PLAYLIST:1",
            "bd://3e8",
            "bd://12345.PLAYLIST:1",
            "bd://1.PLAYLIST:99999999999",
            "bd://1.PLAYLIST:02000",
            "bd://1.PLAYLIST:00001.ITEM:999",
            "bd://1.PLAYLIST:00001.MARK:999",
            "bd://1.PLAYLIST:00001.A1:-1",
            "bd://1.PLAYLIST:00001.LATER:1",
            "bd://1.PLAYLIST:00001.text",
            "bd://1.ITEM:1",
            "bd://1.JAR:00001",
            "bd://1.SOUND:1",
            "bd://JAR:0001",
            "bd://SOUND:80",
            "bd://SOUND:zz",
        ] {
            assert_eq!(Place::parse(text), None, "{text}");
        }
    }
}
