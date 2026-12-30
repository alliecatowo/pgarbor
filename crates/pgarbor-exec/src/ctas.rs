//! `CREATE TABLE AS`, `SELECT INTO`, `CREATE MATERIALIZED VIEW` population and `REFRESH MATERIALIZED
//! VIEW` (lease EXE-38). PG: `commands/createas.c`, `commands/matview.c`.
//!
//! ## `exec_create_table_as(cx, bound, plan)` (`BoundCreateTableAs`, plan of kind `Populate`)
//! 1. `ddl_table::exec_create_table(&bound.table)` creates the (empty) table from the query's column
//!    list (the CreateTableSpec was built by the binder). `IF NOT EXISTS` skip: if the table existed
//!    return tag `CREATE TABLE AS` WITHOUT running the query (PG notice `relation "t" already exists,
//!    skipping`).
//! 2. If `bound.with_data`: `open_plan(plan)`, fetch all rows (streaming in batches of 1000) and insert
//!    each with `dml_insert::insert_row` (full constraint/index pipeline; the table has none besides
//!    NOT NULL implied by nothing), counting rows. Plan output columns map 1:1 to the table's columns
//!    (attnum order).
//! 3. Tag `SELECT n` when the query ran (PG tags CTAS as `SELECT n`); `WITH NO DATA` keeps the
//!    `CREATE TABLE AS` tag because the query never starts. `AS EXECUTE ... WITH NO DATA` does start
//!    the prepared query (privileges are checked) and fetches nothing from it: tag `SELECT 0`.
//!    `SELECT ... INTO t` arrives as the same node.
//!
//! ## `populate_matview(cx, relation)` / `exec_refresh_matview_data`
//! Re-run the materialized view's stored query: the view row's `ViewDef::query` text is bound to a
//! `BoundQuery` with the owner's env, resolving names by the definition's recorded dependencies and
//! never by the caller's search_path (`pgarbor_catalog::stored_names`), then planned
//! (`pgarbor_plan::plan` with `PlanOptions::default()`) and run with search_path restricted to
//! `pg_catalog, pg_temp` (PG `RestrictSearchPath`). The matview's existing rows and index entries
//! are deleted as of the latest commit (`rowstore::delete_relation_data` for the relation and each
//! index, so rows committed while a refresh waited for its lock go too), the plan's rows are
//! inserted (`dml_insert::insert_row`), and the catalog `populated` flag is already set by
//! `refresh_matview`. Unique index violations surface as 23505.
use std::collections::HashSet;

use pgarbor_catalog::model::IndexMethod;
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_catalog::CatalogEnv;
use pgarbor_catalog::RelKind;
use pgarbor_core::later::StorageChange;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_plan::context::{PlanContext, PlanOptions};
use pgarbor_plan::explain_fmt::NodeActual;
use pgarbor_plan::inline::FunctionInlining;
use pgarbor_plan::plan::Plan;
use pgarbor_sql::ir::{BoundCreateTableAs, BoundCreateView};
use pgarbor_sql::{BindContext, BindSession};
use pgarbor_types::{Datum, TypeId};

use crate::carried;
use crate::build::open_plan;
use crate::analyze::sizes::BuiltIndex;
use crate::context::ExecContext;
use crate::ddl_table;
use crate::result::ExecResult;
use crate::rowstore;
use crate::runtime::{Executor, Runtime};
use crate::tabledesc;

#[path = "ctas_spool.rs"]
mod ctas_spool;
pub(crate) use self::ctas_spool::{with_restricted_search_path, RowSpool};
#[cfg(test)]
use self::ctas_spool::expand_row;
use self::ctas_spool::{
    calls_volatile_function, insert_batches, insert_beside_nested, insert_query_rows,
    lock_ctas_query_relations, spool_query_rows,
};
#[cfg(test)]
#[path = "ctas_tests.rs"]
mod tests;

/// Rows fetched from the query per batch (module docs).
const FETCH_BATCH: usize = 1000;

/// Encoded bytes a [`RowSpool`] keeps in memory (PG's default `work_mem`).
const SPOOL_MEMORY: usize =
    spool_memory(!cfg!(all(target_family = "wasm", target_os = "unknown")));

