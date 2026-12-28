//! The player disc code runs in: titles, applications, registers, playback
//! and the remote control.

pub(crate) mod app;
pub(crate) mod formats;
pub(crate) mod keys;
pub(crate) mod media;

use crate::draw::{Component, Surface};
use crate::error::BdjError;
use crate::record::{DiscSelected, EventKind, RunEnd, StreamChoice, StreamKind};
use crate::vm::flow::Outcome;
use crate::vm::heap::{Held, Payload};
use crate::vm::thread::{AppId, QueueKind, ThreadId, Work};
use crate::vm::value::{Ref, Value};
use crate::vm::{MS, Vm};
use app::{App, Pending};
use formats::{Index, JavaObject, PlayItem};
use keys::RemoteKey;
use media::{Media, NamedStreams};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

pub(crate) const PLAYER_REGISTERS: usize = 128;
pub(crate) const GENERAL_REGISTERS: usize = 4096;

const SUBTITLES_SHOWN: u32 = 1 << 31;

/// What a listener outside the media controls wants to hear.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Topic {
    /// Remote keys, before the drawing toolkit gets them.
    Keys,
    AppsDatabase,
    Service,
    Disc,
    AppState,
}

/// Which presses of a key a listener asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KeyWish {
    pub kind: i32,
    pub code: i32,
}

#[derive(Clone, Debug)]
pub(crate) struct Subscriber {
    pub app: AppId,
    pub topic: Topic,
    pub listener: Ref,
    pub keys: Vec<KeyWish>,
    pub exclusive: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct Player {
    pub index: Rc<Index>,
    pub title: u16,
    pub object: Rc<JavaObject>,
    pub apps: Vec<App>,
    registers: Vec<u32>,
    /// Whose choice the streams in the registers are.
    by_disc: DiscSelected,
    /// Grows to the highest register written.
    general: Vec<i32>,
    pub screen: Surface,
    pub media: Media,
    /// Objects applications share, by name.
    pub bindings: BTreeMap<String, (AppId, Ref)>,
    /// One entry per listener an application added.
    subscribers: Vec<Subscriber>,
    pub(in crate::player) pending: Option<Pending>,
    over: Option<RunEnd>,
    /// The application whose scene has the keys.
    pub focused: AppId,
}

impl Player {
    pub fn new(index: Index) -> Player {
        let mut registers = vec![0u32; PLAYER_REGISTERS];
        let mut set = |register: usize, value: u32| {
            if let Some(place) = registers.get_mut(register) {
                *place = value;
            }
        };
        for (register, value) in DEFAULTS {
            set(register, value);
        }
        for register in 48..=61 {
            set(register, u32::MAX);
        }
        if index.stereoscopic {
            set(21, 1);
            set(23, 0x0f);
            set(24, u32::MAX);
            set(31, 0x0013_0240);
        }
        if index.generation == 3 {
            set(25, u32::MAX);
            set(26, u32::MAX);
            set(27, u32::MAX);
            set(31, 0x0310);
        }
        Player {
            index: Rc::new(index),
            title: formats::FIRST_PLAY,
            object: Rc::default(),
            apps: Vec::new(),
            registers,
            by_disc: DiscSelected::default(),
            general: Vec::new(),
            screen: Surface::default(),
            media: Media::default(),
            bindings: BTreeMap::new(),
            subscribers: Vec::new(),
            pending: None,
            over: None,
            focused: AppId(0),
        }
    }

    pub fn trace(&self, visit: &mut Vec<Ref>) {
        for app in &self.apps {
            visit.extend([app.xlet, app.context, app.scene, app.focus]);
        }
        visit.extend(self.bindings.values().map(|(_, object)| *object));
        visit.extend(self.subscribers.iter().map(|subscriber| subscriber.listener));
        self.media.trace(visit);
    }

