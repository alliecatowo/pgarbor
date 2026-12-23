//! Definition and description functions (`pg_get_*def`, `pg_get_expr`, function text, `pg_describe_object`,
//! `obj_description`, ...). Lease CAT-46 (sonnet: many small functions, exact PG outputs). Sizes, sequence
//! info, index properties, keywords and option helpers live in `introspect.rs` (CAT-49). PG sources: `utils/adt/ruleutils.c`, `utils/adt/misc.c`,
//! `commands/comment.c` (`GetComment`), `catalog/objectaddress.c` (`pg_describe_object`,
//! `pg_identify_object*`), `utils/adt/dbsize.c`, `utils/adt/amutils.c`, `utils/adt/format_type.c`,
//! `utils/adt/regproc.c`, `commands/sequence.c`, `parser/keywords.c`.
//! Definition text comes from `crate::deparse` (CAT-26).
//!
//! | proc | behavior |
//! |---|---|
//! | `pg_get_expr(pg_node_tree, oid [, bool])` | first argument unchanged (see `sysfuncs/mod.rs`) |
//! | `pg_get_constraintdef(oid [, bool])` | `deparse::constraintdef`; unknown OID -> NULL |
//! | `pg_get_indexdef(oid)`, `pg_get_indexdef(oid, int, bool)` | `deparse::indexdef`; the 3-arg form with column number |
//! | `pg_get_viewdef(oid)`, `(oid, bool)`, `(oid, int)`, `(text)`, `(text, bool)` | `deparse::viewdef`; text forms resolve via `reg_lookup_impl(Class)`; non-view -> 42809? PG returns NULL for unknown OID and raises `"t" is not a view` for non-view relations: follow PG |
//! | `pg_get_ruledef(oid [, bool])` | for view rules: `CREATE RULE "_RETURN" AS ON SELECT TO t DO INSTEAD <viewdef>`-style text from `pg_rewrite` row (rule OID = view OID); unknown -> NULL |
//! | `pg_get_triggerdef(oid [, bool])` | `deparse::triggerdef`; NULL for an unknown OID |
//! | `pg_get_function_arguments(oid)`, `pg_get_function_identity_arguments(oid)`, `pg_get_function_result(oid)`, `pg_get_functiondef(oid)`, `pg_get_function_sqlbody(oid)`, `pg_get_function_arg_default(oid, int)` | `deparse::*`; builtin functions work too (`BuiltinProc`) |
//! | `pg_get_serial_sequence(text, text)` | table name resolved via `reg_lookup_impl(Class)`, column by name (42703 `column "x" of relation "t" does not exist`), result via `deparse::serial_sequence`; a table that does not exist -> 42P01 |
//! | `pg_get_userbyid(oid)` | role name, unknown -> `unknown (OID=<n>)` |
//! | `pg_get_partkeydef`, `pg_get_partition_constraintdef`, `pg_get_replica_identity_index(oid)` | key text / implicit partition constraint / the replica-identity index regclass or NULL |
//! | `pg_get_statisticsobjdef*` | `ddl::statistics`; NULL for an unknown OID |
//! | `pg_describe_object(oid, oid, int)` | `describe::describe(ObjectAddress{class from classid, oid, sub_id})`; unknown -> NULL |
//! | `pg_identify_object(oid, oid, int)` | record `(type text, schema text, name text, identity text)` using `describe::type_description` and the PG identity text (`public.t`, `public.t.col`, `postgres`) |
//! | `pg_identify_object_as_address(oid, oid, int)` | record `(type, object_names text[], object_args text[])` |
//! | `pg_get_object_address(text, text[], text[])` | `Err(unimplemented)` |
//! | `obj_description(oid, name)`, `obj_description(oid)`, `col_description(oid, int)`, `shobj_description(oid, name)` | `snapshot.description(DescriptionKey{..})` with classoid from the catalog NAME (`pg_class` 1259, `pg_type` 1247, `pg_proc` 1255, `pg_namespace` 2615, `pg_constraint` 2606, `pg_database` 1262, `pg_authid` 1260); one-arg `obj_description` is deprecated and returns NULL; missing -> NULL |
use crate::ddl::common::system_column_attnum;
use crate::ddl::seclabel::SEQUENCE_COLUMNS;
use crate::model::FuncArg;
use crate::printer::{PrintStyle, TextOwner};
use super::CatalogCallCtx;
use crate::deparse;
use crate::describe;
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::class_oid;
use crate::model::{ArgMode, DescriptionKey, ObjClass, ObjectAddress, Persistence, RelKind, ReplicaIdentity};
use crate::snapshot::ClassRef;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::array::Array;
use pgarbor_types::catalog_data::{self, BuiltinProc};
use pgarbor_types::context::RegKind;
use pgarbor_types::text::format::quote_identifier;
use pgarbor_types::{oids, Datum, TypeEnv};

/// Scalar procs handled here.
// CONTRACT
pub const NAMES: &[&str] = &[
    "pg_get_expr",
    "pg_get_constraintdef",
    "pg_get_indexdef",
    "pg_get_viewdef",
    "pg_get_ruledef",
    "pg_get_triggerdef",
    "pg_get_function_arguments",
    "pg_get_function_identity_arguments",
    "pg_get_function_result",
    "pg_get_functiondef",
    "pg_get_function_sqlbody",
    "pg_get_function_arg_default",
    "pg_get_serial_sequence",
    "pg_get_userbyid",
    "pg_get_partkeydef",
    "pg_get_partition_constraintdef",
    "pg_get_replica_identity_index",
    "pg_relation_is_publishable",
    "pg_get_statisticsobjdef",
    "pg_get_statisticsobjdef_columns",
    "pg_get_statisticsobjdef_expressions",
    "pg_describe_object",
    "pg_identify_object",
    "pg_identify_object_as_address",
    "pg_get_object_address",
    "obj_description",
    "col_description",
    "shobj_description",
];

/// Set-returning procs among [`NAMES`].
// CONTRACT
pub const SET_NAMES: &[&str] = &[
];

