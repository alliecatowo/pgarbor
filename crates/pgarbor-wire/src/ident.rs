// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! PostgreSQL 18.7 `pg_ident.conf` user-name maps and shared auth-config file helpers.
//!
//! Each mapping line has three fields:
//!   `map-name  system-username  pg-username`
//!
//! Supported PG 18.7 syntax:
//! * `#` comments (outside double quotes)
//! * Double-quoted fields (`"my name"`) with `""` escaping a literal `"`
//! * Leading `/` on an unquoted `system-username` for POSIX/ARE regex matching
//! * Capture-group substitution (`\1`..`\9`, `\\`) in `pg-username` for regex entries
//! * Unquoted `all` in `pg-username` matching any database role
//! * Backslash (`\`) line continuations
//! * `include`, `include_if_exists`, and `include_dir` directives with recursion-depth
//!   and cycle protection
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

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

/// Immutable, shareable snapshot of parsed `pg_ident.conf` mappings.
#[derive(Clone, Debug, Default)]
pub struct IdentMaps {
    pub(crate) path: Option<String>,
    entries: Arc<[IdentEntry]>,
}

#[derive(Clone, Debug)]
struct IdentEntry {
    map_name: String,
    system: SystemPattern,
    pg_user: PgUserPattern,
}

#[derive(Clone, Debug)]
enum SystemPattern {
    Exact(String),
    Regex(Regex),
}

#[derive(Clone, Debug)]
enum PgUserPattern {
    All,
    Exact(String),
    Template(String),
}

fn invalid_config(label: &str, reason: &str) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("{label}: {reason}"))
}

