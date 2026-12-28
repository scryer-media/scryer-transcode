//! The real worker, on the ffmpeg under test, reads the text of drawn menu
//! buttons handed over as one reel. The pictures are made here, in a dot
//! font: no disc's and no font file's.

use std::time::Duration;

use bytes::Bytes;
use scryer_transcode_command::menu_text::{MenuArea, MenuFrame, MenuLanguage, MenuText, PictureText, Reel, Rgba};
use scryer_transcode_command::{PassKind, PassSpec, Source, SourceFormat};
use scryer_transcode_link::api::UNIT;
use scryer_transcode_link::crc64;
use scryer_transcode_link::log::Level;
use scryer_transcode_link::messages::{PassEnd, PassReport, PrefetchUnit, Push, guard};
use scryer_transcode_testcore::fixture::{ffmpeg_under_test, temp};
use scryer_transcode_testcore::server::{Event, TestCore};
use scryer_transcode_testcore::standin::disc_ffmpeg_of;
use scryer_transcode_worker::config::WorkerConfig;
use scryer_transcode_worker::logging::Logger;
use scryer_transcode_worker::worker::Worker;

const LIMIT: Duration = Duration::from_secs(180);

/// Two words in a 5 by 7 dot font, of letters Tesseract tells apart in it.
const TITLE: [&str; 7] = [
    "#####.###.#####.#.....#####",
    "..#....#....#...#.....#....",
    "..#....#....#...#.....#....",
    "..#....#....#...#.....####.",
    "..#....#....#...#.....#....",
    "..#....#....#...#.....#....",
    "..#...###...#...#####.#####",
];
const HOTEL: [&str; 7] = [
    "#...#..###..#####.#####.#....",
    "#...#.#...#...#...#.....#....",
    "#...#.#...#...#...#.....#....",
    "#####.#...#...#...####..#....",
    "#...#.#...#...#...#.....#....",
    "#...#.#...#...#...#.....#....",
    "#...#..###....#...#####.#####",
];

/// `word` as a button's picture: each dot three pixels of `colour`, the
/// rest transparent.
fn button(word: &[&str; 7], colour: [u8; 3]) -> (usize, usize, Vec<u8>) {
    const DOT: usize = 3;
    let (width, height) = (word[0].len() * DOT, word.len() * DOT);
    let mut pixels = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            let on = word[y / DOT].as_bytes()[x / DOT] == b'#';
            pixels.extend(if on { [colour[0], colour[1], colour[2], 255] } else { [0; 4] });
        }
    }
    (width, height, pixels)
}

fn spec(menu_text: MenuText) -> PassSpec {
    PassSpec {
        threads: None,
        source: Some(Source { format: Reel::FORMAT, seek_cs: 0, probe: None, video_codec: None }),
        video: None,
        tracks: vec![],
        attachments: false,
        covers: false,
        kind: PassKind::MenuText,
        audio_arguments: Vec::new(),
        length_us: None,
        disc_read: None,
        title_read: None,
        range_read: None,
        stills: None,
        preview_clip: None,
        menu_text: Some(menu_text),
        compare: None,
    }
}

/// The report of one menu text pass, run on the preview resource.
async fn read(core: &TestCore, job: &str, data: Vec<u8>, menu_text: MenuText) -> Box<PassReport> {
    let data = Bytes::from(data);
    core.add_source(&format!("src-{job}"), data.clone());
    let head = data.slice(..(UNIT as usize).min(data.len()));
    let push = Push::Job {
        title: None,
        kept: None,
        resource: Some("preview".into()),
        drive: None,
        job: job.into(),
        handle: format!("src-{job}"),
        size: data.len() as u64,
        prefetch: vec![PrefetchUnit { index: 0, len: head.len() as u32, crc: crc64(&head) }],
        slice_units: Some(4),
    };
    core.push(&push, &head).await.unwrap();
    core.wait_taken(LIMIT, job).await.expect("the job is held");
    core.push(
        &Push::Pass {
            menu_language: None,
            early_previews: false,
            title: None,
            job: job.into(),
            run: 0,
            spec: Box::new(spec(menu_text)),
            keep_from: None,
            mapped: None,
            resume: None,
        },
        &[],
    )
    .await
    .unwrap();
    let report = core
        .wait_for(LIMIT, |e| match e {
            Event::Uploaded { target, .. } => panic!("a menu text pass sends no file: {target:?}"),
            Event::Report { job: j, report, .. } if j == job => Some(report),
            _ => None,
        })
        .await
        .expect("a report");
    if report.end != PassEnd::PassDone {
        core.push(&Push::Cancel { job: job.into() }, &[]).await.unwrap();
    }
    core.wait_released(LIMIT, job).await.expect("the preview resource is free");
    report
}

