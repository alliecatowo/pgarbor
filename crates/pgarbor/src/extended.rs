//! Extended query protocol primitives (lease API-10, north-star). The wire layer maps each frontend
//! message to one method and sends the backend messages described here.
//!
//! | message | method | backend answer |
//! |---|---|---|
//! | Parse(name, query, param OIDs) | [`Session::parse`] | ParseComplete |
//! | Bind(portal, stmt, formats, params, result formats) | [`Session::bind`] | BindComplete |
//! | Describe('S', name) | [`Session::describe_statement`] | ParameterDescription + RowDescription/NoData |
//! | Describe('P', name) | [`Session::describe_portal`] | RowDescription/NoData |
//! | Execute(portal, max_rows) | [`Session::execute`] | DataRow*, then CommandComplete / EmptyQueryResponse / PortalSuspended |
//! | Close('S'/'P', name) | [`Session::close_statement`] / [`Session::close_portal`] | CloseComplete (closing a missing object is NOT an error) |
//! | Sync | [`Session::sync`] | ReadyForQuery(status) |
//! | Flush | (wire only) | - |
//!
//! ## Transactions (PG `exec_*_message`, `finish_xact_command` at Sync)
//! * Every message first calls `ensure_txn()` (Idle -> Started: an implicit transaction that lasts until
//!   Sync). After the FIRST Execute completes while still `Started`, switch to the implicit block
//!   (`begin_implicit_block`, `pipelining = true`) so later statements before Sync share the transaction
//!   (PG pipelining semantics).
//! * An error in ANY message: `abort_after_error(&err)` immediately (implicit transaction rolled back;
//!   explicit block -> `Failed`), set `error_since_sync = true`, return the error. The wire layer discards
//!   messages until Sync.
//! * [`Session::sync`]: `end_implicit_block()`, `finish_command()` (commit if the transaction is still
//!   `Started` and no error happened; with `error_since_sync` it was already aborted), clear
//!   `error_since_sync`/`pipelining`, drop the unnamed portal if finished, return `txn_status()`. A commit
//!   error is returned as `Err` (the wire layer sends ErrorResponse before ReadyForQuery).
//!
//! ## Parse
//! `prepare_statement(name, query, declared types from OIDs (0 = unspecified), from_sql=false)`.
//! A named statement that already exists: 42P05 `prepared statement "x" already exists`; the unnamed statement
//! is replaced. Transaction-control statements can be prepared. An empty query is allowed (EmptyQueryResponse at
//! Execute).
//! ## Bind
//! Look up the statement (26000 `prepared statement "x" does not exist`). Parameter count mismatch 08P01
//! `bind message supplies {n} parameters, but prepared statement "{name}" requires {m}`. Parameter format
//! codes: empty = all text, one = all, else one per parameter (mismatch 08P01 `bind message has {a}
//! parameter formats but {b} parameters`). Decode each parameter with `decode_param` (text: `io::input`
//! with the parameter type, error 22P02 etc.; binary: `io::recv`). Result formats likewise validated
//! against the column count. Then `open_portal`.
//! ## Describe
//! Statement: `StatementDescription{param_oids, columns}` from the prepared statement (revalidated with
//! `ensure_current`, so a dropped table errors here as in PG). Portal: its `columns`. Unknown names: 26000
//! `prepared statement "x" does not exist` / 34000 `portal "x" does not exist`.
//! ## Execute
//! `run_portal(portal, max_rows)`; unknown portal 34000 `portal "x" does not exist`.
use pgarbor_common::{stack, Oid, PgError, Result, SqlState};
use pgarbor_exec::error::is_catalog_retry;
use pgarbor_types::text::encoding::UTF8;

use crate::plancache::{self, CachedPlanMeta, PlanInvalidation};
use crate::portal::PortalState;
use crate::prepared::PreparedStatement;
use crate::prepared::missing_statement;
use crate::run_stmt::ParamValues;
use crate::session::{cacheable_command_name, ExtendedCacheEntry, PlanCacheGucSnapshot, Session};
use crate::txn_block::{allowed_in_failed_block, BlockState};
use crate::types::{ColumnInfo, Datum, FormatCode, PortalOutput, StatementDescription, TxnStatus, TypeId};

/// `portal "x" does not exist` (34000).
fn no_portal(name: &str) -> PgError {
    PgError::new(SqlState::INVALID_CURSOR_NAME, format!("portal \"{name}\" does not exist"))
}

/// `bind message supplies {n} parameters, but prepared statement "{name}" requires {m}` (08P01).
fn check_param_count(supplied: usize, required: usize, stmt_name: &str) -> Result<()> {
    if supplied != required {
        return Err(PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            format!("bind message supplies {supplied} parameters, but prepared statement \"{stmt_name}\" requires {required}"),
        ));
    }
    Ok(())
}

/// `bind message has {a} parameter formats but {b} parameters` (08P01): zero, one or one-per-parameter.
fn check_param_formats(nformats: usize, nparams: usize) -> Result<()> {
    if nformats > 1 && nformats != nparams {
        return Err(PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            format!("bind message has {nformats} parameter formats but {nparams} parameters"),
        ));
    }
    Ok(())
}

/// `bind message has {a} result formats but query has {b} columns` (08P01). Only statements that return
/// rows have a tuple descriptor, so the caller checks `columns` first (PG `PortalSetResultFormat`).
fn check_result_formats(nformats: usize, ncols: usize) -> Result<()> {
    if nformats > 1 && nformats != ncols {
        return Err(PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            format!("bind message has {nformats} result formats but query has {ncols} columns"),
        ));
    }
    Ok(())
}

