//! Aggregate and window function calls, GROUPING() (SQL-13, sonnet).
//! PG references: `parse_agg.c` (`transformAggregateCall`, `transformWindowFuncCall`,
//! `check_agglevels_and_constraints`, `check_agg_arguments`, `transformGroupingFunc`),
//! `parse_func.c` (`ParseFuncOrColumn` aggregate branch), `parse_clause.c` (`transformWindowDefinitions`
//! lives in `window.rs`).
//!
//! ## Aggregates
//! Called by `expr_func::bind_function_call` after resolution says `ProcKind::Aggregate` (so the
//! argument types are final). Build [`crate::ir::Aggref`]:
//! * `agg` = proc OID, `name`, `args` coerced to the declared types (`coerce_to`), `star` for
//!   `count(*)` (zero args), `distinct` (`DISTINCT`), `filter` (bound with `ExprCtx::where_()` and
//!   `coerce_to_boolean("FILTER")`), `order_by` (`agg(x ORDER BY y)`; sort operators resolved as in
//!   `order::sort_expr`), `variadic`, `kind` from `catalog_data::builtin_aggregate(oid).kind`.
//! * Ordered-set (`percentile_cont(0.5) WITHIN GROUP (ORDER BY x)`): direct arguments are the call
//!   args, the WITHIN GROUP sort keys are `order_by` and ALSO the aggregated `args`; hypothetical-set
//!   (`rank(1) WITHIN GROUP (ORDER BY x)`) has matching counts (42883 `function rank(integer) does not
//!   exist`...). A normal aggregate with WITHIN GROUP: 42809 `X is not an ordered-set aggregate, so
//!   it cannot have WITHIN GROUP`; an ordered-set aggregate without it: 42809 `WITHIN GROUP is
//!   required for ordered-set aggregate X`. `DISTINCT` + ordered-set: 42809? (PG: `cannot use
//!   DISTINCT with WITHIN GROUP`); `ORDER BY` in a call to an ordered-set aggregate: error.
//! * `count(DISTINCT a, b)`: multi-arg DISTINCT allowed. `ORDER BY` with `DISTINCT`: each ORDER BY
//!   expression must appear in the argument list (42P10 `in an aggregate with DISTINCT, ORDER BY
//!   expressions must appear in argument list`).
//! * **Level** (`agglevelsup`): `min(levels_up of every Column in args and filter)` (outer-only args
//!   make the aggregate belong to the outer query; no columns at all -> level 0). The node is
//!   returned with `levels_up` set; the owning scope (`scopes[len-1-levels_up]`) gets `has_aggs =
//!   true`. Placement checks (`check_agglevels_and_constraints`) use the clause of the OWNING level:
//!   `aggregate functions are not allowed in WHERE` (42803, also GROUP BY, JOIN conditions,
//!   FROM function arguments, LIMIT, DEFAULT, CHECK, index expressions, ...) via
//!   `diag::agg_not_allowed`; `aggregate function calls cannot be nested` (42803) when the
//!   arguments contain an aggregate of the same level (track `Binder::agg_depth`); `aggregate
//!   function calls cannot contain set-returning function calls`; `aggregate function calls cannot
//!   contain window function calls` (42P20).
//! * Aggregates whose argument types need resolution use the normal function machinery so
//!   `sum(int4)` -> `bigint`, `sum(numeric)` -> `numeric`, `count(*)` -> `bigint`, `avg(int)` ->
//!   `numeric`, `string_agg(text,text)`, `array_agg(x)` -> array, `min(text)`, `max(date)`.
//!
//! ## Window functions
//! `f(args) OVER (spec)` / `OVER name`: resolve `f` as a window function OR an aggregate (becomes
//! `WindowFunc { is_agg: true }`). Build [`crate::ir::WindowFunc`]: coerced `args`, `filter`
//! (aggregates only; FILTER on a pure window function: 42809? `FILTER is not implemented for
//! non-aggregate window functions` 0A000), `distinct` (aggregate windows: 0A000 `DISTINCT is not
//! implemented for window functions`), `ignore_nulls` / `RESPECT NULLS`: 0A000 for functions other
//! than lead/lag/first_value/last_value/nth_value (PG 18 supports IGNORE NULLS for exactly those),
//! `window` = index returned by `window::bind_window_spec`. Placement: `window functions are not
//! allowed in WHERE` / GROUP BY / HAVING / JOIN conditions (42P20, `diag::window_not_allowed`);
//! nested: `window function calls cannot be nested` (42P20); inside an aggregate's argument: same
//! rule. Marks `scope.has_windows`. `OVER` is only legal in the SELECT list and ORDER BY of the
//! owning query.
//!
//! ## GROUPING(a, b, ...)
//! Arguments must be grouping expressions of the owning query (42P20 `arguments to GROUPING must
//! be grouping expressions of the associated query level`); at most 31 (54023 `GROUPING must have
//! fewer than 32 arguments`); result type `int4`. GROUP BY is bound AFTER the select list, so the
//! grouping expressions are not known yet. Protocol: this function binds each argument expression,
//! appends it to the owning scope's `QueryScope::pending_grouping` (dedup by equality) and returns
//! `ExprKind::Grouping(GroupingExpr { args })` where `args[i]` is the index of the i-th argument
//! INTO `pending_grouping`. `group::resolve_pending_groupings` (after GROUP BY is bound) rewrites
//! every `Grouping` node of the query block so `args` index `GroupBy::exprs`, raising the 42P20
//! error for an argument that is not a grouping expression.
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::catalog_data::{builtin_aggregate, AggKind};
use pgarbor_types::compare;
use pgarbor_types::oids;
use pgarbor_types::resolve::coerce::select_common_type_at;
use pgarbor_types::resolve::func::ResolvedFunc;
use pgarbor_types::{TypeEnv, TypeId};
use sqlparser::ast::{Function, FunctionArg, FunctionArguments, OrderByExpr};

