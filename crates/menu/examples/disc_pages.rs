//! Draws the menu of a Blu-ray or DVD folder, as a worker does.
//!
//! `disc_pages <disc folder> <folder for the pictures> [--language xx]`
//! parses the menu, runs a DVD's commands, draws its pages over the frames of the `ffmpeg` on the
//! path, and writes each page's still as `page-<n>.webp`, every picture as
//! `picture-<n>.webp`, the frame a worker would send as `frame.bin`, and
//! what each page and button is to `report.txt`. Without an ffmpeg the pages
//! have no frame. Words are not read: that takes the worker's ffmpeg. An
//! HDR disc's frames are left as they are, without a tone map.

use std::fmt::Write as _;
use std::io::{Read, Seek, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Instant;

use mediaprobe::{DiscFolder, DiscFolderEntry, DiscMenuStatus, DiscSelection, ProbeOptions, probe_disc_folder, read_disc_menu, read_disc_menu_in};
use scryer_transcode_link::menu_pages::MenuPagesSource;
use scryer_transcode_menu::Picture;
use scryer_transcode_menu::disc_pages::{Clip, DiscMenuKind, DiscPages, Encoded, Files, FrameAsk, FrameFault, FrameSource, Work, make, menu_hash};
use scryer_transcode_menu::dvd_walk::walk;

/// A page's frame is given up on after so much of its clip.
const MAX_CLIP_BYTES: u64 = 256 << 20;

struct Disc(Files);

impl DiscFolder for Disc {
    fn list(&mut self, dir: &str) -> std::io::Result<Vec<DiscFolderEntry>> {
        Ok(self.0.list(dir)?.into_iter().map(|(name, len)| DiscFolderEntry { name, len }).collect())
    }

    fn read_at(&mut self, file: &str, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read_at(file, offset, buf)
    }
}

/// The frames, by the `ffmpeg` on the path, which is given a clip's bytes on
/// its standard input.
struct Ffmpeg {
    files: Files,
}

impl FrameSource for Ffmpeg {
    fn frame(&mut self, ask: &FrameAsk<'_>) -> Result<Picture, FrameFault> {
        let clip = Clip::of(ask.clip).ok_or(FrameFault::ClipName)?;
        let path = self.files.file(clip.file).map_err(|_| FrameFault::ClipMissing)?;
        let mut file = std::fs::File::open(path).map_err(|_| FrameFault::ClipMissing)?;
        file.seek(SeekFrom::Start(clip.at)).map_err(|_| FrameFault::ClipMissing)?;
        let mut bytes = file.take(clip.length.unwrap_or(MAX_CLIP_BYTES).min(MAX_CLIP_BYTES));
        let filters = format!(
            "bwdif=mode=send_frame:deint=interlaced,trim=start={}.{:03},trim=end_frame=1,scale=w={}:h={}:flags=lanczos,format=pix_fmts=rgba",
            ask.time_ms / 1000,
            ask.time_ms % 1000,
            ask.width,
            ask.height
        );
        let mut child = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-i", "pipe:0", "-map", "0:V:0", "-fps_mode", "passthrough", "-vf", &filters])
            .args(["-frames:v", "1", "-c:v", "rawvideo", "-f", "image2", "-update", "1", "pipe:1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|_| FrameFault::Unsupported)?;
        let (into, from) = (child.stdin.take(), child.stdout.take());
        let length = usize::from(ask.width) * usize::from(ask.height) * 4;
        let rgba = std::thread::scope(|scope| {
            scope.spawn(move || {
                // It closes its input once it has the frame.
                into.map(|mut into| std::io::copy(&mut bytes, &mut into).and_then(|_| into.flush()))
            });
            let mut rgba = Vec::new();
            from.and_then(|from| from.take(length as u64 + 1).read_to_end(&mut rgba).ok());
            rgba
        });
        let _ = child.wait();
        if rgba.is_empty() { Err(FrameFault::NotDecoded) } else { Ok(Picture { width: ask.width, height: ask.height, rgba }) }
    }
}

fn report(pages: &DiscPages) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{:?} menu, {}: {} pages; missing: {:?}", pages.kind, pages.state().code(), pages.pages.len(), pages.missing);
    for (n, page) in pages.pages.iter().enumerate() {
        let _ = writeln!(out, "\npage {n}: id {} {}x{} frame {:?} still {:?}", page.id, page.width, page.height, page.frame, page.still);
        let _ = writeln!(out, "  clip {:?} language {:?}", page.clip, page.language);
        let _ =
            writeln!(out, "  playlist {:?} titles {:?} chain {:?} pop-up {} passes on {}", page.playlist, page.titles, page.chain, page.pop_up, page.passes_on);
        let _ = writeln!(out, "  shape {:?}", page.shape);
        for button in &page.buttons {
            let pictures = (button.normal, button.chosen);
            let _ = writeln!(out, "  button {} at {:?} auto {} pictures {pictures:?}", button.id, button.area, button.auto_action);
            if let Some(ran) = &button.ran {
                let _ = writeln!(out, "    run, it comes to {ran:?}");
            }
            for target in &button.targets {
                let _ = writeln!(out, "    leads to {target:?}");
            }
            for reading in &button.readings {
                let _ = writeln!(out, "    words {:?} {:?}", reading.place, reading.area);
            }
        }
    }
    out
}

fn run(from: PathBuf, into: &Path, language: Option<&str>) -> Result<(), String> {
    let mut disc = Disc(Files::at(from.clone()));
    let mut menu = match language {
        Some(language) => read_disc_menu_in(&mut disc, language),
        None => read_disc_menu(&mut disc),
    };
    match menu.status {
        DiscMenuStatus::Available => {}
        status @ (DiscMenuStatus::None | DiscMenuStatus::Java | DiscMenuStatus::Unreadable) => return Err(format!("no menu to draw: {status:?}")),
    }
    let found = probe_disc_folder(&mut disc, DiscSelection::default(), &ProbeOptions::default()).disc.unwrap_or_default();
    let playlist_language = |playlist: u32| {
        let title = found.titles.iter().find(|title| title.id.parse() == Ok(playlist))?;
        title.stream_tables.iter().flat_map(|table| &table.menus).find_map(|menu| menu.language.clone())
    };
    let hash = menu_hash(&menu, |menu, into| Ok(serde_json::to_writer(into, menu)?)).map_err(|error| error.to_string())?;
    let started = Instant::now();
    let walked = match DiscMenuKind::of(&menu) {
        DiscMenuKind::Dvd => walk(&menu, language, &mut |file, offset, buf| disc.0.read_at(file, offset, buf), &|| false),
        DiscMenuKind::Hdmv => None,
    };
    if let Some(walked) = &walked {
        walked.amend(&mut menu);
        println!("{} pages and titles came up in {:?}", walked.visits, started.elapsed());
    }
    let (mut frames, mut pictures) = (Ffmpeg { files: Files::at(from) }, Encoded::default());
    let work = Work {
        stop: &|| false,
        clock: &|| started.elapsed(),
        bound: std::time::Duration::MAX,
        language: &playlist_language,
        frames: &mut frames,
        pictures: &mut pictures,
        read: &mut |_, _, _| {},
    };
    let mut pages = make(&menu, work).map_err(|_| "stopped")?;
    if let Some(walked) = &walked {
        pages.walked(walked);
    }
    std::fs::create_dir_all(into).map_err(|error| error.to_string())?;
    let write = |name: String, bytes: &[u8]| std::fs::write(into.join(&name), bytes).map_err(|error| format!("{name}: {error}"));
    for (n, picture) in pictures.0.iter().enumerate() {
        write(format!("picture-{n}.webp"), picture)?;
    }
    for (n, page) in pages.pages.iter().enumerate() {
        if let Some(still) = page.still.and_then(|still| pictures.0.get(still)) {
            write(format!("page-{n}.webp"), still)?;
        }
    }
    write("report.txt".into(), report(&pages).as_bytes())?;
    let frame = pages.frame(&pictures, MenuPagesSource::FinishedRead, hash).map_err(|error| error.to_string())?;
    write("frame.bin".into(), &frame)?;
    println!("{} pages, {} pictures, {} bytes to send, in {:?}", pages.pages.len(), pictures.0.len(), frame.len(), started.elapsed());
    Ok(())
}

fn main() -> ExitCode {
    let mut arguments: Vec<String> = std::env::args().skip(1).collect();
    let mut language = None;
    if let Some(at) = arguments.iter().position(|argument| argument == "--language") {
        arguments.remove(at);
        language = (at < arguments.len()).then(|| arguments.remove(at));
    }
    let [from, into] = &arguments[..] else {
        eprintln!("disc_pages <disc folder> <folder for the pictures> [--language xx]");
        return ExitCode::FAILURE;
    };
    match run(from.into(), Path::new(into), language.as_deref()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
