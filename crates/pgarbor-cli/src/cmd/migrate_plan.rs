//! `pgarbor plan-diff` execution, EXPLAIN text parser, and plan comparison.
use std::path::Path;

use pgarbor::{Database, Session, SessionOptions, StatementResult};
use serde::Serialize;

use crate::cli::PlanDiffArgs;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;

use super::migrate_hazards::summarize_sql;

const REGRESSION_RATIO: f64 = 1.25;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ParsedPlan {
    pub lines: Vec<String>,
    pub operators: Vec<String>,
    pub scan_operators: Vec<String>,
    pub total_cost: Option<f64>,
    pub execution_time_ms: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct PlanDiffEntry {
    statement: String,
    branch_a: Option<ParsedPlan>,
    branch_b: Option<ParsedPlan>,
    error_a: Option<String>,
    error_b: Option<String>,
    pub(super) shape_changed: bool,
    pub(super) cost_ratio: Option<f64>,
    pub(super) time_ratio: Option<f64>,
    pub(super) regressed: bool,
    pub(super) flags: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
struct PlanDiffReport {
    branch_a: String,
    branch_b: String,
    analyze: bool,
    any_shape_change: bool,
    any_regression: bool,
    entries: Vec<PlanDiffEntry>,
}

pub(super) fn load_sql_arg(arg: &str) -> CliResult<String> {
    let p = Path::new(arg);
    if p.is_file() {
        return std::fs::read_to_string(p)
            .map_err(|e| CliError::io(&format!("could not read {}", p.display()), &e));
    }
    if p.extension().is_some_and(|e| e == "sql") && !arg.chars().any(char::is_whitespace) {
        return Err(CliError::not_found(format!("SQL file \"{arg}\" does not exist")));
    }
    Ok(arg.to_string())
}

pub(super) fn plan_diff_on(
    ctx: &mut Ctx,
    db: &Database,
    args: &PlanDiffArgs,
    statements: &[String],
) -> CliResult<Exit> {
    let mut sess_a = db
        .session(
            &args.branch_a,
            SessionOptions { application_name: "pgarbor plan-diff (A)".into(), ..SessionOptions::default() },
        )
        .map_err(CliError::from)?;
    let mut sess_b = match db.session(
        &args.branch_b,
        SessionOptions { application_name: "pgarbor plan-diff (B)".into(), ..SessionOptions::default() },
    ) {
        Ok(s) => s,
        Err(e) => {
            sess_a.close();
            return Err(CliError::from(e));
        }
    };

    let mut entries = Vec::new();
    let mut any_shape_change = false;
    let mut any_regression = false;

    for stmt in statements {
        let first_word = stmt
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_uppercase();
        if first_word == "SET" || first_word == "RESET" {
            let _ = sess_a.simple_query_raw(stmt);
            let _ = sess_b.simple_query_raw(stmt);
            continue;
        }
        let explain_sql = if first_word == "EXPLAIN" {
            stmt.clone()
        } else if args.analyze {
            format!("EXPLAIN (ANALYZE, FORMAT TEXT) {stmt}")
        } else {
            format!("EXPLAIN (FORMAT TEXT) {stmt}")
        };

        let (plan_a, err_a) = run_explain(&mut sess_a, &explain_sql);
        let (plan_b, err_b) = run_explain(&mut sess_b, &explain_sql);
        let entry = compare_plans(stmt, plan_a, err_a, plan_b, err_b, args.analyze);
        any_shape_change |= entry.shape_changed;
        any_regression |= entry.regressed;
        entries.push(entry);
    }

    sess_a.close();
    sess_b.close();

    let report = PlanDiffReport {
        branch_a: args.branch_a.clone(),
        branch_b: args.branch_b.clone(),
        analyze: args.analyze,
        any_shape_change,
        any_regression,
        entries,
    };

    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        render_plan_diff_human(ctx, &report);
    }
    Ok(Exit::OK)
}

fn run_explain(session: &mut Session, explain_sql: &str) -> (Option<ParsedPlan>, Option<String>) {
    let out = session.simple_query_raw(explain_sql);
    if let Some(err) = out.error {
        return (None, Some(err.message.clone()));
    }
    let mut lines = Vec::new();
    for stmt in out.statements {
        if let StatementResult::Rows { rows, .. } = stmt.result {
            for row in rows {
                if let Some(pgarbor::Datum::Text(s)) = row.first() {
                    lines.push(s.clone());
                }
            }
        }
    }
    (Some(parse_plan_text(&lines)), None)
}

fn is_scan_op(op: &str) -> bool {
    matches!(
        op,
        "Seq Scan" | "Index Scan" | "Index Only Scan" | "Bitmap Heap Scan" | "Bitmap Index Scan"
    )
}

fn is_index_scan_op(op: &str) -> bool {
    matches!(
        op,
        "Index Scan" | "Index Only Scan" | "Bitmap Heap Scan" | "Bitmap Index Scan"
    )
}

fn match_plan_operator(line: &str) -> Option<&'static str> {
    let mut s = line.trim_start();
    if let Some(rest) = s.strip_prefix("->") {
        s = rest.trim_start();
    }
    if let Some(rest) = s.strip_prefix("Parallel ") {
        s = rest;
    }
    const OPS: &[&str] = &[
        "Index Only Scan",
        "Index Scan",
        "Seq Scan",
        "Bitmap Heap Scan",
        "Bitmap Index Scan",
        "Hash Join",
        "Merge Join",
        "Nested Loop",
        "HashAggregate",
        "GroupAggregate",
        "Aggregate",
        "Incremental Sort",
        "Sort",
        "Limit",
        "Materialize",
        "Memoize",
        "Merge Append",
        "Append",
        "Subquery Scan",
        "CTE Scan",
        "Function Scan",
        "Values Scan",
        "Result",
        "Hash",
        "Gather Merge",
        "Gather",
        "WindowAgg",
        "SetOp",
        "Unique",
        "LockRows",
        "ModifyTable",
    ];
    for &op in OPS {
        if let Some(after) = s.strip_prefix(op)
            && (after.is_empty() || matches!(after.as_bytes()[0], b' ' | b'(')) {
                return Some(op);
            }
    }
    None
}