use super::context::{Binder, BoundArg, ExprCtx};
use crate::diag::{self, ExprClause};
use crate::ir::{Aggref, BoundExpr, ExprKind, SortExpr};

#[path = "expr_agg_helpers.rs"]
mod expr_agg_helpers;
#[path = "expr_agg_window.rs"]
mod expr_agg_window;
#[cfg(test)]
#[path = "expr_agg_tests.rs"]
mod tests;

pub use expr_agg_helpers::aggregate_level;
pub use expr_agg_window::{bind_grouping, bind_window_call};

use expr_agg_helpers::{
    at, bind_filter, bind_sort_key, call_clauses, coerce_arg, distinct_flag, hypothetical_collation_check,
    is_star_call, make_sort, nested_position, positional_count, qualified_name, scan_expr, within_keyword_pos,
    CallClauses, LevelScan,
};
use expr_agg_window::pack_variadic_agg_args;

/// Build an `Aggref` for an already resolved aggregate call (module docs). `f` is the whole call
/// (filter, within group, order by, distinct are read from it); `args` are the bound arguments in call
/// order (after named-argument handling).
///
/// For an ordered-set aggregate `args` holds the direct arguments, optionally followed by the bound
/// WITHIN GROUP keys (one per `f.within_group` item); when the keys are absent they are bound here.
/// `resolved.coerce_to` covers direct arguments then aggregated keys, in that order.
pub fn bind_aggregate(b: &mut Binder, f: &Function, resolved: &ResolvedFunc, args: Vec<BoundArg>, ec: ExprCtx) -> Result<BoundExpr> {
    // Before nested calls in FILTER or ORDER BY set their own.
    let cte_mark = b.agg_cte_mark;
    let pos = b.pos(f);
    let call_name = qualified_name(&f.name);
    let (name, kind) = if let Some(info) = builtin_aggregate(resolved.oid) {
        (info.name.to_string(), info.kind)
    } else {
        resolve_user_agg_meta(b, f, resolved, &args, &call_name, pos)?
    };
    let ordered_set = !matches!(kind, AggKind::Normal);
    let clauses = call_clauses(f, pos)?;
    let distinct = distinct_flag(f);
    let star = is_star_call(f);

    check_agg_syntax(b, f, &clauses, ordered_set, distinct, &call_name, pos)?;
    let variadic_kw = super::expr_func::variadic_call(b, f, pos)?;
    if resolved.nvariadic > 0 && ordered_set {
        return Err(PgError::internal("ordered-set aggregate call with non-any VARIADIC packing"));
    }

    // Sort keys: WITHIN GROUP items for ordered-set aggregates, ORDER BY items otherwise.
    let sort_items: Vec<&OrderByExpr> = if ordered_set { f.within_group.iter().collect() } else { clauses.order_by };

    // Split the bound arguments into direct arguments and (for ordered-set) pre-bound keys.
    let (direct, agg_args, prebound_keys): (Vec<BoundArg>, Vec<BoundArg>, Option<Vec<BoundArg>>) = if ordered_set {
        let nd = positional_count(f);
        let k = sort_items.len();
        let mut direct = args;
        let prebound = if direct.len() == nd + k {
            Some(direct.split_off(nd))
        } else if direct.len() == nd {
            None
        } else {
            return Err(PgError::internal(format!("aggregate {call_name}: argument count does not match the call")));
        };
        (direct, Vec::new(), prebound)
    } else {
        (Vec::new(), args, None)
    };

    let key_ctx = ExprCtx { clause: ExprClause::Other("ORDER BY"), ..ec.inside_aggregate() };
    let key_args: Vec<BoundArg> = match prebound_keys {
        Some(keys) => keys,
        None => {
            let mut keys = Vec::with_capacity(sort_items.len());
            for item in sort_items.iter().copied() {
                keys.push(bind_sort_key(b, item, key_ctx)?);
            }
            keys
        }
    };
    let filter = match clauses.filter {
        Some(e) => Some(bind_filter(b, e)?),
        None => None,
    };

    let unified = unify_hypothetical_args(b, resolved, (kind, &name), &direct, &key_args, &sort_items, pos)?;
    let resolved = unified.as_ref().unwrap_or(resolved);

    // Coercions (PG `transformAggregateCall`: args to the declared types).
    let direct_out = {
        let mut v = Vec::with_capacity(direct.len());
        for (i, a) in direct.iter().enumerate() {
            v.push(coerce_arg(b, resolved, i, a)?);
        }
        v
    };
    let (mut agg_out, key_out): (Vec<BoundExpr>, Vec<BoundExpr>) = if ordered_set {
        let mut keys = Vec::with_capacity(key_args.len());
        for (j, key) in key_args.iter().enumerate() {
            keys.push(coerce_arg(b, resolved, direct.len() + j, key)?);
        }
        (keys.clone(), keys)
    } else {
        let mut aggs = Vec::with_capacity(agg_args.len());
        for (i, a) in agg_args.iter().enumerate() {
            aggs.push(coerce_arg(b, resolved, i, a)?);
        }
        (aggs, key_args.iter().map(|k| k.expr.clone()).collect())
    };

    if distinct {
        check_distinct_order_by(&agg_args, &key_args)?;
    }

    let key_positions: Vec<Option<u32>> = key_args.iter().map(|k| k.pos).collect();
    let mut order_by: Vec<SortExpr> = Vec::with_capacity(sort_items.len());
    for ((item, kpos), expr) in sort_items.iter().copied().zip(key_positions).zip(key_out) {
        order_by.push(make_sort(b, item, expr, kpos)?);
    }

    if distinct {
        check_distinct_sortable(b, &agg_args, &mut agg_out)?;
    }

    // PG `ParseFuncOrColumn`: pack trailing VARIADIC arguments into one ArrayExpr (except VARIADIC "any").
    let packed = if resolved.nvariadic > 0 && !ordered_set {
        pack_variadic_agg_args(b, &mut agg_out, resolved, pos, "aggregate call")?;
        true
    } else {
        false
    };

    let parts = AggParts { agg_out: &agg_out, direct_out: &direct_out, order_by: &order_by, filter: filter.as_ref() };
    let level = check_agg_level_and_placement(b, &parts, cte_mark, ec, pos)?;

    // `array_agg` over anonymous records keeps the element shape in the array type's typmod.
    let ret = match agg_out.first() {
        Some(e) if resolved.ret.oid == oids::RECORD_ARRAY && e.ty.oid == oids::RECORD => {
            TypeId::new(oids::RECORD_ARRAY, e.ty.typmod)
        }
        _ => resolved.ret,
    };
    let aggref = Aggref {
        agg: resolved.oid,
        name,
        args: agg_out,
        direct_args: direct_out,
        kind,
        distinct,
        filter: filter.map(Box::new),
        order_by,
        star,
        variadic: variadic_kw || packed,
        levels_up: level,
    };
    Ok(BoundExpr::new(ExprKind::Aggref(Box::new(aggref)), ret))
}

