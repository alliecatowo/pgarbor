//! Object privilege, role membership, and `row_security_active` functions extracted from `privs`.
use super::*;
use crate::model::AclItem;
use pgarbor_types::context::RegKind;
use std::collections::BTreeSet;

// ------------------------------------------------------------------------------------------------
// Object privilege functions
// ------------------------------------------------------------------------------------------------

/// has_table_privilege / has_sequence_privilege. Sequences additionally require a sequence object
/// (42809 `"x" is not a sequence` for other relations).
pub(super) fn class_privilege(
    ctx: &CatalogCallCtx,
    args: &[Datum],
    words: &[(&str, u32)],
    sequence: bool,
) -> Result<Datum> {
    let env = ctx.env;
    let p = split_args(args, 1)?;
    let user = user_of(env, p.user, true)?;
    let r = obj_ref(&p.objs[0])?;
    let obj_first = matches!(r, Ref::Name(_)) && !sequence;
    let (oid, mask) = ordered(
        obj_first,
        || class_target(env, r),
        || -> Result<PrivMask> { parse_privs(text_arg(p.priv_arg)?, words, false) },
    )?;
    let Some(oid) = oid else {
        return Ok(Datum::Null);
    };
    let snap = env.snapshot();
    if sequence && !matches!(snap.class(oid), Some(ClassRef::Sequence(_))) {
        let shown = match r {
            Ref::Name(s) => s.to_string(),
            Ref::Id(_) => class_name(snap, oid),
        };
        return Err(errors::not_a(&shown, "sequence"));
    }
    let Some(owned) = class_owned(snap, oid) else {
        return Ok(Datum::Null);
    };
    let graph = RoleGraph::build(snap, env.database())?;
    Ok(Datum::Bool(owned.check(&graph, user, mask)?))
}

/// has_any_column_privilege: table-level OR any non-dropped column's ACL.
pub(super) fn has_any_column(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let env = ctx.env;
    let p = split_args(args, 1)?;
    let user = user_of(env, p.user, true)?;
    let r = obj_ref(&p.objs[0])?;
    let obj_first = matches!(r, Ref::Name(_));
    let (oid, mask) = ordered(
        obj_first,
        || class_target(env, r),
        || -> Result<PrivMask> { parse_privs(text_arg(p.priv_arg)?, COLUMN_WORDS, false) },
    )?;
    let Some(oid) = oid else {
        return Ok(Datum::Null);
    };
    let snap = env.snapshot();
    let Some(table) = class_owned(snap, oid) else {
        return Ok(Datum::Null);
    };
    let graph = RoleGraph::build(snap, env.database())?;
    if table.check(&graph, user, mask)? {
        return Ok(Datum::Bool(true));
    }
    if let Some(rel) = snap.relation(oid) {
        for col in rel.columns.iter().filter(|c| !c.dropped) {
            let col_acl = acl::effective_acl(AclObject::Column, rel.owner, col.acl.as_ref())?;
            if column_mask_any(&graph, user, rel.owner, &col_acl, mask)? {
                return Ok(Datum::Bool(true));
            }
        }
    } else if let Some(seq) = snap.sequence(oid) {
        for attnum in 1..=(crate::ddl::seclabel::SEQUENCE_COLUMNS.len() as i16) {
            let col_acl = acl::effective_acl(AclObject::Column, seq.owner, seq.column_acl(attnum))?;
            if column_mask_any(&graph, user, seq.owner, &col_acl, mask)? {
                return Ok(Datum::Bool(true));
            }
        }
    }
    Ok(Datum::Bool(false))
}

/// has_column_privilege(table, column, priv) and the (user, table, column, priv) form.
pub(super) fn has_column(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let env = ctx.env;
    let p = split_args(args, 2)?;
    let user = user_of(env, p.user, true)?;
    let r = obj_ref(&p.objs[0])?;
    let col = &p.objs[1];
    // Names, also that of the column, are looked up before the privilege string is read.
    let obj_first = matches!(r, Ref::Name(_)) || matches!(col, Datum::Text(_));
    let (resolved, mask) = ordered(
        obj_first,
        || -> Result<(Option<Oid>, Option<i16>)> {
            let oid = class_target(env, r)?;
            let attnum = resolve_attnum(env, oid, col)?;
            Ok((oid, attnum))
        },
        || -> Result<PrivMask> { parse_privs(text_arg(p.priv_arg)?, COLUMN_WORDS, false) },
    )?;
    let (oid, attnum) = resolved;
    let (Some(oid), Some(attnum)) = (oid, attnum) else {
        return Ok(Datum::Null);
    };
    let graph = RoleGraph::build(env.snapshot(), env.database())?;
    match column_check(env, &graph, user, oid, attnum, mask)? {
        Some(allowed) => Ok(Datum::Bool(allowed)),
        None => Ok(Datum::Null),
    }
}

