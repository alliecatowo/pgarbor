//! Thread-local caches for GUC-derived contexts (`TxnOptions`, `IoConfig`, `PlanOptions`,
//! `SearchPath`, and static env flags), split from [`super`].
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock, Weak};

use pgarbor_catalog::{CatalogEnv, SearchPath};
use pgarbor_common::{Result, Severity};
use pgarbor_core::{SessionHandle, SessionShared, TxnOptions};
use pgarbor_plan::PlanOptions;
use pgarbor_types::IoConfig;

use crate::guc::{GucInner, GucTable};
use crate::guc_derive;

const TXN_GUC_NAMES: [&str; 3] = [
    "default_transaction_isolation",
    "default_transaction_read_only",
    "default_transaction_deferrable",
];

const IO_GUC_NAMES: [&str; 14] = [
    "DateStyle",
    "IntervalStyle",
    "extra_float_digits",
    "bytea_output",
    "TimeZone",
    "xmloption",
    "xmlbinary",
    "client_encoding",
    "server_encoding",
    "max_stack_depth",
    "composite_type_mismatch",
    "array_nulls",
    "quote_all_identifiers",
    "timezone_abbreviations",
];

const ENV_GUC_NAMES: [&str; 7] = [
    "row_security",
    "session_replication_role",
    "restrict_nonsystem_relation_kind",
    "check_function_bodies",
    "standard_conforming_strings",
    "escape_string_warning",
    "icu_validation_level",
];

