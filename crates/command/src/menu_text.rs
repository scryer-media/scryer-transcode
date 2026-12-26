//! The text on a disc menu's buttons, read by ffmpeg's `ocr` filter
//! (Tesseract) in Scryer's own ffmpeg build.
//!
//! A button's words are in its own picture or painted into the video its
//! page is drawn over. The core draws the pictures and hands them over as a
//! [`Reel`]: a Matroska file of grey frames, one picture each. Of a page
//! whose words are in its video it hands over the clip's bytes instead and
//! names the areas to read ([`MenuFrame`]): the core never decodes video.
//! One pass takes both, as parts of one source, and reports one
//! [`PictureText`] for each ([`MenuTextRun::read`]). The text is what a
//! recogniser made of a picture on an untrusted disc: it is bounded and
//! cleaned here, and is only ever compared, never obeyed.

use serde::{Deserialize, Serialize};

use crate::{Command, Source, SourceFormat};

/// The most pictures and areas one pass reads, together.
pub const MAX_MENU_PICTURES: usize = 512;
/// The most pages' frames one pass reads areas of.
pub const MAX_MENU_FRAMES: usize = 64;
/// The widest or tallest page an area is given on, in pixels.
pub const MAX_MENU_PAGE_SIDE: u16 = 8192;
/// The latest time in its clip a page's frame is read at: ffmpeg decodes
/// the clip up to it.
pub const MAX_MENU_FRAME_MS: u32 = 10 * 60 * 1000;
/// The most areas one ffmpeg run reads: each has a recogniser of its own,
/// with its language data in memory.
pub const AREAS_PER_RUN: usize = 8;
/// The longest text kept of one picture, in characters.
pub const MAX_MENU_TEXT: usize = 200;
/// The most of ffmpeg's output read: past any [`MAX_MENU_PICTURES`]
/// pictures of [`MAX_MENU_TEXT`] characters.
pub const MAX_MENU_TEXT_OUTPUT: usize = 2 << 20;
/// How sure of a word Tesseract must be, of 100, for the word to vouch for the
/// reading it is in. Shown letters it has no language data for, it answers
/// with words of those it has, at 30 to 45. A menu's own words in artwork come
/// at 65 and more, though not each of them.
pub const SURE_WORD: u8 = 60;
/// The largest [`Reel`], in bytes of picture.
pub const MAX_REEL_BYTES: usize = 64 << 20;
/// The largest picture a [`Reel`] takes once its transparent edges are cut
/// off. A button past it is a page's artwork, not a line of text.
pub const MAX_REEL_PICTURE: (usize, usize) = (1920, 400);

/// Blank pixels kept around each picture: Tesseract reads text that touches
/// the edge badly.
const MARGIN: usize = 8;

/// A menu's language, by its ISO 639-1 code: the ones the build has
/// language data for. A disc's or a newer core's other code is `Unknown`,
/// and is read as English.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MenuLanguage {
    Cs,
    Da,
    De,
    El,
    En,
    Es,
    Fi,
    Fr,
    Hu,
    It,
    Ja,
    Ko,
    Nb,
    Nl,
    Pl,
    Pt,
    Ro,
    Ru,
    Sr,
    Sv,
    Tr,
    Uk,
    Zh,
    #[default]
    #[serde(other)]
    Unknown,
}

impl MenuLanguage {
    /// The language of a two-letter code in any letter case; Norwegian's
    /// three codes are one language here.
    pub fn from_code(code: &str) -> Self {
        match code.to_ascii_lowercase().as_str() {
            "cs" => Self::Cs,
            "da" => Self::Da,
            "de" => Self::De,
            "el" => Self::El,
            "en" => Self::En,
            "es" => Self::Es,
            "fi" => Self::Fi,
            "fr" => Self::Fr,
            "hu" => Self::Hu,
            "it" => Self::It,
            "ja" => Self::Ja,
            "ko" => Self::Ko,
            "nb" | "nn" | "no" => Self::Nb,
            "nl" => Self::Nl,
            "pl" => Self::Pl,
            "pt" => Self::Pt,
            "ro" => Self::Ro,
            "ru" => Self::Ru,
            "sr" => Self::Sr,
            "sv" => Self::Sv,
            "tr" => Self::Tr,
            "uk" => Self::Uk,
            "zh" => Self::Zh,
            _ => Self::Unknown,
        }
    }

