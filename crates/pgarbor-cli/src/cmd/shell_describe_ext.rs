//! Extended backslash-command modifiers (`S` and `+`) and SQL builders for `shell_describe`
//! and `shell_meta`, following PostgreSQL 18.7 `src/bin/psql/command.c` and `describe.c`.
use pgarbor::Session;

use crate::cmd::shell_describe::{cell, fetch, print_titled};
use crate::cmd::shell_meta::{pattern_to_regex, sql_literal, write_diagnostic, ShellSettings};
use crate::ctx::{CliError, Ctx};

/// Commands that accept the `S` (system objects) modifier in PG 18.7 psql.
fn accepts_system(command: &str) -> bool {
    matches!(
        command,
        "d" | "dt" | "dv" | "di" | "ds" | "dm" | "dE" | "dn" | "du" | "dg" | "dT" | "dD" | "df" | "dp" | "z"
    )
}

/// Commands that accept the `+` (verbose) modifier in PG 18.7 psql.
fn accepts_plus(command: &str) -> bool {
    matches!(
        command,
        "d" | "dt" | "dv" | "di" | "ds" | "dm" | "dE" | "dn" | "du" | "dg"
            | "dy" | "l" | "dx" | "dT" | "dD" | "df" | "sf" | "sv"
    )
}

/// Validates `S` and `+` modifiers on a parsed backslash command.
/// On rejection, emits PG 18.7's `invalid command \{raw}` diagnostic and returns `false`.
pub(crate) fn validate_modifiers(ctx: &mut Ctx, command: &str, plus: bool, system: bool) -> bool {
    if (system && !accepts_system(command)) || (plus && !accepts_plus(command)) {
        let raw = format!(
            "{command}{}{}",
            if system { "S" } else { "" },
            if plus { "+" } else { "" }
        );
        write_diagnostic(ctx, &format!("invalid command \\{raw}"));
        return false;
    }
    true
}

/// psql's `printACLColumn` expression (`describe.c:6880-6889`).
pub(crate) fn acl_column(colname: &str) -> String {
    format!(
        "CASE WHEN pg_catalog.array_length({colname}, 1) = 0 THEN '(none)' \
         ELSE pg_catalog.array_to_string({colname}, E'\\n') END AS \"Access privileges\""
    )
}

/// Name pattern WHERE clause with `system` (`S` modifier) support.
/// When `system && pattern.is_empty()`, system schemas are included but only visible objects match.
pub(crate) fn name_clause_with(
    pattern: &str,
    schema_column: &str,
    name_column: &str,
    visible: &str,
    system: bool,
) -> String {
    if system && pattern.is_empty() {
        format!("AND {visible}")
    } else if pattern.is_empty() {
        format!("AND {schema_column} <> 'pg_catalog' AND {schema_column} <> 'information_schema' AND {visible}")
    } else if let Some((schema, name)) = pattern.split_once('.') {
        format!(
            "AND {schema_column} ~ {} AND {name_column} ~ {}",
            sql_literal(&pattern_to_regex(schema)),
            sql_literal(&pattern_to_regex(name))
        )
    } else {
        format!(
            "AND {name_column} ~ {} AND {visible}",
            sql_literal(&pattern_to_regex(pattern))
        )
    }
}

/// `\dn` / `\dn+` / `\dnS` / `\dnS+` (`listSchemas`).
pub(crate) fn schemas_sql(pattern: &str, plus: bool, system: bool) -> String {
    let filter = if !pattern.is_empty() {
        format!(" WHERE nspname ~ {}", sql_literal(&pattern_to_regex(pattern)))
    } else if system {
        String::new()
    } else {
        " WHERE nspname !~ '^pg_' AND nspname <> 'information_schema'".to_owned()
    };
    let extra = if plus {
        format!(
            ", {}, pg_catalog.obj_description(oid, 'pg_namespace') AS \"Description\"",
            acl_column("nspacl")
        )
    } else {
        String::new()
    };
    format!(
        "SELECT nspname AS \"Name\", pg_catalog.pg_get_userbyid(nspowner) AS \"Owner\"{extra} \
         FROM pg_catalog.pg_namespace{filter} ORDER BY 1"
    )
}

