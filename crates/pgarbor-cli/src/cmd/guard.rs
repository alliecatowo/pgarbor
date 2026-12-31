//! `pgarbor guard check <SQL|FILE>`: comment- and string-literal-aware SQL firewall that
//! enforces policy flags, optional TOML policy files, and live `EXPLAIN (FORMAT JSON)` row limits.
use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::Path;

use pgarbor::SessionOptions;
use serde::Serialize;

use crate::cli::{GuardCheckArgs, GuardCommand, TargetFlags};
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::open::{open_database, OpenSpec};
use crate::paths::{bind_branch, resolve_target};
use crate::table::{self, Table};

#[path = "guard_cycle.rs"]
mod guard_cycle;
#[path = "guard_rules.rs"]
mod guard_rules;
use guard_rules::{
    check_lexer_desync_stmt, check_unbounded_dml_in_at, compute_paren_ends,
    dotted_ident_chain, explain_analyzed_body, extract_referenced_tables,
    has_opaque_cte_clause_at, has_top_level_kw, is_explainable_verb, main_verb_index,
    match_mask_rule, opaque_dml_message, slice_offset, snippet_of, table_matches_deny,
};

#[derive(Debug, Clone, Default)]
struct GuardPolicy {
    block_unbounded_dml: bool, block_ddl: bool, block_truncate: bool, block_drop: bool,
    max_estimated_rows: Option<u64>, deny_tables: BTreeSet<String>, mask_columns: BTreeSet<String>,
}
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct GuardViolation { statement_index: usize, line: usize, rule: &'static str, severity: &'static str, message: String, statement: String }
#[derive(Debug, Clone, Serialize)]
struct PlanEstimate { statement_index: usize, plan_rows: f64, total_cost: Option<f64> }
#[derive(Debug, Clone, Serialize)]
struct GuardReport {
    ok: bool, statements_checked: usize, violations: Vec<GuardViolation>, warnings: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    plans: Vec<PlanEstimate>,
}
pub fn run(ctx: &mut Ctx, cmd: &GuardCommand) -> CliResult<Exit> { match cmd { GuardCommand::Check(args) => run_check(ctx, args) } }

fn run_check(ctx: &mut Ctx, args: &GuardCheckArgs) -> CliResult<Exit> {
    let mut policy = match &args.policy {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|e| CliError::io(&format!("could not read policy {}", path.display()), &e))?;
            parse_policy_toml(&text)?
        }
        None => GuardPolicy::default(),
    };
    merge_cli_policy(&mut policy, args);

    let sql = read_sql_input(&args.target)?;
    let report = check_sql(&sql, &policy, args.db.as_deref(), args.branch.as_deref())?;

    if ctx.json {
        ctx.emit_json(&report)?;
    } else if report.violations.is_empty() {
        ctx.out_line(&format!("guard: ok ({} statement(s) checked)", report.statements_checked));
        for w in &report.warnings {
            ctx.info(&format!("warning: {w}"));
        }
    } else {
        let mut table = Table {
            headers: vec!["stmt".into(), "line".into(), "rule".into(), "severity".into(), "message".into()],
            right_align: vec![true, true, false, false, false],
            ..Table::default()
        };
        for v in &report.violations {
            table.rows.push(vec![
                Some(v.statement_index.to_string()),
                Some(v.line.to_string()),
                Some(v.rule.to_string()),
                Some(v.severity.to_string()),
                Some(v.message.clone()),
            ]);
        }
        let rendered = table::render_aligned(&table, false)?;
        ctx.out_line(&rendered);
        for w in &report.warnings {
            ctx.info(&format!("warning: {w}"));
        }
        ctx.out_line(&format!("guard: REFUSED ({} violation(s))", report.violations.len()));
    }

    Ok(if report.ok { Exit::OK } else { Exit::REFUSED })
}

const MAX_STDIN_BYTES: u64 = 16 * 1024 * 1024;

