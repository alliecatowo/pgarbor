//! ALTER for everything but table columns/constraints (SQL-34): schemas, functions, types, domains,
//! sequences, roles, databases, materialized views, ownership and schema moves (SQL-34).
//! PG references: `alter.c` (`ExecRenameStmt`, `ExecAlterObjectSchemaStmt`, `ExecAlterOwnerStmt`),
//! `sequence.c` (`AlterSequence`, `init_params`), `typecmds.c` (`AlterEnum`, `AlterDomain*`),
//! `user.c` (`AlterRole`, `AlterRoleSet`), `dbcommands.c`, `functioncmds.c` (`AlterFunction`),
//! `schemacmds.c`.
//!
//! Every function returns `BoundStatement::Alter(Box<AlterAction>)` (one variant per `CatalogTxn`
//! method, see `ir::stmt::AlterAction`) or a `Noop` with the PG notice for `IF EXISTS` on a missing object
//! (`relation "x" does not exist, skipping`, `schema "x" does not exist, skipping`, ...; severity
//! NOTICE, SQLSTATE 00000; use `pgarbor_catalog::errors` constructors when present).
//!
//! | Entry point | Statements |
//! |---|---|
//! | [`bind_alter_schema`] | `ALTER SCHEMA s RENAME TO t` -> `RenameSchema`; `OWNER TO r` -> `SchemaOwner` |
//! | [`bind_alter_type`] | `ALTER TYPE t RENAME TO`, `OWNER TO`, `SET SCHEMA`, `ADD VALUE [IF NOT EXISTS] 'v' [BEFORE|AFTER 'w']` -> `AddEnumValue { position: EnumPosition }`, `RENAME VALUE 'a' TO 'b'` -> `RenameEnumValue`; composite `ADD/DROP/ALTER ATTRIBUTE` -> `AlterTable` command list with `keyword = Type` (ddl_alter column machinery) |
//! | [`bind_alter_role`] | `ALTER ROLE|USER r WITH options` -> `Role{changes: RoleChanges}` (SUPERUSER, CREATEDB, CREATEROLE, INHERIT, LOGIN, REPLICATION, BYPASSRLS, CONNECTION LIMIT n, [ENCRYPTED] PASSWORD 'x'|NULL, VALID UNTIL 'ts' parsed with `io::input` as timestamptz -> µs); `RENAME TO` -> `RenameRole`; `SET guc = v|TO DEFAULT|FROM CURRENT`, `RESET guc` -> `RoleConfig`; `IN DATABASE` 0A000 |
//! | extras: [`bind_alter_sequence`] | `ALTER SEQUENCE [IF EXISTS] s <options>` -> `Sequence{options: SequenceOptions, owned_by}` (value range checks as `CREATE SEQUENCE`: 22023 `MINVALUE (5) must be less than MAXVALUE (3)`, `START value (0) cannot be less than MINVALUE (1)`, `RESTART value (0) cannot be less than MINVALUE (1)`, `INCREMENT must not be zero`; `AS type` changes bounds); `RENAME TO`/`OWNER TO`/`SET SCHEMA`/`SET LOGGED|UNLOGGED` -> relation actions with `keyword = Sequence`; `OWNED BY t.c|NONE` (42809 `sequence must be in same schema as table it is linked to`, 55000 `sequence must have same owner as table it is linked to`) |
//! | extras: [`bind_alter_domain`] | `ALTER DOMAIN d SET DEFAULT e|DROP DEFAULT|SET NOT NULL|DROP NOT NULL|ADD CONSTRAINT c CHECK (..) [NOT VALID]|DROP CONSTRAINT [IF EXISTS] c|RENAME CONSTRAINT|VALIDATE CONSTRAINT|RENAME TO|OWNER TO|SET SCHEMA` -> the matching `AlterAction::Domain*` |
//! | extras: [`bind_alter_database`] | `ALTER DATABASE d RENAME TO|OWNER TO|WITH (ALLOW_CONNECTIONS, CONNECTION LIMIT, IS_TEMPLATE)|SET guc|SET guc FROM CURRENT|RESET guc|RESET ALL|SET TABLESPACE t` -> `RenameDatabase`/`DatabaseOwner`/`DatabaseOptions`/`DatabaseConfig`/`DatabaseRefreshCollation`/`DatabaseTablespace` |
//! | extras: [`bind_alter_matview`] | `ALTER MATERIALIZED VIEW m RENAME TO|SET SCHEMA|OWNER TO|RENAME COLUMN` |
//!
//! Role references (`OWNER TO r`, `CURRENT_USER`, `SESSION_USER`, `CURRENT_ROLE`) resolve with
//! `env.role_oid(name)` (42704 `role "x" does not exist`); permission checks are the catalog's.
//! Name resolution of the altered object uses `env.lookup_class` / `lookup_type` / schema lookup with
//! the exact PG error texts (`relation "s" does not exist` 42P01, `type "t" does not exist` 42704,
//! `schema "s" does not exist` 3F000, `sequence "s" does not exist`? -> 42P01 `relation`).
use crate::extra_stmt::LargeObjectAction;
use crate::ir::LargeObjectChange;
use pgarbor_catalog::ddl::spec::DomainConstraintSpec;
use pgarbor_catalog::ddl::typedef::EnumPosition;
use pgarbor_catalog::model::{RelKind, TypeDef};
use pgarbor_catalog::snapshot::{ClassRef, UserTypeRef};
use pgarbor_catalog::{errors, CatalogEnv, StoredExpr};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::{oids, TypeId};
use sqlparser::ast::{
    AlterSchemaOperation, AlterTypeAddValuePosition, AlterTypeOperation, AlterTypeRename, Expr, Ident, ObjectName,
    Owner, Statement,
};

