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

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;
use pgarbor_common::time::{SystemTime, UNIX_EPOCH};

use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{PgError, Result};
use pgarbor_exec::{ExecContext, SessionEnv};
use pgarbor_plan::plan::ColumnDesc;
use pgarbor_types::registry::base_type_and_typmod;
use pgarbor_types::{Datum, IoConfig, TypeEnv};

use crate::engine_info::SessionServices;
use crate::guc::GucTable;
use crate::types::ColumnInfo;

#[path = "ctx_build_guc_cache.rs"]
mod guc_cache;
pub(crate) use guc_cache::{cached_io_config, cached_txn_defaults};
use guc_cache::{
    apply_env_gucs, cached_plan_options, cached_plpgsql_extra_checks, cached_search_path,
    cached_static_env, cached_track_counts, cached_transform_null_equals,
};
#[cfg(test)]
use guc_cache::derive_static_env;

/// Microseconds from 1970-01-01 to 2000-01-01 (the timestamptz epoch offset).
const PG_EPOCH_OFFSET_US: i64 = 946_684_800_000_000;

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

struct PlpgsqlEvalEnv {
    db: crate::database::Database,
    shared: Arc<pgarbor_core::SessionShared>,
    database_name: String,
    env: CatalogEnv,
    io: IoConfig,
    rng: u128,
    statement_ts: i64,
    txn_ts: i64,
}

fn plpgsql_evaluator(eval_env: PlpgsqlEvalEnv) -> pgarbor_plan::context::EvalPlpgsqlFn {
    let PlpgsqlEvalEnv {
        db,
        shared,
        database_name,
        env,
        io,
        rng,
        statement_ts,
        txn_ts,
    } = eval_env;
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
            Ok(pgarbor_exec::plfunc::CallOutput::Scalar(_)
                | pgarbor_exec::plfunc::CallOutput::Set(_))
            | Err(_) => None,
        }
    })
}

#[path = "ctx_build_session.rs"]
mod ctx_build_session;
