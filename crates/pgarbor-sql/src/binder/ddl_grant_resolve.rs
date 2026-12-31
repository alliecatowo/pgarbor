//! Privilege mapping, role lookup, and object resolution for GRANT/REVOKE, split from `ddl_grant.rs`.
use pgarbor_catalog::ddl::seclabel::SEQUENCE_COLUMNS;
use pgarbor_catalog::ddl::spec::GrantTarget;
use pgarbor_catalog::model::{acl_mode, FuncKind, Function, SYSTEM_COLUMNS};
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_catalog::{errors as cat_errors, CatalogEnv, ObjClass, ObjectAddress, RelKind};
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_types::catalog_data::ProcKind;
use pgarbor_types::TypeId;
use sqlparser::ast::{
    Action, DataType, Grant, GrantObjects, Grantee, GranteeName, GranteesType, Ident, ObjectName, ObjectNamePart,
    Statement,
};

use super::super::context::Binder;
use super::super::dispatch::{GRANT_FURTHER_ROUTINES_KEY, GRANT_ROUTINE_KEY};
use super::super::{ddl_alter_other, ddl_drop, types};
use super::{ObjType, Resolved, RoutineWant, INVALID_GRANT_OPERATION};
use crate::diag;
use crate::names::QualName;
use crate::parser::Parsed;

/// Maps one sqlparser privilege to its acl bit and optional column list. Privileges that PostgreSQL
/// does not have (the Snowflake forms) are syntax errors; those sqlparser 0.63 lacks (`MAINTAIN`, `SET`,
/// `ALTER SYSTEM`) arrive as marker roles.
pub(super) fn privilege_bits<'a>(b: &Binder, action: &'a Action) -> Result<(u32, Option<&'a [Ident]>)> {
    let item = match action {
        Action::Select { columns } => (acl_mode::SELECT, columns.as_deref()),
        Action::Insert { columns } => (acl_mode::INSERT, columns.as_deref()),
        Action::Update { columns } => (acl_mode::UPDATE, columns.as_deref()),
        Action::References { columns } => (acl_mode::REFERENCES, columns.as_deref()),
        Action::Delete => (acl_mode::DELETE, None),
        Action::Truncate => (acl_mode::TRUNCATE, None),
        Action::Trigger => (acl_mode::TRIGGER, None),
        Action::Usage => (acl_mode::USAGE, None),
        Action::Temporary => (acl_mode::CREATE_TEMP, None),
        Action::Connect => (acl_mode::CONNECT, None),
        Action::Create { obj_type: None } => (acl_mode::CREATE, None),
        Action::Execute { obj_type: None } => (acl_mode::EXECUTE, None),
        Action::Role { role } => match role.0.as_slice() {
            [ObjectNamePart::Identifier(id)]
                if b.syntax_marker(id.span) == Some(&crate::table_layout::SyntaxMarker::MaintainPrivilege) =>
            {
                (acl_mode::MAINTAIN, None)
            }
            [ObjectNamePart::Identifier(id)]
                if b.syntax_marker(id.span) == Some(&crate::table_layout::SyntaxMarker::SetPrivilege) =>
            {
                (acl_mode::SET, None)
            }
            [ObjectNamePart::Identifier(id)]
                if b.syntax_marker(id.span) == Some(&crate::table_layout::SyntaxMarker::AlterSystemPrivilege) =>
            {
                (acl_mode::ALTER_SYSTEM, None)
            }
            _ => return Err(diag::syntax_error_near(first_word(&action.to_string()), None)),
        },
        other => return Err(diag::syntax_error_near(first_word(&other.to_string()), None)),
    };
    Ok(item)
}

/// PG `privilege_to_string` for one acl bit (`TEMPORARY` for `CREATE TEMP`).
pub(super) fn privilege_name(bit: u32) -> &'static str {
    // Called with single bits only (each sqlparser action maps to one bit).
    match bit {
        acl_mode::INSERT => "INSERT",
        acl_mode::SELECT => "SELECT",
        acl_mode::UPDATE => "UPDATE",
        acl_mode::DELETE => "DELETE",
        acl_mode::TRUNCATE => "TRUNCATE",
        acl_mode::REFERENCES => "REFERENCES",
        acl_mode::TRIGGER => "TRIGGER",
        acl_mode::EXECUTE => "EXECUTE",
        acl_mode::USAGE => "USAGE",
        acl_mode::CREATE => "CREATE",
        acl_mode::CREATE_TEMP => "TEMP",
        acl_mode::CONNECT => "CONNECT",
        acl_mode::SET => "SET",
        acl_mode::ALTER_SYSTEM => "ALTER SYSTEM",
        acl_mode::MAINTAIN => "MAINTAIN",
        _ => "",
    }
}

