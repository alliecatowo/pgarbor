//! Usage, routine, UDT, and `data_type_privileges` row builders (split from `is_privileges.rs`).
use super::*;

// ------------------------------------------------------------------ usage_privileges

pub(super) fn usage_privileges_rows(env: &PrivEnv<'_>, enabled: Option<&HashSet<Oid>>) -> Result<Vec<Row>> {
    let mut rows = Vec::new();

    // collations: implicit USAGE for PUBLIC, granted by the owner; the view has no visibility filter
    for c in env.snap.all_collations() {
        if !(c.encoding == -1 || c.encoding == env.database_encoding) {
            continue;
        }
        let Some(grantor) = env.snap.role_name(c.owner) else {
            continue;
        };
        let Some(schema) = env.namespace_name(c.namespace) else {
            continue;
        };
        if !keep(enabled, c.owner, PUBLIC) {
            continue;
        }
        rows.push(build_row(
            relid::IS_USAGE_PRIVILEGES,
            vec![
                ("grantor", txt(grantor)),
                ("grantee", txt("PUBLIC")),
                ("object_catalog", txt(&env.database_name)),
                ("object_schema", txt(schema)),
                ("object_name", txt(&c.name)),
                ("object_type", txt("COLLATION")),
                ("privilege_type", txt("USAGE")),
                ("is_grantable", txt("NO")),
            ],
        )?);
    }

    // domains: builtin first, then user domains
    for t in TYPES.iter().filter(|t| t.typtype == b'd') {
        let Some(schema) = env.namespace_name(t.namespace) else {
            continue;
        };
        let obj = Obj {
            schema,
            name: t.name,
            owner: builtin::BOOTSTRAP_SUPERUSER,
            acl: env.snap.unstored_type_acl(t.oid),
            kind: AclObject::Type,
        };
        usage_rows(env, enabled, &obj, "DOMAIN", &mut rows)?;
    }
    for t in env.snap.data().types.values().filter(|t| t.is_domain()) {
        let Some(schema) = env.namespace_name(t.namespace) else {
            continue;
        };
        let obj = Obj {
            schema,
            name: t.name.as_str(),
            owner: t.owner,
            acl: t.acl.as_ref(),
            kind: AclObject::Type,
        };
        usage_rows(env, enabled, &obj, "DOMAIN", &mut rows)?;
    }

    // foreign-data wrappers and servers: no schema
    for w in env.snap.foreign_wrappers() {
        let kind = AclObject::ForeignDataWrapper;
        let obj = Obj { schema: "", name: &w.name, owner: w.owner, acl: w.acl.as_ref(), kind };
        usage_rows(env, enabled, &obj, "FOREIGN DATA WRAPPER", &mut rows)?;
    }
    for s in env.snap.foreign_servers() {
        let obj = Obj { schema: "", name: &s.name, owner: s.owner, acl: s.acl.as_ref(), kind: AclObject::ForeignServer };
        usage_rows(env, enabled, &obj, "FOREIGN SERVER", &mut rows)?;
    }

    // sequences: the view's default is acldefault('r', relowner), which has no USAGE bit
    for s in env.snap.data().sequences.values() {
        let Some(schema) = env.namespace_name(s.namespace) else {
            continue;
        };
        let obj = Obj {
            schema,
            name: s.name.as_str(),
            owner: s.owner,
            acl: s.acl.as_ref(),
            kind: AclObject::Table,
        };
        usage_rows(env, enabled, &obj, "SEQUENCE", &mut rows)?;
    }
    Ok(rows)
}

