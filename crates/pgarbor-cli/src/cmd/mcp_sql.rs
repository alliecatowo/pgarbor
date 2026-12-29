//! SQL lexer and conservative guard helpers shared by `pgarbor mcp`.

use pgarbor_common::{PgError, SqlState};

pub(super) const BRANCH_MUTATION_FNS: &[&str] = &[
    "pgarbor_create_branch",
    "pgarbor_create_branch_at",
    "pgarbor_delete_branch",
    "pgarbor_reset_branch",
    "pgarbor_reset_branch_to_snapshot",
    "pgarbor_rewind_branch",
    "pgarbor_rename_branch",
    "pgarbor_create_snapshot",
];

pub(super) const FORBIDDEN_READ_ONLY_KEYWORDS: &[&str] = &[
    "insert", "update", "delete", "merge", "drop", "create", "alter", "truncate", "copy",
    "grant", "revoke", "do", "call", "set", "reset", "vacuum", "analyze", "reindex",
    "lock", "into", "commit", "rollback", "begin", "savepoint", "prepare", "execute",
    "deallocate", "discard", "load", "listen", "notify", "unlisten", "cluster",
    "checkpoint", "refresh", "reassign", "abort",
];

pub(super) const FORBIDDEN_READ_ONLY_FUNCTIONS: &[&str] = &[
    "set_config", "pgarbor_delete_branch", "pgarbor_reset_branch", "pgarbor_rename_branch",
    "pgarbor_create_branch", "pgarbor_create_branch_at", "pgarbor_reset_branch_to_snapshot",
    "pgarbor_rewind_branch", "pgarbor_create_snapshot", "pgarbor_read_csv", "pgarbor_read_jsonl",
    "pgarbor_file_schema", "pg_read_file", "pg_read_binary_file", "pg_ls_dir",
    "pg_advisory_lock", "pg_advisory_xact_lock", "pg_try_advisory_lock", "pg_try_advisory_xact_lock",
    "pg_advisory_lock_shared", "pg_advisory_xact_lock_shared", "pg_advisory_unlock",
    "pg_advisory_unlock_shared", "pg_advisory_unlock_all",
    "pg_cancel_backend", "pg_terminate_backend", "pg_create_logical_replication_slot",
    "nextval", "setval", "lo_import", "lo_export", "lo_create", "lo_creat", "lo_from_bytea",
    "lo_put", "lo_truncate", "lo_truncate64", "lo_unlink", "pg_stat_reset",
    "pg_notify", "pg_reload_conf", "pg_rotate_logfile", "pg_stat_file",
    "pg_ls_logdir", "pg_ls_waldir", "pg_ls_tmpdir", "pg_ls_replslotdir",
    "pg_ls_archive_statusdir", "pg_ls_logicalmapdir", "pg_ls_logicalsnapdir",
    "pg_ls_summariesdir", "query_to_xml_and_xmlschema", "query_to_xmlschema",
];