/// Format code of parameter `index`: empty list = all text, one entry = all, else one per parameter.
/// Callers validate the count with [`check_param_formats`] first.
fn param_format(formats: &[FormatCode], index: usize) -> FormatCode {
    if formats.len() <= 1 {
        return formats.first().copied().unwrap_or(FormatCode::Text);
    }
    formats.get(index).copied().unwrap_or(FormatCode::Text)
}

impl Session {
    /// Run one extended-protocol message body: `ensure_txn()` first, and on any error roll back per the
    /// transaction state (`abort_after_error`) and mark `error_since_sync` (module docs). A failure of the
    /// cleanup itself does not replace the original error, as in PG where the first error is reported.
    pub(crate) fn message<T>(&mut self, f: impl FnOnce(&mut Session) -> Result<T>) -> Result<T> {
        let outcome = match self.ensure_txn() {
            Ok(()) => f(self),
            Err(e) => Err(e),
        };
        match outcome {
            Ok(value) => Ok(value),
            Err(err) => {
                let _cleanup = self.abort_after_error(&err);
                self.error_since_sync = true;
                Err(err)
            }
        }
    }

    /// The prepared statement `name` as stored (no revalidation), or 26000.
    fn statement_ref(&self, name: &str) -> Result<&PreparedStatement> {
        self.prepared.get(name).ok_or_else(|| missing_statement(name))
    }

    /// PG `exec_describe_*_message`: a failed block cannot describe a result set.
    fn check_describe_allowed(&self, returns_rows: bool) -> Result<()> {
        if self.block == BlockState::Failed && returns_rows {
            return Err(pgarbor_core::error::in_failed_transaction());
        }
        Ok(())
    }

    /// Bind message body (module docs, "Bind").
    pub(crate) fn bind_message(
        &mut self,
        portal: &str,
        statement: &str,
        param_formats: &[FormatCode],
        params: &[Option<Vec<u8>>],
        result_formats: &[FormatCode],
    ) -> Result<()> {
        let (required, exit_stmt) = {
            let ps = self.statement_ref(statement)?;
            (ps.param_types.len(), ps.bound.as_ref().map_or(false, allowed_in_failed_block))
        };
        // PG `exec_bind_message` order: parameter formats, parameter count, failed-block check, portal.
        check_param_formats(param_formats.len(), params.len())?;
        check_param_count(params.len(), required, statement)?;
        if self.block == BlockState::Failed && (!exit_stmt || !params.is_empty()) {
            return Err(PgError::new(
                SqlState::IN_FAILED_SQL_TRANSACTION,
                "current transaction is aborted, commands ignored until end of transaction block",
            ));
        }
        if !portal.is_empty() && self.name_taken(portal) {
            return Err(PgError::new(SqlState(*b"42P03"), format!("cursor \"{portal}\" already exists")));
        }

        // Revalidate after catalog changes (PG plans the bound statement here), then decode the values.
        let guc_snap = self.plan_cache_guc_snapshot();
        // Refresh `self.env` via the fast catalog-snapshot check so (1) cross-session DDL is always
        // observed on every Bind and (2) `env_guc_epoch` is populated for named prepared statements,
        // avoiding double `ensure_current()` + `refresh_env()` + `PreparedStatement::clone()`.
        let is_query_raw = self
            .prepared
            .get(statement)
            .is_some_and(|ps| ps.raw.is_some() && ps.bound.as_ref().is_some_and(|b| b.starts_query()));
        if is_query_raw && self.block != BlockState::Failed {
            if let Some(txn) = self.txn.as_mut() {
                txn.begin_statement()?;
            }
            let _ = self.fast_refresh_env(guc_snap.planner_guc_epoch)?;
        }
        let fast_current = self.prepared_is_current_with_guc(statement, &guc_snap);
        let (param_types, col_len, cached_sql) = if fast_current {
            let ps = self.statement_ref(statement)?;
            let cached_sql = (statement.is_empty() && ps.generic_plan.is_none() && ps.generic_cost.is_none())
                .then(|| (ps.text.clone(), ps.declared.clone()));
            (ps.param_types.clone(), ps.columns.as_ref().map(Vec::len), cached_sql)
        } else {
            let ps = self.ensure_current(statement)?;
            let cached_sql = (statement.is_empty() && ps.generic_plan.is_none() && ps.generic_cost.is_none())
                .then(|| (ps.text.clone(), ps.declared.clone()));
            (ps.param_types, ps.columns.as_ref().map(Vec::len), cached_sql)
        };
        if !fast_current {
            check_param_count(params.len(), param_types.len(), statement)?;
        }
        let mut values: Vec<Datum> = Vec::with_capacity(params.len());
        for (index, (ty, bytes)) in param_types.iter().zip(params.iter()).enumerate() {
            let format = param_format(param_formats, index);
            let decoded = self.decode_param(*ty, bytes.as_deref(), format);
            let checked = decoded.and_then(|value| self.check_param_domains(*ty, &value).map(|()| value));
            let value = checked.map_err(|mut error| {
                if pgarbor_types::io::is_unread_binary(&error) {
                    error.message = format!("incorrect binary data format in bind parameter {}", index + 1);
                }
                let text = bytes.as_deref().filter(|_| format == FormatCode::Text);
                self.parameter_context(error, portal, index, text)
            })?;
            values.push(value);
        }
        if let Some(ncols) = col_len {
            check_result_formats(result_formats.len(), ncols)?;
        }
        let custom_cost_before = cached_sql
            .as_ref()
            .and_then(|_| self.prepared.get(statement))
            .map(|ps| (ps.custom_plans, ps.total_custom_cost));
        let res = self.open_portal_with_guc(
            portal,
            statement,
            ParamValues { types: param_types, values },
            result_formats.to_vec(),
            Some(&guc_snap),
        );
        if res.is_ok() {
            if let Some((sql, declared)) = cached_sql {
                if let Some((prev_n, prev_cost)) = custom_cost_before {
                    if let Some(ps) = self.prepared.get(statement) {
                        if ps.custom_plans > prev_n {
                            self.record_extended_custom_plan(
                                &sql,
                                &declared,
                                ps.total_custom_cost - prev_cost,
                            );
                        }
                    }
                }
                self.maybe_populate_extended_generic_plan(&sql, &declared, &guc_snap);
            }
        }
        res
    }

