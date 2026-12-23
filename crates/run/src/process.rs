//! Starting ffmpeg for a pass.

use std::io;
use std::path::Path;
use std::process::Stdio;

/// Environment variables ffmpeg keeps; everything else is cleared. None of
/// these is a secret: they locate libraries and drivers.
pub const FFMPEG_ENV: &[&str] = &[
    "PATH",
    "LD_LIBRARY_PATH",
    "LIBVA_DRIVER_NAME",
    "LIBVA_DRIVERS_PATH",
    "CUDA_VISIBLE_DEVICES",
    "NVIDIA_VISIBLE_DEVICES",
    "NVIDIA_DRIVER_CAPABILITIES",
    "VK_ICD_FILENAMES",
    "VK_DRIVER_FILES",
    "OCL_ICD_VENDORS",
    "SystemRoot",
    "windir",
    "TEMP",
    "TMP",
];

/// Windows: start the child with no console window of its own. A worker
/// started without a console would otherwise open one for every ffmpeg.
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Environment variables a disc reader keeps: only what Windows needs to
/// start a process. A reader is given everything else explicitly.
pub const READER_ENV: &[&str] = &["SystemRoot", "windir", "TEMP", "TMP"];

/// A command for ffmpeg with the cleared environment, standard input from
/// nothing, no console window on Windows, killed when dropped and tied to
/// this process ([`crate::child::tie_to_parent`]).
pub fn ffmpeg_command(ffmpeg: &Path) -> tokio::process::Command {
    command(ffmpeg, FFMPEG_ENV)
}

/// A command for `program` set up as [`ffmpeg_command`] is, keeping only the
/// variables in `keep`.
pub fn command(program: &Path, keep: &[&str]) -> tokio::process::Command {
    let mut c = tokio::process::Command::new(program);
    c.env_clear();
    for k in keep {
        if let Some(v) = std::env::var_os(k) {
            c.env(k, v);
        }
    }
    c.stdin(Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    c.creation_flags(CREATE_NO_WINDOW);
    crate::child::tie_to_parent(&mut c);
    c
}

/// Run the child at a lower priority than its parent: nice 10 on Unix, the
/// below-normal class on Windows.
#[cfg(unix)]
pub fn lower_priority(cmd: &mut tokio::process::Command) {
    // SAFETY: setpriority is async-signal-safe and touches only the child.
    unsafe {
        cmd.pre_exec(|| {
            libc::setpriority(libc::PRIO_PROCESS as _, 0, 10);
            Ok(())
        });
    }
}

/// Run the child at a lower priority than its parent: nice 10 on Unix, the
/// below-normal class on Windows.
#[cfg(windows)]
pub fn lower_priority(cmd: &mut tokio::process::Command) {
    const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
    // The flags are set whole: keep the console window off.
    cmd.creation_flags(BELOW_NORMAL_PRIORITY_CLASS | CREATE_NO_WINDOW);
}

/// Why a pass's ffmpeg did not start.
#[derive(Debug)]
pub enum StartError {
    /// The OS did not start it.
    Spawn(io::Error),
    /// It started but could not be tied to this process; it was killed.
    Tie(io::Error),
}

/// Start `cmd` (from [`ffmpeg_command`]) and tie the child to this process
/// where that happens after the start ([`crate::child::after_spawn`]). A
/// child that cannot be tied is killed, so a killed parent never leaves it
/// running.
pub fn start(cmd: &mut tokio::process::Command) -> Result<tokio::process::Child, StartError> {
    let mut child = cmd.spawn().map_err(StartError::Spawn)?;
    if let Err(e) = crate::child::after_spawn(&child) {
        let _ = child.start_kill();
        return Err(StartError::Tie(e));
    }
    Ok(child)
}
