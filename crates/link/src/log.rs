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
//! same bounds with [`LogIntake`], which keeps one rate gate and one
//! stored-bytes quota per worker id across reconnects; it never trusts the
//! worker for them.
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
        if !crate::text::is_clean(&self.message) || !self.fields.iter().all(|(_, v)| crate::text::is_clean(v)) {
            return Err(LinkError::new(ErrorKind::TextUnprintable, "log record"));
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
    /// Characters that may not appear are replaced first ([`crate::text`]).
    pub fn clamp(mut self) -> Self {
        crate::text::scrub(&mut self.message);
        for (_, v) in &mut self.fields {
            crate::text::scrub(v);
        }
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
    /// The worker's ring sequence of the last record in this batch. Never
    /// sent: [`Ring::sent`] and [`Ring::shed`] remove only records up to
    /// it, so records evicted while the batch was in flight are not
    /// confused with newer ones.
    #[serde(skip)]
    pub upto: Option<u64>,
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

/// Most bytes of a worker's records the core keeps at once
/// ([`LogIntake`]); past it a batch is refused with `LINK_LOG_QUOTA` until
/// the core prunes and calls [`LogIntake::released`].
pub const STORED_BYTES_PER_WORKER: u64 = 64 << 20;

/// A record as the core received it. `received_ms` is the core's clock and
/// is what records are ordered and kept by; `record.time_ms` and
/// `record.source` are the worker's claims and are shown as such.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Received {
    pub received_ms: u64,
    pub record: Record,
}

/// What [`LogIntake::accept`] admitted from one batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admitted {
    pub records: Vec<Received>,
    /// The worker's claim of records it dropped.
    pub dropped: u64,
    /// Bytes charged to the worker's stored quota; pass them back to
    /// [`LogIntake::released`] when these records are pruned.
    pub bytes: u64,
}

#[derive(Debug, Default)]
struct Budget {
    gate: RateGate,
    stored: u64,
}

/// The accepting side of `POST /v1/log`: one rate gate and one stored-bytes
/// quota per worker id, kept across that worker's reconnects. A worker
/// cannot reset its budget by dropping and redialling the connection.
#[derive(Debug)]
pub struct LogIntake {
    budgets: std::sync::Mutex<std::collections::HashMap<String, Budget>>,
    stored_cap: u64,
}

impl Default for LogIntake {
    fn default() -> Self {
        Self::new(STORED_BYTES_PER_WORKER)
    }
}

impl LogIntake {
    pub fn new(stored_cap: u64) -> Self {
        Self { budgets: Default::default(), stored_cap }
    }

    /// Decode `body` from the authenticated `worker_id` and admit it whole
    /// or refuse it whole: `LINK_LOG_*` bounds, `LINK_LOG_RATE`, or
    /// `LINK_LOG_QUOTA` when keeping it would pass the worker's stored
    /// bytes. `received_ms` is the core's clock now.
    pub fn accept(&self, worker_id: &str, body: &[u8], now: std::time::Instant, received_ms: u64) -> Result<Admitted, LinkError> {
        let batch = Batch::decode(body)?;
        let bytes: u64 = batch.records.iter().map(|r| r.weight() as u64).sum();
        let mut all = self.budgets.lock().unwrap_or_else(|e| e.into_inner());
        let b = all.entry(worker_id.to_string()).or_default();
        if b.stored.saturating_add(bytes) > self.stored_cap {
            return Err(LinkError::new(ErrorKind::LogQuota, format!("{} bytes stored", b.stored)));
        }
        b.gate.admit(now, batch.records.len())?;
        b.stored += bytes;
        Ok(Admitted { records: batch.records.into_iter().map(|record| Received { received_ms, record }).collect(), dropped: batch.dropped, bytes })
    }

    /// The core pruned `bytes` of the worker's stored records.
    pub fn released(&self, worker_id: &str, bytes: u64) {
        if let Some(b) = self.budgets.lock().unwrap_or_else(|e| e.into_inner()).get_mut(worker_id) {
            b.stored = b.stored.saturating_sub(bytes);
        }
    }

    /// Bytes stored for the worker.
    pub fn stored(&self, worker_id: &str) -> u64 {
        self.budgets.lock().unwrap_or_else(|e| e.into_inner()).get(worker_id).map_or(0, |b| b.stored)
    }

    /// The worker was revoked or removed, and its records with it.
    pub fn forget(&self, worker_id: &str) {
        self.budgets.lock().unwrap_or_else(|e| e.into_inner()).remove(worker_id);
    }
}