    /// The Tesseract languages that read it, English always among them: a
    /// menu in another script often has Latin words too. A code that names
    /// two scripts is read in both.
    pub fn tesseract(self) -> &'static str {
        match self {
            Self::Cs => "ces+eng",
            Self::Da => "dan+eng",
            Self::De => "deu+eng",
            Self::El => "ell+eng",
            Self::En | Self::Unknown => "eng",
            Self::Es => "spa+eng",
            Self::Fi => "fin+eng",
            Self::Fr => "fra+eng",
            Self::Hu => "hun+eng",
            Self::It => "ita+eng",
            Self::Ja => "jpn+eng",
            Self::Ko => "kor+eng",
            Self::Nb => "nor+eng",
            Self::Nl => "nld+eng",
            Self::Pl => "pol+eng",
            Self::Pt => "por+eng",
            Self::Ro => "ron+eng",
            Self::Ru => "rus+eng",
            Self::Sr => "srp+srp_latn+eng",
            Self::Sv => "swe+eng",
            Self::Tr => "tur+eng",
            Self::Uk => "ukr+eng",
            Self::Zh => "chi_sim+chi_tra+eng",
        }
    }
}

/// What a [`crate::PassKind::MenuText`] pass reads: the frames of a
/// [`Reel`], then the areas of each of `frames`, in that order. Its source
/// is the clips of `frames` one after another, then the reel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MenuText {
    /// The reel's frames; 0 without a reel. At most [`MAX_MENU_PICTURES`]
    /// with the areas, and at least one of either.
    pub pictures: u16,
    /// The byte of the source the reel starts at.
    #[serde(default, skip_serializing_if = "is_start")]
    pub reel_at: u64,
    #[serde(default)]
    pub language: MenuLanguage,
    /// The page frames to read areas of, at most [`MAX_MENU_FRAMES`]. A
    /// worker that does not know the field reads the reel alone, so only
    /// one whose check-in says `menu_frames` is given any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frames: Vec<MenuFrame>,
}

fn is_start(at: &u64) -> bool {
    *at == 0
}

impl MenuText {
    /// How many texts the pass reports: one per picture and per area.
    pub fn readings(&self) -> usize {
        usize::from(self.pictures) + self.frames.iter().map(|f| f.areas.len()).sum::<usize>()
    }

    /// Whether every count, time and area is within bounds.
    pub fn within(&self) -> bool {
        (1..=MAX_MENU_PICTURES).contains(&self.readings()) && self.frames.len() <= MAX_MENU_FRAMES && self.frames.iter().all(MenuFrame::within)
    }
}

/// One frame of the video a menu page is drawn over, and where on it to
/// read. The clip may be a still or run on; the frame is the first at or
/// after `time_ms`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MenuFrame {
    /// The byte of the pass's source the clip starts at.
    pub at: u64,
    /// What the clip is read as; it has no seek and no probe limits.
    pub source: Source,
    /// The frame's time from the clip's first.
    #[serde(default)]
    pub time_ms: u32,
    /// The page's size, which the areas are given in. The video may have
    /// another: an area is scaled to it.
    pub width: u16,
    pub height: u16,
    pub areas: Vec<MenuArea>,
}

impl MenuFrame {
    fn within(&self) -> bool {
        (1..=MAX_MENU_PAGE_SIDE).contains(&self.width)
            && (1..=MAX_MENU_PAGE_SIDE).contains(&self.height)
            && self.time_ms <= MAX_MENU_FRAME_MS
            && !self.areas.is_empty()
            && self.areas.iter().all(|a| a.on(self.width, self.height))
    }
}

/// An area of a page, in the page's pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MenuArea {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl MenuArea {
    /// Whether it has a size and lies on a page of `width` by `height`.
    pub fn on(self, width: u16, height: u16) -> bool {
        let inside = |at: u16, size: u16, side: u16| size > 0 && at.checked_add(size).is_some_and(|end| end <= side);
        inside(self.x, self.width, width) && inside(self.y, self.height, height)
    }
}

/// One ffmpeg run of a pass ([`crate::translate_menu_text`]) and which of
/// its texts it reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuTextRun {
    pub command: Command,
    /// The first text it reads, by its place in the pass's.
    pub first: usize,
    pub count: usize,
    /// Whether it reads a page's frame, and not the reel. A clip off a
    /// disc may not decode, which says nothing of the pass's other texts.
    pub frame: bool,
}

