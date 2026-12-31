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
//! | `pg_get_object_address(text, text[], text[])` | `super::object_address` |
//! | `obj_description(oid, name)`, `obj_description(oid)`, `col_description(oid, int)`, `shobj_description(oid, name)` | `snapshot.description(DescriptionKey{..})` with classoid from the catalog NAME (`pg_class` 1259, `pg_type` 1247, `pg_proc` 1255, `pg_namespace` 2615, `pg_constraint` 2606, `pg_database` 1262, `pg_authid` 1260); one-arg `obj_description` is deprecated and returns NULL; missing -> NULL |
use super::CatalogCallCtx;
use crate::deparse;
use crate::describe;
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::class_oid;
use crate::model::{DescriptionKey, ObjClass, ObjectAddress, Persistence, RelKind};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::array::Array;
use pgarbor_types::catalog_data::BuiltinProc;
use pgarbor_types::context::RegKind;
use pgarbor_types::text::format::quote_identifier;
use pgarbor_types::{oids, Datum};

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
        // Role memberships are no `ObjClass`; neither large objects nor role memberships have an object with OID 0.
        "pg_describe_object" | "pg_identify_object" | "pg_identify_object_as_address"
            if matches!(arg_oid(args, 0), Some(crate::large_object::CLASS_ID | PG_AUTH_MEMBERS))
                && arg_oid(args, 1) == Some(0) =>
        {
            let word = Datum::text(match arg_oid(args, 0) {
                Some(PG_AUTH_MEMBERS) => "role membership",
                _ => "large object",
            });
            Ok(match proc.name {
                "pg_describe_object" => Datum::Null,
                "pg_identify_object" => Datum::record(vec![word, Datum::Null, Datum::Null, Datum::Null]),
                _ => Datum::record(vec![word, Datum::Null, Datum::Null]),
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
                (Some(t), Some(i)) => Datum::record(vec![
                    Datum::text(t),
                    opt_text(i.schema.map(|s| qi(&s)).transpose()?),
                    opt_text(i.name.map(|n| qi(&n)).transpose()?),
                    Datum::Text(i.identity),
                ]),
                (ty, _) => Datum::record(vec![Datum::text(ty.unwrap_or(missing_type_word(addr.class))), Datum::Null, Datum::Null, Datum::Null]),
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
                (Some(t), Some(i)) => Datum::record(vec![Datum::text(t), text_array(i.names), text_array(i.args)]),
                (ty, _) => Datum::record(vec![Datum::text(ty.unwrap_or(missing_type_word(addr.class))), Datum::Null, Datum::Null]),
            })
        }
        "pg_get_object_address" => {
            super::object_address::object_address(env, args, &|_| {
                Err(PgError::unimplemented("CAT-46", "pg_get_object_address for a large object here"))
            })
        }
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
pub fn call_set(_ctx: &CatalogCallCtx, proc: &BuiltinProc, _args: &[Datum]) -> Result<Vec<Datum>> {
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
pub(super) const OBJECT_TYPE_WORDS: &[&str] = &[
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

const PG_AUTH_MEMBERS: Oid = 1261;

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
pub fn resolve_relation_text(env: &CatalogEnv, text: &str) -> Result<(Oid, String)> {
    let parts = split_qualified_name(text)?;
    let (schema, name) = env.relation_name(&parts)?;
    match env.reg_lookup_impl(RegKind::Class, text)? {
        Some(oid) => Ok((oid, name.to_string())),
        None => {
            if let Some(s) = schema
                && !s.starts_with("pg_temp") && env.snapshot().namespace_by_name(s).is_none() {
                    return Err(errors::schema_does_not_exist(s));
                }
            Err(errors::relation_does_not_exist(schema, name))
        }
    }
}

#[path = "info_def.rs"]
mod info_def;
use info_def::{
    function_arg_default, partkeydef, pg_get_expr, replica_identity_index, ruledef, serial_sequence_call, viewdef_call,
};

#[path = "info_identify.rs"]
mod info_identify;
use info_identify::{identify, missing_type_word};
pub use info_identify::{object_identity, ObjectIdentity};

#[cfg(test)]
#[path = "info_tests.rs"]
mod tests;