/// Look up metadata for a user-defined aggregate and validate its argument modes, named-argument
/// usage, and ordered-set/hypothetical direct argument count.
fn resolve_user_agg_meta(
    b: &Binder,
    f: &Function,
    resolved: &ResolvedFunc,
    args: &[BoundArg],
    call_name: &str,
    pos: Option<u32>,
) -> Result<(String, AggKind)> {
    let snapshot = b.env.snapshot();
    let Some(func) = snapshot.function(resolved.oid) else {
        return Err(PgError::internal(format!("cache lookup failed for aggregate {}", resolved.oid)));
    };
    let Some(def) = snapshot.aggregate_def(resolved.oid) else {
        return Err(PgError::internal(format!("cache lookup failed for aggregate {}", resolved.oid)));
    };
    if !func
        .args
        .iter()
        .all(|a| matches!(a.mode, pgarbor_catalog::model::ArgMode::In | pgarbor_catalog::model::ArgMode::Variadic))
    {
        return Err(PgError::internal("aggregate function has non-IN/VARIADIC argument mode"));
    }
    let kind = match def.kind {
        b'o' => AggKind::OrderedSet,
        b'h' => AggKind::Hypothetical,
        _ => AggKind::Normal,
    };
    if matches!(&f.args, FunctionArguments::List(list) if list.args.iter().any(|arg| {
        !matches!(arg, FunctionArg::Unnamed(_)) && !super::expr_func::is_variadic_marker(b, arg)
    })) {
        return Err(at(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "aggregates cannot use named arguments"), pos));
    }
    // parse_func.c: check direct argument count for ordered-set and hypothetical-set calls.
    let direct = positional_count(f);
    let num_agg = f.within_group.len();
    let var_param = func.args.last().filter(|a| a.mode == pgarbor_catalog::model::ArgMode::Variadic);
    let pronargs = func.in_arg_types().len();
    if def.kind != b'n' && !f.within_group.is_empty() {
        let err_types = || -> Vec<String> {
            args.iter()
                .map(|a| pgarbor_types::names::display_name(b.env, a.expr.ty.oid))
                .collect()
        };
        if var_param.is_some() && i32::from(def.num_direct_args) >= pronargs as i32 {
            if def.kind == b'h' {
                if direct != num_agg {
                    let types = err_types();
                    return Err(at(
                        PgError::new(SqlState::UNDEFINED_FUNCTION, format!("function {call_name}({}) does not exist", types.join(", ")))
                            .with_hint(format!(
                                "To use the hypothetical-set aggregate {call_name}, the number of hypothetical direct arguments (here {direct}) must match the number of ordering columns (here {num_agg}).",
                            )),
                        pos,
                    ));
                }
            } else {
                let nvargs = (direct + num_agg).saturating_sub(pronargs.saturating_sub(1));
                if nvargs <= num_agg {
                    let types = err_types();
                    let noun = if def.num_direct_args == 1 { "argument" } else { "arguments" };
                    return Err(at(
                        PgError::new(SqlState::UNDEFINED_FUNCTION, format!("function {call_name}({}) does not exist", types.join(", ")))
                            .with_hint(format!(
                                "There is an ordered-set aggregate {call_name}, but it requires at least {} direct {noun}.",
                                def.num_direct_args
                            )),
                        pos,
                    ));
                }
            }
        } else if i32::from(def.num_direct_args) != direct as i32 {
            let types = err_types();
            let noun = if def.num_direct_args == 1 { "argument" } else { "arguments" };
            return Err(at(
                PgError::new(SqlState::UNDEFINED_FUNCTION, format!("function {call_name}({}) does not exist", types.join(", ")))
                    .with_hint(format!(
                        "There is an ordered-set aggregate {call_name}, but it requires {} direct {noun}, not {direct}.",
                        def.num_direct_args
                    )),
                pos,
            ));
        }
    }
    Ok((func.name.clone(), kind))
}

