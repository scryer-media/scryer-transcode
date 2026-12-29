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
//! GET  /v1/up/{job}/{target}/chunks?size=&from=&count=                -> 200 chunk window
//! PUT  /v1/up/{job}/{target}/chunk?size=&index=  chunk, x-blake3      -> 204
//! POST /v1/crcs/{handle}              CrcQuery                        -> 200 CrcAnswer, x-crc64-nvme
//! POST /v1/report/{job}/{run}         PassReport                      -> 204
//! POST /v1/park/{job}                 park::ParkReport                -> 204
//! POST /v1/metrics                    metrics::MetricsSnapshot        -> 204
//! ```
//!
//! A refusal carries a stable reason code in `x-reason`. A block refused
//! because it starts below what the target has already received
//! (`LINK_UPLOAD_OFFSET`) also carries `x-received`: the bytes the target
//! holds in order, so a worker resending after a lost answer or a
//! reconnect goes on from there.
//!
//! The two chunk requests, and the finish that follows them, are described in
//! [`crate::chunks`]. Their `size` is `open` for a file whose size comes later.
//!
//! The core reads a whole upload back before it answers its finish, so the
//! answer may take minutes for a large file. The worker waits longer the
//! larger the file is. A finish sent again meanwhile is refused as
//! `LINK_BUSY`, and once the file is committed as `LINK_UPLOAD_COMMITTED`.

use crate::chunks::{FileSize, OPEN, window_fits};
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
/// Largest video segment index (below) and run number in a target name.
pub use scryer_transcode_command::spec::MAX_SEGMENTS;
pub const MAX_RUNS: u32 = 1 << 16;
/// Disc navigation payload and previews are bounded independently of encodes.
pub const MAX_NAVIGATION_BYTES: u64 = 256 << 20;
pub const MAX_PREVIEW_BYTES: u64 = 2 << 30;
/// Largest job id or handle in a path.
pub const MAX_ID: usize = 128;
/// h2 windows: large enough that one READ never stalls on flow control.
pub const H2_WINDOW: u32 = 16 << 20;
/// Largest JSON body of a request or answer other than a push or a READ.
pub const MAX_JSON_BODY: usize = 16 << 20;

/// Demuxers a pass may pin its source to. The core takes the name from the
/// source's probe (`format_name`, first entry) and refuses anything else; a
/// pass names one as a [`scryer_transcode_command::SourceFormat`], so ffmpeg
/// never probes the source into a demuxer that opens other files or URLs
/// (hls, dash, concat, image2, ...).
pub use scryer_transcode_command::spec::SOURCE_FORMATS;

/// Header carrying a block's CRC64-NVMe (16 lower-case hex digits).
pub const CRC_HEADER: &str = "x-crc64-nvme";
/// Header on a segment finish: the source byte a restart would now read from.
pub const KEEP_FROM_HEADER: &str = "x-keep-from";
/// Header carrying a refusal's reason code.
pub const REASON_HEADER: &str = "x-reason";
/// Header on a refused upload block: the bytes the target received in order.
pub const RECEIVED_HEADER: &str = "x-received";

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

/// A decimal byte count within [`MAX_OUTPUT_BYTES`].
pub fn parse_received_header(v: &[u8]) -> Option<u64> {
    parse_u64(std::str::from_utf8(v).ok()?).filter(|b| *b <= MAX_OUTPUT_BYTES)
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

/// The size of a file sent in chunks: a number, or the one word for none yet.
fn parse_size(s: &str) -> Option<FileSize> {
    if s == OPEN { Some(FileSize::Open) } else { parse_u64(s).map(FileSize::Known) }
}

/// Job ids and handles: `[A-Za-z0-9_-]{1,MAX_ID}`.
pub fn valid_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= MAX_ID && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// What an upload carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Target {
    /// Video segment `index` of run `run`: `r<run>-v<index>`.
    Video {
        run: u32,
        index: u32,
    },
    /// The side stream of run `run`: `r<run>-side`.
    Side {
        run: u32,
    },
    /// The copied source of comparison run `run`: `r<run>-cmp-source`.
    CompareSource {
        run: u32,
    },
    /// The encode of comparison run `run`: `r<run>-cmp-encode`.
    CompareEncode {
        run: u32,
    },
    Navigation {
        run: u32,
    },
    /// The finished pages of a disc's menu of any kind
    /// ([`crate::menu_pages`]), from a pass that fetches a menu's files or
    /// reads the disc: `r<run>-menu-pages`.
    MenuPages {
        run: u32,
    },
    /// Still `index` of a disc's titles, made ahead of its read
    /// ([`crate::early_previews`]): `r<run>-early-preview-<index>`.
    EarlyPreview {
        run: u32,
        index: u32,
    },
    Disc {
        run: u32,
        index: u32,
    },
    Still {
        run: u32,
        index: u32,
    },
    Clip {
        run: u32,
    },
    /// The MKV of title request `index` of a disc title read:
    /// `r<run>-t<index>`.
    Title {
        run: u32,
        index: u32,
    },
}

