//! Prepared statement revalidation, plan selection, and execution (`impl Session`).

use std::rc::Rc;

use pgarbor_catalog::{invalidation, CatalogEnv};
use pgarbor_common::{stack, Oid, PgError, Result, SqlState};
use pgarbor_exec::execute::NoCopyChannel;
use pgarbor_exec::ExecResult;
use pgarbor_plan::context::PlannedSizes;
use pgarbor_plan::plan::{ColumnDesc, Plan};
use pgarbor_sql::ir::{BoundExecute, BoundPrepare, BoundStatement};
use pgarbor_sql::{BindOutput, RawStatement, SourceMap};
use pgarbor_types::{Datum, TypeId};

use super::{
    command_name, duplicate_statement, missing_statement, plan_role, row_type_changed,
    statement_query_id, GenericPlan, PlanRole, PreparedStatement,
};
use crate::run_stmt::ParamValues;
use crate::session::Session;
use crate::txn_block::BlockState;
use crate::types::{ColumnInfo, StatementDescription, StatementResult};

type SelectedPlan = (Rc<Plan>, Option<Rc<PlannedSizes>>);

/// Outcome of re-binding a statement after a catalog change.
struct Rebound {
    views: Vec<pgarbor_common::Oid>,
    bound: BoundStatement,
    param_types: Vec<TypeId>,
    columns: Option<Vec<ColumnInfo>>,
    role: Option<PlanRole>,
}

impl Session {
    /// Revalidate/re-bind `name` after catalog changes and return a clone of the current statement
    /// (module docs, "Revalidation", delegating dependency checks to [`crate::plancache`]).
    pub(crate) fn ensure_current(&mut self, name: &str) -> Result<PreparedStatement> {
        let env = self.refresh_env()?;
        let snap = env.snapshot();
        let new_version = snap.version();
        let discard_caches = self.plan_cache_guc_snapshot().discard_caches;
        let mut drop_generic_only = false;
        let rebound: Option<Rebound> = {
            let ps = self.prepared.get(name).ok_or_else(|| missing_statement(name))?;
            let action = match (ps.raw.as_ref(), ps.bound_snapshot.as_ref()) {
                (Some(_), Some(old_snap)) => {
                    if let Some(kept) = ps.generic_plan.as_ref() {
                        let plan_deps = crate::plancache::merge_view_deps(kept.plan.deps.clone(), &ps.views);
                        let meta = crate::plancache::CachedPlanMeta {
                            query_snapshot: old_snap.clone(),
                            query_deps: plan_deps.clone(),
                            plan_snapshot: Some(old_snap.clone()),
                            plan_deps: Some(plan_deps),
                            search_path: ps.bound_path.clone(),
                            rewrite_role: ps.bound_role,
                            plan_role: kept.role,
                            replica_role: ps.bound_replica,
                            attr_versions: Vec::new(),
                        };
                        let result = crate::plancache::check_validity(&meta, &env, discard_caches);
                        // With RLS, any catalog version change forces rebind (policies depend on role state).
                        if ps.bound_role.is_some() && ps.catalog_version != new_version {
                            crate::plancache::PlanInvalidation::RebindAndReplan
                        } else {
                            result
                        }
                    } else if discard_caches > 0
                        || ps.bound_path != *env.path()
                        || ps.bound_role.is_some_and(|role| Some(role) != plan_role(&env, true))
                        || ps.bound_replica != env.replica_role()
                        || !invalidation::diff(old_snap, snap).is_empty()
                    {
                        crate::plancache::PlanInvalidation::RebindAndReplan
                    } else {
                        crate::plancache::PlanInvalidation::Valid
                    }
                }
                (Some(_), None) => crate::plancache::PlanInvalidation::RebindAndReplan,
                (None, _) => crate::plancache::PlanInvalidation::Valid,
            };
            match (ps.raw.as_ref(), action) {
                (Some(raw), crate::plancache::PlanInvalidation::RebindAndReplan) => {
                    let (out, columns) =
                        self.rebind(&env, raw, ps.declared.clone(), ps.from_sql, ps.columns.as_deref())?;
                    let role = plan_role(&env, out.depends_on_role);
                    Some(Rebound { views: out.views, bound: out.statement, param_types: out.param_types, columns, role })
                }
                (_, crate::plancache::PlanInvalidation::ReplanGenericOnly) => {
                    drop_generic_only = true;
                    None
                }
                _ => None,
            }
        };
        let ps = self.prepared.get_mut(name).ok_or_else(|| missing_statement(name))?;
        ps.catalog_version = new_version;
        ps.bound_snapshot = Some(snap.clone());
        ps.bound_path = env.path().clone();
        ps.bound_replica = env.replica_role();
        if let Some(r) = rebound {
            ps.query_id = statement_query_id(Some(&r.bound));
            ps.bound = Some(r.bound);
            ps.views = r.views;
            ps.param_types = r.param_types;
            ps.columns = r.columns;
            ps.bound_role = r.role;
            ps.generic_plan = None;
            ps.generic_cost = None;
        } else if drop_generic_only {
            ps.generic_plan = None;
            ps.generic_cost = None;
        }
        let user = env.current_user();
        if ps.generic_plan.as_ref().is_some_and(|kept| kept.role.is_some_and(|role| role != user)) {
            ps.generic_plan = None;
            ps.generic_cost = None;
        }
        let current = ps.clone();
        self.prepared.invalidated = false;
        Ok(current)
    }

