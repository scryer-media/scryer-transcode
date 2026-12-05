//! Worker metrics as the worker sends them (`POST /v1/metrics`, a
//! [`MetricsSnapshot`] as JSON). Names, help, kinds and labels are open: a
//! worker adds a metric without a change on the core, which re-exposes each
//! sample with a `worker` label added. Counters are cumulative since the
//! process started; `boot_id` changes with every start, so the core can tell
//! a restart from a counter going backwards and compute deltas across it.
//! Label values are kept to a few values each (never job ids, paths or
//! titles), as each value is a series wherever the metrics are kept.

use std::collections::BTreeMap;

use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::error::{ErrorKind, LinkError};

/// Largest snapshot JSON accepted.
pub const MAX_METRICS_BODY: usize = 4 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricKind {
    /// Only goes up while `boot_id` stays the same.
    Counter,
    /// Any value at the time of the snapshot.
    Gauge,
    /// Cumulative bucket counts (`le` upper bounds, the last one `+Inf`),
    /// with the sum and count of what was observed.
    Histogram,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bucket {
    /// Upper bound; `None` is `+Inf`.
    pub le: Option<f64>,
    pub count: u64,
}

/// One series: a metric name with one set of label values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub name: String,
    pub kind: MetricKind,
    pub help: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// The counter or gauge value; for a histogram, the sum.
    pub value: f64,
    /// Histogram only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub buckets: Vec<Bucket>,
    /// Histogram only: observations so far.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricsSnapshot {
    /// Changes with every start of the worker process.
    pub boot_id: String,
    /// Counts up with each snapshot of this boot.
    pub seq: u64,
    /// When the snapshot was taken, in milliseconds since the Unix epoch.
    pub taken_ms: u64,
    pub samples: Vec<Sample>,
}

impl MetricsSnapshot {
    pub fn encode(&self) -> Result<Bytes, LinkError> {
        serde_json::to_vec(self).map(Bytes::from).map_err(|e| LinkError::new(ErrorKind::Protocol, e.to_string()))
    }

    pub fn decode(b: &[u8]) -> Result<Self, LinkError> {
        if b.len() > MAX_METRICS_BODY {
            return Err(LinkError::new(ErrorKind::BodyTooLarge, format!("metrics snapshot larger than {MAX_METRICS_BODY} bytes")));
        }
        serde_json::from_slice(b).map_err(|e| LinkError::new(ErrorKind::Protocol, format!("malformed metrics snapshot: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_round_trip_and_unknown_kinds_decode() {
        let s = MetricsSnapshot {
            boot_id: "b1".into(),
            seq: 7,
            taken_ms: 1_700_000_000_000,
            samples: vec![
                Sample {
                    name: "scryer_worker_passes_total".into(),
                    kind: MetricKind::Counter,
                    help: "Passes ended, by how they ended.".into(),
                    labels: BTreeMap::from([("end".into(), "done".into())]),
                    value: 3.0,
                    buckets: vec![],
                    count: None,
                },
                Sample {
                    name: "scryer_worker_heartbeat_seconds".into(),
                    kind: MetricKind::Histogram,
                    help: "Heartbeat round trip.".into(),
                    labels: BTreeMap::new(),
                    value: 0.5,
                    buckets: vec![Bucket { le: Some(0.1), count: 1 }, Bucket { le: None, count: 2 }],
                    count: Some(2),
                },
            ],
        };
        assert_eq!(MetricsSnapshot::decode(&s.encode().unwrap()).unwrap(), s);
        let later = br#"{"boot_id":"b","seq":1,"taken_ms":1,"samples":[{"name":"x","kind":"summary","help":"","value":1}]}"#;
        assert_eq!(MetricsSnapshot::decode(later).unwrap().samples[0].kind, MetricKind::Unknown);
        assert_eq!(MetricsSnapshot::decode(&vec![b' '; MAX_METRICS_BODY + 1]).unwrap_err().kind(), ErrorKind::BodyTooLarge);
    }
}
