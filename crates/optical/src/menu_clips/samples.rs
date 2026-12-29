//! The pieces of a disc's titles its early previews are made from
//! ([`scryer_transcode_link::early_previews`]), read straight from the disc
//! before a read has copied anything.
//!
//! They are read as the menu's clips are ([`super::helper`]): by the helper
//! program, started with [`SUBCOMMAND`] and the device, the disc's
//! fingerprint, an empty folder, where the start of a decrypted image of the
//! disc may lie, how many bytes the folder may take, and the library's
//! candidate paths. It is a process of its own, after the menu's, so a disc
//! without a menu has previews too; the library opens the disc once more for
//! it.
//!
//! The titles are the disc's as its navigation alone tells them, the long
//! ones first ([`plan`]), at most [`MAX_TITLES`]. For each, a few places are
//! picked ([`places`]): a little way into chapters where there are enough,
//! else evenly spread. At each place one window of the clip is read, decrypted, from
//! where its video can be decoded:
//! - A Blu-ray's: the play item the time falls in names the clip, whose
//!   information file has the last entry point before it
//!   ([`crate::access_points`]). From there [`BLURAY_WINDOW`].
//! - A DVD's: the cell the time falls in names the sectors, from as far into
//!   it as the time is. From there
//!   [`DVD_WINDOW`], which holds a few whole groups of pictures.
//!
//! The library knows no DVD. A DVD's titles are read as the disc has them, and
//! where they are scrambled through libdvdcss (`super::descrambled`). One
//! that does not descramble has none, but where the menu needed an image that
//! reaches so far.
//!
//! Each window is a file of its own in the folder, told of as one line of
//! JSON ([`Sampled`]) once it is whole. The worker removes it when it is done
//! with it, and there are never more than [`MAX_WAITING`]: the disc is not
//! read on until one is gone.
//!
//! A window whose picture shows nothing is asked to be made up for
//! ([`ask_another`]) before it is removed. One further on in the same chapter
//! is read then, before any other title's, up to [`TRIES`] at a place; the
//! last of them says so ([`TakenSample::last`]). So a still costs one window
//! of the disc, and `TRIES - 1` more at worst. The helper stays until nobody
//! can ask any more, at most [`LAST_WAIT`] from its last window.
use std::ffi::OsString;
use std::path::Path;
use std::pin::Pin;
use std::process::ExitCode;
use std::time::Duration;

use scryer_transcode_link::early_previews::{EarlyPreviewFault, MAX_PREVIEWS, MAX_SAMPLES, MissingPreview, PreviewFacts};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{CLOSE_BOUND, STOP_BOUND};
use crate::reader::child::{Ran, Recording, run_asked_to_end};

/// The worker's hidden first argument that starts the helper.
pub const SUBCOMMAND: &str = "early-previews-helper";

/// The folder of the windows, in the run's folder. Each one's name is its
/// number ([`TakenSample::file`]).
pub const SAMPLES_FOLDER: &str = "early-previews";

/// What a Blu-ray encrypts at once.
const UNIT_BYTES: u64 = 6144;
/// How much of a Blu-ray's clip is read for one still, in whole units: about
/// 8 MiB, two thirds of a second at an Ultra HD disc's highest rate. The first
/// picture is there from the first packet.
pub const BLURAY_WINDOW: u64 = (8 << 20) / UNIT_BYTES * UNIT_BYTES;
/// How much of a DVD's title is read for one still: at least 1.6 seconds at a
/// DVD's highest rate, and a group of pictures is about half of one.
pub const DVD_WINDOW: u64 = 2 << 20;
/// How many windows wait to be decoded at most: enough that the drive and the
/// decoding do not wait for each other.
pub const MAX_WAITING: u64 = 4;
/// How many windows are read for one still at most: the place itself, and two
/// spread over the rest of its chapter. A chapter that is dark at all three
/// is taken for a dark one.
pub const TRIES: u32 = 3;
/// The most a sampling tells of.
pub const MAX_SAMPLED: usize = MAX_PREVIEWS * TRIES as usize;
/// How long the helper waits at most, with nothing left to read, for the
/// windows that are being looked at: [`MAX_WAITING`] of them at half a minute
/// each.
pub const LAST_WAIT: Duration = Duration::from_secs(120);

const DONE: &str = "EARLY_PREVIEWS_DONE";
/// Before a [`Sampled`] as JSON.
const SAMPLE: &str = "EARLY_PREVIEW_SAMPLE ";

/// What came of one place in a title.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sampled {
    Taken(TakenSample),
    Missing(MissingPreview),
}

/// A window that was read, whole, in the folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakenSample {
    pub facts: PreviewFacts,
    /// Its name in the folder.
    pub file: u32,
    pub length: u64,
    pub stream: SampleStream,
    /// No other is read in its stead, whoever asks.
    pub last: bool,
}

/// What asks for another window in the stead of window `file`, by its being
/// in the folder.
fn asked_name(file: u32) -> String {
    format!("{file}.another")
}

/// Ask for another window in the stead of window `file` in `folder`, one
/// further on in its chapter. It is for whoever looks at the windows, before
/// that one is removed.
pub fn ask_another(folder: &Path, file: u32) -> std::io::Result<()> {
    std::fs::File::create_new(folder.join(asked_name(file))).map(drop)
}

/// What a window is a piece of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SampleStream {
    /// A Blu-ray's transport stream.
    Transport,
    /// A DVD's program stream.
    Program,
}

/// How the reading of a disc's samples ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SamplesEnd {
    /// What ended it before every place was tried; `None` when all were.
    pub ended: Option<EarlyPreviewFault>,
    /// The end of what the helper wrote to standard error, for the log only.
    pub said: String,
}

impl SamplesEnd {
    pub(super) fn of(ended: EarlyPreviewFault) -> Self {
        Self { ended: Some(ended), said: String::new() }
    }
}

pub type Sampling = Pin<Box<dyn Future<Output = SamplesEnd> + Send>>;

/// What a line of the helper's output says.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Said {
    Sampled(Sampled),
    /// It is over; what ended it early, if anything did.
    Ended(Option<EarlyPreviewFault>),
}

/// What a line of its output says, if it says anything. The library may
/// write there too.
fn said(line: &str) -> Option<Said> {
    let line = line.trim_end_matches(['\r', '\n']);
    if line == DONE {
        return Some(Said::Ended(None));
    }
    if let Some(json) = line.strip_prefix(SAMPLE) {
        let sampled: Sampled = serde_json::from_str(json).ok()?;
        let good = match &sampled {
            Sampled::Taken(taken) => taken.facts.is_valid() && (1..=BLURAY_WINDOW.max(DVD_WINDOW)).contains(&taken.length),
            Sampled::Missing(missing) => (missing.sample as usize) < MAX_SAMPLES,
        };
        return good.then_some(Said::Sampled(sampled));
    }
    EarlyPreviewFault::ALL.iter().find(|fault| fault.code() == line).map(|fault| Said::Ended(Some(fault.clone())))
}

