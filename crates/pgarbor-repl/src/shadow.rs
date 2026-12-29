//! Shadow Traffic Tee (`Pillar 3`).
//!
//! Duplicates SQL statements across a primary callback and a shadow (or CoW branch)
//! callback with configurable deterministic sampling, latency ratio tracking, a
//! bounded mismatch ring buffer, and JSON summary output.

use std::collections::VecDeque;
use std::sync::Arc;

use pgarbor_common::{PgError, Result, SqlState};

use crate::capsule::{push_json_str, push_kv_u64};

/// Default deterministic PRNG seed for shadow sampling.
pub const DEFAULT_SHADOW_SEED: u64 = 0x5EED_5A0D_0000_0001;
/// Default capacity of the bounded mismatch ring buffer.
pub const DEFAULT_MAX_MISMATCHES: usize = 256;
/// Hard upper bound enforced on `ShadowConfig::max_mismatches`.
pub const MAX_ALLOWED_MISMATCHES: usize = 4096;

/// Configuration for [`ShadowRunner`].
#[derive(Clone, Debug, PartialEq)]
pub struct ShadowConfig {
    /// Fraction of statements mirrored to the shadow target (`0.0..=1.0`).
    pub sample_rate: f64,
    /// Seed for the deterministic SplitMix64 sampling PRNG.
    pub seed: u64,
    /// Maximum number of mismatch records retained in the ring buffer.
    pub max_mismatches: usize,
}

impl Default for ShadowConfig {
    fn default() -> Self {
        Self {
            sample_rate: 1.0,
            seed: DEFAULT_SHADOW_SEED,
            max_mismatches: DEFAULT_MAX_MISMATCHES,
        }
    }
}

/// Execution result returned by a primary or shadow callback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShadowResult {
    pub row_count: u64,
    pub sqlstate: Option<String>,
    pub sha256_rows: String,
    pub duration_us: u64,
}

/// Outcome fields when callers use [`ShadowRunner::execute_timed`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShadowOutcome {
    pub row_count: u64,
    pub sqlstate: Option<String>,
    pub sha256_rows: String,
}

/// Dimension on which shadow execution diverged from primary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShadowDiffKind {
    SqlState,
    RowCount,
    RowHash,
}

impl ShadowDiffKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SqlState => "sqlstate",
            Self::RowCount => "row_count",
            Self::RowHash => "row_hash",
        }
    }
}

/// One retained mismatch entry in the bounded ring buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShadowMismatch {
    pub seq: u64,
    pub sql: String,
    pub kind: ShadowDiffKind,
    pub primary: String,
    pub shadow: String,
    pub primary_duration_us: u64,
    pub shadow_duration_us: u64,
}

/// Point-in-time aggregate telemetry for a [`ShadowRunner`].
#[derive(Clone, Debug, PartialEq)]
pub struct ShadowSummary {
    pub total_requests: u64,
    pub shadowed_requests: u64,
    pub skipped_requests: u64,
    pub matched: u64,
    pub mismatched_requests: u64,
    pub sqlstate_mismatches: u64,
    pub row_count_mismatches: u64,
    pub hash_mismatches: u64,
    pub dropped_mismatches: u64,
    pub primary_total_us: u64,
    pub shadow_total_us: u64,
    pub primary_avg_us: f64,
    pub shadow_avg_us: f64,
    pub primary_max_us: u64,
    pub shadow_max_us: u64,
    pub latency_ratio: f64,
    pub sample_rate: f64,
    pub seed: u64,
    pub retained_mismatches: usize,
}

