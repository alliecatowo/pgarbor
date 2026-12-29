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
use pgarbor_catalog::model::{FuncVolatility, IndexMethod};
use std::collections::HashSet;
use std::io::{BufReader, Read, Seek, Write};

use pgarbor_catalog::snapshot::{CatalogSnapshot, ClassRef};
use pgarbor_catalog::search_path::SearchPath;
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
use pgarbor_types::{tuple, Datum, TypeId};
use tempfile::SpooledTempFile;

use crate::carried;
use crate::build::open_plan;
use crate::analyze::sizes::BuiltIndex;
use crate::context::ExecContext;
use crate::ddl_table;
use crate::dml_insert;
use crate::result::ExecResult;
use crate::rowstore;
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::{self, TableDesc};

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

/// Run `f` with search_path `pg_catalog, pg_temp` (PG `RestrictSearchPath`), as PG does for
/// maintenance operations and index builds. `security_restricted` also marks the statement as a
/// security-restricted operation (PG `SECURITY_RESTRICTED_OPERATION`, used by materialized view
/// maintenance, index builds, VACUUM and ANALYZE). Stored expression text keeps binding with the caller's env (`SessionEnv::stored_env`).
pub(crate) fn with_restricted_search_path<T>(
    cx: &mut ExecContext,
    owner: Oid,
    security_restricted: bool,
    f: impl FnOnce(&mut ExecContext) -> Result<T>,
) -> Result<T> {
    const RESTRICTED: &str = "pg_catalog, pg_temp";
    let caller = cx.se.env.clone();
    let path = SearchPath::parse(RESTRICTED)?;
    let mut restricted = CatalogEnv::new(caller.snapshot().clone(), &path, owner)?;
    if let Some(temp) = caller.path().temp_namespace {
        restricted = restricted.with_temp_namespace(temp, &path)?;
    }
    let restricted = restricted
        .with_session(caller.session_user(), caller.database())
        .with_row_security(caller.row_security())
        .with_replica_role(caller.replica_role())
        .with_io_config(caller.io_config().clone())
        .with_check_function_bodies(caller.check_function_bodies())
        .with_icu_validation_level(caller.icu_validation_level())
        .with_committed(caller.committed().cloned())
        .with_printer(std::sync::Arc::new(pgarbor_sql::printer::SqlPrinter))
        .with_record_shapes(caller.shared_record_shapes());
    // Embedded test sessions have no GUC store; they keep only the env below.
    cx.se.guc.push_nest()?;
    if cx.se.guc.get("search_path").is_some()
        && let Err(e) = cx.se.guc.set("search_path", RESTRICTED, true) {
            let _ = cx.se.guc.pop_nest();
            return Err(e);
        }
    // Nothing fallible may come between the change above and the guard that undoes it.
    let outer_stored = cx.se.stored_env.clone();
    cx.se.stored_env.get_or_insert_with(|| caller.clone());
    cx.se.env = restricted;
    cx.stmt.tables.borrow_mut().clear();
    let now_restricted = security_restricted || cx.stmt.security_restricted;
    let outer_restricted = std::mem::replace(&mut cx.stmt.security_restricted, now_restricted);
    let guard = RestrictedPath { cx, caller, outer_stored, outer_restricted };
    f(&mut *guard.cx)
}

/// Puts the caller's search_path back when dropped: on success, error and unwind alike.
struct RestrictedPath<'g, 'c> {
    cx: &'g mut ExecContext<'c>,
    caller: CatalogEnv,
    outer_stored: Option<CatalogEnv>,
    outer_restricted: bool,
}

impl Drop for RestrictedPath<'_, '_> {
    fn drop(&mut self) {
        self.cx.se.env = self.caller.with_snapshot(self.cx.se.env.snapshot().clone());
        self.cx.se.stored_env = self.outer_stored.take();
        self.cx.stmt.security_restricted = self.outer_restricted;
        self.cx.stmt.tables.borrow_mut().clear();
        // Closing a level this code opened cannot fail; an error must not replace the one of `f`.
        let _ = self.cx.se.guc.pop_nest();
    }
}

