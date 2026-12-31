//! Table-function FROM items: `f(...)`, `JSON_TABLE`, `XMLTABLE`, multi-`unnest`, OUT columns (SQL-17).
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::builtin_proc;
use pgarbor_types::{oids, TypeEnv, TypeId};
use sqlparser::ast::{
    Function, FunctionArg, FunctionArgExpr, FunctionArgumentList, FunctionArguments, ObjectName, TableAlias,
};

use super::from_rows::{bind_rows_from, builtin_unnest_name, is_syntax_marker, multi_array_unnest_members};
use crate::table_layout::SyntaxMarker;
use super::{apply_column_aliases, check_database, composite_columns, register_entry};
use crate::binder::context::{Binder, ExprCtx};
use crate::binder::{expr_func, types};
use crate::diag;
use crate::ir::{AccessNeeded, BoundExpr, ExprKind, FromItem, RangeColumn, RangeEntry, RangeFunction, RangeKind};

/// A table function in FROM (`f(args)`, `UNNEST(..)`, `t(args)` with a table-function argument
/// list). Function calls here are implicitly LATERAL. Column naming follows PG
/// `addRangeTableEntryForFunction` / `chooseScalarFunctionAlias`.
/// A function call in FROM: `ROWS FROM (..)`, multi-array `unnest`, or a single function.
pub(super) fn bind_table_function(
    b: &mut Binder,
    name: &ObjectName,
    args: &[FunctionArg],
    with_ordinality: bool,
    alias: Option<&TableAlias>,
) -> Result<FromItem> {
    if is_syntax_marker(b, name, &SyntaxMarker::RowsFrom) {
        return bind_rows_from(b, args.to_vec(), with_ordinality, alias);
    }
    if let Some(members) = multi_array_unnest_members(name, args) {
        return bind_rows_from(b, members, with_ordinality, alias);
    }
    bind_function_factor(b, name, args.to_vec(), with_ordinality, alias)
}

pub(super) fn bind_function_factor(
    b: &mut Binder,
    name: &ObjectName,
    args: Vec<FunctionArg>,
    with_ordinality: bool,
    alias: Option<&TableAlias>,
) -> Result<FromItem> {
    // PG `parser_errposition` at the function name of the FROM item.
    let pos = b.pos(name);
    if is_syntax_marker(b, name, &SyntaxMarker::SqlJson) {
        return bind_json_table(b, &args, with_ordinality, alias);
    }
    if is_syntax_marker(b, name, &SyntaxMarker::Xml) && crate::binder::expr_xml::is_table(&args) {
        return bind_xml_table(b, name, args, with_ordinality, alias);
    }
    let table_alias: Option<String> = alias.map(|a| b.ident(&a.name));
    let wrapped = match args.as_slice() {
        [FunctionArg::Unnamed(FunctionArgExpr::Expr(e))] if is_syntax_marker(b, name, &SyntaxMarker::FromExpr) => {
            Some(e.clone())
        }
        _ => None,
    };
    let (item_name, call) = match wrapped {
        // An expression written like a call (`CAST`, `SUBSTRING`, ..) is named as its output column would be.
        Some(e) => {
            let item_name = crate::binder::target::figure_colname(b, &e)?;
            let call = crate::binder::expr::bind_expr(b, &e, ExprCtx::function_in_from())?;
            return wrap_expr_factor(b, item_name, call, with_ordinality, alias);
        }
        None => {
            let qn = b.qual(name)?;
            check_database(b, &qn)?;
            if args.len() > 1 && qn.name == "unnest" && qn.schema.is_none() {
                return bind_multi_unnest(b, args, with_ordinality, table_alias, alias);
            }
            let func = Function {
                name: name.clone(),
                uses_odbc_syntax: false,
                parameters: FunctionArguments::None,
                args: FunctionArguments::List(FunctionArgumentList { duplicate_treatment: None, args, clauses: Vec::new() }),
                within_group: Vec::new(),
                filter: None,
                null_treatment: None,
                over: None,
            };
            let call = expr_func::bind_function_call(b, &func, ExprCtx::function_in_from())?;
            (qn.name, call)
        }
    };
    finish_function_factor(b, item_name, call, pos, with_ordinality, alias, table_alias)
}

/// Wrap a bound expression (e.g. a bare SQL value function) as a FROM item.
pub(super) fn wrap_expr_factor(
    b: &mut Binder,
    item_name: String,
    call: BoundExpr,
    with_ordinality: bool,
    alias: Option<&TableAlias>,
) -> Result<FromItem> {
    finish_function_factor(b, item_name, call, None, with_ordinality, alias, None)
}

