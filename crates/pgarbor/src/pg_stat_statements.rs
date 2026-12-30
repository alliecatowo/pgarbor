//! In-process `pg_stat_statements` statistics collector modeled on PostgreSQL 18.7
//! `contrib/pg_stat_statements/pg_stat_statements.c` (extension version `1.12`, #232).
//!
//! Entries are keyed by `(userid, dbid, queryid, toplevel)` using PGArbor's existing
//! query identifiers (`crate::query_id::query_id` / `pgarbor_sql::jumble::query_id`).
//! Planning and execution timings use Welford's online algorithm for population variance
//! (`stddev = sqrt(sum_var / calls)` when `calls > 1`, matching PG 18.7 without Bessel's
//! correction).
//!
//! Thread-safe and wasm32-compatible (`std::sync::{Mutex, OnceLock}`,
//! `pgarbor_common::time::{SystemTime, UNIX_EPOCH}`).
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use pgarbor_common::time::{SystemTime, UNIX_EPOCH};
use pgarbor_common::Oid;
use pgarbor_sql::lex::{lex_spans, LexKind};

/// PostgreSQL epoch (2000-01-01 00:00:00 UTC) in unix microseconds.
const PG_EPOCH_UNIX_US: i64 = 946_684_800_000_000;

/// Default maximum number of tracked entries (`pg_stat_statements.max`).
pub const DEFAULT_MAX_ENTRIES: usize = 5_000;

/// Percentage of entries evicted during usage-based deallocation (PG `USAGE_DEALLOC_PERCENT`).
const USAGE_DEALLOC_PERCENT: usize = 5;

/// Usage weight added per execution/plan (PG `USAGE_INIT` / `USAGE_EXEC`).
const USAGE_INIT: f64 = 1.0;
const USAGE_EXEC: f64 = 1.0;
const USAGE_DECREASE_FACTOR: f64 = 0.99;
const STICKY_DECREASE_FACTOR: f64 = 0.50;

/// Hash key matching PG 18.7 `pgssHashKey`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PgssKey {
    pub userid: Oid,
    pub dbid: Oid,
    pub queryid: i64,
    pub toplevel: bool,
}

/// Which counter family to update (PG `pgssStoreKind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreKind {
    Plan = 0,
    Exec = 1,
}

/// Welford online timing accumulator for one kind (plan or exec).
#[derive(Clone, Copy, Debug, Default)]
struct TimeStats {
    calls: i64,
    total_time: f64,
    min_time: f64,
    max_time: f64,
    mean_time: f64,
    sum_var_time: f64,
}

impl TimeStats {
    fn record(&mut self, duration_ms: f64) {
        self.calls += 1;
        self.total_time += duration_ms;
        if self.calls == 1 {
            self.min_time = duration_ms;
            self.max_time = duration_ms;
            self.mean_time = duration_ms;
        } else {
            let old_mean = self.mean_time;
            self.mean_time += (duration_ms - old_mean) / self.calls as f64;
            self.sum_var_time += (duration_ms - old_mean) * (duration_ms - self.mean_time);
            // min == 0 && max == 0 signals a min/max reset (PG `pgss_store`).
            if self.min_time == 0.0 && self.max_time == 0.0 {
                self.min_time = duration_ms;
                self.max_time = duration_ms;
            } else {
                if duration_ms < self.min_time {
                    self.min_time = duration_ms;
                }
                if duration_ms > self.max_time {
                    self.max_time = duration_ms;
                }
            }
        }
    }

    fn reset_minmax(&mut self) {
        self.min_time = 0.0;
        self.max_time = 0.0;
    }

    fn stddev(&self) -> f64 {
        if self.calls > 1 {
            (self.sum_var_time / self.calls as f64).max(0.0).sqrt()
        } else {
            0.0
        }
    }
}

#[derive(Clone, Debug)]
struct PgssEntry {
    query: String,
    plan: TimeStats,
    exec: TimeStats,
    rows: i64,
    usage: f64,
    stats_since: i64,
    minmax_stats_since: i64,
}

impl PgssEntry {
    fn is_sticky(&self) -> bool {
        self.plan.calls + self.exec.calls == 0
    }
}

/// Global metadata returned by `pg_stat_statements_info()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PgssInfo {
    pub dealloc: i64,
    /// `timestamptz` microseconds since PG epoch (2000-01-01 UTC).
    pub stats_reset: i64,
}

