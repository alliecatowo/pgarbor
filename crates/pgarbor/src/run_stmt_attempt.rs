use std::rc::Rc;

use pgarbor_catalog::model::{Persistence, RelKind};
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_common::time::Instant;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_exec::copy::CopyChannel;
use pgarbor_exec::error::is_catalog_retry;
use pgarbor_exec::eval::eval_standalone;
use pgarbor_exec::execute::NoCopyChannel;
use pgarbor_exec::{execute_with_channel, finish_vacuum, vacuum_relation, vacuum_work_list, ExecResult};
use pgarbor_plan::context::PlannedSizes;
use pgarbor_plan::Plan;
use pgarbor_sql::extra_stmt::ExtraStatement;
use pgarbor_sql::ir::{
    BoundCreateTableAs, BoundDrop, BoundExecute, BoundExplain, BoundStatement, BoundVacuum,
    CopyDirection, CopyTarget, MaintenanceKind,
};
use pgarbor_sql::{BindOutput, RawStatement};
use pgarbor_types::{Datum, TypeId};

use crate::session::Session;
use crate::txn_block::{allowed_in_failed_block, BlockState};
use crate::types::StatementResult;

use super::run_stmt_helpers::{
    command_name, format_auto_explain_notice, should_sample_auto_explain,
};
use super::{statement_needs_snapshot, statement_reads_in_passing, ParamValues, MAX_CATALOG_ATTEMPTS};

type ExplainExecuteParts = (BoundStatement, Vec<Datum>, Vec<TypeId>, Option<Rc<PlannedSizes>>);

/// A COPY channel that notes that data went through it.
struct Watched<'a> {
    chan: &'a mut dyn CopyChannel,
    used: &'a mut bool,
}

impl CopyChannel for Watched<'_> {
    fn start(&mut self, direction: CopyDirection, binary: bool, columns: usize) -> Result<()> {
        *self.used = true;
        self.chan.start(direction, binary, columns)
    }
    fn read_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        *self.used = true;
        self.chan.read_chunk()
    }
    fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
        *self.used = true;
        self.chan.write_chunk(data)
    }
    fn notices(&mut self, queue: &mut Vec<PgError>) -> Result<()> {
        self.chan.notices(queue)
    }
}

