//! Dependency-ordered DDL emission for `pgarbor diff-sql`.
use pgarbor::{ChangeKind, SchemaChange, Session};

use crate::cmd::dump::quote_ident;
use crate::ctx::CliResult;

use super::migrate_diff::{
    emit_add_column_ddl, emit_column_modified_ddl, emit_constraint_add_ddl, emit_create_table_ddl,
    emit_function_ddl, emit_index_ddl, emit_sequence_create_ddl, emit_type_create_ddl,
    emit_view_ddl, format_qname2, format_qname_any, parse_arrow_new, split_qualified2,
    split_qualified3,
};

fn diff_bucket(c: &SchemaChange) -> u8 {
    match (c.kind, c.object_type) {
        (ChangeKind::Added | ChangeKind::Modified, "schema" | "type" | "domain" | "sequence" | "role") => 1,
        (ChangeKind::Added | ChangeKind::Modified, "table") => 2,
        (ChangeKind::Removed, "constraint") => 3,
        (ChangeKind::Removed, "index") => 4,
        (ChangeKind::Removed, "column") => 5,
        (ChangeKind::Added, "column") => 6,
        (ChangeKind::Modified, "column") => 7,
        (ChangeKind::Added | ChangeKind::Modified, "index") => 8,
        (ChangeKind::Added | ChangeKind::Modified, "constraint") => 9,
        (ChangeKind::Removed, "view" | "materialized view" | "function" | "procedure") => 10,
        (ChangeKind::Added | ChangeKind::Modified, "view" | "materialized view" | "function" | "procedure") => 11,
        (ChangeKind::Removed, "table") => 12,
        (ChangeKind::Removed, "sequence") => 13,
        (ChangeKind::Removed, "type" | "domain") => 14,
        (ChangeKind::Removed, "schema") => 15,
        (ChangeKind::Removed, "role") => 16,
        _ => 17,
    }
}

pub(super) fn emit_diff_ddl(s: &mut Session, changes: &[SchemaChange]) -> CliResult<Vec<String>> {
    // Emit in safe dependency order:
    // 1. schemas/types/domains/sequences/roles added or modified
    // 2. tables added or modified
    // 3. constraints & indexes removed
    // 4. columns removed / added / modified
    // 5. indexes added / modified, constraints added / modified
    // 6. views / matviews / functions / procedures
    // 7. dropped tables / sequences / types / domains / schemas / roles
    let mut out = Vec::new();
    let mut ordered: Vec<&SchemaChange> = changes.iter().collect();
    ordered.sort_by_key(|c| (diff_bucket(c), &c.name));

    for ch in ordered {
        emit_change_ddl(s, ch, &mut out)?;
    }
    Ok(out)
}

