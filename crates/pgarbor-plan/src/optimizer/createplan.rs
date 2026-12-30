//! Ported from PostgreSQL's `src/backend/optimizer/plan/createplan.c` under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! From the chosen path to plan nodes. Every node has the columns of its own rel: those of members are the columns of the
//! member's table, and an append brings them into the terms of the rel that the members belong to.
use std::rc::Rc;

use pgarbor_common::{Oid, PgError, Result, FIRST_NORMAL_OID};
use pgarbor_sql::ir::{BoundExpr, ExprKind, OpRef};
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_types::cast::lookup::{is_binary_coercible, plan_cast};
use pgarbor_types::cast::CastContext;
use pgarbor_types::compare::{has_equality_key, is_orderable};
use pgarbor_types::join_key::join_key_type;
use pgarbor_types::{TypeEnv, TypeId};

use super::initsplan::{Clause, Problem};
use super::pathnodes::{AppendInfo, Path, PathKey, PathNode, PlannerInfo, RelId, ScanPath, Scanned};
use super::pathkeys::pathkeys_contained_in;
use super::relids::Relids;
use crate::context::{Below, PlannerState};
use crate::partprune::PruneTree;
use crate::plan::{
    AppendNode, Estimate, GatherNode, MaterializeNode, MemoizeNode, NodeKind, OutCol, PlanNode, ProjectNode, Prop, PropValue, ResultNode, SortKeySpec,
};
use crate::pushdown::is_volatile;
use crate::wanted::Wanted;

#[path = "createplan_join.rs"]
mod createplan_join;

use self::createplan_join::{entry_is_partitioned, over, sorted};
pub(crate) use self::createplan_join::create_limit_plan;

pub(crate) fn collation_of(e: &BoundExpr) -> Oid {
    e.collation
}

/// Whether the executor can hash the values of `e`.
pub(crate) fn can_hash(st: &PlannerState, e: &BoundExpr) -> bool {
    has_equality_key(st.ctx.env, e.ty).unwrap_or(false)
}

/// Common hash/merge key type for `a` and `b`. Besides the built-in widening pairs in
/// `join_key_type`, accepts pairs where one side is a user-defined binary-coercible alias of the
/// other (e.g. `int8` and `int8alias1`, matching PG 18.7 `equivclass.sql` `tbl_nocom`).
pub(crate) fn common_key_type(st: &PlannerState, a: TypeId, b: TypeId) -> Option<TypeId> {
    if a.oid == pgarbor_types::oids::RECORD || b.oid == pgarbor_types::oids::RECORD {
        return None;
    }
    if let Some(ty) = join_key_type(a, b) {
        return Some(ty);
    }
    let env = st.ctx.env;
    // Prefer the built-in side when one operand is a user alias type.
    let candidates = if a.oid < FIRST_NORMAL_OID && b.oid >= FIRST_NORMAL_OID {
        [(a, b), (b, a)]
    } else if b.oid < FIRST_NORMAL_OID && a.oid >= FIRST_NORMAL_OID {
        [(b, a), (a, b)]
    } else {
        [(a, b), (b, a)]
    };
    for (target, src) in candidates {
        if target.oid < FIRST_NORMAL_OID
            && src.oid >= FIRST_NORMAL_OID
            && join_key_type(target, target).is_some()
            && (is_binary_coercible(env, src.oid, target.oid).unwrap_or(false)
                || env.user_cast(src.oid, target.oid).is_some_and(|r| r.method == pgarbor_types::catalog_data::CastMethod::Binary))
            && plan_cast(env, src, target, CastContext::Explicit).is_ok()
        {
            return Some(target);
        }
    }
    None
}

/// Whether the executor can hash or merge by this condition: it compares the keys of values of one type, so the operator
/// has to be the usual one of the type, or of two types one of which widens or binary-coerces to the other.
pub(crate) fn can_compare(st: &PlannerState, c: &Clause) -> bool {
    let ExprKind::Op(o) = &c.expr.kind else { return false };
    let Some((a, b)) = c.operands() else { return false };
    if o.op.name != "=" {
        return false;
    }
    let Some(target) = common_key_type(st, a.ty, b.ty) else { return false };
    is_orderable(st.ctx.env, target).unwrap_or(false) && has_equality_key(st.ctx.env, target).unwrap_or(false)
}

pub(super) fn estimate(path: &Path) -> Estimate {
    Estimate { startup_cost: path.cost.startup, total_cost: path.cost.total, rows: path.rows, width: path.width as u32 }
}