/// `GRANTED BY role` (default: the current user). PG `ExecuteGrantStmt`: a grantor other than the
/// current user is 0A000 `grantor must be current user`.
pub(super) fn grantor_oid(b: &mut Binder, granted_by: Option<&Ident>) -> Result<Oid> {
    let current = b.env.current_user();
    let id = match granted_by {
        Some(id) => id,
        None => return Ok(current),
    };
    let grantor = role_from_ident(b, id)?;
    if grantor != current {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "grantor must be current user"));
    }
    Ok(grantor)
}

/// A grantee (`GranteesType` + name). `PUBLIC` is OID 0.
pub(super) fn grantee_oid(b: &mut Binder, grantee: &Grantee) -> Result<Oid> {
    match &grantee.grantee_type {
        GranteesType::Public => return Ok(0),
        GranteesType::Role | GranteesType::Group | GranteesType::None => {}
        other => return Err(diag::syntax_error_near(grantee_keyword(other), None)),
    }
    match &grantee.name {
        Some(GranteeName::ObjectName(name)) => match name.0.as_slice() {
            [ObjectNamePart::Identifier(id)] => {
                // PG reads `"public"` as PUBLIC too.
                if id.value == "public" || (id.quote_style.is_none() && id.value.eq_ignore_ascii_case("public")) {
                    return Ok(0);
                }
                role_from_ident(b, id)
            }
            _ => Err(diag::syntax_error_near(".", None)),
        },
        _ => Err(diag::syntax_error_near("@", None)),
    }
}

fn grantee_keyword(kind: &GranteesType) -> &'static str {
    match kind {
        GranteesType::Role => "ROLE",
        GranteesType::Share => "SHARE",
        GranteesType::User => "USER",
        GranteesType::Group => "GROUP",
        GranteesType::Public => "PUBLIC",
        GranteesType::DatabaseRole => "DATABASE",
        GranteesType::Application => "APPLICATION",
        GranteesType::ApplicationRole => "APPLICATION",
        GranteesType::None => "",
    }
}

