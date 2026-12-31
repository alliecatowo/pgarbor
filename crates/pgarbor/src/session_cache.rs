//! Per-session bounded LRU Parse+Bind+Plan cache types and tracked GUC snapshot.
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use pgarbor_catalog::invalidation::PlanDeps;
use pgarbor_catalog::model::Persistence;
use pgarbor_catalog::{CatalogEnv, CatalogVersion};
use pgarbor_common::Oid;
use pgarbor_plan::plan::Plan;
use pgarbor_sql::ir::BoundStatement;
use pgarbor_sql::RawStatement;
use pgarbor_types::TypeId;

use crate::guc::GucTable;
use crate::plancache::CachedPlanMeta;
use crate::prepared::GenericPlan;
use crate::types::ColumnInfo;

// ---------------------------------------------------------------------------------------------
// Per-session LRU Parse+Bind+Plan cache (bounded to 64 entries)
// ---------------------------------------------------------------------------------------------

pub(crate) const PLAN_CACHE_CAPACITY: usize = 64;

#[derive(Clone, Debug)]
pub(crate) struct SimpleCacheEntry {
    pub(crate) statement: BoundStatement,
    pub(crate) plan: Rc<Plan>,
    pub(crate) columns: Option<Vec<ColumnInfo>>,
    pub(crate) views: Vec<Oid>,
    pub(crate) query_id: Option<i64>,
    pub(crate) command: &'static str,
    pub(crate) meta: CachedPlanMeta,
    pub(crate) catalog_version: CatalogVersion,
    pub(crate) stats_stamp: (u64, u64),
    pub(crate) search_path_raw: Rc<str>,
    pub(crate) planner_guc_epoch: u64,
    pub(crate) current_user: Oid,
    pub(crate) session_user: Oid,
    pub(crate) temp_schema_present: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct ExtendedCacheEntry {
    pub(crate) declared: Vec<TypeId>,
    pub(crate) raw: Option<RawStatement>,
    pub(crate) statement: BoundStatement,
    pub(crate) param_types: Vec<TypeId>,
    pub(crate) columns: Option<Vec<ColumnInfo>>,
    pub(crate) views: Vec<Oid>,
    pub(crate) query_id: Option<i64>,
    pub(crate) generic_plan: Option<GenericPlan>,
    pub(crate) generic_cost: Option<f64>,
    pub(crate) custom_plans: i64,
    pub(crate) total_custom_cost: f64,
    pub(crate) meta: CachedPlanMeta,
    pub(crate) catalog_version: CatalogVersion,
    pub(crate) stats_stamp: (u64, u64),
    pub(crate) search_path_raw: Rc<str>,
    pub(crate) planner_guc_epoch: u64,
    pub(crate) current_user: Oid,
    pub(crate) session_user: Oid,
    pub(crate) temp_schema_present: bool,
}

/// Snapshot of tracked GUC values checked by generation counter first (zero watched-slot scans
/// when GUCs are unchanged), falling back to indexed slot comparisons on mutation.
#[derive(Debug)]
struct TrackedGucState {
    epoch: u64,
    last_generation: u64,
    last_has_placeholders: bool,
    last_snapshot: PlanCacheGucSnapshot,
    search_path_idx: Option<usize>,
    search_path_val: Rc<str>,
    discard_caches_idx: Option<usize>,
    discard_caches_val: i64,
    plan_cache_mode_idx: Option<usize>,
    plan_cache_mode_val: String,
    compute_query_id_idx: Option<usize>,
    track_activities_idx: Option<usize>,
    identifies_queries: bool,
    lock_timeout_idx: Option<usize>,
    deadlock_timeout_idx: Option<usize>,
    statement_timeout_idx: Option<usize>,
    lock_timeout_raw: String,
    deadlock_timeout_raw: String,
    statement_timeout_raw: String,
    lock_timeout_ms: u64,
    deadlock_timeout_ms: u64,
    statement_timeout_ms: u64,
    commit_delay_idx: Option<usize>,
    commit_siblings_idx: Option<usize>,
    commit_delay_raw: String,
    commit_siblings_raw: String,
    commit_delay_us: u32,
    commit_siblings: u32,
    /// `(slot_index, last_seen_value)` for every planner, binder, lexing, and I/O GUC that can
    /// change parsing, binding, or planning decisions.
    watched: Vec<(usize, String)>,
}

impl TrackedGucState {
    fn is_watched_guc(name: &str) -> bool {
        name.starts_with("enable_")
            || name.starts_with("parallel_")
            || name.starts_with("min_parallel_")
            || name.starts_with("max_parallel_")
            || name.starts_with("cpu_")
            || name.starts_with("geqo")
            || name.starts_with("jit")
            || matches!(
                name,
                "from_collapse_limit"
                    | "join_collapse_limit"
                    | "constraint_exclusion"
                    | "work_mem"
                    | "hash_mem_multiplier"
                    | "seq_page_cost"
                    | "random_page_cost"
                    | "effective_cache_size"
                    | "default_statistics_target"
                    | "cursor_tuple_fraction"
                    | "standard_conforming_strings"
                    | "escape_string_warning"
                    | "backslash_quote"
                    | "row_security"
                    | "session_replication_role"
                    | "transform_null_equals"
                    | "restrict_nonsystem_relation_kind"
                    | "check_function_bodies"
                    | "icu_validation_level"
                    | "plpgsql.extra_errors"
                    | "plpgsql.extra_warnings"
                    | "DateStyle"
                    | "IntervalStyle"
                    | "extra_float_digits"
                    | "bytea_output"
                    | "TimeZone"
                    | "xmloption"
                    | "xmlbinary"
                    | "client_encoding"
                    | "max_stack_depth"
                    | "composite_type_mismatch"
                    | "array_nulls"
                    | "quote_all_identifiers"
                    | "timezone_abbreviations"
                    | "plan_cache_mode"
                    | "debug_discard_caches"
                    | "search_path"
                    | "log_min_error_statement"
                    | "log_parameter_max_length_on_error"
            )
    }

