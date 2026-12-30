//! Split from `is_routines.rs`.

use super::*;

// ------------------------------------------------------------------------------------------
// routines / parameters
// ------------------------------------------------------------------------------------------

pub(super) fn routines(ctx: &ScanContext) -> Result<Vec<Row>> {
    let sc = Scan::new(ctx)?;
    let rel = rel_of(relid::IS_ROUTINES)?;
    let mut rows = Vec::new();
    for p in all_procs(sc.snap) {
        let Some(nsp) = sc.nsp(p.namespace()) else { continue };
        let owner_ok = sc.owner_usage(p.owner())?;
        if !owner_ok && !sc.can_execute(p)? {
            continue;
        }
        let Some(lang) = lang_of(p.language()) else { continue };
        let kind = p.prokind();
        let is_proc = kind == b'p';
        // LEFT JOIN pg_type on prorettype, not for procedures.
        let ret_info = if is_proc { None } else { sc.type_info(p.ret()) };

        let mut b = RowBuilder::new(rel);
        b.set("specific_catalog", d::text(sc.db))
            .set("specific_schema", d::text(nsp))
            .set("specific_name", d::text(&name_concat_oid(p.name(), p.oid())))
            .set("routine_catalog", d::text(sc.db))
            .set("routine_schema", d::text(nsp))
            .set("routine_name", d::text(p.name()))
            .set("routine_type", d::opt_text(routine_type(kind)));
        if !is_proc {
            b.set("data_type", d::text(&sc.simple_data_type(p.ret(), ret_info.as_ref())?));
            if let Some(t) = &ret_info
                && let Some(tns) = sc.nsp(t.namespace) {
                    b.set("type_udt_catalog", d::text(sc.db))
                        .set("type_udt_schema", d::text(tns))
                        .set("type_udt_name", d::text(&t.name));
                }
            b.set("dtd_identifier", d::text("0"));
        }
        b.set("routine_body", d::text(if lang.name == "sql" { "SQL" } else { "EXTERNAL" }))
            .set("routine_definition", d::opt_text(if owner_ok { Some(p.src()) } else { None }))
            .set("external_name", d::opt_text(if lang.name == "c" { Some(p.src()) } else { None }))
            .set("external_language", d::text(&lang.name.to_ascii_uppercase()))
            .set("parameter_style", d::text("GENERAL"))
            .set("is_deterministic", d::text(yes_no(p.immutable())))
            .set("sql_data_access", d::text("MODIFIES"));
        if !is_proc {
            b.set("is_null_call", d::text(yes_no(p.strict())));
        }
        b.set("schema_level_routine", d::text("YES"))
            .set("max_dynamic_result_sets", d::int4(0))
            .set("security_type", d::text(if p.security_definer() { "DEFINER" } else { "INVOKER" }))
            .set("as_locator", d::text("NO"))
            .set("is_udt_dependent", d::text("NO"));
        rows.push(b.finish()?);
    }
    Ok(rows)
}

pub(super) fn parameters(ctx: &ScanContext) -> Result<Vec<Row>> {
    let sc = Scan::new(ctx)?;
    let rel = rel_of(relid::IS_PARAMETERS)?;
    let mut rows = Vec::new();
    for p in all_procs(sc.snap) {
        let Some(nsp) = sc.nsp(p.namespace()) else { continue };
        let owner_ok = sc.owner_usage(p.owner())?;
        if !owner_ok && !sc.can_execute(p)? {
            continue;
        }
        let pname = p.name();
        for (i, a) in p.args(sc.env).into_iter().enumerate() {
            // JOIN pg_type t / pg_namespace nt: parameters whose type is unknown are dropped.
            let Some(info) = sc.type_info(a.type_oid) else { continue };
            let Some(tns) = sc.nsp(info.namespace) else { continue };
            let n = i + 1;
            let mut b = RowBuilder::new(rel);
            b.set("specific_catalog", d::text(sc.db))
                .set("specific_schema", d::text(nsp))
                .set("specific_name", d::text(&name_concat_oid(pname, p.oid())))
                .set("ordinal_position", d::int4(n as i32))
                .set("parameter_mode", d::opt_text(parameter_mode(a.mode)))
                .set("is_result", d::text("NO"))
                .set("as_locator", d::text("NO"))
                .set("parameter_name", d::opt_text(a.name))
                .set("data_type", d::text(&sc.simple_data_type(a.type_oid, Some(&info))?))
                .set("udt_catalog", d::text(sc.db))
                .set("udt_schema", d::text(tns))
                .set("udt_name", d::text(&info.name))
                .set("dtd_identifier", d::text(&n.to_string()))
                .set("parameter_default", d::opt_text(if owner_ok { a.default.as_deref() } else { None }));
            rows.push(b.finish()?);
        }
    }
    Ok(rows)
}

