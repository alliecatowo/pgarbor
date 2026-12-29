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
use std::borrow::Cow;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_common::ids::FIRST_NORMAL_OID;
use pgarbor_types::anon_record::result_type;
use pgarbor_types::cast::{find_cast, CastPathway};
use pgarbor_types::catalog_data::{self, CastContext, ProcKind, Volatility};
use pgarbor_types::oids;
use pgarbor_types::registry;
use pgarbor_types::resolve::func::{self, FuncCall, FuncCandidate, ResolvedFunc};
use pgarbor_types::resolve::polymorphic;
use pgarbor_types::{Datum, TypeEnv, TypeId};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Token, Tokenizer};
use sqlparser::ast::helpers::attached_token::AttachedToken;
use sqlparser::ast::{
    CeilFloorKind, DateTimeField, DuplicateTreatment, Expr, Function, FunctionArg, FunctionArgExpr,
    FunctionArgumentClause, FunctionArguments, ObjectName, SelectItemQualifiedWildcardKind, Spanned, TrimWhereField,
    Value,
};

use pgarbor_catalog::StoredExpr;
use super::context::{Binder, BoundArg, ExprCtx};
use super::coerce;
use super::expr::{bind_arg, bind_expr, collate_keyword_pos};
use super::expr_agg;
use super::expr_misc;
use super::expr_sublink;
use super::{scope, target};
use crate::diag::{self, ExprClause};
use crate::ir::{ArrayExpr, BoolExpr, BoolOp, BoundExpr, CoercionForm, ExprKind, FuncCallExpr, SqlValueOp};

