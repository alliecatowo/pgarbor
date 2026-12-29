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

use pgarbor_catalog::acl::RoleGraph;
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
use pgarbor_sql::ir::{TransactionStmt, BoundStatement, CopyTarget, SetValue};
use pgarbor_sql::{BindContext, BindOutput, BindSession, RawStatement};
use pgarbor_types::{Datum, TypeId};

use crate::context::{ExecContext, ParameterRights};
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
    if !matches!(stmt, S::Set(_) | S::SetRole { .. } | S::Show(_) | S::Transaction(_)) { cx.stmt.snapshot_unused = false; }
    without_masking(cx, |cx| execute_bound_with_masking(cx, stmt, plan, types, values))
}

/// Like [`execute_bound`], but preserves `cx.stmt.masking` (used by client-facing SQL/XML mapping
/// functions so dynamic masking policies still apply to returned XML data).
pub(crate) fn execute_bound_with_masking(cx: &mut ExecContext, stmt: &BoundStatement, plan: Option<&pgarbor_plan::Plan>, types: &[TypeId], values: &[Datum]) -> Result<SpiResult> {
    use BoundStatement as S;
    if !matches!(stmt, S::Set(_) | S::SetRole { .. } | S::Show(_) | S::Transaction(_)) { cx.stmt.snapshot_unused = false; }
    if let Some(prepared) = crate::execute_prepared::resolve(cx, stmt)? {
        let plan = prepared.plan(cx)?;
        return prepared.run(cx, plan.as_ref());
    }
    if let Some(r) = session_statement(cx, stmt)? { return Ok(r); }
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

/// A setting assigned from inside a statement (`set_config`, `SET` in a function, a function's `SET`
/// clause), with its new value. `role` needs the checks `SET ROLE` makes (PG `check_role`), so it
/// never goes to the setting store unchecked.
pub fn set_setting(cx: &mut ExecContext, name: &str, value: &str, local: bool) -> Result<String> {
    if name.eq_ignore_ascii_case("session_authorization") {
        reject_restricted_identity_change(cx, "session_authorization")?;
        return Err(PgError::unimplemented("EXE-06", "set_config('session_authorization') or SET inside a function"));
    }
    if name.eq_ignore_ascii_case("default_text_search_config") {
        let value = cx.se.env.ts_config_setting(value)?;
        cx.se.guc.set_resolved(name, &value, local)?;
        return Ok(value);
    }
    if name.eq_ignore_ascii_case("default_table_access_method") {
        cx.se.env.check_default_table_access_method(value)?;
    }
    if name.eq_ignore_ascii_case("temp_tablespaces") {
        cx.se.env.check_temp_tablespace_list(value)?;
    }
    if !name.eq_ignore_ascii_case("role") {
        let rights = ParameterRights::of(&cx.se.env)?;
        cx.se.guc.set_parameter_rights(rights);
        cx.se.env.snapshot().check_setting_object(name, value)?;
        let new_value = cx.se.guc.set(name, value, local)?;
        refresh_search_path(cx, name)?;
        return Ok(new_value);
    }
    reject_restricted_identity_change(cx, "role")?;
    let session_user = cx.se.env.session_user();
    let user = if value == "none" {
        session_user
    } else {
        let Some(role) = cx.se.env.snapshot().role_by_name(value) else {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("role \"{value}\" does not exist")));
        };
        let oid = role.oid;
        if !RoleGraph::build(cx.se.env.snapshot(), cx.se.env.database())?.can_set_role(session_user, oid)? {
            return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied to set role \"{value}\"")));
        }
        oid
    };
    switch_role(cx, value, user, local)?;
    Ok(value.to_string())
}

/// `RESET name` / `SET name TO DEFAULT` in a function.
pub(crate) fn reset_setting(cx: &mut ExecContext, name: &str, local: bool) -> Result<String> {
    if name.eq_ignore_ascii_case("role") {
        reset_role(cx, local)?;
    } else if name.eq_ignore_ascii_case("session_authorization") {
        reject_restricted_identity_change(cx, "session_authorization")?;
        return Err(PgError::unimplemented("EXE-06", "RESET SESSION AUTHORIZATION inside a function"));
    } else {
        let rights = ParameterRights::of(&cx.se.env)?;
        cx.se.guc.set_parameter_rights(rights);
        cx.se.guc.reset_to_default(name, local)?;
        refresh_search_path(cx, name)?;
    }
    Ok(cx.se.guc.get(name).unwrap_or_default())
}

