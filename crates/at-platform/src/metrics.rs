//! Minimal Prometheus-compatible metrics: counters, gauges and histograms backed by atomics,
//! rendered in the text exposition format by [`Metrics::render`].
//!
//! Metric families are created lazily on first use; [`Metrics::describe`] attaches `# HELP` text.
//! Labels must be low-cardinality (verdicts, stage names, severities) - never ids.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

/// Histogram upper bounds in seconds (a `+Inf` bucket is implied).
pub const LATENCY_BUCKETS: [f64; 12] = [
    0.001, 0.01, 0.05, 0.1, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 300.0,
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Counter,
    Gauge,
    Histogram,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Counter => "counter",
            Kind::Gauge => "gauge",
            Kind::Histogram => "histogram",
        }
    }
}

#[derive(Default)]
struct Cell {
    /// Counter value, or histogram observation count.
    count: AtomicU64,
    /// Gauge value / histogram sum, as `f64` bits.
    bits: AtomicU64,
    /// Non-cumulative histogram bucket counts (one extra slot for `+Inf`).
    buckets: Vec<AtomicU64>,
}

impl Cell {
    fn histogram() -> Self {
        Cell {
            buckets: (0..=LATENCY_BUCKETS.len())
                .map(|_| AtomicU64::new(0))
                .collect(),
            ..Cell::default()
        }
    }

    fn add_f64(&self, v: f64) {
        let mut cur = self.bits.load(Ordering::Relaxed);
        loop {
            let next = (f64::from_bits(cur) + v).to_bits();
            match self
                .bits
                .compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }
}

struct Family {
    kind: Kind,
    help: String,
    series: BTreeMap<String, Arc<Cell>>,
}

/// Thread-safe metric registry.
#[derive(Default)]
pub struct Metrics {
    families: RwLock<BTreeMap<String, Family>>,
}

impl std::fmt::Debug for Metrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Metrics").finish_non_exhaustive()
    }
}

