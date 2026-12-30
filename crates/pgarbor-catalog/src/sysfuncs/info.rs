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
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::array::Array;
use pgarbor_types::catalog_data::{self, BuiltinProc};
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

// ------------------------------------------------------------------ view / rule / serial

/// `pg_get_expr(node_tree, relation [, pretty])`. A tree is first turned back into its object's SQL text.
/// An expression column holds text the scan already printed
/// for this session (`crate::printer`), so only the pretty form is printed again.
fn pg_get_expr(env: &CatalogEnv, args: &[Datum]) -> Result<Datum> {
    let (Some(text), Some(rel)) = (args.first().and_then(Datum::as_str), arg_oid(args, 1)) else {
        return Ok(Datum::Null);
    };
    let snap = env.snapshot();
    if rel != 0 && snap.class_identity(rel).is_none() {
        return Ok(Datum::Null);
    }
    // A tree read from a catalog column stands for the SQL text of the object that holds it.
    let source = match text.starts_with('{') || text.starts_with("({") {
        true => crate::nodetree::source_of(env, rel, text, env.io_config())?,
        false => None,
    };
    let text = source.as_deref().unwrap_or(text);
    if rel != 0 {
        env.check_expr_relations(text)?;
    }
    // A partition bound holds constants only.
    if !pretty_arg(args, 2) || text.starts_with("FOR VALUES") || text == "DEFAULT" {
        return Ok(Datum::text(deparse::case_layout(text)));
    }
    let style = PrintStyle::new(true);
    if rel == 0 {
        // The CHECK of a domain is over `VALUE`, whose type only the domain knows.
        let checks = snap.data().constraints.values().filter(|c| c.is_domain_constraint());
        let same = checks.filter_map(|c| Some((c, c.check.as_ref()?))).find(|(c, e)| env.list_stored(c.text_owner(), e) == text);
        if let Some((c, check)) = same {
            return Ok(Datum::text(deparse::case_layout(&env.print_stored(c.text_owner(), check, style)?)));
        }
    }
    // `indexprs`, `partexprs`, `stxexprs` and `proargdefaults` hold a list.
    let items = split_top_level_commas(text);
    let printed = items.iter().map(|item| env.restyle_text(rel, item.trim(), style)).collect::<Result<Vec<_>>>()?;
    Ok(Datum::text(deparse::case_layout(&printed.join(", "))))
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
        let arg = f.args.get(idx).filter(input);
        let default = arg.and_then(|a| Some((a.default.as_ref()?, a.type_oid)));
        let shown = default.map(|(d, ty)| env.print_stored(TextOwner::Argument(ty), d, PrintStyle::default()));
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

#[path = "info_identify.rs"]
mod info_identify;
use info_identify::{identify, missing_type_word};
pub use info_identify::{object_identity, ObjectIdentity};

#[cfg(test)]
#[path = "info_tests.rs"]
mod tests;