impl Problem {
    /// The sort key for `key` over the rows of `relids`, preferring items present in the plan targetlist
    /// (PG `prepare_sort_from_pathkeys`: `find_ec_member_matching_expr` then `find_computable_ec_member`).
    pub fn sort_key(&mut self, st: &PlannerState, key: &PathKey, relids: Relids) -> Result<SortKeySpec> {
        let class = self.classes.get(key.class).clone();
        let named: Vec<(u32, i16)> = self.columns_of(relids).collect();
        let tlist_cols: Vec<(u32, i16)> = named
            .iter()
            .copied()
            .filter(|col| self.needed.get(col).is_some_and(|at| !at.within(relids)))
            .collect();
        let tlist_computed: Vec<(u32, i16, BoundExpr)> = self
            .computed
            .iter()
            .filter(|c| c.at.within(relids) && !c.needed.within(relids))
            .filter_map(|c| self.plain(&c.expr).ok().map(|e| (c.entry, c.attnum, e)))
            .collect();
        let in_tlist_col = |entry: u32, attnum: i16| -> Option<usize> {
            if let Some(pos) = tlist_cols.iter().position(|n| *n == (entry, attnum)) {
                return Some(pos);
            }
            tlist_computed
                .iter()
                .position(|(e, a, _)| (*e, *a) == (entry, attnum))
                .map(|pos| tlist_cols.len() + pos)
        };
        let is_computable = |expr: &BoundExpr| -> bool {
            let Ok(plain) = self.plain(expr) else { return false };
            fn covered(e: &BoundExpr, tlist_cols: &[(u32, i16)], tlist_computed: &[(u32, i16, BoundExpr)]) -> bool {
                let bare = strip_relabel(e);
                if tlist_computed.iter().any(|(_, _, ce)| strip_relabel(ce) == bare) {
                    return true;
                }
                match &bare.kind {
                    ExprKind::Column(c) if c.levels_up == 0 => {
                        let key = (super::relids::NullSets::entry(c.rt_index), c.attnum);
                        tlist_cols.contains(&key) || tlist_computed.iter().any(|(ce, ca, _)| (*ce, *ca) == key)
                    }
                    ExprKind::Column(_) => true,
                    ExprKind::Const(_) | ExprKind::Param(_) | ExprKind::OuterRef(_) | ExprKind::SqlValue(_) => true,
                    _ => {
                        let mut saw_child = false;
                        let mut ok = true;
                        bare.for_each_child(&mut |ch| {
                            saw_child = true;
                            if ok && !covered(ch, tlist_cols, tlist_computed) {
                                ok = false;
                            }
                        });
                        saw_child && ok
                    }
                }
            }
            covered(&plain, &tlist_cols, &tlist_computed)
        };
        let place = |e: &BoundExpr| -> (u8, usize) {
            let bare = strip_relabel(e);
            if let ExprKind::Column(c) = &bare.kind {
                let key = (super::relids::NullSets::entry(c.rt_index), c.attnum);
                if let Some(pos) = in_tlist_col(key.0, key.1) {
                    return (0, pos);
                }
                let fallback = named.iter().position(|n| *n == key).unwrap_or(named.len());
                return (2, fallback);
            }
            if is_computable(bare) {
                return (1, 0);
            }
            (2, named.len())
        };
        let gone = self.not_passed_on(relids);
        let fitting = class.members.iter().filter(|m| m.relids.within(relids) && !m.relids.meets(gone) && !m.relids.is_empty());
        let member = fitting.min_by_key(|m| place(&m.expr)).ok_or_else(|| PgError::internal("could not find pathkey item to sort"))?;
        let expr = crate::join::sort_key(&self.plain(&member.expr)?, class.collation);
        self.spec(st, key, expr, member.ty, class.collation)
    }