// ------------------------------------------------------------------------------------------
// Usage views
// ------------------------------------------------------------------------------------------

const VIEW_TABLE_USAGE_COLS: &[&str] =
    &["view_catalog", "view_schema", "view_name", "table_catalog", "table_schema", "table_name"];
const VIEW_COLUMN_USAGE_COLS: &[&str] = &[
    "view_catalog",
    "view_schema",
    "view_name",
    "table_catalog",
    "table_schema",
    "table_name",
    "column_name",
];
const VIEW_ROUTINE_USAGE_COLS: &[&str] =
    &["table_catalog", "table_schema", "table_name", "specific_catalog", "specific_schema", "specific_name"];
const ROUTINE_COLUMN_USAGE_COLS: &[&str] = &[
    "specific_catalog",
    "specific_schema",
    "specific_name",
    "routine_catalog",
    "routine_schema",
    "routine_name",
    "table_catalog",
    "table_schema",
    "table_name",
    "column_name",
];
const ROUTINE_ROUTINE_USAGE_COLS: &[&str] =
    &["specific_catalog", "specific_schema", "specific_name", "routine_catalog", "routine_schema", "routine_name"];
const ROUTINE_TABLE_USAGE_COLS: &[&str] = &[
    "specific_catalog",
    "specific_schema",
    "specific_name",
    "routine_catalog",
    "routine_schema",
    "routine_name",
    "table_catalog",
    "table_schema",
    "table_name",
];
const ROUTINE_SEQUENCE_USAGE_COLS: &[&str] = &[
    "specific_catalog",
    "specific_schema",
    "specific_name",
    "routine_catalog",
    "routine_schema",
    "routine_name",
    "sequence_catalog",
    "sequence_schema",
    "sequence_name",
];
const CHECK_CONSTRAINT_ROUTINE_USAGE_COLS: &[&str] = &[
    "constraint_catalog",
    "constraint_schema",
    "constraint_name",
    "specific_catalog",
    "specific_schema",
    "specific_name",
];

/// `view_table_usage`: tables/views a view reads (other than itself), owner-visible.
pub(super) fn view_table_usage(ctx: &ScanContext) -> Result<Vec<Row>> {
    let sc = Scan::new(ctx)?;
    let mut t: Vec<Vec<String>> = Vec::new();
    for v in sc.snap.data().relations.values() {
        if v.kind != RelKind::View {
            continue;
        }
        let Some(view) = &v.view else { continue };
        let Some(vns) = sc.nsp(v.namespace) else { continue };
        for dep in &view.query.depends_on {
            if dep.class != ObjClass::Relation || dep.oid == v.oid {
                continue;
            }
            let Some(tab) = sc.snap.relation(dep.oid) else { continue };
            if !is_table_like(tab.kind) || !sc.owner_usage(tab.owner)? {
                continue;
            }
            let Some(tns) = sc.nsp(tab.namespace) else { continue };
            t.push(vec![
                sc.db.to_string(),
                vns.to_string(),
                v.name.clone(),
                sc.db.to_string(),
                tns.to_string(),
                tab.name.clone(),
            ]);
        }
    }
    text_rows(relid::IS_VIEW_TABLE_USAGE, VIEW_TABLE_USAGE_COLS, t)
}

/// `view_column_usage`: columns a view reads, owner-visible; dropped columns are skipped.
pub(super) fn view_column_usage(ctx: &ScanContext) -> Result<Vec<Row>> {
    let sc = Scan::new(ctx)?;
    let mut t: Vec<Vec<String>> = Vec::new();
    for v in sc.snap.data().relations.values() {
        if v.kind != RelKind::View {
            continue;
        }
        let Some(view) = &v.view else { continue };
        let Some(vns) = sc.nsp(v.namespace) else { continue };
        for dep in &view.query.depends_on {
            if dep.class != ObjClass::Relation || dep.oid == v.oid || dep.sub_id <= 0 {
                continue;
            }
            let Some(tab) = sc.snap.relation(dep.oid) else { continue };
            if !is_table_like(tab.kind) || !sc.owner_usage(tab.owner)? {
                continue;
            }
            let Some(col) = i16::try_from(dep.sub_id).ok().and_then(|n| tab.column(n)) else { continue };
            if col.dropped {
                continue;
            }
            let Some(tns) = sc.nsp(tab.namespace) else { continue };
            t.push(vec![
                sc.db.to_string(),
                vns.to_string(),
                v.name.clone(),
                sc.db.to_string(),
                tns.to_string(),
                tab.name.clone(),
                col.name.clone(),
            ]);
        }
    }
    text_rows(relid::IS_VIEW_COLUMN_USAGE, VIEW_COLUMN_USAGE_COLS, t)
}

