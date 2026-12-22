//! `SELECT` privileges on relations named in a part of a query that the plan drops. PostgreSQL checks
//! the range table of the whole statement, whether or not a relation is scanned.
use std::collections::HashSet;

use pgarbor_catalog::model::acl_mode;
use pgarbor_common::{stack, Result};
use pgarbor_sql::ir::{
    BoundCte, BoundExpr, BoundQuery, BoundSelect, CteBody, ExprKind, FromItem, QueryBody, RangeKind,
    RulePrivilege,
};

use crate::context::PlannerState;

/// Record what the FROM and WHERE of `sel`, which will not be planned, require.
pub(crate) fn require_from_and_where(st: &mut PlannerState, sel: &BoundSelect) -> Result<()> {
    let outer = st.cte_scopes.clone();
    let scopes = outer.iter().map(|s| s.ctes.as_slice()).collect();
    let mut walk = Walk { st, scopes, walked: HashSet::new() };
    walk.input(sel)
}

struct Walk<'s, 'c, 'q> {
    st: &'s mut PlannerState<'c>,
    /// The WITH lists in scope, innermost last (`levels_up` of a CTE reference counts these).
    scopes: Vec<&'q [BoundCte]>,
    /// CTE bodies already recorded: one that is named twice requires nothing new, and walking
    /// every reference path of a chain of them is exponential.
    walked: HashSet<*const BoundQuery>,
}

impl<'q> Walk<'_, '_, 'q> {
    fn input(&mut self, sel: &'q BoundSelect) -> Result<()> {
        for entry in &sel.range_table {
            match &entry.kind {
                RangeKind::Relation { oid, .. } => {
                    if entry.access.select || !entry.access.select_cols.is_empty() {
                        self.st.note_relation(*oid);
                        self.st.unscanned.push(RulePrivilege {
                            table: *oid,
                            mode: acl_mode::SELECT,
                            columns: entry.access.select_cols.clone(),
                            check_as: entry.access.check_as,
                        });
                    }
                }
                RangeKind::Subquery { query } => self.query(query)?,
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
            }
        }
        for item in &sel.from {
            self.join_quals(item)?;
        }
        sel.where_.as_ref().map_or(Ok(()), |w| self.expr(w))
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
        let result = self.query(body);
        self.scopes.extend(inner);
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
            self.query(&link.subquery)?;
        }
        let mut children = Vec::new();
        e.for_each_child(&mut |c| children.push(c));
        children.into_iter().try_for_each(|c| self.expr(c))
    }
}
