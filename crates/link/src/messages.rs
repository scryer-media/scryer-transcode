//! What travels inside the h2 requests and the push stream.

use bytes::{Buf, Bytes, BytesMut};
use serde::{Deserialize, Serialize};

use crate::error::{ErrorKind, LinkError};

/// Hardware families the core knows how to compose a pipeline for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HwFamily {
    Vaapi,
    Qsv,
    Nvenc,
    Videotoolbox,
    Vulkan,
    Amf,
    /// A family a newer worker knows and this build does not.
    #[serde(other)]
    Unknown,
}

impl HwFamily {
    pub fn of_encoder(name: &str) -> Option<Self> {
        Some(match name.rsplit('_').next()? {
            "vaapi" => Self::Vaapi,
            "qsv" => Self::Qsv,
            "nvenc" => Self::Nvenc,
            "videotoolbox" => Self::Videotoolbox,
            "vulkan" => Self::Vulkan,
            "amf" => Self::Amf,
            _ => return None,
        })
    }

    /// The `-hwaccel` name and `-hwaccel_output_format` for decode.
    pub fn hwaccel(self) -> Option<(&'static str, &'static str)> {
        Some(match self {
            Self::Vaapi => ("vaapi", "vaapi"),
            Self::Qsv => ("qsv", "qsv"),
            Self::Nvenc => ("cuda", "cuda"),
            Self::Videotoolbox => ("videotoolbox", "videotoolbox_vld"),
            Self::Vulkan => ("vulkan", "vulkan"),
            Self::Amf => ("d3d11va", "d3d11"),
            Self::Unknown => return None,
        })
    }
}

/// One ffmpeg argument. Only `Lit` is free text, and the worker's guard
/// vets it; everything that names a file or a location is typed, so the
/// worker resolves it and can bound it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Arg {
    Lit(String),
    /// A plain file name inside the run's own scratch folder.
    Scratch(String),
    /// A hardware device by the id the worker's check-in gave it. The worker
    /// resolves it to the device and accepts only a device one of its own
    /// probes proved; device paths never travel on the link.
    Device(String),
    /// The job's source as the worker serves it to its own ffmpeg. Only
    /// valid as an input, right after `-f <one of SOURCE_FORMATS>`.
    LinkInput,
    /// ffmpeg's standard output (`pipe:1`): the pass's side stream. Only
    /// valid as the last argument.
    Stdout,
    /// A filter chain (after `-vf`, `-af`, `-filter`) or a bitstream filter
    /// list (after `-bsf`). The worker checks each filter and option against
    /// its lists and writes the text ffmpeg parses itself: values never
    /// carry ffmpeg's quoting or escapes.
    Filters(Vec<Filter>),
}

/// One filter or bitstream filter and its options, in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filter {
    pub name: String,
    #[serde(default)]
    pub options: Vec<FilterOption>,
}

/// `key=value`. Options are always named: positional values are not sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterOption {
    pub key: String,
    pub value: String,
}

/// The text ffmpeg parses for a filter chain or bitstream filter list:
/// `name=key=value:key=value,name...`, with each `,` inside a value escaped
/// once for the list level. This is exact only for values that hold none of
/// ffmpeg's other special characters (`\ ' : = ; [ ]` and spaces), which is
/// what the worker's guard accepts.
pub fn render_filters(fs: &[Filter]) -> String {
    let mut out = String::new();
    for (i, f) in fs.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&f.name);
        for (j, o) in f.options.iter().enumerate() {
            out.push(if j == 0 { '=' } else { ':' });
            out.push_str(&o.key);
            out.push('=');
            out.push_str(&o.value.replace(',', "\\,"));
        }
    }
    out
}

impl Filter {
    pub fn new(name: &str) -> Self {
        Filter { name: name.into(), options: vec![] }
    }

    /// Adds `key=value`.
    pub fn opt(mut self, key: &str, value: impl Into<String>) -> Self {
        self.options.push(FilterOption { key: key.into(), value: value.into() });
        self
    }
}

/// One pre-fetched unit of the source (index in `UNIT`s).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefetchUnit {
    pub index: u64,
    pub len: u32,
    pub crc: u64,
}