use super::context::{Binder, ExprCtx};
use super::stored;
use crate::diag;
use crate::extra_stmt::{AlterDomainAction, AlterMatViewAction};
use crate::ir::{AlterAction, AlterRelKeyword, AlterTableCmd, BoundAlterTable, BoundExpr, BoundStatement};
use crate::names::QualName;

#[path = "ddl_alter_other_rel.rs"]
mod rel;
#[path = "ddl_alter_other_role.rs"]
mod role;
#[cfg(test)]
#[path = "ddl_alter_other_tests.rs"]
mod tests;

pub(super) use rel::compression_code;
pub use rel::{bind_alter_matview, bind_alter_matview_cmds, bind_alter_sequence};
pub use role::{
    bind_alter_all_in_tablespace, bind_alter_database, bind_alter_role, bind_alter_role_options,
    bind_alter_role_setting, bind_rename_group, bind_tablespace,
};

/// `Statement::AlterSchema`.
pub fn bind_alter_schema(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    let env = b.env;
    let (name, if_exists, operations) = match stmt {
        Statement::AlterSchema(s) => (&s.name, s.if_exists, &s.operations),
        _ => return Err(internal_wrong_stmt("bind_alter_schema")),
    };
    let qn = bind_name(b, name)?;
    if qn.schema.is_some() {
        return Err(diag::syntax_error_near(&qn.display(), qn.pos));
    }
    let schema_name = qn.name.clone();
    // PG resolves the new owner before it looks the schema up, so a missing role is reported first.
    let owner_first = match operations.as_slice() {
        [AlterSchemaOperation::OwnerTo { owner }] => Some(owner_role(b, owner)?),
        _ => None,
    };
    if env.lookup_namespace(&schema_name).is_none() {
        if if_exists {
            return Ok(noop("ALTER SCHEMA", errors::schema_does_not_exist_skipping(&schema_name)));
        }
        return Err(errors::schema_does_not_exist(&schema_name));
    }
    let op = match operations.as_slice() {
        [op] => op,
        [_, second, ..] => return Err(diag::syntax_error_near(alter_schema_op_keyword(second), None)),
        [] => return Err(PgError::syntax("syntax error at end of input", None)),
    };
    match op {
        AlterSchemaOperation::Rename { name: new_name } => {
            let nq = bind_name(b, new_name)?;
            if nq.schema.is_some() {
                return Err(diag::syntax_error_near(&nq.display(), nq.pos));
            }
            if nq.name.starts_with("pg_") {
                return Err(errors::reserved_schema_name(&nq.name));
            }
            Ok(alter(AlterAction::RenameSchema { old: schema_name, new: nq.name }))
        }
        AlterSchemaOperation::OwnerTo { .. } => {
            let Some(new_owner) = owner_first else {
                return Err(PgError::internal("ALTER SCHEMA OWNER TO without its resolved owner"));
            };
            Ok(alter(AlterAction::SchemaOwner { name: schema_name, new_owner }))
        }
        AlterSchemaOperation::SetDefaultCollate { .. } | AlterSchemaOperation::SetOptionsParens { .. } => {
            Err(diag::syntax_error_near("SET", None))
        }
        AlterSchemaOperation::AddReplica { .. } => Err(diag::syntax_error_near("ADD", None)),
        AlterSchemaOperation::DropReplica { .. } => Err(diag::syntax_error_near("DROP", None)),
    }
}

