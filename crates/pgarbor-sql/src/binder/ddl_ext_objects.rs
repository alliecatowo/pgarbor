//! Binding of extensibility object references, publications, subscriptions, extensions,
//! languages, transforms, collations, conversions, access methods, security labels, and comments.
use pgarbor_catalog::ddl::ext_spec::*;
use pgarbor_catalog::model::{ObjClass, ObjectAddress};
use pgarbor_catalog::ownership::Written;
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::ast::{ObjectName, ObjectNamePart};

use crate::binder::context::Binder;
use super::{agg_ref, alter_ext, def_items, ext, func_ref, oper_ref, qname, tn, unpositioned};
use crate::binder::rights::require_owner;
use crate::ext_stmt::*;
use crate::ir::BoundStatement;

/// ALTER EXTENSION ADD|DROP targets the binder resolves to an address: TYPE (the type's
/// `pg_type` row), and relations, routines and schemas through the COMMENT ON lookups.
fn extension_member_object(b: &mut Binder, o: &ObjectRef) -> Result<Option<ObjectAddress>> {
    if let ObjectRef::Type { ty, .. } = o {
        let tn = tn(b, ty)?;
        let oid = pgarbor_types::names::resolve_type_name(b.env, &tn)?.oid;
        return Ok(Some(ObjectAddress::type_(oid)));
    }
    crate::binder::ddl_drop::extension_member_address(b, o)
}

/// The COMMENT ON lookups for object kinds only the binder resolves (PG `get_object_address`).
fn comment_address(b: &mut Binder, o: &ObjectRef) -> Result<ObjectAddress> {
    let undefined = |msg: String| PgError::new(SqlState::UNDEFINED_OBJECT, msg);
    match o {
        ObjectRef::Policy { name, table } => {
            let q = qname(b, table)?;
            let env = b.env;
            let schema = q.schema.as_deref();
            let oid = match env.lookup_class(schema, &q.name)? {
                Some(ClassRef::Relation(oid)) => Some(oid),
                Some(_) => None,
                None => return Err(env.missing_relation(schema, &q.name)),
            };
            let name = b.ident(name);
            oid.and_then(|oid| env.snapshot().relation(oid))
                .and_then(|r| r.policies.iter().find(|p| p.name == name))
                .map(|p| ObjectAddress::new(ObjClass::Policy, p.oid))
                .ok_or_else(|| undefined(format!("policy \"{name}\" for table \"{}\" does not exist", q.name)))
        }
        ObjectRef::Named { keyword, name } => {
            let q = qname(b, name)?;
            let env = b.env;
            let shown = q.display();
            match keyword.as_str() {
                "ACCESS METHOD" => env
                    .access_method_oid(&q.name)
                    .map(|oid| ObjectAddress::new(ObjClass::AccessMethod, oid))
                    .ok_or_else(|| undefined(format!("access method \"{shown}\" does not exist"))),
                "TEXT SEARCH DICTIONARY" => env
                    .lookup_ts_dict(&q)?
                    .map(|d| ObjectAddress::new(ObjClass::TsDictionary, d.oid))
                    .ok_or_else(|| undefined(format!("text search dictionary \"{shown}\" does not exist"))),
                "TEXT SEARCH CONFIGURATION" => env
                    .lookup_ts_config(&q)?
                    .map(|c| ObjectAddress::new(ObjClass::TsConfig, c.oid))
                    .ok_or_else(|| undefined(format!("text search configuration \"{shown}\" does not exist"))),
                "TEXT SEARCH PARSER" => env
                    .lookup_ts_parser(&q)?
                    .map(|p| ObjectAddress::new(ObjClass::TsParser, p.oid))
                    .ok_or_else(|| undefined(format!("text search parser \"{shown}\" does not exist"))),
                "TEXT SEARCH TEMPLATE" => env
                    .lookup_ts_template(&q)?
                    .map(|t| ObjectAddress::new(ObjClass::TsTemplate, t.oid))
                    .ok_or_else(|| undefined(format!("text search template \"{shown}\" does not exist"))),
                "LANGUAGE" => env
                    .snapshot()
                    .language_by_name(&q.name)
                    .map(|l| ObjectAddress::new(ObjClass::Language, l.oid))
                    .ok_or_else(|| undefined(format!("language \"{shown}\" does not exist"))),
                "TABLESPACE" => env
                    .snapshot()
                    .tablespace_by_name(&q.name)
                    .map(|t| ObjectAddress::new(ObjClass::Tablespace, t.oid))
                    .ok_or_else(|| pgarbor_catalog::errors::tablespace_does_not_exist(&q.name)),
                "DATABASE" => env
                    .snapshot()
                    .database_by_name(&q.name)
                    .map(|d| ObjectAddress::new(ObjClass::Database, d.oid))
                    .ok_or_else(|| pgarbor_catalog::errors::database_does_not_exist(&q.name)),
                "ROLE" => env
                    .snapshot()
                    .role_by_name(&q.name)
                    .map(|r| ObjectAddress::new(ObjClass::Role, r.oid))
                    .ok_or_else(|| pgarbor_catalog::errors::role_does_not_exist(&q.name)),
                "SERVER" => env
                    .snapshot()
                    .foreign_server_by_name(&q.name)
                    .map(|s| ObjectAddress::new(ObjClass::ForeignServer, s.oid))
                    .ok_or_else(|| pgarbor_catalog::ddl::foreign::server_does_not_exist(&shown)),
                "FOREIGN DATA WRAPPER" => env
                    .snapshot()
                    .foreign_wrapper_by_name(&q.name)
                    .map(|w| ObjectAddress::new(ObjClass::ForeignDataWrapper, w.oid))
                    .ok_or_else(|| pgarbor_catalog::ddl::foreign::wrapper_does_not_exist(&shown)),
                _ => Err(PgError::internal("comment_address: unexpected named object kind")),
            }
        }
        _ => Err(PgError::internal("comment_address: unexpected object kind")),
    }
}

