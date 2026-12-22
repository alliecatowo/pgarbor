//! Row locks on views and sub-selects. A locking clause that covers one locks the rows of the tables behind it
//! (PG `transformLockingClause`, `markQueryForLocking`).
//!
//! A simple sub-select is pulled up into the query that locks it (PG `pull_up_simple_subquery`): only the rows that
//! the query's joins and conditions leave are locked, and LIMIT counts them. Any other sub-select gets the clause
//! itself and locks the rows that it reads, and with it the conditions of the query that may be tested there (PG
//! `subquery_push_qual`).
use pgarbor_catalog::{CatalogEnv, CatalogSnapshot};
use pgarbor_common::{PgError, Result};
use pgarbor_sql::binder::rule_walk::{walk_expr, walk_query};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_sql::ir::{
    BoundExpr, BoundQuery, BoundSelect, DistinctSpec, ExprKind, FromItem, JoinItem, JoinKind, LockingClause, QueryBody,
    RangeEntry, RangeKind,
};

use crate::pushdown::is_volatile;
use crate::qual_order::leakproof;
use crate::simplify::split_conjuncts;

/// `q` with its locking clauses naming tables only; `None` when they do already.
pub(crate) fn resolve(env: &CatalogEnv, q: &BoundQuery) -> Result<Option<BoundQuery>> {
    let QueryBody::Select(sel) = &q.body else { return Ok(None) };
    let covered = |rt: u32| q.locking.iter().any(|clause| covers(clause, rt));
    if !sel.range_table.iter().zip(1..).any(|(entry, rt)| covered(rt) && sub_select(entry).is_some()) {
        return Ok(None);
    }
    let mut q = q.clone();
    let named: Vec<bool> = q.locking.iter().map(|clause| !clause.of.is_empty()).collect();
    let mut rt = 0;
    loop {
        rt += 1;
        let QueryBody::Select(sel) = &q.body else { break };
        let Some(entry) = sel.range_table.get(rt as usize - 1) else { break };
        let Some(query) = sub_select(entry) else { continue };
        let clauses: Vec<usize> = (0..q.locking.len()).filter(|i| covers(&q.locking[*i], rt)).collect();
        if clauses.is_empty() {
            continue;
        }
        let mut tables = Vec::new();
        if has_tables(query) {
            match simple(env.snapshot(), entry, query).filter(|_| only_inner_joins(&sel.from, rt)) {
                Some(inner) if columns_only(&q, rt, inner)? => {
                    let (inner, first) = (inner.clone(), sel.range_table.len() as u32 + 1);
                    let lockable = |entry: &RangeEntry| matches!(entry.kind, RangeKind::Relation { .. } | RangeKind::Subquery { .. });
                    tables.extend(inner.range_table.iter().zip(first..).filter(|(e, _)| lockable(e)).map(|(_, at)| at));
                    pull_up(&mut q, rt, inner)?;
                }
                _ => hand_down(env, &mut q, rt, &clauses)?,
            }
        }
        for i in clauses.into_iter().filter(|i| named[*i]) {
            q.locking[i].of.retain(|at| *at != rt);
            q.locking[i].of.extend(&tables);
        }
    }
    // A clause that names nothing would lock everything.
    let mut named = named.into_iter();
    q.locking.retain(|clause| !(named.next() == Some(true) && clause.of.is_empty()));
    Ok(Some(q))
}

fn covers(clause: &LockingClause, rt: u32) -> bool {
    clause.of.is_empty() || clause.of.contains(&rt)
}

/// The query of a view or sub-select; a table with row security is planned as a table.
fn sub_select(entry: &RangeEntry) -> Option<&BoundQuery> {
    match &entry.kind {
        RangeKind::Subquery { query } if !entry.access.rls_wrapper => Some(query),
        _ => None,
    }
}

fn has_tables(q: &BoundQuery) -> bool {
    let QueryBody::Select(sel) = &q.body else { return false };
    sel.range_table.iter().any(|entry| match &entry.kind {
        RangeKind::Relation { .. } => true,
        RangeKind::Subquery { query } => has_tables(query),
        _ => false,
    })
}

