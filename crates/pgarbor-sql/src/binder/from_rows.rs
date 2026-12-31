//! `ROWS FROM (...)` and multi-array `unnest(...)` FROM-clause items (SQL-17).
use pgarbor_common::{PgError, Result};
use pgarbor_types::{oids, TypeEnv, TypeId};
use sqlparser::ast::{
    DataType, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArgumentList, FunctionArguments, Ident,
    ObjectName, ObjectNamePart, TableAlias,
};

use super::from_func::{
    describe_json_record, function_out_columns, only_record_error, required_record_error, single_out_name,
    unwanted_defs_error,
};
use super::{apply_column_aliases, check_database, composite_columns, register_entry};
use crate::binder::context::{Binder, ExprCtx};
use crate::binder::{expr_func, types};
use crate::diag;
use crate::ir::{AccessNeeded, BoundExpr, ExprKind, FromItem, RangeColumn, RangeEntry, RangeFunction, RangeKind};
use crate::table_layout::SyntaxMarker;

/// Is `name` a single-identifier placeholder carrying `marker` in `b.table_layout`?
pub(super) fn is_syntax_marker(b: &Binder, name: &ObjectName, marker: &SyntaxMarker) -> bool {
    name.0.len() == 1 && name.0[0].as_ident().is_some_and(|i| b.syntax_marker(i.span) == Some(marker))
}

/// `unnest(a, b, ..)` with several arguments in FROM is `ROWS FROM (unnest(a), unnest(b), ..)`: the
/// one-array `unnest` candidates do not take several arrays, so the call is split into one member per array.
/// None for any other call (including a single argument, which binds as an ordinary call).
pub(super) fn multi_array_unnest_members(name: &ObjectName, args: &[FunctionArg]) -> Option<Vec<FunctionArg>> {
    let parts = &name.0;
    let last = parts.last()?.as_ident()?;
    let matches = |id: &Ident, name: &str| {
        if id.quote_style.is_some() { id.value == name } else { id.value.eq_ignore_ascii_case(name) }
    };
    if args.len() < 2 || !matches(last, "unnest") || parts.len() != 1 {
        return None;
    }
    let mut members = Vec::with_capacity(args.len());
    for arg in args {
        let FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) = arg else { return None };
        let func = Function {
            name: builtin_unnest_name(),
            uses_odbc_syntax: false,
            parameters: FunctionArguments::None,
            args: FunctionArguments::List(FunctionArgumentList {
                duplicate_treatment: None,
                args: vec![FunctionArg::Unnamed(FunctionArgExpr::Expr(e.clone()))],
                clauses: Vec::new(),
            }),
            within_group: Vec::new(),
            filter: None,
            null_treatment: None,
            over: None,
        };
        members.push(FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Function(func))));
    }
    Some(members)
}

pub(super) fn builtin_unnest_name() -> ObjectName {
    ObjectName(vec![ObjectNamePart::Identifier(Ident::new("pg_catalog")), ObjectNamePart::Identifier(Ident::new("unnest"))])
}

/// One member of `ROWS FROM (..)`: the call and its optional column definition list
/// (`SyntaxMarker::RowsFromColdef`).
fn rows_from_member(b: &Binder, arg: FunctionArg) -> Result<(Function, Vec<(Ident, DataType)>)> {
    let bad = || diag::syntax_error_near("(", None);
    let expr = match arg {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => e,
        _ => return Err(bad()),
    };
    let f = match expr {
        Expr::Function(f) => f,
        _ => return Err(bad()),
    };
    if !is_syntax_marker(b, &f.name, &SyntaxMarker::RowsFromColdef) {
        return Ok((f, Vec::new()));
    }
    let list = match f.args {
        FunctionArguments::List(l) => l,
        _ => return Err(bad()),
    };
    let mut it = list.args.into_iter();
    let inner = match it.next() {
        Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Function(inner)))) => inner,
        _ => return Err(bad()),
    };
    let mut defs = Vec::new();
    for a in it {
        match a {
            FunctionArg::Named { name, arg: FunctionArgExpr::Expr(Expr::Cast { data_type, .. }), .. }
            | FunctionArg::ExprNamed {
                name: Expr::Identifier(name), arg: FunctionArgExpr::Expr(Expr::Cast { data_type, .. }), ..
            } => {
                defs.push((name, data_type));
            }
            _ => return Err(bad()),
        }
    }
    Ok((inner, defs))
}