/// `pg_catalog` schema name (builtin procedures and the special-syntax rewrites).
const PG_CATALOG: &str = "pg_catalog";
/// First OID of user-defined objects; builtin procs are below it.
pub(super) const FIRST_USER_OID: Oid = 16384;
/// `DEFAULT_SLOT` of `ResolvedFunc::arg_order` (a declared parameter filled from its default).
const DEFAULT_SLOT: usize = usize::MAX;
/// Maximum precision of `TIME` / `TIMESTAMP` (PG `MAX_TIME_PRECISION`, `MAX_TIMESTAMP_PRECISION`).
const MAX_TIME_PRECISION: i32 = 6;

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
fn declared_arg_types(b: &Binder, oid: Oid) -> Result<Vec<Oid>> {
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

/// Split the comma-separated default expression list of `pg_proc.proargdefaults` (commas inside
/// parentheses, brackets, string literals and quoted identifiers do not split).
fn split_defaults(text: &str) -> Vec<String> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut depth: i32 = 0;
    let mut in_str = false;
    let mut in_ident = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if in_str {
            cur.push(c);
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    cur.push('\'');
                    chars.next();
                } else {
                    in_str = false;
                }
            }
        } else if in_ident {
            cur.push(c);
            if c == '"' {
                in_ident = false;
            }
        } else {
            match c {
                '\'' => {
                    in_str = true;
                    cur.push(c);
                }
                '"' => {
                    in_ident = true;
                    cur.push(c);
                }
                '(' | '[' | '{' => {
                    depth += 1;
                    cur.push(c);
                }
                ')' | ']' | '}' => {
                    depth -= 1;
                    cur.push(c);
                }
                ',' if depth == 0 => {
                    out.push(cur.trim().to_string());
                    cur.clear();
                }
                _ => cur.push(c),
            }
        }
    }
    out.push(cur.trim().to_string());
    out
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
    if name == crate::parser_xml::XML_MARKER {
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
    let variadic_kw = variadic_call(f, pos)?;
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
    let shown = schema.map_or_else(|| name.to_string(), |s| format!("{s}.{name}"));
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
            let mut call = build_call(b, &resolved, &name, args, variadic_kw, false, pos, ec)?;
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

/// Resolve and build a plain (non-aggregate) call from already bound arguments:
/// `resolve_function` + [`build_call`]. `arg_names[i]` is the named-notation name of argument i.
/// `variadic_kw` = call used `VARIADIC`. Aggregates/windows must not come through here.
pub fn resolve_and_build_call(
    b: &mut Binder,
    schema: Option<&str>,
    name: &str,
    args: Vec<BoundArg>,
    arg_names: Vec<Option<String>>,
    variadic_kw: bool,
    pos: Option<u32>,
    ec: ExprCtx,
) -> Result<BoundExpr> {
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
    build_call(b, &resolved, name, args, variadic_kw, false, pos, ec)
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
    ec: ExprCtx,
) -> Result<BoundExpr> {
    let _ = ec;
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

/// Coerce every supplied call argument to its resolved input type.
fn coerce_call_args(b: &mut Binder, resolved: &ResolvedFunc, args: &[BoundArg]) -> Result<Vec<Option<BoundExpr>>> {
    let mut coerced: Vec<Option<BoundExpr>> = Vec::with_capacity(args.len());
    for (j, a) in args.iter().enumerate() {
        let target = TypeId::of(
            resolved
                .coerce_to
                .get(j)
                .copied()
                .ok_or_else(|| PgError::internal("binder: missing argument coercion target"))?,
        );
        let e = coerce::coerce_strict(b, a, target, CastContext::Implicit, CoercionForm::Implicit)?;
        coerced.push(Some(e));
    }
    Ok(coerced)
}

/// Place fixed arguments and pack trailing VARIADIC arguments into the final parameter slot.
fn pack_variadic_args(
    b: &Binder,
    coerced: &mut [Option<BoundExpr>],
    slots: &mut [Option<BoundExpr>],
    resolved: &ResolvedFunc,
    nparams: usize,
    nargs: usize,
    pos: Option<u32>,
) -> Result<()> {
    let fixed = nparams
        .checked_sub(1)
        .ok_or_else(|| PgError::internal("variadic call without a variadic parameter"))?;
    if fixed + resolved.nvariadic != nargs {
        return Err(PgError::internal("binder: variadic argument count mismatch"));
    }
    let elem = resolved
        .coerce_to
        .get(fixed)
        .copied()
        .ok_or_else(|| PgError::internal("binder: missing variadic element coercion target"))?;
    if slots.len() <= fixed {
        return Err(PgError::internal("binder: variadic slot out of range"));
    }
    for (p, slot) in slots.iter_mut().enumerate().take(fixed) {
        *slot = Some(take_arg(coerced, p)?);
    }
    let mut elements: Vec<BoundExpr> = Vec::with_capacity(resolved.nvariadic);
    for j in fixed..nargs {
        elements.push(take_arg(coerced, j)?);
    }
    let arr = registry::array_type_of(b.env, elem).ok_or_else(|| {
        diag::with_position(
            PgError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("could not find array type for data type {}", b.type_name(TypeId::of(elem))),
            ),
            pos,
        )
    })?;
    slots[fixed] = Some(BoundExpr::new(
        ExprKind::Array(Box::new(ArrayExpr { elements, elem_type: elem, multidims: false })),
        TypeId::of(arr),
    ));
    Ok(())
}

/// The call of a polymorphic function that leaves parameters to their defaults: the resolved call
/// and, per declared parameter, the type it resolved to.
fn resolve_defaulted_call(
    b: &mut Binder,
    resolved: &ResolvedFunc,
    info: &ProcInfo,
    declared: &[Oid],
    args: &[BoundArg],
) -> Result<(ResolvedFunc, Vec<Oid>)> {
    let nparams = declared.len();
    let param_of = |j: usize| {
        if resolved.arg_order.len() == nparams {
            resolved.arg_order.iter().position(|i| *i == j)
        } else {
            Some(j)
        }
    };
    let mut actual: Vec<Option<Oid>> = vec![None; nparams];
    for (j, a) in args.iter().enumerate() {
        match param_of(j).and_then(|p| actual.get_mut(p)) {
            Some(slot) => *slot = Some(a.ty().oid),
            None => return Err(PgError::internal("binder: argument without a parameter")),
        }
    }
    let first_default = nparams.saturating_sub(info.arg_defaults.len());
    let mut types = Vec::with_capacity(nparams);
    for (p, t) in actual.into_iter().enumerate() {
        types.push(match t {
            Some(t) => t,
            None => match p.checked_sub(first_default).and_then(|i| info.arg_defaults.get(i)) {
                Some(stored) => bind_default(b, stored)?.ty.oid,
                None => return Err(PgError::internal("binder: argument without a default")),
            },
        });
    }
    let (targets, ret) =
        pgarbor_types::resolve::polymorphic::enforce_generic_type_consistency(b.env, &types, declared, info.ret)?;
    let mut call = resolved.clone();
    call.ret = TypeId::of(ret);
    for (j, to) in call.coerce_to.iter_mut().enumerate() {
        match param_of(j).and_then(|p| targets.get(p)) {
            Some(t) if *to != oids::ANY => *to = *t,
            _ => {}
        }
    }
    Ok((call, targets))
}

/// `pg_catalog.<name>(args...)` for internal rewrites (args positional, Implicit coercions).
pub fn call_function_by_name(b: &mut Binder, name: &str, args: Vec<BoundArg>, pos: Option<u32>, ec: ExprCtx) -> Result<BoundExpr> {
    pg_call(b, name, args, pos, ec)
}

/// `CURRENT_DATE` & co. `precision`: optional typmod argument (`CURRENT_TIMESTAMP(3)`; > 6 is a
/// WARNING `TIMESTAMP(7) precision reduced to maximum allowed, 6` and clamps). Result types:
/// current_date `date`, current_time `timetz`, current_timestamp `timestamptz`, localtime `time`,
/// localtimestamp `timestamp`, current_role/current_user/session_user/user `name`,
/// current_catalog `name`, current_schema `name` (typmod from precision for the time ones).
pub fn bind_sql_value_function(b: &mut Binder, op: SqlValueOp, precision: Option<i32>, pos: Option<u32>) -> Result<BoundExpr> {
    // (type OID, time kind name and whether WITH TIME ZONE applies) for the precision checks.
    let (oid, prec_kind): (Oid, Option<(&'static str, bool)>) = match op {
        SqlValueOp::CurrentDate => (oids::DATE, None),
        SqlValueOp::CurrentTime => (oids::TIMETZ, Some(("TIME", true))),
        SqlValueOp::CurrentTimestamp => (oids::TIMESTAMPTZ, Some(("TIMESTAMP", true))),
        SqlValueOp::LocalTime => (oids::TIME, Some(("TIME", false))),
        SqlValueOp::LocalTimestamp => (oids::TIMESTAMP, Some(("TIMESTAMP", false))),
        SqlValueOp::CurrentRole
        | SqlValueOp::CurrentUser
        | SqlValueOp::SessionUser
        | SqlValueOp::User
        | SqlValueOp::CurrentCatalog
        | SqlValueOp::CurrentSchema => (oids::NAME, None),
        SqlValueOp::LostColumn { expected, .. } => (expected, None),
    };
    let typmod = match (precision, prec_kind) {
        (Some(p), Some((kind, istz))) => anytime_typmod(b, kind, istz, p, pos)?,
        _ => -1,
    };
    Ok(BoundExpr::new(ExprKind::SqlValue(op), TypeId::new(oid, typmod)))
}

/// Marks the `extract` call of `EXTRACT(field FROM src)` so the deparser keeps the SQL syntax.
fn mark_sql_extract(mut e: BoundExpr) -> BoundExpr {
    if let ExprKind::FuncCall(f) = &mut e.kind {
        f.sql_extract = true;
    }
    e
}

/// Marks the `normalize` call of `NORMALIZE(src, form)` (the unicode_normal_form keyword form) so the
/// deparser keeps the SQL syntax.
fn mark_sql_normalize(mut e: BoundExpr) -> BoundExpr {
    if let ExprKind::FuncCall(f) = &mut e.kind {
        f.sql_normalize = true;
    }
    e
}

/// Position of the `substring`/`substr`/`ceil`/`floor` keyword that opens a call whose first argument is `operand`:
/// the word before the `(` and blanks that precede the operand's first token.
fn call_keyword_pos(src: &crate::source::SourceMap, operand: &Expr) -> Option<u32> {
    let text = src.text();
    let start = src.byte_offset(operand.span().start)?;
    let head = text.get(..start)?.trim_end_matches(|c: char| c == '(' || c.is_whitespace());
    ["substring", "substr", "ceil", "floor"].into_iter().find_map(|kw| {
        let at = head.len().checked_sub(kw.len())?;
        head.get(at..)?.eq_ignore_ascii_case(kw).then(|| src.pos_of_byte(at))
    })
}

/// `Extract`, `Substring`, `Position`, `Overlay`, `Trim`, `Ceil`, `Floor` forms (module docs
/// "Special syntax"). `e` is the whole `Expr`; only those variants are passed.
pub fn bind_special_syntax(b: &mut Binder, e: &Expr, ec: ExprCtx) -> Result<BoundExpr> {
    let pos = b.pos(e);
    match e {
        Expr::Extract { field, expr, .. } => {
            let field_arg = BoundArg::new(
                BoundExpr::constant(Datum::text(extract_field_name(field)), TypeId::of(oids::UNKNOWN)),
                pos,
            );
            let src = bind_arg(b, expr, ec)?;
            let call = pg_call(b, "extract", vec![field_arg, src], pos, ec)?;
            Ok(mark_sql_extract(call))
        }
        Expr::Substring { expr, substring_from, substring_for, special, shorthand } => {
            let mut args = vec![bind_arg(b, expr, ec)?];
            if let Some(from) = substring_from {
                args.push(bind_arg(b, from, ec)?);
            } else if substring_for.is_some() {
                // gram.y `substr_list: a_expr FOR a_expr` is `substring(a, 1, b)`.
                args.push(BoundArg::new(BoundExpr::constant(Datum::Int4(1), TypeId::INT4), pos));
            }
            if let Some(for_expr) = substring_for {
                let length = bind_arg(b, for_expr, ec)?;
                if substring_from.is_none() {
                    // PostgreSQL inserts an explicit int4 cast for SUBSTRING(s FOR length).
                    let cast = coerce::coerce_strict(
                        b,
                        &length,
                        TypeId::INT4,
                        CastContext::Explicit,
                        CoercionForm::Explicit,
                    )?;
                    args.push(BoundArg::new(cast, length.pos));
                } else {
                    args.push(length);
                }
            }
            let name = if *shorthand { "substr" } else { "substring" };
            // Comma form, or no FROM/FOR: gram.y reads `SUBSTRING(...)`/`SUBSTR(...)` as an ordinary
            // call, so resolution errors are reported at the function name rather than at the argument.
            let plain = *shorthand || *special || (substring_from.is_none() && substring_for.is_none());
            let call_pos = if plain {
                call_keyword_pos(b.src, expr).or(pos)
            } else {
                pos
            };
            // Only the FROM/FOR syntax names `pg_catalog.substring`.
            let schema = (!plain).then_some(PG_CATALOG);
            let n = args.len();
            let call = resolve_and_build_call(b, schema, name, args, vec![None; n], false, call_pos, ec)?;
            Ok(if plain { call } else { mark_sql_normalize(call) })
        }
        Expr::Position { expr, r#in } => {
            // PG: POSITION(needle IN haystack) -> position(haystack, needle).
            let haystack = bind_arg(b, r#in, ec)?;
            let needle = bind_arg(b, expr, ec)?;
            pg_call(b, "position", vec![haystack, needle], pos, ec).map(mark_sql_normalize)
        }
        Expr::Overlay { expr, overlay_what, overlay_from, overlay_for } => {
            let mut args = vec![
                bind_arg(b, expr, ec)?,
                bind_arg(b, overlay_what, ec)?,
                bind_arg(b, overlay_from, ec)?,
            ];
            if let Some(for_expr) = overlay_for {
                args.push(bind_arg(b, for_expr, ec)?);
            }
            pg_call(b, "overlay", args, pos, ec).map(mark_sql_normalize)
        }
        Expr::Trim { trim_where, trim_what, expr, trim_characters } => {
            let name = match trim_where {
                Some(TrimWhereField::Leading) => "ltrim",
                Some(TrimWhereField::Trailing) => "rtrim",
                _ => "btrim",
            };
            let mut args = vec![bind_arg(b, expr, ec)?];
            if let Some(what) = trim_what {
                args.push(bind_arg(b, what, ec)?);
            } else if let Some(chars) = trim_characters {
                match chars.as_slice() {
                    [] => {}
                    [one] => args.push(bind_arg(b, one, ec)?),
                    _ => return Err(diag::syntax("syntax error", pos)),
                }
            }
            pg_call(b, name, args, pos, ec).map(mark_sql_normalize)
        }
        Expr::IsNormalized { expr, form, negated } => {
            let omitted = form.is_none();
            let form = form.as_ref().map_or_else(|| "NFC".to_string(), |f| f.to_string());
            let args = vec![
                bind_arg(b, expr, ec)?,
                BoundArg::new(BoundExpr::constant(Datum::text(form), TypeId::of(oids::UNKNOWN)), pos),
            ];
            let mut call = mark_sql_normalize(pg_call(b, "is_normalized", args, pos, ec)?);
            if omitted {
                call = mark_sql_extract(call);
            }
            if !*negated {
                return Ok(call);
            }
            Ok(BoundExpr::new(ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::Not, args: vec![call] })), TypeId::BOOL))
        }
        Expr::Ceil { expr, field } => ceil_floor(b, "ceil", expr, field, pos, ec),
        Expr::Floor { expr, field } => ceil_floor(b, "floor", expr, field, pos, ec),
        _ => Err(PgError::internal("binder: bind_special_syntax called on a non-special expression")),
    }
}