/// What the core pushes down the control stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "push", rename_all = "snake_case")]
pub enum Push {
    /// A job this worker will get a pass for. The attachment holds the
    /// pre-fetched units back to back. `slice_units` is one slice of source
    /// in `UNIT`s: the cache keeps a window of two slices behind its reader.
    Job {
        job: String,
        handle: String,
        size: u64,
        prefetch: Vec<PrefetchUnit>,
        #[serde(default)]
        slice_units: Option<u32>,
    },
    /// Run one pass of the job: one ffmpeg that reads the source once from
    /// where its arguments seek to. Each video segment named in
    /// `segment_list` (a scratch file ffmpeg appends to when it closes a
    /// segment) goes up as `r<run>-v<n>` and leaves the scratch once the
    /// core accepts it; ffmpeg's standard output goes up as `r<run>-side`
    /// as it is produced.
    ///
    /// `keep_from`: the source byte a restart of this run would read from;
    /// the worker keeps the source from there on. Each accepted segment's
    /// finish answers with the next one (`x-keep-from`).
    Pass {
        job: String,
        run: u32,
        args: Vec<Arg>,
        segment_list: Option<String>,
        #[serde(default)]
        keep_from: Option<u64>,
    },
    /// Drop the job: stop its ffmpeg and forget its state.
    Cancel { job: String },
    /// First push of every session: the jobs the core may still give this
    /// worker. Kept spill of any other job is deleted.
    Retain { jobs: Vec<String> },
    /// Run the scratch write test and the hardware probes again now (once
    /// the worker is idle), then send a new check-in.
    Recheck,
    /// The least severe log level the worker sends from now on.
    LogLevel { level: crate::log::Level },
    /// A push a newer core sends that this build does not know. Ignored.
    #[serde(other)]
    Unknown,
}

/// What the worker sends up the control stream (the request body of
/// `POST /v1/control`), framed by [`encode_notice`] and read with
/// [`NoticeReader`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "notice", rename_all = "snake_case")]
pub enum Notice {
    /// The worker did not take a pushed job; nothing of it runs and any
    /// pass of it ends `PASS_NOT_HELD`. `held` names the job the worker
    /// holds when that is the reason; that job is not affected.
    JobRefused {
        job: String,
        reason: JobRefusal,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        held: Option<String>,
    },
    /// A notice a newer worker sends that this build does not know.
    #[serde(other)]
    Unknown,
}

/// Why a worker did not take a pushed job. A released code is never renamed
/// or reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum JobRefusal {
    /// The worker holds another job; a worker holds one at a time.
    #[serde(rename = "JOB_WORKER_HOLDS_ANOTHER")]
    WorkerHoldsAnother,
    /// The job's source size is outside what a worker takes.
    #[serde(rename = "JOB_SOURCE_SIZE_OUT_OF_RANGE")]
    SourceSizeOutOfRange,
    #[serde(other)]
    Unknown,
}

/// Largest notice JSON.
pub const MAX_NOTICE: usize = 4096;

impl Notice {
    pub fn validate(&self) -> Result<(), LinkError> {
        let bad = |what: &str| Err(LinkError::new(ErrorKind::NoticeInvalid, what.to_string()));
        match self {
            Self::JobRefused { job, held, .. } => {
                if !crate::api::valid_id(job) {
                    return bad("job id");
                }
                if held.as_deref().is_some_and(|h| !crate::api::valid_id(h)) {
                    return bad("held job id");
                }
                Ok(())
            }
            Self::Unknown => Ok(()),
        }
    }
}

/// `u32 json length || json`, checked against [`Notice::validate`] and
/// [`MAX_NOTICE`].
pub fn encode_notice(n: &Notice) -> Result<Bytes, LinkError> {
    n.validate()?;
    let json = serde_json::to_vec(n).map_err(|e| LinkError::new(ErrorKind::NoticeInvalid, e.to_string()))?;
    if json.len() > MAX_NOTICE {
        return Err(LinkError::new(ErrorKind::BodyTooLarge, format!("{} bytes", json.len())));
    }
    let mut b = BytesMut::with_capacity(4 + json.len());
    b.extend_from_slice(&(json.len() as u32).to_be_bytes());
    b.extend_from_slice(&json);
    Ok(b.freeze())
}

/// Splits the worker's side of the control stream into notices. The length
/// is checked as soon as its four bytes are in, before anything is buffered
/// toward it; every notice is validated.
#[derive(Default)]
pub struct NoticeReader {
    buf: BytesMut,
}

