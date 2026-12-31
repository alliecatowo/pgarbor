// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Shared auth-config file helpers for `pg_ident.conf` and `pg_hba.conf`.
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::text::regex::{self, Regex, RegexFlags, RegexMatch};

/// Maximum nesting depth for `include` / `include_if_exists` / `include_dir`.
pub(crate) const MAX_INCLUDE_DEPTH: usize = 16;

/// One logical line expanded from a config file (after continuation joining and includes).
#[derive(Clone, Debug)]
pub(crate) struct ConfLine {
    pub(crate) file: String,
    pub(crate) line: usize,
    pub(crate) text: String,
}

/// A single unquoted or double-quoted token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Token {
    pub(crate) text: String,
    pub(crate) quoted: bool,
}

pub(super) fn invalid_config(label: &str, reason: &str) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("{label}: {reason}"))
}

pub(super) fn line_error(label: &str, file: &str, line: usize, reason: &str) -> PgError {
    if file.is_empty() {
        PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("{label}: line {line}: {reason}"))
    } else {
        PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("{label}: {file}: line {line}: {reason}"))
    }
}

/// Join backslash line continuations outside comments and double quotes.
/// Preserves the 1-based starting line number of each logical line.
pub(crate) fn join_continuations(text: &str) -> std::result::Result<Vec<(usize, String)>, (usize, &'static str)> {
    let mut out = Vec::new();
    let mut acc = String::new();
    let mut start_line = 0usize;
    let mut continuing = false;
    let mut in_quotes = false;

    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let raw = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if !continuing {
            start_line = line_no;
            in_quotes = false;
        }
        // Scan this physical line to see if it ends with an unquoted, uncommented `\`.
        let mut saw_comment = false;
        let mut chars = raw.chars().peekable();
        while let Some(c) = chars.next() {
            if in_quotes {
                if c == '"' {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                    } else {
                        in_quotes = false;
                    }
                }
            } else if c == '"' {
                in_quotes = true;
            } else if c == '#' {
                saw_comment = true;
                break;
            }
        }
        let has_continuation = !saw_comment && !in_quotes && has_trailing_unescaped_backslash(raw);
        if has_continuation {
            acc.push_str(&raw[..raw.len() - 1]);
            continuing = true;
        } else {
            acc.push_str(raw);
            out.push((start_line, std::mem::take(&mut acc)));
            continuing = false;
        }
    }
    if continuing {
        return Err((start_line, "unterminated line continuation"));
    }
    Ok(out)
}

fn has_trailing_unescaped_backslash(s: &str) -> bool {
    let count = s.bytes().rev().take_while(|&b| b == b'\\').count();
    count % 2 == 1
}

/// Split one logical config line into raw whitespace-delimited fields, honoring
/// double quotes (`""` escapes `"`) and stopping at an unquoted `#` comment.
/// Original quote characters are preserved so selector lists can distinguish
/// quoted literals (e.g. `"all"`) from keywords (`all`).
pub(crate) fn split_conf_fields(line: &str) -> std::result::Result<Vec<&str>, &'static str> {
    let bytes = line.as_bytes();
    let mut fields = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b'#' {
            break;
        }
        let start = i;
        let mut in_quotes = false;
        while i < bytes.len() {
            let b = bytes[i];
            if in_quotes {
                if b == b'"' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                        i += 2;
                        continue;
                    }
                    in_quotes = false;
                }
                i += 1;
            } else if b == b'"' {
                in_quotes = true;
                i += 1;
            } else if b == b'#' || b.is_ascii_whitespace() {
                break;
            } else {
                i += 1;
            }
        }
        if in_quotes {
            return Err("unterminated quoted string");
        }
        fields.push(&line[start..i]);
    }
    Ok(fields)
}

/// Unquote a single raw field token. Returns `quoted = true` if any double-quoted
/// segment was present (so `"all"` is distinct from unquoted `all`).
pub(crate) fn unquote_token(raw: &str) -> std::result::Result<Token, &'static str> {
    if raw.is_empty() {
        return Err("empty token");
    }
    if !raw.contains('"') {
        return Ok(Token { text: raw.to_owned(), quoted: false });
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    let mut in_quotes = false;
    let mut saw_quotes = false;
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    out.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                out.push(c);
            }
        } else if c == '"' {
            in_quotes = true;
            saw_quotes = true;
        } else {
            out.push(c);
        }
    }
    if in_quotes {
        return Err("unterminated quoted string");
    }
    Ok(Token { text: out, quoted: saw_quotes })
}