fn emit_change_ddl(s: &mut Session, ch: &SchemaChange, out: &mut Vec<String>) -> CliResult<()> {
    match (ch.kind, ch.object_type) {
        (ChangeKind::Added, "schema") => {
            out.push(format!("CREATE SCHEMA {};", quote_ident(&ch.name)?));
        }
        (ChangeKind::Removed, "schema") => {
            out.push(format!("DROP SCHEMA {};", quote_ident(&ch.name)?));
        }
        (ChangeKind::Modified, "schema") => {
            emit_schema_modified_ddl(ch, out)?;
        }
        (ChangeKind::Added, "type" | "domain") => {
            if let Some((sc, nm)) = split_qualified2(&ch.name) {
                out.push(emit_type_create_ddl(s, sc, nm)?);
            } else {
                out.push(format!("-- added {} {}", ch.object_type, ch.name));
            }
        }
        (ChangeKind::Removed, "type") => {
            out.push(format!("DROP TYPE {};", format_qname_any(&ch.name)?));
        }
        (ChangeKind::Removed, "domain") => {
            out.push(format!("DROP DOMAIN {};", format_qname_any(&ch.name)?));
        }
        (ChangeKind::Modified, "type" | "domain") => {
            emit_type_or_domain_modified_ddl(ch, out)?;
        }
        (ChangeKind::Added, "sequence") => {
            if let Some((sc, nm)) = split_qualified2(&ch.name) {
                out.push(emit_sequence_create_ddl(s, sc, nm)?);
            } else {
                out.push(format!("CREATE SEQUENCE {};", quote_ident(&ch.name)?));
            }
        }
        (ChangeKind::Removed, "sequence") => {
            out.push(format!("DROP SEQUENCE {};", format_qname_any(&ch.name)?));
        }
        (ChangeKind::Modified, "sequence") => {
            emit_sequence_modified_ddl(ch, out)?;
        }
        (ChangeKind::Added, "table") => {
            if let Some((sc, nm)) = split_qualified2(&ch.name) {
                emit_create_table_ddl(s, sc, nm, out)?;
            } else {
                out.push(format!("-- added table {}", ch.name));
            }
        }
        (ChangeKind::Removed, "table") => {
            out.push(format!("DROP TABLE {};", format_qname_any(&ch.name)?));
        }
        (ChangeKind::Modified, "table") => {
            emit_table_modified_ddl(ch, out)?;
        }
        (ChangeKind::Added, "column") => {
            if let Some((sc, tb, col)) = split_qualified3(&ch.name) {
                out.push(emit_add_column_ddl(s, sc, tb, col)?);
            } else {
                out.push(format!("-- added column {}", ch.name));
            }
        }
        (ChangeKind::Removed, "column") => {
            if let Some((sc, tb, col)) = split_qualified3(&ch.name) {
                out.push(format!(
                    "ALTER TABLE {} DROP COLUMN {};",
                    format_qname2(sc, tb)?,
                    quote_ident(col)?
                ));
            } else {
                out.push(format!("-- removed column {}", ch.name));
            }
        }
        (ChangeKind::Modified, "column") => {
            if let Some((sc, tb, col)) = split_qualified3(&ch.name) {
                emit_column_modified_ddl(&format_qname2(sc, tb)?, &quote_ident(col)?, &ch.details, out);
            } else {
                out.push(format!("-- modified column {}", ch.name));
            }
        }
        (ChangeKind::Added, "index") => {
            if let Some((sc, nm)) = split_qualified2(&ch.name) {
                if let Some(ddl) = emit_index_ddl(s, sc, nm, true)? {
                    out.push(ddl);
                }
            } else {
                out.push(format!("-- added index {}", ch.name));
            }
        }
        (ChangeKind::Removed, "index") => {
            out.push(format!("DROP INDEX {};", format_qname_any(&ch.name)?));
        }
        (ChangeKind::Modified, "index") => {
            emit_index_modified_ddl(s, ch, out)?;
        }
        (ChangeKind::Added, "constraint") => {
            if let Some((sc, tb, cn)) = split_qualified3(&ch.name) {
                out.push(emit_constraint_add_ddl(s, sc, tb, cn)?);
            } else {
                out.push(format!("-- added constraint {}", ch.name));
            }
        }
        (ChangeKind::Removed, "constraint") => {
            if let Some((sc, tb, cn)) = split_qualified3(&ch.name) {
                out.push(format!(
                    "ALTER TABLE {} DROP CONSTRAINT {};",
                    format_qname2(sc, tb)?,
                    quote_ident(cn)?
                ));
            } else {
                out.push(format!("-- removed constraint {}", ch.name));
            }
        }
        (ChangeKind::Modified, "constraint") => {
            if let Some((sc, tb, cn)) = split_qualified3(&ch.name) {
                let qt = format_qname2(sc, tb)?;
                let qc = quote_ident(cn)?;
                out.push(format!("ALTER TABLE {qt} DROP CONSTRAINT {qc};"));
                out.push(emit_constraint_add_ddl(s, sc, tb, cn)?);
            } else {
                out.push(format!("-- modified constraint {}", ch.name));
            }
        }
        (ChangeKind::Added, "view" | "materialized view") => {
            if let Some((sc, nm)) = split_qualified2(&ch.name) {
                out.push(emit_view_ddl(s, sc, nm, ch.object_type == "materialized view", false)?);
            }
        }
        (ChangeKind::Removed, "view") => {
            out.push(format!("DROP VIEW {};", format_qname_any(&ch.name)?));
        }
        (ChangeKind::Removed, "materialized view") => {
            out.push(format!("DROP MATERIALIZED VIEW {};", format_qname_any(&ch.name)?));
        }
        (ChangeKind::Modified, "view") => {
            if let Some((sc, nm)) = split_qualified2(&ch.name) {
                out.push(emit_view_ddl(s, sc, nm, false, true)?);
            }
        }
        (ChangeKind::Modified, "materialized view") => {
            let qn = format_qname_any(&ch.name)?;
            if let Some((sc, nm)) = split_qualified2(&ch.name) {
                out.push(format!("DROP MATERIALIZED VIEW {qn};"));
                out.push(emit_view_ddl(s, sc, nm, true, false)?);
            }
        }
        (ChangeKind::Added | ChangeKind::Modified, "function" | "procedure") => {
            out.push(emit_function_ddl(s, ch)?);
        }
        (ChangeKind::Removed, "function") => {
            out.push(format!("DROP FUNCTION {};", ch.name));
        }
        (ChangeKind::Removed, "procedure") => {
            out.push(format!("DROP PROCEDURE {};", ch.name));
        }
        (ChangeKind::Added, "role") => {
            out.push(format!("CREATE ROLE {};", quote_ident(&ch.name)?));
        }
        (ChangeKind::Removed, "role") => {
            out.push(format!("DROP ROLE {};", quote_ident(&ch.name)?));
        }
        (ChangeKind::Modified, "role") => {
            emit_role_modified_ddl(ch, out)?;
        }
        _ => {
            emit_comment_fallback(ch, out);
        }
    }
    Ok(())
}

