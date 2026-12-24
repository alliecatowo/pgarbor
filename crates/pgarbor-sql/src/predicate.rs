//! Proof that a statement's conditions imply a partial index predicate (PG `predtest.c`, the common
//! forms). The answer is conservative: `false` means "not proven". Only constants take part in the
//! proof, never parameter values, so the result holds for every execution of a generic plan.

use crate::ir::{BoolOp, BoundExpr, ExprKind};
use pgarbor_types::{catalog_data, oids, Datum};


/// Strip relabel-only casts (`CastPlan::is_noop`) around an expression.
pub fn strip_relabel(e: &BoundExpr) -> &BoundExpr {
    let mut cur = e;
    while let ExprKind::Cast(c) = &cur.kind {
        if !c.plan.is_noop() {
            break;
        }
        cur = &c.arg;
    }
    cur
}

/// Whether every row passing all of `quals` also passes `clause`.
pub fn implied_by(quals: &[BoundExpr], clause: &BoundExpr) -> bool {
    implied(quals, clause, false)
}

/// Whether `clause` is not false for any row for which no one of `quals` is false, which is how CHECK constraints
/// pass a row (PG `predicate_implied_by` with `weak`). A condition that is NULL for a NULL passes, so it does not
/// say IS NOT NULL.
pub fn weakly_implied_by(quals: &[BoundExpr], clause: &BoundExpr) -> bool {
    implied(quals, clause, true)
}

fn implied(quals: &[BoundExpr], clause: &BoundExpr, weak: bool) -> bool {
    if quals.contains(clause) {
        return true;
    }
    if let ExprKind::Bool(b) = &clause.kind {
        match b.op {
            BoolOp::And => return b.args.iter().all(|a| implied(quals, a, weak)),
            BoolOp::Or if b.args.iter().any(|a| implied(quals, a, weak)) => return true,
            _ => {}
        }
    }
    quals.iter().any(|q| match &q.kind {
        ExprKind::Bool(b) if b.op == BoolOp::And => implied(&b.args, clause, weak),
        // Every arm of the OR must imply the clause on its own, or one arm of a clause that is an OR too.
        ExprKind::Bool(b) if b.op == BoolOp::Or => {
            let arms = match &clause.kind {
                ExprKind::Bool(c) if c.op == BoolOp::Or => c.args.as_slice(),
                _ => std::slice::from_ref(clause),
            };
            b.args.iter().all(|a| arms.iter().any(|arm| implied(std::slice::from_ref(a), arm, weak)))
        }
        _ => atom_implies(q, clause, weak),
    })
}

/// One indivisible condition implying another.
fn atom_implies(qual: &BoundExpr, clause: &BoundExpr, weak: bool) -> bool {
    match &clause.kind {
        // A strict condition on x is never true when x is null.
        ExprKind::NullTest(t) if !weak && !t.is_null && !t.row_semantics => {
            let x = strip_relabel(&t.arg);
            match &qual.kind {
                ExprKind::Op(o) => o.op.strict && o.args.iter().any(|a| strip_relabel(a) == x),
                // ALL over an empty array is true whatever x is, so the array must be known to have elements, or be NULL.
                ExprKind::ScalarArrayOp(s) => {
                    s.op.strict && strip_relabel(&s.left) == x && (s.use_or || not_an_empty_array(&s.right))
                }
                // PG `clause_is_strict_for`: a NULL condition passes no row, so it proves this.
                ExprKind::Const(Datum::Null) => true,
                _ => false,
            }
        }
        _ if any_of(qual, weak).is_some() => {
            let (Some((x, values)), Some((y, cop, c))) = (any_of(qual, weak), int_comparison(clause)) else { return false };
            x == y && values.iter().all(|&v| constant_holds(v, cop, c))
        }
        _ => match (int_comparison(qual), int_comparison(clause)) {
            (Some((x, qop, q)), Some((y, cop, c))) if x == y => match (qop, cop) {
                ("=", "=") => q == c,
                ("=", "<>") => q != c,
                ("=", "<") => q < c,
                ("=", "<=") => q <= c,
                ("=", ">") => q > c,
                ("=", ">=") => q >= c,
                (">", ">") | (">", ">=") | (">=", ">=") => q >= c,
                (">=", ">") => q > c,
                ("<", "<") | ("<", "<=") | ("<=", "<=") => q <= c,
                ("<=", "<") => q < c,
                _ => false,
            },
            _ => false,
        },
    }
}