/// `Statement::AlterType`.
pub fn bind_alter_type(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    let env = b.env;
    let at = match stmt {
        Statement::AlterType(at) => at,
        _ => return Err(internal_wrong_stmt("bind_alter_type")),
    };
    let qn = bind_name(b, &at.name)?;
    let ty = env
        .lookup_type(qn.schema_str(), &qn.name)?
        .ok_or_else(|| errors::type_does_not_exist(&qn.display()))?;
    let target = classify_alter_type(env, ty, &qn.display())?;

    match &at.operation {
        AlterTypeOperation::Rename(AlterTypeRename { new_name }) => {
            let nn = b.ident(new_name);
            match target {
                AlterTypeTarget::Composite(rel) => {
                    Ok(alter(AlterAction::RenameRelation { rel, new_name: nn, keyword: AlterRelKeyword::Type }))
                }
                AlterTypeTarget::Enum | AlterTypeTarget::Domain | AlterTypeTarget::Plain => {
                    Ok(alter(AlterAction::RenameType { ty, new_name: nn }))
                }
            }
        }
        AlterTypeOperation::AddValue(av) => {
            if !matches!(target, AlterTypeTarget::Enum) {
                return Err(errors::not_an_enum(&qn.display()));
            }
            // Enum labels are string literals: they are never case-folded.
            let position = match &av.position {
                None => EnumPosition::Append,
                Some(AlterTypeAddValuePosition::Before(id)) => EnumPosition::Before(id.value.clone()),
                Some(AlterTypeAddValuePosition::After(id)) => EnumPosition::After(id.value.clone()),
            };
            Ok(alter(AlterAction::AddEnumValue {
                ty,
                label: av.value.value.clone(),
                position,
                if_not_exists: av.if_not_exists,
            }))
        }
        AlterTypeOperation::RenameValue(rv) => {
            if !matches!(target, AlterTypeTarget::Enum) {
                return Err(errors::not_an_enum(&qn.display()));
            }
            Ok(alter(AlterAction::RenameEnumValue { ty, old: rv.from.value.clone(), new: rv.to.value.clone() }))
        }
    }
}