fn emit_schema_modified_ddl(ch: &SchemaChange, out: &mut Vec<String>) -> CliResult<()> {
    let qn = quote_ident(&ch.name)?;
    for d in &ch.details {
        if let Some(owner) = parse_arrow_new(d, "owner ") {
            out.push(format!("ALTER SCHEMA {qn} OWNER TO {};", quote_ident(owner)?));
        } else if let Some(cmt) = parse_arrow_new(d, "comment ") {
            if cmt == "(none)" {
                out.push(format!("COMMENT ON SCHEMA {qn} IS NULL;"));
            } else {
                out.push(format!("COMMENT ON SCHEMA {qn} IS {cmt};"));
            }
        } else {
            out.push(format!("-- schema {qn}: {d}"));
        }
    }
    Ok(())
}

fn emit_type_or_domain_modified_ddl(ch: &SchemaChange, out: &mut Vec<String>) -> CliResult<()> {
    let kw = if ch.object_type == "domain" { "DOMAIN" } else { "TYPE" };
    let qn = format_qname_any(&ch.name)?;
    for d in &ch.details {
        if let Some(owner) = parse_arrow_new(d, "owner ") {
            out.push(format!("ALTER {kw} {qn} OWNER TO {};", quote_ident(owner)?));
        } else if ch.object_type == "domain" && d == "NOT NULL added" {
            out.push(format!("ALTER DOMAIN {qn} SET NOT NULL;"));
        } else if ch.object_type == "domain" && d == "NOT NULL removed" {
            out.push(format!("ALTER DOMAIN {qn} DROP NOT NULL;"));
        } else if ch.object_type == "domain" && parse_arrow_new(d, "default ").is_some() {
            if let Some(def) = parse_arrow_new(d, "default ") {
                if def == "(none)" {
                    out.push(format!("ALTER DOMAIN {qn} DROP DEFAULT;"));
                } else {
                    out.push(format!("ALTER DOMAIN {qn} SET DEFAULT {def};"));
                }
            }
        } else if let Some(cmt) = parse_arrow_new(d, "comment ") {
            if cmt == "(none)" {
                out.push(format!("COMMENT ON {kw} {qn} IS NULL;"));
            } else {
                out.push(format!("COMMENT ON {kw} {qn} IS {cmt};"));
            }
        } else {
            out.push(format!("-- {} {qn}: {d}", ch.object_type));
        }
    }
    Ok(())
}

fn emit_sequence_modified_ddl(ch: &SchemaChange, out: &mut Vec<String>) -> CliResult<()> {
    let qn = format_qname_any(&ch.name)?;
    let mut opts = Vec::new();
    for d in &ch.details {
        if let Some(v) = parse_arrow_new(d, "increment ") {
            opts.push(format!("INCREMENT BY {v}"));
        } else if let Some(v) = parse_arrow_new(d, "minimum value ") {
            opts.push(format!("MINVALUE {v}"));
        } else if let Some(v) = parse_arrow_new(d, "maximum value ") {
            opts.push(format!("MAXVALUE {v}"));
        } else if let Some(v) = parse_arrow_new(d, "start ") {
            opts.push(format!("START WITH {v}"));
        } else if let Some(v) = parse_arrow_new(d, "cache ") {
            opts.push(format!("CACHE {v}"));
        } else if d == "CYCLE added" {
            opts.push("CYCLE".into());
        } else if d == "CYCLE removed" {
            opts.push("NO CYCLE".into());
        } else if let Some(owner) = parse_arrow_new(d, "owner ") {
            out.push(format!("ALTER SEQUENCE {qn} OWNER TO {};", quote_ident(owner)?));
        } else if let Some(cmt) = parse_arrow_new(d, "comment ") {
            if cmt == "(none)" {
                out.push(format!("COMMENT ON SEQUENCE {qn} IS NULL;"));
            } else {
                out.push(format!("COMMENT ON SEQUENCE {qn} IS {cmt};"));
            }
        } else {
            out.push(format!("-- sequence {qn}: {d}"));
        }
    }
    if !opts.is_empty() {
        out.push(format!("ALTER SEQUENCE {qn} {};", opts.join(" ")));
    }
    Ok(())
}