/// A role written as an identifier. Unquoted `CURRENT_USER`, `CURRENT_ROLE` and `SESSION_USER` are the
/// keyword roles; everything else is looked up by name (42704 `role "x" does not exist`).
pub(super) fn role_from_ident(b: &mut Binder, id: &Ident) -> Result<Oid> {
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

/// Resolves the `ON` clause (PG `objectNamesToOids` and `objectsInSchemaToOids`) and returns the
/// statement kind used for the privilege check.
pub(super) fn resolve_objects(b: &mut Binder, objects: &GrantObjects) -> Result<(ObjType, Vec<Resolved>)> {
    let env: &CatalogEnv = b.env;
    let mut out: Vec<Resolved> = Vec::new();
    // `ROUTINE` / `ALL ROUTINES IN SCHEMA` keyword of the statement text (dispatch::GRANT_ROUTINE_KEY).
    let routine_keyword: Option<String> = b.scratch.get(GRANT_ROUTINE_KEY).cloned();
    let kind = match objects {
        GrantObjects::Tables(names) => {
            for name in names {
                out.push(resolve_relation_target(b, name, false)?);
            }
            ObjType::Table
        }
        GrantObjects::Sequences(names) => {
            for name in names {
                out.push(resolve_relation_target(b, name, true)?);
            }
            ObjType::Sequence
        }
        GrantObjects::Schemas(names) if routine_keyword.as_deref() == Some("language") => {
            for name in names {
                let language = single_name(b, name)?;
                out.push(language_target(env, language)?);
            }
            ObjType::Language
        }
        GrantObjects::Schemas(names)
            if matches!(routine_keyword.as_deref(), Some("foreign-data wrapper" | "foreign server")) =>
        {
            let wrapper = routine_keyword.as_deref() == Some("foreign-data wrapper");
            for name in names {
                let name = single_name(b, name)?;
                let snap = env.snapshot();
                let addr = if wrapper {
                    let w = snap.foreign_wrapper_by_name(&name);
                    let w = w.ok_or_else(|| pgarbor_catalog::ddl::foreign::wrapper_does_not_exist(&name))?;
                    ObjectAddress::new(ObjClass::ForeignDataWrapper, w.oid)
                } else {
                    let s = snap.foreign_server_by_name(&name);
                    let s = s.ok_or_else(|| pgarbor_catalog::ddl::foreign::server_does_not_exist(&name))?;
                    ObjectAddress::new(ObjClass::ForeignServer, s.oid)
                };
                out.push(Resolved { target: GrantTarget::Object(addr), name, is_sequence: false, relation: None });
            }
            if wrapper { ObjType::ForeignDataWrapper } else { ObjType::ForeignServer }
        }
        GrantObjects::Schemas(names) if routine_keyword.as_deref() == Some("tablespace") => {
            for name in names {
                let name = single_name(b, name)?;
                let space = env.snapshot().tablespace_by_name(&name).map(|t| t.oid);
                let space = space.ok_or_else(|| cat_errors::tablespace_does_not_exist(&name))?;
                let target = GrantTarget::Object(ObjectAddress::new(ObjClass::Tablespace, space));
                out.push(Resolved { target, name, is_sequence: false, relation: None });
            }
            ObjType::Tablespace
        }
        GrantObjects::Schemas(names) if routine_keyword.as_deref() == Some("large object") => {
            for name in names {
                let text = single_name(b, name)?;
                let oid: Oid = ddl_alter_other::parse_oid(&text)?;
                out.push(Resolved {
                    target: GrantTarget::LargeObject(oid),
                    name: format!("large object {oid}"),
                    is_sequence: false,
                    relation: None,
                });
            }
            ObjType::LargeObject
        }
        GrantObjects::Schemas(names) if matches!(routine_keyword.as_deref(), Some("type" | "domain")) => {
            let domain = routine_keyword.as_deref() == Some("domain");
            for name in names {
                out.push(type_target(b, name, domain)?);
            }
            if domain {
                ObjType::Domain
            } else {
                ObjType::Type
            }
        }
        GrantObjects::Schemas(names) => {
            for name in names {
                let schema = single_name(b, name)?;
                let oid = env.namespace_oid(&schema)?;
                out.push(Resolved {
                    target: GrantTarget::Object(ObjectAddress::namespace(oid)),
                    name: schema,
                    is_sequence: false,
                    relation: None,
                });
            }
            ObjType::Schema
        }
        GrantObjects::Databases(names) => {
            for name in names {
                let database = single_name(b, name)?;
                let oid = match env.snapshot().database_by_name(&database) {
                    Some(db) => db.oid,
                    None => return Err(cat_errors::database_does_not_exist(&database)),
                };
                out.push(Resolved {
                    target: GrantTarget::Object(ObjectAddress::new(ObjClass::Database, oid)),
                    name: database,
                    is_sequence: false,
                    relation: None,
                });
            }
            ObjType::Database
        }
        GrantObjects::Function { name, arg_types } => {
            let want = if routine_keyword.as_deref() == Some("routine") { RoutineWant::Any } else { RoutineWant::Function };
            out.push(resolve_routine(b, name, arg_types, want)?);
            resolve_further_routines(b, want, &mut out)?;
            ObjType::Function
        }
        GrantObjects::Procedure { name, arg_types } => {
            out.push(resolve_routine(b, name, arg_types, RoutineWant::Procedure)?);
            resolve_further_routines(b, RoutineWant::Procedure, &mut out)?;
            ObjType::Procedure
        }
        GrantObjects::AllTablesInSchema { schemas } => {
            for schema in schemas {
                let (name, oid) = schema_target(b, env, schema)?;
                out.push(Resolved {
                    target: GrantTarget::AllTablesInSchema(oid),
                    name,
                    is_sequence: false,
                    relation: None,
                });
            }
            ObjType::Table
        }
        GrantObjects::AllSequencesInSchema { schemas } => {
            for schema in schemas {
                let (name, oid) = schema_target(b, env, schema)?;
                out.push(Resolved {
                    target: GrantTarget::AllSequencesInSchema(oid),
                    name,
                    is_sequence: true,
                    relation: None,
                });
            }
            ObjType::Sequence
        }
        GrantObjects::AllFunctionsInSchema { schemas } => {
            for schema in schemas {
                if let Some(keyword @ ("all routines" | "all procedures")) = routine_keyword.as_deref() {
                    all_routines_in_schema(b, env, schema, keyword == "all procedures", &mut out)?;
                    continue;
                }
                let (name, oid) = schema_target(b, env, schema)?;
                out.push(Resolved {
                    target: GrantTarget::AllFunctionsInSchema(oid),
                    name,
                    is_sequence: false,
                    relation: None,
                });
            }
            if routine_keyword.as_deref() == Some("all procedures") { ObjType::Procedure } else { ObjType::Function }
        }
        other => return Err(diag::syntax_error_near(&objects_token(other), None)),
    };
    Ok((kind, out))
}

/// A language named in `ON LANGUAGE` (PG `ExecGrant_Language`: only trusted languages have privileges).
fn language_target(env: &CatalogEnv, name: String) -> Result<Resolved> {
    let Some(language) = env.snapshot().language_by_name(&name) else {
        return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("language \"{name}\" does not exist")));
    };
    if !language.trusted {
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("language \"{name}\" is not trusted"))
            .with_detail("GRANT and REVOKE are not allowed on untrusted languages, because only superusers can use untrusted languages."));
    }
    Ok(Resolved {
        target: GrantTarget::Object(ObjectAddress::new(ObjClass::Language, language.oid)),
        name,
        is_sequence: false,
        relation: None,
    })
}

