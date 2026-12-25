//! Row locks of a query with sub-selects (PG `transformLockingClause`, `markQueryForLocking`, `applyLockingClause`).
//!
//! `FOR UPDATE` also locks the rows that the sub-selects and views in FROM read. [`spread`] gives every table of the
//! query its lock. A sub-select that only joins and filters becomes part of the query around it (PG
//! `pull_up_simple_subquery`), so that just the rows of the joined result are locked; any other one locks its own rows.
use pgarbor_catalog::model::common::acl_mode;
use pgarbor_common::{stack, Oid, PgError, Result, SqlState};
use pgarbor_sql::binder::rule_walk::{walk_expr, walk_query, walk_select};
use pgarbor_sql::ir::{
    BoundExpr, BoundQuery, BoundSelect, BoundValues, DistinctSpec, ExprKind, FromItem, JoinItem, JoinKind, LockStrength,
    LockWait, LockingClause, QueryBody, RangeKind, RowExpr, RulePrivilege, SetOpKind,
};
use pgarbor_types::catalog_data::Volatility;

use crate::context::PlannerState;
use crate::logical::{LogicalNode, LogicalPlan};
use crate::plan::{JoinType, ViewAccess};

/// `q` with one locking clause for each locked range entry, sub-selects included.
pub(crate) fn spread(st: &mut PlannerState, q: &BoundQuery) -> Result<BoundQuery> {
    let mut out = q.clone();
    out.locking = Vec::new();
    let QueryBody::Select(sel) = &mut out.body else { return Ok(out) };
    let mut marks: Vec<LockingClause> = Vec::new();
    let nullable = nullable_ranges(&sel.from);
    for clause in &q.locking {
        for rt in ranges(&sel.from).into_iter().filter(|rt| clause.of.is_empty() || clause.of.contains(rt)) {
            // PG records non-nullable CTE references without pushing row marks into the CTE body;
            // marking them here keeps `build.rs` from flagging them in `copied_scans`, while
            // `wrap_lock_rows` ignores `RangeKind::Cte`.
            let is_cte = matches!(entry_mut(sel, rt)?.kind, RangeKind::Cte { .. });
            let mark_cte = is_cte && clause.of.is_empty() && !nullable.contains(&rt);
            mark_entry(&mut marks, sel, rt, clause, mark_cte)?;
        }
    }
    let mut at = 0;
    while let Some(clause) = marks.get(at).cloned() {
        at += 1;
        let Some(&rt) = clause.of.first() else { continue };
        let nullable = nullable_ranges(&sel.from).contains(&rt);
        let entry = entry_mut(sel, rt)?;
        let RangeKind::Subquery { query } = &mut entry.kind else { continue };
        if entry.access.rls_wrapper {
            continue;
        }
        entry.access.update = true;
        let barrier = is_barrier(st, entry.access.view);
        if !barrier && reads_no_table(query)? {
            // It becomes part of the query around it too, and leaves no row to lock.
            at -= 1;
            marks.remove(at);
            continue;
        }
        if !nullable && !barrier && !query.as_select().is_some_and(|s| s.from.is_empty()) && is_simple(query)? {
            if let Some(view) = entry.access.view {
                let (select_cols, check_as) = (entry.access.select_cols.clone(), entry.access.check_as);
                // PG checks the view before what it reads: these come before the needs of its tables.
                for (mode, columns) in [(acl_mode::SELECT, select_cols.clone()), (acl_mode::UPDATE, Vec::new())] {
                    st.unscanned.push(RulePrivilege { table: view, mode, columns, check_as });
                }
                st.view_access.push(ViewAccess { view, select_cols, check_as });
            }
            for inner in pull_up(sel, rt)? {
                mark(&mut marks, sel, inner, &clause)?;
            }
        } else if matches!(query.body, QueryBody::Select(_)) {
            query.locking.push(LockingClause { of: Vec::new(), ..clause });
        }
    }
    out.locking = marks;
    Ok(out)
}

/// Lock range entry `rt` as `clause` says, on top of an earlier mark: the stronger lock wins, and so does the policy
/// that waits less.
fn mark(marks: &mut Vec<LockingClause>, sel: &mut BoundSelect, rt: u32, clause: &LockingClause) -> Result<()> {
    mark_entry(marks, sel, rt, clause, false)
}

