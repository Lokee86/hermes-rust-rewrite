//! Opt-in aggregate stage timings for the local prompt path.
//!
//! Set `MERCURY_STAGE_TIMINGS=1` to collect samples. Each sample adds one
//! duration to a fixed stage bucket, so a summary carries a count, total and
//! maximum per stage and never a prompt, credential or filesystem path.
//! Disabled, a sample reads no clock and takes no lock.

use std::{
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

/// The environment variable that turns aggregate stage timings on.
pub const ENV: &str = "MERCURY_STAGE_TIMINGS";

/// One fixed bucket on the pre-provider path or the reply path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageName {
    AdmissionHooks,
    Admission,
    AdmissionLock,
    CatalogWait,
    DatabaseWait,
    Persistence,
    HistoryPrepare,
    Delivery,
}

impl StageName {
    /// Every bucket a summary can report, in reporting order.
    pub const ALL: [StageName; 8] = [
        Self::AdmissionHooks,
        Self::Admission,
        Self::AdmissionLock,
        Self::CatalogWait,
        Self::DatabaseWait,
        Self::Persistence,
        Self::HistoryPrepare,
        Self::Delivery,
    ];

    /// The label printed in a summary. Literal and free of caller data.
    pub fn label(self) -> &'static str {
        match self {
            Self::AdmissionHooks => "admission.hooks",
            Self::Admission => "admission",
            Self::AdmissionLock => "admission.lock",
            Self::CatalogWait => "catalog.wait",
            Self::DatabaseWait => "database.wait",
            Self::Persistence => "persistence",
            Self::HistoryPrepare => "history.prepare",
            Self::Delivery => "delivery",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::AdmissionHooks => 0,
            Self::Admission => 1,
            Self::AdmissionLock => 2,
            Self::CatalogWait => 3,
            Self::DatabaseWait => 4,
            Self::Persistence => 5,
            Self::HistoryPrepare => 6,
            Self::Delivery => 7,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Totals {
    count: u64,
    total_ns: u64,
    max_ns: u64,
}

fn enabled_value(value: Option<&str>) -> bool {
    matches!(value, Some("1" | "true" | "yes" | "on"))
}

/// Aggregate counts, totals and maxima for the stages of one process.
pub struct Registry {
    enabled: bool,
    totals: Mutex<[Totals; StageName::ALL.len()]>,
}

impl Registry {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            totals: Mutex::new([Totals::default(); StageName::ALL.len()]),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, [Totals; StageName::ALL.len()]> {
        self.totals.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Add one finished sample to its bucket.
    pub fn record(&self, name: StageName, duration: Duration) {
        if !self.enabled {
            return;
        }
        let elapsed_ns = u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);
        let mut totals = self.lock();
        let bucket = &mut totals[name.index()];
        bucket.count += 1;
        bucket.total_ns = bucket.total_ns.saturating_add(elapsed_ns);
        bucket.max_ns = bucket.max_ns.max(elapsed_ns);
    }

    /// Run `work`, record its duration, and return its value.
    pub fn time<T>(&self, name: StageName, work: impl FnOnce() -> T) -> T {
        let started = self.enabled.then(Instant::now);
        let value = work();
        if let Some(started) = started {
            self.record(name, started.elapsed());
        }
        value
    }

    /// Hold a guard that records its lifetime when dropped. Disabled, the
    /// guard holds no clock reading.
    pub fn stage(&self, name: StageName) -> Stage<'_> {
        Stage {
            registry: self,
            name,
            started: self.enabled.then(Instant::now),
        }
    }

    /// Rows for the stages that recorded at least one sample.
    pub fn summary(&self) -> serde_json::Value {
        let totals = self.lock();
        let rows: Vec<serde_json::Value> = StageName::ALL
            .iter()
            .filter_map(|name| {
                let bucket = &totals[name.index()];
                (bucket.count > 0).then(|| {
                    serde_json::json!({
                        "stage": name.label(),
                        "count": bucket.count,
                        "total_us": bucket.total_ns / 1_000,
                        "max_us": bucket.max_ns / 1_000,
                    })
                })
            })
            .collect();
        serde_json::Value::Array(rows)
    }
}

/// A running sample that records its duration when dropped.
pub struct Stage<'a> {
    registry: &'a Registry,
    name: StageName,
    started: Option<Instant>,
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        if let Some(started) = self.started {
            self.registry.record(self.name, started.elapsed());
        }
    }
}