/// A target with no filesystem has nowhere to spill to, so there the rows all stay in memory.
const fn spool_memory(has_filesystem: bool) -> usize {
    if has_filesystem { 4 * 1024 * 1024 } else { usize::MAX }
}

/// Interrupt poll interval in inserted rows (`ExecTxn::check_interrupts` contract: at least once per
/// 1024 rows in every long loop).
const INTERRUPT_EVERY: u64 = 1024;

/// `CREATE TABLE AS` / `SELECT INTO` (module docs). Tag `SELECT n` when the query ran, or
/// `CREATE TABLE AS` for a plain query `WITH NO DATA` (it never starts; oracle-verified). The `IF NOT EXISTS` skip returns tag `CREATE TABLE AS` and never runs the query
/// (module docs; `BoundCreateTableAs` does not say whether the statement was `SELECT INTO`, so the
/// skip tag is always the CTAS one).
pub fn exec_create_table_as(cx: &mut ExecContext, bound: &BoundCreateTableAs, plan: Option<&Plan>) -> Result<ExecResult> {
    // The session replaces the placeholder query with the prepared statement's before execution; a
    // statement run by a DO block or a function still has the placeholder.
    if bound.execute.is_some() {
        return create_table_as_execute(cx, bound);
    }
    crate::temp::check_temp_creation(cx, bound.table.persistence)?;
    let spec = &bound.table;
    if (bound.with_data || bound.from_execute) && plan.is_none() {
        return Err(PgError::internal("CREATE TABLE AS requires a plan"));
    }
    let existed = cx.se.env.snapshot().class_in_namespace(spec.namespace, &spec.name).is_some();
    // PG creates the table, which checks CREATE on its schema (an error without a position), before the query
    // runs. An existing name was refused or skipped by the binder, so only a free name gets the check.
    if !existed {
        cx.se.env.check_schema_create(spec.namespace)?;
    }
    // The query cannot see the table it creates (PG runs it on the snapshot taken before the command's own
    // catalog changes), so its rows are spooled first. Commands run by a volatile function do see the table and
    // the rows inserted so far; a query that calls one runs beside the inserts (`insert_beside_nested`).
    let before = cx.se.env.snapshot().clone();
    let beside = plan.is_some_and(|p| calls_volatile_function(cx, p));
    let ctas_mask_desc = cx
        .masking()
        .is_some()
        .then(|| pgarbor_plan::planner::output_columns(&bound.query));
    let spooled = if let Some(p) = plan.filter(|_| bound.with_data && !existed && !beside) {
        // Lock the source relations before creating the target table (preserving the DDL lock order),
        // then create the target table before spooling query rows so concurrent unrelated DDL cannot
        // repeatedly force a full restart of an expensive query (PG `intorel_startup`).
        lock_ctas_query_relations(&mut *cx, p)?;
        ddl_table::exec_create_table(&mut *cx, spec)?;
        let after = cx.se.env.snapshot().clone();
        cx.se.env = cx.se.env.with_snapshot(before.clone());
        let spool = spool_query_rows(&mut *cx, p, ctas_mask_desc.as_deref());
        cx.se.env = cx.se.env.with_snapshot(after);
        Some(spool?)
    } else {
        // Creates the table, or (IF NOT EXISTS and already present) skips it and queues the NOTICE. Any
        // other existing relation fails here with 42P07.
        ddl_table::exec_create_table(&mut *cx, spec)?;
        None
    };
    if existed {
        return Ok(ExecResult::command("CREATE TABLE AS"));
    }
    // PG 18 tags `WITH NO DATA` as the utility itself, unless the query is a prepared statement's.
    let plan = match plan {
        Some(p) if bound.with_data => p,
        Some(p) if bound.from_execute => {
            open_plan(p, cx)?;
            return Ok(ExecResult::command("SELECT 0"));
        }
        _ => return Ok(ExecResult::command("CREATE TABLE AS")),
    };
    let oid = match cx.se.env.snapshot().class_in_namespace(spec.namespace, &spec.name) {
        Some(ClassRef::Relation(oid)) => oid,
        _ => return Err(PgError::internal(format!("table \"{}\" was not created", spec.name))),
    };
    let td = tabledesc::table_desc(&*cx, oid)?;
    let n = match spooled {
        Some(mut spool) => insert_batches(&mut *cx, &td, None, &carried::slots(&plan.root.out), |_| spool.next_batch(FETCH_BATCH))?,
        None => insert_beside_nested(&mut *cx, plan, &td, &before, ctas_mask_desc.as_deref())?.0,
    };
    if n > 0 && !td.schema.starts_with("pg_temp_") && cx.txn.stats().is_some() {
        let pages = crate::heap_space::relation_pages(&mut *cx, oid)?;
        if pages > 0
            && let Some(stats) = cx.txn.stats() {
                stats.server().record_io(
                    cx.se.services.backend_pid(),
                    pgarbor_common::serverstats::IoContext::BulkWrite,
                    pgarbor_common::serverstats::ContextIo {
                        extends: pages,
                        extend_bytes: pages.saturating_mul(8192),
                        ..pgarbor_common::serverstats::ContextIo::default()
                    },
                );
            }
    }
    Ok(ExecResult::command(format!("SELECT {n}")))
}