/// Put back the value a function's `SET` clause replaced. The value was in force before, so the current user
/// needs no right to set it.
pub(crate) fn restore_setting(cx: &mut ExecContext, name: &str, value: &str) -> Result<()> {
    cx.se.guc.set_parameter_rights(ParameterRights { superuser: true, granted: Vec::new() });
    let restored = if name.eq_ignore_ascii_case("default_text_search_config") {
        cx.se.guc.set_resolved(name, value, true)
    } else {
        cx.se.guc.set(name, value, true).map(|_| ())
    };
    cx.se.guc.set_parameter_rights(ParameterRights::default());
    restored?;
    refresh_search_path(cx, name)
}

/// PG `set_config_option` for `role` and `session_authorization`: neither may change while the
/// current user is one a function or a maintenance command imposed.
fn reject_restricted_identity_change(cx: &ExecContext, name: &str) -> Result<()> {
    let context = if cx.stmt.security_restricted {
        "security-restricted operation"
    } else if cx.stmt.security_definer_depth > 0 {
        "security-definer function"
    } else {
        return Ok(());
    };
    Err(PgError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!("cannot set parameter \"{name}\" within {context}"),
    ))
}

/// PG `CheckRestrictedOperation`: a command that touches session state is refused in a security-restricted
/// operation (a maintenance command or a materialized view refresh run for another owner).
pub(crate) fn restricted_operation(cx: &ExecContext, command: &str) -> Result<()> {
    if cx.stmt.security_restricted {
        return Err(PgError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            format!("cannot execute {command} within security-restricted operation"),
        ));
    }
    Ok(())
}

/// `RESET ROLE`: back to the role of the login (a stored or startup `role` setting), which was authorized then.
fn reset_role(cx: &mut ExecContext, local: bool) -> Result<()> {
    reject_restricted_identity_change(cx, "role")?;
    let value = cx.se.guc.reset_value("role").unwrap_or_else(|| "none".to_string());
    // The login recorded the role's OID, which still names it after a rename.
    let user = cx.se.guc.connection_value("role_oid").and_then(|v| v.parse().ok()).unwrap_or(0);
    switch_role(cx, &value, user, local)
}

/// Act as `user`, with `value` as the `role` setting. The caller has authorized it.
pub(crate) fn switch_role(cx: &mut ExecContext, value: &str, user: Oid, local: bool) -> Result<()> {
    let session_user = cx.se.env.session_user();
    let user = if value == "none" { session_user } else { user };
    let is_superuser = RoleGraph::build(cx.se.env.snapshot(), cx.se.env.database())?.is_superuser(user);
    let role_oid = if value == "none" { 0 } else { user };
    cx.se.guc.set_role(value, role_oid, is_superuser, local)?;
    // The rest of this statement already runs as that user.
    let path = match cx.se.guc.get("search_path") {
        Some(p) => pgarbor_catalog::search_path::SearchPath::parse(&p)?,
        None => return Err(PgError::internal("session settings have no search_path")),
    };
    cx.se.env = cx.se.env.with_current_user(user, &path)?;
    sync_masking_role(cx);
    Ok(())
}