fn read_sql_input(target: &str) -> CliResult<String> {
    if target == "-" {
        let mut buf = Vec::new();
        std::io::stdin().take(MAX_STDIN_BYTES + 1).read_to_end(&mut buf)
            .map_err(|e| CliError::io("could not read SQL from stdin", &e))?;
        if buf.len() as u64 > MAX_STDIN_BYTES {
            return Err(CliError::usage(format!("SQL input from stdin exceeds {MAX_STDIN_BYTES} bytes")));
        }
        return String::from_utf8(buf).map_err(|e| CliError::data(format!("stdin SQL is not valid UTF-8: {e}")));
    }
    let path = Path::new(target);
    if path.is_file() {
        let mut buf = Vec::new();
        std::fs::File::open(path).and_then(|f| f.take(MAX_STDIN_BYTES + 1).read_to_end(&mut buf))
            .map_err(|e| CliError::io(&format!("could not read SQL file {}", path.display()), &e))?;
        if buf.len() as u64 > MAX_STDIN_BYTES {
            return Err(CliError::usage(format!("SQL file {} exceeds {MAX_STDIN_BYTES} bytes", path.display())));
        }
        return String::from_utf8(buf).map_err(|e| CliError::data(format!("SQL file {} is not valid UTF-8: {e}", path.display())));
    }
    Ok(target.to_string())
}

fn merge_cli_policy(policy: &mut GuardPolicy, args: &GuardCheckArgs) {
    policy.block_unbounded_dml |= args.block_unbounded_dml;
    policy.block_ddl |= args.block_ddl;
    policy.block_truncate |= args.block_truncate;
    policy.block_drop |= args.block_drop;
    if let Some(limit) = args.max_estimated_rows { policy.max_estimated_rows = Some(limit); }
    for tbl in &args.deny_tables { let n = normalize_ident_name(tbl); if !n.is_empty() { policy.deny_tables.insert(n); } }
    for col in &args.mask_columns { let n = normalize_ident_name(col); if !n.is_empty() { policy.mask_columns.insert(n); } }
}

fn normalize_ident_name(raw: &str) -> String {
    raw.trim().split('.').map(|p| p.trim().trim_matches('"').to_ascii_lowercase()).filter(|p| !p.is_empty()).collect::<Vec<_>>().join(".")
}

fn parse_policy_toml(text: &str) -> CliResult<GuardPolicy> {
    let doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e| CliError::data(format!("invalid guard policy TOML: {e}")))?;
    let table: &dyn toml_edit::TableLike = doc
        .get("guard")
        .and_then(|item| item.as_table_like())
        .unwrap_or_else(|| doc.as_table());

        let mut policy = GuardPolicy::default();
        let req_bool = |v: &toml_edit::Item, k: &str| v.as_bool().ok_or_else(|| CliError::data(format!("policy key '{k}' must be a boolean")));
        if let Some(v) = table.get("block_unbounded_dml") { policy.block_unbounded_dml = req_bool(v, "block_unbounded_dml")?; }
        if let Some(v) = table.get("block_ddl") { policy.block_ddl = req_bool(v, "block_ddl")?; }
        if let Some(v) = table.get("block_truncate") { policy.block_truncate = req_bool(v, "block_truncate")?; }
        if let Some(v) = table.get("block_drop") { policy.block_drop = req_bool(v, "block_drop")?; }
        if let Some(v) = table.get("max_estimated_rows") {
            let n = v.as_integer().ok_or_else(|| CliError::data("policy key 'max_estimated_rows' must be an integer"))?;
            if n < 0 { return Err(CliError::data("policy key 'max_estimated_rows' must be non-negative")); }
            policy.max_estimated_rows = Some(n as u64);
        }
        if let Some(v) = table.get("deny_tables") { policy.deny_tables = parse_string_list(v, "deny_tables")?; }
        if let Some(v) = table.get("mask_columns") { policy.mask_columns = parse_string_list(v, "mask_columns")?; }
        Ok(policy)
}