/// Resolves an object of a non-relation kind (schema, database, function, language, type,
/// tablespace). `Ok(None)` for an OID that does not exist.
pub(super) type ResolveFn = for<'a, 'b> fn(&'a CatalogEnv, Ref<'b>) -> Result<Option<Owned>>;

pub(super) fn simple_privilege(
    ctx: &CatalogCallCtx,
    args: &[Datum],
    words: &[(&str, u32)],
    resolve: ResolveFn,
) -> Result<Datum> {
    let env = ctx.env;
    let p = split_args(args, 1)?;
    let user = user_of(env, p.user, true)?;
    let r = obj_ref(&p.objs[0])?;
    let obj_first = matches!(r, Ref::Name(_));
    let (owned, mask) = ordered(
        obj_first,
        || resolve(env, r),
        || -> Result<PrivMask> { parse_privs(text_arg(p.priv_arg)?, words, false) },
    )?;
    let graph = RoleGraph::build(env.snapshot(), env.database())?;
    let Some(owned) = owned else {
        // A superuser passes before the object is looked for (PG `object_aclmask_ext`).
        return Ok(if graph.is_superuser(user) { Datum::Bool(true) } else { Datum::Null });
    };
    Ok(Datum::Bool(owned.check(&graph, user, mask)?))
}

/// `has_largeobject_privilege`: NULL for a missing object. The executor supplies `find` (owner and
/// ACL), because large objects live outside the catalog snapshot. Its second argument is true whenever
/// plain `UPDATE` is not requested, in which case PostgreSQL checks the object under the active snapshot
/// (`acl.c::has_lo_priv_byid`).
///
/// `lo_compat`: the `lo_compat_privileges` setting. PG `has_lo_priv_byid` answers true for any object
/// that exists in that mode, whatever its ACL.
pub fn has_large_object_privilege(
    env: &CatalogEnv,
    args: &[Datum],
    lo_compat: bool,
    find: impl FnOnce(Oid, bool) -> Result<Option<(Oid, Option<Acl>)>>,
) -> Result<Datum> {
    let p = split_args(args, 1)?;
    let user = user_of(env, p.user, true)?;
    let Ref::Id(oid) = obj_ref(&p.objs[0])? else {
        return Err(PgError::internal("large object argument must be an oid"));
    };
    let mask = parse_privs(text_arg(p.priv_arg)?, LARGEOBJECT_WORDS, false)?;
    let Some((owner, acl)) = find(oid, mask.plain & acl_mode::UPDATE == 0)? else {
        return Ok(Datum::Null);
    };
    if lo_compat {
        return Ok(Datum::Bool(true));
    }
    let graph = RoleGraph::build(env.snapshot(), env.database())?;
    let owned = Owned { owner, acl, kind: AclObject::LargeObject, catalog_table: false };
    Ok(Datum::Bool(owned.check(&graph, user, mask)?))
}

pub(super) fn resolve_schema(env: &CatalogEnv, r: Ref<'_>) -> Result<Option<Owned>> {
    let oid = match r {
        Ref::Name(s) => env.namespace_oid(s)?,
        Ref::Id(o) => o,
    };
    let Some(mut owned) = owned_namespace(env.snapshot(), oid) else { return Ok(None) };
    if env.path().temp_namespace == Some(oid) {
        owned.acl = Some(temp_schema_acl(env)?);
    }
    Ok(Some(owned))
}