impl MenuTextRun {
    /// Put what the run printed into `texts`, the pass's own. A frame's
    /// entry is a `frame:N pts:P ...` line, where `P` is the text's place,
    /// then `lavfi.ocr.text=` and the text, which may run over several
    /// lines, up to `lavfi.ocr.confidence=` and a number from 0 to 100 for
    /// each word. Without that line the text is taken as it is. A frame line that names one of the run's texts already found
    /// is text itself; one that names no text of the run ends the last.
    pub fn read(&self, out: &[u8], texts: &mut [PictureText]) {
        let out = String::from_utf8_lossy(&out[..out.len().min(MAX_MENU_TEXT_OUTPUT)]);
        let mut found: Vec<Option<Reading>> = vec![None; self.count.min(MAX_MENU_PICTURES)];
        let mut current: Option<usize> = None;
        for line in out.lines() {
            if let Some(at) = frame_line(line) {
                let place = at.checked_sub(self.first).filter(|n| *n < found.len());
                if place.is_none_or(|n| found[n].is_none() && current != Some(n)) {
                    current = place;
                    continue;
                }
            }
            let Some(slot) = current.and_then(|n| found.get_mut(n)) else { continue };
            match slot {
                None => *slot = line.strip_prefix("lavfi.ocr.text=").map(|first| Reading { text: first.to_string(), sure: None }),
                // What comes after the numbers is no part of the text.
                Some(Reading { sure: Some(_), .. }) => {}
                Some(Reading { text, sure }) => match line.strip_prefix("lavfi.ocr.confidence=") {
                    Some(numbers) => *sure = Some(numbers.split_whitespace().filter_map(|number| number.parse().ok()).collect()),
                    None => {
                        text.push(' ');
                        text.push_str(line);
                    }
                },
            }
        }
        for (slot, text) in texts.iter_mut().skip(self.first).zip(found) {
            *slot = text.map_or(PictureText::Failed, |reading| PictureText::of(&reading));
        }
    }
}

/// What a recogniser said of one picture.
#[derive(Debug, Clone)]
struct Reading {
    text: String,
    /// How sure of each word it is, of 100, when it says so.
    sure: Option<Vec<u8>>,
}

impl Reading {
    /// Whether there is a word in it that it is sure enough of. A word of one
    /// or two letters is found in any artwork, and says something only in a
    /// script without capitals, or when there is no longer one.
    fn is_sure(&self) -> bool {
        let Some(sure) = self.sure.as_deref().filter(|sure| !sure.is_empty()) else { return true };
        let words: Vec<&str> = self.text.split_whitespace().collect();
        let mean = sure.iter().map(|of| u32::from(*of)).sum::<u32>() / u32::try_from(sure.len()).unwrap_or(u32::MAX);
        // They are of other words than these: only their mean says anything.
        let of = |at: usize| if words.len() == sure.len() { sure.get(at).map_or(0, |of| u32::from(*of)) } else { mean };
        let vouches = |word: &str| {
            let letters = || word.chars().filter(|c| c.is_alphanumeric());
            letters().count() >= 3 || letters().any(|c| c.is_alphabetic() && !c.is_lowercase() && !c.is_uppercase())
        };
        let any = !words.iter().any(|word| vouches(word));
        words.iter().enumerate().any(|(at, word)| (any || vouches(word)) && of(at) >= u32::from(SURE_WORD))
    }
}

/// Whether a word is only the lines a recogniser sees in a box's edge or an
/// arrow.
fn is_line(word: &str) -> bool {
    word.chars().all(|c| matches!(c, '|' | '¦' | '_' | '~' | '-' | '–' | '—' | '\\'))
}

/// What was read of one picture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PictureText {
    /// Its text on one line, at most [`MAX_MENU_TEXT`] characters.
    Read { text: String },
    /// No text was found in it, or none the recogniser was sure of
    /// ([`SURE_WORD`]).
    Empty,
    /// It was not read: ffmpeg gave no answer for it.
    Failed,
    /// A state a newer worker reports that this build does not know.
    #[serde(other)]
    Unknown,
}

impl PictureText {
    /// The text of `reading` on one line without control characters or the
    /// lines beside it, cut to [`MAX_MENU_TEXT`].
    fn of(reading: &Reading) -> Self {
        if !reading.is_sure() {
            return Self::Empty;
        }
        let words: Vec<&str> = reading.text.split(|c: char| c.is_whitespace() || c.is_control()).filter(|w| !w.is_empty()).collect();
        let first = words.iter().position(|word| !is_line(word)).unwrap_or(words.len());
        let last = words.iter().rposition(|word| !is_line(word)).map_or(first, |last| last + 1);
        let line = words.get(first..last).unwrap_or_default().join(" ");
        let text: String = line.chars().take(MAX_MENU_TEXT).collect();
        if text.is_empty() { Self::Empty } else { Self::Read { text } }
    }