/// The single summary line for one registry, or `None` when it recorded nothing.
pub fn summary_line(registry: &Registry) -> Option<String> {
    // A disabled registry records nothing, so an empty summary covers both
    // cases without a second enabled check a fixture could not tell apart.
    let stages = registry.summary();
    if stages.as_array().is_none_or(|rows| rows.is_empty()) {
        return None;
    }
    Some(format!(
        "{} {}",
        ENV,
        serde_json::json!({ "version": 1, "stages": stages })
    ))
}

/// The process registry, enabled when `MERCURY_STAGE_TIMINGS` is truthy.
pub fn global() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(|| Registry::new(enabled_value(std::env::var(ENV).ok().as_deref())))
}

/// Run `work` and record its duration in the process registry.
pub fn time<T>(name: StageName, work: impl FnOnce() -> T) -> T {
    global().time(name, work)
}

/// Start a running sample that records when dropped.
pub fn stage(name: StageName) -> Stage<'static> {
    global().stage(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_truthy_values_enable_collection() {
        for value in ["1", "true", "yes", "on"] {
            assert!(enabled_value(Some(value)), "{value} enables stage timings");
        }
        for value in [None, Some(""), Some("0"), Some("false"), Some("off"), Some("TRUE")] {
            assert!(!enabled_value(value), "{value:?} leaves stage timings off");
        }
    }

    #[test]
    fn every_stage_reports_its_own_documented_label() {
        let labels: Vec<&str> = StageName::ALL.iter().map(|name| name.label()).collect();
        assert_eq!(
            labels,
            vec![
                "admission.hooks",
                "admission",
                "admission.lock",
                "catalog.wait",
                "database.wait",
                "persistence",
                "history.prepare",
                "delivery",
            ]
        );
    }

    #[test]
    fn recording_one_stage_touches_no_other_bucket() {
        for name in StageName::ALL {
            let registry = Registry::new(true);
            registry.record(name, Duration::from_millis(1));
            let rows = registry.summary();
            let rows = rows.as_array().expect("summary is a list");
            assert_eq!(rows.len(), 1, "{name:?} fills only its own bucket");
            assert_eq!(rows[0]["stage"], name.label());
            assert_eq!(rows[0]["count"], 1);
        }
    }

    #[test]
    fn samples_aggregate_count_total_and_maximum() {
        let registry = Registry::new(true);
        for millis in [5, 20, 10] {
            registry.record(StageName::Persistence, Duration::from_millis(millis));
        }
        let summary = registry.summary();
        let row = &summary.as_array().unwrap()[0];
        assert_eq!(row["stage"], "persistence");
        assert_eq!(row["count"], 3);
        assert_eq!(row["total_us"], 35_000);
        assert_eq!(row["max_us"], 20_000);
    }

    #[test]
    fn a_disabled_registry_returns_work_and_records_nothing() {
        let registry = Registry::new(false);
        assert!(!registry.is_enabled());
        assert_eq!(registry.time(StageName::Admission, || 7), 7);
        drop(registry.stage(StageName::Admission));
        assert!(registry.summary().as_array().unwrap().is_empty());
        assert_eq!(summary_line(&registry), None);
    }

    #[test]
    fn an_enabled_registry_records_time_and_guard_lifetimes() {
        let registry = Registry::new(true);
        assert!(registry.is_enabled());
        assert_eq!(registry.time(StageName::CatalogWait, || "value"), "value");
        {
            let _sample = registry.stage(StageName::Delivery);
        }
        let summary = registry.summary();
        let rows = summary.as_array().unwrap();
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert_eq!(row["count"], 1);
        }
        let line = summary_line(&registry).expect("enabled registry with samples prints a line");
        assert!(line.starts_with(ENV));
        let payload: serde_json::Value =
            serde_json::from_str(line.strip_prefix(ENV).unwrap().trim()).unwrap();
        assert_eq!(payload["version"], 1);
        assert_eq!(payload["stages"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn an_enabled_but_unsampled_registry_prints_no_line() {
        let registry = Registry::new(true);
        assert!(registry.summary().as_array().unwrap().is_empty());
        assert_eq!(summary_line(&registry), None);
    }

    #[test]
    fn the_process_registry_follows_the_environment_switch() {
        let expected = enabled_value(std::env::var(ENV).ok().as_deref());
        assert_eq!(global().is_enabled(), expected);
        assert_eq!(time(StageName::Delivery, || 7), 7);
        drop(stage(StageName::Delivery));
    }
}
