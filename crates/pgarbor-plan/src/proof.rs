//! Proofs that conditions exclude one another (PG `predtest.c`): whether a row that passes some conditions can pass
//! others. `false` means "not proven". Only constants take part.
use std::cmp::Ordering;

use crate::pushdown::strict_cast;
use pgarbor_catalog::{index_am, CatalogEnv};
use pgarbor_sql::predicate::implied_by;
use pgarbor_sql::ir::{BoolOp, BoolTestKind, BoundExpr, ExprKind, OpExpr, OpRef};
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_types::compare::cmp_datums;
use pgarbor_types::text::collate::with_collation;
use pgarbor_types::{Datum, TypeId};

/// Arrays with more elements are not looked into.
const MOST_ELEMENTS: usize = 100;
/// `<>`, the negation of the strategy for equality.
const NOT_EQUAL: i16 = 6;
const RECORD_IMAGE_OPS: u32 = 3194;
/// `text_pattern_ops` and `bpchar_pattern_ops`, which order by bytes whatever the collation.
const PATTERN_OPS: [u32; 2] = [2095, 2097];
const C_COLLATION: u32 = 950;

/// A condition seen as a list of others.
enum Parts {
    And(Vec<BoundExpr>),
    Or(Vec<BoundExpr>),
    One,
}

fn parts(e: &BoundExpr) -> Parts {
    match &e.kind {
        ExprKind::Bool(b) if b.op == BoolOp::And => Parts::And(b.args.clone()),
        ExprKind::Bool(b) if b.op == BoolOp::Or => Parts::Or(b.args.clone()),
        ExprKind::ScalarArrayOp(s) => {
            let values: Vec<BoundExpr> = match &strip_relabel(&s.right).kind {
                ExprKind::Const(Datum::Array(a)) if a.items.len() <= MOST_ELEMENTS => {
                    a.items.iter().map(|d| BoundExpr::constant(d.clone(), TypeId::of(a.elem))).collect()
                }
                ExprKind::Array(a) if !a.multidims && a.elements.len() <= MOST_ELEMENTS => a.elements.clone(),
                _ => return Parts::One,
            };
            let compared = |v| BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op: s.op.clone(), args: vec![s.left.clone(), v] })), e.ty);
            let each = values.into_iter().map(compared).collect();
            if s.use_or { Parts::Or(each) } else { Parts::And(each) }
        }
        _ => Parts::One,
    }
}

/// Whether no row that passes all of `clauses` passes all of `predicate`. `weak`: it is enough that one of `predicate`
/// is not true where all of `clauses` are; otherwise it must be false, not NULL.
pub(crate) fn refuted(env: &CatalogEnv, predicate: &[BoundExpr], clauses: &[BoundExpr], weak: bool) -> bool {
    if predicate.is_empty() || clauses.is_empty() {
        return false;
    }
    refutes(env, &BoundExpr::and_all(clauses.to_vec()), &BoundExpr::and_all(predicate.to_vec()), weak)
}

/// Whether `predicate` is not true (or false, unless `weak`) where `clause` is true.
fn refutes(env: &CatalogEnv, clause: &BoundExpr, predicate: &BoundExpr, weak: bool) -> bool {
    if pgarbor_common::stack::check().is_err() {
        return false;
    }
    let of_not = || negated(predicate, false).is_some_and(|arg| implies(env, clause, arg, false));
    match (parts(clause), parts(predicate)) {
        (Parts::And(own), Parts::And(items)) => {
            items.iter().any(|p| refutes(env, clause, p, weak)) || own.iter().any(|c| refutes(env, c, predicate, weak))
        }
        (_, Parts::Or(items)) => items.iter().all(|p| refutes(env, clause, p, weak)),
        (Parts::And(own), Parts::One) => of_not() || own.iter().any(|c| refutes(env, c, predicate, weak)),
        (Parts::Or(own), Parts::And(items)) => own.iter().all(|c| items.iter().any(|p| refutes(env, c, p, weak))),
        (Parts::Or(own), Parts::One) => of_not() || own.iter().all(|c| refutes(env, c, predicate, weak)),
        (Parts::One, other) => {
            // Where NOT x is true, x is false: so is what x follows from.
            if negated(clause, true).is_some_and(|arg| implies(env, predicate, arg, !weak)) {
                return true;
            }
            match other {
                Parts::And(items) => items.iter().any(|p| refutes(env, clause, p, weak)),
                _ => of_not() || refutes_simply(env, clause, predicate, weak),
            }
        }
    }
}

/// Whether every row passing all of `quals` also passes `clause` (PG `predicate_implied_by`), as used for partial
/// indexes. Comparisons with constants are proven through the btree operator families, whatever the type.
pub(crate) fn implied(env: &CatalogEnv, quals: &[BoundExpr], clause: &BoundExpr) -> bool {
    implied_by(quals, clause) || (!quals.is_empty() && implies(env, &BoundExpr::and_all(quals.to_vec()), clause, false))
}

