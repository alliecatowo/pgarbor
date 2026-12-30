//! `pgarbor migrate check`, `pgarbor diff-sql`, and `pgarbor plan-diff`.
use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use pgarbor::{render_diff, Database, DiffBase, SchemaChange, Session, SessionOptions, StatementResult};
use pgarbor_branches::{BranchRef, PurgeFilter};
use pgarbor_common::BranchId;
use serde::Serialize;

use crate::cli::{DiffSqlArgs, MigrateCheckArgs, MigrateCommand, PlanDiffArgs, TargetFlags};
use crate::cmd::dump::quote_ident;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::open::{open_database, OpenSpec};
use crate::paths::{bind_branch, resolve_db, resolve_target};
use crate::reports::ErrorJson;
use crate::sql_script::{split_script, ItemKind};

#[path = "migrate_diff.rs"]
mod migrate_diff;
#[path = "migrate_diff_ddl.rs"]
mod migrate_diff_ddl;
#[path = "migrate_hazards.rs"]
mod migrate_hazards;
#[path = "migrate_plan.rs"]
mod migrate_plan;
#[cfg(test)]
#[path = "migrate_tests.rs"]
mod tests;

use migrate_diff::{diff_sql_on, split_qualified2, split_qualified3};
pub use migrate_hazards::{analyze_migration_hazards, MigrationHazard};
use migrate_hazards::{lex_sql, summarize_sql, Tok, TokKind};
#[cfg(test)]
use migrate_plan::compare_plans;
use migrate_plan::{load_sql_arg, plan_diff_on};
pub use migrate_plan::{parse_plan_text, ParsedPlan};

// ----------------------------------------------------------------------------- entry points

pub fn run_migrate(ctx: &mut Ctx, cmd: &MigrateCommand) -> CliResult<Exit> {
    match cmd {
        MigrateCommand::Check(args) => run_migrate_check(ctx, args),
    }
}

pub fn run_diff_sql(ctx: &mut Ctx, args: &DiffSqlArgs) -> CliResult<Exit> {
    let path = resolve_db(None, args.db.db.as_deref())?;
    let db = open_database(&path, &OpenSpec::read_only())?;
    let res = diff_sql_on(ctx, &db, args);
    let close_res = db.close().map_err(CliError::from);
    let exit = res?;
    close_res?;
    Ok(exit)
}

pub fn run_plan_diff(ctx: &mut Ctx, args: &PlanDiffArgs) -> CliResult<Exit> {
    let sql_text = load_sql_arg(&args.sql)?;
    let items = split_script(&sql_text)?;
    let statements: Vec<String> = items
        .into_iter()
        .filter(|it| matches!(it.kind, ItemKind::Statement))
        .map(|it| it.text.trim().trim_end_matches(';').trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if statements.is_empty() {
        return Err(CliError::usage("no SQL statements found in --sql input"));
    }

    let path = resolve_db(None, args.db.db.as_deref())?;
    let db = open_database(&path, &OpenSpec::read_only())?;
    let res = plan_diff_on(ctx, &db, args, &statements);
    let close_res = db.close().map_err(CliError::from);
    let exit = res?;
    close_res?;
    Ok(exit)
}

// ----------------------------------------------------------------------------- migrate check

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TableRowDelta {
    pub table: String,
    pub before: Option<i64>,
    pub after: Option<i64>,
    pub delta: Option<i64>,
}

#[derive(Clone, Debug, Serialize)]
struct MigrateCheckReport {
    source_branch: String,
    scratch_branch: String,
    scratch_deleted: bool,
    sql_ok: bool,
    strict: bool,
    failed_statement_index: Option<usize>,
    failed_statement: Option<String>,
    error: Option<ErrorJson>,
    hazards: Vec<MigrationHazard>,
    high_hazards: usize,
    medium_hazards: usize,
    base_seq: Option<u64>,
    head_seq: Option<u64>,
    schema: Vec<SchemaChange>,
    row_deltas: Vec<TableRowDelta>,
    ok: bool,
}

fn read_sql_file(path: &Path) -> CliResult<String> {
    if path == Path::new("-") {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| CliError::io("could not read stdin", &e))?;
        return Ok(buf);
    }
    std::fs::read_to_string(path)
        .map_err(|e| CliError::io(&format!("could not read {}", path.display()), &e))
}

fn unique_scratch_name() -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("__pgarbor_migrate_check_{}_{nanos}_{seq}", std::process::id())
}

