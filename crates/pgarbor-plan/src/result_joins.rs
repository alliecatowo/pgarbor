//! A left join to a `SELECT` of no table is no join (PG `remove_useless_result_rtes`).
//!
//! `t LEFT JOIN (SELECT 1 AS x) s ON true` finds its one partner for every row of `t`, so `s.x` is never NULL: `s` is
//! set beside the other FROM items, where pulling it up makes `s.x` the constant.
use pgarbor_common::Result;
use pgarbor_types::Datum;
use pgarbor_sql::ir::{BoundExpr, BoundSelect, DistinctSpec, ExprKind, FromItem, JoinKind, QueryBody, RangeEntry, RangeKind};

/// Whether `entry` is a sub-select that gives one row whatever the tables hold.
fn is_one_row(entry: &RangeEntry) -> bool {
    let RangeKind::Subquery { query } = &entry.kind else { return false };
    let QueryBody::Select(sel) = &query.body else { return false };
    query.ctes.is_empty()
        && query.locking.is_empty()
        && query.limit.is_none()
        && query.offset.is_none()
        && sel.from.is_empty()
        && sel.where_.is_none()
        && sel.having.is_none()
        && !(sel.has_aggs || sel.has_windows || sel.has_target_srfs)
        && sel.group_by.exprs.is_empty()
        && sel.group_by.sets.is_none()
        && matches!(sel.distinct, DistinctSpec::None)
        && sel.target_list.iter().all(|t| !t.expr.contains_sublink() && !crate::cte::calls_volatile(&t.expr))
}

fn always(quals: Option<&BoundExpr>) -> bool {
    quals.is_none_or(|q| matches!(&q.kind, ExprKind::Const(Datum::Bool(true))))
}

/// Take such joins out of the parts of `item` whose rows no join makes NULL.
fn strip(item: &mut FromItem, range_table: &[RangeEntry], out: &mut Vec<u32>) -> Result<()> {
    pgarbor_common::stack::check()?;
    let FromItem::Join(j) = item else { return Ok(()) };
    match j.kind {
        JoinKind::Inner => {
            strip(&mut j.left, range_table, out)?;
            strip(&mut j.right, range_table, out)
        }
        JoinKind::Right => strip(&mut j.right, range_table, out),
        JoinKind::Full => Ok(()),
        JoinKind::Left => {
            strip(&mut j.left, range_table, out)?;
            let FromItem::Range(rt) = j.right else { return Ok(()) };
            let one = (rt as usize).checked_sub(1).and_then(|i| range_table.get(i)).is_some_and(is_one_row);
            if one && always(j.quals.as_ref()) {
                out.push(rt);
                let left = j.left.clone();
                *item = left;
            }
            Ok(())
        }
    }
}

/// `sel` with those joins taken apart, `None` if it has none.
pub(crate) fn drop_result_joins(sel: &BoundSelect) -> Result<Option<BoundSelect>> {
    // What grouping sets make NULL is told apart by where it comes from.
    if sel.group_by.sets.is_some() || !sel.from.iter().any(|item| matches!(item, FromItem::Join(_))) {
        return Ok(None);
    }
    let mut out = sel.clone();
    let mut found = Vec::new();
    for item in &mut out.from {
        strip(item, &sel.range_table, &mut found)?;
    }
    if found.is_empty() {
        return Ok(None);
    }
    out.from.extend(found.into_iter().map(FromItem::Range));
    Ok(Some(out))
}