struct Rig {
    core: TestCore,
    stop: tokio_util::sync::CancellationToken,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
    dir: std::path::PathBuf,
}

async fn rig(name: &str, bound: Option<Duration>) -> Rig {
    let dir = temp(name);
    let core = TestCore::start().await.unwrap();
    let ffmpeg = disc_ffmpeg_of(&dir, &ffmpeg_under_test().expect("an ffmpeg under test"));
    let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), ffmpeg);
    cfg.enrol = Some(core.enrolment());
    cfg.core = Some(core.addr.to_string());
    cfg.scratch_floor_bytes = 0;
    cfg.cache_units = 16;
    cfg.nice = false;
    cfg.intervals.heartbeat = Duration::from_millis(200);
    if let Some(bound) = bound {
        cfg.timeouts.menu_text = bound;
    }
    let stop = tokio_util::sync::CancellationToken::new();
    let worker = Worker::new(cfg, Logger::stderr(Level::Warn), stop.clone()).await.expect("worker");
    let task = tokio::spawn(async move { worker.run().await });
    let checkin = core.wait_ready(LIMIT).await.expect("a check-in");
    assert!(checkin.ffmpeg.does_disc_and_menu_work());
    Rig { core, stop, task, dir }
}

impl Rig {
    async fn end(self) {
        self.stop.cancel();
        let _ = tokio::time::timeout(LIMIT, self.task).await.expect("the worker stops");
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn reel(pictures: &[(usize, usize, Vec<u8>)]) -> Reel {
    Reel::of(pictures.iter().map(|(width, height, pixels)| Rgba { width: *width, height: *height, pixels })).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(all(under_test_found, under_test_floor, under_test_filter = "ocr", under_test_has = "rawvideo", under_test_muxer = "null")),
    ignore = "needs an ffmpeg under test that is Scryer's build with the ocr filter"
)]
async fn a_menus_buttons_are_read_in_one_pass() {
    let rig = rig("menu-text", None).await;
    // Light and dark lettering, and a solid block that holds no text.
    let block = (40, 20, vec![255; 40 * 20 * 4]);
    let reel = reel(&[button(&TITLE, [255; 3]), block, button(&HOTEL, [16; 3])]);
    let read_as = |text: &str| PictureText::Read { text: text.into() };
    for (job, language) in [("english", MenuLanguage::En), ("japanese", MenuLanguage::Ja), ("unknown", MenuLanguage::Unknown)] {
        let report = read(&rig.core, job, reel.data.clone(), reel.menu_text(language)).await;
        assert_eq!(report.end, PassEnd::PassDone, "{job}: {}", report.detail);
        assert_eq!(report.menu_text, Some(vec![read_as("TITLE"), PictureText::Empty, read_as("HOTEL")]), "{job}");
    }
    rig.end().await;
}

/// Two pages' clips and a reel, one after another in one source: each
/// area's words are its own, whichever clip and place it is read from, and
/// a clip that does not decode takes nothing from the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(all(under_test_found, under_test_floor, under_test_filter = "ocr", under_test_has = "rawvideo", under_test_muxer = "null")),
    ignore = "needs an ffmpeg under test that is Scryer's build with the ocr filter"
)]
async fn words_painted_into_a_pages_frame_are_read_by_area() {
    let rig = rig("menu-frames", None).await;
    // A page with one word over another, as a one-frame clip.
    let page = |upper: &[&str; 7], lower: &[&str; 7]| {
        let (up, low) = (button(upper, [255; 3]), button(lower, [255; 3]));
        let (width, height) = (240, 120);
        let mut pixels = [0, 0, 0, 255].repeat(width * height);
        for (word, y) in [(&up, 20), (&low, 80)] {
            for (row, line) in word.2.chunks_exact(word.0 * 4).enumerate() {
                for (x, dot) in line.chunks_exact(4).enumerate().filter(|(_, dot)| dot[3] > 0) {
                    let at = ((y + row) * width + 40 + x) * 4;
                    pixels[at..at + 4].copy_from_slice(dot);
                }
            }
        }
        reel(&[(width, height, pixels)]).data
    };
    let clips = [page(&TITLE, &HOTEL), page(&HOTEL, &TITLE)];
    let pictures = reel(&[button(&HOTEL, [255; 3])]);
    let clip = |at: usize, format| MenuFrame {
        at: at as u64,
        source: Source { format, seek_cs: 0, probe: None, video_codec: None },
        time_ms: 0,
        // The clip is the page and its reel's margins; the areas are given
        // on a page of half its size.
        width: 128,
        height: 68,
        areas: vec![
            MenuArea { x: 4, y: 4, width: 120, height: 25 },
            MenuArea { x: 4, y: 34, width: 120, height: 25 },
            MenuArea { x: 4, y: 28, width: 12, height: 8 },
        ],
    };
    let menu_text = MenuText {
        reel_at: (clips[0].len() + clips[1].len()) as u64,
        frames: vec![clip(0, Reel::FORMAT), clip(clips[0].len(), SourceFormat::Mpegts), clip(clips[0].len(), Reel::FORMAT)],
        ..pictures.menu_text(MenuLanguage::En)
    };
    let report = read(&rig.core, "frames", [clips.concat(), pictures.data].concat(), menu_text).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    let read_as = |text: &str| PictureText::Read { text: text.into() };
    let [first, second] = [[read_as("TITLE"), read_as("HOTEL"), PictureText::Empty], [read_as("HOTEL"), read_as("TITLE"), PictureText::Empty]];
    let undecodable = [PictureText::Failed, PictureText::Failed, PictureText::Failed];
    assert_eq!(report.menu_text, Some([vec![read_as("HOTEL")], first.to_vec(), undecodable.to_vec(), second.to_vec()].concat()));
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(all(under_test_found, under_test_floor, under_test_filter = "ocr", under_test_has = "rawvideo", under_test_muxer = "null")),
    ignore = "needs an ffmpeg under test that is Scryer's build with the ocr filter"
)]
async fn a_read_past_its_bound_ends_with_its_own_code() {
    let rig = rig("menu-text-late", Some(Duration::ZERO)).await;
    let reel = reel(&[button(&TITLE, [255; 3])]);
    let report = read(&rig.core, "late", reel.data.clone(), reel.menu_text(MenuLanguage::En)).await;
    assert_eq!((report.end, report.menu_text), (PassEnd::PassMenuTextTimedOut, None));
    rig.end().await;
}

