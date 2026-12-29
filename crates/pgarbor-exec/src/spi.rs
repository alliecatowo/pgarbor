//! Statement execution from inside the executor (PG `spi.c`): procedural code (SQL functions,
//! PL/pgSQL) runs SQL text through parse -> bind -> plan -> execute over the CURRENT [`ExecContext`]
//! (same transaction, same catalog environment, notices queued on the same session env).
//!
//! * Parameters: the nested statement gets its own `$n` values (`se.params` / `se.param_types` are
//!   swapped in for the duration of the statement and restored afterwards, also on error).
//! * The nested statement fires the AFTER events of its own rows only, when it ends (`PlanStream::fetch`).
//! * Plans are generic (`param_values: None`): constants are folded at plan time, parameter values are
//!   only seen at run time, which keeps PG's split between planning and execution errors.
//! * Session-level statements: `SET`/`RESET` go through the GUC table, `SHOW` returns one row;
//!   transaction control is rejected (callers decide the error text first); others are 0A000.
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use pgarbor_catalog::branch_read::{BranchCatalogs, BranchCatalogsRef};
use pgarbor_catalog::env::CatalogEnv;
use pgarbor_catalog::CatalogSnapshot;
use pgarbor_common::{BranchId, Oid, PgError, Result, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_plan::plan::ColumnDesc;
use pgarbor_plan::context::ConstraintExclusion;
use pgarbor_plan::inline::FunctionInlining;
use pgarbor_plan::{PlanContext, PlanOptions};
use pgarbor_sql::binder::plhook::{bind_with_hook, PlVarHook};
use pgarbor_sql::ir::{BoundStatement, CopyTarget};
use pgarbor_sql::{BindContext, BindOutput, BindSession, RawStatement};
use pgarbor_types::{Datum, TypeId};

use crate::context::ExecContext;
use crate::execute::execute;
use crate::result::ExecResult;

/// Rows (or the command outcome) of one nested statement.
#[derive(Clone, Debug, Default)]
pub struct SpiResult {
    pub columns: Vec<ColumnDesc>,
    pub rows: Vec<Vec<Datum>>,
    pub tag: String,
    /// Rows processed (`SPI_processed`): rows returned, or rows affected by DML.
    pub processed: u64,
    /// The statement returns rows (query or DML with RETURNING).
    pub returns_rows: bool,
}

/// Parse SQL text into statements (42601 errors carry positions into `text`).
pub fn parse(text: &str) -> Result<Vec<RawStatement>> {
    pgarbor_sql::parse(text)
}

/// The session's `transform_null_equals`.
pub fn transform_null_equals(cx: &ExecContext) -> bool {
    cx.se.guc.get("transform_null_equals").is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "on" | "true" | "yes" | "1"))
}

/// The settings SQL text inside a routine (embedded or dynamic) is lexed under: the session's,
/// as for a client's query string.
pub fn lexing(cx: &ExecContext) -> pgarbor_sql::Lexing {
    let on = |name| cx.se.guc.get(name).is_none_or(|value| value != "off");
    pgarbor_sql::Lexing {
        standard_conforming_strings: on("standard_conforming_strings"),
        escape_string_warning: on("escape_string_warning"),
        backslash_quote: on("backslash_quote"),
        encoding: cx.se.env.database_encoding(),
    }
}

/// [`parse`] under the session's string settings, raising the lexer's warnings.
pub fn parse_in_session(cx: &ExecContext, text: &str) -> Result<Vec<RawStatement>> {
    let lexing = lexing(cx);
    if lexing.standard_conforming_strings {
        return parse(text);
    }
    let mut warnings = Vec::new();
    let parsed = pgarbor_sql::parse_client(text, lexing, &mut warnings);
    cx.se.notices.borrow_mut().extend(warnings.into_iter().map(|mut w| {
        if let Some(at) = w.position.take() {
            w.internal_position = Some(at);
            w.internal_query = Some(text.to_string());
        }
        w
    }));
    parsed
}

/// Bind one statement against the current environment. `declared` = types of `$1..$n`.
/// The views it reads are locked ACCESS SHARE to the end of the transaction, as for top-level SQL.
pub fn bind(cx: &mut ExecContext, raw: &RawStatement, declared: &[TypeId], hook: Option<Rc<dyn PlVarHook>>) -> Result<BindOutput> {
    let transform = transform_null_equals(cx);
    let bound = analyze(cx, raw, declared, hook, transform)?;
    lock_views(cx, &bound)?;
    Ok(bound)
}