    /// Whether the state and its text are within bounds.
    pub fn within(&self) -> bool {
        match self {
            Self::Read { text } => !text.is_empty() && text.chars().count() <= MAX_MENU_TEXT,
            Self::Empty | Self::Failed | Self::Unknown => true,
        }
    }
}

/// The timestamp of a `metadata` frame line: `frame:3    pts:3       pts_time:3`.
fn frame_line(line: &str) -> Option<usize> {
    let mut parts = line.split_ascii_whitespace();
    parts.next()?.strip_prefix("frame:")?.parse::<u64>().ok()?;
    let pts = parts.next()?.strip_prefix("pts:")?.parse().ok()?;
    (parts.next()?.starts_with("pts_time:") && parts.next().is_none()).then_some(pts)
}

/// One RGBA picture, 8 bits a channel, rows top to bottom.
#[derive(Debug, Clone, Copy)]
pub struct Rgba<'a> {
    pub width: usize,
    pub height: usize,
    pub pixels: &'a [u8],
}

/// Pictures as a menu text pass's source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reel {
    /// The Matroska file.
    pub data: Vec<u8>,
    /// The picture each frame holds, by its place in the pictures given.
    /// One that is blank, past [`MAX_REEL_PICTURE`], misshapen or past the
    /// reel's own bounds has no frame.
    pub frames: Vec<usize>,
}

/// A picture cut to what it shows, on a plain ground.
struct Shown {
    index: usize,
    width: usize,
    height: usize,
    ground: u8,
    grey: Vec<u8>,
}

impl Reel {
    /// A reel of `pictures`; `None` when none of them can be read.
    pub fn of<'a>(pictures: impl IntoIterator<Item = Rgba<'a>>) -> Option<Self> {
        let mut shown: Vec<Shown> = Vec::new();
        let (mut width, mut height) = (0, 0);
        for (index, picture) in pictures.into_iter().enumerate() {
            let Some(s) = show(index, picture) else { continue };
            // Even sides, and one size for every frame.
            let (w, h) = (width.max((s.width + 2 * MARGIN).next_multiple_of(2)), height.max((s.height + 2 * MARGIN).next_multiple_of(2)));
            if shown.len() == MAX_MENU_PICTURES || w * h * (shown.len() + 1) > MAX_REEL_BYTES {
                continue;
            }
            (width, height) = (w, h);
            shown.push(s);
        }
        if shown.is_empty() {
            return None;
        }
        let mut data = matroska_head(width, height);
        data.reserve_exact(shown.len() * (width * height + 64));
        for (n, s) in shown.iter().enumerate() {
            let mut frame = vec![s.ground; width * height];
            for (row, line) in s.grey.chunks_exact(s.width).enumerate() {
                let at = (row + MARGIN) * width + MARGIN;
                frame[at..at + s.width].copy_from_slice(line);
            }
            // SimpleBlock of track 1, a key frame.
            let block = [&[0x81, 0, 0, 0x80], frame.as_slice()].concat();
            let cluster = [element(&[0xe7], &(n as u32 * 1000).to_be_bytes()), element(&[0xa3], &block)].concat();
            data.extend(element(&[0x1f, 0x43, 0xb6, 0x75], &cluster));
        }
        Some(Self { data, frames: shown.iter().map(|s| s.index).collect() })
    }

    /// The pass that reads it alone.
    pub fn menu_text(&self, language: MenuLanguage) -> MenuText {
        MenuText { pictures: self.frames.len() as u16, reel_at: 0, language, frames: vec![] }
    }

    /// The format to name as the pass's source.
    pub const FORMAT: SourceFormat = SourceFormat::Matroska;
}