/// `ROWS FROM (f(..), g(..) AS (a int, ..)) [WITH ORDINALITY] [AS t(cols)]`: one function scan with several
/// functions that run in parallel, the shorter ones padded with NULL (PG `addRangeTableEntryForFunction`).
/// Each member contributes its columns in order, then the optional `ordinality` column. Without an alias the
/// range entry is named after the first function; a lone member with an alias names its scalar column
/// after the alias (`chooseScalarFunctionAlias`).
pub(super) fn bind_rows_from(
    b: &mut Binder,
    args: Vec<FunctionArg>,
    with_ordinality: bool,
    alias: Option<&TableAlias>,
) -> Result<FromItem> {
    // ROWS FROM members carry no name position here; the errors are raised without one.
    let pos: Option<u32> = None;
    if alias.is_some_and(|a| a.columns.iter().any(|c| c.data_type.is_some())) {
        return Err(only_record_error(pos));
    }
    let table_alias: Option<String> = alias.map(|a| b.ident(&a.name));
    let mut first_name: Option<String> = None;
    let mut parts: Vec<(BoundExpr, Vec<RangeColumn>)> = Vec::with_capacity(args.len());
    let mut members = Vec::with_capacity(args.len());
    for arg in args {
        let (func, defs) = rows_from_member(b, arg)?;
        let split = match (&func.args, defs.is_empty()) {
            (FunctionArguments::List(list), true) => multi_array_unnest_members(&func.name, &list.args),
            _ => None,
        };
        match split {
            Some(split) => {
                for arg in split {
                    members.push(rows_from_member(b, arg)?);
                }
            }
            None => members.push((func, defs)),
        }
    }
    let nfuncs = members.len();
    for (func, defs) in members {
        let wrapped = match &func.args {
            FunctionArguments::List(list) if is_syntax_marker(b, &func.name, &SyntaxMarker::FromExpr) => {
                match list.args.as_slice() {
                    [FunctionArg::Unnamed(FunctionArgExpr::Expr(e))] => Some(e),
                    _ => None,
                }
            }
            _ => None,
        };
        let (name, mut call) = match wrapped {
            // `CAST`, `TRIM`, .. as a member: named as for a lone item of that form.
            Some(e) => {
                let name = crate::binder::target::figure_colname(b, e)?;
                (name, crate::binder::expr::bind_expr(b, e, ExprCtx::function_in_from())?)
            }
            None => {
                let qn = b.qual(&func.name)?;
                check_database(b, &qn)?;
                (qn.name, expr_func::bind_function_call(b, &func, ExprCtx::function_in_from())?)
            }
        };
        if first_name.is_none() {
            first_name = Some(name.clone());
        }
        let func_oid = match &call.kind {
            ExprKind::FuncCall(fc) => Some(fc.func),
            _ => None,
        };
        let ret = call.ty;
        let outs = function_out_columns(b, func_oid, &call);
        let is_record = ret.oid == oids::RECORD;
        let rowtype = pgarbor_types::registry::base_type(b.env, ret.oid);
    let composite = !is_record && b.env.type_info(rowtype).is_some_and(|t| t.is_composite());
        let defs_pos = defs.first().and_then(|(name, _)| b.pos_span(name.span));
        let columns: Vec<RangeColumn> = if !outs.is_empty() {
            if !defs.is_empty() {
                return Err(unwanted_defs_error(is_record, composite, defs_pos));
            }
            outs.iter()
                .map(|(n, t)| RangeColumn { name: n.clone(), ty: TypeId::of(*t), dropped: false, mark: Default::default() })
                .collect()
        } else if is_record {
            if defs.is_empty() {
                return Err(required_record_error(pos));
            }
            let mut cols = Vec::with_capacity(defs.len());
            for (name, dt) in &defs {
                let col_name = b.ident(name);
                let ty = types::resolve_data_type(b, dt, None)?.id;
                cols.push(RangeColumn { name: col_name, ty, dropped: false, mark: Default::default() });
            }
            describe_json_record(b, &name, &mut call, &cols)?;
            cols
        } else if composite {
            if !defs.is_empty() {
                return Err(unwanted_defs_error(is_record, composite, defs_pos));
            }
            let fields = b
                .env
                .composite_fields(rowtype)
                .ok_or_else(|| PgError::internal(format!("no attributes known for composite type {rowtype}")))?;
            composite_columns(b, rowtype, &fields)
        } else {
            if !defs.is_empty() {
                return Err(unwanted_defs_error(is_record, composite, defs_pos));
            }
            let col_name = single_out_name(b, func_oid).unwrap_or_else(|| match (&table_alias, nfuncs) {
                (Some(a), 1) => a.clone(),
                _ => name.clone(),
            });
            vec![RangeColumn { name: col_name, ty: ret, dropped: false, mark: Default::default() }]
        };
        parts.push((call, columns));
    }
    let counts: Vec<usize> = parts.iter().map(|(_, cols)| cols.len()).collect();
    let mut columns: Vec<RangeColumn> = parts.iter().flat_map(|(_, cols)| cols.iter().cloned()).collect();
    if with_ordinality {
        columns.push(RangeColumn { name: "ordinality".to_string(), ty: TypeId::of(oids::INT8), dropped: false, mark: Default::default() });
    }
    let mut entry = RangeEntry {
        kind: RangeKind::Function { funcs: Vec::new(), with_ordinality },
        alias: table_alias.or(first_name).unwrap_or_else(|| "rows".to_string()),
        columns,
        lateral: true,
        visible: true,
        written_alias: false,
        access: AccessNeeded::default(),
    };
    // Each function keeps the names its own columns have (a column definition list or the function's
    // output): a column alias list of the whole ROWS FROM renames the entry's columns only.
    let mut funcs: Vec<RangeFunction> = Vec::with_capacity(parts.len());
    let mut at = 0usize;
    for ((expr, _), n) in parts.into_iter().zip(counts) {
        funcs.push(RangeFunction { expr, columns: entry.columns[at..at + n].to_vec() });
        at += n;
    }
    if let Some(a) = alias {
        apply_column_aliases(b, &mut entry, a)?;
    }
    entry.kind = RangeKind::Function { funcs, with_ordinality };
    register_entry(b, entry)
}
