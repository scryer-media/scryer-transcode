//! The worker's probes against the ffmpeg under test (see
//! `scryer_transcode_testcore::fixture`). Here rather than in the worker
//! so the test runner lists it as ignored when there is no ffmpeg.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use scryer_transcode_command::Os;
use scryer_transcode_link::checkin::{FfmpegSource, Licence, MAX_CHECKIN, MediaKind, ProbeFailure, ProbeKind};
use scryer_transcode_link::listings::{self, Listings, Output, Query};
use scryer_transcode_testcore::fixture::{ffmpeg_under_test, temp};
use scryer_transcode_worker::probe::{ProbeDepth, probe_all, probe_encode_args, render_nodes};

/// Run one query the way a caller outside the worker would: its own
/// process, standard output only.
fn run_query(ffmpeg: &Path, query: Query) -> Option<(bool, Vec<u8>)> {
    let out = Command::new(ffmpeg).args(query.args()).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    Some((out.status.success(), out.stdout))
}

fn output(ran: &Option<(bool, Vec<u8>)>) -> Option<Output<'_>> {
    ran.as_ref().map(|(success, stdout)| Output { success: *success, stdout })
}

/// The listings read through the library alone, with no worker code.
fn read_through_library(ffmpeg: &Path, source: FfmpegSource) -> listings::Assembled {
    let version = listings::read_version(output(&run_query(ffmpeg, Query::Version))).expect("-version ran");
    let ran: Vec<_> = listings::LISTINGS.iter().map(|q| run_query(ffmpeg, *q)).collect();
    let encoders = listings::read_encoders(output(&ran[0]));
    let dialect = version.dialect(Os::this_build());
    let queries = encoders.as_ref().map_or_else(|_| vec![], |e| listings::encoder_help_queries(dialect.as_ref(), e));
    let encoder_help = queries.into_iter().map(|q| listings::read_encoder_help(q, output(&run_query(ffmpeg, q)))).collect();
    let read = Listings {
        encoders,
        decoders: listings::read_decoders(output(&ran[1])),
        hwaccels: listings::read_hwaccels(output(&ran[2])),
        demuxers: listings::read_demuxers(output(&ran[3])),
        muxers: listings::read_muxers(output(&ran[4])),
        filters: listings::read_filters(output(&ran[5])),
        bitstream_filters: listings::read_bitstream_filters(output(&ran[6])),
        protocols: listings::read_protocols(output(&ran[7])),
        build_configuration: listings::read_build_configuration(output(&ran[8])),
        encoder_help,
    };
    listings::assemble(source, &version, read)
}

/// A caller that runs each listing itself and hands the bytes to the
/// library gets exactly the ffmpeg facts the worker reports for the same
/// binary.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(not(under_test_found), ignore = "needs an ffmpeg under test: SCRYER_TX_FFMPEG, or an ffmpeg on PATH")]
async fn the_library_reads_what_the_worker_reports() {
    let ffmpeg = ffmpeg_under_test().expect("no ffmpeg under test");
    let d = temp("probe-library");
    let p = probe_all(&ffmpeg, FfmpegSource::Operator, &d.join("p")).await;
    let path = ffmpeg.clone();
    let read = tokio::task::spawn_blocking(move || read_through_library(&path, FfmpegSource::Operator));
    let lib = tokio::time::timeout(Duration::from_secs(600), read).await.expect("the listings finish").unwrap();
    let worker = p.ffmpeg.unwrap();
    assert!(worker.found && worker.capabilities.unavailable.is_empty(), "{:?}", worker.capabilities.unavailable);
    assert!(!worker.capabilities.video_encoders.is_empty());
    assert_eq!(lib.ffmpeg, worker);
    assert_eq!(lib.hwaccels, p.hardware.hwaccels);
    let _ = std::fs::remove_dir_all(&d);
}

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

/// Every hardware encoder whose 8-bit probe passed has a depth entry, and
/// each depth it is reported to encode is the depth its probe encode
/// writes, read back by mediaprobe.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(not(under_test_found), ignore = "needs an ffmpeg under test: SCRYER_TX_FFMPEG, or an ffmpeg on PATH")]
async fn reported_depths_are_the_depths_written() {
    let ffmpeg = ffmpeg_under_test().expect("no ffmpeg under test");
    let d = temp("probe-depths");
    let p = probe_all(&ffmpeg, FfmpegSource::Operator, &d.join("p")).await;
    let passed = p.hardware.probes.iter().filter(|pr| pr.kind == ProbeKind::Encode && pr.passed()).count();
    assert_eq!(p.hardware.encoder_depths.len(), passed, "{:?}", p.hardware.encoder_depths);
    let nodes = render_nodes();
    for e in &p.hardware.encoder_depths {
        eprintln!("{} {:?} {:?}: depths {:?}, 10-bit failure {:?}", e.encoder, e.family, e.device, e.bit_depths, e.ten_bit_failure);
        assert!(e.bit_depths.first() == Some(&8) && e.bit_depths.iter().all(|b| [8, 10].contains(b)), "{e:?}");
        assert!(!(e.bit_depths.contains(&10) && e.ten_bit_failure.is_some()), "{e:?}");
        let node = e.device.as_ref().map(|id| nodes.iter().find(|(n, _)| n == id).expect("a probed device").1.as_str());
        for depth in &e.bit_depths {
            let out = d.join(format!("{}-{depth}.mkv", e.encoder));
            let args = probe_encode_args(&e.encoder, e.family, node, if *depth == 10 { ProbeDepth::Ten } else { ProbeDepth::Eight }, &out);
            assert!(Command::new(&ffmpeg).args(&args).status().unwrap().success(), "{args:?}");
            let streams = mediaprobe::probe(&out).unwrap().streams;
            assert_eq!(streams[0].metadata.bit_depth, Some(i32::from(*depth)), "{} at {depth}: {:?}", e.encoder, streams[0].metadata);
        }
    }
    let _ = std::fs::remove_dir_all(&d);
}