    /// Adds what all of it takes in memory. The screen is bounded apart, by
    /// `Limits::surface_items`.
    pub fn count(&self, held: &mut Held) {
        let bindings: usize = self.bindings.keys().map(|name| binding_bytes(name)).sum();
        let wishes: usize = self.subscribers.iter().map(|subscriber| subscriber.keys.capacity()).sum();
        let own = bindings
            + self.subscribers.capacity() * size_of::<Subscriber>()
            + wishes * size_of::<KeyWish>()
            + self.apps.capacity() * size_of::<App>()
            + (self.registers.capacity() + self.general.capacity()) * size_of::<u32>();
        held.own = held.own.saturating_add(own as u64);
        self.media.count(held);
    }

    pub fn is_over(&self) -> bool {
        self.over.is_some()
    }

    pub fn end(&self) -> Option<&RunEnd> {
        self.over.as_ref()
    }

    pub fn finish(&mut self, end: RunEnd) {
        self.over.get_or_insert(end);
    }

    /// Whether a title change waits for applications to end.
    pub fn is_changing(&self) -> bool {
        self.pending.is_some()
    }

    // ----- registers -----

    pub fn set_player_register(&mut self, register: usize, value: u32) {
        if let Some(place) = self.registers.get_mut(register) {
            *place = value;
        }
    }

    /// A player status register, `None` past the last one.
    pub fn player_register(&self, register: usize, now: u64) -> Option<u32> {
        if register == 8
            && let Some(time) = self.presentation_time(now)
        {
            return Some(time);
        }
        self.registers.get(register).copied()
    }

    /// The time inside the clip being played, in ticks of 45 kHz.
    fn presentation_time(&self, now: u64) -> Option<u32> {
        let player = self.media.get(self.media.holder?)?;
        let item = player.selected.as_ref()?.list.items.get(player.item?)?;
        let ticks = player.position(now).saturating_sub(item.start) / 100_000 * 9 / 2;
        Some(item.in_time.saturating_add(u32::try_from(ticks).unwrap_or(u32::MAX)))
    }

    pub fn general_register(&self, register: usize) -> Option<i32> {
        (register < GENERAL_REGISTERS).then(|| self.general.get(register).copied().unwrap_or(0))
    }

    /// False past the last register.
    pub fn set_general_register(&mut self, register: usize, value: i32) -> bool {
        if register >= GENERAL_REGISTERS {
            return false;
        }
        if self.general.len() <= register {
            self.general.resize(register + 1, 0);
        }
        if let Some(place) = self.general.get_mut(register) {
            *place = value;
        }
        true
    }

    fn register(&self, register: usize) -> u32 {
        self.registers.get(register).copied().unwrap_or(0)
    }

    /// Keeps the chosen streams where the item has them, and picks others by
    /// the language registers where it has not.
    fn choose_streams(&mut self, item: &PlayItem) {
        let pick = |languages: &[String], current: u32, wanted: u32| -> u32 {
            if current >= 1 && current as usize <= languages.len() {
                return current;
            }
            let wanted: String = wanted.to_be_bytes().iter().skip(1).map(|byte| char::from(*byte)).collect();
            languages.iter().position(|language| *language == wanted).map_or(1, |at| at as u32 + 1)
        };
        if !item.audio.is_empty() {
            let before = self.register(1);
            let audio = pick(&item.audio, before, self.register(16));
            self.by_disc.audio &= audio == before;
            self.set_player_register(1, audio);
        }
        if !item.subtitles.is_empty() {
            let before = self.register(2);
            let subtitle = pick(&item.subtitles, before & 0xfff, self.register(17));
            self.by_disc.subtitle &= subtitle == before & 0xfff;
            self.set_player_register(2, before & !0xfff | subtitle);
        }
    }

    /// Which of the streams in force the disc selected.
    pub fn by_disc(&self) -> DiscSelected {
        self.by_disc
    }

    /// The streams and the angle in force.
    pub fn choice(&self) -> StreamChoice {
        let chosen = |stream: StreamKind| stream.chosen(self.stream(stream));
        StreamChoice {
            audio: chosen(StreamKind::PrimaryAudio),
            subtitle: chosen(StreamKind::Subtitle),
            subtitles_shown: self.subtitles_shown(),
            secondary_audio: chosen(StreamKind::SecondaryAudio),
            secondary_video: chosen(StreamKind::SecondaryVideo),
            angle: self.register(3),
        }
    }