impl Target {
    pub fn name(self) -> String {
        match self {
            Self::Video { run, index } => format!("r{run}-v{index}"),
            Self::Side { run } => format!("r{run}-side"),
            Self::CompareSource { run } => format!("r{run}-cmp-source"),
            Self::CompareEncode { run } => format!("r{run}-cmp-encode"),
            Self::Navigation { run } => format!("r{run}-nav"),
            Self::MenuPages { run } => format!("r{run}-menu-pages"),
            Self::EarlyPreview { run, index } => format!("r{run}-early-preview-{index}"),
            Self::Disc { run, index } => format!("r{run}-d{index}"),
            Self::Still { run, index } => format!("r{run}-s{index}"),
            Self::Clip { run } => format!("r{run}-clip"),
            Self::Title { run, index } => format!("r{run}-t{index}"),
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let rest = s.strip_prefix('r')?;
        let (run, what) = rest.split_once('-')?;
        let run = small(run, MAX_RUNS)?;
        match what {
            "side" => return Some(Self::Side { run }),
            "cmp-source" => return Some(Self::CompareSource { run }),
            "cmp-encode" => return Some(Self::CompareEncode { run }),
            "nav" => return Some(Self::Navigation { run }),
            "menu-pages" => return Some(Self::MenuPages { run }),
            "clip" => return Some(Self::Clip { run }),
            _ => {}
        }
        if let Some(s) = what.strip_prefix("early-preview-") {
            return Some(Self::EarlyPreview { run, index: small(s, crate::early_previews::MAX_PREVIEWS as u32)? });
        }
        if let Some(s) = what.strip_prefix('d') {
            return Some(Self::Disc { run, index: small(s, scryer_transcode_command::MAX_DISC_FILES as u32)? });
        }
        if let Some(s) = what.strip_prefix('t') {
            return Some(Self::Title { run, index: small(s, scryer_transcode_command::MAX_READ_TITLES as u32)? });
        }
        if let Some(s) = what.strip_prefix('s') {
            return Some(Self::Still { run, index: small(s, MAX_SEGMENTS)? });
        }
        Some(Self::Video { run, index: small(what.strip_prefix('v')?, MAX_SEGMENTS)? })
    }

    pub fn run(self) -> u32 {
        match self {
            Self::Video { run, .. }
            | Self::Side { run }
            | Self::CompareSource { run }
            | Self::CompareEncode { run }
            | Self::Navigation { run }
            | Self::MenuPages { run }
            | Self::EarlyPreview { run, .. }
            | Self::Disc { run, .. }
            | Self::Still { run, .. }
            | Self::Clip { run }
            | Self::Title { run, .. } => run,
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
    Read {
        handle: String,
        offset: u64,
        length: u64,
    },
    UploadBlock {
        job: String,
        target: Target,
        offset: u64,
    },
    UploadFinish {
        job: String,
        target: Target,
    },
    /// Which of `count` chunks from `from` of a file of this `size` the core
    /// holds ([`crate::chunks`]).
    HeldChunks {
        job: String,
        target: Target,
        size: FileSize,
        from: u32,
        count: u32,
    },
    /// Chunk `index` of a file of this `size` ([`crate::chunks`]).
    UploadChunk {
        job: String,
        target: Target,
        size: FileSize,
        index: u32,
    },
    Crcs {
        handle: String,
    },
    Report {
        job: String,
        run: u32,
    },
    /// A parked job ([`crate::park::ParkReport`]). Needs no lease: a parked
    /// job is one the worker no longer holds.
    Park {
        job: String,
    },
    /// A metrics snapshot ([`crate::metrics::MetricsSnapshot`]).
    Metrics,
    /// Part of an announced key file ([`crate::keys`]).
    KeyFile {
        id: String,
        offset: u64,
        length: u64,
    },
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
            Self::HeldChunks { job, target, size, from, count } => format!("/v1/up/{job}/{}/chunks?size={size}&from={from}&count={count}", target.name()),
            Self::UploadChunk { job, target, size, index } => format!("/v1/up/{job}/{}/chunk?size={size}&index={index}", target.name()),
            Self::Crcs { handle } => format!("/v1/crcs/{handle}"),
            Self::Report { job, run } => format!("/v1/report/{job}/{run}"),
            Self::Park { job } => format!("/v1/park/{job}"),
            Self::Metrics => "/v1/metrics".into(),
            Self::KeyFile { id, offset, length } => format!("/v1/keys/{id}?offset={offset}&length={length}"),
        }
    }

    pub fn method(&self) -> &'static str {
        match self {
            Self::Read { .. } | Self::KeyFile { .. } | Self::HeldChunks { .. } => "GET",
            Self::UploadBlock { .. } | Self::UploadChunk { .. } => "PUT",
            Self::CheckIn
            | Self::Heartbeat
            | Self::Log
            | Self::Control
            | Self::UploadFinish { .. }
            | Self::Crcs { .. }
            | Self::Report { .. }
            | Self::Park { .. }
            | Self::Metrics => "POST",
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
            ("GET", ["up", j, t, "chunks"], Some(q)) => {
                let (size, from, count) = match query_pairs(q).as_deref() {
                    Some([("size", s), ("from", f), ("count", c)]) => {
                        (parse_size(s).ok_or_else(bad)?, small(f, u32::MAX).ok_or_else(bad)?, small(c, u32::MAX).ok_or_else(bad)?)
                    }
                    _ => return Err(bad()),
                };
                if !size.chunks().is_some_and(|chunks| window_fits(chunks, from, count)) {
                    return Err(bad());
                }
                Self::HeldChunks { job: id(j)?, target: target(t)?, size, from, count }
            }
            ("PUT", ["up", j, t, "chunk"], Some(q)) => {
                let (size, index) = match query_pairs(q).as_deref() {
                    Some([("size", s), ("index", i)]) => (parse_size(s).ok_or_else(bad)?, small(i, u32::MAX).ok_or_else(bad)?),
                    _ => return Err(bad()),
                };
                if size.span(index).is_none() {
                    return Err(bad());
                }
                Self::UploadChunk { job: id(j)?, target: target(t)?, size, index }
            }
            ("POST", ["crcs", h], None) => Self::Crcs { handle: id(h)? },
            ("POST", ["report", j, r], None) => Self::Report { job: id(j)?, run: small(r, MAX_RUNS).ok_or_else(bad)? },
            ("POST", ["park", j], None) => Self::Park { job: id(j)? },
            ("POST", ["metrics"], None) => Self::Metrics,
            ("GET", ["keys", k], Some(q)) => {
                let (offset, length) = match query_pairs(q).as_deref() {
                    Some([("offset", o), ("length", l)]) => (parse_u64(o).ok_or_else(bad)?, parse_u64(l).ok_or_else(bad)?),
                    _ => return Err(bad()),
                };
                if length == 0 || length > crate::keys::KEY_FILE_CHUNK || offset >= crate::keys::MAX_KEY_FILE_BYTES {
                    return Err(bad());
                }
                Self::KeyFile { id: id(k)?, offset, length }
            }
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
            Route::UploadBlock { job: "job_1".into(), target: Target::CompareSource { run: 1 }, offset: 0 },
            Route::UploadFinish { job: "job_1".into(), target: Target::CompareEncode { run: 1 } },
            Route::UploadBlock { job: "job_1".into(), target: Target::Navigation { run: 2 }, offset: 0 },
            Route::UploadBlock { job: "job_1".into(), target: Target::MenuPages { run: 2 }, offset: 0 },
            Route::UploadFinish { job: "job_1".into(), target: Target::MenuPages { run: 2 } },
            Route::UploadBlock { job: "job_1".into(), target: Target::EarlyPreview { run: 2, index: 0 }, offset: 0 },
            Route::UploadFinish { job: "job_1".into(), target: Target::EarlyPreview { run: 2, index: 179 } },
            Route::UploadFinish { job: "job_1".into(), target: Target::Disc { run: 3, index: 99_999 } },
            Route::UploadBlock { job: "job_1".into(), target: Target::Still { run: 4, index: 0 }, offset: 4 },
            Route::UploadFinish { job: "job_1".into(), target: Target::Clip { run: 5 } },
            Route::UploadFinish { job: "job_1".into(), target: Target::Title { run: 6, index: 255 } },
            Route::HeldChunks { job: "job_1".into(), target: Target::Disc { run: 3, index: 0 }, size: FileSize::Known(1 << 40), from: 16384, count: 16384 },
            Route::HeldChunks { job: "job_1".into(), target: Target::Title { run: 3, index: 0 }, size: FileSize::Open, from: 245_760, count: 16384 },
            Route::UploadChunk { job: "job_1".into(), target: Target::Title { run: 3, index: 1 }, size: FileSize::Known((4 << 20) + 1), index: 1 },
            Route::UploadChunk { job: "job_1".into(), target: Target::Title { run: 3, index: 1 }, size: FileSize::Open, index: 262_143 },
            Route::Crcs { handle: "h".into() },
            Route::Report { job: "job_1".into(), run: 3 },
            Route::Park { job: "job_1".into() },
            Route::Metrics,
            Route::KeyFile { id: "k-1".into(), offset: 4 << 20, length: crate::keys::KEY_FILE_CHUNK },
        ];
        for r in all {
            assert_eq!(Route::parse(r.method(), &r.path()).unwrap(), r);
        }
    }

