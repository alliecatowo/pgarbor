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
use pgarbor_common::ids::FIRST_NORMAL_OID;
use pgarbor_types::oids;
use pgarbor_catalog::index_am;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::{builtin_aggregate, AggKind, CastContext, ProcKind};
use pgarbor_types::compare::{self, is_orderable};
use pgarbor_types::resolve::coerce::select_common_type_at;
use pgarbor_types::resolve::func::ResolvedFunc;
use pgarbor_types::{TypeEnv, TypeId};
use sqlparser::ast::{
    DuplicateTreatment, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArgumentClause, FunctionArgumentList,
    FunctionArguments, Ident, NullTreatment, ObjectName, ObjectNamePart, OrderByExpr, OrderBySort, WindowType,
};

use super::context::{Binder, BoundArg, ExprCtx};
use super::coerce::{coerce_strict, coerce_to_boolean};
use super::expr::bind_expr;
use super::expr_func::{collation_name, explicit_collation};
use super::expr_ops::{op_ref, resolve_named_op};
use super::window::{bind_window_spec, check_inline_frame};
use crate::binder::rule_walk::walk_expr;
use crate::diag::{self, ExprClause};
use crate::ir::{
    Aggref, BoundExpr, BoundQuery, BoundSelect, BoundValues, CoercionForm, CteBody, ExprKind, FrameBound, FromItem,
    GroupingExpr, QueryBody, RangeKind, SortExpr, WindowFunc,
};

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
    let snapshot = b.env.snapshot();
    let (name, kind) = if let Some(info) = builtin_aggregate(resolved.oid) {
        (info.name.to_string(), info.kind)
    } else {
        let Some(func) = snapshot.function(resolved.oid) else {
            return Err(PgError::internal(format!("cache lookup failed for aggregate {}", resolved.oid)));
        };
        let Some(def) = snapshot.aggregate_def(resolved.oid).filter(|_| {
            func.args
                .iter()
                .all(|a| matches!(a.mode, pgarbor_catalog::model::ArgMode::In | pgarbor_catalog::model::ArgMode::Variadic))
        }) else {
            return Err(PgError::internal(format!("cache lookup failed for aggregate {}", resolved.oid)));
        };
        let kind = match def.kind {
            b'o' => AggKind::OrderedSet,
            b'h' => AggKind::Hypothetical,
            _ => AggKind::Normal,
        };
        if matches!(&f.args, FunctionArguments::List(list) if list.args.iter().any(|arg| {
            !matches!(arg, FunctionArg::Unnamed(_)) && !super::expr_func::is_variadic_marker(arg)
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
        (func.name.clone(), kind)
    };
    let ordered_set = !matches!(kind, AggKind::Normal);
    let clauses = call_clauses(f, pos)?;
    let distinct = distinct_flag(f);
    let star = is_star_call(f);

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
    let variadic_kw = super::expr_func::variadic_call(f, pos)?;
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

    // PG `ParseFuncOrColumn`: a built-in hypothetical-set aggregate takes one direct argument per
    // ordering column.
    if matches!(resolved.oid, 3986 | 3988 | 3990 | 3992) && direct.len() != key_args.len() {
        let types: Vec<String> = direct
            .iter()
            .map(|a| a.ty())
            .chain(key_args.iter().map(|k| k.expr.ty))
            .map(|t| b.type_name(t))
            .collect();
        let func = &name;
        return Err(at(
            PgError::new(SqlState::UNDEFINED_FUNCTION, format!("function {func}({}) does not exist", types.join(", ")))
                .with_hint(format!(
                    "To use the hypothetical-set aggregate {func}, the number of hypothetical direct arguments (here {}) must match the number of ordering columns (here {}).",
                    direct.len(),
                    key_args.len()
                )),
            pos,
        ));
    }

    // PG `unify_hypothetical_args`: a hypothetical direct argument declared `any` and its aggregated key
    // take one common type (the key's type preferred), so each is coerced to it.
    let mut unified = resolved.clone();
    if matches!(kind, AggKind::Hypothetical) {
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
    }
    let resolved = &unified;

    // Coercions (PG `transformAggregateCall`: args to the declared types).
    let direct_out = {
        let mut v = Vec::with_capacity(direct.len());
        for (i, a) in direct.iter().enumerate() {
            v.push(coerce_arg(b, resolved, i, a)?);
        }
        v
    };
    let (agg_out, key_out): (Vec<BoundExpr>, Vec<BoundExpr>) = if ordered_set {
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

    // DISTINCT: every ORDER BY key must be one of the (uncoerced) arguments (PG 42P10).
    if distinct {
        let raw: Vec<&BoundExpr> = agg_args.iter().map(|a| &a.expr).collect();
        for key in &key_args {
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
    }

    let key_positions: Vec<Option<u32>> = key_args.iter().map(|k| k.pos).collect();
    let mut order_by: Vec<SortExpr> = Vec::with_capacity(sort_items.len());
    for ((item, kpos), expr) in sort_items.iter().copied().zip(key_positions).zip(key_out) {
        order_by.push(make_sort(b, item, expr, kpos)?);
    }

    // PG `addTargetToGroupList` needs equality for a DISTINCT argument, then sorts the input; an
    // `unknown` one (an "any" parameter leaves a literal so) becomes `text` there.
    let mut agg_out = agg_out;
    if distinct {
        for (arg, out) in agg_args.iter().zip(&mut agg_out) {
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
    }

    // PG `ParseFuncOrColumn`: pack trailing VARIADIC arguments into one ArrayExpr (except VARIADIC "any").
    let packed = if resolved.nvariadic > 0 && !ordered_set {
        pack_variadic_agg_args(b, &mut agg_out, resolved, pos, "aggregate call")?;
        true
    } else {
        false
    };

    // Level and nesting (PG `check_agg_arguments`).
    let mut scan = LevelScan::default();
    for e in agg_out.iter().chain(order_by.iter().map(|s| &s.expr)).chain(filter.iter()) {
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
    for e in &direct_out {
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

/// Build a `WindowFunc` for `f(...) OVER window` (module docs).
pub fn bind_window_call(b: &mut Binder, f: &Function, resolved: &ResolvedFunc, args: Vec<BoundArg>, over: &WindowType, ec: ExprCtx) -> Result<BoundExpr> {
    let pos = b.pos(f);
    let call_name = qualified_name(&f.name);
    let is_agg = matches!(resolved.kind, ProcKind::Aggregate);
    let agg_info = if is_agg { builtin_aggregate(resolved.oid) } else { None };
    let mut ordered_set = agg_info.is_some_and(|info| !matches!(info.kind, AggKind::Normal));
    if is_agg && agg_info.is_none() {
        match b.env.snapshot().aggregate_def(resolved.oid) {
            Some(def) => ordered_set = def.kind != b'n',
            None => return Err(PgError::internal(format!("cache lookup failed for aggregate {}", resolved.oid))),
        }
    }
    let clauses = call_clauses(f, pos)?;

    if distinct_flag(f) {
        return Err(at(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "DISTINCT is not implemented for window functions"), pos));
    }
    if is_agg && ordered_set {
        if f.within_group.is_empty() {
            return Err(at(
                PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("WITHIN GROUP is required for ordered-set aggregate {call_name}")),
                pos,
            ));
        }
        check_inline_frame(b, over, sqlparser::ast::Spanned::span(f))?;
        return Err(at(
            PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("OVER is not supported for ordered-set aggregate {call_name}")),
            pos,
        ));
    }
    if !f.within_group.is_empty() {
        let msg = if is_agg {
            format!("{call_name} is not an ordered-set aggregate, so it cannot have WITHIN GROUP")
        } else {
            format!("window function {call_name} cannot have WITHIN GROUP")
        };
        return Err(at(PgError::new(SqlState::WRONG_OBJECT_TYPE, msg), pos));
    }
    if !clauses.order_by.is_empty() {
        if is_agg {
            return Err(at(
                PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "aggregate ORDER BY is not implemented for window functions"),
                pos,
            ));
        }
        return Err(at(
            PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("ORDER BY specified, but {call_name} is not an aggregate function")),
            pos,
        ));
    }
    if !is_agg && clauses.filter.is_some() {
        return Err(at(
            PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "FILTER is not implemented for non-aggregate window functions"),
            pos,
        ));
    }
    let ignores = matches!(clauses.ignore_nulls, Some(true));
    if ignores && !matches!(bare_name(&f.name).as_str(), "lead" | "lag" | "first_value" | "last_value" | "nth_value") {
        return Err(diag::unsupported_construct(&format!("IGNORE NULLS for window function {call_name}"), pos));
    }

    // Where an enclosing aggregate reports the window call it contains (PG `locate_windowfunc`).
    if b.agg_depth > 0 {
        b.agg_window_pos = b.agg_window_pos.or(pos);
    }

    // Placement (PG `transformWindowFuncCall` / `check_agglevels_and_constraints`).
    let calls = &mut b.scope_mut()?.item_calls;
    calls[1] = calls[1].or(pos);
    if !ec.windows_ok {
        return Err(if b.agg_depth > 0 {
            at(
                PgError::new(SqlState::GROUPING_ERROR, "aggregate function calls cannot contain window function calls"),
                pos,
            )
        } else {
            diag::window_not_allowed(ec.clause, pos)
        });
    }
    if args.iter().any(|a| a.expr.contains_window()) {
        return Err(at(PgError::new(SqlState::WINDOWING_ERROR, "window function calls cannot be nested"), pos));
    }
    if is_agg && args.iter().any(|a| a.expr.contains_srf()) {
        return Err(at(
            PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "window function calls cannot contain set-returning function calls",
            )
            .with_hint("You might be able to move the set-returning function into a LATERAL FROM item."),
            b.last_srf_pos,
        ));
    }

    let variadic_kw = super::expr_func::variadic_call(f, pos)?;
    // Grouped aggregates in these arguments are evaluated before the window call.
    let mut arg_exprs = Vec::with_capacity(args.len());
    let mut ret = resolved.ret;
    let mut packed = false;
    if !is_agg && resolved.oid >= FIRST_NORMAL_OID {
        // A declared window function takes named arguments and defaults as any function does.
        let name = bare_name(&f.name);
        let call = super::expr_func::build_call(b, resolved, &name, args.to_vec(), variadic_kw, false, pos, ec)?;
        ret = call.ty;
        let ExprKind::FuncCall(call) = call.kind else {
            return Err(PgError::internal("a declared window function did not bind as a call"));
        };
        packed = call.variadic;
        arg_exprs = call.args;
    } else {
        for (i, a) in args.iter().enumerate() {
            arg_exprs.push(coerce_arg(b, resolved, i, a)?);
        }
        if is_agg && resolved.nvariadic > 0 {
            pack_variadic_agg_args(b, &mut arg_exprs, resolved, pos, "window aggregate call")?;
            packed = true;
        }
    }
    let filter = if is_agg {
        match clauses.filter {
            Some(e) => Some(bind_filter(b, e)?),
            None => None,
        }
    } else {
        None
    };

    let window = bind_window_spec(b, over, sqlparser::ast::Spanned::span(f))?;
    b.scope_mut()?.has_windows = true;

    let wf = WindowFunc {
        func: resolved.oid,
        name: match agg_info {
            Some(info) => info.name.to_string(),
            None => bare_name(&f.name),
        },
        args: arg_exprs,
        is_agg,
        star: is_agg && is_star_call(f),
        distinct: false,
        variadic: variadic_kw || packed,
        filter: filter.map(Box::new),
        ignore_nulls: ignores,
        window,
    };
    Ok(BoundExpr::new(ExprKind::WindowFunc(Box::new(wf)), ret))
}

/// Pack trailing VARIADIC arguments of an aggregate or window-aggregate call into one `ArrayExpr`.
fn pack_variadic_agg_args(
    b: &Binder,
    args: &mut Vec<BoundExpr>,
    resolved: &ResolvedFunc,
    pos: Option<u32>,
    label: &str,
) -> Result<()> {
    let fixed = args
        .len()
        .checked_sub(resolved.nvariadic)
        .ok_or_else(|| PgError::internal(format!("{label}: variadic argument count mismatch")))?;
    let elem = resolved
        .coerce_to
        .get(fixed)
        .copied()
        .ok_or_else(|| PgError::internal(format!("{label}: missing variadic element coercion target")))?;
    let elements = args.split_off(fixed);
    let arr = pgarbor_types::registry::array_type_of(b.env, elem).ok_or_else(|| {
        at(
            PgError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("could not find array type for data type {}", b.type_name(TypeId::of(elem))),
            ),
            pos,
        )
    })?;
    args.push(BoundExpr::new(
        ExprKind::Array(Box::new(crate::ir::ArrayExpr { elements, elem_type: elem, multidims: false })),
        TypeId::of(arr),
    ));
    Ok(())
}