/// A type named in `ON TYPE` / `ON DOMAIN` (PG `get_object_address`): `ON DOMAIN` requires a domain,
/// `ON TYPE` takes any type. PostgreSQL reports no cursor position here.
fn type_target(b: &mut Binder, name: &ObjectName, domain: bool) -> Result<Resolved> {
    let ty = types::resolve_type_by_name(b, name).map_err(ddl_drop::drop_comment_position)?;
    let shown = b.qual(name)?.display();
    let snap = b.env.snapshot();
    let is_domain = match snap.type_obj(ty.oid) {
        Some(t) => t.is_domain(),
        None => pgarbor_types::catalog_data::builtin_type(ty.oid).is_some_and(|t| t.typtype == b'd'),
    };
    if domain && !is_domain {
        return Err(cat_errors::drop_not_a_domain(&shown));
    }
    Ok(Resolved {
        target: GrantTarget::Object(ObjectAddress::new(ObjClass::Type, ty.oid)),
        name: shown,
        is_sequence: false,
        relation: None,
    })
}

/// A table, view, matview or sequence named in `ON [TABLE|SEQUENCE]`. Index and composite type names
/// are rejected like PG's `ExecGrant_Relation`; a non-sequence under `SEQUENCE` is 42809.
fn resolve_relation_target(b: &mut Binder, name: &ObjectName, want_sequence: bool) -> Result<Resolved> {
    let env: &CatalogEnv = b.env;
    let qn = qualify(b, name)?;
    let schema = qn.schema.as_deref();
    let class = env.lookup_class(schema, &qn.name)?;
    let resolved = match class {
        None => return Err(cat_errors::relation_does_not_exist(schema, &qn.name)),
        Some(ClassRef::Index(_)) | Some(ClassRef::SystemIndex(_)) => {
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is an index", qn.name)));
        }
        Some(ClassRef::Sequence(oid)) => Resolved {
            target: GrantTarget::Object(ObjectAddress::relation(oid)),
            name: qn.name.clone(),
            is_sequence: true,
            relation: None,
        },
        Some(ClassRef::Relation(oid)) => {
            let rel = env.snapshot().relation(oid).ok_or_else(|| {
                PgError::internal(format!("catalog: relation {oid} missing from the snapshot"))
            })?;
            if matches!(rel.kind, RelKind::CompositeType) {
                return Err(PgError::new(
                    SqlState::WRONG_OBJECT_TYPE,
                    format!("\"{}\" is a composite type", qn.name),
                ));
            }
            if want_sequence {
                return Err(cat_errors::not_a(&qn.name, "sequence"));
            }
            Resolved {
                target: GrantTarget::Object(ObjectAddress::relation(oid)),
                name: qn.name.clone(),
                is_sequence: false,
                relation: Some(oid),
            }
        }
    };
    Ok(resolved)
}

