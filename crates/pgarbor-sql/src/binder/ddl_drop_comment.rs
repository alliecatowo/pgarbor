//! COMMENT ON, DROP OWNED, REASSIGN OWNED, and DROP DATABASE binding (split from `ddl_drop.rs`).
use pgarbor_catalog::model::{ObjClass, ObjectAddress, RelKind};
use pgarbor_catalog::ownership::Written;
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_catalog::{errors, CatalogEnv};
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_types::catalog_data::ProcKind;
use pgarbor_types::names::{display_name, format_type};
use sqlparser::ast::{CommentObject, Ident, ObjectName, ObjectNamePart, OperateFunctionArg, Statement};

use super::{arg_type_oids, at, name_of, notice, plain_name};
use crate::binder::context::Binder;
use crate::binder::rights::require_owner;
use crate::binder::routine_alter::kind_word;
use crate::diag;
use crate::ext_stmt::ObjectRef;
use crate::extra_stmt::{ExtraStatement, RoutineKind};
use crate::ir::BoundStatement;
use crate::names::QualName;

/// `schema.name` when qualified, else `name`.
fn qualified_text(schema: Option<&str>, name: &str) -> String {
    match schema {
        Some(s) => format!("{s}.{name}"),
        None => name.to_string(),
    }
}

/// [`plain_name`] where the grammar has `ColId`: an unquoted reserved word, like CURRENT_USER, is a syntax error.
fn col_id_name(b: &mut Binder, name: &ObjectName) -> Result<QualName> {
    if let [ObjectNamePart::Identifier(id)] = name.0.as_slice() {
        let reserved = crate::strict_check::NON_COLID_KEYWORDS.contains(&id.value.to_ascii_lowercase().as_str());
        if id.quote_style.is_none() && reserved {
            return Err(diag::syntax_error_near(&id.value, b.pos_span(id.span)));
        }
    }
    plain_name(b, name)
}

/// Result of resolving a COMMENT target: the address to comment, or a skipped object (IF EXISTS).
enum Resolved {
    Addr(ObjectAddress),
    Skip(PgError),
}

/// The relation kind a COMMENT ON <relation kind> names.
#[derive(Clone, Copy)]
enum RelWant {
    Table,
    View,
    MatView,
    Index,
    Sequence,
    ForeignTable,
}

/// COMMENT ON FOREIGN TABLE, which the parser keeps as an object reference.
pub(in crate::binder) fn comment_foreign_table(b: &mut Binder, name: &ObjectName, text: Option<String>) -> Result<BoundStatement> {
    Ok(match comment_relation(b, name, RelWant::ForeignTable, false).map_err(drop_comment_position)? {
        Resolved::Addr(addr) => BoundStatement::Comment { addr, text },
        Resolved::Skip(n) => BoundStatement::Noop { tag: "COMMENT".to_string(), notices: vec![n] },
    })
}

/// COMMENT ON TABLE / VIEW / MATERIALIZED VIEW / INDEX / SEQUENCE (PG `get_object_address_relobject`:
/// `"t" is not a table` for a kind mismatch).
fn comment_relation(b: &mut Binder, name: &ObjectName, want: RelWant, if_exists: bool) -> Result<Resolved> {
    let q = name_of(b, name)?;
    let env = b.env;
    let schema = q.schema.as_deref();
    let found = env.lookup_class(schema, &q.name).map_err(|e| at(e, q.pos))?;
    let class = match found {
        Some(c) => c,
        None => {
            if if_exists {
                let msg = format!("relation \"{}\" does not exist, skipping", q.display());
                return Ok(Resolved::Skip(notice(msg)));
            }
            return Err(at(env.missing_relation(schema, &q.name), q.pos));
        }
    };
    let (oid, kind_ok) = match class {
        ClassRef::Relation(oid) => {
            let kind = env.snapshot().relation(oid).map(|r| r.kind);
            let ok = matches!(
                (want, kind),
                (RelWant::Table, Some(RelKind::Table | RelKind::PartitionedTable))
                    | (RelWant::View, Some(RelKind::View))
                    | (RelWant::MatView, Some(RelKind::MatView))
                    | (RelWant::ForeignTable, Some(RelKind::ForeignTable))
            );
            (oid, ok)
        }
        ClassRef::Index(oid) | ClassRef::SystemIndex(oid) => (oid, matches!(want, RelWant::Index)),
        ClassRef::Sequence(oid) => (oid, matches!(want, RelWant::Sequence)),
    };
    if !kind_ok {
        let word = match want {
            RelWant::Table => "table",
            RelWant::ForeignTable => "foreign table",
            RelWant::View => "view",
            RelWant::MatView => "materialized view",
            RelWant::Index => "index",
            RelWant::Sequence => "sequence",
        };
        return Err(at(errors::not_a(&q.name, word), q.pos));
    }
    Ok(Resolved::Addr(ObjectAddress::relation(oid)))
}