/// `GROUPING(args)` (module docs).
pub fn bind_grouping(b: &mut Binder, f: &Function, ec: ExprCtx) -> Result<BoundExpr> {
    let pos = b.pos(f);
    if f.over.is_some() || f.filter.is_some() || !f.within_group.is_empty() || distinct_flag(f) {
        return Err(diag::unsupported_construct("GROUPING with FILTER, OVER, DISTINCT or WITHIN GROUP", pos));
    }
    if !ec.aggs_ok {
        return Err(grouping_not_allowed(ec.clause, pos));
    }
    let mut exprs: Vec<&Expr> = Vec::new();
    if let Some(list) = arg_list(f) {
        for a in &list.args {
            match a {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => exprs.push(e),
                _ => return Err(diag::unsupported_construct("named or wildcard arguments of GROUPING", pos)),
            }
        }
    }
    if exprs.is_empty() {
        return Err(PgError::syntax("syntax error at or near \")\"", pos));
    }
    if exprs.len() >= 32 {
        return Err(at(PgError::new(SqlState(*b"54023"), "GROUPING must have fewer than 32 arguments"), pos));
    }

    let ctx = ExprCtx { aggs_ok: false, windows_ok: false, srf_ok: false, ..ec };
    let mut args: Vec<(BoundExpr, Option<u32>)> = Vec::with_capacity(exprs.len());
    for e in exprs {
        let arg_pos = b.pos(e);
        args.push((bind_expr(b, e, ctx)?, arg_pos));
    }
    // As for an aggregate, the arguments say which query level evaluates it.
    let bound: Vec<BoundExpr> = args.iter().map(|(e, _)| e.clone()).collect();
    let level = aggregate_level(&bound, None)?;
    let owner = b.scopes.len().checked_sub(level as usize + 1).ok_or_else(|| PgError::internal("GROUPING owner scope missing"))?;
    let mut idxs: Vec<usize> = Vec::with_capacity(args.len());
    let mut own_exprs: Vec<BoundExpr> = Vec::with_capacity(args.len());
    for (mut arg, arg_pos) in args {
        if level > 0 {
            walk_expr(&mut arg, 0, &mut |e, depth| {
                if let ExprKind::Column(c) = &mut e.kind
                    && c.levels_up >= depth + level
                {
                    c.levels_up -= level;
                }
                Ok(false)
            })?;
        }
        own_exprs.push(arg.clone());
        let scope = b.scopes.get_mut(owner).ok_or_else(|| PgError::internal("GROUPING owner scope missing"))?;
        let found = scope.pending_grouping.iter().position(|x| *x == arg);
        let idx = match found {
            Some(i) => i,
            None => {
                scope.pending_grouping.push(arg);
                scope.pending_grouping_pos.push(arg_pos);
                scope.pending_grouping.len() - 1
            }
        };
        idxs.push(idx);
    }
    if level > 0 {
        let scope = b.scopes.get_mut(owner).ok_or_else(|| PgError::internal("GROUPING owner scope missing"))?;
        let owner_ec = scope.sublink_ctx.map_or(ec, |(owner_ec, _)| owner_ec);
        if !owner_ec.aggs_ok {
            return Err(grouping_not_allowed(owner_ec.clause, pos));
        }
        scope.has_aggs = true;
    }
    let grouping = GroupingExpr { args: idxs, exprs: own_exprs, mask_slot: None, levels_up: level };
    Ok(BoundExpr::new(ExprKind::Grouping(Box::new(grouping)), TypeId::INT4))
}