/// SET / RESET / SHOW run against the GUC table; other session statements are 0A000.
fn session_statement(cx: &mut ExecContext, stmt: &BoundStatement) -> Result<Option<SpiResult>> {
    use BoundStatement as S;
    if let BoundStatement::Maintenance { kind: pgarbor_sql::ir::MaintenanceKind::Reindex, targets, .. } = stmt {
        crate::utility::check_partitioned_reindex(cx.se.env.snapshot(), targets, |command| {
            Err(PgError::new(SqlState::ACTIVE_SQL_TRANSACTION, format!("{command} cannot be executed from a function")))
        })?;
    }
    match stmt {
        S::Set(s) => {
            let local = matches!(s.scope, pgarbor_sql::ir::SetScope::Local);
            match &s.value {
                SetValue::Values(v) => {
                    set_setting(cx, &s.name, &v.join(", "), local)?;
                }
                SetValue::Default => {
                    reset_setting(cx, &s.name, local)?;
                }
                SetValue::FromCurrent => {}
            }
            Ok(Some(SpiResult { tag: "SET".into(), ..SpiResult::default() }))
        }
        S::SetRole { role, local } => {
            set_setting(cx, "role", role.as_deref().unwrap_or("none"), *local)?;
            let tag = stmt.tag();
            Ok(Some(SpiResult { tag, ..SpiResult::default() }))
        }
        S::Show(Some(name)) => {
            let value = cx.se.guc.get(name).ok_or_else(|| {
                PgError::new(SqlState::UNDEFINED_OBJECT, format!("unrecognized configuration parameter \"{name}\""))
            })?;
            Ok(Some(SpiResult {
                columns: vec![ColumnDesc { name: name.clone(), type_id: TypeId::TEXT, table_oid: 0, column_attnum: 0 }],
                rows: vec![vec![Datum::Text(value)]],
                tag: "SHOW".into(),
                processed: 1,
                returns_rows: true,
            }))
        }
        // PostgreSQL parses this one as `SET`, so procedural code may run it.
        S::Transaction(TransactionStmt::SetTransaction(modes)) => {
            cx.txn.set_transaction_modes(modes, cx.stmt.snapshot_unused)?;
            Ok(Some(SpiResult { tag: "SET".into(), ..SpiResult::default() }))
        }
        S::Transaction(_) => Err(unsupported_transaction_command()),
        // PreventInTransactionBlock(isTopLevel = false): 25001 `X cannot be executed from a function`.
        S::Vacuum(v) if v.vacuum => {
            Err(PgError::new(SqlState::ACTIVE_SQL_TRANSACTION, "VACUUM cannot be executed from a function"))
        }
        S::CreateIndex(spec) if spec.concurrently => {
            Err(PgError::new(SqlState::ACTIVE_SQL_TRANSACTION, "CREATE INDEX CONCURRENTLY cannot be executed from a function"))
        }
        S::AlterTable(alter) if alter.commands.iter().any(|c| matches!(c,
            pgarbor_sql::ir::AlterTableCmd::DetachPartition { mode: pgarbor_sql::ir::DetachMode::Concurrently, .. })) =>
        {
            Err(PgError::new(SqlState::ACTIVE_SQL_TRANSACTION, "ALTER TABLE ... DETACH CONCURRENTLY cannot be executed from a function"))
        }
        S::Ext(ext) if crate::ddl_ext::subscription_outside_block(&cx.se.env, ext).is_some() => {
            let command = crate::ddl_ext::subscription_outside_block(&cx.se.env, ext).unwrap_or_default();
            Err(PgError::new(SqlState::ACTIVE_SQL_TRANSACTION, format!("{command} cannot be executed from a function")))
        }
        S::CreateDatabase(_) => Err(PgError::new(SqlState::ACTIVE_SQL_TRANSACTION, "CREATE DATABASE cannot be executed from a function")),
        S::DropDatabase { .. } => Err(PgError::new(SqlState::ACTIVE_SQL_TRANSACTION, "DROP DATABASE cannot be executed from a function")),
        S::CreateTablespace(_) => {
            Err(PgError::new(SqlState::ACTIVE_SQL_TRANSACTION, "CREATE TABLESPACE cannot be executed from a function"))
        }
        S::DropTablespace { .. } => {
            Err(PgError::new(SqlState::ACTIVE_SQL_TRANSACTION, "DROP TABLESPACE cannot be executed from a function"))
        }
        S::Maintenance { kind: pgarbor_sql::ir::MaintenanceKind::ReindexMultiple(command), .. } => Err(PgError::new(
            SqlState::ACTIVE_SQL_TRANSACTION,
            format!("{command} cannot be executed from a function"),
        )),
        S::Maintenance { kind: pgarbor_sql::ir::MaintenanceKind::ReindexConcurrently { .. }, .. } => {
            Err(PgError::new(SqlState::ACTIVE_SQL_TRANSACTION, "REINDEX CONCURRENTLY cannot be executed from a function"))
        }
        // Needs SessionServices/GucAccess mutation of `session_user` (PG 18 allows inside functions).
        S::SetSessionAuthorization { .. } => {
            reject_restricted_identity_change(cx, "session_authorization")?;
            Err(PgError::unimplemented("EXE-06", "SET SESSION AUTHORIZATION inside a function"))
        }
        S::Reset(Some(name)) => {
            reset_setting(cx, name, false)?;
            Ok(Some(SpiResult { tag: "RESET".into(), ..SpiResult::default() }))
        }
        // Dynamic shared-library loading is not supported inside SPI.
        S::Load(_) => Err(PgError::unimplemented("SQL-14", "LOAD inside a function")),
        // Needs SessionServices hooks for DISCARD / LISTEN / UNLISTEN (PG 18 allows them in utility.c).
        S::Discard(_) => {
            restricted_operation(cx, "DISCARD")?;
            Err(PgError::unimplemented("EXE-06", format!("{} inside a function", stmt.tag())))
        }
        S::Listen(_) => {
            restricted_operation(cx, "LISTEN")?;
            Err(PgError::unimplemented("EXE-06", format!("{} inside a function", stmt.tag())))
        }
        S::Unlisten(_) => {
            restricted_operation(cx, "UNLISTEN")?;
            Err(PgError::unimplemented("EXE-06", format!("{} inside a function", stmt.tag())))
        }
        // RESET ALL needs GucAccess::reset_all; SHOW ALL needs GucTable::show_all (unit-formatted
        // display values + live/auto_explain entries), not raw `GucAccess::settings()` rows.
        S::Reset(_)
        | S::Show(None) => Err(PgError::unimplemented("EXE-06", format!("{} inside a function", stmt.tag()))),
        S::Deallocate(name) => {
            restricted_operation(cx, "DEALLOCATE")?;
            cx.se.services.deallocate_statement(name.as_deref())?;
            Ok(Some(SpiResult { tag: stmt.tag(), ..SpiResult::default() }))
        }
        S::Prepare(p) => {
            restricted_operation(cx, "PREPARE")?;
            cx.se.services.prepare_statement((**p).clone())?;
            Ok(Some(SpiResult { tag: "PREPARE".into(), ..SpiResult::default() }))
        }
        S::Notify { channel, payload } => {
            cx.se.services.notify(channel, payload.as_deref().unwrap_or(""))?;
            Ok(Some(SpiResult { tag: "NOTIFY".into(), ..SpiResult::default() }))
        }
        _ => Ok(None),
    }
}