    /// Bind `raw`, a prepared statement's text, against `env`. The result must keep its row type
    /// (`columns`). `from_sql`: `raw` is the whole `PREPARE ... AS`, whose inner statement is returned.
    pub(crate) fn rebind(
        &self,
        env: &CatalogEnv,
        raw: &RawStatement,
        declared: Vec<TypeId>,
        from_sql: bool,
        columns: Option<&[ColumnInfo]>,
    ) -> Result<(BindOutput, Option<Vec<ColumnInfo>>)> {
        let mut out = {
            let ctx = self.bind_context(env, declared)?;
            pgarbor_sql::bind(raw, &ctx)?
        };
        if from_sql
            && let BoundStatement::Prepare(p) = out.statement {
                out.param_types = p.param_types;
                out.statement = *p.statement;
            }
        let now = self.describe_columns(env, &out.statement)?;
        // PG: both PREPARE and protocol Parse create plan sources with fixed_result = true.
        if row_type_changed(columns.unwrap_or(&[]), now.as_deref().unwrap_or(&[])) {
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cached plan must not change result type"));
        }
        Ok((out, now))
    }

    /// The plan to run `ps` with `values` (PG 18.7 `plancache.c::GetCachedPlan` cost-based
    /// custom vs generic selection); `None` for statements that are not plannable. Counts the plan
    /// kind used and caches the generic plan in the store.
    pub(crate) fn plan_for(&mut self, ps: &PreparedStatement, values: &[Datum]) -> Result<Option<Rc<Plan>>> {
        let Some((plan, _)) = self.select_plan(ps, values, false)? else {
            return Ok(None);
        };
        Ok(Some(plan))
    }

    /// For `EXPLAIN EXECUTE`, which plans the statement again to describe it: the sizes that lead to the
    /// generic plan `ps` runs with, or `None` if it runs with a custom plan. As in PostgreSQL the plan shown is
    /// counted, and kept if it is a generic one.
    pub(crate) fn plan_to_explain(&mut self, ps: &PreparedStatement) -> Result<Option<Rc<PlannedSizes>>> {
        let Some((_, sizes)) = self.select_plan(ps, &[], true)? else {
            return Ok(None);
        };
        Ok(sizes)
    }