/// The routines after the first (dispatch::GRANT_FURTHER_ROUTINES_KEY).
fn resolve_further_routines(b: &mut Binder, want: RoutineWant, out: &mut Vec<Resolved>) -> Result<()> {
    let Some(further) = b.scratch.get(GRANT_FURTHER_ROUTINES_KEY).cloned() else { return Ok(()) };
    for statement in crate::parser::parse(&further)? {
        let Parsed::Ast(ast) = &statement.parsed else { continue };
        if let Statement::Grant(Grant { objects: Some(GrantObjects::Function { name, arg_types }), .. }) = &**ast {
            out.push(resolve_routine(b, name, arg_types, want)?);
        }
    }
    Ok(())
}

/// A function or procedure with optional argument types (PG `LookupFuncWithArgs`).
/// No argument list: the name must be unique (42725). With arguments: an exact match on the IN
/// argument types (42883 when none). sqlparser cannot tell `f()` from `f`, so an empty list means
/// "no argument list".
fn resolve_routine(b: &mut Binder, name: &ObjectName, arg_types: &[DataType], want: RoutineWant) -> Result<Resolved> {
    let env: &CatalogEnv = b.env;
    // PG reports a missing ROUTINE as "function ... does not exist" (parse_func.c).
    let word = if want == RoutineWant::Procedure { "procedure" } else { "function" };
    let qn = qualify(b, name)?;
    let schema = qn.schema.as_deref();
    let candidates = env.function_candidates(schema, &qn.name)?;
    let unspecified = arg_types.is_empty();
    let arg_types = match arg_types {
        [DataType::Custom(name, _)] if name.to_string().trim_matches('"') == crate::parser::NO_ARGUMENTS_TYPE => &[],
        _ => arg_types,
    };
    let (oid, kind, arg_oids): (Oid, ProcKind, Vec<Oid>) = if unspecified {
        match candidates.as_slice() {
            [] => return Err(cat_errors::no_function_named(word, &qn.display())),
            [only] => (only.oid, only.kind, only.arg_types.clone()),
            _ => return Err(cat_errors::function_name_not_unique(&qn.display())),
        }
    } else {
        let mut wanted: Vec<Oid> = Vec::with_capacity(arg_types.len());
        for dt in arg_types {
            wanted.push(types::resolve_data_type(b, dt, None)?.id.oid);
        }
        let found = candidates.iter().find(|c| c.arg_types == wanted).map(|c| (c.oid, c.kind));
        match found {
            Some((oid, kind)) => (oid, kind, wanted),
            None => {
                let sig = routine_signature(b, &qn, &wanted);
                return Err(PgError::new(
                    SqlState::UNDEFINED_FUNCTION,
                    format!("{word} {sig} does not exist"),
                ));
            }
        }
    };
    if want == RoutineWant::Function && kind == ProcKind::Procedure {
        let sig = routine_signature(b, &qn, &arg_oids);
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("{sig} is not a function")));
    }
    if want == RoutineWant::Procedure && kind != ProcKind::Procedure {
        let sig = routine_signature(b, &qn, &arg_oids);
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("{sig} is not a procedure")));
    }
    Ok(Resolved {
        target: GrantTarget::Object(ObjectAddress::proc(oid)),
        name: qn.name.clone(),
        is_sequence: false,
        relation: None,
    })
}

/// `name(type, type)` as PG `func_signature_string` prints it.
fn routine_signature(b: &Binder, qn: &QualName, arg_oids: &[Oid]) -> String {
    let names: Vec<String> = arg_oids.iter().map(|oid| b.type_name(TypeId { oid: *oid, typmod: -1 })).collect();
    format!("{}({})", qn.display(), names.join(", "))
}

