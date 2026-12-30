//! Binding of the extensibility statements (amendment pgarbor-sql-05): identifiers are folded,
//! written types become `TypeName`s and roles OIDs; object lookups happen in the catalog
//! (`CatalogTxn::run_ext`) except where an existing bound statement is reused (ALTER AGGREGATE ->
//! `AlterAction` on the function, DROP AGGREGATE -> `BoundDrop` of kind `Aggregate`).
use pgarbor_catalog::ddl::drop_stmt::{DropKind, DropTarget};
use pgarbor_catalog::ddl::ext_aggregate::lookup_aggregate;
use pgarbor_catalog::ddl::ext_spec::*;
use pgarbor_catalog::ddl::foreign::{ForeignDdl, ForeignKind, MappingUser, OptionChange};
use pgarbor_catalog::ddl::statistics::wrong_relation_kind;
use pgarbor_catalog::model::{ObjClass, ObjectAddress, RelKind};
use pgarbor_catalog::ownership::Written;
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::names::TypeName;
use sqlparser::ast::{ArgMode, DataType, Expr, Ident, ObjectName, ObjectNamePart, OperateFunctionArg};

use super::context::{Binder, ExprCtx};
use super::rights::require_owner;
use super::stored;
use super::types::data_type_to_type_name;
use crate::ext_stmt::*;
use crate::ir::{AlterAction, BoundDrop, BoundStatement, ExprKind};

fn ext(d: ExtDdl) -> BoundStatement {
    BoundStatement::Ext(Box::new(d))
}

/// Folded `[schema.]name`.
fn qname(b: &mut Binder, name: &ObjectName) -> Result<QName> {
    let q = b.qual(name)?;
    if let Some(catalog) = q.catalog.as_ref().filter(|c| **c != b.ctx.session.database) {
        return Err(crate::diag::cross_database(&format!("{catalog}.{}", q.display()), None));
    }
    Ok(QName { schema: q.schema, name: q.name })
}

fn oper_qname(b: &mut Binder, n: &OperName) -> QName {
    let schema = n.schema.as_ref().map(|s| b.ident(s));
    QName { schema, name: n.name.clone() }
}

fn tn(b: &mut Binder, dt: &DataType) -> Result<TypeName> {
    data_type_to_type_name(b, dt, None)
}

/// The simple-name reading of a `func_type` def_arg (PG `TypeName.names`).
pub(super) fn type_as_qname(b: &mut Binder, dt: &DataType) -> Option<QName> {
    match dt {
        DataType::Custom(obj, mods) if mods.is_empty() => {
            let parts: Vec<&Ident> = obj
                .0
                .iter()
                .filter_map(|p| match p {
                    ObjectNamePart::Identifier(i) => Some(i),
                    _ => None,
                })
                .collect();
            match parts.as_slice() {
                [n] => Some(QName { schema: None, name: b.ident(n) }),
                [s, n] => Some(QName { schema: Some(b.ident(s)), name: b.ident(n) }),
                [_, s, n] => Some(QName { schema: Some(b.ident(s)), name: b.ident(n) }),
                _ => None,
            }
        }
        _ => None,
    }
}

fn def_items(b: &mut Binder, defs: &[DefElem]) -> Result<Vec<DefItem>> {
    let mut out = Vec::with_capacity(defs.len());
    for d in defs {
        let value = match &d.arg {
            None => None,
            Some(DefArg::Type(dt)) => {
                let qn = type_as_qname(b, dt);
                Some(DefVal::Type { tn: tn(b, dt)?, setof: false, qname: qn })
            }
            Some(DefArg::Setof(dt)) => {
                let qn = type_as_qname(b, dt);
                Some(DefVal::Type { tn: tn(b, dt)?, setof: true, qname: qn })
            }
            Some(DefArg::Operator(o)) => Some(DefVal::Oper(oper_qname(b, o))),
            Some(DefArg::Number(n)) => Some(DefVal::Number(n.clone())),
            Some(DefArg::String(s)) => Some(DefVal::Str(s.clone())),
            Some(DefArg::Keyword(k)) => Some(DefVal::Str(k.clone())),
        };
        out.push(DefItem { name: d.name.clone(), value, pos: d.pos, arg_pos: d.arg_pos });
    }
    Ok(out)
}

fn oper_arg(b: &mut Binder, a: &OperArg) -> Result<OperArgType> {
    match a {
        Some(dt) => Ok(Some(tn(b, dt)?)),
        None => Ok(None),
    }
}

fn oper_ref(b: &mut Binder, sig: &OperSig) -> Result<OperRef> {
    let name = oper_qname(b, &sig.name);
    Ok(OperRef { name, left: oper_arg(b, &sig.left)?, right: oper_arg(b, &sig.right)? })
}

fn agg_args(b: &mut Binder, a: &AggrArgs) -> Result<AggArgsSpec> {
    let mut args = Vec::with_capacity(a.args.len());
    for x in &a.args {
        let name = x.name.as_ref().map(|n| b.ident(n)).unwrap_or_default();
        args.push(AggArgSpec {
            name,
            ty: tn(b, &x.data_type)?,
            mode: if matches!(x.mode, Some(ArgMode::Variadic)) { b'v' } else { b'i' },
            explicit_mode: x.mode.is_some(),
        });
    }
    Ok(AggArgsSpec { args, order_by_at: a.order_by_at, star: a.star })
}

fn agg_ref(b: &mut Binder, s: &AggSig) -> Result<AggRef> {
    Ok(AggRef { name: qname(b, &s.name)?, args: agg_args(b, &s.args)? })
}

