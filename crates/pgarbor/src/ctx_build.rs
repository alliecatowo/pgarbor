//! Assembly of the per-statement contexts of the lower layers (lease API-09, north-star). Pure
//! plumbing over `Session` fields; this is where the borrow-splitting happens.
//!
//! ## `refresh_env` - statement start protocol (catalog contract, "Transactions, concurrency and
//! invalidation")
//! 1. If the session has no live transaction snapshot (utility statement before `begin_statement`)
//!    reuse `self.env` when present.
//! 2. Else `snap = db.catalog_cache.snapshot(&txn.kv(..))` (one point read of `cat:version`; an
//!    unbootstrapped branch is bootstrapped first: `Session::ensure_bootstrapped` (bootstrap.rs)).
//! 3. If `self.env` exists and `snap.ptr_eq(env.snapshot())` and the search_path/user did not change:
//!    keep it. Otherwise rebuild: `CatalogEnv::new(snap, &guc_derive::search_path(&guc)?, user_oid)` then
//!    `.with_session(session_user_oid, database_oid)`; if the snapshot changed, run
//!    `catalog::invalidation::diff(old, new)` and mark prepared statements for revalidation
//!    (`prepared::PreparedStore::note_invalidation`).
//!
//! ## Context builders
//! * [`Session::bind_context`]: `BindContext{env, session: BindSession{database}, io_config, statement_timestamp
//!   = current transaction start (timestamptz us, see `txn_timestamp`), declared_params}`.
//! * [`Session::plan_context`]: `PlanContext{env, param_types, param_values, options: guc_derive::plan_options,
//!   rows_written: the counters of the transaction (amendment pgarbor-plan-live-sizes)}`.
//! * [`Session::with_exec`]: builds `ExecContext` and runs the closure. Inside: `let Session { txn, guc,
//!   rng, prepared, db, .. } = self;` (split borrows), `let mut kv = txn.kv(command)`,
//!   `kv.set_no_key_update(false)`, `SessionEnv::new(env, io_config, guc, &services, rng, statement_ts, txn_ts)`
//!   with `services = engine_info::SessionServices::new(..)`, `se.params/param_types` set, then
//!   `ExecContext::new(&mut kv, se)`; after the closure copies `cx.se.take_notices()` into the
//!   returned `Executed.notices` and, if `cx.stmt.catalog_changed`, replaces `self.env` with `cx.se.env`.
//! * [`Session::column_infos`]: `ColumnDesc`/`OutputColumn` -> `ColumnInfo` (adds `type_len` from
//!   `env`'s `TypeInfo`: `CatalogEnv::type_info(oid)`; typmod from the column type; table/attnum from the
//!   descriptor).
//! * [`Session::txn_timestamp`]/[`Session::statement_timestamp`]: timestamptz microseconds since
//!   2000-01-01 UTC: transaction start = captured when the core transaction starts (store it in the
//!   `Session`... derive from `Txn`'s start time `started_unix_us` via activity `xact_start_us`);
//!   statement = now at statement start. (`now()` must be stable inside a transaction.)
use pgarbor_exec::error::is_catalog_retry;
use pgarbor_core::attempt::Basis;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock, Weak};
use pgarbor_sql::printer::SqlPrinter;
use pgarbor_common::time::{SystemTime, UNIX_EPOCH};

use pgarbor_catalog::model::stats::RowsWritten;
use pgarbor_catalog::{invalidation, CatalogEnv, CatalogSnapshot, CatalogVersion, SearchPath};
use pgarbor_common::{PgError, Result, Severity};
use pgarbor_core::{SessionHandle, SessionShared, TxnOptions};
use pgarbor_exec::{ExecContext, SessionEnv};
use pgarbor_plan::inline::FunctionInlining;
use pgarbor_plan::plan::ColumnDesc;
use pgarbor_plan::{PlanContext, PlanOptions};
use pgarbor_sql::{BindContext, BindSession};
use pgarbor_types::registry::base_type_and_typmod;
use pgarbor_types::{Datum, IoConfig, TypeEnv, TypeId};

use crate::engine_info::SessionServices;
use crate::guc::{GucInner, GucTable};
use crate::guc_derive;
use crate::session::Session;
use crate::types::ColumnInfo;

/// Microseconds from 1970-01-01 to 2000-01-01 (the timestamptz epoch offset).
const PG_EPOCH_OFFSET_US: i64 = 946_684_800_000_000;

const TXN_GUC_NAMES: [&str; 3] = [
    "default_transaction_isolation",
    "default_transaction_read_only",
    "default_transaction_deferrable",
];

