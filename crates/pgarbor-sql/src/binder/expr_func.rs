//! Function calls (SQL-12, sonnet). PG references: `parse_func.c` (`ParseFuncOrColumn`,
//! `func_get_detail`, `FuncNameAsType`, `make_fn_arguments`, `check_srf_call_placement`),
//! `parse_expr.c` (`transformFuncCall`, `transformSQLValueFunction`, `transformMinMaxExpr`,
//! `transformCoalesceExpr`, `transformXmlExpr` N/A), `gram.y` `func_expr_common_subexpr` (the
//! special-syntax functions), `parse_agg.c` for aggregate detection.
//!
//! ## `bind_function_call` (sqlparser `Expr::Function(Function)`)
//! `Function { name: ObjectName, args: FunctionArguments, filter, over: Option<WindowType>,
//! within_group, null_treatment, parameters, uses_odbc_syntax }`.
//! 1. Name: 1..3 parts (`Binder::qual`); `pg_catalog.f` allowed explicitly.
//! 2. **Special names** (unqualified or `pg_catalog.`-qualified, case-folded) handled without
//!    function lookup: `coalesce`, `greatest`, `least`, `nullif` (-> `expr_misc::bind_coalesce/
//!    bind_minmax/bind_nullif`), `current_date`, `current_time`, `current_timestamp`, `localtime`,
//!    `localtimestamp`, `current_role`, `current_user`, `session_user`, `user`, `current_catalog`,
//!    `current_schema` (with optional precision argument for the time ones) -> [`bind_sql_value_function`],
//!    `grouping` -> `expr_agg::bind_grouping`, `array` with a sub-select argument ->
//!    `expr_sublink::bind_array_subquery`, `row` -> `expr_misc::bind_row`.
//! 3. Argument forms: positional, named (`name => expr`, `name := expr`), `*` (only `count(*)` and
//!    other aggregates, else 42601), `VARIADIC expr` (sqlparser: `FunctionArgExpr` preceded by the
//!    `VARIADIC` keyword in `FunctionArgumentList`; check how 0.63 exposes it, otherwise 0A000),
//!    `DISTINCT`/`ALL` quantifier, `ORDER BY` inside the call, `ON OVERFLOW` (not PG).
//! 4. **Resolve** with `candidates = env.function_candidates(schema, name)?` (search_path order) and
//!    `pgarbor_types::resolve::func::resolve_function(env, &FuncCall{..}, &cands)`. Not found ->
//!    42883 `function foo(integer) does not exist` + HINT `No function matches the given name and
//!    argument types. You might need to add explicit type casts.` (from the types crate), position =
//!    function name. If the name matches no function but matches a TYPE name and there is one
//!    argument, treat as the cast `type(arg)` (`FuncNameAsType`: `int4(x)`, `text(x)`; display form
//!    `ExplicitCall`). If the call has the single-argument form `f(rel)` where `f` is a column of
//!    that relation (`col(t)` attribute-notation) -> field selection (rare; optional).
//! 5. **Kind dispatch** on `ResolvedFunc::kind`: `Aggregate` -> `expr_agg::bind_aggregate` (uses the
//!    already resolved function); `Window` -> requires OVER (else 42809 `window function X requires
//!    an OVER clause`); `Procedure` -> 42809 `X is a procedure` + HINT `To call a procedure, use
//!    CALL.`; `Function`: with OVER it is an error (42809 `OVER specified, but X is not a window
//!    function nor an aggregate function`); with FILTER/WITHIN GROUP/ORDER BY/DISTINCT inside:
//!    42809 `FILTER specified, but X is not an aggregate function` / `WITHIN GROUP is required for ...`
//!    / `DISTINCT specified, but X is not an aggregate function` / `ORDER BY specified, but X is not an
//!    aggregate function`.
//! 6. **Build** ([`build_call`]): coerce supplied args to `coerce_to` (Implicit; unknown literals
//!    convert), reorder by `arg_order` (named notation), append defaults (`ndefaults_used`: bind the
//!    default expression text `BuiltinProc::arg_defaults` — comma separated SQL — with
//!    `parser::parse_expr_text` + `bind_expr` in an empty scope; user functions: from the catalog
//!    `Function` defaults), collect the last `nvariadic` args into ONE `ArrayExpr` argument unless
//!    VARIADIC "any", set `FuncCallExpr { func, name, args, variadic, retset, volatility, strict,
//!    is_cast_call, written_args: None, }`. Result `ty` = `ResolvedFunc::ret`.
//! 7. **Set-returning functions**: if `retset`: allowed in FROM (handled by `from`) and in the
//!    SELECT list when `ec.srf_ok` (sets `scope.has_target_srfs`); elsewhere 0A000 `set-returning
//!    functions are not allowed in WHERE` (`diag::srf_not_allowed`, clause from `ec.clause`); nested
//!    inside another function's arguments in the SELECT list is allowed (PG 10+ ProjectSet);
//!    inside CASE/COALESCE: 0A000 `set-returning functions are not allowed in CASE` (HINT
//!    `You might be able to move the set-returning function into a LATERAL FROM item.`).
//!
//! ## Special syntax
//! * `EXTRACT(field FROM source)` -> `extract(text, source)` with `field` a lower-case text constant
//!   (PG 14+: result `numeric`). `DateTimeField::{Year,Month,Day,Hour,Minute,Second,Epoch,Dow,Doy,
//!   Isodow,Isoyear,Week,Quarter,Century,Decade,Millennium,Microseconds,Milliseconds,Julian,Timezone,
//!   TimezoneHour,TimezoneMinute,Custom(Ident)}`; custom string field allowed (`'year'`).
//! * `SUBSTRING(s FROM a FOR b)` / `substring(s, a, b)` -> `substring(text,int4,int4)` ; `SUBSTRING(s
//!   FROM 'pat' [FOR 'esc'])` / `substring(s similar pat escape esc)` -> `substring(text,text[,text])`
//!   disambiguated by the type of the second argument; `POSITION(a IN b)` -> `position(b, a)`
//!   (arguments swapped, function name `position`); `OVERLAY(s PLACING r FROM a [FOR n])` ->
//!   `overlay`; `TRIM([BOTH|LEADING|TRAILING] [chars] FROM s)` -> `btrim`/`ltrim`/`rtrim` with
//!   `(s [, chars])`; `CEIL(x)`/`FLOOR(x)` plain `ceil`/`floor` (the `CEIL(x TO field)` and
//!   `DateTimeField` forms are not PG: 42601).
//! * `COLLATION FOR (expr)`, `IS NORMALIZED`...: 0A000. The XML constructs are bound in `expr_xml`.
//!
//! ## Helpers used by other modules
//! [`call_function_by_name`] resolves `pg_catalog.<name>(args)` for internal rewrites (BETWEEN no,
//! AT TIME ZONE -> `timezone`, SIMILAR TO -> `similar_to_escape`, LIKE ESCAPE -> `like_escape`).
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_common::ids::FIRST_NORMAL_OID;
use pgarbor_types::anon_record::result_type;
use pgarbor_types::catalog_data::{self, CastContext, ProcKind, Volatility};
use pgarbor_types::oids;
use pgarbor_types::registry;
use pgarbor_types::resolve::func::{self, ResolvedFunc};
use pgarbor_types::{Datum, TypeId};
use sqlparser::ast::{Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, Value};