fn escape(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn label_key(labels: &[(&str, &str)]) -> String {
    let mut sorted: Vec<&(&str, &str)> = labels.iter().collect();
    sorted.sort();
    sorted
        .iter()
        .map(|(k, v)| format!("{k}=\"{}\"", escape(v)))
        .collect::<Vec<_>>()
        .join(",")
}

fn fmt_f64(v: f64) -> String {
    if v.is_nan() {
        "NaN".into()
    } else if v.is_infinite() {
        if v > 0.0 {
            "+Inf".into()
        } else {
            "-Inf".into()
        }
    } else {
        format!("{v}")
    }
}

impl Metrics {
    /// Empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the `# HELP` text of a metric family (creates nothing until the metric is used).
    pub fn describe(&self, name: &str, help: &str) {
        if let Ok(mut g) = self.families.write() {
            // A described family with no series adopts the kind of its first use (see `cell`).
            if let Some(f) = g.get_mut(name) {
                f.help = help.to_string();
            } else {
                g.insert(
                    name.to_string(),
                    Family {
                        kind: Kind::Counter,
                        help: help.to_string(),
                        series: BTreeMap::new(),
                    },
                );
            }
        }
    }

    fn cell(&self, name: &str, kind: Kind, labels: &[(&str, &str)]) -> Option<Arc<Cell>> {
        let key = label_key(labels);
        if let Ok(g) = self.families.read() {
            if let Some(f) = g.get(name) {
                if let Some(c) = f.series.get(&key) {
                    return (f.kind == kind).then(|| c.clone());
                }
            }
        }
        let mut g = self.families.write().ok()?;
        let fam = g.entry(name.to_string()).or_insert_with(|| Family {
            kind,
            help: name.to_string(),
            series: BTreeMap::new(),
        });
        if fam.series.is_empty() {
            fam.kind = kind; // a described-but-unused family adopts the kind of its first use
        }
        if fam.kind != kind {
            tracing::warn!(
                metric = name,
                "metric used with conflicting kinds; ignoring"
            );
            return None;
        }
        let cell = fam.series.entry(key).or_insert_with(|| {
            Arc::new(if kind == Kind::Histogram {
                Cell::histogram()
            } else {
                Cell::default()
            })
        });
        Some(cell.clone())
    }

    /// Increment a counter by one.
    pub fn inc(&self, name: &str, labels: &[(&str, &str)]) {
        self.add(name, labels, 1);
    }

    /// Increment a counter by `n`.
    pub fn add(&self, name: &str, labels: &[(&str, &str)], n: u64) {
        if let Some(c) = self.cell(name, Kind::Counter, labels) {
            c.count.fetch_add(n, Ordering::Relaxed);
        }
    }

    /// Set a gauge.
    pub fn set_gauge(&self, name: &str, labels: &[(&str, &str)], v: f64) {
        if let Some(c) = self.cell(name, Kind::Gauge, labels) {
            c.bits.store(v.to_bits(), Ordering::Relaxed);
        }
    }

    /// Record a histogram observation (seconds).
    pub fn observe(&self, name: &str, labels: &[(&str, &str)], v: f64) {
        if let Some(c) = self.cell(name, Kind::Histogram, labels) {
            let idx = LATENCY_BUCKETS
                .iter()
                .position(|b| v <= *b)
                .unwrap_or(LATENCY_BUCKETS.len());
            if let Some(b) = c.buckets.get(idx) {
                b.fetch_add(1, Ordering::Relaxed);
            }
            c.count.fetch_add(1, Ordering::Relaxed);
            c.add_f64(v);
        }
    }

    /// Current counter value (0 if absent). Mainly for tests and the health endpoint.
    pub fn counter_value(&self, name: &str, labels: &[(&str, &str)]) -> u64 {
        let key = label_key(labels);
        self.families
            .read()
            .ok()
            .and_then(|g| {
                g.get(name)
                    .filter(|f| f.kind == Kind::Counter)
                    .and_then(|f| f.series.get(&key).map(|c| c.count.load(Ordering::Relaxed)))
            })
            .unwrap_or(0)
    }

    /// Current gauge value, if set.
    pub fn gauge_value(&self, name: &str, labels: &[(&str, &str)]) -> Option<f64> {
        let key = label_key(labels);
        self.families.read().ok().and_then(|g| {
            g.get(name).filter(|f| f.kind == Kind::Gauge).and_then(|f| {
                f.series
                    .get(&key)
                    .map(|c| f64::from_bits(c.bits.load(Ordering::Relaxed)))
            })
        })
    }

    /// Prometheus text exposition (version 0.0.4). Families without samples are omitted.
    pub fn render(&self) -> String {
        let mut out = String::new();
        let Ok(g) = self.families.read() else {
            return out;
        };
        for (name, fam) in g.iter().filter(|(_, f)| !f.series.is_empty()) {
            let _ = writeln!(
                out,
                "# HELP {name} {}",
                fam.help.replace('\\', "\\\\").replace('\n', "\\n")
            );
            let _ = writeln!(out, "# TYPE {name} {}", fam.kind.as_str());
            for (labels, cell) in &fam.series {
                let braces = |extra: &str| match (labels.is_empty(), extra.is_empty()) {
                    (true, true) => String::new(),
                    (true, false) => format!("{{{extra}}}"),
                    (false, true) => format!("{{{labels}}}"),
                    (false, false) => format!("{{{labels},{extra}}}"),
                };
                match fam.kind {
                    Kind::Counter => {
                        let _ = writeln!(
                            out,
                            "{name}{} {}",
                            braces(""),
                            cell.count.load(Ordering::Relaxed)
                        );
                    }
                    Kind::Gauge => {
                        let _ = writeln!(
                            out,
                            "{name}{} {}",
                            braces(""),
                            fmt_f64(f64::from_bits(cell.bits.load(Ordering::Relaxed)))
                        );
                    }
                    Kind::Histogram => {
                        let mut cumulative = 0u64;
                        for (i, b) in cell.buckets.iter().enumerate() {
                            cumulative += b.load(Ordering::Relaxed);
                            let le = LATENCY_BUCKETS
                                .get(i)
                                .map(|v| fmt_f64(*v))
                                .unwrap_or_else(|| "+Inf".into());
                            let _ = writeln!(
                                out,
                                "{name}_bucket{} {cumulative}",
                                braces(&format!("le=\"{le}\""))
                            );
                        }
                        let _ = writeln!(
                            out,
                            "{name}_sum{} {}",
                            braces(""),
                            fmt_f64(f64::from_bits(cell.bits.load(Ordering::Relaxed)))
                        );
                        let _ = writeln!(
                            out,
                            "{name}_count{} {}",
                            braces(""),
                            cell.count.load(Ordering::Relaxed)
                        );
                    }
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_gauges_render_in_text_format() {
        let m = Metrics::new();
        m.describe("at_items_total", "Raw items received.");
        m.inc("at_items_total", &[]);
        m.add("at_decisions_total", &[("verdict", "approved")], 2);
        m.inc("at_decisions_total", &[("verdict", "rejected")]);
        m.set_gauge("at_equity", &[], 1_550_000.5);
        let text = m.render();
        assert!(text.contains("# HELP at_items_total Raw items received.\n# TYPE at_items_total counter\nat_items_total 1\n"));
        assert!(text.contains("at_decisions_total{verdict=\"approved\"} 2\n"));
        assert!(text.contains("at_decisions_total{verdict=\"rejected\"} 1\n"));
        assert!(text.contains("# TYPE at_equity gauge\nat_equity 1550000.5\n"));
        assert_eq!(
            m.counter_value("at_decisions_total", &[("verdict", "approved")]),
            2
        );
        assert_eq!(m.gauge_value("at_equity", &[]), Some(1_550_000.5));
    }

    #[test]
    fn histogram_buckets_are_cumulative() {
        let m = Metrics::new();
        m.observe("at_lat", &[("stage", "signal")], 0.005);
        m.observe("at_lat", &[("stage", "signal")], 0.2);
        m.observe("at_lat", &[("stage", "signal")], 1000.0);
        let t = m.render();
        assert!(t.contains("at_lat_bucket{stage=\"signal\",le=\"0.001\"} 0\n"));
        assert!(t.contains("at_lat_bucket{stage=\"signal\",le=\"0.01\"} 1\n"));
        assert!(t.contains("at_lat_bucket{stage=\"signal\",le=\"0.5\"} 2\n"));
        assert!(t.contains("at_lat_bucket{stage=\"signal\",le=\"+Inf\"} 3\n"));
        assert!(t.contains("at_lat_count{stage=\"signal\"} 3\n"));
        assert!(t.contains("at_lat_sum{stage=\"signal\"} 1000.205\n"));
    }

    #[test]
    fn labels_are_escaped_and_sorted() {
        let m = Metrics::new();
        m.inc("x_total", &[("b", "q\"uote"), ("a", "line\nbreak")]);
        assert!(m
            .render()
            .contains("x_total{a=\"line\\nbreak\",b=\"q\\\"uote\"} 1\n"));
    }

    #[test]
    fn kind_conflicts_are_ignored_and_described_but_unused_is_omitted() {
        let m = Metrics::new();
        m.describe("unused", "never used");
        m.inc("c", &[]);
        m.set_gauge("c", &[], 5.0);
        let t = m.render();
        assert!(!t.contains("unused"));
        assert!(t.contains("c 1\n"));
        assert_eq!(m.gauge_value("c", &[]), None);
    }

    #[test]
    fn concurrent_increments_are_not_lost() {
        let m = Arc::new(Metrics::new());
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let m = m.clone();
                std::thread::spawn(move || {
                    for _ in 0..1000 {
                        m.inc("n", &[]);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(m.counter_value("n", &[]), 4000);
    }
}