// ---------------------------------------------------------------------------------------------
// Private helpers
// ---------------------------------------------------------------------------------------------

/// Flags of the aggregate-only decorations of one call (checked for non-aggregates).
struct CallFlags {
    distinct: bool,
    order_by: bool,
}

/// Is this argument the parser's `VARIADIC` marker (`crate::parser::VARIADIC_MARKER`)?
pub(super) fn is_variadic_marker(a: &FunctionArg) -> bool {
    variadic_marker(a).is_some()
}

fn variadic_marker(a: &FunctionArg) -> Option<&sqlparser::ast::Ident> {
    let id = match a {
        FunctionArg::Named { name, .. } => Some(name),
        FunctionArg::ExprNamed { name: Expr::Identifier(id), .. } => Some(id),
        _ => None,
    };
    id.filter(|i| i.quote_style == Some('"') && i.value.starts_with(crate::parser::VARIADIC_MARKER))
}

/// The parameter that a `VARIADIC name => expr` argument names.
pub(super) fn variadic_arg_name(a: &FunctionArg) -> Option<sqlparser::ast::Ident> {
    variadic_marker(a).and_then(crate::parser::variadic_name)
}

/// Note that a call names parameter `id`, which it may do once.
pub(super) fn add_arg_name(b: &mut Binder, names: &[Option<String>], id: &sqlparser::ast::Ident) -> Result<Option<String>> {
    let n = b.ident(id);
    if names.iter().any(|x| x.as_deref() == Some(n.as_str())) {
        return Err(diag::syntax(format!("argument name \"{n}\" used more than once"), b.pos_span(id.span)));
    }
    Ok(Some(n))
}

/// Does the call use the VARIADIC keyword (`f(a, VARIADIC arr)`)? PG grammar allows it only as the
/// last argument, so a marker anywhere else is a syntax error.
pub(super) fn variadic_call(f: &Function, pos: Option<u32>) -> Result<bool> {
    let FunctionArguments::List(list) = &f.args else {
        return Ok(false);
    };
    let marks: Vec<usize> = list.args.iter().enumerate().filter(|(_, a)| is_variadic_marker(a)).map(|(i, _)| i).collect();
    match marks.as_slice() {
        [] => Ok(false),
        [i] if *i + 1 == list.args.len() => Ok(true),
        _ => Err(diag::syntax("syntax error", pos)),
    }
}

fn call_flags(f: &Function, pos: Option<u32>) -> Result<CallFlags> {
    let mut flags = CallFlags { distinct: false, order_by: false };
    if let FunctionArguments::List(list) = &f.args {
        flags.distinct = list.duplicate_treatment == Some(DuplicateTreatment::Distinct);
        for c in &list.clauses {
            match c {
                FunctionArgumentClause::OrderBy(_) => flags.order_by = true,
                FunctionArgumentClause::IgnoreOrRespectNulls(_) => {}
                _ => return Err(diag::syntax("syntax error", pos)),
            }
        }
    }
    Ok(flags)
}

/// `f(*)`: the single wildcard argument.
fn is_star_call(f: &Function) -> bool {
    match &f.args {
        FunctionArguments::List(list) => {
            list.duplicate_treatment.is_none()
                && list.clauses.is_empty()
                && matches!(list.args.as_slice(), [FunctionArg::Unnamed(FunctionArgExpr::Wildcard)])
        }
        _ => false,
    }
}

/// Whether the call has any argument at all.
fn has_args(f: &Function) -> bool {
    match &f.args {
        FunctionArguments::None => false,
        FunctionArguments::List(list) => !list.args.is_empty(),
        FunctionArguments::Subquery(_) => true,
    }
}