/// `ALL ROUTINES | PROCEDURES IN SCHEMA s` (PG `objectsInSchemaToOids`): one object target per function,
/// aggregate and procedure of the schema, or only per procedure, in OID order. Listed here because the
/// catalog's schema-wide targets exclude procedures.
fn all_routines_in_schema(
    b: &mut Binder,
    env: &CatalogEnv,
    schema: &ObjectName,
    procedures: bool,
    out: &mut Vec<Resolved>,
) -> Result<()> {
    let (_, oid) = schema_target(b, env, schema)?;
    let builtin = env.snapshot().builtin_routines(oid);
    for p in builtin.filter(|p| !procedures || matches!(p.kind, ProcKind::Procedure)) {
        out.push(Resolved {
            target: GrantTarget::Object(ObjectAddress::proc(p.oid)),
            name: p.name.to_string(),
            is_sequence: false,
            relation: None,
        });
    }
    let data = env.snapshot().data();
    let routine = |f: &&Function| f.namespace == oid && (!procedures || f.kind == FuncKind::Procedure);
    for f in data.functions.values().filter(routine) {
        out.push(Resolved {
            target: GrantTarget::Object(ObjectAddress::proc(f.oid)),
            name: f.name.clone(),
            is_sequence: false,
            relation: None,
        });
    }
    Ok(())
}

/// Schema for an `ALL ... IN SCHEMA` target: (name, OID), 3F000 when missing, 42501 without USAGE.
fn schema_target(b: &mut Binder, env: &CatalogEnv, name: &ObjectName) -> Result<(String, Oid)> {
    let schema = single_name(b, name)?;
    let oid = env.namespace_for_use(&schema)?;
    Ok((schema, oid))
}

/// Column attnums for `GRANT priv (cols) ON obj` (PG `expand_col_privileges`). A sequence is a relation
/// with the columns in [`SEQUENCE_COLUMNS`] and the system columns in [`SYSTEM_COLUMNS`], so its column
/// lists resolve against both.
pub(super) fn column_attnums(env: &CatalogEnv, obj: &Resolved, names: &[String]) -> Result<Vec<i16>> {
    if matches!(obj.target, GrantTarget::AllTablesInSchema(_)) {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "column privileges in GRANT ... ON ALL TABLES IN SCHEMA are not supported",
        ));
    }
    let rel = match obj.relation {
        Some(oid) => env.snapshot().relation(oid),
        None => None,
    };
    let mut out: Vec<i16> = Vec::with_capacity(names.len());
    for name in names {
        let attnum = if obj.is_sequence {
            SEQUENCE_COLUMNS
                .iter()
                .position(|c| *c == name)
                .map(|i| (i + 1) as i16)
                .or_else(|| SYSTEM_COLUMNS.iter().find(|(_, n)| *n == name).map(|(a, _)| *a))
        } else {
            rel.and_then(|r| r.column_by_name(name).map(|c| c.attnum).or_else(|| r.system_column(name)))
        };
        match attnum {
            Some(attnum) => out.push(attnum),
            None => return Err(cat_errors::column_of_relation_does_not_exist(name, &obj.name)),
        }
    }
    Ok(out)
}

/// A possibly qualified name, rejecting another database (0A000 `cross-database references`).
fn qualify(b: &mut Binder, name: &ObjectName) -> Result<QualName> {
    let qn = b.qual(name)?;
    if let Some(catalog) = &qn.catalog
        && *catalog != b.ctx.session.database {
            return Err(diag::cross_database(&format!("{catalog}.{}", qn.display()), qn.pos));
        }
    Ok(qn)
}

/// A single unqualified identifier (databases, schemas); anything dotted is a syntax error.
fn single_name(b: &mut Binder, name: &ObjectName) -> Result<String> {
    match name.0.as_slice() {
        [ObjectNamePart::Identifier(id)] => Ok(b.ident(id)),
        _ => Err(diag::syntax_error_near(".", None)),
    }
}

/// WARNING with the GRANT SQLSTATE (PG `ereport(WARNING, ERRCODE_INVALID_GRANT_OPERATION)`).
pub(super) fn warning(message: String) -> PgError {
    PgError::new(INVALID_GRANT_OPERATION, message).with_severity(Severity::Warning)
}

/// The first whitespace-separated word of a keyword rendering (syntax error token).
fn first_word(text: &str) -> &str {
    text.split_whitespace().next().unwrap_or(text)
}

/// The token PostgreSQL reports for an `ON` object kind it does not accept.
fn objects_token(objects: &GrantObjects) -> String {
    let text = objects.to_string();
    let mut words = text.split_whitespace();
    match objects {
        GrantObjects::AllViewsInSchema { .. }
        | GrantObjects::AllMaterializedViewsInSchema { .. }
        | GrantObjects::AllExternalTablesInSchema { .. } => {
            words.next();
            words.next().unwrap_or("").to_string()
        }
        _ => words.next().unwrap_or("").to_string(),
    }
}