fn finish_function_factor(
    b: &mut Binder,
    item_name: String,
    mut call: BoundExpr,
    pos: Option<u32>,
    with_ordinality: bool,
    alias: Option<&TableAlias>,
    table_alias: Option<String>,
) -> Result<FromItem> {
    let table_alias = table_alias.or_else(|| alias.map(|a| b.ident(&a.name)));
    let branch_columns = branch_table_columns(b, &mut call)?;
    let func_oid = match &call.kind {
        ExprKind::FuncCall(fc) => Some(fc.func),
        _ => None,
    };
    let ret = call.ty;

    let any_typed = alias.is_some_and(|a| a.columns.iter().any(|c| c.data_type.is_some()));
    let all_typed = alias.is_some_and(|a| !a.columns.is_empty() && a.columns.iter().all(|c| c.data_type.is_some()));
    let outs = function_out_columns(b, func_oid, &call);
    let is_record = ret.oid == oids::RECORD;
    let rowtype = pgarbor_types::registry::base_type(b.env, ret.oid);
    let composite = !is_record && b.env.type_info(rowtype).is_some_and(|t| t.is_composite());
    // PG `get_expr_result_type`: a pseudo-type result (not void, cstring, record or composite) gives the
    // call no row description, so the function cannot be called in FROM (PG `get_type_func_class` treats
    // void and cstring as scalars). Pseudo-typed arrays such as `_record` are ordinary arrays.
    let pseudo_result = !is_record && !composite && outs.is_empty() && ret.oid != oids::VOID && ret.oid != oids::CSTRING
        && b.env.type_info(ret.oid).is_some_and(|t| t.typtype == b'p' && t.elem == 0);
    // Errors about a column definition list that must not be there point at its first column.
    let defs_pos = alias.and_then(|a| a.columns.first()).and_then(|c| b.pos_span(c.name.span));
    if pseudo_result {
        // PG checks the column definition list first: for any result that is not a record or a composite
        // type, a list is refused as only allowed for "record" (parse_relation.c, the coldeflist switch).
        if any_typed {
            return Err(only_record_error(defs_pos));
        }
        let fname = func_oid
            .and_then(|f| match b.env.snapshot().function(f) {
                Some(func) => Some(func.name.clone()),
                None => pgarbor_types::catalog_data::builtin_proc(f).map(|p| p.name.to_string()),
            })
            .unwrap_or_default();
        let mut e = PgError::new(
            SqlState::DATATYPE_MISMATCH,
            format!("function \"{fname}\" in FROM has unsupported return type {}", pgarbor_types::names::display_name(b.env, ret.oid)),
        );
        e.position = pos;
        return Err(e);
    }

    let mut names_from_defs = false;
    let mut fn_columns: Vec<RangeColumn> = if let Some(columns) = branch_columns {
        if any_typed {
            return Err(PgError::unimplemented("feat-sql", "a column definition list for pgarbor_table_at"));
        }
        columns
    } else if !outs.is_empty() {
        if any_typed {
            return Err(unwanted_defs_error(is_record, composite, defs_pos));
        }
        outs.iter()
            .map(|(n, t)| RangeColumn { name: n.clone(), ty: TypeId::of(*t), dropped: false, mark: Default::default() })
            .collect()
    } else if is_record {
        let defs = match alias {
            Some(a) if all_typed => &a.columns,
            _ => return Err(required_record_error(pos)),
        };
        names_from_defs = true;
        let mut cols = Vec::with_capacity(defs.len());
        for d in defs {
            let dt = match &d.data_type {
                Some(dt) => dt,
                None => return Err(required_record_error(pos)),
            };
            let col_name = b.ident(&d.name);
            let ty = types::resolve_data_type(b, dt, types::custom_type_pos(b, dt))?.id;
            // PG `addRangeTableEntryForFunction` -> `CheckAttributeNamesTypes(CHKATYPE_ANYRECORD)`: a column
            // of a pseudo-type is refused (no position), except `record` and `record[]`, whose values
            // carry their own structure at run time.
            let anon_record = matches!(ty.oid, pgarbor_types::oids::RECORD | pgarbor_types::oids::RECORD_ARRAY);
            if !anon_record && pgarbor_types::registry::type_info(b.env, ty.oid)?.is_pseudo() {
                let shown = b.type_name(ty);
                return Err(pgarbor_catalog::errors::column_has_pseudo_type(&col_name, &shown));
            }
            cols.push(RangeColumn { name: col_name, ty, dropped: false, mark: Default::default() });
        }
        describe_json_record(b, &item_name, &mut call, &cols)?;
        cols
    } else if composite {
        if any_typed {
            return Err(unwanted_defs_error(is_record, composite, defs_pos));
        }
        let fields = b
            .env
            .composite_fields(rowtype)
            .ok_or_else(|| PgError::internal(format!("no attributes known for composite type {rowtype}")))?;
        composite_columns(b, rowtype, &fields)
    } else {
        if any_typed {
            return Err(unwanted_defs_error(is_record, composite, defs_pos));
        }
        // Single scalar result: named after the only OUT parameter, else the table alias, else the
        // function name (PG `chooseScalarFunctionAlias`).
        let col_name = single_out_name(b, func_oid)
            .or_else(|| table_alias.clone())
            .unwrap_or_else(|| item_name.clone());
        vec![RangeColumn { name: col_name, ty: ret, dropped: false, mark: Default::default() }]
    };

    let fn_count = fn_columns.len();
    if with_ordinality {
        fn_columns.push(RangeColumn { name: "ordinality".to_string(), ty: TypeId::of(oids::INT8), dropped: false, mark: Default::default() });
    }
    let mut entry = RangeEntry {
        kind: RangeKind::Function { funcs: Vec::new(), with_ordinality },
        alias: table_alias.unwrap_or_else(|| item_name.clone()),
        columns: fn_columns,
        lateral: true,
        visible: true,
        written_alias: false,
        access: AccessNeeded::default(),
    };
    if let Some(a) = alias
        && !names_from_defs {
            apply_column_aliases(b, &mut entry, a)?;
        }
    let fn_part: Vec<RangeColumn> = entry.columns[..fn_count].to_vec();
    entry.kind = RangeKind::Function {
        funcs: vec![RangeFunction { expr: call, columns: fn_part }],
        with_ordinality,
    };
    register_entry(b, entry)
}

