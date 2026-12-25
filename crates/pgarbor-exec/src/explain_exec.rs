//! `EXPLAIN [ANALYZE]` execution (lease EXE-40). PG: `commands/explain.c`. Plan rendering is
//! `pgarbor_plan::explain_plan` / `explain_fmt::render_analyze`.
//!
//! `exec_explain(cx, explain)`:
//! 1. The inner statement must be plannable (`BoundStatement::is_plannable`: SELECT, INSERT, UPDATE,
//!    DELETE, CREATE TABLE AS); `EXECUTE name` is resolved by the SESSION before calling (it substitutes
//!    the prepared statement); anything else -> 0A000 `EXPLAIN of this statement is not supported`.
//! 2. Plan it with `pgarbor_plan::plan(stmt, &PlanContext{env: &cx.se.env, param_types:
//!    cx.se.param_types.clone(), param_values: Some(cx.se.params.clone()) when params exist else
//!    None, options: PlanOptions{for_explain: true, verbose: opts.verbose, ..Default::default()},
//!    rows_written: the counters of the transaction, or the sizes a kept generic plan was made with})`.
//! 3. `analyze == false`: lines = `pgarbor_plan::explain_plan(&plan, &opts, &session)`.
//!    `analyze == true`: set `cx.se.options.collect_stats = true`, `open_plan`, run to completion
//!    discarding result rows (DML inside EXPLAIN ANALYZE REALLY modifies data; the session wraps it in
//!    the caller's transaction), take `PlanStream::actuals()` (pre-order per `build.rs` numbering: main
//!    tree, then sub-plans in id order, then CTEs), measure `execution_ms` for the run and
//!    what planning took for step 2, and render with `explain_fmt::render_analyze(&plan, &opts,
//!    &ActualStats{nodes, execution_ms})`. Restore `collect_stats = false` afterwards.
//! 4. Result: `ExecResult::Rows` with column `QUERY PLAN` (`ColumnDesc` name `QUERY PLAN`, text, no
//!    table); TEXT: one row per output line; YAML: ONE text row holding the whole document (lines joined
//!    with `\n`, PG `do_text_output_oneline`); JSON: ONE row whose value is
//!    `Datum::Json(lines.join("\n"))` with column type `json`; XML: one row, column type `xml`.
//!    Tag `EXPLAIN`.
use pgarbor_common::time::Instant;

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_plan::explain_fmt::{render_analyze, ActualStats, ExplainSession, NodeActual, PlanningUsage, Serialization, TriggerReport};
use pgarbor_plan::plan::{ColumnDesc, Plan};
use pgarbor_plan::inline::FunctionInlining;
use pgarbor_plan::{PlanContext, PlanOptions};
use pgarbor_sql::ir::{BoundExplain, BoundStatement, ExplainFormat, ExplainOptions, ExplainSerialize};
use pgarbor_types::{io, Datum, TypeId};

use crate::build::open_plan;
use crate::context::ExecContext;
use crate::ctas;
use crate::result::ExecResult;

/// Rows pulled per `PlanStream::fetch` call while running an `EXPLAIN ANALYZE` (the rows are discarded,
/// so batches only bound the memory used by the stream's buffers).
const ANALYZE_FETCH_BATCH: usize = 1024;

/// Name of the single result column (PG: `ExplainResultDesc`).
const QUERY_PLAN_COLUMN: &str = "QUERY PLAN";

/// Command tag of EXPLAIN (PG: `CreateCommandTag` for `T_ExplainStmt`).
const EXPLAIN_TAG: &str = "EXPLAIN";

/// Command tag of CREATE TABLE AS (the tag of the `Noop` an existing `IF NOT EXISTS` target binds to).
const CREATE_TABLE_AS_TAG: &str = "CREATE TABLE AS";

