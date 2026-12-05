//! The requests the worker makes over h2 once the handshake is done, and
//! the headers both sides read. The worker is the h2 client; the core
//! answers.
//!
//! ```text
//! POST /v1/checkin                    CheckIn                         -> 204
//! POST /v1/heartbeat                  Heartbeat                       -> 204
//! POST /v1/log                        log::Batch                      -> 204
//! POST /v1/control                    (long-lived; pushes come back)  -> 200 + push frames
//! GET  /v1/read/{handle}?offset=&length=                              -> 200 bytes, x-crc64-nvme
//! PUT  /v1/up/{job}/{target}?offset=  block, x-crc64-nvme              -> 204
//! POST /v1/up/{job}/{target}/finish   UploadFinish                    -> 204 [x-keep-from]
//! POST /v1/crcs/{handle}              CrcQuery                        -> 200 CrcAnswer, x-crc64-nvme
//! POST /v1/report/{job}/{run}         PassReport                      -> 204
//! ```
//!
//! A refusal carries a stable reason code in `x-reason`.

use crate::error::{ErrorKind, LinkError};

/// Cache and pre-fetch granularity of the source file.
pub const UNIT: u64 = 64 * 1024;
/// Largest READ the core answers.
pub const MAX_READ: u64 = 4 << 20;
/// Upload block size, and the largest block the core takes.
pub const UPLOAD_BLOCK: usize = 1 << 20;
pub const MAX_UPLOAD_BLOCK: usize = 4 << 20;
/// Largest offset or size of one uploaded output (16 TiB): far above any
/// real segment or side stream, small enough that offset plus block never
/// overflows.
pub const MAX_OUTPUT_BYTES: u64 = 1 << 44;
/// Largest source the link describes (1 PiB).
pub const MAX_SOURCE_BYTES: u64 = 1 << 50;
/// Largest video segment index and run number in a target name.
pub const MAX_SEGMENTS: u32 = 1 << 20;
pub const MAX_RUNS: u32 = 1 << 16;
/// Largest job id or handle in a path.
pub const MAX_ID: usize = 128;
/// h2 windows: large enough that one READ never stalls on flow control.
pub const H2_WINDOW: u32 = 16 << 20;
/// Largest JSON body of a request or answer other than a push or a READ.
pub const MAX_JSON_BODY: usize = 16 << 20;

/// Demuxers a pass may pin its source to (`-f` before the link input). The
/// core takes the name from the source's probe (`format_name`, first entry)
/// and refuses anything else; the worker's guard accepts no other input
/// format, so ffmpeg never probes the source into a demuxer that opens other
/// files or URLs (hls, dash, concat, image2, ...).
pub const SOURCE_FORMATS: &[&str] = &["matroska", "mov", "mpegts", "avi", "flv", "asf", "ogg", "mxf", "mpeg"];

/// Header carrying a block's CRC64-NVMe (16 lower-case hex digits).
pub const CRC_HEADER: &str = "x-crc64-nvme";
/// Header on a segment finish: the source byte a restart would now read from.
pub const KEEP_FROM_HEADER: &str = "x-keep-from";
/// Header carrying a refusal's reason code.
pub const REASON_HEADER: &str = "x-reason";

pub fn crc_header_value(crc: u64) -> String {
    format!("{crc:016x}")
}

/// Exactly 16 hex digits.
pub fn parse_crc_header(v: &[u8]) -> Option<u64> {
    if v.len() != 16 || !v.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    u64::from_str_radix(std::str::from_utf8(v).ok()?, 16).ok()
}

/// A decimal byte offset within [`MAX_SOURCE_BYTES`].
pub fn parse_keep_from_header(v: &[u8]) -> Option<u64> {
    parse_u64(std::str::from_utf8(v).ok()?).filter(|b| *b <= MAX_SOURCE_BYTES)
}

/// A reason code: SCREAMING_SNAKE, at most 64 bytes.
pub fn parse_reason_header(v: &[u8]) -> Option<&str> {
    (!v.is_empty() && v.len() <= 64 && v.iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_'))
        .then(|| std::str::from_utf8(v).ok())
        .flatten()
}

fn parse_u64(s: &str) -> Option<u64> {
    // One spelling per number: no sign, no leading zero.
    if s.is_empty() || s.len() > 20 || !s.bytes().all(|b| b.is_ascii_digit()) || (s.len() > 1 && s.starts_with('0')) {
        return None;
    }
    s.parse().ok()
}

/// Job ids and handles: `[A-Za-z0-9_-]{1,MAX_ID}`.
pub fn valid_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= MAX_ID && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// What an upload carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Target {
    /// Video segment `index` of run `run`: `r<run>-v<index>`.
    Video { run: u32, index: u32 },
    /// The side stream of run `run`: `r<run>-side`.
    Side { run: u32 },
}