use pgarbor_catalog::StoredExpr;
use super::context::{Binder, BoundArg, ExprCtx};
use super::coerce;
use super::expr::bind_arg;
use super::expr_agg;
use crate::diag;
use crate::ir::{BoundExpr, CoercionForm, ExprKind, FuncCallExpr};

#[path = "expr_func_special.rs"]
mod expr_func_special;
#[path = "expr_func_args.rs"]
mod expr_func_args;
#[cfg(test)]
#[path = "expr_func_tests.rs"]
mod tests;

pub use expr_func_special::{bind_special_syntax, bind_sql_value_function};
pub(super) use expr_func_special::{
    bind_row_fields, collation_name, explicit_collation, is_row_keyword,
};
use expr_func_special::{
    bind_special_function, check_argument_collations, check_srf_placement, complex_projection,
    function_style_cast, mark_sql_normalize, mark_sql_extract, plain_exprs,
    reject_nested_from_srf, wrong_kind,
};
#[cfg(test)]
use expr_func_special::{call_keyword_pos, extract_field_name};
pub(super) use expr_func_args::{
    add_arg_name, is_variadic_marker, variadic_arg_name, variadic_call, whole_row_arg,
};
use expr_func_args::{
    bind_call_args, bind_default, call_flags, coerce_call_args, is_star_call,
    misplaced_order_by, pack_variadic_args, pg_call, resolve_defaulted_call, resolve_with,
    split_defaults, take_arg, variadic_array_error,
};

