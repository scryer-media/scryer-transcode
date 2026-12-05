//! The worker's probes against the ffmpeg under test (see
//! `scryer_transcode_testcore::fixture`). Here rather than in the worker
//! so the test runner lists it as ignored when there is no ffmpeg.

use scryer_transcode_link::checkin::{FfmpegSource, Licence, MAX_CHECKIN, MediaKind, ProbeFailure};
use scryer_transcode_testcore::fixture::{ffmpeg_under_test, temp};
use scryer_transcode_worker::probe::probe_all;

/// The ffmpeg under test: found, able to encode video with at least one
/// listed software encoder or one hardware encoder whose probe passed, and
/// every hardware probe either passed or failed with a typed kind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(not(under_test_found), ignore = "needs an ffmpeg under test: SCRYER_TX_FFMPEG, or an ffmpeg on PATH")]
async fn the_local_ffmpeg_is_probed() {
    let ffmpeg = ffmpeg_under_test().expect("no ffmpeg under test");
    let d = temp("probe");
    let p = probe_all(&ffmpeg, FfmpegSource::Operator, &d.join("p")).await;
    let f = p.ffmpeg.unwrap();
    assert!(f.found && f.version.as_deref().is_some_and(|v| v.starts_with("ffmpeg version")));
    for pr in &p.hardware.probes {
        eprintln!("probe {:?} {} {:?} -> {:?}", pr.kind, pr.name, pr.family, pr.failure);
        assert!(pr.failure != Some(ProbeFailure::Unknown), "{pr:?}");
    }
    assert!(p.software_video + p.hardware_video > 0, "no video encoder: software {:?}, probes {:?}", f.encoders, p.hardware.probes);
    // Every listing of the real binary reads, and the whole report fits
    // the check-in many times over.
    let c = &f.capabilities;
    assert!(c.unavailable.is_empty(), "{:?}", c.unavailable);
    for (what, n) in [
        ("decoders", c.decoders.len()),
        ("encoders", c.encoders.len()),
        ("video encoder details", c.video_encoders.len()),
        ("demuxers", c.demuxers.len()),
        ("muxers", c.muxers.len()),
        ("filters", c.filters.len()),
        ("bitstream filters", c.bitstream_filters.len()),
        ("input protocols", c.input_protocols.len()),
        ("output protocols", c.output_protocols.len()),
        ("configure flags", c.build.configuration.len()),
        ("libraries", c.build.libraries.len()),
    ] {
        eprintln!("{what}: {n}");
        assert!(n > 0, "no {what}");
    }
    assert!(c.encoders.iter().chain(&c.decoders).all(|e| e.kind != MediaKind::Unknown), "every codec has a kind");
    assert!(c.demuxers.iter().any(|d| d.starts_with("matroska")) && c.muxers.iter().any(|m| m == "matroska"));
    assert!(c.build.configuration.iter().all(|f| !f.contains('/') && !f.starts_with("--prefix")), "{:?}", c.build.configuration);
    assert_ne!(c.build.licence, Licence::Unknown);
    for d in &c.video_encoders {
        eprintln!("{} {:?}: depths {:?}, profiles {:?}", d.name, d.encoder, d.bit_depths, d.profiles);
        assert!(!d.pixel_formats.is_empty(), "{d:?}");
    }
    let size = serde_json::to_vec(&f).unwrap().len();
    eprintln!("ffmpeg facts: {size} bytes of JSON");
    assert!(size * 16 < MAX_CHECKIN);
    assert_eq!(std::fs::read_dir(d.join("p")).unwrap().count(), 0, "probe files are removed");
    let _ = std::fs::remove_dir_all(&d);
}