fn run_migrate_check(ctx: &mut Ctx, args: &MigrateCheckArgs) -> CliResult<Exit> {
    let sql = read_sql_file(&args.file)?;
    let hazards = analyze_migration_hazards(&sql);
    let high_hazards = hazards.iter().filter(|h| h.severity == "high").count();
    let medium_hazards = hazards.iter().filter(|h| h.severity == "medium").count();

    let _sig_guard = crate::signals::guard().ok();

    let target = resolve_target(
        None,
        &TargetFlags { db: args.db.db.clone(), branch: args.branch.clone(), handle: None },
    )?;
    let db = open_database(&target.db_path, &OpenSpec::existing())?;
    let source_branch = match bind_branch(&db, &target) {
        Ok(b) => b,
        Err(e) => {
            let _ = db.close();
            return Err(e);
        }
    };

    let scratch_branch = unique_scratch_name();
    let created = match db.create_branch(&scratch_branch, &source_branch) {
        Ok(info) => info,
        Err(e) => {
            let _ = db.close();
            return Err(CliError::from(e));
        }
    };
    let scratch_id = BranchId::parse(&created.id);

    let run_result = execute_and_diff_scratch(&db, &source_branch, &scratch_branch, &sql);
    // Unconditionally delete and purge the ephemeral scratch branch even on SQL or diff error.
    let cleanup_res = cleanup_scratch_branch(&db, &scratch_branch, scratch_id);
    let close_res = db.close().map_err(CliError::from);

    let scratch_deleted = cleanup_res.is_ok();
    let outcome = match run_result {
        Ok(o) => o,
        Err(e) => {
            if let Err(ce) = cleanup_res {
                ctx.info(&format!("warning: failed to clean up scratch branch \"{scratch_branch}\": {ce}"));
            }
            return Err(e);
        }
    };
    cleanup_res?;
    close_res?;

    let sql_ok = outcome.error.is_none();
    let ok = sql_ok && !(args.strict && high_hazards > 0);
    let report = MigrateCheckReport {
        source_branch,
        scratch_branch,
        scratch_deleted,
        sql_ok,
        strict: args.strict,
        failed_statement_index: outcome.failed_statement_index,
        failed_statement: outcome.failed_statement,
        error: outcome.error,
        hazards,
        high_hazards,
        medium_hazards,
        base_seq: outcome.base_seq,
        head_seq: outcome.head_seq,
        schema: outcome.schema,
        row_deltas: outcome.row_deltas,
        ok,
    };

    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        render_migrate_check_human(ctx, &report);
    }
    Ok(if ok { Exit::OK } else { Exit::FAILURE })
}

struct ScratchOutcome {
    failed_statement_index: Option<usize>,
    failed_statement: Option<String>,
    error: Option<ErrorJson>,
    base_seq: Option<u64>,
    head_seq: Option<u64>,
    schema: Vec<SchemaChange>,
    row_deltas: Vec<TableRowDelta>,
}

fn execute_and_diff_scratch(
    db: &Database,
    source_branch: &str,
    scratch_branch: &str,
    sql: &str,
) -> CliResult<ScratchOutcome> {
    let mut session = db
        .session(
            scratch_branch,
            SessionOptions { application_name: "pgarbor migrate check".into(), ..SessionOptions::default() },
        )
        .map_err(CliError::from)?;

    let mut failed_statement_index = None;
    let mut failed_statement = None;
    let mut sql_error = None;

    match split_script(sql) {
        Ok(items) => {
            let mut stmt_idx = 0usize;
            for item in items {
                if crate::signals::shutdown_requested() {
                    sql_error = Some(ErrorJson::from(&pgarbor_common::PgError::new(
                        pgarbor_common::SqlState::QUERY_CANCELED,
                        "migration check interrupted by signal",
                    )));
                    break;
                }
                if !matches!(item.kind, ItemKind::Statement) {
                    continue;
                }
                if item.text.trim().is_empty() {
                    continue;
                }
                stmt_idx += 1;
                let out = session.simple_query_raw(&item.text);
                if let Some(err) = out.error {
                    failed_statement_index = Some(stmt_idx);
                    failed_statement = Some(summarize_sql(&item.text));
                    sql_error = Some(ErrorJson::from(&err));
                    break;
                }
            }
        }
        Err(_) => {
            let out = session.simple_query_raw(sql);
            if let Some(err) = out.error {
                failed_statement_index = Some(1);
                failed_statement = Some(summarize_sql(sql));
                sql_error = Some(ErrorJson::from(&err));
            }
        }
    }
    session.close();

    let (base_seq, head_seq, schema) = match db.diff_branch(
        scratch_branch,
        &DiffBase::Branch(BranchRef::name(source_branch.to_string())),
    ) {
        Ok(diff) => (Some(diff.base_seq), Some(diff.head_seq), diff.schema),
        Err(_) => (None, None, Vec::new()),
    };

    let row_deltas = collect_row_deltas(db, source_branch, scratch_branch, &schema, sql);

    Ok(ScratchOutcome {
        failed_statement_index,
        failed_statement,
        error: sql_error,
        base_seq,
        head_seq,
        schema,
        row_deltas,
    })
}