/// The query level (0 = current) an aggregate with these bound arguments/filter belongs to:
/// the minimum `levels_up` over all `Column` nodes at the aggregate's own nesting (columns inside
/// sub-selects count with their level adjusted by the sub-select depth). No columns -> 0.
/// Pure helper over bound expressions (`BoundExpr::collect_columns`), fully testable.
///
/// Nested aggregate calls contribute their own level like PG's `check_agg_arguments_walker`, and
/// sub-selects are entered (a sub-select at depth `k` referencing `levels_up = L` contributes `L - k`
/// when `L >= k`).
pub fn aggregate_level(args: &[BoundExpr], filter: Option<&BoundExpr>) -> Result<u32> {
    let mut scan = LevelScan::default();
    for e in args.iter().chain(filter) {
        scan_expr(e, 0, &mut scan);
    }
    Ok(scan.min_level.unwrap_or(0))
}

// ---------------------------------------------------------------------------------------------
// Private helpers.
// ---------------------------------------------------------------------------------------------

/// Position of the aggregate nested in the arguments of the call at `pos` (PG `locate_agg_of_level`):
/// the first one after it in the text that the scope `owner` evaluates.
fn nested_position(b: &Binder, owner: usize, pos: Option<u32>) -> Option<u32> {
    b.outer_agg_pos.iter().filter(|(scope, at)| *scope == owner && *at > pos).filter_map(|(_, at)| *at).min().or(pos)
}

