//! Schema catalog introspection, structural diffing, and hazard classification for `schema apply`.
use std::collections::{BTreeMap, BTreeSet};

use pgarbor::{Database, Session, SessionOptions};

use super::SchemaChangeItem;
use crate::cmd::dump::{quote_ident, quote_literal, required, text_rows};
use crate::cmd::migrate::{analyze_migration_hazards, MigrationHazard};
use crate::ctx::{CliError, CliResult};

const SYS_SCHEMAS: &str = "('pg_catalog', 'information_schema', 'pg_toast')";

// ----------------------------------------------------------------------------- schema model & introspection

#[derive(Default)]
pub(super) struct SchemaModel {
    schemas: BTreeSet<String>,
    types: BTreeMap<(String, String), TypeModel>,
    sequences: BTreeMap<(String, String), SequenceModel>,
    pub(super) tables: BTreeMap<(String, String), TableModel>,
    views: BTreeMap<(String, String), ViewModel>,
    pub(super) functions: BTreeMap<String, FunctionModel>,
}
#[derive(Clone, PartialEq, Eq)]
struct TypeModel { kind: String, create_sql: String }
#[derive(Clone, PartialEq, Eq)]
struct SequenceModel { data_type: String, start: String, increment: String, min: String, max: String, cache: String, cycle: bool }
#[derive(Clone, Default)]
pub(super) struct TableModel {
    pub(super) columns: BTreeMap<String, ColumnModel>,
    column_order: Vec<String>,
    constraints: BTreeMap<String, ConstraintModel>,
    indexes: BTreeMap<String, IndexModel>,
}
#[derive(Clone, PartialEq, Eq)]
pub(super) struct ColumnModel { type_sql: String, not_null: bool, default_expr: Option<String>, identity: String, generated: String }
#[derive(Clone, PartialEq, Eq)]
struct ConstraintModel { contype: String, def_sql: String }
#[derive(Clone, PartialEq, Eq)]
struct IndexModel { schema: String, name: String, def_sql: String }
#[derive(Clone, PartialEq, Eq)]
struct ViewModel { is_mat: bool, def_sql: String }
#[derive(Clone, PartialEq, Eq)]
pub(super) struct FunctionModel { pub(super) is_proc: bool, pub(super) drop_sig: String, pub(super) def_sql: String }

pub(super) fn introspect_schema(db: &Database, branch: &str) -> CliResult<SchemaModel> {
    let mut s = db.session(branch, SessionOptions { application_name: "pgarbor schema introspect".into(), ..SessionOptions::default() }).map_err(CliError::from)?;
    let res = introspect_on_session(&mut s);
    s.close();
    res
}