/// The binding alone, for a caller that holds a borrow of the environment over it or remembers the
/// `transform_null_equals` of an earlier analysis. It must call [`lock_views`] before it plans the
/// statement.
pub(crate) fn analyze(
    cx: &ExecContext,
    raw: &RawStatement,
    declared: &[TypeId],
    hook: Option<Rc<dyn PlVarHook>>,
    transform_null_equals: bool,
) -> Result<BindOutput> {
    let ctx = bind_context(cx, &cx.se.env, declared, transform_null_equals);
    match hook {
        Some(h) => bind_with_hook(raw, &ctx, h),
        None => pgarbor_sql::bind(raw, &ctx),
    }
}

/// [`analyze`], also telling whether the statement read another branch's catalog, whose changes this
/// session's snapshot does not show.
pub(crate) fn analyze_tracking_branches(
    cx: &ExecContext,
    raw: &RawStatement,
    declared: &[TypeId],
    hook: Rc<dyn PlVarHook>,
    transform_null_equals: bool,
) -> Result<(BindOutput, bool)> {
    let Some(catalogs) = cx.se.env.branch_catalogs() else {
        return Ok((analyze(cx, raw, declared, Some(hook), transform_null_equals)?, false));
    };
    let used = Arc::new(TrackedCatalogs { inner: Arc::clone(catalogs), used: AtomicBool::new(false) });
    let env = cx.se.env.clone().with_branch_catalogs(used.clone());
    let out = bind_with_hook(raw, &bind_context(cx, &env, declared, transform_null_equals), hook)?;
    Ok((out, used.used.load(Ordering::Relaxed)))
}

#[derive(Debug)]
struct TrackedCatalogs {
    inner: BranchCatalogsRef,
    used: AtomicBool,
}

impl BranchCatalogs for TrackedCatalogs {
    fn env(&self, branch: &str) -> Result<(BranchId, CatalogEnv)> {
        self.used.store(true, Ordering::Relaxed);
        self.inner.env(branch)
    }
}

pub(crate) fn bind_context<'a>(
    cx: &ExecContext,
    env: &'a CatalogEnv,
    declared: &[TypeId],
    transform_null_equals: bool,
) -> BindContext<'a> {
    BindContext {
        env,
        session: BindSession { database: cx.se.services.database_name() },
        io_config: cx.se.io.clone(),
        statement_timestamp: cx.se.txn_ts,
        declared_params: declared.to_vec(),
        transform_null_equals,
    }
}

/// ACCESS SHARE on the views the statement reads, held to the end of the transaction. The plan scans
/// only the relations under a view, so nothing else makes DROP and ALTER of the view wait.
pub(crate) fn lock_views(cx: &mut ExecContext, bound: &BindOutput) -> Result<()> {
    for &view in &bound.views {
        cx.txn.lock_relation(view, LockMode::AccessShare, WaitPolicy::Block)?;
    }
    Ok(())
}

