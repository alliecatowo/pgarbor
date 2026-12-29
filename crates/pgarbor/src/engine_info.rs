//! `EngineServices` for the executor (lease API-14): activity / locks / prepared statements /
//! cursors / notifications / cancel, implemented over `pgarbor_core::{diag, Engine}` and the
//! session's own tables. Built per statement by `Session::with_exec`.
//!
//! * `backend_pid()`: `shared.id`. `activity()`: `core::diag::activity_rows(engine, Some(branch))`
//!   (only sessions of the viewer's branch, core amendment 02) mapped to `catalog::session::ActivityRow`
//!   (`*_ms` unix-millisecond fields -> timestamptz us since 2000-01-01: `ms * 1000 - 946_684_800_000_000`;
//!   `client_addr` text kept; ids as given). `locks()`: `diag::lock_rows` -> `LockRow` (`virtualxid`,
//!   `mode`, `granted`... one-to-one). `blocking_pids(pid)`: `diag::blocking_pids`.
//! * `prepared_statements()`: one `PreparedStatementRow` per entry of the `PreparedStore` (named ones; the
//!   unnamed statement is not listed): `name`, `statement` text, `prepare_time`, `parameter_types` OIDs,
//!   `result_types` (None when no result), `from_sql`, plan counters.
//! * `cursors()`: the session's SQL cursors (`DECLARE`), snapshot taken by `ctx_build` -> `pg_cursors`. `server_start_time()`: the
//!   database's open time. `config_load_time()`: the same until
//!   `reload_config()`. There is no configuration file: a reload reads what `ALTER SYSTEM` stored in the
//!   database file (module `server_config`) and moves that time.
//! * `current_query()`: the activity record's query text. `database_name()`: the session's database.
//! * `cancel_backend(pid, terminate)`: `engine.cancel_backend/terminate_backend(SessionId(pid))`; other
//!   branches' sessions are unknown. The executor checks the rights of the current user over `backend_role(pid)`.
//! * `notify(channel, payload)`: `listen.queue_notify(..)` (delivered at commit).
//!   `listening_channels()`: `notify.listening(pid)` including channels with pending LISTEN ops.
use std::collections::HashMap;
use std::cell::RefCell;

use pgarbor_types::array::Array;
use pgarbor_types::numeric::Numeric;
use pgarbor_types::{oids, Datum};
use pgarbor_catalog::session::{ActivityRow, BranchOp, CopyProgressRow, BranchRows, BranchTable, BranchRow, CursorRow, LockRow, PreparedStatementRow, PreparedXactRow};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_core::{diag, Engine, SessionId, SessionShared};
use pgarbor_exec::context::{PlAnalysis, PlSearchPath, PlSqlCachedPlan, PlStatementKey, SessionPrepared};
use pgarbor_exec::EngineServices;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::database::Database;
use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::invalidation;
use pgarbor_catalog::CatalogSnapshot;
use crate::notify::ListenState;
use crate::prepared::{PreparedStatement, PreparedStore};

/// Predefined role OID for `pg_read_all_stats` (PostgreSQL `pg_authid.dat`).
const PG_READ_ALL_STATS: Oid = 3375;

fn pgss_1_12(call: &mut pgarbor_exec::native::NativeCall<'_, '_>) -> Result<Datum> {
    let showtext = matches!(call.args.first(), Some(Datum::Bool(true)));
    let user = call.cx.se.env.current_user();
    let graph = RoleGraph::build(call.cx.se.env.snapshot(), call.cx.se.env.database())?;
    let is_allowed_role = graph.is_superuser(user) || graph.has_privs_of_role(user, PG_READ_ALL_STATS)?;
    let rows = crate::pg_stat_statements::global().entries(showtext, user, is_allowed_role);
    let zero_num = Numeric::from_i64(0);
    let items: Vec<Datum> = rows
        .into_iter()
        .map(|r| {
            Datum::Record(
                vec![
                    Datum::Oid(r.userid),
                    Datum::Oid(r.dbid),
                    Datum::Bool(r.toplevel),
                    r.queryid.map_or(Datum::Null, Datum::Int8),
                    r.query.map_or(Datum::Null, Datum::Text),
                    Datum::Int8(r.plans),
                    Datum::Float8(r.total_plan_time),
                    Datum::Float8(r.min_plan_time),
                    Datum::Float8(r.max_plan_time),
                    Datum::Float8(r.mean_plan_time),
                    Datum::Float8(r.stddev_plan_time),
                    Datum::Int8(r.calls),
                    Datum::Float8(r.total_exec_time),
                    Datum::Float8(r.min_exec_time),
                    Datum::Float8(r.max_exec_time),
                    Datum::Float8(r.mean_exec_time),
                    Datum::Float8(r.stddev_exec_time),
                    Datum::Int8(r.rows),
                    Datum::Int8(0), // shared_blks_hit
                    Datum::Int8(0), // shared_blks_read
                    Datum::Int8(0), // shared_blks_dirtied
                    Datum::Int8(0), // shared_blks_written
                    Datum::Int8(0), // local_blks_hit
                    Datum::Int8(0), // local_blks_read
                    Datum::Int8(0), // local_blks_dirtied
                    Datum::Int8(0), // local_blks_written
                    Datum::Int8(0), // temp_blks_read
                    Datum::Int8(0), // temp_blks_written
                    Datum::Float8(0.0), // shared_blk_read_time
                    Datum::Float8(0.0), // shared_blk_write_time
                    Datum::Float8(0.0), // local_blk_read_time
                    Datum::Float8(0.0), // local_blk_write_time
                    Datum::Float8(0.0), // temp_blk_read_time
                    Datum::Float8(0.0), // temp_blk_write_time
                    Datum::Int8(0), // wal_records
                    Datum::Int8(0), // wal_fpi
                    Datum::Numeric(zero_num.clone()), // wal_bytes
                    Datum::Int8(0), // wal_buffers_full
                    Datum::Int8(0), // jit_functions
                    Datum::Float8(0.0), // jit_generation_time
                    Datum::Int8(0), // jit_inlining_count
                    Datum::Float8(0.0), // jit_inlining_time
                    Datum::Int8(0), // jit_optimization_count
                    Datum::Float8(0.0), // jit_optimization_time
                    Datum::Int8(0), // jit_emission_count
                    Datum::Float8(0.0), // jit_emission_time
                    Datum::Int8(0), // jit_deform_count
                    Datum::Float8(0.0), // jit_deform_time
                    Datum::Int8(0), // parallel_workers_to_launch
                    Datum::Int8(0), // parallel_workers_launched
                    Datum::TimestampTz(r.stats_since),
                    Datum::TimestampTz(r.minmax_stats_since),
                ]
                .into(),
            )
        })
        .collect();
    Ok(Datum::Array(Box::new(Array::from_vec(oids::RECORD, items))))
}