impl NoticeReader {
    pub fn feed(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    /// Bytes buffered toward the next notice.
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    pub fn next_notice(&mut self) -> Result<Option<Notice>, LinkError> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let jl = u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize;
        if jl > MAX_NOTICE {
            return Err(LinkError::new(ErrorKind::BodyTooLarge, format!("notice of {jl} bytes")));
        }
        if self.buf.len() < 4 + jl {
            return Ok(None);
        }
        self.buf.advance(4);
        let json = self.buf.split_to(jl);
        let n: Notice = serde_json::from_slice(&json).map_err(|e| LinkError::new(ErrorKind::NoticeInvalid, e.to_string()))?;
        n.validate()?;
        Ok(Some(n))
    }
}

/// `POST /v1/crcs/{handle}` after a worker restart: the units the worker
/// still holds on scratch, as `[first, end)` runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrcQuery {
    pub runs: Vec<(u64, u64)>,
}

impl CrcQuery {
    /// Units queried, or `None` when a run is empty, reversed, out of order,
    /// overlapping or past `units` (the source's unit count).
    pub fn count(&self, units: u64) -> Option<u64> {
        let mut last = 0u64;
        let mut n = 0u64;
        for (i, &(a, b)) in self.runs.iter().enumerate() {
            if a >= b || b > units || (i > 0 && a <= last) {
                return None;
            }
            last = b;
            n += b - a;
        }
        Some(n)
    }
}

/// The core's answer: `known` is false when the core holds no CRCs for the
/// job (the worker then discards its spill). Otherwise one entry per
/// queried unit, in order: the CRC64-NVMe of the unit the core served, or
/// `None` when it never served that unit whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrcAnswer {
    pub known: bool,
    pub crcs: Vec<Option<u64>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadFinish {
    pub size: u64,
    pub crc: u64,
}

/// Largest encoded [`UploadFinish`].
pub const MAX_UPLOAD_FINISH: usize = 256;

impl UploadFinish {
    /// A finish of at most [`crate::api::MAX_OUTPUT_BYTES`].
    pub fn decode(b: &[u8]) -> Result<Self, LinkError> {
        if b.len() > MAX_UPLOAD_FINISH {
            return Err(LinkError::new(ErrorKind::BodyTooLarge, format!("{} bytes", b.len())));
        }
        let f: Self = serde_json::from_slice(b).map_err(|e| LinkError::new(ErrorKind::ReportInvalid, e.to_string()))?;
        if f.size > crate::api::MAX_OUTPUT_BYTES {
            return Err(LinkError::new(ErrorKind::UploadQuota, format!("{} bytes", f.size)));
        }
        Ok(f)
    }
}

/// How a pass ended on the worker. Stable codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PassEnd {
    /// ffmpeg exited 0 and every upload was accepted.
    PassDone,
    /// The guard refused the arguments; nothing ran and nothing was written.
    PassRefused,
    /// ffmpeg exited non-zero or was killed by a signal.
    PassFfmpegFailed,
    /// No source read, output or log line for the stall limit; ffmpeg stopped.
    PassStalled,
    /// An upload failed; ffmpeg stopped.
    PassUploadFailed,
    /// The worker could not start or watch ffmpeg.
    PassWorkerError,
    /// The worker does not hold this job (it holds another one, or none),
    /// or a pass of the job is already running; nothing ran. A job pushed
    /// while another is held is not taken, so its passes end this way.
    PassNotHeld,
    /// An end a newer worker reports that this build does not know.
    #[serde(other)]
    Unknown,
}

