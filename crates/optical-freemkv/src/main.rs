//! `scryer-optical-freemkv`: see the library crate's documentation.

use std::process::ExitCode;

use scryer_optical_freemkv::freemkv::FreeMkv;
use scryer_optical_freemkv::helper::{parse_args, refuse, run};
use scryer_optical_freemkv::wire::End;

fn main() -> ExitCode {
    let Ok(args) = parse_args(std::env::args_os().skip(1)) else {
        let _ = refuse(std::io::stdout());
        return ExitCode::from(2);
    };
    match run(&FreeMkv, &args, std::io::stdout()) {
        Ok(End::Done) => ExitCode::SUCCESS,
        Ok(_) | Err(_) => ExitCode::FAILURE,
    }
}
