//! The real worker, on the ffmpeg under test, against the reference core:
//! a stills pass and a clip run on the preview resource while a pass of
//! another job holds the encoder, and upload their files.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use scryer_transcode_command::{InputVideoCodec, MAX_STILL_FRAMES, PassKind, PassSpec, PreviewClip, SideTrack, Source, SourceFormat, Stills, still_runs};
use scryer_transcode_link::api::{Target, UNIT};
use scryer_transcode_link::crc64;
use scryer_transcode_link::log::Level;
use scryer_transcode_link::messages::{PassEnd, PassReport, PrefetchUnit, Push};
use scryer_transcode_testcore::avif::{Avif, Colour, is_yuv420p8};
use scryer_transcode_testcore::fixture::{av_source, ffmpeg_under_test, require, temp};
use scryer_transcode_testcore::server::{Event, TestCore};
use scryer_transcode_testcore::standin::disc_ffmpeg_of;
use scryer_transcode_worker::config::WorkerConfig;
use scryer_transcode_worker::fault::{self, Fault};
use scryer_transcode_worker::logging::Logger;
use scryer_transcode_worker::worker::Worker;

const LIMIT: Duration = Duration::from_secs(180);
const S: u64 = 1_000_000;

fn spec(kind: PassKind, stills: Option<Stills>, preview_clip: Option<PreviewClip>) -> PassSpec {
    PassSpec {
        threads: None,
        source: Some(Source { format: SourceFormat::Matroska, seek_cs: 0, probe: None, video_codec: None }),
        video: None,
        tracks: if kind == PassKind::Transcode { vec![SideTrack::copy(0)] } else { vec![] },
        attachments: false,
        covers: false,
        kind,
        audio_arguments: Vec::new(),
        length_us: None,
        disc_read: None,
        title_read: None,
        range_read: None,
        stills,
        preview_clip,
        menu_text: None,
        compare: None,
    }
}

async fn job(core: &TestCore, job: &str, source: &str, resource: Option<&str>, data: &Bytes) {
    let head = data.slice(..(UNIT as usize).min(data.len()));
    let unit = PrefetchUnit { index: 0, len: head.len() as u32, crc: crc64(&head) };
    let push = Push::Job {
        title: None,
        kept: None,
        resource: resource.map(String::from),
        drive: None,
        job: job.into(),
        handle: format!("src-{source}"),
        size: data.len() as u64,
        prefetch: vec![unit],
        slice_units: Some(4),
    };
    core.push(&push, &head).await.unwrap();
}

/// A preview of `source` as a job of its own, then each upload of its pass
/// until its report. The preview resource takes the next job when this
/// returns: the worker frees it only once the core has accepted a done pass's
/// report, and keeps the job of any other end until it is cancelled.
async fn run(core: &TestCore, source: &str, run: u32, data: &Bytes, spec: PassSpec) -> (Box<PassReport>, Vec<(Target, Vec<u8>)>) {
    let job = format!("{source}-{run}");
    let job = job.as_str();
    self::job(core, job, source, Some("preview"), data).await;
    core.wait_taken(LIMIT, job).await.expect("the preview job is held");
    core.push(
        &Push::Pass {
            menu_language: None,
            early_previews: false,
            title: None,
            job: job.into(),
            run,
            spec: Box::new(spec),
            keep_from: None,
            mapped: None,
            resume: None,
        },
        &[],
    )
    .await
    .unwrap();
    let mut uploads = Vec::new();
    let report = core
        .wait_for(LIMIT, |e| match e {
            Event::Uploaded { job: j, target, data } if j == job => {
                uploads.push((target, data));
                None
            }
            Event::Report { job: j, report, .. } if j == job => Some(report),
            Event::Parked { report, .. } => panic!("a job was parked: {report:?}"),
            _ => None,
        })
        .await
        .expect("a report");
    if report.end != PassEnd::PassDone {
        core.push(&Push::Cancel { job: job.into() }, &[]).await.unwrap();
    }
    core.wait_released(LIMIT, job).await.expect("the preview resource is free");
    (report, uploads)
}

/// A worker on the ffmpeg under test, linked to `core`, its folders in
/// `dir`; the token stops its task.
async fn worker(core: &TestCore, dir: &std::path::Path) -> (Arc<Worker>, tokio_util::sync::CancellationToken, tokio::task::JoinHandle<anyhow::Result<()>>) {
    let ffmpeg = disc_ffmpeg_of(dir, &ffmpeg_under_test().expect("an ffmpeg under test"));
    let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), ffmpeg);
    cfg.enrol = Some(core.enrolment());
    cfg.core = Some(core.addr.to_string());
    cfg.scratch_floor_bytes = 0;
    cfg.cache_units = 16;
    cfg.nice = false;
    cfg.intervals.heartbeat = Duration::from_millis(200);
    let stop = tokio_util::sync::CancellationToken::new();
    let w: Arc<Worker> = Worker::new(cfg, Logger::stderr(Level::Warn), stop.clone()).await.expect("worker");
    let r = w.clone();
    let task = tokio::spawn(async move { r.run().await });
    (w, stop, task)
}