fn introspect_on_session(s: &mut Session) -> CliResult<SchemaModel> {
    let mut model = SchemaModel::default();
    let ns_filter = format!("n.nspname NOT IN {SYS_SCHEMAS} AND n.nspname NOT LIKE 'pg_temp_%' AND n.nspname NOT LIKE 'pg_toast_temp_%'");

    for r in text_rows(s, &format!("SELECT n.nspname FROM pg_namespace n WHERE {ns_filter} ORDER BY 1"))? {
        model.schemas.insert(required(&r, 0)?.to_string());
    }
    let type_sql = format!(
        "SELECT n.nspname, t.typname, t.oid, t.typtype, format_type(t.typbasetype, t.typtypmod), t.typdefault, t.typnotnull, t.typrelid \
         FROM pg_type t JOIN pg_namespace n ON n.oid=t.typnamespace LEFT JOIN pg_class c ON c.oid=t.typrelid \
         WHERE {ns_filter} AND t.typtype IN ('e','d','c') AND (t.typtype <> 'c' OR c.relkind='c') ORDER BY 1, 2"
    );
    for r in text_rows(s, &type_sql)? {
        let (sc, nm, oid, kind) = (required(&r, 0)?.to_string(), required(&r, 1)?.to_string(), required(&r, 2)?, required(&r, 3)?.to_string());
        let qn = format_qname(&sc, &nm)?;
        let create_sql = match kind.as_str() {
            "e" => {
                let labels = text_rows(s, &format!("SELECT enumlabel FROM pg_enum WHERE enumtypid={oid} ORDER BY enumsortorder"))?;
                let vals = labels.iter().map(|l| quote_literal(required(l, 0)?)).collect::<CliResult<Vec<_>>>()?;
                format!("CREATE TYPE {qn} AS ENUM ({});", vals.join(", "))
            }
            "d" => {
                let mut ddl = format!("CREATE DOMAIN {qn} AS {}", required(&r, 4)?);
                if let Some(def) = r.get(5).and_then(Option::as_deref) { ddl.push_str(&format!(" DEFAULT {def}")); }
                if required(&r, 6)? == "t" { ddl.push_str(" NOT NULL"); }
                for c in text_rows(s, &format!("SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint WHERE contypid={oid} ORDER BY oid"))? {
                    ddl.push_str(&format!(" CONSTRAINT {} {}", quote_ident(required(&c, 0)?)?, required(&c, 1)?));
                }
                ddl.push(';');
                ddl
            }
            _ => {
                let relid = required(&r, 7)?;
                let attrs = text_rows(s, &format!("SELECT attname, format_type(atttypid, atttypmod) FROM pg_attribute WHERE attrelid={relid} AND attnum>0 AND NOT attisdropped ORDER BY attnum"))?;
                let fields = attrs.iter().map(|a| Ok(format!("{} {}", quote_ident(required(a, 0)?)?, required(a, 1)?))).collect::<CliResult<Vec<_>>>()?;
                format!("CREATE TYPE {qn} AS ({});", fields.join(", "))
            }
        };
        model.types.insert((sc, nm), TypeModel { kind, create_sql });
    }

    let seq_sql = format!(
        "SELECT n.nspname, c.relname, format_type(q.seqtypid, NULL), q.seqstart, q.seqincrement, q.seqmin, q.seqmax, q.seqcache, q.seqcycle \
         FROM pg_sequence q JOIN pg_class c ON c.oid=q.seqrelid JOIN pg_namespace n ON n.oid=c.relnamespace \
         WHERE {ns_filter} AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid=1259 AND d.objid=c.oid AND d.deptype IN ('a','i')) ORDER BY 1, 2"
    );
    for r in text_rows(s, &seq_sql)? {
        model.sequences.insert(
            (required(&r, 0)?.to_string(), required(&r, 1)?.to_string()),
            SequenceModel {
                data_type: required(&r, 2)?.to_string(), start: required(&r, 3)?.to_string(),
                increment: required(&r, 4)?.to_string(), min: required(&r, 5)?.to_string(),
                max: required(&r, 6)?.to_string(), cache: required(&r, 7)?.to_string(), cycle: required(&r, 8)? == "t",
            },
        );
    }

    for r in text_rows(s, &format!("SELECT c.oid, n.nspname, c.relname FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE {ns_filter} AND c.relkind IN ('r','p') ORDER BY 2, 3"))? {
        let (oid, sc, nm) = (required(&r, 0)?, required(&r, 1)?.to_string(), required(&r, 2)?.to_string());
        let mut table = TableModel::default();
        let col_q = format!(
            "SELECT a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull, pg_get_expr(d.adbin, d.adrelid), a.attidentity, a.attgenerated \
             FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid=a.attrelid AND d.adnum=a.attnum \
             WHERE a.attrelid={oid} AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum"
        );
        for c in text_rows(s, &col_q)? {
            let cname = required(&c, 0)?.to_string();
            table.column_order.push(cname.clone());
            table.columns.insert(cname, ColumnModel {
                type_sql: required(&c, 1)?.to_string(),
                not_null: required(&c, 2)? == "t",
                default_expr: c.get(3).and_then(Option::as_deref).map(str::to_string),
                identity: c.get(4).and_then(Option::as_deref).unwrap_or("").to_string(),
                generated: c.get(5).and_then(Option::as_deref).unwrap_or("").to_string(),
            });
        }
        for k in text_rows(s, &format!("SELECT conname, contype, pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid={oid} AND contype IN ('p','u','c','f','x') ORDER BY conname"))? {
            table.constraints.insert(required(&k, 0)?.to_string(), ConstraintModel { contype: required(&k, 1)?.to_string(), def_sql: required(&k, 2)?.to_string() });
        }
        let ix_q = format!(
            "SELECT n.nspname, ic.relname, pg_get_indexdef(i.indexrelid) FROM pg_index i \
             JOIN pg_class ic ON ic.oid=i.indexrelid JOIN pg_namespace n ON n.oid=ic.relnamespace \
             LEFT JOIN pg_constraint c ON c.conindid=i.indexrelid AND c.contype IN ('p','u','x') \
             WHERE i.indrelid={oid} AND c.oid IS NULL ORDER BY 1, 2"
        );
        for ix in text_rows(s, &ix_q)? {
            let iname = required(&ix, 1)?.to_string();
            table.indexes.insert(iname.clone(), IndexModel { schema: required(&ix, 0)?.to_string(), name: iname, def_sql: required(&ix, 2)?.to_string() });
        }
        model.tables.insert((sc, nm), table);
    }

    for r in text_rows(s, &format!("SELECT c.oid, n.nspname, c.relname, c.relkind FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE {ns_filter} AND c.relkind IN ('v','m') ORDER BY 2, 3"))? {
        let oid = required(&r, 0)?;
        let def_rows = text_rows(s, &format!("SELECT pg_catalog.pg_get_viewdef({oid}::pg_catalog.oid)"))?;
        let def_sql = def_rows.first().and_then(|d| d.first()).and_then(Option::as_deref).unwrap_or("").trim_end_matches(';').to_string();
        model.views.insert((required(&r, 1)?.to_string(), required(&r, 2)?.to_string()), ViewModel { is_mat: required(&r, 3)? == "m", def_sql });
    }

    let fn_q = format!(
        "SELECT p.oid, n.nspname, p.proname, p.prokind, pg_get_function_identity_arguments(p.oid) \
         FROM pg_proc p JOIN pg_namespace n ON n.oid=p.pronamespace WHERE {ns_filter} AND p.prokind IN ('f','p') ORDER BY 2, 3, 5"
    );
    for r in text_rows(s, &fn_q)? {
        let (oid, sc, nm, id_args) = (required(&r, 0)?, required(&r, 1)?, required(&r, 2)?, required(&r, 4)?);
        let key = format!("{sc}.{nm}({id_args})");
        let drop_sig = format!("{}({id_args})", format_qname(sc, nm)?);
        let raw = text_rows(s, &format!("SELECT pg_get_functiondef({oid}::oid)"))?
            .first().and_then(|d| d.first()).and_then(Option::as_deref).unwrap_or("").trim_end().to_string();
        let def_sql = if raw.ends_with(';') { raw } else { format!("{raw};") };
        model.functions.insert(key, FunctionModel { is_proc: required(&r, 3)? == "p", drop_sig, def_sql });
    }
    Ok(model)
}

