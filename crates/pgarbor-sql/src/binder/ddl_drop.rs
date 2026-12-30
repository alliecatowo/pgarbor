//! DROP, TRUNCATE, COMMENT ON, DROP OWNED, REASSIGN OWNED, DROP DATABASE (SQL-38).
//! PG references: `dropcmds.c` (`RemoveObjects`, `owningrel_does_not_exist_skipping`,
//! `does_not_exist_skipping` — the NOTICE texts), `tablecmds.c` (`ExecuteTruncate`, `truncate_check_rel`),
//! `comment.c` (`CommentObject`), `user.c` (`DropOwnedObjects`, `ReassignOwnedObjects`),
//! `dbcommands.c` (`dropdb`), `gram.y` (`DropStmt`).
//!
//! **DROP carries NAMES, not OIDs** (`BoundDrop { kind, targets: Vec<DropTarget>, if_exists, cascade, concurrently: false }`):
//! the catalog's `CatalogTxn::drop_by_names` resolves them because NOTICE/ERROR wording depends on the
//! lookup outcome. The binder only converts syntax:
//! * `Statement::Drop { object_type, if_exists, names, cascade, restrict, purge, temporary, table }`:
//!   `ObjectType::Table|View|MaterializedView|Index|Sequence|Type|Schema|Role|User|Database|...` ->
//!   `DropKind` (`User` -> `Role`; `Database` -> `BoundStatement::DropDatabase`; `Collation|Stage|Stream|
//!   Warehouse|...` -> 42601/0A000 as appropriate; `PURGE`, `TEMPORARY` 42601). `CASCADE` + `RESTRICT`
//!   together: 42601. Targets: `DropTarget { schema, name, special_role: false, args: None }` via `Binder::qual`
//!   (3-part names with the wrong database 0A000 `cross-database references are not implemented`).
//!   `DROP INDEX CONCURRENTLY` flag ignored. `DROP TABLE a, b` -> two targets.
//! * `DropFunction { if_exists, func_desc: Vec<FunctionDesc>, drop_behavior }`, `DropProcedure`,
//!   `DropDomain { if_exists, name, drop_behavior }`: functions/procedures carry `args: Some(Vec<Oid>)`
//!   resolved from the written argument types (`types::resolve_data_type`; arg modes OUT/INOUT handled;
//!   omitted arg list -> `args: None` = "name must be unique"); domains `DropKind::Domain`; `DROP
//!   ROUTINE`/`AGGREGATE` similar.
//! * `DROP SCHEMA s CASCADE` etc. are plain targets. `DROP OWNED BY r` -> `DropOwned`;
//!   `REASSIGN OWNED BY a TO b` -> `ReassignOwned` (roles resolved with `env.role_oid`, 42704 `role "x"
//!   does not exist`).
//! * `DROP DATABASE [IF EXISTS] n [WITH (FORCE)]` -> `DropDatabase { name, if_exists, force }` (running
//!   inside a transaction block is the session's 25001).
//!
//! ## TRUNCATE (`Statement::Truncate(Truncate { table_names, partitions, table, identity, cascade, on_cluster
//! })`) -> `BoundTruncate { tables, restart_identity, cascade }`
//! `table_names: Vec<TruncateTableTarget { name, only }>`; resolve each with `env.resolve_relation`
//! (42P01); must be tables: 42809 `"v" is not a table`; `RESTART IDENTITY`/`CONTINUE IDENTITY`;
//! `CASCADE`/`RESTRICT`; partitions/`ON CLUSTER`: 42601. Duplicates removed (PG truncates each once).
//!
//! ## COMMENT (`Statement::Comment { object_type, object_name, comment, if_exists }`)
//! -> `BoundStatement::Comment { addr: ObjectAddress, text: Option<String> }` (`IS NULL` removes).
//! Supported object types: table, view, materialized view, index, sequence, column (`COMMENT ON COLUMN
//! t.c`: addr = `ObjectAddress{class: Relation, oid, sub_id: attnum}`), schema, type, domain, function,
//! constraint (`ON constraint ON table`: sqlparser exposes `CommentObject::Constraint`? else 0A000),
//! role, database, extension (0A000). Missing object: 42P01/42704/3F000 with the normal error; IF EXISTS
//! on missing -> `Noop` with NOTICE `relation "x" does not exist, skipping`.
use pgarbor_catalog::ddl::drop_stmt::{DropKind, DropTarget};
use pgarbor_catalog::model::RelKind;
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_catalog::{builtin, errors, CatalogEnv};
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use sqlparser::ast::{
    ArgMode, CascadeOption, DropBehavior, FunctionDesc, ObjectName, ObjectNamePart, ObjectType,
    OperateFunctionArg, Spanned, Statement, TruncateIdentityOption,
};

