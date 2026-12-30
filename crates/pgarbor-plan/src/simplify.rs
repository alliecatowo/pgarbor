//! Expression simplification: constant folding, boolean normalization, qual splitting (PLN-02).
//! PG reference: `optimizer/util/clauses.c` (`eval_const_expressions`, `simplify_function`,
//! `simplify_op_expr`, `simplify_boolean_equality`, `negate_clause`, `make_ands_explicit`,
//! `make_ands_implicit`), `prepqual.c` (`canonicalize_qual`, `find_duplicate_ors`),
//! `optimizer/util/predtest.c` is out of scope.
//!
//! ## `simplify_expr(st, e)` rules (bottom-up; semantics preserving; evaluation errors propagate):
//! 1. **Folding**: a `FuncCall`/`Op`/`Cast`/`Coalesce`/`NullIf`/`MinMax`/`Case`/`Array`/`Row`/`FieldSelect`/
//!    `Subscript`/`NullTest`/`BooleanTest`/`DistinctFrom`/`ScalarArrayOp` node whose arguments are ALL
//!    `Const` and whose volatility is `Immutable` is replaced by the `Const` it evaluates to
//!    (`pgarbor_types::func::implementation(oid)?.call(..)` with a `FuncCtx` built from
//!    `TypeEnv`=`st.ctx.env`, default `IoConfig`, and a `TestSession`; casts via `cast::apply_cast`).
//!    Errors during folding (`1/0` -> 22012) are returned as-is (PG does the same at plan time).
//!    `Stable` and `Volatile` functions are NOT folded (`now()` stays; PG folds stable functions only
//!    for estimation). Strict functions with a NULL constant argument fold to NULL without calling.
//!    Never fold set-returning functions or anything containing `Param`/`Column`/`OuterRef`/sub-plans.
//!    `Param(n)` nodes become `Const` only when `st.ctx.param_values` is `Some` (custom plan).
//! 2. **Boolean**: flatten nested AND/OR; drop `true` conjuncts / `false` disjuncts; `x AND false` ->
//!    `false`; `x OR true` -> `true`; AND/OR with one remaining operand -> that operand; `NOT NOT x` ->
//!    `x`; `NOT (a = b)` -> `a <> b` and the other comparison negations via the operator's `negator`
//!    (PG `negate_clause` does this for btree comparison operators `=,<>,<,<=,>,>=` of the same type); `NOT (x IS NULL)` -> `x IS NOT NULL`;
//!    `Const(NULL)` operands: `NULL AND false` -> false, `NULL AND true` -> NULL, `NULL OR true` -> true.
//!    `CASE WHEN true THEN a ... END` -> `a`; leading `WHEN false` arms removed; `COALESCE(NULL, x)` ->
//!    `x`; `x IS NULL` on a non-nullable constant -> false.
//! 3. **Casts**: `Cast` of `Const` folded; stacked relabels collapsed; identity casts removed.
//! 4. **SQL functions**: a call is replaced by the body of the function where PostgreSQL does that
//!    (`crate::inline`). A strict user function with a NULL constant argument is NULL.
//!
//! `simplify_expr` must NOT change the result type of any node or reorder side-effecting operands.
//!
//! ## Qual helpers (`split_conjuncts`, `make_and`) are used by pushdown/index/join: fully pure.
//!
//! Implementation note: PG's `eval_const_expressions_mutator` is not a plain bottom-up walk for
//! CASE and COALESCE: a WHEN arm whose condition folds to FALSE/NULL is dropped without simplifying
//! its result, and COALESCE stops at the first non-NULL constant. This module mirrors that laziness
//! (so `CASE WHEN false THEN 1/0 ELSE 1 END` yields 1, as in PG), and it substitutes a constant
//! simple-CASE operand into the `CaseTestValue` placeholders (PG `case_val`).
use std::cmp::Ordering;

