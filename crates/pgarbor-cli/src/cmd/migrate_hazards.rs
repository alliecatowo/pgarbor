//! SQL lexer and safety hazard analyzer for `pgarbor migrate check`.
use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MigrationHazard {
    pub severity: &'static str,
    pub rule: &'static str,
    pub line: usize,
    pub message: String,
    pub statement: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum TokKind {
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
pub(super) struct Tok {
    pub(super) kind: TokKind,
    pub(super) line: usize,
    pub(super) start: usize,
    pub(super) end: usize,
}

impl Tok {
    pub(super) fn is_kw(&self, kw: &str) -> bool {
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

pub(super) fn lex_sql(sql: &str) -> Vec<Tok> {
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
        if b == b'$'
            && let Some(tag_end) = dollar_tag_at(bytes, i) {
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

pub(super) fn summarize_sql(sql: &str) -> String {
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

fn split_top_level_commas(tokens: &[Tok]) -> Vec<&[Tok]> {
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
            _ if depth == 0 && tokens[i].is_kw(first)
                && tokens.get(i + 1).is_some_and(|t| t.is_kw(second)) => {
                    return true;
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
        analyze_statement_hazards(sql, stmt, &mut hazards);
    }

    hazards
}

fn analyze_statement_hazards(sql: &str, stmt: &[Tok], hazards: &mut Vec<MigrationHazard>) {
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
        return;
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
        return;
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
        return;
    }
    if stmt[0].is_kw("TRUNCATE") {
        hazards.push(MigrationHazard {
            severity: "high",
            rule: "truncate",
            line: stmt_line,
            message: "TRUNCATE causes destructive data loss and acquires ACCESS EXCLUSIVE".into(),
            statement: snippet,
        });
        return;
    }
    if stmt[0].is_kw("CLUSTER") {
        hazards.push(MigrationHazard {
            severity: "high",
            rule: "cluster",
            line: stmt_line,
            message: "CLUSTER rewrites the table and acquires ACCESS EXCLUSIVE".into(),
            statement: snippet,
        });
        return;
    }
    if stmt[0].is_kw("VACUUM") {
        if is_vacuum_full(sql, stmt) {
            hazards.push(MigrationHazard {
                severity: "high",
                rule: "vacuum_full",
                line: stmt_line,
                message: "VACUUM FULL rewrites the table and acquires ACCESS EXCLUSIVE".into(),
                statement: snippet,
            });
        }
        return;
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
        return;
    }
    if stmt[0].is_kw("ALTER") && stmt.get(1).is_some_and(|t| t.is_kw("TABLE")) {
        analyze_alter_table_hazards(sql, stmt, hazards);
    }
}

fn is_vacuum_full(sql: &str, stmt: &[Tok]) -> bool {
    if stmt.get(1).is_some_and(|t| t.is_kw("FULL")) {
        return true;
    }
    if !stmt.get(1).is_some_and(|t| matches!(t.kind, TokKind::LParen)) {
        return false;
    }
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
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn analyze_alter_table_hazards(sql: &str, stmt: &[Tok], hazards: &mut Vec<MigrationHazard>) {
    let body_start = skip_table_name(stmt, 2);
    if body_start >= stmt.len() {
        return;
    }
    for action in split_top_level_commas(&stmt[body_start..]) {
        if action.is_empty() {
            continue;
        }
        analyze_alter_table_action(sql, action, hazards);
    }
}

fn analyze_alter_table_action(sql: &str, action: &[Tok], hazards: &mut Vec<MigrationHazard>) {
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
        return;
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
        return;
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