/// The width and height of an uploaded still, after checking it is an AVIF
/// whose properties say what its coded picture does ([`Avif::still`]):
/// 8-bit 4:2:0 in full range.
fn avif_size(data: &[u8]) -> (u32, u32) {
    let a = Avif::still(data).expect("a still AVIF");
    assert!(is_yuv420p8(&a.coding) && a.colour.full_range, "{a:?}");
    (a.width, a.height)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(all(
        under_test_found,
        under_test_floor,
        fixture_has = "libx264",
        fixture_has = "ac3",
        under_test_has = "libaom-av1",
        under_test_muxer = "image2",
        under_test_muxer = "avif",
        under_test_has = "libx264",
        under_test_has = "aac",
        under_test_has = "rawvideo",
        under_test_muxer = "matroska",
        under_test_filter = "setpts",
        under_test_filter = "select",
        under_test_filter = "tile",
        under_test_filter = "concat",
        under_test_filter = "scale",
        under_test_filter = "format"
    )),
    ignore = "needs the fixture ffmpeg's libx264 and ac3 encoders, and an ffmpeg under test at the worker's floor with libaom-av1, rawvideo, libx264, aac, setpts, select, tile, concat, scale, format, image2, avif and matroska"
)]
async fn previews_run_on_their_resource_while_an_encode_holds_the_encoder() {
    require(&["libx264", "ac3"], &["libaom-av1", "libx264", "aac"]);
    let dir = temp("previews");
    let src = av_source(&dir, "src", &["-c:a", "ac3", "-b:a", "192k"], 48000, "mkv");
    let data = Bytes::from(std::fs::read(&src).unwrap());
    let core = TestCore::start().await.unwrap();
    for j in ["encode", "still"] {
        core.add_source(&format!("src-{j}"), data.clone());
    }
    let (w, stop, task) = worker(&core, &dir).await;
    let checkin = core.wait_ready(LIMIT).await.expect("a check-in");
    assert!(checkin.ffmpeg.does_disc_and_menu_work());

    // The encoder's pass holds it until its job is cancelled.
    let started = Arc::new(tokio::sync::Notify::new());
    fault::inject("encode", Fault::HoldUntilCancelled(started.clone()), 1);
    job(&core, "encode", "encode", None, &data).await;
    core.push(
        &Push::Pass {
            menu_language: None,
            early_previews: false,
            title: None,
            job: "encode".into(),
            run: 0,
            spec: Box::new(spec(PassKind::Transcode, None, None)),
            keep_from: None,
            mapped: None,
            resume: None,
        },
        &[],
    )
    .await
    .unwrap();
    tokio::time::timeout(LIMIT, started.notified()).await.expect("the encode holds the encoder");

    // Seven frames, 3 a row, 64 pixels wide: three rows in one sheet.
    let frames = vec![S, 2 * S, 3 * S, 5 * S, 8 * S, 13 * S, 19 * S];
    let stills = Stills { frames, tile: Some(3), width: Some(64), tonemap: None };
    let (report, uploads) = run(&core, "still", 1, &data, spec(PassKind::Stills, Some(stills), None)).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(uploads.iter().map(|(t, _)| *t).collect::<Vec<_>>(), [Target::Still { run: 1, index: 0 }]);
    // 160x90 at 64 wide is 64x36; three by three of them.
    assert_eq!(avif_size(&uploads[0].1), (192, 108));

    // One frame at its own size: a menu background.
    let one = Stills { frames: vec![4 * S], tile: None, width: None, tonemap: None };
    let (report, uploads) = run(&core, "still", 2, &data, spec(PassKind::Stills, Some(one), None)).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(uploads.len(), 1);
    assert_eq!(avif_size(&uploads[0].1), (160, 90));

    // Stills far apart, read in runs: two that find frames and one past
    // the source's end, which keeps none and is left out of the sheet.
    let apart = Stills { frames: vec![S, 2 * S, 15 * S, 500 * S], tile: Some(3), width: Some(64), tonemap: None };
    let (report, uploads) = run(&core, "still", 4, &data, spec(PassKind::Stills, Some(apart), None)).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(uploads.iter().map(|(t, _)| *t).collect::<Vec<_>>(), [Target::Still { run: 4, index: 0 }]);
    // Four frames 3 a row is a sheet of 3 by 2, three of them filled.
    assert_eq!(avif_size(&uploads[0].1), (192, 72));
    // No time within the source: no frame, and the pass failed.
    let past = Stills { frames: vec![500 * S, 600 * S], tile: Some(3), width: Some(64), tonemap: None };
    let (report, uploads) = run(&core, "still", 5, &data, spec(PassKind::Stills, Some(past), None)).await;
    assert_eq!(report.end, PassEnd::PassFfmpegFailed, "{}", report.detail);
    assert!(uploads.is_empty());

    // A clip of 3 seconds: an MP4 with its index at the front.
    let clip = PreviewClip { start: 2 * S, length: 3 * S, tonemap: None };
    let (report, uploads) = run(&core, "still", 3, &data, spec(PassKind::PreviewClip, None, Some(clip))).await;
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(uploads.iter().map(|(t, _)| *t).collect::<Vec<_>>(), [Target::Clip { run: 3 }]);
    let mp4 = &uploads[0].1;
    let moov = mp4.windows(4).position(|w| w == b"moov").expect("a moov box");
    let mdat = mp4.windows(4).position(|w| w == b"mdat").expect("an mdat box");
    assert!(moov < mdat, "the index comes first");
    // H.264 at 480 high, the picture's 16:9 kept; AAC in stereo.
    // The `avc1` of the sample description: the file type box lists one as
    // a brand before it, and the media data may hold the same bytes.
    let stsd = mp4.windows(4).position(|w| w == b"stsd").expect("a sample description box");
    let avc1 = stsd + mp4[stsd..].windows(4).position(|w| w == b"avc1").expect("an H.264 sample entry") + 4;
    let size = |at: usize| u16::from_be_bytes([mp4[at], mp4[at + 1]]);
    assert_eq!((size(avc1 + 24), size(avc1 + 26)), (852, 480));
    let mp4a = mp4.windows(4).position(|w| w == b"mp4a").expect("an AAC sample entry") + 4;
    assert_eq!(size(mp4a + 16), 2, "channels");

    // MPEG-TS with a key frame every 10 s: each run's seek lands
    // past its time and is retried wider; the sheet holds both frames. With
    // one every 40 s the run at 75 s lands late again: the pass fails with
    // its fault and uploads nothing.
    let late =
        [("late", 250, PassEnd::PassDone, None), ("later", 1000, PassEnd::PassFfmpegFailed, Some(scryer_transcode_command::faults::INPUT_SEEK_LANDED_LATE))];
    for (j, gop, end, fault) in late {
        let ts = Bytes::from(std::fs::read(numbered(&dir, &format!("{j}.ts"), "mpegts", gop)).unwrap());
        core.add_source(&format!("src-{j}"), ts.clone());
        let mut s = spec(PassKind::Stills, Some(Stills { frames: vec![45 * S, 75 * S], tile: Some(2), width: None, tonemap: None }), None);
        s.source = Some(Source { format: SourceFormat::Mpegts, seek_cs: 0, probe: None, video_codec: None });
        let (report, uploads) = run(&core, j, 6, &ts, s).await;
        assert_eq!(report.end, end, "{j}: {}", report.detail);
        assert_eq!(report.fault.as_deref(), fault, "{j}");
        if fault.is_none() {
            assert_eq!(uploads.iter().map(|(t, _)| *t).collect::<Vec<_>>(), [Target::Still { run: 6, index: 0 }]);
            assert_eq!(avif_size(&uploads[0].1), (128, 36));
        } else {
            assert!(uploads.is_empty());
        }
    }

    core.push(&Push::Cancel { job: "encode".into() }, &[]).await.unwrap();
    stop.cancel();
    let _ = tokio::time::timeout(LIMIT, task).await.expect("the worker stops");
    drop(w);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Passes with more times in one run than ffmpeg takes in a plain sum, on
/// the worker, each writing every sheet, a valid AVIF, with the right frame
/// in every cell: the most times a pass takes; a scrub strip (a frame every
/// 2 s over a title's first 4 minutes and last 2); four frames after each of
/// 30 chapters close enough to read in one run; and four after each of 30
/// spread over a DVD title, whose program stream is always one run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(all(
        under_test_found,
        under_test_floor,
        fixture_has = "libx264",
        fixture_has = "mpeg2video",
        fixture_has = "libaom-av1",
        under_test_has = "libaom-av1",
        under_test_has = "rawvideo",
        under_test_has = "libx264",
        under_test_has = "aac",
        under_test_muxer = "image2",
        under_test_muxer = "avif",
        under_test_muxer = "matroska"
    )),
    ignore = "needs the fixture ffmpeg's libx264, mpeg2video and libaom-av1, and an ffmpeg under test at the worker's floor with libaom-av1, rawvideo, libx264, aac, image2, avif and matroska"
)]
async fn a_stills_run_of_many_times_makes_every_still() {
    require(&["libx264", "mpeg2video", "libaom-av1"], &["libaom-av1", "rawvideo", "libx264", "aac"]);
    let dir = temp("many-stills");
    let read = |name: &str, args: &[&str]| Bytes::from(std::fs::read(slots(&dir, name, args)).unwrap());
    let mkv = read("n.mkv", &["-c:v", "libx264", "-qp", "0", "-f", "matroska"]);
    let vob = read("n.vob", &["-c:v", "mpeg2video", "-q:v", "1", "-f", "vob"]);
    let core = TestCore::start().await.unwrap();
    core.add_source("src-mkv", mkv.clone());
    core.add_source("src-vob", vob.clone());
    let (w, stop, task) = worker(&core, &dir).await;
    let checkin = core.wait_ready(LIMIT).await.expect("a check-in");
    assert!(checkin.ffmpeg.does_disc_and_menu_work());

    let chapters = |apart: u64| (0..30).flat_map(|c| (0..4).map(move |i| c * apart + S / 2 + i * S)).collect::<Vec<u64>>();
    let matroska = Source { format: SourceFormat::Matroska, seek_cs: 0, probe: None, video_codec: None };
    let program = Source { format: SourceFormat::Mpeg, video_codec: Some(InputVideoCodec::Mpeg2video), ..matroska };
    let cases: [(&str, &str, &Bytes, Source, u32, Vec<u64>, usize); 4] = [
        ("the most", "mkv", &mkv, matroska, 10, (0..MAX_STILL_FRAMES as u64).map(|i| i * S / 2).collect(), 1),
        ("a scrub strip", "mkv", &mkv, matroska, 10, (0..120).chain(140..200).map(|i| i * 2 * S).collect(), 2),
        ("close chapters", "mkv", &mkv, matroska, 4, chapters(10 * S), 1),
        ("a DVD's chapters", "vob", &vob, program, 4, chapters(13_200_000), 30),
    ];
    let mut failed = Vec::new();
    for (number, (case, source, data, format, columns, frames, runs)) in (1..).zip(cases) {
        assert_eq!(still_runs(&frames).len(), runs, "{case}");
        let stills = Stills { frames: frames.clone(), tile: Some(columns), width: None, tonemap: None };
        let (sheets, (_, rows)) = (stills.sheets(), stills.layout());
        let mut spec = spec(PassKind::Stills, Some(stills), None);
        spec.source = Some(format);
        let (report, uploads) = run(&core, source, number, data, spec).await;
        if report.end != PassEnd::PassDone {
            failed.push(format!(
                "{case}: {:?}, fault {:?}, exit {:?}, {} uploads: {}",
                report.end,
                report.fault,
                report.exit_code,
                uploads.len(),
                report.detail
            ));
            continue;
        }
        assert_eq!(
            uploads.iter().map(|(t, _)| *t).collect::<Vec<_>>(),
            (0..sheets).map(|index| Target::Still { run: number, index }).collect::<Vec<_>>(),
            "{case}"
        );
        let mut shown = Vec::new();
        for (target, avif) in &uploads {
            assert_eq!(avif_size(avif), (64 * columns, 36 * rows), "{case} {target:?}");
            shown.extend(sheet_slots(&dir, avif, columns as usize, rows as usize));
        }
        // The first frame at or after each time, by the slot it lies in.
        let want: Vec<u64> = frames.iter().map(|t| (t * 25).div_ceil(S) / 5).collect();
        assert_eq!(shown[..want.len()], want, "{case}");
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));

    stop.cancel();
    let _ = tokio::time::timeout(LIMIT, task).await.expect("the worker stops");
    drop(w);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 400 s at 25 frames a second, 64x36, each fifth of a second (a slot of
/// five frames) one flat colour that says its number (see
/// [`frame_number`]), encoded and wrapped as `args` say.
fn slots(dir: &std::path::Path, name: &str, args: &[&str]) -> std::path::PathBuf {
    let out = dir.join(name);
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    scryer_transcode_testcore::fixture::run_fixture(
        &[
            s(&["-f", "lavfi", "-i", "color=c=black:s=64x36:r=5:d=400,format=yuv420p,geq=lum=16+4*mod(N\\,50):cb=16+4*floor(N/50):cr=128,fps=25"]),
            s(&["-pix_fmt", "yuv420p", "-g", "12"]),
            s(args),
            vec![out.display().to_string()],
        ]
        .concat(),
    );
    out
}

/// The slot (see [`slots`]) each cell of a sheet of 64x36 stills shows, row
/// by row, read at the cell's middle.
fn sheet_slots(dir: &std::path::Path, avif: &[u8], columns: usize, rows: usize) -> Vec<u64> {
    let file = dir.join("sheet.avif");
    std::fs::write(&file, avif).unwrap();
    let out = std::process::Command::new(scryer_transcode_testcore::fixture::fixture_ffmpeg().unwrap())
        .args(["-v", "error", "-i"])
        .arg(&file)
        .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "yuv420p", "-"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (w, h) = (64 * columns, 36 * rows);
    assert_eq!(out.stdout.len(), w * h * 3 / 2);
    let cell = |i: usize| {
        let (x, y) = (i % columns * 64 + 32, i / columns * 36 + 18);
        frame_number(out.stdout[y * w + x], out.stdout[w * h + y / 2 * (w / 2) + x / 2])
    };
    (0..columns * rows).map(cell).collect()
}

/// The clip pass's own command, run by the ffmpeg under test on a source
/// it cannot seek (its standard input): ffmpeg says so in a line the
/// dialect names as [`faults::INPUT_SEEK_FAILED`], which fails the pass
/// rather than keep a clip from the wrong place. From the file itself the
/// same command seeks and names no fault.
#[test]
#[cfg_attr(
    not(all(under_test_found, under_test_floor, fixture_has = "libx264", fixture_has = "ac3", under_test_has = "libx264", under_test_has = "aac")),
    ignore = "needs the fixture ffmpeg's libx264 and ac3 encoders, and libx264 and aac in the ffmpeg under test"
)]
fn a_clip_from_a_source_that_cannot_seek_names_the_failed_seek() {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};

    use scryer_transcode_command::{Codecs, Filters, Input, PassContext, faults, translate_preview};
    use scryer_transcode_testcore::fixture::{local_dialect, localize};

    const LOCAL_URL: &str = "http://127.0.0.1:1/s/0";

    require(&["libx264", "ac3"], &["libx264", "aac"]);
    let dir = temp("clip-seek");
    // MPEG-TS, as a disc's titles are: ffmpeg's own seek fails on a pipe
    // and it says so.
    let src = av_source(&dir, "src", &["-c:a", "ac3", "-b:a", "192k"], 48000, "ts");
    let dialect = local_dialect();
    let clip = PreviewClip { start: 10 * S, length: 2 * S, tonemap: None };
    let mut spec = spec(PassKind::PreviewClip, None, Some(clip));
    spec.source = Some(Source { format: SourceFormat::Mpegts, seek_cs: 0, probe: None, video_codec: None });
    let faults_named = |input: &str, feed: Option<&std::path::Path>| -> (Vec<&'static str>, String) {
        let out = dir.join(if feed.is_some() { "piped" } else { "file" });
        std::fs::create_dir_all(&out).unwrap();
        let devices = std::collections::HashMap::new();
        let ctx = PassContext {
            input: Input::Link(LOCAL_URL),
            devices: &devices,
            filters: Filters::Unknown,
            decoders: Codecs::Unknown,
            encoders: Codecs::Unknown,
            fork: None,
        };
        let mut steps = translate_preview(&spec, &dialect, &ctx, None).expect("a clip pass");
        assert_eq!(steps.len(), 1);
        let command = steps.remove(0);
        let argv = localize(command, std::path::Path::new(input), &out, &out.join("side"));
        let mut child = Command::new(ffmpeg_under_test().unwrap())
            .args(["-hide_banner", "-y"])
            .args(dialect.log_level())
            .args(&argv)
            .current_dir(&out)
            .stdin(if feed.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let writer = feed.map(|f| {
            let (mut stdin, data) = (child.stdin.take().unwrap(), std::fs::read(f).unwrap());
            // ffmpeg may stop reading early; a broken pipe then is expected.
            std::thread::spawn(move || drop(stdin.write_all(&data)))
        });
        let mut log = String::new();
        child.stderr.take().unwrap().read_to_string(&mut log).unwrap();
        child.wait().unwrap();
        if let Some(w) = writer {
            w.join().unwrap();
        }
        (log.lines().filter_map(|l| dialect.fault(l)).collect(), log)
    };
    let (named, log) = faults_named("pipe:0", Some(&src));
    assert_eq!(named, [faults::INPUT_SEEK_FAILED], "{log}");
    let (named, log) = faults_named(&src.display().to_string(), None);
    assert_eq!(named, Vec::<&str>::new(), "{log}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Frame `n` of a [`numbered`] source, as its flat planes say once a
/// stills run has put them in full range.
fn frame_number(y: u8, cb: u8) -> u64 {
    let limited_y = f64::from(y) * 219.0 / 255.0 + 16.0;
    let limited_cb = (f64::from(cb) - 128.0) * 224.0 / 255.0 + 128.0;
    let step = |v: f64| ((v - 16.0) / 4.0).round().max(0.0) as u64;
    step(limited_cb) * 50 + step(limited_y)
}

/// 100 s at 25 frames a second, 64x36, each frame one flat colour that
/// says its number (see [`frame_number`]), in `format` with libx264
/// lossless, a key frame every `gop` frames and at no other frame.
fn numbered(dir: &std::path::Path, name: &str, format: &str, gop: u32) -> std::path::PathBuf {
    let out = dir.join(name);
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    scryer_transcode_testcore::fixture::run_fixture(
        &[
            s(&["-f", "lavfi", "-i", "color=c=black:s=64x36:r=25:d=100,format=yuv420p,geq=lum=16+4*mod(N\\,50):cb=16+4*floor(N/50):cr=128"]),
            s(&["-c:v", "libx264", "-qp", "0", "-pix_fmt", "yuv420p"]),
            s(&["-g", &gop.to_string(), "-keyint_min", &gop.to_string(), "-sc_threshold", "0", "-bf", "2", "-f", format]),
            vec![out.display().to_string()],
        ]
        .concat(),
    );
    out
}

/// The frame numbers a part a stills run wrote holds, in order.
fn part_frames(part: &std::path::Path) -> Vec<u64> {
    let out = std::process::Command::new(scryer_transcode_testcore::fixture::fixture_ffmpeg().unwrap())
        .args(["-v", "error", "-i"])
        .arg(part)
        .args(["-fps_mode", "passthrough", "-f", "rawvideo", "-pix_fmt", "yuv420p", "-"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    // The run keeps 64x36 (no width asked for): Y then Cb then Cr.
    let (y, c) = (64 * 36, 32 * 18);
    out.stdout.chunks_exact(y + 2 * c).map(|f| frame_number(f[y / 2 + 32], f[y + c / 2 + 16])).collect()
}

/// Each run of a stills pass, as the translator writes it and the ffmpeg
/// under test runs it, keeps the first frame at or after each of its
/// times, exactly, from a source it seeks to the pre-roll before the run's
/// first time: Matroska, and MPEG-TS with ffmpeg's default multiplex
/// delay, whose seek lands past the time asked. A time on a frame takes
/// that frame;
/// a microsecond past it takes the next. A run whose times lie past the
/// source's end keeps nothing, says so in its progress, and its seek
/// does not fail.
#[test]
#[cfg_attr(
    not(all(under_test_found, under_test_floor, fixture_has = "libx264")),
    ignore = "needs the fixture ffmpeg's libx264 encoder, and an ffmpeg under test"
)]
fn stills_runs_keep_the_first_frame_at_or_after_each_time() {
    use std::process::Command;

    use scryer_transcode_command::{Codecs, Filters, Input, PassContext, still_part_file, translate_preview};
    use scryer_transcode_testcore::fixture::{local_dialect, localize};

    const LOCAL_URL: &str = "http://127.0.0.1:1/s/0";
    let dir = temp("still-runs");
    let sources = [(numbered(&dir, "n.mkv", "matroska", 12), SourceFormat::Matroska, None), (numbered(&dir, "n.ts", "mpegts", 12), SourceFormat::Mpegts, None)];
    // Three runs (gaps past the bound), and one past the source's end.
    let times = vec![S, S + 1, 3_030_000, 40 * S, 40_020_000, 95_960_000, 150 * S];
    let want: [&[u64]; 4] = [&[25, 26, 76], &[1000, 1001], &[2399], &[]];
    let dialect = local_dialect();
    for (src, format, video_codec) in sources {
        let mut spec = spec(PassKind::Stills, Some(Stills { frames: times.clone(), tile: Some(4), width: None, tonemap: None }), None);
        spec.source = Some(Source { format, seek_cs: 0, probe: None, video_codec });
        let devices = std::collections::HashMap::new();
        let ctx = PassContext {
            input: Input::Link(LOCAL_URL),
            devices: &devices,
            filters: Filters::Unknown,
            decoders: Codecs::Unknown,
            encoders: Codecs::Unknown,
            fork: None,
        };
        let steps = translate_preview(&spec, &dialect, &ctx, None).expect("a stills pass");
        assert_eq!(steps.len(), want.len() + 1, "a run each and the layout");
        let out = dir.join(format!("{format:?}"));
        std::fs::create_dir_all(&out).unwrap();
        for (i, step) in steps[..want.len()].iter().enumerate() {
            let argv = localize(step.clone(), &src, &out, &out.join("side"));
            let run =
                Command::new(ffmpeg_under_test().unwrap()).args(["-hide_banner"]).args(dialect.log_level()).args(&argv).current_dir(&out).output().unwrap();
            let log = String::from_utf8_lossy(&run.stderr);
            assert!(run.status.success(), "{format:?} run {i}: {log}");
            assert_eq!(log.lines().filter_map(|l| dialect.fault(l)).collect::<Vec<_>>(), Vec::<&str>::new(), "{format:?} run {i}: {log}");
            // The worker's count of what a run kept: its last progress.
            let written = log.lines().filter_map(|l| l.strip_prefix("frame=")?.trim().parse::<u64>().ok()).last();
            assert_eq!(
                written,
                Some(want[i].len() as u64),
                "{format:?} run {i}: {:?} {argv:?}",
                if want[i].is_empty() { vec![] } else { part_frames(&out.join(still_part_file(i))) }
            );
            if !want[i].is_empty() {
                assert_eq!(part_frames(&out.join(still_part_file(i))), want[i], "{format:?} run {i}");
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The MPEG-TS demuxer lands on the first key frame at or after the time
/// it seeks to. With a key frame every 10 s, a run whose pre-roll holds
/// none lands past its first time: it keeps one frame and its progress
/// reaches [`STILL_RUN_LATE_US`], and its retry, with the wider pre-roll,
/// keeps the frames asked for. With a key frame every 40 s the retry of
/// the run at 75 s lands late too.
#[test]
#[cfg_attr(
    not(all(under_test_found, under_test_floor, fixture_has = "libx264")),
    ignore = "needs the fixture ffmpeg's libx264 encoder, and an ffmpeg under test"
)]
fn a_stills_run_that_lands_late_says_so_and_its_retry_keeps_the_frames() {
    use std::process::Command;

    use scryer_transcode_command::{
        Codecs, Filters, Input, PassContext, STILL_RUN_LATE_US, still_part_file, still_run_landed_late, translate_preview, translate_preview_retries,
    };
    use scryer_transcode_testcore::fixture::{local_dialect, localize};

    const LOCAL_URL: &str = "http://127.0.0.1:1/s/0";
    let dir = temp("still-late");
    let dialect = local_dialect();
    let times = vec![45 * S, 45 * S + 1, 75 * S];
    // Per key frame interval: for each run, the first try's frame count and
    // whether it landed late, then the retry's frames (None: late again).
    type Retried = Option<&'static [u64]>;
    let cases: [(u32, [Retried; 2]); 2] = [(250, [Some(&[1125, 1126]), Some(&[1875])]), (1000, [Some(&[1125, 1126]), None])];
    for (gop, retried) in cases {
        let src = numbered(&dir, &format!("g{gop}.ts"), "mpegts", gop);
        let mut spec = spec(PassKind::Stills, Some(Stills { frames: times.clone(), tile: Some(4), width: None, tonemap: None }), None);
        spec.source = Some(Source { format: SourceFormat::Mpegts, seek_cs: 0, probe: None, video_codec: None });
        let devices = std::collections::HashMap::new();
        let ctx = PassContext {
            input: Input::Link(LOCAL_URL),
            devices: &devices,
            filters: Filters::Unknown,
            decoders: Codecs::Unknown,
            encoders: Codecs::Unknown,
            fork: None,
        };
        let steps = translate_preview(&spec, &dialect, &ctx, None).expect("a stills pass");
        let retries = translate_preview_retries(&spec, &dialect, &ctx, None).expect("a stills pass");
        assert_eq!((steps.len(), retries.len()), (3, 3), "two runs and the layout");
        assert!(retries[0].is_some() && retries[1].is_some() && retries[2].is_none());
        let out = dir.join(format!("g{gop}"));
        std::fs::create_dir_all(&out).unwrap();
        // The run's frame count and last out_time_us, as the worker reads them.
        let run = |step: &scryer_transcode_command::Command| -> (Option<u64>, Option<i64>, String) {
            let argv = localize(step.clone(), &src, &out, &out.join("side"));
            // The retry overwrites its first try's part, as the worker runs it.
            let overwrite = step.argv.iter().take(2).any(|a| a == "-y");
            let r = Command::new(ffmpeg_under_test().unwrap())
                .args(["-hide_banner"])
                .args(overwrite.then_some("-y"))
                .args(dialect.log_level())
                .args(&argv)
                .current_dir(&out)
                .output()
                .unwrap();
            let log = String::from_utf8_lossy(&r.stderr);
            assert!(r.status.success(), "g{gop}: {log}");
            let last = |key: &str| log.lines().filter_map(|l| l.strip_prefix(key)).last().map(str::trim).map(str::to_string);
            (last("frame=").and_then(|v| v.parse().ok()), last("out_time_us=").and_then(|v| v.parse().ok()), format!("{argv:?}\n{log}"))
        };
        for (i, want) in retried.iter().enumerate() {
            let (frames, time, log) = run(&steps[i]);
            assert!(still_run_landed_late(time), "g{gop} run {i} landed late: {time:?} {log}");
            assert!(time.is_some_and(|t| t as u64 >= STILL_RUN_LATE_US));
            assert_eq!(frames, Some(1), "g{gop} run {i}: the late run keeps its first frame alone");
            let (frames, time, log) = run(retries[i].as_ref().unwrap());
            match want {
                Some(want) => {
                    assert!(!still_run_landed_late(time), "g{gop} run {i} retried: {time:?}");
                    assert_eq!(frames, Some(want.len() as u64), "g{gop} run {i} retried: {log}");
                    assert_eq!(part_frames(&out.join(still_part_file(i))), *want, "g{gop} run {i}");
                }
                None => assert!(still_run_landed_late(time), "g{gop} run {i} retried lands late again: {time:?}"),
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every way a stills pass writes a picture gives an AVIF a browser takes:
/// its `av1C` is there and says what the coded picture does, as do its size,
/// depth and colour ([`Avif::still`]); the source's colour description is
/// carried and the range is full. One still (a menu background), several
/// sheets from one run, and a sheet laid out from several runs' parts; from
/// progressive and interlaced H.264 in MPEG-TS.
#[test]
#[cfg_attr(
    not(all(
        under_test_found,
        under_test_floor,
        fixture_has = "libx264",
        under_test_has = "libaom-av1",
        under_test_has = "rawvideo",
        under_test_muxer = "image2",
        under_test_muxer = "avif",
        under_test_muxer = "matroska"
    )),
    ignore = "needs the fixture ffmpeg's libx264 encoder, and an ffmpeg under test at the worker's floor with libaom-av1, rawvideo, image2, avif and matroska"
)]
fn every_still_is_an_avif_whose_configuration_matches_its_picture() {
    use std::process::Command;

    use scryer_transcode_command::{Codecs, Filters, Input, PassContext, still_file, translate_preview};
    use scryer_transcode_testcore::fixture::{local_dialect, localize, run_fixture};

    const LOCAL_URL: &str = "http://127.0.0.1:1/s/0";
    require(&["libx264"], &["libaom-av1", "rawvideo"]);
    let dir = temp("still-avif");
    let dialect = local_dialect();
    let bt709 = Colour { primaries: 1, transfer: 1, matrix: 1, full_range: true };
    let unspecified = Colour { primaries: 2, transfer: 2, matrix: 2, full_range: true };
    let tagged = "setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709,";
    let sources = [("progressive", tagged, &[][..], bt709), ("interlaced", "", &["-flags", "+ildct+ilme", "-x264opts", "tff=1"][..], unspecified)];
    for (name, colour_filter, fields, colour) in sources {
        let src = dir.join(format!("{name}.ts"));
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        run_fixture(
            &[
                s(&["-f", "lavfi", "-i", "testsrc2=size=320x180:rate=25:duration=40", "-vf", &format!("{colour_filter}format=yuv420p")]),
                s(&["-c:v", "libx264", "-preset", "veryfast", "-g", "25"]),
                s(fields),
                s(&["-f", "mpegts", &src.display().to_string()]),
            ]
            .concat(),
        );
        // Times, frames a row, width, and the size of each file expected.
        let seconds = |v: &[u64]| v.iter().map(|t| t * S).collect::<Vec<_>>();
        let long: Vec<u64> = (0..70).map(|i| 5 * S + i * S / 5).collect();
        let cases: [(&str, Vec<u64>, Option<u32>, Option<u32>, &[(u32, u32)]); 3] = [
            ("still", seconds(&[4]), None, None, &[(320, 180)]),
            ("sheets", long, Some(10), Some(64), &[(640, 216), (640, 216)]),
            ("runs", seconds(&[1, 2, 30]), Some(2), Some(64), &[(128, 72)]),
        ];
        for (case, frames, tile, width, want) in cases {
            let mut spec = spec(PassKind::Stills, Some(Stills { frames, tile, width, tonemap: None }), None);
            spec.source = Some(Source { format: SourceFormat::Mpegts, seek_cs: 0, probe: None, video_codec: None });
            let devices = std::collections::HashMap::new();
            let ctx = PassContext {
                input: Input::Link(LOCAL_URL),
                devices: &devices,
                filters: Filters::Unknown,
                decoders: Codecs::Unknown,
                encoders: Codecs::Unknown,
                fork: None,
            };
            let out = dir.join(format!("{name}-{case}"));
            std::fs::create_dir_all(&out).unwrap();
            for step in translate_preview(&spec, &dialect, &ctx, None).expect("a stills pass") {
                let argv = localize(step, &src, &out, &out.join("side"));
                let run =
                    Command::new(ffmpeg_under_test().unwrap()).args(["-hide_banner"]).args(dialect.log_level()).args(&argv).current_dir(&out).output().unwrap();
                assert!(run.status.success(), "{name} {case}: {}", String::from_utf8_lossy(&run.stderr));
            }
            for (i, size) in want.iter().enumerate() {
                let data = std::fs::read(out.join(still_file(i as u32))).unwrap();
                let a = Avif::still(&data).unwrap_or_else(|e| panic!("{name} {case} {i}: {e:#}"));
                assert_eq!((a.width, a.height), *size, "{name} {case} {i}");
                assert!(is_yuv420p8(&a.coding), "{name} {case} {i}: {a:?}");
                assert_eq!(a.colour, colour, "{name} {case} {i}");
            }
            assert!(!out.join(still_file(want.len() as u32)).exists(), "{name} {case}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
