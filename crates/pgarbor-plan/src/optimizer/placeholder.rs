//! Ported from PostgreSQL's `src/backend/optimizer/util/placeholder.c` under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! Where the values of merged sub-queries are computed, and how joins carry them (
//! `add_placeholders_to_base_rels`, `add_placeholders_to_joinrel`; [`crate::placeholder`] tells what they are).
use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use super::initsplan::{Problem, Visible};
use super::relids::{NullSets, Relids};
use super::pathnodes::PlannerInfo;
use crate::context::PlannerState;
use crate::logical::LogicalPlan;
use crate::plan::{NodeKind, OutCol, PlanNode, ProjectNode};

/// An expression of a sub-query that became part of this FROM clause, computed before an outer join can make it NULL
/// (PG `PlaceHolderInfo`). It goes by the column of the range entry the sub-query had.
#[derive(Clone, Debug)]
pub(crate) struct Computed {
    pub entry: u32,
    pub attnum: i16,
    pub expr: BoundExpr,
    /// Members of the sub-query, with its outer joins (PG `phrels`).
    pub within: Relids,
    /// Whether the original syntactic scope (`phv->phrels`) contained more than one member before
    /// `join_removal` dropped any useless outer-joined relations. PG 18.7 runs `reduce_outer_joins`
    /// before `remove_useless_joins`, so `find_nonnullable_rels` sees multiple rels and does not
    /// treat a constant-valued PHV as forcing its surviving single rel non-nullable (`join:7694, 7714`).
    pub multi_member: bool,
    /// Where it is computed (PG `ph_eval_at`).
    pub at: Relids,
    /// Where it is read (PG `ph_needed`).
    pub needed: Relids,
    /// What else it is computed from (PG `ph_lateral`).
    pub reads: Relids,
    /// How the members and what it reads are seen where the sub-query was.
    named: Visible,
    settled: bool,
}

impl Problem {
    /// The merged sub-queries that `lp` has all members of, and whose values are not known yet.
    pub(super) fn meet_computed(&mut self, st: &PlannerState, lp: &LogicalPlan, outer: &Visible, visible: &mut Visible) {
        let mut all_rels = lp.rels.clone();
        collect_all_rels(lp, &mut all_rels);
        let mut ready: Vec<u32> = lp.rels.iter().copied().collect();
        let mut extra: Vec<u32> = st
            .computed
            .iter()
            .filter_map(|(&(lvl, rt), c)| {
                (lvl == self.level
                    && !ready.contains(&rt)
                    && !visible.contains_key(&rt)
                    && !c.members.is_empty()
                    && c.members.iter().all(|m| all_rels.contains(m)))
                .then_some(rt)
            })
            .collect();
        extra.sort_unstable();
        ready.extend(extra);
        for rt in ready {
            let Some(computed) = st.computed.get(&(self.level, rt)).filter(|_| !visible.contains_key(&rt)) else { continue };
            // Joins that change nothing may have been left out with some of them.
            let multi_member = computed.members.len() > 1;
            let members = computed.members.iter().copied().collect::<Relids>().and(self.base);
            let joins = self.join_scopes.iter().filter(|(scope, _)| scope.within(members)).map(|(_, id)| *id);
            let within = joins.fold(members, Relids::with);
            let mut named = outer.clone();
            named.extend(visible.iter().map(|(k, v)| (*k, *v)));
            for (attnum, expr) in &computed.exprs {
                self.computed.push(Computed {
                    entry: rt,
                    attnum: *attnum,
                    expr: expr.clone(),
                    within,
                    multi_member,
                    at: within,
                    needed: Relids::EMPTY,
                    reads: Relids::EMPTY,
                    named: named.clone(),
                    settled: false,
                });
            }
            visible.insert(rt, Relids::EMPTY);
        }
    }