/// `pg_catalog` schema name (builtin procedures and the special-syntax rewrites).
pub(super) const PG_CATALOG: &str = "pg_catalog";
/// First OID of user-defined objects; builtin procs are below it.
pub(super) const FIRST_USER_OID: Oid = 16384;
/// `DEFAULT_SLOT` of `ResolvedFunc::arg_order` (a declared parameter filled from its default).
pub(super) const DEFAULT_SLOT: usize = usize::MAX;
/// Maximum precision of `TIME` / `TIMESTAMP` (PG `MAX_TIME_PRECISION`, `MAX_TIMESTAMP_PRECISION`).
pub(super) const MAX_TIME_PRECISION: i32 = 6;

/// Static facts about a callable (builtin `pg_proc` row or catalog function) needed to build nodes.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct ProcInfo {
    pub oid: Oid,
    pub name: String,
    pub volatility: Volatility,
    pub strict: bool,
    pub retset: bool,
    pub ret: Oid,
    /// Defaults text for the trailing parameters (builtin: `arg_defaults`; user: stored exprs).
    pub arg_defaults: Vec<StoredExpr>,
}

/// Look up the [`ProcInfo`] of a function OID: `catalog_data::builtin_proc` for OIDs below 16384,
/// else the catalog snapshot's `Function`. XX000 if unknown.
pub fn proc_info(b: &Binder, oid: Oid) -> Result<ProcInfo> {
    if oid < FIRST_USER_OID {
        let p = catalog_data::builtin_proc(oid)
            .ok_or_else(|| PgError::internal(format!("unknown builtin function oid {oid}")))?;
        return Ok(ProcInfo {
            oid,
            name: p.name.to_string(),
            volatility: p.volatility,
            strict: p.strict,
            retset: p.retset,
            ret: p.ret,
            arg_defaults: split_defaults(p.arg_defaults).into_iter().map(StoredExpr::new).collect(),
        });
    }
    let f = b
        .env
        .snapshot()
        .function(oid)
        .ok_or_else(|| PgError::internal(format!("unknown function oid {oid}")))?;
    let arg_defaults: Vec<StoredExpr> = f
        .args
        .iter()
        .filter(|a| matches!(a.mode.as_char(), b'i' | b'b' | b'v'))
        .filter_map(|a| a.default.clone())
        .collect();
    Ok(ProcInfo {
        oid,
        name: f.name.clone(),
        volatility: f.volatility.to_types(),
        strict: f.strict,
        retset: f.retset,
        ret: f.ret,
        arg_defaults,
    })
}

/// Declared input parameter types of a resolved function (`proargtypes` / catalog in-args).
pub(super) fn declared_arg_types(b: &Binder, oid: Oid) -> Result<Vec<Oid>> {
    if oid < FIRST_USER_OID {
        let p = catalog_data::builtin_proc(oid)
            .ok_or_else(|| PgError::internal(format!("unknown builtin function oid {oid}")))?;
        return Ok(p.arg_types.to_vec());
    }
    let f = b
        .env
        .snapshot()
        .function(oid)
        .ok_or_else(|| PgError::internal(format!("unknown function oid {oid}")))?;
    Ok(f.in_arg_types())
}