/// Scalar dispatch on `proc.name` (module docs table).
// CONTRACT
pub fn call(ctx: &CatalogCallCtx, proc: &BuiltinProc, args: &[Datum]) -> Result<Datum> {
    let env = ctx.env;
    // Every function here is strict in PostgreSQL; tolerate callers that did not short-circuit.
    if args.iter().any(Datum::is_null) {
        return Ok(Datum::Null);
    }
    match proc.name {
        "pg_get_expr" => pg_get_expr(env, args),
        "pg_get_constraintdef" => {
            let Some(oid) = arg_oid(args, 0) else { return Ok(Datum::Null) };
            Ok(opt_text(deparse::constraintdef(env, oid, pretty_arg(args, 1))?))
        }
        "pg_get_indexdef" => {
            let Some(oid) = arg_oid(args, 0) else { return Ok(Datum::Null) };
            if args.len() >= 3 {
                let col = arg_int(args, 1).unwrap_or(0).max(0) as usize;
                Ok(opt_text(deparse::indexdef(env, oid, Some(col), pretty_arg(args, 2))?))
            } else {
                Ok(opt_text(deparse::indexdef(env, oid, None, false)?))
            }
        }
        "pg_get_viewdef" => viewdef_call(ctx, args),
        "pg_get_ruledef" => {
            let Some(oid) = arg_oid(args, 0) else { return Ok(Datum::Null) };
            Ok(opt_text(ruledef(ctx, oid, pretty_arg(args, 1))?))
        }
        // NULL for an unknown trigger OID (PG `pg_get_triggerdef_worker` with missing_ok).
        "pg_get_triggerdef" => {
            let Some(oid) = arg_oid(args, 0) else { return Ok(Datum::Null) };
            Ok(opt_text(deparse::triggerdef(env, oid, pretty_arg(args, 1))?))
        }
        "pg_get_function_arguments" => func_text(args, |o| deparse::function_arguments(env, o)),
        "pg_get_function_identity_arguments" => func_text(args, |o| deparse::function_identity_arguments(env, o)),
        "pg_get_function_result" => func_text(args, |o| deparse::function_result(env, o)),
        "pg_get_functiondef" => func_text(args, |o| deparse::functiondef(env, o)),
        "pg_get_function_sqlbody" => {
            let Some(oid) = arg_oid(args, 0) else { return Ok(Datum::Null) };
            let body = env.snapshot().function(oid).and_then(|f| f.sql_body.as_ref().map(|b| (f, b)));
            Ok(opt_text(body.map(|(f, b)| deparse::routine_body(env, f, b)).transpose()?))
        }
        "pg_get_function_arg_default" => {
            let (Some(oid), Some(nth)) = (arg_oid(args, 0), arg_int(args, 1)) else { return Ok(Datum::Null) };
            Ok(opt_text(function_arg_default(env, oid, nth)?))
        }
        "pg_get_serial_sequence" => serial_sequence_call(env, args),
        "pg_get_userbyid" => {
            let Some(oid) = arg_oid(args, 0) else { return Ok(Datum::Null) };
            Ok(Datum::Text(match env.snapshot().role_name(oid) {
                Some(n) => n.to_string(),
                None => format!("unknown (OID={oid})"),
            }))
        }
        "pg_get_partkeydef" => {
            let Some(oid) = arg_oid(args, 0) else { return Ok(Datum::Null) };
            Ok(opt_text(partkeydef(env, oid)?))
        }
        "pg_get_partition_constraintdef" => {
            let Some(oid) = arg_oid(args, 0) else { return Ok(Datum::Null) };
            Ok(opt_text(crate::partition::constraint_def(env, oid)?))
        }
        "pg_relation_is_publishable" => {
            // NULL for an OID with no pg_class row; otherwise true only for ordinary permanent
            // tables and partitioned tables outside the system catalogs.
            let Some(oid) = arg_oid(args, 0) else { return Ok(Datum::Null) };
            Ok(match env.snapshot().relation(oid) {
                Some(r) => Datum::Bool(
                    matches!(r.kind, RelKind::Table | RelKind::PartitionedTable)
                        && r.persistence == Persistence::Permanent
                        && oid >= pgarbor_common::FIRST_NORMAL_OID,
                ),
                None => Datum::Null,
            })
        }
        "pg_get_replica_identity_index" => {
            let Some(oid) = arg_oid(args, 0) else { return Ok(Datum::Null) };
            Ok(match replica_identity_index(env, oid) {
                Some(i) => Datum::Oid(i),
                None => Datum::Null,
            })
        }
        "pg_get_statisticsobjdef" | "pg_get_statisticsobjdef_columns" => {
            let Some(oid) = arg_oid(args, 0) else { return Ok(Datum::Null) };
            let columns_only = proc.name == "pg_get_statisticsobjdef_columns";
            Ok(opt_text(crate::ddl::statistics::statistics_definition(env, oid, columns_only)?))
        }
        "pg_get_statisticsobjdef_expressions" => {
            let Some(oid) = arg_oid(args, 0) else { return Ok(Datum::Null) };
            Ok(match crate::ddl::statistics::statistics_expressions(env, oid)? {
                Some(list) => crate::vrel::rowbuild::d::text_array(&list),
                None => Datum::Null,
            })
        }
        "pg_describe_object" => {
            let Some(addr) = address_args(args)? else { return Ok(Datum::Null) };
            Ok(opt_text(describe::describe(env, &addr)?))
        }
        "pg_identify_object" => {
            let Some(addr) = address_args(args)? else { return Ok(Datum::Null) };
            let ty = describe::type_description(env, &addr)?;
            let ident = match ty {
                Some(_) => identify(env, &addr)?,
                None => None,
            };
            Ok(match (ty, ident) {
                (Some(t), Some(i)) => Datum::Record(vec![
                    Datum::text(t),
                    opt_text(i.schema.map(|s| qi(&s)).transpose()?),
                    opt_text(i.name.map(|n| qi(&n)).transpose()?),
                    Datum::Text(i.identity),
                ]),
                _ => Datum::Record(vec![Datum::text(missing_type_word(addr.class)), Datum::Null, Datum::Null, Datum::Null]),
            })
        }
        "pg_identify_object_as_address" => {
            let Some(addr) = address_args(args)? else { return Ok(Datum::Null) };
            let ty = describe::type_description(env, &addr)?;
            let ident = match ty {
                Some(_) => identify(env, &addr)?,
                None => None,
            };
            Ok(match (ty, ident) {
                (Some(t), Some(i)) => Datum::Record(vec![Datum::text(t), text_array(i.names), text_array(i.args)]),
                _ => Datum::Record(vec![Datum::text(missing_type_word(addr.class)), Datum::Null, Datum::Null]),
            })
        }
        "pg_get_object_address" => object_address_record(env, args),
        "obj_description" => {
            if args.len() < 2 {
                // Deprecated one-argument form: any catalog's object-level row for this oid.
                let Some(oid) = arg_oid(args, 0) else { return Ok(Datum::Null) };
                return Ok(match env.snapshot().description_of_object(oid) {
                    Some(s) => Datum::Text(s.to_string()),
                    None => Datum::Null,
                });
            }
            let (Some(oid), Some(cat)) = (arg_oid(args, 0), args[1].as_str()) else { return Ok(Datum::Null) };
            Ok(match catalog_classoid(cat) {
                Some(c) => description(env, oid, c, 0),
                None => Datum::Null,
            })
        }
        "col_description" => {
            let (Some(oid), Some(sub)) = (arg_oid(args, 0), arg_int(args, 1)) else { return Ok(Datum::Null) };
            Ok(description(env, oid, class_oid::PG_CLASS, sub))
        }
        "shobj_description" => {
            let (Some(oid), Some(cat)) = (arg_oid(args, 0), args.get(1).and_then(Datum::as_str)) else {
                return Ok(Datum::Null);
            };
            Ok(match catalog_classoid(cat) {
                Some(c) if matches!(c, class_oid::PG_DATABASE | class_oid::PG_AUTHID | class_oid::PG_TABLESPACE) => {
                    description(env, oid, c, 0)
                }
                _ => Datum::Null,
            })
        }
        other => Err(PgError::internal(format!("function {other} is not a definition function"))),
    }
}

/// Set-returning dispatch: this file has no set-returning procs ([`SET_NAMES`] is empty), so any
/// call is an internal error.
// CONTRACT
#[allow(unused_variables)]
pub fn call_set(ctx: &CatalogCallCtx, proc: &BuiltinProc, args: &[Datum]) -> Result<Vec<Datum>> {
    Err(PgError::internal(format!("function {} is not a set-returning definition function", proc.name)))
}

// ------------------------------------------------------------------ argument helpers

fn arg_oid(args: &[Datum], i: usize) -> Option<Oid> {
    match args.get(i)? {
        Datum::Oid(v) => Some(*v),
        Datum::Int4(v) => Some(*v as u32),
        Datum::Int8(v) => Some(*v as u32),
        _ => None,
    }
}

fn arg_int(args: &[Datum], i: usize) -> Option<i32> {
    match args.get(i)? {
        Datum::Int4(v) => Some(*v),
        Datum::Int2(v) => Some(i32::from(*v)),
        Datum::Int8(v) => Some(*v as i32),
        _ => None,
    }
}

fn pretty_arg(args: &[Datum], i: usize) -> bool {
    args.get(i).and_then(Datum::as_bool).unwrap_or(false)
}

fn opt_text(s: Option<String>) -> Datum {
    match s {
        Some(s) => Datum::Text(s),
        None => Datum::Null,
    }
}

fn text_array(items: Vec<String>) -> Datum {
    Datum::array(Array::from_vec(oids::TEXT, items.into_iter().map(Datum::Text).collect()))
}

fn func_text(args: &[Datum], f: impl FnOnce(Oid) -> Result<Option<String>>) -> Result<Datum> {
    match arg_oid(args, 0) {
        Some(oid) => Ok(opt_text(f(oid)?)),
        None => Ok(Datum::Null),
    }
}

fn qi(s: &str) -> Result<String> {
    quote_identifier(s)
}

fn qual(schema: &str, name: &str) -> Result<String> {
    Ok(format!("{}.{}", qi(schema)?, qi(name)?))
}

fn nsname(env: &CatalogEnv, ns: Oid) -> String {
    env.snapshot().namespace(ns).map(|n| n.name.clone()).unwrap_or_default()
}

/// PG `get_namespace_name_or_temp`: object identities and addresses name the session's own temporary
/// schema `pg_temp`. The `schema` column of `pg_identify_object` keeps the physical name.
fn nsname_or_temp(env: &CatalogEnv, ns: Oid) -> String {
    if env.existing_temp_namespace() == Some(ns) {
        "pg_temp".to_string()
    } else {
        nsname(env, ns)
    }
}

