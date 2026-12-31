//! Tree analysis helpers for CTE planning (PG `contain_dml`, `contain_outer_selfref`,
//! `contain_volatile_functions`).
use pgarbor_sql::binder::rule_walk;
use pgarbor_sql::ir::{BoundExpr, BoundQuery, CteBody, ExprKind, FrameBound, FromItem, QueryBody, RangeKind};
use pgarbor_types::catalog_data::Volatility;

/// Expression roots owned by one query block: target list, quals, window clauses, VALUES rows,
/// function arguments, join conditions and LIMIT/OFFSET. Sub-queries are reached via [`child_queries`].
fn block_exprs(q: &BoundQuery) -> Vec<&BoundExpr> {
    let mut out: Vec<&BoundExpr> = Vec::new();
    match &q.body {
        QueryBody::Values(v) => {
            for row in &v.rows {
                out.extend(row.iter());
            }
        }
        QueryBody::Select(sel) => {
            for rte in &sel.range_table {
                match &rte.kind {
                    RangeKind::Function { funcs, .. } => out.extend(funcs.iter().map(|f| &f.expr)),
                    RangeKind::Relation { sample, .. } => out.extend(sample.iter().flat_map(|s| s.exprs())),
                    RangeKind::Values { values } => {
                        for row in &values.rows {
                            out.extend(row.iter());
                        }
                    }
                    _ => {}
                }
            }
            for item in &sel.from {
                push_from_quals(item, &mut out);
            }
            out.extend(sel.target_list.iter().map(|t| &t.expr));
            out.extend(sel.where_.iter());
            out.extend(sel.having.iter());
            for w in &sel.windows {
                out.extend(w.partition_by.iter());
                out.extend(w.order_by.iter().map(|s| &s.expr));
                push_frame_bound(&w.start, &mut out);
                push_frame_bound(&w.end, &mut out);
            }
        }
        QueryBody::SetOp(_) => {}
    }
    out.extend(q.limit.iter());
    out.extend(q.offset.iter());
    out
}

fn push_from_quals<'a>(item: &'a FromItem, out: &mut Vec<&'a BoundExpr>) {
    if let FromItem::Join(j) = item {
        out.extend(j.quals.iter());
        push_from_quals(&j.left, out);
        push_from_quals(&j.right, out);
    }
}

fn push_frame_bound<'a>(b: &'a FrameBound, out: &mut Vec<&'a BoundExpr>) {
    match b {
        FrameBound::Preceding(e) | FrameBound::Following(e) => out.push(e),
        FrameBound::UnboundedPreceding | FrameBound::CurrentRow | FrameBound::UnboundedFollowing => {}
    }
}

/// Sub-queries directly nested in one query block: CTE bodies, FROM sub-queries, set-operation
/// children and sub-links in its expressions.
pub(super) fn child_queries(q: &BoundQuery) -> Vec<&BoundQuery> {
    let mut out: Vec<&BoundQuery> = Vec::new();
    for c in &q.ctes {
        if let CteBody::Query(b) = &c.body {
            out.push(&**b);
        }
    }
    match &q.body {
        QueryBody::Select(sel) => {
            for rte in &sel.range_table {
                if let RangeKind::Subquery { query } = &rte.kind {
                    out.push(&**query);
                }
            }
        }
        QueryBody::SetOp(so) => {
            out.push(&*so.left);
            out.push(&*so.right);
        }
        QueryBody::Values(_) => {}
    }
    for e in block_exprs(q) {
        collect_sublinks(e, &mut out);
    }
    out
}

fn collect_sublinks<'a>(e: &'a BoundExpr, out: &mut Vec<&'a BoundQuery>) {
    e.walk(&mut |x| {
        if let ExprKind::SubLink(s) = &x.kind {
            out.push(&*s.subquery);
        }
        true
    });
}

/// Is there a data-modifying statement (or a locking clause) anywhere in the query tree?
pub(super) fn contain_dml(q: &BoundQuery) -> bool {
    read_only_violation(q).is_some()
}

/// SQL command name that prevents a SELECT query from running in a read-only SPI cursor.
pub fn read_only_violation(q: &BoundQuery) -> Option<&'static str> {
    use pgarbor_sql::ir::LockStrength;
    if let Some(lock) = q.locking.first() {
        return Some(match lock.strength {
            LockStrength::Update => "SELECT FOR UPDATE",
            LockStrength::NoKeyUpdate => "SELECT FOR NO KEY UPDATE",
            LockStrength::Share => "SELECT FOR SHARE",
            LockStrength::KeyShare => "SELECT FOR KEY SHARE",
        });
    }
    if q.ctes.iter().any(|c| matches!(c.body, CteBody::Modify(_))) {
        return Some("SELECT");
    }
    child_queries(q).into_iter().find_map(read_only_violation)
}

/// Does a single expression call a volatile function or operator? Sub-links are not volatile by
/// themselves; their sub-queries are checked through [`child_queries`].
pub(crate) fn expr_volatile(e: &BoundExpr) -> bool {
    e.any(&mut |x| match &x.kind {
        ExprKind::FuncCall(f) => f.volatility == Volatility::Volatile,
        ExprKind::Op(o) => o.op.volatility == Volatility::Volatile,
        ExprKind::DistinctFrom(d) => d.eq.volatility == Volatility::Volatile,
        ExprKind::NullIf(n) => n.eq.volatility == Volatility::Volatile,
        ExprKind::ScalarArrayOp(s) => s.op.volatility == Volatility::Volatile,
        _ => false,
    })
}

/// PG `contain_volatile_functions` of an expression with the sub-queries in it.
pub(crate) fn calls_volatile(e: &BoundExpr) -> bool {
    let mut queries = Vec::new();
    collect_sublinks(e, &mut queries);
    expr_volatile(e) || queries.into_iter().any(contain_volatile)
}

/// PG `contain_volatile_functions` over the whole query tree.
pub(super) fn contain_volatile(q: &BoundQuery) -> bool {
    block_exprs(q).into_iter().any(expr_volatile) || child_queries(q).into_iter().any(contain_volatile)
}

/// Whether `q` reads a column of a query around it.
pub(super) fn reads_outer(q: &BoundQuery) -> bool {
    let mut outer = false;
    // At depth 1 the queries of its own WITH list count as deep as `q`, which is how they are bound.
    let walked = rule_walk::walk_query(&mut q.clone(), 1, &mut |e, depth| {
        if let ExprKind::Column(c) = &e.kind {
            outer |= c.levels_up >= depth;
        }
        Ok(false)
    });
    walked.is_err() || outer
}

/// PG `contain_outer_selfref`: does the query reference a recursive CTE from outside itself?
/// `depth` is the nesting of `q` (1 for the body being tested); a self-reference whose `levels_up`
/// reaches outside the body is an outer self-reference.
pub(super) fn outer_selfref(q: &BoundQuery, depth: u32) -> bool {
    if let QueryBody::Select(sel) = &q.body {
        let direct = sel.range_table.iter().any(|rte| {
            matches!(rte.kind, RangeKind::Cte { levels_up, recursive_self: true, .. } if levels_up >= depth)
        });
        if direct {
            return true;
        }
    }
    child_queries(q).into_iter().any(|c| outer_selfref(c, depth + 1))
}
