//! The extra parts of `\d+` (psql's `describeOneTableDetails` with `verbose` set) for tables,
//! materialized views and views: the Storage, Compression, Stats target and Description columns,
//! and the footers Not-null constraints, View definition, Replica Identity, Access method and
//! Options. The layout and the footer order follow psql 18 `src/bin/psql/describe.c`.
use pgarbor_common::PgError;

use crate::cmd::shell_describe::{cell, rows, Relation};
use crate::ctx::{CliError, Ctx};
use pgarbor::Session;

/// Whether `\d+` of a relation of this kind is implemented: ordinary tables, views, materialized
/// views and (non-partition) indexes. Sequences and partitioned objects are not written yet.
pub(crate) fn supported_kind(kind: &str) -> bool {
    matches!(kind, "r" | "v" | "m" | "i")
}

/// The SQL fragment (starting with `, `) that adds `\d+`'s extra columns to the column query of a
/// relation of this kind, in psql's order: Storage (every kind), Compression (tables and
/// materialized views), Stats target (tables, indexes and materialized views) and Description
/// (every kind but indexes).
pub(crate) fn verbose_columns(kind: &str) -> String {
    let mut sql = String::from(
        ", CASE a.attstorage WHEN 'p' THEN 'plain' WHEN 'e' THEN 'external' WHEN 'm' THEN 'main' \
         WHEN 'x' THEN 'extended' END AS \"Storage\"",
    );
    if matches!(kind, "r" | "m") {
        // Cells are text so that psql's left alignment holds for the number too.
        sql.push_str(
            ", CASE a.attcompression WHEN 'p' THEN 'pglz' WHEN 'l' THEN 'lz4' END AS \"Compression\"",
        );
    }
    if matches!(kind, "r" | "m" | "i") {
        sql.push_str(
            ", (CASE WHEN a.attstattarget = -1 THEN NULL ELSE a.attstattarget END)::text AS \"Stats target\"",
        );
    }
    if kind != "i" {
        sql.push_str(", pg_catalog.col_description(a.attrelid, a.attnum) AS \"Description\"");
    }
    sql
}

/// The Options footer (the reloptions of the relation and of its TOAST table), printed by `\d+`
/// for tables, indexes and materialized views alike.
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

/// The footers that psql prints before the triggers: Not-null constraints (tables) and the view
/// definition (views and materialized views), both only with `+`.
pub(crate) fn footers_before_triggers(ctx: &mut Ctx, session: &mut Session, relation: &Relation) -> Result<(), CliError> {
    let oid = relation.oid.as_str();
    if relation.kind == "r" {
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
    let access = format!(
        "SELECT am.amname FROM pg_catalog.pg_class c LEFT JOIN pg_catalog.pg_am am ON am.oid = c.relam \
         WHERE c.oid = {oid}::oid"
    );
    for row in rows(ctx, session, &access)? {
        if row.first().and_then(|value| value.as_ref()).is_some() {
            ctx.out_line(&format!("Access method: {}", cell(&row, 0)));
        }
    }
    options_footer(ctx, session, oid)?;
    Ok(())
}

/// The error for a `\d+` that this unit does not implement yet, named by its feature.
pub(crate) fn unimplemented(what: &str) -> CliError {
    CliError::from(PgError::unimplemented("CLI-09", what))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verbose_columns_follow_psql_per_kind() {
        let table = verbose_columns("r");
        assert!(table.contains("AS \"Compression\"") && table.contains("AS \"Stats target\""));
        assert!(table.ends_with("AS \"Description\""));
        // A view has Storage and Description only.
        let view = verbose_columns("v");
        assert!(!view.contains("Compression") && !view.contains("Stats target") && view.contains("AS \"Description\""));
        // An index has Storage and Stats target, and no Description.
        let index = verbose_columns("i");
        assert!(index.contains("AS \"Storage\"") && index.contains("AS \"Stats target\""));
        assert!(!index.contains("Description") && !index.contains("Compression"));
    }
}
