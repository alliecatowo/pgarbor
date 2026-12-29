//! `pgarbor guard check <SQL|FILE>`: comment- and string-literal-aware SQL firewall that
//! enforces policy flags, optional TOML policy files, and live `EXPLAIN (FORMAT JSON)` row limits.
use std::collections::{BTreeMap, BTreeSet};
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
                    if bytes[i] == b'\\' { if bytes.get(i + 1) == Some(&b'\n') { line += 1; } i = (i + 2).min(bytes.len()); }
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

fn skip_cte_col_list_to_set(tokens: &[Tok], mut i: usize) -> Option<usize> {
    let mut saw_col = false;
    let mut expect_col = true;
    while i < tokens.len() {
        if tokens[i].kind == TokKind::Semi {
            break;
        }
        if expect_col {
            if tokens[i].ident_lower().is_some() {
                saw_col = true;
                expect_col = false;
                i += 1;
                continue;
            }
            break;
        }
        if tokens[i].kind == TokKind::Comma {
            expect_col = true;
            i += 1;
            continue;
        }
        if saw_col && tokens[i].is_kw("SET") {
            return tokens.get(i + 1).and_then(Tok::ident_lower).map(|_| i + 2);
        }
        break;
    }
    None
}

const MAX_CYCLE_CONST_DEPTH: usize = 16;

fn is_digit_tok(t: &Tok) -> bool {
    matches!(t.kind, TokKind::Other(c) if c.is_ascii_digit())
}

fn is_other_char(t: &Tok, ch: char) -> bool {
    matches!(t.kind, TokKind::Other(c) if c == ch)
}

fn is_disallowed_cycle_kw(w: &str) -> bool {
    matches!(
        w,
        "SELECT" | "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "WITH"
            | "CREATE" | "ALTER" | "DROP" | "TRUNCATE" | "COPY" | "LOCK"
            | "GRANT" | "REVOKE" | "EXPLAIN" | "DO" | "CALL" | "PREPARE"
            | "EXECUTE" | "SET" | "RESET" | "DISCARD" | "VACUUM" | "ANALYZE"
            | "ANALYSE" | "REFRESH" | "SECURITY" | "REASSIGN" | "IMPORT"
            | "LOAD" | "CHECKPOINT" | "COMMENT" | "RENAME" | "REINDEX"
            | "CLUSTER" | "FROM" | "WHERE" | "INTO" | "RETURNING" | "VALUES"
            | "SEARCH" | "CYCLE" | "DEFAULT" | "USING" | "UNION" | "INTERSECT"
            | "EXCEPT"
    )
}

fn is_radix_body(s: &str, valid_digit: impl Fn(u8) -> bool) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut k = 0;
    let mut saw_digit = false;
    while k < bytes.len() {
        if bytes[k] == b'_' {
            k += 1;
            if k >= bytes.len() || !valid_digit(bytes[k]) {
                return false;
            }
            saw_digit = true;
            k += 1;
        } else if valid_digit(bytes[k]) {
            saw_digit = true;
            k += 1;
        } else {
            return false;
        }
    }
    saw_digit
}

fn is_dec_body(s: &str, allow_leading_underscore: bool) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut k = usize::from(allow_leading_underscore && bytes[0] == b'_');
    let mut saw_digit = false;
    let mut prev_underscore = false;
    while k < bytes.len() {
        let b = bytes[k];
        if b.is_ascii_digit() {
            saw_digit = true;
            prev_underscore = false;
            k += 1;
        } else if b == b'_' && saw_digit && !prev_underscore {
            prev_underscore = true;
            k += 1;
        } else {
            return false;
        }
    }
    saw_digit && !prev_underscore
}

/// Consume adjacent decimal digits with optional PG16+ underscores (`digit(_?digit)*`).
/// Returns `(next_index, saw_digit, exponent_tail_if_E_word_consumed)`.
fn consume_dec_run(tokens: &[Tok], mut i: usize) -> Option<(usize, bool, Option<String>)> {
    let mut saw_digit = false;
    let mut prev_end: Option<usize> = None;
    while let Some(t) = tokens.get(i) {
        if prev_end.is_some_and(|pe| pe != t.start) {
            break;
        }
        if is_digit_tok(t) {
            saw_digit = true;
            prev_end = Some(t.end);
            i += 1;
        } else {
            break;
        }
    }
    if let Some(t) = tokens.get(i)
        && prev_end.is_some_and(|pe| pe == t.start)
        && let TokKind::Word(w) = &t.kind
    {
        if let Some((before, after)) = w.split_once('E') {
            if !before.is_empty() && (!saw_digit || !is_dec_body(before, true)) {
                return None;
            }
            return Some((i + 1, saw_digit, Some(after.to_string())));
        } else if w.starts_with('_') {
            if !saw_digit || !is_dec_body(w, true) {
                return None;
            }
            return Some((i + 1, true, None));
        }
    }
    Some((i, saw_digit, None))
}

fn parse_cycle_number(tokens: &[Tok], mut i: usize) -> Option<usize> {
    if tokens.get(i).is_some_and(|t| is_other_char(t, '+') || is_other_char(t, '-')) {
        i += 1;
    }
    // PG16+ hex/octal/binary integer literals: 0x..., 0o..., 0b...
    if tokens.get(i).is_some_and(|t| is_other_char(t, '0'))
        && let Some(next) = tokens.get(i + 1)
        && tokens[i].end == next.start
        && let TokKind::Word(w) = &next.kind
    {
        let base_ok = match w.as_bytes().first().copied() {
            Some(b'X') => Some(is_radix_body(&w[1..], |b| b.is_ascii_hexdigit())),
            Some(b'O') => Some(is_radix_body(&w[1..], |b| matches!(b, b'0'..=b'7'))),
            Some(b'B') => Some(is_radix_body(&w[1..], |b| matches!(b, b'0' | b'1'))),
            _ => None,
        };
        if let Some(ok) = base_ok {
            return ok.then_some(i + 2);
        }
    }
    let (next_i, mut saw_digit, mut exp_tail) = consume_dec_run(tokens, i)?;
    i = next_i;
    if exp_tail.is_none()
        && tokens.get(i).is_some_and(|t| t.kind == TokKind::Dot)
        && (i == 0 || !saw_digit || tokens[i - 1].end == tokens[i].start)
    {
        let dot_end = tokens[i].end;
        let next_adj = tokens.get(i + 1).is_some_and(|t| t.start == dot_end);
        i += 1;
        if next_adj {
            if let Some(TokKind::Word(w)) = tokens.get(i).map(|t| &t.kind)
                && let Some(after) = w.strip_prefix('E')
            {
                if !saw_digit {
                    return None;
                }
                i += 1;
                exp_tail = Some(after.to_string());
            } else {
                let (frac_i, frac_digit, frac_exp) = consume_dec_run(tokens, i)?;
                saw_digit |= frac_digit;
                i = frac_i;
                exp_tail = frac_exp;
            }
        }
    }
    if !saw_digit {
        return None;
    }
    if let Some(after_e) = exp_tail {
        if after_e.is_empty() {
            let e_end = tokens[i - 1].end;
            if !tokens.get(i).is_some_and(|t| t.start == e_end) {
                return None;
            }
            if tokens.get(i).is_some_and(|t| is_other_char(t, '+') || is_other_char(t, '-')) {
                let sign_end = tokens[i].end;
                i += 1;
                if !tokens.get(i).is_some_and(|t| t.start == sign_end) {
                    return None;
                }
            }
            let (exp_i, exp_digit, more_exp) = consume_dec_run(tokens, i)?;
            if !exp_digit || more_exp.is_some() {
                return None;
            }
            i = exp_i;
        } else if !is_dec_body(&after_e, false) {
            return None;
        }
    }
    Some(i)
}

fn skip_cycle_typmod(tokens: &[Tok], i: usize) -> Option<usize> {
    if !tokens.get(i).is_some_and(|t| t.kind == TokKind::LParen) {
        return None;
    }
    let mut j = i + 1;
    let mut saw_digit = false;
    while j < tokens.len() && tokens[j].kind != TokKind::RParen {
        if is_digit_tok(&tokens[j]) {
            saw_digit = true;
            j += 1;
        } else if tokens[j].kind == TokKind::Comma && saw_digit {
            j += 1;
        } else {
            return None;
        }
    }
    if !saw_digit || !tokens.get(j).is_some_and(|t| t.kind == TokKind::RParen) {
        return None;
    }
    Some(j + 1)
}