const PLAN_GUC_NAMES: [&str; 43] = [
    "enable_seqscan",
    "enable_indexscan",
    "enable_self_join_elimination",
    "enable_indexonlyscan",
    "enable_bitmapscan",
    "enable_tidscan",
    "enable_hashjoin",
    "enable_mergejoin",
    "enable_nestloop",
    "enable_hashagg",
    "enable_sort",
    "enable_incremental_sort",
    "enable_presorted_aggregate",
    "enable_group_by_reordering",
    "enable_distinct_reordering",
    "enable_material",
    "enable_memoize",
    "from_collapse_limit",
    "join_collapse_limit",
    "geqo",
    "geqo_threshold",
    "enable_partition_pruning",
    "enable_partitionwise_join",
    "enable_partitionwise_aggregate",
    "constraint_exclusion",
    "work_mem",
    "hash_mem_multiplier",
    "debug_parallel_query",
    "max_parallel_workers_per_gather",
    "parallel_setup_cost",
    "parallel_tuple_cost",
    "min_parallel_table_scan_size",
    "min_parallel_index_scan_size",
    "enable_parallel_hash",
    "enable_gathermerge",
    "parallel_leader_participation", "enable_parallel_append",
    "seq_page_cost", "random_page_cost", "effective_cache_size", "cpu_tuple_cost", "cpu_index_tuple_cost", "cpu_operator_cost",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct StaticEnvGucs {
    pub(super) row_security: bool,
    pub(super) replica_role: bool,
    pub(super) restricted_kinds: (bool, bool),
    pub(super) check_function_bodies: bool,
    pub(super) standard_strings: bool,
    pub(super) escape_string_warning: bool,
    pub(super) icu_validation_level: Option<Severity>,
}

struct GucDerivedDefaults {
    slot_count: usize,
    txn_slots: [usize; 3],
    txn_raw: [String; 3],
    txn_val: TxnOptions,
    io_slots: [usize; 14],
    io_raw: [String; 14],
    io_val: IoConfig,
    env_slots: [usize; 7],
    env_raw: [String; 7],
    env_val: StaticEnvGucs,
    plan_slots: [usize; 43],
    plan_raw: [String; 43],
    plan_val: PlanOptions,
    search_path_slot: usize,
    search_path_raw: String,
    search_path_val: SearchPath,
    transform_null_slot: usize,
    transform_null_raw: String,
    transform_null_val: bool,
    track_counts_slot: usize,
    track_counts_raw: String,
    track_counts_val: bool,
}

fn find_slot_indices<const N: usize>(inner: &GucInner, names: &[&str; N]) -> Option<[usize; N]> {
    let mut out = [0usize; N];
    for (i, &name) in names.iter().enumerate() {
        out[i] = inner.slots.iter().position(|s| s.def.name == name)?;
    }
    Some(out)
}

fn raw_values<const N: usize>(inner: &GucInner, slots: &[usize; N]) -> [String; N] {
    std::array::from_fn(|i| inner.slots[slots[i]].value.clone())
}

fn slots_match<const N: usize>(inner: &GucInner, slots: &[usize; N], expected: &[String; N]) -> bool {
    slots.iter().zip(expected.iter()).all(|(&idx, raw)| inner.slots[idx].value == *raw)
}

fn slots_match_names<const N: usize>(inner: &GucInner, slots: &[usize; N], names: &[&str; N]) -> bool {
    slots.iter().zip(names.iter()).all(|(&idx, &name)| {
        inner.slots.get(idx).is_some_and(|s| s.def.name == name)
    })
}

pub(super) fn derive_static_env(guc: &GucTable) -> Result<StaticEnvGucs> {
    Ok(StaticEnvGucs {
        row_security: guc_derive::row_security(guc)?,
        replica_role: guc_derive::replica_role(guc)?,
        restricted_kinds: guc_derive::restricted_kinds(guc)?,
        check_function_bodies: guc_derive::check_function_bodies(guc)?,
        standard_strings: guc_derive::standard_conforming_strings(guc)?,
        escape_string_warning: guc_derive::escape_string_warning(guc)?,
        icu_validation_level: guc_derive::icu_validation_level(guc)?,
    })
}

fn guc_defaults() -> Option<&'static GucDerivedDefaults> {
    static DEFAULTS: OnceLock<Option<GucDerivedDefaults>> = OnceLock::new();
    DEFAULTS
        .get_or_init(|| {
            let guc = GucTable::new(true);
            let inner = guc.inner.borrow();
            let slot_count = inner.slots.len();
            let txn_slots = find_slot_indices(&inner, &TXN_GUC_NAMES)?;
            let io_slots = find_slot_indices(&inner, &IO_GUC_NAMES)?;
            let env_slots = find_slot_indices(&inner, &ENV_GUC_NAMES)?;
            let plan_slots = find_slot_indices(&inner, &PLAN_GUC_NAMES)?;
            let search_path_slot = inner.slots.iter().position(|s| s.def.name == "search_path")?;
            let transform_null_slot = inner.slots.iter().position(|s| s.def.name == "transform_null_equals")?;
            let track_counts_slot = inner.slots.iter().position(|s| s.def.name == "track_counts")?;
            let txn_raw = raw_values(&inner, &txn_slots);
            let io_raw = raw_values(&inner, &io_slots);
            let env_raw = raw_values(&inner, &env_slots);
            let plan_raw = raw_values(&inner, &plan_slots);
            let search_path_raw = inner.slots[search_path_slot].value.clone();
            let transform_null_raw = inner.slots[transform_null_slot].value.clone();
            let track_counts_raw = inner.slots[track_counts_slot].value.clone();
            drop(inner);

            let txn_val = guc_derive::txn_defaults(&guc).ok()?;
            let io_val = guc_derive::io_config(&guc).ok()?;
            let env_val = derive_static_env(&guc).ok()?;
            let mut plan_val = guc_derive::plan_options(&guc).ok()?;
            plan_val.io_config = IoConfig::default();
            let search_path_val = guc_derive::search_path(&guc).ok()?;
            let transform_null_val = guc_derive::transform_null_equals(&guc).ok()?;
            let track_counts_val = track_counts_raw != "off";

            Some(GucDerivedDefaults {
                slot_count,
                txn_slots,
                txn_raw,
                txn_val,
                io_slots,
                io_raw,
                io_val,
                env_slots,
                env_raw,
                env_val,
                plan_slots,
                plan_raw,
                plan_val,
                search_path_slot,
                search_path_raw,
                search_path_val,
                transform_null_slot,
                transform_null_raw,
                transform_null_val,
                track_counts_slot,
                track_counts_raw,
                track_counts_val,
            })
        })
        .as_ref()
}