fn pgss_info(_call: &mut pgarbor_exec::native::NativeCall<'_, '_>) -> Result<Datum> {
    let info = crate::pg_stat_statements::global().info();
    Ok(Datum::Record(vec![Datum::Int8(info.dealloc), Datum::TimestampTz(info.stats_reset)].into()))
}

fn pgss_reset_1_11(call: &mut pgarbor_exec::native::NativeCall<'_, '_>) -> Result<Datum> {
    let userid = match call.args.first() {
        Some(Datum::Oid(o)) => *o,
        Some(Datum::Null) | None => 0,
        _ => return Err(PgError::internal("pg_stat_statements_reset userid argument is not oid")),
    };
    let dbid = match call.args.get(1) {
        Some(Datum::Oid(o)) => *o,
        Some(Datum::Null) | None => 0,
        _ => return Err(PgError::internal("pg_stat_statements_reset dbid argument is not oid")),
    };
    let queryid = match call.args.get(2) {
        Some(Datum::Int8(q)) => *q,
        Some(Datum::Null) | None => 0,
        _ => return Err(PgError::internal("pg_stat_statements_reset queryid argument is not bigint")),
    };
    let minmax_only = match call.args.get(3) {
        Some(Datum::Bool(b)) => *b,
        Some(Datum::Null) | None => false,
        _ => return Err(PgError::internal("pg_stat_statements_reset minmax_only argument is not boolean")),
    };
    let ts = crate::pg_stat_statements::global().reset(userid, dbid, queryid, minmax_only);
    Ok(Datum::TimestampTz(ts))
}

fn pgss_symbol(name: &str) -> Option<pgarbor_catalog::native::Symbol> {
    static F_1_12: pgarbor_exec::native::NativeFunction = pgarbor_exec::native::NativeFunction::Value(pgss_1_12);
    static F_INFO: pgarbor_exec::native::NativeFunction = pgarbor_exec::native::NativeFunction::Value(pgss_info);
    static F_RESET: pgarbor_exec::native::NativeFunction = pgarbor_exec::native::NativeFunction::Value(pgss_reset_1_11);
    match name {
        "pg_stat_statements_1_12" => Some(&F_1_12),
        "pg_stat_statements_info" => Some(&F_INFO),
        "pg_stat_statements_reset_1_11" => Some(&F_RESET),
        _ => None,
    }
}

static PGSS_LIBRARY: pgarbor_catalog::native::Library = pgarbor_catalog::native::Library {
    name: "pg_stat_statements",
    symbol: pgss_symbol,
};

fn ensure_pgss_registered() {
    static ONCE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    ONCE.get_or_init(|| pgarbor_exec::native::register(&PGSS_LIBRARY));
}

impl Drop for SessionServices<'_> {
    fn drop(&mut self) {
        ensure_pgss_registered();
    }
}

/// The services object (borrows session parts; module docs).
pub struct SessionServices<'a> {
    pub db: &'a Database,
    pub shared: &'a Arc<SessionShared>,
    pub prepared: &'a PreparedStore,
    pub listen: &'a RefCell<ListenState>,
    /// Names of the functions this session has compiled, by definition version.
    pub signatures: &'a RefCell<HashMap<u64, String>>,
    pub database_name: String,
    /// The statement runs inside a transaction block (explicit or implicit).
    pub in_block: bool,
    pub read_only: bool,
}