/// Bind `Expr::Function` (module docs steps 1-7).
pub fn bind_function_call(b: &mut Binder, f: &Function, ec: ExprCtx) -> Result<BoundExpr> {
    // SQL/JSON constructor syntax (`JSON_OBJECT(k : v)`, `JSON_ARRAYAGG(..)`, ...) is rewritten first.
    if let Some(e) = super::expr_json::bind_json_constructor(b, f, ec)? {
        return Ok(e);
    }
    let qn = b.qual(&f.name)?;
    let pos = qn.pos;
    if let Some(cat) = &qn.catalog
        && *cat != b.ctx.session.database {
            let mut q = cat.clone();
            if let Some(s) = &qn.schema {
                q.push('.');
                q.push_str(s);
            }
            q.push('.');
            q.push_str(&qn.name);
            return Err(diag::cross_database(&q, pos));
        }
    let name: String = qn.name.clone();
    if matches!(f.name.0.as_slice(), [sqlparser::ast::ObjectNamePart::Identifier(id)]
        if b.syntax_marker(id.span) == Some(&crate::table_layout::SyntaxMarker::Xml))
    {
        return super::expr_xml::bind_call(b, f, ec);
    }
    let schema: Option<&str> = qn.schema.as_deref();
    let qdisp: String = qn.display();

    // `NORMALIZE(s)` with the keyword written bare leaves the form out.
    let bare = matches!(f.name.0.as_slice(), [sqlparser::ast::ObjectNamePart::Identifier(id)] if id.quote_style.is_none());
    if name == "normalize" && bare
        && let FunctionArguments::List(list) = &f.args
            && list.args.len() == 1 {
                let mut args = vec![bind_arg(b, &plain_exprs(f, pos)?[0], ec)?];
                args.push(BoundArg::new(BoundExpr::constant(Datum::text("NFC".to_string()), TypeId::of(oids::UNKNOWN)), pos));
                return pg_call(b, "normalize", args, pos, ec).map(mark_sql_normalize).map(mark_sql_extract);
            }
    // `normalize(s, NFC)`: the grammar's unicode_normal_form keyword becomes a text constant.
    if name == "normalize" && (qn.schema.is_none() || qn.schema.as_deref() == Some(PG_CATALOG))
        && let FunctionArguments::List(list) = &f.args
            && let [first, FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Identifier(id)))] = list.args.as_slice() {
                let upper = id.value.to_ascii_uppercase();
                if id.quote_style.is_none() && matches!(upper.as_str(), "NFC" | "NFD" | "NFKC" | "NFKD") {
                    let mut rewritten = f.clone();
                    if let FunctionArguments::List(l) = &mut rewritten.args {
                        l.args = vec![
                            first.clone(),
                            FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(sqlparser::ast::ValueWithSpan {
                                value: Value::SingleQuotedString(upper),
                                span: id.span,
                            }))),
                        ];
                    }
                    return bind_function_call(b, &rewritten, ec).map(mark_sql_normalize);
                }
            }

    // Step 2: special names (no function lookup, no OVER/FILTER/WITHIN GROUP decoration).
    let special_schema = qn.schema.is_none() || qn.schema.as_deref() == Some(PG_CATALOG);
    if special_schema && f.over.is_none() && f.filter.is_none() && f.within_group.is_empty()
        && let Some(e) = bind_special_function(b, &name, f, pos, ec)? {
            return Ok(e);
        }

    let flags = call_flags(f, pos)?;
    let variadic_kw = variadic_call(b, f, pos)?;
    let cands = b
        .env
        .function_candidates(schema, &name)
        .map_err(|e| diag::with_position(e, pos))?;
    let is_grouped_agg_name = f.over.is_none() && cands.iter().any(|c| c.kind == ProcKind::Aggregate);
    let star = is_star_call(f);

    // Step 3: bind the arguments. Only grouped aggregates enter the aggregate context.
    // An OVER call can take a grouped aggregate result as its input.
    let cte_mark = b.cte_uses.len();
    let (args, names): (Vec<BoundArg>, Vec<Option<String>>) = if star {
        (Vec::new(), Vec::new())
    } else {
        let saved_depth = b.agg_depth;
        if is_grouped_agg_name {
            b.agg_depth += 1;
        }
        let arg_ec = if is_grouped_agg_name { ec.inside_aggregate() } else { ec };
        let bound = bind_call_args(b, f, arg_ec, pos);
        b.agg_depth = saved_depth;
        bound?
    };

    // Step 4: resolve.
    let arg_oids: Vec<Oid> = args.iter().map(|a| a.ty().oid).collect();
    // PG `func_get_detail`: a one-argument call whose name is a type, and that matches no candidate
    // exactly, is a type coercion (`int4('12')`), tried before overload resolution.
    if args.len() == 1 && names.iter().all(|n| n.is_none()) && !cands.iter().any(|c| c.arg_types == arg_oids)
        && let Some(cast) = function_style_cast(b, schema, &name, &args[0])? {
            return Ok(cast);
        }
    // PG names a function it cannot resolve the way the call did, schema included.
    let shown = schema.map_or_else(|| name.clone(), |s| format!("{s}.{name}"));
    let resolved = match resolve_with(b, &cands, &shown, arg_oids.clone(), names.clone(), variadic_kw, pos) {
        Ok(r) => r,
        Err(e) if e.sqlstate == SqlState::UNDEFINED_FUNCTION => {
            if schema.is_none() && !variadic_kw
                && let Some(field) = complex_projection(b, f, &args, &names, &name, pos)? {
                    return Ok(field);
                }
            return Err(misplaced_order_by(e, f));
        }
        Err(e) => return Err(misplaced_order_by(variadic_array_error(b, e, f), f)),
    };
    reject_internal_signature(b, &resolved, pos)?;

    // PG `assign_collations_walker`: the arguments of one call merge their collations, and two
    // different explicit collations conflict (42P21). Ordered-set aggregates (WITHIN GROUP) merge
    // their aggregated arguments differently, so only plain calls are checked here.
    if f.within_group.is_empty() {
        check_argument_collations(b, f, &args)?;
    }

    // Step 5: kind dispatch.
    match resolved.kind {
        ProcKind::Procedure => {
            let sig = func::signature_string(b.env, &shown, &arg_oids)?;
            Err(diag::with_position(
                PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("{sig} is a procedure"))
                    .with_hint("To call a procedure, use CALL."),
                pos,
            ))
        }
        ProcKind::Function => {
            if star {
                return Err(wrong_kind(format!("{qdisp}(*) specified, but {qdisp} is not an aggregate function"), pos));
            }
            if flags.distinct {
                return Err(wrong_kind(format!("DISTINCT specified, but {qdisp} is not an aggregate function"), pos));
            }
            if !f.within_group.is_empty() {
                return Err(wrong_kind(format!("WITHIN GROUP specified, but {qdisp} is not an aggregate function"), pos));
            }
            if flags.order_by {
                return Err(wrong_kind(format!("ORDER BY specified, but {qdisp} is not an aggregate function"), pos));
            }
            if f.filter.is_some() {
                return Err(wrong_kind(format!("FILTER specified, but {qdisp} is not an aggregate function"), pos));
            }
            if f.over.is_some() {
                return Err(wrong_kind(
                    format!("OVER specified, but {qdisp} is not a window function nor an aggregate function"),
                    pos,
                ));
            }
            reject_nested_from_srf(b, &args, ec)?;
            check_srf_placement(b, resolved.retset, ec, pos)?;
            let written = names.iter().position(Option::is_some).map(|positional| {
                let named = names.iter().enumerate().skip(positional).filter_map(|(at, name)| {
                    let parameter = resolved.arg_order.iter().position(|from| *from == at)?;
                    Some((parameter, name.clone()?))
                });
                Box::new((positional, named.collect::<Vec<_>>()))
            });
            let mut call = build_call(b, &resolved, &name, args, variadic_kw, false, pos)?;
            if let ExprKind::FuncCall(f) = &mut call.kind {
                f.written_args = written;
            }
            Ok(call)
        }
        ProcKind::Aggregate => {
            if args.is_empty() && !is_star_call(f) && f.within_group.is_empty() {
                return Err(wrong_kind(format!("{qdisp}(*) must be used to call a parameterless aggregate function"), pos));
            }
            match &f.over {
                Some(over) => {
                    if !ec.windows_ok {
                        return Err(diag::window_not_allowed(ec.clause, pos));
                    }
                    expr_agg::bind_window_call(b, f, &resolved, args, over, ec)
                }
                None => {
                    b.agg_cte_mark = cte_mark;
                    expr_agg::bind_aggregate(b, f, &resolved, args, ec)
                }
            }
        }
        ProcKind::Window => {
            let over = match &f.over {
                Some(o) => o,
                None => return Err(wrong_kind(format!("window function {qdisp} requires an OVER clause"), pos)),
            };
            if !f.within_group.is_empty() {
                return Err(wrong_kind(format!("window function {qdisp} cannot have WITHIN GROUP"), pos));
            }
            if !ec.windows_ok {
                return Err(diag::window_not_allowed(ec.clause, pos));
            }
            expr_agg::bind_window_call(b, f, &resolved, args, over, ec)
        }
    }
}