impl ShadowSummary {
    /// Serialize this summary as a single-line valid JSON object.
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(384);
        out.push('{');
        push_kv_u64(&mut out, "total_requests", self.total_requests, true);
        push_kv_u64(&mut out, "shadowed_requests", self.shadowed_requests, false);
        push_kv_u64(&mut out, "skipped_requests", self.skipped_requests, false);
        push_kv_u64(&mut out, "matched", self.matched, false);
        push_kv_u64(&mut out, "mismatched_requests", self.mismatched_requests, false);
        push_kv_u64(&mut out, "sqlstate_mismatches", self.sqlstate_mismatches, false);
        push_kv_u64(&mut out, "row_count_mismatches", self.row_count_mismatches, false);
        push_kv_u64(&mut out, "hash_mismatches", self.hash_mismatches, false);
        push_kv_u64(&mut out, "dropped_mismatches", self.dropped_mismatches, false);
        push_kv_u64(&mut out, "primary_total_us", self.primary_total_us, false);
        push_kv_u64(&mut out, "shadow_total_us", self.shadow_total_us, false);
        push_kv_f64(&mut out, "primary_avg_us", self.primary_avg_us);
        push_kv_f64(&mut out, "shadow_avg_us", self.shadow_avg_us);
        push_kv_u64(&mut out, "primary_max_us", self.primary_max_us, false);
        push_kv_u64(&mut out, "shadow_max_us", self.shadow_max_us, false);
        push_kv_f64(&mut out, "latency_ratio", self.latency_ratio);
        push_kv_f64(&mut out, "sample_rate", self.sample_rate);
        push_kv_u64(&mut out, "seed", self.seed, false);
        push_kv_u64(&mut out, "retained_mismatches", self.retained_mismatches as u64, false);
        out.push('}');
        out
    }
}

#[derive(Clone, Debug)]
struct StoredMismatch {
    seq: u64,
    sql: Arc<str>,
    kind: ShadowDiffKind,
    primary: String,
    shadow: String,
    primary_duration_us: u64,
    shadow_duration_us: u64,
}

impl StoredMismatch {
    fn to_public(&self) -> ShadowMismatch {
        ShadowMismatch {
            seq: self.seq,
            sql: self.sql.to_string(),
            kind: self.kind,
            primary: self.primary.clone(),
            shadow: self.shadow.clone(),
            primary_duration_us: self.primary_duration_us,
            shadow_duration_us: self.shadow_duration_us,
        }
    }
}

/// Shadow traffic tee mirroring sampled SQL statements onto a secondary target.
pub struct ShadowRunner {
    config: ShadowConfig,
    rng_state: u64,
    total_requests: u64,
    shadowed_requests: u64,
    skipped_requests: u64,
    matched: u64,
    mismatched_requests: u64,
    sqlstate_mismatches: u64,
    row_count_mismatches: u64,
    hash_mismatches: u64,
    dropped_mismatches: u64,
    primary_total_us: u64,
    shadow_total_us: u64,
    primary_max_us: u64,
    shadow_max_us: u64,
    mismatches: VecDeque<StoredMismatch>,
}