fn skip_cycle_interval_qualifier(tokens: &[Tok], i: usize) -> Option<usize> {
    let w = match tokens.get(i).map(|t| &t.kind) {
        Some(TokKind::Word(w)) => w.as_str(),
        _ => return None,
    };
    let parse_second = |idx: usize| -> Option<usize> {
        if !tokens.get(idx).is_some_and(|t| t.is_kw("SECOND")) {
            return None;
        }
        if tokens.get(idx + 1).is_some_and(|t| t.kind == TokKind::LParen) {
            skip_cycle_typmod(tokens, idx + 1)
        } else {
            Some(idx + 1)
        }
    };
    match w {
        "YEAR" => {
            if tokens.get(i + 1).is_some_and(|t| t.is_kw("TO")) {
                tokens.get(i + 2).is_some_and(|t| t.is_kw("MONTH")).then_some(i + 3)
            } else {
                Some(i + 1)
            }
        }
        "MONTH" => Some(i + 1),
        "DAY" => {
            if tokens.get(i + 1).is_some_and(|t| t.is_kw("TO")) {
                if tokens.get(i + 2).is_some_and(|t| t.is_kw("HOUR") || t.is_kw("MINUTE")) {
                    Some(i + 3)
                } else {
                    parse_second(i + 2)
                }
            } else {
                Some(i + 1)
            }
        }
        "HOUR" => {
            if tokens.get(i + 1).is_some_and(|t| t.is_kw("TO")) {
                if tokens.get(i + 2).is_some_and(|t| t.is_kw("MINUTE")) {
                    Some(i + 3)
                } else {
                    parse_second(i + 2)
                }
            } else {
                Some(i + 1)
            }
        }
        "MINUTE" => {
            if tokens.get(i + 1).is_some_and(|t| t.is_kw("TO")) {
                parse_second(i + 2)
            } else {
                Some(i + 1)
            }
        }
        "SECOND" => parse_second(i),
        _ => None,
    }
}

fn parse_cycle_type_name(tokens: &[Tok], mut i: usize) -> Option<usize> {
    match &tokens.get(i)?.kind {
        TokKind::Word(w) if !is_disallowed_cycle_kw(w) => {}
        TokKind::Ident(_) => {}
        _ => return None,
    }
    i += 1;
    while tokens.get(i).is_some_and(|t| t.kind == TokKind::Dot) {
        match &tokens.get(i + 1)?.kind {
            TokKind::Word(w) if !is_disallowed_cycle_kw(w) => {}
            TokKind::Ident(_) => {}
            _ => return None,
        }
        i += 2;
    }
    let is_interval = tokens.get(i - 1).is_some_and(|t| t.is_kw("INTERVAL"));
    let mut saw_typmod = false;
    if tokens.get(i).is_some_and(|t| t.kind == TokKind::LParen) {
        i = skip_cycle_typmod(tokens, i)?;
        saw_typmod = true;
    }
    while let Some(TokKind::Word(w)) = tokens.get(i).map(|t| &t.kind) {
        if matches!(w.as_str(), "PRECISION" | "VARYING" | "CHARACTER" | "CHAR" | "INT" | "INTEGER" | "DOUBLE") {
            i += 1;
        } else if matches!(w.as_str(), "WITH" | "WITHOUT")
            && tokens.get(i + 1).is_some_and(|t| t.is_kw("TIME"))
            && tokens.get(i + 2).is_some_and(|t| t.is_kw("ZONE"))
        {
            i += 3;
        } else {
            break;
        }
    }
    if !saw_typmod
        && is_interval
        && let Some(after) = skip_cycle_interval_qualifier(tokens, i)
    {
        i = after;
        saw_typmod = true;
    }
    if !saw_typmod && tokens.get(i).is_some_and(|t| t.kind == TokKind::LParen) {
        i = skip_cycle_typmod(tokens, i)?;
    }
    while tokens.get(i).is_some_and(|t| is_other_char(t, '[')) {
        let mut j = i + 1;
        while tokens.get(j).is_some_and(is_digit_tok) {
            j += 1;
        }
        if !tokens.get(j).is_some_and(|t| is_other_char(t, ']')) {
            return None;
        }
        i = j + 1;
    }
    Some(i)
}

fn parse_cycle_array_body(tokens: &[Tok], i: usize, depth: usize) -> Option<usize> {
    if depth >= MAX_CYCLE_CONST_DEPTH || !tokens.get(i).is_some_and(|t| is_other_char(t, '[')) {
        return None;
    }
    let mut j = i + 1;
    if !tokens.get(j).is_some_and(|t| is_other_char(t, ']')) {
        loop {
            j = if tokens.get(j).is_some_and(|t| is_other_char(t, '[')) {
                parse_cycle_array_body(tokens, j, depth + 1)?
            } else {
                parse_cycle_const_expr(tokens, j, depth + 1)?
            };
            if tokens.get(j).is_some_and(|t| t.kind == TokKind::Comma) {
                j += 1;
                continue;
            }
            break;
        }
    }
    if !tokens.get(j).is_some_and(|t| is_other_char(t, ']')) {
        return None;
    }
    Some(j + 1)
}

fn cycle_const_binop_end(tokens: &[Tok], i: usize) -> Option<usize> {
    match tokens.get(i)?.kind {
        TokKind::Other('+') | TokKind::Other('-') | TokKind::Other('*') | TokKind::Other('/') | TokKind::Other('%') => Some(i + 1),
        TokKind::Other('|') if tokens.get(i + 1).is_some_and(|t| is_other_char(t, '|')) => Some(i + 2),
        _ => None,
    }
}

fn parse_cycle_const_expr(tokens: &[Tok], i: usize, depth: usize) -> Option<usize> {
    if depth > MAX_CYCLE_CONST_DEPTH {
        return None;
    }
    let tok = tokens.get(i)?;
    let mut cur = match &tok.kind {
        TokKind::StringLit(_) | TokKind::EscStringLit => i + 1,
        TokKind::Word(w) if matches!(w.as_str(), "NULL" | "TRUE" | "FALSE") => i + 1,
        TokKind::Word(w) if w == "ARRAY" && tokens.get(i + 1).is_some_and(|t| is_other_char(t, '[')) => {
            parse_cycle_array_body(tokens, i + 1, depth)?
        }
        TokKind::Word(w) if !is_disallowed_cycle_kw(w) => {
            let after_type = parse_cycle_type_name(tokens, i)?;
            if !tokens.get(after_type).is_some_and(|t| matches!(t.kind, TokKind::StringLit(_) | TokKind::EscStringLit)) {
                return None;
            }
            let mut end = after_type + 1;
            if w == "INTERVAL"
                && after_type == i + 1
                && let Some(after_qual) = skip_cycle_interval_qualifier(tokens, end)
            {
                end = after_qual;
            }
            end
        }
        TokKind::Ident(_) => {
            let after_type = parse_cycle_type_name(tokens, i)?;
            if !tokens.get(after_type).is_some_and(|t| matches!(t.kind, TokKind::StringLit(_) | TokKind::EscStringLit)) {
                return None;
            }
            after_type + 1
        }
        TokKind::LParen => {
            if depth == MAX_CYCLE_CONST_DEPTH {
                return None;
            }
            let mut j = parse_cycle_const_expr(tokens, i + 1, depth + 1)?;
            while let Some(after_op) = cycle_const_binop_end(tokens, j) {
                j = parse_cycle_const_expr(tokens, after_op, depth + 1)?;
            }
            if !tokens.get(j).is_some_and(|t| t.kind == TokKind::RParen) {
                return None;
            }
            j + 1
        }
        TokKind::Other('+') | TokKind::Other('-') if tokens.get(i + 1).is_some_and(|t| t.kind == TokKind::LParen) => {
            if depth == MAX_CYCLE_CONST_DEPTH {
                return None;
            }
            let mut j = parse_cycle_const_expr(tokens, i + 2, depth + 1)?;
            while let Some(after_op) = cycle_const_binop_end(tokens, j) {
                j = parse_cycle_const_expr(tokens, after_op, depth + 1)?;
            }
            if !tokens.get(j).is_some_and(|t| t.kind == TokKind::RParen) {
                return None;
            }
            j + 1
        }
        TokKind::Other('+') | TokKind::Other('-') | TokKind::Dot => parse_cycle_number(tokens, i)?,
        TokKind::Other(c) if c.is_ascii_digit() => parse_cycle_number(tokens, i)?,
        _ => return None,
    };
    while tokens.get(cur).is_some_and(|t| is_other_char(t, ':'))
        && tokens.get(cur + 1).is_some_and(|t| is_other_char(t, ':'))
    {
        cur = parse_cycle_type_name(tokens, cur + 2)?;
    }
    Some(cur)
}