    /// True when the stored prepared statement matches the session's current catalog snapshot and
    /// tracked GUC epoch with no pending invalidation or role mismatch, allowing `bind_message` to
    /// skip a redundant `ensure_current` clone before `open_portal_with_guc` validates once.
    fn prepared_is_current_with_guc(&self, name: &str, guc_snap: &PlanCacheGucSnapshot) -> bool {
        if self.prepared.is_invalidated() {
            return false;
        }
        let (Some(ps), Some(env)) = (self.prepared.get(name), self.env.as_ref()) else {
            return false;
        };
        let Some(old_snap) = ps.bound_snapshot.as_ref() else {
            return false;
        };
        if ps.raw.is_none() {
            return true;
        }
        if guc_snap.discard_caches > 0 || self.env_guc_epoch() != Some(guc_snap.planner_guc_epoch) {
            return false;
        }
        let snap = env.snapshot();
        old_snap.ptr_eq(snap)
            && ps.catalog_version == snap.version()
            && ps.bound_role.is_none()
            && ps.bound_replica == env.replica_role()
            && env.current_user() == self.user_oid
            && env.session_user() == self.session_user_oid
            && env.database() == self.database_oid
            && ps.generic_plan.as_ref().is_none_or(|g| g.role.is_none_or(|r| r == env.current_user()))
    }

    fn maybe_populate_extended_generic_plan(
        &mut self,
        sql: &str,
        declared: &[TypeId],
        guc_snap: &PlanCacheGucSnapshot,
    ) {
        if guc_snap.discard_caches > 0 || guc_snap.force_custom_plan {
            return;
        }
        let Some((hits, entry)) = self.lookup_extended_plan(sql, declared) else {
            return;
        };
        if entry.generic_plan.is_some() || entry.generic_cost.is_some() {
            return;
        }
        // For 0-param queries, `open_portal` already built and stored the generic plan on `""`;
        // reuse it directly on the very first execute instead of re-planning a second time.
        let built = match self.prepared.get("").and_then(|p| p.generic_plan.clone()) {
            Some(existing) => existing,
            None if hits > 0 => match self.build_plan(&entry.statement, entry.param_types.clone(), None) {
                Ok(b) => b,
                Err(_) => return,
            },
            None => return,
        };
        let g_cost = plancache::cached_plan_cost(&built.plan, false);
        if !entry.param_types.is_empty() && entry.custom_plans > 0 && !guc_snap.force_generic_plan {
            let avg_custom = entry.total_custom_cost / entry.custom_plans as f64;
            if g_cost > avg_custom {
                // Record the higher generic cost so subsequent unnamed executes stay on custom
                // plans without repeatedly rebuilding and discarding the losing generic plan.
                self.set_extended_generic_cost(sql, declared, g_cost);
                if let Some(ps) = self.prepared.get_mut("") {
                    ps.generic_cost = Some(g_cost);
                    ps.generic_plan = None;
                }
                return;
            }
        }
        if let Some(env) = self.env.as_ref() {
            if cacheable_command_name(
                &entry.statement,
                env,
                &built.plan.deps,
                built.plan.depends_on_role,
            )
            .is_some()
            {
                let plan_deps = plancache::merge_view_deps(built.plan.deps.clone(), &entry.views);
                let mut meta = entry.meta.clone();
                meta.query_deps = plan_deps.clone();
                meta.plan_deps = Some(plan_deps);
                meta.plan_role = built.role;
                self.set_extended_generic_plan(sql, declared, built, g_cost, meta);
            }
        }
    }