impl ShadowRunner {
    /// Construct a new runner after validating `config.sample_rate` is within `0.0..=1.0`.
    pub fn new(mut config: ShadowConfig) -> Result<Self> {
        if config.sample_rate.is_nan() || !(0.0..=1.0).contains(&config.sample_rate) {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("shadow sample_rate must be in 0.0..=1.0, got {}", config.sample_rate),
            ));
        }
        config.max_mismatches = config.max_mismatches.min(MAX_ALLOWED_MISMATCHES);
        let rng_state = config.seed;
        let cap = config.max_mismatches;
        Ok(Self {
            config,
            rng_state,
            total_requests: 0,
            shadowed_requests: 0,
            skipped_requests: 0,
            matched: 0,
            mismatched_requests: 0,
            sqlstate_mismatches: 0,
            row_count_mismatches: 0,
            hash_mismatches: 0,
            dropped_mismatches: 0,
            primary_total_us: 0,
            shadow_total_us: 0,
            primary_max_us: 0,
            shadow_max_us: 0,
            mismatches: VecDeque::with_capacity(cap),
        })
    }

    /// Deterministically decide whether the next request should be shadowed.
    pub fn should_sample(&mut self) -> bool {
        if self.config.sample_rate <= 0.0 {
            return false;
        }
        if self.config.sample_rate >= 1.0 {
            return true;
        }
        let r = next_unit_f64(&mut self.rng_state);
        r < self.config.sample_rate
    }

    /// Execute `sql` against `primary_fn`, and when sampled also execute against `shadow_fn`.
    /// Always returns the primary's [`ShadowResult`].
    pub fn execute<P, S>(&mut self, sql: &str, primary_fn: P, shadow_fn: S) -> ShadowResult
    where
        P: FnOnce(&str) -> ShadowResult,
        S: FnOnce(&str) -> ShadowResult,
    {
        self.total_requests += 1;
        let seq = self.total_requests;
        let primary = primary_fn(sql);
        if !self.should_sample() {
            self.skipped_requests += 1;
            return primary;
        }
        let shadow = shadow_fn(sql);
        self.shadowed_requests += 1;
        self.primary_total_us = self.primary_total_us.saturating_add(primary.duration_us);
        self.shadow_total_us = self.shadow_total_us.saturating_add(shadow.duration_us);
        self.primary_max_us = self.primary_max_us.max(primary.duration_us);
        self.shadow_max_us = self.shadow_max_us.max(shadow.duration_us);

        let mut diverged = false;
        let sql_arc: Option<Arc<str>> = (primary.sqlstate != shadow.sqlstate
            || primary.row_count != shadow.row_count
            || primary.sha256_rows != shadow.sha256_rows)
            .then(|| Arc::from(sql));
        if let Some(ref sql_arc) = sql_arc {
            if primary.sqlstate != shadow.sqlstate {
                self.sqlstate_mismatches += 1;
                self.push_mismatch(StoredMismatch {
                    seq,
                    sql: Arc::clone(sql_arc),
                    kind: ShadowDiffKind::SqlState,
                    primary: primary.sqlstate.clone().unwrap_or_else(|| "OK".to_string()),
                    shadow: shadow.sqlstate.clone().unwrap_or_else(|| "OK".to_string()),
                    primary_duration_us: primary.duration_us,
                    shadow_duration_us: shadow.duration_us,
                });
                diverged = true;
            }
            if primary.row_count != shadow.row_count {
                self.row_count_mismatches += 1;
                self.push_mismatch(StoredMismatch {
                    seq,
                    sql: Arc::clone(sql_arc),
                    kind: ShadowDiffKind::RowCount,
                    primary: primary.row_count.to_string(),
                    shadow: shadow.row_count.to_string(),
                    primary_duration_us: primary.duration_us,
                    shadow_duration_us: shadow.duration_us,
                });
                diverged = true;
            }
            if primary.sha256_rows != shadow.sha256_rows {
                self.hash_mismatches += 1;
                self.push_mismatch(StoredMismatch {
                    seq,
                    sql: Arc::clone(sql_arc),
                    kind: ShadowDiffKind::RowHash,
                    primary: primary.sha256_rows.clone(),
                    shadow: shadow.sha256_rows,
                    primary_duration_us: primary.duration_us,
                    shadow_duration_us: shadow.duration_us,
                });
                diverged = true;
            }
        }
        if diverged {
            self.mismatched_requests += 1;
        } else {
            self.matched += 1;
        }
        primary
    }

    /// Execute with wall-clock microsecond timing on native targets (`0` on `wasm32`).
    pub fn execute_timed<P, S>(&mut self, sql: &str, primary_fn: P, shadow_fn: S) -> ShadowResult
    where
        P: FnOnce(&str) -> ShadowOutcome,
        S: FnOnce(&str) -> ShadowOutcome,
    {
        self.execute(
            sql,
            |s| time_call(|| primary_fn(s)),
            |s| time_call(|| shadow_fn(s)),
        )
    }

    /// Snapshot the retained mismatch ring buffer (oldest first).
    pub fn mismatches(&self) -> Vec<ShadowMismatch> {
        self.mismatches.iter().map(StoredMismatch::to_public).collect()
    }

    /// Compute the current aggregate [`ShadowSummary`].
    pub fn summary(&self) -> ShadowSummary {
        let (primary_avg_us, shadow_avg_us) = if self.shadowed_requests > 0 {
            let denom = self.shadowed_requests as f64;
            (self.primary_total_us as f64 / denom, self.shadow_total_us as f64 / denom)
        } else {
            (0.0, 0.0)
        };
        let latency_ratio = if self.primary_total_us > 0 {
            self.shadow_total_us as f64 / self.primary_total_us as f64
        } else {
            0.0
        };
        ShadowSummary {
            total_requests: self.total_requests,
            shadowed_requests: self.shadowed_requests,
            skipped_requests: self.skipped_requests,
            matched: self.matched,
            mismatched_requests: self.mismatched_requests,
            sqlstate_mismatches: self.sqlstate_mismatches,
            row_count_mismatches: self.row_count_mismatches,
            hash_mismatches: self.hash_mismatches,
            dropped_mismatches: self.dropped_mismatches,
            primary_total_us: self.primary_total_us,
            shadow_total_us: self.shadow_total_us,
            primary_avg_us,
            shadow_avg_us,
            primary_max_us: self.primary_max_us,
            shadow_max_us: self.shadow_max_us,
            latency_ratio,
            sample_rate: self.config.sample_rate,
            seed: self.config.seed,
            retained_mismatches: self.mismatches.len(),
        }
    }

    /// Serialize the current summary as JSON.
    pub fn summary_json(&self) -> String {
        self.summary().to_json()
    }

    /// Clear all counters and mismatches and rewind the PRNG to the configured seed.
    pub fn reset_stats(&mut self) {
        self.rng_state = self.config.seed;
        self.total_requests = 0;
        self.shadowed_requests = 0;
        self.skipped_requests = 0;
        self.matched = 0;
        self.mismatched_requests = 0;
        self.sqlstate_mismatches = 0;
        self.row_count_mismatches = 0;
        self.hash_mismatches = 0;
        self.dropped_mismatches = 0;
        self.primary_total_us = 0;
        self.shadow_total_us = 0;
        self.primary_max_us = 0;
        self.shadow_max_us = 0;
        self.mismatches.clear();
    }

    fn push_mismatch(&mut self, entry: StoredMismatch) {
        if self.config.max_mismatches == 0 {
            self.dropped_mismatches += 1;
            return;
        }
        if self.mismatches.len() >= self.config.max_mismatches {
            self.mismatches.pop_front();
            self.dropped_mismatches += 1;
        }
        self.mismatches.push_back(entry);
    }
}