/// `(classid, objid, objsubid)` argument triple. Unknown class -> XX000 like `getObjectDescription`.
/// Object type words PG accepts (`ObjectTypeMap` in `catalog/objectaddress.c`).
const OBJECT_TYPE_WORDS: &[&str] = &[
    "table", "index", "sequence", "view", "materialized view", "foreign table", "table column",
    "foreign table column", "aggregate", "function", "procedure", "type", "cast", "collation",
    "table constraint", "domain constraint", "conversion", "default value", "language", "large object",
    "operator", "operator class", "operator family", "access method", "operator of access method",
    "function of access method", "rule", "trigger", "schema", "text search parser", "text search dictionary",
    "text search template", "text search configuration", "role", "database", "tablespace",
    "foreign-data wrapper", "server", "user mapping", "default acl", "extension", "event trigger",
    "parameter ACL", "policy", "publication", "publication namespace", "publication relation", "subscription",
    "transform", "statistics object",
];

/// `pg_get_object_address(type, names, args)` (PG `pg_get_object_address`, `get_object_address_unqualified`).
/// Only the types named by a one-element name list that PGArbor models are resolved here; the args array
/// is not used by these types, as in PG. Other known types stay CAT-46 work and are unimplemented.
fn object_address_record(env: &CatalogEnv, args: &[Datum]) -> Result<Datum> {
    let (Some(Datum::Text(ttype)), Some(Datum::Array(names))) = (args.first(), args.get(1)) else {
        return Ok(Datum::Null);
    };
    if !OBJECT_TYPE_WORDS.contains(&ttype.as_str()) {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("unrecognized object type \"{ttype}\""),
        ));
    }
    if names.items.iter().any(Datum::is_null) {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "name or argument lists may not contain nulls",
        ));
    }
    if names.items.is_empty() {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "name list length must be at least 1"));
    }
    let parts: Vec<String> = names.items.iter().filter_map(|d| d.as_str().map(str::to_string)).collect();
    if let Some(address) = relation_object_address(env, ttype, &parts)? {
        return Ok(address);
    }
    let [Datum::Text(name)] = names.items.as_slice() else {
        if names.items.len() != 1 && matches!(ttype.as_str(), "event trigger" | "role" | "database" | "schema") {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "name list length must be exactly 1"));
        }
        return Err(PgError::unimplemented("CAT-46", format!("pg_get_object_address for {ttype}")));
    };
    let snap = env.snapshot();
    let (class, oid) = match ttype.as_str() {
        "event trigger" => match snap.event_triggers().find(|t| t.name == *name) {
            Some(t) => (ObjClass::EventTrigger, t.oid),
            None => {
                return Err(PgError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("event trigger \"{name}\" does not exist"),
                ))
            }
        },
        "role" => match snap.role_by_name(name) {
            Some(r) => (ObjClass::Role, r.oid),
            None => return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("role \"{name}\" does not exist"))),
        },
        "database" => match snap.database_by_name(name) {
            Some(d) => (ObjClass::Database, d.oid),
            None => {
                return Err(PgError::new(
                    SqlState(*b"3D000"),
                    format!("database \"{name}\" does not exist"),
                ))
            }
        },
        "schema" => match snap.namespace_by_name(name) {
            Some(n) => (ObjClass::Namespace, n.oid),
            None => return Err(PgError::new(SqlState(*b"3F000"), format!("schema \"{name}\" does not exist"))),
        },
        _ => return Err(PgError::unimplemented("CAT-46", format!("pg_get_object_address for {ttype}"))),
    };
    Ok(Datum::Record(vec![Datum::Oid(class.classid()), Datum::Oid(oid), Datum::Int4(0)]))
}

/// `pg_get_object_address` for the relation kinds and `table column` (PG `get_object_address_relobject`,
/// `get_object_address_attribute`): the relation must exist and have the kind the type word names.
/// `None` for any other type word.
fn relation_object_address(env: &CatalogEnv, ttype: &str, parts: &[String]) -> Result<Option<Datum>> {
    let kinds: &[RelKind] = match ttype {
        "table" => &[RelKind::Table, RelKind::PartitionedTable],
        "index" => &[RelKind::Index, RelKind::PartitionedIndex],
        "sequence" => &[RelKind::Sequence],
        "view" => &[RelKind::View],
        "materialized view" => &[RelKind::MatView],
        "foreign table" => &[RelKind::ForeignTable],
        "table column" => return column_object_address(env, parts).map(Some),
        _ => return Ok(None),
    };
    let (oid, name) = resolve_relation_text(env, &quoted_qualified_name(parts))?;
    let snap = env.snapshot();
    let Some(rel) = snap.relation(oid) else { return Ok(None) };
    if !kinds.contains(&rel.kind) {
        let article = if ttype.starts_with(['a', 'e', 'i', 'o', 'u']) { "an" } else { "a" };
        return Err(PgError::new(
            SqlState::WRONG_OBJECT_TYPE,
            format!("\"{name}\" is not {article} {ttype}"),
        ));
    }
    Ok(Some(Datum::Record(vec![Datum::Oid(class_oid::PG_CLASS), Datum::Oid(oid), Datum::Int4(0)])))
}

/// `table column` of `pg_get_object_address`: the last name is the column, the others name its relation.
fn column_object_address(env: &CatalogEnv, parts: &[String]) -> Result<Datum> {
    let Some((column, relation)) = parts.split_last().filter(|(_, rel)| !rel.is_empty()) else {
        return Err(PgError::new(SqlState::SYNTAX_ERROR, "column name must be qualified"));
    };
    let (oid, _) = resolve_relation_text(env, &quoted_qualified_name(relation))?;
    let snap = env.snapshot();
    // As in `pg_attribute`: the relation's columns, its system columns, or the columns of a sequence.
    let attnum = snap.relation(oid).and_then(|rel| rel.column_by_name(column)).map(|c| c.attnum).or_else(|| {
        let (_, _, kind) = snap.class_identity(oid)?;
        if kind.has_system_columns() && let Some(attnum) = system_column_attnum(column) {
            return Some(attnum);
        }
        let at = SEQUENCE_COLUMNS.iter().position(|name| kind == RelKind::Sequence && *name == column.as_str())?;
        i16::try_from(at + 1).ok()
    });
    let Some(attnum) = attnum else {
        return Err(PgError::new(
            SqlState::UNDEFINED_COLUMN,
            format!("column \"{column}\" of relation \"{}\" does not exist", relation.join(".")),
        ));
    };
    Ok(Datum::Record(vec![Datum::Oid(class_oid::PG_CLASS), Datum::Oid(oid), Datum::Int4(i32::from(attnum))]))
}

/// A qualified name as SQL text, every part double-quoted, for the name resolvers that take text.
fn quoted_qualified_name(parts: &[String]) -> String {
    parts.iter().map(|p| format!("\"{}\"", p.replace('"', "\"\""))).collect::<Vec<_>>().join(".")
}

fn address_args(args: &[Datum]) -> Result<Option<ObjectAddress>> {
    let (Some(classid), Some(objid), Some(sub)) = (arg_oid(args, 0), arg_oid(args, 1), arg_int(args, 2)) else {
        return Ok(None);
    };
    let class = ObjClass::from_classid(classid)
        .ok_or_else(|| PgError::internal(format!("unsupported object class: {classid}")))?;
    Ok(Some(ObjectAddress { class, oid: objid, sub_id: sub }))
}

// ------------------------------------------------------------------ descriptions