fn emit_table_modified_ddl(ch: &SchemaChange, out: &mut Vec<String>) -> CliResult<()> {
    let qn = format_qname_any(&ch.name)?;
    for d in &ch.details {
        if d.starts_with("column ") && (d.ends_with(" added") || d.ends_with(" removed")) {
            continue; // emitted via dedicated column entries
        }
        if let Some(owner) = parse_arrow_new(d, "owner ") {
            out.push(format!("ALTER TABLE {qn} OWNER TO {};", quote_ident(owner)?));
        } else if let Some(pers) = parse_arrow_new(d, "persistence ") {
            if pers == "unlogged" {
                out.push(format!("ALTER TABLE {qn} SET UNLOGGED;"));
            } else if pers == "permanent" {
                out.push(format!("ALTER TABLE {qn} SET LOGGED;"));
            }
        } else if let Some(cmt) = parse_arrow_new(d, "comment ") {
            if cmt == "(none)" {
                out.push(format!("COMMENT ON TABLE {qn} IS NULL;"));
            } else {
                out.push(format!("COMMENT ON TABLE {qn} IS {cmt};"));
            }
        } else {
            out.push(format!("-- table {qn}: {d}"));
        }
    }
    Ok(())
}

fn emit_index_modified_ddl(s: &mut Session, ch: &SchemaChange, out: &mut Vec<String>) -> CliResult<()> {
    let qn = format_qname_any(&ch.name)?;
    let only_comment = ch.details.iter().all(|d| d.starts_with("comment "));
    if only_comment {
        for d in &ch.details {
            if let Some(cmt) = parse_arrow_new(d, "comment ") {
                if cmt == "(none)" {
                    out.push(format!("COMMENT ON INDEX {qn} IS NULL;"));
                } else {
                    out.push(format!("COMMENT ON INDEX {qn} IS {cmt};"));
                }
            }
        }
    } else if let Some((sc, nm)) = split_qualified2(&ch.name) {
        if let Some(ddl) = emit_index_ddl(s, sc, nm, true)? {
            out.push(format!("DROP INDEX {qn};"));
            out.push(ddl);
        } else {
            out.push(format!("-- index {qn} modified (constraint-backed): {}", ch.details.join("; ")));
        }
    }
    Ok(())
}

fn emit_role_modified_ddl(ch: &SchemaChange, out: &mut Vec<String>) -> CliResult<()> {
    let qn = quote_ident(&ch.name)?;
    let mut attrs = Vec::new();
    for d in &ch.details {
        match d.as_str() {
            "SUPERUSER added" => attrs.push("SUPERUSER".into()),
            "SUPERUSER removed" => attrs.push("NOSUPERUSER".into()),
            "INHERIT added" => attrs.push("INHERIT".into()),
            "INHERIT removed" => attrs.push("NOINHERIT".into()),
            "CREATEROLE added" => attrs.push("CREATEROLE".into()),
            "CREATEROLE removed" => attrs.push("NOCREATEROLE".into()),
            "CREATEDB added" => attrs.push("CREATEDB".into()),
            "CREATEDB removed" => attrs.push("NOCREATEDB".into()),
            "LOGIN added" => attrs.push("LOGIN".into()),
            "LOGIN removed" => attrs.push("NOLOGIN".into()),
            "REPLICATION added" => attrs.push("REPLICATION".into()),
            "REPLICATION removed" => attrs.push("NOREPLICATION".into()),
            "BYPASSRLS added" => attrs.push("BYPASSRLS".into()),
            "BYPASSRLS removed" => attrs.push("NOBYPASSRLS".into()),
            other => {
                if let Some(lim) = parse_arrow_new(other, "connection limit ") {
                    attrs.push(format!("CONNECTION LIMIT {lim}"));
                } else {
                    out.push(format!("-- role {qn}: {other}"));
                }
            }
        }
    }
    if !attrs.is_empty() {
        out.push(format!("ALTER ROLE {qn} {};", attrs.join(" ")));
    }
    Ok(())
}

fn emit_comment_fallback(ch: &SchemaChange, out: &mut Vec<String>) {
    let kind_word = match ch.kind {
        ChangeKind::Added => "added",
        ChangeKind::Removed => "removed",
        ChangeKind::Modified => "modified",
    };
    if ch.details.is_empty() {
        out.push(format!("-- {kind_word} {} {}", ch.object_type, ch.name));
    } else {
        out.push(format!("-- {kind_word} {} {}: {}", ch.object_type, ch.name, ch.details.join("; ")));
    }
}