/// PG `ParseFuncOrColumn`: a function that takes or returns type `internal` cannot be called from
/// SQL. Checked on the resolved signature, after the polymorphic types are known.
fn reject_internal_signature(b: &Binder, resolved: &ResolvedFunc, pos: Option<u32>) -> Result<()> {
    let refuse = |what: &str| {
        Err(diag::with_position(
            PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("functions {what} type \"internal\" cannot be called explicitly"),
            ),
            pos,
        ))
    };
    if declared_arg_types(b, resolved.oid)?.contains(&oids::INTERNAL) {
        return refuse("accepting");
    }
    if resolved.ret.oid == oids::INTERNAL {
        return refuse("returning");
    }
    Ok(())
}

/// Arguments for [`resolve_and_build_call`]. `arg_names[i]` is the named-notation name of argument i.
pub struct CallSpec<'a> {
    pub schema: Option<&'a str>,
    pub name: &'a str,
    pub args: Vec<BoundArg>,
    pub arg_names: Vec<Option<String>>,
    pub variadic_kw: bool,
    pub pos: Option<u32>,
}

/// Resolve and build a plain (non-aggregate) call from already bound arguments:
/// `resolve_function` + [`build_call`]. Aggregates/windows must not come through here.
pub fn resolve_and_build_call(b: &mut Binder, call: CallSpec<'_>, ec: ExprCtx) -> Result<BoundExpr> {
    let CallSpec { schema, name, args, arg_names, variadic_kw, pos } = call;
    let cands = b
        .env
        .function_candidates(schema, name)
        .map_err(|e| diag::with_position(e, pos))?;
    let arg_oids: Vec<Oid> = args.iter().map(|a| a.ty().oid).collect();
    // PG names a function it cannot resolve the way the call did, schema included.
    let shown = schema.map_or_else(|| name.to_string(), |s| format!("{s}.{name}"));
    let resolved = resolve_with(b, &cands, &shown, arg_oids.clone(), arg_names, variadic_kw, pos)?;
    reject_internal_signature(b, &resolved, pos)?;
    match resolved.kind {
        ProcKind::Function => {}
        ProcKind::Aggregate => return Err(diag::agg_not_allowed(ec.clause, pos)),
        ProcKind::Window => return Err(diag::window_not_allowed(ec.clause, pos)),
        ProcKind::Procedure => {
            let sig = func::signature_string(b.env, name, &arg_oids)?;
            return Err(diag::with_position(
                PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("{sig} is a procedure"))
                    .with_hint("To call a procedure, use CALL."),
                pos,
            ));
        }
    }
    reject_nested_from_srf(b, &args, ec)?;
    check_srf_placement(b, resolved.retset, ec, pos)?;
    build_call(b, &resolved, name, args, variadic_kw, false, pos)
}

