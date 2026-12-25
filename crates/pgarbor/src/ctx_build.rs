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
use std::sync::Arc;
use std::rc::Rc;
use pgarbor_sql::printer::SqlPrinter;
use pgarbor_common::time::{SystemTime, UNIX_EPOCH};

use pgarbor_catalog::model::stats::RowsWritten;
use pgarbor_catalog::{invalidation, CatalogEnv, CatalogSnapshot};
use pgarbor_common::{PgError, Result};
use pgarbor_exec::{ExecContext, SessionEnv};
use pgarbor_plan::inline::FunctionInlining;
use pgarbor_plan::plan::ColumnDesc;
use pgarbor_plan::PlanContext;
use pgarbor_sql::{BindContext, BindSession};
use pgarbor_types::registry::base_type_and_typmod;
use pgarbor_types::{Datum, TypeEnv, TypeId};

use crate::engine_info::SessionServices;
use crate::guc_derive;
use crate::session::Session;
use crate::types::ColumnInfo;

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

fn rows_written_by(txn: &pgarbor_core::txn::Txn) -> pgarbor_plan::context::RowsWrittenFn<'_> {
    Box::new(move |table| txn.rows_written(table).map(|(rows, versions)| Some(RowsWritten { rows, versions })))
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
        let env = env
            .with_row_security(guc_derive::row_security(&self.guc)?)
            .with_replica_role(guc_derive::replica_role(&self.guc)?)
            .with_restricted_kinds(guc_derive::restricted_kinds(&self.guc)?)
            .with_check_function_bodies(guc_derive::check_function_bodies(&self.guc)?)
            .with_standard_strings(guc_derive::standard_conforming_strings(&self.guc)?).with_escape_string_warning(guc_derive::escape_string_warning(&self.guc)?)
            .with_icu_validation_level(guc_derive::icu_validation_level(&self.guc)?)
            .with_io_config(guc_derive::io_config(&self.guc)?)
            .with_plpgsql_extra_checks(
                guc_derive::plpgsql_extra_checks(&self.guc, "plpgsql.extra_errors"),
                guc_derive::plpgsql_extra_checks(&self.guc, "plpgsql.extra_warnings"),
            );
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
            if let Some(old) = self.env.clone() {
                if old.snapshot().ptr_eq(&snap) {
                    return self.reuse_env(old);
                }
            }
            self.note_catalog_change(&snap);
            let sp = guc_derive::search_path(&self.guc)?;
            let env = CatalogEnv::new(snap, &sp, self.user_oid)?
                .with_temp_namespace(self.temp_namespace_oid(), &sp)?
                .with_session(self.session_user_oid, self.database_oid)
                .with_row_security(guc_derive::row_security(&self.guc)?)
            .with_replica_role(guc_derive::replica_role(&self.guc)?)
                .with_check_function_bodies(guc_derive::check_function_bodies(&self.guc)?)
                .with_standard_strings(guc_derive::standard_conforming_strings(&self.guc)?).with_escape_string_warning(guc_derive::escape_string_warning(&self.guc)?)
                .with_plpgsql_extra_checks(
                    guc_derive::plpgsql_extra_checks(&self.guc, "plpgsql.extra_errors"),
                    guc_derive::plpgsql_extra_checks(&self.guc, "plpgsql.extra_warnings"),
                )
                .with_icu_validation_level(guc_derive::icu_validation_level(&self.guc)?)
                .with_io_config(guc_derive::io_config(&self.guc)?)
                .with_printer(std::sync::Arc::new(SqlPrinter))
                .with_branch_catalogs(crate::table_at::catalogs(&self.db, &sp, self.user_oid, self.database_oid))
                .with_record_shapes(self.record_shapes.clone())
                .with_reads_role_oids(self.reads_role_oids).with_restricted_kinds(guc_derive::restricted_kinds(&self.guc)?);
            self.env = Some(env.clone());
            return Ok(env);
        }

        // Step 2: bootstrap a branch created before its catalog existed, then read the snapshot
        // through the statement's transaction view.
        self.ensure_bootstrapped()?;
        let snap = {
            let txn = self
                .txn
                .as_mut()
                .ok_or_else(|| PgError::internal("catalog environment requested without a transaction"))?;
            let kv = txn.kv("SELECT");
            self.db.inner.catalog_cache.snapshot(&kv)?
        };

        // The catalog as of the transaction's snapshot, if another transaction changed it since.
        let indexed_later: Vec<_> = self.txn.as_ref().map_or_else(Vec::new, |t| t.indexed_later().collect());
        let (then, changed) = match self.txn.as_ref().and_then(|t| t.snapshot_with_catalog()) {
            Some(view) => {
                let own = |key: Vec<u8>| self.txn.as_ref().is_some_and(|t| t.has_written_key(&key));
                let changed = own(pgarbor_catalog::ddl_lock_key()) || own(pgarbor_catalog::shared_ddl_lock_key());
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

        let snapshot_xids = then.as_ref().and_then(|_| self.txn.as_ref()).map(|t| {
            let xids = t.xid_snapshot();
            (xids.xmax, xids.running)
        });

        // Until the transaction writes, its view of the catalog is the committed one.
        let committed = if self.txn.as_ref().is_some_and(|t| t.has_written()) {
            self.committed_catalog()?
        } else {
            snap.clone()
        };

        let sp = guc_derive::search_path(&self.guc)?;
        let row_security = guc_derive::row_security(&self.guc)?;
        let check_bodies = guc_derive::check_function_bodies(&self.guc)?;
        let icu_validation = guc_derive::icu_validation_level(&self.guc)?;
        let xchecks_errors = guc_derive::plpgsql_extra_checks(&self.guc, "plpgsql.extra_errors");
        let xchecks_warnings = guc_derive::plpgsql_extra_checks(&self.guc, "plpgsql.extra_warnings");
        let io = guc_derive::io_config(&self.guc)?;
        let user = self.user_oid;
        let session_user = self.session_user_oid;
        let database = self.database_oid;

        // Step 3a: keep the current env when nothing it depends on changed.
        if let Some(old) = &self.env {
            if old.snapshot().ptr_eq(&snap)
                && old.snapshot().reads_same_partitions(&snap)
                && old.current_user() == user
                && old.session_user() == session_user
                && old.database() == database
                && old.row_security() == row_security
                && old.check_function_bodies() == check_bodies
                && old.icu_validation_level() == icu_validation
                && old.io_config() == &io
                && old.follows(&sp)
                && old.icu_validation_level() == icu_validation
            {
                let catalogs = crate::table_at::catalogs(&self.db, &sp, user, database);
                let env = old
                    .clone()
                    .with_plpgsql_extra_checks(xchecks_errors, xchecks_warnings)
                    .with_committed(Some(committed))
                    .with_transaction_catalog(then, changed)
                    .with_snapshot_xids(snapshot_xids)
                    .with_indexed_later(indexed_later)
                    .with_shown_catalog(shown)
                    .with_branch_catalogs(catalogs);
                return self.reuse_env(env);
            }
        }

        // Step 3b: rebuild. A changed snapshot marks the prepared statements for revalidation.
        self.note_catalog_change(&snap);
        let env = CatalogEnv::new(snap, &sp, user)?.with_temp_namespace(self.temp_namespace_oid(), &sp)?.with_session(session_user, database).with_row_security(row_security).with_replica_role(guc_derive::replica_role(&self.guc)?).with_check_function_bodies(check_bodies).with_standard_strings(guc_derive::standard_conforming_strings(&self.guc)?).with_escape_string_warning(guc_derive::escape_string_warning(&self.guc)?).with_plpgsql_extra_checks(xchecks_errors, xchecks_warnings).with_icu_validation_level(icu_validation).with_io_config(io).with_committed(Some(committed)).with_transaction_catalog(then, changed).with_snapshot_xids(snapshot_xids).with_indexed_later(indexed_later).with_shown_catalog(shown).with_printer(std::sync::Arc::new(SqlPrinter)).with_branch_catalogs(crate::table_at::catalogs(&self.db, &sp, self.user_oid, self.database_oid)).with_record_shapes(self.record_shapes.clone()).with_reads_role_oids(self.reads_role_oids).with_restricted_kinds(guc_derive::restricted_kinds(&self.guc)?);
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
        // Derived from the activity record; 0 when no transaction.
        self.handle
            .shared()
            .activity()
            .xact_start_us
            .map(|us| (us as i64) - PG_EPOCH_OFFSET_US)
            .unwrap_or(0)
    }

    /// `statement_timestamp()`.
    pub(crate) fn statement_timestamp(&self) -> Result<i64> {
        let started = self
            .handle
            .shared()
            .activity()
            .query_start_us
            .map(|us| (us as i64) - PG_EPOCH_OFFSET_US)
            .filter(|&ts| ts >= self.txn_timestamp());
        match started {
            Some(ts) => Ok(ts),
            None => now_pg_us(),
        }
    }

    /// `BindContext` over `env` (module docs). The statement timestamp is the transaction start, so
    /// `now()` and the special date literals are stable inside a transaction.
    pub(crate) fn bind_context<'a>(&'a self, env: &'a CatalogEnv, declared: Vec<TypeId>) -> Result<BindContext<'a>> {
        Ok(BindContext {
            env,
            session: BindSession { database: self.database_name().to_string() },
            io_config: guc_derive::io_config(&self.guc)?,
            statement_timestamp: self.txn_timestamp(),
            declared_params: declared,
            transform_null_equals: guc_derive::transform_null_equals(&self.guc)?,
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
        let mut options = guc_derive::plan_options(&self.guc)?;
        options.for_explain = for_explain;
        if self.declaring.is_some() {
            options.cursor_fraction = guc_derive::cursor_fraction(&self.guc)?;
        }
        Ok(PlanContext { env, param_types, param_values, options, rows_written: self.txn.as_ref().map(rows_written_by), notices: Default::default(), functions: FunctionInlining::new(move || self.bind_context(env, Vec::new()).map(Into::into)) })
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
        let io = guc_derive::io_config(&self.guc)?;
        let statement_ts = self.statement_timestamp()?;
        let txn_ts = self.txn_timestamp();
        let database_name = self.database_name().to_string();
        let in_block = self.prevent_in_transaction_block(command).is_err();
        let top_level = self.block == crate::txn_block::BlockState::Started;

        let client_min = self.guc.show("client_min_messages").unwrap_or_default();
        let notice_sink = self.notice_sink.clone();
        let (result, notices, catalog_changed, new_env) = {
            let Session { txn, guc, rng, prepared, db, handle, listen, signatures, pending_notices, deferred, mid_statement_commit, notices_sent, kept_members, .. } = self;
            let txn = txn
                .as_mut()
                .ok_or_else(|| PgError::internal("statement execution requested without a transaction"))?;
            let read_only = txn.is_read_only();
            txn.stats().set_counting(guc.show("track_counts").map_or(true, |v| v != "off"));
            // A statement that waited may be run again: what it does from here on can be undone.
            txn.set_statement_basis(Some(Basis(Arc::new(env.snapshot().clone()))));
            let mark = txn.mark_attempt()?;
            let mut kv = txn.kv(command);
            kv.set_no_key_update(false);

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
            se.params = params;
            se.param_types = param_types;

            let mut cx = ExecContext::new(&mut kv, se);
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
            *ahead.client_min.borrow_mut() = client_min.clone();
            let waiting = notice_sink.map(|sink| {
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
            let outcome = f(&mut cx);
            drop(waiting);
            match &outcome {
                Ok(_) => cx.stmt.deferred.release_level(level),
                Err(_) => cx.stmt.deferred.rollback_level(level),
            }
            let abandoned = matches!(&outcome, Err(e) if is_catalog_retry(e)) && !cx.stmt.ended_transaction;
            let ended = pgarbor_exec::restart::end(&mut cx, attempt, abandoned);
            std::mem::swap(&mut cx.stmt.deferred, deferred);
            *mid_statement_commit |= cx.stmt.ended_transaction;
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
            match abandoned {
                true => {
                    *notices_sent += ahead.sent.get();
                    txn.abandon_attempt(mark)?;
                    // Functions' PREPARE and DEALLOCATE run again with them.
                    prepared.queued.take();
                    prepared.dropped.take();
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
}