use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::{
    JsonCtorKind,
    BoolExpr, BoolOp, BoolTestKind, BooleanTest, BoundExpr, CaseArm, CaseExpr, CastExpr, DistinctFrom,
    CollateExpr, ExprKind, JsonBehavior, NullTest, OpExpr, OpRef, ScalarArrayOp,
};
use pgarbor_types::array::subscript::{self, Subscript};
use pgarbor_types::cast::{apply_cast, CastPlan, CastStep};
use pgarbor_catalog::model::{FuncKind, FuncVolatility, Function};
use pgarbor_types::catalog_data::{builtin_operator, builtin_proc, procs_with_prosrc, Volatility};

/// `pg_language.oid` of `internal`.
const INTERNAL_LANGUAGE: Oid = 12;
use pgarbor_types::compare::cmp_datums;
use pgarbor_types::context::{FuncCtx, TestSession};
use pgarbor_types::func::{self, FuncHandle, FuncImpl};
use pgarbor_types::text::collate::with_collation;
use pgarbor_types::{Datum, TypeEnv, TypeId};

use pgarbor_sql::binder::rule_walk::walk_expr;
use crate::context::{PlanContext, PlannerState};
use crate::index::unread_attnum;

/// Simplify one expression (module docs).
pub fn simplify_expr(st: &mut PlannerState, mut e: BoundExpr) -> Result<BoundExpr> {
    if matches!(e.kind, ExprKind::Const(_)) {
        return Ok(e);
    }
    let ctx = st.ctx;
    // An expression over a grouping expression reads its value (PostgreSQL does from the parser on), so folding must
    // not reach into it: `NOT (NOT a)` over `GROUP BY NOT a` is not `a`. A marker stands for it meanwhile.
    let grouped = &st.grouped_values;
    if !grouped.iter().any(|key| e != *key && e.any(&mut |x| x == key)) {
        return simp(ctx, e, None);
    }
    let marker = |i: usize, ty| BoundExpr::column(0, 0, unread_attnum(i16::try_from(i + 2).unwrap_or(i16::MAX)), ty);
    walk_expr(&mut e, 0, &mut |x, depth| {
        let found = grouped.iter().position(|key| depth == 0 && x == key);
        if let Some(i) = found {
            *x = marker(i, x.ty);
        }
        Ok(found.is_some())
    })?;
    let mut e = simp(ctx, e, None)?;
    walk_expr(&mut e, 0, &mut |x, _| {
        let found = grouped.iter().enumerate().find(|(i, _)| *x == marker(*i, x.ty));
        if let Some((_, key)) = found {
            *x = key.clone();
        }
        Ok(found.is_some())
    })?;
    Ok(e)
}

/// Simplify a list of AND-ed quals: split top-level ANDs into conjuncts, simplify each, drop constant
/// TRUE conjuncts; a constant FALSE/NULL conjunct collapses the list to the single `false` constant
/// (callers then emit a `Result` with one-time filter false).
pub fn simplify_quals(st: &mut PlannerState, quals: Vec<BoundExpr>) -> Result<Vec<BoundExpr>> {
    simplify_quals_inner(st, quals, false)
}

/// Like [`simplify_quals`], for outer-join `ON` clauses where PG preserves `NULL::boolean`
/// instead of folding it to `false` (matching `Join Filter: NULL::boolean`).
pub fn simplify_join_quals(st: &mut PlannerState, quals: Vec<BoundExpr>) -> Result<Vec<BoundExpr>> {
    simplify_quals_inner(st, quals, true)
}

fn simplify_quals_inner(st: &mut PlannerState, quals: Vec<BoundExpr>, keep_null: bool) -> Result<Vec<BoundExpr>> {
    let mut out: Vec<BoundExpr> = Vec::with_capacity(quals.len());
    for q in quals {
        for c in split_conjuncts(q) {
            let s = simplify_expr(st, c)?;
            for part in split_conjuncts(s) {
                if part.is_true_const() {
                    continue;
                }
                if part.is_false_const() || (!keep_null && part.is_null_const()) {
                    return Ok(vec![BoundExpr::bool_const(false)]);
                }
                match without_unmet_arms(part) {
                    Some(part) => out.push(part),
                    None => return Ok(vec![BoundExpr::bool_const(false)]),
                }
            }
        }
    }
    Ok(out)
}