/// Build the `FuncCall` node for an already resolved function (module docs step 6): coercions,
/// named-argument reordering, defaults, variadic packing, flags.
pub fn build_call(
    b: &mut Binder,
    resolved: &ResolvedFunc,
    name: &str,
    args: Vec<BoundArg>,
    variadic_kw: bool,
    is_cast_call: bool,
    pos: Option<u32>,
) -> Result<BoundExpr> {
    let info = proc_info(b, resolved.oid)?;
    let declared = declared_arg_types(b, resolved.oid)?;
    let nparams = declared.len();
    let nargs = args.len();
    if resolved.coerce_to.len() != nargs {
        return Err(PgError::internal("binder: coercion list does not match the call arguments"));
    }

    // A polymorphic call that omits arguments is made consistent here, over the supplied argument
    // types and the types of the defaults that fill the other parameters.
    let mut default_targets = declared.clone();
    let poly;
    let resolved = if resolved.ndefaults_used > 0
        && (registry::is_polymorphic(info.ret) || declared.iter().any(|t| registry::is_polymorphic(*t)))
    {
        let (call, targets) = resolve_defaulted_call(b, resolved, &info, &declared, &args)?;
        default_targets = targets;
        poly = call;
        &poly
    } else {
        resolved
    };

    // Coerce every supplied argument (call order) to the resolved input type.
    let mut coerced = coerce_call_args(b, resolved, &args)?;

    // VARIADIC "any" (concat, format, json_build_array, num_nulls, ...): PG passes the trailing
    // arguments through unpacked, so the call may carry more args than declared parameters. The
    // resolver expands `arg_order` to one entry per call argument in that case (identity order, no
    // packing, `nvariadic == 0`).
    if nargs > nparams && resolved.nvariadic == 0 {
        if resolved.arg_order.len() != nargs {
            return Err(PgError::internal("binder: more call arguments than declared parameters"));
        }
        let mut out: Vec<BoundExpr> = Vec::with_capacity(nargs);
        for j in 0..nargs {
            out.push(take_arg(&mut coerced, j)?);
        }
        return Ok(BoundExpr::new(
            ExprKind::FuncCall(Box::new(FuncCallExpr {
                func: resolved.oid,
                name: name.to_string(),
                args: out,
                variadic: variadic_kw,
                retset: resolved.retset,
                volatility: info.volatility,
                strict: info.strict,
                is_cast_call,
                sql_extract: false,
                sql_normalize: false,
                sql_at_time_zone: false,
                sql_at_local: false,
                identity_next: false,
                input_collation: 0,
                packed_arg: false, written_args: None,
            })),
            resolved.ret,
        ));
    }

    // Place the arguments into declared parameter order.
    let mut slots: Vec<Option<BoundExpr>> = Vec::new();
    slots.resize_with(nparams, || None);
    let mut packed = false;
    if resolved.nvariadic > 0 {
        pack_variadic_args(b, &mut coerced, &mut slots, resolved, nparams, nargs, pos)?;
        packed = true;
    } else if resolved.arg_order.len() == nparams {
        for (p, idx) in resolved.arg_order.iter().enumerate() {
            if *idx == DEFAULT_SLOT {
                continue;
            }
            slots[p] = Some(take_arg(&mut coerced, *idx)?);
        }
    } else {
        if nargs > nparams {
            return Err(PgError::internal("binder: more call arguments than declared parameters"));
        }
        for (p, slot) in slots.iter_mut().enumerate().take(nargs) {
            *slot = Some(take_arg(&mut coerced, p)?);
        }
    }

    // Append the defaults of the parameters that were not supplied.
    let nd = info.arg_defaults.len();
    if nd > nparams {
        return Err(PgError::internal(format!("binder: too many default expressions for {name}")));
    }
    let first_default = nparams - nd;
    for p in 0..nparams {
        if slots[p].is_some() {
            continue;
        }
        if p < first_default {
            return Err(PgError::internal(format!("binder: no value for argument {} of {name}", p + 1)));
        }
        let stored = &info.arg_defaults[p - first_default];
        // What the text was written with applies to its conversion too: the fields of a `ROW(...)` go by
        // the attributes the type had then.
        let env = b.env;
        let _casts = env.enter_stored_casts(stored);
        let bound = bind_default(b, stored)?;
        // A polymorphic parameter keeps its default as it is, but an untyped one gets the type the
        // call resolved for the parameter, and so does one of the `anycompatible` family, whose
        // arguments are all converted to the common type.
        let compatible = matches!(
            declared[p],
            oids::ANYCOMPATIBLE | oids::ANYCOMPATIBLEARRAY | oids::ANYCOMPATIBLENONARRAY
        );
        let keeps = !compatible || bound.ty.oid == default_targets[p];
        if registry::is_polymorphic(declared[p]) && bound.ty.oid != oids::UNKNOWN && keeps {
            slots[p] = Some(bound);
            continue;
        }
        let v = coerce::coerce_strict(
            b,
            &BoundArg::new(bound, None),
            TypeId::of(default_targets[p]),
            // The stored text is as written; CREATE accepted it by assignment.
            CastContext::Assignment,
            CoercionForm::Implicit,
        )?;
        slots[p] = Some(v);
    }

    let mut out: Vec<BoundExpr> = Vec::with_capacity(nparams);
    for s in slots {
        match s {
            Some(e) => out.push(e),
            None => return Err(PgError::internal("binder: unfilled function argument")),
        }
    }
    // `lower`, `upper`, `initcap` and `casefold` of text map case under their input collation.
    let input_collation = match resolved.oid {
        870 | 871 | 872 | 6412 => super::order::call_input_collation(b, &out),
        _ => 0,
    };
    let packed_arg = if matches!(resolved.oid, 1269 | 2121 | 6316) {
        use pgarbor_catalog::model::{GeneratedKind, RelKind};
        match out.first().map(|arg| super::target::origin_of(b, arg)).transpose()?.flatten() {
            Some(origin) => b.env.snapshot().relation(origin.table).is_some_and(|rel| {
                // A view passes the stored value on; the planner sees what its column is.
                matches!(rel.kind, RelKind::Table | RelKind::MatView | RelKind::PartitionedTable | RelKind::View)
                    && rel.column(origin.attnum).is_some_and(|c| c.generated != Some(GeneratedKind::Virtual))
            }),
            None => false,
        }
    } else { false };
    let ret = if resolved.oid < FIRST_NORMAL_OID {
        result_type(resolved.ret, out.iter().map(|arg| arg.ty))
    } else {
        resolved.ret
    };
    let mut call = BoundExpr::new(
        ExprKind::FuncCall(Box::new(FuncCallExpr {
            func: resolved.oid,
            name: name.to_string(),
            args: out,
            variadic: variadic_kw || packed,
            retset: resolved.retset,
            volatility: info.volatility,
            strict: info.strict,
            is_cast_call,
            sql_extract: false,
            sql_normalize: false,
            sql_at_time_zone: false,
            sql_at_local: false,
            identity_next: false,
            input_collation,
            packed_arg, written_args: None,
        })),
        ret,
    );
    // A record of declared OUT columns names them and their types (PG `get_expr_result_type`), which
    // comparing two such values needs.
    if call.ty.oid == oids::RECORD {
        let columns = super::from::function_out_columns(b, Some(resolved.oid), &call);
        if columns.len() > 1 {
            let columns = columns.into_iter().map(|(name, ty)| (name, pgarbor_types::TypeId::of(ty)));
            call.ty = pgarbor_types::TypeEnv::record_shapes(b.env).named_record_type(columns)?;
        }
    }
    Ok(call)
}

/// `pg_catalog.<name>(args...)` for internal rewrites (args positional, Implicit coercions).
pub fn call_function_by_name(b: &mut Binder, name: &str, args: Vec<BoundArg>, pos: Option<u32>, ec: ExprCtx) -> Result<BoundExpr> {
    pg_call(b, name, args, pos, ec)
}