/// Skip one PostgreSQL `AexprConst` expression inside `CYCLE ... TO <expr> DEFAULT <expr>`.
/// Uses an allowlist and fails closed (returns `None`) on unsupported or DML/DDL/opaque forms.
fn skip_cycle_const_expr(tokens: &[Tok], i: usize) -> Option<usize> {
    parse_cycle_const_expr(tokens, i, 0)
}

fn skip_cte_search_and_cycle(tokens: &[Tok], mut i: usize) -> usize {
    // PG 18.7 gram.y:
    //   SEARCH {BREADTH|DEPTH} FIRST BY col [, ...] SET col
    //   CYCLE col [, ...] SET col [TO const DEFAULT const] USING col
    if tokens.get(i).is_some_and(|t| t.is_kw("SEARCH")) {
        let saved = i;
        if !tokens.get(i + 1).is_some_and(|t| t.is_kw("BREADTH") || t.is_kw("DEPTH"))
            || !tokens.get(i + 2).is_some_and(|t| t.is_kw("FIRST"))
            || !tokens.get(i + 3).is_some_and(|t| t.is_kw("BY"))
        {
            return saved;
        }
        match skip_cte_col_list_to_set(tokens, i + 4) {
            Some(next) => i = next,
            None => return saved,
        }
    }
    if tokens.get(i).is_some_and(|t| t.is_kw("CYCLE")) {
        let saved = i;
        match skip_cte_col_list_to_set(tokens, i + 1) {
            Some(next) => i = next,
            None => return saved,
        }
        if tokens.get(i).is_some_and(|t| t.is_kw("TO")) {
            let Some(after_to) = skip_cycle_const_expr(tokens, i + 1) else {
                return saved;
            };
            if !tokens.get(after_to).is_some_and(|t| t.is_kw("DEFAULT")) {
                return saved;
            }
            let Some(after_default) = skip_cycle_const_expr(tokens, after_to + 1) else {
                return saved;
            };
            i = after_default;
        }
        if tokens.get(i).is_some_and(|t| t.is_kw("USING"))
            && tokens.get(i + 1).and_then(Tok::ident_lower).is_some()
        {
            i += 2;
        } else {
            return saved;
        }
    }
    i
}

fn main_verb_index(tokens: &[Tok], base: usize, paren_ends: &[Option<usize>]) -> Option<usize> {
    if !tokens.first()?.is_kw("WITH") { return Some(0); }
    // Skip `WITH [RECURSIVE] name [(cols)] AS [NOT] [MATERIALIZED] ( ... ) [SEARCH ...] [CYCLE ...] [, ...]`
    let mut i = 1 + usize::from(tokens.get(1).is_some_and(|t| t.is_kw("RECURSIVE")));
    while i < tokens.len() {
        if tokens.get(i).and_then(Tok::ident_lower).is_none() { return Some(0); }
        i += 1;
        if tokens.get(i).is_some_and(|t| t.kind == TokKind::LParen) {
            i = paren_ends.get(base + i).copied().flatten()?.checked_sub(base)?;
        }
        if !tokens.get(i).is_some_and(|t| t.is_kw("AS")) { return Some(0); }
        i += 1;
        while tokens.get(i).is_some_and(|t| t.is_kw("NOT") || t.is_kw("MATERIALIZED")) { i += 1; }
        if !tokens.get(i).is_some_and(|t| t.kind == TokKind::LParen) { return Some(0); }
        i = paren_ends.get(base + i).copied().flatten()?.checked_sub(base)?;
        i = skip_cte_search_and_cycle(tokens, i);
        if tokens.get(i).is_some_and(|t| t.kind == TokKind::Comma) { i += 1; continue; }
        return Some(i.min(tokens.len().saturating_sub(1)));
    }
    Some(0)
}

fn slice_offset(outer: &[Tok], inner: &[Tok]) -> usize {
    (inner.as_ptr() as usize - outer.as_ptr() as usize) / std::mem::size_of::<Tok>()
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
            | "RETURNING" | "INTO" | "VALUES" | "SELECT" | "FROM" | "IN" | "ACCESS" | "SHARE"
            | "ROW" | "EXCLUSIVE" | "NOWAIT"))
}

fn is_explain_analyze_kw(tok: &Tok) -> bool { tok.is_kw("ANALYZE") || tok.is_kw("ANALYSE") }

fn explain_analyzed_body(tokens: &[Tok]) -> Option<&[Tok]> {
    if !tokens.first().is_some_and(|t| t.is_kw("EXPLAIN")) { return None; }
    let (mut i, mut saw_analyze) = (1usize, false);
    if tokens.get(i).is_some_and(|t| t.kind == TokKind::LParen) {
        let mut depth = 1usize; i += 1;
        while i < tokens.len() && depth > 0 {
            match tokens[i].kind {
                TokKind::LParen => depth += 1, TokKind::RParen => depth -= 1,
                _ if depth == 1 && is_explain_analyze_kw(&tokens[i]) => saw_analyze |= !tokens.get(i + 1).is_some_and(|t| t.is_kw("FALSE") || t.is_kw("OFF") || matches!(&t.kind, TokKind::Word(w) if w == "0")),
                _ => {}
            }
            i += 1;
        }
    } else {
        while tokens.get(i).is_some_and(|t| is_explain_analyze_kw(t) || t.is_kw("VERBOSE")) {
            saw_analyze |= is_explain_analyze_kw(&tokens[i]); i += 1;
        }
    }
    if !saw_analyze { return None; }
    let mut body = &tokens[i..];
    while body.first().is_some_and(|t| t.kind == TokKind::LParen) && body.last().is_some_and(|t| t.kind == TokKind::RParen) {
        let mut d = 0usize;
        if !body.iter().enumerate().all(|(idx, t)| { match t.kind { TokKind::LParen => d += 1, TokKind::RParen => d -= 1, _ => {} } d > 0 || idx + 1 == body.len() }) { break; }
        body = &body[1..body.len() - 1];
    }
    Some(body)
}

const MAX_CTE_DEPTH: usize = 64;

enum CteEvent<'a> {
    Body { base: usize, tokens: &'a [Tok] },
    Opaque(&'a Tok, &'static str),
}

/// Precompute the index immediately after the matching `)` for each `(`, or `None` if unclosed.
fn compute_paren_ends(tokens: &[Tok]) -> Vec<Option<usize>> {
    let mut ends = vec![None; tokens.len()];
    let mut stack = Vec::new();
    for (i, tok) in tokens.iter().enumerate() {
        match tok.kind {
            TokKind::LParen => stack.push(i),
            TokKind::RParen => {
                if let Some(open) = stack.pop() {
                    ends[open] = Some(i + 1);
                }
            }
            _ => {}
        }
    }
    ends
}