/// Bind `CREATE TABLE AS EXECUTE` inside a function without planning it (callers plan once).
pub(crate) fn bind_create_table_as_execute(
    cx: &mut ExecContext,
    bound: &BoundCreateTableAs,
) -> Result<(BoundCreateTableAs, Vec<Datum>, Vec<TypeId>)> {
    let mut ctas = bound.clone();
    let Some(execute) = ctas.execute.take() else {
        return Err(PgError::internal("CREATE TABLE AS EXECUTE without EXECUTE"));
    };
    let (exe, aliases) = *execute;
    let Some(prepared) = cx.se.services.prepared_statement(&exe.name) else {
        return Err(PgError::new(SqlState::INVALID_SQL_STATEMENT_NAME, format!("prepared statement \"{}\" does not exist", exe.name)));
    };
    let not_select = || PgError::new(SqlState::WRONG_OBJECT_TYPE, "prepared statement is not a SELECT");
    let raw = prepared.statement.ok_or_else(not_select)?;
    let args = {
        let bctx = crate::spi::bind_context(cx, &cx.se.env, &[], crate::spi::transform_null_equals(cx));
        pgarbor_sql::binder::utility::coerce_execute_args_at(&bctx, &pgarbor_sql::SourceMap::new(""), &exe.name, exe.args, &prepared.param_types, &exe.arg_positions)?
    };
    let values = args.iter().map(|arg| crate::eval::eval_standalone(cx, arg, &[])).collect::<Result<Vec<Datum>>>()?;
    let analysed = crate::spi::bind(cx, &raw, &prepared.param_types, None)?;
    let types = crate::spi::merged_types(&prepared.param_types, &analysed.param_types);
    for notice in analysed.notices {
        cx.notice(notice);
    }
    // A statement prepared by SQL `PREPARE` keeps that whole command as its source.
    let inner = match analysed.statement {
        pgarbor_sql::ir::BoundStatement::Prepare(prepare) => *prepare.statement,
        other => other,
    };
    let pgarbor_sql::ir::BoundStatement::Query(query) = inner else {
        return Err(not_select());
    };
    let bctx = crate::spi::bind_context(cx, &cx.se.env, &[], crate::spi::transform_null_equals(cx));
    ctas.table.columns = pgarbor_sql::binder::ddl_table::ctas_columns_in(&bctx, &query, &aliases)?;
    ctas.query = query;
    ctas.from_execute = true;
    Ok((ctas, values, types))
}

/// Swap `cx.se.params`/`param_types` for `f`, restoring unconditionally even on panic.
pub(crate) fn with_params<R>(cx: &mut ExecContext, values: Vec<Datum>, types: Vec<TypeId>, f: impl FnOnce(&mut ExecContext) -> R) -> R {
    let (sv, st) = (std::mem::replace(&mut cx.se.params, values), std::mem::replace(&mut cx.se.param_types, types));
    let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(cx)));
    (cx.se.params, cx.se.param_types) = (sv, st);
    match out { Ok(r) => r, Err(p) => std::panic::resume_unwind(p) }
}