    /// Shared PG `GetCachedPlan` selection for `plan_for` and `plan_to_explain`.
    /// Returns `(plan, Some(generic_sizes))` when generic was chosen, or `(plan, None)` for custom.
    fn select_plan(
        &mut self,
        ps: &PreparedStatement,
        values: &[Datum],
        explain_only: bool,
    ) -> Result<Option<SelectedPlan>> {
        let Some(stmt) = ps.bound.as_ref().filter(|s| s.starts_query()) else {
            return Ok(None);
        };
        let mode = self.plan_cache_guc_snapshot().plan_cache_mode();
        let mut use_generic = ps.uses_generic(mode);
        let mut built_generic: Option<GenericPlan> = None;

        if use_generic {
            let kept = if let Some(kept) = &ps.generic_plan {
                kept.clone()
            } else {
                // EXPLAIN reports the notices of its own planning.
                let reported = self.pending_notices.len();
                let built = self.build_plan(stmt, ps.param_types.clone(), None)?;
                if explain_only {
                    self.pending_notices.truncate(reported);
                }
                let g_cost = crate::plancache::cached_plan_cost(&built.plan, false);
                let now_custom = crate::plancache::choose_custom_plan(
                    mode,
                    ps.param_types.len(),
                    ps.custom_plans,
                    ps.total_custom_cost,
                    Some(g_cost),
                );
                if let Some(slot) = self.prepared.get_mut(&ps.name) {
                    slot.generic_cost = Some(g_cost);
                    slot.generic_plan = if now_custom { None } else { Some(built.clone()) };
                }
                if now_custom {
                    use_generic = false;
                }
                built
            };
            if use_generic {
                built_generic = Some(kept);
            }
        }

        if let Some(kept) = built_generic {
            if let Some(slot) = self.prepared.get_mut(&ps.name) {
                slot.generic_plans += 1;
            }
            return Ok(Some((kept.plan, Some(kept.sizes))));
        }

        let param_values = if values.is_empty() { None } else { Some(values.to_vec()) };
        let custom = self.build_plan(stmt, ps.param_types.clone(), param_values)?;
        let c_cost = crate::plancache::cached_plan_cost(&custom.plan, true);
        if let Some(slot) = self.prepared.get_mut(&ps.name) {
            slot.custom_plans += 1;
            slot.total_custom_cost += c_cost;
        }
        Ok(Some((custom.plan, None)))
    }

    /// Plan one bound statement against the current env (`None` values = generic plan).
    pub(crate) fn build_plan(
        &mut self,
        stmt: &BoundStatement,
        param_types: Vec<TypeId>,
        param_values: Option<Vec<Datum>>,
    ) -> Result<GenericPlan> {
        let env = self.refresh_env()?;
        self.build_plan_with_env(&env, stmt, param_types, param_values)
    }

    pub(crate) fn build_plan_with_env(
        &mut self,
        env: &pgarbor_catalog::CatalogEnv,
        stmt: &BoundStatement,
        param_types: Vec<TypeId>,
        param_values: Option<Vec<Datum>>,
    ) -> Result<GenericPlan> {
        let sizes = Rc::new(PlannedSizes::default());
        let mut pc = self.plan_context(env, param_types, param_values, false)?;
        if let Some(live) = pc.rows_written.take() {
            let sizes = Rc::clone(&sizes);
            pc.rows_written = Some(Box::new(move |table| sizes.of(table, || live(table))));
        }
        let plan = pgarbor_plan::plan(stmt, &pc)?;
        let notices = pc.notices.take();
        drop(pc);
        self.pending_notices.extend(notices);
        let role = plan.depends_on_role.then(|| env.current_user());
        Ok(GenericPlan { plan: Rc::new(plan), sizes, role })
    }