/// The worker's bounded buffer of records not yet accepted by the core.
#[derive(Debug, Default)]
pub struct Ring {
    /// Each record with its sequence number, which counts up from 0.
    records: VecDeque<(u64, Record)>,
    next: u64,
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
        self.records.push_back((self.next, r));
        self.next += 1;
        while self.records.len() > RING_RECORDS || self.bytes > RING_BYTES {
            let (_, old) = self.records.pop_front().expect("over a bound means not empty");
            self.bytes -= old.weight();
            self.dropped += 1;
        }
    }

    /// Remove the records up to and including `upto`; how many went.
    fn remove_upto(&mut self, upto: Option<u64>) -> u64 {
        let Some(upto) = upto else { return 0 };
        let mut n = 0;
        while self.records.front().is_some_and(|(s, _)| *s <= upto) {
            let (_, r) = self.records.pop_front().expect("checked");
            self.bytes -= r.weight();
            n += 1;
        }
        n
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
        let mut upto = None;
        let mut size = 64;
        for (seq, r) in self.records.iter().take(MAX_BATCH_RECORDS) {
            // JSON can grow a string up to six-fold (\u escapes).
            let worst = 6 * r.weight();
            if size + worst > MAX_BATCH_BYTES && !records.is_empty() {
                break;
            }
            size += worst;
            records.push(r.clone());
            upto = Some(*seq);
        }
        Batch { records, dropped: self.dropped, upto }
    }

    /// The core accepted `batch`: forget its records that are still here
    /// (some may have been evicted, and counted, while it was in flight)
    /// and the drops it reported.
    pub fn sent(&mut self, batch: &Batch) {
        self.remove_upto(batch.upto);
        self.dropped -= batch.dropped.min(self.dropped);
    }

    /// The core refused `batch` for a bound: drop its records that are
    /// still here and count them.
    pub fn shed(&mut self, batch: &Batch) {
        let n = self.remove_upto(batch.upto);
        self.dropped += n;
    }
}

/// Text cleaning at the source. Every record the worker builds goes
/// through [`Redactor::clean`].
#[derive(Clone, Default)]
pub struct Redactor {
    /// Each secret once, with how many registrations hold it; longest
    /// first, so a secret containing another is replaced whole. Zeroed when
    /// forgotten and when dropped.
    secrets: Vec<(zeroize::Zeroizing<String>, usize)>,
    /// Spellings of the scratch folder, longest first.
    scratch_roots: Vec<String>,
}

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Redactor").field("secrets", &self.secrets.len()).field("scratch_roots", &self.scratch_roots).finish()
    }
}

/// Shortest text [`Redactor::add_secret`] takes as a secret: shorter is too
/// likely to match ordinary text and too short to be a secret worth the
/// name.
pub const MIN_SECRET: usize = 8;

/// What a secret becomes.
pub const REDACTED: &str = "[redacted]";

impl Redactor {
    /// Text that must never appear in a record (shorter than
    /// [`MIN_SECRET`] is refused). Each call is one registration: the same
    /// text registered twice, for two reasons, stays until it is forgotten
    /// twice.
    pub fn add_secret(&mut self, s: &str) {
        if s.len() < MIN_SECRET {
            return;
        }
        match self.secrets.iter_mut().find(|(x, _)| x.as_str() == s) {
            Some((_, held)) => *held += 1,
            None => {
                self.secrets.push((zeroize::Zeroizing::new(s.to_string()), 1));
                self.secrets.sort_by_key(|(s, _)| std::cmp::Reverse(s.len()));
            }
        }
    }

    /// Ends one registration of `s`; the text is redacted until the last
    /// one ends, then zeroed.
    pub fn forget_secret(&mut self, s: &str) {
        let Some(i) = self.secrets.iter().position(|(x, _)| x.as_str() == s) else { return };
        match self.secrets.get_mut(i) {
            Some((_, held)) if *held > 1 => *held -= 1,
            _ => drop(self.secrets.remove(i)),
        }
    }

    /// The scratch folder's absolute path, shown as `<scratch>`.
    pub fn set_scratch_root(&mut self, root: &str) {
        self.scratch_roots.clear();
        self.add_scratch_root(root);
    }

    /// Another spelling of the scratch folder, such as its canonical path.
    pub fn add_scratch_root(&mut self, root: &str) {
        let r = root.trim_end_matches(['/', '\\']);
        if !r.is_empty() && !self.scratch_roots.iter().any(|x| x == r) {
            self.scratch_roots.push(r.to_string());
            self.scratch_roots.sort_by_key(|s| std::cmp::Reverse(s.len()));
        }
    }

