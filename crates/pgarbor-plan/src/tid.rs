//! Scans that look rows up by `ctid` (PG `tidpath.c`).
use pgarbor_common::FIRST_NORMAL_OID;
use pgarbor_sql::ir::{BoolOp, BoundExpr, ExprKind};
use pgarbor_types::oids;

use crate::index::value_ok;
use crate::plan::{TidSearch, TidTest};
use crate::planner::CTID_ATTNUM;
use crate::simplify::split_conjuncts;

fn is_ctid(e: &BoundExpr, rt: u32) -> bool {
    matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == rt && c.attnum == CTID_ATTNUM)
}

/// The operator and value of `ctid OP value`, also of the same condition written the other way round.
fn comparison(e: &BoundExpr, rt: u32) -> Option<(&str, &BoundExpr)> {
    let ExprKind::Op(o) = &e.kind else { return None };
    let [l, r] = o.args.as_slice() else { return None };
    let (value, name) = if is_ctid(l, rt) {
        (r, o.op.name.as_str())
    } else if is_ctid(r, rt) {
        let turned = match o.op.name.as_str() {
            "<" => ">",
            "<=" => ">=",
            ">" => "<",
            ">=" => "<=",
            same => same,
        };
        (l, turned)
    } else {
        return None;
    };
    (o.op.op < FIRST_NORMAL_OID && value.ty.oid == oids::TID && value_ok(value, rt, false)).then_some((name, value))
}

/// Conditions one of which holds for every row that passes `q`, each naming single rows.
fn lookups(q: &BoundExpr, rt: u32) -> Option<Vec<(BoundExpr, TidTest)>> {
    match &q.kind {
        ExprKind::CurrentOf(_) => Some(vec![(q.clone(), TidTest::Current)]),
        ExprKind::Bool(b) if b.op == BoolOp::Or => {
            let arms = b.args.iter().map(|arm| split_conjuncts(arm.clone()).iter().find_map(|q| lookups(q, rt)));
            arms.collect::<Option<Vec<_>>>().map(|arms| arms.into_iter().flatten().collect())
        }
        ExprKind::ScalarArrayOp(s) if s.use_or && s.op.name == "=" && s.op.op < FIRST_NORMAL_OID => {
            let usable = is_ctid(&s.left, rt) && s.right.ty.oid == TID_ARRAY && value_ok(&s.right, rt, false);
            usable.then(|| vec![(q.clone(), TidTest::AnyOf(s.right.clone()))])
        }
        _ => match comparison(q, rt)? {
            ("=", value) => Some(vec![(q.clone(), TidTest::Equal(value.clone()))]),
            _ => None,
        },
    }
}

/// `tid[]`.
const TID_ARRAY: pgarbor_common::Oid = 1010;

fn search(tests: Vec<(BoundExpr, TidTest)>) -> TidSearch {
    let (conds, tests) = tests.into_iter().unzip();
    TidSearch { conds, tests }
}

/// The ways to find the rows that pass `quals` by their ctid: a look-up of single rows, then a range.
pub(crate) fn searches(quals: &[BoundExpr], rt: u32) -> Vec<TidSearch> {
    let mut found: Vec<Vec<(BoundExpr, TidTest)>> = quals.iter().filter_map(|q| lookups(q, rt)).collect();
    if let Some(i) = found.iter().position(|tests| tests.iter().any(|(_, t)| *t == TidTest::Current)) {
        // The scan can only be this one.
        return vec![search(found.swap_remove(i))];
    }
    let end = |q: &BoundExpr| {
        let (op, value) = comparison(q, rt)?;
        let (upper, inclusive) = match op {
            "<" => (true, false),
            "<=" => (true, true),
            ">" => (false, false),
            ">=" => (false, true),
            _ => return None,
        };
        Some((q.clone(), TidTest::End { upper, inclusive, value: value.clone() }))
    };
    let ends: Vec<_> = quals.iter().filter_map(end).collect();
    let range = (!ends.is_empty()).then(|| search(ends));
    found.into_iter().next().map(search).into_iter().chain(range).collect()
}

/// The conditions `search` leaves to the filter.
pub(crate) fn left(search: &TidSearch, quals: &[BoundExpr]) -> Vec<BoundExpr> {
    let answered = if search.is_range() { search.conds.clone() } else { vec![search.cond()] };
    quals.iter().filter(|q| !answered.contains(q)).cloned().collect()
}