/// COMMENT ON COLUMN [schema.]table.column (`sub_id` = attnum).
fn comment_column(b: &mut Binder, name: &ObjectName, if_exists: bool) -> Result<Resolved> {
    let pos = b.pos(name);
    let mut parts: Vec<String> = Vec::with_capacity(name.0.len());
    for part in &name.0 {
        match part {
            ObjectNamePart::Identifier(id) => parts.push(b.ident(id)),
            ObjectNamePart::Function(_) => return Err(at(PgError::syntax("syntax error", None), pos)),
        }
    }
    let (schema, table, column): (Option<&str>, &str, &str) = match parts.as_slice() {
        [t, c] => (None, t.as_str(), c.as_str()),
        [s, t, c] => (Some(s.as_str()), t.as_str(), c.as_str()),
        [cat, s, t, c] => {
            if *cat != b.ctx.session.database {
                let full = format!("{cat}.{s}.{t}");
                return Err(at(diag::cross_database_relation(&full, pos), pos));
            }
            (Some(s.as_str()), t.as_str(), c.as_str())
        }
        // Raised by the grammar without a location (PG `makeColumnRef`), so no position.
        [_] => return Err(PgError::syntax("column name must be qualified", None)),
        _ => {
            let dotted = parts.join(".");
            return Err(at(
                PgError::syntax(format!("improper qualified name (too many dotted names): {dotted}"), None),
                pos,
            ));
        }
    };
    let env = b.env;
    let found = env.lookup_class(schema, table).map_err(|e| at(e, pos))?;
    let oid = match found {
        Some(ClassRef::Relation(oid)) => oid,
        Some(ClassRef::Index(_)) | Some(ClassRef::SystemIndex(_)) => {
            let what = format!("cannot set comment on relation \"{table}\"");
            return Err(at(errors::operation_not_supported_for(&what, "indexes"), pos));
        }
        Some(ClassRef::Sequence(_)) => {
            // A sequence's own columns are last_value, log_cnt and is_called; any other name is missing.
            if !matches!(column, "last_value" | "log_cnt" | "is_called") {
                return Err(at(errors::column_of_relation_does_not_exist(column, table), pos));
            }
            let what = format!("cannot set comment on relation \"{table}\"");
            return Err(at(errors::operation_not_supported_for(&what, "sequences"), pos));
        }
        None => {
            if if_exists {
                let msg = format!("relation \"{}\" does not exist, skipping", qualified_text(schema, table));
                return Ok(Resolved::Skip(notice(msg)));
            }
            return Err(at(errors::relation_does_not_exist(schema, table), pos));
        }
    };
    let snap = env.snapshot();
    let rel = snap.relation(oid).ok_or_else(|| at(errors::cache_lookup_failed("relation", oid), pos))?;
    // PG's attribute lookup also finds the system columns (ctid, xmin, ...) of relations that have rows.
    match rel.column_by_name(column).map(|col| col.attnum).or_else(|| rel.system_column(column)) {
        Some(attnum) => Ok(Resolved::Addr(ObjectAddress::column(oid, attnum))),
        None => {
            if if_exists {
                return Ok(Resolved::Skip(errors::column_of_relation_does_not_exist_skipping(column, &rel.name)));
            }
            Err(at(errors::column_of_relation_does_not_exist(column, &rel.name), pos))
        }
    }
}

