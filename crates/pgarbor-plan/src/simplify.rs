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
    if let ExprKind::Bool(b) = &mut q.kind {
        if b.op == BoolOp::Or {
            b.args.retain(|a| !a.is_false_const() && !a.is_null_const());
            if b.args.len() < 2 {
                return b.args.pop();
            }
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
    if let Some(explicit) = explicit {
        if simplified.explicit_result_collation() != Some(explicit) {
            let ty = simplified.ty;
            let wrapped = BoundExpr::new(ExprKind::Collate(Box::new(CollateExpr { arg: simplified, collation: explicit })), ty);
            return Ok(wrapped.keep_collation(collation));
        }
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
            if let ExprKind::FuncCall(call) = &e.kind {
                if let Some(value) = crate::inline::simplify_call(ctx, call, ty, e.collation)? {
                    return Ok(value);
                }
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
            if let Some(JsonBehavior::Default(d)) = behavior {
                if matches!(&d.kind, ExprKind::Cast(c) if is_json(c.arg.ty) && !is_json(d.ty)) {
                    let ty = d.ty;
                    *slot = Some(std::mem::replace(&mut **d, BoundExpr::constant(Datum::Null, ty)));
                }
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

/// Fold a call of immutable builtin `proc` whose arguments are all constants.
pub(crate) fn fold_call(
    ctx: &PlanContext,
    proc: Oid,
    collation: Oid,
    args: &[BoundExpr],
    result_ty: TypeId,
) -> Result<Option<Datum>> {
    // Whether the lack of a collation matters is known when the call runs.
    if collation == pgarbor_types::oids::INDETERMINATE_COLLATION {
        return Ok(None);
    }
    let vals = match const_values(args) {
        Some(v) => v,
        None => return Ok(None),
    };
    let h = match scalar_handle(ctx, proc) {
        Some(h) => h,
        None => return Ok(None),
    };
    let types: Vec<TypeId> = args.iter().map(|a| a.ty).collect();
    with_ctx(ctx, &types, result_ty, |fc| {
        with_collation(fc.env, collation, |env| h.call(&vals, &FuncCtx { env, collation, ..*fc }))
    })
    .map(Some)
}

/// Fold a call of an immutable, non-SRF PL/pgSQL function via the host-installed callback
/// (`context::try_eval_plpgsql`). Returns `None` cleanly when no callback is installed,
/// arguments are not all constants, metadata disqualifies folding, or execution errors.
fn fold_plpgsql_call(
    ctx: &PlanContext,
    proc: Oid,
    collation: Oid,
    strict: bool,
    args: &[BoundExpr],
    result_ty: TypeId,
) -> Option<Datum> {
    if collation == pgarbor_types::oids::INDETERMINATE_COLLATION || result_ty.oid == pgarbor_types::oids::RECORD {
        return None;
    }
    let f = ctx.env.snapshot().function(proc)?;
    if f.language != pgarbor_catalog::builtin::LANG_PLPGSQL
        || f.kind != FuncKind::Function
        || f.retset
        || f.volatility != FuncVolatility::Immutable
        || f.security_definer
        || f.acl.is_some()
        || !f.config.is_empty()
    {
        return None;
    }
    let vals = const_values(args)?;
    if strict && vals.iter().any(Datum::is_null) {
        ctx.functions.note_folded(proc);
        return Some(Datum::Null);
    }
    let arg_types: Vec<TypeId> = args.iter().map(|a| a.ty).collect();
    let out = crate::context::try_eval_plpgsql(proc, &vals, &arg_types, result_ty, collation)?;
    ctx.functions.note_folded(proc);
    Some(out)
}

/// `x op ANY/ALL (array)` with constant operands (PG `ExecEvalScalarArrayOp` semantics).
fn fold_saop(ctx: &PlanContext, s: &ScalarArrayOp) -> Result<Option<Datum>> {
    if s.op.volatility != Volatility::Immutable || s.op.collation != 0 {
        return Ok(None);
    }
    let lv = match s.left.as_const() {
        Some(v) => v,
        None => return Ok(None),
    };
    let rv = match s.right.as_const() {
        Some(v) => v,
        None => return Ok(None),
    };
    let arr = match rv {
        Datum::Null => return Ok(Some(Datum::Null)),
        Datum::Array(a) => a,
        _ => return Ok(None),
    };
    if arr.items.is_empty() {
        return Ok(Some(Datum::Bool(!s.use_or)));
    }
    if lv.is_null() && s.op.strict {
        return Ok(Some(Datum::Null));
    }
    let h = match scalar_handle(ctx, s.op.proc) {
        Some(h) => h,
        None => return Ok(None),
    };
    let types = [s.left.ty, pgarbor_types::anon_record::element_type(s.right.ty, arr.elem)];
    let mut has_null = false;
    for item in &arr.items {
        let r = invoke(ctx, &h, &[lv.clone(), item.clone()], &types, TypeId::BOOL)?;
        match r {
            Datum::Null => has_null = true,
            Datum::Bool(b) => {
                if b == s.use_or {
                    return Ok(Some(Datum::Bool(s.use_or)));
                }
            }
            _ => return Ok(None),
        }
    }
    Ok(Some(if has_null { Datum::Null } else { Datum::Bool(!s.use_or) }))
}

/// PostgreSQL marks `age(timestamptz, timestamptz)` immutable although it subtracts the fields of
/// the session's local time, so it cannot be folded with the pinned settings of [`with_ctx`].
fn reads_time_zone(proc: Oid) -> bool {
    const TIMESTAMPTZ_AGE: Oid = 1199;
    proc == TIMESTAMPTZ_AGE
}

/// Datum values of `args` when every argument is a constant.
fn const_values(args: &[BoundExpr]) -> Option<Vec<Datum>> {
    args.iter().map(|a| a.as_const().cloned()).collect()
}

/// The builtin implementation of `proc` when it is a plain scalar function (else `None`: the node
/// is left for the executor, which reports the same error at run time). A routine with a stored ACL
/// is also left for it: the executor checks EXECUTE.
fn scalar_handle(ctx: &PlanContext, proc: Oid) -> Option<FuncHandle> {
    if ctx.env.snapshot().builtin_routine_acl(proc).is_some() {
        return None;
    }
    if let Some(function) = ctx.env.snapshot().function(proc) {
        return range_constructor(function);
    }
    match func::implementation(proc) {
        Ok(h) => {
            let is_scalar = matches!(h.imp, FuncImpl::Scalar(_));
            if is_scalar {
                Some(h)
            } else {
                None
            }
        }
        Err(_) => None,
    }
}

/// The constructor `CREATE TYPE ... AS RANGE` made: a `LANGUAGE internal` function that PG folds like any other
/// immutable one. With privileges of its own it is left to the executor, which checks them.
fn range_constructor(f: &Function) -> Option<FuncHandle> {
    if f.language != INTERNAL_LANGUAGE || f.acl.is_some() || !f.config.is_empty() || f.security_definer {
        return None;
    }
    if !f.body.starts_with("range_constructor") {
        return None;
    }
    let proc = procs_with_prosrc(&f.body).find(|p| p.nargs as usize == f.args.len())?;
    func::implementation_for(proc).ok()
}

/// Run `f` with a function context for constant evaluation: catalog types from the planner's
/// environment, the session's I/O settings (PG folds with them too, e.g. `max_stack_depth` in a json
/// cast), and a deterministic session.
fn with_ctx<R>(
    ctx: &PlanContext,
    arg_types: &[TypeId],
    result_type: TypeId,
    f: impl FnOnce(&FuncCtx) -> Result<R>,
) -> Result<R> {
    let io = &ctx.options.io_config;
    let session = TestSession::default();
    let fctx = FuncCtx { env: ctx.env, io, session: &session, arg_types, result_type, collation: 0 };
    let out = f(&fctx);
    ctx.notices.borrow_mut().append(&mut session.notices.borrow_mut());
    out
}

fn invoke(
    ctx: &PlanContext,
    h: &FuncHandle,
    args: &[Datum],
    arg_types: &[TypeId],
    result_type: TypeId,
) -> Result<Datum> {
    with_ctx(ctx, arg_types, result_type, |fc| h.call(args, fc))
}

/// An array coercion over functions whose EXECUTE privilege somebody has changed is left to the executor,
/// which checks it (`ExecInitFunc`).
fn element_rights_withdrawn(ctx: &PlanContext, plan: &CastPlan) -> bool {
    if !plan.steps.iter().any(|s| matches!(s, CastStep::ArrayCoerce { .. })) {
        return false;
    }
    let mut withdrawn = false;
    plan.for_each_step(&mut |_, step| {
        if let CastStep::Func { proc, .. } = step {
            withdrawn |= ctx.env.snapshot().builtin_routine_acl(*proc).is_some();
        }
    });
    withdrawn
}

/// A cast can be folded when evaluating it at plan time cannot differ from run time: every
/// function is immutable, no domain constraint is pending, and no text-to-clock input (which reads
/// the transaction clock for 'now', 'today', ...) is involved.
fn cast_foldable(plan: &CastPlan) -> bool {
    plan.steps.iter().all(step_foldable)
}

fn cast_foldable_in(ctx: &PlanContext, plan: &CastPlan) -> bool {
    plan.steps.iter().all(|step| match step {
        CastStep::RecordCoerce { .. } if ctx.env.rowtype_inherits(plan.from.oid, plan.to.oid) => {
            let (Some(from_fields), Some(to_fields)) = (
                ctx.env.composite_fields(plan.from.oid),
                ctx.env.composite_fields(plan.to.oid),
            ) else {
                return false;
            };
            to_fields.iter().filter(|tf| !tf.dropped).all(|tf| {
                from_fields
                    .iter()
                    .find(|sf| !sf.dropped && sf.name == tf.name)
                    .and_then(|sf| pgarbor_types::cast::plan_cast(ctx.env, sf.type_id, tf.type_id, plan.context).ok())
                    .is_some_and(|fp| cast_foldable_in(ctx, &fp))
            })
        }
        other => step_foldable(other),
    })
}

fn step_foldable(step: &CastStep) -> bool {
    match step {
        CastStep::Relabel | CastStep::Typmod { .. } => true,
        CastStep::DomainCheck { .. } | CastStep::RecordCoerce { .. } => false,
        CastStep::Func { proc, .. } => match builtin_proc(*proc) {
            Some(p) => p.volatility == Volatility::Immutable,
            None => false,
        },
        // Date/time I/O depends on DateStyle/TimeZone/IntervalStyle in either
        // direction. Bytea output depends on bytea_output, float output on extra_float_digits.
        CastStep::ViaIo { from, to } => {
            !prints_floats(from.oid)
                && !(is_text_like(from.oid) && is_clock_type(to.oid))
                && !(is_clock_type(from.oid) && is_text_like(to.oid))
                && !(from.oid == TypeId::INTERVAL.oid && is_text_like(to.oid))
                && !(is_text_like(from.oid) && to.oid == TypeId::INTERVAL.oid)
                && from.oid != TypeId::BYTEA.oid
                // `record_in` and `record_out` are STABLE (as are the I/O functions of most other user-defined types):
                // a composite constant is read with the definition its type has at run time.
                && !((from.oid == TypeId::RECORD.oid || from.oid >= 10000) && is_text_like(to.oid))
                && !((is_text_like(from.oid) || from.oid == pgarbor_types::oids::CSTRING)
                    && (to.oid == TypeId::RECORD.oid || to.oid >= 10000))
                // `array_in` and `array_out` are STABLE.
                && !is_array(from.oid)
                && !is_array(to.oid)
        }
        CastStep::ArrayCoerce { elem_plan } => cast_foldable(elem_plan),
    }
}

/// Types whose output function reads extra_float_digits: the floats, the geometric types, arrays of
/// either, and anonymous records, which may hold them.
fn prints_floats(oid: Oid) -> bool {
    matches!(oid, 700 | 701 | 1021 | 1022 | 600..=604 | 628 | 718 | 629 | 719 | 1017..=1020 | 1027 | 2249)
}

fn is_array(oid: Oid) -> bool {
    pgarbor_types::catalog_data::builtin_type(oid).is_some_and(|t| t.input == "array_in")
}

fn is_text_like(oid: Oid) -> bool {
    [TypeId::TEXT.oid, TypeId::VARCHAR.oid, TypeId::BPCHAR.oid, TypeId::NAME.oid, TypeId::UNKNOWN.oid]
        .contains(&oid)
}

fn is_clock_type(oid: Oid) -> bool {
    [TypeId::DATE.oid, TypeId::TIME.oid, TypeId::TIMETZ.oid, TypeId::TIMESTAMP.oid, TypeId::TIMESTAMPTZ.oid]
        .contains(&oid)
}

// ---------------------------------------------------------------------------------------------
// Structural rewrites (no evaluation)
// ---------------------------------------------------------------------------------------------

/// Structural rewrites of a node whose children are already simplified.
fn rewrite(ctx: &PlanContext, e: BoundExpr) -> BoundExpr {
    let BoundExpr { kind, ty, collation } = e;
    match kind {
        ExprKind::Bool(b) => {
            let BoolExpr { op, args } = *b;
            match op {
                BoolOp::And => simplify_bool(args, ty, true),
                BoolOp::Or => simplify_bool(args, ty, false),
                BoolOp::Not => {
                    if args.len() == 1 {
                        let mut args = args;
                        negate(args.remove(0))
                    } else {
                        BoundExpr { kind: ExprKind::Bool(Box::new(BoolExpr { op, args })), ty, collation: 0 }
                    }
                }
            }
        }
        ExprKind::Cast(c) => rewrite_cast(*c, ty),
        ExprKind::NullTest(test) => split_row_test(*test, ty),
        ExprKind::FieldSelect(f) => simplify_field_select(ctx, *f, ty, collation),
        ExprKind::Op(o) => truth_comparison(*o).unwrap_or_else(|o| BoundExpr { kind: ExprKind::Op(Box::new(o)), ty, collation }),
        kind => BoundExpr { kind, ty, collation },
    }
}

/// Optimize field selection from a whole-row `Column` into a simple `Column` (matching PG
/// `clauses.c:3455-3485`), or extract the selected field directly from a `Row(...)` constructor
/// when no sibling field is volatile or contains a subplan.
fn simplify_field_select(ctx: &PlanContext, f: pgarbor_sql::ir::FieldSelect, ty: TypeId, collation: Oid) -> BoundExpr {
    if f.field > 0
        && let ExprKind::Column(c) = &f.arg.kind
        && c.levels_up == 0
        && c.attnum == 0
        && let Some(idx) = usize::try_from(f.field - 1).ok()
        && let Some(fields) = pgarbor_types::TypeEnv::composite_fields(ctx.env, f.arg.ty.oid)
        && let Some(field) = fields.get(idx)
        && !field.dropped
        && field.type_id.oid == ty.oid
        && field.type_id.typmod == ty.typmod
        && field.collation == collation
    {
        return BoundExpr::column(c.levels_up, c.rt_index, f.field, ty).collated(collation);
    }
    if let ExprKind::Row(row) = &f.arg.kind
        && !row.explicit_cast
        && row.version.is_none()
        && let Some(idx) = usize::try_from(f.field).ok().and_then(|n| n.checked_sub(1))
        && idx < row.args.len()
        && row.args[idx].ty.oid == ty.oid
        && row.args.iter().enumerate().all(|(i, a)| {
            i == idx
                || (a.volatility() == Volatility::Immutable
                    && !a.any(&mut |x| matches!(x.kind, ExprKind::SubLink(_) | ExprKind::SubPlan(_))))
        })
    {
        return row.args[idx].clone();
    }
    BoundExpr { kind: ExprKind::FieldSelect(Box::new(f)), ty, collation }
}

/// `x = true`, `x <> false` as `x`, and `x = false`, `x <> true` as `NOT x` (PG `simplify_boolean_equality`).
fn truth_comparison(mut o: OpExpr) -> std::result::Result<BoundExpr, OpExpr> {
    let equal = match o.op.op {
        BOOL_EQUAL => true,
        BOOL_NOT_EQUAL => false,
        _ => return Err(o),
    };
    let constant = |e: &BoundExpr| match e.as_const() {
        Some(Datum::Bool(b)) => Some(*b),
        _ => None,
    };
    let (at, truth) = match o.args.as_slice() {
        [left, right] => match (constant(left), constant(right)) {
            (Some(truth), _) => (1, truth),
            (None, Some(truth)) => (0, truth),
            (None, None) => return Err(o),
        },
        _ => return Err(o),
    };
    let tested = o.args.swap_remove(at);
    Ok(if truth == equal { tested } else { negate(tested) })
}

/// `boolean = boolean` and `boolean <> boolean`.
const BOOL_EQUAL: Oid = 91;
const BOOL_NOT_EQUAL: Oid = 85;

/// AND (`is_and`) or OR of `args`: flatten same-operator children, absorb constants.
/// A test of a `ROW(..)` for NULL is one test of each field (PG `eval_const_expressions_mutator`, `T_NullTest`): a
/// constant field answers at once or drops out, and the others are tested as values, not as rows.
fn split_row_test(test: NullTest, ty: TypeId) -> BoundExpr {
    let NullTest { arg, is_null, row_semantics } = test;
    match arg.kind {
        ExprKind::Row(row) if row_semantics => {
            let mut tests = Vec::with_capacity(row.args.len());
            for field in row.args {
                match field.as_const() {
                    Some(d) if d.is_null() != is_null => return BoundExpr::constant(Datum::Bool(false), ty),
                    Some(_) => {}
                    None => {
                        let test = NullTest { arg: field, is_null, row_semantics: false };
                        tests.push(BoundExpr { kind: ExprKind::NullTest(Box::new(test)), ty, collation: 0 });
                    }
                }
            }
            simplify_bool(tests, ty, true)
        }
        kind => {
            let arg = BoundExpr { kind, ty: arg.ty, collation: arg.collation };
            BoundExpr { kind: ExprKind::NullTest(Box::new(NullTest { arg, is_null, row_semantics })), ty, collation: 0 }
        }
    }
}

fn simplify_bool(args: Vec<BoundExpr>, ty: TypeId, is_and: bool) -> BoundExpr {
    let mut out: Vec<BoundExpr> = Vec::with_capacity(args.len());
    let mut have_null = false;
    let mut forced = false;
    for a in args {
        absorb(a, is_and, &mut out, &mut have_null, &mut forced);
    }
    if forced {
        // AND absorbs to FALSE, OR to TRUE.
        return BoundExpr::constant(Datum::Bool(!is_and), ty);
    }
    if have_null {
        out.push(BoundExpr::null(ty));
    }
    match out.len() {
        0 => BoundExpr::constant(Datum::Bool(is_and), ty),
        1 => out.remove(0),
        _ => BoundExpr {
            kind: ExprKind::Bool(Box::new(BoolExpr {
                op: if is_and { BoolOp::And } else { BoolOp::Or },
                args: out,
            })),
            ty,
            collation: 0,
        },
    }
}

fn absorb(e: BoundExpr, is_and: bool, out: &mut Vec<BoundExpr>, have_null: &mut bool, forced: &mut bool) {
    let BoundExpr { kind, ty, collation } = e;
    let same_op = if is_and { BoolOp::And } else { BoolOp::Or };
    match kind {
        ExprKind::Const(Datum::Null) => *have_null = true,
        ExprKind::Const(Datum::Bool(v)) => {
            // The absorbing element of AND is FALSE, of OR is TRUE; the identity is dropped.
            if v == !is_and {
                *forced = true;
            }
        }
        ExprKind::Bool(b) if b.op == same_op => {
            for x in b.args {
                absorb(x, is_and, out, have_null, forced);
            }
        }
        kind => out.push(BoundExpr { kind, ty, collation }),
    }
}

/// `NOT x` for a simplified boolean `x`, pushing the negation into the node where that is exact
/// (PG `negate_clause`).
fn negate(x: BoundExpr) -> BoundExpr {
    let BoundExpr { kind, ty, collation } = x;
    let kind = match kind {
        ExprKind::Const(Datum::Bool(v)) => return BoundExpr::constant(Datum::Bool(!v), ty),
        ExprKind::Const(Datum::Null) => return BoundExpr::constant(Datum::Null, ty),
        ExprKind::Bool(b) => {
            let BoolExpr { op, args } = *b;
            match op {
                BoolOp::Not if args.len() == 1 => {
                    let mut args = args;
                    return args.remove(0);
                }
                BoolOp::And | BoolOp::Or => {
                    let flipped = if op == BoolOp::And { BoolOp::Or } else { BoolOp::And };
                    let negated: Vec<BoundExpr> = args.into_iter().map(negate).collect();
                    return BoundExpr {
                        kind: ExprKind::Bool(Box::new(BoolExpr { op: flipped, args: negated })),
                        ty,
                        collation: 0,
                    };
                }
                BoolOp::Not => ExprKind::Bool(Box::new(BoolExpr { op, args })),
            }
        }
        ExprKind::Op(o) => {
            let OpExpr { op, args } = *o;
            if args.len() == 2 {
                if let Some(nop) = negated_op(&op, args[0].ty.oid, Some(args[1].ty.oid)) {
                    return BoundExpr { kind: ExprKind::Op(Box::new(OpExpr { op: nop, args })), ty, collation: 0 };
                }
            }
            ExprKind::Op(Box::new(OpExpr { op, args }))
        }
        ExprKind::ScalarArrayOp(s) => {
            let ScalarArrayOp { op, use_or, left, right } = *s;
            if let Some(nop) = negated_op(&op, left.ty.oid, None) {
                return BoundExpr {
                    kind: ExprKind::ScalarArrayOp(Box::new(ScalarArrayOp {
                        op: nop,
                        use_or: !use_or,
                        left,
                        right,
                    })),
                    ty,
                    collation: 0,
                };
            }
            ExprKind::ScalarArrayOp(Box::new(ScalarArrayOp { op, use_or, left, right }))
        }
        ExprKind::NullTest(n) => {
            let NullTest { arg, is_null, row_semantics } = *n;
            // `NOT (row IS NULL)` is not `row IS NOT NULL` under row semantics.
            if !row_semantics {
                return BoundExpr {
                    kind: ExprKind::NullTest(Box::new(NullTest { arg, is_null: !is_null, row_semantics })),
                    ty,
                    collation: 0,
                };
            }
            ExprKind::NullTest(Box::new(NullTest { arg, is_null, row_semantics }))
        }
        ExprKind::BooleanTest(b) => {
            let BooleanTest { arg, test } = *b;
            let flipped = match test {
                BoolTestKind::IsTrue => BoolTestKind::IsNotTrue,
                BoolTestKind::IsNotTrue => BoolTestKind::IsTrue,
                BoolTestKind::IsFalse => BoolTestKind::IsNotFalse,
                BoolTestKind::IsNotFalse => BoolTestKind::IsFalse,
                BoolTestKind::IsUnknown => BoolTestKind::IsNotUnknown,
                BoolTestKind::IsNotUnknown => BoolTestKind::IsUnknown,
            };
            return BoundExpr { kind: ExprKind::BooleanTest(Box::new(BooleanTest { arg, test: flipped })), ty, collation: 0 };
        }
        ExprKind::DistinctFrom(d) => {
            // The result is never NULL, so `NOT (a IS DISTINCT FROM b)` is `a IS NOT DISTINCT FROM b`.
            let DistinctFrom { left, right, eq, negated } = *d;
            return BoundExpr {
                kind: ExprKind::DistinctFrom(Box::new(DistinctFrom { left, right, eq, negated: !negated })),
                ty,
                collation: 0,
            };
        }
        other => other,
    };
    BoundExpr::not(BoundExpr { kind, ty, collation })
}

/// The operator that computes `NOT (x op y)` for a builtin comparison: its `negator`, provided
/// the operand types match exactly and the negator returns boolean. `right = None` skips the right
/// operand check (ScalarArrayOp, whose element type is the operator's right type).
fn negated_op(op: &OpRef, left: Oid, right: Option<Oid>) -> Option<OpRef> {
    let bo = builtin_operator(op.op)?;
    if bo.negator == 0 || bo.result != TypeId::BOOL.oid || bo.left != left {
        return None;
    }
    if let Some(r) = right {
        if bo.right != r {
            return None;
        }
    }
    let neg = builtin_operator(bo.negator)?;
    if neg.result != TypeId::BOOL.oid || neg.left != bo.left || neg.right != bo.right {
        return None;
    }
    let p = builtin_proc(neg.proc)?;
    Some(OpRef {
        op: neg.oid,
        proc: neg.proc,
        name: neg.name.to_string(),
        volatility: p.volatility,
        strict: p.strict,
        collation: op.collation,
    })
}

/// PG `eval_const_expressions_mutator` (`T_CoerceToDomain`): replace a constraint-free domain
/// coercion with a plain `Relabel` cast so stacked no-op casts collapse in `rewrite_cast`
/// (e.g. `((f1)::information_schema.sql_identifier)::name` -> `f1`).
///
/// Array/composite literals carrying domain elements also use `CoerceToDomain` with a non-domain
/// type OID; those must be preserved because `is_constrained_domain` only inspects `TypeDef::Domain`.
fn is_dummy_domain(snap: &pgarbor_catalog::CatalogSnapshot, mut oid: Oid) -> bool {
    for step in 0..64 {
        match snap.type_obj(oid).map(|t| &t.def) {
            Some(pgarbor_catalog::model::TypeDef::Domain { base, not_null, .. }) => {
                if *not_null || !snap.domain_constraints(oid).is_empty() {
                    return false;
                }
                oid = base.oid;
            }
            Some(_) => return step > 0,
            None => {
                // Builtin constraint-free `information_schema` domains (PG `information_schema.sql`):
                // `character_data` (13310), `sql_identifier` (13312), `time_stamp` (13318).
                // `cardinal_number` (13307) and `yes_or_no` (13320) carry CHECK constraints.
                return if matches!(oid, 13310 | 13312 | 13318) {
                    snap.domain_constraints(oid).is_empty()
                } else {
                    step > 0 && !matches!(oid, 13307 | 13320)
                };
            }
        }
    }
    false
}

fn uncheck_dummy_domain(ctx: &PlanContext, e: BoundExpr) -> BoundExpr {
    let BoundExpr { kind, ty, collation } = e;
    match kind {
        ExprKind::CoerceToDomain(c) => {
            let snap = ctx.env.snapshot();
            if c.domain == ty.oid && is_dummy_domain(snap, c.domain) {
                let plan = CastPlan {
                    from: c.arg.ty,
                    to: ty,
                    context: pgarbor_types::cast::CastContext::Explicit,
                    steps: vec![CastStep::Relabel],
                };
                return BoundExpr { kind: ExprKind::Cast(Box::new(CastExpr { arg: c.arg, plan, form: c.form })), ty, collation };
            }
            BoundExpr { kind: ExprKind::CoerceToDomain(c), ty, collation }
        }
        other => BoundExpr { kind: other, ty, collation },
    }
}

/// Cast cleanup for a node whose children are already simplified: identity casts disappear and a
/// relabel over a relabel is collapsed into one cast from the innermost operand.
fn rewrite_cast(c: CastExpr, ty: TypeId) -> BoundExpr {
    let CastExpr { mut arg, mut plan, form } = c;
    // PG converts a row type to another directly, whatever row types it passed through on the way.
    let converts = |p: &CastPlan| p.from.oid != pgarbor_types::oids::RECORD && matches!(p.steps.as_slice(), [CastStep::RecordCoerce { .. }]);
    while converts(&plan) && matches!(&arg.kind, ExprKind::Cast(inner) if converts(&inner.plan)) {
        let BoundExpr { kind, ty: aty, collation } = arg;
        arg = match kind {
            ExprKind::Cast(inner) => inner.arg,
            other => BoundExpr { kind: other, ty: aty, collation },
        };
        plan.from = arg.ty;
    }
    if !plan.is_noop() {
        return BoundExpr { kind: ExprKind::Cast(Box::new(CastExpr { arg, plan, form })), ty, collation: 0 };
    }
    let BoundExpr { kind: akind, ty: aty, collation } = arg;
    let arg = match akind {
        ExprKind::Cast(inner) if inner.plan.is_noop() => {
            let CastExpr { arg: inner_arg, .. } = *inner;
            inner_arg
        }
        other => BoundExpr { kind: other, ty: aty, collation },
    };
    if arg.ty == ty {
        return arg;
    }
    let CastPlan { to, context, steps, .. } = plan;
    let plan = CastPlan { from: arg.ty, to, context, steps };
    BoundExpr { kind: ExprKind::Cast(Box::new(CastExpr { arg, plan, form })), ty, collation: 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::PlanOptions;
    use pgarbor_catalog::{testing, CatalogEnv};
    use pgarbor_common::SqlState;
    use pgarbor_sql::ir::{FuncCallExpr, NullTest as IrNullTest};
    use pgarbor_types::catalog_data::{operators_named, CastContext};
    use pgarbor_types::cast::plan_cast;

    fn int(v: i32) -> BoundExpr {
        BoundExpr::constant(Datum::Int4(v), TypeId::INT4)
    }

    fn col(attnum: i16, ty: TypeId) -> BoundExpr {
        BoundExpr::column(0, 1, attnum, ty)
    }

    fn find_op(name: &str, left: TypeId, right: TypeId) -> OpRef {
        let bo = operators_named(name)
            .find(|o| o.left == left.oid && o.right == right.oid)
            .expect("builtin operator for test");
        let p = builtin_proc(bo.proc).expect("builtin proc for test");
        OpRef { op: bo.oid, proc: bo.proc, name: bo.name.to_string(), volatility: p.volatility, strict: p.strict, collation: 0 }
    }

    fn binop(name: &str, l: BoundExpr, r: BoundExpr, ty: TypeId) -> BoundExpr {
        let o = find_op(name, l.ty, r.ty);
        BoundExpr { kind: ExprKind::Op(Box::new(OpExpr { op: o, args: vec![l, r] })), ty, collation: 0 }
    }

    fn simplify_with(env: &CatalogEnv, e: BoundExpr, params: Option<Vec<Datum>>) -> Result<BoundExpr> {
        let ctx = PlanContext {
            env,
            param_types: Vec::new(),
            param_values: params,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        simplify_expr(&mut st, e)
    }

    fn simplify(e: BoundExpr) -> Result<BoundExpr> {
        let (_kv, env) = testing::bootstrapped()?;
        simplify_with(&env, e, None)
    }

    #[test]
    fn folds_int_arithmetic() -> Result<()> {
        let out = simplify(binop("+", int(1), int(2), TypeId::INT4))?;
        assert_eq!(out, int(3));
        Ok(())
    }

    #[test]
    fn folds_null_scalar_any_all() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let op = find_op(">=", TypeId::INT4, TypeId::INT4);
        let array = |items| -> Result<Datum> {
            Ok(Datum::Array(Box::new(subscript::construct(TypeId::INT4.oid, items, false)?)))
        };
        let empty = array(vec![])?;
        let nonempty = array(vec![Datum::Int4(1)])?;
        for use_or in [true, false] {
            for (right, expected) in [
                (empty.clone(), Datum::Bool(!use_or)),
                (nonempty.clone(), Datum::Null),
                (Datum::Null, Datum::Null),
            ] {
                let expr = BoundExpr::new(
                    ExprKind::ScalarArrayOp(Box::new(ScalarArrayOp {
                        op: op.clone(),
                        use_or,
                        left: BoundExpr::null(TypeId::INT4),
                        right: BoundExpr::constant(right, TypeId::INT4_ARRAY),
                    })),
                    TypeId::BOOL,
                );
                assert_eq!(
                    simplify_with(&env, expr, None)?,
                    BoundExpr::constant(expected, TypeId::BOOL),
                );
            }
        }
        Ok(())
    }

    #[test]
    fn folds_inside_comparison() -> Result<()> {
        let input = binop(">", col(1, TypeId::INT4), binop("+", int(1), int(1), TypeId::INT4), TypeId::BOOL);
        let expected = binop(">", col(1, TypeId::INT4), int(2), TypeId::BOOL);
        assert_eq!(simplify(input)?, expected);
        Ok(())
    }

    #[test]
    fn boolean_constants_absorb() -> Result<()> {
        let x = col(1, TypeId::BOOL);
        assert_eq!(simplify(BoundExpr::and_all(vec![BoundExpr::bool_const(true), x.clone()]))?, x);
        assert_eq!(
            simplify(BoundExpr::and_all(vec![BoundExpr::bool_const(false), x.clone()]))?,
            BoundExpr::bool_const(false)
        );
        assert_eq!(
            simplify(BoundExpr::or_all(vec![x.clone(), BoundExpr::bool_const(true)]))?,
            BoundExpr::bool_const(true)
        );
        Ok(())
    }

    #[test]
    fn null_operands_in_boolean_ops() -> Result<()> {
        let x = col(1, TypeId::BOOL);
        let null = BoundExpr::null(TypeId::BOOL);
        assert_eq!(
            simplify(BoundExpr::and_all(vec![null.clone(), BoundExpr::bool_const(false)]))?,
            BoundExpr::bool_const(false)
        );
        assert_eq!(simplify(BoundExpr::and_all(vec![null.clone(), BoundExpr::bool_const(true)]))?, null);
        assert_eq!(
            simplify(BoundExpr::or_all(vec![null.clone(), BoundExpr::bool_const(true)]))?,
            BoundExpr::bool_const(true)
        );
        // NULL AND x keeps the node.
        let kept = simplify(BoundExpr::and_all(vec![null.clone(), x.clone()]))?;
        assert!(matches!(kept.kind, ExprKind::Bool(ref b) if b.op == BoolOp::And && b.args.len() == 2));
        Ok(())
    }

    #[test]
    fn stable_function_is_not_folded() -> Result<()> {
        let call = BoundExpr::new(
            ExprKind::FuncCall(Box::new(FuncCallExpr {
                func: 1299,
                name: "now".to_string(),
                args: Vec::new(),
                variadic: false,
                retset: false,
                volatility: Volatility::Stable,
                strict: true,
                is_cast_call: false,
                sql_extract: false,
                sql_normalize: false,
                sql_at_time_zone: false,
                sql_at_local: false,
                identity_next: false,
                input_collation: 0,
                packed_arg: false, written_args: None,
            })),
            TypeId::of(1184),
        );
        let out = simplify(call)?;
        assert!(matches!(out.kind, ExprKind::FuncCall(_)));
        Ok(())
    }

    #[test]
    fn division_by_zero_surfaces_22012() {
        let r = simplify(binop("/", int(1), int(0), TypeId::INT4));
        assert!(matches!(r, Err(ref e) if e.sqlstate == SqlState::DIVISION_BY_ZERO));
    }

    #[test]
    fn searched_case_with_true_condition() -> Result<()> {
        let case = BoundExpr::new(
            ExprKind::Case(Box::new(CaseExpr {
                arg: None,
                arms: vec![CaseArm { cond: BoundExpr::bool_const(true), result: int(1) }],
                default: Some(Box::new(int(2))),
            })),
            TypeId::INT4,
        );
        assert_eq!(simplify(case)?, int(1));
        Ok(())
    }

    #[test]
    fn dead_case_arm_is_not_evaluated() -> Result<()> {
        // CASE WHEN false THEN 1/0 ELSE 1 END -> 1 (PG never folds the dead result).
        let case = BoundExpr::new(
            ExprKind::Case(Box::new(CaseExpr {
                arg: None,
                arms: vec![CaseArm {
                    cond: BoundExpr::bool_const(false),
                    result: binop("/", int(1), int(0), TypeId::INT4),
                }],
                default: Some(Box::new(int(1))),
            })),
            TypeId::INT4,
        );
        assert_eq!(simplify(case)?, int(1));
        Ok(())
    }

    #[test]
    fn simple_case_substitutes_constant_operand() -> Result<()> {
        // CASE 0 WHEN 0 THEN 1 ELSE 1/0 END -> 1
        let test_value = BoundExpr::new(ExprKind::CaseTestValue, TypeId::INT4);
        let case = BoundExpr::new(
            ExprKind::Case(Box::new(CaseExpr {
                arg: Some(Box::new(int(0))),
                arms: vec![CaseArm {
                    cond: binop("=", test_value, int(0), TypeId::BOOL),
                    result: int(1),
                }],
                default: Some(Box::new(binop("/", int(1), int(0), TypeId::INT4))),
            })),
            TypeId::INT4,
        );
        assert_eq!(simplify(case)?, int(1));
        Ok(())
    }

    #[test]
    fn coalesce_drops_leading_null() -> Result<()> {
        let x = col(1, TypeId::INT4);
        let c = BoundExpr::new(
            ExprKind::Coalesce(vec![BoundExpr::null(TypeId::INT4), x.clone()]),
            TypeId::INT4,
        );
        assert_eq!(simplify(c)?, BoundExpr::new(ExprKind::Coalesce(vec![x]), TypeId::INT4));
        Ok(())
    }

    #[test]
    fn negation_uses_negator_operator() -> Result<()> {
        let input = BoundExpr::not(binop("<", col(1, TypeId::INT4), int(1), TypeId::BOOL));
        let expected = binop(">=", col(1, TypeId::INT4), int(1), TypeId::BOOL);
        assert_eq!(simplify(input)?, expected);
        Ok(())
    }

    #[test]
    fn double_negation_cancels() -> Result<()> {
        let x = col(1, TypeId::BOOL);
        assert_eq!(simplify(BoundExpr::not(BoundExpr::not(x.clone())))?, x);
        Ok(())
    }

    #[test]
    fn negated_null_test_flips() -> Result<()> {
        let x = col(1, TypeId::INT4);
        let is_null = BoundExpr::new(
            ExprKind::NullTest(Box::new(IrNullTest { arg: x.clone(), is_null: true, row_semantics: false })),
            TypeId::BOOL,
        );
        let expected = BoundExpr::new(
            ExprKind::NullTest(Box::new(IrNullTest { arg: x, is_null: false, row_semantics: false })),
            TypeId::BOOL,
        );
        assert_eq!(simplify(BoundExpr::not(is_null))?, expected);
        Ok(())
    }

    #[test]
    fn null_test_on_constant_folds() -> Result<()> {
        let t = BoundExpr::new(
            ExprKind::NullTest(Box::new(IrNullTest { arg: int(1), is_null: true, row_semantics: false })),
            TypeId::BOOL,
        );
        assert_eq!(simplify(t)?, BoundExpr::bool_const(false));
        Ok(())
    }

    #[test]
    fn params_fold_only_with_values() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let p = BoundExpr::param(1, TypeId::INT4);
        assert_eq!(simplify_with(&env, p.clone(), Some(vec![Datum::Int4(5)]))?, int(5));
        assert_eq!(simplify_with(&env, p.clone(), None)?, p);
        Ok(())
    }

    #[test]
    fn constant_cast_folds() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let plan = plan_cast(&env, TypeId::INT4, TypeId::INT8, CastContext::Explicit)?;
        let cast = BoundExpr::new(
            ExprKind::Cast(Box::new(CastExpr { arg: int(1), plan, form: pgarbor_sql::ir::CoercionForm::Explicit })),
            TypeId::INT8,
        );
        assert_eq!(simplify_with(&env, cast, None)?, BoundExpr::constant(Datum::Int8(1), TypeId::INT8));
        Ok(())
    }

    #[test]
    fn bytea_output_cast_is_not_folded() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let plan = plan_cast(&env, TypeId::BYTEA, TypeId::TEXT, CastContext::Explicit)?;
        let cast = BoundExpr::new(
            ExprKind::Cast(Box::new(CastExpr {
                arg: BoundExpr::constant(Datum::Bytea(vec![0xff]), TypeId::BYTEA),
                plan,
                form: pgarbor_sql::ir::CoercionForm::Explicit,
            })),
            TypeId::TEXT,
        );
        assert_eq!(simplify_with(&env, cast.clone(), None)?, cast);
        Ok(())
    }

    #[test]
    fn quals_drop_true_and_collapse_on_false() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        let cmp = binop("=", col(1, TypeId::INT4), int(1), TypeId::BOOL);
        let kept = simplify_quals(
            &mut st,
            vec![BoundExpr::bool_const(true), cmp.clone(), col(2, TypeId::BOOL)],
        )?;
        assert_eq!(kept, vec![cmp.clone(), col(2, TypeId::BOOL)]);
        let collapsed = simplify_quals(&mut st, vec![cmp, BoundExpr::bool_const(false)])?;
        assert_eq!(collapsed, vec![BoundExpr::bool_const(false)]);
        Ok(())
    }

    #[test]
    fn split_and_make_round_trip() {
        let a = col(1, TypeId::BOOL);
        let b = col(2, TypeId::BOOL);
        let c = col(3, TypeId::BOOL);
        let all = BoundExpr::and_all(vec![a.clone(), BoundExpr::and_all(vec![b.clone(), c.clone()])]);
        assert_eq!(split_conjuncts(all), vec![a.clone(), b, c]);
        assert_eq!(make_and(Vec::new()), None);
        assert_eq!(make_and(vec![a.clone()]), Some(a));
    }

    #[test]
    fn simplify_join_quals_preserves_null_boolean() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        let null_bool = BoundExpr::null(TypeId::BOOL);
        assert_eq!(simplify_quals(&mut st, vec![null_bool.clone()])?, vec![BoundExpr::bool_const(false)]);
        assert_eq!(simplify_join_quals(&mut st, vec![null_bool.clone()])?, vec![null_bool.clone()]);
        // An explicit false still collapses outer-join quals to false.
        assert_eq!(
            simplify_join_quals(&mut st, vec![null_bool, BoundExpr::bool_const(false)])?,
            vec![BoundExpr::bool_const(false)],
        );
        Ok(())
    }

    #[test]
    fn dummy_domain_cast_collapses_while_constrained_builtin_stays() -> Result<()> {
        use pgarbor_sql::ir::{CoerceToDomain, CoercionForm};
        let (_kv, env) = testing::bootstrapped()?;
        // ((f1)::information_schema.sql_identifier)::name -> f1
        let sql_ident = TypeId::of(13312);
        let f1 = col(1, TypeId::NAME);
        let to_dom = BoundExpr::new(
            ExprKind::CoerceToDomain(Box::new(CoerceToDomain {
                arg: f1.clone(),
                domain: sql_ident.oid,
                form: CoercionForm::Explicit,
                pos: None,
            })),
            sql_ident,
        );
        let back_to_name = BoundExpr::new(
            ExprKind::Cast(Box::new(CastExpr {
                arg: to_dom,
                plan: CastPlan { from: sql_ident, to: TypeId::NAME, context: CastContext::Implicit, steps: vec![CastStep::Relabel] },
                form: CoercionForm::Implicit,
            })),
            TypeId::NAME,
        );
        assert_eq!(simplify_with(&env, back_to_name, None)?, f1);

        // ((c1)::information_schema.cardinal_number)::int4 must stay wrapped (has CHECK >= 0).
        let card = TypeId::of(13307);
        let c1 = col(2, TypeId::INT4);
        let to_card = BoundExpr::new(
            ExprKind::CoerceToDomain(Box::new(CoerceToDomain {
                arg: c1,
                domain: card.oid,
                form: CoercionForm::Explicit,
                pos: None,
            })),
            card,
        );
        let back_to_int = BoundExpr::new(
            ExprKind::Cast(Box::new(CastExpr {
                arg: to_card,
                plan: CastPlan { from: card, to: TypeId::INT4, context: CastContext::Implicit, steps: vec![CastStep::Relabel] },
                form: CoercionForm::Implicit,
            })),
            TypeId::INT4,
        );
        let kept = simplify_with(&env, back_to_int, None)?;
        assert!(matches!(kept.kind, ExprKind::Cast(ref c) if matches!(c.arg.kind, ExprKind::CoerceToDomain(_))));
        Ok(())
    }

    #[test]
    fn plpgsql_fold_respects_volatility_strict_acl_errors_and_reentrancy() -> Result<()> {
        use std::cell::Cell;
        use std::rc::Rc;

        let make_env = |volatility: FuncVolatility, strict: bool, secdef: bool, has_config: bool| -> Result<(CatalogEnv, Oid)> {
            let (mut kv, env) = testing::bootstrapped()?;
            let mut oid = 0;
            let f = Function {
                oid: 0,
                name: "f_pl".into(),
                namespace: 2200,
                owner: 10,
                language: pgarbor_catalog::builtin::LANG_PLPGSQL,
                kind: FuncKind::Function,
                volatility,
                strict,
                leakproof: false,
                security_definer: secdef,
                parallel: b's',
                ret: TypeId::INT4.oid,
                retset: false,
                cost: 100.0,
                rows: 0.0,
                args: vec![pgarbor_catalog::model::FuncArg {
                    name: "i".into(),
                    type_oid: TypeId::INT4.oid,
                    mode: pgarbor_catalog::model::ArgMode::In,
                    default: None,
                }],
                support: 0,
                config: if has_config { vec!["search_path=public".into()] } else { Vec::new() },
                body: "BEGIN RETURN i; END;".into(),
                probin: None,
                sql_body: None,
                extensions: Vec::new(),
                acl: None,
                depends_on: Vec::new(),
            };
            let (_, env) = testing::run(&mut kv, &env, |t| {
                oid = t.create_function(&f, false)?;
                Ok(())
            })?;
            Ok((env, oid))
        };

        let call_expr = |oid: Oid, vol: Volatility, strict: bool, arg: BoundExpr| {
            BoundExpr::new(
                ExprKind::FuncCall(Box::new(FuncCallExpr {
                    func: oid,
                    name: "f_pl".into(),
                    args: vec![arg],
                    variadic: false,
                    retset: false,
                    volatility: vol,
                    strict,
                    is_cast_call: false,
                    sql_extract: false,
                    sql_normalize: false,
                    sql_at_time_zone: false,
                    sql_at_local: false,
                    identity_next: false,
                    input_collation: 0,
                    packed_arg: false,
                    written_args: None,
                })),
                TypeId::INT4,
            )
        };

        let (env, oid) = make_env(FuncVolatility::Immutable, true, false, false)?;
        let calls = Rc::new(Cell::new(0usize));
        let calls_cb = Rc::clone(&calls);
        let guard = crate::context::install_plpgsql_evaluator(Rc::new(move |f_oid, args, _, _, _| {
            calls_cb.set(calls_cb.get() + 1);
            assert_eq!(f_oid, oid);
            // Re-entrant lookup must return None instead of recursing.
            assert_eq!(crate::context::try_eval_plpgsql(f_oid, args, &[TypeId::INT4], TypeId::INT4, 0), None);
            args.first().cloned()
        }));

        // Immutable with constant arg folds via callback.
        assert_eq!(simplify_with(&env, call_expr(oid, Volatility::Immutable, true, int(7)), None)?, int(7));
        assert_eq!(calls.get(), 1);
        // Strict NULL constant folds without invoking callback.
        let null_call = call_expr(oid, Volatility::Immutable, true, BoundExpr::null(TypeId::INT4));
        assert_eq!(simplify_with(&env, null_call, None)?, BoundExpr::null(TypeId::INT4));
        assert_eq!(calls.get(), 1);
        // Non-constant arg does not invoke callback.
        let col_call = call_expr(oid, Volatility::Immutable, true, col(1, TypeId::INT4));
        assert_eq!(simplify_with(&env, col_call.clone(), None)?, col_call);
        assert_eq!(calls.get(), 1);

        // Callback returning None (e.g. error) keeps FuncCall cleanly.
        let guard_err = crate::context::install_plpgsql_evaluator(Rc::new(|_, _, _, _, _| None));
        let imm_call = call_expr(oid, Volatility::Immutable, true, int(9));
        assert_eq!(simplify_with(&env, imm_call.clone(), None)?, imm_call);
        // Drop outer guard before inner guard: out-of-order drop keeps stack intact.
        drop(guard);
        assert_eq!(simplify_with(&env, imm_call.clone(), None)?, imm_call);
        drop(guard_err);

        // Stable / security_definer / config functions do not invoke callback.
        let guard2 = crate::context::install_plpgsql_evaluator(Rc::new(|_, _, _, _, _| Some(int(99).as_const().unwrap().clone())));
        let (env_s, oid_s) = make_env(FuncVolatility::Stable, true, false, false)?;
        let sc = call_expr(oid_s, Volatility::Stable, true, int(1));
        assert_eq!(simplify_with(&env_s, sc.clone(), None)?, sc);
        let (env_sd, oid_sd) = make_env(FuncVolatility::Immutable, true, true, false)?;
        let sdc = call_expr(oid_sd, Volatility::Immutable, true, int(1));
        assert_eq!(simplify_with(&env_sd, sdc.clone(), None)?, sdc);
        let (env_cfg, oid_cfg) = make_env(FuncVolatility::Immutable, true, false, true)?;
        let cfgc = call_expr(oid_cfg, Volatility::Immutable, true, int(1));
        assert_eq!(simplify_with(&env_cfg, cfgc.clone(), None)?, cfgc);
        drop(guard2);
        Ok(())
    }
}
