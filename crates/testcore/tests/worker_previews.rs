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
        under_test_has = "rawvideo",
        under_test_muxer = "matroska",
        under_test_filter = "select",
        under_test_filter = "tile",
        under_test_filter = "concat",
        under_test_filter = "scale",
        under_test_filter = "format"
    )),
    ignore = "needs the fixture ffmpeg's libx264 and ac3 encoders, and libaom-av1, rawvideo, libx264, aac, select, tile, concat, scale, format, image2, avif and matroska in the ffmpeg under test"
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
    assert!(checkin.previews, "the ffmpeg under test lists select, tile, concat, libaom-av1, rawvideo, image2, avif and matroska");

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
/// says its number (see [`frame_number`]), in `format` with `codec`.
fn numbered(dir: &std::path::Path, name: &str, codec: &[&str], format: &str) -> std::path::PathBuf {
    let out = dir.join(name);
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    scryer_transcode_testcore::fixture::run_fixture(
        &[
            s(&["-f", "lavfi", "-i", "color=c=black:s=64x36:r=25:d=100,format=yuv420p,geq=lum=16+4*mod(N\\,50):cb=16+4*floor(N/50):cr=128"]),
            s(codec),
            s(&["-g", "12", "-bf", "2", "-f", format]),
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
    let lossless = ["-c:v", "libx264", "-qp", "0", "-pix_fmt", "yuv420p"];
    let sources = [
        (numbered(&dir, "n.mkv", &lossless, "matroska"), SourceFormat::Matroska, None),
        (numbered(&dir, "n.ts", &lossless, "mpegts"), SourceFormat::Mpegts, None),
    ];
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