    /// Selects the streams a locator names, before the item is entered.
    /// Whether subtitles are shown stays as it is.
    fn select_named(&mut self, streams: NamedStreams) {
        for (stream, number) in [
            (StreamKind::PrimaryAudio, streams.audio),
            (StreamKind::Subtitle, streams.subtitle),
            (StreamKind::SecondaryVideo, streams.secondary_video),
            (StreamKind::SecondaryAudio, streams.secondary_audio),
        ] {
            if let Some(number) = number {
                self.select_stream(stream, number);
            }
        }
    }

    pub fn stream(&self, stream: StreamKind) -> u32 {
        match stream {
            StreamKind::PrimaryAudio => self.register(1),
            StreamKind::Subtitle => self.register(2) & 0xfff,
            StreamKind::SecondaryAudio => self.register(14) & 0xff,
            StreamKind::SecondaryVideo => self.register(14) >> 8 & 0xff,
        }
    }

    /// Selects a stream the disc names and tells whether it is shown or heard.
    fn select_stream(&mut self, stream: StreamKind, number: u32) -> bool {
        self.by_disc.set(stream, true);
        match stream {
            StreamKind::PrimaryAudio => {
                self.set_player_register(1, number);
                true
            }
            StreamKind::Subtitle => {
                self.set_player_register(2, self.register(2) & !0xfff | number & 0xfff);
                self.subtitles_shown()
            }
            StreamKind::SecondaryAudio => {
                self.set_player_register(14, self.register(14) & !0xff | number & 0xff);
                true
            }
            StreamKind::SecondaryVideo => {
                self.set_player_register(14, self.register(14) & !0xff00 | (number & 0xff) << 8);
                true
            }
        }
    }

    pub fn subtitles_shown(&self) -> bool {
        self.register(2) & SUBTITLES_SHOWN != 0
    }

    /// Turns subtitles on or off and returns the stream's number.
    fn show_subtitles(&mut self, shown: bool) -> u32 {
        let register = self.register(2);
        self.set_player_register(2, if shown { register | SUBTITLES_SHOWN } else { register & !SUBTITLES_SHOWN });
        register & 0xfff
    }

    // ----- listeners -----

    /// Adds a listener; one that is there already moves to the end.
    fn subscribe(&mut self, subscriber: Subscriber) {
        self.unsubscribe(subscriber.topic, subscriber.listener);
        self.subscribers.push(subscriber);
    }

    pub fn unsubscribe(&mut self, topic: Topic, listener: Ref) {
        self.subscribers.retain(|other| other.topic != topic || other.listener != listener);
    }

    fn listeners(&self, topic: Topic) -> Vec<Ref> {
        self.subscribers.iter().filter(|subscriber| subscriber.topic == topic).map(|subscriber| subscriber.listener).collect()
    }
}

/// What an object shared under a name takes besides the object.
pub(crate) fn binding_bytes(name: &str) -> usize {
    name.len() + size_of::<(String, AppId, Ref)>()
}

/// The registers a player starts with: English, all regions' common values,
/// high definition output and a full set of decoders.
const DEFAULTS: [(usize, u32); 23] = [
    (0, 1),
    (1, 0xff),
    (2, 0x0fff_0fff),
    (3, 1),
    (4, 0xffff),
    (5, 0xffff),
    (10, 0xffff),
    (12, 0xff),
    (13, 0xff),
    (14, 0xffff),
    (15, 0xaaaa),
    (16, 0x0065_6e67),
    (17, 0x0065_6e67),
    (18, 0x0065_6e67),
    (19, 0x7573),
    (20, 1),
    (29, 3),
    (30, 0x0001_ffff),
    (31, 0x0003_0200),
    (36, 0xffff),
    (37, 0xffff),
    (42, 0xffff),
    (44, 0xff),
];

pub(crate) const KEY_TYPED: i32 = 400;
pub(crate) const KEY_PRESSED: i32 = 401;
pub(crate) const KEY_RELEASED: i32 = 402;

/// How long a key is held down.
const KEY_HELD: u64 = 80 * MS;

const NO_CHARACTER: i32 = 0xffff;

impl Vm {
    /// Adds a listener of the player.
    pub fn subscribe(&mut self, subscriber: Subscriber) -> Outcome<()> {
        self.work(self.player.subscribers.len() / 8)?;
        self.grow(size_of::<Subscriber>() + subscriber.keys.capacity() * size_of::<KeyWish>())?;
        self.player.subscribe(subscriber);
        Ok(())
    }