/// After `SET search_path` the environment's search path must follow (later statements of the
/// same routine resolve names with it).
pub fn refresh_search_path(cx: &mut ExecContext, name: &str) -> Result<()> {
    // Query rewrite reads `row_security`: a statement analyzed from here on follows the new value.
    if name.eq_ignore_ascii_case("row_security")
        && let Some(value) = cx.se.guc.get("row_security") {
            let on = !matches!(value.as_str(), "off");
            cx.se.env = cx.se.env.clone().with_row_security(on);
            cx.stmt.tables.borrow_mut().clear();
        }
    // `session_replication_role` decides which rules fire, so a statement analyzed from here on follows it.
    if name.eq_ignore_ascii_case("session_replication_role") {
        let on = cx.se.guc.get("session_replication_role").as_deref() == Some("replica");
        cx.se.env = cx.se.env.clone().with_replica_role(on);
        cx.stmt.tables.borrow_mut().clear();
        return Ok(());
    }
    if !name.eq_ignore_ascii_case("search_path") {
        return Ok(());
    }
    let Some(value) = cx.se.guc.get("search_path") else { return Ok(()) };
    let path = pgarbor_catalog::search_path::SearchPath::parse(&value)?;
    let mut env = pgarbor_catalog::CatalogEnv::new(cx.se.env.snapshot().clone(), &path, cx.se.env.current_user())?;
    if let Some(temp) = cx.se.env.path().temp_namespace {
        env = env.with_temp_namespace(temp, &path)?;
    }
    let env = env
        .with_session(cx.se.env.session_user(), cx.se.env.database())
        .with_row_security(cx.se.env.row_security())
        .with_replica_role(cx.se.env.replica_role())
        .with_committed(cx.se.env.committed().cloned())
        .with_printer(std::sync::Arc::new(pgarbor_sql::printer::SqlPrinter))
        .with_record_shapes(cx.se.env.shared_record_shapes());
    cx.se.env = env;
    cx.stmt.tables.borrow_mut().clear();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{GucAccess, MaskConfig, NoServices, SessionEnv};
    use crate::cursors::{self, Direction, Portal, Source};
    use crate::memtxn::MemTxn;
    use pgarbor_catalog::masking::{MaskPolicy, MaskRegistry, MaskRule};
    use pgarbor_catalog::session::SettingRow;
    use pgarbor_types::IoConfig;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    #[derive(Default)]
    struct RoleGuc {
        role: RefCell<String>,
        role_oid: Cell<Oid>,
    }

    impl GucAccess for RoleGuc {
        fn get(&self, name: &str) -> Option<String> {
            match name.to_ascii_lowercase().as_str() {
                "role" => Some(self.role.borrow().clone()),
                "role_oid" => Some(self.role_oid.get().to_string()),
                "search_path" => Some("\"$user\", public".to_string()),
                _ => None,
            }
        }
        fn set(&self, _name: &str, value: &str, _is_local: bool) -> Result<String> {
            Ok(value.to_string())
        }
        fn set_role(&self, name: &str, role_oid: Oid, _is_superuser: bool, _is_local: bool) -> Result<()> {
            *self.role.borrow_mut() = name.to_string();
            self.role_oid.set(role_oid);
            Ok(())
        }
        fn check_setting(&self, _name: &str, _value: &str) -> Result<()> { Ok(()) }
        fn check_reset(&self, _name: &str) -> Result<()> { Ok(()) }
        fn check_parameter_name(&self, _name: &str) -> Result<()> { Ok(()) }
        fn settings(&self) -> Result<Vec<SettingRow>> { Ok(Vec::new()) }
    }

    fn setup_mask_ctx<'a>(
        txn: &'a mut MemTxn,
        env: pgarbor_catalog::CatalogEnv,
        guc: &'a RoleGuc,
        services: &'a NoServices,
        rng: &'a Cell<u128>,
    ) -> ExecContext<'a> {
        let se = SessionEnv::new(env, IoConfig::default(), guc, services, rng, 0, 0);
        ExecContext::new(txn, se)
    }

    #[test]
    fn transaction_command_in_plpgsql_is_0a000_with_fixed_message() {
        let e = unsupported_transaction_command();
        assert_eq!(e.sqlstate.code(), "0A000");
        assert_eq!(e.message, "unsupported transaction command in PL/pgSQL");
    }

    #[test]
    fn sync_masking_role_tracks_set_role_inside_without_masking() -> Result<()> {
        let (kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let guc = RoleGuc { role: RefCell::new("none".into()), role_oid: Cell::new(0) };
        let services = NoServices;
        let rng = Cell::new(1u128);
        let mut txn = MemTxn::new();
        txn.kv = kv;
        let mut cx = setup_mask_ctx(&mut txn, env, &guc, &services, &rng);

        run_text(&mut cx, "CREATE ROLE auditor SUPERUSER; CREATE ROLE viewer SUPERUSER;", &[], &[])?;
        run_text(&mut cx, "CREATE TABLE pii_sync (id int, email text); INSERT INTO pii_sync VALUES (1, 'a@b.com');", &[], &[])?;
        let auditor_oid = cx.se.env.snapshot().role_by_name("auditor").expect("auditor").oid;
        let viewer_oid = cx.se.env.snapshot().role_by_name("viewer").expect("viewer").oid;

        let mut reg = MaskRegistry::new();
        reg.register(
            MaskPolicy::new("public", "pii_sync", "email", MaskRule::Redact)
                .with_exempt_role("auditor"),
        );

        // (a) auditor declares WITH HOLD -> SET ROLE viewer inside without_masking -> FETCH is masked.
        switch_role(&mut cx, "auditor", auditor_oid, false)?;
        cx.stmt.masking = Some(Rc::new(MaskConfig {
            registry: reg.clone(),
            role: "auditor".into(),
            branch: "main".into(),
            salt: b"s".to_vec(),
        }));
        let session = cx.se.services.session_key();
        let txn_id = cx.txn.txn_id();
        let stmts = parse("SELECT email FROM pii_sync")?;
        let bound = bind(&mut cx, &stmts[0], &[], None)?;
        let p = plan(&mut cx, &bound.statement, &[])?.expect("plan");
        let stream = crate::build::open_plan(&p, &mut cx)?;
        let name_a = "c_sync_a";
        cursors::end_loop(session, name_a);
        let mut portal = Portal::new(name_a, p.output.clone(), Source::query(stream, &cx), true, txn_id);
        portal.holdable = true;
        cursors::open(session, portal)?;
        cursors::hold_declared(&mut cx)?;

        // `without_masking` runs `switch_role` to viewer; restored `cx.stmt.masking.role` must become "viewer".
        without_masking(&mut cx, |cx| switch_role(cx, "viewer", viewer_oid, false))?;
        assert_eq!(cx.masking().map(|m| m.role.as_str()), Some("viewer"));
        let (rows, _) = cursors::fetch(&mut cx, name_a, Direction::Forward, 1, true)?;
        assert_eq!(rows, vec![vec![Datum::Text("[REDACTED]".into())]]);
        cursors::close(session, txn_id, name_a)?;

        // (b) auditor -> SET ROLE viewer inside without_masking -> pinned hold records masked_for = Some(("viewer", "main")).
        switch_role(&mut cx, "auditor", auditor_oid, false)?;
        assert_eq!(cx.masking().map(|m| m.role.as_str()), Some("auditor"));
        without_masking(&mut cx, |cx| switch_role(cx, "viewer", viewer_oid, false))?;
        assert_eq!(cx.masking().map(|m| m.role.as_str()), Some("viewer"));
        let stream_b = crate::build::open_plan(&p, &mut cx)?;
        let name_b = "c_sync_b";
        cursors::end_loop(session, name_b);
        let mut portal_b = Portal::new(name_b, p.output.clone(), Source::query(stream_b, &cx), true, txn_id);
        portal_b.pinned = true;
        cursors::open(session, portal_b)?;
        cursors::hold_pinned(&mut cx)?;
        assert!(cursors::is_kept_masked(session, txn_id, name_b)?);
        let (rows_b, _) = cursors::fetch(&mut cx, name_b, Direction::Forward, 1, true)?;
        assert_eq!(rows_b, vec![vec![Datum::Text("[REDACTED]".into())]]);
        cursors::end_loop(session, name_b);

        // (c) viewer -> SET ROLE auditor inside without_masking -> no false 42501 on newly materialized cursor.
        switch_role(&mut cx, "viewer", viewer_oid, false)?;
        assert_eq!(cx.masking().map(|m| m.role.as_str()), Some("viewer"));
        without_masking(&mut cx, |cx| switch_role(cx, "auditor", auditor_oid, false))?;
        assert_eq!(cx.masking().map(|m| m.role.as_str()), Some("auditor"));
        let stream_c = crate::build::open_plan(&p, &mut cx)?;
        let name_c = "c_sync_c";
        cursors::end_loop(session, name_c);
        let mut portal_c = Portal::new(name_c, p.output.clone(), Source::query(stream_c, &cx), true, txn_id);
        portal_c.holdable = true;
        cursors::open(session, portal_c)?;
        cursors::hold_declared(&mut cx)?;
        assert!(!cursors::is_kept_masked(session, txn_id, name_c)?);
        let (rows_c, _) = cursors::fetch(&mut cx, name_c, Direction::Forward, 1, true)?;
        assert_eq!(rows_c, vec![vec![Datum::Text("a@b.com".into())]]);
        cursors::close(session, txn_id, name_c)?;
        Ok(())
    }
}