const FORBIDDEN_FILTER_KEYWORDS: &[&str] = &[
    "union", "intersect", "except", "order", "limit", "offset", "fetch",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SqlScanTok {
    Word(String),
    Ident(String),
    Str(String),
    LParen,
    RParen,
    Semi,
}

fn is_ident_cont_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

/// Tokenize SQL handling comments, `''`/`E'...'`/`$tag$` strings, parentheses, and `"..."` identifiers.
/// Returns `Err(reason)` on unterminated comments, strings, or quoted identifiers.
pub(super) fn scan_sql_tokens(sql: &str) -> Result<Vec<SqlScanTok>, &'static str> {
    let bytes = sql.as_bytes();
    let (mut i, mut out) = (0usize, Vec::new());
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth != 0 {
                return Err("unterminated block comment");
            }
            continue;
        }
        match b {
            b';' => { out.push(SqlScanTok::Semi); i += 1; continue; }
            b'(' => { out.push(SqlScanTok::LParen); i += 1; continue; }
            b')' => { out.push(SqlScanTok::RParen); i += 1; continue; }
            _ => {}
        }
        let prev_is_ident = i.checked_sub(1).and_then(|p| bytes.get(p)).is_some_and(|p| is_ident_cont_byte(*p));
        if (b == b'E' || b == b'e') && !prev_is_ident && bytes.get(i + 1) == Some(&b'\'') {
            i += 2;
            let (mut raw, mut closed) = (Vec::new(), false);
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    if let Some(&esc) = bytes.get(i + 1) {
                        raw.push(esc);
                        i += 2;
                    } else {
                        i = bytes.len();
                    }
                } else if bytes[i] == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        raw.push(b'\'');
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    raw.push(bytes[i]);
                    i += 1;
                }
            }
            if !closed {
                return Err("unterminated escape string literal");
            }
            out.push(SqlScanTok::Str(String::from_utf8_lossy(&raw).into_owned()));
            continue;
        }
        if b == b'\'' {
            i += 1;
            let (mut raw, mut closed) = (Vec::new(), false);
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        raw.push(b'\'');
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    raw.push(bytes[i]);
                    i += 1;
                }
            }
            if !closed {
                return Err("unterminated string literal");
            }
            out.push(SqlScanTok::Str(String::from_utf8_lossy(&raw).into_owned()));
            continue;
        }
        if b == b'"' {
            i += 1;
            let (mut raw, mut closed) = (Vec::new(), false);
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if bytes.get(i + 1) == Some(&b'"') {
                        raw.push(b'"');
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    raw.push(bytes[i]);
                    i += 1;
                }
            }
            if !closed {
                return Err("unterminated quoted identifier");
            }
            out.push(SqlScanTok::Ident(String::from_utf8_lossy(&raw).to_ascii_lowercase()));
            continue;
        }
        if b == b'$' {
            let mut end = i + 1;
            if end < bytes.len() && (bytes[end] == b'$' || bytes[end].is_ascii_alphabetic() || bytes[end] == b'_') {
                if bytes[end] != b'$' {
                    end += 1;
                    while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                        end += 1;
                    }
                }
                if end < bytes.len() && bytes[end] == b'$' {
                    let delim = &bytes[i..=end];
                    let body_start = end + 1;
                    let mut search = body_start;
                    let found = loop {
                        if search + delim.len() > bytes.len() {
                            break None;
                        }
                        if &bytes[search..search + delim.len()] == delim {
                            break Some(search);
                        }
                        search += 1;
                    };
                    let Some(body_end) = found else {
                        return Err("unterminated dollar-quoted string");
                    };
                    out.push(SqlScanTok::Str(String::from_utf8_lossy(&bytes[body_start..body_end]).into_owned()));
                    i = body_end + delim.len();
                    continue;
                }
            }
            i += 1;
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_cont_byte(bytes[i]) {
                i += 1;
            }
            out.push(SqlScanTok::Word(String::from_utf8_lossy(&bytes[start..i]).to_ascii_lowercase()));
            continue;
        }
        i += 1;
    }
    Ok(out)
}

fn stmt_contains_branch_mutation(toks: &[&SqlScanTok]) -> bool {
    let mut saw_copy = false;
    let mut i = 0usize;
    while i < toks.len() {
        match toks[i] {
            SqlScanTok::Word(w) | SqlScanTok::Ident(w) if BRANCH_MUTATION_FNS.contains(&w.as_str()) => {
                return true;
            }
            SqlScanTok::Str(s) => {
                let lower = s.to_ascii_lowercase();
                if BRANCH_MUTATION_FNS.iter().any(|f| lower.contains(f)) {
                    return true;
                }
            }
            SqlScanTok::Word(w) => match w.as_str() {
                "do" | "prepare" | "execute" | "call" => return true,
                "copy" => saw_copy = true,
                "program" if saw_copy => return true,
                "create" => {
                    let mut j = i + 1;
                    while let Some(SqlScanTok::Word(mod_kw)) = toks.get(j) {
                        if matches!(mod_kw.as_str(), "or" | "replace" | "temp" | "temporary") {
                            j += 1;
                        } else {
                            break;
                        }
                    }
                    if let Some(SqlScanTok::Word(obj)) = toks.get(j) {
                        if matches!(obj.as_str(), "function" | "procedure") {
                            return true;
                        }
                    }
                }
                _ => {}
            },
            SqlScanTok::Ident(_) | SqlScanTok::LParen | SqlScanTok::RParen | SqlScanTok::Semi => {}
        }
        i += 1;
    }
    false
}

/// Conservative detector for branch-mutating SQL and procedural/dynamic constructs that could
/// bypass branch protection or escape ephemeral isolation. Fails closed on lexer errors.
pub(super) fn contains_branch_mutation_sql(sql: &str) -> bool {
    let Ok(toks) = scan_sql_tokens(sql) else {
        return true;
    };
    let mut stmt: Vec<&SqlScanTok> = Vec::new();
    for tok in &toks {
        if matches!(tok, SqlScanTok::Semi) {
            if stmt_contains_branch_mutation(&stmt) {
                return true;
            }
            stmt.clear();
        } else {
            stmt.push(tok);
        }
    }
    stmt_contains_branch_mutation(&stmt)
}

/// Conservative single-statement checker sharing the same lexer rules as [`is_read_only_sql`].
/// Allows an optional trailing semicolon followed only by whitespace/comments.
pub(super) fn is_single_statement_sql(sql: &str) -> bool {
    let Ok(tokens) = scan_sql_tokens(sql) else { return false };
    let mut saw_semi = false;
    for tok in tokens {
        if saw_semi {
            return false;
        }
        if matches!(tok, SqlScanTok::Semi) {
            saw_semi = true;
        }
    }
    true
}

