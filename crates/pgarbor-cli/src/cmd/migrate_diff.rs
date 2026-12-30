//! `pgarbor diff-sql` entry logic and per-object DDL introspection helpers.
use pgarbor::{Database, DiffBase, SchemaChange, Session, SessionOptions};
use pgarbor_branches::BranchRef;
use serde::Serialize;

use crate::cli::DiffSqlArgs;
use crate::cmd::dump::{quote_ident, quote_literal, required, text_rows};
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;

use super::migrate_diff_ddl::emit_diff_ddl;

#[derive(Serialize)]
struct DiffSqlReport {
    branch: String,
    against: Option<String>,
    snapshot: Option<String>,
    base_seq: u64,
    head_seq: u64,
    sql: String,
    statements: Vec<String>,
}

pub(super) fn diff_sql_on(ctx: &mut Ctx, db: &Database, args: &DiffSqlArgs) -> CliResult<Exit> {
    let (base, label) = match (&args.against, &args.snapshot) {
        (Some(other), _) => (DiffBase::Branch(BranchRef::name(other.clone())), format!("branch \"{other}\"")),
        (None, Some(snap)) => (DiffBase::Snapshot(snap.clone()), format!("snapshot \"{snap}\"")),
        (None, None) => (DiffBase::ForkPoint, "fork point".to_string()),
    };
    let diff = db.diff_branch(&args.branch, &base).map_err(|error| {
        let no_fork = base == DiffBase::ForkPoint
            && error.sqlstate == pgarbor::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE;
        let mut cli = CliError::from(error);
        if no_fork {
            cli.hint = Some("pass --against BRANCH or --snapshot LABEL to choose what to compare with".into());
        }
        cli
    })?;

    let mut head_sess = db
        .session(
            &args.branch,
            SessionOptions { application_name: "pgarbor diff-sql".into(), ..SessionOptions::default() },
        )
        .map_err(CliError::from)?;
    let statements_res = emit_diff_ddl(&mut head_sess, &diff.schema);
    head_sess.close();
    let statements = statements_res?;

    let mut out = String::new();
    out.push_str("-- PGArbor diff-sql\n");
    out.push_str(&format!("-- branch: {} (commit {})\n", diff.branch, diff.head_seq));
    out.push_str(&format!("-- base: {label} (commit {})\n", diff.base_seq));
    if statements.is_empty() {
        out.push_str("-- no schema changes\n");
    } else {
        out.push('\n');
        for stmt in &statements {
            out.push_str(stmt);
            out.push('\n');
        }
    }

    if ctx.json {
        ctx.emit_json(&DiffSqlReport {
            branch: diff.branch,
            against: args.against.clone(),
            snapshot: args.snapshot.clone(),
            base_seq: diff.base_seq,
            head_seq: diff.head_seq,
            sql: out,
            statements,
        })?;
    } else {
        use std::io::Write as _;
        ctx.out.write_all(out.as_bytes()).map_err(CliError::from)?;
        ctx.out.flush().map_err(CliError::from)?;
    }
    Ok(Exit::OK)
}

pub(super) fn split_qualified2(name: &str) -> Option<(&str, &str)> {
    let dot = name.find('.')?;
    let rest = &name[dot + 1..];
    if rest.contains('.') {
        return None;
    }
    Some((&name[..dot], rest))
}

pub(super) fn split_qualified3(name: &str) -> Option<(&str, &str, &str)> {
    let mut parts = name.splitn(3, '.');
    let a = parts.next()?;
    let b = parts.next()?;
    let c = parts.next()?;
    Some((a, b, c))
}

pub(super) fn format_qname2(schema: &str, name: &str) -> CliResult<String> {
    Ok(format!("{}.{}", quote_ident(schema)?, quote_ident(name)?))
}

pub(super) fn format_qname_any(name: &str) -> CliResult<String> {
    if let Some((s, n)) = split_qualified2(name) {
        format_qname2(s, n)
    } else {
        quote_ident(name)
    }
}

fn lookup_rel_oid(s: &mut Session, schema: &str, rel: &str) -> CliResult<Option<u32>> {
    let qs = quote_literal(schema)?;
    let qr = quote_literal(rel)?;
    let rows = text_rows(
        s,
        &format!(
            "SELECT c.oid FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace \
             WHERE n.nspname={qs} AND c.relname={qr} LIMIT 1"
        ),
    )?;
    let Some(first) = rows.first() else { return Ok(None) };
    let oid = required(first, 0)?
        .parse::<u32>()
        .map_err(|_| CliError::internal("invalid relation oid"))?;
    Ok(Some(oid))
}

