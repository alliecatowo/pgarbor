//! The ungrouped-column walker (PG `substitute_grouped_columns_mutator`), split from `group.rs`.
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{PgError, Result};

use crate::diag;
use crate::ir::{
    BoundExpr, BoundQuery, BoundSelect, ColumnRef, CteBody, ExprKind, FrameBound, FromItem, QueryBody, RangeEntry, RangeKind,
    WindowDef,
};

/// State of one `check_grouping` run. `s` in the walk functions is the sub-select depth of the node
/// relative to the checked block (0 = the block's own expressions).
pub(super) struct Checker<'a> {
    pub(super) env: &'a CatalogEnv,
    /// Range table of the checked block.
    pub(super) rtable: &'a [RangeEntry],
    /// Every grouping expression (all sets), matched whole at depth 0.
    pub(super) group_exprs: Vec<&'a BoundExpr>,
    /// `(rt_index, attnum)` of plain columns grouped in every set (functional dependency).
    pub(super) common_cols: Vec<(u32, i16)>,
    /// Range entries already proven functionally dependent.
    pub(super) fd_proven: Vec<u32>,
    /// PRIMARY KEY constraints the check relied on (recorded as Normal dependencies of the view).
    pub(super) pk_deps: Vec<pgarbor_catalog::ObjectAddress>,
    /// Set while the direct arguments of an ordered-set aggregate are checked (PG `check_ungrouped_columns_walker`).
    pub(super) in_direct_args: bool,
}

impl<'a> Checker<'a> {
    pub(super) fn expr(&mut self, e: &BoundExpr, s: u32) -> Result<()> {
        if s == 0 && self.group_exprs.contains(&e) {
            return Ok(());
        }
        match &e.kind {
            ExprKind::Const(_) | ExprKind::Param(_) | ExprKind::Grouping(_) => return Ok(()),
            ExprKind::Column(c) => {
                if c.levels_up == s {
                    return self.column(*c, s);
                }
                return Ok(());
            }
            ExprKind::Aggref(agg) => {
                if agg.levels_up == s {
                    // Aggregate of the checked block: its arguments are fine, but direct arguments of an
                    // ordered-set aggregate are checked as ordinary expressions (PG).
                    let saved = std::mem::replace(&mut self.in_direct_args, true);
                    let mut res = Ok(());
                    for d in &agg.direct_args {
                        res = self.expr(d, s);
                        if res.is_err() {
                            break;
                        }
                    }
                    self.in_direct_args = saved;
                    return res;
                }
                if agg.levels_up > s {
                    return Ok(());
                }
            }
            _ => {}
        }
        let mut kids: Vec<&BoundExpr> = Vec::new();
        e.for_each_child(&mut |child| kids.push(child));
        for kid in kids {
            self.expr(kid, s)?;
        }
        if let ExprKind::SubLink(sub) = &e.kind {
            self.query(&sub.subquery, s + 1)?;
        }
        Ok(())
    }

    /// A column of the checked block (`levels_up == s`) that is neither grouped nor functionally dependent.
    fn column(&mut self, c: ColumnRef, s: u32) -> Result<()> {
        let grouped = self.group_exprs.iter().any(|g| {
            matches!(&g.kind, ExprKind::Column(gc) if gc.levels_up == 0 && gc.rt_index == c.rt_index && gc.attnum == c.attnum)
        });
        if grouped || self.fd_grouped(c.rt_index) {
            return Ok(());
        }
        let (rel, col) = self.label(&c)?;
        let pos = if c.pos == 0 { None } else { Some(c.pos) };
        let err = if s == 0 {
            diag::ungrouped_column(&rel, &col, pos)
        } else {
            diag::ungrouped_column_in_subquery(&rel, &col, pos)
        };
        Err(if self.in_direct_args {
            err.with_detail("Direct arguments of an ordered-set aggregate must use only grouped columns.")
        } else {
            err
        })
    }

    /// PG `check_functional_grouping`: every PRIMARY KEY column of the table is grouped in every set.
    fn fd_grouped(&mut self, rt: u32) -> bool {
        if self.fd_proven.contains(&rt) {
            return true;
        }
        let oid = match self.entry(rt).map(RangeEntry::table) {
            Ok(RangeEntry { kind: RangeKind::Relation { oid, .. }, .. }) => *oid,
            _ => return false,
        };
        let env: &CatalogEnv = self.env;
        // A deferrable key may be violated while the query runs (PG `get_primary_key_attnos`).
        let pk = match env.snapshot().primary_key(oid) {
            Some(constraint) if !constraint.deferrable => constraint,
            _ => return false,
        };
        let ok = !pk.columns.is_empty() && pk.columns.iter().all(|k| self.common_cols.contains(&(rt, *k)));
        if ok {
            self.fd_proven.push(rt);
            // PG `check_functional_grouping` records a Normal dependency on the PRIMARY KEY constraint, so
            // dropping it while a view relies on it is refused (2BP01).
            let dep = pgarbor_catalog::ObjectAddress::constraint(pk.oid);
            if !self.pk_deps.contains(&dep) {
                self.pk_deps.push(dep);
            }
        }
        ok
    }

