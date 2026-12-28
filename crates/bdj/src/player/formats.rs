//! The disc files that say which titles, applications and playlists there
//! are: `index.bdmv`, `*.bdjo` and `*.mpls`.

use crate::bytes::{Ended, Reader};
use crate::error::FileFault;

impl From<Ended> for FileFault {
    fn from(_: Ended) -> Self {
        FileFault::Truncated
    }
}

/// What a title starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TitleObject {
    /// The number of a BD-J object file, as its five characters.
    Java(String),
    Movie(u16),
}

/// The title table of a disc.
#[derive(Clone, Debug, Default)]
pub(crate) struct Index {
    pub first_play: Option<TitleObject>,
    pub top_menu: Option<TitleObject>,
    /// Title 1 comes first.
    pub titles: Vec<IndexTitle>,
    pub generation: u8,
    pub stereoscopic: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct IndexTitle {
    pub object: Option<TitleObject>,
    pub interactive: bool,
}

const TOP_MENU: u16 = 0;
pub(crate) const FIRST_PLAY: u16 = 0xffff;

impl Index {
    pub fn object(&self, title: u16) -> Option<&TitleObject> {
        match title {
            TOP_MENU => self.top_menu.as_ref(),
            FIRST_PLAY => self.first_play.as_ref(),
            title => self.titles.get(usize::from(title) - 1).and_then(|title| title.object.as_ref()),
        }
    }

    pub fn is_interactive(&self, title: u16) -> bool {
        match title {
            TOP_MENU | FIRST_PLAY => true,
            title => self.titles.get(usize::from(title) - 1).is_some_and(|title| title.interactive),
        }
    }

    pub fn parse(data: &[u8]) -> Result<Index, FileFault> {
        let mut head = Reader::new(data);
        if head.take(4)? != b"INDX" {
            return Err(FileFault::Signature);
        }
        let version = head.take(4)?;
        let at = head.u32()? as usize;
        // The disc information block follows the header of 40 bytes.
        let flags = Reader::at(data, 40).and_then(|mut info| info.u32().and_then(|_| info.u8())).unwrap_or(0);
        let mut titles = Reader::at(data, at)?;
        titles.skip(4)?;
        let first_play = entry(&mut titles)?;
        let top_menu = entry(&mut titles)?;
        let count = titles.u16()?;
        let mut index = Index {
            first_play: first_play.object,
            top_menu: top_menu.object,
            titles: Vec::new(),
            generation: version.get(1).map(|digit| digit.saturating_sub(b'0')).unwrap_or(0),
            stereoscopic: flags & 0x20 != 0,
        };
        for _ in 0..count {
            // A short table keeps the titles it has.
            let Ok(title) = entry(&mut titles) else { break };
            index.titles.push(title);
        }
        Ok(index)
    }
}

fn entry(reader: &mut Reader) -> Result<IndexTitle, FileFault> {
    let data = reader.take(12)?;
    let mut fields = Reader::new(data);
    let kind = fields.u8()? >> 6;
    fields.skip(3)?;
    let playback = fields.u8()? >> 6;
    fields.skip(1)?;
    let object = match kind {
        1 => Some(fields.u16()?).filter(|id| *id != 0xffff).map(TitleObject::Movie),
        2 => {
            let name = fields.take(5)?;
            if name.iter().all(u8::is_ascii_alphanumeric) { Some(TitleObject::Java(String::from_utf8_lossy(name).into_owned())) } else { None }
        }
        _ => None,
    };
    // Bit 0 of the playback type tells interactive titles: 1 for movie
    // objects, 3 for Java objects.
    Ok(IndexTitle { object, interactive: playback & 1 == 1 })
}

/// How an application takes part in its title.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Control {
    AutoStart,
    Present,
    Other,
}

/// One row of a title's application table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AppEntry {
    pub control: Control,
    pub organization: u32,
    pub application: u16,
    pub priority: u8,
    pub title_bound: bool,
    pub names: Vec<(String, String)>,
    pub base: String,
    pub class_path: String,
    pub main_class: String,
    pub arguments: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct JavaObject {
    pub default_font: String,
    pub configuration: u8,
    pub menu_call_masked: bool,
    pub title_search_masked: bool,
    pub playlists: Vec<u32>,
    pub every_playlist: bool,
    pub start_first_playlist: bool,
    pub apps: Vec<AppEntry>,
    pub key_interest: u32,
}

