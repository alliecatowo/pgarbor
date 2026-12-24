//! From the chosen path to plan nodes (PG `createplan.c`).
use pgarbor_types::join_key::join_key_type;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind, OpRef};

use super::base;
use super::paths::{Joined, Key, Match, Path, Unique, What};
use super::problem::{Clause, Problem, UniqueBy};
use super::relids::Relids;
use super::search::{join_type, Search};
use pgarbor_catalog::index_am::default_opclass;
use pgarbor_catalog::model::IndexMethod;
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_types::compare::{has_equality_key, is_orderable};
use pgarbor_types::TypeId;

use crate::pushdown::is_volatile;
use crate::context::PlannerState;
use crate::plan::{
    AggStrategy, AggregateNode, DistinctNode, DistinctStrategy, Estimate, FilterNode, HashJoinNode, MaterializeNode, MemoizeNode, MergeJoinNode, MergeKey,
    NestedLoopNode, NodeKind, OutCol, PlanNode, ProjectNode, ResultNode, SortKeySpec, SortNode,
};

pub(crate) fn collation_of(e: &BoundExpr) -> Oid {
    e.collation
}

/// Whether the executor can hash the values of `e`.
pub(crate) fn can_hash(st: &PlannerState, e: &BoundExpr) -> bool {
    has_equality_key(st.ctx.env, e.ty).unwrap_or(false)
}

/// Whether the executor can hash or merge by this condition: it compares the keys of values of one type, so the operator
/// has to be the usual one of the type, or of two types one of which widens to the other.
pub(crate) fn can_compare(st: &PlannerState, c: &Clause) -> bool {
    let ExprKind::Op(o) = &c.expr.kind else { return false };
    let Some((a, b)) = c.operands() else { return false };
    let usual = o.op.name == "=" && join_key_type(a.ty, b.ty).is_some() && a.ty.oid != pgarbor_types::oids::RECORD;
    usual && is_orderable(st.ctx.env, a.ty).unwrap_or(false) && can_hash(st, a)
}

/// Rows of a kept node, ready to become a plan node.
fn with(st: &PlannerState, kind: NodeKind, of: &PlanNode, path: &Path) -> PlanNode {
    let mut node = st.new_node(kind, of.out.clone());
    node.vars = of.vars.clone();
    node.est = estimate(path);
    node
}

fn estimate(path: &Path) -> Estimate {
    Estimate { startup_cost: path.cost.startup, total_cost: path.cost.total, rows: path.rows, width: path.width as u32 }
}

impl Problem {
    /// The sort key for `key` over the rows of `relids`, by the first column named that has these values.
    pub fn sort_key(&mut self, st: &PlannerState, key: &Key, relids: Relids) -> Result<SortKeySpec> {
        let class = self.classes.get(key.class).clone();
        let named: Vec<(u32, i16)> = self.columns_of(relids).collect();
        let place = |e: &BoundExpr| match &pgarbor_sql::predicate::strip_relabel(e).kind {
            ExprKind::Column(c) => named.iter().position(|n| *n == (super::relids::NullSets::entry(c.rt_index), c.attnum)).unwrap_or(named.len()),
            _ => named.len(),
        };
        let gone = self.not_passed_on(relids);
        let fitting = class.members.iter().filter(|m| m.relids.within(relids) && !m.relids.meets(gone) && !m.relids.is_empty());
        let member = fitting.min_by_key(|m| place(&m.expr)).ok_or_else(|| PgError::internal("could not find pathkey item to sort"))?;
        let expr = crate::join::sort_key(&self.plain(&member.expr)?, class.collation);
        self.spec(st, key, expr, member.ty, class.collation)
    }

    fn spec(&mut self, st: &PlannerState, key: &Key, expr: BoundExpr, ty: Oid, collation: Oid) -> Result<SortKeySpec> {
        let plain = SortKeySpec { expr, descending: key.descending, nulls_first: key.nulls_first, collation, using_op: None };
        if self.key(st, &SortKeySpec { expr: plain.expr.clone(), ..plain.clone() }, false)?.is_some_and(|k| k.family == key.family) {
            return Ok(plain);
        }
        let strategy = if key.descending { 5 } else { 1 };
        let operators = st.ctx.env.family_operators(key.family);
        let op = operators.iter().find(|o| o.strategy == strategy && o.purpose == b's' && (o.lefttype, o.righttype) == (ty, ty));
        let using_op: Option<OpRef> = op.and_then(|o| crate::index::op_ref(st.ctx.env, o.operator, collation));
        Ok(SortKeySpec { using_op, ..plain })
    }
}