pub fn exec_explain(cx: &mut ExecContext, explain: &BoundExplain) -> Result<ExecResult> {
    // PG `ExplainQuery`: the option list is checked before anything is planned or run.
    if let Some(err) = &explain.option_error {
        return Err(err.clone());
    }
    let opts = &explain.options;
    let lines = match explain.statement.as_ref() {
        BoundStatement::Rewritten(rewritten) => {
            crate::rewritten::check_privileges(cx, rewritten)?;
            let mut documents = Vec::with_capacity(rewritten.queries.len());
            for query in &rewritten.queries {
                documents.push(explain_lines(cx, query, opts)?);
            }
            merge_documents(opts.format, documents)
        }
        // CREATE TABLE AS IF NOT EXISTS on a relation that exists creates nothing, so there is no plan to show:
        // PG notices the skip and returns no rows.
        BoundStatement::Noop { tag, notices } if tag == CREATE_TABLE_AS_TAG => {
            for n in notices {
                cx.notice(n.clone());
            }
            Vec::new()
        }
        stmt => explain_lines(cx, stmt, opts)?,
    };

    // Step 4: shape the result.
    let desc = vec![output_column(opts.format)];
    let rows = output_rows(opts.format, lines);
    Ok(ExecResult::Rows { desc, rows, tag: EXPLAIN_TAG.to_string() })
}

/// One document for the queries a statement was rewritten into by rules, from the document of each (PG
/// `standard_ExplainOneQuery` for every query between one `ExplainBeginOutput` and `ExplainEndOutput`).
fn merge_documents(format: ExplainFormat, documents: Vec<Vec<String>>) -> Vec<String> {
    let (open, close) = match format {
        ExplainFormat::Text if documents.is_empty() => return vec!["Query rewrites to nothing".to_string()],
        // A blank line separates the plans.
        ExplainFormat::Text => return documents.join(&String::new()),
        ExplainFormat::Yaml => return documents.concat(),
        ExplainFormat::Json => ("[", "]"),
        ExplainFormat::Xml => ("<explain xmlns=\"http://www.postgresql.org/2009/explain\">", "</explain>"),
    };
    let mut merged = vec![open.to_string()];
    for mut document in documents {
        document.retain(|line| line != open && line != close);
        if format == ExplainFormat::Json && merged.len() > 1 {
            if let Some(last) = merged.last_mut() {
                last.push(',');
            }
        }
        merged.append(&mut document);
    }
    merged.push(close.to_string());
    merged
}

