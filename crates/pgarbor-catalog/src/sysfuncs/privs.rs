//! Privilege inquiry functions. Lease CAT-47. PG sources: `utils/adt/acl.c` (`has_table_privilege_*`,
//! `has_any_column_privilege_*`, `has_column_privilege_*`, `has_database_privilege_*`,
//! `has_function_privilege_*`, `has_language_privilege_*`, `has_schema_privilege_*`,
//! `has_sequence_privilege_*`, `has_tablespace_privilege_*`, `has_type_privilege_*`, `pg_has_role_*`,
//! `convert_*_priv_string`), `utils/misc/rls.c` (`row_security_active`). Checks use `crate::acl`
//! (`RoleGraph`, `privilege_mask`) over `ctx.env.snapshot()`.
//!
//! ## Argument forms
//! Every `has_X_privilege` has forms `(user, object, privilege)` and `(object, privilege)`, where
//! `user` is a role name (`name`) or OID, `object` a name (text) or OID, `privilege` a text list.
//! The two-argument form uses `ctx.env.current_user()`. Resolution of names:
//! `table` via `reg_lookup_impl(Class)` -> 42P01 `relation "x" does not exist`; `schema` 3F000 `schema
//! "x" does not exist`; `database` 3D000 `database "x" does not exist`; `function` text signature via
//! `reg_lookup_impl(Procedure)` -> 42883; `type` via `names::parse_type_string` -> 42704; `sequence`
//! like table (and 42809 `"t" is not a sequence` for non-sequences); `language` 42704 `language "x"
//! does not exist`; role names 42704 `role "x" does not exist`. OID arguments for unknown objects
//! yield NULL (no error).
//!
//! ## Privilege strings (`convert_priv_string` family)
//! Comma-separated, case-insensitive, whitespace-trimmed words, each optionally suffixed ` WITH GRANT
//! OPTION`: tables `SELECT INSERT UPDATE DELETE TRUNCATE REFERENCES TRIGGER MAINTAIN`; sequences
//! `USAGE SELECT UPDATE`; schemas `CREATE USAGE`; databases `CREATE TEMPORARY TEMP CONNECT`;
//! functions `EXECUTE`; languages/types `USAGE`; tablespaces `CREATE`; columns `SELECT INSERT UPDATE
//! REFERENCES`. Unknown word -> 22023 `unrecognized privilege type: "foo"`. Result true iff the user
//! holds ANY of the listed privileges (PG semantic: `pg_*_aclmask(...) != 0`), where WITH GRANT OPTION
//! requires the grant-option bit.
//! - `has_table_privilege` on a column-less check also true when the user has the privilege on ALL
//!   columns? NO: table-level only; `has_any_column_privilege` = table-level OR any column ACL;
//!   `has_column_privilege(table, column|attnum, priv)` = table-level OR that column's ACL (unknown
//!   column name -> 42703; dropped attnum -> NULL).
//! - `pg_has_role(user, role, priv)` with `priv` in `USAGE | MEMBER | SET` (+ `WITH ADMIN OPTION`):
//!   USAGE = `has_privs_of_role`, MEMBER = `is_member_of_role`, SET = `can_set_role`, superuser true
//!   for all; unknown word 22023 `unrecognized privilege type: "x"`.
//! - `row_security_active(table)` -> whether policies apply to the current user (relrowsecurity without policies
//!   does not hide rows from owners; return `rowsecurity && !owner/bypass` = false in v1).
//! - `has_foreign_data_wrapper_privilege` and `has_server_privilege` read the object's ACL;
//!   large object variants answer NULL; `has_parameter_privilege(name, priv)` reads `pg_parameter_acl`.
use super::CatalogCallCtx;
use crate::acl::{self, AclObject, RoleGraph};
use crate::builtin;
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::{acl_mode, Acl, AclItem};
use crate::snapshot::{CatalogSnapshot, ClassRef};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::{builtin_proc, BuiltinProc};
use pgarbor_types::context::RegKind;
use pgarbor_types::Datum;
use std::collections::BTreeSet;

/// Procs handled here.
// CONTRACT
pub const NAMES: &[&str] = &[
    "has_table_privilege",
    "has_any_column_privilege",
    "has_column_privilege",
    "has_database_privilege",
    "has_function_privilege",
    "has_language_privilege",
    "has_schema_privilege",
    "has_sequence_privilege",
    "has_tablespace_privilege",
    "has_type_privilege",
    "has_foreign_data_wrapper_privilege",
    "has_server_privilege",
    "has_parameter_privilege",
    "pg_has_role",
    "row_security_active",
];

/// Privilege words per object kind (PG `*_priv_map`, without the WITH GRANT OPTION variants, which
/// are accepted for every word). Case-insensitive, matched on the whitespace-trimmed chunk.
const TABLE_WORDS: &[(&str, u32)] = &[
    ("SELECT", acl_mode::SELECT),
    ("INSERT", acl_mode::INSERT),
    ("UPDATE", acl_mode::UPDATE),
    ("DELETE", acl_mode::DELETE),
    ("TRUNCATE", acl_mode::TRUNCATE),
    ("REFERENCES", acl_mode::REFERENCES),
    ("TRIGGER", acl_mode::TRIGGER),
    ("MAINTAIN", acl_mode::MAINTAIN),
];
const SEQUENCE_WORDS: &[(&str, u32)] =
    &[("USAGE", acl_mode::USAGE), ("SELECT", acl_mode::SELECT), ("UPDATE", acl_mode::UPDATE)];