fn scan_with_ctes<'a>(
    tokens: &'a [Tok],
    base: usize,
    paren_ends: &[Option<usize>],
    on_event: &mut impl FnMut(CteEvent<'a>),
) {
    let mut i = 0usize;
    while i < tokens.len() {
        if tokens[i].is_kw("WITH") {
            let mut j = i + 1 + usize::from(tokens.get(i + 1).is_some_and(|t| t.is_kw("RECURSIVE")));
            while j < tokens.len() {
                if tokens.get(j).and_then(Tok::ident_lower).is_none() { break; }
                j += 1;
                if tokens.get(j).is_some_and(|t| t.kind == TokKind::LParen) {
                    let Some(abs_end) = paren_ends[base + j] else {
                        on_event(CteEvent::Opaque(&tokens[j], "UNCLOSED_PAREN"));
                        return;
                    };
                    j = abs_end - base;
                }
                if !tokens.get(j).is_some_and(|t| t.is_kw("AS")) { break; }
                j += 1;
                while tokens.get(j).is_some_and(|t| t.is_kw("NOT") || t.is_kw("MATERIALIZED")) { j += 1; }
                if !tokens.get(j).is_some_and(|t| t.kind == TokKind::LParen) { break; }
                let open = j;
                let Some(abs_end) = paren_ends[base + open] else {
                    on_event(CteEvent::Opaque(&tokens[open], "UNCLOSED_PAREN"));
                    return;
                };
                let end = abs_end - base;
                if end > open + 1 {
                    on_event(CteEvent::Body { base: base + open + 1, tokens: &tokens[open + 1..end - 1] });
                }
                j = skip_cte_search_and_cycle(tokens, end);
                if let Some(tok) = tokens.get(j)
                    && (tok.is_kw("SEARCH") || tok.is_kw("CYCLE"))
                {
                    let label = if tok.is_kw("SEARCH") { "SEARCH" } else { "CYCLE" };
                    on_event(CteEvent::Opaque(tok, label));
                    break;
                }
                if tokens.get(j).is_some_and(|t| t.kind == TokKind::Comma) { j += 1; continue; }
                break;
            }
            i = j;
            continue;
        }
        i += 1;
    }
}

fn has_opaque_cte_clause_at(tokens: &[Tok], base: usize, depth: usize, paren_ends: &[Option<usize>]) -> Option<&'static str> {
    if depth > MAX_CTE_DEPTH {
        return Some("CTE_DEPTH_LIMIT");
    }
    if tokens.first().is_some_and(|t| t.is_kw("EXPLAIN")) {
        let body = explain_analyzed_body(tokens)?;
        return has_opaque_cte_clause_at(body, base + slice_offset(tokens, body), depth + 1, paren_ends);
    }
    if tokens.first().is_some_and(|t| t.is_kw("COPY")) && tokens.get(1).is_some_and(|t| t.kind == TokKind::LParen) {
        let Some(abs_end) = paren_ends[base + 1] else {
            return Some("UNCLOSED_PAREN");
        };
        let end = abs_end - base;
        return (end > 2).then(|| has_opaque_cte_clause_at(&tokens[2..end - 1], base + 2, depth + 1, paren_ends)).flatten();
    }
    let mut found = None;
    scan_with_ctes(tokens, base, paren_ends, &mut |ev| {
        if found.is_some() { return; }
        match ev {
            CteEvent::Body { base: body_base, tokens: body } => {
                found = has_opaque_cte_clause_at(body, body_base, depth + 1, paren_ends);
            }
            CteEvent::Opaque(_tok, label) => found = Some(label),
        }
    });
    found
}

fn check_unbounded_dml_in_at(
    tokens: &[Tok],
    base: usize,
    depth: usize,
    paren_ends: &[Option<usize>],
    out: &mut Vec<(usize, &'static str)>,
) {
    if depth > MAX_CTE_DEPTH {
        out.push((tokens.first().map_or(1, |t| t.line), "CTE_DEPTH_LIMIT"));
        return;
    }
    if tokens.first().is_some_and(|t| t.is_kw("EXPLAIN")) {
        if let Some(body) = explain_analyzed_body(tokens) {
            check_unbounded_dml_in_at(body, base + slice_offset(tokens, body), depth + 1, paren_ends, out);
        }
        return;
    }
    if tokens.first().is_some_and(|t| t.is_kw("COPY")) && tokens.get(1).is_some_and(|t| t.kind == TokKind::LParen) {
        let Some(abs_end) = paren_ends[base + 1] else {
            out.push((tokens[1].line, "UNCLOSED_PAREN"));
            return;
        };
        let end = abs_end - base;
        if end > 2 {
            check_unbounded_dml_in_at(&tokens[2..end - 1], base + 2, depth + 1, paren_ends, out);
        }
        return;
    }
    let verb_idx = main_verb_index(tokens, base, paren_ends).unwrap_or(0);
    if let Some(TokKind::Word(w)) = tokens.get(verb_idx).map(|t| &t.kind)
        && matches!(w.as_str(), "UPDATE" | "DELETE" | "MERGE")
        && !has_top_level_kw(tokens, verb_idx + 1, "WHERE")
    {
        let label = match w.as_str() { "UPDATE" => "UPDATE", "DELETE" => "DELETE", _ => "MERGE" };
        out.push((tokens.get(verb_idx).map_or(1, |t| t.line), label));
    }
    scan_with_ctes(tokens, base, paren_ends, &mut |ev| match ev {
        CteEvent::Body { base: body_base, tokens: body } => {
            check_unbounded_dml_in_at(body, body_base, depth + 1, paren_ends, out);
        }
        CteEvent::Opaque(tok, label) => out.push((tok.line, label)),
    });
}

fn opaque_dml_message(label: &str, policy: &str) -> String {
    match label {
        "SEARCH" | "CYCLE" => format!("{label} clause is blocked by {policy} policy"),
        "CTE_DEPTH_LIMIT" => format!(
            "CTE nesting exceeds maximum depth ({MAX_CTE_DEPTH}) and is blocked by {policy} policy"
        ),
        "UNCLOSED_PAREN" => {
            format!("unclosed parenthesis in CTE or COPY query is blocked by {policy} policy")
        }
        _ if policy == "block_ddl" => format!("DDL/opaque statement ({label}) is blocked by policy"),
        _ => format!("{label} statement is blocked by {policy} policy"),
    }
}

fn is_non_table_on_target(tok: &Tok) -> bool {
    matches!(&tok.kind, TokKind::Word(w) if matches!(w.as_str(),
        "CONFLICT" | "CONSTRAINT" | "DATABASE" | "SCHEMA" | "FUNCTION" | "PROCEDURE"
        | "SEQUENCE" | "TYPE" | "DOMAIN" | "EXTENSION" | "LANGUAGE" | "TABLESPACE" | "ALL" | "DEFAULT" | "ONLY" | "UPDATE"))
}

type TableRefSpan = (String, usize, usize);
type TableRefsAndAliases = (Vec<TableRefSpan>, BTreeMap<String, String>);

fn extract_referenced_tables(tokens: &[Tok]) -> TableRefsAndAliases {
    let (mut refs, mut aliases, mut merge_depth) = (Vec::new(), BTreeMap::new(), None::<usize>);
    let (mut paren_stack, mut from_stack, mut after_join, mut i) = (Vec::<bool>::new(), vec![false], false, 0usize);
    while i < tokens.len() {
        let tok = &tokens[i];
        if tok.kind == TokKind::LParen {
            paren_stack.push(i > 0 && (tokens[i - 1].is_kw("EXTRACT") || tokens[i - 1].is_kw("SUBSTRING") || tokens[i - 1].is_kw("TRIM")));
            from_stack.push(false); i += 1; continue;
        }
        if tok.kind == TokKind::RParen { paren_stack.pop(); if from_stack.len() > 1 { from_stack.pop(); } after_join = false; i += 1; continue; }
        if matches!(&tok.kind, TokKind::Word(w) if matches!(w.as_str(), "WHERE" | "GROUP" | "ORDER" | "HAVING" | "LIMIT" | "OFFSET" | "FETCH" | "WINDOW" | "UNION" | "INTERSECT" | "EXCEPT" | "RETURNING" | "SET" | "FOR" | "VALUES" | "SELECT" | "INTO")) {
            after_join = false; if let Some(top) = from_stack.last_mut() { *top = false; }
        }
        if tok.is_kw("MERGE") { merge_depth = Some(paren_stack.len()); }
        let in_expr_from = paren_stack.last().copied().unwrap_or(false);
        let is_merge_on = tok.is_kw("ON") && merge_depth == Some(paren_stack.len());
        let is_join_cond = (after_join && (tok.is_kw("ON") || tok.is_kw("USING"))) || is_merge_on;
        if is_join_cond { after_join = false; if is_merge_on { merge_depth = None; } i += 1; continue; }
        if tok.is_kw("JOIN") { after_join = true; }
        if tok.is_kw("FROM") && !in_expr_from && let Some(top) = from_stack.last_mut() { *top = true; }
        let is_from_comma = tok.kind == TokKind::Comma && from_stack.last().copied().unwrap_or(false);
        let is_on_table = tok.is_kw("ON") && !tokens.get(i + 1).is_some_and(is_non_table_on_target);
        let is_list_kw = (tok.is_kw("FROM") && !in_expr_from) || is_from_comma || tok.is_kw("TRUNCATE") || tok.is_kw("LOCK") || tok.is_kw("TABLE") || tok.is_kw("USING") || is_on_table;
        let triggers_table = is_list_kw || tok.is_kw("JOIN") || tok.is_kw("INTO") || tok.is_kw("UPDATE") || tok.is_kw("COPY");
        if triggers_table {
            let mut j = i + 1;
            if (tok.is_kw("TRUNCATE") || tok.is_kw("LOCK") || tok.is_kw("ON")) && tokens.get(j).is_some_and(|t| t.is_kw("TABLE")) { j += 1; }
            while tokens.get(j).is_some_and(|t| t.is_kw("ONLY") || t.is_kw("LATERAL")) { j += 1; }
            if tokens.get(j).is_some_and(|t| t.is_kw("IF")) && tokens.get(j + 1).is_some_and(|t| t.is_kw("EXISTS")) { j += 2; }
            if tokens.get(j).is_some_and(|t| t.is_kw("IF")) && tokens.get(j + 1).is_some_and(|t| t.is_kw("NOT")) && tokens.get(j + 2).is_some_and(|t| t.is_kw("EXISTS")) { j += 3; }
            let is_action_update = tok.is_kw("UPDATE") && i > 0 && (tokens[i - 1].is_kw("ON") || tokens[i - 1].is_kw("DO") || tokens[i - 1].is_kw("FOR"));
            let is_dml_into = tok.is_kw("INTO") && i > 0 && (tokens[i - 1].is_kw("INSERT") || tokens[i - 1].is_kw("MERGE"));
            let track_alias = (tok.is_kw("FROM") && !in_expr_from) || is_from_comma || tok.is_kw("JOIN") || tok.is_kw("UPDATE") || tok.is_kw("USING") || is_dml_into;
            let fn_call_ok = tok.is_kw("FROM") || is_from_comma || tok.is_kw("JOIN") || tok.is_kw("USING");
            if !is_action_update {
                loop {
                    while tokens.get(j).is_some_and(|t| t.is_kw("ONLY") || t.is_kw("LATERAL")) { j += 1; }
                    let Some(next_tok) = tokens.get(j) else { break };
                    let tbl_name = if next_tok.kind == TokKind::LParen {
                        if !(is_list_kw && !tok.is_kw("USING") && !tok.is_kw("ON")) { break; }
                        j = skip_parens(tokens, j); None
                    } else if next_tok.is_kw("SET") || next_tok.is_kw("KEY") || next_tok.is_kw("NO") || next_tok.is_kw("WHERE") || next_tok.is_kw("OF") {
                        break;
                    } else if let Some((name, end_j)) = read_qualified_name(tokens, j) {
                        refs.push((name.clone(), j, end_j)); j = end_j;
                        if fn_call_ok && tokens.get(j).is_some_and(|t| t.kind == TokKind::LParen) { j = skip_parens(tokens, j); }
                        Some(name)
                    } else { break };
                    if tokens.get(j).is_some_and(|t| t.is_kw("AS")) {
                        j += 1;
                        if let Some(a) = tokens.get(j).and_then(Tok::ident_lower) {
                            if track_alias && let Some(ref tn) = tbl_name { aliases.insert(a, tn.clone()); }
                            j += 1;
                        }
                    } else if let Some(a) = tokens.get(j).filter(|t| !is_table_list_end(t) && t.kind != TokKind::Comma && t.kind != TokKind::LParen).and_then(Tok::ident_lower) {
                        if track_alias && let Some(ref tn) = tbl_name { aliases.insert(a, tn.clone()); }
                        j += 1;
                    }
                    if !is_list_kw { break; }
                    if tokens.get(j).is_some_and(|t| t.kind == TokKind::LParen) { j = skip_parens(tokens, j); }
                    if tokens.get(j).is_some_and(|t| t.kind == TokKind::Comma) { j += 1; continue; }
                    break;
                }
            }
        }
        i += 1;
    }
    (refs, aliases)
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
    for start in 0..chain.len() {
        let suffix = chain[start..].join(".");
        if let Some(r) = rules.get(&suffix) { return Some(r.as_str()); }
    }
    if chain.len() == 2 {
        let tail = format!(".{}.{}", chain[0], chain[1]);
        return rules.iter().find(|r| r.split('.').count() == 3 && r.ends_with(&tail)).map(String::as_str);
    }
    None
}

fn is_explainable_verb(verb: &str) -> bool {
    matches!(verb, "SELECT" | "WITH" | "INSERT" | "UPDATE" | "DELETE" | "VALUES" | "TABLE" | "MERGE")
}

fn snippet_of(sql: &str, tokens: &[Tok]) -> String {
    let (Some(first), Some(last)) = (tokens.first(), tokens.last()) else { return String::new() };
    let compact = sql.get(first.start..last.end).unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.len() > 96 {
        let mut end = 93;
        while !compact.is_char_boundary(end) { end -= 1; }
        format!("{}...", &compact[..end])
    } else { compact }
}

fn is_lexer_desync_guc(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "standard_conforming_strings" | "backslash_quote"
    )
}

