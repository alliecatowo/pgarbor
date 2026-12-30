//! The extra parts of `\d+` (psql's `describeOneTableDetails` with `verbose` set) for all
//! relation kinds: the FDW options, Storage, Compression, Stats target and Description columns,
//! and the footers Partition constraint, Owning table, Foreign server/FDW options, Not-null
//! constraints, View definition, Partitions/Child tables, Replica Identity, Access method and
//! Options. The layout and the footer order follow psql 18 `src/bin/psql/describe.c`.
use crate::cmd::shell_describe::{cell, rows, Relation};
use crate::ctx::{CliError, Ctx};
use pgarbor::Session;

/// The SQL fragment (starting with `, `) adding the `FDW options` column for foreign tables,
/// shown by both `\d` and `\d+` (`describe.c:1945`).
pub(crate) fn fdw_options_column(kind: &str) -> &'static str {
    if kind == "f" {
        ", CASE WHEN a.attfdwoptions IS NULL THEN '' ELSE \
         '(' || pg_catalog.array_to_string(ARRAY(SELECT pg_catalog.quote_ident(option_name) || ' ' || \
         pg_catalog.quote_literal(option_value) FROM pg_catalog.pg_options_to_table(a.attfdwoptions)), ', ') \
         || ')' END AS \"FDW options\""
    } else {
        ""
    }
}

/// The SQL fragment (starting with `, `) that adds `\d+`'s extra columns to the column query of a
/// relation of this kind, in psql's order: Storage (every non-sequence kind), Compression (tables,
/// partitioned tables and materialized views), Stats target (tables, partitioned tables, indexes,
/// partitioned indexes, materialized views and foreign tables) and Description (every non-sequence
/// kind except indexes and TOAST tables).
pub(crate) fn verbose_columns(kind: &str) -> String {
    if kind == "S" {
        return String::new();
    }
    let mut sql = String::from(
        ", CASE a.attstorage WHEN 'p' THEN 'plain' WHEN 'e' THEN 'external' WHEN 'm' THEN 'main' \
         WHEN 'x' THEN 'extended' END AS \"Storage\"",
    );
    if matches!(kind, "r" | "p" | "m") {
        // Cells are text so that psql's left alignment holds for the number too.
        sql.push_str(
            ", CASE a.attcompression WHEN 'p' THEN 'pglz' WHEN 'l' THEN 'lz4' END AS \"Compression\"",
        );
    }
    if matches!(kind, "r" | "p" | "m" | "f" | "i" | "I") {
        sql.push_str(
            ", (CASE WHEN a.attstattarget = -1 THEN NULL ELSE a.attstattarget END)::text AS \"Stats target\"",
        );
    }
    if matches!(kind, "r" | "p" | "m" | "f" | "v" | "c") {
        sql.push_str(", pg_catalog.col_description(a.attrelid, a.attnum) AS \"Description\"");
    }
    sql
}

/// The `Partition constraint:` (or `No partition constraint`) footer for a partition child in `\d+`.
pub(crate) fn partition_constraint_footer(ctx: &mut Ctx, session: &mut Session, oid: &str) -> Result<(), CliError> {
    let sql = format!("SELECT pg_catalog.pg_get_partition_constraintdef({oid}::oid)");
    for row in rows(ctx, session, &sql)? {
        match row.first().and_then(Option::as_deref) {
            None | Some("") => ctx.out_line("No partition constraint"),
            Some(def) => ctx.out_line(&format!("Partition constraint: {def}")),
        }
    }
    Ok(())
}

/// The `Owning table:` footer for a TOAST table (`relkind = 't'`).
pub(crate) fn toast_owner_footer(ctx: &mut Ctx, session: &mut Session, oid: &str) -> Result<(), CliError> {
    let sql = format!(
        "SELECT n.nspname, c.relname FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.reltoastrelid = {oid}::oid"
    );
    for row in rows(ctx, session, &sql)? {
        ctx.out_line(&format!("Owning table: \"{}.{}\"", cell(&row, 0), cell(&row, 1)));
    }
    Ok(())
}