const COLUMN_WORDS: &[(&str, u32)] = &[
    ("SELECT", acl_mode::SELECT),
    ("INSERT", acl_mode::INSERT),
    ("UPDATE", acl_mode::UPDATE),
    ("REFERENCES", acl_mode::REFERENCES),
];
const DATABASE_WORDS: &[(&str, u32)] = &[
    ("CREATE", acl_mode::CREATE),
    ("TEMPORARY", acl_mode::CREATE_TEMP),
    ("TEMP", acl_mode::CREATE_TEMP),
    ("CONNECT", acl_mode::CONNECT),
];
const FUNCTION_WORDS: &[(&str, u32)] = &[("EXECUTE", acl_mode::EXECUTE)];
const USAGE_WORDS: &[(&str, u32)] = &[("USAGE", acl_mode::USAGE)];
const SCHEMA_WORDS: &[(&str, u32)] = &[("CREATE", acl_mode::CREATE), ("USAGE", acl_mode::USAGE)];
const TABLESPACE_WORDS: &[(&str, u32)] = &[("CREATE", acl_mode::CREATE)];
const LARGEOBJECT_WORDS: &[(&str, u32)] = &[("SELECT", acl_mode::SELECT), ("UPDATE", acl_mode::UPDATE)];
const PARAMETER_WORDS: &[(&str, u32)] = &[("SET", acl_mode::SET), ("ALTER SYSTEM", acl_mode::ALTER_SYSTEM)];
/// `pg_has_role` words: USAGE (has_privs_of_role), MEMBER (stored as ACL_CREATE, PG convention),
/// SET (can_set_role). The WITH GRANT/ADMIN OPTION variants mean "is admin".
const ROLE_WORDS: &[(&str, u32)] = &[
    ("USAGE", acl_mode::USAGE),
    ("MEMBER", acl_mode::CREATE),
    ("SET", acl_mode::SET),
];

/// Dispatch on `proc.name` (module docs).
// CONTRACT
pub fn call(ctx: &CatalogCallCtx, proc: &BuiltinProc, args: &[Datum]) -> Result<Datum> {
    // All of these procs are strict in PG: any NULL argument gives NULL.
    if args.iter().any(|a| a.is_null()) {
        return Ok(Datum::Null);
    }
    match proc.name {
        "has_table_privilege" => class_privilege(ctx, args, TABLE_WORDS, false),
        "has_sequence_privilege" => class_privilege(ctx, args, SEQUENCE_WORDS, true),
        "has_any_column_privilege" => has_any_column(ctx, args),
        "has_column_privilege" => has_column(ctx, args),
        "has_database_privilege" => simple_privilege(ctx, args, DATABASE_WORDS, resolve_database),
        "has_function_privilege" => simple_privilege(ctx, args, FUNCTION_WORDS, resolve_function),
        "has_language_privilege" => simple_privilege(ctx, args, USAGE_WORDS, resolve_language),
        "has_schema_privilege" => simple_privilege(ctx, args, SCHEMA_WORDS, resolve_schema),
        "has_tablespace_privilege" => simple_privilege(ctx, args, TABLESPACE_WORDS, resolve_tablespace),
        "has_type_privilege" => simple_privilege(ctx, args, USAGE_WORDS, resolve_type),
        "has_foreign_data_wrapper_privilege" => simple_privilege(ctx, args, USAGE_WORDS, resolve_foreign_wrapper),
        "has_server_privilege" => simple_privilege(ctx, args, USAGE_WORDS, resolve_foreign_server),
        "has_parameter_privilege" => has_parameter(ctx, args),
        "pg_has_role" => pg_has_role(ctx, args),
        "row_security_active" => row_security(ctx, args),
        other => Err(PgError::internal(format!("function {other} is not a privilege function"))),
    }
}

// ------------------------------------------------------------------------------------------------
// Privilege masks and string conversion (PG convert_any_priv_string)
// ------------------------------------------------------------------------------------------------

/// Requested privileges: `plain` bits are checked with ANY semantics, `grant` bits (the base
/// privilege bit of a `... WITH GRANT OPTION` word) must be held WITH GRANT OPTION.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PrivMask {
    plain: u32,
    grant: u32,
}

fn is_c_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
}

/// Case-insensitive suffix strip; `None` when `s` does not end with `suffix`.
fn strip_suffix_ci<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let at = s.len().checked_sub(suffix.len())?;
    if s.is_char_boundary(at) && s[at..].eq_ignore_ascii_case(suffix) {
        Some(&s[..at])
    } else {
        None
    }
}

/// PG `convert_any_priv_string`: split on commas, trim C whitespace per chunk, match each chunk
/// case-insensitively against `words` (optionally followed by ` WITH GRANT OPTION`, or ` WITH ADMIN
/// OPTION` when `admin_option` is set for role privileges). Any unmatched chunk (including the empty
/// string) is 22023 `unrecognized privilege type: "<chunk>"`.
fn parse_privs(text: &str, words: &[(&str, u32)], admin_option: bool) -> Result<PrivMask> {
    let mut mask = PrivMask::default();
    for raw in text.split(',') {
        let chunk = raw.trim_matches(is_c_space);
        let stripped = strip_suffix_ci(chunk, " WITH GRANT OPTION")
            .or_else(|| if admin_option { strip_suffix_ci(chunk, " WITH ADMIN OPTION") } else { None });
        let (base, grant) = match stripped {
            Some(base) => (base, true),
            None => (chunk, false),
        };
        let bit = words
            .iter()
            .find(|(word, _)| base.eq_ignore_ascii_case(word))
            .map(|(_, bit)| *bit)
            .ok_or_else(|| {
                PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("unrecognized privilege type: \"{chunk}\""),
                )
            })?;
        if grant {
            mask.grant |= bit;
        } else {
            mask.plain |= bit;
        }
    }
    Ok(mask)
}