pub(super) fn emit_create_table_ddl(s: &mut Session, schema: &str, table: &str, out: &mut Vec<String>) -> CliResult<()> {
    let qname = format_qname2(schema, table)?;
    let Some(oid) = lookup_rel_oid(s, schema, table)? else {
        out.push(format!("-- could not introspect table {qname}"));
        return Ok(());
    };
    let cols = text_rows(
        s,
        &format!(
            "SELECT a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull, \
             pg_get_expr(d.adbin, d.adrelid), a.attidentity, a.attgenerated \
             FROM pg_attribute a \
             LEFT JOIN pg_attrdef d ON d.adrelid=a.attrelid AND d.adnum=a.attnum \
             WHERE a.attrelid={oid} AND a.attnum>0 AND NOT a.attisdropped \
             ORDER BY a.attnum"
        ),
    )?;
    let mut lines = Vec::new();
    for c in &cols {
        let cname = quote_ident(required(c, 0)?)?;
        let ctype = required(c, 1)?;
        let not_null = required(c, 2)? == "t";
        let default = c.get(3).and_then(Option::as_deref);
        let identity = c.get(4).and_then(Option::as_deref).unwrap_or("");
        let generated = c.get(5).and_then(Option::as_deref).unwrap_or("");
        let mut def = format!("    {cname} {ctype}");
        if identity == "a" {
            def.push_str(" GENERATED ALWAYS AS IDENTITY");
        } else if identity == "d" {
            def.push_str(" GENERATED BY DEFAULT AS IDENTITY");
        } else if generated == "s" {
            if let Some(expr) = default {
                def.push_str(&format!(" GENERATED ALWAYS AS ({expr}) STORED"));
            }
        } else if generated == "v" {
            if let Some(expr) = default {
                def.push_str(&format!(" GENERATED ALWAYS AS ({expr}) VIRTUAL"));
            }
        } else if let Some(expr) = default {
            def.push_str(&format!(" DEFAULT {expr}"));
        }
        if not_null && identity.is_empty() {
            def.push_str(" NOT NULL");
        }
        lines.push(def);
    }

    let cons = text_rows(
        s,
        &format!(
            "SELECT conname, pg_get_constraintdef(oid), contype FROM pg_constraint \
             WHERE conrelid={oid} AND contype IN ('p','u','c','f','x') ORDER BY oid"
        ),
    )?;
    let mut post_fks = Vec::new();
    for c in &cons {
        let conname = quote_ident(required(c, 0)?)?;
        let condef = required(c, 1)?;
        let contype = required(c, 2)?;
        if contype == "f" {
            post_fks.push(format!("ALTER TABLE {qname} ADD CONSTRAINT {conname} {condef};"));
        } else {
            lines.push(format!("    CONSTRAINT {conname} {condef}"));
        }
    }

    if lines.is_empty() {
        out.push(format!("CREATE TABLE {qname} ();"));
    } else {
        out.push(format!("CREATE TABLE {qname} (\n{}\n);", lines.join(",\n")));
    }
    out.extend(post_fks);

    // Emit non-constraint indexes on the newly added table.
    let idxs = text_rows(
        s,
        &format!(
            "SELECT pg_get_indexdef(i.indexrelid) FROM pg_index i \
             LEFT JOIN pg_constraint c ON c.conindid=i.indexrelid AND c.contype IN ('p','u','x') \
             WHERE i.indrelid={oid} AND c.oid IS NULL ORDER BY i.indexrelid"
        ),
    )?;
    for idx in idxs {
        out.push(format!("{};", required(&idx, 0)?));
    }
    Ok(())
}

pub(super) fn emit_add_column_ddl(s: &mut Session, schema: &str, table: &str, col: &str) -> CliResult<String> {
    let qtable = format_qname2(schema, table)?;
    let qcol = quote_ident(col)?;
    let Some(oid) = lookup_rel_oid(s, schema, table)? else {
        return Ok(format!("-- could not introspect column {qtable}.{qcol}"));
    };
    let qc = quote_literal(col)?;
    let rows = text_rows(
        s,
        &format!(
            "SELECT format_type(a.atttypid, a.atttypmod), a.attnotnull, pg_get_expr(d.adbin, d.adrelid) \
             FROM pg_attribute a \
             LEFT JOIN pg_attrdef d ON d.adrelid=a.attrelid AND d.adnum=a.attnum \
             WHERE a.attrelid={oid} AND a.attname={qc} AND NOT a.attisdropped LIMIT 1"
        ),
    )?;
    let Some(r) = rows.first() else {
        return Ok(format!("-- could not introspect column {qtable}.{qcol}"));
    };
    let ty = required(r, 0)?;
    let not_null = required(r, 1)? == "t";
    let default = r.get(2).and_then(Option::as_deref);
    let mut stmt = format!("ALTER TABLE {qtable} ADD COLUMN {qcol} {ty}");
    if let Some(expr) = default {
        stmt.push_str(&format!(" DEFAULT {expr}"));
    }
    if not_null {
        stmt.push_str(" NOT NULL");
    }
    stmt.push(';');
    Ok(stmt)
}