impl JavaObject {
    pub fn size(&self) -> (i32, i32) {
        match self.configuration {
            2 => (1280, 720),
            3 | 5 => (720, 480),
            4 => (720, 576),
            6 => (960, 540),
            _ => (1920, 1080),
        }
    }

    pub fn parse(data: &[u8]) -> Result<JavaObject, FileFault> {
        let mut file = Reader::new(data);
        if file.take(4)? != b"BDJO" {
            return Err(FileFault::Signature);
        }
        file.skip(44)?;
        let mut object = JavaObject::default();
        let length = file.u32()? as usize;
        let mut terminal = Reader::new(file.take(length)?);
        object.default_font = latin(terminal.take(5)?);
        let bits = terminal.u8()?;
        object.configuration = bits >> 4;
        object.menu_call_masked = bits & 8 != 0;
        object.title_search_masked = bits & 4 != 0;
        // The application cache list only says what to read ahead.
        let length = file.u32()? as usize;
        file.skip(length)?;
        let length = file.u32()? as usize;
        let mut lists = Reader::new(file.take(length)?);
        let bits = lists.u32()?;
        object.every_playlist = bits & (1 << 20) != 0;
        object.start_first_playlist = bits & (1 << 19) != 0;
        for _ in 0..bits >> 21 {
            let Ok(name) = lists.take(5) else { break };
            if let Some(number) = std::str::from_utf8(name).ok().and_then(|name| name.parse().ok()) {
                object.playlists.push(number);
            }
            if lists.skip(1).is_err() {
                break;
            }
        }
        let length = file.u32()? as usize;
        let mut table = Reader::new(file.take(length)?);
        let count = table.u8()?;
        table.skip(1)?;
        for _ in 0..count {
            object.apps.push(app_entry(&mut table)?);
        }
        object.key_interest = file.u32().unwrap_or(0);
        Ok(object)
    }
}

fn app_entry(table: &mut Reader) -> Result<AppEntry, FileFault> {
    let control = match table.u8()? {
        1 => Control::AutoStart,
        2 => Control::Present,
        _ => Control::Other,
    };
    table.skip(1)?;
    let organization = table.u32()?;
    let application = table.u16()?;
    table.skip(2)?;
    let length = table.u32()? as usize;
    let mut fields = Reader::new(table.take(length)?);
    fields.skip(4)?;
    let profiles = usize::from(fields.u16()? >> 12);
    fields.skip(profiles * 6)?;
    let priority = fields.u8()?;
    let binding = fields.u8()? >> 6;
    let names = block(&mut fields)?;
    let names = name_list(names).unwrap_or_default();
    text(&mut fields)?;
    fields.skip(2)?;
    let base = text(&mut fields)?;
    let class_path = text(&mut fields)?;
    let main_class = text(&mut fields)?;
    let arguments = match fields.u8() {
        Ok(length) => fields.take(usize::from(length)).ok().and_then(argument_list).unwrap_or_default(),
        Err(Ended) => Vec::new(),
    };
    Ok(AppEntry { control, organization, application, priority, title_bound: binding & 2 != 0, names, base, class_path, main_class, arguments })
}

/// A block with a 16-bit length, padded to an even length.
fn block<'a>(reader: &mut Reader<'a>) -> Result<&'a [u8], Ended> {
    let length = usize::from(reader.u16()?);
    let data = reader.take(length)?;
    if length % 2 == 1 {
        reader.skip(1)?;
    }
    Ok(data)
}

/// The application's names by language; `None` when the lengths do not add
/// up, which does not harm the application.
fn name_list(data: &[u8]) -> Option<Vec<(String, String)>> {
    let mut reader = Reader::new(data);
    let mut names = Vec::new();
    while reader.remaining() > 0 {
        let language = latin(reader.take(3).ok()?);
        let length = usize::from(reader.u8().ok()?);
        names.push((language, latin(reader.take(length).ok()?)));
    }
    Some(names)
}

fn argument_list(data: &[u8]) -> Option<Vec<String>> {
    let mut reader = Reader::new(data);
    let mut arguments = Vec::new();
    while reader.remaining() > 0 {
        let length = usize::from(reader.u8().ok()?);
        arguments.push(latin(reader.take(length).ok()?));
    }
    Some(arguments)
}

/// A string with an 8-bit length; length byte and text take an even number
/// of bytes together.
fn text(reader: &mut Reader) -> Result<String, Ended> {
    let length = usize::from(reader.u8()?);
    let text = latin(reader.take(length)?);
    if length.is_multiple_of(2) {
        reader.skip(1)?;
    }
    Ok(text)
}