impl Target {
    pub fn name(self) -> String {
        match self {
            Self::Video { run, index } => format!("r{run}-v{index}"),
            Self::Side { run } => format!("r{run}-side"),
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let rest = s.strip_prefix('r')?;
        let (run, what) = rest.split_once('-')?;
        let run = small(run, MAX_RUNS)?;
        if what == "side" {
            return Some(Self::Side { run });
        }
        let index = small(what.strip_prefix('v')?, MAX_SEGMENTS)?;
        Some(Self::Video { run, index })
    }

    pub fn run(self) -> u32 {
        match self {
            Self::Video { run, .. } | Self::Side { run } => run,
        }
    }
}

/// A decimal without leading zeros (so every number has one spelling), below `max`.
fn small(s: &str, max: u32) -> Option<u32> {
    if s.is_empty() || s.len() > 10 || (s.len() > 1 && s.starts_with('0')) || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok().filter(|n| *n < max)
}

/// A worker request, as the core routes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    CheckIn,
    Heartbeat,
    Log,
    Control,
    Read { handle: String, offset: u64, length: u64 },
    UploadBlock { job: String, target: Target, offset: u64 },
    UploadFinish { job: String, target: Target },
    Crcs { handle: String },
    Report { job: String, run: u32 },
}

/// Worker reports that are not about a job the worker holds now, so they
/// need no lease: a parked job and a metrics snapshot. Both are `POST`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportRoute {
    /// A parked job ([`crate::park::ParkReport`]).
    Park { job: String },
    /// A metrics snapshot ([`crate::metrics::MetricsSnapshot`]).
    Metrics,
}

impl ReportRoute {
    pub fn path(&self) -> String {
        match self {
            Self::Park { job } => format!("/v1/park/{job}"),
            Self::Metrics => "/v1/metrics".into(),
        }
    }

    pub fn method(&self) -> &'static str {
        "POST"
    }

    /// Parse a request line's method and path; anything else is refused,
    /// as by [`Route::parse`].
    pub fn parse(method: &str, path: &str) -> Result<Self, LinkError> {
        let bad = || LinkError::new(ErrorKind::Protocol, "unknown or malformed request");
        if path.len() > 512 || method != "POST" {
            return Err(bad());
        }
        let parts: Vec<&str> = path.strip_prefix("/v1/").ok_or_else(bad)?.split('/').collect();
        match parts.as_slice() {
            ["park", j] if valid_id(j) => Ok(Self::Park { job: j.to_string() }),
            ["metrics"] => Ok(Self::Metrics),
            _ => Err(bad()),
        }
    }
}

impl Route {
    /// The path and query of this request.
    pub fn path(&self) -> String {
        match self {
            Self::CheckIn => "/v1/checkin".into(),
            Self::Heartbeat => "/v1/heartbeat".into(),
            Self::Log => "/v1/log".into(),
            Self::Control => "/v1/control".into(),
            Self::Read { handle, offset, length } => format!("/v1/read/{handle}?offset={offset}&length={length}"),
            Self::UploadBlock { job, target, offset } => format!("/v1/up/{job}/{}?offset={offset}", target.name()),
            Self::UploadFinish { job, target } => format!("/v1/up/{job}/{}/finish", target.name()),
            Self::Crcs { handle } => format!("/v1/crcs/{handle}"),
            Self::Report { job, run } => format!("/v1/report/{job}/{run}"),
        }
    }

    pub fn method(&self) -> &'static str {
        match self {
            Self::Read { .. } => "GET",
            Self::UploadBlock { .. } => "PUT",
            _ => "POST",
        }
    }

    /// Parse a request line's method and path (with query). Anything not
    /// exactly one of the routes above, with every number within its bound,
    /// is refused.
    pub fn parse(method: &str, path_and_query: &str) -> Result<Self, LinkError> {
        let bad = || LinkError::new(ErrorKind::Protocol, "unknown or malformed request");
        if path_and_query.len() > 512 {
            return Err(bad());
        }
        let (path, query) = match path_and_query.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (path_and_query, None),
        };
        let parts: Vec<&str> = path.strip_prefix("/v1/").ok_or_else(bad)?.split('/').collect();
        let id = |s: &str| valid_id(s).then(|| s.to_string()).ok_or_else(bad);
        let target = |s: &str| Target::parse(s).ok_or_else(bad);
        let route = match (method, parts.as_slice(), query) {
            ("POST", ["checkin"], None) => Self::CheckIn,
            ("POST", ["heartbeat"], None) => Self::Heartbeat,
            ("POST", ["log"], None) => Self::Log,
            ("POST", ["control"], None) => Self::Control,
            ("GET", ["read", h], Some(q)) => {
                let (offset, length) = match query_pairs(q).as_deref() {
                    Some([("offset", o), ("length", l)]) => (parse_u64(o).ok_or_else(bad)?, parse_u64(l).ok_or_else(bad)?),
                    _ => return Err(bad()),
                };
                if length == 0 || length > MAX_READ || offset >= MAX_SOURCE_BYTES {
                    return Err(bad());
                }
                Self::Read { handle: id(h)?, offset, length }
            }
            ("PUT", ["up", j, t], Some(q)) => {
                let offset = match query_pairs(q).as_deref() {
                    Some([("offset", o)]) => parse_u64(o).ok_or_else(bad)?,
                    _ => return Err(bad()),
                };
                if offset > MAX_OUTPUT_BYTES {
                    return Err(bad());
                }
                Self::UploadBlock { job: id(j)?, target: target(t)?, offset }
            }
            ("POST", ["up", j, t, "finish"], None) => Self::UploadFinish { job: id(j)?, target: target(t)? },
            ("POST", ["crcs", h], None) => Self::Crcs { handle: id(h)? },
            ("POST", ["report", j, r], None) => Self::Report { job: id(j)?, run: small(r, MAX_RUNS).ok_or_else(bad)? },
            _ => return Err(bad()),
        };
        Ok(route)
    }
}