fn parse_total_cost(line: &str) -> Option<f64> {
    let idx = line.find("(cost=")?;
    let rest = &line[idx + 6..];
    let (_, after_dots) = rest.split_once("..")?;
    let end = after_dots.find(|c: char| c.is_ascii_whitespace() || c == ')').unwrap_or(after_dots.len());
    after_dots[..end].parse::<f64>().ok()
}

fn parse_actual_end_ms(line: &str) -> Option<f64> {
    let idx = line.find("actual time=")?;
    let rest = &line[idx + 12..];
    let (_, after_dots) = rest.split_once("..")?;
    let end = after_dots.find(|c: char| c.is_ascii_whitespace() || c == ')').unwrap_or(after_dots.len());
    after_dots[..end].parse::<f64>().ok()
}

pub fn parse_plan_text(lines: &[String]) -> ParsedPlan {
    let mut operators = Vec::new();
    let mut scan_operators = Vec::new();
    let mut total_cost = None;
    let mut exec_time = None;
    let mut fallback_time = None;

    for line in lines {
        if let Some(op) = match_plan_operator(line) {
            operators.push(op.to_string());
            if is_scan_op(op) {
                scan_operators.push(op.to_string());
            }
            if total_cost.is_none() {
                total_cost = parse_total_cost(line);
            }
            if fallback_time.is_none() {
                fallback_time = parse_actual_end_ms(line);
            }
        }
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Execution Time:") {
            let num = rest.trim().strip_suffix("ms").unwrap_or(rest.trim()).trim();
            exec_time = num.parse::<f64>().ok();
        }
    }

    ParsedPlan {
        lines: lines.to_vec(),
        operators,
        scan_operators,
        total_cost,
        execution_time_ms: exec_time.or(fallback_time),
    }
}