fn create_table_as_execute(cx: &mut ExecContext, bound: &BoundCreateTableAs) -> Result<ExecResult> {
    let (ctas, values, types) = bind_create_table_as_execute(cx, bound)?;
    let stmt = pgarbor_sql::ir::BoundStatement::CreateTableAs(Box::new(ctas));
    let plan = crate::spi::plan(cx, &stmt, &types)?.ok_or_else(|| PgError::internal("CREATE TABLE AS EXECUTE produced no plan"))?;
    let pgarbor_sql::ir::BoundStatement::CreateTableAs(ctas) = stmt else { return Err(PgError::internal("CREATE TABLE AS changed its kind")) };
    with_params(cx, values, types, |cx| exec_create_table_as(cx, &ctas, Some(&plan)))
}

/// `EXPLAIN ANALYZE` of `CREATE TABLE AS` (PG: `ExplainOneUtility` hands the query to `ExplainOnePlan`
/// with the INTO clause, so the table is created and filled while the plan runs; `WITH NO DATA` creates
/// it and starts the plan without fetching, so every node reads `(never executed)`). The
/// caller has set `collect_stats`. Returns `None` when `IF NOT EXISTS` skipped the table (PG prints no
/// plan for it), else the actuals of the query plan.
pub fn analyze_create_table_as(
    cx: &mut ExecContext,
    bound: &BoundCreateTableAs,
    plan: &Plan,
) -> Result<Option<Vec<NodeActual>>> {
    if bound.execute.is_some() {
        return Err(PgError::internal("unresolved CREATE TABLE AS EXECUTE"));
    }
    let spec = &bound.table;
    let existed = cx.se.env.snapshot().class_in_namespace(spec.namespace, &spec.name).is_some();
    let before = cx.se.env.snapshot().clone();
    ddl_table::exec_create_table(&mut *cx, spec)?;
    if existed {
        return Ok(None);
    }
    let oid = match cx.se.env.snapshot().class_in_namespace(spec.namespace, &spec.name) {
        Some(ClassRef::Relation(oid)) => oid,
        _ => return Err(PgError::internal(format!("table \"{}\" was not created", spec.name))),
    };
    let actuals = if bound.with_data {
        let td = tabledesc::table_desc(&*cx, oid)?;
        let mask_desc = cx
            .masking()
            .is_some()
            .then(|| pgarbor_plan::planner::output_columns(&bound.query));
        insert_beside_nested(&mut *cx, plan, &td, &before, mask_desc.as_deref())?.1
    } else {
        open_plan(plan, cx)?.actuals()
    };
    actuals
        .map(Some)
        .ok_or_else(|| PgError::internal("EXPLAIN ANALYZE: operator statistics were not collected for the plan"))
}

/// Fail closed (`42501`) if `mask` has any non-`Keep` policy active for `(role, branch)` on any
/// relation OID in `oids`.
pub(crate) fn check_matview_masking_oids(
    cx: &ExecContext,
    mask: Option<&crate::context::MaskConfig>,
    oids: impl IntoIterator<Item = Oid>,
) -> Result<()> {
    let Some(mask) = mask else { return Ok(()) };
    if mask.registry.policies().is_empty() {
        return Ok(());
    }
    let snap = cx.se.env.snapshot();
    let mut visited = HashSet::new();
    let mut stack: Vec<Oid> = oids.into_iter().collect();
    while let Some(oid) = stack.pop() {
        if !visited.insert(oid) {
            continue;
        }
        let Some(rel) = snap.relation(oid) else { continue };
        let schema = snap.namespace(rel.namespace).map(|n| n.name.as_str()).unwrap_or("public");
        if mask.registry.policies().iter().any(|p| {
            p.schema == schema
                && p.table == rel.name
                && p.should_mask(&mask.role, &mask.branch)
                && p.rule != pgarbor_catalog::masking::MaskRule::Keep
        }) {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!(
                    "permission denied: cannot create or refresh materialized view over masked relation \"{}.{}\"",
                    schema, rel.name
                ),
            ));
        }
        if let Some(view) = rel.view.as_ref() {
            for dep in &view.query.depends_on {
                if dep.class == pgarbor_catalog::model::ObjClass::Relation {
                    stack.push(dep.oid);
                }
            }
        }
    }
    Ok(())
}