/// A condition without the arms of its OR that are never TRUE, `None` if that is all of them. FALSE and NULL do the
/// same in a condition (PG `canonicalize_qual`).
fn without_unmet_arms(mut q: BoundExpr) -> Option<BoundExpr> {
    use pgarbor_sql::ir::{BoolOp, ExprKind};
    if let ExprKind::Bool(b) = &mut q.kind
        && b.op == BoolOp::Or {
            b.args.retain(|a| !a.is_false_const() && !a.is_null_const());
            if b.args.len() < 2 {
                return b.args.pop();
            }
        }
    Some(q)
}

/// Split an expression into its top-level AND conjuncts (`a AND (b AND c)` -> `[a, b, c]`; any other
/// expression -> one element). Fully implemented.
pub fn split_conjuncts(e: BoundExpr) -> Vec<BoundExpr> {
    use pgarbor_sql::ir::{BoolOp, ExprKind};
    match e.kind {
        ExprKind::Bool(b) if b.op == BoolOp::And => {
            let mut out = Vec::new();
            for a in b.args {
                out.extend(split_conjuncts(a));
            }
            out
        }
        _ => vec![e],
    }
}

/// AND a list back together (`BoundExpr::and_all`), `None` for the empty list.
pub fn make_and(quals: Vec<BoundExpr>) -> Option<BoundExpr> {
    if quals.is_empty() {
        None
    } else {
        Some(BoundExpr::and_all(quals))
    }
}

// ---------------------------------------------------------------------------------------------
// Recursive driver
// ---------------------------------------------------------------------------------------------

/// Simplify `e` bottom-up. `case_val` is the constant simple-CASE operand that `CaseTestValue`
/// placeholders read (PG `context->case_val`); `None` outside a constant-operand CASE.
fn simp(ctx: &PlanContext, e: BoundExpr, case_val: Option<&Datum>) -> Result<BoundExpr> {
    pgarbor_common::stack::check()?;
    // `collation` of the node only holds ICU collations; a built-in one is kept by a COLLATE.
    let explicit = match &e.kind {
        ExprKind::Case(_) | ExprKind::Coalesce(_) => e.explicit_result_collation(),
        _ => None,
    };
    let collation = e.collation;
    let prunes = matches!(&e.kind, ExprKind::Case(_) | ExprKind::Coalesce(_));
    let mut simplified = simp_node(ctx, e, case_val)?.keep_collation(collation);
    // Inputs with conflicting implicit collations leave the result with none, whichever of them survives.
    if prunes && collation == pgarbor_types::oids::INDETERMINATE_COLLATION {
        simplified.collation = collation;
    }
    // CASE and COALESCE determine their result collation before pruning unreachable inputs.
    // The selected expression may carry no explicit collation even when the original did.
    if let Some(explicit) = explicit
        && simplified.explicit_result_collation() != Some(explicit) {
            let ty = simplified.ty;
            let wrapped = BoundExpr::new(ExprKind::Collate(Box::new(CollateExpr { arg: simplified, collation: explicit })), ty);
            return Ok(wrapped.keep_collation(collation));
        }
    Ok(simplified)
}

/// [`simplify_expr`] of the body of a function, inside the simplification of its call.
pub(crate) fn simplify_node(ctx: &PlanContext, e: BoundExpr) -> Result<BoundExpr> {
    simp(ctx, e, None)
}