/// Grammar-level and analysis-level clause checks for an aggregate call (`gram.y`, `ParseFuncOrColumn`).
fn check_agg_syntax(
    b: &Binder,
    f: &Function,
    clauses: &CallClauses<'_>,
    ordered_set: bool,
    distinct: bool,
    call_name: &str,
    pos: Option<u32>,
) -> Result<()> {
    // Grammar-level checks (gram.y `func_application ... WITHIN GROUP`).
    if let Some(first) = f.within_group.first() {
        let wpos = b.pos(&first.expr);
        // gram.y reports these at the WITHIN keyword that opens the WITHIN GROUP clause.
        let kw_pos = within_keyword_pos(b.src, &first.expr).or(wpos);
        if !clauses.order_by.is_empty() {
            return Err(PgError::syntax("cannot use multiple ORDER BY clauses with WITHIN GROUP", kw_pos));
        }
        if distinct {
            return Err(PgError::syntax("cannot use DISTINCT with WITHIN GROUP", kw_pos));
        }
    }
    // Analysis-level checks (parse_func.c `ParseFuncOrColumn`).
    if ordered_set {
        if f.within_group.is_empty() {
            return Err(at(
                PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("WITHIN GROUP is required for ordered-set aggregate {call_name}")),
                pos,
            ));
        }
    } else if !f.within_group.is_empty() {
        return Err(at(
            PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("{call_name} is not an ordered-set aggregate, so it cannot have WITHIN GROUP"),
            ),
            pos,
        ));
    }
    if clauses.ignore_nulls.is_some() {
        return Err(diag::unsupported_construct("IGNORE NULLS / RESPECT NULLS in an aggregate call", pos));
    }
    Ok(())
}

