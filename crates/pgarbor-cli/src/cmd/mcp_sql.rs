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
    "grant", "revoke", "do", "call", "set", "reset", "vacuum", "analyze", "analyse", "reindex",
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
    "pg_advisory_lock_shared", "pg_advisory_xact_lock_shared", "pg_try_advisory_lock_shared",
    "pg_try_advisory_xact_lock_shared", "pg_advisory_unlock", "pg_advisory_unlock_shared",
    "pg_advisory_unlock_all", "pg_cancel_backend", "pg_terminate_backend",
    "pg_sleep", "pg_sleep_for", "pg_sleep_until",
    "pg_create_logical_replication_slot", "pg_create_physical_replication_slot",
    "pg_drop_replication_slot", "pg_copy_logical_replication_slot", "pg_copy_physical_replication_slot",
    "pg_logical_emit_message", "pg_logical_slot_get_changes", "pg_logical_slot_get_binary_changes",
    "pg_logical_slot_peek_changes", "pg_logical_slot_peek_binary_changes", "pg_replication_slot_advance",
    "pg_replication_origin_create", "pg_replication_origin_drop", "pg_replication_origin_advance",
    "pg_replication_origin_session_setup", "pg_replication_origin_session_reset",
    "pg_replication_origin_xact_setup", "pg_replication_origin_xact_reset",
    "pg_switch_wal", "pg_wal_replay_pause", "pg_wal_replay_resume", "pg_promote",
    "pg_export_snapshot", "pg_current_logfile", "pg_log_backend_memory_contexts",
    "nextval", "setval", "lo_import", "lo_export", "lo_create", "lo_creat", "lo_from_bytea",
    "lo_put", "lo_truncate", "lo_truncate64", "lo_unlink", "lo_open", "lo_close", "lo_lseek",
    "lo_lseek64", "lowrite", "pg_stat_reset", "pg_stat_reset_shared",
    "pg_stat_reset_single_table_counters", "pg_stat_reset_single_function_counters",
    "pg_stat_reset_slru", "pg_stat_reset_replication_slot", "pg_stat_reset_subscription_stats",
    "pg_stat_statements_reset", "pg_restore_relation_stats", "pg_restore_attribute_stats",
    "pg_clear_relation_stats", "pg_clear_attribute_stats",
    "pg_notify", "pg_reload_conf", "pg_rotate_logfile", "pg_stat_file",
    "pg_ls_logdir", "pg_ls_waldir", "pg_ls_tmpdir", "pg_ls_replslotdir",
    "pg_ls_archive_statusdir", "pg_ls_logicalmapdir", "pg_ls_logicalsnapdir", "pg_ls_summariesdir",
    "query_to_xml", "query_to_xmlschema", "query_to_xml_and_xmlschema",
    "table_to_xml", "table_to_xmlschema", "table_to_xml_and_xmlschema",
    "schema_to_xml", "schema_to_xmlschema", "schema_to_xml_and_xmlschema",
    "database_to_xml", "database_to_xmlschema", "database_to_xml_and_xmlschema",
    "cursor_to_xml", "cursor_to_xmlschema", "cursor_to_xml_and_xmlschema",
    "dblink", "dblink_exec", "dblink_connect", "dblink_connect_u", "dblink_disconnect",
    "dblink_open", "dblink_fetch", "dblink_close", "dblink_send_query", "dblink_get_result",
    "dblink_cancel_query", "dblink_record",
];

const FORBIDDEN_FILTER_KEYWORDS: &[&str] = &[
    "union", "intersect", "except", "order", "limit", "offset", "fetch",
    "select", "with", "from", "exists", "values", "table",
];

const BRANCH_MUTATION_EXTRA_FNS: &[&str] = &[
    "query_to_xml",
    "query_to_xmlschema",
    "query_to_xml_and_xmlschema",
];