/// True when `mask` holds for `user` on an object with the given effective ACL and owner (PG
/// `aclmask(...) != 0` with ACLMASK_ANY, grant-option bits counted only when held WITH GRANT OPTION).
fn mask_any(graph: &RoleGraph, kind: AclObject, user: Oid, owner: Oid, acl: &Acl, mask: PrivMask) -> Result<bool> {
    if mask.plain != 0 && acl::privilege_mask_of(kind, graph, user, owner, acl, mask.plain, false)? != 0 {
        return Ok(true);
    }
    if mask.grant != 0 && acl::privilege_mask_of(kind, graph, user, owner, acl, mask.grant, true)? != 0 {
        return Ok(true);
    }
    Ok(false)
}

/// [`mask_any`] for the ACL of one column ([`acl::column_privilege_mask`]).
fn column_mask_any(graph: &RoleGraph, user: Oid, owner: Oid, acl: &Acl, mask: PrivMask) -> Result<bool> {
    if mask.plain != 0 && acl::column_privilege_mask(graph, user, owner, acl, mask.plain, false)? != 0 {
        return Ok(true);
    }
    Ok(mask.grant != 0 && acl::column_privilege_mask(graph, user, owner, acl, mask.grant, true)? != 0)
}

// ------------------------------------------------------------------------------------------------
// Argument handling
// ------------------------------------------------------------------------------------------------

/// A name (`name`/`text`) or OID argument.
#[derive(Clone, Copy, Debug)]
enum Ref<'a> {
    Name(&'a str),
    Id(Oid),
}

/// `(user, obj..., priv)` or `(obj..., priv)` split of a privilege function's arguments.
struct Parts<'a> {
    user: Option<&'a Datum>,
    objs: &'a [Datum],
    priv_arg: &'a Datum,
}

fn split_args(args: &[Datum], nobj: usize) -> Result<Parts<'_>> {
    let n = args.len();
    if n == nobj + 1 {
        Ok(Parts { user: None, objs: &args[..nobj], priv_arg: &args[nobj] })
    } else if n == nobj + 2 {
        Ok(Parts { user: Some(&args[0]), objs: &args[1..1 + nobj], priv_arg: &args[n - 1] })
    } else {
        Err(PgError::internal(format!("privilege function called with {n} arguments")))
    }
}

fn text_arg(d: &Datum) -> Result<&str> {
    d.as_str().ok_or_else(|| PgError::internal("expected a text argument"))
}

fn obj_ref(d: &Datum) -> Result<Ref<'_>> {
    match d {
        Datum::Text(s) => Ok(Ref::Name(s.as_str())),
        Datum::Oid(o) => Ok(Ref::Id(*o)),
        _ => Err(PgError::internal("object argument has an unexpected type")),
    }
}

/// Role argument: a `name` (42704 `role "x" does not exist`; `public` maps to PUBLIC (0) only in the
/// `has_*_privilege` forms, `public_ok`) or an OID (taken as is).
fn role_arg(env: &CatalogEnv, d: &Datum, public_ok: bool) -> Result<Oid> {
    match d {
        Datum::Text(s) => {
            if public_ok && s.as_str() == "public" {
                Ok(0)
            } else {
                env.role_oid(s)
            }
        }
        Datum::Oid(o) => Ok(*o),
        _ => Err(PgError::internal("role argument has an unexpected type")),
    }
}

fn user_of(env: &CatalogEnv, arg: Option<&Datum>, public_ok: bool) -> Result<Oid> {
    match arg {
        Some(d) => role_arg(env, d, public_ok),
        None => Ok(env.current_user()),
    }
}

/// Evaluate two independent argument conversions in PG's order: the object first when it was given
/// by name (PG resolves names before parsing the privilege string), the privilege string first
/// otherwise.
fn ordered<A, B>(
    obj_first: bool,
    obj: impl FnOnce() -> Result<A>,
    priv_: impl FnOnce() -> Result<B>,
) -> Result<(A, B)> {
    if obj_first {
        let a = obj()?;
        let b = priv_()?;
        Ok((a, b))
    } else {
        let b = priv_()?;
        let a = obj()?;
        Ok((a, b))
    }
}

/// Object argument as a pg_class OID. Names must exist (3F000 for the schema, 42P01); OIDs that are not a pg_class
/// object give `None` (NULL result).
fn class_target(env: &CatalogEnv, r: Ref<'_>) -> Result<Option<Oid>> {
    match r {
        Ref::Name(s) => super::info::resolve_relation_text(env, s).map(|(oid, _)| Some(oid)),
        Ref::Id(o) => Ok(env.snapshot().class(o).map(|_| o)),
    }
}

fn class_name(snap: &CatalogSnapshot, oid: Oid) -> String {
    snap.class_identity(oid).map(|(_, name, _)| name.to_string()).unwrap_or_default()
}

