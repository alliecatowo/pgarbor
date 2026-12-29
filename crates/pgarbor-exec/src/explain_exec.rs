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
        if format == ExplainFormat::Json && merged.len() > 1
            && let Some(last) = merged.last_mut() {
                last.push(',');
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
            std::borrow::Cow::Owned(mut pruned) => {
                renumber_after_start_prune(&plan, &mut pruned);
                pruned
            }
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
type InstrumentedRun = (Vec<NodeActual>, TriggerReport, f64, Serialization);

fn run_instrumented(
    cx: &mut ExecContext,
    stmt: &BoundStatement,
    plan: &Plan,
    serialize: Option<ExplainSerialize>,
) -> Result<Option<InstrumentedRun>> {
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

/// Renumber `base_<n>` scan aliases when `part_prune::at_start` removes children from an `Append`
/// (matching PG 18.7 running `ExplainPreScanNode` / `select_rtable_names_for_explain` after
/// `ExecutorStart`, e.g. `partition_prune:3601,3621`).
fn renumber_after_start_prune(before: &Plan, after: &mut Plan) {
    use pgarbor_plan::plan::{NodeKind, PlanNode, PropValue};
    use std::collections::{BTreeMap, BTreeSet};

    fn total_removed(node: &PlanNode) -> usize {
        let own = match &node.kind {
            NodeKind::Append(a) => a.removed,
            _ => 0,
        };
        own + node.children().into_iter().map(total_removed).sum::<usize>()
    }
    fn tree_removed(p: &Plan) -> usize {
        total_removed(&p.root)
            + p.subplans.iter().map(|s| total_removed(&s.plan)).sum::<usize>()
            + p.ctes.iter().map(|c| match &c.body {
                pgarbor_plan::plan::CteBodyPlan::Query(n) | pgarbor_plan::plan::CteBodyPlan::Modify(n) => total_removed(n),
                pgarbor_plan::plan::CteBodyPlan::Recursive { non_recursive, recursive, .. } => {
                    total_removed(non_recursive) + total_removed(recursive)
                }
            }).sum::<usize>()
    }
    if tree_removed(after) <= tree_removed(before) {
        return;
    }

    fn split_numbered_alias(alias: &str) -> Option<(&str, u32)> {
        let (base, num_str) = alias.rsplit_once('_')?;
        if base.is_empty() || num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let n = num_str.parse::<u32>().ok()?;
        (n >= 1).then_some((base, n))
    }

    fn collect_aliases(
        node: &PlanNode,
        leaves: &mut BTreeSet<String>,
        modify_keep: &mut BTreeSet<String>,
        fixed_prop_refs: &mut BTreeSet<String>,
        all_prop_refs: &mut BTreeSet<String>,
    ) {
        match &node.kind {
            NodeKind::SeqScan(s) => {
                leaves.insert(s.table.alias.clone());
            }
            NodeKind::IndexScan(s) => {
                leaves.insert(s.table.alias.clone());
            }
            NodeKind::BitmapHeapScan(s) => {
                leaves.insert(s.table.alias.clone());
            }
            NodeKind::ForeignScan(s) => {
                leaves.insert(s.table.alias.clone());
            }
            NodeKind::VirtualScan(s) => {
                leaves.insert(s.table.alias.clone());
            }
            NodeKind::ModifyTable(m) => {
                modify_keep.insert(m.target.table.alias.clone());
                if !m.returning.is_empty()
                    && let Some(first) = m.target.members.first()
                {
                    modify_keep.insert(first.table.alias.clone());
                }
            }
            _ => {}
        }
        let is_merge_append = matches!(&node.kind, NodeKind::Append(a) if !a.merge.is_empty());
        for prop in &node.props {
            let texts: Vec<&str> = match &prop.value {
                PropValue::Text(t) => vec![t.as_str()],
                PropValue::List(items) => items.iter().map(String::as_str).collect(),
                _ => Vec::new(),
            };
            let merge_sort_key = is_merge_append && prop.key == "Sort Key";
            for text in texts {
                let bytes = text.as_bytes();
                for (dot, ch) in text.char_indices() {
                    if ch != '.' || dot == 0 {
                        continue;
                    }
                    let mut start = dot;
                    while start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_' || bytes[start - 1] == b'$') {
                        start -= 1;
                    }
                    if start < dot {
                        let ident = &text[start..dot];
                        all_prop_refs.insert(ident.to_string());
                        if !merge_sort_key {
                            fixed_prop_refs.insert(ident.to_string());
                        }
                    }
                }
            }
        }
        for child in node.children() {
            collect_aliases(child, leaves, modify_keep, fixed_prop_refs, all_prop_refs);
        }
    }

    let collect_plan = |p: &Plan| {
        let (mut leaves, mut modify_keep, mut fixed_refs, mut all_refs) =
            (BTreeSet::new(), BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
        collect_aliases(&p.root, &mut leaves, &mut modify_keep, &mut fixed_refs, &mut all_refs);
        for s in &p.subplans {
            collect_aliases(&s.plan, &mut leaves, &mut modify_keep, &mut fixed_refs, &mut all_refs);
        }
        for c in &p.ctes {
            match &c.body {
                pgarbor_plan::plan::CteBodyPlan::Query(n) | pgarbor_plan::plan::CteBodyPlan::Modify(n) => {
                    collect_aliases(n, &mut leaves, &mut modify_keep, &mut fixed_refs, &mut all_refs);
                }
                pgarbor_plan::plan::CteBodyPlan::Recursive { non_recursive, recursive, .. } => {
                    collect_aliases(non_recursive, &mut leaves, &mut modify_keep, &mut fixed_refs, &mut all_refs);
                    collect_aliases(recursive, &mut leaves, &mut modify_keep, &mut fixed_refs, &mut all_refs);
                }
            }
        }
        (leaves, modify_keep, fixed_refs, all_refs)
    };

    let (before_leaves, _, _, _) = collect_plan(before);
    let (after_leaves, modify_keep, fixed_refs, all_refs) = collect_plan(after);
    let mut removed_by_base: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
    let mut removed_aliases: BTreeSet<String> = BTreeSet::new();
    for alias in before_leaves.difference(&after_leaves) {
        if modify_keep.contains(alias) || fixed_refs.contains(alias) {
            continue;
        }
        if let Some((base, n)) = split_numbered_alias(alias) {
            removed_by_base.entry(base.to_string()).or_default().insert(n);
            removed_aliases.insert(alias.clone());
        }
    }
    if removed_by_base.is_empty() {
        return;
    }

    // Build a simultaneous numeric shift map for each affected base family: `new_n = n - |{r < n}|`.
    let mut renames: BTreeMap<String, String> = BTreeMap::new();
    for (base, removed_nums) in &removed_by_base {
        let mut candidates: BTreeSet<u32> = BTreeSet::new();
        for alias in after_leaves.iter().chain(all_refs.iter()) {
            if removed_aliases.contains(alias) || modify_keep.contains(alias) {
                continue;
            }
            if let Some((b, n)) = split_numbered_alias(alias)
                && b == base
            {
                candidates.insert(n);
            }
        }
        for n in candidates {
            let shift = removed_nums.iter().filter(|&&r| r < n).count() as u32;
            if shift > 0 {
                let target = format!("{base}_{}", n - shift);
                if !modify_keep.contains(&target) {
                    renames.insert(format!("{base}_{n}"), target);
                }
            }
        }
    }
    if renames.is_empty() && removed_aliases.is_empty() {
        return;
    }

    fn rewrite_single_pass(s: &str, renames: &BTreeMap<String, String>, strip_removed: &BTreeSet<String>) -> String {
        let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$';
        let bytes = s.as_bytes();
        let mut out = String::with_capacity(s.len());
        let mut i = 0;
        while i < bytes.len() {
            if is_ident(bytes[i]) && (i == 0 || !is_ident(bytes[i - 1])) {
                let start = i;
                while i < bytes.len() && is_ident(bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() && bytes[i] == b'.' {
                    let ident = &s[start..i];
                    if strip_removed.contains(ident) {
                        i += 1;
                        continue;
                    }
                    if let Some(new_ident) = renames.get(ident) {
                        out.push_str(new_ident);
                        out.push('.');
                        i += 1;
                        continue;
                    }
                }
                out.push_str(&s[start..i]);
            } else if let Some(ch) = s[i..].chars().next() {
                out.push(ch);
                i += ch.len_utf8();
            } else {
                break;
            }
        }
        out
    }

    fn apply_renames(node: &mut PlanNode, renames: &BTreeMap<String, String>, removed_aliases: &BTreeSet<String>) {
        match &mut node.kind {
            NodeKind::SeqScan(s) => {
                if let Some(new_a) = renames.get(&s.table.alias) {
                    s.table.alias.clone_from(new_a);
                }
            }
            NodeKind::IndexScan(s) => {
                if let Some(new_a) = renames.get(&s.table.alias) {
                    s.table.alias.clone_from(new_a);
                }
            }
            NodeKind::BitmapHeapScan(s) => {
                if let Some(new_a) = renames.get(&s.table.alias) {
                    s.table.alias.clone_from(new_a);
                }
            }
            NodeKind::ForeignScan(s) => {
                if let Some(new_a) = renames.get(&s.table.alias) {
                    s.table.alias.clone_from(new_a);
                }
            }
            NodeKind::VirtualScan(s) => {
                if let Some(new_a) = renames.get(&s.table.alias) {
                    s.table.alias.clone_from(new_a);
                }
            }
            _ => {}
        }
        let is_merge_append = matches!(&node.kind, NodeKind::Append(a) if !a.merge.is_empty());
        let empty = BTreeSet::new();
        for prop in &mut node.props {
            let strip = if is_merge_append && prop.key == "Sort Key" { removed_aliases } else { &empty };
            match &mut prop.value {
                PropValue::Text(t) => *t = rewrite_single_pass(t, renames, strip),
                PropValue::List(items) => {
                    for t in items {
                        *t = rewrite_single_pass(t, renames, strip);
                    }
                }
                _ => {}
            }
        }
        for child in node.children_mut() {
            apply_renames(child, renames, removed_aliases);
        }
    }

    apply_renames(&mut after.root, &renames, &removed_aliases);
    for s in &mut after.subplans {
        apply_renames(&mut s.plan, &renames, &removed_aliases);
    }
    for c in &mut after.ctes {
        match &mut c.body {
            pgarbor_plan::plan::CteBodyPlan::Query(n) | pgarbor_plan::plan::CteBodyPlan::Modify(n) => {
                apply_renames(n, &renames, &removed_aliases);
            }
            pgarbor_plan::plan::CteBodyPlan::Recursive { non_recursive, recursive, .. } => {
                apply_renames(non_recursive, &renames, &removed_aliases);
                apply_renames(recursive, &renames, &removed_aliases);
            }
        }
    }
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

    #[test]
    fn renumber_after_start_prune_shifts_numerically_and_strips_pruned_merge_sort_key() {
        use pgarbor_catalog::invalidation::PlanDeps;
        use pgarbor_plan::plan::{AppendNode, NodeKind, Plan, PlanKind, PlanNode, Prop, PropValue, SeqScan, SortKeySpec, TableRef};

        let mk_scan = |oid: u32, name: &str, alias: &str| {
            PlanNode::new(
                NodeKind::SeqScan(SeqScan {
                    table: TableRef {
                        oid,
                        schema: "public".into(),
                        name: name.into(),
                        alias: alias.into(),
                        ncols: 1,
                        col_types: vec![TypeId::INT4],
                        check_as: None,
                        select_cols: Vec::new(),
                        select_acl: None,
                    },
                    filter: None,
                    with_rowid: false,
                    system: Vec::new(),
                    needed: Vec::new(),
                    sample: None,
                    tid: None,
                }),
                Vec::new(),
            )
        };
        let mk_plan = |root: PlanNode| Plan {
            kind: PlanKind::Select,
            root,
            subplans: Vec::new(),
            ctes: Vec::new(),
            output: Vec::new(),
            param_types: Vec::new(),
            view_access: Vec::new(),
            depends_on_role: false,
            deps: PlanDeps::default(),
            unscanned: Vec::new(),
            partitioned: Vec::new(),
            catalog_version: Default::default(),
        };
        let mk_sort_prop = |text: &str| Prop { key: "Sort Key".into(), value: PropValue::List(vec![text.into()]) };
        let merge_key = SortKeySpec {
            expr: pgarbor_sql::ir::BoundExpr::input_ref(0, TypeId::INT4),
            descending: false,
            nulls_first: false,
            collation: 0,
            using_op: None,
        };

        // Single-append compaction: stable_qual_pruning_2 -> stable_qual_pruning_1.
        let before_simple = mk_plan(PlanNode::new(
            NodeKind::Append(AppendNode {
                children: vec![
                    mk_scan(1, "stable_qual_pruning1", "stable_qual_pruning_1"),
                    mk_scan(2, "stable_qual_pruning2", "stable_qual_pruning_2"),
                    mk_scan(3, "stable_qual_pruning3", "stable_qual_pruning_3"),
                ],
                removed: 0,
                ..AppendNode::default()
            }),
            Vec::new(),
        ));
        let mut after_simple = mk_plan(PlanNode::new(
            NodeKind::Append(AppendNode {
                children: vec![mk_scan(2, "stable_qual_pruning2", "stable_qual_pruning_2")],
                removed: 2,
                ..AppendNode::default()
            }),
            Vec::new(),
        ));
        renumber_after_start_prune(&before_simple, &mut after_simple);
        let NodeKind::Append(a) = &after_simple.root.kind else { unreachable!() };
        let NodeKind::SeqScan(s) = &a.children[0].kind else { unreachable!() };
        assert_eq!(s.table.alias, "stable_qual_pruning_1");

        // Multi-digit numeric shift + single-pass rewrite + pruned Merge Append Sort Key stripping.
        let mut before_ma = PlanNode::new(
            NodeKind::Append(AppendNode {
                children: vec![
                    mk_scan(11, "p_3_1", "p_11"),
                    mk_scan(12, "p_3_2", "p_12"),
                    mk_scan(13, "p_3_3", "p_13"),
                ],
                merge: vec![merge_key.clone()],
                removed: 0,
                ..AppendNode::default()
            }),
            Vec::new(),
        );
        before_ma.props.push(mk_sort_prop("p_11.a"));
        let before = mk_plan(PlanNode::new(
            NodeKind::Append(AppendNode {
                children: vec![
                    mk_scan(1, "p_1", "p_1"),
                    mk_scan(2, "p_2", "p_2"),
                    mk_scan(4, "p_3_1", "p_4"),
                    mk_scan(5, "p_3_2", "p_5"),
                    mk_scan(6, "p_3_3", "p_6"),
                    mk_scan(8, "p_1", "p_8"),
                    mk_scan(9, "p_2", "p_9"),
                    before_ma,
                ],
                ..AppendNode::default()
            }),
            Vec::new(),
        ));
        let mut after_ma = PlanNode::new(
            NodeKind::Append(AppendNode {
                children: vec![mk_scan(12, "p_3_2", "p_12"), mk_scan(13, "p_3_3", "p_13")],
                merge: vec![merge_key],
                removed: 1,
                ..AppendNode::default()
            }),
            Vec::new(),
        );
        after_ma.props.push(mk_sort_prop("p_11.a"));
        let mut after_root = PlanNode::new(
            NodeKind::Append(AppendNode {
                children: vec![
                    mk_scan(2, "p_2", "p_2"),
                    mk_scan(4, "p_3_1", "p_4"),
                    mk_scan(5, "p_3_2", "p_5"),
                    mk_scan(9, "p_2", "p_9"),
                    after_ma,
                ],
                removed: 2,
                ..AppendNode::default()
            }),
            Vec::new(),
        );
        after_root.props.push(Prop { key: "Output".into(), value: PropValue::List(vec!["p_7.a".into()]) });
        let mut after = mk_plan(after_root);
        renumber_after_start_prune(&before, &mut after);
        assert_eq!(after.root.props[0].value, PropValue::List(vec!["p_5.a".into()]));
        let NodeKind::Append(top) = &after.root.kind else { unreachable!() };
        fn alias_at(n: &PlanNode) -> &str {
            match &n.kind {
                NodeKind::SeqScan(s) => s.table.alias.as_str(),
                _ => unreachable!(),
            }
        }
        assert_eq!(alias_at(&top.children[0]), "p_1");
        assert_eq!(alias_at(&top.children[1]), "p_3");
        assert_eq!(alias_at(&top.children[2]), "p_4");
        assert_eq!(alias_at(&top.children[3]), "p_6");
        let NodeKind::Append(ma) = &top.children[4].kind else { unreachable!() };
        assert_eq!(alias_at(&ma.children[0]), "p_8");
        assert_eq!(alias_at(&ma.children[1]), "p_9");
        assert_eq!(top.children[4].props[0].value, PropValue::List(vec!["a".into()]));
    }
}