/// The plain positional expressions of a call (for the special forms that take a fixed argument
/// list). Named arguments, `*`, DISTINCT and ORDER BY inside the call are syntax errors.
fn plain_exprs(f: &Function, pos: Option<u32>) -> Result<Vec<Cow<'_, Expr>>> {
    let list = match &f.args {
        FunctionArguments::None => return Ok(Vec::new()),
        FunctionArguments::Subquery(_) => return Err(diag::syntax("syntax error", pos)),
        FunctionArguments::List(list) => list,
    };
    if list.duplicate_treatment.is_some() || !list.clauses.is_empty() || !f.within_group.is_empty() {
        return Err(diag::syntax("syntax error", pos));
    }
    let mut out = Vec::with_capacity(list.args.len());
    for a in &list.args {
        match a {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => out.push(Cow::Borrowed(e)),
            FunctionArg::Unnamed(FunctionArgExpr::QualifiedWildcard(row)) => {
                out.push(Cow::Owned(Expr::QualifiedWildcard(row.clone(), AttachedToken::empty())));
            }
            _ => return Err(diag::syntax("syntax error", pos)),
        }
    }
    Ok(out)
}

fn refs<'e>(exprs: &'e [Cow<'_, Expr>]) -> Vec<&'e Expr> {
    exprs.iter().map(Cow::as_ref).collect()
}

/// `t.*` as a call argument: the whole-row reference to `t` (PG `transformColumnRef`, `A_Star` after
/// a relation name). An unknown `t` reports the PG missing-FROM-entry error.
pub(super) fn whole_row_arg(b: &mut Binder, name: &ObjectName) -> Result<BoundArg> {
    let q = b.qual(name)?;
    if q.catalog.is_none() && q.schema.is_none() {
        // `rec.*` names a PL/pgSQL row or record variable's whole row before any FROM item (PG
        // `plpgsql_post_column_ref`).
        // The FROM whole-row lookup is the hook's column side, so the configured conflict policy sees both.
        let var = super::plhook::resolve_with_hook(b.src, std::slice::from_ref(&q.name), "*", q.pos, || {
            Ok(scope::whole_row_qualified(b, None, &q.name, q.pos)?.map(|row| row.expr))
        })?;
        if let Some(e) = var {
            return Ok(BoundArg::new(e, q.pos));
        }
    }
    if let Some(cat) = &q.catalog
        && cat != &b.ctx.session.database {
            return Err(diag::cross_database(&format!("{cat}.{}.*", q.display()), q.pos));
        }
    // `f.p.*` names the parameter `p` of the routine `f` (PG `sql_fn_post_column_ref`): its whole value.
    // That hook runs only when the FROM lookup of `schema.name.*` finds nothing, so the FROM whole row is
    // the hook's column side and wins. PG 18.7 also allows a 3-part `current_db.schema.t.*`.
    let whole = match q.schema.clone() {
        Some(routine) if q.catalog.is_none() => super::plhook::resolve_with_hook(b.src, &[routine], &q.name, q.pos, || {
            Ok(scope::whole_row_qualified(b, q.schema_str(), &q.name, q.pos)?.map(|row| row.expr))
        })?,
        _ => scope::whole_row_qualified(b, q.schema_str(), &q.name, q.pos)?.map(|row| row.expr),
    };
    if let Some(e) = whole {
        return Ok(BoundArg::new(e, q.pos));
    }
    let mut local = q;
    local.catalog = None;
    let _ = scope::expand_star(b, Some(&local), local.pos)?;
    Err(PgError::internal("whole-row reference resolution mismatch"))
}

/// `ROW(..)`: like [`plain_exprs`], but `t.*` arguments expand to the columns of `t`
/// (PG `transformExpressionList` expands `A_Star` references for a row constructor).
fn bind_row_call(b: &mut Binder, f: &Function, pos: Option<u32>, ec: ExprCtx) -> Result<BoundExpr> {
    let fields = bind_row_call_fields(b, f, pos, ec)?;
    expr_misc::row_from_args(b, fields)
}

/// Fields of a row constructor written as `(a, b)` or `ROW(...)`; `None` for any other expression.
pub(super) fn bind_row_fields(b: &mut Binder, e: &Expr, ec: ExprCtx) -> Result<Option<Vec<BoundArg>>> {
    match e {
        Expr::Tuple(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(bind_arg(b, item, ec)?);
            }
            Ok(Some(out))
        }
        Expr::Function(f) if is_row_keyword(f) => {
            let pos = b.pos(e);
            bind_row_call_fields(b, f, pos, ec).map(Some)
        }
        _ => Ok(None),
    }
}

/// Is `f` the `ROW(...)` constructor (the unquoted keyword, not a function named "row")?
pub(super) fn is_row_keyword(f: &Function) -> bool {
    match f.name.0.as_slice() {
        [sqlparser::ast::ObjectNamePart::Identifier(id)] => id.quote_style.is_none() && id.value.eq_ignore_ascii_case("row"),
        _ => false,
    }
}

fn bind_row_call_fields(b: &mut Binder, f: &Function, pos: Option<u32>, ec: ExprCtx) -> Result<Vec<BoundArg>> {
    let list = match &f.args {
        FunctionArguments::None => return Ok(Vec::new()),
        FunctionArguments::Subquery(_) => return Err(diag::syntax("syntax error", pos)),
        FunctionArguments::List(list) => list,
    };
    if list.duplicate_treatment.is_some() || !list.clauses.is_empty() || !f.within_group.is_empty() {
        return Err(diag::syntax("syntax error", pos));
    }
    let mut out: Vec<BoundArg> = Vec::with_capacity(list.args.len());
    for a in &list.args {
        match a {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => out.push(bind_arg(b, e, ec)?),
            FunctionArg::Unnamed(FunctionArgExpr::QualifiedWildcard(name)) => {
                let apos = b.qual(name)?.pos;
                let kind = SelectItemQualifiedWildcardKind::ObjectName(name.clone());
                for (_, e) in target::bind_qualified_star(b, &kind, ec, apos)? {
                    out.push(BoundArg::new(e, apos));
                }
            }
            _ => return Err(diag::syntax("syntax error", pos)),
        }
    }
    Ok(out)
}

/// Where PostgreSQL's parser gives up on `position(..)` without `IN`: the first comma of the call, or
/// its closing parenthesis.
fn position_syntax_error(b: &Binder, pos: Option<u32>) -> PgError {
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, b.src.text()).tokenize_with_location().unwrap_or_default();
    let mut depth = 0usize;
    for t in tokens.iter().skip_while(|t| b.src.char_pos(t.span.start) < pos) {
        let near = match t.token {
            Token::LParen => {
                depth += 1;
                continue;
            }
            Token::RParen if depth > 1 => {
                depth -= 1;
                continue;
            }
            Token::RParen => ")",
            Token::Comma if depth == 1 => ",",
            _ => continue,
        };
        return diag::syntax_error_near(near, b.src.char_pos(t.span.start));
    }
    diag::syntax_error_near(")", pos)
}