/// Whether `predicate` is true where `clause` is true, or if `weak`, not false where `clause` is not false.
fn implies(env: &CatalogEnv, clause: &BoundExpr, predicate: &BoundExpr, weak: bool) -> bool {
    if pgarbor_common::stack::check().is_err() {
        return false;
    }
    match (parts(clause), parts(predicate)) {
        (_, Parts::And(items)) => items.iter().all(|p| implies(env, clause, p, weak)),
        (Parts::Or(own), Parts::Or(items)) => own.iter().all(|c| items.iter().any(|p| implies(env, c, p, weak))),
        (Parts::And(own), Parts::Or(items)) => {
            items.iter().any(|p| implies(env, clause, p, weak)) || own.iter().any(|c| implies(env, c, predicate, weak))
        }
        (Parts::And(own), Parts::One) => own.iter().any(|c| implies(env, c, predicate, weak)),
        (Parts::Or(own), Parts::One) => own.iter().all(|c| implies(env, c, predicate, weak)),
        (Parts::One, Parts::Or(items)) => items.iter().any(|p| implies(env, clause, p, weak)),
        (Parts::One, Parts::One) => {
            if clause == predicate {
                return true;
            }
            if let ExprKind::NullTest(t) = &predicate.kind {
                return !t.is_null && !t.row_semantics && !weak && strict_for(env, clause, &t.arg, true);
            }
            operators(env, clause, predicate, false, weak)
        }
    }
}

/// `x` if `e` is false or NULL (if `strong`, only false) exactly where `x` is true.
fn negated(e: &BoundExpr, strong: bool) -> Option<&BoundExpr> {
    match &e.kind {
        ExprKind::Bool(b) if b.op == BoolOp::Not => b.args.first(),
        ExprKind::BooleanTest(t) => match t.test {
            BoolTestKind::IsFalse => Some(&t.arg),
            BoolTestKind::IsNotTrue | BoolTestKind::IsUnknown if !strong => Some(&t.arg),
            _ => None,
        },
        _ => None,
    }
}

fn refutes_simply(env: &CatalogEnv, clause: &BoundExpr, predicate: &BoundExpr, weak: bool) -> bool {
    if clause == predicate {
        return false;
    }
    if let ExprKind::NullTest(t) = &predicate.kind {
        if t.is_null {
            let not_null = matches!(&clause.kind, ExprKind::NullTest(c) if !c.is_null && !c.row_semantics && c.arg == t.arg);
            return !t.row_semantics && (not_null || strict_for(env, clause, &t.arg, true));
        }
    }
    if let ExprKind::NullTest(t) = &clause.kind {
        if t.is_null {
            let not_null = matches!(&predicate.kind, ExprKind::NullTest(p) if !p.is_null && !p.row_semantics && p.arg == t.arg);
            return !t.row_semantics && (not_null || (weak && strict_for(env, predicate, &t.arg, true)));
        }
    }
    operators(env, clause, predicate, true, weak)
}

/// Whether `e` is NULL, or with `or_false` maybe false, where `part` is NULL.
fn strict_for(env: &CatalogEnv, e: &BoundExpr, part: &BoundExpr, or_false: bool) -> bool {
    let (e, part) = (strip_relabel(e), strip_relabel(part));
    if e == part {
        return true;
    }
    match &e.kind {
        ExprKind::Op(o) => o.op.strict && o.args.iter().any(|a| strict_for(env, a, part, false)),
        ExprKind::FuncCall(f) => f.strict && f.args.iter().any(|a| strict_for(env, a, part, false)),
        ExprKind::Cast(c) => {
            let user = |proc| env.snapshot().function(proc).is_some_and(|f| f.strict);
            strict_cast(&c.plan, user) && strict_for(env, &c.arg, part, false)
        }
        ExprKind::ScalarArrayOp(s) => {
            // Without elements the result is known whatever the operand is: false for ANY.
            let filled = matches!(&s.right.kind, ExprKind::Const(Datum::Array(a)) if !a.items.is_empty())
                || matches!(&s.right.kind, ExprKind::Array(a) if !a.multidims && !a.elements.is_empty());
            s.op.strict && (filled || (or_false && s.use_or)) && strict_for(env, &s.left, part, false)
        }
        ExprKind::BooleanTest(t) if or_false => {
            matches!(t.test, BoolTestKind::IsTrue | BoolTestKind::IsFalse | BoolTestKind::IsNotUnknown) && strict_for(env, &t.arg, part, false)
        }
        ExprKind::Const(d) => d.is_null(),
        _ => false,
    }
}

