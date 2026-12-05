//! The worker's probes against the ffmpeg under test (see
//! `scryer_transcode_testcore::fixture`). Here rather than in the worker
//! so the test runner lists it as ignored when there is no ffmpeg.

use scryer_transcode_link::checkin::{FfmpegSource, ProbeFailure};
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
    assert_eq!(std::fs::read_dir(d.join("p")).unwrap().count(), 0, "probe files are removed");
    let _ = std::fs::remove_dir_all(&d);
}