/// Lowest level found and the levels of nested aggregates found.
#[derive(Default)]
struct LevelScan {
    /// Minimum over variables and aggregates (PG `min_varlevel` / `min_agglevel`).
    min_level: Option<u32>,
    /// Lowest variable level with the position of its first variable (0 = unknown).
    min_var: Option<(u32, u32)>,
    /// Levels of every aggregate found in the arguments (for the nested-aggregate check).
    agg_levels: Vec<u32>,
}

impl LevelScan {
    /// A variable reference `levels_up` levels out, seen at sub-select depth `depth`.
    fn note_var(&mut self, levels_up: u32, pos: u32, depth: u32) {
        if let Some(level) = levels_up.checked_sub(depth) {
            if self.min_var.is_none_or(|(lowest, _)| level < lowest) {
                self.min_var = Some((level, pos));
            }
            self.min_level = Some(self.min_level.map_or(level, |m| m.min(level)));
        }
    }

    /// A nested aggregate `levels_up` levels out, seen at sub-select depth `depth`.
    fn note_agg(&mut self, levels_up: u32, depth: u32) {
        if let Some(level) = levels_up.checked_sub(depth) {
            self.min_level = Some(self.min_level.map_or(level, |m| m.min(level)));
            self.agg_levels.push(level);
        }
    }
}

fn scan_expr(e: &BoundExpr, depth: u32, sc: &mut LevelScan) {
    e.walk(&mut |n: &BoundExpr| {
        match &n.kind {
            ExprKind::Column(c) => sc.note_var(c.levels_up, c.pos, depth),
            ExprKind::Aggref(a) => sc.note_agg(a.levels_up, depth),
            ExprKind::SubLink(s) => scan_query(&s.subquery, depth + 1, &mut *sc),
            _ => {}
        }
        true
    });
}

fn scan_query(q: &BoundQuery, depth: u32, sc: &mut LevelScan) {
    // WITH queries and the arms of a set operation open one scope each, like the query's own body.
    for cte in &q.ctes {
        if let CteBody::Query(inner) = &cte.body {
            scan_query(inner, depth, &mut *sc);
        }
    }
    match &q.body {
        QueryBody::Select(s) => scan_select(s, depth, &mut *sc),
        QueryBody::Values(v) => scan_values(v, depth, &mut *sc),
        QueryBody::SetOp(op) => {
            scan_query(&op.left, depth, &mut *sc);
            scan_query(&op.right, depth, &mut *sc);
        }
    }
    if let Some(e) = &q.limit {
        scan_expr(e, depth, &mut *sc);
    }
    if let Some(e) = &q.offset {
        scan_expr(e, depth, &mut *sc);
    }
}

fn scan_select(s: &BoundSelect, depth: u32, sc: &mut LevelScan) {
    for entry in &s.range_table {
        match &entry.kind {
            RangeKind::Subquery { query } => scan_query(query, depth + 1, &mut *sc),
            RangeKind::Function { funcs, .. } => {
                for f in funcs {
                    scan_expr(&f.expr, depth, &mut *sc);
                }
            }
            RangeKind::Values { values } => scan_values(values, depth, &mut *sc),
            RangeKind::Relation { sample, .. } => {
                for e in sample.iter().flat_map(|s| s.exprs()) {
                    scan_expr(e, depth, &mut *sc);
                }
            }
            RangeKind::Computed { exprs, .. } => {
                for (_, e) in exprs {
                    scan_expr(e, depth, &mut *sc);
                }
            }
            RangeKind::Cte { .. } | RangeKind::Transition { .. } => {}
        }
    }
    for item in &s.from {
        scan_from(item, depth, &mut *sc);
    }
    for e in s.where_.iter().chain(s.having.iter()) {
        scan_expr(e, depth, &mut *sc);
    }
    for t in &s.target_list {
        scan_expr(&t.expr, depth, &mut *sc);
    }
    for w in &s.windows {
        for e in &w.partition_by {
            scan_expr(e, depth, &mut *sc);
        }
        for k in &w.order_by {
            scan_expr(&k.expr, depth, &mut *sc);
        }
        for bound in [&w.start, &w.end] {
            if let FrameBound::Preceding(e) | FrameBound::Following(e) = bound {
                scan_expr(e, depth, &mut *sc);
            }
        }
    }
}

fn scan_from(item: &FromItem, depth: u32, sc: &mut LevelScan) {
    match item {
        FromItem::Range(_) => {}
        FromItem::Join(j) => {
            scan_from(&j.left, depth, &mut *sc);
            scan_from(&j.right, depth, &mut *sc);
            if let Some(q) = &j.quals {
                scan_expr(q, depth, &mut *sc);
            }
        }
    }
}

fn scan_values(v: &BoundValues, depth: u32, sc: &mut LevelScan) {
    for row in &v.rows {
        for e in row {
            scan_expr(e, depth, &mut *sc);
        }
    }
}

/// Clauses of an aggregate or window call that this module handles.
struct CallClauses<'a> {
    /// `ORDER BY` inside the call (plain aggregates only; `WITHIN GROUP` is `f.within_group`).
    order_by: Vec<&'a OrderByExpr>,
    /// `FILTER (WHERE ..)` (or the GoogleSQL inline `WHERE` in the argument list).
    filter: Option<&'a Expr>,
    /// `Some(true)` = IGNORE NULLS, `Some(false)` = RESPECT NULLS, `None` = not written.
    ignore_nulls: Option<bool>,
}