fn simp_node(ctx: &PlanContext, e: BoundExpr, case_val: Option<&Datum>) -> Result<BoundExpr> {
    let BoundExpr { kind, ty, collation } = e;
    match kind {
        ExprKind::CaseTestValue => Ok(match case_val {
            Some(d) => BoundExpr::constant(d.clone(), ty),
            None => BoundExpr { kind: ExprKind::CaseTestValue, ty, collation: 0 },
        }),
        ExprKind::Case(c) => simp_case(ctx, *c, ty, case_val),
        ExprKind::Coalesce(args) => simp_coalesce(ctx, args, ty, case_val),
        kind @ ExprKind::SqlJson(_) => simp_json(ctx, BoundExpr { kind, ty, collation }, case_val),
        kind => {
            let e = BoundExpr { kind, ty, collation }.map_children(&mut |c| simp(ctx, c, case_val))?;
            let e = uncheck_dummy_domain(ctx, e);
            if let Some(d) = try_fold(ctx, &e)? {
                return Ok(BoundExpr::constant(d, ty));
            }
            if never_called(&e) {
                // The plan holds no call, and still depends on the function: CREATE OR REPLACE can end its strictness.
                match &e.kind {
                    ExprKind::FuncCall(f) => ctx.functions.note_folded(f.func),
                    ExprKind::Op(o) => ctx.functions.note_folded(o.op.proc),
                    _ => {}
                }
                return Ok(BoundExpr::constant(Datum::Null, ty));
            }
            if let ExprKind::FuncCall(call) = &e.kind
                && let Some(value) = crate::inline::simplify_call(ctx, call, ty, e.collation)? {
                    return Ok(value);
                }
            if let ExprKind::Op(op) = &e.kind {
                if let Some(value) = crate::inline::simplify_operator(ctx, op, ty, e.collation)? {
                    return Ok(value);
                }
                if let Some(value) = crate::range_support::simplify_containment(ctx, op)? {
                    return Ok(value);
                }
            }
            Ok(rewrite(ctx, e))
        }
    }
}

/// A SQL/JSON function. The coercion of a JSON `DEFAULT` to another type happens when the value is used, and
/// fails only then (PG makes it a `JsonCoercion`, which is never folded): only what is coerced is simplified.
fn simp_json(ctx: &PlanContext, mut e: BoundExpr, case_val: Option<&Datum>) -> Result<BoundExpr> {
    let is_json = |ty: pgarbor_types::TypeId| matches!(ty.oid, pgarbor_types::oids::JSON | pgarbor_types::oids::JSONB);
    let mut kept = [None, None];
    if let ExprKind::SqlJson(json) = &mut e.kind {
        for (slot, behavior) in kept.iter_mut().zip([&mut json.on_empty, &mut json.on_error]) {
            if let Some(JsonBehavior::Default(d)) = behavior
                && matches!(&d.kind, ExprKind::Cast(c) if is_json(c.arg.ty) && !is_json(d.ty)) {
                    let ty = d.ty;
                    *slot = Some(std::mem::replace(&mut **d, BoundExpr::constant(Datum::Null, ty)));
                }
        }
    }
    let mut e = e.map_children(&mut |c| simp(ctx, c, case_val))?;
    if let ExprKind::SqlJson(json) = &mut e.kind {
        for (slot, behavior) in kept.into_iter().zip([&mut json.on_empty, &mut json.on_error]) {
            if let (Some(mut cast), Some(JsonBehavior::Default(d))) = (slot, behavior) {
                if let ExprKind::Cast(c) = &mut cast.kind {
                    let ty = c.arg.ty;
                    let arg = std::mem::replace(&mut c.arg, BoundExpr::constant(Datum::Null, ty));
                    c.arg = simp(ctx, arg, case_val)?;
                }
                **d = cast;
            }
        }
    }
    Ok(e)
}

/// A strict function or operator with a NULL argument gives NULL without being called, whatever the other arguments
/// are (PG `evaluate_function`).
fn never_called(e: &BoundExpr) -> bool {
    let null = |args: &[BoundExpr]| args.iter().any(|a| matches!(a.as_const(), Some(Datum::Null)));
    match &e.kind {
        ExprKind::FuncCall(f) => f.strict && !f.retset && null(&f.args),
        ExprKind::Op(o) => o.op.strict && null(&o.args),
        _ => false,
    }
}