fn is_branch_mutation_fn(name: &str) -> bool {
    BRANCH_MUTATION_FNS.contains(&name)
        || BRANCH_MUTATION_EXTRA_FNS.contains(&name)
        || name.starts_with("dblink")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SqlScanTok {
    Word(String),
    Ident(String),
    Str(String),
    EscStr(String),
    LParen,
    RParen,
    Comma,
    Semi,
}

fn is_ident_cont_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

fn sql_str_continuation(bytes: &[u8], from: usize) -> Option<usize> {
    let (mut i, mut nl) = (from, false);
    while i < bytes.len() {
        match bytes[i] {
            b'\n' | b'\r' => { nl = true; i += 1; }
            b' ' | b'\t' | 0x0b | 0x0c => i += 1,
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' { i += 1; }
            }
            b'\'' => return nl.then_some(i),
            _ => return None,
        }
    }
    None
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
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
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
            b',' => { out.push(SqlScanTok::Comma); i += 1; continue; }
            _ => {}
        }
        let prev_is_ident = i.checked_sub(1).and_then(|p| bytes.get(p)).is_some_and(|p| is_ident_cont_byte(*p));
        if (b == b'U' || b == b'u')
            && !prev_is_ident
            && bytes.get(i + 1) == Some(&b'&')
            && matches!(bytes.get(i + 2), Some(b'"' | b'\''))
        {
            return Err("unicode-escaped identifiers and strings are not allowed");
        }
        if (b == b'E' || b == b'e') && !prev_is_ident && bytes.get(i + 1) == Some(&b'\'') {
            i += 2;
            let (mut raw, mut obf_escape) = (Vec::new(), false);
            loop {
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        if let Some(&esc) = bytes.get(i + 1) {
                            if matches!(esc, b'x' | b'u' | b'U' | b'0'..=b'7') {
                                obf_escape = true;
                            }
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
                if let Some(next_quote) = sql_str_continuation(bytes, i) {
                    i = next_quote + 1;
                } else {
                    break;
                }
            }
            let text = String::from_utf8_lossy(&raw).into_owned();
            out.push(if obf_escape { SqlScanTok::EscStr(text) } else { SqlScanTok::Str(text) });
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
            if end < bytes.len() && (bytes[end] == b'$' || bytes[end].is_ascii_alphabetic() || bytes[end] == b'_' || bytes[end] >= 0x80) {
                if bytes[end] != b'$' {
                    end += 1;
                    while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] >= 0x80) {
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

const LEXER_DESYNC_GUCS: &[&str] = &["standard_conforming_strings", "backslash_quote"];

fn is_lexer_desync_guc(name: &str) -> bool {
    let trimmed = name.trim().to_ascii_lowercase();
    LEXER_DESYNC_GUCS.iter().any(|g| trimmed == *g)
}

fn stmt_has_lexer_desync(toks: &[&SqlScanTok]) -> bool {
    let mut i = 0usize;
    while i < toks.len() {
        match toks[i] {
            SqlScanTok::Word(w) if w == "set" => {
                let mut j = i + 1;
                if let Some(SqlScanTok::Word(scope)) = toks.get(j)
                    && matches!(scope.as_str(), "local" | "session")
                {
                    j += 1;
                }
                if let Some(SqlScanTok::Word(guc) | SqlScanTok::Ident(guc)) = toks.get(j)
                    && is_lexer_desync_guc(guc)
                {
                    return true;
                }
            }
            SqlScanTok::Word(w) if w == "reset" => {
                if let Some(SqlScanTok::Word(target) | SqlScanTok::Ident(target)) = toks.get(i + 1)
                    && (target == "all" || is_lexer_desync_guc(target))
                {
                    return true;
                }
            }
            SqlScanTok::Word(w) | SqlScanTok::Ident(w) if w == "set_config" => {
                if matches!(toks.get(i + 1), Some(SqlScanTok::LParen)) {
                    let mut depth = 0usize;
                    let mut first_arg_plain_safe = true;
                    let mut seen_arg_tok = false;
                    let mut arg_str = String::new();
                    for tok in toks.iter().skip(i + 1) {
                        match tok {
                            SqlScanTok::LParen => {
                                depth += 1;
                                if depth > 1 {
                                    first_arg_plain_safe = false;
                                }
                            }
                            SqlScanTok::RParen => {
                                if depth == 1 {
                                    break;
                                }
                                depth = depth.saturating_sub(1);
                            }
                            SqlScanTok::Comma if depth == 1 => {
                                break;
                            }
                            SqlScanTok::Str(s) if depth == 1 => {
                                if seen_arg_tok {
                                    // Adjacent or concatenated literal parts: combine conservatively.
                                    first_arg_plain_safe = false;
                                }
                                seen_arg_tok = true;
                                arg_str.push_str(&s.to_ascii_lowercase());
                            }
                            SqlScanTok::EscStr(_) => {
                                return true;
                            }
                            _ if depth >= 1 => {
                                first_arg_plain_safe = false;
                                if let SqlScanTok::Word(arg_w) | SqlScanTok::Ident(arg_w) = tok
                                    && is_lexer_desync_guc(arg_w)
                                {
                                    return true;
                                }
                            }
                            _ => {}
                        }
                    }
                    if is_lexer_desync_guc(&arg_str) || !seen_arg_tok || !first_arg_plain_safe {
                        return true;
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

fn stmt_contains_branch_mutation(toks: &[&SqlScanTok]) -> bool {
    if stmt_has_lexer_desync(toks) {
        return true;
    }
    let mut concat_str = String::new();
    let mut i = 0usize;
    while i < toks.len() {
        match toks[i] {
            SqlScanTok::Word(w) | SqlScanTok::Ident(w) if is_branch_mutation_fn(w.as_str()) => {
                return true;
            }
            SqlScanTok::EscStr(_) => return true,
            SqlScanTok::Str(s) => {
                let lower = s.to_ascii_lowercase();
                if BRANCH_MUTATION_FNS.iter().any(|f| lower.contains(f)) {
                    return true;
                }
                concat_str.push_str(&lower);
            }
            SqlScanTok::Word(w) => match w.as_str() {
                "do" | "prepare" | "execute" | "call" | "copy" => return true,
                "alter" => {
                    if let Some(SqlScanTok::Word(obj)) = toks.get(i + 1)
                        && matches!(obj.as_str(), "system" | "role" | "database" | "user")
                    {
                        return true;
                    }
                }
                "create" => {
                    let mut j = i + 1;
                    while let Some(SqlScanTok::Word(mod_kw)) = toks.get(j) {
                        if matches!(mod_kw.as_str(), "or" | "replace" | "temp" | "temporary" | "event" | "constraint") {
                            j += 1;
                        } else {
                            break;
                        }
                    }
                    if let Some(SqlScanTok::Word(obj)) = toks.get(j)
                        && matches!(
                            obj.as_str(),
                            "function" | "procedure" | "trigger" | "rule" | "extension" | "aggregate" | "operator"
                        )
                    {
                        return true;
                    }
                }
                _ => {}
            },
            SqlScanTok::Ident(_) | SqlScanTok::LParen | SqlScanTok::RParen | SqlScanTok::Comma | SqlScanTok::Semi => {}
        }
        i += 1;
    }
    BRANCH_MUTATION_FNS.iter().any(|f| concat_str.contains(f))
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
                    if s == "share"
                        && let Some(SqlScanTok::Word(prev)) = idx.checked_sub(1).and_then(|p| toks.get(p))
                        && matches!(prev.as_str(), "for" | "key")
                    {
                        return false;
                    }
                }
                SqlScanTok::Str(_) | SqlScanTok::EscStr(_) | SqlScanTok::LParen | SqlScanTok::RParen | SqlScanTok::Comma | SqlScanTok::Semi => {}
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
            SqlScanTok::Str(_) | SqlScanTok::EscStr(_) | SqlScanTok::Comma => {}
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_escape_identifiers_and_strings_fail_closed() {
        for q in [
            r#"SELECT U&"pgarbor_\0064elete_branch"('main')"#,
            r#"SELECT u&"set_config"('a', 'b', false)"#,
            r#"SELECT U&'pgarbor_\0064elete_branch'"#,
            r#"SELECT u&'\0073elect'"#,
        ] {
            assert!(scan_sql_tokens(q).is_err(), "expected lexer reject: {q}");
            assert!(!is_read_only_sql(q), "expected not read-only: {q}");
            assert!(contains_branch_mutation_sql(q), "expected branch mutation blocked: {q}");
            assert!(!is_single_statement_sql(q), "expected single-stmt reject: {q}");
            assert!(validate_read_only_filter(q).is_err(), "expected filter reject: {q}");
        }
    }

    #[test]
    fn forbidden_read_only_functions_cover_sleep_xml_slot_wal_and_dblink() {
        for f in [
            "pg_sleep", "pg_sleep_for", "pg_sleep_until",
            "query_to_xml", "query_to_xmlschema", "query_to_xml_and_xmlschema",
            "table_to_xml", "table_to_xmlschema", "table_to_xml_and_xmlschema",
            "schema_to_xml", "schema_to_xmlschema", "schema_to_xml_and_xmlschema",
            "database_to_xml", "database_to_xmlschema", "database_to_xml_and_xmlschema",
            "cursor_to_xml", "cursor_to_xmlschema", "cursor_to_xml_and_xmlschema",
            "pg_logical_emit_message", "pg_create_physical_replication_slot",
            "pg_drop_replication_slot", "pg_copy_logical_replication_slot",
            "pg_copy_physical_replication_slot", "pg_logical_slot_get_changes",
            "pg_logical_slot_get_binary_changes", "pg_logical_slot_peek_changes",
            "pg_logical_slot_peek_binary_changes", "pg_replication_slot_advance",
            "pg_replication_origin_create", "pg_replication_origin_drop",
            "pg_replication_origin_advance", "pg_switch_wal", "pg_wal_replay_pause",
            "pg_wal_replay_resume", "pg_promote", "pg_export_snapshot",
            "pg_stat_reset_shared", "pg_stat_statements_reset", "dblink", "dblink_exec",
            "dblink_connect", "dblink_connect_u", "dblink_disconnect",
        ] {
            let sql = format!("SELECT {f}('x')");
            assert!(!is_read_only_sql(&sql), "expected blocked in read-only: {f}");
            assert!(validate_read_only_filter(&format!("{f}('x') IS NOT NULL")).is_err(), "expected blocked in filter: {f}");
        }
    }

    #[test]
    fn filter_rejects_subquery_keywords_and_pg_sleep() {
        for f in [
            "EXISTS (SELECT 1)",
            "id IN (SELECT id FROM other)",
            "EXISTS (WITH c AS (SELECT 1) SELECT * FROM c)",
            "id IN (VALUES (1), (2))",
            "id IN (TABLE other)",
            "pg_sleep(5) IS NULL",
            "pg_sleep_for('5 seconds') IS NULL",
            "pg_sleep_until(now()) IS NULL",
        ] {
            assert!(validate_read_only_filter(f).is_err(), "expected filter rejected: {f}");
        }
        assert!(validate_read_only_filter("category = 'trees' AND score > 0.5").is_ok());
    }

    #[test]
    fn branch_mutation_catches_ddl_copy_and_concatenated_literals() {
        for s in [
            "ALTER SYSTEM SET work_mem = '64MB'",
            "ALTER ROLE app SUPERUSER",
            "ALTER DATABASE prod CONNECTION LIMIT 0",
            "CREATE TRIGGER tr AFTER INSERT ON t EXECUTE FUNCTION f()",
            "CREATE EVENT TRIGGER et ON ddl_command_end EXECUTE FUNCTION f()",
            "CREATE RULE r AS ON INSERT TO t DO NOTHING",
            "CREATE EXTENSION dblink",
            "CREATE AGGREGATE myagg(int) (SFUNC = s, STYPE = int)",
            "CREATE OPERATOR === (LEFTARG = int, RIGHTARG = int, PROCEDURE = int4eq)",
            "COPY t TO '/tmp/out.csv'",
            "COPY t FROM '/tmp/in.csv'",
            "SELECT 'pgarbor_' || 'delete_branch'",
            "SELECT 'pgarbor_' 'reset' || '_branch'",
        ] {
            assert!(contains_branch_mutation_sql(s), "expected mutation blocked: {s}");
        }
    }

    #[test]
    fn dollar_quote_unicode_and_e_string_continuations_close_auditor_b_repros() {
        // Repro 1: Non-ASCII UTF-8 dollar-quote tag hiding a quote before DELETE.
        let r1 = "SELECT $é$'$é$; DELETE FROM users; --'";
        assert!(!is_read_only_sql(r1), "expected non-ASCII dollar quote repro blocked");
        assert!(!is_single_statement_sql(r1));
        assert!(contains_branch_mutation_sql("SELECT $é$'$é$; DO $x$ BEGIN END $x$; --'"));
        assert!(validate_read_only_filter("x = $é$'$é$; DELETE FROM users; --'").is_err());

        // Repro 2: E'...' newline-separated continuation containing \' before DELETE.
        let r2 = "SELECT E'a'\n'\\''; DELETE FROM users; --'";
        assert!(!is_read_only_sql(r2), "expected E-string continuation repro blocked");
        assert!(!is_single_statement_sql(r2));
        let r2_comment = "SELECT E'a' -- comment\n'\\''; DELETE FROM users; --'";
        assert!(!is_read_only_sql(r2_comment), "expected E-string comment-continuation repro blocked");

        // Repro 3: vector_search filter injection with E-string continuation and non-ASCII dollar quote.
        assert!(validate_read_only_filter("category = E'a'\n'\\'' OR pg_sleep(5) IS NULL --'").is_err());
        assert!(validate_read_only_filter("category = $é$'$é$ OR pg_sleep(5) IS NULL --'").is_err());
        assert!(validate_read_only_filter("category = $é$safe$é$").is_ok());

        // Repro 4: DO $x$ bypass hidden after unicode dollar quote or E-string continuation.
        let r4a = "SELECT $é$'$é$; DO $x$ BEGIN PERFORM pgarbor_delete_branch('main'); END $x$; --'";
        let r4b = "SELECT E'a'\n'\\''; DO $x$ BEGIN END $x$; --'";
        assert!(!is_read_only_sql(r4a) && contains_branch_mutation_sql(r4a));
        assert!(!is_read_only_sql(r4b) && contains_branch_mutation_sql(r4b));
    }

    #[test]
    fn branch_mutation_blocks_xml_dblink_and_obfuscated_escape_strings() {
        for s in [
            "SELECT query_to_xml('DELETE FROM t', true, false, '')",
            "SELECT \"query_to_xmlschema\"('SELECT 1', true, false, '')",
            "SELECT query_to_xml_and_xmlschema('SELECT 1', true, false, '')",
            "SELECT dblink('dbname=prod', 'DELETE FROM t')",
            "SELECT \"dblink_exec\"('conn', 'DROP TABLE t')",
            "SELECT dblink_connect_u('conn', 'host=evil')",
            r"SELECT E'\x70garbor_delete_branch'",
            r"SELECT E'\u0070garbor_delete_branch'",
            r"SELECT E'\U00000070garbor_delete_branch'",
            r"SELECT E'\160garbor_delete_branch'",
        ] {
            assert!(contains_branch_mutation_sql(s), "expected branch mutation blocked: {s}");
        }
        assert!(!contains_branch_mutation_sql(r"SELECT E'hello\nworld'"));
    }

    #[test]
    fn bare_cr_terminates_line_comments_and_continuations() {
        let bare_cr = "SELECT 1 -- hi\r; DROP TABLE x";
        assert!(!is_read_only_sql(bare_cr), "bare CR must end -- comment");
        assert!(!is_single_statement_sql(bare_cr), "bare CR must reveal second statement");
        assert!(contains_branch_mutation_sql("SELECT 1 -- hi\r; DO $$ BEGIN END $$"));
        assert!(is_read_only_sql("-- hi\r\nSELECT 1"));
        assert!(is_single_statement_sql("-- hi\r\nSELECT 1"));
        let e_cont_cr = "SELECT E'a' -- comment\r'\\''; DELETE FROM users; --'";
        assert!(!is_read_only_sql(e_cont_cr), "bare CR inside E-string continuation comment");
        assert!(!is_single_statement_sql(e_cont_cr));
        assert!(!is_read_only_sql("ANALYSE users"));
        assert!(!is_read_only_sql("EXPLAIN ANALYSE SELECT 1"));
        assert!(!is_read_only_sql("/* multi\rline\ncomment */ ANALYSE users"));
    }

    #[test]
    fn lexer_desync_gucs_and_set_config_are_rejected() {
        for q in [
            "SET standard_conforming_strings = off",
            "set local Standard_Conforming_Strings to 'off'",
            "SET SESSION backslash_quote = on",
            "SET \"standard_conforming_strings\" = off",
            "RESET standard_conforming_strings",
            "RESET backslash_quote",
            "RESET ALL",
            "SELECT set_config('standard_conforming_strings', 'off', false)",
            "SELECT pg_catalog.set_config('STANDARD_CONFORMING_STRINGS', 'off', true)",
            "SELECT \"set_config\"('backslash_quote', 'on', false)",
            "SELECT pg_catalog.\"set_config\"($tag$standard_conforming_strings$tag$, 'off', false)",
            "SELECT set_config(E'standard_conforming_strings', 'off', false)",
            "SELECT set_config(E'\\x73tandard_conforming_strings', 'off', false)",
            "SELECT set_config(U&'\\0073tandard_conforming_strings', 'off', false)",
            "SELECT set_config('standard_' || 'conforming_strings', 'off', false)",
        ] {
            assert!(!is_read_only_sql(q), "expected not read-only: {q}");
            assert!(contains_branch_mutation_sql(q), "expected blocked in branch mutation: {q}");
            assert!(validate_read_only_filter(q).is_err(), "expected blocked in filter: {q}");
        }
        // Wave 48: B-P2-1 benign set_config stops scanning at first-argument comma.
        assert!(!contains_branch_mutation_sql("SELECT set_config('search_path', 'public', true)"));
        assert!(!is_read_only_sql("SELECT set_config('search_path', 'public', true)"));
        assert!(contains_branch_mutation_sql("SELECT set_config('standard_conforming_strings', 'off', false)"));
        assert!(contains_branch_mutation_sql("SELECT set_config('backslash_quote', 'on', true)"));
    }
}