impl Search {
    /// The plan for `path`.
    pub fn make(&mut self, st: &mut PlannerState, path: &Path) -> Result<PlanNode> {
        pgarbor_common::stack::check()?;
        let node = self.make_node(st, path)?;
        if matches!(path.what, What::Unique { .. }) { Ok(node) } else { self.with_computed(st, node, path.relids) }
    }

    fn make_node(&mut self, st: &mut PlannerState, path: &Path) -> Result<PlanNode> {
        match &path.what {
            What::Table(s) => {
                let plan = match self.p.entry(s.entry) {
                    Some(e) => e.plan.clone(),
                    None => return Err(PgError::internal("an unknown range entry")),
                };
                let mut node = base::read(st, &plan, s)?;
                node.est = estimate(path);
                Ok(node)
            }
            What::Plan(node) => Ok(node.as_ref().clone()),
            What::Upper(path) => path.build(st),
            What::Nothing => self.no_rows(st, path),
            What::Kept(input) => {
                let input = self.make(st, input)?;
                Ok(self.keep(st, input, path))
            }
            What::Remembered { input, by, binary } => {
                let input = self.make(st, input)?;
                let keys = self.plain_all(by)?;
                let (out, vars, level) = (input.out.clone(), input.vars.clone(), input.level);
                let mut node = st.new_node(NodeKind::Memoize(Box::new(MemoizeNode { input, keys, binary: *binary })), out);
                // Its keys are columns of the level of the join.
                (node.vars, node.level, node.est) = (vars, self.p.level, estimate(path));
                let _ = level;
                Ok(node)
            }
            What::Unique { input, by, how } => {
                let input = self.make(st, input)?;
                self.unique(st, input, by, *how, path)
            }
            What::Nested(join) => self.nested(st, join, path),
            What::Merged { join, keys, by, sorts, kept } => self.merged(st, join, keys, by, sorts, *kept, path),
            What::Hashed { join, keys } => self.hashed(st, join, keys, path),
        }
    }

    fn plain_all(&self, exprs: &[BoundExpr]) -> Result<Vec<BoundExpr>> {
        exprs.iter().map(|e| self.p.plain(e)).collect()
    }

    /// No rows, with the layout they would have.
    fn no_rows(&mut self, st: &mut PlannerState, path: &Path) -> Result<PlanNode> {
        let (mut vars, mut out): (Vec<BoundExpr>, Vec<OutCol>) = (Vec::new(), Vec::new());
        let mut unscanned = Vec::new();
        for id in path.relids.iter() {
            let Some(entry) = self.p.entry(id) else { continue };
            let plan = entry.plan.clone();
            let node = match &entry.node {
                Some(node) => node.clone(),
                None => crate::planner::plan_logical(st, &plan)?,
            };
            crate::unscanned::require_scans(st, &node);
            // Catalogs are checked by name, which only the node can ask of the executor.
            let mut relations = Vec::new();
            crate::planner::unscanned_relations(&node, &mut relations);
            unscanned.extend(relations.into_iter().filter(|r| r.is_virtual));
            vars.extend(node.vars);
            out.extend(node.out);
        }
        let exprs = out.iter().map(|c| BoundExpr::null(c.ty)).collect();
        let mut node = st.new_node(NodeKind::Result(ResultNode { exprs, one_time_filter: Some(BoundExpr::bool_const(false)), unscanned }), out);
        node.vars = vars;
        node.est.width = path.width as u32;
        Ok(node)
    }

    fn keep(&self, st: &PlannerState, input: PlanNode, path: &Path) -> PlanNode {
        let of = (input.out.clone(), input.vars.clone());
        let mut node = st.new_node(NodeKind::Materialize(Box::new(MaterializeNode { input })), of.0);
        (node.vars, node.est) = (of.1, estimate(path));
        node
    }

    fn sorted(&mut self, st: &mut PlannerState, input: PlanNode, keys: &[Key], relids: Relids) -> Result<PlanNode> {
        let mut specs = Vec::with_capacity(keys.len());
        for key in keys {
            specs.push(self.p.sort_key(st, key, relids)?);
        }
        Ok(sort(st, input, specs))
    }

