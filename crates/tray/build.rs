//! The program's icon, version and manifest on Windows.

use std::env;

fn main() {
    println!("cargo:rerun-if-changed=resources/windows");
    println!("cargo:rerun-if-changed=../../packaging/windows/scryer-transcode.ico");
    // A check from another system has no resource compiler and links nothing.
    println!("cargo:rerun-if-env-changed=SCRYER_SKIP_WINDOWS_RESOURCES");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") || env::var_os("SCRYER_SKIP_WINDOWS_RESOURCES").is_some() {
        return;
    }
    let part = |name: &str| env::var(name).unwrap_or_else(|_| "0".into());
    let macros = [
        format!("VERSION_MAJOR={}", part("CARGO_PKG_VERSION_MAJOR")),
        format!("VERSION_MINOR={}", part("CARGO_PKG_VERSION_MINOR")),
        format!("VERSION_PATCH={}", part("CARGO_PKG_VERSION_PATCH")),
        format!("VERSION_TEXT=\"{}\"", part("CARGO_PKG_VERSION")),
    ];
    embed_resource::compile("resources/windows/tray.rc", &macros).manifest_required().expect("the Windows resources compile");
}
