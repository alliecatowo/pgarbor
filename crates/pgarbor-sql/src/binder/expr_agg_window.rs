//! Window function and `GROUPING()` binding, plus variadic aggregate argument packing.
use pgarbor_common::ids::FIRST_NORMAL_OID;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::catalog_data::{builtin_aggregate, AggKind, ProcKind};
use pgarbor_types::resolve::func::ResolvedFunc;
use pgarbor_types::TypeId;
use sqlparser::ast::{Expr, Function, FunctionArg, FunctionArgExpr, WindowType};

use super::super::context::{Binder, BoundArg, ExprCtx};
use super::super::expr::bind_expr;
use super::super::expr_func;
use super::super::window::{bind_window_spec, check_inline_frame};
use super::expr_agg_helpers::{
    aggregate_level, arg_list, at, bare_name, bind_filter, call_clauses, coerce_arg, distinct_flag,
    grouping_not_allowed, is_star_call, qualified_name,
};
use crate::binder::rule_walk::walk_expr;
use crate::diag;
use crate::ir::{BoundExpr, ExprKind, GroupingExpr, WindowFunc};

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

    let variadic_kw = expr_func::variadic_call(f, pos)?;
    // Grouped aggregates in these arguments are evaluated before the window call.
    let mut arg_exprs = Vec::with_capacity(args.len());
    let mut ret = resolved.ret;
    let mut packed = false;
    if !is_agg && resolved.oid >= FIRST_NORMAL_OID {
        // A declared window function takes named arguments and defaults as any function does.
        let name = bare_name(&f.name);
        let call = expr_func::build_call(b, resolved, &name, args.to_vec(), variadic_kw, false, pos, ec)?;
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
pub(super) fn pack_variadic_agg_args(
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