    /// Sends due events, changes the title when one is asked for, and
    /// returns when the next thing happens.
    pub fn advance_player(&mut self) -> Result<Option<u64>, BdjError> {
        let title = self.advance_title().map_err(|flow| self.fail(flow))?;
        let media = self.advance_media().map_err(|flow| self.fail(flow))?;
        Ok(match (title, media) {
            (Some(title), Some(media)) => Some(title.min(media)),
            (title, media) => title.or(media),
        })
    }

    pub fn notify_topic(&mut self, topic: Topic, method: &'static str, descriptor: &'static str, event: Ref) -> Outcome<()> {
        for listener in self.player.listeners(topic) {
            self.notify_listener(listener, QueueKind::Callback, MS, method, descriptor, event)?;
        }
        Ok(())
    }

    /// Tells the listeners of the service context.
    pub fn notify_service(&mut self, class: &'static str) -> Outcome<()> {
        if self.player.listeners(Topic::Service).is_empty() {
            return Ok(());
        }
        let context = self.single("org/bluray/player/ServiceContext")?;
        let event = self.make(class, &[("source", context)])?;
        self.notify_topic(Topic::Service, "receiveServiceContextEvent", "(Ljavax/tv/service/selection/ServiceContextEvent;)V", event)
    }

    // ----- keys -----

    /// Presses and releases a key of the remote control.
    pub fn press(&mut self, key: RemoteKey) -> Outcome<()> {
        self.record.event(self.now, EventKind::KeyPressed { key });
        let Some(code) = key.code() else {
            self.request_title(0, true);
            return Ok(());
        };
        if key.interest().is_some_and(|bit| self.player.object.key_interest & bit == 0) {
            if key == RemoteKey::StillOff {
                self.player.media.release_still(self.now);
            }
            return Ok(());
        }
        for (kind, delay) in [(KEY_PRESSED, 0), (KEY_TYPED, 0), (KEY_RELEASED, KEY_HELD)] {
            self.send_key(kind, code, delay)?;
        }
        Ok(())
    }

    /// An exclusive listener gets a key alone. Otherwise the focused
    /// component gets it, and every listener that asked for it.
    fn send_key(&mut self, kind: i32, code: i32, delay: u64) -> Outcome<()> {
        let when = self.time_ms().saturating_add((delay / MS) as i64);
        let wish = KeyWish { kind, code };
        let wanting: Vec<(Ref, bool)> = self
            .player
            .subscribers
            .iter()
            .filter(|other| other.topic == Topic::Keys && other.keys.contains(&wish))
            .map(|other| (other.listener, other.exclusive))
            .collect();
        let alone = wanting.iter().find(|(_, exclusive)| *exclusive).copied();
        if alone.is_none()
            && let Some(target) = self.key_target()
        {
            // A typed key has a character and no code.
            let (event_code, character) = if kind == KEY_TYPED { (0, code) } else { (code, if code < 60 { code } else { NO_CHARACTER }) };
            let event = self.make(
                "java/awt/event/KeyEvent",
                &[
                    ("source", Value::Ref(target)),
                    ("id", Value::Int(kind)),
                    ("when", Value::Long(when)),
                    ("code", Value::Int(event_code)),
                    ("character", Value::Int(character)),
                ],
            )?;
            self.hand_out(target, event, delay)?;
        }
        let listeners: Vec<Ref> = match alone {
            Some((listener, _)) => vec![listener],
            None => wanting.into_iter().map(|(listener, _)| listener).collect(),
        };
        if listeners.is_empty() {
            return Ok(());
        }
        let source = self.single("org/dvb/event/EventManager")?;
        let event = self.make(
            "org/dvb/event/UserEvent",
            &[
                ("source", source),
                ("family", Value::Int(1)),
                ("kind", Value::Int(kind)),
                ("code", Value::Int(code)),
                ("character", Value::Int(if code < 60 { code } else { NO_CHARACTER })),
                ("when", Value::Long(when)),
            ],
        )?;
        for listener in listeners {
            self.notify_listener(listener, QueueKind::UserEvent, delay, "userEventReceived", "(Lorg/dvb/event/UserEvent;)V", event)?;
        }
        Ok(())
    }

