//! The real worker, on the ffmpeg under test, reads the text of drawn menu
//! buttons handed over as one reel. The pictures are made here, in a dot
//! font: no disc's and no font file's.

use std::time::Duration;

use bytes::Bytes;
use scryer_transcode_command::menu_text::{MenuLanguage, PictureText, Reel, Rgba};
use scryer_transcode_command::{PassKind, PassSpec, Source};
use scryer_transcode_link::api::UNIT;
use scryer_transcode_link::crc64;
use scryer_transcode_link::log::Level;
use scryer_transcode_link::messages::{PassEnd, PassReport, PrefetchUnit, Push, guard};
use scryer_transcode_testcore::fixture::{ffmpeg_under_test, temp};
use scryer_transcode_testcore::server::{Event, TestCore};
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

fn spec(reel: &Reel, language: MenuLanguage) -> PassSpec {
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
        stills: None,
        preview_clip: None,
        menu_text: Some(reel.menu_text(language)),
        compare: None,
    }
}

/// The report of one menu text pass, run on the preview resource.
async fn read(core: &TestCore, job: &str, reel: &Reel, language: MenuLanguage) -> Box<PassReport> {
    let data = Bytes::from(reel.data.clone());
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
    core.push(&Push::Pass { title: None, job: job.into(), run: 0, spec: Box::new(spec(reel, language)), keep_from: None, mapped: None, resume: None }, &[])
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
    reads: bool,
}

async fn rig(name: &str, bound: Option<Duration>) -> Rig {
    let dir = temp(name);
    let core = TestCore::start().await.unwrap();
    let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), ffmpeg_under_test().expect("an ffmpeg under test"));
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
    let checkin = core.wait_for(LIMIT, |e| if let Event::CheckIn(c) = e { Some(c) } else { None }).await.expect("a check-in");
    Rig { core, stop, task, dir, reads: checkin.menu_text }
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
    assert!(rig.reads, "Scryer's build with the ocr filter reads menu text");
    // Light and dark lettering, and a solid block that holds no text.
    let block = (40, 20, vec![255; 40 * 20 * 4]);
    let reel = reel(&[button(&TITLE, [255; 3]), block, button(&HOTEL, [16; 3])]);
    let read_as = |text: &str| PictureText::Read { text: text.into() };
    for (job, language) in [("english", MenuLanguage::En), ("japanese", MenuLanguage::Ja), ("unknown", MenuLanguage::Unknown)] {
        let report = read(&rig.core, job, &reel, language).await;
        assert_eq!(report.end, PassEnd::PassDone, "{job}: {}", report.detail);
        assert_eq!(report.menu_text, Some(vec![read_as("TITLE"), PictureText::Empty, read_as("HOTEL")]), "{job}");
    }
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(all(under_test_found, under_test_floor, under_test_filter = "ocr", under_test_has = "rawvideo", under_test_muxer = "null")),
    ignore = "needs an ffmpeg under test that is Scryer's build with the ocr filter"
)]
async fn a_read_past_its_bound_ends_with_its_own_code() {
    let rig = rig("menu-text-late", Some(Duration::ZERO)).await;
    let report = read(&rig.core, "late", &reel(&[button(&TITLE, [255; 3])]), MenuLanguage::En).await;
    assert_eq!((report.end, report.menu_text), (PassEnd::PassMenuTextTimedOut, None));
    rig.end().await;
}

/// An ffmpeg without the filter: the check-in says so, and the pass itself
/// is refused by the filter's name if a core sends it regardless.
#[test]
fn an_ffmpeg_without_the_filter_refuses_the_pass_by_name() {
    use scryer_transcode_command::{Codecs, Filters, Input, PassContext, translate_menu_text};
    let reel = reel(&[button(&TITLE, [255; 3])]);
    let listed = ["scale".to_string(), "metadata".to_string()];
    let devices = Default::default();
    let ctx = PassContext {
        input: Input::Link("http://127.0.0.1/x"),
        devices: &devices,
        filters: Filters::Listed(&listed),
        decoders: Codecs::Unknown,
        encoders: Codecs::Unknown,
        fork: None,
    };
    let refused = translate_menu_text(&spec(&reel, MenuLanguage::En), &ctx, None).unwrap_err();
    assert_eq!((refused.code, refused.filter.as_deref()), (guard::FILTER, Some("ocr")));
    let ctx = PassContext { filters: Filters::Unknown, ..ctx };
    let command = translate_menu_text(&spec(&reel, MenuLanguage::Sr), &ctx, None).unwrap();
    assert!(command.argv.iter().any(|a| a.contains("ocr=language=srp+srp_latn+eng:whitelist=:psm=6")), "{:?}", command.argv);
}
