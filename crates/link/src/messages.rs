//! What travels inside the h2 requests and the push stream.

use bytes::{Buf, Bytes, BytesMut};
use serde::{Deserialize, Serialize};

use crate::error::{ErrorKind, LinkError};

/// The worker's description of itself, sent once per connection. The core
/// composes every argument list from this.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Capabilities {
    pub protocol_version: u32,
    pub worker_version: String,
    pub ffmpeg_version: String,
    pub ffprobe_version: String,
    pub encoders: Vec<String>,
    pub decoders: Vec<String>,
    pub hwaccels: Vec<String>,
    /// Hardware encoders that passed a trial encode on this worker, and the
    /// ones that were listed but failed (with ffmpeg's error text).
    pub hw_encoders: Vec<HwTrial>,
    /// Hardware decode of each source codec, proven by a trial decode whose
    /// frames had to stay on the device.
    pub hw_decoders: Vec<HwTrial>,
    /// The worker was started hardware-only. The core enforces its own
    /// record of the worker's policy; this is what the worker was told.
    pub hardware_only: bool,
    /// The all-in-one image's package pin, when the worker runs in it.
    #[serde(default)]
    pub image: Option<serde_json::Value>,
}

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
    pub fn hwaccel(self) -> (&'static str, &'static str) {
        match self {
            Self::Vaapi => ("vaapi", "vaapi"),
            Self::Qsv => ("qsv", "qsv"),
            Self::Nvenc => ("cuda", "cuda"),
            Self::Videotoolbox => ("videotoolbox", "videotoolbox_vld"),
            Self::Vulkan => ("vulkan", "vulkan"),
            Self::Amf => ("d3d11va", "d3d11"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HwTrial {
    /// Encoder name (`av1_vaapi`) for encoders, codec name (`h264`) for decoders.
    pub name: String,
    pub family: HwFamily,
    /// Device path when the family takes one (`/dev/dri/renderD128`).
    pub device: Option<String>,
    pub ok: bool,
    /// ffmpeg's error text when the trial failed (for the operator).
    pub error: Option<String>,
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
    /// A hardware device path. The worker accepts only a device one of its
    /// own trials proved.
    Device(String),
    /// The job's source as the worker serves it to its own ffmpeg. Only
    /// valid as an input, right after `-f <one of SOURCE_FORMATS>`.
    LinkInput,
    /// ffmpeg's standard output (`pipe:1`): the pass's side stream. Only
    /// valid as the last argument.
    Stdout,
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
    fn crc_queries_are_checked() {
        assert_eq!(CrcQuery { runs: vec![(0, 4), (9, 11)] }.count(11), Some(6));
        assert_eq!(CrcQuery { runs: vec![(0, 4), (9, 12)] }.count(11), None);
        assert_eq!(CrcQuery { runs: vec![(4, 4)] }.count(11), None);
        assert_eq!(CrcQuery { runs: vec![(5, 6), (0, 1)] }.count(11), None);
        assert_eq!(CrcQuery { runs: vec![(0, 4), (4, 6)] }.count(11), None, "adjacent runs are one run");
    }

    #[test]
    fn pass_end_codes_are_stable() {
        assert_eq!(serde_json::to_string(&PassEnd::PassStalled).unwrap(), "\"PASS_STALLED\"");
    }
}