// ------------------------------------------------------------------------------------------------
// Owners and ACLs
// ------------------------------------------------------------------------------------------------

/// The owner and stored ACL of one object plus the kind used for its default ACL.
struct Owned {
    owner: Oid,
    acl: Option<Acl>,
    kind: AclObject,
    /// A system catalog, which only superusers may write whatever its ACL says.
    catalog_table: bool,
}

impl Owned {
    fn check(&self, graph: &RoleGraph, user: Oid, mut mask: PrivMask) -> Result<bool> {
        // PG `pg_class_aclmask` takes the catalog writes away first: `pg_write_all_data` does not give them back.
        if self.catalog_table && !graph.is_superuser(user) {
            mask.plain &= !acl::CATALOG_WRITE;
            mask.grant &= !acl::CATALOG_WRITE;
        }
        // Schema `USAGE` is the only bit the data roles add outside relations.
        if self.kind == AclObject::Schema && mask.plain & acl_mode::USAGE != 0 && graph.uses_every_schema(user) {
            return Ok(true);
        }
        let eff = acl::effective_acl(self.kind, self.owner, self.acl.as_ref())?;
        mask_any(graph, self.kind, user, self.owner, &eff, mask)
    }
}

/// An object with no stored ACL: default privileges of `kind`, owned by `owner`.
fn builtin_owned(owner: Oid, kind: AclObject) -> Owned {
    Owned { owner, acl: None, kind, catalog_table: false }
}

fn class_owned(snap: &CatalogSnapshot, oid: Oid) -> Option<Owned> {
    Some(match snap.class(oid)? {
        ClassRef::Relation(o) => {
            let r = snap.relation(o)?;
            Owned { owner: r.owner, acl: r.acl.clone(), kind: AclObject::Table, catalog_table: acl::is_catalog_table(r) }
        }
        ClassRef::Index(o) => {
            let i = snap.index(o)?;
            builtin_owned(i.owner, AclObject::Table)
        }
        ClassRef::Sequence(o) => {
            let s = snap.sequence(o)?;
            Owned { owner: s.owner, acl: s.acl.clone(), kind: AclObject::Sequence, catalog_table: false }
        }
        ClassRef::SystemIndex(_) => builtin_owned(builtin::BOOTSTRAP_SUPERUSER, AclObject::Table),
    })
}

fn owned_namespace(snap: &CatalogSnapshot, oid: Oid) -> Option<Owned> {
    let n = snap.namespace(oid)?;
    Some(Owned { owner: n.owner, acl: n.acl.clone(), kind: AclObject::Schema, catalog_table: false })
}

fn owned_function(snap: &CatalogSnapshot, oid: Oid) -> Result<Option<Owned>> {
    if let Some(f) = snap.function(oid) {
        return Ok(Some(Owned { owner: f.owner, acl: f.acl.clone(), kind: AclObject::Function, catalog_table: false }));
    }
    if builtin_proc(oid).is_none() {
        return Ok(None);
    }
    let acl = snap.builtin_routine_acl(oid);
    Ok(Some(Owned { owner: builtin::BOOTSTRAP_SUPERUSER, acl, kind: AclObject::Function, catalog_table: false }))
}

fn owned_type(snap: &CatalogSnapshot, oid: Oid) -> Option<Owned> {
    let (owner, acl) = snap.type_owner_acl(snap.privilege_type(oid))?;
    Some(Owned { owner, acl: acl.cloned(), kind: AclObject::Type, catalog_table: false })
}

/// Column attnum by name (PG `convert_column_name`): dropped columns are NULL (`None`), unknown
/// columns of an existing relation are 42703, system column names map to a negative attnum.
fn column_attnum(env: &CatalogEnv, oid: Oid, name: &str) -> Result<Option<i16>> {
    let snap = env.snapshot();
    if let Some(rel) = snap.relation(oid) {
        if let Some(col) = rel.columns.iter().find(|c| c.name == name) {
            return Ok(if col.dropped { None } else { Some(col.attnum) });
        }
        if let Some(attnum) = rel.system_column(name) {
            return Ok(Some(attnum));
        }
        return Err(errors::column_of_relation_does_not_exist(name, &rel.name));
    }
    if let Some(seq) = snap.sequence(oid) {
        if let Some(idx) = crate::ddl::seclabel::SEQUENCE_COLUMNS.iter().position(|c| *c == name) {
            return Ok(Some((idx + 1) as i16));
        }
        if let Some((attnum, _)) = crate::model::SYSTEM_COLUMNS.iter().find(|(_, n)| *n == name) {
            return Ok(Some(*attnum));
        }
        return Err(errors::column_of_relation_does_not_exist(name, &seq.name));
    }
    match snap.class(oid) {
        None => Ok(None),
        Some(_) => Err(errors::column_of_relation_does_not_exist(name, &class_name(snap, oid))),
    }
}

/// Column argument (`name` or `int2` attnum) to attnum; `None` when the table is unknown.
fn resolve_attnum(env: &CatalogEnv, oid: Option<Oid>, col: &Datum) -> Result<Option<i16>> {
    let Some(oid) = oid else {
        return Ok(None);
    };
    match col {
        Datum::Text(name) => column_attnum(env, oid, name.as_str()),
        Datum::Int2(attnum) => Ok(Some(*attnum)),
        _ => Err(PgError::internal("column argument has an unexpected type")),
    }
}