fn parse_string_list(item: &toml_edit::Item, key: &str) -> CliResult<BTreeSet<String>> {
    let arr = item.as_array().ok_or_else(|| CliError::data(format!("policy key '{key}' must be an array of strings")))?;
    let mut set = BTreeSet::new();
    for val in arr {
        let s = val.as_str().ok_or_else(|| CliError::data(format!("policy key '{key}' must contain only strings")))?;
        let norm = normalize_ident_name(s);
        if !norm.is_empty() { set.insert(norm); }
    }
    Ok(set)
}

// ----------------------------------------------------------------------------- SQL lexer

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokKind { Word(String), Ident(String), StringLit(String), EscStringLit, UnicodeEscape, LParen, RParen, Dot, Comma, Semi, Other(char) }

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

    fn ident_lower(&self) -> Option<String> {
        match &self.kind {
            TokKind::Word(w) => Some(w.to_ascii_lowercase()),
            TokKind::Ident(s) => Some(s.to_ascii_lowercase()),
            _ => None,
        }
    }
}

fn dollar_tag_at(bytes: &[u8], pos: usize) -> Option<usize> {
    if bytes.get(pos) != Some(&b'$') { return None; }
    let mut i = pos + 1;
    if bytes.get(i) == Some(&b'$') { return Some(i + 1); }
    if bytes.get(i).is_some_and(|&b| b.is_ascii_alphabetic() || b == b'_' || b >= 0x80) {
        i += 1;
        while bytes.get(i).is_some_and(|&b| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80) { i += 1; }
        if bytes.get(i) == Some(&b'$') { return Some(i + 1); }
    }
    None
}

fn str_continuation(bytes: &[u8], from: usize) -> Option<(usize, usize)> {
    let (mut i, mut nl, mut lines) = (from, false, 0usize);
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => { nl = true; lines += 1; i += 1; }
            b'\r' => { nl = true; i += 1; }
            b' ' | b'\t' | 0x0b | 0x0c => i += 1,
            b'-' if bytes.get(i + 1) == Some(&b'-') => { i += 2; while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' { i += 1; } }
            b'\'' => return nl.then_some((i, lines)),
            _ => return None,
        }
    }
    None
}

fn is_ident_prev(bytes: &[u8], i: usize) -> bool {
    i.checked_sub(1).and_then(|p| bytes.get(p)).is_some_and(|p| p.is_ascii_alphanumeric() || *p == b'_' || *p == b'$' || *p >= 0x80)
}