/// Planner options from the session GUCs (`enable_*`).
pub fn plan_options(cx: &ExecContext) -> PlanOptions {
    let g = cx.se.guc;
    let on = |name: &str| g.get(name).map(|v| matches!(v.to_ascii_lowercase().as_str(), "on" | "true" | "yes" | "1")).unwrap_or(true);
    let standard = PlanOptions::default();
    let real = |n: &str, d: f64| g.get(n).and_then(|v| v.parse::<f64>().ok()).unwrap_or(d);
    let ecs = g.get("effective_cache_size").and_then(|v| if v.bytes().all(|b| b.is_ascii_digit()) { v.parse::<f64>().ok() } else { crate::memory_model::bytes(&v).map(|b| b as f64 / 8192.0) }).unwrap_or(standard.cost.effective_cache_size);
    let sc = standard.cost;
    PlanOptions {
        parallel: pgarbor_plan::parallel::ParallelOptions::from_settings(|name| g.get(name)),
        enable_seqscan: on("enable_seqscan"),
        enable_indexscan: on("enable_indexscan"),
        enable_self_join_elimination: on("enable_self_join_elimination"),
        enable_indexonlyscan: on("enable_indexonlyscan"),
        enable_bitmapscan: on("enable_bitmapscan"),
        enable_tidscan: on("enable_tidscan"),
        enable_hashjoin: on("enable_hashjoin"),
        enable_mergejoin: on("enable_mergejoin"),
        enable_nestloop: on("enable_nestloop"),
        enable_hashagg: on("enable_hashagg"),
        enable_sort: on("enable_sort"),
        enable_incremental_sort: on("enable_incremental_sort"),
        enable_presorted_aggregate: on("enable_presorted_aggregate"),
        enable_group_by_reordering: on("enable_group_by_reordering"),
        enable_distinct_reordering: on("enable_distinct_reordering"),
        enable_material: on("enable_material"),
        enable_memoize: on("enable_memoize"),
        from_collapse_limit: g.get("from_collapse_limit").and_then(|v| v.parse().ok()).unwrap_or(standard.from_collapse_limit),
        join_collapse_limit: g.get("join_collapse_limit").and_then(|v| v.parse().ok()).unwrap_or(standard.join_collapse_limit),
        geqo_threshold: if on("geqo") { g.get("geqo_threshold").and_then(|v| v.parse().ok()).unwrap_or(standard.geqo_threshold) } else { usize::MAX },
        enable_partition_pruning: on("enable_partition_pruning"),
        enable_partitionwise_join: on("enable_partitionwise_join"),
        enable_partitionwise_aggregate: on("enable_partitionwise_aggregate"),
        constraint_exclusion: g.get("constraint_exclusion").map_or(standard.constraint_exclusion, |v| ConstraintExclusion::named(&v)),
        hash_mem: crate::memory_model::hash_mem(cx) as f64,
        work_mem: g.get("work_mem").and_then(|v| crate::memory_model::bytes(&v)).map_or(standard.work_mem, |b| b as f64),
        cost: pgarbor_plan::context::CostParams { seq_page_cost: real("seq_page_cost", sc.seq_page_cost), random_page_cost: real("random_page_cost", sc.random_page_cost), effective_cache_size: ecs, cpu_tuple_cost: real("cpu_tuple_cost", sc.cpu_tuple_cost), cpu_index_tuple_cost: real("cpu_index_tuple_cost", sc.cpu_index_tuple_cost), cpu_operator_cost: real("cpu_operator_cost", sc.cpu_operator_cost) },
        io_config: cx.se.io.clone(),
        ..standard
    }
}

/// `cursor_tuple_fraction`: the share of its rows the query of a cursor is planned for.
pub(crate) fn cursor_fraction(cx: &ExecContext) -> Result<f64> {
    let Some(text) = cx.se.guc.get("cursor_tuple_fraction") else { return Ok(0.0) };
    text.parse().map_err(|_| PgError::internal(format!("cursor_tuple_fraction is \"{text}\"")))
}

/// Plan `stmt` when it reads data (plannable statements and `COPY (query) TO`).
pub fn plan(cx: &ExecContext, stmt: &BoundStatement, param_types: &[TypeId]) -> Result<Option<pgarbor_plan::Plan>> {
    plan_custom(cx, stmt, param_types, None)
}

/// `plan`, folding the parameters as constants when their values are given (PG's custom plan).
pub fn plan_custom(
    cx: &ExecContext,
    stmt: &BoundStatement,
    param_types: &[TypeId],
    param_values: Option<&[Datum]>,
) -> Result<Option<pgarbor_plan::Plan>> {
    let copy_query: Option<&BoundStatement> = match stmt {
        BoundStatement::Copy(copy) => match &copy.target {
            CopyTarget::Query(q) => Some(q),
            CopyTarget::Table { .. } => None,
        },
        _ => None,
    };
    let to_plan: &BoundStatement = match copy_query {
        Some(q) => q,
        None if stmt.starts_query() => stmt,
        None => return Ok(None),
    };
    let env = cx.se.env.clone();
    let ctx = PlanContext {
        env: &env,
        param_types: param_types.to_vec(),
        param_values: param_values.map(<[Datum]>::to_vec),
        options: plan_options(cx),
        rows_written: Some(Box::new(|table| cx.txn.rows_written(table))),
        notices: Default::default(),
        functions: FunctionInlining::new(|| Ok(bind_context(cx, &env, &[], transform_null_equals(cx)).into())),
    };
    let plan = pgarbor_plan::plan(to_plan, &ctx)?;
    ctx.notices.take().into_iter().for_each(|n| cx.se.notice(n));
    Ok(Some(plan))
}

