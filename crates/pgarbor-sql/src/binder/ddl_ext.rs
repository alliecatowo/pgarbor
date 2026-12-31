//! Binding of the extensibility statements (amendment pgarbor-sql-05): identifiers are folded,
//! written types become `TypeName`s and roles OIDs; object lookups happen in the catalog
//! (`CatalogTxn::run_ext`) except where an existing bound statement is reused (ALTER AGGREGATE ->
//! `AlterAction` on the function, DROP AGGREGATE -> `BoundDrop` of kind `Aggregate`).
use pgarbor_catalog::ddl::ext_spec::*;
use pgarbor_catalog::ddl::foreign::OptionChange;
#[cfg(test)]
use pgarbor_catalog::model::ObjClass;
use pgarbor_common::{Oid, PgError, Result};
#[cfg(test)]
use pgarbor_common::SqlState;
use pgarbor_types::names::TypeName;
use sqlparser::ast::{ArgMode, DataType, Ident, ObjectName, ObjectNamePart, OperateFunctionArg};

use super::context::Binder;
use super::types::data_type_to_type_name;
use crate::ext_stmt::*;
use crate::ir::BoundStatement;

#[path = "ddl_ext_defs.rs"]
mod defs;
#[path = "ddl_ext_objects.rs"]
mod objects;

pub use defs::rebind_statistics_expression;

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
                    ObjectNamePart::Function(_) => None,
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
    options
        .iter()
        .map(|o| OptionChange { action: o.action, name: b.ident(&o.name), value: o.value.clone() })
        .collect()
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

fn unpositioned(mut e: PgError) -> PgError {
    e.position = None;
    e
}

fn bind_misc_ext(b: &mut Binder, stmt: &ExtStmt) -> Result<BoundStatement> {
    match stmt {
        ExtStmt::CreateEventTrigger { name, event, filters, function } => {
            let filters = filters.iter().map(|(v, vals)| (b.ident(v), vals.clone())).collect();
            Ok(ext(ExtDdl::CreateEventTrigger {
                name: b.ident(name),
                event: b.ident(event),
                filters,
                function: qname(b, function)?,
            }))
        }
        ExtStmt::AlterEventTrigger { name, enabled, action } => {
            let action = match action {
                Some(a) => Some(alter_ext(b, a)?),
                None => None,
            };
            Ok(ext(ExtDdl::AlterEventTrigger { name: b.ident(name), enabled: *enabled, action }))
        }
        ExtStmt::DropEventTrigger { if_exists, names, cascade } => {
            let names = names.iter().map(|n| b.ident(n)).collect();
            Ok(ext(ExtDdl::DropEventTriggers { if_exists: *if_exists, names, cascade: *cascade }))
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
        _ => Err(PgError::internal("bind_misc_ext: unexpected statement variant")),
    }
}

/// `ExtraStatement::Ext`.
pub fn bind_ext(b: &mut Binder, stmt: &ExtStmt) -> Result<BoundStatement> {
    match stmt {
        ExtStmt::CreateStatistics { if_not_exists, name, kinds, keys, from } => {
            defs::create_statistics(b, *if_not_exists, name.as_ref(), kinds, keys, from)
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
        ExtStmt::Foreign(stmt) => Ok(ext(ExtDdl::Foreign(defs::foreign(b, stmt)?))),
        ExtStmt::CreateTsConfig { .. }
        | ExtStmt::AlterTsConfig { .. }
        | ExtStmt::MapTsConfig { .. }
        | ExtStmt::DropTsConfig { .. }
        | ExtStmt::CreateTsDictionary { .. }
        | ExtStmt::AlterTsDictionaryOptions { .. }
        | ExtStmt::AlterTsDictionary { .. }
        | ExtStmt::DropTsDictionaries { .. }
        | ExtStmt::CreateTsSupport { .. }
        | ExtStmt::AlterTsSupport { .. }
        | ExtStmt::DropTsParsers { .. } => defs::bind_ts_stmt(b, stmt),
        ExtStmt::CreateType { .. }
        | ExtStmt::AlterTypeSet { .. }
        | ExtStmt::AlterTypeAttributes { .. }
        | ExtStmt::CreateOperator { .. }
        | ExtStmt::AlterOperator { .. }
        | ExtStmt::DropOperator { .. }
        | ExtStmt::CreateAggregate { .. }
        | ExtStmt::AlterAggregate { .. }
        | ExtStmt::DropAggregate { .. } => defs::bind_type_op_agg_stmt(b, stmt),
        ExtStmt::CreateOpFamily { .. }
        | ExtStmt::AlterOpFamilyAdd { .. }
        | ExtStmt::AlterOpFamilyDrop { .. }
        | ExtStmt::AlterOpFamily { .. }
        | ExtStmt::DropOpFamily { .. }
        | ExtStmt::CreateOpClass { .. }
        | ExtStmt::AlterOpClass { .. }
        | ExtStmt::DropOpClass { .. }
        | ExtStmt::CreateCast { .. }
        | ExtStmt::DropCast { .. } => defs::bind_opclass_cast_stmt(b, stmt),
        ExtStmt::CreatePublication { .. }
        | ExtStmt::AlterPublicationOptions { .. }
        | ExtStmt::AlterPublication { .. }
        | ExtStmt::AlterPublicationMembers { .. }
        | ExtStmt::CreateSubscription { .. }
        | ExtStmt::AlterSubscription { .. }
        | ExtStmt::DropSubscription { .. }
        | ExtStmt::DropPublication { .. } => objects::bind_replication_stmt(b, stmt),
        ExtStmt::CreateExtension { .. }
        | ExtStmt::AlterExtensionUpdate { .. }
        | ExtStmt::AlterExtensionSchema { .. }
        | ExtStmt::AlterExtensionMember { .. }
        | ExtStmt::DependsOnExtension { .. }
        | ExtStmt::DropExtension { .. } => objects::bind_extension_stmt(b, stmt),
        ExtStmt::CreateEventTrigger { .. }
        | ExtStmt::AlterEventTrigger { .. }
        | ExtStmt::DropEventTrigger { .. }
        | ExtStmt::CreateConversion { .. }
        | ExtStmt::AlterConversion { .. }
        | ExtStmt::DropConversion { .. }
        | ExtStmt::DropAccessMethod { .. }
        | ExtStmt::CreateAccessMethod { .. }
        | ExtStmt::CreateCollation { .. }
        | ExtStmt::AlterCollation { .. }
        | ExtStmt::DropCollation { .. }
        | ExtStmt::CreateLanguage { .. }
        | ExtStmt::AlterLanguage { .. }
        | ExtStmt::DropLanguage { .. }
        | ExtStmt::CreateTransform { .. }
        | ExtStmt::DropTransform { .. } => bind_misc_ext(b, stmt),
        ExtStmt::SecurityLabel { provider, object, label } => {
            objects::bind_security_label(b, provider.as_ref(), object, label)
        }
        ExtStmt::Comment { object, text } => objects::bind_comment(b, object, text.as_deref()),
    }
}

#[cfg(test)]
#[path = "ddl_ext_wave69_tests.rs"]
mod wave69_tests;

#[cfg(test)]
#[path = "ddl_ext_tests.rs"]
mod tests;
