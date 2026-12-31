use std::rc::Rc;

use pgarbor_catalog::model::{Persistence, RelKind};
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_common::time::Instant;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_exec::copy::CopyChannel;
use pgarbor_exec::execute::NoCopyChannel;
use pgarbor_exec::{execute_with_channel, ExecResult};
use pgarbor_plan::context::PlannedSizes;
use pgarbor_sql::ir::{BoundDrop, BoundStatement, CopyDirection};
use pgarbor_sql::{BindOutput, RawStatement};
use pgarbor_types::{Datum, TypeId};

use crate::session::Session;
use crate::txn_block::BlockState;
use crate::types::StatementResult;

use super::run_stmt_helpers::{
    command_name, format_auto_explain_notice, should_sample_auto_explain,
};
use super::ParamValues;

pub(super) type ExplainExecuteParts = (BoundStatement, Vec<Datum>, Vec<TypeId>, Option<Rc<PlannedSizes>>);

#[path = "run_stmt_attempt_ops.rs"]
mod run_stmt_attempt_ops;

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
}