/// Plan `stmt`, run it when ANALYZE asks for that, and render its plan.
fn explain_lines(cx: &mut ExecContext, stmt: &BoundStatement, opts: &ExplainOptions) -> Result<Vec<String>> {
    ensure_plannable(stmt)?;
    // PG (`CreateTableAsRelExists`) looks for the new relation before it plans the query.
    if explain_of_existing_relation(cx, stmt)? {
        return Ok(Vec::new());
    }
    // Step 2: plan the inner statement, timing the planner for EXPLAIN ANALYZE.
    let mut planner = crate::spi::plan_options(cx);
    if let Some(cursor) = opts.cursor {
        planner.cursor_fraction = crate::spi::cursor_fraction(cx)?;
        planner.cursor_scroll = cursor.scroll;
        // PG runs no cursor in parallel.
        planner.parallel.workers_per_gather = 0;
    }
    let before_plan = pgarbor_common::iocounts::current();
    let mut memory = None;
    let t_plan = Instant::now();
    let plan = {
        // What the start of the plan leaves out is not shown, and takes no names.
        let start_params = cx.stmt.generic_plan.is_some().then(|| cx.se.params.clone());
        let pctx = PlanContext {
            env: &cx.se.env,
            param_types: cx.se.param_types.clone(),
            param_values: if cx.se.params.is_empty() || cx.stmt.generic_plan.is_some() { None } else { Some(cx.se.params.clone()) },
            options: PlanOptions { for_explain: true, verbose: opts.verbose, start_params, ..planner.clone() },
            rows_written: Some(Box::new(|table| match &cx.stmt.generic_plan {
                Some(sizes) => sizes.of(table, || cx.txn.rows_written(table)),
                None => cx.txn.rows_written(table),
            })),
            notices: Default::default(),
            functions: FunctionInlining::new(|| {
                Ok(crate::spi::bind_context(cx, &cx.se.env, &[], crate::spi::transform_null_equals(cx)).into())
            }),
        };
        let plan = if opts.memory {
            let (plan, used) = pgarbor_common::memcount::measure(|| pgarbor_plan::plan(stmt, &pctx));
            memory = Some(used.ok_or_else(|| {
                PgError::unimplemented("SQL-14", "EXPLAIN option MEMORY in a program that does not count its allocations")
            })?);
            plan?
        } else {
            pgarbor_plan::plan(stmt, &pctx)?
        };
        pctx.notices.take().into_iter().for_each(|n| cx.se.notice(n));
        plan
    };
    let planning_ms = elapsed_ms(t_plan);
    let planning_buffers = pgarbor_common::iocounts::current().minus(before_plan);
    // What stable functions rule out when the plan starts is left out too, so that the plan shown is the one that
    // runs. A generic plan explained without values for its parameters keeps everything.
    let plan = match crate::part_prune::at_start(cx, &plan) {
        Ok(pruned) => match pruned {
            std::borrow::Cow::Owned(pruned) => pruned,
            std::borrow::Cow::Borrowed(_) => plan,
        },
        Err(_) if !opts.analyze && cx.se.params.is_empty() => plan,
        Err(error) => return Err(error),
    };

    // Step 3: render, running the plan first when ANALYZE was requested.
    let settings = if opts.settings { cx.se.guc.explain_settings()? } else { Vec::new() };
    // PostgreSQL computes one only while asked to (`auto` waits for a module), and `regress` hides it.
    let identified = opts.verbose && cx.se.guc.get("compute_query_id").as_deref() == Some("on");
    let session = ExplainSession {
        planner,
        settings,
        query_id: identified.then(|| pgarbor_sql::jumble::query_id(stmt)),
        planning: PlanningUsage { ms: planning_ms, buffers: planning_buffers, memory },
        io_timing: cx.se.guc.get_bool("track_io_timing"),
    };
    if opts.analyze {
        analyze_lines(cx, stmt, &plan, opts, &session)
    } else {
        cx.se.options.explain_only = true;
        let checked = check_privileges_only(cx, &plan).and_then(|()| crate::runtime::lock_plan_tables(cx, &plan));
        cx.se.options.explain_only = false;
        checked?;
        pgarbor_plan::explain_plan(&plan, opts, &session)
    }
}

/// The permission checks of executor startup, which PostgreSQL also runs for a plan it only explains:
/// view and relation privileges while the operators are built, then `EXECUTE` on every function the plan calls.
fn check_privileges_only(cx: &mut ExecContext, plan: &Plan) -> Result<()> {
    open_plan(plan, cx).map(drop)
}

/// Step 1: only statements that read or write relation data can be explained (PG: every statement
/// that is not plannable reaches `ExplainOneQuery`'s utility branch and fails there).
fn ensure_plannable(stmt: &BoundStatement) -> Result<()> {
    if stmt.is_plannable() || matches!(stmt, BoundStatement::CreateView(v) if v.spec.materialized) {
        Ok(())
    } else {
        Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "EXPLAIN of this statement is not supported"))
    }
}

/// `true` when `stmt` is a CREATE TABLE AS or CREATE MATERIALIZED VIEW `IF NOT EXISTS` whose name is
/// taken, so there is nothing to explain. Without `IF NOT EXISTS` a taken name is an error.
fn explain_of_existing_relation(cx: &mut ExecContext, stmt: &BoundStatement) -> Result<bool> {
    let (namespace, name, if_not_exists) = match stmt {
        BoundStatement::CreateTableAs(c) => (c.table.namespace, &c.table.name, c.table.if_not_exists),
        BoundStatement::CreateView(v) => (v.spec.namespace, &v.spec.name, v.spec.if_not_exists),
        _ => return Ok(false),
    };
    if cx.se.env.snapshot().class_in_namespace(namespace, name).is_none() {
        return Ok(false);
    }
    if !if_not_exists {
        return Err(pgarbor_catalog::errors::relation_already_exists(name));
    }
    cx.notice(pgarbor_catalog::errors::relation_already_exists_skipping(name));
    Ok(true)
}