fn catalog_classoid(name: &str) -> Option<Oid> {
    Some(match name {
        "pg_am" => class_oid::PG_AM,
        "pg_attrdef" => class_oid::PG_ATTRDEF,
        "pg_authid" => class_oid::PG_AUTHID,
        "pg_cast" => class_oid::PG_CAST,
        "pg_class" => class_oid::PG_CLASS,
        "pg_collation" => class_oid::PG_COLLATION,
        "pg_constraint" => class_oid::PG_CONSTRAINT,
        "pg_conversion" => ObjClass::Conversion.classid(),
        "pg_event_trigger" => ObjClass::EventTrigger.classid(),
        "pg_publication" => ObjClass::Publication.classid(),
        "pg_publication_rel" => ObjClass::PublicationRel.classid(),
        "pg_publication_namespace" => ObjClass::PublicationNamespace.classid(),
        "pg_subscription" => ObjClass::Subscription.classid(),
        "pg_foreign_data_wrapper" => ObjClass::ForeignDataWrapper.classid(),
        "pg_foreign_server" => ObjClass::ForeignServer.classid(),
        "pg_user_mapping" => ObjClass::UserMapping.classid(),
        "pg_policy" => ObjClass::Policy.classid(),
        "pg_statistic_ext" => ObjClass::Statistic.classid(),
        "pg_ts_config" => ObjClass::TsConfig.classid(),
        "pg_ts_dict" => ObjClass::TsDictionary.classid(),
        "pg_ts_parser" => 3601,
        "pg_ts_template" => 3764,
        "pg_database" => class_oid::PG_DATABASE,
        "pg_extension" => class_oid::PG_EXTENSION,
        "pg_language" => class_oid::PG_LANGUAGE,
        "pg_largeobject" => crate::large_object::CLASS_ID,
        "pg_namespace" => class_oid::PG_NAMESPACE,
        "pg_opclass" => class_oid::PG_OPCLASS,
        "pg_operator" => class_oid::PG_OPERATOR,
        "pg_opfamily" => class_oid::PG_OPFAMILY,
        "pg_proc" => class_oid::PG_PROC,
        "pg_rewrite" => class_oid::PG_REWRITE,
        "pg_tablespace" => class_oid::PG_TABLESPACE,
        "pg_trigger" => class_oid::PG_TRIGGER,
        "pg_type" => class_oid::PG_TYPE,
        _ => return None,
    })
}

fn description(env: &CatalogEnv, objoid: Oid, classoid: Oid, objsubid: i32) -> Datum {
    match env.snapshot().description(&DescriptionKey { objoid, classoid, objsubid }) {
        Some(s) => Datum::Text(s.to_string()),
        None => Datum::Null,
    }
}

// ------------------------------------------------------------------ names

/// PG `stringToQualifiedNameList`.
fn split_qualified_name(s: &str) -> Result<Vec<String>> {
    crate::typeenv::parse_names(s, pgarbor_types::text::encoding::UTF8)
}

/// Resolve a relation name given as text (`RangeVarGetRelid(.., missing_ok = false)`); also returns
/// the bare relation name for messages.
pub(super) fn resolve_relation_text(env: &CatalogEnv, text: &str) -> Result<(Oid, String)> {
    let parts = split_qualified_name(text)?;
    let (schema, name) = env.relation_name(&parts)?;
    match env.reg_lookup_impl(RegKind::Class, text)? {
        Some(oid) => Ok((oid, name.to_string())),
        None => {
            if let Some(s) = schema {
                if !s.starts_with("pg_temp") && env.snapshot().namespace_by_name(s).is_none() {
                    return Err(errors::schema_does_not_exist(s));
                }
            }
            Err(errors::relation_does_not_exist(schema, name))
        }
    }
}

// ------------------------------------------------------------------ view / rule / serial

/// `pg_get_expr(node_tree, relation [, pretty])`. An expression column holds text the scan already printed
/// for this session (`crate::printer`), so only the pretty form is printed again.
fn pg_get_expr(env: &CatalogEnv, args: &[Datum]) -> Result<Datum> {
    let (Some(text), Some(rel)) = (args.first().and_then(Datum::as_str), arg_oid(args, 1)) else {
        return Ok(Datum::Null);
    };
    let snap = env.snapshot();
    if rel != 0 && snap.class_identity(rel).is_none() {
        return Ok(Datum::Null);
    }
    if rel != 0 {
        env.check_expr_relations(text)?;
    }
    // A partition bound holds constants only.
    if !pretty_arg(args, 2) || text.starts_with("FOR VALUES") || text == "DEFAULT" {
        return Ok(Datum::text(&deparse::case_layout(text)));
    }
    let style = PrintStyle::new(true);
    if rel == 0 {
        // The CHECK of a domain is over `VALUE`, whose type only the domain knows.
        let checks = snap.data().constraints.values().filter(|c| c.is_domain_constraint());
        let same = checks.filter_map(|c| Some((c, c.check.as_ref()?))).find(|(c, e)| env.list_stored(c.text_owner(), e) == text);
        if let Some((c, check)) = same {
            return Ok(Datum::text(&deparse::case_layout(&env.print_stored(c.text_owner(), check, style)?)));
        }
    }
    // `indexprs`, `partexprs`, `stxexprs` and `proargdefaults` hold a list.
    let items = split_top_level_commas(text);
    let printed = items.iter().map(|item| env.restyle_text(rel, item.trim(), style)).collect::<Result<Vec<_>>>()?;
    Ok(Datum::text(&deparse::case_layout(&printed.join(", "))))
}

fn viewdef_call(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let env = ctx.env;
    let rel = match args.first() {
        Some(Datum::Text(name)) => resolve_relation_text(env, name)?.0,
        _ => match arg_oid(args, 0) {
            Some(oid) => oid,
            None => return Ok(Datum::Null),
        },
    };
    // (.., int) is the wrap-column form, which PG prints pretty; a negative column never wraps.
    let wrap = match args.get(1) {
        Some(Datum::Int4(column)) => Some(usize::try_from(*column).unwrap_or(usize::MAX)),
        Some(Datum::Bool(true)) => Some(0),
        _ => None,
    };
    let style = PrintStyle { pretty: wrap.is_some(), wrap_column: wrap.unwrap_or(0) };
    Ok(opt_text(viewdef_checked(env, rel, style)?))
}

/// PG returns NULL for unknown OIDs and for relations without a `_RETURN` rule.
fn viewdef_checked(env: &CatalogEnv, rel: Oid, style: PrintStyle) -> Result<Option<String>> {
    match env.snapshot().relation(rel) {
        Some(r) if matches!(r.kind, RelKind::View | RelKind::MatView) => deparse::viewdef(env, rel, style),
        _ => Ok(None),
    }
}

/// `pg_get_ruledef` for the `_RETURN` rule of a view (rule OID = view OID).
fn ruledef(ctx: &CatalogCallCtx, rule: Oid, pretty: bool) -> Result<Option<String>> {
    let env = ctx.env;
    let snap = env.snapshot();
    if let Some(system) = crate::system_objects::SYSTEM_RULES.iter().find(|r| r.oid == rule) {
        return Ok(Some(system.definition(pretty)));
    }
    let Some(r) = snap.relation(rule) else {
        let user = snap.user_relations().into_iter().find_map(|r| r.rules.iter().find(|x| x.oid == rule).map(|x| (r, x)));
        return match user {
            Some((rel, x)) => crate::vrel::pg_policy::rule_definition(env, rel, x, pretty).map(Some),
            None => Ok(None),
        };
    };
    if !matches!(r.kind, RelKind::View | RelKind::MatView) {
        return Ok(None);
    }
    let Some(def) = deparse::viewdef(env, rule, PrintStyle::new(pretty))? else { return Ok(None) };
    let target = if pretty {
        env.qualified_class_name(rule)?
    } else {
        qual(&nsname(env, r.namespace), &r.name)?
    };
    Ok(Some(format!("CREATE RULE \"_RETURN\" AS\n    ON SELECT TO {target} DO INSTEAD {def}")))
}

fn serial_sequence_call(env: &CatalogEnv, args: &[Datum]) -> Result<Datum> {
    let (Some(table), Some(column)) = (args.first().and_then(Datum::as_str), args.get(1).and_then(Datum::as_str)) else {
        return Ok(Datum::Null);
    };
    let (rel_oid, rel_name) = resolve_relation_text(env, table)?;
    let snap = env.snapshot();
    // (has user column, is a system column name)
    let found = match snap.class(rel_oid) {
        Some(ClassRef::Relation(o)) => snap.relation(o).map(|r| {
            let user = r.column_by_name(column).is_some();
            let system = !user
                && r.kind.has_system_columns()
                && matches!(column, "ctid" | "xmin" | "xmax" | "cmin" | "cmax" | "tableoid");
            (user, system)
        }),
        _ => None,
    };
    match found {
        Some((true, _)) => Ok(opt_text(deparse::serial_sequence(env, rel_oid, column)?)),
        // System columns have a (negative) attnum and never own a sequence.
        Some((false, true)) => Ok(Datum::Null),
        _ => Err(errors::column_of_relation_does_not_exist(column, &rel_name)),
    }
}

