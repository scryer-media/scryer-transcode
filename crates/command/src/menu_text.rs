//! The text on a disc menu's buttons, read by ffmpeg's `ocr` filter
//! (Tesseract) in Scryer's own ffmpeg build.
//!
//! The core draws the buttons and hands them over as one source, a [`Reel`]:
//! a Matroska file of grey frames, one picture each. The worker reads every
//! frame in one ffmpeg run ([`crate::translate_menu_text`]) and reports one
//! [`PictureText`] per frame ([`read_menu_text`]). The text is what a
//! recogniser made of a picture on an untrusted disc: it is bounded and
//! cleaned here, and is only ever compared, never obeyed.

use serde::{Deserialize, Serialize};

use crate::SourceFormat;

/// The most pictures one pass reads.
pub const MAX_MENU_PICTURES: usize = 512;
/// The longest text kept of one picture, in characters.
pub const MAX_MENU_TEXT: usize = 200;
/// The most of ffmpeg's output read: past any [`MAX_MENU_PICTURES`]
/// pictures of [`MAX_MENU_TEXT`] characters.
pub const MAX_MENU_TEXT_OUTPUT: usize = 2 << 20;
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
/// [`Reel`], its source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MenuText {
    /// The reel's frames, 1 to [`MAX_MENU_PICTURES`].
    pub pictures: u16,
    #[serde(default)]
    pub language: MenuLanguage,
}

/// What was read of one picture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PictureText {
    /// Its text on one line, at most [`MAX_MENU_TEXT`] characters.
    Read { text: String },
    /// No text was found in it.
    Empty,
    /// It was not read: ffmpeg gave no answer for it.
    Failed,
    /// A state a newer worker reports that this build does not know.
    #[serde(other)]
    Unknown,
}

impl PictureText {
    /// `text` on one line without control characters, cut to
    /// [`MAX_MENU_TEXT`].
    fn of(text: &str) -> Self {
        let line = text.split(|c: char| c.is_whitespace() || c.is_control()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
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

/// Each of `pictures` frames' text in [`crate::translate_menu_text`]'s output. A
/// frame's entry is a `frame:N ...` line, then `lavfi.ocr.text=` and the
/// text, which may run over several lines. A frame line counts only when it
/// names the next frame, so text that looks like one is text.
pub fn read_menu_text(out: &[u8], pictures: u16) -> Vec<PictureText> {
    let out = String::from_utf8_lossy(&out[..out.len().min(MAX_MENU_TEXT_OUTPUT)]);
    let mut texts: Vec<Option<String>> = vec![None; usize::from(pictures)];
    let mut current: Option<usize> = None;
    for line in out.lines() {
        if let Some(n) = frame_line(line)
            && current.is_none_or(|c| n > c)
        {
            current = Some(n);
            continue;
        }
        let Some(slot) = current.and_then(|n| texts.get_mut(n)) else { continue };
        match (slot.as_mut(), line.strip_prefix("lavfi.ocr.text=")) {
            (None, Some(first)) => *slot = Some(first.to_string()),
            (None, None) => {}
            (Some(text), _) => {
                text.push(' ');
                text.push_str(line);
            }
        }
    }
    texts.into_iter().map(|t| t.map_or(PictureText::Failed, |t| PictureText::of(&t))).collect()
}

/// The frame number of a `metadata` frame line: `frame:3    pts:3000    pts_time:3`.
fn frame_line(line: &str) -> Option<usize> {
    let mut parts = line.split_ascii_whitespace();
    let n = parts.next()?.strip_prefix("frame:")?.parse().ok()?;
    let pts = parts.next()?.starts_with("pts:") && parts.next()?.starts_with("pts_time:");
    (pts && parts.next().is_none()).then_some(n)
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

    /// The pass that reads it.
    pub fn menu_text(&self, language: MenuLanguage) -> MenuText {
        MenuText { pictures: self.frames.len() as u16, language }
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

    #[test]
    fn each_frames_text_is_its_own_and_a_missing_one_failed() {
        let out = "frame:0    pts:0       pts_time:0\nlavfi.ocr.text=01. The Man\n who Became\n\nframe:1    pts:1000    pts_time:1\nlavfi.ocr.text=\n\
                   frame:3    pts:3000    pts_time:3\nlavfi.ocr.text=第一話  怪獣\u{7}\n";
        assert_eq!(
            read_menu_text(out.as_bytes(), 5),
            [read("01. The Man who Became"), PictureText::Empty, PictureText::Failed, read("第一話 怪獣"), PictureText::Failed]
        );
        assert_eq!(read_menu_text(b"", 1), [PictureText::Failed]);
        // More frames than asked for are dropped, and an earlier frame's
        // line inside a text is text.
        let odd = "frame:0 pts:0 pts_time:0\nlavfi.ocr.text=a\nframe:0 pts:0 pts_time:0\nframe:x\nframe:1 pts:1 pts_time:1\nlavfi.ocr.text=b\n";
        assert_eq!(read_menu_text(odd.as_bytes(), 1), [read("a frame:0 pts:0 pts_time:0 frame:x")]);
    }

    #[test]
    fn text_is_cut_to_its_bound() {
        let out = format!("frame:0 pts:0 pts_time:0\nlavfi.ocr.text={}\n", "é".repeat(MAX_MENU_TEXT + 50));
        let texts = read_menu_text(out.as_bytes(), 1);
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
        assert_eq!(reel.menu_text(MenuLanguage::Ja), MenuText { pictures: 2, language: MenuLanguage::Ja });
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