    pub fn clean(&self, text: &str) -> String {
        let mut out = text.to_string();
        for (s, _) in &self.secrets {
            if out.contains(s.as_str()) {
                out = out.replace(s.as_str(), REDACTED);
            }
        }
        for root in &self.scratch_roots {
            if out.contains(root.as_str()) {
                out = out.replace(root.as_str(), "<scratch>");
            }
        }
        out
    }

    /// A record with its message, job id and field values cleaned.
    pub fn record(&self, mut r: Record) -> Record {
        r.message = self.clean(&r.message);
        crate::text::scrub(&mut r.message);
        if let Some(j) = &mut r.job {
            *j = self.clean(j);
            crate::text::scrub(j);
        }
        for (_, v) in &mut r.fields {
            *v = self.clean(v);
            crate::text::scrub(v);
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
            let peeked = ring.peek_batch();
            let b = Batch::decode(&peeked.encode().unwrap()).unwrap();
            core.admit(Instant::now(), b.records.len()).unwrap();
            ring.sent(&peeked);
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
        let long = Batch { records: vec![Record { message: "x".repeat(MAX_MESSAGE + 1), ..rec(0) }], dropped: 0, upto: None };
        assert_eq!(Batch::decode(&raw(&long)).unwrap_err().kind(), ErrorKind::LogRecordTooLarge);
        let fields = Batch { records: vec![Record { fields: vec![("k".into(), "v".into()); MAX_FIELDS + 1], ..rec(0) }], dropped: 0, upto: None };
        assert_eq!(Batch::decode(&raw(&fields)).unwrap_err().kind(), ErrorKind::LogRecordTooLarge);
        let job = Batch { records: vec![Record { job: Some("../x".into()), ..rec(0) }], dropped: 0, upto: None };
        assert_eq!(Batch::decode(&raw(&job)).unwrap_err().kind(), ErrorKind::LogRecordTooLarge);
        let many = Batch { records: vec![rec(0); MAX_BATCH_RECORDS + 1], dropped: 0, upto: None };
        assert_eq!(Batch::decode(&raw(&many)).unwrap_err().kind(), ErrorKind::LogBatchTooLarge);
        assert_eq!(Batch::decode(&vec![b' '; MAX_BATCH_BYTES + 1]).unwrap_err().kind(), ErrorKind::LogBatchTooLarge);
        // Forward compatible: unknown fields and enum values decode.
        let newer = br#"{"records":[{"time_ms":1,"level":"notice","source":"gpu","target":"w","message":"m","colour":"red"}],"dropped":0,"x":1}"#;
        let b = Batch::decode(newer).unwrap();
        assert_eq!((b.records[0].level, b.records[0].source), (Level::Unknown, Source::Unknown));
    }

    /// Records evicted while a batch was in flight are counted once, and
    /// accepting the batch removes only records it carried.
    #[test]
    fn evictions_during_a_post_do_not_eat_newer_records() {
        let mut ring = Ring::new();
        for i in 0..RING_RECORDS {
            ring.push(rec(i));
        }
        let batch = ring.peek_batch();
        assert_eq!(batch.upto, Some(MAX_BATCH_RECORDS as u64 - 1));
        // While the post is in flight, new records evict the oldest 10,
        // which are in the batch.
        for i in RING_RECORDS..RING_RECORDS + 10 {
            ring.push(rec(i));
        }
        assert_eq!(ring.dropped(), 10);
        ring.sent(&batch);
        assert_eq!(ring.len(), RING_RECORDS + 10 - MAX_BATCH_RECORDS, "only the batch's records still here went");
        assert_eq!(ring.peek_batch().records[0].time_ms, MAX_BATCH_RECORDS as u64);
        assert_eq!(ring.dropped(), 10, "the evictions after the peek are still reported");
        // A shed counts only what it removed.
        let mut ring = Ring::new();
        for i in 0..20 {
            ring.push(rec(i));
        }
        let batch = ring.peek_batch();
        for i in 20..RING_RECORDS + 5 {
            ring.push(rec(i));
        }
        assert_eq!(ring.dropped(), 5);
        ring.shed(&batch);
        assert_eq!(ring.dropped(), 5 + 15);
        assert_eq!(ring.peek_batch().records[0].time_ms, 20);
    }

    /// The core's budget belongs to the worker id, not the connection, and
    /// stored bytes are capped until the core prunes.
    #[test]
    fn the_intake_budget_survives_reconnects_and_caps_stored_bytes() {
        let body = |n: usize| Batch { records: (0..n).map(rec).collect(), dropped: 0, upto: None }.encode().unwrap();
        let t = Instant::now();
        let intake = LogIntake::default();
        let mut n = 0;
        while intake.accept("w1", &body(MAX_BATCH_RECORDS), t, 1).is_ok() {
            n += MAX_BATCH_RECORDS;
        }
        assert!(n <= RATE_BURST as usize);
        // A new connection of the same worker gets no fresh burst.
        assert_eq!(intake.accept("w1", &body(1), t, 2).unwrap_err().kind(), ErrorKind::LogRate);
        assert!(intake.accept("w2", &body(1), t, 2).is_ok(), "another worker has its own budget");

        let small = LogIntake::new(1000);
        let a = small.accept("w1", &body(5), t, 7).unwrap();
        assert_eq!(a.records[0].received_ms, 7);
        assert!(a.bytes > 0 && small.stored("w1") == a.bytes);
        let refused = (0..20).find_map(|_| small.accept("w1", &body(5), t, 8).err()).expect("the cap is reached");
        assert_eq!(refused.kind(), ErrorKind::LogQuota);
        small.released("w1", small.stored("w1"));
        assert!(small.accept("w1", &body(5), t, 9).is_ok());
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
    fn a_secret_registered_twice_stays_until_forgotten_twice() {
        let mut r = Redactor::default();
        let token = "enrolment-fixture-token";
        r.add_secret(token);
        // The same text registered again for another reason, then dropped
        // for that reason: the first registration still holds it.
        r.add_secret(token);
        r.forget_secret(token);
        assert_eq!(r.clean(&format!("a {token} b")), format!("a {REDACTED} b"));
        r.forget_secret(token);
        assert_eq!(r.clean(&format!("a {token} b")), format!("a {token} b"));
        // Forgetting what is not held changes nothing.
        r.forget_secret(token);
        r.add_secret(token);
        assert_eq!(r.clean(token), REDACTED);
        assert!(!format!("{r:?}").contains(token), "Debug shows no secret");
    }

    /// A secret inside a longer one is replaced with it whole, whichever
    /// was registered first.
    #[test]
    fn longer_secrets_win_whatever_the_order_they_came_in() {
        let (short, long) = ("route-0123456789", "route-0123456789-and-more");
        for order in [[short, long], [long, short]] {
            let mut r = Redactor::default();
            for s in order {
                r.add_secret(s);
            }
            assert_eq!(r.clean(&format!("a {long} b {short} c")), format!("a {REDACTED} b {REDACTED} c"));
            r.forget_secret(long);
            assert_eq!(r.clean(long), format!("{REDACTED}-and-more"));
        }
    }

    /// A job id cannot carry a line break, a control character or a secret.
    #[test]
    fn job_ids_are_cleaned() {
        let long = "route-0123456789-and-more";
        let mut r = Redactor::default();
        r.add_secret(long);
        let rec = r.record(Record { job: Some(format!("job-1\n1700000000000 Error worker: forged\x1b[2J {long}")), ..rec(0) });
        let job = rec.job.unwrap();
        assert!(crate::text::is_clean(&job) && !job.contains('\n') && !job.contains(long), "{job:?}");
    }

    #[test]
    fn clamping_keeps_char_boundaries() {
        let r = Record { message: "é".repeat(MAX_MESSAGE), ..rec(0) }.clamp();
        assert!(r.message.len() <= MAX_MESSAGE && r.validate().is_ok());
    }
    /// A forged line is refused on arrival; the sender's clamp replaces it.
    #[test]
    fn control_characters_are_refused_on_arrival_and_scrubbed_at_the_source() {
        let forged = Record { message: "ok\n1700000000000 Error worker::link: forged".into(), fields: vec![("k".into(), "\x1b[2J".into())], ..rec(0) };
        let raw = serde_json::to_vec(&Batch { records: vec![forged.clone()], dropped: 0, upto: None }).unwrap();
        assert_eq!(Batch::decode(&raw).unwrap_err().kind(), ErrorKind::TextUnprintable);
        let c = forged.clamp();
        assert!(c.validate().is_ok() && !c.message.contains('\n'));
        let mut ring = Ring::default();
        ring.push(Record { message: "\u{202E}".repeat(MAX_MESSAGE), ..rec(1) });
        assert!(ring.peek_batch().records.iter().all(|r| r.validate().is_ok()));
    }
}
