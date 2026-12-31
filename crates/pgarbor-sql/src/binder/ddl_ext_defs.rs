//! Binding of extensibility definitions: foreign objects, operator classes/families, statistics,
//! text search, types, operators, aggregates, and casts.
use pgarbor_catalog::ddl::drop_stmt::{DropKind, DropTarget};
use pgarbor_catalog::ddl::ext_aggregate::lookup_aggregate;
use pgarbor_catalog::ddl::ext_spec::*;
use pgarbor_catalog::ddl::foreign::{ForeignDdl, ForeignKind, MappingUser};
use pgarbor_catalog::ddl::statistics::wrong_relation_kind;
use pgarbor_catalog::model::RelKind;
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::names::TypeName;
use sqlparser::ast::{Expr, Ident, ObjectName};

use crate::binder::context::{Binder, ExprCtx};
use super::{
    agg_args, agg_ref, alter_ext, def_items, ext, func_ref, oper_arg, oper_qname, oper_ref, option_changes, qname,
    role, tn, type_as_qname,
};
use crate::binder::stored;
use crate::ext_stmt::*;
use crate::ir::{AlterAction, BoundDrop, BoundStatement, ExprKind};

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

pub(super) fn foreign(b: &mut Binder, stmt: &ForeignStmt) -> Result<ForeignDdl> {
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

/// CREATE STATISTICS (PG `ProcessUtilitySlow` and `transformStatsStmt`): exactly one plain relation, whose
/// columns the expressions may read. Everything else is checked by the catalog.
pub(super) fn create_statistics(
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
    if collatable && crate::binder::order::table_expr_collation(b, &bound, &collation_of)?.is_none() {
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
    let (ast, markers) = crate::parser::parse_expr_with_markers(&stored.sql)?;
    b.with_extra_markers(markers, |b| b.in_stored_text(|b| statistics_expression(b, relation, &ast))).map_err(|mut e| {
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

pub(super) fn bind_ts_stmt(b: &mut Binder, stmt: &ExtStmt) -> Result<BoundStatement> {
    match stmt {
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
        _ => Err(PgError::internal("bind_ts_stmt: unexpected statement variant")),
    }
}

pub(super) fn bind_type_op_agg_stmt(b: &mut Binder, stmt: &ExtStmt) -> Result<BoundStatement> {
    match stmt {
        ExtStmt::CreateType { name, body } => {
            let definition = match body {
                CreateTypeBody::Listed(rep) => return crate::binder::ddl_objects::bind_create_type(b, name, Some(rep)),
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
        ExtStmt::AlterTypeAttributes { name, actions } => {
            crate::binder::ddl_alter::bind_alter_type_attributes(b, name, actions)
        }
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
                targets.push(DropTarget {
                    schema: r.name.schema,
                    name: r.name.name,
                    special_role: false,
                    args: Some(types),
                    all_args_lookup: false,
                    arg_spellings: Some(spellings),
                });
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
                cascade: *cascade,
                concurrently: false,
            })))
        }
        _ => Err(PgError::internal("bind_type_op_agg_stmt: unexpected statement variant")),
    }
}

pub(super) fn bind_opclass_cast_stmt(b: &mut Binder, stmt: &ExtStmt) -> Result<BoundStatement> {
    match stmt {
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
        ExtStmt::DropCast { if_exists, source, target, cascade } => {
            let source = tn(b, source)?;
            let target = tn(b, target)?;
            Ok(ext(ExtDdl::DropCast { if_exists: *if_exists, source, target, cascade: *cascade }))
        }
        _ => Err(PgError::internal("bind_opclass_cast_stmt: unexpected statement variant")),
    }
}