struct DerivedGucCache {
    owner: Weak<SessionShared>,
    txn: Option<([String; 3], TxnOptions)>,
    io: Option<([String; 14], IoConfig)>,
    env: Option<([String; 7], StaticEnvGucs)>,
    plan: Option<([String; 43], PlanOptions)>,
    search_path: Option<(String, SearchPath)>,
    transform_null: Option<(String, bool)>,
    track_counts: Option<(String, bool)>,
}

thread_local! {
    static DERIVED_GUC_CACHES: RefCell<HashMap<usize, DerivedGucCache>> = RefCell::new(HashMap::new());
}

fn with_derived_cache<R>(handle: &SessionHandle, f: impl FnOnce(&mut DerivedGucCache) -> R) -> R {
    let key = Arc::as_ptr(handle.shared()) as usize;
    DERIVED_GUC_CACHES.with(|caches| {
        let mut map = caches.borrow_mut();
        let needs_reset = map
            .get(&key)
            .is_some_and(|e| e.owner.strong_count() == 0 || !std::ptr::eq(e.owner.as_ptr(), Arc::as_ptr(handle.shared())));
        if needs_reset {
            map.remove(&key);
        }
        if !map.contains_key(&key) && map.len() >= 32 {
            map.retain(|_, e| e.owner.strong_count() > 0);
        }
        let entry = map.entry(key).or_insert_with(|| DerivedGucCache {
            owner: Arc::downgrade(handle.shared()),
            txn: None,
            io: None,
            env: None,
            plan: None,
            search_path: None,
            transform_null: None,
            track_counts: None,
        });
        f(entry)
    })
}

/// Cached `guc_derive::txn_defaults`, checking the 3 raw slot strings directly in one `RefCell`
/// borrow with a zero-allocation boot-default fast path.
pub(crate) fn cached_txn_defaults(handle: &SessionHandle, guc: &GucTable) -> Result<TxnOptions> {
    let Some(d) = guc_defaults() else {
        return guc_derive::txn_defaults(guc);
    };
    {
        let inner = guc.inner.borrow();
        if inner.slots.len() != d.slot_count {
            drop(inner);
            return guc_derive::txn_defaults(guc);
        }
        debug_assert!(slots_match_names(&inner, &d.txn_slots, &TXN_GUC_NAMES));
        if slots_match(&inner, &d.txn_slots, &d.txn_raw) {
            return Ok(d.txn_val.clone());
        }
        if let Some(hit) = with_derived_cache(handle, |c| {
            c.txn.as_ref().and_then(|(raw, val)| slots_match(&inner, &d.txn_slots, raw).then(|| val.clone()))
        }) {
            return Ok(hit);
        }
    }
    let val = guc_derive::txn_defaults(guc)?;
    let raw = {
        let inner = guc.inner.borrow();
        raw_values(&inner, &d.txn_slots)
    };
    with_derived_cache(handle, |c| c.txn = Some((raw, val.clone())));
    Ok(val)
}