    fn spec(&mut self, st: &PlannerState, key: &PathKey, expr: BoundExpr, ty: Oid, collation: Oid) -> Result<SortKeySpec> {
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

impl PlannerInfo {
    /// PG `create_plan`.
    pub(crate) fn create_plan(&mut self, st: &mut PlannerState, best_path: &Path) -> Result<PlanNode> {
        st.below = Below::default();
        let level = self.p.level;
        if st.ctx.options.for_explain && st.ctx.options.verbose && !self.p.needed.is_empty() {
            let entry = st.attr_needed.entry(level).or_default();
            let base_and_top = self.p.base.with(0);
            for &col in &self.p.needed_order {
                let Some(&at) = self.p.needed.get(&col) else { continue };
                let at = at.and(base_and_top);
                if let Some((_, existing)) = entry.iter_mut().find(|(c, _)| *c == col) {
                    *existing = existing.or(at);
                } else {
                    entry.push((col, at));
                }
            }
            for c in &self.p.computed {
                let at = c.needed.and(base_and_top);
                if !at.is_empty() {
                    let col = (c.entry, c.attnum);
                    if let Some((_, existing)) = entry.iter_mut().find(|(k, _)| *k == col) {
                        *existing = existing.or(at);
                    } else {
                        entry.push((col, at));
                    }
                }
            }
        }
        crate::planner::at_level(st, level, |st| self.create_plan_recurse(st, best_path))
    }

    /// PG `create_plan_recurse`.
    pub(super) fn create_plan_recurse(&mut self, st: &mut PlannerState, best_path: &Path) -> Result<PlanNode> {
        pgarbor_common::stack::check()?;
        let before = self.enter(best_path.parent);
        let made = self.create_plan_node(st, best_path);
        let made = match &best_path.node {
            PathNode::Unique(_) => made,
            _ => made.and_then(|node| self.with_computed(st, node, best_path.relids)),
        };
        self.leave(before);
        made
    }

    fn create_plan_node(&mut self, st: &mut PlannerState, best_path: &Path) -> Result<PlanNode> {
        match &best_path.node {
            PathNode::Scan(scan) => {
                st.below = Below::default();
                self.create_scan_plan(st, best_path, scan)
            }
            PathNode::Planned(node) => {
                st.below = Below::default();
                Ok(node.as_ref().clone())
            }
            PathNode::Subquery(path) => {
                st.below = Below::default();
                path.build(st)
            }
            PathNode::Dummy => {
                st.below = Below::default();
                self.no_rows(st, best_path)
            }
            PathNode::Append(append) => self.create_append_plan(st, best_path, &append.subpaths, append.first_partial_path),
            PathNode::MergeAppend(append) => self.create_merge_append_plan(st, best_path, &append.subpaths, append.limit_tuples),
            PathNode::Material(subpath) => {
                let input = self.create_plan_recurse(st, subpath)?;
                Ok(over(st, input, estimate(best_path), |input| NodeKind::Materialize(Box::new(MaterializeNode { input }))))
            }
            PathNode::Memoize(memoize) => {
                let input = self.create_plan_recurse(st, &memoize.subpath)?;
                // Its keys are columns of the level of the join, of the tables that the query names until the join puts the
                // values of its outer rows there.
                let keys = memoize.param_exprs.iter().map(|e| self.p.plain(e)).collect::<Result<_>>()?;
                let binary = memoize.binary_mode;
                let mut node = over(st, input, estimate(best_path), |input| NodeKind::Memoize(Box::new(MemoizeNode { input, keys, binary })));
                node.level = self.p.level;
                Ok(node)
            }
            PathNode::Unique(unique) => {
                let input = self.create_plan_recurse(st, &unique.subpath)?;
                self.create_unique_plan(st, input, &unique.by, unique.umethod, best_path)
            }
            PathNode::Gather(gather) => {
                let input = self.create_plan_recurse(st, &gather.subpath)?;
                Ok(self.gather(st, input, best_path, gather.num_workers, gather.single_copy, Vec::new()))
            }
            PathNode::GatherMerge(gather) => {
                let input = self.create_plan_recurse(st, &gather.subpath)?;
                let merge = self.sort_specs(st, &best_path.pathkeys, best_path.relids)?;
                Ok(self.gather(st, input, best_path, gather.num_workers, false, merge))
            }
            PathNode::Sort(sort) | PathNode::IncrementalSort(sort) => {
                let input = self.create_plan_recurse(st, &sort.subpath)?;
                let keys = self.sort_specs(st, &best_path.pathkeys, best_path.relids)?;
                Ok(sorted(st, input, keys, sort.presorted, estimate(best_path)))
            }
            PathNode::NestLoop(join) => self.create_nestloop_plan(st, join, best_path),
            PathNode::MergeJoin(merge) => self.create_mergejoin_plan(st, merge, best_path),
            PathNode::HashJoin(hash) => self.create_hashjoin_plan(st, hash, best_path),
        }
    }

    /// PG `create_seqscan_plan`, `create_indexscan_plan`, `create_bitmap_scan_plan`, `create_tidscan_plan`: the table read
    /// as [`crate::index::choices`] says.
    fn create_scan_plan(&mut self, st: &mut PlannerState, best_path: &Path, scan: &ScanPath) -> Result<PlanNode> {
        let wanted = Wanted { keys: scan.names.as_ref().clone(), loops: scan.loops, pick: Some(scan.pick.clone()), ..Wanted::default() };
        let mut node = match &scan.of {
            Scanned::Table(plan) => {
                st.wanted = Some(wanted);
                crate::planner::plan_logical(st, plan)?
            }
            Scanned::Member(member) => {
                let root = match &self.rels[best_path.parent].member {
                    Some(of) => Rc::clone(&of.root),
                    None => return Err(PgError::internal("a member of no table")),
                };
                crate::inherit::member_node(st, &root.whole, member, wanted)?
            }
        };
        node.est = estimate(best_path);
        Ok(node)
    }

    /// No rows, with the layout they would have.
    fn no_rows(&mut self, st: &mut PlannerState, best_path: &Path) -> Result<PlanNode> {
        let (mut vars, mut out): (Vec<BoundExpr>, Vec<OutCol>) = (Vec::new(), Vec::new());
        let mut unscanned = Vec::new();
        for id in best_path.relids.and(self.p.base).iter() {
            let Some(entry) = self.p.entry(id) else { continue };
            let plan = entry.plan.clone();
            let node = match &entry.node {
                Some(node) => node.clone(),
                None => {
                    let saved_in_no_rows = st.in_no_rows;
                    let saved_subplans = st.subplans.len();
                    let saved_plan_num = st.next_plan_num;
                    let saved_initplan_cost = st.initplan_cost;
                    let saved_converted = st.converted.len();
                    st.in_no_rows = true;
                    let built = crate::planner::plan_logical(st, &plan);
                    st.in_no_rows = saved_in_no_rows;
                    let built = built?;
                    // Discard InitPlans/SubPlans created only inside the dropped dummy relation body
                    // (PG never plans a dummy rel's subplans; `join:9386`).
                    st.subplans.truncate(saved_subplans);
                    st.next_plan_num = saved_plan_num;
                    st.initplan_cost = saved_initplan_cost;
                    st.converted.truncate(saved_converted);
                    built
                }
            };
            crate::unscanned::require_scans(st, &node);
            // Catalogs are checked by name, which only the node can ask of the executor.
            let mut relations = Vec::new();
            crate::planner::unscanned_relations(&node, &mut relations);
            unscanned.extend(relations.into_iter().filter(|r| r.is_virtual || entry_is_partitioned(st, r)));
            for (var, col) in node.vars.into_iter().zip(node.out) {
                vars.push(self.p.in_view(&var)?);
                out.push(col);
            }
        }
        let exprs = out.iter().map(|c| BoundExpr::null(c.ty)).collect();
        let mut node = st.new_node(NodeKind::Result(ResultNode { exprs, one_time_filter: Some(BoundExpr::bool_const(false)), unscanned }), out);
        node.vars = vars;
        node.est.width = best_path.width as u32;
        Ok(node)
    }

    /// PG `prepare_sort_from_pathkeys`: the keys over the rows of `relids`, in the terms of the rel that is looked at.
    pub(super) fn sort_specs(&mut self, st: &PlannerState, pathkeys: &[PathKey], relids: Relids) -> Result<Vec<SortKeySpec>> {
        let mut specs = Vec::with_capacity(pathkeys.len());
        for key in pathkeys {
            let spec = self.p.sort_key(st, key, relids)?;
            let expr = match &self.p.view {
                Some((_, child)) => child.adjust(spec.expr)?,
                None => spec.expr,
            };
            specs.push(SortKeySpec { expr, ..spec });
        }
        Ok(specs)
    }

    /// PG `make_sort_from_pathkeys` with `label_sort_with_costsize`.
    fn make_sort_from_pathkeys(&mut self, st: &PlannerState, input: PlanNode, path: &Path, pathkeys: &[PathKey], limit_tuples: f64) -> Result<PlanNode> {
        Ok(self.make_sort_from_pathkeys_opt(st, input, path, pathkeys, limit_tuples, false)?.0)
    }

    pub(super) fn make_sort_from_pathkeys_opt(&mut self, st: &PlannerState, input: PlanNode, path: &Path, pathkeys: &[PathKey], limit_tuples: f64, materialize_keys: bool) -> Result<(PlanNode, bool)> {
        let keys = self.sort_specs(st, pathkeys, path.relids)?;
        let (input, added) = if materialize_keys {
            self.ensure_sort_keys_in_input(st, input, &keys)
        } else {
            (input, false)
        };
        let (_, cost) = self.cost_sort(st, 0, path.cost.total, path.rows, path.width, limit_tuples);
        let est = Estimate { startup_cost: cost.startup, total_cost: cost.total, ..estimate(path) };
        let mut node = sorted(st, input, keys, 0, est);
        if let NodeKind::Sort(sort) = &mut node.kind {
            sort.limit = (limit_tuples > 0.0).then_some(limit_tuples as u64);
        }
        Ok((node, added))
    }

    /// PG `prepare_sort_from_pathkeys`: add non-Var, non-volatile sort key expressions to the sort child's
    /// targetlist (via a hidden `Project`) so `Sort` computes them once below the sort and `MergeJoin` reuses them.
    pub(super) fn ensure_sort_keys_in_input(&self, st: &PlannerState, input: PlanNode, keys: &[SortKeySpec]) -> (PlanNode, bool) {
        let mut exprs = input.vars.clone();
        let mut out = input.out.clone();
        let mut added = false;
        for k in keys {
            let bare = match &k.expr.kind {
                ExprKind::Collate(c) => strip_relabel(&c.arg),
                _ => strip_relabel(&k.expr),
            };
            if matches!(bare.kind, ExprKind::Column(_) | ExprKind::Const(_)) || is_volatile(&k.expr) {
                continue;
            }
            if exprs.iter().any(|v| v == &k.expr) {
                continue;
            }
            out.push(OutCol { name: "?column?".to_string(), ty: k.expr.ty });
            exprs.push(k.expr.clone());
            added = true;
        }
        if !added {
            return (input, false);
        }
        let est = input.est;
        let vars = exprs.clone();
        // PG `createplan.c:6492` (`prepare_sort_from_pathkeys`): Append is not projection-capable,
        // so adding a non-Var sort key inserts a visible Result node above it.
        let mut pnode = ProjectNode::new(input, exprs);
        if matches!(&pnode.input.kind, NodeKind::Append(_)) {
            pnode.shown = Some(crate::plan::ShownProject::Result);
        }
        let mut proj = st.new_node(NodeKind::Project(Box::new(pnode)), out);
        proj.vars = vars;
        proj.est = est;
        (proj, true)
    }

    /// PG `create_gather_plan`, `create_gather_merge_plan`.
    ///
    /// Emits a native `NodeKind::Gather` / `Gather Merge` node directly; `narrow.rs` and
    /// `setrefs.rs` preserve and rewrite `GatherNode::merge`, and `parallel::parallelize`
    /// ensures `Workers Planned` / `Single Copy` props remain after `explain::annotate_plan`.
    fn gather(&mut self, st: &mut PlannerState, input: PlanNode, best_path: &Path, workers: u32, single_copy: bool, merge: Vec<SortKeySpec>) -> PlanNode {
        let below = std::mem::take(&mut st.below);
        let (out, vars, level) = (input.out.clone(), input.vars.clone(), input.level);
        let ordering = merge.clone();
        let mut props = vec![Prop { key: "Workers Planned".to_string(), value: PropValue::Int(i64::from(workers)) }];
        if single_copy {
            props.push(Prop { key: "Single Copy".to_string(), value: PropValue::Bool(true) });
        }
        let mut node = st.new_node(
            NodeKind::Gather(Box::new(GatherNode {
                input,
                workers,
                single_copy,
                merge,
                hidden: false,
                serial: below.serial,
                append_aware: below.append_aware,
            })),
            out,
        );
        node.vars = vars;
        node.est = estimate(best_path);
        node.ordering = ordering;
        node.level = level;
        node.props = props;
        node
    }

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
    fn create_append_plan(&mut self, st: &mut PlannerState, best_path: &Path, subpaths: &[Rc<Path>], first_partial_path: usize) -> Result<PlanNode> {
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
    fn create_merge_append_plan(&mut self, st: &mut PlannerState, best_path: &Path, subpaths: &[Rc<Path>], limit_tuples: f64) -> Result<PlanNode> {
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
                let more: Vec<(BoundExpr, OutCol)> = node.vars.iter().cloned().zip(node.out.iter().cloned()).filter(|(v, _)| computed.iter().any(|c| super::relnode::equal(c, v))).collect();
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
                if !node.vars.iter().any(|v| super::relnode::equal(v, &own)) {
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
            let as_it_is = exprs.len() == node.vars.len() && exprs.iter().zip(&node.vars).all(|(a, b)| super::relnode::equal(a, b));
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

#[cfg(test)]
#[path = "createplan_tests.rs"]
mod tests;