/// Step 3 with ANALYZE: execute the plan to completion with per-node instrumentation and render the
/// actual statistics. The instrumentation flag is restored on every path, including errors. An
/// `IF NOT EXISTS` CREATE TABLE AS that skipped its table renders no lines (PG: dummy group).
fn analyze_lines(
    cx: &mut ExecContext,
    stmt: &BoundStatement,
    plan: &Plan,
    opts: &ExplainOptions,
    session: &ExplainSession,
) -> Result<Vec<String>> {
    let saved_for_cursor = cx.stmt.for_cursor;
    cx.stmt.for_cursor = false;
    cx.se.options.collect_stats = true;
    let run = run_instrumented(cx, stmt, plan, opts.serialize);
    cx.se.options.collect_stats = false;
    cx.stmt.for_cursor = saved_for_cursor;
    let (nodes, triggers, execution_ms, serialization) = match run? {
        Some(done) => done,
        None => return Ok(Vec::new()),
    };
    let actual = ActualStats { nodes, triggers, execution_ms, serialization: opts.serialize.map(|_| serialization) };
    render_analyze(plan, opts, session, &actual)
}

/// Run `plan` to completion, discarding its rows, and return the per-node actuals with the wall time of
/// the run. The caller's transaction owns the effects (DML really writes; CREATE TABLE AS fills the new
/// table). `None` when CREATE TABLE AS skipped an existing table.
fn run_instrumented(
    cx: &mut ExecContext,
    stmt: &BoundStatement,
    plan: &Plan,
    serialize: Option<ExplainSerialize>,
) -> Result<Option<(Vec<NodeActual>, TriggerReport, f64, Serialization)>> {
    let mut serialization = Serialization::default();
    let t_exec = Instant::now();
    let (nodes, triggers) = match stmt {
        BoundStatement::CreateTableAs(ctas) => match ctas::analyze_create_table_as(cx, ctas, plan)? {
            // Filling a new table fires nothing.
            Some(nodes) => (nodes, TriggerReport::default()),
            None => return Ok(None),
        },
        BoundStatement::CreateView(view) => {
            (ctas::analyze_create_matview(cx, view, plan)?, TriggerReport::default())
        }
        _ => {
            let mut stream = open_plan(plan, cx)?;
            while !stream.is_done() {
                let rows = stream.fetch(cx, Some(ANALYZE_FETCH_BATCH))?;
                if let Some(format) = serialize {
                    serialize_rows(cx, plan, format, &rows, &mut serialization)?;
                }
            }
            let nodes = stream.actuals().ok_or_else(|| {
                PgError::internal("EXPLAIN ANALYZE: operator statistics were not collected for the plan")
            })?;
            (nodes, stream.fired_triggers(cx.se.env.snapshot()))
        }
    };
    let execution_ms = elapsed_ms(t_exec);
    Ok(Some((nodes, triggers, execution_ms, serialization)))
}

/// Encode `rows` as the wire protocol would and add up the DataRow bodies: a field count, then a
/// length word per column followed by its bytes (none for NULL).
fn serialize_rows(
    cx: &ExecContext,
    plan: &Plan,
    format: ExplainSerialize,
    rows: &[Vec<Datum>],
    total: &mut Serialization,
) -> Result<()> {
    let started = Instant::now();
    let ctx = cx.se.io_ctx();
    for row in rows {
        total.bytes += 2;
        for (column, value) in plan.output.iter().zip(row) {
            let len = match format {
                _ if value.is_null() => 0,
                ExplainSerialize::Text => io::output(&ctx, column.type_id, value)?.len(),
                ExplainSerialize::Binary => io::send(&ctx, column.type_id, value)?.len(),
            };
            total.bytes += 4 + len as u64;
        }
    }
    total.time_ms += elapsed_ms(started);
    Ok(())
}

/// The single `QUERY PLAN` column: `json` or `xml` for those formats, `text` otherwise (PG:
/// `ExplainResultDesc`).
fn output_column(format: ExplainFormat) -> ColumnDesc {
    let type_id = match format {
        ExplainFormat::Json => TypeId::JSON,
        ExplainFormat::Xml => TypeId::of(pgarbor_types::oids::XML),
        ExplainFormat::Text | ExplainFormat::Yaml => TypeId::TEXT,
    };
    ColumnDesc { name: QUERY_PLAN_COLUMN.to_string(), type_id, table_oid: 0, column_attnum: 0 }
}