pub(super) fn compare_plans(
    stmt: &str,
    plan_a: Option<ParsedPlan>,
    error_a: Option<String>,
    plan_b: Option<ParsedPlan>,
    error_b: Option<String>,
    analyze: bool,
) -> PlanDiffEntry {
    let mut shape_changed = false;
    let mut regressed = false;
    let mut cost_ratio = None;
    let mut time_ratio = None;
    let mut flags = Vec::new();

    if let (Some(a), Some(b)) = (&plan_a, &plan_b) {
        if a.operators != b.operators {
            shape_changed = true;
            flags.push(format!(
                "plan shape changed: [{}] -> [{}]",
                a.operators.join(" -> "),
                b.operators.join(" -> ")
            ));
        }
        if a.scan_operators.iter().any(|o| is_index_scan_op(o))
            && b.scan_operators.iter().any(|o| o == "Seq Scan")
            && !a.scan_operators.iter().any(|o| o == "Seq Scan")
        {
            regressed = true;
            flags.push(format!(
                "scan regression: [{}] -> [{}]",
                a.scan_operators.join(", "),
                b.scan_operators.join(", ")
            ));
        }
        if let (Some(ca), Some(cb)) = (a.total_cost, b.total_cost)
            && ca > 0.0 {
                let ratio = cb / ca;
                cost_ratio = Some(ratio);
                if ratio > REGRESSION_RATIO {
                    regressed = true;
                    flags.push(format!("estimated cost increased {ratio:.2}x ({ca:.2} -> {cb:.2})"));
                }
            }
        if analyze
            && let (Some(ta), Some(tb)) = (a.execution_time_ms, b.execution_time_ms)
                && ta > 0.0 {
                    let ratio = tb / ta;
                    time_ratio = Some(ratio);
                    if ratio > REGRESSION_RATIO {
                        regressed = true;
                        flags.push(format!("actual time increased {ratio:.2}x ({ta:.3} ms -> {tb:.3} ms)"));
                    }
                }
    } else if error_a.is_some() != error_b.is_some() {
        shape_changed = true;
        flags.push("one branch failed to plan or execute".into());
    }

    PlanDiffEntry {
        statement: stmt.to_string(),
        branch_a: plan_a,
        branch_b: plan_b,
        error_a,
        error_b,
        shape_changed,
        cost_ratio,
        time_ratio,
        regressed,
        flags,
    }
}

fn render_plan_diff_human(ctx: &mut Ctx, r: &PlanDiffReport) {
    ctx.out_line(&format!(
        "plan-diff: \"{}\" vs \"{}\" ({})",
        r.branch_a,
        r.branch_b,
        if r.analyze { "EXPLAIN ANALYZE" } else { "EXPLAIN" }
    ));
    for (idx, e) in r.entries.iter().enumerate() {
        ctx.out_line(&format!("\n[{}] {}", idx + 1, summarize_sql(&e.statement)));
        match (&e.branch_a, &e.error_a) {
            (Some(a), _) => {
                let cost = a.total_cost.map_or_else(|| "n/a".into(), |c| format!("{c:.2}"));
                let time = a
                    .execution_time_ms
                    .map_or_else(String::new, |t| format!(", time={t:.3} ms"));
                ctx.out_line(&format!(
                    "  {}: [{}] cost={cost}{time}",
                    r.branch_a,
                    a.operators.join(" -> ")
                ));
            }
            (None, Some(err)) => ctx.out_line(&format!("  {}: ERROR: {err}", r.branch_a)),
            (None, None) => {}
        }
        match (&e.branch_b, &e.error_b) {
            (Some(b), _) => {
                let cost = b.total_cost.map_or_else(|| "n/a".into(), |c| format!("{c:.2}"));
                let time = b
                    .execution_time_ms
                    .map_or_else(String::new, |t| format!(", time={t:.3} ms"));
                ctx.out_line(&format!(
                    "  {}: [{}] cost={cost}{time}",
                    r.branch_b,
                    b.operators.join(" -> ")
                ));
            }
            (None, Some(err)) => ctx.out_line(&format!("  {}: ERROR: {err}", r.branch_b)),
            (None, None) => {}
        }
        if e.flags.is_empty() {
            ctx.out_line("  status: unchanged");
        } else {
            for f in &e.flags {
                let tag = if e.regressed { "REGRESSION" } else { "CHANGE" };
                ctx.out_line(&format!("  {tag}: {f}"));
            }
        }
    }
}