/// Bound pieces of an aggregate call checked together for level, nesting, and placement.
struct AggParts<'a> {
    agg_out: &'a [BoundExpr],
    direct_out: &'a [BoundExpr],
    order_by: &'a [SortExpr],
    filter: Option<&'a BoundExpr>,
}

/// PG `ParseFuncOrColumn` + `unify_hypothetical_args`: verify built-in hypothetical-set arity and
/// unify each hypothetical direct argument declared `any` with its aggregated key type.
fn unify_hypothetical_args(
    b: &Binder,
    resolved: &ResolvedFunc,
    (kind, name): (AggKind, &str),
    direct: &[BoundArg],
    key_args: &[BoundArg],
    sort_items: &[&OrderByExpr],
    pos: Option<u32>,
) -> Result<Option<ResolvedFunc>> {
    // PG `ParseFuncOrColumn`: a built-in hypothetical-set aggregate takes one direct argument per
    // ordering column.
    if matches!(resolved.oid, 3986 | 3988 | 3990 | 3992) && direct.len() != key_args.len() {
        let types: Vec<String> = direct
            .iter()
            .map(|a| a.ty())
            .chain(key_args.iter().map(|k| k.expr.ty))
            .map(|t| b.type_name(t))
            .collect();
        return Err(at(
            PgError::new(SqlState::UNDEFINED_FUNCTION, format!("function {name}({}) does not exist", types.join(", ")))
                .with_hint(format!(
                    "To use the hypothetical-set aggregate {name}, the number of hypothetical direct arguments (here {}) must match the number of ordering columns (here {}).",
                    direct.len(),
                    key_args.len()
                )),
            pos,
        ));
    }

    if !matches!(kind, AggKind::Hypothetical) {
        return Ok(None);
    }
    // PG `unify_hypothetical_args`: a hypothetical direct argument declared `any` and its aggregated key
    // take one common type (the key's type preferred), so each is coerced to it.
    let mut unified = resolved.clone();
    let env: &dyn TypeEnv = b.env;
    let snapshot = b.env.snapshot();
    let declared_any = |pos: usize| {
        builtin_aggregate(resolved.oid).is_some()
            || snapshot.function(resolved.oid).is_some_and(|f| {
                f.args.get(pos).is_some_and(|a| a.type_oid == oids::ANY)
                    || (pos >= f.args.len()
                        && f.args.last().is_some_and(|a| {
                            a.mode == pgarbor_catalog::model::ArgMode::Variadic && a.type_oid == oids::ANY
                        }))
            })
    };
    for (i, (hyp, key)) in direct.iter().zip(key_args.iter()).enumerate() {
        let key_pos = direct.len() + i;
        if !declared_any(i) || !declared_any(key_pos) {
            continue;
        }
        // PG `assign_aggregate_collations`: a hypothetical argument and its key merge their collations.
        hypothetical_collation_check(b, &sort_items[i].expr, hyp, key)?;
        let common = select_common_type_at(env, &[key.ty().oid, hyp.ty().oid], "WITHIN GROUP")
            .map_err(|(at, e)| diag::with_position(e, if at == 0 { key.pos } else { hyp.pos }))?;
        if key_pos >= unified.coerce_to.len() {
            return Err(PgError::internal("aggregate call: missing argument coercion target"));
        }
        unified.coerce_to[i] = common;
        unified.coerce_to[key_pos] = common;
    }
    Ok(Some(unified))
}