/// USAGE rows of one domain, foreign-data wrapper, foreign server or sequence.
fn usage_rows(
    env: &PrivEnv<'_>,
    enabled: Option<&HashSet<Oid>>,
    obj: &Obj<'_>,
    object_type: &str,
    out: &mut Vec<Row>,
) -> Result<()> {
    let acl = acl::effective_acl(obj.kind, obj.owner, obj.acl)?;
    for g in explode(&acl, USAGE_PRIVS) {
        if !keep(enabled, g.grantor, g.grantee) {
            continue;
        }
        let Some(r) = env.resolve(obj.owner, &g)? else {
            continue;
        };
        out.push(build_row(
            relid::IS_USAGE_PRIVILEGES,
            vec![
                ("grantor", txt(&r.grantor_name)),
                ("grantee", txt(&r.grantee_name)),
                ("object_catalog", txt(&env.database_name)),
                ("object_schema", txt(obj.schema)),
                ("object_name", txt(obj.name)),
                ("object_type", txt(object_type)),
                ("privilege_type", txt(r.privilege)),
                ("is_grantable", yes_no(r.is_grantable)),
            ],
        )?);
    }
    Ok(())
}

// ------------------------------------------------------------------ routine_privileges

pub(super) fn routine_privileges_rows(env: &PrivEnv<'_>, enabled: Option<&HashSet<Oid>>) -> Result<Vec<Row>> {
    let mut rows = Vec::new();

    // built-in procs: a NULL proacl stands for acldefault('f', bootstrap superuser)
    let builtin_acl = acl::acldefault(AclObject::Function, builtin::BOOTSTRAP_SUPERUSER)?;
    let builtin_grants = explode(&builtin_acl, ROUTINE_PRIVS);
    for p in PROCS.iter() {
        let Some(schema) = env.namespace_name(p.namespace) else {
            continue;
        };
        let own_grants = env.snap.builtin_routine_acl(p.oid).map(|acl| explode(&acl, ROUTINE_PRIVS));
        for g in own_grants.as_ref().unwrap_or(&builtin_grants) {
            if !keep(enabled, g.grantor, g.grantee) {
                continue;
            }
            let Some(r) = env.resolve(builtin::BOOTSTRAP_SUPERUSER, g)? else {
                continue;
            };
            rows.push(routine_row(env, &r, schema, p.name, p.oid)?);
        }
    }

    // user functions
    for f in env.snap.data().functions.values() {
        let Some(schema) = env.namespace_name(f.namespace) else {
            continue;
        };
        let acl = acl::effective_acl(AclObject::Function, f.owner, f.acl.as_ref())?;
        for g in explode(&acl, ROUTINE_PRIVS) {
            if !keep(enabled, g.grantor, g.grantee) {
                continue;
            }
            let Some(r) = env.resolve(f.owner, &g)? else {
                continue;
            };
            rows.push(routine_row(env, &r, schema, f.name.as_str(), f.oid)?);
        }
    }
    Ok(rows)
}

fn routine_row(env: &PrivEnv<'_>, r: &Resolved, schema: &str, name: &str, oid: Oid) -> Result<Row> {
    let specific = name_concat_oid(name, oid);
    build_row(
        relid::IS_ROUTINE_PRIVILEGES,
        vec![
            ("grantor", txt(&r.grantor_name)),
            ("grantee", txt(&r.grantee_name)),
            ("specific_catalog", txt(&env.database_name)),
            ("specific_schema", txt(schema)),
            ("specific_name", txt(&specific)),
            ("routine_catalog", txt(&env.database_name)),
            ("routine_schema", txt(schema)),
            ("routine_name", txt(name)),
            ("privilege_type", txt(r.privilege)),
            ("is_grantable", yes_no(r.is_grantable)),
        ],
    )
}

// ------------------------------------------------------------------ udt_privileges