/// Special names handled without function lookup (module docs step 2). `None` when `name` is an
/// ordinary function name.
fn bind_special_function(b: &mut Binder, name: &str, f: &Function, pos: Option<u32>, ec: ExprCtx) -> Result<Option<BoundExpr>> {
    let e = match name {
        // POSITION has only its `x IN y` form: the grammar refuses a plain argument list.
        "position" if matches!(f.name.0.as_slice(), [part] if part.as_ident().is_some_and(|i| i.quote_style.is_none())) => {
            return Err(position_syntax_error(b, pos));
        }
        "coalesce" => {
            let exprs = plain_exprs(f, pos)?;
            expr_misc::bind_coalesce(b, &refs(&exprs), pos, ec)?
        }
        "greatest" | "least" => {
            let exprs = plain_exprs(f, pos)?;
            expr_misc::bind_minmax(b, name == "greatest", &refs(&exprs), pos, ec)?
        }
        "nullif" => {
            let exprs = plain_exprs(f, pos)?;
            expr_misc::bind_nullif(b, &refs(&exprs), pos, ec)?
        }
        "current_date" | "current_time" | "current_timestamp" | "localtime" | "localtimestamp" => {
            let op = match name {
                "current_date" => SqlValueOp::CurrentDate,
                "current_time" => SqlValueOp::CurrentTime,
                "current_timestamp" => SqlValueOp::CurrentTimestamp,
                "localtime" => SqlValueOp::LocalTime,
                _ => SqlValueOp::LocalTimestamp,
            };
            let precision = if name == "current_date" {
                if has_args(f) {
                    return Err(diag::syntax("syntax error", pos));
                }
                None
            } else {
                sql_value_precision(f, pos)?
            };
            bind_sql_value_function(b, op, precision, pos)?
        }
        "current_role" | "current_user" | "session_user" | "user" | "current_catalog" | "current_schema" => {
            let op = match name {
                "current_role" => SqlValueOp::CurrentRole,
                "current_user" => SqlValueOp::CurrentUser,
                "session_user" => SqlValueOp::SessionUser,
                "user" => SqlValueOp::User,
                "current_catalog" => SqlValueOp::CurrentCatalog,
                _ => SqlValueOp::CurrentSchema,
            };
            if has_args(f) {
                return Err(diag::syntax("syntax error", pos));
            }
            bind_sql_value_function(b, op, None, pos)?
        }
        // `COLLATION FOR (expr)` reaches here as the call `pg_collation_for(expr)` (parser::collation_for_as_function).
        "pg_collation_for" => {
            let exprs = plain_exprs(f, pos)?;
            let [arg] = exprs.as_slice() else {
                return Err(diag::syntax("syntax error", pos));
            };
            expr_misc::bind_collation_for(b, arg, ec)?
        }
        "grouping" => expr_agg::bind_grouping(b, f, ec)?,
        "merge_action" => super::merge::bind_merge_action(b, f, pos)?,
        "row" => bind_row_call(b, f, pos, ec)?,
        "array" => match &f.args {
            FunctionArguments::Subquery(q) => expr_sublink::bind_array_subquery(b, q, pos, ec)?,
            _ => return Ok(None),
        },
        _ => return Ok(None),
    };
    Ok(Some(e))
}

/// Precision argument of `CURRENT_TIME(n)` & co.: exactly one unsigned integer literal.
fn sql_value_precision(f: &Function, pos: Option<u32>) -> Result<Option<i32>> {
    let list = match &f.args {
        FunctionArguments::None => return Ok(None),
        FunctionArguments::List(list) => list,
        FunctionArguments::Subquery(_) => return Err(diag::syntax("syntax error", pos)),
    };
    let [arg] = list.args.as_slice() else {
        return Err(diag::syntax("syntax error", pos));
    };
    let FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(v))) = arg else {
        return Err(diag::syntax("syntax error", pos));
    };
    let Value::Number(text, _) = &v.value else {
        return Err(diag::syntax("syntax error", pos));
    };
    let n: i64 = text.parse().map_err(|_| diag::syntax("syntax error", pos))?;
    Ok(Some(n.clamp(i32::MIN as i64, i32::MAX as i64) as i32))
}

/// PG `anytime_typmod_check` / `anytimestamp_typmod_check` (date.c, timestamp.c): negative is an
/// error, above the maximum is a WARNING and clamps.
fn anytime_typmod(b: &mut Binder, kind: &str, istz: bool, typmod: i32, pos: Option<u32>) -> Result<i32> {
    let suffix = if istz { " WITH TIME ZONE" } else { "" };
    if typmod < 0 {
        return Err(diag::invalid_parameter_value(
            format!("{kind}({typmod}){suffix} precision must not be negative"),
            pos,
        ));
    }
    if typmod > MAX_TIME_PRECISION {
        b.notice(
            PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("{kind}({typmod}){suffix} precision reduced to maximum allowed, {MAX_TIME_PRECISION}"),
            )
            .with_severity(Severity::Warning),
        );
        return Ok(MAX_TIME_PRECISION);
    }
    Ok(typmod)
}

/// The `EXTRACT` field as PG's lower-case text constant.
fn extract_field_name(field: &DateTimeField) -> String {
    match field {
        DateTimeField::Custom(id) => id.value.to_lowercase(),
        DateTimeField::Week(_) => "week".to_string(),
        DateTimeField::Millenium | DateTimeField::Millennium => "millennium".to_string(),
        other => other.to_string().to_lowercase(),
    }
}

/// `CEIL(x)` / `FLOOR(x)` and the scale form `CEIL(x, s)` (which is not PG and fails to resolve).
fn ceil_floor(b: &mut Binder, name: &str, expr: &Expr, field: &CeilFloorKind, pos: Option<u32>, ec: ExprCtx) -> Result<BoundExpr> {
    let mut args = vec![bind_arg(b, expr, ec)?];
    match field {
        CeilFloorKind::DateTimeField(DateTimeField::NoDateTime) => {}
        CeilFloorKind::DateTimeField(_) => return Err(diag::syntax("syntax error", pos)),
        CeilFloorKind::Scale(v) => args.push(bind_arg(b, &Expr::Value(v.clone()), ec)?),
    }
    // CEIL and FLOOR are ordinary function names in PG's grammar: no `pg_catalog` is implied.
    let pos = call_keyword_pos(b.src, expr).or(pos);
    let n = args.len();
    resolve_and_build_call(b, None, name, args, vec![None; n], false, pos, ec)
}