/// `ExtraStatement::AlterDomain`.
pub fn bind_alter_domain(b: &mut Binder, name: &ObjectName, action: &AlterDomainAction) -> Result<BoundStatement> {
    let env = b.env;
    let qn = bind_name(b, name)?;
    let ty = env
        .lookup_type(qn.schema_str(), &qn.name)?
        .ok_or_else(|| errors::type_does_not_exist(&qn.display()))?;
    let base = domain_base(env, ty, &qn.display())?;
    let value_col = [("value".to_string(), base)];

    match action {
        AlterDomainAction::SetDefault(e) => {
            let (_bound, stored_default) =
                bind_domain_expr(b, &qn.name, e, ExprCtx::column_default(), Some(base), &[])?;
            Ok(alter(AlterAction::DomainDefault { domain: ty, default: Some(stored_default) }))
        }
        AlterDomainAction::DropDefault => Ok(alter(AlterAction::DomainDefault { domain: ty, default: None })),
        AlterDomainAction::SetNotNull => Ok(alter(AlterAction::DomainNotNull { domain: ty, set: true, name: None })),
        AlterDomainAction::AddNotNull { name } => {
            let name = name.as_ref().map(|n| b.ident(n));
            Ok(alter(AlterAction::DomainNotNull { domain: ty, set: true, name }))
        }
        AlterDomainAction::DropNotNull => Ok(alter(AlterAction::DomainNotNull { domain: ty, set: false, name: None })),
        AlterDomainAction::AddCheck { name: cname, expr, not_valid } => {
            let check_name = cname.as_ref().map(|id| b.ident(id));
            // Like CREATE DOMAIN, ADD CHECK is cooked without source text: no error position.
            let (bound, mut stored_check) = bind_domain_expr(b, &qn.name, expr, ExprCtx::check(), None, &value_col)
                .map_err(|mut err| {
                    err.position = None;
                    err
                })?;
            if bound.ty.oid != oids::BOOL {
                let actual = b.type_name(bound.ty);
                return Err(diag::not_boolean("CHECK", &actual, None));
            }
            stored_check.sql = stored::deparse_domain_check(b.env, &bound, crate::deparse::DeparseOptions::default())?;
            Ok(alter(AlterAction::AddDomainConstraint {
                domain: ty,
                spec: DomainConstraintSpec { name: check_name, expr: stored_check, not_valid: *not_valid },
            }))
        }
        AlterDomainAction::DropConstraint { name: cname, if_exists, cascade } => {
            let n = b.ident(cname);
            Ok(alter(AlterAction::DropDomainConstraint {
                domain: ty,
                name: n,
                missing_ok: *if_exists,
                cascade: *cascade,
            }))
        }
        AlterDomainAction::RenameConstraint { old, new } => {
            let o = b.ident(old);
            let n = b.ident(new);
            Ok(alter(AlterAction::RenameDomainConstraint { domain: ty, old: o, new: n }))
        }
        AlterDomainAction::ValidateConstraint(id) => {
            let n = b.ident(id);
            Ok(alter(AlterAction::ValidateDomainConstraint { domain: ty, name: n }))
        }
        AlterDomainAction::RenameTo(id) => {
            let new_name = b.ident(id);
            Ok(domain_tagged(AlterAction::RenameType { ty, new_name }))
        }
        AlterDomainAction::OwnerTo(id) => {
            let new_owner = ident_role(b, id)?;
            Ok(domain_tagged(AlterAction::TypeOwner { ty, new_owner }))
        }
        AlterDomainAction::SetSchema(id) => {
            let s = b.ident(id);
            let new_schema = env.explicit_namespace_oid(&s)?;
            Ok(alter(AlterAction::SetDomainSchema { ty, new_schema }))
        }
    }
}

/// Reports `ALTER DOMAIN` as the command tag for a rename or owner change on a domain (PG reports the
/// object kind, not `ALTER TYPE`). The action itself is the shared type action.
fn domain_tagged(inner: AlterAction) -> BoundStatement {
    alter(AlterAction::Routine { tag: "ALTER DOMAIN", inner: Box::new(inner) })
}

/// `ExtraStatement::AlterTypeSetSchema`: `ALTER TYPE name SET SCHEMA new` for enums, domains and
/// composite types (PG `AlterObjectNamespace_internal`). The type is resolved first (42704), then the
/// target schema (3F000), as `ALTER DOMAIN ... SET SCHEMA` does.
pub fn bind_alter_type_set_schema(b: &mut Binder, name: &ObjectName, schema: &Ident) -> Result<BoundStatement> {
    let env = b.env;
    let qn = bind_name(b, name)?;
    let ty = env
        .lookup_type(qn.schema_str(), &qn.name)?
        .ok_or_else(|| errors::type_does_not_exist(&qn.display()))?;
    classify_alter_type(env, ty, &qn.display())?;
    let s = b.ident(schema);
    let new_schema = env.explicit_namespace_oid(&s)?;
    Ok(alter(AlterAction::SetTypeSchema { ty, new_schema }))
}