    pub fn component(&self, r: Ref) -> Outcome<&Component> {
        match self.payload(r)? {
            Payload::Component(component) => Ok(component),
            _ => crate::vm::flow::raise(crate::vm::flow::Exc::ClassCast, "not a component"),
        }
    }

    pub fn component_mut(&mut self, r: Ref) -> Outcome<&mut Component> {
        match self.payload_mut(r)? {
            Payload::Component(component) => Ok(component),
            _ => crate::vm::flow::raise(crate::vm::flow::Exc::ClassCast, "not a component"),
        }
    }

    /// The component that gets the keys: the one focused, or else the first
    /// one in a scene that takes keys.
    fn key_target(&mut self) -> Option<Ref> {
        let mut apps: Vec<&App> = self.player.apps.iter().filter(|app| !app.scene.is_null()).collect();
        apps.sort_by_key(|app| app.id != self.player.focused);
        let places: Vec<(Ref, Ref)> = apps.iter().map(|app| (app.focus, app.scene)).collect();
        for (focus, _) in &places {
            if self.takes_keys(*focus) {
                return Some(*focus);
            }
        }
        for (_, scene) in places {
            let mut waiting = std::collections::VecDeque::from([scene]);
            // A component is in one container, but disc code may still make
            // a ring; the count ends it.
            let mut budget = 10_000;
            while let Some(r) = waiting.pop_front() {
                if self.takes_keys(r) {
                    return Some(r);
                }
                budget -= 1;
                if budget == 0 {
                    break;
                }
                if let Ok(component) = self.component(r) {
                    waiting.extend(&component.children);
                }
            }
        }
        None
    }

    /// Queues the `paint` of a component and of what it holds.
    pub fn repaint(&mut self, r: Ref) -> Outcome<()> {
        let mut waiting = vec![r];
        let mut budget = 10_000;
        // Disc code can put a component into itself, or into two others.
        let mut seen: BTreeSet<Ref> = BTreeSet::new();
        let mut queues: BTreeMap<ThreadId, BTreeMap<Ref, Value>> = BTreeMap::new();
        while let Some(r) = waiting.pop() {
            self.work(1)?;
            if !seen.insert(r) {
                continue;
            }
            budget -= 1;
            if budget == 0 {
                break;
            }
            let Ok(component) = self.component(r) else { continue };
            if !component.visible {
                continue;
            }
            waiting.extend(component.children.iter().rev());
            let children = component.children.len();
            self.work(children / 4)?;
            if self.disc_method(r, "paint", "(Ljava/awt/Graphics;)V")?.is_none() {
                continue;
            }
            let app = self.app_of(r);
            let id = self.queue(app, QueueKind::Awt)?;
            if !queues.contains_key(&id) {
                let mut paints = BTreeMap::new();
                let mut jobs = 0;
                if let Some(thread) = self.thread_mut(id) {
                    jobs = thread.jobs.len();
                    for job in &thread.jobs {
                        if let Work::Call { receiver, name: "paint", arguments, .. } = &job.work
                            && let Some(pen) = arguments.first()
                        {
                            paints.entry(*receiver).or_insert(*pen);
                        }
                    }
                }
                self.work(jobs / 4)?;
                queues.insert(id, paints);
            }
            if let Some(Value::Ref(pen)) = queues.get(&id).and_then(|paints| paints.get(&r)).copied() {
                // It may have moved since.
                self.renew_pen(pen, r)?;
                continue;
            }
            let pen = self.component_pen(r)?;
            self.post(
                app,
                QueueKind::Awt,
                0,
                Work::Call { receiver: r, name: "paint", descriptor: "(Ljava/awt/Graphics;)V", arguments: vec![Value::Ref(pen)] },
            )?;
        }
        Ok(())
    }
}