/// Named/positional argument binding of a call (module docs step 3). WITHIN GROUP sort keys are
/// appended after the explicit arguments, as PG's `ParseFuncOrColumn` does (`fargs` = direct
/// arguments ++ WITHIN GROUP expressions).
fn bind_call_args(b: &mut Binder, f: &Function, ec: ExprCtx, pos: Option<u32>) -> Result<(Vec<BoundArg>, Vec<Option<String>>)> {
    let mut args: Vec<BoundArg> = Vec::new();
    let mut names: Vec<Option<String>> = Vec::new();
    match &f.args {
        FunctionArguments::None => {}
        FunctionArguments::Subquery(_) => return Err(diag::syntax("syntax error", pos)),
        FunctionArguments::List(list) => {
            let mut seen_named = false;
            for a in &list.args {
                if is_variadic_marker(a) {
                    // The last argument, with or without a name; the variadic flag itself comes from
                    // `variadic_call`.
                    let (FunctionArg::Named { arg: FunctionArgExpr::Expr(e), .. }
                    | FunctionArg::ExprNamed { arg: FunctionArgExpr::Expr(e), .. }) = a
                    else {
                        return Err(diag::syntax("syntax error", pos));
                    };
                    let name = match variadic_arg_name(a) {
                        Some(id) => add_arg_name(b, &names, &id)?,
                        None if seen_named => {
                            return Err(diag::syntax("positional argument cannot follow named argument", super::ddl_function::variadic_pos(b, e)));
                        }
                        None => None,
                    };
                    args.push(bind_arg(b, e, ec)?);
                    names.push(name);
                    continue;
                }
                match a {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => {
                        if seen_named {
                            return Err(diag::syntax("positional argument cannot follow named argument", b.pos(e)));
                        }
                        let arg = bind_arg(b, e, ec)?;
                        args.push(arg);
                        names.push(None);
                    }
                    FunctionArg::Unnamed(FunctionArgExpr::QualifiedWildcard(name)) => {
                        if seen_named {
                            return Err(diag::syntax("positional argument cannot follow named argument", pos));
                        }
                        let arg = whole_row_arg(b, name)?;
                        args.push(arg);
                        names.push(None);
                    }
                    FunctionArg::Named { name, arg: FunctionArgExpr::Expr(e), .. } => {
                        seen_named = true;
                        let name = add_arg_name(b, &names, name)?;
                        let arg = bind_arg(b, e, ec)?;
                        args.push(arg);
                        names.push(name);
                    }
                    FunctionArg::ExprNamed { name: Expr::Identifier(id), arg: FunctionArgExpr::Expr(e), .. } => {
                        seen_named = true;
                        let name = add_arg_name(b, &names, id)?;
                        let arg = bind_arg(b, e, ec)?;
                        args.push(arg);
                        names.push(name);
                    }
                    _ => return Err(diag::syntax("syntax error", pos)),
                }
            }
        }
    }
    for ob in &f.within_group {
        let arg = bind_arg(b, &ob.expr, ec)?;
        args.push(arg);
        names.push(None);
    }
    Ok((args, names))
}

/// Explicit collation of a call argument (PG `COLLATE_EXPLICIT` strength): the `COLLATE` clause
/// itself. Explicit collations flowing out of other operators and functions are not tracked yet.
pub(super) fn explicit_collation(e: &BoundExpr) -> Option<Oid> {
    match &e.kind {
        ExprKind::Collate(c) => Some(c.collation),
        _ => None,
    }
}

/// PG `merge_collation_state` over the arguments of one call: two different explicit collations
/// conflict (42P21 `collation mismatch between explicit collations "a" and "b"`), reported at the
/// `COLLATE` clause of the second one.
fn check_argument_collations(b: &Binder, f: &Function, args: &[BoundArg]) -> Result<()> {
    let mut first: Option<Oid> = None;
    for (i, arg) in args.iter().enumerate() {
        let Some(coll) = explicit_collation(&arg.expr) else {
            continue;
        };
        let Some(prev) = first else {
            first = Some(coll);
            continue;
        };
        if prev == coll {
            continue;
        }
        let msg = format!(
            "collation mismatch between explicit collations \"{}\" and \"{}\"",
            collation_name(b, prev)?,
            collation_name(b, coll)?
        );
        let pos = collate_clause_pos(b, f, i).or(arg.pos);
        return Err(diag::with_position(PgError::new(SqlState::COLLATION_MISMATCH, msg), pos));
    }
    Ok(())
}

/// Name of a collation for diagnostics (PG `get_collation_name`).
pub(super) fn collation_name(b: &Binder, oid: Oid) -> Result<String> {
    let info = b.env.collation_info(oid);
    info.map(|c| c.name).ok_or_else(|| PgError::internal(format!("cache lookup failed for collation {oid}")))
}

/// Position of the `COLLATE` clause of call argument `index`, when that argument is written
/// `expr COLLATE name` (arguments past the positional list, such as WITHIN GROUP keys, have none).
fn collate_clause_pos(b: &Binder, f: &Function, index: usize) -> Option<u32> {
    let FunctionArguments::List(list) = &f.args else {
        return None;
    };
    let arg = list.args.get(index)?;
    let e = match arg {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => e,
        FunctionArg::Named { arg: FunctionArgExpr::Expr(e), .. } => e,
        FunctionArg::ExprNamed { arg: FunctionArgExpr::Expr(e), .. } => e,
        _ => return None,
    };
    let mut inner: &Expr = e;
    while let Expr::Nested(x) = inner {
        inner = &**x;
    }
    match inner {
        Expr::Collate { expr, .. } => collate_keyword_pos(b.src, expr),
        _ => None,
    }
}

/// Overload resolution against an already listed candidate set.
fn resolve_with(
    b: &Binder,
    cands: &[FuncCandidate],
    name: &str,
    arg_types: Vec<Oid>,
    arg_names: Vec<Option<String>>,
    variadic_kw: bool,
    pos: Option<u32>,
) -> Result<ResolvedFunc> {
    let call = FuncCall { name: name.to_string(), arg_types, arg_names, variadic_keyword: variadic_kw };
    let found = func::resolve_function(b.env, &call, cands).map_err(|e| {
        // PG `enforce_generic_type_consistency` reports no error position.
        if e.sqlstate == SqlState::DATATYPE_MISMATCH { e } else { diag::with_position(e, pos) }
    })?;
    // A call in a query, unlike the lookup of a support function by declared types, needs the element
    // type of an `anyarray` value.
    if call.arg_types.contains(&oids::ANYARRAY) && found.ndefaults_used == 0 && found.nvariadic == 0
        && let Some(cand) = cands.iter().find(|c| c.oid == found.oid) {
            // Named arguments: the declared types by call position.
            let mut declared = cand.arg_types.clone();
            for (param, arg) in found.arg_order.iter().enumerate() {
                if let (Some(slot), Some(t)) = (declared.get_mut(*arg), cand.arg_types.get(param)) {
                    *slot = *t;
                }
            }
            polymorphic::check_pseudo_anyarray_input(&call.arg_types, &declared, cand.ret)?;
        }
    Ok(found)
}

/// `pg_catalog.<name>(args)` through [`resolve_and_build_call`].
fn pg_call(b: &mut Binder, name: &str, args: Vec<BoundArg>, pos: Option<u32>, ec: ExprCtx) -> Result<BoundExpr> {
    let n = args.len();
    resolve_and_build_call(b, Some(PG_CATALOG), name, args, vec![None; n], false, pos, ec)
}

/// PG `FuncNameAsType` cast call `type(arg)`: when the name is a type and a cast path exists in
/// the explicit context. `Ok(None)` leaves ordinary function resolution to the caller.
fn function_style_cast(b: &mut Binder, schema: Option<&str>, name: &str, arg: &BoundArg) -> Result<Option<BoundExpr>> {
    let Some(oid) = b.env.lookup_cast_type(schema, name)? else {
        return Ok(None);
    };
    let source = arg.ty().oid;
    // PostgreSQL's func_get_detail excludes row-to-string I/O paths. Check the
    // resolved pathway so a declared cast with another method keeps its behavior.
    if registry::type_category(b.env, oid) == b'S'
        && (source == oids::RECORD || b.env.type_info(source).is_some_and(|ty| ty.typtype == b'c'))
        && matches!(find_cast(b.env, source, oid, CastContext::Explicit)?, Some(CastPathway::ViaIo))
    {
        return Ok(None);
    }
    coerce::try_coerce(b, arg, TypeId::of(oid), CastContext::Explicit, CoercionForm::ExplicitCall)
}