/// The picture without its transparent edges, in grey over black, or over
/// white when hardly any of it is bright: dark lettering would vanish on
/// black. Light lettering with a dark outline counts as bright.
fn show(index: usize, p: Rgba<'_>) -> Option<Shown> {
    if p.width == 0 || p.width.checked_mul(p.height)?.checked_mul(4)? != p.pixels.len() {
        return None;
    }
    let (mut left, mut right, mut top, mut bottom) = (usize::MAX, 0, usize::MAX, 0);
    let (mut opaque, mut bright) = (0usize, 0usize);
    for (y, row) in p.pixels.chunks_exact(p.width * 4).enumerate() {
        for (x, px) in row.chunks_exact(4).enumerate() {
            if px[3] < 32 {
                continue;
            }
            (left, right, top, bottom) = (left.min(x), right.max(x), top.min(y), y);
            opaque += 1;
            bright += usize::from(luma(px) >= 160);
        }
    }
    if opaque == 0 {
        return None;
    }
    let (width, height) = (right - left + 1, bottom - top + 1);
    if width > MAX_REEL_PICTURE.0 || height > MAX_REEL_PICTURE.1 {
        return None;
    }
    let ground: u8 = if bright * 5 >= opaque { 0 } else { 255 };
    let mut grey = Vec::with_capacity(width * height);
    for row in p.pixels.chunks_exact(p.width * 4).skip(top).take(height) {
        for px in row.chunks_exact(4).skip(left).take(width) {
            let a = u32::from(px[3]);
            grey.push(((luma(px) * a + u32::from(ground) * (255 - a)) / 255) as u8);
        }
    }
    Some(Shown { index, width, height, ground, grey })
}

/// BT.601 luma of an RGBA pixel, 0 to 255.
fn luma(px: &[u8]) -> u32 {
    (299 * u32::from(px[0]) + 587 * u32::from(px[1]) + 114 * u32::from(px[2])) / 1000
}

/// An EBML element with an eight-byte size.
fn element(id: &[u8], body: &[u8]) -> Vec<u8> {
    let size = (body.len() as u64 | 1 << 56).to_be_bytes();
    [id, size.as_slice(), body].concat()
}

