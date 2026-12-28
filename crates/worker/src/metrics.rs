//! The worker's metrics: counters, gauges and histograms kept in memory and
//! sent to the core as a [`MetricsSnapshot`] on an interval (see
//! [`crate::client::Link::send_metrics`]). Adding a metric is a call here or
//! at the place it counts; the core needs no change.
//!
//! Counters are cumulative since the process started ([`Registry::boot_id`]).
//! Label values are a few fixed words each (never job ids, paths or titles).
//! Nothing here touches the disk.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use scryer_transcode_link::crypto::{hex, random};
use scryer_transcode_link::metrics::{Bucket, MetricKind, MetricsSnapshot, Sample};

/// Seconds buckets for round trips and short waits.
pub const SECONDS_BUCKETS: &[f64] = &[0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0];

type Labels = Vec<(&'static str, String)>;
/// A series: its name and sorted labels.
type Key = (&'static str, Labels);

#[derive(Clone)]
pub struct Counter(Arc<AtomicU64>);

impl Counter {
    pub fn inc(&self) {
        self.add(1);
    }

    pub fn add(&self, n: u64) {
        self.0.fetch_add(n, Ordering::Relaxed);
    }

    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

#[derive(Clone)]
pub struct Gauge(Arc<AtomicI64>);

impl Gauge {
    pub fn set(&self, v: i64) {
        self.0.store(v, Ordering::Relaxed);
    }

    pub fn add(&self, d: i64) {
        self.0.fetch_add(d, Ordering::Relaxed);
    }

    pub fn get(&self) -> i64 {
        self.0.load(Ordering::Relaxed)
    }
}

struct Hist {
    bounds: &'static [f64],
    /// Under one lock, so a snapshot's sum is of the values it counts.
    seen: Mutex<Seen>,
}

struct Seen {
    /// One per bound, then `+Inf`; not cumulative.
    counts: Vec<u64>,
    sum: f64,
}

#[derive(Clone)]
pub struct Histogram(Arc<Hist>);

impl Histogram {
    pub fn observe(&self, v: f64) {
        let i = self.0.bounds.iter().position(|b| v <= *b).unwrap_or(self.0.bounds.len());
        let mut seen = self.0.seen.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = seen.counts.get_mut(i) {
            *count += 1;
            seen.sum += v;
        }
    }
}

enum Value {
    Counter(Counter),
    Gauge(Gauge),
    Histogram(Histogram),
}

struct Series {
    help: &'static str,
    value: Value,
}

pub struct Registry {
    boot_id: String,
    seq: AtomicU64,
    started: Instant,
    series: Mutex<BTreeMap<Key, Series>>,
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

/// The process's registry.
pub fn global() -> &'static Registry {
    static R: OnceLock<Registry> = OnceLock::new();
    R.get_or_init(Registry::new)
}

fn labels(l: &[(&'static str, &str)]) -> Labels {
    let mut v: Labels = l.iter().map(|(k, v)| (*k, v.to_string())).collect();
    v.sort();
    v
}

impl Registry {
    pub fn new() -> Self {
        Self { boot_id: hex(&random::<16>()), seq: AtomicU64::new(0), started: Instant::now(), series: Mutex::new(BTreeMap::new()) }
    }

    pub fn boot_id(&self) -> &str {
        &self.boot_id
    }

    fn get_or_add(
        &self,
        name: &'static str,
        help: &'static str,
        l: &[(&'static str, &str)],
        make: impl FnOnce() -> Value,
    ) -> (std::sync::MutexGuard<'_, BTreeMap<Key, Series>>, Key) {
        let key = (name, labels(l));
        let mut s = self.series.lock().unwrap_or_else(|e| e.into_inner());
        s.entry(key.clone()).or_insert_with(|| Series { help, value: make() });
        (s, key)
    }

    /// The counter `name` with labels `l`, made at its first use.
    pub fn counter(&self, name: &'static str, help: &'static str, l: &[(&'static str, &str)]) -> Counter {
        let (s, key) = self.get_or_add(name, help, l, || Value::Counter(Counter(Default::default())));
        match &s[&key].value {
            Value::Counter(c) => c.clone(),
            _ => panic!("{name} is not a counter"),
        }
    }

    pub fn gauge(&self, name: &'static str, help: &'static str, l: &[(&'static str, &str)]) -> Gauge {
        let (s, key) = self.get_or_add(name, help, l, || Value::Gauge(Gauge(Default::default())));
        match &s[&key].value {
            Value::Gauge(g) => g.clone(),
            _ => panic!("{name} is not a gauge"),
        }
    }

    pub fn histogram(&self, name: &'static str, help: &'static str, bounds: &'static [f64], l: &[(&'static str, &str)]) -> Histogram {
        let make = || {
            let seen = Mutex::new(Seen { counts: vec![0; bounds.len() + 1], sum: 0.0 });
            Value::Histogram(Histogram(Arc::new(Hist { bounds, seen })))
        };
        let (s, key) = self.get_or_add(name, help, l, make);
        match &s[&key].value {
            Value::Histogram(h) => h.clone(),
            _ => panic!("{name} is not a histogram"),
        }
    }

    /// Every series now, plus the process's own figures.
    pub fn snapshot(&self) -> MetricsSnapshot {
        let mut samples = Vec::new();
        let sample = |name: &str, kind, help: &str, labels: &Labels, value: f64| Sample {
            name: name.to_string(),
            kind,
            help: help.to_string(),
            labels: labels.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(),
            value,
            buckets: Vec::new(),
            count: None,
        };
        for ((name, l), s) in self.series.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            samples.push(match &s.value {
                Value::Counter(c) => sample(name, MetricKind::Counter, s.help, l, c.get() as f64),
                Value::Gauge(g) => sample(name, MetricKind::Gauge, s.help, l, g.get() as f64),
                Value::Histogram(h) => {
                    let seen = h.0.seen.lock().unwrap_or_else(|e| e.into_inner());
                    let mut total = 0;
                    let mut buckets = Vec::with_capacity(seen.counts.len());
                    for (i, count) in seen.counts.iter().enumerate() {
                        total += count;
                        buckets.push(Bucket { le: h.0.bounds.get(i).copied(), count: total });
                    }
                    Sample { buckets, count: Some(total), ..sample(name, MetricKind::Histogram, s.help, l, seen.sum) }
                }
            });
        }
        let none = Labels::new();
        samples.push(sample(
            "scryer_worker_uptime_seconds",
            MetricKind::Gauge,
            "Seconds since the worker process started.",
            &none,
            self.started.elapsed().as_secs_f64(),
        ));
        for (name, help, v) in process_figures() {
            samples.push(sample(name, MetricKind::Gauge, help, &none, v));
        }
        let taken_ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        MetricsSnapshot { boot_id: self.boot_id.clone(), seq: self.seq.fetch_add(1, Ordering::Relaxed) + 1, taken_ms, samples }
    }
}

/// Resident memory and open descriptors, where reading them is cheap.
#[cfg(target_os = "linux")]
fn process_figures() -> Vec<(&'static str, &'static str, f64)> {
    let mut out = Vec::new();
    if let Ok(statm) = std::fs::read_to_string("/proc/self/statm")
        && let Some(pages) = statm.split_whitespace().nth(1).and_then(|p| p.parse::<f64>().ok())
    {
        // SAFETY: sysconf has no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if page > 0 {
            out.push(("scryer_worker_resident_memory_bytes", "Resident memory of the worker process.", pages * page as f64));
        }
    }
    if let Ok(rd) = std::fs::read_dir("/proc/self/fd") {
        out.push(("scryer_worker_open_fds", "Open file descriptors of the worker process.", rd.count() as f64));
    }
    out
}

#[cfg(not(target_os = "linux"))]
fn process_figures() -> Vec<(&'static str, &'static str, f64)> {
    Vec::new()
}

/// The metrics the worker's own modules count, by name.
pub mod m {
    use super::*;

    pub fn source_read_bytes() -> Counter {
        global().counter("scryer_worker_source_read_bytes_total", "Source bytes read from the core.", &[])
    }

    /// `result`: `ok`, `retried` or `failed`.
    pub fn source_reads(result: &'static str) -> Counter {
        global().counter("scryer_worker_source_reads_total", "Source READs, by how they ended.", &[("result", result)])
    }

    /// `from`: `ram`, `scratch` or `miss`.
    pub fn cache_lookups(from: &'static str) -> Counter {
        global().counter("scryer_worker_cache_lookups_total", "Source cache lookups, by where the unit was.", &[("from", from)])
    }

    pub fn cache_spill_writes() -> Counter {
        global().counter("scryer_worker_cache_spill_writes_total", "Source units written to scratch.", &[])
    }

    pub fn cache_evictions() -> Counter {
        global().counter("scryer_worker_cache_evictions_total", "Source units dropped from the cache.", &[])
    }

    pub fn upload_bytes() -> Counter {
        global().counter("scryer_worker_upload_bytes_total", "Output bytes uploaded.", &[])
    }

    pub fn upload_blocks() -> Counter {
        global().counter("scryer_worker_upload_blocks_total", "Output blocks uploaded.", &[])
    }

    pub fn upload_failures() -> Counter {
        global().counter("scryer_worker_upload_failures_total", "Output uploads that failed.", &[])
    }

    pub fn local_log_dropped() -> Counter {
        global().counter("scryer_worker_local_log_dropped_total", "Local log lines dropped because the output was full.", &[])
    }

    pub fn loopback_refused() -> Counter {
        global().counter("scryer_worker_loopback_refused_total", "Loopback connections closed because no pass's ffmpeg owned them.", &[])
    }

    pub fn source_short_answers() -> Counter {
        global().counter("scryer_worker_source_short_answers_total", "Answers to ffmpeg cut short because the source could not be read.", &[])
    }

    pub fn panics() -> Counter {
        global().counter("scryer_worker_panics_total", "Panics in a job's work.", &[])
    }

    /// `reason`: a park reason code.
    pub fn strikes(reason: &'static str) -> Counter {
        global().counter("scryer_worker_strikes_total", "Failures counted against a job, by reason.", &[("reason", reason)])
    }

    pub fn parked_jobs() -> Gauge {
        global().gauge("scryer_worker_parked_jobs", "Jobs parked for the operator.", &[])
    }

    /// `end`: a pass end code.
    pub fn passes(end: &'static str) -> Counter {
        global().counter("scryer_worker_passes_total", "Passes run, by how they ended.", &[("end", end)])
    }

    /// `mode`: `link`, `mapped` or `kept`, where the pass's ffmpeg read its source.
    pub fn pass_sources(mode: &'static str) -> Counter {
        global().counter("scryer_worker_pass_sources_total", "Passes run, by where ffmpeg read the source.", &[("mode", mode)])
    }

    /// `reason`: a mapped source code: why a pass that named a mapped
    /// source read over the link, or why its mapped read failed.
    pub fn mapped_fallbacks(fault: scryer_transcode_link::mapped::MappedFault) -> Counter {
        global().counter("scryer_worker_mapped_fallbacks_total", "Mapped sources not used or failed, by reason.", &[("reason", fault.code())])
    }

    /// `class`: `ok`, `error` (a non-zero exit) or `signal`.
    pub fn ffmpeg_exits(class: &'static str) -> Counter {
        global().counter("scryer_worker_ffmpeg_exits_total", "ffmpeg processes that ended, by how.", &[("class", class)])
    }

    /// `level`: `warn` or `error`.
    pub fn ffmpeg_lines(level: &'static str) -> Counter {
        global().counter("scryer_worker_ffmpeg_lines_total", "ffmpeg warning and error lines forwarded to the core.", &[("level", level)])
    }

    pub fn segments_uploaded() -> Counter {
        global().counter("scryer_worker_segments_uploaded_total", "Video segments the core accepted.", &[])
    }

    pub fn jobs_held() -> Gauge {
        global().gauge("scryer_worker_jobs_held", "Jobs this worker holds.", &[])
    }

    pub fn scratch_used_bytes() -> Gauge {
        global().gauge("scryer_worker_scratch_used_bytes", "Bytes used on the scratch volume.", &[])
    }

    pub fn scratch_free_bytes() -> Gauge {
        global().gauge("scryer_worker_scratch_free_bytes", "Bytes free on the scratch volume.", &[])
    }

    pub fn link_reconnects() -> Counter {
        global().counter("scryer_worker_link_reconnects_total", "Dials to the core after the first.", &[])
    }

    pub fn handshake_failures() -> Counter {
        global().counter("scryer_worker_handshake_failures_total", "Link handshakes that failed.", &[])
    }

    pub fn heartbeat_seconds() -> Histogram {
        global().histogram("scryer_worker_heartbeat_seconds", "Heartbeat round trips.", SECONDS_BUCKETS, &[])
    }

    /// `result`: `sent` or `dropped`.
    pub fn log_records(result: &'static str) -> Counter {
        global().counter("scryer_worker_log_records_total", "Log records sent to the core, or dropped.", &[("result", result)])
    }

    /// `kind`: the push's name.
    pub fn control_pushes(kind: &'static str) -> Counter {
        global().counter("scryer_worker_control_pushes_total", "Pushes from the core, by kind.", &[("kind", kind)])
    }

    /// Requests sent again after their connection failed or the core was busy.
    pub fn resends() -> Counter {
        global().counter("scryer_worker_resends_total", "Requests sent again after a failed connection or a busy core.", &[])
    }

    pub fn metrics_sent() -> Counter {
        global().counter("scryer_worker_metrics_snapshots_sent_total", "Metrics snapshots the core acknowledged.", &[])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_only_go_up_and_snapshots_carry_every_series() {
        let r = Registry::new();
        let c = r.counter("t_events_total", "Events.", &[("kind", "a")]);
        c.inc();
        c.add(4);
        assert_eq!(r.counter("t_events_total", "Events.", &[("kind", "a")]).get(), 5, "same series");
        r.counter("t_events_total", "Events.", &[("kind", "b")]).inc();
        r.gauge("t_level", "Level.", &[]).set(-3);
        let h = r.histogram("t_wait_seconds", "Wait.", &[0.1, 1.0], &[]);
        for v in [0.05, 0.5, 0.5, 9.0] {
            h.observe(v);
        }
        let s1 = r.snapshot();
        assert_eq!(s1.boot_id, r.boot_id());
        let find = |s: &MetricsSnapshot, name: &str, label: Option<&str>| {
            s.samples.iter().find(|x| x.name == name && label.is_none_or(|l| x.labels.get("kind").map(String::as_str) == Some(l))).cloned().unwrap()
        };
        assert_eq!(find(&s1, "t_events_total", Some("a")).value, 5.0);
        assert_eq!(find(&s1, "t_events_total", Some("b")).value, 1.0);
        assert_eq!(find(&s1, "t_level", None).value, -3.0);
        let hs = find(&s1, "t_wait_seconds", None);
        assert_eq!((hs.kind, hs.count, hs.value), (MetricKind::Histogram, Some(4), 10.05));
        assert_eq!(hs.buckets, vec![Bucket { le: Some(0.1), count: 1 }, Bucket { le: Some(1.0), count: 3 }, Bucket { le: None, count: 4 }]);
        assert!(s1.samples.iter().any(|x| x.name == "scryer_worker_uptime_seconds"));
        c.inc();
        let s2 = r.snapshot();
        assert_eq!(s2.seq, s1.seq + 1);
        assert!(find(&s2, "t_events_total", Some("a")).value > find(&s1, "t_events_total", Some("a")).value);
        assert_ne!(Registry::new().boot_id(), r.boot_id(), "each start has its own boot id");
        assert_eq!(MetricsSnapshot::decode(&s2.encode().unwrap()).unwrap(), s2);
    }

    /// Every snapshot taken while values come in has a sum of exactly the
    /// values it counts: each is 1, so the two are the same number.
    #[test]
    fn a_histogram_s_sum_is_of_the_values_its_count_counts() {
        const VALUES: u64 = 100_000;
        let r = Registry::new();
        let h = r.histogram("t_wait_seconds", "Wait.", &[0.1, 1.0], &[]);
        let taken = || {
            let s = r.snapshot().samples.into_iter().find(|x| x.name == "t_wait_seconds").unwrap();
            (s.count.unwrap(), s.value)
        };
        std::thread::scope(|scope| {
            let observing = scope.spawn(|| (0..VALUES).for_each(|_| h.observe(1.0)));
            while !observing.is_finished() {
                let (count, sum) = taken();
                assert_eq!(count as f64, sum);
            }
        });
        assert_eq!(taken(), (VALUES, VALUES as f64));
    }
}