/// Run `plan` in batches and insert every output row into `td` (through `dml_insert::insert_row`, so
/// constraints, indexes and foreign keys are all applied). Returns the number of rows inserted.
fn insert_query_rows(
    cx: &mut ExecContext,
    plan: &Plan,
    td: &TableDesc,
    distinct: Option<HashSet<Vec<u8>>>,
) -> Result<(u64, Option<Vec<NodeActual>>)> {
    let mut stream = open_plan(plan, &mut *cx)?;
    let inserted = insert_batches(cx, td, distinct, &carried::slots(&plan.root.out), |cx| stream.fetch(cx, Some(FETCH_BATCH)))?;
    Ok((inserted, stream.actuals()))
}

fn calls_volatile_function(cx: &ExecContext, plan: &Plan) -> bool {
    let snapshot = cx.se.env.snapshot();
    plan.deps.functions.iter().any(|f| snapshot.function(*f).is_some_and(|f| f.volatility == FuncVolatility::Volatile))
}

/// Acquire `AccessShare` locks on every user relation (and its live indexes) referenced by `plan`
/// before creating the CTAS target table, keeping tables before indexes to match the global lock order.
fn lock_ctas_query_relations(cx: &mut ExecContext, plan: &Plan) -> Result<()> {
    let snap = cx.se.env.snapshot().clone();
    let mut table_oids: Vec<Oid> = plan
        .deps
        .relations
        .iter()
        .chain(&plan.partitioned)
        .copied()
        .filter(|&oid| oid >= pgarbor_common::FIRST_NORMAL_OID && snap.relation(oid).is_some())
        .collect();
    table_oids.sort_unstable();
    table_oids.dedup();
    for oid in &table_oids {
        crate::rel_locks::lock_relation(cx, *oid, pgarbor_core::locks::LockMode::AccessShare)?;
    }
    let mut index_oids: Vec<Oid> = table_oids
        .iter()
        .flat_map(|&oid| snap.indexes_of(oid))
        .filter(|i| i.state != pgarbor_catalog::model::IndexState::Dead)
        .map(|i| i.oid)
        .collect();
    index_oids.sort_unstable();
    index_oids.dedup();
    for oid in index_oids {
        crate::rel_locks::lock_relation(cx, oid, pgarbor_core::locks::LockMode::AccessShare)?;
    }
    Ok(())
}

/// Fetch a batch from `stream`, masking with `mask_desc` (from `bound.query` origin columns) when
/// present so CTAS masks source columns even though `Plan::output` omits origin metadata.
fn fetch_for_ctas(
    cx: &mut ExecContext,
    stream: &mut crate::runtime::PlanStream,
    max_rows: Option<usize>,
    mask_desc: Option<&[pgarbor_plan::plan::ColumnDesc]>,
) -> Result<Vec<Vec<Datum>>> {
    let Some(desc) = mask_desc else {
        return stream.fetch(cx, max_rows);
    };
    let Some(mask) = cx.masking().cloned() else {
        return stream.fetch(cx, max_rows);
    };
    let mut rows = stream.fetch(cx, max_rows)?;
    crate::execute::apply_result_masking(&mask, desc, &mut rows, cx)?;
    Ok(rows)
}

/// [`insert_query_rows`] into a relation this command has just made. The query keeps reading the catalog
/// `before` it. A command run by one of its volatile functions sees the relation and the rows so far, so then
/// each row is inserted before the next one is computed (PG: the `DestIntoRel` receiver).
fn insert_beside_nested(
    cx: &mut ExecContext,
    plan: &Plan,
    td: &TableDesc,
    before: &CatalogSnapshot,
    mask_desc: Option<&[pgarbor_plan::plan::ColumnDesc]>,
) -> Result<(u64, Option<Vec<NodeActual>>)> {
    let after = cx.se.env.snapshot().clone();
    let behind = cx.stmt.catalog_behind;
    let beside = calls_volatile_function(cx, plan).then(|| {
        cx.stmt.catalog_behind = true;
        cx.stmt.followed_catalog = Some(after.clone());
        crate::in_use::InUse::new(cx.se.services.session_key(), vec![td.oid])
    });
    let batch = if beside.is_some() { 1 } else { FETCH_BATCH };
    cx.se.env = cx.se.env.with_snapshot(before.clone());
    let result = open_plan(plan, &mut *cx).and_then(|mut stream| {
        let inserted = insert_batches(cx, td, None, &carried::slots(&plan.root.out), |cx| {
            cx.se.env = cx.se.env.with_snapshot(before.clone());
            let rows = fetch_for_ctas(cx, &mut stream, Some(batch), mask_desc);
            cx.se.env = cx.se.env.with_snapshot(after.clone());
            rows
        })?;
        Ok((inserted, stream.actuals()))
    });
    cx.se.env = cx.se.env.with_snapshot(after);
    cx.stmt.catalog_behind = behind;
    result
}