/// `view_routine_usage`: routines a view calls, owner-visible.
pub(super) fn view_routine_usage(ctx: &ScanContext) -> Result<Vec<Row>> {
    let sc = Scan::new(ctx)?;
    let mut t: Vec<Vec<String>> = Vec::new();
    for v in sc.snap.data().relations.values() {
        if v.kind != RelKind::View {
            continue;
        }
        let Some(view) = &v.view else { continue };
        let Some(vns) = sc.nsp(v.namespace) else { continue };
        for dep in &view.query.depends_on {
            if dep.class != ObjClass::Proc {
                continue;
            }
            let Some(p) = resolve_proc(sc.snap, dep.oid) else { continue };
            if !sc.owner_usage(p.owner())? {
                continue;
            }
            let Some(pns) = sc.nsp(p.namespace()) else { continue };
            t.push(vec![
                sc.db.to_string(),
                vns.to_string(),
                v.name.clone(),
                sc.db.to_string(),
                pns.to_string(),
                name_concat_oid(p.name(), p.oid()),
            ]);
        }
    }
    text_rows(relid::IS_VIEW_ROUTINE_USAGE, VIEW_ROUTINE_USAGE_COLS, t)
}

/// `routine_table_usage`: tables a user routine depends on (any column or whole-table reference).
/// Per routine: the objects it depends on through NORMAL edges (PG `pg_depend` rows with classid
/// pg_proc and deptype 'n'): body references and parameter defaults. Built once per view.
fn routine_references(snap: &CatalogSnapshot) -> Result<std::collections::HashMap<Oid, Vec<crate::model::ObjectAddress>>> {
    let graph = crate::depend::DepGraph::build(snap)?;
    let mut map: std::collections::HashMap<Oid, Vec<crate::model::ObjectAddress>> = std::collections::HashMap::new();
    for e in graph.entries() {
        if e.dependent.class == ObjClass::Proc && e.deptype == crate::model::DepType::Normal {
            map.entry(e.dependent.oid).or_default().push(e.referenced);
        }
    }
    Ok(map)
}

pub(super) fn routine_table_usage(ctx: &ScanContext) -> Result<Vec<Row>> {
    let sc = Scan::new(ctx)?;
    let refs = routine_references(sc.snap)?;
    let mut t: Vec<Vec<String>> = Vec::new();
    for f in sc.snap.data().functions.values() {
        let Some(fns) = sc.nsp(f.namespace) else { continue };
        let spec = name_concat_oid(&f.name, f.oid);
        for dep in refs.get(&f.oid).into_iter().flatten() {
            if dep.class != ObjClass::Relation {
                continue;
            }
            let Some(tab) = sc.snap.relation(dep.oid) else { continue };
            if !is_table_like(tab.kind) || !sc.owner_usage(tab.owner)? {
                continue;
            }
            let Some(tns) = sc.nsp(tab.namespace) else { continue };
            t.push(vec![
                sc.db.to_string(),
                fns.to_string(),
                spec.clone(),
                sc.db.to_string(),
                fns.to_string(),
                f.name.clone(),
                sc.db.to_string(),
                tns.to_string(),
                tab.name.clone(),
            ]);
        }
    }
    text_rows(relid::IS_ROUTINE_TABLE_USAGE, ROUTINE_TABLE_USAGE_COLS, t)
}

/// `routine_column_usage`: columns a user routine depends on; dropped columns are skipped.
pub(super) fn routine_column_usage(ctx: &ScanContext) -> Result<Vec<Row>> {
    let sc = Scan::new(ctx)?;
    let refs = routine_references(sc.snap)?;
    let mut t: Vec<Vec<String>> = Vec::new();
    for f in sc.snap.data().functions.values() {
        let Some(fns) = sc.nsp(f.namespace) else { continue };
        let spec = name_concat_oid(&f.name, f.oid);
        for dep in refs.get(&f.oid).into_iter().flatten() {
            if dep.class != ObjClass::Relation || dep.sub_id <= 0 {
                continue;
            }
            let Some(tab) = sc.snap.relation(dep.oid) else { continue };
            if !is_table_like(tab.kind) || !sc.owner_usage(tab.owner)? {
                continue;
            }
            let Some(col) = i16::try_from(dep.sub_id).ok().and_then(|n| tab.column(n)) else { continue };
            if col.dropped {
                continue;
            }
            let Some(tns) = sc.nsp(tab.namespace) else { continue };
            t.push(vec![
                sc.db.to_string(),
                fns.to_string(),
                spec.clone(),
                sc.db.to_string(),
                fns.to_string(),
                f.name.clone(),
                sc.db.to_string(),
                tns.to_string(),
                tab.name.clone(),
                col.name.clone(),
            ]);
        }
    }
    text_rows(relid::IS_ROUTINE_COLUMN_USAGE, ROUTINE_COLUMN_USAGE_COLS, t)
}