/// Whether `value operator c` holds.
fn constant_holds(value: i64, operator: &str, c: i64) -> bool {
    match operator {
        "=" => value == c,
        "<>" => value != c,
        "<" => value < c,
        "<=" => value <= c,
        ">" => value > c,
        ">=" => value >= c,
        _ => false,
    }
}

/// `(x, values)` for `x IN (integer constants)`, as `x = ANY` of an array of them. A NULL element makes no row
/// pass, so a strong proof leaves it out; it leaves the condition NULL, which a weak proof would have to cover.
fn any_of(e: &BoundExpr, weak: bool) -> Option<(&BoundExpr, Vec<i64>)> {
    let ExprKind::ScalarArrayOp(s) = &e.kind else { return None };
    let builtin = catalog_data::builtin_operator(s.op.op)?;
    let integer = |oid| matches!(oid, oids::INT2 | oids::INT4 | oids::INT8);
    if !s.use_or || builtin.proc != s.op.proc || builtin.name != "=" || builtin.left != s.left.ty.oid {
        return None;
    }
    if !integer(builtin.left) || !integer(builtin.right) {
        return None;
    }
    let elements: Vec<&Datum> = match &strip_relabel(&s.right).kind {
        ExprKind::Array(a) => a
            .elements
            .iter()
            .map(|e| match &e.kind {
                ExprKind::Const(value) => Some(value),
                _ => None,
            })
            .collect::<Option<_>>()?,
        ExprKind::Const(Datum::Array(a)) => a.items.iter().collect(),
        _ => return None,
    };
    let mut values = Vec::with_capacity(elements.len());
    for element in elements {
        match element {
            Datum::Int2(v) => values.push(i64::from(*v)),
            Datum::Int4(v) => values.push(i64::from(*v)),
            Datum::Int8(v) => values.push(*v),
            Datum::Null if !weak => {}
            _ => return None,
        }
    }
    Some((strip_relabel(&s.left), values))
}

/// Whether an array operand is known not to be an empty array: it has elements, or it is NULL.
fn not_an_empty_array(e: &BoundExpr) -> bool {
    match &strip_relabel(e).kind {
        ExprKind::Array(a) => !a.elements.is_empty(),
        ExprKind::Const(Datum::Array(a)) => !a.items.is_empty(),
        ExprKind::Const(Datum::Null) => true,
        _ => false,
    }
}

/// `(x, operator, constant)` for a comparison of `x` with an integer constant.
fn int_comparison(e: &BoundExpr) -> Option<(&BoundExpr, &str, i64)> {
    let ExprKind::Op(o) = &e.kind else { return None };
    let [l, r] = o.args.as_slice() else { return None };
    let constant = |e: &BoundExpr| match &e.kind {
        ExprKind::Const(Datum::Int2(v)) => Some(i64::from(*v)),
        ExprKind::Const(Datum::Int4(v)) => Some(i64::from(*v)),
        ExprKind::Const(Datum::Int8(v)) => Some(*v),
        _ => None,
    };
    // A same-named user operator may implement completely different semantics.
    let builtin = catalog_data::builtin_operator(o.op.op)?;
    let integer = |oid| matches!(oid, oids::INT2 | oids::INT4 | oids::INT8);
    if builtin.proc != o.op.proc
        || builtin.name != o.op.name
        || builtin.left != l.ty.oid
        || builtin.right != r.ty.oid
        || !integer(builtin.left)
        || !integer(builtin.right)
        || !matches!(builtin.name, "=" | "<>" | "<" | "<=" | ">" | ">=")
    {
        return None;
    }
    let name = builtin.name;
    if let Some(c) = constant(r) {
        return Some((strip_relabel(l), name, c));
    }
    let commuted = match name {
        "<" => ">",
        "<=" => ">=",
        ">" => "<",
        ">=" => "<=",
        other => other,
    };
    Some((strip_relabel(r), commuted, constant(l)?))
}
