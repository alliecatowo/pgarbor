//! `pgarbor migrate check`, `pgarbor diff-sql`, and `pgarbor plan-diff`.
use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use pgarbor::{
    render_diff, ChangeKind, Database, DiffBase, SchemaChange, Session, SessionOptions,
    StatementResult,
};
use pgarbor_branches::{BranchRef, PurgeFilter};
use pgarbor_common::BranchId;
use serde::Serialize;

use crate::cli::{DiffSqlArgs, MigrateCheckArgs, MigrateCommand, PlanDiffArgs, TargetFlags};
use crate::cmd::dump::{quote_ident, quote_literal, required, text_rows};
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::open::{open_database, OpenSpec};
use crate::paths::{bind_branch, resolve_db, resolve_target};
use crate::reports::ErrorJson;
use crate::sql_script::{split_script, ItemKind};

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
pub struct MigrationHazard {
    pub severity: &'static str,
    pub rule: &'static str,
    pub line: usize,
    pub message: String,
    pub statement: String,
}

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
        if let Some(pos) = name_pos {
            if let Some(qname) = read_qualified_table_name(sql, stmt, pos) {
                tables.insert(qname);
            }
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
        if let StatementResult::Rows { rows, .. } = stmt.result {
            if let Some(first) = rows.first() {
                if let Some(d) = first.first() {
                    return match d {
                        pgarbor::Datum::Int8(v) => Some(*v),
                        pgarbor::Datum::Int4(v) => Some(i64::from(*v)),
                        pgarbor::Datum::Int2(v) => Some(i64::from(*v)),
                        _ => None,
                    };
                }
            }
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

// ----------------------------------------------------------------------------- hazard analyzer

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokKind {
    Word(String), // unquoted ASCII-uppercased keyword/identifier
    Ident(String),
    StringLit,
    LParen,
    RParen,
    Comma,
    Semi,
    Other,
}

#[derive(Clone, Debug)]
struct Tok {
    kind: TokKind,
    line: usize,
    start: usize,
    end: usize,
}

impl Tok {
    fn is_kw(&self, kw: &str) -> bool {
        matches!(&self.kind, TokKind::Word(w) if w == kw)
    }
}

fn dollar_tag_at(bytes: &[u8], pos: usize) -> Option<usize> {
    if bytes.get(pos) != Some(&b'$') {
        return None;
    }
    let mut i = pos + 1;
    if i < bytes.len() && bytes[i] == b'$' {
        return Some(i + 1);
    }
    if i < bytes.len() && (bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
        i += 1;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        if bytes.get(i) == Some(&b'$') {
            return Some(i + 1);
        }
    }
    None
}

fn lex_sql(sql: &str) -> Vec<Tok> {
    let bytes = sql.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut line = 1usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            if b == b'\n' {
                line += 1;
            }
            i += 1;
            continue;
        }
        // Line comment: -- ... \n
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment: /* ... */
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'\n' {
                    line += 1;
                    i += 1;
                } else if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // E'...' escaped string literal
        if matches!(b, b'E' | b'e') && bytes.get(i + 1) == Some(&b'\'') {
            let start = i;
            let start_line = line;
            i += 2;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    if bytes.get(i + 1) == Some(&b'\n') {
                        line += 1;
                    }
                    i = (i + 2).min(bytes.len());
                } else if bytes[i] == b'\'' {
                    i += 1;
                    if bytes.get(i) == Some(&b'\'') {
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    if bytes[i] == b'\n' {
                        line += 1;
                    }
                    i += 1;
                }
            }
            out.push(Tok { kind: TokKind::StringLit, line: start_line, start, end: i });
            continue;
        }
        // Standard single-quoted string literal
        if b == b'\'' {
            let start = i;
            let start_line = line;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    i += 1;
                    if bytes.get(i) == Some(&b'\'') {
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    if bytes[i] == b'\n' {
                        line += 1;
                    }
                    i += 1;
                }
            }
            out.push(Tok { kind: TokKind::StringLit, line: start_line, start, end: i });
            continue;
        }
        // Dollar-quoted string literal: $tag$...$tag$
        if b == b'$' {
            if let Some(tag_end) = dollar_tag_at(bytes, i) {
                let tag = &bytes[i..tag_end];
                let start = i;
                let start_line = line;
                i = tag_end;
                while i < bytes.len() {
                    if bytes[i..].starts_with(tag) {
                        i += tag.len();
                        break;
                    }
                    if bytes[i] == b'\n' {
                        line += 1;
                    }
                    i += 1;
                }
                out.push(Tok { kind: TokKind::StringLit, line: start_line, start, end: i });
                continue;
            }
        }
        // Double-quoted identifier
        if b == b'"' {
            let start = i;
            let start_line = line;
            let mut val = String::new();
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    i += 1;
                    if bytes.get(i) == Some(&b'"') {
                        val.push('"');
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    if bytes[i] == b'\n' {
                        line += 1;
                    }
                    val.push(bytes[i] as char);
                    i += 1;
                }
            }
            out.push(Tok { kind: TokKind::Ident(val), line: start_line, start, end: i });
            continue;
        }
        // Unquoted word
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            let start_line = line;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'$')) {
                i += 1;
            }
            let word = sql[start..i].to_ascii_uppercase();
            out.push(Tok { kind: TokKind::Word(word), line: start_line, start, end: i });
            continue;
        }
        let kind = match b {
            b'(' => TokKind::LParen,
            b')' => TokKind::RParen,
            b',' => TokKind::Comma,
            b';' => TokKind::Semi,
            _ => TokKind::Other,
        };
        out.push(Tok { kind, line, start: i, end: i + 1 });
        i += 1;
    }
    out
}

fn summarize_sql(sql: &str) -> String {
    let collapsed: String = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    const MAX: usize = 120;
    if collapsed.chars().count() <= MAX {
        collapsed
    } else {
        let mut s: String = collapsed.chars().take(MAX - 3).collect();
        s.push_str("...");
        s
    }
}

