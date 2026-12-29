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
        return std::fs::read_to_string(path)
            .map_err(|e| CliError::io(&format!("could not read SQL file {}", path.display()), &e));
    }
    Ok(target.to_string())
}

fn merge_cli_policy(policy: &mut GuardPolicy, args: &GuardCheckArgs) {
    policy.block_unbounded_dml |= args.block_unbounded_dml;
    policy.block_ddl |= args.block_ddl;
    policy.block_truncate |= args.block_truncate;
    policy.block_drop |= args.block_drop;
    if let Some(limit) = args.max_estimated_rows {
        policy.max_estimated_rows = Some(limit);
    }
    for tbl in &args.deny_tables {
        let norm = normalize_ident_name(tbl);
        if !norm.is_empty() {
            policy.deny_tables.insert(norm);
        }
    }
    for col in &args.mask_columns {
        let norm = normalize_ident_name(col);
        if !norm.is_empty() {
            policy.mask_columns.insert(norm);
        }
    }
}

fn normalize_ident_name(raw: &str) -> String {
    raw.trim()
        .split('.')
        .map(|part| part.trim().trim_matches('"').to_ascii_lowercase())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(".")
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
    let arr = item
        .as_array()
        .ok_or_else(|| CliError::data(format!("policy key '{key}' must be an array of strings")))?;
    let mut set = BTreeSet::new();
    for val in arr {
        let s = val
            .as_str()
            .ok_or_else(|| CliError::data(format!("policy key '{key}' must contain only strings")))?;
        let norm = normalize_ident_name(s);
        if !norm.is_empty() {
            set.insert(norm);
        }
    }
    Ok(set)
}

// ----------------------------------------------------------------------------- SQL lexer

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokKind {
    Word(String), // unquoted ASCII-uppercased keyword/identifier
    Ident(String), // double-quoted identifier (raw lowercased for matching)
    StringLit,
    LParen,
    RParen,
    Dot,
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

    fn ident_lower(&self) -> Option<String> {
        match &self.kind {
            TokKind::Word(w) => Some(w.to_ascii_lowercase()),
            TokKind::Ident(s) => Some(s.to_ascii_lowercase()),
            _ => None,
        }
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
        // Single-quoted string literal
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
        // Dollar-quoted string literal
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
            i += 1;
            let mut ident = String::new();
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    i += 1;
                    if bytes.get(i) == Some(&b'"') {
                        ident.push('"');
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    if bytes[i] == b'\n' {
                        line += 1;
                    }
                    if let Some(ch) = sql[i..].chars().next() {
                        ident.push(ch);
                        i += ch.len_utf8();
                    } else {
                        i += 1;
                    }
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
                    out.push(Tok { kind: TokKind::Other, line: start_line, start, end: i });
                }
            }
            _ => { i += 1; out.push(single(TokKind::Other)); }
        }
    }
    out
}

fn split_statements(tokens: &[Tok]) -> Vec<&[Tok]> {
    let mut stmts = Vec::new();
    let mut start = 0usize;
    for (idx, tok) in tokens.iter().enumerate() {
        if tok.kind == TokKind::Semi {
            let slice = &tokens[start..idx];
            if !slice.is_empty() {
                stmts.push(slice);
            }
            start = idx + 1;
        }
    }
    if start < tokens.len() {
        stmts.push(&tokens[start..]);
    }
    stmts
}