/// The `Server:` and optional `FDW options:` footers for a foreign table (`relkind = 'f'`).
pub(crate) fn foreign_table_footers(ctx: &mut Ctx, session: &mut Session, oid: &str) -> Result<(), CliError> {
    let sql = format!(
        "SELECT s.srvname, pg_catalog.array_to_string(ARRAY(\
         SELECT pg_catalog.quote_ident(option_name) || ' ' || pg_catalog.quote_literal(option_value) \
         FROM pg_catalog.pg_options_to_table(f.ftoptions)), ', ') \
         FROM pg_catalog.pg_foreign_table f, pg_catalog.pg_foreign_server s \
         WHERE f.ftrelid = {oid}::oid AND s.oid = f.ftserver"
    );
    for row in rows(ctx, session, &sql)? {
        ctx.out_line(&format!("Server: {}", cell(&row, 0)));
        let opts = cell(&row, 1);
        if !opts.is_empty() {
            ctx.out_line(&format!("FDW options: ({opts})"));
        }
    }
    Ok(())
}

/// Lists partitions or child tables (with bounds, `PARTITIONED`/`FOREIGN` and `DETACH PENDING`
/// under `\d+`), or prints the summary count under `\d`. Matches `describe.c:3484-3562`.
pub(crate) fn describe_children(
    ctx: &mut Ctx,
    session: &mut Session,
    oid: &str,
    is_partitioned: bool,
    plus: bool,
) -> Result<(), CliError> {
    let sql = format!(
        "SELECT c.oid::pg_catalog.regclass::text, c.relkind::text, i.inhdetachpending::text, \
         pg_catalog.pg_get_expr(c.relpartbound, c.oid) \
         FROM pg_catalog.pg_class c, pg_catalog.pg_inherits i \
         WHERE c.oid = i.inhrelid AND i.inhparent = {oid}::oid \
         ORDER BY pg_catalog.pg_get_expr(c.relpartbound, c.oid) = 'DEFAULT', \
         c.oid::pg_catalog.regclass::pg_catalog.text"
    );
    let found = rows(ctx, session, &sql)?;
    if is_partitioned && found.is_empty() {
        ctx.out_line("Number of partitions: 0");
        return Ok(());
    }
    if !plus {
        if !found.is_empty() {
            let label = if is_partitioned { "Number of partitions" } else { "Number of child tables" };
            ctx.out_line(&format!("{label}: {} (Use \\d+ to list them.)", found.len()));
        }
        return Ok(());
    }
    let label = if is_partitioned { "Partitions" } else { "Child tables" };
    let pad = " ".repeat(label.len());
    for (i, row) in found.iter().enumerate() {
        let mut line = if i == 0 {
            format!("{label}: {}", cell(row, 0))
        } else {
            format!("{pad}  {}", cell(row, 0))
        };
        if let Some(bound) = row.get(3).and_then(Option::as_deref) {
            line.push(' ');
            line.push_str(bound);
        }
        match cell(row, 1).as_str() {
            "p" | "I" => line.push_str(", PARTITIONED"),
            "f" => line.push_str(", FOREIGN"),
            _ => {}
        }
        if cell(row, 2) == "true" {
            line.push_str(" (DETACH PENDING)");
        }
        if i + 1 < found.len() {
            line.push(',');
        }
        ctx.out_line(&line);
    }
    Ok(())
}

/// The Options footer (the reloptions of the relation and of its TOAST table), printed by `\d+`
/// for tables, indexes, views and materialized views alike.
pub(crate) fn options_footer(ctx: &mut Ctx, session: &mut Session, oid: &str) -> Result<(), CliError> {
    let options = format!(
        "SELECT pg_catalog.array_to_string(COALESCE(c.reloptions, '{{}}') || \
         ARRAY(SELECT 'toast.' || x FROM pg_catalog.unnest(COALESCE(tc.reloptions, '{{}}')) x), ', ') \
         FROM pg_catalog.pg_class c LEFT JOIN pg_catalog.pg_class tc ON tc.oid = c.reltoastrelid \
         WHERE c.oid = {oid}::oid"
    );
    for row in rows(ctx, session, &options)? {
        let text = cell(&row, 0);
        if !text.is_empty() {
            ctx.out_line(&format!("Options: {text}"));
        }
    }
    Ok(())
}