/// `EXPLAIN ANALYZE CREATE MATERIALIZED VIEW`: create the view and fill it from the plan being explained,
/// or only start that plan `WITH NO DATA`. The caller has set `collect_stats` and found the name free.
pub fn analyze_create_matview(cx: &mut ExecContext, v: &BoundCreateView, plan: &Plan) -> Result<Vec<NodeActual>> {
    let caller_mask = cx.masking().cloned();
    check_matview_masking_oids(cx, caller_mask.as_ref(), plan.deps.relations.iter().chain(&plan.partitioned).copied())?;
    let spec = &v.spec;
    let before = cx.se.env.snapshot().clone();
    let (_, outcome) = crate::ddl_driver::run_ddl(cx, |ddl| ddl.create_view(spec))?;
    let mut relation = None;
    for follow_up in &outcome.follow_ups {
        match follow_up {
            pgarbor_catalog::FollowUp::PopulateMatView { relation: oid } => relation = Some(*oid),
            other => crate::ddl_followup::run_followups(cx, std::slice::from_ref(other), None, &[])?,
        }
    }
    let actuals = match relation {
        Some(oid) => {
            let td = tabledesc::table_desc(&*cx, oid)?;
            insert_beside_nested(&mut *cx, plan, &td, &before, None)?.1
        }
        None => open_plan(plan, cx)?.actuals(),
    };
    actuals.ok_or_else(|| PgError::internal("EXPLAIN ANALYZE: operator statistics were not collected for the plan"))
}

/// `REFRESH MATERIALIZED VIEW` data step and the population after `CREATE MATERIALIZED VIEW ... WITH
/// DATA` (module docs). Returns the number of rows stored.
pub fn populate_matview(cx: &mut ExecContext, relation: Oid) -> Result<u64> {
    populate(cx, relation, false).map(|(n, _)| n)
}

/// [`populate_matview`] for a plain `REFRESH`, which also returns what the index builds counted.
pub(crate) fn refresh_matview_data(cx: &mut ExecContext, relation: Oid) -> Result<Vec<BuiltIndex>> {
    populate(cx, relation, false).map(|(_, built)| built)
}

/// [`populate_matview`] for `REFRESH ... CONCURRENTLY`, which also refuses new data holding two equal
/// rows without null columns (PG `refresh_by_match_merge`).
/// Fold a partial-index predicate using three-valued logic so constant-TRUE predicates match PG 18.7
/// `is_usable_unique_index`, where `eval_const_expressions` drops constant TRUE to `NIL`.
pub(crate) fn has_usable_matview_index(cx: &mut ExecContext, relation: Oid) -> Result<bool> {
    let td = tabledesc::table_desc(&*cx, relation)?;
    Ok(td.indexes.iter().any(|i| {
        i.unique
            && !i.deferrable
            && i.valid
            && !i.keys.is_empty()
            && i.keys.iter().all(|k| matches!(k.column, Some(a) if a > 0))
            && i.predicate.as_ref().is_none_or(|p| fold_const_bool(cx, p) == Some(true))
    }))
}

fn fold_const_bool(cx: &mut ExecContext, expr: &pgarbor_sql::ir::BoundExpr) -> Option<bool> {
    use pgarbor_sql::ir::{BoolOp, ExprKind};
    match &expr.kind {
        ExprKind::Const(Datum::Bool(v)) => Some(*v),
        ExprKind::Const(Datum::Null) => None,
        ExprKind::Bool(b) => match b.op {
            BoolOp::And => {
                let mut all_true = true;
                for arg in &b.args {
                    match fold_const_bool(cx, arg) {
                        Some(false) => return Some(false),
                        Some(true) => {}
                        None => all_true = false,
                    }
                }
                all_true.then_some(true)
            }
            BoolOp::Or => {
                let mut all_false = true;
                for arg in &b.args {
                    match fold_const_bool(cx, arg) {
                        Some(true) => return Some(true),
                        Some(false) => {}
                        None => all_false = false,
                    }
                }
                all_false.then_some(false)
            }
            BoolOp::Not => b.args.first().and_then(|a| fold_const_bool(cx, a)).map(|v| !v),
        },
        _ if !crate::ddl_objects::varies(expr, false) => {
            match crate::eval::eval_standalone(cx, expr, &[]) {
                Ok(Datum::Bool(v)) => Some(v),
                _ => None,
            }
        }
        _ => None,
    }
}

