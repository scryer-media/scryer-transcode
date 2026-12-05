//! The worker's log channel to the core.
//!
//! ```text
//! POST /v1/log   Batch   -> 204, or 4xx with x-reason LINK_LOG_*
//! ```
//!
//! The worker keeps records in a bounded [`Ring`] and sends them in
//! [`Batch`]es; while it is disconnected the ring keeps filling, oldest
//! dropped first and counted, and the rest go up after the reconnect. The
//! sender never waits on the core: a full ring drops, and a batch the
//! [`RateGate`] does not admit is dropped and counted. The core applies the
//! same bounds with [`Batch::decode`] and its own [`RateGate`]; it never
//! trusts the worker for them.
//!
//! Records are cleaned at the source with a [`Redactor`]: registered
//! secrets (the enrolment token, loopback route ids) are replaced, and the
//! scratch folder's absolute path is shortened to `<scratch>`.

use std::collections::VecDeque;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::{ErrorKind, LinkError};

/// Longest message, target, field key and field value.
pub const MAX_MESSAGE: usize = 4096;
pub const MAX_TARGET: usize = 64;
pub const MAX_FIELD_KEY: usize = 32;
pub const MAX_FIELD_VALUE: usize = 256;
/// Most fields on one record.
pub const MAX_FIELDS: usize = 8;
/// Most records and encoded bytes in one batch.
pub const MAX_BATCH_RECORDS: usize = 256;
pub const MAX_BATCH_BYTES: usize = 512 * 1024;
/// The worker's ring: most records and bytes held while waiting to be sent.
pub const RING_RECORDS: usize = 8192;
pub const RING_BYTES: usize = 8 << 20;
/// Rate: records per second sustained, and the burst on top (large enough
/// that a full ring goes up at once after a reconnect).
pub const RATE_PER_SECOND: u32 = 500;
pub const RATE_BURST: u32 = RING_RECORDS as u32;
/// How long the worker gathers records before sending a batch.
pub const BATCH_DELAY: Duration = Duration::from_millis(500);

/// Most severe first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Error,
    Warn,
    #[default]
    Info,
    Debug,
    Trace,
    /// A level a newer peer knows. Treated as the least severe.
    #[serde(other)]
    Unknown,
}

impl Level {
    /// Whether a record at `self` is sent when the core asked for `wanted`.
    pub fn passes(self, wanted: Level) -> bool {
        self <= wanted
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The worker itself.
    #[default]
    Worker,
    /// A line of a pass's ffmpeg standard error.
    Ffmpeg,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// Unix milliseconds on the worker's clock.
    pub time_ms: u64,
    pub level: Level,
    #[serde(default)]
    pub source: Source,
    /// The module that logged it (`worker::cache`).
    pub target: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<(String, String)>,
}

impl Record {
    pub fn validate(&self) -> Result<(), LinkError> {
        let big = |what: &str| Err(LinkError::new(ErrorKind::LogRecordTooLarge, what.to_string()));
        if self.message.len() > MAX_MESSAGE {
            return big("message");
        }
        if self.target.is_empty()
            || self.target.len() > MAX_TARGET
            || !self.target.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b':' || b == b'-')
        {
            return big("target");
        }
        if self.job.as_deref().is_some_and(|j| !crate::api::valid_id(j)) {
            return big("job id");
        }
        if self.fields.len() > MAX_FIELDS {
            return big("fields");
        }
        for (k, v) in &self.fields {
            if k.is_empty() || k.len() > MAX_FIELD_KEY || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') || v.len() > MAX_FIELD_VALUE {
                return big("field");
            }
        }
        Ok(())
    }

    /// Bytes this record holds, for the ring's byte bound.
    pub fn weight(&self) -> usize {
        64 + self.target.len()
            + self.message.len()
            + self.job.as_ref().map_or(0, String::len)
            + self.fields.iter().map(|(k, v)| k.len() + v.len()).sum::<usize>()
    }

    /// Cut every part to its bound, at a character boundary, so a record
    /// built from long text still goes out.
    pub fn clamp(mut self) -> Self {
        cut(&mut self.message, MAX_MESSAGE);
        cut(&mut self.target, MAX_TARGET);
        self.fields.truncate(MAX_FIELDS);
        for (k, v) in &mut self.fields {
            cut(k, MAX_FIELD_KEY);
            cut(v, MAX_FIELD_VALUE);
        }
        self
    }
}

fn cut(s: &mut String, max: usize) {
    if s.len() > max {
        let mut n = max;
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        s.truncate(n);
    }
}

