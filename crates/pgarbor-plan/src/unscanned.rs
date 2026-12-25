//! `SELECT` privileges on relations named in a part of a query that the plan drops. PostgreSQL checks
//! the range table of the whole statement, whether or not a relation is scanned. Also what a scan does not
//! check: `UPDATE` on relations whose rows are locked. That one is narrower: PostgreSQL loses the range table
//! of a FROM sub-select that it planned and then left out of the plan, so only what survives that (views,
//! sub-plans, CTEs, a dummy input) is checked.
use std::collections::HashSet;
use pgarbor_catalog::model::acl_mode;
use pgarbor_common::{stack, Oid, Result};
use pgarbor_sql::ir::{
    BoolOp, BoundCte, BoundExpr, BoundQuery, BoundSelect, CteBody, ExprKind, FromItem, QueryBody, RangeEntry, RangeKind,
    RulePrivilege, SubLinkKind,
};

use crate::context::PlannerState;
use crate::plan::{NodeKind, PlanNode, TableRef};

/// Record what the FROM and WHERE of `sel`, which will not be planned, require. `never_true` says that
/// they or its HAVING can never be true.
pub(crate) fn require_from_and_where(st: &mut PlannerState, sel: &BoundSelect, never_true: bool) -> Result<()> {
    let outer = st.cte_scopes.clone();
    let scopes = outer.iter().map(|s| s.ctes.as_slice()).collect();
    let mut walk = Walk { st, scopes, walked: HashSet::new(), locks: never_true };
    walk.input(sel)
}

/// The table with row security that sub-select `entry` stands for, and the role that reads it. What the
/// statement reads of the table is recorded on `entry`.
fn secured_table(entry: &RangeEntry) -> Option<(Oid, Option<Oid>)> {
    let RangeKind::Subquery { query } = &entry.kind else { return None };
    let QueryBody::Select(sel) = &query.body else { return None };
    let table = sel.range_table.first().filter(|_| entry.access.rls_wrapper)?;
    let RangeKind::Relation { oid, .. } = &table.kind else { return None };
    Some((*oid, table.access.check_as))
}

/// Record `UPDATE` on the relation or view of `entry` if its rows are locked.
pub(crate) fn require_lock(st: &mut PlannerState, entry: &RangeEntry) {
    let table = match &entry.kind {
        RangeKind::Relation { oid, .. } => Some(*oid),
        _ => entry.access.view,
    };
    if let Some(table) = table.filter(|_| entry.access.lock) {
        let check_as = entry.access.check_as;
        st.unscanned.push(RulePrivilege { table, mode: acl_mode::UPDATE, columns: Vec::new(), check_as });
    }
}

/// Record what the scans of `node` check, which the plan leaves out because it yields no row.
pub(crate) fn require_scans(st: &mut PlannerState, node: &PlanNode) {
    match &node.kind {
        NodeKind::SeqScan(s) => require_scan(st, &s.table),
        NodeKind::IndexScan(s) => require_scan(st, &s.table),
        NodeKind::BitmapHeapScan(s) => require_scan(st, &s.table),
        NodeKind::VirtualScan(s) => require_scan(st, &s.table),
        NodeKind::ForeignScan(s) => require_scan(st, &s.table),
        _ => {}
    }
    for child in node.children() {
        require_scans(st, child);
    }
}

/// Record the `SELECT` check of a scan of `table`.
pub(crate) fn require_scan(st: &mut PlannerState, table: &TableRef) {
    if let Some(oid) = table.select_acl {
        let (columns, check_as) = (table.select_cols.clone(), table.check_as);
        st.unscanned.push(RulePrivilege { table: oid, mode: acl_mode::SELECT, columns, check_as });
    }
}

struct Walk<'s, 'c, 'q> {
    st: &'s mut PlannerState<'c>,
    /// The WITH lists in scope, innermost last (`levels_up` of a CTE reference counts these).
    scopes: Vec<&'q [BoundCte]>,
    /// CTE bodies already recorded: one that is named twice requires nothing new, and walking
    /// every reference path of a chain of them is exponential.
    walked: HashSet<*const BoundQuery>,
    /// Whether the row locks of the entries being walked are checked.
    locks: bool,
}