fn is_non_extension_member(o: &ObjectRef) -> bool {
    matches!(
        o,
        ObjectRef::Extension(_) | ObjectRef::Publication(_) | ObjectRef::Subscription(_) | ObjectRef::Statistics(_)
    ) || matches!(o, ObjectRef::Relation { keyword, .. } if keyword == "INDEX")
        || matches!(o, ObjectRef::Named { keyword, .. } if matches!(keyword.as_str(), "DATABASE" | "ROLE" | "TABLESPACE"))
}

fn alter_extension_member_ref(b: &mut Binder, o: &ObjectRef) -> Result<ExtObjRef> {
    if let Some(r) = ext_obj_ref(b, o)? {
        return Ok(r);
    }
    if matches!(
        o,
        ObjectRef::Named { keyword, .. }
            if matches!(
                keyword.as_str(),
                "ACCESS METHOD"
                    | "TEXT SEARCH DICTIONARY"
                    | "TEXT SEARCH CONFIGURATION"
                    | "TEXT SEARCH PARSER"
                    | "TEXT SEARCH TEMPLATE"
                    | "LANGUAGE"
                    | "FOREIGN DATA WRAPPER"
                    | "SERVER"
            )
    ) {
        return Ok(ExtObjRef::Address(comment_address(b, o)?));
    }
    match extension_member_object(b, o)? {
        Some(addr) => Ok(ExtObjRef::Address(addr)),
        None => Err(PgError::internal("alter_extension_member_ref: unexpected object kind")),
    }
}

fn ext_obj_ref(b: &mut Binder, o: &ObjectRef) -> Result<Option<ExtObjRef>> {
    Ok(Some(match o {
        ObjectRef::Type { keyword, ty } if keyword == "DOMAIN" => ExtObjRef::Domain(tn(b, ty)?),
        ObjectRef::Operator(sig) => ExtObjRef::Operator(oper_ref(b, sig)?),
        ObjectRef::Aggregate(sig) => ExtObjRef::Aggregate(agg_ref(b, sig)?),
        ObjectRef::OpClass { name, method } => ExtObjRef::OpClass { name: qname(b, name)?, method: b.ident(method) },
        ObjectRef::OpFamily { name, method } => ExtObjRef::OpFamily { name: qname(b, name)?, method: b.ident(method) },
        ObjectRef::Cast { source, target } => ExtObjRef::Cast { source: tn(b, source)?, target: tn(b, target)? },
        ObjectRef::Conversion(n) => ExtObjRef::Conversion(qname(b, n)?),
        ObjectRef::EventTrigger(n) => ExtObjRef::EventTrigger(b.ident(n)),
        ObjectRef::Publication(n) => ExtObjRef::Publication(b.ident(n)),
        ObjectRef::Subscription(n) => ExtObjRef::Subscription(b.ident(n)),
        ObjectRef::Collation(n) => ExtObjRef::Collation(qname(b, n)?),
        ObjectRef::Extension(n) => ExtObjRef::Extension(b.ident(n)),
        ObjectRef::Statistics(n) => ExtObjRef::Statistic(qname(b, n)?),
        ObjectRef::Transform { for_type, language } => {
            ExtObjRef::Transform { for_type: tn(b, for_type)?, language: b.ident(language) }
        }
        _ => return Ok(None),
    }))
}