impl Session {
    /// A partitioned index cannot be dropped CONCURRENTLY (PostgreSQL `RemoveRelations`), except that of a
    /// temporary table, which no other session can use: the word means nothing there.
    fn reject_concurrent_partitioned_drop(&mut self, drop: &BoundDrop) -> Result<()> {
        let env = self.refresh_env()?;
        for target in &drop.targets {
            let partitioned = match env.lookup_class(target.schema.as_deref(), &target.name)? {
                Some(ClassRef::Index(oid)) => {
                    let snap = env.snapshot();
                    snap.index(oid)
                        .and_then(|i| snap.relation(i.table))
                        .is_some_and(|t| t.kind == RelKind::PartitionedTable && t.persistence != Persistence::Temp)
                }
                _ => false,
            };
            if partitioned {
                return Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("cannot drop partitioned index \"{}\" concurrently", target.name),
                ));
            }
        }
        Ok(())
    }

    /// One bind/plan/execute attempt (steps 2-6). Notices are appended to `notices` as they arise.
    pub(super) fn run_attempt(
        &mut self,
        raw: &RawStatement,
        params: &ParamValues,
        identified: bool,
        notices: &mut Vec<PgError>,
    ) -> Result<StatementResult> {
        let cfg = self.stmt_log_config();
        let stmt_stats_t0 = cfg.log_statement_stats.then(Instant::now);
        let result = self.run_attempt_body(raw, params, identified, notices, cfg);
        if let Some(t0) = stmt_stats_t0
            && result.is_ok()
        {
            cfg.log_phase_stats(
                &self.db,
                "QUERY STATISTICS",
                t0.elapsed().as_secs_f64() * 1000.0,
            );
        }
        result
    }

    fn run_attempt_body(
        &mut self,
        raw: &RawStatement,
        params: &ParamValues,
        identified: bool,
        notices: &mut Vec<PgError>,
        cfg: crate::stmt_log::StmtLogConfig,
    ) -> Result<StatementResult> {
        if cfg.debug_print_parse {
            cfg.log_debug_tree(&self.db, "parse tree", &raw.parsed);
        }
        // Step 2 (failed block) and steps 3-4 (snapshot, catalog refresh, bind).
        let bind_t0 = cfg.log_parser_stats.then(Instant::now);
        let bound = self.bind_attempt(raw, params);
        if let Some(t0) = bind_t0
            && bound.is_ok()
        {
            cfg.log_phase_stats(
                &self.db,
                "PARSE ANALYSIS STATISTICS",
                t0.elapsed().as_secs_f64() * 1000.0,
            );
        }
        let BindOutput { mut statement, param_types, notices: bind_notices, views, .. } = bound?;
        if cfg.debug_print_rewritten {
            cfg.log_debug_tree(&self.db, "rewritten parse tree", &statement);
        }
        notices.extend(bind_notices);
        // What the analysis of a plannable statement shares with equal ones replaces the hash of its text.
        if identified
            && matches!(
                statement,
                BoundStatement::Query(_)
                    | BoundStatement::Insert(_)
                    | BoundStatement::Update(_)
                    | BoundStatement::Delete(_)
                    | BoundStatement::Merge(_)
            )
        {
            let query_id = Some(pgarbor_sql::jumble::query_id(&statement));
            self.handle.shared().update_activity(|a| a.query_id = query_id);
        }
        if let BoundStatement::Explain(explain) = &statement
            && let Some((n, position)) = explain.options.unbound_param
                && n as usize > params.values.len() {
                    let mut error =
                        PgError::new(SqlState::UNDEFINED_PARAMETER, format!("there is no parameter ${n}"));
                    error.position = position;
                    return Err(error);
                }
        self.lock_views(&views)?;
        // Every query of a rewritten statement is locked before the first one runs (PG `AcquireRewriteLocks`),
        // so that a change committed meanwhile is found while nothing is written yet.
        if let BoundStatement::Rewritten(rewritten) = &statement {
            for query in &rewritten.queries {
                self.lock_prepared(query)?;
            }
        }

        if let BoundStatement::Drop(drop) = &mut statement
            && raw.drops_index_concurrently()? {
                self.reject_concurrent_partitioned_drop(drop)?;
                drop.concurrently = true;
            }

        // Step 5: session-level statements never reach the executor.
        if let Some(mut result) = self.exec_session_statement(&statement, Some(raw))? {
            if let (Some(tag), StatementResult::Command { tag: completion }) = (raw.session_completion_tag(), &mut result) {
                *completion = tag.to_string();
            }
            return Ok(result);
        }

        self.check_statement_txn_block(&statement)?;

        // Outside a transaction block VACUUM and ANALYZE commit between relations.
        if let BoundStatement::Vacuum(v) = &statement
            && self.block == BlockState::Started {
                return self.vacuum_in_own_transactions(v, notices);
            }

        let values = params.values.clone();
        let types = param_types;


        let (statement, values, types, generic_explain) =
            self.substitute_execute_stmt(statement, raw, values, types)?;

        // Step 5 (plannable statements) and step 6 (execute).
        // A generic plan (EXPLAIN EXECUTE under force_generic_plan) shows `$n`, not the supplied values.
        let plan_values: &[Datum] = if generic_explain.is_some() { &[] } else { &values };
        let pgss = crate::pg_stat_statements::global();
        let plan_t0 = (pgss.is_enabled() || self.guc.auto_explain_config().is_some()).then(Instant::now);
        let plan = self.plan_statement(&statement, &types, plan_values)?;
        let plan_ms = plan_t0.map(|t0| t0.elapsed().as_secs_f64() * 1000.0);
        if let (Some(ms), Some(_)) = (plan_ms, plan.as_ref())
            && pgss.is_enabled() {
                let text = raw.source.text();
                let qid = pgarbor_sql::jumble::query_id(&statement);
                pgss.record_plan(self.user_oid, self.database_oid, qid, true, text, ms);
            }
        let auto_cfg = if statement.is_plannable() && !matches!(statement, BoundStatement::Explain(_)) {
            self.guc.auto_explain_config().filter(|cfg| should_sample_auto_explain(cfg.sample_rate))
        } else {
            None
        };
        let env = self
            .env
            .clone()
            .ok_or_else(|| PgError::internal("statement executed without a catalog environment"))?;
        let command = command_name(&statement);
        // COPY sends data while it runs, so it also gets the notices that come before that data.
        let mut earlier: Vec<PgError> = Vec::new();
        let outlet = match (&statement, plan.as_ref()) {
            (BoundStatement::Query(_), Some(plan)) if self.declaring.is_none() && self.row_sink.is_some() => {
                self.row_outlet(self.column_infos(&env, &plan.output)?, &[], true)?
            }
            _ => None,
        };
        if matches!(statement, BoundStatement::Copy(_)) || outlet.is_some() {
            earlier.append(notices);
            earlier.append(&mut self.pending_notices);
        }
        let mut channel = self.copy_channel.take();
        // Data the client has sent or been sent cannot be asked for, or sent, a second time.
        let mut copied = false;
        let for_cursor = self.declaring.is_some();
        let backward = plan.as_ref().is_some_and(|p| p.root.supports_backward_scan());
        let mut source = None;
        let takes_rows = self.rule_results.is_some() && matches!(statement, BoundStatement::Rewritten(_));
        let mut rule_rows = takes_rows.then(Vec::new);
        let auto_analyze_direct = auto_cfg.is_some_and(|cfg| cfg.log_analyze)
            && plan.is_some()
            && !for_cursor
            && outlet.is_none()
            && !takes_rows
            && matches!(
                statement,
                BoundStatement::Query(_)
                    | BoundStatement::Insert(_)
                    | BoundStatement::Update(_)
                    | BoundStatement::Delete(_)
                    | BoundStatement::Merge(_)
            );
        let mut auto_actuals: Option<Vec<pgarbor_plan::explain_fmt::NodeActual>> = None;
        let auto_t0 = auto_cfg.map(|_| Instant::now());
        let exec_stats_t0 = cfg.log_executor_stats.then(Instant::now);
        let executed = self.with_exec(command, &env, values, types.clone(), |cx| {
            cx.stmt.for_cursor = for_cursor;
            cx.stmt.rule_rows = rule_rows.take();
            cx.stmt.generic_plan = generic_explain;
            cx.se.notices.borrow_mut().append(&mut earlier);
            cx.stmt.outlet = outlet.as_ref().map(crate::row_stream::as_exec);
            let mut result = if auto_analyze_direct {
                if let Some(p) = plan.as_ref() {
                    cx.se.options.collect_stats = true;
                    let run = (|| -> Result<ExecResult> {
                        let mut stream = pgarbor_exec::open_plan(p, cx)?;
                        let rows = stream.fetch(cx, None)?;
                        let tag = stream.command_tag();
                        auto_actuals = stream.actuals();
                        let has_result = matches!(p.kind, pgarbor_plan::plan::PlanKind::Select) || !p.output.is_empty();
                        if has_result {
                            Ok(ExecResult::Rows { desc: p.output.clone(), rows, tag })
                        } else {
                            Ok(ExecResult::Command { tag })
                        }
                    })();
                    cx.se.options.collect_stats = false;
                    run
                } else {
                    execute_with_channel(&statement, plan.as_ref(), cx, &mut NoCopyChannel)
                }
            } else {
                match channel.as_deref_mut() {
                    Some(chan) => execute_with_channel(&statement, plan.as_ref(), cx, &mut Watched { chan, used: &mut copied }),
                    None => execute_with_channel(&statement, plan.as_ref(), cx, &mut NoCopyChannel),
                }
            };
            crate::row_stream::put_last(outlet.as_ref(), cx, &mut result);
            source = cx.stmt.cursor_source.take();
            rule_rows = cx.stmt.rule_rows.take();
            result
        });
        let auto_elapsed_ms = auto_t0.map(|t0| t0.elapsed().as_secs_f64() * 1000.0);
        if let Some(t0) = exec_stats_t0
            && executed.is_ok()
        {
            cfg.log_phase_stats(
                &self.db,
                "EXECUTOR STATISTICS",
                t0.elapsed().as_secs_f64() * 1000.0,
            );
        }
        // Put the COPY channel back on success and on error alike.
        self.copy_channel = channel;
        self.rows_left |= outlet.as_ref().is_some_and(|o| o.borrow().sent);
        self.copied |= copied;
        notices.append(&mut earlier);
        let (exec_result, side) = executed?;
        notices.extend(side.notices);
        if let (Some(cfg), Some(plan_ref), Some(elapsed_ms)) = (auto_cfg, plan.as_ref(), auto_elapsed_ms)
            && elapsed_ms >= cfg.log_min_duration_ms as f64
                && let Some(notice) = format_auto_explain_notice(
                    cfg,
                    raw.source.text(),
                    plan_ref,
                    plan_ms.unwrap_or(0.0),
                    elapsed_ms,
                    auto_actuals,
                    self.identifies_queries().then(|| pgarbor_sql::jumble::query_id(&statement)),
                ) {
                    notices.push(notice);
                }
        self.set_rule_results(&env, rule_rows)?;
        // Enable in-process `pg_stat_statements` collection once the extension is loaded.
        if let BoundStatement::Ext(ext) = &statement
            && matches!(
                ext.as_ref(),
                pgarbor_catalog::ddl::ext_spec::ExtDdl::CreateExtension { name, .. }
                    if name == "pg_stat_statements"
            ) {
                crate::pg_stat_statements::global().set_enabled(true);
            }

        match exec_result {
            ExecResult::Empty => Ok(StatementResult::Empty),
            ExecResult::Command { tag } => Ok(StatementResult::Command { tag }),
            ExecResult::Rows { desc, rows, tag } => {
                let columns = self.column_infos(&env, &desc)?;
                if for_cursor {
                    self.declaring = Some(crate::portal::DeclaredQuery { columns: desc, source, backward });
                }
                Ok(StatementResult::Rows { columns, rows, tag })
            }
        }
    }

    /// Step 2 (failed block) and steps 3-4 (snapshot, catalog refresh, bind).
    fn bind_attempt(&mut self, raw: &RawStatement, params: &ParamValues) -> Result<BindOutput> {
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
    fn check_statement_txn_block(&mut self, statement: &BoundStatement) -> Result<()> {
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
    fn substitute_execute_stmt(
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
    fn vacuum_in_own_transactions(&mut self, v: &BoundVacuum, notices: &mut Vec<PgError>) -> Result<StatementResult> {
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