/// Rows of the result: TEXT gives one text row per line; the delimited formats (JSON, YAML, XML) give
/// ONE row holding the whole document (lines re-joined with `\n`, the inverse of the split done by the
/// renderer). PG: `do_text_output_multiline` for TEXT, `do_text_output_oneline` otherwise.
fn output_rows(format: ExplainFormat, lines: Vec<String>) -> Vec<Vec<Datum>> {
    match format {
        ExplainFormat::Text => lines.into_iter().map(|line| vec![Datum::Text(line)]).collect(),
        ExplainFormat::Json => vec![vec![Datum::Json(lines.join("\n"))]],
        ExplainFormat::Xml | ExplainFormat::Yaml => vec![vec![Datum::Text(lines.join("\n"))]],
    }
}

/// Wall-clock milliseconds since `start`.
fn elapsed_ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_plannable_statement_is_rejected_with_0a000() {
        let err = ensure_plannable(&BoundStatement::Empty).expect_err("empty statement is not plannable");
        assert!(err.sqlstate == SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(err.message, "EXPLAIN of this statement is not supported");
    }

    #[test]
    fn text_format_gives_one_row_per_line() {
        let lines = vec!["Result  (cost=0.00..0.01 rows=1 width=4)".to_string(), "  Output: 1".to_string()];
        let desc = output_column(ExplainFormat::Text);
        assert_eq!(desc.name, "QUERY PLAN");
        assert_eq!(desc.type_id, TypeId::TEXT);
        let rows = output_rows(ExplainFormat::Text, lines.clone());
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], vec![Datum::Text(lines[0].clone())]);
        assert_eq!(rows[1], vec![Datum::Text(lines[1].clone())]);
    }

    #[test]
    fn json_format_gives_one_json_row() {
        let lines = vec!["[".to_string(), "  {".to_string(), "]".to_string()];
        let desc = output_column(ExplainFormat::Json);
        assert_eq!(desc.type_id, TypeId::JSON);
        let rows = output_rows(ExplainFormat::Json, lines);
        assert_eq!(rows, vec![vec![Datum::Json("[\n  {\n]".to_string())]]);
    }

    #[test]
    fn yaml_format_gives_one_text_row_for_the_whole_document() {
        let lines = vec!["- Plan: ".to_string(), "    Node Type: \"Seq Scan\"".to_string()];
        let desc = output_column(ExplainFormat::Yaml);
        assert_eq!(desc.type_id, TypeId::TEXT);
        let rows = output_rows(ExplainFormat::Yaml, lines);
        assert_eq!(rows, vec![vec![Datum::Text("- Plan: \n    Node Type: \"Seq Scan\"".to_string())]]);
    }

    #[test]
    fn documents_of_a_rewritten_statement_become_one() {
        let doc = |lines: &[&str]| lines.iter().map(|l| l.to_string()).collect::<Vec<String>>();
        let json = vec![doc(&["[", "  {", "  }", "]"]); 2];
        assert_eq!(merge_documents(ExplainFormat::Json, json), doc(&["[", "  {", "  },", "  {", "  }", "]"]));
        assert_eq!(merge_documents(ExplainFormat::Json, Vec::new()), doc(&["[", "]"]));
        let text = vec![doc(&["Insert on t"]), doc(&["Insert on l"])];
        assert_eq!(merge_documents(ExplainFormat::Text, text), doc(&["Insert on t", "", "Insert on l"]));
        assert_eq!(merge_documents(ExplainFormat::Text, Vec::new()), doc(&["Query rewrites to nothing"]));
        assert_eq!(merge_documents(ExplainFormat::Yaml, Vec::new()), Vec::<String>::new());
    }

    #[test]
    fn json_format_with_no_lines_is_one_empty_document_row() {
        let rows = output_rows(ExplainFormat::Json, Vec::new());
        assert_eq!(rows, vec![vec![Datum::Json(String::new())]]);
    }
}