/// `\l` / `\l+` (`listAllDbs`).
pub(crate) fn databases_sql(pattern: &str, plus: bool) -> String {
    let filter = if pattern.is_empty() {
        String::new()
    } else {
        format!("WHERE d.datname ~ {}", sql_literal(&pattern_to_regex(pattern)))
    };
    let (extra, join) = if plus {
        (
            ", pg_catalog.pg_size_pretty(pg_catalog.pg_database_size(d.datname)) AS \"Size\", \
             t.spcname AS \"Tablespace\", \
             pg_catalog.shobj_description(d.oid, 'pg_database') AS \"Description\"",
            "JOIN pg_catalog.pg_tablespace t ON d.dattablespace = t.oid ",
        )
    } else {
        ("", "")
    };
    format!(
        "SELECT d.datname AS \"Name\", pg_catalog.pg_get_userbyid(d.datdba) AS \"Owner\", \
         pg_catalog.pg_encoding_to_char(d.encoding) AS \"Encoding\", \
         CASE d.datlocprovider WHEN 'b' THEN 'builtin' WHEN 'c' THEN 'libc' WHEN 'i' THEN 'icu' END AS \"Locale Provider\", \
         d.datcollate AS \"Collate\", d.datctype AS \"Ctype\", d.datlocale AS \"Locale\", d.daticurules AS \"ICU Rules\", \
         {}{extra} FROM pg_catalog.pg_database d {join}{filter} ORDER BY 1",
        acl_column("d.datacl")
    )
}

/// `\du` / `\dg` with `+` and `S` modifiers.
/// Keeps existing `\du+` behavior (system roles shown when `system || plus`).
pub(crate) fn roles_sql(pattern: &str, plus: bool, system: bool) -> String {
    let description = if plus {
        ", pg_catalog.shobj_description(r.oid, 'pg_authid') AS \"Description\""
    } else {
        ""
    };
    let filter = if !pattern.is_empty() {
        format!("WHERE r.rolname ~ {}", sql_literal(&pattern_to_regex(pattern)))
    } else if system || plus {
        String::new()
    } else {
        "WHERE r.rolname !~ '^pg_'".to_owned()
    };
    format!(
        "SELECT r.rolname AS \"Role name\", NULLIF(concat_ws(E'\\n', NULLIF(concat_ws(', ', \
         CASE WHEN r.rolsuper THEN 'Superuser' END, \
         CASE WHEN NOT r.rolinherit THEN 'No inheritance' END, \
         CASE WHEN r.rolcreaterole THEN 'Create role' END, \
         CASE WHEN r.rolcreatedb THEN 'Create DB' END, \
         CASE WHEN NOT r.rolcanlogin THEN 'Cannot login' END, \
         CASE WHEN r.rolreplication THEN 'Replication' END, \
         CASE WHEN r.rolbypassrls THEN 'Bypass RLS' END), ''), \
         CASE WHEN r.rolconnlimit = 0 THEN 'No connections' \
              WHEN r.rolconnlimit = 1 THEN '1 connection' \
              WHEN r.rolconnlimit > 1 THEN r.rolconnlimit::text || ' connections' END, \
         CASE WHEN r.rolvaliduntil IS NOT NULL THEN 'Password valid until ' || r.rolvaliduntil::text END), '') AS \"Attributes\"{description} \
         FROM pg_catalog.pg_roles r {filter} ORDER BY 1"
    )
}

/// `\dT` / `\dT+` / `\dTS` / `\dTS+` (`describeTypes`).
pub(crate) fn types_sql(pattern: &str, plus: bool, system: bool) -> String {
    let filter = name_clause_with(
        pattern,
        "n.nspname",
        "t.typname",
        "pg_catalog.pg_type_is_visible(t.oid)",
        system,
    );
    let extra = if plus {
        format!(
            "t.typname AS \"Internal name\", \
             CASE WHEN t.typrelid != 0 THEN CAST('tuple' AS pg_catalog.text) \
                  WHEN t.typlen < 0 THEN CAST('var' AS pg_catalog.text) \
                  ELSE CAST(t.typlen AS pg_catalog.text) END AS \"Size\", \
             pg_catalog.array_to_string(ARRAY(SELECT e.enumlabel FROM pg_catalog.pg_enum e \
                  WHERE e.enumtypid = t.oid ORDER BY e.enumsortorder), E'\\n') AS \"Elements\", \
             pg_catalog.pg_get_userbyid(t.typowner) AS \"Owner\", {}, ",
            acl_column("t.typacl")
        )
    } else {
        String::new()
    };
    format!(
        "SELECT n.nspname AS \"Schema\", pg_catalog.format_type(t.oid, NULL) AS \"Name\", {extra}\
         pg_catalog.obj_description(t.oid, 'pg_type') AS \"Description\" \
         FROM pg_catalog.pg_type t LEFT JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace \
         WHERE (t.typrelid = 0 OR (SELECT c.relkind = 'c' FROM pg_catalog.pg_class c WHERE c.oid = t.typrelid)) \
         AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_type el WHERE el.oid = t.typelem AND el.typarray = t.oid) \
         {filter} ORDER BY 1, 2"
    )
}