/// The select of `query` when it can be pulled up (PG `is_simple_subquery`).
fn simple<'q>(snapshot: &CatalogSnapshot, entry: &RangeEntry, query: &'q BoundQuery) -> Option<&'q BoundSelect> {
    let QueryBody::Select(sel) = &query.body else { return None };
    let apart = entry.lateral
        || is_barrier(snapshot, entry)
        || !query.ctes.is_empty()
        || !query.locking.is_empty()
        || !query.order_by.is_empty()
        || query.limit.is_some()
        || query.offset.is_some()
        || !matches!(sel.distinct, DistinctSpec::None)
        || !sel.group_by.exprs.is_empty()
        || sel.group_by.sets.is_some()
        || sel.having.is_some()
        || sel.has_aggs
        || sel.has_windows
        || sel.has_target_srfs
        || sel.target_list.iter().any(|t| t.junk || calls_volatile(&t.expr));
    (!apart).then_some(sel)
}

fn is_barrier(snapshot: &CatalogSnapshot, entry: &RangeEntry) -> bool {
    let view = entry.access.view.and_then(|view| snapshot.relation(view));
    view.is_some_and(pgarbor_sql::binder::ddl_view::is_security_barrier)
}

/// Whether `e` calls a volatile function, in its sub-queries too.
fn calls_volatile(e: &BoundExpr) -> bool {
    let mut volatile = false;
    let walked = walk_expr(&mut e.clone(), 0, &mut |e, _| {
        let whole = !e.contains_sublink();
        volatile |= match &e.kind {
            _ if whole => is_volatile(e),
            ExprKind::FuncCall(f) => f.volatility == Volatility::Volatile,
            ExprKind::Op(o) => o.op.volatility == Volatility::Volatile,
            _ => false,
        };
        Ok(whole)
    });
    volatile || walked.is_err()
}

/// Whether range entry `rt` is a FROM item, or below inner joins only: then its conditions can move to WHERE.
fn only_inner_joins(from: &[FromItem], rt: u32) -> bool {
    from.iter().any(|item| match item {
        FromItem::Range(at) => *at == rt,
        FromItem::Join(join) => {
            join.kind == JoinKind::Inner
                && (only_inner_joins(std::slice::from_ref(&join.left), rt)
                    || only_inner_joins(std::slice::from_ref(&join.right), rt))
        }
    })
}

/// Whether `q` reads only output columns of `rt` (no whole row), and nothing in `inner` is computed further out.
fn columns_only(q: &BoundQuery, rt: u32, inner: &BoundSelect) -> Result<bool> {
    let mut fits = true;
    walk_query(&mut q.clone(), 0, &mut |e, depth| {
        match &e.kind {
            ExprKind::Column(c) if c.levels_up == depth && c.rt_index == rt => {
                fits &= c.attnum > 0 && c.attnum as usize <= inner.target_list.len();
            }
            ExprKind::Aggref(a) => fits &= a.levels_up <= depth,
            _ => {}
        }
        Ok(false)
    })?;
    Ok(fits)
}

/// Let the sub-select `rt` lock what it reads, after the conditions that it can test itself.
fn hand_down(env: &CatalogEnv, q: &mut BoundQuery, rt: u32, clauses: &[usize]) -> Result<()> {
    let BoundQuery { body: QueryBody::Select(sel), locking, .. } = q else { return Ok(()) };
    let quals = match &sel.where_ {
        Some(quals) if only_inner_joins(&sel.from, rt) => split_conjuncts(quals.clone()),
        _ => Vec::new(),
    };
    let Some(entry) = sel.range_table.get_mut(rt as usize - 1) else { return Ok(()) };
    let barrier = is_barrier(env.snapshot(), entry);
    let RangeKind::Subquery { query } = &mut entry.kind else { return Ok(()) };
    query.locking.extend(clauses.iter().map(|i| LockingClause { of: Vec::new(), ..locking[*i].clone() }));
    let whole = query.limit.is_none() && query.offset.is_none();
    let QueryBody::Select(inner) = &mut query.body else { return Ok(()) };
    if !whole || !matches!(inner.distinct, DistinctSpec::None) || inner.has_aggs || inner.has_windows || inner.has_target_srfs {
        return Ok(());
    }
    for qual in quals {
        if qual.contains_sublink() || is_volatile(&qual) || barrier && !leakproof(env, &qual) {
            continue;
        }
        if let Some(qual) = over_targets(qual, rt, inner)? {
            inner.has_sublinks |= qual.contains_sublink();
            let own = inner.where_.take();
            inner.where_ = Some(BoundExpr::and_all(own.into_iter().chain([qual]).collect()));
        }
    }
    Ok(())
}