    fn unique(&mut self, st: &mut PlannerState, mut input: PlanNode, by: &UniqueBy, how: Unique, path: &Path) -> Result<PlanNode> {
        let exprs = self.plain_all(&by.exprs)?;
        match how {
            Unique::Already => Ok(input),
            // The columns a key only renames the type of are returned as they are (PG's plan does), as what is above
            // can read them. Columns inside another expression are kept by the other way of doing this.
            Unique::Hashed if exprs.iter().all(|e| matches!(renamed_column(st, e.clone()).kind, ExprKind::Column(_))) => {
                let mut group_keys: Vec<BoundExpr> = Vec::new();
                for e in exprs.into_iter().chain(self.plain_all(&by.same)?).map(|e| renamed_column(st, e)) {
                    if !group_keys.contains(&e) {
                        group_keys.push(e);
                    }
                }
                let out: Vec<OutCol> = group_keys.iter().map(|e| name_of(&input, e)).collect();
                let vars = group_keys.clone();
                let kind = AggregateNode {
                    split: Default::default(),
                    strategy: AggStrategy::Hashed,
                    input,
                    group_keys,
                    aggs: Vec::new(),
                    grouping_sets: None,
                    rollups: Vec::new(),
                    dependent: Vec::new(),
                    key_order: Vec::new(),
                    expected_groups: vec![path.rows],
                    having: None,
                };
                let mut node = st.new_node(NodeKind::Aggregate(Box::new(kind)), out);
                (node.vars, node.est) = (vars, estimate(path));
                Ok(node)
            }
            // The columns below an expression are those of some row with that value, as conditions above may read them.
            Unique::Hashed | Unique::Sorted => {
                let missing: Vec<BoundExpr> = exprs.iter().filter(|e| !input.vars.contains(e)).cloned().collect();
                if !missing.is_empty() {
                    let (mut vars, mut out) = (input.vars.clone(), input.out.clone());
                    out.extend(missing.iter().map(|e| name_of(&input, e)));
                    vars.extend(missing);
                    let est = input.est;
                    input = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(input, vars.clone()))), out);
                    (input.vars, input.est) = (vars, est);
                }
                let mut key_slots = Vec::with_capacity(exprs.len());
                for e in &exprs {
                    let slot = input.vars.iter().position(|v| v == e).ok_or_else(|| PgError::internal("a column to make unique is missing"))?;
                    key_slots.push(slot as u32);
                }
                let spec = |e: &BoundExpr| SortKeySpec { expr: e.clone(), descending: false, nulls_first: false, collation: e.collation, using_op: None };
                let collations = exprs.iter().map(|e| e.collation).collect();
                let hashed = matches!(how, Unique::Hashed);
                let input = if hashed { input } else { sort(st, input, exprs.iter().map(spec).collect()) };
                let strategy = if hashed { DistinctStrategy::Hashed } else { DistinctStrategy::Sorted };
                let (out, vars) = (input.out.clone(), input.vars.clone());
                let mut node = st.new_node(NodeKind::Distinct(Box::new(DistinctNode { strategy, input, key_slots, collations })), out);
                (node.vars, node.est) = (vars, estimate(path));
                Ok(node)
            }
        }
    }

    /// The conditions that decide about partners, and those on the joined rows.
    fn split(&self, join: &Joined) -> Result<(Vec<BoundExpr>, Vec<BoundExpr>)> {
        let (mut own, mut above) = (Vec::new(), Vec::new());
        // One with only a part of its members here has the others as outer rows.
        let there = |c: &super::computed::Computed| !c.at.meets(join.relids) || c.at.within(join.outer.relids) || c.at.within(join.inner.relids);
        for c in join.clauses.iter().map(|c| &self.p.clauses[*c]) {
            let e = self.p.spread(&c.expr, &there)?;
            if matches!(&e.kind, ExprKind::Const(pgarbor_types::Datum::Bool(true))) {
                continue;
            }
            let to = if join.how.is_outer() && c.filters_in(join.relids) { &mut above } else { &mut own };
            if is_volatile(&e) || !to.contains(&e) {
                to.push(e);
            }
        }
        Ok((own, above))
    }

    /// The columns an antijoin made of a left join gives as NULL above it: those of the side that has no partner. An
    /// antijoin written as `NOT EXISTS` has none that are read.
    fn padding(&self, join: &Joined, inner: &PlanNode) -> Option<(Vec<BoundExpr>, Vec<OutCol>)> {
        (join.how.plain() == Match::Anti && self.p.from_left_join(join.relids, join.outer.relids, join.inner.relids))
            .then(|| (inner.vars.clone(), inner.out.clone()))
    }

    fn finish(&self, st: &PlannerState, kind: NodeKind, layout: (Vec<BoundExpr>, Vec<OutCol>), padding: Option<(Vec<BoundExpr>, Vec<OutCol>)>, above: Vec<BoundExpr>, path: &Path) -> PlanNode {
        let mut node = st.new_node(kind, layout.1);
        (node.vars, node.est) = (layout.0, estimate(path));
        if let Some((vars, out)) = padding {
            let mut exprs: Vec<BoundExpr> = node.out.iter().enumerate().map(|(i, c)| BoundExpr::input_ref(i as u32, c.ty)).collect();
            exprs.extend(out.iter().map(|c| BoundExpr::null(c.ty)));
            let (mut all_vars, mut all_out, est) = (node.vars.clone(), node.out.clone(), node.est);
            all_vars.extend(vars);
            all_out.extend(out);
            node = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(node, exprs))), all_out);
            (node.vars, node.est) = (all_vars, est);
        }
        let Some(predicate) = crate::qual_order::filter(st, above) else { return node };
        let of = (node.out.clone(), node.vars.clone(), node.est);
        let mut node = st.new_node(NodeKind::Filter(Box::new(FilterNode { input: node, predicate, gate: false })), of.0);
        (node.vars, node.est) = (of.1, of.2);
        node
    }

    fn nested(&mut self, st: &mut PlannerState, join: &Joined, path: &Path) -> Result<PlanNode> {
        let outer = self.make(st, &join.outer)?;
        let mut inner = self.make(st, &join.inner)?;
        let (own, above) = self.split(join)?;
        let (mut params, mut parts) = (Vec::new(), Vec::new());
        if join.inner.needs.meets(join.outer.relids) {
            let mut rels = self.p.rts_of(join.outer.relids);
            // The rest of what a value is computed from can be the outer rows of a loop around this one.
            parts = self.p.computed_between(join.outer.relids, path.needs);
            rels.extend(parts.iter().map(|c| c.entry));
            crate::join::rewrite_lateral_tree(st, &mut inner, 0, self.p.level, &rels, &mut params)?;
        }
        let there = |c: &super::computed::Computed| !parts.iter().any(|p| (p.entry, p.attnum) == (c.entry, c.attnum));
        let value = |(c, ty): (pgarbor_sql::ir::ColumnRef, pgarbor_types::TypeId)| match parts.iter().find(|p| (p.entry, p.attnum) == (c.rt_index, c.attnum)) {
            Some(p) => self.p.spread(&p.expr, &there),
            None => Ok(BoundExpr::new(ExprKind::Column(c), ty)),
        };
        let inner_params = params.into_iter().map(value).collect::<Result<_>>()?;
        let how = join_type(join.how);
        let layout = crate::join::join_layout(&outer, &inner, crate::join::is_semi(how));
        let qual = crate::qual_order::filter(st, own);
        let padding = self.padding(join, &inner);
        let kind = NestedLoopNode { join_type: how, inner_unique: join.unique, outer, inner, qual, inner_params };
        Ok(self.finish(st, NodeKind::NestedLoop(Box::new(kind)), layout, padding, above, path))
    }

    /// The operands of the keys, those of the outer side first, with the operator for this order.
    #[allow(clippy::type_complexity)]
    fn key_exprs(&mut self, st: &PlannerState, join: &Joined, keys: &[usize]) -> Result<(Vec<BoundExpr>, Vec<BoundExpr>, Vec<OpRef>)> {
        let (mut outer, mut inner, mut ops) = (Vec::new(), Vec::new(), Vec::new());
        for c in keys {
            let clause = self.p.clauses[*c].clone();
            let ExprKind::Op(o) = &clause.expr.kind else { continue };
            let Some((a, b)) = clause.operands() else { continue };
            let swapped = clause.sides(join.outer.relids, join.inner.relids) == Some(false);
            let (a, b) = if swapped { (b, a) } else { (a, b) };
            // The operator's collation wraps the operand: an operand that has a collation of its own keeps it.
            outer.push(crate::join::sort_key(&self.p.plain(a)?, o.op.collation));
            inner.push(crate::join::sort_key(&self.p.plain(b)?, o.op.collation));
            let commuted = if swapped { self.p.ops.facts(st, o.op.op).map(|f| f.commutator).filter(|c| *c != o.op.op) } else { None };
            ops.push(commuted.and_then(|c| crate::index::op_ref(st.ctx.env, c, o.op.collation)).unwrap_or_else(|| o.op.clone()));
        }
        Ok((outer, inner, ops))
    }

    fn hashed(&mut self, st: &mut PlannerState, join: &Joined, keys: &[usize], path: &Path) -> Result<PlanNode> {
        let outer = self.make(st, &join.outer)?;
        let inner = self.make(st, &join.inner)?;
        let (own, above) = self.split(join)?;
        let (outer_keys, inner_keys, eq_ops) = self.key_exprs(st, join, keys)?;
        let how = join_type(join.how);
        let layout = crate::join::join_layout(&outer, &inner, crate::join::is_semi(how));
        let qual = crate::qual_order::filter(st, own);
        let padding = self.padding(join, &inner);
        let kind = HashJoinNode { join_type: how, inner_unique: join.unique, outer, inner, outer_keys, inner_keys, eq_ops, qual };
        Ok(self.finish(st, NodeKind::HashJoin(Box::new(kind)), layout, padding, above, path))
    }

    fn merged(&mut self, st: &mut PlannerState, join: &Joined, keys: &[usize], by: &[Key], sorts: &[Option<Vec<Key>>; 2], kept: bool, path: &Path) -> Result<PlanNode> {
        let mut outer = self.make(st, &join.outer)?;
        let mut inner = self.make(st, &join.inner)?;
        if let Some(keys) = &sorts[0] {
            outer = self.sorted(st, outer, keys, join.outer.relids)?;
        }
        if let Some(keys) = &sorts[1] {
            inner = self.sorted(st, inner, keys, join.inner.relids)?;
        }
        if kept {
            inner = crate::join::materialized(st, inner)?;
        }
        let (own, above) = self.split(join)?;
        let (outer_keys, inner_keys, _) = self.key_exprs(st, join, keys)?;
        let mut specs: [Vec<MergeKey>; 2] = [Vec::new(), Vec::new()];
        for (i, c) in keys.iter().enumerate() {
            let clause = &self.p.clauses[*c];
            let class = if clause.sides(join.outer.relids, join.inner.relids) == Some(false) { clause.right_class } else { clause.left_class };
            let class = class.map(|id| self.p.classes.known(id));
            let key = by.iter().find(|k| Some(k.class) == class);
            let (descending, nulls_first) = key.map_or((false, false), |k| (k.descending, k.nulls_first));
            for (specs, exprs) in specs.iter_mut().zip([&outer_keys, &inner_keys]) {
                if let Some(e) = exprs.get(i) {
                    specs.push(MergeKey { expr: e.clone(), descending, nulls_first });
                }
            }
        }
        let [left_keys, right_keys] = specs;
        let how = join_type(join.how);
        let layout = crate::join::join_layout(&outer, &inner, crate::join::is_semi(how));
        let qual = crate::qual_order::filter(st, own);
        let padding = self.padding(join, &inner);
        let kind = MergeJoinNode { join_type: how, inner_unique: join.unique, left: outer, right: inner, left_keys, right_keys, qual };
        Ok(self.finish(st, NodeKind::MergeJoin(Box::new(kind)), layout, padding, above, path))
    }
}