// ----------------------------------------------------------------------------- diff & hazard classification

pub(super) struct SchemaPlan {
    pub(super) changes: Vec<SchemaChangeItem>,
    pub(super) statements: Vec<String>,
    pub(super) destructive_statements: Vec<String>,
    pub(super) hazards: Vec<MigrationHazard>,
    pub(super) destructive: bool,
}

fn format_qname(schema: &str, name: &str) -> CliResult<String> { Ok(format!("{}.{}", quote_ident(schema)?, quote_ident(name)?)) }
fn push_ch(out: &mut Vec<SchemaChangeItem>, kind: &'static str, object_type: &'static str, name: String, details: Vec<String>, destructive: bool) {
    out.push(SchemaChangeItem { kind, object_type, name, details, destructive });
}

fn format_col_def(name: &str, col: &ColumnModel) -> CliResult<String> {
    let mut def = format!("{} {}", quote_ident(name)?, col.type_sql);
    match col.identity.as_str() {
        "a" => def.push_str(" GENERATED ALWAYS AS IDENTITY"),
        "d" => def.push_str(" GENERATED BY DEFAULT AS IDENTITY"),
        _ => match (col.generated.as_str(), col.default_expr.as_deref()) {
            ("s", Some(e)) => def.push_str(&format!(" GENERATED ALWAYS AS ({e}) STORED")),
            ("v", Some(e)) => def.push_str(&format!(" GENERATED ALWAYS AS ({e}) VIRTUAL")),
            (_, Some(e)) => def.push_str(&format!(" DEFAULT {e}")),
            _ => {}
        },
    }
    if col.not_null && col.identity.is_empty() { def.push_str(" NOT NULL"); }
    Ok(def)
}

pub(super) fn is_destructive_stmt(stmt: &str) -> bool {
    let u = stmt.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_uppercase();
    if ["DROP TABLE ", "DROP MATERIALIZED VIEW ", "DROP SEQUENCE ", "DROP TYPE ", "DROP DOMAIN ", "DROP SCHEMA ", "TRUNCATE "].iter().any(|p| u.starts_with(p))
        || (u.starts_with("ALTER TABLE ") && u.contains(" DROP COLUMN "))
    { return true; }
    analyze_migration_hazards(stmt).iter().any(|h| matches!(h.rule, "drop_table" | "drop_column" | "drop_schema_cascade" | "truncate"))
}