/// `ExtraStatement::AlterTypeOwner`: `ALTER TYPE name OWNER TO role` for enums, domains and composite
/// types (PG `ExecAlterOwnerStmt`: the role is resolved first, then the type).
pub fn bind_alter_type_owner(b: &mut Binder, name: &ObjectName, role: &Ident) -> Result<BoundStatement> {
    let env = b.env;
    let new_owner = ident_role(b, role)?;
    let qn = bind_name(b, name)?;
    let ty = env
        .lookup_type(qn.schema_str(), &qn.name)?
        .ok_or_else(|| errors::type_does_not_exist(&qn.display()))?;
    classify_alter_type(env, ty, &qn.display())?;
    // A multirange type changes owner only along with its range type.
    let snap = env.snapshot();
    if let Some(UserTypeRef::Type(t)) = snap.user_type(ty)
        && let Some(TypeDef::Multirange { range, .. }) = snap.type_obj(t).map(|o| &o.def) {
            return Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("cannot alter multirange type {}", pgarbor_types::names::display_name(env, ty)),
            )
            .with_hint(format!(
                "You can alter type {}, which will alter the multirange type as well.",
                pgarbor_types::names::display_name(env, *range)
            )));
        }
    Ok(alter(AlterAction::TypeOwner { ty, new_owner }))
}

/// PG `oidparse` of a `NumericOnly` constant: an integer wraps into the OID range (`-1` names
/// 4294967295), anything wider is read by the OID input function.
pub(super) fn parse_oid(oid: &str) -> Result<u32> {
    Ok(match oid.parse::<i32>() {
        Ok(v) => v as u32,
        Err(_) if !oid.bytes().all(|c| c.is_ascii_digit() || c == b'+' || c == b'-') => {
            return Err(PgError::new(
                SqlState::INVALID_TEXT_REPRESENTATION,
                format!("invalid input syntax for type oid: \"{oid}\""),
            ));
        }
        Err(_) => oid.parse::<u32>().map_err(|_| {
            PgError::new(
                SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                format!("value \"{oid}\" is out of range for type oid"),
            )
        })?,
    })
}

/// `ExtraStatement::LargeObject`.
pub fn bind_large_object(b: &mut Binder, oid: &str, action: &LargeObjectAction) -> Result<BoundStatement> {
    let oid = parse_oid(oid)?;
    let change = match action {
        LargeObjectAction::Comment(text) => {
            LargeObjectChange::Comment(text.clone().filter(|s| !s.is_empty()))
        }
        LargeObjectAction::OwnerTo(role) => LargeObjectChange::Owner(ident_role(b, role)?),
    };
    Ok(BoundStatement::LargeObject { oid, change })
}

/// `ExtraStatement::AlterTableSetSchema`: `ALTER TABLE [IF EXISTS] [ONLY] t SET SCHEMA s`. It takes any
/// relation but a composite type (PG `RangeVarCallbackForAlterRelation`); the catalog refuses indexes.
pub fn bind_alter_table_set_schema(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    schema: &Ident,
) -> Result<BoundStatement> {
    let env = b.env;
    let qn = bind_name(b, name)?;
    let rel_schema = qn.schema_str();
    let rel = match super::ddl_alter::alter_target(b, &qn)? {
        Some((_, RelKind::CompositeType)) => {
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is a composite type", qn.name))
                .with_hint("Use ALTER TYPE instead."))
        }
        Some((oid, _)) => oid,
        None if if_exists => {
            return Ok(noop("ALTER TABLE", errors::kind_does_not_exist_skipping("relation", None, &qn.name)))
        }
        None => return Err(env.missing_relation(rel_schema, &qn.name)),
    };
    let s = b.ident(schema);
    let new_schema = env.explicit_namespace_oid(&s)?;
    Ok(alter(AlterAction::SetRelationSchema { rel, new_schema, keyword: AlterRelKeyword::Table }))
}