/// PG `ParseComplexProjection` (`ParseFuncOrColumn`): when no function matches `name(x)` and `x` is a composite
/// value with a field called `name`, the call is the field selection `x.name` (function notation). `None` for any
/// other shape, or when the composite has no such field, so the caller keeps the undefined-function error.
fn complex_projection(
    b: &mut Binder,
    f: &Function,
    args: &[BoundArg],
    names: &[Option<String>],
    name: &str,
    pos: Option<u32>,
) -> Result<Option<BoundExpr>> {
    let [arg] = args else { return Ok(None) };
    if names.iter().any(|n| n.is_some()) || is_star_call(f) || f.over.is_some() || f.filter.is_some() {
        return Ok(None);
    }
    if !f.within_group.is_empty() {
        return Ok(None);
    }
    if let FunctionArguments::List(list) = &f.args
        && (list.duplicate_treatment == Some(DuplicateTreatment::Distinct) || !list.clauses.is_empty()) {
            return Ok(None);
        }
    let composite = matches!(arg.expr.kind, crate::ir::ExprKind::Row(_)) || {
        let base = registry::base_type(b.env, arg.expr.ty.oid);
        b.env.type_info(base).is_some_and(|t| t.is_composite())
    };
    if !composite {
        return Ok(None);
    }
    let field = sqlparser::ast::Ident::with_quote('"', name);
    match super::expr_misc::select_field(b, arg.expr.clone(), &field, arg.pos.or(pos)) {
        Ok(e) => Ok(Some(e)),
        Err(e) if e.sqlstate == SqlState::UNDEFINED_COLUMN => Ok(None),
        Err(e) => Err(e),
    }
}

/// PG `ParseFuncOrColumn`: an undefined aggregate call with more than one ORDER BY item is a
/// misplaced ORDER BY (`string_agg(k ORDER BY k, ',')`), reported with its own HINT.
/// PG reports `VARIADIC argument must be an array` at the argument that is not an array (the one
/// after `VARIADIC`, which is the last argument of the call).
fn variadic_array_error(b: &Binder, e: PgError, f: &Function) -> PgError {
    if e.message != func::VARIADIC_NOT_ARRAY {
        return e;
    }
    let FunctionArguments::List(list) = &f.args else {
        return e;
    };
    let pos = list.args.last().and_then(|a| {
        let arg = match a {
            FunctionArg::Named { arg, .. } | FunctionArg::ExprNamed { arg, .. } | FunctionArg::Unnamed(arg) => arg,
        };
        match arg {
            FunctionArgExpr::Expr(x) => b.pos(x),
            _ => None,
        }
    });
    diag::with_position(e, pos)
}

fn misplaced_order_by(e: PgError, f: &Function) -> PgError {
    let FunctionArguments::List(list) = &f.args else {
        return e;
    };
    let order_items: usize = list
        .clauses
        .iter()
        .map(|c| match c {
            FunctionArgumentClause::OrderBy(items) => items.len(),
            _ => 0,
        })
        .sum();
    if e.sqlstate == SqlState::UNDEFINED_FUNCTION && order_items > 1 && f.within_group.is_empty() {
        return e.with_hint(
            "No aggregate function matches the given name and argument types. Perhaps you misplaced ORDER BY; ORDER BY must appear after all regular arguments of the aggregate.",
        );
    }
    e
}

/// A set in a function of FROM can only be that function itself (PG `transformRangeFunction`).
fn reject_nested_from_srf(b: &Binder, args: &[BoundArg], ec: ExprCtx) -> Result<()> {
    if matches!(ec.clause, ExprClause::FunctionInFrom) && args.iter().any(|a| a.expr.contains_srf()) {
        let msg = "set-returning functions must appear at top level of FROM";
        return Err(diag::with_position(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, msg), b.last_srf_pos));
    }
    Ok(())
}

/// PG `check_srf_call_placement` for a call that returns a set.
fn check_srf_placement(b: &mut Binder, retset: bool, ec: ExprCtx, pos: Option<u32>) -> Result<()> {
    if !retset {
        return Ok(());
    }
    b.last_srf_pos = pos;
    if b.agg_depth > 0 {
        return Err(diag::with_position(
            PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "aggregate function calls cannot contain set-returning function calls",
            )
            .with_hint("You might be able to move the set-returning function into a LATERAL FROM item."),
            pos,
        ));
    }
    if ec.clause == ExprClause::FunctionInFrom {
        return Ok(());
    }
    if !ec.srf_ok {
        return Err(diag::srf_not_allowed(ec.clause, pos));
    }
    if let Ok(scope) = b.scope_mut() {
        scope.has_target_srfs = true;
    }
    Ok(())
}

/// 42809 wrong-kind error with the position of the call.
fn wrong_kind(msg: String, pos: Option<u32>) -> PgError {
    diag::with_position(PgError::new(SqlState::WRONG_OBJECT_TYPE, msg), pos)
}

/// Take the coerced argument at `i` (each call argument is used exactly once).
fn take_arg(v: &mut [Option<BoundExpr>], i: usize) -> Result<BoundExpr> {
    v.get_mut(i)
        .and_then(|s| s.take())
        .ok_or_else(|| PgError::internal("binder: function argument used twice or missing"))
}