/// The error for a transaction statement run from PL/pgSQL SQL text (0A000). Callers that reject
/// it before execution (`plpgsql::hook`) use the same error, so the message stays in one place.
pub fn unsupported_transaction_command() -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "unsupported transaction command in PL/pgSQL")
}

/// Run `statement`, one statement of a routine that is not read-only, from its analysis to its end. Under
/// READ COMMITTED it reads what is committed when it starts, table definitions included; the calling
/// statement then goes on with its own snapshot.
///
/// A statement that finds the catalog changed while it waited for a lock starts again. The session does
/// that for the whole command, but not once the routine has committed, and there is no need to when the
/// statement has written nothing.
pub(crate) fn in_own_snapshot<T>(
    cx: &mut ExecContext,
    mut statement: impl FnMut(&mut ExecContext) -> Result<T>,
) -> Result<T> {
    let mut retry = None;
    loop {
        let outer = cx.txn.push_statement_snapshot()?;
        if let (Some(e), None) = (retry.take(), &outer) {
            return Err(e);
        }
        let behind = std::mem::take(&mut cx.stmt.catalog_behind);
        let caller = match (outer.is_some() || behind).then(|| follow_catalog(cx)).transpose() {
            Ok(caller) => caller.flatten(),
            Err(e) => {
                cx.stmt.catalog_behind = behind;
                outer.map_or(Ok(()), |o| cx.txn.pop_statement_snapshot(o))?;
                return Err(e);
            }
        };
        // Run again here, the statement is handed the sequence values and locks it took the first time.
        // Where rows have left the query around it, only this statement can be run again.
        let left = cx.txn.set_output_left(false);
        let writes = cx.txn.writes_so_far();
        let inval_before = cx.stmt.inval_epoch;
        let attempted = crate::restart::attempt(cx, |cx| left || cx.txn.writes_so_far() == writes, &mut statement);
        cx.txn.set_output_left(left);
        let (out, again) = match attempted {
            Ok(attempted) => attempted,
            Err(e) => (Err(e), false),
        };
        cx.stmt.catalog_behind = behind;
        let popped = outer.map_or(Ok(()), |o| cx.txn.pop_statement_snapshot(o));
        let out = out.and_then(|value| popped.map(|()| value));
        // What the statement itself did to the catalog stays, as do invalidations accepted by a
        // relation lock (`LOCK TABLE`, PG `AcceptInvalidationMessages`).
        if let Some((env, followed)) = caller
            && cx.stmt.inval_epoch == inval_before
            && cx.se.env.snapshot().ptr_eq(&followed)
        {
            cx.se.env = cx.se.env.with_snapshot(env);
            cx.stmt.tables.borrow_mut().clear();
            *cx.stmt.partitions.borrow_mut() = crate::partition::PartCache::default();
        }
        match out {
            Err(e) if again => {
                cx.check_interrupts()?;
                retry = Some(e);
            }
            out => return out,
        }
    }
}

/// Take the catalog from the transaction's snapshot if other sessions have changed it since `cx.se.env` was
/// made. Returns the catalog before and after.
pub(crate) fn follow_catalog(cx: &mut ExecContext) -> Result<Option<(CatalogSnapshot, CatalogSnapshot)>> {
    let version = pgarbor_catalog::persist::read_version(&*cx.txn)?;
    let before = cx.se.env.snapshot().clone();
    if before.version() == version {
        return Ok(None);
    }
    let known = cx.stmt.followed_catalog.take().filter(|c| c.version() == version);
    let after = match known {
        Some(known) => known,
        None => CatalogSnapshot::load(&*cx.txn)?,
    };
    cx.stmt.followed_catalog = Some(after.clone());
    cx.se.env = cx.se.env.with_snapshot(after.clone());
    cx.stmt.tables.borrow_mut().clear();
    *cx.stmt.partitions.borrow_mut() = crate::partition::PartCache::default();
    Ok(Some((before, after)))
}

/// Refresh `cx.stmt.masking.role` from `cx.se.env.current_user()` when masking is active.
pub(crate) fn sync_masking_role(cx: &mut ExecContext) {
    let user = cx.se.env.current_user();
    if let Some(cfg) = cx.stmt.masking.as_ref()
        && let Some(role_name) = cx.se.env.snapshot().role(user).map(|r| r.name.as_str())
        && role_name != cfg.role
    {
        let mut updated = (**cfg).clone();
        updated.role = role_name.to_owned();
        cx.stmt.masking = Some(std::rc::Rc::new(updated));
    }
}