/// Cached `guc_derive::io_config`, checking the 14 raw slot strings directly with a
/// zero-allocation boot-default fast path.
pub(crate) fn cached_io_config(handle: &SessionHandle, guc: &GucTable) -> Result<IoConfig> {
    let Some(d) = guc_defaults() else {
        return guc_derive::io_config(guc);
    };
    {
        let inner = guc.inner.borrow();
        if inner.slots.len() != d.slot_count {
            drop(inner);
            return guc_derive::io_config(guc);
        }
        debug_assert!(slots_match_names(&inner, &d.io_slots, &IO_GUC_NAMES));
        if slots_match(&inner, &d.io_slots, &d.io_raw) {
            return Ok(d.io_val.clone());
        }
        if let Some(hit) = with_derived_cache(handle, |c| {
            c.io.as_ref().and_then(|(raw, val)| slots_match(&inner, &d.io_slots, raw).then(|| val.clone()))
        }) {
            return Ok(hit);
        }
    }
    let val = guc_derive::io_config(guc)?;
    let raw = {
        let inner = guc.inner.borrow();
        raw_values(&inner, &d.io_slots)
    };
    with_derived_cache(handle, |c| c.io = Some((raw, val.clone())));
    Ok(val)
}

pub(super) fn cached_static_env(handle: &SessionHandle, guc: &GucTable) -> Result<StaticEnvGucs> {
    let Some(d) = guc_defaults() else {
        return derive_static_env(guc);
    };
    {
        let inner = guc.inner.borrow();
        if inner.slots.len() != d.slot_count {
            drop(inner);
            return derive_static_env(guc);
        }
        debug_assert!(slots_match_names(&inner, &d.env_slots, &ENV_GUC_NAMES));
        if slots_match(&inner, &d.env_slots, &d.env_raw) {
            return Ok(d.env_val);
        }
        if let Some(hit) = with_derived_cache(handle, |c| {
            c.env.as_ref().and_then(|(raw, val)| slots_match(&inner, &d.env_slots, raw).then_some(*val))
        }) {
            return Ok(hit);
        }
    }
    let val = derive_static_env(guc)?;
    let raw = {
        let inner = guc.inner.borrow();
        raw_values(&inner, &d.env_slots)
    };
    with_derived_cache(handle, |c| c.env = Some((raw, val)));
    Ok(val)
}

pub(super) fn cached_search_path(handle: &SessionHandle, guc: &GucTable) -> Result<SearchPath> {
    let Some(d) = guc_defaults() else {
        return guc_derive::search_path(guc);
    };
    {
        let inner = guc.inner.borrow();
        if inner.slots.len() != d.slot_count {
            drop(inner);
            return guc_derive::search_path(guc);
        }
        debug_assert_eq!(inner.slots[d.search_path_slot].def.name, "search_path");
        let cur = &inner.slots[d.search_path_slot].value;
        if *cur == d.search_path_raw {
            return Ok(d.search_path_val.clone());
        }
        if let Some(hit) = with_derived_cache(handle, |c| {
            c.search_path.as_ref().and_then(|(raw, val)| (*cur == *raw).then(|| val.clone()))
        }) {
            return Ok(hit);
        }
    }
    let val = guc_derive::search_path(guc)?;
    let raw = guc.inner.borrow().slots[d.search_path_slot].value.clone();
    with_derived_cache(handle, |c| c.search_path = Some((raw, val.clone())));
    Ok(val)
}

pub(super) fn cached_transform_null_equals(handle: &SessionHandle, guc: &GucTable) -> Result<bool> {
    let Some(d) = guc_defaults() else {
        return guc_derive::transform_null_equals(guc);
    };
    {
        let inner = guc.inner.borrow();
        if inner.slots.len() != d.slot_count {
            drop(inner);
            return guc_derive::transform_null_equals(guc);
        }
        debug_assert_eq!(inner.slots[d.transform_null_slot].def.name, "transform_null_equals");
        let cur = &inner.slots[d.transform_null_slot].value;
        if *cur == d.transform_null_raw {
            return Ok(d.transform_null_val);
        }
        if let Some(hit) = with_derived_cache(handle, |c| {
            c.transform_null.as_ref().and_then(|(raw, val)| (*cur == *raw).then_some(*val))
        }) {
            return Ok(hit);
        }
    }
    let val = guc_derive::transform_null_equals(guc)?;
    let raw = guc.inner.borrow().slots[d.transform_null_slot].value.clone();
    with_derived_cache(handle, |c| c.transform_null = Some((raw, val)));
    Ok(val)
}