/// `ExtraStatement::AlterViewOwner`: `ALTER VIEW [IF EXISTS] v OWNER TO role`. A non-view relation is
/// 42809 `"x" is not a view`.
pub fn bind_alter_view_owner(b: &mut Binder, if_exists: bool, name: &ObjectName, role: &Ident) -> Result<BoundStatement> {
    let env = b.env;
    let qn = bind_name(b, name)?;
    let schema = qn.schema_str();
    let rel = match env.lookup_class(schema, &qn.name)? {
        Some(ClassRef::Relation(oid)) => {
            let r = env.snapshot().relation(oid).ok_or_else(|| errors::cache_lookup_failed("relation", oid))?;
            if !matches!(r.kind, RelKind::View) {
                return Err(errors::not_a(&qn.name, "view"));
            }
            oid
        }
        Some(_) => return Err(errors::not_a(&qn.name, "view")),
        None if if_exists => {
            return Ok(noop("ALTER VIEW", errors::kind_does_not_exist_skipping("relation", None, &qn.name)))
        }
        None => return Err(env.missing_relation(schema, &qn.name)),
    };
    let new_owner = ident_role(b, role)?;
    Ok(alter(AlterAction::RelationOwner { rel, new_owner, keyword: AlterRelKeyword::View }))
}

/// `ExtraStatement::AlterViewRename`: `ALTER VIEW [IF EXISTS] v RENAME TO n` / `RENAME [COLUMN] a TO b`.
/// A non-view relation is 42809 `"x" is not a view`.
pub fn bind_alter_view_rename(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    action: &AlterMatViewAction,
) -> Result<BoundStatement> {
    let env = b.env;
    let qn = bind_name(b, name)?;
    let schema = qn.schema_str();
    let rel = match env.lookup_class(schema, &qn.name)? {
        Some(ClassRef::Relation(oid)) => {
            let r = env.snapshot().relation(oid).ok_or_else(|| errors::cache_lookup_failed("relation", oid))?;
            if !matches!(r.kind, RelKind::View) {
                return Err(errors::not_a(&qn.name, "view"));
            }
            oid
        }
        Some(_) => return Err(errors::not_a(&qn.name, "view")),
        None if if_exists => {
            return Ok(noop("ALTER VIEW", errors::kind_does_not_exist_skipping("relation", None, &qn.name)))
        }
        None => return Err(env.missing_relation(schema, &qn.name)),
    };
    let keyword = AlterRelKeyword::View;
    match action {
        AlterMatViewAction::RenameTo(id) => {
            let new_name = b.ident(id);
            Ok(alter(AlterAction::RenameRelation { rel, new_name, keyword }))
        }
        AlterMatViewAction::RenameColumn { old, new } => {
            let o = b.ident(old);
            let n = b.ident(new);
            Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable {
                relation: rel,
                keyword,
                commands: vec![AlterTableCmd::RenameColumn { old: o, new: n }],
                only: false,
            })))
        }
        AlterMatViewAction::SetSchema(id) => {
            let s = b.ident(id);
            let new_schema = env.explicit_namespace_oid(&s)?;
            Ok(alter(AlterAction::SetRelationSchema { rel, new_schema, keyword }))
        }
        AlterMatViewAction::OwnerTo(_) => {
            Err(PgError::internal("bind_alter_view_rename: unexpected OwnerTo action"))
        }
    }
}