    /// Where each value is computed. `seen` is how the entries read at the last place that could name them.
    pub(super) fn settle_computed(&mut self, seen: &Visible) -> Result<()> {
        // A value may be computed from others, which come first.
        while let Some(i) = self.next_unsettled() {
            let mut named = seen.clone();
            named.extend(self.computed[i].named.iter().map(|(k, v)| (*k, *v)));
            let expr = self.place(self.computed[i].expr.clone(), &named)?;
            let read = self.relids(&expr);
            let c = &mut self.computed[i];
            (c.expr, c.reads, c.settled) = (expr, read.minus(c.within), true);
            c.at = if read.meets(c.within) { read.and(c.within) } else { c.within };
            c.named.clear();
        }
        Ok(())
    }

    /// What the values that are computed at the single entry `at` read of other entries, which varies with the outer
    /// row like the columns that the entry itself reads (PG adds them to its `lateral_vars`). A value of outer columns
    /// alone is one key; of a value that also reads the entry, each outer column is one.
    pub(super) fn computed_reads(&self, at: Relids) -> Vec<BoundExpr> {
        let mut out = Vec::new();
        for c in self.computed.iter().filter(|c| c.at == at && at.single().is_some() && !c.reads.is_empty()) {
            if !self.relids(&c.expr).meets(at) {
                out.push(c.expr.clone());
                continue;
            }
            let mut columns = Vec::new();
            c.expr.collect_columns(0, &mut columns);
            for column in columns {
                let read = BoundExpr::column(0, column.rt_index, column.attnum, pgarbor_types::TypeId::of(0));
                if !self.relids(&read).meets(at) {
                    c.expr.any(&mut |e| {
                        let same = matches!(e.kind, ExprKind::Column(x) if x == column);
                        if same {
                            out.push(e.clone());
                        }
                        same
                    });
                }
            }
        }
        out
    }

    fn next_unsettled(&self) -> Option<usize> {
        let waits = |c: &Computed| {
            let mut read = Vec::new();
            c.expr.collect_columns(0, &mut read);
            read.iter().any(|r| self.computed.iter().any(|x| !x.settled && (x.entry, x.attnum) == (r.rt_index, r.attnum)))
        };
        let open = |c: &&(usize, &Computed)| !c.1.settled;
        let ready = self.computed.iter().enumerate().filter(|c| open(&c)).find(|(_, c)| !waits(c));
        ready.or_else(|| self.computed.iter().enumerate().find(|(_, c)| !c.settled)).map(|(i, _)| i)
    }

    /// What the values are computed from is needed where they are (PG `fix_placeholder_input_needed_levels`).
    pub(super) fn note_sources(&mut self) {
        for i in 0..self.computed.len() {
            let (expr, at) = (self.computed[i].expr.clone(), self.computed[i].at);
            self.note_needed(&expr, at);
        }
    }

    /// `e` as the rest of the planner knows it, with the expression in the place of each value that is not there yet:
    /// `there` tells it for the members it is computed from.
    pub fn spread(&self, e: &BoundExpr, there: &dyn Fn(&Computed) -> bool) -> Result<BoundExpr> {
        if self.computed.is_empty() {
            return self.plain(e);
        }
        e.clone().transform(&mut |mut e: BoundExpr| {
            if let ExprKind::Column(c) = &mut e.kind {
                if c.levels_up == 0 {
                    c.rt_index = NullSets::entry(c.rt_index);
                    if let Some(c) = self.computed(c.rt_index, c.attnum).filter(|c| !there(c)) {
                        return self.spread(&c.expr, there);
                    }
                }
            }
            Ok(e)
        })
    }