fn main_verb_index(tokens: &[Tok]) -> Option<usize> {
    let first = tokens.first()?;
    if !first.is_kw("WITH") {
        return Some(0);
    }
    // Skip `WITH [RECURSIVE] name [(cols)] AS [NOT] [MATERIALIZED] ( ... ) [, ...]`
    let mut i = 1usize;
    if tokens.get(i).is_some_and(|t| t.is_kw("RECURSIVE")) {
        i += 1;
    }
    let mut depth = 0usize;
    while i < tokens.len() {
        match tokens[i].kind {
            TokKind::LParen => depth += 1,
            TokKind::RParen => depth = depth.saturating_sub(1),
            _ if depth == 0 => {
                if tokens[i].is_kw("SELECT")
                    || tokens[i].is_kw("INSERT")
                    || tokens[i].is_kw("UPDATE")
                    || tokens[i].is_kw("DELETE")
                    || tokens[i].is_kw("VALUES")
                    || tokens[i].is_kw("TABLE")
                    || tokens[i].is_kw("MERGE")
                {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    Some(0)
}

fn has_top_level_kw(tokens: &[Tok], start: usize, kw: &str) -> bool {
    let mut depth = 0usize;
    for tok in &tokens[start..] {
        match tok.kind {
            TokKind::LParen => depth += 1,
            TokKind::RParen => depth = depth.saturating_sub(1),
            _ if depth == 0 && tok.is_kw(kw) => return true,
            _ => {}
        }
    }
    false
}

/// Read a possibly schema-qualified identifier starting at `idx`, returning `(normalized, next_idx)`.
fn read_qualified_name(tokens: &[Tok], mut idx: usize) -> Option<(String, usize)> {
    let first = tokens.get(idx)?.ident_lower()?;
    let mut parts = vec![first];
    idx += 1;
    while tokens.get(idx).is_some_and(|t| t.kind == TokKind::Dot) {
        if let Some(next) = tokens.get(idx + 1).and_then(Tok::ident_lower) {
            parts.push(next);
            idx += 2;
        } else {
            break;
        }
    }
    Some((parts.join("."), idx))
}

fn is_table_list_end(tok: &Tok) -> bool {
    matches!(tok.kind, TokKind::RParen | TokKind::Semi)
        || matches!(&tok.kind, TokKind::Word(w) if matches!(w.as_str(),
            "WHERE" | "JOIN" | "INNER" | "LEFT" | "RIGHT" | "FULL" | "CROSS" | "NATURAL"
            | "GROUP" | "ORDER" | "HAVING" | "LIMIT" | "OFFSET" | "FETCH" | "UNION"
            | "INTERSECT" | "EXCEPT" | "WINDOW" | "FOR" | "ON" | "USING" | "SET"
            | "RETURNING" | "INTO" | "VALUES" | "SELECT" | "IN" | "ACCESS" | "SHARE"
            | "ROW" | "EXCLUSIVE" | "NOWAIT"))
}

fn check_unbounded_dml_in(tokens: &[Tok], out: &mut Vec<(usize, &'static str)>) {
    let verb_idx = main_verb_index(tokens).unwrap_or(0);
    if let Some(TokKind::Word(w)) = tokens.get(verb_idx).map(|t| &t.kind) {
        if matches!(w.as_str(), "UPDATE" | "DELETE") && !has_top_level_kw(tokens, verb_idx + 1, "WHERE") {
            let line = tokens.get(verb_idx).map_or(1, |t| t.line);
            out.push((line, if w == "UPDATE" { "UPDATE" } else { "DELETE" }));
        }
    }
    if tokens.first().is_some_and(|t| t.is_kw("WITH")) {
        let mut i = 1usize;
        while i < tokens.len() {
            if tokens[i].is_kw("AS") {
                let mut j = i + 1;
                while tokens.get(j).is_some_and(|t| t.is_kw("NOT") || t.is_kw("MATERIALIZED")) { j += 1; }
                if tokens.get(j).is_some_and(|t| t.kind == TokKind::LParen) {
                    let (mut depth, open) = (1usize, j);
                    j += 1;
                    while j < tokens.len() && depth > 0 {
                        match tokens[j].kind {
                            TokKind::LParen => depth += 1,
                            TokKind::RParen => depth -= 1,
                            _ => {}
                        }
                        j += 1;
                    }
                    if j > open + 1 { check_unbounded_dml_in(&tokens[open + 1..j - 1], out); }
                    i = j;
                    continue;
                }
            }
            i += 1;
        }
    }
}

fn extract_referenced_tables(tokens: &[Tok]) -> Vec<(String, usize, usize)> {
    // Returns `(normalized_name, start_tok_idx, end_tok_idx_exclusive)`.
    let mut refs = Vec::new();
    let mut paren_stack: Vec<bool> = Vec::new(); // true when inside EXTRACT/SUBSTRING/TRIM
    let mut i = 0usize;
    while i < tokens.len() {
        let tok = &tokens[i];
        if tok.kind == TokKind::LParen {
            let skip_from = i > 0 && (tokens[i - 1].is_kw("EXTRACT") || tokens[i - 1].is_kw("SUBSTRING") || tokens[i - 1].is_kw("TRIM"));
            paren_stack.push(skip_from);
            i += 1;
            continue;
        }
        if tok.kind == TokKind::RParen { paren_stack.pop(); i += 1; continue; }
        let in_expr_from = paren_stack.last().copied().unwrap_or(false);
        let is_list_kw = (tok.is_kw("FROM") && !in_expr_from) || tok.is_kw("TRUNCATE") || tok.is_kw("LOCK");
        let triggers_table = is_list_kw || tok.is_kw("JOIN") || tok.is_kw("INTO") || tok.is_kw("UPDATE") || tok.is_kw("TABLE") || tok.is_kw("COPY");
        if triggers_table {
            let mut j = i + 1;
            if (tok.is_kw("TRUNCATE") || tok.is_kw("LOCK")) && tokens.get(j).is_some_and(|t| t.is_kw("TABLE")) { j += 1; }
            if tokens.get(j).is_some_and(|t| t.is_kw("ONLY")) { j += 1; }
            if tokens.get(j).is_some_and(|t| t.is_kw("IF")) && tokens.get(j + 1).is_some_and(|t| t.is_kw("EXISTS")) { j += 2; }
            if tokens.get(j).is_some_and(|t| t.is_kw("IF")) && tokens.get(j + 1).is_some_and(|t| t.is_kw("NOT")) && tokens.get(j + 2).is_some_and(|t| t.is_kw("EXISTS")) { j += 3; }
            let is_action_update = tok.is_kw("UPDATE") && i > 0 && (tokens[i - 1].is_kw("ON") || tokens[i - 1].is_kw("DO") || tokens[i - 1].is_kw("FOR"));
            if !is_action_update {
                loop {
                    if tokens.get(j).is_some_and(|t| t.is_kw("ONLY")) { j += 1; }
                    let Some(next_tok) = tokens.get(j) else { break };
                    if next_tok.kind == TokKind::LParen {
                        if !is_list_kw { break; }
                        let mut depth = 1usize;
                        j += 1;
                        while j < tokens.len() && depth > 0 {
                            match tokens[j].kind { TokKind::LParen => depth += 1, TokKind::RParen => depth -= 1, _ => {} }
                            j += 1;
                        }
                    } else if next_tok.is_kw("SET") || next_tok.is_kw("KEY") || next_tok.is_kw("NO") || next_tok.is_kw("WHERE") || next_tok.is_kw("OF") {
                        break;
                    } else if let Some((name, end_j)) = read_qualified_name(tokens, j) {
                        refs.push((name, j, end_j));
                        j = end_j;
                    } else {
                        break;
                    }
                    if !is_list_kw { break; }
                    // Skip optional `[AS] alias` and `(col_aliases)` before comma in FROM/TRUNCATE/LOCK lists.
                    if tokens.get(j).is_some_and(|t| t.is_kw("AS")) { j += 1; if tokens.get(j).and_then(Tok::ident_lower).is_some() { j += 1; } }
                    else if tokens.get(j).is_some_and(|t| !is_table_list_end(t) && t.kind != TokKind::Comma && t.kind != TokKind::LParen && t.ident_lower().is_some()) { j += 1; }
                    if tokens.get(j).is_some_and(|t| t.kind == TokKind::LParen) {
                        let mut depth = 1usize;
                        j += 1;
                        while j < tokens.len() && depth > 0 {
                            match tokens[j].kind { TokKind::LParen => depth += 1, TokKind::RParen => depth -= 1, _ => {} }
                            j += 1;
                        }
                    }
                    if tokens.get(j).is_some_and(|t| t.kind == TokKind::Comma) { j += 1; continue; }
                    break;
                }
            }
        }
        i += 1;
    }
    refs
}

fn table_matches_deny(referenced: &str, denied: &str) -> bool {
    if referenced == denied { return true; }
    let ref_short = referenced.rsplit('.').next().unwrap_or(referenced);
    if !denied.contains('.') && ref_short == denied { return true; }
    !referenced.contains('.') && denied.rsplit('.').next() == Some(referenced)
}

fn dotted_ident_chain(tokens: &[Tok], pos: usize) -> Vec<String> {
    let mut parts = Vec::new();
    let Some(cur) = tokens.get(pos).and_then(Tok::ident_lower) else { return parts };
    parts.push(cur);
    let mut p = pos;
    while p >= 2 && tokens[p - 1].kind == TokKind::Dot {
        if let Some(prev) = tokens[p - 2].ident_lower() { parts.push(prev); p -= 2; } else { break; }
    }
    parts.reverse();
    parts
}

fn match_mask_rule<'a>(chain: &[String], rules: &'a BTreeSet<String>) -> Option<&'a str> {
    let full = chain.join(".");
    for start in 0..chain.len() {
        let suffix = chain[start..].join(".");
        if let Some(r) = rules.get(&suffix) { return Some(r.as_str()); }
    }
    // Also match qualified rule like `users.email` against unqualified `email` only when rule has no qualifier;
    // match `public.users.email` against `users.email`? Only exact suffix matches avoid false positives.
    rules.iter().find(|r| r.as_str() == full.as_str()).map(String::as_str)
}

fn is_explainable_verb(verb: &str) -> bool {
    matches!(verb, "SELECT" | "WITH" | "INSERT" | "UPDATE" | "DELETE" | "VALUES" | "TABLE")
}

fn snippet_of(sql: &str, tokens: &[Tok]) -> String {
    let (Some(first), Some(last)) = (tokens.first(), tokens.last()) else {
        return String::new();
    };
    let raw = sql.get(first.start..last.end).unwrap_or("");
    let compact = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.len() > 96 {
        let mut end = 93;
        while !compact.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &compact[..end])
    } else {
        compact
    }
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
        let verb_idx = main_verb_index(stmt_tokens).unwrap_or(0);
        let verb = match &stmt_tokens[verb_idx].kind {
            TokKind::Word(w) => w.as_str(),
            _ => "",
        };

        if policy.block_truncate && verb == "TRUNCATE" {
            violations.push(GuardViolation {
                statement_index: stmt_idx,
                line,
                rule: "block_truncate",
                severity: "high",
                message: "TRUNCATE statements are blocked by policy".to_string(),
                statement: snippet.clone(),
            });
        }

        if policy.block_drop && verb == "DROP" {
            violations.push(GuardViolation {
                statement_index: stmt_idx,
                line,
                rule: "block_drop",
                severity: "high",
                message: "DROP statements are blocked by policy".to_string(),
                statement: snippet.clone(),
            });
        }

        if policy.block_ddl
            && matches!(
                verb,
                "CREATE" | "ALTER" | "DROP" | "TRUNCATE" | "GRANT" | "REVOKE" | "COMMENT" | "RENAME" | "REINDEX" | "CLUSTER"
            )
        {
            violations.push(GuardViolation {
                statement_index: stmt_idx,
                line,
                rule: "block_ddl",
                severity: "high",
                message: format!("DDL statement ({verb}) is blocked by policy"),
                statement: snippet.clone(),
            });
        }

        if policy.block_unbounded_dml {
            let mut hits = Vec::new();
            check_unbounded_dml_in(stmt_tokens, &mut hits);
            for (dline, dverb) in hits {
                violations.push(GuardViolation {
                    statement_index: stmt_idx, line: dline, rule: "block_unbounded_dml", severity: "high",
                    message: format!("{dverb} without a top-level WHERE clause is blocked by policy"),
                    statement: snippet.clone(),
                });
            }
        }

        let table_refs = extract_referenced_tables(stmt_tokens);
        if !policy.deny_tables.is_empty() {
            let mut reported = BTreeSet::new();
            for (tbl, _, _) in &table_refs {
                if let Some(matched) = policy.deny_tables.iter().find(|d| table_matches_deny(tbl, d)) {
                    if reported.insert(tbl.clone()) {
                        violations.push(GuardViolation {
                            statement_index: stmt_idx, line, rule: "deny_table", severity: "high",
                            message: format!("access to denied table '{tbl}' (rule: '{matched}')"),
                            statement: snippet.clone(),
                        });
                    }
                }
            }
        }

        if !policy.mask_columns.is_empty() {
            let mut table_tok_positions = BTreeSet::new();
            for (_, s, e) in &table_refs { for p in *s..*e { table_tok_positions.insert(p); } }
            let mut reported_cols = BTreeSet::new();
            for (pos, tok) in stmt_tokens.iter().enumerate() {
                if table_tok_positions.contains(&pos) || stmt_tokens.get(pos + 1).is_some_and(|t| t.kind == TokKind::Dot) {
                    continue;
                }
                let chain = dotted_ident_chain(stmt_tokens, pos);
                if let Some(rule) = match_mask_rule(&chain, &policy.mask_columns) {
                    let full = chain.join(".");
                    if reported_cols.insert(full.clone()) {
                        violations.push(GuardViolation {
                            statement_index: stmt_idx, line: tok.line, rule: "mask_column", severity: "medium",
                            message: format!("reference to masked column '{full}' (rule: '{rule}') requires masking or omission"),
                            statement: snippet.clone(),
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
                let verb_idx = main_verb_index(stmt_tokens).unwrap_or(0);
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

    Ok(GuardReport {
        ok: violations.is_empty(),
        statements_checked: stmts.len(),
        violations,
        warnings,
        plans,
    })
}

fn extract_plan_metrics(json_text: &str) -> Option<(f64, Option<f64>)> {
    let val: serde_json::Value = serde_json::from_str(json_text.trim()).ok()?;
    let plan = val.as_array()?.first()?.get("Plan")?;
    let rows = plan.get("Plan Rows")?.as_f64()?;
    let cost = plan.get("Total Cost").and_then(|c| c.as_f64());
    Some((rows, cost))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor::Database;

    #[test]
    fn unbounded_dml_is_caught_while_bounded_passes() {
        let policy = GuardPolicy { block_unbounded_dml: true, ..GuardPolicy::default() };

        let r = check_sql("DELETE FROM users; UPDATE users SET name = 'a';", &policy, None, None).unwrap();
        assert!(!r.ok);
        assert_eq!(r.violations.len(), 2);
        assert!(r.violations.iter().all(|v| v.rule == "block_unbounded_dml"));

        // WHERE inside a subquery does not bound the outer DELETE.
        let r_sub = check_sql("DELETE FROM users WHERE id IN (SELECT id FROM t);", &policy, None, None).unwrap();
        assert!(r_sub.ok);
        let r_cte = check_sql(
            "WITH x AS (SELECT id FROM t WHERE active) DELETE FROM users;",
            &policy,
            None,
            None,
        )
        .unwrap();
        assert!(!r_cte.ok);
        assert_eq!(r_cte.violations[0].rule, "block_unbounded_dml");
    }

    #[test]
    fn comments_and_string_literals_are_ignored() {
        let policy = GuardPolicy {
            block_unbounded_dml: true,
            block_ddl: true,
            block_truncate: true,
            block_drop: true,
            deny_tables: ["secrets".to_string()].into_iter().collect(),
            ..GuardPolicy::default()
        };
        let sql = r#"
            -- DROP TABLE secrets;
            /* TRUNCATE secrets; /* nested DELETE FROM users */ */
            SELECT 'DELETE FROM t', E'it\'s DROP TABLE secrets', $tag$TRUNCATE secrets$tag$;
        "#;
        let r = check_sql(sql, &policy, None, None).unwrap();
        assert!(r.ok, "unexpected violations: {:?}", r.violations);
        assert_eq!(r.statements_checked, 1);
    }

    #[test]
    fn drop_truncate_ddl_and_denied_tables_fire() {
        let policy = GuardPolicy {
            block_ddl: true,
            block_truncate: true,
            block_drop: true,
            deny_tables: ["audit_log".to_string(), "priv.secrets".to_string()].into_iter().collect(),
            mask_columns: ["email".to_string()].into_iter().collect(),
            ..GuardPolicy::default()
        };

        let r = check_sql("DROP TABLE public.audit_log; TRUNCATE users; SELECT email FROM priv.secrets;", &policy, None, None).unwrap();
        assert!(!r.ok);
        let rules: Vec<&str> = r.violations.iter().map(|v| v.rule).collect();
        assert!(rules.contains(&"block_drop"), "{rules:?}");
        assert!(rules.contains(&"block_truncate"), "{rules:?}");
        assert!(rules.contains(&"block_ddl"), "{rules:?}");
        assert!(rules.contains(&"deny_table"), "{rules:?}");
        assert!(rules.contains(&"mask_column"), "{rules:?}");
    }

    #[test]
    fn policy_toml_parses_top_level_and_section() {
        let toml_text = r#"
            [guard]
            block_unbounded_dml = true
            block_drop = true
            max_estimated_rows = 500
            deny_tables = ["Public.Users", "secrets"]
            mask_columns = ["SSN", "email"]
        "#;
        let p = parse_policy_toml(toml_text).expect("parse policy");
        assert!(p.block_unbounded_dml);
        assert!(p.block_drop);
        assert!(!p.block_truncate);
        assert_eq!(p.max_estimated_rows, Some(500));
        assert!(p.deny_tables.contains("public.users"));
        assert!(p.deny_tables.contains("secrets"));
        assert!(p.mask_columns.contains("ssn"));
        assert!(p.mask_columns.contains("email"));
    }

    #[test]
    fn live_explain_enforces_max_estimated_rows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("guard.pga");
        let db = Database::open_or_create(&db_path, pgarbor::OpenOptions::default()).expect("create db");
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        s.simple_query(
            "CREATE TABLE items (id int PRIMARY KEY, note text); \
             INSERT INTO items SELECT g, 'row' FROM generate_series(1, 50) AS g; \
             ANALYZE items;",
        )
        .expect("seed");
        // Sanity check that our helper parses the real format.
        let rows = crate::cmd::dump::text_rows(&mut s, "EXPLAIN (FORMAT JSON) SELECT * FROM items")
            .expect("explain");
        let buf = rows
            .into_iter()
            .filter_map(|r| r.into_iter().next().flatten())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(extract_plan_metrics(&buf).is_some(), "unparsed EXPLAIN JSON: {buf}");
        s.close();
        db.close().expect("close db");
        drop(db);

        let strict_policy = GuardPolicy { max_estimated_rows: Some(10), ..GuardPolicy::default() };
        let refused = check_sql("SELECT * FROM items", &strict_policy, Some(&db_path), None).expect("check strict");
        assert!(!refused.ok && refused.violations[0].rule == "max_estimated_rows" && refused.plans.len() == 1);
        let generous_policy = GuardPolicy { max_estimated_rows: Some(1000), ..GuardPolicy::default() };
        let ok = check_sql("SELECT * FROM items", &generous_policy, Some(&db_path), None).expect("check generous");
        assert!(ok.ok, "unexpected violations: {:?}", ok.violations);
    }

    #[test]
    fn cte_dml_comma_join_copy_lock_qualified_rules_and_unicode() {
        let p = GuardPolicy {
            block_unbounded_dml: true,
            deny_tables: ["public.secrets".into(), "données".into()].into_iter().collect(),
            mask_columns: ["users.ssn".into()].into_iter().collect(),
            ..GuardPolicy::default()
        };
        assert!(!check_sql("WITH d AS (DELETE FROM users) SELECT 1", &p, None, None).unwrap().ok);
        assert!(check_sql("WITH d AS (DELETE FROM users WHERE id = 1) SELECT 1", &p, None, None).unwrap().ok);
        assert!(!check_sql("SELECT 1 FROM ok a, secrets b", &p, None, None).unwrap().ok);
        assert!(!check_sql("COPY secrets TO STDOUT", &p, None, None).unwrap().ok);
        assert!(!check_sql("LOCK TABLE ok, secrets IN ACCESS EXCLUSIVE MODE", &p, None, None).unwrap().ok);
        assert!(!check_sql("SELECT users.ssn FROM users", &p, None, None).unwrap().ok);
        assert!(!check_sql("SELECT * FROM données", &p, None, None).unwrap().ok);
    }
}