/// `\dD` / `\dD+` / `\dDS` / `\dDS+` (`listDomains`).
pub(crate) fn domains_sql(pattern: &str, plus: bool, system: bool) -> String {
    let filter = name_clause_with(
        pattern,
        "n.nspname",
        "t.typname",
        "pg_catalog.pg_type_is_visible(t.oid)",
        system,
    );
    let extra = if plus {
        format!(
            ", {}, pg_catalog.obj_description(t.oid, 'pg_type') AS \"Description\"",
            acl_column("t.typacl")
        )
    } else {
        String::new()
    };
    format!(
        "SELECT n.nspname AS \"Schema\", t.typname AS \"Name\", pg_catalog.format_type(t.typbasetype, t.typtypmod) AS \"Type\", \
         CASE WHEN t.typcollation <> bt.typcollation THEN co.collname END AS \"Collation\", \
         CASE WHEN t.typnotnull THEN 'not null' END AS \"Nullable\", t.typdefault AS \"Default\", \
         pg_catalog.array_to_string(ARRAY(SELECT pg_catalog.pg_get_constraintdef(r.oid, true) \
         FROM pg_catalog.pg_constraint r WHERE t.oid = r.contypid AND r.contype = 'c' ORDER BY 1), ' ') AS \"Check\"{extra} \
         FROM pg_catalog.pg_type t \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace \
         LEFT JOIN pg_catalog.pg_type bt ON bt.oid = t.typbasetype \
         LEFT JOIN pg_catalog.pg_collation co ON co.oid = t.typcollation \
         WHERE t.typtype = 'd' {filter} ORDER BY 1, 2"
    )
}

/// `\df` / `\df+` / `\dfS` / `\dfS+` (`describeFunctions`).
pub(crate) fn functions_sql(pattern: &str, plus: bool, system: bool) -> String {
    let filter = name_clause_with(
        pattern,
        "n.nspname",
        "p.proname",
        "pg_catalog.pg_function_is_visible(p.oid)",
        system,
    );
    let (extra, join) = if plus {
        (
            format!(
                ", CASE p.provolatile WHEN 'i' THEN 'immutable' WHEN 's' THEN 'stable' WHEN 'v' THEN 'volatile' END AS \"Volatility\", \
                 CASE p.proparallel WHEN 'r' THEN 'restricted' WHEN 's' THEN 'safe' WHEN 'u' THEN 'unsafe' END AS \"Parallel\", \
                 pg_catalog.pg_get_userbyid(p.proowner) AS \"Owner\", \
                 CASE WHEN p.prosecdef THEN 'definer' ELSE 'invoker' END AS \"Security\", \
                 CASE WHEN p.proleakproof THEN 'yes' ELSE 'no' END AS \"Leakproof?\", \
                 {}, l.lanname AS \"Language\", \
                 CASE WHEN l.lanname IN ('internal', 'c') THEN p.prosrc END AS \"Internal name\", \
                 pg_catalog.obj_description(p.oid, 'pg_proc') AS \"Description\"",
                acl_column("p.proacl")
            ),
            "LEFT JOIN pg_catalog.pg_language l ON l.oid = p.prolang ",
        )
    } else {
        (String::new(), "")
    };
    format!(
        "SELECT n.nspname AS \"Schema\", p.proname AS \"Name\", pg_catalog.pg_get_function_result(p.oid) AS \"Result data type\", \
         pg_catalog.pg_get_function_arguments(p.oid) AS \"Argument data types\", \
         CASE p.prokind WHEN 'a' THEN 'agg' WHEN 'w' THEN 'window' WHEN 'p' THEN 'proc' ELSE 'func' END AS \"Type\"{extra} \
         FROM pg_catalog.pg_proc p LEFT JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace {join}\
         WHERE true {filter} ORDER BY 1, 2, 4"
    )
}