/// PG `column_privilege_check`: column-level ACL first, then table-level. `None` = NULL (column
/// missing or dropped, or the table unknown). attnum 0 is never a column; negative attnums (system
/// columns) use the table-level check only.
fn column_check(
    env: &CatalogEnv,
    graph: &RoleGraph,
    user: Oid,
    oid: Oid,
    attnum: i16,
    mask: PrivMask,
) -> Result<Option<bool>> {
    let snap = env.snapshot();
    if attnum == 0 {
        return Ok(None);
    }
    let rel = snap.relation(oid);
    let seq = snap.sequence(oid);
    if attnum > 0 && rel.is_none() && seq.is_none() {
        return Ok(None);
    }
    if let Some(rel) = rel {
        let Some((_, col_acl)) = rel.column_acl(attnum) else {
            return Ok(None);
        };
        let col_acl = acl::effective_acl(AclObject::Column, rel.owner, col_acl)?;
        if column_mask_any(graph, user, rel.owner, &col_acl, mask)? {
            return Ok(Some(true));
        }
    } else if let Some(seq) = seq {
        if attnum > 0 && (attnum as usize) > crate::ddl::seclabel::SEQUENCE_COLUMNS.len() {
            return Ok(None);
        }
        if attnum < 0 && !crate::model::SYSTEM_COLUMNS.iter().any(|(n, _)| *n == attnum) {
            return Ok(None);
        }
        let col_acl = acl::effective_acl(AclObject::Column, seq.owner, seq.column_acl(attnum))?;
        if column_mask_any(graph, user, seq.owner, &col_acl, mask)? {
            return Ok(Some(true));
        }
    } else {
        return Ok(None);
    }
    let Some(table) = class_owned(snap, oid) else {
        return Ok(None);
    };
    Ok(Some(table.check(graph, user, mask)?))
}

/// `has_column_privilege(current_user, relation, attnum, 'SELECT')`, as the statistics views use it.
pub(crate) fn can_select_column(env: &CatalogEnv, graph: &RoleGraph, relation: Oid, attnum: i16) -> Result<bool> {
    let mask = PrivMask { plain: acl_mode::SELECT, grant: 0 };
    Ok(column_check(env, graph, env.current_user(), relation, attnum, mask)?.unwrap_or(false))
}

// ------------------------------------------------------------------------------------------------
// Object privilege functions
// ------------------------------------------------------------------------------------------------