    /// `ColumnInfo`s of a bound statement's result (`None` = NoData).
    pub(super) fn describe_columns(&self, env: &CatalogEnv, stmt: &BoundStatement) -> Result<Option<Vec<ColumnInfo>>> {
        // PG `FetchPreparedStatementResultDesc`: EXECUTE describes the result of the statement it runs.
        if let BoundStatement::Execute(execute) = stmt {
            return Ok(self.prepared.get(&execute.name).and_then(|ps| ps.columns.clone()));
        }
        let cols = match stmt.result_columns() {
            Some(cols) => cols,
            None => return Ok(None),
        };
        let descs: Vec<ColumnDesc> = cols
            .into_iter()
            .map(|c| {
                let (table_oid, column_attnum) = match c.origin {
                    Some(o) => (o.table, o.attnum),
                    None => (0, 0),
                };
                ColumnDesc { name: c.name, type_id: c.ty, table_oid, column_attnum }
            })
            .collect();
        Ok(Some(self.column_infos(env, &descs)?))
    }

    /// Run `f` as one top-level command: start the implicit transaction, commit it when `f` succeeds,
    /// abort it when `f` fails (embedded `prepare` / `execute_prepared`).
    fn run_in_implicit_txn<T>(&mut self, f: impl FnOnce(&mut Session) -> Result<T>) -> Result<T> {
        if self.block == BlockState::Failed {
            return Err(pgarbor_core::error::in_failed_transaction());
        }
        self.ensure_txn()?;
        match f(&mut *self) {
            Ok(value) => {
                self.finish_command()?;
                Ok(value)
            }
            Err(err) => {
                let _ = self.abort_after_error(&err);
                Err(err)
            }
        }
    }

    /// SQL `PREPARE`. `raw` is the PREPARE statement as parsed when its query string arrived: its text
    /// is not lexed again, so a later `SET standard_conforming_strings` does not reread it.
    pub(crate) fn exec_sql_prepare(&mut self, p: &BoundPrepare, raw: Option<&RawStatement>) -> Result<StatementResult> {
        if self.prepared.get(&p.name).is_some() {
            return Err(duplicate_statement(&p.name));
        }
        let raw = raw.cloned().ok_or_else(|| PgError::internal("PREPARE run without its parsed statement"))?;
        self.lock_prepared(&p.statement)?;
        let env = self.refresh_env()?;
        // The binder already bound the inner statement with the final parameter types: reuse it.
        // The views it reads, those below other views too.
        let views = self.bind_context(&env, Vec::new()).and_then(|ctx| pgarbor_sql::bind(&raw, &ctx))?.views;
        let columns = self.describe_columns(&env, &p.statement)?;
        let catalog_version = env.snapshot().version();
        let bound_snapshot = Some(env.snapshot().clone());
        let bound_path = env.path().clone();
        let bound_replica = env.replica_role();
        let prepare_time = self.statement_timestamp()?;
        let query_id = statement_query_id(Some(&p.statement));
        self.prepared.put(PreparedStatement {
            views,
            name: p.name.clone(),
            text: p.query_string.clone(),
            raw: Some(raw),
            cursor: None,
            declared: p.param_types.clone(),
            param_types: p.param_types.clone(),
            columns,
            bound: Some((*p.statement).clone()),
            catalog_version,
            generic_plan: None,
            generic_cost: None,
            from_sql: true,
            prepare_time,
            generic_plans: 0,
            custom_plans: 0,
            total_custom_cost: 0.0,
            query_id,
            bound_path,
            bound_replica,
            bound_role: plan_role(&env, p.depends_on_role),
            bound_snapshot,
        });
        Ok(StatementResult::Command { tag: "PREPARE".to_string() })
    }

