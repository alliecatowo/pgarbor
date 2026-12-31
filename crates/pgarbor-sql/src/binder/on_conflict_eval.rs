//! Constant-folding and canonicalization of `ON CONFLICT` arbiter predicates.
//!
//! Extracted from `on_conflict.rs` to keep both modules concise.
use pgarbor_common::{Oid, Result};
use pgarbor_types::cast::{apply_cast, CastContext};
use pgarbor_types::catalog_data::{builtin_proc, ImplModule, Volatility};
use pgarbor_types::context::{FuncCtx, TestSession, TypeEnv};
use pgarbor_types::Datum;

use super::Binder;
use crate::ir::{BoolOp, BoolTestKind, BoundExpr, CoercionForm, ExprKind};

/// `e` with the written form and context of every cast erased. The stored key text of an index reparses
/// an implicit cast as an explicit one, and PG compares the stored tree, so the two must compare equal.
pub(super) fn form_free(e: &BoundExpr) -> Result<BoundExpr> {
    e.clone().transform(&mut |mut x: BoundExpr| -> Result<BoundExpr> {
        if let ExprKind::Cast(cast) = &mut x.kind {
            cast.form = CoercionForm::Implicit;
            cast.plan.context = CastContext::Implicit;
        }
        Ok(x)
    })
}

/// Whether `oid` is an immutable built-in callable directly inside the binder.
fn is_builtin_callable(oid: Oid) -> bool {
    builtin_proc(oid).is_some_and(|p| !matches!(p.module, ImplModule::External))
}

/// Evaluate a pure built-in function/operator over already-constant arguments.
fn eval_const_call(
    b: &Binder,
    proc_oid: Oid,
    args: &[BoundExpr],
    result: pgarbor_types::TypeId,
) -> Option<Datum> {
    let mut vals = Vec::with_capacity(args.len());
    let mut tys = Vec::with_capacity(args.len());
    for a in args {
        vals.push(a.as_const()?.clone());
        tys.push(a.ty);
    }
    let ts = TestSession { now: b.ctx.statement_timestamp, ..TestSession::default() };
    let ctx = FuncCtx {
        env: b.env as &dyn TypeEnv,
        io: &b.ctx.io_config,
        session: &ts,
        arg_types: &tys,
        result_type: result,
        collation: 0,
    };
    pgarbor_types::func::call(proc_oid, &vals, &ctx).ok()
}