/// The footers that psql prints before the triggers: Not-null constraints (tables and partitioned
/// tables) and the view definition (views and materialized views), both only with `+`.
pub(crate) fn footers_before_triggers(ctx: &mut Ctx, session: &mut Session, relation: &Relation) -> Result<(), CliError> {
    let oid = relation.oid.as_str();
    if matches!(relation.kind.as_str(), "r" | "m" | "f" | "p" | "I" | "t") {
        let sql = format!(
            "SELECT c.conname, a.attname, c.connoinherit::text, c.conislocal::text, (c.coninhcount <> 0)::text, \
             c.convalidated::text FROM pg_catalog.pg_constraint c \
             JOIN pg_catalog.pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = c.conkey[1] \
             WHERE c.contype = 'n' AND c.conrelid = {oid}::oid ORDER BY a.attnum"
        );
        let found = rows(ctx, session, &sql)?;
        if !found.is_empty() {
            ctx.out_line("Not-null constraints:");
        }
        for row in &found {
            let flags = if cell(row, 2) == "true" {
                " NO INHERIT".to_string()
            } else if cell(row, 3) == "true" && cell(row, 4) == "true" {
                " (local, inherited)".to_string()
            } else if cell(row, 4) == "true" {
                " (inherited)".to_string()
            } else {
                String::new()
            };
            let invalid = if cell(row, 5) == "true" { "" } else { " NOT VALID" };
            ctx.out_line(&format!("    \"{}\" NOT NULL \"{}\"{flags}{invalid}", cell(row, 0), cell(row, 1)));
        }
    }
    if matches!(relation.kind.as_str(), "v" | "m") {
        let sql = format!("SELECT pg_catalog.pg_get_viewdef({oid}::oid, true)");
        for row in rows(ctx, session, &sql)? {
            ctx.out_line("View definition:");
            ctx.out_line(&cell(&row, 0));
        }
    }
    Ok(())
}

/// The footers that psql prints after the partition and inheritance lines: Replica Identity
/// (tables and materialized views), Access method and Options.
pub(crate) fn footers_after_partitions(ctx: &mut Ctx, session: &mut Session, relation: &Relation) -> Result<(), CliError> {
    let oid = relation.oid.as_str();
    if matches!(relation.kind.as_str(), "r" | "m") {
        // psql's test: the default identity is hidden, where a catalog table's default is NOTHING.
        let catalog = relation.schema == "pg_catalog";
        // An index identity ('i') is shown on the index, never here.
        let shown = match relation.replident.as_str() {
            "i" => false,
            "d" => catalog,
            "n" => !catalog,
            _ => true,
        };
        if shown {
            let text = match relation.replident.as_str() {
                "f" => "FULL",
                "n" => "NOTHING",
                _ => "???",
            };
            ctx.out_line(&format!("Replica Identity: {text}"));
        }
    }
    access_method_footer(ctx, session, oid)?;
    options_footer(ctx, session, oid)?;
    Ok(())
}