fn extract_dml_tables(sql: &str) -> BTreeSet<String> {
    let tokens = lex_sql(sql);
    let mut tables = BTreeSet::new();
    let mut stmt_start = 0usize;
    let mut depth = 0usize;
    for i in 0..=tokens.len() {
        let at_end = i == tokens.len();
        let is_semi = !at_end && depth == 0 && matches!(tokens[i].kind, TokKind::Semi);
        if !at_end {
            match tokens[i].kind {
                TokKind::LParen => depth += 1,
                TokKind::RParen => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        if !at_end && !is_semi {
            continue;
        }
        let stmt = &tokens[stmt_start..i];
        stmt_start = i + 1;
        if stmt.len() < 2 {
            continue;
        }
        let name_pos = if stmt[0].is_kw("INSERT") && stmt[1].is_kw("INTO") {
            Some(2)
        } else if stmt[0].is_kw("DELETE") && stmt[1].is_kw("FROM") {
            let mut p = 2;
            if stmt.get(p).is_some_and(|t| t.is_kw("ONLY")) {
                p += 1;
            }
            Some(p)
        } else if stmt[0].is_kw("UPDATE") {
            let mut p = 1;
            if stmt.get(p).is_some_and(|t| t.is_kw("ONLY")) {
                p += 1;
            }
            Some(p)
        } else if stmt[0].is_kw("TRUNCATE") {
            let mut p = 1;
            if stmt.get(p).is_some_and(|t| t.is_kw("TABLE")) {
                p += 1;
            }
            if stmt.get(p).is_some_and(|t| t.is_kw("ONLY")) {
                p += 1;
            }
            Some(p)
        } else {
            None
        };
        if let Some(pos) = name_pos
            && let Some(qname) = read_qualified_table_name(sql, stmt, pos) {
                tables.insert(qname);
            }
    }
    tables
}

fn read_qualified_table_name(sql: &str, stmt: &[Tok], pos: usize) -> Option<String> {
    let tok_name = |t: &Tok| -> Option<String> {
        match &t.kind {
            TokKind::Ident(v) => Some(v.clone()),
            TokKind::Word(_) => Some(sql[t.start..t.end].to_ascii_lowercase()),
            _ => None,
        }
    };
    let first = tok_name(stmt.get(pos)?)?;
    if stmt.get(pos + 1).is_some_and(|t| matches!(t.kind, TokKind::Other) && &sql[t.start..t.end] == ".") {
        let second = tok_name(stmt.get(pos + 2)?)?;
        Some(format!("{first}.{second}"))
    } else {
        Some(format!("public.{first}"))
    }
}

fn collect_row_deltas(
    db: &Database,
    source_branch: &str,
    scratch_branch: &str,
    schema: &[SchemaChange],
    sql: &str,
) -> Vec<TableRowDelta> {
    let mut schema_tables = BTreeSet::new();
    for ch in schema {
        match ch.object_type {
            "table" => {
                if split_qualified2(&ch.name).is_some() {
                    schema_tables.insert(ch.name.clone());
                }
            }
            "column" => {
                if let Some((s, t, _)) = split_qualified3(&ch.name) {
                    schema_tables.insert(format!("{s}.{t}"));
                }
            }
            _ => {}
        }
    }
    let dml_tables = extract_dml_tables(sql);
    let mut tables = schema_tables.clone();
    tables.extend(dml_tables);
    if tables.is_empty() {
        return Vec::new();
    }

    let mut before_sess = db
        .session(
            source_branch,
            SessionOptions { application_name: "pgarbor migrate check (before)".into(), ..SessionOptions::default() },
        )
        .ok();
    let mut after_sess = db
        .session(
            scratch_branch,
            SessionOptions { application_name: "pgarbor migrate check (after)".into(), ..SessionOptions::default() },
        )
        .ok();

    let mut deltas = Vec::with_capacity(tables.len());
    for tbl in tables {
        let Some((schema_name, table_name)) = split_qualified2(&tbl) else { continue };
        let (Ok(qs), Ok(qt)) = (quote_ident(schema_name), quote_ident(table_name)) else { continue };
        let q = format!("SELECT count(*)::bigint FROM {qs}.{qt}");
        let before = before_sess.as_mut().and_then(|s| query_single_i64(s, &q));
        let after = after_sess.as_mut().and_then(|s| query_single_i64(s, &q));
        let delta = match (before, after) {
            (Some(b), Some(a)) => Some(a - b),
            (None, Some(a)) => Some(a),
            (Some(b), None) => Some(-b),
            (None, None) => None,
        };
        if !schema_tables.contains(&tbl) && matches!(delta, None | Some(0)) {
            continue;
        }
        deltas.push(TableRowDelta { table: tbl, before, after, delta });
    }

    if let Some(s) = before_sess {
        s.close();
    }
    if let Some(s) = after_sess {
        s.close();
    }
    deltas
}

fn query_single_i64(session: &mut Session, sql: &str) -> Option<i64> {
    let out = session.simple_query(sql).ok()?;
    for stmt in out {
        if let StatementResult::Rows { rows, .. } = stmt.result
            && let Some(first) = rows.first()
                && let Some(d) = first.first() {
                    return match d {
                        pgarbor::Datum::Int8(v) => Some(*v),
                        pgarbor::Datum::Int4(v) => Some(i64::from(*v)),
                        pgarbor::Datum::Int2(v) => Some(i64::from(*v)),
                        _ => None,
                    };
                }
    }
    None
}

fn cleanup_scratch_branch(db: &Database, name: &str, id: Option<BranchId>) -> CliResult<()> {
    let del_res = db.delete_branch(name, true).map_err(CliError::from);
    let target_id = match &del_res {
        Ok(info) => BranchId::parse(&info.id).or(id),
        Err(_) => id,
    };
    let purge_res = match target_id {
        Some(bid) => db
            .engine()
            .branches()
            .purge_deleted(&PurgeFilter::Id(bid))
            .map(|_| ())
            .map_err(CliError::from),
        None => Ok(()),
    };
    del_res?;
    purge_res?;
    Ok(())
}

fn render_migrate_check_human(ctx: &mut Ctx, r: &MigrateCheckReport) {
    ctx.out_line(&format!(
        "migration check against \"{}\" (scratch branch cleaned up: {})",
        r.source_branch,
        if r.scratch_deleted { "yes" } else { "no" }
    ));
    if r.hazards.is_empty() {
        ctx.out_line("hazards: none");
    } else {
        ctx.out_line(&format!(
            "hazards: {} ({} high, {} medium)",
            r.hazards.len(),
            r.high_hazards,
            r.medium_hazards
        ));
        for h in &r.hazards {
            ctx.out_line(&format!(
                "  [{}] line {}: {} ({})",
                h.severity, h.line, h.message, h.rule
            ));
        }
    }
    if r.sql_ok {
        ctx.out_line("execution: ok");
    } else if let Some(err) = &r.error {
        let where_txt = match r.failed_statement_index {
            Some(i) => format!(" (statement #{i})"),
            None => String::new(),
        };
        ctx.out_line(&format!(
            "execution: FAILED{where_txt}: [{}] {}",
            err.sqlstate, err.message
        ));
    }
    if r.schema.is_empty() {
        ctx.out_line("schema diff: none");
    } else {
        ctx.out_line("schema diff:");
        for line in render_diff(&r.schema).lines() {
            ctx.out_line(&format!("  {}", crate::style::diff_line(ctx.color_out, line)));
        }
    }
    if !r.row_deltas.is_empty() {
        ctx.out_line("row deltas:");
        for d in &r.row_deltas {
            let b = d.before.map_or_else(|| "-".into(), |v| v.to_string());
            let a = d.after.map_or_else(|| "-".into(), |v| v.to_string());
            let delta = d
                .delta
                .map_or_else(|| "n/a".into(), |v| if v >= 0 { format!("+{v}") } else { v.to_string() });
            ctx.out_line(&format!("  {}: {b} -> {a} ({delta})", d.table));
        }
    }
    if !r.ok {
        if !r.sql_ok {
            ctx.out_line("result: FAIL (migration SQL failed)");
        } else if r.strict && r.high_hazards > 0 {
            ctx.out_line("result: FAIL (--strict rejected high severity hazards)");
        }
    } else {
        ctx.out_line("result: PASS");
    }
}