/// `routine_sequence_usage`: sequences a user routine depends on, owner-visible.
pub(super) fn routine_sequence_usage(ctx: &ScanContext) -> Result<Vec<Row>> {
    let sc = Scan::new(ctx)?;
    let refs = routine_references(sc.snap)?;
    let mut t: Vec<Vec<String>> = Vec::new();
    for f in sc.snap.data().functions.values() {
        let Some(fns) = sc.nsp(f.namespace) else { continue };
        let spec = name_concat_oid(&f.name, f.oid);
        for dep in refs.get(&f.oid).into_iter().flatten() {
            if dep.class != ObjClass::Relation {
                continue;
            }
            let Some(seq) = sc.snap.sequence(dep.oid) else { continue };
            if !sc.owner_usage(seq.owner)? {
                continue;
            }
            let Some(sns) = sc.nsp(seq.namespace) else { continue };
            t.push(vec![
                sc.db.to_string(),
                fns.to_string(),
                spec.clone(),
                sc.db.to_string(),
                fns.to_string(),
                f.name.clone(),
                sc.db.to_string(),
                sns.to_string(),
                seq.name.clone(),
            ]);
        }
    }
    text_rows(relid::IS_ROUTINE_SEQUENCE_USAGE, ROUTINE_SEQUENCE_USAGE_COLS, t)
}

/// `routine_routine_usage`: routines a user function (prokind f/p) calls; the callee must be a
/// function or procedure (prokind f/p) owned by a visible role.
pub(super) fn routine_routine_usage(ctx: &ScanContext) -> Result<Vec<Row>> {
    let sc = Scan::new(ctx)?;
    let refs = routine_references(sc.snap)?;
    let mut t: Vec<Vec<String>> = Vec::new();
    for f in sc.snap.data().functions.values() {
        if !matches!(f.kind, FuncKind::Function | FuncKind::Procedure) {
            continue;
        }
        let Some(fns) = sc.nsp(f.namespace) else { continue };
        let spec = name_concat_oid(&f.name, f.oid);
        for dep in refs.get(&f.oid).into_iter().flatten() {
            if dep.class != ObjClass::Proc {
                continue;
            }
            let Some(p1) = resolve_proc(sc.snap, dep.oid) else { continue };
            if !matches!(p1.prokind(), b'f' | b'p') || !sc.owner_usage(p1.owner())? {
                continue;
            }
            let Some(p1ns) = sc.nsp(p1.namespace()) else { continue };
            t.push(vec![
                sc.db.to_string(),
                fns.to_string(),
                spec.clone(),
                sc.db.to_string(),
                p1ns.to_string(),
                name_concat_oid(p1.name(), p1.oid()),
            ]);
        }
    }
    text_rows(relid::IS_ROUTINE_ROUTINE_USAGE, ROUTINE_ROUTINE_USAGE_COLS, t)
}

/// `check_constraint_routine_usage`: routines called from CHECK constraints (table and domain
/// checks), owner-visible.
pub(super) fn check_constraint_routine_usage(ctx: &ScanContext) -> Result<Vec<Row>> {
    let sc = Scan::new(ctx)?;
    let mut t: Vec<Vec<String>> = Vec::new();
    for c in sc.snap.data().constraints.values() {
        if c.kind != ConstraintKind::Check {
            continue;
        }
        let Some(check) = &c.check else { continue };
        let Some(cns) = sc.nsp(c.namespace) else { continue };
        for dep in &check.depends_on {
            if dep.class != ObjClass::Proc {
                continue;
            }
            let Some(p) = resolve_proc(sc.snap, dep.oid) else { continue };
            if !sc.owner_usage(p.owner())? {
                continue;
            }
            let Some(pns) = sc.nsp(p.namespace()) else { continue };
            t.push(vec![
                sc.db.to_string(),
                cns.to_string(),
                c.name.clone(),
                sc.db.to_string(),
                pns.to_string(),
                name_concat_oid(p.name(), p.oid()),
            ]);
        }
    }
    text_rows(relid::IS_CHECK_CONSTRAINT_ROUTINE_USAGE, CHECK_CONSTRAINT_ROUTINE_USAGE_COLS, t)
}