/// The `Access method:` footer line printed by `\d+` when the relation has an access method.
pub(crate) fn access_method_footer(ctx: &mut Ctx, session: &mut Session, oid: &str) -> Result<(), CliError> {
    let access = format!(
        "SELECT am.amname FROM pg_catalog.pg_class c LEFT JOIN pg_catalog.pg_am am ON am.oid = c.relam \
         WHERE c.oid = {oid}::oid"
    );
    for row in rows(ctx, session, &access)? {
        if row.first().and_then(|value| value.as_ref()).is_some() {
            ctx.out_line(&format!("Access method: {}", cell(&row, 0)));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::cmd::shell_describe::describe_relation;

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);

    impl Write for Buf {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("lock").extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }

    fn run_describe(session: &mut Session, name: &str, plus: bool) -> (String, String) {
        let (out, err) = (Buf::default(), Buf::default());
        let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
        describe_relation(&mut ctx, session, name, plus).expect("describe");
        let stdout = String::from_utf8_lossy(&out.0.lock().expect("lock")).into_owned();
        let stderr = String::from_utf8_lossy(&err.0.lock().expect("lock")).into_owned();
        (stdout, stderr)
    }

    fn exec_ok(session: &mut Session, sql: &str) {
        let out = session.simple_query_raw(sql);
        assert!(out.error.is_none(), "sql failed: {sql}: {:?}", out.error);
    }

    #[test]
    fn verbose_columns_follow_psql_per_kind() {
        assert_eq!(verbose_columns("S"), "");
        for kind in ["r", "p", "m"] {
            let cols = verbose_columns(kind);
            assert!(cols.contains("AS \"Storage\"") && cols.contains("AS \"Compression\"") && cols.contains("AS \"Stats target\"") && cols.ends_with("AS \"Description\""), "{kind}: {cols}");
        }
        let foreign = verbose_columns("f");
        assert!(foreign.contains("AS \"Storage\"") && !foreign.contains("Compression") && foreign.contains("AS \"Stats target\"") && foreign.ends_with("AS \"Description\""));
        for kind in ["v", "c"] {
            let cols = verbose_columns(kind);
            assert!(cols.contains("AS \"Storage\"") && !cols.contains("Compression") && !cols.contains("Stats target") && cols.ends_with("AS \"Description\""), "{kind}: {cols}");
        }
        for kind in ["i", "I"] {
            let cols = verbose_columns(kind);
            assert!(cols.contains("AS \"Storage\"") && cols.contains("AS \"Stats target\"") && !cols.contains("Description") && !cols.contains("Compression"), "{kind}: {cols}");
        }
        let toast = verbose_columns("t");
        assert!(toast.contains("AS \"Storage\"") && !toast.contains("Compression") && !toast.contains("Stats target") && !toast.contains("Description"));
        assert!(fdw_options_column("f").contains("AS \"FDW options\""));
        assert_eq!(fdw_options_column("r"), "");
    }

    #[test]
    fn describe_plus_all_relation_kinds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = pgarbor::Database::create(dir.path().join("desc_plus.pga"), pgarbor::OpenOptions::default()).expect("db");
        let mut s = db.session("main", pgarbor::SessionOptions::default()).expect("session");

        // Sequence (S)
        exec_ok(&mut s, "CREATE SEQUENCE myseq START 10");
        let (out, err) = run_describe(&mut s, "myseq", true);
        assert!(err.is_empty(), "seq stderr: {err}");
        assert!(out.contains("Sequence \"public.myseq\"") && !out.contains("Storage"), "seq: {out}");

        // Partitioned table (p) with 0 partitions and Not-null constraint
        exec_ok(&mut s, "CREATE TABLE pempty (id int NOT NULL, k int) PARTITION BY RANGE (k)");
        let (out, err) = run_describe(&mut s, "pempty", true);
        assert!(err.is_empty(), "pempty stderr: {err}");
        assert!(out.contains("Partitioned table \"public.pempty\""), "pempty: {out}");
        assert!(out.contains("Compression") && out.contains("Stats target") && out.contains("Description"), "pempty cols: {out}");
        assert!(out.contains("Partition key: RANGE (k)"), "pempty key: {out}");
        assert!(out.contains("Not-null constraints:"), "pempty nn: {out}");
        assert!(out.contains("Number of partitions: 0"), "pempty count: {out}");

        // Partitioned table (p) with 2 partitions including DEFAULT (DEFAULT sorts last)
        exec_ok(&mut s, "CREATE TABLE part (k int, v text) PARTITION BY RANGE (k)");
        exec_ok(&mut s, "CREATE TABLE part_def PARTITION OF part DEFAULT");
        exec_ok(&mut s, "CREATE TABLE part_1 PARTITION OF part FOR VALUES FROM (1) TO (10)");
        exec_ok(&mut s, "CREATE INDEX part_idx ON part (k)");
        let (out, err) = run_describe(&mut s, "part", true);
        assert!(err.is_empty(), "part stderr: {err}");
        assert!(out.contains("Partitions: part_1 FOR VALUES FROM (1) TO (10),"), "part list: {out}");
        assert!(out.contains("            part_def DEFAULT"), "part align: {out}");
        let p1 = out.find("part_1").expect("part_1");
        let pd = out.find("part_def").expect("part_def");
        assert!(p1 < pd, "DEFAULT must sort after non-DEFAULT: {out}");

        // Child partition (r) shows Partition constraint:
        let (out, err) = run_describe(&mut s, "part_1", true);
        assert!(err.is_empty(), "part_1 stderr: {err}");
        assert!(out.contains("Partition of: part FOR VALUES FROM (1) TO (10)"), "part_1 of: {out}");
        assert!(out.contains("Partition constraint:"), "part_1 constraint: {out}");

        // Partitioned index (I)
        let (out, err) = run_describe(&mut s, "part_idx", true);
        assert!(err.is_empty(), "part_idx stderr: {err}");
        assert!(out.contains("Partitioned index \"public.part_idx\""), "part_idx title: {out}");
        assert!(out.contains("Storage") && out.contains("Stats target") && !out.contains("Description"), "part_idx cols: {out}");
        assert!(out.contains("Partitions: part_1_k_idx,\n            part_def_k_idx"), "part_idx list: {out}");

        // Inherited parent shows Child tables:
        exec_ok(&mut s, "CREATE TABLE base (a int)");
        exec_ok(&mut s, "CREATE TABLE child (b int) INHERITS (base)");
        let (out, err) = run_describe(&mut s, "base", true);
        assert!(err.is_empty(), "base stderr: {err}");
        assert!(out.contains("Child tables: child"), "base children: {out}");
        let (out_plain, err) = run_describe(&mut s, "base", false);
        assert!(err.is_empty(), "base plain stderr: {err}");
        assert!(out_plain.contains("Number of child tables: 1 (Use \\d+ to list them.)"), "base plain: {out_plain}");

        // Composite type (c)
        exec_ok(&mut s, "CREATE TYPE pair AS (x int, y text)");
        let (out, err) = run_describe(&mut s, "pair", true);
        assert!(err.is_empty(), "pair stderr: {err}");
        assert!(out.contains("Composite type \"public.pair\""), "pair title: {out}");
        assert!(out.contains("Storage") && out.contains("Description") && !out.contains("Compression") && !out.contains("Stats target"), "pair cols: {out}");

        // Foreign table (f) with column and table FDW options.
        let fdw_setup = s.simple_query_raw(
            "CREATE FOREIGN DATA WRAPPER myfdw; CREATE SERVER mysrv FOREIGN DATA WRAPPER myfdw; \
             CREATE FOREIGN TABLE ft (a int OPTIONS (col_opt 'v1')) SERVER mysrv OPTIONS (tbl_opt 'v2')"
        );
        assert!(fdw_setup.error.is_none(), "fdw setup failed: {:?}", fdw_setup.error);
        let (out, err) = run_describe(&mut s, "ft", true);
        assert!(err.is_empty(), "ft stderr: {err}");
        assert!(out.contains("Foreign table \"public.ft\""), "ft title: {out}");
        assert!(out.contains("FDW options") && out.contains("col_opt 'v1'"), "ft col opts: {out}");
        assert!(out.contains("Storage") && out.contains("Stats target") && out.contains("Description"), "ft cols: {out}");
        assert!(out.contains("Server: mysrv"), "ft server: {out}");
        assert!(out.contains("FDW options: (tbl_opt 'v2')"), "ft tbl opts: {out}");

        s.close();
        db.close().expect("close");
    }
}