/// `POST /v1/log`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Batch {
    pub records: Vec<Record>,
    /// Records the worker dropped since its last accepted batch (ring full,
    /// rate, or a record that broke a bound), so the core can say so.
    #[serde(default)]
    pub dropped: u64,
}

impl Batch {
    pub fn encode(&self) -> Result<Vec<u8>, LinkError> {
        self.validate()?;
        let b = serde_json::to_vec(self).map_err(|e| LinkError::new(ErrorKind::Protocol, e.to_string()))?;
        if b.len() > MAX_BATCH_BYTES {
            return Err(LinkError::new(ErrorKind::LogBatchTooLarge, format!("{} bytes", b.len())));
        }
        Ok(b)
    }

    /// The accepting side: every bound, before anything is kept.
    pub fn decode(b: &[u8]) -> Result<Self, LinkError> {
        if b.len() > MAX_BATCH_BYTES {
            return Err(LinkError::new(ErrorKind::LogBatchTooLarge, format!("{} bytes", b.len())));
        }
        let batch: Self = serde_json::from_slice(b).map_err(|e| LinkError::new(ErrorKind::Protocol, e.to_string()))?;
        batch.validate()?;
        Ok(batch)
    }

    fn validate(&self) -> Result<(), LinkError> {
        if self.records.len() > MAX_BATCH_RECORDS {
            return Err(LinkError::new(ErrorKind::LogBatchTooLarge, format!("{} records", self.records.len())));
        }
        self.records.iter().try_for_each(Record::validate)
    }
}

/// A token bucket over records. Both sides run one per worker connection
/// with the same constants; the worker drops what it would not admit, the
/// core refuses a batch with `LINK_LOG_RATE`.
#[derive(Debug, Clone)]
pub struct RateGate {
    tokens: f64,
    per_second: f64,
    burst: f64,
    last: Option<std::time::Instant>,
}

impl Default for RateGate {
    fn default() -> Self {
        Self::new(RATE_PER_SECOND, RATE_BURST)
    }
}

impl RateGate {
    pub fn new(per_second: u32, burst: u32) -> Self {
        Self { tokens: burst as f64, per_second: per_second as f64, burst: burst as f64, last: None }
    }

    /// Admit `n` records at `now`, or refuse all of them.
    pub fn admit(&mut self, now: std::time::Instant, n: usize) -> Result<(), LinkError> {
        if let Some(last) = self.last {
            self.tokens = (self.tokens + now.saturating_duration_since(last).as_secs_f64() * self.per_second).min(self.burst);
        }
        self.last = Some(now);
        if (n as f64) > self.tokens {
            return Err(LinkError::new(ErrorKind::LogRate, format!("{n} records over the rate")));
        }
        self.tokens -= n as f64;
        Ok(())
    }
}

/// The worker's bounded buffer of records not yet accepted by the core.
#[derive(Debug, Default)]
pub struct Ring {
    records: VecDeque<Record>,
    bytes: usize,
    dropped: u64,
    level: Level,
}

impl Ring {
    pub fn new() -> Self {
        Self::default()
    }

    /// The level the core asked for (default info).
    pub fn set_level(&mut self, level: Level) {
        self.level = level;
    }

    pub fn level(&self) -> Level {
        self.level
    }

    /// Never blocks: a record below the level is skipped, one that breaks a
    /// bound after clamping is counted as dropped, and a full ring drops
    /// its oldest records.
    pub fn push(&mut self, r: Record) {
        if !r.level.passes(self.level) {
            return;
        }
        let r = r.clamp();
        if r.validate().is_err() {
            self.dropped += 1;
            return;
        }
        self.bytes += r.weight();
        self.records.push_back(r);
        while self.records.len() > RING_RECORDS || self.bytes > RING_BYTES {
            let old = self.records.pop_front().expect("over a bound means not empty");
            self.bytes -= old.weight();
            self.dropped += 1;
        }
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// The next batch to send, oldest first, within the batch bounds. The
    /// records stay in the ring until [`Ring::sent`] says the core took
    /// them, so a batch lost with the connection goes again.
    pub fn peek_batch(&self) -> Batch {
        let mut records = Vec::new();
        let mut size = 64;
        for r in self.records.iter().take(MAX_BATCH_RECORDS) {
            // JSON can grow a string up to six-fold (\u escapes).
            let worst = 6 * r.weight();
            if size + worst > MAX_BATCH_BYTES && !records.is_empty() {
                break;
            }
            size += worst;
            records.push(r.clone());
        }
        Batch { records, dropped: self.dropped }
    }

    /// The core accepted `batch`: forget its records and the drops it
    /// reported.
    pub fn sent(&mut self, batch: &Batch) {
        for _ in 0..batch.records.len().min(self.records.len()) {
            let r = self.records.pop_front().expect("counted");
            self.bytes -= r.weight();
        }
        self.dropped -= batch.dropped.min(self.dropped);
    }

    /// The gate did not admit `batch`: drop its records and count them.
    pub fn shed(&mut self, batch: &Batch) {
        let n = batch.records.len().min(self.records.len());
        for _ in 0..n {
            let r = self.records.pop_front().expect("counted");
            self.bytes -= r.weight();
        }
        self.dropped += n as u64;
    }
}

/// Text cleaning at the source. Every record the worker builds goes
/// through [`Redactor::clean`].
#[derive(Debug, Clone, Default)]
pub struct Redactor {
    secrets: Vec<String>,
    scratch_root: Option<String>,
}

/// What a secret becomes.
pub const REDACTED: &str = "[redacted]";

impl Redactor {
    /// Text that must never appear in a record (shorter than 8 bytes is
    /// refused: too likely to match ordinary text and too short to be a
    /// secret worth the name).
    pub fn add_secret(&mut self, s: &str) {
        if s.len() >= 8 && !self.secrets.iter().any(|x| x == s) {
            self.secrets.push(s.to_string());
        }
    }