fn latin(data: &[u8]) -> String {
    match std::str::from_utf8(data) {
        Ok(text) => text.trim_end_matches('\0').to_string(),
        Err(_) => data.iter().map(|byte| char::from(*byte)).collect(),
    }
}

/// How a play item ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Still {
    None,
    Seconds(u16),
    Forever,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PlayItem {
    /// When the item starts in the playlist, in nanoseconds.
    pub start: u64,
    pub duration: u64,
    /// The clip's own start time, in ticks of 45 kHz.
    pub in_time: u32,
    pub operations: u64,
    pub still: Still,
    /// The language of each stream, empty when none is given.
    pub audio: Vec<String>,
    pub subtitles: Vec<String>,
    pub secondary_audio: u8,
    pub secondary_video: u8,
    pub angles: u8,
    /// Every stream, kind by kind as the file lists them.
    pub entries: Vec<StreamEntry>,
}

/// A stream an item lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StreamEntry {
    pub kind: EntryKind,
    /// From 1, among those of its kind.
    pub number: u8,
    /// The number the format gives the coding.
    pub coding: u8,
    /// Empty when none is given.
    pub language: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum EntryKind {
    Video,
    Audio,
    Subtitle,
    Menu,
    SecondaryVideo,
    SecondaryAudio,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PlayMark {
    pub item: u32,
    /// In the playlist, in nanoseconds.
    pub at: u64,
    pub is_entry: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PlayList {
    pub items: Vec<PlayItem>,
    pub marks: Vec<PlayMark>,
    pub duration: u64,
}

/// Nanoseconds of a number of 45 kHz ticks.
fn nanoseconds(ticks: u64) -> u64 {
    ticks.saturating_mul(200_000) / 9
}

/// Why a playlist was not read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlayListFault {
    File(FileFault),
    /// It takes more memory than there is room for.
    TooLarge,
}

impl From<FileFault> for PlayListFault {
    fn from(fault: FileFault) -> Self {
        PlayListFault::File(fault)
    }
}

impl From<Ended> for PlayListFault {
    fn from(ended: Ended) -> Self {
        PlayListFault::File(ended.into())
    }
}

impl PlayItem {
    /// Memory it holds, about.
    fn bytes(&self) -> usize {
        let languages: usize = self.audio.iter().chain(&self.subtitles).chain(self.entries.iter().map(|entry| &entry.language)).map(String::capacity).sum();
        size_of::<PlayItem>()
            + (self.audio.capacity() + self.subtitles.capacity()) * size_of::<String>()
            + self.entries.capacity() * size_of::<StreamEntry>()
            + languages
    }
}

impl PlayList {
    /// Memory it holds, about.
    pub fn bytes(&self) -> u64 {
        let items: usize = self.items.iter().map(PlayItem::bytes).sum();
        (size_of::<PlayList>() + items + self.marks.capacity() * size_of::<PlayMark>()) as u64
    }

    /// Reads a playlist that takes up to `room` bytes of memory. An item
    /// lists a stream in two bytes of the file, so that is counted as the
    /// items are read.
    pub fn parse(data: &[u8], room: u64) -> Result<PlayList, PlayListFault> {
        let mut head = Reader::new(data);
        if head.take(4)? != b"MPLS" {
            return Err(FileFault::Signature.into());
        }
        let mut taken = 0u64;
        head.skip(4)?;
        let (list, marks) = (head.u32()? as usize, head.u32()? as usize);
        let mut items = Reader::at(data, list)?;
        items.skip(6)?;
        let count = items.u16()?;
        items.skip(2)?;
        let mut playlist = PlayList::default();
        for _ in 0..count {
            let length = usize::from(items.u16()?);
            let item = play_item(items.take(length)?, playlist.duration)?;
            taken = taken.saturating_add(item.bytes() as u64);
            if taken > room {
                return Err(PlayListFault::TooLarge);
            }
            playlist.duration = playlist.duration.saturating_add(item.duration);
            playlist.items.push(item);
        }
        // A playlist without a readable mark table still plays.
        if let Ok(mut marks) = Reader::at(data, marks) {
            let _ = read_marks(&mut marks, &mut playlist);
        }
        Ok(playlist)
    }

    pub fn item_at(&self, time: u64) -> usize {
        self.items.partition_point(|item| item.start <= time).saturating_sub(1)
    }
}

fn read_marks(reader: &mut Reader, playlist: &mut PlayList) -> Result<(), Ended> {
    reader.skip(4)?;
    for _ in 0..reader.u16()? {
        let mut mark = Reader::new(reader.take(14)?);
        mark.skip(1)?;
        let kind = mark.u8()?;
        let item = u32::from(mark.u16()?);
        let time = mark.u32()?;
        let at = match playlist.items.get(item as usize) {
            Some(item) => item.start.saturating_add(nanoseconds(u64::from(time.saturating_sub(item.in_time))).min(item.duration)),
            None => playlist.duration,
        };
        playlist.marks.push(PlayMark { item, at, is_entry: kind == 1 });
    }
    Ok(())
}

fn play_item(data: &[u8], start: u64) -> Result<PlayItem, FileFault> {
    let mut item = Reader::new(data);
    item.skip(9)?;
    let multi_angle = item.u16()? & 0x10 != 0;
    item.skip(1)?;
    let (in_time, out_time) = (item.u32()?, item.u32()?);
    if out_time < in_time {
        return Err(FileFault::OutOfRange);
    }
    let operations = item.u64()?;
    item.skip(1)?;
    let still = match (item.u8()?, item.u16()?) {
        (1, seconds) => Still::Seconds(seconds),
        (2, _) => Still::Forever,
        _ => Still::None,
    };
    let mut angles = 1;
    if multi_angle {
        angles = item.u8()?.max(1);
        item.skip(1 + (usize::from(angles) - 1) * 10)?;
    }
    let mut parsed = PlayItem {
        start,
        duration: nanoseconds(u64::from(out_time - in_time)),
        in_time,
        operations,
        still,
        audio: Vec::new(),
        subtitles: Vec::new(),
        secondary_audio: 0,
        secondary_video: 0,
        angles,
        entries: Vec::new(),
    };
    // The languages are a help to the menu; an item without them plays.
    let _ = streams(&mut item, &mut parsed);
    Ok(parsed)
}

fn streams(item: &mut Reader, parsed: &mut PlayItem) -> Result<(), Ended> {
    item.skip(4)?;
    let counts = item.take(7)?;
    let count = |index: usize| counts.get(index).copied().unwrap_or(0);
    parsed.secondary_audio = count(4);
    parsed.secondary_video = count(5);
    item.skip(5)?;
    for number in 1..=count(0) {
        listed(item, parsed, EntryKind::Video, number)?;
    }
    for number in 1..=count(1) {
        let language = listed(item, parsed, EntryKind::Audio, number)?;
        parsed.audio.push(language);
    }
    for number in 1..=count(2) {
        let language = listed(item, parsed, EntryKind::Subtitle, number)?;
        parsed.subtitles.push(language);
    }
    // Subtitles of a second picture.
    for _ in 0..count(6) {
        stream(item)?;
    }
    for number in 1..=count(3) {
        listed(item, parsed, EntryKind::Menu, number)?;
    }
    for number in 1..=count(4) {
        listed(item, parsed, EntryKind::SecondaryAudio, number)?;
        references(item)?;
    }
    for number in 1..=count(5) {
        listed(item, parsed, EntryKind::SecondaryVideo, number)?;
        references(item)?;
        references(item)?;
    }
    Ok(())
}

/// Keeps what an item says about a stream and returns its language.
fn listed(item: &mut Reader, parsed: &mut PlayItem, kind: EntryKind, number: u8) -> Result<String, Ended> {
    let attributes = stream(item)?;
    let coding = attributes.first().copied().unwrap_or(0);
    let at = match kind {
        EntryKind::Video | EntryKind::SecondaryVideo => None,
        EntryKind::Audio | EntryKind::SecondaryAudio => Some(2),
        // Text subtitles have a character code before the language.
        EntryKind::Subtitle if coding == 0x92 => Some(2),
        EntryKind::Subtitle | EntryKind::Menu => Some(1),
    };
    let language = at.and_then(|at| attributes.get(at..at + 3)).map(latin).unwrap_or_default();
    parsed.entries.push(StreamEntry { kind, number, coding, language: language.clone() });
    Ok(language)
}

/// Skips the numbers of the streams another one goes with: how many, a byte
/// without use, and one byte each, filled up to an even number.
fn references(item: &mut Reader) -> Result<(), Ended> {
    let count = usize::from(item.u8()?);
    item.skip(1 + count + count % 2)
}

/// Skips a stream's entry and returns its attributes.
fn stream<'a>(item: &mut Reader<'a>) -> Result<&'a [u8], Ended> {
    let length = usize::from(item.u8()?);
    item.skip(length)?;
    let length = usize::from(item.u8()?);
    item.take(length)
}