pub(super) fn udt_privileges_rows(env: &PrivEnv<'_>, enabled: Option<&HashSet<Oid>>) -> Result<Vec<Row>> {
    let mut rows = Vec::new();

    // builtin composite types (catalog rowtypes)
    for t in TYPES.iter().filter(|t| t.typtype == b'c') {
        let Some(schema) = env.namespace_name(t.namespace) else {
            continue;
        };
        let obj = Obj {
            schema,
            name: t.name,
            owner: builtin::BOOTSTRAP_SUPERUSER,
            acl: env.snap.unstored_type_acl(t.oid),
            kind: AclObject::Type,
        };
        udt_rows(env, enabled, &obj, &mut rows)?;
    }

    // rowtypes of user relations: typtype 'c'
    for rel in env.snap.user_relations() {
        if !rel.kind.has_rowtype() || rel.rowtype == 0 {
            continue;
        }
        let Some(schema) = env.namespace_name(rel.namespace) else {
            continue;
        };
        let obj = Obj {
            schema,
            name: rel.name.as_str(),
            owner: rel.owner,
            acl: env.snap.unstored_type_acl(rel.rowtype),
            kind: AclObject::Type,
        };
        udt_rows(env, enabled, &obj, &mut rows)?;
    }
    Ok(rows)
}

fn udt_rows(env: &PrivEnv<'_>, enabled: Option<&HashSet<Oid>>, obj: &Obj<'_>, out: &mut Vec<Row>) -> Result<()> {
    let acl = acl::effective_acl(obj.kind, obj.owner, obj.acl)?;
    for g in explode(&acl, UDT_PRIVS) {
        if !keep(enabled, g.grantor, g.grantee) {
            continue;
        }
        let Some(r) = env.resolve(obj.owner, &g)? else {
            continue;
        };
        out.push(build_row(
            relid::IS_UDT_PRIVILEGES,
            vec![
                ("grantor", txt(&r.grantor_name)),
                ("grantee", txt(&r.grantee_name)),
                ("udt_catalog", txt(&env.database_name)),
                ("udt_schema", txt(obj.schema)),
                ("udt_name", txt(obj.name)),
                ("privilege_type", txt(r.privilege)),
                ("is_grantable", yes_no(r.is_grantable)),
            ],
        )?);
    }
    Ok(())
}

// ------------------------------------------------------------------ data_type_privileges

/// `data_type_privileges` = the union of the `attributes`, `columns`, `domains`, `parameters` and
/// `routines` views (UNION ALL, in that order), keeping each row's `dtd_identifier`. Visibility is
/// the one those views apply, so the sibling producers are scanned and their rows projected.
pub(super) fn data_type_privileges_rows(ctx: &ScanContext<'_>, env: &PrivEnv<'_>) -> Result<Vec<Row>> {
    let all = ScanRequest::all();
    let sources: [(Vec<Row>, Oid, &str, &str, &str); 5] = [
        (IsAttributes.scan(ctx, &all)?, relid::IS_ATTRIBUTES, "udt_schema", "udt_name", "USER-DEFINED TYPE"),
        (IsColumns.scan(ctx, &all)?, relid::IS_COLUMNS, "table_schema", "table_name", "TABLE"),
        (IsDomains.scan(ctx, &all)?, relid::IS_DOMAINS, "domain_schema", "domain_name", "DOMAIN"),
        (IsParameters.scan(ctx, &all)?, relid::IS_PARAMETERS, "specific_schema", "specific_name", "ROUTINE"),
        (IsRoutines.scan(ctx, &all)?, relid::IS_ROUTINES, "specific_schema", "specific_name", "ROUTINE"),
    ];
    let mut rows = Vec::new();
    for (source, source_oid, schema_col, name_col, object_type) in sources {
        let schema_idx = col_index(source_oid, schema_col)?;
        let name_idx = col_index(source_oid, name_col)?;
        let dtd_idx = col_index(source_oid, "dtd_identifier")?;
        for row in &source {
            rows.push(build_row(
                relid::IS_DATA_TYPE_PRIVILEGES,
                vec![
                    ("object_catalog", txt(&env.database_name)),
                    ("object_schema", cell(row, schema_idx)?),
                    ("object_name", cell(row, name_idx)?),
                    ("object_type", txt(object_type)),
                    ("dtd_identifier", cell(row, dtd_idx)?),
                ],
            )?);
        }
    }
    Ok(rows)
}
