//! Starting a program again after what it runs from was replaced on disk.

use std::io;
use std::path::{Path, PathBuf};

/// The `.app` folder this program runs from, on macOS.
pub fn app_bundle() -> Option<PathBuf> {
    bundle_of(&std::env::current_exe().ok()?)
}

/// `X.app` of `X.app/Contents/MacOS/program`.
fn bundle_of(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent().filter(|p| p.ends_with("Contents/MacOS"))?;
    let bundle = macos.parent()?.parent()?;
    bundle.extension().is_some_and(|e| e == "app").then(|| bundle.to_path_buf())
}

/// Start `bundle` with `args` once this process has ended. The caller ends
/// it.
///
/// A shell waits for that end, because a second start while this one runs
/// would only bring this one forward. It is handed every value as an
/// argument, never as part of its script.
#[cfg(target_os = "macos")]
pub fn after_exit(bundle: &Path, args: &[&str]) -> io::Result<()> {
    use std::process::{Command, Stdio};
    const SCRIPT: &str = r#"while /bin/kill -0 "$1" 2>/dev/null; do /bin/sleep 0.2; done; app=$2; shift 2; exec /usr/bin/open -n "$app" --args "$@""#;
    let mut command = Command::new("/bin/sh");
    command.args(["-c", SCRIPT, "relaunch"]).arg(std::process::id().to_string()).arg(bundle).args(args);
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // It outlives this process on purpose; the system reaps it.
    command.spawn().map(drop)
}

#[cfg(not(target_os = "macos"))]
pub fn after_exit(_bundle: &Path, _args: &[&str]) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_program_inside_an_app_folder_has_one() {
        assert_eq!(bundle_of(Path::new("/A/One.app/Contents/MacOS/one")), Some("/A/One.app".into()));
        for other in ["/A/one", "/A/One/Contents/MacOS/one", "/One.app/one", "one"] {
            assert_eq!(bundle_of(Path::new(other)), None, "{other}");
        }
    }
}