pub(super) fn bind_replication_stmt(b: &mut Binder, stmt: &ExtStmt) -> Result<BoundStatement> {
    match stmt {
        ExtStmt::CreatePublication { name, members, options } => {
            let defs = def_items(b, options)?;
            let (tables, schemas) = match members {
                PublicationMembers::Listed(objects) => {
                    let via_root = pgarbor_catalog::ddl::publication::via_partition_root(&defs)?;
                    crate::binder::ddl_publication::bind_objects(b, objects, Some(via_root))?
                }
                PublicationMembers::None | PublicationMembers::AllTables => (Vec::new(), Vec::new()),
            };
            Ok(ext(ExtDdl::CreatePublication {
                name: b.ident(name),
                all_tables: *members == PublicationMembers::AllTables,
                defs,
                tables,
                schemas,
            }))
        }
        ExtStmt::AlterPublicationOptions { name, options } => {
            Ok(ext(ExtDdl::AlterPublicationOptions { name: b.ident(name), defs: def_items(b, options)? }))
        }
        ExtStmt::AlterPublication { name, action } => {
            Ok(ext(ExtDdl::AlterPublication { name: b.ident(name), action: alter_ext(b, action)? }))
        }
        ExtStmt::AlterPublicationMembers { name, op, objects } => {
            let name = b.ident(name);
            // A missing publication is reported by the catalog, before anything is looked at here.
            let found = b.env.snapshot().publications().into_iter().find(|p| p.name == name).map(|p| p.via_partition_root);
            let (tables, schemas) = match found {
                Some(via_root) => {
                    crate::binder::ddl_publication::bind_objects(b, objects, (*op != PubMemberOp::Drop).then_some(via_root))?
                }
                None => (Vec::new(), Vec::new()),
            };
            Ok(ext(ExtDdl::AlterPublicationMembers { name, op: *op, tables, schemas }))
        }
        ExtStmt::CreateSubscription { name, conninfo, publications, options } => {
            Ok(ext(ExtDdl::CreateSubscription {
                name: b.ident(name),
                conninfo: conninfo.clone(),
                publications: publications.iter().map(|p| b.ident(p)).collect(),
                defs: def_items(b, options)?,
            }))
        }
        ExtStmt::AlterSubscription { name, change } => {
            let change = match change {
                SubscriptionChange::Set(o) => AlterSubscription::Set(def_items(b, o)?),
                SubscriptionChange::Enable(on) => AlterSubscription::Enable(*on),
                SubscriptionChange::Connection(c) => AlterSubscription::Connection(c.clone()),
                SubscriptionChange::Publications { add, publications, options } => AlterSubscription::Publications {
                    add: *add,
                    publications: publications.iter().map(|p| b.ident(p)).collect(),
                    options: def_items(b, options)?,
                },
                SubscriptionChange::Refresh(o) => AlterSubscription::Refresh { options: def_items(b, o)? },
                SubscriptionChange::Skip(o) => AlterSubscription::Skip(def_items(b, o)?),
                SubscriptionChange::Object(action) => AlterSubscription::Object(alter_ext(b, action)?),
            };
            Ok(ext(ExtDdl::AlterSubscription { name: b.ident(name), change }))
        }
        ExtStmt::DropSubscription { name, if_exists } => {
            Ok(ext(ExtDdl::DropSubscription { name: b.ident(name), if_exists: *if_exists }))
        }
        ExtStmt::DropPublication { if_exists, names, cascade } => {
            let names = names.iter().map(|n| b.ident(n)).collect();
            Ok(ext(ExtDdl::DropPublications { if_exists: *if_exists, names, cascade: *cascade }))
        }
        _ => Err(PgError::internal("bind_replication_stmt: unexpected statement variant")),
    }
}