pub(super) fn parse_arrow_new<'a>(detail: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = detail.strip_prefix(prefix)?;
    let (_, new_val) = rest.split_once(" -> ")?;
    Some(new_val)
}

pub(super) fn emit_column_modified_ddl(qtable: &str, qcol: &str, details: &[String], out: &mut Vec<String>) {
    for d in details {
        if let Some(new_ty) = parse_arrow_new(d, "type ") {
            out.push(format!("ALTER TABLE {qtable} ALTER COLUMN {qcol} TYPE {new_ty};"));
        } else if d == "NOT NULL added" {
            out.push(format!("ALTER TABLE {qtable} ALTER COLUMN {qcol} SET NOT NULL;"));
        } else if d == "NOT NULL removed" {
            out.push(format!("ALTER TABLE {qtable} ALTER COLUMN {qcol} DROP NOT NULL;"));
        } else if let Some(new_def) = parse_arrow_new(d, "default ") {
            if new_def == "(none)" {
                out.push(format!("ALTER TABLE {qtable} ALTER COLUMN {qcol} DROP DEFAULT;"));
            } else {
                out.push(format!("ALTER TABLE {qtable} ALTER COLUMN {qcol} SET DEFAULT {new_def};"));
            }
        } else if let Some(new_cmt) = parse_arrow_new(d, "comment ") {
            if new_cmt == "(none)" {
                out.push(format!("COMMENT ON COLUMN {qtable}.{qcol} IS NULL;"));
            } else {
                out.push(format!("COMMENT ON COLUMN {qtable}.{qcol} IS {new_cmt};"));
            }
        } else {
            out.push(format!("-- column {qtable}.{qcol}: {d}"));
        }
    }
}

pub(super) fn emit_sequence_create_ddl(s: &mut Session, schema: &str, name: &str) -> CliResult<String> {
    let qname = format_qname2(schema, name)?;
    let Some(oid) = lookup_rel_oid(s, schema, name)? else {
        return Ok(format!("CREATE SEQUENCE {qname};"));
    };
    let rows = text_rows(
        s,
        &format!(
            "SELECT format_type(seqtypid, NULL), seqstart, seqincrement, seqmin, seqmax, seqcache, seqcycle \
             FROM pg_sequence WHERE seqrelid={oid}"
        ),
    )?;
    let Some(r) = rows.first() else {
        return Ok(format!("CREATE SEQUENCE {qname};"));
    };
    let mut ddl = format!(
        "CREATE SEQUENCE {qname} AS {} START WITH {} INCREMENT BY {} MINVALUE {} MAXVALUE {} CACHE {}",
        required(r, 0)?,
        required(r, 1)?,
        required(r, 2)?,
        required(r, 3)?,
        required(r, 4)?,
        required(r, 5)?
    );
    if required(r, 6)? == "t" {
        ddl.push_str(" CYCLE");
    }
    ddl.push(';');
    Ok(ddl)
}

pub(super) fn emit_index_ddl(
    s: &mut Session,
    schema: &str,
    name: &str,
    skip_constraint_backed: bool,
) -> CliResult<Option<String>> {
    let Some(oid) = lookup_rel_oid(s, schema, name)? else {
        return Ok(Some(format!("-- could not introspect index {}", format_qname2(schema, name)?)));
    };
    if skip_constraint_backed {
        let backed = text_rows(
            s,
            &format!("SELECT 1 FROM pg_constraint WHERE conindid={oid} AND contype IN ('p','u','x') LIMIT 1"),
        )?;
        if !backed.is_empty() {
            return Ok(None);
        }
    }
    let rows = text_rows(s, &format!("SELECT pg_get_indexdef({oid})"))?;
    let Some(r) = rows.first() else { return Ok(None) };
    Ok(Some(format!("{};", required(r, 0)?)))
}

pub(super) fn emit_constraint_add_ddl(s: &mut Session, schema: &str, table: &str, conname: &str) -> CliResult<String> {
    let qtable = format_qname2(schema, table)?;
    let qcon = quote_ident(conname)?;
    let Some(oid) = lookup_rel_oid(s, schema, table)? else {
        return Ok(format!("-- could not introspect constraint {qtable}.{qcon}"));
    };
    let qcl = quote_literal(conname)?;
    let rows = text_rows(
        s,
        &format!(
            "SELECT pg_get_constraintdef(oid) FROM pg_constraint \
             WHERE conrelid={oid} AND conname={qcl} LIMIT 1"
        ),
    )?;
    let Some(r) = rows.first() else {
        return Ok(format!("-- could not introspect constraint {qtable}.{qcon}"));
    };
    Ok(format!("ALTER TABLE {qtable} ADD CONSTRAINT {qcon} {};", required(r, 0)?))
}

