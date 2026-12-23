//! `scryer-optical-freemkv`: see the library crate's documentation.

use std::process::ExitCode;

use scryer_optical_freemkv::freemkv::FreeMkv;
use scryer_optical_freemkv::helper::{parse_args, refuse, run, watch_parent};
use scryer_optical_freemkv::wire::End;

fn main() -> ExitCode {
    let Ok(args) = parse_args(std::env::args_os().skip(1)) else {
        let _ = refuse(std::io::stdout());
        return ExitCode::from(2);
    };
    // A worker that is gone reads nothing more: end at once, with the
    // status of a copy that did not finish.
    if args.parent_pipe && watch_parent(std::io::stdin(), || std::process::exit(1)).is_err() {
        return ExitCode::FAILURE;
    }
    match run(&FreeMkv, &args, std::io::stdout(), std::io::stderr()) {
        Ok(End::Done) => ExitCode::SUCCESS,
        Ok(_) | Err(_) => ExitCode::FAILURE,
    }
}
