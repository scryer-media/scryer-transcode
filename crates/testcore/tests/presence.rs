//! A DVD title's remux lists the streams its source holds before it runs,
//! through the ffmpeg under test: a stream the title declares and its bytes
//! do not hold is not listed, and the copy leaves it out by id. The real
//! worker does so over its loopback link, which serves only the ffmpeg it
//! started.

use scryer_transcode_command::{
    Codecs, DefaultFlag, Filters, Input, InputVideoCodec, PassContext, PassKind, PassSpec, Probe, SideTrack, Source, SourceFormat, Title, keep_present,
    translate_presence,
};
use scryer_transcode_testcore::fixture::{decoders, ffmpeg_under_test, require, run_fixture, temp};

/// How far the title's passes may read to find its streams.
const PROBE_BYTES: u64 = 16 << 20;

/// A DVD video object: MPEG-2 video at 0x1e0 and AC-3 at 0x80, which the
/// DVD muxer numbers so; no subpicture stream. `seconds` of it, at the
/// constant 8 Mbit/s of video that sets its size.
fn title(dir: &std::path::Path, seconds: u32) -> std::path::PathBuf {
    let src = dir.join("title.vob");
    let s = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    run_fixture(&s(&[
        "-f",
        "lavfi",
        "-i",
        &format!("testsrc=size=720x480:rate=30000/1001:duration={seconds}"),
        "-f",
        "lavfi",
        "-i",
        &format!("sine=f=440:d={seconds}"),
        "-c:v",
        "mpeg2video",
        "-b:v",
        "8M",
        "-minrate",
        "8M",
        "-maxrate",
        "8M",
        "-bufsize",
        "1835k",
        "-c:a",
        "ac3",
        "-f",
        "dvd",
        &src.display().to_string(),
    ]));
    src
}

/// The title's remux, declaring a subpicture stream (0x20) as well.
fn remux() -> PassSpec {
    PassSpec {
        threads: None,
        source: Some(Source {
            format: SourceFormat::Mpeg,
            seek_cs: 0,
            probe: Some(Probe { duration_us: 60_000_000, bytes: PROBE_BYTES }),
            video_codec: Some(InputVideoCodec::Mpeg2video),
        }),
        video: None,
        tracks: vec![copy(0x1e0), copy(0x80), copy(0x20)],
        attachments: false,
        covers: false,
        kind: PassKind::Remux,
        audio_arguments: Vec::new(),
        length_us: None,
        disc_read: None,
        title_read: None,
        range_read: None,
        stills: None,
        preview_clip: None,
        menu_text: None,
        compare: None,
    }
}

fn copy(id: u32) -> SideTrack {
    SideTrack::Copy { stream: 0, stream_id: Some(id), drop_before: None, subtitle: None, title: Title::Keep, default: DefaultFlag::Keep }
}

#[tokio::test]
#[cfg_attr(
    not(all(fixture_has = "mpeg2video", fixture_has = "ac3", under_test_found)),
    ignore = "needs the fixture ffmpeg's mpeg2video and ac3 encoders and an ffmpeg under test"
)]
async fn a_declared_stream_the_program_stream_lacks_is_not_carried() {
    require(&["mpeg2video", "ac3"], &[]);
    let dir = temp("presence");
    let src = title(&dir, 2);
    let spec = remux();
    let ffmpeg = ffmpeg_under_test().unwrap();
    let listed = decoders(&ffmpeg);
    let devices = Default::default();
    let path = src.display().to_string();
    let ctx = PassContext {
        input: Input::File(&path),
        devices: &devices,
        filters: Filters::Unknown,
        decoders: Codecs::Listed(&listed),
        encoders: Codecs::Unknown,
        fork: None,
    };
    let c = translate_presence(&spec, &ctx).unwrap();
    let present = scryer_transcode_worker::probe::presence(&ffmpeg, &c.argv, drop).await.unwrap();
    // The DVD muxer's navigation packets (0x1bf) are a stream too.
    assert!(present.contains(&0x1e0) && present.contains(&0x80) && !present.contains(&0x20), "{present:x?}");
    let (kept, carried) = keep_present(&spec, &present);
    assert_eq!(carried, [0x1e0, 0x80]);
    assert_eq!(kept.tracks, [copy(0x1e0), copy(0x80)]);
}