pub(super) fn bind_extension_stmt(b: &mut Binder, stmt: &ExtStmt) -> Result<BoundStatement> {
    match stmt {
        ExtStmt::CreateExtension { if_not_exists, name, schema, version, cascade } => Ok(ext(ExtDdl::CreateExtension {
            if_not_exists: *if_not_exists,
            name: b.ident(name),
            schema: schema.as_ref().map(|s| b.ident(s)),
            version: version.clone(),
            cascade: *cascade,
        })),
        ExtStmt::AlterExtensionUpdate { name, version } => {
            Ok(ext(ExtDdl::AlterExtensionUpdate { name: b.ident(name), version: version.clone() }))
        }
        ExtStmt::AlterExtensionSchema { name, schema } => {
            Ok(ext(ExtDdl::AlterExtensionSchema { name: b.ident(name), schema: b.ident(schema) }))
        }
        ExtStmt::AlterExtensionMember { name, add, object } => {
            if is_non_extension_member(object) {
                return Err(PgError::new(
                    SqlState::INVALID_OBJECT_DEFINITION,
                    "cannot add an object of this type to an extension",
                ));
            }
            let object = alter_extension_member_ref(b, object)
                .unwrap_or_else(|e| ExtObjRef::Unresolved(Box::new(unpositioned(e))));
            Ok(ext(ExtDdl::AlterExtensionMember { name: b.ident(name), add: *add, object }))
        }
        ExtStmt::DependsOnExtension { object, no, extension } => {
            let (target, tag) = match object {
                ObjectRef::Trigger { name, table } => {
                    (ExtObjRef::Trigger { name: b.ident(name), table: qname(b, table)? }, "ALTER TRIGGER")
                }
                ObjectRef::Routine { keyword, name, args } => {
                    let tag = match keyword.to_ascii_uppercase().as_str() {
                        "PROCEDURE" => "ALTER PROCEDURE",
                        "ROUTINE" => "ALTER ROUTINE",
                        _ => "ALTER FUNCTION",
                    };
                    (ExtObjRef::Routine { keyword: keyword.clone(), func: func_ref(b, name, args)? }, tag)
                }
                ObjectRef::Relation { keyword, name } => {
                    let tag = match keyword.to_ascii_uppercase().as_str() {
                        "INDEX" => "ALTER INDEX",
                        "MATERIALIZED VIEW" => "ALTER MATERIALIZED VIEW",
                        _ => return Err(PgError::internal("DEPENDS ON EXTENSION: unexpected relation kind")),
                    };
                    (ExtObjRef::Relation { keyword: keyword.clone(), name: qname(b, name)? }, tag)
                }
                _ => return Err(PgError::internal("DEPENDS ON EXTENSION: unexpected object kind")),
            };
            Ok(ext(ExtDdl::DependsOnExtension { object: target, no: *no, extension: b.ident(extension), tag }))
        }
        ExtStmt::DropExtension { if_exists, names, cascade } => {
            let names = names.iter().map(|n| b.ident(n)).collect();
            Ok(ext(ExtDdl::DropExtensions { if_exists: *if_exists, names, cascade: *cascade }))
        }
        _ => Err(PgError::internal("bind_extension_stmt: unexpected statement variant")),
    }
}