/// COMMENT ON SCHEMA name (never qualified in PG's grammar).
fn comment_schema(b: &mut Binder, name: &ObjectName, if_exists: bool) -> Result<Resolved> {
    let q = col_id_name(b, name)?;
    let env = b.env;
    match env.lookup_namespace(&q.name) {
        Some(ns) => Ok(Resolved::Addr(ObjectAddress::namespace(ns))),
        None => {
            if if_exists {
                return Ok(Resolved::Skip(errors::schema_does_not_exist_skipping(&q.name)));
            }
            Err(at(errors::schema_does_not_exist(&q.name), q.pos))
        }
    }
}

/// COMMENT ON TYPE / DOMAIN (the comment goes on the pg_type row).
fn comment_type(b: &mut Binder, name: &ObjectName, domain: bool, if_exists: bool) -> Result<Resolved> {
    let q = name_of(b, name)?;
    let env = b.env;
    let schema = q.schema.as_deref();
    let found = env.lookup_type(schema, &q.name).map_err(|e| at(e, q.pos))?;
    let oid = match found {
        Some(oid) => oid,
        None => {
            if if_exists {
                return Ok(Resolved::Skip(errors::kind_does_not_exist_skipping("type", schema, &q.name)));
            }
            return Err(at(errors::kind_does_not_exist("type", schema, &q.name), q.pos));
        }
    };
    if domain {
        let is_domain = env.snapshot().type_obj(oid).is_some_and(|t| t.is_domain());
        if !is_domain {
            return Err(errors::drop_not_a_domain(&q.display()));
        }
    }
    Ok(Resolved::Addr(ObjectAddress::type_(oid)))
}

/// COMMENT ON FUNCTION / PROCEDURE / ROUTINE name [(argument list)] (PG `get_object_address` and
/// `LookupFuncWithArgs`). With an argument list the routine is identified by its input argument types alone
/// (OUT arguments, names and defaults do not take part). Without one the name must be unambiguous.
/// A routine of the other kind is 42809.
fn comment_routine(
    b: &mut Binder,
    name: &ObjectName,
    args: Option<&[OperateFunctionArg]>,
    kind: RoutineKind,
    if_exists: bool,
) -> Result<Resolved> {
    let q = name_of(b, name)?;
    let env = b.env;
    let schema = q.schema.as_deref();
    let cands = env.function_candidates(schema, &q.name).map_err(|e| at(e, q.pos))?;
    let word = match kind {
        RoutineKind::Procedure => "procedure",
        RoutineKind::Function | RoutineKind::Routine => "function",
    };
    let Some(list) = args else {
        let matching: Vec<_> = cands.iter().filter(|c| kind_matches(kind, &c.kind)).collect();
        return match matching.as_slice() {
            [] => {
                if if_exists {
                    let msg = format!("{word} {}() does not exist, skipping", q.display());
                    return Ok(Resolved::Skip(notice(msg)));
                }
                Err(at(errors::no_function_named(word, &q.display()), q.pos))
            }
            [one] => Ok(Resolved::Addr(ObjectAddress::proc(one.oid))),
            _ => Err(at(errors::function_name_not_unique(&q.display()), q.pos)),
        };
    };
    let types = arg_type_oids(b, list, q.pos)?;
    let Some(cand) = cands.iter().filter(|c| c.arg_types == types).min_by_key(|c| c.path_pos) else {
        let sig = format!("{}({})", q.display(), oid_type_names(env, &types));
        if if_exists {
            return Ok(Resolved::Skip(notice(format!("{word} {sig} does not exist, skipping"))));
        }
        let err = match kind {
            RoutineKind::Procedure => PgError::new(SqlState::UNDEFINED_FUNCTION, format!("procedure {sig} does not exist")),
            RoutineKind::Function | RoutineKind::Routine => errors::function_does_not_exist(&sig),
        };
        return Err(at(err, q.pos));
    };
    if !kind_matches(kind, &cand.kind) {
        let sig = format!("{}({})", q.display(), oid_type_names(env, &types));
        return Err(at(errors::wrong_routine_kind(&sig, word), q.pos));
    }
    Ok(Resolved::Addr(ObjectAddress::proc(cand.oid)))
}