/// The real worker runs a DVD title's remux from the core over its loopback
/// link: the listing's ffmpeg is served the source like the pass's own, so
/// the declared stream the bytes lack is left out and the remux is done.
/// The listing may read further into the title than a pass's hold, which
/// only finished segments move, lets the cache keep on scratch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(all(fixture_has = "mpeg2video", fixture_has = "ac3", under_test_found, under_test_floor)),
    ignore = "needs the fixture ffmpeg's mpeg2video and ac3 encoders and an ffmpeg under test at the worker's floor"
)]
async fn the_worker_lists_a_linked_title_s_streams() {
    use std::sync::Arc;
    use std::time::Duration;

    use bytes::Bytes;
    use scryer_transcode_link::api::UNIT;
    use scryer_transcode_link::crc64;
    use scryer_transcode_link::log::Level;
    use scryer_transcode_link::messages::{PassEnd, PrefetchUnit, Push};
    use scryer_transcode_testcore::server::{Event, TestCore};
    use scryer_transcode_worker::config::WorkerConfig;
    use scryer_transcode_worker::logging::Logger;
    use scryer_transcode_worker::worker::Worker;

    const LIMIT: Duration = Duration::from_secs(300);
    const SLICE_UNITS: u32 = 4;
    require(&["mpeg2video", "ac3"], &[]);
    let dir = temp("presence-link");
    let data = Bytes::from(std::fs::read(title(&dir, 15)).unwrap());
    let core = TestCore::start().await.unwrap();
    core.add_source("src-dvd", data.clone());
    let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), ffmpeg_under_test().expect("an ffmpeg under test"));
    cfg.enrol = Some(core.enrolment());
    cfg.core = Some(core.addr.to_string());
    cfg.scratch_floor_bytes = 0;
    cfg.cache_units = 16;
    let kept = scryer_transcode_worker::cache::hold_cap(cfg.cache_units, SLICE_UNITS.into()) as u64 * UNIT;
    assert!(data.len() as u64 > kept && kept < PROBE_BYTES, "a title of {} bytes, a hold of {kept}", data.len());
    cfg.nice = false;
    cfg.intervals.heartbeat = Duration::from_millis(200);
    let stop = tokio_util::sync::CancellationToken::new();
    let w: Arc<Worker> = Worker::new(cfg, Logger::stderr(Level::Warn), stop.clone()).await.expect("worker");
    let r = w.clone();
    let task = tokio::spawn(async move { r.run().await });
    core.wait_for(LIMIT, |e| if let Event::CheckIn(c) = e { Some(c) } else { None }).await.expect("a check-in");

    let head = data.slice(..(UNIT as usize).min(data.len()));
    let prefetch = vec![PrefetchUnit { index: 0, len: head.len() as u32, crc: crc64(&head) }];
    let job = Push::Job {
        title: None,
        kept: None,
        resource: None,
        drive: None,
        job: "dvd".into(),
        handle: "src-dvd".into(),
        size: data.len() as u64,
        prefetch,
        slice_units: Some(SLICE_UNITS),
    };
    core.push(&job, &head).await.unwrap();
    core.push(
        &Push::Pass {
            menu_language: None,
            early_previews: false,
            title: None,
            job: "dvd".into(),
            run: 0,
            spec: Box::new(remux()),
            keep_from: Some(0),
            mapped: None,
            resume: None,
        },
        &[],
    )
    .await
    .unwrap();
    let report = core
        .wait_for(LIMIT, |e| match e {
            Event::Report { job, report, .. } if job == "dvd" => Some(report),
            Event::Parked { report, .. } => panic!("the job was parked: {report:?}"),
            _ => None,
        })
        .await
        .expect("a report");
    assert_eq!(report.end, PassEnd::PassDone, "{}", report.detail);
    assert_eq!(report.carried, Some(vec![0x1e0, 0x80]), "{}", report.detail);

    stop.cancel();
    let _ = tokio::time::timeout(LIMIT, task).await.expect("the worker stops");
    drop(w);
    let _ = std::fs::remove_dir_all(&dir);
}