pub(crate) fn populate_matview_concurrently(cx: &mut ExecContext, relation: Oid) -> Result<u64> {
    populate(cx, relation, true).map(|(n, _)| n)
}

fn populate(cx: &mut ExecContext, relation: Oid, concurrently: bool) -> Result<(u64, Vec<BuiltIndex>)> {
    let caller_mask = cx.masking().cloned();
    if let Some(mask) = caller_mask.as_ref() {
        let dep_oids: Vec<Oid> = cx
            .se
            .env
            .snapshot()
            .relation(relation)
            .and_then(|r| r.view.as_ref())
            .map(|v| {
                v.query
                    .depends_on
                    .iter()
                    .filter(|a| a.class == pgarbor_catalog::model::ObjClass::Relation)
                    .map(|a| a.oid)
                    .collect()
            })
            .unwrap_or_default();
        check_matview_masking_oids(cx, Some(mask), dep_oids)?;
    }
    populate_unmasked(cx, relation, concurrently, caller_mask.as_ref())
}

fn populate_unmasked(
    cx: &mut ExecContext,
    relation: Oid,
    concurrently: bool,
    caller_mask: Option<&crate::context::MaskConfig>,
) -> Result<(u64, Vec<BuiltIndex>)> {
    let query = {
        let snap = cx.se.env.snapshot();
        let rel = match snap.relation(relation) {
            Some(r) => r,
            None => {
                return Err(PgError::new(
                    SqlState::UNDEFINED_TABLE,
                    format!("relation with OID {relation} does not exist"),
                ))
            }
        };
        if !matches!(rel.kind, RelKind::MatView) {
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is not a materialized view", rel.name)));
        }
        let view = match rel.view.as_ref() {
            Some(v) => v,
            None => return Err(PgError::internal(format!("materialized view \"{}\" has no definition", rel.name))),
        };
        view.query.clone()
    };

    // Bind the stored definition as the owner (module docs). Binding comes before the old rows are
    // removed, so a definition that cannot be re-bound leaves them in place.
    let owner = match cx.se.env.snapshot().relation(relation) {
        Some(r) => r.owner,
        None => return Err(PgError::internal("materialized view vanished during refresh")),
    };
    // Index expressions of the matview bind under the caller's path, before it is restricted.
    let td = tabledesc::table_desc(&*cx, relation)?;
    let owner_env = CatalogEnv::with_resolved(cx.se.env.snapshot().clone(), cx.se.env.path().clone(), owner)
        .with_committed(cx.se.env.committed().cloned())
        .with_row_security(cx.se.env.row_security())
        .with_replica_role(cx.se.env.replica_role())
        .with_io_config(cx.se.env.io_config().clone())
        .for_stored_text(&query.sql, &query.depends_on);
    let raw = pgarbor_sql::parse_one(&query.sql)?;
    let bound = {
        let _casts = owner_env.enter_stored_casts(&query);
        let bctx = BindContext {
            env: &owner_env,
            session: BindSession { database: cx.se.services.database_name() },
            io_config: cx.se.io.clone(),
            statement_timestamp: cx.se.txn_ts,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        pgarbor_sql::bind(&raw, &bctx)?
    };
    for n in &bound.notices {
        cx.notice(n.clone());
    }
    with_restricted_search_path(cx, owner, true, |cx| {
        let plan = {
            let pctx = PlanContext {
                env: &cx.se.env,
                param_types: bound.param_types.clone(),
                param_values: None,
                options: PlanOptions::default(),
                rows_written: Some(Box::new(|table| cx.txn.rows_written(table))),
                notices: Default::default(),
                functions: FunctionInlining::new(|| Ok(crate::spi::bind_context(cx, &cx.se.env, &[], false).into())),
            };
            // A plain REFRESH keeps the methods of the values the view's query passes through.
            let carried = match &bound.statement {
                pgarbor_sql::ir::BoundStatement::Query(q) if !concurrently => {
                    let declared = cx.se.env.snapshot().relation(relation).map(|r| r.columns.clone()).unwrap_or_default();
                    let targets: Vec<(i16, Option<u8>)> =
                        (1..).zip(&declared).map(|(attnum, c)| (attnum, c.compression)).collect();
                    pgarbor_plan::carried_query(&cx.se.env, q, &targets)?
                        .map(|q| pgarbor_sql::ir::BoundStatement::Query(Box::new(q)))
                }
                _ => None,
            };
            let plan = pgarbor_plan::plan(carried.as_ref().unwrap_or(&bound.statement), &pctx)?;
            pctx.notices.take().into_iter().for_each(|n| cx.se.notice(n));
            plan
        };
        check_matview_masking_oids(cx, caller_mask, plan.deps.relations.iter().chain(&plan.partitioned).copied())?;

        // The query reads the pinned snapshot (see `exec_refresh_matview`); the old contents are
        // removed and the new rows written against the current one.
        // They are spooled, to disk past `SPOOL_MEMORY`, so that the refresh runs in bounded memory.
        // A user's function reads the old contents while the query runs, so then the rows are spooled too.
        let pinned_rows = if cx.txn.exchange_pinned_snapshot() {
            let rows = spool_query_rows(cx, &plan, None);
            cx.txn.exchange_pinned_snapshot();
            Some(rows?)
        } else if plan.deps.functions.iter().any(|f| cx.se.env.snapshot().function(*f).is_some()) {
            Some(spool_query_rows(cx, &plan, None)?)
        } else {
            None
        };

        // PG looks for the index to match rows by after the query has run, which may have dropped it.
        if concurrently {
            let now = tabledesc::table_desc(&*cx, relation)?;
            let mut usable = false;
            for i in &now.indexes {
                if i.unique
                    && !i.deferrable
                    && i.valid
                    && i.keys.iter().all(|k| k.column.is_some())
                    && i.predicate.as_ref().is_none_or(|p| fold_const_bool(cx, p) == Some(true))
                {
                    usable = true;
                    break;
                }
            }
            if !usable {
                let name = cx.se.env.snapshot().relation(relation).map(|r| r.name.clone()).unwrap_or_default();
                return Err(PgError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("could not find suitable unique index on materialized view \"{name}\""),
                ));
            }
        }

        // Remove the old contents: heap rows, then the entries of every index of the matview.
        {
            let mut rt = Runtime::default();
            let mut ex = Executor::new(&mut rt, &mut *cx);
            for relid in std::iter::once(relation).chain(td.indexes.iter().chain(&td.unfinished).map(|i| i.oid)) {
                if concurrently {
                    ex.txn().keep_frozen_contents(relid)?;
                }
                rowstore::delete_relation_data(&mut ex, relid)?;
                // CONCURRENTLY deletes and inserts rows of the view that is there.
                if !concurrently {
                    ex.txn().note_storage_change(relid, StorageChange::Frozen);
                }
            }
        }

        // The rows that were there are gone, as with a new heap (PG `pgstat_count_truncate`).
        let (_, subxact) = cx.txn.writer_id();
        if let Some(stats) = cx.txn.stats() {
            stats.truncated(subxact, relation);
        }

        let distinct = concurrently.then(HashSet::new);
        // A plain REFRESH builds the indexes after the rows are in, as PG's rebuild of the new heap
        // does, so duplicates are reported by the index build. CONCURRENTLY keeps them as it goes.
        let mut load = (*td).clone();
        if !concurrently {
            load.indexes.clear();
        }
        let (n, _) = match pinned_rows {
            Some(mut rows) => insert_batches(cx, &load, distinct, &carried::slots(&plan.root.out), |_| rows.next_batch(FETCH_BATCH)).map(|n| (n, None))?,
            None => insert_query_rows(cx, &plan, &load, distinct)?,
        };
        // BRIN summarizes ranges of finished rows even when the others were kept row by row.
        let mut built = Vec::new();
        for idx in td.indexes.iter().filter(|i| !concurrently || i.method == IndexMethod::Brin) {
            let mut rt = Runtime::default();
            built.push(crate::index_maint::build_index(&mut Executor::new(&mut rt, &mut *cx), &td, idx)?);
        }
        // The rows are matched by a unique index that is still there once the query has run, which may have dropped it.
        if concurrently
            && !has_usable_matview_index(cx, relation)? {
                let name = cx.se.env.snapshot().relation(relation).map_or_else(String::new, |r| r.name.clone());
                return Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("could not find suitable unique index on materialized view \"{name}\""),
                ));
            }
        Ok((n, built))
    })
}
