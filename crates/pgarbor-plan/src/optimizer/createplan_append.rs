//! Append, Merge Append, member layout conversion, and run-time partition pruning plan creation.

use std::rc::Rc;

use pgarbor_common::{PgError, Result};
use pgarbor_sql::ir::BoundExpr;

use super::super::pathkeys::pathkeys_contained_in;
use super::super::pathnodes::{AppendInfo, Path, PlannerInfo, RelId};
use super::super::relnode;
use super::estimate;
use crate::context::{Below, PlannerState};
use crate::partprune::PruneTree;
use crate::plan::{AppendNode, NodeKind, OutCol, PlanNode, ProjectNode, SortKeySpec};

impl PlannerInfo {
    /// The child plan of an `Append` or `Merge Append` at `parent`, sorted by its merge keys if needed and converted to
    /// `parent`'s column layout.
    pub(crate) fn create_append_child(&mut self, st: &mut PlannerState, parent: &Path, subpath: &Path, limit_tuples: f64, sort: bool) -> Result<PlanNode> {
        st.below = Below::default();
        let level = self.p.level;
        crate::planner::at_level(st, level, |st| {
            let mut subplan = self.create_plan_recurse(st, subpath)?;
            if sort && !parent.pathkeys.is_empty() && !pathkeys_contained_in(&parent.pathkeys, &subpath.pathkeys) {
                let view = self.enter(subpath.parent);
                let sorted = self.make_sort_from_pathkeys(st, subplan, subpath, &parent.pathkeys, limit_tuples);
                self.leave(view);
                subplan = sorted?;
            }
            let mut laid = self.in_layout_of(st, vec![(subplan, subpath.parent)], parent.parent)?;
            laid.pop().ok_or_else(|| PgError::internal("an append without inputs"))
        })
    }

    /// Run-time partition pruning info for an `Append` or `Merge Append` exposed to upper append flattening.
    pub(crate) fn append_prune(&mut self, st: &mut PlannerState, best_path: &Path, subpaths: &[Rc<Path>]) -> Result<Option<Box<PruneTree>>> {
        let level = self.p.level;
        crate::planner::at_level(st, level, |st| self.make_partition_pruneinfo(st, best_path, subpaths))
    }

    /// PG `create_append_plan`.
    pub(super) fn create_append_plan(&mut self, st: &mut PlannerState, best_path: &Path, subpaths: &[Rc<Path>], first_partial_path: usize) -> Result<PlanNode> {
        let mut children = Vec::with_capacity(subpaths.len());
        let mut below = Below { serial: Vec::new(), append_aware: best_path.parallel_aware };
        let mut before = 0;
        for (i, subpath) in subpaths.iter().enumerate() {
            let mut subplan = self.create_plan_recurse(st, subpath)?;
            let own = std::mem::take(&mut st.below);
            if !best_path.pathkeys.is_empty() && !pathkeys_contained_in(&best_path.pathkeys, &subpath.pathkeys) {
                let view = self.enter(subpath.parent);
                let sort = self.make_sort_from_pathkeys(st, subplan, subpath, &best_path.pathkeys, -1.0);
                self.leave(view);
                subplan = sort?;
            }
            let mut scans = Vec::new();
            subplan.driving_scans(&mut scans);
            let count = scans.len();
            if best_path.parallel_aware && i < first_partial_path {
                below.serial.extend(before..before + count);
            } else {
                below.serial.extend(own.serial.iter().map(|at| at + before));
            }
            below.append_aware |= own.append_aware;
            before += count;
            children.push((subplan, subpath.parent));
        }
        st.below = below;
        let same_way = subpaths.first().is_some_and(|only| only.parallel_aware == best_path.parallel_aware);
        self.append(st, best_path, subpaths, children, Vec::new(), same_way)
    }