/// `ExtraStatement::AlterTypeRenameAttribute`: `ALTER TYPE t RENAME ATTRIBUTE a TO b [CASCADE]`. PG
/// looks `t` up as a relation, so an enum or domain is 42P01; a relation that is not a composite
/// type is 42809. Typed tables of the type need CASCADE, and the executor renames their column too.
pub fn bind_alter_type_rename_attribute(
    b: &mut Binder,
    name: &ObjectName,
    old: &Ident,
    new: &Ident,
    cascade: bool,
) -> Result<BoundStatement> {
    let env = b.env;
    let qn = bind_name(b, name)?;
    let schema = qn.schema_str();
    let rel = match env.lookup_class(schema, &qn.name)? {
        Some(ClassRef::Relation(oid)) => {
            let r = env.snapshot().relation(oid).ok_or_else(|| errors::cache_lookup_failed("relation", oid))?;
            if !matches!(r.kind, RelKind::CompositeType) {
                return Err(errors::not_a(&qn.name, "composite type"));
            }
            oid
        }
        Some(_) => return Err(errors::not_a(&qn.name, "composite type")),
        None => return Err(env.missing_relation(schema, &qn.name)),
    };
    super::ddl_alter::check_typed_tables(b, rel, &qn.name, cascade)?;
    let o = b.ident(old);
    let n = b.ident(new);
    Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable {
        relation: rel,
        keyword: AlterRelKeyword::Type,
        commands: vec![AlterTableCmd::RenameColumn { old: o, new: n }],
        only: false,
    })))
}

// ---------------------------------------------------------------------------------------------
// Private helpers
// ---------------------------------------------------------------------------------------------

/// Kind of object an `ALTER TYPE` names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AlterTypeTarget {
    Enum,
    Domain,
    /// Base, shell, range or multirange type.
    Plain,
    /// Composite type; payload = the pg_class OID of its relation.
    Composite(Oid),
}

/// `PgError` for a statement variant the dispatcher routed here by mistake (binder bug, XX000).
fn internal_wrong_stmt(fname: &str) -> PgError {
    PgError::internal(format!("{fname}: unexpected statement variant"))
}

/// Explicit "not supported by PGArbor yet" (0A000) for syntax this binder does not implement.
fn unsupported(what: &str) -> PgError {
    PgError::unimplemented("SQL-34", what)
}

/// Keyword reported in `syntax error at or near "..."` for non-PG `ALTER SCHEMA` operations.
fn alter_schema_op_keyword(op: &AlterSchemaOperation) -> &'static str {
    match op {
        AlterSchemaOperation::Rename { .. } => "RENAME",
        AlterSchemaOperation::OwnerTo { .. } => "OWNER",
        AlterSchemaOperation::SetDefaultCollate { .. } | AlterSchemaOperation::SetOptionsParens { .. } => "SET",
        AlterSchemaOperation::AddReplica { .. } => "ADD",
        AlterSchemaOperation::DropReplica { .. } => "DROP",
    }
}

fn alter(action: AlterAction) -> BoundStatement {
    BoundStatement::Alter(Box::new(action))
}

fn noop(tag: &str, notice: PgError) -> BoundStatement {
    BoundStatement::Noop { tag: tag.to_string(), notices: vec![notice] }
}

/// Resolve an object name, rejecting a catalog part that is not the connected database (0A000).
fn bind_name(b: &mut Binder, name: &ObjectName) -> Result<QualName> {
    let qn = b.qual(name)?;
    if let Some(cat) = &qn.catalog
        && cat != &b.ctx.session.database {
            return Err(diag::cross_database(&format!("{}.{}", cat, qn.display()), qn.pos));
        }
    Ok(qn)
}

/// `OWNER TO` target: a role name, or CURRENT_USER / CURRENT_ROLE / SESSION_USER.
fn owner_role(b: &mut Binder, owner: &Owner) -> Result<Oid> {
    match owner {
        Owner::Ident(id) => ident_role(b, id),
        Owner::CurrentRole | Owner::CurrentUser => Ok(b.env.current_user()),
        Owner::SessionUser => Ok(b.env.session_user()),
    }
}

/// `OWNER TO` role identifier: unquoted `CURRENT_USER` / `CURRENT_ROLE` / `SESSION_USER` are the
/// session's roles (PG `RoleSpec`); anything else is a role name (42704 when it does not exist).
pub(super) fn ident_role(b: &mut Binder, id: &Ident) -> Result<Oid> {
    if id.quote_style.is_none() {
        match id.value.to_ascii_lowercase().as_str() {
            "current_user" | "current_role" => return Ok(b.env.current_user()),
            "session_user" => return Ok(b.env.session_user()),
            _ => {}
        }
    }
    let n = b.ident(id);
    b.env.role_oid(&n)
}

