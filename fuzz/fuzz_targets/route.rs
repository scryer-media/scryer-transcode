//! Request lines and the headers the link reads.
#![no_main]
use libfuzzer_sys::fuzz_target;
use scryer_transcode_link::api::{Route, Target, parse_crc_header, parse_keep_from_header, parse_reason_header, valid_id};

fuzz_target!(|data: &[u8]| {
    let _ = parse_crc_header(data);
    let _ = parse_keep_from_header(data);
    let _ = parse_reason_header(data);
    let Ok(s) = std::str::from_utf8(data) else { return };
    let _ = valid_id(s);
    if let Some(t) = Target::parse(s) {
        assert_eq!(Target::parse(&t.name()), Some(t));
    }
    let (method, path) = s.split_once(' ').unwrap_or(("GET", s));
    if let Ok(r) = Route::parse(method, path) {
        // One spelling per route.
        assert_eq!(r.method(), method);
        assert_eq!(r.path(), path);
    }
});
