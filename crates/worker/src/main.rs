//! `scryer-transcode-worker`: the command line ([`scryer_transcode_worker::cli`]).

use std::process::ExitCode;

fn main() -> ExitCode {
    scryer_transcode_worker::cli::run(std::env::args().skip(1))
}