/// Run the helper as `cmd` for `bound` at most. Its windows go to the folder
/// `into`, which is made for it, and what it tells of them to `found`.
pub(super) async fn sampled(
    cmd: tokio::process::Command,
    recording: Option<Recording>,
    bound: Duration,
    into: &Path,
    found: mpsc::Sender<Sampled>,
    cancel: &CancellationToken,
) -> SamplesEnd {
    if tokio::fs::create_dir(into).await.is_err() {
        return SamplesEnd::of(EarlyPreviewFault::HelperFailed);
    }
    let stop = cancel.child_token();
    let (told, mut ended) = tokio::sync::watch::channel(None);
    let (mut heard, mut overfull) = (0, false);
    let (ran, text) = {
        let running = run_asked_to_end(cmd, recording, Some(STOP_BOUND), &stop, |line| match said(line) {
            Some(Said::Sampled(sampled)) => {
                heard += 1;
                overfull |= heard > MAX_SAMPLED || found.try_send(sampled).is_err();
            }
            Some(Said::Ended(end)) => {
                told.send_if_modified(|told| {
                    let first = told.is_none();
                    if first {
                        *told = Some(end);
                    }
                    first
                });
            }
            None => {}
        });
        tokio::pin!(running);
        let closing = async {
            tokio::select! {
                ended = async { ended.wait_for(Option::is_some).await.is_ok() } => {
                    if ended {
                        tokio::time::sleep(CLOSE_BOUND).await;
                    }
                }
                () = tokio::time::sleep(bound) => {}
            }
        };
        tokio::select! {
            ran = &mut running => ran,
            () = closing => {
                stop.cancel();
                running.await
            }
        }
    };
    let end = told.borrow().clone();
    let ended = match (end, ran) {
        _ if cancel.is_cancelled() => Some(EarlyPreviewFault::Stopped),
        _ if overfull => Some(EarlyPreviewFault::HelperFailed),
        (Some(end), _) => end,
        (None, Ran::Cancelled) => Some(EarlyPreviewFault::TimedOut),
        (None, Ran::NotStarted | Ran::Overlong | Ran::Exited(_)) => Some(EarlyPreviewFault::HelperFailed),
    };
    SamplesEnd { ended, said: text }
}

/// Run the helper with the arguments after [`SUBCOMMAND`].
pub fn main(args: impl Iterator<Item = OsString>) -> ExitCode {
    use crate::decrypt::started;
    let (end, disc) = if started::own() { sample_to_folder(args) } else { (Err(EarlyPreviewFault::HelperFailed), None) };
    let code = match &end {
        Ok(()) => {
            super::helper::say(DONE);
            ExitCode::SUCCESS
        }
        Err(fault) => {
            super::helper::say(fault.code());
            ExitCode::FAILURE
        }
    };
    // Closing the disc comes after it is said.
    drop(disc);
    started::end();
    code
}

/// Sample into the named folder, giving back what must still be closed.
fn sample_to_folder(mut args: impl Iterator<Item = OsString>) -> (Result<(), EarlyPreviewFault>, Option<crate::decrypt::library::Mmbd>) {
    use std::path::PathBuf;

    use mediaprobe::DiscReader;

    use super::descrambled::is_dvd;
    use super::device;
    use super::helper::{Overlaid, from_hex, say};
    use crate::decrypt::library::Mmbd;

    let mut asked = || {
        let drive = PathBuf::from(args.next()?);
        let fingerprint = args.next()?.to_str().and_then(from_hex)?;
        let into = PathBuf::from(args.next()?);
        let image = std::fs::File::open(args.next()?).ok();
        let room = args.next()?.to_str()?.parse().ok()?;
        Some((drive, fingerprint, into, image, room))
    };
    let Some((drive, fingerprint, into, image, room)) = asked() else { return (Err(EarlyPreviewFault::HelperFailed), None) };
    let libraries: Vec<PathBuf> = args.map(PathBuf::from).collect();
    let disc = device::open_descrambled(&drive).and_then(|(disc, dvd)| Ok((DiscReader::open(Overlaid::new(disc, image)?, 0)?, dvd)));
    let disc = match disc {
        Ok((disc, dvd)) => {
            dvd.set(is_dvd(&disc));
            disc
        }
        Err(e) => {
            eprintln!("the disc could not be opened: {:?}", crate::unread::io_fault(&e));
            return (Err(EarlyPreviewFault::DiscUnreadable), None);
        }
    };
    let open = || Mmbd::open(&libraries, &drive).inspect_err(|fault| eprintln!("the library did not open the disc: {fault:?}"));
    let tell = |sampled: &Sampled| {
        // Its JSON is one line: it has no text but codes.
        if let Ok(json) = serde_json::to_string(sampled) {
            say(&format!("{SAMPLE}{json}"));
        }
    };
    // A stop ends the process.
    let out = Out { folder: &into, room, create: device::create, tell: &tell, stopped: &|| false };
    sample(disc, fingerprint, |disc| device::navigation(&drive, disc), open, &out)
}

pub(super) use sampling::*;

mod sampling {
    use std::cell::RefCell;
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::fs::File;
    use std::io::{self, Read, Seek, Write};
    use std::ops::Range;
    use std::rc::Rc;
    use std::time::Instant;

    use mediaprobe::{DiscReader, DiscTitle};
    use scryer_transcode_link::early_previews::MAX_TITLES;
    use scryer_transcode_link::menu_clips::MenuClipsFault;
    use scryer_transcode_link::messages::PassEnd;
    use scryer_transcode_link::navigation::Navigation;

    use super::super::helper::{not_written, refused};
    use super::*;
    use crate::DiscFolder;
    use crate::access_points::{AccessPoint, access_points};
    use crate::decrypt::{Decrypting, Decryptor, OpenFault, RangeFault, UNIT};
    use crate::device_folder::Folder;
    use crate::dvd_sectors::{SECTOR, is_scrambled, title_set};
    use crate::menu::probe_navigation;
    use crate::navigation;

    /// How long a title is that is taken for an episode or a film, and comes
    /// before the shorter ones.
    const LONG_TITLE_SECS: f64 = 600.0;
    /// A title has a still for each stretch of this length, up to
    /// [`MAX_SAMPLES`].
    const SECS_A_SAMPLE: f64 = 10.0;
    /// Chapters are worth more than an even spread from this many on.
    const FEWEST_CHAPTERS: usize = 3;
    /// How much of a title's start and end is passed over: this part of its
    /// length each. They tell no titles apart.
    const PASSED_OVER: f64 = 0.02;
    /// How far into a chapter its still is taken: past a fade from black and a
    /// title card, and still at what the chapter starts with. Half way into a
    /// shorter chapter than twice this.
    const INTO_CHAPTER_SECS: f64 = 30.0;
    /// Tries at a place that lie closer together than this show the same, and
    /// are not worth a read: there is one then.
    const LEAST_STEP_SECS: f64 = 2.0;
    /// How far a time may lie before a cell or a play item and still be its
    /// start: sums of seconds are not exact.
    const ROUNDING_SECS: f64 = 0.001;
    /// How often it is seen whether a window is gone, once there are enough.
    const WAIT_STEP: Duration = Duration::from_millis(20);
    /// How much of a DVD's title is read at a time.
    const PIECE_SECTORS: u64 = 32;
    const CLOCK: f64 = 45_000.0;
    const PACKET: u64 = 192;
    const _: () = assert!(UNIT_BYTES == UNIT as u64);