impl pgarbor_exec::replication_origin::ReplicationOrigins for SessionServices<'_> {
    fn all(&self) -> Result<Vec<(pgarbor_common::Oid, u64, u64)>> {
        self.db.engine().branches().replication_progress()
    }
    fn set_progress(&self, origin: pgarbor_common::Oid, progress: Option<(u64, u64)>) -> Result<()> {
        self.db.engine().branches().set_replication_progress(origin, progress)
    }
    fn session(&self) -> Option<pgarbor_common::Oid> {
        self.origin_sessions().get(&self.shared.id.0).map(|s| s.0)
    }
    fn set_session(&self, origin: Option<pgarbor_common::Oid>) {
        let mut all = self.origin_sessions();
        match origin {
            Some(origin) => all.insert(self.shared.id.0, (origin, None)),
            None => all.remove(&self.shared.id.0),
        };
    }
    fn holder(&self, origin: pgarbor_common::Oid) -> Option<i32> {
        let mut all = self.origin_sessions();
        // A backend that has ended holds nothing.
        all.retain(|pid, _| *pid == self.shared.id.0 || self.db.engine().has_session(SessionId(*pid)));
        all.iter().find(|(_, s)| s.0 == origin).map(|(pid, _)| *pid)
    }
    fn set_commit_position(&self, remote: Option<u64>) {
        if let Some(s) = self.origin_sessions().get_mut(&self.shared.id.0) {
            s.1 = remote;
        }
    }
}

impl SessionServices<'_> {
    fn origin_sessions(&self) -> std::sync::MutexGuard<'_, HashMap<i32, (pgarbor_common::Oid, Option<u64>)>> {
        self.db.inner.origin_sessions.lock().unwrap_or_else(|e| e.into_inner())
    }


    /// `role` must be superuser, or own this database, in the catalog of `branch`.
    #[cfg(test)]
    fn require_branch_admin(&self, branch: &str, role: &str) -> Result<()> {
        crate::branches::require_branch_admin(self.db, &self.database_name, branch, role)
    }

    fn check_replication_privilege(&self, role_oid: Oid, is_superuser: bool, action: &str) -> Result<()> {
        if is_superuser {
            return Ok(());
        }
        let branch = self.current_branch()?.unwrap_or_default();
        let (_, catalog) = crate::bootstrap::read_catalog(self.db, &branch)?;
        if catalog.role(role_oid).is_some_and(|r| r.superuser || r.replication) {
            return Ok(());
        }
        Err(PgError::new(
            pgarbor_common::SqlState::INSUFFICIENT_PRIVILEGE,
            format!("permission denied to {action} replication slot"),
        )
        .with_hint("Must be superuser or have REPLICATION attribute."))
    }

    fn max_slot_wal_keep_size_bytes(&self) -> i64 {
        let entries = self.db.inner.server.current().entries;
        let Some((_, raw)) = entries.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case("max_slot_wal_keep_size")) else {
            return -1;
        };
        let Some(def) = crate::guc_def::find_def("max_slot_wal_keep_size") else {
            return -1;
        };
        let Ok(mb) = crate::guc_value::parse_int(def, raw) else {
            return -1;
        };
        if mb < 0 { -1 } else { mb.saturating_mul(1024 * 1024) }
    }

    fn attach_internal_session(&self, role_oid: Oid) -> Result<pgarbor_core::SessionHandle> {
        let req = pgarbor_core::SessionRequest {
            branch: pgarbor_branches::BranchRef::id(self.shared.branch),
            database_oid: self.shared.database_oid,
            database_name: self.database_name.clone(),
            user: self.shared.user.clone(),
            authenticated_role: role_oid,
            application_name: "pgarbor-repl-slot".to_string(),
            client_addr: None,
            client_port: None,
            server_addr: None,
            server_port: None,
            tls: None,
            cancel_key_len: 4,
            internal: true,
            autovacuum: false,
        };
        self.db.inner.engine.attach_session(&req)
    }
}

/// PostgreSQL epoch (2000-01-01 00:00:00 UTC) in unix microseconds.
const PG_EPOCH_UNIX_US: i64 = 946_684_800_000_000;

/// Unix milliseconds (core diagnostics) -> `timestamptz` microseconds since 2000-01-01.
pub(crate) fn unix_ms_to_timestamptz(ms: u64) -> i64 {
    let ms = i64::try_from(ms).unwrap_or(i64::MAX / 1000);
    ms.saturating_mul(1000).saturating_sub(PG_EPOCH_UNIX_US)
}

/// Unix microseconds as a timestamptz.
pub(crate) fn unix_us_to_timestamptz(us: u64) -> i64 {
    i64::try_from(us).unwrap_or(i64::MAX).saturating_sub(PG_EPOCH_UNIX_US)
}

/// One `pg_stat_activity` row from the core diagnostics row (field-for-field, times converted).
fn activity_from_diag(r: pgarbor_core::diag::ActivityRow) -> ActivityRow {
    ActivityRow {
        datid: r.datid,
        datname: r.datname,
        pid: r.pid,
        number: r.number,
        leader_pid: r.leader_pid,
        usesysid: r.usesysid,
        usename: r.usename,
        application_name: r.application_name,
        client_addr: r.client_addr,
        client_hostname: r.client_hostname,
        client_port: r.client_port,
        server_addr: r.server_addr,
        server_port: r.server_port,
        tls: r.tls,
        backend_start: Some(unix_ms_to_timestamptz(r.backend_start_ms)),
        xact_start: r.xact_start_us.map(unix_us_to_timestamptz),
        query_start: r.query_start_us.map(unix_us_to_timestamptz),
        state_change: r.state_change_ms.map(unix_ms_to_timestamptz),
        wait_event_type: r.wait_event_type,
        wait_event: r.wait_event,
        state: r.state,
        backend_xid: r.backend_xid,
        backend_xmin: r.backend_xmin,
        query_id: r.query_id,
        query: r.query,
        backend_type: r.backend_type,
    }
}