pub(super) fn emit_view_ddl(s: &mut Session, schema: &str, name: &str, is_mat: bool, replace: bool) -> CliResult<String> {
    let qname = format_qname2(schema, name)?;
    let Some(oid) = lookup_rel_oid(s, schema, name)? else {
        return Ok(format!("-- could not introspect view {qname}"));
    };
    let rows = text_rows(s, &format!("SELECT pg_catalog.pg_get_viewdef({oid}::pg_catalog.oid)"))?;
    let Some(r) = rows.first() else {
        return Ok(format!("-- could not introspect view {qname}"));
    };
    let def = required(r, 0)?;
    let def = def.strip_suffix(';').unwrap_or(def);
    if is_mat {
        Ok(format!("CREATE MATERIALIZED VIEW {qname} AS\n{def};"))
    } else if replace {
        Ok(format!("CREATE OR REPLACE VIEW {qname} AS\n{def};"))
    } else {
        Ok(format!("CREATE VIEW {qname} AS\n{def};"))
    }
}

pub(super) fn emit_type_create_ddl(s: &mut Session, schema: &str, name: &str) -> CliResult<String> {
    let qname = format_qname2(schema, name)?;
    let qs = quote_literal(schema)?;
    let qn = quote_literal(name)?;
    let rows = text_rows(
        s,
        &format!(
            "SELECT t.oid, t.typtype, format_type(t.typbasetype, t.typtypmod), t.typdefault, t.typnotnull, t.typrelid \
             FROM pg_type t JOIN pg_namespace n ON n.oid=t.typnamespace \
             WHERE n.nspname={qs} AND t.typname={qn} LIMIT 1"
        ),
    )?;
    let Some(r) = rows.first() else {
        return Ok(format!("-- could not introspect type {qname}"));
    };
    let oid = required(r, 0)?;
    let typtype = required(r, 1)?;
    match typtype {
        "e" => {
            let labels = text_rows(s, &format!("SELECT enumlabel FROM pg_enum WHERE enumtypid={oid} ORDER BY enumsortorder"))?;
            let vals = labels
                .iter()
                .map(|l| quote_literal(required(l, 0)?))
                .collect::<CliResult<Vec<_>>>()?;
            Ok(format!("CREATE TYPE {qname} AS ENUM ({});", vals.join(", ")))
        }
        "d" => {
            let base = required(r, 2)?;
            let mut ddl = format!("CREATE DOMAIN {qname} AS {base}");
            if let Some(def) = r.get(3).and_then(Option::as_deref) {
                ddl.push_str(&format!(" DEFAULT {def}"));
            }
            if required(r, 4)? == "t" {
                ddl.push_str(" NOT NULL");
            }
            let checks = text_rows(
                s,
                &format!("SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint WHERE contypid={oid} ORDER BY oid"),
            )?;
            for c in checks {
                let cn = quote_ident(required(&c, 0)?)?;
                ddl.push_str(&format!(" CONSTRAINT {cn} {}", required(&c, 1)?));
            }
            ddl.push(';');
            Ok(ddl)
        }
        "c" => {
            let relid = required(r, 5)?;
            let attrs = text_rows(
                s,
                &format!(
                    "SELECT attname, format_type(atttypid, atttypmod) FROM pg_attribute \
                     WHERE attrelid={relid} AND attnum>0 AND NOT attisdropped ORDER BY attnum"
                ),
            )?;
            let fields = attrs
                .iter()
                .map(|a| Ok(format!("{} {}", quote_ident(required(a, 0)?)?, required(a, 1)?)))
                .collect::<CliResult<Vec<_>>>()?;
            Ok(format!("CREATE TYPE {qname} AS ({});", fields.join(", ")))
        }
        _ => Ok(format!("-- unsupported type kind '{typtype}' for {qname}")),
    }
}

pub(super) fn emit_function_ddl(s: &mut Session, change: &SchemaChange) -> CliResult<String> {
    let oid = change.address.oid;
    let rows = text_rows(s, &format!("SELECT pg_get_functiondef({oid}::oid)"))?;
    if let Some(r) = rows.first() {
        let def = required(r, 0)?;
        let trimmed = def.trim_end();
        if trimmed.ends_with(';') {
            Ok(trimmed.to_string())
        } else {
            Ok(format!("{trimmed};"))
        }
    } else {
        Ok(format!("-- could not introspect {} {}", change.object_type, change.name))
    }
}