fn role(b: &mut Binder, id: &Ident) -> Result<Oid> {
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

fn alter_ext(b: &mut Binder, a: &AlterAct) -> Result<AlterExt> {
    Ok(match a {
        AlterAct::Rename(n) => AlterExt::Rename(b.ident(n)),
        AlterAct::Owner(r) => AlterExt::Owner(role(b, r)?),
        AlterAct::SetSchema(s) => AlterExt::SetSchema(b.ident(s)),
    })
}
pub(super) fn option_changes(b: &mut Binder, options: &[OptionElem]) -> Vec<OptionChange> {
    options.iter().map(|o| OptionChange { action: o.action, name: b.ident(&o.name), value: o.value.clone() }).collect()
}

/// The role of a user mapping. An unknown role is an error unless `missing_ok`.
fn mapping_user(b: &mut Binder, user: &Ident, missing_ok: bool) -> Result<MappingUser> {
    let name = b.ident(user);
    if name == "public" {
        return Ok(MappingUser::Public);
    }
    match role(b, user) {
        Ok(oid) => Ok(MappingUser::Role(oid)),
        Err(e) if missing_ok && e.sqlstate == SqlState::UNDEFINED_OBJECT => Ok(MappingUser::Missing(name)),
        Err(e) => Err(e),
    }
}

fn foreign(b: &mut Binder, stmt: &ForeignStmt) -> Result<ForeignDdl> {
    let kind = |server: bool| if server { ForeignKind::Server } else { ForeignKind::Wrapper };
    Ok(match stmt {
        ForeignStmt::Wrapper { create, name, functions, options } => {
            let mut handler = None;
            let mut validator = None;
            for f in functions {
                let slot = if f.validator { &mut validator } else { &mut handler };
                if slot.is_some() {
                    return Err(crate::diag::syntax("conflicting or redundant options", f.pos));
                }
                *slot = Some(match &f.function {
                    Some(name) => Some(qname(b, name)?),
                    None => None,
                });
            }
            let (name, options) = (b.ident(name), option_changes(b, options));
            if *create {
                ForeignDdl::CreateWrapper { name, handler: handler.flatten(), validator: validator.flatten(), options }
            } else {
                ForeignDdl::AlterWrapper { name, handler, validator, options }
            }
        }
        ForeignStmt::CreateServer { if_not_exists, name, server_type, version, wrapper, options } => {
            ForeignDdl::CreateServer {
                if_not_exists: *if_not_exists,
                name: b.ident(name),
                server_type: server_type.clone(),
                version: version.clone(),
                wrapper: b.ident(wrapper),
                options: option_changes(b, options),
            }
        }
        ForeignStmt::AlterServer { name, version, options } => {
            ForeignDdl::AlterServer { name: b.ident(name), version: version.clone(), options: option_changes(b, options) }
        }
        ForeignStmt::CreateMapping { if_not_exists, user, server, options } => ForeignDdl::CreateMapping {
            if_not_exists: *if_not_exists,
            user: mapping_user(b, user, false)?,
            server: b.ident(server),
            options: option_changes(b, options),
        },
        ForeignStmt::AlterMapping { user, server, options } => ForeignDdl::AlterMapping {
            user: mapping_user(b, user, false)?,
            server: b.ident(server),
            options: option_changes(b, options),
        },
        ForeignStmt::DropMapping { if_exists, user, server } => ForeignDdl::DropMapping {
            if_exists: *if_exists,
            user: mapping_user(b, user, *if_exists)?,
            server: b.ident(server),
        },
        ForeignStmt::Alter { server, name, action } => {
            ForeignDdl::Alter { kind: kind(*server), name: b.ident(name), action: alter_ext(b, action)? }
        }
        // The remote schema and the table filter are for the wrapper's handler, which PGArbor does not call.
        ForeignStmt::ImportSchema { server, local_schema, options, .. } => ForeignDdl::ImportSchema {
            server: b.ident(server),
            local_schema: b.ident(local_schema),
            options: option_changes(b, options),
        },
        ForeignStmt::TableOptions { foreign, if_exists, table, actions } => ForeignDdl::TableOptions {
            foreign: *foreign,
            if_exists: *if_exists,
            table: qname(b, table)?,
            changes: actions.iter().map(|(c, o)| (c.as_ref().map(|c| b.ident(c)), option_changes(b, o))).collect(),
        },
        ForeignStmt::TableMixed { .. } => return Err(PgError::internal("mixed ALTER TABLE routed by dispatch")),
        ForeignStmt::Drop { server, if_exists, names, cascade } => ForeignDdl::Drop {
            kind: kind(*server),
            if_exists: *if_exists,
            names: names.iter().map(|n| b.ident(n)).collect(),
            cascade: *cascade,
        },
    })
}

fn func_ref(b: &mut Binder, name: &ObjectName, args: &Option<Vec<OperateFunctionArg>>) -> Result<FuncRef> {
    let n = qname(b, name)?;
    let args = match args {
        None => None,
        Some(list) => {
            let mut v = Vec::new();
            for a in list {
                if matches!(a.mode, Some(ArgMode::Out)) {
                    continue;
                }
                v.push(tn(b, &a.data_type)?);
            }
            Some(v)
        }
    };
    Ok(FuncRef { name: n, args })
}

fn opclass_items(b: &mut Binder, items: &[OpClassItem]) -> Result<Vec<OpClassItemSpec>> {
    let mut out = Vec::new();
    for it in items {
        out.push(match it {
            OpClassItem::Operator { number, op, args, order_family, .. } => {
                let types = match args {
                    Some((l, r)) => Some((oper_arg(b, l)?, oper_arg(b, r)?)),
                    None => None,
                };
                let order_family = match order_family {
                    Some(f) => Some(qname(b, f)?),
                    None => None,
                };
                OpClassItemSpec::Operator { number: *number, op: oper_qname(b, op), types, order_family }
            }
            OpClassItem::Function { number, types, func, func_args, .. } => {
                let types = match types {
                    Some(list) => {
                        let mut v = Vec::new();
                        for t in list {
                            v.push(oper_arg(b, t)?);
                        }
                        Some(v)
                    }
                    None => None,
                };
                OpClassItemSpec::Function { number: *number, types, func: func_ref(b, func, func_args)? }
            }
            OpClassItem::Storage(dt) => OpClassItemSpec::Storage(tn(b, dt)?),
        });
    }
    Ok(out)
}

/// ALTER EXTENSION ADD|DROP targets the binder resolves to an address: TYPE (the type's
/// `pg_type` row), and relations, routines and schemas through the COMMENT ON lookups.
fn extension_member_object(b: &mut Binder, o: &ObjectRef) -> Result<Option<pgarbor_catalog::model::ObjectAddress>> {
    if let ObjectRef::Type { ty, .. } = o {
        let tn = tn(b, ty)?;
        let oid = pgarbor_types::names::resolve_type_name(b.env, &tn)?.oid;
        return Ok(Some(pgarbor_catalog::model::ObjectAddress::type_(oid)));
    }
    super::ddl_drop::extension_member_address(b, o)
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
    matches!(o, ObjectRef::Extension(_) | ObjectRef::Publication(_) | ObjectRef::Subscription(_) | ObjectRef::Statistics(_))
        || matches!(o, ObjectRef::Relation { keyword, .. } if keyword == "INDEX")
        || matches!(o, ObjectRef::Named { keyword, .. } if matches!(keyword.as_str(), "DATABASE" | "ROLE" | "TABLESPACE"))
}

fn alter_extension_member_ref(b: &mut Binder, o: &ObjectRef) -> Result<ExtObjRef> {
    if let Some(r) = ext_obj_ref(b, o)? {
        return Ok(r);
    }
    if matches!(o, ObjectRef::Named { keyword, .. } if matches!(keyword.as_str(), "ACCESS METHOD" | "TEXT SEARCH DICTIONARY" | "TEXT SEARCH CONFIGURATION" | "TEXT SEARCH PARSER" | "TEXT SEARCH TEMPLATE" | "LANGUAGE" | "FOREIGN DATA WRAPPER" | "SERVER")) {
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
        ObjectRef::Transform { for_type, language } => ExtObjRef::Transform { for_type: tn(b, for_type)?, language: b.ident(language) },
        _ => return Ok(None),
    }))
}