/// What a worker's source cache did, counted since the cache was made or
/// last taken over.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheFacts {
    /// Units present when the cache was taken over (kept across a dropped
    /// connection, or listed on scratch and vouched for by the core after a
    /// worker restart), and their bytes.
    pub kept_units: u64,
    pub kept_bytes: u64,
    /// Bytes ffmpeg was served from those kept units.
    pub kept_served_bytes: u64,
    /// Spilled units read back that failed their CRC64-NVMe or length check.
    pub crc_dropped: u64,
    /// Units listed on scratch at a restart that the core had no CRC for.
    pub unvouched: u64,
    /// Spill writes that failed (the unit was dropped from RAM).
    pub spill_failed: u64,
    /// Bytes of the CRC exchange at a restart.
    pub crc_exchange_bytes: u64,
    /// Bytes fetched again for units this cache had fetched before.
    pub refetch_bytes: u64,
    /// Bytes fetched over the link, and bytes served to ffmpeg.
    pub read_bytes: u64,
    pub served_bytes: u64,
    /// Most unpinned units in RAM, and the bound on it.
    pub peak_loose_units: u64,
    pub loose_bound_units: u64,
    /// Most units held at once (RAM and spill, pinned not counted), and the
    /// bound past which reads wait for the core to confirm a segment.
    pub peak_held_units: u64,
    pub hold_cap_units: u64,
    /// Times the hold was let go because reads waited on it while no
    /// finished segment waited to be confirmed.
    pub hold_released: u64,
    pub peak_spill_bytes: u64,
}

/// `POST /v1/report/{job}/{run}`: the end of a pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassReport {
    pub end: PassEnd,
    /// For people: the guard's reason, the upload error, the tail of
    /// ffmpeg's log.
    pub detail: String,
    pub exit_code: Option<i32>,
    pub wall_ms: u64,
    pub peak_scratch_bytes: u64,
    pub cache: CacheFacts,
    /// With [`PassEnd::PassRefused`]: the health problems that made the
    /// worker refuse the pass, with the same codes its check-in shows.
    #[serde(default)]
    pub problems: Vec<crate::checkin::Problem>,
    /// With [`PassEnd::PassRefused`] by the guard: one of [`guard`]'s codes
    /// (a newer worker may send one this build does not know).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard: Option<String>,
}

/// Longest [`PassReport::detail`], in bytes.
pub const MAX_DETAIL: usize = 32 * 1024;
/// Largest encoded [`PassReport`]: room for a detail of quotes and
/// backslashes (each escaped to two bytes) and the problems.
pub const MAX_REPORT: usize = 128 * 1024;

impl PassReport {
    /// Make `detail` fit [`PassReport::validate`]: `\r\n` and lone `\r`
    /// (ffmpeg's progress lines) become `\n`, every other character
    /// [`crate::text::is_clean`] refuses is replaced in each line, and the
    /// last [`MAX_DETAIL`] bytes are kept from the start of a line. What
    /// ffmpeg prints is not ours to refuse, so it is cleaned before sending.
    pub fn scrub(&mut self) {
        let d = &mut self.detail;
        let lines_ok = d.split('\n').all(crate::text::is_clean);
        if !lines_ok {
            let mut out = String::with_capacity(d.len());
            for (i, line) in d.replace("\r\n", "\n").split(['\n', '\r']).enumerate() {
                if i > 0 {
                    out.push('\n');
                }
                let mut l = line.to_string();
                crate::text::scrub(&mut l);
                out.push_str(&l);
            }
            *d = out;
        }
        if d.len() > MAX_DETAIL {
            let mut from = d.len() - MAX_DETAIL;
            while !d.is_char_boundary(from) {
                from += 1;
            }
            // Start at a whole line when one begins inside the kept part.
            if let Some(nl) = d[from..].find('\n') {
                from += nl + 1;
            }
            d.drain(..from);
        }
    }