use super::context::Binder;
use super::dispatch::{DROP_DOMAIN_KEY, DROP_ROUTINE_KEY};
use super::types::{data_type_to_type_name, resolve_data_type};
use crate::diag;
use crate::ir::{BoundDrop, BoundStatement, BoundTruncate};
use crate::names::QualName;

/// Attach a 1-based error position (no-op for `None`).
fn at(mut e: PgError, pos: Option<u32>) -> PgError {
    e.position = pos;
    e
}

/// NOTICE 00000 with the given text.
fn notice(msg: String) -> PgError {
    PgError::new(SqlState::SUCCESSFUL_COMPLETION, msg).with_severity(Severity::Notice)
}

/// `IS TRUE` for `CASCADE` (sqlparser's `DROP ... CASCADE|RESTRICT` option).
fn is_cascade(behavior: &Option<DropBehavior>) -> bool {
    matches!(behavior, Some(DropBehavior::Cascade))
}

/// Resolve a possibly qualified name. A 3-part name must name the connected database (PG
/// `cross-database references are not implemented`, 0A000).
fn name_of(b: &mut Binder, name: &ObjectName) -> Result<QualName> {
    let q = b.qual(name)?;
    if let Some(cat) = &q.catalog
        && *cat != b.ctx.session.database {
            return Err(diag::cross_database(&format!("{cat}.{}", q.display()), q.pos));
        }
    Ok(q)
}

/// A name PG's grammar takes unqualified (roles, databases, schemas in DROP/COMMENT): a qualified
/// name is a syntax error at its dot.
fn plain_name(b: &mut Binder, name: &ObjectName) -> Result<QualName> {
    let q = name_of(b, name)?;
    if q.schema.is_some() {
        return Err(diag::syntax_error_near(".", None));
    }
    Ok(q)
}

/// The DROP target of a schema-qualifiable name without arguments (tables, types, domains, ...).
fn plain_target(b: &mut Binder, name: &ObjectName) -> Result<DropTarget> {
    let q = name_of(b, name)?;
    Ok(DropTarget { schema: q.schema, name: q.name, special_role: false, args: None, all_args_lookup: false, arg_spellings: None })
}

/// `ObjectType` -> `DropKind` for the object types that go through `drop_by_names`.
fn drop_kind_of(object_type: &ObjectType) -> Result<DropKind> {
    Ok(match object_type {
        ObjectType::Table => DropKind::Table,
        ObjectType::View => DropKind::View,
        ObjectType::MaterializedView => DropKind::MaterializedView,
        ObjectType::Index => DropKind::Index,
        ObjectType::Sequence => DropKind::Sequence,
        ObjectType::Type => DropKind::Type,
        ObjectType::Schema => DropKind::Schema,
        ObjectType::Role | ObjectType::User => DropKind::Role,
        ObjectType::Collation => return Err(diag::unsupported_construct("DROP COLLATION", None)),
        ObjectType::Database => return Err(PgError::internal("ddl_drop: DROP DATABASE is not a DropKind")),
        ObjectType::Stage | ObjectType::Stream | ObjectType::Warehouse => {
            // Not PostgreSQL keywords: PG reports the unknown word as a syntax error.
            return Err(diag::syntax_error_near(&object_type.to_string().to_lowercase(), None));
        }
    })
}