/// One `pg_locks` row from the core diagnostics row (`waitstart` and the tuple's place converted).
fn lock_from_diag(r: pgarbor_core::diag::LockRow) -> Result<LockRow> {
    let place = match r.slot {
        Some(slot) => Some(pgarbor_types::tid::block_and_offset(&pgarbor_types::tid::from_rowid(slot)?)?),
        None => None,
    };
    // A shared catalog belongs to no database, and its locks do not take the fast path.
    let shared = r.locktype == "relation" && r.relation.is_some_and(|oid| pgarbor_catalog::vrel::pg_class::SHARED_CATALOGS.contains(&oid));
    Ok(LockRow {
        locktype: r.locktype,
        database: if shared { Some(0) } else { r.database },
        relation: r.relation,
        page: place.map(|(page, _)| page as i32),
        tuple: place.map(|(_, tuple)| tuple as i16),
        virtualxid: r.virtualxid,
        transactionid: r.transactionid,
        classid: r.classid,
        objid: r.objid,
        objsubid: r.objsubid,
        virtualtransaction: r.virtualtransaction,
        pid: r.pid,
        mode: r.mode,
        granted: r.granted,
        fastpath: r.fastpath && !shared,
        waitstart: r.waitstart_ms.map(unix_ms_to_timestamptz),
    })
}

/// One `pg_prepared_statements` row for a named prepared statement.
fn prepared_row(ps: &PreparedStatement) -> PreparedStatementRow {
    PreparedStatementRow {
        name: ps.name.clone(),
        statement: ps.text.clone(),
        prepare_time: ps.prepare_time,
        parameter_types: ps.param_types.iter().map(|t| t.oid).collect::<Vec<Oid>>(),
        result_types: ps.columns.as_ref().map(|cols| cols.iter().map(|c| c.type_oid).collect::<Vec<Oid>>()),
        from_sql: ps.from_sql,
        generic_plans: ps.generic_plans,
        custom_plans: ps.custom_plans,
    }
}

