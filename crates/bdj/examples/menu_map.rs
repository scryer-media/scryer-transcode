//! Prints what the Java menu of a disc folder can play.
//!
//! `menu_map <disc folder>` walks the menu and prints its screens, with what
//! each key does on them, and the ways to each playlist. `--labels <number>`
//! says how many of the things on a screen are printed. With `--script "wait 15; right;
//! enter; wait 5"` it runs those steps and prints what happened. With
//! `--budget <instructions>` the walk stops after that much work.

use scryer_transcode_bdj::{
    DiscEntry, DiscTree, EntryKind, EventKind, KeyLed, KeyWait, Label, Labelled, Limits, Machine, MenuKey, MenuScreen, Played, ReadFault, RemoteKey, RunEnd,
    Usage, WalkFaultKind, WalkLimits, walk_menu,
};
use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;

/// A disc folder. Links are not followed.
struct Folder(PathBuf);

impl DiscTree for Folder {
    fn stat(&self, path: &str) -> Option<EntryKind> {
        let mut at = self.0.clone();
        let mut kind = EntryKind::Directory;
        for part in path.split('/').filter(|part| !part.is_empty()) {
            at.push(part);
            let found = std::fs::symlink_metadata(&at).ok()?;
            kind = if found.is_dir() {
                EntryKind::Directory
            } else if found.is_file() {
                EntryKind::File { size: found.len() }
            } else {
                return None;
            };
        }
        Some(kind)
    }

    fn read(&self, path: &str) -> Result<Vec<u8>, ReadFault> {
        let Some(EntryKind::File { size }) = self.stat(path) else { return Err(ReadFault) };
        let file = std::fs::File::open(self.0.join(path)).map_err(|_| ReadFault)?;
        let mut data = Vec::new();
        file.take(size).read_to_end(&mut data).map_err(|_| ReadFault)?;
        Ok(data)
    }

    fn list(&self, path: &str) -> Vec<DiscEntry> {
        let Some(EntryKind::Directory) = self.stat(path) else { return Vec::new() };
        let Ok(entries) = std::fs::read_dir(self.0.join(path)) else { return Vec::new() };
        let mut found: Vec<DiscEntry> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_str()?.to_string();
                let kind = self.stat(&format!("{path}/{name}"))?;
                Some(DiscEntry { name, kind })
            })
            .collect();
        found.sort_by(|one, other| one.name.cmp(&other.name));
        found
    }
}

fn key(name: &str) -> Option<RemoteKey> {
    Some(match name {
        "up" => RemoteKey::Up,
        "down" => RemoteKey::Down,
        "left" => RemoteKey::Left,
        "right" => RemoteKey::Right,
        "enter" => RemoteKey::Enter,
        "popup" => RemoteKey::Popup,
        "menu" => RemoteKey::TopMenu,
        "red" => RemoteKey::Red,
        "green" => RemoteKey::Green,
        "yellow" => RemoteKey::Yellow,
        "blue" => RemoteKey::Blue,
        "play" => RemoteKey::Play,
        "stop" => RemoteKey::Stop,
        _ => return name.parse().ok().map(RemoteKey::Digit),
    })
}

fn seconds(ns: u64) -> f64 {
    ns as f64 / 1e9
}

/// A thing on a screen, marked when it belongs to the chosen item.
fn print_label(is_chosen: bool, labelled: &Labelled) {
    let Labelled { label, place, seen } = labelled;
    let what = if is_chosen { "chosen" } else { "shown" };
    let part = match seen.as_slice() {
        [all] if all == place => String::new(),
        parts => parts.iter().map(|part| format!(", seen {},{} {}x{}", part.x, part.y, part.width, part.height)).collect(),
    };
    let at = format!("at {},{} {}x{}{part}", place.x, place.y, place.width, place.height);
    match label {
        Label::Text { text, is_cut, size, color, alpha } => {
            let more = if *is_cut { "..." } else { "" };
            println!("      {what}: {text:?}{more} size {size} #{color:06x} alpha {alpha} {at}");
        }
        Label::Image { name, source, alpha, xor } => {
            println!("      {what}: {name} [{},{} {}x{}] alpha {alpha} xor {xor:06x} {at}", source.x, source.y, source.width, source.height);
        }
        Label::Fill { color, alpha } => println!("      {what}: #{color:06x} alpha {alpha} {at}"),
    }
}

fn pressed(key: RemoteKey, wait: KeyWait) -> String {
    match wait {
        KeyWait::Rest => format!("{key:?}"),
        KeyWait::Long => format!("{key:?} after a while"),
    }
}

fn print_screen(number: usize, screen: &MenuScreen, most: usize) {
    println!("screen {number}: {}x{}, title {}, over {:?}", screen.width, screen.height, screen.title, screen.playing);
    // The chosen item first, when not everything is printed.
    let mut order: Vec<usize> = (0..screen.labels.len()).collect();
    if order.len() > most {
        order.sort_by_key(|at| !screen.highlighted.contains(at));
    }
    for at in order.iter().take(most) {
        print_label(screen.highlighted.contains(at), &screen.labels[*at]);
    }
    let more = screen.labels.len().saturating_sub(most) + screen.more_labels;
    if more > 0 {
        println!("      and {more} more");
    }
    for step in &screen.steps {
        let mut leads: Vec<String> = step
            .plays
            .iter()
            .map(|Played { playlist, title, play_item, mark, choice, selected }| {
                format!("plays {playlist:05} (title {title}, item {play_item:?}, mark {mark:?}, {choice:?}, {selected:?})")
            })
            .collect();
        if step.more_plays > 0 {
            leads.push(format!("plays {} more", step.more_plays));
        }
        leads.push(match step.led {
            KeyLed::Stayed if leads.is_empty() => "nothing".into(),
            KeyLed::Stayed => "comes back".into(),
            KeyLed::Screen(to) => format!("screen {to}"),
            KeyLed::Woke(to) => format!("wakes up as screen {to}"),
            KeyLed::Playback => "stays there".into(),
            KeyLed::OtherTitle(title) => format!("leaves for title {title}"),
            KeyLed::Ended => "ends".into(),
            KeyLed::Unrecorded => "a screen too many".into(),
            KeyLed::Cancelled => "cancelled".into(),
        });
        println!("    {}: {}", pressed(step.key, step.wait), leads.join(", "));
    }
    if let Some(why) = screen.untried {
        println!("    not tried with every key: {why:?}");
    }
}