/// Conservative SQL read-only classifier handling line comments, nested block comments,
/// single-quoted strings (`''` and `E'...'` escapes), unquoted double-quoted identifiers,
/// and `$tag$...$tag$` dollar-quoted strings. Returns `false` if any statement may mutate
/// data, schema, or session state.
pub fn is_read_only_sql(sql: &str) -> bool {
    let Ok(tokens) = scan_sql_tokens(sql) else { return false };
    let mut stmt_tokens: Vec<&SqlScanTok> = Vec::new();
    let check_stmt = |toks: &[&SqlScanTok]| -> bool {
        let Some(first) = toks.first() else { return true };
        let SqlScanTok::Word(f) = first else { return false };
        if !matches!(f.as_str(), "select" | "with" | "values" | "table" | "show" | "explain") {
            return false;
        }
        for (idx, tok) in toks.iter().enumerate() {
            match tok {
                SqlScanTok::Ident(id) => {
                    if FORBIDDEN_READ_ONLY_FUNCTIONS.contains(&id.as_str()) {
                        return false;
                    }
                }
                SqlScanTok::Word(w) => {
                    let s = w.as_str();
                    if FORBIDDEN_READ_ONLY_KEYWORDS.contains(&s) || FORBIDDEN_READ_ONLY_FUNCTIONS.contains(&s) {
                        return false;
                    }
                    if s == "share" {
                        if let Some(SqlScanTok::Word(prev)) = idx.checked_sub(1).and_then(|p| toks.get(p)) {
                            if matches!(prev.as_str(), "for" | "key") {
                                return false;
                            }
                        }
                    }
                }
                SqlScanTok::Str(_) | SqlScanTok::LParen | SqlScanTok::RParen | SqlScanTok::Semi => {}
            }
        }
        true
    };
    for tok in &tokens {
        if matches!(tok, SqlScanTok::Semi) {
            if !check_stmt(&stmt_tokens) {
                return false;
            }
            stmt_tokens.clear();
        } else {
            stmt_tokens.push(tok);
        }
    }
    check_stmt(&stmt_tokens)
}

pub(super) fn validate_read_only_filter(filter: &str) -> Result<(), PgError> {
    if filter.contains(';') || filter.contains("--") || filter.contains("/*") || filter.contains("*/") {
        return Err(PgError::new(
            SqlState::READ_ONLY_SQL_TRANSACTION,
            "filter must be a single read-only SQL WHERE predicate without semicolons or comments",
        ));
    }
    let tokens = scan_sql_tokens(filter)
        .map_err(|msg| PgError::new(SqlState::SYNTAX_ERROR, format!("{msg} in filter")))?;
    let mut paren_depth: i64 = 0;
    for tok in tokens {
        match tok {
            SqlScanTok::LParen => paren_depth += 1,
            SqlScanTok::RParen => {
                paren_depth -= 1;
                if paren_depth < 0 {
                    return Err(PgError::new(
                        SqlState::SYNTAX_ERROR,
                        "unbalanced closing parenthesis in read-only vector search filter",
                    ));
                }
            }
            SqlScanTok::Word(w) => {
                if FORBIDDEN_READ_ONLY_KEYWORDS.contains(&w.as_str())
                    || FORBIDDEN_READ_ONLY_FUNCTIONS.contains(&w.as_str())
                    || FORBIDDEN_FILTER_KEYWORDS.contains(&w.as_str())
                {
                    return Err(PgError::new(
                        SqlState::READ_ONLY_SQL_TRANSACTION,
                        format!("forbidden keyword \"{w}\" in read-only vector search filter"),
                    ));
                }
            }
            SqlScanTok::Ident(id) => {
                if FORBIDDEN_READ_ONLY_FUNCTIONS.contains(&id.as_str()) {
                    return Err(PgError::new(
                        SqlState::READ_ONLY_SQL_TRANSACTION,
                        format!("forbidden function \"{id}\" in read-only vector search filter"),
                    ));
                }
            }
            SqlScanTok::Semi => {
                return Err(PgError::new(
                    SqlState::READ_ONLY_SQL_TRANSACTION,
                    "filter must be a single read-only SQL WHERE predicate without semicolons or comments",
                ));
            }
            SqlScanTok::Str(_) => {}
        }
    }
    if paren_depth != 0 {
        return Err(PgError::new(
            SqlState::SYNTAX_ERROR,
            "unbalanced parenthesis in read-only vector search filter",
        ));
    }
    Ok(())
}
