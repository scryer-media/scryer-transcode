//! A walk as lines of text, so that the pages can be made again without
//! walking. For this example alone: it says what the pages are made from and
//! no more. Paths, counts and how a fault ended the program are left out.
//!
//! Fields are divided by tabs. `map` has the lists of the whole map; each
//! `screen` is followed by its labels, what lies at the bottom first, and
//! its `key`s.

use std::fmt::{Debug, Write as _};
use std::rc::Rc;
use std::str::FromStr;

use scryer_transcode_bdj::{
    KeyLed, KeySelected, KeyWait, Label, Labelled, MenuMap, MenuScreen, MenuStep, Played, Rect, RemoteKey, RunEnd, StreamChoice, Untried, Usage, WalkFault,
    WalkFaultKind, WalkStop,
};

/// The keys a walk presses.
const KEYS: [RemoteKey; 7] = [RemoteKey::Up, RemoteKey::Down, RemoteKey::Left, RemoteKey::Right, RemoteKey::Enter, RemoteKey::Popup, RemoteKey::TopMenu];
const STOPS: [WalkStop; 4] = [WalkStop::Depth, WalkStop::Screens, WalkStop::Instructions, WalkStop::Cancelled];
const UNTRIED: [Untried; 4] = [Untried::Depth, Untried::Instructions, Untried::Cancelled, Untried::Strayed];
const ESCAPED: [(char, &str); 4] = [('%', "%25"), ('\t', "%09"), ('\n', "%0A"), ('\r', "%0D")];

fn list<T>(of: &[T], one: impl Fn(&T) -> String) -> String {
    of.iter().map(one).collect::<Vec<_>>().join(";")
}

fn maybe<T>(of: Option<T>, one: impl Fn(T) -> String) -> String {
    of.map_or("-".to_owned(), one)
}

fn number<T: ToString>(of: T) -> String {
    of.to_string()
}

fn debug<T: Debug>(of: T) -> String {
    format!("{of:?}")
}

fn area(of: &Rect) -> String {
    format!("{},{},{},{}", of.x, of.y, of.width, of.height)
}

fn escaped(text: &str) -> String {
    text.chars().map(|c| ESCAPED.iter().find(|(plain, _)| *plain == c).map_or(c.to_string(), |(_, code)| (*code).to_owned())).collect()
}

pub fn write(map: &MenuMap) -> String {
    let mut out = String::new();
    let strayed: Vec<usize> =
        map.faults.iter().filter_map(|fault| if let WalkFaultKind::Strayed { screen } = fault.kind { Some(screen) } else { None }).collect();
    let ended = map.faults.len() - strayed.len();
    let stopped = maybe(map.stopped, debug);
    let _ = writeln!(
        out,
        "map\t{}\t{}\t{stopped}\t{}\t{ended}",
        list(&map.startup, ToString::to_string),
        list(&map.background, ToString::to_string),
        list(&strayed, ToString::to_string)
    );
    for screen in &map.screens {
        let MenuScreen { width, height, title, more_labels, .. } = screen;
        let (playing, untried) = (maybe(screen.playing, number), maybe(screen.untried, debug));
        let _ = writeln!(out, "screen\t{width}\t{height}\t{title}\t{playing}\t{more_labels}\t{untried}\t{}", list(&screen.highlighted, ToString::to_string));
        for Labelled { label, place, seen } in &screen.labels {
            let _ = match label {
                Label::Text { text, is_cut, size, color, alpha } => write!(out, "text\t{}\t{is_cut}\t{size}\t{color}\t{alpha}", escaped(text)),
                Label::Image { name, source, alpha, xor } => write!(out, "image\t{}\t{}\t{alpha}\t{xor}", escaped(name), area(source)),
                Label::Fill { color, alpha } => write!(out, "fill\t{color}\t{alpha}"),
            };
            let _ = writeln!(out, "\t{}\t{}", area(place), list(seen, area));
        }
        for MenuStep { key, wait, plays, more_plays, led } in &screen.steps {
            let plays = list(plays, |play| format!("{},{},{},{}", play.playlist, play.title, maybe(play.play_item, number), maybe(play.mark, number)));
            let led = match led {
                KeyLed::Screen(to) => format!("Screen\t{to}"),
                KeyLed::Woke(to) => format!("Woke\t{to}"),
                KeyLed::OtherTitle(to) => format!("OtherTitle\t{to}"),
                KeyLed::Stayed | KeyLed::Playback | KeyLed::Ended | KeyLed::Unrecorded | KeyLed::Cancelled => format!("{led:?}\t-"),
            };
            let _ = writeln!(out, "key\t{key:?}\t{wait:?}\t{plays}\t{more_plays}\t{led}");
        }
    }
    out
}

/// The fields of a line, taken one after the other.
struct Fields<'a>(std::str::Split<'a, char>);