/// One materialized row returned by `pg_stat_statements(showtext boolean)` (v1.12 core fields).
#[derive(Clone, Debug, PartialEq)]
pub struct PgssRow {
    pub userid: Oid,
    pub dbid: Oid,
    pub toplevel: bool,
    /// `None` when the caller lacks privilege to view another user's statement.
    pub queryid: Option<i64>,
    /// `None` when `showtext == false`; `Some("<insufficient privilege>")` when hidden.
    pub query: Option<String>,
    pub plans: i64,
    pub total_plan_time: f64,
    pub min_plan_time: f64,
    pub max_plan_time: f64,
    pub mean_plan_time: f64,
    pub stddev_plan_time: f64,
    pub calls: i64,
    pub total_exec_time: f64,
    pub min_exec_time: f64,
    pub max_exec_time: f64,
    pub mean_exec_time: f64,
    pub stddev_exec_time: f64,
    pub rows: i64,
    /// `timestamptz` microseconds since PG epoch (2000-01-01 UTC).
    pub stats_since: i64,
    /// `timestamptz` microseconds since PG epoch (2000-01-01 UTC).
    pub minmax_stats_since: i64,
}

#[derive(Debug)]
struct Inner {
    max_entries: usize,
    entries: HashMap<PgssKey, PgssEntry>,
    dealloc: i64,
    stats_reset: i64,
}

impl Inner {
    fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            entries: HashMap::new(),
            dealloc: 0,
            stats_reset: now_pg_us(),
        }
    }

    fn evict_if_full(&mut self) {
        if self.entries.len() < self.max_entries {
            return;
        }
        let target_remove = ((self.max_entries * USAGE_DEALLOC_PERCENT) / 100).max(1);
        let mut order: Vec<(PgssKey, f64)> = self
            .entries
            .iter()
            .map(|(k, e)| (*k, e.usage))
            .collect();
        order.sort_by(|a, b| a.1.total_cmp(&b.1));
        for (key, _) in order.into_iter().take(target_remove) {
            self.entries.remove(&key);
        }
        for entry in self.entries.values_mut() {
            if entry.is_sticky() {
                entry.usage *= STICKY_DECREASE_FACTOR;
            } else {
                entry.usage *= USAGE_DECREASE_FACTOR;
            }
        }
        self.dealloc += 1;
    }

    fn store(
        &mut self,
        key: PgssKey,
        query: &str,
        kind: StoreKind,
        duration_ms: f64,
        rows: i64,
    ) {
        if key.queryid == 0 {
            return;
        }
        let now = now_pg_us();
        if !self.entries.contains_key(&key) {
            self.evict_if_full();
            let normalized = normalize_query(query);
            self.entries.insert(
                key,
                PgssEntry {
                    query: normalized,
                    plan: TimeStats::default(),
                    exec: TimeStats::default(),
                    rows: 0,
                    usage: USAGE_INIT,
                    stats_since: now,
                    minmax_stats_since: now,
                },
            );
        }
        if let Some(entry) = self.entries.get_mut(&key) {
            if entry.is_sticky() {
                entry.usage = USAGE_INIT;
            }
            match kind {
                StoreKind::Plan => entry.plan.record(duration_ms),
                StoreKind::Exec => {
                    entry.exec.record(duration_ms);
                    entry.rows += rows;
                }
            }
            entry.usage += USAGE_EXEC;
        }
    }
}

/// Thread-safe in-process statement statistics table.
pub struct PgssStore {
    enabled: AtomicBool,
    inner: Mutex<Inner>,
}

impl PgssStore {
    /// Create an isolated store capped at `max_entries`.
    pub fn new(max_entries: usize) -> Self {
        Self { enabled: AtomicBool::new(false), inner: Mutex::new(Inner::new(max_entries)) }
    }

