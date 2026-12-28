//! Playback: the media players disc code makes, their playlists and the
//! events they send. Nothing is decoded; a playlist passes on the virtual
//! clock.

use super::formats::{PlayList, PlayListFault, Still};
use crate::error::{BdjError, DiscFileKind};
use crate::limits::LimitKind;
use crate::record::{EventKind, PlayListSelection, StreamKind};
use crate::vm::flow::{Exc, Flow, Outcome, raise};
use crate::vm::heap::{Held, Payload};
use crate::vm::thread::{AppId, QueueKind};
use crate::vm::value::{Ref, Value};
use crate::vm::{MS, Vm};
use std::collections::BTreeMap;
use std::rc::Rc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PlayerId(pub u32);

/// The controls of a playlist player, each its own object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ControlRole {
    PlayListChange,
    Playback,
    PrimaryAudio,
    Subtitling,
    Angle,
    PrimaryGain,
    MaskTable,
    Panning,
    VideoSize,
    MediaSelect,
    Overlay,
    SecondaryAudio,
    SecondaryGain,
    AlignedSubtitle,
    OffsetSequence,
}

impl ControlRole {
    pub const ALL: [ControlRole; 15] = [
        ControlRole::PlayListChange,
        ControlRole::Playback,
        ControlRole::PrimaryAudio,
        ControlRole::Subtitling,
        ControlRole::Angle,
        ControlRole::PrimaryGain,
        ControlRole::MaskTable,
        ControlRole::Panning,
        ControlRole::VideoSize,
        ControlRole::MediaSelect,
        ControlRole::Overlay,
        ControlRole::SecondaryAudio,
        ControlRole::SecondaryGain,
        ControlRole::AlignedSubtitle,
        ControlRole::OffsetSequence,
    ];

    pub fn class(self) -> &'static str {
        match self {
            ControlRole::PlayListChange => "org/bluray/player/PlayListChange",
            ControlRole::Playback => "org/bluray/player/Playback",
            ControlRole::PrimaryAudio => "org/bluray/player/PrimaryAudio",
            ControlRole::Subtitling => "org/bluray/player/Subtitling",
            ControlRole::Angle => "org/bluray/player/Angle",
            ControlRole::PrimaryGain => "org/bluray/player/PrimaryGain",
            ControlRole::MaskTable => "org/bluray/player/MaskTable",
            ControlRole::Panning => "org/bluray/player/Panning",
            ControlRole::VideoSize => "org/bluray/player/VideoSize",
            ControlRole::MediaSelect => "org/bluray/player/MediaSelect",
            ControlRole::Overlay => "org/bluray/player/Overlay",
            ControlRole::SecondaryAudio => "org/bluray/player/SecondaryAudio",
            ControlRole::SecondaryGain => "org/bluray/player/SecondaryGain",
            ControlRole::AlignedSubtitle => "org/bluray/player/AlignedSubtitle",
            ControlRole::OffsetSequence => "org/bluray/player/OffsetSequence",
        }
    }
}

/// What a listener added to a control wants to hear.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Watch {
    Playback,
    MediaSelect,
    MaskTable,
    Angle,
    Subtitle,
    OffsetSequence,
}

/// What a control tells its listeners.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Signal {
    Mark(i32),
    PlayItem(i32),
    StreamsSelected,
    StreamsRefused,
    MaskTable,
    Angle(i32),
    SubtitleAvailable(bool),
    SubtitleShown(bool),
    OffsetSequence(i32),
}

/// How a signal reaches a listener.
struct Delivery {
    watch: Watch,
    role: ControlRole,
    method: &'static str,
    descriptor: &'static str,
    event: &'static str,
    number: Option<i32>,
}

