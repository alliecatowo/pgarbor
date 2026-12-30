use pgarbor_common::{PgError, Result};
use pgarbor_core::types::TxnState;
use pgarbor_core::{BackendState, SessionShared};
use pgarbor_exec::error::is_catalog_retry;
use pgarbor_exec::execute::NoCopyChannel;
use pgarbor_exec::{execute_with_channel, ExecResult};
use pgarbor_sql::ir::BoundStatement;
use pgarbor_sql::{BindOutput, RawStatement};

use crate::guc_derive;
use crate::plancache::{self, CachedPlanMeta, PlanInvalidation};
use crate::run_stmt::MAX_CATALOG_ATTEMPTS;
use crate::session::{cacheable_command_name, PlanCacheGucSnapshot, Session, SimpleCacheEntry};
use crate::txn_block::BlockState;
use crate::types::{StatementOutput, StatementResult};

use super::{now_unix_us, StepFailure};

type SimpleCacheAttempt = Option<(StatementResult, Vec<PgError>, Option<SimpleCacheEntry>)>;

impl Session {
    /// Execute `sql` directly from the per-session LRU plan cache if present and valid.
    /// Returns `None` on miss/invalidation so the caller falls through to the normal parse path.
    pub(super) fn try_run_cached_simple(
        &mut self,
        sql: &str,
        started: u64,
        check_output: &mut impl FnMut(&Session, &StatementOutput) -> Result<()>,
    ) -> Option<std::result::Result<StatementOutput, StepFailure>> {
        let (entry, guc_snap) = self.lookup_simple_plan_with_guc(sql)?;
        if guc_snap.discard_caches > 0
            || guc_snap.force_custom_plan
            || self.guc.auto_explain_config().is_some()
            || self.stmt_log_config().is_active()
            || self.txn_sampled.get()
            || entry.planner_guc_epoch != guc_snap.planner_guc_epoch
            || entry.search_path_raw != guc_snap.search_path_raw
            || entry.current_user != self.user_oid
            || entry.session_user != self.session_user_oid
        {
            self.remove_simple_plan(sql);
            return None;
        }

        let _replaced_portal = self.portals.remove("");
        let begins = self.block == BlockState::Idle;
        if let Err(error) = self.ensure_txn() {
            return Some(Err(StepFailure { error, notices: Vec::new() }));
        }
        if let Err(error) = self.live_txn().and_then(pgarbor_core::Txn::begin_statement) {
            return Some(Err(StepFailure { error, notices: Vec::new() }));
        }
        let env = match self.fast_refresh_env(guc_snap.planner_guc_epoch) {
            Ok(env) => env,
            Err(error) => return Some(Err(StepFailure { error, notices: Vec::new() })),
        };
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
            self.remove_simple_plan(sql);
            return None;
        }

        self.record_plan_cache_hit();
        let shared = std::sync::Arc::clone(self.handle.shared());
        if shared.interrupts.take_memory_log() {
            self.log_memory_contexts();
        }
        let query_id = guc_snap.identifies_queries.then_some(entry.query_id).flatten();
        let max_query_bytes = self.stmt_log_config().track_activity_query_size;
        let activity_sql = crate::stmt_log::truncate_utf8_bytes(sql, max_query_bytes);
        shared.update_activity(|a| {
            if begins {
                a.xact_start_us = Some(started);
            }
            a.query_id = query_id;
            a.state = BackendState::Active;
            if a.query != activity_sql {
                a.query.clear();
                a.query.push_str(activity_sql);
            }
            a.query_start_us = Some(started);
            a.state_change_ms = started / 1000;
        });

