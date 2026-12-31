use pgarbor_common::time::Instant;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_exec::error::is_catalog_retry;
use pgarbor_exec::eval::eval_standalone;
use pgarbor_exec::{finish_vacuum, vacuum_relation, vacuum_work_list};
use pgarbor_plan::Plan;
use pgarbor_sql::extra_stmt::ExtraStatement;
use pgarbor_sql::ir::{
    BoundCreateTableAs, BoundExecute, BoundExplain, BoundStatement, BoundVacuum, CopyTarget,
    MaintenanceKind,
};
use pgarbor_sql::{BindOutput, RawStatement};
use pgarbor_types::{Datum, TypeId};

use crate::session::Session;
use crate::txn_block::{allowed_in_failed_block, BlockState};
use crate::types::StatementResult;

use super::super::{statement_needs_snapshot, statement_reads_in_passing, ParamValues, MAX_CATALOG_ATTEMPTS};
use super::ExplainExecuteParts;

impl Session {
    /// Step 2 (failed block) and steps 3-4 (snapshot, catalog refresh, bind).
    pub(super) fn bind_attempt(&mut self, raw: &RawStatement, params: &ParamValues) -> Result<BindOutput> {
        let bound = if self.block == BlockState::Failed {
            match self.bind_statement(raw, &params.types) {
                Ok(out) if allowed_in_failed_block(&out.statement) => out,
                _ => return Err(pgarbor_core::error::in_failed_transaction()),
            }
        } else {
            if raw.drops_index_concurrently()? {
                self.prevent_in_transaction_block("DROP INDEX CONCURRENTLY")?;
            }
            self.check_lock_table_block(raw)?;
            self.check_refresh_read_only(raw)?;
            let needs_snapshot = match raw.as_extra() {
                // Changing constraint modes reads only the catalog, unless postponed checks are waiting.
                Some(ExtraStatement::SetConstraints { .. }) => self.deferred.has_pending(),
                _ => statement_needs_snapshot(raw),
            };
            if needs_snapshot {
                self.live_txn()?.begin_statement()?;
            } else if statement_reads_in_passing(raw) {
                self.live_txn()?.begin_passing_statement()?;
            }
            // Constraint names are resolved against the current catalog even without a snapshot,
            // so the environment of an earlier statement must not be reused.
            if !needs_snapshot
                && matches!(raw.as_extra(), Some(ExtraStatement::SetConstraints { names: Some(_), .. }))
                && !self.live_txn()?.has_snapshot()
            {
                self.env = None;
            }
            self.refresh_env()?;
            self.bind_statement(raw, &params.types)?
        };
        Ok(bound)
    }