/// `FROM JSON_TABLE(..)`: a function item whose columns the table itself declares.
fn bind_json_table(b: &mut Binder, args: &[FunctionArg], with_ordinality: bool, alias: Option<&TableAlias>) -> Result<FromItem> {
    let (call, columns) = crate::binder::expr_sqljson::bind_table(b, args)?;
    register_table(b, "json_table", call, columns, with_ordinality, alias)
}

fn bind_xml_table(
    b: &mut Binder,
    name: &ObjectName,
    args: Vec<FunctionArg>,
    with_ordinality: bool,
    alias: Option<&TableAlias>,
) -> Result<FromItem> {
    let func = Function {
        name: name.clone(),
        uses_odbc_syntax: false,
        parameters: FunctionArguments::None,
        args: FunctionArguments::List(FunctionArgumentList { duplicate_treatment: None, args, clauses: Vec::new() }),
        within_group: Vec::new(),
        filter: None,
        null_treatment: None,
        over: None,
    };
    let (call, columns) = crate::binder::expr_xml::bind_table(b, &func)?;
    register_table(b, "xmltable", call, columns, with_ordinality, alias)
}

/// The range entry of a table function written as syntax (`JSON_TABLE`, `XMLTABLE`).
fn register_table(
    b: &mut Binder,
    default_name: &str,
    call: BoundExpr,
    mut columns: Vec<RangeColumn>,
    with_ordinality: bool,
    alias: Option<&TableAlias>,
) -> Result<FromItem> {
    let count = columns.len();
    if with_ordinality {
        columns.push(RangeColumn { name: "ordinality".to_string(), ty: TypeId::of(oids::INT8), dropped: false, mark: Default::default() });
    }
    let mut entry = RangeEntry {
        kind: RangeKind::Function { funcs: Vec::new(), with_ordinality },
        alias: alias.map_or_else(|| default_name.to_string(), |a| b.ident(&a.name)),
        columns,
        lateral: true,
        visible: true,
        written_alias: alias.is_some(),
        access: AccessNeeded::default(),
    };
    if let Some(a) = alias {
        // PG names the table function, not the alias, when the list is too long (`parse_relation.c`).
        let available = entry.columns.iter().filter(|c| !c.dropped).count();
        if a.columns.len() > available {
            return Err(diag::table_function_column_aliases(&default_name.to_ascii_uppercase(), available, a.columns.len()));
        }
        apply_column_aliases(b, &mut entry, a)?;
    }
    let own = entry.columns[..count].to_vec();
    entry.kind = RangeKind::Function { funcs: vec![RangeFunction { expr: call, columns: own }], with_ordinality };
    register_entry(b, entry)
}