/// PG `eval_const_expressions` CASE handling (clauses.c, `T_CaseExpr`).
fn simp_case(ctx: &PlanContext, c: CaseExpr, ty: TypeId, case_val: Option<&Datum>) -> Result<BoundExpr> {
    let CaseExpr { arg, arms, default } = c;
    let new_arg: Option<BoundExpr> = match arg {
        Some(a) => Some(simp(ctx, *a, case_val)?),
        None => None,
    };
    // A constant operand is substituted into the arms and dropped from the CASE.
    let inner_const: Option<Datum> = match &new_arg {
        Some(a) => a.as_const().cloned(),
        None => None,
    };
    let (arg_out, inner_val): (Option<BoundExpr>, Option<Datum>) = match inner_const {
        Some(d) => (None, Some(d)),
        None => (new_arg, None),
    };
    let inner_ref: Option<&Datum> = inner_val.as_ref();

    let mut kept: Vec<CaseArm> = Vec::with_capacity(arms.len());
    let mut true_result: Option<BoundExpr> = None;
    for arm in arms {
        let CaseArm { cond, result } = arm;
        let cond = simp(ctx, cond, inner_ref)?;
        // FALSE or NULL: the arm is dropped without simplifying its result (PG).
        let const_cond: Option<bool> = match cond.as_const() {
            Some(Datum::Bool(b)) => Some(*b),
            Some(_) => Some(false),
            None => None,
        };
        match const_cond {
            Some(false) => continue,
            Some(true) => {
                true_result = Some(simp(ctx, result, inner_ref)?);
                break;
            }
            None => {
                let result = simp(ctx, result, inner_ref)?;
                kept.push(CaseArm { cond, result });
            }
        }
    }

    let default_out: Option<BoundExpr> = match true_result {
        Some(r) => Some(r),
        None => match default {
            Some(d) => Some(simp(ctx, *d, inner_ref)?),
            None => None,
        },
    };

    if kept.is_empty() {
        return Ok(match default_out {
            Some(d) => d,
            None => BoundExpr::null(ty),
        });
    }
    Ok(BoundExpr {
        kind: ExprKind::Case(Box::new(CaseExpr {
            arg: arg_out.map(Box::new),
            arms: kept,
            default: default_out.map(Box::new),
        })),
        ty,
        collation: 0,
    })
}

/// PG `eval_const_expressions` COALESCE handling: NULL constants are dropped, the first non-NULL
/// constant ends the list (later arguments are not simplified at all). A list with one argument left stays a
/// COALESCE.
fn simp_coalesce(ctx: &PlanContext, args: Vec<BoundExpr>, ty: TypeId, case_val: Option<&Datum>) -> Result<BoundExpr> {
    let mut out: Vec<BoundExpr> = Vec::with_capacity(args.len());
    for a in args {
        let s = simp(ctx, a, case_val)?;
        // 0 = NULL constant, 1 = non-NULL constant, 2 = anything else.
        let class: u8 = match s.as_const() {
            Some(d) if d.is_null() => 0,
            Some(_) => 1,
            None => 2,
        };
        match class {
            0 => continue,
            1 => {
                if out.is_empty() {
                    return Ok(s);
                }
                out.push(s);
                break;
            }
            _ => out.push(s),
        }
    }
    if out.is_empty() {
        return Ok(BoundExpr::null(ty));
    }
    Ok(BoundExpr { kind: ExprKind::Coalesce(out), ty, collation: 0 })
}

// ---------------------------------------------------------------------------------------------
// Constant folding
// ---------------------------------------------------------------------------------------------