/// On an ffmpeg without the filter the pass is refused by the filter's name.
#[test]
fn an_ffmpeg_without_the_filter_refuses_the_pass_by_name() {
    use scryer_transcode_command::{Codecs, Filters, Input, PassContext, translate_menu_text};
    let reel = reel(&[button(&TITLE, [255; 3])]);
    let listed = ["scale", "setpts", "metadata"].map(String::from);
    let devices = Default::default();
    let ctx = PassContext {
        input: Input::Link("http://127.0.0.1/x"),
        devices: &devices,
        filters: Filters::Listed(&listed),
        decoders: Codecs::Unknown,
        encoders: Codecs::Unknown,
        fork: None,
    };
    let refused = translate_menu_text(&spec(reel.menu_text(MenuLanguage::En)), &ctx, None).unwrap_err();
    assert_eq!((refused.code, refused.filter.as_deref()), (guard::FILTER, Some("ocr")));
    let ctx = PassContext { filters: Filters::Unknown, ..ctx };
    let runs = translate_menu_text(&spec(reel.menu_text(MenuLanguage::Sr)), &ctx, None).unwrap();
    assert_eq!(runs.len(), 1);
    let command = &runs[0].command;
    assert!(command.argv.iter().any(|a| a.contains("ocr=language=srp+srp_latn+eng:whitelist=:psm=6")), "{:?}", command.argv);

    // An area needs more of ffmpeg than a picture does.
    let area = MenuArea { x: 0, y: 0, width: 9, height: 9 };
    let source = Source { format: SourceFormat::Mpegts, seek_cs: 0, probe: None, video_codec: None };
    let frame = MenuFrame { at: 0, source, time_ms: 1500, width: 9, height: 9, areas: vec![area; 9] };
    let frames = MenuText { frames: vec![frame], ..reel.menu_text(MenuLanguage::En) };
    let listed = ["scale", "setpts", "ocr", "metadata", "trim", "crop", "eq"].map(String::from);
    let without = PassContext { filters: Filters::Listed(&listed), ..ctx };
    assert_eq!(translate_menu_text(&spec(frames.clone()), &without, None).unwrap_err().filter.as_deref(), Some("bwdif"));
    let runs = translate_menu_text(&spec(frames), &ctx, None).unwrap();
    assert_eq!(runs.iter().map(|r| (r.first, r.count, r.frame)).collect::<Vec<_>>(), [(0, 1, false), (1, 8, true), (9, 1, true)]);
    assert!(runs[1].command.argv.iter().any(|a| a.contains("trim=start=1.500")), "{:?}", runs[1].command.argv);
}