/// CREATE STATISTICS (PG `ProcessUtilitySlow` and `transformStatsStmt`): exactly one plain relation, whose
/// columns the expressions may read. Everything else is checked by the catalog.
fn create_statistics(
    b: &mut Binder,
    if_not_exists: bool,
    name: Option<&ObjectName>,
    kinds: &[Ident],
    keys: &[StatsKeyAst],
    from: &[StatsFromAst],
) -> Result<BoundStatement> {
    let unsupported = |m: &str| PgError::new(SqlState::FEATURE_NOT_SUPPORTED, m);
    let table = match from {
        [StatsFromAst::Relation { name, .. }] => qname(b, name)?,
        [StatsFromAst::Other] => {
            return Err(unsupported("CREATE STATISTICS only supports relation names in the FROM clause"))
        }
        _ => return Err(unsupported("only a single relation is allowed in CREATE STATISTICS")),
    };
    let relation = match b.env.lookup_class(table.schema.as_deref(), &table.name)? {
        Some(ClassRef::Relation(oid)) => oid,
        Some(ClassRef::Index(_) | ClassRef::SystemIndex(_)) => {
            return Err(wrong_relation_kind(&table.name, RelKind::Index))
        }
        Some(ClassRef::Sequence(_)) => return Err(wrong_relation_kind(&table.name, RelKind::Sequence)),
        None => {
            let message = format!("relation \"{}\" does not exist", table.display());
            return Err(PgError::new(SqlState::UNDEFINED_TABLE, message));
        }
    };
    let name = name.map(|n| qname(b, n)).transpose()?;
    let kinds = kinds.iter().map(|k| b.ident(k)).collect();
    let mut bound = Vec::with_capacity(keys.len());
    for key in keys {
        bound.push(match key {
            StatsKeyAst::Column(c) => StatisticsKey::Name(b.ident(c)),
            StatsKeyAst::Expr(e) => statistics_expression(b, relation, e)?,
        });
    }
    Ok(ext(ExtDdl::CreateStatistics(StatisticsSpec { if_not_exists, name, kinds, keys: bound, relation })))
}

fn statistics_expression(b: &mut Binder, relation: Oid, e: &Expr) -> Result<StatisticsKey> {
    let bound = stored::bind_relation_expr(b, e, relation, ExprCtx::statistics_expr())?;
    let mut refs = Vec::new();
    bound.collect_columns(0, &mut refs);
    if refs.iter().any(|r| r.attnum <= 0) {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "statistics creation on system columns is not supported",
        ));
    }
    if let ExprKind::Column(c) = &bound.kind {
        return Ok(StatisticsKey::Column(c.attnum));
    }
    let mut columns: Vec<i16> = refs.iter().map(|r| r.attnum).collect();
    columns.sort_unstable();
    columns.dedup();
    let env = b.env;
    // PG `CheckAttributeType(NULL, exprType(expr), exprCollation(expr), ...)`: a collatable expression
    // whose collation is indeterminate (conflicting explicit collations) is refused.
    let collation_of = |a: i16| env.snapshot().relation(relation).and_then(|r| r.column(a)).map(|c| c.collation);
    let collatable = pgarbor_types::TypeEnv::type_info(b.env, bound.ty.oid).is_some_and(|t| t.is_collatable());
    if collatable && super::order::table_expr_collation(b, &bound, &collation_of)?.is_none() {
        let msg = format!(
            "no collation was derived for expression with collatable type {}",
            b.type_name(bound.ty)
        );
        return Err(PgError::new(SqlState::INVALID_TABLE_DEFINITION, msg)
            .with_hint("Use the COLLATE clause to set the collation explicitly."));
    }
    let names = |a: i16| env.snapshot().relation(relation).and_then(|r| r.column(a)).map(|c| c.name.clone());
    let expr = stored::store_expr(b, &bound, Some(relation), &names)?;
    Ok(StatisticsKey::Expr { expr, ty: bound.ty, columns })
}

/// Bind the text of a stored statistics expression again, as CREATE STATISTICS would against the
/// relation as it is now (PG `ATPostAlterTypeCleanup` recreates the object from its definition).
pub fn rebind_statistics_expression(b: &mut Binder, relation: Oid, stored: &pgarbor_catalog::StoredExpr) -> Result<StatisticsKey> {
    let _names = b.env.enter_stored(&stored.sql, &stored.depends_on);
    let _casts = b.env.enter_stored_casts(stored);
    let ast = crate::parser::parse_expr_text(&stored.sql)?;
    b.in_stored_text(|b| statistics_expression(b, relation, &ast)).map_err(|mut e| {
        e.position = None;
        e
    })
}

fn ts_args(b: &mut Binder, defs: &[DefElem]) -> Vec<(String, Option<TsArg>)> {
    defs.iter()
        .map(|def| {
            let value = def.arg.as_ref().map(|arg| match arg {
                DefArg::Type(dt) | DefArg::Setof(dt) => match type_as_qname(b, dt) {
                    Some(name) => TsArg::Name(name),
                    None => TsArg::Text(dt.to_string().to_ascii_lowercase()),
                },
                DefArg::String(s) | DefArg::Keyword(s) => TsArg::Text(s.clone()),
                DefArg::Number(n) => TsArg::Number(n.clone()),
                DefArg::Operator(o) => TsArg::Name(oper_qname(b, o)),
            });
            (def.name.clone(), value)
        })
        .collect()
}