/// This session's temporary schema (PG `pg_namespace_aclmask`): everyone holds USAGE, and CREATE goes with
/// TEMPORARY on the database. Nobody but a superuser can grant either.
fn temp_schema_acl(env: &CatalogEnv) -> Result<Acl> {
    let missing = || errors::cache_lookup_failed("database", env.database());
    let db = env.snapshot().database(env.database()).ok_or_else(missing)?;
    let grantor = builtin::BOOTSTRAP_SUPERUSER;
    let item = |grantee: Oid, privileges: u32| AclItem { grantee, grantor, privileges, grant_options: 0 };
    let on_database = acl::effective_acl(AclObject::Database, db.owner, db.acl.as_ref())?;
    let creators = on_database.iter().filter(|i| i.privileges & acl_mode::CREATE_TEMP != 0);
    let mut out = vec![item(0, acl_mode::USAGE)];
    out.extend(creators.map(|i| item(i.grantee, acl_mode::CREATE)));
    Ok(out)
}

pub(super) fn resolve_database(env: &CatalogEnv, r: Ref<'_>) -> Result<Option<Owned>> {
    let snap = env.snapshot();
    let db = match r {
        Ref::Name(s) => match snap.database_by_name(s) {
            Some(db) => db,
            None => return Err(errors::database_does_not_exist(s)),
        },
        Ref::Id(o) => match snap.database(o) {
            Some(db) => db,
            None => return Ok(None),
        },
    };
    Ok(Some(Owned { owner: db.owner, acl: db.acl.clone(), kind: AclObject::Database, catalog_table: false }))
}

pub(super) fn resolve_function(env: &CatalogEnv, r: Ref<'_>) -> Result<Option<Owned>> {
    let oid = match r {
        Ref::Name(s) => match env.reg_lookup_impl(RegKind::Procedure, s)? {
            Some(oid) => oid,
            None => {
                return Err(PgError::new(
                    SqlState::UNDEFINED_FUNCTION,
                    format!("function \"{s}\" does not exist"),
                ))
            }
        },
        Ref::Id(o) => o,
    };
    owned_function(env.snapshot(), oid)
}

pub(super) fn resolve_language(env: &CatalogEnv, r: Ref<'_>) -> Result<Option<Owned>> {
    let lang = match r {
        Ref::Name(s) => {
            Some(env.snapshot().language_by_name(s).ok_or_else(|| crate::ext::language_does_not_exist(s))?)
        }
        Ref::Id(o) => env.snapshot().language(o),
    };
    Ok(lang.map(|l| Owned { owner: l.owner, acl: l.acl, kind: AclObject::Language, catalog_table: false }))
}

pub(super) fn resolve_tablespace(env: &CatalogEnv, r: Ref<'_>) -> Result<Option<Owned>> {
    let snap = env.snapshot();
    let space = match r {
        Ref::Name(s) => Some(snap.tablespace_by_name(s).ok_or_else(|| crate::errors::tablespace_does_not_exist(s))?),
        Ref::Id(o) => snap.tablespace(o),
    };
    Ok(space.map(|t| Owned { owner: t.owner, acl: t.acl.clone(), kind: AclObject::Tablespace, catalog_table: false }))
}

pub(super) fn resolve_type(env: &CatalogEnv, r: Ref<'_>) -> Result<Option<Owned>> {
    let oid = match r {
        Ref::Name(s) => pgarbor_types::names::parse_type_string(env, s)?.oid,
        Ref::Id(o) => o,
    };
    Ok(owned_type(env.snapshot(), oid))
}

pub(super) fn resolve_foreign_wrapper(env: &CatalogEnv, r: Ref<'_>) -> Result<Option<Owned>> {
    let snap = env.snapshot();
    let found = match r {
        Ref::Name(s) => Some(snap.foreign_wrapper_by_name(s).ok_or_else(|| crate::ddl::foreign::wrapper_does_not_exist(s))?),
        Ref::Id(o) => snap.foreign_wrapper(o),
    };
    Ok(found.map(|w| Owned { owner: w.owner, acl: w.acl.clone(), kind: AclObject::ForeignDataWrapper, catalog_table: false }))
}

pub(super) fn resolve_foreign_server(env: &CatalogEnv, r: Ref<'_>) -> Result<Option<Owned>> {
    let snap = env.snapshot();
    let found = match r {
        Ref::Name(s) => Some(snap.foreign_server_by_name(s).ok_or_else(|| crate::ddl::foreign::server_does_not_exist(s))?),
        Ref::Id(o) => snap.foreign_server(o),
    };
    Ok(found.map(|x| Owned { owner: x.owner, acl: x.acl.clone(), kind: AclObject::ForeignServer, catalog_table: false }))
}