fn call_clauses(f: &Function, pos: Option<u32>) -> Result<CallClauses<'_>> {
    let mut out = CallClauses { order_by: Vec::new(), filter: f.filter.as_deref(), ignore_nulls: None };
    if let Some(n) = &f.null_treatment {
        out.ignore_nulls = Some(matches!(n, NullTreatment::IgnoreNulls));
    }
    if let Some(list) = arg_list(f) {
        for clause in &list.clauses {
            match clause {
                FunctionArgumentClause::OrderBy(items) => out.order_by.extend(items.iter()),
                FunctionArgumentClause::Where(e) => {
                    if out.filter.is_some() {
                        return Err(diag::unsupported_construct("a second FILTER clause", pos));
                    }
                    out.filter = Some(e);
                }
                FunctionArgumentClause::IgnoreOrRespectNulls(n) => {
                    out.ignore_nulls = Some(matches!(n, NullTreatment::IgnoreNulls));
                }
                _ => return Err(diag::unsupported_construct("this argument clause of an aggregate or window call", pos)),
            }
        }
    }
    Ok(out)
}

fn arg_list(f: &Function) -> Option<&FunctionArgumentList> {
    match &f.args {
        FunctionArguments::List(l) => Some(l),
        _ => None,
    }
}

fn is_wildcard_arg(a: &FunctionArg) -> bool {
    matches!(a, FunctionArg::Unnamed(FunctionArgExpr::Wildcard))
}

/// `count(*)`: the only argument is the wildcard.
fn is_star_call(f: &Function) -> bool {
    match arg_list(f) {
        Some(l) => matches!(l.args.as_slice(), [a] if is_wildcard_arg(a)),
        None => false,
    }
}

/// Number of non-wildcard arguments written in the call (direct arguments for ordered-set calls).
fn positional_count(f: &Function) -> usize {
    arg_list(f).map_or(0, |l| l.args.iter().filter(|a| !is_wildcard_arg(a)).count())
}

fn distinct_flag(f: &Function) -> bool {
    arg_list(f)
        .and_then(|l| l.duplicate_treatment.as_ref())
        .is_some_and(|d| matches!(d, DuplicateTreatment::Distinct))
}

/// Identifier text as PG folds it (unquoted names lower-cased).
fn ident_text(id: &Ident) -> String {
    if id.quote_style.is_some() {
        id.value.clone()
    } else {
        id.value.to_lowercase()
    }
}

/// `NameListToString` of a function name (`pg_catalog.sum`).
fn qualified_name(name: &ObjectName) -> String {
    let parts: Vec<String> = name
        .0
        .iter()
        .filter_map(|p| match p {
            ObjectNamePart::Identifier(id) => Some(ident_text(id)),
            _ => None,
        })
        .collect();
    parts.join(".")
}

/// The unqualified (last) part of a function name.
fn bare_name(name: &ObjectName) -> String {
    name.0
        .iter()
        .rev()
        .find_map(|p| match p {
            ObjectNamePart::Identifier(id) => Some(ident_text(id)),
            _ => None,
        })
        .unwrap_or_default()
}

fn at(mut e: PgError, pos: Option<u32>) -> PgError {
    e.position = pos;
    e
}

fn grouping_not_allowed(clause: ExprClause, pos: Option<u32>) -> PgError {
    at(PgError::new(SqlState::GROUPING_ERROR, format!("grouping operations are not allowed in {}", clause.name())), pos)
}

/// Bind one ORDER BY item expression (not yet coerced).
fn bind_sort_key(b: &mut Binder, item: &OrderByExpr, ctx: ExprCtx) -> Result<BoundArg> {
    let pos = b.pos(&item.expr);
    let expr = bind_expr(b, &item.expr, ctx)?;
    Ok(BoundArg::new(expr, pos))
}

/// Bind the FILTER expression: boolean, aggregates/windows/SRFs not allowed.
fn bind_filter(b: &mut Binder, e: &Expr) -> Result<BoundExpr> {
    let ctx = ExprCtx {
        clause: ExprClause::Other("FILTER"),
        aggs_ok: false,
        windows_ok: false,
        srf_ok: false,
        sublinks_ok: true,
        columns_ok: true,
    };
    let fpos = b.pos(e);
    let bound = bind_expr(b, e, ctx)?;
    coerce_to_boolean(b, &BoundArg::new(bound, fpos), "FILTER")
}

/// Coerce argument `idx` to the declared parameter type from the resolution.
fn coerce_arg(b: &mut Binder, resolved: &ResolvedFunc, idx: usize, arg: &BoundArg) -> Result<BoundExpr> {
    let target: Oid = match resolved.coerce_to.get(idx).copied() {
        Some(oid) => oid,
        None => return Err(PgError::internal("aggregate call: missing argument coercion target")),
    };
    coerce_strict(b, arg, TypeId::of(target), CastContext::Implicit, CoercionForm::Implicit)
}

fn user_sort_op(b: &Binder, ty: TypeId, descending: bool) -> Result<Option<crate::ir::OpRef>> {
    index_am::user_sort_operator(b.env, ty.oid, descending).map(|op| op_ref(b, op)).transpose()
}