    /// Read-only and transaction-block guards before execution.
    pub(super) fn check_statement_txn_block(&mut self, statement: &BoundStatement) -> Result<()> {
        // PG refuses a schema change in a read-only transaction before it asks whether the command may run
        // inside a transaction block.
        if matches!(statement, BoundStatement::CreateIndex(_) | BoundStatement::AlterTable(_)
            | BoundStatement::Alter(_) | BoundStatement::Ext(_) | BoundStatement::CreateDatabase(_)
            | BoundStatement::DropDatabase { .. } | BoundStatement::CreateTablespace(_)
            | BoundStatement::DropTablespace { .. })
        {
            self.txn.as_ref().map_or(Ok(()), |t| t.check_writable(&statement.tag()))?;
        }

        match &statement {
            BoundStatement::SetConstraints(_) => self.warn_no_transaction_block("SET CONSTRAINTS"),
            BoundStatement::Maintenance { kind: MaintenanceKind::Cluster { .. }, targets, .. } if targets.is_empty() => {
                self.prevent_in_transaction_block("CLUSTER")?;
            }
            // A partitioned table is clustered one partition per transaction.
            BoundStatement::Maintenance { kind: MaintenanceKind::Cluster { .. }, targets, .. } => {
                let env = self.refresh_env()?;
                let kind = targets.first().and_then(|t| env.snapshot().relation(*t)).map(|r| r.kind);
                if kind == Some(pgarbor_catalog::model::RelKind::PartitionedTable) {
                    self.prevent_in_transaction_block("CLUSTER")?;
                }
            }
            BoundStatement::Vacuum(v) if v.vacuum => {
                self.prevent_in_transaction_block("VACUUM")?;
            }
            BoundStatement::Maintenance { kind: MaintenanceKind::ReindexConcurrently { .. }, .. } => {
                self.prevent_in_transaction_block("REINDEX CONCURRENTLY")?;
            }
            BoundStatement::Maintenance { kind: MaintenanceKind::ReindexMultiple(command)
                | MaintenanceKind::ReindexNotOwner { command, .. }, .. } => {
                self.prevent_in_transaction_block(command)?;
            }
            BoundStatement::Maintenance { kind: MaintenanceKind::ReindexEmptySchema { concurrently, .. }, .. } => {
                let command = if *concurrently { "REINDEX CONCURRENTLY" } else { "REINDEX SCHEMA" };
                self.prevent_in_transaction_block(command)?;
            }
            BoundStatement::Maintenance { kind: MaintenanceKind::Reindex, targets, .. } => {
                let env = self.refresh_env()?;
                pgarbor_exec::utility::check_partitioned_reindex(env.snapshot(), targets, |command| {
                    self.prevent_in_transaction_block(command)
                })?;
            }
            BoundStatement::CreateIndex(spec) if spec.concurrently => {
                self.prevent_in_transaction_block("CREATE INDEX CONCURRENTLY")?;
            }
            BoundStatement::AlterTable(alter) if alter.commands.iter().any(|c| matches!(c,
                pgarbor_sql::ir::AlterTableCmd::DetachPartition { mode: pgarbor_sql::ir::DetachMode::Concurrently, .. })) => {
                self.prevent_in_transaction_block("ALTER TABLE ... DETACH CONCURRENTLY")?;
            }
            BoundStatement::Ext(ext) => {
                let env = self.refresh_env()?;
                if let Some(command) = pgarbor_exec::ddl_ext::subscription_outside_block(&env, ext) {
                    self.prevent_in_transaction_block(command)?;
                }
            }
            BoundStatement::CreateDatabase(_) => self.prevent_in_transaction_block("CREATE DATABASE")?,
            BoundStatement::DropDatabase { .. } => self.prevent_in_transaction_block("DROP DATABASE")?,
            BoundStatement::CreateTablespace(_) => self.prevent_in_transaction_block("CREATE TABLESPACE")?,
            BoundStatement::DropTablespace { .. } => self.prevent_in_transaction_block("DROP TABLESPACE")?,
            BoundStatement::Alter(action) if matches!(**action, pgarbor_sql::ir::AlterAction::DatabaseTablespace { .. }) => {
                self.prevent_in_transaction_block("ALTER DATABASE SET TABLESPACE")?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Resolve EXPLAIN EXECUTE and CREATE TABLE AS EXECUTE against prepared statements.
    pub(super) fn substitute_execute_stmt(
        &mut self,
        mut statement: BoundStatement,
        raw: &RawStatement,
        mut values: Vec<Datum>,
        mut types: Vec<TypeId>,
    ) -> Result<ExplainExecuteParts> {
        // EXPLAIN EXECUTE: run the prepared statement's inner statement under EXPLAIN.
        let substituted = match &statement {
            BoundStatement::Explain(explain) => match explain.statement.as_ref() {
                BoundStatement::Execute(exe) => {
                    let (inner, vals, ptypes, generic) = self.explain_execute_parts(exe, raw)?;
                    let explain_stmt = BoundStatement::Explain(Box::new(BoundExplain {
                        options: explain.options.clone(),
                        statement: Box::new(inner),
                        option_error: explain.option_error.clone(),
                    }));
                    Some((explain_stmt, vals, ptypes, generic))
                }
                _ => None,
            },
            _ => None,
        };
        // CREATE TABLE AS EXECUTE: the prepared statement supplies the query and the columns.
        let ctas = match &mut statement {
            BoundStatement::CreateTableAs(ctas) => Some(ctas),
            BoundStatement::Explain(explain) => match explain.statement.as_mut() {
                BoundStatement::CreateTableAs(ctas) => Some(ctas),
                _ => None,
            },
            _ => None,
        };
        if let Some(ctas) = ctas
            && let Some((vals, ptypes)) = self.resolve_ctas_execute(ctas, raw)? {
                values = vals;
                types = ptypes;
            }
        let mut generic_explain = None;
        if let Some((explain_stmt, vals, ptypes, generic)) = substituted {
            statement = explain_stmt;
            values = vals;
            types = ptypes;
            generic_explain = generic;
        }
        Ok((statement, values, types, generic_explain))
    }

    /// Keep the rows of the SELECTs that rules added to the statement that just ran.
    pub(crate) fn set_rule_results(
        &mut self,
        env: &pgarbor_catalog::CatalogEnv,
        rows: Option<Vec<pgarbor_exec::rewritten::RuleRows>>,
    ) -> Result<()> {
        let Some(rows) = rows else { return Ok(()) };
        let results = rows
            .into_iter()
            .map(|r| Ok(StatementResult::Rows { columns: self.column_infos(env, &r.desc)?, rows: r.rows, tag: String::new() }))
            .collect::<Result<_>>()?;
        self.rule_results = Some(results);
        Ok(())
    }

    /// VACUUM / ANALYZE that is not part of a transaction block: with several relations, the
    /// listing transaction is committed and each relation gets its own, so one relation's locks
    /// are released before the next is waited for. An error keeps the work already committed.
    pub(super) fn vacuum_in_own_transactions(&mut self, v: &BoundVacuum, notices: &mut Vec<PgError>) -> Result<StatementResult> {
        let command = if v.vacuum { "VACUUM" } else { "ANALYZE" };
        let limits = self.live_txn()?.limits();
        let env = self.refresh_env()?;
        let (work, side) = self.with_exec(command, &env, Vec::new(), Vec::new(), |cx| vacuum_work_list(cx, v))?;
        notices.extend(side.notices);
        let own_transactions = work.len() > 1;
        if own_transactions {
            self.end_transaction(true)?;
        }
        for item in &work {
            let mut attempt = 0;
            let queued = self.pending_notices.len();
            loop {
                attempt += 1;
                if own_transactions || attempt > 1 {
                    self.ensure_txn()?;
                    let txn = self.live_txn()?;
                    txn.set_limits(limits);
                    txn.begin_statement()?;
                }
                let env = self.refresh_env()?;
                match self.with_exec(command, &env, Vec::new(), Vec::new(), |cx| vacuum_relation(cx, v, item)) {
                    Ok(((), side)) => {
                        notices.extend(side.notices);
                        break;
                    }
                    // Only this relation is redone: the ones before it are committed. The name is not looked up again
                    // either: a relation dropped while its lock was waited for is skipped with a warning.
                    Err(e) if attempt < MAX_CATALOG_ATTEMPTS && is_catalog_retry(&e) && self.read_committed() => {
                        // The attempt that finishes reports them again.
                        self.pending_notices.truncate(queued);
                        self.end_transaction(false)?;
                    }
                    Err(e) => return Err(e),
                }
            }
            if own_transactions {
                self.end_transaction(true)?;
            }
        }
        // The caller ends the statement's transaction as it does for any other.
        let mut attempt = 0;
        let queued = self.pending_notices.len();
        loop {
            attempt += 1;
            self.ensure_txn()?;
            if own_transactions || attempt > 1 {
                let txn = self.live_txn()?;
                txn.set_limits(limits);
                txn.begin_statement()?;
            }
            let env = self.refresh_env()?;
            match self.with_exec(command, &env, Vec::new(), Vec::new(), |cx| finish_vacuum(cx, v)) {
                Ok(((), side)) => {
                    notices.extend(side.notices);
                    break;
                }
                Err(e) if attempt < MAX_CATALOG_ATTEMPTS && is_catalog_retry(&e) && self.read_committed() => {
                    self.pending_notices.truncate(queued);
                    self.end_transaction(false)?;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(StatementResult::Command { tag: command.to_string() })
    }

    /// Plan `statement` when it reads data (module docs, step 5): plannable statements, and the query
    /// of `COPY (query) TO`. `None` for everything the executor runs without a plan.
    pub(crate) fn plan_statement(&mut self, statement: &BoundStatement, types: &[TypeId], values: &[Datum]) -> Result<Option<Plan>> {
        let copy_query: Option<&BoundStatement> = match statement {
            BoundStatement::Copy(copy) => match &copy.target {
                CopyTarget::Query(q) => Some(q),
                CopyTarget::Table { .. } => None,
            },
            _ => None,
        };
        let to_plan: &BoundStatement = match copy_query {
            Some(q) => q,
            None if statement.starts_query() => statement,
            None => return Ok(None),
        };
        let env = self
            .env
            .as_ref()
            .ok_or_else(|| PgError::internal("statement planned without a catalog environment"))?;
        let param_values = if values.is_empty() { None } else { Some(values.to_vec()) };
        let ctx = self.plan_context(env, types.to_vec(), param_values, false)?;
        let stmt_log = self.stmt_log_config();
        let plan_stats_t0 = stmt_log.log_planner_stats.then(Instant::now);
        let plan = pgarbor_plan::plan(to_plan, &ctx)?;
        if let Some(t0) = plan_stats_t0 {
            stmt_log.log_phase_stats(&self.db, "PLANNER STATISTICS", t0.elapsed().as_secs_f64() * 1000.0);
        }
        if stmt_log.debug_print_plan {
            stmt_log.log_debug_tree(&self.db, "plan", &plan);
        }
        let notices = ctx.notices.take();
        drop(ctx);
        self.pending_notices.extend(notices);
        Ok(Some(plan))
    }

    /// `CREATE TABLE AS EXECUTE`: give `ctas` the query and columns of its prepared statement and return
    /// the argument values and parameter types that query runs with. `None` for a plain query.
    pub(crate) fn resolve_ctas_execute(
        &mut self,
        ctas: &mut BoundCreateTableAs,
        raw: &RawStatement,
    ) -> Result<Option<(Vec<Datum>, Vec<TypeId>)>> {
        let Some(execute) = ctas.execute.take() else { return Ok(None) };
        let (exe, aliases) = *execute;
        let (inner, values, types, _) = self.explain_execute_parts(&exe, raw)?;
        let BoundStatement::Query(query) = inner else {
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, "prepared statement is not a SELECT"));
        };
        ctas.table.columns = {
            let env = self
                .env
                .as_ref()
                .ok_or_else(|| PgError::internal("CREATE TABLE AS EXECUTE without a catalog environment"))?;
            let ctx = self.bind_context(env, Vec::new())?;
            pgarbor_sql::binder::ddl_table::ctas_columns_in(&ctx, &query, &aliases)?
        };
        ctas.query = query;
        ctas.from_execute = true;
        Ok(Some((values, types)))
    }

    /// For `EXPLAIN EXECUTE name (args)`: the prepared statement's bound inner statement, the evaluated
    /// argument values and the parameter types (module docs, step 5).
    fn explain_execute_parts(
        &mut self,
        exe: &BoundExecute,
        raw: &RawStatement,
    ) -> Result<ExplainExecuteParts> {
        let prepared = self.ensure_current(&exe.name)?;
        let inner = prepared.bound.clone().ok_or_else(|| {
            PgError::internal(format!("prepared statement \"{}\" has no statement to explain", exe.name))
        })?;
        let coerced = {
            let env = self
                .env
                .as_ref()
                .ok_or_else(|| PgError::internal("EXPLAIN EXECUTE without a catalog environment"))?;
            let ctx = self.bind_context(env, Vec::new())?;
            pgarbor_sql::binder::utility::coerce_execute_args(
                &ctx,
                &raw.source,
                &exe.name,
                exe.args.clone(),
                &prepared.param_types,
            )?
        };
        let env = self
            .env
            .clone()
            .ok_or_else(|| PgError::internal("EXPLAIN EXECUTE without a catalog environment"))?;
        let (values, _side) = self.with_exec("EXECUTE", &env, Vec::new(), Vec::new(), |cx| {
            let mut out = Vec::with_capacity(coerced.len());
            for arg in &coerced {
                out.push(eval_standalone(cx, arg, &[])?);
            }
            Ok(out)
        })?;
        let generic = self.plan_to_explain(&prepared)?;
        Ok((inner, values, prepared.param_types, generic))
    }
}
