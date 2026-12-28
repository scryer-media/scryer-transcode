//! `scryer-optical-makemkv`: the helper a Linux worker starts from beside
//! itself to read a disc through MakeMKV's library
//! ([`scryer_transcode_optical::menu_clips::program`]). The worker is a static
//! program, which cannot load a library; this one is linked to glibc, as the
//! library is.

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
