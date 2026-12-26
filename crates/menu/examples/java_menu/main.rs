//! Draws the Java menu of a disc folder.
//!
//! `java_menu <disc folder> <folder for the pictures>` walks the menu,
//! draws its pages, and writes each page's still as `page-<n>.webp`, every
//! picture as `picture-<n>.webp`, the frame a worker would send as
//! `frame.bin`, and what each item is and does to `report.txt`. The items'
//! pictures are not read: that takes the worker's ffmpeg.
//!
//! The walk is kept as `walk.txt` in that folder. Where there is one already
//! the menu is not walked again: remove it for another disc.

mod kept;

use std::fmt::Write as _;
use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant};

use scryer_transcode_bdj::{DiscEntry, DiscTree, EntryKind, ReadFault};
use scryer_transcode_link::menu_pages::MenuPagesSource;
use scryer_transcode_menu::java::{ImageFault, Made, Work, make, walk};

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

fn report(made: &Made) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{}: {} pages, {} pictures", made.state().code(), made.pages().len(), made.pictures().len());
    let faults: Vec<_> = ImageFault::ALL.iter().map(|&fault| (fault, made.images.of(fault))).filter(|(_, count)| *count > 0).collect();
    let _ = writeln!(out, "images without a picture: {faults:?}, pictures not encoded: {}", made.unencoded);
    let _ = writeln!(out, "items that play something and have no place: {:?}", made.unplaced().collect::<Vec<_>>());
    for (n, (page, found)) in made.pages().iter().zip(&made.found).enumerate() {
        let _ = writeln!(out, "\npage {n}: {}x{}, still {:?}, links {:?}", page.width, page.height, page.still, page.links);
        for (item, (screen, why)) in page.buttons.iter().zip(found) {
            let at = item.area.map_or_else(|| format!("nowhere ({why:?})"), |area| format!("{},{} {}x{}", area.x, area.y, area.width, area.height));
            let _ = write!(out, "  screen {screen} at {at}, leads to {:?}, pictures {:?} {:?}, plays", item.page, item.normal, item.chosen);
            for play in &item.targets {
                let mark = |is: bool, name: &'static str| if is { name } else { "" };
                let (start, behind) = (mark(play.at_startup, " at start"), mark(play.behind_menu, " behind"));
                let _ = write!(out, " [{:?}{start}{behind} item {:?} mark {:?}]", play.number, play.item, play.mark);
            }
            let _ = writeln!(
                out,
                "{}{}",
                if item.playlist_repeated { " (repeated)" } else { "" },
                item.written.as_deref().map(|text| format!(" {text:?}")).unwrap_or_default()
            );
        }
    }
    out
}

fn run(from: PathBuf, into: PathBuf) -> Result<(), String> {
    let disc: Rc<dyn DiscTree> = Rc::new(Folder(from));
    let started = Instant::now();
    std::fs::create_dir_all(&into).map_err(|error| error.to_string())?;
    let file = into.join("walk.txt");
    let map = match std::fs::read_to_string(&file) {
        Ok(text) => kept::read(&text).ok_or("walk.txt is not a walk")?,
        Err(_) => {
            let map = walk(disc.clone(), &|| false, &|| false).map_err(|end| format!("the walk ended: {end:?}"))?;
            let text = kept::write(&map);
            std::fs::write(&file, &text).map_err(|error| error.to_string())?;
            println!("{} instructions, {} keys, stopped {:?}, {} faults", map.usage.instructions, map.tries, map.stopped, map.faults.len());
            // A later run makes the pages from the same map.
            if kept::read(&text).is_none_or(|again| kept::write(&again) != text || again.screens != map.screens) {
                return Err("walk.txt does not say what the walk found".to_owned());
            }
            map
        }
    };
    println!("{} screens in {:.1} s", map.screens.len(), started.elapsed().as_secs_f64());
    let drawing = Instant::now();
    let mut waiting = 0;
    let work = Work { stop: &|| false, clock: &|| started.elapsed(), bound: Duration::MAX, reel: &mut |_, numbers| waiting += numbers.len() };
    let made = make(&map, &*disc, work).map_err(|end| format!("no page: {end:?}"))?;
    println!("drew {} pages in {:.1} s; {waiting} pictures to read", made.pages().len(), drawing.elapsed().as_secs_f64());
    let write = |name: String, bytes: &[u8]| std::fs::write(into.join(name), bytes).map_err(|error| error.to_string());
    write("report.txt".to_owned(), report(&made).as_bytes())?;
    for (n, picture) in made.pictures().iter().enumerate() {
        write(format!("picture-{n:04}.webp"), picture)?;
    }
    for (n, page) in made.pages().iter().enumerate() {
        if let Some(still) = page.still.and_then(|still| made.pictures().get(usize::from(still))) {
            write(format!("page-{n:03}.webp"), still)?;
        }
    }
    // The folder's other files are not told apart from the menu's, so the
    // frame does not say which menu it is.
    let (_, frame) = made.frame(MenuPagesSource::FinishedRead, [0; 32]).map_err(|error| error.to_string())?;
    write("frame.bin".to_owned(), &frame)
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1).map(PathBuf::from);
    let (Some(from), Some(into), None) = (args.next(), args.next(), args.next()) else {
        eprintln!("usage: java_menu <disc folder> <folder for the pictures>");
        return ExitCode::FAILURE;
    };
    match run(from, into) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