        let pgss = crate::pg_stat_statements::global();
        let pgss_t0 = (pgss.is_enabled() && !sql.is_empty()).then(pgarbor_common::time::Instant::now);
        let outcome = (|| -> Result<StatementOutput> {
            self.follow_server_settings()?;
            let limits = guc_snap.wait_limits();
            shared.interrupts.begin_statement(limits.statement_deadline);
            shared.interrupts.set_log_lock_waits(guc_derive::log_lock_waits(&self.guc).unwrap_or(false));
            shared.interrupts.set_log_lock_failures(self.guc.show("log_lock_failures").ok().and_then(|v| crate::guc_value::parse_bool(&v).ok().flatten()).unwrap_or(false));
            if let Some(txn) = self.txn.as_mut() {
                txn.set_limits(limits);
            }
            self.notices_sent = 0;
            self.mid_statement_commit = false;
            self.rows_left = false;
            self.copied = false;
            self.forget_kept_members();

            let res = (|| -> Result<StatementOutput> {
                if !entry.views.is_empty() {
                    self.lock_views(&entry.views)?;
                }
                let mut earlier: Vec<PgError> = Vec::new();
                let outlet = match &entry.statement {
                    BoundStatement::Query(_) if self.declaring.is_none() && self.row_sink.is_some() => {
                        let cols = entry.columns.clone().unwrap_or_default();
                        self.row_outlet(cols, &[], true)?
                    }
                    _ => None,
                };
                if outlet.is_some() {
                    earlier.append(&mut self.pending_notices);
                }
                let mut channel = self.copy_channel.take();
                let executed = self.with_exec(entry.command, &env, Vec::new(), Vec::new(), |cx| {
                    cx.stmt.for_cursor = false;
                    cx.stmt.rule_rows = None;
                    cx.stmt.generic_plan = None;
                    cx.se.notices.borrow_mut().append(&mut earlier);
                    cx.stmt.outlet = outlet.as_ref().map(crate::row_stream::as_exec);
                    let mut result = pgarbor_exec::execute_with_channel(
                        &entry.statement,
                        Some(&entry.plan),
                        cx,
                        &mut NoCopyChannel,
                    );
                    crate::row_stream::put_last(outlet.as_ref(), cx, &mut result);
                    result
                });
                self.copy_channel = channel.take();
                self.rows_left |= outlet.as_ref().is_some_and(|o| o.borrow().sent);
                let (exec_result, side) = executed?;
                if let Some(txn) = self.txn.as_mut() {
                    txn.unpin_snapshot();
                }
                let mut notices = earlier;
                notices.extend(side.notices);
                notices.append(&mut self.pending_notices);
                self.filter_client_notices(&mut notices);
                let param_status = self.take_reported_changes();
                let result = match exec_result {
                    ExecResult::Empty => StatementResult::Empty,
                    ExecResult::Command { tag } => StatementResult::Command { tag },
                    ExecResult::Rows { desc, rows, tag } => {
                        let columns = match &entry.columns {
                            Some(cols) => cols.clone(),
                            None => self.column_infos(&env, &desc)?,
                        };
                        StatementResult::Rows { columns, rows, tag }
                    }
                };
                Ok(StatementOutput { earlier: Vec::new(), result, notices, param_status, result_formats: Vec::new() })
            })();
            if let Some(txn) = self.txn.as_mut() {
                txn.end_passing_statement();
            }
            self.settle_attempts(res, &limits)
        })();
        shared.interrupts.end_statement();

        if let Err(e) = &outcome
            && is_catalog_retry(e) && !self.mid_statement_commit && !self.rows_left && !self.copied {
                self.remove_simple_plan(sql);
                return None;
            }
        if let (Some(t0), Ok(o)) = (pgss_t0, &outcome) {
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let qid = query_id.unwrap_or_else(|| crate::query_id::query_id(sql));
            let key = crate::pg_stat_statements::PgssKey {
                userid: self.user_oid,
                dbid: self.database_oid,
                queryid: qid,
                toplevel: true,
            };
            pgss.record_exec(key, sql, elapsed_ms, o.result.rows().len() as i64);
        }
        let finished = now_unix_us() / 1000;
        let state = match &outcome {
            Err(_) if self.block == BlockState::InBlock => BackendState::IdleInTransactionAborted,
            _ => BackendState::after_statement(self.txn.as_ref().map_or(TxnState::Idle, |t| t.state())),
        };
        shared.update_activity(|a| {
            a.state = state;
            a.state_change_ms = finished;
            a.wait = None;
        });