/// DISTINCT: every ORDER BY key must be one of the (uncoerced) arguments (PG 42P10).
fn check_distinct_order_by(agg_args: &[BoundArg], key_args: &[BoundArg]) -> Result<()> {
    let raw: Vec<&BoundExpr> = agg_args.iter().map(|a| &a.expr).collect();
    for key in key_args {
        if !raw.iter().any(|a| **a == key.expr) {
            return Err(at(
                PgError::new(
                    SqlState::INVALID_COLUMN_REFERENCE,
                    "in an aggregate with DISTINCT, ORDER BY expressions must appear in argument list",
                ),
                key.pos,
            ));
        }
    }
    Ok(())
}

/// PG `addTargetToGroupList` needs equality for a DISTINCT argument, then sorts the input; an
/// `unknown` one (an "any" parameter leaves a literal so) becomes `text` there.
fn check_distinct_sortable(b: &mut Binder, agg_args: &[BoundArg], agg_out: &mut [BoundExpr]) -> Result<()> {
    for (arg, out) in agg_args.iter().zip(agg_out.iter_mut()) {
        if out.ty.oid == oids::UNKNOWN {
            let unresolved = BoundArg::new(out.clone(), arg.pos);
            *out = super::coerce::resolve_unknown_output(b, &unresolved)?;
        }
        super::order::require_equality_op(b, out.ty, arg.pos)?;
        if !compare::has_default_comparison(b.env, out.ty.oid) {
            let msg = format!("could not identify an ordering operator for type {}", b.type_name(out.ty));
            let e = PgError::new(SqlState::UNDEFINED_FUNCTION, msg)
                .with_detail("Aggregates with DISTINCT must be able to sort their inputs.");
            return Err(at(e, arg.pos));
        }
    }
    Ok(())
}