    fn entry(&self, rt: u32) -> Result<&'a RangeEntry> {
        let rtable: &'a [RangeEntry] = self.rtable;
        rt.checked_sub(1)
            .and_then(|i| rtable.get(i as usize))
            .ok_or_else(|| PgError::internal("grouping check: range table index out of range"))
    }

    /// `(alias, column)` names used in the 42803 message (PG `get_rte_attribute_name`).
    fn label(&self, c: &ColumnRef) -> Result<(String, String)> {
        let entry = self.entry(c.rt_index)?;
        let column = match c.attnum {
            0 => "*".to_string(),
            n if n < 0 => system_attr_name(n).to_string(),
            n => entry
                .columns
                .get((n - 1) as usize)
                .map(|rc| rc.name.clone())
                .ok_or_else(|| PgError::internal("grouping check: column index out of range"))?,
        };
        Ok((entry.alias.clone(), column))
    }

    fn query(&mut self, q: &BoundQuery, d: u32) -> Result<()> {
        for cte in &q.ctes {
            // A WITH query opens one scope, like the query's own body; so do set-operation arms.
            if let CteBody::Query(body) = &cte.body {
                self.query(body, d)?;
            }
        }
        match &q.body {
            QueryBody::Select(sel) => self.select(sel, d)?,
            QueryBody::Values(values) => {
                for row in &values.rows {
                    for cell in row {
                        self.expr(cell, d)?;
                    }
                }
            }
            QueryBody::SetOp(op) => {
                self.query(&op.left, d)?;
                self.query(&op.right, d)?;
            }
        }
        if let Some(limit) = &q.limit {
            self.expr(limit, d)?;
        }
        if let Some(offset) = &q.offset {
            self.expr(offset, d)?;
        }
        Ok(())
    }

    fn select(&mut self, sel: &BoundSelect, d: u32) -> Result<()> {
        for entry in &sel.range_table {
            match &entry.kind {
                RangeKind::Subquery { query } => self.query(query, d + 1)?,
                RangeKind::Function { funcs, .. } => {
                    for func in funcs {
                        self.expr(&func.expr, d)?;
                    }
                }
                RangeKind::Values { values } => {
                    for row in &values.rows {
                        for cell in row {
                            self.expr(cell, d)?;
                        }
                    }
                }
                RangeKind::Relation { sample, .. } => {
                    for e in sample.iter().flat_map(|s| s.exprs()) {
                        self.expr(e, d)?;
                    }
                }
                RangeKind::Computed { exprs, .. } => {
                    for (_, e) in exprs {
                        self.expr(e, d)?;
                    }
                }
                RangeKind::Cte { .. } | RangeKind::Transition { .. } => {}
            }
        }
        for item in &sel.from {
            self.walk_from_item(item, d)?;
        }
        if let Some(where_) = &sel.where_ {
            self.expr(where_, d)?;
        }
        for entry in &sel.target_list {
            self.expr(&entry.expr, d)?;
        }
        if let Some(having) = &sel.having {
            self.expr(having, d)?;
        }
        self.windows(&sel.windows, d)
    }

    fn walk_from_item(&mut self, item: &FromItem, d: u32) -> Result<()> {
        if let FromItem::Join(join) = item {
            self.walk_from_item(&join.left, d)?;
            self.walk_from_item(&join.right, d)?;
            if let Some(quals) = &join.quals {
                self.expr(quals, d)?;
            }
        }
        Ok(())
    }

    pub(super) fn windows(&mut self, windows: &[WindowDef], d: u32) -> Result<()> {
        for w in windows {
            for p in &w.partition_by {
                self.expr(p, d)?;
            }
            for o in &w.order_by {
                self.expr(&o.expr, d)?;
            }
            self.frame_bound(&w.start, d)?;
            self.frame_bound(&w.end, d)?;
        }
        Ok(())
    }

    fn frame_bound(&mut self, bound: &FrameBound, d: u32) -> Result<()> {
        match bound {
            FrameBound::Preceding(e) | FrameBound::Following(e) => self.expr(e, d),
            _ => Ok(()),
        }
    }
}

/// `pg_attribute` names of the system columns (`ColumnRef::attnum` -1..-6).
pub(super) fn system_attr_name(attnum: i16) -> &'static str {
    match attnum {
        -1 => "ctid",
        -2 => "xmin",
        -3 => "cmin",
        -4 => "xmax",
        -5 => "cmax",
        -6 => "tableoid",
        _ => "?",
    }
}
