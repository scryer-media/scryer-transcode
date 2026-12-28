//! Explicit hardware smoke test. Pass one Linux optical device and use a
//! private temporary directory. The worker connects only to a loopback core.
use anyhow::{Context, Result, ensure};
use scryer_transcode_command::{PassKind, PassSpec};
use scryer_transcode_link::api::Target;
use scryer_transcode_link::checkin::DriveState;
use scryer_transcode_link::messages::{DriveSource, PassEnd, Push};
use scryer_transcode_link::navigation::decode;
use scryer_transcode_testcore::server::{Event, TestCore};
use scryer_transcode_testcore::standin::disc_ffmpeg;
use scryer_transcode_worker::config::WorkerConfig;
use scryer_transcode_worker::logging::Logger;
use scryer_transcode_worker::worker::Worker;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const LIMIT: Duration = Duration::from_secs(120);

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    ensure!(cfg!(target_os = "linux") && std::env::args_os().len() == 2, "expected one Linux optical drive");
    tokio::time::timeout(LIMIT, navigate()).await?
}

async fn navigate() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("native-navigation-{}", std::process::id()));
    std::fs::create_dir(&dir)?;
    let core = TestCore::start().await?;
    let mut cfg = WorkerConfig::new(dir.join("state"), dir.join("scratch"), disc_ffmpeg(&dir));
    cfg.optical.reading = scryer_transcode_worker::config::DiscReading::On;
    cfg.optical.drives = vec![std::env::args_os().nth(1).context("missing device")?.into()];
    cfg.scratch_floor_bytes = 0;
    cfg.core = Some(core.addr.to_string());
    cfg.enrol = Some(core.enrolment());
    let stop = CancellationToken::new();
    let worker = Worker::new(cfg, Logger::quiet(), stop.clone()).await?;
    let runner = tokio::spawn(worker.run());
    let drive = core
        .wait_for(LIMIT, |e| match e {
            Event::CheckIn(c) if c.ffmpeg.does_disc_and_menu_work() => c.optical?.drives.into_iter().next(),
            _ => None,
        })
        .await
        .context("missing optical check-in")?;
    ensure!(drive.state == DriveState::Ready, "drive state {:?}", drive.state);
    let source = DriveSource { drive: drive.id, generation: drive.generation, fingerprint: None };
    let job = Push::Job {
        title: None,
        kept: None,
        job: "nav".into(),
        resource: Some(format!("drive:{}", source.drive)),
        drive: Some(source),
        handle: String::new(),
        size: 0,
        prefetch: vec![],
        slice_units: None,
    };
    let pass = Push::Pass {
        menu_language: None,
        early_previews: false,
        title: None,
        job: "nav".into(),
        run: 1,
        keep_from: None,
        mapped: None,
        resume: None,
        spec: Box::new(PassSpec {
            kind: PassKind::DiscNavigation,
            source: None,
            threads: None,
            video: None,
            tracks: vec![],
            covers: false,
            attachments: false,
            audio_arguments: vec![],
            compare: None,
            length_us: None,
            disc_read: None,
            title_read: None,
            range_read: None,
            stills: None,
            preview_clip: None,
            menu_text: None,
        }),
    };
    core.push(&job, &[]).await?;
    core.push(&pass, &[]).await?;
    let frame = core
        .wait_for(LIMIT, |e| match e {
            Event::Uploaded { job, target: Target::Navigation { run: 1 }, data } if job == "nav" => Some(Ok(data)),
            Event::Report { job, run: 1, report } if job == "nav" => Some(Err(report.end)),
            _ => None,
        })
        .await
        .context("missing navigation")?
        .map_err(|end| anyhow::anyhow!("navigation ended early {end:?}"))?;
    let end = core
        .wait_for(LIMIT, |e| match e {
            Event::Report { job, run: 1, report } if job == "nav" => Some(report.end),
            _ => None,
        })
        .await
        .context("missing report")?;
    ensure!(end == PassEnd::PassDone, "unexpected report {end:?}");
    stop.cancel();
    runner.await??;
    let nav = decode(&frame).map_err(|end| anyhow::anyhow!("invalid navigation {end:?}"))?;
    let mut index = false;
    let (mut playlists, mut clips, mut streams) = (0, 0, 0);
    for (i, entry) in nav.entries.iter().enumerate() {
        let data = nav.contents(i).unwrap_or_default();
        match entry.path.as_str() {
            "BDMV/INDEX.BDMV" => index = data.starts_with(b"INDX"),
            path if path.ends_with(".MPLS") && data.starts_with(b"MPLS") => playlists += 1,
            path if path.ends_with(".CLPI") && data.starts_with(b"HDMV") => clips += 1,
            path if path.starts_with("BDMV/STREAM/") => {
                ensure!(nav.contents(i).is_none(), "unexpected stream payload");
                streams += 1;
            }
            _ => {}
        }
    }
    println!("frame_bytes={} entries={} index={index} playlists={playlists} clips={clips} streams={streams}", frame.len(), nav.entries.len());
    ensure!(index && playlists > 0 && clips > 0 && streams > 0, "incomplete Blu-ray navigation");
    Ok(())
}