impl<'q> Walk<'_, '_, 'q> {
    fn input(&mut self, sel: &'q BoundSelect) -> Result<()> {
        for entry in &sel.range_table {
            // A view keeps its own permission entry wherever it is.
            if self.locks || entry.access.view.is_some() {
                require_lock(self.st, entry);
            }
            match &entry.kind {
                RangeKind::Relation { oid, .. } => {
                    if entry.access.select || !entry.access.select_cols.is_empty() {
                        self.st.note_relation(*oid)?;
                        self.select(*oid, entry, entry.access.check_as);
                    }
                }
                RangeKind::Subquery { query } => {
                    if let Some(view) = entry.access.view {
                        self.select(view, entry, entry.access.check_as);
                    }
                    if let Some((oid, check_as)) = secured_table(entry) {
                        self.select(oid, entry, check_as);
                    }
                    self.query(query)?;
                }
                RangeKind::Function { funcs, .. } => {
                    for f in funcs {
                        self.expr(&f.expr)?;
                    }
                }
                RangeKind::Values { values } => {
                    for e in values.rows.iter().flatten() {
                        self.expr(e)?;
                    }
                }
                RangeKind::Cte { cte_index, levels_up, recursive_self, .. } => {
                    // A recursive self-reference is the body already being walked.
                    if !recursive_self {
                        self.cte(*cte_index as usize, *levels_up as usize)?;
                    }
                }
                // A trigger's transition table carries no privileges of its own.
                RangeKind::Transition { .. } | RangeKind::Computed { .. } => {}
            }
        }
        for item in &sel.from {
            self.join_quals(item)?;
        }
        sel.where_.as_ref().map_or(Ok(()), |w| self.filter(w))
    }

    /// A WHERE condition. PostgreSQL pulls an `IN` / `= ANY` sub-select among its conjuncts up into the
    /// join, so that one goes the way of the FROM entries.
    fn filter(&mut self, e: &'q BoundExpr) -> Result<()> {
        stack::check()?;
        match &e.kind {
            ExprKind::Bool(b) if b.op == BoolOp::And => b.args.iter().try_for_each(|a| self.filter(a)),
            ExprKind::SubLink(link) if link.kind == SubLinkKind::Any => {
                link.test.as_deref().map_or(Ok(()), |t| self.expr(t))?;
                self.query(&link.subquery)
            }
            _ => self.expr(e),
        }
    }

    /// `SELECT` on `table` for the columns the statement reads of `entry`.
    fn select(&mut self, table: Oid, entry: &RangeEntry, check_as: Option<Oid>) {
        let columns = entry.access.select_cols.clone();
        self.st.unscanned.push(RulePrivilege { table, mode: acl_mode::SELECT, columns, check_as });
    }

    fn cte(&mut self, index: usize, levels_up: usize) -> Result<()> {
        let Some(depth) = self.scopes.len().checked_sub(1 + levels_up) else { return Ok(()) };
        let scope: &'q [BoundCte] = self.scopes[depth];
        let Some(CteBody::Query(body)) = scope.get(index).map(|c| &c.body) else { return Ok(()) };
        if !self.walked.insert(std::ptr::from_ref::<BoundQuery>(body)) {
            return Ok(());
        }
        // The body sees the scopes of its own level and outward.
        let inner = self.scopes.split_off(depth + 1);
        let result = self.kept(body);
        self.scopes.extend(inner);
        result
    }

    /// A query that PostgreSQL plans on its own and keeps: a CTE or a sub-plan.
    fn kept(&mut self, q: &'q BoundQuery) -> Result<()> {
        let outer = std::mem::replace(&mut self.locks, true);
        let result = self.query(q);
        self.locks = outer;
        result
    }

    fn query(&mut self, q: &'q BoundQuery) -> Result<()> {
        stack::check()?;
        if !q.ctes.is_empty() {
            self.scopes.push(&q.ctes);
        }
        let result = self.query_body(q);
        if !q.ctes.is_empty() {
            self.scopes.pop();
        }
        result
    }

    fn query_body(&mut self, q: &'q BoundQuery) -> Result<()> {
        match &q.body {
            QueryBody::Select(sel) => {
                self.input(sel)?;
                for t in &sel.target_list {
                    self.expr(&t.expr)?;
                }
                if let Some(h) = &sel.having {
                    self.expr(h)?;
                }
            }
            QueryBody::Values(v) => {
                for e in v.rows.iter().flatten() {
                    self.expr(e)?;
                }
            }
            QueryBody::SetOp(s) => {
                self.query(&s.left)?;
                self.query(&s.right)?;
            }
        }
        for e in [&q.limit, &q.offset].into_iter().flatten() {
            self.expr(e)?;
        }
        Ok(())
    }

    fn join_quals(&mut self, item: &'q FromItem) -> Result<()> {
        if let FromItem::Join(j) = item {
            self.join_quals(&j.left)?;
            self.join_quals(&j.right)?;
            if let Some(q) = &j.quals {
                self.expr(q)?;
            }
        }
        Ok(())
    }

    /// The sub-queries of an expression.
    fn expr(&mut self, e: &'q BoundExpr) -> Result<()> {
        stack::check()?;
        if let ExprKind::SubLink(link) = &e.kind {
            self.kept(&link.subquery)?;
        }
        let mut children = Vec::new();
        e.for_each_child(&mut |c| children.push(c));
        children.into_iter().try_for_each(|c| self.expr(c))
    }
}