/// `ExtraStatement::Ext`.
pub fn bind_ext(b: &mut Binder, stmt: &ExtStmt) -> Result<BoundStatement> {
    match stmt {
        ExtStmt::CreateStatistics { if_not_exists, name, kinds, keys, from } => {
            create_statistics(b, *if_not_exists, name.as_ref(), kinds, keys, from)
        }
        ExtStmt::AlterStatistics { name, action } => {
            Ok(ext(ExtDdl::AlterStatistics { name: qname(b, name)?, action: alter_ext(b, action)? }))
        }
        ExtStmt::SetStatisticsTarget { name, if_exists, target } => Ok(ext(ExtDdl::SetStatisticsTarget {
            name: qname(b, name)?,
            if_exists: *if_exists,
            target: *target,
        })),
        ExtStmt::DropStatistics { names, if_exists, cascade } => Ok(ext(ExtDdl::DropStatistics {
            names: names.iter().map(|n| qname(b, n)).collect::<Result<_>>()?,
            if_exists: *if_exists,
            cascade: *cascade,
        })),
        ExtStmt::CreateTsConfig { name, defs } => {
            let name = qname(b, name)?;
            let defs = defs.iter().map(|def| {
                let value = match &def.arg {
                    Some(DefArg::Type(dt)) => type_as_qname(b, dt).map_or(TsOptionValue::Invalid, TsOptionValue::Name),
                    Some(DefArg::String(s) | DefArg::Keyword(s)) => TsOptionValue::Name(QName::new(None, s.clone())),
                    Some(DefArg::Operator(o)) => TsOptionValue::Name(oper_qname(b, o)),
                    None => TsOptionValue::Missing,
                    _ => TsOptionValue::Invalid,
                };
                (def.name.clone(), value)
            }).collect();
            Ok(ext(ExtDdl::CreateTsConfig { name, defs }))
        }
        ExtStmt::CreateType { name, body } => {
            let definition = match body {
                CreateTypeBody::Listed(rep) => return super::ddl_objects::bind_create_type(b, name, Some(rep)),
                CreateTypeBody::Shell => TypeDefinition::Shell,
                CreateTypeBody::Base(defs) => TypeDefinition::Base(def_items(b, defs)?),
                CreateTypeBody::Range(defs) => TypeDefinition::Range(def_items(b, defs)?),
            };
            Ok(ext(ExtDdl::CreateType { name: qname(b, name)?, definition }))
        }
        ExtStmt::AlterTypeSet { name, defs } => {
            let n = qname(b, name)?;
            let tn = TypeName { schema: n.schema, name: n.name, quoted: true, ..Default::default() };
            let ty = pgarbor_types::names::resolve_type_name(b.env, &tn)?.oid;
            Ok(ext(ExtDdl::AlterTypeSet { ty, defs: def_items(b, defs)? }))
        }
        ExtStmt::AlterTypeAttributes { name, actions } => super::ddl_alter::bind_alter_type_attributes(b, name, actions),
        ExtStmt::AlterTsConfig { name, action } => {
            Ok(ext(ExtDdl::AlterTsConfig { name: qname(b, name)?, action: alter_ext(b, action)? }))
        }
        ExtStmt::MapTsConfig { name, tokens, action } => {
            let action = match action {
                TsMappingAst::Drop { if_exists } => TsMapping::Drop { if_exists: *if_exists },
                TsMappingAst::Set { overwrite, dictionaries } => TsMapping::Set {
                    overwrite: *overwrite,
                    dictionaries: dictionaries.iter().map(|d| qname(b, d)).collect::<Result<_>>()?,
                },
                TsMappingAst::Replace { old, new } => TsMapping::Replace { old: qname(b, old)?, new: qname(b, new)? },
            };
            let tokens = tokens.iter().map(|token| b.ident(token)).collect();
            Ok(ext(ExtDdl::MapTsConfig { name: qname(b, name)?, tokens, action }))
        }
        ExtStmt::DropTsConfig { names, if_exists, cascade } => Ok(ext(ExtDdl::DropTsConfig {
            names: names.iter().map(|n| qname(b, n)).collect::<Result<_>>()?,
            if_exists: *if_exists,
            cascade: *cascade,
        })),
        ExtStmt::CreateTsDictionary { name, defs } => {
            let name = qname(b, name)?;
            let defs = ts_args(b, defs);
            Ok(ext(ExtDdl::CreateTsDictionary { name, defs }))
        }
        ExtStmt::AlterTsDictionaryOptions { name, defs } => {
            let name = qname(b, name)?;
            let defs = ts_args(b, defs);
            Ok(ext(ExtDdl::AlterTsDictionaryOptions { name, defs }))
        }
        ExtStmt::AlterTsDictionary { name, action } => {
            Ok(ext(ExtDdl::AlterTsDictionary { name: qname(b, name)?, action: alter_ext(b, action)? }))
        }
        ExtStmt::DropTsDictionaries { names, if_exists, cascade } => Ok(ext(ExtDdl::DropTsDictionaries {
            names: names.iter().map(|n| qname(b, n)).collect::<Result<_>>()?,
            if_exists: *if_exists,
            cascade: *cascade,
        })),
        ExtStmt::CreateTsSupport { template, name, defs } => {
            let name = qname(b, name)?;
            let defs = ts_args(b, defs);
            Ok(ext(ExtDdl::CreateTsSupport { template: *template, name, defs }))
        }
        ExtStmt::AlterTsSupport { template, name, action } => Ok(ext(ExtDdl::AlterTsSupport {
            template: *template,
            name: qname(b, name)?,
            action: alter_ext(b, action)?,
        })),
        ExtStmt::DropTsParsers { template, names, if_exists, cascade } => Ok(ext(ExtDdl::DropTsParsers {
            template: *template,
            cascade: *cascade,
            names: names.iter().map(|n| qname(b, n)).collect::<Result<_>>()?,
            if_exists: *if_exists,
        })),
        ExtStmt::CreateOperator { name, defs } => {
            let name = oper_qname(b, name);
            let defs = def_items(b, defs)?;
            Ok(ext(ExtDdl::CreateOperator { name, defs }))
        }
        ExtStmt::AlterOperator { sig, action } => {
            let op = oper_ref(b, sig)?;
            Ok(ext(match action {
                AlterOperatorAction::Owner(r) => ExtDdl::AlterOperatorOwner { op, owner: role(b, r)? },
                AlterOperatorAction::SetSchema(s) => ExtDdl::AlterOperatorSchema { op, schema: b.ident(s) },
                AlterOperatorAction::Set(defs) => ExtDdl::AlterOperatorSet { op, defs: def_items(b, defs)? },
            }))
        }
        ExtStmt::DropOperator { if_exists, sigs, cascade } => {
            let mut ops = Vec::new();
            for s in sigs {
                ops.push(oper_ref(b, s)?);
            }
            Ok(ext(ExtDdl::DropOperators { if_exists: *if_exists, ops, cascade: *cascade }))
        }
        ExtStmt::CreateAggregate { or_replace, name, args, defs, .. } => {
            let name = qname(b, name)?;
            let args = match args {
                Some(a) => Some(agg_args(b, a)?),
                None => None,
            };
            let defs = def_items(b, defs)?;
            Ok(ext(ExtDdl::CreateAggregate { or_replace: *or_replace, name, args, defs }))
        }
        ExtStmt::AlterAggregate { sig, action } => {
            let r = agg_ref(b, sig)?;
            let func = lookup_aggregate(b.env, &r, false)?.unwrap_or(0);
            let inner = match action {
                AlterAct::Rename(n) => AlterAction::RenameFunction { func, new_name: b.ident(n) },
                AlterAct::Owner(r) => AlterAction::FunctionOwner { func, new_owner: role(b, r)? },
                AlterAct::SetSchema(s) => {
                    let s = b.ident(s);
                    let ns = b.env.explicit_namespace_oid(&s)?;
                    AlterAction::SetFunctionSchema { func, new_schema: ns }
                }
            };
            Ok(BoundStatement::Alter(Box::new(AlterAction::Routine { tag: "ALTER AGGREGATE", inner: Box::new(inner) })))
        }
        ExtStmt::DropAggregate { if_exists, sigs, cascade } => {
            let mut targets = Vec::new();
            let mut notices = Vec::new();
            for s in sigs {
                let r = agg_ref(b, s)?;
                let mut types = Vec::new();
                let mut spellings = Vec::new();
                let mut skip = false;
                for a in &r.args.args {
                    spellings.push(a.ty.grammar_text());
                    match pgarbor_types::names::resolve_type_name(b.env, &a.ty) {
                        Ok(t) => types.push(t.oid),
                        Err(e) if *if_exists && e.sqlstate == SqlState::UNDEFINED_OBJECT => {
                            let mut n = PgError::notice(format!("type \"{}\" does not exist, skipping", a.ty.grammar_text()));
                            n.sqlstate = SqlState::SUCCESSFUL_COMPLETION;
                            notices.push(n);
                            skip = true;
                            break;
                        }
                        Err(e) if *if_exists && e.sqlstate == SqlState::INVALID_SCHEMA_NAME => {
                            notices.push(PgError::notice(format!("{}, skipping", e.message)));
                            skip = true;
                            break;
                        }
                        Err(e) => return Err(e),
                    }
                }
                if skip {
                    continue;
                }
                targets.push(DropTarget { schema: r.name.schema, name: r.name.name, special_role: false, args: Some(types), all_args_lookup: false, arg_spellings: Some(spellings) });
            }
            for n in notices {
                b.notice(n);
            }
            if targets.is_empty() {
                return Ok(BoundStatement::Noop { tag: "DROP AGGREGATE".to_string(), notices: Vec::new() });
            }
            Ok(BoundStatement::Drop(Box::new(BoundDrop {
                kind: DropKind::Aggregate,
                targets,
                if_exists: *if_exists,
                cascade: *cascade, concurrently: false
            })))
        }
        ExtStmt::CreateOpFamily { name, method } => {
            Ok(ext(ExtDdl::CreateOpFamily { name: qname(b, name)?, method: b.ident(method) }))
        }
        ExtStmt::AlterOpFamilyAdd { name, method, items } => {
            let name = qname(b, name)?;
            let method = b.ident(method);
            let items = opclass_items(b, items)?;
            Ok(ext(ExtDdl::AlterOpFamilyAdd { name, method, items }))
        }
        ExtStmt::AlterOpFamilyDrop { name, method, items } => {
            let name = qname(b, name)?;
            let method = b.ident(method);
            let mut out = Vec::new();
            for it in items {
                let mut types = Vec::new();
                for t in &it.types {
                    match t {
                        Some(dt) => types.push(tn(b, dt)?),
                        None => return Err(PgError::new(SqlState::SYNTAX_ERROR, "syntax error at or near \"NONE\"")),
                    }
                }
                out.push(OpFamilyDropSpec { is_operator: it.is_operator, number: it.number, types });
            }
            Ok(ext(ExtDdl::AlterOpFamilyDrop { name, method, items: out }))
        }
        ExtStmt::AlterOpFamily { name, method, action } => {
            let name = qname(b, name)?;
            let method = b.ident(method);
            Ok(ext(ExtDdl::AlterOpFamily { name, method, action: alter_ext(b, action)? }))
        }
        ExtStmt::DropOpFamily { if_exists, names, method, cascade } => {
            let mut v = Vec::new();
            for n in names {
                v.push(qname(b, n)?);
            }
            Ok(ext(ExtDdl::DropOpFamilies { if_exists: *if_exists, names: v, method: b.ident(method), cascade: *cascade }))
        }
        ExtStmt::CreateOpClass { name, is_default, for_type, method, family, items } => {
            let name = qname(b, name)?;
            let for_type = tn(b, for_type)?;
            let method = b.ident(method);
            let family = match family {
                Some(f) => Some(qname(b, f)?),
                None => None,
            };
            let items = opclass_items(b, items)?;
            Ok(ext(ExtDdl::CreateOpClass { name, is_default: *is_default, for_type, method, family, items }))
        }
        ExtStmt::AlterOpClass { name, method, action } => {
            let name = qname(b, name)?;
            let method = b.ident(method);
            Ok(ext(ExtDdl::AlterOpClass { name, method, action: alter_ext(b, action)? }))
        }
        ExtStmt::DropOpClass { if_exists, names, method, cascade } => {
            let mut v = Vec::new();
            for n in names {
                v.push(qname(b, n)?);
            }
            Ok(ext(ExtDdl::DropOpClasses { if_exists: *if_exists, names: v, method: b.ident(method), cascade: *cascade }))
        }
        ExtStmt::CreateCast { source, target, method, context } => {
            let source = tn(b, source)?;
            let target = tn(b, target)?;
            let (func, inout) = match method {
                CastMethodAst::Function { name, args } => (Some(func_ref(b, name, args)?), false),
                CastMethodAst::WithoutFunction => (None, false),
                CastMethodAst::Inout => (None, true),
            };
            Ok(ext(ExtDdl::CreateCast { source, target, func, inout, context: *context }))
        }
        ExtStmt::CreateEventTrigger { name, event, filters, function } => {
            let filters = filters.iter().map(|(v, vals)| (b.ident(v), vals.clone())).collect();
            Ok(ext(ExtDdl::CreateEventTrigger { name: b.ident(name), event: b.ident(event), filters, function: qname(b, function)? }))
        }
        ExtStmt::AlterEventTrigger { name, enabled, action } => {
            let action = match action {
                Some(a) => Some(alter_ext(b, a)?),
                None => None,
            };
            Ok(ext(ExtDdl::AlterEventTrigger { name: b.ident(name), enabled: *enabled, action }))
        }
        ExtStmt::CreatePublication { name, members, options } => {
            let defs = def_items(b, options)?;
            let (tables, schemas) = match members {
                PublicationMembers::Listed(objects) => {
                    let via_root = pgarbor_catalog::ddl::publication::via_partition_root(&defs)?;
                    super::ddl_publication::bind_objects(b, objects, Some(via_root))?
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
                    super::ddl_publication::bind_objects(b, objects, (*op != PubMemberOp::Drop).then_some(via_root))?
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
        ExtStmt::DropEventTrigger { if_exists, names, cascade } => {
            let names = names.iter().map(|n| b.ident(n)).collect();
            Ok(ext(ExtDdl::DropEventTriggers { if_exists: *if_exists, names, cascade: *cascade }))
        }
        ExtStmt::DropCast { if_exists, source, target, cascade } => {
            let source = tn(b, source)?;
            let target = tn(b, target)?;
            Ok(ext(ExtDdl::DropCast { if_exists: *if_exists, source, target, cascade: *cascade }))
        }
        ExtStmt::CreateConversion { is_default, name, for_encoding, to_encoding, func } => {
            let name = qname(b, name)?;
            let func = qname(b, func)?;
            Ok(ext(ExtDdl::CreateConversion {
                is_default: *is_default,
                name,
                for_encoding: for_encoding.clone(),
                to_encoding: to_encoding.clone(),
                func,
            }))
        }
        ExtStmt::AlterConversion { name, action } => {
            let name = qname(b, name)?;
            Ok(ext(ExtDdl::AlterConversion { name, action: alter_ext(b, action)? }))
        }
        ExtStmt::DropConversion { if_exists, names, cascade } => {
            let mut v = Vec::new();
            for n in names {
                v.push(qname(b, n)?);
            }
            Ok(ext(ExtDdl::DropConversions { if_exists: *if_exists, names: v, cascade: *cascade }))
        }
        ExtStmt::Foreign(stmt) => Ok(ext(ExtDdl::Foreign(foreign(b, stmt)?))),
        ExtStmt::DropAccessMethod { if_exists, names, cascade } => {
            let names = names.iter().map(|name| b.ident(name)).collect();
            Ok(ext(ExtDdl::DropAccessMethod { if_exists: *if_exists, names, cascade: *cascade }))
        }
        ExtStmt::CreateAccessMethod { name, index, handler } => {
            let name = b.ident(name);
            let handler = qname(b, handler)?;
            Ok(ext(ExtDdl::CreateAccessMethod { name, index: *index, handler }))
        }
        ExtStmt::CreateCollation { if_not_exists, name, from, defs } => {
            let name = qname(b, name)?;
            let from = match from {
                Some(f) => Some(qname(b, f)?),
                None => None,
            };
            let defs = def_items(b, defs)?;
            Ok(ext(ExtDdl::CreateCollation { if_not_exists: *if_not_exists, name, from, defs }))
        }
        ExtStmt::AlterCollation { name, action } => {
            let name = qname(b, name)?;
            let action = match action {
                Some(a) => Some(alter_ext(b, a)?),
                None => None,
            };
            Ok(ext(ExtDdl::AlterCollation { name, action }))
        }
        ExtStmt::DropCollation { if_exists, names, cascade } => {
            let mut v = Vec::new();
            for n in names {
                v.push(qname(b, n)?);
            }
            Ok(ext(ExtDdl::DropCollations { if_exists: *if_exists, names: v, cascade: *cascade }))
        }
        ExtStmt::CreateLanguage { or_replace, trusted, name, handler, inline, validator } => {
            let handler = qname(b, handler)?;
            let inline = inline.as_ref().map(|n| qname(b, n)).transpose()?;
            let validator = validator.as_ref().map(|n| qname(b, n)).transpose()?;
            let (or_replace, trusted, name) = (*or_replace, *trusted, b.ident(name));
            Ok(ext(ExtDdl::CreateLanguage { or_replace, trusted, name, handler, inline, validator }))
        }
        ExtStmt::AlterLanguage { name, action } => {
            Ok(ext(ExtDdl::AlterLanguage { name: b.ident(name), action: alter_ext(b, action)? }))
        }
        ExtStmt::DropLanguage { if_exists, names, cascade } => {
            let names = names.iter().map(|n| b.ident(n)).collect();
            Ok(ext(ExtDdl::DropLanguages { if_exists: *if_exists, names, cascade: *cascade }))
        }
        ExtStmt::CreateTransform { or_replace, for_type, language, from_sql, to_sql } => {
            let for_type = tn(b, for_type)?;
            let language = b.ident(language);
            let from_sql = from_sql.as_ref().map(|f| func_ref(b, &f.name, &f.args)).transpose()?;
            let to_sql = to_sql.as_ref().map(|f| func_ref(b, &f.name, &f.args)).transpose()?;
            Ok(ext(ExtDdl::CreateTransform { or_replace: *or_replace, for_type, language, from_sql, to_sql }))
        }
        ExtStmt::DropTransform { if_exists, for_type, language, cascade } => {
            let for_type = tn(b, for_type)?;
            let language = b.ident(language);
            Ok(ext(ExtDdl::DropTransform { if_exists: *if_exists, for_type, language, cascade: *cascade }))
        }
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
                return Err(PgError::new(SqlState::INVALID_OBJECT_DEFINITION, "cannot add an object of this type to an extension"));
            }
            let object = alter_extension_member_ref(b, object).unwrap_or_else(|e| ExtObjRef::Unresolved(Box::new(unpositioned(e))));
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
        ExtStmt::SecurityLabel { provider, object, label } => {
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
                    || matches!(o, ObjectRef::Other { keyword } if matches!(keyword.as_str(), "TEXT SEARCH" | "STATISTICS" | "ACCESS METHOD" | "SERVER")) => {
                    ExtObjRef::Unresolved(Box::new(PgError::new(SqlState::WRONG_OBJECT_TYPE, "security labels are not supported for this type of object")))
                }
                ObjectRef::LargeObject(oid) => super::ddl_alter_other::parse_oid(oid).map_or_else(|e| ExtObjRef::Unresolved(Box::new(e)), ExtObjRef::LargeObject),
                _ => return Err(PgError::internal("SECURITY LABEL: unexpected object kind")),
            };
            Ok(ext(ExtDdl::SecurityLabel {
                provider: provider.as_ref().map(|p| b.ident(p)),
                object,
                label: label.clone(),
            }))
        }
        ExtStmt::Comment { object, text } => {
            let text = text.as_deref().filter(|s| !s.is_empty()).map(str::to_owned);
            let resolved = match object {
                ObjectRef::Relation { keyword, name } if keyword == "FOREIGN TABLE" => {
                    return super::ddl_drop::comment_foreign_table(b, name, text);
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
                _ => ext_obj_ref(b, object).and_then(|o| match o {
                    Some(o) => Ok(Some(o)),
                    None => Ok(extension_member_object(b, object)?.map(ExtObjRef::Address)),
                }).map_err(super::ddl_drop::drop_comment_position)?,
            };
            let Some(o) = resolved else { return Err(PgError::internal("COMMENT ON: unexpected object kind")); };
            Ok(ext(ExtDdl::Comment { object: o, text }))
        }
    }
}

fn unpositioned(mut e: PgError) -> PgError {
    e.position = None;
    e
}

#[cfg(test)]
#[path = "ddl_ext_wave69_tests.rs"]
mod wave69_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::BoundStatement;

    fn bind_seclabel_err(sql: &str) -> PgError {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let ctx = crate::binder::BindContext {
            env: &env,
            session: crate::binder::BindSession { database: "postgres".to_string() },
            io_config: pgarbor_types::context::IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let stmt = crate::parse_one(sql).expect("parses");
        let BoundStatement::Ext(ext) = crate::bind(&stmt, &ctx).expect("binds with deferred error").statement else {
            panic!("expected Ext SecurityLabel for: {sql}");
        };
        let ExtDdl::SecurityLabel { object: ExtObjRef::Unresolved(err), .. } = *ext else {
            panic!("expected unresolved SecurityLabel error for: {sql}");
        };
        *err
    }

    #[test]
    fn security_label_rejects_pg_unsupported_kinds_with_42809() {
        for sql in [
            "SECURITY LABEL FOR dummy ON INDEX i IS 'lbl'",
            "SECURITY LABEL FOR dummy ON COLLATION c IS 'lbl'",
            "SECURITY LABEL FOR dummy ON CONVERSION c IS 'lbl'",
            "SECURITY LABEL FOR dummy ON EXTENSION e IS 'lbl'",
            "SECURITY LABEL FOR dummy ON FOREIGN DATA WRAPPER fdw IS 'lbl'",
            "SECURITY LABEL FOR dummy ON SERVER s IS 'lbl'",
            "SECURITY LABEL FOR dummy ON ACCESS METHOD am IS 'lbl'",
            "SECURITY LABEL FOR dummy ON STATISTICS st IS 'lbl'",
            "SECURITY LABEL FOR dummy ON TEXT SEARCH PARSER p IS 'lbl'",
        ] {
            let err = bind_seclabel_err(sql);
            assert_eq!(err.sqlstate, SqlState::WRONG_OBJECT_TYPE, "{sql}");
            assert_eq!(err.message, "security labels are not supported for this type of object", "{sql}");
        }
    }

    #[test]
    fn security_label_resolves_database_and_role() {
        let bind_obj = |sql: &str| {
            let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
            let ctx = crate::binder::BindContext {
                env: &env,
                session: crate::binder::BindSession { database: "postgres".to_string() },
                io_config: pgarbor_types::context::IoConfig::default(),
                statement_timestamp: 0,
                declared_params: Vec::new(),
                transform_null_equals: false,
            };
            let stmt = crate::parse_one(sql).expect("parses");
            let BoundStatement::Ext(ext) = crate::bind(&stmt, &ctx).expect("binds").statement else {
                panic!("expected Ext SecurityLabel for: {sql}");
            };
            let ExtDdl::SecurityLabel { object, .. } = *ext else {
                panic!("expected SecurityLabel for: {sql}");
            };
            object
        };

        assert!(matches!(
            bind_obj("SECURITY LABEL FOR dummy ON DATABASE postgres IS 'lbl'"),
            ExtObjRef::Address(addr) if addr.class == ObjClass::Database
        ));
        assert!(matches!(
            bind_obj("SECURITY LABEL FOR dummy ON ROLE postgres IS 'lbl'"),
            ExtObjRef::Address(addr) if addr.class == ObjClass::Role
        ));

        let err = bind_seclabel_err("SECURITY LABEL FOR dummy ON DATABASE no_such_db IS 'lbl'");
        assert_eq!(err.sqlstate, SqlState::INVALID_CATALOG_NAME);
        assert_eq!(err.message, "database \"no_such_db\" does not exist");

        let err = bind_seclabel_err("SECURITY LABEL FOR dummy ON ROLE no_such_role IS 'lbl'");
        assert_eq!(err.sqlstate, SqlState::UNDEFINED_OBJECT);
        assert_eq!(err.message, "role \"no_such_role\" does not exist");
    }

    #[test]
    fn security_label_rejects_policy_and_operator_kinds_at_parse_time() {
        for sql in [
            "SECURITY LABEL FOR dummy ON POLICY p ON t IS 'lbl'",
            "SECURITY LABEL FOR dummy ON OPERATOR CLASS oc USING btree IS 'lbl'",
            "SECURITY LABEL FOR dummy ON OPERATOR FAMILY ofam USING btree IS 'lbl'",
        ] {
            let err = crate::parse_one(sql).unwrap_err();
            assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR, "{sql}");
        }
    }

    #[test]
    fn security_label_resolves_routine_and_aggregate_refs() {
        let bind_obj = |sql: &str| {
            let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
            let ctx = crate::binder::BindContext {
                env: &env,
                session: crate::binder::BindSession { database: "postgres".to_string() },
                io_config: pgarbor_types::context::IoConfig::default(),
                statement_timestamp: 0,
                declared_params: Vec::new(),
                transform_null_equals: false,
            };
            let stmt = crate::parse_one(sql).expect("parses");
            let BoundStatement::Ext(ext) = crate::bind(&stmt, &ctx).expect("binds").statement else {
                panic!("expected Ext SecurityLabel for: {sql}");
            };
            let ExtDdl::SecurityLabel { object, .. } = *ext else {
                panic!("expected SecurityLabel for: {sql}");
            };
            object
        };

        assert!(matches!(
            bind_obj("SECURITY LABEL FOR dummy ON FUNCTION f(int, OUT text) IS 'lbl'"),
            ExtObjRef::Routine { keyword, func } if keyword == "FUNCTION" && func.name.name == "f"
        ));
        assert!(matches!(
            bind_obj("SECURITY LABEL FOR dummy ON PROCEDURE p(int) IS 'lbl'"),
            ExtObjRef::Routine { keyword, func } if keyword == "PROCEDURE" && func.name.name == "p"
        ));
        assert!(matches!(
            bind_obj("SECURITY LABEL FOR dummy ON ROUTINE r(text) IS 'lbl'"),
            ExtObjRef::Routine { keyword, func } if keyword == "ROUTINE" && func.name.name == "r"
        ));
        assert!(matches!(
            bind_obj("SECURITY LABEL FOR dummy ON AGGREGATE a(int) IS 'lbl'"),
            ExtObjRef::Aggregate(agg) if agg.name.name == "a"
        ));
        // Type lookup is deferred to the catalog so the provider check still precedes lookup.
        assert!(matches!(
            bind_obj("SECURITY LABEL FOR dummy ON FUNCTION f(no_such_type) IS 'lbl'"),
            ExtObjRef::Routine { keyword, func }
                if keyword == "FUNCTION"
                    && func.name.name == "f"
                    && func.args.as_ref().is_some_and(|a| a.len() == 1)
        ));
    }

    #[test]
    fn security_label_resolves_language_pub_sub_event_trigger() {
        let bind_obj = |sql: &str| {
            let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
            let ctx = crate::binder::BindContext {
                env: &env,
                session: crate::binder::BindSession { database: "postgres".to_string() },
                io_config: pgarbor_types::context::IoConfig::default(),
                statement_timestamp: 0,
                declared_params: Vec::new(),
                transform_null_equals: false,
            };
            let stmt = crate::parse_one(sql).expect("parses");
            let BoundStatement::Ext(ext) = crate::bind(&stmt, &ctx).expect("binds").statement else {
                panic!("expected Ext SecurityLabel for: {sql}");
            };
            let ExtDdl::SecurityLabel { object, .. } = *ext else {
                panic!("expected SecurityLabel for: {sql}");
            };
            object
        };

        assert!(matches!(
            bind_obj("SECURITY LABEL FOR dummy ON LANGUAGE plpgsql IS 'x'"),
            ExtObjRef::Address(addr) if addr.class == ObjClass::Language
        ));
        assert!(matches!(
            bind_obj("SECURITY LABEL FOR dummy ON PROCEDURAL LANGUAGE plpgsql IS 'x'"),
            ExtObjRef::Address(addr) if addr.class == ObjClass::Language
        ));
        assert!(matches!(
            bind_obj("SECURITY LABEL FOR dummy ON PUBLICATION pub1 IS 'x'"),
            ExtObjRef::Publication(name) if name == "pub1"
        ));
        assert!(matches!(
            bind_obj("SECURITY LABEL FOR dummy ON SUBSCRIPTION sub1 IS 'x'"),
            ExtObjRef::Subscription(name) if name == "sub1"
        ));
        assert!(matches!(
            bind_obj("SECURITY LABEL FOR dummy ON EVENT TRIGGER et1 IS 'x'"),
            ExtObjRef::EventTrigger(name) if name == "et1"
        ));
        let err = bind_seclabel_err("SECURITY LABEL FOR dummy ON LANGUAGE no_such_lang IS 'x'");
        assert_eq!(err.sqlstate, SqlState::UNDEFINED_OBJECT);
        assert_eq!(err.message, "language \"no_such_lang\" does not exist");
    }

    #[test]
    fn security_label_binds_large_object_and_defers_bad_oid() {
        assert_eq!(bind_seclabel_err("SECURITY LABEL FOR dummy ON LARGE OBJECT 9999999999999 IS 'x'").sqlstate, SqlState::NUMERIC_VALUE_OUT_OF_RANGE);
        assert_eq!(bind_seclabel_err("SECURITY LABEL FOR dummy ON LARGE OBJECT 1.5 IS 'x'").sqlstate, SqlState::INVALID_TEXT_REPRESENTATION);
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let ctx = crate::binder::BindContext { env: &env, session: crate::binder::BindSession { database: "postgres".into() }, io_config: Default::default(), statement_timestamp: 0, declared_params: vec![], transform_null_equals: false };
        assert!(matches!(crate::bind(&crate::parse_one("SECURITY LABEL FOR dummy ON LARGE OBJECT 1234 IS 'lbl'").expect("parses"), &ctx).expect("binds").statement, BoundStatement::Ext(ext) if matches!(*ext, ExtDdl::SecurityLabel { object: ExtObjRef::LargeObject(1234), .. })));
    }
}
