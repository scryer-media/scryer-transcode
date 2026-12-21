//! Reads which encoders the fixture ffmpeg and the ffmpeg under test have
//! (see `src/fixture.rs` for which binary is which), and sets cfgs a test
//! names in its `ignore` condition:
//!
//! - `fixture_has = "<encoder>"`, `under_test_has = "<encoder>"`;
//! - `under_test_filter = "<filter>"`: a filter the ffmpeg under test lists;
//! - `under_test_muxer = "<muxer>"`: a muxer the ffmpeg under test lists;
//! - `under_test_found`: there is an ffmpeg under test;
//! - `under_test_floor`: its release meets the worker's floor;
//! - `under_test_video`: it has the video encoder passes are composed with.
//!
//! A test whose needs are not met is then listed by the test runner as
//! ignored, with the reason naming what it needs, instead of passing
//! without exercising anything.

use std::path::PathBuf;
use std::process::Command;

#[path = "src/caps.rs"]
mod caps;

fn on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let name = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
    std::env::split_paths(&path).map(|d| d.join(&name)).find(|p| p.is_file())
}

fn from_env(var: &str) -> Option<PathBuf> {
    std::env::var_os(var).filter(|v| !v.is_empty()).map(PathBuf::from).filter(|p| p.is_file())
}

fn output(bin: &PathBuf, arg: &str) -> String {
    Command::new(bin).args(["-hide_banner", arg]).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
}

fn main() {
    for v in ["SCRYER_TX_FFMPEG", "SCRYER_TX_FIXTURE_FFMPEG", "SCRYER_TX_E2E_ENCODER", "PATH"] {
        println!("cargo::rerun-if-env-changed={v}");
    }
    println!("cargo::rerun-if-changed=src/caps.rs");
    println!("cargo::rustc-check-cfg=cfg(fixture_has, values(any()))");
    println!("cargo::rustc-check-cfg=cfg(under_test_has, values(any()))");
    println!("cargo::rustc-check-cfg=cfg(under_test_filter, values(any()))");
    println!("cargo::rustc-check-cfg=cfg(under_test_muxer, values(any()))");
    println!("cargo::rustc-check-cfg=cfg(under_test_found)");
    println!("cargo::rustc-check-cfg=cfg(under_test_floor)");
    println!("cargo::rustc-check-cfg=cfg(under_test_video)");

    let fixture = from_env("SCRYER_TX_FIXTURE_FFMPEG").or_else(|| on_path("ffmpeg"));
    let under_test = from_env("SCRYER_TX_FFMPEG").or_else(|| fixture.clone());
    if let Some(bin) = &fixture {
        // A rebuilt binary at the same path is read again.
        println!("cargo::rerun-if-changed={}", bin.display());
        for e in caps::encoder_names(&output(bin, "-encoders")) {
            println!("cargo::rustc-cfg=fixture_has=\"{e}\"");
        }
    }
    let Some(bin) = &under_test else { return };
    println!("cargo::rerun-if-changed={}", bin.display());
    println!("cargo::rustc-cfg=under_test_found");
    let have = caps::encoder_names(&output(bin, "-encoders"));
    for e in &have {
        println!("cargo::rustc-cfg=under_test_has=\"{e}\"");
    }
    for f in caps::filter_names(&output(bin, "-filters")) {
        println!("cargo::rustc-cfg=under_test_filter=\"{f}\"");
    }
    for m in caps::muxer_names(&output(bin, "-muxers")) {
        println!("cargo::rustc-cfg=under_test_muxer=\"{m}\"");
    }
    let version = output(bin, "-version");
    if version.lines().next().and_then(scryer_transcode_link::checkin::FfmpegRelease::from_version_line).is_some_and(|r| r.meets_floor()) {
        println!("cargo::rustc-cfg=under_test_floor");
    }
    let video = match std::env::var("SCRYER_TX_E2E_ENCODER") {
        Ok(e) if !e.is_empty() => have.contains(&e),
        _ => caps::VIDEO_ENCODERS.iter().any(|e| have.iter().any(|h| h == e)),
    };
    if video {
        println!("cargo::rustc-cfg=under_test_video");
    }
}
