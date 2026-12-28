//! What a run did, in the order it did it.

use crate::error::BdjError;
use std::collections::BTreeMap;

/// A rectangle in pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// What happened, and when on the virtual clock.
#[derive(Clone, Debug, PartialEq)]
pub struct RunEvent {
    pub at_ns: u64,
    pub kind: EventKind,
}

#[derive(Clone, Debug, PartialEq)]
pub enum EventKind {
    /// 0 is the top menu, 0xFFFF the first play title.
    TitleSelected {
        title: u16,
    },
    PlayListSelected(PlayListSelection),
    PlayListEnded {
        playlist: u32,
    },
    StreamSelected {
        stream: StreamKind,
        number: u32,
        /// Whether the stream is shown; always true for primary audio.
        shown: bool,
        /// Whether the disc named the number. It did not where it only showed
        /// or hid the subtitles in force.
        is_named: bool,
    },
    AngleSelected {
        angle: u32,
    },
    RegisterWritten {
        register: Register,
        value: i32,
    },
    KeyPressed {
        key: crate::player::keys::RemoteKey,
    },
    TextDrawn {
        /// Cut at `Limits::drawn_text_units`.
        text: String,
        x: i32,
        y: i32,
        surface: DrawSurface,
    },
    ImageDrawn {
        name: String,
        source: Rect,
        dest: Rect,
        surface: DrawSurface,
    },
    Refused(Refusal),
    /// Disc code threw and nothing in it caught the exception.
    UncaughtException {
        class: String,
        message: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlayListSelection {
    pub playlist: u32,
    pub play_item: Option<u32>,
    pub mark: Option<u32>,
    pub choice: StreamChoice,
    pub by_disc: DiscSelected,
}

/// Which stream numbers in force the disc selected. The player picked the
/// others from what the item has, or nothing did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct DiscSelected {
    pub audio: bool,
    pub subtitle: bool,
}

impl DiscSelected {
    pub(crate) fn set(&mut self, stream: StreamKind, selected: bool) {
        match stream {
            StreamKind::PrimaryAudio => self.audio = selected,
            StreamKind::Subtitle => self.subtitle = selected,
            StreamKind::SecondaryAudio | StreamKind::SecondaryVideo => {}
        }
    }
}

/// What the disc selected between a key and what the key played: each is set
/// only where the disc selected it and it is not what was in force when the
/// key was pressed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct KeySelected {
    pub audio: Option<u32>,
    /// Whether it is shown is not told.
    pub subtitle: Option<u32>,
    pub angle: Option<u32>,
}

impl KeySelected {
    pub(crate) fn between(before: &StreamChoice, played: &StreamChoice, by_disc: DiscSelected) -> KeySelected {
        // The player never changes the angle by itself.
        KeySelected {
            audio: played.audio.filter(|_| by_disc.audio && played.audio != before.audio),
            subtitle: played.subtitle.filter(|_| by_disc.subtitle && played.subtitle != before.subtitle),
            angle: (played.angle != before.angle).then_some(played.angle),
        }
    }
}

/// The streams and the angle a playlist plays with. Numbers count from 1;
/// `None` when the player has no number for that stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StreamChoice {
    pub audio: Option<u32>,
    /// The subtitle stream chosen, shown or not.
    pub subtitle: Option<u32>,
    pub subtitles_shown: bool,
    pub secondary_audio: Option<u32>,
    pub secondary_video: Option<u32>,
    pub angle: u32,
}

impl Default for StreamChoice {
    /// Nothing chosen: the first angle and no stream number.
    fn default() -> StreamChoice {
        StreamChoice { audio: None, subtitle: None, subtitles_shown: false, secondary_audio: None, secondary_video: None, angle: 1 }
    }
}