// ------------------------------------------------------------------ functions

fn function_arg_default(env: &CatalogEnv, oid: Oid, nth: i32) -> Result<Option<String>> {
    if nth < 1 {
        return Ok(None);
    }
    let idx = (nth - 1) as usize;
    if let Some(f) = env.snapshot().function(oid) {
        let input = |a: &&FuncArg| matches!(a.mode, ArgMode::In | ArgMode::InOut | ArgMode::Variadic);
        let default = f.args.get(idx).filter(input).and_then(|a| a.default.as_ref());
        let shown = default.map(|d| env.print_stored(TextOwner::Constant, d, PrintStyle::default()));
        return Ok(shown.transpose()?.map(|text| text.into_owned()));
    }
    Ok(builtin_arg_default(oid, idx))
}

fn builtin_arg_default(oid: Oid, idx: usize) -> Option<String> {
    let p = catalog_data::builtin_proc(oid)?;
    let numargs = if p.all_arg_types.is_empty() { p.arg_types.len() } else { p.all_arg_types.len() };
    let is_input = |i: usize| match p.arg_modes.get(i) {
        None => true,
        Some(m) => matches!(*m, b'i' | b'b' | b'v'),
    };
    if idx >= numargs || !is_input(idx) || p.arg_defaults.is_empty() {
        return None;
    }
    let nth_input = (0..=idx).filter(|i| is_input(*i)).count() as i64;
    let defaults = split_top_level_commas(p.arg_defaults);
    let nth_default = nth_input - 1 - (i64::from(p.nargs) - i64::from(p.ndefaults));
    if nth_default < 0 {
        return None;
    }
    defaults.get(nth_default as usize).map(|s| s.to_string())
}

/// Split `a, 'x,y', f(1, 2)` at commas outside quotes and brackets.
fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut start = 0;
    for (i, c) in s.char_indices() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None => match c {
                '\'' | '"' => quote = Some(c),
                '(' | '[' => depth += 1,
                ')' | ']' => depth -= 1,
                ',' if depth == 0 => {
                    out.push(s[start..i].trim());
                    start = i + 1;
                }
                _ => {}
            },
        }
    }
    out.push(s[start..].trim());
    out
}

// ------------------------------------------------------------------ partitioning / replica identity

fn partkeydef(env: &CatalogEnv, rel: Oid) -> Result<Option<String>> {
    let Some(r) = env.snapshot().relation(rel) else { return Ok(None) };
    let Some(pk) = r.partition_key.as_ref() else { return Ok(None) };
    let strat = match pk.strategy {
        b'h' => "HASH",
        b'l' => "LIST",
        b'r' => "RANGE",
        other => return Err(PgError::internal(format!("unexpected partition strategy: {other}"))),
    };
    let mut exprs = pk.exprs.iter();
    let method = crate::partition::key_method(pk);
    let mut parts = Vec::with_capacity(pk.columns.len());
    for (&attnum, item) in pk.columns.iter().zip(crate::partition::key_items(env, r)) {
        let mut part = if attnum != 0 {
            let col = r
                .column(attnum)
                .ok_or_else(|| PgError::internal(format!("cache lookup failed for attribute {attnum} of relation {rel}")))?;
            qi(&col.name)?
        } else {
            let e = exprs.next().ok_or_else(|| PgError::internal("too few entries in partexprs list"))?;
            let text = env.print_stored(TextOwner::Relation(rel), e, PrintStyle::default())?;
            deparse::index_expr_key_text(&text)
        };
        if item.collation != 0 && item.collation != item.type_collation {
            part.push_str(" COLLATE ");
            part.push_str(&crate::deparse::collation_name(env, item.collation)?);
        }
        crate::deparse::append_opclass(env, item.opclass, item.ty.oid, method.am_oid(), &mut part)?;
        parts.push(part);
    }
    Ok(Some(format!("{strat} ({})", parts.join(", "))))
}

/// `RelationGetReplicaIndex`: the primary key for DEFAULT identity, the flagged index for USING INDEX.
fn replica_identity_index(env: &CatalogEnv, rel: Oid) -> Option<Oid> {
    let snap = env.snapshot();
    let r = snap.relation(rel)?;
    let indexes = snap.indexes_of(rel);
    match r.replica_identity {
        ReplicaIdentity::Default => indexes.iter().find(|i| i.primary && i.valid).map(|i| i.oid),
        ReplicaIdentity::Index => indexes.iter().find(|i| i.replident).map(|i| i.oid),
        ReplicaIdentity::Nothing | ReplicaIdentity::Full => None,
    }
}

// ------------------------------------------------------------------ pg_identify_object

/// The `pg_identify_object` columns of an existing object plus its `getObjectTypeDescription` word,
/// as event-trigger listings (`pg_event_trigger_dropped_objects`, `pg_event_trigger_ddl_commands`) use them.
pub struct ObjectIdentity {
    pub type_word: &'static str,
    pub schema: Option<String>,
    pub name: Option<String>,
    pub identity: String,
    pub names: Vec<String>,
    pub args: Vec<String>,
}

/// Identity of `addr` as seen in `env`; `Ok(None)` if the object does not exist there.
pub fn object_identity(env: &CatalogEnv, addr: &ObjectAddress) -> Result<Option<ObjectIdentity>> {
    let Some(ty) = describe::type_description(env, addr)? else { return Ok(None) };
    Ok(identify(env, addr)?.map(|i| ObjectIdentity {
        type_word: ty,
        schema: i.schema,
        name: i.name,
        identity: i.identity,
        names: i.names,
        args: i.args,
    }))
}

/// Identity columns of an existing object.
struct Ident {
    schema: Option<String>,
    name: Option<String>,
    identity: String,
    names: Vec<String>,
    args: Vec<String>,
}

/// The identity of a rule or policy: `name on schema.table`.
fn relation_member(env: &CatalogEnv, namespace: Oid, table: &str, name: &str) -> Result<Ident> {
    let schema = nsname_or_temp(env, namespace);
    Ok(Ident {
        schema: None,
        name: None,
        identity: format!("{} on {}", qi(name)?, qual(&schema, table)?),
        names: vec![schema, table.to_string(), name.to_string()],
        args: Vec::new(),
    })
}

/// `getObjectTypeDescription` for an object that does not exist.
fn missing_type_word(class: ObjClass) -> &'static str {
    match class {
        ObjClass::Relation => "relation",
        ObjClass::Type => "type",
        ObjClass::Namespace => "schema",
        ObjClass::Constraint => "constraint",
        ObjClass::AttrDefault => "default value",
        ObjClass::Proc => "routine",
        ObjClass::Role => "role",
        ObjClass::Database => "database",
        ObjClass::Collation => "collation",
        ObjClass::Operator => "operator",
        ObjClass::Cast => "cast",
        ObjClass::Language => "language",
        ObjClass::AccessMethod => "access method",
        ObjClass::Extension => "extension",
        ObjClass::Rewrite => "rule",
        ObjClass::Trigger => "trigger",
        ObjClass::Policy => "policy",
        ObjClass::Tablespace => "tablespace",
        ObjClass::ParameterAcl => "parameter ACL",
        ObjClass::DefaultAcl => "default acl",
        ObjClass::OpClass => "operator class",
        ObjClass::OpFamily => "operator family",
        ObjClass::AmOp => "operator of access method",
        ObjClass::AmProc => "function of access method",
        ObjClass::Conversion => "conversion",
        ObjClass::TsConfig => "text search configuration",
        ObjClass::EventTrigger => "event trigger",
        ObjClass::Publication => "publication",
        ObjClass::PublicationRel => "publication relation",
        ObjClass::PublicationNamespace => "publication namespace",
        ObjClass::Subscription => "subscription",
        ObjClass::Statistic => "statistics object",
        ObjClass::TsDictionary => "text search dictionary",
        ObjClass::Transform => "transform",
        ObjClass::ForeignDataWrapper => "foreign-data wrapper",
        ObjClass::ForeignServer => "server",
        ObjClass::UserMapping => "user mapping",
    }
}