/// Split a comma-separated selector list field (used for `pg_hba.conf` databases/roles),
/// preserving raw quotes on each item so callers can inspect `quoted`, `+`, and `/`.
pub(crate) fn split_selector_list(field: &str) -> std::result::Result<Vec<&str>, &'static str> {
    let bytes = field.as_bytes();
    let mut items = Vec::new();
    let mut start = 0;
    let mut i = 0;
    let mut in_quotes = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_quotes {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                in_quotes = false;
            }
            i += 1;
        } else if b == b'"' {
            in_quotes = true;
            i += 1;
        } else if b == b',' {
            let item = &field[start..i];
            if item.is_empty() {
                return Err("empty entry in comma-separated list");
            }
            items.push(item);
            start = i + 1;
            i += 1;
        } else {
            i += 1;
        }
    }
    if in_quotes {
        return Err("unterminated quoted string");
    }
    let tail = &field[start..];
    if tail.is_empty() {
        return Err("empty entry in comma-separated list");
    }
    items.push(tail);
    Ok(items)
}

/// Expand `include`, `include_if_exists`, and `include_dir` directives recursively
/// with a nesting depth cap and canonical-path cycle detection.
pub(crate) fn expand_includes(path: &Path, text: &str, label: &str) -> Result<Vec<ConfLine>> {
    let mut stack = Vec::new();
    if let Ok(canon) = std::fs::canonicalize(path) {
        stack.push(canon);
    }
    let mut out = Vec::new();
    expand_inner(path, text, label, 0, &mut stack, &mut out)?;
    Ok(out)
}

fn expand_inner(
    path: &Path,
    text: &str,
    label: &str,
    depth: usize,
    stack: &mut Vec<PathBuf>,
    out: &mut Vec<ConfLine>,
) -> Result<()> {
    let file_display = path.to_string_lossy().into_owned();
    let logical_lines = join_continuations(text)
        .map_err(|(ln, msg)| line_error(label, &file_display, ln, msg))?;
    let base_dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));

    for (line_no, line_text) in logical_lines {
        let fields = match split_conf_fields(&line_text) {
            Ok(f) => f,
            Err(reason) => return Err(line_error(label, &file_display, line_no, reason)),
        };
        if fields.is_empty() {
            continue;
        }
        let directive = fields[0];
        if matches!(directive, "include" | "include_if_exists" | "include_dir") {
            if fields.len() != 2 {
                return Err(line_error(label, &file_display, line_no, "include directive expects exactly one path"));
            }
            if depth >= MAX_INCLUDE_DEPTH {
                return Err(line_error(label, &file_display, line_no, "include nesting depth limit exceeded"));
            }
            let target_tok = unquote_token(fields[1])
                .map_err(|reason| line_error(label, &file_display, line_no, reason))?;
            if target_tok.text.is_empty() {
                return Err(line_error(label, &file_display, line_no, "include path must not be empty"));
            }
            let target = resolve_include_path(base_dir, Path::new(&target_tok.text));
            if directive == "include_dir" {
                expand_dir(&target, label, depth + 1, stack, out, &file_display, line_no)?;
            } else {
                expand_file(
                    &target,
                    directive == "include_if_exists",
                    depth + 1,
                    &file_display,
                    line_no,
                    &mut IncludeCtx { label, stack, out },
                )?;
            }
            continue;
        }
        out.push(ConfLine { file: file_display.clone(), line: line_no, text: line_text });
    }
    Ok(())
}

fn resolve_include_path(base_dir: &Path, target: &Path) -> PathBuf {
    if target.is_absolute() {
        target.to_path_buf()
    } else {
        base_dir.join(target)
    }
}

struct IncludeCtx<'a> {
    label: &'a str,
    stack: &'a mut Vec<PathBuf>,
    out: &'a mut Vec<ConfLine>,
}