/// Sort key of an aggregate ORDER BY / WITHIN GROUP item: direction, null placement and the
/// `USING` operator (PG `addTargetToSortList`, `get_sort_group_operators`). Without `USING` the
/// type's default ordering operator is used at run time (`using_op: None`).
fn make_sort(b: &mut Binder, item: &OrderByExpr, expr: BoundExpr, pos: Option<u32>) -> Result<SortExpr> {
    if item.with_fill.is_some() {
        return Err(diag::unsupported_construct("WITH FILL", pos));
    }
    let ty = expr.ty;
    let (descending, using_op) = match &item.options.sort {
        None | Some(OrderBySort::Asc) => (false, user_sort_op(b, ty, false)?),
        Some(OrderBySort::Desc) => (true, user_sort_op(b, ty, true)?),
        Some(OrderBySort::Using(name)) => {
            let op_name = super::expr_ops::using_operator_name(name);
            let op = resolve_named_op(b, &op_name, ty, ty, pos)?;
            (index_am::ordering_operator(b.env, op.op).unwrap_or(op_name == ">"), Some(op))
        }
    };
    if using_op.is_none() && (!is_orderable(b.env, ty)? || !compare::has_default_comparison(b.env, ty.oid)) {
        let msg = format!("could not identify an ordering operator for type {}", b.type_name(ty));
        return Err(at(PgError::new(SqlState::UNDEFINED_FUNCTION, msg), pos));
    }
    super::order::check_sort_entry_collation(b, &expr, &item.expr)?;
    let nulls_first = item.options.nulls_first.unwrap_or(descending);
    Ok(SortExpr { expr, descending, nulls_first, using_op })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binder::context::{BindContext, BindSession};
    use crate::ir::{BoundQuery, BoundSelect, BoundStatement, ColumnRef, QueryBody, SubLink, SubLinkKind};
    use pgarbor_catalog::testing;
    use pgarbor_types::{Datum, TypeId};

    fn bind_sql(sql: &str) -> Result<BoundStatement> {
        let (_kv, env) = testing::bootstrapped()?;
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: Default::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        Ok(crate::bind(&crate::parse_one(sql)?, &ctx)?.statement)
    }

    #[test]
    fn grouped_aggregates_feed_window_aggregates() -> Result<()> {
        for sql in [
            "SELECT sum(count(a)) OVER () FROM (VALUES (1)) AS t(a) WHERE a = 42",
            "SELECT sum(count(*)) OVER () FROM (VALUES (1), (2)) AS t(a) GROUP BY a",
            "SELECT sum(sum(a)) OVER (ORDER BY a) FROM (VALUES (1), (2)) AS t(a) GROUP BY a",
        ] {
            let BoundStatement::Query(query) = bind_sql(sql)? else {
                panic!("expected a query: {sql}");
            };
            let QueryBody::Select(select) = &query.body else {
                panic!("expected a SELECT: {sql}");
            };
            assert!(select.has_aggs && select.has_windows, "{sql}");
            let ExprKind::WindowFunc(window) = &select.target_list[0].expr.kind else {
                panic!("expected a window function: {sql}");
            };
            assert!(window.is_agg && window.args[0].contains_local_agg(), "{sql}");
        }
        Ok(())
    }

    #[test]
    fn invalid_aggregate_and_window_nesting_is_rejected() {
        for (sql, state, message) in [
            (
                "SELECT sum(count(*))",
                SqlState::GROUPING_ERROR,
                "aggregate function calls cannot be nested",
            ),
            (
                "SELECT sum(sum(count(*))) OVER ()",
                SqlState::GROUPING_ERROR,
                "aggregate function calls cannot be nested",
            ),
            (
                "SELECT sum(count(*) OVER ()) OVER ()",
                SqlState::WINDOWING_ERROR,
                "window function calls cannot be nested",
            ),
            (
                "SELECT sum(generate_series(1, 2)) OVER ()",
                SqlState::FEATURE_NOT_SUPPORTED,
                "window function calls cannot contain set-returning function calls",
            ),
        ] {
            let err = bind_sql(sql).err().expect("invalid call must fail to bind");
            assert_eq!(err.sqlstate, state, "{sql}");
            assert_eq!(err.message, message, "{sql}");
        }
    }

    fn col(levels_up: u32) -> BoundExpr {
        BoundExpr::column(levels_up, 1, 1, TypeId::INT4)
    }

    fn int(v: i32) -> BoundExpr {
        BoundExpr::constant(Datum::Int4(v), TypeId::INT4)
    }

    fn query_with_where(where_: BoundExpr) -> BoundQuery {
        let mut sel = BoundSelect::empty();
        sel.where_ = Some(where_);
        BoundQuery {
            ctes: Vec::new(),
            body: QueryBody::Select(Box::new(sel)),
            output: Vec::new(),
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_with_ties: false,
            limit_all: false,
            locking: Vec::new(),
        }
    }

    #[test]
    fn level_without_columns_is_zero() {
        assert_eq!(aggregate_level(&[int(1)], None).unwrap(), 0);
        assert_eq!(aggregate_level(&[], None).unwrap(), 0);
    }

    #[test]
    fn level_is_minimum_over_args_and_filter() {
        assert_eq!(aggregate_level(&[col(0), col(2)], None).unwrap(), 0);
        assert_eq!(aggregate_level(&[col(2), col(1)], None).unwrap(), 1);
        assert_eq!(aggregate_level(&[col(1)], Some(&col(0))).unwrap(), 0);
        assert_eq!(aggregate_level(&[int(1)], Some(&col(1))).unwrap(), 1);
    }

    #[test]
    fn sublink_columns_are_shifted_by_depth() {
        // Sub-select at depth 1 referencing levels_up 1 -> the aggregate's own query (level 0).
        let local = BoundExpr::new(
            ExprKind::SubLink(Box::new(SubLink {
                kind: SubLinkKind::Scalar,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                subquery: std::sync::Arc::new(query_with_where(col(1))),
            })),
            TypeId::INT4,
        );
        assert_eq!(aggregate_level(&[local], None).unwrap(), 0);

        // Referencing levels_up 2 from depth 1 -> one level above the aggregate's query.
        let outer = BoundExpr::new(
            ExprKind::SubLink(Box::new(SubLink {
                kind: SubLinkKind::Scalar,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                subquery: std::sync::Arc::new(query_with_where(col(2))),
            })),
            TypeId::INT4,
        );
        assert_eq!(aggregate_level(&[outer], None).unwrap(), 1);
    }

    #[test]
    fn sublink_local_columns_do_not_count() {
        // levels_up 0 inside the sub-select refers to the sub-select itself.
        let inner = BoundExpr::new(
            ExprKind::SubLink(Box::new(SubLink {
                kind: SubLinkKind::Scalar,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                subquery: std::sync::Arc::new(query_with_where(col(0))),
            })),
            TypeId::INT4,
        );
        assert_eq!(aggregate_level(&[inner], None).unwrap(), 0);
        assert_eq!(aggregate_level(&[col(0)], None).unwrap(), 0);
    }

    #[test]
    fn nested_aggregate_levels_are_collected() {
        let nested = BoundExpr::new(
            ExprKind::Aggref(Box::new(Aggref {
                agg: 2147,
                name: "count".to_string(),
                args: vec![col(1)],
                direct_args: Vec::new(),
                kind: AggKind::Normal,
                distinct: false,
                filter: None,
                order_by: Vec::new(),
                star: false,
                variadic: false,
                levels_up: 1,
            })),
            TypeId::INT8,
        );
        assert_eq!(aggregate_level(&[nested.clone()], None).unwrap(), 1);
        let mut sc = LevelScan::default();
        scan_expr(&nested, 0, &mut sc);
        assert_eq!(sc.agg_levels, vec![1]);
    }

    #[test]
    fn grouping_message_matches_pg() {
        let e = grouping_not_allowed(ExprClause::Where, Some(7));
        assert_eq!(e.message, "grouping operations are not allowed in WHERE");
        assert_eq!(e.sqlstate, SqlState::GROUPING_ERROR);
        assert_eq!(e.position, Some(7));
    }

    #[test]
    fn column_ref_equality_ignores_position() {
        let a = ColumnRef { levels_up: 0, rt_index: 1, attnum: 2, pos: 3 };
        let b = ColumnRef { levels_up: 0, rt_index: 1, attnum: 2, pos: 9 };
        assert_eq!(a, b);
    }

    #[test]
    fn pack_variadic_agg_args_rejects_short_coerce_to() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: Default::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let src = crate::source::SourceMap::new("");
        let b = Binder::new(&ctx, &src);
        let resolved = ResolvedFunc {
            oid: 0,
            kind: ProcKind::Aggregate,
            coerce_to: vec![oids::INT4],
            arg_order: vec![0, 1],
            nvariadic: 1,
            ndefaults_used: 0,
            ret: TypeId::INT4,
            retset: false,
        };
        let mut args = vec![int(1), int(2)];
        let err = pack_variadic_agg_args(&b, &mut args, &resolved, Some(3), "aggregate call")
            .expect_err("short coerce_to must return an error instead of panicking");
        assert_eq!(err.sqlstate, SqlState::INTERNAL_ERROR);
        assert_eq!(err.message, "aggregate call: missing variadic element coercion target");
        assert_eq!(args.len(), 2, "args must stay intact on error");
        Ok(())
    }

    #[test]
    fn user_defined_variadic_and_hypothetical_aggregates_bind() -> Result<()> {
        use pgarbor_catalog::model::ext::AggregateDef;
        use pgarbor_catalog::model::{ArgMode, CatalogObject, ExtObject, FuncArg, FuncKind, FuncVolatility, Function};

        let (mut kv, env) = testing::bootstrapped()?;
        let ns = oids::PUBLIC_NAMESPACE;
        let (_r, env) = testing::run(&mut kv, &env, |txn| {
            let least_oid = txn.new_oid()?;
            txn.put(CatalogObject::Function(Function {
                probin: None,
                oid: least_oid,
                name: "least_agg".to_string(),
                namespace: ns,
                owner: 10,
                kind: FuncKind::Aggregate,
                language: 12,
                args: vec![FuncArg { name: "items".to_string(), type_oid: oids::ANYARRAY, mode: ArgMode::Variadic, default: None }],
                ret: oids::ANYELEMENT,
                retset: false,
                volatility: FuncVolatility::Immutable,
                strict: false,
                security_definer: false,
                leakproof: false,
                parallel: b'u',
                cost: 1.0,
                rows: 0.0,
                body: "aggregate_dummy".to_string(),
                sql_body: None,
                extensions: Vec::new(),
                config: Vec::new(),
                acl: None,
                depends_on: Vec::new(),
                support: 0,
            }))?;
            txn.put_ext(ExtObject::Aggregate(AggregateDef {
                fnoid: least_oid,
                kind: b'n',
                num_direct_args: 0,
                transfn: 0,
                finalfn: 0,
                combinefn: 0,
                serialfn: 0,
                deserialfn: 0,
                mtransfn: 0,
                minvtransfn: 0,
                mfinalfn: 0,
                finalextra: false,
                mfinalextra: false,
                finalmodify: b'r',
                mfinalmodify: b'r',
                sortop: 0,
                transtype: oids::ANYELEMENT,
                transspace: 0,
                mtranstype: 0,
                mtransspace: 0,
                initval: None,
                minitval: None,
            }))?;
            let rank_oid = txn.new_oid()?;
            txn.put(CatalogObject::Function(Function {
                probin: None,
                oid: rank_oid,
                name: "test_rank".to_string(),
                namespace: ns,
                owner: 10,
                kind: FuncKind::Aggregate,
                language: 12,
                args: vec![FuncArg { name: String::new(), type_oid: oids::ANY, mode: ArgMode::Variadic, default: None }],
                ret: oids::INT8,
                retset: false,
                volatility: FuncVolatility::Immutable,
                strict: false,
                security_definer: false,
                leakproof: false,
                parallel: b'u',
                cost: 1.0,
                rows: 0.0,
                body: "aggregate_dummy".to_string(),
                sql_body: None,
                extensions: Vec::new(),
                config: Vec::new(),
                acl: None,
                depends_on: Vec::new(),
                support: 0,
            }))?;
            txn.put_ext(ExtObject::Aggregate(AggregateDef {
                fnoid: rank_oid,
                kind: b'h',
                num_direct_args: 1,
                transfn: 3971,
                finalfn: 3987,
                combinefn: 0,
                serialfn: 0,
                deserialfn: 0,
                mtransfn: 0,
                minvtransfn: 0,
                mfinalfn: 0,
                finalextra: true,
                mfinalextra: false,
                finalmodify: b'w',
                mfinalmodify: b'w',
                sortop: 0,
                transtype: oids::INTERNAL,
                transspace: 0,
                mtranstype: 0,
                mtransspace: 0,
                initval: None,
                minitval: None,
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

        // Variadic call packed into an ArrayExpr.
        let BoundStatement::Query(q) = crate::bind(&crate::parse_one("SELECT least_agg(1::int8, 2::int8)")?, &ctx)?.statement else {
            panic!("expected query");
        };
        let QueryBody::Select(sel) = q.body else { panic!("expected select") };
        let ExprKind::Aggref(a) = &sel.target_list[0].expr.kind else { panic!("expected aggref") };
        assert!(a.variadic);
        assert_eq!(a.args.len(), 1);
        assert!(matches!(a.args[0].kind, ExprKind::Array(_)));
        assert_eq!(sel.target_list[0].expr.ty.oid, oids::INT8);

        // Explicit VARIADIC array call.
        let BoundStatement::Query(q) = crate::bind(&crate::parse_one("SELECT least_agg(VARIADIC ARRAY[1::int8, 2::int8])")?, &ctx)?.statement else {
            panic!("expected query");
        };
        let QueryBody::Select(sel) = q.body else { panic!("expected select") };
        let ExprKind::Aggref(a) = &sel.target_list[0].expr.kind else { panic!("expected aggref") };
        assert!(a.variadic);
        assert_eq!(a.args.len(), 1);
        assert_eq!(a.args[0].ty.oid, oids::INT8_ARRAY);

        // User-defined hypothetical VARIADIC "any" aggregate with type unification.
        let BoundStatement::Query(q) = crate::bind(
            &crate::parse_one("SELECT test_rank(3.0) WITHIN GROUP (ORDER BY x) FROM (VALUES (1),(2),(3)) v(x)")?,
            &ctx,
        )?
        .statement else {
            panic!("expected query");
        };
        let QueryBody::Select(sel) = q.body else { panic!("expected select") };
        let ExprKind::Aggref(a) = &sel.target_list[0].expr.kind else { panic!("expected aggref") };
        assert_eq!(a.kind, AggKind::Hypothetical);
        assert_eq!(a.direct_args[0].ty.oid, oids::NUMERIC);
        assert_eq!(a.args[0].ty.oid, oids::NUMERIC);

        // Mismatched hypothetical argument count fails with 42883.
        let err = crate::bind(
            &crate::parse_one("SELECT test_rank(1, 2) WITHIN GROUP (ORDER BY x) FROM (VALUES (1)) v(x)")?,
            &ctx,
        )
        .err()
        .expect("mismatched hypothetical args must fail");
        assert_eq!(err.sqlstate, SqlState::UNDEFINED_FUNCTION);

        // Variadic aggregate called as a window function (packed and explicit VARIADIC) + deparse round-trip.
        for (sql, expected_expr) in [
            ("SELECT least_agg(1::int8, 2::int8) OVER ()", "least_agg(VARIADIC ARRAY[(1)::bigint, (2)::bigint]) OVER ()"),
            ("SELECT least_agg(VARIADIC ARRAY[1::int8, 2::int8]) OVER ()", "least_agg(VARIADIC ARRAY[(1)::bigint, (2)::bigint]) OVER ()"),
        ] {
            let BoundStatement::Query(q) = crate::bind(&crate::parse_one(sql)?, &ctx)?.statement else {
                panic!("expected query for {sql}");
            };
            let QueryBody::Select(sel) = &q.body else { panic!("expected select for {sql}") };
            let ExprKind::WindowFunc(wf) = &sel.target_list[0].expr.kind else {
                panic!("expected window func for {sql}");
            };
            assert!(wf.is_agg, "{sql}");
            assert!(wf.variadic, "{sql}");
            assert_eq!(wf.args.len(), 1, "{sql}");
            assert!(matches!(wf.args[0].kind, ExprKind::Array(_)), "{sql}");
            assert_eq!(sel.target_list[0].expr.ty.oid, oids::INT8, "{sql}");
            let deparsed = crate::deparse::query::deparse_viewdef(
                &env,
                &q,
                &[],
                crate::deparse::DeparseOptions::default(),
                &pgarbor_types::context::IoConfig::default(),
            )?;
            assert!(deparsed.contains(expected_expr), "expected {expected_expr:?} in {deparsed:?}");
        }
        Ok(())
    }
}

/// Two explicit collations of a hypothetical argument and its WITHIN GROUP key conflict (42P21), reported at
/// the `COLLATE` clause of the key.
fn hypothetical_collation_check(b: &Binder, key_expr: &Expr, hyp: &BoundArg, key: &BoundArg) -> Result<()> {
    let (Some(hc), Some(kc)) = (explicit_collation(&hyp.expr), explicit_collation(&key.expr)) else {
        return Ok(());
    };
    if hc == kc {
        return Ok(());
    }
    let msg = format!(
        "collation mismatch between explicit collations \"{}\" and \"{}\"",
        collation_name(b, hc)?,
        collation_name(b, kc)?
    );
    let mut inner = key_expr;
    while let Expr::Nested(e) = inner {
        inner = e;
    }
    let pos = match inner {
        Expr::Collate { expr, .. } => super::expr::collate_keyword_pos(b.src, expr),
        _ => super::expr::collate_keyword_pos(b.src, key_expr),
    }
    .or(key.pos);
    Err(diag::with_position(PgError::new(SqlState::COLLATION_MISMATCH, msg), pos))
}

/// Position of the `WITHIN` keyword of the `WITHIN GROUP (ORDER BY ...)` clause whose first sort key
/// is `first`: the last `within` written before the key (only `GROUP (ORDER BY` sits between them).
fn within_keyword_pos(src: &crate::source::SourceMap, first: &Expr) -> Option<u32> {
    let start = src.byte_offset(sqlparser::ast::Spanned::span(first).start)?;
    let head = src.text().get(..start)?.to_ascii_lowercase();
    head.rfind("within").map(|at| src.pos_of_byte(at))
}