impl Signal {
    fn delivery(self) -> Delivery {
        let (watch, role, method, descriptor, event, number) = match self {
            Signal::Mark(mark) => (
                Watch::Playback,
                ControlRole::Playback,
                "markReached",
                "(Lorg/bluray/media/PlaybackMarkEvent;)V",
                "org/bluray/media/PlaybackMarkEvent",
                Some(mark),
            ),
            Signal::PlayItem(item) => (
                Watch::Playback,
                ControlRole::Playback,
                "playItemReached",
                "(Lorg/bluray/media/PlaybackPlayItemEvent;)V",
                "org/bluray/media/PlaybackPlayItemEvent",
                Some(item),
            ),
            Signal::StreamsSelected => (
                Watch::MediaSelect,
                ControlRole::MediaSelect,
                "selectionComplete",
                "(Ljavax/tv/media/MediaSelectEvent;)V",
                "javax/tv/media/MediaSelectSucceededEvent",
                None,
            ),
            Signal::StreamsRefused => (
                Watch::MediaSelect,
                ControlRole::MediaSelect,
                "selectionComplete",
                "(Ljavax/tv/media/MediaSelectEvent;)V",
                "javax/tv/media/MediaSelectFailedEvent",
                None,
            ),
            Signal::MaskTable => (
                Watch::MaskTable,
                ControlRole::MaskTable,
                "receiveUOMaskTableChangedEvent",
                "(Lorg/bluray/media/UOMaskTableChangedEvent;)V",
                "org/bluray/media/UOMaskTableChangedEvent",
                None,
            ),
            Signal::Angle(angle) => {
                (Watch::Angle, ControlRole::Angle, "angleChanged", "(Lorg/bluray/media/AngleChangeEvent;)V", "org/bluray/media/AngleChangeEvent", Some(angle))
            }
            Signal::SubtitleAvailable(available) => {
                let event = if available { "org/dvb/media/SubtitleAvailableEvent" } else { "org/dvb/media/SubtitleNotAvailableEvent" };
                (Watch::Subtitle, ControlRole::Subtitling, "subtitleStatusChanged", "(Ljava/util/EventObject;)V", event, None)
            }
            Signal::SubtitleShown(shown) => {
                let event = if shown { "org/dvb/media/SubtitleSelectedEvent" } else { "org/dvb/media/SubtitleNotSelectedEvent" };
                (Watch::Subtitle, ControlRole::Subtitling, "subtitleStatusChanged", "(Ljava/util/EventObject;)V", event, None)
            }
            Signal::OffsetSequence(sequence) => (
                Watch::OffsetSequence,
                ControlRole::OffsetSequence,
                "receiveOffsetSequenceChangeEvent",
                "(Lorg/blurayx/s3d/media/GraphicsOffsetSequenceChangeEvent;)V",
                "org/blurayx/s3d/media/GraphicsOffsetSequenceChangeEvent",
                Some(sequence),
            ),
        };
        Delivery { watch, role, method, descriptor, event, number }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum PlayState {
    #[default]
    Unrealized,
    Realized,
    Prefetched,
    Started,
}

impl PlayState {
    pub fn code(self) -> i32 {
        match self {
            PlayState::Unrealized => 100,
            PlayState::Realized => 300,
            PlayState::Prefetched => 500,
            PlayState::Started => 600,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Selected {
    pub number: u32,
    pub list: Rc<PlayList>,
    pub play_item: Option<u32>,
    pub mark: Option<u32>,
    pub streams: NamedStreams,
}

/// The streams a locator names, by number; `None` leaves a choice as it is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct NamedStreams {
    pub audio: Option<u32>,
    pub subtitle: Option<u32>,
    pub secondary_audio: Option<u32>,
    pub secondary_video: Option<u32>,
}

/// The still picture at the end of an item.
#[derive(Clone, Copy, Debug)]
struct Hold {
    item: usize,
    /// `None` until a key or a seek ends it.
    until: Option<u64>,
}

#[derive(Clone, Debug)]
pub(crate) struct MediaPlayer {
    pub object: Ref,
    pub app: AppId,
    /// A playlist player; the other kind plays short sounds.
    pub plays_lists: bool,
    pub state: PlayState,
    pub closed: bool,
    pub selected: Option<Selected>,
    announced: bool,
    base: u64,
    since: u64,
    pub rate: f32,
    pub stop_at: Option<u64>,
    pub item: Option<usize>,
    passed: u64,
    hold: Option<Hold>,
    released: Option<usize>,
    controls: Vec<(ControlRole, Ref)>,
    pub listeners: Vec<Ref>,
    pub watchers: Vec<(Watch, Ref)>,
    pub muted: bool,
    pub level: f32,
}

/// What a playlist takes in the list of those read.
const LIST_ENTRY: usize = 32;

/// How long a sound effect plays.
const SOUND: u64 = 500 * MS;

impl MediaPlayer {
    pub fn duration(&self) -> u64 {
        match &self.selected {
            Some(selected) => selected.list.duration,
            None if self.plays_lists => 0,
            None => SOUND,
        }
    }

    pub fn position(&self, now: u64) -> u64 {
        if self.state != PlayState::Started || self.hold.is_some() || self.rate == 0.0 {
            return self.base;
        }
        let away = now.saturating_sub(self.since);
        if self.rate == 1.0 {
            return self.base.saturating_add(away).min(self.duration());
        }
        let moved = (away as f64 * f64::from(self.rate.abs())) as u64;
        if self.rate < 0.0 { self.base.saturating_sub(moved) } else { self.base.saturating_add(moved).min(self.duration()) }
    }

    /// When the clock shows a position further on.
    fn time_of(&self, position: u64) -> u64 {
        let away = position.saturating_sub(self.base);
        let away = if self.rate == 1.0 { away } else { (away as f64 / f64::from(self.rate)).ceil() as u64 };
        self.since.saturating_add(away)
    }

    /// The next position something happens at.
    fn next_point(&self) -> Option<u64> {
        let end = self.duration();
        let mut next = end;
        if let Some(selected) = &self.selected {
            if let Some(item) = self.item.and_then(|item| selected.list.items.get(item + 1)) {
                next = next.min(item.start);
            }
            for mark in &selected.list.marks {
                if mark.at > self.passed {
                    next = next.min(mark.at);
                }
            }
        }
        if let Some(stop) = self.stop_at
            && stop > self.passed
        {
            next = next.min(stop);
        }
        Some(next)
    }

    fn rest(&mut self, position: u64, now: u64) {
        self.base = position;
        self.since = now;
    }
}

/// Every player made in a run. The list grows with each one disc code asks
/// for; a closed one keeps its place, as its object may still be asked. All
/// of it is counted with the heap.
#[derive(Clone, Debug, Default)]
pub(crate) struct Media {
    players: Vec<MediaPlayer>,
    /// The players whose clock runs.
    active: Vec<PlayerId>,
    /// The player that shows its playlist.
    pub holder: Option<PlayerId>,
    /// The player the title's service context hands out.
    service: Option<PlayerId>,
    /// Parsed playlists, bounded by the files of the disc.
    lists: BTreeMap<u32, Option<Rc<PlayList>>>,
}

/// What is playing, for the menu walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Playing {
    pub playlist: u32,
    pub duration: u64,
    pub position: u64,
    /// Shows a still picture that only a key ends.
    pub held: bool,
}

impl Media {
    pub fn get(&self, id: PlayerId) -> Option<&MediaPlayer> {
        self.players.get(id.0 as usize)
    }

    pub fn get_mut(&mut self, id: PlayerId) -> Option<&mut MediaPlayer> {
        self.players.get_mut(id.0 as usize)
    }

    /// Adds what the players and playlists take in memory.
    pub fn count(&self, held: &mut Held) {
        let mut own = self.players.capacity() * size_of::<MediaPlayer>() + self.lists.len() * LIST_ENTRY;
        for player in &self.players {
            own += player.controls.capacity() * size_of::<(ControlRole, Ref)>();
            own += player.listeners.capacity() * size_of::<Ref>();
            own += player.watchers.capacity() * size_of::<(Watch, Ref)>();
        }
        held.own = held.own.saturating_add(own as u64);
        for list in self.lists.values().flatten() {
            held.shared = held.shared.saturating_add(list.bytes());
        }
    }

    pub fn trace(&self, visit: &mut Vec<Ref>) {
        for player in self.players.iter().filter(|player| !player.closed) {
            visit.push(player.object);
            visit.extend(&player.listeners);
            visit.extend(player.watchers.iter().map(|(_, listener)| *listener));
            visit.extend(player.controls.iter().map(|(_, control)| *control));
        }
    }

    pub fn playing(&self, now: u64) -> Option<Playing> {
        let player = self.get(self.holder?)?;
        let selected = player.selected.as_ref()?;
        (player.state == PlayState::Started).then(|| Playing {
            playlist: selected.number,
            duration: selected.list.duration,
            position: player.position(now),
            held: player.hold.is_some_and(|hold| hold.until.is_none()),
        })
    }

    /// Ends the still picture shown, as the player's own key does.
    pub fn release_still(&mut self, now: u64) {
        if let Some(player) = self.holder.and_then(|id| self.get_mut(id))
            && let Some(hold) = &mut player.hold
        {
            hold.until = Some(now);
        }
    }

    /// Moves playback to shortly before the next thing that happens in the
    /// playlist, so that a wait costs little. False when it is near already.
    pub fn hurry(&mut self, now: u64) -> bool {
        const NEAR: u64 = 2_000 * MS;
        let Some(player) = self.holder.and_then(|id| self.get_mut(id)) else { return false };
        if player.state != PlayState::Started || player.hold.is_some() || player.rate != 1.0 {
            return false;
        }
        let Some(next) = player.next_point() else { return false };
        let position = player.position(now);
        if next.saturating_sub(position) <= NEAR {
            return false;
        }
        player.rest(next - NEAR, now);
        player.passed = player.passed.max(next - NEAR);
        true
    }
}

const CONTROLLER_EVENT: &str = "(Ljavax/media/ControllerEvent;)V";

impl Vm {
    /// The parsed playlist of a number, `None` when the disc has none.
    pub fn playlist(&mut self, number: u32) -> Outcome<Option<Rc<PlayList>>> {
        if let Some(list) = self.player.media.lists.get(&number) {
            return Ok(list.clone());
        }
        // No file has a longer number, so there is nothing to remember.
        if number > 99_999 {
            return Ok(None);
        }
        let mut found = None;
        for directory in ["BDMV/PLAYLIST", "BDMV/BACKUP/PLAYLIST"] {
            let path = format!("{directory}/{number:05}.mpls");
            let Some(data) = self.read_disc(&path)? else { continue };
            self.charge(data.len());
            let room = self.limits.heap_bytes.saturating_sub(self.heap.bytes());
            let list = PlayList::parse(&data, room).map_err(|fault| match fault {
                PlayListFault::File(fault) => Flow::from(BdjError::MalformedFile { file: DiscFileKind::PlayList, path, fault }),
                PlayListFault::TooLarge => LimitKind::HeapBytes.into(),
            })?;
            self.heap.grow_shared(list.bytes(), &self.limits)?;
            found = Some(Rc::new(list));
            break;
        }
        self.grow(LIST_ENTRY)?;
        self.player.media.lists.insert(number, found.clone());
        Ok(found)
    }

    pub fn create_player(&mut self, app: AppId, plays_lists: bool) -> Outcome<PlayerId> {
        self.charge(10_000);
        let id = PlayerId(self.player.media.players.len() as u32);
        let class = if plays_lists { "org/bluray/player/PlayListPlayer" } else { "org/bluray/player/SoundPlayer" };
        self.grow(size_of::<MediaPlayer>())?;
        let object = self.make_with(class, Payload::Player(id))?;
        self.player.media.players.push(MediaPlayer {
            object,
            app,
            plays_lists,
            state: PlayState::Unrealized,
            closed: false,
            selected: None,
            announced: false,
            base: 0,
            since: 0,
            rate: 1.0,
            stop_at: None,
            item: None,
            passed: 0,
            hold: None,
            released: None,
            controls: Vec::new(),
            listeners: Vec::new(),
            watchers: Vec::new(),
            muted: false,
            level: 1.0,
        });
        Ok(id)
    }

    /// The player the service context shows: the one playing, or the
    /// title's own.
    pub fn service_player(&mut self) -> Outcome<PlayerId> {
        if let Some(id) = self.player.media.holder
            && self.player.media.get(id).is_some_and(|player| player.plays_lists && !player.closed)
        {
            return Ok(id);
        }
        if let Some(id) = self.player.media.service
            && self.player.media.get(id).is_some_and(|player| !player.closed)
        {
            return Ok(id);
        }
        let id = self.create_player(AppId(0), true)?;
        self.player.media.service = Some(id);
        Ok(id)
    }

    /// The player behind a player or control object.
    pub fn player_of(&self, object: Ref) -> Outcome<PlayerId> {
        match self.payload(object)? {
            Payload::Player(id) => Ok(*id),
            Payload::Control { player, .. } => Ok(*player),
            _ => raise(Exc::IllegalState, "not a player"),
        }
    }

    pub fn media_player(&mut self, id: PlayerId) -> Outcome<&mut MediaPlayer> {
        self.player.media.get_mut(id).ok_or_else(|| crate::vm::flow::Flow::Raise(Exc::IllegalState, String::new()))
    }

    pub fn control(&mut self, id: PlayerId, role: ControlRole) -> Outcome<Ref> {
        if let Some((_, control)) = self.media_player(id)?.controls.iter().find(|(other, _)| *other == role) {
            return Ok(*control);
        }
        let control = self.make_with(role.class(), Payload::Control { player: id, role })?;
        self.media_player(id)?.controls.push((role, control));
        Ok(control)
    }

    // ----- events -----

    fn controller_event(&mut self, id: PlayerId, class: &str, fields: &[(&str, Value)]) -> Outcome<()> {
        let player = self.media_player(id)?;
        let (listeners, source) = (player.listeners.clone(), player.object);
        if listeners.is_empty() {
            return Ok(());
        }
        let event = self.make(class, fields)?;
        self.set_field(event, "source", Value::Ref(source));
        for listener in listeners {
            self.notify_listener(listener, QueueKind::Media, MS, "controllerUpdate", CONTROLLER_EVENT, event)?;
        }
        Ok(())
    }

    fn signal(&mut self, id: PlayerId, signal: Signal) -> Outcome<()> {
        let delivery = signal.delivery();
        let player = self.media_player(id)?;
        let listeners: Vec<Ref> = player.watchers.iter().filter(|(watch, _)| *watch == delivery.watch).map(|(_, listener)| *listener).collect();
        if listeners.is_empty() {
            return Ok(());
        }
        let source = self.control(id, delivery.role)?;
        let event = self.make(delivery.event, &[("source", Value::Ref(source))])?;
        if let Some(number) = delivery.number {
            self.set_field(event, "n", Value::Int(number));
        }
        for listener in listeners {
            self.notify_listener(listener, QueueKind::Media, MS, delivery.method, delivery.descriptor, event)?;
        }
        Ok(())
    }

    // ----- selection -----

    /// Opens a playlist on a player, at a mark or play item if one is given.
    pub fn select_playlist(&mut self, id: PlayerId, number: u32, play_item: Option<u32>, mark: Option<u32>, streams: NamedStreams) -> Outcome<()> {
        if self.media_player(id)?.state == PlayState::Started {
            return raise(Exc::ClockStarted, "");
        }
        let Some(list) = self.playlist(number)? else { return raise(Exc::IllegalArgument, format!("playlist {number}")) };
        let at_item = match play_item {
            Some(item) => match list.items.get(item as usize) {
                Some(item) => item.start,
                None => return raise(Exc::IllegalArgument, "play item"),
            },
            None => 0,
        };
        let at = match mark {
            Some(mark) => match list.marks.get(mark as usize) {
                Some(mark) => mark.at,
                None => return raise(Exc::IllegalArgument, "mark"),
            },
            None => at_item,
        };
        let player = self.media_player(id)?;
        player.selected = Some(Selected { number, list, play_item, mark, streams });
        player.announced = false;
        player.base = at;
        player.passed = at;
        player.item = None;
        player.hold = None;
        player.released = None;
        player.stop_at = None;
        let is_prefetched = player.state == PlayState::Prefetched;
        if is_prefetched {
            self.player.select_named(streams);
        }
        Ok(())
    }

    fn deactivate(&mut self, id: PlayerId) {
        let media = &mut self.player.media;
        media.active.retain(|other| *other != id);
        if media.holder == Some(id) {
            media.holder = None;
        }
    }

    /// Brings a player up to a state below started.
    pub fn prepare(&mut self, id: PlayerId, wanted: PlayState) -> Outcome<()> {
        let state = self.media_player(id)?.state;
        for (step, event) in [(PlayState::Realized, "javax/media/RealizeCompleteEvent"), (PlayState::Prefetched, "javax/media/PrefetchCompleteEvent")] {
            if state < step && step <= wanted {
                let player = self.media_player(id)?;
                player.state = step;
                let streams = player.selected.as_ref().map(|selected| selected.streams).unwrap_or_default();
                if step == PlayState::Prefetched {
                    self.player.select_named(streams);
                }
                self.controller_event(id, "javax/media/TransitionEvent", &[])?;
                self.controller_event(id, event, &[])?;
            }
        }
        if state >= wanted {
            let event = if wanted == PlayState::Realized { "javax/media/RealizeCompleteEvent" } else { "javax/media/PrefetchCompleteEvent" };
            self.controller_event(id, event, &[])?;
        }
        Ok(())
    }

    pub fn start_media(&mut self, id: PlayerId) -> Outcome<()> {
        let player = self.media_player(id)?;
        if player.closed {
            return raise(Exc::IllegalState, "closed");
        }
        if player.state == PlayState::Started {
            return self.controller_event(id, "javax/media/StartEvent", &[]);
        }
        if player.plays_lists && player.selected.is_none() {
            return self.controller_event(id, "javax/media/ConnectionErrorEvent", &[]);
        }
        if player.base >= player.duration() {
            player.base = 0;
            player.passed = 0;
            player.item = None;
            player.announced = false;
        }
        player.released = None;
        if player.plays_lists
            && let Some(holder) = self.player.media.holder
            && holder != id
        {
            self.stop_media(holder)?;
        }
        if self.media_player(id)?.state < PlayState::Prefetched {
            self.prepare(id, PlayState::Prefetched)?;
        }
        let now = self.now;
        let player = self.media_player(id)?;
        player.state = PlayState::Started;
        player.since = now;
        let plays_lists = player.plays_lists;
        let announced = std::mem::replace(&mut player.announced, true);
        let selected = player.selected.as_ref().map(|selected| (selected.number, selected.play_item, selected.mark));
        self.player.media.active.push(id);
        self.controller_event(id, "javax/media/StartEvent", &[])?;
        if plays_lists {
            self.player.media.holder = Some(id);
            if let Some((playlist, ..)) = selected {
                self.player.set_player_register(6, playlist);
            }
            self.controller_event(id, "org/davic/media/MediaPresentedEvent", &[])?;
            // Entering the item settles which streams play.
            self.settle_item(id)?;
            if let Some((playlist, play_item, mark)) = selected
                && !announced
            {
                let (choice, by_disc) = (self.player.choice(), self.player.by_disc());
                self.record.event(now, EventKind::PlayListSelected(PlayListSelection { playlist, play_item, mark, choice, by_disc }));
            }
        }
        Ok(())
    }

    /// Enters the item the position is in, if it is not the current one.
    fn settle_item(&mut self, id: PlayerId) -> Outcome<()> {
        let now = self.now;
        let player = self.media_player(id)?;
        let at = player.position(now);
        let Some(item) = player.selected.as_ref().map(|selected| selected.list.item_at(at)) else { return Ok(()) };
        if player.item == Some(item) { Ok(()) } else { self.enter_item(id, item) }
    }

    fn enter_item(&mut self, id: PlayerId, item: usize) -> Outcome<()> {
        let player = self.media_player(id)?;
        player.item = Some(item);
        player.released = None;
        let Some(list) = player.selected.as_ref().map(|selected| selected.list.clone()) else { return Ok(()) };
        self.player.set_player_register(7, item as u32);
        if let Some(play_item) = list.items.get(item) {
            self.player.choose_streams(play_item);
        }
        self.update_chapter(id)?;
        self.signal(id, Signal::PlayItem(item as i32))?;
        self.signal(id, Signal::MaskTable)?;
        self.signal(id, Signal::StreamsSelected)?;
        let subtitles = list.items.get(item).is_some_and(|item| !item.subtitles.is_empty());
        self.signal(id, Signal::SubtitleAvailable(subtitles))?;
        self.notify_service("javax/tv/service/selection/PresentationChangedEvent")
    }

    /// Keeps the chapter register of a title that is not a menu.
    fn update_chapter(&mut self, id: PlayerId) -> Outcome<()> {
        let now = self.now;
        let player = self.media_player(id)?;
        let at = player.position(now).max(player.passed);
        let chapter = player.selected.as_ref().map(|selected| selected.list.marks.iter().filter(|mark| mark.is_entry && mark.at <= at).count()).unwrap_or(0);
        if !self.player.index.is_interactive(self.player.title) {
            self.player.set_player_register(5, chapter.max(1) as u32);
        }
        Ok(())
    }

    pub fn stop_media(&mut self, id: PlayerId) -> Outcome<()> {
        let now = self.now;
        let player = self.media_player(id)?;
        if player.state == PlayState::Started {
            let position = player.position(now);
            player.rest(position, now);
            player.hold = None;
            player.state = PlayState::Prefetched;
            self.deactivate(id);
        }
        self.controller_event(id, "javax/media/StopByRequestEvent", &[])
    }

    pub fn deallocate_media(&mut self, id: PlayerId) -> Outcome<()> {
        let player = self.media_player(id)?;
        if player.state == PlayState::Started {
            return raise(Exc::ClockStarted, "");
        }
        player.state = player.state.min(PlayState::Realized);
        self.controller_event(id, "javax/media/DeallocateEvent", &[])
    }

    pub fn close_media(&mut self, id: PlayerId) -> Outcome<()> {
        if self.media_player(id)?.closed {
            return Ok(());
        }
        self.stop_media(id)?;
        self.deallocate_media(id)?;
        self.controller_event(id, "javax/media/ControllerClosedEvent", &[])?;
        self.discard_media(id);
        Ok(())
    }

    fn discard_media(&mut self, id: PlayerId) {
        self.deactivate(id);
        if let Some(player) = self.player.media.get_mut(id) {
            player.closed = true;
            player.state = PlayState::Unrealized;
            player.selected = None;
            player.controls = Vec::new();
            player.listeners = Vec::new();
            player.watchers = Vec::new();
        }
    }

    /// Ends the players of an application that is gone.
    pub fn drop_media(&mut self, app: AppId) {
        let ids: Vec<PlayerId> =
            (0u32..).zip(&self.player.media.players).filter(|(_, player)| player.app == app && !player.closed).map(|(index, _)| PlayerId(index)).collect();
        for id in ids {
            self.discard_media(id);
        }
        if app == AppId(0) {
            self.player.media.service = None;
        }
    }

    pub fn seek(&mut self, id: PlayerId, position: u64) -> Outcome<()> {
        let now = self.now;
        let player = self.media_player(id)?;
        let position = position.min(player.duration());
        player.hold = None;
        player.released = None;
        player.rest(position, now);
        player.passed = position;
        if player.state == PlayState::Started {
            self.settle_item(id)?;
        } else {
            player.item = None;
        }
        self.update_chapter(id)?;
        self.controller_event(id, "org/davic/media/MediaTimePositionChangedEvent", &[])
    }

    /// Changes the speed and returns the one in effect.
    pub fn set_media_rate(&mut self, id: PlayerId, rate: f32) -> Outcome<f32> {
        let now = self.now;
        let player = self.media_player(id)?;
        let rate = if rate.is_finite() { rate.clamp(-256.0, 256.0) } else { 1.0 };
        if player.rate != rate {
            let position = player.position(now);
            player.rest(position, now);
            player.rate = rate;
            self.controller_event(id, "javax/media/RateChangeEvent", &[("rate", Value::Float(rate))])?;
        }
        Ok(rate)
    }

    pub fn set_stop_time(&mut self, id: PlayerId, position: Option<u64>) -> Outcome<()> {
        let player = self.media_player(id)?;
        if player.stop_at != position {
            player.stop_at = position;
            self.controller_event(id, "javax/media/StopTimeChangeEvent", &[])?;
        }
        Ok(())
    }

    pub fn skip_to_mark(&mut self, id: PlayerId, mark: i32) -> Outcome<()> {
        let player = self.media_player(id)?;
        let found = player.selected.as_ref().and_then(|selected| selected.list.marks.get(usize::try_from(mark).ok()?));
        match found.map(|mark| mark.at) {
            Some(at) => self.seek(id, at),
            None => raise(Exc::IllegalArgument, format!("mark {mark}")),
        }
    }

    pub fn skip_to_item(&mut self, id: PlayerId, item: i32) -> Outcome<()> {
        let player = self.media_player(id)?;
        let found = player.selected.as_ref().and_then(|selected| selected.list.items.get(usize::try_from(item).ok()?));
        match found.map(|item| item.start) {
            Some(at) => self.seek(id, at),
            None => raise(Exc::IllegalArgument, format!("play item {item}")),
        }
    }

    /// Goes to the next or previous mark of a kind. False when there is none.
    pub fn skip_marks(&mut self, id: PlayerId, entry: bool, forward: bool) -> Outcome<bool> {
        let now = self.now;
        let player = self.media_player(id)?;
        let position = player.position(now);
        let marks = player.selected.as_ref().map(|selected| selected.list.marks.as_slice()).unwrap_or_default();
        let mut wanted = marks.iter().filter(|mark| mark.is_entry == entry).map(|mark| mark.at);
        // Going back from just after a mark means the one before it.
        let found = if forward { wanted.find(|at| *at > position) } else { wanted.filter(|at| at.saturating_add(1_000 * MS) < position).last() };
        match found {
            Some(at) => self.seek(id, at).map(|()| true),
            None => Ok(false),
        }
    }

    pub fn select_stream(&mut self, id: PlayerId, stream: StreamKind, number: i32) -> Outcome<()> {
        let player = self.media_player(id)?;
        let item = player.selected.as_ref().and_then(|selected| selected.list.items.get(player.item.unwrap_or(0)));
        let count = item.map(|item| match stream {
            StreamKind::PrimaryAudio => item.audio.len(),
            StreamKind::Subtitle => item.subtitles.len(),
            StreamKind::SecondaryAudio => usize::from(item.secondary_audio),
            StreamKind::SecondaryVideo => usize::from(item.secondary_video),
        });
        let Some(number) = u32::try_from(number).ok().filter(|number| *number >= 1 && count.is_none_or(|count| *number as usize <= count)) else {
            return raise(Exc::StreamNotAvailable, "");
        };
        let shown = self.player.select_stream(stream, number);
        self.record.event(self.now, EventKind::StreamSelected { stream, number, shown, is_named: true });
        self.signal(id, Signal::StreamsSelected)
    }

    /// Selects a stream, or tells the listeners that the item has none of the
    /// number and returns false.
    pub fn select_component(&mut self, id: PlayerId, stream: StreamKind, number: i32) -> Outcome<bool> {
        match self.select_stream(id, stream, number) {
            Ok(()) => Ok(true),
            Err(Flow::Raise(Exc::StreamNotAvailable, _)) => self.signal(id, Signal::StreamsRefused).map(|()| false),
            Err(flow) => Err(flow),
        }
    }

    /// Turns subtitles on or off and returns what they were.
    pub fn show_subtitles(&mut self, id: PlayerId, shown: bool) -> Outcome<bool> {
        let before = self.player.subtitles_shown();
        if before != shown {
            let number = self.player.show_subtitles(shown);
            self.record.event(self.now, EventKind::StreamSelected { stream: StreamKind::Subtitle, number, shown, is_named: false });
            self.signal(id, Signal::SubtitleShown(shown))?;
        }
        Ok(before)
    }

    pub fn select_angle(&mut self, id: PlayerId, angle: i32) -> Outcome<()> {
        let number = angle.max(1) as u32;
        self.player.set_player_register(3, number);
        self.record.event(self.now, EventKind::AngleSelected { angle: number });
        self.signal(id, Signal::Angle(angle))
    }

    pub fn select_offset_sequence(&mut self, id: PlayerId, sequence: i32) -> Outcome<()> {
        self.signal(id, Signal::OffsetSequence(sequence))
    }

    // ----- time -----

    /// Sends what is due and returns when the next thing happens.
    pub fn advance_media(&mut self) -> Outcome<Option<u64>> {
        let mut next: Option<u64> = None;
        let mut index = 0;
        while let Some(id) = self.player.media.active.get(index).copied() {
            if let Some(due) = self.advance_one(id)? {
                next = Some(next.map_or(due, |next| next.min(due)));
            }
            // A player that ended has left the list.
            if self.player.media.active.get(index) == Some(&id) {
                index += 1;
            }
        }
        Ok(next)
    }

    fn advance_one(&mut self, id: PlayerId) -> Outcome<Option<u64>> {
        let now = self.now;
        loop {
            let player = self.media_player(id)?;
            if player.state != PlayState::Started || player.rate <= 0.0 {
                return Ok(None);
            }
            if let Some(hold) = player.hold {
                match hold.until {
                    None => return Ok(None),
                    Some(until) if until > now => return Ok(Some(until)),
                    Some(until) => {
                        player.hold = None;
                        player.released = Some(hold.item);
                        player.since = until;
                    }
                }
            }
            let Some(next) = player.next_point() else { return Ok(None) };
            let when = player.time_of(next);
            if when > now {
                return Ok(Some(when));
            }
            let from = player.passed;
            player.rest(next, when);
            player.passed = next;
            let end = player.duration();
            let Some((list, item)) = player.selected.as_ref().map(|selected| (selected.list.clone(), player.item.unwrap_or(0))) else {
                self.end_media(id)?;
                return Ok(None);
            };
            self.charge(list.marks.len() / 4);
            for (number, mark) in list.marks.iter().enumerate() {
                if mark.at > from && mark.at <= next {
                    self.signal(id, Signal::Mark(number as i32))?;
                }
            }
            self.update_chapter(id)?;
            let player = self.media_player(id)?;
            if player.stop_at == Some(next) {
                player.stop_at = None;
                player.state = PlayState::Prefetched;
                self.deactivate(id);
                self.controller_event(id, "javax/media/StopAtTimeEvent", &[])?;
                return Ok(None);
            }
            let Some(play_item) = list.items.get(item) else {
                self.end_media(id)?;
                return Ok(None);
            };
            if next < play_item.start.saturating_add(play_item.duration) {
                continue;
            }
            if player.released != Some(item) {
                let until = match play_item.still {
                    Still::None => None,
                    Still::Seconds(seconds) => Some(Some(when.saturating_add(u64::from(seconds) * 1_000 * MS))),
                    Still::Forever => Some(None),
                };
                if let Some(until) = until {
                    player.hold = Some(Hold { item, until });
                    continue;
                }
            }
            if item + 1 < list.items.len() {
                self.enter_item(id, item + 1)?;
            } else if next >= end {
                self.end_media(id)?;
                return Ok(None);
            }
        }
    }

    fn end_media(&mut self, id: PlayerId) -> Outcome<()> {
        let now = self.now;
        let player = self.media_player(id)?;
        let end = player.duration();
        player.rest(end, now);
        player.passed = end;
        player.state = PlayState::Prefetched;
        let playlist = player.selected.as_ref().map(|selected| selected.number);
        self.deactivate(id);
        if let Some(playlist) = playlist {
            self.record.event(now, EventKind::PlayListEnded { playlist });
        }
        self.controller_event(id, "javax/media/EndOfMediaEvent", &[])
    }
}