/// Targets of `DROP <kind> name, ...` (one entry per name, in written order).
fn drop_targets(b: &mut Binder, kind: DropKind, names: &[ObjectName]) -> Result<Vec<DropTarget>> {
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let target = match kind {
            DropKind::Schema | DropKind::Role => {
                let q = plain_name(b, name)?;
                DropTarget {
                    schema: None, name: q.name, args: None, all_args_lookup: false, arg_spellings: None,
                    special_role: kind == DropKind::Role && is_special_role(name),
                }
            }
            _ => plain_target(b, name)?,
        };
        out.push(target);
    }
    Ok(out)
}

/// PG RoleSpec spellings, preserved until execution checks statement authorization.
fn is_special_role(name: &ObjectName) -> bool {
    match name.0.as_slice() {
        [ObjectNamePart::Identifier(id)] => {
            id.value == "public"
                || (id.quote_style.is_none()
                    && matches!(id.value.to_ascii_lowercase().as_str(), "public" | "current_user" | "session_user" | "current_role"))
        }
        _ => false,
    }
}

/// The IN-argument types of a routine's written argument list as PG `TypeNameToString` spells them,
/// for the IF EXISTS NOTICE (`int4` stays `int4`, `integer` is `pg_catalog.int4`).
fn arg_type_spellings(b: &mut Binder, list: &[OperateFunctionArg], pos: Option<u32>) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(list.len());
    for arg in list {
        if matches!(arg.mode, Some(ArgMode::Out)) {
            continue;
        }
        out.push(data_type_to_type_name(b, &arg.data_type, pos)?.grammar_text());
    }
    Ok(out)
}

/// Argument type OIDs of a routine's written argument list. OUT arguments are not part of the
/// identity (PG `LookupFuncWithArgs`); INOUT and VARIADIC are.
fn arg_type_oids(b: &mut Binder, list: &[OperateFunctionArg], pos: Option<u32>) -> Result<Vec<Oid>> {
    let mut oids = Vec::with_capacity(list.len());
    for arg in list {
        if matches!(arg.mode, Some(ArgMode::Out)) {
            continue;
        }
        let resolved = resolve_data_type(b, &arg.data_type, pos)?;
        oids.push(resolved.id.oid);
    }
    Ok(oids)
}

/// Targets of `DROP FUNCTION f(...)`, `DROP PROCEDURE p(...)`: `args` is `None` when the argument
/// list was omitted.
fn routine_targets(b: &mut Binder, descs: &[FunctionDesc], if_exists: bool) -> Result<Vec<DropTarget>> {
    let mut out = Vec::with_capacity(descs.len());
    for desc in descs {
        let q = name_of(b, &desc.name)?;
        // PG `LookupFuncWithArgs` resolves the argument types without a parse state, so an unknown type
        // carries no position.
        let (args, arg_spellings) = match &desc.args {
            None => (None, None),
            Some(list) => match arg_type_oids(b, list, None) {
                Ok(types) => (Some(types), Some(arg_type_spellings(b, list, None)?)),
                // IF EXISTS skips a routine whose argument types are not there.
                Err(e) if if_exists && matches!(e.sqlstate, SqlState::UNDEFINED_OBJECT | SqlState::INVALID_SCHEMA_NAME) => {
                    b.notice(notice(format!("{}, skipping", e.message)));
                    continue;
                }
                Err(e) => return Err(e),
            },
        };
        // PG `LookupFuncWithArgs`: a non-empty list with no parameter mode at all (no IN/OUT/INOUT/VARIADIC).
        let all_args_lookup = desc.args.as_ref().is_some_and(|list| !list.is_empty() && list.iter().all(|a| a.mode.is_none()));
        out.push(DropTarget { schema: q.schema, name: q.name, special_role: false, args, all_args_lookup, arg_spellings });
    }
    Ok(out)
}

fn drop_bound(kind: DropKind, targets: Vec<DropTarget>, if_exists: bool, cascade: bool) -> BoundStatement {
    BoundStatement::Drop(Box::new(BoundDrop { kind, targets, if_exists, cascade, concurrently: false }))
}