/// Whether a routine of kind `proc_kind` is named by COMMENT ON `kind` (FUNCTION names a non-procedure).
fn kind_matches(kind: RoutineKind, proc_kind: &ProcKind) -> bool {
    match kind {
        RoutineKind::Routine => true,
        RoutineKind::Procedure => matches!(proc_kind, ProcKind::Procedure),
        RoutineKind::Function => !matches!(proc_kind, ProcKind::Procedure),
    }
}

/// Type names of an argument list for messages (`integer, text`): PG `func_signature_string` uses
/// `format_type_be`, so `bpchar` shows as `character`.
fn oid_type_names(env: &CatalogEnv, oids: &[Oid]) -> String {
    oids.iter().map(|oid| display_name(env, *oid)).collect::<Vec<_>>().join(", ")
}

/// COMMENT ON ROLE / USER name.
fn comment_role(b: &mut Binder, name: &ObjectName, if_exists: bool) -> Result<Resolved> {
    let q = col_id_name(b, name)?;
    let env = b.env;
    match env.snapshot().role_by_name(&q.name) {
        Some(role) => Ok(Resolved::Addr(ObjectAddress::new(ObjClass::Role, role.oid))),
        None => {
            if if_exists {
                return Ok(Resolved::Skip(errors::role_does_not_exist_skipping(&q.name)));
            }
            Err(at(errors::role_does_not_exist(&q.name), q.pos))
        }
    }
}

/// COMMENT ON DATABASE name.
fn comment_database(b: &mut Binder, name: &ObjectName, if_exists: bool) -> Result<Resolved> {
    let q = col_id_name(b, name)?;
    let env = b.env;
    match env.snapshot().database_by_name(&q.name) {
        Some(db) => Ok(Resolved::Addr(ObjectAddress::new(ObjClass::Database, db.oid))),
        None => {
            if if_exists {
                return Ok(Resolved::Skip(notice(format!("database \"{}\" does not exist, skipping", q.name))));
            }
            // PG only warns for a missing database: the COMMENT itself succeeds without effect.
            let warning = errors::database_does_not_exist(&q.name).with_severity(Severity::Warning);
            Ok(Resolved::Skip(warning))
        }
    }
}

/// COMMENT resolves its object through `get_object_address`, which has no parse location: only syntax
/// errors carry a position.
pub(in crate::binder) fn drop_comment_position(mut e: PgError) -> PgError {
    if e.sqlstate != SqlState::SYNTAX_ERROR {
        e.position = None;
    }
    e
}

/// `Statement::Comment`.
pub fn bind_comment(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    bind_comment_inner(b, stmt).map_err(drop_comment_position)
}