/// `\dx+` (`listExtensionContents`, `describe.c:6236-6332`).
pub(crate) fn run_extension_contents(
    ctx: &mut Ctx,
    session: &mut Session,
    settings: &ShellSettings,
    pattern: &str,
) -> Result<(), CliError> {
    let filter = if pattern.is_empty() {
        String::new()
    } else {
        format!("WHERE e.extname ~ {}", sql_literal(&pattern_to_regex(pattern)))
    };
    let list_sql = format!("SELECT e.extname, e.oid::text FROM pg_catalog.pg_extension e {filter} ORDER BY 1");
    let Some(exts) = fetch(ctx, session, &list_sql)? else {
        return Ok(());
    };
    if exts.rows.is_empty() {
        let message = if pattern.is_empty() {
            "Did not find any extensions.".to_owned()
        } else {
            format!("Did not find any extension named \"{pattern}\".")
        };
        write_diagnostic(ctx, &message);
        return Ok(());
    }
    let width = crate::display::width_for(&settings.display);
    for row in &exts.rows {
        let extname = cell(row, 0);
        let oid = cell(row, 1);
        let sql = format!(
            "SELECT pg_catalog.pg_describe_object(classid, objid, objsubid) AS \"Object description\" \
             FROM pg_catalog.pg_depend \
             WHERE refclassid = 'pg_catalog.pg_extension'::pg_catalog.regclass AND refobjid = {oid}::oid AND deptype = 'e' \
             ORDER BY 1"
        );
        let Some(table) = fetch(ctx, session, &sql)? else {
            return Ok(());
        };
        let style = settings.display.style.clone();
        if style.format == crate::table::Format::Csv {
            ctx.out_line(crate::table::render_psql_csv(&table, &style).trim_end_matches('\n'));
            continue;
        }
        let text = crate::table::render(&table, &style, width)?;
        let title = format!("Objects in extension \"{extname}\"");
        if style.tuples_only {
            ctx.out_line(&text);
        } else if style.format == crate::table::Format::Unaligned {
            ctx.out_line(&title);
            ctx.out_line(&text);
        } else {
            print_titled(ctx, &title, &text);
        }
    }
    Ok(())
}