impl<'a> Fields<'a> {
    fn text(&mut self) -> Option<&'a str> {
        self.0.next()
    }

    fn number<T: FromStr>(&mut self) -> Option<T> {
        self.text()?.parse().ok()
    }

    fn list<T>(&mut self, one: impl Fn(&str) -> Option<T>) -> Option<Vec<T>> {
        self.text()?.split(';').filter(|part| !part.is_empty()).map(one).collect()
    }

    fn numbers<T: FromStr>(&mut self) -> Option<Vec<T>> {
        self.list(|part| part.parse().ok())
    }

    fn maybe<T: FromStr>(&mut self) -> Option<Option<T>> {
        optional(self.text()?)
    }

    /// One of `all`, by its name.
    fn named<T: Debug + Copy>(&mut self, all: &[T]) -> Option<T> {
        let name = self.text()?;
        all.iter().find(|one| format!("{one:?}") == name).copied()
    }

    fn maybe_named<T: Debug + Copy>(&mut self, all: &[T]) -> Option<Option<T>> {
        let name = self.text()?;
        if name == "-" { Some(None) } else { all.iter().find(|one| format!("{one:?}") == name).copied().map(Some) }
    }

    fn escaped(&mut self) -> Option<Rc<str>> {
        let text = self.text()?.to_owned();
        Some(ESCAPED.iter().rev().fold(text, |text, (plain, code)| text.replace(code, &plain.to_string())).into())
    }
}

fn optional<T: FromStr>(text: &str) -> Option<Option<T>> {
    if text == "-" { Some(None) } else { text.parse().ok().map(Some) }
}

fn rect(text: &str) -> Option<Rect> {
    let mut sides = text.split(',').map(|side| side.parse().ok());
    Some(Rect { x: sides.next()??, y: sides.next()??, width: sides.next()??, height: sides.next()?? })
}

fn play(text: &str) -> Option<Played> {
    let mut parts = text.split(',');
    Some(Played {
        playlist: parts.next()?.parse().ok()?,
        title: parts.next()?.parse().ok()?,
        play_item: optional(parts.next()?)?,
        mark: optional(parts.next()?)?,
        // Kept maps are for the pages, which do not use it.
        choice: StreamChoice::default(),
        selected: KeySelected::default(),
    })
}

/// What [`write`] wrote; `None` for anything else.
pub fn read(text: &str) -> Option<MenuMap> {
    let mut lines = text.lines();
    let mut head = Fields(lines.next()?.split('\t'));
    if head.text()? != "map" {
        return None;
    }
    let (startup, background, stopped) = (head.numbers()?, head.numbers()?, head.maybe_named(&STOPS)?);
    let strayed = head.numbers()?.into_iter().map(|screen| WalkFaultKind::Strayed { screen });
    let ended = std::iter::repeat_n(WalkFaultKind::Ended(RunEnd::Finished), head.number()?);
    // What keys led to a fault is not kept; that there were any matters.
    let faults = strayed.chain(ended).map(|kind| WalkFault { keys: vec![RemoteKey::Enter], kind }).collect();
    let mut screens: Vec<MenuScreen> = Vec::new();
    for line in lines {
        let mut fields = Fields(line.split('\t'));
        let label = match fields.text()? {
            "screen" => {
                screens.push(MenuScreen {
                    width: fields.number()?,
                    height: fields.number()?,
                    title: fields.number()?,
                    playing: fields.maybe()?,
                    labels: Vec::new(),
                    more_labels: fields.number()?,
                    untried: fields.maybe_named(&UNTRIED)?,
                    highlighted: fields.numbers()?,
                    steps: Vec::new(),
                });
                continue;
            }
            "key" => {
                let (key, wait) = (fields.named(&KEYS)?, fields.named(&[KeyWait::Rest, KeyWait::Long])?);
                let (plays, more_plays) = (fields.list(play)?, fields.number()?);
                let led = match fields.text()? {
                    "Screen" => KeyLed::Screen(fields.number()?),
                    "Woke" => KeyLed::Woke(fields.number()?),
                    "OtherTitle" => KeyLed::OtherTitle(fields.number()?),
                    "Stayed" => KeyLed::Stayed,
                    "Playback" => KeyLed::Playback,
                    "Ended" => KeyLed::Ended,
                    "Unrecorded" => KeyLed::Unrecorded,
                    "Cancelled" => KeyLed::Cancelled,
                    _ => return None,
                };
                screens.last_mut()?.steps.push(MenuStep { key, wait, plays, more_plays, led });
                continue;
            }
            "text" => {
                Label::Text { text: fields.escaped()?, is_cut: fields.number()?, size: fields.number()?, color: fields.number()?, alpha: fields.number()? }
            }
            "image" => Label::Image { name: fields.escaped()?, source: rect(fields.text()?)?, alpha: fields.number()?, xor: fields.number()? },
            "fill" => Label::Fill { color: fields.number()?, alpha: fields.number()? },
            _ => return None,
        };
        screens.last_mut()?.labels.push(Labelled { label, place: rect(fields.text()?)?, seen: fields.list(rect)? });
    }
    Some(MenuMap {
        playlists: Vec::new(),
        startup,
        background,
        unreached: Vec::new(),
        other_titles: Vec::new(),
        faults,
        stopped,
        untried: screens.iter().filter(|screen| screen.untried.is_some()).count(),
        screens,
        tries: 0,
        missing: Vec::new(),
        refused: Vec::new(),
        usage: Usage::default(),
    })
}