    /// Restore the unnamed prepared statement from the per-session LRU plan cache when valid.
    /// Returns `Ok(true)` on cache hit, `Ok(false)` on miss/invalidation.
    fn try_restore_cached_extended(&mut self, sql: &str, declared: &[TypeId]) -> Result<bool> {
        if self.block == BlockState::Failed
            || !(self.opts.converts_text || self.guc.text_codec().is_ok_and(|c| c.server == UTF8))
        {
            return Ok(false);
        }
        let Some((_, entry, guc_snap)) = self.lookup_extended_plan_with_guc(sql, declared) else {
            return Ok(false);
        };
        if guc_snap.discard_caches > 0 || guc_snap.force_custom_plan {
            return Ok(false);
        }
        if entry.planner_guc_epoch != guc_snap.planner_guc_epoch
            || entry.search_path_raw != guc_snap.search_path_raw
            || entry.current_user != self.user_oid
            || entry.session_user != self.session_user_oid
        {
            self.remove_extended_plan(sql, declared);
            return Ok(false);
        }
        if let Some(txn) = self.txn.as_mut() {
            txn.begin_statement()?;
        }
        let env = self.fast_refresh_env(guc_snap.planner_guc_epoch)?;
        let snap = env.snapshot();
        let temp_present = snap.namespace(self.temp_namespace_oid()).is_some();
        let ptr_valid = snap.ptr_eq(&entry.meta.query_snapshot)
            && entry.meta.plan_snapshot.as_ref().is_none_or(|ps| snap.ptr_eq(ps))
            && entry.meta.rewrite_role.is_none()
            && entry.meta.plan_role.is_none()
            && entry.meta.replica_role == env.replica_role();
        if entry.catalog_version != snap.version()
            || entry.stats_stamp != snap.data().stats_stamp
            || entry.temp_schema_present != temp_present
            || (!ptr_valid
                && plancache::check_validity(&entry.meta, &env, guc_snap.discard_caches)
                    != PlanInvalidation::Valid)
        {
            self.remove_extended_plan(sql, declared);
            return Ok(false);
        }
        if let Err(e) = self.lock_prepared(&entry.statement) {
            if is_catalog_retry(&e) {
                self.remove_extended_plan(sql, declared);
                return Ok(false);
            }
            return Err(e);
        }
        let prepare_time = self.statement_timestamp()?;
        let has_generic = entry.generic_plan.is_some();
        self.prepared.put(PreparedStatement {
            views: entry.views.clone(),
            name: String::new(),
            text: sql.to_string(),
            raw: entry.raw.clone(),
            cursor: None,
            declared: declared.to_vec(),
            param_types: entry.param_types.clone(),
            columns: entry.columns.clone(),
            bound: Some(entry.statement.clone()),
            catalog_version: snap.version(),
            generic_plan: entry.generic_plan.clone(),
            generic_cost: entry.generic_cost,
            from_sql: false,
            prepare_time,
            generic_plans: 0,
            custom_plans: if has_generic { plancache::CUSTOM_PLAN_LIMIT } else { entry.custom_plans },
            total_custom_cost: entry.total_custom_cost,
            query_id: entry.query_id,
            bound_path: env.path().clone(),
            bound_replica: env.replica_role(),
            bound_role: None,
            bound_snapshot: Some(snap.clone()),
        });
        self.bump_extended_plan_hit(sql, declared);
        Ok(true)
    }

    fn maybe_cache_extended_unnamed(&mut self, sql: &str, declared: &[TypeId]) {
        if self.block == BlockState::Failed
            || !(self.opts.converts_text || self.guc.text_codec().is_ok_and(|c| c.server == UTF8))
        {
            return;
        }
        let guc_snap = self.plan_cache_guc_snapshot();
        if guc_snap.discard_caches > 0 || guc_snap.force_custom_plan {
            return;
        }
        let Some(ps) = self.prepared.get("") else {
            return;
        };
        let Some(statement) = ps.bound.clone() else {
            return;
        };
        if ps.bound_role.is_some() {
            return;
        }
        let Some(env) = self.env.as_ref() else {
            return;
        };
        let snap = env.snapshot().clone();
        let deps = pgarbor_catalog::invalidation::PlanDeps {
            relations: ps.views.clone(),
            types: Vec::new(),
            functions: Vec::new(),
            uses_search_path: true,
        };
        let Some(_) = cacheable_command_name(&statement, env, &deps, false) else {
            return;
        };
        let meta = CachedPlanMeta {
            query_snapshot: snap.clone(),
            query_deps: deps.clone(),
            plan_snapshot: Some(snap.clone()),
            plan_deps: Some(deps),
            search_path: env.path().clone(),
            rewrite_role: None,
            plan_role: None,
            replica_role: env.replica_role(),
            attr_versions: Vec::new(),
        };
        self.insert_extended_plan(
            sql.to_string(),
            ExtendedCacheEntry {
                declared: declared.to_vec(),
                raw: ps.raw.clone(),
                statement,
                param_types: ps.param_types.clone(),
                columns: ps.columns.clone(),
                views: ps.views.clone(),
                query_id: ps.query_id,
                generic_plan: ps.generic_plan.clone(),
                generic_cost: ps.generic_cost,
                custom_plans: ps.custom_plans,
                total_custom_cost: ps.total_custom_cost,
                meta,
                catalog_version: snap.version(),
                stats_stamp: snap.data().stats_stamp,
                search_path_raw: guc_snap.search_path_raw,
                planner_guc_epoch: guc_snap.planner_guc_epoch,
                current_user: self.user_oid,
                session_user: self.session_user_oid,
                temp_schema_present: snap.namespace(self.temp_namespace_oid()).is_some(),
            },
        );
    }

    /// PG `bind_param_error_callback`: name the parameter whose value was rejected. A text value is
    /// shown cut to `log_parameter_max_length_on_error` bytes (default 0: only "..."; -1: in full).
    fn parameter_context(&self, error: PgError, portal: &str, index: usize, text: Option<&[u8]>) -> PgError {
        let subject = if portal.is_empty() { "unnamed portal".to_string() } else { format!("portal \"{portal}\"") };
        let number = index + 1;
        let line = match text.and_then(|bytes| self.text_codec().ok()?.decode(bytes).ok()).as_deref() {
            Some(value) => {
                // SHOW prints the setting with a unit (`1kB`). If it cannot be read, show nothing
                // of the value rather than all of it.
                let limit = crate::guc_derive::int_setting(&self.guc, "log_parameter_max_length_on_error").unwrap_or(0);
                format!("{subject} parameter ${number} = {}", quoted_parameter(value, limit))
            }
            None => format!("{subject} parameter ${number}"),
        };
        error.with_context_line(line)
    }

    /// Parse message.
    pub fn parse(&mut self, name: &str, query: &str, param_oids: &[Oid]) -> Result<()> {
        stack::deep(|| self.parse_deep(name, query, param_oids))
    }