    /// PG `create_merge_append_plan`.
    pub(super) fn create_merge_append_plan(&mut self, st: &mut PlannerState, best_path: &Path, subpaths: &[Rc<Path>], limit_tuples: f64) -> Result<PlanNode> {
        let mut children = Vec::with_capacity(subpaths.len());
        for subpath in subpaths {
            let mut subplan = self.create_plan_recurse(st, subpath)?;
            if !pathkeys_contained_in(&best_path.pathkeys, &subpath.pathkeys) {
                let view = self.enter(subpath.parent);
                let sort = self.make_sort_from_pathkeys(st, subplan, subpath, &best_path.pathkeys, limit_tuples);
                self.leave(view);
                subplan = sort?;
            }
            children.push((subplan, subpath.parent));
        }
        st.below = Below::default();
        let merge = self.sort_specs(st, &best_path.pathkeys, best_path.relids)?;
        let same_way = subpaths.first().is_some_and(|only| only.parallel_aware == best_path.parallel_aware);
        self.append(st, best_path, subpaths, children, merge, same_way)
    }

    /// The `Append` or `Merge Append` over the plans of members. One over a single plan is left out (`set_append_references`).
    fn append(&mut self, st: &mut PlannerState, best_path: &Path, subpaths: &[Rc<Path>], children: Vec<(PlanNode, RelId)>, merge: Vec<SortKeySpec>, same_way: bool) -> Result<PlanNode> {
        let mut children = self.in_layout_of(st, children, best_path.parent)?;
        if children.len() == 1 && same_way {
            return children.pop().ok_or_else(|| PgError::internal("an append without inputs"));
        }
        let prune = self.make_partition_pruneinfo(st, best_path, subpaths)?;
        let rel = &self.rels[best_path.parent];
        let rels = match (&rel.child, rel.is_simple()) {
            (_, true) => vec![rel.relid],
            (Some(child), _) => child.members.values().map(|(scan, _)| scan.rt_index).collect(),
            _ => best_path.relids.and(self.p.base).iter().collect(),
        };
        let first = children.first().ok_or_else(|| PgError::internal("an append without inputs"))?;
        let (vars, out) = (first.vars.clone(), first.out.clone());
        let mut node = st.new_node(NodeKind::Append(AppendNode { children, merge: merge.clone(), rels, prune, ..AppendNode::default() }), out);
        (node.vars, node.est, node.ordering) = (vars, estimate(best_path), merge);
        Ok(node)
    }