fn expand_file(
    target: &Path,
    if_exists: bool,
    depth: usize,
    caller_file: &str,
    caller_line: usize,
    ctx: &mut IncludeCtx<'_>,
) -> Result<()> {
    if !target.exists() {
        if if_exists {
            return Ok(());
        }
        return Err(line_error(
            ctx.label,
            caller_file,
            caller_line,
            &format!("cannot open include file \"{}\"", target.display()),
        ));
    }
    let canon = std::fs::canonicalize(target).map_err(|_| {
        line_error(ctx.label, caller_file, caller_line, &format!("cannot resolve include file \"{}\"", target.display()))
    })?;
    if ctx.stack.contains(&canon) {
        return Err(line_error(
            ctx.label,
            caller_file,
            caller_line,
            &format!("include cycle detected for \"{}\"", target.display()),
        ));
    }
    let mut file = std::fs::File::open(&canon).map_err(|_| {
        line_error(ctx.label, caller_file, caller_line, &format!("cannot open include file \"{}\"", target.display()))
    })?;
    let meta = file.metadata().map_err(|_| {
        line_error(ctx.label, caller_file, caller_line, &format!("cannot inspect include file \"{}\"", target.display()))
    })?;
    if !meta.is_file() {
        return Err(line_error(
            ctx.label,
            caller_file,
            caller_line,
            &format!("include file \"{}\" is not a regular file", target.display()),
        ));
    }
    let mut contents = String::new();
    std::io::Read::read_to_string(&mut file, &mut contents).map_err(|_| {
        line_error(ctx.label, caller_file, caller_line, &format!("cannot read UTF-8 include file \"{}\"", target.display()))
    })?;
    ctx.stack.push(canon);
    let res = expand_inner(target, &contents, ctx.label, depth, ctx.stack, ctx.out);
    ctx.stack.pop();
    res
}

fn expand_dir(
    dir: &Path,
    label: &str,
    depth: usize,
    stack: &mut Vec<PathBuf>,
    out: &mut Vec<ConfLine>,
    caller_file: &str,
    caller_line: usize,
) -> Result<()> {
    let entries = std::fs::read_dir(dir).map_err(|_| {
        line_error(label, caller_file, caller_line, &format!("cannot open include_dir \"{}\"", dir.display()))
    })?;
    let mut files = Vec::new();
    let mut seen_names = HashSet::new();
    for entry in entries {
        let entry = entry.map_err(|_| {
            line_error(label, caller_file, caller_line, &format!("cannot read include_dir \"{}\"", dir.display()))
        })?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue };
        // PG 18.7 ignores dotfiles and files not ending in `.conf`.
        if name_str.starts_with('.') || !Path::new(name_str).extension().is_some_and(|e| e == "conf") {
            continue;
        }
        let path = entry.path();
        if path.is_file() && seen_names.insert(name_str.to_owned()) {
            files.push((name_str.to_owned(), path));
        }
    }
    files.sort_by(|(a, _), (b, _)| a.as_bytes().cmp(b.as_bytes()));
    for (_, file_path) in files {
        expand_file(&file_path, false, depth, caller_file, caller_line, &mut IncludeCtx { label, stack, out })?;
    }
    Ok(())
}

pub(crate) fn compile_pg_regex(pattern: &str) -> std::result::Result<Regex, &'static str> {
    if pattern.is_empty() {
        return Err("empty regular expression");
    }
    regex::compile(pattern, RegexFlags::default()).map_err(|_| "invalid regular expression")
}

pub(crate) fn regex_find(re: &Regex, subject: &str) -> Option<RegexMatch> {
    regex::find_at(re, subject, 0).ok().flatten()
}

pub(super) fn substitute_captures(template: &str, subject: &str, m: &RegexMatch) -> Option<String> {
    if !template.contains('\\') {
        return Some(template.to_owned());
    }
    let mut out = String::with_capacity(template.len());
    let mut chars = template.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('\\') => out.push('\\'),
            Some(d @ '1'..='9') => {
                let idx = (d as u8 - b'1') as usize;
                let (start, end) = m.groups.get(idx).copied().flatten()?;
                out.push_str(subject.get(start..end)?);
            }
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    Some(out)
}