    fn parse_deep(&mut self, name: &str, query: &str, param_oids: &[Oid]) -> Result<()> {
        self.message(|s: &mut Session| {
            if !name.is_empty() && s.prepared.get(name).is_some() {
                return Err(PgError::new(
                    SqlState::DUPLICATE_PREPARED_STATEMENT,
                    format!("prepared statement \"{name}\" already exists"),
                ));
            }
            let declared: Vec<TypeId> = param_oids.iter().map(|&oid| TypeId::of(oid)).collect();
            let (name, query) = (s.database_text(name)?, s.database_text(query)?);
            if name.is_empty() {
                if s.try_restore_cached_extended(&query, &declared)? {
                    return Ok(());
                }
                let notices_before = s.pending_notices.len();
                s.prepare_statement(&name, &query, &declared, false)?;
                s.record_plan_cache_miss();
                if s.pending_notices.len() == notices_before {
                    s.maybe_cache_extended_unnamed(&query, &declared);
                }
                return Ok(());
            }
            s.prepare_statement(&name, &query, &declared, false)
        })
    }

    /// Bind message. `params[i] == None` is SQL NULL.
    pub fn bind(
        &mut self,
        portal: &str,
        statement: &str,
        param_formats: &[FormatCode],
        params: &[Option<Vec<u8>>],
        result_formats: &[FormatCode],
    ) -> Result<()> {
        stack::deep(|| {
            self.message(|s: &mut Session| s.bind_message(portal, statement, param_formats, params, result_formats))
        })
    }

    /// Describe statement.
    pub fn describe_statement(&mut self, name: &str) -> Result<StatementDescription> {
        stack::deep(|| {
            self.message(|s: &mut Session| {
                let returns_rows = s.statement_ref(name)?.columns.is_some();
                s.check_describe_allowed(returns_rows)?;
                let ps = s.ensure_current(name)?;
                let param_oids: Vec<Oid> = ps.param_types.iter().map(|t| t.oid).collect();
                let columns: Option<Vec<ColumnInfo>> = ps.columns;
                Ok(StatementDescription { param_oids, columns })
            })
        })
    }

    /// Describe portal: `None` = NoData.
    pub fn describe_portal(&mut self, name: &str) -> Result<Option<Vec<ColumnInfo>>> {
        stack::deep(|| {
            self.message(|s: &mut Session| {
                // A cursor made by DECLARE is a portal too (libpq describes it by name).
                let columns = match s.portals.get(name) {
                    Some(portal) => portal.columns.clone(),
                    None => Some(s.cursor_columns(name)?.ok_or_else(|| no_portal(name))?),
                };
                s.check_describe_allowed(columns.is_some())?;
                Ok(columns)
            })
        })
    }

    /// Execute message (`max_rows == 0` = no limit).
    pub fn execute(&mut self, portal: &str, max_rows: u32) -> Result<PortalOutput> {
        stack::deep(|| self.execute_deep(portal, max_rows))
    }

    fn execute_deep(&mut self, portal: &str, max_rows: u32) -> Result<PortalOutput> {
        self.message(|s: &mut Session| {
            let pgss = crate::pg_stat_statements::global();
            let pgss_enabled = pgss.is_enabled();
            let query_text = match s.portals.get(portal) {
                Some(bound) => {
                    // PG `exec_execute_message`: a failed block runs only the statements that leave it.
                    if let Some(statement) = bound.statement.as_ref() {
                        s.check_statement_allowed(statement)?;
                    } else if bound.cursor.is_some() && s.block == BlockState::Failed {
                        // No cursor command leaves the block, even one whose portal has already run.
                        return Err(pgarbor_core::error::in_failed_transaction());
                    }
                    if pgss_enabled { bound.text.clone() } else { String::new() }
                }
                None if s.has_declared_cursor(portal) => {
                    // A portal created by SQL DECLARE never exits a failed transaction block.
                    if s.block == BlockState::Failed {
                        return Err(pgarbor_core::error::in_failed_transaction());
                    }
                    if pgss_enabled { s.declared_cursor_text(portal).unwrap_or_default() } else { String::new() }
                }
                None => return Err(no_portal(portal)),
            };
            let track = pgss_enabled && !query_text.is_empty();
            let started = track.then(pgarbor_common::time::Instant::now);
            let mut output = s.run_portal(portal, max_rows)?;
            if let Some(t0) = started {
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                let qid = crate::query_id::query_id(&query_text);
                let rows = output.rows.len() as i64;
                pgss.record_exec(s.user_oid, s.database_oid, qid, true, &query_text, elapsed_ms, rows);
            }
            s.filter_client_notices(&mut output.notices);
            // PG pipelining: after the first Execute the implicit transaction lasts until Sync.
            if s.block == BlockState::Started {
                s.begin_implicit_block();
                s.pipelining = true;
            }
            Ok(output)
        })
    }

    /// Close statement (missing = Ok).
    pub fn close_statement(&mut self, name: &str) -> Result<()> {
        stack::deep(|| {
            self.message(|s: &mut Session| {
                let _removed = s.prepared.remove(name);
                Ok(())
            })
        })
    }

    /// Close portal (missing = Ok).
    pub fn close_portal(&mut self, name: &str) -> Result<()> {
        stack::deep(|| {
            self.message(|s: &mut Session| {
                if s.portals.remove(name).is_none() {
                    s.close_cursor_if_open(name)?;
                }
                Ok(())
            })
        })
    }

    /// Sync message.
    pub fn sync(&mut self) -> Result<TxnStatus> {
        stack::deep(|| self.sync_deep())
    }

    fn sync_deep(&mut self) -> Result<TxnStatus> {
        self.end_implicit_block();
        // After an error the transaction was already aborted by `abort_after_error`; otherwise an
        // implicit transaction still `Started` is committed here (PG `finish_xact_command`).
        let commit = if self.error_since_sync { Ok(()) } else { self.finish_command().map(|_| ()) };
        self.error_since_sync = false;
        self.pipelining = false;
        let unnamed_done = self.portals.get("").map_or(false, |p| matches!(p.state, PortalState::Done { .. }));
        if unnamed_done {
            let _removed = self.portals.remove("");
        }
        commit?;
        Ok(self.txn_status())
    }