/// `format_type_be_qualified`: catalog types print their SQL name, others `schema.name`.
fn type_identity(env: &CatalogEnv, oid: Oid) -> Result<String> {
    let Some(info) = env.type_info(oid) else { return Ok(oid.to_string()) };
    if info.is_array() {
        return Ok(format!("{}[]", type_identity(env, info.elem)?));
    }
    if info.namespace == crate::builtin::PG_CATALOG_NAMESPACE {
        return pgarbor_types::names::format_type(env, oid, -1);
    }
    qual(&nsname_or_temp(env, info.namespace), &info.name)
}

/// A cast's type in its identity: built-in types are always schema-qualified (`pg_catalog.date`), keyword
/// types keep their keyword (`integer`).
fn cast_type_identity(env: &CatalogEnv, oid: Oid) -> Result<String> {
    let Some(info) = env.type_info(oid) else { return Ok(oid.to_string()) };
    if info.namespace == crate::builtin::PG_CATALOG_NAMESPACE {
        return pgarbor_types::names::format_type_be_qualified(env, oid);
    }
    if info.is_array() {
        return Ok(format!("{}[]", cast_type_identity(env, info.elem)?));
    }
    qual(&nsname_or_temp(env, info.namespace), &info.name)
}

fn simple_ident(schema: Option<String>, name: &str) -> Result<Ident> {
    Ok(Ident {
        schema,
        name: Some(name.to_string()),
        identity: qi(name)?,
        names: vec![name.to_string()],
        args: Vec::new(),
    })
}

/// An object whose name is unique in its schema.
fn schema_ident(env: &CatalogEnv, namespace: Oid, name: &str) -> Result<Ident> {
    let schema = nsname_or_temp(env, namespace);
    Ok(Ident {
        schema: Some(nsname(env, namespace)),
        name: Some(name.to_string()),
        identity: qual(&schema, name)?,
        names: vec![schema, name.to_string()],
        args: Vec::new(),
    })
}

/// PG `getOpFamilyIdentity`. The access method is printed without quotes here, as PostgreSQL does.
fn opfamily_ident(env: &CatalogEnv, oid: Oid) -> Result<Option<Ident>> {
    let Some(family) = env.opfamily_info(oid) else { return Ok(None) };
    let Some(method) = env.access_method_display_name(family.method) else { return Ok(None) };
    let mut ident = schema_ident(env, family.namespace, &family.name)?;
    ident.identity = format!("{} USING {method}", ident.identity);
    ident.names.insert(0, method);
    Ok(Some(ident))
}

/// Member `number` (an operator or a support function, as `word` says) of an operator family.
fn family_member_ident(env: &CatalogEnv, family: Oid, word: &str, number: i16, types: [Oid; 2]) -> Result<Option<Ident>> {
    let Some(family) = opfamily_ident(env, family)? else { return Ok(None) };
    let args = vec![type_identity(env, types[0])?, type_identity(env, types[1])?];
    let mut names = family.names;
    names.push(number.to_string());
    Ok(Some(Ident {
        schema: None,
        name: None,
        identity: format!("{word} {number} ({}) of {}", args.join(", "), family.identity),
        names,
        args,
    }))
}