pub(super) fn bind_security_label(
    b: &mut Binder,
    provider: Option<&sqlparser::ast::Ident>,
    object: &ObjectRef,
    label: &Option<String>,
) -> Result<BoundStatement> {
    // The lookups come after the provider check (PG `ExecSecLabelStmt`), so a failed lookup is
    // carried as `Unresolved` and reported by the catalog in the same order.
    let object = match object {
        ObjectRef::Relation { keyword, name }
            if matches!(keyword.as_str(), "TABLE" | "VIEW" | "MATERIALIZED VIEW" | "SEQUENCE" | "FOREIGN TABLE") =>
        {
            match qname(b, name) {
                Ok(name) => ExtObjRef::Relation { keyword: keyword.to_ascii_lowercase(), name },
                Err(e) => ExtObjRef::Unresolved(Box::new(e)),
            }
        }
        ObjectRef::Schema(name) => ExtObjRef::Schema(b.ident(name)),
        // Tablespaces, databases, roles and languages resolve through `comment_address`; a failed lookup waits for the provider check.
        ObjectRef::Named { keyword, .. }
            if matches!(keyword.as_str(), "TABLESPACE" | "DATABASE" | "ROLE" | "LANGUAGE") =>
        {
            match comment_address(b, object) {
                Ok(addr) => ExtObjRef::Address(addr),
                Err(e) => ExtObjRef::Unresolved(Box::new(e)),
            }
        }
        ObjectRef::Routine { keyword, name, args } => match func_ref(b, name, args) {
            Ok(func) => ExtObjRef::Routine { keyword: keyword.clone(), func },
            Err(e) => ExtObjRef::Unresolved(Box::new(unpositioned(e))),
        },
        ObjectRef::Aggregate(sig) => match agg_ref(b, sig) {
            Ok(agg) => ExtObjRef::Aggregate(agg),
            Err(e) => ExtObjRef::Unresolved(Box::new(unpositioned(e))),
        },
        ObjectRef::Publication(name) => ExtObjRef::Publication(b.ident(name)),
        ObjectRef::Subscription(name) => ExtObjRef::Subscription(b.ident(name)),
        ObjectRef::EventTrigger(name) => ExtObjRef::EventTrigger(b.ident(name)),
        ObjectRef::Type { keyword, ty } => match tn(b, ty) {
            Ok(name) if keyword == "DOMAIN" => ExtObjRef::Domain(name),
            Ok(name) => ExtObjRef::Type { domain: false, name },
            Err(e) => ExtObjRef::Unresolved(Box::new(e)),
        },
        ObjectRef::Column(name) => {
            // An unqualified column name fails after the provider check, as in PG's get_object_address.
            let mut parts = name.0.clone();
            let column = match parts.pop() {
                Some(ObjectNamePart::Identifier(column)) if !parts.is_empty() => Some(column),
                _ => None,
            };
            match (column, qname(b, &ObjectName(parts))) {
                (Some(column), Ok(table)) => ExtObjRef::Column { table, column: b.ident(&column) },
                (None, _) => ExtObjRef::Unresolved(Box::new(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    "column name must be qualified",
                ))),
                (Some(_), Err(e)) => ExtObjRef::Unresolved(Box::new(e)),
            }
        }
        // PG `SecLabelSupportsObjectType` (`seclabel.c:37-82,157`): reject unsupported kinds after provider lookup.
        o if matches!(o, ObjectRef::Collation(_) | ObjectRef::Conversion(_) | ObjectRef::Extension(_))
            || matches!(o, ObjectRef::Relation { keyword, .. } if keyword == "INDEX")
            || matches!(o, ObjectRef::Named { keyword, .. } if keyword == "FOREIGN DATA WRAPPER")
            || matches!(o, ObjectRef::Other { keyword } if matches!(keyword.as_str(), "TEXT SEARCH" | "STATISTICS" | "ACCESS METHOD" | "SERVER")) =>
        {
            ExtObjRef::Unresolved(Box::new(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                "security labels are not supported for this type of object",
            )))
        }
        ObjectRef::LargeObject(oid) => crate::binder::ddl_alter_other::parse_oid(oid)
            .map_or_else(|e| ExtObjRef::Unresolved(Box::new(e)), ExtObjRef::LargeObject),
        _ => return Err(PgError::internal("SECURITY LABEL: unexpected object kind")),
    };
    Ok(ext(ExtDdl::SecurityLabel {
        provider: provider.as_ref().map(|p| b.ident(p)),
        object,
        label: label.clone(),
    }))
}

pub(super) fn bind_comment(b: &mut Binder, object: &ObjectRef, text: Option<&str>) -> Result<BoundStatement> {
    let text = text.filter(|s| !s.is_empty()).map(str::to_owned);
    let resolved = match object {
        ObjectRef::Relation { keyword, name } if keyword == "FOREIGN TABLE" => {
            return crate::binder::ddl_drop::comment_foreign_table(b, name, text);
        }
        ObjectRef::Policy { .. } => Some(ExtObjRef::Address(comment_address(b, object)?)),
        ObjectRef::Named { name, .. } => {
            let addr = comment_address(b, object)?;
            if matches!(addr.class, ObjClass::TsConfig | ObjClass::TsDictionary) {
                let written = qname(b, name)?.display();
                require_owner(b, &addr, Some(Written::as_named(&written)))?;
            }
            Some(ExtObjRef::Address(addr))
        }
        _ => ext_obj_ref(b, object)
            .and_then(|o| match o {
                Some(o) => Ok(Some(o)),
                None => Ok(extension_member_object(b, object)?.map(ExtObjRef::Address)),
            })
            .map_err(crate::binder::ddl_drop::drop_comment_position)?,
    };
    let Some(o) = resolved else { return Err(PgError::internal("COMMENT ON: unexpected object kind")); };
    Ok(ext(ExtDdl::Comment { object: o, text }))
}