/// Run `f` with `cx.stmt.masking` cleared, restoring it even on error or unwind.
pub(crate) fn without_masking<T>(cx: &mut ExecContext, f: impl FnOnce(&mut ExecContext) -> T) -> T {
    let saved = cx.stmt.masking.take();
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(cx)));
    cx.stmt.masking = saved;
    sync_masking_role(cx);
    match res { Ok(v) => v, Err(p) => std::panic::resume_unwind(p) }
}

/// Execute a bound (and, when plannable, planned) statement with `$n` = `values` (module docs).
pub fn execute_bound(cx: &mut ExecContext, stmt: &BoundStatement, plan: Option<&pgarbor_plan::Plan>, types: &[TypeId], values: &[Datum]) -> Result<SpiResult> {
    use BoundStatement as S;
    if !matches!(stmt, S::Set(_) | S::SetRole { .. } | S::SetSessionAuthorization { .. } | S::Show(_) | S::Reset(_) | S::Transaction(_)) { cx.stmt.snapshot_unused = false; }
    without_masking(cx, |cx| execute_bound_with_masking(cx, stmt, plan, types, values))
}

/// Like [`execute_bound`], but preserves `cx.stmt.masking` (used by client-facing SQL/XML mapping
/// functions so dynamic masking policies still apply to returned XML data).
pub(crate) fn execute_bound_with_masking(cx: &mut ExecContext, stmt: &BoundStatement, plan: Option<&pgarbor_plan::Plan>, types: &[TypeId], values: &[Datum]) -> Result<SpiResult> {
    use BoundStatement as S;
    if !matches!(stmt, S::Set(_) | S::SetRole { .. } | S::SetSessionAuthorization { .. } | S::Show(_) | S::Reset(_) | S::Transaction(_)) { cx.stmt.snapshot_unused = false; }
    if let Some(prepared) = crate::execute_prepared::resolve(cx, stmt)? {
        let plan = prepared.plan(cx)?;
        return prepared.run(cx, plan.as_ref());
    }
    if let Some(r) = spi_session::session_statement(cx, stmt)? { return Ok(r); }
    let saved_params = std::mem::replace(&mut cx.se.params, values.to_vec());
    let saved_types = std::mem::replace(&mut cx.se.param_types, types.to_vec());
    // The calling statement's WITH CHECK OPTIONs do not cover what this one writes.
    let (outer_wco, outer_written) = (std::mem::take(&mut cx.stmt.wco), std::mem::take(&mut cx.stmt.written));
    let out = execute(stmt, plan, cx);
    cx.stmt.wco = outer_wco; cx.stmt.written = outer_written;
    cx.se.params = saved_params; cx.se.param_types = saved_types;
    Ok(match out? {
        ExecResult::Empty => SpiResult::default(),
        ExecResult::Command { tag } => SpiResult { processed: affected(&tag), tag, ..SpiResult::default() },
        ExecResult::Rows { desc, rows, tag } => {
            let processed = if tag.starts_with("SELECT") || tag.is_empty() { rows.len() as u64 } else { affected(&tag) };
            SpiResult { columns: desc, rows, tag, processed, returns_rows: true }
        }
    })
}

/// Run one statement of a procedure or DO block. Once that has ended a transaction it cannot start again as a whole
/// when another session has changed the catalog, so this statement does, undone first.
pub(crate) fn run_current<T>(cx: &mut ExecContext, run: &mut dyn FnMut(&mut ExecContext) -> Result<T>) -> Result<T> {
    loop {
        if !cx.stmt.ended_transaction {
            return run(cx);
        }
        match crate::restart::attempt(cx, |_| true, &mut *run)? {
            (_, true) => {
                cx.txn.check_interrupts()?;
                crate::concurrent_index::refresh(cx)?;
            }
            (result, false) => return result,
        }
    }
}

/// The trailing row count of a command tag (`INSERT 0 3` -> 3), 0 when there is none.
pub fn affected(tag: &str) -> u64 {
    tag.rsplit(' ').next().and_then(|n| n.parse().ok()).unwrap_or(0)
}