fn mark_entry(
    marks: &mut Vec<LockingClause>,
    sel: &mut BoundSelect,
    rt: u32,
    clause: &LockingClause,
    allow_cte: bool,
) -> Result<()> {
    let ok = match entry_mut(sel, rt)?.kind {
        RangeKind::Relation { .. } | RangeKind::Subquery { .. } => true,
        RangeKind::Cte { .. } => allow_cte,
        _ => false,
    };
    if !ok {
        return Ok(());
    }
    let strength = |s: LockStrength| match s {
        LockStrength::KeyShare => 0,
        LockStrength::Share => 1,
        LockStrength::NoKeyUpdate => 2,
        LockStrength::Update => 3,
    };
    let wait = |w: LockWait| match w {
        LockWait::Block => 0,
        LockWait::SkipLocked => 1,
        LockWait::NoWait => 2,
    };
    match marks.iter_mut().find(|m| m.of.first() == Some(&rt)) {
        Some(mark) => {
            mark.strength = std::cmp::max_by_key(mark.strength, clause.strength, |s| strength(*s));
            mark.wait = std::cmp::max_by_key(mark.wait, clause.wait, |w| wait(*w));
        }
        None => marks.push(LockingClause { of: vec![rt], ..clause.clone() }),
    }
    Ok(())
}

fn entry_mut(sel: &mut BoundSelect, rt: u32) -> Result<&mut pgarbor_sql::ir::RangeEntry> {
    (rt as usize)
        .checked_sub(1)
        .and_then(|i| sel.range_table.get_mut(i))
        .ok_or_else(|| PgError::internal(format!("range table entry {rt} does not exist")))
}

/// The range entries a FROM list names, in order.
pub(crate) fn ranges(from: &[FromItem]) -> Vec<u32> {
    let mut out = Vec::new();
    for item in from {
        collect(item, false, &mut |rt, _| out.push(rt));
    }
    out
}

/// Those that an outer join can fill with NULLs.
fn nullable_ranges(from: &[FromItem]) -> Vec<u32> {
    let mut out = Vec::new();
    for item in from {
        collect(item, false, &mut |rt, nullable| out.extend(nullable.then_some(rt)));
    }
    out
}

fn collect(item: &FromItem, nullable: bool, found: &mut dyn FnMut(u32, bool)) {
    match item {
        FromItem::Range(rt) => found(*rt, nullable),
        FromItem::Join(j) => {
            collect(&j.left, nullable || matches!(j.kind, JoinKind::Right | JoinKind::Full), found);
            collect(&j.right, nullable || matches!(j.kind, JoinKind::Left | JoinKind::Full), found);
        }
    }
}

/// The conditions of other queries must not be mixed with those of a `security_barrier` view.
pub(crate) fn is_barrier(st: &PlannerState, view: Option<Oid>) -> bool {
    let view = view.and_then(|oid| st.ctx.env.snapshot().relation(oid));
    view.is_some_and(|rel| pgarbor_sql::binder::ddl_view::is_security_barrier(rel))
}

/// Has `query` neither a WITH clause nor one of those that work on its result?
fn is_plain(query: &BoundQuery) -> bool {
    query.ctes.is_empty()
        && query.order_by.is_empty()
        && query.limit.is_none()
        && query.offset.is_none()
        && query.locking.is_empty()
}

/// Whether PostgreSQL puts a sub-select in FROM in the place of its range entry (`is_simple_subquery`,
/// `is_simple_union_all`), as far as the sub-select decides that.
pub(crate) fn is_merged(query: &BoundQuery) -> Result<bool> {
    fn unions(body: &QueryBody) -> bool {
        match body {
            QueryBody::SetOp(op) => op.op == SetOpKind::Union && op.all && [&op.left, &op.right].iter().all(|q| arm(q)),
            _ => false,
        }
    }
    /// An arm is itself a union of the same kind, or any other query.
    fn arm(query: &BoundQuery) -> bool {
        !matches!(query.body, QueryBody::SetOp(_)) || (is_plain(query) && unions(&query.body))
    }
    match &query.body {
        QueryBody::Select(_) => joins_only(&mut query.clone()),
        QueryBody::Values(_) => Ok(is_plain(query)),
        QueryBody::SetOp(_) => Ok(is_plain(query) && unions(&query.body)),
    }
}

/// A query that reads a WITH query, whose number counts the levels in between, stays where it is.
fn is_simple(query: &mut BoundQuery) -> Result<bool> {
    Ok(joins_only(query)? && !reads_with(query)?)
}