pub(super) fn cached_plpgsql_extra_checks(_handle: &SessionHandle, guc: &GucTable) -> (u8, u8) {
    // `plpgsql.extra_errors` and `plpgsql.extra_warnings` are placeholder GUCs, never built-in
    // slots, so a session without placeholders always has empty extra-check masks `(0, 0)`.
    if !guc.has_placeholders() {
        return (0, 0);
    }
    (
        guc_derive::plpgsql_extra_checks(guc, "plpgsql.extra_errors"),
        guc_derive::plpgsql_extra_checks(guc, "plpgsql.extra_warnings"),
    )
}

pub(super) fn cached_track_counts(handle: &SessionHandle, guc: &GucTable) -> bool {
    let Some(d) = guc_defaults() else {
        return guc.show("track_counts").map_or(true, |v| v != "off");
    };
    let inner = guc.inner.borrow();
    if inner.slots.len() != d.slot_count {
        drop(inner);
        return guc.show("track_counts").map_or(true, |v| v != "off");
    }
    debug_assert_eq!(inner.slots[d.track_counts_slot].def.name, "track_counts");
    let cur = &inner.slots[d.track_counts_slot].value;
    if *cur == d.track_counts_raw {
        return d.track_counts_val;
    }
    if let Some(hit) = with_derived_cache(handle, |c| {
        c.track_counts.as_ref().and_then(|(raw, val)| (*cur == *raw).then_some(*val))
    }) {
        return hit;
    }
    let val = cur != "off";
    let raw = cur.clone();
    with_derived_cache(handle, |c| c.track_counts = Some((raw, val)));
    val
}

pub(super) fn cached_plan_options(handle: &SessionHandle, guc: &GucTable) -> Result<PlanOptions> {
    let Some(d) = guc_defaults() else {
        return guc_derive::plan_options(guc);
    };
    let io_config = cached_io_config(handle, guc)?;
    {
        let inner = guc.inner.borrow();
        if inner.slots.len() != d.slot_count {
            drop(inner);
            return guc_derive::plan_options(guc);
        }
        debug_assert!(slots_match_names(&inner, &d.plan_slots, &PLAN_GUC_NAMES));
        if slots_match(&inner, &d.plan_slots, &d.plan_raw) {
            let mut opts = d.plan_val.clone();
            opts.io_config = io_config;
            return Ok(opts);
        }
        if let Some(mut hit) = with_derived_cache(handle, |c| {
            c.plan.as_ref().and_then(|(raw, val)| slots_match(&inner, &d.plan_slots, raw).then(|| val.clone()))
        }) {
            hit.io_config = io_config;
            return Ok(hit);
        }
    }
    let mut val = guc_derive::plan_options(guc)?;
    val.io_config = IoConfig::default();
    let raw = {
        let inner = guc.inner.borrow();
        raw_values(&inner, &d.plan_slots)
    };
    with_derived_cache(handle, |c| c.plan = Some((raw, val.clone())));
    val.io_config = io_config;
    Ok(val)
}

pub(super) fn apply_env_gucs(env: CatalogEnv, gucs: StaticEnvGucs, io: IoConfig, xchecks_errors: u8, xchecks_warnings: u8) -> CatalogEnv {
    env.with_row_security(gucs.row_security)
        .with_replica_role(gucs.replica_role)
        .with_restricted_kinds(gucs.restricted_kinds)
        .with_check_function_bodies(gucs.check_function_bodies)
        .with_standard_strings(gucs.standard_strings)
        .with_escape_string_warning(gucs.escape_string_warning)
        .with_icu_validation_level(gucs.icu_validation_level)
        .with_io_config(io)
        .with_plpgsql_extra_checks(xchecks_errors, xchecks_warnings)
}