    /// The plans of members of `parent` with the columns that it has.
    fn in_layout_of(&mut self, st: &mut PlannerState, children: Vec<(PlanNode, RelId)>, parent: RelId) -> Result<Vec<PlanNode>> {
        if children.iter().all(|(_, rel)| *rel == parent) {
            return Ok(children.into_iter().map(|(node, _)| node).collect());
        }
        if self.rels[parent].is_simple() {
            let Some(info) = self.rels[parent].append.clone() else { return Err(PgError::internal("members of no table")) };
            let mut out = Vec::with_capacity(children.len());
            for (node, rel) in children {
                let Some(member) = self.rels[rel].member.clone() else { return Err(PgError::internal("a member of no table")) };
                let columns = match member.parents.iter().find(|(above, _)| *above == parent) {
                    Some((_, columns)) => Rc::clone(columns),
                    None => return Err(PgError::internal("a member of another table")),
                };
                let computed = self.p.computed_columns(self.rels[parent].relids);
                let more: Vec<(BoundExpr, OutCol)> = node.vars.iter().cloned().zip(node.out.iter().cloned()).filter(|(v, _)| computed.iter().any(|c| relnode::equal(c, v))).collect();
                out.push(crate::inherit::in_parent_layout(st, node, &info.whole, &columns, member.member.table, &more)?);
            }
            return Ok(out);
        }
        // Joins of members have their columns in the order that each of them pleases: that of the first one is taken, as far
        // as all have these columns.
        let Some((first, rel)) = children.first() else { return Ok(Vec::new()) };
        let mut named: Vec<(BoundExpr, OutCol)> = Vec::with_capacity(first.vars.len());
        'columns: for (var, col) in first.vars.iter().zip(&first.out) {
            let mut e = Some(var.clone());
            if let Some(child) = &self.rels[*rel].child {
                for t in child.translations.iter().rev() {
                    e = match e {
                        Some(e) => t.back(e)?,
                        None => None,
                    };
                }
            }
            let Some(e) = e else { continue };
            for (node, rel) in &children {
                let own = match &self.rels[*rel].child {
                    Some(child) => child.adjust(e.clone())?,
                    None => e.clone(),
                };
                if !node.vars.iter().any(|v| relnode::equal(v, &own)) {
                    continue 'columns;
                }
            }
            named.push((e, col.clone()));
        }
        let mut vars = Vec::with_capacity(named.len());
        for (e, _) in &named {
            vars.push(match &self.rels[parent].child {
                Some(child) => child.adjust(e.clone())?,
                None => e.clone(),
            });
        }
        let out: Vec<OutCol> = named.iter().map(|(_, col)| col.clone()).collect();
        let mut done = Vec::with_capacity(children.len());
        for (mut node, rel) in children {
            let mut exprs = Vec::with_capacity(named.len());
            for (e, _) in &named {
                exprs.push(match &self.rels[rel].child {
                    Some(child) => child.adjust(e.clone())?,
                    None => e.clone(),
                });
            }
            let as_it_is = exprs.len() == node.vars.len() && exprs.iter().zip(&node.vars).all(|(a, b)| relnode::equal(a, b));
            if !as_it_is {
                let est = node.est;
                node = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(node, exprs))), out.clone());
                node.est = est;
            }
            node.vars.clone_from(&vars);
            node.out.clone_from(&out);
            done.push(node);
        }
        Ok(done)
    }

    /// PG `make_partition_pruneinfo`: which of the plans can be left out when the statement runs.
    fn make_partition_pruneinfo(&mut self, st: &mut PlannerState, best_path: &Path, subpaths: &[Rc<Path>]) -> Result<Option<Box<PruneTree>>> {
        let Some(info) = self.rels[best_path.parent].append.clone() else { return Ok(None) };
        let AppendInfo { whole: (_, scan, table), tree, quals } = info.as_ref();
        let mut prunequal = quals.clone();
        let id = best_path.relids.iter().next().unwrap_or(scan.rt_index);
        let mut prmquals = Vec::with_capacity(best_path.ppi_clauses.len());
        for c in &best_path.ppi_clauses {
            prmquals.push(self.marked(*c, id, scan.rt_index, best_path.required_outer)?);
        }
        if prunequal.is_empty() && prmquals.is_empty() {
            return Ok(None);
        }
        let with_params = if prmquals.is_empty() { None } else { Some(crate::inherit::with_conditions(st, tree, &prmquals)?) };
        prunequal.extend(prmquals);
        let tree = with_params.as_deref().unwrap_or(tree);
        let Some(steps) = crate::inherit::prune_tree_of(st, scan.rt_index, table, &prunequal, tree)? else { return Ok(None) };
        let snap = st.ctx.env.snapshot().clone();
        let mut leaves = Vec::new();
        crate::inherit::Member::leaves(tree, &mut leaves, &snap);
        // Which plan reads each partition, and whether it reads others too.
        let mut place = vec![None; leaves.len()];
        for (at, subpath) in subpaths.iter().enumerate() {
            let mut read = Vec::new();
            self.leaves_of(subpath.parent, &mut read);
            let several = self.rels[subpath.parent].append.is_some();
            for (leaf, slot) in leaves.iter().zip(&mut place) {
                if read.contains(&leaf.rt) {
                    *slot = Some((at, several));
                }
            }
        }
        let steps = steps.placed(&|leaf| place.get(leaf).copied().flatten());
        Ok((steps.any_steps(true) || steps.any_steps(false)).then(|| Box::new(steps)))
    }

    /// The range entries of the members with rows of their own below `rel`.
    fn leaves_of(&self, rel: RelId, out: &mut Vec<u32>) {
        let r = &self.rels[rel];
        if r.append.is_none() {
            out.push(r.relid);
        }
        for child in &r.live_children {
            self.leaves_of(*child, out);
        }
    }
}