/// Formats a function or view definition with PG 18.7 line numbers (`print_with_linenumbers`,
/// `command.c:6465-6500`). For functions, header lines before the first line starting with
/// `"AS "`, `"BEGIN "`, or `"RETURN "` are indented with 8 spaces and unnumbered.
pub(crate) fn format_with_linenumbers(text: &str, is_func: bool) -> String {
    let mut in_header = is_func;
    let mut lineno = 0usize;
    let mut out = String::with_capacity(text.len() + 64);
    for line in text.lines() {
        if in_header
            && (line.starts_with("AS ")
                || line == "AS"
                || line.starts_with("BEGIN ")
                || line == "BEGIN"
                || line.starts_with("RETURN ")
                || line == "RETURN")
        {
            in_header = false;
        }
        if !in_header {
            lineno += 1;
        }
        if in_header {
            out.push_str(&format!("        {line}\n"));
        } else {
            out.push_str(&format!("{lineno:<7} {line}\n"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::cmd::shell_describe::{listing_sql_with, Listing};
    use crate::cmd::shell_meta::run_meta;

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);

    impl Write for Buf {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("lock").extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn run(session: &mut Session, settings: &mut ShellSettings, cmd: &str) -> (bool, String, String) {
        let (out, err) = (Buf::default(), Buf::default());
        let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
        let res = run_meta(&mut ctx, session, settings, "main", cmd);
        assert!(res.is_ok(), "unexpected error for {cmd}: {res:?}");
        let stdout = String::from_utf8_lossy(&out.0.lock().expect("lock")).into_owned();
        let stderr = String::from_utf8_lossy(&err.0.lock().expect("lock")).into_owned();
        (ctx.failed, stdout, stderr)
    }

    fn exec_ok(session: &mut Session, sql: &str) {
        let out = session.simple_query_raw(sql);
        assert!(out.error.is_none(), "sql failed: {sql}: {:?}", out.error);
    }

    #[test]
    fn format_with_linenumbers_matches_pg18() {
        let func = "CREATE OR REPLACE FUNCTION public.f(x int)\n RETURNS int\n LANGUAGE sql\nAS $function$\nSELECT x + 1;\n$function$\n";
        assert_eq!(
            format_with_linenumbers(func, true),
            "        CREATE OR REPLACE FUNCTION public.f(x int)\n\
             \x20        RETURNS int\n\
             \x20        LANGUAGE sql\n\
             1       AS $function$\n\
             2       SELECT x + 1;\n\
             3       $function$\n"
        );
        let begin_func = "CREATE FUNCTION g()\nBEGIN ATOMIC\nSELECT 1;\nEND;\n";
        assert!(format_with_linenumbers(begin_func, true).contains("1       BEGIN ATOMIC\n2       SELECT 1;\n"));
        let ret_func = "CREATE FUNCTION h()\nRETURN 1;\n";
        assert_eq!(
            format_with_linenumbers(ret_func, true),
            "        CREATE FUNCTION h()\n1       RETURN 1;\n"
        );
        let view = "CREATE OR REPLACE VIEW public.v AS\n SELECT 1;\n";
        assert_eq!(
            format_with_linenumbers(view, false),
            "1       CREATE OR REPLACE VIEW public.v AS\n2        SELECT 1;\n"
        );
    }

    #[test]
    fn sql_builders_reflect_modifiers() {
        assert!(!listing_sql_with(Listing::Schemas, false, true, "").contains("!~ '^pg_'"));
        assert!(listing_sql_with(Listing::Schemas, false, false, "").contains("!~ '^pg_'"));
        assert!(!listing_sql_with(Listing::Roles, false, true, "").contains("!~ '^pg_'"));
        assert!(!listing_sql_with(Listing::Types, false, true, "").contains("<> 'pg_catalog'"));
        assert!(!listing_sql_with(Listing::Domains, false, true, "").contains("<> 'pg_catalog'"));
        assert!(!listing_sql_with(Listing::Functions, false, true, "").contains("<> 'pg_catalog'"));
        assert!(!listing_sql_with(Listing::ForeignTables, false, true, "").contains("<> 'pg_catalog'"));
        assert!(listing_sql_with(Listing::ForeignTables, true, false, "").contains("AS \"Size\""));
    }

    #[test]
    fn shell_modifiers_end_to_end() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = pgarbor::Database::create(dir.path().join("ext.pga"), pgarbor::OpenOptions::default()).expect("db");
        let mut s = db.session("main", pgarbor::SessionOptions::default()).expect("session");
        let mut settings = ShellSettings::default();

        // Invalid modifiers emit PG 18.7 diagnostic (not 0A000).
        for (cmd, expected) in [
            ("\\q+", "invalid command \\q+"),
            ("\\dp+", "invalid command \\dp+"),
            ("\\z+", "invalid command \\z+"),
            ("\\ddp+", "invalid command \\ddp+"),
            ("\\timing+", "invalid command \\timing+"),
            ("\\dxS", "invalid command \\dxS"),
            ("\\dyS", "invalid command \\dyS"),
            ("\\ddpS", "invalid command \\ddpS"),
        ] {
            let (failed, _, err) = run(&mut s, &mut settings, cmd);
            assert!(failed, "{cmd} should fail");
            assert_eq!(err.trim(), expected, "{cmd}: {err}");
        }

        // \l+ includes Size, Tablespace, Description.
        let (failed, out, err) = run(&mut s, &mut settings, "\\l+");
        assert!(!failed, "\\l+ stderr: {err}");
        for col in ["Size", "Tablespace", "Description"] {
            assert!(out.contains(col), "\\l+ missing {col}: {out}");
        }

        // \dnS includes pg_catalog.
        let (failed, out, err) = run(&mut s, &mut settings, "\\dnS");
        assert!(!failed, "\\dnS stderr: {err}");
        assert!(out.contains("pg_catalog"), "\\dnS: {out}");

        // \duS includes pg_* roles.
        let (failed, out, err) = run(&mut s, &mut settings, "\\duS");
        assert!(!failed, "\\duS stderr: {err}");
        assert!(out.contains("pg_"), "\\duS: {out}");

        // \dS pg_class describes pg_class cleanly; \dS pg_c* lists matching system catalogs.
        let (failed, out, err) = run(&mut s, &mut settings, "\\dS pg_class");
        assert!(!failed, "\\dS pg_class stderr: {err}");
        assert!(out.contains("Table \"pg_catalog.pg_class\""), "\\dS pg_class: {out}");
        let (failed, out, err) = run(&mut s, &mut settings, "\\dS pg_c*");
        assert!(!failed, "\\dS pg_c* stderr: {err}");
        assert!(out.contains("pg_class"), "\\dS pg_c*: {out}");

        // \zS lists system relation privileges.
        let (failed, out, err) = run(&mut s, &mut settings, "\\zS");
        assert!(!failed, "\\zS stderr: {err}");
        assert!(out.contains("pg_catalog"), "\\zS: {out}");

        // \dT+ and \dTS.
        let (failed, out, err) = run(&mut s, &mut settings, "\\dT+");
        assert!(!failed, "\\dT+ stderr: {err}");
        for col in ["Internal name", "Size", "Elements", "Owner", "Access privileges", "Description"] {
            assert!(out.contains(col), "\\dT+ missing {col}: {out}");
        }
        let (failed, out, err) = run(&mut s, &mut settings, "\\dTS");
        assert!(!failed, "\\dTS stderr: {err}");
        assert!(out.contains("pg_catalog"), "\\dTS: {out}");

        // \dD+ and \dDS.
        exec_ok(&mut s, "CREATE DOMAIN pos_int AS int CHECK (VALUE > 0)");
        let (failed, out, err) = run(&mut s, &mut settings, "\\dD+");
        assert!(!failed, "\\dD+ stderr: {err}");
        assert!(out.contains("Access privileges") && out.contains("Description") && out.contains("pos_int"), "\\dD+: {out}");
        let (failed, _, err) = run(&mut s, &mut settings, "\\dDS");
        assert!(!failed, "\\dDS stderr: {err}");

        // \dE+ and \dES.
        let (_, out, err) = run(&mut s, &mut settings, "\\dE+");
        assert!(out.is_empty() && err.contains("Did not find any foreign tables."), "\\dE+: {err}");
        let (_, _, err) = run(&mut s, &mut settings, "\\dES");
        assert!(err.contains("Did not find any foreign tables."), "\\dES: {err}");
        exec_ok(&mut s, "CREATE FOREIGN DATA WRAPPER fdw1; CREATE SERVER srv1 FOREIGN DATA WRAPPER fdw1; CREATE FOREIGN TABLE ft1 (a int) SERVER srv1");
        let (failed, out, err) = run(&mut s, &mut settings, "\\dE+");
        assert!(!failed, "\\dE+ stderr: {err}");
        for col in ["Persistence", "Size", "Description", "ft1"] {
            assert!(out.contains(col), "\\dE+ missing {col}: {out}");
        }

        // \df+ and \dfS.
        exec_ok(&mut s, "CREATE FUNCTION add1(x int) RETURNS int LANGUAGE sql AS $$ SELECT x + 1 $$");
        let (failed, out, err) = run(&mut s, &mut settings, "\\df+");
        assert!(!failed, "\\df+ stderr: {err}");
        for col in ["Volatility", "Parallel", "Owner", "Security", "Access privileges", "Language", "Internal name", "Description", "add1"] {
            assert!(out.contains(col), "\\df+ missing {col}: {out}");
        }
        let (failed, out, err) = run(&mut s, &mut settings, "\\dfS");
        assert!(!failed, "\\dfS stderr: {err}");
        assert!(out.contains("pg_catalog"), "\\dfS: {out}");

        // \sf+ and \sv+.
        let (failed, out, err) = run(&mut s, &mut settings, "\\sf+ add1");
        assert!(!failed, "\\sf+ stderr: {err}");
        assert!(out.contains("        CREATE OR REPLACE FUNCTION") && out.contains("1       AS "), "\\sf+: {out}");
        exec_ok(&mut s, "CREATE VIEW v1 AS SELECT 1 AS n");
        let (failed, out, err) = run(&mut s, &mut settings, "\\sv+ v1");
        assert!(!failed, "\\sv+ stderr: {err}");
        assert!(out.starts_with("1       CREATE OR REPLACE VIEW "), "\\sv+: {out}");

        // \dx+ (no extensions matching missing name, and default installed extensions if any).
        let (failed, _, err) = run(&mut s, &mut settings, "\\dx+ no_such_ext");
        assert!(failed);
        assert!(err.contains("Did not find any extension named \"no_such_ext\"."), "\\dx+: {err}");
        let (_, out, err) = run(&mut s, &mut settings, "\\dx+");
        assert!(
            out.contains("Objects in extension") || err.contains("Did not find any extensions."),
            "\\dx+ out={out:?} err={err:?}"
        );

        s.close();
        db.close().expect("close");
    }
}