/// The column that `e` only gives another type, where rows are grouped alike by either: `regclass` as `oid`.
fn renamed_column(st: &PlannerState, e: BoundExpr) -> BoundExpr {
    let column = strip_relabel(&e);
    let class = |ty: TypeId| default_opclass(st.ctx.env, ty.oid, IndexMethod::Hash);
    if matches!(column.kind, ExprKind::Column(_)) && column.ty != e.ty && class(column.ty).is_some() && class(column.ty) == class(e.ty) {
        return column.clone();
    }
    e
}

/// `input` with a sort on top.
fn sort(st: &PlannerState, input: PlanNode, keys: Vec<SortKeySpec>) -> PlanNode {
    let cost = crate::join_cost::Input::of(&input).sorted(st.ctx.options.work_mem).cost;
    let est = Estimate { startup_cost: cost.startup, total_cost: cost.total, ..input.est };
    let (out, vars) = (input.out.clone(), input.vars.clone());
    let mut node = st.new_node(NodeKind::Sort(Box::new(SortNode { input, keys: keys.clone(), limit: None, presorted: 0 })), out);
    (node.vars, node.ordering, node.est) = (vars, keys, est);
    node
}

fn name_of(input: &PlanNode, e: &BoundExpr) -> OutCol {
    let known = input.vars.iter().position(|v| v == e).and_then(|i| input.out.get(i));
    known.cloned().unwrap_or_else(|| OutCol { name: "?column?".to_string(), ty: e.ty })
}