fn lex_sql(sql: &str) -> Vec<Tok> {
    let bytes = sql.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut line = 1usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            if b == b'\n' || (b == b'\r' && bytes.get(i + 1) != Some(&b'\n')) {
                line += 1;
            }
            i += 1;
            continue;
        }
        // Line comment: -- ... \n or \r (matching PG 18.7 scan.l)
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') { i += 2; while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' { i += 1; } continue; }
        // Nested block comment: /* ... */
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2; let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'\n' { line += 1; i += 1; }
                else if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') { depth += 1; i += 2; }
                else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') { depth -= 1; i += 2; }
                else { i += 1; }
            }
            continue;
        }
        // U&"..." / U&'...' unicode-escaped identifiers and strings (rejected by check_sql).
        if matches!(b, b'U' | b'u') && bytes.get(i + 1) == Some(&b'&') && matches!(bytes.get(i + 2), Some(b'"' | b'\'')) && !is_ident_prev(bytes, i) {
            let (q, start, start_line) = (bytes[i + 2], i, line); i += 3;
            while i < bytes.len() {
                if bytes[i] == q { i += 1; if bytes.get(i) == Some(&q) { i += 1; } else { break; } }
                else { if bytes[i] == b'\n' { line += 1; } i += 1; }
            }
            out.push(Tok { kind: TokKind::UnicodeEscape, line: start_line, start, end: i });
            continue;
        }
        // E'...' escaped string literal with newline-separated continuations.
        if matches!(b, b'E' | b'e') && bytes.get(i + 1) == Some(&b'\'') && !is_ident_prev(bytes, i) {
            let (start, start_line) = (i, line); i += 2;
            loop {
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 1;
                        if let Some(ch) = sql.get(i..).and_then(|s| s.chars().next()) {
                            if ch == '\n' { line += 1; }
                            i += ch.len_utf8();
                        }
                    }
                    else if bytes[i] == b'\'' { i += 1; if bytes.get(i) == Some(&b'\'') { i += 1; } else { break; } }
                    else { if bytes[i] == b'\n' { line += 1; } i += 1; }
                }
                if let Some((next_q, add_lines)) = str_continuation(bytes, i) { line += add_lines; i = next_q + 1; } else { break; }
            }
            out.push(Tok { kind: TokKind::EscStringLit, line: start_line, start, end: i });
            continue;
        }
        // Single-quoted string literal
        if b == b'\'' {
            let (start, start_line, mut raw) = (i, line, Vec::new()); i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\'' { i += 1; if bytes.get(i) == Some(&b'\'') { raw.push(b'\''); i += 1; } else { break; } }
                else { if bytes[i] == b'\n' { line += 1; } raw.push(bytes[i]); i += 1; }
            }
            out.push(Tok { kind: TokKind::StringLit(String::from_utf8_lossy(&raw).into_owned()), line: start_line, start, end: i });
            continue;
        }
        // Dollar-quoted string literal
        if b == b'$'
            && let Some(tag_end) = dollar_tag_at(bytes, i)
        {
            let (tag, start, start_line) = (&bytes[i..tag_end], i, line); i = tag_end;
            let body_start = i;
            let mut body_end = bytes.len();
            while i < bytes.len() {
                if bytes[i..].starts_with(tag) { body_end = i; i += tag.len(); break; }
                if bytes[i] == b'\n' { line += 1; }
                i += 1;
            }
            let val = String::from_utf8_lossy(&bytes[body_start..body_end]).into_owned();
            out.push(Tok { kind: TokKind::StringLit(val), line: start_line, start, end: i });
            continue;
        }
        // Double-quoted identifier
        if b == b'"' {
            let (start, start_line, mut ident) = (i, line, String::new()); i += 1;
            while i < bytes.len() {
                if bytes[i] == b'"' { i += 1; if bytes.get(i) == Some(&b'"') { ident.push('"'); i += 1; } else { break; } }
                else {
                    if bytes[i] == b'\n' { line += 1; }
                    if let Some(ch) = sql[i..].chars().next() { ident.push(ch); i += ch.len_utf8(); } else { i += 1; }
                }
            }
            out.push(Tok { kind: TokKind::Ident(ident), line: start_line, start, end: i });
            continue;
        }
        let start = i;
        let start_line = line;
        let single = |kind| Tok { kind, line: start_line, start, end: start + 1 };
        match b {
            b'(' => { i += 1; out.push(single(TokKind::LParen)); }
            b')' => { i += 1; out.push(single(TokKind::RParen)); }
            b'.' => { i += 1; out.push(single(TokKind::Dot)); }
            b',' => { i += 1; out.push(single(TokKind::Comma)); }
            b';' => { i += 1; out.push(single(TokKind::Semi)); }
            _ if b >= 0x80 || b.is_ascii_alphabetic() || b == b'_' => {
                let ch = sql[i..].chars().next();
                if let Some(ch) = ch.filter(|c| c.is_alphabetic() || *c == '_') {
                    i += ch.len_utf8();
                    while let Some(nc) = sql[i..].chars().next().filter(|c| c.is_alphanumeric() || *c == '_' || *c == '$') { i += nc.len_utf8(); }
                    out.push(Tok { kind: TokKind::Word(sql[start..i].to_ascii_uppercase()), line: start_line, start, end: i });
                } else {
                    i += ch.map_or(1, char::len_utf8);
                    out.push(Tok { kind: TokKind::Other(ch.unwrap_or('\0')), line: start_line, start, end: i });
                }
            }
            _ => { i += 1; out.push(single(TokKind::Other(b as char))); }
        }
    }
    out
}