/// `qual`, a condition without sub-queries, over what `inner` reads instead of the columns of range entry `rt`; `None`
/// when it reads anything else of the query, or a value that changes with every call.
fn over_targets(mut qual: BoundExpr, rt: u32, inner: &BoundSelect) -> Result<Option<BoundExpr>> {
    let targets: Vec<&BoundExpr> = inner.target_list.iter().filter(|t| !t.junk).map(|t| &t.expr).collect();
    let (mut fits, mut reads) = (true, false);
    walk_expr(&mut qual, 0, &mut |e, _| {
        let ExprKind::Column(c) = &mut e.kind else { return Ok(false) };
        if c.levels_up > 0 {
            c.levels_up += 1;
            return Ok(true);
        }
        let target = usize::try_from(c.attnum - 1).ok().filter(|_| c.rt_index == rt).and_then(|i| targets.get(i));
        match target {
            Some(target) if !calls_volatile(target) => {
                *e = (*target).clone();
                reads = true;
            }
            _ => fits = false,
        }
        Ok(true)
    })?;
    Ok((fits && reads).then_some(qual))
}

/// Put `inner` in the place of range entry `rt`, whose columns become its target expressions.
fn pull_up(q: &mut BoundQuery, rt: u32, inner: BoundSelect) -> Result<()> {
    let QueryBody::Select(sel) = &q.body else { return Err(PgError::internal("planner: pull-up into no select")) };
    let base = sel.range_table.len() as u32;
    // One level less: what `inner` calls the level above is now its own.
    let mut inner = inner;
    pgarbor_sql::binder::rule_walk::walk_select(&mut inner, 0, &mut |e, depth| {
        if let ExprKind::Column(c) = &mut e.kind {
            match c.levels_up.cmp(&depth) {
                std::cmp::Ordering::Equal => c.rt_index += base,
                std::cmp::Ordering::Greater => c.levels_up -= 1,
                std::cmp::Ordering::Less => {}
            }
        }
        Ok(false)
    })?;
    inner.from.iter_mut().for_each(|item| move_from(item, base));

    walk_query(q, 0, &mut |e, depth| {
        let ExprKind::Column(c) = &e.kind else { return Ok(false) };
        if c.levels_up != depth || c.rt_index != rt {
            return Ok(false);
        }
        let target = usize::try_from(c.attnum - 1).ok().and_then(|i| inner.target_list.get(i));
        let mut value = target.ok_or_else(|| PgError::internal("planner: sub-select column without a target"))?.expr.clone();
        walk_expr(&mut value, 0, &mut |e, below| {
            if let ExprKind::Column(c) = &mut e.kind
                && c.levels_up >= below
            {
                c.levels_up += depth;
            }
            Ok(false)
        })?;
        *e = value;
        Ok(true)
    })?;

    let QueryBody::Select(sel) = &mut q.body else { return Err(PgError::internal("planner: pull-up into no select")) };
    let joined = std::mem::take(&mut inner.from).into_iter().reduce(|left, right| {
        FromItem::Join(Box::new(JoinItem { kind: JoinKind::Inner, left, right, quals: None }))
    });
    if let Some(joined) = joined {
        sel.from.iter_mut().for_each(|item| put_from(item, rt, &joined));
    }
    if let Some(quals) = inner.where_ {
        sel.where_ = Some(match sel.where_.take() {
            Some(own) => BoundExpr::and_all(vec![quals, own]),
            None => quals,
        });
    }
    sel.has_sublinks |= inner.has_sublinks;
    sel.range_table.extend(inner.range_table);
    Ok(())
}

fn move_from(item: &mut FromItem, base: u32) {
    match item {
        FromItem::Range(rt) => *rt += base,
        FromItem::Join(join) => {
            move_from(&mut join.left, base);
            move_from(&mut join.right, base);
        }
    }
}

fn put_from(item: &mut FromItem, rt: u32, with: &FromItem) {
    match item {
        FromItem::Range(at) if *at == rt => *item = with.clone(),
        FromItem::Range(_) => {}
        FromItem::Join(join) => {
            put_from(&mut join.left, rt, with);
            put_from(&mut join.right, rt, with);
        }
    }
}