/// Bind one default expression text in an empty scope (no column references are possible).
fn bind_default(b: &mut Binder, stored: &StoredExpr) -> Result<BoundExpr> {
    let expr = crate::parser::parse_expr_text(&stored.sql)?;
    let _names = b.env.enter_stored(&stored.sql, &stored.depends_on);
    let _casts = b.env.enter_stored_casts(stored);
    b.in_stored_text(|b| bind_expr(b, &expr, ExprCtx::column_default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_keyword_position_precedes_the_argument() {
        use crate::source::SourceMap;
        use sqlparser::dialect::PostgreSqlDialect;
        use sqlparser::parser::Parser;

        for (sql, want) in [("substring( B'1011')", 1), ("substr(x)", 1), ("substring((x))", 1)] {
            let src = SourceMap::new(sql);
            let parsed = Parser::new(&PostgreSqlDialect {})
                .try_with_sql(sql)
                .and_then(|mut p| p.parse_expr())
                .expect("test expression parses");
            match parsed {
                Expr::Substring { expr, .. } => assert_eq!(call_keyword_pos(&src, &expr), Some(want), "{sql}"),
                _ => unreachable!("test input is a SUBSTRING call"),
            }
        }
    }

    #[test]
    fn record_to_string_io_requires_cast_syntax() -> Result<()> {
        use crate::binder::context::{BindContext, BindSession};
        use pgarbor_catalog::testing;

        let (_kv, env) = testing::bootstrapped()?;
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: Default::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };

        let call = crate::parse_one("SELECT text(ROW(3,4))")?;
        let err = crate::bind(&call, &ctx).err().expect("record-to-text call should fail");
        assert_eq!(err.sqlstate, SqlState::UNDEFINED_FUNCTION);

        let cast = crate::parse_one("SELECT CAST(ROW(3,4) AS text)")?;
        crate::bind(&cast, &ctx)?;
        Ok(())
    }

    #[test]
    fn defaults_split_at_top_level_only() {
        assert!(split_defaults("").is_empty());
        assert_eq!(split_defaults("0, 0, 0, 0, 0, 0, 0.0"), vec!["0", "0", "0", "0", "0", "0", "0.0"]);
        assert_eq!(split_defaults("'{}'::jsonb, false"), vec!["'{}'::jsonb", "false"]);
        assert_eq!(split_defaults("'a,b'::text, ARRAY[1,2]"), vec!["'a,b'::text", "ARRAY[1,2]"]);
        assert_eq!(split_defaults("'it''s, ok'::text"), vec!["'it''s, ok'::text"]);
        assert_eq!(split_defaults("true, 'use_json_null'::text"), vec!["true", "'use_json_null'::text"]);
    }

    #[test]
    fn extract_fields_are_lower_case_text() {
        assert_eq!(extract_field_name(&DateTimeField::Year), "year");
        assert_eq!(extract_field_name(&DateTimeField::Epoch), "epoch");
        assert_eq!(extract_field_name(&DateTimeField::Millenium), "millennium");
        assert_eq!(extract_field_name(&DateTimeField::Custom(sqlparser::ast::Ident::new("Quarter"))), "quarter");
    }

    #[test]
    fn take_arg_is_single_use() {
        let mut v: Vec<Option<BoundExpr>> = vec![Some(BoundExpr::bool_const(true))];
        assert!(take_arg(&mut v, 0).is_ok());
        assert!(take_arg(&mut v, 0).is_err());
        assert!(take_arg(&mut v, 5).is_err());
    }

    #[test]
    fn whole_row_arg_cross_database_includes_star() {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let ctx = crate::binder::BindContext {
            env: &env,
            session: crate::binder::BindSession { database: "postgres".to_string() },
            io_config: pgarbor_types::context::IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let stmt = crate::parse_one("SELECT pg_typeof(otherdb.s.t.*)").expect("parses");
        let err = crate::bind(&stmt, &ctx).expect_err("must reject cross-database reference");
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(err.message, "cross-database references are not implemented: otherdb.s.t.*");
    }

    #[test]
    fn variadic_window_function_call_binds() -> Result<()> {
        use crate::binder::context::{BindContext, BindSession};
        use crate::ir::{BoundStatement, ExprKind, QueryBody};
        use pgarbor_catalog::builtin::{BOOTSTRAP_SUPERUSER, PUBLIC_NAMESPACE};
        use pgarbor_catalog::model::{ArgMode, CatalogObject, FuncArg, FuncKind, FuncVolatility, Function};
        use pgarbor_catalog::testing;

        let (mut kv, env) = testing::bootstrapped()?;
        let mut func_oid = 0;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            func_oid = t.new_oid()?;
            t.put(CatalogObject::Function(Function {
                oid: func_oid,
                name: "win_var".to_string(),
                namespace: PUBLIC_NAMESPACE,
                owner: BOOTSTRAP_SUPERUSER,
                kind: FuncKind::Window,
                language: 12,
                args: vec![FuncArg {
                    name: "xs".to_string(),
                    type_oid: oids::INT4_ARRAY,
                    mode: ArgMode::Variadic,
                    default: None,
                }],
                ret: oids::INT4,
                retset: false,
                volatility: FuncVolatility::Immutable,
                strict: false,
                security_definer: false,
                leakproof: false,
                parallel: b'u',
                cost: 100.0,
                rows: 0.0,
                support: 0,
                body: String::new(),
                probin: None,
                sql_body: None,
                extensions: Vec::new(),
                config: Vec::new(),
                acl: None,
                depends_on: Vec::new(),
            }))?;
            Ok(())
        })?;
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: Default::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let stmt = crate::parse_one("SELECT public.win_var(VARIADIC ARRAY[1, 2]) OVER ()")?;
        let BoundStatement::Query(q) = crate::bind(&stmt, &ctx)?.statement else {
            panic!("expected Query");
        };
        let QueryBody::Select(sel) = q.body else {
            panic!("expected Select");
        };
        let ExprKind::WindowFunc(wf) = &sel.target_list[0].expr.kind else {
            panic!("expected WindowFunc");
        };
        assert_eq!(wf.func, func_oid);
        assert_eq!(wf.args.len(), 1);
        assert_eq!(wf.args[0].ty.oid, oids::INT4_ARRAY);
        Ok(())
    }

    #[test]
    fn coerce_call_args_rejects_short_coerce_to() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let ctx = crate::binder::context::BindContext {
            env: &env,
            session: crate::binder::context::BindSession { database: "postgres".to_string() },
            io_config: Default::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let src = crate::source::SourceMap::new("");
        let mut b = Binder::new(&ctx, &src);
        let resolved = ResolvedFunc {
            oid: 0,
            kind: ProcKind::Function,
            coerce_to: vec![oids::INT4],
            arg_order: vec![0, 1],
            nvariadic: 0,
            ndefaults_used: 0,
            ret: TypeId::INT4,
            retset: false,
        };
        let args = vec![
            BoundArg { expr: BoundExpr::new(ExprKind::Const(Datum::Int4(1)), TypeId::INT4), pos: None },
            BoundArg { expr: BoundExpr::new(ExprKind::Const(Datum::Int4(2)), TypeId::INT4), pos: None },
        ];
        let err = coerce_call_args(&mut b, &resolved, &args)
            .expect_err("short coerce_to must return an error instead of panicking");
        assert_eq!(err.sqlstate, SqlState::INTERNAL_ERROR);
        assert_eq!(err.message, "binder: missing argument coercion target");
        Ok(())
    }

    #[test]
    fn pack_variadic_args_rejects_short_coerce_to() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let ctx = crate::binder::context::BindContext {
            env: &env,
            session: crate::binder::context::BindSession { database: "postgres".to_string() },
            io_config: Default::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let src = crate::source::SourceMap::new("");
        let b = Binder::new(&ctx, &src);
        let resolved = ResolvedFunc {
            oid: 0,
            kind: ProcKind::Function,
            coerce_to: vec![oids::INT4],
            arg_order: vec![0, 1],
            nvariadic: 1,
            ndefaults_used: 0,
            ret: TypeId::INT4,
            retset: false,
        };
        let mut coerced = vec![
            Some(BoundExpr::new(ExprKind::Const(Datum::Int4(1)), TypeId::INT4)),
            Some(BoundExpr::new(ExprKind::Const(Datum::Int4(2)), TypeId::INT4)),
        ];
        let mut slots = vec![None, None];
        let err = pack_variadic_args(&b, &mut coerced, &mut slots, &resolved, 2, 2, Some(3))
            .expect_err("short coerce_to must return an error instead of panicking");
        assert_eq!(err.sqlstate, SqlState::INTERNAL_ERROR);
        assert_eq!(err.message, "binder: missing variadic element coercion target");
        assert!(coerced.iter().all(Option::is_some), "coerced args must stay intact on error");
        assert!(slots.iter().all(Option::is_none), "slots must stay intact on error");
        Ok(())
    }
}