/// A constant without the relabelings around it.
fn bare(e: &BoundExpr) -> &BoundExpr {
    Some(strip_relabel(e)).filter(|s| matches!(s.kind, ExprKind::Const(_))).unwrap_or(e)
}

/// Whether two operands are one expression (PG `equal`): relabeled to different types they are not, as their
/// comparisons differ (`bpchar` ignores trailing blanks, `oid` is unsigned).
fn same(a: &BoundExpr, b: &BoundExpr) -> bool {
    a.ty.oid == b.ty.oid && strip_relabel(a) == strip_relabel(b)
}

/// `clause` and `predicate` as comparisons of the same expression with constants.
fn operators(env: &CatalogEnv, clause: &BoundExpr, predicate: &BoundExpr, refute: bool, weak: bool) -> bool {
    let (ExprKind::Op(c), ExprKind::Op(p)) = (&clause.kind, &predicate.kind) else { return false };
    if c.op.collation != p.op.collation {
        return false;
    }
    let ([c1, c2], [p1, p2]) = (c.args.as_slice(), p.args.as_slice()) else { return false };
    let (c1, c2, p1, p2) = (bare(c1), bare(c2), bare(p1), bare(p2));
    let turned = |op: &OpRef| env.operator_info(op.op).map(|o| o.commutator).filter(|o| *o != 0);
    if (same(c1, p1) && same(c2, p2)) || (same(c1, p2) && same(c2, p1)) {
        let Some(over) = (if same(c1, p1) && same(c2, p2) { Some(c.op.op) } else { turned(&c.op) }) else { return false };
        return same_operands(env, over, p.op.op, refute, weak);
    }
    // The constant to the right.
    let side = |a: &'_ BoundExpr, b: &'_ BoundExpr, op: &OpRef| match (&a.kind, &b.kind) {
        (_, ExprKind::Const(d)) if !a.is_const() => Some((a.clone(), op.op, d.clone(), b.ty)),
        (ExprKind::Const(d), _) if !b.is_const() => Some((b.clone(), turned(op)?, d.clone(), a.ty)),
        _ => None,
    };
    let (Some((x, cop, cv, cty)), Some((y, pop, pv, pty))) = (side(c1, c2, &c.op), side(p1, p2, &p.op)) else { return false };
    if !same(&x, &y) {
        return false;
    }
    if cv.is_null() {
        // The clause is never true, nor is it false.
        return c.op.strict && !(weak && !refute);
    }
    if pv.is_null() {
        return p.op.strict && refute && weak;
    }
    let Some((family, cs, ps)) = common_family(env, cop, pop) else { return false };
    if family == RECORD_IMAGE_OPS {
        return false;
    }
    let collation = if PATTERN_OPS.contains(&family) { C_COLLATION } else { c.op.collation };
    let Some(order) = compare(env, &pv, pty, &cv, cty, collation) else { return false };
    let (above, below) = (order == Ordering::Greater, order == Ordering::Less);
    // `order` is that of the predicate's constant against the clause's.
    if refute {
        match (cs, ps) {
            (1, 3..=5) | (2, 5) => !below,
            (2, 3 | 4) => above,
            (3, 1) | (5, 1..=3) | (4, 1) => !above,
            (3, 2) | (4, 2 | 3) => below,
            (3, 3) => above || below,
            (3, 4) => above,
            (3, 5) => !below,
            (3, NOT_EQUAL) | (NOT_EQUAL, 3) => order == Ordering::Equal,
            _ => false,
        }
    } else {
        match (cs, ps) {
            (1, 1 | 2 | NOT_EQUAL) | (2 | 3, 2) => !below,
            (2, 1 | NOT_EQUAL) | (3, 1) => above,
            (3, 3) | (NOT_EQUAL, NOT_EQUAL) => order == Ordering::Equal,
            (3 | 4, 4) | (5, 4 | 5 | NOT_EQUAL) => !above,
            (3 | 4, 5) | (4, NOT_EQUAL) => below,
            (3, NOT_EQUAL) => above || below,
            _ => false,
        }
    }
}

/// `x op y` against `x op2 y` (PG `operator_same_subexprs_proof`).
fn same_operands(env: &CatalogEnv, clause: u32, predicate: u32, refute: bool, _weak: bool) -> bool {
    if refute && env.operator_info(predicate).is_some_and(|o| o.negator == clause) {
        return true;
    }
    if !refute && clause == predicate {
        return true;
    }
    let Some((_, c, p)) = common_family(env, clause, predicate) else { return false };
    if refute {
        matches!(
            (c, p),
            (1, 3..=5) | (2, 5) | (3, 1 | 5 | NOT_EQUAL) | (4, 1) | (5, 1..=3) | (NOT_EQUAL, 3)
        )
    } else {
        c == p || matches!((c, p), (1, 2 | NOT_EQUAL) | (3, 2 | 4) | (5, 4 | NOT_EQUAL))
    }
}