fn identify(env: &CatalogEnv, addr: &ObjectAddress) -> Result<Option<Ident>> {
    let snap = env.snapshot();
    match addr.class {
        ObjClass::Relation => {
            let Some((ns, name, _)) = snap.class_identity(addr.oid) else { return Ok(None) };
            let schema = nsname_or_temp(env, ns);
            let name = name.to_string();
            let rel = qual(&schema, &name)?;
            if addr.sub_id == 0 {
                return Ok(Some(Ident {
                    schema: Some(nsname(env, ns)),
                    name: Some(name.clone()),
                    identity: rel,
                    names: vec![schema, name],
                    args: Vec::new(),
                }));
            }
            let col = i16::try_from(addr.sub_id)
                .ok()
                .and_then(|n| snap.relation(addr.oid).and_then(|r| r.column(n)))
                .filter(|c| !c.dropped);
            let Some(col) = col else { return Ok(None) };
            Ok(Some(Ident {
                schema: Some(nsname(env, ns)),
                name: Some(name.clone()),
                identity: format!("{rel}.{}", qi(&col.name)?),
                names: vec![schema, name, col.name.clone()],
                args: Vec::new(),
            }))
        }
        ObjClass::Type => {
            let Some(info) = env.type_info(addr.oid) else { return Ok(None) };
            let ident = type_identity(env, addr.oid)?;
            Ok(Some(Ident {
                schema: Some(nsname(env, info.namespace)),
                name: Some(info.name.to_string()),
                identity: ident.clone(),
                names: vec![ident],
                args: Vec::new(),
            }))
        }
        ObjClass::EventTrigger => {
            let Some(name) = snap.event_triggers().find(|t| t.oid == addr.oid).map(|t| t.name.clone()) else {
                return Ok(None);
            };
            Ok(Some(Ident {
                schema: None,
                name: Some(name.clone()),
                identity: quote_identifier(&name)?,
                names: vec![name],
                args: Vec::new(),
            }))
        }
        ObjClass::Publication => {
            let Some(name) = snap.publications().into_iter().find(|p| p.oid == addr.oid).map(|p| p.name.clone()) else {
                return Ok(None);
            };
            Ok(Some(Ident {
                schema: None,
                name: Some(name.clone()),
                identity: quote_identifier(&name)?,
                names: vec![name],
                args: Vec::new(),
            }))
        }
        ObjClass::Subscription => {
            let Some(name) = snap.subscriptions().into_iter().find(|s| s.oid == addr.oid).map(|s| s.name.clone()) else {
                return Ok(None);
            };
            Ok(Some(Ident {
                schema: None,
                name: Some(name.clone()),
                identity: quote_identifier(&name)?,
                names: vec![name],
                args: Vec::new(),
            }))
        }
        ObjClass::PublicationRel | ObjClass::PublicationNamespace => {
            let row = if addr.class == ObjClass::PublicationRel {
                let found = snap.publication_rels().into_iter().find(|p| p.oid == addr.oid);
                found.and_then(|row| {
                    let relation = snap.relation(row.relid)?;
                    let schema = snap.namespace(relation.namespace)?.name.clone();
                    Some((row.publication, vec![schema, relation.name.clone()]))
                })
            } else {
                let found = snap.publication_schemas().into_iter().find(|p| p.oid == addr.oid);
                found.and_then(|row| Some((row.publication, vec![snap.namespace(row.schema)?.name.clone()])))
            };
            let Some((publication, names)) = row else { return Ok(None) };
            let Some(pubname) = snap.publications().into_iter().find(|p| p.oid == publication).map(|p| p.name.clone()) else {
                return Ok(None);
            };
            let quoted = names.iter().map(|n| quote_identifier(n)).collect::<Result<Vec<_>>>()?.join(".");
            Ok(Some(Ident {
                schema: None,
                name: None,
                identity: format!("{quoted} in publication {pubname}"),
                names,
                args: vec![pubname],
            }))
        }
        ObjClass::Transform => {
            let Some(t) = snap.transform(addr.oid) else { return Ok(None) };
            let type_name = type_identity(env, t.type_oid)?;
            let lang = snap.language(t.language).map(|l| l.name).unwrap_or_default();
            Ok(Some(Ident {
                schema: None,
                name: None,
                identity: format!("for {type_name} language {lang}"),
                names: vec![type_name],
                args: vec![lang],
            }))
        }
        ObjClass::Namespace => match snap.namespace(addr.oid) {
            Some(n) => {
                let ident = simple_ident(None, &nsname_or_temp(env, addr.oid))?;
                Ok(Some(Ident { name: Some(n.name.clone()), ..ident }))
            }
            None => Ok(None),
        },
        ObjClass::Role => match snap.role_name(addr.oid) {
            Some(n) => Ok(Some(simple_ident(None, n)?)),
            None => Ok(None),
        },
        ObjClass::Database => match snap.database(addr.oid) {
            Some(d) => Ok(Some(simple_ident(None, &d.name)?)),
            None => Ok(None),
        },
        ObjClass::Constraint => {
            let Some(c) = snap.constraint(addr.oid) else { return Ok(None) };
            let schema = nsname(env, c.namespace);
            let (owner_schema, owner_name) = if c.table != 0 {
                match snap.class_identity(c.table) {
                    Some((ns, n, _)) => (nsname_or_temp(env, ns), n.to_string()),
                    None => return Ok(None),
                }
            } else {
                match env.type_info(c.domain) {
                    Some(t) => (nsname_or_temp(env, t.namespace), t.name.to_string()),
                    None => return Ok(None),
                }
            };
            Ok(Some(Ident {
                schema: Some(schema),
                // Constraint names are not unique in a schema, so PG reports no object name.
                name: None,
                identity: format!("{} on {}", qi(&c.name)?, qual(&owner_schema, &owner_name)?),
                // A domain constraint is addressed by the domain's type name and its own name.
                names: match c.table {
                    0 => vec![qual(&owner_schema, &owner_name)?],
                    _ => vec![owner_schema, owner_name, c.name.clone()],
                },
                args: match c.table {
                    0 => vec![c.name.clone()],
                    _ => Vec::new(),
                },
            }))
        }
        ObjClass::AttrDefault => {
            for r in snap.user_relations() {
                for c in &r.columns {
                    if c.dropped || c.default.as_ref().map(|d| d.oid) != Some(addr.oid) {
                        continue;
                    }
                    let schema = nsname_or_temp(env, r.namespace);
                    return Ok(Some(Ident {
                        schema: None,
                        name: None,
                        identity: format!("for {}.{}", qual(&schema, &r.name)?, qi(&c.name)?),
                        names: vec![schema, r.name.clone(), c.name.clone()],
                        args: Vec::new(),
                    }));
                }
            }
            Ok(None)
        }
        ObjClass::Proc => {
            let (ns, name, arg_types) = if let Some(f) = snap.function(addr.oid) {
                (f.namespace, f.name.clone(), f.in_arg_types())
            } else if let Some(p) = catalog_data::builtin_proc(addr.oid) {
                (p.namespace, p.name.to_string(), p.arg_types.to_vec())
            } else {
                return Ok(None);
            };
            let schema = nsname(env, ns);
            let mut args = Vec::with_capacity(arg_types.len());
            for t in arg_types {
                args.push(type_identity(env, t)?);
            }
            Ok(Some(Ident {
                schema: Some(schema.clone()),
                name: None,
                identity: format!("{}({})", qual(&schema, &name)?, args.join(",")),
                names: vec![nsname_or_temp(env, ns), name],
                args,
            }))
        }
        ObjClass::Policy => {
            let Some((rel, policy)) = describe::user_policy(snap, addr.oid) else { return Ok(None) };
            Ok(Some(relation_member(env, rel.namespace, &rel.name, &policy.name)?))
        }
        ObjClass::Rewrite => {
            if let Some((rel, rule)) = describe::user_rule(snap, addr.oid) {
                return Ok(Some(relation_member(env, rel.namespace, &rel.name, &rule.name)?));
            }
            let Some(r) = snap.relation(addr.oid) else { return Ok(None) };
            if !matches!(r.kind, RelKind::View | RelKind::MatView) {
                return Ok(None);
            }
            let schema = nsname_or_temp(env, r.namespace);
            Ok(Some(Ident {
                schema: None,
                name: None,
                identity: format!("\"_RETURN\" on {}", qual(&schema, &r.name)?),
                names: vec![schema, r.name.clone(), "_RETURN".to_string()],
                args: Vec::new(),
            }))
        }
        ObjClass::TsConfig => {
            let Some(config) = env.ts_config_by_oid(addr.oid) else { return Ok(None) };
            let schema = nsname_or_temp(env, config.namespace);
            Ok(Some(Ident {
                schema: Some(nsname(env, config.namespace)),
                identity: qual(&schema, &config.name)?,
                name: Some(config.name.clone()),
                names: vec![schema, config.name],
                args: Vec::new(),
            }))
        }
        ObjClass::Trigger => {
            let Some(t) = snap.trigger(addr.oid) else { return Ok(None) };
            let Some((ns, table, _)) = snap.class_identity(t.relation) else { return Ok(None) };
            let schema = nsname_or_temp(env, ns);
            Ok(Some(Ident {
                schema: None,
                name: None,
                identity: format!("{} on {}", qi(&t.name)?, qual(&schema, table)?),
                names: vec![schema, table.to_string(), t.name.clone()],
                args: Vec::new(),
            }))
        }
        ObjClass::Statistic => {
            let Some(s) = env.snapshot().statistic_ext(addr.oid) else { return Ok(None) };
            let schema = nsname_or_temp(env, s.namespace);
            Ok(Some(Ident {
                schema: Some(nsname(env, s.namespace)),
                identity: qual(&schema, &s.name)?,
                name: Some(s.name.clone()),
                names: vec![schema, s.name.clone()],
                args: Vec::new(),
            }))
        }
        ObjClass::TsDictionary => {
            let Some(dict) = env.ts_dict_by_oid(addr.oid) else { return Ok(None) };
            let schema = nsname_or_temp(env, dict.namespace);
            Ok(Some(Ident {
                schema: Some(nsname(env, dict.namespace)),
                identity: qual(&schema, &dict.name)?,
                name: Some(dict.name.clone()),
                names: vec![schema, dict.name],
                args: Vec::new(),
            }))
        }
        ObjClass::ForeignDataWrapper => match snap.foreign_wrapper(addr.oid) {
            Some(w) => Ok(Some(simple_ident(None, &w.name)?)),
            None => Ok(None),
        },
        ObjClass::ForeignServer => match snap.foreign_server(addr.oid) {
            Some(s) => Ok(Some(simple_ident(None, &s.name)?)),
            None => Ok(None),
        },
        ObjClass::UserMapping => Ok(crate::ext::user_mapping_identity(env, addr.oid).map(|(user, server)| Ident {
            schema: None,
            name: None,
            // PostgreSQL quotes neither name here.
            identity: format!("{user} on server {server}"),
            names: vec![user],
            args: vec![server],
        })),
        ObjClass::ParameterAcl => Ok(env.snapshot().data().parameter_acls.get(&addr.oid).map(|p| Ident {
            schema: None,
            identity: p.name.clone(),
            name: None,
            names: vec![p.name.clone()],
            args: Vec::new(),
        })),
        ObjClass::DefaultAcl => {
            let Some(d) = snap.default_acls().find(|d| d.oid == addr.oid) else { return Ok(None) };
            let Some(role) = snap.role_name(d.role) else { return Ok(None) };
            // The identity calls tables `tables`; only the description says `relations`.
            let kind = match d.objtype {
                b'r' => "tables",
                other => describe::default_acl_objects(other),
            };
            let mut identity = format!("for role {}", qi(role)?);
            let mut names = vec![role.to_string()];
            if let Some(ns) = snap.namespace(d.namespace) {
                identity.push_str(&format!(" in schema {}", qi(&ns.name)?));
                names.push(ns.name.clone());
            }
            identity.push_str(&format!(" on {kind}"));
            Ok(Some(Ident { schema: None, name: None, identity, names, args: vec![char::from(d.objtype).to_string()] }))
        }
        ObjClass::Collation => env.collation_info(addr.oid).map(|c| schema_ident(env, c.namespace, &c.name)).transpose(),
        ObjClass::Conversion => env.conversion_info(addr.oid).map(|c| schema_ident(env, c.namespace, &c.name)).transpose(),
        ObjClass::Operator => {
            let Some(op) = env.operator_info(addr.oid) else { return Ok(None) };
            let mut args = Vec::with_capacity(2);
            for operand in [op.left, op.right].into_iter().filter(|t| *t != 0) {
                args.push(type_identity(env, operand)?);
            }
            let signature = if op.left == 0 { format!("NONE,{}", args.join(",")) } else { args.join(",") };
            Ok(Some(Ident {
                schema: Some(nsname(env, op.namespace)),
                name: None,
                identity: format!("{}.{}({signature})", qi(&nsname_or_temp(env, op.namespace))?, op.name),
                names: vec![nsname_or_temp(env, op.namespace), op.name],
                args,
            }))
        }
        ObjClass::Cast => {
            let Some(cast) = env.cast_info(addr.oid) else { return Ok(None) };
            // PG `getObjectIdentity` for a cast formats both types with format_type_be_qualified.
            let (source, target) = (cast_type_identity(env, cast.source)?, cast_type_identity(env, cast.target)?);
            Ok(Some(Ident {
                schema: None,
                name: None,
                identity: format!("({source} AS {target})"),
                names: vec![source],
                args: vec![target],
            }))
        }
        ObjClass::Language => snap.language(addr.oid).map(|l| simple_ident(None, &l.name)).transpose(),
        ObjClass::AccessMethod => {
            env.access_method_display_name(addr.oid).map(|name| simple_ident(None, &name)).transpose()
        }
        ObjClass::Extension => {
            let builtin = || snap.builtin_extensions().find(|e| e.oid == addr.oid).map(|e| e.name.to_string());
            let name = snap.user_extension(addr.oid).map(|e| e.name.clone()).or_else(builtin);
            name.map(|name| simple_ident(None, &name)).transpose()
        }
        ObjClass::Tablespace => {
            snap.tablespace(addr.oid).map(|t| simple_ident(None, &t.name)).transpose()
        }
        ObjClass::OpFamily => opfamily_ident(env, addr.oid),
        ObjClass::OpClass => {
            let Some(class) = env.opclass_info(addr.oid) else { return Ok(None) };
            let Some(method) = env.access_method_display_name(class.method) else { return Ok(None) };
            let mut ident = schema_ident(env, class.namespace, &class.name)?;
            ident.identity = format!("{} USING {}", ident.identity, qi(&method)?);
            ident.names.insert(0, method);
            Ok(Some(ident))
        }
        ObjClass::AmOp => match env.amop_row(addr.oid) {
            Some((family, row)) => family_member_ident(env, family, "operator", row.strategy, [row.lefttype, row.righttype]),
            None => Ok(None),
        },
        ObjClass::AmProc => match env.amproc_row(addr.oid) {
            Some((family, row)) => family_member_ident(env, family, "function", row.procnum, [row.lefttype, row.righttype]),
            None => Ok(None),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::NullSessionInfo;
    use crate::testing;
    use pgarbor_types::IoConfig;

    fn run(name: &str, args: &[Datum]) -> Result<Datum> {
        let (_kv, env) = testing::bootstrapped()?;
        let proc = catalog_data::procs_named(name)
            .next()
            .ok_or_else(|| PgError::internal(format!("no builtin proc {name}")))?;
        let session = NullSessionInfo;
        let io = IoConfig::default();
        let ctx = CatalogCallCtx { env: &env, session: &session, io_config: &io };
        call(&ctx, proc, args)
    }

    #[test]
    fn get_expr_returns_first_argument() {
        let d = run("pg_get_expr", &[Datum::text("(a > 0)"), Datum::Oid(1259)]).unwrap();
        assert_eq!(d, Datum::text("(a > 0)"));
        assert_eq!(run("pg_get_expr", &[Datum::text("(a > 0)"), Datum::Oid(999_999)]).unwrap(), Datum::Null);
        assert_eq!(run("pg_get_expr", &[Datum::Null, Datum::Oid(1259)]).unwrap(), Datum::Null);
    }

    #[test]
    fn relation_is_publishable_skips_catalogs_and_unknown_oids() {
        // pg_class is a system catalog: never publishable. An OID with no pg_class row is NULL.
        assert_eq!(run("pg_relation_is_publishable", &[Datum::Oid(1259)]).unwrap(), Datum::Bool(false));
        assert_eq!(run("pg_relation_is_publishable", &[Datum::Oid(999_999)]).unwrap(), Datum::Null);
        assert_eq!(run("pg_relation_is_publishable", &[Datum::Null]).unwrap(), Datum::Null);
    }

    #[test]
    fn userbyid() {
        assert_eq!(run("pg_get_userbyid", &[Datum::Oid(10)]).unwrap(), Datum::text("postgres"));
        assert_eq!(run("pg_get_userbyid", &[Datum::Oid(999999)]).unwrap(), Datum::text("unknown (OID=999999)"));
        assert_eq!(run("pg_get_userbyid", &[Datum::Null]).unwrap(), Datum::Null);
    }

    #[test]
    fn stubs_return_null() {
        assert_eq!(run("pg_get_triggerdef", &[Datum::Oid(12345)]).unwrap(), Datum::Null);
        assert_eq!(run("pg_get_partition_constraintdef", &[Datum::Oid(1259)]).unwrap(), Datum::Null);
        assert_eq!(run("pg_get_statisticsobjdef", &[Datum::Oid(1)]).unwrap(), Datum::Null);
    }

    #[test]
    fn unknown_catalog_name_gives_null_description() {
        let d = run("obj_description", &[Datum::Oid(1), Datum::text("no_such_catalog")]).unwrap();
        assert_eq!(d, Datum::Null);
        let d = run("col_description", &[Datum::Oid(999999), Datum::Int4(1)]).unwrap();
        assert_eq!(d, Datum::Null);
        let d = run("shobj_description", &[Datum::Oid(1), Datum::text("pg_class")]).unwrap();
        assert_eq!(d, Datum::Null);
    }

    #[test]
    fn unsupported_class_is_internal_error() {
        let e = run("pg_describe_object", &[Datum::Oid(1), Datum::Oid(1), Datum::Int4(0)]).unwrap_err();
        assert_eq!(e.message, "unsupported object class: 1");
    }

    #[test]
    fn qualified_name_splitting() {
        assert_eq!(split_qualified_name("t").unwrap(), vec!["t"]);
        assert_eq!(split_qualified_name("Public.T").unwrap(), vec!["public", "t"]);
        assert_eq!(split_qualified_name("\"Mixed\".\"a.b\"").unwrap(), vec!["Mixed", "a.b"]);
        assert_eq!(split_qualified_name("\"q\"\"x\"").unwrap(), vec!["q\"x"]);
        assert!(split_qualified_name("a..b").is_err());
        assert!(split_qualified_name("\"open").is_err());
        assert!(split_qualified_name("").is_err());
    }

    #[test]
    fn comma_splitting() {
        assert_eq!(split_top_level_commas("1, 'a,b', f(2, 3)"), vec!["1", "'a,b'", "f(2, 3)"]);
        assert_eq!(split_top_level_commas("x"), vec!["x"]);
    }

    #[test]
    fn function_shape_detection() {
    }

    #[test]
    fn arg_default_edge_cases() {
        let (_kv, env) = testing::bootstrapped().unwrap();
        let p = catalog_data::procs_named("pg_get_userbyid").next().unwrap();
        assert_eq!(function_arg_default(&env, p.oid, 1).expect("printed"), None);
        assert_eq!(function_arg_default(&env, p.oid, 0).expect("printed"), None);
        assert_eq!(function_arg_default(&env, 0xFFFF_FF00, 1).expect("printed"), None);
    }

    #[test]
    fn missing_type_words() {
        assert_eq!(missing_type_word(ObjClass::Relation), "relation");
        assert_eq!(missing_type_word(ObjClass::Namespace), "schema");
    }

    #[test]
    fn partkeydef_of_an_older_expression_key_has_one_collate_clause() -> Result<()> {
        use crate::model::relation::PartitionKey;
        use crate::model::StoredExpr;
        use crate::ddl::spec::{ColumnSpec, CreateTableSpec};
        use crate::model::relation::{Persistence, RelKind};
        let (mut kv, env) = testing::bootstrapped()?;
        let mut oid = 0;
        let spec = CreateTableSpec {
            namespace: 2200,
            name: "t".into(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("b", pgarbor_types::TypeId::TEXT)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let (_, mut env) = testing::run(&mut kv, &env, |t| {
            oid = t.create_table(&spec)?.ok_or_else(|| PgError::internal("no table"))?.table;
            Ok(())
        })?;
        let c = 950;
        // As written before `expr_collations`: the expression's collation is in `collations`.
        for sql in ["(lower(b) COLLATE \"C\")", "lower(b)"] {
            let (_, next) = testing::run(&mut kv, &env, |t| {
                t.update_relation(oid, |r| {
                    r.partition_key = Some(PartitionKey {
                        strategy: b'r',
                        columns: vec![0],
                        exprs: vec![StoredExpr::new(sql)],
                        expr_types: vec![pgarbor_types::TypeId::TEXT],
                        expr_collations: Vec::new(),
                        collations: vec![c],
                        opclasses: Vec::new(),
                    });
                    Ok(())
                })
            })?;
            let expected = if sql.contains("COLLATE") { format!("RANGE (({sql}))") } else { format!("RANGE ({sql})") };
            assert_eq!(partkeydef(&next, oid)?, Some(expected));
            env = next;
        }
        Ok(())
    }
}