fn push_kv_f64(out: &mut String, key: &str, val: f64) {
    out.push(',');
    push_json_str(out, key);
    out.push(':');
    if val.is_finite() {
        out.push_str(&format!("{val:.6}"));
    } else {
        out.push_str("null");
    }
}

/// SplitMix64 step producing a uniform `f64` in `[0.0, 1.0)`.
fn next_unit_f64(state: &mut u64) -> f64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    ((z >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
}

#[cfg(not(target_arch = "wasm32"))]
fn time_call<F: FnOnce() -> ShadowOutcome>(f: F) -> ShadowResult {
    let start = std::time::Instant::now();
    let out = f();
    let duration_us = start.elapsed().as_micros().min(u64::MAX as u128) as u64;
    ShadowResult {
        row_count: out.row_count,
        sqlstate: out.sqlstate,
        sha256_rows: out.sha256_rows,
        duration_us,
    }
}

#[cfg(target_arch = "wasm32")]
fn time_call<F: FnOnce() -> ShadowOutcome>(f: F) -> ShadowResult {
    let out = f();
    ShadowResult {
        row_count: out.row_count,
        sqlstate: out.sqlstate,
        sha256_rows: out.sha256_rows,
        duration_us: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn res(rows: u64, state: Option<&str>, hash: &str, dur: u64) -> ShadowResult {
        ShadowResult {
            row_count: rows,
            sqlstate: state.map(str::to_string),
            sha256_rows: hash.to_string(),
            duration_us: dur,
        }
    }

    #[test]
    fn rejects_invalid_sample_rate() {
        assert!(ShadowRunner::new(ShadowConfig { sample_rate: -0.1, ..ShadowConfig::default() }).is_err());
        assert!(ShadowRunner::new(ShadowConfig { sample_rate: 1.01, ..ShadowConfig::default() }).is_err());
        assert!(ShadowRunner::new(ShadowConfig { sample_rate: f64::NAN, ..ShadowConfig::default() }).is_err());
    }

    #[test]
    fn deterministic_sampling_with_seed() {
        let cfg = ShadowConfig { sample_rate: 0.4, seed: 42, max_mismatches: 16 };
        let mut a = ShadowRunner::new(cfg.clone()).unwrap();
        let mut b = ShadowRunner::new(cfg).unwrap();
        let seq_a: Vec<bool> = (0..100).map(|_| a.should_sample()).collect();
        let seq_b: Vec<bool> = (0..100).map(|_| b.should_sample()).collect();
        assert_eq!(seq_a, seq_b);
        let hits = seq_a.iter().filter(|&&x| x).count();
        assert!(hits > 15 && hits < 65, "unexpected sample count {hits}");

        let mut zero = ShadowRunner::new(ShadowConfig { sample_rate: 0.0, ..ShadowConfig::default() }).unwrap();
        assert!((0..50).all(|_| !zero.should_sample()));
    }

    #[test]
    fn tracks_latency_ratio_and_mismatch_ring_buffer() {
        let cfg = ShadowConfig { sample_rate: 1.0, seed: 7, max_mismatches: 2 };
        let mut runner = ShadowRunner::new(cfg).unwrap();

        // 1: match (primary 100us, shadow 200us)
        let out = runner.execute(
            "SELECT 1",
            |_| res(1, None, "aaa", 100),
            |_| res(1, None, "aaa", 200),
        );
        assert_eq!(out.sha256_rows, "aaa");

        // 2: hash mismatch (primary 100us, shadow 150us)
        runner.execute("SELECT 2", |_| res(1, None, "aaa", 100), |_| res(1, None, "bbb", 150));
        // 3: row_count + hash mismatch -> evicts oldest (#2)
        runner.execute("SELECT 3", |_| res(2, None, "ccc", 100), |_| res(1, None, "ddd", 250));
        // 4: sqlstate mismatch -> evicts #3 row_count, keeps #3 hash and #4 sqlstate
        runner.execute("SELECT 4", |_| res(0, None, "eee", 100), |_| res(0, Some("23505"), "eee", 200));

        let s = runner.summary();
        assert_eq!(s.total_requests, 4);
        assert_eq!(s.shadowed_requests, 4);
        assert_eq!(s.skipped_requests, 0);
        assert_eq!(s.matched, 1);
        assert_eq!(s.mismatched_requests, 3);
        assert_eq!(s.sqlstate_mismatches, 1);
        assert_eq!(s.row_count_mismatches, 1);
        assert_eq!(s.hash_mismatches, 2);
        assert_eq!(s.dropped_mismatches, 2);
        assert_eq!(s.retained_mismatches, 2);
        assert_eq!(s.primary_total_us, 400);
        assert_eq!(s.shadow_total_us, 800);
        assert!((s.latency_ratio - 2.0).abs() < 1e-6);
        assert_eq!(s.primary_max_us, 100);
        assert_eq!(s.shadow_max_us, 250);

        let retained = runner.mismatches();
        assert_eq!(retained.len(), 2);
        assert_eq!(retained[0].kind, ShadowDiffKind::RowHash);
        assert_eq!(retained[1].kind, ShadowDiffKind::SqlState);

        let json = runner.summary_json();
        assert!(json.contains("\"latency_ratio\":2.000000"));
        assert!(json.contains("\"dropped_mismatches\":2"));

        // Smoke-check execute_timed compiles and records a match.
        runner.reset_stats();
        let timed = runner.execute_timed(
            "SELECT 'ok'",
            |_| ShadowOutcome { row_count: 1, sqlstate: None, sha256_rows: "ok".into() },
            |_| ShadowOutcome { row_count: 1, sqlstate: None, sha256_rows: "ok".into() },
        );
        assert_eq!(timed.row_count, 1);
        assert_eq!(runner.summary().matched, 1);
    }

    #[test]
    fn hard_caps_max_mismatches() {
        let mut runner = ShadowRunner::new(ShadowConfig { sample_rate: 1.0, seed: 1, max_mismatches: usize::MAX }).unwrap();
        for i in 0..(MAX_ALLOWED_MISMATCHES + 10) {
            runner.execute("SELECT 1", |_| res((i + 1) as u64, None, "a", 1), |_| res(0, None, "a", 1));
        }
        let s = runner.summary();
        assert_eq!(s.retained_mismatches, MAX_ALLOWED_MISMATCHES);
        assert_eq!(s.dropped_mismatches, 10);
    }
}