pub(super) fn diff_models(cur: &SchemaModel, des: &SchemaModel) -> CliResult<SchemaPlan> {
    let (mut changes, mut stmts) = (Vec::new(), Vec::new());
    let (mut drop_views, mut add_views, mut drop_cons, mut drop_idxs) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut drop_cols, mut add_cols, mut alter_cols, mut add_cons) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut post_fks, mut post_idxs, mut drop_tables, mut drop_seqs) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut drop_types, mut drop_schemas) = (Vec::new(), Vec::new());

    // 1. Schemas
    for sc in des.schemas.difference(&cur.schemas) {
        stmts.push(format!("CREATE SCHEMA {};", quote_ident(sc)?));
        push_ch(&mut changes, "added", "schema", sc.clone(), vec![], false);
    }
    for sc in cur.schemas.difference(&des.schemas).filter(|s| s.as_str() != "public") {
        drop_schemas.push(format!("DROP SCHEMA {};", quote_ident(sc)?));
        push_ch(&mut changes, "removed", "schema", sc.clone(), vec![], true);
    }

    // 2. Types & domains
    for (k, dt) in &des.types {
        let (qn, ot) = (format_qname(&k.0, &k.1)?, if dt.kind == "d" { "domain" } else { "type" });
        match cur.types.get(k) {
            None => { stmts.push(dt.create_sql.clone()); push_ch(&mut changes, "added", ot, format!("{}.{}", k.0, k.1), vec![], false); }
            Some(ct) if ct != dt => {
                drop_types.push(format!("DROP {} {qn};", if ct.kind == "d" { "DOMAIN" } else { "TYPE" }));
                stmts.push(dt.create_sql.clone());
                push_ch(&mut changes, "modified", ot, format!("{}.{}", k.0, k.1), vec!["definition changed".into()], true);
            }
            _ => {}
        }
    }
    for (k, ct) in &cur.types {
        if !des.types.contains_key(k) {
            let (kw, ot) = if ct.kind == "d" { ("DOMAIN", "domain") } else { ("TYPE", "type") };
            drop_types.push(format!("DROP {kw} {};", format_qname(&k.0, &k.1)?));
            push_ch(&mut changes, "removed", ot, format!("{}.{}", k.0, k.1), vec![], true);
        }
    }

    // 3. Sequences
    for (k, ds) in &des.sequences {
        let qn = format_qname(&k.0, &k.1)?;
        let cyc = if ds.cycle { " CYCLE" } else { "" };
        match cur.sequences.get(k) {
            None => {
                stmts.push(format!("CREATE SEQUENCE {qn} AS {} START WITH {} INCREMENT BY {} MINVALUE {} MAXVALUE {} CACHE {}{cyc};", ds.data_type, ds.start, ds.increment, ds.min, ds.max, ds.cache));
                push_ch(&mut changes, "added", "sequence", format!("{}.{}", k.0, k.1), vec![], false);
            }
            Some(cs) if cs != ds => {
                let c = if ds.cycle { "CYCLE" } else { "NO CYCLE" };
                stmts.push(format!("ALTER SEQUENCE {qn} START WITH {} INCREMENT BY {} MINVALUE {} MAXVALUE {} CACHE {} {c};", ds.start, ds.increment, ds.min, ds.max, ds.cache));
                push_ch(&mut changes, "modified", "sequence", format!("{}.{}", k.0, k.1), vec!["parameters changed".into()], false);
            }
            _ => {}
        }
    }
    for k in cur.sequences.keys().filter(|k| !des.sequences.contains_key(*k)) {
        drop_seqs.push(format!("DROP SEQUENCE {};", format_qname(&k.0, &k.1)?));
        push_ch(&mut changes, "removed", "sequence", format!("{}.{}", k.0, k.1), vec![], true);
    }

    // 4. New tables & diffs of existing tables
    for (k, dt) in &des.tables {
        let (qn, tname) = (format_qname(&k.0, &k.1)?, format!("{}.{}", k.0, k.1));
        let Some(ct) = cur.tables.get(k) else {
            let mut lines = Vec::new();
            for cname in &dt.column_order {
                if let Some(col) = dt.columns.get(cname) { lines.push(format!("    {}", format_col_def(cname, col)?)); }
            }
            for (cname, con) in &dt.constraints {
                if con.contype == "f" { post_fks.push(format!("ALTER TABLE {qn} ADD CONSTRAINT {} {};", quote_ident(cname)?, con.def_sql)); }
                else { lines.push(format!("    CONSTRAINT {} {}", quote_ident(cname)?, con.def_sql)); }
            }
            stmts.push(if lines.is_empty() { format!("CREATE TABLE {qn} ();") } else { format!("CREATE TABLE {qn} (\n{}\n);", lines.join(",\n")) });
            for ix in dt.indexes.values() { post_idxs.push(format!("{};", ix.def_sql.trim_end_matches(';'))); }
            push_ch(&mut changes, "added", "table", tname, vec![], false);
            continue;
        };
        for (cn, cc) in &ct.constraints {
            match dt.constraints.get(cn) {
                None => { drop_cons.push(format!("ALTER TABLE {qn} DROP CONSTRAINT {};", quote_ident(cn)?)); push_ch(&mut changes, "removed", "constraint", format!("{tname}.{cn}"), vec![], false); }
                Some(dc) if dc != cc => {
                    drop_cons.push(format!("ALTER TABLE {qn} DROP CONSTRAINT {};", quote_ident(cn)?));
                    let s = format!("ALTER TABLE {qn} ADD CONSTRAINT {} {};", quote_ident(cn)?, dc.def_sql);
                    if dc.contype == "f" { post_fks.push(s); } else { add_cons.push(s); }
                    push_ch(&mut changes, "modified", "constraint", format!("{tname}.{cn}"), vec![format!("{} -> {}", cc.def_sql, dc.def_sql)], false);
                }
                _ => {}
            }
        }
        for (cn, dc) in &dt.constraints {
            if !ct.constraints.contains_key(cn) {
                let s = format!("ALTER TABLE {qn} ADD CONSTRAINT {} {};", quote_ident(cn)?, dc.def_sql);
                if dc.contype == "f" { post_fks.push(s); } else { add_cons.push(s); }
                push_ch(&mut changes, "added", "constraint", format!("{tname}.{cn}"), vec![], false);
            }
        }
        for (iname, cix) in &ct.indexes {
            match dt.indexes.get(iname) {
                None => { drop_idxs.push(format!("DROP INDEX {};", format_qname(&cix.schema, &cix.name)?)); push_ch(&mut changes, "removed", "index", format!("{}.{}", cix.schema, cix.name), vec![], false); }
                Some(dix) if dix.def_sql != cix.def_sql => {
                    drop_idxs.push(format!("DROP INDEX {};", format_qname(&cix.schema, &cix.name)?));
                    post_idxs.push(format!("{};", dix.def_sql.trim_end_matches(';')));
                    push_ch(&mut changes, "modified", "index", format!("{}.{}", dix.schema, dix.name), vec!["definition changed".into()], false);
                }
                _ => {}
            }
        }
        for (iname, dix) in &dt.indexes {
            if !ct.indexes.contains_key(iname) { post_idxs.push(format!("{};", dix.def_sql.trim_end_matches(';'))); push_ch(&mut changes, "added", "index", format!("{}.{}", dix.schema, dix.name), vec![], false); }
        }
        for cname in ct.columns.keys().filter(|c| !dt.columns.contains_key(*c)) {
            drop_cols.push(format!("ALTER TABLE {qn} DROP COLUMN {};", quote_ident(cname)?));
            push_ch(&mut changes, "removed", "column", format!("{tname}.{cname}"), vec![], true);
        }
        for cname in &dt.column_order {
            let Some(dc) = dt.columns.get(cname) else { continue };
            let qcol = quote_ident(cname)?;
            match ct.columns.get(cname) {
                None => { add_cols.push(format!("ALTER TABLE {qn} ADD COLUMN {};", format_col_def(cname, dc)?)); push_ch(&mut changes, "added", "column", format!("{tname}.{cname}"), vec![], false); }
                Some(cc) if cc != dc => {
                    let mut details = Vec::new();
                    if cc.type_sql != dc.type_sql { alter_cols.push(format!("ALTER TABLE {qn} ALTER COLUMN {qcol} TYPE {};", dc.type_sql)); details.push(format!("type {} -> {}", cc.type_sql, dc.type_sql)); }
                    if cc.default_expr != dc.default_expr {
                        alter_cols.push(match &dc.default_expr { Some(e) => format!("ALTER TABLE {qn} ALTER COLUMN {qcol} SET DEFAULT {e};"), None => format!("ALTER TABLE {qn} ALTER COLUMN {qcol} DROP DEFAULT;") });
                        details.push("default changed".into());
                    }
                    if cc.not_null != dc.not_null {
                        alter_cols.push(format!("ALTER TABLE {qn} ALTER COLUMN {qcol} {} NOT NULL;", if dc.not_null { "SET" } else { "DROP" }));
                        details.push(if dc.not_null { "NOT NULL added".into() } else { "NOT NULL removed".into() });
                    }
                    push_ch(&mut changes, "modified", "column", format!("{tname}.{cname}"), details, false);
                }
                _ => {}
            }
        }
    }
    for k in cur.tables.keys().filter(|k| !des.tables.contains_key(*k)) {
        drop_tables.push(format!("DROP TABLE {};", format_qname(&k.0, &k.1)?));
        push_ch(&mut changes, "removed", "table", format!("{}.{}", k.0, k.1), vec![], true);
    }

    // 5. Views & functions
    for (k, dv) in &des.views {
        let (qn, ot, kw) = (format_qname(&k.0, &k.1)?, if dv.is_mat { "materialized view" } else { "view" }, if dv.is_mat { "MATERIALIZED VIEW" } else { "VIEW" });
        match cur.views.get(k) {
            None => { add_views.push(format!("CREATE {kw} {qn} AS {};", dv.def_sql)); push_ch(&mut changes, "added", ot, format!("{}.{}", k.0, k.1), vec![], false); }
            Some(cv) if cv != dv => {
                if dv.is_mat || cv.is_mat {
                    drop_views.push(format!("DROP {} {qn};", if cv.is_mat { "MATERIALIZED VIEW" } else { "VIEW" }));
                    add_views.push(format!("CREATE {kw} {qn} AS {};", dv.def_sql));
                } else {
                    add_views.push(format!("CREATE OR REPLACE VIEW {qn} AS {};", dv.def_sql));
                }
                push_ch(&mut changes, "modified", ot, format!("{}.{}", k.0, k.1), vec!["query changed".into()], false);
            }
            _ => {}
        }
    }
    for (k, cv) in &cur.views {
        if !des.views.contains_key(k) {
            let (kw, ot) = if cv.is_mat { ("MATERIALIZED VIEW", "materialized view") } else { ("VIEW", "view") };
            drop_views.push(format!("DROP {kw} {};", format_qname(&k.0, &k.1)?));
            push_ch(&mut changes, "removed", ot, format!("{}.{}", k.0, k.1), vec![], false);
        }
    }
    for (sig, df) in &des.functions {
        let ot = if df.is_proc { "procedure" } else { "function" };
        match cur.functions.get(sig) {
            None => { add_views.push(df.def_sql.clone()); push_ch(&mut changes, "added", ot, sig.clone(), vec![], false); }
            Some(cf) if cf != df => { add_views.push(df.def_sql.clone()); push_ch(&mut changes, "modified", ot, sig.clone(), vec!["definition changed".into()], false); }
            _ => {}
        }
    }
    for (sig, cf) in &cur.functions {
        if !des.functions.contains_key(sig) {
            let (kw, ot) = if cf.is_proc { ("PROCEDURE", "procedure") } else { ("FUNCTION", "function") };
            drop_views.push(format!("DROP {kw} {};", cf.drop_sig));
            push_ch(&mut changes, "removed", ot, sig.clone(), vec![], false);
        }
    }

    for part in [drop_views, drop_cons, drop_idxs, drop_cols, add_cols, alter_cols, add_cons, post_fks, post_idxs, add_views, drop_tables, drop_seqs, drop_types, drop_schemas] {
        stmts.extend(part);
    }

    let mut hazards = analyze_migration_hazards(&stmts.join("\n"));
    let mut destructive_statements = Vec::new();
    for stmt in &stmts {
        if is_destructive_stmt(stmt) {
            destructive_statements.push(stmt.clone());
            let u = stmt.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_uppercase();
            if u.starts_with("DROP TYPE ") || u.starts_with("DROP DOMAIN ") {
                hazards.push(MigrationHazard { severity: "high", rule: "drop_type", line: 0, message: "DROP TYPE/DOMAIN removes a type definition destructively".into(), statement: stmt.clone() });
            } else if u.starts_with("DROP SCHEMA ") && !u.contains("CASCADE") {
                hazards.push(MigrationHazard { severity: "high", rule: "drop_schema", line: 0, message: "DROP SCHEMA removes a schema destructively".into(), statement: stmt.clone() });
            }
        }
    }
    let destructive = !destructive_statements.is_empty();
    Ok(SchemaPlan { changes, statements: stmts, destructive_statements, hazards, destructive })
}