fn print_usage(usage: &Usage) {
    println!(
        "{} instructions, {:.0} virtual s, {} KiB peak heap, {} collections, {} classes, {} KiB read",
        usage.instructions,
        seconds(usage.virtual_time_ns),
        usage.peak_heap_bytes / 1024,
        usage.collections,
        usage.classes,
        usage.disc_bytes / 1024
    );
}

fn script(disc: Rc<Folder>, steps: &str) -> Result<(), String> {
    let mut machine = Machine::start(disc, Limits::default(), Default::default()).map_err(|error| error.to_string())?;
    let mut printed = 0;
    for step in steps.split(';').map(str::trim).filter(|step| !step.is_empty()) {
        match step.strip_prefix("wait ") {
            Some(time) => machine.run_for(time.trim().parse::<u64>().map_err(|error| error.to_string())?.saturating_mul(1_000_000_000)),
            None => machine.press(key(step).ok_or_else(|| format!("no key named {step}"))?),
        }
        for event in &machine.events()[printed..] {
            match &event.kind {
                EventKind::ImageDrawn { .. } | EventKind::TextDrawn { .. } if std::env::var_os("SHOW_DRAWS").is_none() => {}
                kind => println!("{:9.3} {kind:?}", seconds(event.at_ns)),
            }
        }
        printed = machine.events().len();
    }
    for thread in machine.threads() {
        println!("{thread}");
    }
    let record = machine.record();
    for missing in &record.missing {
        println!("missing {}.{} x{}", missing.class, missing.member, missing.count);
    }
    println!("refused {:?}", record.refused);
    println!("ended {:?}", record.end);
    print_usage(&record.usage);
    Ok(())
}

fn walk(disc: Rc<Folder>, limits: &WalkLimits, most_labels: usize) -> Result<(), String> {
    let started = std::time::Instant::now();
    let map = walk_menu(disc, Limits::default(), limits).map_err(|error| error.to_string())?;
    println!("startup {:?}", map.startup);
    for (number, screen) in map.screens.iter().enumerate() {
        print_screen(number, screen, most_labels);
    }
    for list in &map.playlists {
        println!("{:05} ({:.0} s): {} ways", list.playlist, seconds(list.duration_ns), list.paths.len() + list.more_paths);
        for path in list.paths.iter().take(3) {
            let keys: Vec<String> = path.keys.iter().map(|MenuKey { screen, key, wait }| format!("{} on {screen}", pressed(*key, *wait))).collect();
            println!("    {} title {} item {:?} mark {:?} after {:?}", keys.join(", "), path.title, path.play_item, path.mark, path.before);
        }
    }
    println!("background {:?}", map.background);
    println!("not reached {:?}", map.unreached);
    println!("other titles {:?}", map.other_titles);
    for fault in &map.faults {
        match &fault.kind {
            WalkFaultKind::Ended(RunEnd::Failed(error)) => println!("fault {:?}: {error}", fault.keys),
            WalkFaultKind::Ended(end) => println!("fault {:?}: {end:?}", fault.keys),
            WalkFaultKind::Strayed { screen } => println!("fault {:?}: did not lead to screen {screen} again", fault.keys),
        }
    }
    for missing in &map.missing {
        println!("missing {}.{} x{}", missing.class, missing.member, missing.count);
    }
    println!("refused {:?}", map.refused);
    println!(
        "{} screens ({} not tried), {} keys tried, stopped {:?}, {:.1} s",
        map.screens.len(),
        map.untried,
        map.tries,
        map.stopped,
        started.elapsed().as_secs_f64()
    );
    print_usage(&map.usage);
    Ok(())
}

fn main() -> ExitCode {
    let mut arguments = std::env::args_os().skip(1);
    let Some(folder) = arguments.next() else {
        eprintln!("usage: menu_map <disc folder> [--labels <number>] [--budget <instructions>] [--script \"wait 15; right; enter\"]");
        return ExitCode::from(2);
    };
    let disc = Rc::new(Folder(folder.into()));
    let mut limits = WalkLimits::default();
    let mut steps = None;
    let mut most_labels = 6;
    while let (Some(flag), Some(value)) = (arguments.next(), arguments.next()) {
        match (flag.to_str(), value.to_str()) {
            (Some("--script"), Some(value)) => steps = Some(value.to_string()),
            (Some("--budget"), Some(value)) if value.parse::<u64>().is_ok() => limits.instructions = value.parse().unwrap_or(limits.instructions),
            (Some("--labels"), Some(value)) if value.parse::<usize>().is_ok() => most_labels = value.parse().unwrap_or(most_labels),
            _ => {
                eprintln!("unknown option {flag:?} {value:?}");
                return ExitCode::from(2);
            }
        }
    }
    let done = match steps {
        Some(steps) => script(disc, &steps),
        None => walk(disc, &limits, most_labels),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
