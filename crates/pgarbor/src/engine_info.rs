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

use pgarbor_catalog::session::{ActivityRow, BranchOp, CopyProgressRow, BranchRows, BranchTable, BranchRow, CursorRow, LockRow, PreparedStatementRow, PreparedXactRow};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_core::{diag, Engine, SessionId, SessionShared};
use pgarbor_exec::context::{PlAnalysis, PlSearchPath, PlSqlCachedPlan, PlStatementKey, SessionPrepared};
use pgarbor_exec::EngineServices;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::database::Database;
use pgarbor_catalog::invalidation;
use pgarbor_catalog::CatalogSnapshot;
use crate::notify::ListenState;
use crate::prepared::PreparedStore;

#[path = "engine_info_helpers.rs"]
mod engine_info_helpers;
#[path = "engine_info_repl.rs"]
mod engine_info_repl;

use engine_info_helpers::{
    activity_from_diag, ensure_pgss_registered, lock_from_diag, prepared_row, PG_EPOCH_UNIX_US,
};
pub(crate) use engine_info_helpers::{unix_ms_to_timestamptz, unix_us_to_timestamptz};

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
    fn max_active(&self) -> usize {
        self.db
            .server_setting("max_active_replication_origins")
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(10)
    }
    fn active_count(&self) -> usize {
        let mut all = self.origin_sessions();
        all.retain(|pid, _| *pid == self.shared.id.0 || self.db.engine().has_session(SessionId(*pid)));
        let distinct: std::collections::HashSet<Oid> = all.values().map(|s| s.0).collect();
        distinct.len()
    }
    fn try_setup_session(&self, origin: Oid) -> Result<()> {
        let max_active = self.max_active();
        if max_active == 0 {
            return Err(PgError::new(
                pgarbor_common::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "cannot query or manipulate replication origin when max_active_replication_origins is 0",
            ));
        }
        let mut all = self.origin_sessions();
        if all.contains_key(&self.shared.id.0) {
            return Err(PgError::new(
                pgarbor_common::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "cannot setup replication origin when one is already setup",
            ));
        }
        all.retain(|pid, _| *pid == self.shared.id.0 || self.db.engine().has_session(SessionId(*pid)));
        if let Some((pid, _)) = all.iter().find(|(_, s)| s.0 == origin) {
            return Err(PgError::new(
                pgarbor_common::SqlState::OBJECT_IN_USE,
                format!("replication origin with ID {origin} is already active for PID {pid}"),
            ));
        }
        let distinct: std::collections::HashSet<Oid> = all.values().map(|s| s.0).collect();
        if distinct.len() >= max_active {
            return Err(PgError::new(
                pgarbor_common::SqlState(*b"53400"),
                format!("could not find free replication state slot for replication origin with ID {origin}"),
            )
            .with_hint("Increase \"max_active_replication_origins\" and try again."));
        }
        all.insert(self.shared.id.0, (origin, None));
        Ok(())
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
        engine_info_repl::replication_slots(self)
    }
    fn stat_replication(&self) -> Result<Vec<pgarbor_catalog::session::StatReplicationRow>> {
        engine_info_repl::stat_replication(self)
    }
    fn create_logical_replication_slot(
        &self,
        req: &pgarbor_exec::context::CreateLogicalSlotRequest<'_>,
    ) -> Result<(String, u64)> {
        engine_info_repl::create_logical_replication_slot(self, req)
    }
    fn drop_replication_slot(&self, name: &str, role_oid: Oid, is_superuser: bool) -> Result<()> {
        engine_info_repl::drop_replication_slot(self, name, role_oid, is_superuser)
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
        validate_replication_config_on_reload(self.db);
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
    fn listen(&self, channel: &str) -> Result<()> {
        let mut listen = self
            .listen
            .try_borrow_mut()
            .map_err(|_| PgError::internal("LISTEN/NOTIFY state is busy"))?;
        listen.queue_op(crate::notify::ListenOp::Listen(channel.to_string()));
        Ok(())
    }
    fn load_library(&self, guc: &dyn pgarbor_exec::GucAccess, file: &str, is_superuser: bool) -> Result<Vec<PgError>> {
        crate::session_load::load_library(guc, is_superuser, file)
    }
    fn unlisten(&self, channel: Option<&str>) -> Result<()> {
        let op = match channel {
            Some(c) => crate::notify::ListenOp::Unlisten(c.to_string()),
            None => crate::notify::ListenOp::UnlistenAll,
        };
        let mut listen = self
            .listen
            .try_borrow_mut()
            .map_err(|_| PgError::internal("LISTEN/NOTIFY state is busy"))?;
        listen.queue_op(op);
        Ok(())
    }
    fn discard_plans(&self) -> Result<()> {
        self.prepared
            .plpgsql
            .try_borrow_mut()
            .map_err(|_| PgError::internal("plan cache state is busy"))?
            .clear();
        self.prepared
            .plsql_plans
            .try_borrow_mut()
            .map_err(|_| PgError::internal("plan cache state is busy"))?
            .clear();
        self.prepared.plans_discarded.set(true);
        pgarbor_exec::plpgsql::hook::forget_statements(self.shared.id.0);
        Ok(())
    }
    fn discard_sequences(&self) -> Result<()> {
        self.shared.sequences.lock().unwrap_or_else(|e| e.into_inner()).reset_cache();
        Ok(())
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

fn validate_replication_config_on_reload(db: &Database) -> Vec<String> {
    let mut warnings = Vec::new();
    let bool_on = |n| db.server_setting(n).is_some_and(|v| crate::guc_value::parse_bool(&v).ok().flatten() == Some(true));
    if let (Some(raw), Some(def)) = (db.server_setting("archive_timeout"), crate::guc_def::find_def("archive_timeout"))
        && let Err(e) = crate::guc_value::parse_int(def, &raw)
    {
        warnings.push(format!("WARNING: invalid value for parameter \"archive_timeout\": {}", e.message));
    }
    if let Some(raw) = db.server_setting("synchronized_standby_slots").filter(|s| !s.trim().is_empty())
        && raw.split(',').any(|p| {
            let s = p.trim();
            let s = s.strip_prefix('"').and_then(|r| r.strip_suffix('"')).unwrap_or(s);
            s.is_empty() || s.len() > 63 || !s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
    {
        warnings.push("WARNING: invalid value for parameter \"synchronized_standby_slots\"".into());
    }
    if let Some(raw) = db.server_setting("synchronous_standby_names").filter(|s| !s.trim().is_empty()) {
        let (mut d, mut q) = (0i32, false);
        for c in raw.chars() {
            if c == '"' { q = !q; } else if !q && c == '(' { d += 1; } else if !q && c == ')' { d -= 1; if d < 0 { break; } }
        }
        if q || d != 0 {
            warnings.push("WARNING: invalid value for parameter \"synchronous_standby_names\"".into());
        }
    }
    if bool_on("sync_replication_slots") {
        if !bool_on("hot_standby_feedback") {
            warnings.push("WARNING: bad configuration for slot synchronization: \"sync_replication_slots\" requires \"hot_standby_feedback\" to be enabled.".into());
        }
        if db.server_setting("primary_slot_name").is_none_or(|s| s.trim().is_empty()) {
            warnings.push("WARNING: bad configuration for slot synchronization: \"sync_replication_slots\" requires \"primary_slot_name\" to be specified.".into());
        }
    }
    for w in &warnings { db.server_log(w); }
    warnings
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
    fn replication_origin_session_setup_enforces_max_active_replication_origins() {
        let db_zero = Database::create(
            "memory.pga",
            crate::OpenOptions {
                settings: vec![("max_active_replication_origins".into(), "0".into())],
                ..crate::OpenOptions::in_memory()
            },
        )
        .expect("db zero");
        let mut s = db_zero.session("main", SessionOptions::default()).expect("session");
        s.simple_query("SELECT pg_replication_origin_create('o1')").expect("create");
        let err = s
            .simple_query("SELECT pg_replication_origin_session_setup('o1')")
            .expect_err("max_active=0 must reject setup");
        assert_eq!(err.sqlstate.code(), "55000");
        assert_eq!(
            err.message,
            "cannot query or manipulate replication origin when max_active_replication_origins is 0"
        );

        let db_one = Database::create(
            "memory.pga",
            crate::OpenOptions {
                settings: vec![("max_active_replication_origins".into(), "1".into())],
                ..crate::OpenOptions::in_memory()
            },
        )
        .expect("db one");
        let mut s1 = db_one.session("main", SessionOptions::default()).expect("s1");
        let mut s2 = db_one.session("main", SessionOptions::default()).expect("s2");
        s1.simple_query("SELECT pg_replication_origin_create('a')").expect("create a");
        s1.simple_query("SELECT pg_replication_origin_create('b')").expect("create b");
        s1.simple_query("SELECT pg_replication_origin_session_setup('a')").expect("setup a");
        let err = s2
            .simple_query("SELECT pg_replication_origin_session_setup('b')")
            .expect_err("limit exceeded must reject setup");
        assert_eq!(err.sqlstate.code(), "53400");
        assert_eq!(
            err.message,
            "could not find free replication state slot for replication origin with ID 2"
        );
        assert_eq!(
            err.hint.as_deref(),
            Some("Increase \"max_active_replication_origins\" and try again.")
        );
    }

    #[test]
    fn replication_origin_try_setup_session_is_atomic_under_race() {
        use pgarbor_exec::replication_origin::ReplicationOrigins;
        let db = Database::create(
            "memory.pga",
            crate::OpenOptions {
                settings: vec![("max_active_replication_origins".into(), "1".into())],
                ..crate::OpenOptions::in_memory()
            },
        )
        .expect("db");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let run = |origin_oid: Oid| {
            let db = db.clone();
            let barrier = std::sync::Arc::clone(&barrier);
            std::thread::spawn(move || {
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
                barrier.wait();
                let res = svc.try_setup_session(origin_oid);
                // Hold session alive until both threads have completed setup attempt.
                barrier.wait();
                res
            })
        };
        let t1 = run(1);
        let t2 = run(2);
        let r1 = t1.join().expect("t1");
        let r2 = t2.join().expect("t2");
        let ok_count = usize::from(r1.is_ok()) + usize::from(r2.is_ok());
        assert_eq!(ok_count, 1, "exactly one racer must win: r1={r1:?}, r2={r2:?}");
        let err = r1.err().or_else(|| r2.err()).expect("one error");
        assert_eq!(err.sqlstate.code(), "53400");
    }

    #[test]
    fn reload_config_warns_on_invalid_replication_gucs() {
        let settings = [
            ("sync_replication_slots", "on"), ("hot_standby_feedback", "off"),
            ("synchronized_standby_slots", "BadSlot"), ("synchronous_standby_names", "FIRST 1 (a"),
        ].into_iter().map(|(k, v)| (k.into(), v.into())).collect();
        let db = Database::create("memory.pga", crate::OpenOptions { settings, ..crate::OpenOptions::in_memory() }).expect("db");
        let logs = validate_replication_config_on_reload(&db);
        for pat in ["hot_standby_feedback", "primary_slot_name", "synchronized_standby_slots", "synchronous_standby_names"] {
            assert!(logs.iter().any(|l| l.contains(pat)), "missing warning for {pat}: {logs:?}");
        }
    }
}