/// Every output row of `plan`, spooled.
fn spool_query_rows(
    cx: &mut ExecContext,
    plan: &Plan,
    mask_desc: Option<&[pgarbor_plan::plan::ColumnDesc]>,
) -> Result<RowSpool> {
    let mut stream = open_plan(plan, &mut *cx)?;
    let mut spool = RowSpool::new(SPOOL_MEMORY);
    loop {
        let batch = fetch_for_ctas(&mut *cx, &mut stream, Some(FETCH_BATCH), mask_desc)?;
        if batch.is_empty() {
            spool.rewind()?;
            return Ok(spool);
        }
        cx.check_interrupts()?;
        for row in &batch {
            spool.push(row)?;
        }
    }
}

/// Rows written once and then read back in order, in memory up to a limit and in an unnamed temporary
/// file past it. A record is a `u32` length and the row's storage encoding.
pub(crate) struct RowSpool {
    file: BufReader<SpooledTempFile>,
    unread: u64,
}

impl RowSpool {
    pub(crate) fn new(memory: usize) -> Self {
        RowSpool { file: BufReader::new(SpooledTempFile::new(memory)), unread: 0 }
    }

    pub(crate) fn push(&mut self, row: &[Datum]) -> Result<()> {
        let bytes = tuple::encode_row(row)?;
        let len = u32::try_from(bytes.len()).map_err(|_| PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "row is too big"))?;
        let file = self.file.get_mut();
        file.write_all(&len.to_le_bytes()).and_then(|()| file.write_all(&bytes)).map_err(spool_error)?;
        self.unread += 1;
        Ok(())
    }

    /// End writing: reading starts at the first row.
    pub(crate) fn rewind(&mut self) -> Result<()> {
        self.file.rewind().map_err(spool_error)
    }

    /// The next `max` rows at most; empty after the last one.
    pub(crate) fn next_batch(&mut self, max: usize) -> Result<Vec<Vec<Datum>>> {
        let mut rows = Vec::new();
        let mut bytes = Vec::new();
        while self.unread > 0 && rows.len() < max {
            let mut len = [0; 4];
            self.file.read_exact(&mut len).map_err(spool_error)?;
            bytes.resize(u32::from_le_bytes(len) as usize, 0);
            self.file.read_exact(&mut bytes).map_err(spool_error)?;
            rows.push(tuple::decode_row(&bytes)?);
            self.unread -= 1;
        }
        Ok(rows)
    }
}

fn spool_error(e: std::io::Error) -> PgError {
    PgError::io("could not use temporary file", &e)
}

/// Insert the rows `fetch` returns, batch by batch, until it returns an empty one.
fn insert_batches(
    cx: &mut ExecContext,
    td: &TableDesc,
    mut distinct: Option<HashSet<Vec<u8>>>,
    carried: &[(usize, i16)],
    mut fetch: impl FnMut(&mut ExecContext) -> Result<Vec<Vec<Datum>>>,
) -> Result<u64> {
    let dropped = live_mask(td);
    let mut rt = Runtime::default();
    let mut inserted: u64 = 0;
    // With a duplicate check, every row is checked before any reaches an index, as PG does.
    let mut staged = Vec::new();
    loop {
        let batch = fetch(&mut *cx)?;
        if batch.is_empty() {
            break;
        }
        for row in batch {
            // The stored encoding tells apart values that are equal but differ in image, as PG's `*=` does.
            if let Some(seen) = distinct.as_mut().filter(|_| !row.iter().any(Datum::is_null))
                && !seen.insert(pgarbor_types::tuple::encode_row(&row)?) {
                    // Only the error shows the row, in its output form.
                    let types: Vec<TypeId> = td.cols.iter().filter(|c| !c.dropped).map(|c| c.ty).collect();
                    let text = pgarbor_types::record::output_record(&cx.se.io_ctx(), &types, &row)?;
                    return Err(PgError::new(
                        SqlState::CARDINALITY_VIOLATION,
                        format!("new data for materialized view \"{}\" contains duplicate rows without any null columns", td.name),
                    )
                    .with_detail(format!("Row: {text}")));
                }
            if distinct.is_some() {
                staged.push(row);
                continue;
            }
            insert_output_row(cx, &mut rt, td, &dropped, carried, inserted, row)?;
            inserted += 1;
        }
    }
    for row in staged {
        insert_output_row(cx, &mut rt, td, &dropped, carried, inserted, row)?;
        inserted += 1;
    }
    Ok(inserted)
}