/// `DROP DATABASE [IF EXISTS] name` (one name, no CASCADE/RESTRICT in PG's grammar).
fn bind_drop_database(
    b: &mut Binder,
    names: &[ObjectName],
    if_exists: bool,
    cascade: bool,
    restrict: bool,
) -> Result<BoundStatement> {
    if cascade {
        return Err(diag::syntax_error_near("CASCADE", None));
    }
    if restrict {
        return Err(diag::syntax_error_near("RESTRICT", None));
    }
    let [single] = names else {
        return Err(diag::syntax_error_near(",", None));
    };
    let q = plain_name(b, single)?;
    Ok(BoundStatement::DropDatabase { name: q.name, if_exists, force: false })
}

/// `Statement::Drop`, `DropFunction`, `DropProcedure`, `DropDomain`.
pub fn bind_drop(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    match stmt {
        Statement::Drop { object_type, if_exists, names, cascade, restrict, purge, temporary, table } => {
            if *purge {
                return Err(diag::syntax_error_near("PURGE", None));
            }
            if *temporary {
                return Err(diag::syntax_error_near("TEMPORARY", None));
            }
            if table.is_some() {
                // MySQL-only `DROP INDEX i ON t`.
                return Err(diag::syntax_error_near("ON", None));
            }
            if matches!(object_type, ObjectType::Database) {
                return bind_drop_database(b, names, *if_exists, *cascade, *restrict);
            }
            if *cascade && *restrict {
                return Err(diag::syntax_error_near("RESTRICT", None));
            }
            // A multi-name `DROP DOMAIN` arrives as `DROP TYPE` (see `parser::drop_domain_list_as_type`).
            let kind = if b.scratch.contains_key(DROP_DOMAIN_KEY) {
                DropKind::Domain
            } else if b.scratch.contains_key(super::dispatch::DROP_FOREIGN_TABLE_KEY) {
                DropKind::ForeignTable
            } else {
                drop_kind_of(object_type)?
            };
            let targets = drop_targets(b, kind, names)?;
            Ok(drop_bound(kind, targets, *if_exists, *cascade))
        }
        Statement::DropFunction(d) => {
            // `DROP ROUTINE` (PG `OBJECT_ROUTINE`) matches a function or a procedure of any kind.
            let routine = b.scratch.contains_key(DROP_ROUTINE_KEY);
            let (kind, tag) =
                if routine { (DropKind::Routine, "DROP ROUTINE") } else { (DropKind::Function, "DROP FUNCTION") };
            let targets = routine_targets(b, &d.func_desc, d.if_exists)?;
            if targets.is_empty() {
                return Ok(BoundStatement::Noop { tag: tag.to_string(), notices: Vec::new() });
            }
            Ok(drop_bound(kind, targets, d.if_exists, is_cascade(&d.drop_behavior)))
        }
        Statement::DropProcedure { if_exists, proc_desc, drop_behavior } => {
            let targets = routine_targets(b, proc_desc, *if_exists)?;
            if targets.is_empty() {
                return Ok(BoundStatement::Noop { tag: "DROP PROCEDURE".to_string(), notices: Vec::new() });
            }
            Ok(drop_bound(DropKind::Procedure, targets, *if_exists, is_cascade(drop_behavior)))
        }
        Statement::DropDomain(d) => {
            let target = plain_target(b, &d.name)?;
            Ok(drop_bound(DropKind::Domain, vec![target], d.if_exists, is_cascade(&d.drop_behavior)))
        }
        _ => Err(PgError::internal("ddl_drop::bind_drop: not a DROP statement")),
    }
}