/// The EBML header, a segment of unknown size, its millisecond clock and
/// one track of uncompressed grey video.
fn matroska_head(width: usize, height: usize) -> Vec<u8> {
    let video = [element(&[0xb0], &(width as u32).to_be_bytes()), element(&[0xba], &(height as u32).to_be_bytes()), element(&[0x2e, 0xb5, 0x24], b"Y800")];
    let track =
        [element(&[0xd7], &[1]), element(&[0x73, 0xc5], &[1]), element(&[0x83], &[1]), element(&[0x86], b"V_UNCOMPRESSED"), element(&[0xe0], &video.concat())];
    let header = [element(&[0x42, 0x82], b"matroska"), element(&[0x42, 0x87], &[4]), element(&[0x42, 0x85], &[2])];
    [
        element(&[0x1a, 0x45, 0xdf, 0xa3], &header.concat()),
        vec![0x18, 0x53, 0x80, 0x67, 0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
        element(&[0x15, 0x49, 0xa9, 0x66], &element(&[0x2a, 0xd7, 0xb1], &1_000_000u32.to_be_bytes())),
        element(&[0x16, 0x54, 0xae, 0x6b], &element(&[0xae], &track.concat())),
    ]
    .concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> PictureText {
        PictureText::Read { text: text.into() }
    }

    /// What the run of texts `first..first + count` makes of `out`.
    fn read_run(out: &str, first: usize, count: usize) -> Vec<PictureText> {
        let command = Command { argv: vec![], shown: vec![], stdout: false, segment_list: None, attachments: false, written: vec![] };
        let mut texts = vec![PictureText::Empty; first + count];
        MenuTextRun { command, first, count, frame: false }.read(out.as_bytes(), &mut texts);
        texts
    }

    #[test]
    fn each_frames_text_is_its_own_and_a_missing_one_failed() {
        let out = "frame:0    pts:0       pts_time:0\nlavfi.ocr.text=01. The Man\n who Became\n\nframe:1    pts:1       pts_time:1\nlavfi.ocr.text=\n\
                   frame:3    pts:3       pts_time:3\nlavfi.ocr.text=第一話  怪獣\u{7}\n";
        assert_eq!(read_run(out, 0, 5), [read("01. The Man who Became"), PictureText::Empty, PictureText::Failed, read("第一話 怪獣"), PictureText::Failed]);
        assert_eq!(read_run("", 0, 1), [PictureText::Failed]);
        // More frames than asked for are dropped, and an earlier frame's
        // line inside a text is text.
        let odd = "frame:0 pts:0 pts_time:0\nlavfi.ocr.text=a\nframe:0 pts:0 pts_time:0\nframe:x\nframe:1 pts:1 pts_time:1\nlavfi.ocr.text=b\n";
        assert_eq!(read_run(odd, 0, 1), [read("a frame:0 pts:0 pts_time:0 frame:x")]);
    }

    #[test]
    fn a_reading_nothing_vouches_for_is_none() {
        let of = |text: &str, sure: &str| read_run(&format!("frame:0 pts:0 pts_time:0\nlavfi.ocr.text={text}\nlavfi.ocr.confidence={sure}\n"), 0, 1).remove(0);
        // Letters of a script it was not given, at any length.
        for (text, sure) in [("Fre PS", "38 77"), ("ea}", "33"), ("ing", "42"), ("Oh", "41"), ("wer oe ALA", "45 90 12"), ("one two", "50 59")] {
            assert_eq!(of(text, sure), PictureText::Empty, "{text}");
        }
        // One word it is sure of is enough, and a short text has only short ones.
        for (text, sure) in [("MAIN MENU", "72 54"), ("Play ALL", "20 96"), ("5.1", "96"), ("Up", "60"), ("第 話 a", "61 20 10"), ("PLAY", "")] {
            assert_eq!(of(text, sure), read(text), "{text}");
        }
        // Numbers for other words than these say what they do together.
        assert_eq!((of("LANGUAGES", "70 80"), of("LANGUAGES", "10 80")), (read("LANGUAGES"), PictureText::Empty));
        // What is printed after them is not the text's.
        let more =
            "frame:0 pts:0 pts_time:0\nlavfi.ocr.text=a b\n c\nlavfi.ocr.confidence=90 90 90 \nlavfi.other=x\nframe:1 pts:1 pts_time:1\nlavfi.ocr.text=d\n";
        assert_eq!(read_run(more, 0, 2), [read("a b c"), read("d")]);
    }

    #[test]
    fn the_edge_of_a_box_is_no_word() {
        let of = |text: &str| read_run(&format!("frame:0 pts:0 pts_time:0\nlavfi.ocr.text={text}\n"), 0, 1).remove(0);
        assert_eq!(of("| — PLAY ALL _ |"), read("PLAY ALL"));
        assert_eq!(of("Part 1 - The End"), read("Part 1 - The End"));
        assert_eq!(of("| |"), PictureText::Empty);
    }

    /// Areas are read side by side: their entries come in any order, and
    /// one of another run is not this one's.
    #[test]
    fn a_runs_texts_go_to_their_own_places() {
        let entry = |pts: usize, text: &str| format!("frame:0 pts:{pts} pts_time:0.1\nlavfi.ocr.text={text}\n");
        let out = [entry(4, "second"), entry(9, "not this run's"), entry(3, "first"), entry(1, "nor this")].concat();
        let texts = read_run(&out, 3, 3);
        assert_eq!(texts[..3], [PictureText::Empty, PictureText::Empty, PictureText::Empty], "another run's texts are left alone");
        assert_eq!(texts[3..], [read("first"), read("second"), PictureText::Failed]);
    }

    fn frame(areas: Vec<MenuArea>) -> MenuFrame {
        MenuFrame {
            at: 0,
            source: Source { format: SourceFormat::Mpeg, seek_cs: 0, probe: None, video_codec: None },
            time_ms: 0,
            width: 720,
            height: 480,
            areas,
        }
    }

    #[test]
    fn a_pass_past_its_bounds_is_refused() {
        let area = MenuArea { x: 700, y: 0, width: 20, height: 480 };
        let text = |pictures, frames| MenuText { pictures, reel_at: 0, language: MenuLanguage::En, frames };
        assert!(text(1, vec![]).within() && text(0, vec![frame(vec![area])]).within());
        assert!(!text(0, vec![]).within(), "nothing to read");
        assert!(!text(MAX_MENU_PICTURES as u16, vec![frame(vec![area])]).within());
        assert!(!text(1, vec![frame(vec![])]).within());
        assert!(!text(1, vec![frame(vec![area]); MAX_MENU_FRAMES + 1]).within());
        for (off, why) in [
            (MenuArea { x: 701, ..area }, "past the page's edge"),
            (MenuArea { width: 0, ..area }, "no width"),
            (MenuArea { y: u16::MAX, ..area }, "past any page"),
        ] {
            assert!(!text(0, vec![frame(vec![off])]).within(), "{why}");
        }
        assert!(!text(0, vec![MenuFrame { time_ms: MAX_MENU_FRAME_MS + 1, ..frame(vec![area]) }]).within());
        assert!(!text(0, vec![MenuFrame { width: 0, ..frame(vec![area]) }]).within());
    }

    #[test]
    fn a_reel_alone_travels_as_it_did() {
        let alone = MenuText { pictures: 1, reel_at: 0, language: MenuLanguage::En, frames: vec![] };
        assert_eq!(serde_json::to_string(&alone).unwrap(), r#"{"pictures":1,"language":"en"}"#);
        let both = MenuText { reel_at: 9, frames: vec![frame(vec![MenuArea { x: 1, y: 2, width: 3, height: 4 }])], ..alone };
        assert_eq!(serde_json::from_str::<MenuText>(&serde_json::to_string(&both).unwrap()).unwrap(), both);
    }

    #[test]
    fn text_is_cut_to_its_bound() {
        let out = format!("frame:0 pts:0 pts_time:0\nlavfi.ocr.text={}\n", "é".repeat(MAX_MENU_TEXT + 50));
        let texts = read_run(&out, 0, 1);
        assert_eq!(texts, [read(&"é".repeat(MAX_MENU_TEXT))]);
        assert!(texts[0].within());
        assert!(!read(&"a".repeat(MAX_MENU_TEXT + 1)).within() && !read("").within());
    }

    #[test]
    fn a_state_or_language_of_a_newer_peer_is_unknown() {
        assert_eq!(serde_json::from_str::<PictureText>(r#"{"state":"later","text":"x"}"#).unwrap(), PictureText::Unknown);
        assert_eq!(serde_json::to_string(&read("a")).unwrap(), r#"{"state":"read","text":"a"}"#);
        let spec: MenuText = serde_json::from_str(r#"{"pictures":1,"language":"tlh"}"#).unwrap();
        assert_eq!((spec.language, spec.language.tesseract()), (MenuLanguage::Unknown, "eng"));
    }

    #[test]
    fn every_language_reads_english_too() {
        let codes = ["cs", "da", "de", "el", "en", "es", "fi", "fr", "hu", "it", "ja", "ko", "nb", "nl", "pl", "pt", "ro", "ru", "sr", "sv", "tr", "uk", "zh"];
        for code in codes {
            let language = MenuLanguage::from_code(code);
            assert_ne!(language, MenuLanguage::Unknown, "{code}");
            assert_eq!(serde_json::to_string(&language).unwrap(), format!("\"{code}\""));
            assert!(language.tesseract().split('+').any(|l| l == "eng"), "{code}");
        }
        assert_eq!(MenuLanguage::from_code("NO"), MenuLanguage::Nb);
        assert_eq!(MenuLanguage::from_code("xx"), MenuLanguage::Unknown);
    }

    #[test]
    fn a_reel_leaves_out_what_cannot_be_read() {
        let blank = vec![0u8; 4 * 4 * 4];
        let mut dot = blank.clone();
        dot[4 * 5..4 * 6].copy_from_slice(&[255; 4]);
        let mut dark = blank.clone();
        dark[4 * 5..4 * 6].copy_from_slice(&[0, 0, 0, 255]);
        let tall = vec![255u8; 2 * 401 * 4];
        let p = |pixels, width, height| Rgba { width, height, pixels };
        let reel = Reel::of([p(&blank, 4, 4), p(&dot, 4, 4), p(&dot, 5, 4), p(&tall, 2, 401), p(&dark, 4, 4)]).unwrap();
        assert_eq!(reel.frames, [1, 4]);
        assert_eq!(reel.menu_text(MenuLanguage::Ja), MenuText { pictures: 2, reel_at: 0, language: MenuLanguage::Ja, frames: vec![] });
        // One pixel and its margins, 18 by 18: white on black, then black on white.
        let last = &reel.data[reel.data.len() - 18 * 18..];
        assert_eq!(last[8 * 18 + 8], 0);
        assert_eq!(last.iter().filter(|v| **v == 255).count(), 18 * 18 - 1);
        let one = Reel::of([p(&dot, 4, 4)]).unwrap().data;
        let frame = &one[one.len() - 18 * 18..];
        assert_eq!((frame[8 * 18 + 8], frame.iter().map(|v| usize::from(*v)).sum::<usize>()), (255, 255));
        assert_eq!(Reel::of([p(&blank, 4, 4)]), None);
    }
}