        let mut output = match outcome {
            Ok(output) => output,
            Err(error) => return Some(Err(StepFailure { error, notices: Vec::new() })),
        };
        if let Err(error) = check_output(self, &output) {
            let notices = std::mem::take(&mut output.notices);
            return Some(Err(StepFailure { error, notices }));
        }
        self.end_implicit_block();
        let committed = self.finish_command();
        if committed.is_ok() {
            output.notices.extend(self.take_client_notices());
        }
        output.param_status.extend(self.take_reported_changes());
        if let Err(error) = committed {
            let notices = std::mem::take(&mut output.notices);
            return Some(Err(StepFailure { error, notices }));
        }
        if self.block == BlockState::Idle {
            shared.update_activity(|a| {
                a.state = BackendState::Idle;
                a.state_change_ms = finished;
            });
        }
        Some(Ok(output))
    }

    /// Execute a single cache-candidate statement on cache miss and store its plan in the
    /// per-session LRU cache when it has no notices, rules, temp tables, or role dependence.
    /// Returns `None` to fall back to `run_query_statement` on catalog retry or non-simple cases.
    pub(super) fn run_and_cache_simple(
        &mut self,
        sql: &str,
        stmt: &RawStatement,
        started: u64,
        check_output: &mut impl FnMut(&Session, &StatementOutput) -> Result<()>,
    ) -> Option<std::result::Result<StatementOutput, StepFailure>> {
        let guc_snap = self.plan_cache_guc_snapshot();
        if guc_snap.discard_caches > 0
            || guc_snap.force_custom_plan
            || self.guc.auto_explain_config().is_some()
            || self.stmt_log_config().is_active()
            || self.txn_sampled.get()
        {
            return None;
        }
        let begins = self.block == BlockState::Idle;
        if let Err(error) = self.ensure_txn() {
            return Some(Err(StepFailure { error, notices: Vec::new() }));
        }
        let shared = std::sync::Arc::clone(self.handle.shared());
        if shared.interrupts.take_memory_log() {
            self.log_memory_contexts();
        }
        // `run_simple_string` already set state/query/query_start_us/state_change_ms.
        shared.update_activity(|a| {
            if begins {
                a.xact_start_us = Some(started);
            }
            a.query_id = None;
        });

        let pgss = crate::pg_stat_statements::global();
        let pgss_t0 = (pgss.is_enabled() && !sql.is_empty()).then(pgarbor_common::time::Instant::now);
        let mut cache_entry: Option<SimpleCacheEntry> = None;
        let mut fallback = false;
        let outcome = (|| -> Result<StatementOutput> {
            self.follow_server_settings()?;
            let limits = guc_derive::wait_limits(&self.guc, pgarbor_common::time::Instant::now())?;
            shared.interrupts.begin_statement(limits.statement_deadline);
            shared.interrupts.set_log_lock_waits(guc_derive::log_lock_waits(&self.guc)?);
            shared.interrupts.set_log_lock_failures(self.guc.show("log_lock_failures").ok().and_then(|v| crate::guc_value::parse_bool(&v).ok().flatten()).unwrap_or(false));
            if let Some(txn) = self.txn.as_mut() {
                txn.set_limits(limits);
            }
            self.notices_sent = 0;
            self.mid_statement_commit = false;
            self.rows_left = false;
            self.copied = false;
            self.forget_kept_members();
            let queued_before = self.pending_notices.len();

            let mut attempt = 0u32;
            let result = loop {
                attempt += 1;
                self.pending_notices.truncate(queued_before);
                cache_entry = None;
                let attempt_res = self.execute_and_build_simple_cache_entry(
                    stmt,
                    &guc_snap,
                    &shared,
                    queued_before,
                );

                match attempt_res {
                    Ok(Some((res, notices, built_entry))) => {
                        cache_entry = built_entry;
                        break Ok((res, notices));
                    }
                    Ok(None) => {
                        self.pending_notices.truncate(queued_before);
                        fallback = true;
                        break Err(PgError::internal("fallback to run_query_statement"));
                    }
                    Err(e)
                        if attempt < MAX_CATALOG_ATTEMPTS
                            && is_catalog_retry(&e)
                            && !self.mid_statement_commit
                            && !self.rows_left
                            && !self.copied => continue,
                    Err(e) => break Err(e),
                }
            };
            if let Some(txn) = self.txn.as_mut() {
                txn.unpin_snapshot();
            }
            if let Some(txn) = self.txn.as_mut() {
                txn.end_passing_statement();
            }
            if fallback {
                return Err(PgError::internal("fallback to run_query_statement"));
            }
            let (res, mut notices) = match result {
                Ok(v) => v,
                Err(e) => return self.settle_attempts(Err(e), &limits),
            };
            notices.append(&mut self.pending_notices);
            self.filter_client_notices(&mut notices);
            let param_status = self.take_reported_changes();
            let out = StatementOutput { earlier: Vec::new(), result: res, notices, param_status, result_formats: Vec::new() };
            self.settle_attempts(Ok(out), &limits)
        })();
        shared.interrupts.end_statement();
        if fallback {
            return None;
        }

        self.record_plan_cache_miss();
        if outcome.is_ok()
            && let Some(entry) = cache_entry {
                self.insert_simple_plan(sql.to_string(), entry);
            }
        if let (Some(t0), Ok(o)) = (pgss_t0, &outcome) {
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let qid = crate::query_id::query_id(sql);
            let key = crate::pg_stat_statements::PgssKey {
                userid: self.user_oid,
                dbid: self.database_oid,
                queryid: qid,
                toplevel: true,
            };
            pgss.record_exec(key, sql, elapsed_ms, o.result.rows().len() as i64);
        }
        let finished = now_unix_us() / 1000;
        let state = match &outcome {
            Err(_) if self.block == BlockState::InBlock => BackendState::IdleInTransactionAborted,
            _ => BackendState::after_statement(self.txn.as_ref().map_or(TxnState::Idle, |t| t.state())),
        };
        shared.update_activity(|a| {
            a.state = state;
            a.state_change_ms = finished;
            a.wait = None;
        });

        let mut output = match outcome {
            Ok(output) => output,
            Err(error) => return Some(Err(StepFailure { error, notices: Vec::new() })),
        };
        if let Err(error) = check_output(self, &output) {
            let notices = std::mem::take(&mut output.notices);
            return Some(Err(StepFailure { error, notices }));
        }
        self.end_implicit_block();
        let committed = self.finish_command();
        if committed.is_ok() {
            output.notices.extend(self.take_client_notices());
        }
        output.param_status.extend(self.take_reported_changes());
        if let Err(error) = committed {
            let notices = std::mem::take(&mut output.notices);
            return Some(Err(StepFailure { error, notices }));
        }
        if self.block == BlockState::Idle {
            shared.update_activity(|a| {
                a.state = BackendState::Idle;
                a.state_change_ms = finished;
            });
        }
        Some(Ok(output))
    }

    fn execute_and_build_simple_cache_entry(
        &mut self,
        stmt: &RawStatement,
        guc_snap: &PlanCacheGucSnapshot,
        shared: &std::sync::Arc<SessionShared>,
        queued_before: usize,
    ) -> Result<SimpleCacheAttempt> {
        let mut cache_entry: Option<SimpleCacheEntry> = None;
        self.live_txn()?.begin_statement()?;
        let env = self.refresh_env()?;
        let bound = pgarbor_sql::binder::plhook::no_parameters(&stmt.source, || {
            self.bind_statement(stmt, &[])
        })?;
        let BindOutput {
            statement,
            param_types,
            notices: bind_notices,
            views,
            depends_on_role,
            ..
        } = bound;
        let query_id = guc_snap
            .identifies_queries
            .then(|| pgarbor_sql::jumble::query_id(&statement));
        if let Some(qid) = query_id {
            shared.update_activity(|a| a.query_id = Some(qid));
        }
        self.lock_views(&views)?;
        let before_plan_notices = self.pending_notices.len();
        let generic = if statement.starts_query() && param_types.is_empty() {
            if views.is_empty() {
                Some(self.build_plan_with_env(&env, &statement, Vec::new(), None)?)
            } else {
                Some(self.build_plan(&statement, Vec::new(), None)?)
            }
        } else {
            None
        };
        let plan_had_notices = self.pending_notices.len() > before_plan_notices;
        let plan = generic.as_ref().map(|g| std::rc::Rc::clone(&g.plan));
        let env = self.env.clone().unwrap_or(env);
        let columns = match &plan {
            Some(p) if matches!(statement, BoundStatement::Query(_)) => {
                Some(self.column_infos(&env, &p.output)?)
            }
            _ => None,
        };
        let Some(exec_cmd) = (match (&statement, plan.as_ref()) {
            (BoundStatement::Query(_), Some(_)) => Some("SELECT"),
            (BoundStatement::Insert(_), Some(_)) => Some("INSERT"),
            (BoundStatement::Update(_), Some(_)) => Some("UPDATE"),
            (BoundStatement::Delete(_), Some(_)) => Some("DELETE"),
            _ => None,
        }) else {
            return Ok(None);
        };
        let mut earlier: Vec<PgError> = Vec::new();
        let outlet = match (&statement, plan.as_ref(), columns.as_ref()) {
            (BoundStatement::Query(_), Some(_), Some(cols))
                if self.declaring.is_none() && self.row_sink.is_some() =>
            {
                self.row_outlet(cols.clone(), &[], true)?
            }
            _ => None,
        };
        if outlet.is_some() {
            earlier.extend(bind_notices.iter().cloned());
            earlier.append(&mut self.pending_notices);
        }
        let mut notices = bind_notices.clone();
        let mut channel = self.copy_channel.take();
        let executed = self.with_exec(exec_cmd, &env, Vec::new(), param_types, |cx| {
            cx.stmt.for_cursor = false;
            cx.stmt.rule_rows = None;
            cx.stmt.generic_plan = None;
            cx.se.notices.borrow_mut().append(&mut earlier);
            cx.stmt.outlet = outlet.as_ref().map(crate::row_stream::as_exec);
            let mut result = match channel.as_deref_mut() {
                Some(chan) => execute_with_channel(&statement, plan.as_deref(), cx, chan),
                None => execute_with_channel(&statement, plan.as_deref(), cx, &mut NoCopyChannel),
            };
            crate::row_stream::put_last(outlet.as_ref(), cx, &mut result);
            result
        });
        self.copy_channel = channel;
        self.rows_left |= outlet.as_ref().is_some_and(|o| o.borrow().sent);
        let (exec_result, side) = executed?;
        if outlet.is_some() {
            notices = earlier;
        }
        notices.extend(side.notices);

        let had_any_notices = !notices.is_empty()
            || plan_had_notices
            || self.pending_notices.len() > queued_before;
        if !had_any_notices && self.kept_members.is_empty()
            && let Some(built) = generic
                && let Some(command) = cacheable_command_name(
                    &statement,
                    &env,
                    &built.plan.deps,
                    depends_on_role || built.plan.depends_on_role,
                ) {
                    let plan_deps = plancache::merge_view_deps(built.plan.deps.clone(), &views);
                    let snap = env.snapshot().clone();
                    let meta = CachedPlanMeta {
                        query_snapshot: snap.clone(),
                        query_deps: plan_deps.clone(),
                        plan_snapshot: Some(snap.clone()),
                        plan_deps: Some(plan_deps),
                        search_path: env.path().clone(),
                        rewrite_role: None,
                        plan_role: built.role,
                        replica_role: env.replica_role(),
                        attr_versions: Vec::new(),
                    };
                    cache_entry = Some(SimpleCacheEntry {
                        statement,
                        plan: built.plan,
                        columns: columns.clone(),
                        views,
                        query_id,
                        command,
                        meta,
                        catalog_version: snap.version(),
                        stats_stamp: snap.data().stats_stamp,
                        search_path_raw: guc_snap.search_path_raw.clone(),
                        planner_guc_epoch: guc_snap.planner_guc_epoch,
                        current_user: self.user_oid,
                        session_user: self.session_user_oid,
                        temp_schema_present: snap.namespace(self.temp_namespace_oid()).is_some(),
                    });
                }

        let res = match exec_result {
            ExecResult::Empty => StatementResult::Empty,
            ExecResult::Command { tag } => StatementResult::Command { tag },
            ExecResult::Rows { desc, rows, tag } => {
                let columns = match columns {
                    Some(cols) => cols,
                    None => self.column_infos(&env, &desc)?,
                };
                StatementResult::Rows { columns, rows, tag }
            }
        };
        Ok(Some((res, notices, cache_entry)))
    }
}
