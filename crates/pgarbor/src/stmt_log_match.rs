//! Debug-tree sanitization and SQL statement classification helpers, split from [`super`].
use pgarbor_sql::classify::{classify_parsed, StmtClass, StmtFamily};
use pgarbor_sql::RawStatement;

use super::LogStatement;

fn is_bidi_or_line_sep(c: char) -> bool {
    matches!(c, '\u{2028}' | '\u{2029}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

pub(crate) fn sanitize_debug_tree(raw: String, pretty: bool) -> String {
    let needs_clean = raw.chars().any(|c| {
        is_bidi_or_line_sep(c)
            || (c.is_control() && (!pretty || (c != '\n' && c != '\t')))
    });
    if !needs_clean {
        return raw;
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                // ANSI CSI: ESC [ ... <final byte 0x40..=0x7E>
                Some('[') => {
                    let _ = chars.next();
                    for n in chars.by_ref() {
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
                // ANSI OSC: ESC ] ... (BEL or ESC \)
                Some(']') => {
                    let _ = chars.next();
                    while let Some(n) = chars.next() {
                        if n == '\x07' {
                            break;
                        }
                        if n == '\x1b' && chars.peek() == Some(&'\\') {
                            let _ = chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if is_bidi_or_line_sep(c) {
            continue;
        }
        if c.is_control() {
            if pretty && (c == '\n' || c == '\t') {
                out.push(c);
            } else if !pretty && matches!(c, '\n' | '\t') {
                out.push(' ');
            }
            continue;
        }
        out.push(c);
    }
    out
}

pub(super) fn should_log_raw(level: LogStatement, raw: &RawStatement, sql: &str) -> bool {
    match level {
        LogStatement::None => false,
        LogStatement::All => true,
        LogStatement::Ddl | LogStatement::Mod => match classify_parsed(&raw.parsed) {
            StmtClass::Handled(family) => family_matches(level, family, sql),
            _ => false,
        },
    }
}

fn family_matches(level: LogStatement, family: StmtFamily, sql: &str) -> bool {
    let is_ddl = matches!(
        family,
        StmtFamily::CreateTable
            | StmtFamily::CreateIndex
            | StmtFamily::CreateView
            | StmtFamily::CreateSchema
            | StmtFamily::CreateDatabase
            | StmtFamily::CreateSequence
            | StmtFamily::CreateDomain
            | StmtFamily::CreateType
            | StmtFamily::CreateFunction
            | StmtFamily::CreateRole
            | StmtFamily::AlterTable
            | StmtFamily::AlterOther
            | StmtFamily::Drop
            | StmtFamily::Comment
            | StmtFamily::Grant
            | StmtFamily::Truncate
            | StmtFamily::Policy
    );
    if is_ddl {
        return true;
    }
    if family == StmtFamily::Extra {
        return should_log_text(level, sql);
    }
    if level == LogStatement::Mod {
        return matches!(
            family,
            StmtFamily::Insert | StmtFamily::Update | StmtFamily::Delete | StmtFamily::Merge
        ) || (family == StmtFamily::Copy && is_copy_from(sql));
    }
    false
}

/// Skip leading whitespace and SQL comments to inspect the leading keywords of `sql`.
fn leading_keywords(sql: &str) -> Vec<String> {
    let bytes = sql.as_bytes();
    let mut i = 0;
    let mut words = Vec::with_capacity(4);
    while i < bytes.len() && words.len() < 4 {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if bytes[i] == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        let start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        if i == start {
            break;
        }
        words.push(sql[start..i].to_ascii_lowercase());
    }
    words
}

pub(super) fn is_copy_from(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut i = 0;
    let mut depth = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
        } else if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut comment_depth = 1usize;
            while i + 1 < bytes.len() && comment_depth > 0 {
                if bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    comment_depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    comment_depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if comment_depth > 0 {
                break;
            }
        } else if b == b'\'' || b == b'"' {
            let quote = b;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == quote {
                    i += 1;
                    if bytes.get(i) == Some(&quote) {
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else if b == b'(' {
            depth += 1;
            i += 1;
        } else if b == b')' {
            depth = depth.saturating_sub(1);
            i += 1;
        } else if b == b';' {
            break;
        } else if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            if depth == 0 {
                let word = &sql[start..i];
                if word.eq_ignore_ascii_case("from") {
                    return true;
                }
                if word.eq_ignore_ascii_case("to") {
                    return false;
                }
            }
        } else {
            i += 1;
        }
    }
    false
}

pub(super) fn should_log_text(level: LogStatement, sql: &str) -> bool {
    match level {
        LogStatement::None => false,
        LogStatement::All => true,
        LogStatement::Ddl | LogStatement::Mod => {
            let kw = leading_keywords(sql);
            let first = kw.first().map(String::as_str).unwrap_or("");
            let ddl = matches!(
                first,
                "create" | "alter" | "drop" | "truncate" | "grant" | "revoke" | "comment" | "reindex" | "security"
            );
            if ddl {
                return true;
            }
            if level == LogStatement::Mod {
                return matches!(first, "insert" | "update" | "delete" | "merge")
                    || (first == "copy" && is_copy_from(sql));
            }
            false
        }
    }
}