fn line_error(label: &str, file: &str, line: usize, reason: &str) -> PgError {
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
        if name_str.starts_with('.') || !name_str.ends_with(".conf") {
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

fn substitute_captures(template: &str, subject: &str, m: &RegexMatch) -> Option<String> {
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

impl IdentMaps {
    /// Load and parse a `pg_ident.conf` file (expanding any `include*` directives).
    pub fn load(path: &Path) -> Result<Self> {
        let mut file = std::fs::File::open(path)
            .map_err(|_| invalid_config("ident_file", "cannot open file"))?;
        let meta = file.metadata()
            .map_err(|_| invalid_config("ident_file", "cannot inspect file"))?;
        if !meta.is_file() {
            return Err(invalid_config("ident_file", "must be a regular file"));
        }
        let mut text = String::new();
        std::io::Read::read_to_string(&mut file, &mut text)
            .map_err(|_| invalid_config("ident_file", "cannot read UTF-8 file"))?;
        Self::parse(path, &text)
    }

    /// Parse `pg_ident.conf` contents (relative `include*` directives resolve against `path`).
    pub fn parse(path: &Path, text: &str) -> Result<Self> {
        let lines = expand_includes(path, text, "ident_file")?;
        let mut entries = Vec::new();
        for conf in lines {
            let entry = IdentEntry::parse(&conf.text)
                .map_err(|reason| line_error("ident_file", &conf.file, conf.line, reason))?;
            entries.push(entry);
        }
        Ok(Self {
            path: Some(path.to_string_lossy().into_owned()),
            entries: entries.into(),
        })
    }

    /// Return the source file path this map snapshot was loaded from, if any.
    pub fn path(&self) -> Option<&str> {
        self.path.as_deref()
    }

    /// True when no mapping entries are defined.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Number of mapping entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Return true if `map_name` permits `system_user` to log in as `pg_user`.
    /// Entries are checked in file order; the first match grants access.
    pub fn allows(&self, map_name: &str, system_user: &str, pg_user: &str) -> bool {
        self.entries.iter().any(|entry| {
            entry.map_name == map_name && entry.matches(system_user, pg_user)
        })
    }
}

impl IdentEntry {
    fn parse(line: &str) -> std::result::Result<Self, &'static str> {
        let fields = split_conf_fields(line)?;
        if fields.len() != 3 {
            return Err("expected 3 fields: map-name system-username pg-username");
        }
        let map_tok = unquote_token(fields[0])?;
        if map_tok.text.is_empty() {
            return Err("map name must not be empty");
        }
        if map_tok.text.chars().any(|c| c == '\0' || c.is_control()) {
            return Err("map name must not contain control characters");
        }
        let sys_tok = unquote_token(fields[1])?;
        if sys_tok.text.is_empty() {
            return Err("system username must not be empty");
        }
        let pg_tok = unquote_token(fields[2])?;
        if pg_tok.text.is_empty() {
            return Err("PostgreSQL username must not be empty");
        }
        let system = if !sys_tok.quoted && sys_tok.text.starts_with('/') {
            SystemPattern::Regex(compile_pg_regex(&sys_tok.text[1..])?)
        } else {
            SystemPattern::Exact(sys_tok.text)
        };
        let pg_user = if !pg_tok.quoted && pg_tok.text == "all" {
            PgUserPattern::All
        } else if matches!(system, SystemPattern::Regex(_)) && pg_tok.text.contains('\\') {
            PgUserPattern::Template(pg_tok.text)
        } else {
            PgUserPattern::Exact(pg_tok.text)
        };
        Ok(Self { map_name: map_tok.text, system, pg_user })
    }

    fn matches(&self, system_user: &str, pg_user: &str) -> bool {
        match &self.system {
            SystemPattern::Exact(expected) => {
                if expected != system_user {
                    return false;
                }
                match &self.pg_user {
                    PgUserPattern::All => true,
                    PgUserPattern::Exact(name) => name == pg_user,
                    PgUserPattern::Template(name) => name == pg_user,
                }
            }
            SystemPattern::Regex(re) => {
                let Some(m) = regex_find(re, system_user) else {
                    return false;
                };
                match &self.pg_user {
                    PgUserPattern::All => true,
                    PgUserPattern::Exact(name) => name == pg_user,
                    PgUserPattern::Template(tpl) => {
                        substitute_captures(tpl, system_user, &m).is_some_and(|s| s == pg_user)
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_quoted_all_and_regex_capture_maps() {
        let conf = "\
# comment
corp   \"Alice Smith\"   alice
corp   bob             all
corp   bob             \"all\"
corp   /^(.*)@example\\.com$   \\1
corp   /^(svc)-([a-z]+)$       \\1_\\2
corp   \"/literal\"            lit_user
corp   admin           \"my role\" # trailing comment
";
        let maps = IdentMaps::parse(Path::new("pg_ident.conf"), conf).expect("valid ident maps");
        assert_eq!(maps.len(), 7);
        assert!(maps.allows("corp", "Alice Smith", "alice"));
        assert!(!maps.allows("corp", "Alice Smith", "bob"));
        assert!(maps.allows("corp", "bob", "anything"));
        assert!(maps.allows("corp", "alice@example.com", "alice"));
        assert!(!maps.allows("corp", "alice@example.com", "bob"));
        assert!(!maps.allows("corp", "alice@other.com", "alice"));
        assert!(maps.allows("corp", "svc-api", "svc_api"));
        assert!(!maps.allows("corp", "svc-api", "svc-api"));
        assert!(maps.allows("corp", "/literal", "lit_user"));
        assert!(!maps.allows("corp", "xliteral", "lit_user"));
        assert!(maps.allows("corp", "admin", "my role"));
        assert!(!maps.allows("other_map", "Alice Smith", "alice"));
    }

    #[test]
    fn quoted_all_only_matches_literal_all_role() {
        let maps = IdentMaps::parse(Path::new("pg_ident.conf"), "m  u  \"all\"\n").expect("valid");
        assert!(maps.allows("m", "u", "all"));
        assert!(!maps.allows("m", "u", "postgres"));
    }

    #[test]
    fn backslash_continuation_and_escaped_quotes() {
        let conf = "m  \"a\"\"b\" \\\n   \"c\"\"d\"\n";
        let maps = IdentMaps::parse(Path::new("pg_ident.conf"), conf).expect("valid");
        assert!(maps.allows("m", "a\"b", "c\"d"));
        assert!(!maps.allows("m", "ab", "cd"));
    }

    #[test]
    fn regex_with_missing_capture_group_does_not_match() {
        let maps = IdentMaps::parse(Path::new("pg_ident.conf"), "m  /^foo(bar)?$  \\1\n").expect("valid");
        assert!(maps.allows("m", "foobar", "bar"));
        assert!(!maps.allows("m", "foo", ""));
    }

    #[test]
    fn malformed_ident_lines_fail_with_line_number() {
        for bad in [
            "m only_two",
            "m a b extra",
            "m \"unterminated b",
            "m / b",
            "m /[unclosed b",
            "m \"\" b",
            "m a b\\",
        ] {
            let err = IdentMaps::parse(Path::new("pg_ident.conf"), &format!("# ok\n{bad}\n"))
                .expect_err("expected parse failure");
            assert!(err.message.contains("line 2"), "{bad}: {}", err.message);
        }
    }

    #[test]
    fn include_directives_and_cycle_guard() {
        let dir = tempfile::tempdir().expect("tempdir");
        let inc_dir = dir.path().join("conf.d");
        std::fs::create_dir(&inc_dir).expect("mkdir");
        std::fs::write(inc_dir.join("01.conf"), "m  u1  r1\n").expect("write 01");
        std::fs::write(inc_dir.join("ignore.txt"), "garbage\n").expect("write txt");
        std::fs::write(inc_dir.join(".hidden.conf"), "garbage\n").expect("write hidden");
        std::fs::write(dir.path().join("extra.conf"), "m  u2  r2\n").expect("write extra");
        let main = dir.path().join("pg_ident.conf");
        std::fs::write(
            &main,
            "include extra.conf\ninclude_if_exists missing.conf\ninclude_dir conf.d\n",
        )
        .expect("write main");

        let maps = IdentMaps::load(&main).expect("load with includes");
        assert!(maps.allows("m", "u1", "r1"));
        assert!(maps.allows("m", "u2", "r2"));

        // Cycle detection.
        let a = dir.path().join("a.conf");
        let b = dir.path().join("b.conf");
        std::fs::write(&a, "include b.conf\n").expect("write a");
        std::fs::write(&b, "include a.conf\n").expect("write b");
        let err = IdentMaps::load(&a).expect_err("cycle must fail");
        assert!(err.message.contains("cycle"), "got: {}", err.message);

        // Directory include target rejected by metadata().is_file().
        let dir_inc = dir.path().join("dir_inc.conf");
        std::fs::write(&dir_inc, format!("include \"{}\"\n", inc_dir.display())).expect("write dir_inc");
        let err = IdentMaps::load(&dir_inc).expect_err("directory include must fail");
        assert!(err.message.contains("regular file"), "got: {}", err.message);

        // Control chars rejected in map names.
        let err = IdentMaps::parse(Path::new("pg_ident.conf"), "bad\tmap u r\n");
        assert!(err.is_err());
        let err = IdentMaps::parse(Path::new("pg_ident.conf"), "bad\x07map u r\n").expect_err("ctrl");
        assert!(err.message.contains("control"), "got: {}", err.message);
    }
}