fn split_statements(tokens: &[Tok]) -> Vec<&[Tok]> {
    let (mut stmts, mut start) = (Vec::new(), 0usize);
    for (idx, tok) in tokens.iter().enumerate() {
        if tok.kind == TokKind::Semi {
            if start < idx { stmts.push(&tokens[start..idx]); }
            start = idx + 1;
        }
    }
    if start < tokens.len() { stmts.push(&tokens[start..]); }
    stmts
}

fn skip_parens(tokens: &[Tok], open: usize) -> usize {
    let (mut i, mut depth) = (open + 1, 1usize);
    while i < tokens.len() && depth > 0 {
        match tokens[i].kind { TokKind::LParen => depth += 1, TokKind::RParen => depth -= 1, _ => {} }
        i += 1;
    }
    i
}

fn check_sql(
    sql: &str,
    policy: &GuardPolicy,
    db_path: Option<&Path>,
    branch: Option<&str>,
) -> CliResult<GuardReport> {
    let tokens = lex_sql(sql);
    let stmts = split_statements(&tokens);
    let mut violations = Vec::new();
    let mut warnings = Vec::new();
    let mut plans = Vec::new();

    for (idx, stmt_tokens) in stmts.iter().enumerate() {
        let stmt_idx = idx + 1;
        let line = stmt_tokens.first().map(|t| t.line).unwrap_or(1);
        let snippet = snippet_of(sql, stmt_tokens);
        let paren_ends = compute_paren_ends(stmt_tokens);
        let verb_idx = main_verb_index(stmt_tokens, 0, &paren_ends).unwrap_or(0);
        let verb = match &stmt_tokens[verb_idx].kind { TokKind::Word(w) => w.as_str(), _ => "" };
        let push_v = |vs: &mut Vec<GuardViolation>, rule: &'static str, msg: String| {
            vs.push(GuardViolation { statement_index: stmt_idx, line, rule, severity: "high", message: msg, statement: snippet.clone() });
        };
        if stmt_tokens.iter().any(|t| t.kind == TokKind::UnicodeEscape) {
            push_v(&mut violations, "unicode_escape", "unicode-escaped identifier or string literal is rejected for safety".into());
            continue;
        }
        if let Some(msg) = check_lexer_desync_stmt(stmt_tokens) {
            push_v(&mut violations, "lexer_safety", msg.into());
        }
        let explain_body = explain_analyzed_body(stmt_tokens);
        let explain_verb_idx = explain_body.and_then(|b| main_verb_index(b, slice_offset(stmt_tokens, b), &paren_ends));
        let explain_verb = explain_body.and_then(|b| match &b.get(explain_verb_idx.unwrap_or(0))?.kind { TokKind::Word(w) => Some(w.as_str()), _ => None });
        let is_opaque_verb = |v: &str| matches!(v, "DO" | "CALL" | "PREPARE" | "EXECUTE" | "SEARCH" | "CYCLE");
        let opaque_verb = is_opaque_verb(verb).then_some(verb)
            .or_else(|| explain_verb.filter(|v| is_opaque_verb(v)))
            .or_else(|| has_opaque_cte_clause_at(stmt_tokens, 0, 0, &paren_ends));
        let is_opaque = opaque_verb.is_some();
        let opaque_label = opaque_verb.unwrap_or(verb);
        if policy.block_truncate && (verb == "TRUNCATE" || explain_verb == Some("TRUNCATE") || is_opaque) {
            push_v(&mut violations, "block_truncate", opaque_dml_message(opaque_label, "block_truncate"));
        }
        if policy.block_drop && (verb == "DROP" || explain_verb == Some("DROP") || is_opaque) {
            push_v(&mut violations, "block_drop", opaque_dml_message(opaque_label, "block_drop"));
        }
        let is_ddl_verb = |v: &str| matches!(v,
            "CREATE" | "ALTER" | "DROP" | "TRUNCATE" | "GRANT" | "REVOKE" | "COMMENT" | "RENAME"
            | "REINDEX" | "CLUSTER" | "SET" | "COPY" | "VACUUM" | "ANALYZE" | "ANALYSE" | "REFRESH" | "SECURITY"
            | "REASSIGN" | "IMPORT" | "RESET" | "DISCARD" | "LOCK" | "LOAD" | "CHECKPOINT"
            | "DO" | "CALL" | "PREPARE" | "EXECUTE");
        let select_into = (verb == "SELECT" && has_top_level_kw(stmt_tokens, verb_idx + 1, "INTO"))
            || (explain_verb == Some("SELECT") && explain_body.is_some_and(|b| has_top_level_kw(b, explain_verb_idx.unwrap_or(0) + 1, "INTO")));
        let explain_ddl = explain_verb.filter(|v| is_ddl_verb(v));
        if policy.block_ddl && (is_opaque || is_ddl_verb(verb) || explain_ddl.is_some() || select_into) {
            let label = if select_into { "SELECT INTO" } else { opaque_verb.or(explain_ddl).unwrap_or(verb) };
            push_v(&mut violations, "block_ddl", opaque_dml_message(label, "block_ddl"));
        }
        if policy.block_unbounded_dml {
            let mut hits = Vec::new();
            check_unbounded_dml_in_at(stmt_tokens, 0, 0, &paren_ends, &mut hits);
            let mut emitted = BTreeSet::new();
            if let Some(label) = opaque_verb
                && !hits.iter().any(|(_, v)| *v == label)
            {
                emitted.insert((line, label));
                push_v(&mut violations, "block_unbounded_dml", opaque_dml_message(label, "block_unbounded_dml"));
            }
            for (dline, dverb) in hits {
                if !emitted.insert((dline, dverb)) {
                    continue;
                }
                let message = if matches!(dverb, "SEARCH" | "CYCLE" | "CTE_DEPTH_LIMIT" | "UNCLOSED_PAREN") {
                    opaque_dml_message(dverb, "block_unbounded_dml")
                } else {
                    format!("{dverb} without a top-level WHERE clause is blocked by policy")
                };
                violations.push(GuardViolation {
                    statement_index: stmt_idx, line: dline, rule: "block_unbounded_dml", severity: "high",
                    message, statement: snippet.clone(),
                });
            }
        }
        let (table_refs, aliases) = extract_referenced_tables(stmt_tokens);
        if !policy.deny_tables.is_empty() {
            let mut reported = BTreeSet::new();
            for (tbl, _, _) in &table_refs {
                if let Some(matched) = policy.deny_tables.iter().find(|d| table_matches_deny(tbl, d))
                    && reported.insert(tbl.clone())
                {
                    push_v(&mut violations, "deny_table", format!("access to denied table '{tbl}' (rule: '{matched}')"));
                }
            }
        }
        if !policy.mask_columns.is_empty() {
            let mut table_tok_positions = BTreeSet::new();
            for (_, s, e) in &table_refs { for p in *s..*e { table_tok_positions.insert(p); } }
            let mut reported_cols = BTreeSet::new();
            for (pos, tok) in stmt_tokens.iter().enumerate() {
                if table_tok_positions.contains(&pos) || stmt_tokens.get(pos + 1).is_some_and(|t| t.kind == TokKind::Dot) { continue; }
                let chain = dotted_ident_chain(stmt_tokens, pos);
                let resolved_chain = if chain.len() == 2 {
                    aliases.get(&chain[0]).map(|t| t.split('.').map(str::to_string).chain(std::iter::once(chain[1].clone())).collect::<Vec<_>>())
                } else { None };
                let matched_rule = match_mask_rule(&chain, &policy.mask_columns)
                    .or_else(|| resolved_chain.as_deref().and_then(|rc| match_mask_rule(rc, &policy.mask_columns)))
                    .or_else(|| (chain.len() == 1).then(|| table_refs.iter().find_map(|(tbl, _, _)| {
                        let full: Vec<String> = tbl.split('.').map(str::to_string).chain(std::iter::once(chain[0].clone())).collect();
                        match_mask_rule(&full, &policy.mask_columns)
                    })).flatten());
                if let Some(rule) = matched_rule {
                    let full = chain.join(".");
                    if reported_cols.insert(full.clone()) {
                        violations.push(GuardViolation {
                            statement_index: stmt_idx, line: tok.line, rule: "mask_column", severity: "medium",
                            message: format!("reference to masked column '{full}' (rule: '{rule}') requires masking or omission"), statement: snippet.clone(),
                        });
                    }
                }
            }
        }
    }

    if let (Some(db), Some(max_rows)) = (db_path, policy.max_estimated_rows) {
        let target = resolve_target(
            Some(db),
            &TargetFlags {
                db: Some(db.to_path_buf()),
                branch: branch.map(str::to_string),
                handle: None,
            },
        )?;
        let opened = open_database(&target.db_path, &OpenSpec::read_only())?;
        let explain_res = (|| -> CliResult<()> {
            let bound = bind_branch(&opened, &target)?;
            let mut session = opened
                .session(
                    &bound,
                    SessionOptions {
                        application_name: "pgarbor guard".into(),
                        ..SessionOptions::default()
                    },
                )
                .map_err(CliError::from)?;
            for (idx, stmt_tokens) in stmts.iter().enumerate() {
                let paren_ends = compute_paren_ends(stmt_tokens);
                let verb_idx = main_verb_index(stmt_tokens, 0, &paren_ends).unwrap_or(0);
                let verb = match &stmt_tokens[verb_idx].kind {
                    TokKind::Word(w) => w.as_str(),
                    _ => "",
                };
                if !is_explainable_verb(verb) {
                    continue;
                }
                let (Some(first), Some(last)) = (stmt_tokens.first(), stmt_tokens.last()) else {
                    continue;
                };
                let stmt_sql = sql.get(first.start..last.end).unwrap_or("").trim();
                let explain_sql = format!("EXPLAIN (FORMAT JSON) {stmt_sql}");
                let json_text = match crate::cmd::dump::text_rows(&mut session, &explain_sql) {
                    Ok(rows) => rows
                        .into_iter()
                        .filter_map(|r| r.into_iter().next().flatten())
                        .collect::<Vec<_>>()
                        .join("\n"),
                    Err(err) => {
                        warnings.push(format!("statement {}: EXPLAIN failed: {}", idx + 1, err.message));
                        continue;
                    }
                };
                match extract_plan_metrics(&json_text) {
                    Some((plan_rows, total_cost)) => {
                        plans.push(PlanEstimate {
                            statement_index: idx + 1,
                            plan_rows,
                            total_cost,
                        });
                        if plan_rows > max_rows as f64 {
                            violations.push(GuardViolation {
                                statement_index: idx + 1,
                                line: first.line,
                                rule: "max_estimated_rows",
                                severity: "high",
                                message: format!(
                                    "estimated rows ({plan_rows:.0}) exceeds limit ({max_rows})"
                                ),
                                statement: snippet_of(sql, stmt_tokens),
                            });
                        }
                    }
                    None => {
                        warnings.push(format!(
                            "statement {}: could not parse EXPLAIN (FORMAT JSON) plan rows",
                            idx + 1
                        ));
                    }
                }
            }
            session.close();
            Ok(())
        })();
        let close_res = opened.close().map_err(CliError::from);
        explain_res?;
        close_res?;
    }

    Ok(GuardReport { ok: violations.is_empty(), statements_checked: stmts.len(), violations, warnings, plans })
}

fn extract_plan_metrics(json_text: &str) -> Option<(f64, Option<f64>)> {
    let val: serde_json::Value = serde_json::from_str(json_text.trim()).ok()?;
    let plan = val.as_array()?.first()?.get("Plan")?;
    let rows = plan.get("Plan Rows")?.as_f64()?;
    let cost = plan.get("Total Cost").and_then(|c| c.as_f64());
    Some((rows, cost))
}

#[cfg(test)]
#[path = "guard_tests.rs"]
mod tests;