    pub fn forget_secret(&mut self, s: &str) {
        self.secrets.retain(|x| x != s);
    }

    /// The scratch folder's absolute path, shown as `<scratch>`.
    pub fn set_scratch_root(&mut self, root: &str) {
        self.scratch_root = (!root.is_empty()).then(|| root.trim_end_matches(['/', '\\']).to_string());
    }

    pub fn clean(&self, text: &str) -> String {
        let mut out = text.to_string();
        // Longest first, so a secret containing another is replaced whole.
        let mut secrets: Vec<&String> = self.secrets.iter().collect();
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        for s in secrets {
            if out.contains(s.as_str()) {
                out = out.replace(s.as_str(), REDACTED);
            }
        }
        if let Some(root) = &self.scratch_root
            && out.contains(root.as_str())
        {
            out = out.replace(root.as_str(), "<scratch>");
        }
        out
    }

    /// A record with its message and field values cleaned.
    pub fn record(&self, mut r: Record) -> Record {
        r.message = self.clean(&r.message);
        for (_, v) in &mut r.fields {
            *v = self.clean(v);
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn rec(i: usize) -> Record {
        Record {
            time_ms: i as u64,
            level: Level::Info,
            source: Source::Worker,
            target: "worker::link".into(),
            message: format!("record {i}"),
            job: None,
            run: None,
            fields: vec![],
        }
    }

    /// Records made while disconnected (the disconnect's reason and each
    /// redial among them) go up in order after the reconnect, and a batch
    /// lost with the connection is sent again.
    #[test]
    fn a_reconnect_delivers_the_ring_in_order() {
        let mut ring = Ring::new();
        ring.push(Record { message: "link lost: LINK_IO".into(), level: Level::Warn, ..rec(0) });
        for i in 1..=300 {
            ring.push(Record { message: format!("redial {i} failed"), ..rec(i) });
        }
        let lost = ring.peek_batch();
        assert_eq!(lost.records.len(), MAX_BATCH_RECORDS);
        // The connection dropped before the core answered: nothing is forgotten.
        assert_eq!(ring.len(), 301);
        let mut got = Vec::new();
        let mut core = RateGate::default();
        while !ring.is_empty() {
            let b = Batch::decode(&ring.peek_batch().encode().unwrap()).unwrap();
            core.admit(Instant::now(), b.records.len()).unwrap();
            ring.sent(&b);
            got.extend(b.records);
        }
        assert_eq!(got.len(), 301);
        assert_eq!(got[0].message, "link lost: LINK_IO");
        assert!(got.windows(2).all(|w| w[0].time_ms < w[1].time_ms));
    }

    #[test]
    fn drops_are_counted_and_reported_once() {
        let mut ring = Ring::new();
        for i in 0..RING_RECORDS + 10 {
            ring.push(rec(i));
        }
        assert_eq!(ring.len(), RING_RECORDS);
        assert_eq!(ring.dropped(), 10);
        assert_eq!(ring.peek_batch().records[0].time_ms, 10, "oldest dropped first");
        // A record that breaks a bound even after clamping is dropped and counted.
        ring.push(Record { target: "has space".into(), ..rec(0) });
        assert_eq!(ring.dropped(), 11);
        let b = ring.peek_batch();
        assert_eq!(b.dropped, 11);
        ring.sent(&b);
        assert_eq!(ring.dropped(), 0);
        // Shed by the rate gate: counted again.
        let b = ring.peek_batch();
        ring.shed(&b);
        assert_eq!(ring.dropped(), MAX_BATCH_RECORDS as u64);
        // Below the level: neither kept nor counted.
        ring.set_level(Level::Warn);
        let before = (ring.len(), ring.dropped());
        ring.push(rec(1));
        assert_eq!((ring.len(), ring.dropped()), before);
    }

    #[test]
    fn the_byte_bound_drops_too() {
        let mut ring = Ring::new();
        let big = "x".repeat(MAX_MESSAGE);
        for i in 0..RING_BYTES / MAX_MESSAGE + 100 {
            ring.push(Record { message: big.clone(), ..rec(i) });
        }
        assert!(ring.dropped() > 0);
        let b = ring.peek_batch();
        assert!(b.encode().is_ok(), "a batch of the largest records stays within the batch bound");
    }

    #[test]
    fn the_accepting_side_refuses_oversize_records_and_batches() {
        let raw = |b: &Batch| serde_json::to_vec(b).unwrap();
        let long = Batch { records: vec![Record { message: "x".repeat(MAX_MESSAGE + 1), ..rec(0) }], dropped: 0 };
        assert_eq!(Batch::decode(&raw(&long)).unwrap_err().kind(), ErrorKind::LogRecordTooLarge);
        let fields = Batch { records: vec![Record { fields: vec![("k".into(), "v".into()); MAX_FIELDS + 1], ..rec(0) }], dropped: 0 };
        assert_eq!(Batch::decode(&raw(&fields)).unwrap_err().kind(), ErrorKind::LogRecordTooLarge);
        let job = Batch { records: vec![Record { job: Some("../x".into()), ..rec(0) }], dropped: 0 };
        assert_eq!(Batch::decode(&raw(&job)).unwrap_err().kind(), ErrorKind::LogRecordTooLarge);
        let many = Batch { records: vec![rec(0); MAX_BATCH_RECORDS + 1], dropped: 0 };
        assert_eq!(Batch::decode(&raw(&many)).unwrap_err().kind(), ErrorKind::LogBatchTooLarge);
        assert_eq!(Batch::decode(&vec![b' '; MAX_BATCH_BYTES + 1]).unwrap_err().kind(), ErrorKind::LogBatchTooLarge);
        // Forward compatible: unknown fields and enum values decode.
        let newer = br#"{"records":[{"time_ms":1,"level":"notice","source":"gpu","target":"w","message":"m","colour":"red"}],"dropped":0,"x":1}"#;
        let b = Batch::decode(newer).unwrap();
        assert_eq!((b.records[0].level, b.records[0].source), (Level::Unknown, Source::Unknown));
    }

    #[test]
    fn the_rate_gate_refuses_past_the_burst_and_refills() {
        let mut g = RateGate::new(10, 20);
        let t = Instant::now();
        g.admit(t, 20).unwrap();
        assert_eq!(g.admit(t, 1).unwrap_err().kind(), ErrorKind::LogRate);
        g.admit(t + Duration::from_millis(500), 5).unwrap();
        assert!(g.admit(t + Duration::from_millis(500), 1).is_err());
        g.admit(t + Duration::from_secs(100), 20).unwrap();
    }

    #[test]
    fn secrets_never_appear_and_scratch_paths_are_relative() {
        let mut r = Redactor::default();
        let token = "enrol-TOKEN-0123456789abcdef";
        let route = "8f1e2d3c4b5a69788796a5b4c3d2e1f0";
        r.add_secret(token);
        r.add_secret(route);
        r.add_secret("short");
        r.set_scratch_root("/srv/worker/scratch/");
        let args = format!("ffmpeg -nostdin -f matroska -i http://127.0.0.1:4000/s/{route} -f segment /srv/worker/scratch/j1/r0/v%04d.mkv");
        let rec = r.record(Record {
            message: format!("{args} token={token}"),
            fields: vec![("token".into(), token.into()), ("route".into(), route.into())],
            ..rec(0)
        });
        let all = serde_json::to_string(&rec).unwrap();
        assert!(!all.contains(token) && !all.contains(route), "{all}");
        assert!(!all.contains("/srv/worker"), "{all}");
        assert!(all.contains("<scratch>/j1/r0/v%04d.mkv"), "{all}");
        assert!(r.clean("a short word").contains("short"), "secrets under 8 bytes are not registered");
        r.forget_secret(route);
        assert!(r.clean(route).contains(route));
    }

    #[test]
    fn clamping_keeps_char_boundaries() {
        let r = Record { message: "é".repeat(MAX_MESSAGE), ..rec(0) }.clamp();
        assert!(r.message.len() <= MAX_MESSAGE && r.validate().is_ok());
    }
}