/// `unnest(a, b, ...)` in FROM (PG: the arrays expand side by side, as with `ROWS FROM`): one unnest call
/// per argument. The function scan zips them and pads the shorter ones with NULL.
fn bind_multi_unnest(
    b: &mut Binder,
    args: Vec<FunctionArg>,
    with_ordinality: bool,
    table_alias: Option<String>,
    alias: Option<&TableAlias>,
) -> Result<FromItem> {
    let mut calls: Vec<BoundExpr> = Vec::with_capacity(args.len());
    for arg in args {
        let func = Function {
            name: builtin_unnest_name(),
            uses_odbc_syntax: false,
            parameters: FunctionArguments::None,
            args: FunctionArguments::List(FunctionArgumentList {
                duplicate_treatment: None,
                args: vec![arg],
                clauses: Vec::new(),
            }),
            within_group: Vec::new(),
            filter: None,
            null_treatment: None,
            over: None,
        };
        calls.push(expr_func::bind_function_call(b, &func, ExprCtx::function_in_from())?);
    }
    let fn_count = calls.len();
    let mut columns: Vec<RangeColumn> = calls
        .iter()
        .map(|c| RangeColumn { name: "unnest".to_string(), ty: c.ty, dropped: false, mark: Default::default() })
        .collect();
    if with_ordinality {
        columns.push(RangeColumn { name: "ordinality".to_string(), ty: TypeId::of(oids::INT8), dropped: false, mark: Default::default() });
    }
    let mut entry = RangeEntry {
        kind: RangeKind::Function { funcs: Vec::new(), with_ordinality },
        alias: table_alias.unwrap_or_else(|| "unnest".to_string()),
        columns,
        lateral: true,
        visible: true,
        written_alias: false,
        access: AccessNeeded::default(),
    };
    if let Some(a) = alias {
        apply_column_aliases(b, &mut entry, a)?;
    }
    let funcs: Vec<RangeFunction> = calls
        .into_iter()
        .zip(entry.columns[..fn_count].iter())
        .map(|(expr, col)| RangeFunction { expr, columns: vec![col.clone()] })
        .collect();
    entry.kind = RangeKind::Function { funcs, with_ordinality };
    register_entry(b, entry)
}

/// Result columns of a function with OUT parameters (builtin `proallargtypes` or a user function's
/// OUT / INOUT / TABLE parameters; PG `build_function_result_tupdesc_t`). Empty when the function has
/// fewer than two output parameters (a single OUT parameter is a scalar result). Polymorphic output
/// types are resolved from the call's actual argument types; unnamed outputs are `columnN`.
pub(in crate::binder) fn function_out_columns(b: &Binder, func_oid: Option<Oid>, call: &BoundExpr) -> Vec<(String, Oid)> {
    let Some(oid) = func_oid else { return Vec::new() };
    let actual: Vec<Oid> = match &call.kind {
        ExprKind::FuncCall(fc) => fc.args.iter().map(|a| a.ty.oid).collect(),
        _ => Vec::new(),
    };
    let resolved = |ty: Oid, declared_in: &[Oid]| {
        if pgarbor_types::registry::is_polymorphic(ty) && actual.len() == declared_in.len()
            && let Ok(t) = pgarbor_types::resolve::polymorphic::enforce_generic_type_consistency(b.env, &actual, declared_in, ty) {
                return t.1;
            }
        ty
    };
    if oid < 16384 {
        return builtin_proc(oid)
            .map(|p| p.out_columns().into_iter().map(|(n, t)| (n.to_string(), resolved(t, p.arg_types))).collect())
            .unwrap_or_default();
    }
    let Some(f) = b.env.snapshot().function(oid) else { return Vec::new() };
    use pgarbor_catalog::model::ArgMode;
    let outs: Vec<(usize, &pgarbor_catalog::model::FuncArg)> = f
        .args
        .iter()
        .enumerate()
        .filter(|(_, a)| matches!(a.mode, ArgMode::Out | ArgMode::InOut | ArgMode::Table))
        .collect();
    if outs.len() < 2 {
        return Vec::new();
    }
    let declared_in: Vec<Oid> = f.in_arg_types();
    outs.iter()
        .enumerate()
        .map(|(i, (_, a))| {
            let ty = resolved(a.type_oid, &declared_in);
            let name = if a.name.is_empty() { format!("column{}", i + 1) } else { a.name.clone() };
            (name, ty)
        })
        .collect()
}

