//! The real worker, on the ffmpeg under test, against the reference core:
//! a stills pass and a clip run on the preview resource while a pass of
//! another job holds the encoder, and upload their files.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use scryer_transcode_command::{PassKind, PassSpec, PreviewClip, SideTrack, Source, SourceFormat, Stills};
use scryer_transcode_link::api::{Target, UNIT};
use scryer_transcode_link::crc64;
use scryer_transcode_link::log::Level;
use scryer_transcode_link::messages::{PassEnd, PassReport, PrefetchUnit, Push};
use scryer_transcode_testcore::fixture::{av_source, ffmpeg_under_test, require, temp};
use scryer_transcode_testcore::server::{Event, TestCore};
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
        stills,
        preview_clip,
        compare: None,
    }
}

async fn job(core: &TestCore, job: &str, resource: Option<&str>, data: &Bytes) {
    let head = data.slice(..(UNIT as usize).min(data.len()));
    let unit = PrefetchUnit { index: 0, len: head.len() as u32, crc: crc64(&head) };
    let push = Push::Job {
        resource: resource.map(String::from),
        drive: None,
        job: job.into(),
        handle: format!("src-{job}"),
        size: data.len() as u64,
        prefetch: vec![unit],
        slice_units: Some(4),
    };
    core.push(&push, &head).await.unwrap();
}

/// The preview `job` pushed (this core ends a job at its done pass), then
/// each upload of its pass until its report.
async fn run(core: &TestCore, job: &str, run: u32, data: &Bytes, spec: PassSpec) -> (Box<PassReport>, Vec<(Target, Vec<u8>)>) {
    self::job(core, job, Some("preview"), data).await;
    core.push(&Push::Pass { job: job.into(), run, spec: Box::new(spec), keep_from: None, mapped: None }, &[]).await.unwrap();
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
    (report, uploads)
}

/// The width and height an AVIF file's image spatial extents (`ispe`)
/// state, after checking it is an ISO file of the `avif` brand.
fn avif_size(data: &[u8]) -> (u32, u32) {
    assert_eq!(&data[4..12], b"ftypavif", "an AVIF starts with its ftyp box and the avif brand");
    let at = data.windows(4).position(|w| w == b"ispe").expect("an ispe box");
    let word = |i: usize| u32::from_be_bytes(data[i..i + 4].try_into().unwrap());
    // After the box type: version and flags, then width and height.
    (word(at + 8), word(at + 12))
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
        under_test_filter = "select",
        under_test_filter = "tile",
        under_test_filter = "scale",
        under_test_filter = "format"
    )),
    ignore = "needs the fixture ffmpeg's libx264 and ac3 encoders, and libaom-av1, libx264, aac, select, tile, scale, format, image2 and avif in the ffmpeg under test"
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
    let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), ffmpeg_under_test().expect("an ffmpeg under test"));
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
    let checkin = core.wait_for(LIMIT, |e| if let Event::CheckIn(c) = e { Some(c) } else { None }).await.expect("a check-in");
    assert!(checkin.previews, "the ffmpeg under test lists select, tile, libaom-av1, image2 and avif");

    // The encoder's pass holds it until its job is cancelled.
    let started = Arc::new(tokio::sync::Notify::new());
    fault::inject("encode", Fault::HoldUntilCancelled(started.clone()), 1);
    job(&core, "encode", None, &data).await;
    core.push(&Push::Pass { job: "encode".into(), run: 0, spec: Box::new(spec(PassKind::Transcode, None, None)), keep_from: None, mapped: None }, &[])
        .await
        .unwrap();
    tokio::time::timeout(LIMIT, started.notified()).await.expect("the encode holds the encoder");

    // Seven frames, 3 a row, 64 pixels wide: three rows in one sheet.
    job(&core, "still", Some("preview"), &data).await;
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
    // The last `avc1`: the first is a brand the file type box lists.
    let avc1 = mp4.windows(4).rposition(|w| w == b"avc1").expect("an H.264 sample entry") + 4;
    let size = |at: usize| u16::from_be_bytes([mp4[at], mp4[at + 1]]);
    assert_eq!((size(avc1 + 24), size(avc1 + 26)), (852, 480));
    let mp4a = mp4.windows(4).position(|w| w == b"mp4a").expect("an AAC sample entry") + 4;
    assert_eq!(size(mp4a + 16), 2, "channels");

    core.push(&Push::Cancel { job: "encode".into() }, &[]).await.unwrap();
    stop.cancel();
    let _ = tokio::time::timeout(LIMIT, task).await.expect("the worker stops");
    drop(w);
    let _ = std::fs::remove_dir_all(&dir);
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
        let command = translate_preview(&spec, &dialect, &ctx, None).expect("a clip pass");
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
