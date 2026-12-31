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
use std::path::Path;
use std::sync::Arc;

use pgarbor_common::Result;
use pgarbor_types::text::regex::Regex;

#[path = "ident_conf.rs"]
mod ident_conf;

pub(crate) use ident_conf::{
    compile_pg_regex, expand_includes, regex_find, split_conf_fields, split_selector_list,
    unquote_token,
};
use ident_conf::{invalid_config, line_error, substitute_captures};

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