    #[test]
    fn the_menu_pages_target_has_one_name() {
        let target = Target::MenuPages { run: 7 };
        assert_eq!((target.name().as_str(), target.run()), ("r7-menu-pages", 7));
        assert_eq!(Target::parse("r7-menu-pages"), Some(target));
        for other in ["r07-menu-pages", "r7-menu-pages0", "r7-menu-page", "menu-pages", "r7-menu", "r7-java-menu"] {
            assert_eq!(Target::parse(other), None, "{other}");
        }
    }

    #[test]
    fn an_early_previews_target_has_one_name() {
        let target = Target::EarlyPreview { run: 7, index: 12 };
        assert_eq!((target.name().as_str(), target.run()), ("r7-early-preview-12", 7));
        assert_eq!(Target::parse("r7-early-preview-12"), Some(target));
        for other in ["r7-early-preview-012", "r7-early-preview-180", "r7-early-preview-", "r7-early-preview", "r7-early-preview-1-2"] {
            assert_eq!(Target::parse(other), None, "{other}");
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
            ("PUT", "/v1/up/j/r0-cmp?offset=0"),
            ("PUT", "/v1/up/j/r0-cmp-other?offset=0"),
            ("PUT", "/v1/up/j/r0-cmp-source-1?offset=0"),
            ("PUT", "/v1/up/j/r0-x?offset=0"),
            ("PUT", "/v1/up/j/r0-t256?offset=0"),
            ("PUT", "/v1/up/j/r0-t01?offset=0"),
            ("PUT", "/v1/up/j/r0-t?offset=0"),
            ("PUT", &format!("/v1/up/j/r0-v1?offset={}", MAX_OUTPUT_BYTES + 1)),
            ("POST", "/v1/up/j/r0-side"),
            ("PUT", "/v1/up/j/r0-d0/chunk?size=4194304&index=1"),
            ("PUT", "/v1/up/j/r0-d0/chunk?size=0&index=0"),
            ("PUT", "/v1/up/j/r0-d0/chunk?index=0&size=1"),
            ("PUT", "/v1/up/j/r0-d0/chunk?size=1&index=00"),
            ("PUT", "/v1/up/j/r0-d0/chunk?size=1099511627777&index=0"),
            ("POST", "/v1/up/j/r0-d0/chunk?size=1&index=0"),
            ("PUT", "/v1/up/j/r0-d0/chunk"),
            ("GET", "/v1/up/j/r0-d0/chunks?size=1&from=0&count=2"),
            ("GET", "/v1/up/j/r0-d0/chunks?size=1&from=0&count=0"),
            ("GET", "/v1/up/j/r0-d0/chunks?size=1&from=1&count=1"),
            ("GET", "/v1/up/j/r0-d0/chunks?size=1099511627776&from=0&count=16385"),
            ("GET", "/v1/up/j/r0-d0/chunks?size=1&count=1"),
            ("GET", "/v1/up/j/r0-t0/chunks?size=open&from=262143&count=2"),
            ("GET", "/v1/up/j/r0-t0/chunks?size=OPEN&from=0&count=1"),
            ("PUT", "/v1/up/j/r0-t0/chunk?size=open&index=262144"),
            ("PUT", "/v1/up/j/r0-t0/chunk?size=&index=0"),
            ("POST", "/v1/report/j/00"),
            ("POST", &format!("/v1/report/{}/1", "a".repeat(MAX_ID + 1))),
            ("POST", "/v2/heartbeat"),
            ("GET", "/v1/metrics"),
            ("POST", "/v1/metrics?x=1"),
            ("POST", "/v1/park/"),
            ("POST", "/v1/park/a/b"),
            ("POST", "/v1/keys/k?offset=0&length=1"),
            ("GET", "/v1/keys/k?offset=0&length=0"),
            ("GET", &format!("/v1/keys/k?offset=0&length={}", crate::keys::KEY_FILE_CHUNK + 1)),
            ("GET", &format!("/v1/keys/k?offset={}&length=1", crate::keys::MAX_KEY_FILE_BYTES)),
            ("GET", "/v1/keys/../k?offset=0&length=1"),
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
        assert_eq!(parse_received_header(b"1048576"), Some(1 << 20));
        assert_eq!(parse_received_header(b"01"), None);
        assert_eq!(parse_received_header(format!("{}", MAX_OUTPUT_BYTES + 1).as_bytes()), None);
    }
}