    /// The values that the rows of `relids` have for something outside.
    fn passed_on(&self, relids: Relids) -> impl Iterator<Item = &Computed> + '_ {
        self.computed.iter().filter(move |c| c.at.within(relids) && !c.needed.within(relids))
    }

    /// The columns that stand for the values that the rows of `relids` have for something outside.
    pub(super) fn computed_columns(&self, relids: Relids) -> Vec<BoundExpr> {
        self.passed_on(relids).map(|c| BoundExpr::column(0, c.entry, c.attnum, c.expr.ty).collated(c.expr.collation)).collect()
    }

    /// Bytes of the values that the rows of `relids` have.
    pub(super) fn computed_width(&self, st: &PlannerState, relids: Relids) -> f64 {
        self.passed_on(relids).map(|c| pgarbor_types::physical::typical_width(st.ctx.env, c.expr.ty) as f64).sum()
    }

    /// What it costs to compute for one row of `relids` the values that the rows of `inputs` do not have.
    pub(super) fn computed_cost(&self, st: &PlannerState, relids: Relids, inputs: &[Relids]) -> f64 {
        let own = self.passed_on(relids).filter(|c| !inputs.iter().any(|i| c.at.within(*i)));
        own.map(|c| crate::qual_order::per_row(st.ctx.env, &st.subplans, &c.expr)).sum::<f64>() * crate::cost::cpu_operator_cost()
    }

    /// The values computed from rows of `outer` and of `above`, the outer rows that a join of `outer` depends on (PG
    /// `identify_current_nestloop_params`).
    pub(super) fn computed_between(&self, outer: Relids, above: Relids) -> Vec<Computed> {
        let have = outer.or(above).and(self.base);
        let part = |c: &&Computed| !c.at.within(outer) && c.at.meets(outer.and(self.base)) && c.at.and(self.base).within(have);
        self.computed.iter().filter(part).cloned().collect()
    }

    /// The range entries whose columns the rows of `relids` have.
    pub(super) fn rts_of(&self, relids: Relids) -> Vec<u32> {
        let mut out: Vec<u32> = relids.and(self.base).iter().collect();
        for c in self.computed.iter().filter(|c| c.at.within(relids)) {
            if !out.contains(&c.entry) {
                out.push(c.entry);
            }
        }
        out
    }
}

impl PlannerInfo {
    /// `node`, the rows of `relids`, with the values that are computed there.
    pub(super) fn with_computed(&self, st: &PlannerState, node: PlanNode, relids: Relids) -> Result<PlanNode> {
        let column = |c: &Computed| BoundExpr::column(0, c.entry, c.attnum, c.expr.ty).collated(c.expr.collation);
        let missing: Vec<&Computed> = self.p.passed_on(relids).filter(|c| !node.vars.contains(&column(c))).collect();
        if missing.is_empty() {
            return Ok(node);
        }
        let (mut vars, mut out, mut exprs) = (node.vars.clone(), node.out.clone(), node.vars.clone());
        // One that is computed from other members than these is a value of an outer row.
        let there = |c: &Computed| !c.at.meets(relids) || node.vars.contains(&column(c));
        for c in missing {
            let e = self.p.spread(&c.expr, &there)?;
            exprs.push(if self.p.view.is_some() { self.p.in_view(&e)? } else { e });
            vars.push(column(c));
            out.push(OutCol { name: "?column?".into(), ty: c.expr.ty });
        }
        let est = node.est;
        let ordering = node.ordering.clone();
        let mut pnode = ProjectNode::new(node, exprs);
        // PG `create_append_plan` (`is_projection_capable_plan` is false for `Append`):
        // adding a computed PlaceHolderVar above `Append` inserts a visible `Result` node.
        if matches!(&pnode.input.kind, NodeKind::Append(_)) {
            pnode.shown = Some(crate::plan::ShownProject::Result);
        }
        let mut node = st.new_node(NodeKind::Project(Box::new(pnode)), out);
        (node.vars, node.est, node.ordering) = (vars, est, ordering);
        Ok(node)
    }
}

fn collect_all_rels(lp: &LogicalPlan, out: &mut Vec<u32>) {
    for &r in &lp.rels {
        if !out.contains(&r) {
            out.push(r);
        }
    }
    match &lp.node {
        crate::logical::LogicalNode::Join(j) => {
            collect_all_rels(&j.left, out);
            collect_all_rels(&j.right, out);
        }
        crate::logical::LogicalNode::Filter(f) => collect_all_rels(&f.input, out),
        _ => {}
    }
}