impl EngineServices for SessionServices<'_> {
    fn publish_copy_progress(&self, progress: Option<pgarbor_core::session::CopyProgress>) {
        self.shared.update_activity(|a| a.copy = progress);
    }
    fn transaction_ended(&self, committed: bool) {
        ensure_pgss_registered();
        let pid = self.shared.id.0;
        pgarbor_exec::large_object::end_transaction(pid);
        self.db.end_replayed_transaction(pid, committed);
        pgarbor_exec::cursors::end_transaction(self.session_key());
        let mut listen = self.listen.borrow_mut();
        if committed {
            self.db.inner.engine.stats().server().notify_queued(listen.notify_lengths());
            listen.at_commit(self.db.notify_hub(), pid);
        } else {
            listen.at_abort();
        }
    }
    fn subtransaction_started(&self) {
        self.listen.borrow_mut().begin_level(None);
    }
    fn subtransaction_ended(&self, rolled_back: bool) {
        let mut listen = self.listen.borrow_mut();
        if rolled_back {
            listen.rollback_level(None);
        }
        listen.release_level(None);
    }
    fn compiled_signature(&self, version: u64, current: String) -> String {
        self.signatures.borrow_mut().entry(version).or_insert(current).clone()
    }
    fn plpgsql_analysis(&self, key: &PlStatementKey, search_path: &PlSearchPath, snapshot: &CatalogSnapshot) -> Option<bool> {
        let mut seen = self.prepared.plpgsql.borrow_mut();
        let analysis = seen.get_mut(key)?;
        let inv = invalidation::diff(&analysis.snapshot, snapshot);
        if analysis.search_path != *search_path
            || invalidation::plan_is_stale(&analysis.deps, &inv, &analysis.snapshot, snapshot)
        {
            seen.remove(key);
            return None;
        }
        analysis.snapshot = snapshot.clone();
        Some(analysis.transform_null_equals)
    }
    fn plpgsql_analyzed(&self, key: PlStatementKey, analysis: PlAnalysis) {
        self.prepared.plpgsql.borrow_mut().insert(key, analysis);
    }
    fn plsql_plan(&self, key: &PlStatementKey, search_path: &PlSearchPath, snapshot: &CatalogSnapshot) -> Option<(bool, pgarbor_plan::Plan)> {
        let mut seen = self.prepared.plsql_plans.borrow_mut();
        let entry = seen.get_mut(key)?;
        let inv = invalidation::diff(&entry.snapshot, snapshot);
        if entry.search_path != *search_path
            || invalidation::plan_is_stale(&entry.deps, &inv, &entry.snapshot, snapshot)
        {
            seen.remove(key);
            return None;
        }
        entry.snapshot = snapshot.clone();
        Some((entry.transform_null_equals, entry.plan.clone()))
    }
    fn plsql_planned(&self, key: PlStatementKey, entry: PlSqlCachedPlan) {
        self.prepared.plsql_plans.borrow_mut().insert(key, entry);
    }
    fn forget_plpgsql_analyses(&self, function: Oid) {
        self.prepared.plpgsql.borrow_mut().retain(|key, _| key.function != function);
        self.prepared.plsql_plans.borrow_mut().retain(|key, _| key.function != function);
    }
    fn prepared_statement(&self, name: &str) -> Option<SessionPrepared> {
        if let Some(ps) = self.prepared.get(name).filter(|_| !self.prepared.dropped.borrow().contains(name)) {
            let columns = ps.columns.as_ref().map(|c| c.iter().map(|c| pgarbor_types::TypeId { oid: c.type_oid, typmod: c.type_mod }).collect());
            return Some(SessionPrepared { statement: ps.raw.clone(), param_types: ps.param_types.clone(), columns });
        }
        let queued = self.prepared.queued.borrow();
        let p = queued.iter().find(|p| p.name == name)?;
        Some(SessionPrepared { statement: pgarbor_sql::parse_one(&p.text).ok(), param_types: p.param_types.clone(), columns: None })
    }
    fn prepare_statement(&self, prepare: pgarbor_sql::ir::BoundPrepare) -> Result<()> {
        if self.prepared_statement(&prepare.name).is_some() {
            return Err(crate::prepared::duplicate_statement(&prepare.name));
        }
        self.prepared.queued.borrow_mut().push(prepare);
        Ok(())
    }
    fn deallocate_statement(&self, name: Option<&str>) -> Result<()> {
        let mut queued = self.prepared.queued.borrow_mut();
        let mut dropped = self.prepared.dropped.borrow_mut();
        match name {
            None => {
                queued.clear();
                dropped.extend(self.prepared.names());
            }
            Some(name) => {
                let before = queued.len();
                queued.retain(|p| p.name != name);
                let stored = self.prepared.get(name).is_some() && dropped.insert(name.to_string());
                if queued.len() == before && !stored {
                    return Err(crate::prepared::missing_statement(name));
                }
            }
        }
        Ok(())
    }
    fn session_key(&self) -> pgarbor_exec::context::SessionKey {
        ensure_pgss_registered();
        crate::portal::session_key(self.shared)
    }
    fn backend_pid(&self) -> i32 {
        ensure_pgss_registered();
        self.shared.id.0
    }
    fn activity(&self) -> Result<Vec<ActivityRow>> {
        let engine: &Engine = self.db.engine();
        let rows = diag::activity_rows(engine, Some(self.shared.branch))?;
        let mut rows: Vec<ActivityRow> = rows.into_iter().map(activity_from_diag).collect();
        if let Some((pid, start_ms)) = engine.checkpointer_info() {
            rows.push(ActivityRow {
                pid,
                backend_start: Some(unix_ms_to_timestamptz(start_ms)),
                wait_event_type: Some("Activity".into()),
                wait_event: Some("CheckpointerMain".into()),
                backend_type: "checkpointer".into(),
                ..ActivityRow::default()
            });
        }
        rows.extend(crate::autovacuum::launcher_row(self.db)?);
        Ok(rows)
    }
    fn copy_progress(&self) -> Result<Vec<CopyProgressRow>> {
        let engine: &Engine = self.db.engine();
        let rows = diag::copy_rows(engine, Some(self.shared.branch));
        Ok(rows
            .into_iter()
            .map(|r| {
                let p = r.progress;
                CopyProgressRow {
                    pid: r.pid,
                    datid: r.datid,
                    datname: r.datname,
                    usesysid: r.usesysid,
                    relid: p.relid,
                    from: p.from,
                    from_file: p.from_file,
                    bytes_processed: p.bytes_processed,
                    bytes_total: p.bytes_total,
                    tuples_processed: p.tuples_processed,
                    tuples_excluded: p.tuples_excluded,
                    tuples_skipped: p.tuples_skipped,
                }
            })
            .collect())
    }
    fn locks(&self) -> Result<Vec<LockRow>> {
        let engine: &Engine = self.db.engine();
        let rows = diag::lock_rows(engine, Some(self.shared.branch), Some(self.shared.id))?;
        rows.into_iter().map(lock_from_diag).collect()
    }
    fn prepared_xacts(&self) -> Result<Vec<PreparedXactRow>> {
        // timestamptz counts from 2000-01-01.
        const PG_EPOCH_UNIX_US: i64 = 946_684_800_000_000;
        let here = self.shared.branch;
        let all = self.db.engine().prepared_transactions();
        let rows = all.into_iter().filter(|p| p.branch == here).map(|p| PreparedXactRow {
            transaction: p.xid,
            gid: p.gid,
            prepared: i64::try_from(p.prepared_unix_us).unwrap_or(i64::MAX).saturating_sub(PG_EPOCH_UNIX_US),
            owner: p.owner,
            database: p.database,
        });
        Ok(rows.collect())
    }
    fn prepared_statements(&self) -> Result<Vec<PreparedStatementRow>> {
        let mut rows = Vec::new();
        // Named statements only: the unnamed statement is not listed by pg_prepared_statements.
        let dropped = self.prepared.dropped.borrow();
        for name in self.prepared.names().into_iter().filter(|name| !dropped.contains(name)) {
            if let Some(ps) = self.prepared.get(&name) {
                rows.push(prepared_row(ps));
            }
        }
        Ok(rows)
    }
    fn current_branch(&self) -> Result<Option<String>> {
        // Looked up by id, so a rename by another session is reflected.
        let all = self.db.inner.engine.branches().list(true)?;
        Ok(all.into_iter().find(|b| b.id == self.shared.branch).map(|b| b.name))
    }
    fn branches(&self) -> Result<Vec<BranchRow>> {
        let manager = self.db.inner.engine.branches();
        let all = manager.list(true)?;
        let default_id = manager.default_branch()?.map(|b| b.id);
        let (space, _) = pgarbor_branches::space::branch_space(self.db.inner.engine.container())?;
        let rows = all.iter().filter(|b| b.is_active()).map(|b| BranchRow {
            name: b.name.clone(),
            parent: b.parent.and_then(|id| all.iter().find(|p| p.id == id)).map(|p| p.name.clone()),
            created: unix_ms_to_timestamptz(b.created_unix_ms),
            fork_point: b.parent.map(|_| i64::try_from(b.created_at_seq.0).unwrap_or(i64::MAX)),
            size_bytes: space.iter().find(|s| s.id == b.id).map_or(0, |s| i64::try_from(s.bytes).unwrap_or(i64::MAX)),
            is_default: default_id == Some(b.id),
        });
        Ok(rows.collect())
    }
    fn table_at(&self, read: BranchTable, settings: Vec<(String, String)>) -> Result<BranchRows> {
        let current = self.current_branch()?.unwrap_or_default();
        crate::table_at::read(self.db, settings, &current, self.shared, read)
    }
    fn branch_admin(&self, op: BranchOp, role: &str) -> Result<()> {
        self.db.exec_branch_op(op, role, &self.database_name, self.shared.branch, self.in_block, self.read_only)
    }
    fn cursors(&self) -> Result<Vec<CursorRow>> {
        let mut rows = pgarbor_exec::cursors::listed(self.session_key());
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(rows)
    }
    fn replication_slots(&self) -> Result<Vec<pgarbor_catalog::session::ReplicationSlotRow>> {
        let engine: &Engine = self.db.engine();
        let rows = pgarbor_exec::ddl_repl::list_replication_slots(
            engine.logical_slots(),
            engine.logical_change_log(),
            self.max_slot_wal_keep_size_bytes(),
            Some(self.shared.branch),
        );
        Ok(rows
            .into_iter()
            .map(|r| pgarbor_catalog::session::ReplicationSlotRow {
                slot_name: r.slot_name,
                plugin: r.plugin,
                slot_type: r.slot_type,
                datoid: r.datoid,
                temporary: r.temporary,
                active: r.active,
                active_pid: r.active_pid,
                xmin: r.xmin,
                catalog_xmin: r.catalog_xmin,
                restart_lsn: r.restart_lsn,
                confirmed_flush_lsn: r.confirmed_flush_lsn,
                wal_status: r.wal_status,
                safe_wal_size: r.safe_wal_size,
                two_phase: r.two_phase,
                two_phase_at: None,
                inactive_since: None,
                conflicting: r.conflicting,
                invalidation_reason: r.invalidation_reason,
                failover: r.failover,
                synced: r.synced,
            })
            .collect())
    }
    fn create_logical_replication_slot(
        &self,
        req: &pgarbor_exec::context::CreateLogicalSlotRequest<'_>,
    ) -> Result<(String, u64)> {
        self.check_replication_privilege(req.role_oid, req.is_superuser, "create")?;
        if req.failover {
            return Err(PgError::unimplemented(
                "REPL-FAILOVER",
                "failover logical replication slots are not supported",
            ));
        }
        if req.wal_level != "logical" {
            return Err(PgError::new(
                pgarbor_common::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "logical decoding requires \"wal_level\" >= \"logical\"",
            )
            .with_hint("Set \"wal_level\" to \"logical\" and try again."));
        }
        let wal_level = pgarbor_core::logical_changes::WalLevel::parse(req.wal_level)?;
        let allowed_plugins = self
            .db
            .inner
            .server
            .current()
            .entries
            .iter()
            .rev()
            .find(|(k, _)| k.eq_ignore_ascii_case("output_plugin_libraries"))
            .filter(|(_, v)| !v.trim().is_empty())
            .map(|(_, v)| {
                v.split(',')
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|| {
                pgarbor_core::logical_slots::DEFAULT_OUTPUT_PLUGINS
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect()
            });
        let opts = pgarbor_core::logical_slots::CreateSlotOptions {
            name: req.name.to_owned(),
            plugin: req.plugin.to_owned(),
            temporary: req.temporary,
            two_phase: req.two_phase,
            failover: req.failover,
            export_snapshot: false,
            wal_level,
            allowed_plugins,
        };
        let tmp_handle = self.attach_internal_session(req.role_oid)?;
        let engine = &self.db.inner.engine;
        let created = engine.logical_slots().create_slot(
            engine,
            &tmp_handle,
            &opts,
            engine.logical_change_log(),
            Some(std::time::Duration::from_secs(5)),
        )?;
        Ok((created.slot.name, created.consistent_point_lsn))
    }
    fn drop_replication_slot(&self, name: &str, role_oid: Oid, is_superuser: bool) -> Result<()> {
        self.check_replication_privilege(role_oid, is_superuser, "drop")?;
        let tmp_handle = self.attach_internal_session(role_oid)?;
        pgarbor_exec::ddl_repl::drop_replication_slot(
            self.db.engine().logical_slots(),
            name,
            &tmp_handle,
        )
    }
    fn blocking_pids(&self, pid: i32) -> Result<Vec<i32>> {
        let engine: &Engine = self.db.engine();
        diag::blocking_pids(engine, SessionId(pid))
    }
    fn safe_snapshot_blocking_pids(&self, pid: i32) -> Vec<i32> {
        diag::safe_snapshot_blocking_pids(self.db.engine(), SessionId(pid))
    }
    fn replication_origins(&self) -> Option<&dyn pgarbor_exec::replication_origin::ReplicationOrigins> {
        Some(self)
    }
    fn held_memory(&self) -> Vec<pgarbor_catalog::session::MemoryContext> {
        use pgarbor_catalog::session::MemoryContext;
        let alloc = |name, level, ident, bytes, blocks| MemoryContext {
            name,
            kind: "AllocSet",
            ident,
            level,
            bytes,
            blocks,
            free_bytes: 0,
            free_chunks: 0,
        };
        let mut all = Vec::new();
        // CacheMemoryContext and its catalog/function caches (level 2 + level 3 children, matching PG mcxt.c).
        let sigs = self.signatures.borrow();
        let sig_bytes: u64 = sigs.values().map(|s| s.capacity() as u64).sum();
        let sig_blocks = sigs.len() as u64;
        drop(sigs);
        all.push(alloc("CacheMemoryContext", 2, None, 0, 0));
        all.push(alloc("Relcache by OID", 3, None, 0, 0));
        all.push(alloc("CatCache", 3, None, sig_bytes, sig_blocks));
        for name in self.prepared.names() {
            let Some(ps) = self.prepared.get(&name) else { continue };
            let types = (ps.declared.capacity() + ps.param_types.capacity()) * std::mem::size_of::<pgarbor_types::TypeId>();
            let bytes = ps.name.capacity() + ps.text.capacity() + types;
            let blocks = [ps.name.capacity(), ps.text.capacity(), ps.declared.capacity(), ps.param_types.capacity()];
            all.push(alloc(
                "CachedPlanSource",
                2,
                Some(ps.text.clone()),
                bytes as u64,
                blocks.iter().filter(|c| **c > 0).count() as u64,
            ));
        }
        let sort_mem = pgarbor_exec::cursors::active_sort_memory(self.session_key());
        for c in pgarbor_exec::cursors::listed(self.session_key()) {
            all.push(alloc(
                "PortalContext",
                2,
                Some(c.name.clone()),
                (c.name.len() + c.statement.len()) as u64,
                u64::from(!c.name.is_empty()) + u64::from(!c.statement.is_empty()),
            ));
            for (_, total_bytes, blocks, free_bytes) in sort_mem.iter().filter(|(n, ..)| n == &c.name) {
                all.push(MemoryContext {
                    name: "Caller tuples",
                    kind: "Bump",
                    ident: None,
                    level: 3,
                    bytes: *total_bytes,
                    blocks: *blocks,
                    free_bytes: *free_bytes,
                    free_chunks: 0,
                });
            }
        }
        all
    }
    fn server_log(&self, message: &str) {
        self.db.server_log(message);
    }
    fn request_memory_log(&self, pid: i32) -> bool {
        self.db.engine().request_memory_log(SessionId(pid))
    }
    fn database_file(&self) -> Option<std::path::PathBuf> {
        self.db.engine().container().host_path()
    }
    fn server_start_time(&self) -> i64 {
        self.db.inner.start_time_us
    }
    fn config_load_time(&self) -> i64 {
        self.db.inner.conf_load_time_us.load(Ordering::Relaxed)
    }
    fn reload_config(&self) -> Result<()> {
        crate::guc_system::reload_server_settings_atomic(self.db)?;
        if let Some(autovacuum) = &self.db.autovacuum {
            autovacuum.reloaded();
        }
        self.db.run_reload_hooks()?;
        self.db.inner.conf_load_time_us.store(crate::ctx_build::now_pg_us()?, Ordering::Relaxed);
        Ok(())
    }
    fn current_query(&self) -> Option<String> {
        ensure_pgss_registered();
        Some(self.shared.activity().query)
    }
    fn backend_role(&self, pid: i32) -> Option<Oid> {
        // A backend of another branch is not in this session's pg_stat_activity, so it is unknown here.
        self.db.engine().sessions().get(SessionId(pid)).filter(|s| s.branch == self.shared.branch).map(|s| s.authenticated_role)
    }
    fn cancel_backend(&self, pid: i32, terminate: bool) -> Result<bool> {
        if self.backend_role(pid).is_none() {
            return Ok(false);
        }
        let engine: &Engine = self.db.engine();
        let target_id = SessionId(pid);
        if terminate {
            engine.terminate_backend(target_id)
        } else {
            engine.cancel_backend(target_id)
        }
    }
    fn notify(&self, channel: &str, payload: &str) -> Result<()> {
        // Queued in the session's pending LISTEN/NOTIFY state; delivered when the transaction commits.
        let mut listen = self
            .listen
            .try_borrow_mut()
            .map_err(|_| PgError::internal("LISTEN/NOTIFY state is busy"))?;
        listen.queue_notify(channel, payload)
    }
    fn notification_queue_usage(&self) -> f64 {
        self.db.inner.notify.queue_usage()
    }
    fn listening_channels(&self) -> Vec<String> {
        self.db.inner.notify.listening(self.shared.id.0)
    }
    fn database_name(&self) -> String {
        ensure_pgss_registered();
        self.database_name.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::SessionOptions;
    use pgarbor_common::SqlState;

    #[test]
    fn unix_ms_maps_to_pg_epoch() {
        assert_eq!(unix_ms_to_timestamptz(946_684_800_000), 0);
        assert_eq!(unix_ms_to_timestamptz(946_684_800_001), 1_000);
        assert_eq!(unix_ms_to_timestamptz(0), -PG_EPOCH_UNIX_US);
    }

    #[test]
    fn unix_ms_conversion_does_not_overflow() {
        // Huge inputs saturate instead of wrapping.
        let v = unix_ms_to_timestamptz(u64::MAX);
        assert!(v > 0);
    }

    #[test]
    fn target_superuser_can_administer_branch_without_matching_database() {
        let db = Database::in_memory().expect("in-memory database");
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        s.simple_query("CREATE ROLE plain").expect("create role");
        db.create_branch("dev", "main").expect("create branch");
        let shared = s.handle.shared().clone();
        let svc = SessionServices {
            db: &db,
            shared: &shared,
            prepared: &s.prepared,
            listen: &s.listen,
            database_name: "missing".to_string(),
            in_block: false,
            read_only: false,
            signatures: &s.signatures,
        };
        svc.require_branch_admin("dev", "postgres").expect("target superuser");
        assert_eq!(svc.require_branch_admin("dev", "plain").unwrap_err().sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);
        assert_eq!(svc.require_branch_admin("dev", "absent").unwrap_err().sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);
    }

    #[test]
    fn activity_and_notify_over_session() {
        let db = Database::in_memory().expect("in-memory database");
        let s = db.session("main", SessionOptions::default()).expect("session");
        let shared = s.handle.shared().clone();
        let svc = SessionServices {
            db: &db,
            shared: &shared,
            prepared: &s.prepared,
            listen: &s.listen,
            signatures: &s.signatures,
            database_name: "postgres".to_string(),
            in_block: false,
            read_only: false,
        };
        let rows = svc.activity().expect("activity");
        assert_eq!(rows.iter().filter(|r| r.pid == svc.backend_pid()).count(), 1);
        svc.notify("ch", "hi").expect("notify");
        assert_eq!(s.listen.borrow().notifies, vec![("ch".to_string(), "hi".to_string())]);
    }

    #[test]
    fn logical_slot_create_list_drop_and_guards() {
        let db = Database::in_memory().expect("in-memory database");
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        s.simple_query("CREATE ROLE plain_user LOGIN; CREATE ROLE repl_user LOGIN REPLICATION;")
            .expect("roles");
        let shared = s.handle.shared().clone();
        let svc = SessionServices {
            db: &db,
            shared: &shared,
            prepared: &s.prepared,
            listen: &s.listen,
            signatures: &s.signatures,
            database_name: "postgres".to_string(),
            in_block: false,
            read_only: false,
        };
        let req = pgarbor_exec::context::CreateLogicalSlotRequest {
            name: "s1",
            plugin: "pgoutput",
            temporary: false,
            two_phase: false,
            failover: false,
            role_oid: 10,
            is_superuser: true,
            wal_level: "replica",
        };
        assert_eq!(svc.create_logical_replication_slot(&req).unwrap_err().sqlstate.code(), "55000");

        let mut failover_req = req;
        failover_req.wal_level = "logical";
        failover_req.failover = true;
        let err = svc.create_logical_replication_slot(&failover_req).unwrap_err();
        assert_eq!(err.sqlstate.code(), "0A000");

        let mut ok_req = req;
        ok_req.wal_level = "logical";
        let (slot_name, _lsn) = svc.create_logical_replication_slot(&ok_req).expect("create slot");
        assert_eq!(slot_name, "s1");

        let slots = svc.replication_slots().expect("list slots");
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].slot_name, "s1");
        assert_eq!(slots[0].safe_wal_size, None);

        // Non-superuser without REPLICATION is rejected.
        let plain_oid = db
            .inner
            .engine
            .branches()
            .list(true)
            .ok()
            .and_then(|_| crate::bootstrap::read_catalog(&db, "main").ok())
            .and_then(|(_, c)| c.role_by_name("plain_user").map(|r| r.oid))
            .expect("plain_user oid");
        assert_eq!(
            svc.drop_replication_slot("s1", plain_oid, false).unwrap_err().sqlstate.code(),
            "42501"
        );

        // REPLICATION role can drop.
        let repl_oid = crate::bootstrap::read_catalog(&db, "main")
            .expect("catalog")
            .1
            .role_by_name("repl_user")
            .expect("repl_user")
            .oid;
        svc.drop_replication_slot("s1", repl_oid, false).expect("drop slot");
        assert!(svc.replication_slots().expect("list slots").is_empty());
    }
}