fn query_pairs(q: &str) -> Option<Vec<(&str, &str)>> {
    q.split('&').map(|p| p.split_once('=')).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_round_trip() {
        let all = [
            Route::CheckIn,
            Route::Heartbeat,
            Route::Log,
            Route::Control,
            Route::Read { handle: "h-1".into(), offset: 65536, length: MAX_READ },
            Route::UploadBlock { job: "job_1".into(), target: Target::Video { run: 2, index: 17 }, offset: 1 << 20 },
            Route::UploadFinish { job: "job_1".into(), target: Target::Side { run: 0 } },
            Route::Crcs { handle: "h".into() },
            Route::Report { job: "job_1".into(), run: 3 },
        ];
        for r in all {
            assert_eq!(Route::parse(r.method(), &r.path()).unwrap(), r);
        }
    }

    #[test]
    fn malformed_routes_are_refused() {
        for (m, p) in [
            ("GET", "/v1/checkin"),
            ("POST", "/v1/checkin?x=1"),
            ("POST", "/v1/caps"),
            ("GET", "/v1/log"),
            ("GET", "/v1/read/h?offset=0"),
            ("GET", "/v1/read/h?length=1&offset=0"),
            ("GET", "/v1/read/h?offset=0&length=0"),
            ("GET", &format!("/v1/read/h?offset=0&length={}", MAX_READ + 1)),
            ("GET", "/v1/read/h?offset=-1&length=1"),
            ("GET", "/v1/read/h?offset=00&length=1"),
            ("GET", "/v1/read/h?offset=0&length=01"),
            ("PUT", "/v1/up/j/r0-v1?offset=07"),
            ("GET", "/v1/read/h?offset=99999999999999999999999&length=1"),
            ("GET", "/v1/read/../x?offset=0&length=1"),
            ("GET", "/v1/read/a%2Fb?offset=0&length=1"),
            ("PUT", "/v1/up/j/r0-v01?offset=0"),
            ("PUT", "/v1/up/j/r0-x?offset=0"),
            ("PUT", &format!("/v1/up/j/r0-v1?offset={}", MAX_OUTPUT_BYTES + 1)),
            ("POST", "/v1/up/j/r0-side"),
            ("POST", "/v1/report/j/00"),
            ("POST", &format!("/v1/report/{}/1", "a".repeat(MAX_ID + 1))),
            ("POST", "/v2/heartbeat"),
        ] {
            assert!(Route::parse(m, p).is_err(), "{m} {p}");
        }
    }

    #[test]
    fn headers_parse_strictly() {
        assert_eq!(parse_crc_header(crc_header_value(0xab).as_bytes()), Some(0xab));
        assert_eq!(parse_crc_header(b"ab"), None);
        assert_eq!(parse_crc_header(b"+00000000000000a"), None);
        assert_eq!(parse_keep_from_header(b"123"), Some(123));
        assert_eq!(parse_keep_from_header(b"+1"), None);
        assert_eq!(parse_keep_from_header(format!("{}", MAX_SOURCE_BYTES + 1).as_bytes()), None);
        assert_eq!(parse_reason_header(b"TRANSCODE_LEASE_GONE"), Some("TRANSCODE_LEASE_GONE"));
        assert_eq!(parse_reason_header(b"lower"), None);
    }

    #[test]
    fn report_routes_round_trip_and_stay_apart_from_leased_routes() {
        for r in [ReportRoute::Park { job: "job_1".into() }, ReportRoute::Metrics] {
            assert_eq!(ReportRoute::parse(r.method(), &r.path()).unwrap(), r);
            assert!(Route::parse(r.method(), &r.path()).is_err());
        }
        for (m, p) in [("GET", "/v1/metrics"), ("POST", "/v1/park/"), ("POST", "/v1/park/a/b"), ("POST", "/v1/metrics?x=1"), ("POST", "/v1/checkin")] {
            assert!(ReportRoute::parse(m, p).is_err(), "{m} {p}");
        }
    }
}