/// Evaluate `e` when it is a foldable constant expression. `Ok(None)` = not foldable (keep the node).
/// Only the node itself is inspected: its children were already simplified.
fn try_fold(ctx: &PlanContext, e: &BoundExpr) -> Result<Option<Datum>> {
    match &e.kind {
        ExprKind::Param(n) => Ok(ctx
            .param_values
            .as_ref()
            .and_then(|vals| vals.get((*n as usize).wrapping_sub(1)).cloned())),
        ExprKind::FuncCall(f) => {
            // `f(VARIADIC arr)` is left to the executor, which unpacks the array for VARIADIC "any"
            // procs (`eval_call::eval_func_call`); `fold_call` does not do that.
            if f.retset || f.variadic || f.volatility != Volatility::Immutable || reads_time_zone(f.func) {
                return Ok(None);
            }
            if let Some(d) = fold_call(ctx, f.func, f.input_collation, &f.args, e.ty)? {
                return Ok(Some(d));
            }
            if f.func >= pgarbor_common::FIRST_NORMAL_OID {
                return Ok(fold_plpgsql_call(ctx, f.func, f.input_collation, f.strict, &f.args, e.ty));
            }
            Ok(None)
        }
        ExprKind::Op(o) => {
            if o.op.volatility != Volatility::Immutable {
                return Ok(None);
            }
            if let Some(d) = fold_call(ctx, o.op.proc, o.op.collation, &o.args, e.ty)? {
                return Ok(Some(d));
            }
            if o.op.proc >= pgarbor_common::FIRST_NORMAL_OID {
                return Ok(fold_plpgsql_call(ctx, o.op.proc, o.op.collation, o.op.strict, &o.args, e.ty));
            }
            Ok(None)
        }
        ExprKind::DistinctFrom(d) => {
            if d.eq.volatility != Volatility::Immutable || d.eq.collation != 0 {
                return Ok(None);
            }
            let (l, r) = match (d.left.as_const(), d.right.as_const()) {
                (Some(l), Some(r)) => (l, r),
                _ => return Ok(None),
            };
            let distinct = if l.is_null() && r.is_null() {
                false
            } else if l.is_null() || r.is_null() {
                true
            } else {
                let h = match scalar_handle(ctx, d.eq.proc) {
                    Some(h) => h,
                    None => return Ok(None),
                };
                let eq = invoke(ctx, &h, &[l.clone(), r.clone()], &[d.left.ty, d.right.ty], TypeId::BOOL)?;
                !matches!(eq, Datum::Bool(true))
            };
            Ok(Some(Datum::Bool(if d.negated { !distinct } else { distinct })))
        }
        ExprKind::NullIf(n) => {
            if n.eq.volatility != Volatility::Immutable || n.eq.collation != 0 {
                return Ok(None);
            }
            let (l, r) = match (n.left.as_const(), n.right.as_const()) {
                (Some(l), Some(r)) => (l, r),
                _ => return Ok(None),
            };
            if l.is_null() {
                return Ok(Some(Datum::Null));
            }
            if r.is_null() {
                return Ok(Some(l.clone()));
            }
            let h = match scalar_handle(ctx, n.eq.proc) {
                Some(h) => h,
                None => return Ok(None),
            };
            let eq = invoke(ctx, &h, &[l.clone(), r.clone()], &[n.left.ty, n.right.ty], TypeId::BOOL)?;
            Ok(Some(if matches!(eq, Datum::Bool(true)) { Datum::Null } else { l.clone() }))
        }
        ExprKind::ScalarArrayOp(s) => fold_saop(ctx, s),
        // A text read as json is a cast through input and output functions (PG folds it the same
        // way); a `bytea` one goes through `convert_from`, which is stable.
        ExprKind::JsonCtor(j) if matches!(j.kind, JsonCtorKind::Format { .. }) => {
            match j.args.first().and_then(|a| a.as_const()) {
                Some(Datum::Text(text)) => {
                    pgarbor_types::json::parse::validate_json(text)?;
                    Ok(Some(Datum::Json(text.clone())))
                }
                Some(Datum::Null) => Ok(Some(Datum::Null)),
                _ => Ok(None),
            }
        }
        ExprKind::Cast(c) => {
            let v = match c.arg.as_const() {
                Some(v) => v,
                None => return Ok(None),
            };
            if !cast_foldable_in(ctx, &c.plan) || element_rights_withdrawn(ctx, &c.plan) {
                return Ok(None);
            }
            with_ctx(ctx, &[c.arg.ty], e.ty, |fc| apply_cast(&c.plan, v.clone(), fc)).map(Some)
        }
        ExprKind::Array(a) => {
            let items = match const_values(&a.elements) {
                Some(v) => v,
                None => return Ok(None),
            };
            // Without multidims, array-valued elements would need dimension merging: leave those alone.
            // An `int2vector` (22) or `oidvector` (30) is one value, although it is stored as an array.
            if !a.multidims && !matches!(a.elem_type, 22 | 30) && items.iter().any(|d| matches!(d, Datum::Array(_))) {
                return Ok(None);
            }
            let arr = subscript::construct(a.elem_type, items, a.multidims)?;
            Ok(Some(Datum::Array(Box::new(arr))))
        }
        ExprKind::Row(r) => {
            let stamped = |values| Datum::Record(pgarbor_types::record_version::planned(ctx.env, e.ty, r.version, values));
            Ok(const_values(&r.args).map(stamped))
        }
        ExprKind::FieldSelect(f) => match f.arg.as_const() {
            None => Ok(None),
            Some(Datum::Null) => Ok(Some(Datum::Null)),
            Some(Datum::Record(items)) => Ok(items.get((f.field as usize).wrapping_sub(1)).cloned()),
            Some(_) => Ok(None),
        },
        ExprKind::Subscript(s) => {
            if s.is_slice {
                return Ok(None);
            }
            let arr = match s.array.as_const() {
                Some(v) => v,
                None => return Ok(None),
            };
            let mut subs: Vec<Option<Subscript>> = Vec::with_capacity(s.subscripts.len());
            for item in &s.subscripts {
                if item.upper.is_some() {
                    return Ok(None);
                }
                let idx = match item.lower.as_ref().and_then(|x| x.as_const()) {
                    Some(v) => v,
                    None => return Ok(None),
                };
                match idx {
                    Datum::Null => subs.push(None),
                    Datum::Int4(i) => subs.push(Some(Subscript::Index(*i))),
                    _ => return Ok(None),
                }
            }
            match arr {
                Datum::Null => Ok(Some(Datum::Null)),
                Datum::Array(a) => subscript::fetch(a, &subs).map(Some),
                _ => Ok(None),
            }
        }
        // A result type without a comparison is left to the executor, which reports it.
        ExprKind::MinMax(m) if e.collation == 0 && pgarbor_types::compare::has_default_comparison(ctx.env, e.ty.oid) => {
            let vals = match const_values(&m.args) {
                Some(v) => v,
                None => return Ok(None),
            };
            // NULL arguments are ignored; the result is NULL only when every argument is NULL.
            let mut best: Option<Datum> = None;
            for v in vals {
                if v.is_null() {
                    continue;
                }
                best = match best {
                    None => Some(v),
                    Some(cur) => {
                        let ord = cmp_datums(ctx.env, e.ty, &v, &cur)?;
                        let take_new = if m.greatest { ord == Ordering::Greater } else { ord == Ordering::Less };
                        Some(if take_new { v } else { cur })
                    }
                };
            }
            Ok(Some(best.unwrap_or(Datum::Null)))
        }
        ExprKind::NullTest(n) => {
            if n.row_semantics {
                return Ok(None);
            }
            match n.arg.as_const() {
                Some(d) => Ok(Some(Datum::Bool(if n.is_null { d.is_null() } else { !d.is_null() }))),
                None => Ok(None),
            }
        }
        ExprKind::BooleanTest(b) => {
            let v: Option<bool> = match b.arg.as_const() {
                Some(Datum::Bool(x)) => Some(*x),
                Some(Datum::Null) => None,
                _ => return Ok(None),
            };
            let r = match b.test {
                BoolTestKind::IsTrue => v == Some(true),
                BoolTestKind::IsNotTrue => v != Some(true),
                BoolTestKind::IsFalse => v == Some(false),
                BoolTestKind::IsNotFalse => v != Some(false),
                BoolTestKind::IsUnknown => v.is_none(),
                BoolTestKind::IsNotUnknown => v.is_some(),
            };
            Ok(Some(Datum::Bool(r)))
        }
        _ => Ok(None),
    }
}


#[path = "simplify_fold.rs"]
mod simplify_fold;
pub(crate) use simplify_fold::fold_call;
use simplify_fold::{
    cast_foldable_in, const_values, element_rights_withdrawn, fold_plpgsql_call, fold_saop, invoke,
    reads_time_zone, rewrite, scalar_handle, uncheck_dummy_domain, with_ctx,
};

#[cfg(test)]
#[path = "simplify_tests.rs"]
mod tests;