const IO_GUC_NAMES: [&str; 11] = [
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
struct StaticEnvGucs {
    row_security: bool,
    replica_role: bool,
    restricted_kinds: (bool, bool),
    check_function_bodies: bool,
    standard_strings: bool,
    escape_string_warning: bool,
    icu_validation_level: Option<Severity>,
}

struct GucDerivedDefaults {
    slot_count: usize,
    txn_slots: [usize; 3],
    txn_raw: [String; 3],
    txn_val: TxnOptions,
    io_slots: [usize; 11],
    io_raw: [String; 11],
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

fn derive_static_env(guc: &GucTable) -> Result<StaticEnvGucs> {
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
    io: Option<([String; 11], IoConfig)>,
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

/// Cached `guc_derive::io_config`, checking the 11 raw slot strings directly with a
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

fn cached_static_env(handle: &SessionHandle, guc: &GucTable) -> Result<StaticEnvGucs> {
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

fn cached_search_path(handle: &SessionHandle, guc: &GucTable) -> Result<SearchPath> {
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

fn cached_transform_null_equals(handle: &SessionHandle, guc: &GucTable) -> Result<bool> {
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

fn cached_plpgsql_extra_checks(_handle: &SessionHandle, guc: &GucTable) -> (u8, u8) {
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

fn cached_track_counts(handle: &SessionHandle, guc: &GucTable) -> bool {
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

fn cached_plan_options(handle: &SessionHandle, guc: &GucTable) -> Result<PlanOptions> {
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

fn apply_env_gucs(env: CatalogEnv, gucs: StaticEnvGucs, io: IoConfig, xchecks_errors: u8, xchecks_warnings: u8) -> CatalogEnv {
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

/// What `with_exec` hands back besides the closure's value.
// CONTRACT
#[derive(Debug, Default)]
pub struct ExecSideEffects {
    pub notices: Vec<PgError>,
    pub catalog_changed: bool,
}

/// Wall clock as timestamptz microseconds since 2000-01-01 UTC (`statement_timestamp()` source).
pub(crate) fn now_pg_us() -> Result<i64> {
    let since_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| PgError::internal("system clock is set before 1970-01-01"))?;
    let us = i64::try_from(since_unix.as_micros()).map_err(|_| PgError::internal("system clock out of range"))?;
    us.checked_sub(PG_EPOCH_OFFSET_US).ok_or_else(|| PgError::internal("system clock out of range"))
}

/// `ColumnDesc`s -> `ColumnInfo`s (module docs, [`Session::column_infos`]). The type length comes from
/// the type registry of `env`; an unknown type OID is an internal error (PG: `cache lookup failed for
/// type %u`, XX000).
fn columns_to_infos(env: &CatalogEnv, cols: &[ColumnDesc]) -> Result<Vec<ColumnInfo>> {
    let mut out = Vec::with_capacity(cols.len());
    for c in cols {
        // PG `SendRowDescriptionMessage`: a domain-typed column is described by its base type and typmod.
        let (oid, type_mod) = base_type_and_typmod(env, c.type_id.oid, c.type_id.typmod);
        // The typmod of an anonymous record is internal (`anon_record`); PostgreSQL reports -1.
        let record = matches!(oid, pgarbor_types::oids::RECORD | pgarbor_types::oids::RECORD_ARRAY);
        let (type_mod, record_shape) = if record { (-1, type_mod) } else { (type_mod, -1) };
        let info = env
            .type_info(oid)
            .ok_or_else(|| PgError::internal(format!("cache lookup failed for type {oid}")))?;
        out.push(ColumnInfo {
            name: c.name.clone(),
            type_oid: oid,
            type_mod,
            type_len: info.len,
            table_oid: c.table_oid,
            column_attnum: c.column_attnum,
            record_shape,
        });
    }
    Ok(out)
}

/// Read-only KV/`ExecTxn` stub for plan-time immutable PL/pgSQL evaluation. Fails closed on any
/// storage read, write, lock, sequence, or subtransaction call so a function that touches state
/// cleanly defers to run-time execution.
struct PlanTimeKv;

fn plan_time_err() -> PgError {
    PgError::new(
        pgarbor_common::SqlState::READ_ONLY_SQL_TRANSACTION,
        "cannot access database state during plan-time PL/pgSQL evaluation",
    )
}

impl pgarbor_common::KvRead for PlanTimeKv {
    fn get(&self, _key: &[u8]) -> Result<Option<Vec<u8>>> {
        Err(plan_time_err())
    }

    fn scan<'a>(
        &'a self,
        _lower: std::ops::Bound<&[u8]>,
        _upper: std::ops::Bound<&[u8]>,
    ) -> Result<pgarbor_common::KvIter<'a>> {
        Err(plan_time_err())
    }
}

impl pgarbor_common::KvWrite for PlanTimeKv {
    fn put(&mut self, _key: &[u8], _value: &[u8]) -> Result<()> {
        Err(plan_time_err())
    }

    fn delete(&mut self, _key: &[u8]) -> Result<bool> {
        Err(plan_time_err())
    }
}

impl pgarbor_exec::txn::ExecTxn for PlanTimeKv {
    fn txn_id(&self) -> u64 { 0 }
    fn isolation(&self) -> pgarbor_core::IsolationLevel { pgarbor_core::IsolationLevel::ReadCommitted }
    fn is_read_only(&self) -> bool { true }
    fn check_interrupts(&self) -> Result<()> { Ok(()) }
    fn check_writable(&self, _command: &str) -> Result<()> { Err(plan_time_err()) }
    fn alloc_rowids(&mut self, _relid: pgarbor_common::RelId, _n: u64) -> Result<std::ops::Range<u64>> { Err(plan_time_err()) }
    fn alloc_slots(&mut self, _relid: pgarbor_common::RelId, _n: u64) -> Result<std::ops::Range<u64>> { Err(plan_time_err()) }
    fn put_fresh(&mut self, _key: &[u8], _value: &[u8]) -> Result<()> { Err(plan_time_err()) }
    fn lock_current(&mut self, _key: &[u8], _mode: pgarbor_core::LockMode, _policy: pgarbor_core::WaitPolicy) -> Result<pgarbor_exec::txn::LatestRead> { Err(plan_time_err()) }
    fn pending_list(&mut self, _index: pgarbor_common::Oid, _change: &mut dyn FnMut(&mut pgarbor_core::PendingList)) {}
    fn unlock_relation(&mut self, _relid: pgarbor_common::RelId, _mode: pgarbor_core::LockMode) -> Result<()> { Err(plan_time_err()) }
    fn lock_relation_session(&mut self, _relid: pgarbor_common::RelId, _mode: pgarbor_core::LockMode) -> Result<()> { Err(plan_time_err()) }
    fn unlock_relation_session(&mut self, _relid: pgarbor_common::RelId, _mode: pgarbor_core::LockMode) -> Result<()> { Err(plan_time_err()) }
    fn lock_relation(&mut self, _relid: pgarbor_common::RelId, _mode: pgarbor_core::LockMode, _policy: pgarbor_core::WaitPolicy) -> Result<bool> { Err(plan_time_err()) }
    fn ensure_rewrite_snapshot(&mut self, _tables: &[pgarbor_common::RelId]) -> Result<()> { Err(plan_time_err()) }
    fn try_lock_ddl(&mut self, _shared_catalogs: bool) -> Result<bool> { Err(plan_time_err()) }
    fn lock_ddl(&mut self) -> Result<()> { Err(plan_time_err()) }
    fn create_database(&mut self, _oid: pgarbor_common::Oid, _source: pgarbor_core::txn::DatabaseSource) -> Result<()> { Err(plan_time_err()) }
    fn other_database_session_roles(&self, _oid: pgarbor_common::Oid) -> Vec<pgarbor_common::Oid> { Vec::new() }
    fn require_unused_database(&self, _oid: pgarbor_common::Oid, _name: &str) -> Result<()> { Err(plan_time_err()) }
    fn committed_database(&self, _oid: pgarbor_common::Oid) -> Result<Option<Box<dyn pgarbor_common::KvRead>>> { Err(plan_time_err()) }
    fn drop_database(&mut self, _oid: pgarbor_common::Oid, _name: &str, _force: bool) -> Result<()> { Err(plan_time_err()) }
    fn lock_shared_ddl(&mut self) -> Result<()> { Err(plan_time_err()) }
    fn advisory_lock(&mut self, _key: pgarbor_core::AdvisoryKey, _mode: pgarbor_core::AdvisoryMode, _scope: pgarbor_core::AdvisoryScope, _wait: bool) -> Result<bool> { Err(plan_time_err()) }
    fn advisory_unlock(&mut self, _key: pgarbor_core::AdvisoryKey, _mode: pgarbor_core::AdvisoryMode) -> Result<pgarbor_core::UnlockResult> { Err(plan_time_err()) }
    fn advisory_unlock_all(&mut self) -> Result<()> { Err(plan_time_err()) }
    fn alloc_oid(&mut self, _seed: &dyn Fn(&dyn pgarbor_common::KvRead) -> Result<pgarbor_common::Oid>) -> Result<pgarbor_common::Oid> { Err(plan_time_err()) }
    fn next_attribute_version(&mut self, _above: u64) -> Result<u64> { Err(plan_time_err()) }
    fn seq_nextval(&mut self, _relid: pgarbor_common::RelId, _params: &pgarbor_core::SequenceParams) -> Result<i64> { Err(plan_time_err()) }
    fn seq_setval(&mut self, _relid: pgarbor_common::RelId, _params: &pgarbor_core::SequenceParams, _value: i64, _is_called: bool) -> Result<i64> { Err(plan_time_err()) }
    fn seq_currval(&self, _relid: pgarbor_common::RelId, _name: &str) -> Result<i64> { Err(plan_time_err()) }
    fn seq_lastval(&self) -> Result<(pgarbor_common::RelId, i64)> { Err(plan_time_err()) }
    fn seq_state(&self, _relid: pgarbor_common::RelId) -> Result<pgarbor_core::SequenceState> { Err(plan_time_err()) }
    fn seq_create(&mut self, _relid: pgarbor_common::RelId, _params: &pgarbor_core::SequenceParams) -> Result<()> { Err(plan_time_err()) }
    fn seq_restart(&mut self, _relid: pgarbor_common::RelId, _value: i64) -> Result<()> { Err(plan_time_err()) }
    fn seq_drop(&mut self, _relid: pgarbor_common::RelId) -> Result<()> { Err(plan_time_err()) }
    fn subxact_begin(&mut self) -> Result<usize> { Err(plan_time_err()) }
    fn subxact_release(&mut self, _token: usize) -> Result<()> { Err(plan_time_err()) }
    fn subxact_rollback(&mut self, _token: usize) -> Result<()> { Err(plan_time_err()) }
}

fn plpgsql_evaluator(
    db: crate::database::Database,
    shared: Arc<pgarbor_core::SessionShared>,
    database_name: String,
    env: CatalogEnv,
    io: IoConfig,
    rng: u128,
    statement_ts: i64,
    txn_ts: i64,
) -> pgarbor_plan::context::EvalPlpgsqlFn {
    std::rc::Rc::new(move |func_oid, args, arg_types, result_ty, collation| {
        let f = env.snapshot().function(func_oid)?.clone();
        if f.language != pgarbor_catalog::builtin::LANG_PLPGSQL
            || f.kind != pgarbor_catalog::model::FuncKind::Function
            || f.retset
            || f.volatility != pgarbor_catalog::model::FuncVolatility::Immutable
            || f.security_definer
            || f.acl.is_some()
            || !f.config.is_empty()
            || result_ty.oid == pgarbor_types::oids::RECORD
        {
            return None;
        }
        if f.strict && args.iter().any(Datum::is_null) {
            return Some(Datum::Null);
        }
        let guc = GucTable::new(false);
        let prepared = crate::prepared::PreparedStore::default();
        let listen = RefCell::new(crate::notify::ListenState::default());
        let signatures = RefCell::new(HashMap::new());
        let rng_cell = std::cell::Cell::new(rng);
        let services = SessionServices {
            db: &db,
            shared: &shared,
            prepared: &prepared,
            listen: &listen,
            signatures: &signatures,
            database_name: database_name.clone(),
            in_block: false,
            read_only: true,
        };
        let se = SessionEnv::new(env.clone(), io.clone(), &guc, &services, &rng_cell, statement_ts, txn_ts);
        let mut kv = PlanTimeKv;
        let mut cx = ExecContext::new(&mut kv, se);
        match pgarbor_exec::plpgsql::call_function(
            &mut cx,
            &f,
            args.to_vec(),
            arg_types.to_vec(),
            result_ty,
            collation,
        ) {
            Ok(pgarbor_exec::plfunc::CallOutput::Scalar(d)) if cx.se.take_notices().is_empty() => Some(d),
            Ok(pgarbor_exec::plfunc::CallOutput::Scalar(_))
            | Ok(pgarbor_exec::plfunc::CallOutput::Set(_))
            | Err(_) => None,
        }
    })
}

impl Session {
    /// What another session asked for with `pg_log_backend_memory_contexts`.
    pub(crate) fn log_memory_contexts(&self) {
        let services = SessionServices {
            db: &self.db,
            shared: self.handle.shared(),
            prepared: &self.prepared,
            listen: &self.listen,
            signatures: &self.signatures,
            database_name: self.database_name().to_string(),
            in_block: false,
            read_only: true,
        };
        pgarbor_exec::memory_contexts::log(&services, &self.guc, self.handle.shared().id.0);
    }

    /// Keep `env` as the session env, with the settings that come from the GUCs applied: a reused env
    /// may have been built before a SET of these, and the statement binds against `self.env`, so
    /// the applied copy is stored there too.
    fn reuse_env(&mut self, env: CatalogEnv) -> Result<CatalogEnv> {
        let gucs = cached_static_env(&self.handle, &self.guc)?;
        let io = cached_io_config(&self.handle, &self.guc)?;
        let (xchecks_errors, xchecks_warnings) = cached_plpgsql_extra_checks(&self.handle, &self.guc);
        let env = apply_env_gucs(env, gucs, io, xchecks_errors, xchecks_warnings);
        self.env = Some(env.clone());
        Ok(env)
    }

    /// Statement-start catalog protocol (module docs). Returns a clone of the current env.
    pub(crate) fn refresh_env(&mut self) -> Result<CatalogEnv> {
        let env = self.current_env()?;
        if self.kept_members.is_empty() {
            return Ok(env);
        }
        let env = env.with_kept_members(self.kept_members.clone());
        self.env = Some(env.clone());
        Ok(env)
    }

    /// A statement begins: nothing is kept from the attempts at the one before.
    pub(crate) fn forget_kept_members(&mut self) {
        if !self.kept_members.is_empty() {
            self.kept_members = Default::default();
            self.env = self.env.take().map(|env| env.with_kept_members(Default::default()));
        }
    }

    fn current_env(&mut self) -> Result<CatalogEnv> {
        if self.txn.is_none() {
            // Step 1: no live transaction snapshot; reuse the last env.
            let Some(env) = self.env.clone() else {
                return Err(PgError::internal("catalog environment requested without a transaction"));
            };
            return self.reuse_env(env);
        }

        // Utility / transaction-control statements take no snapshot (PG leaves FirstSnapshotSet
        // alone, so `SET TRANSACTION` stays legal). PostgreSQL still looks names, owners and
        // privileges up in the catalog as it is now, so an env is only reused while it is current.
        if self.txn.as_ref().is_some_and(|t| !t.has_snapshot()) {
            if let Some(env) = self.env.clone() {
                // A transaction that wrote reads its own catalog: keep what it built.
                if self.txn.as_ref().is_some_and(|t| t.has_written()) {
                    return self.reuse_env(env);
                }
            }
            // A short read-only look at the branch head (no transaction snapshot is taken).
            let snap = self.committed_catalog()?;
            if let Some(old) = self.env.clone()
                && old.snapshot().ptr_eq(&snap) {
                    return self.reuse_env(old);
                }
            self.note_catalog_change(&snap);
            let sp = cached_search_path(&self.handle, &self.guc)?;
            let gucs = cached_static_env(&self.handle, &self.guc)?;
            let io = cached_io_config(&self.handle, &self.guc)?;
            let (xchecks_errors, xchecks_warnings) = cached_plpgsql_extra_checks(&self.handle, &self.guc);
            let env = CatalogEnv::new(snap, &sp, self.user_oid)?
                .with_temp_namespace(self.temp_namespace_oid(), &sp)?
                .with_session(self.session_user_oid, self.database_oid)
                .with_printer(std::sync::Arc::new(SqlPrinter))
                .with_branch_catalogs(crate::table_at::catalogs(&self.db, &sp, self.user_oid, self.database_oid))
                .with_record_shapes(self.record_shapes.clone())
                .with_reads_role_oids(self.reads_role_oids);
            let env = apply_env_gucs(env, gucs, io, xchecks_errors, xchecks_warnings);
            self.env = Some(env.clone());
            return Ok(env);
        }

        // Step 2: read the snapshot through the statement's transaction view; only check/run
        // bootstrap when `cat:version` is ZERO (unbootstrapped branch).
        let mut snap = {
            let txn = self
                .txn
                .as_mut()
                .ok_or_else(|| PgError::internal("catalog environment requested without a transaction"))?;
            let kv = txn.kv("SELECT");
            self.db.inner.catalog_cache.snapshot(&kv)?
        };
        if snap.version() == CatalogVersion::ZERO && !self.txn.as_ref().is_some_and(|t| t.is_read_only()) {
            self.ensure_bootstrapped()?;
            let txn = self
                .txn
                .as_mut()
                .ok_or_else(|| PgError::internal("catalog environment requested without a transaction"))?;
            let kv = txn.kv("SELECT");
            snap = self.db.inner.catalog_cache.snapshot(&kv)?;
        }

        // The catalog as of the transaction's snapshot, if another transaction changed it since.
        let indexed_later: Vec<_> = self.txn.as_ref().map_or_else(Vec::new, |t| t.indexed_later().collect());
        let (then, changed) = match self.txn.as_ref().and_then(|t| t.snapshot_with_catalog()) {
            Some(view) => {
                let [local, shared] = crate::run_stmt::catalog_lock_keys();
                let changed = self.txn.as_ref().is_some_and(|t| t.has_written_key(local) || t.has_written_key(shared));
                (Some(self.db.inner.catalog_cache.snapshot(&view)?).filter(|then| !then.ptr_eq(&snap)), changed)
            }
            None => (None, false),
        };
        // Read as tables, a catalog this transaction changed shows its changes and no newer ones of others.
        let shown = match self.txn.as_ref() {
            Some(txn) if changed && then.is_some() => match txn.snapshot_with_catalog() {
                Some(view) => Some(pgarbor_catalog::CatalogSnapshot::load(&txn.with_own_writes(&view))?),
                None => None,
            },
            _ => None,
        };
        let snap = match &then {
            Some(then) => snap.as_read_from(then),
            None => snap,
        };

        let snapshot_xids = then.as_ref().and(self.txn.as_ref()).map(|t| {
            let xids = t.xid_snapshot();
            (xids.xmax, xids.running)
        });

        // Until the transaction writes catalog metadata (or another transaction changed the catalog
        // under its snapshot), its view of the catalog is the committed one. Skipping
        // `committed_catalog()` on pure-DML transactions avoids a branch lookup + catalog cache
        // snapshot read per statement.
        let own_catalog_change = self.txn.as_ref().is_some_and(|t| {
            if !t.has_written() {
                return false;
            }
            let [local, shared] = crate::run_stmt::catalog_lock_keys();
            t.has_written_key(local) || t.has_written_key(shared)
        });
        let committed = if own_catalog_change || then.is_some() {
            self.committed_catalog()?
        } else {
            snap.clone()
        };

        let sp = cached_search_path(&self.handle, &self.guc)?;
        let gucs = cached_static_env(&self.handle, &self.guc)?;
        let (xchecks_errors, xchecks_warnings) = cached_plpgsql_extra_checks(&self.handle, &self.guc);
        let io = cached_io_config(&self.handle, &self.guc)?;
        let user = self.user_oid;
        let session_user = self.session_user_oid;
        let database = self.database_oid;

        // Step 3a: keep the current env when nothing it depends on changed.
        if let Some(old) = &self.env
            && old.snapshot().ptr_eq(&snap)
                && old.snapshot().reads_same_partitions(&snap)
                && old.current_user() == user
                && old.session_user() == session_user
                && old.database() == database
                && old.row_security() == gucs.row_security
                && old.check_function_bodies() == gucs.check_function_bodies
                && old.icu_validation_level() == gucs.icu_validation_level
                && old.io_config() == &io
                && old.follows(&sp)
            {
                let mut env = old
                    .clone()
                    .with_committed(Some(committed))
                    .with_transaction_catalog(then, changed)
                    .with_snapshot_xids(snapshot_xids)
                    .with_indexed_later(indexed_later)
                    .with_shown_catalog(shown);
                if env.branch_catalogs().is_none() {
                    env = env.with_branch_catalogs(crate::table_at::catalogs(&self.db, &sp, user, database));
                }
                let env = apply_env_gucs(env, gucs, io, xchecks_errors, xchecks_warnings);
                self.env = Some(env.clone());
                return Ok(env);
            }

        // Step 3b: rebuild. A changed snapshot marks the prepared statements for revalidation.
        self.note_catalog_change(&snap);
        let env = CatalogEnv::new(snap, &sp, user)?
            .with_temp_namespace(self.temp_namespace_oid(), &sp)?
            .with_session(session_user, database)
            .with_committed(Some(committed))
            .with_transaction_catalog(then, changed)
            .with_snapshot_xids(snapshot_xids)
            .with_indexed_later(indexed_later)
            .with_shown_catalog(shown)
            .with_printer(std::sync::Arc::new(SqlPrinter))
            .with_branch_catalogs(crate::table_at::catalogs(&self.db, &sp, self.user_oid, self.database_oid))
            .with_record_shapes(self.record_shapes.clone())
            .with_reads_role_oids(self.reads_role_oids);
        let env = apply_env_gucs(env, gucs, io, xchecks_errors, xchecks_warnings);
        self.env = Some(env.clone());
        Ok(env)
    }

    /// The catalog of this session's database at the head of its branch.
    pub(crate) fn committed_catalog(&self) -> Result<CatalogSnapshot> {
        Ok(crate::bootstrap::read_catalog_in(&self.db, &self.branch_name(), self.database_oid)?.1)
    }

    /// Mark the prepared statements for revalidation when `snap` differs from the catalog of the last env.
    fn note_catalog_change(&mut self, snap: &CatalogSnapshot) {
        let Some(old) = &self.env else { return };
        let changed = !old.snapshot().ptr_eq(snap) || !old.snapshot().reads_same_partitions(snap);
        if changed && !invalidation::diff(old.snapshot(), snap).is_empty() {
            self.prepared.note_invalidation();
        }
    }

    /// Transaction start time as timestamptz us since 2000-01-01 (module docs).
    pub(crate) fn txn_timestamp(&self) -> i64 {
        // Derived from the activity record without cloning `activity.query`; 0 when no transaction.
        self.handle
            .shared()
            .xact_start_us()
            .map(|us| (us as i64) - PG_EPOCH_OFFSET_US)
            .unwrap_or(0)
    }

    /// `statement_timestamp()`.
    pub(crate) fn statement_timestamp(&self) -> Result<i64> {
        let (xact_start_us, query_start_us) = self.handle.shared().activity_timestamps();
        let txn_ts = xact_start_us.map(|us| (us as i64) - PG_EPOCH_OFFSET_US).unwrap_or(0);
        let started = query_start_us
            .map(|us| (us as i64) - PG_EPOCH_OFFSET_US)
            .filter(|&ts| ts >= txn_ts);
        match started {
            Some(ts) => Ok(ts),
            None => now_pg_us(),
        }
    }

    /// Read `(statement_ts, txn_ts)` in one lock without cloning `activity.query`.
    fn activity_ts_pair(&self) -> Result<(i64, i64)> {
        let (xact_start_us, query_start_us) = self.handle.shared().activity_timestamps();
        let txn_ts = xact_start_us.map(|us| (us as i64) - PG_EPOCH_OFFSET_US).unwrap_or(0);
        let stmt_ts = match query_start_us
            .map(|us| (us as i64) - PG_EPOCH_OFFSET_US)
            .filter(|&ts| ts >= txn_ts)
        {
            Some(ts) => ts,
            None => now_pg_us()?,
        };
        Ok((stmt_ts, txn_ts))
    }

    /// `BindContext` over `env` (module docs). The statement timestamp is the transaction start, so
    /// `now()` and the special date literals are stable inside a transaction.
    pub(crate) fn bind_context<'a>(&'a self, env: &'a CatalogEnv, declared: Vec<TypeId>) -> Result<BindContext<'a>> {
        Ok(BindContext {
            env,
            session: BindSession { database: self.database_name().to_string() },
            io_config: cached_io_config(&self.handle, &self.guc)?,
            statement_timestamp: self.txn_timestamp(),
            declared_params: declared,
            transform_null_equals: cached_transform_null_equals(&self.handle, &self.guc)?,
        })
    }

    /// `PlanContext` over `env` (module docs), with the live sizes of the tables as the transaction knows
    /// them; `for_explain` is passed through to the planner options.
    pub(crate) fn plan_context<'a>(
        &'a self,
        env: &'a CatalogEnv,
        param_types: Vec<TypeId>,
        param_values: Option<Vec<Datum>>,
        for_explain: bool,
    ) -> Result<PlanContext<'a>> {
        let mut options = cached_plan_options(&self.handle, &self.guc)?;
        options.for_explain = for_explain;
        if self.declaring.is_some() {
            options.cursor_fraction = guc_derive::cursor_fraction(&self.guc)?;
        }
        let rows_written: Option<pgarbor_plan::context::RowsWrittenFn<'a>> = match self.txn.as_ref() {
            Some(txn) => {
                let io = cached_io_config(&self.handle, &self.guc)?;
                let (xact_start_us, query_start_us) = self.handle.shared().activity_timestamps();
                let txn_ts = xact_start_us.map(|us| (us as i64) - PG_EPOCH_OFFSET_US).unwrap_or(0);
                let statement_ts = query_start_us
                    .map(|us| (us as i64) - PG_EPOCH_OFFSET_US)
                    .filter(|&ts| ts >= txn_ts)
                    .or_else(|| now_pg_us().ok())
                    .unwrap_or(txn_ts);
                let eval = plpgsql_evaluator(
                    self.db.clone(),
                    self.handle.shared().clone(),
                    self.database_name().to_string(),
                    env.clone(),
                    io,
                    self.rng.get(),
                    statement_ts,
                    txn_ts,
                );
                let _plpgsql_guard = pgarbor_plan::context::install_plpgsql_evaluator(eval);
                Some(Box::new(move |table| {
                    let _keep = &_plpgsql_guard;
                    txn.rows_written(table).map(|(rows, versions)| Some(RowsWritten { rows, versions }))
                }))
            }
            None => None,
        };
        Ok(PlanContext { env, param_types, param_values, options, rows_written, notices: Default::default(), functions: FunctionInlining::new(move || self.bind_context(env, Vec::new()).map(Into::into)) })
    }

    /// Run `f` with an `ExecContext` over the live transaction (module docs). `command` names the
    /// statement for 25006 errors (`INSERT`, `CREATE TABLE`, ...).
    pub(crate) fn with_exec<R>(
        &mut self,
        command: &'static str,
        env: &CatalogEnv,
        params: Vec<Datum>,
        param_types: Vec<TypeId>,
        f: impl FnOnce(&mut ExecContext) -> Result<R>,
    ) -> Result<(R, ExecSideEffects)> {
        let done = self.run_exec(command, env, params, param_types, f);
        if self.prepared.plans_discarded.take() {
            self.prepared.drop_plans();
        }
        // `PREPARE` and `DEALLOCATE` are not transactional: what a function did stays even if it then
        // failed.
        for name in self.prepared.dropped.take() {
            self.prepared.remove(&name);
        }
        let queued = self.prepared.queued.take();
        let mut stored = Ok(());
        for prepare in &queued {
            // A function's PREPARE left no parse tree behind: its text is read again to rebind it.
            let raw = crate::prepared::parse_prepared_text(&prepare.text, self.lexing(), &mut Vec::new());
            stored = stored.and(raw.and_then(|raw| self.exec_sql_prepare(prepare, raw.as_ref()).map(drop)));
        }
        let done = done.and_then(|out| stored.map(|()| out));
        // The statement may have changed the role, even if it then failed. It has run either way, so
        // a failure here only drops the cached env: the next statement builds a fresh one.
        if self.adopt_role_change().is_err() {
            self.env = None;
        }
        done
    }

    fn run_exec<R>(
        &mut self,
        command: &'static str,
        env: &CatalogEnv,
        params: Vec<Datum>,
        param_types: Vec<TypeId>,
        f: impl FnOnce(&mut ExecContext) -> Result<R>,
    ) -> Result<(R, ExecSideEffects)> {
        // Everything that needs `&self` methods is computed before the split borrows below.
        let io = cached_io_config(&self.handle, &self.guc)?;
        let track_counts = cached_track_counts(&self.handle, &self.guc);
        let (statement_ts, txn_ts) = self.activity_ts_pair()?;
        let database_name = self.database_name().to_string();
        let in_block = matches!(
            self.block,
            crate::txn_block::BlockState::ImplicitBlock
                | crate::txn_block::BlockState::InBlock
                | crate::txn_block::BlockState::Failed
        );
        let top_level = self.block == crate::txn_block::BlockState::Started;

        let masking = self.masking().map(|cfg| {
            let current_role = env.snapshot().role(self.user_oid).map(|r| r.name.as_str());
            match current_role {
                Some(role) if role != cfg.role => {
                    let mut updated = (*cfg).clone();
                    updated.role = role.to_owned();
                    std::rc::Rc::new(updated)
                }
                _ => cfg,
            }
        });
        let notice_sink = self.notice_sink.clone();
        let client_min = notice_sink.as_ref().map(|_| self.guc.show("client_min_messages").unwrap_or_default());
        let (result, notices, catalog_changed, new_env) = {
            let Session { txn, guc, rng, prepared, db, handle, listen, signatures, pending_notices, deferred, mid_statement_commit, notices_sent, kept_members, .. } = self;
            let txn = txn
                .as_mut()
                .ok_or_else(|| PgError::internal("statement execution requested without a transaction"))?;
            let read_only = txn.is_read_only();
            txn.stats().set_counting(track_counts);
            // A statement that waited may be run again: what it does from here on can be undone.
            txn.set_statement_basis(Some(Basis(Arc::new(env.snapshot().clone()))));
            let mark = txn.mark_attempt()?;
            let mut kv = txn.kv(command);
            kv.set_no_key_update(false);

            let plpgsql_guard = (command == "EXPLAIN").then(|| {
                let eval = plpgsql_evaluator(
                    db.clone(),
                    handle.shared().clone(),
                    database_name.clone(),
                    env.clone(),
                    io.clone(),
                    rng.get(),
                    statement_ts,
                    txn_ts,
                );
                pgarbor_plan::context::install_plpgsql_evaluator(eval)
            });
            let services = SessionServices {
                db: &*db,
                shared: handle.shared(),
                prepared: &*prepared,
                listen: &*listen,
                signatures: &*signatures,
                database_name,
                in_block,
                read_only,
            };
            let mut se = SessionEnv::new(env.clone(), io, &*guc, &services, &*rng, statement_ts, txn_ts);
            (se.params, se.param_types) = (params, param_types);
            let mut cx = ExecContext::new(&mut kv, se);
            cx.stmt.masking = masking;
            // A top-level CALL / DO outside any transaction block may commit and roll back.
            cx.stmt.nonatomic = top_level && matches!(command, "CALL" | "DO");
            // The transaction's postponed events. What a failed attempt did to them is undone, because
            // the statement may be retried.
            std::mem::swap(&mut cx.stmt.deferred, deferred);
            let level = cx.stmt.deferred.begin_level();
            let attempt = pgarbor_exec::restart::begin(&mut cx)?;
            // Notices an abandoned attempt sent ahead of a wait are not sent again.
            let ahead = cx.stmt.sent_ahead.clone();
            ahead.skip.set(*notices_sent);
            if let Some(min) = client_min.as_deref() {
                *ahead.client_min.borrow_mut() = min.to_string();
            }
            let waiting = notice_sink.zip(client_min).map(|(sink, client_min)| {
                let queued = cx.se.notices.clone();
                let ahead = ahead.clone();
                pgarbor_common::block_hook::install(std::rc::Rc::new(move || {
                    let mut notices = queued.try_borrow_mut().map(|mut n| std::mem::take(&mut *n)).unwrap_or_default();
                    notices.retain(|n| pgarbor_exec::context::reaches_client(n.severity, &client_min));
                    ahead.drop_sent(&mut notices);
                    ahead.sent.set(ahead.sent.get() + notices.len());
                    ahead.drains.set(ahead.drains.get() + 1);
                    if !notices.is_empty() {
                        sink(notices);
                    }
                }))
            });
            listen.borrow_mut().begin_level(None);
            let outcome = f(&mut cx);
            drop(plpgsql_guard);
            drop(waiting);
            match &outcome {
                Ok(_) => cx.stmt.deferred.release_level(level),
                Err(_) => cx.stmt.deferred.rollback_level(level),
            }
            let ended_transaction = cx.stmt.ended_transaction;
            let abandoned = matches!(&outcome, Err(e) if is_catalog_retry(e)) && !ended_transaction;
            let ended = pgarbor_exec::restart::end(&mut cx, attempt, abandoned);
            std::mem::swap(&mut cx.stmt.deferred, deferred);
            *mid_statement_commit |= ended_transaction;
            let mut notices = cx.se.take_notices();
            let catalog_changed = cx.stmt.catalog_changed;
            let new_env = if catalog_changed { Some(cx.se.env.clone()) } else { None };
            // An earlier attempt's list of a parent's children stands.
            for (parent, children) in cx.stmt.kept_members.drain(..) {
                if !kept_members.iter().any(|(p, _)| *p == parent) {
                    Arc::make_mut(kept_members).push((parent, children));
                }
            }
            drop(cx);
            if !ended_transaction {
                if abandoned {
                    listen.borrow_mut().rollback_level(None);
                }
                listen.borrow_mut().release_level(None);
            }
            match abandoned {
                true => {
                    *notices_sent += ahead.sent.get();
                    txn.abandon_attempt(mark)?;
                    // Functions' PREPARE and DEALLOCATE run again with them.
                    prepared.queued.take();
                    prepared.dropped.take();
                    prepared.plans_discarded.set(false);
                }
                false => txn.keep_attempt(mark)?,
            }
            ended?;
            let result = match outcome {
                Ok(r) => r,
                Err(e) => {
                    // Notices raised before the error (e.g. RAISE NOTICE in a function) are still sent.
                    ahead.drop_sent(&mut notices);
                    pending_notices.extend(notices);
                    return Err(e);
                }
            };
            ahead.drop_sent(&mut notices);
            (result, notices, catalog_changed, new_env)
        };

        if let Some(env) = new_env {
            self.env = Some(env);
        }
        Ok((result, ExecSideEffects { notices, catalog_changed }))
    }

    /// `ColumnInfo`s for result descriptors (module docs).
    pub(crate) fn column_infos(&self, env: &CatalogEnv, cols: &[ColumnDesc]) -> Result<Vec<ColumnInfo>> {
        columns_to_infos(env, cols)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use crate::types::SessionOptions;

    fn col(name: &str, oid: u32, table_oid: u32, attnum: i16) -> ColumnDesc {
        ColumnDesc {
            name: name.to_string(),
            type_id: TypeId { oid, typmod: -1 },
            table_oid,
            column_attnum: attnum,
        }
    }

    #[test]
    fn column_infos_carry_type_len_and_table_attnum() {
        let (_, env) = pgarbor_catalog::testing::bootstrapped().expect("catalog bootstrap");
        let cols = vec![col("id", 23, 16384, 1), col("name", 25, 16384, 2), col("expr", 23, 0, 0)];
        let infos = columns_to_infos(&env, &cols).expect("column infos");
        assert_eq!(infos.len(), 3);
        assert_eq!(infos[0].name, "id");
        assert_eq!(infos[0].type_oid, 23);
        assert_eq!(infos[0].type_len, 4);
        assert_eq!(infos[0].table_oid, 16384);
        assert_eq!(infos[0].column_attnum, 1);
        assert_eq!(infos[1].type_len, -1);
        assert_eq!(infos[1].column_attnum, 2);
        assert_eq!(infos[2].table_oid, 0);
        assert_eq!(infos[2].column_attnum, 0);
        assert_eq!(infos[2].type_mod, -1);
    }

    #[test]
    fn domain_columns_are_described_by_base_type_and_typmod() {
        // information_schema.sql_identifier (13312) is a domain over name; yes_or_no (13320) is a
        // domain over varchar(3), so its typmod is 3 + VARHDRSZ.
        let (_, env) = pgarbor_catalog::testing::bootstrapped().expect("catalog bootstrap");
        let cols = vec![col("schema_name", 13312, 13467, 2), col("is_nullable", 13320, 13381, 7)];
        let infos = columns_to_infos(&env, &cols).expect("column infos");
        assert_eq!(infos[0].type_oid, 19);
        assert_eq!(infos[0].type_mod, -1);
        assert_eq!(infos[1].type_oid, 1043);
        assert_eq!(infos[1].type_mod, 7);
    }

    #[test]
    fn unknown_type_oid_is_internal_error() {
        let (_, env) = pgarbor_catalog::testing::bootstrapped().expect("catalog bootstrap");
        let err = columns_to_infos(&env, &[col("x", 4_000_000_000, 0, 0)]).unwrap_err();
        assert_eq!(err.sqlstate.code(), "XX000");
    }

    #[test]
    fn statement_clock_is_after_2020_in_pg_epoch() {
        // 2020-01-01 in timestamptz microseconds since 2000-01-01.
        let now = now_pg_us().expect("clock");
        assert!(now > 631_152_000_000_000);
    }

    #[test]
    fn refresh_env_without_transaction_fails_xx000() {
        let db = Database::in_memory().expect("in-memory database");
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        let err = s.refresh_env().unwrap_err();
        assert_eq!(err.sqlstate.code(), "XX000");
    }

    #[test]
    fn cached_guc_helpers_match_guc_derive_across_set_reset_and_defaults() {
        let db = Database::in_memory().expect("in-memory database");
        let s = db.session("main", SessionOptions::default()).expect("session");
        assert_eq!(cached_txn_defaults(&s.handle, &s.guc).unwrap(), guc_derive::txn_defaults(&s.guc).unwrap());
        assert_eq!(cached_io_config(&s.handle, &s.guc).unwrap(), guc_derive::io_config(&s.guc).unwrap());
        assert_eq!(cached_search_path(&s.handle, &s.guc).unwrap(), guc_derive::search_path(&s.guc).unwrap());
        assert_eq!(
            cached_transform_null_equals(&s.handle, &s.guc).unwrap(),
            guc_derive::transform_null_equals(&s.guc).unwrap()
        );
        assert_eq!(cached_static_env(&s.handle, &s.guc).unwrap(), derive_static_env(&s.guc).unwrap());
        assert_eq!(cached_plan_options(&s.handle, &s.guc).unwrap(), guc_derive::plan_options(&s.guc).unwrap());
        assert!(cached_track_counts(&s.handle, &s.guc));
        assert_eq!(
            cached_plpgsql_extra_checks(&s.handle, &s.guc),
            (
                guc_derive::plpgsql_extra_checks(&s.guc, "plpgsql.extra_errors"),
                guc_derive::plpgsql_extra_checks(&s.guc, "plpgsql.extra_warnings"),
            )
        );

        s.guc.set("default_transaction_isolation", &["serializable".into()], crate::guc::GucScope::Session).unwrap();
        s.guc.set("default_transaction_read_only", &["on".into()], crate::guc::GucScope::Session).unwrap();
        s.guc.set("DateStyle", &["SQL, DMY".into()], crate::guc::GucScope::Session).unwrap();
        s.guc.set("search_path", &["pg_catalog".into()], crate::guc::GucScope::Session).unwrap();
        s.guc.set("row_security", &["off".into()], crate::guc::GucScope::Session).unwrap();
        s.guc.set("enable_indexscan", &["off".into()], crate::guc::GucScope::Session).unwrap();
        s.guc.set("work_mem", &["16MB".into()], crate::guc::GucScope::Session).unwrap();
        s.guc.set("transform_null_equals", &["on".into()], crate::guc::GucScope::Session).unwrap();
        s.guc.set("track_counts", &["off".into()], crate::guc::GucScope::Session).unwrap();
        s.guc.set("plpgsql.extra_errors", &["shadowed_variables".into()], crate::guc::GucScope::Session).unwrap();
        s.guc.set("plpgsql.extra_warnings", &["strict_multi_assignment".into()], crate::guc::GucScope::Session).unwrap();

        assert_eq!(cached_txn_defaults(&s.handle, &s.guc).unwrap(), guc_derive::txn_defaults(&s.guc).unwrap());
        assert_eq!(cached_io_config(&s.handle, &s.guc).unwrap(), guc_derive::io_config(&s.guc).unwrap());
        assert_eq!(cached_search_path(&s.handle, &s.guc).unwrap(), guc_derive::search_path(&s.guc).unwrap());
        assert!(cached_transform_null_equals(&s.handle, &s.guc).unwrap());
        assert_eq!(cached_static_env(&s.handle, &s.guc).unwrap(), derive_static_env(&s.guc).unwrap());
        assert_eq!(cached_plan_options(&s.handle, &s.guc).unwrap(), guc_derive::plan_options(&s.guc).unwrap());
        assert!(!cached_track_counts(&s.handle, &s.guc));
        assert_eq!(
            cached_plpgsql_extra_checks(&s.handle, &s.guc),
            (
                guc_derive::plpgsql_extra_checks(&s.guc, "plpgsql.extra_errors"),
                guc_derive::plpgsql_extra_checks(&s.guc, "plpgsql.extra_warnings"),
            )
        );

        s.guc.reset_all().unwrap();
        assert_eq!(cached_txn_defaults(&s.handle, &s.guc).unwrap(), guc_derive::txn_defaults(&s.guc).unwrap());
        assert_eq!(cached_io_config(&s.handle, &s.guc).unwrap(), guc_derive::io_config(&s.guc).unwrap());
        assert_eq!(cached_search_path(&s.handle, &s.guc).unwrap(), guc_derive::search_path(&s.guc).unwrap());
        assert!(!cached_transform_null_equals(&s.handle, &s.guc).unwrap());
        assert_eq!(cached_static_env(&s.handle, &s.guc).unwrap(), derive_static_env(&s.guc).unwrap());
        assert_eq!(cached_plan_options(&s.handle, &s.guc).unwrap(), guc_derive::plan_options(&s.guc).unwrap());
        assert!(cached_track_counts(&s.handle, &s.guc));
        assert_eq!(
            cached_plpgsql_extra_checks(&s.handle, &s.guc),
            (
                guc_derive::plpgsql_extra_checks(&s.guc, "plpgsql.extra_errors"),
                guc_derive::plpgsql_extra_checks(&s.guc, "plpgsql.extra_warnings"),
            )
        );
    }
}