/// PG `is_simple_subquery`: joins and conditions only, no volatile output, and no aggregate of an outer query.
fn joins_only(query: &mut BoundQuery) -> Result<bool> {
    let plain = is_plain(query);
    let QueryBody::Select(sel) = &mut query.body else { return Ok(false) };
    let grouped = sel.has_aggs || sel.having.is_some() || !sel.group_by.exprs.is_empty() || sel.group_by.sets.is_some();
    let distinct = !matches!(sel.distinct, DistinctSpec::None);
    if !plain || grouped || distinct || sel.has_windows || sel.has_target_srfs {
        return Ok(false);
    }
    for target in &sel.target_list {
        if calls_volatile(&target.expr)? {
            return Ok(false);
        }
    }
    let mut aggregates = false;
    walk_select(sel, 0, &mut |e, depth| {
        aggregates |= matches!(&e.kind, ExprKind::Aggref(a) if a.levels_up >= depth);
        Ok(false)
    })?;
    Ok(!aggregates)
}

/// Whether `query` is simple and neither it nor its sub-selects read a table.
fn reads_no_table(query: &mut BoundQuery) -> Result<bool> {
    stack::check()?;
    if !is_simple(query)? {
        return Ok(false);
    }
    let QueryBody::Select(sel) = &mut query.body else { return Ok(false) };
    for entry in &mut sel.range_table {
        let without = match &mut entry.kind {
            RangeKind::Relation { .. } => false,
            RangeKind::Subquery { query } => reads_no_table(query)?,
            _ => true,
        };
        if !without {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether `e` calls a volatile function, in its sub-queries too.
fn calls_volatile(e: &BoundExpr) -> Result<bool> {
    if !e.contains_sublink() {
        return Ok(crate::cte::expr_volatile(e));
    }
    let mut volatile = false;
    walk_expr(&mut e.clone(), 0, &mut |e, _| {
        let whole = !e.contains_sublink();
        volatile |= match &e.kind {
            _ if whole => crate::cte::expr_volatile(e),
            ExprKind::FuncCall(f) => f.volatility == Volatility::Volatile,
            ExprKind::Op(o) => o.op.volatility == Volatility::Volatile,
            _ => false,
        };
        Ok(whole)
    })?;
    Ok(volatile)
}

/// Whether a WITH query is read anywhere in `q`.
fn reads_with(q: &mut BoundQuery) -> Result<bool> {
    stack::check()?;
    let mut found = !q.ctes.is_empty();
    if let QueryBody::SetOp(op) = &mut q.body {
        found |= reads_with(&mut op.left)? || reads_with(&mut op.right)?;
    }
    if let QueryBody::Select(sel) = &mut q.body {
        for entry in &mut sel.range_table {
            found |= match &mut entry.kind {
                RangeKind::Cte { .. } => true,
                RangeKind::Subquery { query } => reads_with(query)?,
                _ => false,
            };
        }
    }
    if found {
        return Ok(true);
    }
    walk_query(q, 0, &mut |e, _| {
        if let ExprKind::SubLink(link) = &e.kind {
            found |= reads_with(&mut link.subquery.as_ref().clone())?;
        }
        Ok(found)
    })?;
    Ok(found)
}

/// Put the sub-select at `rt` in the place of its range entry. Returns the entries its FROM list names.
fn pull_up(sel: &mut BoundSelect, rt: u32) -> Result<Vec<u32>> {
    let offset = u32::try_from(sel.range_table.len()).map_err(|_| PgError::internal("too many range table entries"))?;
    let entry = entry_mut(sel, rt)?;
    let (lateral, names) = (entry.lateral, entry.columns.iter().map(|c| c.name.clone()).collect::<Vec<_>>());
    // The entry stays, so that the numbers of the others do; nothing refers to it any more.
    let nothing = RangeKind::Values { values: BoundValues { rows: Vec::new(), types: Vec::new() } };
    let RangeKind::Subquery { query } = std::mem::replace(&mut entry.kind, nothing) else {
        return Err(PgError::internal("only a sub-select can be pulled up"));
    };
    let QueryBody::Select(mut sub) = query.body else {
        return Err(PgError::internal("only a simple sub-select can be pulled up"));
    };
    // Its own level becomes the level of `sel`, and every level around it comes one closer.
    walk_select(&mut sub, 0, &mut |e, depth| {
        if let ExprKind::Column(c) = &mut e.kind {
            if c.levels_up == depth && c.rt_index != 0 {
                c.rt_index += offset;
            } else if c.levels_up > depth {
                c.levels_up -= 1;
            }
        }
        Ok(false)
    })?;
    let from: Vec<FromItem> = sub.from.iter().map(|item| renumber(item, offset)).collect();
    for inner in &mut sub.range_table {
        inner.lateral |= lateral && !matches!(inner.kind, RangeKind::Relation { .. });
    }
    let outputs: Vec<BoundExpr> = sub.target_list.into_iter().filter(|t| !t.junk).map(|t| t.expr).collect();

    let mut items = Vec::with_capacity(sel.from.len() + from.len());
    for item in std::mem::take(&mut sel.from) {
        match item {
            FromItem::Range(i) if i == rt => items.extend(from.iter().cloned()),
            item => items.push(replace_range(item, rt, &from)),
        }
    }
    sel.from = items;
    sel.where_ = match (sel.where_.take(), sub.where_) {
        (Some(a), Some(b)) => Some(BoundExpr::and_all(vec![a, b])),
        (a, b) => a.or(b),
    };
    sel.has_sublinks |= sub.has_sublinks;
    walk_select(sel, 0, &mut |e, depth| {
        let ExprKind::Column(c) = &e.kind else { return Ok(false) };
        if c.levels_up != depth || c.rt_index != rt {
            return Ok(false);
        }
        let mut value = match usize::try_from(c.attnum) {
            Ok(0) => {
                let row = RowExpr { args: outputs.clone(), names: names.clone(), explicit_cast: false, join_alias: None, version: None };
                BoundExpr::new(ExprKind::Row(Box::new(row)), e.ty)
            }
            Ok(n) if n <= outputs.len() => outputs[n - 1].clone(),
            _ => return Err(PgError::internal(format!("sub-select has no column {}", c.attnum))),
        };
        walk_expr(&mut value, 0, &mut |x, inner| {
            if let ExprKind::Column(c) = &mut x.kind {
                if c.levels_up >= inner {
                    c.levels_up += depth;
                }
            }
            Ok(false)
        })?;
        *e = value;
        Ok(true)
    })?;
    sel.range_table.append(&mut sub.range_table);
    Ok(ranges(&from))
}

fn renumber(item: &FromItem, offset: u32) -> FromItem {
    match item {
        FromItem::Range(rt) => FromItem::Range(rt + offset),
        FromItem::Join(j) => FromItem::Join(Box::new(JoinItem {
            kind: j.kind,
            left: renumber(&j.left, offset),
            right: renumber(&j.right, offset),
            quals: j.quals.clone(),
            using: j.using.clone(),
            using_alias: j.using_alias.clone(),
            alias: j.alias.clone(),
        })),
    }
}

/// `item` with the cross join of `from` in the place of range entry `rt`.
fn replace_range(item: FromItem, rt: u32, from: &[FromItem]) -> FromItem {
    match item {
        FromItem::Range(i) if i == rt => {
            let cross = |left, right| FromItem::Join(Box::new(JoinItem { kind: JoinKind::Inner, left, right, quals: None, using: Vec::new(), using_alias: None, alias: None }));
            from.iter().cloned().reduce(cross).unwrap_or(FromItem::Range(i))
        }
        FromItem::Range(i) => FromItem::Range(i),
        FromItem::Join(j) => {
            let JoinItem { kind, left, right, quals, using, using_alias, alias } = *j;
            let (left, right) = (replace_range(left, rt, from), replace_range(right, rt, from));
            FromItem::Join(Box::new(JoinItem { kind, left, right, quals, using, using_alias, alias }))
        }
    }
}

/// PG `make_outerjoininfo`: rows that an outer join may leave out cannot be locked. `plan` is the FROM/WHERE tree with its
/// outer joins reduced as far as the conditions allow.
pub(crate) fn check_outer_joins(plan: &LogicalPlan, marks: &[LockingClause]) -> Result<()> {
    match &plan.node {
        LogicalNode::Join(j) => {
            let (left, right) = match j.join_type {
                JoinType::Left | JoinType::Anti => (false, true),
                JoinType::Right => (true, false),
                JoinType::Full => (true, true),
                _ => (false, false),
            };
            for clause in marks {
                let within = |side: &LogicalPlan| clause.of.iter().any(|rt| side.rels.contains(rt));
                if left && within(&j.left) || right && within(&j.right) {
                    return Err(PgError::new(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        format!("{} cannot be applied to the nullable side of an outer join", clause.strength.clause()),
                    ));
                }
            }
            check_outer_joins(&j.left, marks)?;
            check_outer_joins(&j.right, marks)
        }
        LogicalNode::Filter(f) => check_outer_joins(&f.input, marks),
        LogicalNode::Project(p) => check_outer_joins(&p.input, marks),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
    use pgarbor_catalog::model::relation::{Persistence, RelKind};
    use pgarbor_catalog::{testing, CatalogEnv};
    use pgarbor_sql::ir::BoundStatement;
    use pgarbor_types::context::IoConfig;
    use pgarbor_types::TypeId;

    fn make_env() -> Result<CatalogEnv> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            for name in ["t1", "t2"] {
                let spec = CreateTableSpec {
                    namespace: 2200,
                    name: name.to_string(),
                    owner: 10,
                    kind: RelKind::Table,
                    persistence: Persistence::Permanent,
                    columns: vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("b", TypeId::INT4)],
                    constraints: Vec::new(),
                    options: Vec::new(),
                    if_not_exists: false,
                    inherits: Vec::new(),
                    extra: Default::default(),
                };
                t.create_table(&spec)?;
            }
            Ok(())
        })?;
        Ok(env)
    }

    fn bind_query(env: &CatalogEnv, sql: &str) -> Result<BoundQuery> {
        let raw = pgarbor_sql::parse_one(sql)?;
        let ctx = pgarbor_sql::BindContext {
            env,
            session: pgarbor_sql::BindSession { database: "postgres".into() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        match pgarbor_sql::bind(&raw, &ctx)?.statement {
            BoundStatement::Query(q) => Ok(*q),
            _ => Err(PgError::internal("expected query")),
        }
    }

    fn plan_ctx(env: &CatalogEnv) -> PlanContext<'_> {
        PlanContext {
            env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions { for_explain: true, ..PlanOptions::default() },
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        }
    }

    #[test]
    fn spread_marks_non_nullable_cte_and_elides_subquery_scan() -> Result<()> {
        let env = make_env()?;
        let q = bind_query(&env, "with x as (select * from t1) select * from x for update")?;
        let ctx = plan_ctx(&env);
        let mut st = PlannerState::new(&ctx);
        let out = spread(&mut st, &q)?;
        assert_eq!(out.locking.len(), 1);
        assert_eq!(out.locking[0].of, vec![1]);

        let plan = crate::planner::plan_statement(&BoundStatement::Query(Box::new(q)), &ctx)?;
        let sess = crate::explain_fmt::ExplainSession {
            planner: ctx.options.clone(),
            ..Default::default()
        };
        let lines = crate::explain::explain_plan(
            &plan,
            &pgarbor_sql::ir::ExplainOptions {
                verbose: true,
                costs: false,
                ..pgarbor_sql::ir::ExplainOptions::default()
            },
            &sess,
        )?;
        assert_eq!(lines[0], "Seq Scan on public.t1", "unexpected plan: {lines:?}");
        assert!(!lines.iter().any(|l| l.contains("Subquery Scan") || l.contains("LockRows")), "unexpected plan: {lines:?}");
        Ok(())
    }

    #[test]
    fn spread_skips_nullable_cte_under_left_join() -> Result<()> {
        let env = make_env()?;
        let q = bind_query(
            &env,
            "with x as (select * from t1) select * from t2 left join x on t2.a = x.a for update",
        )?;
        let ctx = plan_ctx(&env);
        let mut st = PlannerState::new(&ctx);
        let out = spread(&mut st, &q)?;
        assert_eq!(out.locking.len(), 1);
        assert_eq!(out.locking[0].of, vec![1], "only non-nullable base table t2 should be marked");
        let plan = crate::planner::plan_statement(&BoundStatement::Query(Box::new(q)), &ctx)?;
        let sess = crate::explain_fmt::ExplainSession {
            planner: ctx.options.clone(),
            ..Default::default()
        };
        let lines = crate::explain::explain_plan(
            &plan,
            &pgarbor_sql::ir::ExplainOptions { costs: false, ..pgarbor_sql::ir::ExplainOptions::default() },
            &sess,
        )?;
        assert!(lines.iter().any(|l| l.contains("LockRows")), "expected LockRows for t2: {lines:?}");
        Ok(())
    }
}