/// has_parameter_privilege(name, priv) / (role, name, priv). An unknown parameter is not an error: it has no
/// `pg_parameter_acl` row, so only superusers hold privileges on it.
pub(super) fn has_parameter(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let env = ctx.env;
    let p = split_args(args, 1)?;
    let user = user_of(env, p.user, true)?;
    let parameter = text_arg(&p.objs[0])?;
    let mask = parse_privs(text_arg(p.priv_arg)?, PARAMETER_WORDS, false)?;
    let snap = env.snapshot();
    let graph = RoleGraph::build(snap, env.database())?;
    if graph.is_superuser(user) {
        return Ok(Datum::Bool(true));
    }
    let Some(row) = snap.parameter_acl(&acl::parameter_acl_name(parameter)) else { return Ok(Datum::Bool(false)) };
    Ok(Datum::Bool(mask_any(&graph, AclObject::Parameter, user, builtin::BOOTSTRAP_SUPERUSER, &row.acl, mask)?))
}

// ------------------------------------------------------------------------------------------------
// Role membership functions
// ------------------------------------------------------------------------------------------------

/// PG `is_admin_of_role`: superusers; otherwise some role that `member` belongs to (any membership
/// edge, transitively, including `member`) holds the membership of `role` WITH ADMIN OPTION. A role
/// has no admin option on itself.
fn is_admin_of(snap: &CatalogSnapshot, graph: &RoleGraph, member: Oid, role: Oid) -> bool {
    if graph.is_superuser(member) {
        return true;
    }
    if member == role {
        return false;
    }
    let memberships = &snap.data().memberships;
    let mut seen: BTreeSet<Oid> = BTreeSet::new();
    seen.insert(member);
    let mut stack = vec![member];
    while let Some(cur) = stack.pop() {
        for m in memberships.values() {
            if m.member == cur && seen.insert(m.role) {
                stack.push(m.role);
            }
        }
    }
    memberships.values().any(|m| m.role == role && m.admin_option && seen.contains(&m.member))
}

/// PG `pg_role_aclcheck`: any requested bit suffices.
fn role_check(snap: &CatalogSnapshot, graph: &RoleGraph, member: Oid, role: Oid, mask: PrivMask) -> Result<bool> {
    let superuser = graph.is_superuser(member);
    if mask.grant != 0 && is_admin_of(snap, graph, member, role) {
        return Ok(true);
    }
    if (mask.plain & acl_mode::CREATE) != 0 && (member == role || superuser || graph.is_member_of_role(member, role)?) {
        return Ok(true);
    }
    if (mask.plain & acl_mode::USAGE) != 0 && (member == role || superuser || graph.has_privs_of_role(member, role)?) {
        return Ok(true);
    }
    if (mask.plain & acl_mode::SET) != 0 && (member == role || superuser || graph.can_set_role(member, role)?) {
        return Ok(true);
    }
    Ok(false)
}

/// pg_has_role(user, role, priv) / pg_has_role(role, priv). Role names must exist (42704); `public`
/// is not a role here.
pub(super) fn pg_has_role(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let env = ctx.env;
    let p = split_args(args, 1)?;
    let member = user_of(env, p.user, false)?;
    let role = role_arg(env, &p.objs[0], false)?;
    let mask = parse_privs(text_arg(p.priv_arg)?, ROLE_WORDS, true)?;
    let snap = env.snapshot();
    let graph = RoleGraph::build(snap, env.database())?;
    Ok(Datum::Bool(role_check(snap, &graph, member, role, mask)?))
}

// ------------------------------------------------------------------------------------------------
// row_security_active
// ------------------------------------------------------------------------------------------------

/// row_security_active(table): whether policies apply to the table for the current user (PG
/// `check_enable_rls` without an error when `row_security` is off); false for an unknown OID, 42P01 for
/// an unknown name.
pub(super) fn row_security(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let env = ctx.env;
    let first = args
        .first()
        .ok_or_else(|| PgError::internal("row_security_active requires one argument"))?;
    let oid = class_target(env, obj_ref(first)?)?;
    let active = match oid.and_then(|oid| env.snapshot().relation(oid)) {
        Some(rel) => crate::row_security::enabled(env, rel, env.current_user())?,
        None => false,
    };
    Ok(Datum::Bool(active))
}