    fn init(guc: &GucTable) -> Self {
        let inner = guc.inner.borrow();
        let mut search_path_idx = None;
        let mut search_path_val: Rc<str> = Rc::from("");
        let mut discard_caches_idx = None;
        let mut discard_caches_val = 0i64;
        let mut plan_cache_mode_idx = None;
        let mut plan_cache_mode_val = String::new();
        let mut compute_query_id_idx = None;
        let mut track_activities_idx = None;
        let mut compute_qid_val = String::new();
        let mut track_act_val = String::new();
        let mut lock_timeout_idx = None;
        let mut deadlock_timeout_idx = None;
        let mut statement_timeout_idx = None;
        let mut lock_timeout_raw = String::new();
        let mut deadlock_timeout_raw = String::new();
        let mut statement_timeout_raw = String::new();
        let mut commit_delay_idx = None;
        let mut commit_siblings_idx = None;
        let mut commit_delay_raw = String::new();
        let mut commit_siblings_raw = String::new();
        let mut watched = Vec::new();
        for (idx, slot) in inner.slots.iter().enumerate() {
            let name = slot.def.name;
            if name == "search_path" {
                search_path_idx = Some(idx);
                search_path_val = Rc::from(slot.value.as_str());
            } else if name == "debug_discard_caches" {
                discard_caches_idx = Some(idx);
                discard_caches_val = slot.value.parse::<i64>().unwrap_or(0);
            } else if name == "plan_cache_mode" {
                plan_cache_mode_idx = Some(idx);
                plan_cache_mode_val = slot.value.clone();
            } else if name == "compute_query_id" {
                compute_query_id_idx = Some(idx);
                compute_qid_val = slot.value.clone();
            } else if name == "track_activities" {
                track_activities_idx = Some(idx);
                track_act_val = slot.value.clone();
            } else if name == "lock_timeout" {
                lock_timeout_idx = Some(idx);
                lock_timeout_raw = slot.value.clone();
            } else if name == "deadlock_timeout" {
                deadlock_timeout_idx = Some(idx);
                deadlock_timeout_raw = slot.value.clone();
            } else if name == "statement_timeout" {
                statement_timeout_idx = Some(idx);
                statement_timeout_raw = slot.value.clone();
            } else if name == "commit_delay" {
                commit_delay_idx = Some(idx);
                commit_delay_raw = slot.value.clone();
            } else if name == "commit_siblings" {
                commit_siblings_idx = Some(idx);
                commit_siblings_raw = slot.value.clone();
            }
            if Self::is_watched_guc(name) {
                watched.push((idx, slot.value.clone()));
            }
        }
        drop(inner);
        let lock_timeout_ms = crate::guc_derive::int_setting(guc, "lock_timeout").unwrap_or(0).max(0) as u64;
        let deadlock_timeout_ms = crate::guc_derive::int_setting(guc, "deadlock_timeout").unwrap_or(0).max(0) as u64;
        let statement_timeout_ms = crate::guc_derive::int_setting(guc, "statement_timeout").unwrap_or(0).max(0) as u64;
        let commit_delay_us = crate::guc_derive::int_setting(guc, "commit_delay").unwrap_or(0).clamp(0, 100_000) as u32;
        let commit_siblings = crate::guc_derive::int_setting(guc, "commit_siblings").unwrap_or(5).clamp(0, 1_000) as u32;
        let identifies_queries =
            matches!(compute_qid_val.as_str(), "on" | "regress") && track_act_val != "off";
        let last_generation = guc.generation();
        let last_has_placeholders = guc.has_placeholders();
        let last_snapshot = PlanCacheGucSnapshot {
            planner_guc_epoch: 1,
            search_path_raw: Rc::clone(&search_path_val),
            discard_caches: discard_caches_val,
            force_custom_plan: plan_cache_mode_val == "force_custom_plan",
            force_generic_plan: plan_cache_mode_val == "force_generic_plan",
            identifies_queries,
            lock_timeout_ms,
            deadlock_timeout_ms,
            statement_timeout_ms,
            commit_delay_us,
            commit_siblings,
        };
        Self {
            epoch: 1,
            last_generation,
            last_has_placeholders,
            last_snapshot,
            search_path_idx,
            search_path_val,
            discard_caches_idx,
            discard_caches_val,
            plan_cache_mode_idx,
            plan_cache_mode_val,
            compute_query_id_idx,
            track_activities_idx,
            identifies_queries,
            lock_timeout_idx,
            deadlock_timeout_idx,
            statement_timeout_idx,
            lock_timeout_raw,
            deadlock_timeout_raw,
            statement_timeout_raw,
            lock_timeout_ms,
            deadlock_timeout_ms,
            statement_timeout_ms,
            commit_delay_idx,
            commit_siblings_idx,
            commit_delay_raw,
            commit_siblings_raw,
            commit_delay_us,
            commit_siblings,
            watched,
        }
    }