fn bind_comment_inner(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    let (object_type, object_name, comment, if_exists) = match stmt {
        Statement::Comment { object_type, object_name, comment, if_exists } => {
            (object_type, object_name, comment, *if_exists)
        }
        _ => return Err(PgError::internal("ddl_drop::bind_comment: not a COMMENT statement")),
    };
    // PG treats an empty string like NULL: both remove the comment.
    let text = match comment {
        Some(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    };
    let resolved = match object_type {
        CommentObject::Table => comment_relation(b, object_name, RelWant::Table, if_exists)?,
        CommentObject::View => comment_relation(b, object_name, RelWant::View, if_exists)?,
        CommentObject::MaterializedView => comment_relation(b, object_name, RelWant::MatView, if_exists)?,
        CommentObject::Index => comment_relation(b, object_name, RelWant::Index, if_exists)?,
        CommentObject::Sequence => comment_relation(b, object_name, RelWant::Sequence, if_exists)?,
        CommentObject::Column => comment_column(b, object_name, if_exists)?,
        CommentObject::Schema => comment_schema(b, object_name, if_exists)?,
        CommentObject::Type => comment_type(b, object_name, false, if_exists)?,
        CommentObject::Domain => comment_type(b, object_name, true, if_exists)?,
        CommentObject::Function | CommentObject::Procedure => {
            let kind = match object_type {
                CommentObject::Procedure => RoutineKind::Procedure,
                _ => RoutineKind::Function,
            };
            let resolved = comment_routine(b, object_name, None, kind, if_exists)?;
            if let Resolved::Addr(addr) = &resolved {
                require_routine_owner(b, addr, kind, object_name)?;
            }
            resolved
        }
        CommentObject::Role | CommentObject::User => comment_role(b, object_name, if_exists)?,
        CommentObject::Database => comment_database(b, object_name, if_exists)?,
        CommentObject::Collation | CommentObject::Extension => {
            return Err(diag::unsupported_construct(&format!("COMMENT ON {object_type}"), None));
        }
    };
    Ok(match resolved {
        Resolved::Addr(addr) => BoundStatement::Comment { addr, text },
        Resolved::Skip(n) => BoundStatement::Noop { tag: "COMMENT".to_string(), notices: vec![n] },
    })
}

/// The member object of ALTER EXTENSION ADD|DROP for the kinds the catalog does not look up itself
/// (relations, routines, schemas): the same lookups COMMENT ON uses. `None` for other kinds.
pub(in crate::binder) fn extension_member_address(b: &mut Binder, object: &ObjectRef) -> Result<Option<ObjectAddress>> {
    let resolved = match object {
        ObjectRef::Relation { keyword, name } => {
            let want = match keyword.as_str() {
                "TABLE" => RelWant::Table,
                "VIEW" => RelWant::View,
                "MATERIALIZED VIEW" => RelWant::MatView,
                "INDEX" => RelWant::Index,
                "SEQUENCE" => RelWant::Sequence,
                "FOREIGN TABLE" => RelWant::ForeignTable,
                _ => return Ok(None),
            };
            comment_relation(b, name, want, false)?
        }
        ObjectRef::Routine { keyword, name, args } => {
            let kind = match keyword.as_str() {
                "PROCEDURE" => RoutineKind::Procedure,
                "FUNCTION" => RoutineKind::Function,
                _ => RoutineKind::Routine,
            };
            comment_routine(b, name, args.as_deref(), kind, false)?
        }
        ObjectRef::Schema(name) => {
            let name = ObjectName(vec![ObjectNamePart::Identifier(name.clone())]);
            comment_schema(b, &name, false)?
        }
        _ => return Ok(None),
    };
    match resolved {
        Resolved::Addr(addr) => Ok(Some(addr)),
        Resolved::Skip(_) => Err(PgError::internal("extension member lookup skipped without IF EXISTS")),
    }
}

/// The owner check of COMMENT ON a routine, whose error repeats the statement's keyword and name.
fn require_routine_owner(b: &mut Binder, addr: &ObjectAddress, kind: RoutineKind, name: &ObjectName) -> Result<()> {
    let written = name_of(b, name)?.display();
    require_owner(b, addr, Some(Written { word: Some(kind_word(kind)), name: &written }))
}

/// `ExtraStatement::CommentRoutine`: COMMENT ON FUNCTION / PROCEDURE / ROUTINE with an optional argument list.
pub fn bind_comment_routine(
    b: &mut Binder,
    kind: RoutineKind,
    name: &ObjectName,
    args: Option<&[OperateFunctionArg]>,
    comment: Option<&str>,
) -> Result<BoundStatement> {
    // PG treats an empty string like NULL: both remove the comment.
    let text = match comment {
        Some(s) if !s.is_empty() => Some(s.to_string()),
        _ => None,
    };
    let resolved = comment_routine(b, name, args, kind, false).map_err(drop_comment_position)?;
    if let Resolved::Addr(addr) = &resolved {
        require_routine_owner(b, addr, kind, name)?;
    }
    Ok(match resolved {
        Resolved::Addr(addr) => BoundStatement::Comment { addr, text },
        Resolved::Skip(n) => BoundStatement::Noop { tag: "COMMENT".to_string(), notices: vec![n] },
    })
}

/// `ExtraStatement::CommentConstraint`: COMMENT ON CONSTRAINT name ON table (PG
/// `get_object_address_relobject`). The table must exist (42P01), and the constraint must be one of its
/// constraints (42704 `constraint "c" for table "t" does not exist`). `ON DOMAIN` looks up a domain constraint.
pub fn bind_comment_constraint(
    b: &mut Binder,
    name: &Ident,
    table: &ObjectName,
    domain: bool,
    comment: Option<&str>,
) -> Result<BoundStatement> {
    // PG treats an empty string like NULL: both remove the comment.
    let text = match comment {
        Some(s) if !s.is_empty() => Some(s.to_string()),
        _ => None,
    };
    let q = name_of(b, table).map_err(drop_comment_position)?;
    let env = b.env;
    if domain {
        let type_oid = env
            .lookup_type(q.schema.as_deref(), &q.name)?
            .ok_or_else(|| errors::type_does_not_exist(&q.display()))?;
        if !env.snapshot().type_obj(type_oid).is_some_and(|t| t.is_domain()) {
            return Err(errors::drop_not_a_domain(&q.display()));
        }
        let con_name = b.ident(name);
        let Some(con) = env.snapshot().domain_constraints(type_oid).into_iter().find(|c| c.name == con_name) else {
            return Err(errors::constraint_for_domain_does_not_exist(&con_name, &format_type(env, type_oid, -1)?));
        };
        return Ok(BoundStatement::Comment { addr: ObjectAddress::constraint(con.oid), text });
    }
    let rel_oid = match env.lookup_class(q.schema.as_deref(), &q.name).map_err(|e| at(e, q.pos))? {
        Some(ClassRef::Relation(oid)) => oid,
        _ => return Err(errors::relation_does_not_exist(q.schema.as_deref(), &q.name)),
    };
    let snap = env.snapshot();
    let name = b.ident(name);
    let con = snap.constraints_of(rel_oid).into_iter().find(|c| c.name == name);
    let Some(con) = con else {
        let rel_name = snap.relation(rel_oid).map(|r| r.name.clone()).unwrap_or_else(|| q.name.clone());
        return Err(PgError::new(
            SqlState::UNDEFINED_OBJECT,
            format!("constraint \"{name}\" for table \"{rel_name}\" does not exist"),
        ));
    };
    Ok(BoundStatement::Comment { addr: ObjectAddress::constraint(con.oid), text })
}

/// A `RoleSpec` of DROP OWNED / REASSIGN OWNED: unquoted `CURRENT_USER` / `CURRENT_ROLE` are the current
/// user, `SESSION_USER` the session user (PG `get_rolespec_oid`); anything else is a role name.
pub(in crate::binder) fn owned_role_oid(b: &mut Binder, id: &Ident) -> Result<Oid> {
    if id.quote_style.is_none() {
        match id.value.to_ascii_lowercase().as_str() {
            "current_user" | "current_role" => return Ok(b.env.current_user()),
            "session_user" => return Ok(b.env.session_user()),
            _ => {}
        }
    }
    let name = b.ident(id);
    b.env.role_oid(&name)
}

/// `ExtraStatement::DropOwned` / `ReassignOwned`.
pub fn bind_owned(b: &mut Binder, stmt: &ExtraStatement) -> Result<BoundStatement> {
    match stmt {
        ExtraStatement::DropDatabase { name, if_exists, force } => {
            let name = plain_name(b, &ObjectName::from(vec![name.clone()]))?.name;
            Ok(BoundStatement::DropDatabase { name, if_exists: *if_exists, force: *force })
        }
        ExtraStatement::DropOwned { roles, cascade } => {
            let mut oids = Vec::with_capacity(roles.len());
            for role in roles {
                oids.push(owned_role_oid(b, role)?);
            }
            Ok(BoundStatement::DropOwned { roles: oids, cascade: *cascade })
        }
        ExtraStatement::ReassignOwned { old_roles, new_role } => {
            let mut oids = Vec::with_capacity(old_roles.len());
            for role in old_roles {
                oids.push(owned_role_oid(b, role)?);
            }
            let new_owner = owned_role_oid(b, new_role)?;
            Ok(BoundStatement::ReassignOwned { old_roles: oids, new_owner })
        }
        _ => Err(PgError::internal("ddl_drop::bind_owned: not a DROP OWNED / REASSIGN OWNED statement")),
    }
}
