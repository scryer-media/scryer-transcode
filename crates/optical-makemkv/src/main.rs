//! `scryer-optical-makemkv`: the helper a Linux worker starts from beside
//! itself to read a disc's menu, samples and clips
//! ([`scryer_transcode_optical::menu_clips::program`]): a Blu-ray's through
//! MakeMKV's library, a DVD's by itself, with libdvdcss compiled in. The worker
//! is a static program, which cannot load a library; this one is linked to
//! glibc, as MakeMKV's is. It comes with every worker and needs MakeMKV for a
//! Blu-ray alone.

use std::process::ExitCode;

use scryer_transcode_optical::menu_clips::program;

/// The status of a start with arguments that ask for nothing it does.
const USAGE: u8 = 2;

fn main() -> ExitCode {
    program::main(&mut std::env::args_os().skip(1).peekable()).unwrap_or_else(|| {
        eprintln!("scryer-optical-makemkv is started by scryer-transcode-worker");
        ExitCode::from(USAGE)
    })
}