impl StreamChoice {
    /// Takes over a stream selected while the playlist plays.
    pub(crate) fn select(&mut self, stream: StreamKind, number: u32, shown: bool) {
        let place = match stream {
            StreamKind::PrimaryAudio => &mut self.audio,
            StreamKind::Subtitle => {
                self.subtitles_shown = shown;
                &mut self.subtitle
            }
            StreamKind::SecondaryAudio => &mut self.secondary_audio,
            StreamKind::SecondaryVideo => &mut self.secondary_video,
        };
        *place = stream.chosen(number);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StreamKind {
    PrimaryAudio,
    Subtitle,
    SecondaryAudio,
    SecondaryVideo,
}

impl StreamKind {
    /// A stream number from its register, `None` for the values that stand
    /// for no stream.
    pub(crate) fn chosen(self, number: u32) -> Option<u32> {
        let none = match self {
            StreamKind::PrimaryAudio | StreamKind::SecondaryAudio | StreamKind::SecondaryVideo => 0xff,
            StreamKind::Subtitle => 0xfff,
        };
        (number != 0 && number != none).then_some(number)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Register {
    General(u16),
    Player(u16),
}

/// Whether a draw went straight to the screen or into an image first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DrawSurface {
    Screen,
    Image,
}

/// Something disc code asked for and did not get.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Refusal {
    Network,
    /// A file outside the disc and the application's own storage.
    FileOutsideDisc,
    FileWrite,
    /// The content of a stream file.
    StreamFile,
    Process,
    Exit,
    SecurityPolicy,
    Reflection,
    NativeLibrary,
    DiscUpdate,
}

/// A platform class or member the disc uses and this player does not have.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingMember {
    /// As a class file spells it, with slashes.
    pub class: String,
    /// Empty when the whole class is missing.
    pub member: String,
    pub count: u64,
}

/// Why a run ended.
#[derive(Clone, Debug, PartialEq)]
pub enum RunEnd {
    /// The virtual time asked for is over and the disc is waiting.
    Idle,
    /// The disc went on to a title that is not a Java title.
    LeftJava { title: u16, movie_object: Option<u16> },
    /// Every application ended, the last of them with this exception.
    UncaughtException { class: String, message: String },
    /// Every application ended by itself.
    Finished,
    /// A limit was reached or disc code is damaged.
    Failed(BdjError),
}

/// How much a run keeps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Detail {
    #[default]
    Everything,
    /// Leaves out draws and register writes.
    Selections,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RunRecord {
    pub events: Vec<RunEvent>,
    pub missing: Vec<MissingMember>,
    pub refused: Vec<(Refusal, u64)>,
    pub end: RunEnd,
    pub usage: Usage,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub instructions: u64,
    pub virtual_time_ns: u64,
    pub peak_heap_bytes: u64,
    pub collections: u64,
    pub classes: usize,
    pub disc_bytes: u64,
}

/// Collects events during a run. The list grows with what the disc does and
/// is bounded by `Limits::events`; the counts have one entry per distinct
/// member, so they are bounded by the classes loaded.
#[derive(Clone, Debug)]
pub(crate) struct Recorder {
    pub detail: Detail,
    events: Vec<RunEvent>,
    limit: usize,
    full: bool,
    missing: BTreeMap<(String, String), u64>,
    refused: BTreeMap<Refusal, u64>,
    /// What the texts disc code chose take in `missing` and in exceptions.
    text_bytes: usize,
}

impl Recorder {
    pub fn new(detail: Detail, limit: usize) -> Self {
        Recorder { detail, events: Vec::new(), limit, full: false, missing: BTreeMap::new(), refused: BTreeMap::new(), text_bytes: 0 }
    }

    pub fn is_full(&self) -> bool {
        self.full
    }

    pub fn event(&mut self, at_ns: u64, kind: EventKind) {
        let wanted = match (&kind, self.detail) {
            (_, Detail::Everything) => true,
            (EventKind::TextDrawn { .. } | EventKind::ImageDrawn { .. } | EventKind::RegisterWritten { .. } | EventKind::Refused(_), Detail::Selections) => {
                false
            }
            (
                EventKind::TitleSelected { .. }
                | EventKind::PlayListSelected(_)
                | EventKind::PlayListEnded { .. }
                | EventKind::StreamSelected { .. }
                | EventKind::AngleSelected { .. }
                | EventKind::KeyPressed { .. }
                | EventKind::UncaughtException { .. },
                Detail::Selections,
            ) => true,
        };
        if !wanted {
            return;
        }
        if self.events.len() >= self.limit {
            self.full = true;
            return;
        }
        self.events.push(RunEvent { at_ns, kind });
    }

    pub fn exception(&mut self, at_ns: u64, class: String, message: String) {
        if !self.full {
            self.text_bytes += class.len() + message.len();
        }
        self.event(at_ns, EventKind::UncaughtException { class, message });
    }

    pub fn missing(&mut self, class: &str, member: &str) {
        let mut bytes = 0;
        let count = self.missing.entry((class.to_string(), member.to_string())).or_insert_with(|| {
            bytes = class.len() + member.len() + size_of::<(String, String, u64)>();
            0
        });
        *count = count.saturating_add(1);
        self.text_bytes += bytes;
    }

    /// Memory the record takes.
    pub fn bytes(&self) -> u64 {
        (self.text_bytes + self.events.capacity() * size_of::<RunEvent>()) as u64
    }

    pub fn refuse(&mut self, at_ns: u64, refusal: Refusal) {
        let count = self.refused.entry(refusal).or_default();
        *count = count.saturating_add(1);
        self.event(at_ns, EventKind::Refused(refusal));
    }

    pub fn events(&self) -> &[RunEvent] {
        &self.events
    }

    pub fn missing_members(&self) -> Vec<MissingMember> {
        self.missing.iter().map(|((class, member), count)| MissingMember { class: class.clone(), member: member.clone(), count: *count }).collect()
    }

    pub fn refusals(&self) -> Vec<(Refusal, u64)> {
        self.refused.iter().map(|(refusal, count)| (*refusal, *count)).collect()
    }
}