/// The inference predicate with its constant subexpressions and boolean arms settled, matching
/// PG's planner before the implication proof (`eval_const_expressions`, then `canonicalize_qual`):
/// immutable built-in calls and casts fold, strict non-volatile calls with a NULL constant fold to
/// NULL, an OR drops arms that are never true, an AND with such an arm is false, and arms that are
/// all NULL leave NULL.
pub(super) fn settled(b: &Binder, e: BoundExpr) -> BoundExpr {
    let ty = e.ty;
    let collation = e.collation;
    let keep = |kind| BoundExpr { kind, ty, collation };
    match e.kind {
        ExprKind::Cast(mut c) => {
            c.arg = settled(b, c.arg);
            if c.plan.user_functions().is_empty()
                && let Some(val) = c.arg.as_const() {
                    let ts = TestSession { now: b.ctx.statement_timestamp, ..TestSession::default() };
                    let no_types: [pgarbor_types::TypeId; 0] = [];
                    let ctx = FuncCtx {
                        env: b.env as &dyn TypeEnv,
                        io: &b.ctx.io_config,
                        session: &ts,
                        arg_types: &no_types,
                        result_type: ty,
                        collation: 0,
                    };
                    if let Ok(d) = apply_cast(&c.plan, val.clone(), &ctx) {
                        return BoundExpr::constant(d, ty);
                    }
                }
            keep(ExprKind::Cast(c))
        }
        ExprKind::Op(mut o) => {
            o.args = o.args.into_iter().map(|a| settled(b, a)).collect();
            if o.op.volatility == Volatility::Immutable && is_builtin_callable(o.op.proc) {
                if o.op.strict
                    && o.args.iter().any(BoundExpr::is_null_const)
                    && o.args.iter().all(|a| a.volatility() != Volatility::Volatile)
                {
                    return BoundExpr::constant(Datum::Null, ty);
                }
                if let Some(d) = eval_const_call(b, o.op.proc, &o.args, ty) {
                    return BoundExpr::constant(d, ty);
                }
            }
            keep(ExprKind::Op(o))
        }
        ExprKind::FuncCall(mut f) => {
            f.args = f.args.into_iter().map(|a| settled(b, a)).collect();
            if f.volatility == Volatility::Immutable && !f.retset && is_builtin_callable(f.func) {
                if f.strict
                    && f.args.iter().any(BoundExpr::is_null_const)
                    && f.args.iter().all(|a| a.volatility() != Volatility::Volatile)
                {
                    return BoundExpr::constant(Datum::Null, ty);
                }
                if let Some(d) = eval_const_call(b, f.func, &f.args, ty) {
                    return BoundExpr::constant(d, ty);
                }
            }
            keep(ExprKind::FuncCall(f))
        }
        ExprKind::NullTest(mut nt) => {
            nt.arg = settled(b, nt.arg);
            if !nt.row_semantics
                && let Some(d) = nt.arg.as_const() {
                    return BoundExpr::constant(Datum::Bool(d.is_null() == nt.is_null), ty);
                }
            keep(ExprKind::NullTest(nt))
        }
        ExprKind::BooleanTest(mut bt) => {
            bt.arg = settled(b, bt.arg);
            if let Some(d) = bt.arg.as_const() {
                let res = match bt.test {
                    BoolTestKind::IsTrue => matches!(d, Datum::Bool(true)),
                    BoolTestKind::IsNotTrue => !matches!(d, Datum::Bool(true)),
                    BoolTestKind::IsFalse => matches!(d, Datum::Bool(false)),
                    BoolTestKind::IsNotFalse => !matches!(d, Datum::Bool(false)),
                    BoolTestKind::IsUnknown => d.is_null(),
                    BoolTestKind::IsNotUnknown => !d.is_null(),
                };
                return BoundExpr::constant(Datum::Bool(res), ty);
            }
            keep(ExprKind::BooleanTest(bt))
        }
        ExprKind::Coalesce(args) => {
            let mut out = Vec::with_capacity(args.len());
            for a in args {
                let a = settled(b, a);
                if a.is_null_const() {
                    continue;
                }
                if out.is_empty()
                    && let Some(d) = a.as_const() {
                        return BoundExpr::constant(d.clone(), ty);
                    }
                out.push(a);
            }
            if out.is_empty() {
                return BoundExpr::constant(Datum::Null, ty);
            }
            keep(ExprKind::Coalesce(out))
        }
        ExprKind::Case(mut c) if c.arg.is_none() => {
            let mut arms = Vec::with_capacity(c.arms.len());
            let mut matched = false;
            for mut arm in c.arms {
                arm.cond = settled(b, arm.cond);
                if matches!(arm.cond.as_const(), Some(Datum::Bool(false) | Datum::Null)) {
                    continue;
                }
                arm.result = settled(b, arm.result);
                if matches!(arm.cond.as_const(), Some(Datum::Bool(true))) {
                    if arms.is_empty() {
                        return arm.result;
                    }
                    arms.push(arm);
                    matched = true;
                    break;
                }
                arms.push(arm);
            }
            if arms.is_empty() {
                return match c.default {
                    Some(d) => settled(b, *d),
                    None => BoundExpr::constant(Datum::Null, ty),
                };
            }
            c.arms = arms;
            c.default = if matched { None } else { c.default.map(|d| Box::new(settled(b, *d))) };
            keep(ExprKind::Case(c))
        }
        ExprKind::Bool(mut be) if be.op == BoolOp::Not => {
            if let Some(arg) = be.args.pop() {
                let arg = settled(b, arg);
                match arg.as_const() {
                    Some(Datum::Bool(v)) => return BoundExpr::constant(Datum::Bool(!v), ty),
                    Some(Datum::Null) => return BoundExpr::constant(Datum::Null, ty),
                    _ => be.args.push(arg),
                }
            }
            keep(ExprKind::Bool(be))
        }
        ExprKind::Bool(mut be) if matches!(be.op, BoolOp::And | BoolOp::Or) => {
            let and = be.op == BoolOp::And;
            let null = |a: &BoundExpr| matches!(a.as_const(), Some(Datum::Null));
            let fals = |a: &BoundExpr| matches!(a.as_const(), Some(Datum::Bool(false)));
            let always = |a: &BoundExpr| matches!(a.as_const(), Some(Datum::Bool(true)));
            be.args = be.args.into_iter().map(|a| settled(b, a)).collect();
            if and && be.args.iter().any(fals) {
                return BoundExpr::constant(Datum::Bool(false), ty);
            }
            be.args.retain(|a| if and { !always(a) } else { !fals(a) });
            if !be.args.is_empty() && be.args.iter().all(null) {
                return BoundExpr::constant(Datum::Null, ty);
            }
            if and && be.args.iter().any(null) {
                return BoundExpr::constant(Datum::Bool(false), ty);
            }
            be.args.retain(|a| !null(a));
            match be.args.pop() {
                None => BoundExpr::constant(Datum::Bool(and), ty),
                Some(only) if be.args.is_empty() => only,
                Some(last) => {
                    be.args.push(last);
                    keep(ExprKind::Bool(be))
                }
            }
        }
        other => keep(other),
    }
}