fn split_top_level_commas<'a>(tokens: &'a [Tok]) -> Vec<&'a [Tok]> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, tok) in tokens.iter().enumerate() {
        match tok.kind {
            TokKind::LParen => depth += 1,
            TokKind::RParen => depth = depth.saturating_sub(1),
            TokKind::Comma if depth == 0 => {
                if start < i {
                    parts.push(&tokens[start..i]);
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    if start < tokens.len() {
        parts.push(&tokens[start..]);
    }
    parts
}

fn has_kw_pair_top_level(tokens: &[Tok], first: &str, second: &str) -> bool {
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < tokens.len() {
        match tokens[i].kind {
            TokKind::LParen => depth += 1,
            TokKind::RParen => depth = depth.saturating_sub(1),
            _ if depth == 0 && tokens[i].is_kw(first) => {
                if tokens.get(i + 1).is_some_and(|t| t.is_kw(second)) {
                    return true;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

fn has_kw_top_level(tokens: &[Tok], kw: &str) -> bool {
    let mut depth = 0usize;
    for tok in tokens {
        match tok.kind {
            TokKind::LParen => depth += 1,
            TokKind::RParen => depth = depth.saturating_sub(1),
            _ if depth == 0 && tok.is_kw(kw) => return true,
            _ => {}
        }
    }
    false
}

fn skip_table_name(tokens: &[Tok], mut i: usize) -> usize {
    if tokens.get(i).is_some_and(|t| t.is_kw("IF"))
        && tokens.get(i + 1).is_some_and(|t| t.is_kw("EXISTS"))
    {
        i += 2;
    }
    if tokens.get(i).is_some_and(|t| t.is_kw("ONLY")) {
        i += 1;
    }
    // Consume `ident` or `schema.table` (TokKind::Other covers '.')
    if i < tokens.len() {
        i += 1;
        while i + 1 < tokens.len() && matches!(tokens[i].kind, TokKind::Other) {
            i += 2;
        }
    }
    i
}

/// Analyze SQL migration statements for safety hazards (case-insensitive, comment/string aware).
pub fn analyze_migration_hazards(sql: &str) -> Vec<MigrationHazard> {
    let tokens = lex_sql(sql);
    let mut hazards = Vec::new();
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
        if stmt.is_empty() {
            continue;
        }
        let snippet = summarize_sql(&sql[stmt[0].start..stmt[stmt.len() - 1].end]);
        let stmt_line = stmt[0].line;

        if stmt[0].is_kw("DROP") && stmt.get(1).is_some_and(|t| t.is_kw("TABLE")) {
            hazards.push(MigrationHazard {
                severity: "high",
                rule: "drop_table",
                line: stmt_line,
                message: "DROP TABLE causes destructive data loss".into(),
                statement: snippet,
            });
            continue;
        }
        if stmt[0].is_kw("DROP")
            && stmt.get(1).is_some_and(|t| t.is_kw("SCHEMA"))
            && has_kw_top_level(stmt, "CASCADE")
        {
            hazards.push(MigrationHazard {
                severity: "high",
                rule: "drop_schema_cascade",
                line: stmt_line,
                message: "DROP SCHEMA ... CASCADE destroys the schema and all dependent objects".into(),
                statement: snippet,
            });
            continue;
        }
        if stmt[0].is_kw("DROP")
            && stmt.get(1).is_some_and(|t| t.is_kw("INDEX"))
            && !stmt.get(2).is_some_and(|t| t.is_kw("CONCURRENTLY"))
        {
            hazards.push(MigrationHazard {
                severity: "medium",
                rule: "drop_index_non_concurrent",
                line: stmt_line,
                message: "DROP INDEX without CONCURRENTLY acquires ACCESS EXCLUSIVE and blocks queries".into(),
                statement: snippet,
            });
            continue;
        }
        if stmt[0].is_kw("TRUNCATE") {
            hazards.push(MigrationHazard {
                severity: "high",
                rule: "truncate",
                line: stmt_line,
                message: "TRUNCATE causes destructive data loss and acquires ACCESS EXCLUSIVE".into(),
                statement: snippet,
            });
            continue;
        }
        if stmt[0].is_kw("CLUSTER") {
            hazards.push(MigrationHazard {
                severity: "high",
                rule: "cluster",
                line: stmt_line,
                message: "CLUSTER rewrites the table and acquires ACCESS EXCLUSIVE".into(),
                statement: snippet,
            });
            continue;
        }
        if stmt[0].is_kw("VACUUM") {
            let mut is_full = stmt.get(1).is_some_and(|t| t.is_kw("FULL"));
            if !is_full && stmt.get(1).is_some_and(|t| matches!(t.kind, TokKind::LParen)) {
                let mut pdepth = 0usize;
                for (idx, t) in stmt.iter().enumerate().skip(1) {
                    match t.kind {
                        TokKind::LParen => pdepth += 1,
                        TokKind::RParen => {
                            pdepth = pdepth.saturating_sub(1);
                            if pdepth == 0 {
                                break;
                            }
                        }
                        _ if pdepth == 1 && t.is_kw("FULL") => {
                            let disabled = stmt.get(idx + 1).is_some_and(|next| {
                                let raw = sql[next.start..next.end]
                                    .trim()
                                    .trim_matches('\'')
                                    .to_ascii_lowercase();
                                matches!(raw.as_str(), "false" | "off" | "no" | "0" | "f" | "n")
                            });
                            if !disabled {
                                is_full = true;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
            }
            if is_full {
                hazards.push(MigrationHazard {
                    severity: "high",
                    rule: "vacuum_full",
                    line: stmt_line,
                    message: "VACUUM FULL rewrites the table and acquires ACCESS EXCLUSIVE".into(),
                    statement: snippet,
                });
            }
            continue;
        }
        if stmt[0].is_kw("CREATE") {
            let idx_pos = if stmt.get(1).is_some_and(|t| t.is_kw("UNIQUE")) { 2 } else { 1 };
            if stmt.get(idx_pos).is_some_and(|t| t.is_kw("INDEX"))
                && !stmt.get(idx_pos + 1).is_some_and(|t| t.is_kw("CONCURRENTLY"))
            {
                hazards.push(MigrationHazard {
                    severity: "medium",
                    rule: "create_index_non_concurrent",
                    line: stmt_line,
                    message: "CREATE INDEX without CONCURRENTLY blocks writes".into(),
                    statement: snippet,
                });
            }
            continue;
        }
        if stmt[0].is_kw("ALTER") && stmt.get(1).is_some_and(|t| t.is_kw("TABLE")) {
            let body_start = skip_table_name(stmt, 2);
            if body_start >= stmt.len() {
                continue;
            }
            for action in split_top_level_commas(&stmt[body_start..]) {
                if action.is_empty() {
                    continue;
                }
                let action_line = action[0].line;
                let action_snippet = summarize_sql(&sql[action[0].start..action[action.len() - 1].end]);

                if action[0].is_kw("DROP") {
                    let is_explicit_col = action.get(1).is_some_and(|t| t.is_kw("COLUMN"));
                    let is_implicit_col = !is_explicit_col && {
                        let next = if action.get(1).is_some_and(|t| t.is_kw("IF"))
                            && action.get(2).is_some_and(|t| t.is_kw("EXISTS"))
                        {
                            action.get(3)
                        } else {
                            action.get(1)
                        };
                        match next.map(|t| &t.kind) {
                            Some(TokKind::Word(w)) => !matches!(
                                w.as_str(),
                                "CONSTRAINT"
                                    | "DEFAULT"
                                    | "EXPRESSION"
                                    | "IDENTITY"
                                    | "NOT"
                                    | "TRIGGER"
                                    | "RULE"
                                    | "POLICY"
                                    | "OWNER"
                                    | "CLUSTER"
                                    | "WITHOUT"
                                    | "OIDS"
                                    | "INHERIT"
                                    | "STATISTICS"
                            ),
                            Some(TokKind::Ident(_)) => true,
                            _ => false,
                        }
                    };
                    if is_explicit_col || is_implicit_col {
                        hazards.push(MigrationHazard {
                            severity: "high",
                            rule: "drop_column",
                            line: action_line,
                            message: "DROP COLUMN causes destructive data loss".into(),
                            statement: action_snippet,
                        });
                    }
                    continue;
                }

                if action[0].is_kw("ALTER") {
                    let mut p = 1;
                    if action.get(p).is_some_and(|t| t.is_kw("COLUMN")) {
                        p += 1;
                    }
                    // Skip column name
                    if p < action.len() {
                        p += 1;
                    }
                    let rest = &action[p.min(action.len())..];
                    if rest.first().is_some_and(|t| t.is_kw("TYPE"))
                        || (rest.first().is_some_and(|t| t.is_kw("SET"))
                            && rest.get(1).is_some_and(|t| t.is_kw("DATA"))
                            && rest.get(2).is_some_and(|t| t.is_kw("TYPE")))
                    {
                        hazards.push(MigrationHazard {
                            severity: "high",
                            rule: "alter_column_type",
                            line: action_line,
                            message: "ALTER COLUMN ... TYPE rewrites the table and acquires ACCESS EXCLUSIVE".into(),
                            statement: action_snippet,
                        });
                    } else if rest.first().is_some_and(|t| t.is_kw("SET"))
                        && rest.get(1).is_some_and(|t| t.is_kw("NOT"))
                        && rest.get(2).is_some_and(|t| t.is_kw("NULL"))
                    {
                        hazards.push(MigrationHazard {
                            severity: "medium",
                            rule: "set_not_null",
                            line: action_line,
                            message: "ALTER COLUMN ... SET NOT NULL performs a validation scan under lock".into(),
                            statement: action_snippet,
                        });
                    }
                    continue;
                }

                if action[0].is_kw("ADD") {
                    if action.get(1).is_some_and(|t| t.is_kw("CONSTRAINT"))
                        || action.get(1).is_some_and(|t| t.is_kw("FOREIGN"))
                    {
                        if has_kw_pair_top_level(action, "FOREIGN", "KEY")
                            && !has_kw_pair_top_level(action, "NOT", "VALID")
                        {
                            hazards.push(MigrationHazard {
                                severity: "medium",
                                rule: "add_foreign_key_without_not_valid",
                                line: action_line,
                                message: "ADD CONSTRAINT ... FOREIGN KEY without NOT VALID locks and validates existing rows".into(),
                                statement: action_snippet,
                            });
                        }
                    } else {
                        if has_kw_pair_top_level(action, "NOT", "NULL")
                            && !has_kw_top_level(action, "DEFAULT")
                        {
                            hazards.push(MigrationHazard {
                                severity: "high",
                                rule: "add_column_not_null_no_default",
                                line: action_line,
                                message: "ADD COLUMN ... NOT NULL without DEFAULT fails on populated tables or takes a full-table lock".into(),
                                statement: action_snippet.clone(),
                            });
                        }
                        if has_kw_top_level(action, "REFERENCES") {
                            hazards.push(MigrationHazard {
                                severity: "medium",
                                rule: "add_column_references",
                                line: action_line,
                                message: "ADD COLUMN ... REFERENCES validates existing rows under lock (add a NOT VALID foreign key constraint separately)".into(),
                                statement: action_snippet.clone(),
                            });
                        }
                        if has_kw_pair_top_level(action, "GENERATED", "ALWAYS")
                            && has_kw_top_level(action, "STORED")
                        {
                            hazards.push(MigrationHazard {
                                severity: "high",
                                rule: "add_column_generated_stored",
                                line: action_line,
                                message: "ADD COLUMN ... GENERATED ALWAYS AS (...) STORED rewrites the table and acquires ACCESS EXCLUSIVE".into(),
                                statement: action_snippet,
                            });
                        }
                    }
                }
            }
        }
    }

    hazards
}

// ----------------------------------------------------------------------------- diff-sql

#[derive(Serialize)]
struct DiffSqlReport {
    branch: String,
    against: Option<String>,
    snapshot: Option<String>,
    base_seq: u64,
    head_seq: u64,
    sql: String,
    statements: Vec<String>,
}

fn diff_sql_on(ctx: &mut Ctx, db: &Database, args: &DiffSqlArgs) -> CliResult<Exit> {
    let (base, label) = match (&args.against, &args.snapshot) {
        (Some(other), _) => (DiffBase::Branch(BranchRef::name(other.clone())), format!("branch \"{other}\"")),
        (None, Some(snap)) => (DiffBase::Snapshot(snap.clone()), format!("snapshot \"{snap}\"")),
        (None, None) => (DiffBase::ForkPoint, "fork point".to_string()),
    };
    let diff = db.diff_branch(&args.branch, &base).map_err(|error| {
        let no_fork = base == DiffBase::ForkPoint
            && error.sqlstate == pgarbor::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE;
        let mut cli = CliError::from(error);
        if no_fork {
            cli.hint = Some("pass --against BRANCH or --snapshot LABEL to choose what to compare with".into());
        }
        cli
    })?;

    let mut head_sess = db
        .session(
            &args.branch,
            SessionOptions { application_name: "pgarbor diff-sql".into(), ..SessionOptions::default() },
        )
        .map_err(CliError::from)?;
    let statements_res = emit_diff_ddl(&mut head_sess, &diff.schema);
    head_sess.close();
    let statements = statements_res?;

    let mut out = String::new();
    out.push_str("-- PGArbor diff-sql\n");
    out.push_str(&format!("-- branch: {} (commit {})\n", diff.branch, diff.head_seq));
    out.push_str(&format!("-- base: {label} (commit {})\n", diff.base_seq));
    if statements.is_empty() {
        out.push_str("-- no schema changes\n");
    } else {
        out.push('\n');
        for stmt in &statements {
            out.push_str(stmt);
            out.push('\n');
        }
    }

    if ctx.json {
        ctx.emit_json(&DiffSqlReport {
            branch: diff.branch,
            against: args.against.clone(),
            snapshot: args.snapshot.clone(),
            base_seq: diff.base_seq,
            head_seq: diff.head_seq,
            sql: out,
            statements,
        })?;
    } else {
        use std::io::Write as _;
        ctx.out.write_all(out.as_bytes()).map_err(CliError::from)?;
        ctx.out.flush().map_err(CliError::from)?;
    }
    Ok(Exit::OK)
}

fn split_qualified2(name: &str) -> Option<(&str, &str)> {
    let dot = name.find('.')?;
    let rest = &name[dot + 1..];
    if rest.contains('.') {
        return None;
    }
    Some((&name[..dot], rest))
}

fn split_qualified3(name: &str) -> Option<(&str, &str, &str)> {
    let mut parts = name.splitn(3, '.');
    let a = parts.next()?;
    let b = parts.next()?;
    let c = parts.next()?;
    Some((a, b, c))
}

fn format_qname2(schema: &str, name: &str) -> CliResult<String> {
    Ok(format!("{}.{}", quote_ident(schema)?, quote_ident(name)?))
}

fn format_qname_any(name: &str) -> CliResult<String> {
    if let Some((s, n)) = split_qualified2(name) {
        format_qname2(s, n)
    } else {
        quote_ident(name)
    }
}

fn lookup_rel_oid(s: &mut Session, schema: &str, rel: &str) -> CliResult<Option<u32>> {
    let qs = quote_literal(schema)?;
    let qr = quote_literal(rel)?;
    let rows = text_rows(
        s,
        &format!(
            "SELECT c.oid FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace \
             WHERE n.nspname={qs} AND c.relname={qr} LIMIT 1"
        ),
    )?;
    let Some(first) = rows.first() else { return Ok(None) };
    let oid = required(first, 0)?
        .parse::<u32>()
        .map_err(|_| CliError::internal("invalid relation oid"))?;
    Ok(Some(oid))
}

fn emit_create_table_ddl(s: &mut Session, schema: &str, table: &str, out: &mut Vec<String>) -> CliResult<()> {
    let qname = format_qname2(schema, table)?;
    let Some(oid) = lookup_rel_oid(s, schema, table)? else {
        out.push(format!("-- could not introspect table {qname}"));
        return Ok(());
    };
    let cols = text_rows(
        s,
        &format!(
            "SELECT a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull, \
             pg_get_expr(d.adbin, d.adrelid), a.attidentity, a.attgenerated \
             FROM pg_attribute a \
             LEFT JOIN pg_attrdef d ON d.adrelid=a.attrelid AND d.adnum=a.attnum \
             WHERE a.attrelid={oid} AND a.attnum>0 AND NOT a.attisdropped \
             ORDER BY a.attnum"
        ),
    )?;
    let mut lines = Vec::new();
    for c in &cols {
        let cname = quote_ident(required(c, 0)?)?;
        let ctype = required(c, 1)?;
        let not_null = required(c, 2)? == "t";
        let default = c.get(3).and_then(Option::as_deref);
        let identity = c.get(4).and_then(Option::as_deref).unwrap_or("");
        let generated = c.get(5).and_then(Option::as_deref).unwrap_or("");
        let mut def = format!("    {cname} {ctype}");
        if identity == "a" {
            def.push_str(" GENERATED ALWAYS AS IDENTITY");
        } else if identity == "d" {
            def.push_str(" GENERATED BY DEFAULT AS IDENTITY");
        } else if generated == "s" {
            if let Some(expr) = default {
                def.push_str(&format!(" GENERATED ALWAYS AS ({expr}) STORED"));
            }
        } else if generated == "v" {
            if let Some(expr) = default {
                def.push_str(&format!(" GENERATED ALWAYS AS ({expr}) VIRTUAL"));
            }
        } else if let Some(expr) = default {
            def.push_str(&format!(" DEFAULT {expr}"));
        }
        if not_null && identity.is_empty() {
            def.push_str(" NOT NULL");
        }
        lines.push(def);
    }

    let cons = text_rows(
        s,
        &format!(
            "SELECT conname, pg_get_constraintdef(oid), contype FROM pg_constraint \
             WHERE conrelid={oid} AND contype IN ('p','u','c','f','x') ORDER BY oid"
        ),
    )?;
    let mut post_fks = Vec::new();
    for c in &cons {
        let conname = quote_ident(required(c, 0)?)?;
        let condef = required(c, 1)?;
        let contype = required(c, 2)?;
        if contype == "f" {
            post_fks.push(format!("ALTER TABLE {qname} ADD CONSTRAINT {conname} {condef};"));
        } else {
            lines.push(format!("    CONSTRAINT {conname} {condef}"));
        }
    }

    if lines.is_empty() {
        out.push(format!("CREATE TABLE {qname} ();"));
    } else {
        out.push(format!("CREATE TABLE {qname} (\n{}\n);", lines.join(",\n")));
    }
    out.extend(post_fks);

    // Emit non-constraint indexes on the newly added table.
    let idxs = text_rows(
        s,
        &format!(
            "SELECT pg_get_indexdef(i.indexrelid) FROM pg_index i \
             LEFT JOIN pg_constraint c ON c.conindid=i.indexrelid AND c.contype IN ('p','u','x') \
             WHERE i.indrelid={oid} AND c.oid IS NULL ORDER BY i.indexrelid"
        ),
    )?;
    for idx in idxs {
        out.push(format!("{};", required(&idx, 0)?));
    }
    Ok(())
}

fn emit_add_column_ddl(s: &mut Session, schema: &str, table: &str, col: &str) -> CliResult<String> {
    let qtable = format_qname2(schema, table)?;
    let qcol = quote_ident(col)?;
    let Some(oid) = lookup_rel_oid(s, schema, table)? else {
        return Ok(format!("-- could not introspect column {qtable}.{qcol}"));
    };
    let qc = quote_literal(col)?;
    let rows = text_rows(
        s,
        &format!(
            "SELECT format_type(a.atttypid, a.atttypmod), a.attnotnull, pg_get_expr(d.adbin, d.adrelid) \
             FROM pg_attribute a \
             LEFT JOIN pg_attrdef d ON d.adrelid=a.attrelid AND d.adnum=a.attnum \
             WHERE a.attrelid={oid} AND a.attname={qc} AND NOT a.attisdropped LIMIT 1"
        ),
    )?;
    let Some(r) = rows.first() else {
        return Ok(format!("-- could not introspect column {qtable}.{qcol}"));
    };
    let ty = required(r, 0)?;
    let not_null = required(r, 1)? == "t";
    let default = r.get(2).and_then(Option::as_deref);
    let mut stmt = format!("ALTER TABLE {qtable} ADD COLUMN {qcol} {ty}");
    if let Some(expr) = default {
        stmt.push_str(&format!(" DEFAULT {expr}"));
    }
    if not_null {
        stmt.push_str(" NOT NULL");
    }
    stmt.push(';');
    Ok(stmt)
}

fn parse_arrow_new<'a>(detail: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = detail.strip_prefix(prefix)?;
    let (_, new_val) = rest.split_once(" -> ")?;
    Some(new_val)
}

fn emit_column_modified_ddl(qtable: &str, qcol: &str, details: &[String], out: &mut Vec<String>) {
    for d in details {
        if let Some(new_ty) = parse_arrow_new(d, "type ") {
            out.push(format!("ALTER TABLE {qtable} ALTER COLUMN {qcol} TYPE {new_ty};"));
        } else if d == "NOT NULL added" {
            out.push(format!("ALTER TABLE {qtable} ALTER COLUMN {qcol} SET NOT NULL;"));
        } else if d == "NOT NULL removed" {
            out.push(format!("ALTER TABLE {qtable} ALTER COLUMN {qcol} DROP NOT NULL;"));
        } else if let Some(new_def) = parse_arrow_new(d, "default ") {
            if new_def == "(none)" {
                out.push(format!("ALTER TABLE {qtable} ALTER COLUMN {qcol} DROP DEFAULT;"));
            } else {
                out.push(format!("ALTER TABLE {qtable} ALTER COLUMN {qcol} SET DEFAULT {new_def};"));
            }
        } else if let Some(new_cmt) = parse_arrow_new(d, "comment ") {
            if new_cmt == "(none)" {
                out.push(format!("COMMENT ON COLUMN {qtable}.{qcol} IS NULL;"));
            } else {
                out.push(format!("COMMENT ON COLUMN {qtable}.{qcol} IS {new_cmt};"));
            }
        } else {
            out.push(format!("-- column {qtable}.{qcol}: {d}"));
        }
    }
}

fn emit_sequence_create_ddl(s: &mut Session, schema: &str, name: &str) -> CliResult<String> {
    let qname = format_qname2(schema, name)?;
    let Some(oid) = lookup_rel_oid(s, schema, name)? else {
        return Ok(format!("CREATE SEQUENCE {qname};"));
    };
    let rows = text_rows(
        s,
        &format!(
            "SELECT format_type(seqtypid, NULL), seqstart, seqincrement, seqmin, seqmax, seqcache, seqcycle \
             FROM pg_sequence WHERE seqrelid={oid}"
        ),
    )?;
    let Some(r) = rows.first() else {
        return Ok(format!("CREATE SEQUENCE {qname};"));
    };
    let mut ddl = format!(
        "CREATE SEQUENCE {qname} AS {} START WITH {} INCREMENT BY {} MINVALUE {} MAXVALUE {} CACHE {}",
        required(r, 0)?,
        required(r, 1)?,
        required(r, 2)?,
        required(r, 3)?,
        required(r, 4)?,
        required(r, 5)?
    );
    if required(r, 6)? == "t" {
        ddl.push_str(" CYCLE");
    }
    ddl.push(';');
    Ok(ddl)
}

fn emit_index_ddl(s: &mut Session, schema: &str, name: &str, skip_constraint_backed: bool) -> CliResult<Option<String>> {
    let Some(oid) = lookup_rel_oid(s, schema, name)? else {
        return Ok(Some(format!("-- could not introspect index {}", format_qname2(schema, name)?)));
    };
    if skip_constraint_backed {
        let backed = text_rows(
            s,
            &format!("SELECT 1 FROM pg_constraint WHERE conindid={oid} AND contype IN ('p','u','x') LIMIT 1"),
        )?;
        if !backed.is_empty() {
            return Ok(None);
        }
    }
    let rows = text_rows(s, &format!("SELECT pg_get_indexdef({oid})"))?;
    let Some(r) = rows.first() else { return Ok(None) };
    Ok(Some(format!("{};", required(r, 0)?)))
}

fn emit_constraint_add_ddl(s: &mut Session, schema: &str, table: &str, conname: &str) -> CliResult<String> {
    let qtable = format_qname2(schema, table)?;
    let qcon = quote_ident(conname)?;
    let Some(oid) = lookup_rel_oid(s, schema, table)? else {
        return Ok(format!("-- could not introspect constraint {qtable}.{qcon}"));
    };
    let qcl = quote_literal(conname)?;
    let rows = text_rows(
        s,
        &format!(
            "SELECT pg_get_constraintdef(oid) FROM pg_constraint \
             WHERE conrelid={oid} AND conname={qcl} LIMIT 1"
        ),
    )?;
    let Some(r) = rows.first() else {
        return Ok(format!("-- could not introspect constraint {qtable}.{qcon}"));
    };
    Ok(format!("ALTER TABLE {qtable} ADD CONSTRAINT {qcon} {};", required(r, 0)?))
}

fn emit_view_ddl(s: &mut Session, schema: &str, name: &str, is_mat: bool, replace: bool) -> CliResult<String> {
    let qname = format_qname2(schema, name)?;
    let Some(oid) = lookup_rel_oid(s, schema, name)? else {
        return Ok(format!("-- could not introspect view {qname}"));
    };
    let rows = text_rows(s, &format!("SELECT pg_catalog.pg_get_viewdef({oid}::pg_catalog.oid)"))?;
    let Some(r) = rows.first() else {
        return Ok(format!("-- could not introspect view {qname}"));
    };
    let def = required(r, 0)?;
    let def = def.strip_suffix(';').unwrap_or(def);
    if is_mat {
        Ok(format!("CREATE MATERIALIZED VIEW {qname} AS\n{def};"))
    } else if replace {
        Ok(format!("CREATE OR REPLACE VIEW {qname} AS\n{def};"))
    } else {
        Ok(format!("CREATE VIEW {qname} AS\n{def};"))
    }
}

fn emit_type_create_ddl(s: &mut Session, schema: &str, name: &str) -> CliResult<String> {
    let qname = format_qname2(schema, name)?;
    let qs = quote_literal(schema)?;
    let qn = quote_literal(name)?;
    let rows = text_rows(
        s,
        &format!(
            "SELECT t.oid, t.typtype, format_type(t.typbasetype, t.typtypmod), t.typdefault, t.typnotnull, t.typrelid \
             FROM pg_type t JOIN pg_namespace n ON n.oid=t.typnamespace \
             WHERE n.nspname={qs} AND t.typname={qn} LIMIT 1"
        ),
    )?;
    let Some(r) = rows.first() else {
        return Ok(format!("-- could not introspect type {qname}"));
    };
    let oid = required(r, 0)?;
    let typtype = required(r, 1)?;
    match typtype {
        "e" => {
            let labels = text_rows(s, &format!("SELECT enumlabel FROM pg_enum WHERE enumtypid={oid} ORDER BY enumsortorder"))?;
            let vals = labels
                .iter()
                .map(|l| quote_literal(required(l, 0)?))
                .collect::<CliResult<Vec<_>>>()?;
            Ok(format!("CREATE TYPE {qname} AS ENUM ({});", vals.join(", ")))
        }
        "d" => {
            let base = required(r, 2)?;
            let mut ddl = format!("CREATE DOMAIN {qname} AS {base}");
            if let Some(def) = r.get(3).and_then(Option::as_deref) {
                ddl.push_str(&format!(" DEFAULT {def}"));
            }
            if required(r, 4)? == "t" {
                ddl.push_str(" NOT NULL");
            }
            let checks = text_rows(
                s,
                &format!("SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint WHERE contypid={oid} ORDER BY oid"),
            )?;
            for c in checks {
                let cn = quote_ident(required(&c, 0)?)?;
                ddl.push_str(&format!(" CONSTRAINT {cn} {}", required(&c, 1)?));
            }
            ddl.push(';');
            Ok(ddl)
        }
        "c" => {
            let relid = required(r, 5)?;
            let attrs = text_rows(
                s,
                &format!(
                    "SELECT attname, format_type(atttypid, atttypmod) FROM pg_attribute \
                     WHERE attrelid={relid} AND attnum>0 AND NOT attisdropped ORDER BY attnum"
                ),
            )?;
            let fields = attrs
                .iter()
                .map(|a| Ok(format!("{} {}", quote_ident(required(a, 0)?)?, required(a, 1)?)))
                .collect::<CliResult<Vec<_>>>()?;
            Ok(format!("CREATE TYPE {qname} AS ({});", fields.join(", ")))
        }
        _ => Ok(format!("-- unsupported type kind '{typtype}' for {qname}")),
    }
}

fn emit_function_ddl(s: &mut Session, change: &SchemaChange) -> CliResult<String> {
    let oid = change.address.oid;
    let rows = text_rows(s, &format!("SELECT pg_get_functiondef({oid}::oid)"))?;
    if let Some(r) = rows.first() {
        let def = required(r, 0)?;
        let trimmed = def.trim_end();
        if trimmed.ends_with(';') {
            Ok(trimmed.to_string())
        } else {
            Ok(format!("{trimmed};"))
        }
    } else {
        Ok(format!("-- could not introspect {} {}", change.object_type, change.name))
    }
}

fn emit_diff_ddl(s: &mut Session, changes: &[SchemaChange]) -> CliResult<Vec<String>> {
    // Emit in safe dependency order:
    // 1. schemas/types/domains/sequences/roles added or modified
    // 2. tables added or modified
    // 3. constraints & indexes removed
    // 4. columns removed / added / modified
    // 5. indexes added / modified, constraints added / modified
    // 6. views / matviews / functions / procedures
    // 7. dropped tables / sequences / types / domains / schemas / roles
    let mut out = Vec::new();
    let bucket_of = |c: &SchemaChange| -> u8 {
        match (c.kind, c.object_type) {
            (ChangeKind::Added | ChangeKind::Modified, "schema" | "type" | "domain" | "sequence" | "role") => 1,
            (ChangeKind::Added | ChangeKind::Modified, "table") => 2,
            (ChangeKind::Removed, "constraint") => 3,
            (ChangeKind::Removed, "index") => 4,
            (ChangeKind::Removed, "column") => 5,
            (ChangeKind::Added, "column") => 6,
            (ChangeKind::Modified, "column") => 7,
            (ChangeKind::Added | ChangeKind::Modified, "index") => 8,
            (ChangeKind::Added | ChangeKind::Modified, "constraint") => 9,
            (ChangeKind::Removed, "view" | "materialized view" | "function" | "procedure") => 10,
            (ChangeKind::Added | ChangeKind::Modified, "view" | "materialized view" | "function" | "procedure") => 11,
            (ChangeKind::Removed, "table") => 12,
            (ChangeKind::Removed, "sequence") => 13,
            (ChangeKind::Removed, "type" | "domain") => 14,
            (ChangeKind::Removed, "schema") => 15,
            (ChangeKind::Removed, "role") => 16,
            _ => 17,
        }
    };
    let mut ordered: Vec<&SchemaChange> = changes.iter().collect();
    ordered.sort_by_key(|c| (bucket_of(c), &c.name));

    for ch in ordered {
        match (ch.kind, ch.object_type) {
            (ChangeKind::Added, "schema") => {
                out.push(format!("CREATE SCHEMA {};", quote_ident(&ch.name)?));
            }
            (ChangeKind::Removed, "schema") => {
                out.push(format!("DROP SCHEMA {};", quote_ident(&ch.name)?));
            }
            (ChangeKind::Modified, "schema") => {
                let qn = quote_ident(&ch.name)?;
                for d in &ch.details {
                    if let Some(owner) = parse_arrow_new(d, "owner ") {
                        out.push(format!("ALTER SCHEMA {qn} OWNER TO {};", quote_ident(owner)?));
                    } else if let Some(cmt) = parse_arrow_new(d, "comment ") {
                        if cmt == "(none)" {
                            out.push(format!("COMMENT ON SCHEMA {qn} IS NULL;"));
                        } else {
                            out.push(format!("COMMENT ON SCHEMA {qn} IS {cmt};"));
                        }
                    } else {
                        out.push(format!("-- schema {qn}: {d}"));
                    }
                }
            }
            (ChangeKind::Added, "type" | "domain") => {
                if let Some((sc, nm)) = split_qualified2(&ch.name) {
                    out.push(emit_type_create_ddl(s, sc, nm)?);
                } else {
                    out.push(format!("-- added {} {}", ch.object_type, ch.name));
                }
            }
            (ChangeKind::Removed, "type") => {
                out.push(format!("DROP TYPE {};", format_qname_any(&ch.name)?));
            }
            (ChangeKind::Removed, "domain") => {
                out.push(format!("DROP DOMAIN {};", format_qname_any(&ch.name)?));
            }
            (ChangeKind::Modified, "type" | "domain") => {
                let kw = if ch.object_type == "domain" { "DOMAIN" } else { "TYPE" };
                let qn = format_qname_any(&ch.name)?;
                for d in &ch.details {
                    if let Some(owner) = parse_arrow_new(d, "owner ") {
                        out.push(format!("ALTER {kw} {qn} OWNER TO {};", quote_ident(owner)?));
                    } else if ch.object_type == "domain" && d == "NOT NULL added" {
                        out.push(format!("ALTER DOMAIN {qn} SET NOT NULL;"));
                    } else if ch.object_type == "domain" && d == "NOT NULL removed" {
                        out.push(format!("ALTER DOMAIN {qn} DROP NOT NULL;"));
                    } else if ch.object_type == "domain" && parse_arrow_new(d, "default ").is_some() {
                        if let Some(def) = parse_arrow_new(d, "default ") {
                            if def == "(none)" {
                                out.push(format!("ALTER DOMAIN {qn} DROP DEFAULT;"));
                            } else {
                                out.push(format!("ALTER DOMAIN {qn} SET DEFAULT {def};"));
                            }
                        }
                    } else if let Some(cmt) = parse_arrow_new(d, "comment ") {
                        if cmt == "(none)" {
                            out.push(format!("COMMENT ON {kw} {qn} IS NULL;"));
                        } else {
                            out.push(format!("COMMENT ON {kw} {qn} IS {cmt};"));
                        }
                    } else {
                        out.push(format!("-- {} {qn}: {d}", ch.object_type));
                    }
                }
            }
            (ChangeKind::Added, "sequence") => {
                if let Some((sc, nm)) = split_qualified2(&ch.name) {
                    out.push(emit_sequence_create_ddl(s, sc, nm)?);
                } else {
                    out.push(format!("CREATE SEQUENCE {};", quote_ident(&ch.name)?));
                }
            }
            (ChangeKind::Removed, "sequence") => {
                out.push(format!("DROP SEQUENCE {};", format_qname_any(&ch.name)?));
            }
            (ChangeKind::Modified, "sequence") => {
                let qn = format_qname_any(&ch.name)?;
                let mut opts = Vec::new();
                for d in &ch.details {
                    if let Some(v) = parse_arrow_new(d, "increment ") {
                        opts.push(format!("INCREMENT BY {v}"));
                    } else if let Some(v) = parse_arrow_new(d, "minimum value ") {
                        opts.push(format!("MINVALUE {v}"));
                    } else if let Some(v) = parse_arrow_new(d, "maximum value ") {
                        opts.push(format!("MAXVALUE {v}"));
                    } else if let Some(v) = parse_arrow_new(d, "start ") {
                        opts.push(format!("START WITH {v}"));
                    } else if let Some(v) = parse_arrow_new(d, "cache ") {
                        opts.push(format!("CACHE {v}"));
                    } else if d == "CYCLE added" {
                        opts.push("CYCLE".into());
                    } else if d == "CYCLE removed" {
                        opts.push("NO CYCLE".into());
                    } else if let Some(owner) = parse_arrow_new(d, "owner ") {
                        out.push(format!("ALTER SEQUENCE {qn} OWNER TO {};", quote_ident(owner)?));
                    } else if let Some(cmt) = parse_arrow_new(d, "comment ") {
                        if cmt == "(none)" {
                            out.push(format!("COMMENT ON SEQUENCE {qn} IS NULL;"));
                        } else {
                            out.push(format!("COMMENT ON SEQUENCE {qn} IS {cmt};"));
                        }
                    } else {
                        out.push(format!("-- sequence {qn}: {d}"));
                    }
                }
                if !opts.is_empty() {
                    out.push(format!("ALTER SEQUENCE {qn} {};", opts.join(" ")));
                }
            }
            (ChangeKind::Added, "table") => {
                if let Some((sc, nm)) = split_qualified2(&ch.name) {
                    emit_create_table_ddl(s, sc, nm, &mut out)?;
                } else {
                    out.push(format!("-- added table {}", ch.name));
                }
            }
            (ChangeKind::Removed, "table") => {
                out.push(format!("DROP TABLE {};", format_qname_any(&ch.name)?));
            }
            (ChangeKind::Modified, "table") => {
                let qn = format_qname_any(&ch.name)?;
                for d in &ch.details {
                    if d.starts_with("column ") && (d.ends_with(" added") || d.ends_with(" removed")) {
                        continue; // emitted via dedicated column entries
                    }
                    if let Some(owner) = parse_arrow_new(d, "owner ") {
                        out.push(format!("ALTER TABLE {qn} OWNER TO {};", quote_ident(owner)?));
                    } else if let Some(pers) = parse_arrow_new(d, "persistence ") {
                        if pers == "unlogged" {
                            out.push(format!("ALTER TABLE {qn} SET UNLOGGED;"));
                        } else if pers == "permanent" {
                            out.push(format!("ALTER TABLE {qn} SET LOGGED;"));
                        }
                    } else if let Some(cmt) = parse_arrow_new(d, "comment ") {
                        if cmt == "(none)" {
                            out.push(format!("COMMENT ON TABLE {qn} IS NULL;"));
                        } else {
                            out.push(format!("COMMENT ON TABLE {qn} IS {cmt};"));
                        }
                    } else {
                        out.push(format!("-- table {qn}: {d}"));
                    }
                }
            }
            (ChangeKind::Added, "column") => {
                if let Some((sc, tb, col)) = split_qualified3(&ch.name) {
                    out.push(emit_add_column_ddl(s, sc, tb, col)?);
                } else {
                    out.push(format!("-- added column {}", ch.name));
                }
            }
            (ChangeKind::Removed, "column") => {
                if let Some((sc, tb, col)) = split_qualified3(&ch.name) {
                    out.push(format!(
                        "ALTER TABLE {} DROP COLUMN {};",
                        format_qname2(sc, tb)?,
                        quote_ident(col)?
                    ));
                } else {
                    out.push(format!("-- removed column {}", ch.name));
                }
            }
            (ChangeKind::Modified, "column") => {
                if let Some((sc, tb, col)) = split_qualified3(&ch.name) {
                    emit_column_modified_ddl(&format_qname2(sc, tb)?, &quote_ident(col)?, &ch.details, &mut out);
                } else {
                    out.push(format!("-- modified column {}", ch.name));
                }
            }
            (ChangeKind::Added, "index") => {
                if let Some((sc, nm)) = split_qualified2(&ch.name) {
                    if let Some(ddl) = emit_index_ddl(s, sc, nm, true)? {
                        out.push(ddl);
                    }
                } else {
                    out.push(format!("-- added index {}", ch.name));
                }
            }
            (ChangeKind::Removed, "index") => {
                out.push(format!("DROP INDEX {};", format_qname_any(&ch.name)?));
            }
            (ChangeKind::Modified, "index") => {
                let qn = format_qname_any(&ch.name)?;
                let only_comment = ch.details.iter().all(|d| d.starts_with("comment "));
                if only_comment {
                    for d in &ch.details {
                        if let Some(cmt) = parse_arrow_new(d, "comment ") {
                            if cmt == "(none)" {
                                out.push(format!("COMMENT ON INDEX {qn} IS NULL;"));
                            } else {
                                out.push(format!("COMMENT ON INDEX {qn} IS {cmt};"));
                            }
                        }
                    }
                } else if let Some((sc, nm)) = split_qualified2(&ch.name) {
                    if let Some(ddl) = emit_index_ddl(s, sc, nm, true)? {
                        out.push(format!("DROP INDEX {qn};"));
                        out.push(ddl);
                    } else {
                        out.push(format!("-- index {qn} modified (constraint-backed): {}", ch.details.join("; ")));
                    }
                }
            }
            (ChangeKind::Added, "constraint") => {
                if let Some((sc, tb, cn)) = split_qualified3(&ch.name) {
                    out.push(emit_constraint_add_ddl(s, sc, tb, cn)?);
                } else {
                    out.push(format!("-- added constraint {}", ch.name));
                }
            }
            (ChangeKind::Removed, "constraint") => {
                if let Some((sc, tb, cn)) = split_qualified3(&ch.name) {
                    out.push(format!(
                        "ALTER TABLE {} DROP CONSTRAINT {};",
                        format_qname2(sc, tb)?,
                        quote_ident(cn)?
                    ));
                } else {
                    out.push(format!("-- removed constraint {}", ch.name));
                }
            }
            (ChangeKind::Modified, "constraint") => {
                if let Some((sc, tb, cn)) = split_qualified3(&ch.name) {
                    let qt = format_qname2(sc, tb)?;
                    let qc = quote_ident(cn)?;
                    out.push(format!("ALTER TABLE {qt} DROP CONSTRAINT {qc};"));
                    out.push(emit_constraint_add_ddl(s, sc, tb, cn)?);
                } else {
                    out.push(format!("-- modified constraint {}", ch.name));
                }
            }
            (ChangeKind::Added, "view" | "materialized view") => {
                if let Some((sc, nm)) = split_qualified2(&ch.name) {
                    out.push(emit_view_ddl(s, sc, nm, ch.object_type == "materialized view", false)?);
                }
            }
            (ChangeKind::Removed, "view") => {
                out.push(format!("DROP VIEW {};", format_qname_any(&ch.name)?));
            }
            (ChangeKind::Removed, "materialized view") => {
                out.push(format!("DROP MATERIALIZED VIEW {};", format_qname_any(&ch.name)?));
            }
            (ChangeKind::Modified, "view") => {
                if let Some((sc, nm)) = split_qualified2(&ch.name) {
                    out.push(emit_view_ddl(s, sc, nm, false, true)?);
                }
            }
            (ChangeKind::Modified, "materialized view") => {
                let qn = format_qname_any(&ch.name)?;
                if let Some((sc, nm)) = split_qualified2(&ch.name) {
                    out.push(format!("DROP MATERIALIZED VIEW {qn};"));
                    out.push(emit_view_ddl(s, sc, nm, true, false)?);
                }
            }
            (ChangeKind::Added | ChangeKind::Modified, "function" | "procedure") => {
                out.push(emit_function_ddl(s, ch)?);
            }
            (ChangeKind::Removed, "function") => {
                out.push(format!("DROP FUNCTION {};", ch.name));
            }
            (ChangeKind::Removed, "procedure") => {
                out.push(format!("DROP PROCEDURE {};", ch.name));
            }
            (ChangeKind::Added, "role") => {
                out.push(format!("CREATE ROLE {};", quote_ident(&ch.name)?));
            }
            (ChangeKind::Removed, "role") => {
                out.push(format!("DROP ROLE {};", quote_ident(&ch.name)?));
            }
            (ChangeKind::Modified, "role") => {
                let qn = quote_ident(&ch.name)?;
                let mut attrs = Vec::new();
                for d in &ch.details {
                    match d.as_str() {
                        "SUPERUSER added" => attrs.push("SUPERUSER".into()),
                        "SUPERUSER removed" => attrs.push("NOSUPERUSER".into()),
                        "INHERIT added" => attrs.push("INHERIT".into()),
                        "INHERIT removed" => attrs.push("NOINHERIT".into()),
                        "CREATEROLE added" => attrs.push("CREATEROLE".into()),
                        "CREATEROLE removed" => attrs.push("NOCREATEROLE".into()),
                        "CREATEDB added" => attrs.push("CREATEDB".into()),
                        "CREATEDB removed" => attrs.push("NOCREATEDB".into()),
                        "LOGIN added" => attrs.push("LOGIN".into()),
                        "LOGIN removed" => attrs.push("NOLOGIN".into()),
                        "REPLICATION added" => attrs.push("REPLICATION".into()),
                        "REPLICATION removed" => attrs.push("NOREPLICATION".into()),
                        "BYPASSRLS added" => attrs.push("BYPASSRLS".into()),
                        "BYPASSRLS removed" => attrs.push("NOBYPASSRLS".into()),
                        other => {
                            if let Some(lim) = parse_arrow_new(other, "connection limit ") {
                                attrs.push(format!("CONNECTION LIMIT {lim}"));
                            } else {
                                out.push(format!("-- role {qn}: {other}"));
                            }
                        }
                    }
                }
                if !attrs.is_empty() {
                    out.push(format!("ALTER ROLE {qn} {};", attrs.join(" ")));
                }
            }
            _ => {
                let kind_word = match ch.kind {
                    ChangeKind::Added => "added",
                    ChangeKind::Removed => "removed",
                    ChangeKind::Modified => "modified",
                };
                if ch.details.is_empty() {
                    out.push(format!("-- {kind_word} {} {}", ch.object_type, ch.name));
                } else {
                    out.push(format!("-- {kind_word} {} {}: {}", ch.object_type, ch.name, ch.details.join("; ")));
                }
            }
        }
    }
    Ok(out)
}

// ----------------------------------------------------------------------------- plan-diff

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
struct PlanDiffEntry {
    statement: String,
    branch_a: Option<ParsedPlan>,
    branch_b: Option<ParsedPlan>,
    error_a: Option<String>,
    error_b: Option<String>,
    shape_changed: bool,
    cost_ratio: Option<f64>,
    time_ratio: Option<f64>,
    regressed: bool,
    flags: Vec<String>,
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

fn load_sql_arg(arg: &str) -> CliResult<String> {
    let p = Path::new(arg);
    if p.is_file() {
        return std::fs::read_to_string(p)
            .map_err(|e| CliError::io(&format!("could not read {}", p.display()), &e));
    }
    if arg.ends_with(".sql") && !arg.chars().any(char::is_whitespace) {
        return Err(CliError::not_found(format!("SQL file \"{arg}\" does not exist")));
    }
    Ok(arg.to_string())
}

fn plan_diff_on(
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
        if let Some(after) = s.strip_prefix(op) {
            if after.is_empty() || matches!(after.as_bytes()[0], b' ' | b'(') {
                return Some(op);
            }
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

fn compare_plans(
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
        if let (Some(ca), Some(cb)) = (a.total_cost, b.total_cost) {
            if ca > 0.0 {
                let ratio = cb / ca;
                cost_ratio = Some(ratio);
                if ratio > REGRESSION_RATIO {
                    regressed = true;
                    flags.push(format!("estimated cost increased {ratio:.2}x ({ca:.2} -> {cb:.2})"));
                }
            }
        }
        if analyze {
            if let (Some(ta), Some(tb)) = (a.execution_time_ms, b.execution_time_ms) {
                if ta > 0.0 {
                    let ratio = tb / ta;
                    time_ratio = Some(ratio);
                    if ratio > REGRESSION_RATIO {
                        regressed = true;
                        flags.push(format!("actual time increased {ratio:.2}x ({ta:.3} ms -> {tb:.3} ms)"));
                    }
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hazard_scanner_catches_all_rules_and_ignores_comments_and_strings() {
        let sql = "
            -- DROP TABLE ignored_comment;
            /* TRUNCATE ignored_block; /* nested VACUUM FULL ignored; */ still ignored */
            INSERT INTO notes VALUES ('DROP TABLE ignored_str; ALTER TABLE x DROP COLUMN y');
            INSERT INTO notes VALUES ($$CLUSTER ignored_dollar;$$);
            INSERT INTO notes VALUES (E'it\\'s; DROP TABLE ignored_esc');
            CREATE TABLE t (\"drop\" int);
            DROP TABLE old_users;
            TRUNCATE sessions;
            ALTER TABLE users DROP COLUMN legacy_email;
            ALTER TABLE users DROP IF EXISTS old_flag;
            ALTER TABLE users DROP CONSTRAINT u_chk;
            ALTER TABLE users ALTER COLUMN age TYPE bigint;
            ALTER TABLE users ADD COLUMN role text NOT NULL;
            ALTER TABLE users ADD COLUMN status text NOT NULL DEFAULT 'active';
            ALTER TABLE users ADD COLUMN checked int CHECK (checked IS NOT NULL);
            ALTER TABLE users ALTER COLUMN bio SET NOT NULL;
            CREATE INDEX idx_users_name ON users (name);
            CREATE UNIQUE INDEX CONCURRENTLY idx_users_email ON users (email);
            ALTER TABLE orders ADD CONSTRAINT fk_user FOREIGN KEY (user_id) REFERENCES users (id);
            ALTER TABLE orders ADD CONSTRAINT fk_org FOREIGN KEY (org_id) REFERENCES orgs (id) NOT VALID;
            VACUUM FULL users;
            VACUUM (ANALYZE, FULL) users;
            VACUUM (FULL FALSE) users;
            CLUSTER users USING idx_users_name;
        ";
        let rules: Vec<(&str, &str)> = analyze_migration_hazards(sql)
            .into_iter()
            .map(|h| (h.rule, h.severity))
            .collect();
        assert_eq!(
            rules,
            vec![
                ("drop_table", "high"),
                ("truncate", "high"),
                ("drop_column", "high"),
                ("drop_column", "high"),
                ("alter_column_type", "high"),
                ("add_column_not_null_no_default", "high"),
                ("set_not_null", "medium"),
                ("create_index_non_concurrent", "medium"),
                ("add_foreign_key_without_not_valid", "medium"),
                ("vacuum_full", "high"),
                ("vacuum_full", "high"),
                ("cluster", "high"),
            ]
        );
    }

    #[test]
    fn hazard_scanner_splits_multi_action_alter_table() {
        let sql = "alter table items add column a int not null, alter column b set data type text, drop column c;";
        let rules: Vec<&str> = analyze_migration_hazards(sql).into_iter().map(|h| h.rule).collect();
        assert_eq!(rules, vec!["add_column_not_null_no_default", "alter_column_type", "drop_column"]);
    }

    #[test]
    fn hazard_scanner_catches_extra_ddl_and_vacuum_bool_variants() {
        let sql = "
            DROP SCHEMA legacy CASCADE;
            DROP SCHEMA empty_only;
            DROP INDEX idx_old;
            DROP INDEX CONCURRENTLY idx_safe;
            ALTER TABLE orders ADD COLUMN buyer_id int REFERENCES users(id);
            ALTER TABLE orders ADD COLUMN total_cents int GENERATED ALWAYS AS (qty * price) STORED;
            VACUUM (FULL 0) users;
            VACUUM (FULL 'false') users;
            VACUUM (FULL 'on') users;
        ";
        let rules: Vec<(&str, &str)> = analyze_migration_hazards(sql)
            .into_iter()
            .map(|h| (h.rule, h.severity))
            .collect();
        assert_eq!(
            rules,
            vec![
                ("drop_schema_cascade", "high"),
                ("drop_index_non_concurrent", "medium"),
                ("add_column_references", "medium"),
                ("add_column_generated_stored", "high"),
                ("vacuum_full", "high"),
            ]
        );
    }

    #[test]
    fn unique_scratch_names_never_collide() {
        let a = unique_scratch_name();
        let b = unique_scratch_name();
        assert_ne!(a, b);
    }

    #[test]
    fn extract_dml_tables_finds_data_only_targets() {
        let sql = "DELETE FROM users WHERE id = 1; UPDATE app.orders SET x = 1; INSERT INTO events VALUES (1); TRUNCATE TABLE sessions;";
        let found: Vec<String> = extract_dml_tables(sql).into_iter().collect();
        assert_eq!(found, vec!["app.orders", "public.events", "public.sessions", "public.users"]);
    }

    #[test]
    fn plan_parser_and_regression_detection() {
        let a_lines = vec![
            "Index Scan using users_pkey on users  (cost=0.15..8.17 rows=1 width=36) (actual time=0.012..0.015 rows=1 loops=1)".to_string(),
            "  Index Cond: (id = 42)".to_string(),
            "Execution Time: 0.040 ms".to_string(),
        ];
        let b_lines = vec![
            "Seq Scan on users  (cost=0.00..25.00 rows=1 width=36) (actual time=0.100..0.120 rows=1 loops=1)".to_string(),
            "  Filter: (id = 42)".to_string(),
            "Execution Time: 0.250 ms".to_string(),
        ];
        let pa = parse_plan_text(&a_lines);
        let pb = parse_plan_text(&b_lines);
        assert_eq!(pa.operators, vec!["Index Scan"]);
        assert_eq!(pa.total_cost, Some(8.17));
        assert_eq!(pa.execution_time_ms, Some(0.040));
        assert_eq!(pb.operators, vec!["Seq Scan"]);
        assert_eq!(pb.total_cost, Some(25.0));
        assert_eq!(pb.execution_time_ms, Some(0.250));

        let entry = compare_plans("SELECT * FROM users WHERE id = 42", Some(pa), None, Some(pb), None, true);
        assert!(entry.shape_changed);
        assert!(entry.regressed);
        assert!(entry.cost_ratio.is_some_and(|r| r > 3.0));
        assert!(entry.time_ratio.is_some_and(|r| r > 6.0));
        assert!(entry.flags.iter().any(|f| f.contains("scan regression")));
    }
}