/// has_table_privilege / has_sequence_privilege. Sequences additionally require a sequence object
/// (42809 `"x" is not a sequence` for other relations).
fn class_privilege(ctx: &CatalogCallCtx, args: &[Datum], words: &[(&str, u32)], sequence: bool) -> Result<Datum> {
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
fn has_any_column(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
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
fn has_column(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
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
type ResolveFn = for<'a, 'b> fn(&'a CatalogEnv, Ref<'b>) -> Result<Option<Owned>>;

fn simple_privilege(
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
/// ACL), because large objects live outside the catalog snapshot. Its second argument is true for the reading
/// privilege, which PostgreSQL checks on the object as the running statement sees it.
///
/// `lo_compat`: the `lo_compat_privileges` setting. PG `has_lo_privilege_id` answers true for any object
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
    let Some((owner, acl)) = find(oid, mask.plain & acl_mode::SELECT != 0)? else {
        return Ok(Datum::Null);
    };
    if lo_compat {
        return Ok(Datum::Bool(true));
    }
    let graph = RoleGraph::build(env.snapshot(), env.database())?;
    let owned = Owned { owner, acl, kind: AclObject::LargeObject, catalog_table: false };
    Ok(Datum::Bool(owned.check(&graph, user, mask)?))
}

fn resolve_schema(env: &CatalogEnv, r: Ref<'_>) -> Result<Option<Owned>> {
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

fn resolve_database(env: &CatalogEnv, r: Ref<'_>) -> Result<Option<Owned>> {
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

fn resolve_function(env: &CatalogEnv, r: Ref<'_>) -> Result<Option<Owned>> {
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

fn resolve_language(env: &CatalogEnv, r: Ref<'_>) -> Result<Option<Owned>> {
    let lang = match r {
        Ref::Name(s) => {
            Some(env.snapshot().language_by_name(s).ok_or_else(|| crate::ext::language_does_not_exist(s))?)
        }
        Ref::Id(o) => env.snapshot().language(o),
    };
    Ok(lang.map(|l| Owned { owner: l.owner, acl: l.acl, kind: AclObject::Language, catalog_table: false }))
}

fn resolve_tablespace(env: &CatalogEnv, r: Ref<'_>) -> Result<Option<Owned>> {
    let snap = env.snapshot();
    let space = match r {
        Ref::Name(s) => Some(snap.tablespace_by_name(s).ok_or_else(|| crate::errors::tablespace_does_not_exist(s))?),
        Ref::Id(o) => snap.tablespace(o),
    };
    Ok(space.map(|t| Owned { owner: t.owner, acl: t.acl.clone(), kind: AclObject::Tablespace, catalog_table: false }))
}

fn resolve_type(env: &CatalogEnv, r: Ref<'_>) -> Result<Option<Owned>> {
    let oid = match r {
        Ref::Name(s) => pgarbor_types::names::parse_type_string(env, s)?.oid,
        Ref::Id(o) => o,
    };
    Ok(owned_type(env.snapshot(), oid))
}

fn resolve_foreign_wrapper(env: &CatalogEnv, r: Ref<'_>) -> Result<Option<Owned>> {
    let snap = env.snapshot();
    let found = match r {
        Ref::Name(s) => Some(snap.foreign_wrapper_by_name(s).ok_or_else(|| crate::ddl::foreign::wrapper_does_not_exist(s))?),
        Ref::Id(o) => snap.foreign_wrapper(o),
    };
    Ok(found.map(|w| Owned { owner: w.owner, acl: w.acl.clone(), kind: AclObject::ForeignDataWrapper, catalog_table: false }))
}

fn resolve_foreign_server(env: &CatalogEnv, r: Ref<'_>) -> Result<Option<Owned>> {
    let snap = env.snapshot();
    let found = match r {
        Ref::Name(s) => Some(snap.foreign_server_by_name(s).ok_or_else(|| crate::ddl::foreign::server_does_not_exist(s))?),
        Ref::Id(o) => snap.foreign_server(o),
    };
    Ok(found.map(|x| Owned { owner: x.owner, acl: x.acl.clone(), kind: AclObject::ForeignServer, catalog_table: false }))
}

/// has_parameter_privilege(name, priv) / (role, name, priv). An unknown parameter is not an error: it has no
/// `pg_parameter_acl` row, so only superusers hold privileges on it.
fn has_parameter(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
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
fn pg_has_role(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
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
fn row_security(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::NullSessionInfo;
    use crate::testing;
    use pgarbor_types::IoConfig;

    fn call_named(env: &CatalogEnv, name: &str, args: &[Datum]) -> Result<Datum> {
        let proc = pgarbor_types::catalog_data::procs_named(name).next().expect("builtin privilege proc");
        let io = IoConfig::default();
        let session = NullSessionInfo;
        let ctx = CatalogCallCtx { env, session: &session, io_config: &io };
        call(&ctx, proc, args)
    }

    fn t(s: &str) -> Datum {
        Datum::Text(s.to_string())
    }

    #[test]
    fn row_security_active_is_false_for_an_unknown_oid() {
        let (_kv, env) = testing::bootstrapped().unwrap();
        for oid in [0, 999_999] {
            assert!(matches!(call_named(&env, "row_security_active", &[Datum::Oid(oid)]), Ok(Datum::Bool(false))));
        }
    }

    #[test]
    fn parse_privs_words_and_grant_option() {
        let m = parse_privs("select, INSERT WITH GRANT OPTION", TABLE_WORDS, false).unwrap();
        assert_eq!(m.plain, acl_mode::SELECT);
        assert_eq!(m.grant, acl_mode::INSERT);
        let m = parse_privs("  update  ", TABLE_WORDS, false).unwrap();
        assert_eq!(m.plain, acl_mode::UPDATE);
        assert_eq!(m.grant, 0);
    }

    #[test]
    fn parse_privs_rejects_unknown_and_empty() {
        let e = parse_privs("foo", TABLE_WORDS, false).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(e.message, "unrecognized privilege type: \"foo\"");
        assert!(parse_privs("", TABLE_WORDS, false).is_err());
        assert!(parse_privs("SELECT,", TABLE_WORDS, false).is_err());
        // Admin option is only a role word.
        assert!(parse_privs("SELECT WITH ADMIN OPTION", TABLE_WORDS, false).is_err());
        assert!(parse_privs("USAGE WITH ADMIN OPTION", ROLE_WORDS, true).unwrap().grant != 0);
    }

    #[test]
    fn parse_privs_alter_system_has_space() {
        let m = parse_privs("alter system, SET", PARAMETER_WORDS, false).unwrap();
        assert_eq!(m.plain, acl_mode::ALTER_SYSTEM | acl_mode::SET);
    }

    #[test]
    fn superuser_owns_builtin_table_privileges() {
        let (_kv, env) = testing::bootstrapped().unwrap();
        assert_eq!(call_named(&env, "has_table_privilege", &[t("pg_class"), t("SELECT")]).unwrap(), Datum::Bool(true));
        assert_eq!(
            call_named(&env, "has_table_privilege", &[t("postgres"), t("pg_class"), t("select, insert")]).unwrap(),
            Datum::Bool(true)
        );
    }

    #[test]
    fn unknown_privilege_word_is_22023() {
        let (_kv, env) = testing::bootstrapped().unwrap();
        let e = call_named(&env, "has_table_privilege", &[t("pg_class"), t("foo")]).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(e.message, "unrecognized privilege type: \"foo\"");
    }

    #[test]
    fn unknown_table_name_is_42p01_and_unknown_oid_is_null() {
        let (_kv, env) = testing::bootstrapped().unwrap();
        let e = call_named(&env, "has_table_privilege", &[t("nosuch"), t("SELECT")]).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::UNDEFINED_TABLE);
        assert_eq!(e.message, "relation \"nosuch\" does not exist");
        assert_eq!(
            call_named(&env, "has_table_privilege", &[Datum::Oid(u32::MAX), t("SELECT")]).unwrap(),
            Datum::Null
        );
    }

    #[test]
    fn unknown_user_name_is_42704() {
        let (_kv, env) = testing::bootstrapped().unwrap();
        let e = call_named(&env, "has_table_privilege", &[t("no_such_role"), t("pg_class"), t("SELECT")]).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::UNDEFINED_OBJECT);
        assert_eq!(e.message, "role \"no_such_role\" does not exist");
    }

    #[test]
    fn public_schema_usage_and_pg_has_role() {
        let (_kv, env) = testing::bootstrapped().unwrap();
        assert_eq!(call_named(&env, "has_schema_privilege", &[t("public"), t("USAGE")]).unwrap(), Datum::Bool(true));
        assert_eq!(
            call_named(&env, "pg_has_role", &[t("postgres"), t("pg_monitor"), t("USAGE")]).unwrap(),
            Datum::Bool(true)
        );
    }

    #[test]
    fn sequence_check_rejects_tables() {
        let (_kv, env) = testing::bootstrapped().unwrap();
        let e = call_named(&env, "has_sequence_privilege", &[t("pg_class"), t("USAGE")]).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::WRONG_OBJECT_TYPE);
        assert_eq!(e.message, "\"pg_class\" is not a sequence");
    }

    #[test]
    fn column_privileges_and_unknown_column() {
        let (_kv, env) = testing::bootstrapped().unwrap();
        assert_eq!(
            call_named(&env, "has_column_privilege", &[t("pg_class"), t("relname"), t("SELECT")]).unwrap(),
            Datum::Bool(true)
        );
        let e = call_named(&env, "has_column_privilege", &[t("pg_class"), t("nosuchcol"), t("SELECT")]).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::UNDEFINED_COLUMN);
        assert_eq!(e.message, "column \"nosuchcol\" of relation \"pg_class\" does not exist");
    }

    #[test]
    fn row_security_is_false_for_relations() {
        let (_kv, env) = testing::bootstrapped().unwrap();
        assert_eq!(call_named(&env, "row_security_active", &[t("pg_class")]).unwrap(), Datum::Bool(false));
    }

    #[test]
    fn parameter_privilege_superuser_only() {
        let (_kv, env) = testing::bootstrapped().unwrap();
        assert_eq!(
            call_named(&env, "has_parameter_privilege", &[t("work_mem"), t("SET")]).unwrap(),
            Datum::Bool(true)
        );
    }

    #[test]
    fn sequence_column_privileges_and_any_column() -> Result<()> {
        use crate::ddl::spec::{CreateSequenceSpec, GrantSpec, GrantTarget, PrivilegeSet, SequenceOptions};
        use crate::model::{ObjectAddress, Persistence};

        let (mut kv, env) = testing::bootstrapped()?;
        let mut seq_oid = 0;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let spec = CreateSequenceSpec {
                namespace: builtin::PUBLIC_NAMESPACE,
                name: "s_priv".into(),
                owner: builtin::BOOTSTRAP_SUPERUSER,
                persistence: Persistence::Permanent,
                options: SequenceOptions::default(),
                owned_by: None,
                if_not_exists: false,
            };
            seq_oid = t.create_sequence(&spec)?.ok_or_else(|| PgError::internal("seq missing"))?;
            t.grant_object_privileges(
                &GrantSpec {
                    target: GrantTarget::Object(ObjectAddress::relation(seq_oid)),
                    privileges: PrivilegeSet::Bits(acl_mode::SELECT),
                    grantees: vec![0],
                    grant_option: false,
                    grantor: builtin::BOOTSTRAP_SUPERUSER,
                    columns: vec![1],
                    cascade: false,
                },
                false,
            )
        })?;
        assert_eq!(
            call_named(&env, "has_column_privilege", &[t("public"), t("s_priv"), t("last_value"), t("SELECT")])?,
            Datum::Bool(true)
        );
        assert_eq!(
            call_named(&env, "has_column_privilege", &[t("public"), t("s_priv"), t("log_cnt"), t("SELECT")])?,
            Datum::Bool(false)
        );
        assert_eq!(
            call_named(&env, "has_column_privilege", &[t("public"), Datum::Oid(seq_oid), Datum::Int2(1), t("SELECT")])?,
            Datum::Bool(true)
        );
        assert_eq!(
            call_named(&env, "has_column_privilege", &[t("public"), Datum::Oid(seq_oid), Datum::Int2(2), t("SELECT")])?,
            Datum::Bool(false)
        );
        assert_eq!(
            call_named(&env, "has_column_privilege", &[t("public"), Datum::Oid(seq_oid), Datum::Int2(4), t("SELECT")])?,
            Datum::Null
        );
        assert_eq!(
            call_named(&env, "has_column_privilege", &[t("public"), Datum::Oid(seq_oid), Datum::Int2(0), t("SELECT")])?,
            Datum::Null
        );
        assert_eq!(
            call_named(&env, "has_column_privilege", &[t("public"), t("s_priv"), t("tableoid"), t("SELECT")])?,
            Datum::Bool(false)
        );
        assert_eq!(
            call_named(&env, "has_column_privilege", &[t("postgres"), t("s_priv"), t("tableoid"), t("SELECT")])?,
            Datum::Bool(true)
        );
        assert_eq!(
            call_named(&env, "has_column_privilege", &[t("public"), Datum::Oid(seq_oid), Datum::Int2(-99), t("SELECT")])?,
            Datum::Null
        );
        assert_eq!(
            call_named(&env, "has_column_privilege", &[t("postgres"), Datum::Oid(seq_oid), Datum::Int2(-99), t("SELECT")])?,
            Datum::Null
        );
        assert_eq!(
            call_named(&env, "has_column_privilege", &[t("public"), t("s_priv"), t("last_value"), t("UPDATE")])?,
            Datum::Bool(false)
        );
        let e = call_named(&env, "has_column_privilege", &[t("public"), t("s_priv"), t("nosuch"), t("SELECT")]).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::UNDEFINED_COLUMN);
        assert_eq!(e.message, "column \"nosuch\" of relation \"s_priv\" does not exist");
        assert_eq!(
            call_named(&env, "has_any_column_privilege", &[t("public"), t("s_priv"), t("SELECT")])?,
            Datum::Bool(true)
        );
        assert_eq!(
            call_named(&env, "has_any_column_privilege", &[t("public"), t("s_priv"), t("UPDATE")])?,
            Datum::Bool(false)
        );
        // Sequence-level SELECT also satisfies column checks on columns without a column ACL.
        let (_, env) = testing::run(&mut kv, &env, |t| {
            t.grant_object_privileges(
                &GrantSpec {
                    target: GrantTarget::Object(ObjectAddress::relation(seq_oid)),
                    privileges: PrivilegeSet::Bits(acl_mode::SELECT),
                    grantees: vec![0],
                    grant_option: false,
                    grantor: builtin::BOOTSTRAP_SUPERUSER,
                    columns: Vec::new(),
                    cascade: false,
                },
                false,
            )
        })?;
        assert_eq!(
            call_named(&env, "has_column_privilege", &[t("public"), t("s_priv"), t("log_cnt"), t("SELECT")])?,
            Datum::Bool(true)
        );
        assert_eq!(
            call_named(&env, "has_column_privilege", &[t("public"), t("s_priv"), t("tableoid"), t("SELECT")])?,
            Datum::Bool(true)
        );
        Ok(())
    }

    #[test]
    fn index_system_column_privilege_is_null() -> Result<()> {
        use crate::ddl::spec::{ColumnSpec, ConstraintSpec, ConstraintSpecKind, CreateTableSpec};
        use crate::model::{Persistence, RelKind};
        use pgarbor_types::TypeId;

        let (mut kv, env) = testing::bootstrapped()?;
        let mut created = None;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let mut id = ColumnSpec::new("id", TypeId::new(23, -1));
            id.not_null = Some(None);
            let spec = CreateTableSpec {
                namespace: builtin::PUBLIC_NAMESPACE,
                name: "t_chk".into(),
                owner: builtin::BOOTSTRAP_SUPERUSER,
                kind: RelKind::Table,
                persistence: Persistence::Permanent,
                columns: vec![id],
                constraints: vec![ConstraintSpec::new(ConstraintSpecKind::PrimaryKey {
                    columns: vec!["id".into()],
                    include: Vec::new(),
                })],
                options: Vec::new(),
                if_not_exists: false,
                inherits: Vec::new(),
                extra: Default::default(),
            };
            created = t.create_table(&spec)?;
            Ok(())
        })?;
        let table = created.ok_or_else(|| PgError::internal("table missing"))?.table;
        let idx = env.snapshot().primary_key(table).ok_or_else(|| PgError::internal("pk missing"))?.index;
        assert_eq!(
            call_named(&env, "has_column_privilege", &[t("postgres"), Datum::Oid(idx), Datum::Int2(-6), t("SELECT")])?,
            Datum::Null
        );
        assert_eq!(
            call_named(&env, "has_column_privilege", &[t("postgres"), Datum::Oid(idx), Datum::Int2(-1), t("SELECT")])?,
            Datum::Null
        );
        assert_eq!(
            call_named(&env, "has_column_privilege", &[t("postgres"), Datum::Oid(idx), Datum::Int2(1), t("SELECT")])?,
            Datum::Null
        );
        Ok(())
    }

    #[test]
    fn sequence_system_column_grant_not_in_has_any_column() -> Result<()> {
        use crate::ddl::spec::{CreateSequenceSpec, GrantSpec, GrantTarget, PrivilegeSet, SequenceOptions};
        use crate::model::{ObjectAddress, Persistence};

        let (mut kv, env) = testing::bootstrapped()?;
        let mut seq_oid = 0;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let spec = CreateSequenceSpec {
                namespace: builtin::PUBLIC_NAMESPACE,
                name: "s_syscol".into(),
                owner: builtin::BOOTSTRAP_SUPERUSER,
                persistence: Persistence::Permanent,
                options: SequenceOptions::default(),
                owned_by: None,
                if_not_exists: false,
            };
            seq_oid = t.create_sequence(&spec)?.ok_or_else(|| PgError::internal("seq missing"))?;
            t.grant_object_privileges(
                &GrantSpec {
                    target: GrantTarget::Object(ObjectAddress::relation(seq_oid)),
                    privileges: PrivilegeSet::Bits(acl_mode::SELECT),
                    grantees: vec![0],
                    grant_option: false,
                    grantor: builtin::BOOTSTRAP_SUPERUSER,
                    columns: vec![-6],
                    cascade: false,
                },
                false,
            )
        })?;
        assert_eq!(
            call_named(&env, "has_column_privilege", &[t("public"), t("s_syscol"), t("tableoid"), t("SELECT")])?,
            Datum::Bool(true)
        );
        assert_eq!(
            call_named(&env, "has_column_privilege", &[t("public"), t("s_syscol"), t("last_value"), t("SELECT")])?,
            Datum::Bool(false)
        );
        assert_eq!(
            call_named(&env, "has_any_column_privilege", &[t("public"), t("s_syscol"), t("SELECT")])?,
            Datum::Bool(false)
        );
        Ok(())
    }
}
