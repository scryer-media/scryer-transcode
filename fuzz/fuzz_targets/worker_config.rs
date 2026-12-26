//! The worker's configuration file.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_worker::config_error::{ConfigError, Origin, Position};
use scryer_transcode_worker::config_file::{MAX_DRIVES, parse};

fuzz_target!(|data: &[u8]| {
    let at = match parse(data) {
        Ok(s) => {
            assert!(s.drives.is_none_or(|d| d.len() <= MAX_DRIVES));
            return;
        }
        Err(ConfigError::Syntax(at))
        | Err(ConfigError::UnknownKey { at, .. })
        | Err(ConfigError::WrongType { at, .. })
        | Err(ConfigError::SecretInFile { at, .. })
        | Err(ConfigError::Version { at: Some(at) })
        | Err(ConfigError::OutOfRange { origin: Origin::File(_, at), .. })
        | Err(ConfigError::TooMany { origin: Origin::File(_, at), .. }) => at,
        Err(_) => return,
    };
    // The place is inside the file, or right after its end.
    let Position { line, column } = at;
    let lines: Vec<&[u8]> = data.split(|b| *b == b'\n').collect();
    assert!((1..=lines.len()).contains(&line));
    assert!((1..=lines[line - 1].len() + 1).contains(&column));
});
