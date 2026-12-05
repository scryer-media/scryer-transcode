//! Parked jobs: a job the worker could not get through by retrying is set
//! aside for the operator. The worker stops working on it, keeps its scratch
//! and reports it to the core (`POST /v1/park/<job>`, [`ParkReport`] as
//! JSON). The core decides what to do next; the worker takes other jobs.

use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::error::{ErrorKind, LinkError};

/// Why a job was parked. A released code is never renamed or reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ParkReason {
    /// The worker panicked on the job's pass several times in a row.
    #[serde(rename = "WORKER_PANIC_LOOP")]
    PanicLoop,
    /// The worker process stopped during the job's pass several times in a
    /// row (a restart found the pass still marked as under way).
    #[serde(rename = "WORKER_CRASH_LOOP")]
    CrashLoop,
    #[serde(other)]
    Unknown,
}

impl ParkReason {
    /// The stable code.
    pub fn code(self) -> &'static str {
        match self {
            Self::PanicLoop => "WORKER_PANIC_LOOP",
            Self::CrashLoop => "WORKER_CRASH_LOOP",
            Self::Unknown => "UNKNOWN",
        }
    }
}

/// Longest error text a report carries, in bytes; longer text is cut at a
/// character boundary.
pub const MAX_PARK_ERROR: usize = 16 * 1024;
/// Largest report JSON accepted.
pub const MAX_PARK_REPORT: usize = 64 * 1024;

/// One parked job, as the worker reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParkReport {
    pub job: String,
    /// The run whose passes failed.
    pub run: u32,
    pub reason: ParkReason,
    /// Failures in a row that parked it.
    pub strikes: u32,
    /// The last failure, for the operator.
    pub error: String,
    /// When it was parked, in milliseconds since the Unix epoch.
    pub at_ms: u64,
}

impl ParkReport {
    pub fn new(job: &str, run: u32, reason: ParkReason, strikes: u32, error: &str, at_ms: u64) -> Self {
        Self { job: job.to_string(), run, reason, strikes, error: cut(error, MAX_PARK_ERROR).to_string(), at_ms }
    }

    pub fn encode(&self) -> Result<Bytes, LinkError> {
        serde_json::to_vec(self).map(Bytes::from).map_err(|e| LinkError::new(ErrorKind::Protocol, e.to_string()))
    }

    pub fn decode(b: &[u8]) -> Result<Self, LinkError> {
        if b.len() > MAX_PARK_REPORT {
            return Err(LinkError::new(ErrorKind::BodyTooLarge, format!("park report larger than {MAX_PARK_REPORT} bytes")));
        }
        serde_json::from_slice(b).map_err(|e| LinkError::new(ErrorKind::Protocol, format!("malformed park report: {e}")))
    }
}

/// `s` cut to at most `max` bytes, at a character boundary.
pub fn cut(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_round_trip_and_reasons_travel_as_codes() {
        for reason in [ParkReason::PanicLoop, ParkReason::CrashLoop] {
            let r = ParkReport::new("job_1", 3, reason, 3, "index out of bounds", 1_700_000_000_000);
            let b = r.encode().unwrap();
            assert!(String::from_utf8_lossy(&b).contains(reason.code()));
            assert_eq!(ParkReport::decode(&b).unwrap(), r);
        }
        let later = br#"{"job":"j","run":1,"reason":"WORKER_SOMETHING_NEW","strikes":3,"error":"","at_ms":1}"#;
        assert_eq!(ParkReport::decode(later).unwrap().reason, ParkReason::Unknown);
        assert!(ParkReport::decode(b"{").is_err());
        assert_eq!(ParkReport::decode(&vec![b' '; MAX_PARK_REPORT + 1]).unwrap_err().kind(), ErrorKind::BodyTooLarge);
    }

    #[test]
    fn long_error_text_is_cut_at_a_character_boundary() {
        let long = "é".repeat(MAX_PARK_ERROR);
        let r = ParkReport::new("j", 0, ParkReason::PanicLoop, 3, &long, 0);
        assert!(r.error.len() <= MAX_PARK_ERROR && r.error.len() >= MAX_PARK_ERROR - 1);
        assert!(r.error.chars().all(|c| c == 'é'));
        assert!(ParkReport::decode(&r.encode().unwrap()).is_ok(), "a cut report still fits");
    }
}