fn insert_output_row(
    cx: &mut ExecContext,
    rt: &mut Runtime,
    td: &TableDesc,
    dropped: &[bool],
    carried: &[(usize, i16)],
    inserted: u64,
    mut row: Vec<Datum>,
) -> Result<()> {
    if inserted.is_multiple_of(INTERRUPT_EVERY) {
        cx.check_interrupts()?;
    }
    // The columns that tell a method follow those of the table.
    rt.carried.clear();
    for &(slot, attnum) in carried {
        let value = usize::try_from(attnum).ok().and_then(|a| a.checked_sub(1)).and_then(|i| row.get(i));
        if let Some(method) = row.get(slot) {
            crate::carried::note(&mut rt.carried, td, attnum, value, method);
        }
    }
    if let Some(&(first, _)) = carried.first() {
        row.truncate(first);
    }
    let full = expand_row(dropped, &td.name, row)?;
    let mut ex = Executor::new(rt, cx);
    dml_insert::insert_row(&mut ex, td, full)?;
    Ok(())
}

/// `dropped[i]` for every stored column slot of `td` (attnum order).
fn live_mask(td: &TableDesc) -> Vec<bool> {
    td.cols.iter().map(|c| c.dropped).collect()
}

/// Map a query output row (one value per live column, in order) onto the stored image of
/// `dropped.len()` slots: dropped slots are NULL. A width mismatch is an internal error.
fn expand_row(dropped: &[bool], table: &str, row: Vec<Datum>) -> Result<Vec<Datum>> {
    let live = dropped.iter().filter(|d| !**d).count();
    if live != row.len() {
        return Err(PgError::internal(format!(
            "query produced {} columns for relation \"{table}\" which has {live} live columns",
            row.len()
        )));
    }
    if live == dropped.len() {
        return Ok(row);
    }
    let mut out: Vec<Datum> = Vec::with_capacity(dropped.len());
    let mut values = row.into_iter();
    for is_dropped in dropped {
        if *is_dropped {
            out.push(Datum::Null);
        } else {
            out.push(values.next().unwrap_or(Datum::Null));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int(v: i32) -> Datum {
        Datum::Int4(v)
    }

    #[test]
    fn row_spool_returns_rows_in_order_from_memory_and_from_disk() {
        for memory in [1 << 20, 16] {
            let mut spool = RowSpool::new(memory);
            let rows: Vec<Vec<Datum>> = (0..5).map(|i| vec![int(i), Datum::Null]).collect();
            for row in &rows {
                spool.push(row).unwrap();
            }
            assert_eq!(spool.file.get_ref().is_rolled(), memory == 16);
            spool.rewind().unwrap();
            assert_eq!(spool.next_batch(3).unwrap(), rows[..3]);
            assert_eq!(spool.next_batch(3).unwrap(), rows[3..]);
            assert!(spool.next_batch(3).unwrap().is_empty());
        }
    }

    #[test]
    fn row_spool_stays_in_memory_without_a_filesystem() {
        let mut spool = RowSpool::new(spool_memory(false));
        let row = vec![Datum::Text("x".repeat(1 << 20).into())];
        let count = spool_memory(true) / (1 << 20) + 1;
        for _ in 0..count {
            spool.push(&row).unwrap();
        }
        assert!(!spool.file.get_ref().is_rolled());
        spool.rewind().unwrap();
        assert_eq!(spool.next_batch(count + 1).unwrap().len(), count);
    }

    #[test]
    fn expand_row_without_dropped_slots_is_identity() {
        let out = expand_row(&[false, false], "t", vec![int(1), int(2)]).unwrap();
        assert_eq!(out, vec![int(1), int(2)]);
    }

    #[test]
    fn expand_row_fills_dropped_slots_with_null() {
        let out = expand_row(&[false, true, false], "t", vec![int(1), int(2)]).unwrap();
        assert_eq!(out.len(), 3);
        assert_eq!(out[0], int(1));
        assert!(out[1].is_null());
        assert_eq!(out[2], int(2));
    }

    #[test]
    fn expand_row_width_mismatch_is_internal_error() {
        let err = expand_row(&[false, false], "t", vec![int(1)]).unwrap_err();
        assert_eq!(err.sqlstate.code(), "XX000");
    }

    /// Bind, plan (when the statement has one) and execute one SQL statement on `cx`.
    fn run_sql(cx: &mut ExecContext, sql: &str) -> Result<ExecResult> {
        let raw = pgarbor_sql::parse_one(sql)?;
        let bound = {
            let bctx = BindContext {
                env: &cx.se.env,
                session: BindSession { database: "postgres".to_string() },
                io_config: cx.se.io.clone(),
                statement_timestamp: cx.se.txn_ts,
                declared_params: Vec::new(),
                transform_null_equals: false,
            };
            pgarbor_sql::bind(&raw, &bctx)?
        };
        let plan = {
            let pctx = PlanContext {
                env: &cx.se.env,
                param_types: bound.param_types.clone(),
                param_values: None,
                options: PlanOptions::default(),
                rows_written: None,
                notices: Default::default(),
                functions: FunctionInlining::new(|| Ok(crate::spi::bind_context(cx, &cx.se.env, &[], false).into())),
            };
            // Utility statements have no plan; `execute` takes `None` for them.
            pgarbor_plan::plan(&bound.statement, &pctx).ok()
        };
        crate::execute::execute(&bound.statement, plan.as_ref(), cx)
    }

    /// Run `f` over a fresh bootstrapped catalog in an in-memory transaction.
    fn with_session<T>(f: impl FnOnce(&mut ExecContext) -> Result<T>) -> Result<T> {
        let guc = crate::context::NoGuc;
        let services = crate::context::NoServices;
        let rng = std::cell::Cell::new(12345u128);
        let (kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let mut txn = crate::memtxn::MemTxn::new();
        txn.kv = kv;
        let se = crate::context::SessionEnv::new(env, pgarbor_types::IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        f(&mut cx)
    }

    #[test]
    fn ctas_creates_table_and_reports_row_count() -> Result<()> {
        with_session(|cx| {
            let tag = run_sql(cx, "CREATE TABLE t_ctas AS SELECT 1 AS a UNION ALL SELECT 2")?.tag().to_string();
            assert_eq!(tag, "SELECT 2");
            assert_eq!(run_sql(cx, "SELECT a FROM t_ctas")?.row_count(), 2);
            Ok(())
        })
    }

    #[test]
    fn ctas_with_no_data_creates_empty_table() -> Result<()> {
        with_session(|cx| {
            let tag = run_sql(cx, "CREATE TABLE t_nodata AS SELECT 1 AS a WITH NO DATA")?.tag().to_string();
            assert_eq!(tag, "CREATE TABLE AS");
            assert_eq!(run_sql(cx, "SELECT a FROM t_nodata")?.row_count(), 0);
            Ok(())
        })
    }

    #[test]
    fn ctas_if_not_exists_skip_does_not_run_query() -> Result<()> {
        with_session(|cx| {
            run_sql(cx, "CREATE TABLE t_skip AS SELECT 1 AS a")?;
            let tag = run_sql(cx, "CREATE TABLE IF NOT EXISTS t_skip AS SELECT 1 AS a UNION ALL SELECT 2")?
                .tag()
                .to_string();
            assert_eq!(tag, "CREATE TABLE AS");
            assert_eq!(run_sql(cx, "SELECT a FROM t_skip")?.row_count(), 1);
            Ok(())
        })
    }

    #[test]
    fn refresh_matview_replaces_rows() -> Result<()> {
        with_session(|cx| {
            run_sql(cx, "CREATE TABLE t_base AS SELECT 1 AS a")?;
            run_sql(cx, "CREATE MATERIALIZED VIEW mv_t AS SELECT a FROM t_base")?;
            run_sql(cx, "INSERT INTO t_base VALUES (2)")?;
            assert_eq!(run_sql(cx, "SELECT a FROM mv_t")?.row_count(), 1);
            let tag = run_sql(cx, "REFRESH MATERIALIZED VIEW mv_t")?.tag().to_string();
            assert_eq!(tag, "REFRESH MATERIALIZED VIEW");
            assert_eq!(run_sql(cx, "SELECT a FROM mv_t")?.row_count(), 2);
            Ok(())
        })
    }

    #[test]
    fn concurrent_refresh_checks_all_rows_for_duplicates_before_indexing() -> Result<()> {
        with_session(|cx| {
            run_sql(cx, "CREATE TABLE t_base (id int, v int)")?;
            run_sql(cx, "CREATE MATERIALIZED VIEW mv_t AS SELECT id, v FROM t_base")?;
            run_sql(cx, "CREATE UNIQUE INDEX ON mv_t (id)")?;
            run_sql(cx, "INSERT INTO t_base VALUES (1, 1), (1, 2), (1, 1)")?;
            let err = run_sql(cx, "REFRESH MATERIALIZED VIEW CONCURRENTLY mv_t").err().expect("duplicate rows");
            assert_eq!(err.sqlstate, SqlState::CARDINALITY_VIOLATION);
            Ok(())
        })
    }

    #[test]
    fn matview_stays_unmasked_while_ctas_stays_masked() -> Result<()> {
        use pgarbor_catalog::masking::{MaskPolicy, MaskRegistry, MaskRule};
        use std::rc::Rc;

        with_session(|cx| {
            run_sql(cx, "CREATE TABLE pii (id int, email text)")?;
            run_sql(cx, "INSERT INTO pii VALUES (1, 'alice@example.com')")?;
            let mut reg = MaskRegistry::new();
            reg.register(
                MaskPolicy::new("public", "pii", "email", MaskRule::Redact)
                    .with_exempt_role("auditor"),
            );
            cx.stmt.masking = Some(Rc::new(crate::context::MaskConfig {
                registry: reg.clone(),
                role: "analyst".into(),
                branch: "main".into(),
                salt: b"salt".to_vec(),
            }));

            // C-P0-1: Masked role is refused (42501) on CREATE MATERIALIZED VIEW over a masked relation.
            let err = run_sql(cx, "CREATE MATERIALIZED VIEW mv_pii AS SELECT id, email FROM pii")
                .err()
                .expect("masked role must be denied CREATE MATERIALIZED VIEW");
            assert_eq!(err.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);

            // Exempt role succeeds and stores unmasked rows.
            cx.stmt.masking = Some(Rc::new(crate::context::MaskConfig {
                registry: reg.clone(),
                role: "auditor".into(),
                branch: "main".into(),
                salt: b"salt".to_vec(),
            }));
            run_sql(cx, "CREATE MATERIALIZED VIEW mv_pii AS SELECT id, email FROM pii")?;
            run_sql(cx, "INSERT INTO pii VALUES (2, 'bob@example.com')")?;
            run_sql(cx, "REFRESH MATERIALIZED VIEW mv_pii")?;

            // C-P0-1: Masked role is refused (42501) on REFRESH MATERIALIZED VIEW over a masked relation.
            cx.stmt.masking = Some(Rc::new(crate::context::MaskConfig {
                registry: reg,
                role: "analyst".into(),
                branch: "main".into(),
                salt: b"salt".to_vec(),
            }));
            let err = run_sql(cx, "REFRESH MATERIALIZED VIEW mv_pii")
                .err()
                .expect("masked role must be denied REFRESH MATERIALIZED VIEW");
            assert_eq!(err.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);

            // CTAS remains masked for the issuing session.
            run_sql(cx, "CREATE TABLE ctas_pii AS SELECT id, email FROM pii")?;

            // Clear masking to inspect the underlying stored rows of both relations.
            cx.stmt.masking = None;
            let ExecResult::Rows { rows: mv_rows, .. } = run_sql(cx, "SELECT id, email FROM mv_pii ORDER BY id")? else {
                panic!("expected rows");
            };
            assert_eq!(
                mv_rows,
                vec![
                    vec![Datum::Int4(1), Datum::Text("alice@example.com".into())],
                    vec![Datum::Int4(2), Datum::Text("bob@example.com".into())],
                ]
            );
            let ExecResult::Rows { rows: ctas_rows, .. } = run_sql(cx, "SELECT id, email FROM ctas_pii ORDER BY id")? else {
                panic!("expected rows");
            };
            assert_eq!(
                ctas_rows,
                vec![
                    vec![Datum::Int4(1), Datum::Text("[REDACTED]".into())],
                    vec![Datum::Int4(2), Datum::Text("[REDACTED]".into())],
                ]
            );
            Ok(())
        })
    }

    #[test]
    fn ctas_with_table_to_xml_stays_masked() -> Result<()> {
        use pgarbor_catalog::masking::{MaskPolicy, MaskRegistry, MaskRule};
        use std::rc::Rc;

        with_session(|cx| {
            run_sql(cx, "CREATE TABLE pii_xml (id int, email text)")?;
            run_sql(cx, "INSERT INTO pii_xml VALUES (1, 'alice@example.com')")?;
            let mut reg = MaskRegistry::new();
            reg.register(MaskPolicy::new("public", "pii_xml", "email", MaskRule::Redact));
            cx.stmt.masking = Some(Rc::new(crate::context::MaskConfig {
                registry: reg,
                role: "analyst".into(),
                branch: "main".into(),
                salt: b"salt".to_vec(),
            }));

            run_sql(
                cx,
                "CREATE TABLE ctas_xml AS SELECT table_to_xml('pii_xml'::regclass, false, false, '')::text AS doc",
            )?;

            cx.stmt.masking = None;
            let ExecResult::Rows { rows, .. } = run_sql(cx, "SELECT doc FROM ctas_xml")? else {
                panic!("expected rows");
            };
            let Datum::Text(xml) = &rows[0][0] else {
                panic!("expected text xml, got {:?}", rows[0][0]);
            };
            assert!(xml.contains("[REDACTED]"), "expected redacted xml, got: {xml}");
            assert!(!xml.contains("alice@example.com"), "xml leaked plaintext PII: {xml}");
            Ok(())
        })
    }

    #[test]
    fn matview_with_table_to_xml_stays_masked() -> Result<()> {
        use pgarbor_catalog::masking::{MaskPolicy, MaskRegistry, MaskRule};
        use std::rc::Rc;

        with_session(|cx| {
            run_sql(cx, "CREATE TABLE pii_mv_xml (id int, email text)")?;
            run_sql(cx, "INSERT INTO pii_mv_xml VALUES (1, 'alice@example.com')")?;
            let mut reg = MaskRegistry::new();
            reg.register(MaskPolicy::new("public", "pii_mv_xml", "email", MaskRule::Redact));
            let analyst = Rc::new(crate::context::MaskConfig {
                registry: reg,
                role: "analyst".into(),
                branch: "main".into(),
                salt: b"salt".to_vec(),
            });
            cx.stmt.masking = Some(Rc::clone(&analyst));

            // Static regclass arg puts the masked table in depends_on, failing closed (42501).
            let err = run_sql(
                cx,
                "CREATE MATERIALIZED VIEW mv_xml_static AS SELECT table_to_xml('pii_mv_xml'::regclass, false, false, '')::text AS doc",
            )
            .err()
            .expect("static regclass table_to_xml over masked table must be denied");
            assert_eq!(err.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);

            // Runtime table_to_xml/query_to_xml bypass depends_on and must stay masked (C-P0-1b).
            // Schema-qualify because REFRESH MATERIALIZED VIEW runs under restricted search_path.
            run_sql(
                cx,
                "CREATE MATERIALIZED VIEW mv_xml AS SELECT query_to_xml('SELECT email FROM public.pii_mv_xml ORDER BY id', false, false, '')::text AS doc",
            )?;
            run_sql(
                cx,
                "CREATE MATERIALIZED VIEW mv_xml_dyn AS SELECT table_to_xml(('public.pii_mv_xml'::text)::regclass, false, false, '')::text AS doc",
            )?;

            cx.stmt.masking = None;
            for mv in ["mv_xml", "mv_xml_dyn"] {
                let ExecResult::Rows { rows, .. } = run_sql(cx, &format!("SELECT doc FROM {mv}"))? else {
                    panic!("expected rows");
                };
                let Datum::Text(xml) = &rows[0][0] else {
                    panic!("expected text xml, got {:?}", rows[0][0]);
                };
                assert!(xml.contains("[REDACTED]"), "CREATE MV {mv} xml not redacted: {xml}");
                assert!(!xml.contains("alice@example.com"), "CREATE MV {mv} leaked plaintext PII: {xml}");
            }

            run_sql(cx, "INSERT INTO pii_mv_xml VALUES (2, 'bob@example.com')")?;
            cx.stmt.masking = Some(analyst);
            run_sql(cx, "REFRESH MATERIALIZED VIEW mv_xml")?;
            run_sql(cx, "REFRESH MATERIALIZED VIEW mv_xml_dyn")?;

            cx.stmt.masking = None;
            for mv in ["mv_xml", "mv_xml_dyn"] {
                let ExecResult::Rows { rows, .. } = run_sql(cx, &format!("SELECT doc FROM {mv}"))? else {
                    panic!("expected rows");
                };
                let Datum::Text(xml) = &rows[0][0] else {
                    panic!("expected text xml, got {:?}", rows[0][0]);
                };
                assert!(xml.contains("[REDACTED]"), "REFRESH MV {mv} xml not redacted: {xml}");
                assert!(!xml.contains("alice@example.com"), "REFRESH MV {mv} leaked alice: {xml}");
                assert!(!xml.contains("bob@example.com"), "REFRESH MV {mv} leaked bob: {xml}");
            }
            Ok(())
        })
    }

    #[test]
    fn matview_with_no_data_over_masked_view_denied() -> Result<()> {
        use pgarbor_catalog::masking::{MaskPolicy, MaskRegistry, MaskRule};
        use std::rc::Rc;

        with_session(|cx| {
            run_sql(cx, "CREATE TABLE pii_base (id int, email text)")?;
            run_sql(cx, "CREATE VIEW v_pii AS SELECT id, email FROM pii_base")?;
            run_sql(cx, "CREATE VIEW v_pii_2 AS SELECT id, email FROM v_pii")?;
            let mut reg = MaskRegistry::new();
            reg.register(MaskPolicy::new("public", "pii_base", "email", MaskRule::Redact));
            cx.stmt.masking = Some(Rc::new(crate::context::MaskConfig {
                registry: reg,
                role: "analyst".into(),
                branch: "main".into(),
                salt: b"salt".to_vec(),
            }));

            let err1 = run_sql(cx, "CREATE MATERIALIZED VIEW mv_v AS SELECT * FROM v_pii WITH NO DATA")
                .err()
                .expect("WITH NO DATA over masked view must be denied");
            assert_eq!(err1.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);

            let err2 = run_sql(cx, "CREATE MATERIALIZED VIEW mv_v2 AS SELECT * FROM v_pii_2 WITH NO DATA")
                .err()
                .expect("WITH NO DATA over nested masked view must be denied");
            assert_eq!(err2.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);
            Ok(())
        })
    }

    #[test]
    fn default_table_to_xml_stays_masked() -> Result<()> {
        use pgarbor_catalog::masking::{MaskPolicy, MaskRegistry, MaskRule};
        use std::rc::Rc;

        with_session(|cx| {
            run_sql(cx, "CREATE TABLE pii_def (id int, email text)")?;
            run_sql(cx, "INSERT INTO pii_def VALUES (1, 'alice@example.com')")?;
            run_sql(
                cx,
                "CREATE TABLE sink_def (id int, doc text DEFAULT table_to_xml('pii_def'::regclass, false, false, '')::text)",
            )?;
            let mut reg = MaskRegistry::new();
            reg.register(MaskPolicy::new("public", "pii_def", "email", MaskRule::Redact));
            cx.stmt.masking = Some(Rc::new(crate::context::MaskConfig {
                registry: reg,
                role: "analyst".into(),
                branch: "main".into(),
                salt: b"salt".to_vec(),
            }));

            run_sql(cx, "INSERT INTO sink_def (id) VALUES (1)")?;

            cx.stmt.masking = None;
            let ExecResult::Rows { rows, .. } = run_sql(cx, "SELECT doc FROM sink_def")? else {
                panic!("expected rows");
            };
            let Datum::Text(xml) = &rows[0][0] else {
                panic!("expected text xml, got {:?}", rows[0][0]);
            };
            assert!(xml.contains("[REDACTED]"), "DEFAULT xml not redacted: {xml}");
            assert!(!xml.contains("alice@example.com"), "DEFAULT xml leaked plaintext PII: {xml}");
            Ok(())
        })
    }
}