    /// SQL `EXECUTE name (args)`.
    pub(crate) fn exec_sql_execute(&mut self, e: &BoundExecute) -> Result<StatementResult> {
        let ps = self.ensure_current(&e.name)?;
        self.lock_views(&ps.views)?;
        let env = self.refresh_env()?;
        let src = SourceMap::new("");
        let args = {
            let ctx = self.bind_context(&env, Vec::new())?;
            pgarbor_sql::binder::utility::coerce_execute_args_at(
                &ctx,
                &src,
                &e.name,
                e.args.clone(),
                &ps.param_types,
                &e.arg_positions,
            )?
        };
        let (values, effects) = self.with_exec("EXECUTE", &env, Vec::new(), ps.param_types.clone(), |cx| {
            args.iter()
                .enumerate()
                .map(|(i, arg)| {
                    pgarbor_exec::eval::eval_standalone(cx, arg, &[]).map_err(|mut err| {
                        // A failing argument (e.g. 22P02 on `'abc'` -> int) points at its source text. A domain
                        // check runs at execution, where PG has no source position for it.
                        let at_run = matches!(arg.kind, pgarbor_sql::ir::ExprKind::CoerceToDomain(_));
                        if err.position.is_none() && !at_run {
                            err.position = e.arg_positions.get(i).copied().flatten();
                        }
                        err
                    })
                })
                .collect::<Result<Vec<Datum>>>()
        })?;
        self.pending_notices.extend(effects.notices);
        self.run_prepared(&e.name, ParamValues { types: ps.param_types.clone(), values })
    }

    /// SQL `DEALLOCATE [ALL | name]` (tag `DEALLOCATE` / `DEALLOCATE ALL`).
    pub(crate) fn exec_sql_deallocate(&mut self, name: Option<&str>) -> Result<StatementResult> {
        match name {
            None => {
                // DEALLOCATE ALL drops named statements only; the unnamed one is not in PG's table.
                self.prepared.named.clear();
                Ok(StatementResult::Command { tag: "DEALLOCATE ALL".to_string() })
            }
            Some(n) => {
                if self.prepared.remove(n).is_none() {
                    return Err(missing_statement(n));
                }
                Ok(StatementResult::Command { tag: "DEALLOCATE".to_string() })
            }
        }
    }

    /// Run a prepared statement once with final parameter values and return the materialized result
    /// (used by SQL EXECUTE and the embedded `execute_prepared`).
    pub(crate) fn run_prepared(&mut self, name: &str, params: ParamValues) -> Result<StatementResult> {
        let ps = self.ensure_current(name)?;
        if params.values.len() != ps.param_types.len() {
            return Err(PgError::new(
                SqlState::PROTOCOL_VIOLATION,
                format!(
                    "bind message supplies {} parameters, but prepared statement \"{}\" requires {}",
                    params.values.len(),
                    name,
                    ps.param_types.len()
                ),
            ));
        }
        if let Some(command) = ps.cursor.clone() {
            let out = self.run_cursor_with(&command, &params)?;
            self.pending_notices.extend(out.notices);
            return Ok(out.result);
        }
        let stmt = match ps.bound.as_ref() {
            Some(s) => s,
            None => return Ok(StatementResult::Empty),
        };
        if let Some(result) = self.exec_session_statement(stmt, ps.raw.as_ref())? {
            return Ok(result);
        }
        // CREATE TABLE AS EXECUTE runs another prepared statement's query, with that one's parameters.
        let resolved = match (stmt, ps.raw.as_ref()) {
            (BoundStatement::CreateTableAs(ctas), Some(raw)) if ctas.execute.is_some() => {
                let mut ctas = ctas.clone();
                // The other statement's arguments are evaluated and its query planned before execution.
                self.live_txn()?.begin_statement()?;
                self.resolve_ctas_execute(&mut ctas, raw)?.map(|run_with| (BoundStatement::CreateTableAs(ctas), run_with))
            }
            _ => None,
        };
        let (stmt, plan, values, types) = match &resolved {
            Some((inner, (values, types))) => {
                (inner, self.plan_statement(inner, types, values)?.map(Rc::new), values.clone(), types.clone())
            }
            None => (stmt, self.plan_for(&ps, &params.values)?, params.values.clone(), ps.param_types.clone()),
        };
        if let BoundStatement::Rewritten(rewritten) = stmt {
            for query in &rewritten.queries {
                self.lock_prepared(query)?;
            }
        }
        let env = self.refresh_env()?;
        let command = command_name(stmt);
        let mut chan = self.copy_channel.take();
        let takes_rows = self.rule_results.is_some() && matches!(stmt, BoundStatement::Rewritten(_));
        let mut rule_rows = takes_rows.then(Vec::new);
        let run = self.with_exec(command, &env, values, types, |cx| {
            cx.stmt.rule_rows = rule_rows.take();
            let result = match chan.as_deref_mut() {
                Some(c) => pgarbor_exec::execute_with_channel(stmt, plan.as_deref(), cx, c),
                None => pgarbor_exec::execute_with_channel(stmt, plan.as_deref(), cx, &mut NoCopyChannel),
            };
            rule_rows = cx.stmt.rule_rows.take();
            result
        });
        self.copy_channel = chan;
        let (exec_result, effects) = run?;
        self.pending_notices.extend(effects.notices);
        self.set_rule_results(&env, rule_rows)?;
        match exec_result {
            ExecResult::Empty => Ok(StatementResult::Empty),
            ExecResult::Command { tag } => Ok(StatementResult::Command { tag }),
            ExecResult::Rows { desc, rows, tag } => {
                let columns = self.column_infos(&env, &desc)?;
                Ok(StatementResult::Rows { columns, rows, tag })
            }
        }
    }