    pub fn validate(&self) -> Result<(), LinkError> {
        let bad = |what: String| Err(LinkError::new(ErrorKind::ReportInvalid, what));
        if self.detail.len() > MAX_DETAIL {
            return bad(format!("detail longer than {MAX_DETAIL} bytes"));
        }
        if !self.detail.split('\n').all(crate::text::is_clean) {
            return Err(LinkError::new(ErrorKind::TextUnprintable, "report detail"));
        }
        if self.problems.len() > crate::checkin::MAX_PROBLEMS {
            return bad(format!("more than {} problems", crate::checkin::MAX_PROBLEMS));
        }
        if let Some(g) = &self.guard
            && (g.is_empty() || g.len() > crate::checkin::MAX_NAME || !g.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'))
        {
            return bad("guard code".into());
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>, LinkError> {
        self.validate()?;
        let b = serde_json::to_vec(self).map_err(|e| LinkError::new(ErrorKind::ReportInvalid, e.to_string()))?;
        if b.len() > MAX_REPORT {
            return Err(LinkError::new(ErrorKind::BodyTooLarge, format!("{} bytes", b.len())));
        }
        Ok(b)
    }

    pub fn decode(b: &[u8]) -> Result<Self, LinkError> {
        if b.len() > MAX_REPORT {
            return Err(LinkError::new(ErrorKind::BodyTooLarge, format!("{} bytes", b.len())));
        }
        let r: Self = serde_json::from_slice(b).map_err(|e| LinkError::new(ErrorKind::ReportInvalid, e.to_string()))?;
        r.validate()?;
        Ok(r)
    }
}

/// Why the worker's guard refused a pass's arguments.
pub mod guard {
    /// An option the worker does not run, or one it reserves for itself.
    pub const OPTION: &str = "GUARD_OPTION";
    /// A container format other than the source formats, matroska or segment.
    pub const FORMAT: &str = "GUARD_FORMAT";
    /// A literal that names a file, a URL or a protocol.
    pub const LOCATION: &str = "GUARD_LOCATION";
    /// The input is not exactly one link input after a source format.
    pub const INPUT: &str = "GUARD_INPUT";
    /// An output that is not a scratch name, the segment pattern or standard
    /// output last.
    pub const OUTPUT: &str = "GUARD_OUTPUT";
    /// A filter not on the list, or one that opens files or channels.
    pub const FILTER: &str = "GUARD_FILTER";
    /// A bitstream filter or its expression is not on the list.
    pub const BSF: &str = "GUARD_BSF";
    /// An encoder parameter key or value not on the list.
    pub const ENCODER_PARAMS: &str = "GUARD_ENCODER_PARAMS";
    /// A device id this worker did not prove.
    pub const DEVICE: &str = "GUARD_DEVICE";
    /// More arguments or longer ones than the bounds.
    pub const BOUNDS: &str = "GUARD_BOUNDS";
    /// The worker is hardware-only and the pass names a software video
    /// encoder.
    pub const HARDWARE_ONLY: &str = "GUARD_HARDWARE_ONLY";
    pub const ALL: &[&str] = &[OPTION, FORMAT, LOCATION, INPUT, OUTPUT, FILTER, BSF, ENCODER_PARAMS, DEVICE, BOUNDS, HARDWARE_ONLY];
}

/// Largest push JSON and attachment the worker accepts.
pub const MAX_PUSH_JSON: usize = 16 << 20;
pub const MAX_PUSH_ATTACHMENT: usize = 64 << 20;

/// `u32 json length || json || u32 attachment length || attachment`
pub fn encode_push(p: &Push, attachment: &[u8]) -> Result<Bytes, LinkError> {
    let json = serde_json::to_vec(p).map_err(|e| LinkError::new(ErrorKind::PushMalformed, e.to_string()))?;
    if json.len() > MAX_PUSH_JSON {
        return Err(LinkError::new(ErrorKind::PushJsonTooLarge, format!("{} bytes", json.len())));
    }
    if attachment.len() > MAX_PUSH_ATTACHMENT {
        return Err(LinkError::new(ErrorKind::PushAttachmentTooLarge, format!("{} bytes", attachment.len())));
    }
    let mut b = BytesMut::with_capacity(8 + json.len() + attachment.len());
    b.extend_from_slice(&(json.len() as u32).to_be_bytes());
    b.extend_from_slice(&json);
    b.extend_from_slice(&(attachment.len() as u32).to_be_bytes());
    b.extend_from_slice(attachment);
    Ok(b.freeze())
}

/// Splits the control stream into pushes. Each length is checked as soon
/// as its four bytes are in, before anything is buffered toward it.
#[derive(Default)]
pub struct PushReader {
    buf: BytesMut,
}

impl PushReader {
    pub fn feed(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    /// Bytes buffered toward the next push.
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    pub fn next_push(&mut self) -> Result<Option<(Push, Bytes)>, LinkError> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let jl = u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize;
        if jl > MAX_PUSH_JSON {
            return Err(LinkError::new(ErrorKind::PushJsonTooLarge, format!("{jl} bytes")));
        }
        if self.buf.len() < 8 + jl {
            return Ok(None);
        }
        let a = &self.buf[4 + jl..8 + jl];
        let al = u32::from_be_bytes([a[0], a[1], a[2], a[3]]) as usize;
        if al > MAX_PUSH_ATTACHMENT {
            return Err(LinkError::new(ErrorKind::PushAttachmentTooLarge, format!("{al} bytes")));
        }
        if self.buf.len() < 8 + jl + al {
            return Ok(None);
        }
        self.buf.advance(4);
        let json = self.buf.split_to(jl);
        self.buf.advance(4);
        let att = self.buf.split_to(al).freeze();
        let push = serde_json::from_slice(&json).map_err(|e| LinkError::new(ErrorKind::PushMalformed, e.to_string()))?;
        Ok(Some((push, att)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_codes_are_distinct() {
        let mut all = guard::ALL.to_vec();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), guard::ALL.len());
        assert!(all.iter().all(|c| c.starts_with("GUARD_") && c.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')));
    }

    #[test]
    fn push_frames_round_trip_in_pieces() {
        let p = Push::Pass {
            job: "j1".into(),
            run: 2,
            args: vec![Arg::Lit("-y".into()), Arg::LinkInput, Arg::Stdout],
            segment_list: Some("v.csv".into()),
            keep_from: Some(9),
        };
        let f = encode_push(&p, b"abc").unwrap();
        let mut r = PushReader::default();
        for b in f.iter() {
            assert!(r.next_push().unwrap().is_none());
            r.feed(&[*b]);
        }
        let (got, att) = r.next_push().unwrap().unwrap();
        assert_eq!(got, p);
        assert_eq!(&att[..], b"abc");
        assert_eq!(r.buffered(), 0);
    }

    #[test]
    fn oversized_lengths_are_refused_at_once() {
        let mut r = PushReader::default();
        r.feed(&(1u32 << 30).to_be_bytes());
        assert_eq!(r.next_push().unwrap_err().kind(), ErrorKind::PushJsonTooLarge);
        let mut r = PushReader::default();
        r.feed(&2u32.to_be_bytes());
        r.feed(b"{}");
        r.feed(&(1u32 << 30).to_be_bytes());
        assert_eq!(r.next_push().unwrap_err().kind(), ErrorKind::PushAttachmentTooLarge);
        let mut r = PushReader::default();
        r.feed(&2u32.to_be_bytes());
        r.feed(b"{}");
        r.feed(&0u32.to_be_bytes());
        assert_eq!(r.next_push().unwrap_err().kind(), ErrorKind::PushMalformed);
    }

    #[test]
    fn notices_round_trip_in_pieces_and_are_checked() {
        let n = Notice::JobRefused { job: "job-2".into(), reason: JobRefusal::WorkerHoldsAnother, held: Some("job-1".into()) };
        let mut f = encode_notice(&n).unwrap().to_vec();
        f.extend_from_slice(&encode_notice(&Notice::JobRefused { job: "j3".into(), reason: JobRefusal::SourceSizeOutOfRange, held: None }).unwrap());
        let mut r = NoticeReader::default();
        let mut got = vec![];
        for b in &f {
            r.feed(&[*b]);
            while let Some(x) = r.next_notice().unwrap() {
                got.push(x);
            }
        }
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], n);
        assert_eq!(r.buffered(), 0);
        let json = serde_json::to_string(&n).unwrap();
        assert!(json.contains("\"JOB_WORKER_HOLDS_ANOTHER\""), "{json}");

        let mut r = NoticeReader::default();
        r.feed(&((MAX_NOTICE + 1) as u32).to_be_bytes());
        assert_eq!(r.next_notice().unwrap_err().kind(), ErrorKind::BodyTooLarge, "refused before the body arrives");
        let frame = |j: &str| {
            let mut v = (j.len() as u32).to_be_bytes().to_vec();
            v.extend_from_slice(j.as_bytes());
            v
        };
        let mut r = NoticeReader::default();
        r.feed(&frame(r#"{"notice":"job_refused","job":"../x","reason":"JOB_WORKER_HOLDS_ANOTHER"}"#));
        assert_eq!(r.next_notice().unwrap_err().kind(), ErrorKind::NoticeInvalid);
        assert!(encode_notice(&Notice::JobRefused { job: "j".into(), reason: JobRefusal::WorkerHoldsAnother, held: Some("a/b".into()) }).is_err());
        let mut r = NoticeReader::default();
        r.feed(&frame("{"));
        assert_eq!(r.next_notice().unwrap_err().kind(), ErrorKind::NoticeInvalid);
        // A newer worker's notice and reason decode.
        let mut r = NoticeReader::default();
        r.feed(&frame(r#"{"notice":"draining","until":5}"#));
        r.feed(&frame(r#"{"notice":"job_refused","job":"j","reason":"JOB_GPU_TOO_HOT"}"#));
        assert_eq!(r.next_notice().unwrap(), Some(Notice::Unknown));
        assert_eq!(r.next_notice().unwrap(), Some(Notice::JobRefused { job: "j".into(), reason: JobRefusal::Unknown, held: None }));
    }

    #[test]
    fn crc_queries_are_checked() {
        assert_eq!(CrcQuery { runs: vec![(0, 4), (9, 11)] }.count(11), Some(6));
        assert_eq!(CrcQuery { runs: vec![(0, 4), (9, 12)] }.count(11), None);
        assert_eq!(CrcQuery { runs: vec![(4, 4)] }.count(11), None);
        assert_eq!(CrcQuery { runs: vec![(5, 6), (0, 1)] }.count(11), None);
        assert_eq!(CrcQuery { runs: vec![(0, 4), (4, 6)] }.count(11), None, "adjacent runs are one run");
    }

    fn report(detail: &str) -> PassReport {
        PassReport {
            end: PassEnd::PassFfmpegFailed,
            detail: detail.into(),
            exit_code: Some(1),
            wall_ms: 1,
            peak_scratch_bytes: 0,
            cache: CacheFacts::default(),
            problems: vec![],
            guard: None,
        }
    }

    /// ffmpeg's progress lines and escape codes are cleaned before sending;
    /// a report that still holds them, or is past its bounds, is refused.
    #[test]
    fn reports_are_scrubbed_on_send_and_bounded_on_arrival() {
        let mut r = report("frame=1\rframe=2\r\n\x1b[31merror\x1b[0m\nlast\u{202E}");
        assert_eq!(PassReport::decode(&serde_json::to_vec(&r).unwrap()).unwrap_err().kind(), ErrorKind::TextUnprintable);
        r.scrub();
        assert_eq!(r.detail, "frame=1\nframe=2\n\u{FFFD}[31merror\u{FFFD}[0m\nlast\u{FFFD}");
        assert_eq!(PassReport::decode(&r.encode().unwrap()).unwrap(), r);

        let mut long = report(&format!("{}\n{}", "a".repeat(MAX_DETAIL), "b\\\"".repeat(MAX_DETAIL / 4)));
        assert_eq!(PassReport::decode(&serde_json::to_vec(&long).unwrap()).unwrap_err().kind(), ErrorKind::ReportInvalid);
        long.scrub();
        assert!(long.detail.len() <= MAX_DETAIL && long.detail.starts_with('b'), "the tail is kept from a line start");
        assert!(PassReport::decode(&long.encode().unwrap()).is_ok());

        let mut g = report("");
        g.guard = Some("GUARD_option".into());
        assert_eq!(PassReport::decode(&serde_json::to_vec(&g).unwrap()).unwrap_err().kind(), ErrorKind::ReportInvalid);
        g.guard = Some(guard::OPTION.into());
        g.problems = vec![crate::checkin::Problem::new(crate::checkin::ProblemCode::FfmpegMissing); crate::checkin::MAX_PROBLEMS + 1];
        assert_eq!(PassReport::decode(&serde_json::to_vec(&g).unwrap()).unwrap_err().kind(), ErrorKind::ReportInvalid);
        assert_eq!(PassReport::decode(&vec![b' '; MAX_REPORT + 1]).unwrap_err().kind(), ErrorKind::BodyTooLarge);
    }

    #[test]
    fn finishes_are_bounded() {
        let ok = UploadFinish { size: 9, crc: 1 };
        assert_eq!(UploadFinish::decode(&serde_json::to_vec(&ok).unwrap()).unwrap(), ok);
        let big = UploadFinish { size: crate::api::MAX_OUTPUT_BYTES + 1, crc: 1 };
        assert_eq!(UploadFinish::decode(&serde_json::to_vec(&big).unwrap()).unwrap_err().kind(), ErrorKind::UploadQuota);
        assert_eq!(UploadFinish::decode(b"{").unwrap_err().kind(), ErrorKind::ReportInvalid);
    }

    #[test]
    fn pass_end_codes_are_stable() {
        assert_eq!(serde_json::to_string(&PassEnd::PassStalled).unwrap(), "\"PASS_STALLED\"");
    }
}
