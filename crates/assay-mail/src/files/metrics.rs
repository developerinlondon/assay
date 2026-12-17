//! Process-local counters and gauges for the files tier (§13.4), rendered
//! in the Prometheus text format by [`Metrics::render`].

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

#[derive(Default)]
pub struct Metrics {
    pub open_uploads: AtomicI64,
    pub verify_failures_total: AtomicU64,
    pub verify_stuck: AtomicI64,
    pub outbox_depth: AtomicI64,
    pub orphan_objects_total: AtomicU64,
    pub usage_drift_total: AtomicU64,
    pub egress_bytes: AtomicU64,
    pub stored_bytes: AtomicI64,
    pub store_conformant: AtomicI64,
    pub sweep_breaker_open: AtomicI64,
    s3_errors: Mutex<BTreeMap<String, u64>>,
}

const MAX_ERROR_CODES: usize = 64;

impl Metrics {
    pub fn s3_error(&self, code: &str) {
        let mut map = self.s3_errors.lock().unwrap_or_else(|e| e.into_inner());
        let code: String = code
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            .take(48)
            .collect();
        if map.len() < MAX_ERROR_CODES || map.contains_key(&code) {
            *map.entry(code).or_default() += 1;
        }
    }

    pub fn s3_errors(&self, code: &str) -> u64 {
        let map = self.s3_errors.lock().unwrap_or_else(|e| e.into_inner());
        map.get(code).copied().unwrap_or(0)
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        let mut line = |name: &str, kind: &str, value: String| {
            out.push_str(&format!("# TYPE {name} {kind}\n{name} {value}\n"));
        };
        let g = |a: &AtomicI64| a.load(Ordering::Relaxed).to_string();
        let c = |a: &AtomicU64| a.load(Ordering::Relaxed).to_string();
        line("files_open_uploads", "gauge", g(&self.open_uploads));
        line(
            "files_verify_failures_total",
            "counter",
            c(&self.verify_failures_total),
        );
        line("files_verify_stuck", "gauge", g(&self.verify_stuck));
        line("files_outbox_depth", "gauge", g(&self.outbox_depth));
        line(
            "files_orphan_objects_total",
            "counter",
            c(&self.orphan_objects_total),
        );
        line(
            "files_usage_drift_total",
            "counter",
            c(&self.usage_drift_total),
        );
        line("files_egress_bytes", "counter", c(&self.egress_bytes));
        line("files_stored_bytes", "gauge", g(&self.stored_bytes));
        line("files_store_conformant", "gauge", g(&self.store_conformant));
        line(
            "files_sweep_breaker_open",
            "gauge",
            g(&self.sweep_breaker_open),
        );
        out.push_str("# TYPE files_s3_errors_total counter\n");
        let map = self.s3_errors.lock().unwrap_or_else(|e| e.into_inner());
        for (code, n) in map.iter() {
            out.push_str(&format!("files_s3_errors_total{{code=\"{code}\"}} {n}\n"));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_lists_every_metric_and_sanitizes_codes() {
        let m = Metrics::default();
        m.s3_error("SlowDown");
        m.s3_error("bad\"code}\n");
        let text = m.render();
        for name in [
            "files_open_uploads",
            "files_verify_stuck",
            "files_store_conformant",
            "files_s3_errors_total{code=\"SlowDown\"} 1",
            "files_s3_errors_total{code=\"badcode\"} 1",
        ] {
            assert!(text.contains(name), "{name} missing:\n{text}");
        }
    }
}