/// Dependency-free output of `bind_domain_expr`: bound + stored forms.
fn bind_domain_expr(
    b: &mut Binder,
    domain: &str,
    e: &Expr,
    ec: ExprCtx,
    target: Option<TypeId>,
    cols: &[(String, TypeId)],
) -> Result<(BoundExpr, StoredExpr)> {
    stored::table_expr_scope(b, domain, cols)?;
    let mut refs: Vec<i16> = Vec::new();
    let res = stored::bind_ddl_expr(b, e, ec, target, None, &mut refs, &|_: i16| Some("value".to_string()));
    b.scopes.pop();
    res
}

/// Base type of a domain (42809 `x is not a domain` otherwise).
fn domain_base(env: &CatalogEnv, ty: Oid, name: &str) -> Result<TypeId> {
    let snap = env.snapshot();
    if let Some(UserTypeRef::Type(t)) = snap.user_type(ty)
        && let Some(obj) = snap.type_obj(t)
            && let TypeDef::Domain { base, .. } = &obj.def {
                return Ok(*base);
            }
    Err(errors::not_a_domain(name))
}

/// Classify the target of ALTER TYPE (PG `RenameType` / `AlterEnum` checks).
fn classify_alter_type(env: &CatalogEnv, ty: Oid, name: &str) -> Result<AlterTypeTarget> {
    let snap = env.snapshot();
    match snap.user_type(ty) {
        Some(UserTypeRef::Type(t)) => {
            let obj = snap.type_obj(t).ok_or_else(|| errors::cache_lookup_failed("type", t))?;
            match &obj.def {
                TypeDef::Enum { .. } => Ok(AlterTypeTarget::Enum),
                TypeDef::Domain { .. } => Ok(AlterTypeTarget::Domain),
                TypeDef::Shell | TypeDef::Base(_) | TypeDef::Range(_) | TypeDef::Multirange { .. } => {
                    Ok(AlterTypeTarget::Plain)
                }
            }
        }
        Some(UserTypeRef::RowType(rel)) => {
            let r = snap.relation(rel).ok_or_else(|| errors::cache_lookup_failed("relation", rel))?;
            if matches!(r.kind, RelKind::CompositeType) {
                Ok(AlterTypeTarget::Composite(rel))
            } else {
                Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("{name} is a table's row type"))
                    .with_hint("Use ALTER TABLE instead."))
            }
        }
        Some(UserTypeRef::TypeArray(elem)) => Err(array_alter_error(env, name, elem)),
        Some(UserTypeRef::RowTypeArray(rel)) => {
            let r = snap.relation(rel).ok_or_else(|| errors::cache_lookup_failed("relation", rel))?;
            Err(array_alter_error(env, name, r.rowtype))
        }
        None => Err(errors::cannot_rename_system_object(name)),
    }
}

fn array_alter_error(env: &CatalogEnv, array_name: &str, elem: Oid) -> PgError {
    PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("cannot alter array type {array_name}")).with_hint(format!(
        "You can alter type {}, which will alter the array type as well.",
        pgarbor_types::names::display_name(env, elem)
    ))
}

/// PG `errdetail_relkind_not_supported` wording (plural form) for a relation kind.
fn rel_kind_plural(kind: &RelKind) -> &'static str {
    match kind {
        RelKind::Table => "tables",
        RelKind::Index => "indexes",
        RelKind::Sequence => "sequences",
        RelKind::View => "views",
        RelKind::MatView => "materialized views",
        RelKind::CompositeType => "composite types",
        RelKind::ForeignTable => "foreign tables",
        RelKind::PartitionedTable => "partitioned tables",
        RelKind::PartitionedIndex => "partitioned indexes",
        RelKind::Toast => "TOAST tables",
    }
}