    /// Whether automatic session-level recording is enabled for this store.
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Enable or disable automatic session-level recording for this store.
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    /// Record one statement execution sample. Entries with `key.queryid == 0` are ignored.
    pub fn record_exec(&self, key: PgssKey, query: &str, exec_time_ms: f64, rows: i64) {
        if key.queryid == 0 {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.store(key, query, StoreKind::Exec, exec_time_ms.max(0.0), rows);
    }

    /// Record one statement planning sample. Entries with `queryid == 0` are ignored.
    pub fn record_plan(
        &self,
        userid: Oid,
        dbid: Oid,
        queryid: i64,
        toplevel: bool,
        query: &str,
        plan_time_ms: f64,
    ) {
        if queryid == 0 {
            return;
        }
        let key = PgssKey { userid, dbid, queryid, toplevel };
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.store(key, query, StoreKind::Plan, plan_time_ms.max(0.0), 0);
    }

    /// Snapshot entries matching PG 18.7 `pg_stat_statements(showtext)` visibility rules.
    /// Sticky entries (0 plans and 0 calls) are omitted.
    pub fn entries(&self, showtext: bool, caller_userid: Oid, is_allowed_role: bool) -> Vec<PgssRow> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut rows = Vec::with_capacity(inner.entries.len());
        for (key, entry) in &inner.entries {
            if entry.is_sticky() {
                continue;
            }
            let visible = is_allowed_role || key.userid == caller_userid;
            let (queryid, query) = if visible {
                (Some(key.queryid), showtext.then(|| entry.query.clone()))
            } else {
                (None, showtext.then(|| "<insufficient privilege>".to_string()))
            };
            rows.push(PgssRow {
                userid: key.userid,
                dbid: key.dbid,
                toplevel: key.toplevel,
                queryid,
                query,
                plans: entry.plan.calls,
                total_plan_time: entry.plan.total_time,
                min_plan_time: entry.plan.min_time,
                max_plan_time: entry.plan.max_time,
                mean_plan_time: entry.plan.mean_time,
                stddev_plan_time: entry.plan.stddev(),
                calls: entry.exec.calls,
                total_exec_time: entry.exec.total_time,
                min_exec_time: entry.exec.min_time,
                max_exec_time: entry.exec.max_time,
                mean_exec_time: entry.exec.mean_time,
                stddev_exec_time: entry.exec.stddev(),
                rows: entry.rows,
                stats_since: entry.stats_since,
                minmax_stats_since: entry.minmax_stats_since,
            });
        }
        rows.sort_by_key(|r| (r.userid, r.dbid, r.queryid.unwrap_or(0), r.toplevel));
        rows
    }

    /// Return global statistics (`pg_stat_statements_info`).
    pub fn info(&self) -> PgssInfo {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        PgssInfo { dealloc: inner.dealloc, stats_reset: inner.stats_reset }
    }

    /// Reset matching statistics (PG 18.7 `pg_stat_statements_reset_1_11`).
    /// `0` acts as a wildcard for `userid`, `dbid`, and `queryid`.
    /// Returns the reset timestamp (`timestamptz` microseconds since PG epoch).
    pub fn reset(&self, userid: Oid, dbid: Oid, queryid: i64, minmax_only: bool) -> i64 {
        let now = now_pg_us();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let matches = |k: &PgssKey| {
            (userid == 0 || k.userid == userid)
                && (dbid == 0 || k.dbid == dbid)
                && (queryid == 0 || k.queryid == queryid)
        };
        if minmax_only {
            for (k, entry) in &mut inner.entries {
                if matches(k) {
                    entry.plan.reset_minmax();
                    entry.exec.reset_minmax();
                    entry.minmax_stats_since = now;
                }
            }
        } else if userid == 0 && dbid == 0 && queryid == 0 {
            inner.entries.clear();
            inner.stats_reset = now;
        } else {
            inner.entries.retain(|k, _| !matches(k));
        }
        now
    }
}

/// Process-global `pg_stat_statements` statistics table.
pub fn global() -> &'static PgssStore {
    static GLOBAL: OnceLock<PgssStore> = OnceLock::new();
    GLOBAL.get_or_init(|| PgssStore::new(DEFAULT_MAX_ENTRIES))
}

/// Replace string and numeric literals with positional parameter markers (`$1`, `$2`, ...)
/// so normalized query text matches PostgreSQL's `pg_stat_statements` presentation.
pub fn normalize_query(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut param = 0u32;
    for (span, kind) in lex_spans(text) {
        if span.start > cursor
            && let Some(gap) = text.get(cursor..span.start) {
                out.push_str(gap);
            }
        match kind {
            LexKind::String | LexKind::Number => {
                param += 1;
                out.push('$');
                out.push_str(&param.to_string());
            }
            _ => {
                if let Some(tok) = text.get(span.start..span.end) {
                    out.push_str(tok);
                }
            }
        }
        cursor = span.end;
    }
    if let Some(tail) = text.get(cursor..) {
        out.push_str(tail);
    }
    out
}