/// The name of a user function's only OUT parameter, when it has one and it is named
/// (PG `get_func_result_name`).
pub(super) fn single_out_name(b: &Binder, func_oid: Option<Oid>) -> Option<String> {
    use pgarbor_catalog::model::ArgMode;
    let f = b.env.snapshot().function(func_oid.filter(|&oid| oid >= 16384)?)?;
    let mut outs = f.args.iter().filter(|a| matches!(a.mode, ArgMode::Out | ArgMode::InOut | ArgMode::Table));
    match (outs.next(), outs.next()) {
        (Some(a), None) if !a.name.is_empty() => Some(a.name.clone()),
        _ => None,
    }
}

/// `pgarbor_table_at`: the columns of the table on that branch. The call is rewritten to carry them,
/// so that execution can refuse a table that changed after planning.
fn branch_table_columns(b: &Binder, call: &mut BoundExpr) -> Result<Option<Vec<RangeColumn>>> {
    use pgarbor_catalog::branch_read::{relation_shape, resolve_on_branch};
    use pgarbor_types::catalog_data::{TABLE_AT_OID, TABLE_AT_SHAPED_OID};
    let ExprKind::FuncCall(fc) = &mut call.kind else { return Ok(None) };
    if fc.func != TABLE_AT_OID && fc.func != TABLE_AT_SHAPED_OID {
        return Ok(None);
    }
    let text = |arg: Option<&BoundExpr>| match arg.map(|a| &a.kind) {
        Some(ExprKind::Const(pgarbor_types::Datum::Text(s))) => Ok(s.clone()),
        _ => Err(PgError::unimplemented("feat-sql", "pgarbor_table_at with arguments that are not literal text")),
    };
    let branch = text(fc.args.first())?;
    let table = text(fc.args.get(1))?;
    let Some(catalogs) = b.env.branch_catalogs() else {
        return Err(PgError::unimplemented("feat-sql", "reading other branches without a database"));
    };
    let (branch_id, other) = catalogs.env(&branch)?;
    let rel = resolve_on_branch(b.env, &other, &branch, &table)?;
    if fc.func == TABLE_AT_OID {
        let Some(table_arg) = fc.args.get_mut(1) else { return Ok(None) };
        let schema = other.snapshot().namespace(rel.namespace).ok_or_else(|| PgError::internal("namespace of branch relation not found"))?;
        let quote = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
        let qualified = format!("{}.{}", quote(&schema.name), quote(&rel.name));
        let mut shape = table_arg.clone();
        table_arg.kind = ExprKind::Const(pgarbor_types::Datum::Text(qualified));
        shape.kind = ExprKind::Const(pgarbor_types::Datum::Text(relation_shape(branch_id, &rel)));
        fc.args.push(shape);
        fc.func = TABLE_AT_SHAPED_OID;
    }
    let columns = rel.columns.iter().filter(|c| !c.dropped);
    Ok(Some(columns.map(|c| RangeColumn { name: c.name.clone(), ty: c.type_id, dropped: false, mark: Default::default() }).collect()))
}

/// The JSON record functions read the wanted columns from their result type, so a column definition
/// list becomes the call's record shape.
pub(super) fn describe_json_record(b: &Binder, name: &str, call: &mut BoundExpr, columns: &[RangeColumn]) -> Result<()> {
    let suffixes = ["_to_record", "_to_recordset", "_populate_record", "_populate_recordset"];
    if call.ty.oid == oids::RECORD && suffixes.iter().any(|suffix| name.ends_with(suffix)) {
        let columns = columns.iter().map(|c| (c.name.clone(), c.ty));
        call.ty = pgarbor_types::TypeEnv::record_shapes(b.env).named_record_type(columns)?;
    }
    Ok(())
}

pub(super) fn only_record_error(pos: Option<u32>) -> PgError {
    let mut e = PgError::new(
        SqlState::SYNTAX_ERROR,
        "a column definition list is only allowed for functions returning \"record\"",
    );
    e.position = pos;
    e
}

/// PG `addRangeTableEntryForFunction`: why a function that does not return a bare `record` cannot take
/// a column definition list.
pub(super) fn unwanted_defs_error(is_record: bool, composite: bool, pos: Option<u32>) -> PgError {
    let what = if composite {
        "redundant for a function returning a named composite type"
    } else if is_record {
        "redundant for a function with OUT parameters"
    } else {
        return only_record_error(pos);
    };
    let mut e = PgError::new(SqlState::SYNTAX_ERROR, format!("a column definition list is {what}"));
    e.position = pos;
    e
}

pub(super) fn required_record_error(pos: Option<u32>) -> PgError {
    let mut e = PgError::new(
        SqlState::SYNTAX_ERROR,
        "a column definition list is required for functions returning \"record\"",
    );
    e.position = pos;
    e
}