    fn refresh(&mut self, guc: &GucTable) -> PlanCacheGucSnapshot {
        let generation = guc.generation();
        let has_placeholders = guc.has_placeholders();
        if generation == self.last_generation && has_placeholders == self.last_has_placeholders {
            return self.last_snapshot.clone();
        }
        let mut timeout_changed = false;
        let mut commit_tuning_changed = false;
        let (qid_on, act_on) = {
            let inner = guc.inner.borrow();
            let mut changed = false;
            for (idx, cached) in &mut self.watched {
                if let Some(slot) = inner.slots.get(*idx)
                    && slot.value != *cached {
                        cached.clone_from(&slot.value);
                        changed = true;
                    }
            }
            if changed {
                self.epoch = self.epoch.wrapping_add(1);
                if let Some(idx) = self.search_path_idx
                    && let Some(slot) = inner.slots.get(idx) {
                        self.search_path_val = Rc::from(slot.value.as_str());
                    }
                if let Some(idx) = self.discard_caches_idx
                    && let Some(slot) = inner.slots.get(idx) {
                        self.discard_caches_val = slot.value.parse::<i64>().unwrap_or(0);
                    }
                if let Some(idx) = self.plan_cache_mode_idx
                    && let Some(slot) = inner.slots.get(idx) {
                        self.plan_cache_mode_val.clone_from(&slot.value);
                    }
            }
            if let Some(idx) = self.lock_timeout_idx
                && let Some(slot) = inner.slots.get(idx)
                    && slot.value != self.lock_timeout_raw {
                        self.lock_timeout_raw.clone_from(&slot.value);
                        timeout_changed = true;
                    }
            if let Some(idx) = self.deadlock_timeout_idx
                && let Some(slot) = inner.slots.get(idx)
                    && slot.value != self.deadlock_timeout_raw {
                        self.deadlock_timeout_raw.clone_from(&slot.value);
                        timeout_changed = true;
                    }
            if let Some(idx) = self.statement_timeout_idx
                && let Some(slot) = inner.slots.get(idx)
                    && slot.value != self.statement_timeout_raw {
                        self.statement_timeout_raw.clone_from(&slot.value);
                        timeout_changed = true;
                    }
            if let Some(idx) = self.commit_delay_idx
                && let Some(slot) = inner.slots.get(idx)
                    && slot.value != self.commit_delay_raw {
                        self.commit_delay_raw.clone_from(&slot.value);
                        commit_tuning_changed = true;
                    }
            if let Some(idx) = self.commit_siblings_idx
                && let Some(slot) = inner.slots.get(idx)
                    && slot.value != self.commit_siblings_raw {
                        self.commit_siblings_raw.clone_from(&slot.value);
                        commit_tuning_changed = true;
                    }
            let qid_on = self
                .compute_query_id_idx
                .and_then(|i| inner.slots.get(i))
                .is_some_and(|s| matches!(s.value.as_str(), "on" | "regress"));
            let act_on = self
                .track_activities_idx
                .and_then(|i| inner.slots.get(i))
                .is_none_or(|s| s.value != "off");
            (qid_on, act_on)
        };
        if timeout_changed {
            self.lock_timeout_ms = crate::guc_derive::int_setting(guc, "lock_timeout").unwrap_or(0).max(0) as u64;
            self.deadlock_timeout_ms = crate::guc_derive::int_setting(guc, "deadlock_timeout").unwrap_or(0).max(0) as u64;
            self.statement_timeout_ms = crate::guc_derive::int_setting(guc, "statement_timeout").unwrap_or(0).max(0) as u64;
        }
        if commit_tuning_changed {
            self.commit_delay_us = crate::guc_derive::int_setting(guc, "commit_delay").unwrap_or(0).clamp(0, 100_000) as u32;
            self.commit_siblings = crate::guc_derive::int_setting(guc, "commit_siblings").unwrap_or(5).clamp(0, 1_000) as u32;
        }
        self.identifies_queries = qid_on && act_on;
        self.last_generation = generation;
        self.last_has_placeholders = has_placeholders;
        self.last_snapshot = PlanCacheGucSnapshot {
            planner_guc_epoch: self.epoch,
            search_path_raw: Rc::clone(&self.search_path_val),
            discard_caches: self.discard_caches_val,
            force_custom_plan: self.plan_cache_mode_val == "force_custom_plan",
            force_generic_plan: self.plan_cache_mode_val == "force_generic_plan",
            identifies_queries: self.identifies_queries,
            lock_timeout_ms: self.lock_timeout_ms,
            deadlock_timeout_ms: self.deadlock_timeout_ms,
            statement_timeout_ms: self.statement_timeout_ms,
            commit_delay_us: self.commit_delay_us,
            commit_siblings: self.commit_siblings,
        };
        self.last_snapshot.clone()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PlanCacheGucSnapshot {
    pub(crate) planner_guc_epoch: u64,
    pub(crate) search_path_raw: Rc<str>,
    pub(crate) discard_caches: i64,
    pub(crate) force_custom_plan: bool,
    pub(crate) force_generic_plan: bool,
    pub(crate) identifies_queries: bool,
    pub(crate) lock_timeout_ms: u64,
    pub(crate) deadlock_timeout_ms: u64,
    pub(crate) statement_timeout_ms: u64,
    pub(crate) commit_delay_us: u32,
    pub(crate) commit_siblings: u32,
}

impl PlanCacheGucSnapshot {
    pub(crate) fn commit_tuning(&self) -> pgarbor_core::group_commit::CommitTuning {
        pgarbor_core::group_commit::CommitTuning {
            delay_us: self.commit_delay_us,
            siblings: self.commit_siblings,
        }
    }
    pub(crate) fn plan_cache_mode(&self) -> &'static str {
        if self.force_generic_plan {
            "force_generic_plan"
        } else if self.force_custom_plan {
            "force_custom_plan"
        } else {
            "auto"
        }
    }

    pub(crate) fn wait_limits(&self) -> pgarbor_core::WaitLimits {
        let statement_deadline = if self.statement_timeout_ms == 0 {
            None
        } else {
            pgarbor_common::time::Instant::now()
                .checked_add(std::time::Duration::from_millis(self.statement_timeout_ms))
        };
        pgarbor_core::WaitLimits {
            lock_timeout_ms: self.lock_timeout_ms,
            deadlock_timeout_ms: self.deadlock_timeout_ms,
            statement_deadline,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct SessionPlanCache {
    pub(super) simple: HashMap<String, (u64, Rc<SimpleCacheEntry>)>,
    pub(super) extended: HashMap<String, Vec<(u64, u64, Rc<ExtendedCacheEntry>)>>,
    guc: Option<TrackedGucState>,
    pub(super) env_guc_epoch: Option<u64>,
    tick: u64,
    pub(super) masking: Option<Rc<pgarbor_exec::context::MaskConfig>>,
    pub(super) hits: u64,
    pub(super) misses: u64,
}

impl SessionPlanCache {
    pub(super) fn total_len(&self) -> usize {
        self.simple.len() + self.extended.values().map(Vec::len).sum::<usize>()
    }

    pub(super) fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    pub(super) fn evict_one_lru(&mut self) {
        let mut oldest_simple: Option<(String, u64)> = None;
        for (k, (last_used, _)) in &self.simple {
            if oldest_simple.as_ref().is_none_or(|(_, t)| *last_used < *t) {
                oldest_simple = Some((k.clone(), *last_used));
            }
        }
        let mut oldest_ext: Option<(String, usize, u64)> = None;
        for (k, entries) in &self.extended {
            for (idx, (last_used, _, _)) in entries.iter().enumerate() {
                if oldest_ext.as_ref().is_none_or(|(_, _, t)| *last_used < *t) {
                    oldest_ext = Some((k.clone(), idx, *last_used));
                }
            }
        }
        match (oldest_simple, oldest_ext) {
            (Some((sk, st)), Some((_, _, et))) if st <= et => {
                self.simple.remove(&sk);
            }
            (Some((sk, _)), None) => {
                self.simple.remove(&sk);
            }
            (_, Some((ek, idx, _))) => {
                if let Some(entries) = self.extended.get_mut(&ek) {
                    if idx < entries.len() {
                        entries.swap_remove(idx);
                    }
                    if entries.is_empty() {
                        self.extended.remove(&ek);
                    }
                }
            }
            (None, None) => {}
        }
    }

    pub(super) fn guc_snapshot(&mut self, guc: &GucTable) -> PlanCacheGucSnapshot {
        let state = self.guc.get_or_insert_with(|| TrackedGucState::init(guc));
        state.refresh(guc)
    }
}

thread_local! {
    pub(super) static SESSION_PLAN_CACHES: RefCell<HashMap<usize, SessionPlanCache>> = RefCell::new(HashMap::new());
}

/// Returns the static command name if `stmt` is eligible for the session plan cache (read-only
/// `SELECT` or single-table `INSERT`/`UPDATE`/`DELETE` with no role-dependent rewrite, no temp
/// relations, and no rewrite rules).
pub(crate) fn cacheable_command_name(
    stmt: &BoundStatement,
    env: &CatalogEnv,
    deps: &PlanDeps,
    depends_on_role: bool,
) -> Option<&'static str> {
    if depends_on_role {
        return None;
    }
    let snap = env.snapshot();
    if deps
        .relations
        .iter()
        .any(|oid| snap.relation(*oid).is_some_and(|r| r.persistence == Persistence::Temp))
    {
        return None;
    }
    let target_is_temp = |oid| snap.relation(oid).is_some_and(|r| r.persistence == Persistence::Temp);
    match stmt {
        BoundStatement::Query(_) => Some("SELECT"),
        BoundStatement::Insert(i) if !target_is_temp(i.target.oid) => Some("INSERT"),
        BoundStatement::Update(u) if !target_is_temp(u.target.oid) => Some("UPDATE"),
        BoundStatement::Delete(d) if !target_is_temp(d.target.oid) => Some("DELETE"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracked_guc_state_tracks_generation_and_placeholders() {
        let guc = GucTable::new(true);
        let mut tracked = TrackedGucState::init(&guc);
        let s0 = tracked.refresh(&guc);
        assert_eq!(s0.planner_guc_epoch, 1);
        assert_eq!(s0.plan_cache_mode(), "auto");
        assert!(!tracked.last_has_placeholders);

        // Unchanged generation reuses snapshot directly without bumping epoch.
        let s1 = tracked.refresh(&guc);
        assert_eq!(s1.planner_guc_epoch, 1);
        assert!(Rc::ptr_eq(&s0.search_path_raw, &s1.search_path_raw));

        // Mutating plan_cache_mode bumps generation and epoch immediately.
        guc.set("plan_cache_mode", &["force_generic_plan".to_string()], crate::guc::GucScope::Session)
            .expect("set mode");
        let s2 = tracked.refresh(&guc);
        assert_eq!(s2.planner_guc_epoch, 2);
        assert_eq!(s2.plan_cache_mode(), "force_generic_plan");

        // Mutating track_activities updates identifies_queries even though it is not a watched planner GUC.
        guc.set("compute_query_id", &["on".to_string()], crate::guc::GucScope::Session)
            .expect("set qid");
        assert!(tracked.refresh(&guc).identifies_queries);
        guc.set("track_activities", &["off".to_string()], crate::guc::GucScope::Session)
            .expect("set track off");
        assert!(!tracked.refresh(&guc).identifies_queries);

        // Defining a custom placeholder updates last_has_placeholders without bumping planner epoch.
        let epoch_before = tracked.refresh(&guc).planner_guc_epoch;
        guc.set("custom.flag", &["on".to_string()], crate::guc::GucScope::Session)
            .expect("set placeholder");
        let s3 = tracked.refresh(&guc);
        assert!(tracked.last_has_placeholders);
        assert_eq!(s3.planner_guc_epoch, epoch_before);
    }
}