fn check_lexer_desync_stmt(tokens: &[Tok]) -> Option<&'static str> {
    let mut i = 0usize;
    while i < tokens.len() {
        let tok = &tokens[i];
        if tok.is_kw("SET") {
            let mut j = i + 1;
            if tokens.get(j).is_some_and(|t| t.is_kw("LOCAL") || t.is_kw("SESSION")) {
                j += 1;
            }
            if let Some(guc) = tokens.get(j).and_then(Tok::ident_lower)
                && is_lexer_desync_guc(&guc)
            {
                return Some("changing standard_conforming_strings or backslash_quote is rejected for lexer safety");
            }
        } else if tok.is_kw("RESET") {
            if let Some(target) = tokens.get(i + 1).and_then(Tok::ident_lower)
                && (target == "all" || is_lexer_desync_guc(&target))
            {
                return Some("RESET standard_conforming_strings/backslash_quote/ALL is rejected for lexer safety");
            }
        } else if tok.ident_lower().as_deref() == Some("set_config")
            && tokens.get(i + 1).is_some_and(|t| t.kind == TokKind::LParen)
        {
            let mut depth = 0usize;
            let mut first_arg_plain = true;
            let mut saw_str = false;
            let mut arg_val = String::new();
            for atok in &tokens[i + 1..] {
                match &atok.kind {
                    TokKind::LParen => {
                        depth += 1;
                        if depth > 1 {
                            first_arg_plain = false;
                        }
                    }
                    TokKind::RParen => {
                        if depth == 1 {
                            break;
                        }
                        depth = depth.saturating_sub(1);
                    }
                    TokKind::StringLit(s) if depth == 1 => {
                        if saw_str {
                            first_arg_plain = false;
                        }
                        saw_str = true;
                        arg_val.push_str(&s.to_ascii_lowercase());
                    }
                    TokKind::EscStringLit | TokKind::UnicodeEscape => {
                        return Some("set_config with escaped string argument is rejected for lexer safety");
                    }
                    TokKind::Comma if depth == 1 => break,
                    _ if depth >= 1 => {
                        first_arg_plain = false;
                        if let Some(w) = atok.ident_lower()
                            && is_lexer_desync_guc(&w)
                        {
                            return Some("set_config modifying standard_conforming_strings or backslash_quote is rejected");
                        }
                    }
                    _ => {}
                }
            }
            if is_lexer_desync_guc(&arg_val) || !saw_str || !first_arg_plain {
                return Some("set_config targeting string-escaping settings or dynamic names is rejected for lexer safety");
            }
        }
        i += 1;
    }
    None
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
        assert!(check_sql("DELETE FROM users WHERE id IN (SELECT id FROM t);", &policy, None, None).unwrap().ok);
        let r_cte = check_sql("WITH x AS (SELECT id FROM t WHERE active) DELETE FROM users;", &policy, None, None).unwrap();
        assert!(!r_cte.ok && r_cte.violations[0].rule == "block_unbounded_dml");
    }

    #[test]
    fn comments_and_string_literals_are_ignored() {
        let policy = GuardPolicy { block_unbounded_dml: true, block_ddl: true, block_truncate: true, block_drop: true, deny_tables: ["secrets".to_string()].into_iter().collect(), ..GuardPolicy::default() };
        let sql = "-- DROP TABLE secrets;\n/* TRUNCATE secrets; /* nested DELETE FROM users */ */\nSELECT 'DELETE FROM t', E'it\\'s DROP TABLE secrets', $tag$TRUNCATE secrets$tag$;";
        let r = check_sql(sql, &policy, None, None).unwrap();
        assert!(r.ok, "unexpected violations: {:?}", r.violations);
        assert_eq!(r.statements_checked, 1);
    }

    #[test]
    fn drop_truncate_ddl_and_denied_tables_fire() {
        let policy = GuardPolicy { block_ddl: true, block_truncate: true, block_drop: true, deny_tables: ["audit_log".to_string(), "priv.secrets".to_string()].into_iter().collect(), mask_columns: ["email".to_string()].into_iter().collect(), ..GuardPolicy::default() };
        let r = check_sql("DROP TABLE public.audit_log; TRUNCATE users; SELECT email FROM priv.secrets;", &policy, None, None).unwrap();
        assert!(!r.ok);
        let rules: Vec<&str> = r.violations.iter().map(|v| v.rule).collect();
        for expected in ["block_drop", "block_truncate", "block_ddl", "deny_table", "mask_column"] {
            assert!(rules.contains(&expected), "{rules:?}");
        }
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
        let p = GuardPolicy { block_unbounded_dml: true, deny_tables: ["public.secrets".into(), "données".into()].into_iter().collect(), mask_columns: ["users.ssn".into()].into_iter().collect(), ..GuardPolicy::default() };
        assert!(!check_sql("WITH d AS (DELETE FROM users) SELECT 1", &p, None, None).unwrap().ok);
        assert!(check_sql("WITH d AS (DELETE FROM users WHERE id = 1) SELECT 1", &p, None, None).unwrap().ok);
        for s in ["SELECT 1 FROM ok a, secrets b", "COPY secrets TO STDOUT", "LOCK TABLE ok, secrets IN ACCESS EXCLUSIVE MODE", "SELECT users.ssn FROM users", "SELECT u.ssn FROM users u", "SELECT u.ssn FROM ok o JOIN public.users u ON u.id = o.id", "SELECT * FROM données", "DROP TABLE ok, secrets", "DELETE FROM ok USING secrets WHERE id = 1", "GRANT SELECT ON secrets TO public", "EXPLAIN (ANALYZE) DELETE FROM users", "EXPLAIN (ANALYZE) (DELETE FROM users)", "MERGE INTO users u USING src s ON u.id = s.id WHEN MATCHED THEN DELETE", "SELECT * FROM (WITH d AS (DELETE FROM users) SELECT 1 FROM d) s"] {
            assert!(!check_sql(s, &p, None, None).unwrap().ok, "expected blocked: {s}");
        }
        let m = GuardPolicy { deny_tables: ["u".into()].into_iter().collect(), mask_columns: ["public.users.ssn".into()].into_iter().collect(), ..GuardPolicy::default() };
        let mr = check_sql("MERGE INTO t AS u USING src s ON u.id = s.id WHEN MATCHED THEN UPDATE SET x = 1", &m, None, None).unwrap();
        assert!(mr.ok, "MERGE ON should not trigger false table ref: {:?}", mr.violations);
        for s in ["SELECT u.ssn FROM users u", "INSERT INTO users u (ssn) VALUES ('x') RETURNING u.ssn", "MERGE INTO users AS u USING src s ON u.id = s.id WHEN MATCHED THEN UPDATE SET x = u.ssn"] {
            assert!(check_sql(s, &m, None, None).unwrap().violations.iter().any(|v| v.rule == "mask_column"), "expected mask_column: {s}");
        }
        assert!(is_explainable_verb("MERGE"));
        let ddl = GuardPolicy { block_ddl: true, ..GuardPolicy::default() };
        for s in ["DO $$ BEGIN END $$", "CALL p()", "PREPARE q AS SELECT 1", "EXECUTE q", "SET x=1", "COPY t TO STDOUT", "VACUUM t", "ANALYZE t", "REFRESH MATERIALIZED VIEW m", "SECURITY LABEL ON TABLE t IS 'x'", "EXPLAIN (ANALYZE) CREATE TABLE x AS SELECT 1", "EXPLAIN (ANALYZE) (CREATE TABLE x AS SELECT 1)", "EXPLAIN (ANALYSE) CREATE TABLE x AS SELECT 1", "REASSIGN OWNED BY a TO b", "IMPORT FOREIGN SCHEMA s FROM SERVER srv INTO l", "RESET ALL", "DISCARD ALL", "LOCK TABLE t", "LOAD 'x'", "CHECKPOINT", "SELECT * INTO new_t FROM old_t", "EXPLAIN (ANALYSE) SELECT * INTO new_t FROM old_t"] {
            assert!(!check_sql(s, &ddl, None, None).unwrap().ok, "expected blocked: {s}");
        }
        assert!(check_sql("SELECT CASE WHEN a=1 THEN 'x' ELSE'a\\' END", &ddl, None, None).unwrap().ok);
        assert!(check_sql("EXPLAIN (ANALYZE FALSE) CREATE TABLE x AS SELECT 1", &ddl, None, None).unwrap().ok);
        // Wave 46: B-P0-1 & B-P1-5 (all 7 bypasses + Auditor B repros).
        for s in ["SELECT $é$'$é$; DELETE FROM users; --'", "SELECT E'a'\n'\\''; DELETE FROM users; --'", "SELECT $é$'$é$; DO $x$ BEGIN END $x$; --'", "SELECT U&\"users\"", "SELECT u&'\\0061'", "WITH values AS (SELECT 1) DELETE FROM users", "COPY (DELETE FROM users) TO STDOUT", "EXPLAIN (ANALYZE) EXECUTE q", "EXPLAIN (ANALYSE) DO $$ BEGIN END $$", "SELECT ssn FROM users", "SELECT 1 FROM a JOIN b ON a.id = b.id, secrets", "SELECT 1 FROM generate_series(1, 2) g, secrets", "SELECT 1 FROM a, LATERAL (SELECT 1) x, secrets"] {
            assert!(!check_sql(s, &p, None, None).unwrap().ok, "expected Wave 46 bypass blocked: {s}");
        }
        assert!(!check_sql("EXPLAIN (ANALYZE) EXECUTE q", &GuardPolicy { block_drop: true, ..GuardPolicy::default() }, None, None).unwrap().ok);
        assert!(!check_sql("EXPLAIN (ANALYSE) DO $$ BEGIN END $$", &GuardPolicy { block_truncate: true, ..GuardPolicy::default() }, None, None).unwrap().ok);
        // Wave 47: B-P0-1 bare CR comment terminator, B-P0-2 lexer-desync GUCs/set_config,
        // B-P1-2 CTE SEARCH/CYCLE, and B-P2-4 British ANALYSE.
        let cr_res = check_sql("SELECT 1 -- hi\r; DROP TABLE secrets", &p, None, None).unwrap();
        assert!(!cr_res.ok && cr_res.violations.iter().any(|v| v.rule == "deny_table"), "{:?}", cr_res.violations);
        assert!(check_sql("-- hi\r\nSELECT 1", &p, None, None).unwrap().ok);
        assert!(!check_sql("ANALYSE users", &ddl, None, None).unwrap().ok);
        assert!(!check_sql("WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) SEARCH DEPTH FIRST BY n SET ord DELETE FROM users", &p, None, None).unwrap().ok);
        assert!(!check_sql("WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle USING path SELECT * INTO new_t FROM r", &ddl, None, None).unwrap().ok);
        assert!(!check_sql("WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) SEARCH BREADTH FIRST BY n SET ord CYCLE n SET is_cycle TO 'Y' DEFAULT 'N' USING path DELETE FROM users", &p, None, None).unwrap().ok);
        let empty = GuardPolicy::default();
        for q in [
            "SET standard_conforming_strings = off",
            "SET LOCAL backslash_quote = on",
            "SET SESSION Standard_Conforming_Strings TO off",
            "RESET standard_conforming_strings",
            "RESET ALL",
            "SELECT set_config('standard_conforming_strings', 'off', false)",
            "SELECT pg_catalog.set_config('backslash_quote', 'on', true)",
            "SELECT \"set_config\"($t$standard_conforming_strings$t$, 'off', false)",
            "SELECT set_config(E'standard_conforming_strings', 'off', false)",
            "SELECT set_config(U&'\\0073tandard_conforming_strings', 'off', false)",
            "SELECT set_config('standard_' || 'conforming_strings', 'off', false)",
        ] {
            let r = check_sql(q, &empty, None, None).unwrap();
            assert!(!r.ok, "expected lexer-desync rejected even with empty policy: {q}");
        }
        assert!(check_sql("SELECT set_config('search_path', 'public', true)", &empty, None, None).unwrap().ok);
        assert!(check_sql("SET work_mem = '64MB'", &empty, None, None).unwrap().ok);
        // Wave 48: B-P1-1 multi-column CTE SEARCH ... BY col1, col2 SET ord.
        assert!(!check_sql("WITH RECURSIVE r(a, b) AS (SELECT 1, 2 UNION ALL SELECT a+1, b FROM r WHERE a<3) SEARCH DEPTH FIRST BY a, b SET ord DELETE FROM users", &p, None, None).unwrap().ok);
        assert!(!check_sql("WITH RECURSIVE r(a, b) AS (SELECT 1, 2 UNION ALL SELECT a+1, b FROM r WHERE a<3) SEARCH BREADTH FIRST BY a, b SET ord SELECT * INTO new_t FROM r", &ddl, None, None).unwrap().ok);
        assert!(!check_sql("WITH RECURSIVE r(a, b) AS (SELECT 1, 2 UNION ALL SELECT a+1, b FROM r WHERE a<3) SEARCH DEPTH FIRST BY a, b SET ord, d AS (DELETE FROM users) SELECT * FROM r", &p, None, None).unwrap().ok);
        assert!(!check_sql("EXPLAIN (ANALYZE) WITH RECURSIVE r(a, b) AS (SELECT 1, 2 UNION ALL SELECT a+1, b FROM r WHERE a<3) SEARCH BREADTH FIRST BY a, b SET ord DELETE FROM users", &p, None, None).unwrap().ok);
        // Wave 49: B-P1-1b `set` as an unreserved column identifier inside CTE SEARCH/CYCLE.
        assert!(!check_sql("WITH RECURSIVE r(a, set) AS (SELECT 1, 2 UNION ALL SELECT a+1, set FROM r WHERE a<3) SEARCH DEPTH FIRST BY a, set SET ord SELECT * INTO new_t FROM r", &ddl, None, None).unwrap().ok);
        assert!(!check_sql("WITH RECURSIVE r(set, b) AS (SELECT 1, 2 UNION ALL SELECT set+1, b FROM r WHERE set<3) SEARCH BREADTH FIRST BY set, b SET ord SELECT * INTO new_t FROM r", &ddl, None, None).unwrap().ok);
        assert!(!check_sql("WITH RECURSIVE r(set, b) AS (SELECT 1, 2 UNION ALL SELECT set+1, b FROM r WHERE set<3) CYCLE set, b SET is_cycle TO 'Y' DEFAULT 'N' USING path SELECT * INTO new_t FROM r", &ddl, None, None).unwrap().ok);
        assert!(!check_sql("WITH RECURSIVE r(a, set) AS (SELECT 1, 2 UNION ALL SELECT a+1, set FROM r WHERE a<3) CYCLE a, set SET set USING path DELETE FROM users", &p, None, None).unwrap().ok);
        assert!(!check_sql("WITH RECURSIVE r(a, set) AS (SELECT 1, 2 UNION ALL SELECT a+1, set FROM r WHERE a<3) SEARCH DEPTH FIRST BY a, set SET ord, d AS (DELETE FROM users) SELECT * FROM r", &p, None, None).unwrap().ok);
        // Wave 50: malformed CYCLE missing its own USING must not swallow DELETE FROM users USING t.
        let dml_only = GuardPolicy { block_unbounded_dml: true, ..GuardPolicy::default() };
        for malformed in [
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle DELETE FROM users USING t",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 'Y' DELETE FROM users USING t",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 'Y' DEFAULT 'N' DELETE FROM users USING t",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 'Y' DEFAULT 'N' USING 'bad' DELETE FROM users USING t",
            "EXPLAIN (ANALYZE) WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle DELETE FROM users USING t",
        ] {
            let res = check_sql(malformed, &dml_only, None, None).unwrap();
            assert!(!res.ok, "expected malformed CYCLE blocked: {malformed}");
        }
        // Valid CYCLE with TO/DEFAULT (including string/numeric/cast forms) still parses through to the main verb.
        assert!(check_sql("WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 'Y' DEFAULT 'N' USING path SELECT * FROM r", &dml_only, None, None).unwrap().ok);
        assert!(check_sql("WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 1 DEFAULT 0 USING path SELECT * FROM r", &dml_only, None, None).unwrap().ok);
        assert!(check_sql("WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 'Y'::text DEFAULT 'N'::text USING path DELETE FROM users USING t WHERE users.id = t.id", &dml_only, None, None).unwrap().ok);
        assert!(!check_sql("WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO -1 DEFAULT 0 USING path DELETE FROM users USING t", &dml_only, None, None).unwrap().ok);
        // Wave 51: AexprConst allowlist for CYCLE TO/DEFAULT (valid forms pass; adversarial forms fail closed).
        for valid in [
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO true DEFAULT false USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO NULL DEFAULT 'N' USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO -1.5e-2 DEFAULT +0.5 USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO DATE '2026-01-01' DEFAULT TIMESTAMP WITH TIME ZONE '2026-01-01' USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 'Y'::pg_catalog.varchar(10) DEFAULT 'N'::text USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO ARRAY[1, 2]::int[] DEFAULT ARRAY[]::int[] USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO (1 + 2) DEFAULT ('a' || 'b') USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO -(1) DEFAULT (+2) USING path SELECT * FROM r",
        ] {
            let res = check_sql(valid, &dml_only, None, None).unwrap();
            assert!(res.ok, "expected valid CYCLE const allowed: {valid} -> {:?}", res.violations);
        }
        let all_policies = GuardPolicy { block_unbounded_dml: true, block_ddl: true, block_drop: true, block_truncate: true, ..GuardPolicy::default() };
        for adv in [
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO (SELECT 1) DEFAULT 0 USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO (1 + (DELETE FROM users)) DEFAULT 0 USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO ((DO $$ BEGIN END $$)) DEFAULT 0 USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO (1; DROP TABLE users) DEFAULT 0 USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO (pg_sleep(1)) DEFAULT 0 USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO ARRAY[(SELECT 1)] DEFAULT ARRAY[0] USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO ARRAY(SELECT 1) DEFAULT ARRAY[0] USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 'Y':: DEFAULT 'N' USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 'Y'::int(SELECT 1) DEFAULT 'N' USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO ((((((((((((((((((1)))))))))))))))))) DEFAULT 0 USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO bare_ident DEFAULT 'N' USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 'Y'::text WITH x AS (SELECT 1) DEFAULT 'N' USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO () DEFAULT 0 USING path SELECT * FROM r",
        ] {
            let res = check_sql(adv, &all_policies, None, None).unwrap();
            assert!(!res.ok, "expected adversarial CYCLE const blocked: {adv}");
            let s1: Vec<_> = res.violations.iter().filter(|v| v.statement_index == 1).collect();
            assert!(!s1.is_empty() && s1.iter().all(|v| v.message.contains("CYCLE")), "expected CYCLE surfaced on stmt 1: {adv} -> {:?}", res.violations);
        }
        // Wave 51: EXPLAIN wrapping malformed CYCLE/SEARCH surfaces CYCLE/SEARCH cleanly.
        let exp_cycle = check_sql(
            "EXPLAIN (ANALYZE) WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO (SELECT 1) DEFAULT 0 USING path SELECT * FROM r",
            &all_policies, None, None,
        ).unwrap();
        assert!(!exp_cycle.ok);
        for rule in ["block_ddl", "block_drop", "block_truncate", "block_unbounded_dml"] {
            assert!(exp_cycle.violations.iter().any(|v| v.rule == rule && v.message.contains("CYCLE")), "expected {rule} to surface CYCLE: {:?}", exp_cycle.violations);
        }
        let exp_search = check_sql(
            "EXPLAIN (ANALYZE) WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) SEARCH DEPTH FIRST BY n SELECT * FROM r",
            &all_policies, None, None,
        ).unwrap();
        assert!(!exp_search.ok);
        for rule in ["block_ddl", "block_drop", "block_truncate", "block_unbounded_dml"] {
            assert!(exp_search.violations.iter().any(|v| v.rule == rule && v.message.contains("SEARCH")), "expected {rule} to surface SEARCH: {:?}", exp_search.violations);
        }
        // Wave 52: B-P1-W51-1 — malformed CYCLE/SEARCH inside COPY (...) and nested WITH fails closed.
        for (sql, label) in [
            (
                "COPY (WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO (SELECT 1) DEFAULT 0 USING path, d AS (DELETE FROM users) SELECT * FROM r) TO STDOUT",
                "CYCLE",
            ),
            (
                "SELECT * FROM (WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO (SELECT 1) DEFAULT 0 USING path, d AS (DELETE FROM users) SELECT * FROM r) s",
                "CYCLE",
            ),
            (
                "COPY (WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) SEARCH DEPTH FIRST BY n, d AS (DELETE FROM users) SELECT * FROM r) TO STDOUT",
                "SEARCH",
            ),
            (
                "SELECT * FROM (WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) SEARCH BREADTH FIRST BY n, d AS (DELETE FROM users) SELECT * FROM r) s",
                "SEARCH",
            ),
            (
                "SELECT * FROM (WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) SEARCH DEPTH FIRST BY n SET ord CYCLE n SET is_cycle TO (SELECT 1) DEFAULT 0 USING path, d AS (DELETE FROM users) SELECT * FROM r) s",
                "CYCLE",
            ),
        ] {
            let res = check_sql(sql, &dml_only, None, None).unwrap();
            assert!(!res.ok, "expected opaque {label} inside nested/COPY WITH blocked: {sql}");
            assert!(
                res.violations.iter().any(|v| v.rule == "block_unbounded_dml" && v.message.contains(label)),
                "expected {label} violation: {sql} -> {:?}",
                res.violations
            );
            // Wave 53: B-P2-3 — block_ddl, block_drop, and block_truncate also fail closed.
            let res_all = check_sql(sql, &all_policies, None, None).unwrap();
            for rule in ["block_ddl", "block_drop", "block_truncate", "block_unbounded_dml"] {
                assert!(
                    res_all.violations.iter().any(|v| v.rule == rule && v.message.contains(label)),
                    "expected {rule} to surface {label}: {sql} -> {:?}",
                    res_all.violations
                );
            }
        }
        // Wave 52: B-P2-W51-3 — valid PG 18.7 AexprConst forms do not false-positive.
        for valid in [
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO timestamp(6) with time zone '2026-01-01' DEFAULT '12:34:56.789'::time(3) without time zone USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 1_000 DEFAULT 1_000.2_5e+1_0 USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 0x10 DEFAULT -0o10 USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 0b10_10 DEFAULT 0x1a_2F USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 1.e2 DEFAULT 1_0.5_0e-2 USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO ARRAY[[1],[2]] DEFAULT ARRAY[[3, 4], [5, 6]]::int[][] USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO interval '1-2' year to month DEFAULT interval '1 2:3:4.5' day to second(3) USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO '1-2'::interval year to month DEFAULT '5'::interval minute USING path SELECT * FROM r",
        ] {
            let res = check_sql(valid, &dml_only, None, None).unwrap();
            assert!(res.ok, "expected valid PG 18.7 CYCLE const allowed: {valid} -> {:?}", res.violations);
        }
        // Invalid PG16+ numeric / multidimensional array / interval qualifier forms still fail closed.
        for bad in [
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 1__000 DEFAULT 0 USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 0x1g DEFAULT 0 USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 0o89 DEFAULT 0 USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 0b12 DEFAULT 0 USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO 1 _000 DEFAULT 0 USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO ARRAY[[(SELECT 1)]] DEFAULT ARRAY[[0]] USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO interval '1' day to (SELECT 1) DEFAULT '0' USING path SELECT * FROM r",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO timestamp(6) with time zone(6) '2026-01-01' DEFAULT '2026-01-01' USING path SELECT * FROM r",
        ] {
            let res = check_sql(bad, &all_policies, None, None).unwrap();
            assert!(!res.ok, "expected invalid CYCLE const rejected: {bad}");
        }
        // Wave 54: B-3 & B-12 — MAX_CTE_DEPTH fail-closed, unclosed-paren guard, and dedup.
        let mut deep_sql = String::from("SELECT 1");
        for i in 0..100 {
            deep_sql = format!("WITH c{i} AS ({deep_sql}) SELECT * FROM c{i}");
        }
        let deep_res = check_sql(&deep_sql, &all_policies, None, None).unwrap();
        assert!(!deep_res.ok, "expected 100-deep nested CTE to fail closed");
        let deep_dml: Vec<_> = deep_res.violations.iter().filter(|v| v.rule == "block_unbounded_dml").collect();
        assert_eq!(deep_dml.len(), 1, "expected deduped CTE_DEPTH_LIMIT violation: {:?}", deep_dml);
        assert!(deep_dml[0].message.contains("maximum depth"), "{:?}", deep_dml[0]);

        // Sibling CTEs (flat, not nested) do not trip MAX_CTE_DEPTH.
        let siblings = (0..80).map(|i| format!("c{i} AS (SELECT {i})")).collect::<Vec<_>>().join(", ");
        let sib_sql = format!("WITH {siblings} SELECT 1");
        assert!(check_sql(&sib_sql, &all_policies, None, None).unwrap().ok);

        // Unclosed paren in CTE or COPY fails closed cleanly (no last-token truncation).
        for unclosed in ["WITH x AS (DELETE FROM users", "COPY (DELETE FROM users"] {
            let res = check_sql(unclosed, &dml_only, None, None).unwrap();
            assert!(!res.ok, "expected unclosed paren blocked: {unclosed}");
            let dml_vs: Vec<_> = res.violations.iter().filter(|v| v.rule == "block_unbounded_dml").collect();
            assert_eq!(dml_vs.len(), 1, "expected single deduped violation: {unclosed} -> {:?}", dml_vs);
            assert!(dml_vs[0].message.contains("unclosed parenthesis"), "{:?}", dml_vs[0]);
        }

        // Wave 55: B-P2-4 — block_drop / block_truncate / block_ddl emit readable messages (no raw labels).
        let mut deep_70 = String::from("SELECT 1");
        for i in 0..70 {
            deep_70 = format!("WITH c{i} AS ({deep_70}) SELECT * FROM c{i}");
        }
        let drop_only = GuardPolicy { block_drop: true, ..GuardPolicy::default() };
        let drop_res = check_sql(&deep_70, &drop_only, None, None).unwrap();
        assert!(!drop_res.ok, "expected 70-deep nested CTE to be blocked by block_drop");
        assert_eq!(drop_res.violations.len(), 1);
        assert_eq!(drop_res.violations[0].rule, "block_drop");
        assert!(drop_res.violations[0].message.contains("maximum depth"), "{:?}", drop_res.violations[0]);
        assert!(!drop_res.violations[0].message.contains("CTE_DEPTH_LIMIT"), "{:?}", drop_res.violations[0]);

        for rule in ["block_drop", "block_truncate", "block_ddl"] {
            let p = GuardPolicy {
                block_drop: rule == "block_drop",
                block_truncate: rule == "block_truncate",
                block_ddl: rule == "block_ddl",
                ..GuardPolicy::default()
            };
            let res = check_sql("WITH x AS (DELETE FROM users", &p, None, None).unwrap();
            assert!(!res.ok, "expected unclosed paren blocked by {rule}");
            let v = res.violations.iter().find(|v| v.rule == rule).expect("violation");
            assert!(v.message.contains("unclosed parenthesis"), "{rule}: {v:?}");
            assert!(!v.message.contains("UNCLOSED_PAREN"), "{rule}: {v:?}");
        }

        // Malformed CYCLE emits only one block_unbounded_dml violation (deduped).
        let cyc_dedup = check_sql(
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) CYCLE n SET is_cycle TO (SELECT 1) DEFAULT 0 USING path SELECT * FROM r",
            &dml_only, None, None,
        ).unwrap();
        let cyc_vs: Vec<_> = cyc_dedup.violations.iter().filter(|v| v.rule == "block_unbounded_dml").collect();
        assert_eq!(cyc_vs.len(), 1, "expected single deduped CYCLE violation: {:?}", cyc_vs);
    }
}