/// Resolve one TRUNCATE target to a table OID (PG `RangeVarCallbackForTruncate` + `truncate_check_rel`).
/// PG raises these from the utility command with no parse location, so no position is attached.
fn truncate_target(env: &CatalogEnv, q: &QualName, only: bool) -> Result<Oid> {
    let schema = q.schema.as_deref();
    let class = env.lookup_class(schema, &q.name)?;
    let oid = match class {
        None => return Err(errors::relation_does_not_exist(schema, &q.name)),
        Some(ClassRef::Relation(oid)) => oid,
        // Indexes and sequences are not tables (PG checks the relkind after the lookup).
        Some(_) => return Err(errors::not_a(&q.name, "table")),
    };
    let snap = env.snapshot();
    let rel = snap.relation(oid).ok_or_else(|| errors::cache_lookup_failed("relation", oid))?;
    match rel.kind {
        RelKind::Table | RelKind::PartitionedTable => {}
        RelKind::ForeignTable => {
            if pgarbor_catalog::ddl::foreign::table_handler(env.snapshot(), oid).is_some() {
                return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("cannot truncate foreign table \"{}\"", rel.name)));
            }
            return Err(pgarbor_catalog::ddl::foreign::no_access(env.snapshot(), oid));
        }
        _ => return Err(errors::not_a(&q.name, "table")),
    }
    if only && rel.kind == RelKind::PartitionedTable {
        // A partitioned table has no storage of its own; its partitions are the data to truncate.
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, "cannot truncate only a partitioned table")
            .with_hint("Do not specify the ONLY keyword, or use TRUNCATE ONLY on the partitions directly."));
    }
    // PG truncate_check_rel: `IsSystemRelation` is the catalog OID range. A user table moved into pg_catalog is not one.
    if rel.oid < pgarbor_common::FIRST_NORMAL_OID || rel.namespace == builtin::INFORMATION_SCHEMA_NAMESPACE {
        return Err(errors::system_catalog_permission(&q.name));
    }
    Ok(oid)
}

/// Position of the `*` that follows a TRUNCATE target name (the parser keeps no span for it).
fn truncate_star_pos(b: &Binder, name: &ObjectName) -> Option<u32> {
    let src = b.src;
    let bytes = src.text().as_bytes();
    let mut i = src.byte_offset(name.span().end)?.min(bytes.len());
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    (bytes.get(i) == Some(&b'*')).then(|| src.pos_of_byte(i))
}

/// `Statement::Truncate`.
pub fn bind_truncate(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    let t = match stmt {
        Statement::Truncate(t) => t,
        _ => return Err(PgError::internal("ddl_drop::bind_truncate: not a TRUNCATE statement")),
    };
    // PG's TRUNCATE grammar has none of these.
    if t.if_exists {
        return Err(diag::syntax_error_near("IF", None));
    }
    if t.partitions.is_some() {
        return Err(diag::syntax_error_near("PARTITION", None));
    }
    if t.on_cluster.is_some() {
        return Err(diag::syntax_error_near("ON", None));
    }
    let restart_identity = matches!(t.identity, Some(TruncateIdentityOption::Restart));
    let cascade = matches!(t.cascade, Some(CascadeOption::Cascade));
    let env = b.env;
    let mut tables: Vec<Oid> = Vec::with_capacity(t.table_names.len());
    let mut named: Vec<Oid> = Vec::with_capacity(t.table_names.len());
    for target in &t.table_names {
        // PG's grammar takes `ONLY name` or `name [*]`, never both: the `*` is the syntax error.
        if target.only && target.has_asterisk {
            return Err(diag::syntax_error_near("*", truncate_star_pos(b, &target.name)));
        }
        let q = name_of(b, &target.name)?;
        let oid = truncate_target(env, &q, target.only)?;
        if !named.contains(&oid) {
            named.push(oid);
        }
        // Without ONLY the statement also truncates every inheritance and partition descendant
        // (PG `find_all_inheritors`), appended after the named table in tree order.
        let members = if target.only { vec![oid] } else { env.without_other_temp(env.snapshot().inheritance_tree(oid)) };
        for member in members {
            if !tables.contains(&member) {
                tables.push(member);
            }
        }
    }
    Ok(BoundStatement::Truncate(BoundTruncate { tables, named, restart_identity, cascade }))
}

#[path = "ddl_drop_comment.rs"]
mod ddl_drop_comment;
pub use self::ddl_drop_comment::{bind_comment, bind_comment_constraint, bind_comment_routine, bind_owned};
pub(super) use self::ddl_drop_comment::{
    comment_foreign_table, drop_comment_position, extension_member_address, owned_role_oid,
};

#[cfg(test)]
#[path = "ddl_drop_tests.rs"]
mod tests;