/// Current wall-clock time as `timestamptz` microseconds since PG epoch (2000-01-01 UTC).
fn now_pg_us() -> i64 {
    let us = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0);
    us.saturating_sub(PG_EPOCH_UNIX_US)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_exec_stats_welford_and_key_separation() {
        let store = PgssStore::new(100);
        let q1 = "SELECT a FROM t WHERE id = 1";
        let q2 = "SELECT a FROM t WHERE id = 2";
        let qid = crate::query_id::query_id(q1);
        assert_eq!(qid, crate::query_id::query_id(q2));

        store.record_exec(PgssKey { userid: 10, dbid: 5, queryid: qid, toplevel: true }, q1, 2.0, 1);
        store.record_exec(PgssKey { userid: 10, dbid: 5, queryid: qid, toplevel: true }, q2, 4.0, 3);
        store.record_exec(PgssKey { userid: 10, dbid: 5, queryid: qid, toplevel: true }, q1, 6.0, 2);
        // Nested execution gets a distinct entry because `toplevel` is part of the key.
        store.record_exec(PgssKey { userid: 10, dbid: 5, queryid: qid, toplevel: false }, q1, 1.0, 1);
        // queryid == 0 is ignored.
        store.record_exec(PgssKey { userid: 10, dbid: 5, queryid: 0, toplevel: true }, "SELECT 1", 9.0, 1);

        let rows = store.entries(true, 10, false);
        assert_eq!(rows.len(), 2);
        let top = rows.iter().find(|r| r.toplevel).expect("toplevel row");
        assert_eq!(top.calls, 3);
        assert_eq!(top.rows, 6);
        assert!((top.total_exec_time - 12.0).abs() < 1e-9);
        assert!((top.min_exec_time - 2.0).abs() < 1e-9);
        assert!((top.max_exec_time - 6.0).abs() < 1e-9);
        assert!((top.mean_exec_time - 4.0).abs() < 1e-9);
        // Population stddev of {2, 4, 6} = sqrt(8/3).
        let expected_sd = (8.0_f64 / 3.0_f64).sqrt();
        assert!((top.stddev_exec_time - expected_sd).abs() < 1e-9);
        assert_eq!(top.query.as_deref(), Some("SELECT a FROM t WHERE id = $1"));

        // Different unprivileged user sees masked queryid/query.
        let hidden = store.entries(true, 99, false);
        assert_eq!(hidden[0].queryid, None);
        assert_eq!(hidden[0].query.as_deref(), Some("<insufficient privilege>"));
        // showtext = false returns NULL query.
        let notext = store.entries(false, 10, false);
        assert_eq!(notext[0].query, None);
    }

    #[test]
    fn reset_minmax_wildcard_and_eviction() {
        let store = PgssStore::new(20);
        for i in 1..=25_i64 {
            store.record_exec(PgssKey { userid: 10, dbid: 5, queryid: i, toplevel: true }, "SELECT 1", i as f64, 1);
        }
        assert!(store.info().dealloc >= 1);

        store.record_exec(PgssKey { userid: 10, dbid: 5, queryid: 100, toplevel: true }, "SELECT 42", 10.0, 2);
        store.reset(10, 5, 100, true);
        let row = store.entries(true, 10, true).into_iter().find(|r| r.queryid == Some(100)).expect("row 100");
        assert_eq!(row.calls, 1);
        assert_eq!(row.min_exec_time, 0.0);
        assert_eq!(row.max_exec_time, 0.0);
        // Next sample re-seeds min/max after minmax reset.
        store.record_exec(PgssKey { userid: 10, dbid: 5, queryid: 100, toplevel: true }, "SELECT 42", 7.5, 1);
        let row = store.entries(true, 10, true).into_iter().find(|r| r.queryid == Some(100)).expect("row 100");
        assert_eq!(row.calls, 2);
        assert_eq!(row.min_exec_time, 7.5);
        assert_eq!(row.max_exec_time, 7.5);

        store.reset(0, 0, 0, false);
        assert!(store.entries(true, 10, true).is_empty());
    }
}