/// The first btree operator family that holds both operators, with their strategies there. Only its operators agree
/// on one order (PG `lookup_proof_cache`).
fn common_family(env: &CatalogEnv, a: u32, b: u32) -> Option<(u32, i16, i16)> {
    let of_b = strategies(env, b);
    let both = strategies(env, a).into_iter().filter_map(|(f, s)| of_b.iter().find(|o| o.0 == f).map(|o| (f, s, o.1)));
    both.min_by_key(|t| t.0)
}

/// The families of a built-in operator in the btree classes; `<>` belongs where its negator is equality.
fn strategies(env: &CatalogEnv, op: u32) -> Vec<(u32, i16)> {
    if op >= pgarbor_common::FIRST_NORMAL_OID {
        return Vec::new();
    }
    let own: Vec<_> = index_am::btree_interpretations(op).collect();
    if !own.is_empty() {
        return own;
    }
    let Some(negator) = env.operator_info(op).map(|o| o.negator) else { return Vec::new() };
    index_am::btree_interpretations(negator).filter(|(_, s)| *s == 3).map(|(f, _)| (f, NOT_EQUAL)).collect()
}

/// The order of two constants, if their types have one in common.
fn compare(env: &CatalogEnv, a: &Datum, a_ty: TypeId, b: &Datum, b_ty: TypeId, collation: u32) -> Option<Ordering> {
    let whole = |d: &Datum| match d {
        Datum::Int2(n) => Some(i64::from(*n)),
        Datum::Int4(n) => Some(i64::from(*n)),
        Datum::Int8(n) => Some(*n),
        _ => None,
    };
    if let (Some(a), Some(b)) = (whole(a), whole(b)) {
        return Some(a.cmp(&b));
    }
    if a_ty.oid != b_ty.oid {
        return None;
    }
    with_collation(env, collation, |env| cmp_datums(env, a_ty, a, b)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_catalog::CatalogSnapshot;
    use pgarbor_types::catalog_data::{operators_named, Volatility};

    fn test(op: &str, v: i32) -> BoundExpr {
        let o = operators_named(op).find(|o| o.left == 23 && o.right == 23).expect("operator");
        let op = OpRef { op: o.oid, proc: o.proc, name: op.into(), volatility: Volatility::Immutable, strict: true, collation: 0 };
        let args = vec![BoundExpr::column(0, 1, 1, TypeId::INT4), BoundExpr::constant(Datum::Int4(v), TypeId::INT4)];
        BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op, args })), TypeId::BOOL)
    }

    /// Against every value near the constants: a proof holds for all of them, and all provable cases are proven.
    #[test]
    fn proofs_agree_with_the_values() {
        let env = CatalogEnv::with_default_path(CatalogSnapshot::builtin_only().unwrap());
        let ops = ["<", "<=", "=", ">=", ">", "<>"];
        let holds = |op: &str, x: i32, v: i32| match op {
            "<" => x < v,
            "<=" => x <= v,
            "=" => x == v,
            ">=" => x >= v,
            ">" => x > v,
            _ => x != v,
        };
        for a in ops {
            for b in ops {
                for (v, w) in [(5, 5), (5, 50), (50, 5)] {
                    // The values are halves apart, as the types here need not be whole numbers.
                    let both = (0..60).any(|x| holds(a, 2 * x, 2 * v) && holds(b, 2 * x, 2 * w) || holds(a, 2 * x + 1, 2 * v) && holds(b, 2 * x + 1, 2 * w));
                    assert_eq!(refuted(&env, &[test(b, w)], &[test(a, v)], false), !both, "x {a} {v} and x {b} {w}");
                    let only = (0..120).any(|x| holds(a, x, 2 * v) && !holds(b, x, 2 * w));
                    assert_eq!(implies(&env, &test(a, v), &test(b, w), false), !only, "x {a} {v} gives x {b} {w}");
                }
            }
        }
    }

    #[test]
    fn a_strict_condition_excludes_null() {
        let env = CatalogEnv::with_default_path(CatalogSnapshot::builtin_only().unwrap());
        let column = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let is_null = |yes| {
            let t = pgarbor_sql::ir::NullTest { arg: column.clone(), is_null: yes, row_semantics: false };
            BoundExpr::new(ExprKind::NullTest(Box::new(t)), TypeId::BOOL)
        };
        assert!(refuted(&env, &[is_null(true)], &[test("=", 1)], false));
        assert!(refuted(&env, &[is_null(false)], &[is_null(true)], false));
        assert!(!refuted(&env, &[test("=", 1)], &[is_null(true)], false));
        assert!(refuted(&env, &[test("=", 1)], &[is_null(true)], true));
        assert!(!refuted(&env, &[test("=", 1)], &[is_null(false)], true));
    }
}