    /// Embedded convenience: `PREPARE` over the extended path, returning the description.
    pub fn prepare(&mut self, name: &str, sql: &str, param_types: &[Oid]) -> Result<StatementDescription> {
        stack::deep(|| self.prepare_deep(name, sql, param_types))
    }

    fn prepare_deep(&mut self, name: &str, sql: &str, param_types: &[Oid]) -> Result<StatementDescription> {
        let declared: Vec<TypeId> = param_types.iter().map(|oid| TypeId::of(*oid)).collect();
        self.run_in_implicit_txn(|s| s.prepare_in_txn(name, sql, &declared))
    }

    /// Parse and bind `sql` as the named statement, inside the transaction the caller already started.
    /// The statement's own snapshot is taken by `prepare_statement` before anything reads the catalog.
    pub(crate) fn prepare_in_txn(&mut self, name: &str, sql: &str, declared: &[TypeId]) -> Result<StatementDescription> {
        let sql = self.database_text(sql)?;
        self.prepare_statement(name, &sql, declared, false)?;
        let ps = self.prepared.get(name).ok_or_else(|| missing_statement(name))?;
        Ok(StatementDescription {
            param_oids: ps.param_types.iter().map(|t| t.oid).collect(),
            columns: ps.columns.clone(),
        })
    }

    /// Embedded convenience: execute a prepared statement with typed values. Each execution is its own
    /// statement and takes a fresh snapshot before the catalog or any table is read (as an extended
    /// Execute does).
    pub fn execute_prepared(&mut self, name: &str, params: &[Datum]) -> Result<StatementResult> {
        stack::deep(|| {
            self.run_in_implicit_txn(|s| {
                s.live_txn()?.begin_statement()?;
                s.execute_in_txn(name, params)
            })
        })
    }

    /// Run a prepared statement with typed values inside the current transaction, using the snapshot it
    /// already has. The caller takes the statement's snapshot first (`begin_statement`), or is the
    /// statement that just bound `name` under its own snapshot.
    pub(crate) fn execute_in_txn(&mut self, name: &str, params: &[Datum]) -> Result<StatementResult> {
        let values = self.database_values(params)?;
        let types = self.ensure_current(name)?.param_types;
        for (ty, value) in types.iter().zip(&values) {
            self.check_param_domains(*ty, value)?;
        }
        self.run_prepared(name, ParamValues { types: Vec::new(), values })
    }
}