    /// True after an error until the next `sync` (the wire layer skips messages meanwhile).
    pub fn in_error_state(&self) -> bool {
        self.error_since_sync
    }
}

/// `appendStringInfoStringQuoted`: single quotes doubled, "..." after a value cut at `limit` bytes.
/// `None` or a negative limit keeps the whole value.
fn quoted_parameter(value: &str, limit: i64) -> String {
    // A negative limit (-1) means the whole value.
    let limit = usize::try_from(limit).unwrap_or(value.len());
    let mut end = limit.min(value.len());
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    let ellipsis = if end < value.len() { "..." } else { "" };
    format!("'{}{ellipsis}'", value[..end].replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use crate::types::{PortalStatus, SessionOptions};

    #[test]
    fn suspended_portal_keeps_its_snapshot() {
        let db = Database::in_memory().unwrap();
        let mut s = db.connect(None, SessionOptions::default()).unwrap();
        let mut other = db.connect(None, SessionOptions::default()).unwrap();
        s.simple_query("CREATE TABLE t (id int PRIMARY KEY, v int)").unwrap();
        s.simple_query("INSERT INTO t SELECT g, g FROM generate_series(1, 1000) g").unwrap();
        s.simple_query("BEGIN").unwrap();
        s.parse("q", "SELECT id, v FROM t", &[]).unwrap();
        s.bind("p", "q", &[], &[], &[]).unwrap();
        let first = s.execute("p", 10).unwrap();
        other.simple_query("UPDATE t SET v = v + 1000 WHERE id > 500").unwrap();
        s.simple_query("UPDATE t SET v = v + 1000 WHERE id <= 500").unwrap();
        s.simple_query("DELETE FROM t WHERE id = 400").unwrap();
        s.simple_query("INSERT INTO t VALUES (2000, 2000)").unwrap();
        let rest = s.execute("p", 0).unwrap();
        assert_eq!(first.rows.len() + rest.rows.len(), 1000);
        assert_eq!(rest.status, PortalStatus::Complete { tag: "SELECT 990".into() });
    }

    #[test]
    fn portals_follow_failed_block_and_savepoint_rules() {
        let db = Database::in_memory().unwrap();
        let mut s = db.connect(None, SessionOptions::default()).unwrap();
        s.simple_query("BEGIN").unwrap();
        s.parse("q", "SELECT generate_series(1, 3)", &[]).unwrap();
        s.bind("before", "q", &[], &[], &[]).unwrap();
        s.execute("before", 1).unwrap();
        s.simple_query("SAVEPOINT s").unwrap();
        s.bind("after", "q", &[], &[], &[]).unwrap();
        let _ = s.simple_query("SELECT 1/0");
        assert_eq!(s.execute("before", 1).unwrap_err().sqlstate.code(), "25P02");
        s.sync().unwrap();
        s.simple_query("ROLLBACK TO s").unwrap();
        assert_eq!(s.execute("after", 1).unwrap_err().sqlstate.code(), "34000");
    }

    /// A cursor command's portal has no bound statement, and its saved completion is a result too.
    #[test]
    fn executed_cursor_command_portal_is_refused_in_a_failed_block() {
        let db = Database::in_memory().unwrap();
        let mut s = db.connect(None, SessionOptions::default()).unwrap();
        s.simple_query("BEGIN").unwrap();
        s.simple_query("DECLARE c CURSOR FOR SELECT generate_series(1, 3)").unwrap();
        s.parse("f", "FETCH 1 FROM c", &[]).unwrap();
        s.bind("done", "f", &[], &[], &[]).unwrap();
        s.execute("done", 0).unwrap();
        s.bind("ready", "f", &[], &[], &[]).unwrap();
        s.parse("e", "", &[]).unwrap();
        s.bind("empty", "e", &[], &[], &[]).unwrap();
        s.simple_query("SAVEPOINT s").unwrap();
        let _ = s.simple_query("SELECT 1/0");
        for portal in ["done", "ready"] {
            assert_eq!(s.execute(portal, 0).unwrap_err().sqlstate.code(), "25P02", "{portal}");
            s.sync().unwrap();
        }
        assert_eq!(s.execute("empty", 0).unwrap().status, PortalStatus::Empty);
    }

    #[test]
    fn param_count_message_matches_pg() {
        let e = check_param_count(1, 2, "s").unwrap_err();
        assert_eq!(e.sqlstate.code(), "08P01");
        assert_eq!(e.message, "bind message supplies 1 parameters, but prepared statement \"s\" requires 2");
        assert!(check_param_count(2, 2, "s").is_ok());
    }

    #[test]
    fn format_count_rules() {
        assert!(check_param_formats(0, 3).is_ok());
        assert!(check_param_formats(1, 3).is_ok());
        assert!(check_param_formats(3, 3).is_ok());
        let e = check_param_formats(2, 3).unwrap_err();
        assert_eq!(e.sqlstate.code(), "08P01");
        assert_eq!(e.message, "bind message has 2 parameter formats but 3 parameters");
        assert!(check_result_formats(0, 4).is_ok());
        assert!(check_result_formats(1, 4).is_ok());
        let r = check_result_formats(2, 4).unwrap_err();
        assert_eq!(r.message, "bind message has 2 result formats but query has 4 columns");
    }

    #[test]
    fn bind_error_clips_a_parameter_to_a_limit_shown_with_a_unit() -> Result<()> {
        let db = Database::in_memory()?;
        let mut s = db.session("main", SessionOptions::default())?;
        let value = "x".repeat(2 * 1024 * 1024);
        s.parse("s", "SELECT $1::int", &[])?;
        for (setting, shown) in [("1024", 1024), ("1048576", 1_048_576), ("-1", value.len())] {
            s.simple_query(&format!("SET log_parameter_max_length_on_error = {setting}"))?;
            let err = s.bind("", "s", &[], &[Some(value.clone().into_bytes())], &[]).unwrap_err();
            let ellipsis = if shown < value.len() { "..." } else { "" };
            let line = format!("unnamed portal parameter $1 = '{}{ellipsis}'", &value[..shown]);
            assert!(err.context.as_deref().is_some_and(|c| c.contains(&line)), "{setting}");
            s.sync()?;
        }
        Ok(())
    }

    #[test]
    fn param_format_selection() {
        let text = FormatCode::Text;
        let bin = FormatCode::Binary;
        assert_eq!(param_format(&[], 2), text);
        assert_eq!(param_format(&[bin], 2), bin);
        assert_eq!(param_format(&[bin, text, bin], 1), text);
        assert_eq!(param_format(&[bin, text, bin], 2), bin);
    }

    #[test]
    fn cursor_name_collision_precedes_parameter_decoding() -> Result<()> {
        let db = Database::in_memory()?;
        let mut s = db.session("main", SessionOptions::default())?;
        s.simple_query("BEGIN; DECLARE c CURSOR FOR SELECT 1")?;
        s.parse("s", "SELECT $1::int", &[])?;
        let err = s.bind("c", "s", &[], &[Some(b"invalid integer".to_vec())], &[]).unwrap_err();
        assert_eq!(err.sqlstate.code(), "42P03");
        assert_eq!(err.message, "cursor \"c\" already exists");
        Ok(())
    }

    #[test]
    fn parse_bind_execute_sync_round_trip() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.parse("", "SELECT $1::int + 1", &[]).unwrap();
        s.bind("", "", &[], &[Some(b"41".to_vec())], &[]).unwrap();
        let out = s.execute("", 0).unwrap();
        assert_eq!(out.rows, vec![vec![Some(b"42".to_vec())]]);
        assert_eq!(s.sync().unwrap(), TxnStatus::Idle);
        assert!(!s.in_error_state());
    }

    #[test]
    fn zero_move_on_a_row_reports_it_without_moving() {
        // PG PerformPortalFetch: `MOVE FORWARD 0` on a NO SCROLL cursor sitting on a row gives MOVE 1.
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        assert!(s.simple_query_raw("BEGIN").error.is_none());
        s.parse("s", "SELECT g FROM generate_series(1, 3) g", &[]).unwrap();
        s.bind("p", "s", &[], &[], &[]).unwrap();
        let first = s.execute("p", 1).unwrap();
        assert_eq!(first.rows, vec![vec![Some(b"1".to_vec())]]);
        let moved = s.simple_query_raw("MOVE FORWARD 0 FROM p");
        assert!(moved.error.is_none(), "{:?}", moved.error.as_ref().map(|e| e.message.clone()));
        assert_eq!(moved.statements[0].result.tag(), "MOVE 1");
        let rest = s.execute("p", 0).unwrap();
        assert_eq!(rest.rows, vec![vec![Some(b"2".to_vec())], vec![Some(b"3".to_vec())]]);
    }

    #[test]
    fn parse_rejects_multiple_commands() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        let e = s.parse("", "select 1; select 2", &[]).unwrap_err();
        assert_eq!(e.sqlstate.code(), "42601");
        assert_eq!(e.message, "cannot insert multiple commands into a prepared statement");
    }

    #[test]
    fn duplicate_named_statement_is_42p05() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.parse("s", "select 1", &[]).unwrap();
        let e = s.parse("s", "select 1", &[]).unwrap_err();
        assert_eq!(e.sqlstate.code(), "42P05");
        assert_eq!(e.message, "prepared statement \"s\" already exists");
    }

    #[test]
    fn bind_wrong_count_is_08p01() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.parse("s", "select $1::int + $2::int", &[]).unwrap();
        let e = s.bind("", "s", &[], &[Some(b"1".to_vec())], &[]).unwrap_err();
        assert_eq!(e.sqlstate.code(), "08P01");
        assert_eq!(e.message, "bind message supplies 1 parameters, but prepared statement \"s\" requires 2");
    }

    #[test]
    fn execute_with_row_limit_suspends_then_completes() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.parse("", "SELECT x FROM (VALUES (1),(2),(3),(4),(5)) t(x)", &[]).unwrap();
        s.bind("p", "", &[], &[], &[]).unwrap();
        let first = s.execute("p", 2).unwrap();
        assert_eq!(first.rows.len(), 2);
        assert_eq!(first.status, PortalStatus::Suspended);
        let rest = s.execute("p", 0).unwrap();
        assert_eq!(rest.rows.len(), 3);
        assert!(matches!(rest.status, PortalStatus::Complete { .. }));
        s.close_statement("missing").unwrap();
        s.close_portal("missing").unwrap();
        s.sync().unwrap();
    }

    #[test]
    fn execute_error_aborts_until_sync() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        // A constant 1/0 already fails at bind, as in PostgreSQL; a column keeps it to execution.
        s.parse("", "SELECT 1/x FROM generate_series(0, 0) x", &[]).unwrap();
        s.bind("", "", &[], &[], &[]).unwrap();
        let e = s.execute("", 0).unwrap_err();
        assert_eq!(e.sqlstate.code(), "22012");
        assert!(s.in_error_state());
        assert_eq!(s.sync().unwrap(), TxnStatus::Idle);
        assert!(!s.in_error_state());
    }

    /// Parse of a non-exit statement in a failed block is 25P02 before analysis; COMMIT, ROLLBACK and
    /// ROLLBACK TO SAVEPOINT parse there and leave the block (PG `exec_parse_message`/`exec_bind_message`).
    #[test]
    fn parse_in_failed_block_accepts_only_exit_statements() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.parse("", "BEGIN", &[]).unwrap();
        s.bind("", "", &[], &[], &[]).unwrap();
        s.execute("", 0).unwrap();
        s.parse("", "SAVEPOINT a", &[]).unwrap();
        s.bind("", "", &[], &[], &[]).unwrap();
        s.execute("", 0).unwrap();
        assert_eq!(s.simple_query("SELECT 1/0").unwrap_err().sqlstate.code(), "22012");
        // Syntax errors still come first; analysis errors (unknown table) do not.
        assert_eq!(s.parse("", "SELECT 1 +", &[]).unwrap_err().sqlstate.code(), "42601");
        assert_eq!(s.parse("", "SELECT * FROM no_such_table", &[]).unwrap_err().sqlstate.code(), "25P02");
        assert_eq!(s.parse("p", "SELECT 1", &[]).unwrap_err().sqlstate.code(), "25P02");
        s.parse("rb", "ROLLBACK TO SAVEPOINT a", &[]).unwrap();
        s.bind("", "rb", &[], &[], &[]).unwrap();
        s.execute("", 0).unwrap();
        s.sync().unwrap();
        s.parse("", "ROLLBACK", &[]).unwrap();
        s.bind("", "", &[], &[], &[]).unwrap();
        s.execute("", 0).unwrap();
        assert_eq!(s.sync().unwrap(), TxnStatus::Idle);
    }

    /// Parse of SET TRANSACTION after BEGIN takes no snapshot, so it can execute (PG: FirstSnapshotSet).
    #[test]
    fn parse_set_transaction_after_begin_executes() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.parse("", "BEGIN", &[]).unwrap();
        s.bind("", "", &[], &[], &[]).unwrap();
        s.execute("", 0).unwrap();
        s.parse("", "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE", &[]).unwrap();
        s.bind("", "", &[], &[], &[]).unwrap();
        s.execute("", 0).unwrap();
        s.sync().unwrap();
        s.parse("", "ROLLBACK", &[]).unwrap();
        s.bind("", "", &[], &[], &[]).unwrap();
        s.execute("", 0).unwrap();
        assert_eq!(s.sync().unwrap(), TxnStatus::Idle);
    }

    #[test]
    fn extended_caches_zero_param_generic_plan_on_first_execute_and_invalidates() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query("CREATE TABLE ext_fast (id int PRIMARY KEY); INSERT INTO ext_fast VALUES (1), (2), (3);").unwrap();

        let sql = "SELECT max(id) FROM ext_fast";
        let (h0, m0) = s.plan_cache_stats();
        s.parse("", sql, &[]).unwrap();
        s.bind("", "", &[], &[], &[]).unwrap();
        let out = s.execute("", 0).unwrap();
        assert_eq!(out.rows, vec![vec![Some(b"3".to_vec())]]);
        s.sync().unwrap();
        assert!(
            s.lookup_extended_plan(sql, &[]).is_some_and(|(_, e)| e.generic_plan.is_some()),
            "0-param generic plan should be cached on first execute"
        );

        s.parse("", sql, &[]).unwrap();
        s.bind("", "", &[], &[], &[]).unwrap();
        let out = s.execute("", 0).unwrap();
        assert_eq!(out.rows, vec![vec![Some(b"3".to_vec())]]);
        s.sync().unwrap();
        let (h1, m1) = s.plan_cache_stats();
        assert_eq!(m1 - m0, 1);
        assert_eq!(h1 - h0, 1);

        // Dropping the table invalidates the cached statement cleanly.
        s.simple_query("DROP TABLE ext_fast;").unwrap();
        assert_eq!(s.parse("", sql, &[]).unwrap_err().sqlstate.code(), "42P01");
    }

    #[test]
    fn named_prepared_bind_populates_env_guc_epoch_and_invalidates_on_ddl() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        let mut other = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query("CREATE TABLE named_fast (id int PRIMARY KEY, val int); INSERT INTO named_fast VALUES (1, 10), (2, 20);").unwrap();

        s.parse("q_pt", "SELECT id, val FROM named_fast WHERE id = $1", &[]).unwrap();
        s.bind("", "q_pt", &[], &[Some(b"1".to_vec())], &[]).unwrap();
        assert!(s.env_guc_epoch().is_some(), "named Bind should populate env_guc_epoch for fast path");
        let out = s.execute("", 0).unwrap();
        assert_eq!(out.rows, vec![vec![Some(b"1".to_vec()), Some(b"10".to_vec())]]);
        s.sync().unwrap();

        let guc_snap = s.plan_cache_guc_snapshot();
        assert!(
            s.prepared_is_current_with_guc("q_pt", &guc_snap),
            "second Bind should observe prepared statement as current without re-cloning"
        );

        s.bind("", "q_pt", &[], &[Some(b"2".to_vec())], &[]).unwrap();
        let out = s.execute("", 0).unwrap();
        assert_eq!(out.rows, vec![vec![Some(b"2".to_vec()), Some(b"20".to_vec())]]);
        s.sync().unwrap();

        // DDL from another session must still invalidate the named prepared statement.
        other.simple_query("DROP TABLE named_fast;").unwrap();
        let err = s.bind("", "q_pt", &[], &[Some(b"1".to_vec())], &[]).unwrap_err();
        assert_eq!(err.sqlstate.code(), "42P01");
        s.sync().unwrap();
    }
}