    /// Where a sampling puts its windows, and who hears of it.
    pub(crate) struct Out<'a> {
        /// An empty folder of its own.
        pub(crate) folder: &'a Path,
        /// The most bytes it may put there.
        pub(crate) room: u64,
        /// Makes a new file, to be written and read.
        pub(crate) create: fn(&Path) -> io::Result<File>,
        pub(crate) tell: &'a dyn Fn(&Sampled),
        pub(crate) stopped: &'a dyn Fn() -> bool,
    }

    /// A place in a title.
    #[derive(Debug, Clone, Copy, PartialEq)]
    struct Place {
        /// Seconds from the title's start.
        at: f64,
        /// Where what it stands for ends: its chapter, or the way to the next
        /// place.
        until: f64,
        /// The chapter it lies in, counted from 1, if it was picked for one.
        chapter: Option<u32>,
    }

    impl Place {
        /// How far apart its tries are.
        fn step(&self) -> f64 {
            (self.until - self.at) / f64::from(TRIES)
        }

        fn tries(&self) -> u32 {
            if self.step() < LEAST_STEP_SECS { 1 } else { TRIES }
        }

        /// Where try `number` is, counted from 0; always before its end.
        fn of_try(&self, number: u32) -> f64 {
            self.at + self.step() * f64::from(number)
        }
    }

    /// The places to sample in `title`, which is `length` seconds long, in
    /// the order they lie in it: [`INTO_CHAPTER_SECS`] into chapters spread
    /// over it when there are [`FEWEST_CHAPTERS`], and else as many places as it is long
    /// enough for, evenly spread. Never its start.
    fn places(title: &DiscTitle, length: f64) -> Vec<Place> {
        // Bounded, so the conversion does not cut anything off.
        let count = (length / SECS_A_SAMPLE).clamp(1.0, MAX_SAMPLES as f64) as usize;
        let within = length * PASSED_OVER..=length * (1.0 - PASSED_OVER);
        let mut chapters: Vec<Place> = (1..)
            .zip(&title.chapters)
            .filter(|(_, chapter)| within.contains(&chapter.start_seconds))
            .map(|(number, chapter)| Place { at: chapter.start_seconds, until: length, chapter: Some(number) })
            .collect();
        chapters.dedup_by(|a, b| a.at <= b.at);
        // Each lasts to the next one that starts, one passed over too.
        let mut next = title.chapters.iter().map(|chapter| chapter.start_seconds).peekable();
        for place in &mut chapters {
            while next.next_if(|start| *start <= place.at).is_some() {}
            place.until = next.peek().map_or(length, |start| start.min(length));
            place.at += INTO_CHAPTER_SECS.min((place.until - place.at) / 2.0);
        }
        if count >= FEWEST_CHAPTERS && chapters.len() >= FEWEST_CHAPTERS {
            let (of, count) = (chapters.len(), count.min(chapters.len()));
            return (0..count).filter_map(|n| chapters.get((2 * n + 1) * of / (2 * count)).copied()).collect();
        }
        let at = |n: usize| length * n as f64 / (count + 1) as f64;
        (1..=count).map(|n| Place { at: at(n), until: at(n + 1), chapter: None }).collect()
    }

    /// A title to sample.
    struct Planned<'a> {
        title: &'a DiscTitle,
        number: u32,
        part: Option<u32>,
        length: f64,
        places: Vec<Place>,
    }

    /// The titles to sample, in this order: those of [`LONG_TITLE_SECS`] and
    /// more, those among them that play what is offered in parts, and the
    /// shorter ones; each as the disc has them. And whether some were left
    /// for being past [`MAX_TITLES`].
    fn plan(titles: &[DiscTitle]) -> (Vec<Planned<'_>>, bool) {
        let in_parts: HashSet<&str> = titles.iter().filter_map(|title| title.part_of.as_ref()).map(|part| part.title_id.as_str()).collect();
        let mut plan: Vec<Planned<'_>> = titles
            .iter()
            .filter_map(|title| {
                // A Blu-ray's `00001`, a part of it `00001.2`, a DVD's `1`.
                let (number, part) = match title.id.split_once('.') {
                    Some((number, part)) => (number, Some(part.parse::<u32>().ok().filter(|part| *part > 0)?)),
                    None => (title.id.as_str(), None),
                };
                let length = title.duration_seconds.filter(|length| length.is_finite() && *length > 0.0)?;
                Some(Planned { title, number: number.parse().ok()?, part, length, places: vec![] })
            })
            .collect();
        plan.sort_by_key(|planned| match planned.length >= LONG_TITLE_SECS {
            true => u8::from(in_parts.contains(planned.title.id.as_str())),
            false => 2,
        });
        let left = plan.len() > MAX_TITLES;
        plan.truncate(MAX_TITLES);
        plan.iter_mut().for_each(|planned| planned.places = places(planned.title, planned.length));
        (plan, left)
    }

    /// Which segment of `title` plays `at` seconds in, and how far into the
    /// segment that is.
    fn locate(title: &DiscTitle, at: f64) -> Option<(usize, f64)> {
        let at = at + ROUNDING_SECS;
        let mut start = 0.0;
        for (index, segment) in title.segments.iter().enumerate() {
            let length = (segment.out_seconds - segment.in_seconds).max(0.0);
            if at < start + length {
                return Some((index, at - start));
            }
            start += length;
        }
        None
    }

    /// The last of `points` whose packet is one of `packets` and that is
    /// shown at `time` or before, or else the first of them.
    fn point_before(points: &[AccessPoint], packets: &Range<u64>, time: u32) -> Option<AccessPoint> {
        let from = points.partition_point(|point| u64::from(point.packet) < packets.start);
        let to = points.partition_point(|point| u64::from(point.packet) < packets.end);
        let within = points.get(from..to)?;
        within.iter().rfind(|point| point.time_45k <= time).or(within.first()).copied()
    }

    /// What is read for one still.
    #[derive(Debug, PartialEq, Eq)]
    enum Window {
        /// Bytes of a Blu-ray's clip, whole units of it.
        Clip { path: String, bytes: Range<u64> },
        /// Sectors of the title video of a DVD's title set.
        Sectors { set: u8, sectors: Range<u64> },
    }

    impl Window {
        fn stream(&self) -> SampleStream {
            match self {
                Self::Clip { .. } => SampleStream::Transport,
                Self::Sectors { .. } => SampleStream::Program,
            }
        }
    }

    /// Why a window was not read.
    enum Unsampled {
        /// This place gives none; another one may.
        Here(EarlyPreviewFault),
        /// None will.
        All(EarlyPreviewFault),
    }

    /// The disc's stream files, and where to look in them.
    struct Clips<'a, R, D, O> {
        navigation: &'a Navigation<'a>,
        disc: Decrypting<R, D, O>,
        /// Each stream file by its path in upper case: as the navigation has
        /// it, and its length.
        listed: HashMap<String, (String, u64)>,
        /// The entry points of the clip looked at last, by its path.
        points: Option<(String, Option<Vec<AccessPoint>>)>,
    }

    impl<R: Read + Seek, D: Decryptor, O: FnMut() -> Result<D, OpenFault>> Clips<'_, R, D, O> {
        /// The window for the picture `at` seconds into `title`.
        fn window(&mut self, title: &DiscTitle, at: f64) -> Result<Window, EarlyPreviewFault> {
            let (index, offset) = locate(title, at).ok_or(EarlyPreviewFault::NoAccessPoint)?;
            let segment = title.segments.get(index).ok_or(EarlyPreviewFault::NoAccessPoint)?;
            if let Some(cell) = segment.dvd_cell {
                let set = title_set(&segment.path).ok_or(EarlyPreviewFault::NoAccessPoint)?;
                let (first, end) = (u64::from(cell.first_sector), u64::from(cell.last_sector) + 1);
                let sectors = end.checked_sub(first).filter(|n| *n > 0).ok_or(EarlyPreviewFault::NoAccessPoint)?;
                let window = DVD_WINDOW / SECTOR as u64;
                // One may be asked for at a cell's start.
                let into = if offset <= 2.0 * ROUNDING_SECS { 0.0 } else { offset / (segment.out_seconds - segment.in_seconds) };
                let start = (first + (sectors as f64 * into.clamp(0.0, 1.0)) as u64).min(end.saturating_sub(window)).max(first);
                return Ok(Window::Sectors { set, sectors: start..end.min(start + window) });
            }
            let item = title.play_items.get(index).ok_or(EarlyPreviewFault::NoAccessPoint)?;
            let (path, length) = self.listed.get(&segment.path.to_ascii_uppercase()).cloned().ok_or(EarlyPreviewFault::ClipNotFound)?;
            // The packets of the item, where the clip's information tells them.
            let packets = match (item.byte_offset, item.byte_length) {
                (Some(from), Some(length)) => from / PACKET..from.saturating_add(length) / PACKET,
                _ => 0..length / PACKET,
            };
            // A time within a title, so its ticks fit.
            let time = item.in_time_45k.saturating_add((offset * CLOCK) as u32);
            let points = self.points(&segment.path, length / PACKET).ok_or(EarlyPreviewFault::NoAccessPoint)?;
            let point = point_before(points, &packets, time).ok_or(EarlyPreviewFault::NoAccessPoint)?;
            let start = u64::from(point.packet) * PACKET / UNIT_BYTES * UNIT_BYTES;
            let bytes = start..(start + BLURAY_WINDOW).min(length / UNIT_BYTES * UNIT_BYTES);
            if bytes.is_empty() { Err(EarlyPreviewFault::ClipNotFound) } else { Ok(Window::Clip { path, bytes }) }
        }

        /// The entry points of the clip at `path`, which has this many
        /// `packets`; `None` when its information file has none that hold
        /// together.
        fn points(&mut self, path: &str, packets: u64) -> Option<&[AccessPoint]> {
            if self.points.as_ref().is_none_or(|(of, _)| of != path) {
                let information = path.to_ascii_uppercase().replace("BDMV/STREAM/", "BDMV/CLIPINF/").replace(".M2TS", ".CLPI");
                let index = self.navigation.entries.iter().position(|entry| entry.path.eq_ignore_ascii_case(&information));
                let points = index.and_then(|index| self.navigation.contents(index)).and_then(|bytes| access_points(bytes, packets));
                self.points = Some((path.to_owned(), points));
            }
            self.points.as_ref()?.1.as_deref()
        }

        /// Write what `window` names to `file`; how many bytes that was.
        fn copy(&mut self, window: &Window, file: &mut File) -> Result<u64, Unsampled> {
            let mut written = Ok(());
            let mut length = 0;
            let mut put = |piece: &[u8]| {
                if written.is_ok() {
                    written = file.write_all(piece);
                    length += piece.len() as u64;
                }
            };
            match window {
                Window::Clip { path, bytes } => self.disc.range(path, bytes.clone(), &mut put).map_err(|fault| unsampled(&fault, false))?,
                Window::Sectors { set, sectors } => self.sectors(*set, sectors.clone(), &mut put)?,
            }
            match written.map_err(not_written) {
                Ok(()) => Ok(length),
                Err(MenuClipsFault::NoRoom) => Err(Unsampled::All(EarlyPreviewFault::NoRoom)),
                Err(_) => Err(Unsampled::All(EarlyPreviewFault::HelperFailed)),
            }
        }

        /// Hand the `sectors` of the title video of `set` to `take`, as the
        /// disc gives them. A scrambled one ends it.
        fn sectors(&self, set: u8, sectors: Range<u64>, mut take: impl FnMut(&[u8])) -> Result<(), Unsampled> {
            let sector = SECTOR as u64;
            let mut piece = Vec::new();
            let mut at = sectors.start;
            // The files of the set are one after the other.
            let mut before = 0;
            for file in 1..=9 {
                let Some((path, length)) = self.listed.get(&format!("VIDEO_TS/VTS_{set:02}_{file}.VOB")) else { break };
                let end = before + length / sector;
                while (before..end.min(sectors.end)).contains(&at) {
                    let count = (end.min(sectors.end) - at).min(PIECE_SECTORS);
                    piece.resize(count as usize * SECTOR, 0);
                    self.disc.read(path, (at - before) * sector, &mut piece).map_err(|fault| unsampled(&fault, true))?;
                    if piece.as_chunks::<SECTOR>().0.iter().any(is_scrambled) {
                        return Err(Unsampled::Here(EarlyPreviewFault::Scrambled));
                    }
                    take(&piece);
                    at += count;
                }
                before = end;
            }
            if at < sectors.end { Err(Unsampled::Here(EarlyPreviewFault::ClipNotFound)) } else { Ok(()) }
        }
    }

    fn unsampled(fault: &RangeFault, dvd: bool) -> Unsampled {
        match fault {
            // A drive may refuse a scrambled DVD's sectors.
            fault if dvd && refused(fault) => Unsampled::Here(EarlyPreviewFault::Scrambled),
            RangeFault::NotOnDisc | RangeFault::NotWholeUnits => Unsampled::Here(EarlyPreviewFault::ClipNotFound),
            RangeFault::DiscUnreadable(_) => Unsampled::Here(EarlyPreviewFault::ClipUnreadable),
            RangeFault::DecryptFailed { .. } | RangeFault::SyncLost { .. } => Unsampled::Here(EarlyPreviewFault::DecryptFailed),
            RangeFault::Open(OpenFault::LibraryMissing) => Unsampled::All(EarlyPreviewFault::LibraryMissing),
            RangeFault::Open(OpenFault::LibraryNotLoaded) => Unsampled::All(EarlyPreviewFault::LibraryNotLoaded),
            RangeFault::Open(OpenFault::NotOpened(_)) => Unsampled::All(EarlyPreviewFault::DiscNotOpened),
            RangeFault::HelperEnded => Unsampled::All(EarlyPreviewFault::HelperFailed),
        }
    }

    /// Read the samples of the titles of `disc`, which must be the one with
    /// this `fingerprint`, into the folder of `out`; how that ended, and the
    /// opened decryptor, for the caller to close. `open` is called at most
    /// once, for the first of a Blu-ray. `navigation_of` is the folder the
    /// disc's navigation is taken from, as for the menu's clips.
    pub(crate) fn sample<R: Read + Seek + 'static, F: DiscFolder, D: Decryptor>(
        disc: DiscReader<R>,
        fingerprint: [u8; 32],
        navigation_of: impl FnOnce(Folder<R>) -> F,
        open: impl FnMut() -> Result<D, OpenFault>,
        out: &Out<'_>,
    ) -> (Result<(), EarlyPreviewFault>, Option<D>) {
        let disc = Rc::new(RefCell::new(disc));
        let frame = match navigation::encode(&navigation_of(Folder(disc.clone())), Some(fingerprint), out.stopped) {
            Ok(frame) => frame,
            Err(unread) => {
                let fault = match unread.end {
                    PassEnd::PassDiscChanged => EarlyPreviewFault::DiscChanged,
                    PassEnd::PassCancelled => EarlyPreviewFault::Stopped,
                    _ => EarlyPreviewFault::DiscUnreadable,
                };
                return (Err(fault), None);
            }
        };
        let Ok(navigation) = navigation::decode(&frame) else { return (Err(EarlyPreviewFault::DiscUnreadable), None) };
        let streams = navigation.entries.iter().filter(|entry| scryer_transcode_command::disc_stream_file(&entry.path));
        let listed: HashMap<_, _> = streams.map(|entry| (entry.path.to_ascii_uppercase(), (entry.path.clone(), entry.length))).collect();
        let by_path = listed.values().cloned().collect();
        let mut clips = Clips { navigation: &navigation, disc: Decrypting::new(disc, by_path, open), listed, points: None };
        let end = sample_titles(&mut clips, out);
        (end, clips.disc.into_decryptor())
    }

    /// A window to read.
    #[derive(Clone, Copy)]
    struct Try<'a> {
        planned: &'a Planned<'a>,
        place: Place,
        sample: u32,
        /// Which one at its place, counted from 0.
        number: u32,
    }

    impl Try<'_> {
        fn is_last(&self) -> bool {
            self.number + 1 >= self.place.tries()
        }
    }

    /// The windows in the folder that somebody is to look at.
    struct Waiting<'a> {
        folder: &'a Path,
        windows: Vec<(u32, Try<'a>)>,
        /// What is to be read in the stead of those that showed nothing.
        again: VecDeque<Try<'a>>,
    }

    impl Waiting<'_> {
        /// See which are gone, and whether another was asked for.
        fn settle(&mut self) {
            let Self { folder, windows, again } = self;
            windows.retain(|(file, of)| {
                let waits = folder.join(file.to_string()).exists();
                if !waits && !of.is_last() && folder.join(asked_name(*file)).exists() {
                    again.push_back(Try { number: of.number + 1, ..*of });
                }
                waits
            });
        }
    }

    fn sample_titles<R: Read + Seek, D: Decryptor, O: FnMut() -> Result<D, OpenFault>>(
        clips: &mut Clips<'_, R, D, O>,
        out: &Out<'_>,
    ) -> Result<(), EarlyPreviewFault> {
        let titles = probe_navigation(clips.navigation).map(|disc| disc.titles).unwrap_or_default();
        let (plan, left) = plan(&titles);
        if plan.is_empty() {
            return Err(EarlyPreviewFault::NoTitles);
        }
        let most = (out.room / BLURAY_WINDOW.max(DVD_WINDOW)).min(MAX_WAITING) as usize;
        if most == 0 {
            return Err(EarlyPreviewFault::NoRoom);
        }
        let mut firsts = plan.iter().flat_map(|planned| {
            let places = (0..).zip(&planned.places);
            places.map(move |(sample, place)| Try { planned, place: *place, sample, number: 0 })
        });
        let (mut waiting, mut file) = (Waiting { folder: out.folder, windows: Vec::new(), again: VecDeque::new() }, 0);
        let mut read_all: Option<Instant> = None;
        loop {
            if (out.stopped)() {
                return Err(EarlyPreviewFault::Stopped);
            }
            waiting.settle();
            if waiting.windows.len() >= most {
                std::thread::sleep(WAIT_STEP);
                continue;
            }
            let Some(next) = waiting.again.pop_front().or_else(|| firsts.next()) else {
                if waiting.windows.is_empty() || read_all.get_or_insert_with(Instant::now).elapsed() >= LAST_WAIT {
                    break;
                }
                std::thread::sleep(WAIT_STEP);
                continue;
            };
            read_all = None;
            if let Some(told) = read_one(clips, &next, file, out)? {
                (out.tell)(&Sampled::Taken(told));
                waiting.windows.push((file, next));
                file += 1;
            }
        }
        if left { Err(EarlyPreviewFault::TitleLimit) } else { Ok(()) }
    }

    /// Read the window `of` to the file of this number, or tell why there is
    /// none. An error ends the sampling.
    fn read_one<R: Read + Seek, D: Decryptor, O: FnMut() -> Result<D, OpenFault>>(
        clips: &mut Clips<'_, R, D, O>,
        of: &Try<'_>,
        file: u32,
        out: &Out<'_>,
    ) -> Result<Option<TakenSample>, EarlyPreviewFault> {
        let Planned { title, number, part, length, places } = of.planned;
        let millis = |seconds: f64| (seconds * 1000.0) as u64;
        let missing = |fault| {
            (out.tell)(&Sampled::Missing(MissingPreview { title: *number, part: *part, sample: of.sample, fault }));
            Ok(None)
        };
        let place = of.place.of_try(of.number);
        let window = match clips.window(title, place) {
            Ok(window) => window,
            Err(fault) => return missing(fault),
        };
        let at = out.folder.join(file.to_string());
        let mut to = (out.create)(&at).map_err(|_| EarlyPreviewFault::HelperFailed)?;
        let copied = clips.copy(&window, &mut to);
        // Nobody else opens it while it is open here.
        drop(to);
        match copied {
            Ok(length_read) => {
                let facts = PreviewFacts {
                    title: *number,
                    part: *part,
                    sample: of.sample,
                    samples: places.len() as u32,
                    at_ms: millis(place),
                    length_ms: millis(*length),
                    chapter: of.place.chapter,
                };
                Ok(Some(TakenSample { facts, file, length: length_read, stream: window.stream(), last: of.is_last() }))
            }
            Err(unsampled) => {
                // Its own, made above.
                let _ = std::fs::remove_file(&at);
                match unsampled {
                    Unsampled::Here(fault) => missing(fault),
                    Unsampled::All(fault) => Err(fault),
                }
            }
        }
    }

    #[cfg(all(test, unix))]
    mod tests {
        use std::cell::{Cell, RefCell};
        use std::io::Cursor;
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU32, Ordering};

        use super::*;
        use crate::iso_fixture::iso;
        use crate::menu_clips::descrambled::stand::{Does, drive};
        use crate::menu_fixture::{DvdTitle, TITLE_UNITS, dvd_title_video, dvd_titles_disc, scrambled, titles_disc};

        /// Clear clips, but for the one it cannot decrypt.
        struct Stand {
            fails: Option<u32>,
        }

        impl Decryptor for Stand {
            fn decrypt(&mut self, clip: u32, _: u64, _: &mut [u8; UNIT]) -> bool {
                self.fails != Some(clip)
            }

            fn alive(&mut self) -> bool {
                true
            }
        }

        struct Into(PathBuf);

        impl Into {
            fn new() -> Self {
                static MADE: AtomicU32 = AtomicU32::new(0);
                let at = std::env::temp_dir().join(format!("scryer-txc-samples-{}-{}", std::process::id(), MADE.fetch_add(1, Ordering::Relaxed)));
                let _ = std::fs::remove_dir_all(&at);
                std::fs::create_dir(&at).unwrap();
                Self(at)
            }

            fn names(&self) -> Vec<PathBuf> {
                let mut names: Vec<_> = std::fs::read_dir(&self.0).unwrap().map(|entry| entry.unwrap().path()).collect();
                names.sort();
                names
            }
        }

        impl Drop for Into {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        fn create(path: &Path) -> io::Result<File> {
            std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(path)
        }

        const ROOM: u64 = 1 << 30;

        /// Sample the disc of `files` by `out`.
        fn sampled(files: &[(&str, Vec<u8>)], open: Result<Option<u32>, OpenFault>, out: &Out<'_>) -> Result<(), EarlyPreviewFault> {
            let image = iso(files);
            sampled_from(&image, Cursor::new(image.clone()), open, out)
        }

        /// [`sampled`], from `drive`, which has the disc `image` in it.
        fn sampled_from<R: Read + Seek + 'static>(
            image: &[u8],
            drive: R,
            open: Result<Option<u32>, OpenFault>,
            out: &Out<'_>,
        ) -> Result<(), EarlyPreviewFault> {
            let disc = DiscReader::open(Cursor::new(image.to_vec()), 0).unwrap();
            let frame = navigation::encode(&Folder(Rc::new(RefCell::new(disc))), None, &|| false).unwrap();
            let fingerprint = navigation::decode(&frame).unwrap().fingerprint;
            sample(DiscReader::open(drive, 0).unwrap(), fingerprint, |disc| disc, || open.map(|fails| Stand { fails }), out).0
        }

        /// What came of a disc whose windows are each taken at once, with
        /// their bytes.
        fn all(files: &[(&str, Vec<u8>)], open: Result<Option<u32>, OpenFault>) -> (Result<(), EarlyPreviewFault>, Vec<(Sampled, Vec<u8>)>) {
            let image = iso(files);
            all_from(&image, Cursor::new(image.clone()), open)
        }

        /// [`all`], from `drive`, which has the disc `image` in it.
        fn all_from<R: Read + Seek + 'static>(
            image: &[u8],
            drive: R,
            open: Result<Option<u32>, OpenFault>,
        ) -> (Result<(), EarlyPreviewFault>, Vec<(Sampled, Vec<u8>)>) {
            let (into, told) = (Into::new(), RefCell::new(Vec::new()));
            let tell = |sampled: &Sampled| {
                let bytes = match sampled {
                    Sampled::Taken(taken) => {
                        let at = into.0.join(taken.file.to_string());
                        let bytes = std::fs::read(&at).unwrap();
                        assert_eq!(bytes.len() as u64, taken.length);
                        std::fs::remove_file(at).unwrap();
                        bytes
                    }
                    Sampled::Missing(_) => vec![],
                };
                told.borrow_mut().push((sampled.clone(), bytes));
            };
            let end = sampled_from(image, drive, open, &Out { folder: &into.0, room: ROOM, create, tell: &tell, stopped: &|| false });
            assert!(into.names().is_empty());
            (end, told.into_inner())
        }

        fn title_of(sampled: &Sampled) -> u32 {
            match sampled {
                Sampled::Taken(taken) => taken.facts.title,
                Sampled::Missing(missing) => missing.title,
            }
        }

        fn unit_at(bytes: &[u8]) -> u32 {
            u32::from_be_bytes(bytes[188..192].try_into().unwrap())
        }

        #[test]
        fn a_blu_rays_titles_are_sampled_at_chapters_or_evenly_the_long_ones_first() {
            let (end, told) = all(&titles_disc(), Ok(None));
            assert_eq!(end, Ok(()));
            let mut order: Vec<u32> = told.iter().map(|(sampled, _)| title_of(sampled)).filter(|title| *title >= 20).collect();
            assert_eq!(told[0].0, told.iter().find(|(sampled, _)| title_of(sampled) == 20).unwrap().0, "an episode comes first");
            order.dedup();
            assert_eq!(order, [20, 21, 22]);
            let of = |title: u32| -> Vec<(PreviewFacts, u64, u32, SampleStream)> {
                let taken = told.iter().filter(|(sampled, _)| title_of(sampled) == title).map(|(sampled, bytes)| match sampled {
                    Sampled::Taken(taken) => (taken.facts, taken.length, unit_at(bytes), taken.stream),
                    Sampled::Missing(missing) => panic!("{missing:?}"),
                });
                taken.collect()
            };
            // The unit the last entry point before `at` seconds of the clip
            // starts, and how much there is from there.
            let window = |at: f64| {
                let unit = (at * CLOCK) as usize / 45_056 * TITLE_UNITS;
                (((720 * TITLE_UNITS - unit) as u64 * UNIT_BYTES).min(BLURAY_WINDOW), unit as u32, SampleStream::Transport)
            };
            let expected = |facts: PreviewFacts, at: f64| {
                let (length, unit, stream) = window(at);
                (facts, length, unit, stream)
            };
            // Half a minute into chapters 2 to 7; the clip is played from its
            // first second.
            let chapters = (0..6_u32).map(|n| {
                let at = f64::from(n + 1) * 100.0 + 30.0;
                let facts =
                    PreviewFacts { title: 20, part: None, sample: n, samples: 6, at_ms: (at * 1000.0) as u64, length_ms: 700_000, chapter: Some(n + 2) };
                expected(facts, at + 1.0)
            });
            assert_eq!(of(20), chapters.collect::<Vec<_>>());
            let even = |title: u32, length: f64, samples: u32| -> Vec<_> {
                let each = (0..samples).map(|n| {
                    let at = length * f64::from(n + 1) / f64::from(samples + 1);
                    let facts =
                        PreviewFacts { title, part: None, sample: n, samples, at_ms: (at * 1000.0) as u64, length_ms: (length * 1000.0) as u64, chapter: None };
                    expected(facts, at)
                });
                each.collect()
            };
            assert_eq!(of(21), even(21, 650.0, 6));
            assert_eq!(of(22), even(22, 20.0, 2));
        }

        /// The window that showed nothing is made up for by later ones of its
        /// chapter, as often as it is asked but no more than there are tries,
        /// and nothing else of the disc is read again.
        #[test]
        fn a_window_that_shows_nothing_is_made_up_for_further_on() {
            for (dark, places) in [(1, vec![130_000, 153_333]), (9, vec![130_000, 153_333, 176_666])] {
                let (into, told) = (Into::new(), RefCell::new(Vec::new()));
                let tell = |sampled: &Sampled| {
                    let Sampled::Taken(taken) = sampled else { panic!("{sampled:?}") };
                    let mut told = told.borrow_mut();
                    let unit = unit_at(&std::fs::read(into.0.join(taken.file.to_string())).unwrap());
                    told.push((taken.clone(), unit));
                    let first = |taken: &TakenSample| (taken.facts.title, taken.facts.sample) == (20, 0);
                    if first(taken) && told.iter().filter(|(taken, _)| first(taken)).count() <= dark {
                        ask_another(&into.0, taken.file).unwrap();
                    }
                    std::fs::remove_file(into.0.join(taken.file.to_string())).unwrap();
                };
                assert_eq!(sampled(&titles_disc(), Ok(None), &Out { folder: &into.0, room: ROOM, create, tell: &tell, stopped: &|| false }), Ok(()));
                let told = told.into_inner();
                let of_first: Vec<_> = told.iter().filter(|(taken, _)| (taken.facts.title, taken.facts.sample) == (20, 0)).collect();
                assert_eq!(of_first.iter().map(|(taken, _)| taken.facts.at_ms).collect::<Vec<_>>(), places);
                assert!(of_first.iter().all(|(taken, _)| taken.facts.chapter == Some(2) && taken.last == (taken.facts.at_ms == 176_666)));
                assert!(of_first.windows(2).all(|two| two[0].1 < two[1].1), "from further on in the clip");
                // At once: the title is finished before the next one.
                assert_eq!(told[1].0.facts.at_ms, 153_333);
                let others: HashSet<_> = told.iter().map(|(taken, _)| (taken.facts.title, taken.facts.sample)).collect();
                assert_eq!(told.len(), others.len() + places.len() - 1);
            }
        }

        /// In a chapter too short for that, half way; and one that ends the
        /// title lasts as long as it.
        #[test]
        fn a_place_lies_in_its_chapter_at_every_try() {
            let mut title = probe(&titles_disc()).into_iter().find(|title| title.id == "00020").unwrap();
            for (chapter, start) in title.chapters.iter_mut().zip([0.0, 100.0, 110.0, 113.0, 113.0, 600.0]) {
                chapter.start_seconds = start;
            }
            title.chapters.truncate(6);
            let places = places(&title, 700.0);
            let of: Vec<_> = places.iter().map(|place| (place.chapter.unwrap(), place.at, place.until, place.tries())).collect();
            assert_eq!(of, [(2, 105.0, 110.0, 1), (3, 111.5, 113.0, 1), (4, 143.0, 600.0, 3), (6, 630.0, 700.0, 3)]);
            assert!(places.iter().all(|place| place.of_try(place.tries() - 1) < place.until));
        }

        #[test]
        fn a_title_that_cannot_be_read_leaves_the_others() {
            let missing = |told: &[(Sampled, Vec<u8>)], title: u32| -> Vec<Option<EarlyPreviewFault>> {
                let of = told.iter().filter(|(sampled, _)| title_of(sampled) == title);
                of.map(|(sampled, _)| match sampled {
                    Sampled::Taken(_) => None,
                    Sampled::Missing(missing) => Some(missing.fault.clone()),
                })
                .collect()
            };
            let (end, told) = all(&titles_disc(), Ok(Some(21)));
            assert_eq!(end, Ok(()));
            assert_eq!(missing(&told, 21), vec![Some(EarlyPreviewFault::DecryptFailed); 6]);
            assert_eq!([missing(&told, 20), missing(&told, 22)], [vec![None; 6], vec![None; 2]]);
            // Nothing says where its pictures start.
            let files: Vec<_> = titles_disc().into_iter().filter(|(path, _)| *path != "BDMV/CLIPINF/00020.clpi").collect();
            let (end, told) = all(&files, Ok(None));
            assert_eq!(end, Ok(()));
            assert_eq!(missing(&told, 20), vec![Some(EarlyPreviewFault::NoAccessPoint); 6]);
            assert_eq!(missing(&told, 21), vec![None; 6]);
        }

        #[test]
        fn a_disc_the_library_does_not_open_ends_it() {
            for (open, fault) in [
                (OpenFault::LibraryMissing, EarlyPreviewFault::LibraryMissing),
                (OpenFault::LibraryNotLoaded, EarlyPreviewFault::LibraryNotLoaded),
                (OpenFault::NotOpened(None), EarlyPreviewFault::DiscNotOpened),
            ] {
                let (end, told) = all(&titles_disc(), Err(open));
                assert_eq!((end, told.len()), (Err(fault), 0));
            }
        }

        #[test]
        fn a_stop_ends_it_and_leaves_what_was_told() {
            let (into, told) = (Into::new(), Cell::new(0));
            let tell = |_: &Sampled| told.set(told.get() + 1);
            let out = Out { folder: &into.0, room: ROOM, create, tell: &tell, stopped: &|| told.get() == 2 };
            assert_eq!(sampled(&titles_disc(), Ok(None), &out), Err(EarlyPreviewFault::Stopped));
            assert_eq!((told.get(), into.names().len()), (2, 2));
        }

        #[test]
        fn no_more_windows_wait_than_there_is_room_for() {
            for (room, most) in [(ROOM, MAX_WAITING as usize), (2 * BLURAY_WINDOW + 1, 2)] {
                let (into, told, seen) = (Into::new(), Cell::new(0), Cell::new(0));
                let tell = |_: &Sampled| {
                    told.set(told.get() + 1);
                    seen.set(seen.get().max(into.names().len()));
                };
                // Asked while it waits, too: one is done with then, and when
                // nothing more is told of.
                let before = Cell::new(u32::MAX);
                let stopped = || {
                    let names = into.names();
                    if names.len() >= most || (before.replace(told.get()) == told.get() && !names.is_empty()) {
                        std::fs::remove_file(&names[0]).unwrap();
                    }
                    false
                };
                let out = Out { folder: &into.0, room, create, tell: &tell, stopped: &stopped };
                assert_eq!(sampled(&titles_disc(), Ok(None), &out), Ok(()));
                assert_eq!(seen.get(), most);
                assert!(told.get() >= 14);
            }
            let into = Into::new();
            let none = Out { folder: &into.0, room: BLURAY_WINDOW - 1, create, tell: &|_| {}, stopped: &|| false };
            assert_eq!(sampled(&titles_disc(), Ok(None), &none), Err(EarlyPreviewFault::NoRoom));
        }

        #[test]
        fn a_dvds_title_is_sampled_by_its_cells_unless_it_is_scrambled() {
            let cells: Vec<(u32, u32)> = (0..30).map(|n| (n * 10, n * 10 + 9)).collect();
            let video = dvd_title_video(&[10; 30]);
            let disc = |video: &[u8]| {
                // The files part inside a cell that is sampled.
                all(
                    &dvd_titles_disc(&[DvdTitle { cells: &cells, still: false }], video, &[155, 145])
                        .iter()
                        .map(|(path, bytes)| (path.as_str(), bytes.clone()))
                        .collect::<Vec<_>>(),
                    Err(OpenFault::LibraryMissing),
                )
            };
            let (end, told) = disc(&video);
            assert_eq!(end, Ok(()));
            assert_eq!(told.len(), 3);
            // A cell and chapter a second, so half of one into it; its cell is
            // shorter than a window and read whole.
            for ((n, cell), (sampled, bytes)) in (0..).zip([5_u32, 15, 25]).zip(&told) {
                let facts = PreviewFacts {
                    title: 1,
                    part: None,
                    sample: n,
                    samples: 3,
                    at_ms: u64::from(cell) * 1000 + 500,
                    length_ms: 30_000,
                    chapter: Some(cell + 1),
                };
                assert_eq!(*sampled, Sampled::Taken(TakenSample { facts, file: n, length: 10 * SECTOR as u64, stream: SampleStream::Program, last: true }));
                let at = cell as usize * 10 * SECTOR;
                assert!(bytes[..] == video[at..at + 10 * SECTOR], "cell {cell}");
            }
            let (end, told) = disc(&scrambled(&video));
            assert_eq!(end, Ok(()));
            let scrambled = |sample| Sampled::Missing(MissingPreview { title: 1, part: None, sample, fault: EarlyPreviewFault::Scrambled });
            assert_eq!(told.into_iter().map(|(sampled, _)| sampled).collect::<Vec<_>>(), [0, 1, 2].map(scrambled));
        }

        #[test]
        fn a_scrambled_dvds_titles_are_sampled_through_the_library() {
            let cells: Vec<(u32, u32)> = (0..30).map(|n| (n * 10, n * 10 + 9)).collect();
            let video = dvd_title_video(&[10; 30]);
            let image = |video: &[u8]| {
                let files = dvd_titles_disc(&[DvdTitle { cells: &cells, still: false }], video, &[155, 145]);
                iso(&files.iter().map(|(path, bytes)| (path.as_str(), bytes.clone())).collect::<Vec<_>>())
            };
            let (clear, disc) = (image(&video), image(&scrambled(&video)));
            let title = (clear.windows(video.len()).position(|w| w == video).unwrap() / SECTOR) as u64;
            let sampled = |does| {
                let (drive, asked) = drive(Cursor::new(disc.clone()), &disc, &clear, does);
                (all_from(&disc, drive, Err(OpenFault::LibraryMissing)), asked)
            };
            // Each window, one of them in both files, is what the clear disc's is.
            let ((end, told), asked) = sampled(Does::Right);
            assert_eq!((end, told.len()), (Ok(()), 3));
            for (cell, (sampled, bytes)) in [5_usize, 15, 25].into_iter().zip(&told) {
                assert!(matches!(sampled, Sampled::Taken(_)));
                let at = cell * 10 * SECTOR;
                assert!(bytes[..] == video[at..at + 10 * SECTOR], "cell {cell}");
            }
            // The set's titles have one key, taken where the first file starts.
            assert_eq!((asked.opened.get(), &*asked.keys.borrow()), (1, &vec![title]));
            let missing = |sample| Sampled::Missing(MissingPreview { title: 1, part: None, sample, fault: EarlyPreviewFault::Scrambled });
            for does in [Does::NotOpen, Does::SayClear, Does::FindNoKey, Does::Nothing, Does::FailToRead] {
                let ((end, told), asked) = sampled(does);
                assert_eq!(end, Ok(()));
                assert_eq!(told.into_iter().map(|(sampled, _)| sampled).collect::<Vec<_>>(), [0, 1, 2].map(missing), "{does:?}");
                assert_eq!(asked.opened.get(), 1);
            }
        }

        #[test]
        fn only_so_many_titles_are_sampled() {
            let mut title = probe(&titles_disc()).into_iter().find(|title| title.id == "00020").unwrap();
            let mut titles = Vec::new();
            for n in 0..MAX_TITLES + 5 {
                title.id = format!("{n:05}");
                titles.push(title.clone());
            }
            let (kept, left) = plan(&titles);
            assert!(left && kept.len() == MAX_TITLES);
            assert!(kept.iter().all(|planned| planned.places.len() == MAX_SAMPLES));
            assert!(!plan(&titles[..MAX_TITLES]).1);
        }

        #[test]
        fn a_playlist_of_parts_comes_after_them() {
            let title = probe(&titles_disc()).into_iter().find(|title| title.id == "00020").unwrap();
            let part = |n: u32| DiscTitle {
                id: format!("00020.{n}"),
                part_of: Some(mediaprobe::DiscTitlePart { title_id: title.id.clone(), item: n }),
                ..title.clone()
            };
            let titles = [title.clone(), part(1), part(2)];
            let (plan, _) = plan(&titles);
            assert_eq!(plan.iter().map(|planned| (planned.number, planned.part)).collect::<Vec<_>>(), [(20, Some(1)), (20, Some(2)), (20, None)]);
        }

        fn probe(files: &[(&str, Vec<u8>)]) -> Vec<DiscTitle> {
            let files: Vec<_> = files.iter().map(|(path, bytes)| (path.to_string(), bytes.clone())).collect();
            let frame = crate::menu_fixture::navigation_frame(&files).unwrap();
            probe_navigation(&navigation::decode(&frame).unwrap()).unwrap().titles
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_says_what_the_helper_said_and_no_other_does() {
        let facts = PreviewFacts { title: 1, part: None, sample: 0, samples: 2, at_ms: 1, length_ms: 2, chapter: None };
        let taken = |length| Sampled::Taken(TakenSample { facts, file: 3, length, stream: SampleStream::Program, last: false });
        let missing = |sample| Sampled::Missing(MissingPreview { title: 1, part: Some(2), sample, fault: EarlyPreviewFault::Scrambled });
        let line = |sampled: &Sampled| format!("{SAMPLE}{}\n", serde_json::to_string(sampled).unwrap());
        for sampled in [taken(1), taken(BLURAY_WINDOW), missing(0)] {
            assert_eq!(said(&line(&sampled)), Some(Said::Sampled(sampled)));
        }
        for sampled in [taken(0), taken(BLURAY_WINDOW + 1), missing(MAX_SAMPLES as u32)] {
            assert_eq!(said(&line(&sampled)), None);
        }
        assert_eq!(said("EARLY_PREVIEWS_DONE\r\n"), Some(Said::Ended(None)));
        for fault in EarlyPreviewFault::ALL {
            assert_eq!(said(fault.code()), Some(Said::Ended(Some(fault.clone()))));
        }
        for other in ["", "EARLY_PREVIEW_NEWER", "EARLY_PREVIEW_SAMPLE {", "the library's own words"] {
            assert_eq!(said(other), None);
        }
    }
}