/// Check aggregate semantic level, nesting, window/SRF containment, and owning-clause placement
/// (PG `check_agg_arguments`, `check_agglevels_and_constraints`, `parseCheckAggregates`).
fn check_agg_level_and_placement(
    b: &mut Binder,
    parts: &AggParts<'_>,
    cte_mark: usize,
    ec: ExprCtx,
    pos: Option<u32>,
) -> Result<u32> {
    let AggParts { agg_out, direct_out, order_by, filter } = *parts;
    let mut scan = LevelScan::default();
    for e in agg_out.iter().chain(order_by.iter().map(|s| &s.expr)).chain(filter) {
        scan_expr(e, 0, &mut scan);
    }
    let level = scan.min_level.unwrap_or(0);
    let owner = match b.scopes.len().checked_sub(1 + level as usize) {
        Some(owner) => owner,
        // No query level is open (a partition bound binds outside any FROM scope). Only a call that
        // references no column can be here, and its own clause decides whether it is allowed.
        None if level == 0 && !ec.aggs_ok => return Err(diag::agg_not_allowed(ec.clause, pos)),
        None => return Err(PgError::internal("aggregate level exceeds the open query scopes")),
    };
    if scan.agg_levels.contains(&level) {
        return Err(diag::nested_aggregate(nested_position(b, owner, pos)));
    }
    // An aggregate of an outer query is evaluated there, where a WITH item of a level between it and the call is not
    // to be had.
    let between = owner + 1..b.scopes.len();
    if let Some((_, cte)) = b.cte_uses.get(cte_mark..).into_iter().flatten().find(|(scope, _)| between.contains(scope)) {
        let e = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "outer-level aggregate cannot use a nested CTE")
            .with_detail(format!("CTE \"{cte}\" is below the aggregate's semantic level."));
        return Err(at(e, pos));
    }
    let mut direct_scan = LevelScan::default();
    for e in direct_out {
        scan_expr(e, 0, &mut direct_scan);
    }
    if let Some((_, var_pos)) = direct_scan.min_var.filter(|(var_level, _)| *var_level < level) {
        return Err(at(
            PgError::new(
                SqlState::GROUPING_ERROR,
                "outer-level aggregate cannot contain a lower-level variable in its direct arguments",
            ),
            (var_pos != 0).then_some(var_pos),
        ));
    }
    if direct_scan.agg_levels.iter().any(|agg_level| *agg_level <= level) {
        return Err(diag::nested_aggregate(nested_position(b, owner, pos)));
    }
    let window_pos = b.agg_window_pos.take();
    if agg_out.iter().chain(order_by.iter().map(|s| &s.expr)).any(|e| e.contains_window()) {
        return Err(at(
            PgError::new(SqlState::GROUPING_ERROR, "aggregate function calls cannot contain window function calls"),
            window_pos.or(pos),
        ));
    }
    if agg_out.iter().chain(order_by.iter().map(|s| &s.expr)).any(|e| e.contains_srf()) {
        return Err(at(
            PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "aggregate function calls cannot contain set-returning function calls",
            )
            .with_hint("You might be able to move the set-returning function into a LATERAL FROM item."),
            pos,
        ));
    }

    // Placement (PG `check_agglevels_and_constraints`): the clause of the level that evaluates the
    // aggregate must allow it, whatever clause of a sub-select the call is written in.
    let agg_depth = b.agg_depth;
    let owner_scope = b.scopes.get_mut(owner).ok_or_else(|| PgError::internal("aggregate owner scope missing"))?;
    let (owner_ec, owner_depth) = if level == 0 {
        (ec, agg_depth)
    } else if owner_scope.in_from_subquery {
        return Err(at(
            PgError::new(
                SqlState::GROUPING_ERROR,
                "aggregate functions are not allowed in FROM clause of their own query level",
            ),
            pos,
        ));
    } else {
        owner_scope.sublink_ctx.unwrap_or((ec, agg_depth))
    };
    if !owner_ec.aggs_ok {
        return Err(if owner_depth > 0 {
            diag::nested_aggregate(pos)
        } else {
            diag::agg_not_allowed(owner_ec.clause, pos)
        });
    }
    // PG `parseCheckAggregates`.
    if owner_scope.range_table.iter().any(|r| matches!(r.kind, crate::ir::RangeKind::Cte { recursive_self: true, .. })) {
        let msg = "aggregate functions are not allowed in a recursive query's recursive term";
        return Err(at(PgError::new(SqlState::INVALID_RECURSION, msg), pos));
    }
    owner_scope.has_aggs = true;
    owner_scope.item_calls[0] = owner_scope.item_calls[0].or(pos);
    if level > 0 {
        b.outer_agg_pos.push((owner, pos));
    }
    Ok(level)
}