/// Parse, bind, plan and execute one statement text with explicit `$n` parameters (no variables).
pub fn run_text(cx: &mut ExecContext, text: &str, types: &[TypeId], values: &[Datum]) -> Result<Vec<SpiResult>> {
    let stmts = parse(text)?;
    let mut out = Vec::with_capacity(stmts.len());
    for raw in &stmts {
        let bound = bind(cx, raw, types, None)?;
        let ptypes = merged_types(types, &bound.param_types);
        let plan = plan(cx, &bound.statement, &ptypes)?;
        out.push(execute_bound(cx, &bound.statement, plan.as_ref(), &ptypes, values)?);
    }
    Ok(out)
}

/// Run the single query a function takes as text, returning column types and rows.
pub fn query_rows(cx: &mut ExecContext, text: &str) -> Result<(Vec<Oid>, Vec<Vec<Datum>>)> {
    let mut cursor = open_query(cx, text)?;
    let rows = cursor.fetch(cx, None)?;
    Ok((cursor.types(), rows))
}

/// The single query a function takes as text, run only as far as its rows are fetched.
pub struct QueryCursor(crate::runtime::PlanStream);

impl QueryCursor {
    /// Result column types.
    pub fn types(&self) -> Vec<Oid> {
        self.0.desc.iter().map(|c| c.type_id.oid).collect()
    }

    /// Result column types with their modifiers.
    pub fn column_types(&self) -> Vec<TypeId> {
        self.0.desc.iter().map(|c| c.type_id).collect()
    }

    /// The next `max_rows` rows (`None` = all); empty once the query is finished.
    pub fn fetch(&mut self, cx: &mut ExecContext, max_rows: Option<usize>) -> Result<Vec<Vec<Datum>>> {
        // The query takes no parameters and sees unmasked data, whatever the calling statement has.
        let (saved_params, saved_types) = (std::mem::take(&mut cx.se.params), std::mem::take(&mut cx.se.param_types));
        let rows = without_masking(cx, |cx| self.0.fetch(cx, max_rows));
        cx.se.params = saved_params; cx.se.param_types = saved_types;
        rows
    }
}

pub fn open_query(cx: &mut ExecContext, text: &str) -> Result<QueryCursor> {
    let stmts = parse(text)?;
    let [raw] = stmts.as_slice() else {
        return Err(PgError::new(SqlState(*b"42P11"), "cannot open multi-query plan as cursor"));
    };
    let bound = bind(cx, raw, &[], None)?;
    let BoundStatement::Query(query) = &bound.statement else {
        return Err(PgError::new(SqlState(*b"42P11"), "cannot open non-SELECT query as cursor"));
    };
    if let Some(command) = pgarbor_plan::cte::read_only_violation(query) {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED,
            format!("{command} is not allowed in a non-volatile function"))
            .with_context_line(format!("SQL statement \"{text}\"")));
    }
    let types = merged_types(&[], &bound.param_types);
    for notice in bound.notices {
        cx.notice(notice);
    }
    let plan = plan(cx, &bound.statement, &types)?
        .ok_or_else(|| PgError::internal("query without a plan"))?;
    Ok(QueryCursor(crate::build::open_plan(&plan, cx)?))
}

/// Declared types extended by the binder's final parameter types.
pub fn merged_types(declared: &[TypeId], bound: &[TypeId]) -> Vec<TypeId> {
    let mut out: Vec<TypeId> = bound.to_vec();
    for (i, t) in declared.iter().enumerate() {
        if i < out.len() {
            if out[i].oid == 0 {
                out[i] = *t;
            }
        } else {
            out.push(*t);
        }
    }
    out
}

/// Give every `$n` of `stmt` up to `len` a value. EXPLAIN is left with those it was handed: only GENERIC_PLAN
/// has parameters without a value, and a NULL in their place would be planned as that constant.
pub fn pad_params(stmt: &BoundStatement, values: &mut Vec<Datum>, len: usize) {
    if values.len() < len && !matches!(stmt, BoundStatement::Explain(_)) {
        values.resize(len, Datum::Null);
    }
}

/// Transaction-control statements are not executed here; `None` for anything else.
pub fn is_transaction_control(stmt: &BoundStatement) -> bool {
    matches!(stmt, BoundStatement::Transaction(_))
}

#[path = "spi_session.rs"]
mod spi_session;
pub use spi_session::{refresh_search_path, set_setting};
pub(crate) use spi_session::{reset_setting, restore_setting, restricted_operation, switch_role};

#[cfg(test)]
#[path = "spi_tests.rs"]
mod tests;
